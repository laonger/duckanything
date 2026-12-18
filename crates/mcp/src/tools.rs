//! Wave 4 Lane A: MCP tool definitions and dispatch.
//!
//! Five tools are exposed to MCP clients — `load_file`, `describe`, `run_sql`,
//! `list_files` and `export_data` — all backed by the synchronous [`Engine`]
//! API. Every tool returns a uniform JSON envelope as its single text block:
//!
//! ```json
//! {"ok": true, "data": ..., "metadata": {...}}
//! ```
//!
//! Errors are reported inside the envelope (`{"ok": false, "error": "..."}`),
//! never via `CallToolResult::is_error`; `CallToolError` is only used by the
//! generated `TryFrom<CallToolRequestParams>` for protocol-level failures such
//! as argument parsing.
//!
//! The engine is synchronous (it blocks on a worker thread + `recv_timeout`
//! internally), so each tool's `call_tool` runs the engine call inside
//! `tokio::task::spawn_blocking` to avoid stalling a tokio worker.
//!
//! The MCP server (Wave 4 Lane B) is not implemented yet, so nothing in this
//! module is reachable from the binary; dead-code warnings are suppressed here
//! exactly as in the other not-yet-wired core modules.

#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent};
use rust_mcp_sdk::tool_box;

use duckanything_core::engine::{Engine, FileFormat};
use duckanything_core::error::DuckAnythingError;
use duckanything_core::export::{ExportFormat, ExportOptions};
use duckanything_core::format::{Cell, Format, format_result};

/// Default row limit for `run_sql` when the caller does not pass `max_rows`.
/// Mirrors `Config::default().max_rows` (the tool layer has no config access).
const DEFAULT_MAX_ROWS: usize = 100;

/// 2^53 — the largest integer exactly representable in a JS `Number`.
/// Values with magnitude >= this are rendered as strings in JSON output.
const JS_SAFE_INT: u64 = 1 << 53;

/// Upper bound (seconds) for a per-query `timeout_secs` override. Values above
/// this are silently clamped to prevent a caller from pinning the engine.
const MAX_TOOL_TIMEOUT_SECS: u64 = 600;

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

/// Mounts a local data file (CSV, JSON, or Parquet) as a read-only view that
/// can be queried with `run_sql`.
#[mcp_tool(
    name = "load_file",
    description = "Mounts a local data file (CSV, JSON, Parquet, or SQLite) as read-only view(s) that can be queried with run_sql. A SQLite file materializes every user table as `<prefix>_<table>` views; the response lists all queryable view names",
    title = "Load File",
    idempotent_hint = true,
    destructive_hint = false,
    open_world_hint = false,
    read_only_hint = true
)]
#[derive(Debug, ::serde::Deserialize, ::serde::Serialize, JsonSchema)]
pub struct LoadFileTool {
    /// Path to the data file to mount as a view (csv, json, parquet, or sqlite).
    file: String,
    /// Optional view name; defaults to the file stem when omitted. For SQLite
    /// files it is the prefix of the materialized `<prefix>_<table>` views.
    alias: Option<String>,
}

impl LoadFileTool {
    pub async fn call_tool(&self, engine: &Arc<Engine>) -> CallToolResult {
        let file = self.file.clone();
        let alias = self.alias.clone();
        let engine = Arc::clone(engine);
        tokio::task::spawn_blocking(move || {
            tracing::debug!(tool = "load_file", file = %file, alias = ?alias, "call_tool");
            let info = match engine.mount_file(Path::new(&file), alias.as_deref()) {
                Ok(info) => info,
                Err(err) => {
                    tracing::warn!(tool = "load_file", error = %err, "call_tool failed");
                    return envelope_err(&err);
                }
            };
            // Supplement the mount result with column name/type info for the
            // primary view (first materialized view for SQLite mounts).
            let primary = info
                .views
                .first()
                .cloned()
                .unwrap_or_else(|| info.view_name.clone());
            let columns = match engine.describe_view(&primary) {
                Ok(desc) => desc
                    .columns
                    .iter()
                    .map(|c| {
                        serde_json::json!({
                            "name": c.name,
                            "type": c.type_name,
                        })
                    })
                    .collect::<Vec<_>>(),
                Err(_) => Vec::new(),
            };
            let data = serde_json::json!({
                "view_name": info.view_name,
                "views": info.views,
                "file_path": info.file_path.to_string_lossy(),
                "format": format_str(&info.format),
            });
            let metadata = serde_json::json!({ "columns": columns });
            envelope_ok(data, metadata)
        })
        .await
        .unwrap_or_else(|join_err| envelope_err_msg(format!("tool execution panicked: {join_err}")))
    }
}

/// Describes a mounted view: column names, DuckDB types, and sample values.
#[mcp_tool(
    name = "describe",
    description = "Describes a mounted view: column names, DuckDB types, and up to three sample values per column",
    title = "Describe View",
    idempotent_hint = true,
    destructive_hint = false,
    open_world_hint = false,
    read_only_hint = true
)]
#[derive(Debug, ::serde::Deserialize, ::serde::Serialize, JsonSchema)]
pub struct DescribeTool {
    /// Name of the mounted view to describe.
    view: String,
}

