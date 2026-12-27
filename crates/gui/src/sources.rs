//! Add / edit / remove / restore flows for mounted data sources, plus the
//! pure helpers used by the add-dialog UI (path classification, validation,
//! template SQL, S3 rebuild decision).
//!
//! Every successful mutation writes `data_sources.toml` immediately (§4.5),
//! and S3 connection changes rebuild the engine and replay all mounts.

use std::path::Path;

pub use duckanything_core::datasources::{RestoreOutcome, build_engine, restore_mounts};
use duckanything_core::engine::{Engine, MountInfo, MountOptions, MountedFile};
#[cfg(test)]
use duckanything_core::s3::S3Config;
use duckanything_core::security::Config;
use rust_i18n::t;

use crate::ds::{
    DataSourcesConfig, MountRecord, S3Section, is_s3_path, s3_section_to_config,
    unique_connection_id,
};

/// Which tab of the add dialog a path belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// Local filesystem path.
    Local,
    /// `http://` / `https://` URL (mounted directly, no S3 config needed).
    Http,
    /// `s3://` object path (requires the S3 connection settings).
    S3,
}

impl PathKind {
    /// The tab index this kind maps to in the add dialog (0 = 文件, 1 = S3).
    pub fn tab(self) -> usize {
        match self {
            PathKind::Local | PathKind::Http => 0,
            PathKind::S3 => 1,
        }
    }
}

/// Classifies a user-entered path.
pub fn classify_path(path: &str) -> PathKind {
    let lower = path.to_ascii_lowercase();
    if lower.starts_with("s3://") {
        PathKind::S3
    } else if lower.starts_with("http://") || lower.starts_with("https://") {
        PathKind::Http
    } else {
        PathKind::Local
    }
}

/// Validates the path field of the add dialog. Empty/blank paths are
/// rejected; anything else is classified so the caller can auto-switch tabs.
pub fn validate_path_field(path: &str) -> Result<PathKind, SourceError> {
    if path.trim().is_empty() {
        return Err(SourceError::Invalid(t!("sources.empty_path").to_string()));
    }
    Ok(classify_path(path))
}

/// The SQL template inserted into the editor when a view is selected.
pub fn template_sql(view: &str) -> String {
    format!("SELECT * FROM {view} LIMIT 100")
}

/// The SQL template inserted when a mounted file is selected. Multi-view
/// mounts (SQLite/DuckDB databases) expose several queryable views while
/// `view_name` is only the file stem — querying the stem fails with a
/// catalog error, so the template must target an actual view and mention
/// the rest as a comment.
pub fn template_sql_for_views(views: &[String], view_name: &str) -> String {
    match views {
        [] => template_sql(view_name),
        [only] => template_sql(only),
        [first, rest @ ..] => {
            let mut sql = t!("sources.other_views_comment", views = rest.join(", ")).to_string();
            sql.push_str(&template_sql(first));
            sql
        }
    }
}

/// Display name for a view in the table browser: strips the mount's
/// `{stem}_` prefix when present (`shop.sqlite` → `shop_items` shows as
/// `items`), keeping the full name when the view does not start with the
/// stem.
pub fn short_view_name<'a>(view: &'a str, stem: &str) -> &'a str {
    view.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('_'))
        .unwrap_or(view)
}

/// Errors surfaced by the source flows (mount failures, config I/O, form
/// validation). Displayed as notifications by the UI layer.
#[derive(Debug)]
pub enum SourceError {
    Mount(duckanything_core::error::DuckAnythingError),
    Io(std::io::Error),
    Invalid(String),
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceError::Mount(e) => write!(f, "{e}"),
            SourceError::Io(e) => write!(f, "{}", t!("sources.write_config_failed", error = e)),
            SourceError::Invalid(msg) => write!(f, "{msg}"),
        }
    }
}

impl From<std::io::Error> for SourceError {
    fn from(e: std::io::Error) -> Self {
        SourceError::Io(e)
    }
}

impl From<duckanything_core::error::DuckAnythingError> for SourceError {
    fn from(e: duckanything_core::error::DuckAnythingError) -> Self {
        SourceError::Mount(e)
    }
}

/// Finds the engine record for a stored path (matching is by file path, not
/// by derived view name, because the name depends on mount order).
pub fn find_by_path(engine: &Engine, path: &str) -> Option<MountedFile> {
    engine
        .list_views()
        .into_iter()
        .find(|m| m.file_path == *path)
}

