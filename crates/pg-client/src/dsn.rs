//! The libpq connection options that `tokio-postgres` does not parse.
//!
//! `tokio-postgres` rejects a DSN with `sslrootcert`, or with
//! `sslmode=verify-ca` / `verify-full`. [`extract`] takes these out of the DSN
//! before it is parsed. The scanners follow the grammar of the
//! `tokio-postgres` parsers. Text they cannot read stays as it is, so that
//! `tokio-postgres` reports the error.

use percent_encoding::percent_decode_str;
use std::borrow::Cow;

/// A DSN that `tokio-postgres` can parse, and what was taken out of it.
#[derive(PartialEq, Eq)]
pub(crate) struct Extracted {
    pub dsn: String,
    /// `sslrootcert`; the last one wins, as in libpq.
    pub ssl_root_cert: Option<String>,
    /// `sslmode` as written in the DSN; the last one wins.
    pub ssl_mode: Option<String>,
}

pub(crate) fn extract(dsn: &str) -> Extracted {
    if ["postgres://", "postgresql://"]
        .iter()
        .any(|scheme| dsn.starts_with(scheme))
    {
        extract_uri(dsn)
    } else {
        extract_key_value(dsn)
    }
}

/// `verify-ca` and `verify-full` both become `require`, which already verifies
/// the certificate chain and the host name in this client.
fn is_verify_mode(value: &str) -> bool {
    matches!(value, "verify-ca" | "verify-full")
}

fn extract_uri(dsn: &str) -> Extracted {
    // The credentials end at the first '@' and may contain a '?'.
    let after_credentials = dsn.find('@').map_or(0, |at| at + 1);
    let Some(question_mark) = dsn[after_credentials..].find('?') else {
        return Extracted {
            dsn: dsn.to_string(),
            ssl_root_cert: None,
            ssl_mode: None,
        };
    };
    let (base, query) = dsn.split_at(after_credentials + question_mark);

    let mut ssl_root_cert = None;
    let mut ssl_mode = None;
    let mut kept: Vec<Cow<'_, str>> = Vec::new();
    for parameter in query[1..].split('&') {
        let (key, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        let key = percent_decode_str(key).decode_utf8_lossy();
        let value = percent_decode_str(value).decode_utf8_lossy();
        match key.as_ref() {
            "sslrootcert" => ssl_root_cert = Some(value.into_owned()),
            "sslmode" => {
                kept.push(if is_verify_mode(&value) {
                    "sslmode=require".into()
                } else {
                    parameter.into()
                });
                ssl_mode = Some(value.into_owned());
            }
            _ => kept.push(parameter.into()),
        }
    }

    let dsn = if kept.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    Extracted {
        dsn,
        ssl_root_cert,
        ssl_mode,
    }
}

fn extract_key_value(dsn: &str) -> Extracted {
    let mut ssl_root_cert = None;
    let mut ssl_mode = None;
    let mut kept = String::with_capacity(dsn.len());
    let mut rest = dsn;
    while let Some((key, value, tail)) = next_key_value(rest) {
        let source = &rest[..rest.len() - tail.len()];
        match key {
            "sslrootcert" => ssl_root_cert = Some(value),
            "sslmode" => {
                kept.push_str(if is_verify_mode(&value) {
                    " sslmode=require"
                } else {
                    source
                });
                ssl_mode = Some(value);
            }
            _ => kept.push_str(source),
        }
        rest = tail;
    }
    kept.push_str(rest);
    Extracted {
        dsn: kept,
        ssl_root_cert,
        ssl_mode,
    }
}

/// Read one `key = value` pair: `(key, unescaped value, remaining text)`.
/// `None` at the end of the text or at a syntax error.
fn next_key_value(text: &str) -> Option<(&str, String, &str)> {
    let start = text.trim_start();
    let key_len = start.find(|c: char| c.is_whitespace() || c == '=')?;
    let (key, after_key) = start.split_at(key_len);
    let after_equals = after_key.trim_start().strip_prefix('=')?.trim_start();

    let (quoted, body) = match after_equals.strip_prefix('\'') {
        Some(body) => (true, body),
        None => (false, after_equals),
    };
    let mut value = String::new();
    let mut chars = body.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => value.extend(chars.next().map(|(_, escaped)| escaped)),
            '\'' if quoted => return Some((key, value, &body[at + 1..])),
            c if !quoted && c.is_whitespace() => return Some((key, value, &body[at..])),
            c => value.push(c),
        }
    }
    (!quoted && !value.is_empty()).then_some((key, value, ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(dsn: &str, expected_dsn: &str, expected_cert: Option<&str>) {
        let extracted = extract(dsn);
        assert_eq!(extracted.dsn, expected_dsn, "for {dsn}");
        assert_eq!(
            extracted.ssl_root_cert.as_deref(),
            expected_cert,
            "for {dsn}"
        );
    }

    #[test]
    fn a_dsn_without_the_options_is_unchanged() {
        for dsn in [
            "",
            "host=db user=monitor sslmode=require",
            "host = db  password = 'a b\\'c' ",
            "postgres://monitor@db/app",
            "postgres://monitor:p?w@db/app?sslmode=prefer&connect_timeout=5",
        ] {
            check(dsn, dsn, None);
        }
    }

    #[test]
    fn key_value_options_are_taken_out() {
        check(
            "host=db sslrootcert=/etc/ca.pem sslmode=verify-full user=m",
            "host=db sslmode=require user=m",
            Some("/etc/ca.pem"),
        );
        check(
            "sslrootcert = '/etc/my \\'ca\\'.pem' host=db",
            " host=db",
            Some("/etc/my 'ca'.pem"),
        );
    }

    /// The option name inside another value is not an option.
    #[test]
    fn key_value_values_are_not_searched() {
        let dsn = "host=db password='x sslrootcert=/no sslmode=verify-ca'";
        check(dsn, dsn, None);
    }

    #[test]
    fn uri_options_are_taken_out() {
        check(
            "postgresql://m:p?sslrootcert=x@db/app?sslrootcert=%2Fetc%2Fmy%20ca.pem&sslmode=verify-ca&connect_timeout=5",
            "postgresql://m:p?sslrootcert=x@db/app?sslmode=require&connect_timeout=5",
            Some("/etc/my ca.pem"),
        );
        check(
            "postgres://db/app?sslrootcert=/ca.pem",
            "postgres://db/app",
            Some("/ca.pem"),
        );
    }

    #[test]
    fn a_syntax_error_is_left_for_tokio_postgres() {
        for dsn in ["host=db password='open", "host=db user"] {
            let extracted = extract(dsn);
            assert!(
                extracted.dsn.parse::<tokio_postgres::Config>().is_err(),
                "{dsn}"
            );
        }
    }
}
