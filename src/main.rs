mod checkpoint;
mod connection;
mod csv;
mod input;
mod outcome;
use anyhow::{Context, Result, bail, ensure};
use clap::{CommandFactory, Parser};
use csv::{Dialect, MAX_BYTES, Records, Row};
use postgres::{Client, Transaction};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

mod control;
mod mapping;

#[derive(Parser)]
#[command(mut_args = prefix::conflicts)]
#[command(
    version,
    about = "Stream CSV (UTF-8 by default) into PostgreSQL over a trusted socket or verified TLS"
)]
#[command(group(clap::ArgGroup::new("limits").multiple(true)))]
#[command(mut_args = staged::conflicts)]
struct Args {
    #[command(flatten)]
    connection: connection::Connection,
    #[arg(long)]
    schema: Option<String>,
    #[arg(long, required_unless_present = "control", requires = "schema")]
    table: Option<String>,
    /// Target columns in input order. Repeat for each field.
    #[arg(long, required_unless_present = "map_header")]
    column: Vec<String>,
    /// Map the first CSV record to exact target column names (offline checks exclude target metadata)
    #[arg(long, conflicts_with_all = ["column", "header", "control", "max_errors"])]
    map_header: bool,
    /// CSV file, defaults to stdin
    #[arg(default_value = "-")]
    input: PathBuf,
    #[command(flatten)]
    transform: input::Options,
    /// Replace one ordinary table after staging a nonempty input
    #[arg(long, conflicts_with = "upsert")]
    truncate: bool,
    /// Update supplied non-key columns by named primary or unique constraint
    #[arg(long, value_name = "CONSTRAINT")]
    upsert: Option<String>,
    #[arg(long, default_value = ",")]
    delimiter: char,
    #[arg(long, default_value = "\"")]
    quote: char,
    /// Defaults to the quote character
    #[arg(long)]
    escape: Option<char>,
    /// CSV parser workers for regular files (2–8). COPY stays serial.
    #[arg(long, conflicts_with = "control", value_parser = clap::value_parser!(u8).range(2..=8))]
    threads: Option<u8>,
    /// Unquoted NULL token
    #[arg(long, default_value = "")]
    null: String,
    /// Skip one logical header after checking its field count
    #[arg(long)]
    header: bool,
    /// PostgreSQL date input order during COPY (server inherits the connection setting)
    #[arg(long, value_enum, default_value = "ymd")]
    date_order: date_order::DateOrder,
    /// Validate CSV and width offline without server type conversion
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
    /// Keep completed batches on data limit overflow (regular file, width or NOT NULL only)
    #[arg(long, value_parser = ["commit-prefix"], requires_all = ["max_data_errors", "rejects"])]
    on_error_limit: Option<String>,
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
    /// Restricted CSV control file. Requires explicit WRITER=BUFFERED for COPY.
    #[arg(long, conflicts_with_all = ["schema", "table", "input", "delimiter", "quote", "escape", "null", "header"])]
    control: Option<PathBuf>,
    /// Commit this many data records per transaction (see docs/checkpoints.md)
    #[arg(long, conflicts_with_all=["control","dry_run","rejects"],value_parser=clap::value_parser!(i64).range(1..))]
    commit_rows: Option<i64>,
    /// Continue a checkpoint UUID. Repeat original options except the optional worker count.
    #[arg(long, requires = "commit_rows")]
    resume: Option<String>,
}

mod budget;
mod modes;

impl Args {
    // Register mode conflicts before clap parses, leaving validation of the
    // resulting arguments independent of how the command was assembled.
    fn parse() -> Self {
        use clap::{CommandFactory, FromArgMatches};
        let mut matches = modes::conflicts(Self::command()).get_matches();
        Self::from_arg_matches_mut(&mut matches).unwrap_or_else(|err| err.exit())
    }
}

fn ident(s: &str) -> Result<String> {
    ensure!(
        (1..=63).contains(&s.len()) && !s.contains('\0'),
        "identifier must be 1–63 UTF-8 bytes"
    );
    Ok(format!("\"{}\"", s.replace('"', "\"\"")))
}

