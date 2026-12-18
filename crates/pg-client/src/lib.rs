//! Shared PostgreSQL connection and TLS helpers for `pg-plansight`.
//!
//! Uses `tokio-postgres` + `tokio-postgres-rustls` with the `ring` crypto
//! provider so static musl binaries link without `libssl`.

use anyhow::{Context, Result};
use std::sync::Arc;
use tokio_postgres::Client;
use tracing::warn;

pub use tokio_postgres;

/// Connect to PostgreSQL using `dsn`.
///
/// Honors `sslmode=disable` and Unix domain sockets via `NoTls`; all other TCP
/// connections use `rustls` with system root certificates (under
/// `sslmode=prefer`, `tokio-postgres` falls back to plaintext only when the
/// server explicitly replies `'N'` to `SSLRequest`).
pub async fn connect(dsn: &str) -> Result<Client> {
    let config = connection_config(dsn)?;
    if socket_only(&config) || config.get_ssl_mode() == tokio_postgres::config::SslMode::Disable {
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
        .connect(tls_connector()?)
        .await
        .context("cannot connect to PostgreSQL")?;
    tokio::spawn(async move { report_connection_end(connection.await) });
    Ok(client)
}

/// Parse a libpq/URI PostgreSQL DSN into a [`tokio_postgres::Config`].
pub fn connection_config(dsn: &str) -> Result<tokio_postgres::Config> {
    dsn.parse().context("invalid PostgreSQL DSN")
}

/// Return `true` when every configured host is a Unix domain socket path.
pub fn socket_only(config: &tokio_postgres::Config) -> bool {
    use tokio_postgres::config::Host;
    !config.get_hosts().is_empty()
        && config
            .get_hosts()
            .iter()
            .all(|host| matches!(host, Host::Unix(_)))
}

/// Build a `rustls` TLS connector backed by system root certificates.
pub fn tls_connector() -> Result<tokio_postgres_rustls::MakeRustlsConnect> {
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
}
