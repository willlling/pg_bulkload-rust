"""Private socket-only integration tests. Run after cargo build --release --locked."""
import gzip
import json
import os
from pathlib import Path
import secrets
import statistics
import subprocess
import sys
import tempfile
import time

binary = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "release/pg-bulkload-rust"
base = [binary, "--schema=public", "--table=items"]
columns = ["--column=i", "--column=note"]


def sql(statement):
    return subprocess.check_output(["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-c", statement],
                                   env=env, text=True).strip()


def pack(kind, data):
    if kind == "gzip":
        return gzip.compress(data, compresslevel=3)
    return subprocess.check_output(["zstd", "-q", "-3", "--check", "-c"], input=data)


def load(data, flags, *, stdin=False, offline=False, error=False, mapping=False):
    args = [*base, *(["--map-header"] if mapping else columns), *flags]
    if offline:
        args.append("--dry-run")
    if not stdin:
        path = root / "input"
        path.write_bytes(data)
        args.append(path)
    proc = subprocess.run(args, env=dict(env, PGHOST="/nonexistent") if offline else env,
                          input=data if stdin else b"", capture_output=True, timeout=30)
    assert proc.returncode == int(error), (args, proc.stdout, proc.stderr)
    if error:
        assert not proc.stdout
    elif not mapping:
        assert not proc.stderr, proc.stderr
    return (proc.stderr if error else proc.stdout).decode()


def check_rows(expected):
    rows = sql("SELECT json_build_array(i,note) FROM items ORDER BY i")
    assert [json.loads(row) for row in rows.splitlines()] == expected


def suite():
    print(sql("SHOW server_version"))
    sql("CREATE TABLE items(i integer PRIMARY KEY, note text)")
    for charset, value in [("latin1", "é\u0080ÿ"), ("gbk", "中文"), ("gb18030", "𠀀😀")]:
        text = f'1,"{value}\n""A"""\r\n2,\r\n3,""'
        raw = text.encode(charset)
        for kind in [None, "gzip", "zstd"]:
            sql("TRUNCATE items")
            flags = [f"--source-encoding={charset}"]
            data = raw
            if kind:
                flags.append(f"--compression={kind}")
                # Split inside the first character, with an empty intervening member.
                data = pack(kind, raw[:4]) + pack(kind, b"") + pack(kind, raw[4:])
            assert load(data, flags, offline=True, stdin=True) == "read=3 accepted=3 rejected=0 committed=0\n"
            assert load(data, flags) == "read=3 accepted=3 rejected=0 committed=3\n"
            check_rows([[1, value + '\n"A"'], [2, None], [3, ""]])

    sql("TRUNCATE items")
    flags = ["--compression=gzip", "--source-encoding=gbk"]
    data = pack("gzip", 'note,i\n"北京\n上海",4\n'.encode("gbk"))
    load(data, flags, stdin=True, mapping=True)
    check_rows([[4, "北京\n上海"]])
    rejects = root / "rejects"
    data = pack("gzip", '5,"一\r\n二"\r\n6\r\n7,三\n'.encode("gbk"))
    assert load(data, [*flags, "--max-errors=1", "--rejects", rejects]) == (
        "read=3 accepted=2 rejected=1 committed=2\n")
    assert json.loads(rejects.read_text())["line"] == 3
    check_rows([[4, "北京\n上海"], [5, "一\r\n二"], [7, "三"]])

    # Exactly 4 MiB after conversion, including delimiter and line ending.
    large = b"10," + b"\xff" * 2_097_150 + b"\n"
    flags = ["--compression=zstd", "--source-encoding=latin1"]
    load(pack("zstd", large), flags)
    assert sql("SELECT note=repeat('ÿ',2097150) FROM items WHERE i=10") == "t"
    assert "record exceeds 4 MiB" in load(pack("zstd", large[:-1] + b"x\n"), flags,
                                          offline=True, error=True)

    sql("TRUNCATE items; INSERT INTO items VALUES(-1,'seed')")
    prefix = b'0,"a\nb"\n' + b"".join(f"{i},ok\n".encode() for i in range(1, 9000))
    for kind in ["gzip", "zstd"]:
        flags = [f"--compression={kind}", "--source-encoding=gb18030"]
        good = pack(kind, prefix)
        damaged = bytearray(pack(kind, b"9000,last\n"))
        damaged[-8 if kind == "gzip" else -4] ^= 1
        bad = [
            good[:-1], good + damaged, good + b"x", good + good[:5],
            good + pack(kind, b"9000,\x81\x30\x81"),
            good + pack(kind, b"9000,\xff\n"),
            good + pack(kind, b'9000,"unfinished'),
            good + pack(kind, b"9000," + "中".encode("gbk") * 1_400_000),
        ]
        for index, data in enumerate(bad):
            for offline in [True, False]:
                err = load(data, flags, offline=offline, error=True)
                assert "dry run" in err if offline else "rolled back, committed=0" in err, err
                assert int(err.split("read=")[1].split()[0]) >= 4096, err
                if index in (4, 5):
                    assert "CSV starting at line 9002: invalid source encoding" in err, err
                check_rows([[-1, "seed"]])
        reject_log = root / kind
        err = load(bad[4], [*flags, "--max-errors=10", "--rejects", reject_log], error=True)
        assert "rolled back, committed=0" in err and not reject_log.read_bytes()
        check_rows([[-1, "seed"]])
        for wrong in [b"", prefix, pack("gzip" if kind == "zstd" else "zstd", prefix)]:
            load(wrong, flags, offline=True, error=True)
        # Valid UTF-8 still works without specifying an encoding.
        load(good, flags[:1])
        assert sql("SELECT count(*) FROM items") == "9001"
        sql("DELETE FROM items WHERE i >= 0")
    load(b"1,\xff\n", [], offline=True, error=True)
    load(gzip.compress(b"1,a\n"), [], offline=True, error=True)
    print("stream input, physical lines and rollback passed")


