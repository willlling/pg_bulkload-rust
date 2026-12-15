"""Only for the private tests/postgres.sh cluster."""
import os
from pathlib import Path
import subprocess
import sys

root = Path(sys.argv[1])
binary = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug/pg-bulkload-rust"
env = dict(PATH=os.environ["PATH"], PGHOST=str(root), PGPORT="55432",
           PGDATABASE="postgres", PGUSER="loader")
target = ["--schema", "public", "--table", "moments"]
columns = ["--column", "id", "--column", "instant", "--column", "wall"]
control = root / "zone.ctl"
control.write_text("WRITER=BUFFERED\nINPUT=stdin\nTABLE=public.moments\n")


def sql(query):
    return subprocess.check_output(["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-c", query],
                                   env=env, text=True).strip()


def load(data, *args, ctl=False, offline=False, error=None):
    source = ["--control", control] if ctl else target
    settings = dict(PATH=env["PATH"]) if offline else env
    result = subprocess.run([binary, *source, *columns, *args], env=settings,
                            input=data, text=True, capture_output=True, timeout=15)
    if error:
        assert result.returncode and error in result.stderr, result
        assert "Asia/Tokyo\n" not in result.stderr, result
    else:
        assert result.returncode == 0, result
    return result.stdout


winter = "2024-01-15 00:15:00.123456"
summer = "2024-07-15 23:30:00.654321"
offset = "2024-01-15 00:15:00+09"
rows = f"1,{winter},{winter}\n2,{summer},{summer}\n3,{offset},{offset}\n"
assert "committed=0" in load(rows, "--dry-run", "--timezone", "Missing/Zone", offline=True)
for bad in ["PST", "UTC+1", "Asia/Tokyo\n", "Asia/Tokyo';--"]:
    load(rows, "--dry-run", "--timezone", bad, offline=True, error="--timezone")
load(rows, "--timezone", "UTC", "--timezone", "Asia/Tokyo", offline=True, error="--timezone")

sql("""CREATE ROLE east_tz LOGIN;
       CREATE ROLE west_tz LOGIN;
       ALTER ROLE east_tz SET TimeZone='Asia/Tokyo';
       ALTER ROLE west_tz SET TimeZone='America/Los_Angeles';
       CREATE TABLE moments(id int, instant timestamptz, wall timestamp,
                            zone text DEFAULT current_setting('TimeZone'));
       GRANT INSERT, SELECT, DELETE ON moments TO east_tz, west_tz""")
for role, default, offsets in [("east_tz", "Asia/Tokyo", ("+09", "+09")),
                               ("west_tz", "America/Los_Angeles", ("-08", "-07"))]:
    env["PGUSER"] = role
    for name, (jan, jul) in [(None, offsets), ("UTC", ("+00", "+00")),
                             ("America/New_York", ("-05", "-04"))]:
        args = ["--timezone", name] if name else []
        load(rows, *args, ctl=bool(name))
        # Independent session, fixed offsets, no implicit conversions via its zone.
        assert sql("SHOW TimeZone") == default
        assert sql(f"""
            WITH expected(id, ts, local_ts) AS (VALUES
                (1, timestamptz '{winter}{jan}', timestamp '{winter}'),
                (2, timestamptz '{summer}{jul}', timestamp '{summer}'),
                (3, timestamptz '2024-01-14 15:15:00+00', timestamp '2024-01-15 00:15:00'))
            SELECT count(*), count(*) FILTER (WHERE
                extract(epoch FROM instant) = extract(epoch FROM ts)
                AND wall = local_ts AND zone = '{name or default}')
            FROM moments FULL JOIN expected USING (id)
        """) == "3|3"
        sql("DELETE FROM moments")

load("""1,2024-03-10 02:30,2024-03-10 02:30
2,2024-11-03 01:30,2024-11-03 01:30
3,2024-11-03 01:30-04,2024-11-03 01:30
""", "--timezone", "America/New_York")
assert sql("""SELECT array_agg(instant AT TIME ZONE 'UTC' ORDER BY id) =
              ARRAY[timestamp '2024-03-10 07:30', timestamp '2024-11-03 06:30',
                    timestamp '2024-11-03 05:30'] FROM moments""") == "t"
sql("DELETE FROM moments")
# Sequence increments survive rollback and would expose even a rolled-back COPY.
env["PGUSER"] = "loader"
sql("ALTER TABLE moments ADD COLUMN attempt serial")
load(rows, "--timezone", "Missing/Zone", error="unknown --timezone")
assert sql("SELECT is_called FROM moments_attempt_seq") == "f"
load(rows * 1400 + "4,invalid,2024-01-01\n", "--timezone", "UTC", error="rolled back")
assert sql("SELECT count(*) FROM moments") == "0"
print("Verified inherited and explicit TimeZone, epoch, wall time and rollback")