/// Mounts `path` (with optional alias) and appends a record to the config,
/// writing the config to disk immediately. `s3_connection` names the S3
/// connection used for `s3://` paths (ignored for local/http paths); `None`
/// for an `s3://` path falls back to the engine-wide default S3 config.
pub fn add_mount(
    engine: &Engine,
    base: &Path,
    cfg: &mut DataSourcesConfig,
    path: &str,
    alias: Option<&str>,
    s3_connection: Option<&str>,
    lazy_load: bool,
) -> Result<MountInfo, SourceError> {
    validate_path_field(path)?;
    let options = MountOptions {
        sqlite_lazy_load: lazy_load,
    };
    let info = mount_with_connection(engine, path, alias, s3_connection, options)?;
    cfg.mounts.push(MountRecord {
        path: path.to_string(),
        alias: alias.map(str::to_string),
        s3: connection_for_record(path, s3_connection, None),
        lazy_load,
    });
    cfg.save_to(base)?;
    Ok(info)
}

/// Mounts `path` through the named S3 connection when `path` is an `s3://`
/// object and `s3_connection` is given; otherwise through
/// `Engine::mount_file_with_options`.
fn mount_with_connection(
    engine: &Engine,
    path: &str,
    alias: Option<&str>,
    s3_connection: Option<&str>,
    options: MountOptions,
) -> Result<MountInfo, SourceError> {
    match (is_s3_path(path), s3_connection) {
        (true, Some(conn_id)) => engine
            .mount_s3_file_with_options(Path::new(path), alias, conn_id, options)
            .map_err(SourceError::Mount),
        _ => engine
            .mount_file_with_options(Path::new(path), alias, options)
            .map_err(SourceError::Mount),
    }
}

/// The `s3` connection id stored on a mount record: `None` for non-`s3://`
/// paths; otherwise the provided id, or the previous record's id (or `None`).
fn connection_for_record(
    path: &str,
    s3_connection: Option<&str>,
    previous: Option<&str>,
) -> Option<String> {
    if !is_s3_path(path) {
        return None;
    }
    s3_connection
        .map(str::to_string)
        .or_else(|| previous.map(str::to_string))
}

/// Removes the mount whose stored path is `path`: unmounts in the engine,
/// drops the record, and writes the config.
pub fn remove_mount(
    engine: &Engine,
    base: &Path,
    cfg: &mut DataSourcesConfig,
    path: &str,
) -> Result<(), SourceError> {
    if let Some(mounted) = find_by_path(engine, path) {
        engine
            .unmount_file(&mounted.view_name)
            .map_err(SourceError::Mount)?;
    }
    let pos = cfg
        .mounts
        .iter()
        .position(|r| r.path == path)
        .ok_or_else(|| {
            SourceError::Invalid(t!("sources.source_not_found", path = path).to_string())
        })?;
    cfg.mounts.remove(pos);
    cfg.save_to(base)?;
    Ok(())
}

/// Edits a mount: unmounts the old entry (ignoring "not mounted" — the old
/// mount may have failed at startup restore), mounts the new path, replaces
/// the record in place, and writes the config. `s3_connection` selects the
/// S3 connection for `s3://` paths (`None` keeps the old record's connection).
#[allow(clippy::too_many_arguments)]
pub fn edit_mount(
    engine: &Engine,
    base: &Path,
    cfg: &mut DataSourcesConfig,
    old_path: &str,
    new_path: &str,
    new_alias: Option<&str>,
    s3_connection: Option<&str>,
    lazy_load: bool,
) -> Result<MountInfo, SourceError> {
    validate_path_field(new_path)?;
    let pos = cfg
        .mounts
        .iter()
        .position(|r| r.path == old_path)
        .ok_or_else(|| {
            SourceError::Invalid(t!("sources.source_not_found", path = old_path).to_string())
        })?;
    let previous = cfg.mounts[pos].clone();
    let was_mounted = if let Some(mounted) = find_by_path(engine, old_path) {
        engine
            .unmount_file(&mounted.view_name)
            .map_err(SourceError::Mount)?;
        true
    } else {
        false
    };
    let effective_s3 = connection_for_record(new_path, s3_connection, previous.s3.as_deref());
    let options = MountOptions {
        sqlite_lazy_load: lazy_load,
    };
    let info = match mount_with_connection(
        engine,
        new_path,
        new_alias,
        effective_s3.as_deref(),
        options,
    ) {
        Ok(info) => info,
        Err(e) => {
            // Roll back: restore the previous mount with its own options. The
            // stored config was not touched, so only the engine needs repair.
            if was_mounted {
                let previous_options = MountOptions {
                    sqlite_lazy_load: previous.lazy_load,
                };
                if let Err(rollback_err) = mount_with_connection(
                    engine,
                    &previous.path,
                    previous.alias.as_deref(),
                    previous.s3.as_deref(),
                    previous_options,
                ) {
                    eprintln!(
                        "warning: failed to restore previous mount '{}' after edit failed: \
                         {rollback_err}",
                        previous.path
                    );
                }
            }
            return Err(e);
        }
    };
    cfg.mounts[pos] = MountRecord {
        path: new_path.to_string(),
        alias: new_alias.map(str::to_string),
        s3: effective_s3,
        lazy_load,
    };
    cfg.save_to(base)?;
    Ok(info)
}

