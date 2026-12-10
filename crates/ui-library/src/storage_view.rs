//! Storage cleanup: pick old clips to delete, optionally pre-selected to make room for a save.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _,
    VirtualListScrollHandle, h_flex, v_flex, v_virtual_list,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, canvas, div, prelude::FluentBuilder as _, px, size,
};
use nexory_service::{AppService, DiskSpace, StorageClip};
use nexory_ui_shared::format::{format_size, one_decimal};
use nexory_ui_shared::i18n::Language;
use nexory_ui_shared::{AppShellState, Route, t, t_with};

use crate::dialogs::{DeleteItem, open_delete_dialog};
use crate::storage::{filter_clips_by_age, suggest_oldest_clips};
use crate::thumbnails::Thumbnails;
use crate::time::{format_date, now_ms};
use crate::{GAP, Grid, empty_state, file_id, page_inset, preview, service, shell_state, title_of};

/// Age filter choices; `None` is every age, `Some(None)` the custom day count.
const AGES: [Option<Option<u32>>; 5] = [
    None,
    Some(Some(7)),
    Some(Some(30)),
    Some(Some(90)),
    Some(None),
];
const DEFAULT_CUSTOM_DAYS: u32 = 30;

#[derive(Clone, PartialEq)]
enum Status {
    Loading,
    Ready,
    Failed(String),
}

type Options = Vec<SharedString>;

pub struct StorageView {
    status: Status,
    clips: Vec<StorageClip>,
    /// `clips` through the age filter, oldest first.
    visible: Vec<StorageClip>,
    /// Cached formatted `(title, subtitle)` per visible clip to avoid per-frame Win32 date calls.
    visible_labels: Vec<(String, String)>,
    /// Cached row size vector for `v_virtual_list`.
    row_sizes: (usize, u32, Rc<Vec<gpui_kit::Size<gpui_kit::Pixels>>>),
    usage: Option<String>,
    /// Opened to make room for a blocked save.
    blocked: bool,
    age: usize,
    custom_days: Entity<InputState>,
    age_select: Entity<SelectState<Options>>,
    marked: BTreeSet<String>,
    request: u64,
    /// The storage route last loaded, so re-renders of the same route don't reload.
    loaded_route: Option<Route>,
    thumbnails: Thumbnails,
    scroll: VirtualListScrollHandle,
    width: Rc<Cell<f32>>,
    _subscriptions: Vec<Subscription>,
}

