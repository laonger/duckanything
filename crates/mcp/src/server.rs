//! MCP server assembly (Wave 4 Lane B): stdio transport + DuckTools.
//!
//! The HTTP assembly accepts an [`EngineSlot`] instead of a bare `Arc<Engine>`
//! so the GUI can embed the server in-process and swap the engine underneath
//! it (S3 connection changes rebuild the engine) without restarting the server.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use rust_mcp_sdk::mcp_server::{McpServerOptions, ServerHandler, ServerRuntime, server_runtime};
use rust_mcp_sdk::schema::{
    CallToolRequestParams, CustomRequest, GenericResult, Implementation, ListToolsResult,
    ListToolsResultCacheScope, PaginatedRequestParams, RpcError, ServerCapabilities,
    ServerCapabilitiesTools, ServerResult, schema_utils::CallToolError,
};
use rust_mcp_sdk::{
    McpServer, RequestContext, ServerDetails, StdioTransport, ToMcpServerHandler, TransportOptions,
};

use crate::tools::DuckTools;
use duckanything_core::datasources::{
    DataSourcesConfig, build_engine, config_base, restore_mounts,
};
use duckanything_core::engine::Engine;
use duckanything_core::error::DuckAnythingError;
use duckanything_core::security::Config;

/// A swappable handle to the engine backing MCP tool calls.
///
/// Clones share the same slot: the owner (GUI) calls [`EngineSlot::set`] when
/// it rebuilds the engine, and every subsequent tool call picks up the new
/// instance. Reads snapshot the current `Arc<Engine>`, so a swap mid-request
/// is safe (the request keeps its snapshot).
#[derive(Clone)]
pub struct EngineSlot(Arc<RwLock<Arc<Engine>>>);

impl EngineSlot {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self(Arc::new(RwLock::new(engine)))
    }

    /// Snapshot of the current engine.
    pub fn get(&self) -> Arc<Engine> {
        Arc::clone(&self.0.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Replaces the engine; future tool calls use the new instance.
    pub fn set(&self, engine: Arc<Engine>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = engine;
    }
}

/// Handler bridging MCP requests to the engine behind an [`EngineSlot`].
pub struct DuckServerHandler {
    engine: EngineSlot,
}

impl DuckServerHandler {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self {
            engine: EngineSlot::new(engine),
        }
    }

    /// Handler bound to a caller-owned slot (GUI in-process server).
    pub fn new_with_slot(engine: EngineSlot) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl ServerHandler for DuckServerHandler {
    async fn handle_list_tools_request(
        &self,
        _params: Option<PaginatedRequestParams>,
        _context: &RequestContext,
        _runtime: Arc<dyn McpServer>,
    ) -> Result<ListToolsResult, RpcError> {
        Ok(ListToolsResult {
            cache_scope: ListToolsResultCacheScope::Private,
            result_type: "complete".to_string(),
            ttl_ms: 0,
            meta: None,
            next_cursor: None,
            tools: DuckTools::tools(),
        })
    }

    async fn handle_call_tool_request(
        &self,
        params: CallToolRequestParams,
        _context: &RequestContext,
        _runtime: Arc<dyn McpServer>,
    ) -> Result<ServerResult, CallToolError> {
        let tool: DuckTools = DuckTools::try_from(params).map_err(CallToolError::new)?;
        let engine = self.engine.get();
        let result = match tool {
            DuckTools::ListDatasetsTool(t) => t.call_tool(&engine).await,
            DuckTools::DescribeTool(t) => t.call_tool(&engine).await,
            DuckTools::RunSqlTool(t) => t.call_tool(&engine).await,
            DuckTools::ListDatasourceFilesTool(t) => t.call_tool(&engine).await,
        };
        Ok(ServerResult::CallToolResult(result))
    }

    /// Fallback for methods that don't exist in the 2026-07-28 schema (they
    /// deserialize as `CustomRequest`). The important case is a legacy
    /// client's `initialize`: the 2026 protocol replaced it with
    /// `server/discover`, so without this handler the SDK answers -32601 and
    /// the client never completes its handshake. We answer with a
    /// legacy-shaped InitializeResult echoing the client's requested
    /// protocol version; the injected `params._meta` (see
    /// `http_compat::MethodHeaderInjector`) gets the request past the
    /// SEP-2575 gate first. Everything else falls through to
    /// method-not-found.
    async fn handle_custom_request(
        &self,
        request: CustomRequest,
        _context: &RequestContext,
        _runtime: Arc<dyn McpServer>,
    ) -> Result<GenericResult, RpcError> {
        match request.method.as_str() {
            "initialize" => Ok(legacy_initialize_result(&request)),
            "ping" => Ok(GenericResult {
                meta: None,
                result_type: "complete".to_string(),
                extra: None,
            }),
            method => Err(RpcError::method_not_found()
                .with_message(format!("No handler is implemented for '{method}'."))),
        }
    }
}

/// Server-level instructions shared by the legacy `initialize` result and
/// `ServerDetails::instructions`.
fn server_instructions() -> &'static str {
    "Mount local CSV/JSON/Parquet files as DuckDB views, then run read-only SQL.\n\
     Views use the file stem as the name (e.g. /tmp/sales.csv → FROM sales).\n\
     Queries have a wall-clock timeout (default 30s); pass timeout_secs on duckanything_run_sql for heavier scans.\n\
     Columns are typed (BIGINT/VARCHAR/TIMESTAMP/...): use duckanything_describe first to check types before functions like date_diff (needs TIMESTAMP/DATE, not BIGINT).\n\
     count(DISTINCT ...) over high-cardinality columns on large files is slow; prefer approx_count_distinct.\n\
     S3/MinIO data is accessed through the same tools: duckanything_list_files discovers s3:// paths (s3://<alias>/<bucket>/<prefix>), then duckanything_run_sql queries them with read_parquet / read_csv_auto / read_json_auto. The server holds the S3 credentials; never write Python, S3 SDK code, or shell commands to connect to MinIO."
}