/// Whether an S3 connection change requires an engine rebuild: true when the
/// new effective config differs from the engine's current one.
#[cfg(test)]
pub fn needs_rebuild(current: &S3Config, next: Option<&S3Config>) -> bool {
    let empty = S3Config::default();
    match next {
        None => *current != empty,
        Some(next) => next != current,
    }
}

/// Applies an S3 connection change from the S3 dialog tab (create or edit a
/// connection) and rebuilds the engine:
/// upsert the section by its id into `s3_connections` (an empty endpoint
/// removes the connection with that id, or clears all when no id is given) →
/// persist → rebuild the engine with all connections registered → replay all
/// mounts with each record's connection.
pub fn apply_s3_change(
    engine_config: &Config,
    base: &Path,
    cfg: &mut DataSourcesConfig,
    section: &S3Section,
) -> Result<(Engine, Vec<RestoreOutcome>), SourceError> {
    let mut section = section.clone();
    if s3_section_to_config(&section).is_some() {
        // Assign an id for a brand new connection, keeping existing ids.
        if section.id().is_none() {
            let id = unique_connection_id(&cfg.s3_connections, &section.base_id());
            section.id = Some(id);
        }
        let id = section.id().unwrap_or_default().to_string();
        if let Some(pos) = cfg
            .s3_connections
            .iter()
            .position(|s| s.id() == Some(id.as_str()))
        {
            cfg.s3_connections[pos] = section;
        } else {
            cfg.s3_connections.push(section);
        }
    } else {
        match section.id() {
            Some(id) => cfg.s3_connections.retain(|s| s.id() != Some(id)),
            None => cfg.s3_connections.clear(),
        }
    }
    cfg.normalize();
    cfg.save_to(base)?;
    let engine = build_engine(engine_config, cfg)?;
    let outcomes = restore_mounts(&engine, cfg);
    Ok((engine, outcomes))
}

