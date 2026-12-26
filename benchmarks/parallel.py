"""Run from repo root on macOS after cargo build --locked --release."""
import argparse
import os
import re
import statistics
import subprocess
import tempfile
import time
from pathlib import Path


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout.strip()


def sql(query):
    return run("psql", "-XqAt", "-v", "ON_ERROR_STOP=1", "-c", query)


def benchmark(path, checkpoint):
    with path.open("wb") as stream:
        for i in range(500_000):
            row = (f'{i},"' + 'a中""xyz,' * 32 + ('\r\nx' if i % 10 == 0 else '')
                   + '",' + ('' if i % 4 == 0 else 'foo') + '\r\n')
            stream.write(row.encode())
    print(run("postgres", "-V"), run("rustc", "-V"), path.stat().st_size)
    ddl = """CREATE TABLE public.bench(seq bigint generated always as identity,
                                      id integer, payload text, extra text)"""
    if checkpoint:
        sql(Path("examples/checkpoints.sql").read_text())
    else:
        sql(ddl)
    results = {1: [], 4: []}
    for mode in (1, 4) * 6:
        # Each checkpoint job requires a fresh target OID.
        sql("DROP TABLE IF EXISTS public.bench; " + ddl if checkpoint
            else "TRUNCATE public.bench RESTART IDENTITY")
        args = ["target/release/pg-bulkload-rust", "--schema", "public",
                "--table", "bench", "--column", "id", "--column", "payload",
                "--column", "extra"]
        if mode > 1:
            args.extend(["--threads", str(mode)])
        if checkpoint:
            args.extend(["--commit-rows", "50000"])
        start = time.monotonic()
        process = subprocess.run(["/usr/bin/time", "-l", *args, path],
                                 capture_output=True, text=True, check=True)
        elapsed = time.monotonic() - start
        rss = int(re.search(r"(\d+) +maximum resident set size", process.stderr)[1])
        if checkpoint:
            assert process.stdout.strip().endswith(" confirmed_rows=500000 complete")
            assert sql("""SELECT committed,complete FROM bulkload.jobs
                          WHERE target='public.bench'::regclass""") == "500000|t"
        elif process.stdout.strip() != "read=500000 accepted=500000 rejected=0 committed=500000":
            raise RuntimeError(process.stdout)
        verified = sql(r"""
            SELECT count(*) = 500000 AND count(DISTINCT seq) = 500000
               AND min(seq) = 1 AND max(seq) = 500000
               AND bool_and(id IS NOT DISTINCT FROM seq - 1
                    AND payload IS NOT DISTINCT FROM repeat('a中"xyz,', 32)
                        || CASE WHEN id % 10 = 0 THEN E'\r\nx' ELSE '' END
                    AND extra IS NOT DISTINCT FROM CASE WHEN id % 4 <> 0 THEN 'foo' END)
            FROM public.bench""")
        if verified != "t":
            raise RuntimeError("content or order mismatch")
        timing = next(line for line in process.stderr.splitlines() if " real " in line)
        print(mode, round(elapsed, 4), rss, timing, flush=True)
        results[mode].append((elapsed, rss))
    for mode, samples in results.items():
        times, peaks = zip(*samples[1:])  # discard one warmup per mode
        median = statistics.median(times)
        print(mode, median, 500000 / median, path.stat().st_size / 2**20 / median,
              statistics.median(peaks) / 2**20, max(peaks) / 2**20)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--checkpoint", action="store_true")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(dir="/tmp") as directory:
        for name in list(os.environ):
            if name.startswith("PG"):
                del os.environ[name]
        os.environ.update(PGHOST=directory, PGUSER="loader", PGDATABASE="postgres",
                          PGPORT="55432", LC_ALL="C")
        root = Path(directory)
        data = root / "db"
        run("initdb", "-D", data, "-U", "loader", "-E", "UTF8", "--no-locale",
            "--auth-host=reject", "--auth-local=trust")
        try:
            run("pg_ctl", "-D", data, "-l", root / "server.log", "-o",
                f"-h '' -k {root} -p 55432", "-w", "start")
            benchmark(root / "input.csv", options.checkpoint)
        finally:
            if (data / "postmaster.pid").exists():
                run("pg_ctl", "-D", data, "-m", "immediate", "-w", "stop")
