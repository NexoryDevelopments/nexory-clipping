//! The clip and screenshot grids: filters, month groups, bulk selection, card actions and
//! uploads.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _, StyledExt as _,
    VirtualListScrollHandle, WindowExt as _, h_flex, v_flex, v_virtual_list,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, ScrollEvent, SharedString, Size,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, canvas, div,
    prelude::FluentBuilder as _, px, size,
};
use nexory_core::Kind;
use nexory_service::catalog_query::{Card, LibraryPage};
use nexory_ui_shared::format::{format_relative_time, format_size};
use nexory_ui_shared::i18n::Language;
use nexory_ui_shared::{AppShellState, LibraryFilter, Route, t, t_with, toast};

use crate::dialogs::{
    DeleteItem, open_delete_dialog, open_edit_dialog, open_upload_result, open_upload_review,
};
use crate::thumbnails::Thumbnails;
use crate::time::{elapsed_since_now, format_month, month_key};
use crate::{
    GAP, Grid, empty_state, file_id, generated_titles, list_library, page_inset, preview, service,
    shell_state, title_of,
};

const QUERY_DEBOUNCE: Duration = Duration::from_millis(120);
const HEADER_HEIGHT: f32 = 44.;
const MORE_HEIGHT: f32 = 64.;
/// How close to the end, in pixels, scrolling fetches the next page.
const PREFETCH_DISTANCE: f32 = 400.;
/// Past this many loaded cards, a passive refresh waits until the grid is back at the top.
const HOLD_SCROLLED_CARDS: usize = 96;

/// `(media type, favorites only, label)` filters per page.
type MediaFilter = (&'static str, bool, &'static str);
const CLIP_FILTERS: [MediaFilter; 4] = [
    ("", false, "all_media"),
    ("", true, "favorites_only"),
    ("clip", false, "clips"),
    ("record", false, "recordings"),
];
const PICTURE_FILTERS: [MediaFilter; 4] = [
    ("", false, "all_media"),
    ("", true, "favorites_only"),
    ("screenshot", false, "screenshots"),
    ("snip", false, "snips"),
];

#[derive(Clone, Debug, PartialEq)]
enum Status {
    Loading,
    Ready,
    Failed(String),
}

/// A virtual-list row.
#[derive(Clone)]
enum Row {
    Header(SharedString),
    /// Card indexes into `LibraryView::cards`.
    Cards(Range<usize>),
    More,
}

#[derive(Default)]
struct Layout {
    /// `(grid, cards revision)` the rows were built for.
    key: Option<(Grid, u64, bool)>,
    rows: Rc<Vec<Row>>,
    sizes: Rc<Vec<Size<Pixels>>>,
}

type Options = Vec<SharedString>;

/// The clip or screenshot page.
pub struct LibraryView {
    kind: Kind,
    query: String,
    game: Option<String>,
    media: usize,
    games: Vec<String>,
    cards: Vec<Card>,
    /// Cached month group per card (`None` for favorites) so layout rebuilds skip Win32 date calls.
    card_groups: Vec<Option<(u16, u16)>>,
    /// Bumped whenever `cards` changes, so the row layout is rebuilt.
    cards_revision: u64,
    version: Option<u64>,
    next: Option<usize>,
    status: Status,
    warning: Option<String>,
    pending_move: Option<String>,
    /// Bumped per first-page request; older results are dropped.
    request: u64,
    loading_more: bool,
    paging_error: Option<String>,
    /// A passive refresh waits while the user is selecting or deep in the grid.
    deferred: bool,
    library_revision: u64,
    marked: BTreeSet<String>,
    favorites_pending: HashSet<String>,
    uploading: Option<String>,
    upload_cancelling: bool,
    /// Links returned by uploads whose library record could not be saved, by file and revision.
    links: HashMap<(String, String), String>,
    thumbnails: Thumbnails,
    scroll: VirtualListScrollHandle,
    width: Rc<Cell<f32>>,
    layout: Layout,
    game_select: Entity<SelectState<Options>>,
    media_select: Entity<SelectState<Options>>,
    debounce: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl LibraryView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = shell_state(cx);
        let (kind, query, library_revision, active_route) = {
            let state = state.read(cx);
            let kind = if state.route == Route::Screenshots {
                Kind::Screenshot
            } else {
                Kind::Clip
            };
            let active_route = matches!(state.route, Route::Clips | Route::Screenshots);
            (
                kind,
                state.query.clone(),
                state.library_revision,
                active_route,
            )
        };
        let all_games: Options = vec![t(cx, "all_games").into()];
        let game_select =
            cx.new(|cx| SelectState::new(all_games, Some(IndexPath::new(0)), window, cx));
        let media_labels = media_options(kind, cx);
        let media_select =
            cx.new(|cx| SelectState::new(media_labels, Some(IndexPath::new(0)), window, cx));
        let subscriptions = vec![
            cx.observe_in(&state, window, |this, state, window, cx| {
                this.sync(state, window, cx)
            }),
            cx.subscribe_in(
                &game_select,
                window,
                |this, _, event: &SelectEvent<Options>, window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    let game = value
                        .as_ref()
                        .and_then(|value| {
                            this.games
                                .iter()
                                .find(|game| game.as_str() == value.as_ref())
                        })
                        .cloned();
                    if game != this.game {
                        this.game = game;
                        this.filter(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &media_select,
                window,
                |this, _, event: &SelectEvent<Options>, window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    let options = media_options(this.kind, cx);
                    let media = value
                        .as_ref()
                        .and_then(|value| options.iter().position(|option| option == value))
                        .unwrap_or(0);
                    if media != this.media {
                        this.media = media;
                        this.filter(window, cx);
                    }
                },
            ),
        ];
        let mut view = Self {
            kind,
            query,
            game: None,
            media: 0,
            games: Vec::new(),
            cards: Vec::new(),
            card_groups: Vec::new(),
            cards_revision: 0,
            version: None,
            next: None,
            status: Status::Loading,
            warning: None,
            pending_move: None,
            request: 0,
            loading_more: false,
            paging_error: None,
            deferred: !active_route,
            library_revision,
            marked: BTreeSet::new(),
            favorites_pending: HashSet::new(),
            uploading: None,
            upload_cancelling: false,
            links: HashMap::new(),
            thumbnails: Thumbnails::default(),
            scroll: VirtualListScrollHandle::new(),
            width: Rc::new(Cell::new(0.)),
            layout: Layout::default(),
            game_select,
            media_select,
            debounce: None,
            _subscriptions: subscriptions,
        };
        if active_route {
            view.refresh(false, window, cx);
        }
        view
    }

