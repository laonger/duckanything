// Wave 3: DuckDB engine wrapper (mount views, run queries).
//
// The engine owns a single in-memory DuckDB connection behind a mutex
// (single-connection serialization; the MCP server is single-client).
// Files are mounted as read-only views over DuckDB's auto-detecting readers
// (`read_csv_auto` / `read_json_auto` / `read_parquet`); queries run with a
// wall-clock timeout enforced via `InterruptHandle` from a worker thread.
//
// Value mapping route: Arrow. `Statement::query_arrow` uses DuckDB's native
// Arrow export, which handles every DuckDB type (DECIMAL, HUGEINT →
// Decimal128(38,0), nested LIST/STRUCT/MAP, ...). The alternative
// `query_map` + `ValueRef` route cannot decode DECIMAL/HUGEINT/INTERVAL/ENUM
// (the scalar converter in duckdb-rs errors on those logical types), so it
// was rejected.
//
// This module is the public API surface for the MCP layer (Wave 4) and is
// not yet called from the binary, so dead-code warnings are suppressed here.

#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duckdb::Connection;
use duckdb::arrow::array::cast::AsArray;
use duckdb::arrow::array::types::{
    Date32Type, Date64Type, Decimal32Type, Decimal64Type, Decimal128Type, Decimal256Type,
    Float16Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type,
    Time32MillisecondType, Time32SecondType, Time64MicrosecondType, Time64NanosecondType,
    TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
    TimestampSecondType, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use duckdb::arrow::array::{Array, GenericListArray, OffsetSizeTrait};
use duckdb::arrow::datatypes::{DataType, TimeUnit};

use crate::error::DuckAnythingError;
use crate::export::{ExportFormat, ExportOptions, ExportResult};
use crate::format::{Cell, QueryResult, cell_to_string};
use crate::s3::S3Config;
use crate::security::{
    Config, is_readonly_sql, is_remote_path, validate_export_path, validate_export_target_common,
    validate_identifier, validate_path,
};
use crate::sqlite::{SqliteReader, SqliteTableData, assign_view_names};

/// How long to wait for a worker thread to unwind after `interrupt()` before
/// declaring the connection stuck and rebuilding it.
const INTERRUPT_GRACE_SECS: u64 = 5;

/// Supported data file formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFormat {
    Csv,
    Json,
    Parquet,
    /// SQLite database file, materialized into DuckDB tables at mount time.
    Sqlite,
    /// DuckDB database file, ATTACHed read-only and exposed table-by-table
    /// as views at mount time.
    DuckDb,
}

impl FileFormat {
    /// DuckDB table function used to read this format.
    fn read_fn(&self) -> &'static str {
        match self {
            FileFormat::Csv => "read_csv_auto",
            FileFormat::Json => "read_json_auto",
            FileFormat::Parquet => "read_parquet",
            // SQLite files are materialized at mount time via rusqlite; they
            // are never read through a DuckDB table function.
            FileFormat::Sqlite | FileFormat::DuckDb => {
                unreachable!("database files are mounted via ATTACH/materialization, not table fn")
            }
        }
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;

    #[test]
    fn sqlite_variant_exists_and_is_constructible() {
        let f = FileFormat::Sqlite;
        assert_eq!(f, FileFormat::Sqlite);
        assert_ne!(f, FileFormat::Csv);
    }
}

/// Options controlling how [`Engine::mount_file_with_options`] mounts a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountOptions {
    /// When true, local SQLite files are mounted lazily via `sqlite_scan`
    /// instead of materializing every row into memory. Ignored for non-SQLite
    /// files and falls back to materialization when the extension is
    /// unavailable (e.g. locked-down `DUCKANYTHING_ALLOW_DIR` mode).
    pub sqlite_lazy_load: bool,
}

impl Default for MountOptions {
    fn default() -> Self {
        Self {
            sqlite_lazy_load: true,
        }
    }
}

/// Result of a successful mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountInfo {
    pub view_name: String,
    /// All queryable view names created by this mount: one for
    /// CSV/JSON/Parquet, one per user table for SQLite/DuckDB mounts.
    pub views: Vec<String>,
    pub file_path: PathBuf,
    pub format: FileFormat,
    /// True when a lazy SQLite mount was requested but the `sqlite_scanner`
    /// extension was unavailable, so the file was materialized instead.
    pub lazy_fallback: bool,
}

/// A mounted file record kept by the engine (returned by [`Engine::list_views`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedFile {
    /// Primary view name: for CSV/JSON/Parquet the (single) view; for
    /// SQLite/DuckDB the prefix from which the per-table views are derived.
    /// For DuckDB it is also the ATTACH alias.
    pub view_name: String,
    /// All actual queryable view names for this mount. Exactly one element
    /// for CSV/JSON/Parquet; one per user table for SQLite/DuckDB mounts.
    pub views: Vec<String>,
    pub file_path: PathBuf,
    pub format: FileFormat,
    /// True when the SQLite file is exposed through lazy `sqlite_scan` views
    /// (replayed lazily on rebuild); false for materialized mounts.
    pub lazy_load: bool,
}

/// A named S3 connection registered with the engine: its id, optional GUI
/// display alias, and connection settings (credentials included — callers
/// exposing connections to clients must pick fields explicitly).
#[derive(Debug, Clone, PartialEq)]
pub struct S3Connection {
    pub id: String,
    pub alias: Option<String>,
    pub config: S3Config,
}

/// One column of a [`DescribeResult`].
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnInfo {
    pub name: String,
    /// DuckDB type name as reported by the catalog (e.g. `BIGINT`, `VARCHAR`,
    /// `DECIMAL(18,3)`).
    pub type_name: String,
    /// Up to 3 sample values from the first rows of the view.
    pub samples: Vec<Cell>,
}

/// Result of [`Engine::describe_view`].
#[derive(Debug, Clone, PartialEq)]
pub struct DescribeResult {
    pub view_name: String,
    pub columns: Vec<ColumnInfo>,
}

/// Mutable engine state behind the mutex.
struct EngineInner {
    /// `None` while a query worker thread has taken the connection.
    conn: Option<Connection>,
    /// Interrupt handle for the current connection (refreshed on rebuild).
    interrupt: Arc<duckdb::InterruptHandle>,
    /// Mounted-file records, used by `list_views` and re-mounting on rebuild.
    mounted: Vec<MountedFile>,
    /// Incrementing counter for `view_<N>` fallback names.
    view_counter: usize,
    /// Whether the `httpfs` extension has been loaded on the current
    /// connection (set on the first remote mount; reset by `rebuild`).
    httpfs_loaded: bool,
    /// Whether `sqlite_scanner` has been loaded on the current connection
    /// (reset by `rebuild`).
    sqlite_scanner_loaded: bool,
    /// Whether loading `sqlite_scanner` failed on this engine. Sticky across
    /// `rebuild` so an unavailable extension never retries INSTALL/LOAD.
    sqlite_scanner_unavailable: bool,
    /// Named S3 connections registered by the caller (GUI).
    /// The engine-wide `s3` config stays the unscoped default; each registered
    /// connection gets a bucket-scoped DuckDB secret when a bucket is bound.
    s3_connections: Vec<S3Connection>,
    /// Bucket → registered connection id (populated by `mount_s3_file`).
    s3_buckets: HashMap<String, String>,
    /// Scoped secrets need (re)applying to the current connection.
    s3_secrets_dirty: bool,
}

/// DuckDB-backed query engine.
///
/// All operations are serialized on a single connection. `run_query` executes
/// on a worker thread so a wall-clock timeout can be enforced with
/// `InterruptHandle::interrupt()`; if the connection does not recover within
/// a grace period it is discarded and rebuilt with all views re-mounted.
pub struct Engine {
    inner: Mutex<EngineInner>,
    timeout_secs: u64,
    /// Maximum row count for result-shaped exports (Markdown). CLI query
    /// output uses its own formatting limit.
    max_rows: usize,
    allow_dir: Option<PathBuf>,
    /// Directory exports are restricted to (`None` = engine default, resolved
    /// by `validate_export_path`).
    export_dir: Option<PathBuf>,
    /// S3/httpfs settings applied to the connection (empty = local-only).
    s3: S3Config,
}

/// Splits an `s3://bucket/rest` glob pattern into `(bucket, prefix, tail)`.
///
/// `prefix` is the S3 ListObjectsV2 prefix to request; `tail` is the glob
/// segment after the last `/` (empty when the pattern points at a "directory",
/// i.e. ends with `/` or has no path part at all).
fn split_s3_pattern(pattern: &str) -> Result<(String, String, String), DuckAnythingError> {
    let lower = pattern.to_ascii_lowercase();
    if !lower.starts_with("s3://") {
        return Err(DuckAnythingError::PathValidation(format!(
            "'{pattern}' is not an s3:// pattern"
        )));
    }
    let after = &pattern["s3://".len()..];
    let (bucket, rest) = match after.find('/') {
        Some(i) => (&after[..i], &after[i + 1..]),
        None => (after, ""),
    };
    if bucket.is_empty() {
        return Err(DuckAnythingError::PathValidation(format!(
            "invalid S3 pattern '{pattern}': missing bucket name"
        )));
    }
    if rest.is_empty() || rest.ends_with('/') {
        return Ok((bucket.to_string(), rest.to_string(), String::new()));
    }
    match rest.rfind('/') {
        Some(i) => Ok((
            bucket.to_string(),
            rest[..=i].to_string(),
            rest[i + 1..].to_string(),
        )),
        None => Ok((bucket.to_string(), String::new(), rest.to_string())),
    }
}

impl Engine {
    /// Opens an in-memory DuckDB connection with the given configuration.
    pub fn new(config: &Config) -> Result<Self, DuckAnythingError> {
        let s3 = S3Config::from_env()?;
        let conn = Connection::open_in_memory()?;
        // S3 settings are applied lazily together with `LOAD httpfs` on the
        // first remote mount: the `s3_*` settings only exist once httpfs is
        // loaded, and a local-only engine must never touch the network.
        apply_file_access_lockdown(
            &conn,
            config.allow_dir.as_deref(),
            config.export_dir.as_deref(),
        )?;
        let interrupt = conn.interrupt_handle();
        Ok(Self {
            inner: Mutex::new(EngineInner {
                conn: Some(conn),
                interrupt,
                mounted: Vec::new(),
                view_counter: 0,
                httpfs_loaded: false,
                sqlite_scanner_loaded: false,
                sqlite_scanner_unavailable: false,
                s3_connections: Vec::new(),
                s3_buckets: HashMap::new(),
                s3_secrets_dirty: false,
            }),
            timeout_secs: config.timeout_secs,
            max_rows: config.max_rows,
            allow_dir: config.allow_dir.clone(),
            export_dir: config.export_dir.clone(),
            s3,
        })
    }

    /// Opens an in-memory DuckDB connection with an explicit S3/httpfs
    /// configuration instead of reading the `DUCKANYTHING_S3_*` environment
    /// variables.
    ///
    /// `None` clears the remote configuration entirely (local-only engine,
    /// environment ignored). The settings are applied lazily together with
    /// `LOAD httpfs` on the first remote mount, exactly like `new`.
    pub fn new_with_s3(config: &Config, s3: Option<S3Config>) -> Result<Self, DuckAnythingError> {
        let s3 = s3.unwrap_or_default();
        let conn = Connection::open_in_memory()?;
        apply_file_access_lockdown(
            &conn,
            config.allow_dir.as_deref(),
            config.export_dir.as_deref(),
        )?;
        let interrupt = conn.interrupt_handle();
        Ok(Self {
            inner: Mutex::new(EngineInner {
                conn: Some(conn),
                interrupt,
                mounted: Vec::new(),
                view_counter: 0,
                httpfs_loaded: false,
                sqlite_scanner_loaded: false,
                sqlite_scanner_unavailable: false,
                s3_connections: Vec::new(),
                s3_buckets: HashMap::new(),
                s3_secrets_dirty: false,
            }),
            timeout_secs: config.timeout_secs,
            max_rows: config.max_rows,
            allow_dir: config.allow_dir.clone(),
            export_dir: config.export_dir.clone(),
            s3,
        })
    }

    /// The effective S3/httpfs configuration of this engine (empty = local-only).
    /// This is the unscoped default connection; named connections are
    /// registered separately via [`Self::register_s3_connection`].
    pub fn s3_config(&self) -> &S3Config {
        &self.s3
    }

    /// Registers (or updates) a named S3 connection. The GUI registers every
    /// configured connection right after creating the engine; mounting an
    /// `s3://` file through [`Self::mount_s3_file`] then binds its bucket to a
    /// connection and creates a bucket-scoped DuckDB secret.
    pub fn register_s3_connection(
        &self,
        id: &str,
        config: S3Config,
    ) -> Result<(), DuckAnythingError> {
        self.register_s3_connection_with_alias(id, None, config)
    }

