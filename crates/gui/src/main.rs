//! DuckAnything GUI entry point.
//!
//! W4a: the main window keeps the three regions from the design doc §4.0
//! (collapsible sidebar, SQL editor/results placeholder, status bar). The
//! sidebar lists restored/mounted data sources and opens the dual-tab
//! "add data source" dialog (file / S3).

use std::path::{Path, PathBuf};

use duckanything_core::engine::Engine;
use duckanything_core::security::Config;
use duckanything_core::s3::S3Config;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AppContext, Entity, Subscription, Window, WindowOptions, div, px, rgb, rgba,
};

use crate::ds::{
    DataSourcesConfig, MountRecord, S3Section, s3_config_to_section, s3_section_to_config,
};
use crate::sources::{
    RestoreOutcome, SourceError, add_mount, apply_s3_change, edit_mount, needs_rebuild,
    remove_mount, restore_mounts, template_sql, validate_path_field,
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
const TEXT_DISABLED: u32 = 0x7a7f88;

/// Form state of the "add data source" dialog (dual tab: 文件 / S3).
struct AddDialog {
    open: bool,
    /// 0 = 文件, 1 = S3.
    tab: usize,
    /// Path of the record being edited (`None` = adding a new source).
    editing_path: Option<String>,
    /// Validation / mount error shown inline in red.
    error: Option<String>,
    use_ssl: bool,
    file_path: Entity<InputState>,
    file_alias: Entity<InputState>,
    endpoint: Entity<InputState>,
    access_key: Entity<InputState>,
    secret_key: Entity<InputState>,
    region: Entity<InputState>,
    url_style: Entity<InputState>,
}

/// Application state held by the single gpui entity.
struct AppState {
    engine: Engine,
    config: DataSourcesConfig,
    base: PathBuf,
    outcomes: Vec<RestoreOutcome>,
    sql_text: String,
    /// Non-dialog error/status message shown in the status bar.
    notice: Option<String>,
    dialog: AddDialog,
    _subscriptions: Vec<Subscription>,
}

fn config_base() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("duckanything")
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

/// Converts the S3 tab form fields into the persisted `S3Section`.
fn build_s3_section(
    endpoint: &str,
    access_key_id: &str,
    secret_access_key: &str,
    region: &str,
    use_ssl: bool,
    url_style: &str,
) -> S3Section {
    S3Section {
        endpoint: non_empty(endpoint),
        access_key_id: non_empty(access_key_id),
        secret_access_key: non_empty(secret_access_key),
        region: non_empty(region),
        use_ssl: Some(use_ssl),
        url_style: non_empty(url_style),
    }
}

fn field_label(text: &'static str) -> impl IntoElement {
    div().text_xs().text_color(rgb(TEXT_MUTED)).child(text)
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        engine: Engine,
        config: DataSourcesConfig,
        base: PathBuf,
        outcomes: Vec<RestoreOutcome>,
        notice: Option<String>,
    ) -> Self {
        let file_path = cx.new(|cx| InputState::new(window, cx));
        let file_alias = cx.new(|cx| InputState::new(window, cx));
        let endpoint = cx.new(|cx| InputState::new(window, cx));
        let access_key = cx.new(|cx| InputState::new(window, cx));
        let secret_key = cx.new(|cx| InputState::new(window, cx).masked(true));
        let region = cx.new(|cx| InputState::new(window, cx).default_value("us-east-1"));
        let url_style = cx.new(|cx| InputState::new(window, cx).default_value("path"));

        // Typing an `s3://` path in the file tab switches to the S3 tab
        // instead of reporting a validation error (§4.0).
        let subscription = cx.subscribe(&file_path, |this: &mut AppState, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                let value = input.read(cx).value();
                let lower = value.trim_start().to_ascii_lowercase();
                if lower.starts_with("s3://") && this.dialog.tab != 1 {
                    this.dialog.tab = 1;
                    this.dialog.error = None;
                    cx.notify();
                }
            }
        });

        Self {
            engine,
            config,
            base,
            outcomes,
            sql_text: String::new(),
            notice,
            dialog: AddDialog {
                open: false,
                tab: 0,
                editing_path: None,
                error: None,
                use_ssl: false,
                file_path,
                file_alias,
                endpoint,
                access_key,
                secret_key,
                region,
                url_style,
            },
            _subscriptions: vec![subscription],
        }
    }

    /// Prefills the S3 tab from the engine's current S3 configuration.
    fn prefill_s3(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.engine.s3_config().clone();
        let has_config = current != S3Config::default();
        let section = s3_config_to_section(&current);

        let endpoint = section.endpoint.unwrap_or_default();
        let access_key = section.access_key_id.unwrap_or_default();
        let secret_key = section.secret_access_key.unwrap_or_default();
        let region = if has_config {
            section.region.unwrap_or_default()
        } else {
            "us-east-1".to_string()
        };
        let url_style = section
            .url_style
            .unwrap_or_else(|| "path".to_string());
        self.dialog.use_ssl = section.use_ssl.unwrap_or(false);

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
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.config.sidebar_collapsed = !self.config.sidebar_collapsed;
        if let Err(e) = self.config.save_to(&self.base) {
            self.notice = Some(SourceError::from(e).to_string());
        }
        cx.notify();
    }

    fn open_add_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog.open = true;
        self.dialog.tab = 0;
        self.dialog.editing_path = None;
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
        self.dialog.tab = 0;
        self.dialog.editing_path = Some(path.clone());
        self.dialog.error = None;
        self.dialog
            .file_path
            .update(cx, |state, cx| state.set_value(path, window, cx));
        self.dialog
            .file_alias
            .update(cx, |state, cx| state.set_value(alias.unwrap_or_default(), window, cx));
        self.prefill_s3(window, cx);
        cx.notify();
    }

    fn close_dialog(&mut self, cx: &mut Context<Self>) {
        self.dialog.open = false;
        self.dialog.error = None;
        cx.notify();
    }

    fn submit_file(&mut self, cx: &mut Context<Self>) {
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
                // `s3://` paths belong to the S3 tab; switch instead of erroring.
                self.dialog.tab = 1;
                self.dialog.error = None;
                cx.notify();
            }
            Ok(_) => {
                let editing = self.dialog.editing_path.clone();
                let result = match &editing {
                    Some(old_path) => edit_mount(
                        &self.engine,
                        &self.base,
                        &mut self.config,
                        old_path,
                        &path,
                        alias,
                    ),
                    None => add_mount(
                        &self.engine,
                        &self.base,
                        &mut self.config,
                        &path,
                        alias,
                    ),
                };
                self.handle_mount_result(result, path, alias, editing, cx);
            }
        }
    }

    fn handle_mount_result(
        &mut self,
        result: Result<duckanything_core::engine::MountInfo, SourceError>,
        path: String,
        alias: Option<&str>,
        editing_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(info) => {
                let outcome = RestoreOutcome {
                    record: MountRecord {
                        path: path.clone(),
                        alias: alias.map(str::to_string),
                    },
                    mounted: Some(info),
                    error: None,
                };
                match editing_path {
                    Some(old_path) => {
                        if let Some(slot) = self
                            .outcomes
                            .iter_mut()
                            .find(|o| o.record.path == old_path)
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
                self.notice = None;
            }
            Err(e) => {
                self.dialog.error = Some(e.to_string());
            }
        }
        cx.notify();
    }

    fn submit_s3(&mut self, cx: &mut Context<Self>) {
        let endpoint = self.dialog.endpoint.read(cx).value();
        let access_key = self.dialog.access_key.read(cx).value();
        let secret_key = self.dialog.secret_key.read(cx).value();
        let region = self.dialog.region.read(cx).value();
        let url_style = self.dialog.url_style.read(cx).value();
        let section = build_s3_section(
            &endpoint,
            &access_key,
            &secret_key,
            &region,
            self.dialog.use_ssl,
            &url_style,
        );

        let next_s3 = s3_section_to_config(&section);
        if !needs_rebuild(self.engine.s3_config(), next_s3.as_ref()) {
            // Connection settings did not change: just persist the normalized
            // section and keep the current engine (no rebuild needed).
            self.config.s3 = next_s3.map(|_| section.clone());
            if let Err(e) = self.config.save_to(&self.base) {
                self.dialog.error = Some(SourceError::from(e).to_string());
            } else {
                self.dialog.open = false;
                self.dialog.error = None;
                self.notice = None;
            }
            cx.notify();
            return;
        }

        match apply_s3_change(&Config::default(), &self.base, &mut self.config, &section) {
            Ok((engine, outcomes)) => {
                self.engine = engine;
                self.outcomes = outcomes;
                self.dialog.open = false;
                self.dialog.error = None;
                self.notice = None;
            }
            Err(e) => {
                self.dialog.error = Some(e.to_string());
            }
        }
        cx.notify();
    }

    fn remove_source(&mut self, path: &str, cx: &mut Context<Self>) {
        match remove_mount(&self.engine, &self.base, &mut self.config, path) {
            Ok(()) => {
                self.outcomes.retain(|o| o.record.path != path);
                self.notice = None;
            }
            Err(e) => {
                self.notice = Some(e.to_string());
            }
        }
        cx.notify();
    }

    fn tab_button(&self, index: usize, label: &'static str, cx: &Context<Self>) -> AnyElement {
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
            let view_label = if failed {
                format!("⚠ {view_name}")
            } else {
                view_name.clone()
            };
            let file_text = file_label(&path);
            let group = format!("source-row-{idx}");

            let click_view = view_name.clone();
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
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sql_text = template_sql(&click_view);
                    cx.notify();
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
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_source(&remove_path, cx);
                                })),
                        ),
                )
        });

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
                    .child(div().text_sm().text_color(rgb(TEXT)).child("文件"))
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
                    .label("+ 添加数据源")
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
                    .children(rows),
            )
            .into_any_element()
    }

    fn render_main(&self) -> AnyElement {
        let editor_text = if self.sql_text.is_empty() {
            "点击左侧已挂载的数据源插入查询模板".to_string()
        } else {
            self.sql_text.clone()
        };
        div()
            .flex()
            .flex_1()
            .h_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .bg(rgb(BG_MAIN))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("SQL Editor / Results"),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .rounded(px(6.0))
                    .bg(rgb(BG_EDITOR))
                    .p_3()
                    .text_sm()
                    .text_color(rgb(TEXT))
                    .child(editor_text),
            )
            .into_any_element()
    }

    fn render_status_bar(&self) -> AnyElement {
        let (text, color) = match &self.notice {
            Some(error) => (error.clone(), TEXT_ERROR),
            None => (
                format!("就绪 · {} 个数据源", self.outcomes.len()),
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

    fn render_file_tab(&self) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(field_label("路径（本地路径或 https://）"))
            .child(
                Input::new(&self.dialog.file_path)
                    .id("dialog-file-path")
                    .aria_label("路径")
                    .w_full(),
            )
            .child(field_label("别名（可选）"))
            .child(
                Input::new(&self.dialog.file_alias)
                    .id("dialog-file-alias")
                    .aria_label("别名")
                    .w_full(),
            )
            .into_any_element()
    }

    fn render_s3_tab(&self, cx: &Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(field_label("Endpoint"))
            .child(
                Input::new(&self.dialog.endpoint)
                    .id("dialog-s3-endpoint")
                    .aria_label("Endpoint")
                    .w_full(),
            )
            .child(field_label("Access Key ID"))
            .child(
                Input::new(&self.dialog.access_key)
                    .id("dialog-s3-access-key")
                    .aria_label("Access Key ID")
                    .w_full(),
            )
            .child(field_label("Secret Access Key"))
            .child(
                Input::new(&self.dialog.secret_key)
                    .id("dialog-s3-secret-key")
                    .aria_label("Secret Access Key")
                    .w_full(),
            )
            .child(field_label("Region（可选，默认 us-east-1）"))
            .child(
                Input::new(&self.dialog.region)
                    .id("dialog-s3-region")
                    .aria_label("Region")
                    .w_full(),
            )
            .child(
                Checkbox::new("dialog-s3-use-ssl")
                    .label("使用 SSL (https)")
                    .checked(self.dialog.use_ssl)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.dialog.use_ssl = *checked;
                        cx.notify();
                    })),
            )
            .child(field_label("URL Style（path / vhost）"))
            .child(
                Input::new(&self.dialog.url_style)
                    .id("dialog-s3-url-style")
                    .aria_label("URL Style")
                    .w_full(),
            )
            .into_any_element()
    }

    fn render_dialog(&self, cx: &Context<Self>) -> AnyElement {
        let editing = self.dialog.editing_path.is_some();
        let title = if editing { "编辑数据源" } else { "添加数据源" };
        let tab = self.dialog.tab;
        let submit_label = match (tab, editing) {
            (0, true) => "保存",
            (0, false) => "添加",
            _ => "连接",
        };

        let content = if tab == 0 {
            self.render_file_tab()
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
            .max_h(px(560.0))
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
                    .child(self.tab_button(0, "文件", cx))
                    .child(self.tab_button(1, "S3", cx)),
            )
            .child(content)
            .child(error_row)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("dialog-cancel")
                            .label("取消")
                            .on_click(cx.listener(|this, _, _, cx| this.close_dialog(cx))),
                    )
                    .child(
                        Button::new("dialog-submit")
                            .label(submit_label)
                            .primary()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.dialog.tab == 0 {
                                    this.submit_file(cx);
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
                    .child(self.render_main()),
            )
            .child(self.render_status_bar());
        if self.dialog.open {
            root = root.child(self.render_dialog(cx));
        }
        root
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);

            let base = config_base();
            let (config, load_error) = match DataSourcesConfig::load_from(&base) {
                Ok(config) => (config, None),
                Err(e) => (
                    DataSourcesConfig::default(),
                    Some(format!("读取配置失败: {e}")),
                ),
            };
            let s3 = config.s3.as_ref().and_then(s3_section_to_config);
            let engine = Engine::new_with_s3(&Config::default(), s3)
                .expect("failed to initialize DuckDB engine");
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
                            engine,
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
    fn s3_form_builds_section_and_clears_empty_fields() {
        let section = build_s3_section(
            " http://127.0.0.1:9000 ",
            " minioadmin ",
            "secret",
            "  ",
            false,
            "path",
        );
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
        let section = build_s3_section("", "", "", "", false, "path");
        assert_eq!(s3_section_to_config(&section), None);
    }

    #[test]
    fn sidebar_labels_use_file_stem_and_name() {
        assert_eq!(file_label("/Users/me/data/sales.csv"), "sales.csv");
        assert_eq!(file_label("s3://bucket/data/orders.parquet"), "orders.parquet");
        assert_eq!(derived_view_label("/tmp/shop.sqlite"), "shop");
    }
}

mod ds;
mod sources;
