//! Shared PostgreSQL connection and TLS helpers for `pg-plansight`.
//!
//! Uses `tokio-postgres` + `tokio-postgres-rustls` with the `ring` crypto
//! provider so static musl binaries link without `libssl`.

mod dsn;

use anyhow::{Context, Result};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_postgres::Client;
use tokio_postgres::config::{Host, SslMode};
use tracing::warn;

pub use tokio_postgres;

/// Connect to PostgreSQL using `dsn`.
///
/// Honors `sslmode=disable` and Unix domain sockets via `NoTls`; all other TCP
/// connections use `rustls` (under `sslmode=prefer`, `tokio-postgres` falls back
/// to plaintext only when the server explicitly replies `'N'` to `SSLRequest`).
/// Certificates are verified against the `sslrootcert` file of the DSN, or
/// against the system roots.
///
/// If the DSN has no password, then `PGPASSWORD` is used. Logs
/// [`plaintext_warning`] when it applies.
pub async fn connect(dsn: &str) -> Result<Client> {
    let mut config = connection_config(dsn)?;
    apply_password(&mut config, std::env::var("PGPASSWORD").ok());
    if let Some(message) = plaintext_warning(&config) {
        warn!("{message}");
    }

    if socket_only(&config) || config.get_ssl_mode() == SslMode::Disable {
        // tokio-postgres builds the TLS connector for every host before it looks
        // at sslmode, and rustls rejects the empty server name of a socket.
        let (client, connection) = config
            .connect(tokio_postgres::NoTls)
            .await
            .context("cannot connect to PostgreSQL")?;
        tokio::spawn(async move { report_connection_end(connection.await) });
        return Ok(client);
    }

    let (client, connection) = config
        .connect(tls_connector(ssl_root_cert(dsn).as_deref())?)
        .await
        .context("cannot connect to PostgreSQL")?;
    tokio::spawn(async move { report_connection_end(connection.await) });
    Ok(client)
}

/// Parse a libpq/URI PostgreSQL DSN into a [`tokio_postgres::Config`].
///
/// Also accepts `sslrootcert` (see [`ssl_root_cert`]) and
/// `sslmode=verify-ca` / `verify-full`. Both modes mean `require` here, because
/// `require` already verifies the certificate and the host name.
/// `sslrootcert=system` makes `require` the default and refuses a weaker mode.
pub fn connection_config(dsn: &str) -> Result<tokio_postgres::Config> {
    let extracted = dsn::extract(dsn);
    let mut config: tokio_postgres::Config =
        extracted.dsn.parse().context("invalid PostgreSQL DSN")?;
    if extracted.ssl_root_cert.as_deref() == Some("system") {
        // libpq accepts only verify-full here, and makes it the default. In this
        // client `require` does the same checks, so `require` is accepted too.
        match extracted.ssl_mode.as_deref() {
            None => {
                config.ssl_mode(SslMode::Require);
            }
            Some("require" | "verify-ca" | "verify-full") => {}
            Some(weak) => anyhow::bail!(
                "invalid PostgreSQL DSN: sslrootcert=system needs sslmode=require, not {weak}"
            ),
        }
    }
    Ok(config)
}

/// The CA file named by `sslrootcert` in `dsn`.
///
/// `None` means the system roots: the option is missing, empty, or `system`.
pub fn ssl_root_cert(dsn: &str) -> Option<PathBuf> {
    dsn::extract(dsn)
        .ssl_root_cert
        .filter(|path| !path.is_empty() && path != "system")
        .map(PathBuf::from)
}

/// Use `password` (from `PGPASSWORD`) when the DSN has none. As in libpq, an
/// empty variable counts as not set.
fn apply_password(config: &mut tokio_postgres::Config, password: Option<String>) {
    if config.get_password().is_none()
        && let Some(password) = password.filter(|p| !p.is_empty())
    {
        config.password(password);
    }
}

/// A warning for a connection that can send the password and query data
/// unencrypted over a network: TCP to a host that is not loopback, with
/// `sslmode=disable` or `sslmode=prefer` (the default).
pub fn plaintext_warning(config: &tokio_postgres::Config) -> Option<String> {
    let reason = match config.get_ssl_mode() {
        SslMode::Disable => "sslmode=disable turns TLS off",
        SslMode::Prefer => {
            "sslmode=prefer (the default) continues without TLS if the server, or an \
             attacker on the network path, refuses TLS"
        }
        _ => return None,
    };
    let host = remote_host(config)?;
    Some(format!(
        "The connection to {host} can be unencrypted: {reason}. The password and the \
         query data can then be read on the network. Set sslmode=require in the DSN, and \
         sslrootcert=<CA file> if the server uses a private CA."
    ))
}

/// The first configured host that is reached over a network.
fn remote_host(config: &tokio_postgres::Config) -> Option<String> {
    // `hostaddr` is the address that is used when both are set.
    if !config.get_hostaddrs().is_empty() {
        return config
            .get_hostaddrs()
            .iter()
            .find(|addr| !addr.is_loopback())
            .map(ToString::to_string);
    }
    config.get_hosts().iter().find_map(|host| match host {
        Host::Tcp(name) => {
            let loopback = name.eq_ignore_ascii_case("localhost")
                || name
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|addr| addr.is_loopback());
            (!loopback).then(|| name.clone())
        }
        #[cfg(unix)]
        Host::Unix(_) => None,
    })
}

/// Return `true` when every configured host is a Unix domain socket path.
pub fn socket_only(config: &tokio_postgres::Config) -> bool {
    !config.get_hosts().is_empty()
        && config
            .get_hosts()
            .iter()
            .all(|host| matches!(host, Host::Unix(_)))
}

