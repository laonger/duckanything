//! S3-compatible object storage configuration (`DUCKANYTHING_S3_*`).
//!
//! DuckDB's bundled `httpfs` extension reads `s3://`, `http://` and
//! `https://` paths. Credentials and endpoint settings are passed to DuckDB
//! through `SET s3_*` statements; when none of the variables are set, no
//! statements are executed and the engine behaves exactly like a local-only
//! instance.

#![allow(dead_code)]

use std::env;

use duckdb::Connection;

use crate::core::engine::sql_string_literal;
use crate::core::error::DuckAnythingError;

pub const ENV_S3_ENDPOINT: &str = "DUCKANYTHING_S3_ENDPOINT";
pub const ENV_S3_ACCESS_KEY_ID: &str = "DUCKANYTHING_S3_ACCESS_KEY_ID";
pub const ENV_S3_SECRET_ACCESS_KEY: &str = "DUCKANYTHING_S3_SECRET_ACCESS_KEY";
pub const ENV_S3_REGION: &str = "DUCKANYTHING_S3_REGION";
pub const ENV_S3_USE_SSL: &str = "DUCKANYTHING_S3_USE_SSL";
pub const ENV_S3_URL_STYLE: &str = "DUCKANYTHING_S3_URL_STYLE";

pub const DEFAULT_S3_REGION: &str = "us-east-1";
pub const DEFAULT_S3_USE_SSL: bool = true;
pub const DEFAULT_S3_URL_STYLE: &str = "path";

/// S3 connection settings read from the environment.
///
/// Every field is `Option`: `None` means the corresponding variable was not
/// set (or was blank). The `*_or_default` accessors expose the effective value
/// used when *any* S3 variable is configured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct S3Config {
    pub endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub region: Option<String>,
    pub use_ssl: Option<bool>,
    pub url_style: Option<String>,
}

impl S3Config {
    /// Reads the `DUCKANYTHING_S3_*` variables. Blank values are treated as
    /// unset; an invalid boolean for `DUCKANYTHING_S3_USE_SSL` is a `Config`
    /// error.
    pub fn from_env() -> Result<Self, DuckAnythingError> {
        Self::from_lookup(|name| env::var(name).ok())
    }

    /// Parses settings through `lookup` (injectable for tests).
    pub fn from_lookup<F>(lookup: F) -> Result<Self, DuckAnythingError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let read = |name: &str| lookup(name).filter(|v| !v.trim().is_empty());
        let use_ssl = match read(ENV_S3_USE_SSL) {
            Some(raw) => Some(parse_bool(ENV_S3_USE_SSL, &raw)?),
            None => None,
        };
        Ok(Self {
            endpoint: read(ENV_S3_ENDPOINT),
            access_key_id: read(ENV_S3_ACCESS_KEY_ID),
            secret_access_key: read(ENV_S3_SECRET_ACCESS_KEY),
            region: read(ENV_S3_REGION),
            use_ssl,
            url_style: read(ENV_S3_URL_STYLE),
        })
    }

    /// True when at least one S3 environment variable was set.
    pub fn is_configured(&self) -> bool {
        self.endpoint.is_some()
            || self.access_key_id.is_some()
            || self.secret_access_key.is_some()
            || self.region.is_some()
            || self.use_ssl.is_some()
            || self.url_style.is_some()
    }

    pub fn region_or_default(&self) -> &str {
        self.region.as_deref().unwrap_or(DEFAULT_S3_REGION)
    }

    pub fn use_ssl_or_default(&self) -> bool {
        self.use_ssl.unwrap_or(DEFAULT_S3_USE_SSL)
    }

    pub fn url_style_or_default(&self) -> &str {
        self.url_style.as_deref().unwrap_or(DEFAULT_S3_URL_STYLE)
    }

    /// DuckDB `SET` statements for this configuration.
    ///
    /// Nothing is emitted when no variable is set. Otherwise every effective
    /// value is set, falling back to the documented defaults for variables
    /// that were omitted, so e.g. setting only the endpoint still selects
    /// path-style access for MinIO.
    pub fn set_statements(&self) -> Vec<String> {
        if !self.is_configured() {
            return Vec::new();
        }
        let mut stmts = Vec::new();
        if let Some(v) = &self.endpoint {
            stmts.push(format!("SET s3_endpoint = {}", sql_string_literal(v)));
        }
        if let Some(v) = &self.access_key_id {
            stmts.push(format!("SET s3_access_key_id = {}", sql_string_literal(v)));
        }
        if let Some(v) = &self.secret_access_key {
            stmts.push(format!(
                "SET s3_secret_access_key = {}",
                sql_string_literal(v)
            ));
        }
        stmts.push(format!(
            "SET s3_region = {}",
            sql_string_literal(self.region_or_default())
        ));
        stmts.push(format!(
            "SET s3_use_ssl = {}",
            if self.use_ssl_or_default() {
                "true"
            } else {
                "false"
            }
        ));
        stmts.push(format!(
            "SET s3_url_style = {}",
            sql_string_literal(self.url_style_or_default())
        ));
        stmts
    }

    /// Applies the settings to a fresh DuckDB connection.
    pub fn apply(&self, conn: &Connection) -> Result<(), DuckAnythingError> {
        let stmts = self.set_statements();
        if stmts.is_empty() {
            return Ok(());
        }
        conn.execute_batch(&stmts.join("; "))?;
        Ok(())
    }
}

