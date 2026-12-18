//! OpenAI-compatible chat completion client.
//!
//! `LlmClient` is the seam the ReAct loop talks to; `OpenAiCompatClient` is
//! the production implementation backed by the `async-openai` crate. The
//! public interface stays synchronous: the client embeds a single-threaded
//! tokio runtime and drives async requests with `block_on` (the GUI calls it
//! from a background thread). OpenAI tool-calling wire types live here too.

use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use async_openai::Client;
use async_openai::config::OpenAIConfig;
use async_openai::error::OpenAIError;
use async_openai::middleware::HttpRequestFactory;
use async_openai::middleware::ReqwestService;
use async_openai::types::chat::{
    ChatCompletionMessageToolCalls, ChatCompletionRequestAssistantMessage,
    ChatCompletionRequestAssistantMessageContent, ChatCompletionRequestMessage,
    ChatCompletionRequestSystemMessage, ChatCompletionRequestSystemMessageContent,
    ChatCompletionRequestToolMessage, ChatCompletionRequestToolMessageContent,
    ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
    ChatCompletionResponseMessage, ChatCompletionToolChoiceOption, ChatCompletionTools,
    CreateChatCompletionRequest, CreateChatCompletionRequestArgs, CreateChatCompletionResponse,
    ToolChoiceOptions,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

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
    fn chat(&self, messages: &[ChatMessage], tools: &Value)
    -> Result<AssistantMessage, AgentError>;
}

/// Tower service wrapper that records the HTTP status of the last response.
///
/// async-openai loses the status code when a 4xx error body is not shaped
/// like `{"error": {...}}` (`OpenAIError::JSONDeserialize` carries only the
/// raw text). We need the real status to (a) decide the `/v1` fallback and
/// (b) report actionable errors, so we capture it at the transport layer.
/// The slot is shared between the primary and fallback clients; calls are
/// sequential (`block_on`), so one slot suffices.
#[derive(Clone)]
struct StatusRecorder<S> {
    inner: S,
    status: Arc<Mutex<Option<u16>>>,
}

impl<S> tower::Service<HttpRequestFactory> for StatusRecorder<S>
where
    S: tower::Service<HttpRequestFactory, Response = reqwest::Response, Error = OpenAIError>
        + Clone
        + Send
        + Sync
        + 'static,
    S::Future: Send + 'static,
{
    type Response = reqwest::Response;
    type Error = OpenAIError;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: HttpRequestFactory) -> Self::Future {
        use tower::ServiceExt;

        let mut inner = self.inner.clone();
        let status = self.status.clone();
        Box::pin(async move {
            let response = inner.ready().await?.call(req).await?;
            *status.lock().unwrap() = Some(response.status().as_u16());
            Ok(response)
        })
    }
}

/// Blocking OpenAI-compatible `/chat/completions` client.
pub struct OpenAiCompatClient {
    client: Client<OpenAIConfig>,
    /// Retry endpoint without `/v1`, for gateways that serve
    /// `/chat/completions` directly (one-api deployments, some proxies).
    /// `Some` only when the normalized base ends in `/v1`.
    fallback: Option<Client<OpenAIConfig>>,
    fallback_endpoint: Option<String>,
    runtime: tokio::runtime::Runtime,
    endpoint: String,
    model: String,
    timeout: Duration,
    /// HTTP status of the last response, shared by primary and fallback
    /// clients (see `StatusRecorder`).
    last_status: Arc<Mutex<Option<u16>>>,
}

/// Returns `true` when the base URL's last path segment is a version segment
/// like `v1`, `v3`, `v4` (智谱 `/v4`, 火山 Ark `/api/plan/v3`). Such base URLs
/// already point at the API root and must not get another `/v1` appended.
fn is_versioned_base_url(url: &str) -> bool {
    url.rsplit('/').next().is_some_and(|seg| {
        seg.len() > 1 && seg.starts_with('v') && seg[1..].chars().all(|c| c.is_ascii_digit())
    })
}

/// Applies user-configured custom headers to an `OpenAIConfig`. Blank pairs
/// are skipped; an invalid header name/value aborts client construction with
/// a config error so the problem surfaces before any request is made.
fn apply_custom_headers(
    mut cfg: OpenAIConfig,
    headers: &[(String, String)],
) -> Result<OpenAIConfig, AgentError> {
    for (key, value) in headers {
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() || value.is_empty() {
            continue;
        }
        let name = reqwest::header::HeaderName::from_bytes(key.as_bytes())
            .map_err(|e| AgentError::Config(format!("自定义请求头 {key} 无效: {e}")))?;
        cfg = cfg
            .with_header(name, value.to_string())
            .map_err(|e| AgentError::Config(format!("自定义请求头 {key} 无效: {e}")))?;
    }
    Ok(cfg)
}