def benchmark():
    count = 300_000
    note = "订单" + "abcd" * 24
    text = "".join(f"{i},{note}\n" for i in range(count))
    for encoding in ["utf8", "gb18030"]:
        raw = text.encode(encoding)
        for kind in [None, "gzip", "zstd"]:
            path = root / "bench"
            path.write_bytes(pack(kind, raw) if kind else raw)
            args = [*base, *columns, path]
            if encoding != "utf8":
                args.append("--source-encoding=gb18030")
            if kind:
                args.append(f"--compression={kind}")
            rates, peaks = [], []
            for _ in range(3):
                sql("TRUNCATE items")
                start = time.monotonic()
                with subprocess.Popen(args, env=env, stdout=subprocess.DEVNULL) as child:
                    _, status, usage = os.wait4(child.pid, 0)
                    child.returncode = os.waitstatus_to_exitcode(status)
                    assert child.returncode == 0
                rates.append(count / (time.monotonic() - start))
                peaks.append(usage.ru_maxrss / (1024**2 if sys.platform == "darwin" else 1024))
                assert sql(f"SELECT count(*),min(i),max(i),bool_and(note='{note}') FROM items") == (
                    f"{count}|0|{count-1}|t")
            print(encoding, kind, path.stat().st_size, round(statistics.median(rates)),
                  round(max(peaks), 1), flush=True)


with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
    root = Path(tmp)
    data_dir = root / "db"
    env = dict(PATH=os.environ["PATH"], PGHOST=tmp, PGPORT=str(20000 + secrets.randbelow(40000)),
               PGUSER="loader", PGDATABASE="postgres", PGCLIENTENCODING="UTF8")
    subprocess.run(["initdb", "--no-locale", "-E", "UTF8", "-U", "loader", "--auth-local=trust",
                    "--auth-host=reject", "-D", data_dir], check=True, env=env, stdout=subprocess.DEVNULL)
    try:
        subprocess.run(["pg_ctl", "-D", data_dir, "-l", root / "server.log", "-w", "start", "-o",
                        f"-c listen_addresses='' -k {tmp} -p {env['PGPORT']}"], check=True, env=env)
        suite()
        if "--bench" in sys.argv:
            benchmark()
    finally:
        subprocess.run(["pg_ctl", "-D", data_dir, "-w", "stop", "-m", "immediate"], check=True, env=env)
