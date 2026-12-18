//! ReAct main loop: natural language question -> tool calls -> final SQL.
//!
//! The loop is generic over [`LlmClient`] (scriptable in tests) and talks to
//! the query engine through the injected [`ToolRuntime`]. Rules (design §4):
//! at most [`MAX_TURNS`] LLM rounds, at most [`MAX_REPAIRS`] SQL repair
//! rounds, `submit_sql` is terminal, and read-only SQL is enforced before the
//! runtime ever sees a statement.

use std::time::Instant;

use duckanything_core::security::is_readonly_sql;

use crate::llm::{ChatMessage, LlmClient};
use crate::prompt::{PromptView, build_summary_prompt, build_system_prompt, today_string};
use crate::tools::{
    TOOL_DESCRIBE_VIEW, TOOL_LIST_VIEWS, TOOL_SUBMIT_SQL, ToolArgs, parse_tool_arguments,
    tool_schemas,
};
use crate::types::{AgentConfig, AgentEvent, AgentOutcome, error_copy};

/// Maximum number of LLM rounds per question.
pub const MAX_TURNS: usize = 8;

/// Maximum number of repair rounds after a failed `submit_sql`
/// (initial attempt + 2 repairs = at most 3 executions).
pub const MAX_REPAIRS: usize = 2;

/// Executes the three agent tools against the concrete query engine.
///
/// The GUI implements this with its `Engine`; tests use a scripted fake.
/// Errors are plain strings because they are fed back to the model verbatim.
pub trait ToolRuntime {
    fn list_views(&mut self) -> Result<String, String>;
    fn describe_view(&mut self, view: &str) -> Result<String, String>;
    /// Executes the submitted read-only SQL (validation of read-only-ness
    /// already happened in the loop). `Ok` ends the loop; `Err` is fed back
    /// to the model for repair.
    fn submit_sql(&mut self, sql: &str) -> Result<String, String>;
}

/// Collapses an execution error into a short single-line summary for the
/// `Repairing` progress event (status line).
fn summarize_error(error: &str) -> String {
    const MAX_CHARS: usize = 80;
    let single_line = error.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() > MAX_CHARS {
        let mut truncated: String = single_line.chars().take(MAX_CHARS).collect();
        truncated.push('…');
        truncated
    } else {
        single_line
    }
}

/// Asks the model for a short Chinese summary of a completed query result.
///
/// Any failure (network error, empty reply) yields `None`: summarizing is
/// best-effort and must never fail the query run.
fn summarize_results<L: LlmClient>(
    client: &L,
    question: &str,
    sql: &str,
    result_text: &str,
) -> Option<String> {
    const MAX_RESULT_CHARS: usize = 4000;
    let truncated = if result_text.chars().count() > MAX_RESULT_CHARS {
        let mut text: String = result_text.chars().take(MAX_RESULT_CHARS).collect();
        text.push('…');
        text
    } else {
        result_text.to_string()
    };
    let messages = vec![
        ChatMessage::system("你是数据分析助手，请用简短的中文总结查询结果。"),
        ChatMessage::user(build_summary_prompt(question, sql, &truncated)),
    ];
    match client.chat(&messages, &serde_json::Value::Array(vec![])) {
        Ok(response) => response
            .content
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty()),
        Err(_) => None,
    }
}

