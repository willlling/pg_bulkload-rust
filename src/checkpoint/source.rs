use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, Metadata, OpenOptions},
    io::{self, Read, Seek},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

// Verify whole blocks before exposing any of their bytes to the CSV parser.
// Metadata checks also catch replacement or edits to already buffered blocks.
pub(super) struct Source {
    file: File,
    hashes: Vec<[u8; 32]>,
    block: Vec<u8>,
    index: usize,
    pos: usize,
}

impl Source {
    pub fn open(path: &Path) -> Result<(Self, Metadata, Vec<u8>)> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let initial = file.metadata()?;
        ensure!(initial.is_file(), "regular file required");
        let mut source = Self {
            file,
            hashes: vec![],
            block: vec![0; 4 * 1024 * 1024],
            index: 0,
            pos: 0,
        };
        let mut digest = Sha256::new();
        loop {
            let n = source.fill()?;
            if n == 0 {
                break;
            }
            let data = &source.block[..n];
            digest.update(data);
            source.hashes.push(Sha256::digest(data).into());
        }
        source.file.rewind()?;
        source.pos = source.block.len();
        ensure!(same(&initial, &source.file.metadata()?), "source changed");
        Ok((source, initial, digest.finalize().to_vec()))
    }

    fn fill(&mut self) -> io::Result<usize> {
        let mut n = 0;
        while n < self.block.len() {
            let read = self.file.read(&mut self.block[n..])?;
            if read == 0 {
                break;
            }
            n += read;
        }
        Ok(n)
    }
}

pub(super) fn same(a: &Metadata, b: &Metadata) -> bool {
    (
        a.dev(),
        a.ino(),
        a.len(),
        a.mtime(),
        a.mtime_nsec(),
        a.ctime(),
        a.ctime_nsec(),
    ) == (
        b.dev(),
        b.ino(),
        b.len(),
        b.mtime(),
        b.mtime_nsec(),
        b.ctime(),
        b.ctime_nsec(),
    )
}

impl Read for Source {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.block.len() {
            let n = self.fill()?;
            if n == 0 && self.index == self.hashes.len() {
                return Ok(0);
            }
            let hash: [u8; 32] = Sha256::digest(&self.block[..n]).into();
            if self.hashes.get(self.index) != Some(&hash) {
                return Err(io::Error::other("source changed"));
            }
            self.block.truncate(n);
            self.index += 1;
            self.pos = 0;
        }
        let n = (&self.block[self.pos..]).read(out)?;
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn changed_block_never_reaches_the_parser() {
    use std::{io::Write, os::unix::fs::FileExt};
    let mut input = tempfile::NamedTempFile::new().unwrap();
    let block = vec![b'x'; 4 * 1024 * 1024];
    input.write_all(&block).unwrap();
    input.write_all(b"abc").unwrap();
    let (mut reader, _, _) = Source::open(input.path()).unwrap();
    input.as_file().write_at(b"z", block.len() as u64).unwrap();
    let mut data = Vec::new();
    assert!(reader.read_to_end(&mut data).is_err());
    assert_eq!(data.len(), block.len());
    assert!(data == block);
}
