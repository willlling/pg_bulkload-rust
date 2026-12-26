//! Strict opt-in imports. Only the database may advance the resume position.
mod source;
use crate::{Args, Dialect, Records, ident, statement};
use anyhow::{Context, Result, anyhow, ensure};
use clap::ValueEnum;
use postgres::{Client, Transaction};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, BufReader, Write},
};

#[derive(Default)]
struct Status {
    job: Option<String>,
    confirmed: Option<i64>,
    phase: &'static str,
}

pub fn run(args: Args, size: i64) -> Result<()> {
    let mut status = Status {
        phase: "validation failed; no batch started",
        ..Default::default()
    };
    // Neither the nested error chain nor unvalidated CLI values belong in receipts.
    let result = import(args, size, &mut status);
    let summary = format!(
        "job={} confirmed_rows={}",
        status.job.as_deref().unwrap_or("unverified"),
        status
            .confirmed
            .map_or_else(|| "unknown".to_string(), |n| n.to_string())
    );
    if result.is_err() {
        return Err(anyhow!("checkpoint {summary} {}", status.phase));
    }
    if writeln!(io::stdout().lock(), "checkpoint {summary} complete").is_err() {
        let _ = writeln!(io::stderr().lock(), "checkpoint {summary} complete");
    }
    Ok(())
}

fn begin<'a>(
    client: &'a mut Client,
    args: &Args,
    target: &str,
    seed: &Sha256,
) -> Result<(Transaction<'a>, u32, Vec<u8>)> {
    let mut tx = client.transaction()?;
    crate::configure_timeouts(&mut tx)?;
    tx.batch_execute("SET LOCAL synchronous_commit=on")?;
    args.date_order.apply(&mut tx)?;
    tx.batch_execute(&format!(
        "LOCK TABLE ONLY bulkload.jobs IN ROW EXCLUSIVE MODE NOWAIT;
         LOCK TABLE ONLY {target} IN SHARE ROW EXCLUSIVE MODE NOWAIT"
    ))?;
    let mut hash = seed.clone();
    let mut oid = 0;
    for name in ["bulkload.jobs", target] {
        let row = tx.query_one(include_str!("checkpoint/binding.sql"), &[&name])?;
        oid = row.try_get(0)?;
        hash.update(row.try_get::<_, String>(1)?);
    }
    Ok((tx, oid, hash.finalize().to_vec()))
}

fn register(
    tx: &mut Transaction,
    target: &str,
    oid: u32,
    binding: &[u8],
    resume: Option<&str>,
    size: i64,
) -> Result<(String, i64, bool)> {
    let count: i64 = tx
        .query_one(&format!("SELECT count(*) FROM ONLY {target}"), &[])?
        .try_get(0)?;
    let row = if let Some(id) = resume {
        tx.query_one(
            "SELECT job::text,committed,complete FROM bulkload.jobs
            WHERE target=$1 AND job=$2::text::uuid AND binding=$3 FOR UPDATE",
            &[&oid, &id, &binding],
        )?
    } else {
        ensure!(count == 0, "target not empty");
        tx.query_one(
            "INSERT INTO bulkload.jobs(target,binding) VALUES ($1,$2)
            RETURNING job::text,committed,complete",
            &[&oid, &binding],
        )?
    };
    let job: String = row.try_get(0)?;
    let committed: i64 = row.try_get(1)?;
    let complete: bool = row.try_get(2)?;
    ensure!(
        committed == count && (complete || committed % size == 0),
        "invalid progress"
    );
    Ok((job, committed, complete))
}

