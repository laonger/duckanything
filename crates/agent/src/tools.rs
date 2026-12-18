//! OpenAI function-calling tool definitions and argument parsing.
//!
//! The three tools mirror design §4.1: `list_views`, `describe_view`, and the
//! terminal `submit_sql`. Everything here is pure (JSON schema + parsing), so
//! it can be unit-tested without network or engine access.

use serde_json::{Value, json};

use crate::types::AgentError;

pub const TOOL_LIST_VIEWS: &str = "list_views";
pub const TOOL_DESCRIBE_VIEW: &str = "describe_view";
pub const TOOL_SUBMIT_SQL: &str = "submit_sql";

/// Returns the `tools` array for an OpenAI-compatible chat completion request.
pub fn tool_schemas() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": TOOL_LIST_VIEWS,
                "description": "列出当前所有已挂载的视图名及其数据格式。",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": TOOL_DESCRIBE_VIEW,
                "description": "查看指定视图的列名、类型以及前 3 行样例数据。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "view": {
                            "type": "string",
                            "description": "要查看结构的视图名（必须是已挂载视图）"
                        }
                    },
                    "required": ["view"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": TOOL_SUBMIT_SQL,
                "description": "提交最终的只读 SELECT SQL。这是终止工具：执行成功即结束，执行失败会返回错误供修复。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "sql": {
                            "type": "string",
                            "description": "单条只读 SELECT SQL（DuckDB 方言），不要包含写操作"
                        }
                    },
                    "required": ["sql"]
                }
            }
        }
    ])
}

/// A function call as reported by the model: tool name plus raw JSON arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub name: String,
    pub arguments: String,
}

impl ToolCall {
    pub fn new(name: impl Into<String>, arguments: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    /// Parses and validates this call's arguments.
    pub fn parse(&self) -> Result<ToolArgs, AgentError> {
        parse_tool_arguments(&self.name, &self.arguments)
    }
}

/// Validated tool arguments for each supported tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolArgs {
    ListViews,
    DescribeView { view: String },
    SubmitSql { sql: String },
}

/// Parses the raw JSON `arguments` string of a tool call.
///
/// Arguments that are missing, malformed, of the wrong type, empty, or refer
/// to an unknown tool produce a readable [`AgentError::ToolArgs`].
pub fn parse_tool_arguments(name: &str, arguments: &str) -> Result<ToolArgs, AgentError> {
    let trimmed = arguments.trim();
    match name {
        TOOL_LIST_VIEWS => {
            if trimmed.is_empty() || trimmed == "null" {
                return Ok(ToolArgs::ListViews);
            }
            parse_object(name, trimmed)?;
            Ok(ToolArgs::ListViews)
        }
        TOOL_DESCRIBE_VIEW => {
            let value = parse_object(name, trimmed)?;
            let view = required_string(name, &value, "view")?;
            Ok(ToolArgs::DescribeView { view })
        }
        TOOL_SUBMIT_SQL => {
            let value = parse_object(name, trimmed)?;
            let sql = required_string(name, &value, "sql")?;
            Ok(ToolArgs::SubmitSql { sql })
        }
        other => Err(AgentError::ToolArgs(format!(
            "未知工具 '{other}'（可用工具：{TOOL_LIST_VIEWS}, {TOOL_DESCRIBE_VIEW}, {TOOL_SUBMIT_SQL}）"
        ))),
    }
}

fn parse_object(name: &str, trimmed: &str) -> Result<Value, AgentError> {
    if trimmed.is_empty() {
        return Err(AgentError::ToolArgs(format!(
            "{name} 的 arguments 为空，期望 JSON 对象"
        )));
    }
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|e| AgentError::ToolArgs(format!("{name} 的 arguments 不是合法 JSON: {e}")))?;
    if !value.is_object() {
        return Err(AgentError::ToolArgs(format!(
            "{name} 的 arguments 必须是 JSON 对象"
        )));
    }
    Ok(value)
}