impl StorageView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = shell_state(cx);
        let options = age_options(cx);
        let age_select =
            cx.new(|cx| SelectState::new(options, Some(IndexPath::new(0)), window, cx));
        let custom_days = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(DEFAULT_CUSTOM_DAYS.to_string())
                .validate(|value, _| value.len() <= 5 && value.bytes().all(|b| b.is_ascii_digit()))
        });
        let subscriptions = vec![
            cx.observe_in(&state, window, |this, state, window, cx| {
                this.sync(state, window, cx)
            }),
            cx.subscribe_in(
                &age_select,
                window,
                |this, _, event: &SelectEvent<Options>, _, cx| {
                    let SelectEvent::Confirm(value) = event;
                    let options = age_options(cx);
                    this.age = value
                        .as_ref()
                        .and_then(|value| options.iter().position(|option| option == value))
                        .unwrap_or(0);
                    this.apply_filter(cx);
                },
            ),
            cx.subscribe_in(
                &custom_days,
                window,
                |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.apply_filter(cx);
                    }
                },
            ),
        ];
        let mut view = Self {
            status: Status::Loading,
            clips: Vec::new(),
            visible: Vec::new(),
            visible_labels: Vec::new(),
            row_sizes: (0, 0, Rc::new(Vec::new())),
            usage: None,
            blocked: false,
            age: 0,
            custom_days,
            age_select,
            marked: BTreeSet::new(),
            request: 0,
            loaded_route: None,
            thumbnails: Thumbnails::default(),
            scroll: VirtualListScrollHandle::new(),
            width: Rc::new(Cell::new(0.)),
            _subscriptions: subscriptions,
        };
        view.sync(state, window, cx);
        view
    }

    /// Releases cached storage thumbnails from RAM and the GPU atlas.
    pub fn release_thumbnails(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.thumbnails.clear(window, cx);
    }

    fn sync(&mut self, state: Entity<AppShellState>, window: &mut Window, cx: &mut Context<Self>) {
        let route = state.read(cx).route.clone();
        match &route {
            Route::Storage { blocked_bytes } if self.loaded_route.as_ref() != Some(&route) => {
                self.loaded_route = Some(route.clone());
                self.age = 0;
                self.age_select.update(cx, |select, cx| {
                    select.set_selected_index(Some(IndexPath::new(0)), window, cx)
                });
                self.load(*blocked_bytes, cx);
            }
            Route::Storage { .. } => {}
            _ => {
                self.loaded_route = None;
                self.thumbnails.clear(window, cx);
            }
        }
    }

    /// Reads the clips and disk usage. With `required`, pre-selects the oldest clips that free
    /// that much plus any overage of the storage limit.
    fn load(&mut self, required: Option<u64>, cx: &mut Context<Self>) {
        self.request += 1;
        let request = self.request;
        self.status = Status::Loading;
        self.blocked = required.is_some();
        let service = service(cx);
        let task = cx.background_spawn(async move { read_storage(&service) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.request != request {
                    return;
                }
                match result {
                    Ok((clips, disk)) => {
                        this.usage = Some(usage(&disk, cx));
                        if let Some(required) = required {
                            let overage = disk.storage_limit_gb.map_or(0, |limit| {
                                disk.storage_used
                                    .saturating_sub(u64::from(limit) * 1_000_000_000)
                            });
                            this.marked = suggest_oldest_clips(&clips, overage + required)
                                .into_iter()
                                .collect();
                        } else {
                            this.marked
                                .retain(|file| clips.iter().any(|clip| clip.entry.file == *file));
                        }
                        this.clips = clips;
                        this.status = Status::Ready;
                        this.apply_filter(cx);
                    }
                    Err(error) => this.status = Status::Failed(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn days(&self, cx: &App) -> Option<u32> {
        match AGES[self.age] {
            None => None,
            Some(Some(days)) => Some(days),
            // An empty or zero custom age shows no clips, like the original page.
            Some(None) => Some(self.custom_days.read(cx).value().parse().unwrap_or(0)),
        }
    }

    /// Applies the age filter and drops hidden clips from the selection.
    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        self.visible = filter_clips_by_age(&self.clips, self.days(cx), now_ms());
        let locale = cx.global::<Language>().locale().to_owned();
        let favorite_label = t(cx, "favorite");
        let uploaded_label = t(cx, "uploaded");
        self.visible_labels = self
            .visible
            .iter()
            .map(|clip| {
                let entry = &clip.entry;
                let title = title_of(entry, cx);
                let mut subtitle = format!(
                    "{} · {}",
                    format_date(entry.mtime, &locale),
                    format_size(entry.size)
                );
                if entry.favorite {
                    subtitle.push_str(" · ");
                    subtitle.push_str(&favorite_label);
                }
                if entry.upload_url.is_some() {
                    subtitle.push_str(" · ");
                    subtitle.push_str(&uploaded_label);
                }
                (title, subtitle)
            })
            .collect();
        let visible: BTreeSet<_> = self
            .visible
            .iter()
            .map(|clip| clip.entry.file.as_str())
            .collect();
        self.marked.retain(|file| visible.contains(file.as_str()));
        cx.notify();
    }

    fn selection(&self) -> impl Iterator<Item = &StorageClip> {
        self.visible
            .iter()
            .filter(|clip| self.marked.contains(&clip.entry.file))
    }

    fn toggle(&mut self, file: &str, cx: &mut Context<Self>) {
        if !self.marked.remove(file) {
            self.marked.insert(file.to_owned());
        }
        cx.notify();
    }

    fn review_cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = self
            .selection()
            .map(|clip| DeleteItem {
                file: clip.entry.file.clone(),
                title: title_of(&clip.entry, cx),
                size: clip.entry.size,
                revision: clip.revision.clone(),
                generation: clip.media_generation,
                uploaded: clip.entry.upload_url.is_some(),
            })
            .collect();
        let view = cx.entity().downgrade();
        open_delete_dialog(
            items,
            move |failed, _, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.marked = failed.into_iter().collect();
                    this.load(None, cx);
                });
            },
            window,
            cx,
        );
    }

    fn render_header(&self, inset: f32, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .flex_wrap()
            .gap_3()
            .px(px(inset))
            .pt_5()
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(180.))
                    .child(
                        div()
                            .text_lg()
                            .font_semibold()
                            .child(t(cx, "manage_storage")),
                    )
                    .when_some(self.usage.clone(), |header, usage| {
                        header.child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(usage),
                        )
                    }),
            )
            .child(
                Button::new("storage-settings")
                    .label(t(cx, "storage_settings"))
                    .on_click(|_, _, cx| {
                        shell_state(cx).update(cx, |state, cx| {
                            state.route = Route::Settings {
                                focus_storage: true,
                            };
                            cx.notify();
                        })
                    }),
            )
    }

    fn render_controls(&self, inset: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let (bytes, has_selection) = self.selection().fold((0u64, false), |(sum, _), clip| {
            (sum.saturating_add(clip.entry.size), true)
        });
        v_flex()
            .gap_3()
            .px(px(inset))
            .pt_3()
            .when(self.blocked, |controls| {
                controls.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child(t(cx, "storage_suggestion_help")),
                )
            })
            .child(
                h_flex()
                    .flex_none()
                    .flex_wrap()
                    .items_center()
                    .gap_x_4()
                    .gap_y_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .text_sm()
                                    .text_color(muted)
                                    .child(t(cx, "storage_clip_age")),
                            )
                            .child(
                                div()
                                    .w_48()
                                    .flex_none()
                                    .child(Select::new(&self.age_select).small()),
                            ),
                    )
                    .when(AGES[self.age] == Some(None), |row| {
                        row.child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_none()
                                        .text_sm()
                                        .text_color(muted)
                                        .child(t(cx, "storage_age_days")),
                                )
                                .child(
                                    div()
                                        .w_20()
                                        .flex_none()
                                        .child(Input::new(&self.custom_days).small()),
                                ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .child(div().flex_1().min_w(px(160.)).text_sm().child(t_with(
                        cx,
                        "storage_space_to_free",
                        &[("size", &format_size(bytes))],
                    )))
                    .child(
                        Button::new("storage-review-cleanup")
                            .danger()
                            .label(t(cx, "storage_review_cleanup"))
                            .disabled(!has_selection)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.review_cleanup(window, cx)),
                            ),
                    ),
            )
    }

    fn render_row(
        &mut self,
        ix: usize,
        grid: Grid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let first = ix * grid.columns;
        let last = (first + grid.columns).min(self.visible.len());
        h_flex()
            .h(px(grid.row_height()))
            .px(px(grid.inset))
            .gap(px(GAP))
            .items_start()
            .children((first..last).map(|ix| self.render_card(ix, grid, window, cx)))
            .into_any_element()
    }

    fn render_card(
        &mut self,
        ix: usize,
        grid: Grid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (has_thumb, media_generation, mtime, kind, duration) = {
            let clip = &self.visible[ix];
            (
                clip.entry.thumbnail.is_some(),
                clip.media_generation,
                clip.entry.mtime,
                clip.entry.kind,
                clip.entry.duration,
            )
        };
        let thumbnail = has_thumb
            .then(|| {
                self.thumbnails.get(
                    &self.visible[ix].entry.file,
                    media_generation,
                    mtime,
                    |view: &mut Self| &mut view.thumbnails,
                    window,
                    cx,
                )
            })
            .flatten();
        let file = &self.visible[ix].entry.file;
        let marked = self.marked.contains(file);
        let (title, subtitle) = &self.visible_labels[ix];
        let theme = cx.theme();
        v_flex()
            .id(file_id("storage-card", file))
            .relative()
            .w(px(grid.card_width))
            .rounded(theme.radius)
            .overflow_hidden()
            .border_1()
            .border_color(if marked { theme.ring } else { theme.border })
            .bg(theme.group_box)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(file) = this.visible.get(ix).map(|clip| clip.entry.file.clone()) {
                    this.toggle(&file, cx);
                }
            }))
            .child(preview(thumbnail, kind, duration, grid, cx))
            .child(
                v_flex()
                    .px_2()
                    .py_1p5()
                    .gap_0p5()
                    .child(
                        div()
                            .truncate()
                            .text_sm()
                            .font_medium()
                            .child(title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(subtitle.clone()),
                    ),
            )
            .child(
                h_flex()
                    .absolute()
                    .top_2()
                    .right_2()
                    .size_6()
                    .justify_center()
                    .rounded(theme.radius)
                    .bg(theme.secondary)
                    .child(
                        Checkbox::new(file_id("storage-select", file))
                            .checked(marked)
                            .accessibility_label(t_with(cx, "select_item", &[("title", title)]))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(file) =
                                    this.visible.get(ix).map(|clip| clip.entry.file.clone())
                                {
                                    this.toggle(&file, cx);
                                }
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_grid(&mut self, page_width: f32, cx: &mut Context<Self>) -> AnyElement {
        self.thumbnails.begin_frame();
        let grid = Grid::new(page_width);
        let rows = self.visible.len().div_ceil(grid.columns);
        let row_height_bits = grid.row_height().to_bits();
        if self.row_sizes.0 != rows || self.row_sizes.1 != row_height_bits {
            self.row_sizes = (
                rows,
                row_height_bits,
                Rc::new(vec![size(px(0.), px(grid.row_height())); rows]),
            );
        }
        let sizes = Rc::clone(&self.row_sizes.2);
        let width = self.width.clone();
        let entity = cx.entity_id();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .mt_3()
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let page = f32::from(bounds.size.width);
                        if width.replace(page) != page {
                            cx.notify(entity);
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                v_virtual_list(
                    cx.entity(),
                    "storage-grid",
                    sizes,
                    move |this, range, window, cx| {
                        range
                            .map(|ix| this.render_row(ix, grid, window, cx))
                            .collect::<Vec<_>>()
                    },
                )
                .size_full()
                .pb_4()
                .track_scroll(&self.scroll),
            )
            .child(Scrollbar::vertical(&self.scroll))
            .into_any_element()
    }
}

/// The local clips and disk usage. Blocking.
fn read_storage(service: &AppService) -> nexory_core::Result<(Vec<StorageClip>, DiskSpace)> {
    Ok((service.storage_clips()?, service.disk_space()?))
}

fn age_options(cx: &App) -> Options {
    AGES.iter()
        .map(|age| {
            match age {
                None => t(cx, "storage_all_ages"),
                Some(Some(days)) => t_with(
                    cx,
                    "storage_older_than_days",
                    &[("days", &days.to_string())],
                ),
                Some(None) => t(cx, "storage_custom_age"),
            }
            .into()
        })
        .collect()
}

/// "Used 9 of 10 GB" with a storage limit, else the drive's free space.
fn usage(disk: &DiskSpace, cx: &App) -> String {
    match disk.storage_limit_gb.filter(|max| *max > 0) {
        Some(max) => t_with(
            cx,
            "storage_used_of",
            &[
                ("used", &one_decimal(disk.storage_used as f64 / 1e9)),
                ("max", &max.to_string()),
            ],
        ),
        None => t_with(
            cx,
            "disk_space_left",
            &[("space", &one_decimal(disk.free as f64 / 1e9))],
        ),
    }
}

impl Render for StorageView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let measured = self.width.get();
        let page_width = if measured > 0. {
            measured
        } else {
            (f32::from(window.viewport_size().width) - 48.).max(300.)
        };
        let inset = page_inset(page_width);
        let content = match self.status.clone() {
            Status::Loading => empty_state(None, t(cx, "loading_library"), None, cx),
            Status::Failed(error) => empty_state(
                None,
                error,
                Some(
                    Button::new("storage-retry")
                        .label(t(cx, "retry"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let blocked = match &this.loaded_route {
                                Some(Route::Storage { blocked_bytes }) => *blocked_bytes,
                                _ => None,
                            };
                            this.load(blocked, cx)
                        }))
                        .into_any_element(),
                ),
                cx,
            ),
            Status::Ready if self.clips.is_empty() => {
                empty_state(None, t(cx, "storage_no_local_clips"), None, cx)
            }
            Status::Ready => v_flex()
                .flex_1()
                .min_h_0()
                .child(self.render_controls(inset, cx))
                .child(if self.visible.is_empty() {
                    empty_state(None, t(cx, "storage_no_matching_age"), None, cx)
                } else {
                    self.render_grid(page_width, cx)
                })
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(self.render_header(inset, cx))
            .child(v_flex().flex_1().min_h_0().child(content))
    }
}
