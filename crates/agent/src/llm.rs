//! OpenAI-compatible chat completion client.
//!
//! `LlmClient` is the seam the ReAct loop talks to; `OpenAiCompatClient` is
//! the production implementation using `reqwest` blocking (the GUI runs it on
//! a background thread, so this crate does not depend on a tokio runtime).
//! OpenAI tool-calling wire types live here as well.

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

use crate::types::{AgentConfig, AgentError};

/// Default request timeout (design §7: 60s).
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// A chat message in OpenAI format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallRequest>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn assistant(content: Option<String>, tool_calls: Vec<ToolCallRequest>) -> Self {
        Self {
            role: "assistant".to_string(),
            content,
            tool_calls: if tool_calls.is_empty() {
                None
            } else {
                Some(tool_calls)
            },
            tool_call_id: None,
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// A tool call requested by the assistant, normalized from OpenAI's nested
/// `{"id", "type": "function", "function": {"name", "arguments"}}` shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Serialize, Deserialize)]
struct ToolCallWire {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default = "default_call_type")]
    #[allow(dead_code)] // part of the wire format; normalized away on parse
    kind: String,
    function: FunctionCallWire,
}

#[derive(Serialize, Deserialize)]
struct FunctionCallWire {
    name: String,
    #[serde(default)]
    arguments: String,
}

fn default_call_type() -> String {
    "function".to_string()
}

impl Serialize for ToolCallRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ToolCallWire {
            id: self.id.clone(),
            kind: default_call_type(),
            function: FunctionCallWire {
                name: self.name.clone(),
                arguments: self.arguments.clone(),
            },
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ToolCallRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ToolCallWire::deserialize(deserializer)?;
        Ok(Self {
            id: wire.id,
            name: wire.function.name,
            arguments: wire.function.arguments,
        })
    }
}

/// Assistant reply: either text content, tool calls, or both.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssistantMessage {
    /// Text content, if the model returned any.
    pub content: Option<String>,
    /// Tool calls requested by the model (empty means a plain text reply).
    pub tool_calls: Vec<ToolCallRequest>,
}

/// Abstraction over the LLM endpoint so the loop can be tested with fakes.
pub trait LlmClient {
    /// Sends the conversation and tool schemas, returning the assistant reply.
    fn chat(&self, messages: &[ChatMessage], tools: &Value) -> Result<AssistantMessage, AgentError>;
}

/// Blocking OpenAI-compatible `/chat/completions` client.
pub struct OpenAiCompatClient {
    client: reqwest::blocking::Client,
    endpoint: String,
    api_key: String,
    model: String,
    timeout: Duration,
}

impl OpenAiCompatClient {
    /// Builds a client with the default 60s timeout.
    pub fn new(config: &AgentConfig) -> Result<Self, AgentError> {
        Self::with_timeout(config, Duration::from_secs(DEFAULT_TIMEOUT_SECS))
    }

    /// Builds a client with a custom timeout (used by tests).
    pub fn with_timeout(config: &AgentConfig, timeout: Duration) -> Result<Self, AgentError> {
        let base = config.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(AgentError::Config("Base URL 不能为空".to_string()));
        }
        if config.model.trim().is_empty() {
            return Err(AgentError::Config("Model 不能为空".to_string()));
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| AgentError::Network(format!("无法初始化 HTTP 客户端: {e}")))?;
        Ok(Self {
            client,
            endpoint: format!("{base}/chat/completions"),
            api_key: config.api_key.clone(),
            model: config.model.clone(),
            timeout,
        })
    }

    fn map_transport_error(&self, err: reqwest::Error) -> AgentError {
        if err.is_timeout() {
            let secs = self.timeout.as_secs_f64().ceil() as u64;
            AgentError::Timeout(secs.max(1))
        } else if err.is_connect() {
            AgentError::Network(format!("无法连接到 {}: {err}", self.endpoint))
        } else {
            AgentError::Network(err.to_string())
        }
    }
}

