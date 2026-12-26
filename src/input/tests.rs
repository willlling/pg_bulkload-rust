use super::*;
use std::io::Write;

fn encode(kind: Compression, data: &[u8]) -> Vec<u8> {
    match kind {
        Compression::Gzip => {
            let mut w = flate2::write::GzEncoder::new(Vec::new(), Default::default());
            w.write_all(data).unwrap();
            w.finish().unwrap()
        }
        Compression::Zstd => {
            let mut w = zstd::Encoder::new(Vec::new(), 1).unwrap();
            w.include_checksum(true).unwrap();
            w.write_all(data).unwrap();
            w.finish().unwrap()
        }
    }
}

fn decode(
    data: &[u8],
    compression: Option<Compression>,
    encoding: Encoding,
    size: usize,
) -> io::Result<String> {
    let source = BufReader::with_capacity(size, Cursor::new(data.to_vec()));
    let mut reader = Options {
        compression,
        source_encoding: Some(encoding),
    }
    .apply(Box::new(source))?;
    let mut text = String::new();
    reader.read_to_string(&mut text)?;
    Ok(text)
}

#[test]
fn split_characters_and_members() {
    let bytes = b"\xd6\xd0\x94\x39\xfc\x36\r\n";
    for size in 1..=bytes.len() {
        assert_eq!(
            decode(bytes, None, Encoding::Gb18030, size).unwrap(),
            "中😀\r\n"
        );
        assert!(decode(bytes, None, Encoding::Gbk, size).is_err());
        assert_eq!(
            decode(&bytes[..2], None, Encoding::Gbk, size).unwrap(),
            "中"
        );
    }
    for kind in [Compression::Gzip, Compression::Zstd] {
        let mut stream = encode(kind, b"");
        for byte in bytes {
            stream.extend(encode(kind, &[*byte]));
        }
        assert_eq!(
            decode(&stream, Some(kind), Encoding::Gb18030, 1).unwrap(),
            "中😀\r\n"
        );
    }
}

#[test]
fn strict_decoding_and_latin1_controls() {
    assert_eq!(
        decode(b"\x80\x9f\xff", None, Encoding::Latin1, 1).unwrap(),
        "\u{80}\u{9f}ÿ"
    );
    for bad in [
        b"\xff".as_slice(),
        b"\x81",
        b"\x81 ",
        b"\x810",
        b"\x810\x81",
    ] {
        for encoding in [Encoding::Gbk, Encoding::Gb18030] {
            assert!(decode(bad, None, encoding, 1).is_err());
        }
    }
}

#[test]
fn every_trailer_is_required() {
    for kind in [Compression::Gzip, Compression::Zstd] {
        let good = encode(kind, b"1\n");
        let check = |data: &[u8]| {
            assert!(
                decode(data, Some(kind), Encoding::Utf8, 1).is_err(),
                "{data:?}"
            )
        };
        for n in 0..good.len() {
            check(&good[..n]);
            if n > 0 {
                check(&[&good[..], &good[..n]].concat());
            }
        }
        let mut damaged = good.clone();
        let offset = damaged.len()
            - if matches!(kind, Compression::Gzip) {
                8
            } else {
                4
            };
        damaged[offset] ^= 1;
        check(&[&good[..], &damaged].concat());
        for suffix in [b"\0".as_slice(), b"junk", b"\x50\x2a\x4d\x18\0\0\0\0"] {
            check(&[&good[..], suffix].concat());
        }
    }
}

#[test]
fn incompatible_options_fail_at_parse_time() {
    use clap::{CommandFactory, error::ErrorKind};
    for flag in [
        "--compression=gzip",
        "--source-encoding=gbk",
        "--source-encoding=utf-8",
    ] {
        for other in [
            "--threads=2",
            "--commit-rows=5",
            "--resume=id",
            "--on-error-limit=commit-prefix",
            "--control=x",
        ] {
            for pair in [[flag, other], [other, flag]] {
                let mut args = vec!["load", "--column=i"];
                if other != "--control=x" {
                    args.extend(["--schema=s", "--table=t"]);
                }
                args.extend(pair);
                let err = crate::Args::command()
                    .try_get_matches_from(args)
                    .unwrap_err();
                assert_eq!(err.kind(), ErrorKind::ArgumentConflict, "{err}");
            }
        }
    }
}