fn required_string(tool: &str, args: &Value, field: &str) -> Result<String, AgentError> {
    let value = args
        .get(field)
        .ok_or_else(|| AgentError::ToolArgs(format!("{tool} 缺少必需参数 '{field}'")))?;
    let text = value
        .as_str()
        .ok_or_else(|| AgentError::ToolArgs(format!("{tool} 参数 '{field}' 必须是字符串")))?;
    if text.trim().is_empty() {
        return Err(AgentError::ToolArgs(format!(
            "{tool} 参数 '{field}' 不能为空"
        )));
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_schemas() {
        assert_eq!(TOOL_LIST_VIEWS, "list_views");
        assert_eq!(TOOL_DESCRIBE_VIEW, "describe_view");
        assert_eq!(TOOL_SUBMIT_SQL, "submit_sql");

        let schemas = super::tool_schemas();
        let arr = schemas.as_array().expect("tool schemas must be an array");
        assert_eq!(arr.len(), 3);

        let names: Vec<&str> = arr
            .iter()
            .map(|s| s["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["list_views", "describe_view", "submit_sql"]);

        for schema in arr {
            assert_eq!(schema["type"], "function");
            assert_eq!(schema["function"]["parameters"]["type"], "object");
            assert!(
                !schema["function"]["description"]
                    .as_str()
                    .unwrap_or("")
                    .is_empty()
            );
        }

        // list_views: no parameters.
        let list_params = &arr[0]["function"]["parameters"];
        assert!(list_params["properties"].as_object().unwrap().is_empty());
        assert!(list_params.get("required").is_none());

        // describe_view: requires a string `view`.
        let describe_params = &arr[1]["function"]["parameters"];
        assert_eq!(describe_params["properties"]["view"]["type"], "string");
        assert_eq!(describe_params["required"], json!(["view"]));

        // submit_sql: requires a string `sql`.
        let submit_params = &arr[2]["function"]["parameters"];
        assert_eq!(submit_params["properties"]["sql"]["type"], "string");
        assert_eq!(submit_params["required"], json!(["sql"]));
    }

    #[test]
    fn tool_args_parse() {
        // Valid inputs.
        assert_eq!(
            parse_tool_arguments("list_views", "").unwrap(),
            ToolArgs::ListViews
        );
        assert_eq!(
            parse_tool_arguments("list_views", "{}").unwrap(),
            ToolArgs::ListViews
        );
        assert_eq!(
            parse_tool_arguments("list_views", "null").unwrap(),
            ToolArgs::ListViews
        );
        assert_eq!(
            parse_tool_arguments("describe_view", r#"{"view":"sales"}"#).unwrap(),
            ToolArgs::DescribeView {
                view: "sales".to_string()
            }
        );
        assert_eq!(
            parse_tool_arguments("submit_sql", r#"{"sql":"SELECT 1"}"#).unwrap(),
            ToolArgs::SubmitSql {
                sql: "SELECT 1".to_string()
            }
        );

        // ToolCall wrapper delegates to the same parser.
        let call = ToolCall::new("describe_view", r#"{"view":"shop_items"}"#);
        assert_eq!(
            call.parse().unwrap(),
            ToolArgs::DescribeView {
                view: "shop_items".to_string()
            }
        );

        // Invalid / missing inputs produce readable errors.
        let err = parse_tool_arguments("unknown", "{}").unwrap_err();
        assert!(err.to_string().contains("未知工具"), "{err}");
        assert!(matches!(err, AgentError::ToolArgs(_)));

        let err = parse_tool_arguments("describe_view", "not json").unwrap_err();
        assert!(err.to_string().contains("JSON"), "{err}");

        let err = parse_tool_arguments("describe_view", "[]").unwrap_err();
        assert!(err.to_string().contains("JSON 对象"), "{err}");

        let err = parse_tool_arguments("describe_view", "{}").unwrap_err();
        assert!(err.to_string().contains("view"), "{err}");

        let err = parse_tool_arguments("describe_view", "").unwrap_err();
        assert!(err.to_string().contains("view"), "{err}");

        let err = parse_tool_arguments("describe_view", r#"{"view":123}"#).unwrap_err();
        assert!(err.to_string().contains("必须是字符串"), "{err}");

        let err = parse_tool_arguments("describe_view", r#"{"view":"  "}"#).unwrap_err();
        assert!(err.to_string().contains("不能为空"), "{err}");

        let err = parse_tool_arguments("submit_sql", "{}").unwrap_err();
        assert!(err.to_string().contains("sql"), "{err}");

        let err = parse_tool_arguments("submit_sql", r#"{"sql":""}"#).unwrap_err();
        assert!(err.to_string().contains("不能为空"), "{err}");
    }
}