impl DescribeTool {
    pub async fn call_tool(&self, engine: &Arc<Engine>) -> CallToolResult {
        let view = self.view.clone();
        let engine = Arc::clone(engine);
        tokio::task::spawn_blocking(move || {
            tracing::debug!(tool = "describe", view = %view, "call_tool");
            match engine.describe_view(&view) {
                Ok(desc) => {
                    let data = desc
                        .columns
                        .iter()
                        .map(|c| {
                            serde_json::json!({
                                "name": c.name,
                                "type": c.type_name,
                                "samples": c.samples.iter().map(cell_to_json).collect::<Vec<_>>(),
                            })
                        })
                        .collect::<Vec<_>>();
                    let metadata = serde_json::json!({ "view_name": desc.view_name });
                    envelope_ok(serde_json::Value::Array(data), metadata)
                }
                Err(err) => {
                    tracing::warn!(tool = "describe", error = %err, "call_tool failed");
                    envelope_err(&err)
                }
            }
        })
        .await
        .unwrap_or_else(|join_err| envelope_err_msg(format!("tool execution panicked: {join_err}")))
    }
}

/// Runs a read-only SQL query (SELECT/WITH/FROM) against mounted views.
#[mcp_tool(
    name = "run_sql",
    description = "Runs a read-only SQL query (SELECT/WITH/FROM) against the mounted views",
    title = "Run SQL",
    idempotent_hint = true,
    destructive_hint = false,
    open_world_hint = false,
    read_only_hint = true
)]
#[derive(Debug, ::serde::Deserialize, ::serde::Serialize, JsonSchema)]
pub struct RunSqlTool {
    /// The read-only SQL statement to execute.
    sql: String,
    /// Overrides the default row limit (100) for this query.
    ///
    /// `u64` rather than `usize`: the SDK's `JsonSchema` derive does not
    /// recognize `usize` and would treat it as a nested struct.
    max_rows: Option<u64>,
    /// Max seconds this query may run, overriding the server default (30).
    /// Use when a large scan legitimately needs longer; keep small for
    /// interactive queries.
    timeout_secs: Option<u64>,
}

impl RunSqlTool {
    pub async fn call_tool(&self, engine: &Arc<Engine>) -> CallToolResult {
        let sql = self.sql.clone();
        // `max_rows` is `u64` for the JSON schema (see field docs); the engine
        // formatting API takes `usize`, and a row limit that does not fit in
        // `usize` is not realistic, so a plain cast is fine.
        let max_rows = self.max_rows.unwrap_or(DEFAULT_MAX_ROWS as u64) as usize;
        // Per-query timeout override: clamp to a sane upper bound so a caller
        // cannot pin the engine with an absurd value. `None`/0 → server default.
        let timeout_secs = self
            .timeout_secs
            .filter(|&t| t > 0)
            .map(|t| t.min(MAX_TOOL_TIMEOUT_SECS));
        let engine = Arc::clone(engine);
        tokio::task::spawn_blocking(move || {
            tracing::debug!(
                tool = "run_sql",
                sql = %sql,
                max_rows = max_rows,
                timeout_secs = ?timeout_secs,
                "call_tool"
            );
            let start = std::time::Instant::now();
            let result = match timeout_secs {
                Some(t) => engine.run_query_with_timeout(&sql, t),
                None => engine.run_query(&sql),
            };
            let mut result = match result {
                Ok(result) => result,
                Err(err) => {
                    tracing::warn!(tool = "run_sql", error = %err, "call_tool failed");
                    return envelope_err(&err);
                }
            };
            let elapsed_ms = start.elapsed().as_millis() as u64;

            // format_result truncates `result.rows` in place and records the
            // truncation in `result.truncated`.
            let formatted = match format_result(&mut result, Format::Json, max_rows) {
                Ok(text) => text,
                Err(err) => return envelope_err(&err),
            };
            // The formatted text is JSON; parse it back so `data` is a real
            // JSON array. If parsing ever fails, fall back to the raw string.
            let data = serde_json::from_str::<serde_json::Value>(&formatted)
                .unwrap_or_else(|_| serde_json::Value::String(formatted));

            let truncated = result.truncated.as_ref();
            let mut metadata = serde_json::Map::new();
            metadata.insert(
                "truncated".to_string(),
                serde_json::Value::Bool(truncated.is_some()),
            );
            metadata.insert(
                "returned_rows".to_string(),
                serde_json::Value::from(result.rows.len()),
            );
            if let Some(rl) = truncated {
                metadata.insert("total_rows".to_string(), serde_json::Value::from(rl.total));
            }
            metadata.insert(
                "elapsed_ms".to_string(),
                serde_json::Value::from(elapsed_ms),
            );
            metadata.insert(
                "columns".to_string(),
                serde_json::Value::Array(
                    result
                        .columns
                        .iter()
                        .map(|c| serde_json::Value::String(c.clone()))
                        .collect(),
                ),
            );
            envelope_ok(data, serde_json::Value::Object(metadata))
        })
        .await
        .unwrap_or_else(|join_err| envelope_err_msg(format!("tool execution panicked: {join_err}")))
    }
}

