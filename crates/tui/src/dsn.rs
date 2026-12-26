//! Connection string sources that do not show a password in the process list.

use anyhow::{Result, bail};

pub const DSN_ENV: &str = "PG_PLANSIGHT_DSN";

/// The connection string to use: the `--pg-dsn` value, or `PG_PLANSIGHT_DSN`
/// when the option has no value. `pg-client` reads `PGPASSWORD` itself.
pub fn resolve(argument: Option<String>) -> Result<String> {
    resolve_from(argument, std::env::var(DSN_ENV).ok())
}

fn resolve_from(argument: Option<String>, env: Option<String>) -> Result<String> {
    match argument.or(env.filter(|value| !value.is_empty())) {
        Some(dsn) => Ok(dsn),
        None => bail!("no connection string: pass --pg-dsn <DSN> or set {DSN_ENV}"),
    }
}

/// The warning for a connection that can be unencrypted. An invalid string gives
/// none, because connecting reports what is wrong with it.
pub fn plaintext_warning(dsn: &str) -> Option<String> {
    let config = pg_plansight_pg_client::connection_config(dsn).ok()?;
    pg_plansight_pg_client::plaintext_warning(&config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_argument_wins_over_the_environment() {
        let env = || Some("host=env".to_string());
        let argument = Some("host=arg".to_string());
        assert_eq!(resolve_from(argument, env()).unwrap(), "host=arg");
        assert_eq!(resolve_from(None, env()).unwrap(), "host=env");
        assert!(resolve_from(None, Some(String::new())).is_err());
        assert!(resolve_from(None, None).is_err());
    }
}