/// Removes the S3 connection `id` together with every mount that belongs to
/// it (`MountRecord::s3 == id`), then rebuilds the engine — dropping the
/// connection's secret — and replays the remaining mounts. Returns the paths
/// of the removed mounts so the caller can clear editor SQL referencing them.
pub fn remove_s3_connection(
    engine_config: &Config,
    base: &Path,
    cfg: &mut DataSourcesConfig,
    id: &str,
) -> Result<(Engine, Vec<RestoreOutcome>, Vec<String>), SourceError> {
    if !cfg.s3_connections.iter().any(|s| s.id() == Some(id)) {
        return Err(SourceError::Invalid(
            t!("sources.s3_connection_not_found", id = id).to_string(),
        ));
    }
    let removed: Vec<String> = cfg
        .mounts
        .iter()
        .filter(|r| r.s3.as_deref() == Some(id))
        .map(|r| r.path.clone())
        .collect();
    cfg.mounts.retain(|r| r.s3.as_deref() != Some(id));
    cfg.s3_connections.retain(|s| s.id() != Some(id));
    cfg.normalize();
    cfg.save_to(base)?;
    let engine = build_engine(engine_config, cfg)?;
    let outcomes = restore_mounts(&engine, cfg);
    Ok((engine, outcomes, removed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ds::{MountRecord, config_path};
    use std::fs;
    use std::path::PathBuf;

    /// Creates a temp config base + a small CSV fixture, and an Engine.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config");
        let csv = dir.path().join("sales.csv");
        fs::write(&csv, "id,amount\n1,10\n2,20\n").unwrap();
        let engine = Engine::new_with_s3(&Config::default(), None).unwrap();
        (dir, base, csv, engine)
    }

    /// Test 1: path field validation — empty rejected, kinds classified,
    /// s3:// maps to the S3 tab (auto-switch), local/http to the file tab.
    #[test]
    fn dialog_field_validation() {
        assert!(matches!(
            validate_path_field("   "),
            Err(SourceError::Invalid(_))
        ));
        assert_eq!(
            validate_path_field("/tmp/sales.csv").unwrap(),
            PathKind::Local
        );
        assert_eq!(validate_path_field("/tmp/sales.csv").unwrap().tab(), 0);
        assert_eq!(
            validate_path_field("https://example.com/data.csv").unwrap(),
            PathKind::Http
        );
        assert_eq!(
            validate_path_field("S3://bucket/data.parquet").unwrap(),
            PathKind::S3
        );
        assert_eq!(
            validate_path_field("s3://bucket/data.parquet")
                .unwrap()
                .tab(),
            1
        );
        assert_eq!(template_sql("sales"), "SELECT * FROM sales LIMIT 100");
    }

    #[test]
    fn template_sql_for_views_targets_real_views() {
        rust_i18n::set_locale("zh-CN");
        // Single-view mounts (CSV/JSON/Parquet): same as template_sql.
        assert_eq!(
            template_sql_for_views(&["sales".to_string()], "sales"),
            "SELECT * FROM sales LIMIT 100"
        );
        // Database mounts: the stem is not queryable — target the actual view.
        assert_eq!(
            template_sql_for_views(
                &["gaokao3500_sorted_gaokao3500_sorted_2_gaokao3500_sorted".to_string()],
                "gaokao3500_sorted"
            ),
            "SELECT * FROM gaokao3500_sorted_gaokao3500_sorted_2_gaokao3500_sorted LIMIT 100"
        );
        // Multi-table databases: query the first view, list the rest.
        assert_eq!(
            template_sql_for_views(
                &["shop_items".to_string(), "shop_orders".to_string()],
                "shop"
            ),
            "-- 其他视图: shop_orders\nSELECT * FROM shop_items LIMIT 100"
        );
        // No views (failed mount): fall back to the stem.
        assert_eq!(
            template_sql_for_views(&[], "sales"),
            "SELECT * FROM sales LIMIT 100"
        );
    }

    #[test]
    fn short_view_name_strips_stem_prefix() {
        // SQLite: `shop.sqlite` → views `shop_items`, `shop_orders`.
        assert_eq!(short_view_name("shop_items", "shop"), "items");
        assert_eq!(short_view_name("shop_orders", "shop"), "orders");
        // DuckDB: stem `db` → view `db_schema_table` shows `schema_table`.
        assert_eq!(
            short_view_name("db_gaokao3500_sorted_2_gaokao3500_sorted", "db"),
            "gaokao3500_sorted_2_gaokao3500_sorted"
        );
        // View not derived from the stem (or exactly the stem): unchanged.
        assert_eq!(short_view_name("other", "shop"), "other");
        assert_eq!(short_view_name("shop", "shop"), "shop");
        // Stem is a prefix but the next char is not `_`: unchanged.
        assert_eq!(short_view_name("shopping", "shop"), "shopping");
    }

    /// Test 2: add → edit (old unmounted, new mounted, record replaced) →
    /// remove (engine empty, record gone) — with immediate config writes.
    #[test]
    fn add_edit_remove_flow() {
        let (_dir, base, csv, engine) = fixture();
        let mut cfg = DataSourcesConfig::default();

        let info = add_mount(
            &engine,
            &base,
            &mut cfg,
            csv.to_str().unwrap(),
            Some("sales"),
            None,
            true,
        )
        .unwrap();
        assert_eq!(info.view_name, "sales");
        assert_eq!(cfg.mounts.len(), 1);
        // Written to disk immediately.
        let on_disk = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(on_disk.mounts.len(), 1);

        // Edit: point the record at a new file with a new alias.
        let csv2_path = csv.with_file_name("orders.csv");
        fs::write(&csv2_path, "order_id\n100\n").unwrap();
        edit_mount(
            &engine,
            &base,
            &mut cfg,
            csv.to_str().unwrap(),
            csv2_path.to_str().unwrap(),
            Some("orders"),
            None,
            true,
        )
        .unwrap();
        let views: Vec<String> = engine
            .list_views()
            .into_iter()
            .map(|m| m.view_name)
            .collect();
        assert_eq!(views, vec!["orders".to_string()]);
        assert_eq!(cfg.mounts[0].path, csv2_path.to_str().unwrap());

        // Remove.
        remove_mount(&engine, &base, &mut cfg, csv2_path.to_str().unwrap()).unwrap();
        assert!(engine.list_views().is_empty());
        assert!(cfg.mounts.is_empty());
        assert!(
            DataSourcesConfig::load_from(&base)
                .unwrap()
                .mounts
                .is_empty()
        );
    }

    /// Test 4: S3 add decision — same/empty config reuses the engine (mount
    /// only); a changed config rebuilds the engine and replays all mounts.
    #[test]
    fn s3_add_reuses_or_rebuilds() {
        let empty = S3Config::default();
        // No new config + engine has none → no rebuild.
        assert!(!needs_rebuild(&empty, None));
        // Same config → no rebuild.
        let minio = S3Config {
            endpoint: Some("http://127.0.0.1:9000".into()),
            access_key_id: Some("k".into()),
            secret_access_key: Some("s".into()),
            region: Some("us-east-1".into()),
            use_ssl: Some(false),
            url_style: Some("path".into()),
        };
        assert!(!needs_rebuild(&minio, Some(&minio)));
        // First config / changed config → rebuild.
        assert!(needs_rebuild(&empty, Some(&minio)));
        assert!(needs_rebuild(&minio, None));
        assert!(needs_rebuild(
            &minio,
            Some(&S3Config {
                endpoint: Some("http://other:9000".into()),
                ..minio.clone()
            })
        ));

        // Full rebuild path: config persisted, new engine, mounts replayed.
        let (_dir, base, csv, engine) = fixture();
        let mut cfg = DataSourcesConfig::default();
        add_mount(
            &engine,
            &base,
            &mut cfg,
            csv.to_str().unwrap(),
            Some("sales"),
            None,
            true,
        )
        .unwrap();
        let (engine2, outcomes) = apply_s3_change(
            &Config::default(),
            &base,
            &mut cfg,
            &S3Section {
                alias: Some("测试 MinIO".into()),
                endpoint: Some("http://127.0.0.1:9000".into()),
                access_key_id: Some("k".into()),
                secret_access_key: Some("s".into()),
                region: Some("us-east-1".into()),
                use_ssl: Some(false),
                url_style: Some("path".into()),
                ..Default::default()
            },
        )
        .unwrap();
        // The new engine picked up the S3 config and replayed the mounts.
        assert_eq!(
            engine2.s3_config().endpoint.as_deref(),
            Some("http://127.0.0.1:9000")
        );
        assert!(engine2.s3_connection_config("测试 MinIO").is_some());
        let registered = engine2.s3_connections();
        assert_eq!(registered.len(), 1);
        assert_eq!(registered[0].id, "测试 MinIO");
        assert_eq!(registered[0].alias.as_deref(), Some("测试 MinIO"));
        assert_eq!(
            registered[0].config.endpoint.as_deref(),
            Some("http://127.0.0.1:9000")
        );
        assert!(outcomes.iter().all(|o| o.ok()));
        assert_eq!(
            engine2
                .list_views()
                .iter()
                .map(|m| m.view_name.as_str())
                .collect::<Vec<_>>(),
            vec!["sales"]
        );
        let persisted = DataSourcesConfig::load_from(&base).unwrap();
        assert_eq!(persisted.s3_connections.len(), 1);
        assert_eq!(persisted.s3_connections[0].id(), Some("测试 MinIO"));
        assert_eq!(
            persisted.s3_connections[0].alias.as_deref(),
            Some("测试 MinIO")
        );

        // Clearing the endpoint (id-less section) rebuilds a local-only engine.
        let (engine3, _) =
            apply_s3_change(&Config::default(), &base, &mut cfg, &S3Section::default()).unwrap();
        assert_eq!(engine3.s3_config(), &S3Config::default());
        assert!(
            DataSourcesConfig::load_from(&base)
                .unwrap()
                .s3_connections
                .is_empty()
        );
    }

    /// Multiple connections: a second section appends instead of replacing;
    /// editing by id upserts in place; removing by id leaves others intact;
    /// the first connection stays the engine-wide default and every
    /// connection is registered on the engine.
    #[test]
    fn multi_connection_upsert_and_remove() {
        let (_dir, base, _csv, _engine) = fixture();
        let mut cfg = DataSourcesConfig::default();
        let first = S3Section {
            id: Some("minio".into()),
            alias: Some("MinIO".into()),
            endpoint: Some("http://127.0.0.1:9000".into()),
            ..Default::default()
        };
        let second = S3Section {
            id: Some("aws".into()),
            alias: Some("AWS".into()),
            endpoint: Some("https://s3.amazonaws.com".into()),
            region: Some("eu-west-1".into()),
            ..Default::default()
        };
        let (engine2, _) = apply_s3_change(&Config::default(), &base, &mut cfg, &first).unwrap();
        assert_eq!(
            engine2.s3_config().endpoint.as_deref(),
            Some("http://127.0.0.1:9000")
        );
        let (engine2, _) = apply_s3_change(&Config::default(), &base, &mut cfg, &second).unwrap();
        assert_eq!(cfg.s3_connections.len(), 2);
        assert_eq!(cfg.s3_connections[0].id(), Some("minio"));
        assert_eq!(cfg.s3_connections[1].id(), Some("aws"));
        // Both connections are registered on the engine; the first remains
        // the engine-wide default.
        assert_eq!(
            engine2
                .s3_connection_config("aws")
                .unwrap()
                .endpoint
                .as_deref(),
            Some("https://s3.amazonaws.com")
        );
        assert_eq!(
            engine2.s3_config().endpoint.as_deref(),
            Some("http://127.0.0.1:9000")
        );

        // Upsert by id: updating "minio" replaces it in place, order kept.
        let mut first_edited = first.clone();
        first_edited.endpoint = Some("http://127.0.0.1:9001".into());
        let (engine3, _) =
            apply_s3_change(&Config::default(), &base, &mut cfg, &first_edited).unwrap();
        assert_eq!(cfg.s3_connections.len(), 2);
        assert_eq!(cfg.s3_connections[0].id(), Some("minio"));
        assert_eq!(
            cfg.s3_connections[0].endpoint.as_deref(),
            Some("http://127.0.0.1:9001")
        );
        assert_eq!(
            engine3.s3_config().endpoint.as_deref(),
            Some("http://127.0.0.1:9001")
        );

        // Removing one connection by id keeps the other.
        let removed = S3Section {
            id: Some("aws".into()),
            ..Default::default()
        };
        let (engine4, _) = apply_s3_change(&Config::default(), &base, &mut cfg, &removed).unwrap();
        assert_eq!(cfg.s3_connections.len(), 1);
        assert_eq!(cfg.s3_connections[0].id(), Some("minio"));
        assert!(engine4.s3_connection_config("aws").is_none());
        assert!(engine4.s3_connection_config("minio").is_some());
    }

    /// Test 7b: `remove_s3_connection` drops the connection AND every mount
    /// belonging to it, keeps unrelated mounts, and persists both changes.
    #[test]
    fn remove_s3_connection_drops_its_mounts() {
        let (_dir, base, csv, engine) = fixture();
        let mut cfg = DataSourcesConfig::default();
        add_mount(
            &engine,
            &base,
            &mut cfg,
            csv.to_str().unwrap(),
            Some("sales"),
            None,
            true,
        )
        .unwrap();
        // An S3 mount owned by connection "minio" (unresolvable offline —
        // restore reports it as failed but keeps the record).
        cfg.mounts.push(MountRecord {
            path: "s3://bucket/data.parquet".into(),
            alias: Some("remote".into()),
            s3: Some("minio".into()),
            lazy_load: true,
        });
        cfg.s3_connections.push(S3Section {
            id: Some("minio".into()),
            alias: Some("测试 MinIO".into()),
            endpoint: Some("http://127.0.0.1:9000".into()),
            access_key_id: Some("k".into()),
            secret_access_key: Some("s".into()),
            ..Default::default()
        });
        cfg.normalize();

        let (engine2, outcomes, removed) =
            remove_s3_connection(&Config::default(), &base, &mut cfg, "minio").unwrap();
        assert_eq!(removed, vec!["s3://bucket/data.parquet".to_string()]);
        assert!(cfg.s3_connections.is_empty());
        assert_eq!(cfg.mounts.len(), 1);
        assert_eq!(cfg.mounts[0].path, csv.to_str().unwrap());
        // Local mount replayed on the rebuilt engine; S3 mount is gone.
        assert_eq!(
            engine2
                .list_views()
                .into_iter()
                .map(|m| m.view_name)
                .collect::<Vec<_>>(),
            vec!["sales".to_string()]
        );
        assert_eq!(outcomes.len(), 1);
        // Persisted.
        let on_disk = DataSourcesConfig::load_from(&base).unwrap();
        assert!(on_disk.s3_connections.is_empty());
        assert_eq!(on_disk.mounts.len(), 1);
    }

    /// Test 8: startup restore replays mounts in order; the failed record
    /// (missing file) is kept in the config and reported, not deleted.
    #[test]
    fn startup_restore_replays_mounts() {
        let (_dir, base, csv, _engine) = fixture();
        let missing = csv.with_file_name("gone.csv");
        let cfg = DataSourcesConfig {
            mounts: vec![
                MountRecord {
                    path: missing.to_str().unwrap().into(),
                    alias: None,
                    s3: None,
                    lazy_load: true,
                },
                MountRecord {
                    path: csv.to_str().unwrap().into(),
                    alias: Some("sales".into()),
                    s3: None,
                    lazy_load: true,
                },
            ],
            s3_connections: Vec::new(),
            sidebar_collapsed: false,
            ..Default::default()
        };
        cfg.save_to(&base).unwrap();

        let engine = Engine::new_with_s3(&Config::default(), None).unwrap();
        let outcomes = restore_mounts(&engine, &cfg);
        assert_eq!(outcomes.len(), 2);
        assert!(!outcomes[0].ok());
        assert!(outcomes[0].error.is_some());
        assert!(outcomes[1].ok());
        assert_eq!(outcomes[1].mounted.as_ref().unwrap().view_name, "sales");
        // Failure kept in the config (no auto-delete).
        assert_eq!(cfg.mounts.len(), 2);
        assert_eq!(DataSourcesConfig::load_from(&base).unwrap().mounts.len(), 2);
        // The engine only has the successful mount.
        assert_eq!(engine.list_views().len(), 1);
    }

    /// Removing an unknown path is an error, not a silent success.
    #[test]
    fn remove_unknown_path_errors() {
        let (_dir, base, _csv, engine) = fixture();
        let mut cfg = DataSourcesConfig::default();
        assert!(matches!(
            remove_mount(&engine, &base, &mut cfg, "/nope.csv"),
            Err(SourceError::Invalid(_))
        ));
    }

    /// The persisted TOML has the expected `[[mounts]]` shape.
    #[test]
    fn persisted_toml_shape() {
        let (dir, base, _, engine) = fixture();
        let csv = dir.path().join("数据 with spaces.csv");
        fs::write(&csv, "id,value\n1,example\n").unwrap();
        let mut cfg = DataSourcesConfig::default();
        add_mount(
            &engine,
            &base,
            &mut cfg,
            csv.to_str().unwrap(),
            None,
            None,
            true,
        )
        .unwrap();
        let text = fs::read_to_string(config_path(&base)).unwrap();
        assert!(text.contains("[[mounts]]"));
        let parsed: toml::Value = toml::from_str(&text).expect("persisted TOML must parse");
        let mounts = parsed["mounts"]
            .as_array()
            .expect("mounts must be an array");
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0]["path"].as_str(), csv.to_str());
        // No alias → no alias key.
        assert!(mounts[0].get("alias").is_none());
    }

    fn write_sqlite(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(script).unwrap();
        path
    }

    fn sqlite_fixture(name: &str) -> (tempfile::TempDir, PathBuf, PathBuf, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config");
        let sqlite = write_sqlite(
            dir.path(),
            name,
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple');",
        );
        let engine = Engine::new_with_s3(&Config::default(), None).unwrap();
        (dir, base, sqlite, engine)
    }

    // T7.1 — add_mount persists and forwards lazy_load = false.
    #[test]
    fn add_mount_forwards_lazy_load_false() {
        let (_dir, base, sqlite, engine) = sqlite_fixture("shop.sqlite");
        let mut cfg = DataSourcesConfig::default();
        let info = add_mount(
            &engine,
            &base,
            &mut cfg,
            sqlite.to_str().unwrap(),
            Some("shop"),
            None,
            false,
        )
        .unwrap();
        assert!(!info.lazy_fallback);
        assert!(!cfg.mounts[0].lazy_load);
        assert!(!engine.list_views()[0].lazy_load);
        assert_eq!(
            engine
                .run_query("SELECT name FROM shop_items")
                .unwrap()
                .rows,
            vec![vec![duckanything_core::format::Cell::Text("apple".into())]]
        );
        let on_disk = DataSourcesConfig::load_from(&base).unwrap();
        assert!(!on_disk.mounts[0].lazy_load);
    }

    // T7.2 — edit_mount replaces the mount and record with the new option.
    #[test]
    fn edit_mount_switches_lazy_load() {
        let (_dir, base, sqlite, engine) = sqlite_fixture("shop.sqlite");
        let mut cfg = DataSourcesConfig::default();
        add_mount(
            &engine,
            &base,
            &mut cfg,
            sqlite.to_str().unwrap(),
            Some("shop"),
            None,
            true,
        )
        .unwrap();
        assert!(cfg.mounts[0].lazy_load);

        edit_mount(
            &engine,
            &base,
            &mut cfg,
            sqlite.to_str().unwrap(),
            sqlite.to_str().unwrap(),
            Some("shop"),
            None,
            false,
        )
        .unwrap();
        assert!(!cfg.mounts[0].lazy_load);
        let views = engine.list_views();
        assert_eq!(views.len(), 1);
        assert!(!views[0].lazy_load);
        assert_eq!(
            engine.run_query("SELECT id FROM shop_items").unwrap().rows,
            vec![vec![duckanything_core::format::Cell::Int(1)]]
        );
        assert!(!DataSourcesConfig::load_from(&base).unwrap().mounts[0].lazy_load);
    }

    // T7.3 — a failed edit restores the previous mount and keeps config.
    #[test]
    fn edit_mount_rolls_back_failed_new_mount() {
        let (dir, base, csv, engine) = fixture();
        let mut cfg = DataSourcesConfig::default();
        add_mount(
            &engine,
            &base,
            &mut cfg,
            csv.to_str().unwrap(),
            Some("sales"),
            None,
            true,
        )
        .unwrap();
        let before_cfg = cfg.clone();
        let missing = dir.path().join("missing.csv");

        let err = edit_mount(
            &engine,
            &base,
            &mut cfg,
            csv.to_str().unwrap(),
            missing.to_str().unwrap(),
            Some("sales2"),
            None,
            true,
        )
        .unwrap_err();
        assert!(matches!(err, SourceError::Mount(_)), "{err:?}");
        assert_eq!(cfg, before_cfg);
        assert!(find_by_path(&engine, csv.to_str().unwrap()).is_some());
        assert_eq!(
            engine
                .run_query("SELECT count(*) AS n FROM sales")
                .unwrap()
                .rows,
            vec![vec![duckanything_core::format::Cell::Int(2)]]
        );
        assert_eq!(DataSourcesConfig::load_from(&base).unwrap(), before_cfg);
    }

    // T7.4 — if the old path is gone too, the edit still errors and the
    // config stays unchanged.
    #[test]
    fn edit_mount_rollback_failure_keeps_config() {
        let (dir, base, csv, engine) = fixture();
        let mut cfg = DataSourcesConfig::default();
        add_mount(
            &engine,
            &base,
            &mut cfg,
            csv.to_str().unwrap(),
            Some("sales"),
            None,
            true,
        )
        .unwrap();
        let before_cfg = cfg.clone();
        // Remove the old file so the rollback remount also fails.
        fs::remove_file(&csv).unwrap();
        let missing = dir.path().join("missing.csv");

        let err = edit_mount(
            &engine,
            &base,
            &mut cfg,
            csv.to_str().unwrap(),
            missing.to_str().unwrap(),
            Some("sales2"),
            None,
            true,
        )
        .unwrap_err();
        assert!(matches!(err, SourceError::Mount(_)), "{err:?}");
        assert_eq!(cfg, before_cfg);
        assert!(find_by_path(&engine, csv.to_str().unwrap()).is_none());
        assert_eq!(DataSourcesConfig::load_from(&base).unwrap(), before_cfg);
    }

    // T7.5 — startup restore forwards each record's lazy_load flag.
    #[test]
    fn restore_mounts_forwards_lazy_load() {
        let (_dir, base, sqlite, _engine) = sqlite_fixture("shop.sqlite");
        let cfg = DataSourcesConfig {
            mounts: vec![MountRecord {
                path: sqlite.to_str().unwrap().into(),
                alias: Some("shop".into()),
                s3: None,
                lazy_load: false,
            }],
            ..Default::default()
        };
        cfg.save_to(&base).unwrap();
        let engine = Engine::new_with_s3(&Config::default(), None).unwrap();
        let outcomes = restore_mounts(&engine, &cfg);
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].ok());
        assert!(!outcomes[0].mounted.as_ref().unwrap().lazy_fallback);
        assert!(!engine.list_views()[0].lazy_load);

        // With lazy_load = true the mount either uses lazy views or reports
        // fallback when the extension is unavailable in this environment.
        let engine2 = Engine::new_with_s3(&Config::default(), None).unwrap();
        let mut cfg2 = cfg.clone();
        cfg2.mounts[0].lazy_load = true;
        let outcomes2 = restore_mounts(&engine2, &cfg2);
        assert!(outcomes2[0].ok());
        let mounted = outcomes2[0].mounted.as_ref().unwrap();
        if mounted.lazy_fallback {
            assert!(!engine2.list_views()[0].lazy_load);
        } else {
            assert!(engine2.list_views()[0].lazy_load);
        }
    }
}
