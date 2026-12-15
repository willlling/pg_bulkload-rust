use crate::Stats;
use anyhow::{Result, anyhow, bail};
use postgres::{Transaction, error::Severity};
use std::io::{self, Write};

// Never print a DbError's message, DETAIL or CONTEXT. They may quote input.
pub fn diagnostic(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<postgres::Error>() {
        Some(e) => anyhow!("database operation failed (SQLSTATE {})", state(e)),
        None => error,
    }
}

fn state(error: &postgres::Error) -> &str {
    error.code().map_or("unknown", |c| c.code())
}

pub(crate) fn rejected(error: &postgres::Error) -> bool {
    let code = state(error);
    // A FATAL disconnect isn't a negative acknowledgement of COMMIT.
    matches!(
        error.as_db_error().and_then(|e| e.parsed_severity()),
        Some(Severity::Error)
    ) && !code.starts_with("08")
        && code != "40003"
}

fn commit_error(error: postgres::Error) -> anyhow::Error {
    let code = state(&error);
    if rejected(&error) {
        anyhow!("COMMIT rejected (SQLSTATE {code}), rolled back, committed=0")
    } else {
        anyhow!("COMMIT outcome unknown (SQLSTATE {code}), verify target before retrying")
    }
}

pub fn finish(tx: Option<Transaction<'_>>, result: Result<()>, s: Stats) -> Result<()> {
    if let Err(error) = result {
        let error = diagnostic(error);
        let status = match tx {
            None => "dry run".to_owned(),
            Some(tx) => match tx.rollback() {
                Ok(()) => "rolled back, committed=0".to_owned(),
                Err(e) => format!(
                    "ROLLBACK unconfirmed (SQLSTATE {}), COMMIT never sent",
                    state(&e)
                ),
            },
        };
        bail!(
            "read={} rejected={} aborted: {error:#}, {status}",
            s.read,
            s.rejected
        );
    }

    let committed = if let Some(tx) = tx {
        tx.commit().map_err(commit_error)?;
        s.affected.unwrap_or(s.accepted)
    } else {
        0
    };
    if let Some(stop) = s.stopped {
        bail!(
            "data error limit exceeded at line {}: read={} rejected={} committed={} skipped={} last_complete_record={} next_record={}. Verify target and unchanged input, then extract the suffix from next_record (logical data records excluding header). Do not replay the whole file.",
            stop.line,
            s.read,
            s.rejected,
            committed,
            stop.skipped,
            committed + stop.skipped,
            committed + stop.skipped + 1
        );
    }
    let summary = format!(
        "read={} accepted={} rejected={} committed={}",
        s.read, s.accepted, s.rejected, committed
    );
    let mut stdout = io::stdout().lock();
    if writeln!(stdout, "{summary}")
        .and_then(|_| stdout.flush())
        .is_err()
    {
        let _ = writeln!(
            io::stderr().lock(),
            "warning: cannot write summary to stdout, {summary}"
        );
    }
    Ok(())
}