/// Runs one complete question through the ReAct loop.
///
/// Progress is reported through `on_event`; the final result is returned as
/// an [`AgentOutcome`]. The function is synchronous (the caller runs it on a
/// background thread).
pub fn run_agent<L, R, F>(
    client: &L,
    runtime: &mut R,
    config: &AgentConfig,
    views: &[PromptView],
    question: &str,
    mut on_event: F,
) -> AgentOutcome
where
    L: LlmClient,
    R: ToolRuntime,
    F: FnMut(AgentEvent),
{
    let started = Instant::now();
    let system_prompt = build_system_prompt(views, config.send_samples, &today_string());
    let mut messages = vec![
        ChatMessage::system(system_prompt),
        ChatMessage::user(question),
    ];
    let tools = tool_schemas();
    let mut repairs = 0usize;
    let mut last_text = String::new();

    for _turn in 0..MAX_TURNS {
        on_event(AgentEvent::Thinking);
        let response = match client.chat(&messages, &tools) {
            Ok(response) => response,
            Err(err) => {
                let message = error_copy(&err);
                on_event(AgentEvent::Failed {
                    message: message.clone(),
                });
                return AgentOutcome::Error { message };
            }
        };

        if let Some(text) = response
            .content
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            last_text = text.to_string();
        }

        if response.tool_calls.is_empty() {
            // The model replied with text only (chatting instead of
            // submitting SQL). Return its reply so the UI can show it with a
            // retry button.
            return AgentOutcome::MaxTurns { text: last_text };
        }

        messages.push(ChatMessage::assistant(
            response
                .content
                .clone()
                .filter(|text| !text.trim().is_empty()),
            response.tool_calls.clone(),
        ));

        let mut tool_results: Vec<ChatMessage> = Vec::new();
        // Set when a submit_sql attempt fails; holds the latest failed SQL
        // and its error message.
        let mut repair_failure: Option<(String, String)> = None;

        for call in &response.tool_calls {
            let parsed = match parse_tool_arguments(&call.name, &call.arguments) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let message = err.to_string();
                    on_event(AgentEvent::ToolCall {
                        tool: call.name.clone(),
                        summary: format!("参数错误: {message}"),
                    });
                    tool_results.push(ChatMessage::tool(
                        &call.id,
                        format!("工具参数错误: {message}"),
                    ));
                    continue;
                }
            };

            match parsed {
                ToolArgs::ListViews => {
                    on_event(AgentEvent::ToolCall {
                        tool: TOOL_LIST_VIEWS.to_string(),
                        summary: "列出全部挂载视图".to_string(),
                    });
                    let result = match runtime.list_views() {
                        Ok(result) => result,
                        Err(err) => format!("执行失败: {err}"),
                    };
                    tool_results.push(ChatMessage::tool(&call.id, result));
                }
                ToolArgs::DescribeView { view } => {
                    on_event(AgentEvent::ToolCall {
                        tool: TOOL_DESCRIBE_VIEW.to_string(),
                        summary: format!("查看 {view} 的结构"),
                    });
                    let result = match runtime.describe_view(&view) {
                        Ok(result) => result,
                        Err(err) => format!("执行失败: {err}"),
                    };
                    tool_results.push(ChatMessage::tool(&call.id, result));
                }
                ToolArgs::SubmitSql { sql } => {
                    on_event(AgentEvent::ToolCall {
                        tool: TOOL_SUBMIT_SQL.to_string(),
                        summary: "提交最终 SQL".to_string(),
                    });
                    on_event(AgentEvent::SqlSubmitted { sql: sql.clone() });

                    // Read-only enforcement happens before the runtime sees
                    // the SQL; a violation is fed into the repair loop.
                    let execution = if is_readonly_sql(&sql) {
                        runtime.submit_sql(&sql)
                    } else {
                        Err(format!(
                            "SQL 校验失败：只允许单条只读 SELECT/WITH/FROM 查询，拒绝执行写操作或非查询语句: {sql}"
                        ))
                    };

                    match execution {
                        Ok(result_text) => {
                            let elapsed = started.elapsed();
                            on_event(AgentEvent::Done { elapsed });
                            on_event(AgentEvent::Summarizing);
                            let summary = summarize_results(client, question, &sql, &result_text);
                            return AgentOutcome::Sql { sql, summary };
                        }
                        Err(err) => {
                            tool_results
                                .push(ChatMessage::tool(&call.id, format!("SQL 执行失败: {err}")));
                            repair_failure = Some((sql, err));
                        }
                    }
                }
            }
        }

        if let Some((last_sql, error)) = repair_failure {
            if repairs >= MAX_REPAIRS {
                let message = format!(
                    "SQL 执行失败（修复 {MAX_REPAIRS} 次未成功）: {error}，可直接在下方编辑器修改后 Run"
                );
                on_event(AgentEvent::Failed {
                    message: message.clone(),
                });
                return AgentOutcome::Exhausted { last_sql, error };
            }
            repairs += 1;
            on_event(AgentEvent::ToolCall {
                tool: TOOL_SUBMIT_SQL.to_string(),
                summary: format!("SQL 执行失败，修复中 ({repairs}/{MAX_REPAIRS})"),
            });
            on_event(AgentEvent::Repairing {
                attempt: repairs as u32,
                message: summarize_error(&error),
            });
            // Feed the error back to the model as the tool result.
            messages.extend(tool_results);
            continue;
        }

        messages.extend(tool_results);
    }

    AgentOutcome::MaxTurns { text: last_text }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use serde_json::Value;

    use crate::llm::{AssistantMessage, ChatMessage, LlmClient, ToolCallRequest};
    use crate::types::{AgentConfig, AgentError, AgentEvent, AgentOutcome};

    struct FakeClient {
        responses: RefCell<VecDeque<Result<AssistantMessage, AgentError>>>,
        requests: RefCell<Vec<Vec<ChatMessage>>>,
        request_tools: RefCell<Vec<Value>>,
    }

    impl FakeClient {
        fn new(responses: Vec<AssistantMessage>) -> Self {
            Self {
                responses: RefCell::new(responses.into_iter().map(Ok).collect()),
                requests: RefCell::new(Vec::new()),
                request_tools: RefCell::new(Vec::new()),
            }
        }

        fn call_count(&self) -> usize {
            self.requests.borrow().len()
        }

        fn last_request(&self) -> Vec<ChatMessage> {
            self.requests.borrow().last().cloned().unwrap_or_default()
        }

        fn request_at(&self, index: usize) -> Vec<ChatMessage> {
            self.requests
                .borrow()
                .get(index)
                .cloned()
                .unwrap_or_default()
        }

        fn last_tools(&self) -> Value {
            self.request_tools
                .borrow()
                .last()
                .cloned()
                .unwrap_or(Value::Null)
        }
    }

    impl LlmClient for FakeClient {
        fn chat(
            &self,
            messages: &[ChatMessage],
            tools: &Value,
        ) -> Result<AssistantMessage, AgentError> {
            self.requests.borrow_mut().push(messages.to_vec());
            self.request_tools.borrow_mut().push(tools.clone());
            self.responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(AgentError::InvalidResponse("fake script exhausted".into())))
        }
    }

    #[derive(Default)]
    struct FakeRuntime {
        submit_results: RefCell<VecDeque<Result<String, String>>>,
        submitted: RefCell<Vec<String>>,
        described: RefCell<Vec<String>>,
        list_calls: RefCell<usize>,
    }

    impl FakeRuntime {
        fn with_submit_results(results: Vec<Result<String, String>>) -> Self {
            Self {
                submit_results: RefCell::new(results.into()),
                ..Self::default()
            }
        }
    }

    impl ToolRuntime for FakeRuntime {
        fn list_views(&mut self) -> Result<String, String> {
            *self.list_calls.borrow_mut() += 1;
            Ok("sales [CSV]\nusers [Parquet]".to_string())
        }

        fn describe_view(&mut self, view: &str) -> Result<String, String> {
            self.described.borrow_mut().push(view.to_string());
            Ok(format!("{view}: city VARCHAR, amount DOUBLE"))
        }

        fn submit_sql(&mut self, sql: &str) -> Result<String, String> {
            self.submitted.borrow_mut().push(sql.to_string());
            self.submit_results
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok("ok".to_string()))
        }
    }

    fn config() -> AgentConfig {
        AgentConfig {
            base_url: "http://localhost".to_string(),
            api_key: "test-key".to_string(),
            model: "test-model".to_string(),
            send_samples: false,
            custom_headers: Vec::new(),
        }
    }

    fn tool_response(name: &str, arguments: &str) -> AssistantMessage {
        AssistantMessage {
            content: None,
            tool_calls: vec![ToolCallRequest {
                id: "call_1".to_string(),
                name: name.to_string(),
                arguments: arguments.to_string(),
            }],
        }
    }

    fn text_response(text: &str) -> AssistantMessage {
        AssistantMessage {
            content: Some(text.to_string()),
            tool_calls: Vec::new(),
        }
    }

    fn run(
        client: &FakeClient,
        runtime: &mut FakeRuntime,
        events: &mut Vec<AgentEvent>,
    ) -> AgentOutcome {
        run_agent(
            client,
            runtime,
            &config(),
            &[],
            "销售额最高的城市？",
            |event| events.push(event),
        )
    }

    #[test]
    fn loop_happy_path() {
        let sql = "SELECT city, sum(amount) AS total FROM sales GROUP BY city ORDER BY total DESC LIMIT 5";
        let client = FakeClient::new(vec![
            tool_response("describe_view", r#"{"view":"sales"}"#),
            tool_response("submit_sql", &format!(r#"{{"sql":"{sql}"}}"#)),
        ]);
        let mut runtime = FakeRuntime::default();
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        assert_eq!(
            outcome,
            AgentOutcome::Sql {
                sql: sql.to_string(),
                summary: None,
            }
        );
        assert_eq!(&*runtime.described.borrow(), &["sales".to_string()]);
        assert_eq!(&*runtime.submitted.borrow(), &[sql.to_string()]);
        // Two ReAct rounds plus the post-query summary attempt (exhausted).
        assert_eq!(client.call_count(), 3);

        // The second request carries the describe_view result as a tool message.
        let request = client.request_at(1);
        assert_eq!(request[0].role, "system");
        assert_eq!(request[1].role, "user");
        assert!(
            request
                .iter()
                .any(|m| m.role == "assistant" && m.tool_calls.is_some())
        );
        let tool_msg = request.last().expect("tool result message");
        assert_eq!(tool_msg.role, "tool");
        assert_eq!(tool_msg.tool_call_id.as_deref(), Some("call_1"));
        assert!(
            tool_msg
                .content
                .as_deref()
                .unwrap()
                .contains("city VARCHAR")
        );

        // Event stream: Thinking -> ToolCall -> Thinking -> ToolCall -> SqlSubmitted -> Done -> Summarizing.
        assert!(matches!(events[0], AgentEvent::Thinking));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolCall { tool, .. } if tool == "describe_view"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::SqlSubmitted { sql: submitted } if submitted == sql
        )));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));
        assert!(matches!(events.last(), Some(AgentEvent::Summarizing)));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, AgentEvent::Thinking))
                .count(),
            2
        );
    }

    #[test]
    fn loop_repair_once() {
        let bad_sql = "SELECT moth(date) FROM sales";
        let good_sql = "SELECT month(date) FROM sales";
        let client = FakeClient::new(vec![
            tool_response("submit_sql", &format!(r#"{{"sql":"{bad_sql}"}}"#)),
            tool_response("submit_sql", &format!(r#"{{"sql":"{good_sql}"}}"#)),
        ]);
        let mut runtime = FakeRuntime::with_submit_results(vec![
            Err("Binder Error: column \"moth\" does not exist".to_string()),
            Ok("ok".to_string()),
        ]);
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        assert_eq!(
            outcome,
            AgentOutcome::Sql {
                sql: good_sql.to_string(),
                summary: None,
            }
        );
        assert_eq!(
            &*runtime.submitted.borrow(),
            &[bad_sql.to_string(), good_sql.to_string()]
        );
        assert_eq!(client.call_count(), 3);

        // The repair request (second request) feeds the DuckDB error back as
        // a tool message; the third request is the best-effort summary.
        let request = client.request_at(1);
        let tool_msg = request.last().expect("tool error message");
        assert_eq!(tool_msg.role, "tool");
        assert!(
            tool_msg
                .content
                .as_deref()
                .unwrap()
                .contains("column \"moth\" does not exist")
        );
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolCall { summary, .. } if summary.contains("修复中 (1/2)")
        )));
    }

    #[test]
    fn repair_status_flow_emits_attempt_events() {
        let sql1 = "SELECT moth(date) FROM sales";
        let sql2 = "SELECT day(date) FROM sales";
        let sql3 = "SELECT month(date) FROM sales";
        let client = FakeClient::new(vec![
            tool_response("submit_sql", &format!(r#"{{"sql":"{sql1}"}}"#)),
            tool_response("submit_sql", &format!(r#"{{"sql":"{sql2}"}}"#)),
            tool_response("submit_sql", &format!(r#"{{"sql":"{sql3}"}}"#)),
        ]);
        let mut runtime = FakeRuntime::with_submit_results(vec![
            Err("Binder Error:\n  column \"moth\"\ndoes not exist".to_string()),
            Err("Binder Error: column \"day\" does not exist".to_string()),
            Ok("ok".to_string()),
        ]);
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        assert_eq!(
            outcome,
            AgentOutcome::Sql {
                sql: sql3.to_string(),
                summary: None,
            }
        );
        let repairs: Vec<(u32, String)> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Repairing { attempt, message } => Some((*attempt, message.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(repairs.len(), 2);
        assert_eq!(repairs[0].0, 1);
        assert_eq!(repairs[0].1, "Binder Error: column \"moth\" does not exist");
        assert_eq!(repairs[1].0, 2);
        assert!(repairs[1].1.contains("column \"day\" does not exist"));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));
        assert!(matches!(events.last(), Some(AgentEvent::Summarizing)));
    }

    #[test]
    fn loop_repair_exhausted() {
        let sql1 = "SELECT bad_col_1 FROM sales";
        let sql2 = "SELECT bad_col_2 FROM sales";
        let sql3 = "SELECT bad_col_3 FROM sales";
        let client = FakeClient::new(vec![
            tool_response("submit_sql", &format!(r#"{{"sql":"{sql1}"}}"#)),
            tool_response("submit_sql", &format!(r#"{{"sql":"{sql2}"}}"#)),
            tool_response("submit_sql", &format!(r#"{{"sql":"{sql3}"}}"#)),
        ]);
        let mut runtime = FakeRuntime::with_submit_results(vec![
            Err("error 1".to_string()),
            Err("error 2".to_string()),
            Err("error 3".to_string()),
        ]);
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        assert_eq!(
            outcome,
            AgentOutcome::Exhausted {
                last_sql: sql3.to_string(),
                error: "error 3".to_string(),
            }
        );
        assert_eq!(
            &*runtime.submitted.borrow(),
            &[sql1.to_string(), sql2.to_string(), sql3.to_string()]
        );
        assert_eq!(client.call_count(), 3);
        assert!(matches!(events.last(), Some(AgentEvent::Failed { .. })));
    }

    #[test]
    fn loop_max_turns() {
        let mut responses: Vec<AssistantMessage> = (0..MAX_TURNS)
            .map(|i| {
                let mut response = tool_response("describe_view", r#"{"view":"sales"}"#);
                if i == MAX_TURNS - 1 {
                    response.content = Some("无法确定，请补充更多信息".to_string());
                }
                response
            })
            .collect();
        assert_eq!(responses.len(), 8);

        let client = FakeClient::new(std::mem::take(&mut responses));
        let mut runtime = FakeRuntime::default();
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        assert_eq!(
            outcome,
            AgentOutcome::MaxTurns {
                text: "无法确定，请补充更多信息".to_string()
            }
        );
        assert_eq!(client.call_count(), MAX_TURNS);
        assert_eq!(runtime.described.borrow().len(), MAX_TURNS);
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolCall { tool, .. } if tool == "describe_view"
        )));
        assert!(
            events
                .iter()
                .filter(|e| matches!(e, AgentEvent::Thinking))
                .count()
                == MAX_TURNS
        );
    }

    #[test]
    fn loop_text_only_reply_is_max_turns_without_done() {
        let client = FakeClient::new(vec![text_response("我觉得你可以自己写 SQL")]);
        let mut runtime = FakeRuntime::default();
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        assert_eq!(
            outcome,
            AgentOutcome::MaxTurns {
                text: "我觉得你可以自己写 SQL".to_string()
            }
        );
        assert_eq!(client.call_count(), 1);
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));
    }

    #[test]
    fn loop_reject_non_readonly() {
        let write_sql = "DELETE FROM sales";
        let good_sql = "SELECT * FROM sales";
        let client = FakeClient::new(vec![
            tool_response("submit_sql", &format!(r#"{{"sql":"{write_sql}"}}"#)),
            tool_response("submit_sql", &format!(r#"{{"sql":"{good_sql}"}}"#)),
        ]);
        let mut runtime = FakeRuntime::default();
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        assert_eq!(
            outcome,
            AgentOutcome::Sql {
                sql: good_sql.to_string(),
                summary: None,
            }
        );
        // The write statement was never passed to the runtime.
        assert_eq!(&*runtime.submitted.borrow(), &[good_sql.to_string()]);
        assert_eq!(client.call_count(), 3);

        // The second request carries the read-only rejection as a tool
        // message; the third is the best-effort summary call.
        let request = client.request_at(1);
        let tool_msg = request.last().expect("tool error message");
        assert_eq!(tool_msg.role, "tool");
        let content = tool_msg.content.as_deref().unwrap();
        assert!(content.contains("只读"), "{content}");
        assert!(content.contains(write_sql), "{content}");
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::SqlSubmitted { sql } if sql == write_sql
        )));
    }

    #[test]
    fn submit_sql_terminates() {
        let sql = "SELECT count(*) FROM sales";
        let client = FakeClient::new(vec![tool_response(
            "submit_sql",
            &format!(r#"{{"sql":"{sql}"}}"#),
        )]);
        let mut runtime = FakeRuntime::default();
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        assert_eq!(
            outcome,
            AgentOutcome::Sql {
                sql: sql.to_string(),
                summary: None,
            }
        );
        // One ReAct round plus the best-effort summary call: submit_sql stops
        // the loop without asking for another tool-selection turn.
        assert_eq!(client.call_count(), 2, "submit_sql must stop the loop");
        assert_eq!(runtime.submitted.borrow().len(), 1);
        let summary_request = client.last_request();
        assert_eq!(summary_request.len(), 2);
        assert_eq!(summary_request[0].role, "system");
        assert_eq!(summary_request[1].role, "user");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));
        assert!(matches!(events.last(), Some(AgentEvent::Summarizing)));
    }

    #[test]
    fn loop_network_error_returns_error() {
        let client = FakeClient {
            responses: RefCell::new(VecDeque::from([Err(AgentError::Unauthorized)])),
            requests: RefCell::new(Vec::new()),
            request_tools: RefCell::new(Vec::new()),
        };
        let mut runtime = FakeRuntime::default();
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        match outcome {
            AgentOutcome::Error { message } => assert!(message.contains("401"), "{message}"),
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(matches!(events.last(), Some(AgentEvent::Failed { .. })));
    }

    #[test]
    fn loop_dispatches_list_views_and_parse_errors() {
        let client = FakeClient::new(vec![
            tool_response("list_views", "{}"),
            tool_response("describe_view", "not json"),
            tool_response("submit_sql", r#"{"sql":"SELECT 1"}"#),
        ]);
        let mut runtime = FakeRuntime::default();
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        assert_eq!(
            outcome,
            AgentOutcome::Sql {
                sql: "SELECT 1".to_string(),
                summary: None,
            }
        );
        assert_eq!(*runtime.list_calls.borrow(), 1);
        // Three ReAct rounds plus the best-effort summary call.
        assert_eq!(client.call_count(), 4);

        // Parse errors were fed back as tool messages, not treated as fatal.
        let request = client.request_at(2);
        assert!(request.iter().any(|m| {
            m.role == "tool"
                && m.content
                    .as_deref()
                    .is_some_and(|content| content.contains("不是合法 JSON"))
        }));
    }

    #[test]
    fn submit_success_returns_result_summary() {
        let sql = "SELECT city, sum(amount) AS total FROM sales GROUP BY city";
        let client = FakeClient::new(vec![
            tool_response("submit_sql", &format!(r#"{{"sql":"{sql}"}}"#)),
            text_response("该表共 3 行，上海最高"),
        ]);
        let mut runtime = FakeRuntime::with_submit_results(vec![Ok(
            "city,amount\n上海,10\n北京,5\n广州,3".to_string(),
        )]);
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        match outcome {
            AgentOutcome::Sql {
                sql: got_sql,
                summary,
            } => {
                assert_eq!(got_sql, sql);
                assert_eq!(summary.as_deref(), Some("该表共 3 行，上海最高"));
            }
            other => panic!("expected Sql, got {other:?}"),
        }
        assert_eq!(client.call_count(), 2);
        let request = client.last_request();
        assert_eq!(request[0].role, "system");
        assert_eq!(request[1].role, "user");
        let prompt = request[1].content.as_deref().unwrap();
        assert!(prompt.contains(sql), "{prompt}");
        assert!(prompt.contains("city,amount\n上海,10"), "{prompt}");
        assert_eq!(client.last_tools(), Value::Array(vec![]));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { .. })));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Summarizing)));
    }

    #[test]
    fn summary_failure_does_not_fail_run() {
        let sql = "SELECT count(*) FROM sales";
        let client = FakeClient::new(vec![tool_response(
            "submit_sql",
            &format!(r#"{{"sql":"{sql}"}}"#),
        )]);
        let mut runtime =
            FakeRuntime::with_submit_results(vec![Ok("count\n42\n（共 1 行）".to_string())]);
        let mut events = Vec::new();

        let outcome = run(&client, &mut runtime, &mut events);

        match outcome {
            AgentOutcome::Sql {
                sql: got_sql,
                summary,
            } => {
                assert_eq!(got_sql, sql);
                assert_eq!(summary, None);
            }
            other => panic!("expected Sql, got {other:?}"),
        }
        assert_eq!(client.call_count(), 2);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AgentEvent::Failed { .. })),
            "{events:?}"
        );
        assert!(matches!(events.last(), Some(AgentEvent::Summarizing)));
    }
}
