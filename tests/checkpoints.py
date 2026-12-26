"""Run only against the disposable, socket-only tests/postgres.sh cluster."""
import os
from pathlib import Path
import select
import signal
import socket
import subprocess
import sys
import tempfile

root = Path(sys.argv[1])
env = dict(PATH=os.environ["PATH"], PGHOST=str(root), PGUSER="loader",
           PGDATABASE="postgres", PGPORT="55432")
binary = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug/pg-bulkload-rust"
source = root / "SENSITIVE.csv"
wire = ".s.PGSQL.55432"


def sql(query):
    return subprocess.check_output(["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-c", query],
                                   env=env, text=True).strip()


def command(table, job=None, size=2, threads=None):
    args = [binary, "--schema", "public", "--table", table, "--column", "id",
            "--column", "note", "--header", "--commit-rows", str(size), source]
    if job:
        args.extend(["--resume", job])
    if threads:
        args.extend(["--threads", str(threads)])
    return args


def run(args, ok=False):
    result = subprocess.run(args, env=env, capture_output=True, timeout=15)
    out = result.stdout + result.stderr
    assert (result.returncode == 0) == ok and b"SENSITIVE" not in out, out
    return out


def progress(table, n, done=False):
    result = sql(f"""SELECT committed, complete, (SELECT count(*) FROM {table})
                     FROM bulkload.jobs WHERE target='{table}'::regclass""")
    assert result == f"{n}|{'t' if done else 'f'}|{n}", result
    return sql(f"SELECT job FROM bulkload.jobs WHERE target='{table}'::regclass")


def missing_batch_size(table, job):
    # A conflicting mode must never make --resume silently replay the file.
    columns = ["--column", "id", "--column", "note"]
    base = ["--schema", "public", "--table", table, *columns, "--header"]
    control = root / "resume.ctl"
    control.write_text(f"TYPE = CSV\nWRITER = BUFFERED\nINPUT = {source.name}\n"
                       f"OUTPUT = public.{table}\nSKIP = 1\n")
    log = root / "resume.jsonl"
    for flags in [
        [*base, source, "--threads=4"],
        [*columns, "--control", control],
        [*base, source, "--dry-run"],
        [*base, source, "--rejects", log, "--max-errors", "1"],
        [*base, "-", "--rejects", log, "--max-data-errors", "1"],
        [*base, "-"],
    ]:
        for resume in [["--resume", job], [f"--resume={job}"]]:
            for args in [resume + flags, flags + resume]:
                out = subprocess.run([binary, *args], env=env, input=source.read_bytes(),
                                     capture_output=True, timeout=15)
                assert out.returncode == 2 and not out.stdout and not log.exists(), out


def receive(sock, size):
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        assert chunk
        data.extend(chunk)
    return data


