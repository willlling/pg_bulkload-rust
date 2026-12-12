use super::{Command, Config, NoTls, Stdio, Write, feed, fs, tempdir};
use std::{io::pipe, os::unix::fs::symlink, path::Path, process::Output, thread, time::Duration};

const STDIN: &str = "WRITER=BUFFERED\nINPUT=stdin\nOUTPUT=public.ctl\n";

fn command(path: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pg-bulkload-rust"));
    cmd.env_clear()
        .arg("--control")
        .arg(path)
        .args(["--column", "id", "--column", "note"]);
    cmd
}

// LIMIT=0 and invalid controls can exit before the parent gets to write.
// Queue these tiny fixtures while we still own the read end.
fn preloaded(cmd: &mut Command, data: &[u8], success: bool) -> Output {
    assert!(data.len() <= 512);
    let (reader, mut writer) = pipe().unwrap();
    writer.write_all(data).unwrap();
    drop(writer);
    let out = cmd.stdin(reader).output().unwrap();
    assert_eq!(out.status.success(), success, "{out:?}");
    out
}

#[test]
fn offline_windows() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("load.ctl");
    fs::write(&path, format!("{STDIN}SKIP=1\nLIMIT=0")).unwrap();
    let out = preloaded(command(&path).arg("--dry-run"), b"\"broken", true);
    assert_eq!(out.stdout, b"read=0 accepted=0 rejected=0 committed=0\n");

    for (options, data, count) in [
        ("SKIP=0\nLIMIT=INFINITE", "1,ok\n2,ok", 2),
        ("OFFSET=1\nLOAD=1", "\"a\nb\"\n1,好\n\"broken", 1),
        ("SKIP=2", "1,a\n2,b", 0),
        ("SKIP=18446744073709551615", "1,a", 0),
    ] {
        fs::write(&path, format!("{STDIN}{options}")).unwrap();
        let out = feed(command(&path).arg("--dry-run"), data, true);
        assert_eq!(
            out.stdout,
            format!("read={count} accepted={count} rejected=0 committed=0\n").as_bytes()
        );
    }
    // The same malformed tail must fail when it falls inside the window.
    fs::write(&path, format!("{STDIN}OFFSET=1\nLOAD=2")).unwrap();
    let out = feed(
        command(&path).arg("--dry-run"),
        "\"a\nb\"\n1,好\n\"broken",
        false,
    );
    let msg = String::from_utf8(out.stderr).unwrap();
    assert!(
        msg.contains("CSV starting at line 4") && msg.contains("unclosed quoted field"),
        "{msg}"
    );
    let out = feed(command(&path).arg("--dry-run"), "\"broken", false);
    assert!(String::from_utf8_lossy(&out.stderr).contains("CSV starting at line 1"));
}

#[test]
fn bounded_pipe_does_not_wait_for_eof() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("load.ctl");
    'cases: for (limit, data) in [(0, ""), (1, "1,\"a\nb\"\n")] {
        fs::write(&path, format!("{STDIN}LIMIT={limit}")).unwrap();
        let mut child = command(&path)
            .arg("--dry-run")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut writer = child.stdin.take().unwrap();
        writer.write_all(data.as_bytes()).unwrap();
        for _ in 0..500 {
            if child.try_wait().unwrap().is_some() {
                let out = child.wait_with_output().unwrap();
                assert!(out.status.success());
                assert_eq!(
                    out.stdout,
                    format!("read={limit} accepted={limit} rejected=0 committed=0\n").as_bytes()
                );
                continue 'cases;
            }
            thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("LIMIT={limit} waited for EOF");
    }
}