impl OpenAiCompatClient {
    /// Builds a client with the default 60s timeout.
    pub fn new(config: &AgentConfig) -> Result<Self, AgentError> {
        Self::with_timeout(config, Duration::from_secs(DEFAULT_TIMEOUT_SECS))
    }

    /// Builds a client with a custom timeout (used by tests).
    pub fn with_timeout(config: &AgentConfig, timeout: Duration) -> Result<Self, AgentError> {
        let trimmed = config.base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(AgentError::Config("Base URL 不能为空".to_string()));
        }
        if config.model.trim().is_empty() {
            return Err(AgentError::Config("Model 不能为空".to_string()));
        }
        // async-openai concatenates `api_base + "/chat/completions"` verbatim,
        // so a plain base URL needs `/v1` appended; base URLs that already end
        // in a version segment (智谱 `/v4`, 火山 Ark `/api/plan/v3`, opencode
        // `/v1`) are used as-is.
        let base = if is_versioned_base_url(trimmed) {
            trimmed.to_string()
        } else {
            format!("{trimmed}/v1")
        };
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| AgentError::Network(format!("无法初始化 HTTP 客户端: {e}")))?;
        let openai_config = apply_custom_headers(
            OpenAIConfig::new()
                .with_api_key(config.api_key.clone())
                .with_api_base(base.clone()),
            &config.custom_headers,
        )?;
        let last_status = Arc::new(Mutex::new(None));
        // `with_http_client` installs async-openai's default retry layer (3 retries
        // on 429/5xx/connect errors). We bypass it to keep one request per call,
        // and wrap the transport so we keep the HTTP status even when the SDK
        // drops it (4xx bodies not shaped like `{"error": {...}}`).
        let client = Client::with_config(openai_config).with_http_service(StatusRecorder {
            inner: ReqwestService::new(http.clone()),
            status: last_status.clone(),
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| AgentError::Network(format!("无法初始化异步运行时: {e}")))?;
        // Gateways whose endpoint is `{base}/chat/completions` without a
        // version segment (one-api deployments, some proxies) would 404 on
        // the `/v1` path — remember a fallback client to retry against.
        let (fallback, fallback_endpoint) = match base.strip_suffix("/v1") {
            Some(fb_base) => {
                let fb_config = apply_custom_headers(
                    OpenAIConfig::new()
                        .with_api_key(config.api_key.clone())
                        .with_api_base(fb_base.to_string()),
                    &config.custom_headers,
                )?;
                let fb_client = Client::with_config(fb_config).with_http_service(StatusRecorder {
                    inner: ReqwestService::new(http.clone()),
                    status: last_status.clone(),
                });
                (Some(fb_client), Some(format!("{fb_base}/chat/completions")))
            }
            None => (None, None),
        };
        Ok(Self {
            client,
            fallback,
            fallback_endpoint,
            runtime,
            endpoint: format!("{base}/chat/completions"),
            model: config.model.clone(),
            timeout,
            last_status,
        })
    }

    fn map_error(&self, endpoint: &str, err: OpenAIError) -> Result<AssistantMessage, AgentError> {
        match err {
            OpenAIError::Reqwest(e) => {
                if e.is_timeout() {
                    let secs = self.timeout.as_secs_f64().ceil() as u64;
                    Err(AgentError::Timeout(secs.max(1)))
                } else if e.is_connect() {
                    Err(AgentError::Network(format!("无法连接到 {endpoint}: {e}")))
                } else {
                    Err(AgentError::Network(e.to_string()))
                }
            }
            OpenAIError::ApiError(resp) => {
                let status = resp.status_code.as_u16();
                let message = truncate(&resp.api_error.message, 300);
                match status {
                    401 => Err(AgentError::Unauthorized),
                    404 => Err(AgentError::NotFound(format!("{endpoint} → {message}"))),
                    _ => Err(AgentError::Http { status, message }),
                }
            }
            // The SDK collapses "non-2xx with an unparseable body" and
            // "2xx with an unparseable body" into this variant without the
            // status. `StatusRecorder` gives us the real HTTP status: a 4xx
            // here is classified like `ApiError` (404 → NotFound so the
            // `/v1` fallback fires), while a 2xx or unknown status falls
            // back to lenient response parsing.
            OpenAIError::JSONDeserialize(_, raw) => {
                let status = *self.last_status.lock().unwrap();
                if let Some(status) = status.filter(|s| *s >= 400) {
                    let message = truncate(&raw, 300);
                    match status {
                        401 => Err(AgentError::Unauthorized),
                        404 => Err(AgentError::NotFound(format!("{endpoint} → {message}"))),
                        _ => Err(AgentError::Http { status, message }),
                    }
                } else if raw.trim().is_empty() {
                    // Empty body is almost always a 4xx (5xx bodies arrive
                    // via ApiError with their status intact).
                    Err(AgentError::NotFound("响应体为空".to_string()))
                } else {
                    parse_chat_response(&raw)
                }
            }
            other => Err(AgentError::Network(other.to_string())),
        }
    }
}