/// Lists mounted views, or the contents of a remote (S3/MinIO) prefix.
#[mcp_tool(
    name = "list_files",
    description = "Lists mounted views; or, when `path` is given, lists object paths matching a remote glob pattern (s3://bucket/prefix/ or with * wildcards) in an S3/MinIO bucket via DuckDB httpfs",
    title = "List Files",
    idempotent_hint = true,
    destructive_hint = false,
    open_world_hint = false,
    read_only_hint = true
)]
#[derive(Debug, ::serde::Deserialize, ::serde::Serialize, JsonSchema)]
pub struct ListFilesTool {
    /// Optional remote glob pattern (`s3://bucket/prefix/` or with `*`/`**`
    /// wildcards). When given, lists matching object paths in the S3/MinIO
    /// bucket via DuckDB httpfs; a trailing `/` lists the prefix's immediate
    /// children. When omitted, lists the currently mounted views instead.
    path: Option<String>,
    /// Maximum number of paths to return for a remote listing (default 1000).
    /// Ignored when `path` is omitted.
    limit: Option<u32>,
}

impl ListFilesTool {
    pub async fn call_tool(&self, engine: &Arc<Engine>) -> CallToolResult {
        let path = self.path.clone();
        let limit = self.limit.unwrap_or(1000) as usize;
        let engine = Arc::clone(engine);
        tokio::task::spawn_blocking(move || match path {
            Some(pattern) => {
                tracing::debug!(tool = "list_files", pattern = %pattern, "call_tool");
                match engine.list_remote_files(&pattern, limit) {
                    Ok(paths) => {
                        let metadata = serde_json::json!({
                            "count": paths.len(),
                            "truncated": paths.len() >= limit,
                        });
                        envelope_ok(
                            serde_json::json!({ "path": pattern, "files": paths }),
                            metadata,
                        )
                    }
                    Err(err) => {
                        tracing::warn!(tool = "list_files", error = %err, "call_tool failed");
                        envelope_err(&err)
                    }
                }
            }
            None => {
                tracing::debug!(tool = "list_files", "call_tool");
                let views = engine.list_views();
                let data = views
                    .iter()
                    .map(|m| {
                        serde_json::json!({
                            "view_name": m.view_name,
                            "views": m.views,
                            "file_path": m.file_path.to_string_lossy(),
                            "format": format_str(&m.format),
                        })
                    })
                    .collect::<Vec<_>>();
                let metadata = serde_json::json!({ "count": data.len() });
                envelope_ok(serde_json::Value::Array(data), metadata)
            }
        })
        .await
        .unwrap_or_else(|join_err| envelope_err_msg(format!("tool execution panicked: {join_err}")))
    }
}

/// Export format tool parameter: a thin wrapper so the MCP `JsonSchema`
/// derive has a schema hook (`json_schema`) for the custom type, while serde
/// delegates parsing to [`ExportFormat::parse`] (ASCII case-insensitive, and
/// its error message lists every supported format).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportFormatParam(pub ExportFormat);

impl ExportFormatParam {
    /// Inherent schema used by the `JsonSchema` derive for custom field types.
    pub fn json_schema() -> serde_json::Map<String, serde_json::Value> {
        let mut map = serde_json::Map::new();
        map.insert(
            "type".to_string(),
            serde_json::Value::String("string".to_string()),
        );
        map.insert(
            "enum".to_string(),
            serde_json::json!(["csv", "json", "parquet", "duckdb", "markdown"]),
        );
        map.insert(
            "description".to_string(),
            serde_json::Value::String(
                "Export format; inferred from the target extension when omitted".to_string(),
            ),
        );
        map
    }
}

impl<'de> ::serde::Deserialize<'de> for ExportFormatParam {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: ::serde::Deserializer<'de>,
    {
        let raw = <String as ::serde::Deserialize>::deserialize(deserializer)?;
        ExportFormat::parse(&raw)
            .map(ExportFormatParam)
            .map_err(::serde::de::Error::custom)
    }
}

impl ::serde::Serialize for ExportFormatParam {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: ::serde::Serializer,
    {
        serializer.serialize_str(self.0.as_str())
    }
}

/// Exports the result of a read-only SQL query to a file.
#[mcp_tool(
    name = "export_data",
    description = "Exports the result of a read-only SQL query to a file. Formats: csv, json, parquet, duckdb (database file) and markdown (GFM table). The format is inferred from the target extension when omitted (csv/json/parquet/duckdb/db/md/markdown). Targets are confined to the export directory (DUCKANYTHING_EXPORT_DIR, default <system temp>/duckanything). Set overwrite to replace an existing target; table_name (duckdb only) names the created table (default data); max_rows (markdown only) truncates the table; timeout_secs overrides the query timeout",
    title = "Export Data",
    idempotent_hint = false,
    destructive_hint = true,
    open_world_hint = false,
    read_only_hint = false
)]
#[derive(Debug, ::serde::Deserialize, ::serde::Serialize, JsonSchema)]
pub struct ExportDataTool {
    /// The read-only SQL statement whose result is exported.
    sql: String,
    /// Target file path (including extension).
    target: String,
    /// Export format; inferred from `target`'s extension when omitted.
    format: Option<ExportFormatParam>,
    /// Replace an existing target file. Default: false.
    overwrite: Option<bool>,
    /// Name of the created table (duckdb format only; default `data`).
    table_name: Option<String>,
    /// Row limit for the markdown format (default: server max_rows).
    ///
    /// `u64` rather than `usize` (see `RunSqlTool::max_rows`).
    max_rows: Option<u64>,
    /// Max seconds the export query may run, overriding the server default.
    timeout_secs: Option<u64>,
}

