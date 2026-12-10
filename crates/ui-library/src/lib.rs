//! The library window's media pages: the clip and screenshot grids, storage cleanup, their
//! dialogs and the replay guide.

mod dialogs;
mod guide;
mod library_view;
mod storage;
mod storage_view;
mod thumbnails;
mod time;

use std::sync::Arc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::{Icon, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ElementId, IntoElement, ObjectFit, ParentElement as _, RenderImage,
    Styled as _, StyledImage as _, div, img, prelude::FluentBuilder as _, px,
};
use nexory_core::Kind;
use nexory_ui_shared::format::format_duration;
use nexory_ui_shared::{child_id, generated_titles, list_library, service, shell_state, title_of};

pub use guide::open_guide_dialog;
pub use library_view::LibraryView;
pub use storage_view::StorageView;

gpui_kit::assets::icon_assets!(pub LibraryIcons, [Upload, SquarePen, Trash, Link, Monitor]);

/// A per-file element ID, so repeated controls keep their identity when cards move.
pub(crate) fn file_id(name: &'static str, file: &str) -> ElementId {
    child_id(name, file.to_owned())
}

const MIN_CARD_WIDTH: f32 = 220.;
/// Gap between cards and rows, and the page's side inset.
pub(crate) const GAP: f32 = 12.;
pub(crate) const PAGE_INSET: f32 = 24.;
const COMPACT_PAGE_INSET: f32 = 12.;
const COMPACT_WIDTH: f32 = 680.;
/// Title and meta lines under a preview.
const CARD_FOOTER: f32 = 56.;

/// Side padding for media pages, tightening slightly on narrow windows.
pub(crate) fn page_inset(page_width: f32) -> f32 {
    if page_width > 0. && page_width < COMPACT_WIDTH {
        COMPACT_PAGE_INSET
    } else {
        PAGE_INSET
    }
}

/// Scales the target card minimum slightly on wide and ultrawide monitors so grids stay balanced.
fn min_card_width(page_width: f32) -> f32 {
    if page_width >= 2200. {
        296.
    } else if page_width >= 1900. {
        268.
    } else if page_width >= 1400. {
        240.
    } else {
        MIN_CARD_WIDTH
    }
}

/// Card columns and sizes for a page width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Grid {
    pub inset: f32,
    pub columns: usize,
    pub card_width: f32,
    pub preview_height: f32,
}

impl Grid {
    pub fn new(page_width: f32) -> Self {
        let inset = page_inset(page_width);
        let min_width = min_card_width(page_width);
        let available = (page_width - 2. * inset).max(min_width);
        let columns = (((available + GAP) / (min_width + GAP)).floor() as usize).max(1);
        let card_width = ((available - GAP * (columns - 1) as f32) / columns as f32).floor();
        Self {
            inset,
            columns,
            card_width,
            preview_height: (card_width * 9. / 16.).round(),
        }
    }

    /// A row of cards, including the gap below it.
    pub fn row_height(&self) -> f32 {
        self.preview_height + CARD_FOOTER + GAP
    }
}

/// A 16:9 media preview: the thumbnail, or a muted placeholder, with a duration pill for clips.
pub(crate) fn preview(
    thumbnail: Option<Arc<RenderImage>>,
    kind: Kind,
    duration: f64,
    grid: Grid,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    div()
        .relative()
        .w(px(grid.card_width))
        .h(px(grid.preview_height))
        .overflow_hidden()
        .bg(theme.muted)
        .map(|preview| match thumbnail {
            Some(image) => preview.child(img(image).size_full().object_fit(ObjectFit::Cover)),
            None => preview.child(
                h_flex().size_full().justify_center().child(
                    Icon::new(match kind {
                        Kind::Clip => gpui_kit::assets::IconName::Film,
                        Kind::Screenshot => gpui_kit::assets::IconName::Images,
                    })
                    .size_8()
                    .text_color(theme.muted_foreground),
                ),
            ),
        })
        .when(kind == Kind::Clip && duration > 0., |preview| {
            preview.child(
                div()
                    .absolute()
                    .right_2()
                    .bottom_2()
                    .px_1p5()
                    .rounded(theme.radius)
                    .bg(theme.background.opacity(0.8))
                    .text_xs()
                    .font_medium()
                    .child(format_duration(duration)),
            )
        })
        .into_any_element()
}

/// A centered empty, loading or error state.
pub(crate) fn empty_state(
    icon: Option<Icon>,
    title: String,
    detail: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .p_6()
        .when_some(icon, |state, icon| {
            state.child(
                h_flex()
                    .size_12()
                    .justify_center()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.group_box)
                    .child(icon.size_6().text_color(theme.muted_foreground)),
            )
        })
        .child(div().text_lg().font_semibold().child(title))
        .children(detail)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grid_fills_the_page_with_whole_cards() {
        let narrow = Grid::new(300.);
        assert_eq!(narrow.columns, 1);
        assert_eq!(narrow.inset, COMPACT_PAGE_INSET);
        let wide = Grid::new(1072.);
        assert_eq!(wide.columns, 4);
        assert_eq!(wide.inset, PAGE_INSET);
        let used = wide.card_width * 4. + GAP * 3.;
        assert!(used <= 1072. - 2. * wide.inset);
        assert_eq!(wide.preview_height, (wide.card_width * 9. / 16.).round());
        let ultrawide = Grid::new(2560.);
        assert!(ultrawide.columns >= 7 && ultrawide.columns <= 8);
        assert!(ultrawide.card_width >= 296.);
    }
}
