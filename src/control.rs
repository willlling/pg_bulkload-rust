//! A deliberately small control language. Never interpolate values into commands.
use crate::csv::Dialect;
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{Mode, OFlags, open, openat};
use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path},
};

pub struct Source {
    pub schema: String,
    pub table: String,
    pub dialect: Dialect,
    pub file: Option<File>,
    pub skip: u64,
    pub limit: u64,
}

const MAX_CONTROL: u64 = 64 * 1024;
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);

// Walk under the control directory one descriptor at a time. Never reopen a checked path.
fn input(dir: &Path, name: &str, control: &File) -> Result<Option<File>> {
    if name.eq_ignore_ascii_case("stdin") {
        return Ok(None);
    }
    ensure!(
        !name.is_empty()
            && name != "-"
            && !name.ends_with('/')
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || " ._-/+#".contains(c)),
        "invalid client input path"
    );
    let mut parent = open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut parts = Path::new(name).components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(component) = part else {
            if part == Component::CurDir {
                continue;
            }
            bail!("expected relative client input path");
        };
        if parts.peek().is_some() {
            parent = openat(&parent, component, READ | OFlags::DIRECTORY, Mode::empty())?;
        } else {
            let file = File::from(openat(&parent, component, READ, Mode::empty())?);
            let meta = file.metadata()?;
            let ctl = control.metadata()?;
            ensure!(
                meta.is_file() && (meta.dev(), meta.ino()) != (ctl.dev(), ctl.ino()),
                "expected separate regular input file"
            );
            return Ok(Some(file));
        }
    }
    bail!("missing input file")
}

fn value(text: &str) -> Result<String> {
    let text = text.trim_start();
    if !text.starts_with('"') {
        let s = text.split('#').next().unwrap().trim_end();
        ensure!(!s.contains(['"', '=']), "invalid bare value");
        // A single quote is data, including in NULL='NA'. Reject partial
        // wrappers (including an embedded comment) rather than guessing.
        if s.starts_with('\'') && s.len() > 1 {
            ensure!(
                s.ends_with('\'') && !s[1..s.len() - 1].contains('\''),
                "use double quotes around control values"
            );
        }
        return Ok(s.to_owned());
    }
    // Control values are not CSV fields. Never decode a second spelling
    // into a different input path or NULL marker.
    let (literal, tail) = text[1..]
        .split_once('"')
        .context("unterminated control value")?;
    ensure!(
        !literal.contains("\\\\") && !literal.ends_with('\\'),
        "ambiguous backslash in quoted control value"
    );
    let tail = tail.trim_start();
    ensure!(
        tail.is_empty() || tail.starts_with('#'),
        "embedded quote or unexpected text after quoted control value"
    );
    Ok(literal.to_owned())
}

fn number(s: &str) -> Result<u64> {
    ensure!(
        s.bytes().all(|b| b.is_ascii_digit()),
        "expected unsigned count"
    );
    s.parse().context("invalid record count")
}

fn identifier(s: &str) -> bool {
    matches!(s.as_bytes().first(), Some(b'a'..=b'z' | b'_'))
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

pub fn parse(path: &Path, rejects: bool) -> Result<Source> {
    let file = File::from(open(path, READ, Mode::empty())?);
    ensure!(file.metadata()?.is_file(), "expected regular control file");
    let mut text = String::new();
    (&file).take(MAX_CONTROL + 1).read_to_string(&mut text)?;
    ensure!(
        text.len() <= MAX_CONTROL as usize && !text.contains(['\0', '\u{feff}']),
        "invalid or oversized control file"
    );
    let mut fields = HashMap::new();
    for (i, line) in text.lines().enumerate() {
        ensure!(!line.contains('\r'), "bare CR in control file");
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let n = i + 1;
        let (key, raw) = line
            .split_once('=')
            .with_context(|| format!("expected assignment at line {n}"))?;
        let key = key.trim().to_ascii_uppercase();
        let key = match key.as_str() {
            "INFILE" => "INPUT",
            "TABLE" => "OUTPUT",
            "LOADER" => "WRITER",
            "OFFSET" => "SKIP",
            "LOAD" => "LIMIT",
            "INPUT" | "OUTPUT" | "TYPE" | "WRITER" | "ENCODING" | "SKIP" | "LIMIT" | "QUOTE"
            | "DELIMITER" | "ESCAPE" | "NULL" => &key,
            _ => bail!("unsupported option at line {n}"),
        };
        let v = value(raw).with_context(|| format!("control line {n}"))?;
        ensure!(
            fields.insert(key.to_owned(), v).is_none(),
            "duplicate option at line {n}"
        );
    }
    let get = |key: &str| fields.get(key).map(String::as_str);
    ensure!(
        get("WRITER").is_some_and(|s| s.eq_ignore_ascii_case("BUFFERED")),
        "COPY requires explicit WRITER=BUFFERED"
    );
    ensure!(
        get("TYPE").unwrap_or("CSV").eq_ignore_ascii_case("CSV"),
        "only TYPE=CSV supported"
    );
    ensure!(
        get("ENCODING")
            .unwrap_or("UTF8")
            .eq_ignore_ascii_case("UTF8"),
        "only ENCODING=UTF8 supported"
    );
    let (schema, table) = get("OUTPUT")
        .and_then(|s| s.split_once('.'))
        .context("expected OUTPUT=schema.table")?;
    ensure!(
        identifier(schema) && identifier(table),
        "expected lowercase schema.table"
    );
    let quote = get("QUOTE").unwrap_or("\"").parse()?;
    ensure!(
        quote == '"' || get("ESCAPE").is_some(),
        "specify ESCAPE explicitly for a custom QUOTE"
    );
    let dialect = Dialect::new(
        get("DELIMITER").unwrap_or(",").parse()?,
        quote,
        get("ESCAPE").map(str::parse).transpose()?,
        get("NULL").unwrap_or("").to_owned(),
    )?;
    let skip = number(get("SKIP").unwrap_or("0"))?;
    let limit = match get("LIMIT") {
        None => u64::MAX,
        Some(s) if s.eq_ignore_ascii_case("INFINITE") => u64::MAX,
        Some(s) => {
            ensure!(
                !rejects,
                "finite LIMIT cannot be combined with rejects; use LIMIT=INFINITE or omit error allowances"
            );
            number(s)?
        }
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(Source {
        schema: schema.into(),
        table: table.into(),
        dialect,
        skip,
        limit,
        file: input(dir, get("INPUT").context("missing INPUT")?, &file)?,
    })
}