    /// Like [`Self::register_s3_connection`] but also stores a display alias
    /// (blank aliases are treated as absent). The alias is purely a label:
    /// the engine never uses it for routing or credentials.
    pub fn register_s3_connection_with_alias(
        &self,
        id: &str,
        alias: Option<&str>,
        config: S3Config,
    ) -> Result<(), DuckAnythingError> {
        let id = id.trim();
        if id.is_empty() {
            return Err(DuckAnythingError::Config(
                "S3 connection id must not be empty".to_string(),
            ));
        }
        let alias = alias
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string);
        let mut guard = self.inner.lock().unwrap();
        if let Some(slot) = guard.s3_connections.iter_mut().find(|c| c.id == id) {
            slot.alias = alias;
            slot.config = config;
        } else {
            guard.s3_connections.push(S3Connection {
                id: id.to_string(),
                alias,
                config,
            });
        }
        guard.s3_secrets_dirty = true;
        Ok(())
    }

    /// Registered configuration for a named connection (`None` when unknown).
    pub fn s3_connection_config(&self, id: &str) -> Option<S3Config> {
        let guard = self.inner.lock().unwrap();
        guard
            .s3_connections
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.config.clone())
    }

    /// All registered named S3 connections, in registration order.
    pub fn s3_connections(&self) -> Vec<S3Connection> {
        self.inner.lock().unwrap().s3_connections.clone()
    }

    /// Binds an S3 bucket to a registered connection id so that any path under
    /// `s3://<bucket>/...` uses that connection's credentials (via a scoped
    /// secret). Re-binding a bucket replaces the previous association.
    pub fn bind_s3_bucket(
        &self,
        bucket: &str,
        connection_id: &str,
    ) -> Result<(), DuckAnythingError> {
        let bucket = bucket.trim();
        if bucket.is_empty() {
            return Err(DuckAnythingError::Config(
                "S3 bucket must not be empty".to_string(),
            ));
        }
        let mut guard = self.inner.lock().unwrap();
        if !guard.s3_connections.iter().any(|c| c.id == connection_id) {
            return Err(DuckAnythingError::Config(format!(
                "unknown S3 connection '{connection_id}'"
            )));
        }
        guard
            .s3_buckets
            .insert(bucket.to_string(), connection_id.to_string());
        guard.s3_secrets_dirty = true;
        Ok(())
    }

    /// Mounts an `s3://` file using a registered named connection. The file's
    /// bucket is bound to that connection (creating a bucket-scoped secret on
    /// demand) before the view is created.
    pub fn mount_s3_file(
        &self,
        path: &Path,
        alias: Option<&str>,
        connection_id: &str,
    ) -> Result<MountInfo, DuckAnythingError> {
        self.mount_s3_file_with_options(path, alias, connection_id, MountOptions::default())
    }

    /// Like [`Self::mount_s3_file`], with explicit mount options.
    pub fn mount_s3_file_with_options(
        &self,
        path: &Path,
        alias: Option<&str>,
        connection_id: &str,
        options: MountOptions,
    ) -> Result<MountInfo, DuckAnythingError> {
        let raw = path.to_string_lossy();
        let (bucket, _, _) = split_s3_pattern(&raw)?;
        self.bind_s3_bucket(&bucket, connection_id)?;
        self.mount_file_with_options(path, alias, options)
    }

    /// Whether `path` names a local SQLite database: the extension is
    /// `.sqlite`/`.sqlite3`, or `.db`/`.duckdb` whose header sniffs as SQLite.
    pub fn is_local_sqlite_path(path: &Path) -> bool {
        is_local_sqlite_path(path)
    }

    /// Mounts a data file as a read-only view.
    ///
    /// `alias` (when given) must already be a legal view name
    /// (`[a-z0-9_]+`, not starting with a digit); it is validated but never
    /// silently cleaned. Without an alias the view name is derived from the
    /// file name (see `derive_view_name`).
    pub fn mount_file(
        &self,
        path: &Path,
        alias: Option<&str>,
    ) -> Result<MountInfo, DuckAnythingError> {
        self.mount_file_with_options(path, alias, MountOptions::default())
    }

    /// Like [`Self::mount_file`], with explicit mount options (see
    /// [`MountOptions`]).
    pub fn mount_file_with_options(
        &self,
        path: &Path,
        alias: Option<&str>,
        options: MountOptions,
    ) -> Result<MountInfo, DuckAnythingError> {
        match self.mount_file_impl(path, alias, options) {
            Ok(info) => {
                tracing::info!(
                    view = %info.view_name,
                    path = %info.file_path.display(),
                    format = ?info.format,
                    lazy_fallback = info.lazy_fallback,
                    "mounted view"
                );
                Ok(info)
            }
            Err(e) => {
                tracing::warn!(error = %e, "mount failed");
                Err(e)
            }
        }
    }

    /// Inner mount implementation; [`Engine::mount_file`] adds logging around
    /// this without touching the error-handling logic.
    fn mount_file_impl(
        &self,
        path: &Path,
        alias: Option<&str>,
        options: MountOptions,
    ) -> Result<MountInfo, DuckAnythingError> {
        let remote = is_remote_path(path);
        if remote {
            self.ensure_remote_allowed()?;
        } else {
            validate_path(path, self.allow_dir.as_deref())?;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let format = match ext.as_str() {
            "csv" => FileFormat::Csv,
            "json" => FileFormat::Json,
            "parquet" => FileFormat::Parquet,
            "sqlite" | "sqlite3" if remote => {
                return Err(DuckAnythingError::PathValidation(format!(
                    "'{}' is a remote path; SQLite files must be local",
                    path.display()
                )));
            }
            "sqlite" | "sqlite3" => sniff_database_format(path).unwrap_or(FileFormat::Sqlite),
            "db" | "duckdb" if remote => {
                return Err(DuckAnythingError::PathValidation(format!(
                    "'{}' is a remote path; database files must be local",
                    path.display()
                )));
            }
            "db" | "duckdb" => sniff_database_format(path)?,
            other => return Err(DuckAnythingError::UnsupportedFormat(other.to_string())),
        };

        let mut guard = self.inner.lock().unwrap();
        let view_name = match alias {
            Some(a) => {
                validate_alias(a)?;
                if guard.mounted.iter().any(|m| m.view_name == a) {
                    return Err(DuckAnythingError::PathValidation(format!(
                        "alias '{a}' conflicts with an existing view"
                    )));
                }
                a.to_string()
            }
            None => {
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                // Disjoint field borrows so `view_counter` and `mounted` can be
                // borrowed simultaneously.
                let EngineInner {
                    mounted,
                    view_counter,
                    ..
                } = &mut *guard;
                derive_view_name(stem, view_counter, mounted)
            }
        };

        // View names are restricted to [a-z0-9_] so double-quoting is safe and
        // sidesteps DuckDB reserved words entirely (e.g. a `select.csv` file
        // mounts as view `select`).
        if remote {
            // First remote mount / newly registered connection: load httpfs
            // (downloads the signed extension once, cached afterwards) and
            // apply the default + bucket-scoped secrets. The `s3_*` settings
            // only exist once httpfs is loaded.
            self.ensure_remote_ready_inner(&mut guard)?;
        }
        let mut sqlite_lazy = format == FileFormat::Sqlite && options.sqlite_lazy_load;
        let mut lazy_fallback = false;
        if sqlite_lazy && !self.ensure_sqlite_scanner(&mut guard) {
            sqlite_lazy = false;
            lazy_fallback = true;
        }
        let conn = guard
            .conn
            .as_ref()
            .ok_or_else(|| DuckAnythingError::Sql("engine connection is busy".to_string()))?;
        let lazy_used = sqlite_lazy;
        let views = match format {
            FileFormat::Sqlite if sqlite_lazy => mount_sqlite_lazy(conn, path, &view_name)?,
            FileFormat::Sqlite => materialize_sqlite(conn, path, &view_name)?,
            FileFormat::DuckDb => mount_duckdb(conn, path, &view_name)?,
            _ => {
                let sql = format!(
                    "CREATE VIEW \"{view_name}\" AS SELECT * FROM {}({})",
                    format.read_fn(),
                    sql_string_literal(&path.to_string_lossy())
                );
                conn.execute_batch(&sql)?;
                vec![view_name.clone()]
            }
        };

        let info = MountInfo {
            view_name: view_name.clone(),
            views: views.clone(),
            file_path: path.to_path_buf(),
            format,
            lazy_fallback,
        };
        guard.mounted.push(MountedFile {
            view_name,
            views,
            file_path: path.to_path_buf(),
            format,
            lazy_load: lazy_used,
        });
        Ok(info)
    }

    /// Ensures `sqlite_scanner` is loaded on the current connection. Returns
    /// false when it is already marked unavailable (no retry) or loading
    /// fails (marks it unavailable for the lifetime of this engine).
    fn ensure_sqlite_scanner(&self, guard: &mut EngineInner) -> bool {
        if guard.sqlite_scanner_loaded {
            return true;
        }
        if guard.sqlite_scanner_unavailable {
            return false;
        }
        let loaded = match guard.conn.as_ref() {
            Some(conn) => load_sqlite_scanner(conn),
            None => return false,
        };
        if loaded {
            guard.sqlite_scanner_loaded = true;
        } else {
            guard.sqlite_scanner_unavailable = true;
        }
        loaded
    }

    /// Runs a read-only SQL query with the configured timeout.
    ///
    /// Multi-statement input is rejected up front (see
    /// [`has_multiple_statements`]); `duckdb-rs`'s `prepare` executes
    /// intermediate statements, so relying on it alone would be unsafe.
    pub fn run_query(&self, sql: &str) -> Result<QueryResult, DuckAnythingError> {
        self.run_query_inner(sql, self.timeout_secs)
    }

    /// Runs a read-only SQL query with an explicit timeout (in seconds),
    /// overriding the configured default for this single call.
    ///
    /// Semantics are identical to [`Engine::run_query`] except the wall-clock
    /// timeout value is caller-supplied. Used by the MCP `duckanything_run_sql` tool so a
    /// caller can grant a heavier scan more time per-query.
    pub fn run_query_with_timeout(
        &self,
        sql: &str,
        timeout_secs: u64,
    ) -> Result<QueryResult, DuckAnythingError> {
        self.run_query_inner(sql, timeout_secs)
    }

    /// Exports the result of a read-only query to `target`.
    ///
    /// Channels: `COPY ... TO` for csv/json/parquet, `ATTACH` + `CREATE OR
    /// REPLACE TABLE ... AS` for duckdb database files, and an in-engine
    /// renderer for GitHub-flavored Markdown tables (truncated to `max_rows`).
    ///
    /// Pipeline: read-only + single-statement checks → format-specific option
    /// checks → [`validate_export_path`] (export dir, collisions, overwrite) →
    /// export on a worker thread under the engine timeout. Any failure after
    /// the export has been launched removes the (potentially partial) target
    /// file.
    pub fn export_query(
        &self,
        sql: &str,
        target: &Path,
        format: ExportFormat,
        opts: ExportOptions,
    ) -> Result<ExportResult, DuckAnythingError> {
        tracing::debug!(sql = %sql, target = %target.display(), format = format.as_str(), "export_query");
        if !is_readonly_sql(sql) {
            return Err(DuckAnythingError::ReadOnlyViolation(sql.to_string()));
        }
        if has_multiple_statements(sql) {
            return Err(DuckAnythingError::Sql(
                "multiple statements are not allowed in a single query".to_string(),
            ));
        }

        // Reject options that belong to a different format instead of silently
        // ignoring a caller's explicit intent.
        if opts.table_name.is_some() && format != ExportFormat::Duckdb {
            return Err(DuckAnythingError::Export(
                "table_name is only valid for the duckdb format".to_string(),
            ));
        }
        if opts.max_rows.is_some() && format != ExportFormat::Markdown {
            return Err(DuckAnythingError::Export(
                "max_rows is only valid for the markdown format".to_string(),
            ));
        }
        // Export table names use the relaxed identifier rules (leading `_` is
        // fine) — deliberately not the stricter mount-alias validator.
        let table_name = if format == ExportFormat::Duckdb {
            let name = opts.table_name.as_deref().unwrap_or("data");
            validate_identifier(name).map_err(|e| DuckAnythingError::Export(e.to_string()))?;
            Some(name.to_string())
        } else {
            None
        };

        // Collect the mounted file paths under a short lock: path validation
        // canonicalizes every entry and must not hold the engine mutex.
        let mounted_paths: Vec<PathBuf> = {
            let guard = self.inner.lock().unwrap();
            guard.mounted.iter().map(|m| m.file_path.clone()).collect()
        };
        if opts.allow_any_path {
            validate_export_target_common(target, opts.overwrite, &mounted_paths)?;
        } else {
            validate_export_path(
                target,
                self.export_dir.as_deref(),
                opts.overwrite,
                &mounted_paths,
            )?;
        }

        let timeout = opts.timeout_secs.unwrap_or(self.timeout_secs);
        // A trailing semicolon is legal for `prepare` but not inside
        // `COPY (...) TO ...` or a parenthesized CTAS body, so strip it first.
        let inner_sql = sql.trim().trim_end_matches(';').trim_end();

        // Same remote-readiness guarantee as `run_query_inner`: exported SQL
        // may read from `s3://` / `http(s)://` directly.
        if inner_sql.contains("s3://")
            || inner_sql.contains("http://")
            || inner_sql.contains("https://")
        {
            self.ensure_remote_ready()?;
        }

        if format == ExportFormat::Markdown {
            let max_rows = opts.max_rows.unwrap_or(self.max_rows);
            return self.export_markdown(inner_sql, target, max_rows, timeout);
        }

        if let Some(table_name) = table_name {
            return self.export_duckdb(inner_sql, target, &table_name, opts.overwrite, timeout);
        }

        let copy_options = match format {
            ExportFormat::Csv => "FORMAT csv, HEADER true",
            ExportFormat::Json => "FORMAT json, ARRAY true",
            ExportFormat::Parquet => "FORMAT parquet",
            _ => unreachable!("only copy formats reach this point"),
        };
        let copy_sql = format!(
            "COPY ({inner_sql}) TO {} ({copy_options})",
            sql_string_literal(&target.to_string_lossy())
        );
        tracing::debug!(copy_sql = %copy_sql, timeout_secs = timeout, "export copy");

        let rows_exported =
            match self.run_on_worker(move |conn| execute_copy(conn, &copy_sql), timeout) {
                Ok(rows) => rows,
                Err(e) => {
                    remove_partial_export(target);
                    return Err(e);
                }
            };

        finish_export(target, format, rows_exported)
    }

    /// Duckdb export channel: `ATTACH` the target file, create (or replace)
    /// `table_name` from `sql`, count its rows and `DETACH`, all in one worker
    /// job so the query timeout covers the whole sequence.
    ///
    /// With `overwrite`, the already-validated target file is removed first so
    /// every export produces a virgin database (no stale tables can survive a
    /// `CREATE OR REPLACE`). Any failure after `ATTACH` attempts a best-effort
    /// `DETACH` — an attached file stays locked and would break the next
    /// overwrite — and the outer caller removes the partial file.
    fn export_duckdb(
        &self,
        sql: &str,
        target: &Path,
        table_name: &str,
        overwrite: bool,
        timeout: u64,
    ) -> Result<ExportResult, DuckAnythingError> {
        if overwrite {
            match fs::remove_file(target) {
                Ok(()) => tracing::debug!(
                    path = %target.display(),
                    "removed previous export database"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(DuckAnythingError::Export(format!(
                        "cannot replace export target '{}': {e}",
                        target.display()
                    )));
                }
            }
        }

        let attach_sql = format!(
            "ATTACH {} AS duckanything_export",
            sql_string_literal(&target.to_string_lossy())
        );
        let ctas_sql = format!(
            "CREATE OR REPLACE TABLE duckanything_export.{} AS ({sql})",
            quote_identifier(table_name)
        );
        let count_sql = format!(
            "SELECT count(*) FROM duckanything_export.{}",
            quote_identifier(table_name)
        );
        tracing::debug!(
            attach_sql = %attach_sql,
            ctas_sql = %ctas_sql,
            timeout_secs = timeout,
            "export duckdb"
        );

        let rows_exported = match self.run_on_worker(
            move |conn| execute_duckdb_export(conn, &attach_sql, &ctas_sql, &count_sql),
            timeout,
        ) {
            Ok(rows) => rows,
            Err(e) => {
                remove_partial_export(target);
                return Err(e);
            }
        };

        finish_export(target, ExportFormat::Duckdb, rows_exported)
    }

    /// Markdown export channel: run the query through [`Engine::run_query_inner`]
    /// (so readonly/multi-statement checks and the wall-clock timeout apply),
    /// truncate to `max_rows`, render a GitHub-flavored table and write it.
    ///
    /// Rendering happens in memory after the (timeout-protected) query
    /// completes; the final `fs::write` is plain IO and needs no worker.
    fn export_markdown(
        &self,
        sql: &str,
        target: &Path,
        max_rows: usize,
        timeout: u64,
    ) -> Result<ExportResult, DuckAnythingError> {
        let mut result = match self.run_query_inner(sql, timeout) {
            Ok(result) => result,
            Err(e) => {
                remove_partial_export(target);
                return Err(e);
            }
        };
        if result.rows.len() > max_rows {
            result.rows.truncate(max_rows);
        }
        let rows_exported = result.rows.len();

        let markdown = render_markdown_table(&result);
        if let Err(e) = fs::write(target, markdown) {
            remove_partial_export(target);
            return Err(DuckAnythingError::Export(format!(
                "cannot write markdown export '{}': {e}",
                target.display()
            )));
        }

        finish_export(target, ExportFormat::Markdown, rows_exported)
    }

    /// Shared implementation of [`Engine::run_query`] /
    /// [`Engine::run_query_with_timeout`] with a parameterized timeout.
    fn run_query_inner(&self, sql: &str, timeout: u64) -> Result<QueryResult, DuckAnythingError> {
        tracing::debug!(sql = %sql, timeout_secs = timeout, "run_query");
        if !is_readonly_sql(sql) {
            return Err(DuckAnythingError::ReadOnlyViolation(sql.to_string()));
        }
        if has_multiple_statements(sql) {
            return Err(DuckAnythingError::Sql(
                "multiple statements are not allowed in a single query".to_string(),
            ));
        }

        let sql = sql.to_string();
        // Ad-hoc SQL may reference `s3://` / `http(s)://` directly without any
        // remote mount having been created; make sure httpfs + the S3 secret
        // are registered before the query runs (no-op when already loaded).
        if sql.contains("s3://") || sql.contains("http://") || sql.contains("https://") {
            self.ensure_remote_ready()?;
        }
        self.run_on_worker(move |conn| execute_query(conn, &sql), timeout)
    }

    /// Runs `job` on a worker thread that takes ownership of the connection,
    /// enforcing a wall-clock `timeout` via `InterruptHandle`.
    ///
    /// The connection is returned by the worker and restored on success and
    /// on interrupt-then-unwind; only a worker that stays stuck after the
    /// interrupt grace period (or panics) triggers a full [`Engine::rebuild`].
    fn run_on_worker<T, F>(&self, job: F, timeout: u64) -> Result<T, DuckAnythingError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, DuckAnythingError> + Send + 'static,
    {
        let mut guard = self.inner.lock().unwrap();
        let mut conn = guard
            .conn
            .take()
            .ok_or_else(|| DuckAnythingError::Sql("engine connection is busy".to_string()))?;
        let interrupt = guard.interrupt.clone();

        let (tx, rx) = channel();
        let _ = std::thread::spawn(move || {
            let result = job(&mut conn);
            let _ = tx.send((result, conn));
        });

        match rx.recv_timeout(Duration::from_secs(timeout)) {
            Ok((result, conn)) => {
                guard.conn = Some(conn);
                result
            }
            Err(RecvTimeoutError::Timeout) => {
                interrupt.interrupt();
                match rx.recv_timeout(Duration::from_secs(INTERRUPT_GRACE_SECS)) {
                    // The worker unwound after the interrupt; the connection
                    // is still usable, only the query was cancelled.
                    Ok((_result, conn)) => {
                        guard.conn = Some(conn);
                        tracing::warn!(timeout_secs = timeout, rebuilt = false, "query timed out");
                        Err(DuckAnythingError::Timeout(timeout))
                    }
                    // The worker is stuck even after interrupt: discard the
                    // old connection (the worker thread keeps it and will
                    // drop it when it eventually finishes) and rebuild.
                    Err(_) => {
                        drop(guard);
                        tracing::warn!(
                            timeout_secs = timeout,
                            rebuilt = true,
                            "query timed out; rebuilding connection"
                        );
                        self.rebuild()?;
                        Err(DuckAnythingError::Timeout(timeout))
                    }
                }
            }
            // Worker panicked; the connection was dropped during unwind.
            Err(RecvTimeoutError::Disconnected) => {
                drop(guard);
                tracing::error!("query worker thread panicked; rebuilding connection");
                self.rebuild()?;
                Err(DuckAnythingError::Sql(
                    "query worker thread panicked".to_string(),
                ))
            }
        }
    }

    /// Describes a mounted view: column names, DuckDB type names, and up to
    /// three sample values per column.
    pub fn describe_view(&self, view: &str) -> Result<DescribeResult, DuckAnythingError> {
        // Sample values (respects the configured timeout).
        let sample_sql = format!("SELECT * FROM \"{view}\" LIMIT 3");
        let sample = self.run_query(&sample_sql)?;

        // Native DuckDB type names from the catalog.
        let type_sql = format!(
            "SELECT column_name, data_type FROM duckdb_columns() \
             WHERE table_name = '{}' ORDER BY column_index",
            escape_sql_string(view)
        );
        let type_rows = self.run_query(&type_sql)?;
        let mut type_map: HashMap<String, String> = HashMap::new();
        for row in &type_rows.rows {
            if let (Some(Cell::Text(name)), Some(Cell::Text(ty))) = (row.first(), row.get(1)) {
                type_map.insert(name.clone(), ty.clone());
            }
        }

        let columns = sample
            .columns
            .iter()
            .enumerate()
            .map(|(i, name)| ColumnInfo {
                name: name.clone(),
                type_name: type_map
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| "UNKNOWN".to_string()),
                samples: sample.rows.iter().take(3).map(|r| r[i].clone()).collect(),
            })
            .collect();

        Ok(DescribeResult {
            view_name: view.to_string(),
            columns,
        })
    }

    /// Returns the currently mounted views.
    pub fn list_views(&self) -> Vec<MountedFile> {
        self.inner.lock().unwrap().mounted.clone()
    }

    /// Unmounts a previously mounted file by its primary view name.
    ///
    /// Drops every queryable view belonging to the mount record (for SQLite
    /// mounts this is the whole `<prefix>_<table>` group) and removes the
    /// record so `rebuild` no longer re-mounts it. Unknown view names are an
    /// error; the file on disk is never touched.
    pub fn unmount_file(&self, view_name: &str) -> Result<(), DuckAnythingError> {
        let mut inner = self.inner.lock().unwrap();
        let pos = {
            let mounted = &inner.mounted;
            mounted.iter().position(|m| m.view_name == view_name)
        };
        let pos = pos
            .ok_or_else(|| DuckAnythingError::Sql(format!("view '{view_name}' is not mounted")))?;
        let record = inner.mounted.remove(pos);
        let views = record.views.clone();
        let conn = inner.conn.as_mut().ok_or_else(|| {
            DuckAnythingError::Sql("engine connection is unavailable".to_string())
        })?;
        for view in &views {
            let quoted = quote_identifier(view);
            // SQLite mounts are materialized as tables; everything else is a
            // view. Try the view form first, then the table form.
            let drop_sql = format!("DROP VIEW IF EXISTS {quoted}");
            match conn.execute_batch(&drop_sql) {
                Ok(()) => {}
                Err(_) => conn
                    .execute_batch(&format!("DROP TABLE IF EXISTS {quoted}"))
                    .map_err(|e| {
                        DuckAnythingError::Sql(format!("failed to drop view '{view}': {e}"))
                    })?,
            };
        }
        if record.format == FileFormat::DuckDb {
            conn.execute_batch(&format!("DETACH {}", quote_identifier(&record.view_name)))
                .map_err(|e| {
                    DuckAnythingError::Sql(format!(
                        "failed to detach database '{}': {e}",
                        record.view_name
                    ))
                })?;
        }
        Ok(())
    }

    /// Lists remote object paths matching a glob pattern (`s3://` or
    /// `http(s)://`), via DuckDB's `glob()` table function (httpfs).
    ///
    /// A pattern ending in `/` lists the immediate children of that prefix;
    /// otherwise the pattern is used as-is (`*` / `**` wildcards allowed).
    /// The result is capped at `limit` paths. Loads httpfs lazily on first
    /// use, exactly like remote mounts.
    pub fn list_remote_files(
        &self,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<String>, DuckAnythingError> {
        if !is_remote_path(Path::new(pattern)) {
            return Err(DuckAnythingError::PathValidation(format!(
                "'{pattern}' is not a remote path; list_remote_files supports \
                 s3:// and http(s):// patterns only"
            )));
        }
        self.ensure_remote_allowed()?;
        if pattern.starts_with("s3://") {
            // A bucket bound to a named connection uses that connection;
            // otherwise fall back to the engine-wide default config.
            let config = self.s3_config_for_pattern(pattern);
            if config.is_configured() {
                return self.list_s3_remote_files_with(&config, pattern, limit);
            }
        }
        self.glob_remote_files(pattern, limit)
    }

    /// Lists remote objects using the named S3 connection `connection_id`
    /// (the GUI browser is opened per connection). Unknown ids are a config
    /// error; `s3://` patterns use the connection's SigV4 lister when it has
    /// an endpoint, otherwise the DuckDB `glob()` fallback.
    pub fn list_remote_files_for(
        &self,
        connection_id: &str,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<String>, DuckAnythingError> {
        let config = self.s3_connection_config(connection_id).ok_or_else(|| {
            DuckAnythingError::Config(format!("unknown S3 connection '{connection_id}'"))
        })?;
        if !is_remote_path(Path::new(pattern)) {
            return Err(DuckAnythingError::PathValidation(format!(
                "'{pattern}' is not a remote path; list_remote_files supports \
                 s3:// and http(s):// patterns only"
            )));
        }
        self.ensure_remote_allowed()?;
        if pattern.starts_with("s3://") && config.is_configured() {
            // Bind the bucket to this connection so a follow-up duckanything_run_sql with
            // the listed s3:// path uses the same credentials.
            if let Ok((bucket, _, _)) = split_s3_pattern(pattern) {
                self.bind_s3_bucket(&bucket, connection_id)?;
            }
            return self.list_s3_remote_files_with(&config, pattern, limit);
        }
        self.glob_remote_files(pattern, limit)
    }

    /// `glob()` fallback for remote patterns that have no configured S3
    /// connection (DuckDB picks up `DUCKANYTHING_S3_*`/httpfs defaults).
    fn glob_remote_files(
        &self,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<String>, DuckAnythingError> {
        self.ensure_remote_ready()?;
        let glob_pattern = if pattern.ends_with('/') {
            format!("{pattern}*")
        } else {
            pattern.to_string()
        };
        let sql = format!(
            "SELECT \"file\" FROM glob({}) LIMIT {}",
            sql_string_literal(&glob_pattern),
            limit
        );
        let result = self.run_query_inner(&sql, self.timeout_secs)?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| match row.into_iter().next() {
                Some(Cell::Text(s)) => Some(s),
                _ => None,
            })
            .collect())
    }

    /// Resolves which S3 configuration serves `pattern`: the named connection
    /// bound to the pattern's bucket, else the engine-wide default.
    fn s3_config_for_pattern(&self, pattern: &str) -> S3Config {
        if let Ok((bucket, _, _)) = split_s3_pattern(pattern) {
            let guard = self.inner.lock().unwrap();
            if let Some(conn_id) = guard.s3_buckets.get(&bucket)
                && let Some(conn) = guard.s3_connections.iter().find(|c| c.id == *conn_id)
            {
                return conn.config.clone();
            }
        }
        self.s3.clone()
    }

    /// Lists `s3://` objects via a single SigV4 ListObjectsV2 request against
    /// the configured endpoint (see `crate::s3::list_objects`).
    ///
    /// "Directory" patterns (`s3://bucket/`, `s3://bucket/data/`) return the
    /// immediate common prefixes (with trailing `/`) followed by the keys.
    /// Glob patterns (`s3://bucket/data/*.parquet`) list one page under the
    /// directory prefix and filter keys with `*` / `?` matching.
    fn list_s3_remote_files_with(
        &self,
        config: &S3Config,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<String>, DuckAnythingError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (bucket, prefix, tail) = split_s3_pattern(pattern)?;
        if tail.is_empty() {
            let listing = crate::s3::list_objects(
                config,
                &bucket,
                &prefix,
                "/",
                limit.min(1000) as u32,
                self.timeout_secs,
            )?;
            let mut out: Vec<String> = listing
                .prefixes
                .iter()
                .map(|p| format!("s3://{bucket}/{p}"))
                .collect();
            out.extend(listing.keys.iter().map(|k| format!("s3://{bucket}/{k}")));
            out.truncate(limit);
            return Ok(out);
        }
        let listing =
            crate::s3::list_objects(config, &bucket, &prefix, "", 1000, self.timeout_secs)?;
        let full_pattern = format!("{prefix}{tail}");
        let keys = listing
            .keys
            .into_iter()
            .filter(|key| crate::s3::glob_match(&full_pattern, key))
            .take(limit)
            .map(|key| format!("s3://{bucket}/{key}"))
            .collect();
        Ok(keys)
    }

    /// Lists all buckets on the configured S3/MinIO endpoint via the S3
    /// ListBuckets API (SigV4 signed). Returns bucket names without the
    /// `s3://` scheme. Requires `DUCKANYTHING_S3_ENDPOINT` (or an explicit
    /// `S3Config` with an endpoint).
    pub fn list_s3_buckets(&self) -> Result<Vec<String>, DuckAnythingError> {
        self.list_s3_buckets_with(&self.s3)
    }

    /// Like [`Self::list_s3_buckets`], but for the named connection
    /// `connection_id`.
    pub fn list_s3_buckets_for(
        &self,
        connection_id: &str,
    ) -> Result<Vec<String>, DuckAnythingError> {
        let config = self.s3_connection_config(connection_id).ok_or_else(|| {
            DuckAnythingError::Config(format!("unknown S3 connection '{connection_id}'"))
        })?;
        self.list_s3_buckets_with(&config)
    }

    fn list_s3_buckets_with(&self, config: &S3Config) -> Result<Vec<String>, DuckAnythingError> {
        self.ensure_remote_allowed()?;
        let configured = config
            .endpoint
            .as_deref()
            .map(|e| !e.trim().is_empty())
            .unwrap_or(false);
        if !configured {
            return Err(DuckAnythingError::Config(
                "未配置 S3：请设置 DUCKANYTHING_S3_ENDPOINT".to_string(),
            ));
        }
        crate::s3::list_buckets(config, self.timeout_secs)
    }

    /// Loads the httpfs extension and applies S3 settings (default secret +
    /// bucket-scoped connection secrets) on the current connection if not
    /// done yet. Shared by remote mounts and remote listings so both stay
    /// lazily initialized.
    fn ensure_remote_ready(&self) -> Result<(), DuckAnythingError> {
        self.ensure_remote_allowed()?;
        let mut guard = self.inner.lock().unwrap();
        self.ensure_remote_ready_inner(&mut guard)
    }

    /// Rejects remote (`s3://` / `http(s)://`) access while the allow-dir
    /// sandbox is enabled: `enable_external_access = false` keeps httpfs from
    /// loading, so remote mounts/queries would fail deep inside DuckDB with
    /// an opaque extension-load error. Fail here with an actionable message.
    fn ensure_remote_allowed(&self) -> Result<(), DuckAnythingError> {
        if self.allow_dir.is_some() {
            return Err(DuckAnythingError::Config(
                "已启用 allow_dir 沙箱：S3/https 远程访问不可用（httpfs 无法加载）。\
                 请移除远程数据源，或取消设置 DUCKANYTHING_ALLOW_DIR"
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn ensure_remote_ready_inner(&self, guard: &mut EngineInner) -> Result<(), DuckAnythingError> {
        if guard.httpfs_loaded && !guard.s3_secrets_dirty {
            return Ok(());
        }
        if !guard.httpfs_loaded {
            {
                let conn = guard.conn.as_ref().ok_or_else(|| {
                    DuckAnythingError::Sql("engine connection is busy".to_string())
                })?;
                crate::s3::ensure_httpfs(conn)?;
                self.s3.apply(conn)?;
            }
            guard.httpfs_loaded = true;
        }
        let stmts = self.scoped_secret_statements(guard);
        if !stmts.is_empty() {
            let conn = guard
                .conn
                .as_ref()
                .ok_or_else(|| DuckAnythingError::Sql("engine connection is busy".to_string()))?;
            conn.execute_batch(&stmts.join("; "))?;
        }
        guard.s3_secrets_dirty = false;
        Ok(())
    }

    /// `CREATE OR REPLACE SECRET` statements for every bucket bound to a
    /// registered connection. Each carries its own bucket scope so DuckDB can
    /// pick the right credentials for `s3://<bucket>/...` paths.
    fn scoped_secret_statements(&self, guard: &EngineInner) -> Vec<String> {
        let mut buckets: Vec<&String> = guard.s3_buckets.keys().collect();
        buckets.sort();
        let mut out = Vec::new();
        for bucket in buckets {
            let Some(conn_id) = guard.s3_buckets.get(bucket) else {
                continue;
            };
            if let Some(conn) = guard.s3_connections.iter().find(|c| c.id == *conn_id) {
                out.extend(crate::s3::scoped_secret_statements(
                    conn_id,
                    &conn.config,
                    bucket,
                ));
            }
        }
        out
    }

    /// Discards the current connection and re-creates it with all mounted
    /// views re-mounted. Called when a timed-out query leaves the connection
    /// in an unrecoverable state.
    fn rebuild(&self) -> Result<(), DuckAnythingError> {
        let mut guard = self.inner.lock().unwrap();
        // The allow-dir sandbox disables httpfs, so remote mounts cannot be
        // replayed; fail with the actionable message instead of DuckDB's
        // opaque extension-load error.
        if self.allow_dir.is_some() && guard.mounted.iter().any(|m| is_remote_path(&m.file_path)) {
            return self.ensure_remote_allowed();
        }
        let new_conn = match Connection::open_in_memory() {
            Ok(conn) => conn,
            Err(e) => {
                tracing::warn!(error = %e, "rebuild failed");
                return Err(e.into());
            }
        };
        let interrupt = new_conn.interrupt_handle();
        // Re-apply the allow-dir lockdown: a rebuilt connection starts with
        // DuckDB defaults again.
        if let Err(e) = apply_file_access_lockdown(
            &new_conn,
            self.allow_dir.as_deref(),
            self.export_dir.as_deref(),
        ) {
            tracing::warn!(error = %e, "rebuild failed: cannot apply file access lockdown");
            return Err(e);
        }
        let mounted = guard.mounted.clone();
        // Re-load httpfs only when the previous connection actually had it
        // (or a remote mount is pending): INSTALL/LOAD must not touch the
        // network for a local-only engine.
        let needs_httpfs =
            guard.httpfs_loaded || mounted.iter().any(|m| is_remote_path(&m.file_path));
        if needs_httpfs {
            if let Err(e) = crate::s3::ensure_httpfs(&new_conn) {
                tracing::warn!(error = %e, "rebuild failed: cannot load httpfs");
                return Err(e);
            }
            if let Err(e) = self.s3.apply(&new_conn) {
                tracing::warn!(error = %e, "rebuild failed: cannot apply S3 settings");
                return Err(e);
            }
            let scoped = self.scoped_secret_statements(&guard);
            if !scoped.is_empty()
                && let Err(e) = new_conn.execute_batch(&scoped.join("; "))
            {
                tracing::warn!(error = %e, "rebuild failed: cannot apply S3 secrets");
                return Err(e.into());
            }
        }
        // Re-load sqlite_scanner only when a lazy SQLite mount needs it or
        // the previous connection had it loaded. A sticky unavailable flag
        // (e.g. allow-dir lockdown, no network on first install) disables the
        // retry: replay then materializes instead.
        let needs_sqlite_scanner = !guard.sqlite_scanner_unavailable
            && (guard.sqlite_scanner_loaded
                || mounted
                    .iter()
                    .any(|m| m.format == FileFormat::Sqlite && m.lazy_load));
        let mut sqlite_scanner_loaded = false;
        if needs_sqlite_scanner {
            if load_sqlite_scanner(&new_conn) {
                sqlite_scanner_loaded = true;
            } else {
                guard.sqlite_scanner_unavailable = true;
            }
        }
        for m in &mounted {
            let result = match m.format {
                FileFormat::Sqlite if m.lazy_load && sqlite_scanner_loaded => {
                    mount_sqlite_lazy(&new_conn, &m.file_path, &m.view_name).map(|_| ())
                }
                FileFormat::Sqlite => {
                    materialize_sqlite(&new_conn, &m.file_path, &m.view_name).map(|_| ())
                }
                FileFormat::DuckDb => {
                    mount_duckdb(&new_conn, &m.file_path, &m.view_name).map(|_| ())
                }
                _ => {
                    let sql = format!(
                        "CREATE VIEW \"{}\" AS SELECT * FROM {}({})",
                        m.view_name,
                        m.format.read_fn(),
                        sql_string_literal(&m.file_path.to_string_lossy())
                    );
                    new_conn
                        .execute_batch(&sql)
                        .map_err(DuckAnythingError::from)
                }
            };
            if let Err(e) = result {
                tracing::warn!(error = %e, view = %m.view_name, "rebuild failed");
                return Err(e);
            }
        }
        guard.conn = Some(new_conn);
        guard.interrupt = interrupt;
        guard.httpfs_loaded = needs_httpfs;
        guard.sqlite_scanner_loaded = sqlite_scanner_loaded;
        if needs_httpfs {
            // The scoped connection secrets were re-applied above.
            guard.s3_secrets_dirty = false;
        }
        tracing::info!(views = mounted.len(), "engine connection rebuilt");
        Ok(())
    }
}

/// SQLite file header magic (`SQLite format 3\0`).
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// DuckDB storage header magic at byte offset 8 (v0.10+ layout: bytes 0-7 are
/// a checksum, bytes 8-11 are `DUCK`).
const DUCKDB_MAGIC: &[u8; 4] = b"DUCK";

/// Sniffs the first 16 bytes of a database file to tell SQLite from DuckDB.
fn sniff_database_format(path: &Path) -> Result<FileFormat, DuckAnythingError> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut header = [0u8; 16];
    let mut filled = 0;
    while filled < header.len() {
        match file.read(&mut header[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    let header = &header[..filled];
    if header == SQLITE_MAGIC.as_slice() {
        Ok(FileFormat::Sqlite)
    } else if header.len() >= 12 && &header[8..12] == DUCKDB_MAGIC.as_slice() {
        Ok(FileFormat::DuckDb)
    } else {
        Err(DuckAnythingError::UnsupportedFormat(format!(
            "unrecognized database file '{}' (neither SQLite nor DuckDB)",
            path.display()
        )))
    }
}

/// Whether `path` is a local SQLite database: `.sqlite`/`.sqlite3` by
/// extension, or `.db`/`.duckdb` whose header sniffs as SQLite. Remote paths
/// and non-database extensions are never SQLite.
fn is_local_sqlite_path(path: &Path) -> bool {
    if is_remote_path(path) {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "sqlite" | "sqlite3" => true,
        "db" | "duckdb" => matches!(sniff_database_format(path), Ok(FileFormat::Sqlite)),
        _ => false,
    }
}

/// Loads DuckDB's `sqlite_scanner` extension (needed for `sqlite_scan`).
///
/// Tries the Windows bundle before the usual DuckDB cache and online
/// `INSTALL` + `LOAD` (downloads the signed extension once).
/// Returns false when neither works; callers fall back to materialization.
fn load_sqlite_scanner(conn: &Connection) -> bool {
    // A bare LOAD can trigger an online install. Try the signed Windows
    // sidecar first, resolving it beside the executable, not the user's data.
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        let scanner = exe.with_file_name("sqlite_scanner.duckdb_extension");
        if scanner.is_file() {
            let path = sql_string_literal(&scanner.to_string_lossy());
            match conn.execute_batch(&format!("LOAD {path}")) {
                Ok(()) => return true,
                Err(e) => tracing::warn!(error = %e, "cannot load bundled SQLite scanner"),
            }
        }
    }
    if conn.execute_batch("LOAD sqlite_scanner").is_ok() {
        return true;
    }
    match conn.execute_batch("INSTALL sqlite_scanner; LOAD sqlite_scanner") {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "sqlite_scanner extension unavailable; falling back to materialization"
            );
            false
        }
    }
}

/// Rows sampled to infer column types for lazy SQLite views (same inference
/// as full materialization).
const SQLITE_LAZY_SAMPLE_ROWS: usize = 100;

/// Exposes every user table of the SQLite file at `path` as a view over
/// `sqlite_scan` (no rows loaded into memory). Column types are aligned with
/// the materialized path: columns that `sqlite_scan` reports as `BLOB` but
/// sampling infers as `VARCHAR` (untyped/mixed/all-NULL columns) are wrapped
/// in `CAST(... AS VARCHAR)`. Returns the list of created view names.
fn mount_sqlite_lazy(
    conn: &Connection,
    path: &Path,
    prefix: &str,
) -> Result<Vec<String>, DuckAnythingError> {
    let reader = SqliteReader::open(path)?;
    let tables = reader.user_tables()?;
    let path_lit = sql_string_literal(&path.to_string_lossy());
    let mut views = Vec::with_capacity(tables.len());
    for (source, view) in assign_view_names(prefix, &tables) {
        let from = format!("sqlite_scan({}, {})", path_lit, sql_string_literal(&source));
        let quoted_view = quote_identifier(&view);
        conn.execute_batch(&format!(
            "CREATE VIEW {quoted_view} AS SELECT * FROM {from}"
        ))?;
        let (sample_cols, sample_types) =
            reader.sample_column_meta(&source, SQLITE_LAZY_SAMPLE_ROWS)?;
        let described = describe_query_columns(conn, &format!("SELECT * FROM {quoted_view}"))?;
        let cast_cols: Vec<&str> = sample_cols
            .iter()
            .zip(sample_types.iter().copied())
            .filter(|(name, expected)| {
                *expected == "VARCHAR"
                    && described
                        .iter()
                        .any(|(dname, dtype)| dname == *name && dtype.eq_ignore_ascii_case("BLOB"))
            })
            .map(|(name, _)| name.as_str())
            .collect();
        if !cast_cols.is_empty() && !described.is_empty() {
            let select_items: Vec<String> = described
                .iter()
                .map(|(name, _)| {
                    let id = quote_identifier(name);
                    if cast_cols.contains(&name.as_str()) {
                        format!("CAST({id} AS VARCHAR) AS {id}")
                    } else {
                        id
                    }
                })
                .collect();
            conn.execute_batch(&format!(
                "CREATE OR REPLACE VIEW {quoted_view} AS SELECT {} FROM {from}",
                select_items.join(", ")
            ))?;
        }
        views.push(view);
    }
    Ok(views)
}

/// Runs `DESCRIBE <select_sql>` and returns `(column_name, column_type)` pairs
/// in select order.
fn describe_query_columns(
    conn: &Connection,
    select_sql: &str,
) -> Result<Vec<(String, String)>, DuckAnythingError> {
    let mut stmt = conn.prepare(&format!("DESCRIBE {select_sql}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// ATTACHes a DuckDB database read-only as `prefix` and exposes each user
/// table as a `{prefix}_{sanitized_table}` view. On failure the partial state
/// (created views + attachment) is cleaned up best-effort.
fn mount_duckdb(
    conn: &Connection,
    path: &Path,
    prefix: &str,
) -> Result<Vec<String>, DuckAnythingError> {
    let quoted_prefix = quote_identifier(prefix);
    conn.execute_batch(&format!(
        "ATTACH {} AS {} (READ_ONLY)",
        sql_string_literal(&path.to_string_lossy()),
        quoted_prefix
    ))?;
    let mut created: Vec<String> = Vec::new();
    let outcome = (|| -> Result<Vec<String>, DuckAnythingError> {
        let list_sql = format!(
            "SELECT schema_name, table_name FROM duckdb_tables() \
             WHERE database_name = {} AND internal = false \
             ORDER BY schema_name, table_name",
            sql_string_literal(prefix)
        );
        let mut stmt = conn.prepare(&list_sql)?;
        let tables: Vec<(String, String)> = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        if tables.is_empty() {
            return Err(DuckAnythingError::Sql(format!(
                "no user tables found in '{}'; nothing to mount",
                path.display()
            )));
        }
        // Tables may live in non-`main` schemas, so the view definition must
        // use the fully qualified `db.schema.table` name. Views for `main`
        // tables keep the `{prefix}_{table}` name; other schemas get the
        // schema folded into the view name (`{prefix}_{schema}_{table}`).
        let labels: Vec<String> = tables
            .iter()
            .map(|(schema, table)| {
                if schema == "main" {
                    table.clone()
                } else {
                    format!("{schema}.{table}")
                }
            })
            .collect();
        let mut views = Vec::new();
        for ((schema, table), (_, view_name)) in
            tables.iter().zip(assign_view_names(prefix, &labels))
        {
            conn.execute_batch(&format!(
                "CREATE VIEW {} AS SELECT * FROM {}.{}.{}",
                quote_identifier(&view_name),
                quoted_prefix,
                quote_identifier(schema),
                quote_identifier(table)
            ))?;
            created.push(view_name.clone());
            views.push(view_name);
        }
        Ok(views)
    })();
    if outcome.is_err() {
        for view in &created {
            let _ = conn.execute_batch(&format!("DROP VIEW IF EXISTS {}", quote_identifier(view)));
        }
        let _ = conn.execute_batch(&format!("DETACH {quoted_prefix}"));
    }
    outcome
}

/// Prepares and executes `sql`, converting the Arrow result into [`QueryResult`].
fn execute_query(conn: &mut Connection, sql: &str) -> Result<QueryResult, DuckAnythingError> {
    let mut stmt = conn.prepare(sql)?;
    let arrow = stmt.query_arrow([])?;
    let schema = arrow.get_schema();
    let columns: Vec<String> = schema
        .fields()
        .iter()
        .map(|f| f.name().to_string())
        .collect();

    let mut rows: Vec<Vec<Cell>> = Vec::new();
    for batch in arrow {
        let ncols = batch.num_columns();
        let nrows = batch.num_rows();
        for r in 0..nrows {
            let mut row = Vec::with_capacity(ncols);
            for col in batch.columns() {
                row.push(array_value_to_cell(col.as_ref(), r));
            }
            rows.push(row);
        }
    }
    Ok(QueryResult {
        columns,
        rows,
        truncated: None,
    })
}

/// Executes a `COPY (...) TO ...` statement and returns the exported row
/// count.
///
/// DuckDB reports the copied rows as a single `Count` column in the statement
/// result; `Statement::execute` would return 0 for COPY (its changed-rows
/// count only covers DML), so the row is read through `query_row` instead.
fn execute_copy(conn: &mut Connection, copy_sql: &str) -> Result<usize, DuckAnythingError> {
    let count: i64 = conn.query_row(copy_sql, [], |row| row.get(0))?;
    Ok(count.max(0) as usize)
}

/// Runs the duckdb export sequence on one connection: `ATTACH` → CTAS →
/// `count(*)` of the new table → `DETACH`, returning the row count.
///
/// `DETACH` runs even when the build step fails: leaving the target database
/// attached keeps its file locked and makes a later overwrite fail. A detach
/// failure after a successful build is reported (the connection would stay
/// poisoned for the fixed alias); after a failed build it is only logged.
fn execute_duckdb_export(
    conn: &mut Connection,
    attach_sql: &str,
    ctas_sql: &str,
    count_sql: &str,
) -> Result<usize, DuckAnythingError> {
    conn.execute_batch(attach_sql)?;
    let build = (|| -> Result<usize, DuckAnythingError> {
        conn.execute_batch(ctas_sql)?;
        let count: i64 = conn.query_row(count_sql, [], |row| row.get(0))?;
        Ok(count.max(0) as usize)
    })();
    let detach = conn.execute_batch("DETACH duckanything_export");
    match build {
        Ok(rows) => {
            detach?;
            Ok(rows)
        }
        Err(err) => {
            if let Err(e) = detach {
                tracing::warn!(
                    error = %e,
                    "failed to detach export database after failed export"
                );
            }
            Err(err)
        }
    }
}

/// Reads the final size of a successfully written export target and assembles
/// the [`ExportResult`]. A missing/unreadable target (should not happen after a
/// successful write) removes the partial file and reports an export error.
fn finish_export(
    target: &Path,
    format: ExportFormat,
    rows_exported: usize,
) -> Result<ExportResult, DuckAnythingError> {
    let bytes_written = match fs::metadata(target) {
        Ok(meta) => meta.len(),
        Err(e) => {
            remove_partial_export(target);
            return Err(DuckAnythingError::Export(format!(
                "cannot read exported file '{}': {e}",
                target.display()
            )));
        }
    };
    tracing::info!(
        target = %target.display(),
        format = format.as_str(),
        rows = rows_exported,
        bytes = bytes_written,
        "export complete"
    );
    Ok(ExportResult {
        rows_exported,
        bytes_written,
        format,
        path: target.to_path_buf(),
    })
}

/// GitHub-flavored Markdown table for `result` (already truncated by the
/// caller). Ends with exactly one newline.
///
/// Cells use the shared [`cell_to_string`] rendering; `|` is backslash-escaped
/// and newlines become `<br>` so the table structure cannot be broken.
fn render_markdown_table(result: &QueryResult) -> String {
    let mut out = String::new();

    out.push('|');
    for col in &result.columns {
        out.push(' ');
        out.push_str(&markdown_escape(col));
        out.push_str(" |");
    }
    out.push('\n');

    out.push('|');
    for _ in &result.columns {
        out.push_str(" --- |");
    }
    out.push('\n');

    for row in &result.rows {
        out.push('|');
        for cell in row {
            out.push(' ');
            out.push_str(&markdown_escape(&cell_to_string(cell)));
            out.push_str(" |");
        }
        out.push('\n');
    }

    out
}

/// Escapes a value for one Markdown table cell: `|` → `\|`, CR/LF → `<br>`.
fn markdown_escape(s: &str) -> String {
    s.replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace(['\r', '\n'], "<br>")
}

/// Best-effort removal of a partially written export target. A missing file
/// is fine; any other error is logged and does not mask the primary failure.
fn remove_partial_export(target: &Path) {
    match fs::remove_file(target) {
        Ok(()) => tracing::debug!(path = %target.display(), "removed partial export"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            path = %target.display(),
            error = %e,
            "failed to remove partial export"
        ),
    }
}

// ---------------------------------------------------------------------------
// Arrow → Cell value mapping
// ---------------------------------------------------------------------------

/// Converts one cell of an Arrow array to a [`Cell`].
fn array_value_to_cell(array: &dyn Array, row: usize) -> Cell {
    if array.is_null(row) {
        return Cell::Null;
    }
    match array.data_type() {
        DataType::Null => Cell::Null,
        DataType::Boolean => Cell::Bool(array.as_boolean().value(row)),
        DataType::Int8 => Cell::Int(array.as_primitive::<Int8Type>().value(row) as i64),
        DataType::Int16 => Cell::Int(array.as_primitive::<Int16Type>().value(row) as i64),
        DataType::Int32 => Cell::Int(array.as_primitive::<Int32Type>().value(row) as i64),
        DataType::Int64 => Cell::Int(array.as_primitive::<Int64Type>().value(row)),
        DataType::UInt8 => Cell::UInt(array.as_primitive::<UInt8Type>().value(row) as u64),
        DataType::UInt16 => Cell::UInt(array.as_primitive::<UInt16Type>().value(row) as u64),
        DataType::UInt32 => Cell::UInt(array.as_primitive::<UInt32Type>().value(row) as u64),
        DataType::UInt64 => Cell::UInt(array.as_primitive::<UInt64Type>().value(row)),
        DataType::Float16 => Cell::Float(array.as_primitive::<Float16Type>().value(row).to_f64()),
        DataType::Float32 => Cell::Float(array.as_primitive::<Float32Type>().value(row) as f64),
        DataType::Float64 => Cell::Float(array.as_primitive::<Float64Type>().value(row)),
        DataType::Utf8 => Cell::Text(array.as_string::<i32>().value(row).to_string()),
        DataType::LargeUtf8 => Cell::Text(array.as_string::<i64>().value(row).to_string()),
        DataType::Utf8View => Cell::Text(array.as_string_view().value(row).to_string()),
        DataType::Binary => Cell::Blob(array.as_binary::<i32>().value(row).to_vec()),
        DataType::LargeBinary => Cell::Blob(array.as_binary::<i64>().value(row).to_vec()),
        DataType::BinaryView => Cell::Blob(array.as_binary_view().value(row).to_vec()),
        DataType::FixedSizeBinary(_) => {
            Cell::Blob(array.as_fixed_size_binary().value(row).to_vec())
        }
        DataType::Date32 => Cell::Date(format_iso_date(
            array.as_primitive::<Date32Type>().value(row) as i64,
        )),
        DataType::Date64 => {
            let millis = array.as_primitive::<Date64Type>().value(row);
            Cell::Date(format_iso_date(millis.div_euclid(86_400_000)))
        }
        DataType::Timestamp(unit, _) => {
            let (secs, subsec_nanos) = match unit {
                TimeUnit::Second => {
                    let v = array.as_primitive::<TimestampSecondType>().value(row);
                    (v, 0)
                }
                TimeUnit::Millisecond => {
                    let v = array.as_primitive::<TimestampMillisecondType>().value(row);
                    (v.div_euclid(1000), (v.rem_euclid(1000) * 1_000_000) as u32)
                }
                TimeUnit::Microsecond => {
                    let v = array.as_primitive::<TimestampMicrosecondType>().value(row);
                    (
                        v.div_euclid(1_000_000),
                        (v.rem_euclid(1_000_000) * 1000) as u32,
                    )
                }
                TimeUnit::Nanosecond => {
                    let v = array.as_primitive::<TimestampNanosecondType>().value(row);
                    (
                        v.div_euclid(1_000_000_000),
                        v.rem_euclid(1_000_000_000) as u32,
                    )
                }
            };
            Cell::Timestamp(format_iso_timestamp(secs, subsec_nanos))
        }
        DataType::Time32(unit) => {
            let nanos = match unit {
                TimeUnit::Second => {
                    array.as_primitive::<Time32SecondType>().value(row) as i64 * 1_000_000_000
                }
                TimeUnit::Millisecond => {
                    array.as_primitive::<Time32MillisecondType>().value(row) as i64 * 1_000_000
                }
                // Time32 only supports Second/Millisecond per the Arrow spec.
                _ => 0,
            };
            Cell::Time(format_iso_time(nanos))
        }
        DataType::Time64(unit) => {
            let nanos = match unit {
                TimeUnit::Microsecond => {
                    array.as_primitive::<Time64MicrosecondType>().value(row) * 1000
                }
                TimeUnit::Nanosecond => array.as_primitive::<Time64NanosecondType>().value(row),
                // Time64 only supports Microsecond/Nanosecond per the Arrow spec.
                _ => 0,
            };
            Cell::Time(format_iso_time(nanos))
        }
        DataType::Decimal32(_, scale) => Cell::Decimal(format_decimal_str(
            &array.as_primitive::<Decimal32Type>().value(row).to_string(),
            *scale as u8,
        )),
        DataType::Decimal64(_, scale) => Cell::Decimal(format_decimal_str(
            &array.as_primitive::<Decimal64Type>().value(row).to_string(),
            *scale as u8,
        )),
        DataType::Decimal128(_, scale) => Cell::Decimal(format_decimal_str(
            &array
                .as_primitive::<Decimal128Type>()
                .value(row)
                .to_string(),
            *scale as u8,
        )),
        DataType::Decimal256(_, scale) => Cell::Decimal(format_decimal_str(
            &array
                .as_primitive::<Decimal256Type>()
                .value(row)
                .to_string(),
            *scale as u8,
        )),
        DataType::List(_) => Cell::List(list_to_cells(array.as_list::<i32>(), row)),
        DataType::LargeList(_) => Cell::List(list_to_cells(array.as_list::<i64>(), row)),
        DataType::FixedSizeList(_, _) => {
            let values = array.as_fixed_size_list().value(row);
            Cell::List(
                (0..values.len())
                    .map(|i| array_value_to_cell(values.as_ref(), i))
                    .collect(),
            )
        }
        DataType::Struct(_) => {
            let s = array.as_struct();
            let names = s.column_names();
            let fields: Vec<(String, Cell)> = names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    (
                        name.to_string(),
                        array_value_to_cell(s.column(i).as_ref(), row),
                    )
                })
                .collect();
            Cell::Struct(fields)
        }
        DataType::Map(_, _) => {
            let entries = array.as_map().value(row); // StructArray, one row per entry
            let nrows = entries.len();
            let mut list = Vec::with_capacity(nrows);
            for r in 0..nrows {
                let fields = vec![
                    (
                        "key".to_string(),
                        array_value_to_cell(entries.column(0).as_ref(), r),
                    ),
                    (
                        "value".to_string(),
                        array_value_to_cell(entries.column(1).as_ref(), r),
                    ),
                ];
                list.push(Cell::Struct(fields));
            }
            Cell::List(list)
        }
        DataType::Dictionary(_, _) => dictionary_value(array, row),
        // Rare in CSV/JSON/Parquet workflows; degrade to a Text placeholder.
        // TODO: map Interval/Duration/Union/RunEndEncoded/ListView to richer
        // Cell representations if these types become relevant.
        DataType::Interval(_)
        | DataType::Duration(_)
        | DataType::Union(_, _)
        | DataType::RunEndEncoded(_, _)
        | DataType::ListView(_)
        | DataType::LargeListView(_) => Cell::Text(format!("<{}>", array.data_type())),
    }
}

/// Converts a list row into a `Vec<Cell>` (recursive).
fn list_to_cells<O: OffsetSizeTrait>(list: &GenericListArray<O>, row: usize) -> Vec<Cell> {
    let len = list.value_length(row).to_usize().unwrap_or(0);
    let values = list.value(row);
    (0..len)
        .map(|i| array_value_to_cell(values.as_ref(), i))
        .collect()
}

/// Converts a dictionary-encoded value by looking up the key in the values array.
fn dictionary_value(array: &dyn Array, row: usize) -> Cell {
    let dict = array.as_any_dictionary();
    let keys = dict.keys();
    let values = dict.values();
    let key: Option<usize> = match keys.data_type() {
        DataType::Int8 => Some(keys.as_primitive::<Int8Type>().value(row) as usize),
        DataType::Int16 => Some(keys.as_primitive::<Int16Type>().value(row) as usize),
        DataType::Int32 => Some(keys.as_primitive::<Int32Type>().value(row) as usize),
        DataType::Int64 => Some(keys.as_primitive::<Int64Type>().value(row) as usize),
        DataType::UInt8 => Some(keys.as_primitive::<UInt8Type>().value(row) as usize),
        DataType::UInt16 => Some(keys.as_primitive::<UInt16Type>().value(row) as usize),
        DataType::UInt32 => Some(keys.as_primitive::<UInt32Type>().value(row) as usize),
        DataType::UInt64 => Some(keys.as_primitive::<UInt64Type>().value(row) as usize),
        _ => None,
    };
    match key {
        Some(k) if k < values.len() => array_value_to_cell(values.as_ref(), k),
        _ => Cell::Null,
    }
}

// ---------------------------------------------------------------------------
// View-name derivation and validation
// ---------------------------------------------------------------------------

/// Applies the view-name cleaning pipeline: non `[a-zA-Z0-9_]` → `_`,
/// collapse runs of `_`, trim leading/trailing `_`, lowercase.
fn clean_view_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_underscore = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// Derives a unique view name from a file stem.
///
/// Empty or digit-leading cleaned names fall back to `view_<N>` with an
/// incrementing counter; collisions with existing views get `_2`, `_3`, ...
fn derive_view_name(stem: &str, counter: &mut usize, mounted: &[MountedFile]) -> String {
    let cleaned = clean_view_name(stem);
    let used = |name: &str| mounted.iter().any(|m| m.view_name == name);
    if cleaned.is_empty() || cleaned.starts_with(|c: char| c.is_ascii_digit()) {
        loop {
            *counter += 1;
            let candidate = format!("view_{}", *counter);
            if !used(&candidate) {
                return candidate;
            }
        }
    } else {
        let mut name = cleaned.clone();
        let mut n = 2;
        while used(&name) {
            name = format!("{cleaned}_{n}");
            n += 1;
        }
        name
    }
}

// ---------------------------------------------------------------------------
// SQLite materialization
// ---------------------------------------------------------------------------

/// Materializes every user table of the SQLite file at `path` into in-memory
/// DuckDB tables named `{prefix}_{table}` (sanitized; `_2`, `_3` suffixes on
/// collisions). Returns the list of created view names.
fn materialize_sqlite(
    conn: &Connection,
    path: &Path,
    prefix: &str,
) -> Result<Vec<String>, DuckAnythingError> {
    let reader = SqliteReader::open(path)?;
    let tables = reader.user_tables()?;
    let mut views = Vec::with_capacity(tables.len());
    for (source, view) in assign_view_names(prefix, &tables) {
        let data = reader.read_table(&source)?;
        create_and_fill(conn, &view, &data)?;
        views.push(view);
    }
    Ok(views)
}

/// Creates one DuckDB table from materialized SQLite data and inserts all rows.
fn create_and_fill(
    conn: &Connection,
    view: &str,
    data: &SqliteTableData,
) -> Result<(), DuckAnythingError> {
    let column_defs: Vec<String> = data
        .column_names
        .iter()
        .zip(&data.column_types)
        .map(|(name, ty)| format!("\"{}\" {ty}", name.replace('"', "\"\"")))
        .collect();
    conn.execute_batch(&format!(
        "CREATE TABLE \"{}\" ({})",
        view,
        column_defs.join(", ")
    ))?;
    if data.rows.is_empty() {
        return Ok(());
    }
    let width = data.column_names.len();
    let placeholders: Vec<String> = (1..=width).map(|i| format!("?{i}")).collect();
    let insert_sql = format!(
        "INSERT INTO \"{}\" VALUES ({})",
        view,
        placeholders.join(", ")
    );
    let mut stmt = conn.prepare(&insert_sql)?;
    for row in &data.rows {
        let params: Vec<duckdb::types::Value> = row
            .iter()
            .enumerate()
            .map(|(i, v)| to_duckdb_value(v, data.column_types[i]))
            .collect();
        stmt.execute(duckdb::params_from_iter(params.iter()))?;
    }
    Ok(())
}

/// Converts a materialized SQLite cell into a DuckDB bind parameter.
///
/// Homogeneous columns map storage-class-for-storage-class; mixed columns are
/// VARCHAR, so non-text values are stringified (blobs as lowercase hex,
/// matching the JSON rendering in `format.rs`).
fn to_duckdb_value(v: &rusqlite::types::Value, column_type: &str) -> duckdb::types::Value {
    use rusqlite::types::Value as SV;
    match (v, column_type) {
        (SV::Null, _) => duckdb::types::Value::Null,
        (SV::Integer(i), "BIGINT") => duckdb::types::Value::BigInt(*i),
        (SV::Real(r), "DOUBLE") => duckdb::types::Value::Double(*r),
        (SV::Blob(b), "BLOB") => duckdb::types::Value::Blob(b.clone()),
        (SV::Text(s), _) => duckdb::types::Value::Text(s.clone()),
        (SV::Integer(i), _) => duckdb::types::Value::Text(i.to_string()),
        (SV::Real(r), _) => duckdb::types::Value::Text(r.to_string()),
        (SV::Blob(b), _) => duckdb::types::Value::Text(crate::format::to_hex(b)),
    }
}

/// Validates an explicit alias: it must already be in legal view-name form
/// (`[a-z0-9_]+`, non-empty, not starting with a digit). Aliases are never
/// silently cleaned.
///
/// Stricter than `validate_identifier`: the alias must equal its
/// `clean_view_name` form, so leading/trailing/consecutive underscores and
/// uppercase letters are rejected (historical behavior, kept for backward
/// compatibility of mount aliases).
fn validate_alias(alias: &str) -> Result<(), DuckAnythingError> {
    validate_identifier(alias)?;
    if clean_view_name(alias) != alias {
        return Err(DuckAnythingError::PathValidation(format!(
            "alias '{alias}' is not a valid view name \
             (must match [a-z0-9_]+ and not start with a digit)"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Multi-statement detection
// ---------------------------------------------------------------------------

/// Returns `true` if `sql` contains more than one statement.
///
/// `duckdb-rs`'s `Connection::prepare` executes all intermediate statements
/// of a multi-statement script (see `inner_connection.rs`), so the engine
/// must reject multi-statement input itself. The scan tracks single-quoted
/// string literals, double-quoted identifiers, `--` line comments and
/// `/* */` block comments; a `;` outside those that is followed by anything
/// other than whitespace/comments marks a second statement.
fn has_multiple_statements(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_line_comment {
            if c == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if c == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_single {
            if c == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if c == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'-' if bytes.get(i + 1) == Some(&b'-') => in_line_comment = true,
            b'/' if bytes.get(i + 1) == Some(&b'*') => in_block_comment = true,
            b';' if !rest_is_empty_or_comment(&bytes[i + 1..]) => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Whether the bytes after a `;` contain only whitespace and/or comments.
fn rest_is_empty_or_comment(rest: &[u8]) -> bool {
    let mut i = 0;
    loop {
        while i < rest.len() && rest[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= rest.len() {
            return true;
        }
        if rest[i..].starts_with(b"--") {
            while i < rest.len() && rest[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if rest[i..].starts_with(b"/*") {
            match rest[i + 2..].windows(2).position(|w| w == b"*/") {
                Some(pos) => {
                    i += 2 + pos + 2;
                    continue;
                }
                None => return false, // unterminated block comment counts as content
            }
        }
        return false;
    }
}

// ---------------------------------------------------------------------------
// SQL literal helpers
// ---------------------------------------------------------------------------

/// Wraps `s` in single quotes, doubling embedded quotes (SQL string literal).
pub(crate) fn sql_string_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Locks DuckDB-level file access down to the configured allow directory
/// (security fix for PR #1).
///
/// [`crate::security::validate_path`] only gates explicit `load_file` calls;
/// DuckDB table functions reachable through SQL (`read_csv`, `read_text`,
/// `glob`, `ATTACH`, ...) could still read any host path. When
/// `DUCKANYTHING_ALLOW_DIR` is set, the connection itself is restricted
/// (approach from PR #1):
///
/// - `SET enable_external_access = false` is the **enabling** step: DuckDB's
///   `DBConfig::CanAccessFile` returns `true` unconditionally while external
///   access is on, so `allowed_directories` is never consulted without it.
/// - `SET allowed_directories` limits every local file read *and* write
///   (including `COPY ... TO`) to the allow dir plus the export dir (the
///   resolved default when `export_dir` is unset, so exports keep working).
///   Must be set *before* external access is disabled — the setter throws
///   once `enable_external_access` is off.
/// - `SET lock_configuration = true` stops SQL clients from re-widening the
///   restriction with their own `SET`.
///
/// Trade-off (accepted, same as PR #1): with external access off, httpfs
/// cannot be loaded (`Loading external extensions is disabled through
/// configuration`), so S3/https mounts and queries are unavailable. Remote
/// mounts are rejected up front with a clear error; SQL-level `s3://`/https
/// reads fail with DuckDB's own message.
///
/// No-op when `allow_dir` is `None` (design final: no directory restriction).
fn apply_file_access_lockdown(
    conn: &Connection,
    allow_dir: Option<&Path>,
    export_dir: Option<&Path>,
) -> Result<(), DuckAnythingError> {
    let Some(dir) = allow_dir else {
        return Ok(());
    };
    let mut dirs = vec![canonicalize_config_path(dir, "allow_dir")?];
    let export = match export_dir {
        Some(export) => canonicalize_config_path(export, "export_dir")?,
        // Exports default to `<temp>/duckanything`; include it so `COPY TO`
        // keeps working under the lockdown. `default_export_dir` creates the
        // directory if needed.
        None => crate::security::default_export_dir()?,
    };
    if !dirs.contains(&export) {
        dirs.push(export);
    }
    let list = dirs
        .iter()
        .map(|d| sql_string_literal(&d.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(", ");
    conn.execute_batch(&format!(
        "SET allowed_directories = [{list}]; \
         SET enable_external_access = false; \
         SET lock_configuration = true;"
    ))?;
    Ok(())
}

/// Canonicalizes a configuration path for the lockdown list, mapping the
/// error to a config error with the path spelled out.
fn canonicalize_config_path(path: &Path, what: &str) -> Result<PathBuf, DuckAnythingError> {
    path.canonicalize().map_err(|e| {
        DuckAnythingError::Config(format!(
            "cannot canonicalize {what} '{}': {e}",
            path.display()
        ))
    })
}

/// Double-quotes an identifier, doubling embedded quotes (defense in depth;
/// export table names are already validated by `validate_identifier`).
fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Escapes a string for use inside a single-quoted SQL literal.
fn escape_sql_string(s: &str) -> String {
    s.replace('\'', "''")
}

// ---------------------------------------------------------------------------
// Date / time / decimal formatting (dependency-free)
// ---------------------------------------------------------------------------

/// Formats a decimal integer string with the given scale (e.g. `"12345"`, 2
/// → `"123.45"`).
fn format_decimal_str(int_str: &str, scale: u8) -> String {
    if scale == 0 {
        return int_str.to_string();
    }
    let negative = int_str.starts_with('-');
    let digits = int_str.trim_start_matches('-');
    let scale = scale as usize;
    if digits.len() <= scale {
        let mut s = String::with_capacity(scale + 2);
        if negative {
            s.push('-');
        }
        s.push_str("0.");
        for _ in 0..(scale - digits.len()) {
            s.push('0');
        }
        s.push_str(digits);
        s
    } else {
        let (int_part, frac_part) = digits.split_at(digits.len() - scale);
        let mut s = String::with_capacity(digits.len() + 1);
        if negative {
            s.push('-');
        }
        s.push_str(int_part);
        s.push('.');
        s.push_str(frac_part);
        s
    }
}

/// Formats an ISO-8601 date from days since the Unix epoch.
fn format_iso_date(days_since_epoch: i64) -> String {
    let (y, m, d) = civil_from_days(days_since_epoch);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Formats an ISO-8601 timestamp (naive UTC) from seconds since the epoch
/// plus sub-second nanoseconds.
fn format_iso_timestamp(secs: i64, subsec_nanos: u32) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let h = rem / 3600;
    let mi = (rem % 3600) / 60;
    let s = rem % 60;
    let mut out = format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}");
    if subsec_nanos > 0 {
        let mut frac = format!("{subsec_nanos:09}");
        while frac.ends_with('0') {
            frac.pop();
        }
        out.push('.');
        out.push_str(&frac);
    }
    out
}

/// Formats an ISO-8601 time from nanoseconds since midnight.
fn format_iso_time(nanos_since_midnight: i64) -> String {
    let h = nanos_since_midnight / 3_600_000_000_000;
    let rem = nanos_since_midnight % 3_600_000_000_000;
    let mi = rem / 60_000_000_000;
    let s = rem % 60_000_000_000;
    let secs = s / 1_000_000_000;
    let nanos = (s % 1_000_000_000) as u32;
    let mut out = format!("{h:02}:{mi:02}:{secs:02}");
    if nanos > 0 {
        let mut frac = format!("{nanos:09}");
        while frac.ends_with('0') {
            frac.pop();
        }
        out.push('.');
        out.push_str(&frac);
    }
    out
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's
/// civil-from-days algorithm; handles negative epochs correctly.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// Test-only: run a script on the engine's raw connection (used to
    /// generate fixtures such as Parquet files).
    impl Engine {
        fn execute_script(&self, sql: &str) -> Result<(), DuckAnythingError> {
            let mut guard = self.inner.lock().unwrap();
            let conn = guard
                .conn
                .as_mut()
                .ok_or_else(|| DuckAnythingError::Sql("engine connection is busy".to_string()))?;
            conn.execute_batch(sql)?;
            Ok(())
        }
    }

    #[test]
    fn mount_csv_and_json_then_query() {
        let dir = tempdir().unwrap();
        let csv = dir.path().join("data.csv");
        fs::write(&csv, "a,b\n1,x\n2,y\n").unwrap();
        let json = dir.path().join("people.json");
        fs::write(&json, "[{\"a\":1,\"b\":\"x\"}]").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&csv, None).unwrap();
        assert_eq!(info.view_name, "data");
        assert_eq!(info.format, FileFormat::Csv);
        let info = engine.mount_file(&json, None).unwrap();
        assert_eq!(info.view_name, "people");
        assert_eq!(info.format, FileFormat::Json);

        let result = engine.run_query("SELECT * FROM data").unwrap();
        assert_eq!(result.columns, vec!["a", "b"]);
        assert_eq!(
            result.rows,
            vec![
                vec![Cell::Int(1), Cell::Text("x".into())],
                vec![Cell::Int(2), Cell::Text("y".into())],
            ]
        );

        let result = engine.run_query("SELECT * FROM people").unwrap();
        assert_eq!(result.columns, vec!["a", "b"]);
        assert_eq!(
            result.rows,
            vec![vec![Cell::Int(1), Cell::Text("x".into())]]
        );
    }

    #[test]
    fn mount_parquet() {
        let dir = tempdir().unwrap();
        let pq = dir.path().join("data.parquet");
        let engine = Engine::new(&Config::default()).unwrap();
        // Generate the fixture with the engine's own connection.
        engine
            .execute_script(&format!(
                "COPY (SELECT 1 AS a, 'x' AS b) TO '{}' (FORMAT PARQUET)",
                pq.display()
            ))
            .unwrap();

        let info = engine.mount_file(&pq, None).unwrap();
        assert_eq!(info.view_name, "data");
        assert_eq!(info.format, FileFormat::Parquet);

        let result = engine.run_query("SELECT * FROM data").unwrap();
        assert_eq!(result.columns, vec!["a", "b"]);
        assert_eq!(
            result.rows,
            vec![vec![Cell::Int(1), Cell::Text("x".into())]]
        );
    }

    #[test]
    fn unsupported_formats_rejected() {
        let dir = tempdir().unwrap();
        let xlsx = dir.path().join("book.xlsx");
        fs::write(&xlsx, "x").unwrap();
        let txt = dir.path().join("notes.txt");
        fs::write(&txt, "x").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine.mount_file(&xlsx, None).unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::UnsupportedFormat(_)),
            "{err:?}"
        );
        let err = engine.mount_file(&txt, None).unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::UnsupportedFormat(_)),
            "{err:?}"
        );
    }

    #[test]
    fn view_name_derivation() {
        let dir = tempdir().unwrap();
        let data = dir.path().join("data.csv");
        fs::write(&data, "a\n1").unwrap();
        let mydata = dir.path().join("my-data.json");
        fs::write(&mydata, "[{\"a\":1}]").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        assert_eq!(engine.mount_file(&data, None).unwrap().view_name, "data");
        assert_eq!(
            engine.mount_file(&mydata, None).unwrap().view_name,
            "my_data"
        );
    }

    #[test]
    fn non_ascii_digit_leading_name_falls_back() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("2023Q4 报表.csv");
        fs::write(&f, "a\n1").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        assert_eq!(engine.mount_file(&f, None).unwrap().view_name, "view_1");
    }

    #[test]
    fn digit_leading_name_falls_back() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("2023.csv");
        fs::write(&f, "a\n1").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        assert_eq!(engine.mount_file(&f, None).unwrap().view_name, "view_1");
    }

    #[test]
    fn same_stem_in_different_dirs_gets_suffix() {
        let dir = tempdir().unwrap();
        let d1 = dir.path().join("one");
        let d2 = dir.path().join("two");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        let f1 = d1.join("data.csv");
        let f2 = d2.join("data.csv");
        fs::write(&f1, "a\n1").unwrap();
        fs::write(&f2, "a\n2").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        assert_eq!(engine.mount_file(&f1, None).unwrap().view_name, "data");
        assert_eq!(engine.mount_file(&f2, None).unwrap().view_name, "data_2");
    }

    #[test]
    fn reserved_word_view_name_is_queryable() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("select.csv");
        fs::write(&f, "a\n1").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&f, None).unwrap();
        assert_eq!(info.view_name, "select");
        // CREATE VIEW uses double quotes, so reserved words are fine.
        let result = engine.run_query("SELECT * FROM \"select\"").unwrap();
        assert_eq!(result.rows.len(), 1);
    }

    #[test]
    fn alias_validation() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("data.csv");
        fs::write(&f, "a\n1").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        // A legal alias is used verbatim.
        let info = engine.mount_file(&f, Some("my_data")).unwrap();
        assert_eq!(info.view_name, "my_data");
        // An illegal alias is rejected without silent cleaning.
        let err = engine.mount_file(&f, Some("my alias!")).unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        // An alias colliding with an existing view is rejected too.
        let err = engine.mount_file(&f, Some("my_data")).unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        // Leading/trailing underscores stay rejected for aliases
        // (clean_view_name trims them), even though validate_identifier alone
        // would accept them. Consecutive inner underscores are preserved by
        // clean_view_name and thus legal.
        for bad in ["_a", "a_"] {
            let err = engine.mount_file(&f, Some(bad)).unwrap_err();
            assert!(
                matches!(err, DuckAnythingError::PathValidation(_)),
                "{bad}: {err:?}"
            );
        }
        let info = engine.mount_file(&f, Some("a__b")).unwrap();
        assert_eq!(info.view_name, "a__b");
    }

    #[test]
    fn select_all_returns_expected_columns_and_rows() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("data.csv");
        fs::write(&f, "a,b\n1,x\n2,y\n3,z\n").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&f, None).unwrap();
        let result = engine.run_query("SELECT * FROM data").unwrap();
        assert_eq!(result.columns, vec!["a", "b"]);
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.rows[2], vec![Cell::Int(3), Cell::Text("z".into())]);
        assert!(result.truncated.is_none());
    }

    #[test]
    fn multi_statement_rejected() {
        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine.run_query("SELECT 1; DROP VIEW x").unwrap_err();
        assert!(matches!(err, DuckAnythingError::Sql(_)), "{err:?}");
    }

    #[test]
    fn write_statement_rejected() {
        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine.run_query("DROP TABLE t").unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::ReadOnlyViolation(_)),
            "{err:?}"
        );
    }

    #[test]
    fn query_timeout_then_connection_recovers() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("data.csv");
        fs::write(&f, "a\n1\n2\n3\n").unwrap();

        let config = Config {
            timeout_secs: 1,
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();
        engine.mount_file(&f, None).unwrap();

        let err = engine
            .run_query("SELECT count(*) FROM range(10000000000)")
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Timeout(1)), "{err:?}");

        // The connection must still be usable afterwards.
        let result = engine.run_query("SELECT 1 AS x").unwrap();
        assert_eq!(result.rows[0][0], Cell::Int(1));

        // The mounted view must still be queryable (rebuild path re-mounts).
        let result = engine.run_query("SELECT * FROM data").unwrap();
        assert_eq!(result.rows.len(), 3);
    }

    #[test]
    fn run_query_with_timeout_fast_query_succeeds() {
        // A tiny timeout only fires when a query actually exceeds it; a fast
        // query completes normally even with a 1s limit.
        let engine = Engine::new(&Config::default()).unwrap();
        let result = engine.run_query_with_timeout("SELECT 1 AS x", 1).unwrap();
        assert_eq!(result.rows[0][0], Cell::Int(1));
    }

    #[test]
    fn run_query_with_timeout_slow_query_times_out() {
        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine
            .run_query_with_timeout("SELECT count(*) FROM range(10000000000)", 1)
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Timeout(1)), "{err:?}");
    }

    #[test]
    fn list_views_records_mounts() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("data.csv");
        fs::write(&f, "a\n1").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        assert!(engine.list_views().is_empty());
        engine.mount_file(&f, None).unwrap();

        let views = engine.list_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].view_name, "data");
        assert_eq!(views[0].file_path, f);
        assert_eq!(views[0].format, FileFormat::Csv);
    }

    #[test]
    fn describe_view_reports_columns_types_samples() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("data.csv");
        fs::write(&f, "a,b\n1,x\n2,y\n3,z\n").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&f, None).unwrap();
        let desc = engine.describe_view("data").unwrap();
        assert_eq!(desc.view_name, "data");
        assert_eq!(desc.columns.len(), 2);
        assert_eq!(desc.columns[0].name, "a");
        assert_eq!(desc.columns[0].type_name, "BIGINT");
        assert_eq!(
            desc.columns[0].samples,
            vec![Cell::Int(1), Cell::Int(2), Cell::Int(3)]
        );
        assert_eq!(desc.columns[1].name, "b");
        assert_eq!(desc.columns[1].type_name, "VARCHAR");
        assert_eq!(
            desc.columns[1].samples,
            vec![
                Cell::Text("x".into()),
                Cell::Text("y".into()),
                Cell::Text("z".into())
            ]
        );
    }

    #[test]
    fn multi_statement_scanner() {
        assert!(!has_multiple_statements("SELECT 1"));
        assert!(!has_multiple_statements("SELECT 1;"));
        assert!(!has_multiple_statements("SELECT ';' AS x"));
        assert!(!has_multiple_statements("SELECT \"a;b\" FROM t"));
        assert!(!has_multiple_statements("SELECT 1; -- trailing comment"));
        assert!(!has_multiple_statements("SELECT 1; /* trailing */"));
        assert!(!has_multiple_statements("SELECT 1; /* trailing */"));
        assert!(has_multiple_statements("SELECT 1; SELECT 2"));
        assert!(has_multiple_statements("SELECT 1; DROP VIEW x"));
        assert!(has_multiple_statements("SELECT 1;\nSELECT 2"));
        assert!(has_multiple_statements("SELECT 1 /* c */ ; SELECT 2"));
    }

    #[test]
    fn date_time_decimal_formatting() {
        assert_eq!(format_iso_date(0), "1970-01-01");
        assert_eq!(format_iso_date(19_723), "2024-01-01");
        assert_eq!(format_iso_date(-1), "1969-12-31");
        assert_eq!(format_iso_timestamp(0, 0), "1970-01-01T00:00:00");
        assert_eq!(
            format_iso_timestamp(1_700_000_000, 123_000_000),
            "2023-11-14T22:13:20.123"
        );
        assert_eq!(format_iso_time(36_000_000_000_000), "10:00:00");
        assert_eq!(format_iso_time(36_000_000_000_500), "10:00:00.0000005");
        assert_eq!(format_decimal_str("12345", 2), "123.45");
        assert_eq!(format_decimal_str("5", 2), "0.05");
        assert_eq!(format_decimal_str("-5", 2), "-0.05");
        assert_eq!(format_decimal_str("12345", 0), "12345");
    }

    // -----------------------------------------------------------------------
    // Export (COPY ... TO) tests
    // -----------------------------------------------------------------------

    /// Engine whose export dir is `dir`, so exports target the temp fixture
    /// directory instead of the system default export dir.
    fn engine_with_export_dir(dir: &Path) -> Engine {
        let config = Config {
            export_dir: Some(dir.to_path_buf()),
            ..Config::default()
        };
        Engine::new(&config).unwrap()
    }

    /// Writes a 3-row `data.csv` fixture (`a,b`) and mounts it as `data`.
    fn mount_three_row_csv(dir: &Path) -> Engine {
        let f = dir.join("data.csv");
        fs::write(&f, "a,b\n1,x\n2,y\n3,z\n").unwrap();
        let engine = engine_with_export_dir(dir);
        engine.mount_file(&f, None).unwrap();
        engine
    }

    /// Second engine with an exported `.duckdb` file attached read-only as
    /// `verify`, for inspecting the exported database from outside.
    fn attach_export_db(path: &Path) -> Engine {
        let engine = Engine::new(&Config::default()).unwrap();
        engine
            .execute_script(&format!(
                "ATTACH {} AS verify (READ_ONLY)",
                sql_string_literal(&path.to_string_lossy())
            ))
            .unwrap();
        engine
    }

    /// Table names inside the exported database (`verify.main`), sorted.
    fn exported_table_names(path: &Path) -> Vec<String> {
        let engine = attach_export_db(path);
        let result = engine
            .run_query(
                "SELECT table_name FROM information_schema.tables \
                 WHERE table_catalog = 'verify' AND table_schema = 'main' \
                 ORDER BY table_name",
            )
            .unwrap();
        result
            .rows
            .into_iter()
            .filter_map(|row| match row.into_iter().next() {
                Some(Cell::Text(name)) => Some(name),
                _ => None,
            })
            .collect()
    }

    /// All rows of `table` inside the exported database, ordered by the first
    /// column so assertions are deterministic.
    fn exported_rows(path: &Path, table: &str) -> QueryResult {
        let engine = attach_export_db(path);
        engine
            .run_query(&format!(
                "SELECT * FROM verify.{} ORDER BY 1",
                quote_identifier(table)
            ))
            .unwrap()
    }

    #[test]
    fn export_csv_happy() {
        let dir = tempdir().unwrap();
        let engine = mount_three_row_csv(dir.path());
        let target = dir.path().join("out.csv");

        let result = engine
            .export_query(
                "SELECT * FROM data",
                &target,
                ExportFormat::Csv,
                ExportOptions::default(),
            )
            .unwrap();

        assert_eq!(result.format, ExportFormat::Csv);
        assert_eq!(result.path, target);
        assert_eq!(result.rows_exported, 3);
        assert_eq!(result.bytes_written, fs::metadata(&target).unwrap().len());
        let content = fs::read_to_string(&target).unwrap();
        assert_eq!(content.lines().count(), 4, "{content}");
        assert!(content.starts_with("a,b"), "{content}");
        for row in ["1,x", "2,y", "3,z"] {
            assert!(content.contains(row), "{content} should contain {row}");
        }
    }

    #[test]
    fn export_json_array() {
        let dir = tempdir().unwrap();
        let engine = mount_three_row_csv(dir.path());
        let target = dir.path().join("out.json");

        let result = engine
            .export_query(
                "SELECT * FROM data",
                &target,
                ExportFormat::Json,
                ExportOptions::default(),
            )
            .unwrap();
        assert_eq!(result.format, ExportFormat::Json);
        assert_eq!(result.rows_exported, 3);

        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        let array = value.as_array().expect("JSON export must be an array");
        assert_eq!(array.len(), 3);
        assert_eq!(array[0]["a"], serde_json::json!(1));
        assert_eq!(array[0]["b"], serde_json::json!("x"));
    }

    #[test]
    fn export_parquet_schema() {
        let dir = tempdir().unwrap();
        let engine = mount_three_row_csv(dir.path());
        let target = dir.path().join("out.parquet");

        let result = engine
            .export_query(
                "SELECT * FROM data",
                &target,
                ExportFormat::Parquet,
                ExportOptions::default(),
            )
            .unwrap();
        assert_eq!(result.format, ExportFormat::Parquet);
        assert_eq!(result.rows_exported, 3);

        // A fresh engine mounts the exported parquet: schema and rows round-trip.
        let engine2 = Engine::new(&Config::default()).unwrap();
        engine2.mount_file(&target, None).unwrap();
        let desc = engine2.describe_view("out").unwrap();
        let names: Vec<&str> = desc.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        let rows = engine2.run_query("SELECT * FROM out ORDER BY a").unwrap();
        assert_eq!(rows.rows.len(), 3);
        assert_eq!(rows.rows[2], vec![Cell::Int(3), Cell::Text("z".into())]);
    }

    #[test]
    fn export_nonreadonly_sql_rejected() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.csv");

        for sql in [
            "INSERT INTO t VALUES (1)",
            "DROP TABLE t",
            "COPY (SELECT 1) TO 'x.csv'",
        ] {
            let err = engine
                .export_query(sql, &target, ExportFormat::Csv, ExportOptions::default())
                .unwrap_err();
            assert!(
                matches!(err, DuckAnythingError::ReadOnlyViolation(_)),
                "{sql}: {err:?}"
            );
            assert!(!target.exists(), "{sql}: target must not be created");
        }
    }

    #[test]
    fn export_multiple_statements_rejected() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.csv");

        let err = engine
            .export_query(
                "SELECT 1; SELECT 2",
                &target,
                ExportFormat::Csv,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Sql(_)), "{err:?}");
        assert!(!target.exists());
    }

    #[test]
    fn export_timeout_cleanup() {
        let dir = tempdir().unwrap();
        let big = dir.path().join("big.csv");
        let mut content = String::from("a,b\n");
        for i in 0..200_000 {
            content.push_str(&format!("{i},{}\n", i % 1000));
        }
        fs::write(&big, content).unwrap();

        let engine = engine_with_export_dir(dir.path());
        engine.mount_file(&big, None).unwrap();
        let target = dir.path().join("out.csv");
        let opts = ExportOptions {
            timeout_secs: Some(1),
            ..ExportOptions::default()
        };

        let err = engine
            .export_query(
                "SELECT count(*), count(DISTINCT a), count(DISTINCT b) \
                 FROM big CROSS JOIN range(10000000000) r",
                &target,
                ExportFormat::Csv,
                opts,
            )
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Timeout(1)), "{err:?}");
        assert!(!target.exists(), "partial export must be removed");

        // The interrupted connection must remain usable.
        let rows = engine.run_query("SELECT count(*) FROM big").unwrap();
        assert_eq!(rows.rows[0][0], Cell::Int(200_000));
    }

    #[test]
    fn export_sql_error_cleanup() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.csv");

        let err = engine
            .export_query(
                "SELECT FROM WHERE",
                &target,
                ExportFormat::Csv,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Sql(_)), "{err:?}");
        assert!(!target.exists(), "failed export must leave no target file");
    }

    #[test]
    fn export_overwrite_fresh_file() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.csv");

        engine
            .export_query(
                "SELECT 'old_value' AS a",
                &target,
                ExportFormat::Csv,
                ExportOptions::default(),
            )
            .unwrap();
        let opts = ExportOptions {
            overwrite: true,
            ..ExportOptions::default()
        };
        engine
            .export_query(
                "SELECT 'fresh' AS a, 'data' AS b",
                &target,
                ExportFormat::Csv,
                opts,
            )
            .unwrap();

        let content = fs::read_to_string(&target).unwrap();
        assert!(content.contains("fresh"), "{content}");
        assert!(content.contains("data"), "{content}");
        assert!(!content.contains("old_value"), "{content}");
    }

    #[test]
    fn export_no_overwrite_rejected() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.csv");
        fs::write(&target, "existing").unwrap();

        let err = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Csv,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "existing");
    }

    #[test]
    fn export_outside_dir_rejected() {
        let dir = tempdir().unwrap();
        let export_dir = dir.path().join("exports");
        fs::create_dir(&export_dir).unwrap();
        let config = Config {
            export_dir: Some(export_dir),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();

        let target = dir.path().join("out.csv");
        let err = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Csv,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("outside"), "{err}");
        assert!(!target.exists());
    }

    #[test]
    fn export_query_allow_any_path_outside_export_dir() {
        let dir = tempdir().unwrap();
        let export_dir = dir.path().join("exports");
        let other = dir.path().join("elsewhere");
        fs::create_dir_all(&export_dir).unwrap();
        fs::create_dir_all(&other).unwrap();
        let config = Config {
            export_dir: Some(export_dir),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();
        let target = other.join("out.csv");

        let result = engine
            .export_query(
                "SELECT 'picked' AS a, 7 AS b",
                &target,
                ExportFormat::Csv,
                ExportOptions {
                    allow_any_path: true,
                    ..ExportOptions::default()
                },
            )
            .unwrap();
        assert_eq!(result.rows_exported, 1);
        assert_eq!(result.path, target);
        assert_eq!(fs::read_to_string(&target).unwrap(), "a,b\npicked,7\n");
    }

    #[test]
    fn export_query_rejects_outside_without_allow_any_path() {
        let dir = tempdir().unwrap();
        let export_dir = dir.path().join("exports");
        let other = dir.path().join("elsewhere");
        fs::create_dir_all(&export_dir).unwrap();
        fs::create_dir_all(&other).unwrap();
        let config = Config {
            export_dir: Some(export_dir),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();
        let target = other.join("out.csv");

        let err = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Csv,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert!(
            err.to_string()
                .contains("outside the allowed export directory"),
            "{err}"
        );
        assert!(!target.exists());
    }

    #[test]
    fn export_any_path_rejects_overwrite_without_flag() {
        let dir = tempdir().unwrap();
        let export_dir = dir.path().join("exports");
        let other = dir.path().join("elsewhere");
        fs::create_dir_all(&export_dir).unwrap();
        fs::create_dir_all(&other).unwrap();
        let config = Config {
            export_dir: Some(export_dir),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();
        let target = other.join("out.csv");
        fs::write(&target, "existing").unwrap();

        let err = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Csv,
                ExportOptions {
                    allow_any_path: true,
                    ..ExportOptions::default()
                },
            )
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "existing");
    }

    #[test]
    fn export_table_name_rejected_for_copy() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.csv");

        let opts = ExportOptions {
            table_name: Some("t".to_string()),
            ..ExportOptions::default()
        };
        let err = engine
            .export_query("SELECT 1 AS a", &target, ExportFormat::Csv, opts)
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Export(_)), "{err:?}");
        assert!(err.to_string().contains("table_name"), "{err}");
        assert!(!target.exists());
    }

    #[test]
    fn export_max_rows_rejected_for_copy() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.csv");

        let opts = ExportOptions {
            max_rows: Some(10),
            ..ExportOptions::default()
        };
        let err = engine
            .export_query("SELECT 1 AS a", &target, ExportFormat::Csv, opts)
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Export(_)), "{err:?}");
        assert!(err.to_string().contains("max_rows"), "{err}");
        assert!(!target.exists());
    }

    // -----------------------------------------------------------------------
    // Export (ATTACH + CTAS) tests — duckdb channel
    // -----------------------------------------------------------------------

    #[test]
    fn export_duckdb_happy() {
        let dir = tempdir().unwrap();
        let engine = mount_three_row_csv(dir.path());
        let target = dir.path().join("out.duckdb");

        let result = engine
            .export_query(
                "SELECT * FROM data",
                &target,
                ExportFormat::Duckdb,
                ExportOptions::default(),
            )
            .unwrap();

        assert_eq!(result.format, ExportFormat::Duckdb);
        assert_eq!(result.path, target);
        assert_eq!(result.rows_exported, 3);
        assert_eq!(result.bytes_written, fs::metadata(&target).unwrap().len());
        assert!(target.exists());

        let rows = exported_rows(&target, "data");
        assert_eq!(rows.columns, vec!["a", "b"]);
        assert_eq!(rows.rows.len(), 3);
        assert_eq!(rows.rows[2], vec![Cell::Int(3), Cell::Text("z".into())]);
    }

    #[test]
    fn export_duckdb_custom_table() {
        let dir = tempdir().unwrap();
        let engine = mount_three_row_csv(dir.path());
        let target = dir.path().join("out.duckdb");

        let opts = ExportOptions {
            table_name: Some("my_table".to_string()),
            ..ExportOptions::default()
        };
        let result = engine
            .export_query("SELECT * FROM data", &target, ExportFormat::Duckdb, opts)
            .unwrap();
        assert_eq!(result.rows_exported, 3);

        assert_eq!(exported_table_names(&target), vec!["my_table"]);
        let rows = exported_rows(&target, "my_table");
        assert_eq!(rows.columns, vec!["a", "b"]);
        assert_eq!(rows.rows.len(), 3);
        assert_eq!(rows.rows[2], vec![Cell::Int(3), Cell::Text("z".into())]);
    }

    #[test]
    fn export_duckdb_default_table_name() {
        let dir = tempdir().unwrap();
        let engine = mount_three_row_csv(dir.path());
        let target = dir.path().join("out.duckdb");

        engine
            .export_query(
                "SELECT * FROM data",
                &target,
                ExportFormat::Duckdb,
                ExportOptions::default(),
            )
            .unwrap();

        assert_eq!(exported_table_names(&target), vec!["data"]);
    }

    #[test]
    fn export_duckdb_invalid_table_name() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.duckdb");

        for name in ["9bad", "bad-name", "", "bad name", "Bad"] {
            let opts = ExportOptions {
                table_name: Some(name.to_string()),
                ..ExportOptions::default()
            };
            let err = engine
                .export_query("SELECT 1 AS a", &target, ExportFormat::Duckdb, opts)
                .unwrap_err();
            assert!(
                matches!(err, DuckAnythingError::Export(_)),
                "{name}: {err:?}"
            );
            let msg = err.to_string();
            assert!(msg.contains("[a-z0-9_]+"), "{name}: {msg}");
            assert!(!target.exists(), "{name}: target must not be created");
        }
    }

    #[test]
    fn export_duckdb_overwrite_fresh() {
        let dir = tempdir().unwrap();
        let engine = mount_three_row_csv(dir.path());
        let target = dir.path().join("out.duckdb");

        engine
            .export_query(
                "SELECT * FROM data",
                &target,
                ExportFormat::Duckdb,
                ExportOptions {
                    table_name: Some("old_table".to_string()),
                    ..ExportOptions::default()
                },
            )
            .unwrap();
        assert_eq!(exported_table_names(&target), vec!["old_table"]);

        // Without overwrite the existing database file is protected.
        let err = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Duckdb,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert_eq!(exported_table_names(&target), vec!["old_table"]);

        let result = engine
            .export_query(
                "SELECT 'fresh' AS a",
                &target,
                ExportFormat::Duckdb,
                ExportOptions {
                    overwrite: true,
                    table_name: Some("new_table".to_string()),
                    ..ExportOptions::default()
                },
            )
            .unwrap();
        assert_eq!(result.rows_exported, 1);

        // Overwrite starts from a virgin database: the stale table is gone.
        assert_eq!(exported_table_names(&target), vec!["new_table"]);
        assert_eq!(
            exported_rows(&target, "new_table").rows,
            vec![vec![Cell::Text("fresh".into())]]
        );
    }

    #[test]
    fn export_duckdb_ctas_failure_cleanup() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.duckdb");

        let err = engine
            .export_query(
                "SELECT FROM WHERE",
                &target,
                ExportFormat::Duckdb,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Sql(_)), "{err:?}");
        assert!(!target.exists(), "failed export must leave no target file");

        // The target database was detached and the partial file removed, so
        // the same path can be exported again (a still-attached alias would
        // make this ATTACH fail).
        let result = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Duckdb,
                ExportOptions {
                    overwrite: true,
                    ..ExportOptions::default()
                },
            )
            .unwrap();
        assert_eq!(result.rows_exported, 1);
        assert_eq!(
            exported_rows(&target, "data").rows,
            vec![vec![Cell::Int(1)]]
        );
    }

    #[test]
    fn export_duckdb_max_rows_rejected() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.duckdb");

        let opts = ExportOptions {
            max_rows: Some(10),
            ..ExportOptions::default()
        };
        let err = engine
            .export_query("SELECT 1 AS a", &target, ExportFormat::Duckdb, opts)
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Export(_)), "{err:?}");
        assert!(err.to_string().contains("max_rows"), "{err}");
        assert!(!target.exists());
    }

    #[test]
    fn export_duckdb_timeout() {
        let dir = tempdir().unwrap();
        let big = dir.path().join("big.csv");
        let mut content = String::from("a,b\n");
        for i in 0..200_000 {
            content.push_str(&format!("{i},{}\n", i % 1000));
        }
        fs::write(&big, content).unwrap();

        let engine = engine_with_export_dir(dir.path());
        engine.mount_file(&big, None).unwrap();
        let target = dir.path().join("out.duckdb");
        let opts = ExportOptions {
            timeout_secs: Some(1),
            ..ExportOptions::default()
        };

        let err = engine
            .export_query(
                "SELECT count(*), count(DISTINCT a), count(DISTINCT b) \
                 FROM big CROSS JOIN range(10000000000) r",
                &target,
                ExportFormat::Duckdb,
                opts,
            )
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Timeout(1)), "{err:?}");
        assert!(!target.exists(), "partial export must be removed");

        // The interrupted connection stays usable and the export alias was
        // detached: a retry on the same target succeeds.
        let rows = engine.run_query("SELECT count(*) FROM big").unwrap();
        assert_eq!(rows.rows[0][0], Cell::Int(200_000));

        let retry = engine
            .export_query(
                "SELECT * FROM big LIMIT 5",
                &target,
                ExportFormat::Duckdb,
                ExportOptions {
                    overwrite: true,
                    ..ExportOptions::default()
                },
            )
            .unwrap();
        assert_eq!(retry.rows_exported, 5);
    }

    #[test]
    fn export_duckdb_outside_dir_rejected() {
        let dir = tempdir().unwrap();
        let export_dir = dir.path().join("exports");
        fs::create_dir(&export_dir).unwrap();
        let config = Config {
            export_dir: Some(export_dir),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();

        let target = dir.path().join("out.duckdb");
        let err = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Duckdb,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("outside"), "{err}");
        assert!(!target.exists());
    }

    // -----------------------------------------------------------------------
    // Export (Markdown) tests
    // -----------------------------------------------------------------------

    #[test]
    fn export_markdown_happy() {
        let dir = tempdir().unwrap();
        let engine = mount_three_row_csv(dir.path());
        let target = dir.path().join("out.md");

        let result = engine
            .export_query(
                "SELECT * FROM data ORDER BY a",
                &target,
                ExportFormat::Markdown,
                ExportOptions::default(),
            )
            .unwrap();

        assert_eq!(result.format, ExportFormat::Markdown);
        assert_eq!(result.path, target);
        assert_eq!(result.rows_exported, 3);
        assert_eq!(result.bytes_written, fs::metadata(&target).unwrap().len());

        let content = fs::read_to_string(&target).unwrap();
        assert_eq!(
            content,
            "| a | b |\n| --- | --- |\n| 1 | x |\n| 2 | y |\n| 3 | z |\n"
        );
    }

    #[test]
    fn export_markdown_truncates() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("data.csv");
        let mut csv = String::from("a\n");
        for i in 0..10 {
            csv.push_str(&format!("{i}\n"));
        }
        fs::write(&f, csv).unwrap();
        let engine = engine_with_export_dir(dir.path());
        engine.mount_file(&f, None).unwrap();
        let target = dir.path().join("out.md");

        let result = engine
            .export_query(
                "SELECT * FROM data ORDER BY a",
                &target,
                ExportFormat::Markdown,
                ExportOptions {
                    max_rows: Some(3),
                    ..ExportOptions::default()
                },
            )
            .unwrap();

        assert_eq!(result.rows_exported, 3);
        let content = fs::read_to_string(&target).unwrap();
        assert_eq!(content, "| a |\n| --- |\n| 0 |\n| 1 |\n| 2 |\n");
    }

    #[test]
    fn export_markdown_default_max_rows() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("data.csv");
        fs::write(&f, "a\n1\n2\n3\n4\n").unwrap();
        let config = Config {
            export_dir: Some(dir.path().to_path_buf()),
            max_rows: 2,
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();
        engine.mount_file(&f, None).unwrap();
        let target = dir.path().join("out.md");

        let result = engine
            .export_query(
                "SELECT * FROM data ORDER BY a",
                &target,
                ExportFormat::Markdown,
                ExportOptions::default(),
            )
            .unwrap();

        assert_eq!(result.rows_exported, 2);
        let content = fs::read_to_string(&target).unwrap();
        assert_eq!(content, "| a |\n| --- |\n| 1 |\n| 2 |\n");
    }

    #[test]
    fn export_markdown_pipe_escaping() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.md");

        let result = engine
            .export_query(
                "SELECT 'a|b' AS c, 'line1' || chr(10) || 'line2' AS d",
                &target,
                ExportFormat::Markdown,
                ExportOptions::default(),
            )
            .unwrap();

        assert_eq!(result.rows_exported, 1);
        let content = fs::read_to_string(&target).unwrap();
        assert_eq!(
            content,
            "| c | d |\n| --- | --- |\n| a\\|b | line1<br>line2 |\n"
        );
    }

    #[test]
    fn export_markdown_overwrite() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.md");

        engine
            .export_query(
                "SELECT 'old_value' AS a",
                &target,
                ExportFormat::Markdown,
                ExportOptions::default(),
            )
            .unwrap();
        engine
            .export_query(
                "SELECT 'fresh' AS a",
                &target,
                ExportFormat::Markdown,
                ExportOptions {
                    overwrite: true,
                    ..ExportOptions::default()
                },
            )
            .unwrap();

        let content = fs::read_to_string(&target).unwrap();
        assert_eq!(content, "| a |\n| --- |\n| fresh |\n");
        assert!(!content.contains("old_value"), "{content}");
    }

    #[test]
    fn export_markdown_no_overwrite_rejected() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.md");
        fs::write(&target, "existing").unwrap();

        let err = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Markdown,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "existing");
    }

    #[test]
    fn export_markdown_sql_error() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.md");

        let err = engine
            .export_query(
                "SELECT FROM WHERE",
                &target,
                ExportFormat::Markdown,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Sql(_)), "{err:?}");
        assert!(!target.exists(), "failed export must leave no target file");
    }

    #[test]
    fn export_markdown_table_name_rejected() {
        let dir = tempdir().unwrap();
        let engine = engine_with_export_dir(dir.path());
        let target = dir.path().join("out.md");

        let err = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Markdown,
                ExportOptions {
                    table_name: Some("t".to_string()),
                    ..ExportOptions::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Export(_)), "{err:?}");
        assert!(err.to_string().contains("table_name"), "{err}");
        assert!(!target.exists());
    }

    #[test]
    fn export_markdown_outside_dir_rejected() {
        let dir = tempdir().unwrap();
        let export_dir = dir.path().join("exports");
        fs::create_dir(&export_dir).unwrap();
        let config = Config {
            export_dir: Some(export_dir),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();

        let target = dir.path().join("out.md");
        let err = engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Markdown,
                ExportOptions::default(),
            )
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("outside"), "{err}");
        assert!(!target.exists());
    }

    // -----------------------------------------------------------------------
    // SQLite mounts
    // -----------------------------------------------------------------------

    /// Creates a SQLite fixture at `dir/name` and returns its path.
    fn write_sqlite(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(script).unwrap();
        path
    }

    #[test]
    fn mount_sqlite_and_query_all_types() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, price REAL, note BLOB);
             INSERT INTO items VALUES (1, 'apple', 1.5, x'DEADBEEF');
             INSERT INTO items VALUES (2, 'pear', 2.25, NULL);",
        );

        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&path, None).unwrap();
        assert_eq!(info.view_name, "shop");
        assert_eq!(info.format, FileFormat::Sqlite);

        let result = engine
            .run_query("SELECT * FROM shop_items ORDER BY id")
            .unwrap();
        assert_eq!(result.columns, vec!["id", "name", "price", "note"]);
        assert_eq!(
            result.rows,
            vec![
                vec![
                    Cell::Int(1),
                    Cell::Text("apple".into()),
                    Cell::Float(1.5),
                    Cell::Blob(vec![0xDE, 0xAD, 0xBE, 0xEF]),
                ],
                vec![
                    Cell::Int(2),
                    Cell::Text("pear".into()),
                    Cell::Float(2.25),
                    Cell::Null,
                ],
            ]
        );
    }

    #[test]
    fn mount_sqlite_multi_table_one_mount() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite3",
            "CREATE TABLE users (id INTEGER, name TEXT);
             INSERT INTO users VALUES (1, 'alice');
             CREATE TABLE orders (id INTEGER, user_id INTEGER, total REAL);
             INSERT INTO orders VALUES (10, 1, 9.5);",
        );

        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&path, None).unwrap();
        assert_eq!(info.view_name, "shop");

        let mounted = engine.list_views();
        assert_eq!(mounted.len(), 1);
        assert_eq!(mounted[0].views, vec!["shop_orders", "shop_users"]);

        let users = engine.run_query("SELECT name FROM shop_users").unwrap();
        assert_eq!(users.rows, vec![vec![Cell::Text("alice".into())]]);
        let orders = engine.run_query("SELECT total FROM shop_orders").unwrap();
        assert_eq!(orders.rows, vec![vec![Cell::Float(9.5)]]);
    }

    #[test]
    fn mount_sqlite_sanitizes_table_names() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "weird.sqlite",
            "CREATE TABLE \"Users\" (a INTEGER);
             CREATE TABLE \"my table!\" (b INTEGER);
             CREATE TABLE \"123tab\" (c INTEGER);",
        );

        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&path, None).unwrap();
        assert_eq!(info.view_name, "weird");
        assert_eq!(
            engine.list_views()[0].views,
            vec!["weird_t_123tab", "weird_users", "weird_my_table_"]
        );
        let result = engine.run_query("SELECT * FROM weird_my_table_").unwrap();
        assert_eq!(result.columns, vec!["b"]);
    }

    #[test]
    fn mount_sqlite_name_conflicts_get_suffixes() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "dup.sqlite",
            "CREATE TABLE \"data-1\" (a INTEGER);
             CREATE TABLE \"data 1\" (b INTEGER);",
        );

        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&path, None).unwrap();
        assert_eq!(
            engine.list_views()[0].views,
            vec!["dup_data_1", "dup_data_1_2"]
        );
        let result = engine.run_query("SELECT a FROM dup_data_1_2").unwrap();
        assert_eq!(result.columns, vec!["a"]);
    }

    #[test]
    fn mount_sqlite_alias_conflict_rejected() {
        let dir = tempdir().unwrap();
        let csv = dir.path().join("data.csv");
        fs::write(&csv, "a\n1\n").unwrap();
        let path = write_sqlite(dir.path(), "other.sqlite", "CREATE TABLE t (x INTEGER);");

        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&csv, None).unwrap();
        let err = engine.mount_file(&path, Some("data")).unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
    }

    #[test]
    fn mount_sqlite_empty_db_rejected() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(dir.path(), "empty.sqlite", "");

        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine.mount_file(&path, None).unwrap_err();
        assert!(matches!(err, DuckAnythingError::Sqlite(_)), "{err:?}");
        assert!(err.to_string().contains("no user tables"), "{err}");
    }

    #[test]
    fn mount_sqlite_corrupt_file_rejected() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("corrupt.sqlite");
        fs::write(&path, "this is not a database at all").unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine.mount_file(&path, None).unwrap_err();
        assert!(matches!(err, DuckAnythingError::Sqlite(_)), "{err:?}");
    }

    #[test]
    fn mount_sqlite_never_modifies_source() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple');",
        );
        let before = fs::read(&path).unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&path, None).unwrap();
        engine.run_query("SELECT * FROM shop_items").unwrap();

        let after = fs::read(&path).unwrap();
        assert_eq!(before, after, "source file must not be modified");
    }

    #[test]
    fn mount_remote_sqlite_rejected() {
        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine
            .mount_file(Path::new("s3://bucket/shop.sqlite"), None)
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("local"), "{err}");
    }

    #[test]
    fn split_s3_pattern_buckets_and_prefixes() {
        let split = |p: &str| split_s3_pattern(p).unwrap();
        assert_eq!(split("s3://b/"), ("b".into(), "".into(), "".into()));
        assert_eq!(split("s3://b"), ("b".into(), "".into(), "".into()));
        assert_eq!(
            split("s3://b/data/"),
            ("b".into(), "data/".into(), "".into())
        );
        assert_eq!(
            split("s3://b/data/*.parquet"),
            ("b".into(), "data/".into(), "*.parquet".into())
        );
        assert_eq!(split("s3://b/x/y"), ("b".into(), "x/".into(), "y".into()));
        assert_eq!(
            split("s3://b/x.parquet"),
            ("b".into(), "".into(), "x.parquet".into())
        );
        assert!(matches!(
            split_s3_pattern("s3://"),
            Err(DuckAnythingError::PathValidation(_))
        ));
        assert!(split_s3_pattern("https://example.com/a").is_err());
    }

    #[test]
    fn list_remote_files_rejects_local_path() {
        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine.list_remote_files("/tmp/some/dir/", 10).unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("not a remote path"), "{err}");
    }

    #[test]
    fn list_remote_files_rejects_relative_path() {
        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine.list_remote_files("data/*.csv", 10).unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
    }

    #[test]
    fn list_s3_buckets_unconfigured_errors() {
        let engine = Engine::new_with_s3(&Config::default(), None).unwrap();
        let err = engine.list_s3_buckets().unwrap_err();
        assert!(matches!(err, DuckAnythingError::Config(_)), "{err:?}");
        assert!(err.to_string().contains("未配置 S3"), "{err}");
    }

    /// Named connections register, update in place, reject empty/unknown
    /// ids, and bucket bindings must reference a registered connection.
    /// (No network: nothing here triggers `ensure_remote_ready`.)
    #[test]
    fn registered_s3_connections_and_bucket_binding() {
        let engine = Engine::new_with_s3(&Config::default(), None).unwrap();
        let a = S3Config {
            endpoint: Some("http://a:9000".into()),
            ..Default::default()
        };
        let b = S3Config {
            endpoint: Some("http://b:9000".into()),
            ..Default::default()
        };
        engine.register_s3_connection("a", a.clone()).unwrap();
        engine.register_s3_connection("b", b.clone()).unwrap();
        engine
            .register_s3_connection_with_alias("c", Some("  Prod S3  "), a.clone())
            .unwrap();
        let listed = engine.s3_connections();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[2].id, "c");
        assert_eq!(listed[2].alias.as_deref(), Some("Prod S3"));
        assert_eq!(listed[2].config.endpoint.as_deref(), Some("http://a:9000"));
        // A blank alias is stored as absent.
        engine
            .register_s3_connection_with_alias("c", Some("   "), a.clone())
            .unwrap();
        assert!(
            engine
                .s3_connections()
                .iter()
                .find(|c| c.id == "c")
                .unwrap()
                .alias
                .is_none()
        );
        assert_eq!(engine.s3_connection_config("a"), Some(a.clone()));
        assert_eq!(engine.s3_connection_config("b"), Some(b.clone()));
        assert!(engine.s3_connection_config("nope").is_none());
        assert!(matches!(
            engine.register_s3_connection("  ", a).unwrap_err(),
            DuckAnythingError::Config(_)
        ));

        engine.bind_s3_bucket("bucket-a", "a").unwrap();
        assert!(matches!(
            engine.bind_s3_bucket("bucket-a", "missing").unwrap_err(),
            DuckAnythingError::Config(_)
        ));
        assert!(matches!(
            engine.bind_s3_bucket("  ", "a").unwrap_err(),
            DuckAnythingError::Config(_)
        ));

        // Re-registering an id updates it in place.
        let a2 = S3Config {
            endpoint: Some("http://a2:9000".into()),
            ..Default::default()
        };
        engine.register_s3_connection("a", a2.clone()).unwrap();
        assert_eq!(engine.s3_connection_config("a"), Some(a2));

        // Unknown connection id errors before any network call.
        let err = engine
            .list_remote_files_for("missing", "s3://bucket-a/", 10)
            .unwrap_err();
        assert!(matches!(err, DuckAnythingError::Config(_)), "{err:?}");
        let err = engine.list_s3_buckets_for("missing").unwrap_err();
        assert!(matches!(err, DuckAnythingError::Config(_)), "{err:?}");
    }

    /// E2E against a live S3/MinIO endpoint. Gated on env:
    /// - `DUCKANYTHING_S3_*` — endpoint/credentials read by `Engine::new`
    #[test]
    #[ignore = "requires network access"]
    fn list_buckets_live_minio_e2e() {
        let configured = std::env::var("DUCKANYTHING_S3_ENDPOINT")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if !configured {
            return; // not configured — skip silently
        }
        let engine = Engine::new(&Config::default()).unwrap();
        let buckets = engine.list_s3_buckets().unwrap();
        println!("list_buckets → {} buckets", buckets.len());
        for b in buckets.iter().take(10) {
            println!("  {b}");
        }
        assert!(!buckets.is_empty(), "expected at least one bucket");
        assert!(buckets.iter().all(|b| !b.trim().is_empty()));
    }

    /// Network-gated: downloads the httpfs extension on first run.
    #[test]
    #[ignore = "requires network access"]
    fn list_remote_files_https_glob() {
        let engine = Engine::new(&Config::default()).unwrap();
        let files = engine
            .list_remote_files(
                "https://raw.githubusercontent.com/plotly/datasets/master/2011_february_aa_flight_paths.csv",
                10,
            )
            .unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(files[0].ends_with("2011_february_aa_flight_paths.csv"));
    }

    /// E2E against a live S3/MinIO endpoint. Gated on env:
    /// - `DUCKANYTHING_TEST_S3_PATTERN` — glob pattern to list (required)
    /// - `DUCKANYTHING_S3_*` — endpoint/credentials read by `Engine::new`
    #[test]
    #[ignore = "requires a live S3 endpoint via DUCKANYTHING_S3_* env"]
    fn list_remote_files_live_s3_e2e() {
        let pattern = match std::env::var("DUCKANYTHING_TEST_S3_PATTERN") {
            Ok(p) if !p.is_empty() => p,
            _ => return, // not configured — skip silently
        };
        let engine = Engine::new(&Config::default()).unwrap();
        let files = engine.list_remote_files(&pattern, 50).unwrap();
        println!("glob({pattern}) → {} paths", files.len());
        for f in files.iter().take(10) {
            println!("  {f}");
        }
        assert!(!files.is_empty(), "expected at least one match");
    }

    #[test]
    fn mount_sqlite_rebuild_replays_materialized_views() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple');",
        );

        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&path, None).unwrap();
        engine.rebuild().unwrap();
        let result = engine.run_query("SELECT name FROM shop_items").unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Text("apple".into())]]);
    }

    #[test]
    fn allow_dir_locks_configuration_against_client_sets() {
        let allowed = tempdir().unwrap();
        let config = Config {
            allow_dir: Some(allowed.path().to_path_buf()),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();

        let err = engine
            .execute_script("SET allowed_directories = '/tmp'")
            .unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("lock"),
            "unexpected error: {err}"
        );
    }
}

