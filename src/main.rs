mod csv;
use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use csv::{Dialect, MAX_BYTES, Records, Row};
use postgres::{Client, NoTls, Transaction};
use std::{
    collections::HashSet,
    env,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

#[derive(Parser)]
#[command(
    version,
    about = "Stream UTF-8 CSV into PostgreSQL over a trusted local socket"
)]
#[command(group(clap::ArgGroup::new("limits").multiple(true)))]
struct Args {
    #[arg(long)]
    schema: String,
    #[arg(long)]
    table: String,
    /// Target columns in input order. Repeat for each field.
    #[arg(long, required = true)]
    column: Vec<String>,
    /// CSV file, defaults to stdin
    #[arg(default_value = "-")]
    input: PathBuf,
    #[arg(long, default_value = ",")]
    delimiter: char,
    #[arg(long, default_value = "\"")]
    quote: char,
    /// Defaults to the quote character
    #[arg(long)]
    escape: Option<char>,
    /// Unquoted NULL token
    #[arg(long, default_value = "")]
    null: String,
    /// Skip one logical header after checking its field count
    #[arg(long)]
    header: bool,
    /// Validate CSV and width offline
    #[arg(long, conflicts_with = "rejects")]
    dry_run: bool,
    /// Maximum immediate unique violations (keep existing/first). Data defaults to zero.
    #[arg(
        long,
        requires = "rejects",
        conflicts_with = "max_errors",
        group = "limits"
    )]
    max_duplicate_errors: Option<u64>,
    /// Maximum width and supported data errors. Duplicates default to zero.
    #[arg(
        long,
        requires = "rejects",
        conflicts_with = "max_errors",
        group = "limits"
    )]
    max_data_errors: Option<u64>,
    /// Maximum tolerated rejects, including width errors
    #[arg(long,group="limits",requires="rejects",value_parser=clap::value_parser!(u64).range(1..))]
    max_errors: Option<u64>,
    /// Create a private JSON Lines file
    #[arg(long, requires = "limits")]
    rejects: Option<PathBuf>,
}

mod budget;

fn ident(s: &str) -> Result<String> {
    ensure!(
        (1..=63).contains(&s.len()) && !s.contains('\0'),
        "identifier must be 1–63 UTF-8 bytes"
    );
    Ok(format!("\"{}\"", s.replace('"', "\"\"")))
}

fn statement(args: &Args) -> Result<String> {
    ensure!(
        args.column.iter().collect::<HashSet<_>>().len() == args.column.len(),
        "duplicate column"
    );
    let columns = args
        .column
        .iter()
        .map(|s| ident(s))
        .collect::<Result<Vec<_>>>()?;
    Ok(format!(
        "COPY {}.{} ({}) FROM STDIN WITH (FORMAT csv, ENCODING 'UTF8')",
        ident(&args.schema)?,
        ident(&args.table)?,
        columns.join(",")
    ))
}

fn connect() -> Result<Client> {
    let socket =
        PathBuf::from(env::var_os("PGHOST").context("set PGHOST to a trusted socket directory")?);
    ensure!(
        socket.is_absolute(),
        "PGHOST must be an absolute Unix socket directory"
    );
    let port = env::var_os("PGPORT")
        .map(|p| {
            p.into_string()
                .map_err(|_| anyhow::anyhow!("invalid port"))?
                .parse::<u16>()
                .context("invalid port")
        })
        .transpose()?
        .unwrap_or(5432);
    let mut config = postgres::Config::new();
    config
        .host_path(socket)
        .port(port)
        .user(&env::var("PGUSER")?)
        .dbname(&env::var("PGDATABASE")?)
        .options("-c search_path=pg_catalog")
        .notice_callback(|_| {});
    let mut client = config.connect(NoTls)?;
    ensure!(
        client
            .query_one("SHOW server_encoding", &[])?
            .get::<_, String>(0)
            == "UTF8",
        "UTF8 database required"
    );
    Ok(client)
}

#[derive(Default)]
struct Stats {
    read: u64,
    rejected: u64,
    accepted: u64,
}

struct Load {
    sql: String,
    limit: u64,
    budgets: Option<budget::Budgets>,
    log: Option<File>,
    stats: Stats,
}

fn reason(code: &str) -> Option<&'static str> {
    Some(match code {
        "22P02" => "invalid text representation",
        "22001" => "value too long",
        "22003" => "numeric out of range",
        "22007" => "invalid datetime",
        "22008" => "datetime out of range",
        "23502" => "not null violation",
        "23503" => "foreign key violation",
        "23505" => "unique violation",
        "23514" => "check violation",
        _ => return None,
    })
}

impl Load {
    fn reject(&mut self, row: &Row, code: Option<&str>, message: &str) -> Result<()> {
        self.stats.rejected += 1;
        let Some(log) = &mut self.log else {
            bail!("line {}: {message}", row.line)
        };
        if let Some(budgets) = &mut self.budgets {
            // Left-to-right traversal counts processed rows even with batch read-ahead.
            return budgets.reject(
                log,
                self.stats.accepted + self.stats.rejected,
                row.line,
                code,
                message,
            );
        }
        let record = serde_json::json!({"line":row.line,"reason":message,"raw":std::str::from_utf8(&row.raw)?});
        writeln!(log, "{record}")?;
        ensure!(
            self.stats.rejected <= self.limit,
            "error limit exceeded at line {}",
            row.line
        );
        Ok(())
    }

