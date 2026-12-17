#!/usr/bin/env bash
set +x
set -euo pipefail
umask 077
unset PGPASSFILE PGPASSWORD PGBULK_PASSWORD
cargo build --locked
unset SSL_CERT_FILE SSL_CERT_DIR
bin=${CARGO_TARGET_DIR:-target}/debug/pg-bulkload-rust
root=$(mktemp -d /tmp/pgbulk-tls.XXXXXXXX)
data="$root/data"
cleanup() {
    if [[ -f "$data/postmaster.pid" ]]; then
        pg_ctl -D "$data" -m immediate -w stop || return 1
    fi
    rm -rf "$root"
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP

for ca in ca other; do
    openssl req -x509 -newkey rsa:2048 -nodes -sha256 -days 1 -subj "/CN=$ca" \
        -addext 'basicConstraints=critical,CA:TRUE' \
        -keyout "$root/$ca.key" -out "$root/$ca.pem" 2>"$root/key.log"
done
openssl req -new -newkey rsa:2048 -nodes -subj /CN=localhost \
    -keyout "$root/server.key" -out "$root/server.csr" 2>"$root/key.log"
printf '%s\n' 'subjectAltName=DNS:localhost' 'extendedKeyUsage=serverAuth' >"$root/extensions"
openssl x509 -req -sha256 -days 1 -in "$root/server.csr" -CA "$root/ca.pem" \
    -CAkey "$root/ca.key" -set_serial 1 -extfile "$root/extensions" -out "$root/server.pem"

export PGHOST=localhost PGUSER=importer PGDATABASE=postgres
PGPORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
export PGPORT
initdb --no-locale -E UTF8 -U admin --auth-local=trust --auth-host=reject -D "$data" >/dev/null
# Permit SCRAM even without TLS so a client downgrade would be observable.
printf '%s\n' 'local all admin trust' 'host postgres importer,second:role 127.0.0.1/32 scram-sha-256' \
    'host postgres importer,second:role ::1/128 scram-sha-256' \
    'hostssl postgres iam 127.0.0.1/32 password' 'hostssl postgres iam ::1/128 password' \
    'hostssl postgres unbound 127.0.0.1/32 trust' 'hostssl postgres unbound ::1/128 trust' >"$data/pg_hba.conf"
printf '%s\n' "listen_addresses='127.0.0.1,::1'" "port=$PGPORT" "unix_socket_directories='$root'" \
    "ssl_cert_file='$root/server.pem'" "ssl_key_file='$root/server.key'" \
    "password_encryption='scram-sha-256'" "log_min_error_statement=panic" >>"$data/postgresql.conf"
start() {
    pg_ctl -D "$data" -l "$root/server.log" -o "-c ssl=$1" -w start
}
sql() {
    env -i PATH="$PATH" PGPASSFILE="$root/unused" psql -XAtq -v ON_ERROR_STOP=1 -h "$root" -p "$PGPORT" -U admin -d postgres "$@"
}
start on
postgres --version
openssl rand -hex 32 >"$root/password"
openssl rand -hex 32 >"$root/wrong"
printf "CREATE ROLE importer LOGIN PASSWORD '%s';\n" "$(cat "$root/password")" | sql 2>"$root/setup.log"
sql -c 'CREATE FUNCTION ssl_is_used() RETURNS boolean LANGUAGE sql AS $$
    SELECT ssl FROM pg_catalog.pg_stat_ssl WHERE pid=pg_backend_pid()
$$;
CREATE TABLE public.notes (
    id integer PRIMARY KEY, note text,
    encrypted boolean DEFAULT public.ssl_is_used()
);'
sql -c 'GRANT INSERT(id,note) ON public.notes TO importer'
args=(--tcp --schema public --table notes --column id --column note)
load() {
    "$bin" "$@" >>"$root/output" 2>>"$root/errors"
}
good=(--ca-file "$root/ca.pem" --password-file "$root/password")
sql -c 'CREATE TABLE mapped_tls (id integer, note text, encrypted boolean DEFAULT public.ssl_is_used());
    GRANT INSERT ON mapped_tls TO importer'
printf 'note,id\n"你好, TLS",42\n' |
    load --tcp "${good[@]}" --schema public --table mapped_tls --map-header
[[ $(sql -c "SELECT id=42 AND note='你好, TLS' AND encrypted FROM mapped_tls") == t ]]
load "${args[@]}" "${good[@]}" --header examples/data.csv
grep -q 'read=4 accepted=4 rejected=0 committed=4' "$root/output"
[[ $(sql -c "SELECT count(*)=4 AND bool_and(encrypted IS TRUE) AND
    array_agg(note ORDER BY id) IS NOT DISTINCT FROM
    ARRAY['你好, \"Rust\"', NULL, '', E'第一行\\n第二行'] AND
    array_agg(id ORDER BY id)=ARRAY[1,2,3,4] FROM notes") == t ]]
sql -c 'TRUNCATE notes'
printf '5,ok\nbad,rejected\n' | PGBULK_PASSWORD="$(cat "$root/password")" \
    load "${args[@]}" --ca-file "$root/ca.pem" --password-env --max-errors 1 --rejects "$root/rejects"
[[ $(sql -c 'SELECT id FROM notes') == 5 ]]
grep -q 22P02 "$root/rejects"
cat "$root/errors" >>"$root/output"
sql -c 'TRUNCATE notes'
awk 'BEGIN {for (i=1;i<=4096;i++) print i ",ok"; print "bad,abort"}' >"$root/batch"
fail_load() {
    local pattern=$1
    shift
    : >"$root/errors"
    if load "${args[@]}" "$@"; then
        echo "unexpected import success" >&2
        exit 1
    fi
    grep -q "$pattern" "$root/errors" || { echo "unexpected diagnostic (expected $pattern)" >&2; exit 1; }
    cat "$root/errors" >>"$root/output"
    [[ $(sql -c 'SELECT count(*) FROM notes') == 0 ]]
}
# shellcheck disable=SC1091
source tests/pgpass.bash
fail_load 22P02 "${good[@]}" "$root/batch"
printf '6,test\n' >"$root/input"
# No process overrides: the host store must not trust this disposable CA.
native=(--system-roots --password-file "$root/password")
fail_load 'issuer' "${native[@]}" "$root/input"
(
    # Override discovery only inside this test. Never install a root.
    export SSL_CERT_FILE="$root/ca.pem"
    PGPASSFILE="$root/valid" load "${args[@]}" --system-roots "$root/input"
    [[ $(sql -c 'SELECT id=6 AND encrypted FROM notes') == t ]]
    sql -c 'TRUNCATE notes'
    PGUSER=unbound fail_load 'TCP connection failed' "${native[@]}" "$root/input"
    PGHOST=127.0.0.1 fail_load 'does not match' "${native[@]}" "$root/input"
    fail_load 'issuer' --ca-file "$root/other.pem" --password-file "$root/password" "$root/input"
    SSL_CERT_FILE="$root/other.pem" fail_load 'issuer' "${native[@]}" "$root/input"
    : >"$root/empty.pem"
    SSL_CERT_FILE="$root/empty.pem" fail_load 'no usable system roots' "${native[@]}" "$root/input"
    SSL_CERT_FILE="$root/private-source" fail_load 'cannot load system roots' "${native[@]}" "$root/input"
    ! grep -q private-source "$root/output" || exit 1
)
echo 'Verified platform rejection, process roots, PGPASSFILE, binding and trust isolation'
fail_load 'TCP connection failed' --pool-scram "${good[@]}" "$root/input"
if [[ ${GITHUB_ACTIONS:-} == true && ${TEST_POOL:-0} != 1 ]]; then
    echo 'GitHub Actions requires the PgBouncer session pool regression' >&2
    exit 1
fi
if [[ ${TEST_POOL:-0} == 1 ]]; then
    python3 tests/pool.py "$root" "$bin"
fi
fail_load 'issuer' --ca-file "$root/other.pem" --password-file "$root/password" "$root/input"
PGHOST=127.0.0.1 fail_load 'does not match' "${good[@]}" "$root/input"
fail_load 28P01 --ca-file "$root/ca.pem" --password-file "$root/wrong" "$root/input"

python3 tests/iam.py "$root" "$bin"

# shellcheck disable=SC1091
source tests/mtls.bash

# One header spans two physical lines. Batch two starts with a multiline duplicate.
sql -c "CREATE TABLE events (
    id integer PRIMARY KEY, day date, note text,
    encrypted boolean DEFAULT public.ssl_is_used()
);
GRANT INSERT(id,day,note) ON events TO importer;
ALTER ROLE importer SET DateStyle = 'ISO, DMY';"
cat >"$root/base.ctl" <<'CTL'
WRITER=BUFFERED
INPUT=stdin
TABLE=public.events
QUOTE=|
ESCAPE=|
NULL='NA'
SKIP=2
CTL
cat >"$root/events.csv" <<'CSV'
id,day,|note
header|
1,01/02/03,'NA'
2,01/02/03,NA
3,01/02/03,|row||3|
CSV
awk 'BEGIN {
    print "4,01/02/03,|a\rb|"
    for (i=5;i<=4096;i++) print i ",01/02/03,row" i
}' >>"$root/events.csv"
cat >>"$root/events.csv" <<'CSV'
1,01/02/03,|private-duplicate
continued|
private-integer,01/02/03,invalid
4097,01/02/03,row4097
CSV
# Check each invocation independently. Retain both streams for the leak checks.
load_events() {
    local rc=0
    "$bin" --control "$root/events.ctl" --column id --column day --column note "$@" \
        <"$root/events.csv" >"$root/events.out" 2>"$root/events.err" || rc=$?
    cat "$root/events.out" "$root/events.err" >>"$root/output"
    return "$rc"
}
{ cat "$root/base.ctl"; echo LIMIT=2; } >"$root/events.ctl"
if load_events --tcp "${good[@]}" --max-data-errors 1 --rejects "$root/finite.jsonl"; then
    echo 'finite LIMIT unexpectedly allowed rejects' >&2
    exit 1
else
    [[ $? == 1 && ! -e "$root/finite.jsonl" && ! -s "$root/events.out" ]]
    grep -q 'LIMIT=INFINITE' "$root/events.err"
fi
{ cat "$root/base.ctl"; echo LIMIT=INFINITE; } >"$root/events.ctl"
load_events --dry-run
[[ $(cat "$root/events.out") == 'read=4099 accepted=4099 rejected=0 committed=0' ]]
for case_name in duplicate data retry; do
    dup=1
    bad=1
    case "$case_name" in
        duplicate) dup=0 ;;
        data) bad=0 ;;
    esac
    log="$root/$case_name.jsonl"
    if load_events --tcp "${good[@]}" --max-duplicate-errors "$dup" \
        --max-data-errors "$bad" --rejects "$log"; then
        [[ $case_name == retry ]]
        [[ $(cat "$root/events.out") == 'read=4099 accepted=4097 rejected=2 committed=4097' ]]
        [[ $(sql -c "SELECT count(*)=4097 AND bool_and(
            encrypted IS TRUE AND id BETWEEN 1 AND 4097
            AND day IS NOT DISTINCT FROM DATE '2001-02-03'
            AND note IS NOT DISTINCT FROM
                CASE id WHEN 1 THEN NULL WHEN 2 THEN 'NA'
                        WHEN 3 THEN 'row|3' WHEN 4 THEN 'a'||chr(13)||'b'
                        ELSE 'row'||id END) FROM events") == t ]]
    else
        [[ $? == 1 && $case_name != retry && ! -s "$root/events.out" ]]
        grep -q "$case_name error limit exceeded" "$root/events.err"
        grep -q 'committed=0' "$root/events.err"
        [[ $(sql -c 'SELECT count(*) FROM events') == 0 ]]
    fi
    python3 - "$log" "$case_name" <<'PY'
import json, os, stat, sys

path, case = sys.argv[1:]
expected = [
    dict(record=4097, line=4099, category="duplicate", count=1, reason="23505 unique violation"),
    dict(record=4098, line=4101, category="data", count=1, reason="22P02 invalid text representation"),
]
with open(path, encoding="utf-8") as stream:
    if stat.S_IMODE(os.fstat(stream.fileno()).st_mode) != 0o600:
        sys.exit("unsafe reject permissions")
    if case == "duplicate":
        expected.pop()
    if [json.loads(line) for line in stream] != expected:
        sys.exit("unexpected reject metadata")
PY
    echo "Verified control + TLS ($case_name), including row counts and reject metadata"
done
if grep -Fq -e private-duplicate -e private-integer "$root/output" "$root"/*.jsonl; then
    echo 'rejected input leaked' >&2
    exit 1
fi

sql -c "CREATE TABLE moments (instant timestamptz, wall timestamp,
    zone text DEFAULT current_setting('TimeZone'), encrypted boolean DEFAULT public.ssl_is_used());
    GRANT INSERT ON moments TO importer;
    ALTER ROLE importer SET TimeZone='Asia/Tokyo'"
printf 'WRITER=BUFFERED\nINPUT=stdin\nTABLE=public.moments\n' >"$root/zone.ctl"
load --tcp "${good[@]}" --control "$root/zone.ctl" --column instant --column wall \
    --timezone America/New_York <<<"2024-07-01 23:30:00.123456,2024-07-01 23:30:00.123456"
[[ $(sql -c "SELECT encrypted AND zone='America/New_York'
    AND extract(epoch FROM instant)=extract(epoch FROM timestamptz '2024-07-02 03:30:00.123456+00')
    AND wall=timestamp '2024-07-01 23:30:00.123456' FROM moments") == t ]]

pg_ctl -D "$data" -m fast -w stop
start off
fail_load 'TLS handshake' --pool-scram "${good[@]}" "$root/input"
fail_load 'TLS handshake' "${good[@]}" "$root/input"
awk 'length >= 48 || /BEGIN .*PRIVATE KEY/' "$root"/*.key >"$root/patterns"
if grep -Fq -f "$root/patterns" -f "$root/password" -f "$root/wrong" \
    "$root/output" "$root/rejects" "$root"/*.jsonl "$root"/*.log; then
    echo 'credential leak' >&2
    exit 1
fi
echo 'Verified TLS, SCRAM, field values, rejects, rollback and connection failures'