fn statement(columns: &[String], schema: &str, table: &str) -> Result<String> {
    // Paths without header resolution must never default to positional COPY.
    ensure!(
        !columns.is_empty(),
        "explicit columns required for this mode"
    );
    ensure!(
        columns.iter().collect::<HashSet<_>>().len() == columns.len(),
        "duplicate column"
    );
    let columns = columns
        .iter()
        .map(|s| ident(s))
        .collect::<Result<Vec<_>>>()?;
    Ok(format!(
        "COPY {}.{} ({}) FROM STDIN WITH (FORMAT csv, ENCODING 'UTF8')",
        ident(schema)?,
        ident(table)?,
        columns.join(",")
    ))
}

#[derive(Default)]
struct Stats {
    stopped: Option<prefix::Stop>,
    read: u64,
    rejected: u64,
    accepted: u64,
    affected: Option<u64>,
}

mod date_order;
mod staged;

struct Load {
    staged: Option<staged::Target>,
    date_order: date_order::DateOrder,
    sql: String,
    target: (String, String),
    limit: u64,
    budgets: Option<budget::Budgets>,
    policy: Option<prefix::Policy>,
    log: Option<File>,
    stats: Stats,
}

mod prefix;

fn reason(code: &str) -> Option<&'static str> {
    Some(match code {
        "22P02" => "invalid text representation",
        "22001" => "value too long",
        "22003" => "numeric out of range",
        "22007" => "invalid datetime",
        "22008" => "datetime out of range",
        "23502" => "not null violation",
        "23505" => "unique violation",
        "23514" => "check violation",
        _ => return None,
    })
}