#[cfg(test)]
mod unmount_tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn csv(dir: &tempfile::TempDir, name: &str, body: &str) -> PathBuf {
        let f = dir.path().join(name);
        fs::write(&f, body).unwrap();
        f
    }

    #[test]
    fn unmount_removes_view() {
        let dir = tempdir().unwrap();
        let f = csv(&dir, "data.csv", "a\n1\n2\n");
        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&f, None).unwrap();
        assert_eq!(engine.list_views().len(), 1);

        engine.unmount_file("data").unwrap();
        assert!(engine.list_views().is_empty());
        assert!(engine.run_query("SELECT * FROM data").is_err());
    }

    #[test]
    fn unmount_removes_all_sqlite_derived_views() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("shop.sqlite");
        {
            let conn = rusqlite::Connection::open(&f).unwrap();
            conn.execute_batch(
                "CREATE TABLE items (id INTEGER); INSERT INTO items VALUES (1),(2);
                                CREATE TABLE orders (id INTEGER); INSERT INTO orders VALUES (3);",
            )
            .unwrap();
        }
        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&f, None).unwrap();
        assert!(engine.list_views()[0].views.len() >= 2);

        engine.unmount_file("shop").unwrap();
        assert!(engine.list_views().is_empty());
        assert!(engine.run_query("SELECT * FROM shop_items").is_err());
        assert!(engine.run_query("SELECT * FROM shop_orders").is_err());
    }

    #[test]
    fn unmount_unknown_view_errors() {
        let engine = Engine::new(&Config::default()).unwrap();
        assert!(engine.unmount_file("nope").is_err());
    }

    #[test]
    fn unmount_then_remount_same_alias() {
        let dir = tempdir().unwrap();
        let f = csv(&dir, "data.csv", "a\n1\n");
        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&f, Some("mydata")).unwrap();
        engine.unmount_file("mydata").unwrap();
        engine.mount_file(&f, Some("mydata")).unwrap();
        let views = engine.list_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].view_name, "mydata");
        assert!(engine.run_query("SELECT * FROM mydata").is_ok());
    }

    #[test]
    fn unmount_survives_rebuild() {
        let dir = tempdir().unwrap();
        let f1 = csv(&dir, "one.csv", "a\n1\n");
        let f2 = csv(&dir, "two.csv", "b\n2\n");
        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&f1, None).unwrap();
        engine.mount_file(&f2, None).unwrap();
        engine.unmount_file("one").unwrap();

        // Force a rebuild (same mechanism as the timeout path).
        engine.rebuild().unwrap();

        let names: Vec<String> = engine
            .list_views()
            .iter()
            .map(|v| v.view_name.clone())
            .collect();
        assert_eq!(names, vec!["two".to_string()]);
        assert!(engine.run_query("SELECT * FROM one").is_err());
        assert!(engine.run_query("SELECT * FROM two").is_ok());
    }
}