fn import(args: Args, size: i64, status: &mut Status) -> Result<()> {
    status.phase = "regular file required, stdin unsupported; no batch started";
    ensure!(args.input.as_os_str() != "-", "stdin");
    let path = &args.input;
    ensure!(fs::symlink_metadata(path)?.is_file(), "not regular");
    status.phase = "invalid options or database unavailable; no batch started";
    let schema = args.schema.as_deref().context("schema")?;
    let table = args.table.as_deref().context("table")?;
    ensure!(schema != "bulkload", "reserved");
    let target = format!("{}.{}", ident(schema)?, ident(table)?);
    let sql = statement(&args.column, schema, table)?;
    let dialect = Dialect::new(args.delimiter, args.quote, args.escape, args.null.clone())?;
    let mut client = args.connection.connect()?;
    status.phase = "target busy or unavailable; no batch started";
    ensure!(
        client
            .query_one(
                "SELECT pg_try_advisory_lock(hashtextextended($1, 0))",
                &[&target]
            )?
            .try_get::<_, bool>(0)?,
        "busy"
    );

    status.phase = "file or header validation failed; no batch started";
    let (source, initial, digest) = source::Source::open(path)?;
    let unchanged = || -> Result<()> {
        ensure!(
            source::same(&initial, &fs::symlink_metadata(path)?),
            "source changed"
        );
        Ok(())
    };
    let mut seed = Sha256::new();
    seed.update(serde_json::to_vec(&(
        "checkpoint-v1",
        &sql,
        size,
        args.header,
        args.delimiter,
        args.quote,
        args.escape,
        &args.null,
        args.date_order.to_possible_value().unwrap().get_name(),
    ))?);
    seed.update(digest);
    let mut records = Records::new(BufReader::new(source), dialect);
    let width = args.column.len();
    if args.header {
        ensure!(records.next()?.context("header")?.width == width, "width")
    }
    // Scheduling is not part of checkpoint-v1. Keep one ordered stream across
    // prefix replay and every transaction, including any buffered lookahead.
    let mut records = crate::csv::parallel::Input::new(records, args.threads)?;
    status.phase = "ledger, target or binding validation failed; no batch started";
    let (mut tx, oid, binding) = begin(&mut client, &args, &target, &seed)?;
    let (job, mut committed, mut complete) = register(
        &mut tx,
        &target,
        oid,
        &binding,
        args.resume.as_deref(),
        size,
    )?;
    unchanged()?;
    status.job = Some(job.clone());
    status.confirmed = Some(committed);
    status.phase = "registration COMMIT outcome unknown; inspect ledger";
    tx.commit()?;
    status.phase = "registered; no new batch started";
    writeln!(
        io::stderr().lock(),
        "checkpoint job={job} confirmed_rows={committed}"
    )?;
    status.phase = "invalid prefix or source changed; no new batch started";
    for _ in 0..committed {
        let row = records.next()?.context("prefix")?;
        ensure!(row.width == width, "width");
        records.recycle([row]);
    }
    if complete {
        ensure!(records.next()?.is_none(), "incomplete");
        return unchanged();
    }
    while !complete {
        status.phase = "target or ledger unavailable; no new batch started";
        let (mut tx, current, fingerprint) = begin(&mut client, &args, &target, &seed)?;
        ensure!(
            current == oid && fingerprint == binding,
            "structure changed"
        );
        // A full batch never consumes the next record. At an exact multiple,
        // the next transaction confirms EOF with a zero-row COPY.
        let mut batch = || -> Result<i64> {
            let mut writer = tx.copy_in(&sql)?;
            let mut n = 0;
            while n < size {
                let Some(row) = records.next()? else {
                    complete = true;
                    break;
                };
                ensure!(row.width == width, "width");
                writer.write_all(&row.copy)?;
                records.recycle([row]);
                n += 1;
            }
            ensure!(writer.finish()? == n as u64, "COPY count mismatch");
            let next = committed + n;
            let updated=tx.execute(
                "UPDATE bulkload.jobs SET committed=$1,complete=$2
               WHERE target=$3 AND job=$4::text::uuid AND binding=$5 AND committed=$6 AND NOT complete",
               &[&next,&complete,&oid,&job,&binding,&committed])?;
            ensure!(updated == 1, "lost progress");
            unchanged()?;
            Ok(next)
        };
        let next = match batch() {
            Ok(next) => next,
            Err(e) => {
                status.phase = if tx.rollback().is_ok() {
                    "current batch rolled back"
                } else {
                    "ROLLBACK unconfirmed; COMMIT never sent"
                };
                return Err(e);
            }
        };
        status.phase = "current COMMIT outcome unknown; resume same job";
        if let Err(error) = tx.commit() {
            if crate::outcome::rejected(&error) {
                status.phase = "COMMIT rejected; current batch rolled back";
            }
            return Err(error.into());
        }
        committed = next;
        status.confirmed = Some(committed);
    }
    Ok(())
}