#[test]
fn invalid_controls_fail_before_connect_without_echo() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("load.ctl");
    let rejects = dir.path().join("rejects");
    fs::write(&path, STDIN).unwrap();
    fs::hard_link(&path, dir.path().join("alias")).unwrap();
    fs::write(dir.path().join("data"), "bad").unwrap();
    symlink("data", dir.path().join("link")).unwrap();
    symlink(".", dir.path().join("sub")).unwrap();
    let check = |data: &[u8]| {
        fs::write(&path, data).unwrap();
        let out = command(&path)
            .args(["--max-errors", "1", "--rejects"])
            .arg(&rejects)
            .output()
            .unwrap();
        let msg = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success()
                && !msg.is_empty()
                && !msg.contains("PGHOST")
                && !msg.contains("secret"),
            "{msg}"
        );
        assert!(!rejects.exists());
    };
    for extra in [
        "type=fixed",
        "TYPE=FUNCTION",
        "encoding=secret",
        "type=csv\nTyPe=csv",
        "input=secret",
        "INFILE=secret",
        "TABLE=secret",
        "loader=buffered",
        "skip=0\noffset=1",
        "LOAD=0\nLIMIT=1",
        "SKIP=-1",
        "LIMIT=18446744073709551616",
        "delimiter=;;",
        "delimiter='\"'",
        "escape=,",
        "null=','",
        "null='secret' tail",
        "NULL=\"secret",
        "TRUNCATE=YES",
        "FILTER=secret()",
        "PASSWORD=secret",
        "secret=value",
        "PGHOST=secret",
        "LOGFILE=secret",
        "TYPE=CSV;secret",
        "secret",
    ] {
        check(format!("{STDIN}{extra}").as_bytes());
    }
    for writer in ["", "WRITER=DIRECT", "LOADER=PARALLEL", "WRITER=BINARY"] {
        check(format!("INPUT=stdin\nTABLE=a.b\n{writer}").as_bytes());
    }
    for table in [
        "a",
        "a.b.c",
        "a.b;secret",
        "a.secret()",
        "a.B",
        "a.\"secret\"",
    ] {
        check(format!("INPUT=stdin\nWRITER=BUFFERED\nTABLE={table}").as_bytes());
    }
    for input in [
        "/secret",
        "../secret",
        "link",
        "sub/data",
        "alias",
        "load.ctl",
        ".",
        "-",
        "secret()",
        "|secret",
        "$(secret)",
    ] {
        check(format!("INPUT={input}\nWRITER=BUFFERED\nTABLE=a.b").as_bytes());
    }
    check(b"\xff");
    check(&vec![b'#'; 65537]);
    fs::write(&path, STDIN).unwrap();
    for args in [
        &["--schema", "public"][..],
        &["--table", "ctl"],
        &["-"],
        &["--header"],
        &["--null", ""],
        &["--delimiter", ","],
        &["--quote", "\""],
        &["--escape", "\""],
    ] {
        let out = command(&path).arg("--dry-run").args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
    let out = command(&path)
        .args(["--max-errors", "1", "--rejects"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("rejects path"));
}

#[test]
#[ignore = "requires private cluster created by tests/postgres.sh"]
fn control_live() {
    let socket = std::env::var("PGTEST_SOCKET").unwrap();
    let mut db = Config::new()
        .host_path(&socket)
        .port(55432)
        .user("loader")
        .dbname("postgres")
        .connect(NoTls)
        .unwrap();
    db.batch_execute("CREATE TABLE public.ctl (note text, id int PRIMARY KEY)")
        .unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("load.ctl");
    let live = || {
        let mut cmd = command(&path);
        cmd.env("PGHOST", &socket)
            .env("PGPORT", "55432")
            .env("PGUSER", "loader")
            .env("PGDATABASE", "postgres");
        cmd
    };
    fs::create_dir(dir.path().join("files")).unwrap();
    fs::write(
        dir.path().join("files/数 #1.csv"),
        "'multi\nline'\n1;'你\\'好\n世界'\n2;N#A\n3;''\n4;'N#A'\n5;\n6;'bad",
    )
    .unwrap();
    let control = r#"# migration
type = csv
loader = buffered
infile = "files/数 #1.csv" # client
table = public.ctl
encoding = UTF8
delimiter = ';'
quote = ''''
escape = '\'
null = 'N#A'
skip = 1
limit = 5
"#;
    fs::write(&path, control).unwrap();
    let out = feed(&mut live(), "", true);
    assert_eq!(out.stdout, b"read=5 accepted=5 rejected=0 committed=5\n");
    let rows = db
        .query("SELECT note FROM public.ctl ORDER BY id", &[])
        .unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| r.get::<_, Option<&str>>(0))
            .collect::<Vec<_>>(),
        [Some("你'好\n世界"), None, Some(""), Some("N#A"), Some("")]
    );
    let log = dir.path().join("rejects");
    fs::write(&path, format!("{STDIN}SKIP=1\nLIMIT=3")).unwrap();
    let out = feed(
        live().args(["--max-errors", "1", "--rejects"]).arg(&log),
        "\"x\ny\"\n6,ok\nbad,data\n7,\n8,later",
        true,
    );
    assert_eq!(out.stdout, b"read=3 accepted=2 rejected=1 committed=2\n");
    assert!(fs::read_to_string(log).unwrap().contains("\"line\":4"));
    fs::write(&path, STDIN).unwrap();
    feed(&mut live(), "8,a\n9,b\nwrong", false);
    let log = dir.path().join("over-limit");
    let out = feed(
        live().args(["--max-errors", "1", "--rejects"]).arg(&log),
        "8,ok\nwrong\nwrong\n",
        false,
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("error limit exceeded"));
    assert_eq!(fs::read_to_string(log).unwrap().lines().count(), 2);
    let invalid_log = dir.path().join("invalid");
    for bad in [
        "TRUNCATE=YES",
        "ENCODING=LATIN1",
        "TABLE=a.b",
        "FILTER=secret()",
    ] {
        fs::write(&path, format!("{STDIN}{bad}")).unwrap();
        let out = preloaded(
            live()
                .args(["--max-errors", "1", "--rejects"])
                .arg(&invalid_log),
            b"8,ok\n",
            false,
        );
        assert!(!out.stderr.is_empty());
        assert!(!invalid_log.exists());
    }
    assert_eq!(
        db.query_one("SELECT count(*) FROM public.ctl", &[])
            .unwrap()
            .get::<_, i64>(0),
        7
    );
}
