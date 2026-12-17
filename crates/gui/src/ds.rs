//! GUI-side persistence of mounted data sources and S3 connection settings.
//!
//! Stored in `~/.config/duckanything/data_sources.toml` (fixed path, same on
//! every platform). The base directory is injectable so tests can use a
//! temporary directory instead of the real home directory.

use std::fs;
use std::path::{Path, PathBuf};

use duckanything_core::s3::S3Config;
use serde::{Deserialize, Serialize};

/// One mounted data source, in the order it was added. Order must be stable
/// because auto-derived view names (`view_<N>`) depend on mount order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountRecord {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

/// S3/MinIO connection settings (`[s3]` section). Absent section = no remote
/// configuration (local-only / environment-variable fallback).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct S3Section {
    /// Display name shown in the GUI "Datasets" sidebar (falls back to "S3").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_access_key: Option<String>,
    /// Optional; empty means "do not set a region".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_ssl: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_style: Option<String>,
}

/// MCP server settings (`[mcp]` section). Missing keys fall back to the
/// same defaults as the CLI `serve` command (`127.0.0.1:8080`, log `warn`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSection {
    #[serde(default = "default_mcp_host")]
    pub host: String,
    #[serde(default = "default_mcp_port")]
    pub port: u16,
    #[serde(default = "default_mcp_log_level")]
    pub log_level: String,
}

fn default_mcp_host() -> String {
    "127.0.0.1".to_string()
}

fn default_mcp_port() -> u16 {
    8080
}

fn default_mcp_log_level() -> String {
    "warn".to_string()
}

impl Default for McpSection {
    fn default() -> Self {
        Self {
            host: default_mcp_host(),
            port: default_mcp_port(),
            log_level: default_mcp_log_level(),
        }
    }
}

/// Root of `data_sources.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DataSourcesConfig {
    #[serde(default)]
    pub mounts: Vec<MountRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s3: Option<S3Section>,
    #[serde(default)]
    pub sidebar_collapsed: bool,
    #[serde(default)]
    pub mcp: McpSection,
}

/// The fixed file name used for GUI-side persistence.
const FILE_NAME: &str = "data_sources.toml";

/// Full path of the config file under `base` (e.g. `~/.config/duckanything`).
pub fn config_path(base: &Path) -> PathBuf {
    base.join(FILE_NAME)
}

impl DataSourcesConfig {
    /// Loads the config from `base/data_sources.toml`. A missing file yields
    /// the default (empty) config; a malformed file is an error.
    pub fn load_from(base: &Path) -> Result<Self, std::io::Error> {
        let path = config_path(base);
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)?;
        toml::from_str(&text)
            .map_err(|e| std::io::Error::other(format!("parsing {}: {e}", path.display())))
    }

    /// Writes the config to `base/data_sources.toml`, creating the directory
    /// if needed. Called immediately after every successful add/edit/remove.
    pub fn save_to(&self, base: &Path) -> Result<(), std::io::Error> {
        fs::create_dir_all(base)?;
        let text = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::other(format!("serializing config: {e}")))?;
        fs::write(config_path(base), text)
    }
}

/// Converts the stored TOML section into the engine-level `S3Config`.
/// An empty/absent endpoint means "no remote configuration" → `None`.
pub fn s3_section_to_config(section: &S3Section) -> Option<S3Config> {
    let endpoint = section
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    endpoint?;
    Some(S3Config {
        endpoint: Some(endpoint.unwrap_or_default().to_string()),
        access_key_id: section.access_key_id.clone(),
        secret_access_key: section.secret_access_key.clone(),
        region: section.region.clone(),
        use_ssl: section.use_ssl,
        url_style: section.url_style.clone(),
    })
}

