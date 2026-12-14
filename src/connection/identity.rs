use anyhow::{Result, anyhow, ensure};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt, path::PathBuf};

#[derive(clap::Args)]
pub(super) struct Identity {
    /// PEM client certificate chain, leaf first (requires --tcp and --key-file)
    #[arg(long, requires_all = ["tcp", "key_file"])]
    cert_file: Option<PathBuf>,
    /// Private regular file containing one unencrypted PEM key
    #[arg(long, requires_all = ["tcp", "cert_file"])]
    key_file: Option<PathBuf>,
}

pub(super) struct Credentials {
    pub chain: Vec<CertificateDer<'static>>,
    pub key: PrivateKeyDer<'static>,
}

impl Identity {
    pub fn read(&self) -> Result<Option<Credentials>> {
        let (cert, key) = match (&self.cert_file, &self.key_file) {
            (None, None) => return Ok(None),
            (Some(cert), Some(key)) => (cert, key),
            _ => return Err(anyhow!("provide --cert-file and --key-file together")),
        };
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(cert)
            .map_err(|_| anyhow!("cannot open client certificate file"))?;
        ensure!(
            file.metadata()?.is_file(),
            "expected regular client certificate file"
        );
        let chain = CertificateDer::pem_reader_iter(file)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| anyhow!("invalid client certificate PEM"))?;
        ensure!(!chain.is_empty(), "missing client certificate");

        // PEM parser errors can contain input. Keep them out of the CLI error chain.
        let mut keys = PrivateKeyDer::pem_reader_iter(super::private_file(key, "client key")?);
        let Some(Ok(key)) = keys.next() else {
            return Err(anyhow!("expected an unencrypted PEM client key"));
        };
        ensure!(keys.next().is_none(), "expected one client key");
        Ok(Some(Credentials { chain, key }))
    }
}
