"""Run only inside tests/postgres.sh's private, disposable cluster."""

import json
import os
from pathlib import Path
import subprocess
import sys

socket = Path(sys.argv[1])
env = dict(PATH=os.environ["PATH"], PGHOST=str(socket), PGUSER="loader",
           PGPORT="55432", PGDATABASE="partitions")
binary = Path(os.getenv("CARGO_TARGET_DIR", "target")) / "debug/pg-bulkload-rust"


def sql(statement, database="partitions"):
    return subprocess.check_output(
        ["psql", "-XqAt", "-v", "ON_ERROR_STOP=1", "-d", database, "-c", statement],
        env=env, text=True,
    ).strip()


def load(data, expected, table="root", schema="public", dup=8, errors=8, user="loader"):
    log = socket / "partition.jsonl"
    result = subprocess.run(
        [binary, "--schema", schema, "--table", table, "--column", "id",
         "--column", "note", "--rejects", log, "--max-duplicate-errors", str(dup),
         "--max-data-errors", str(errors)],
        input=data, text=True, capture_output=True, env=dict(env, PGUSER=user),
    )
    text = log.read_text()
    assert log.stat().st_mode & 0o777 == 0o600
    log.unlink()
    assert "secret" not in result.stdout + result.stderr + text
    if expected.startswith("read="):
        assert result.returncode == 0 and result.stdout.strip() == expected, result
    else:
        assert result.returncode != 0 and not result.stdout, result
        assert expected in result.stderr and "committed=0" in result.stderr, result
    entries = [json.loads(line) for line in text.splitlines()]
    assert all(set(e) == {"category", "count", "line", "record", "reason"} for e in entries)
    return [(e["record"], e["line"], e["category"], e["count"], e["reason"]) for e in entries]


def rows(leaf):
    return sql(f"SELECT id,note FROM ONLY {leaf} ORDER BY id")


sql("CREATE DATABASE partitions", "postgres")
sql("""
CREATE SCHEMA a;
CREATE SCHEMA b;
CREATE TABLE root(id int PRIMARY KEY, note text NOT NULL CHECK(note <> 'bad'))
    PARTITION BY RANGE(id);
CREATE TABLE mid PARTITION OF root FOR VALUES FROM (0) TO (3) PARTITION BY LIST(id);
CREATE TABLE a.leaf PARTITION OF mid FOR VALUES IN (0,1);
CREATE TABLE b.leaf PARTITION OF mid FOR VALUES IN (2);
CREATE UNIQUE INDEX "secret'idx" ON a.leaf(note);
CREATE UNIQUE INDEX "secret'idx" ON b.leaf(note);
CREATE TABLE hashed PARTITION OF root FOR VALUES FROM (3) TO (20000) PARTITION BY HASH(id);
CREATE TABLE h0 PARTITION OF hashed FOR VALUES WITH (modulus 2, remainder 0);
CREATE TABLE h1 PARTITION OF hashed FOR VALUES WITH (modulus 2, remainder 1);
INSERT INTO root VALUES (0,'old');
""")
unique = "23505 unique violation"
many = "".join(f"{i},v{i}\n" for i in range(3, 4099))
for dup, errors, failure in [(1, 2, "duplicate"), (2, 1, "data"), (2, 2, None)]:
    expected = [
        (4097, 4097, "duplicate", 1, unique),
        (4098, 4099, "data", 1, "22P02 invalid text representation"),
        (4099, 4100, "duplicate", 2, unique),
        (4100, 4101, "data", 2, "23514 check violation"),
    ]
    summary = (f"{failure} error limit exceeded" if failure else
               "read=4103 accepted=4099 rejected=4 committed=4099")
    entries = load(many + '3,"secret\nx"\nsecret,x\n0,secret\n1,bad\n1,new\n2,new\n4099,end\n',
                   summary, dup=dup, errors=errors)
    assert entries == (expected[:3] if failure == "duplicate" else expected), entries
    assert rows("a.leaf") == ("0|old" if failure else "0|old\n1|new")
    assert rows("b.leaf") == ("" if failure else "2|new")
    for r in range(2):
        want = "" if failure else sql(f"""
            SELECT i, CASE WHEN i=4099 THEN 'end' ELSE 'v'||i END
            FROM generate_series(3,4099) i
            WHERE satisfies_hash_partition('hashed'::regclass,2,{r},i) ORDER BY i
        """)
        assert rows(f"h{r}") == want

for table, schema, data in [
    ("mid", "public", "2,secret\n"),
    ("leaf", "a", "0,secret\n"),
    ("leaf", "b", "2,secret\n"),
]:
    assert load(data, "read=1 accepted=0 rejected=1 committed=0", table, schema) == [
        (1, 1, "duplicate", 1, unique)]
sql("DELETE FROM a.leaf WHERE id=1")
assert load("1,old\n1,first\n1,secret\n", "read=3 accepted=1 rejected=2 committed=1") == [
    (1, 1, "duplicate", 1, unique), (3, 3, "duplicate", 2, unique)]
assert rows("a.leaf") == "0|old\n1|first" and rows("b.leaf") == "2|new"

