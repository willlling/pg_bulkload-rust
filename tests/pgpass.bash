# Sourced by tls.sh with a private cluster, umask 077 and tracing off.
(
    export PGPASSFILE="$root/passfile"
    ca_args=(--ca-file "$root/ca.pem")
    reference() {
        env -i PATH="$PATH" PGHOST="$PGHOST" PGPORT="$PGPORT" PGUSER="$PGUSER" \
            PGDATABASE="$PGDATABASE" PGPASSFILE="$PGPASSFILE" PGSSLMODE=verify-full \
            PGSSLROOTCERT="$root/ca.pem" PGSSLCERT="$root/unused" PGGSSENCMODE=disable \
            PGCHANNELBINDING=require psql -XwAtq -c 'SELECT 1' >>"$root/output" 2>&1
    }

    # Generate SQL and the escaped CRLF file without passing secrets via argv.
    python3 - "$root" "$PGPORT" <<'PY' | sql 2>>"$root/setup.log"
import pathlib, secrets, sys
root, port = pathlib.Path(sys.argv[1]), sys.argv[2]
first = (root / "password").read_text().strip()
wrong = (root / "wrong").read_text().strip()
token = secrets.token_hex(32)
(root / "token").write_text(token + "\n")
second = token + ":a\\b"
print(f"""CREATE ROLE "second:role" LOGIN PASSWORD '{second}';
CREATE ROLE unbound LOGIN;
GRANT INSERT(id,note) ON public.notes TO "second:role";""")
escaped = second.replace("\\", "\\\\").replace(":", "\\:")
lines = ["# comment", "", "incomplete",
         f"LOCALHOST:*:*:*:{wrong}", f"localhost:0:*:*:{wrong}",
         f"*:*:another:*:{wrong}", f"*:*:*:another:{wrong}",
         f"localhost:{port}:postgres:second\\:role:{escaped}",
         f"localhost:{port}:postgres:importer:{first}", f"*:*:*:*:{wrong}"]
(root / "valid").write_bytes("\r\n".join(lines).encode())
PY
    cp "$root/valid" "$PGPASSFILE"
    for role in importer second:role; do
        export PGUSER="$role"
        reference
        printf '6,ok\nbad,rejected\n' | load "${args[@]}" "${ca_args[@]}" --max-errors 1 \
            --rejects "$root/$role.jsonl"
        grep -q 22P02 "$root/$role.jsonl"
        [[ $(sql -c 'SELECT id=6 AND encrypted FROM notes') == t ]]
        sql -c 'TRUNCATE notes'
    done
    export PGUSER=importer
    # A TLS session without SCRAM channel binding must still fail.
    PGUSER=unbound fail_load 'TCP connection failed' "${ca_args[@]}" "$root/batch"
    PGHOST=127.0.0.1 fail_load 'does not match' "${ca_args[@]}" "$root/batch"
    fail_load 22P02 "${ca_args[@]}" "$root/batch"
    fail_load 'issuer' --ca-file "$root/other.pem" "$root/batch"
    fail_load 'exactly one' "${good[@]}" "$root/batch"
    fail_load 'exactly one' "${ca_args[@]}" --password-env "$root/batch"

    check_failure() {
        if reference; then echo 'unexpected psql success' >&2; exit 1; fi
        fail_load "$1" "${ca_args[@]}" "$root/batch"
    }
    echo 'other:*:*:*:unused' >"$PGPASSFILE"
    check_failure 'no matching'
    { printf '*:*:*:*:'; cat "$root/wrong" "$root/valid"; } >"$PGPASSFILE"
    check_failure 28P01
    { echo '*:*:*:*:'; cat "$root/valid"; } >"$PGPASSFILE"
    fail_load 'nonempty' "${ca_args[@]}" "$root/batch"
    { printf '%09000d\n' 0; cat "$root/valid"; } >"$PGPASSFILE"
    fail_load 'too long' "${ca_args[@]}" "$root/batch"
    cp "$root/valid" "$PGPASSFILE"
    ln -s valid "$root/symlink"
    mkfifo "$root/fifo"
    for path in "$root/symlink" "$root/fifo" "$root" "$root/missing"; do
        PGPASSFILE="$path" fail_load PGPASSFILE "${ca_args[@]}" "$root/batch"
    done
    # Socket imports never consult PGPASSFILE, even when it is unusable.
    printf '7,socket\n' | PGHOST="$root" PGUSER=admin PGPASSFILE="$root/fifo" \
        load --schema public --table notes --column id --column note
    [[ $(sql -c 'SELECT id=7 AND NOT encrypted FROM notes') == t ]]
    sql -c 'TRUNCATE notes'
    for mode in 640 000; do
        chmod "$mode" "$PGPASSFILE"
        fail_load PGPASSFILE "${ca_args[@]}" "$root/batch"
    done
    if grep -Fq -f "$root/token" "$root/output" "$root"/*.jsonl "$root/server.log" "$root/setup.log"; then
        echo 'PGPASSFILE credential leak' >&2
        exit 1
    fi
    echo 'Verified PGPASSFILE against psql, TLS, rollback, redaction and file protections'
)
