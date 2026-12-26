//! Only the whole-stream path can validate every trailer before commit.
use clap::{Args, ValueEnum};
use encoding_rs::{Decoder, DecoderResult, GB18030, mem::convert_latin1_to_utf8};
use flate2::bufread::MultiGzDecoder;
use std::io::{self, BufRead, BufReader, Cursor, ErrorKind, Read};
use zstd::stream::read::Decoder as Zstd;

type Source = Box<dyn BufRead>;

#[derive(Args)]
#[group(multiple = true, conflicts_with_all = ["threads", "commit_rows", "resume", "control", "on_error_limit"])]
pub struct Options {
    /// Decode all gzip members or zstd frames, including on stdin
    #[arg(long, value_enum)]
    compression: Option<Compression>,
    /// Convert to UTF-8 after decompression. Defaults to strict UTF-8.
    #[arg(long, value_enum, ignore_case = true)]
    source_encoding: Option<Encoding>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Compression {
    Gzip,
    Zstd,
}

#[derive(Clone, Copy, ValueEnum)]
enum Encoding {
    #[value(name = "utf-8", alias = "utf8")]
    Utf8,
    Gbk,
    Gb18030,
    Latin1,
}

impl Options {
    pub fn apply(self, source: Source) -> io::Result<Source> {
        let bytes: Source = match self.compression {
            None => source,
            Some(Compression::Gzip) => Box::new(BufReader::new(MultiGzDecoder::new(source))),
            Some(Compression::Zstd) => Box::new(BufReader::new(Frames::new(source)?)),
        };
        match self.source_encoding {
            None | Some(Encoding::Utf8) => Ok(bytes),
            Some(encoding) => Ok(Box::new(Transcode::new(bytes, encoding))),
        }
    }
}

// Check each magic explicitly. libzstd otherwise silently consumes skippable
// frames, even when the file contains no CSV frame at all.
type Frame = Zstd<'static, io::Chain<Cursor<[u8; 4]>, Source>>;
struct Frames(Option<Frame>);

impl Frames {
    fn new(mut source: Source) -> io::Result<Self> {
        let mut magic = [0; 4];
        source.read_exact(&mut magic)?;
        if magic != [0x28, 0xb5, 0x2f, 0xfd] {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "expected zstd frame",
            ));
        }
        let mut decoder = Zstd::with_buffer(Cursor::new(magic).chain(source))?.single_frame();
        decoder.window_log_max(27)?; // 128 MiB, including for untrusted headers
        Ok(Self(Some(decoder)))
    }
}

impl Read for Frames {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        while let Some(frame) = self.0.as_mut() {
            let n = frame.read(dst)?;
            if n != 0 || dst.is_empty() {
                return Ok(n);
            }
            // Keep the finished frame in place until fill_buf succeeds:
            // Read::bytes retries Interrupted errors.
            if frame.get_mut().get_mut().1.fill_buf()?.is_empty() {
                self.0 = None;
                break;
            }
            let (_, source) = self.0.take().unwrap().finish().into_inner();
            *self = Self::new(source)?;
        }
        Ok(0)
    }
}

const CHUNK: usize = 8192;

struct Transcode {
    source: Source,
    encoding: Encoding,
    decoder: Decoder,
    gbk_lead: bool,
    output: Box<[u8]>,
    ready: std::ops::Range<usize>,
    eof: bool,
    malformed: bool,
}

impl Transcode {
    fn new(source: Source, encoding: Encoding) -> Self {
        Self {
            source,
            encoding,
            decoder: GB18030.new_decoder_without_bom_handling(),
            gbk_lead: false,
            // Enough for three UTF-8 bytes per input byte plus pending state.
            output: vec![0; CHUNK * 3 + 4].into_boxed_slice(),
            ready: 0..0,
            eof: false,
            malformed: false,
        }
    }
}

// encoding_rs shares a decoder for GBK and GB18030. Stop before a
// lead+digit sequence so a GB18030 four-byte character cannot pass as GBK.
fn gbk_prefix(bytes: &[u8], lead: &mut bool) -> usize {
    for (i, &byte) in bytes.iter().enumerate() {
        if *lead && byte.is_ascii_digit() {
            return i;
        }
        *lead = !*lead && (0x81..=0xfe).contains(&byte);
    }
    bytes.len()
}

impl BufRead for Transcode {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.ready.is_empty() {
            // Deliver the valid prefix first so Records sees every preceding
            // newline and attributes an error to the correct physical record.
            if self.malformed {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "invalid source encoding",
                ));
            }
            if self.eof {
                break;
            }
            let bytes = self.source.fill_buf()?;
            self.eof = bytes.is_empty();
            let mut bytes = &bytes[..bytes.len().min(CHUNK)];
            if matches!(self.encoding, Encoding::Latin1) {
                let n = convert_latin1_to_utf8(bytes, &mut self.output);
                self.ready = 0..n;
                let read = bytes.len();
                self.source.consume(read);
                continue;
            }
            if matches!(self.encoding, Encoding::Gbk) {
                let end = gbk_prefix(bytes, &mut self.gbk_lead);
                self.malformed = end < bytes.len();
                bytes = &bytes[..end];
            }
            let (result, read, written) =
                self.decoder
                    .decode_to_utf8_without_replacement(bytes, &mut self.output, self.eof);
            self.malformed |= matches!(result, DecoderResult::Malformed(..));
            self.source.consume(read);
            self.ready = 0..written;
        }
        Ok(&self.output[self.ready.clone()])
    }

    fn consume(&mut self, n: usize) {
        self.ready.start += n;
    }
}

impl Read for Transcode {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let n = self.fill_buf()?.read(dst)?;
        self.consume(n);
        Ok(n)
    }
}

#[cfg(test)]
mod tests;
