use gpui_kit::{
    div, px, rgb, prelude::FluentBuilder as _, AppContext, Application, Context, IntoElement, ParentElement,
    Render, Styled, TaskExt, Window, WindowOptions,
};

/// GUI skeleton (W3): an empty main window with the three placeholder
/// regions from the design doc §4.0 — mounted-files sidebar, SQL editor +
/// results area, and status bar. Real panels arrive in W4.
struct DuckAnythingWindow;

impl Render for DuckAnythingWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x1e1f22))
            .child(
                // Body: sidebar + main area.
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    // Sidebar placeholder (~180px per design doc).
                    .child(
                        div()
                            .w(px(180.0))
                            .h_full()
                            .bg(rgb(0x25272b))
                            .child("Files"),
                    )
                    // Main area placeholder: SQL editor + results.
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .bg(rgb(0x1e1f22))
                            .child("SQL Editor / Results"),
                    ),
            )
            // Status bar placeholder.
            .child(div().h(px(24.0)).bg(rgb(0x25272b)).child("Ready"))
    }
}

fn main() {
    gpui_kit::application().run(|cx| {
        gpui_kit::init(cx);
        gpui_kit::open_window(
            WindowOptions {
                titlebar: Some(gpui_kit::TitlebarOptions {
                    title: Some("DuckAnything".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            cx,
            |_, cx| cx.new(|_| DuckAnythingWindow),
        )
        .detach_and_log_err(cx);
    });
}
