use crate::{Args, Load, MAX_BYTES, Row, Transaction, budget, ident};
use anyhow::{Context, Result, ensure};

// Register conflicts even for modes that dispatch before import(). A conflict
// with one of their required options can waive clap's requires check.
pub fn conflicts(arg: clap::Arg) -> clap::Arg {
    match arg.get_id().as_str() {
        "control"
        | "dry_run"
        | "max_errors"
        | "max_duplicate_errors"
        | "map_header"
        | "threads"
        | "commit_rows"
        | "resume"
        | "truncate"
        | "upsert" => arg.conflicts_with("on_error_limit"),
        _ => arg,
    }
}

pub struct Stop {
    pub line: u64,
    pub skipped: u64,
}

pub struct Policy {
    schema: String,
    table: String,
    columns: Vec<String>,
}

impl Policy {
    pub fn validate(args: &Args) -> Result<()> {
        if args.on_error_limit.is_none() {
            return Ok(());
        }
        ensure!(
            args.max_data_errors.is_some() && args.rejects.is_some(),
            "commit-prefix requires --max-data-errors and --rejects"
        );
        ensure!(
            args.input.as_os_str() != "-" && args.input.metadata()?.is_file(),
            "commit-prefix requires a regular file"
        );
        Ok(())
    }

    pub fn new(source: &crate::control::Source, columns: &[String]) -> Result<Self> {
        ensure!(
            source
                .file
                .as_ref()
                .context("prefix requires a file")?
                .metadata()?
                .is_file(),
            "prefix requires a regular file"
        );
        Ok(Self {
            schema: source.schema.clone(),
            table: source.table.clone(),
            columns: columns.to_vec(),
        })
    }

    fn lock(&self, tx: &mut Transaction) -> Result<()> {
        // Hold the target lock outside all savepoints, including failed COPYs.
        tx.batch_execute(&format!(
            "LOCK TABLE ONLY {}.{} IN ROW EXCLUSIVE MODE",
            ident(&self.schema)?,
            ident(&self.table)?
        ))?;
        let allowed: bool = tx
            .query_one(
                "SELECT EXISTS (
               SELECT FROM pg_catalog.pg_class t
               JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
               WHERE n.nspname = $1 AND t.relname = $2
                 AND t.relkind = 'r' AND NOT t.relispartition
                 AND NOT EXISTS (SELECT FROM pg_catalog.pg_trigger g
                                 WHERE g.tgrelid = t.oid AND NOT g.tgisinternal)
             )",
                &[&self.schema, &self.table],
            )?
            .get(0);
        ensure!(
            allowed,
            "commit-prefix requires an ordinary non-partition table without user triggers"
        );
        Ok(())
    }

    pub fn verify(&self, error: &postgres::Error) -> Result<()> {
        let code = error.code().map_or("unknown", |c| c.code());
        ensure!(
            code == "23502"
                && error
                    .as_db_error()
                    .is_some_and(|e| e.routine() == Some("ExecConstraints")
                        && e.schema() == Some(self.schema.as_str())
                        && e.table() == Some(self.table.as_str())
                        && e.column()
                            .is_some_and(|name| self.columns.iter().any(|c| c == name))),
            "COPY failed (SQLSTATE {code}), outside commit-prefix data policy"
        );
        Ok(())
    }
}

impl Load {
    fn prefix_batch(&mut self, tx: &mut Transaction, rows: &[Row], width: usize) -> Result<()> {
        // Preserve input order across width errors without treating a flush
        // or a successful recursive half as a completed input batch.
        let mut start = 0;
        for (i, row) in rows.iter().enumerate() {
            if row.width != width {
                self.batch(tx, &rows[start..i])?;
                self.reject(
                    row,
                    None,
                    &format!("expected {width} fields, got {}", row.width),
                )?;
                start = i + 1;
            }
        }
        self.batch(tx, &rows[start..])
    }

    pub fn prefix_stream(
        &mut self,
        tx: &mut Transaction,
        mut next: impl FnMut() -> Result<Option<Row>>,
        width: usize,
    ) -> Result<()> {
        self.policy.as_ref().context("missing policy")?.lock(tx)?;
        let mut rows = Vec::new();
        loop {
            let mut bytes = 0;
            while rows.len() < 4096 && bytes < MAX_BYTES {
                let Some(row) = next()? else { break };
                self.stats.read += 1;
                bytes += row.raw.len() + row.copy.len();
                rows.push(row);
            }
            if rows.is_empty() {
                break;
            }
            let accepted = self.stats.accepted;
            let skipped = self.stats.rejected;
            tx.batch_execute("SAVEPOINT input_batch")?;
            if let Err(error) = self.prefix_batch(tx, &rows, width) {
                let Some(limit) = error.downcast_ref::<budget::Exceeded>() else {
                    return Err(error);
                };
                tx.batch_execute("ROLLBACK TO input_batch; RELEASE input_batch")?;
                self.stats.accepted = accepted;
                self.stats.stopped = Some(Stop {
                    line: limit.line,
                    skipped,
                });
                break;
            }
            ensure!(
                self.stats.accepted + self.stats.rejected == self.stats.read,
                "row accounting mismatch"
            );
            tx.batch_execute("RELEASE input_batch")?;
            rows.clear();
        }
        self.log
            .as_mut()
            .context("missing reject log")?
            .sync_all()?;
        Ok(())
    }
}
