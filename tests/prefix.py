"""End-to-end prefix policy tests. Only uses a new private Unix socket cluster."""
import csv
import json
import os
from pathlib import Path
import resource
import secrets
import select
import signal
import socket
import subprocess
import tempfile
from collections import Counter

binary = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug/pg-bulkload-rust"
base = [binary, "--schema", "public", "--table", "items", "--column", "i",
        "--column", "note", "--header"]
policy = ["--on-error-limit", "commit-prefix"]
seed = (-1, "seed")
good = [(i % 5, "repeat\nvalue") for i in range(8200)]
bad = (None, "private")
short = (8,)


def sql(statement):
    return subprocess.check_output(["psql", "-XAtq", "-v", "ON_ERROR_STOP=1",
                                    "-c", statement], env=env, text=True)


def check(expected):
    rows = sql("SELECT json_build_array(i,note) FROM items").splitlines()
    actual = Counter(tuple(json.loads(row)) for row in rows)
    wanted = Counter([seed, *expected])
    assert actual == wanted, (len(rows), list((actual - wanted).keys())[:3])


def no_log_space():
    signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
    resource.setrlimit(resource.RLIMIT_FSIZE, (0, 0))


def interrupt(args, lost):
    # Suppress the entire successful COMMIT acknowledgement, or cut the
    # connection at CopyInResponse before the first row can be sent.
    wire = ".s.PGSQL." + env["PGPORT"]
    with tempfile.TemporaryDirectory(dir=root) as proxy, socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(Path(proxy) / wire))
        listener.listen()
        listener.settimeout(10)
        child = subprocess.Popen(args, env=dict(env, PGHOST=proxy),
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        client, _ = listener.accept()
        with client, socket.socket(socket.AF_UNIX) as server:
            server.connect(str(root / wire))
            server.settimeout(10)
            stream = server.makefile("rb", buffering=0)

            def read(n):
                buf = bytearray()
                while len(buf) < n:
                    part = stream.read(n - len(buf))
                    assert part
                    buf.extend(part)
                return buf

            with stream:
                while True:
                    ready, _, _ = select.select([client, server], [], [], 10)
                    assert ready
                    if client in ready:
                        data = client.recv(65536)
                        assert data
                        server.sendall(data)
                    if server in ready:
                        header = read(5)
                        payload = read(int.from_bytes(header[1:], "big") - 4)
                        if (header[:1] == b"C" and payload == b"COMMIT\0" if lost
                                else header[:1] == b"G"):
                            break
                        client.sendall(header + payload)
        out, err = child.communicate(timeout=10)
        assert child.returncode and not out and b"committed=" not in err, err
        assert (b"COMMIT outcome unknown" if lost else b"COMMIT never sent") in err, err


def case(rows, expected, message, limit=0, default=False, fault=None, records=None):
    sql("TRUNCATE items; INSERT INTO items VALUES (-1,'seed')")
    with source.open("w", newline="") as f:
        writer = csv.writer(f)
        writer.writerow(["i", "note"])
        writer.writerows(rows)
        if fault == "csv":
            f.write('"unfinished')
    log.unlink(missing_ok=True)
    args = [*base, source, "--rejects", log, "--max-data-errors", str(limit)]
    if not default:
        args.extend(policy)
    if fault in ("lost", "disconnect"):
        interrupt(args, fault == "lost")
    else:
        result = subprocess.run(args, capture_output=True, env=env, timeout=20,
                                preexec_fn=no_log_space if fault == "log" else None)
        ok = message.startswith("read=")
        assert (result.returncode == 0) == ok, result
        assert message in (result.stdout if ok else result.stderr).decode(), result
        assert ok or not result.stdout
        assert b"private" not in result.stderr
    check(expected)
    if records is not None:
        lines = log.read_text().splitlines()
        assert [json.loads(line)["record"] for line in lines] == records
        assert all("private" not in line for line in lines)


def suite():
    sql("CREATE TABLE items(i int NOT NULL, note text); INSERT INTO items VALUES (-1,'seed')")
    source.write_text("i,note\n5,ordinary\n")
    flags = ["--max-data-errors=1", "--rejects", log]
    incompatible = [["--resume=id"], ["--commit-rows=1"], ["--threads=2"], ["--map-header"],
                    ["--truncate"], ["--upsert=items_pkey"], ["--dry-run"],
                    ["--control=x"], ["--max-duplicate-errors=1"], ["--max-errors=1"]]
    for extra in incompatible:
        for mode in [policy, ["--on-error-limit=commit-prefix"]]:
            for args in [mode + extra + flags, extra + mode, flags + extra + mode]:
                res = subprocess.run([*base, source, *args], env=env, capture_output=True)
                assert res.returncode == 2 and not log.exists(), res
    for extra in [["--resume=id"], ["--resume=id", *flags], policy, [*policy, "--rejects", log]]:
        res = subprocess.run([*base, source, *extra], env=env, capture_output=True)
        assert res.returncode == 2 and not log.exists(), res
    # A TLS pool request without TCP must never fall back to the local socket.
    for args in [[source, "--pool-scram"], [source, "--pool-scram", "--tcp", "--password-env"]]:
        res = subprocess.run([*base, *args, *policy, *flags], env=env, capture_output=True)
        assert res.returncode == 2 and not log.exists(), res
    for path in ["-", root]:
        res = subprocess.run([*base, path, *policy, *flags], input=source.read_bytes(),
                             env=env, capture_output=True)
        assert res.returncode and not log.exists(), res
    check([])
    # Make replacement, update and plain append viable in combined builds.
    sql("ALTER TABLE items ADD PRIMARY KEY(i)")
    source.write_text("-1,changed\n5,ordinary\n")
    for extra in [["--truncate"], ["--upsert=items_pkey"], ["--resume=id"],
                  ["--commit-rows=1"], ["--threads=2"]]:
        combinations = [policy, policy + flags]
        if extra[0] not in ("--commit-rows=1", "--resume=id"):
            combinations.extend([["--resume=id"], ["--resume=id", *policy, *flags]])
        for opts in combinations:
            result = subprocess.run([*base[:-1], source, *extra, *opts], env=env, capture_output=True)
            assert result.returncode == 2 and not log.exists(), result
            check([])
    sql("ALTER TABLE items DROP CONSTRAINT items_pkey")
    for pos in [0, 4095, 4096, 6000, 8191, 8195]:
        rows = good.copy()
        rows[pos] = bad
        end = pos // 4096 * 4096
        case(rows, good[:end], f"committed={end} skipped=0 last_complete_record={end} next_record={end+1}",
             records=[pos + 1])
        case(rows, [], "rolled back, committed=0", default=True)
    rows = good.copy()
    rows[5], rows[4120], rows[4130] = short, bad, bad
    case(rows, good[:5] + good[6:4096],
         "rejected=3 committed=4095 skipped=1 last_complete_record=4096 next_record=4097",
         limit=2, records=[6, 4121, 4131])
    for default in (False, True):
        case(rows, [r for r in rows if r not in (bad, short)],
             "read=8200 accepted=8197 rejected=3 committed=8197", 3, default)
    huge = [(1, "x" * (2 * 1024 * 1024))]
    case(huge + good[:10] + [short], huge, "committed=1 skipped=0 last_complete_record=1 ")
    overflow = good[:4100] + [bad]
    case(overflow, good[:4096], "", fault="lost")
    case(overflow, [], "", fault="disconnect")
    case(overflow, [], "rolled back, committed=0", fault="log")
    case(overflow, [], "rolled back, committed=0", fault="csv")
    case(good[:4100] + [("private", "x")], [], "SQLSTATE 22P02")
    sql("""CREATE FUNCTION fail() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE EXCEPTION 'private' USING ERRCODE='23502'; END $$;
           CREATE TRIGGER fail BEFORE INSERT ON items FOR EACH ROW WHEN (NEW.i IS DISTINCT FROM -1) EXECUTE FUNCTION fail()""")
    case(overflow, [], "without user triggers")
    sql("""DROP TRIGGER fail ON items;
           CREATE TABLE parent(i int PRIMARY KEY);
           INSERT INTO parent SELECT generate_series(-1,4);
           ALTER TABLE items ADD CONSTRAINT fk FOREIGN KEY(i) REFERENCES parent(i)""")
    case(good[:4100] + [(8, "x")], [], "23503")
    sql("ALTER TABLE items ALTER CONSTRAINT fk DEFERRABLE INITIALLY DEFERRED")
    case([(8, "x")] + overflow, [], "COMMIT rejected (SQLSTATE 23503)")
    print("prefix full-table and commit acknowledgement checks passed")


with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
    root = Path(tmp)
    source, log = root / "rows.csv", root / "rejects.jsonl"
    env = dict(PATH=os.environ["PATH"], PGHOST=tmp, PGPORT=str(20000 + secrets.randbelow(40000)),
               PGUSER="loader", PGDATABASE="postgres")
    data = root / "db"
    subprocess.run(["initdb", "--no-locale", "-E", "UTF8", "-U", "loader", "--auth-local=trust",
                    "--auth-host=reject", "-D", data], check=True, stdout=subprocess.DEVNULL)
    subprocess.run(["pg_ctl", "-D", data, "-l", root / "server.log", "-w", "start", "-o",
                    f"-c listen_addresses='' -k {tmp} -p {env['PGPORT']}"], check=True)
    try:
        suite()
    finally:
        subprocess.run(["pg_ctl", "-D", data, "-w", "stop", "-m", "immediate"], check=True)
