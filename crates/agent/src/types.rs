//! Shared data types for the agent crate: configuration, progress events and
//! the final outcome of a query-generation run.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Configuration for an OpenAI-compatible chat completion endpoint.
///
/// `Default` yields an unconfigured state (empty strings, samples disabled);
/// the GUI treats an empty `base_url` or `model` as "not configured".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub send_samples: bool,
    /// Extra HTTP headers attached to every request (some gateways require
    /// e.g. `x-opencode-session`). Empty key/value pairs are ignored.
    #[serde(default)]
    pub custom_headers: Vec<(String, String)>,
}

/// Progress events emitted by the ReAct loop for the UI status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// A new LLM round is about to start.
    Thinking,
    /// A tool was invoked; `summary` is short human-readable text for the UI.
    ToolCall { tool: String, summary: String },
    /// A submitted SQL statement failed and the loop is feeding the error
    /// back to the model for another attempt. `attempt` is 1-based;
    /// `message` is a short single-line summary of the failure.
    Repairing { attempt: u32, message: String },
    /// The model submitted a candidate SQL statement.
    SqlSubmitted { sql: String },
    /// The run ended with an error.
    Failed { message: String },
    /// The run produced a SQL statement that executed successfully.
    Done { elapsed: Duration },
    /// A successful query result is being summarized by an extra LLM call.
    Summarizing,
}

/// Final result of a `run_agent` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutcome {
    /// A read-only SQL statement that passed validation and execution, plus
    /// an optional Chinese summary of the query result.
    Sql {
        sql: String,
        summary: Option<String>,
    },
    /// SQL execution kept failing after the repair budget was exhausted.
    Exhausted { last_sql: String, error: String },
    /// The turn cap was reached without a successful `submit_sql`; `text` is
    /// the model's most recent textual reply.
    MaxTurns { text: String },
    /// The run failed before reaching a usable SQL statement (network/API...).
    Error { message: String },
}

/// Errors produced by the LLM client and tool-argument parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentError {
    Config(String),
    Network(String),
    Unauthorized,
    NotFound(String),
    Timeout(u64),
    Http { status: u16, message: String },
    InvalidResponse(String),
    ToolArgs(String),
}

/// User-facing copy for an [`AgentError`]: one readable sentence plus a
/// suggested next action. Used for the GUI status line, notifications and
/// `AgentOutcome::Error`, and as the error's `Display` text so every channel
/// shows the same wording.
pub fn error_copy(err: &AgentError) -> String {
    match err {
        AgentError::Config(detail) => {
            format!("Agent 配置缺失：{detail}，请在 ⚙ Agent 设置 中补全")
        }
        AgentError::Network(detail) => {
            format!("网络请求失败：{detail}，请检查网络连接与 Base URL")
        }
        AgentError::Unauthorized => {
            "认证失败 (401)：API Key 无效或已过期，请在 ⚙ Agent 设置 中检查".to_string()
        }
        AgentError::NotFound(detail) => {
            format!(
                "接口地址不存在 (404)：{detail}。已自动尝试带 /v1 与不带版本号的地址；请核对 Base URL 是否与服务商文档一致"
            )
        }
        AgentError::Timeout(secs) => {
            format!("请求超时（{secs}s），请检查网络或稍后重试")
        }
        AgentError::Http { status, message } => {
            format!("请求失败（HTTP {status}）：{message}，请检查模型名或稍后重试")
        }
        AgentError::InvalidResponse(detail) => {
            format!("无法解析模型响应：{detail}，请确认 Base URL 指向 OpenAI 兼容接口")
        }
        AgentError::ToolArgs(detail) => format!("工具参数错误：{detail}，请重试"),
    }
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&error_copy(self))
    }
}

impl std::error::Error for AgentError {}
