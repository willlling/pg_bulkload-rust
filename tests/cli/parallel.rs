use super::*;

#[test]
fn invalid_before_connect() {
    for args in [
        vec!["--threads", "0"],
        vec!["--threads", "1"],
        vec!["--threads", "9"],
        vec!["--threads", "2", "-"],
        vec!["--threads", "4", "/dev/null"],
        vec!["--threads", "2", "--control", "missing"],
    ] {
        let out = cli().args(args).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--threads"));
    }
}

#[test]
#[ignore = "requires tests/postgres.sh"]
fn ordered_copy_and_rollback() {
    let socket = std::env::var("PGTEST_SOCKET").unwrap();
    let mut db = Config::new()
        .host_path(&socket)
        .port(55432)
        .user("loader")
        .dbname("postgres")
        .connect(NoTls)
        .unwrap();
    db.batch_execute(
        "CREATE TABLE public.parallel_rows (
        seq bigint GENERATED ALWAYS AS IDENTITY, id int, note text,
        xid bigint DEFAULT txid_current())",
    )
    .unwrap();
    let dir = tempdir().unwrap();
    let file = dir.path().join("input");
    let log = dir.path().join("rejects");
    let prefix = format!(
        "id,note\r\n{}",
        (1..=8200)
            .map(|i| format!("{i},\"中\r\nx\"\r\n"))
            .collect::<String>()
    );
    let import = |tail: &str, reject: bool| {
        fs::write(&file, format!("{prefix}{tail}")).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pg-bulkload-rust"));
        cmd.args([
            "--threads",
            "4",
            "--schema",
            "public",
            "--table",
            "parallel_rows",
            "--column",
            "id",
            "--column",
            "note",
            "--header",
        ])
        .env("PGHOST", &socket)
        .env("PGPORT", "55432")
        .env("PGUSER", "loader")
        .env("PGDATABASE", "postgres")
        .arg(&file);
        if reject {
            cmd.args(["--max-errors", "2", "--rejects"]).arg(&log);
        }
        cmd.output().unwrap()
    };
    let tail = format!("bad,x\n{}", "2,x\n".repeat(25000));
    let out = import(&tail, false);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("rolled back, committed=0"));
    for (bad, message) in [
        ("bad,x\n", "22P02"),
        ("1,\"open", "CSV starting at line 16402"),
        ("1\n", "line 16402: expected 2 fields"),
    ] {
        let out = import(bad, false);
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success()
                && error.contains(message)
                && error.contains("rolled back, committed=0"),
            "{error}"
        );
        assert_eq!(
            db.query_one("SELECT count(*) FROM public.parallel_rows", &[])
                .unwrap()
                .get::<_, i64>(0),
            0
        );
    }
    db.batch_execute("TRUNCATE public.parallel_rows RESTART IDENTITY")
        .unwrap();
    let out = import("bad,\"a\nb\"\n1\n8201,\n8202,\"\"", true);
    assert!(out.status.success(), "{out:?}");
    let lines: Vec<_> = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|s| {
            serde_json::from_str::<serde_json::Value>(s).unwrap()["line"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(lines, [16402, 16404]);
    // Savepoint retries can advance the identity sequence.
    let ok: bool = db
        .query_one(
            r"SELECT count(*)=8202 AND count(DISTINCT xid)=1 AND
        bool_and(id = n AND note IS NOT DISTINCT FROM
          CASE WHEN id <= 8200 THEN E'中\r\nx' WHEN id=8202 THEN '' END)
        FROM (SELECT *, row_number() over (ORDER BY seq) n FROM public.parallel_rows) t",
            &[],
        )
        .unwrap()
        .get(0);
    assert!(ok);
}