/// Converts the engine-level `S3Config` back into a TOML section (for
/// pre-filling the S3 tab of the add dialog).
pub fn s3_config_to_section(config: &S3Config) -> S3Section {
    S3Section {
        alias: None,
        endpoint: config.endpoint.clone(),
        access_key_id: config.access_key_id.clone(),
        secret_access_key: config.secret_access_key.clone(),
        region: config.region.clone(),
        use_ssl: config.use_ssl,
        url_style: config.url_style.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    /// Test 7: `[[mounts]]` path+alias round-trip with order preserved.
    #[test]
    fn mounts_persist_round_trip() {
        let (_dir, base) = base();
        let cfg = DataSourcesConfig {
            mounts: vec![
                MountRecord {
                    path: "/tmp/sales.csv".into(),
                    alias: Some("sales".into()),
                },
                MountRecord {
                    path: "s3://bucket/orders.parquet".into(),
                    alias: None,
                },
                MountRecord {
                    path: "/tmp/shop.sqlite".into(),
                    alias: Some("shop".into()),
                },
            ],
            s3: None,
            sidebar_collapsed: false,
            ..Default::default()
        };
        cfg.save_to(&base).unwrap();
        let loaded = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(loaded, cfg);
        // Order must be preserved (view_<N> derivation depends on it).
        assert_eq!(loaded.mounts[0].alias.as_deref(), Some("sales"));
        assert_eq!(loaded.mounts[1].alias, None);
        assert_eq!(loaded.mounts[2].path, "/tmp/shop.sqlite");
    }

    /// Test 6: sidebar collapse state is persisted in the same file.
    #[test]
    fn sidebar_collapse_persisted() {
        let (_dir, base) = base();
        let cfg = DataSourcesConfig {
            sidebar_collapsed: true,
            ..Default::default()
        };
        cfg.save_to(&base).unwrap();
        assert!(
            DataSourcesConfig::load_from(&base)
                .unwrap()
                .sidebar_collapsed
        );
    }

    /// Test 3: form fields ↔ `Option<S3Config>`; empty endpoint → None;
    /// region optional.
    #[test]
    fn s3_form_round_trip() {
        // Empty endpoint → no remote config.
        let empty = S3Section {
            endpoint: Some("  ".into()),
            ..Default::default()
        };
        assert_eq!(s3_section_to_config(&empty), None);
        assert_eq!(s3_section_to_config(&S3Section::default()), None);

        // Full section → config with region optional.
        let full = S3Section {
            alias: Some("minio-test".into()),
            endpoint: Some("http://127.0.0.1:9000".into()),
            access_key_id: Some("minioadmin".into()),
            secret_access_key: Some("secret".into()),
            region: Some("us-east-1".into()),
            use_ssl: Some(false),
            url_style: Some("path".into()),
        };
        let cfg = s3_section_to_config(&full).unwrap();
        assert_eq!(cfg.endpoint.as_deref(), Some("http://127.0.0.1:9000"));
        // Alias is GUI-only (not part of S3Config), so the round trip drops it.
        assert_eq!(
            s3_config_to_section(&cfg),
            S3Section {
                alias: None,
                ..full.clone()
            }
        );

        // Region cleared (None) survives the round trip.
        let no_region = S3Section {
            region: None,
            ..full.clone()
        };
        let cfg = s3_section_to_config(&no_region).unwrap();
        assert_eq!(cfg.region, None);
        assert_eq!(s3_config_to_section(&cfg).region, None);
    }

    /// `[s3]` alias persists through TOML; old files without the key still load.
    #[test]
    fn s3_alias_toml_round_trip() {
        let (_dir, base) = base();
        let cfg = DataSourcesConfig {
            s3: Some(S3Section {
                alias: Some("MinIO 测试".into()),
                endpoint: Some("http://127.0.0.1:9000".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        cfg.save_to(&base).unwrap();
        assert_eq!(DataSourcesConfig::load_from(&base).unwrap(), cfg);

        fs::create_dir_all(&base).unwrap();
        fs::write(
            config_path(&base),
            "[s3]\nendpoint = \"http://127.0.0.1:9000\"\n",
        )
        .unwrap();
        let loaded = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(loaded.s3.unwrap().alias, None);
    }

    /// Missing file loads as default; malformed file is an error.
    #[test]
    fn load_missing_ok_malformed_errors() {
        let (_dir, base) = base();
        assert_eq!(
            DataSourcesConfig::load_from(&base).unwrap(),
            DataSourcesConfig::default()
        );
        fs::create_dir_all(&base).unwrap();
        fs::write(config_path(&base), "not [valid toml {{{").unwrap();
        assert!(DataSourcesConfig::load_from(&base).is_err());
    }

    /// Old config files without an `[mcp]` section (or partial keys) load
    /// the serve defaults: 127.0.0.1:8080, log level `warn`.
    #[test]
    fn mcp_section_defaults_and_round_trip() {
        let (_dir, base) = base();
        fs::create_dir_all(&base).unwrap();
        fs::write(config_path(&base), "mounts = []\n").unwrap();
        let loaded = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(loaded.mcp, McpSection::default());
        assert_eq!(loaded.mcp.host, "127.0.0.1");
        assert_eq!(loaded.mcp.port, 8080);
        assert_eq!(loaded.mcp.log_level, "warn");

        fs::write(config_path(&base), "[mcp]\nport = 9090\n").unwrap();
        let loaded = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(loaded.mcp.host, "127.0.0.1");
        assert_eq!(loaded.mcp.port, 9090);
        assert_eq!(loaded.mcp.log_level, "warn");

        let cfg = DataSourcesConfig {
            mcp: McpSection {
                host: "0.0.0.0".into(),
                port: 7000,
                log_level: "debug".into(),
            },
            ..Default::default()
        };
        cfg.save_to(&base).unwrap();
        assert_eq!(DataSourcesConfig::load_from(&base).unwrap(), cfg);
    }
}