#[cfg(test)]
mod new_with_s3_tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn new_with_s3_none_mounts_local() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("data.csv");
        fs::write(&f, "a\n1\n").unwrap();
        let engine = Engine::new_with_s3(&Config::default(), None).unwrap();
        engine.mount_file(&f, None).unwrap();
        assert!(engine.run_query("SELECT * FROM data").is_ok());
    }

    #[test]
    fn new_with_s3_none_overrides_env() {
        // Env vars must be ignored when an explicit config is given (None =
        // "clear remote configuration").
        let saved = std::env::var("DUCKANYTHING_S3_ENDPOINT").ok();
        // SAFETY: test-only, single-threaded mutation of the process env.
        unsafe { std::env::set_var("DUCKANYTHING_S3_ENDPOINT", "127.0.0.1:9000") };
        let engine = Engine::new_with_s3(&Config::default(), None);
        match saved {
            Some(v) => unsafe { std::env::set_var("DUCKANYTHING_S3_ENDPOINT", v) },
            None => unsafe { std::env::remove_var("DUCKANYTHING_S3_ENDPOINT") },
        }
        assert!(engine.is_ok());
        assert_eq!(engine.unwrap().s3_config().endpoint, None);
    }

    #[test]
    fn new_with_s3_some_config_stored() {
        let cfg = S3Config {
            endpoint: Some("127.0.0.1:9000".into()),
            access_key_id: Some("ak".into()),
            secret_access_key: Some("sk".into()),
            region: None,
            use_ssl: Some(false),
            url_style: Some("path".into()),
        };
        let engine = Engine::new_with_s3(&Config::default(), Some(cfg.clone())).unwrap();
        assert_eq!(engine.s3_config(), &cfg);
    }

    #[test]
    fn new_with_s3_some_config_still_mounts_local() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("data.csv");
        fs::write(&f, "a\n1\n").unwrap();
        let cfg = S3Config {
            endpoint: Some("127.0.0.1:9000".into()),
            ..S3Config::default()
        };
        let engine = Engine::new_with_s3(&Config::default(), Some(cfg)).unwrap();
        engine.mount_file(&f, None).unwrap();
        assert!(engine.run_query("SELECT * FROM data").is_ok());
    }
}

