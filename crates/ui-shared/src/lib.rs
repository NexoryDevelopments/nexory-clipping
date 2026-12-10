//! Shared GPUI frontend pieces: the Graphite theme, localization, formatting and the bridge to
//! [`nexory_service::AppService`].

pub mod format;
pub mod i18n;
pub mod library_helpers;
pub mod mic_meter;
pub mod service;
pub mod theme;

pub use i18n::{Language, t, t_with, ts};
pub use library_helpers::{
    bgra_render_image, child_id, decode_media_image, generated_titles, list_library, render_image,
    title_of,
};
pub use service::{
    AppShellState, EventBridge, EventReceiver, LibraryFilter, NexoryService, Refresh, Route,
    ShellState, service, shell_state,
};
pub use theme::apply_graphite_theme;

/// Builds a compact in-app toast notification for `WindowExt::push_notification`.
pub fn toast(
    message: impl Into<gpui_kit::SharedString>,
) -> gpui_kit::component::notification::Notification {
    use gpui_kit::{Styled as _, px};
    gpui_kit::component::notification::Notification::new()
        .message(message)
        .py_2()
        .px_3()
        .rounded(px(6.))
}
