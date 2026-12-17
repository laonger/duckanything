//! HTTP compatibility middleware: auto-fill SEP-2243 headers and SEP-2575
//! `params._meta` from the JSON-RPC body.
//!
//! The SDK's Streamable HTTP handler requires every JSON-RPC request to carry
//! `Mcp-Method` (and `Mcp-Name` for object-addressing methods) plus a
//! `params._meta` object with `io.modelcontextprotocol/protocolVersion` and
//! `io.modelcontextprotocol/clientCapabilities`. Plain clients (curl, minimal
//! SDKs, legacy 2025-06-18 clients) often omit these. This middleware parses
//! the request body and injects the missing pieces *before* the SDK's
//! validation runs, so lenient clients work while strict clients keep their
//! own values (and the SDK's mismatch checks still apply to them).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use rust_mcp_sdk::mcp_http::http::{HeaderName, HeaderValue, Request, Response, StatusCode};
use rust_mcp_sdk::mcp_http::{
    GenericBody, McpAppState, McpHttpError, McpHttpResult, Middleware, MiddlewareNext,
};
use rust_mcp_sdk::schema::ProtocolVersion;

const PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";

/// Injects `Mcp-Method` / `Mcp-Name` headers and `params._meta` derived from
/// the JSON-RPC body when the client did not send them. Headers already
/// present are left untouched (the SDK's own validation then applies to them
/// as usual).
///
/// When `_meta` had to be injected, a client-sent `MCP-Protocol-Version`
/// header is rewritten to match — otherwise the SDK's header/`_meta`
/// agreement check (-32020) would reject exactly the lenient clients this
/// middleware exists to serve.
///
/// Body rewriting leaks the modified JSON (`Request<&str>` borrows the
/// original buffer, so an owned replacement must outlive the request). It
/// only happens for requests that actually lacked `_meta`; strict clients
/// pass through without allocating.
#[derive(Debug, Default, Clone)]
pub struct MethodHeaderInjector;

#[async_trait]
impl Middleware for MethodHeaderInjector {
    async fn handle<'req>(
        &self,
        mut req: Request<&'req str>,
        state: Arc<McpAppState>,
        next: MiddlewareNext<'req>,
    ) -> McpHttpResult<Response<GenericBody>> {
        // A JSON-RPC notification (no `id`) gets no response from the server,
        // but the SDK's single-shot response path treats the resulting EOF as
        // an error (422 "End of the transport stream reached."). The
        // Streamable HTTP spec requires 202 Accepted for notifications, so
        // short-circuit here before the SDK sees them. Our handlers are
        // stateless per-request and ignore client notifications, so dropping
        // them is safe.
        if is_jsonrpc_notification(req.body()) {
            tracing::debug!("answering JSON-RPC notification with 202 Accepted");
            return Ok(Response::builder()
                .status(StatusCode::ACCEPTED)
                .body(GenericBody::default())
                .map_err(|err| McpHttpError::HttpError(err.to_string()))?);
        }

        // Streamable HTTP requires `Accept: application/json, text/event-stream`.
        // Inject when missing — and also when present but insufficient (curl
        // always sends `Accept: */*`), merging our types into the existing value.
        let accept = req.headers().get("accept").and_then(|v| v.to_str().ok());
        let accept_ok = accept.is_some_and(|v| {
            let types: Vec<&str> = v.split(',').map(|t| t.trim()).collect();
            types.iter().any(|t| t.starts_with("application/json"))
                && types.iter().any(|t| t.starts_with("text/event-stream"))
        });
        if !accept_ok {
            let merged = match accept {
                Some(existing) => format!("{existing}, application/json, text/event-stream"),
                None => "application/json, text/event-stream".to_string(),
            };
            if let Ok(value) = HeaderValue::from_str(&merged) {
                req.headers_mut()
                    .insert(HeaderName::from_static("accept"), value);
                tracing::debug!("injected Accept header for SEP-2243 compliance");
            }
        }

        if let Some((method, name)) = sep2243_headers_from_body(req.body()) {
            let headers = req.headers_mut();
            // HeaderMap lookups are case-insensitive, so this also matches an
            // explicit `Mcp-Method` / `Mcp-Name` sent by a strict client.
            if !headers.contains_key("mcp-method") {
                if let Ok(value) = HeaderValue::from_str(&method) {
                    headers.insert(HeaderName::from_static("mcp-method"), value);
                    tracing::debug!("injected missing Mcp-Method header: {method}");
                }
            }
            if let Some(name) = name {
                if !headers.contains_key("mcp-name") {
                    if let Ok(value) = HeaderValue::from_str(&name) {
                        headers.insert(HeaderName::from_static("mcp-name"), value);
                        tracing::debug!("injected missing Mcp-Name header: {name}");
                    }
                }
            }
        }

        if let Some(rewritten) = inject_meta(req.body()) {
            let latest = ProtocolVersion::latest().to_string();
            let headers = req.headers_mut();
            if let Ok(value) = HeaderValue::from_str(&latest) {
                // Force agreement with the injected `_meta` so the SDK's
                // version-mismatch check passes for legacy clients.
                headers.insert(HeaderName::from_static("mcp-protocol-version"), value);
            }
            // `&'static str` coerces to the shorter `&'req str` (covariance).
            let leaked: &'static str = Box::leak(rewritten.into_boxed_str());
            let (parts, _old) = req.into_parts();
            req = Request::from_parts(parts, leaked);
            tracing::debug!("injected missing params._meta into request body");
        }

        next(req, state).await
    }
}

