mod identity;

use anyhow::{Context, Result, anyhow, ensure};
use postgres::{
    Client, Config, NoTls,
    config::{ChannelBinding, SslMode},
};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
};
use std::{
    env,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};
use tokio_postgres_rustls::MakeRustlsConnect;

mod timezone;

#[derive(clap::Args)]
pub struct Connection {
    /// Use verified TCP TLS to PGHOST (10s deadline). Default SCRAM-PLUS
    /// with PGPASSFILE, --password-file or --password-env
    #[arg(long, requires = "trust")]
    tcp: bool,
    /// Require plain SCRAM-SHA-256 over verified TLS to a trusted session pool (no channel binding)
    #[arg(long, requires = "tcp", conflicts_with = "dry_run")]
    pool_scram: bool,
    /// Trust only these PEM roots for TCP
    #[arg(long, requires = "tcp", group = "trust")]
    ca_file: Option<PathBuf>,
    /// Trust native roots for TCP (SSL_CERT_FILE / SSL_CERT_DIR override platform discovery)
    #[arg(long, requires = "tcp", group = "trust")]
    system_roots: bool,
    #[command(flatten)]
    identity: identity::Identity,
    /// Read a single password from a private regular file
    #[arg(long, group = "credential", requires = "tcp")]
    password_file: Option<PathBuf>,
    /// Read the password from PGBULK_PASSWORD
    #[arg(long, group = "credential", requires = "tcp")]
    password_env: bool,
    /// Send an externally issued token from a private file only on a verified TLS password challenge
    #[arg(long, group = "credential", requires = "tcp", conflicts_with_all = ["pool_scram", "dry_run", "cert_file", "key_file"])]
    iam_token_file: Option<PathBuf>,
    /// Import session zone (UTC or Area/Location). Defaults to server setting.
    /// Dry runs check syntax only.
    #[arg(long, value_parser = timezone::Parser)]
    timezone: Option<String>,
}

fn private_file(path: &Path, label: &str) -> Result<std::fs::File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot open {label} file"))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.mode() & 0o077 == 0,
        "{label} file must be a private regular file (chmod 600)"
    );
    Ok(file)
}

fn private_password(path: &Path) -> Result<String> {
    let file = private_file(path, "password")?;
    let mut value = String::new();
    file.take(4097)
        .read_to_string(&mut value)
        .context("cannot read UTF-8 password file")?;
    ensure!(value.len() <= 4096, "password file too large");
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    Ok(value)
}

fn file_roots(path: &Path) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(path).context("cannot open CA file")? {
        roots
            .add(cert.context("invalid PEM certificate")?)
            .context("invalid CA certificate")?;
    }
    ensure!(!roots.is_empty(), "no certificates in CA file");
    Ok(roots)
}

fn system_roots() -> Result<RootCertStore> {
    let native = rustls_native_certs::load_native_certs();
    // Native errors may contain paths and certificate details.
    ensure!(native.errors.is_empty(), "cannot load system roots");
    let mut roots = RootCertStore::empty();
    // Platform bundles can contain legacy certificates unsupported by WebPKI.
    roots.add_parsable_certificates(native.certs);
    ensure!(!roots.is_empty(), "no usable system roots");
    Ok(roots)
}

#[test]
#[ignore = "requires a populated platform trust store"]
fn platform_roots() {
    assert!(env::var_os("SSL_CERT_FILE").is_none());
    assert!(env::var_os("SSL_CERT_DIR").is_none());
    system_roots().unwrap();
}

fn tls(roots: RootCertStore, identity: &identity::Identity) -> Result<MakeRustlsConnect> {
    let builder =
        ClientConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots);
    let config = match identity.read()? {
        None => builder.with_no_client_auth(),
        Some(credentials) => builder
            .with_client_auth_cert(credentials.chain, credentials.key)
            .map_err(|_| anyhow!("invalid or mismatched client certificate and key"))?,
    };
    Ok(MakeRustlsConnect::new(config))
}

mod challenge;
mod iam;

const TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn password_file_rules() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("secret");
    let link = dir.path().join("link");
    std::fs::write(&file, " spaces retained \r\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(private_password(&file).unwrap(), " spaces retained ");
    symlink(&file, &link).unwrap();
    assert!(private_password(&link).is_err());
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert!(private_password(&file).is_err());
}

// Keep server text and the driver's source chain out of CLI diagnostics.
fn connection_error(error: postgres::Error, iam: bool) -> anyhow::Error {
    use rustls::CertificateError;
    use std::error::Error;
    if error.code() == Some(&postgres::error::SqlState::INVALID_PASSWORD) {
        if iam {
            return anyhow!("IAM authentication failed (28P01)");
        }
        return anyhow!("authentication failed (28P01): check password and client identity");
    }
    let tls_error = error
        .source()
        .and_then(|e| e.downcast_ref::<std::io::Error>())
        .and_then(|e| e.get_ref())
        .and_then(|e| e.downcast_ref::<rustls::Error>());
    match tls_error {
        Some(rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer)) => {
            anyhow!("TLS certificate issuer is not trusted by the selected roots")
        }
        Some(rustls::Error::InvalidCertificate(
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
        )) => anyhow!("TLS certificate name does not match PGHOST"),
        Some(rustls::Error::InvalidCertificate(_)) => {
            anyhow!("TLS certificate verification failed")
        }
        _ if iam => {
            anyhow!("TCP connection failed: check TLS, IAM token and authentication challenge")
        }
        _ => anyhow!(
            "TCP connection failed: {error} (check host, port, server TLS support and SCRAM channel binding)"
        ),
    }
}

