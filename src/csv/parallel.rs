//! Frame on the caller, parse independent segments, consume in submission order.
use super::{Dialect, MAX_BYTES, Records, Row};
use anyhow::{Context, Result, anyhow};
use std::{
    collections::VecDeque,
    fs::File,
    io::BufRead,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::mpsc::{self, Receiver, SyncSender},
    thread::{self, JoinHandle},
};

pub fn open(path: &Path) -> Result<File> {
    const MESSAGE: &str = "--threads requires a regular input file";
    anyhow::ensure!(path.as_os_str() != "-", MESSAGE);
    // Avoid waiting for a writer if the path names a FIFO.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .context(MESSAGE)?;
    anyhow::ensure!(file.metadata()?.is_file(), MESSAGE);
    Ok(file)
}

const TARGET: usize = 256 * 1024;

struct Segment {
    line: u64,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Parsed {
    rows: VecDeque<Row>,
    error: Option<anyhow::Error>,
}

fn parse(segment: Segment, dialect: &Dialect) -> Parsed {
    let mut records = Records::new(segment.bytes.as_slice(), dialect.clone());
    records.line = segment.line;
    let mut result = Parsed::default();
    loop {
        match records.next() {
            Ok(Some(row)) => result.rows.push_back(row),
            Ok(None) => break,
            Err(error) => {
                result.error = Some(error);
                break;
            }
        }
    }
    result
}

struct Worker {
    jobs: SyncSender<Segment>,
    results: Receiver<Parsed>,
    handle: JoinHandle<()>,
}

#[derive(Default)]
struct Pool {
    workers: VecDeque<Worker>,
    pending: usize,
    current: Parsed,
    eof: bool,
    read_error: Option<anyhow::Error>,
}

impl Pool {
    fn start(
        &mut self,
        count: u8,
        parse_job: impl Fn(Segment) -> Parsed + Send + Clone + 'static,
    ) -> Result<()> {
        for i in 0..count {
            let (jobs, input) = mpsc::sync_channel(1);
            let (output, results) = mpsc::sync_channel(1);
            let parse_job = parse_job.clone();
            let handle = thread::Builder::new()
                .name(format!("csv-{i}"))
                .spawn(move || {
                    while let Ok(segment) = input.recv() {
                        if output.send(parse_job(segment)).is_err() {
                            break;
                        }
                    }
                })?;
            self.workers.push_back(Worker {
                jobs,
                results,
                handle,
            });
        }
        Ok(())
    }

    // Each worker owns exactly one slot. Only resubmit after receiving its
    // previous result, so even early COPY failure cannot block a sender.
    fn stop(&mut self) -> Result<()> {
        let mut failed = false;
        for worker in self.workers.drain(..) {
            drop(worker.jobs);
            drop(worker.results);
            failed |= worker.handle.join().is_err();
        }
        if failed {
            return Err(anyhow!("CSV worker panicked"));
        }
        Ok(())
    }

    fn next(&mut self, source: &mut Records<impl BufRead>) -> Result<Option<Row>> {
        loop {
            if let Some(row) = self.current.rows.pop_front() {
                return Ok(Some(row));
            }
            if let Some(error) = self.current.error.take() {
                return Err(error);
            }
            while !self.eof && self.pending < self.workers.len() {
                let segment = frame(source, &mut self.read_error);
                self.eof = self.read_error.is_some() || segment.is_none();
                if let Some(segment) = segment {
                    self.workers[self.pending]
                        .jobs
                        .send(segment)
                        .map_err(|_| anyhow!("CSV worker stopped"))?;
                    self.pending += 1;
                }
            }
            if self.pending == 0 {
                self.stop()?;
                if let Some(error) = self.read_error.take() {
                    return Err(error);
                }
                return Ok(None);
            }
            self.current = self.workers[0]
                .results
                .recv()
                .context("CSV worker stopped")?;
            self.workers.rotate_left(1);
            self.pending -= 1;
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// For valid CSV, quote parity tracks quoted newlines (a doubled quote
// toggles twice). A distinct escape only protects quote or escape inside
// quotes. Leave grammar, UTF-8, BOM and size diagnostics to Records.
fn frame(
    source: &mut Records<impl BufRead>,
    read_error: &mut Option<anyhow::Error>,
) -> Option<Segment> {
    let line = source.line;
    let mut bytes = Vec::with_capacity(TARGET);
    let Dialect { quote, escape, .. } = source.dialect;
    let mut quoted = false;
    let mut escaped = false;
    let mut start = 0;
    let mut rows = 0;
    let mut record_line = line;
    for byte in source.input.by_ref() {
        let c = match byte {
            Ok(c) => c,
            Err(e) => {
                // Preserve earlier rows and never parse a truncated record as EOF.
                *read_error =
                    Some(anyhow!(e).context(format!("CSV starting at line {record_line}")));
                bytes.truncate(start);
                break;
            }
        };
        bytes.push(c);
        if bytes.len() - start > MAX_BYTES {
            // The parser must encounter a fatal error before this cut.
            break;
        }
        if c == b'\n' {
            source.line += 1;
            if !quoted {
                rows += 1;
                if bytes.len() >= TARGET || rows == 4096 {
                    break;
                }
                start = bytes.len();
                record_line = source.line;
            }
        }
        if escaped {
            escaped = false;
        } else if c == quote {
            quoted = !quoted;
        } else if quoted && c == escape {
            escaped = true;
        }
    }
    (!bytes.is_empty()).then_some(Segment { line, bytes })
}

pub struct Input<R: BufRead> {
    source: Records<R>,
    pool: Option<Pool>,
}

impl<R: BufRead> Input<R> {
    pub fn new(source: Records<R>, threads: Option<u8>) -> Result<Self> {
        let mut pool = None;
        if let Some(count) = threads {
            let mut workers = Pool::default();
            let dialect = source.dialect.clone();
            workers.start(count, move |segment| parse(segment, &dialect))?;
            pool = Some(workers);
        }
        Ok(Self { source, pool })
    }
    pub fn next(&mut self) -> Result<Option<Row>> {
        match &mut self.pool {
            None => self.source.next(),
            Some(pool) => pool.next(&mut self.source),
        }
    }
    pub fn recycle(&mut self, rows: impl IntoIterator<Item = Row>) {
        if self.pool.is_none() {
            self.source.recycle(rows);
        }
    }
}

#[cfg(test)]
mod tests;