fn configure_timeouts(tx: &mut Transaction) -> Result<()> {
    // pg_settings reports both values in ms. Zero disables the timer.
    // A disconnected client may go unnoticed even with periodic checks.
    tx.batch_execute(
        "SELECT set_config(name, least(nullif(setting::int, 0), cap_ms)::text, true)
                 FROM pg_catalog.pg_settings
                 JOIN (VALUES ('lock_timeout', 5000), ('client_connection_check_interval', 1000))
                      AS limits(name, cap_ms) USING (name)",
    )?;
    Ok(())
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
                // A parent may be in a later half or COPY batch.
                ensure!(
                    code != "23503",
                    "COPY failed (SQLSTATE 23503 foreign key violation), cannot safely isolate rows"
                );
                if let Some(policy) = &self.policy {
                    policy.verify(&e)?;
                }
                let Some(description) = reason(code) else {
                    bail!("COPY failed (SQLSTATE {code})")
                };
                let message = format!("{code} {description}");
                ensure!(
                    self.log.is_some(),
                    "COPY batch starting at line {}: {message}",
                    rows[0].line
                );
                if let Err(reset) =
                    tx.batch_execute("ROLLBACK TO SAVEPOINT batch; RELEASE SAVEPOINT batch")
                {
                    bail!(
                        "COPY failed ({message}), savepoint recovery failed (SQLSTATE {})",
                        reset.code().map_or("unknown", |c| c.code())
                    );
                }
                if let Some(budgets) = &mut self.budgets {
                    budgets.verify(
                        tx,
                        &self.target,
                        e.as_db_error().context("missing diagnostic")?,
                        self.stats.accepted > 0,
                        rows.len() == 1,
                    )?;
                }
                if rows.len() == 1 {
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
        mut records: csv::parallel::Input<impl BufRead>,
        width: usize,
        header: bool,
        mapping: Option<&mapping::Mapping>,
    ) -> Result<()> {
        // Set once before any batch savepoint, so retries inherit the same order.
        if let Some(t) = tx.as_deref_mut() {
            self.date_order.apply(t)?;
        }
        if header {
            ensure!(
                records.next()?.context("missing header")?.width == width,
                "header width mismatch"
            );
        }
        if let Some(tx) = tx.as_mut() {
            configure_timeouts(tx)?;
        }
        if let (Some(t), Some(mapping)) = (tx.as_deref_mut(), mapping) {
            mapping.validate(t)?;
        }
        let mut batch = Vec::new();
        if self.policy.is_some() {
            return self.prefix_stream(
                tx.context("prefix requires transaction")?,
                || records.next(),
                width,
            );
        }
        let mut bytes = 0;
        let plan = if let Some(target) = &self.staged {
            Some(target.prepare(
                tx.as_deref_mut().context("write requires transaction")?,
                &mut self.sql,
            )?)
        } else {
            None
        };
        while let Some(row) = records.next()? {
            self.stats.read += 1;
            if row.width != width {
                if let Some(t) = tx.as_deref_mut() {
                    self.batch(t, &batch)?;
                }
                records.recycle(batch.drain(..));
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
                    records.recycle(batch.drain(..));
                    bytes = 0;
                }
            } else {
                self.stats.accepted += 1;
                records.recycle([row]);
            }
        }
        if let Some(t) = tx {
            self.batch(t, &batch)?;
            if let Some(plan) = plan {
                plan.apply(t, &mut self.stats)?;
            }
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
    if let Some(size) = args.commit_rows {
        return checkpoint::run(args, size);
    }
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
    let staged = staged::Target::new(&args)?;
    let source = if let Some(path) = &args.control {
        control::parse(path, args.rejects.is_some())?
    } else {
        prefix::Policy::validate(&args)?;
        control::Source {
            schema: args.schema.context("missing schema")?,
            table: args.table.context("missing table")?,
            dialect: Dialect::new(args.delimiter, args.quote, args.escape, args.null)?,
            file: if args.threads.is_some() {
                Some(csv::parallel::open(&args.input)?)
            } else {
                (args.input.as_os_str() != "-")
                    .then(|| File::open(args.input))
                    .transpose()?
            },
            skip: 0,
            limit: u64::MAX,
        }
    };
    if let Some(path) = &args.rejects {
        ensure!(
            matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound),
            "rejects path must be new"
        );
    }
    let policy = args
        .on_error_limit
        .map(|_| prefix::Policy::new(&source, &args.column))
        .transpose()?;
    let dialect = source.dialect;
    let reader: Box<dyn BufRead> = match source.file {
        None => Box::new(io::stdin().lock()),
        Some(file) => Box::new(BufReader::new(file)),
    };
    let mut records = Records::new(args.transform.apply(reader)?, dialect);
    let columns = if args.map_header {
        records.header_names()?
    } else {
        args.column
    };
    let sql = statement(&columns, &source.schema, &source.table)?;
    let mapping = args.map_header.then(|| mapping::Mapping {
        schema: source.schema.clone(),
        table: source.table.clone(),
        columns: &columns,
    });
    if args.map_header && args.dry_run {
        eprintln!(
            "offline: checking CSV, header syntax and width only; target columns and constraints unchecked"
        );
    }
    let mut client = if args.dry_run {
        args.connection.validate_credentials()?;
        None
    } else {
        Some(args.connection.connect()?)
    };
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
    let records = records.window(source.skip, source.limit);
    let records = csv::parallel::Input::new(records, args.threads)?;
    let mut load = Load {
        staged,
        sql,
        target: (source.schema, source.table),
        limit: args.max_errors.unwrap_or(0),
        budgets: budget::Budgets::new(args.max_duplicate_errors, args.max_data_errors),
        policy,
        log,
        stats: Stats::default(),
        date_order: args.date_order,
    };
    let mut tx = client.as_mut().map(Client::transaction).transpose()?;
    let result = load.stream(
        tx.as_mut(),
        records,
        columns.len(),
        args.header,
        mapping.as_ref(),
    );
    outcome::finish(tx, result, load.stats)
}

fn main() -> Result<()> {
    let args = Args::parse();
    // clap can waive a required argument when another flag conflicts with it.
    // Never let a resume request fall through to a whole-file import.
    if args.resume.is_some() && args.commit_rows.is_none() {
        Args::command()
            .error(
                clap::error::ErrorKind::MissingRequiredArgument,
                "--resume requires --commit-rows",
            )
            .exit();
    }
    run(args).map_err(outcome::diagnostic)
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
            "23503", "08006", "53100", "40001", "P0001", "XX000", "22012", "57014",
        ] {
            assert!(reason(code).is_none());
        }
    }
}
