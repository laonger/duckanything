# AGENTS.md

## What this is

`duckanything`: Rust CLI + MCP server that mounts local CSV/JSON/Parquet/SQLite files as read-only DuckDB views and runs SQL against them. One binary, five subcommands: `serve` (MCP over stdio/HTTP), `query`, `describe`, `export`.

## Commands

```sh
cargo build
cargo test            # unit tests, fast, no external services needed
cargo run -- query <file> "SELECT ..."          # run one SQL query
cargo run -- describe <file>                    # print schema
cargo run -- export <file> "<sql>" <target> [--format csv|json|parquet|duckdb|markdown] [--overwrite] [--table-name NAME] [--max-rows N] [--timeout SECS]
cargo run -- serve                              # MCP stdio server
```

- Query output format: `--format json|table|markdown|csv` (default `table`).
- Export format is inferred from the target extension when `--format` is omitted (`.db` → duckdb, `.md`/`.markdown` → markdown). Targets are confined to `DUCKANYTHING_EXPORT_DIR` (unset → auto-created `<temp>/duckanything/`).
- The view name is the file stem: `/tmp/sales.csv` → `FROM sales` (not `FROM sales.csv`).
- SQLite files (`.sqlite`, `.sqlite3`, `.db`) default to lazy mounting: every user table becomes a `<stem>_<table>` view over DuckDB's `sqlite_scan` table function (extension loaded with `LOAD sqlite_scanner`, falling back to `INSTALL` + `LOAD`, and to in-memory materialization when unavailable, e.g. `DUCKANYTHING_ALLOW_DIR` lockdown; `MountInfo.lazy_fallback` reports the fallback). In materialized mode the table is loaded via `rusqlite` using `SQLITE_OPEN_READ_ONLY`, so source files are never modified. `<stem>_<table>` views (`/tmp/shop.sqlite` with table `items` → `FROM shop_items`); the alias (if given) replaces the stem as the prefix. Table names are sanitized to `[a-z0-9_]` (lowercased, other chars → `_`, leading digit gets a `t_` prefix) and collisions get `_2`, `_3`… suffixes. `duckanything_list_datasets` returns each mount's `views` list with per-view column names/types (plus the source file path and format), and `metadata.s3_connections` lists registered S3 connections (`id`, `alias`, `endpoint`; no credentials). `duckanything_list_files` lists a remote glob (`s3://bucket/prefix/`) or buckets: `path = "s3://"` lists the default endpoint's buckets, `path = "s3://<alias>"` (an S3 connection alias or id from `metadata.s3_connections`) lists that connection's buckets, and `path = "s3://<alias>/<bucket>/<prefix>"` lists objects via that connection.
- Unsupported extensions are rejected with a clear error listing supported formats.

### Environment quirk (this machine)

`CARGO_TARGET_DIR` is set, so build artifacts land in `$CARGO_TARGET_DIR/debug/` (here: `/Users/laonger/.cargo/temp/debug/duckanything`), **not** `./target`. Don't be confused when `target/` doesn't exist after a successful build.

## MCP layer gotchas (rust-mcp-sdk 2.0)

Hard-earned findings from tracing the SDK source — these are not obvious from our code:

