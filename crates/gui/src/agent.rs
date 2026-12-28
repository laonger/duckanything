//! Agent panel: natural-language question box, live status line and the
//! "Agent 设置" dialog (design §5.1 / §5.2).
//!
//! The pure decision/formatting layer lives at the top of this file and is
//! unit-tested without GPUI. The `impl AppState` block at the bottom wires it
//! to the GPUI widgets and to the shared SQL execution pipeline.

use std::collections::BTreeMap;
use std::sync::Arc;

use duckanything_agent::{
    AgentConfig, AgentEvent, AgentOutcome, MAX_REPAIRS, OpenAiCompatClient, PromptView,
    ToolRuntime, error_copy, run_agent,
};
use duckanything_core::engine::{DescribeResult, Engine, FileFormat};
use duckanything_core::format::{QueryResult, cell_to_string};
use duckanything_core::security::is_readonly_sql;
use gpui_kit::base::SelectableText;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, TextStyleRefinement, Window, div, px, rems, rgb, rgba,
};
use rust_i18n::t;

use crate::agent_config::{is_configured, save};
use crate::{AppState, BG_DIALOG, BG_EDITOR, TEXT, TEXT_ERROR, TEXT_MUTED, layout};

/// Guide-state copy shown while Base URL or Model is missing.
pub(crate) fn guide_text() -> String {
    t!("agent.guide_text").to_string()
}

/// Status line copy when the user asks before mounting any data source.
pub(crate) fn no_views_text() -> String {
    t!("agent.no_views").to_string()
}

/// Status line copy for an empty question submission.
pub(crate) fn empty_question_text() -> String {
    t!("agent.empty_question").to_string()
}

/// Translated field label (same styling as `crate::field_label`, which only
/// accepts `&'static str`).
fn field_label(text: impl IntoElement) -> impl IntoElement {
    div().text_xs().text_color(rgb(TEXT_MUTED)).child(text)
}

/// Green used for successful agent status lines.
const TEXT_SUCCESS: u32 = 0x4ec97a;

/// Which widget currently owns the keyboard shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusArea {
    /// The "询问 Agent" multi-line input.
    AgentAsk,
    /// The "SQL 命令" editor.
    SqlEditor,
    /// Anything else (buttons, dialogs, results...). Only constructed in
    /// tests; the two editors above are the only production sources of the
    /// secondary-Enter event.
    #[allow(dead_code)]
    Other,
}

/// Action selected by the ⌘⏎ (secondary-Enter) shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShortcutAction {
    AskAgent,
    RunSql,
    None,
}

/// Focus-scoped ⌘⏎ routing decision (pure, unit-tested).
///
/// GPUI key handling: both `TextareaState`s emit `InputEvent::PressEnter {
/// secondary: true, .. }` *only while focused* (a secondary Enter never
/// inserts a newline). Each editor subscribes to its own input and calls
/// [`AppState::handle_cmd_enter`] with its [`FocusArea`], so only the focused
/// editor responds — there is no global binding that could double-fire.
/// This decision function is the shared routing table used by that handler.
pub(crate) fn route_cmd_enter(focus: FocusArea, secondary: bool) -> ShortcutAction {
    if !secondary {
        return ShortcutAction::None;
    }
    match focus {
        FocusArea::AgentAsk => ShortcutAction::AskAgent,
        FocusArea::SqlEditor => ShortcutAction::RunSql,
        FocusArea::Other => ShortcutAction::None,
    }
}

/// Result of attempting to submit a question (pure decision).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubmitDecision {
    /// Spawn the agent loop.
    Send,
    /// Guide the user to the settings dialog (not configured).
    Guided,
    /// No mounted views: tell the user to add a data source, no LLM call.
    NoViews,
    /// The question text is blank.
    Empty,
    /// The agent loop is already running (loading guard, ignores duplicates).
    Busy,
}

/// Decides what a question submission should do.
pub(crate) fn decide_submit(
    configured: bool,
    running: bool,
    has_views: bool,
    question: &str,
) -> SubmitDecision {
    if !configured {
        return SubmitDecision::Guided;
    }
    if running {
        return SubmitDecision::Busy;
    }
    if question.trim().is_empty() {
        return SubmitDecision::Empty;
    }
    if !has_views {
        return SubmitDecision::NoViews;
    }
    SubmitDecision::Send
}

/// The question input is disabled while unconfigured (guide state) or while
/// the agent loop is running (loading guard). The SQL editor is unaffected.
pub(crate) fn input_disabled(cfg: &AgentConfig, running: bool) -> bool {
    !is_configured(cfg) || running
}

/// Text for the status line given the panel state. Unconfigured always wins
/// so the guide copy stays visible until settings are saved.
pub(crate) fn status_line(configured: bool, running: bool, status: Option<&str>) -> String {
    if !configured {
        return guide_text();
    }
    match status {
        Some(text) => text.to_string(),
        None if running => status_text_for_event(&AgentEvent::Thinking),
        None => String::new(),
    }
}

/// Visual tone of a status line, derived from its leading marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatusTone {
    Muted,
    Error,
    Success,
}

pub(crate) fn status_tone(line: &str) -> StatusTone {
    if line.starts_with('✕') {
        StatusTone::Error
    } else if line.starts_with('✓') {
        StatusTone::Success
    } else {
        StatusTone::Muted
    }
}

fn status_color_for(line: &str) -> u32 {
    match status_tone(line) {
        StatusTone::Error => TEXT_ERROR,
        StatusTone::Success => TEXT_SUCCESS,
        StatusTone::Muted => TEXT_MUTED,
    }
}

/// Maps one [`AgentEvent`] to the single-line status text.
pub(crate) fn status_text_for_event(event: &AgentEvent) -> String {
    match event {
        AgentEvent::Thinking => t!("agent.status_thinking").to_string(),
        AgentEvent::ToolCall { tool, summary } => match tool.as_str() {
            "describe_view" => t!("agent.status_tool_progress", summary = summary).to_string(),
            "list_views" => t!("agent.status_list_views").to_string(),
            "submit_sql" if summary.starts_with("SQL 执行失败") => format!("⟳ {summary}…"),
            "submit_sql" => t!("agent.status_submit_sql").to_string(),
            _ => format!("⟳ {summary}"),
        },
        AgentEvent::Repairing { attempt, message } => {
            if message.is_empty() {
                t!("agent.status_repair", attempt = attempt).to_string()
            } else {
                t!(
                    "agent.status_repair_message",
                    attempt = attempt,
                    message = message
                )
                .to_string()
            }
        }
        AgentEvent::SqlSubmitted { .. } => t!("agent.status_sql_submitted").to_string(),
        AgentEvent::Failed { message } => format!("✕ {message}"),
        AgentEvent::Done { elapsed } => t!(
            "agent.status_done",
            elapsed = format!("{:.1}", elapsed.as_secs_f64())
        )
        .to_string(),
        AgentEvent::Summarizing => t!("agent.status_summarizing").to_string(),
    }
}

