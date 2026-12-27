//! DuckAnything GUI entry point.
//!
//! W4a: the main window keeps the three regions from the design doc §4.0
//! (collapsible sidebar, SQL editor/results placeholder, status bar). The
//! sidebar lists restored/mounted data sources and opens the dual-tab
//! "add data source" dialog (file / S3).

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use duckanything_core::engine::Engine;
use duckanything_core::engine::FileFormat;
use duckanything_core::engine::MountInfo;
use duckanything_core::export::{ExportFormat, ExportOptions};
use duckanything_core::format::{QueryResult, cell_to_string};
use duckanything_core::security::{Config, ENV_EXPORT_DIR, default_export_dir};
use duckanything_mcp::server::EngineSlot;
use gpui_kit::base::{ElementExt as _, SelectableText};
use gpui_kit::component::Disableable as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, AppContext, ClickEvent, ClipboardItem, DragMoveEvent, Entity, MouseButton,
    PathPromptOptions, Subscription, TextStyleRefinement, Window, WindowOptions, div, px, rems,
    rgb, rgba,
};

use crate::agent::{AgentUi, FocusArea};
use crate::browser::{
    BrowserState, LIST_LIMIT, browser_visible, display_name, is_bucket_root, is_dir_entry,
    remote_query_sql,
};
use crate::ds::{
    DataSourcesConfig, MountRecord, S3Section, s3_section_to_config, unique_connection_id,
};
use crate::layout::{
    Divider, PanelHeights, RESULTS_MAX, RESULTS_MIN, apply_divider_drag, initial_heights,
};
use crate::mcp_panel::{
    HEALTH_TIMEOUT, LOG_LEVELS, McpService, McpStatus, endpoint_urls, stdio_snippet,
    validate_host_port, wait_for_health,
};
use crate::query::{
    PAGE_SIZE, Pagination, count_query, count_value, is_count_query, rewrite_pagination,
};
use crate::sources::{
    RestoreOutcome, SourceError, add_mount, apply_s3_change, build_engine, edit_mount,
    find_by_path, remove_mount, remove_s3_connection, restore_mounts, short_view_name,
    template_sql, template_sql_for_views, validate_path_field,
};

rust_i18n::i18n!("locales", fallback = "en");
use rust_i18n::t;

const EXECUTE_SHORTCUT: &str = if cfg!(target_os = "macos") {
    "⌘⏎"
} else {
    "Ctrl+Enter"
};

const BG_MAIN: u32 = 0x1e1f22;
const BG_PANEL: u32 = 0x25272b;
const BG_EDITOR: u32 = 0x18191b;
const BG_DIALOG: u32 = 0x2b2d31;
const BG_TAB_ACTIVE: u32 = 0x3a3d42;
const BG_ROW_HOVER: u32 = 0x2f3237;
const TEXT: u32 = 0xe6e6e6;
const TEXT_MUTED: u32 = 0x9aa0a6;
const TEXT_ERROR: u32 = 0xff6b6b;
const TEXT_SUCCESS: u32 = 0x4ec97a;
const TEXT_DISABLED: u32 = 0x7a7f88;

/// Payload of an active main-panel divider drag. `last_y` is shared with the
/// drag ghost's clone so `on_drag_move` can turn absolute mouse positions
/// into incremental vertical deltas.
#[derive(Clone)]
struct DividerDrag {
    divider: Divider,
    last_y: Rc<Cell<f32>>,
}

impl Render for DividerDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Form state of the "add data source" dialog (dual tab: 文件 / S3).
struct AddDialog {
    open: bool,
    /// 0 = 文件, 1 = S3.
    tab: usize,
    /// Path of the record being edited (`None` = adding a new source).
    editing_path: Option<String>,
    /// Id of the S3 connection being edited or that a new S3 file belongs to
    /// (`None` = adding a brand new connection).
    s3_connection_id: Option<String>,
    /// Validation / mount error shown inline in red.
    error: Option<String>,
    /// A native file-picker is currently open (`浏览…` guard against re-entry).
    browsing: bool,
    use_ssl: bool,
    /// File tab: lazy-load SQLite sources (`sqlite_scan`) when checked.
    lazy_load: bool,
    file_path: Entity<InputState>,
    file_alias: Entity<InputState>,
    s3_alias: Entity<InputState>,
    /// S3 tab: optional object path (`s3://bucket/key`); when filled, saving
    /// also mounts (or replaces, while editing) that file as a data source.
    s3_path: Entity<InputState>,
    endpoint: Entity<InputState>,
    access_key: Entity<InputState>,
    secret_key: Entity<InputState>,
    region: Entity<InputState>,
    url_style: Entity<InputState>,
}

/// Form state of the "导出查询结果" dialog.
struct ExportDialog {
    open: bool,
    format: ExportFormat,
    filename: Entity<InputState>,
    overwrite: bool,
    /// A native save dialog is currently open (`浏览…` guard against re-entry).
    browsing: bool,
    busy: bool,
    error: Option<String>,
    success: Option<String>,
}

/// Backing delegate for the result `DataTable`: dynamic columns and
/// pre-formatted cell text from the current `QueryResult`.
struct ResultsDelegate {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl ResultsDelegate {
    fn set(&mut self, result: QueryResult) {
        self.columns = result.columns;
        self.rows = result
            .rows
            .iter()
            .map(|row| row.iter().map(cell_to_string).collect())
            .collect();
    }

    fn clear(&mut self) {
        self.columns.clear();
        self.rows.clear();
    }
}

impl TableDelegate for ResultsDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let name = self.columns.get(col_ix).cloned().unwrap_or_default();
        let header_chars = name.chars().count();
        let cell_chars = self
            .rows
            .iter()
            .filter_map(|row| row.get(col_ix))
            .map(|text| text.chars().count())
            .max()
            .unwrap_or(0);
        let chars = header_chars.max(cell_chars).clamp(4, 32);
        let width = chars as f32 * 8.0 + 24.0;
        Column::new(name.clone(), name).width(px(width))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let text = self
            .rows
            .get(row_ix)
            .and_then(|row| row.get(col_ix))
            .cloned()
            .unwrap_or_default();
        div().px_2().truncate().child(text)
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        self.rows
            .get(row_ix)
            .and_then(|row| row.get(col_ix))
            .cloned()
            .unwrap_or_default()
    }
}

/// Application state held by the single gpui entity.
struct AppState {
    engine: Arc<Engine>,
    /// Shared engine handle for the in-process MCP HTTP server, swapped on
    /// every engine rebuild so tool calls follow the GUI's current engine.
    engine_slot: EngineSlot,
    config: DataSourcesConfig,
    base: PathBuf,
    outcomes: Vec<RestoreOutcome>,
    /// Multi-line SQL editor state.
    sql_input: Entity<EditorState>,
    /// Height in pixels of the SQL editor textarea; dragged via the divider
    /// between the Agent panel and the editor (clamped to `layout::SQL_EDITOR_*`).
    sql_editor_height: f32,
    /// Last measured height of the results area. The area itself stays a
    /// `flex_1` child so it absorbs window resizes; this lets the SQL/results
    /// divider stop at `RESULTS_MIN`/`RESULTS_MAX` against its real height.
    results_height: Rc<Cell<f32>>,
    /// Agent panel state: question box, live status, config and settings dialog.
    agent: AgentUi,
    /// A page query (or its background `count(*)`) is in flight.
    running: bool,
    /// Page position of the result shown in `table`.
    pagination: Pagination,
    /// Remaining rows of the last query, plus elapsed time (status bar).
    result_rows: usize,
    elapsed_ms: Option<u128>,
    /// Set when the engine truncated the result at `max_rows`.
    truncated: bool,
    /// The SQL the user ran (before pagination rewriting); paging reuses it.
    last_base_sql: Option<String>,
    /// SQL execution error shown in place of results / in the status bar.
    query_error: Option<String>,
    /// Result grid backed by the gpui-component `DataTable`.
    table: Entity<TableState<ResultsDelegate>>,
    /// Row detail side panel (opened by double-clicking a result row).
    detail_open: bool,
    detail_columns: Vec<String>,
    detail_values: Vec<String>,
    detail_row_ix: Option<usize>,
    /// Filters the detail panel fields by column name or value.
    detail_search: Entity<InputState>,
    /// Non-dialog error/status message shown in the status bar.
    notice: Option<String>,
    dialog: AddDialog,
    /// MinIO/S3 file browser panel state (hidden unless S3 is configured).
    browser: BrowserState,
    /// Prefix input at the top of the browser panel.
    browser_prefix_input: Entity<InputState>,
    /// Whether the browser panel is open. It only appears after the user
    /// clicks an S3 connection row (or drills into a bucket) and disappears —
    /// not collapses — when they close it or pick another file source.
    browser_open: bool,
    /// S3 connection id the browser panel is currently browsing.
    browser_connection_id: Option<String>,
    /// Table browser panel: shows the queryable views of the mounted file at
    /// this path. Opened by clicking a data source row whose mount has
    /// multiple tables (SQLite/DuckDB databases); single-table files keep
    /// the direct "fill SQL" behavior.
    table_browser_path: Option<String>,
    /// A `list_remote_files` call is in flight.
    browser_loading: bool,
    /// Bumped per listing so stale background results are ignored.
    browser_generation: u64,
    /// "MCP 服务" dialog (W4d) is open.
    mcp_dialog_open: bool,
    mcp_host_input: Entity<InputState>,
    mcp_port_input: Entity<InputState>,
    /// Last text copied from the MCP dialog (inline "已复制" hint).
    mcp_copied: Option<String>,
    /// GUI-managed `serve --http` child process; status is memory-only.
    mcp: McpService,
    /// "导出查询结果" dialog state.
    export_dialog: ExportDialog,
    /// Directory exports are written to (`DUCKANYTHING_EXPORT_DIR` or the
    /// auto-created default under the system temp dir).
    export_dir: PathBuf,
    _subscriptions: Vec<Subscription>,
}

fn config_base() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("duckanything")
}

/// Picks the UI locale: `[ui] language` from the config file first (invalid
/// values ignored), then the system locale (`zh*` → `zh-CN`, otherwise
/// `en`), defaulting to `en`.
fn resolve_language(base: &Path) -> &'static str {
    if let Some(language) = agent_config::load_language(base)
        .as_deref()
        .and_then(agent_config::normalize_language)
    {
        return language;
    }
    if let Some(locale) = sys_locale::get_locale()
        && let Some(language) = agent_config::normalize_language(&locale)
    {
        return language;
    }
    "en"
}

fn file_label(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.to_string())
}

fn derived_view_label(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| path.to_string())
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Extracts the column names and formatted cell values of one result row for
/// the detail panel. Returns `None` when `row_ix` is out of bounds.
fn capture_record_detail(
    columns: &[String],
    rows: &[Vec<String>],
    row_ix: usize,
) -> Option<(Vec<String>, Vec<String>)> {
    let row = rows.get(row_ix)?;
    let values = columns
        .iter()
        .enumerate()
        .map(|(col_ix, _)| row.get(col_ix).cloned().unwrap_or_default())
        .collect();
    Some((columns.to_vec(), values))
}

/// Filters the detail panel fields by a case-insensitive substring match on
/// either the column name or its value. An empty query keeps every field.
fn filter_record_fields(
    columns: &[String],
    values: &[String],
    query: &str,
) -> Vec<(String, String)> {
    let needle = query.to_lowercase();
    columns
        .iter()
        .zip(values.iter())
        .filter(|(column, value)| {
            needle.is_empty()
                || column.to_lowercase().contains(&needle)
                || value.to_lowercase().contains(&needle)
        })
        .map(|(column, value)| (column.clone(), value.clone()))
        .collect()
}

/// Text style for selectable detail values (matches the panel's `text_sm`).
fn detail_value_text_style() -> TextStyleRefinement {
    TextStyleRefinement {
        color: Some(rgb(TEXT).into()),
        font_size: Some(rems(0.875).into()),
        ..Default::default()
    }
}

/// Text style for the column-name (key) line of a detail field: same size as
/// the value but in the muted tone used across the app for labels.
fn detail_key_text_style() -> TextStyleRefinement {
    TextStyleRefinement {
        color: Some(rgb(TEXT_MUTED).into()),
        font_size: Some(rems(0.75).into()),
        ..Default::default()
    }
}

/// Shared sidebar-label rule for both source kinds: use the alias when it is
/// present and non-blank (trimmed), otherwise the kind-specific fallback
/// (file stem / view name for files, "S3" for the S3 connection).
fn alias_or_fallback(alias: Option<&str>, fallback: &str) -> String {
    alias
        .and_then(non_empty)
        .unwrap_or_else(|| fallback.to_string())
}

/// Converts the S3 tab form fields into the persisted `S3Section`.
fn build_s3_section(
    alias: &str,
    endpoint: &str,
    access_key_id: &str,
    secret_access_key: &str,
    region: &str,
    use_ssl: bool,
    url_style: &str,
) -> S3Section {
    S3Section {
        id: None,
        alias: non_empty(alias),
        endpoint: non_empty(endpoint),
        access_key_id: non_empty(access_key_id),
        secret_access_key: non_empty(secret_access_key),
        region: non_empty(region),
        use_ssl: Some(use_ssl),
        url_style: non_empty(url_style),
    }
}

