use anyhow::{Context, Result, bail, ensure};
use std::io::{BufRead, Bytes};
use std::iter::Peekable;

pub const MAX_BYTES: usize = 4 * 1024 * 1024;

const REUSE_BYTES: usize = 128;

pub mod parallel;

#[derive(Clone)]
pub struct Dialect {
    delimiter: u8,
    quote: u8,
    escape: u8,
    null: String,
}

impl Dialect {
    pub fn new(delimiter: char, quote: char, escape: Option<char>, null: String) -> Result<Self> {
        let escape = escape.unwrap_or(quote);
        for c in [delimiter, quote, escape] {
            ensure!(
                c.is_ascii_graphic() || matches!(c, ' ' | '\t'),
                "expected printable ASCII or tab"
            );
        }
        ensure!(
            delimiter != quote && delimiter != escape,
            "conflicting delimiter"
        );
        ensure!(
            !null.contains([delimiter, quote, '\n', '\r', '\0']),
            "invalid NULL marker"
        );
        Ok(Self {
            delimiter: delimiter as u8,
            quote: quote as u8,
            escape: escape as u8,
            null,
        })
    }
}

#[derive(Default)]
pub struct Row {
    pub line: u64,
    pub raw: Vec<u8>,
    pub copy: Vec<u8>,
    pub width: usize,
}

pub struct Records<R: BufRead> {
    spare: Vec<Row>,
    value: Vec<u8>,
    input: Peekable<Bytes<R>>,
    line: u64,
    dialect: Dialect,
    skip: u64,
    remaining: u64,
}

impl<R: BufRead> Records<R> {
    pub fn new(reader: R, dialect: Dialect) -> Self {
        Self {
            spare: Vec::new(),
            value: Vec::new(),
            input: reader.bytes().peekable(),
            line: 1,
            dialect,
            skip: 0,
            remaining: u64::MAX,
        }
    }

    fn take(&mut self, raw: &mut Vec<u8>) -> Result<Option<u8>> {
        let b = self.input.next().transpose()?;
        if let Some(c) = b {
            ensure!(raw.len() < MAX_BYTES, "record exceeds 4 MiB");
            ensure!(c != 0, "NUL byte");
            raw.push(c);
            if c == b'\n' {
                self.line += 1;
            }
        }
        Ok(b)
    }

    pub fn window(mut self, skip: u64, limit: u64) -> Self {
        self.skip = skip;
        self.remaining = limit;
        self
    }

