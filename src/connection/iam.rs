use anyhow::{Result, anyhow, ensure};
use std::{io::Read, os::unix::fs::MetadataExt, path::Path};

const LIMIT: usize = 64 * 1024;

pub(super) fn read(path: &Path) -> Result<String> {
    let file = super::private_file(path, "IAM token")?;
    let meta = file.metadata()?;
    ensure!(
        meta.uid() == rustix::process::geteuid().as_raw()
            && matches!(meta.mode() & 0o7777, 0o400 | 0o600),
        "IAM token file must be owned by the current user with mode 0400 or 0600"
    );
    // Allow CRLF outside the limit. Never truncate a signed token.
    let mut token = String::new();
    file.take((LIMIT + 3) as u64)
        .read_to_string(&mut token)
        .map_err(|_| anyhow!("cannot read IAM token"))?;
    if token.ends_with('\n') {
        token.pop();
        if token.ends_with('\r') {
            token.pop();
        }
    }
    ensure!(
        (1..=LIMIT).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_graphic()),
        "expected one IAM token (1–65536 printable ASCII bytes without spaces)"
    );
    Ok(token)
}

#[test]
fn single_line_without_truncation() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let path = file.path();
    let long = "x".repeat(LIMIT);
    for ending in ["", "\n", "\r\n"] {
        std::fs::write(path, format!("{long}{ending}")).unwrap();
        assert_eq!(read(path).unwrap(), long);
    }
    for bad in [
        "",
        "\n",
        "a\r",
        "a\nb",
        "a\n\n",
        "a\0",
        " a",
        &format!("{long}x\r\n"),
    ] {
        std::fs::write(path, bad).unwrap();
        assert!(read(path).is_err());
    }
}
