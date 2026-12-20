//! Persistence of mounted data sources and S3 connection settings, shared by
//! the GUI and the standalone MCP server.
//!
//! Stored in `~/.config/duckanything/data_sources.toml` (fixed path, same on
//! every platform). The base directory is injectable so tests can use a
//! temporary directory instead of the real home directory.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::engine::{Engine, MountInfo, MountOptions};
use crate::error::DuckAnythingError;
use crate::s3::S3Config;
use crate::security::Config;

/// One mounted data source, in the order it was added. Order must be stable
/// because auto-derived view names (`view_<N>`) depend on mount order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountRecord {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// Id of the S3 connection this mount belongs to (`None` for local/http
    /// mounts, and for legacy `s3://` records without a known connection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s3: Option<String>,
    /// Whether local SQLite files are mounted lazily (`sqlite_scan`). Defaults
    /// to true for legacy records and is omitted from TOML when true.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub lazy_load: bool,
}

/// Serde default for [`MountRecord::lazy_load`] (enabled by default).
fn default_true() -> bool {
    true
}

/// Serde predicate skipping `lazy_load` when it is the default `true`.
fn is_true(value: &bool) -> bool {
    *value
}

/// S3/MinIO connection settings (`[[s3_connections]]` array entry). Absent
/// list = no remote configuration (local-only / environment-variable
/// fallback).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct S3Section {
    /// Stable unique connection id used by [`MountRecord::s3`] and as the
    /// base of the DuckDB secret name. Derived from the alias / endpoint by
    /// [`DataSourcesConfig::normalize`] when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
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
    /// S3 connections (`[[s3_connections]]` sections), in sidebar order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub s3_connections: Vec<S3Section>,
    #[serde(default)]
    pub sidebar_collapsed: bool,
    #[serde(default)]
    pub mcp: McpSection,
}

/// Deserialization view that also accepts the legacy single-connection
/// `[s3]` section (migrated into `s3_connections` by [`DataSourcesConfig::load_from`]).
#[derive(Deserialize)]
struct RawConfig {
    #[serde(default)]
    mounts: Vec<MountRecord>,
    #[serde(default)]
    s3: Option<S3Section>,
    #[serde(default)]
    s3_connections: Vec<S3Section>,
    #[serde(default)]
    sidebar_collapsed: bool,
    #[serde(default)]
    mcp: McpSection,
}

impl S3Section {
    /// Trimmed non-empty connection id.
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    /// Base id used when this section has no explicit id yet: the alias, then
    /// the endpoint, then `"s3"`.
    pub fn base_id(&self) -> String {
        [self.alias.as_deref(), self.endpoint.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or("s3")
            .to_string()
    }
}

/// Whether `path` is an `s3://` object path.
pub fn is_s3_path(path: &str) -> bool {
    path.trim_start().to_ascii_lowercase().starts_with("s3://")
}

fn unique_id_from_used(used: &[String], base: &str) -> String {
    let base = base.trim();
    let base = if base.is_empty() { "s3" } else { base };
    let taken = |candidate: &str| used.iter().any(|u| u.eq_ignore_ascii_case(candidate));
    if !taken(base) {
        return base.to_string();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}_{n}");
        if !taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Generates a connection id unique (case-insensitively) among `existing`.
pub fn unique_connection_id(existing: &[S3Section], base: &str) -> String {
    let used: Vec<String> = existing
        .iter()
        .filter_map(|s| s.id().map(str::to_string))
        .collect();
    unique_id_from_used(&used, base)
}

/// The fixed file name used for persistence.
const FILE_NAME: &str = "data_sources.toml";

/// Default config directory: `~/.config/duckanything` (falls back to `.`).
pub fn config_base() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("duckanything")
}

/// Full path of the config file under `base` (e.g. `~/.config/duckanything`).
pub fn config_path(base: &Path) -> PathBuf {
    base.join(FILE_NAME)
}

impl DataSourcesConfig {
    /// Loads the config from `base/data_sources.toml`. A missing file yields
    /// the default (empty) config; a malformed file is an error.
    ///
    /// Backward compatibility: a legacy single-connection `[s3]` section is
    /// migrated into `s3_connections`, and old `s3://` mount records without
    /// an `s3` connection id are attributed to the first connection.
    pub fn load_from(base: &Path) -> Result<Self, std::io::Error> {
        let path = config_path(base);
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)?;
        let raw: RawConfig = toml::from_str(&text)
            .map_err(|e| std::io::Error::other(format!("parsing {}: {e}", path.display())))?;
        let mut cfg = DataSourcesConfig {
            mounts: raw.mounts,
            s3_connections: raw.s3_connections,
            sidebar_collapsed: raw.sidebar_collapsed,
            mcp: raw.mcp,
        };
        if cfg.s3_connections.is_empty()
            && let Some(legacy) = raw.s3
        {
            // An empty endpoint was treated as "no remote config" before
            // the multi-connection format; drop such legacy sections.
            if s3_section_to_config(&legacy).is_some() {
                cfg.s3_connections.push(legacy);
            }
        }
        cfg.normalize();
        Ok(cfg)
    }