fn to_request_message(msg: &ChatMessage) -> Result<ChatCompletionRequestMessage, AgentError> {
    let text = msg.content.clone().unwrap_or_default();
    match msg.role.as_str() {
        "system" => Ok(ChatCompletionRequestMessage::System(
            ChatCompletionRequestSystemMessage {
                content: ChatCompletionRequestSystemMessageContent::Text(text),
                name: None,
            },
        )),
        "user" => Ok(ChatCompletionRequestMessage::User(
            ChatCompletionRequestUserMessage {
                content: ChatCompletionRequestUserMessageContent::Text(text),
                name: None,
            },
        )),
        "assistant" => {
            let tool_calls = match &msg.tool_calls {
                Some(calls) if !calls.is_empty() => {
                    let mut out = Vec::with_capacity(calls.len());
                    for call in calls {
                        let value = serde_json::to_value(call)
                            .map_err(|e| AgentError::Config(format!("工具调用序列化失败: {e}")))?;
                        let parsed =
                            serde_json::from_value::<ChatCompletionMessageToolCalls>(value)
                                .map_err(|e| {
                                    AgentError::Config(format!("工具调用格式无效: {e}"))
                                })?;
                        out.push(parsed);
                    }
                    Some(out)
                }
                _ => None,
            };
            Ok(ChatCompletionRequestMessage::Assistant(
                ChatCompletionRequestAssistantMessage {
                    content: msg
                        .content
                        .clone()
                        .map(ChatCompletionRequestAssistantMessageContent::Text),
                    tool_calls,
                    ..Default::default()
                },
            ))
        }
        "tool" => Ok(ChatCompletionRequestMessage::Tool(
            ChatCompletionRequestToolMessage {
                content: ChatCompletionRequestToolMessageContent::Text(text),
                tool_call_id: msg.tool_call_id.clone().unwrap_or_default(),
            },
        )),
        other => Err(AgentError::Config(format!("不支持的消息角色: {other}"))),
    }
}

