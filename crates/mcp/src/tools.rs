//! Wave 4 Lane A: MCP tool definitions and dispatch.
//!
//! Four tools are exposed to MCP clients — `duckanything_list_datasets`,
//! `duckanything_describe`, `duckanything_run_sql` and
//! `duckanything_list_files` — all backed by the synchronous [`Engine`]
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

use std::sync::Arc;

use rust_mcp_sdk::macros::{JsonSchema, mcp_tool};
use rust_mcp_sdk::schema::{CallToolResult, TextContent};
use rust_mcp_sdk::tool_box;

use duckanything_core::engine::{Engine, FileFormat, S3Connection};
use duckanything_core::error::DuckAnythingError;
use duckanything_core::format::{Cell, Format, format_result};

/// Default row limit for `duckanything_run_sql` when the caller does not pass `max_rows`.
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

/// Lists datasets currently available for querying (mounted views), including
/// each view's column names and types.
#[mcp_tool(
    name = "duckanything_list_datasets",
    description = "Lists datasets currently available for querying (mounted views). Each entry has the mount's view names, source file path, format, and column names/types. metadata.s3_connections lists the registered S3 connections (id, alias, endpoint; credentials omitted). Use the returned view names with duckanything_run_sql. S3/MinIO buckets and objects are browsed with duckanything_list_files, not listed here unless mounted.",
    title = "DuckAnything List Datasets",
    idempotent_hint = true,
    destructive_hint = false,
    open_world_hint = false,
    read_only_hint = true
)]
#[derive(Debug, ::serde::Deserialize, ::serde::Serialize, JsonSchema)]
pub struct ListDatasetsTool {}

impl ListDatasetsTool {
    pub async fn call_tool(&self, engine: &Arc<Engine>) -> CallToolResult {
        let engine = Arc::clone(engine);
        tokio::task::spawn_blocking(move || {
            tracing::debug!(tool = "duckanything_list_datasets", "call_tool");
            let mounts = engine.list_views();
            let data = mounts
                .iter()
                .map(|m| {
                    let views = m
                        .views
                        .iter()
                        .map(|view| {
                            let columns = match engine.describe_view(view) {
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
                                Err(err) => {
                                    tracing::warn!(
                                        tool = "duckanything_list_datasets",
                                        view = %view,
                                        error = %err,
                                        "describe_view failed while listing datasets"
                                    );
                                    Vec::new()
                                }
                            };
                            serde_json::json!({
                                "name": view,
                                "columns": columns,
                            })
                        })
                        .collect::<Vec<_>>();
                    serde_json::json!({
                        "view_name": m.view_name,
                        "file_path": m.file_path.to_string_lossy(),
                        "format": format_str(&m.format),
                        "views": views,
                    })
                })
                .collect::<Vec<_>>();
            let s3_connections = engine
                .s3_connections()
                .iter()
                .map(|conn| {
                    serde_json::json!({
                        "id": conn.id,
                        "alias": conn.alias,
                        "endpoint": conn.config.endpoint,
                    })
                })
                .collect::<Vec<_>>();
            let metadata = serde_json::json!({
                "count": data.len(),
                "s3_connections": s3_connections,
            });
            envelope_ok(serde_json::Value::Array(data), metadata)
        })
        .await
        .unwrap_or_else(|join_err| envelope_err_msg(format!("tool execution panicked: {join_err}")))
    }
}