assert not load("5000,ok\n20000,secret\n", "23514")
assert not load("2,secret\n", "23514", "leaf", "a")
# A real B-tree error with identical table/index names outside the selected
# subtree. No trigger exists here, so this exercises the OID check itself.
sql("""
CREATE FUNCTION public.side_write() RETURNS int LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO b.leaf(id,note) VALUES (2,'new');
    RETURN 1;
END $$;
ALTER TABLE root ADD COLUMN marker int;
ALTER TABLE a.leaf ALTER COLUMN marker SET DEFAULT public.side_write();
""")
assert not load("1,secret\n", "23505", "leaf", "a")
sql("ALTER TABLE root DROP COLUMN marker")
sql("""
CREATE TABLE other(id int PRIMARY KEY, note text);
INSERT INTO other VALUES (0,'old');
CREATE FUNCTION collide() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.note = 'other' THEN INSERT INTO public.other VALUES (0,'secret');
    ELSIF NEW.note = 'same' THEN INSERT INTO a.leaf VALUES (0,'secret');
    ELSE RAISE EXCEPTION 'secret' USING ERRCODE='23505',
        SCHEMA='a', TABLE='leaf', CONSTRAINT='leaf_pkey';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER collision BEFORE INSERT ON root FOR EACH ROW
    WHEN (NEW.note <> 'secret') EXECUTE FUNCTION collide();
""")
for note in ["other", "same", "fake"]:
    assert not load(f"0,{note}\n", "23505")
sql("""
DROP TRIGGER collision ON root;
CREATE TABLE late_part(id int, note text) PARTITION BY LIST(id);
CREATE TABLE late_leaf PARTITION OF late_part FOR VALUES IN (1);
ALTER TABLE late_leaf ADD UNIQUE(note) DEFERRABLE INITIALLY DEFERRED;
ALTER TABLE h0 ADD FOREIGN KEY (id) REFERENCES other(id) NOT VALID;
""")
assert not load("1,secret\n1,secret\n", "23505", "late_part")
assert not rows("late_leaf")
missing = sql("SELECT i FROM generate_series(5000,5100) i WHERE satisfies_hash_partition('hashed'::regclass,2,0,i) LIMIT 1")
assert not load(f"{missing},secret\n", "23503")
# BEFORE ROW PL/pgSQL always adds a nested context frame on error.
# Exercise both successful trigger calls and errors on the same relation.
sql("""
CREATE TABLE plain(id int PRIMARY KEY, note text NOT NULL CHECK(note <> 'bad'));
INSERT INTO plain VALUES(0,'old');
CREATE FUNCTION plain_hook() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    CASE NEW.note
        WHEN 'same' THEN INSERT INTO public.plain VALUES(0,'secret');
        WHEN 'other' THEN INSERT INTO a.leaf VALUES(0,'secret');
        WHEN 'check' THEN INSERT INTO public.plain VALUES(5,'bad');
        WHEN 'cast' THEN PERFORM 'secret'::int;
        WHEN 'fake' THEN RAISE EXCEPTION 'secret' USING ERRCODE='23505',
            SCHEMA='public', TABLE='plain', CONSTRAINT='plain_pkey';
        ELSE NULL;
    END CASE;
    RETURN NEW;
END $$;
CREATE TRIGGER hook BEFORE INSERT ON plain FOR EACH ROW EXECUTE FUNCTION plain_hook();
""")
assert load("0,secret\nsecret,x\n1,bad\n2,\n3,good\n",
            "read=5 accepted=1 rejected=4 committed=1", "plain") == [
    (1, 1, "duplicate", 1, unique),
    (2, 2, "data", 1, "22P02 invalid text representation"),
    (3, 3, "data", 2, "23514 check violation"),
    (4, 4, "data", 3, "23502 not null violation"),
]
for note, state in [("same", "23505"), ("other", "23505"), ("fake", "23505"),
                    ("cast", "22P02"), ("check", "23514")]:
    assert not load(f"6,good\n7,{note}\n", state, "plain")
assert not load('0,"secret\nx"\n', "23505", "plain")
# AFTER errors can have just a single PL/pgSQL frame outside COPY.
sql("""
DROP TRIGGER hook ON plain;
CREATE TRIGGER hook AFTER INSERT ON plain FOR EACH ROW EXECUTE FUNCTION plain_hook();
""")
assert not load("6,cast\n", "22P02", "plain")
assert not load("0,secret\n", "23505", "plain")
assert rows("plain") == "0|old\n3|good"
sql("ALTER TABLE plain DISABLE TRIGGER hook")
assert load('0,"secret\nx"\n', "read=1 accepted=0 rejected=1 committed=0", "plain") == [
    (1, 1, "duplicate", 1, unique)]

sql("""
CREATE ROLE blind LOGIN;
GRANT INSERT ON root TO blind;
REVOKE SELECT ON pg_catalog.pg_index FROM PUBLIC;
""")
assert not load("0,secret\n", "42501", user="blind")
assert sql("SELECT count(*) FROM root WHERE id>=5000") == "0"
assert rows("other") == "0|old" and rows("a.leaf") == "0|old\n1|first"
print("Partition conflict checks passed")
