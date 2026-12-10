//! The library window's Settings and Logs pages.

mod audio_section;
mod diagnostics_view;
mod hotkeys;
mod settings_view;
mod upload_section;

use gpui_kit::component::{ActiveTheme as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    App, Div, IntoElement, ParentElement as _, SharedString, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
pub(crate) use nexory_ui_shared::{child_id, service, shell_state};

pub use diagnostics_view::DiagnosticsView;
pub use settings_view::SettingsView;

gpui_kit::assets::icon_assets!(pub SettingsIcons, [Lock, LockOpen]);

/// The hotkey and microphone-meter owner the service tracks for the library window.
const OWNER: &str = "library";

/// Whether the window is narrow enough to tighten page gutters and compact chrome.
pub(crate) fn is_compact(window: &Window) -> bool {
    f32::from(window.viewport_size().width) < 700.
}

/// The Logs page column: centered wide container.
pub(crate) fn page_column(compact: bool) -> Div {
    v_flex()
        .w_full()
        .max_w(px(1280.))
        .mx_auto()
        .when(compact, |col| col.px_4())
        .when(!compact, |col| col.px_6())
        .gap_3p5()
}

/// The Settings page column: focused single-column reading width so every row aligns cleanly.
pub(crate) fn settings_column(compact: bool) -> Div {
    v_flex()
        .w_full()
        .max_w(px(840.))
        .mx_auto()
        .when(compact, |col| col.px_4())
        .when(!compact, |col| col.px_6())
        .gap_4()
}

/// A fixed-width non-shrinking wrapper for `Select` controls so dropdowns align flush on the right.
pub(crate) fn select_slot(width: f32, select: impl IntoElement) -> Div {
    div().w(px(width)).max_w_full().flex_none().child(select)
}

/// A settings card: a subtle raised header bar over cleanly padded label/control rows.
pub(crate) fn card(header: impl IntoElement, cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .min_w_0()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.group_box)
        .overflow_hidden()
        .child(
            h_flex()
                .min_h(px(40.))
                .px_4()
                .py_2()
                .gap_2()
                .bg(theme.muted)
                .text_sm()
                .font_semibold()
                .text_color(theme.foreground)
                .child(header),
        )
}

/// One bordered settings row: the label flexes on the left, and the control aligns flush right,
/// wrapping cleanly below the label on narrow windows.
pub(crate) fn row(label: impl IntoElement, control: impl IntoElement, cx: &App) -> Div {
    h_flex()
        .w_full()
        .min_w_0()
        .min_h(px(50.))
        .flex_wrap()
        .px_4()
        .py_2p5()
        .gap_x_4()
        .gap_y_2()
        .items_center()
        .border_t_1()
        .border_color(cx.theme().border)
        .child(div().flex_1().min_w(px(160.)).child(label))
        .child(
            h_flex()
                .flex_none()
                .max_w_full()
                .items_center()
                .justify_end()
                .gap_2()
                .child(control),
        )
}

/// A bordered row holding free-form content, such as a status line or a list.
pub(crate) fn full_row(cx: &App) -> Div {
    v_flex()
        .w_full()
        .min_w_0()
        .px_4()
        .py_3()
        .gap_2p5()
        .border_t_1()
        .border_color(cx.theme().border)
        .text_sm()
}

/// A row label with an optional muted hint under it.
pub(crate) fn label(text: String, hint: Option<String>, cx: &App) -> Div {
    v_flex()
        .gap_0p5()
        .text_sm()
        .child(text)
        .when_some(hint, |label, hint| {
            label.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(hint),
            )
        })
}

/// Muted secondary text.
pub(crate) fn muted(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

/// The window's `HWND`, to own native folder pickers.
pub(crate) fn window_handle(window: &Window) -> usize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get() as usize,
        _ => 0,
    }
}
