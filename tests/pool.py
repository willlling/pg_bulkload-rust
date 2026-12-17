"""Run from tests/tls.sh against its disposable cluster, credentials and CA."""
import os
from pathlib import Path
import socket
import subprocess
import sys
import time

if not __debug__:
    sys.exit("PgBouncer tests require Python assertions")

root = Path(sys.argv[1])
binary = sys.argv[2]
backend = os.environ["PGPORT"]
password = (root / "password").read_text().strip()
wrong = (root / "wrong").read_text().strip()
env = {key: os.environ[key] for key in ("PATH", "PGUSER", "PGDATABASE", "PGHOST")}
users = root / "users"
users.write_text(f'"importer" "{password}"\n')
log = root / "pool.log"


def sql(query):
    return subprocess.check_output(
        ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-h", root, "-p", backend,
         "-U", "admin", "-d", "postgres", "-c", query], env=env, text=True
    ).strip()


def load(*extra, success=False, expected="", host="localhost", ca="ca", secret=None,
         path="input", system=False):
    args = [binary, "--tcp", "--schema", "public", "--table", "notes",
            "--column", "id", "--column", "note"]
    settings = dict(env, PGHOST=host)
    if system:
        args.append("--system-roots")
        settings["SSL_CERT_FILE"] = str(root / f"{ca}.pem")
    else:
        args.extend(["--ca-file", root / f"{ca}.pem"])
    if secret is None:
        args.extend(["--password-file", root / "password"])
    else:
        settings["PGBULK_PASSWORD"] = secret
        args.append("--password-env")
    result = subprocess.run([*args, *extra, root / path], env=settings,
                            capture_output=True, text=True, timeout=15)
    output = result.stdout + result.stderr
    assert password not in output and wrong not in output
    assert (result.returncode == 0) == success and expected in output, output


def exercise(method):
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = str(s.getsockname()[1])
    env["PGPORT"] = port
    config = root / "pool.ini"
    config.write_text(f"""[databases]
postgres = host=localhost port={backend} dbname=postgres
[pgbouncer]
listen_addr = 127.0.0.1
listen_port = {port}
unix_socket_dir = {root}
pool_mode = session
auth_type = {method}
auth_file = {users}
ignore_startup_parameters = options
client_tls_sslmode = require
client_tls_cert_file = {root}/server.pem
client_tls_key_file = {root}/server.key
server_tls_sslmode = verify-full
server_tls_ca_file = {root}/ca.pem
""")
    with log.open("a") as output, subprocess.Popen(
        ["pgbouncer", config], env=env, stdout=output, stderr=output
    ) as pool:
        try:
            for _ in range(200):
                assert pool.poll() is None, "pool startup failed"
                if (root / f".s.PGSQL.{port}").exists():
                    break
                time.sleep(0.025)
            else:
                raise RuntimeError("pool startup timed out")
            mode = "--pool-scram"
            if method == "scram-sha-256":
                load(expected="TCP connection failed")
                load(system=True, expected="TCP connection failed")
                load(mode, system=True, ca="other", expected="issuer")
                load(mode, system=True, host="127.0.0.1", expected="does not match")
                assert sql("SELECT count(*) FROM notes") == "0"
                load(mode, system=True, success=True, expected="committed=1")
                assert sql("SELECT id,encrypted,path FROM notes") == "6|t|pg_catalog"
                sql("TRUNCATE notes")
                load(mode, ca="other", expected="issuer")
                load(mode, host="127.0.0.1", expected="does not match")
                load(mode, secret=wrong, expected="TCP connection failed")
                load(mode, path="batch", expected="22P02")
                assert sql("SELECT count(*) FROM notes") == "0"
                load(mode, success=True, expected="committed=1")
                (root / "second").write_text("7,via-env\n")
                load(mode, success=True, secret=password, path="second")
                assert sql("SELECT id,note,encrypted,path FROM notes ORDER BY id") == (
                    "6|test|t|pg_catalog\n7|via-env|t|pg_catalog"
                )
                sql("TRUNCATE notes")
            else:
                load(mode, expected="TCP connection failed")
            assert sql("SELECT count(*) FROM notes") == "0"
        finally:
            pool.terminate()
            pool.wait(timeout=10)
    assert password not in log.read_text() and wrong not in log.read_text()


pg = subprocess.check_output(["postgres", "--version"], env=env, text=True).strip()
pool_version = subprocess.check_output(["pgbouncer", "--version"], env=env, text=True).splitlines()[0]
sql("ALTER TABLE notes ADD COLUMN path text DEFAULT current_setting('search_path')")
for method in ("scram-sha-256", "trust", "plain", "md5"):
    exercise(method)
sql("ALTER TABLE notes DROP COLUMN path")
print(f"PASS {pg} / {pool_version} session pool: TLS on both legs, SCRAM, "
      "file and env imports, rollback, redaction; rejected unbound default, "
      "wrong CA/hostname/password and trust/plain/MD5 without writes")
