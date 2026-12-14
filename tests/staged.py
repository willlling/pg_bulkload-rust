"""Run from postgres.sh on its disposable, socket-only cluster."""
import os
import socket
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

root = Path(sys.argv[1])
env = dict(PATH=os.environ["PATH"], PGHOST=str(root), PGPORT="55432",
           PGUSER="loader", PGDATABASE="postgres")
binary = Path(os.getenv("CARGO_TARGET_DIR", "target")) / "debug/pg-bulkload-rust"
if len(sys.argv) > 2:
    binary = Path(sys.argv[2])
psql = ["psql", "-XqAt", "-v", "ON_ERROR_STOP=1"]


def sql(query):
    return subprocess.check_output(psql + ["-c", query], env=env, text=True).strip()


def load(mode, data, expected, table="items", cols=("id", "v"), **settings):
    args = [binary, "--schema", "staged", "--table", table, *mode]
    for col in cols:
        args.extend(["--column", col])
    result = subprocess.run(args, input=data, env={**env, **settings}, text=True,
                            capture_output=True, timeout=12)
    if isinstance(expected, int):
        assert result.returncode == 0 and result.stdout.endswith(
            f" committed={expected}\n"), result
    else:
        assert result.returncode != 0 and expected in result.stderr, result
        assert not result.stdout and "secret" not in result.stderr, result
    return result


sql("""
CREATE SCHEMA staged;
CREATE SCHEMA untouched;
CREATE TABLE untouched.items(id int PRIMARY KEY, v text);
INSERT INTO untouched.items VALUES (88,'safe');
CREATE TABLE staged.items(
 id int PRIMARY KEY, v text CHECK (v <> 'secret'), extra text DEFAULT 'new',
 serial_id int GENERATED ALWAYS AS IDENTITY,
 calculated text GENERATED ALWAYS AS (upper(v)) STORED,
 CONSTRAINT other UNIQUE(v), CONSTRAINT delayed UNIQUE(extra,id)
 DEFERRABLE INITIALLY DEFERRED);
INSERT INTO staged.items(id,v,extra) VALUES (1,'old','keep');
CREATE TABLE staged.plain(id int, v text);
CREATE TABLE staged.child() INHERITS(staged.plain);
INSERT INTO staged.child VALUES (5,'safe');
CREATE TABLE staged.parts(id int, v text) PARTITION BY LIST(id);
CREATE TABLE staged.leaf PARTITION OF staged.parts DEFAULT;
INSERT INTO staged.parts VALUES (6,'safe');
CREATE VIEW staged.vw AS SELECT * FROM staged.items;
CREATE TABLE staged.no_key(id int, v text);
CREATE TABLE staged.u(id text, v text, CONSTRAINT "Key" UNIQUE(id));
CREATE TABLE staged.late(id int, v text UNIQUE DEFERRABLE INITIALLY DEFERRED);
INSERT INTO staged.late VALUES (7,'safe');
CREATE TABLE staged.referenced(id int PRIMARY KEY, v text UNIQUE);
CREATE TABLE staged.dependent(v text REFERENCES staged.referenced(v) ON UPDATE CASCADE);
INSERT INTO staged.referenced VALUES(2,'safe');
INSERT INTO staged.dependent VALUES('safe');
CREATE TABLE staged.secure(id int PRIMARY KEY, v text);
ALTER TABLE staged.secure ENABLE ROW LEVEL SECURITY;
CREATE TABLE staged.trig(id int PRIMARY KEY, v text);
CREATE FUNCTION staged.skip() RETURNS trigger LANGUAGE plpgsql AS
  $$ BEGIN RETURN NULL; END $$;
CREATE TRIGGER skip BEFORE INSERT ON staged.trig FOR EACH ROW EXECUTE FUNCTION staged.skip();
CREATE TABLE staged.multi(id int, k varchar(8), v text, UNIQUE(id,k));
CREATE ROLE staged_writer LOGIN;
GRANT USAGE ON SCHEMA staged TO staged_writer;
GRANT SELECT,INSERT ON staged.items TO staged_writer;
""")
replace = ["--truncate"]
update = ["--upsert", "items_pkey"]
state = "SELECT id,v,extra,serial_id,calculated FROM staged.items ORDER BY id"
initial = sql(state)
for mode in [replace, update]:
    for incompatible in [["--dry-run"], ["--header"], ["--control", "missing"],
                         ["--max-errors", "1"], ["--max-data-errors", "1"],
                         ["--max-duplicate-errors", "1"], ["--rejects", str(root / "log")]]:
        assert load(mode + incompatible, "id,v\n", "error:").returncode == 2
    assert not (root / "log").exists()
    for data in ["", "2\n", '2,"unfinished', "secret,bad\n", "2,secret\n", ",bad\n",
                 "2,ok\n" * 4096 + "bad,secret\n"]:
        load(mode, data, "committed=0")
    for table in ["plain", "child", "parts", "leaf", "vw", "referenced", "secure", "trig"]:
        load(mode, "2,ok\n", "committed=0", table)
    for col in ["missing", "calculated", "serial_id"]:
        load(mode, "2,ok\n", "committed=0", cols=("id", col))
    load(mode, "2,ok\n", "committed=0", PGUSER="staged_writer")
    assert sql(state) == initial