- **Protocol `2026_07_28` removed `initialize` and made `_meta` mandatory on every request.** The SDK's schema crate defaults to the `latest` (2026-07-28) protocol, where `InitializeRequest` no longer exists (replaced by `server/discover`). Additionally, every request (including `tools/call`) requires `params._meta` with prefixed keys `io.modelcontextprotocol/clientCapabilities` and `io.modelcontextprotocol/protocolVersion`. Any request failing these checks falls through the untagged serde enum to `Custom` and gets `-32601 "No handler is implemented for custom requests."` — the server *looks* broken but isn't. Options: implement `handle_custom_request` on the handler for legacy clients, or enable an older schema feature (`2025_06_18` etc.) on `rust-mcp-schema`.
- **Logging goes to stderr, never stdout.** stdout is the JSON-RPC channel in serve mode. `tracing_subscriber::fmt()` defaults to stdout — `crates/core/src/logging.rs` must keep the explicit `.with_writer(std::io::stderr)`. Level is controlled by `DUCKANYTHING_LOG` (default `warn`, silent by default).
- SDK dependency is pinned with `default-features = false, features = ["server", "stdio", "macros"]` on purpose — defaults pull in `auth` (reqwest/jsonwebtoken) and HTTP transports we don't need. (Note: rust-mcp-axum's own dependency on the SDK re-enables `auth`/`sse`/`streamable-http` transitively, so those features are present in the unified build anyway.)
- **rust-mcp-axum 2.0 `AxumServerOptions` defaults to `sse_support=true`**: the turnkey `create_axum_server(server_details, handler.to_mcp_server_handler(), AxumServerOptions { host, port, ..Default::default() })` exposes **both** `/mcp` (Streamable HTTP) and `/sse` (SSE) at once — no extra feature flag needed. `host`/`port` have no defaults in the struct (must be set explicitly); `health_endpoint` defaults to `None` (disabled). `start()` returns `SdkResult<()>` (`McpSdkError`), map errors the same way as the stdio path (`DuckAnythingError::Io(std::io::Error::other(e.to_string()))`). **However, the turnkey path exposes no middleware hook (AxumServerOptions has no middleware field), so our HTTP mode uses the BYO-server assembly instead** (`rust_mcp_axum::mcp_routes` + `rust_mcp_sdk::mcp_http::McpHttpHandler::new` + hand-built `McpAppState`) — see `crates/mcp/src/server.rs::run_http_server`.
- **SDK enforces SEP-2243 headers on every Streamable HTTP POST** (`Mcp-Method` must equal the body's `method`; `tools/call`/`prompts/get` also need `Mcp-Name` = `params.name`, `resources/read` needs `Mcp-Name` = `params.uri`; missing/mismatch → HTTP 400 `-32020`). We compensate with a custom middleware (`crates/mcp/src/http_compat.rs` `MethodHeaderInjector`) that parses the body and injects the missing headers before the SDK's validation runs — header-less clients (curl) work, while explicit headers still get validated. **The same middleware also fixes the Accept gate: curl always sends `Accept: */*`, which the SDK rejects with `-32015 "Client must accept both application/json and text/event-stream"` — the middleware checks the Accept value (not just presence) and merges the required types into any insufficient value.** `McpAppState.enable_json_response = true` makes `POST /mcp` answer with plain JSON instead of an SSE stream (Streamable HTTP allows both). Note the SDK `auth` feature is enabled transitively via rust-mcp-axum's dependency, so `McpHttpHandler::new` is the 3-arg `(auth, middlewares, health_handler)` version. The SSE endpoint (`/sse`) emits the standard `event: endpoint` / `data: /messages?sessionId=...` handshake.
- **SDK fails JSON-RPC notifications on Streamable HTTP (fixed in middleware)**: a notification (request with `method` but no `id`, e.g. `notifications/initialized` from the official TS SDK) must be answered with HTTP 202, but the SDK's single-shot response path treats the empty server response as EOF and fails with 422 `-32000 "End of the transport stream reached"`. Our `MethodHeaderInjector` middleware short-circuits notifications (`is_jsonrpc_notification`: has `method`, no `id` key) and returns 202 before the SDK sees them — safe because our handlers are stateless per-request and ignore notifications. Requests with an `id` are forwarded unchanged.
- `ServerHandler` impls require `#[async_trait]` (hence the `async-trait` dep).
- Tool handlers return `CallToolResult`; `handle_call_tool_request` must wrap them in `ServerResult::CallToolResult(...)` (compile error otherwise).

## Export implementation gotchas

- **`Statement::execute` returns 0 for `COPY`.** The affected-row count from `execute` is meaningless for csv/json/parquet exports; we run the COPY statement via `query_row` and read the `Count` column from the COPY result to get `rows_exported` (`crates/core/src/engine.rs::execute_copy`).
- The markdown channel has no COPY: it reuses `run_query_inner` to materialize the full result, then truncates to `max_rows` (default `Config::max_rows` = 100) itself before rendering a GFM table.
- `export_query` has three channels: `COPY (...) TO` (csv with HEADER, json as ARRAY, parquet), `ATTACH` + `CREATE OR REPLACE TABLE` for duckdb (`table_name` defaults to `data`, validated as an identifier), and the markdown renderer. `ExportFormat` / `ExportOptions` / `ExportResult` live in `crates/core/src/export.rs`; path policy in `crates/core/src/security.rs::validate_export_path` (`DUCKANYTHING_EXPORT_DIR`, explicit dirs must exist, `overwrite` gate, never replaces a mounted source, parent dir must exist).
- Every failure after the export is launched (timeout, SQL error, worker panic) removes the partially written target.

## Layout

- `crates/cli/src/main.rs` — clap entrypoint dispatching subcommands (`query`, `describe`, `export`, `serve`).
- `crates/core/src/` — DuckDB engine, errors, output formatting, security config, export types, SQLite table extraction (`sqlite.rs`, read-only `rusqlite` reader for table enumeration and column-type inference; `engine.rs` mounts SQLite lazily via `sqlite_scan` views and falls back to in-memory materialization when the extension is unavailable). `engine.rs::export_query` implements the three export channels (COPY / ATTACH-CTAS / markdown); `export.rs` holds `ExportFormat` (parsing + extension inference), `ExportOptions`, `ExportResult`; `security.rs::validate_export_path` enforces the export-directory whitelist and overwrite rules. `datasources.rs` reads/writes `data_sources.toml` (`MountRecord`, `S3Section`, `restore_mounts`, `build_engine`). Engine is sync; mount/query/export don't need tokio.
- Standalone `serve` (stdio and HTTP) builds its engine from `data_sources.toml` via `engine_from_base` → `build_engine` + `restore_mounts`, so persisted mounts and S3 connections are available; the GUI embedded server shares the live GUI engine through `EngineSlot` instead.
- `crates/mcp/src/` — MCP server assembly (`server.rs`), HTTP compatibility middleware (`http_compat.rs`) and tool enum (`tools.rs`; the four MCP tools are `duckanything_list_datasets`, `duckanything_describe`, `duckanything_run_sql`, `duckanything_list_files` — export stays on the CLI `export` subcommand). Tools convert from `CallToolRequestParams` via `TryFrom` and call into the shared `Engine`.
- `crates/gui/src/` — gpui desktop app (`main.rs` UI, `sources.rs` mount management, `agent_config.rs` language/agent config, `locales/` i18n tables).
- `crates/agent/src/` — agent panel implementation.
- Tests use `tempfile` for fixtures; MCP handler tests exercise the engine boundary, not the stdio wire.
