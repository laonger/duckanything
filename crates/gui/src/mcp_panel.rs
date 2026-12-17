//! MCP server settings panel logic (W4d).
//!
//! Pure helpers for the registration snippet, child-process environment and
//! host/port validation; the serve child-process lifecycle (`McpService`) and
//! a tiny `/health` probe built on `std::net::TcpStream` (no HTTP client dep).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use duckanything_core::s3::{
    ENV_S3_ACCESS_KEY_ID, ENV_S3_ENDPOINT, ENV_S3_REGION, ENV_S3_SECRET_ACCESS_KEY,
    ENV_S3_URL_STYLE, ENV_S3_USE_SSL, S3Config,
};

/// Environment variable selecting the log level (see `duckanything_core::logging`).
pub const LOG_ENV: &str = "DUCKANYTHING_LOG";
/// Log levels offered by the panel, default first.
pub const LOG_LEVELS: &[&str] = &["warn", "info", "debug", "error", "trace"];
/// How long the panel waits for `/health` after spawning `serve`.
pub const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum characters of child stderr kept for failure reporting.
const STDERR_TAIL_LIMIT: usize = 4096;

/// Builds the JSON registration snippet for a stdio MCP client:
/// `{"command":"<exe_dir>/duckanything","args":["serve"],"env":{"DUCKANYTHING_LOG":"warn"}}`.
pub fn stdio_snippet(exe_dir: &str) -> String {
    let command = Path::new(exe_dir).join(serve_binary_name());
    serde_json::json!({
        "command": command.to_string_lossy(),
        "args": ["serve"],
        "env": { "DUCKANYTHING_LOG": "warn" },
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
        push(&mut env, ENV_S3_SECRET_ACCESS_KEY, cfg.secret_access_key.as_deref());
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
        return Err("host 不能为空".to_string());
    }
    if port == 0 {
        return Err("端口必须在 1–65535 之间".to_string());
    }
    Ok(())
}

fn serve_binary_name() -> &'static str {
    if cfg!(windows) { "duckanything.exe" } else { "duckanything" }
}

/// Locates the CLI `serve` binary next to the running GUI executable
/// (`DuckAnything` cannot re-exec itself as `serve`).
pub fn find_serve_binary() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前可执行文件: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| "无法定位当前可执行文件所在目录".to_string())?;
    let candidate = dir.join(serve_binary_name());
    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(format!(
            "未找到 serve 二进制：{}（请先构建 duckanything 并放在同一目录）",
            candidate.display()
        ))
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
        && head.lines().next().is_some_and(|line| line.contains(" 200"))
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

/// Runtime state of the GUI-managed `serve` child process. Status lives in
/// memory only; restarting the GUI starts as `Stopped`.
pub struct McpService {
    pub status: McpStatus,
    pub error: Option<String>,
    /// Bumped whenever a start/stop/failure happens, so a health-poll task
    /// from an older start cannot overwrite newer state.
    pub generation: u64,
    child: Option<Child>,
    stderr: Arc<Mutex<String>>,
}

impl Default for McpService {
    fn default() -> Self {
        Self {
            status: McpStatus::Stopped,
            error: None,
            generation: 0,
            child: None,
            stderr: Arc::new(Mutex::new(String::new())),
        }
    }
}

impl McpService {
    /// Spawns `duckanything serve --http --host <host> --port <port>` with the
    /// assembled environment. Returns the generation id of this start attempt.
    pub fn start(
        &mut self,
        host: &str,
        port: u16,
        log_level: &str,
        s3: Option<&S3Config>,
    ) -> Result<u64, String> {
        self.stop();
        let exe = find_serve_binary()?;
        let mut cmd = Command::new(&exe);
        cmd.args(["serve", "--http", "--host", host.trim(), "--port", &port.to_string()])
            .envs(serve_env(s3, log_level))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动 {} 失败: {e}", exe.display()))?;
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(pipe) = child.stderr.take() {
            let buf = Arc::clone(&stderr);
            thread::spawn(move || drain_stderr(pipe, buf));
        }
        self.child = Some(child);
        self.stderr = Arc::clone(&stderr);
        self.status = McpStatus::Starting;
        self.error = None;
        self.generation += 1;
        Ok(self.generation)
    }

    /// Stops the child (if any) and resets to `Stopped`, invalidating any
    /// in-flight health poll.
    pub fn stop(&mut self) {
        self.generation += 1;
        kill_child(&mut self.child);
        self.status = McpStatus::Stopped;
        self.error = None;
    }

    /// Kills the child after a failed readiness check and marks `Failed`.
    pub fn fail_start(&mut self) {
        self.generation += 1;
        kill_child(&mut self.child);
        self.status = McpStatus::Failed;
    }

    /// Records a pre-spawn failure (validation, missing binary) without
    /// touching any running child... which is already stopped in those paths.
    pub fn set_failed(&mut self, message: String) {
        self.generation += 1;
        kill_child(&mut self.child);
        self.status = McpStatus::Failed;
        self.error = Some(message);
    }

    /// Snapshot of the collected child stderr (tail-capped).
    pub fn stderr_tail(&self) -> String {
        self.stderr.lock().map(|guard| guard.clone()).unwrap_or_default()
    }
}

impl Drop for McpService {
    fn drop(&mut self) {
        kill_child(&mut self.child);
    }
}

fn kill_child(child: &mut Option<Child>) {
    if let Some(mut c) = child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// Drains the child's stderr pipe into a shared tail-capped buffer.
fn drain_stderr(mut pipe: impl Read, buf: Arc<Mutex<String>>) {
    let mut chunk = [0u8; 512];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
                guard.push_str(&String::from_utf8_lossy(&chunk[..n]));
                if guard.len() > STDERR_TAIL_LIMIT {
                    let mut cut = guard.len() - STDERR_TAIL_LIMIT;
                    while !guard.is_char_boundary(cut) {
                        cut += 1;
                    }
                    guard.drain(..cut);
                }
            }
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
        let snippet = stdio_snippet("/usr/local/bin");
        let parsed: Value = serde_json::from_str(&snippet).expect("snippet must be valid JSON");
        assert_eq!(parsed["command"], "/usr/local/bin/duckanything");
        assert_eq!(parsed["args"], serde_json::json!(["serve"]));
        assert_eq!(parsed["env"]["DUCKANYTHING_LOG"], "warn");

        // A trailing separator in the directory does not double up.
        let parsed: Value = serde_json::from_str(&stdio_snippet("/opt/da/")).unwrap();
        assert_eq!(parsed["command"], "/opt/da/duckanything");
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
            ("DUCKANYTHING_S3_ENDPOINT".to_string(), "http://127.0.0.1:9000".to_string()),
            ("DUCKANYTHING_S3_ACCESS_KEY_ID".to_string(), "minioadmin".to_string()),
            ("DUCKANYTHING_S3_SECRET_ACCESS_KEY".to_string(), "secret".to_string()),
            ("DUCKANYTHING_S3_REGION".to_string(), "cn-north-1".to_string()),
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
