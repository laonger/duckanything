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
}

/// Progress events emitted by the ReAct loop for the UI status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    /// A new LLM round is about to start.
    Thinking,
    /// A tool was invoked; `summary` is short human-readable text for the UI.
    ToolCall { tool: String, summary: String },
    /// The model submitted a candidate SQL statement.
    SqlSubmitted { sql: String },
    /// The run ended with an error.
    Failed { message: String },
    /// The run produced a SQL statement that executed successfully.
    Done { elapsed: Duration },
}

/// Final result of a `run_agent` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutcome {
    /// A read-only SQL statement that passed validation and execution.
    Sql { sql: String },
    /// SQL execution kept failing after the repair budget was exhausted.
    Exhausted { last_sql: String, error: String },
    /// The turn cap was reached without a successful `submit_sql`; `text` is
    /// the model's most recent textual reply.
    MaxTurns { text: String },
    /// The run failed before reaching a usable SQL statement (network/API...).
    Error { message: String },
}

/// Errors produced by the LLM client and tool-argument parsing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    #[error("Agent 配置错误: {0}")]
    Config(String),
    #[error("网络请求失败: {0}（请检查网络连接与 Base URL）")]
    Network(String),
    #[error("认证失败 (401): API Key 无效或未授权，请在 Agent 设置中检查")]
    Unauthorized,
    #[error("接口或模型不存在 (404): {0}")]
    NotFound(String),
    #[error("LLM 请求超时（{0} 秒）")]
    Timeout(u64),
    #[error("HTTP 请求失败（状态码 {status}）: {message}")]
    Http { status: u16, message: String },
    #[error("无法解析 LLM 响应: {0}")]
    InvalidResponse(String),
    #[error("工具参数错误: {0}")]
    ToolArgs(String),
}