mod pgpass;

impl Connection {
    pub fn validate_credentials(&self) -> Result<Option<PathBuf>> {
        if self.iam_token_file.is_some() {
            ensure!(
                self.tcp
                    && !self.pool_scram
                    && !self.password_env
                    && self.password_file.is_none()
                    && ["PGPASSFILE", "PGPASSWORD", "PGBULK_PASSWORD"]
                        .iter()
                        .all(|k| env::var_os(k).is_none()),
                "--iam-token-file requires dedicated TCP credentials; unset PGPASSFILE, PGPASSWORD and PGBULK_PASSWORD"
            );
            return Ok(None);
        }
        if !self.tcp {
            return Ok(None);
        }
        let path = env::var_os("PGPASSFILE");
        ensure!(
            path.is_some() != (self.password_env || self.password_file.is_some()),
            "TCP requires exactly one of PGPASSFILE, --password-env or --password-file"
        );
        ensure!(
            path.as_ref().is_none_or(|p| !p.is_empty()),
            "empty PGPASSFILE"
        );
        Ok(path.map(PathBuf::from))
    }

    fn connect_tcp(
        &self,
        mut config: Config,
        port: &str,
        passfile: Option<&Path>,
    ) -> Result<Client> {
        let host = env::var("PGHOST").context("set PGHOST to a DNS name or IP address")?;
        ServerName::try_from(host.as_str()).context("invalid TCP host")?;
        let roots = match (self.ca_file.as_deref(), self.system_roots) {
            (Some(path), false) => file_roots(path)?,
            (None, true) => system_roots()?,
            _ => return Err(anyhow!("select exactly one of --ca-file or --system-roots")),
        };
        let tls = tls(roots, &self.identity)?;
        let password = if self.password_env {
            env::var("PGBULK_PASSWORD")
                .map_err(|_| anyhow!("missing or invalid PGBULK_PASSWORD"))?
        } else if let Some(path) = &self.iam_token_file {
            iam::read(path)?
        } else if let Some(path) = passfile {
            pgpass::password(path, &host, port, &config)?
        } else {
            private_password(
                self.password_file
                    .as_deref()
                    .context("missing password file")?,
            )?
        };
        ensure!(
            !password.is_empty() && !password.contains(['\0', '\r', '\n']),
            "expected one nonempty password"
        );
        config
            .host(&host)
            .ssl_mode(SslMode::Require)
            .password(password);

        // The driver's socket timeout does not cover DNS, TLS or authentication.
        // Only this CLI's main thread can start a transaction after receiving the client.
        let (send, recv) = mpsc::channel();
        let iam = self.iam_token_file.is_some();
        let pool = self.pool_scram;
        std::thread::spawn(move || {
            let result = if iam || pool {
                let guard = if iam {
                    challenge::Guard::iam(tls)
                } else {
                    challenge::Guard::pool(tls)
                };
                config
                    .channel_binding(ChannelBinding::Disable)
                    .connect(guard)
            } else {
                config.channel_binding(ChannelBinding::Require).connect(tls)
            };
            let _ = send.send(result);
        });
        recv.recv_timeout(TIMEOUT)
            .context("TCP connection failed or timed out (10s)")?
            .map_err(|err| connection_error(err, iam))
    }

    pub fn connect(&self) -> Result<Client> {
        let passfile = self.validate_credentials()?;
        let port_text = env::var_os("PGPORT")
            .unwrap_or_else(|| "5432".into())
            .into_string()
            .map_err(|_| anyhow!("invalid port"))?;
        let port = port_text.parse::<u16>().context("invalid port")?;
        ensure!(port > 0, "invalid port");
        let mut config = Config::new();
        config
            .port(port)
            .connect_timeout(TIMEOUT)
            .user(&env::var("PGUSER").context("set PGUSER")?)
            .dbname(&env::var("PGDATABASE").context("set PGDATABASE")?)
            .notice_callback(|_| {});
        if !self.pool_scram {
            config.options("-c search_path=pg_catalog");
        }
        let mut client = if self.tcp {
            self.connect_tcp(config, &port_text, passfile.as_deref())?
        } else {
            let socket = PathBuf::from(
                env::var_os("PGHOST").context("set PGHOST to a trusted socket directory")?,
            );
            ensure!(
                socket.is_absolute(),
                "PGHOST must be an absolute Unix socket directory"
            );
            config.host_path(socket).connect(NoTls)?
        };
        // PgBouncer can reject startup options. Pin the session before any queries.
        if self.pool_scram {
            client.batch_execute("SET search_path = pg_catalog")?;
        }
        ensure!(
            client
                .query_one("SHOW server_encoding", &[])?
                .get::<_, String>(0)
                == "UTF8",
            "UTF8 database required"
        );
        if let Some(zone) = &self.timezone {
            timezone::apply(&mut client, zone)?;
        }
        Ok(client)
    }
}