def interrupt(table, fault, threads):
    # Forward the frontend verbatim. Frame backend messages so that no byte
    # of the successful COMMIT response can reach the client.
    with tempfile.TemporaryDirectory(dir=root) as tmp, socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(Path(tmp) / wire))
        listener.listen()
        listener.settimeout(10)
        child = subprocess.Popen(command(table, threads=threads), env=dict(env, PGHOST=tmp),
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        client, _ = listener.accept()
        with client, socket.socket(socket.AF_UNIX) as server:
            server.connect(str(root / wire))
            server.settimeout(10)
            copies = 0
            rollback = False
            while True:
                ready, _, _ = select.select([server, client], [], [], 10)
                assert ready
                if client in ready:
                    data = client.recv(65536)
                    if not data:
                        break
                    server.sendall(data)
                    if copies == 2 and fault == "cancel":
                        # Interrupt after forwarding part of a wide COPY.
                        child.send_signal(signal.SIGTERM)
                        assert child.wait(timeout=10) == -signal.SIGTERM
                        break
                if server in ready:
                    header = receive(server, 5)
                    data = receive(server, int.from_bytes(header[1:], "big") - 4)
                    if header[:1] == b"G":
                        copies += 1
                        if copies == 2:
                            job = progress(table, 2)
                            assert b"busy" in run(command(table, job, threads=2))
                            if fault == "disconnect":
                                break
                            if fault == "edit":
                                source.write_bytes(source.read_bytes().replace(b"a", b"z"))
                    if copies == 2 and data == b"COMMIT\0" and fault == "lost":
                        break
                    client.sendall(header + data)
                    rollback |= data == b"ROLLBACK\0"
                    if rollback and header[:1] == b"Z":
                        child.wait(timeout=10)
                        break
        out, err = child.communicate(timeout=15)
        assert child.returncode and not out and b"SENSITIVE" not in err, err
        if fault != "cancel":
            assert b"confirmed_rows=2" in err, err
            assert {"lost": b"COMMIT outcome unknown", "disconnect": b"COMMIT never sent",
                    "edit": b"rolled back"}[fault] in err, err
        return job


sql(Path("examples/checkpoints.sql").read_text())
sql("CREATE TABLE bad(id int PRIMARY KEY,note text); CREATE TABLE other(id int,note text)")
source.write_bytes(b'id,note\n1,a\n2,b\n3,c\nSENSITIVE,d\n')
args = command("bad")
run(args[:-1] + ["-"])
run(args + ["--dry-run"])
run(args + ["--max-errors", "1", "--rejects", root / "rejects"])
for flags in [["--threads=1"], ["--threads=9"], ["--threads=2", "--dry-run"],
              ["--threads=2", "--truncate"], ["--threads=2", "--max-errors=1",
                                               "--rejects", root / "rejects"]]:
    assert subprocess.run(args + flags, env=env, capture_output=True, timeout=15).returncode == 2
assert not (root / "rejects").exists()
assert sql("SELECT count(*) FROM bulkload.jobs") == "0"
assert b"rolled back" in run(args)
bad = progress("bad", 2)
assert sql("SELECT array_agg(id ORDER BY id) FROM bad") == "{1,2}"
run(command("bad", bad))
progress("bad", 2)
source.write_bytes(b'id,note\nSENSITIVE,x\n')
assert b"confirmed_rows=0" in run(command("other"))
progress("other", 0)

# A deferred failure rejects the transaction including its progress UPDATE.
sql("CREATE TABLE deferred(id int UNIQUE DEFERRABLE INITIALLY DEFERRED,note text)")
source.write_bytes(b"id,note\n1,a\n2,b\n3,c\n3,d\n")
assert b"COMMIT rejected" in run(command("deferred"))
deferred = progress("deferred", 2)
assert b"COMMIT rejected" in run(command("deferred", deferred, threads=2))
progress("deferred", 2)

for fault, threads in [("disconnect", None), ("disconnect", 2), ("lost", 4),
                       ("cancel", 8), ("edit", 3)]:
    table = f"t_{fault}_{threads or 0}"
    keyed = fault == "disconnect"
    sql(f"CREATE TABLE {table}(id int {'PRIMARY KEY' if keyed else ''},note text)")
    ids = [1, 2, 3, 4, 5] if keyed else [1, 1, 1, 1, 1]
    width = 270000
    note = 'a' * width + '雪\n"b'
    quoted = note.replace('"', '""')
    original = ('id,note\r\n' + '\r\n'.join(f'{i},"{quoted}"' for i in ids)).encode()
    source.write_bytes(original)
    job = interrupt(table, fault, threads)
    n = 4 if fault == "lost" else 2
    assert job == progress(table, n)
    if fault == "lost":
        missing_batch_size(table, job)
        assert job == progress(table, n)
    source.write_bytes(original.replace(b'a', b'z'))
    run(command(table, job, threads=4))
    source.write_bytes(original)
    run(command("other", job, threads=4))
    progress("other", 0)
    run(command(table, job, 3, threads=4))
    run(command(table, job, threads=4) + ["--null", "NULL"])
    run(command(table, threads=4))
    progress(table, n)
    for count in [None if threads == 2 else 6, 2, None]:
        assert b"confirmed_rows=5 complete" in run(command(table, job, threads=count), True)
        progress(table, 5, True)
        assert sql(f"""SELECT array_agg(id ORDER BY id), bool_and(note=repeat('a',{width})||E'雪\\n"b')
                       FROM {table}""") == "{" + ",".join(map(str, ids)) + "}|t"
    sql(f"ALTER TABLE {table} ADD COLUMN changed int")
    run(command(table, job))
    print(f"verified {table}, resume and completed retry")

# Segment cuts at 4096 rows and inside a wide quoted record's byte range.
# The 4097-row transaction crosses the first cut. Leave a one-record tail.
sql("CREATE TABLE ordered(seq bigint GENERATED ALWAYS AS IDENTITY,id int,note text)")
rows = [f'{i},' if i % 2 else f'{i},""' for i in range(1, 8196)]
rows[4096] = '4097,"' + '雪' * 100000 + '\r\n""x"'
source.write_bytes(('id,note\r\n' + '\r\n'.join(rows)).encode())
run(command("ordered", size=4097, threads=8), True)
progress("ordered", 8195, True)
assert sql("""SELECT bool_and(seq=id AND note IS NOT DISTINCT FROM
              CASE WHEN id=4097 THEN repeat('雪',100000)||E'\\r\\n"x'
                   WHEN id%2=0 THEN '' END),
              count(DISTINCT xmin::text), count(DISTINCT ((id-1)/4097,xmin::text))
              FROM ordered""") == "t|3|3"

# A future error can already be in the same worker result as a good batch.
for table, tail in [("broken_quote", b'5,"SENSITIVE'), ("broken_utf8", b'5,\xff'),
                    ("wrong_width", b'5,x,y')]:
    sql(f"CREATE TABLE {table}(id int,note text)")
    source.write_bytes(b'id,note\r\n1,"a\r\nb"\r\n2,c\r\n3,d\r\n4,e\r\n' + tail)
    assert b"confirmed_rows=4" in run(command(table, threads=4))
    job = progress(table, 4)
    assert b"rolled back" in run(command(table, job, threads=2))
    progress(table, 4)
    assert sql(f"SELECT array_agg(id ORDER BY id) FROM {table}") == "{1,2,3,4}"

# Non-owner privileges, explicit escape, exact multiple, fresh process receipt.
sql("CREATE TABLE restricted(id int,note text); CREATE ROLE checkpoint_user LOGIN; "
    "GRANT USAGE ON SCHEMA bulkload TO checkpoint_user; "
    "GRANT SELECT, INSERT, UPDATE ON bulkload.jobs, restricted TO checkpoint_user; "
    "GRANT EXECUTE ON FUNCTION pg_control_system() TO checkpoint_user")
source.write_bytes(b'id,note\n1,"x\\\"y"\n2,b\n')
args = command("restricted") + ["--escape", chr(92)]
env["PGUSER"] = "checkpoint_user"
run(args + ["--threads=2"], True)
job = progress("restricted", 2, True)
run(args + ["--resume", job], True)
assert sql("SELECT note FROM restricted WHERE id=1") == 'x"y'
env["PGUSER"] = "loader"

sql("ALTER TABLE bulkload.jobs RENAME TO old_jobs; "
    "CREATE TABLE bulkload.jobs (LIKE bulkload.old_jobs INCLUDING ALL); "
    "INSERT INTO bulkload.jobs SELECT * FROM bulkload.old_jobs")
source.write_bytes(b'id,note\n1,a\n2,b\n3,c\nSENSITIVE,d\n')
assert b"validation failed" in run(command("bad", bad))
