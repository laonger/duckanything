//! MCP server settings panel logic (W4d).
//!
//! Pure helpers for the registration snippet, environment assembly and
//! host/port validation, plus the in-process MCP HTTP server lifecycle
//! (`McpService`) and a tiny `/health` probe built on `std::net::TcpStream`
//! (no HTTP client dep).
//!
//! The server runs **in-process** on a dedicated thread sharing the GUI's
//! engine through an [`EngineSlot`], so MCP clients query exactly the data
//! sources mounted in the GUI (including S3 secrets). No child process, no
//! `duckanything serve` binary needed for HTTP mode.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use duckanything_core::s3::{
    ENV_S3_ACCESS_KEY_ID, ENV_S3_ENDPOINT, ENV_S3_REGION, ENV_S3_SECRET_ACCESS_KEY,
    ENV_S3_URL_STYLE, ENV_S3_USE_SSL, S3Config,
};
use duckanything_mcp::server::{EngineSlot, run_http_server_with_engine};
use rust_i18n::t;

/// Environment variable selecting the log level (see `duckanything_core::logging`).
pub const LOG_ENV: &str = "DUCKANYTHING_LOG";
/// Log levels offered by the panel, default first.
pub const LOG_LEVELS: &[&str] = &["warn", "info", "debug", "error", "trace"];
/// How long the panel waits for `/health` after starting the server.
pub const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);

/// Builds the JSON registration snippet for a stdio MCP client:
/// `{"command":"<exe_dir>/duckanything","args":["serve"],"env":{...}}`.
///
/// The env carries `DUCKANYTHING_LOG` plus the S3 settings (`serve_env`), so
/// a stdio client that runs the CLI binary gets the same S3 access as the
/// in-process HTTP server.
pub fn stdio_snippet(exe_dir: &str, s3: Option<&S3Config>) -> String {
    let command = Path::new(exe_dir).join(serve_binary_name());
    let env: serde_json::Map<String, serde_json::Value> = serve_env(s3, "warn")
        .into_iter()
        .map(|(k, v)| (k, serde_json::Value::String(v)))
        .collect();
    serde_json::json!({
        "command": command.to_string_lossy(),
        "args": ["serve"],
        "env": env,
    })
    .to_string()
}

/// Assembles the child-process environment: S3 settings as `DUCKANYTHING_S3_*`
/// (blank values skipped, matching `S3Config::from_lookup`) plus
/// `DUCKANYTHING_LOG`.
pub fn serve_env(s3: Option<&S3Config>, log_level: &str) -> Vec<(String, String)> {
    fn push(env: &mut Vec<(String, String)>, key: &str, value: Option<&str>) {
        if let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) {
            env.push((key.to_string(), v.to_string()));
        }
    }
    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(cfg) = s3 {
        push(&mut env, ENV_S3_ENDPOINT, cfg.endpoint.as_deref());
        push(&mut env, ENV_S3_ACCESS_KEY_ID, cfg.access_key_id.as_deref());
        push(
            &mut env,
            ENV_S3_SECRET_ACCESS_KEY,
            cfg.secret_access_key.as_deref(),
        );
        push(&mut env, ENV_S3_REGION, cfg.region.as_deref());
        if let Some(use_ssl) = cfg.use_ssl {
            env.push((ENV_S3_USE_SSL.to_string(), use_ssl.to_string()));
        }
        push(&mut env, ENV_S3_URL_STYLE, cfg.url_style.as_deref());
    }
    let level = log_level.trim();
    let level = if level.is_empty() { "warn" } else { level };
    env.push((LOG_ENV.to_string(), level.to_string()));
    env
}

/// Validates the HTTP bind settings: non-blank host, port 1–65535.
pub fn validate_host_port(host: &str, port: u16) -> Result<(), String> {
    if host.trim().is_empty() {
        return Err(t!("mcp.empty_host").to_string());
    }
    if port == 0 {
        return Err(t!("mcp.invalid_port").to_string());
    }
    Ok(())
}

fn serve_binary_name() -> &'static str {
    if cfg!(windows) {
        "duckanything.exe"
    } else {
        "duckanything"
    }
}

/// Host to print in endpoint URLs and to connect to for the health probe:
/// wildcard bind addresses map to loopback, IPv6 literals get bracketed.
fn probe_host(host: &str) -> String {
    let host = host.trim();
    match host {
        "0.0.0.0" => "127.0.0.1".to_string(),
        "::" | "[::]" => "[::1]".to_string(),
        h if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
        h => h.to_string(),
    }
}