fn field_label(text: impl IntoElement) -> impl IntoElement {
    div().text_xs().text_color(rgb(TEXT_MUTED)).child(text)
}

/// Whether a path typed or picked belongs to the S3 tab.
fn is_s3_path(value: &str) -> bool {
    value.trim_start().to_ascii_lowercase().starts_with("s3://")
}

/// Whether the data source dialog should show the lazy-load checkbox for
/// `path` (local SQLite files only).
fn should_show_lazy_load(path: &str) -> bool {
    Engine::is_local_sqlite_path(Path::new(path.trim()))
}

/// Effective `lazy_load` value submitted for `path`: the checkbox value for
/// SQLite paths, and the default `true` for everything else (the checkbox is
/// hidden there, so a stale unchecked value must not stick to the record).
fn dialog_lazy_load(checked: bool, path: &str) -> bool {
    if should_show_lazy_load(path) {
        checked
    } else {
        true
    }
}

/// Pre-fill value for the lazy-load checkbox when editing `path`: the stored
/// record's value, defaulting to `true` when the record is missing.
fn lazy_load_for_edit(mounts: &[MountRecord], path: &str) -> bool {
    mounts
        .iter()
        .find(|r| r.path == path)
        .map(|r| r.lazy_load)
        .unwrap_or(true)
}

/// User-facing fallback notice for a mount result, or `None` when the mount
/// did not fall back from lazy loading to materialization.
fn lazy_fallback_notice(info: &MountInfo) -> Option<String> {
    info.lazy_fallback
        .then(|| t!("main.lazy_fallback_notice").to_string())
}

/// Filename extension for `format` used when a typed name has none (or a
/// different one).
fn export_extension(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Csv => "csv",
        ExportFormat::Json => "json",
        ExportFormat::Parquet => "parquet",
        ExportFormat::Duckdb => "duckdb",
        ExportFormat::Markdown => "md",
    }
}

/// Resolves the export file name typed in the dialog: trims, rejects empty
/// names and path separators, and appends the format's canonical extension
/// when the name has no extension or a mismatched one.
fn export_target_name(filename: &str, format: ExportFormat) -> Result<String, String> {
    let trimmed = filename.trim();
    if trimmed.is_empty() {
        return Err(t!("main.export_filename_required").to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        return Err(t!("main.export_filename_invalid").to_string());
    }
    let ext = export_extension(format);
    let matches_format = Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|existing| existing.eq_ignore_ascii_case(ext));
    if matches_format {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}.{ext}"))
    }
}

/// Splits an absolute export target typed or picked in the dialog: validates
/// and appends the format's canonical extension on the file name, keeping the
/// parent directory unchanged. Relative paths are rejected here (the submit
/// path treats them as names inside the configured export directory).
fn export_split_absolute(path: &str, format: ExportFormat) -> Result<PathBuf, String> {
    let trimmed = path.trim();
    let full = Path::new(trimmed);
    if !full.is_absolute() {
        return Err(t!("main.export_not_absolute").to_string());
    }
    let file_name = full
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let name = export_target_name(file_name, format)?;
    Ok(match full.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    })
}

/// Result of applying the native file picker selection to the dialog form.
struct BrowsedPath {
    text: String,
    tab: usize,
}

