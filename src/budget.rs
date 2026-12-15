use anyhow::{Result, ensure};
use postgres::{Transaction, error::DbError};
use std::{fs::File, io::Write};

#[derive(Default)]
struct Counter {
    limit: u64,
    count: u64,
}

pub struct Budgets {
    scope: Option<Scope>,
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
            scope: None,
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

// The first successful COPY holds RowExclusiveLock through the outer
// transaction. Before that, rollback to the savepoint can release the lock,
// so don't retain trigger metadata across retries.
#[derive(Clone, Copy)]
enum Scope {
    Partition,
    Ordinary { oid: u32, before_row: bool },
}

fn scope(tx: &mut Transaction, target: &(String, String), code: &str) -> Result<Scope> {
    let row = tx.query_one(
        "SELECT t.relkind = 'p' OR t.relispartition, t.oid,
            (SELECT bool_and((g.tgtype & 3) = 3 AND g.tgqual IS NULL
                             AND l.lanname = 'plpgsql')
             FROM pg_catalog.pg_trigger g
             JOIN pg_catalog.pg_proc p ON p.oid = g.tgfoid
             JOIN pg_catalog.pg_language l ON l.oid = p.prolang
             WHERE g.tgrelid = t.oid AND NOT g.tgisinternal
               AND g.tgenabled <> 'D' AND (g.tgtype & 4) <> 0)
         FROM pg_catalog.pg_class t
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
         WHERE n.nspname = $1 AND t.relname = $2 AND t.relkind IN ('r','p')",
        &[&target.0, &target.1],
    )?;
    if row.get(0) {
        return Ok(Scope::Partition);
    }
    // NULL means no active user INSERT triggers.
    let triggers: Option<bool> = row.get(2);
    ensure!(
        triggers != Some(false),
        "COPY failed (SQLSTATE {code}), unverified INSERT trigger"
    );
    Ok(Scope::Ordinary {
        oid: row.get(1),
        before_row: triggers.is_some(),
    })
}

impl Budgets {
    pub fn verify(
        &mut self,
        tx: &mut Transaction,
        target: &(String, String),
        error: &DbError,
        locked: bool,
        singleton: bool,
    ) -> Result<()> {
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

        let scope = match self.scope {
            Some(s) => s,
            None => scope(tx, target, code)?,
        };
        if locked {
            self.scope = Some(scope);
        }
        let Scope::Ordinary { oid, before_row } = scope else {
            return verify_partition(tx, target, error);
        };
        // PG16/17 install the COPY error callback around BEFORE ROW triggers.
        // PL/pgSQL adds its own context frame on errors. PostgreSQL separates
        // frames with LF. Never interpret translated text or log the context.
        if before_row {
            ensure!(
                error
                    .where_()
                    .is_some_and(|s| !s.is_empty() && !s.contains('\n')),
                "COPY failed (SQLSTATE {code}), ambiguous trigger context"
            );
        }
        if code.starts_with("23") {
            ensure!(
                error.schema() == Some(target.0.as_str())
                    && error.table() == Some(target.1.as_str()),
                "COPY failed (SQLSTATE {code}), unverified target"
            );
        }
        if duplicate && singleton {
            let immediate: bool = tx
                .query_one(
                    "SELECT EXISTS (
                SELECT FROM pg_catalog.pg_index i
                JOIN pg_catalog.pg_class idx ON idx.oid = i.indexrelid
                WHERE i.indrelid = $1 AND idx.relname = $2 AND idx.relkind = 'i'
                  AND i.indisunique AND i.indimmediate AND i.indisvalid
                  AND i.indisready AND i.indislive
            )",
                    &[&oid, &error.constraint()],
                )?
                .get(0);
            ensure!(
                immediate,
                "COPY failed (SQLSTATE 23505), unverified unique violation"
            );
        }
        Ok(())
    }
}

// A trigger can write to a sibling or the same leaf. Keep the entire
// declarative tree check before every split, even for a direct leaf target.
fn verify_partition(
    tx: &mut Transaction,
    target: &(String, String),
    error: &DbError,
) -> Result<()> {
    let code = error.code().code();
    let duplicate = code == "23505";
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