/// Build a legacy (pre-2026) `initialize` result: protocol version echoed
/// from the client's request, tools-only capabilities and our server info.
/// Serialized via `GenericResult`'s flattened `extra` map, so the JSON-RPC
/// response body is exactly the legacy shape (`protocolVersion`,
/// `capabilities`, `serverInfo`, `instructions`) plus a harmless
/// `resultType: "complete"` marker.
fn legacy_initialize_result(request: &CustomRequest) -> GenericResult {
    let requested_version = request
        .params
        .as_ref()
        .and_then(|p| p.get("protocolVersion"))
        .and_then(|v| v.as_str())
        .unwrap_or("2025-06-18")
        .to_string();
    let extra: serde_json::Map<String, serde_json::Value> = serde_json::json!({
        "protocolVersion": requested_version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "duckanything",
            "version": env!("CARGO_PKG_VERSION"),
            "title": "DuckAnything",
        },
        "instructions": server_instructions(),
    })
    .as_object()
    .expect("literal json object")
    .clone();
    GenericResult {
        meta: None,
        result_type: "complete".to_string(),
        extra: Some(extra),
    }
}

/// Server identity, capabilities and instructions shared by stdio and HTTP transports.
fn build_server_details() -> ServerDetails {
    ServerDetails {
        server_info: Implementation {
            name: "duckanything".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            title: Some("DuckAnything".into()),
            description: Some("Query local data files (CSV/JSON/Parquet) with DuckDB".into()),
            icons: vec![],
            website_url: None,
        },
        capabilities: ServerCapabilities {
            tools: Some(ServerCapabilitiesTools { list_changed: None }),
            ..Default::default()
        },
        meta: None,
        instructions: Some(server_instructions().into()),
    }
}

/// Builds the standalone server's engine, restoring persisted mounts and S3
/// connections from `data_sources.toml`. A missing/unreadable config falls
/// back to defaults; individual mount failures are logged and skipped (the
/// records stay in the file).
fn engine_from_config(config: &Config) -> Result<Arc<Engine>, DuckAnythingError> {
    engine_from_base(config, &config_base())
}

/// Testable core of [`engine_from_config`] with an injected config base.
fn engine_from_base(
    config: &Config,
    base: &std::path::Path,
) -> Result<Arc<Engine>, DuckAnythingError> {
    let cfg = match DataSourcesConfig::load_from(base) {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::warn!("failed to load data_sources.toml: {e}");
            DataSourcesConfig::default()
        }
    };
    let engine = build_engine(config, &cfg)?;
    for outcome in restore_mounts(&engine, &cfg) {
        if let Some(error) = outcome.error {
            tracing::warn!(path = %outcome.record.path, "failed to restore mount: {error}");
        }
    }
    Ok(Arc::new(engine))
}

/// Build and run the MCP server over stdio until the client disconnects.
pub async fn run_server(config: &Config) -> Result<(), DuckAnythingError> {
    let engine = engine_from_config(config)?;
    let handler = DuckServerHandler::new(engine);

    let transport = StdioTransport::new(TransportOptions::default())
        .map_err(|e| DuckAnythingError::Io(std::io::Error::other(e.to_string())))?;

    let server: Arc<ServerRuntime> = server_runtime::create_server(McpServerOptions {
        server_details: build_server_details(),
        transport,
        handler: handler.to_mcp_server_handler(),
        message_observer: None,
    });

    server
        .start()
        .await
        .map_err(|e| DuckAnythingError::Io(std::io::Error::other(e.to_string())))?;
    Ok(())
}