/// Appends one step to the collapsible process log, skipping a line that is
/// identical to the previous one (e.g. the `Done` event followed by the
/// outcome carrying the same status text).
pub(crate) fn record_step(steps: &mut Vec<String>, line: String) {
    if steps.last() != Some(&line) {
        steps.push(line);
    }
}

/// Pure description of what applying an [`AgentOutcome`] does to the UI.
///
/// `apply_agent_outcome` executes exactly these effects, so the tests cover
/// the editor write / auto-run decision without constructing GPUI state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct OutcomeEffects {
    /// SQL written into the "SQL 命令" editor (if any).
    pub editor_sql: Option<String>,
    /// Run the SQL through the same pipeline as the hand-written Run button.
    pub auto_run: bool,
    /// Replacement status-line text (`None` keeps the last event's text, e.g.
    /// the `Done` line with elapsed time).
    pub status: Option<String>,
    /// Error notification text (toast).
    pub notification: Option<String>,
    /// Show the "重试" button.
    pub show_retry: bool,
    /// Optional Chinese summary of the query result (shown under the status).
    pub summary: Option<String>,
}

pub(crate) fn outcome_effects(outcome: &AgentOutcome) -> OutcomeEffects {
    match outcome {
        AgentOutcome::Sql { sql, summary } => OutcomeEffects {
            editor_sql: Some(sql.clone()),
            auto_run: true,
            status: None,
            notification: None,
            show_retry: false,
            summary: summary.clone(),
        },
        AgentOutcome::Exhausted { last_sql, error } => OutcomeEffects {
            editor_sql: Some(last_sql.clone()),
            auto_run: false,
            status: Some(t!("agent.exhausted", repairs = MAX_REPAIRS, error = error).to_string()),
            notification: None,
            show_retry: false,
            summary: None,
        },
        AgentOutcome::MaxTurns { text } => {
            let trimmed = text.trim();
            let status = if trimmed.is_empty() {
                t!("agent.max_turns_no_sql").to_string()
            } else {
                t!("agent.max_turns_no_sql_detail", text = trimmed).to_string()
            };
            OutcomeEffects {
                editor_sql: None,
                auto_run: false,
                status: Some(status),
                notification: None,
                show_retry: true,
                summary: None,
            }
        }
        AgentOutcome::Error { message } => OutcomeEffects {
            editor_sql: None,
            auto_run: false,
            status: Some(format!("✕ {message}")),
            notification: Some(message.clone()),
            show_retry: true,
            summary: None,
        },
    }
}

/// Editable fields of the "Agent 设置" dialog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AgentSettingsForm {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub send_samples: bool,
    pub custom_headers: Vec<(String, String)>,
}

impl AgentSettingsForm {
    pub(crate) fn from_config(cfg: &AgentConfig) -> Self {
        Self {
            base_url: cfg.base_url.clone(),
            api_key: cfg.api_key.clone(),
            model: cfg.model.clone(),
            send_samples: cfg.send_samples,
            custom_headers: cfg.custom_headers.clone(),
        }
    }

    pub(crate) fn from_values(
        base_url: &str,
        api_key: &str,
        model: &str,
        send_samples: bool,
        custom_headers: Vec<(String, String)>,
    ) -> Self {
        Self {
            base_url: base_url.to_string(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            send_samples,
            custom_headers,
        }
    }

    /// Validates the required fields and produces the persisted config.
    /// API Key stays optional (local OpenAI-compatible endpoints may not need
    /// one); Base URL and Model are required.
    pub(crate) fn validate(&self) -> Result<AgentConfig, String> {
        let base_url = self.base_url.trim().to_string();
        if base_url.is_empty() {
            return Err(t!("agent.base_url_required").to_string());
        }
        let model = self.model.trim().to_string();
        if model.is_empty() {
            return Err(t!("agent.model_required").to_string());
        }
        Ok(AgentConfig {
            base_url,
            api_key: self.api_key.trim().to_string(),
            model,
            send_samples: self.send_samples,
            custom_headers: self.custom_headers.clone(),
        })
    }
}

/// Parses the "自定义请求头" textarea: one `名称: 值` pair per line, `#`/`//`
/// comment lines ignored, blank lines skipped. Entries without a separator
/// are dropped (the dialog hint documents the format).
pub(crate) fn parse_headers_text(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                return None;
            }
            let (key, value) = line.split_once(':')?;
            let key = key.trim().to_string();
            let value = value.trim().to_string();
            if key.is_empty() || value.is_empty() {
                return None;
            }
            Some((key, value))
        })
        // Match [agent.headers] on reload: key order, last value for a repeated key.
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .collect()
}

/// Renders parsed header pairs back into textarea text (one `名称: 值` per
/// line) so reopening the dialog pre-fills what was saved.
pub(crate) fn serialize_headers_text(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Badge text for a mounted file format in tool results.
pub(crate) fn format_badge(format: FileFormat) -> &'static str {
    match format {
        FileFormat::Csv => "CSV",
        FileFormat::Json => "JSON",
        FileFormat::Parquet => "Parquet",
        FileFormat::Sqlite => "SQLite",
        FileFormat::DuckDb => "DuckDB",
    }
}