/// Converts the picker's selected paths into the dialog's path field value and
/// target tab (first path wins; `s3://` switches to the S3 tab, same as typing).
fn browsed_path_from_selection(paths: &[PathBuf]) -> Option<BrowsedPath> {
    let text = paths.first()?.to_string_lossy().into_owned();
    let tab = usize::from(is_s3_path(&text));
    Some(BrowsedPath { text, tab })
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        engine: Arc<Engine>,
        config: DataSourcesConfig,
        base: PathBuf,
        outcomes: Vec<RestoreOutcome>,
        notice: Option<String>,
    ) -> Self {
        let file_path = cx.new(|cx| InputState::new(window, cx));
        let file_alias = cx.new(|cx| InputState::new(window, cx));
        let s3_alias = cx.new(|cx| InputState::new(window, cx));
        let s3_path = cx.new(|cx| InputState::new(window, cx));
        s3_path.update(cx, |state, cx| {
            state.set_placeholder(t!("main.s3_path_placeholder").to_string(), window, cx)
        });
        let endpoint = cx.new(|cx| InputState::new(window, cx));
        let access_key = cx.new(|cx| InputState::new(window, cx));
        let secret_key = cx.new(|cx| InputState::new(window, cx).masked(true));
        let region = cx.new(|cx| InputState::new(window, cx).default_value("us-east-1"));
        let url_style = cx.new(|cx| InputState::new(window, cx).default_value("path"));

        let sql_input = cx.new(|cx| EditorState::new(window, cx).language("sql"));
        sql_input.update(cx, |state, cx| {
            state.set_placeholder(
                t!("main.sql_placeholder", shortcut = EXECUTE_SHORTCUT).to_string(),
                window,
                cx,
            )
        });
        // Agent configuration lives in ~/.config/duckanything/duckanything.toml
        // (`[agent]` section). A missing file yields the unconfigured default
        // (guide state); a malformed file surfaces in the settings dialog.
        let (agent_config_value, agent_load_error) = match agent_config::load(&base) {
            Ok(cfg) => (cfg, None),
            Err(e) => (
                duckanything_agent::AgentConfig::default(),
                Some(t!("main.agent_config_load_failed", error = e).to_string()),
            ),
        };
        let agent = AgentUi::new(window, cx, agent_config_value, agent_load_error.clone());
        let ask_input = agent.question.clone();
        // Surface an unreadable Agent config in the window status bar (the
        // panel itself falls back to the guide state).
        let notice = match (notice, agent_load_error) {
            (Some(existing), Some(agent_err)) => Some(format!("{existing}; {agent_err}")),
            (None, Some(agent_err)) => Some(agent_err),
            (existing, None) => existing,
        };
        let browser_prefix_input = cx.new(|cx| InputState::new(window, cx));
        browser_prefix_input.update(cx, |state, cx| {
            state.set_placeholder(t!("main.s3_browser_placeholder").to_string(), window, cx)
        });
        let detail_search = cx.new(|cx| InputState::new(window, cx));
        detail_search.update(cx, |state, cx| {
            state.set_placeholder(t!("main.detail_search_placeholder").to_string(), window, cx)
        });

        let table = cx.new(|cx| {
            TableState::new(
                ResultsDelegate {
                    columns: Vec::new(),
                    rows: Vec::new(),
                },
                window,
                cx,
            )
        });

        // Typing an `s3://` path in the file tab switches to the S3 tab
        // instead of reporting a validation error (§4.0).
        let subscription = cx.subscribe(&file_path, |this: &mut AppState, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                let value = input.read(cx).value();
                if is_s3_path(&value) && this.dialog.tab != 1 {
                    this.dialog.tab = 1;
                    this.dialog.error = None;
                    cx.notify();
                }
            }
        });

        // ⌘⏎ (Ctrl+Enter on other platforms) is focus-scoped: each Textarea
        // emits `InputEvent::PressEnter { secondary: true, .. }` only while it
        // has focus and consumes the key itself (no newline is inserted), so
        // the two subscriptions below can never both fire. Routing goes
        // through the shared `route_cmd_enter` table in `agent.rs`.
        let run_subscription = cx.subscribe_in(
            &sql_input,
            window,
            |this: &mut AppState, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, .. } = event {
                    this.handle_cmd_enter(FocusArea::SqlEditor, *secondary, window, cx);
                }
            },
        );
        let ask_subscription = cx.subscribe_in(
            &ask_input,
            window,
            |this: &mut AppState, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, .. } = event {
                    this.handle_cmd_enter(FocusArea::AgentAsk, *secondary, window, cx);
                }
            },
        );
        let browser_subscription = cx.subscribe(
            &browser_prefix_input,
            |this: &mut AppState, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.refresh_browser(cx);
                }
            },
        );

        // Double-clicking a result row opens the right-hand detail panel.
        let table_subscription = cx.subscribe_in(
            &table,
            window,
            |this: &mut AppState, table, event: &TableEvent, window, cx| {
                if let TableEvent::DoubleClickedRow(row_ix) = event {
                    let row_ix = *row_ix;
                    let detail = {
                        let state = table.read(cx);
                        let delegate = state.delegate();
                        capture_record_detail(&delegate.columns, &delegate.rows, row_ix)
                    };
                    if let Some((columns, values)) = detail {
                        this.detail_columns = columns;
                        this.detail_values = values;
                        this.detail_row_ix = Some(row_ix);
                        this.detail_open = true;
                        this.detail_search.update(cx, |state, cx| {
                            state.set_value("", window, cx);
                        });
                        cx.notify();
                    }
                }
            },
        );
        let detail_search_subscription =
            cx.subscribe(&detail_search, |this: &mut AppState, _, event, cx| {
                if matches!(event, InputEvent::Change) && this.detail_open {
                    cx.notify();
                }
            });

        let mcp_host_init = config.mcp.host.clone();
        let mcp_port_init = config.mcp.port.to_string();
        let mcp_host_input = cx.new(|cx| InputState::new(window, cx).default_value(mcp_host_init));
        let mcp_port_input = cx.new(|cx| InputState::new(window, cx).default_value(mcp_port_init));

        // Stop the in-process MCP server when the app quits (McpService::drop
        // also covers any path where the entity is dropped without a quit
        // callback).
        let quit_subscription = cx.on_app_quit(|this: &mut AppState, _cx| {
            this.mcp.stop();
            async {}
        });

        let engine_slot = EngineSlot::new(Arc::clone(&engine));
        let initial_heights = initial_heights();

        let export_filename = cx.new(|cx| InputState::new(window, cx));
        export_filename.update(cx, |state, cx| {
            state.set_placeholder(
                t!("main.export_filename_placeholder").to_string(),
                window,
                cx,
            )
        });
        let export_dir = std::env::var(ENV_EXPORT_DIR)
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                default_export_dir().unwrap_or_else(|_| std::env::temp_dir().join("duckanything"))
            });

        Self {
            engine,
            engine_slot,
            config,
            base,
            outcomes,
            sql_input,
            sql_editor_height: initial_heights.sql_editor,
            results_height: Rc::new(Cell::new(initial_heights.results)),
            agent,
            running: false,
            pagination: Pagination::new(PAGE_SIZE),
            result_rows: 0,
            elapsed_ms: None,
            truncated: false,
            last_base_sql: None,
            query_error: None,
            table,
            detail_open: false,
            detail_columns: Vec::new(),
            detail_values: Vec::new(),
            detail_row_ix: None,
            detail_search,
            notice,
            dialog: AddDialog {
                open: false,
                tab: 0,
                editing_path: None,
                s3_connection_id: None,
                error: None,
                browsing: false,
                use_ssl: false,
                lazy_load: true,
                file_path,
                file_alias,
                s3_alias,
                s3_path,
                endpoint,
                access_key,
                secret_key,
                region,
                url_style,
            },
            browser: BrowserState::default(),
            browser_prefix_input,
            browser_open: false,
            browser_connection_id: None,
            table_browser_path: None,
            browser_loading: false,
            browser_generation: 0,
            mcp_dialog_open: false,
            mcp_host_input,
            mcp_port_input,
            mcp_copied: None,
            mcp: McpService::default(),
            export_dialog: ExportDialog {
                open: false,
                format: ExportFormat::Csv,
                filename: export_filename,
                overwrite: false,
                browsing: false,
                busy: false,
                error: None,
                success: None,
            },
            export_dir,
            _subscriptions: vec![
                subscription,
                run_subscription,
                ask_subscription,
                browser_subscription,
                table_subscription,
                detail_search_subscription,
                quit_subscription,
            ],
        }
    }

    /// Reads the editor text and starts a fresh query from page 0.
    fn run_current_query(&mut self, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let sql = self.sql_input.read(cx).value().trim().to_string();
        if sql.is_empty() {
            self.query_error = Some(t!("main.sql_empty").to_string());
            cx.notify();
            return;
        }
        self.start_query(sql, 0, true, cx);
    }

    /// Rewrites the editor SQL for `page` and runs it off the UI thread.
    fn start_query(
        &mut self,
        base_sql: String,
        page: u64,
        new_query: bool,
        cx: &mut Context<Self>,
    ) {
        if self.running {
            return;
        }
        if new_query {
            self.pagination.page_size = PAGE_SIZE;
            self.pagination.reset();
            self.last_base_sql = Some(base_sql.clone());
            self.truncated = false;
        }
        self.pagination.page = page;
        self.query_error = None;
        self.running = true;
        cx.notify();

        let page_size = self.pagination.page_size;
        let paged_sql = rewrite_pagination(&base_sql, self.pagination.page, page_size);
        let engine = Arc::clone(&self.engine);
        let want_count = new_query && !is_count_query(&base_sql);
        let task = cx.background_spawn(async move {
            let started = Instant::now();
            let result = engine.run_query(&paged_sql);
            let elapsed_ms = started.elapsed().as_millis();
            let total = match &result {
                Ok(_) if want_count => engine
                    .run_query(&count_query(&base_sql))
                    .ok()
                    .and_then(|r| count_value(&r)),
                _ => None,
            };
            (result, elapsed_ms, total)
        });
        cx.spawn(async move |this, cx| {
            let (result, elapsed_ms, total) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.running = false;
                match result {
                    Ok(query_result) => {
                        let rows = query_result.rows.len();
                        this.result_rows = rows;
                        this.elapsed_ms = Some(elapsed_ms);
                        this.truncated = query_result.truncated.is_some();
                        // A short page means the end of the result set: it
                        // bounds the total when count(*) did not run.
                        if this.pagination.total_rows.is_none() && rows < page_size as usize {
                            this.pagination.total_rows =
                                Some(this.pagination.offset() + rows as u64);
                        }
                        if let Some(total) = total {
                            this.pagination.total_rows = Some(total);
                        }
                        this.table.update(cx, |state, cx| {
                            state.delegate_mut().set(query_result);
                            state.refresh(cx);
                        });
                    }
                    Err(e) => {
                        this.query_error = Some(e.to_string());
                        this.elapsed_ms = None;
                        this.result_rows = 0;
                        this.table.update(cx, |state, cx| {
                            state.delegate_mut().clear();
                            state.refresh(cx);
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Moves to the previous/next page using the last executed query.
    fn goto_page(&mut self, prev: bool, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let Some(base) = self.last_base_sql.clone() else {
            return;
        };
        if prev {
            if !self.pagination.can_prev() {
                return;
            }
            self.pagination.prev();
        } else {
            if !self.pagination.can_next() {
                return;
            }
            self.pagination.next();
        }
        let page = self.pagination.page;
        self.start_query(base, page, false, cx);
    }

    fn set_sql(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.sql_input
            .update(cx, |state, cx| state.set_value(sql.to_string(), window, cx));
    }

    /// Prefills the S3 tab from the connection selected by
    /// `dialog.s3_connection_id`; a brand new connection starts blank with
    /// the MinIO-friendly defaults (us-east-1 / path style / no TLS).
    fn prefill_s3(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let section = self.dialog.s3_connection_id.as_deref().and_then(|id| {
            self.config
                .s3_connections
                .iter()
                .find(|s| s.id() == Some(id))
                .cloned()
        });
        let has_config = section
            .as_ref()
            .is_some_and(|section| s3_section_to_config(section).is_some());
        let section = section.unwrap_or_default();

        let endpoint = section.endpoint.unwrap_or_default();
        let access_key = section.access_key_id.unwrap_or_default();
        let secret_key = section.secret_access_key.unwrap_or_default();
        let region = if has_config {
            section.region.unwrap_or_default()
        } else {
            "us-east-1".to_string()
        };
        let url_style = section.url_style.unwrap_or_else(|| "path".to_string());
        self.dialog.use_ssl = section.use_ssl.unwrap_or(false);
        // While editing an S3 *file source* the alias field renames the file
        // source (the connection's own alias is preserved on save), so
        // prefill it with the mount record's alias instead.
        let alias = if self.editing_s3_file() {
            let editing = self.dialog.editing_path.clone().unwrap_or_default();
            self.config
                .mounts
                .iter()
                .find(|r| r.path == editing)
                .and_then(|r| r.alias.clone())
                .unwrap_or_default()
        } else {
            section.alias.unwrap_or_default()
        };

        self.dialog
            .s3_alias
            .update(cx, |state, cx| state.set_value(alias, window, cx));
        self.dialog
            .endpoint
            .update(cx, |state, cx| state.set_value(endpoint, window, cx));
        self.dialog
            .access_key
            .update(cx, |state, cx| state.set_value(access_key, window, cx));
        self.dialog
            .secret_key
            .update(cx, |state, cx| state.set_value(secret_key, window, cx));
        self.dialog
            .region
            .update(cx, |state, cx| state.set_value(region, window, cx));
        self.dialog
            .url_style
            .update(cx, |state, cx| state.set_value(url_style, window, cx));
        // The optional object path: while editing an S3 file source it is the
        // path being edited, otherwise it starts empty.
        let s3_path = self
            .dialog
            .editing_path
            .clone()
            .filter(|p| is_s3_path(p))
            .unwrap_or_default();
        self.dialog
            .s3_path
            .update(cx, |state, cx| state.set_value(s3_path, window, cx));
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.config.sidebar_collapsed = !self.config.sidebar_collapsed;
        if let Err(e) = self.config.save_to(&self.base) {
            self.notice = Some(SourceError::from(e).to_string());
        }
        cx.notify();
    }

    /// Drops browser entries/prefix and ignores any in-flight listing after
    /// the S3 connection changes.
    fn reset_browser(&mut self) {
        self.browser = BrowserState::default();
        self.browser_loading = false;
        self.browser_generation += 1;
    }

    /// Lists the prefix typed in the browser panel (or the current prefix when
    /// the input is empty). At the bucket root (blank or a bare scheme like
    /// `s3://`) it lists buckets via `engine.list_s3_buckets` and maps names to
    /// `s3://<name>/` directory entries; otherwise it lists objects via
    /// `engine.list_remote_files`. Runs on a background thread; the result (or
    /// the error) is shown inside the panel.
    fn refresh_browser(&mut self, cx: &mut Context<Self>) {
        let Some(conn_id) = self.browser_connection_id.clone() else {
            return;
        };
        if !browser_visible(&self.config.s3_connections, Some(&conn_id)) {
            return;
        }
        let typed = self
            .browser_prefix_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let raw = if typed.is_empty() {
            self.browser.prefix.clone()
        } else {
            typed
        };
        let prefix = self.browser.navigate(&raw);
        let at_bucket_root = is_bucket_root(&prefix);
        self.browser_loading = true;
        self.browser_generation += 1;
        let generation = self.browser_generation;
        let engine = Arc::clone(&self.engine);
        let task = cx.background_spawn(async move {
            if at_bucket_root {
                engine.list_s3_buckets_for(&conn_id).map(|names| {
                    names
                        .into_iter()
                        .map(|name| format!("s3://{name}/"))
                        .collect::<Vec<_>>()
                })
            } else {
                engine.list_remote_files_for(&conn_id, &prefix, LIST_LIMIT)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.browser_generation != generation {
                    return;
                }
                this.browser_loading = false;
                match result {
                    Ok(entries) => this.browser.set_entries(entries),
                    Err(e) => this.browser.fail(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Sets the browser prefix input to `prefix` and lists it.
    fn open_browser_prefix(&mut self, prefix: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.browser_prefix_input.update(cx, |state, cx| {
            state.set_value(prefix.to_string(), window, cx)
        });
        self.refresh_browser(cx);
    }

    fn open_add_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog.open = true;
        self.dialog.tab = 0;
        self.dialog.editing_path = None;
        self.dialog.s3_connection_id = None;
        self.dialog.lazy_load = true;
        self.dialog.error = None;
        self.dialog
            .file_path
            .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        self.dialog
            .file_alias
            .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        self.prefill_s3(window, cx);
        cx.notify();
    }

    fn open_edit_dialog(
        &mut self,
        path: String,
        alias: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dialog.open = true;
        // S3 file sources (`s3://…`) edit on the S3 tab, which carries the
        // object path field; everything else stays on the file tab.
        self.dialog.tab = if is_s3_path(&path) { 1 } else { 0 };
        // An S3 file source belongs to a connection; remember it so the S3
        // tab edits the right connection's settings.
        self.dialog.s3_connection_id = if is_s3_path(&path) {
            self.config
                .mounts
                .iter()
                .find(|r| r.path == path)
                .and_then(|r| r.s3.clone())
        } else {
            None
        };
        self.dialog.editing_path = Some(path.clone());
        self.dialog.lazy_load = lazy_load_for_edit(&self.config.mounts, &path);
        self.dialog.error = None;
        self.dialog
            .file_path
            .update(cx, |state, cx| state.set_value(path, window, cx));
        self.dialog.file_alias.update(cx, |state, cx| {
            state.set_value(alias.unwrap_or_default(), window, cx)
        });
        self.prefill_s3(window, cx);
        cx.notify();
    }

    /// Opens the dialog on the S3 tab to edit the connection called `id`
    /// (clicked via the pencil button on a connection row in the sidebar).
    fn open_edit_s3_connection(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .config
            .s3_connections
            .iter()
            .any(|s| s.id() == Some(id.as_str()))
        {
            return;
        }
        self.dialog.open = true;
        self.dialog.tab = 1;
        self.dialog.editing_path = None;
        self.dialog.s3_connection_id = Some(id);
        self.dialog.error = None;
        self.dialog
            .file_path
            .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        self.dialog
            .file_alias
            .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        self.prefill_s3(window, cx);
        cx.notify();
    }

    fn close_dialog(&mut self, cx: &mut Context<Self>) {
        self.dialog.open = false;
        self.dialog.error = None;
        cx.notify();
    }

    /// Opens the native file picker and fills the selected path into the file
    /// tab's path field (routing `s3://` selections to the S3 tab).
    fn browse_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Re-entry guard: a second click while the panel is open would spawn a
        // second native picker (the first one is still awaiting its result).
        if self.dialog.browsing {
            return;
        }
        self.dialog.browsing = true;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            // Every outcome (selection, cancel, error) clears the guard.
            let result = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.dialog.browsing = false;
                if let Ok(Ok(Some(paths))) = result
                    && let Some(selected) = browsed_path_from_selection(&paths)
                {
                    this.dialog.tab = selected.tab;
                    this.dialog.error = None;
                    this.dialog.file_path.update(cx, |state, cx| {
                        state.set_value(selected.text.clone(), window, cx)
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Persists host/port into `[mcp]` (blank host / port 0 keep old value).
    fn save_mcp_settings(&mut self, host: &str, port: u16) {
        let host = host.trim();
        if !host.is_empty() {
            self.config.mcp.host = host.to_string();
        }
        if port != 0 {
            self.config.mcp.port = port;
        }
        if let Err(e) = self.config.save_to(&self.base) {
            self.notice = Some(t!("main.save_mcp_settings_failed", error = e).to_string());
        }
    }

    fn open_mcp_dialog(&mut self, cx: &mut Context<Self>) {
        self.mcp_copied = None;
        self.mcp_dialog_open = true;
        cx.notify();
    }

    fn close_mcp_dialog(&mut self, cx: &mut Context<Self>) {
        self.mcp_dialog_open = false;
        self.mcp_copied = None;
        // Persist typed host/port when valid; invalid input keeps the old value.
        let host = self.mcp_host_input.read(cx).value().trim().to_string();
        let port = self
            .mcp_port_input
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0);
        if !host.is_empty() || port.is_some() {
            let host_to_save = if host.is_empty() {
                self.config.mcp.host.clone()
            } else {
                host
            };
            let port_to_save = port.unwrap_or(self.config.mcp.port);
            self.save_mcp_settings(&host_to_save, port_to_save);
        }
        cx.notify();
    }

    /// Validates host/port, starts the in-process MCP HTTP server sharing
    /// the GUI's engine and polls `/health` in the background for up to
    /// `HEALTH_TIMEOUT`.
    fn start_mcp(&mut self, cx: &mut Context<Self>) {
        let host = self.mcp_host_input.read(cx).value().trim().to_string();
        let port_raw = self.mcp_port_input.read(cx).value().trim().to_string();
        let Some(port) = port_raw.parse::<u16>().ok() else {
            self.mcp
                .set_failed(t!("main.invalid_port", port = port_raw).to_string());
            cx.notify();
            return;
        };
        if let Err(msg) = validate_host_port(&host, port) {
            self.mcp.set_failed(msg);
            cx.notify();
            return;
        }
        self.save_mcp_settings(&host, port);

        match self.mcp.start(&host, port, self.engine_slot.clone()) {
            Ok(generation) => {
                let probe_host = host.clone();
                let task = cx.background_spawn(async move {
                    wait_for_health(&probe_host, port, HEALTH_TIMEOUT)
                });
                cx.spawn(async move |this, cx| {
                    let ready = task.await;
                    let _ = this.update(cx, |this, cx| {
                        // A stop/restart happened while we were polling.
                        if this.mcp.generation != generation {
                            return;
                        }
                        if ready {
                            this.mcp.status = McpStatus::Running;
                            this.mcp.error = None;
                        } else {
                            // fail_start surfaces the server thread's startup
                            // error (e.g. port already in use) itself.
                            this.mcp.fail_start();
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Err(msg) => self.mcp.set_failed(msg),
        }
        cx.notify();
    }

    fn stop_mcp(&mut self, cx: &mut Context<Self>) {
        self.mcp.stop();
        cx.notify();
    }

    fn cycle_mcp_log_level(&mut self, cx: &mut Context<Self>) {
        let current = self.config.mcp.log_level.as_str();
        let idx = LOG_LEVELS
            .iter()
            .position(|level| *level == current)
            .unwrap_or(0);
        let next = LOG_LEVELS[(idx + 1) % LOG_LEVELS.len()].to_string();
        self.config.mcp.log_level = next;
        if let Err(e) = self.config.save_to(&self.base) {
            self.notice = Some(t!("main.save_mcp_settings_failed", error = e).to_string());
        }
        cx.notify();
    }

    fn copy_text(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.mcp_copied = Some(text);
        cx.notify();
    }

    fn submit_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.dialog.file_path.read(cx).value().trim().to_string();
        let alias_text = self.dialog.file_alias.read(cx).value().trim().to_string();
        let alias = if alias_text.is_empty() {
            None
        } else {
            Some(alias_text.as_str())
        };

        match validate_path_field(&path) {
            Err(e) => {
                self.dialog.error = Some(e.to_string());
                cx.notify();
            }
            Ok(kind) if kind.tab() == 1 => {
                // `s3://` paths belong to the S3 tab; carry the path over and
                // switch instead of erroring.
                self.dialog.tab = 1;
                self.dialog.error = None;
                self.dialog
                    .s3_path
                    .update(cx, |state, cx| state.set_value(path, window, cx));
                cx.notify();
            }
            Ok(_) => {
                let editing = self.dialog.editing_path.clone();
                let lazy_load = dialog_lazy_load(self.dialog.lazy_load, &path);
                let result = match &editing {
                    Some(old_path) => edit_mount(
                        &self.engine,
                        &self.base,
                        &mut self.config,
                        old_path,
                        &path,
                        alias,
                        None,
                        lazy_load,
                    ),
                    None => add_mount(
                        &self.engine,
                        &self.base,
                        &mut self.config,
                        &path,
                        alias,
                        None,
                        lazy_load,
                    ),
                };
                self.handle_mount_result(result, path, alias, editing, lazy_load, cx);
            }
        }
    }

    fn handle_mount_result(
        &mut self,
        result: Result<MountInfo, SourceError>,
        path: String,
        alias: Option<&str>,
        editing_path: Option<String>,
        lazy_load: bool,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(info) => {
                let fallback_notice = lazy_fallback_notice(&info);
                let outcome = RestoreOutcome {
                    record: MountRecord {
                        path: path.clone(),
                        alias: alias.map(str::to_string),
                        s3: None,
                        lazy_load,
                    },
                    mounted: Some(info),
                    error: None,
                };
                match editing_path {
                    Some(old_path) => {
                        if let Some(slot) =
                            self.outcomes.iter_mut().find(|o| o.record.path == old_path)
                        {
                            *slot = outcome;
                        } else {
                            self.outcomes.push(outcome);
                        }
                    }
                    None => self.outcomes.push(outcome),
                }
                self.dialog.open = false;
                self.dialog.error = None;
                self.notice = fallback_notice;
            }
            Err(e) => {
                self.dialog.error = Some(e.to_string());
            }
        }
        cx.notify();
    }

    /// Whether the dialog is editing an S3 file source (`s3://` path) — in
    /// that mode the S3 tab's 别名 field renames the file source, not the
    /// S3 connection.
    fn editing_s3_file(&self) -> bool {
        self.dialog.editing_path.as_deref().is_some_and(is_s3_path)
    }

    fn submit_s3(&mut self, cx: &mut Context<Self>) {
        let alias = self.dialog.s3_alias.read(cx).value();
        let endpoint = self.dialog.endpoint.read(cx).value();
        let access_key = self.dialog.access_key.read(cx).value();
        let secret_key = self.dialog.secret_key.read(cx).value();
        let region = self.dialog.region.read(cx).value();
        let url_style = self.dialog.url_style.read(cx).value();
        let mut section = build_s3_section(
            &alias,
            &endpoint,
            &access_key,
            &secret_key,
            &region,
            self.dialog.use_ssl,
            &url_style,
        );
        let editing_file = self.editing_s3_file();
        let existing_pos = self.dialog.s3_connection_id.as_deref().and_then(|id| {
            self.config
                .s3_connections
                .iter()
                .position(|s| s.id() == Some(id))
        });
        let has_config = s3_section_to_config(&section).is_some();

        if editing_file {
            // The 别名 field renames the file source (see submit_s3_path):
            // keep the edited connection's id and alias untouched.
            section.id = self.dialog.s3_connection_id.clone();
            if let Some(pos) = existing_pos {
                section.alias = self.config.s3_connections[pos].alias.clone();
            }
        } else if let Some(id) = self.dialog.s3_connection_id.clone() {
            // Editing an existing connection: id is stable, alias editable.
            section.id = Some(id);
        } else if has_config {
            // Brand new connection: generate a unique id from alias/endpoint.
            section.id = Some(unique_connection_id(
                &self.config.s3_connections,
                &section.base_id(),
            ));
        } else {
            self.dialog.error = Some(t!("main.endpoint_required").to_string());
            cx.notify();
            return;
        }

        let unchanged = existing_pos.is_some_and(|pos| self.config.s3_connections[pos] == section);
        // A file edit whose connection is not in the config (only env/default
        // S3 exists) has nothing to persist for the connection.
        let skip_apply = editing_file && existing_pos.is_none() && !has_config;
        if !unchanged && !skip_apply {
            match apply_s3_change(&Config::default(), &self.base, &mut self.config, &section) {
                Ok((engine, outcomes)) => {
                    self.engine = Arc::new(engine);
                    self.engine_slot.set(Arc::clone(&self.engine));
                    self.outcomes = outcomes;
                    self.reset_browser();
                }
                Err(e) => {
                    self.dialog.error = Some(e.to_string());
                    cx.notify();
                    return;
                }
            }
        }
        if has_config {
            self.dialog.s3_connection_id = section.id().map(str::to_string);
        } else {
            // The connection was removed (empty endpoint on an existing id).
            self.dialog.s3_connection_id = None;
        }

        // Connection settings are saved; now mount (or replace) the optional
        // object path typed in the 路径 field.
        self.submit_s3_path(cx);
    }

    /// Mounts the file whose path was typed in the S3 tab's 路径 field, or —
    /// while editing an S3 file source — replaces the old path with it. With
    /// an empty field this is a connection-only save (dialog just closes).
    fn submit_s3_path(&mut self, cx: &mut Context<Self>) {
        let raw = self.dialog.s3_path.read(cx).value().trim().to_string();
        if raw.is_empty() {
            self.dialog.open = false;
            self.dialog.error = None;
            self.notice = None;
            cx.notify();
            return;
        }
        // Accept a bare `bucket/key` by prefixing the scheme.
        let path = if is_s3_path(&raw) {
            raw
        } else {
            format!("s3://{raw}")
        };
        let editing = self.dialog.editing_path.clone().filter(|p| is_s3_path(p));
        // While editing an S3 file source the 别名 field renames the file
        // source; when adding, the field belongs to the S3 connection.
        let file_alias = editing.as_ref().map(|_| {
            let text = self.dialog.s3_alias.read(cx).value().trim().to_string();
            (!text.is_empty()).then_some(text)
        });
        let edit_alias = file_alias.as_ref().and_then(|a| a.as_deref());
        // The connection the S3 dialog tab is currently editing/creating.
        let s3_connection = self.dialog.s3_connection_id.clone();
        // S3 objects are never local SQLite files; the flag is only carried
        // so an existing S3 record is preserved across an edit.
        let lazy_load = true;
        let result = match &editing {
            Some(old_path) => edit_mount(
                &self.engine,
                &self.base,
                &mut self.config,
                old_path,
                &path,
                edit_alias,
                s3_connection.as_deref(),
                lazy_load,
            ),
            None => add_mount(
                &self.engine,
                &self.base,
                &mut self.config,
                &path,
                edit_alias,
                s3_connection.as_deref(),
                lazy_load,
            ),
        };
        match result {
            Ok(info) => {
                let fallback_notice = lazy_fallback_notice(&info);
                let outcome = RestoreOutcome {
                    record: MountRecord {
                        path: path.clone(),
                        alias: edit_alias.map(str::to_string),
                        s3: s3_connection,
                        lazy_load,
                    },
                    mounted: Some(info),
                    error: None,
                };
                match editing {
                    Some(old_path) => {
                        if let Some(slot) =
                            self.outcomes.iter_mut().find(|o| o.record.path == old_path)
                        {
                            *slot = outcome;
                        } else {
                            self.outcomes.push(outcome);
                        }
                    }
                    None => self.outcomes.push(outcome),
                }
                self.dialog.open = false;
                self.dialog.error = None;
                self.notice = fallback_notice;
            }
            Err(e) => {
                self.dialog.error = Some(e.to_string());
            }
        }
        cx.notify();
    }

    /// Adds an `s3://` file from the browser's right-click menu as a data
    /// source: mounts it in the engine (httpfs + S3 settings are applied on
    /// first remote mount) and appends the record to `data_sources.toml`.
    fn add_s3_source(&mut self, path: String, cx: &mut Context<Self>) {
        // The browser is opened per connection, so the object belongs to the
        // connection currently being browsed.
        let connection_id = self.browser_connection_id.clone();
        match add_mount(
            &self.engine,
            &self.base,
            &mut self.config,
            &path,
            None,
            connection_id.as_deref(),
            true,
        ) {
            Ok(info) => {
                self.outcomes.push(RestoreOutcome {
                    record: MountRecord {
                        path: path.clone(),
                        alias: None,
                        s3: connection_id,
                        lazy_load: true,
                    },
                    mounted: Some(info),
                    error: None,
                });
                self.notice = None;
            }
            Err(e) => {
                self.notice = Some(e.to_string());
            }
        }
        cx.notify();
    }

    fn remove_source(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        // Capture the view name before removal: if the editor still holds a
        // query against this source (e.g. the auto-filled preview from a
        // double-click), clear it so the next run does not fail with
        // "table does not exist".
        let view_name = find_by_path(&self.engine, path).map(|m| m.view_name.to_string());
        match remove_mount(&self.engine, &self.base, &mut self.config, path) {
            Ok(()) => {
                self.outcomes.retain(|o| o.record.path != path);
                if self.table_browser_path.as_deref() == Some(path) {
                    self.table_browser_path = None;
                }
                self.notice = None;
                if let Some(view) = view_name {
                    let sql = self.sql_input.read(cx).value().to_string();
                    if sql.contains(&view) || sql.contains(path) {
                        self.set_sql("", window, cx);
                        self.notice =
                            Some(t!("main.delete_source_notice", path = path).to_string());
                    }
                }
            }
            Err(e) => {
                self.notice = Some(e.to_string());
            }
        }
        cx.notify();
    }

    /// Removes an S3 connection together with every mounted source that
    /// belongs to it. The editor is cleared when it still holds a query
    /// referencing one of the removed sources (same rule as
    /// [`Self::remove_source`]).
    fn remove_s3_connection_action(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Capture editor SQL + the view names of the mounts that are about to
        // disappear, so a stale preview query can be detected afterwards.
        let sql_before = self.sql_input.read(cx).value().to_string();
        let affected: Vec<String> = self
            .config
            .mounts
            .iter()
            .filter(|r| r.s3.as_deref() == Some(id))
            .filter_map(|r| find_by_path(&self.engine, &r.path).map(|m| m.view_name.to_string()))
            .collect();
        match remove_s3_connection(&Config::default(), &self.base, &mut self.config, id) {
            Ok((engine, outcomes, removed_paths)) => {
                self.engine = Arc::new(engine);
                self.engine_slot.set(Arc::clone(&self.engine));
                self.outcomes = outcomes;
                if self.browser_connection_id.as_deref() == Some(id) {
                    self.reset_browser();
                }
                if self
                    .table_browser_path
                    .as_ref()
                    .is_some_and(|p| !self.outcomes.iter().any(|o| o.record.path == *p))
                {
                    self.table_browser_path = None;
                }
                self.notice = None;
                let hit = sql_before.contains(id)
                    || removed_paths.iter().any(|p| sql_before.contains(p))
                    || affected.iter().any(|v| sql_before.contains(v));
                if hit {
                    self.set_sql("", window, cx);
                    self.notice = Some(t!("main.delete_s3_notice").to_string());
                }
            }
            Err(e) => {
                self.notice = Some(e.to_string());
            }
        }
        cx.notify();
    }

    fn tab_button(&self, index: usize, label: impl IntoElement, cx: &Context<Self>) -> AnyElement {
        let active = self.dialog.tab == index;
        div()
            .id(format!("dialog-tab-{index}"))
            .px(px(12.0))
            .py(px(6.0))
            .rounded(px(4.0))
            .cursor_pointer()
            .bg(rgb(if active { BG_TAB_ACTIVE } else { BG_DIALOG }))
            .text_sm()
            .text_color(rgb(if active { TEXT } else { TEXT_MUTED }))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.dialog.tab = index;
                this.dialog.error = None;
                cx.notify();
            }))
            .into_any_element()
    }

    fn render_sidebar(&self, cx: &Context<Self>) -> AnyElement {
        if self.config.sidebar_collapsed {
            return div()
                .w(px(30.0))
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .pt(px(6.0))
                .bg(rgb(BG_PANEL))
                .child(
                    Button::new("sidebar-expand")
                        .label("▸")
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                )
                .into_any_element();
        }

        let rows = self.outcomes.iter().enumerate().map(|(idx, outcome)| {
            let failed = !outcome.ok();
            let path = outcome.record.path.clone();
            let view_name = outcome
                .mounted
                .as_ref()
                .map(|info| info.view_name.clone())
                .unwrap_or_else(|| derived_view_label(&path));
            // Same alias rule as the S3 row: user alias wins, then the
            // engine-resolved view name / file stem.
            let display = alias_or_fallback(outcome.record.alias.as_deref(), &view_name);
            let view_label = if failed {
                format!("⚠ {display}")
            } else {
                display.clone()
            };
            let file_text = file_label(&path);
            let group = format!("source-row-{idx}");

            let click_view = view_name.clone();
            let click_views = outcome.mounted.as_ref().map(|info| info.views.clone());
            let click_is_db = outcome
                .mounted
                .as_ref()
                .is_some_and(|info| matches!(info.format, FileFormat::Sqlite | FileFormat::DuckDb));
            let click_ok = !failed;
            let click_path = path.clone();
            let edit_path = path.clone();
            let edit_alias = outcome.record.alias.clone();
            let remove_path = path.clone();

            div()
                .id(format!("source-row-{idx}"))
                .group(group.clone())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_1()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(BG_ROW_HOVER)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    // Database mounts (SQLite/DuckDB): the stem alone is not
                    // queryable, so open the table browser and let the user
                    // pick a table — even for single-table files, so the
                    // behavior is consistent for every database mount.
                    if click_is_db || click_views.as_ref().is_some_and(|views| views.len() > 1) {
                        this.table_browser_path = Some(click_path.clone());
                        this.browser_open = false;
                        cx.notify();
                        return;
                    }
                    let sql = match click_views.as_ref() {
                        Some(views) => template_sql_for_views(views, &click_view),
                        None => template_sql(&click_view),
                    };
                    this.set_sql(&sql, window, cx);
                    // Picking a local file source is unrelated to the S3
                    // browser: hide the panel so it does not linger.
                    this.browser_open = false;
                    if click_ok {
                        this.run_current_query(cx);
                    } else {
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(if failed { TEXT_DISABLED } else { TEXT }))
                                .truncate()
                                .child(view_label),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(TEXT_MUTED))
                                .truncate()
                                .child(file_text),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .opacity(0.0)
                        .group_hover(group, |style| style.opacity(1.0))
                        .child(
                            Button::new(format!("source-edit-{idx}"))
                                .label("✎")
                                .ghost()
                                .compact()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_edit_dialog(
                                        edit_path.clone(),
                                        edit_alias.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(format!("source-remove-{idx}"))
                                .label("✕")
                                .ghost()
                                .compact()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.remove_source(&remove_path, window, cx);
                                })),
                        ),
                )
        });

        // Every configured S3 connection is shown as a source row above the
        // mounted files: clicking one opens the browser for that connection
        // at its bucket root, the ✎ button edits that connection on the S3
        // tab of the dialog.
        let s3_rows: Vec<AnyElement> = self
            .config
            .s3_connections
            .iter()
            .filter_map(|section| {
                let id = section.id()?.to_string();
                let s3 = s3_section_to_config(section)?;
                let endpoint = s3.normalized_endpoint().unwrap_or_default();
                let label = alias_or_fallback(section.alias.as_deref(), "S3");
                let group = format!("source-row-s3-{id}");
                let group_hover = group.clone();
                let click_id = id.clone();
                let edit_id = id.clone();
                let remove_id = id.clone();
                Some(
                    div()
                        .id(format!("source-row-s3-{id}"))
                        .group(group)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(BG_ROW_HOVER)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.browser_connection_id = Some(click_id.clone());
                            this.browser_open = true;
                            this.table_browser_path = None;
                            this.open_browser_prefix("s3://", window, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(rgb(TEXT))
                                        .truncate()
                                        .child(format!("🪣 {label}")),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(TEXT_MUTED))
                                        .truncate()
                                        .child(endpoint),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .opacity(0.0)
                                .group_hover(group_hover, |style| style.opacity(1.0))
                                .child(
                                    Button::new(format!("source-edit-s3-{id}"))
                                        .label("✎")
                                        .ghost()
                                        .compact()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_edit_s3_connection(
                                                edit_id.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new(format!("source-remove-s3-{id}"))
                                        .label("✕")
                                        .ghost()
                                        .compact()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.remove_s3_connection_action(
                                                &remove_id, window, cx,
                                            );
                                        })),
                                ),
                        )
                        .into_any_element(),
                )
            })
            .collect();

        div()
            .w(px(180.0))
            .h_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .bg(rgb(BG_PANEL))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(TEXT))
                            .child(t!("main.datasets")),
                    )
                    .child(
                        Button::new("sidebar-collapse")
                            .label("◂")
                            .ghost()
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                    ),
            )
            .child(
                Button::new("add-source")
                    .label(t!("main.add_source").to_string())
                    .compact()
                    .w_full()
                    .on_click(cx.listener(|this, _, window, cx| this.open_add_dialog(window, cx))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .children(s3_rows)
                    .children(rows),
            )
            .child(
                Button::new("open-mcp-settings")
                    .label(t!("main.mcp_service").to_string())
                    .compact()
                    .w_full()
                    .on_click(cx.listener(|this, _, _, cx| this.open_mcp_dialog(cx))),
            )
            .into_any_element()
    }

    fn render_detail_panel(&self, cx: &Context<Self>) -> AnyElement {
        let row_label = self
            .detail_row_ix
            .map(|row_ix| {
                t!(
                    "main.row_label",
                    row = self.pagination.offset() + row_ix as u64 + 1
                )
                .to_string()
            })
            .unwrap_or_default();
        let query = self.detail_search.read(cx).value();
        let filtered =
            filter_record_fields(&self.detail_columns, &self.detail_values, query.as_str());
        let fields = filtered
            .into_iter()
            .enumerate()
            .map(|(ix, (column, value))| {
                div()
                    .id(format!("detail-field-{ix}"))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .id(format!("detail-key-{ix}"))
                            .w_full()
                            .min_w_0()
                            .child(
                                SelectableText::new(("detail-key", ix), column.clone())
                                    .text_style(detail_key_text_style()),
                            ),
                    )
                    .child(
                        div()
                            .id(format!("detail-value-{ix}"))
                            .w_full()
                            .min_w_0()
                            .child(
                                SelectableText::new(("detail-val", ix), value)
                                    .text_style(detail_value_text_style()),
                            ),
                    )
            })
            .collect::<Vec<_>>();

        div()
            .w(px(320.0))
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(BG_PANEL))
            .border_l_1()
            .border_color(rgb(BG_TAB_ACTIVE))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(BG_TAB_ACTIVE))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .flex_shrink_0()
                                    .child(div().text_sm().child(t!("main.detail_title")))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(TEXT_MUTED))
                                            .child(row_label),
                                    ),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.detail_search)
                                        .aria_label(t!("main.search_fields_aria").to_string())
                                        .small()
                                        .w_full(),
                                ),
                            ),
                    )
                    .child(
                        Button::new("detail-close")
                            .label("✕")
                            .ghost()
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.detail_open = false;
                                cx.notify();
                            })),
                    ),
            )
            .child({
                let body = div()
                    .id("detail-body")
                    .flex()
                    .flex_col()
                    .gap_3()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .px_3()
                    .py_2();
                if fields.is_empty() {
                    body.child(
                        div()
                            .text_sm()
                            .text_color(rgb(TEXT_MUTED))
                            .child(t!("main.no_matching_fields")),
                    )
                } else {
                    body.children(fields)
                }
            })
            .into_any_element()
    }

    /// Applies an incremental vertical drag delta to the two regions next to
    /// `divider`, stopping at their bounds.
    fn drag_divider(&mut self, divider: Divider, delta_y: f32, cx: &mut Context<Self>) {
        let before = PanelHeights {
            agent_question: self.agent.question_height,
            sql_editor: self.sql_editor_height,
            results: self.results_height.get(),
        };
        let after = apply_divider_drag(before, divider, delta_y);
        if after == before {
            return;
        }
        self.agent.question_height = after.agent_question;
        self.sql_editor_height = after.sql_editor;
        if divider == Divider::SqlResults {
            self.results_height.set(after.results);
        }
        cx.notify();
    }

    /// Renders a draggable separator between two main-panel regions. The 6px
    /// band is the hit area (row-resize cursor, hover highlight) and the
    /// visible line is 1px. Dragging uses GPUI's drag gesture; the main
    /// container's `on_drag_move` turns it into height deltas.
    fn render_panel_divider(
        &self,
        id: &'static str,
        divider: Divider,
        cx: &Context<Self>,
    ) -> AnyElement {
        let drag = DividerDrag {
            divider,
            last_y: Rc::new(Cell::new(0.0)),
        };
        div()
            .id(id)
            .w_full()
            .h(px(6.0))
            .flex_none()
            .flex()
            .items_center()
            .cursor_row_resize()
            .occlude()
            .hover(|style| style.bg(rgb(BG_ROW_HOVER)))
            .child(div().w_full().h(px(1.0)).bg(rgb(BG_TAB_ACTIVE)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.stop_propagation()),
            )
            .on_drag(drag, |drag, _, window, cx| {
                drag.last_y.set(window.mouse_position().y.as_f32());
                cx.stop_propagation();
                cx.new(|_| drag.clone())
            })
            .into_any_element()
    }

    fn render_main(&self, cx: &Context<Self>) -> AnyElement {
        let run_label = if self.running {
            t!("main.running")
        } else {
            t!("main.run_sql", shortcut = EXECUTE_SHORTCUT)
        };
        let toolbar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("main.sql_command_label")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("open-export-dialog")
                            .label(t!("main.export_button").to_string())
                            .compact()
                            .xsmall()
                            .disabled(self.running)
                            .on_click(cx.listener(|this, _, _, cx| this.open_export_dialog(cx))),
                    )
                    .child(
                        Button::new("run-query")
                            .label(run_label.to_string())
                            .primary()
                            .compact()
                            .xsmall()
                            .disabled(self.running)
                            .on_click(cx.listener(|this, _, _, cx| this.run_current_query(cx))),
                    ),
            );

        let editor = div()
            .w_full()
            .rounded(px(6.0))
            .bg(rgb(BG_EDITOR))
            .p_2()
            .child(
                Editor::new(&self.sql_input)
                    .appearance(false)
                    .bordered(false)
                    .aria_label(t!("main.sql_editor_aria").to_string())
                    .h(px(self.sql_editor_height))
                    .w_full(),
            );

        let sql_region = div()
            .w_full()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_2()
            .child(toolbar)
            .child(editor);

        let has_columns = !self.table.read(cx).delegate().columns.is_empty();
        let results_content: AnyElement = if has_columns {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .rounded(px(6.0))
                .overflow_hidden()
                .child(DataTable::new(&self.table).stripe(true).bordered(true))
                .into_any_element()
        } else {
            let (hint, color) = match &self.query_error {
                Some(error) => (error.clone(), TEXT_ERROR),
                None => (t!("main.results_placeholder").to_string(), TEXT_MUTED),
            };
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .rounded(px(6.0))
                .bg(rgb(BG_EDITOR))
                .flex()
                .items_center()
                .justify_center()
                .p_3()
                .child(div().text_sm().text_color(rgb(color)).child(hint))
                .into_any_element()
        };

        // The results area is the flexible slot that absorbs window resizes;
        // its measured height feeds divider clamping so it stays within
        // RESULTS_MIN..=RESULTS_MAX.
        let results_measure = self.results_height.clone();
        let results_region = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(RESULTS_MIN))
            .max_h(px(RESULTS_MAX))
            .min_w_0()
            .w_full()
            .child(results_content)
            .on_prepaint(move |bounds, _, _| {
                results_measure.set(bounds.size.height.as_f32());
            });

        let page_label = match self.pagination.page_count() {
            Some(pages) => t!(
                "main.page_label",
                current = self.pagination.page + 1,
                total = pages
            )
            .to_string(),
            None => t!(
                "main.page_label_unknown_total",
                current = self.pagination.page + 1
            )
            .to_string(),
        };
        let can_prev = self.pagination.can_prev() && !self.running;
        let can_next = self.pagination.can_next() && !self.running;
        let pagination_bar = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .child(
                Button::new("page-prev")
                    .label(t!("main.prev_page").to_string())
                    .compact()
                    .xsmall()
                    .disabled(!can_prev)
                    .on_click(cx.listener(|this, _, _, cx| this.goto_page(true, cx))),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(TEXT_MUTED))
                    .child(page_label),
            )
            .child(
                Button::new("page-next")
                    .label(t!("main.next_page").to_string())
                    .compact()
                    .xsmall()
                    .disabled(!can_next)
                    .on_click(cx.listener(|this, _, _, cx| this.goto_page(false, cx))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("main.page_size", count = PAGE_SIZE).to_string()),
            );

        div()
            .flex()
            .flex_1()
            .h_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_1()
            .p_4()
            .bg(rgb(BG_MAIN))
            .child(self.render_agent_panel(cx))
            .child(self.render_panel_divider("divider-agent-sql", Divider::AgentSql, cx))
            .child(sql_region)
            .child(self.render_panel_divider("divider-sql-results", Divider::SqlResults, cx))
            .child(results_region)
            .child(pagination_bar)
            .on_drag_move::<DividerDrag>(cx.listener(
                |this, event: &DragMoveEvent<DividerDrag>, _window, cx| {
                    let (divider, delta_y) = {
                        let drag = event.drag(cx);
                        let y = event.event.position.y.as_f32();
                        let delta_y = y - drag.last_y.replace(y);
                        (drag.divider, delta_y)
                    };
                    cx.stop_propagation();
                    if delta_y != 0.0 {
                        this.drag_divider(divider, delta_y, cx);
                    }
                },
            ))
            .into_any_element()
    }

    /// MinIO/S3 file browser panel: appears between the sidebar and the SQL
    /// editor only after the user opens it via the S3 source row, and
    /// disappears entirely via the ◂ button (no collapsed strip). Directory
    /// rows drill in on click; file rows insert their quoted `s3://` path
    /// into the editor on double-click.
    fn render_browser(&self, cx: &Context<Self>) -> AnyElement {
        let mut rows = Vec::new();
        for (idx, entry) in self.browser.entries.iter().enumerate() {
            let is_dir = is_dir_entry(entry);
            let icon = if is_dir { "📁" } else { "📄" };
            let label = format!("{icon} {}", display_name(&self.browser.prefix, entry));
            let click_entry = entry.clone();
            let row = div()
                .id(format!("browser-entry-{idx}"))
                .flex()
                .flex_row()
                .items_center()
                .px(px(6.0))
                .py(px(4.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(BG_ROW_HOVER)))
                .text_xs()
                .text_color(rgb(if is_dir { TEXT } else { TEXT_MUTED }))
                .overflow_hidden()
                .child(label)
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if is_dir {
                        if event.click_count() == 1 {
                            let prefix = this.browser.enter_dir(&click_entry);
                            this.open_browser_prefix(&prefix, window, cx);
                        }
                    } else if event.click_count() >= 2 {
                        let sql = remote_query_sql(&click_entry);
                        this.set_sql(&sql, window, cx);
                        this.run_current_query(cx);
                    }
                }));
            // File rows get a right-click menu to add the object as a data
            // source (dirs only drill in, so they get no menu).
            let row = if is_dir {
                row.into_any_element()
            } else {
                let menu_entry = entry.clone();
                let entity = cx.entity();
                row.context_menu(move |menu, _, _| {
                    let entry = menu_entry.clone();
                    let entity = entity.clone();
                    menu.item(
                        PopupMenuItem::new(t!("main.add_to_data_source").to_string()).on_click(
                            move |_, _, cx| {
                                let entry = entry.clone();
                                let entity = entity.clone();
                                entity.update(cx, |this, cx| this.add_s3_source(entry, cx));
                            },
                        ),
                    )
                })
                .into_any_element()
            };
            rows.push(row);
        }

        let body: AnyElement = if self.browser_loading {
            div()
                .text_xs()
                .text_color(rgb(TEXT_MUTED))
                .child(t!("main.browser_loading"))
                .into_any_element()
        } else if let Some(error) = &self.browser.error {
            div()
                .text_xs()
                .text_color(rgb(TEXT_ERROR))
                .child(error.clone())
                .into_any_element()
        } else if self.browser.entries.is_empty() {
            let hint = if self.browser.prefix.is_empty() {
                t!("main.browser_prefix_hint")
            } else {
                t!("main.browser_empty")
            };
            div()
                .text_xs()
                .text_color(rgb(TEXT_MUTED))
                .child(hint)
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .children(rows)
                .into_any_element()
        };

        div()
            .w(px(200.0))
            .h_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .bg(rgb(BG_PANEL))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div().text_sm().text_color(rgb(TEXT)).truncate().child(
                            t!(
                                "main.browser_connection_title",
                                name = alias_or_fallback(
                                    self.browser_connection_id
                                        .as_deref()
                                        .and_then(|id| self
                                            .config
                                            .s3_connections
                                            .iter()
                                            .find(|s| s.id() == Some(id)))
                                        .and_then(|s| s.alias.as_deref()),
                                    "S3",
                                )
                            )
                            .to_string(),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("browser-up")
                                    .label("↑")
                                    .ghost()
                                    .compact()
                                    .disabled(!self.browser.can_go_up())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Some(prefix) = this.browser.go_up() {
                                            this.open_browser_prefix(&prefix, window, cx);
                                        }
                                    })),
                            )
                            .child(
                                Button::new("browser-refresh")
                                    .label("⟳")
                                    .ghost()
                                    .compact()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.refresh_browser(cx)),
                                    ),
                            )
                            .child(
                                Button::new("browser-collapse")
                                    .label("◂")
                                    .ghost()
                                    .compact()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.browser_open = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                Input::new(&self.browser_prefix_input)
                    .aria_label(t!("main.s3_prefix_aria").to_string())
                    .w_full(),
            )
            .child(body)
            .into_any_element()
    }

    /// Table browser panel: lists the queryable views of the mounted file at
    /// [`Self::table_browser_path`], mirroring the S3 file browser panel
    /// ([`Self::render_browser`]). Single click fills the SQL editor with a
    /// preview query; double click fills it and runs it immediately.
    fn render_table_browser(&self, cx: &Context<Self>) -> AnyElement {
        let Some(path) = self.table_browser_path.as_deref() else {
            return div().into_any_element();
        };
        let Some(outcome) = self.outcomes.iter().find(|o| o.record.path == path) else {
            // Removed since the panel was opened; the flag is cleared in the
            // remove flows, this is just a render-time safety net.
            return div().into_any_element();
        };
        let display = alias_or_fallback(
            outcome.record.alias.as_deref(),
            &outcome
                .mounted
                .as_ref()
                .map(|info| info.view_name.clone())
                .unwrap_or_default(),
        );

        let rows: Vec<AnyElement> = match outcome.mounted.as_ref() {
            None => vec![
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("main.not_mounted"))
                    .into_any_element(),
            ],
            Some(info) if info.views.is_empty() => vec![
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("main.no_queryable_tables"))
                    .into_any_element(),
            ],
            Some(info) => info
                .views
                .iter()
                .enumerate()
                .map(|(idx, view)| {
                    let label = short_view_name(view, &info.view_name);
                    let click_view = view.clone();
                    div()
                        .id(format!("table-entry-{idx}"))
                        .flex()
                        .flex_row()
                        .items_center()
                        .px(px(6.0))
                        .py(px(4.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(BG_ROW_HOVER)))
                        .text_xs()
                        .text_color(rgb(TEXT))
                        .overflow_hidden()
                        .child(format!("📄 {label}"))
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            this.set_sql(&template_sql(&click_view), window, cx);
                            this.browser_open = false;
                            if event.click_count() >= 2 {
                                this.run_current_query(cx);
                            } else {
                                cx.notify();
                            }
                        }))
                        .into_any_element()
                })
                .collect(),
        };

        div()
            .w(px(200.0))
            .h_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .bg(rgb(BG_PANEL))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(TEXT))
                            .truncate()
                            .child(t!("main.table_browser_title", display = display).to_string()),
                    )
                    .child(
                        Button::new("table-browser-collapse")
                            .label("◂")
                            .ghost()
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.table_browser_path = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .children(rows),
            )
            .into_any_element()
    }

    fn render_status_bar(&self) -> AnyElement {
        let (text, color) = match (&self.query_error, &self.notice) {
            (Some(error), _) => (format!("✗ {error}"), TEXT_ERROR),
            (None, Some(error)) => (error.clone(), TEXT_ERROR),
            (None, None) if self.running => (t!("main.running").to_string(), TEXT_MUTED),
            (None, None) if self.last_base_sql.is_some() => {
                let pages = match self.pagination.page_count() {
                    Some(pages) => format!("{}/{}", self.pagination.page + 1, pages),
                    None => format!("{}/?", self.pagination.page + 1),
                };
                let mut text = t!(
                    "main.status_rows",
                    rows = self.result_rows,
                    ms = self.elapsed_ms.unwrap_or(0),
                    pages = pages
                )
                .to_string();
                if self.truncated {
                    text.push_str(&t!("main.status_truncated"));
                }
                (text, TEXT_MUTED)
            }
            _ => (
                t!("main.status_ready", count = self.outcomes.len()).to_string(),
                TEXT_MUTED,
            ),
        };
        div()
            .h(px(24.0))
            .flex()
            .flex_row()
            .items_center()
            .px(px(8.0))
            .bg(rgb(BG_PANEL))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(color))
                    .truncate()
                    .child(text),
            )
            .into_any_element()
    }

    fn render_file_tab(&self, cx: &Context<Self>) -> AnyElement {
        let show_lazy = should_show_lazy_load(self.dialog.file_path.read(cx).value().as_ref());
        let base = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(field_label(t!("main.file_path_label")))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        Input::new(&self.dialog.file_path)
                            .id("dialog-file-path")
                            .aria_label(t!("main.path_aria").to_string())
                            .flex_1(),
                    )
                    .child(
                        Button::new("dialog-file-browse")
                            .label(t!("main.browse").to_string())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.browse_file(window, cx)),
                            ),
                    ),
            )
            .child(field_label(t!("main.alias_label")))
            .child(
                Input::new(&self.dialog.file_alias)
                    .id("dialog-file-alias")
                    .aria_label(t!("main.alias_aria").to_string())
                    .w_full(),
            );
        if show_lazy {
            base.child(
                Checkbox::new("dialog-file-lazy-load")
                    .label(t!("main.lazy_load_label").to_string())
                    .checked(self.dialog.lazy_load)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.dialog.lazy_load = *checked;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("main.lazy_load_hint").to_string()),
            )
            .into_any_element()
        } else {
            base.into_any_element()
        }
    }

    fn render_s3_tab(&self, cx: &Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(field_label(if self.editing_s3_file() {
                t!("main.file_alias_hint")
            } else {
                t!("main.s3_alias_hint")
            }))
            .child(
                Input::new(&self.dialog.s3_alias)
                    .id("dialog-s3-alias")
                    .aria_label(t!("main.alias_aria").to_string())
                    .w_full(),
            )
            .child(field_label(t!("main.s3_path_label")))
            .child(
                Input::new(&self.dialog.s3_path)
                    .id("dialog-s3-path")
                    .aria_label(t!("main.s3_path_aria").to_string())
                    .w_full(),
            )
            .child(field_label(t!("main.s3_endpoint_label")))
            .child(
                Input::new(&self.dialog.endpoint)
                    .id("dialog-s3-endpoint")
                    .aria_label(t!("main.s3_endpoint_label").to_string())
                    .w_full(),
            )
            .child(field_label(t!("main.s3_access_key_id")))
            .child(
                Input::new(&self.dialog.access_key)
                    .id("dialog-s3-access-key")
                    .aria_label(t!("main.s3_access_key_id").to_string())
                    .w_full(),
            )
            .child(field_label(t!("main.s3_secret_access_key")))
            .child(
                Input::new(&self.dialog.secret_key)
                    .id("dialog-s3-secret-key")
                    .aria_label(t!("main.s3_secret_access_key").to_string())
                    .w_full(),
            )
            .child(field_label(t!("main.s3_region_label")))
            .child(
                Input::new(&self.dialog.region)
                    .id("dialog-s3-region")
                    .aria_label(t!("main.s3_region_aria").to_string())
                    .w_full(),
            )
            .child(
                Checkbox::new("dialog-s3-use-ssl")
                    .label(t!("main.s3_use_ssl").to_string())
                    .checked(self.dialog.use_ssl)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.dialog.use_ssl = *checked;
                        cx.notify();
                    })),
            )
            .child(field_label(t!("main.s3_url_style_label")))
            .child(
                Input::new(&self.dialog.url_style)
                    .id("dialog-s3-url-style")
                    .aria_label(t!("main.s3_url_style_aria").to_string())
                    .w_full(),
            )
            .into_any_element()
    }

    fn open_export_dialog(&mut self, cx: &mut Context<Self>) {
        self.export_dialog.open = true;
        self.export_dialog.error = None;
        self.export_dialog.success = None;
        cx.notify();
    }

    fn close_export_dialog(&mut self, cx: &mut Context<Self>) {
        self.export_dialog.open = false;
        cx.notify();
    }

    /// Opens the native save dialog and fills the picked absolute path into
    /// the filename field (auto-switching the format when the extension
    /// implies one).
    fn browse_export_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.export_dialog.browsing {
            return;
        }
        self.export_dialog.browsing = true;
        let current = self
            .export_dialog
            .filename
            .read(cx)
            .value()
            .trim()
            .to_string();
        let suggested = Path::new(&current)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(&t!("main.export_filename_placeholder"))
            .to_string();
        let task = cx.background_spawn(async move {
            rfd::AsyncFileDialog::new()
                .set_file_name(&suggested)
                .add_filter(
                    t!("main.file_dialog_data_file"),
                    &["csv", "json", "parquet", "duckdb", "db", "md"],
                )
                .add_filter(t!("main.file_dialog_all_files"), &["*"])
                .save_file()
                .await
                .map(|handle| handle.path().to_path_buf())
        });
        cx.spawn_in(window, async move |this, cx| {
            let picked = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.export_dialog.browsing = false;
                if let Some(path) = picked {
                    this.export_dialog.filename.update(cx, |state, cx| {
                        state.set_value(path.to_string_lossy().into_owned(), window, cx)
                    });
                    if let Some(format) = ExportFormat::infer_from_extension(&path) {
                        this.export_dialog.format = format;
                    }
                    this.export_dialog.error = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Re-runs the editor SQL and writes the result to `export_dir/<name>` (or
    /// to an absolute path chosen in the dialog) on a background thread (the
    /// engine export API is synchronous).
    fn submit_export(&mut self, cx: &mut Context<Self>) {
        if self.export_dialog.success.is_some() {
            self.export_dialog.open = false;
            cx.notify();
            return;
        }
        if self.export_dialog.busy {
            return;
        }
        let sql = self.sql_input.read(cx).value().trim().to_string();
        if sql.is_empty() {
            self.export_dialog.error = Some(t!("main.export_empty_sql").to_string());
            cx.notify();
            return;
        }
        let format = self.export_dialog.format;
        let filename = self.export_dialog.filename.read(cx).value().to_string();
        let raw = filename.trim();
        let (target, allow_any_path) = if Path::new(raw).is_absolute() {
            match export_split_absolute(raw, format) {
                Ok(target) => (target, true),
                Err(msg) => {
                    self.export_dialog.error = Some(msg);
                    cx.notify();
                    return;
                }
            }
        } else {
            let name = match export_target_name(raw, format) {
                Ok(name) => name,
                Err(msg) => {
                    self.export_dialog.error = Some(msg);
                    cx.notify();
                    return;
                }
            };
            (self.export_dir.join(&name), false)
        };
        let overwrite = self.export_dialog.overwrite;

        self.export_dialog.busy = true;
        self.export_dialog.error = None;
        self.export_dialog.success = None;
        cx.notify();

        let engine = Arc::clone(&self.engine);
        let task = cx.background_spawn(async move {
            engine.export_query(
                &sql,
                &target,
                format,
                ExportOptions {
                    overwrite,
                    allow_any_path,
                    table_name: None,
                    max_rows: None,
                    timeout_secs: None,
                },
            )
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.export_dialog.busy = false;
                match result {
                    Ok(result) => {
                        this.export_dialog.error = None;
                        this.export_dialog.success = Some(
                            t!(
                                "main.export_success",
                                rows = result.rows_exported,
                                target = result.path.display().to_string()
                            )
                            .to_string(),
                        );
                    }
                    Err(e) => {
                        this.export_dialog.success = None;
                        this.export_dialog.error = Some(e.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "MCP 服务" dialog (W4d): HTTP controls + endpoints + stdio registration
    /// snippet + log level. Endpoint rows and the snippet button copy via
    /// gpui's clipboard API; the log-level button cycles through `LOG_LEVELS`.
    fn render_mcp_dialog(&self, cx: &Context<Self>) -> AnyElement {
        let (status_text, status_color) = match self.mcp.status {
            McpStatus::Stopped => (t!("main.mcp_status_stopped"), TEXT_DISABLED),
            McpStatus::Starting => (t!("main.mcp_status_starting"), 0xe5c07b),
            McpStatus::Running => (t!("main.mcp_status_running"), 0x4ec97a),
            McpStatus::Failed => (t!("main.mcp_status_failed"), TEXT_ERROR),
        };

        let host_value = self.mcp_host_input.read(cx).value().trim().to_string();
        let host_for_urls = if host_value.is_empty() {
            self.config.mcp.host.clone()
        } else {
            host_value
        };
        let port_for_urls = self
            .mcp_port_input
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .unwrap_or(self.config.mcp.port);
        let endpoint_rows = endpoint_urls(&host_for_urls, port_for_urls)
            .into_iter()
            .map(|url| {
                let copy = url.clone();
                div()
                    .id(format!("mcp-endpoint-{url}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(BG_ROW_HOVER)))
                    .on_click(cx.listener(move |this, _, _, cx| this.copy_text(copy.clone(), cx)))
                    .child(div().text_xs().text_color(rgb(TEXT)).child(url))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child(t!("main.copy")),
                    )
            });

        let active = matches!(self.mcp.status, McpStatus::Starting | McpStatus::Running);
        let start_button = Button::new("mcp-start")
            .label(t!("main.start").to_string())
            .primary()
            .compact()
            .disabled(active)
            .on_click(cx.listener(|this, _, _, cx| this.start_mcp(cx)));
        let stop_button = Button::new("mcp-stop")
            .label(t!("main.stop").to_string())
            .compact()
            .disabled(!active)
            .on_click(cx.listener(|this, _, _, cx| this.stop_mcp(cx)));

        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let snippet = stdio_snippet(&exe_dir.to_string_lossy(), Some(self.engine.s3_config()));
        let snippet_for_copy = snippet.clone();

        let log_level = self.config.mcp.log_level.clone();

        let error_block = match &self.mcp.error {
            Some(error) => div()
                .p_2()
                .rounded(px(4.0))
                .bg(rgb(BG_EDITOR))
                .text_xs()
                .text_color(rgb(TEXT_ERROR))
                .child(error.clone()),
            None => div(),
        };

        let copy_hint = match &self.mcp_copied {
            Some(text) => div()
                .text_xs()
                .text_color(rgb(TEXT_MUTED))
                .child(t!("main.mcp_copied", text = text).to_string()),
            None => div(),
        };

        let panel = div()
            .id("mcp-dialog")
            .occlude()
            .w(px(560.0))
            .max_h(px(640.0))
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
                    .child(div().text_lg().child(t!("main.mcp_service")))
                    .child(
                        Button::new("mcp-dialog-close")
                            .label("✕")
                            .ghost()
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| this.close_mcp_dialog(cx))),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("main.http_service")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(8.0))
                            .h(px(8.0))
                            .rounded(px(4.0))
                            .bg(rgb(status_color)),
                    )
                    .child(div().text_sm().child(status_text)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_end()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(t!("main.mcp_host_label")),
                            )
                            .child(
                                Input::new(&self.mcp_host_input)
                                    .id("mcp-host-input")
                                    .aria_label(t!("main.mcp_host_aria").to_string())
                                    .w_full(),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .w(px(110.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(t!("main.port_label")),
                            )
                            .child(
                                Input::new(&self.mcp_port_input)
                                    .id("mcp-port-input")
                                    .aria_label(t!("main.mcp_port_aria").to_string())
                                    .w_full(),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(start_button)
                    .child(stop_button),
            )
            .child(div().flex().flex_col().gap_1().children(endpoint_rows))
            .child(div().h(px(1.0)).bg(rgb(BG_ROW_HOVER)))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("main.mcp_stdio_title")),
            )
            .child(
                div()
                    .p_2()
                    .rounded(px(4.0))
                    .bg(rgb(BG_EDITOR))
                    .child(div().text_xs().text_color(rgb(TEXT)).child(snippet)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        Button::new("mcp-copy-snippet")
                            .label(t!("main.mcp_copy_snippet").to_string())
                            .compact()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_text(snippet_for_copy.clone(), cx)
                            })),
                    )
                    .child(
                        Button::new("mcp-log-level")
                            .label(t!("main.mcp_log_level", level = log_level).to_string())
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| this.cycle_mcp_log_level(cx))),
                    ),
            )
            .child(error_block)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(copy_hint)
                    .child(
                        Button::new("mcp-dialog-done")
                            .label(t!("main.close").to_string())
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| this.close_mcp_dialog(cx))),
                    ),
            );

        div()
            .id("mcp-overlay")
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

    /// "导出查询结果" dialog: format picker, filename, overwrite toggle,
    /// inline error/success and submit/cancel actions.
    fn render_export_dialog(&self, cx: &Context<Self>) -> AnyElement {
        let formats = [
            (ExportFormat::Csv, "CSV"),
            (ExportFormat::Json, "JSON"),
            (ExportFormat::Parquet, "Parquet"),
            (ExportFormat::Duckdb, "DuckDB"),
            (ExportFormat::Markdown, "Markdown"),
        ];
        let format_buttons = formats.into_iter().map(|(format, label)| {
            let button = Button::new(format!("export-format-{}", format.as_str()))
                .label(label)
                .compact()
                .xsmall()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.export_dialog.format = format;
                    cx.notify();
                }));
            if self.export_dialog.format == format {
                button.primary()
            } else {
                button
            }
        });

        let error_row = match &self.export_dialog.error {
            Some(error) => div()
                .text_sm()
                .text_color(rgb(TEXT_ERROR))
                .child(error.clone()),
            None => div(),
        };
        let success_row = match &self.export_dialog.success {
            Some(success) => div()
                .text_sm()
                .text_color(rgb(TEXT_SUCCESS))
                .child(success.clone()),
            None => div(),
        };

        let busy = self.export_dialog.busy;
        let submit_label = if busy {
            t!("main.export_submitting")
        } else if self.export_dialog.success.is_some() {
            t!("main.export_done")
        } else {
            t!("main.export_submit")
        };

        let panel = div()
            .id("export-dialog")
            .occlude()
            .w(px(520.0))
            .max_h(px(640.0))
            .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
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
                    .child(div().text_lg().child(t!("main.export_dialog_title")))
                    .child(
                        Button::new("export-dialog-close")
                            .label("✕")
                            .ghost()
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| this.close_export_dialog(cx))),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("main.export_dialog_desc")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(self.export_dir.display().to_string()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(t!("main.export_dialog_abs_hint")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .children(format_buttons),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(field_label(t!("main.export_filename_label")))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                Input::new(&self.export_dialog.filename)
                                    .id("export-filename-input")
                                    .aria_label(t!("main.export_filename_aria").to_string())
                                    .flex_1(),
                            )
                            .child(
                                Button::new("export-browse")
                                    .label(t!("main.browse").to_string())
                                    .compact()
                                    .xsmall()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.browse_export_target(window, cx)
                                    })),
                            ),
                    ),
            )
            .child(
                Checkbox::new("export-overwrite")
                    .label(t!("main.export_overwrite").to_string())
                    .checked(self.export_dialog.overwrite)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.export_dialog.overwrite = *checked;
                        cx.notify();
                    })),
            )
            .child(error_row)
            .child(success_row)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("export-cancel")
                            .label(t!("main.cancel").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.close_export_dialog(cx))),
                    )
                    .child(
                        Button::new("export-submit")
                            .label(submit_label.to_string())
                            .primary()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.submit_export(cx))),
                    ),
            );

        div()
            .id("export-overlay")
            .occlude()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000aa))
            .on_click(cx.listener(|this, _, _, cx| this.close_export_dialog(cx)))
            .child(panel)
            .into_any_element()
    }

    fn render_dialog(&self, cx: &Context<Self>) -> AnyElement {
        let editing = self.dialog.editing_path.is_some();
        let editing_connection = self.dialog.tab == 1 && self.dialog.s3_connection_id.is_some();
        let title = if editing {
            t!("main.dialog_edit_source")
        } else if editing_connection {
            t!("main.dialog_edit_s3_connection")
        } else {
            t!("main.dialog_add_source")
        };
        let tab = self.dialog.tab;
        let submit_label = match (tab, editing || editing_connection) {
            (0, true) => t!("main.submit_save"),
            (0, false) => t!("main.submit_add"),
            (1, true) => t!("main.submit_save"),
            _ => t!("main.submit_connect"),
        };

        let content = if tab == 0 {
            self.render_file_tab(cx)
        } else {
            self.render_s3_tab(cx)
        };

        let error_row = match &self.dialog.error {
            Some(error) => div()
                .text_sm()
                .text_color(rgb(TEXT_ERROR))
                .child(error.clone()),
            None => div(),
        };

        let panel = div()
            .id("add-source-dialog")
            .occlude()
            .w(px(460.0))
            .max_h(px(720.0))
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
                    .child(div().text_lg().child(title))
                    .child(
                        Button::new("dialog-close")
                            .label("✕")
                            .ghost()
                            .compact()
                            .on_click(cx.listener(|this, _, _, cx| this.close_dialog(cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_1()
                    .child(self.tab_button(0, t!("main.tab_file"), cx))
                    .child(self.tab_button(1, t!("main.tab_s3"), cx)),
            )
            .child(
                div()
                    .id("dialog-content")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(content),
            )
            .child(error_row)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("dialog-cancel")
                            .label(t!("main.cancel").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.close_dialog(cx))),
                    )
                    .child(
                        Button::new("dialog-submit")
                            .label(submit_label.to_string())
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.dialog.tab == 0 {
                                    this.submit_file(window, cx);
                                } else {
                                    this.submit_s3(cx);
                                }
                            })),
                    ),
            );

        div()
            .id("dialog-overlay")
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

