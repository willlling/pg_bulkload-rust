use postgres::{Config, NoTls};
use std::{
    fs,
    io::{Write, pipe},
    process::{Command, Stdio},
};
use tempfile::tempdir;

#[test]
#[ignore = "requires private cluster created by tests/postgres.sh"]
fn staged_writes() {
    let status = Command::new("python3")
        .arg("tests/staged.py")
        .arg(std::env::var_os("PGTEST_SOCKET").unwrap())
        .arg(env!("CARGO_BIN_EXE_pg-bulkload-rust"))
        .status()
        .unwrap();
    assert!(status.success(), "staged.py failed with {status}");
}

#[test]
#[ignore = "requires private cluster created by tests/postgres.sh"]
fn transaction_outcomes() {
    let socket = std::env::var("PGTEST_SOCKET").unwrap();
    let mut db = Config::new()
        .host_path(&socket)
        .port(55432)
        .user("loader")
        .dbname("postgres")
        .connect(NoTls)
        .unwrap();
    db.batch_execute("CREATE TABLE public.t(id int PRIMARY KEY, p int REFERENCES public.t)")
        .unwrap();
    let run = |input: &str, closed: bool, success: bool| {
        let dir = tempdir().unwrap();
        let log = dir.path().join("rejects");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pg-bulkload-rust"));
        cmd.args([
            "--schema",
            "public",
            "--table",
            "t",
            "--column",
            "id",
            "--column",
            "p",
            "--max-errors",
            "2",
            "--rejects",
        ])
        .arg(&log)
        .env("PGHOST", &socket)
        .env("PGPORT", "55432")
        .env("PGUSER", "loader")
        .env("PGDATABASE", "postgres")
        .env("PGPASSWORD", "synthetic-secret")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped());
        if closed {
            let (reader, writer) = pipe().unwrap();
            drop(reader);
            cmd.stdout(writer);
        }
        let mut child = cmd.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.success(), success, "{out:?}");
        assert!(success || out.stdout.is_empty());
        assert!(fs::read(log).unwrap().is_empty());
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(!err.contains("9123456") && !err.contains("synthetic-secret"));
        err
    };
    let ids = |db: &mut postgres::Client| {
        db.query("SELECT id FROM public.t ORDER BY id", &[])
            .unwrap()
            .iter()
            .map(|r| r.get::<_, i32>(0))
            .collect::<Vec<_>>()
    };
    // One COPY accepts a forward reference. A split must never discard the child.
    run("2,1\n1,\n", false, true);
    assert_eq!(ids(&mut db), [1, 2]);
    db.batch_execute("TRUNCATE public.t").unwrap();
    let prefix: String = (3..4098).map(|i| format!("{i},\n")).collect();
    for input in [
        "2,1\n1,\nbad,\n".to_owned(),
        format!("{prefix}2,1\n1,\n"),
        format!("2,{}1\n1,\n", " ".repeat(2 * 1024 * 1024)),
        format!("{prefix}4098,\n2,1\n1,\nbad,\n"),
    ] {
        let err = run(&input, false, false);
        assert!(
            err.contains("23503") && err.contains("rolled back"),
            "{err}"
        );
        assert!(ids(&mut db).is_empty());
    }
    db.batch_execute(
        "ALTER TABLE public.t ALTER CONSTRAINT t_p_fkey DEFERRABLE INITIALLY DEFERRED",
    )
    .unwrap();
    let err = run("2,9123456\n", false, false);
    assert!(
        err.contains("COMMIT rejected (SQLSTATE 23503)") && err.contains("committed=0"),
        "{err}"
    );
    assert!(ids(&mut db).is_empty());
    let err = run("1,\n", true, true);
    assert!(err.contains("committed=1"), "{err}");
    assert_eq!(ids(&mut db), [1]);

    // Terminate only the loader backend, first during COPY, then during COMMIT.
    db.batch_execute("CREATE FUNCTION public.disconnect_loader() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); PERFORM pg_sleep(1); RETURN NEW; END $$;
        CREATE TRIGGER disconnect BEFORE INSERT ON public.t FOR EACH ROW EXECUTE FUNCTION public.disconnect_loader()").unwrap();
    let err = run("3,\n", false, false);
    assert!(
        err.contains("COPY failed") && err.contains("ROLLBACK unconfirmed"),
        "{err}"
    );
    assert_eq!(ids(&mut db), [1]);
    db.batch_execute(
        "DROP TRIGGER disconnect ON public.t;
        CREATE CONSTRAINT TRIGGER disconnect AFTER INSERT ON public.t DEFERRABLE INITIALLY DEFERRED
        FOR EACH ROW EXECUTE FUNCTION public.disconnect_loader()",
    )
    .unwrap();
    let err = run("4,\n", false, false);
    assert!(
        err.contains("COMMIT outcome unknown") && !err.contains("committed="),
        "{err}"
    );
    assert_eq!(ids(&mut db), [1]);
}