impl ExportDataTool {
    pub async fn call_tool(&self, engine: &Arc<Engine>) -> CallToolResult {
        let sql = self.sql.clone();
        let target = std::path::PathBuf::from(&self.target);
        let format = match self.format {
            Some(param) => param.0,
            None => match ExportFormat::infer_from_extension(&target) {
                Some(format) => format,
                None => {
                    return envelope_err_msg(format!(
                        "cannot infer export format from target '{}': unknown extension \
                         (supported: csv, json, parquet, duckdb, markdown); pass `format` \
                         explicitly or use a supported target extension",
                        self.target
                    ));
                }
            },
        };
        let opts = ExportOptions {
            overwrite: self.overwrite.unwrap_or(false),
            // MCP clients pass a path string, not a native-dialog selection,
            // so the export-directory whitelist still applies.
            allow_any_path: false,
            table_name: self.table_name.clone(),
            // Same rationale as `RunSqlTool::max_rows`: `u64` in the JSON
            // schema, `usize` in the plain-Rust engine options.
            max_rows: self.max_rows.map(|n| n as usize),
            // Same clamp semantics as `RunSqlTool::timeout_secs`.
            timeout_secs: self
                .timeout_secs
                .filter(|&t| t > 0)
                .map(|t| t.min(MAX_TOOL_TIMEOUT_SECS)),
        };
        let engine = Arc::clone(engine);
        tokio::task::spawn_blocking(move || {
            tracing::debug!(
                tool = "export_data",
                sql = %sql,
                target = %target.display(),
                format = format.as_str(),
                "call_tool"
            );
            match engine.export_query(&sql, &target, format, opts) {
                Ok(result) => {
                    let data = serde_json::json!({
                        "rows_exported": result.rows_exported,
                        "bytes_written": result.bytes_written,
                        "format": result.format.as_str(),
                        "path": result.path.to_string_lossy(),
                    });
                    let metadata = serde_json::json!({
                        "format": result.format.as_str(),
                        "target": result.path.to_string_lossy(),
                    });
                    envelope_ok(data, metadata)
                }
                Err(err) => {
                    tracing::warn!(tool = "export_data", error = %err, "call_tool failed");
                    envelope_err(&err)
                }
            }
        })
        .await
        .unwrap_or_else(|join_err| envelope_err_msg(format!("tool execution panicked: {join_err}")))
    }
}

// Generates `pub enum DuckTools` with variants for each tool, plus
// `DuckTools::tools()`, `DuckTools::tool_name()` and
// `TryFrom<CallToolRequestParams>` (which reports argument-parsing failures as
// `CallToolError`).
tool_box!(
    DuckTools,
    [
        LoadFileTool,
        DescribeTool,
        RunSqlTool,
        ListFilesTool,
        ExportDataTool
    ]
);

// ---------------------------------------------------------------------------
// Envelope helpers
// ---------------------------------------------------------------------------

/// Builds a success envelope `{"ok": true, "data": ..., "metadata": ...}` and
/// serializes it as the single text block of a [`CallToolResult`].
fn envelope_ok(data: serde_json::Value, metadata: serde_json::Value) -> CallToolResult {
    let envelope = serde_json::json!({
        "ok": true,
        "data": data,
        "metadata": metadata,
    });
    CallToolResult::text_content(vec![TextContent::from(
        serde_json::to_string(&envelope).expect("envelope is always serializable"),
    )])
}

/// Builds an error envelope `{"ok": false, "error": "<message>"}`.
fn envelope_err(err: &DuckAnythingError) -> CallToolResult {
    envelope_err_msg(err.to_string())
}

/// Builds an error envelope from a raw message (e.g. a panicked blocking task).
fn envelope_err_msg(message: String) -> CallToolResult {
    let envelope = serde_json::json!({
        "ok": false,
        "error": message,
    });
    CallToolResult::text_content(vec![TextContent::from(
        serde_json::to_string(&envelope).expect("envelope is always serializable"),
    )])
}

// ---------------------------------------------------------------------------
// Value mapping
// ---------------------------------------------------------------------------

/// Maps a [`FileFormat`] to its lowercase extension string.
fn format_str(format: &FileFormat) -> &'static str {
    match format {
        FileFormat::Csv => "csv",
        FileFormat::Json => "json",
        FileFormat::Parquet => "parquet",
        FileFormat::Sqlite => "sqlite",
        FileFormat::DuckDb => "duckdb",
    }
}