impl Render for AppState {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG_MAIN))
            .text_color(rgb(TEXT))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(cx))
                    .children(
                        (self.browser_open
                            && browser_visible(
                                &self.config.s3_connections,
                                self.browser_connection_id.as_deref(),
                            ))
                        .then(|| self.render_browser(cx)),
                    )
                    .children(
                        self.table_browser_path
                            .is_some()
                            .then(|| self.render_table_browser(cx)),
                    )
                    .child(self.render_main(cx))
                    .children(self.detail_open.then(|| self.render_detail_panel(cx))),
            )
            .child(self.render_status_bar());
        if self.dialog.open {
            root = root.child(self.render_dialog(cx));
        }
        if self.mcp_dialog_open {
            root = root.child(self.render_mcp_dialog(cx));
        }
        if self.export_dialog.open {
            root = root.child(self.render_export_dialog(cx));
        }
        if self.agent.settings_open {
            root = root.child(self.render_agent_settings_dialog(cx));
        }
        root
    }
}

// The app owns one window; closing it also stops the in-process MCP server.
gpui_kit::actions!(duckanything, [QuitApp, CloseWindow]);

fn main() {
    rust_i18n::set_locale(resolve_language(&config_base()));
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            if !cfg!(windows) {
                cx.bind_keys([
                    gpui_kit::KeyBinding::new("cmd-q", QuitApp, None),
                    gpui_kit::KeyBinding::new("cmd-w", CloseWindow, None),
                ]);
            } else {
                cx.bind_keys([
                    gpui_kit::KeyBinding::new("ctrl-q", QuitApp, None),
                    gpui_kit::KeyBinding::new("ctrl-w", CloseWindow, None),
                ]);
            }
            cx.on_action(|_: &QuitApp, cx| cx.quit());
            cx.on_action(|_: &CloseWindow, cx| cx.quit());

            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
            // Dark default paints input fields at 30% of the `input` token
            // over the window background, which nearly matches it — lighten
            // the token so inputs read as distinct fields.
            gpui_kit::component::Theme::update(cx, |theme| {
                theme.input = rgb(0x4a4d55).into();
                // Line-number gutter: exactly the SQL editor box color so the
                // gutter blends seamlessly with the input background.
                let mut style = (*theme.highlight_theme).clone();
                style.style.editor_gutter_background = Some(rgb(BG_EDITOR).into());
                theme.highlight_theme = Arc::new(style);
            });

            let base = config_base();
            let (config, load_error) = match DataSourcesConfig::load_from(&base) {
                Ok(config) => (config, None),
                Err(e) => (
                    DataSourcesConfig::default(),
                    Some(t!("main.config_load_failed", error = e).to_string()),
                ),
            };
            let engine = build_engine(&Config::default(), &config)
                .unwrap_or_else(|e| panic!("failed to initialize DuckDB engine: {e}"));
            let outcomes = restore_mounts(&engine, &config);

            gpui_kit::open_window(
                WindowOptions {
                    titlebar: Some(gpui_kit::TitlebarOptions {
                        title: Some("DuckAnything".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    let notice = load_error.clone();
                    cx.new(|cx| {
                        AppState::new(
                            window,
                            cx,
                            Arc::new(engine),
                            config,
                            base.clone(),
                            outcomes,
                            notice,
                        )
                    })
                },
            )
            .detach_and_log_err(cx);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ds::s3_section_to_config;

    #[test]
    fn capture_record_detail_extracts_row_and_rejects_out_of_range() {
        let columns = vec!["id".to_string(), "name".to_string()];
        let rows = vec![
            vec!["1".to_string(), "alice".to_string()],
            vec!["2".to_string(), "bob".to_string()],
        ];
        let (cols, values) = capture_record_detail(&columns, &rows, 1).expect("row exists");
        assert_eq!(cols, vec!["id".to_string(), "name".to_string()]);
        assert_eq!(values, vec!["2".to_string(), "bob".to_string()]);
        assert!(capture_record_detail(&columns, &rows, 2).is_none());
        assert!(capture_record_detail(&columns, &rows, 0).is_some());
    }

    #[test]
    fn filter_record_fields_matches_key_or_value_case_insensitively() {
        let columns = vec!["id".to_string(), "name".to_string(), "city".to_string()];
        let values = vec!["1".to_string(), "Alice".to_string(), "Berlin".to_string()];

        // Empty query keeps every field in order.
        assert_eq!(
            filter_record_fields(&columns, &values, ""),
            vec![
                ("id".to_string(), "1".to_string()),
                ("name".to_string(), "Alice".to_string()),
                ("city".to_string(), "Berlin".to_string()),
            ]
        );

        // Column-name match is case-insensitive.
        assert_eq!(
            filter_record_fields(&columns, &values, "NAME"),
            vec![("name".to_string(), "Alice".to_string())]
        );

        // Value match is case-insensitive.
        assert_eq!(
            filter_record_fields(&columns, &values, "ber"),
            vec![("city".to_string(), "Berlin".to_string())]
        );

        // No key or value contains the query.
        assert!(filter_record_fields(&columns, &values, "zzz").is_empty());
    }

    #[test]
    fn alias_label_falls_back_when_blank_or_missing() {
        // Alias wins (trimmed) for both source kinds.
        assert_eq!(alias_or_fallback(Some(" sales "), "S3"), "sales");
        assert_eq!(alias_or_fallback(Some("MinIO 测试"), "S3"), "MinIO 测试");
        // Blank / missing alias → the kind-specific fallback.
        assert_eq!(alias_or_fallback(Some("   "), "S3"), "S3");
        assert_eq!(alias_or_fallback(None, "S3"), "S3");
        assert_eq!(alias_or_fallback(None, "sales"), "sales");
    }

    #[test]
    fn s3_form_builds_section_and_clears_empty_fields() {
        let section = build_s3_section(
            " MinIO 测试 ",
            " http://127.0.0.1:9000 ",
            " minioadmin ",
            "secret",
            "  ",
            false,
            "path",
        );
        assert_eq!(section.alias.as_deref(), Some("MinIO 测试"));
        assert_eq!(section.endpoint.as_deref(), Some("http://127.0.0.1:9000"));
        assert_eq!(section.access_key_id.as_deref(), Some("minioadmin"));
        assert_eq!(section.secret_access_key.as_deref(), Some("secret"));
        // Cleared region stays None (no region set).
        assert_eq!(section.region, None);
        assert_eq!(section.use_ssl, Some(false));
        assert_eq!(section.url_style.as_deref(), Some("path"));

        let config = s3_section_to_config(&section).unwrap();
        assert_eq!(config.region, None);
        assert_eq!(config.use_ssl, Some(false));
    }

    #[test]
    fn empty_s3_form_clears_remote_config() {
        let section = build_s3_section("", "", "", "", "", false, "path");
        assert_eq!(section.alias, None);
        assert_eq!(s3_section_to_config(&section), None);
    }

    #[test]
    fn sidebar_labels_use_file_stem_and_name() {
        assert_eq!(file_label("/Users/me/data/sales.csv"), "sales.csv");
        assert_eq!(
            file_label("s3://bucket/data/orders.parquet"),
            "orders.parquet"
        );
        assert_eq!(derived_view_label("/tmp/shop.sqlite"), "shop");
    }

    #[test]
    fn browsed_selection_fills_path_field_and_routes_s3_tab() {
        // First selected path fills the path field and stays on the file tab.
        let picked = browsed_path_from_selection(&[PathBuf::from("/tmp/sales.csv")])
            .expect("selection yields a path");
        assert_eq!(picked.text, "/tmp/sales.csv");
        assert_eq!(picked.tab, 0);

        // Empty selection (picker cancelled) leaves the form untouched.
        assert!(browsed_path_from_selection(&[]).is_none());

        // `s3://` selections reuse the typing rule and switch to the S3 tab.
        let s3 = browsed_path_from_selection(&[PathBuf::from("s3://bucket/orders.parquet")])
            .expect("selection yields a path");
        assert_eq!(s3.text, "s3://bucket/orders.parquet");
        assert_eq!(s3.tab, 1);
        assert!(is_s3_path("  S3://bucket/key"));
        assert!(!is_s3_path("/tmp/sales.csv"));
    }

    #[test]
    fn export_target_name_tests() {
        rust_i18n::set_locale("zh-CN");
        assert_eq!(
            export_target_name("", ExportFormat::Csv).unwrap_err(),
            "请输入文件名"
        );
        assert_eq!(
            export_target_name("  ", ExportFormat::Csv).unwrap_err(),
            "请输入文件名"
        );
        assert_eq!(
            export_target_name("sub/result", ExportFormat::Csv).unwrap_err(),
            "文件名不能包含路径分隔符"
        );
        assert_eq!(
            export_target_name("result", ExportFormat::Csv).unwrap(),
            "result.csv"
        );
        assert_eq!(
            export_target_name("result", ExportFormat::Markdown).unwrap(),
            "result.md"
        );
        assert_eq!(
            export_target_name("out.parquet", ExportFormat::Parquet).unwrap(),
            "out.parquet"
        );
        assert_eq!(
            export_target_name("out.txt", ExportFormat::Csv).unwrap(),
            "out.txt.csv"
        );
    }

    #[test]
    fn export_split_absolute_tests() {
        rust_i18n::set_locale("zh-CN");
        let dir = std::env::temp_dir();
        let path = |name: &str| dir.join(name);
        assert_eq!(
            export_split_absolute(&path("out").to_string_lossy(), ExportFormat::Csv).unwrap(),
            path("out.csv")
        );
        assert_eq!(
            export_split_absolute(&format!("  {}  ", path("a/b").display()), ExportFormat::Csv)
                .unwrap(),
            path("a/b.csv")
        );
        assert_eq!(
            export_split_absolute(&path("out.json").to_string_lossy(), ExportFormat::Json).unwrap(),
            path("out.json")
        );
        assert_eq!(
            export_split_absolute(&path("out.parquet").to_string_lossy(), ExportFormat::Csv)
                .unwrap(),
            path("out.parquet.csv")
        );
        assert_eq!(
            export_split_absolute("relative/out", ExportFormat::Csv).unwrap_err(),
            "不是绝对路径"
        );
        assert_eq!(
            export_split_absolute(
                &dir.ancestors().last().unwrap().to_string_lossy(),
                ExportFormat::Csv
            )
            .unwrap_err(),
            "请输入文件名"
        );
    }

    // T8.1 — the lazy-load checkbox is shown for local SQLite paths only.
    #[test]
    fn lazy_checkbox_visibility_is_sqlite_only() {
        assert!(should_show_lazy_load(" /tmp/shop.sqlite "));
        assert!(should_show_lazy_load("/tmp/shop.sqlite3"));
        assert!(!should_show_lazy_load("/tmp/sales.csv"));
        assert!(!should_show_lazy_load("s3://bucket/shop.sqlite"));
        assert!(!should_show_lazy_load("https://example.com/shop.sqlite"));
        assert!(!should_show_lazy_load(""));
    }

    // T8.2 — new sources default to lazy on; editing pre-fills the record.
    #[test]
    fn lazy_load_defaults_and_edit_prefill() {
        let record = |path: &str, lazy_load: bool| MountRecord {
            path: path.into(),
            alias: None,
            s3: None,
            lazy_load,
        };
        let mounts = vec![
            record("/tmp/a.sqlite", false),
            record("/tmp/b.sqlite", true),
        ];
        assert!(!lazy_load_for_edit(&mounts, "/tmp/a.sqlite"));
        assert!(lazy_load_for_edit(&mounts, "/tmp/b.sqlite"));
        assert!(lazy_load_for_edit(&mounts, "/tmp/unknown.sqlite"));
    }

    // T8.3 — the submitted value uses the checkbox for SQLite paths and the
    // default true elsewhere.
    #[test]
    fn dialog_lazy_load_submission_value() {
        assert!(!dialog_lazy_load(false, "/tmp/shop.sqlite"));
        assert!(dialog_lazy_load(true, "/tmp/shop.sqlite"));
        assert!(dialog_lazy_load(false, "/tmp/sales.csv"));
        assert!(dialog_lazy_load(true, "/tmp/sales.csv"));
    }

    // T8.4 — a fallback result produces the localized notice; normal mounts
    // produce none.
    #[test]
    fn lazy_fallback_notice_only_on_fallback() {
        rust_i18n::set_locale("zh-CN");
        let info = |lazy_fallback: bool| MountInfo {
            view_name: "shop".into(),
            views: vec!["shop_items".into()],
            file_path: PathBuf::from("/tmp/shop.sqlite"),
            format: FileFormat::Sqlite,
            lazy_fallback,
        };
        assert!(lazy_fallback_notice(&info(false)).is_none());
        let notice = lazy_fallback_notice(&info(true)).expect("fallback notice");
        assert_eq!(
            notice,
            "懒加载不可用，该 SQLite 数据源已改为物化加载到内存。"
        );
    }

    // T8.5 — both locale files carry the three keys in sync, and the zh-CN
    // translations load at runtime.
    #[test]
    fn lazy_load_locale_keys_present_in_both_languages() {
        rust_i18n::set_locale("zh-CN");
        let en = include_str!("../locales/en.yml");
        let zh = include_str!("../locales/zh-CN.yml");
        for key in ["lazy_load_label", "lazy_load_hint", "lazy_fallback_notice"] {
            assert!(en.contains(&format!("  {key}:")), "en.yml missing {key}");
            assert!(zh.contains(&format!("  {key}:")), "zh-CN.yml missing {key}");
        }
        assert!(en.contains("Lazy load (read on query)"));
        assert!(en.contains("Lazy loading is unavailable"));
        assert_eq!(
            t!("main.lazy_load_label").to_string(),
            "懒加载（查询时按需读取）"
        );
        assert_eq!(
            t!("main.lazy_load_hint").to_string(),
            "挂载时不把整个数据库读入内存，查询时再按需从 SQLite 文件读取数据。"
        );
        assert_eq!(
            t!("main.lazy_fallback_notice").to_string(),
            "懒加载不可用，该 SQLite 数据源已改为物化加载到内存。"
        );
    }
}

mod agent;
mod agent_config;
mod browser;
mod ds;
mod layout;
mod mcp_panel;
mod query;
mod sources;
