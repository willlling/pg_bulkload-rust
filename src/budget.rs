use anyhow::{Result, ensure};
use postgres::{Transaction, error::DbError};
use std::{fs::File, io::Write};

#[derive(Default)]
struct Counter {
    limit: u64,
    count: u64,
}

pub struct Budgets {
    duplicate: Counter,
    data: Counter,
}

#[derive(Debug)]
pub struct Exceeded {
    category: &'static str,
    pub line: u64,
    count: u64,
}

impl std::fmt::Display for Exceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} error limit exceeded at line {} (count={})",
            self.category, self.line, self.count
        )
    }
}
impl std::error::Error for Exceeded {}

impl Budgets {
    pub fn new(duplicate: Option<u64>, data: Option<u64>) -> Option<Self> {
        if duplicate.is_none() && data.is_none() {
            return None;
        }
        Some(Self {
            duplicate: Counter {
                limit: duplicate.unwrap_or(0),
                count: 0,
            },
            data: Counter {
                limit: data.unwrap_or(0),
                count: 0,
            },
        })
    }

    pub fn reject(
        &mut self,
        log: &mut File,
        record: u64,
        line: u64,
        code: Option<&str>,
        reason: &str,
    ) -> Result<()> {
        let (category, counter) = if code == Some("23505") {
            ("duplicate", &mut self.duplicate)
        } else {
            ("data", &mut self.data)
        };
        counter.count += 1;
        let entry = serde_json::json!({
            "record": record, "line": line, "category": category,
            "count": counter.count, "reason": reason,
        });
        writeln!(log, "{entry}")?;
        ensure!(
            counter.count <= counter.limit,
            Exceeded {
                category,
                line,
                count: counter.count
            }
        );
        Ok(())
    }
}

// Reject synthetic 23505s, conflicts in a trigger's other table and deferred
// rechecks. Only inspect diagnostics, never log server-provided names or text.
pub fn immediate_unique(tx: &mut Transaction, sql: &str, error: &DbError) -> Result<bool> {
    let (Some(schema), Some(table), Some(index)) =
        (error.schema(), error.table(), error.constraint())
    else {
        return Ok(false);
    };
    if error.routine() != Some("_bt_check_unique")
        || !sql.starts_with(&format!(
            "COPY {}.{} (",
            crate::ident(schema)?,
            crate::ident(table)?
        ))
    {
        return Ok(false);
    }
    Ok(tx
        .query_one(
            "SELECT EXISTS (
            SELECT FROM pg_catalog.pg_index i
            JOIN pg_catalog.pg_class t ON t.oid = i.indrelid
            JOIN pg_catalog.pg_class idx ON idx.oid = i.indexrelid
            JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
            WHERE n.nspname = $1 AND t.relname = $2 AND idx.relname = $3
              AND i.indisunique AND i.indimmediate
        )",
            &[&schema, &table, &index],
        )?
        .get(0))
}