/// Renders up to the first 3 sample rows of a described view as pre-formatted
/// row strings. Samples come from `engine.describe_view` (which already caps
/// each column at 3 values).
fn render_sample_rows(desc: &DescribeResult) -> Vec<String> {
    let row_count = desc
        .columns
        .iter()
        .map(|column| column.samples.len())
        .max()
        .unwrap_or(0)
        .min(3);
    (0..row_count)
        .map(|row_ix| {
            desc.columns
                .iter()
                .map(|column| {
                    column
                        .samples
                        .get(row_ix)
                        .map(cell_to_string)
                        .unwrap_or_else(|| "NULL".to_string())
                })
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .collect()
}

/// Builds the view list embedded in the system prompt. Sample rows are
/// rendered only when `send_samples` is enabled (design §7).
pub(crate) fn prompt_views(engine: &Engine, send_samples: bool) -> Vec<PromptView> {
    let mut views = Vec::new();
    for mount in engine.list_views() {
        for view in &mount.views {
            if send_samples {
                let samples = engine
                    .describe_view(view)
                    .map(|desc| render_sample_rows(&desc))
                    .unwrap_or_default();
                views.push(PromptView::with_samples(view.clone(), samples));
            } else {
                views.push(PromptView::new(view.clone()));
            }
        }
    }
    views
}

/// Renders a query result as compact text for the post-query summary call:
/// a header line, up to 20 data rows, and a trailing row-count line (marking
/// truncation when the engine enforced a row limit).
pub(crate) fn render_result_for_summary(result: &QueryResult) -> String {
    const MAX_SUMMARY_ROWS: usize = 20;
    let mut lines = Vec::with_capacity(2 + result.rows.len().min(MAX_SUMMARY_ROWS));
    lines.push(result.columns.join(" | "));
    for row in result.rows.iter().take(MAX_SUMMARY_ROWS) {
        lines.push(
            row.iter()
                .map(cell_to_string)
                .collect::<Vec<_>>()
                .join(" | "),
        );
    }
    let tail = match &result.truncated {
        Some(truncated) => t!(
            "agent.summary_truncated",
            total = truncated.total,
            shown = truncated.returned
        )
        .to_string(),
        None => t!("agent.summary_rows", count = result.rows.len()).to_string(),
    };
    lines.push(tail);
    lines.join("\n")
}

/// [`ToolRuntime`] backed by the GUI's shared [`Engine`].
///
/// Called by `run_agent` on the background executor, so the synchronous engine
/// calls never block the UI thread. `submit_sql` re-checks
/// [`is_readonly_sql`] in addition to the loop's own check and executes on the
/// engine's read-only connection.
pub(crate) struct EngineToolRuntime {
    pub(crate) engine: Arc<Engine>,
    pub(crate) send_samples: bool,
}

impl ToolRuntime for EngineToolRuntime {
    fn list_views(&mut self) -> Result<String, String> {
        let mounts = self.engine.list_views();
        let mut lines = Vec::new();
        for mount in &mounts {
            for view in &mount.views {
                lines.push(format!("- {view} [{}]", format_badge(mount.format)));
            }
        }
        if lines.is_empty() {
            Ok(t!("agent.tool_list_empty").to_string())
        } else {
            Ok(t!("agent.tool_list_views", views = lines.join("\n")).to_string())
        }
    }

    fn describe_view(&mut self, view: &str) -> Result<String, String> {
        let desc = self.engine.describe_view(view).map_err(|e| e.to_string())?;
        let mut out = t!("agent.tool_view_columns", view = desc.view_name).to_string();
        for column in &desc.columns {
            out.push_str(&format!("- {}: {}\n", column.name, column.type_name));
        }
        if self.send_samples {
            let rows = render_sample_rows(&desc);
            if rows.is_empty() {
                out.push_str(&t!("agent.tool_samples_none"));
            } else {
                out.push_str(&t!("agent.tool_samples_header"));
                for row in rows {
                    out.push_str(&row);
                    out.push('\n');
                }
            }
        }
        Ok(out)
    }

    fn submit_sql(&mut self, sql: &str) -> Result<String, String> {
        if !is_readonly_sql(sql) {
            return Err(t!("agent.sql_validation_failed", sql = sql).to_string());
        }
        let result = self.engine.run_query(sql).map_err(|e| e.to_string())?;
        Ok(render_result_for_summary(&result))
    }
}

/// Settings dialog widget state (entities + checkbox flag).
pub(crate) struct AgentSettingsFields {
    pub(crate) base_url: Entity<InputState>,
    pub(crate) api_key: Entity<InputState>,
    pub(crate) model: Entity<InputState>,
    pub(crate) custom_headers: Entity<TextareaState>,
    pub(crate) send_samples: bool,
}

/// All Agent-panel state owned by [`AppState`].
pub(crate) struct AgentUi {
    pub(crate) question: Entity<TextareaState>,
    /// Height in pixels of the Agent question box; dragged via the divider
    /// below the panel (clamped to `layout::AGENT_QUESTION_*`).
    pub(crate) question_height: f32,
    pub(crate) config: AgentConfig,
    pub(crate) running: bool,
    pub(crate) status: Option<String>,
    /// Chinese summary of the last successful query result.
    pub(crate) summary: Option<String>,
    /// Accumulated one-line event log of the current/last run (thinking,
    /// tool calls, repairs, final outcome) shown in the collapsible panel.
    pub(crate) steps: Vec<String>,
    /// Whether the steps log is expanded.
    pub(crate) expanded: bool,
    pub(crate) show_retry: bool,
    pub(crate) last_question: Option<String>,
    pub(crate) settings_open: bool,
    pub(crate) settings: AgentSettingsFields,
    pub(crate) settings_error: Option<String>,
}

impl AgentUi {
    pub(crate) fn new(
        window: &mut Window,
        cx: &mut Context<AppState>,
        config: AgentConfig,
        load_error: Option<String>,
    ) -> Self {
        let question = cx.new(|cx| TextareaState::new(window, cx));
        question.update(cx, |state, cx| {
            state.set_placeholder(
                t!(
                    "agent.question_placeholder",
                    shortcut = crate::EXECUTE_SHORTCUT
                )
                .to_string(),
                window,
                cx,
            )
        });
        let base_url = cx.new(|cx| InputState::new(window, cx));
        let api_key = cx.new(|cx| InputState::new(window, cx).masked(true));
        let model = cx.new(|cx| InputState::new(window, cx));
        let custom_headers = cx.new(|cx| TextareaState::new(window, cx));
        custom_headers.update(cx, |state, cx| {
            state.set_placeholder(t!("agent.headers_placeholder").to_string(), window, cx)
        });
        let initial_heights = layout::initial_heights();
        let send_samples = config.send_samples;
        Self {
            question,
            question_height: initial_heights.agent_question,
            config,
            running: false,
            status: None,
            summary: None,
            steps: Vec::new(),
            expanded: false,
            show_retry: false,
            last_question: None,
            settings_open: false,
            settings: AgentSettingsFields {
                base_url,
                api_key,
                model,
                custom_headers,
                send_samples,
            },
            settings_error: load_error,
        }
    }
}

impl AppState {
    /// ⌘⏎ dispatch entry point shared by both editor subscriptions.
    pub(crate) fn handle_cmd_enter(
        &mut self,
        focus: FocusArea,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match route_cmd_enter(focus, secondary) {
            ShortcutAction::AskAgent => self.ask_question(window, cx),
            ShortcutAction::RunSql => self.run_current_query(cx),
            ShortcutAction::None => {}
        }
    }

    /// Reads the question box and submits it.
    pub(crate) fn ask_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let question = self.agent.question.read(cx).value().trim().to_string();
        self.submit_question(question, window, cx);
    }

    /// Re-submits the last question (the "重试" button after MaxTurns/Error).
    pub(crate) fn retry_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(question) = self.agent.last_question.clone() else {
            return;
        };
        self.submit_question(question, window, cx);
    }

    fn submit_question(&mut self, question: String, window: &mut Window, cx: &mut Context<Self>) {
        let configured = is_configured(&self.agent.config);
        let has_views = self
            .engine
            .list_views()
            .iter()
            .any(|mount| !mount.views.is_empty());
        match decide_submit(configured, self.agent.running, has_views, &question) {
            SubmitDecision::Busy => return,
            SubmitDecision::Guided => {
                // The guide copy is derived from `is_configured` in
                // `status_line`, so there is no stored status to set here.
                cx.notify();
                return;
            }
            SubmitDecision::Empty => {
                self.agent.status = Some(empty_question_text());
                cx.notify();
                return;
            }
            SubmitDecision::NoViews => {
                self.agent.status = Some(no_views_text());
                cx.notify();
                return;
            }
            SubmitDecision::Send => {}
        }

        self.agent.running = true;
        self.agent.show_retry = false;
        self.agent.summary = None;
        self.agent.steps.clear();
        self.agent.status = Some(status_text_for_event(&AgentEvent::Thinking));
        self.agent.last_question = Some(question.clone());
        cx.notify();

        let config = self.agent.config.clone();
        let send_samples = config.send_samples;
        let engine = Arc::clone(&self.engine);
        // Events flow background -> foreground over an unbounded tokio channel;
        // the background task closes the channel when the loop returns.
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let task = cx.background_spawn(async move {
            // Building prompt views (and, with send_samples, the 3-row
            // samples) touches the synchronous engine, so it runs here on the
            // background executor rather than on the UI thread.
            let views = prompt_views(&engine, send_samples);
            let client = match OpenAiCompatClient::new(&config) {
                Ok(client) => client,
                Err(err) => {
                    let message = error_copy(&err);
                    let _ = event_tx.send(AgentEvent::Failed {
                        message: message.clone(),
                    });
                    return AgentOutcome::Error { message };
                }
            };
            let mut runtime = EngineToolRuntime {
                engine,
                send_samples,
            };
            run_agent(
                &client,
                &mut runtime,
                &config,
                &views,
                &question,
                move |event| {
                    let _ = event_tx.send(event);
                },
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = event_rx.recv().await {
                let line = status_text_for_event(&event);
                let _ = this.update_in(cx, |this, _, cx| {
                    record_step(&mut this.agent.steps, line.clone());
                    this.agent.status = Some(line);
                    cx.notify();
                });
            }
            let outcome = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.agent.running = false;
                this.apply_agent_outcome(outcome, window, cx);
                if let Some(line) = this.agent.status.clone() {
                    record_step(&mut this.agent.steps, line);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Applies the final [`AgentOutcome`] exactly as described by
    /// [`outcome_effects`]: write SQL, auto-run, status/notification, retry.
    fn apply_agent_outcome(
        &mut self,
        outcome: AgentOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let effects = outcome_effects(&outcome);
        if let Some(sql) = &effects.editor_sql {
            self.set_sql(sql, window, cx);
        }
        if let Some(status) = effects.status {
            self.agent.status = Some(status);
        }
        self.agent.summary = effects.summary;
        if let Some(message) = effects.notification {
            window.push_notification(Notification::error(message), cx);
        }
        self.agent.show_retry = effects.show_retry;
        cx.notify();
        if effects.auto_run {
            // Same pipeline as the hand-written Run button: reads the SQL just
            // written into the editor and starts a fresh query.
            self.run_current_query(cx);
        }
    }

    pub(crate) fn open_agent_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = AgentSettingsForm::from_config(&self.agent.config);
        self.agent
            .settings
            .base_url
            .update(cx, |state, cx| state.set_value(form.base_url, window, cx));
        self.agent
            .settings
            .api_key
            .update(cx, |state, cx| state.set_value(form.api_key, window, cx));
        self.agent
            .settings
            .model
            .update(cx, |state, cx| state.set_value(form.model, window, cx));
        self.agent.settings.custom_headers.update(cx, |state, cx| {
            state.set_value(serialize_headers_text(&form.custom_headers), window, cx)
        });
        self.agent.settings.send_samples = form.send_samples;
        self.agent.settings_error = None;
        self.agent.settings_open = true;
        cx.notify();
    }

    pub(crate) fn close_agent_settings(&mut self, cx: &mut Context<Self>) {
        self.agent.settings_open = false;
        self.agent.settings_error = None;
        cx.notify();
    }

    pub(crate) fn save_agent_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = AgentSettingsForm::from_values(
            self.agent.settings.base_url.read(cx).value().as_ref(),
            self.agent.settings.api_key.read(cx).value().as_ref(),
            self.agent.settings.model.read(cx).value().as_ref(),
            self.agent.settings.send_samples,
            parse_headers_text(self.agent.settings.custom_headers.read(cx).value().as_ref()),
        );
        let cfg = match form.validate() {
            Ok(cfg) => cfg,
            Err(message) => {
                self.agent.settings_error = Some(message);
                cx.notify();
                return;
            }
        };
        match save(&self.base, &cfg) {
            Ok(()) => {
                self.agent.config = cfg;
                self.agent.settings_open = false;
                self.agent.settings_error = None;
                // Leaving the guide state: clear any status stored while
                // unconfigured so the status line starts clean.
                if self.agent.status.as_deref() == Some(guide_text().as_str()) {
                    self.agent.status = None;
                }
                cx.notify();
            }
            Err(e) => {
                let message = t!("agent.save_config_failed", error = e).to_string();
                self.agent.settings_error = Some(message.clone());
                window.push_notification(Notification::error(message), cx);
                cx.notify();
            }
        }
    }

    /// Renders the "询问 Agent" section: header with the always-visible
    /// settings button, the multi-line question box and the live status line.
    pub(crate) fn render_agent_panel(&self, cx: &Context<Self>) -> AnyElement {
        let configured = is_configured(&self.agent.config);
        let running = self.agent.running;
        let disabled = input_disabled(&self.agent.config, running);
        // Once a Chinese summary is available it *is* the status line; the
        // generic "✓ 完成" text is replaced by it (the standalone summary
        // block below was removed to avoid showing the text twice).
        let (status, status_color) = match self.agent.summary.as_ref() {
            Some(summary) => (
                t!("agent.summary_prefix", summary = summary).to_string(),
                TEXT_MUTED,
            ),
            None => {
                let status = status_line(configured, running, self.agent.status.as_deref());
                let color = status_color_for(&status);
                (status, color)
            }
        };

        // Header mirrors the "SQL 命令" toolbar: muted xs label on the left,
        // small action buttons on the right.
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("agent.panel_title")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("agent-settings-open")
                            .label(t!("agent.settings_button").to_string())
                            .ghost()
                            .xsmall()
                            .compact()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_agent_settings(window, cx)
                            })),
                    )
                    .child(
                        Button::new("agent-send")
                            .label(if running {
                                t!("agent.sending").to_string()
                            } else {
                                t!("agent.send", shortcut = crate::EXECUTE_SHORTCUT).to_string()
                            })
                            .primary()
                            .xsmall()
                            .compact()
                            .disabled(disabled)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.ask_question(window, cx)),
                            ),
                    ),
            );

        let mut status_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .min_h(px(18.0));
        if !self.agent.steps.is_empty() {
            status_row = status_row.child(
                Button::new("agent-steps-toggle")
                    .label(if self.agent.expanded { "▾" } else { "▸" })
                    .ghost()
                    .xsmall()
                    .compact()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.agent.expanded = !this.agent.expanded;
                        cx.notify();
                    })),
            );
        }
        status_row = status_row.child(
            div().id("agent-status").flex_1().min_w_0().text_xs().child(
                match self.agent.summary.as_ref() {
                    // Summary replaces the status text: selectable/copyable,
                    // wraps instead of truncating.
                    Some(summary) => div()
                        .w_full()
                        .min_w_0()
                        .child(
                            SelectableText::new(
                                "agent-status-summary",
                                t!("agent.summary_prefix", summary = summary).to_string(),
                            )
                            .text_style(TextStyleRefinement {
                                color: Some(rgb(TEXT_MUTED).into()),
                                font_size: Some(rems(0.75).into()),
                                ..Default::default()
                            }),
                        )
                        .into_any_element(),
                    None => div()
                        .text_color(rgb(status_color))
                        .truncate()
                        .child(status)
                        .into_any_element(),
                },
            ),
        );
        if self.agent.show_retry {
            status_row = status_row.child(
                Button::new("agent-retry")
                    .label(t!("agent.retry").to_string())
                    .compact()
                    .xsmall()
                    .disabled(running || !configured)
                    .on_click(cx.listener(|this, _, window, cx| this.retry_ask(window, cx))),
            );
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_2()
            .child(header)
            .child(
                div()
                    .w_full()
                    .rounded(px(6.0))
                    .bg(rgb(BG_EDITOR))
                    .p_2()
                    .child(
                        Textarea::new(&self.agent.question)
                            .aria_label(t!("agent.panel_title").to_string())
                            .h(px(self.agent.question_height))
                            .w_full()
                            .disabled(disabled),
                    ),
            )
            .child(status_row)
            .children(self.render_agent_steps_log())
            .into_any_element()
    }

    /// The collapsible process log under the status line: one line per
    /// agent event (thinking / tool call / repair / outcome), colored by its
    /// leading marker. Grows with content up to 160px, then scrolls.
    fn render_agent_steps_log(&self) -> Option<AnyElement> {
        if !self.agent.expanded || self.agent.steps.is_empty() {
            return None;
        }
        let line_h = 18.0;
        let h = (self.agent.steps.len() as f32 * line_h + 8.0).min(160.0);
        let mut log = div()
            .id("agent-steps-log")
            .flex()
            .flex_col()
            .gap_1()
            .w_full()
            .h(px(h))
            .overflow_y_scrollbar()
            .rounded(px(6.0))
            .bg(rgb(BG_EDITOR))
            .p_2()
            .text_xs();
        for line in &self.agent.steps {
            log = log.child(
                div()
                    .text_color(rgb(status_color_for(line)))
                    .child(line.clone()),
            );
        }
        Some(log.into_any_element())
    }

    /// Renders the "Agent 设置" modal overlay.
    pub(crate) fn render_agent_settings_dialog(&self, cx: &Context<Self>) -> AnyElement {
        let error_row = match &self.agent.settings_error {
            Some(error) => div()
                .text_xs()
                .text_color(rgb(TEXT_ERROR))
                .child(error.clone()),
            None => div(),
        };

        let panel = div()
            .id("agent-settings-dialog")
            .occlude()
            .w(px(460.0))
            .max_h(gpui_kit::relative(0.95))
            .overflow_y_scrollbar()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .rounded(px(8.0))
            .bg(rgb(BG_DIALOG))
            .text_color(rgb(TEXT))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(div().text_lg().child(t!("agent.settings_title")))
                    .child(
                        Button::new("agent-settings-close")
                            .label("✕")
                            .ghost()
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| this.close_agent_settings(cx))),
                    ),
            )
            .child(field_label(t!("agent.base_url_label")))
            .child(
                Input::new(&self.agent.settings.base_url)
                    .id("agent-settings-base-url")
                    .aria_label(t!("agent.base_url_aria").to_string())
                    .w_full(),
            )
            .child(field_label(t!("agent.api_key_label")))
            .child(
                Input::new(&self.agent.settings.api_key)
                    .id("agent-settings-api-key")
                    .aria_label(t!("agent.api_key_label").to_string())
                    .w_full(),
            )
            .child(field_label(t!("agent.model_label")))
            .child(
                Input::new(&self.agent.settings.model)
                    .id("agent-settings-model")
                    .aria_label(t!("agent.model_aria").to_string())
                    .w_full(),
            )
            .child(field_label(t!("agent.custom_headers_label")))
            .child(
                Textarea::new(&self.agent.settings.custom_headers)
                    .accessibility_id("agent-settings-custom-headers")
                    .h(px(64.0))
                    .aria_label(t!("agent.custom_headers_label").to_string())
                    .w_full(),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("agent.custom_headers_hint")),
            )
            .child(
                Checkbox::new("agent-send-samples")
                    .label(t!("agent.send_samples").to_string())
                    .checked(self.agent.settings.send_samples)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.agent.settings.send_samples = *checked;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("agent.send_samples_warning")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("agent.config_note")),
            )
            .child(error_row)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("agent-settings-cancel")
                            .label(t!("agent.cancel").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.close_agent_settings(cx))),
                    )
                    .child(
                        Button::new("agent-settings-save")
                            .label(t!("agent.save").to_string())
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_agent_settings(window, cx)
                            })),
                    ),
            );

        div()
            .id("agent-settings-overlay")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            .child(panel)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;
    use tempfile::tempdir;

    use duckanything_core::security::Config;

    use crate::agent_config::load;

    fn configured() -> AgentConfig {
        AgentConfig {
            base_url: "https://api.deepseek.com/v1".to_string(),
            api_key: "sk-test".to_string(),
            model: "deepseek-chat".to_string(),
            send_samples: false,
            custom_headers: vec![("x-opencode-session".to_string(), "sess-123".to_string())],
        }
    }

    fn mounted_engine() -> (tempfile::TempDir, Arc<Engine>) {
        let dir = tempdir().unwrap();
        let file = dir.path().join("sales.csv");
        fs::write(&file, "city,amount\n上海,10\n北京,20\n广州,30\n").unwrap();
        let engine = Engine::new(&Config::default()).unwrap();
        engine.mount_file(&file, None).unwrap();
        (dir, Arc::new(engine))
    }

    #[test]
    fn record_step_appends_and_skips_consecutive_duplicates() {
        let mut steps = Vec::new();
        record_step(&mut steps, "⟳ 正在生成 SQL…".to_string());
        record_step(&mut steps, "⟳ 正在提交 SQL…".to_string());
        record_step(&mut steps, "⟳ 正在提交 SQL…".to_string());
        record_step(&mut steps, "✓ 完成，耗时 1.2s".to_string());
        assert_eq!(
            steps,
            vec![
                "⟳ 正在生成 SQL…".to_string(),
                "⟳ 正在提交 SQL…".to_string(),
                "✓ 完成，耗时 1.2s".to_string(),
            ]
        );
    }

    #[test]
    fn ask_dispatches_loop_and_blocks_duplicates_while_running() {
        rust_i18n::set_locale("zh-CN");
        assert_eq!(
            decide_submit(true, false, true, "上个月销售额最高的前 5 个城市"),
            SubmitDecision::Send
        );
        // Initial status as soon as the loop starts.
        assert_eq!(
            status_text_for_event(&AgentEvent::Thinking),
            "⟳ 正在生成 SQL…"
        );
        // Loading guard: a second submission while running is ignored.
        assert_eq!(
            decide_submit(true, true, true, "再来一次"),
            SubmitDecision::Busy
        );
        assert!(input_disabled(&configured(), true));
        assert!(!input_disabled(&configured(), false));
    }

    #[test]
    fn outcome_sql_writes_editor_and_auto_runs() {
        let sql = "SELECT city, sum(amount) AS total FROM sales GROUP BY city";
        let summary = "该表共 3 行，上海最高";
        let effects = outcome_effects(&AgentOutcome::Sql {
            sql: sql.to_string(),
            summary: Some(summary.to_string()),
        });
        assert_eq!(effects.editor_sql.as_deref(), Some(sql));
        assert!(effects.auto_run);
        // Done event already put the elapsed-time line on the status row.
        assert_eq!(effects.status, None);
        assert!(!effects.show_retry);
        assert_eq!(effects.notification, None);
        assert_eq!(effects.summary.as_deref(), Some(summary));

        let no_summary = outcome_effects(&AgentOutcome::Sql {
            sql: sql.to_string(),
            summary: None,
        });
        assert_eq!(no_summary.summary, None);
    }

    #[test]
    fn render_result_for_summary_includes_rows_and_row_count() {
        rust_i18n::set_locale("zh-CN");
        use duckanything_core::error::RowLimitExceeded;
        use duckanything_core::format::Cell;

        let result = QueryResult {
            columns: vec!["city".to_string(), "amount".to_string()],
            rows: vec![
                vec![Cell::Text("上海".to_string()), Cell::Int(10)],
                vec![Cell::Text("北京".to_string()), Cell::Int(5)],
            ],
            truncated: None,
        };
        assert_eq!(
            render_result_for_summary(&result),
            "city | amount\n上海 | 10\n北京 | 5\n（共 2 行）"
        );

        let truncated = QueryResult {
            columns: vec!["city".to_string(), "amount".to_string()],
            rows: result.rows.clone(),
            truncated: Some(RowLimitExceeded {
                returned: 20,
                total: 123,
            }),
        };
        let text = render_result_for_summary(&truncated);
        assert!(text.ends_with("（共 123 行，仅展示前 20 行）"), "{text}");
    }

    #[test]
    fn outcome_exhausted_keeps_last_sql_and_shows_error() {
        rust_i18n::set_locale("zh-CN");
        let sql = "SELECT moth(date) FROM sales";
        let effects = outcome_effects(&AgentOutcome::Exhausted {
            last_sql: sql.to_string(),
            error: "column \"moth\" does not exist".to_string(),
        });
        assert_eq!(effects.editor_sql.as_deref(), Some(sql));
        assert!(!effects.auto_run);
        let status = effects.status.expect("status set");
        assert!(status.contains("SQL 执行失败"));
        assert!(status.contains("修复 2 次未成功"));
        assert!(status.contains("column \"moth\" does not exist"));
        assert!(status.contains("可直接在下方编辑器修改后 Run"));
        assert_eq!(status_tone(&status), StatusTone::Error);
    }

    #[test]
    fn outcome_max_turns_shows_text_with_retry() {
        rust_i18n::set_locale("zh-CN");
        let effects = outcome_effects(&AgentOutcome::MaxTurns {
            text: "我还需要更多信息才能生成 SQL。".to_string(),
        });
        assert_eq!(effects.editor_sql, None);
        assert!(!effects.auto_run);
        assert!(effects.show_retry);
        assert!(
            effects
                .status
                .unwrap()
                .contains("我还需要更多信息才能生成 SQL。")
        );
        // Empty reply still yields a readable hint.
        let empty = outcome_effects(&AgentOutcome::MaxTurns {
            text: "  ".to_string(),
        });
        assert!(empty.show_retry);
        assert!(empty.status.unwrap().contains("请重试"));
    }

    #[test]
    fn outcome_error_notifies_and_sets_status() {
        let effects = outcome_effects(&AgentOutcome::Error {
            message: "认证失败 (401): API Key 无效或未授权".to_string(),
        });
        assert_eq!(effects.editor_sql, None);
        assert!(!effects.auto_run);
        assert_eq!(
            effects.notification.as_deref(),
            Some("认证失败 (401): API Key 无效或未授权")
        );
        let status = effects.status.unwrap();
        assert!(status.starts_with('✕'));
        assert!(status.contains("401"));
        assert!(effects.show_retry);
    }

    #[test]
    fn unconfigured_guide_disables_input_and_shows_copy() {
        rust_i18n::set_locale("zh-CN");
        let unconfigured = AgentConfig::default();
        assert!(!is_configured(&unconfigured));
        assert!(input_disabled(&unconfigured, false));
        // Guide copy wins even if an older status text is stored.
        let line = status_line(false, false, Some("old status"));
        assert_eq!(line, guide_text());
        assert!(line.contains("⚙ Agent 设置"));
        assert!(line.contains("配置模型 API"));
        assert_eq!(status_tone(&line), StatusTone::Muted);

        // Once configured (and idle) the input is enabled and stored status
        // is shown; the SQL editor/result area is never gated by this state.
        let cfg = configured();
        assert!(!input_disabled(&cfg, false));
        assert_eq!(
            status_line(true, false, Some("✓ 完成，耗时 1.0s")),
            "✓ 完成，耗时 1.0s"
        );
        assert_eq!(status_line(true, true, None), "⟳ 正在生成 SQL…");
        assert_eq!(status_line(true, false, None), "");
    }

    #[test]
    fn no_views_hint_without_llm_request() {
        rust_i18n::set_locale("zh-CN");
        assert_eq!(
            decide_submit(true, false, false, "销售额最高的城市"),
            SubmitDecision::NoViews
        );
        assert_eq!(no_views_text(), "请先在左侧添加数据源");
        // Empty question is rejected before any view / loop work.
        assert_eq!(
            decide_submit(true, false, true, "   "),
            SubmitDecision::Empty
        );
        // Guide state takes precedence over everything else.
        assert_eq!(
            decide_submit(false, false, false, "  "),
            SubmitDecision::Guided
        );
    }

    #[test]
    fn headers_text_parse_and_serialize_roundtrip() {
        let parsed = parse_headers_text(
            "  x-opencode-session:  sess-123 \n\n# 注释\n// note\nno-separator\n:empty-key\nk:\n",
        );
        assert_eq!(
            parsed,
            vec![("x-opencode-session".to_string(), "sess-123".to_string())]
        );
        assert_eq!(
            serialize_headers_text(&parsed),
            "x-opencode-session: sess-123"
        );
        assert!(parse_headers_text("").is_empty());
        assert!(parse_headers_text("   \n# c\n// c2\n").is_empty());
    }

    #[test]
    fn custom_headers_keep_the_same_order_before_and_after_reload() {
        let dir = tempdir().unwrap();
        let expected = "x-alpha: first\nx-beta: second\nx-gamma: third";
        for input in [
            expected,
            "x-gamma: third\r\nx-beta: old\r\nx-alpha: first\r\nx-beta: second",
        ] {
            let mut cfg = configured();
            cfg.custom_headers = parse_headers_text(input);
            assert_eq!(serialize_headers_text(&cfg.custom_headers), expected);
            save(dir.path(), &cfg).unwrap();
            let loaded = load(dir.path()).unwrap();
            assert_eq!(loaded.custom_headers, cfg.custom_headers);
        }
    }

    #[test]
    fn settings_dialog_roundtrip_persists_and_clears_guide() {
        let dir = tempdir().unwrap();
        let form = AgentSettingsForm::from_values(
            "  https://api.deepseek.com/v1  ",
            " sk-test ",
            " deepseek-chat ",
            true,
            parse_headers_text(
                "x-opencode-session: sess-123\r\nx-project: demo\r\n# comment\nbad-line-no-colon",
            ),
        );
        let cfg = form.validate().expect("valid form");
        assert_eq!(
            cfg.custom_headers,
            vec![
                ("x-opencode-session".to_string(), "sess-123".to_string()),
                ("x-project".to_string(), "demo".to_string()),
            ]
        );
        assert_eq!(cfg.base_url, "https://api.deepseek.com/v1");
        assert_eq!(cfg.api_key, "sk-test");
        assert_eq!(cfg.model, "deepseek-chat");
        assert!(cfg.send_samples);
        assert!(is_configured(&cfg));
        assert!(!input_disabled(&cfg, false));

        save(dir.path(), &cfg).unwrap();
        let loaded = load(dir.path()).unwrap();
        assert_eq!(loaded, cfg);

        // Reopening the dialog pre-fills all four fields from the saved config.
        let refilled = AgentSettingsForm::from_config(&loaded);
        assert_eq!(refilled.base_url, cfg.base_url);
        assert_eq!(refilled.api_key, cfg.api_key);
        assert_eq!(refilled.model, cfg.model);
        assert_eq!(
            serialize_headers_text(&refilled.custom_headers),
            "x-opencode-session: sess-123\nx-project: demo"
        );
        assert!(refilled.send_samples);

        // Required fields: Base URL and Model.
        let missing_base = AgentSettingsForm::from_values(" ", "", "m", false, Vec::new());
        assert!(missing_base.validate().unwrap_err().contains("Base URL"));
        let missing_model =
            AgentSettingsForm::from_values("https://x/v1", "", " ", false, Vec::new());
        assert!(missing_model.validate().unwrap_err().contains("Model"));

        // Save failures (e.g. base path is a regular file) are surfaced as
        // errors so the dialog can show a notification.
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, "x").unwrap();
        assert!(save(&blocker, &cfg).is_err());
    }

    #[test]
    fn cmd_enter_is_focus_scoped() {
        assert_eq!(
            route_cmd_enter(FocusArea::AgentAsk, true),
            ShortcutAction::AskAgent
        );
        assert_eq!(
            route_cmd_enter(FocusArea::SqlEditor, true),
            ShortcutAction::RunSql
        );
        assert_eq!(
            route_cmd_enter(FocusArea::Other, true),
            ShortcutAction::None
        );
        // Plain Enter never triggers the shortcuts in either editor.
        assert_eq!(
            route_cmd_enter(FocusArea::AgentAsk, false),
            ShortcutAction::None
        );
        assert_eq!(
            route_cmd_enter(FocusArea::SqlEditor, false),
            ShortcutAction::None
        );
    }

    #[test]
    fn tool_runtime_readonly_and_samples_gate() {
        rust_i18n::set_locale("zh-CN");
        let (_dir, engine) = mounted_engine();
        let mut rt = EngineToolRuntime {
            engine: Arc::clone(&engine),
            send_samples: false,
        };

        let listed = rt.list_views().unwrap();
        assert!(listed.contains("sales"));
        assert!(listed.contains("[CSV]"));
        let desc = rt.describe_view("sales").unwrap();
        assert!(desc.contains("city"));
        assert!(desc.contains("VARCHAR"));
        assert!(desc.contains("amount"));
        assert!(
            !desc.contains("上海"),
            "samples must be gated off by default"
        );
        assert!(rt.describe_view("missing_view").is_err());

        // Write SQL is rejected before touching the engine.
        let err = rt.submit_sql("DELETE FROM sales").unwrap_err();
        assert!(err.contains("只读"), "unexpected error: {err}");
        assert!(rt.submit_sql("DROP TABLE sales").is_err());
        // The data source is still queryable after the rejected statements.
        assert!(rt.submit_sql("SELECT count(*) FROM sales").is_ok());

        // send_samples = true includes up to 3 sample rows in describe_view.
        let mut rt_on = EngineToolRuntime {
            engine: Arc::clone(&engine),
            send_samples: true,
        };
        let desc_on = rt_on.describe_view("sales").unwrap();
        assert!(desc_on.contains("上海"));
        assert!(desc_on.contains("广州"));

        // Prompt views follow the same gate.
        let views_off = prompt_views(&engine, false);
        assert_eq!(views_off.len(), 1);
        assert_eq!(views_off[0].name, "sales");
        assert!(views_off[0].samples.is_empty());
        let views_on = prompt_views(&engine, true);
        assert_eq!(views_on[0].name, "sales");
        assert_eq!(views_on[0].samples.len(), 3);
        assert!(views_on[0].samples[0].contains("上海"));
    }

    #[test]
    fn tool_runtime_empty_views() {
        rust_i18n::set_locale("zh-CN");
        let engine = Engine::new(&Config::default()).unwrap();
        let mut rt = EngineToolRuntime {
            engine: Arc::new(engine),
            send_samples: false,
        };
        assert!(rt.list_views().unwrap().contains("没有挂载"));
        assert!(prompt_views(&rt.engine, false).is_empty());
    }

    #[test]
    fn events_stream_drives_status_line_in_order() {
        rust_i18n::set_locale("zh-CN");
        let events = [
            AgentEvent::Thinking,
            AgentEvent::ToolCall {
                tool: "describe_view".to_string(),
                summary: "查看 sales 的结构".to_string(),
            },
            AgentEvent::SqlSubmitted {
                sql: "SELECT 1".to_string(),
            },
            AgentEvent::ToolCall {
                tool: "submit_sql".to_string(),
                summary: "SQL 执行失败，修复中 (1/2)".to_string(),
            },
            AgentEvent::SqlSubmitted {
                sql: "SELECT 2".to_string(),
            },
            AgentEvent::Done {
                elapsed: Duration::from_millis(3200),
            },
            AgentEvent::Summarizing,
        ];
        let lines: Vec<String> = events.iter().map(status_text_for_event).collect();
        assert_eq!(lines[0], "⟳ 正在生成 SQL…");
        assert_eq!(lines[1], "⟳ 正在查看 sales 的结构…");
        assert_eq!(lines[2], "⟳ 已生成 SQL，执行中…");
        assert_eq!(lines[3], "⟳ SQL 执行失败，修复中 (1/2)…");
        assert_eq!(lines[4], "⟳ 已生成 SQL，执行中…");
        assert_eq!(lines[5], "✓ 完成，耗时 3.2s");
        assert_eq!(status_tone(&lines[5]), StatusTone::Success);
        assert_eq!(lines[6], "⟳ 正在总结查询结果…");
        assert_eq!(status_tone(&lines[0]), StatusTone::Muted);

        let listed = status_text_for_event(&AgentEvent::ToolCall {
            tool: "list_views".to_string(),
            summary: "列出全部挂载视图".to_string(),
        });
        assert!(listed.contains("视图"));

        let failed = status_text_for_event(&AgentEvent::Failed {
            message: "网络请求失败".to_string(),
        });
        assert_eq!(failed, "✕ 网络请求失败");
        assert_eq!(status_tone(&failed), StatusTone::Error);
    }

    #[test]
    fn repair_status_flow_shows_attempt_numbers_and_error_summary() {
        rust_i18n::set_locale("zh-CN");
        use duckanything_agent::{
            AgentError, AssistantMessage, ChatMessage, LlmClient, ToolCallRequest,
        };
        use std::cell::RefCell;
        use std::collections::VecDeque;

        struct ScriptedClient(RefCell<VecDeque<AssistantMessage>>);
        impl LlmClient for ScriptedClient {
            fn chat(
                &self,
                _messages: &[ChatMessage],
                _tools: &serde_json::Value,
            ) -> Result<AssistantMessage, AgentError> {
                self.0
                    .borrow_mut()
                    .pop_front()
                    .ok_or_else(|| AgentError::InvalidResponse("script exhausted".to_string()))
            }
        }

        struct FailingRuntime {
            results: RefCell<VecDeque<Result<String, String>>>,
        }
        impl ToolRuntime for FailingRuntime {
            fn list_views(&mut self) -> Result<String, String> {
                Ok("sales [CSV]".to_string())
            }
            fn describe_view(&mut self, _view: &str) -> Result<String, String> {
                Ok("city VARCHAR".to_string())
            }
            fn submit_sql(&mut self, _sql: &str) -> Result<String, String> {
                self.results
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| Ok("ok".to_string()))
            }
        }

        let submit = |sql: &str| AssistantMessage {
            content: None,
            tool_calls: vec![ToolCallRequest {
                id: "call_1".to_string(),
                name: "submit_sql".to_string(),
                arguments: format!(r#"{{"sql":"{sql}"}}"#),
            }],
        };
        let client = ScriptedClient(RefCell::new(VecDeque::from([
            submit("SELECT moth(date) FROM sales"),
            submit("SELECT day(date) FROM sales"),
            submit("SELECT month(date) FROM sales"),
        ])));
        let mut runtime = FailingRuntime {
            results: RefCell::new(VecDeque::from([
                Err("Binder Error: column \"moth\" does not exist".to_string()),
                Err("Binder Error: column \"day\" does not exist".to_string()),
                Ok("ok".to_string()),
            ])),
        };
        let mut events = Vec::new();
        let cfg = configured();
        let outcome = run_agent(
            &client,
            &mut runtime,
            &cfg,
            &[],
            "销售额最高的城市",
            |event| events.push(event),
        );
        assert!(matches!(outcome, AgentOutcome::Sql { .. }));

        assert!(matches!(
            events.iter().find(|event| matches!(event, AgentEvent::Repairing { attempt: 1, .. })),
            Some(AgentEvent::Repairing { message, .. })
                if message.contains("column \"moth\" does not exist")
        ));
        assert!(matches!(
            events.iter().find(|event| matches!(event, AgentEvent::Repairing { attempt: 2, .. })),
            Some(AgentEvent::Repairing { message, .. })
                if message.contains("column \"day\" does not exist")
        ));

        let lines: Vec<String> = events.iter().map(status_text_for_event).collect();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("⟳ 第 1 次修复…") && line.contains("moth")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("⟳ 第 2 次修复…") && line.contains("day")),
            "{lines:?}"
        );
        // Done event renders the elapsed-time line in the success tone; the
        // summary attempt that follows is the final status line.
        let done = lines
            .iter()
            .rev()
            .find(|line| line.starts_with("✓ 完成，耗时 "))
            .expect("done line");
        assert!(done.ends_with('s'));
        assert_eq!(status_tone(done), StatusTone::Success);
        let last = lines.last().expect("status line");
        assert_eq!(last, "⟳ 正在总结查询结果…");

        // Empty error summaries still produce the attempt text.
        assert_eq!(
            status_text_for_event(&AgentEvent::Repairing {
                attempt: 1,
                message: String::new(),
            }),
            "⟳ 第 1 次修复…"
        );
    }

    #[test]
    fn error_copy_maps_variants_to_actionable_copy() {
        rust_i18n::set_locale("zh-CN");
        use duckanything_agent::AgentError;

        let unauthorized = error_copy(&AgentError::Unauthorized);
        assert!(unauthorized.contains("401"), "{unauthorized}");
        assert!(
            unauthorized.contains("API Key 无效或已过期"),
            "{unauthorized}"
        );
        assert!(unauthorized.contains("⚙ Agent 设置"), "{unauthorized}");

        let not_found = error_copy(&AgentError::NotFound(
            "{\"error\":\"model not found\"}".to_string(),
        ));
        assert!(not_found.contains("404"), "{not_found}");
        assert!(not_found.contains("接口地址不存在"), "{not_found}");
        assert!(not_found.contains("Base URL"), "{not_found}");
        assert!(not_found.contains("/v1"), "{not_found}");

        let timeout = error_copy(&AgentError::Timeout(60));
        assert_eq!(timeout, "请求超时（60s），请检查网络或稍后重试");

        let network = error_copy(&AgentError::Network("connection refused".to_string()));
        assert!(network.contains("网络"), "{network}");
        assert!(network.contains("Base URL"), "{network}");

        let invalid = error_copy(&AgentError::InvalidResponse(
            "响应不是合法 JSON".to_string(),
        ));
        assert!(invalid.contains("无法解析"), "{invalid}");
        assert!(invalid.contains("OpenAI 兼容"), "{invalid}");

        let config = error_copy(&AgentError::Config("Model 不能为空".to_string()));
        assert!(config.contains("配置缺失"), "{config}");
        assert!(config.contains("⚙ Agent 设置"), "{config}");

        let http = error_copy(&AgentError::Http {
            status: 500,
            message: "server exploded".to_string(),
        });
        assert!(http.contains("500"), "{http}");
        assert!(http.contains("稍后重试"), "{http}");

        let tool = error_copy(&AgentError::ToolArgs("缺少 view 参数".to_string()));
        assert!(tool.contains("工具参数错误"), "{tool}");

        // Display mirrors the copy so status line, notification and outcome
        // never diverge.
        assert_eq!(AgentError::Timeout(60).to_string(), timeout);

        // Read-only violations explain the allowed statement kinds.
        let (_dir, engine) = mounted_engine();
        let mut rt = EngineToolRuntime {
            engine,
            send_samples: false,
        };
        let readonly = rt.submit_sql("DELETE FROM sales").unwrap_err();
        assert!(readonly.contains("只读"), "{readonly}");
        assert!(readonly.contains("SELECT/WITH/FROM"), "{readonly}");
    }

    #[test]
    fn guide_state_copy_matches_design() {
        rust_i18n::set_locale("zh-CN");
        assert_eq!(
            guide_text(),
            "先在 ⚙ Agent 设置 中配置模型 API（Base URL / Key / Model），即可用自然语言查询数据。"
        );
        assert!(guide_text().starts_with("先在 ⚙ Agent 设置 中配置模型 API"));
        assert_eq!(no_views_text(), "请先在左侧添加数据源");

        // Guide copy wins while unconfigured, regardless of stored/running state.
        assert_eq!(status_line(false, false, None), guide_text());
        assert_eq!(
            status_line(false, true, Some("⟳ 正在生成 SQL…")),
            guide_text()
        );
        // Once configured, the no-views hint is shown verbatim from status.
        let no_views = no_views_text();
        assert_eq!(status_line(true, false, Some(&no_views)), no_views);
        assert_eq!(status_tone(&no_views), StatusTone::Muted);
    }
}
