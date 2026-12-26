use super::*;
use std::{
    io::{self, BufReader, Read},
    sync::{Arc, Barrier},
};

fn dialect() -> Dialect {
    Dialect::new(',', '"', None, "NULL".into()).unwrap()
}

fn compare(data: &[u8], dialect: Dialect) {
    let mut serial = Records::new(data, dialect.clone());
    let mut parallel = Input::new(
        Records::new(BufReader::with_capacity(7, data), dialect),
        Some(3),
    )
    .unwrap();
    loop {
        match (serial.next(), parallel.next()) {
            (Ok(Some(a)), Ok(Some(b))) => {
                assert_eq!(
                    (a.raw, a.copy, a.width, a.line),
                    (b.raw, b.copy, b.width, b.line)
                );
            }
            (Err(a), Err(b)) => {
                assert_eq!(format!("{a:#}"), format!("{b:#}"));
                break;
            }
            (Ok(None), Ok(None)) => break,
            _ => panic!("different parser outcomes"),
        }
    }
}

#[test]
fn boundaries() {
    let prefix = "a,NULL\r\n".repeat(4096);
    for suffix in [
        "\u{feff}x,中",
        "1,\"ab\rc\nd\r\ne\"\"x\"\r\n2,\"NULL\"",
        "1,\"x",
        "1,x\"\n",
        "a,\0",
        "x\ry",
        "x,\"a\"b\n",
    ] {
        compare(format!("{prefix}{suffix}").as_bytes(), dialect());
    }
    compare(&[prefix.as_bytes(), b"x,\xff"].concat(), dialect());
    compare(b"\xef\xbb\xbf1,2", dialect());
    for escape in ['\\', '\''] {
        let d = Dialect::new(';', '\'', Some(escape), "NULL".into()).unwrap();
        let text = format!(
            "'{}{escape}'中\r\n{escape}{escape}\n{escape}z';NULL\r\n'';'NULL'",
            "x".repeat(TARGET - 2)
        );
        compare(text.as_bytes(), d);
    }
    compare(
        format!("{}\n{}", "a,".repeat(20000), "x".repeat(MAX_BYTES)).as_bytes(),
        dialect(),
    );
    compare(&vec![b'a'; MAX_BYTES + 1], dialect());
}

#[test]
fn ordered_error_after_header_and_complete_batches() {
    let data = b"id,note\r\n1,\"a\r\nb\"\r\n2,NULL\r\n3,\"\"\r\n4,\xe9\x9b\xaa\r\n5,\"x";
    for threads in [None, Some(2), Some(8)] {
        let mut records = Records::new(data.as_slice(), dialect());
        assert_eq!(records.next().unwrap().unwrap().width, 2);
        let mut input = Input::new(records, threads).unwrap();
        for line in [2, 4, 5, 6] {
            assert_eq!(input.next().unwrap().unwrap().line, line);
        }
        assert_eq!(
            input.next().err().unwrap().to_string(),
            "CSV starting at line 7"
        );
    }
}

#[test]
fn concurrent_jobs_then_worker_failure() {
    let mut pool = Pool::default();
    let barrier = Arc::new(Barrier::new(2));
    pool.start(2, move |job| {
        barrier.wait();
        assert_eq!(job.line, 1, "injected worker failure");
        parse(job, &dialect())
    })
    .unwrap();
    let data = "x\n".repeat(4100);
    let mut source = Records::new(data.as_bytes(), dialect());
    for i in 1..=4096 {
        assert_eq!(pool.next(&mut source).unwrap().unwrap().line, i);
    }
    assert!(pool.next(&mut source).is_err());
    assert!(pool.stop().is_err());
    assert!(pool.workers.is_empty());
}

#[test]
fn read_error_after_complete_rows() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("read failed"))
        }
    }
    let data = b"x\n\"a\nb\"\npartial".as_slice().chain(Broken);
    let mut input = Input::new(Records::new(BufReader::new(data), dialect()), Some(2)).unwrap();
    for line in [1, 2] {
        assert_eq!(input.next().unwrap().unwrap().line, line);
    }
    let err = input.next().err().unwrap();
    assert_eq!(format!("{err:#}"), "CSV starting at line 4: read failed");
}