    /// Whether an upload is running.
    pub fn is_uploading(&self) -> bool {
        self.uploading.is_some()
    }

    /// Whether a running upload was asked to stop.
    pub fn is_upload_cancelling(&self) -> bool {
        self.upload_cancelling
    }

    pub fn cancel_upload(&mut self, cx: &mut Context<Self>) {
        if self.uploading.is_some() && !self.upload_cancelling {
            self.upload_cancelling = true;
            service(cx).cancel_upload();
            cx.notify();
        }
    }

    /// Clears the bulk selection. Returns whether anything was selected.
    pub fn clear_marked(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.marked.is_empty() {
            return false;
        }
        self.marked.clear();
        self.release_deferred(window, cx);
        cx.notify();
        true
    }

    /// Follows the shell's route, search text and library changes.
    fn sync(&mut self, state: Entity<AppShellState>, window: &mut Window, cx: &mut Context<Self>) {
        let (route, query, library_revision) = {
            let state = state.read(cx);
            (
                state.route.clone(),
                state.query.clone(),
                state.library_revision,
            )
        };
        let library_changed = library_revision != self.library_revision;
        self.library_revision = library_revision;
        let kind = match route {
            Route::Clips => Kind::Clip,
            Route::Screenshots => Kind::Screenshot,
            _ => {
                self.deferred |= library_changed;
                return;
            }
        };
        if kind != self.kind {
            self.kind = kind;
            self.query = query;
            self.thumbnails.clear(window, cx);
            self.reset_filters(window, cx);
            self.cards.clear();
            self.card_groups.clear();
            self.cards_revision += 1;
            self.status = Status::Loading;
            self.marked.clear();
            self.filter(window, cx);
            return;
        }
        if query != self.query {
            self.query = query;
            self.debounce = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(QUERY_DEBOUNCE).await;
                let _ = this.update_in(cx, |this, window, cx| this.filter(window, cx));
            }));
        }
        if library_changed || self.deferred {
            self.refresh_passive(window, cx);
        }
    }

    fn reset_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.game = None;
        self.media = 0;
        let options = media_options(self.kind, cx);
        self.media_select.update(cx, |select, cx| {
            select.set_items(options, window, cx);
            select.set_selected_index(Some(IndexPath::new(0)), window, cx);
        });
        self.game_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(0)), window, cx)
        });
    }

    fn filters(&self) -> &'static [MediaFilter; 4] {
        match self.kind {
            Kind::Clip => &CLIP_FILTERS,
            Kind::Screenshot => &PICTURE_FILTERS,
        }
    }

    fn page(&self, offset: usize, scan: bool, cx: &App) -> LibraryPage {
        let (media_type, favorites_only, _) = self.filters()[self.media];
        LibraryPage {
            kind: self.kind,
            query: self.query.clone(),
            game: match self.kind {
                Kind::Clip => self.game.clone().unwrap_or_default(),
                Kind::Screenshot => String::new(),
            },
            media_type: media_type.into(),
            favorites_only,
            generated_titles: generated_titles(cx),
            offset,
            version: self.version,
            scan,
            target: None,
        }
    }

    /// Releases cached card thumbnails from RAM and the GPU atlas (e.g., while viewing a clip).
    pub fn release_thumbnails(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.thumbnails.clear(window, cx);
    }

    /// New filters: start from the top with no selection.
    fn filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked.clear();
        self.next = None;
        self.scroll.scroll_to_item(0, gpui_kit::ScrollStrategy::Top);
        self.refresh(false, window, cx);
    }

    fn holding(&self) -> bool {
        !self.marked.is_empty()
            || self.loading_more
            || (self.cards.len() > HOLD_SCROLLED_CARDS && self.scroll.offset().y < px(0.))
    }

    /// A refresh nobody asked for: wait while it would disturb the user.
    fn refresh_passive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.holding() {
            self.deferred = true;
        } else {
            self.refresh(false, window, cx);
        }
    }

    fn release_deferred(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.deferred && !self.holding() {
            self.refresh(false, window, cx);
        }
    }

    /// Reloads the first page. Shown cards stay until the result lands.
    fn refresh(&mut self, scan: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.deferred = false;
        self.request += 1;
        let request = self.request;
        let page = self.page(0, scan, cx);
        let service = service(cx);
        let task = cx.background_spawn(async move {
            let cards = list_library(&service, page);
            (cards, service.pending_media_move())
        });
        cx.spawn_in(window, async move |this, cx| {
            let (result, pending_move) = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.request != request {
                    return;
                }
                this.pending_move = pending_move;
                match result {
                    Ok(page) => {
                        this.card_groups = page.cards.iter().map(card_group).collect();
                        this.cards = page.cards;
                        this.cards_revision += 1;
                        this.next = page.next;
                        this.version = Some(page.version);
                        this.paging_error = None;
                        this.warning = (page.skipped > 0).then(|| {
                            t_with(
                                cx,
                                "library_skipped",
                                &[("count", &page.skipped.to_string())],
                            )
                        });
                        this.status = Status::Ready;
                        this.set_games(page.games, window, cx);
                    }
                    Err(error) => this.status = Status::Failed(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_games(&mut self, mut games: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        games.sort_by_key(|game| game.to_lowercase());
        if games == self.games {
            return;
        }
        let selected = self
            .game
            .as_ref()
            .and_then(|game| games.iter().position(|listed| listed == game))
            .map_or(0, |ix| ix + 1);
        let options: Options = std::iter::once(t(cx, "all_games").into())
            .chain(games.iter().map(|game| SharedString::from(game.clone())))
            .collect();
        self.games = games;
        self.game_select.update(cx, |select, cx| {
            select.set_items(options, window, cx);
            select.set_selected_index(Some(IndexPath::new(selected)), window, cx);
        });
    }

    fn load_more(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(offset) = self.next else {
            return;
        };
        if self.loading_more || self.status != Status::Ready {
            return;
        }
        self.loading_more = true;
        self.paging_error = None;
        let request = self.request;
        let page = self.page(offset, false, cx);
        let service = service(cx);
        let task = cx.background_spawn(async move { list_library(&service, page) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.loading_more = false;
                if this.request != request {
                    return;
                }
                match result {
                    Ok(page) => {
                        // The library changed since the first page: the service restarted at 0.
                        if page.offset == 0 {
                            this.card_groups = page.cards.iter().map(card_group).collect();
                            this.cards = page.cards;
                        } else {
                            this.card_groups.extend(page.cards.iter().map(card_group));
                            this.cards.extend(page.cards);
                        }
                        this.cards_revision += 1;
                        this.next = page.next;
                        this.version = Some(page.version);
                    }
                    Err(error) => this.paging_error = Some(error.to_string()),
                }
                this.release_deferred(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn on_scroll(&mut self, _: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let offset = -self.scroll.offset().y;
        if offset <= px(0.) {
            self.release_deferred(window, cx);
        }
        if self.scroll.max_offset().y - offset < px(PREFETCH_DISTANCE) {
            self.load_more(window, cx);
        }
    }

    fn selected(&self) -> Vec<&Card> {
        self.cards
            .iter()
            .filter(|card| self.marked.contains(&card.entry.file))
            .collect()
    }

    fn toggle_marked(&mut self, file: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.marked.remove(file) {
            self.marked.insert(file.to_owned());
        }
        self.release_deferred(window, cx);
        cx.notify();
    }

    fn link<'a>(&'a self, card: &'a Card) -> Option<&'a str> {
        if let Some(url) = card.entry.upload_url.as_deref() {
            return Some(url);
        }
        if self.links.is_empty() {
            return None;
        }
        self.links
            .iter()
            .find(|((file, rev), _)| *file == card.entry.file && *rev == card.revision)
            .map(|(_, url)| url.as_str())
    }

    fn open(&mut self, card: &Card, open_trim: bool, window: &mut Window, cx: &mut Context<Self>) {
        if card.entry.cloud_only {
            let service = service(cx);
            let file = card.entry.file.clone();
            let task = cx.background_spawn(async move { service.open_uploaded_clip(&file) });
            notify_failure(task, window, cx);
            return;
        }
        let file = card.entry.file.clone();
        let (media_type, favorites_only, _) = self.filters()[self.media];
        let filter = LibraryFilter {
            kind: self.kind,
            query: self.query.clone(),
            game: self.game.clone().unwrap_or_default(),
            media_type: media_type.to_owned(),
            favorites_only,
        };
        shell_state(cx).update(cx, |state, cx| {
            state.library_filter = Some(filter);
            state.route = Route::Player { file, open_trim };
            cx.notify();
        });
    }

    fn file_action(
        &mut self,
        action: &'static str,
        file: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let service = service(cx);
        let task = cx.background_spawn(async move { service.file_action(action, &file) });
        let copied = t(cx, "file_copied");
        cx.spawn_in(window, async move |_, cx| {
            let result = task.await;
            let _ = cx.update(|window, cx| match result {
                Ok(()) if action == "copy" => window.push_notification(toast(copied), cx),
                Ok(()) => {}
                Err(error) => window.push_notification(toast(error.to_string()), cx),
            });
        })
        .detach();
    }

    fn toggle_favorite(&mut self, card: &Card, window: &mut Window, cx: &mut Context<Self>) {
        let file = card.entry.file.clone();
        if !self.favorites_pending.insert(file.clone()) {
            return;
        }
        let (revision, favorite) = (card.revision.clone(), !card.entry.favorite);
        let service = service(cx);
        let task = cx.background_spawn({
            let file = file.clone();
            async move { service.set_favorite(&file, &revision, favorite) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.favorites_pending.remove(&file);
                if let Err(error) = result {
                    window.push_notification(toast(error.to_string()), cx);
                }
                this.refresh(false, window, cx);
            });
        })
        .detach();
    }

    fn copy_link(&mut self, card: &Card, window: &mut Window, cx: &mut Context<Self>) {
        let service = service(cx);
        let transient = card
            .entry
            .upload_url
            .is_none()
            .then(|| self.link(card))
            .flatten();
        let file = card.entry.file.clone();
        let result = match transient {
            Some(url) => service.copy_returned_link(url),
            None => service.copy_upload_link(&file),
        };
        let message = match result {
            Ok(()) => t(cx, "upload_link_copied"),
            Err(error) => error.to_string(),
        };
        window.push_notification(toast(message), cx);
    }

    fn request_delete(&mut self, cards: Vec<Card>, window: &mut Window, cx: &mut Context<Self>) {
        let items: Vec<_> = cards
            .iter()
            .filter(|card| !card.entry.cloud_only)
            .map(|card| DeleteItem {
                file: card.entry.file.clone(),
                title: title_of(&card.entry, cx),
                size: card.entry.size,
                revision: card.revision.clone(),
                generation: card.media_generation,
                uploaded: card.entry.upload_url.is_some(),
            })
            .collect();
        let view = cx.entity().downgrade();
        open_delete_dialog(
            items,
            move |failed, window, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.marked = failed.into_iter().collect();
                    this.refresh(false, window, cx);
                });
            },
            window,
            cx,
        );
    }

    fn request_edit(&mut self, card: &Card, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity().downgrade();
        open_edit_dialog(
            card.entry.file.clone(),
            card.entry.title.clone().unwrap_or_default(),
            card.entry.game.clone().unwrap_or_default(),
            move |window, cx| {
                let _ = view.update(cx, |this, cx| this.refresh(false, window, cx));
            },
            window,
            cx,
        );
    }

    fn uploadable(&self) -> Vec<Card> {
        self.selected()
            .into_iter()
            .filter(|card| {
                card.entry.kind == Kind::Clip && !card.entry.cloud_only && self.link(card).is_none()
            })
            .cloned()
            .collect()
    }

    fn review_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cards = self.uploadable();
        let items = cards
            .iter()
            .map(|card| (title_of(&card.entry, cx), card.entry.file.clone()))
            .collect();
        let view = cx.entity().downgrade();
        open_upload_review(
            items,
            move |window, cx| {
                let cards = cards.clone();
                let _ = view.update(cx, |this, cx| this.upload(cards, window, cx));
            },
            window,
            cx,
        );
    }

    /// Uploads `cards` one at a time, stopping at a warning, an error or a cancel.
    fn upload(&mut self, cards: Vec<Card>, window: &mut Window, cx: &mut Context<Self>) {
        if self.uploading.is_some() || cards.is_empty() {
            return;
        }
        self.upload_cancelling = false;
        cx.spawn_in(window, async move |this, cx| {
            let mut finished = true;
            for card in cards {
                let started = this.update(cx, |this, cx| {
                    this.uploading = Some(card.entry.file.clone());
                    cx.notify();
                    service(cx)
                });
                let Ok(service) = started else {
                    return;
                };
                let (file, size, revision) = (
                    card.entry.file.clone(),
                    card.entry.size,
                    card.revision.clone(),
                );
                let reply = cx
                    .background_spawn(async move { service.upload_clip(&file, size, &revision) })
                    .await;
                let stop = this.update_in(cx, |this, window, cx| match reply {
                    Ok(reply) => {
                        if let Some(url) = &reply.url {
                            if let Some(listed) = this.cards.iter_mut().find(|listed| {
                                listed.entry.file == card.entry.file
                                    && listed.revision == card.revision
                            }) {
                                listed.entry.upload_url = Some(url.clone());
                            }
                            if reply.warning.is_some() {
                                this.links.insert(
                                    (card.entry.file.clone(), card.revision.clone()),
                                    url.clone(),
                                );
                            }
                        }
                        match reply.warning {
                            Some(warning) => {
                                open_upload_result(reply.url, warning, window, cx);
                                true
                            }
                            None => this.upload_cancelling,
                        }
                    }
                    Err(error) => {
                        window.push_notification(toast(error.to_string()), cx);
                        true
                    }
                });
                if stop.unwrap_or(true) {
                    finished = false;
                    break;
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.uploading = None;
                this.upload_cancelling = false;
                if finished {
                    window.push_notification(toast(t(cx, "upload_finished")), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn retry_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let service = service(cx);
        let task = cx.background_spawn(async move { service.retry_media_move() });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok((message, _)) if !message.is_empty() => {
                        window.push_notification(toast(message), cx)
                    }
                    Ok(_) => {}
                    Err(error) => window.push_notification(toast(error.to_string()), cx),
                }
                this.refresh(false, window, cx);
            });
        })
        .detach();
    }

    fn dismiss_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match service(cx).dismiss_media_move() {
            Ok(()) => {
                self.pending_move = None;
                cx.notify();
            }
            Err(error) => window.push_notification(toast(error.to_string()), cx),
        }
    }

    fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_filters(window, cx);
        self.query.clear();
        // The shell owns the search box; keep its query in sync before re-filtering below.
        shell_state(cx).update(cx, |state, cx| {
            state.query.clear();
            cx.notify();
        });
        self.filter(window, cx);
    }

    /// Rebuilds the flattened rows when the cards or the column count changed.
    fn layout(&mut self, grid: Grid, cx: &App) -> (Rc<Vec<Row>>, Rc<Vec<Size<Pixels>>>) {
        let key = (grid, self.cards_revision, self.next.is_some());
        if self.layout.key != Some(key) {
            let locale = cx.global::<Language>().locale().to_owned();
            let favorites = t(cx, "favorites");
            let groups = &self.card_groups;
            let mut rows = Vec::new();
            let mut sizes = Vec::new();
            let mut start = 0;
            while start < groups.len() {
                let group = groups[start];
                let end = start
                    + groups[start..]
                        .iter()
                        .take_while(|other| **other == group)
                        .count();
                let label = match group {
                    None => favorites.clone(),
                    Some(month) => format_month(month, &locale),
                };
                rows.push(Row::Header(label.into()));
                sizes.push(size(px(0.), px(HEADER_HEIGHT)));
                for first in (start..end).step_by(grid.columns) {
                    rows.push(Row::Cards(first..(first + grid.columns).min(end)));
                    sizes.push(size(px(0.), px(grid.row_height())));
                }
                start = end;
            }
            if self.next.is_some() {
                rows.push(Row::More);
                sizes.push(size(px(0.), px(MORE_HEIGHT)));
            }
            self.layout = Layout {
                key: Some(key),
                rows: Rc::new(rows),
                sizes: Rc::new(sizes),
            };
        }
        (self.layout.rows.clone(), self.layout.sizes.clone())
    }

    fn render_row(
        &mut self,
        ix: usize,
        grid: Grid,
        now: std::time::SystemTime,
        just_now: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let row = self.layout.rows.get(ix).cloned();
        match row {
            Some(Row::Header(label)) => div()
                .h(px(HEADER_HEIGHT))
                .px(px(grid.inset))
                .pt_4()
                .text_sm()
                .font_semibold()
                .text_color(cx.theme().muted_foreground)
                .child(label)
                .into_any_element(),
            Some(Row::Cards(range)) => h_flex()
                .h(px(grid.row_height()))
                .px(px(grid.inset))
                .gap(px(GAP))
                .items_start()
                .children(range.map(|ix| self.render_card(ix, grid, now, just_now, window, cx)))
                .into_any_element(),
            Some(Row::More) => h_flex()
                .h(px(MORE_HEIGHT))
                .px(px(grid.inset))
                .justify_center()
                .items_center()
                .gap_3()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .map(|row| match (&self.paging_error, self.loading_more) {
                    (Some(error), _) => row
                        .child(div().text_color(cx.theme().danger).child(error.clone()))
                        .child(
                            Button::new("library-retry-more")
                                .small()
                                .label(t(cx, "retry"))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.load_more(window, cx)),
                                ),
                        ),
                    (None, true) => row
                        .child(Spinner::new().small())
                        .child(t(cx, "loading_library")),
                    (None, false) => row,
                })
                .into_any_element(),
            None => div().into_any_element(),
        }
    }

    fn render_card(
        &mut self,
        ix: usize,
        grid: Grid,
        now: std::time::SystemTime,
        just_now: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (has_thumbnail, media_generation, mtime, kind, duration, cloud_only, size) = {
            let card = &self.cards[ix];
            (
                card.has_thumbnail,
                card.media_generation,
                card.entry.mtime,
                card.entry.kind,
                card.entry.duration,
                card.entry.cloud_only,
                card.entry.size,
            )
        };
        let thumbnail = has_thumbnail
            .then(|| {
                self.thumbnails.get(
                    &self.cards[ix].entry.file,
                    media_generation,
                    mtime,
                    |view: &mut Self| &mut view.thumbnails,
                    window,
                    cx,
                )
            })
            .flatten();
        let card = &self.cards[ix];
        let entry = &card.entry;
        let file = &entry.file;
        let marked = self.marked.contains(file);
        let link = self.link(card);
        let title = title_of(entry, cx);
        let theme = cx.theme();
        let relative = format_relative_time(elapsed_since_now(now, mtime), just_now);
        let mut meta = String::with_capacity(48);
        if !cloud_only {
            meta.push_str(&format_size(size));
            meta.push_str(" · ");
        }
        meta.push_str(&relative);
        if let Some(game) = &entry.game {
            meta.push_str(" · ");
            meta.push_str(game);
        }
        let preview_click = cx.listener(move |this, _, window, cx| {
            let Some(card) = this.cards.get(ix).cloned() else {
                return;
            };
            if !this.marked.is_empty() && !card.entry.cloud_only {
                this.toggle_marked(&card.entry.file, window, cx);
            } else {
                this.open(&card, false, window, cx);
            }
        });
        v_flex()
            .id(file_id("clip-card", file))
            .group("card")
            .relative()
            .w(px(grid.card_width))
            .rounded(theme.radius)
            .overflow_hidden()
            .border_1()
            .border_color(if marked { theme.ring } else { theme.border })
            .bg(theme.group_box)
            .child(
                div()
                    .id(file_id("card-preview", file))
                    .cursor_pointer()
                    .on_click(preview_click)
                    .child(preview(thumbnail, kind, duration, grid, cx)),
            )
            .child(self.render_card_footer(ix, card, &title, meta, link, cx))
            .child(self.render_card_actions(ix, card, &title, link.is_some(), cx))
            .into_any_element()
    }

    fn render_card_footer(
        &self,
        ix: usize,
        card: &Card,
        title: &str,
        meta: String,
        link: Option<&str>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let entry = &card.entry;
        let theme = cx.theme();
        let star = if entry.favorite { "★" } else { "☆" };
        let star_color = if entry.favorite {
            theme.warning
        } else {
            theme.muted_foreground
        };
        let favorite_label = t(
            cx,
            if entry.favorite {
                "remove_favorite"
            } else {
                "add_favorite"
            },
        );
        v_flex()
            .px_2()
            .py_1p5()
            .gap_0p5()
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_medium()
                            .child(title.to_owned()),
                    )
                    .child(
                        Button::new(file_id("card-favorite", &entry.file))
                            .ghost()
                            .xsmall()
                            .tooltip(favorite_label)
                            .disabled(self.favorites_pending.contains(&entry.file))
                            .child(div().text_color(star_color).child(star))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(card) = this.cards.get(ix).cloned() {
                                    this.toggle_favorite(&card, window, cx);
                                }
                            })),
                    )
                    .map(
                        |row| match (link, self.uploading.as_deref() == Some(&entry.file)) {
                            (Some(url), _) => row.child(
                                Button::new(file_id("card-link", &entry.file))
                                    .xsmall()
                                    .label(t(cx, "upload_copy_link"))
                                    .tooltip(url.to_owned())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(card) = this.cards.get(ix).cloned() {
                                            this.copy_link(&card, window, cx);
                                        }
                                    })),
                            ),
                            (None, true) => row.child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t(cx, "uploading")),
                            ),
                            (None, false) => row,
                        },
                    ),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .when(entry.cloud_only, |line| {
                        line.child(
                            div()
                                .px_1()
                                .rounded(cx.theme().radius)
                                .border_1()
                                .border_color(cx.theme().border)
                                .child(t(cx, "cloud_only")),
                        )
                    })
                    .child(div().min_w_0().truncate().child(meta)),
            )
    }

    /// The quick actions over a card's preview: visible on hover, and while selecting.
    fn render_card_actions(
        &self,
        ix: usize,
        card: &Card,
        title: &str,
        has_link: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let entry = &card.entry;
        let file = &entry.file;
        let selecting = !self.marked.is_empty();
        let marked = self.marked.contains(file);
        let action = |id: &'static str, icon: Icon, label: String| {
            Button::new(file_id(id, file))
                .secondary()
                .xsmall()
                .icon(icon)
                .tooltip(label)
        };
        let mut actions: Vec<AnyElement> = Vec::with_capacity(7);
        if entry.cloud_only {
            actions.push(
                Button::new(file_id("card-open-online", file))
                    .secondary()
                    .xsmall()
                    .label(t(cx, "open_online"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(card) = this.cards.get(ix).cloned() {
                            this.open(&card, false, window, cx);
                        }
                    }))
                    .into_any_element(),
            );
        } else {
            if !selecting {
                actions.push(
                    action("card-copy", Icon::new(IconName::Copy), t(cx, "copy_file"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(file) =
                                this.cards.get(ix).map(|card| card.entry.file.clone())
                            {
                                this.file_action("copy", file, window, cx);
                            }
                        }))
                        .into_any_element(),
                );
                actions.push(
                    action(
                        "card-folder",
                        Icon::new(IconName::FolderOpen),
                        t(cx, "open_folder"),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(file) = this.cards.get(ix).map(|card| card.entry.file.clone()) {
                            this.file_action("folder", file, window, cx);
                        }
                    }))
                    .into_any_element(),
                );
                if entry.kind == Kind::Clip && !has_link {
                    actions.push(
                        action(
                            "card-upload",
                            Icon::new(gpui_kit::assets::IconName::Upload),
                            t(cx, "upload"),
                        )
                        .disabled(self.uploading.is_some())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(card) = this.cards.get(ix).cloned() {
                                this.upload(vec![card], window, cx);
                            }
                        }))
                        .into_any_element(),
                    );
                }
                if entry.kind == Kind::Clip && entry.duration > 0. {
                    actions.push(
                        action(
                            "card-trim",
                            Icon::new(gpui_kit::assets::IconName::Scissors),
                            t(cx, "trim"),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(card) = this.cards.get(ix).cloned() {
                                this.open(&card, true, window, cx);
                            }
                        }))
                        .into_any_element(),
                    );
                }
                actions.push(
                    action(
                        "card-edit",
                        Icon::new(gpui_kit::assets::IconName::SquarePen),
                        t(cx, "edit_title_and_game"),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(card) = this.cards.get(ix).cloned() {
                            this.request_edit(&card, window, cx);
                        }
                    }))
                    .into_any_element(),
                );
                let delete = if entry.upload_url.is_some() {
                    "remove_local_copy"
                } else {
                    "delete"
                };
                actions.push(
                    action(
                        "card-delete",
                        Icon::new(gpui_kit::assets::IconName::Trash),
                        t(cx, delete),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(card) = this.cards.get(ix).cloned() {
                            this.request_delete(vec![card], window, cx);
                        }
                    }))
                    .into_any_element(),
                );
            }
            actions.push(
                h_flex()
                    .size_6()
                    .justify_center()
                    .rounded(cx.theme().radius)
                    .bg(cx.theme().secondary)
                    .child(
                        Checkbox::new(file_id("card-select", file))
                            .checked(marked)
                            .accessibility_label(t_with(cx, "select_item", &[("title", title)]))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(file) =
                                    this.cards.get(ix).map(|card| card.entry.file.clone())
                                {
                                    this.toggle_marked(&file, window, cx);
                                }
                            })),
                    )
                    .into_any_element(),
            );
        }
        h_flex()
            .absolute()
            .top_2()
            .right_2()
            .gap_1()
            .when(!selecting, |bar| {
                bar.opacity(0.)
                    .group_hover("card", |style| style.opacity(1.))
            })
            .children(actions)
    }

    fn render_filters(&self, inset: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let label = |key: &str| {
            div()
                .flex_none()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(t(cx, key))
        };
        h_flex()
            .flex_none()
            .flex_wrap()
            .w_full()
            .items_center()
            .gap_x_4()
            .gap_y_2()
            .px(px(inset))
            .pt_3()
            .pb_2()
            .when(self.kind == Kind::Clip, |bar| {
                bar.child(
                    h_flex().items_center().gap_2().child(label("game")).child(
                        div()
                            .w_48()
                            .flex_none()
                            .child(Select::new(&self.game_select).small()),
                    ),
                )
            })
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(label("media_type"))
                    .child(
                        div()
                            .w_40()
                            .flex_none()
                            .child(Select::new(&self.media_select).small()),
                    ),
            )
    }

    fn render_banners(&self, inset: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let banner = || {
            h_flex()
                .flex_wrap()
                .mx(px(inset))
                .mt_2()
                .gap_3()
                .px_3()
                .py_2()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().group_box)
                .text_sm()
        };
        v_flex()
            .when_some(self.warning.clone(), |banners, warning| {
                banners.child(
                    banner()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(cx.theme().warning)
                                .child(warning),
                        )
                        .child(
                            Button::new("library-warning-retry")
                                .small()
                                .label(t(cx, "retry"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.refresh(true, window, cx)
                                })),
                        ),
                )
            })
            .when_some(self.pending_move.clone(), |banners, message| {
                banners.child(
                    banner()
                        .child(div().flex_1().min_w_0().child(message))
                        .child(
                            Button::new("media-move-retry")
                                .small()
                                .label(t(cx, "retry_media_move"))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.retry_move(window, cx)),
                                ),
                        )
                        .child(
                            Button::new("media-move-dismiss")
                                .small()
                                .ghost()
                                .label(t(cx, "dismiss"))
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.dismiss_move(window, cx)
                                    }),
                                ),
                        ),
                )
            })
    }

    fn render_bulk_actions(&self, inset: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let mut count = 0usize;
        let mut uploadable = false;
        for card in &self.cards {
            if self.marked.contains(&card.entry.file) {
                count += 1;
                if !uploadable
                    && card.entry.kind == Kind::Clip
                    && !card.entry.cloud_only
                    && self.link(card).is_none()
                {
                    uploadable = true;
                }
            }
        }
        h_flex()
            .flex_wrap()
            .mx(px(inset))
            .mt_2()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .child(
                Button::new("bulk-select-visible")
                    .small()
                    .label(t(cx, "select_visible"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let files = this
                            .cards
                            .iter()
                            .filter(|card| !card.entry.cloud_only)
                            .map(|card| card.entry.file.clone());
                        this.marked.extend(files);
                        cx.notify();
                    })),
            )
            .when(self.kind == Kind::Clip, |bar| {
                bar.child(
                    Button::new("bulk-upload")
                        .small()
                        .label(t(
                            cx,
                            if self.uploading.is_some() {
                                "uploading"
                            } else {
                                "upload"
                            },
                        ))
                        .disabled(self.uploading.is_some() || !uploadable)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.review_upload(window, cx)),
                        ),
                )
            })
            .child(
                Button::new("bulk-delete")
                    .small()
                    .danger()
                    .label(t_with(
                        cx,
                        "delete_selected",
                        &[("count", &count.to_string())],
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let cards = this.selected().into_iter().cloned().collect();
                        this.request_delete(cards, window, cx)
                    })),
            )
            .child(
                Button::new("bulk-cancel")
                    .small()
                    .ghost()
                    .label(t(cx, "cancel"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_marked(window, cx);
                    })),
            )
    }

    fn render_content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.status.clone() {
            Status::Loading => empty_state(None, t(cx, "loading_library"), None, cx),
            Status::Failed(error) => empty_state(
                None,
                error,
                Some(
                    Button::new("library-retry")
                        .label(t(cx, "retry"))
                        .on_click(cx.listener(|this, _, window, cx| this.refresh(true, window, cx)))
                        .into_any_element(),
                ),
                cx,
            ),
            Status::Ready if self.cards.is_empty() => {
                let filtered = !self.query.is_empty() || self.game.is_some() || self.media != 0;
                let (icon, title, hint) = match self.kind {
                    Kind::Clip => (
                        gpui_kit::assets::IconName::Film,
                        "no_clips_yet",
                        "use_the_replay_hotkey_or_save_a_clip",
                    ),
                    Kind::Screenshot => (
                        gpui_kit::assets::IconName::Images,
                        "no_screenshots_yet",
                        "use_the_screenshot_or_snip_hotkey_to_add",
                    ),
                };
                let detail = if filtered {
                    Button::new("library-clear-filters")
                        .label(t(cx, "clear_filters"))
                        .on_click(cx.listener(|this, _, window, cx| this.clear_filters(window, cx)))
                        .into_any_element()
                } else {
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(t(cx, hint))
                        .into_any_element()
                };
                let title = t(cx, if filtered { "no_matches" } else { title });
                empty_state(Some(Icon::new(icon)), title, Some(detail), cx)
            }
            Status::Ready => self.render_grid(window, cx),
        }
    }

    fn render_grid(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.thumbnails.begin_frame();
        let measured = self.width.get();
        let page_width = if measured > 0. {
            measured
        } else {
            (f32::from(window.viewport_size().width) - 48.).max(300.)
        };
        let grid = Grid::new(page_width);
        let (rows, sizes) = self.layout(grid, cx);
        let total_rows = rows.len();
        let width = self.width.clone();
        let entity = cx.entity_id();
        div()
            .id("library-grid-area")
            .relative()
            .flex_1()
            .min_h_0()
            .on_scroll(cx.listener(Self::on_scroll))
            .child(
                canvas(
                    move |bounds, _, cx| {
                        // Rows are sized from the page width; a new width lays them out again.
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
                    "library-grid",
                    sizes,
                    move |this, range, window, cx| {
                        // Automatically lazy-load the next page whenever the bottom rows are
                        // visible (ignoring the single-row measure probe at row 0).
                        if this.next.is_some()
                            && !this.loading_more
                            && this.paging_error.is_none()
                            && (range.start > 0 || range.end > 1 || total_rows <= 2)
                            && range.end >= total_rows.saturating_sub(2)
                        {
                            cx.defer_in(window, |this, window, cx| this.load_more(window, cx));
                        }
                        let now = std::time::SystemTime::now();
                        let just_now = nexory_ui_shared::ts(cx, "just_now");
                        range
                            .map(|ix| this.render_row(ix, grid, now, just_now.as_ref(), window, cx))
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

fn card_group(card: &Card) -> Option<(u16, u16)> {
    (!card.entry.favorite).then(|| month_key(card.entry.mtime))
}

fn media_options(kind: Kind, cx: &App) -> Options {
    let filters = match kind {
        Kind::Clip => &CLIP_FILTERS,
        Kind::Screenshot => &PICTURE_FILTERS,
    };
    filters
        .iter()
        .map(|(_, _, key)| t(cx, key).into())
        .collect()
}

/// Shows the error of a background command that has no success message.
fn notify_failure(task: Task<nexory_core::Result<()>>, window: &mut Window, cx: &mut App) {
    window
        .spawn(cx, async move |cx| {
            if let Err(error) = task.await {
                let _ =
                    cx.update(|window, cx| window.push_notification(toast(error.to_string()), cx));
            }
        })
        .detach();
}

impl Render for LibraryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = self.status == Status::Ready;
        let selecting = !self.marked.is_empty();
        let measured = self.width.get();
        let page_width = if measured > 0. {
            measured
        } else {
            (f32::from(window.viewport_size().width) - 48.).max(300.)
        };
        let inset = page_inset(page_width);
        v_flex()
            .size_full()
            .when(ready, |page| page.child(self.render_filters(inset, cx)))
            .when(ready, |page| page.child(self.render_banners(inset, cx)))
            .when(ready && selecting, |page| {
                page.child(self.render_bulk_actions(inset, cx))
            })
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .pt_1()
                    .child(self.render_content(window, cx)),
            )
    }
}