/// Read the PEM certificates in `path`, the only roots to trust.
fn load_root_cert_file(path: &Path) -> Result<rustls::RootCertStore> {
    let context = || format!("cannot read the sslrootcert file {}", path.display());
    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_file_iter(path).with_context(context)? {
        roots
            .add(certificate.with_context(context)?)
            .with_context(context)?;
    }
    if roots.is_empty() {
        anyhow::bail!(
            "the sslrootcert file {} has no PEM certificate",
            path.display()
        );
    }
    Ok(roots)
}

fn load_system_roots() -> Result<rustls::RootCertStore> {
    let native = rustls_native_certs::load_native_certs();
    let mut roots = rustls::RootCertStore::empty();
    for certificate in native.certs {
        // A malformed system certificate must not stop the connection.
        let _ = roots.add(certificate);
    }
    if roots.is_empty() && !native.errors.is_empty() {
        let msgs: Vec<String> = native.errors.iter().map(|e| e.to_string()).collect();
        anyhow::bail!(
            "failed to load system root certificates for TLS: {}",
            msgs.join("; ")
        );
    } else if !native.errors.is_empty() {
        warn!(
            count = native.errors.len(),
            "Some system root certificates could not be loaded; continuing with {} loaded roots",
            roots.len()
        );
    }
    Ok(roots)
}

/// Build a `rustls` TLS connector that trusts the certificates in the
/// `root_cert` file, or the system roots when it is `None`.
pub fn tls_connector(root_cert: Option<&Path>) -> Result<tokio_postgres_rustls::MakeRustlsConnect> {
    let roots = match root_cert {
        Some(path) => load_root_cert_file(path)?,
        None => load_system_roots()?,
    };
    // rustls 0.23.48 deprecates the ring provider because ring has no
    // post-quantum key exchange. We keep ring on purpose (see the rustls entry
    // in crates/exporter/Cargo.toml). Moving to aws-lc-rs is a separate change.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .context("selecting TLS protocol versions")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(tls))
}

fn report_connection_end(result: Result<(), tokio_postgres::Error>) {
    if let Err(e) = result {
        warn!("PostgreSQL connection ended: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_only_recognizes_unix_paths() {
        let cfg = connection_config("host=/var/run/postgresql dbname=postgres").unwrap();
        assert!(socket_only(&cfg));

        let tcp = connection_config("host=127.0.0.1 dbname=postgres").unwrap();
        assert!(!socket_only(&tcp));
    }

    #[test]
    fn verify_modes_and_sslrootcert_are_accepted() {
        for dsn in [
            "host=db sslmode=verify-full sslrootcert=/etc/ca.pem",
            "postgres://db/app?sslmode=verify-ca&sslrootcert=/etc/ca.pem",
        ] {
            assert_eq!(
                connection_config(dsn).unwrap().get_ssl_mode(),
                SslMode::Require
            );
            assert_eq!(ssl_root_cert(dsn), Some(PathBuf::from("/etc/ca.pem")));
        }
        assert_eq!(ssl_root_cert("host=db sslrootcert=system"), None);
        assert_eq!(ssl_root_cert("host=db"), None);
    }

    #[test]
    fn sslrootcert_system_requires_tls() {
        for dsn in [
            "host=db sslrootcert=system",
            "postgres://db/app?sslrootcert=system&sslmode=verify-full",
        ] {
            let config = connection_config(dsn).unwrap();
            assert_eq!(config.get_ssl_mode(), SslMode::Require, "{dsn}");
        }
        for mode in ["prefer", "disable"] {
            let dsn = format!("host=db sslmode={mode} sslrootcert=system");
            let err = connection_config(&dsn).unwrap_err().to_string();
            assert!(err.contains(mode), "{err}");
        }
        let file = connection_config("host=db sslrootcert=/etc/ca.pem").unwrap();
        assert_eq!(file.get_ssl_mode(), SslMode::Prefer);
    }

    #[test]
    fn the_environment_password_does_not_replace_the_dsn_password() {
        let password = |dsn: &str, env: Option<&str>| {
            let mut config = connection_config(dsn).unwrap();
            apply_password(&mut config, env.map(str::to_string));
            config.get_password().map(<[u8]>::to_vec)
        };
        assert_eq!(password("host=db", Some("env")), Some(b"env".to_vec()));
        assert_eq!(
            password("host=db password=dsn", Some("env")),
            Some(b"dsn".to_vec())
        );
        assert_eq!(password("host=db", Some("")), None);
        assert_eq!(password("host=db", None), None);
    }

    #[test]
    fn plaintext_warning_only_for_remote_hosts_without_required_tls() {
        let warns = |dsn: &str| plaintext_warning(&connection_config(dsn).unwrap()).is_some();
        for dsn in [
            "host=db.example",
            "host=db.example sslmode=disable",
            "host=localhost,db.example",
            "host=localhost hostaddr=192.0.2.1",
            "postgres://monitor@192.0.2.1/app?sslmode=prefer",
        ] {
            assert!(warns(dsn), "{dsn}");
        }
        for dsn in [
            "host=db.example sslmode=require",
            "host=localhost",
            "host=127.0.0.1 sslmode=disable",
            "postgres://monitor@[::1]/app",
            "host=/var/run/postgresql",
        ] {
            assert!(!warns(dsn), "{dsn}");
        }
    }

    #[test]
    fn root_cert_file_errors_name_the_file() {
        let ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ca.pem");
        assert_eq!(load_root_cert_file(&ca).unwrap().len(), 1);

        let missing = load_root_cert_file(Path::new("/nonexistent/ca.pem")).unwrap_err();
        assert!(format!("{missing:#}").contains("/nonexistent/ca.pem"));

        let not_pem = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let empty = load_root_cert_file(&not_pem).unwrap_err();
        assert!(empty.to_string().contains("no PEM certificate"), "{empty}");
    }
}