/// Build and run the MCP server over HTTP: Streamable HTTP at `/mcp` and SSE at `/sse`.
///
/// Convenience wrapper that creates an engine from `data_sources.toml`
/// (standalone `serve` binary). The GUI embeds the server with
/// [`run_http_server_with_engine`] instead.
pub async fn run_http_server(
    config: &Config,
    host: &str,
    port: u16,
) -> Result<(), DuckAnythingError> {
    let engine = engine_from_config(config)?;
    let slot = EngineSlot::new(engine);
    // Never fires: the standalone server runs until the process exits.
    let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    run_http_server_with_engine(slot, host, port, shutdown_rx).await
}

/// Build and run the MCP HTTP server bound to a caller-owned [`EngineSlot`].
///
/// `shutdown_rx` flipped to `true` triggers axum's graceful shutdown; the GUI
/// uses this to stop the in-process server from its own thread.
///
/// Uses the SDK's BYO-server assembly (`mcp_routes` + `McpHttpHandler`) instead
/// of the turnkey `create_axum_server`, because the turnkey path exposes no
/// middleware hook — we need one to auto-fill the SEP-2243 headers
/// ([`crate::http_compat::MethodHeaderInjector`]). `enable_json_response`
/// makes `POST /mcp` answer with plain JSON instead of an SSE stream.
pub async fn run_http_server_with_engine(
    engine: EngineSlot,
    host: &str,
    port: u16,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<(), DuckAnythingError> {
    use rust_mcp_sdk::TransportOptions;
    use rust_mcp_sdk::id_generator::{FastIdGenerator, UuidGenerator};
    use rust_mcp_sdk::mcp_http::{
        DEFAULT_MAX_LISTEN_STREAMS, DnsRebindingOptions, McpAppState, McpHttpHandler, Middleware,
        resolve_dns_middleware,
    };
    use std::time::Duration;

    let handler = DuckServerHandler::new_with_slot(engine);

    tracing::info!(
        "MCP HTTP server listening on http://{host}:{port} (Streamable HTTP: http://{host}:{port}/mcp, SSE: http://{host}:{port}/sse)"
    );

    let state: Arc<McpAppState> = Arc::new(McpAppState {
        id_generator: Arc::new(UuidGenerator {}),
        stream_id_gen: Arc::new(FastIdGenerator::new(Some("s_"))),
        server_details: Arc::new(build_server_details()),
        handler: handler.to_mcp_server_handler(),
        ping_interval: Duration::from_secs(12),
        transport_options: Arc::new(TransportOptions::default()),
        enable_json_response: true,
        message_observer: None,
        extensions: Arc::new(tokio::sync::RwLock::new(None)),
        active_listen_streams: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        max_listen_streams: DEFAULT_MAX_LISTEN_STREAMS,
    });

    // DNS rebinding protection (same as the turnkey path), then our header injector.
    let mut middlewares: Vec<Arc<dyn Middleware>> = vec![];
    if let Some(dns) = resolve_dns_middleware(&mut DnsRebindingOptions::default(), host, port) {
        middlewares.push(Arc::new(dns));
    }
    middlewares.push(Arc::new(crate::http_compat::MethodHeaderInjector));

    // No auth provider. The SDK `auth` feature is enabled transitively via
    // rust-mcp-axum's dependency, so the 3-arg `new` is the one that exists.
    let http_handler = McpHttpHandler::new(None, middlewares, None);

    let mount = rust_mcp_axum::McpMountOptions {
        streamable_http_endpoint: "/mcp".into(),
        sse_endpoint: "/sse".into(),
        sse_messages_endpoint: "/messages".into(),
        health_endpoint: Some("/health".into()),
        ..Default::default()
    };

    let app = rust_mcp_axum::mcp_routes(state, &mount, http_handler);

    let listener = tokio::net::TcpListener::bind((host, port))
        .await
        .map_err(|e| DuckAnythingError::Io(std::io::Error::other(e.to_string())))?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            // Resolves when the GUI flips the watch channel to `true`.
            let _ = shutdown_rx.changed().await;
        })
        .await
        .map_err(|e| DuckAnythingError::Io(std::io::Error::other(e.to_string())))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckanything_core::format::Format;

    /// Standalone `serve` restores persisted mounts and S3 connections.
    #[tokio::test]
    async fn engine_from_base_restores_mounts_and_s3_connections() {
        use duckanything_core::datasources::{MountRecord, S3Section};

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("config");
        let csv = dir.path().join("sales.csv");
        std::fs::write(&csv, "id,amount\n1,10\n").unwrap();

        let cfg = DataSourcesConfig {
            mounts: vec![MountRecord {
                path: csv.to_string_lossy().into_owned(),
                alias: Some("sales_alias".to_string()),
                s3: None,
                lazy_load: true,
            }],
            s3_connections: vec![S3Section {
                id: Some("conn1".to_string()),
                alias: Some("local".to_string()),
                endpoint: Some("http://127.0.0.1:9000".to_string()),
                access_key_id: Some("k".to_string()),
                secret_access_key: Some("s".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        cfg.save_to(&base).unwrap();

        let engine = engine_from_base(&Config::default(), &base).unwrap();
        let views = engine.list_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].view_name, "sales_alias");
        let conns = engine.s3_connections();
        assert_eq!(conns.len(), 1);
        assert_eq!(conns[0].id, "conn1");
        assert_eq!(conns[0].alias.as_deref(), Some("local"));
    }

    /// End-to-end smoke (MCP boundary excluded): mount CSV -> run_query -> json.
    #[tokio::test]
    async fn mount_query_json_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("sales.csv");
        std::fs::write(&csv, "region,amount\neast,10\nwest,20\n").unwrap();

        let config = Config::default();
        let engine = Arc::new(Engine::new(&config).unwrap());
        let mount = engine.mount_file(&csv, None).unwrap();
        assert_eq!(mount.view_name, "sales");

        let result = engine
            .run_query("SELECT region, amount FROM sales ORDER BY amount")
            .unwrap();
        assert_eq!(
            result.columns,
            vec!["region".to_string(), "amount".to_string()]
        );
        let mut result = result;
        let json =
            duckanything_core::format::format_result(&mut result, Format::Json, 100).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["region"], "east");
        assert_eq!(parsed[1]["amount"], 20);
    }

    /// Smoke test: the HTTP server actually binds and listens on the given port.
    #[tokio::test]
    async fn http_server_binds_and_listens() {
        let port = 18923u16;
        let task = tokio::spawn(async move {
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let engine = Arc::new(Engine::new(&Config::default()).expect("engine"));
            let _ =
                run_http_server_with_engine(EngineSlot::new(engine), "127.0.0.1", port, rx).await;
        });

        // Give the server a moment to bind the listener.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let connected = std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
        task.abort();

        assert!(connected, "HTTP server should be listening on port {port}");
    }

    /// Regression: a client that omits the SEP-2243 `Mcp-Method` header still
    /// gets a valid JSON response — the server injects the header from the body.
    /// (Port 18924: distinct from the bind test's 18923 so the two tests can
    /// run concurrently without fighting over the listener.)
    ///
    /// Multi-thread flavor: the test blocks on `std::net::TcpStream` reads, and
    /// on a current-thread runtime that would starve the spawned server task.
    #[tokio::test(flavor = "multi_thread")]
    async fn http_server_accepts_requests_without_mcp_method_header() {
        use std::io::{Read, Write};

        let port = 18924u16;
        let task = tokio::spawn(async move {
            let (_tx, rx) = tokio::sync::watch::channel(false);
            let engine = Arc::new(Engine::new(&Config::default()).expect("engine"));
            let _ =
                run_http_server_with_engine(EngineSlot::new(engine), "127.0.0.1", port, rx).await;
        });

        // Wait until the listener is up (poll up to ~5s).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut stream = loop {
            match std::net::TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => break s,
                Err(_) if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(e) => panic!("server never became reachable on port {port}: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();

        // Raw HTTP/1.1 POST without any Mcp-Method / Mcp-Name header.
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/clientCapabilities":{},"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#;
        let request = format!(
            "POST /mcp HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             \r\n\
             {body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).unwrap();

        // Read until EOF (Connection: close) or the 2s read timeout, whichever first.
        let mut response = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => response.extend_from_slice(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(e) => panic!("error reading HTTP response: {e}"),
            }
        }
        let response = String::from_utf8_lossy(&response);

        task.abort();

        assert!(
            response.contains("200 OK"),
            "expected 200 OK, got: {response}"
        );
        assert!(
            response.contains("duckanything_list_datasets"),
            "expected duckanything_list_datasets tool in response, got: {response}"
        );
        assert!(
            !response.contains("load_file"),
            "load_file should no longer be exposed, got: {response}"
        );
        assert!(
            !response.contains("export_data"),
            "export_data should no longer be exposed, got: {response}"
        );
        assert!(
            response.contains("duckanything_run_sql"),
            "expected duckanything_run_sql tool in response, got: {response}"
        );
    }
}
