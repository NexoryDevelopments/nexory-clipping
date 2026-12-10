//! The Graphite theme: the only place Nexory's palette values live.
//!
//! Views read semantic roles from `cx.theme()`; [`apply_graphite_theme`] maps the palette onto
//! them once at startup.

use std::rc::Rc;

use gpui_kit::component::{Theme, ThemeConfig, ThemeMode};
use gpui_kit::{App, px};

/// Primary text, primary CTA fill, active playhead.
const GRAPHITE_50: u32 = 0xF7F6F3;
/// Primary CTA hover.
const GRAPHITE_100: u32 = 0xECEBE8;
/// Secondary body text, waveform foreground.
const GRAPHITE_200: u32 = 0xDBD9D5;
/// Muted labels and icons.
const GRAPHITE_300: u32 = 0xBFBDB9;
/// Muted foreground, placeholders, timestamps.
const GRAPHITE_400: u32 = 0x9C9A96;
/// Strong focus ring and active dividers.
const GRAPHITE_600: u32 = 0x5A5956;
/// Active pressed surfaces, switch track, scrollbar hover.
const GRAPHITE_700: u32 = 0x3D3D39;
/// Hover fills, input borders, scrollbar thumb.
const GRAPHITE_800: u32 = 0x2B2B28;
/// Subtle raised interactive surfaces (secondary buttons, popovers, hover fills).
const GRAPHITE_850: u32 = 0x1D1D1B;
/// Quiet hairline borders on the unified Graphite canvas.
const GRAPHITE_BORDER: u32 = 0x262624;
/// Unified main canvas, chrome, sidebar and card background, plus primary CTA text.
const GRAPHITE_900: u32 = 0x141413;

/// Recording and destructive actions.
const CRIMSON: u32 = 0xC94A52;
/// Crimson hover.
const CRIMSON_HOVER: u32 = 0xE06C75;
const AMBER: u32 = 0xD8A15D;
const EMERALD: u32 = 0x74B57E;
const SLATE: u32 = 0x8DA2B8;

