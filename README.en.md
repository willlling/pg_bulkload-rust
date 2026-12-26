# pg-bulkload-rust

[简体中文](./README.md) | **English**

This independently written Rust client uses a PostgreSQL driver to append UTF-8 CSV data to an existing table with `COPY FROM STDIN`. It draws on the [file, stdin, and bad-row handling use cases](https://ossc-db.github.io/pg_bulkload/pg_bulkload.html) of [ossc-db/pg_bulkload](https://github.com/ossc-db/pg_bulkload) and follows [PostgreSQL COPY](https://www.postgresql.org/docs/17/sql-copy.html) for CSV semantics. It includes no upstream implementation. The `--control` option supports a [limited subset of CSV control file options](docs/control.md) and requires an explicit `WRITER=BUFFERED` setting. Full upstream compatibility, DIRECT mode, WAL bypass, direct database file access, and automatic table creation are unsupported. No extension is required. The client only appends by default. Use `--truncate` or `--upsert constraint_name` to [replace data or update rows by key in a single transaction](docs/transactional-writes.md).

## Quick start

On Unix, install Rust 1.94.0 and a C toolchain. On some platforms, aws-lc-sys also requires CMake. Check the example offline first. Expect 4 data records read and 0 committed.

```sh
cargo build --locked
bin=target/debug/pg-bulkload-rust
"$bin" --dry-run --schema public --table notes --column id --column note --header examples/data.csv
```

By default, writes use a trusted local Unix socket and passwordless authentication (preferably peer). Set PGHOST to a trusted absolute directory path. PGUSER and PGDATABASE are required. PGPORT defaults to 5432. The database encoding must be UTF8. Use a non-superuser role with the necessary privileges. The client sets search_path to pg_catalog. It accepts neither connection strings nor plaintext password arguments, ignores PGPASSWORD, and does not look up .pgpass automatically. The example assumes that the demo test database and the corresponding role already exist. Adjust the directory and username for your system.

```sh
export PGHOST=/var/run/postgresql PGDATABASE=demo PGUSER="$(id -un)"
psql -X -v ON_ERROR_STOP=1 -c 'CREATE TABLE public.notes (id integer PRIMARY KEY, note text)'
"$bin" --schema public --table notes --column id --column note --header examples/data.csv
psql -X -c 'SELECT id, note, note IS NULL AS is_null FROM public.notes ORDER BY id'

printf '%s\n' '5;NULL' 'bad;无效编号' '6;"NULL"' |
  "$bin" --schema public --table notes --column id --column note \
    --delimiter ';' --null NULL --max-errors 1 --rejects rejects.jsonl
```

The second import should report `read=3 accepted=2 rejected=1 committed=2`. The note for ID 5 is SQL NULL, while the note for ID 6 is the text NULL. Omit the file argument or pass `-` to read from stdin.

For large regular files, add `--threads 4` to parse CSV in parallel (2–8 workers, serial by default). One connection copies rows in input order, in a single transaction by default. You can combine parallel parsing with `--commit-rows` and `--resume`. See [requirements, memory use, and benchmarks](docs/parallel.md).

## TCP, certificates, and passwords

For a direct connection (the default TCP mode), pass `--tcp` and set PGHOST to a single DNS name or IP address matching a subject alternative name (SAN) on the server certificate. An IP address requires a matching IP SAN. This example assumes an administrator has configured the server, a trusted CA file, a private password file, and the target table. A regular login role only needs CONNECT on the database, USAGE on the schema, and INSERT on the specified columns. Defaults that use sequences or other objects may require additional privileges.

```sh
PGHOST=db.example.org PGPORT=5432 PGDATABASE=demo PGUSER=importer \
  "$bin" --tcp --ca-file /secure/db-ca.pem --password-file /secure/importer.pass \
  --schema public --table notes --column id --column note --header examples/data.csv
```

- TCP requires TLS and exactly one of `--ca-file` or `--system-roots`. rustls verifies the certificate chain, validity period, and hostname. There is no plaintext fallback or revocation list check. You can also [enable client certificates with both `--cert-file` and `--key-file`](docs/mtls.md). Protect the CA file and its parent directories. PGSSLMODE has no effect.
- `--ca-file` trusts only the specified PEM roots. To trust a broader set of issuers, replace `--ca-file /secure/db-ca.pem` with `--system-roots`. The two sources never merge or fall back to one another. Unix sockets reject both options. Offline validation checks only the option combination.
- `--system-roots` uses rustls-native-certs to load roots from Linux OpenSSL paths or macOS user, administrator, and system trust settings. Use a trusted environment. Unset `SSL_CERT_FILE` and `SSL_CERT_DIR` for platform defaults, as either can override discovery. Loader errors or an empty set of usable roots fail the connection. rustls skips unparseable legacy certificates.
- For direct password login, configure the server with `hostssl`, `scram-sha-256`, and a SCRAM password verifier. The driver requires channel binding (SCRAM-SHA-256-PLUS) and rejects trust, plaintext password authentication, MD5, and authentication without channel binding. Use a certificate signature algorithm the driver supports, such as RSA SHA-256. This mode is unsuitable for proxies that terminate TLS without supporting the same channel binding.
- For ordinary TCP password login, choose exactly one password source. Set [PGPASSFILE](docs/pgpass.md) explicitly to match credentials by connection, or use one of two single-password options. Prefer a regular file in a private directory (0600 or 0400). The client rejects a symlink in the last path component and any group or other permissions. The file may contain up to 4096 bytes, with one optional trailing LF or CRLF. Alternatively, replace `--password-file /secure/importer.pass` above with `--password-env` and have a secret manager set `PGBULK_PASSWORD` in advance. Processes with the same privileges may read the environment. Passwords must be nonempty, single-line UTF-8 strings without NUL. Spaces are preserved. Keep passwords out of commands and disable shell tracing.
- TCP has a single 10-second deadline from hostname resolution through authentication, including all address attempts. It does not cover file reads, queries after authentication, COPY, or commit. If a connection fails, check the host, port, TLS settings, CA, and certificate name first. Code 28P01 indicates invalid credentials. The client omits server authentication error details.
- `--dry-run` still checks option combinations but skips connection environment variables, certificate and password files, hostname resolution, and database connections.

### External IAM tokens

For services that require a short-lived token, replace the password option with [`--iam-token-file`](docs/iam.md). Obtain the token externally. The client sends it only after verifying the TLS server identity and receiving the expected cleartext password challenge inside TLS. Do not combine it with session pooling, client certificates, or other credentials. Tests use a local TLS server and synthetic tokens. Real cloud issuance, authentication, expiry, and revocation remain untested.

### Trusted session pools

Only use `--pool-scram` when a trusted proxy terminates TLS and offers standard SCRAM-SHA-256 alone. Add it to the TCP command above and set PGHOST, PGPORT, and the CA for the proxy. For example, use PgBouncer with `pool_mode=session` and `auth_type=scram-sha-256`. This option is incompatible with `--dry-run`.

The client still performs verify-full checks on the proxy certificate and verifies the SCRAM server signature. Authentication is no longer bound to the current TLS channel, so it loses the extra protection against credential relay. The client cannot verify the connection from the proxy to the database. Administrators should configure backend TLS separately with `server_tls_sslmode=verify-full` and a trusted CA. After connecting, the client first sets the session search_path to pg_catalog. Transaction and statement pooling are untested and unsupported.

The first authentication message must list only SCRAM-SHA-256. The client rejects lists containing PLUS, notices before authentication, trust, plaintext passwords, and MD5. It never retries automatically in another mode. Keep using `--tcp` alone for direct connections that already support PLUS. Linux CI tests session pooling with TLS on both connections against PostgreSQL 16 and 17. To run the regression locally, put PgBouncer on PATH and run `TEST_POOL=1 bash tests/tls.sh`.

## CSV conventions

- For CSV files with column names, use [`--map-header` to match column names exactly against the first logical record](docs/map-header.md). An online import checks the target table even for header-only input.
- By default, supply one `--column` per field in order, along with an explicit schema and table. The client double-quotes each SQL identifier separately, preserving case and dots and doubling embedded double quotes. Names must fit the standard PostgreSQL identifier length of 1–63 bytes. Column names must be unique. Unmapped table columns use database defaults.
- `--header` checks the field count of the first logical record and skips it without reordering by name. An empty file without a header is a zero-row operation. With manually specified columns and no valid rows, the client neither issues COPY nor validates the target table. A dry run makes no network connections and writes no files. It checks arguments, CSV structure, and field counts only, skipping types, privileges, and constraints.
- By default, commas separate fields, double quotes enclose them, and doubled double quotes represent a literal double quote. Each of `--delimiter`, `--quote`, and `--escape` accepts one printable ASCII character or a tab. The delimiter must differ from both other characters. The escape character defaults to the quote character. Inside quoted fields it escapes only the quote character and itself. Elsewhere it is literal.
- By default, only an unquoted empty field means NULL. `""` is an empty string. A custom `--null` marker must match the entire unquoted value and cannot contain the delimiter, quote character, CR, LF, or NUL. Whitespace is preserved. A blank line counts as one empty field. A standalone `\.` is data. The client quotes every non-NULL value before sending it.
- The parser accepts LF, CRLF, a final line without a newline, and line breaks inside quoted fields. Each raw record, including its line ending, is limited to 4 MiB. A leading UTF-8 BOM, invalid UTF-8, NUL, a lone CR outside a quoted field, and unclosed or misplaced quotes (including spaces after a closing quote) are fatal. These errors and header errors always stop the import. The parser never guesses where to resume.
- When writing timestamps without an offset to `timestamptz`, the client uses the login session’s time zone by default. Set [`--timezone UTC` or a named time zone](docs/timezone.md) for consistent interpretation.
- **Upgrade note** — Date input order now defaults to YMD. For legacy data, specify `--date-order mdy`, `dmy`, or `server`. Review [short years, timestamps, and compatibility](docs/date-order.md) first.

## Lock waits and interruptions

Within the import transaction, each lock acquisition waits at most **5 seconds** ([lock_timeout](https://www.postgresql.org/docs/16/runtime-config-client.html#GUC-LOCK-TIMEOUT)). A shorter nonzero setting takes precedence. Each wait has its own timer. The five-second limit does not apply to a whole command or import. A timeout aborts the import without counting against the error limit. Server defaults and the existing statement_timeout remain unchanged.

On versions that provide [client_connection_check_interval](https://www.postgresql.org/docs/17/runtime-config-connection.html#GUC-CLIENT-CONNECTION-CHECK-INTERVAL), the transaction also enables disconnect checks once per second, preserving any shorter interval. PostgreSQL 16 and 17 require kernel event support such as that available on Linux, macOS, illumos, or BSD. How quickly the server detects an interrupted client depends on the system and network. It may take longer than a second to exit. The lock timeout still applies even if the disconnect goes undetected.

If the client exits during COPY before sending COMMIT, the database discards the uncommitted transaction when the connection closes. Client exit alone does not prove that rollback has finished. If the client sent COMMIT but received no result, check the target data before deciding whether to retry.

## Transactions and reject files

With [`--commit-rows N`](docs/checkpoints.md), each batch of N logical data records commits together with its progress. Earlier commits survive later failures. This requires a preinstalled progress table, a stable uncompressed UTF-8 regular file, and exclusive use of an empty target table. Checkpoints do not support decompression or transcoding during import. After interruption or a lost commit response, confirm the old session has ended and repeat the original options (including batch size) with `--resume UUID` to resume from database progress. Existing serial checkpoints remain valid. You may change or omit `--threads` on resume. The following describes the default single-transaction mode.

By default, any error rolls back the entire import. The client sends a COPY batch when it reaches 4096 records or the combined raw and encoded data reaches 4 MiB. The last record may push the batch over the byte threshold. Batch size, the per-record limit, and encoding buffers bound memory use. After processing a batch, the client may reuse buffers for at most one batch of short rows. Both raw and encoded buffer capacities must be at most 128 bytes each for reuse. This condition affects memory reuse only. All batches share one transaction. Counts exclude the header. On success, `read` equals `accepted` plus `rejected`. On failure, the command exits with a nonzero status and `read` counts only fully parsed data records.

To isolate bad rows under a shared limit, supply both a positive integer `--max-errors N` and a new file path `--rejects PATH`. This mode is incompatible with dry runs. The client creates the reject file exclusively with mode 0600. In each JSON Lines entry, `line` is the one-based starting physical line, `raw` preserves the original line ending, and `reason` gives the field count or SQLSTATE and error class. The file contains sensitive raw input. Store it in a protected directory. The client also writes rejection N+1 before failing the entire import. The reject file survives independently.

The client rejects field count mismatches directly. If a database batch fails with one of the [eligible SQLSTATE codes](https://www.postgresql.org/docs/17/errcodes-appendix.html), the client rolls back to a savepoint and retries the halves in order, splitting recursively until it isolates a single row to reject. Eligible type or range errors are 22P02, 22001, 22003, 22007, and 22008. Eligible constraint errors are 23502, 23505, and 23514. Foreign key violation 23503 always aborts the import and rolls back the transaction, even if the error limit has not been reached. In a self-referencing table, a parent row may follow its child. Splitting or crossing batch boundaries can cause the database to check the foreign key too early. Put parents before children whenever possible.

Pre-commit errors, including input or reject file I/O failures and unexpected COPY row counts, trigger rollback. If rollback cannot be confirmed, the client preserves the original error and states that it did not send COMMIT. If a deferred constraint fails at COMMIT, the command exits with a nonzero status and reports the SQLSTATE and `committed=0`. A lost connection during commit or an ambiguous result produces a nonzero exit status and the message `outcome unknown`. Verify the target data independently before deciding whether to retry. Once commit is confirmed, the command succeeds even if the stdout pipe closes. It tries to send the statistics to stderr instead. Do not repeat an import just because the summary is missing.

Prefer `YYYY-MM-DD` dates such as `2026-02-01` to avoid ambiguous month and day order in values like `01/02/2026`. An offline `--dry-run` does not ask PostgreSQL to validate dates.

Row isolation is intended for ordinary tables with deterministic behavior. If a custom function or trigger raises one of the listed error codes, the client cannot distinguish its source. Retries may evaluate defaults and run triggers multiple times. Sequence increments and external side effects cannot be rolled back. Avoid row isolation on tables with such side effects.

### Opting in to keeping complete batches

Only an explicit [`--on-error-limit commit-prefix`](docs/error-limit.md) allows earlier complete batches to be kept when field count errors or verifiable NOT NULL violations exceed the category limit. The command still exits with a nonzero status. Use the logical record boundary in the summary to process the remaining input.

### Separate limits for duplicate keys and data errors (rollback by default)

The following describes category limits without `--on-error-limit`.

Replace `--max-errors` with at least one of the following options. The omitted limit defaults to 0. Both accept nonnegative integers and require a new `--rejects` path. Neither can be combined with `--dry-run` or `--max-errors`. These examples continue with the table from the quick start.

```sh
# Allow one duplicate key. Roll back the entire import on a data error.
printf '%s\n' '1,重复' '7,新增' |
  "$bin" --schema public --table notes --column id --column note \
    --max-duplicate-errors 1 --rejects duplicates.jsonl

# Allow one type error. Roll back the entire import on a duplicate key.
printf '%s\n' 'bad,编号错误' '8,新增' |
  "$bin" --schema public --table notes --column id --column note \
    --max-data-errors 1 --rejects data.jsonl
```

- `--max-duplicate-errors N` counts only immediate unique violations (23505) during COPY into an ordinary target table or a [declarative partition tree](docs/partition-conflicts.md). Existing rows and the first successful input rows stay in place. Later conflicts are skipped without deleting or updating rows. The client checks PostgreSQL 16 and 17 B-tree diagnostics and system catalogs. If the partition tree has any enabled user-defined INSERT trigger, any COPY error that requires classification aborts the import. On ordinary tables, direct COPY errors can be isolated with certain PL/pgSQL row-level BEFORE triggers. See [trigger restrictions](docs/partition-conflicts.md#普通表与触发器).
- `--max-data-errors M` counts field count errors, the five type or range errors above, 23502, and named CHECK violations (23514). A missing matching partition or a write to the wrong leaf partition aborts the import. Structural corruption and foreign key violations (23503) are always fatal. This avoids falsely rejecting a child row when a split retry has yet to insert its parent. System, connection, transaction, cancellation, and commit errors never count toward either limit.
- The categories allow exactly N and M rejections respectively. One more in either category causes the client to log that row and roll back the entire import, including completed COPY batches. On success, stdout still reports totals. In this mode, the 0600 JSON Lines file records entries in input order with `record` (one-based data record number excluding the header), `line` (starting physical line), `category` (duplicate or data), `count` (running total for that category), and `reason` (generated by the client). It omits raw input and original database error text. The file survives rollback.

The [upstream pg_bulkload documentation](https://ossc-db.github.io/pg_bulkload/pg_bulkload.html) gives a default of 0 for both `PARSE_ERRORS` and `DUPLICATE_ERRORS` and allows -1 or INFINITE. According to that documentation, reaching a positive threshold for the former stops reading and commits the data already loaded, while reaching it for the latter rolls back the entire import. Upstream parse errors also include encoding conversion and FILTER errors. Upstream `ON_DUPLICATE_KEEP` defaults to NEW, which can delete older rows and keep later input rows. OLD keeps existing rows. This client appends with COPY when isolating bad rows, so its behavior is closer to OLD. The separate `--upsert` option updates only specified non-key columns. The default isolation policy described here does not support NEW, unlimited errors, or partial commits after exceeding a limit.

## Verification

```sh
cargo fmt --all -- --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
bash tests/postgres.sh
bash tests/tls.sh
```

Run both scripts as a non-root user with matching versions of initdb, pg_ctl, postgres, and psql on PATH. postgres.sh also needs Python 3 and uses psql in date-order.sh to configure roles and check dates. tls.sh uses psql to create tables and verify imported data. The Rust client itself does not require psql at runtime. The TLS script also requires PostgreSQL with SSL support, Python 3, and OpenSSL with -addext support. CI covers PostgreSQL 16 and 17. The scripts create isolated clusters in private temporary directories, stop the servers on exit, and clean up.

In addition to the two single-password options below, `tls.sh` checks PGPASSFILE, mTLS, synthetic tokens and optional session pooling. It tests platform trust and temporary roots via `SSL_CERT_FILE` without installing certificates. Linux and macOS builds also run `bash tests/platform-roots.sh`.

- `postgres.sh` disables TCP and enables trust only on a private socket. It runs the live tests skipped by default, including rollback across batches, row isolation, exceeded limits, triggers that suppress rows, and simulated system errors.
- `tls.sh` listens only on loopback, generates a temporary CA and server certificate, creates a disposable SCRAM user, and records encryption status for import sessions via pg_stat_ssl. It checks exact field values, two password sources, row isolation, and strict rollback. It verifies that an incorrect CA, a hostname mismatch, a wrong password, and a server without TLS all cause failure without writes. It also uses a control file to import multiple batches from stdin, checks rollback when each category exceeds its limit, verifies retries, default date order, and reject log redaction, and scans output, reject files, and server logs for test passwords.

## Streaming decompression and source encoding

Files and stdin accept `--compression gzip|zstd` and `--source-encoding utf-8|gbk|gb18030|latin1` separately or together. The default remains uncompressed UTF-8. To validate compressed GB18030 input with a header offline, run

```sh
target/debug/pg-bulkload-rust --dry-run --schema public --table notes --map-header \
  --compression gzip --source-encoding gb18030 notes.csv.gz
```

See [streaming input, transaction limits and resource measurements](docs/stream-input.md#streaming-input).