    fn batch(&mut self, tx: &mut Transaction, rows: &[Row]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        if self.log.is_some() {
            tx.batch_execute("SAVEPOINT batch")?;
        }
        let mut writer = tx.copy_in(&self.sql)?;
        // Submit one buffer so server-side COPY diagnostics arrive at finish.
        let mut data = Vec::new();
        for row in rows {
            data.extend_from_slice(&row.copy);
        }
        writer.write_all(&data)?;
        drop(data);
        match writer.finish() {
            Ok(n) => {
                ensure!(
                    n == rows.len() as u64,
                    "COPY row count mismatch, possible trigger suppression"
                );
                if self.log.is_some() {
                    tx.batch_execute("RELEASE SAVEPOINT batch")?;
                }
                self.stats.accepted += n;
                Ok(())
            }
            Err(e) => {
                if self.budgets.is_some()
                    && e.code() == Some(&postgres::error::SqlState::FOREIGN_KEY_VIOLATION)
                {
                    bail!("COPY failed (SQLSTATE 23503), cannot safely isolate rows");
                }
                let code = e.code().map_or("unknown", |c| c.code());
                let Some(description) = reason(code) else {
                    bail!("COPY failed (SQLSTATE {code})")
                };
                let message = format!("{code} {description}");
                ensure!(
                    self.log.is_some(),
                    "COPY batch starting at line {}: {message}",
                    rows[0].line
                );
                tx.batch_execute("ROLLBACK TO SAVEPOINT batch; RELEASE SAVEPOINT batch")?;
                if rows.len() == 1 {
                    if self.budgets.is_some() && code == "23505" {
                        ensure!(
                            budget::immediate_unique(
                                tx,
                                &self.sql,
                                e.as_db_error().context("missing diagnostic")?
                            )?,
                            "COPY failed (SQLSTATE 23505), unverified unique violation"
                        );
                    }
                    return self.reject(&rows[0], Some(code), &message);
                }
                let (left, right) = rows.split_at(rows.len() / 2);
                self.batch(tx, left)?;
                self.batch(tx, right)
            }
        }
    }

    fn stream(
        &mut self,
        mut tx: Option<&mut Transaction>,
        mut records: Records<impl BufRead>,
        width: usize,
        header: bool,
    ) -> Result<()> {
        if header {
            ensure!(
                records.next()?.context("missing header")?.width == width,
                "header width mismatch"
            );
        }
        let mut batch = Vec::new();
        let mut bytes = 0;
        while let Some(row) = records.next()? {
            self.stats.read += 1;
            if row.width != width {
                if let Some(t) = tx.as_deref_mut() {
                    self.batch(t, &batch)?;
                }
                batch.clear();
                bytes = 0;
                self.reject(
                    &row,
                    None,
                    &format!("expected {width} fields, got {}", row.width),
                )?;
            } else if let Some(t) = tx.as_deref_mut() {
                bytes += row.copy.len() + row.raw.len();
                batch.push(row);
                if bytes >= MAX_BYTES || batch.len() >= 4096 {
                    self.batch(t, &batch)?;
                    batch.clear();
                    bytes = 0;
                }
            } else {
                self.stats.accepted += 1;
            }
        }
        if let Some(t) = tx {
            self.batch(t, &batch)?;
        }
        ensure!(
            self.stats.accepted + self.stats.rejected == self.stats.read,
            "row accounting mismatch"
        );
        if let Some(log) = &mut self.log {
            log.sync_all()?;
        }
        Ok(())
    }
}

fn run(args: Args) -> Result<()> {
    let split = args.max_duplicate_errors.is_some() || args.max_data_errors.is_some();
    import(args).map_err(|error| {
        if split && let Some(db) = error.downcast_ref::<postgres::Error>() {
            let code = db.code().map_or("unknown", |c| c.code());
            return anyhow::anyhow!(
                "database operation failed (SQLSTATE {code}), verify outcome before retrying"
            );
        }
        error
    })
}

fn import(args: Args) -> Result<()> {
    let sql = statement(&args)?;
    let dialect = Dialect::new(args.delimiter, args.quote, args.escape, args.null)?;
    let reader: Box<dyn BufRead> = if args.input.as_os_str() == "-" {
        Box::new(io::stdin().lock())
    } else {
        Box::new(BufReader::new(File::open(args.input)?))
    };
    let records = Records::new(reader, dialect);
    let mut client = if args.dry_run { None } else { Some(connect()?) };
    let log = args
        .rejects
        .map(|p| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(p)
        })
        .transpose()?;
    let mut load = Load {
        sql,
        limit: args.max_errors.unwrap_or(0),
        budgets: budget::Budgets::new(args.max_duplicate_errors, args.max_data_errors),
        log,
        stats: Stats::default(),
    };
    let mut tx = client.as_mut().map(Client::transaction).transpose()?;
    let result = load.stream(tx.as_mut(), records, args.column.len(), args.header);
    let s = load.stats;
    if let Err(error) = result {
        eprintln!("read={} rejected={} aborted", s.read, s.rejected);
        if let Some(tx) = tx {
            tx.rollback().context("rollback failed")?;
        }
        return Err(error);
    }
    if let Some(tx) = tx {
        tx.commit()
            .context("commit failed, verify outcome before retrying")?;
    }
    println!(
        "read={} accepted={} rejected={} committed={}",
        s.read,
        s.accepted,
        s.rejected,
        if args.dry_run { 0 } else { s.accepted }
    );
    Ok(())
}

fn main() -> Result<()> {
    run(Args::parse())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quote_identifiers() {
        assert_eq!(ident("a\".b").unwrap(), "\"a\"\".b\"");
        assert!(ident(&"x".repeat(64)).is_err());
        assert!(ident("").is_err());
    }
    #[test]
    fn fail_closed() {
        for code in [
            "08006", "53100", "40001", "P0001", "XX000", "22012", "57014",
        ] {
            assert!(reason(code).is_none());
        }
    }
}