/// Describes a mounted view: column names, DuckDB types, and sample values.
#[mcp_tool(
    name = "duckanything_describe",
    description = "Describes a mounted view (a view name from duckanything_list_datasets): column names, DuckDB types, and up to three sample values per column. Works only on mounted views; for S3/MinIO files not mounted, find paths with duckanything_list_files and inspect them with duckanything_run_sql (e.g. SELECT * FROM read_parquet('s3://bucket/key') LIMIT 0 or read_csv_auto('s3://bucket/key') LIMIT 0). All S3/MinIO access goes through these MCP tools with server-side credentials — do not write Python or S3 SDK code to connect to MinIO.",
    title = "DuckAnything Describe",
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
            tracing::debug!(tool = "duckanything_describe", view = %view, "call_tool");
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
                    tracing::warn!(tool = "duckanything_describe", error = %err, "call_tool failed");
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
    name = "duckanything_run_sql",
    description = "Runs a read-only SQL query (SELECT/WITH/FROM) in DuckDB against mounted views and S3/MinIO objects. S3 data is queried directly with DuckDB table functions on s3:// paths, e.g. SELECT * FROM read_parquet('s3://bucket/prefix/*.parquet'), read_csv_auto('s3://bucket/file.csv'), read_json_auto('s3://bucket/file.json'), or glob('s3://bucket/*.csv'). Use duckanything_list_files to discover s3:// paths (s3://<alias>/<bucket>/<prefix>) and duckanything_list_datasets for mounted view names. The server holds the S3 credentials and applies them automatically — do not write Python, S3 SDK code, or shell commands to access MinIO/S3. One SQL statement per call.",
    title = "DuckAnything Run SQL",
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
                tool = "duckanything_run_sql",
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
                    tracing::warn!(tool = "duckanything_run_sql", error = %err, "call_tool failed");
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
                .unwrap_or(serde_json::Value::String(formatted));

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

/// Lists object paths matching a remote (S3/MinIO) glob pattern, or lists
/// the buckets on the endpoint when `path` is `s3://` / `s3://<alias>`.
/// Does not mount or query files.
#[mcp_tool(
    name = "duckanything_list_files",
    description = "Lists object paths matching a glob pattern in a remote S3/MinIO bucket via DuckDB httpfs. Pass path \"s3://\" to list the buckets on the default endpoint, or \"s3://<alias>\" (an S3 connection alias or id from duckanything_list_datasets metadata.s3_connections) to list that connection's buckets; \"s3://<alias>/<bucket>/<prefix>\" lists objects in that bucket via the alias's connection. Returned s3:// paths can be queried directly with duckanything_run_sql (read_parquet / read_csv_auto / read_json_auto) — no Python or S3 SDK code is needed. Does not mount or query files; use duckanything_list_datasets to see datasets already mounted.",
    title = "DuckAnything List Files",
    idempotent_hint = true,
    destructive_hint = false,
    open_world_hint = false,
    read_only_hint = true
)]
#[derive(Debug, ::serde::Deserialize, ::serde::Serialize, JsonSchema)]
pub struct ListDatasourceFilesTool {
    /// Remote glob pattern (`s3://bucket/prefix/` or with `*`/`**`
    /// wildcards). Lists matching object paths in the S3/MinIO bucket via
    /// DuckDB httpfs; a trailing `/` lists the prefix's immediate children.
    /// `s3://` lists the buckets on the default endpoint; `s3://<alias>`
    /// lists the buckets on that connection; `s3://<alias>/<bucket>/<prefix>`
    /// lists objects in `<bucket>` using that connection.
    path: String,
    /// Maximum number of paths to return for a remote listing (default 1000).
    limit: Option<u32>,
}

/// Rewrites an `s3://<alias>/...` pattern into the real `s3://<bucket>/...`
/// pattern plus the connection id it selects. Returns
/// `(target_pattern, connection_id, bucket_listing)`:
/// - `s3://` → bucket listing on the default config;
/// - `s3://<alias>` (alias or id of a registered connection) → bucket
///   listing on that connection;
/// - `s3://<alias>/<bucket>/<prefix>` → object listing of
///   `s3://<bucket>/<prefix>` via that connection;
/// - anything else → unchanged, no explicit connection.
fn resolve_s3_alias_path(
    pattern: &str,
    connections: &[S3Connection],
) -> (String, Option<String>, bool) {
    let trimmed = pattern.trim();
    let Some(after) = trimmed.strip_prefix("s3://") else {
        return (pattern.to_string(), None, false);
    };
    let (seg, rest) = match after.find('/') {
        Some(i) => (&after[..i], &after[i + 1..]),
        None => (after, ""),
    };
    if seg.is_empty() {
        return (pattern.to_string(), None, true);
    }
    let Some(conn) = connections
        .iter()
        .find(|c| c.id == seg || c.alias.as_deref() == Some(seg))
    else {
        return (pattern.to_string(), None, false);
    };
    if rest.is_empty() {
        (pattern.to_string(), Some(conn.id.clone()), true)
    } else {
        (format!("s3://{rest}"), Some(conn.id.clone()), false)
    }
}