    pub fn next(&mut self) -> Result<Option<Row>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        while self.skip > 0 {
            let Some(row) = self.record()? else {
                return Ok(None);
            };
            // SKIP counts physical lines, but never resume inside a quoted field.
            // Upstream SKIP treats a lone CR as a line break even inside
            // quotes. Only LF and CRLF have unambiguous offsets here.
            ensure!(
                !row.raw
                    .windows(2)
                    .any(|pair| pair[0] == b'\r' && pair[1] != b'\n'),
                "bare CR in SKIP record starting at line {}",
                row.line
            );
            let lines = self.line - row.line + u64::from(!row.raw.ends_with(b"\n"));
            ensure!(
                self.skip >= lines,
                "SKIP ends inside CSV record starting at line {}",
                row.line
            );
            self.skip -= lines;
        }
        self.remaining -= 1;
        self.record()
    }

    fn record(&mut self) -> Result<Option<Row>> {
        let line = self.line;
        self.read(None)
            .with_context(|| format!("CSV starting at line {line}"))
    }

    // Only called before windowing, on the original stream. NULL tokens
    // apply to data, never to column names.
    pub fn header_names(&mut self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        self.read(Some(&mut names))
            .context("CSV header at line 1")?
            .context("missing header")?;
        Ok(names)
    }

    fn read(&mut self, mut names: Option<&mut Vec<String>>) -> Result<Option<Row>> {
        if self.input.peek().is_none() {
            return Ok(None);
        }
        let mut row = self.spare.pop().unwrap_or_default();
        row.line = self.line;
        row.raw.clear();
        row.copy.clear();
        row.width = 0;
        let (quote, escape) = (self.dialect.quote, self.dialect.escape);
        let mut value = std::mem::take(&mut self.value);
        loop {
            value.clear();
            let mut byte = self.take(&mut row.raw)?;
            let quoted = byte == Some(quote);
            if quoted {
                loop {
                    let c = self.take(&mut row.raw)?.context("unclosed quoted field")?;
                    if c == escape
                        && matches!(self.input.peek(), Some(Ok(n)) if *n == quote || *n == escape)
                    {
                        value.push(self.take(&mut row.raw)?.unwrap());
                    } else if c == quote {
                        break;
                    } else {
                        value.push(c);
                    }
                }
                byte = self.take(&mut row.raw)?;
            } else {
                while let Some(c) = byte {
                    if c == self.dialect.delimiter || matches!(c, b'\n' | b'\r') {
                        break;
                    }
                    ensure!(c != quote, "unexpected quote in unquoted field");
                    value.push(c);
                    byte = self.take(&mut row.raw)?;
                }
            }
            // Canonical COPY CSV quotes every non-null value, including empty strings and \.
            if let Some(fields) = &mut names {
                ensure!(fields.len() < 1600, "too many header fields");
                fields.push(std::str::from_utf8(&value)?.to_owned());
            } else if quoted || value != self.dialect.null.as_bytes() {
                row.copy.push(b'"');
                for &c in &value {
                    if c == b'"' {
                        row.copy.push(c);
                    }
                    row.copy.push(c);
                }
                row.copy.push(b'"');
            }
            row.width += 1;
            match byte {
                Some(c) if c == self.dialect.delimiter => row.copy.push(b','),
                Some(b'\r') => {
                    ensure!(self.take(&mut row.raw)? == Some(b'\n'), "bare CR");
                    break;
                }
                Some(b'\n') | None => break,
                _ => bail!("unexpected byte after closing quote"),
            }
        }
        std::str::from_utf8(&row.raw)?;
        ensure!(
            row.line != 1 || !row.raw.starts_with(&[0xef, 0xbb, 0xbf]),
            "remove UTF-8 BOM"
        );
        row.copy.push(b'\n');
        if value.capacity() <= REUSE_BYTES {
            self.value = value;
        }
        Ok(Some(row))
    }

    // Only recycle completed rows, after any savepoint retries and reject logging.
    // At most one batch of buffers survives, even with occasional long fields.
    pub fn recycle(&mut self, rows: impl IntoIterator<Item = Row>) {
        self.spare.extend(
            rows.into_iter().filter(|row| {
                row.raw.capacity() <= REUSE_BYTES && row.copy.capacity() <= REUSE_BYTES
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(data: &[u8]) -> Result<Row> {
        Records::new(data, Dialect::new(',', '"', None, String::new())?)
            .next()?
            .context("no row")
    }
    #[test]
    fn header_keeps_buffered_data_and_line_numbers() {
        for size in 1..=32 {
            let data = "NULL,\"a\"\"b,\n中\"\r\nNULL,x\r\n";
            let reader = std::io::BufReader::with_capacity(size, data.as_bytes());
            let mut records =
                Records::new(reader, Dialect::new(',', '"', None, "NULL".into()).unwrap());
            assert_eq!(records.header_names().unwrap(), ["NULL", "a\"b,\n中"]);
            let first = records.next().unwrap().unwrap();
            assert_eq!(first.line, 3);
            assert_eq!(first.copy, b",\"x\"\n");
            assert!(records.next().unwrap().is_none());
        }
    }

    #[test]
    fn skip_across_reader_boundaries() {
        for size in 1..=12 {
            for newline in ["\n", "\r\n", "\r"] {
                let data = format!("1,\"a{newline}b\"\r\n2,c\r\n3,d");
                let reader = std::io::BufReader::with_capacity(size, data.as_bytes());
                let mut records =
                    Records::new(reader, Dialect::new(',', '"', None, String::new()).unwrap())
                        .window(2, 1);
                if newline == "\r" {
                    assert!(records.next().is_err());
                } else {
                    let row = records.next().unwrap().unwrap();
                    assert_eq!((row.line, row.raw.as_slice()), (3, &b"2,c\r\n"[..]));
                    assert!(records.next().unwrap().is_none());
                }
            }
        }
    }
    #[test]
    fn null_empty_and_terminator() {
        assert_eq!(parse(b",\"\",\\.").unwrap().copy, b",\"\",\"\\.\"\n");
        assert_eq!(parse(b"\n").unwrap().copy, b"\n");
    }
    #[test]
    fn invalid_inputs() {
        for s in [
            b"a\"b".as_slice(),
            b"\"a\"b",
            b"\"a",
            b"\xff",
            b"\0",
            b"\r",
            b"\xef\xbb\xbf",
        ] {
            assert!(parse(s).is_err());
        }
        assert!(parse(&vec![b'a'; MAX_BYTES + 1]).is_err());
    }
    #[test]
    fn reused_rows_reset_width_line_and_bytes() {
        let mut input = b"1,\"a\"\"b\nc\",z\r\n,\"\"\n".to_vec();
        input.extend(std::iter::repeat_n(b'x', MAX_BYTES - 1));
        input.extend_from_slice(b"\n4,\xff");
        let mut records = Records::new(
            std::io::BufReader::with_capacity(3, input.as_slice()),
            Dialect::new(',', '"', None, String::new()).unwrap(),
        );
        let first = records.next().unwrap().unwrap();
        assert_eq!(first.copy, b"\"1\",\"a\"\"b\nc\",\"z\"\n");
        records.recycle([first]);
        let second = records.next().unwrap().unwrap();
        assert_eq!((second.line, second.width), (3, 2));
        assert_eq!(second.raw, b",\"\"\n");
        assert_eq!(second.copy, b",\"\"\n");
        records.recycle([second]);
        let long = records.next().unwrap().unwrap();
        assert_eq!((long.line, long.width, long.raw.len()), (4, 1, MAX_BYTES));
        assert_eq!(long.copy.len(), MAX_BYTES + 2);
        records.recycle([long]);
        assert!(records.spare.is_empty());
        assert_eq!(records.value.capacity(), 0);
        let error = records.next().err().unwrap();
        assert_eq!(error.to_string(), "CSV starting at line 5");
        assert!(error.is::<std::str::Utf8Error>());
    }
    #[test]
    fn custom_format() {
        let mut r = Records::new(
            b"'a\\'b\r\nc';NULL;'NULL'\r\nx".as_slice(),
            Dialect::new(';', '\'', Some('\\'), "NULL".into()).unwrap(),
        );
        assert_eq!(r.next().unwrap().unwrap().copy, b"\"a'b\r\nc\",,\"NULL\"\n");
        assert_eq!(r.next().unwrap().unwrap().line, 3);
        assert!(r.next().unwrap().is_none());
    }
}
