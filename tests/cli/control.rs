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
        ("OFFSET=2\nLOAD=1", "\"a\nb\"\n1,好\n\"broken", 1),
        ("SKIP=2", "1,a\n2,b", 0),
        ("SKIP=2", "1,\"a\nb\"", 0),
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
    fs::write(&path, format!("{STDIN}OFFSET=2\nLOAD=2")).unwrap();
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
    'cases: for (skip, limit, data) in [
        (0, 0, ""),
        (0, 1, "1,\"a\nb\"\n"),
        (2, 1, "1,\"a\nb\"\n2,c\n"),
    ] {
        fs::write(&path, format!("{STDIN}SKIP={skip}\nLIMIT={limit}")).unwrap();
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
        r#"NULL="secret\\N""#,
        r#"NULL="secret\\\N""#,
        r#"NULL="secret\""#,
        r#"NULL="secret\"a""#,
        r#"NULL="secret""b""#,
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
        "QUOTE=|",
        "LIMIT=0",
        "LOAD=18446744073709551615",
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
        r#""da""ta""#,
        r#""da\\ta""#,
        r#""da\"ta""#,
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
delimiter = ";"
quote = "'"
escape = \
null = "N#A"
skip = 2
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
    fs::write(&path, format!("{STDIN}SKIP=2\nLIMIT=INFINITE")).unwrap();
    let out = feed(
        live().args(["--max-errors", "1", "--rejects"]).arg(&log),
        "\"x\ny\"\n6,ok\nbad,data\n7,\n",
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

// pg_bulkload 3.1.23 BUFFERED migration cases. Reuse each input in preview
// and check the stored values independently on the private test connection.
#[test]
#[ignore = "requires private cluster created by tests/postgres.sh"]
fn buffered_boundaries() {
    let socket = std::env::var("PGTEST_SOCKET").unwrap();
    let mut db = Config::new()
        .host_path(&socket)
        .port(55432)
        .user("loader")
        .dbname("postgres")
        .connect(NoTls)
        .unwrap();
    db.batch_execute("CREATE TABLE public.compat (id int PRIMARY KEY, note text)")
        .unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("compat.ctl");
    let log = dir.path().join("rejects");
    let setup = |options: &str| {
        fs::write(
            &path,
            format!("WRITER=BUFFERED\nINPUT=stdin\nOUTPUT=public.compat\n{options}"),
        )
        .unwrap();
    };
    let live = || {
        let mut cmd = command(&path);
        cmd.env("PGHOST", &socket)
            .env("PGPORT", "55432")
            .env("PGUSER", "loader")
            .env("PGDATABASE", "postgres");
        cmd
    };
    let mut stored = || {
        db.query("SELECT id,note FROM public.compat ORDER BY id", &[])
            .unwrap()
            .into_iter()
            .map(|r| (r.get::<_, i32>(0), r.get::<_, Option<String>>(1)))
            .collect::<Vec<_>>()
    };
    let multiline = "1,\"a\nb\"\n2,c\n3,d";
    for (options, data, reason) in [
        (r#"NULL="\\N""#, "1,\\N\n2,\\\\N\n", "backslash"),
        (
            "QUOTE=|\nESCAPE=|\nNULL=\"a\"\"b\"",
            "1,a\"b\n2,ab\n",
            "embedded quote",
        ),
        ("SKIP=2\nLIMIT=1", "1,\"a\rb\"\n2,c\n3,d\n", "bare CR"),
        (
            "OFFSET=3\nLOAD=1",
            "0,a\r\n1,\"a\r\r\nb\"\n2,c\n3,d",
            "bare CR",
        ),
        ("QUOTE=|", "1,|a||b|", "ESCAPE"),
        ("QUOTE=|", "1,|a\"\"b|", "ESCAPE"),
        ("SKIP=1\nLIMIT=1", multiline, "SKIP"),
        ("OFFSET=1", "1,\"a\r\nb\"\r\n2,c", "SKIP"),
        ("SKIP=1", "1,\"bad", "unclosed quoted field"),
    ] {
        setup(options);
        let mut preview = command(&path);
        preview.arg("--dry-run");
        for mut cmd in [preview, live()] {
            let out = preloaded(&mut cmd, data.as_bytes(), false);
            assert_eq!(out.status.code(), Some(1));
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(reason),
                "{out:?}"
            );
        }
        assert!(stored().is_empty());
    }
    setup("LIMIT=2");
    for (data, state) in [("1,a\nbad,x\n2,b", "22P02"), ("1,a\n1,x\n2,b", "23505")] {
        let preview = feed(command(&path).arg("--dry-run"), data, true);
        assert_eq!(
            preview.stdout,
            b"read=2 accepted=2 rejected=0 committed=0\n"
        );
        let out = preloaded(
            live().args(["--max-errors", "1", "--rejects"]).arg(&log),
            data.as_bytes(),
            false,
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("LIMIT=INFINITE"));
        assert!(!log.exists());
        let out = feed(&mut live(), data, false);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(state),
            "{out:?}"
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(stored().is_empty());
    }
    let mut expected = Vec::new();
    for (options, data, rows) in [
        (
            r#"NULL="\N" # literal"#,
            "17,\\N\n18,\\\\N\n19,\"\\N\"",
            vec![(17, None), (18, Some(r"\\N")), (19, Some(r"\N"))],
        ),
        (
            "QUOTE=|\nESCAPE=|\nNULL=ab",
            "20,a\"b\n21,ab",
            vec![(20, Some("a\"b")), (21, None)],
        ),
        (
            "SKIP=0\nLIMIT=1",
            "22,\"a\rb\"\n23,x",
            vec![(22, Some("a\rb"))],
        ),
        ("SKIP=2\nLIMIT=1", multiline, vec![(2, Some("c"))]),
        (
            "NULL=\"\"",
            "15,\n16,\"\"",
            vec![(15, None), (16, Some(""))],
        ),
        (
            "OFFSET=2\nLOAD=1",
            "1,\"a\r\nb\"\r\n3,d\r\n4,e",
            vec![(3, Some("d"))],
        ),
        ("SKIP=0\nLIMIT=1", multiline, vec![(1, Some("a\nb"))]),
        (
            "QUOTE=|\nESCAPE=|",
            "4,|a||b|\n5,|a\"\"b|",
            vec![(4, Some("a|b")), (5, Some("a\"\"b"))],
        ),
        (
            "NULL='NA'",
            "6,NA\n7,'NA'\n8,\"'NA'\"",
            vec![(6, Some("NA")), (7, None), (8, Some("'NA'"))],
        ),
        (
            "NULL=\"NA\"",
            "9,NA\n10,\"NA\"\n11,",
            vec![(9, None), (10, Some("NA")), (11, Some(""))],
        ),
        (
            "NULL=NA",
            "12,NA\n13,'NA'",
            vec![(12, None), (13, Some("'NA'"))],
        ),
    ] {
        setup(options);
        let preview = feed(command(&path).arg("--dry-run"), data, true);
        assert_eq!(
            preview.stdout,
            format!("read={0} accepted={0} rejected=0 committed=0\n", rows.len()).as_bytes()
        );
        assert_eq!(stored(), expected);
        feed(&mut live(), data, true);
        expected.extend(
            rows.into_iter()
                .map(|(id, note)| (id, note.map(str::to_owned))),
        );
        expected.sort();
        assert_eq!(stored(), expected);
    }
    setup("LIMIT=INFINITE");
    let out = feed(
        live().args(["--max-errors", "2", "--rejects"]).arg(&log),
        "1,overwrite\nbad,x\n14,ok",
        true,
    );
    assert_eq!(out.stdout, b"read=3 accepted=1 rejected=2 committed=1\n");
    expected.push((14, Some("ok".into())));
    expected.sort();
    assert_eq!(stored(), expected);
}