assert sql("SELECT * FROM staged.dependent") == "safe"
multi = ["--upsert", "multi_id_k_key"]
load(multi, "2,z\n", "committed=0", "multi")
load(multi, "2,a,x\n2,b,y\n2,a,z\n", 2, "multi", ("id", "k", "v"))
assert sql("SELECT v FROM staged.multi ORDER BY k") == "z\ny"
load(replace + update, "2,x\n", "error:")
load(update, "2,x\n", "committed=0", "no_key")
load(["--upsert", "delayed"], "2,x\n", "committed=0", cols=("id", "extra"))
load(update, "2,old\n", "23505")
load(replace, "2,x\n2,y\n", "23505")
load(replace, "1,x\n2,x\n", "COMMIT rejected", "late")
assert sql("SELECT * FROM staged.late") == "7|safe"
assert sql(state) == initial
load(["--upsert", "Key"], ",x\n", "committed=0", "u")
load(["--upsert", "Key"], "a,x\na,y\n", 1, "u")
assert sql("SELECT * FROM staged.u") == "a|y"

sql("GRANT UPDATE, TRUNCATE ON staged.items TO staged_writer;"
    "ALTER ROLE staged_writer SET lock_timeout = '200ms'")
with subprocess.Popen(psql, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                      text=True) as holder:
    holder.stdin.write("BEGIN; LOCK staged.items IN ACCESS EXCLUSIVE MODE; SELECT 1;\n")
    holder.stdin.flush()
    assert holder.stdout.readline().strip() == "1"
    for mode in [replace, update]:
        load(mode, "2,x\n", "55P03", PGUSER="staged_writer")
    holder.communicate("ROLLBACK;\n")
assert sql(state) == initial

data = "1,first\n" + "".join(f"{i},v{i}\n" for i in range(2, 4098)) + "1,last\n"
result = load(update, data, 4097)
assert result.stdout.startswith("read=4098 accepted=4098 rejected=0 ")
assert sql(state + " LIMIT 1") == "1|last|keep|1|LAST"
load(update, "1,\n", 1)
assert sql("SELECT v IS NULL FROM staged.items WHERE id=1") == "t"
load(replace, "3,three\n", 1)
assert sql("SELECT id,v,extra,serial_id>1 FROM staged.items") == "3|three|new|t"
load([], "4,four\n", 1)
load([], "3,no\n", "23505")
assert sql("SELECT count(*) FROM staged.items") == "2"
assert sql("SELECT * FROM untouched.items") == "88|safe"
assert sql("SELECT * FROM staged.plain") == "5|safe"
assert sql("SELECT * FROM staged.parts") == "6|safe"


def forward(source, destination):
    while chunk := source.recv(16384):
        destination.sendall(chunk)


def lose_commit():
    # Drop the successful CommandComplete on a private Unix socket. Checking
    # the resulting table distinguishes a lost reply from a failed commit.
    wire = ".s.PGSQL.55432"
    with tempfile.TemporaryDirectory(dir=root) as tmp, socket.socket(socket.AF_UNIX) as proxy:
        proxy.bind(str(Path(tmp) / wire))
        proxy.listen()
        proxy.settimeout(10)
        args = [binary, "--schema", "staged", "--table", "items",
                "--column", "id", "--column", "v", *replace]
        with subprocess.Popen(args, env=dict(env, PGHOST=tmp), stdin=subprocess.PIPE,
                              stderr=subprocess.PIPE, stdout=subprocess.PIPE) as child:
            child.stdin.write(b"9,confirmed\n")
            child.stdin.close()
            client, _ = proxy.accept()
            with client, socket.socket(socket.AF_UNIX) as server:
                server.settimeout(10)
                server.connect(str(root / wire))
                sender = threading.Thread(target=forward, args=(client, server), daemon=True)
                sender.start()
                with server.makefile("rb") as stream:
                    while True:
                        header = stream.read(5)
                        assert len(header) == 5
                        payload = stream.read(int.from_bytes(header[1:], "big") - 4)
                        if header[:1] == b"C" and payload == b"COMMIT\0":
                            break
                        client.sendall(header + payload)
                client.shutdown(socket.SHUT_RDWR)
                sender.join(timeout=5)
            assert child.wait(timeout=12) != 0
            err = child.stderr.read()
            assert b"COMMIT outcome unknown" in err and b"committed=" not in err, err
            assert not child.stdout.read()
    assert sql("SELECT id,v FROM staged.items") == "9|confirmed"


lose_commit()
print("staged.py verified append, restricted truncate, cross-batch upsert, rollback and lost COMMIT on PostgreSQL",
      sql("SHOW server_version"))