/// True when the body is a JSON-RPC *notification*: an object with a
/// `method` field but no `id`. Notifications must be answered with HTTP 202
/// (the server sends no response), which the SDK's single-shot path fails to
/// do. Non-JSON or malformed bodies return `false` and fall through to the
/// SDK's own parse-error handling.
fn is_jsonrpc_notification(body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .is_some_and(|v| {
            v.as_object()
                .is_some_and(|o| o.contains_key("method") && !o.contains_key("id"))
        })
}

/// Parse the JSON-RPC body and return the SEP-2243 header values as
/// `(method, name)`, where `name` is `Some` only for methods that address a
/// specific object (`tools/call` / `prompts/get` → `params.name`,
/// `resources/read` → `params.uri`).
///
/// Returns `None` for bodies that are not valid JSON or carry no `method`
/// field — such requests pass through untouched.
fn sep2243_headers_from_body(body: &str) -> Option<(String, Option<String>)> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let method = value.get("method")?.as_str()?.to_string();
    let name = match method.as_str() {
        "tools/call" | "prompts/get" => value
            .pointer("/params/name")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        "resources/read" => value
            .pointer("/params/uri")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        _ => None,
    };
    Some((method, name))
}

/// Returns the body with `params._meta` filled in, or `None` when no rewrite
/// is needed: invalid JSON, notifications (no `id` — the SDK's gate passes
/// them through anyway), or a request whose `_meta` already carries both
/// required keys.
fn inject_meta(body: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(body).ok()?;
    if value.get("method").and_then(|m| m.as_str()).is_none() {
        return None;
    }
    if value.get("id").is_none() {
        return None; // notification; the SEP-2575 gate ignores these
    }
    let obj = value.as_object_mut()?;
    let params = obj
        .entry("params")
        .or_insert_with(|| json!({}))
        .as_object_mut()?;
    let meta = params
        .entry("_meta")
        .or_insert_with(|| json!({}))
        .as_object_mut()?;
    let mut changed = false;
    if meta
        .get(PROTOCOL_VERSION_KEY)
        .and_then(|v| v.as_str())
        .is_none()
    {
        meta.insert(
            PROTOCOL_VERSION_KEY.to_string(),
            json!(ProtocolVersion::latest().to_string()),
        );
        changed = true;
    }
    if !meta.contains_key(CLIENT_CAPABILITIES_KEY) {
        meta.insert(CLIENT_CAPABILITIES_KEY.to_string(), json!({}));
        changed = true;
    }
    if !changed {
        return None;
    }
    serde_json::to_string(&value).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_method_and_name_for_tools_call() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"load_file","arguments":{}}}"#;
        let (method, name) = sep2243_headers_from_body(body).unwrap();
        assert_eq!(method, "tools/call");
        assert_eq!(name.as_deref(), Some("load_file"));
    }

    #[test]
    fn extracts_uri_for_resources_read() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"file:///tmp/a.csv"}}"#;
        let (method, name) = sep2243_headers_from_body(body).unwrap();
        assert_eq!(method, "resources/read");
        assert_eq!(name.as_deref(), Some("file:///tmp/a.csv"));
    }

    #[test]
    fn no_name_for_plain_methods() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let (method, name) = sep2243_headers_from_body(body).unwrap();
        assert_eq!(method, "tools/list");
        assert!(name.is_none());
    }

    #[test]
    fn invalid_json_or_missing_method_passes_through() {
        assert!(sep2243_headers_from_body("not json").is_none());
        assert!(sep2243_headers_from_body(r#"{"jsonrpc":"2.0","id":1}"#).is_none());
        assert!(sep2243_headers_from_body(r#"{"method":42}"#).is_none());
    }

    #[test]
    fn detects_jsonrpc_notifications() {
        assert!(is_jsonrpc_notification(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        ));
        assert!(is_jsonrpc_notification(
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#
        ));
        // Requests (with `id`) and malformed bodies are not notifications.
        assert!(!is_jsonrpc_notification(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#
        ));
        assert!(!is_jsonrpc_notification(
            r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#
        ));
        assert!(!is_jsonrpc_notification("not json"));
        assert!(!is_jsonrpc_notification(r#"{"id":1}"#));
    }

    #[tokio::test]
    async fn middleware_answers_notification_with_202() {
        let state = test_app_state();
        let req = Request::builder()
            .body(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .unwrap();
        let next: MiddlewareNext<'_> = Box::new(|_req, _state| {
            Box::pin(async { unreachable!("notification must be short-circuited, not forwarded") })
        });
        let response = MethodHeaderInjector.handle(req, state, next).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn middleware_forwards_requests_with_id() {
        let state = test_app_state();
        let req = Request::builder()
            .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .unwrap();
        let next: MiddlewareNext<'_> = Box::new(|req, _state| {
            Box::pin(async move {
                // The request must reach the next layer untouched in shape.
                assert!(
                    serde_json::from_str::<serde_json::Value>(req.body())
                        .unwrap()
                        .get("id")
                        .is_some()
                );
                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .body(GenericBody::default())
                    .unwrap())
            })
        });
        let response = MethodHeaderInjector.handle(req, state, next).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn injects_meta_into_request_without_params() {
        let out = inject_meta(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let meta = &v["params"]["_meta"];
        assert_eq!(
            meta[PROTOCOL_VERSION_KEY],
            ProtocolVersion::latest().to_string()
        );
        assert!(meta[CLIENT_CAPABILITIES_KEY].is_object());
    }

    #[test]
    fn injects_meta_preserving_existing_params() {
        let body = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"run_sql","arguments":{}}}"#;
        let out = inject_meta(body).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["params"]["name"], "run_sql");
        assert!(v["params"]["_meta"][PROTOCOL_VERSION_KEY].is_string());
        assert_eq!(v["id"], 7);
    }

    #[test]
    fn fills_only_missing_meta_keys() {
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{"_meta":{{"{PROTOCOL_VERSION_KEY}":"2026-07-28"}}}}}}"#
        );
        let out = inject_meta(&body).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let meta = &v["params"]["_meta"];
        assert_eq!(meta[PROTOCOL_VERSION_KEY], "2026-07-28");
        assert!(meta[CLIENT_CAPABILITIES_KEY].is_object());
    }

    #[test]
    fn complete_meta_needs_no_rewrite() {
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{"_meta":{{"{PROTOCOL_VERSION_KEY}":"2026-07-28","{CLIENT_CAPABILITIES_KEY}":{{}}}}}}}}"#
        );
        assert!(inject_meta(&body).is_none());
    }

    #[test]
    fn notifications_and_garbage_are_untouched() {
        assert!(inject_meta(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        assert!(inject_meta("not json").is_none());
        assert!(inject_meta(r#"{"jsonrpc":"2.0","id":1}"#).is_none());
    }

    /// The middleware must propagate modified headers to `next` — the SDK's
    /// Accept gate reads the request it receives from the chain.
    #[tokio::test]
    async fn injects_accept_header_when_missing() {
        use rust_mcp_sdk::mcp_http::http::Method;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let req = Request::builder()
            .method(Method::POST)
            .header("content-type", "application/json")
            .body(body)
            .unwrap();

        let seen = Arc::new(AtomicUsize::new(0));
        let seen_next = Arc::clone(&seen);
        let next: MiddlewareNext<'_> = Box::new(move |req, _state| {
            Box::pin(async move {
                let accept = req.headers().get("accept").map(|v| v.to_str().unwrap());
                assert_eq!(accept, Some("application/json, text/event-stream"));
                seen_next.store(1, Ordering::SeqCst);
                Ok(Response::builder()
                    .status(200)
                    .body(GenericBody::default())
                    .unwrap())
            })
        });

        let state: Arc<McpAppState> = test_app_state();
        let res = MethodHeaderInjector.handle(req, state, next).await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    /// curl always sends `Accept: */*` — the middleware must merge the
    /// required types into the existing header instead of skipping it.
    #[tokio::test]
    async fn merges_insufficient_accept_header() {
        use rust_mcp_sdk::mcp_http::http::Method;

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let req = Request::builder()
            .method(Method::POST)
            .header("content-type", "application/json")
            .header("accept", "*/*")
            .body(body)
            .unwrap();

        let next: MiddlewareNext<'_> = Box::new(move |req, _state| {
            Box::pin(async move {
                let accept = req.headers().get("accept").unwrap().to_str().unwrap();
                let types: Vec<&str> = accept.split(',').map(|t| t.trim()).collect();
                assert!(types.contains(&"*/*"));
                assert!(types.iter().any(|t| t.starts_with("application/json")));
                assert!(types.iter().any(|t| t.starts_with("text/event-stream")));
                Ok(Response::builder()
                    .status(200)
                    .body(GenericBody::default())
                    .unwrap())
            })
        });

        let state: Arc<McpAppState> = test_app_state();
        let res = MethodHeaderInjector.handle(req, state, next).await.unwrap();
        assert_eq!(res.status(), 200);
    }

    fn test_app_state() -> Arc<McpAppState> {
        use rust_mcp_sdk::TransportOptions;
        use rust_mcp_sdk::id_generator::{FastIdGenerator, UuidGenerator};
        use rust_mcp_sdk::schema::{Implementation, ServerCapabilities};
        use rust_mcp_sdk::{ServerDetails, ToMcpServerHandler};
        use std::time::Duration;

        struct TestHandler;
        impl rust_mcp_sdk::mcp_server::ServerHandler for TestHandler {}

        Arc::new(McpAppState {
            id_generator: Arc::new(UuidGenerator {}),
            stream_id_gen: Arc::new(FastIdGenerator::new(Some("s_"))),
            server_details: Arc::new(ServerDetails {
                capabilities: ServerCapabilities::default(),
                instructions: None,
                meta: None,
                server_info: Implementation {
                    name: "test".into(),
                    title: None,
                    version: "0.1.0".into(),
                    description: None,
                    icons: vec![],
                    website_url: None,
                },
            }),
            handler: TestHandler.to_mcp_server_handler(),
            ping_interval: Duration::from_secs(15),
            transport_options: Arc::new(TransportOptions::default()),
            enable_json_response: false,
            message_observer: None,
            extensions: Arc::new(tokio::sync::RwLock::new(None)),
            active_listen_streams: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            max_listen_streams: rust_mcp_sdk::mcp_http::DEFAULT_MAX_LISTEN_STREAMS,
        })
    }
}