    /// Writes the config to `base/data_sources.toml`, creating the directory
    /// if needed. Called immediately after every successful add/edit/remove.
    /// Only the multi-connection format is written (legacy `[s3]` never).
    pub fn save_to(&self, base: &Path) -> Result<(), std::io::Error> {
        let mut normalized = self.clone();
        normalized.normalize();
        fs::create_dir_all(base)?;
        let text = toml::to_string_pretty(&normalized)
            .map_err(|e| std::io::Error::other(format!("serializing config: {e}")))?;
        fs::write(config_path(base), text)
    }

    /// Normalizes the config in place:
    /// - every S3 connection gets a non-empty, unique (case-insensitive) id;
    ///   id-less sections derive it from alias / endpoint,
    /// - `s3://` mount records without an `s3` id are attributed to the first
    ///   connection (legacy single-connection behavior),
    /// - non-`s3://` mount records carry no `s3` id.
    pub fn normalize(&mut self) {
        let mut used: Vec<String> = Vec::new();
        for section in &mut self.s3_connections {
            let id = match section.id() {
                Some(existing) if !used.iter().any(|u| u.eq_ignore_ascii_case(existing)) => {
                    existing.to_string()
                }
                Some(existing) => unique_id_from_used(&used, existing),
                None => unique_id_from_used(&used, &section.base_id()),
            };
            used.push(id.clone());
            section.id = Some(id);
        }
        let first_id = self
            .s3_connections
            .first()
            .and_then(|s| s.id().map(str::to_string));
        for record in &mut self.mounts {
            if is_s3_path(&record.path) {
                if record.s3.is_none() {
                    record.s3 = first_id.clone();
                }
            } else {
                record.s3 = None;
            }
        }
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
#[cfg(test)]
pub fn s3_config_to_section(config: &S3Config) -> S3Section {
    S3Section {
        id: None,
        alias: None,
        endpoint: config.endpoint.clone(),
        access_key_id: config.access_key_id.clone(),
        secret_access_key: config.secret_access_key.clone(),
        region: config.region.clone(),
        use_ssl: config.use_ssl,
        url_style: config.url_style.clone(),
    }
}

/// Result of replaying one stored mount record against an engine.
#[derive(Debug)]
pub struct RestoreOutcome {
    pub record: MountRecord,
    pub mounted: Option<MountInfo>,
    pub error: Option<String>,
}

impl RestoreOutcome {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }
}

/// Replays all `[[mounts]]` records in order against `engine`. Records are
/// never removed on failure (§4.5: 不自动删除).
///
/// A record whose `s3` names a registered connection mounts through that
/// connection (its bucket gets a scoped secret); a missing or unregistered
/// connection falls back to `Engine::mount_file` (engine-wide default).
pub fn restore_mounts(engine: &Engine, cfg: &DataSourcesConfig) -> Vec<RestoreOutcome> {
    cfg.mounts
        .iter()
        .cloned()
        .map(|record| {
            let options = MountOptions {
                sqlite_lazy_load: record.lazy_load,
            };
            let result =
                match record.s3.as_deref().filter(|id| {
                    is_s3_path(&record.path) && engine.s3_connection_config(id).is_some()
                }) {
                    Some(conn_id) => engine.mount_s3_file_with_options(
                        Path::new(&record.path),
                        record.alias.as_deref(),
                        conn_id,
                        options,
                    ),
                    None => engine.mount_file_with_options(
                        Path::new(&record.path),
                        record.alias.as_deref(),
                        options,
                    ),
                };
            match result {
                Ok(info) => RestoreOutcome {
                    record,
                    mounted: Some(info),
                    error: None,
                },
                Err(e) => RestoreOutcome {
                    record,
                    mounted: None,
                    error: Some(e.to_string()),
                },
            }
        })
        .collect()
}

/// Builds an engine from a multi-connection config: the first configured
/// connection becomes the engine-wide default (`new_with_s3`), and every
/// configured connection is registered by id so mounts can bind buckets to
/// their own scoped secrets. Connections without an endpoint are skipped.
pub fn build_engine(
    engine_config: &Config,
    cfg: &DataSourcesConfig,
) -> Result<Engine, DuckAnythingError> {
    let connections: Vec<(String, Option<String>, S3Config)> = cfg
        .s3_connections
        .iter()
        .filter_map(|section| {
            let id = section.id()?.to_string();
            let alias = section.alias.clone();
            let config = s3_section_to_config(section)?;
            Some((id, alias, config))
        })
        .collect();
    let default = connections.first().map(|(_, _, config)| config.clone());
    let engine = Engine::new_with_s3(engine_config, default)?;
    for (id, alias, config) in connections {
        engine.register_s3_connection_with_alias(&id, alias.as_deref(), config)?;
    }
    Ok(engine)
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
                    s3: None,
                    lazy_load: true,
                },
                MountRecord {
                    path: "s3://bucket/orders.parquet".into(),
                    alias: None,
                    s3: None,
                    lazy_load: true,
                },
                MountRecord {
                    path: "/tmp/shop.sqlite".into(),
                    alias: Some("shop".into()),
                    s3: None,
                    lazy_load: true,
                },
            ],
            s3_connections: Vec::new(),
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
        // No connections configured → the s3:// mount keeps no connection id.
        assert_eq!(loaded.mounts[1].s3, None);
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
            id: None,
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

    /// `[[s3_connections]]` persists (including id + alias); multiple
    /// connections round-trip in order.
    #[test]
    fn s3_connections_toml_round_trip() {
        let (_dir, base) = base();
        let mut cfg = DataSourcesConfig {
            s3_connections: vec![
                S3Section {
                    id: Some("minio".into()),
                    alias: Some("MinIO 测试".into()),
                    endpoint: Some("http://127.0.0.1:9000".into()),
                    ..Default::default()
                },
                S3Section {
                    id: Some("aws".into()),
                    alias: Some("AWS".into()),
                    endpoint: Some("https://s3.amazonaws.com".into()),
                    region: Some("eu-west-1".into()),
                    ..Default::default()
                },
            ],
            mounts: vec![
                MountRecord {
                    path: "s3://bucket-a/sales.csv".into(),
                    alias: None,
                    s3: Some("minio".into()),
                    lazy_load: true,
                },
                MountRecord {
                    path: "s3://bucket-b/orders.parquet".into(),
                    alias: Some("orders".into()),
                    s3: Some("aws".into()),
                    lazy_load: true,
                },
            ],
            ..Default::default()
        };
        cfg.normalize();
        cfg.save_to(&base).unwrap();
        let text = fs::read_to_string(config_path(&base)).unwrap();
        assert!(text.contains("[[s3_connections]]"));
        assert!(!text.contains("[s3]"));
        let loaded = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(loaded, cfg);
        assert_eq!(loaded.s3_connections.len(), 2);
        assert_eq!(loaded.s3_connections[0].id(), Some("minio"));
        assert_eq!(loaded.s3_connections[1].id(), Some("aws"));
        assert_eq!(loaded.mounts[0].s3.as_deref(), Some("minio"));
        assert_eq!(loaded.mounts[1].s3.as_deref(), Some("aws"));
    }

    /// Legacy `[s3]` section migrates to a single `s3_connections` entry
    /// (alias preserved, id derived); legacy `s3://` mounts without `s3` are
    /// attributed to that connection. Saving writes only the new format.
    #[test]
    fn legacy_s3_section_migrates() {
        let (_dir, base) = base();
        fs::create_dir_all(&base).unwrap();
        fs::write(
            config_path(&base),
            "[[mounts]]\npath = \"s3://bucket/orders.parquet\"\n\n\
             [[mounts]]\npath = \"/tmp/local.csv\"\n\n\
             [s3]\nalias = \"MinIO 测试\"\nendpoint = \"http://127.0.0.1:9000\"\n\
             access_key_id = \"k\"\n",
        )
        .unwrap();
        let loaded = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(loaded.s3_connections.len(), 1);
        let conn = &loaded.s3_connections[0];
        assert_eq!(conn.alias.as_deref(), Some("MinIO 测试"));
        assert_eq!(conn.id(), Some("MinIO 测试"));
        assert_eq!(conn.endpoint.as_deref(), Some("http://127.0.0.1:9000"));
        // s3:// mount inherited the connection; local mount stays None.
        assert_eq!(loaded.mounts[0].s3.as_deref(), Some("MinIO 测试"));
        assert_eq!(loaded.mounts[1].s3, None);

        // Saving rewrites to the multi-connection format without `[s3]`.
        loaded.save_to(&base).unwrap();
        let text = fs::read_to_string(config_path(&base)).unwrap();
        assert!(text.contains("[[s3_connections]]"));
        assert!(!text.contains("\n[s3]"));
        assert_eq!(DataSourcesConfig::load_from(&base).unwrap(), loaded);
    }

    /// A legacy `[s3]` with a blank endpoint was "no remote config" and is
    /// dropped rather than migrated.
    #[test]
    fn legacy_empty_s3_section_is_dropped() {
        let (_dir, base) = base();
        fs::create_dir_all(&base).unwrap();
        fs::write(config_path(&base), "[s3]\nalias = \"stale\"\n").unwrap();
        let loaded = DataSourcesConfig::load_from(&base).unwrap();
        assert!(loaded.s3_connections.is_empty());
    }

    /// Connection ids are derived when missing and de-duplicated
    /// (case-insensitively) with `_2`, `_3` suffixes.
    #[test]
    fn connection_ids_are_unique() {
        let mut cfg = DataSourcesConfig {
            s3_connections: vec![
                S3Section {
                    alias: Some("MinIO".into()),
                    endpoint: Some("http://a:9000".into()),
                    ..Default::default()
                },
                S3Section {
                    alias: Some("minio".into()),
                    endpoint: Some("http://b:9000".into()),
                    ..Default::default()
                },
                S3Section {
                    alias: Some("minio".into()),
                    endpoint: Some("http://c:9000".into()),
                    ..Default::default()
                },
                S3Section {
                    endpoint: Some("http://d:9000".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        cfg.normalize();
        let ids: Vec<String> = cfg
            .s3_connections
            .iter()
            .map(|s| s.id().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["MinIO", "minio_2", "minio_3", "http://d:9000"]);
        assert_eq!(
            unique_connection_id(&cfg.s3_connections, "minio"),
            "minio_4"
        );
        assert_eq!(unique_connection_id(&cfg.s3_connections, "aws"), "aws");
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

    // T6.1 — legacy config without `lazy_load` deserializes as true.
    #[test]
    fn mount_lazy_load_defaults_true_for_legacy_config() {
        let (_dir, base) = base();
        fs::create_dir_all(&base).unwrap();
        fs::write(
            config_path(&base),
            "[[mounts]]\npath = \"/tmp/shop.sqlite\"\n",
        )
        .unwrap();
        let loaded = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(loaded.mounts.len(), 1);
        assert!(loaded.mounts[0].lazy_load);
    }

    // T6.2 — default true is omitted from the serialized TOML.
    #[test]
    fn mount_lazy_load_true_is_not_serialized() {
        let (_dir, base) = base();
        let cfg = DataSourcesConfig {
            mounts: vec![MountRecord {
                path: "/tmp/shop.sqlite".into(),
                alias: None,
                s3: None,
                lazy_load: true,
            }],
            ..Default::default()
        };
        cfg.save_to(&base).unwrap();
        let text = fs::read_to_string(config_path(&base)).unwrap();
        assert!(!text.contains("lazy_load"), "{text}");
    }

    // T6.3 — explicit false is written to TOML and round-trips.
    #[test]
    fn mount_lazy_load_false_is_serialized_and_round_trips() {
        let (_dir, base) = base();
        let cfg = DataSourcesConfig {
            mounts: vec![MountRecord {
                path: "/tmp/shop.sqlite".into(),
                alias: Some("shop".into()),
                s3: None,
                lazy_load: false,
            }],
            ..Default::default()
        };
        cfg.save_to(&base).unwrap();
        let text = fs::read_to_string(config_path(&base)).unwrap();
        assert!(text.contains("lazy_load = false"), "{text}");
        let loaded = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(loaded, cfg);
        assert!(!loaded.mounts[0].lazy_load);
    }
}
