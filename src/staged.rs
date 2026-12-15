use crate::{Args, Stats, ident, statement};
use anyhow::{Context, Result, ensure};
use postgres::Transaction;

// Attach conflicts to every incompatible argument that is registered. In
// particular, a conflict can waive clap's requires check on another option.
pub fn conflicts(arg: clap::Arg) -> clap::Arg {
    match arg.get_id().as_str() {
        "control"
        | "max_errors"
        | "max_data_errors"
        | "max_duplicate_errors"
        | "rejects"
        | "dry_run"
        | "header"
        | "map_header"
        | "threads"
        | "resume"
        | "commit_rows" => arg.conflicts_with_all(["truncate", "upsert"]),
        _ => arg,
    }
}

pub struct Target {
    name: String,
    columns: Vec<String>,
    constraint: Option<String>,
}

pub struct Plan {
    truncate: Option<String>,
    insert: String,
}

const STAGE: &str = "bulkload_stage";
const ORD: &str = "__bulkload_ordinal";

impl Target {
    pub fn new(args: &Args) -> Result<Option<Self>> {
        if !args.truncate && args.upsert.is_none() {
            return Ok(None);
        }
        let schema = args.schema.as_deref().context("missing schema")?;
        let table = args.table.as_deref().context("missing table")?;
        ensure!(
            !schema.starts_with("pg_") && schema != "information_schema",
            "system and temporary schemas unsupported"
        );
        if let Some(key) = &args.upsert {
            ident(key)?;
        }
        ensure!(
            !args.column.iter().any(|s| s == ORD),
            "reserved staging column"
        );
        Ok(Some(Self {
            name: format!("{}.{}", ident(schema)?, ident(table)?),
            columns: args.column.clone(),
            constraint: args.upsert.clone(),
        }))
    }

    pub fn prepare(&self, tx: &mut Transaction, copy: &mut String) -> Result<Plan> {
        let table = &self.name;
        // ONLY prevents a recursive lock. Check catalog state under the same
        // lock held through COMMIT so inheritance and indexes cannot change.
        let (mode, privilege) = if self.constraint.is_some() {
            ("SHARE ROW EXCLUSIVE", "UPDATE")
        } else {
            ("ACCESS EXCLUSIVE", "TRUNCATE")
        };
        tx.batch_execute(&format!("LOCK TABLE ONLY {table} IN {mode} MODE"))?;
        let row = tx.query_opt(
            "SELECT c.oid FROM pg_class c
             WHERE c.oid = $1::text::regclass AND c.relkind = 'r'
               AND c.relpersistence IN ('p','u') AND NOT c.relispartition
               AND NOT c.relrowsecurity AND NOT c.relhasrules
               AND NOT EXISTS (SELECT FROM pg_inherits WHERE c.oid IN (inhrelid, inhparent))
               AND NOT EXISTS (SELECT FROM pg_constraint WHERE confrelid=c.oid AND contype='f')
               AND NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid=c.oid AND NOT tgisinternal)
               AND current_setting('server_encoding') = 'UTF8'
               AND has_table_privilege(c.oid, 'SELECT')
               AND has_table_privilege(c.oid, 'INSERT')
               AND has_table_privilege(c.oid, $2::text)",
            &[table, &privilege],
        )?.context("requires privileges on a standalone ordinary table without incoming foreign keys, user triggers, rules or RLS")?;
        let oid: u32 = row.get(0);
        let writable: Vec<String> = tx
            .query(
                "SELECT attname FROM pg_attribute WHERE attrelid=$1 AND attnum>0
             AND NOT attisdropped AND attidentity='' AND attgenerated=''",
                &[&oid],
            )?
            .iter()
            .map(|r| r.get(0))
            .collect();
        ensure!(
            self.columns.iter().all(|c| writable.contains(c)),
            "unknown, identity or generated column"
        );
        let columns = self
            .columns
            .iter()
            .map(|c| ident(c))
            .collect::<Result<Vec<_>>>()?
            .join(",");
        *copy = statement(&self.columns, "pg_temp", STAGE)?;
        tx.batch_execute(&format!(
            "CREATE TEMP TABLE {STAGE} ON COMMIT DROP AS SELECT {columns} FROM ONLY {table} WITH NO DATA;
             ALTER TABLE pg_temp.{STAGE} ADD COLUMN {ORD} bigint GENERATED ALWAYS AS IDENTITY"
        ))?;
        let insert = format!("INSERT INTO {table} AS dst ({columns})");
        let Some(constraint) = &self.constraint else {
            return Ok(Plan {
                truncate: Some(format!(
                    "TRUNCATE TABLE ONLY {table} CONTINUE IDENTITY RESTRICT"
                )),
                insert: format!("{insert} SELECT {columns} FROM pg_temp.{STAGE} ORDER BY {ORD}"),
            });
        };

