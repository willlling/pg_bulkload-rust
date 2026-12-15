use crate::ident;
use anyhow::{Result, ensure};
use postgres::Transaction;
use std::collections::HashSet;

pub struct Mapping<'a> {
    pub schema: String,
    pub table: String,
    pub columns: &'a [String],
}

impl Mapping<'_> {
    pub fn validate(&self, tx: &mut Transaction) -> Result<()> {
        // Keep the COPY lock through all batches, including savepoint retries.
        tx.batch_execute(&format!(
            "LOCK TABLE ONLY {}.{} IN ROW EXCLUSIVE MODE",
            ident(&self.schema)?,
            ident(&self.table)?
        ))?;
        let rows = tx.query(
            "SELECT a.attname::text, a.attgenerated <> '', a.attidentity <> '',
                    a.attnotnull AND NOT a.atthasdef,
                    t.typtype = 'd' AND NOT a.atthasdef
             FROM pg_catalog.pg_attribute a
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
             WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r','p')
               AND a.attnum > 0 AND NOT a.attisdropped",
            &[&self.schema, &self.table],
        )?;
        let mut remaining: HashSet<_> = self.columns.iter().map(String::as_str).collect();
        for row in rows {
            let generated: bool = row.try_get(1)?;
            let identity: bool = row.try_get(2)?;
            if remaining.remove(row.try_get::<_, &str>(0)?) {
                ensure!(
                    !generated && !identity,
                    "omit generated and identity columns"
                );
            } else if !generated && !identity {
                ensure!(
                    !row.try_get::<_, bool>(3)?,
                    "missing required target column"
                );
                ensure!(
                    !row.try_get::<_, bool>(4)?,
                    "cannot infer omitted domain column"
                );
            }
        }
        ensure!(
            remaining.is_empty(),
            "unknown header column or unsupported target"
        );
        Ok(())
    }
}
