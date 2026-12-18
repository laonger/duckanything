//! System prompt builder for the ReAct agent.
//!
//! Pure functions only: given the mounted views, the sample-data privacy flag
//! and the current date, produce the Chinese system prompt described in
//! design §6. Samples are only included when `send_samples` is true and are
//! capped at the first 3 rows per view.

/// A view exposed to the model, with optional pre-rendered sample rows.
///
/// Rendering rows to strings is the caller's job (for example the GUI formats
/// them from the engine's sample values), which keeps this crate free of
/// engine/DuckDB types.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptView {
    pub name: String,
    pub samples: Vec<String>,
}

impl PromptView {
    /// Creates a view with no sample rows.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            samples: Vec::new(),
        }
    }

    /// Creates a view with pre-rendered sample rows (included only when
    /// `send_samples` is enabled, capped at the first 3 rows).
    pub fn with_samples(name: impl Into<String>, samples: Vec<String>) -> Self {
        Self {
            name: name.into(),
            samples,
        }
    }
}

/// Maximum number of sample rows included per view in the prompt.
pub const MAX_SAMPLES_PER_VIEW: usize = 3;

/// Hint injected when no views are mounted (design §8).
pub const NO_VIEWS_HINT: &str = "无挂载视图，请提示用户先添加数据源。";

/// Current local date (`YYYY-MM-DD`), injected so the model can resolve
/// relative expressions like "上个月".
pub fn today_string() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// Builds the Chinese system prompt.
///
/// `today` is passed in explicitly (use [`today_string`] in production) so
/// tests are deterministic.
pub fn build_system_prompt(views: &[PromptView], send_samples: bool, today: &str) -> String {
    let mut prompt = String::new();
    prompt.push_str(
        "你是 DuckAnything 的数据查询助手。用户会用自然语言提问，你的任务是通过工具了解表结构，最终提交一条可在 DuckDB 执行的只读 SELECT SQL。\n\n",
    );
    prompt.push_str(&format!("当前日期：{today}\n\n"));

    if views.is_empty() {
        prompt.push_str("已挂载视图：\n");
        prompt.push_str(&format!("- {NO_VIEWS_HINT}\n\n"));
    } else {
        prompt.push_str("已挂载视图（只能使用以下视图名）：\n");
        for view in views {
            prompt.push_str(&format!("- {}\n", view.name));
        }
        prompt.push('\n');
    }

    if send_samples && !views.is_empty() {
        prompt.push_str(&format!(
            "视图样例（每个视图最多前 {MAX_SAMPLES_PER_VIEW} 行）：\n"
        ));
        let mut any_samples = false;
        for view in views {
            let samples: Vec<&String> = view.samples.iter().take(MAX_SAMPLES_PER_VIEW).collect();
            if samples.is_empty() {
                continue;
            }
            any_samples = true;
            prompt.push_str(&format!("{}:\n", view.name));
            for row in samples {
                prompt.push_str(&format!("  {}\n", row.trim_end()));
            }
        }
        if !any_samples {
            prompt.push_str("（无样例数据）\n");
        }
        prompt.push('\n');
    }

    prompt.push_str(
        "规则：\n\
1. 只生成单条 SELECT 语句；禁止任何写操作（INSERT/UPDATE/CREATE…）。\n\
2. 只使用 list_views 中列出的视图名，不要臆造表或列。\n\
3. 不确定列结构时，先用 describe_view 查看，不要猜。\n\
4. 方言为 DuckDB（可用 date_trunc、strftime 等函数）。\n\
5. 思考清楚再行动：先明确问题涉及哪些视图与过滤条件，再查结构，最后提交。\n\
6. 通过 submit_sql 工具提交最终 SQL，不要在文本里输出 SQL。",
    );
    prompt
}

/// Builds the user message for the post-query summary call. The model sees
/// the original question, the executed SQL and the rendered result text, and
/// is asked for a short Chinese summary that sticks to the data.
pub fn build_summary_prompt(question: &str, sql: &str, result_text: &str) -> String {
    format!(
        "用户问题：{question}\n\n已执行的 SQL：\n{sql}\n\n查询结果：\n{result_text}\n\n\
请用不超过 3 句中文总结这份数据的关键信息（行数、关键数值、趋势或异常），不要复述 SQL，不要编造数据中不存在的数字。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: &str = "2026-12-18";

    #[test]
    fn prompt_views_injection() {
        let views = vec![PromptView::new("sales"), PromptView::new("users")];
        let prompt = build_system_prompt(&views, false, TODAY);
        assert!(prompt.contains("- sales"));
        assert!(prompt.contains("- users"));
        assert!(!prompt.contains("无挂载视图"));
        assert!(prompt.contains("submit_sql"));
        assert!(prompt.contains("DuckDB"));

        let empty = build_system_prompt(&[], false, TODAY);
        assert!(empty.contains("无挂载视图"));
        assert!(empty.contains("请提示用户先添加数据源"));
        assert!(!empty.contains("- sales"));
    }

    #[test]
    fn prompt_date_injection() {
        let prompt = build_system_prompt(&[], false, TODAY);
        assert!(prompt.contains("2026-12-18"));

        let today = today_string();
        assert_eq!(today.len(), 10, "expected YYYY-MM-DD, got {today:?}");
        let prompt_now = build_system_prompt(&[], false, &today);
        assert!(prompt_now.contains(&today));
    }

    #[test]
    fn summary_prompt_contains_question_sql_result_and_rules() {
        let prompt = build_summary_prompt(
            "销售额最高的城市？",
            "SELECT city, sum(amount) FROM sales GROUP BY city",
            "city | total\n上海 | 100\n（共 1 行）",
        );
        assert!(prompt.contains("销售额最高的城市？"));
        assert!(prompt.contains("SELECT city, sum(amount) FROM sales GROUP BY city"));
        assert!(prompt.contains("上海 | 100"));
        assert!(prompt.contains("不超过 3 句中文"));
        assert!(prompt.contains("不要复述 SQL"));
        assert!(prompt.contains("不要编造数据中不存在的数字"));
    }

    #[test]
    fn prompt_samples_gate() {
        let views = vec![
            PromptView::with_samples(
                "sales",
                (1..=5)
                    .map(|i| format!("row-{i}: city=城市{i}, amount={i}00"))
                    .collect(),
            ),
            PromptView::with_samples("users", vec!["row-u1: id=1, name=Alice".to_string()]),
        ];

        let without = build_system_prompt(&views, false, TODAY);
        assert!(!without.contains("视图样例"));
        assert!(!without.contains("row-1"));
        assert!(!without.contains("row-u1"));
        assert!(without.contains("- sales"));

        let with = build_system_prompt(&views, true, TODAY);
        assert!(with.contains("视图样例"));
        assert!(with.contains("row-1"));
        assert!(with.contains("row-2"));
        assert!(with.contains("row-3"));
        assert!(!with.contains("row-4"));
        assert!(!with.contains("row-5"));
        assert!(with.contains("row-u1"));
        assert!(with.contains("sales:"));
        assert!(with.contains("users:"));
    }
}