/// Loads DuckDB's `httpfs` extension (needed for `s3://` / `http(s)://` paths).
///
/// Called lazily on the first remote mount so a local-only engine never
/// touches the network. `INSTALL` downloads the signed extension binary once
/// (requires network access); afterwards it is served from the local DuckDB
/// extension cache (`~/.duckdb/extensions/`) and `LOAD` works offline.
pub fn ensure_httpfs(conn: &Connection) -> Result<(), DuckAnythingError> {
    match conn.execute_batch("INSTALL httpfs; LOAD httpfs;") {
        Ok(()) => Ok(()),
        Err(e) => Err(DuckAnythingError::Config(format!(
            "failed to load the httpfs extension (required for remote paths, \
             and the first install needs network access): {e}"
        ))),
    }
}

fn parse_bool(name: &str, raw: &str) -> Result<bool, DuckAnythingError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(DuckAnythingError::Config(format!(
            "{name}='{raw}' is not a valid boolean (expected true/false)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| {
            owned
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn unset_produces_no_statements() {
        let cfg = S3Config::from_lookup(lookup(&[])).unwrap();
        assert!(!cfg.is_configured());
        assert!(cfg.set_statements().is_empty());
    }

    #[test]
    fn defaults_are_applied_when_any_var_is_set() {
        let cfg = S3Config::from_lookup(lookup(&[(ENV_S3_ENDPOINT, "127.0.0.1:9000")])).unwrap();
        assert_eq!(cfg.region_or_default(), "us-east-1");
        assert!(cfg.use_ssl_or_default());
        assert_eq!(cfg.url_style_or_default(), "path");
        let stmts = cfg.set_statements().join("; ");
        assert!(stmts.contains("s3_endpoint = '127.0.0.1:9000'"));
        assert!(stmts.contains("s3_region = 'us-east-1'"));
        assert!(stmts.contains("s3_use_ssl = true"));
        assert!(stmts.contains("s3_url_style = 'path'"));
    }

    #[test]
    fn explicit_values_and_escaping() {
        let cfg = S3Config::from_lookup(lookup(&[
            (ENV_S3_ACCESS_KEY_ID, "minioadmin"),
            (ENV_S3_SECRET_ACCESS_KEY, "it's-secret"),
            (ENV_S3_REGION, "cn-north-1"),
            (ENV_S3_USE_SSL, "FALSE"),
            (ENV_S3_URL_STYLE, "vhost"),
        ]))
        .unwrap();
        assert!(!cfg.use_ssl_or_default());
        let stmts = cfg.set_statements().join("; ");
        assert!(stmts.contains("s3_secret_access_key = 'it''s-secret'"));
        assert!(stmts.contains("s3_region = 'cn-north-1'"));
        assert!(stmts.contains("s3_use_ssl = false"));
        assert!(stmts.contains("s3_url_style = 'vhost'"));
    }

    #[test]
    fn invalid_boolean_is_a_config_error() {
        let err = S3Config::from_lookup(lookup(&[(ENV_S3_USE_SSL, "sometimes")])).unwrap_err();
        assert!(matches!(err, DuckAnythingError::Config(_)), "{err:?}");
        assert!(err.to_string().contains(ENV_S3_USE_SSL));
    }

    #[test]
    fn blank_values_are_treated_as_unset() {
        let cfg = S3Config::from_lookup(lookup(&[
            (ENV_S3_ENDPOINT, "   "),
            (ENV_S3_USE_SSL, ""),
        ]))
        .unwrap();
        assert!(!cfg.is_configured());
        assert!(cfg.set_statements().is_empty());
    }
}
