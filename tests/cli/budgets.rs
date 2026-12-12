use super::*;
use serde_json::Value;

#[test]
fn invalid_budgets_fail_before_connecting() {
    for flags in [
        vec!["--max-data-errors", "1"],
        vec!["--max-duplicate-errors", "1"],
        vec!["--rejects", "log"],
        vec!["--max-data-errors", "-1", "--rejects", "log"],
        vec![
            "--max-errors",
            "1",
            "--max-data-errors",
            "0",
            "--rejects",
            "log",
        ],
        vec![
            "--max-errors",
            "1",
            "--max-duplicate-errors",
            "1",
            "--rejects",
            "log",
        ],
        vec!["--dry-run", "--max-data-errors", "1", "--rejects", "log"],
    ] {
        let out = feed(cli().args(flags), "", false);
        assert_eq!(out.status.code(), Some(2), "{out:?}");
    }
}

fn contents(db: &mut postgres::Client, table: &str) -> Vec<(i32, String)> {
    db.query(
        &format!("SELECT id, note::text FROM public.{table} ORDER BY id"),
        &[],
    )
    .unwrap()
    .iter()
    .map(|row| (row.get(0), row.get(1)))
    .collect()
}

#[test]
#[ignore = "requires tests/postgres.sh"]
fn separate_limits() {
    let socket = std::env::var("PGTEST_SOCKET").unwrap();
    let mut db = Config::new()
        .host_path(&socket)
        .port(55432)
        .user("loader")
        .dbname("postgres")
        .connect(NoTls)
        .unwrap();
    db.batch_execute("
        CREATE TABLE budgets(id int PRIMARY KEY, note text);
        CREATE UNIQUE INDEX by_note ON budgets(note);
        INSERT INTO budgets VALUES (0,'old');
        CREATE TABLE parents(id int PRIMARY KEY, note int REFERENCES parents);
        CREATE TABLE late(id int, note text UNIQUE DEFERRABLE INITIALLY DEFERRED);
        CREATE TABLE recheck(id int UNIQUE DEFERRABLE INITIALLY IMMEDIATE, note text);
        CREATE TABLE synthetic(id int, note text);
        CREATE FUNCTION public.fake_duplicate() RETURNS trigger LANGUAGE plpgsql AS $$
          BEGIN RAISE EXCEPTION 'secret' USING ERRCODE='23505'; END $$;
        CREATE TRIGGER fake BEFORE INSERT ON synthetic FOR EACH ROW EXECUTE FUNCTION public.fake_duplicate();
    ").unwrap();
    let tmp = tempdir().unwrap();
    let log = tmp.path().join("rejects");
    let run = |table: &str, flags: &[&str], data: &str, success| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pg-bulkload-rust"));
        cmd.env_clear()
            .env("PGHOST", &socket)
            .env("PGPORT", "55432")
            .env("PGUSER", "loader")
            .env("PGDATABASE", "postgres")
            .env("PGPASSWORD", "secret-password")
            .args([
                "--schema", "public", "--table", table, "--column", "id", "--column", "note",
            ])
            .args(flags)
            .arg("--rejects")
            .arg(&log);
        let out = feed(&mut cmd, data, success);
        if !success {
            assert!(out.stdout.is_empty());
        }
        let text = fs::read_to_string(&log).unwrap();
        assert_eq!(
            fs::metadata(&log).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_file(&log).unwrap();
        for bytes in [&out.stdout[..], &out.stderr, text.as_bytes()] {
            assert!(!String::from_utf8_lossy(bytes).contains("secret"));
        }
        let entries: Vec<Value> = text
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        for entry in &entries {
            assert!(entry.get("raw").is_none());
            assert_eq!(entry.as_object().unwrap().len(), 5);
        }
        (out, entries)
    };
    let dup = ["--max-duplicate-errors", "1"];
    let data = ["--max-data-errors", "1"];
    let both = ["--max-duplicate-errors", "3", "--max-data-errors", "2"];
    let old = vec![(0, "old".to_owned())];
    let many: String = (1..=4096).map(|i| format!("{i},v{i}\n")).collect();
    for (flags, tail, category, count) in [
        (&dup, "1,secret\nsecret,x\n", "data", 1),
        (&data, "secret,x\n1,secret\n", "duplicate", 1),
        (&dup, "1,secret\n0,secret\n", "duplicate", 2),
        (&data, "secret,x\nsecret\n", "data", 2),
    ] {
        let (_, entries) = run("budgets", flags, &format!("{many}{tail}"), false);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1]["category"], category);
        assert_eq!(entries[1]["count"], count);
        assert_eq!(entries[1]["record"], 4098);
        assert_eq!(contents(&mut db, "budgets"), old);
    }
    let (out, entries) = run(
        "budgets",
        &both,
        &format!("{many}1,\"secret\nx\"\nsecret,x\n0,secret\nsecret\n4097,v2\n4097,last\n"),
        true,
    );
    assert_eq!(
        out.stdout,
        b"read=4102 accepted=4097 rejected=5 committed=4097\n"
    );
    let expected = [
        (4097, "duplicate", 1),
        (4099, "data", 1),
        (4100, "duplicate", 2),
        (4101, "data", 2),
        (4102, "duplicate", 3),
    ];
    assert_eq!(entries.len(), expected.len());
    for (i, (line, category, count)) in expected.into_iter().enumerate() {
        assert_eq!(entries[i]["record"], 4097 + i);
        assert_eq!(entries[i]["line"], line);
        assert_eq!(entries[i]["category"], category);
        assert_eq!(entries[i]["count"], count);
    }
    assert_eq!(entries[0]["reason"], "23505 unique violation");
    assert_eq!(entries[1]["reason"], "22P02 invalid text representation");
    let mut rows = old;
    rows.extend((1..=4096).map(|i| (i, format!("v{i}"))));
    rows.push((4097, "last".to_owned()));
    assert_eq!(contents(&mut db, "budgets"), rows);
    run("budgets", &dup, "4098,first\n4098,secret\n", true);
    run("budgets", &data, "secret,x\n4099,end\n", true);
    rows.extend([(4098, "first".to_owned()), (4099, "end".to_owned())]);
    assert_eq!(contents(&mut db, "budgets"), rows);

    let (_, entries) = run(
        "budgets",
        &["--max-duplicate-errors", "0", "--max-data-errors", "0"],
        "4100,a\n0,secret\n",
        false,
    );
    assert_eq!(entries[0]["category"], "duplicate");
    assert_eq!(contents(&mut db, "budgets"), rows);
    for (table, input, state) in [
        ("parents", "1,2\n2,2\nsecret,1\n", "23503"),
        ("late", "1,secret\n2,secret\n", "23505"),
        ("recheck", "1,secret\n1,other\n", "23505"),
        ("synthetic", "1,secret\n", "23505"),
    ] {
        let (out, entries) = run(table, &both, input, false);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(state),
            "{out:?}"
        );
        assert!(entries.is_empty());
        assert!(contents(&mut db, table).is_empty());
    }
}