/// The Graphite palette as a dark `gpui-kit` theme file.
///
/// Every primary chrome and content surface shares the single deep Graphite 900 (`#141413`) tone,
/// separated by quiet hairlines (`GRAPHITE_BORDER`) with lifted hover/popover layers.
fn graphite_config() -> ThemeConfig {
    let hex = |value: u32| Some(format!("#{value:06X}").into());
    let mut config = ThemeConfig::default();
    config.name = "Graphite".into();
    config.mode = ThemeMode::Dark;
    config.radius = Some(6);
    config.radius_lg = Some(8);
    config.shadow = Some(false);
    let colors = &mut config.colors;
    colors.background = hex(GRAPHITE_900);
    colors.foreground = hex(GRAPHITE_50);
    colors.border = hex(GRAPHITE_BORDER);
    colors.input = hex(GRAPHITE_800);
    colors.ring = hex(GRAPHITE_600);
    colors.caret = hex(GRAPHITE_50);
    colors.selection = hex(GRAPHITE_600);
    colors.muted = hex(GRAPHITE_850);
    colors.muted_foreground = hex(GRAPHITE_400);
    colors.accent = hex(GRAPHITE_850);
    colors.accent_foreground = hex(GRAPHITE_50);
    colors.primary = hex(GRAPHITE_50);
    colors.primary_hover = hex(GRAPHITE_100);
    colors.primary_active = hex(GRAPHITE_200);
    colors.primary_foreground = hex(GRAPHITE_900);
    colors.secondary = hex(GRAPHITE_850);
    colors.secondary_hover = hex(GRAPHITE_800);
    colors.secondary_active = hex(GRAPHITE_700);
    colors.secondary_foreground = hex(GRAPHITE_50);
    colors.popover = hex(GRAPHITE_850);
    colors.popover_foreground = hex(GRAPHITE_50);
    colors.sidebar = hex(GRAPHITE_900);
    colors.sidebar_foreground = hex(GRAPHITE_300);
    colors.sidebar_border = hex(GRAPHITE_BORDER);
    colors.sidebar_accent = hex(GRAPHITE_850);
    colors.sidebar_accent_foreground = hex(GRAPHITE_50);
    colors.sidebar_primary = hex(GRAPHITE_50);
    colors.sidebar_primary_foreground = hex(GRAPHITE_900);
    colors.title_bar = hex(GRAPHITE_900);
    colors.title_bar_border = hex(GRAPHITE_BORDER);
    colors.status_bar = hex(GRAPHITE_900);
    colors.status_bar_border = hex(GRAPHITE_BORDER);
    colors.list = hex(GRAPHITE_900);
    colors.list_hover = hex(GRAPHITE_850);
    colors.list_active = hex(GRAPHITE_800);
    colors.list_active_border = hex(GRAPHITE_600);
    colors.list_head = hex(GRAPHITE_900);
    colors.table = hex(GRAPHITE_900);
    colors.table_head = hex(GRAPHITE_900);
    colors.table_hover = hex(GRAPHITE_850);
    colors.table_row_border = hex(GRAPHITE_BORDER);
    colors.tab_bar = hex(GRAPHITE_900);
    colors.tab = hex(GRAPHITE_900);
    colors.tab_active = hex(GRAPHITE_850);
    colors.tab_foreground = hex(GRAPHITE_400);
    colors.tab_active_foreground = hex(GRAPHITE_50);
    colors.group_box = hex(GRAPHITE_900);
    colors.skeleton = hex(GRAPHITE_850);
    colors.switch = hex(GRAPHITE_700);
    colors.slider_bar = hex(GRAPHITE_50);
    colors.progress_bar = hex(GRAPHITE_50);
    colors.scrollbar_thumb = hex(GRAPHITE_800);
    colors.scrollbar_thumb_hover = hex(GRAPHITE_700);
    colors.link = hex(GRAPHITE_200);
    colors.link_hover = hex(GRAPHITE_50);
    colors.window_border = hex(GRAPHITE_BORDER);
    colors.danger = hex(CRIMSON);
    colors.danger_hover = hex(CRIMSON_HOVER);
    colors.danger_foreground = hex(GRAPHITE_50);
    colors.warning = hex(AMBER);
    colors.warning_foreground = hex(GRAPHITE_900);
    colors.success = hex(EMERALD);
    colors.success_foreground = hex(GRAPHITE_900);
    colors.info = hex(SLATE);
    colors.info_foreground = hex(GRAPHITE_900);
    config
}

/// Installs Graphite as the global `gpui-kit` theme. Call after `gpui_kit::init`.
pub fn apply_graphite_theme(cx: &mut App) {
    let config = Rc::new(graphite_config());
    Theme::update(cx, |theme| {
        theme.apply_config(&config);
        // Graphite is the only theme; a light-mode request must not load the stock palette.
        theme.light_theme = config.clone();
        // Keep in-app status toasts compact instead of the stock 382px banner width.
        theme.notification.width = px(220.);
        theme.notification.margins.top = px(48.);
        theme.notification.margins.right = px(12.);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphite_maps_the_canvas_and_text_roles() {
        let config = graphite_config();
        assert!(config.mode.is_dark());
        assert_eq!(config.colors.background.as_deref(), Some("#141413"));
        assert_eq!(config.colors.foreground.as_deref(), Some("#F7F6F3"));
        assert_eq!(config.colors.sidebar.as_deref(), Some("#141413"));
        assert_eq!(config.colors.title_bar.as_deref(), Some("#141413"));
        assert_eq!(config.colors.status_bar.as_deref(), Some("#141413"));
        assert_eq!(config.colors.group_box.as_deref(), Some("#141413"));
        assert_eq!(config.colors.border.as_deref(), Some("#262624"));
        assert_eq!(config.colors.danger.as_deref(), Some("#C94A52"));
    }
}
