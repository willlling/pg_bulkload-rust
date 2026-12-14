use anyhow::{Context, Result, bail, ensure};
use postgres::Config;
use std::{
    io::{BufRead, BufReader, Read},
    path::Path,
};

// Include the line ending in the bound. Never split an oversized record into entries.
const MAX_LINE: u64 = 8192;

pub(super) fn password(path: &Path, host: &str, port: &str, config: &Config) -> Result<String> {
    let db = config.get_dbname().context("set PGDATABASE")?;
    let user = config.get_user().context("set PGUSER")?;
    ensure!(
        !db.is_empty() && !user.is_empty(),
        "PGPASSFILE requires nonempty PGDATABASE and PGUSER"
    );
    let file = super::private_file(path, "PGPASSFILE")?;
    lookup(BufReader::new(file), [host, port, db, user])
}

fn lookup(mut reader: impl BufRead, key: [&str; 4]) -> Result<String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .by_ref()
            .take(MAX_LINE + 1)
            .read_line(&mut line)
            .context("cannot read UTF-8 PGPASSFILE")?;
        if n == 0 {
            bail!("no matching PGPASSFILE entry");
        }
        ensure!(n as u64 <= MAX_LINE, "PGPASSFILE line too long");
        ensure!(!line.contains('\0'), "NUL in PGPASSFILE");
        if !line.starts_with('#')
            && let Some(value) = entry(line.trim_end_matches(['\r', '\n']), key)
        {
            // The caller validates the first match, including an empty password.
            return Ok(value);
        }
    }
}

fn entry(mut line: &str, key: [&str; 4]) -> Option<String> {
    for expected in key {
        if let Some(rest) = line.strip_prefix("*:") {
            line = rest;
        } else {
            let (value, rest) = field(line);
            if value != expected {
                return None;
            }
            line = rest?;
        }
    }
    Some(field(line).0)
}

// Like libpq, consume the character after a backslash literally.
fn field(line: &str) -> (String, Option<&str>) {
    let mut chars = line.chars();
    let mut value = String::new();
    while let Some(c) = chars.next() {
        match c {
            ':' => return (value, Some(chars.as_str())),
            '\\' => value.push(chars.next().unwrap_or('\\')),
            _ => value.push(c),
        }
    }
    (value, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [&str; 4] = ["::1", "5432", "d:b", r"r\ole"];

    #[test]
    fn literal_fields_and_escapes() {
        let line = r"\:\:1:5432:d\:b:r\\ole: a\:b\\c :ignored";
        assert!(entry(line, KEY).as_deref() == Some(r" a:b\c "));
        for i in 0..4 {
            let mut other = KEY;
            other[i] = "other";
            assert!(entry(line, other).is_none());
        }
        assert!(entry(r"*:*:*:\*:x", KEY).is_none());
        assert!(entry("*:*:*:r*", KEY).is_none());
        assert!(entry("*:*:*:*", KEY).is_none());
    }

    #[test]
    fn first_match_and_limits() {
        let data = b"#*:*:*:*:x\r\n\nbad\n*:5432:*:*:\r\n*:*:*:*:next";
        assert!(lookup(&data[..], KEY).unwrap().is_empty());
        assert!(lookup(&b"*:*:*:*:last"[..], KEY).unwrap() == "last");
        for prefix in [vec![b'#'; MAX_LINE as usize + 1], vec![0], vec![0xff]] {
            let input = [prefix.as_slice(), b"\n*:*:*:*:next"].concat();
            assert!(lookup(input.as_slice(), KEY).is_err());
        }
    }
}