/// The three HTTP endpoints exposed by `serve --http`, in display order.
pub fn endpoint_urls(host: &str, port: u16) -> [String; 3] {
    let host = probe_host(host);
    [
        format!("http://{host}:{port}/mcp"),
        format!("http://{host}:{port}/sse"),
        format!("http://{host}:{port}/health"),
    ]
}

/// Minimal HTTP/1.1 `GET /health`: true when the server answers 200 within
/// `timeout`. Uses `std::net::TcpStream` so the GUI needs no HTTP client dep.
pub fn health_ok(host: &str, port: u16, timeout: Duration) -> bool {
    let socket = format!("{}:{port}", probe_host(host));
    let Some(addr) = socket
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
    else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(1)))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request = format!("GET /health HTTP/1.1\r\nHost: {socket}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.starts_with("HTTP/")
        && head
            .lines()
            .next()
            .is_some_and(|line| line.contains(" 200"))
}

/// Polls `/health` until it answers or `total` elapses.
pub fn wait_for_health(host: &str, port: u16, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if health_ok(host, port, Duration::from_millis(500)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpStatus {
    Stopped,
    Starting,
    Running,
    Failed,
}

/// Runtime state of the in-process MCP HTTP server. Status lives in memory
/// only; restarting the GUI starts as `Stopped`.
pub struct McpService {
    pub status: McpStatus,
    pub error: Option<String>,
    /// Bumped whenever a start/stop/failure happens, so a health-poll task
    /// from an older start cannot overwrite newer state.
    pub generation: u64,
    /// Flipping this watch channel to `true` shuts the server thread down.
    shutdown: Option<tokio::sync::watch::Sender<bool>>,
    /// Startup errors reported by the server thread (e.g. port already in
    /// use), surfaced on `fail_start` when the health probe never succeeds.
    startup_error: Arc<Mutex<Option<String>>>,
}

impl Default for McpService {
    fn default() -> Self {
        Self {
            status: McpStatus::Stopped,
            error: None,
            generation: 0,
            shutdown: None,
            startup_error: Arc::new(Mutex::new(None)),
        }
    }
}

impl McpService {
    /// Starts the MCP HTTP server **in-process** on a dedicated thread,
    /// sharing the GUI's engine through `engine`. Returns the generation id
    /// of this start attempt. Readiness is still confirmed by polling
    /// `/health` (`wait_for_health`); bind errors surface via `fail_start`.
    pub fn start(&mut self, host: &str, port: u16, engine: EngineSlot) -> Result<u64, String> {
        self.stop();
        let host = host.trim().to_string();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let startup_error = Arc::new(Mutex::new(None));
        let slot_writer = Arc::clone(&startup_error);
        thread::Builder::new()
            .name("mcp-http".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        *slot_writer.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(t!("mcp.runtime_failed", error = e).to_string());
                        return;
                    }
                };
                let result = runtime.block_on(run_http_server_with_engine(
                    engine,
                    &host,
                    port,
                    shutdown_rx,
                ));
                if let Err(e) = result {
                    *slot_writer.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
                }
            })
            .map_err(|e| t!("mcp.thread_spawn_failed", error = e).to_string())?;
        self.shutdown = Some(shutdown_tx);
        self.startup_error = startup_error;
        self.status = McpStatus::Starting;
        self.error = None;
        self.generation += 1;
        Ok(self.generation)
    }

    /// Stops the server thread (if any) and resets to `Stopped`, invalidating
    /// any in-flight health poll.
    pub fn stop(&mut self) {
        self.generation += 1;
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
        self.status = McpStatus::Stopped;
        self.error = None;
    }

    /// Marks `Failed` after a failed readiness check and shuts the server
    /// thread down; surfaces the startup error reported by the thread
    /// (e.g. "address already in use") when there is one.
    pub fn fail_start(&mut self) {
        self.generation += 1;
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
        self.status = McpStatus::Failed;
        let thread_error = self
            .startup_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.error = Some(match thread_error {
            Some(e) => t!("mcp.start_failed", error = e).to_string(),
            None => t!("mcp.health_timeout").to_string(),
        });
    }

    /// Records a pre-spawn failure (validation errors) without touching any
    /// running server — which is already stopped in those paths.
    pub fn set_failed(&mut self, message: String) {
        self.generation += 1;
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
        self.status = McpStatus::Failed;
        self.error = Some(message);
    }
}

