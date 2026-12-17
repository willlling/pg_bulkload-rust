"""Run only inside tests/tls.sh. No cloud credentials or endpoints."""
import os
from pathlib import Path
import secrets
import socket
import ssl
import struct
import subprocess
import sys

if not __debug__:
    sys.exit("IAM tests require Python assertions")

root, binary = Path(sys.argv[1]), sys.argv[2]
env = {key: os.environ[key] for key in ("PATH", "PGDATABASE", "PGPORT")}
env.update(PGHOST="localhost", PGUSER="iam")
token = root / "iam-token"
old, new = (secrets.token_hex(48) + "?x=%2F+&y=" + "a" * 5000 for _ in range(2))
token.write_bytes(old.encode() + b"\r\n")
token.chmod(0o400)
rejects = root / "iam.jsonl"


def sql(query):
    # Keep synthetic credentials out of argv, diagnostics and shell history.
    result = subprocess.run(
        ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-h", root, "-p", env["PGPORT"],
         "-U", "admin", "-d", "postgres"], env=env, input=query, text=True,
        capture_output=True, timeout=10)
    assert result.returncode == 0, "IAM fixture SQL failed"
    return result.stdout.strip()


def command(*extra, source=token, ca="ca", tcp=True, ordinary=False):
    args = [binary, "--schema", "public", "--table", "notes",
            "--column", "id", "--column", "note"]
    if tcp:
        args.extend(["--tcp", "--ca-file", root / f"{ca}.pem"])
    return [*args, "--password-file" if ordinary else "--iam-token-file",
            source, *extra, root / "input"]


def check(result, success=False, expected=""):
    output = result.stdout + result.stderr
    for secret in (old, new, (root / "password").read_text().strip()):
        assert secret[:40] not in output
    assert (result.returncode == 0) == success and expected in output, "unexpected IAM result"


def load(*extra, success=False, expected="", settings=None, **kwargs):
    result = subprocess.run(command(*extra, **kwargs), env={**env, **(settings or {})},
                            capture_output=True, text=True, timeout=15)
    check(result, success, expected)


sql(f"CREATE ROLE iam LOGIN PASSWORD '{old}'; GRANT SELECT, INSERT ON notes TO iam;")
for args in [("--password-file", root / "password"), ("--password-env",),
             ("--pool-scram",), ("--dry-run",),
             ("--cert-file", root / "server.pem", "--key-file", root / "server.key")]:
    load(*args, expected="cannot be used")
load(tcp=False, expected="--tcp")
for key in ("PGPASSFILE", "PGPASSWORD", "PGBULK_PASSWORD"):
    load(settings={key: ""}, expected="unset")
link = root / "iam-link"
link.symlink_to(token)
bad = root / "iam-bad"
bad.write_text(old)
bad.chmod(0o640)
for path in (bad, link, root, root / "fifo", root / "missing"):
    load(source=path, expected="IAM token file")
bad.chmod(0o600)
bad.write_bytes(old.encode() + b"\xff")
load(source=bad, expected="cannot read IAM token")
load(settings={"PGUSER": "importer"}, expected="TCP connection failed")
load(settings={"PGUSER": "unbound"}, expected="TCP connection failed")
load(ordinary=True, source=root / "password", expected="TCP connection failed")
assert sql("SELECT count(*) FROM notes") == "0"
load(success=True, expected="committed=1")
assert sql("SELECT id,note,encrypted FROM notes") == "6|test|t"
sql(f"TRUNCATE notes; ALTER ROLE iam PASSWORD '{new}';")
load(expected="28P01")
load("--commit-rows", "1", expected="job=unverified")
assert sql("SELECT count(*) FROM notes") == "0"
bad.write_text(new + "\n")
bad.replace(token)
sql(Path("examples/checkpoints.sql").read_text() + """
GRANT USAGE ON SCHEMA bulkload TO iam;
GRANT SELECT, INSERT, UPDATE ON bulkload.jobs TO iam;
GRANT EXECUTE ON FUNCTION pg_control_system() TO iam;
GRANT UPDATE ON notes TO iam;""")
load("--commit-rows", "1", success=True, expected="confirmed_rows=1 complete")
assert sql("SELECT id,encrypted FROM notes") == "6|t"
sql("TRUNCATE notes")
(root / "input").write_text("bad,reject\n6,test\n")
load("--max-errors", "1", "--rejects", rejects, success=True, expected="rejected=1")
assert "22P02" in rejects.read_text()
sql("TRUNCATE notes")
(root / "input").write_text("6,test\n")


def exact(stream, size):
    data = bytearray()
    while len(data) < size:
        part = stream.recv(size - len(data))
        assert part
        data.extend(part)
    return data


def body(stream):
    size, = struct.unpack("!I", exact(stream, 4))
    assert 4 <= size <= 65541
    return exact(stream, size - 4)


def challenge(code, payload=b""):
    return b"R" + struct.pack("!II", 8 + len(payload), code) + payload


context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(root / "server.pem", root / "server.key")
plain = challenge(3)


def probe(frame, *, host="localhost", ca="ca", ordinary=False):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        settings = dict(env, PGPORT=str(listener.getsockname()[1]), PGHOST=host)
        args = command(ca=ca, ordinary=ordinary, source=root / "password" if ordinary else token)
        with subprocess.Popen(args, env=settings, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True) as client:
            conn, _ = listener.accept()
            with conn:
                conn.settimeout(5)
                assert exact(conn, 8) == struct.pack("!II", 8, 80877103)
                conn.sendall(b"N" if frame is None else b"S")
                if frame is None:
                    assert not conn.recv(1)
                elif ca != "ca" or host != "localhost":
                    try:
                        context.wrap_socket(conn, server_side=True).close()
                    except ssl.SSLError:
                        pass
                    else:
                        raise AssertionError("unverified TLS handshake succeeded")
                else:
                    with context.wrap_socket(conn, server_side=True) as stream:
                        startup = body(stream)
                        assert startup.startswith(b"\0\3\0\0") and new[:40].encode() not in startup
                        if frame == plain and not ordinary:
                            stream.sendall(frame[:-1])
                            stream.sendall(frame[-1:])
                            assert exact(stream, 1) == b"p"
                            assert body(stream) == new.encode() + b"\0"
                            # A verified peer could reflect the token in a login error.
                            error = b"SFATAL\0C28P01\0M" + new.encode() + b"\0\0"
                            stream.sendall(b"E" + struct.pack("!I", len(error) + 4) + error)
                        else:
                            stream.sendall(frame)
                            try:
                                assert not stream.recv(1), "unexpected authentication response"
                            except ConnectionResetError:
                                # Early rejection can close TCP without TLS close_notify.
                                pass
            out, err = client.communicate(timeout=12)
            check(subprocess.CompletedProcess(args, client.returncode, out, err),
                  expected="28P01" if frame == plain and not ordinary and ca == "ca"
                  and host == "localhost" else "")


probe(None)
probe(plain, ca="other")
probe(plain, host="127.0.0.1")
for ordinary in (False, True):
    for frame in (challenge(0), challenge(5, b"salt"), plain):
        probe(frame, ordinary=ordinary)
for frame in (challenge(10, b"SCRAM-SHA-256\0\0"), challenge(10, b"SCRAM-SHA-256-PLUS\0\0"),
              challenge(3, b"\0"), b"N\0\0\0\5\0" + plain):
    probe(frame)
for path in [rejects, *root.glob("*.log")]:
    for secret in (old, new):
        assert secret[:40].encode() not in path.read_bytes()
print("Verified synthetic IAM login, rotation, receipts, rejects, TLS and challenge isolation")