#[cfg(test)]
mod database_format_tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use tempfile::tempdir;

    fn write_bytes(path: &Path, bytes: &[u8]) {
        let mut f = fs::File::create(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    fn write_sqlite(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(script).unwrap();
        path
    }

    fn write_duckdb(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        let conn = duckdb::Connection::open(&path).unwrap();
        conn.execute_batch(script).unwrap();
        path
    }

    #[test]
    fn sniff_sqlite_magic() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("a.db");
        let mut bytes = b"SQLite format 3\0".to_vec();
        bytes.extend_from_slice(&[0u8; 8]);
        write_bytes(&f, &bytes);
        assert_eq!(sniff_database_format(&f).unwrap(), FileFormat::Sqlite);
    }

    #[test]
    fn sniff_duckdb_magic() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("a.duckdb");
        let mut bytes = vec![0u8; 8]; // 0..8 checksum, unused
        bytes.extend_from_slice(b"DUCK");
        bytes.extend_from_slice(&[0u8; 16]);
        write_bytes(&f, &bytes);
        assert_eq!(sniff_database_format(&f).unwrap(), FileFormat::DuckDb);
    }

    #[test]
    fn sniff_garbage_is_unrecognized_database_error() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("junk.db");
        write_bytes(&f, b"definitely not a database file");
        let err = sniff_database_format(&f).unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::UnsupportedFormat(_)),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("SQLite") && msg.contains("DuckDB"), "{msg}");
    }

    #[test]
    fn mount_db_sqlite_file() {
        let dir = tempdir().unwrap();
        let f = write_sqlite(
            dir.path(),
            "shop.db",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple'), (2, 'pear');",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&f, None).unwrap();
        assert_eq!(info.view_name, "shop");
        assert_eq!(info.format, FileFormat::Sqlite);
        assert_eq!(info.views, vec!["shop_items".to_string()]);
        let result = engine
            .run_query("SELECT id, name FROM shop_items ORDER BY id")
            .unwrap();
        assert_eq!(
            result.rows,
            vec![
                vec![Cell::Int(1), Cell::Text("apple".into())],
                vec![Cell::Int(2), Cell::Text("pear".into())],
            ]
        );
    }

    #[test]
    fn mount_duckdb_nonmain_schema_tables() {
        let dir = tempdir().unwrap();
        let f = write_duckdb(
            dir.path(),
            "gaokao3500_sorted.duckdb",
            "CREATE SCHEMA gaokao3500_sorted_2;
             CREATE TABLE gaokao3500_sorted_2.gaokao3500_sorted (id INTEGER, word VARCHAR);
             INSERT INTO gaokao3500_sorted_2.gaokao3500_sorted VALUES (1, 'ab'), (2, 'cd');
             CREATE TABLE main.plain (id INTEGER);
             INSERT INTO main.plain VALUES (9);",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&f, None).unwrap();
        assert_eq!(
            info.views,
            vec![
                "gaokao3500_sorted_gaokao3500_sorted_2_gaokao3500_sorted".to_string(),
                "gaokao3500_sorted_plain".to_string(),
            ]
        );

        let result = engine
            .run_query("SELECT id, word FROM gaokao3500_sorted_gaokao3500_sorted_2_gaokao3500_sorted ORDER BY id")
            .unwrap();
        assert_eq!(result.rows.len(), 2);
        let result = engine
            .run_query("SELECT id FROM gaokao3500_sorted_plain")
            .unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Int(9)]]);
    }

    #[test]
    fn mount_duckdb_file_and_query() {
        let dir = tempdir().unwrap();
        let f = write_duckdb(
            dir.path(),
            "sales.duckdb",
            "CREATE TABLE orders (id INTEGER, amount BIGINT);
             INSERT INTO orders VALUES (1, 10), (2, 20);",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&f, None).unwrap();
        assert_eq!(info.view_name, "sales");
        assert_eq!(info.format, FileFormat::DuckDb);
        assert_eq!(info.views, vec!["sales_orders".to_string()]);

        let result = engine
            .run_query("SELECT id, amount FROM sales_orders ORDER BY id")
            .unwrap();
        assert_eq!(result.columns, vec!["id", "amount"]);
        assert_eq!(
            result.rows,
            vec![
                vec![Cell::Int(1), Cell::Int(10)],
                vec![Cell::Int(2), Cell::Int(20)],
            ]
        );
    }

    #[test]
    fn mount_db_with_duckdb_magic() {
        let dir = tempdir().unwrap();
        let f = write_duckdb(
            dir.path(),
            "sales.db",
            "CREATE TABLE items (id INTEGER);
             INSERT INTO items VALUES (7);",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&f, None).unwrap();
        assert_eq!(info.format, FileFormat::DuckDb);
        let result = engine.run_query("SELECT id FROM sales_items").unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Int(7)]]);
    }

    #[test]
    fn mount_db_garbage_rejected() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("junk.db");
        write_bytes(&f, b"not a database");
        let engine = Engine::new(&Config::default()).unwrap();
        let err = engine.mount_file(&f, None).unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::UnsupportedFormat(_)),
            "{err:?}"
        );
    }

    #[test]
    fn mount_duckdb_table_name_sanitized_and_deduped() {
        let dir = tempdir().unwrap();
        let f = write_duckdb(
            dir.path(),
            "mixed.duckdb",
            "CREATE TABLE \"Mixed Tables\" (x INTEGER);
             INSERT INTO \"Mixed Tables\" VALUES (5);",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine.mount_file(&f, None).unwrap();
        assert_eq!(info.views, vec!["mixed_mixed_tables".to_string()]);
        let result = engine
            .run_query("SELECT x FROM mixed_mixed_tables")
            .unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Int(5)]]);
    }

    #[test]
    fn unmount_duckdb_detaches_then_remounts() {
        let dir = tempdir().unwrap();
        let f = write_duckdb(
            dir.path(),
            "sales.duckdb",
            "CREATE TABLE orders (id INTEGER); INSERT INTO orders VALUES (1);",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&f, None).unwrap();
        engine.unmount_file("sales").unwrap();
        assert!(engine.list_views().is_empty());
        assert!(engine.run_query("SELECT * FROM sales_orders").is_err());

        // The detached alias is gone from DuckDB's catalog as well.
        let result = engine
            .run_query("SELECT count(*) FROM duckdb_databases() WHERE database_name = 'sales'")
            .unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Int(0)]]);

        // Remounting the same alias must not hit "database already attached".
        engine.mount_file(&f, Some("sales")).unwrap();
        let result = engine.run_query("SELECT id FROM sales_orders").unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Int(1)]]);
    }

    #[test]
    fn rebuild_remounts_duckdb() {
        let dir = tempdir().unwrap();
        let f = write_duckdb(
            dir.path(),
            "sales.duckdb",
            "CREATE TABLE orders (id INTEGER); INSERT INTO orders VALUES (3);",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&f, None).unwrap();
        engine.rebuild().unwrap();
        let result = engine.run_query("SELECT id FROM sales_orders").unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Int(3)]]);
    }

    #[test]
    fn allow_dir_blocks_sql_table_functions_outside() {
        let allowed = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let ok_csv = allowed.path().join("ok.csv");
        fs::write(&ok_csv, "a\n1\n").unwrap();
        let secret_csv = outside.path().join("secret.csv");
        fs::write(&secret_csv, "s\nleak\n").unwrap();

        let config = Config {
            allow_dir: Some(allowed.path().to_path_buf()),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();

        // Mounting inside the allow dir still works.
        engine.mount_file(&ok_csv, None).unwrap();
        let result = engine.run_query("SELECT * FROM ok").unwrap();
        assert_eq!(result.rows.len(), 1);

        // SQL table functions cannot read host files outside the allow dir
        // (PR #1: read_csv/read_text/glob bypass validate_path otherwise).
        // With enable_external_access = false DuckDB rejects every FS op
        // outside allowed_directories with this message.
        let sql = format!("SELECT * FROM read_csv_auto('{}')", secret_csv.display());
        let err = engine.run_query(&sql).unwrap_err();
        assert!(
            err.to_string()
                .contains("file system operations are disabled"),
            "unexpected error: {err}"
        );
        let sql = format!("SELECT count(*) FROM glob('{}')", secret_csv.display());
        let err = engine.run_query(&sql).unwrap_err();
        assert!(
            err.to_string()
                .contains("file system operations are disabled"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn allow_dir_rejects_remote_mounts_and_listings() {
        let allowed = tempdir().unwrap();
        let config = Config {
            allow_dir: Some(allowed.path().to_path_buf()),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();

        // Remote mounts are rejected up front (httpfs cannot load under the
        // sandbox), with an actionable message instead of DuckDB's
        // extension-load error.
        let err = engine
            .mount_file(Path::new("s3://bucket/data.parquet"), None)
            .unwrap_err();
        assert!(
            err.to_string().contains("allow_dir"),
            "unexpected error: {err}"
        );

        // Remote listings are rejected too (both DuckDB glob and SigV4).
        let err = engine.list_remote_files("s3://bucket/", 10).unwrap_err();
        assert!(
            err.to_string().contains("allow_dir"),
            "unexpected error: {err}"
        );
        let err = engine.list_s3_buckets().unwrap_err();
        assert!(
            err.to_string().contains("allow_dir"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn allow_dir_still_allows_default_export_dir_writes() {
        let allowed = tempdir().unwrap();
        let config = Config {
            allow_dir: Some(allowed.path().to_path_buf()),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();

        let target = crate::security::default_export_dir()
            .unwrap()
            .join("allow_dir_export_test.csv");
        let _ = fs::remove_file(&target);
        engine
            .export_query(
                "SELECT 1 AS a",
                &target,
                ExportFormat::Csv,
                ExportOptions::default(),
            )
            .unwrap();
        assert!(target.exists());
        let _ = fs::remove_file(&target);
    }

    #[test]
    fn allow_dir_lockdown_survives_rebuild() {
        let allowed = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let ok_csv = allowed.path().join("ok.csv");
        fs::write(&ok_csv, "a\n1\n").unwrap();
        let secret_csv = outside.path().join("secret.csv");
        fs::write(&secret_csv, "s\nleak\n").unwrap();

        let config = Config {
            allow_dir: Some(allowed.path().to_path_buf()),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();
        engine.mount_file(&ok_csv, None).unwrap();
        engine.rebuild().unwrap();

        engine.run_query("SELECT * FROM ok").unwrap();
        let sql = format!("SELECT * FROM read_csv_auto('{}')", secret_csv.display());
        let err = engine.run_query(&sql).unwrap_err();
        assert!(
            err.to_string()
                .contains("file system operations are disabled"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn mount_remote_db_and_duckdb_rejected() {
        let engine = Engine::new(&Config::default()).unwrap();
        for remote in ["s3://bucket/shop.db", "s3://bucket/sales.duckdb"] {
            let err = engine.mount_file(Path::new(remote), None).unwrap_err();
            assert!(
                matches!(err, DuckAnythingError::PathValidation(_)),
                "{remote}: {err:?}"
            );
            assert!(err.to_string().contains("local"), "{remote}: {err}");
        }
    }

    #[test]
    fn export_rejects_overwriting_mounted_duckdb_source() {
        let dir = tempdir().unwrap();
        let f = write_duckdb(
            dir.path(),
            "sales.duckdb",
            "CREATE TABLE orders (id INTEGER); INSERT INTO orders VALUES (1);",
        );
        let config = Config {
            export_dir: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();
        engine.mount_file(&f, None).unwrap();

        let err = engine
            .export_query(
                "SELECT * FROM sales_orders",
                &f,
                ExportFormat::Markdown,
                ExportOptions {
                    overwrite: true,
                    ..ExportOptions::default()
                },
            )
            .unwrap_err();
        assert!(
            matches!(err, DuckAnythingError::PathValidation(_)),
            "{err:?}"
        );
    }
}

#[cfg(test)]
mod sqlite_lazy_tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write_sqlite(dir: &Path, name: &str, script: &str) -> PathBuf {
        let path = dir.join(name);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(script).unwrap();
        path
    }

    /// Attempts to load sqlite_scanner on `engine`; false means the extension
    /// is unavailable (offline with an empty cache, etc.) and lazy-specific
    /// assertions must be skipped.
    fn scanner_ready(engine: &Engine) -> bool {
        let mut guard = engine.inner.lock().unwrap();
        engine.ensure_sqlite_scanner(&mut guard)
    }

    fn lazy() -> MountOptions {
        MountOptions {
            sqlite_lazy_load: true,
        }
    }

    fn materialized() -> MountOptions {
        MountOptions {
            sqlite_lazy_load: false,
        }
    }

    // T1.1 — MountOptions defaults to lazy loading enabled.
    #[test]
    fn mount_options_default_is_lazy_true() {
        assert!(MountOptions::default().sqlite_lazy_load);
    }

    // T1.2/T1.3/T1.4 — extension rules, `.db` header sniffing, non-SQLite.
    #[test]
    fn is_local_sqlite_path_rules() {
        let dir = tempdir().unwrap();
        let csv = dir.path().join("sales.csv");
        fs::write(&csv, "a\n1\n").unwrap();
        let ddl = "CREATE TABLE t (a INTEGER);";
        let sqlite = write_sqlite(dir.path(), "shop.sqlite", ddl);
        let sqlite3 = write_sqlite(dir.path(), "shop.sqlite3", ddl);
        let db_sqlite = write_sqlite(dir.path(), "shop.db", ddl);
        let duckdb = dir.path().join("warehouse.duckdb");
        let mut bytes = vec![0u8; 8];
        bytes.extend_from_slice(b"DUCK");
        bytes.extend_from_slice(&[0u8; 8]);
        fs::write(&duckdb, bytes).unwrap();
        let db_duck = dir.path().join("warehouse.db");
        let mut bytes = vec![0u8; 8];
        bytes.extend_from_slice(b"DUCK");
        bytes.extend_from_slice(&[0u8; 8]);
        fs::write(&db_duck, bytes).unwrap();
        let no_ext = dir.path().join("plain");
        fs::write(&no_ext, "x").unwrap();
        let missing = dir.path().join("missing.sqlite");

        assert!(Engine::is_local_sqlite_path(&sqlite));
        assert!(Engine::is_local_sqlite_path(&sqlite3));
        assert!(Engine::is_local_sqlite_path(&db_sqlite));
        // Extension alone is enough for `.sqlite` even if the file is absent.
        assert!(Engine::is_local_sqlite_path(&missing));
        assert!(!Engine::is_local_sqlite_path(&duckdb));
        assert!(!Engine::is_local_sqlite_path(&db_duck));
        assert!(!Engine::is_local_sqlite_path(&csv));
        assert!(!Engine::is_local_sqlite_path(&no_ext));
        assert!(!Engine::is_local_sqlite_path(Path::new(
            "s3://bucket/shop.sqlite"
        )));
    }

    // T2.1/T2.2 — locked-down allow-dir mode makes the extension unavailable,
    // flips the sticky flag, and falls back without retrying on later mounts.
    #[test]
    fn locked_mode_marks_scanner_unavailable_and_falls_back() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple');",
        );
        let config = Config {
            allow_dir: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();
        let info = engine.mount_file(&path, None).unwrap();
        assert!(info.lazy_fallback, "locked mode must fall back");
        {
            let guard = engine.inner.lock().unwrap();
            assert!(!guard.sqlite_scanner_loaded);
            assert!(guard.sqlite_scanner_unavailable);
        }
        let result = engine.run_query("SELECT name FROM shop_items").unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Text("apple".into())]]);

        // Second mount: still unavailable, still materializes.
        let info2 = engine.mount_file(&path, Some("shop_copy")).unwrap();
        assert!(info2.lazy_fallback);
        let guard = engine.inner.lock().unwrap();
        assert!(guard.sqlite_scanner_unavailable);
        assert!(!guard.sqlite_scanner_loaded);
    }

    // T2.3 — with a usable extension LOAD succeeds and the flags reflect it.
    #[test]
    fn scanner_loads_when_available() {
        let engine = Engine::new(&Config::default()).unwrap();
        if !scanner_ready(&engine) {
            println!("skipping: sqlite_scanner extension unavailable in this environment");
            return;
        }
        {
            let guard = engine.inner.lock().unwrap();
            assert!(guard.sqlite_scanner_loaded);
            assert!(!guard.sqlite_scanner_unavailable);
        }

        // T2.2 — once marked unavailable, ensure returns false immediately
        // without attempting LOAD/INSTALL (the extension *is* available on
        // this connection, so a retry would succeed and flip `loaded`).
        let engine = Engine::new(&Config::default()).unwrap();
        let mut guard = engine.inner.lock().unwrap();
        guard.sqlite_scanner_unavailable = true;
        assert!(!engine.ensure_sqlite_scanner(&mut guard));
        assert!(!guard.sqlite_scanner_loaded);
        assert!(guard.sqlite_scanner_unavailable);
    }

    // T3.1 — lazy mount queries data, reports no fallback, records lazy mode.
    #[test]
    fn lazy_mount_queries_data() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple'), (2, 'pear');",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        if !scanner_ready(&engine) {
            println!("skipping: sqlite_scanner extension unavailable");
            return;
        }
        let info = engine.mount_file_with_options(&path, None, lazy()).unwrap();
        assert!(!info.lazy_fallback);
        assert_eq!(info.views, vec!["shop_items".to_string()]);
        assert!(engine.list_views()[0].lazy_load);
        let result = engine
            .run_query("SELECT id, name FROM shop_items ORDER BY id")
            .unwrap();
        assert_eq!(
            result.rows,
            vec![
                vec![Cell::Int(1), Cell::Text("apple".into())],
                vec![Cell::Int(2), Cell::Text("pear".into())],
            ]
        );
    }

    // T3.2 — lazy and materialized paths produce identical view lists
    // (sanitization + collision suffixes).
    #[test]
    fn lazy_and_materialized_view_names_match() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "weird.sqlite",
            "CREATE TABLE \"a-b\" (x INTEGER);
             CREATE TABLE \"a b\" (x INTEGER);
             CREATE TABLE \"123tab\" (x INTEGER);
             CREATE TABLE \"Users\" (x INTEGER);",
        );
        let lazy_engine = Engine::new(&Config::default()).unwrap();
        if !scanner_ready(&lazy_engine) {
            println!("skipping: sqlite_scanner extension unavailable");
            return;
        }
        let mat_engine = Engine::new(&Config::default()).unwrap();
        let lazy_info = lazy_engine
            .mount_file_with_options(&path, None, lazy())
            .unwrap();
        let mat_info = mat_engine
            .mount_file_with_options(&path, None, materialized())
            .unwrap();
        assert_eq!(lazy_info.views, mat_info.views);
        assert_eq!(lazy_info.view_name, mat_info.view_name);
        assert!(lazy_engine.list_views()[0].lazy_load);
        assert!(!mat_engine.list_views()[0].lazy_load);
    }

    // T3.3 — untyped, mixed and all-NULL columns report the same column types
    // and query values in both paths.
    #[test]
    fn lazy_and_materialized_types_and_values_match() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "types.sqlite",
            "CREATE TABLE t (id INTEGER, untyped, mixed, allnull, name TEXT, raw BLOB);
             INSERT INTO t VALUES (1, 'x', 1, NULL, 'a', x'01');
             INSERT INTO t VALUES (2, 'y', 'two', NULL, 'b', x'0203');
             INSERT INTO t VALUES (3, NULL, 2.5, NULL, NULL, NULL);",
        );
        let lazy_engine = Engine::new(&Config::default()).unwrap();
        if !scanner_ready(&lazy_engine) {
            println!("skipping: sqlite_scanner extension unavailable");
            return;
        }
        let mat_engine = Engine::new(&Config::default()).unwrap();
        lazy_engine
            .mount_file_with_options(&path, None, lazy())
            .unwrap();
        mat_engine
            .mount_file_with_options(&path, None, materialized())
            .unwrap();

        let lazy_desc = lazy_engine.describe_view("types_t").unwrap();
        let mat_desc = mat_engine.describe_view("types_t").unwrap();
        let lazy_types: Vec<(&str, &str)> = lazy_desc
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.type_name.as_str()))
            .collect();
        let mat_types: Vec<(&str, &str)> = mat_desc
            .columns
            .iter()
            .map(|c| (c.name.as_str(), c.type_name.as_str()))
            .collect();
        assert_eq!(lazy_types, mat_types);

        let lazy_rows = lazy_engine
            .run_query("SELECT * FROM types_t ORDER BY id")
            .unwrap();
        let mat_rows = mat_engine
            .run_query("SELECT * FROM types_t ORDER BY id")
            .unwrap();
        assert_eq!(lazy_rows.rows, mat_rows.rows);
    }

    // T3.4 — fallback mount is queryable and uses the same view names as a
    // lazy mount.
    #[test]
    fn locked_mode_fallback_is_queryable_with_same_views() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple');
             CREATE TABLE \"my items\" (id INTEGER);",
        );
        let locked = Config {
            allow_dir: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let locked_engine = Engine::new(&locked).unwrap();
        let info = locked_engine.mount_file(&path, None).unwrap();
        assert!(info.lazy_fallback);
        let result = locked_engine
            .run_query("SELECT name FROM shop_items")
            .unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Text("apple".into())]]);

        let mat_engine = Engine::new(&Config::default()).unwrap();
        let mat_info = mat_engine
            .mount_file_with_options(&path, None, materialized())
            .unwrap();
        assert_eq!(info.views, mat_info.views);
        assert!(!mat_engine.list_views()[0].lazy_load);
    }

    // T3.5 — disabling the option materializes and reports no fallback.
    #[test]
    fn lazy_disabled_materializes_without_fallback() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER);
             INSERT INTO items VALUES (7);",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        let info = engine
            .mount_file_with_options(&path, None, materialized())
            .unwrap();
        assert!(!info.lazy_fallback);
        assert!(!engine.list_views()[0].lazy_load);
        let result = engine.run_query("SELECT id FROM shop_items").unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Int(7)]]);
        // Materialized mounts never need the extension.
        let guard = engine.inner.lock().unwrap();
        assert!(!guard.sqlite_scanner_loaded);
    }

    // T3.6 — lazy mount + query leaves source bytes and mtime untouched.
    #[test]
    fn lazy_mount_never_modifies_source() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple');",
        );
        let before_bytes = fs::read(&path).unwrap();
        let before_mtime = fs::metadata(&path).unwrap().modified().unwrap();

        let engine = Engine::new(&Config::default()).unwrap();
        if !scanner_ready(&engine) {
            println!("skipping: sqlite_scanner extension unavailable");
            return;
        }
        let info = engine.mount_file_with_options(&path, None, lazy()).unwrap();
        assert!(!info.lazy_fallback);
        engine.run_query("SELECT * FROM shop_items").unwrap();

        assert_eq!(fs::read(&path).unwrap(), before_bytes);
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            before_mtime
        );
    }

    // T3.7 — the option is ignored for CSV mounts.
    #[test]
    fn option_ignored_for_csv() {
        let dir = tempdir().unwrap();
        let csv = dir.path().join("sales.csv");
        fs::write(&csv, "id\n1\n").unwrap();
        let e1 = Engine::new(&Config::default()).unwrap();
        let e2 = Engine::new(&Config::default()).unwrap();
        let i1 = e1.mount_file_with_options(&csv, None, lazy()).unwrap();
        let i2 = e2
            .mount_file_with_options(&csv, None, materialized())
            .unwrap();
        assert_eq!(i1, i2);
        assert!(!i1.lazy_fallback);
        assert_eq!(
            e1.run_query("SELECT * FROM sales").unwrap().rows,
            e2.run_query("SELECT * FROM sales").unwrap().rows
        );
    }

    // T4.1/T4.4 — lazy mount survives rebuild (extension reloaded on the new
    // connection) and stays lazy.
    #[test]
    fn rebuild_replays_lazy_sqlite_mount() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple');",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        if !scanner_ready(&engine) {
            println!("skipping: sqlite_scanner extension unavailable");
            return;
        }
        engine.mount_file_with_options(&path, None, lazy()).unwrap();
        assert!(
            engine.inner.lock().unwrap().sqlite_scanner_loaded,
            "scanner should be loaded before rebuild"
        );
        engine.rebuild().unwrap();
        let result = engine.run_query("SELECT name FROM shop_items").unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Text("apple".into())]]);
        assert!(engine.list_views()[0].lazy_load);
        let guard = engine.inner.lock().unwrap();
        assert!(guard.sqlite_scanner_loaded);
        assert!(!guard.sqlite_scanner_unavailable);
    }

    // T4.2 — materialized mounts are replayed by materialization.
    #[test]
    fn rebuild_replays_materialized_sqlite_mount() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple');",
        );
        let engine = Engine::new(&Config::default()).unwrap();
        engine
            .mount_file_with_options(&path, None, materialized())
            .unwrap();
        engine.rebuild().unwrap();
        let result = engine.run_query("SELECT name FROM shop_items").unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Text("apple".into())]]);
        assert!(!engine.list_views()[0].lazy_load);
        assert!(!engine.inner.lock().unwrap().sqlite_scanner_loaded);
    }

    // T4.3 — an unavailable extension is not retried on rebuild; the fallback
    // mount is materialized again and remains queryable.
    #[test]
    fn rebuild_does_not_retry_unavailable_scanner() {
        let dir = tempdir().unwrap();
        let path = write_sqlite(
            dir.path(),
            "shop.sqlite",
            "CREATE TABLE items (id INTEGER, name TEXT);
             INSERT INTO items VALUES (1, 'apple');",
        );
        let config = Config {
            allow_dir: Some(dir.path().to_path_buf()),
            ..Config::default()
        };
        let engine = Engine::new(&config).unwrap();
        let info = engine.mount_file(&path, None).unwrap();
        assert!(info.lazy_fallback);
        engine.rebuild().unwrap();
        let result = engine.run_query("SELECT name FROM shop_items").unwrap();
        assert_eq!(result.rows, vec![vec![Cell::Text("apple".into())]]);
        let guard = engine.inner.lock().unwrap();
        assert!(!guard.sqlite_scanner_loaded);
        assert!(guard.sqlite_scanner_unavailable);
    }
}
