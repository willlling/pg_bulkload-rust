use anyhow::{Context, Result};
use postgres::Transaction;

#[derive(Clone, Copy, clap::ValueEnum)]
pub(crate) enum DateOrder {
    Ymd,
    Mdy,
    Dmy,
    Server,
}

impl DateOrder {
    pub(crate) fn apply(self, tx: &mut Transaction) -> Result<()> {
        // Specify only the order, preserving the server's output style.
        let sql = match self {
            Self::Ymd => "SET LOCAL DateStyle = 'YMD'",
            Self::Mdy => "SET LOCAL DateStyle = 'MDY'",
            Self::Dmy => "SET LOCAL DateStyle = 'DMY'",
            Self::Server => return Ok(()),
        };
        tx.batch_execute(sql).context("setting COPY date order")
    }
}
