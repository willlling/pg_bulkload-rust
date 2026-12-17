# Sourced by tls.sh. Keep mTLS enabled for the control-file tests.
issue() {
    local name=$1 cn=$2 issuer=$3 serial=$4
    openssl req -new -newkey rsa:2048 -nodes -subj "/CN=$cn" \
        -keyout "$root/$name.key" -out "$root/$name.csr" 2>"$root/key.log"
    printf '%s\n' "$5" >"$root/extensions"
    openssl x509 -req -sha256 -days 1 -in "$root/$name.csr" -CA "$root/$issuer.pem" \
        -CAkey "$root/$issuer.key" -set_serial "$serial" -extfile "$root/extensions" \
        -out "$root/$name.pem"
}
issue intermediate issuing ca 2 'basicConstraints=critical,CA:TRUE,pathlen:0'
issue leaf importer intermediate 3 'extendedKeyUsage=clientAuth'
issue stranger stranger ca 4 'extendedKeyUsage=clientAuth'
issue untrusted importer other 5 'extendedKeyUsage=clientAuth'
cat "$root/leaf.pem" "$root/intermediate.pem" >"$root/chain.pem"
pg_ctl -D "$data" -m fast -w stop
printf "ssl_ca_file='%s/ca.pem'\n" "$root" >>"$data/postgresql.conf"
printf '%s\n' 'local all admin trust' \
    'hostssl postgres importer 127.0.0.1/32 scram-sha-256 clientcert=verify-full' \
    'hostssl postgres importer ::1/128 scram-sha-256 clientcert=verify-full' >"$data/pg_hba.conf"
start on
cert=(--cert-file "$root/chain.pem")
pair=("${cert[@]}" --key-file "$root/leaf.key")
fail_load 'TCP connection failed' "${good[@]}" "$root/input"
for name in leaf untrusted; do
    fail_load 'TCP connection failed' "${good[@]}" --cert-file "$root/$name.pem" \
        --key-file "$root/$name.key" "$root/input"
done
fail_load 28P01 "${good[@]}" --cert-file "$root/stranger.pem" --key-file "$root/stranger.key" "$root/input"
fail_load 'mismatched' "${good[@]}" "${cert[@]}" --key-file "$root/stranger.key" "$root/input"
ln -s leaf.key "$root/link"
cp "$root/leaf.key" "$root/public"
chmod 640 "$root/public"
cp "$root/leaf.key" "$root/unreadable"
chmod 000 "$root/unreadable"
for name in link public unreadable missing; do
    fail_load 'client key file' "${good[@]}" "${cert[@]}" --key-file "$root/$name" "$root/input"
done
fail_load 'cannot open client certificate' "${good[@]}" --cert-file "$root/missing" \
    --key-file "$root/leaf.key" "$root/input"
fail_load 'unencrypted PEM' "${good[@]}" "${cert[@]}" --key-file "$root/password" "$root/input"
fail_load 'issuer' "${pair[@]}" --ca-file "$root/other.pem" --password-file "$root/password" "$root/input"
fail_load 28P01 "${pair[@]}" --ca-file "$root/ca.pem" --password-file "$root/wrong" "$root/input"
good+=("${pair[@]}")
PGHOST=127.0.0.1 fail_load 'does not match' "${good[@]}" "$root/input"
fail_load 22P02 "${good[@]}" "$root/batch"

sql -c 'CREATE FUNCTION peer() RETURNS text LANGUAGE sql AS $$
    SELECT client_dn || chr(58) || issuer_dn FROM pg_catalog.pg_stat_ssl WHERE pid=pg_backend_pid()
$$; ALTER TABLE notes ADD COLUMN peer text DEFAULT public.peer()'
# Sample the real command line with stdin open, then exercise reject redaction.
python3 - "$root" "$bin" "${args[@]}" "${good[@]}" <<'PY'
import pathlib, subprocess, sys

root = pathlib.Path(sys.argv[1])
args = sys.argv[2:] + ["--max-errors", "1", "--rejects", str(root / "peer.jsonl")]
with (root / "output").open("ab") as log, subprocess.Popen(
    args, stdin=subprocess.PIPE, stdout=log, stderr=log
) as proc:
    subprocess.run(["ps", "-ww", "-p", str(proc.pid), "-o", "command="], check=True, stdout=log)
    proc.communicate(b"6,ok\nbad,rejected\n", timeout=30)
    sys.exit(proc.returncode)
PY
[[ $(sql -c "SELECT id=6 AND encrypted AND peer='/CN=importer:/CN=issuing' FROM notes") == t ]]
grep -q 22P02 "$root/peer.jsonl"
sql -c 'TRUNCATE notes'
SSL_CERT_FILE="$root/ca.pem" load "${args[@]}" "${native[@]}" "${pair[@]}" "$root/input"
[[ $(sql -c "SELECT id=6 AND encrypted AND peer='/CN=importer:/CN=issuing' FROM notes") == t ]]
sql -c 'TRUNCATE notes'
echo 'Verified mTLS chain, role, SCRAM, server identity, key protections and rollback'
