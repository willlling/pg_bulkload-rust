use postgres::{Config, NoTls};
use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Command, Output, Stdio},
};
use tempfile::tempdir;

#[path = "cli/budgets.rs"]
mod budgets;

fn cli() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pg-bulkload-rust"));
    cmd.args([
        "--schema", "Test", "--table", "a\"b", "--column", "id", "--column", "note",
    ])
    .env("PGHOST", "invalid")
    .env("PGUSER", "loader")
    .env("PGDATABASE", "postgres")
    .env("PGPORT", "55432");
    cmd
}

#[path = "cli/locks.rs"]
mod locks;

fn feed(cmd: &mut Command, data: &str, success: bool) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(data.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.success(), success, "{out:?}");
    out
}

#[test]
fn pool_scram_requires_online_tcp() {
    for flags in [
        vec!["--pool-scram"],
        vec!["--pool-scram", "--tcp", "--password-env"],
        vec![
            "--pool-scram",
            "--tcp",
            "--password-env",
            "--ca-file",
            "ca",
            "--dry-run",
        ],
        vec![
            "--pool-scram",
            "--pool-scram",
            "--tcp",
            "--password-env",
            "--ca-file",
            "ca",
        ],
    ] {
        let out = cli().env_clear().args(flags).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
}

#[test]
fn offline() {
    let out = feed(cli().arg("--dry-run"), "1,你好\n2,\"a\nb\"\n", true);
    assert_eq!(out.stdout, b"read=2 accepted=2 rejected=0 committed=0\n");
    for bad in ["1\n", "1,\"bad\n", "1,a,b\n"] {
        feed(cli().arg("--dry-run"), bad, false);
    }
    feed(cli().args(["--dry-run", "--header"]), "", false);
    feed(cli().args(["--dry-run", "--delimiter", "\""]), "", false);
    feed(cli().args(["--max-errors", "1"]), "", false);
    feed(&mut cli(), "", false);
}

#[test]
fn client_identity_requires_tcp_pair_and_scram_even_offline() {
    let cert = ["--cert-file", "/missing/cert"];
    let key = ["--key-file", "/missing/key"];
    let tcp = ["--tcp", "--ca-file", "/missing/ca"];
    let offline = || {
        let mut cmd = cli();
        cmd.env_clear().arg("--dry-run");
        cmd
    };
    feed(offline().args(cert).args(key), "", false);
    feed(offline().args(tcp).args(cert).args(key), "", false);
    for one in [cert, key] {
        feed(
            offline().args(tcp).arg("--password-env").args(one),
            "",
            false,
        );
    }
    feed(
        offline()
            .args(tcp)
            .arg("--password-env")
            .args(cert)
            .args(key),
        "1,a\n",
        true,
    );
}

#[test]
fn tcp_options_and_offline_mode() {
    let tcp = ["--tcp", "--ca-file", "/missing/ca"];
    let mut cmd = cli();
    cmd.env_clear().args(tcp).arg("--dry-run");
    let out = feed(
        cmd.args(["--password-file", "/missing/password"]),
        "1,a\n",
        true,
    );
    assert_eq!(out.stdout, b"read=1 accepted=1 rejected=0 committed=0\n");
    feed(
        cli()
            .env_clear()
            .args(tcp)
            .args(["--dry-run", "--password-env"]),
        "1,b\n",
        true,
    );
    for (path, success) in [("/missing/pgpass", true), ("", false)] {
        feed(
            cli()
                .env_clear()
                .env("PGPASSFILE", path)
                .args(tcp)
                .arg("--dry-run"),
            "1,b\n",
            success,
        );
    }
    feed(
        cli()
            .env_clear()
            .env("SSL_CERT_FILE", "/missing/roots")
            .args(["--tcp", "--system-roots", "--password-env", "--dry-run"]),
        "1,b\n",
        true,
    );
    for invalid in [
        vec!["--tcp"],
        vec!["--tcp", "--password-env"],
        tcp.to_vec(),
        vec!["--password-env"],
        vec!["--ca-file", "ca"],
        vec!["--system-roots"],
        vec!["--tcp", "--system-roots"],
        vec![
            "--tcp",
            "--system-roots",
            "--ca-file",
            "ca",
            "--password-env",
        ],
        vec![
            "--tcp",
            "--ca-file",
            "ca",
            "--password-env",
            "--password-file",
            "file",
        ],
    ] {
        feed(cli().env_clear().arg("--dry-run").args(invalid), "", false);
    }
}

#[test]
#[ignore = "requires private cluster created by tests/postgres.sh"]
fn live() {
    let socket = std::env::var("PGTEST_SOCKET").unwrap();
    let mut db = Config::new()
        .host_path(&socket)
        .port(55432)
        .user("loader")
        .dbname("postgres")
        .connect(NoTls)
        .unwrap();
    db.batch_execute(
        r#"CREATE SCHEMA "Test";
        CREATE TABLE "Test"."a""b" (note text, id integer PRIMARY KEY CHECK (id>0))"#,
    )
    .unwrap();
    let count = |c: &mut postgres::Client| {
        c.query_one(r#"SELECT count(*) FROM "Test"."a""b""#, &[])
            .unwrap()
            .get::<_, i64>(0)
    };
    let command = || {
        let mut cmd = cli();
        cmd.env("PGHOST", &socket);
        cmd
    };
    let tmp = tempdir().unwrap();
    let input = tmp.path().join("data.csv");
    fs::write(
        &input,
        "id,note\r\n1,\"你,好\"\"!\r\nx\"\r\n2,\r\n3,\"\"\r\n4,\\.",
    )
    .unwrap();
    feed(
        command().args(["--dry-run", "--header"]).arg(&input),
        "",
        true,
    );
    assert_eq!(count(&mut db), 0);
    feed(command().arg("--header").arg(&input), "", true);
    let rows = db
        .query(r#"SELECT id,note FROM "Test"."a""b" ORDER BY id"#, &[])
        .unwrap();
    let actual: Vec<(i32, Option<&str>)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(
        actual,
        [
            (1, Some("你,好\"!\r\nx")),
            (2, None),
            (3, Some("")),
            (4, Some("\\."))
        ]
    );

    let many: String = (10..5010).map(|i| format!("{i},v\n")).collect();
    feed(&mut command(), &format!("{many}bad,x\n"), false);
    assert_eq!(count(&mut db), 4);
    let log = tmp.path().join("bad");
    let tolerant = |n: &str| {
        let mut c = command();
        c.args(["--max-errors", n, "--rejects"]).arg(&log);
        c
    };
    feed(&mut tolerant("1"), &format!("{many}bad,x\n-1,y\n"), false);
    assert_eq!(count(&mut db), 4);
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), 2);
    feed(&mut tolerant("1"), "", false);
    fs::remove_file(&log).unwrap();
    let out = feed(
        &mut tolerant("3"),
        "5,\"ok\nx\"\nbad,x\n5,y\n6,z\n7\n",
        true,
    );
    assert_eq!(out.stdout, b"read=5 accepted=2 rejected=3 committed=2\n");
    assert_eq!(count(&mut db), 6);
    assert_eq!(
        fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let errors: Vec<serde_json::Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(errors[0]["line"], 3);
    assert_eq!(errors[0]["raw"], "bad,x\n");
    assert!(errors[0]["reason"].as_str().unwrap().contains("22P02"));
    assert!(errors[1]["reason"].as_str().unwrap().contains("23505"));
    assert_eq!(errors[2]["line"], 6);
    fs::remove_file(&log).unwrap();
    let out = feed(&mut tolerant("1"), &format!("bad,x\n{many}"), true);
    assert_eq!(
        out.stdout,
        b"read=5001 accepted=5000 rejected=1 committed=5000\n"
    );
    assert_eq!(count(&mut db), 5006);
    let sum: i64 = db
        .query_one(
            r#"SELECT sum(id) FROM "Test"."a""b" WHERE id>=10 AND note='v'"#,
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(sum, (10..5010).sum::<i64>());
    fs::remove_file(&log).unwrap();
    db.batch_execute(r#"CREATE TABLE "Test".single (v text)"#)
        .unwrap();
    let mut single = Command::new(env!("CARGO_BIN_EXE_pg-bulkload-rust"));
    single
        .args(["--schema", "Test", "--table", "single", "--column", "v"])
        .env("PGHOST", &socket)
        .env("PGUSER", "loader")
        .env("PGDATABASE", "postgres")
        .env("PGPORT", "55432");
    feed(&mut single, "\n\"\"\n\\.\nend\n", true);
    let values = db
        .query(r#"SELECT v FROM "Test".single ORDER BY v NULLS FIRST"#, &[])
        .unwrap();
    assert_eq!(
        values
            .iter()
            .map(|r| r.get::<_, Option<&str>>(0))
            .collect::<Vec<_>>(),
        [None, Some(""), Some("\\."), Some("end")]
    );
    db.batch_execute(r#"CREATE FUNCTION public.stop() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF NEW.id=8 THEN RETURN NULL; END IF;
        RAISE EXCEPTION 'stop' USING ERRCODE='53100'; END $$;
        CREATE TRIGGER stop BEFORE INSERT ON "Test"."a""b" FOR EACH ROW EXECUTE FUNCTION public.stop()"#).unwrap();
    for data in ["8,x\n", "9,x\n"] {
        feed(&mut tolerant("10"), data, false);
        assert_eq!(fs::read(&log).unwrap(), b"");
        fs::remove_file(&log).unwrap();
    }
    assert_eq!(count(&mut db), 5006);
    db.batch_execute(r#"DROP TRIGGER stop ON "Test"."a""b""#)
        .unwrap();
    let full: String = (6000..10096).map(|i| format!("{i},old\n")).collect();
    let data = format!("{full}bad,\"x\r\ny\"\r\n10096\n10097,\"\"\n10098,\n");
    feed(&mut command(), &data, false);
    assert_eq!(count(&mut db), 5006);
    let out = feed(&mut tolerant("2"), &data, true);
    assert_eq!(
        out.stdout,
        b"read=4100 accepted=4098 rejected=2 committed=4098\n"
    );
    let rejected: Vec<serde_json::Value> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(rejected.len(), 2);
    assert_eq!(rejected[0]["line"], 4097);
    assert_eq!(rejected[0]["raw"], "bad,\"x\r\ny\"\r\n");
    assert_eq!(rejected[1]["line"], 4099);
    assert_eq!(rejected[1]["raw"], "10096\n");
    let exact: bool = db
        .query_one(
            r#"SELECT count(*) = 4098 AND bool_and(note IS NOT DISTINCT FROM
           CASE WHEN id < 10096 THEN 'old' WHEN id = 10097 THEN '' END)
           FROM "Test"."a""b" WHERE id >= 6000"#,
            &[],
        )
        .unwrap()
        .get(0);
    assert!(exact);
}

#[path = "cli/control.rs"]
mod control;

#[path = "cli/parallel.rs"]
mod parallel;
