//! Core logic for DuckAnything's natural-language-to-SQL agent.
//!
//! The crate is UI-independent: prompt construction, OpenAI-compatible tool
//! calling, the ReAct loop and its injectable abstractions (`LlmClient`,
//! `ToolRuntime`) are testable without real network access.

pub mod llm;
pub mod prompt;
pub mod tools;
pub mod types;

pub mod r#loop;

pub use llm::{
    AssistantMessage, ChatMessage, LlmClient, OpenAiCompatClient, ToolCallRequest,
};
pub use prompt::{PromptView, build_system_prompt, today_string};
pub use r#loop::{MAX_REPAIRS, MAX_TURNS, ToolRuntime, run_agent};
pub use tools::{ToolArgs, ToolCall, parse_tool_arguments, tool_schemas};
pub use types::{AgentConfig, AgentError, AgentEvent, AgentOutcome, error_copy};