        // DISTINCT ON must use the arbiter's equality and collation. Restrict
        // keys to built-in types with their default btree operator classes.
        let rows = tx.query(
            "SELECT a.attname, op.opcdefault AND op.opcnamespace = 'pg_catalog'::regnamespace
                    AND i.indcollation[k] = a.attcollation
                    AND a.atttypid IN ('int2'::regtype,'int4'::regtype,'int8'::regtype,
                                        'text'::regtype,'varchar'::regtype,'uuid'::regtype)
             FROM pg_constraint c
             JOIN pg_index i ON i.indexrelid=c.conindid
             CROSS JOIN LATERAL generate_series(0, i.indnkeyatts-1) AS k
             JOIN pg_attribute a ON a.attrelid=c.conrelid AND a.attnum=i.indkey[k]
             JOIN pg_opclass op ON op.oid=i.indclass[k]
             WHERE c.conrelid=$1 AND c.conname=$2 AND c.contype IN ('p','u')
               AND NOT c.condeferrable AND i.indimmediate AND i.indisvalid AND i.indisready
             ORDER BY k",
            &[&oid, constraint],
        )?;
        ensure!(
            rows.iter().all(|r| r.get::<_, bool>(1)),
            "unsupported key type, operator class or collation"
        );
        let keys: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
        ensure!(
            !keys.is_empty() && keys.iter().all(|k| self.columns.contains(k)),
            "requires a supported immediate primary or unique constraint with all key columns supplied"
        );
        let updates = self
            .columns
            .iter()
            .filter(|c| !keys.contains(c))
            .map(|c| {
                let col = ident(c)?;
                Ok(format!("{col}=excluded.{col}"))
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            !updates.is_empty(),
            "upsert requires a supplied non-key column"
        );
        let keys = keys.iter().map(|c| ident(c)).collect::<Result<Vec<_>>>()?;
        for key in &keys {
            tx.batch_execute(&format!(
                "ALTER TABLE pg_temp.{STAGE} ALTER COLUMN {key} SET NOT NULL"
            ))?;
        }
        let keys = keys.join(",");
        Ok(Plan {
            truncate: None,
            insert: format!(
                "{insert} SELECT DISTINCT ON ({keys}) {columns} FROM pg_temp.{STAGE}
                 ORDER BY {keys}, {ORD} DESC ON CONFLICT ON CONSTRAINT {} DO UPDATE SET {}",
                ident(constraint)?,
                updates.join(",")
            ),
        })
    }
}

impl Plan {
    pub fn apply(self, tx: &mut Transaction, stats: &mut Stats) -> Result<()> {
        ensure!(stats.accepted > 0, "empty input");
        if let Some(sql) = &self.truncate {
            tx.batch_execute(sql)?;
        }
        let affected = tx.execute(&self.insert, &[])?;
        ensure!(
            affected > 0
                && affected <= stats.accepted
                && (self.truncate.is_none() || affected == stats.accepted),
            "target row count mismatch"
        );
        stats.affected = Some(affected);
        Ok(())
    }
}