impl Drop for McpService {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// Test 1: the registration snippet is valid JSON with the serve binary
    /// as `command`, `serve` as args, and the log level in `env`.
    #[test]
    fn stdio_snippet_json() {
        // Check both path joining and JSON escaping by parsing the generated
        // snippet back into a value. The directory includes spaces and Unicode.
        let dir = if cfg!(windows) {
            r"C:\Program Files\数据工具"
        } else {
            "/opt/数据 tools"
        };
        let snippet = stdio_snippet(dir, None);
        let parsed: Value = serde_json::from_str(&snippet).expect("snippet must be valid JSON");
        let expected = Path::new(dir).join(format!("duckanything{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(parsed["command"].as_str(), expected.to_str());
        assert_eq!(parsed["args"], serde_json::json!(["serve"]));
        assert_eq!(parsed["env"]["DUCKANYTHING_LOG"], "warn");

        // A trailing separator in the directory does not double up.
        let with_separator = format!("{dir}{}", std::path::MAIN_SEPARATOR);
        let parsed: Value = serde_json::from_str(&stdio_snippet(&with_separator, None)).unwrap();
        assert_eq!(parsed["command"].as_str(), expected.to_str());
    }

    /// Test 1b: the snippet carries S3 settings in its env so stdio clients
    /// reach the same S3 backend as the in-process HTTP server.
    #[test]
    fn stdio_snippet_includes_s3_env() {
        let cfg = S3Config {
            endpoint: Some("http://127.0.0.1:9000".into()),
            access_key_id: Some("minioadmin".into()),
            secret_access_key: Some("secret".into()),
            region: Some("cn-north-1".into()),
            use_ssl: Some(false),
            url_style: Some("path".into()),
        };
        let parsed: Value = serde_json::from_str(&stdio_snippet("/usr/local/bin", Some(&cfg)))
            .expect("snippet must be valid JSON");
        assert_eq!(
            parsed["env"]["DUCKANYTHING_S3_ENDPOINT"],
            "http://127.0.0.1:9000"
        );
        assert_eq!(parsed["env"]["DUCKANYTHING_S3_USE_SSL"], "false");
        assert_eq!(parsed["env"]["DUCKANYTHING_LOG"], "warn");
    }

    /// Test 2: child env assembly maps `S3Config` → `DUCKANYTHING_S3_*` and
    /// adds `DUCKANYTHING_LOG`; empty/None S3 emits only the log variable.
    #[test]
    fn serve_env_assembly() {
        let cfg = S3Config {
            endpoint: Some("http://127.0.0.1:9000".into()),
            access_key_id: Some("minioadmin".into()),
            secret_access_key: Some("secret".into()),
            region: Some("cn-north-1".into()),
            use_ssl: Some(false),
            url_style: Some("vhost".into()),
        };
        let expected = vec![
            (
                "DUCKANYTHING_S3_ENDPOINT".to_string(),
                "http://127.0.0.1:9000".to_string(),
            ),
            (
                "DUCKANYTHING_S3_ACCESS_KEY_ID".to_string(),
                "minioadmin".to_string(),
            ),
            (
                "DUCKANYTHING_S3_SECRET_ACCESS_KEY".to_string(),
                "secret".to_string(),
            ),
            (
                "DUCKANYTHING_S3_REGION".to_string(),
                "cn-north-1".to_string(),
            ),
            ("DUCKANYTHING_S3_USE_SSL".to_string(), "false".to_string()),
            ("DUCKANYTHING_S3_URL_STYLE".to_string(), "vhost".to_string()),
            ("DUCKANYTHING_LOG".to_string(), "debug".to_string()),
        ];
        assert_eq!(serve_env(Some(&cfg), "debug"), expected);

        // Blank fields are skipped (same "blank = unset" rule as from_lookup).
        let blank = S3Config {
            endpoint: Some("  ".into()),
            access_key_id: None,
            secret_access_key: Some(String::new()),
            region: None,
            use_ssl: None,
            url_style: None,
        };
        let log_only = vec![("DUCKANYTHING_LOG".to_string(), "warn".to_string())];
        assert_eq!(serve_env(Some(&blank), "warn"), log_only);
        assert_eq!(serve_env(None, "warn"), log_only);
        // Blank log level falls back to `warn`.
        assert_eq!(serve_env(None, "   "), log_only);
    }

    /// Test 3: host must be non-blank; port must be 1–65535 (0 is rejected).
    #[test]
    fn port_host_validation() {
        assert!(validate_host_port("127.0.0.1", 8080).is_ok());
        assert!(validate_host_port("0.0.0.0", 1).is_ok());
        assert!(validate_host_port("localhost", 65535).is_ok());
        assert!(validate_host_port("", 8080).is_err());
        assert!(validate_host_port("   ", 8080).is_err());
        assert!(validate_host_port("127.0.0.1", 0).is_err());
    }
}
