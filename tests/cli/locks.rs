use postgres::{Config, NoTls};
use std::{
    fs,
    os::unix::process::ExitStatusExt,
    process::Command,
    thread::sleep,
    time::{Duration, Instant},
};
use tempfile::tempdir;

#[test]
#[ignore = "requires private cluster created by tests/postgres.sh"]
fn lock_wait() {
    let socket = std::env::var("PGTEST_SOCKET").unwrap();
    let mut config = Config::new();
    config
        .host_path(&socket)
        .port(55432)
        .user("loader")
        .dbname("postgres");
    let mut holder = config.connect(NoTls).unwrap();
    let mut observer = config.connect(NoTls).unwrap();
    holder
        .batch_execute(
            "CREATE TABLE public.lock_test (id int, note text);
             CREATE ROLE impatient LOGIN;
             GRANT INSERT ON public.lock_test TO impatient;
             ALTER ROLE impatient SET lock_timeout = '750ms'",
        )
        .unwrap();
    let blocker: i32 = holder
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);

    for (user, interrupt, minimum_ms, maximum_ms) in [
        // Connection checks depend on kernel support. Allow the lock timer as fallback.
        ("loader", true, 0, 8000),
        ("loader", false, 4900, 8000),
        ("impatient", false, 700, 3000),
    ] {
        let tmp = tempdir().unwrap();
        let input = tmp.path().join("input");
        let rejects = tmp.path().join("rejects");
        fs::write(&input, "1,first\n2,second\n").unwrap();
        let mut load = Command::new(env!("CARGO_BIN_EXE_pg-bulkload-rust"));
        load.env("PGHOST", &socket)
            .env("PGPORT", "55432")
            .env("PGUSER", user)
            .env("PGDATABASE", "postgres")
            .args([
                "--schema",
                "public",
                "--table",
                "lock_test",
                "--column",
                "id",
                "--column",
                "note",
            ])
            .arg(&input);

        holder
            .batch_execute("TRUNCATE lock_test; INSERT INTO lock_test VALUES (0,'original')")
            .unwrap();
        let mut tx = holder.transaction().unwrap();
        tx.batch_execute("LOCK lock_test IN ACCESS EXCLUSIVE MODE")
            .unwrap();
        let mut start = Instant::now();
        let mut child = load
            .args(["--max-errors", "1", "--rejects"])
            .arg(&rejects)
            .spawn()
            .unwrap();
        let pid: i32 = loop {
            if let Some(row) = observer
                .query_opt(
                    "SELECT pid FROM pg_stat_activity WHERE state='active'
                     AND wait_event_type='Lock' AND wait_event='relation'
                     AND xact_start IS NOT NULL AND query LIKE 'COPY %'
                     AND $1=ANY(pg_blocking_pids(pid))",
                    &[&blocker],
                )
                .unwrap()
            {
                break row.get(0);
            }
            assert!(child.try_wait().unwrap().is_none() && start.elapsed().as_secs() < 5);
            sleep(Duration::from_millis(20));
        };
        if interrupt {
            start = Instant::now();
            assert!(
                Command::new("kill")
                    .arg("-INT")
                    .arg(child.id().to_string())
                    .status()
                    .unwrap()
                    .success()
            );
        }
        loop {
            let gone = observer
                .query_opt("SELECT 1 FROM pg_stat_activity WHERE pid=$1", &[&pid])
                .unwrap()
                .is_none();
            if gone && let Some(status) = child.try_wait().unwrap() {
                assert!(!status.success());
                assert_eq!(status.signal(), interrupt.then_some(2));
                break;
            }
            assert!(start.elapsed().as_millis() < maximum_ms);
            sleep(Duration::from_millis(20));
        }
        eprintln!(
            "holder={blocker} waiter={pid} interrupt={interrupt} gone={:?}",
            start.elapsed()
        );
        assert!(start.elapsed().as_millis() >= minimum_ms);
        assert!(fs::read(&rejects).unwrap().is_empty());
        tx.rollback().unwrap();
        let rows = |db: &mut postgres::Client| {
            db.query("SELECT id,note FROM lock_test ORDER BY id", &[])
                .unwrap()
                .into_iter()
                .map(|r| (r.get::<_, i32>(0), r.get::<_, String>(1)))
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(&mut observer), [(0, "original".into())]);
        fs::remove_file(&rejects).unwrap();
        assert!(load.status().unwrap().success());
        assert_eq!(
            rows(&mut observer),
            [
                (0, "original".into()),
                (1, "first".into()),
                (2, "second".into())
            ]
        );
    }
}
