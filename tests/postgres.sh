#!/usr/bin/env bash
set -euo pipefail
umask 077
root=$(mktemp -d /tmp/pgbulk.XXXXXXXX)
cleanup() {
    if [[ -f "$root/data/postmaster.pid" ]]; then
        pg_ctl -D "$root/data" -m immediate -w stop || return 1
    fi
    rm -rf "$root"
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP
initdb --no-locale -E UTF8 -U loader --auth-local=trust --auth-host=reject -D "$root/data" >/dev/null
pg_ctl -D "$root/data" -l "$root/server.log" -o "-c listen_addresses='' -k $root -p 55432" -w start
cargo build --locked
python3 tests/header.py "$root"
bash tests/date-order.sh "$root"
python3 tests/checkpoints.py "$root"
postgres --version
python3 tests/partition_conflicts.py "$root"
PGTEST_SOCKET="$root" cargo test --locked --test cli --test transactions -- --ignored
python3 tests/timezone.py "$root"