impl LlmClient for OpenAiCompatClient {
    fn chat(&self, messages: &[ChatMessage], tools: &Value) -> Result<AssistantMessage, AgentError> {
        let body = json!({
            "model": self.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "auto",
        });
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .map_err(|e| self.map_transport_error(e))?;
        let status = response.status();
        let text = response
            .text()
            .map_err(|e| self.map_transport_error(e))?;
        match status.as_u16() {
            401 => Err(AgentError::Unauthorized),
            404 => Err(AgentError::NotFound(truncate(&text, 300))),
            code if !(200..300).contains(&code) => Err(AgentError::Http {
                status: code,
                message: truncate(&text, 300),
            }),
            _ => parse_chat_response(&text),
        }
    }
}

fn parse_chat_response(body: &str) -> Result<AssistantMessage, AgentError> {
    let value: Value = serde_json::from_str(body).map_err(|e| {
        AgentError::InvalidResponse(format!(
            "响应不是合法 JSON: {e}（原文: {}）",
            truncate(body, 200)
        ))
    })?;
    let choices = value
        .get("choices")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AgentError::InvalidResponse(format!(
                "响应缺少 choices 数组（原文: {}）",
                truncate(body, 200)
            ))
        })?;
    let first = choices
        .first()
        .ok_or_else(|| AgentError::InvalidResponse("响应 choices 为空".to_string()))?;
    let message = first
        .get("message")
        .ok_or_else(|| AgentError::InvalidResponse("响应缺少 message 字段".to_string()))?;

    let content = match message.get("content") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(other) => {
            return Err(AgentError::InvalidResponse(format!(
                "message.content 类型非法: {other}"
            )));
        }
    };

    let mut tool_calls = Vec::new();
    if let Some(raw_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (idx, raw) in raw_calls.iter().enumerate() {
            let function = raw.get("function").ok_or_else(|| {
                AgentError::InvalidResponse(format!("tool_calls[{idx}] 缺少 function 字段"))
            })?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AgentError::InvalidResponse(format!("tool_calls[{idx}].function 缺少 name"))
                })?;
            let arguments = function
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let id = raw
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{idx}"));
            tool_calls.push(ToolCallRequest {
                id,
                name: name.to_string(),
                arguments,
            });
        }
    }

    if content.is_none() && tool_calls.is_empty() {
        return Err(AgentError::InvalidResponse(
            "响应中既没有文本内容也没有 tool_calls".to_string(),
        ));
    }
    Ok(AssistantMessage {
        content,
        tool_calls,
    })
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tool_schemas;
    use crate::types::AgentConfig;
    use httpmock::prelude::*;

    fn config(base_url: String) -> AgentConfig {
        AgentConfig {
            base_url,
            api_key: "sk-test".to_string(),
            model: "deepseek-chat".to_string(),
            send_samples: false,
        }
    }

    #[test]
    fn llm_request_shape() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .header("authorization", "Bearer sk-test")
                .json_body_includes(
                    json!({
                        "model": "deepseek-chat",
                        "tool_choice": "auto",
                        "messages": [
                            {"role": "system", "content": "你是助手"},
                            {"role": "user", "content": "销售额最高的城市？"},
                            {
                                "role": "assistant",
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "describe_view",
                                        "arguments": "{\"view\":\"sales\"}"
                                    }
                                }]
                            },
                            {
                                "role": "tool",
                                "tool_call_id": "call_1",
                                "content": "sales: city VARCHAR, amount DOUBLE"
                            }
                        ],
                        "tools": [
                            {"type": "function", "function": {"name": "list_views"}},
                            {"type": "function", "function": {"name": "describe_view"}},
                            {"type": "function", "function": {"name": "submit_sql"}}
                        ]
                    })
                    .to_string(),
                );
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({
                    "id": "chatcmpl-1",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "call_abc",
                                "type": "function",
                                "function": {
                                    "name": "describe_view",
                                    "arguments": "{\"view\":\"sales\"}"
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }]
                }));
        });

        let client = OpenAiCompatClient::new(&config(format!("{}/v1/", server.base_url())))
            .expect("client should build");
        let messages = vec![
            ChatMessage::system("你是助手"),
            ChatMessage::user("销售额最高的城市？"),
            ChatMessage::assistant(
                None,
                vec![ToolCallRequest {
                    id: "call_1".to_string(),
                    name: "describe_view".to_string(),
                    arguments: "{\"view\":\"sales\"}".to_string(),
                }],
            ),
            ChatMessage::tool("call_1", "sales: city VARCHAR, amount DOUBLE"),
        ];

        let response = client.chat(&messages, &tool_schemas()).unwrap();
        mock.assert();

        assert_eq!(response.content, None);
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "call_abc");
        assert_eq!(response.tool_calls[0].name, "describe_view");
        assert_eq!(response.tool_calls[0].arguments, "{\"view\":\"sales\"}");
    }

    #[test]
    fn llm_parses_plain_text_response() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "今天的数据没有问题" }
                    }]
                }));
        });
        let client = OpenAiCompatClient::new(&config(server.base_url())).unwrap();
        let response = client
            .chat(&[ChatMessage::user("你好")], &tool_schemas())
            .unwrap();
        mock.assert();
        assert_eq!(response.content.as_deref(), Some("今天的数据没有问题"));
        assert!(response.tool_calls.is_empty());
    }

    #[test]
    fn llm_error_mapping() {
        let server = MockServer::start();

        // 401 -> Unauthorized
        let mock_401 = server.mock(|when, then| {
            when.method(POST).path("/unauthorized/chat/completions");
            then.status(401).body("{\"error\":{\"message\":\"invalid api key\"}}");
        });
        let client = OpenAiCompatClient::new(&config(format!(
            "{}/unauthorized",
            server.base_url()
        )))
        .unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_401.assert();
        assert!(matches!(err, AgentError::Unauthorized), "{err:?}");
        assert!(err.to_string().contains("401"));

        // 404 -> NotFound
        let mock_404 = server.mock(|when, then| {
            when.method(POST).path("/missing/chat/completions");
            then.status(404)
                .body("{\"error\":{\"message\":\"model not found\"}}");
        });
        let client = OpenAiCompatClient::new(&config(format!("{}/missing", server.base_url())))
            .unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_404.assert();
        assert!(matches!(err, AgentError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("404"));

        // Timeout -> Timeout
        let mock_slow = server.mock(|when, then| {
            when.method(POST).path("/slow/chat/completions");
            then.status(200)
                .header("content-type", "application/json")
                .body("{}")
                .delay(Duration::from_millis(800));
        });
        let client = OpenAiCompatClient::with_timeout(
            &config(format!("{}/slow", server.base_url())),
            Duration::from_millis(120),
        )
        .unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_slow.assert();
        assert!(matches!(err, AgentError::Timeout(_)), "{err:?}");
        assert!(err.to_string().contains("超时"));

        // Non-JSON 200 response -> InvalidResponse
        let mock_bad = server.mock(|when, then| {
            when.method(POST).path("/bad/chat/completions");
            then.status(200)
                .header("content-type", "application/json")
                .body("<html>not json</html>");
        });
        let client = OpenAiCompatClient::new(&config(format!("{}/bad", server.base_url())))
            .unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_bad.assert();
        assert!(matches!(err, AgentError::InvalidResponse(_)), "{err:?}");
        assert!(err.to_string().contains("无法解析"));
    }

    #[test]
    fn llm_other_http_error_and_config_validation() {
        let server = MockServer::start();
        let mock_500 = server.mock(|when, then| {
            when.method(POST).path("/err/chat/completions");
            then.status(500).body("server exploded");
        });
        let client =
            OpenAiCompatClient::new(&config(format!("{}/err", server.base_url()))).unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_500.assert();
        assert!(
            matches!(err, AgentError::Http { status: 500, .. }),
            "{err:?}"
        );
        assert!(err.to_string().contains("500"));

        let missing_base = AgentConfig {
            base_url: "  ".to_string(),
            ..config(String::new())
        };
        assert!(matches!(
            OpenAiCompatClient::new(&missing_base),
            Err(AgentError::Config(_))
        ));
        let missing_model = AgentConfig {
            model: "".to_string(),
            ..config("http://localhost".to_string())
        };
        assert!(matches!(
            OpenAiCompatClient::new(&missing_model),
            Err(AgentError::Config(_))
        ));
    }
}