impl ListDatasourceFilesTool {
    pub async fn call_tool(&self, engine: &Arc<Engine>) -> CallToolResult {
        let pattern = self.path.clone();
        let limit = self.limit.unwrap_or(1000) as usize;
        let engine = Arc::clone(engine);
        tokio::task::spawn_blocking(move || {
            tracing::debug!(tool = "duckanything_list_files", pattern = %pattern, "call_tool");
            let (target, connection, is_bucket_listing) =
                resolve_s3_alias_path(&pattern, &engine.s3_connections());
            let result = if is_bucket_listing {
                match connection.as_deref() {
                    Some(conn) => engine.list_s3_buckets_for(conn),
                    None => engine.list_s3_buckets(),
                }
                .map(|mut buckets| {
                    if buckets.len() > limit {
                        buckets.truncate(limit);
                    }
                    buckets
                })
            } else {
                match connection.as_deref() {
                    Some(conn) => engine.list_remote_files_for(conn, &target, limit),
                    None => engine.list_remote_files(&target, limit),
                }
            };
            match result {
                Ok(paths) => {
                    let mut metadata = serde_json::json!({
                        "count": paths.len(),
                        "truncated": paths.len() >= limit,
                    });
                    if let Some(conn) = connection {
                        metadata["connection"] = serde_json::Value::String(conn);
                    }
                    let data = if is_bucket_listing {
                        serde_json::json!({ "path": pattern, "buckets": paths })
                    } else {
                        serde_json::json!({ "path": pattern, "files": paths })
                    };
                    envelope_ok(data, metadata)
                }
                Err(err) => {
                    tracing::warn!(tool = "duckanything_list_files", error = %err, "call_tool failed");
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
        ListDatasetsTool,
        DescribeTool,
        RunSqlTool,
        ListDatasourceFilesTool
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
    use duckanything_core::s3::S3Config;
    use duckanything_core::security::Config;
    use rust_mcp_sdk::schema::{CallToolRequestParams, RequestMetaObject};
    use std::fs;
    use tempfile::tempdir;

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
    async fn duckanything_list_datasets_reports_csv_columns_and_run_sql_works() {
        let dir = tempdir().unwrap();
        let csv = dir.path().join("data.csv");
        fs::write(&csv, "a,b\n1,2\n3,4\n").unwrap();
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        engine.mount_file(&csv, None).unwrap();

        // duckanything_list_datasets: reports the mounted CSV with per-view column info.
        let result = ListDatasetsTool {}.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "duckanything_list_datasets failed: {env}");
        assert_eq!(env["metadata"]["count"], 1_i64);
        let entry = &env["data"].as_array().unwrap()[0];
        assert_eq!(entry["view_name"], "data");
        assert_eq!(entry["format"], "csv");
        assert_eq!(entry["file_path"], csv.to_string_lossy().as_ref());
        let views = entry["views"].as_array().unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0]["name"], "data");
        let cols = views[0]["columns"].as_array().unwrap();
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[0]["name"], "a");
        assert_eq!(cols[0]["type"], "BIGINT");
        assert_eq!(cols[1]["name"], "b");
        assert_eq!(cols[1]["type"], "BIGINT");

        // duckanything_run_sql: returns rows as a JSON array plus query metadata.
        let query = RunSqlTool {
            sql: "SELECT * FROM data".to_string(),
            max_rows: None,
            timeout_secs: None,
        };
        let result = query.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "duckanything_run_sql failed: {env}");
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
    async fn duckanything_list_datasets_reports_registered_s3_connections_without_credentials() {
        use duckanything_core::s3::S3Config;

        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        engine
            .register_s3_connection_with_alias(
                "minio",
                Some("本地 MinIO"),
                S3Config {
                    endpoint: Some("http://127.0.0.1:9000".into()),
                    access_key_id: Some("key".into()),
                    secret_access_key: Some("topsecret".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let result = ListDatasetsTool {}.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "duckanything_list_datasets failed: {env}");
        assert_eq!(env["metadata"]["count"], 0_i64);
        let conns = env["metadata"]["s3_connections"].as_array().unwrap();
        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0]["id"], "minio");
        assert_eq!(conns[0]["alias"], "本地 MinIO");
        assert_eq!(conns[0]["endpoint"], "http://127.0.0.1:9000");
        assert!(conns[0].get("access_key_id").is_none());
        assert!(!conns[0].to_string().contains("topsecret"));
    }

    #[tokio::test]
    async fn duckanything_list_datasets_reports_sqlite_views_with_columns() {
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
        engine.mount_file(&path, None).unwrap();

        let result = ListDatasetsTool {}.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "duckanything_list_datasets failed: {env}");
        assert_eq!(env["metadata"]["count"], 1_i64);
        let entry = &env["data"].as_array().unwrap()[0];
        assert_eq!(entry["view_name"], "shop");
        assert_eq!(entry["format"], "sqlite");
        let views = entry["views"].as_array().unwrap();
        assert_eq!(views.len(), 2, "expected two SQLite views: {views:?}");

        let orders = views
            .iter()
            .find(|v| v["name"] == "shop_orders")
            .expect("shop_orders view present");
        let order_cols = orders["columns"].as_array().unwrap();
        assert_eq!(order_cols.len(), 2);
        assert_eq!(order_cols[0]["name"], "id");
        assert_eq!(order_cols[1]["name"], "total");

        let users = views
            .iter()
            .find(|v| v["name"] == "shop_users")
            .expect("shop_users view present");
        let user_cols = users["columns"].as_array().unwrap();
        assert_eq!(user_cols.len(), 2);
        assert_eq!(user_cols[0]["name"], "id");
        assert_eq!(user_cols[1]["name"], "name");
        assert_eq!(user_cols[1]["type"], "VARCHAR");

        // Query a materialized view through duckanything_run_sql.
        let query = RunSqlTool {
            sql: "SELECT name FROM shop_users".to_string(),
            max_rows: None,
            timeout_secs: None,
        };
        let result = query.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "duckanything_run_sql failed: {env}");
        assert_eq!(env["data"][0]["name"], "alice");
    }

    #[tokio::test]
    async fn duckanything_run_sql_respects_max_rows_and_reports_truncation() {
        let dir = tempdir().unwrap();
        let csv = dir.path().join("data.csv");
        fs::write(&csv, "a,b\n1,2\n3,4\n").unwrap();
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        engine.mount_file(&csv, None).unwrap();

        let query = RunSqlTool {
            sql: "SELECT * FROM data".to_string(),
            max_rows: Some(1),
            timeout_secs: None,
        };
        let result = query.call_tool(&engine).await;
        let env = envelope(&result);
        assert_eq!(env["ok"], true, "duckanything_run_sql failed: {env}");
        assert_eq!(env["data"].as_array().unwrap().len(), 1);
        assert_eq!(env["metadata"]["truncated"], true);
        assert_eq!(env["metadata"]["returned_rows"], 1_i64);
        assert_eq!(env["metadata"]["total_rows"], 2_i64);
    }

    #[tokio::test]
    async fn duckanything_run_sql_timeout_returns_actionable_error() {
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
    async fn duckanything_run_sql_timeout_secs_clamped_to_max() {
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
        assert_eq!(env["ok"], true, "duckanything_run_sql failed: {env}");
        assert_eq!(env["data"][0]["1"], 1_i64);
    }

    #[tokio::test]
    async fn duckanything_list_files_rejects_local_path() {
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        let list = ListDatasourceFilesTool {
            path: "/tmp/some/dir/".to_string(),
            limit: None,
        }
        .call_tool(&engine)
        .await;
        let env = envelope(&list);
        assert_eq!(env["ok"], false, "local path must be rejected: {env}");
        assert!(env["error"].as_str().unwrap().contains("not a remote path"));
    }

    #[tokio::test]
    async fn duckanything_list_files_s3_root_without_s3_config_errors() {
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        let result = ListDatasourceFilesTool {
            path: "s3:///".to_string(),
            limit: None,
        }
        .call_tool(&engine)
        .await;
        let env = envelope(&result);
        assert_eq!(env["ok"], false, "unconfigured S3 must fail: {env}");
        assert!(env["error"].as_str().unwrap().contains("S3"));
    }

    #[tokio::test]
    async fn duckanything_list_files_alias_bucket_listing_uses_named_connection() {
        let engine = Arc::new(Engine::new(&Config::default()).unwrap());
        engine
            .register_s3_connection_with_alias("minio", Some("本地"), S3Config::default())
            .unwrap();
        let result = ListDatasourceFilesTool {
            path: "s3://本地".to_string(),
            limit: None,
        }
        .call_tool(&engine)
        .await;
        let env = envelope(&result);
        // The alias resolved to the registered connection (which has no
        // endpoint), so the failure is the missing-endpoint config error
        // rather than an unknown connection / network attempt.
        assert_eq!(env["ok"], false, "unconfigured endpoint must fail: {env}");
        assert!(
            env["error"].as_str().unwrap().contains("未配置 S3"),
            "alias should select the connection: {env}"
        );
    }

    #[test]
    fn resolve_s3_alias_path_rewrites_alias_prefixes() {
        let conn = |id: &str, alias: Option<&str>| S3Connection {
            id: id.to_string(),
            alias: alias.map(str::to_string),
            config: S3Config::default(),
        };
        let conns = vec![conn("minio", Some("本地")), conn("prod", None)];
        let resolve = |p: &str| resolve_s3_alias_path(p, &conns);

        assert_eq!(resolve("s3://"), ("s3://".into(), None, true));
        assert_eq!(resolve("s3:///"), ("s3:///".into(), None, true));
        assert_eq!(
            resolve("s3://本地"),
            ("s3://本地".into(), Some("minio".into()), true)
        );
        assert_eq!(
            resolve("s3://本地/"),
            ("s3://本地/".into(), Some("minio".into()), true)
        );
        assert_eq!(
            resolve("s3://prod/sales/2026/"),
            ("s3://sales/2026/".into(), Some("prod".into()), false)
        );
        assert_eq!(
            resolve("s3://prod/sales/*.parquet"),
            ("s3://sales/*.parquet".into(), Some("prod".into()), false)
        );
        assert_eq!(
            resolve("s3://other-bucket/data/"),
            ("s3://other-bucket/data/".into(), None, false)
        );
        assert_eq!(
            resolve("http://host/file"),
            ("http://host/file".into(), None, false)
        );
    }

    #[tokio::test]
    async fn duckanything_list_files_parses_optional_limit() {
        let tool: DuckTools = DuckTools::try_from(call_params(
            "duckanything_list_files",
            serde_json::json!({ "path": "s3://bucket/data/", "limit": 5 }),
        ))
        .expect("duckanything_list_files arguments should parse");
        let DuckTools::ListDatasourceFilesTool(tool) = tool else {
            panic!("expected the ListDatasourceFilesTool variant");
        };
        assert_eq!(tool.path, "s3://bucket/data/");
        assert_eq!(tool.limit, Some(5));
    }

    #[test]
    fn duckanything_list_files_missing_path_is_rejected() {
        let err = DuckTools::try_from(call_params(
            "duckanything_list_files",
            serde_json::json!({}),
        ))
        .unwrap_err();
        assert!(err.to_string().contains("path"), "error: {err}");
    }

    #[tokio::test]
    async fn duckanything_run_sql_zero_timeout_uses_default() {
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
        assert_eq!(env["ok"], true, "duckanything_run_sql failed: {env}");
    }

    // -----------------------------------------------------------------------
    // tools/list
    // -----------------------------------------------------------------------

    #[test]
    fn tools_list_exposes_the_four_tools_only() {
        let tools = DuckTools::tools();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        for expected in [
            "duckanything_list_datasets",
            "duckanything_describe",
            "duckanything_run_sql",
            "duckanything_list_files",
        ] {
            assert!(
                names.contains(&expected),
                "tools/list should include {expected}: {names:?}"
            );
        }
        assert!(!names.contains(&"load_file"), "names: {names:?}");
        assert!(!names.contains(&"export_data"), "names: {names:?}");
        assert_eq!(names.len(), 4, "names: {names:?}");

        let list_files = tools
            .iter()
            .find(|t| t.name == "duckanything_list_files")
            .expect("duckanything_list_files tool present");
        let extra = list_files
            .input_schema
            .extra
            .as_ref()
            .expect("input schema should carry properties");
        let required = extra["required"].as_array().unwrap();
        assert!(required.contains(&serde_json::json!("path")));
    }
}
