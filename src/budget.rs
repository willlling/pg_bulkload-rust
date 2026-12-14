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
            "{category} error limit exceeded at line {line} (count={})",
            counter.count
        );
        Ok(())
    }
}

// A trigger can insert into another leaf (or even the same leaf). Its real
// B-tree error is indistinguishable from COPY's own using structured fields.
// Check before splitting too, so a retry cannot hide a statement-level error.
pub fn verify(tx: &mut Transaction, target: &(String, String), error: &DbError) -> Result<()> {
    let code = error.code().code();
    let duplicate = code == "23505";
    if duplicate {
        ensure!(
            error.routine() == Some("_bt_check_unique") && error.constraint().is_some(),
            "COPY failed (SQLSTATE 23505), unverified unique violation"
        );
    }
    // Routing failures also use 23514, but do not name a CHECK constraint.
    if matches!(code, "23502" | "23514") {
        ensure!(
            error.routine() == Some("ExecConstraints")
                && (code != "23514" || error.constraint().is_some()),
            "COPY failed (SQLSTATE {code}), unverified constraint violation"
        );
    }

    let verified: bool = tx
        .query_one(
            "WITH RECURSIVE tree(oid, kind) AS (
            SELECT t.oid, t.relkind
            FROM pg_catalog.pg_class t
            JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
            WHERE n.nspname = $1 AND t.relname = $2 AND t.relkind IN ('r','p')
          UNION ALL
            SELECT child.oid, child.relkind
            FROM tree parent
            JOIN pg_catalog.pg_inherits h ON h.inhparent = parent.oid
            JOIN pg_catalog.pg_class child ON child.oid = h.inhrelid
            WHERE parent.kind = 'p' AND child.relispartition AND NOT h.inhdetachpending
        )
        SELECT EXISTS (SELECT FROM tree)
          AND NOT EXISTS (
            SELECT FROM tree JOIN pg_catalog.pg_trigger g ON g.tgrelid = tree.oid
            WHERE NOT g.tgisinternal AND g.tgenabled <> 'D' AND (g.tgtype & 4) <> 0
          )
          AND (NOT $3 OR EXISTS (
            SELECT FROM tree
            JOIN pg_catalog.pg_class leaf ON leaf.oid = tree.oid
            JOIN pg_catalog.pg_namespace n ON n.oid = leaf.relnamespace
            WHERE tree.kind = 'r' AND n.nspname = $4 AND leaf.relname = $5
              AND (NOT $6 OR EXISTS (
                SELECT FROM pg_catalog.pg_index i
                JOIN pg_catalog.pg_class idx ON idx.oid = i.indexrelid
                WHERE i.indrelid = leaf.oid AND idx.relname = $7
                  AND idx.relnamespace = leaf.relnamespace AND idx.relkind = 'i'
                  AND i.indisunique AND i.indimmediate AND i.indisvalid
                  AND i.indisready AND i.indislive
              ))
          ))",
            &[
                &target.0,
                &target.1,
                &code.starts_with("23"),
                &error.schema(),
                &error.table(),
                &duplicate,
                &error.constraint(),
            ],
        )?
        .get(0);
    ensure!(
        verified,
        "COPY failed (SQLSTATE {code}), unverified row error"
    );
    Ok(())
}