fn map_response_message(
    message: ChatCompletionResponseMessage,
) -> Result<AssistantMessage, AgentError> {
    let content = message.content.filter(|s| !s.is_empty());
    let mut tool_calls = Vec::new();
    if let Some(calls) = message.tool_calls {
        for call in calls {
            if let ChatCompletionMessageToolCalls::Function(tc) = call {
                tool_calls.push(ToolCallRequest {
                    id: tc.id,
                    name: tc.function.name,
                    arguments: tc.function.arguments,
                });
            }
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

fn map_response(response: CreateChatCompletionResponse) -> Result<AssistantMessage, AgentError> {
    let first = response
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| AgentError::InvalidResponse("响应 choices 为空".to_string()))?;
    map_response_message(first.message)
}

impl LlmClient for OpenAiCompatClient {
    fn chat(
        &self,
        messages: &[ChatMessage],
        tools: &Value,
    ) -> Result<AssistantMessage, AgentError> {
        let request_messages = messages
            .iter()
            .map(to_request_message)
            .collect::<Result<Vec<_>, _>>()?;
        let tool_defs: Vec<ChatCompletionTools> = serde_json::from_value(tools.clone())
            .map_err(|e| AgentError::Config(format!("工具 schema 无效: {e}")))?;
        // Some gateways reject an explicit empty `"tools": []`; omit both
        // fields on the no-tool summary call.
        let mut builder = CreateChatCompletionRequestArgs::default();
        builder.model(self.model.clone()).messages(request_messages);
        if !tool_defs.is_empty() {
            builder
                .tools(tool_defs)
                .tool_choice(ChatCompletionToolChoiceOption::Mode(
                    ToolChoiceOptions::Auto,
                ));
        }
        let request = builder
            .build()
            .map_err(|e| AgentError::Config(format!("无法构造请求: {e}")))?;

        match self.send(&self.client, &self.endpoint, request.clone()) {
            Ok(response) => Ok(response),
            // The `/v1` path 404'd: gateways that serve `/chat/completions`
            // without a version segment get one retry against the bare base.
            Err(e @ AgentError::NotFound(_)) if self.fallback.is_some() => {
                let fb_client = self.fallback.as_ref().unwrap();
                let fb_endpoint = self.fallback_endpoint.as_deref().unwrap();
                match self.send(fb_client, fb_endpoint, request) {
                    Ok(response) => Ok(response),
                    // Both endpoints missing: surface the primary (standard
                    // `/v1`) error. A non-404 fallback error (e.g. 401) is
                    // more actionable — the bare endpoint exists but auth
                    // failed — so surface that instead.
                    Err(fb_err) => Err(match fb_err {
                        AgentError::NotFound(_) => e,
                        _ => fb_err,
                    }),
                }
            }
            Err(e) => Err(e),
        }
    }
}

impl OpenAiCompatClient {
    fn send(
        &self,
        client: &Client<OpenAIConfig>,
        endpoint: &str,
        request: CreateChatCompletionRequest,
    ) -> Result<AssistantMessage, AgentError> {
        *self.last_status.lock().unwrap() = None;
        match self.runtime.block_on(client.chat().create(request)) {
            Ok(response) => map_response(response),
            Err(err) => self.map_error(endpoint, err),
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
            custom_headers: Vec::new(),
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
    fn llm_sends_custom_headers() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .header("x-opencode-session", "sess-123");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({
                    "id": "chatcmpl-2",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "好的"},
                        "finish_reason": "stop"
                    }]
                }));
        });

        let mut cfg = config(format!("{}/v1/", server.base_url()));
        cfg.custom_headers = vec![("x-opencode-session".to_string(), "sess-123".to_string())];
        let client = OpenAiCompatClient::new(&cfg).expect("client should build");
        client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap();
        mock.assert();

        // Blank pairs are ignored and never abort construction.
        let mut blank = config("http://localhost".to_string());
        blank.custom_headers = vec![("  ".to_string(), "v".to_string())];
        assert!(OpenAiCompatClient::new(&blank).is_ok());
    }

    #[test]
    fn llm_parses_plain_text_response() {
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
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
    fn llm_versioned_base_url_used_as_is() {
        // 智谱等厂商的 base URL 以 /v4 结尾：不得重复追加 /v1。
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v4/chat/completions");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "ok" }
                    }]
                }));
        });
        let client = OpenAiCompatClient::new(&config(format!("{}/v4", server.base_url()))).unwrap();
        let response = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap();
        mock.assert();
        assert_eq!(response.content.as_deref(), Some("ok"));
    }

    #[test]
    fn llm_versioned_base_url_with_path_prefix() {
        // 火山 Ark 风格：/api/plan/v3 —— 版本段在末尾但前面有路径前缀。
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/api/plan/v3/chat/completions");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "ok" }
                    }]
                }));
        });
        let client =
            OpenAiCompatClient::new(&config(format!("{}/api/plan/v3", server.base_url()))).unwrap();
        let response = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap();
        mock.assert();
        assert_eq!(response.content.as_deref(), Some("ok"));
    }

    #[test]
    fn llm_non_versioned_gateway_retries_without_v1() {
        // one-api 风格网关：端点就是 /chat/completions，没有 /v1。
        // 主端点 404 后应回退到不带版本号的地址并成功。
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(200)
                .header("content-type", "application/json")
                .json_body(json!({
                    "choices": [{
                        "message": { "role": "assistant", "content": "ok" }
                    }]
                }));
        });
        // 未匹配的 /v1 路径由 httpmock 自动返回 404（空 body）。
        let client = OpenAiCompatClient::new(&config(server.base_url())).unwrap();
        let response = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap();
        mock.assert();
        assert_eq!(response.content.as_deref(), Some("ok"));
    }

    #[test]
    fn llm_fallback_also_404_reports_primary() {
        // 两个地址都 404：报主端点（/v1）的 NotFound。
        let server = MockServer::start();
        let client = OpenAiCompatClient::new(&config(server.base_url())).unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        match err {
            AgentError::NotFound(detail) => {
                assert!(
                    detail.contains("/v1/chat/completions"),
                    "应指向主端点: {detail}"
                );
            }
            other => panic!("期望 NotFound，实际: {other:?}"),
        }
    }

    #[test]
    fn llm_fallback_auth_error_is_surfaced() {
        // 裸端点存在但鉴权失败：应上报 401（比主端点 404 更可操作）。
        let server = MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/chat/completions");
            then.status(401)
                .header("content-type", "application/json")
                .json_body(json!({
                    "error": { "message": "invalid api key", "type": "invalid_request_error" }
                }));
        });
        let client = OpenAiCompatClient::new(&config(server.base_url())).unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock.assert();
        assert!(matches!(err, AgentError::Unauthorized), "实际: {err:?}");
    }

    #[test]
    fn is_versioned_base_url_cases() {
        assert!(is_versioned_base_url(
            "https://open.bigmodel.cn/api/paas/v4"
        ));
        assert!(is_versioned_base_url(
            "https://ark.cn-beijing.volces.com/api/plan/v3"
        ));
        assert!(is_versioned_base_url("https://api.deepseek.com/v1"));
        assert!(is_versioned_base_url("https://x.test/v12"));
        assert!(!is_versioned_base_url("https://api.openai.com"));
        assert!(!is_versioned_base_url(
            "https://opencode.ai/inference/go/openai"
        ));
        assert!(!is_versioned_base_url("https://x.test/v1beta"));
        assert!(!is_versioned_base_url("https://x.test/v"));
        assert!(!is_versioned_base_url("https://x.test/version"));
    }

    #[test]
    fn llm_error_mapping() {
        let server = MockServer::start();

        // 401 -> Unauthorized
        let mock_401 = server.mock(|when, then| {
            when.method(POST).path("/unauthorized/v1/chat/completions");
            then.status(401)
                .body("{\"error\":{\"message\":\"invalid api key\"}}");
        });
        let client =
            OpenAiCompatClient::new(&config(format!("{}/unauthorized", server.base_url())))
                .unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_401.assert();
        assert!(matches!(err, AgentError::Unauthorized), "{err:?}");
        assert!(err.to_string().contains("401"));

        // 404 -> NotFound
        let mock_404 = server.mock(|when, then| {
            when.method(POST).path("/missing/v1/chat/completions");
            then.status(404)
                .body("{\"error\":{\"message\":\"model not found\"}}");
        });
        let client =
            OpenAiCompatClient::new(&config(format!("{}/missing", server.base_url()))).unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_404.assert();
        assert!(matches!(err, AgentError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("404"));

        // 404 with an EMPTY body (e.g. opencode gateway without /v1):
        // the SDK cannot parse the error body and drops the status, so the
        // JSONDeserialize fallback must surface NotFound, not InvalidResponse.
        let mock_404_empty = server.mock(|when, then| {
            when.method(POST).path("/empty404/v1/chat/completions");
            then.status(404);
        });
        let client =
            OpenAiCompatClient::new(&config(format!("{}/empty404", server.base_url()))).unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_404_empty.assert();
        assert!(matches!(err, AgentError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("404"), "{err}");

        // 401 with a body that is NOT shaped like {"error": {...}} (e.g.
        // {"message": ...} from FastAPI-style gateways): the SDK drops the
        // status into JSONDeserialize, but StatusRecorder recovers it and
        // the error must still classify as Unauthorized.
        let mock_401_bare = server.mock(|when, then| {
            when.method(POST).path("/bare401/v1/chat/completions");
            then.status(401).body("{\"message\":\"bad key\"}");
        });
        let client =
            OpenAiCompatClient::new(&config(format!("{}/bare401", server.base_url()))).unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_401_bare.assert();
        assert!(matches!(err, AgentError::Unauthorized), "{err:?}");

        // 404 with a non-error-shaped body must reach the /v1 fallback:
        // NotFound (not InvalidResponse) is what triggers the retry.
        let mock_404_bare = server.mock(|when, then| {
            when.method(POST).path("/bare404/v1/chat/completions");
            then.status(404).body("{\"message\":\"no route\"}");
        });
        let client =
            OpenAiCompatClient::new(&config(format!("{}/bare404", server.base_url()))).unwrap();
        let err = client
            .chat(&[ChatMessage::user("hi")], &tool_schemas())
            .unwrap_err();
        mock_404_bare.assert();
        assert!(matches!(err, AgentError::NotFound(_)), "{err:?}");
        assert!(err.to_string().contains("404"), "{err}");

        // Timeout -> Timeout
        let mock_slow = server.mock(|when, then| {
            when.method(POST).path("/slow/v1/chat/completions");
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
            when.method(POST).path("/bad/v1/chat/completions");
            then.status(200)
                .header("content-type", "application/json")
                .body("<html>not json</html>");
        });
        let client =
            OpenAiCompatClient::new(&config(format!("{}/bad", server.base_url()))).unwrap();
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
            when.method(POST).path("/err/v1/chat/completions");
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