/// Maps a [`Cell`] to a JSON value following the JS-safe-number rules:
/// integers with |n| >= 2^53 become strings, floats become strings, blobs
/// become lowercase hex, and lists/structs recurse.
///
/// Note: `duckanything_core::format` has an identical private helper; it is not
/// exported, so this module keeps its own copy.
fn cell_to_json(cell: &Cell) -> serde_json::Value {
    match cell {
        Cell::Null => serde_json::Value::Null,
        Cell::Bool(b) => serde_json::Value::Bool(*b),
        Cell::Int(n) => {
            if n.unsigned_abs() >= JS_SAFE_INT {
                serde_json::Value::String(n.to_string())
            } else {
                serde_json::Value::Number((*n).into())
            }
        }
        Cell::UInt(n) => {
            if *n >= JS_SAFE_INT {
                serde_json::Value::String(n.to_string())
            } else {
                serde_json::Value::Number((*n).into())
            }
        }
        Cell::Float(f) => serde_json::Value::String(format!("{f}")),
        Cell::Decimal(s) => serde_json::Value::String(s.clone()),
        Cell::Text(s) => serde_json::Value::String(s.clone()),
        Cell::Date(s) | Cell::Timestamp(s) | Cell::Time(s) => serde_json::Value::String(s.clone()),
        Cell::Blob(bytes) => serde_json::Value::String(to_hex(bytes)),
        Cell::List(cells) => serde_json::Value::Array(cells.iter().map(cell_to_json).collect()),
        Cell::Struct(fields) => {
            let mut obj = serde_json::Map::new();
            for (name, value) in fields {
                obj.insert(name.clone(), cell_to_json(value));
            }
            serde_json::Value::Object(obj)
        }
    }
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckanything_core::security::Config;
    use std::fs;
    use tempfile::tempdir;

    /// Extracts the JSON envelope from a CallToolResult's single text block.
    fn envelope(result: &CallToolResult) -> serde_json::Value {
        let text = result
            .content
            .first()
            .expect("result has one content block")
            .as_text_content()
            .expect("content is text")
            .text
            .clone();
        serde_json::from_str(&text).expect("envelope is valid JSON")
    }

    #[test]
    fn envelope_ok_has_expected_shape() {
        let result = envelope_ok(serde_json::json!({"a": 1}), serde_json::json!({"n": 2}));
        let env = envelope(&result);
        assert_eq!(env["ok"], true);
        assert_eq!(env["data"]["a"], 1_i64);
        assert_eq!(env["metadata"]["n"], 2_i64);
        assert!(env.get("error").is_none());
    }

    #[test]
    fn envelope_err_has_expected_shape() {
        let err = DuckAnythingError::PathValidation("nope".to_string());
        let result = envelope_err(&err);
        let env = envelope(&result);
        assert_eq!(env["ok"], false);
        assert!(env["error"].as_str().unwrap().contains("invalid path"));
        assert!(env.get("data").is_none());
        assert!(env.get("metadata").is_none());
    }

    #[test]
    fn cell_to_json_maps_all_variants() {
        let cell = Cell::Struct(vec![
            ("id".to_string(), Cell::Int(1)),
            ("big".to_string(), Cell::Int(1 << 53)),
            ("pi".to_string(), Cell::Float(3.5)),
            (
                "tags".to_string(),
                Cell::List(vec![Cell::Text("x".to_string())]),
            ),
            ("blob".to_string(), Cell::Blob(vec![0x0f, 0xab])),
            ("none".to_string(), Cell::Null),
        ]);
        let v = cell_to_json(&cell);
        assert_eq!(v["id"], 1_i64);
        assert_eq!(v["big"], "9007199254740992"); // |n| >= 2^53 → string
        assert_eq!(v["pi"], "3.5"); // float → string
        assert_eq!(v["tags"][0], "x");
        assert_eq!(v["blob"], "0fab");
        assert!(v["none"].is_null());
    }

    #[tokio::test]
    async fn load_file_and_run_sql_happy_path() {
        let dir = tempdir().unwrap();
        let csv = dir.path().join("data.csv");
        fs::write(&csv, "a,b\n1,2\n3,4\n").unwrap();
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());

        // load_file: mounts the CSV and reports view info + column metadata.
        let load = LoadFileTool {
            file: csv.to_string_lossy().into_owned(),
            alias: None,
        };
        let result = load.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "load_file failed: {env}");
        assert_eq!(env["data"]["view_name"], "data");
        assert_eq!(env["data"]["format"], "csv");
        assert_eq!(env["data"]["file_path"], csv.to_string_lossy().as_ref());
        let cols = env["metadata"]["columns"].as_array().unwrap();
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[0]["name"], "a");
        assert_eq!(cols[0]["type"], "BIGINT");
        assert_eq!(cols[1]["name"], "b");

        // run_sql: returns rows as a JSON array plus query metadata.
        let query = RunSqlTool {
            sql: "SELECT * FROM data".to_string(),
            max_rows: None,
            timeout_secs: None,
        };
        let result = query.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "run_sql failed: {env}");
        let data = env["data"].as_array().unwrap();
        assert_eq!(data.len(), 2);
        assert_eq!(data[0]["a"], 1_i64);
        assert_eq!(data[1]["b"], 4_i64);
        assert_eq!(env["metadata"]["columns"][0], "a");
        assert_eq!(env["metadata"]["returned_rows"], 2_i64);
        assert_eq!(env["metadata"]["truncated"], false);
        assert!(env["metadata"]["elapsed_ms"].is_number());
        assert!(env["metadata"].get("total_rows").is_none());
    }

    #[tokio::test]
    async fn load_file_sqlite_mounts_all_tables() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("shop.sqlite");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE users (id INTEGER, name TEXT);
                 INSERT INTO users VALUES (1, 'alice');
                 CREATE TABLE orders (id INTEGER, total REAL);
                 INSERT INTO orders VALUES (10, 9.5);",
            )
            .unwrap();
        }
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());

        let load = LoadFileTool {
            file: path.to_string_lossy().into_owned(),
            alias: None,
        };
        let result = load.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "load_file failed: {env}");
        assert_eq!(env["data"]["view_name"], "shop");
        assert_eq!(env["data"]["format"], "sqlite");
        let views = env["data"]["views"].as_array().unwrap();
        assert_eq!(
            views,
            &vec![
                serde_json::json!("shop_orders"),
                serde_json::json!("shop_users")
            ]
        );
        // Column metadata comes from the primary (first) view.
        let cols = env["metadata"]["columns"].as_array().unwrap();
        assert_eq!(cols[0]["name"], "id");

        // Query a materialized view through run_sql.
        let query = RunSqlTool {
            sql: "SELECT name FROM shop_users".to_string(),
            max_rows: None,
            timeout_secs: None,
        };
        let result = query.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "run_sql failed: {env}");
        assert_eq!(env["data"][0]["name"], "alice");

        // list_files reports the full view list.
        let list = ListFilesTool {
            path: None,
            limit: None,
        }
        .call_tool(&engine)
        .await;
        let env = envelope(&list);
        assert_eq!(env["ok"], true, "list_files failed: {env}");
        let entry = &env["data"].as_array().unwrap()[0];
        assert_eq!(entry["format"], "sqlite");
        assert_eq!(entry["views"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn run_sql_respects_max_rows_and_reports_truncation() {
        let dir = tempdir().unwrap();
        let csv = dir.path().join("data.csv");
        fs::write(&csv, "a,b\n1,2\n3,4\n").unwrap();
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());

        let load = LoadFileTool {
            file: csv.to_string_lossy().into_owned(),
            alias: None,
        };
        let result = load.call_tool(&engine).await;
        assert_eq!(envelope(&result)["ok"], true);

        let query = RunSqlTool {
            sql: "SELECT * FROM data".to_string(),
            max_rows: Some(1),
            timeout_secs: None,
        };
        let result = query.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "run_sql failed: {env}");
        assert_eq!(env["data"].as_array().unwrap().len(), 1);
        assert_eq!(env["metadata"]["truncated"], true);
        assert_eq!(env["metadata"]["returned_rows"], 1_i64);
        assert_eq!(env["metadata"]["total_rows"], 2_i64);
    }

    #[tokio::test]
    async fn run_sql_timeout_returns_actionable_error() {
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        // A recursive CTE that will not finish within 1s (no table needed).
        let query = RunSqlTool {
            sql: "WITH RECURSIVE t(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM t WHERE x < 100000000) SELECT count(*) FROM t".to_string(),
            max_rows: None,
            timeout_secs: Some(1),
        };
        let result = query.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], false, "expected timeout failure, got: {env}");
        let err = env["error"].as_str().unwrap();
        assert!(err.contains("timed out after 1s"), "error: {err}");
        assert!(err.contains("approx_count_distinct"), "error: {err}");
    }

    #[tokio::test]
    async fn run_sql_timeout_secs_clamped_to_max() {
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        // A huge timeout is silently clamped to MAX_TOOL_TIMEOUT_SECS; a fast
        // query still succeeds (no panic, no hang).
        let query = RunSqlTool {
            sql: "SELECT 1".to_string(),
            max_rows: None,
            timeout_secs: Some(5000),
        };
        let result = query.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "run_sql failed: {env}");
        assert_eq!(env["data"][0]["1"], 1_i64);
    }

    #[tokio::test]
    async fn list_files_remote_rejects_local_path() {
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        let list = ListFilesTool {
            path: Some("/tmp/some/dir/".to_string()),
            limit: None,
        }
        .call_tool(&engine)
        .await;
        let env = envelope(&list);
        assert_eq!(env["ok"], false, "local path must be rejected: {env}");
        assert!(env["error"].as_str().unwrap().contains("not a remote path"));
    }

    #[tokio::test]
    async fn list_files_remote_parses_optional_limit() {
        let _engine = Arc::new(Engine::new(&Config::default()).unwrap());
        let tool: DuckTools = DuckTools::try_from(call_params(
            "list_files",
            serde_json::json!({ "path": "s3://bucket/data/", "limit": 5 }),
        ))
        .expect("list_files arguments should parse");
        let DuckTools::ListFilesTool(tool) = tool else {
            panic!("expected the list_files variant");
        };
        assert_eq!(tool.path.as_deref(), Some("s3://bucket/data/"));
        assert_eq!(tool.limit, Some(5));
    }

    #[tokio::test]
    async fn run_sql_zero_timeout_uses_default() {
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        // timeout_secs = 0 is treated as "use the server default" (not an
        // immediate timeout), so a fast query succeeds.
        let query = RunSqlTool {
            sql: "SELECT 1".to_string(),
            max_rows: None,
            timeout_secs: Some(0),
        };
        let result = query.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "run_sql failed: {env}");
    }

    // -----------------------------------------------------------------------
    // export_data
    // -----------------------------------------------------------------------

    use rust_mcp_sdk::schema::{CallToolRequestParams, RequestMetaObject};

    /// Builds a `tools/call` params object from a JSON argument object.
    fn call_params(name: &str, args: serde_json::Value) -> CallToolRequestParams {
        let arguments = match args {
            serde_json::Value::Object(map) => map,
            other => panic!("arguments must be a JSON object, got {other}"),
        };
        let mut params = CallToolRequestParams::new(name.to_string(), RequestMetaObject::default());
        params.arguments = Some(arguments);
        params
    }

    /// Parses params into a tool and invokes it, returning the JSON envelope.
    async fn call_export(engine: &Arc<Engine>, args: serde_json::Value) -> serde_json::Value {
        let tool: DuckTools = DuckTools::try_from(call_params("export_data", args))
            .expect("export_data arguments should parse");
        let DuckTools::ExportDataTool(tool) = tool else {
            panic!("expected the export_data variant");
        };
        envelope(&tool.call_tool(engine).await)
    }

    /// Mounts `data.csv` (a,b / 1,2 / 3,4) and points exports at a fresh dir.
    fn export_setup() -> (tempfile::TempDir, tempfile::TempDir, Arc<Engine>) {
        let data_dir = tempdir().unwrap();
        let csv = data_dir.path().join("data.csv");
        fs::write(&csv, "a,b\n1,2\n3,4\n").unwrap();
        let export_dir = tempdir().unwrap();
        let config = Config {
            export_dir: Some(export_dir.path().to_path_buf()),
            ..Default::default()
        };
        let engine = Arc::new(Engine::new(&config).unwrap());
        engine.mount_file(&csv, None).unwrap();
        (data_dir, export_dir, engine)
    }

    #[test]
    fn try_from_happy() {
        let params = call_params(
            "export_data",
            serde_json::json!({
                "sql": "SELECT * FROM data",
                "target": "/tmp/out.parquet",
                "format": "Parquet",
                "overwrite": true,
                "table_name": "sales",
                "max_rows": 5,
                "timeout_secs": 10,
            }),
        );
        let tool = DuckTools::try_from(params).expect("arguments should parse");
        match tool {
            DuckTools::ExportDataTool(t) => {
                assert_eq!(t.sql, "SELECT * FROM data");
                assert_eq!(t.target, "/tmp/out.parquet");
                assert_eq!(t.format.unwrap().0, ExportFormat::Parquet);
                assert_eq!(t.overwrite, Some(true));
                assert_eq!(t.table_name.as_deref(), Some("sales"));
                assert_eq!(t.max_rows, Some(5));
                assert_eq!(t.timeout_secs, Some(10));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        // Optional parameters default to None (format then inferred from target).
        let params = call_params(
            "export_data",
            serde_json::json!({"sql": "SELECT 1", "target": "/tmp/out.csv"}),
        );
        let DuckTools::ExportDataTool(t) = DuckTools::try_from(params).unwrap() else {
            panic!("expected the export_data variant");
        };
        assert_eq!(t.format, None);
        assert_eq!(t.overwrite, None);
        assert_eq!(t.table_name, None);
        assert_eq!(t.max_rows, None);
        assert_eq!(t.timeout_secs, None);
    }

    #[test]
    fn try_from_missing_sql() {
        let params = call_params("export_data", serde_json::json!({"target": "/tmp/out.csv"}));
        let err = DuckTools::try_from(params).unwrap_err();
        assert!(err.to_string().contains("sql"), "error: {err}");
    }

    #[test]
    fn try_from_missing_target() {
        let params = call_params("export_data", serde_json::json!({"sql": "SELECT 1"}));
        let err = DuckTools::try_from(params).unwrap_err();
        assert!(err.to_string().contains("target"), "error: {err}");
    }

    #[test]
    fn try_from_unknown_format() {
        let params = call_params(
            "export_data",
            serde_json::json!({
                "sql": "SELECT 1",
                "target": "/tmp/out.bin",
                "format": "xlsx",
            }),
        );
        let err = DuckTools::try_from(params).unwrap_err().to_string();
        for format in ["csv", "json", "parquet", "duckdb", "markdown"] {
            assert!(
                err.contains(format),
                "error '{err}' should mention {format}"
            );
        }
    }

    #[tokio::test]
    async fn try_from_uninferrable_extension() {
        let (_data_dir, export_dir, engine) = export_setup();
        let target = export_dir.path().join("out.bin");
        let env = call_export(
            &engine,
            serde_json::json!({
                "sql": "SELECT * FROM data",
                "target": target.to_string_lossy(),
            }),
        )
        .await;
        assert_eq!(env["ok"], false, "expected inference failure, got: {env}");
        let err = env["error"].as_str().unwrap();
        assert!(err.contains("format"), "error: {err}");
        assert!(err.contains("csv"), "error: {err}");
        assert!(!target.exists(), "no file should be written");
    }

    #[tokio::test]
    async fn tool_export_csv_success() {
        let (_data_dir, export_dir, engine) = export_setup();
        let target = export_dir.path().join("out.csv");
        let env = call_export(
            &engine,
            serde_json::json!({
                "sql": "SELECT * FROM data ORDER BY a",
                "target": target.to_string_lossy(),
            }),
        )
        .await;
        assert_eq!(env["ok"], true, "export failed: {env}");
        assert_eq!(env["data"]["rows_exported"], 2_i64);
        assert!(env["data"]["bytes_written"].as_u64().unwrap() > 0);
        assert_eq!(env["data"]["format"], "csv");
        assert_eq!(env["data"]["path"], target.to_string_lossy().as_ref());

        let contents = fs::read_to_string(&target).unwrap();
        assert_eq!(contents, "a,b\n1,2\n3,4\n");
    }

    #[tokio::test]
    async fn tool_export_duckdb_with_table_name() {
        let (_data_dir, export_dir, engine) = export_setup();
        let target = export_dir.path().join("out.duckdb");
        let env = call_export(
            &engine,
            serde_json::json!({
                "sql": "SELECT * FROM data",
                "target": target.to_string_lossy(),
                "format": "duckdb",
                "table_name": "sales",
            }),
        )
        .await;
        assert_eq!(env["ok"], true, "duckdb export failed: {env}");
        assert_eq!(env["data"]["format"], "duckdb");
        assert_eq!(env["data"]["rows_exported"], 2_i64);
        assert!(target.is_file(), "duckdb file should exist");
    }

    #[tokio::test]
    async fn tool_export_engine_error_passthrough() {
        let (_data_dir, export_dir, engine) = export_setup();
        let target = export_dir.path().join("out.csv");
        let env = call_export(
            &engine,
            serde_json::json!({
                "sql": "INSERT INTO data VALUES (5, 6)",
                "target": target.to_string_lossy(),
            }),
        )
        .await;
        assert_eq!(env["ok"], false, "expected read-only failure, got: {env}");
        let err = env["error"].as_str().unwrap();
        assert!(err.contains("read-only"), "error: {err}");
        assert!(!target.exists(), "failed export must not create the target");
    }

    #[tokio::test]
    async fn tool_export_overwrite_flag() {
        let (_data_dir, export_dir, engine) = export_setup();
        let target = export_dir.path().join("out.csv");
        let args = serde_json::json!({
            "sql": "SELECT * FROM data",
            "target": target.to_string_lossy(),
        });

        let env = call_export(&engine, args.clone()).await;
        assert_eq!(env["ok"], true, "first export failed: {env}");

        // No overwrite: the existing target is protected.
        let env = call_export(&engine, args.clone()).await;
        assert_eq!(env["ok"], false, "second export should fail: {env}");
        let err = env["error"].as_str().unwrap();
        assert!(err.contains("already exists"), "error: {err}");

        // overwrite=true replaces it.
        let env = call_export(
            &engine,
            serde_json::json!({
                "sql": "SELECT * FROM data",
                "target": target.to_string_lossy(),
                "overwrite": true,
            }),
        )
        .await;
        assert_eq!(env["ok"], true, "overwrite export failed: {env}");
        assert!(target.is_file());
    }

    #[test]
    fn tools_list_includes_export_data() {
        let tools = DuckTools::tools();
        let tool = tools
            .iter()
            .find(|t| t.name == "export_data")
            .expect("tools/list should include export_data");

        let description = tool.description.as_deref().unwrap_or_default();
        for format in ["csv", "json", "parquet", "duckdb", "markdown"] {
            assert!(
                description.contains(format),
                "description should mention {format}: {description}"
            );
        }
        assert!(
            description.contains("overwrite"),
            "description: {description}"
        );
        assert!(
            description.contains("DUCKANYTHING_EXPORT_DIR"),
            "description: {description}"
        );

        let extra = tool
            .input_schema
            .extra
            .as_ref()
            .expect("input schema should carry properties");
        let properties = extra["properties"].as_object().unwrap();
        for property in [
            "sql",
            "target",
            "format",
            "overwrite",
            "table_name",
            "max_rows",
            "timeout_secs",
        ] {
            assert!(
                properties.contains_key(property),
                "schema should declare '{property}'"
            );
        }
        let format_enum = properties["format"]["enum"].as_array().unwrap();
        assert!(format_enum.contains(&serde_json::json!("csv")));

        let required = extra["required"].as_array().unwrap();
        assert!(required.contains(&serde_json::json!("sql")));
        assert!(required.contains(&serde_json::json!("target")));
        assert!(!required.contains(&serde_json::json!("format")));
    }
}
