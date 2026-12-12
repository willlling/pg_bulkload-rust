"""Run from the repository root after bash benchmarks/release.sh."""
import argparse
import filecmp
import json
import os
from pathlib import Path
import random
import signal
import subprocess
import sys
import tempfile
import time

PSQL = ["psql", "-XAt", "-v", "ON_ERROR_STOP=1", "-v", "VERBOSITY=verbose", "-c"]
RUST = ["target/release/pg-bulkload-rust", "--schema", "public", "--table",
        "notes", "--column", "id", "--column", "note"]
SEED = 1729


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def generate(root, rows, interval):
    rng = random.Random(SEED)
    rejected = []
    with (root / "input").open("wb") as source, (root / "valid").open("wb") as valid:
        for i in range(1, rows + 1):
            bad = interval and i % interval == 0
            key = "bad" if bad else str(i)
            line = f'{key},"样本,{rng.getrandbits(64):016x}"\n'
            source.write(line.encode())
            if bad:
                rejected.append((i, line))
            else:
                valid.write(line.encode())
    return rejected


def measure(root, cmd, env):
    # Use a small launcher on Linux to avoid inheriting Python's pre-exec RSS.
    linux = sys.platform == "linux"
    if linux:
        cmd = ["/usr/bin/time", "-q", "-f", "%M", "-o", root / "rss", *cmd]
    with (root / "input").open("rb") as source, (root / "output").open("w+b") as log:
        start = time.monotonic()
        with subprocess.Popen(cmd, stdin=source, stdout=log, stderr=log, env=env) as proc:
            _, status, usage = os.wait4(proc.pid, 0)
            elapsed = time.monotonic() - start
            proc.returncode = os.waitstatus_to_exitcode(status)
        log.seek(0)
        rss = int((root / "rss").read_text()) if linux else usage.ru_maxrss / 1024
        return proc.returncode, log.read().decode().strip(), elapsed, rss


def compare(root, env, case, rows, interval):
    bad = generate(root, rows, interval)
    rejects = root / (case + ".jsonl")
    for native in (True, False):
        subprocess.run(PSQL + ["TRUNCATE public.notes"], env=env, check=True,
                       stdout=subprocess.DEVNULL)
        if native:
            cmd = PSQL + ["COPY public.notes(id,note) FROM STDIN WITH (FORMAT csv)"]
        else:
            cmd = RUST.copy()
            if bad:
                cmd += ["--max-errors", str(len(bad)), "--rejects", rejects]
        code, output, seconds, rss = measure(root, cmd, env)
        aborted = native and bool(bad)
        count = 0 if aborted else rows - len(bad)
        if aborted:
            require(code > 0 and "22P02" in output, output)
        elif native:
            require(code == 0 and output == f"COPY {rows}", output)
        else:
            expected = f"read={rows} accepted={count} rejected={len(bad)} committed={count}"
            require(code == 0 and output == expected, output)
            if bad:
                with rejects.open(encoding="utf8") as lines:
                    records = [json.loads(line) for line in lines]
                require([(r["line"], r["raw"]) for r in records] == bad and
                        all(r["reason"].startswith("22P02 ") for r in records),
                        "wrong reject records")

        actual = subprocess.check_output(PSQL + ["SELECT count(*) FROM public.notes"], env=env)
        require(int(actual) == count, f"expected {count}, found {actual!r}")
        if not aborted:
            query = "COPY (SELECT id,note FROM public.notes ORDER BY id) TO STDOUT (FORMAT csv)"
            with (root / "actual").open("wb") as dest:
                subprocess.run(PSQL + [query], env=env, check=True, stdout=dest)
            require(filecmp.cmp(root / "actual", root / "valid", shallow=False),
                    "export differs from expected CSV")
        rate = "-" if aborted else f"{rows / seconds:.0f}"
        rejected = "abort" if aborted else len(bad)
        print(case, "psql" if native else "rust", rows, count, rejected,
              f"{seconds:.6f}", rate, f"{rss:.0f}", flush=True)


def benchmark(root, rows):
    data = root / "data"
    env = dict(PATH=os.environ["PATH"], HOME=str(root), LC_ALL="C",
               PGHOST=str(root), PGUSER="loader", PGDATABASE="postgres", PGPORT="55432")
    subprocess.run(["postgres", "--version"], env=env, check=True)
    subprocess.run(["initdb", "--no-locale", "-E", "UTF8", "-U", "loader",
                    "--auth-local=trust", "--auth-host=reject", "-D", data],
                   env=env, check=True, stdout=subprocess.DEVNULL)
    ctl = ["pg_ctl", "-D", data, "-w"]
    options = (f"-c listen_addresses='' -k {root} -p 55432 "
               "-c log_min_messages=fatal -c log_min_error_statement=panic")
    try:
        subprocess.run(ctl + ["-l", root / "server.log", "-o", options, "start"],
                       env=env, check=True)
        subprocess.run(PSQL + ["CREATE TABLE public.notes(id integer PRIMARY KEY, note text)"],
                       env=env, check=True)
        print("case client input committed rejected seconds input_rows/s client_peak_KiB")
        compare(root, env, "clean", rows, 0)
        compare(root, env, "control", 10000, 0)
        compare(root, env, "mixed", 10000, 1000)
        compare(root, env, "small", 256, 0)
        compare(root, env, "invalid", 256, 1)
    finally:
        if (data / "postmaster.pid").exists():
            subprocess.run(ctl + ["-m", "immediate", "stop"], env=env, check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--rows", type=int, default=100000)
    args = parser.parse_args()
    if not 1 <= args.rows <= 2147483647:
        parser.error("--rows must fit a positive PostgreSQL integer")
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="pgbench-") as directory:
        benchmark(Path(directory), args.rows)
