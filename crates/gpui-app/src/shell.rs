//! The GPUI application: service startup, the event pump, the tray and the library window.
//!
//! The process lives in the tray. The library window is opened on demand and fully dropped when
//! closed, so no window or GPU resources stay allocated while a game runs.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, TitleBar,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, AssetSource, Bounds, ClickEvent, Context,
    Entity, FocusHandle, Global, Hsla, Image, ImageFormat, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, QuitMode, Render, SharedString, Styled as _, Subscription,
    Window, WindowBounds, WindowControlArea, WindowId, WindowOptions, actions, div, img,
    prelude::FluentBuilder as _, px, size,
};
use nexory_core::Result;
use nexory_service::diagnostics::Issue;
use nexory_service::events::Notification;
use nexory_service::{AppEvent, AppService, DiskSpace, native, updates};
use nexory_ui_library::{LibraryIcons, LibraryView, StorageView, open_guide_dialog};
use nexory_ui_player::{PlayerEvent, PlayerIcons, PlayerView};
use nexory_ui_settings::{DiagnosticsView, SettingsIcons, SettingsView};
use nexory_ui_shared::format::one_decimal;
use nexory_ui_shared::i18n::{self, Language};
use nexory_ui_shared::{
    AppShellState, EventBridge, EventReceiver, NexoryService, Refresh, Route, ShellState,
    apply_graphite_theme, service, shell_state, t, t_with, toast, ts,
};
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::overlays::{monitor_picker, snip};
use crate::tray::{TrayCommand, TrayHandle};

actions!(nexory, [FocusSearch, CloseOrBack]);

const KEY_CONTEXT: &str = "NexoryShell";
const LOGO: &[u8] = include_bytes!("../../../assets/icons/nexory.webp");

// Fixed chrome sizes do not follow rem zoom, matching native window chrome.
const SIDEBAR_WIDTH: f32 = 48.;
const TITLEBAR_HEIGHT: f32 = 39.;
const CAPTURE_BAR_HEIGHT: f32 = 43.;
const MIN_WINDOW_WIDTH: f32 = 580.;
const MIN_WINDOW_HEIGHT: f32 = 450.;
const DEFAULT_WINDOW_WIDTH: f32 = 1120.;
const DEFAULT_WINDOW_HEIGHT: f32 = 730.;

/// Computes a comfortable initial library window size for the active display's work area.
fn initial_library_size(visible: Option<(f32, f32)>) -> (f32, f32) {
    let Some((avail_w, avail_h)) = visible else {
        return (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT);
    };
    if avail_w <= 0. || avail_h <= 0. {
        return (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT);
    }
    let min_w = MIN_WINDOW_WIDTH.min(avail_w);
    let min_h = MIN_WINDOW_HEIGHT.min(avail_h);
    let max_w = (avail_w - 48.).max(min_w);
    let max_h = (avail_h - 48.).max(min_h);
    let width = (avail_w * 0.76)
        .clamp(960., 1440.)
        .clamp(min_w, max_w)
        .round();
    let height = (avail_h * 0.80)
        .clamp(620., 900.)
        .clamp(min_h, max_h)
        .round();
    (width, height)
}

gpui_kit::assets::icon_assets!(
    ShellIcons,
    [
        Film,
        Images,
        Camera,
        Scissors,
        CircleDot,
        Activity,
        CircleQuestionMark
    ]
);

/// The default component icons plus the shell's and the library pages' own.
struct ShellAssets;

impl AssetSource for ShellAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ShellIcons.load(path)? {
            return Ok(Some(bytes));
        }
        if let Some(bytes) = PlayerIcons.load(path)? {
            return Ok(Some(bytes));
        }
        if let Some(bytes) = SettingsIcons.load(path)? {
            return Ok(Some(bytes));
        }
        match LibraryIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut paths = ShellIcons.list(path)?;
        paths.extend(LibraryIcons.list(path)?);
        paths.extend(PlayerIcons.list(path)?);
        paths.extend(SettingsIcons.list(path)?);
        paths.extend(gpui_kit::assets::Assets.list(path)?);
        Ok(paths)
    }
}

/// Requests that reach the foreground from the tray thread, the reopen relay and shutdown.
#[derive(Debug)]
enum ShellCommand {
    OpenLibrary,
    Quit,
    /// The service finished shutting down.
    Exit,
}

/// The library window, while it is open.
#[derive(Default)]
struct LibraryWindow(Option<AnyWindowHandle>);

impl Global for LibraryWindow {}

struct Tray(TrayHandle);

impl Global for Tray {}

struct Commands(mpsc::UnboundedSender<ShellCommand>);

impl Global for Commands {}

pub fn run(open: bool) -> Result<()> {
    let Some(_instance) = crate::SingleInstance::acquire(open)? else {
        return Ok(());
    };
    let (bridge, events) = EventBridge::new();
    let service = AppService::start(Arc::new(bridge))?;
    let (commands, receiver) = mpsc::unbounded();
    let tray = {
        let service = service.clone();
        let commands = commands.clone();
        TrayHandle::start(move |command| match command {
            TrayCommand::OpenLibrary => {
                let _ = commands.unbounded_send(ShellCommand::OpenLibrary);
            }
            TrayCommand::Action(id) => service.on_tray_action(id),
            TrayCommand::Quit => {
                let _ = commands.unbounded_send(ShellCommand::Quit);
            }
        })?
    };
    gpui_kit::application()
        .with_assets(ShellAssets)
        // The tray keeps the app alive with no window open, until Quit.
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| start(cx, service, tray, events, commands, receiver, open));
    native::shutdown();
    Ok(())
}

fn start(
    cx: &mut App,
    service: Arc<AppService>,
    tray: TrayHandle,
    mut events: EventReceiver,
    commands: mpsc::UnboundedSender<ShellCommand>,
    mut receiver: mpsc::UnboundedReceiver<ShellCommand>,
    open: bool,
) {
    gpui_kit::init(cx);
    apply_graphite_theme(cx);
    nexory_ui_player::init(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-f", FocusSearch, Some(KEY_CONTEXT)),
        KeyBinding::new("escape", CloseOrBack, Some(KEY_CONTEXT)),
    ]);
    let mut language = Language::new(nexory_service::read_language_packs().unwrap_or_default());
    language.apply(&service.settings().language, &i18n::system_locales());
    cx.set_global(language);
    let state = cx.new(|_| AppShellState {
        capture: Some(service.status()),
        update: service.build_info().update,
        ..AppShellState::default()
    });
    cx.set_global(ShellState(state));
    cx.set_global(NexoryService(service));
    cx.set_global(Tray(tray));
    cx.set_global(LibraryWindow::default());
    let reopen = commands.clone();
    cx.set_global(Commands(commands));
    // A second launch posts to this relay on the main thread; the click handler cannot reach
    // `App`, so it queues the request.
    if let Err(error) = native::setup(move || {
        let _ = reopen.unbounded_send(ShellCommand::OpenLibrary);
    }) {
        eprintln!("Reopen relay: {error}");
    }
    cx.on_window_closed(on_window_closed).detach();
    cx.spawn(async move |cx| {
        while let Some(event) = events.next().await {
            cx.update(|cx| handle_event(event, cx));
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        while let Some(command) = receiver.next().await {
            cx.update(|cx| handle_command(command, cx));
        }
    })
    .detach();
    if open {
        open_library(cx);
    } else {
        // Trim transient startup allocations (language/catalog/update init) once settled in tray.
        cx.spawn(async move |cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            cx.update(trim_idle);
        })
        .detach();
    }
}

fn handle_command(command: ShellCommand, cx: &mut App) {
    match command {
        ShellCommand::OpenLibrary => open_library(cx),
        ShellCommand::Quit => {
            let commands = cx.global::<Commands>().0.clone();
            service(cx).shutdown(move || {
                let _ = commands.unbounded_send(ShellCommand::Exit);
            });
        }
        ShellCommand::Exit => {
            for window in cx.windows() {
                let _ = window.update(cx, |_, window, _| window.remove_window());
            }
            // Dropping the tray removes its icon before the process exits.
            drop(cx.remove_global::<Tray>());
            cx.quit();
        }
    }
}

fn handle_event(event: AppEvent, cx: &mut App) {
    let service = service(cx);
    let tooltip = match &event {
        AppEvent::Status(message) => Some(message.as_str()),
        AppEvent::CaptureStatus(status) => Some(status.message.as_str()),
        _ => None,
    };
    if let Some(message) = tooltip {
        cx.global::<Tray>()
            .0
            .set_tooltip(&format!("Nexory Clipping · {message}"));
    }
    let library_open = cx.global::<LibraryWindow>().0.is_some();
    match event {
        AppEvent::OpenLibrary => open_library(cx),
        AppEvent::TrimMemory => trim_idle(cx),
        AppEvent::Notify(notification) => notify(notification, service, cx),
        AppEvent::OpenSnipOverlay {
            left,
            top,
            width,
            height,
        } => snip::open(left, top, width, height, cx),
        AppEvent::CloseSnipOverlay => snip::close(cx),
        AppEvent::ChooseRecordingMonitor(monitors) => monitor_picker::open(monitors, cx),
        AppEvent::RecordingStarted => monitor_picker::close(cx),
        // Status lines become window notifications only while the window can show them.
        AppEvent::Status(_) if !library_open => {}
        event => {
            let refresh = shell_state(cx).update(cx, |state, cx| {
                let refresh = state.apply(&event);
                if library_open && refresh != Refresh::None {
                    cx.notify();
                }
                refresh
            });
            if refresh == Refresh::Disk && library_open {
                refresh_disk(cx);
            }
        }
    }
}

fn notify(notification: Notification, service: Arc<AppService>, cx: &mut App) {
    let preview = notification.preview.clone();
    // Decode off the main thread; the popup itself must be created on it.
    let decode =
        cx.background_spawn(async move { preview.and_then(|path| image::open(path).ok()) });
    cx.spawn(async move |_| {
        let preview = decode.await;
        if notification.sound {
            native::play_chime();
        }
        if !notification.popup {
            return;
        }
        let open = notification.open.map(|target| {
            Box::new(move || service.on_notification_clicked(target)) as Box<dyn FnOnce()>
        });
        if let Err(error) = native::notify(
            &notification.title,
            &notification.detail,
            preview.as_ref(),
            open,
        ) {
            eprintln!("Capture notification: {error}");
        }
    })
    .detach();
}

fn trim_idle(cx: &mut App) {
    // Capture runs in an isolated `--capture-worker` process, so trimming the parent GPUI
    // process whenever no UI windows are open never interferes with active game capture.
    if cx.windows().is_empty() {
        // Media Foundation and the GPU stack can leave unused pages resident.
        // SAFETY: trims this process's own working set.
        unsafe {
            let _ = K32EmptyWorkingSet(GetCurrentProcess());
        }
    }
}

fn refresh_disk(cx: &mut App) {
    let service = service(cx);
    let state = shell_state(cx);
    let task =
        cx.background_spawn(async move { service.logged(Issue::Storage, || service.disk_space()) });
    cx.spawn(async move |cx| {
        if let Ok(disk) = task.await {
            cx.update(|cx| {
                state.update(cx, |state, cx| {
                    state.disk = Some(disk);
                    cx.notify();
                })
            });
        }
    })
    .detach();
}

/// Opens the library window, or focuses it if it is already open.
fn open_library(cx: &mut App) {
    let service = service(cx);
    if let Some(window) = cx.global::<LibraryWindow>().0
        && window
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        show_pending(&service, cx);
        return;
    }
    let opening = service.lock_library_window();
    service.on_library_opened();
    // Apply any pending notification route before constructing ShellView so LibraryView defers
    // its grid query when opening directly into Player or Storage.
    show_pending(&service, cx);
    let display = cx.primary_display();
    let visible = display.as_ref().map(|display| {
        let bounds = display.visible_bounds();
        (f32::from(bounds.size.width), f32::from(bounds.size.height))
    });
    let (width, height) = initial_library_size(visible);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            display.map(|display| display.id()),
            size(px(width), px(height)),
            cx,
        ))),
        window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
        ..TitleBar::window_options()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| ShellView::new(window, cx))
    }) {
        Ok((window, _)) => cx.global_mut::<LibraryWindow>().0 = Some(window),
        Err(error) => {
            drop(opening);
            service.publish_status(format!("Library window · {error}"));
            service.on_library_closed();
            return;
        }
    }
    drop(opening);
    refresh_disk(cx);
    cx.background_spawn(async move { service.request_borderless_once() })
        .detach();
}

/// Shows what a notification click asked for.
fn show_pending(service: &AppService, cx: &mut App) {
    let route = if let Some(bytes) = service.take_storage_cleanup() {
        Route::Storage {
            blocked_bytes: Some(bytes),
        }
    } else if let Some(path) = service.take_saved_media() {
        Route::Player {
            file: path.display().to_string(),
            open_trim: false,
        }
    } else {
        return;
    };
    shell_state(cx).update(cx, |state, cx| {
        state.route = route;
        cx.notify();
    });
}

fn on_window_closed(cx: &mut App, id: WindowId) {
    if cx
        .global::<LibraryWindow>()
        .0
        .is_some_and(|window| window.window_id() == id)
    {
        cx.global_mut::<LibraryWindow>().0 = None;
        service(cx).on_library_closed();
    }
    if cx.windows().is_empty() {
        // GPUI destroys the Win32 HWND and D3D11 swapchain asynchronously after drop; schedule a
        // follow-up working-set trim once teardown settles (covers library, snip, and picker).
        cx.spawn(async move |cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            cx.update(trim_idle);
        })
        .detach();
    }
}

fn perform(action: &str, window: &mut Window, cx: &mut App) {
    if let Err(error) = service(cx).perform(action) {
        window.push_notification(toast(error.to_string()), cx);
    }
}

/// The sidebar disk gauge: configured storage limit usage, or drive free space.
#[derive(Debug, PartialEq)]
struct DiskGauge {
    /// Fraction of the arc to fill, `0..=1`.
    fill: f32,
    level: DiskLevel,
    /// `Some((used, max))` GB with a storage limit, else `None`.
    limit: Option<(String, String)>,
    free_gb: String,
    compact_value: String,
    compact_unit: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiskLevel {
    Normal,
    Caution,
    Critical,
}

fn compact_free(free_gb: f64) -> (String, &'static str) {
    if free_gb >= 1000. {
        (one_decimal(free_gb / 1000.), "TB")
    } else if free_gb >= 10. {
        (format!("{:.0}", free_gb.round()), "GB")
    } else {
        (one_decimal(free_gb), "GB")
    }
}

fn compact_limit(used_gb: f64, max_gb: u32) -> (String, &'static str) {
    let used = if used_gb >= 10. || max_gb >= 100 {
        format!("{:.0}", used_gb.round())
    } else {
        one_decimal(used_gb)
    };
    let text = format!("{used}/{max_gb}");
    if text.len() <= 5 {
        (text, "GB")
    } else {
        let pct = ((used_gb / f64::from(max_gb)) * 100.).clamp(0., 100.);
        (format!("{pct:.0}%"), "LIM")
    }
}

impl DiskGauge {
    fn new(disk: &DiskSpace) -> Self {
        let free_gb = disk.free as f64 / 1e9;
        let free_ratio = if disk.total > 0 {
            (disk.free as f64 / disk.total as f64).clamp(0., 1.)
        } else {
            0.
        };
        match disk.storage_limit_gb.filter(|max| *max > 0) {
            Some(max) => {
                let used = disk.storage_used as f64 / 1e9;
                let ratio = (used / f64::from(max)).min(1.);
                let level = match ratio {
                    1.0.. => DiskLevel::Critical,
                    0.85.. => DiskLevel::Caution,
                    _ => DiskLevel::Normal,
                };
                let (compact_value, compact_unit) = compact_limit(used, max);
                Self {
                    fill: ratio as f32,
                    level,
                    limit: Some((one_decimal(used), max.to_string())),
                    free_gb: one_decimal(free_gb),
                    compact_value,
                    compact_unit,
                }
            }
            None => {
                let (compact_value, compact_unit) = compact_free(free_gb);
                Self {
                    fill: if disk.total > 0 {
                        (1. - free_ratio) as f32
                    } else {
                        0.
                    },
                    level: match free_gb {
                        ..50. => DiskLevel::Critical,
                        ..100. => DiskLevel::Caution,
                        _ => DiskLevel::Normal,
                    },
                    limit: None,
                    free_gb: one_decimal(free_gb),
                    compact_value,
                    compact_unit,
                }
            }
        }
    }

    fn color(&self, cx: &App) -> Hsla {
        match self.level {
            DiskLevel::Normal => cx.theme().muted_foreground,
            DiskLevel::Caution => cx.theme().warning,
            DiskLevel::Critical => cx.theme().danger,
        }
    }

    fn usage(&self, cx: &App) -> String {
        match &self.limit {
            Some((used, max)) => t_with(cx, "storage_used_of", &[("used", used), ("max", max)]),
            None => t_with(cx, "disk_space_left", &[("space", &self.free_gb)]),
        }
    }
}

/// The library window: icon rail, title bar, page and capture bar.
///
/// Secondary pages (`storage`, `player`, `settings`, `diagnostics`) are created lazily on visit
/// and dropped when navigating away so only the active view holds UI state and GPU textures.
struct ShellView {
    search: Entity<InputState>,
    library: Entity<LibraryView>,
    storage: Option<Entity<StorageView>>,
    player: Option<(Entity<PlayerView>, Subscription)>,
    settings: Option<Entity<SettingsView>>,
    diagnostics: Option<Entity<DiagnosticsView>>,
    focus: FocusHandle,
    logo: Arc<Image>,
    version_label: SharedString,
    last_upload_state: (bool, bool),
    _subscriptions: Vec<Subscription>,
}

impl ShellView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = t(cx, "search_clips");
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let state = shell_state(cx);
        let library = cx.new(|cx| LibraryView::new(window, cx));
        let version_label = SharedString::from(format!("V{}", service(cx).build_info().version));
        let initial_upload_state = {
            let lib = library.read(cx);
            (lib.is_uploading(), lib.is_upload_cancelling())
        };
        let subscriptions = vec![
            // The capture bar only depends on upload state; ignore thumbnail/scroll notifications.
            cx.observe(&library, |this, library, cx| {
                let lib = library.read(cx);
                let next = (lib.is_uploading(), lib.is_upload_cancelling());
                if next != this.last_upload_state {
                    this.last_upload_state = next;
                    cx.notify();
                }
            }),
            cx.subscribe_in(&search, window, |_, input, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let query = input.read(cx).value().to_string();
                    shell_state(cx).update(cx, |state, cx| {
                        state.query = query;
                        cx.notify();
                    });
                }
            }),
            cx.observe_in(&state, window, |this, state, window, cx| {
                let toasts: Vec<_> = state.update(cx, |state, _| state.toasts.drain(..).collect());
                for message in toasts {
                    window.push_notification(toast(message), cx);
                }
                // A page can clear the search, as "Clear filters" does.
                let query = state.read(cx).query.clone();
                if this.search.read(cx).value() != query {
                    this.search
                        .update(cx, |search, cx| search.set_value(query, window, cx));
                }
                this.sync_route(window, cx);
                cx.notify();
            }),
        ];
        // Status lines from before the window opened are stale.
        state.update(cx, |state, _| state.toasts.clear());
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut shell = Self {
            search,
            library,
            storage: None,
            player: None,
            settings: None,
            diagnostics: None,
            focus,
            logo: Arc::new(Image::from_bytes(ImageFormat::Webp, LOGO.to_vec())),
            version_label,
            last_upload_state: initial_upload_state,
            _subscriptions: subscriptions,
        };
        // The route can already name a clip or storage view when the window reopens.
        shell.sync_route(window, cx);
        shell
    }

    /// Creates the active secondary page on demand, releases inactive ones, and remembers the
    /// active library tab.
    fn sync_route(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = shell_state(cx);
        let route = state.read(cx).route.clone();

        if let Route::Settings { focus_storage } = route {
            let settings = self
                .settings
                .get_or_insert_with(|| cx.new(|cx| SettingsView::new(window, cx)));
            settings.update(cx, |settings, cx| {
                settings.set_visible(true, focus_storage, window, cx)
            });
        } else if let Some(settings) = self.settings.take() {
            settings.update(cx, |settings, cx| {
                settings.set_visible(false, false, window, cx)
            });
        }

        if matches!(route, Route::Storage { .. }) {
            self.storage
                .get_or_insert_with(|| cx.new(|cx| StorageView::new(window, cx)));
        } else if let Some(storage) = self.storage.take() {
            storage.update(cx, |storage, cx| storage.release_thumbnails(window, cx));
        }

        if route == Route::Diagnostics {
            self.diagnostics
                .get_or_insert_with(|| cx.new(|cx| DiagnosticsView::new(window, cx)));
        } else {
            self.diagnostics = None;
        }

        if !matches!(route, Route::Clips | Route::Screenshots) {
            self.library
                .update(cx, |library, cx| library.release_thumbnails(window, cx));
        }

        match route {
            // Pages can set the route directly, so the tab is remembered here too.
            Route::Clips | Route::Screenshots if state.read(cx).library_tab != route => {
                state.update(cx, |state, _| state.library_tab = route);
            }
            Route::Player { file, open_trim } => {
                let (player, _) =
                    self.player.get_or_insert_with(|| {
                        let player = cx.new(|cx| PlayerView::new(window, cx));
                        let sub = cx.subscribe_in(&player, window, |this, _, event, window, cx| {
                            match event {
                                PlayerEvent::Close => this.leave_player(window, cx),
                            }
                        });
                        (player, sub)
                    });
                if player.read(cx).route_file() != Some(file.as_str()) {
                    player.update(cx, |player, cx| player.open(file, open_trim, window, cx));
                }
                return;
            }
            _ => {}
        }

        if let Some((player, _)) = self.player.take() {
            // Leaving the player stops its audio, decoder and GPU frames at once.
            player.update(cx, |player, cx| player.close(window, cx));
            if window.is_fullscreen() {
                window.toggle_fullscreen();
            }
            self.focus.focus(window, cx);
        }
    }

    /// Returns from the player to the library tab it was opened from.
    fn leave_player(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab = shell_state(cx).read(cx).library_tab.clone();
        self.set_route(tab, window, cx);
    }

    fn set_route(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        let current = shell_state(cx).read(cx).route.clone();
        if matches!(current, Route::Settings { .. })
            && !matches!(route, Route::Settings { .. })
            && self
                .settings
                .as_ref()
                .is_some_and(|settings| settings.read(cx).is_dirty(cx))
        {
            self.confirm_leave_settings(route, window, cx);
            return;
        }
        self.apply_route(route, window, cx);
    }

    /// Asks what to do with unsaved settings before showing `route`.
    fn confirm_leave_settings(
        &mut self,
        route: Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(settings) = self.settings.as_ref().map(Entity::downgrade) else {
            self.apply_route(route, window, cx);
            return;
        };
        let shell = cx.entity().downgrade();
        let (title, help, stay, discard, save) = (
            t(cx, "unsaved_settings"),
            t(cx, "unsaved_settings_help"),
            t(cx, "stay"),
            t(cx, "discard_changes"),
            t(cx, "save"),
        );
        window.open_dialog(cx, move |dialog, _, _| {
            let leave = {
                let (shell, route) = (shell.clone(), route.clone());
                move |window: &mut Window, cx: &mut App| {
                    let _ =
                        shell.update(cx, |shell, cx| shell.apply_route(route.clone(), window, cx));
                }
            };
            let discard_leave = {
                let (settings, leave) = (settings.clone(), leave.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    window.close_dialog(cx);
                    let _ = settings.update(cx, |settings, cx| settings.discard(window, cx));
                    leave(window, cx);
                }
            };
            let save_leave = {
                let (settings, leave) = (settings.clone(), leave.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    window.close_dialog(cx);
                    let leave = leave.clone();
                    let _ = settings.update(cx, |settings, cx| {
                        settings.save(window, cx, move |saved, window, cx| {
                            if saved {
                                leave(window, cx);
                            }
                        })
                    });
                }
            };
            dialog.title(title.clone()).child(help.clone()).footer(
                DialogFooter::new()
                    .child(
                        Button::new("unsaved-stay")
                            .outline()
                            .label(stay.clone())
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("unsaved-discard")
                            .danger()
                            .label(discard.clone())
                            .on_click(discard_leave),
                    )
                    .child(
                        Button::new("unsaved-save")
                            .primary()
                            .label(save.clone())
                            .on_click(save_leave),
                    ),
            )
        });
    }

    fn apply_route(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        let current = shell_state(cx).read(cx).route.clone();
        if matches!(current, Route::Player { .. })
            && current != route
            && self
                .player
                .as_ref()
                .is_some_and(|(player, _)| !player.read(cx).can_close())
        {
            // An export or delete is still using the file.
            return;
        }
        let placeholder = match route {
            Route::Screenshots => Some("search_screenshots"),
            Route::Clips => Some("search_clips"),
            _ => None,
        };
        if let Some(key) = placeholder {
            let text = t(cx, key);
            self.search
                .update(cx, |search, cx| search.set_placeholder(text, window, cx));
        }
        shell_state(cx).update(cx, |state, cx| {
            state.navigate(route);
            cx.notify();
        });
        if matches!(
            shell_state(cx).read(cx).route,
            Route::Storage { .. } | Route::Settings { .. }
        ) {
            refresh_disk(cx);
        }
    }

    fn focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        if shell_state(cx).read(cx).route.searchable() {
            self.search
                .update(cx, |search, cx| search.focus(window, cx));
        }
    }

    fn close_or_back(&mut self, _: &CloseOrBack, window: &mut Window, cx: &mut Context<Self>) {
        if window.is_fullscreen() {
            window.toggle_fullscreen();
            return;
        }
        if self
            .library
            .update(cx, |library, cx| library.clear_marked(window, cx))
        {
            return;
        }
        if let Some(route) = shell_state(cx).read(cx).back_route() {
            self.set_route(route, window, cx);
        }
    }

    fn open_guide(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        open_guide_dialog(window, cx);
    }

    fn render_sidebar(
        &self,
        route: &Route,
        gauge: Option<&DiskGauge>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let library_tab = shell_state(cx).read(cx).library_tab.clone();
        let theme = cx.theme();
        let nav = |id: &'static str, icon: Icon, label: SharedString, active: bool| {
            Button::new(id)
                .ghost()
                .icon(icon)
                .size_9()
                .tooltip(label)
                .selected(active)
        };
        v_flex()
            .id("sidebar")
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .items_center()
            .py_2()
            .gap_1()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                div()
                    .size_8()
                    .mb_2()
                    .rounded(theme.radius)
                    .overflow_hidden()
                    .child(img(self.logo.clone()).size_full()),
            )
            .child(
                nav(
                    "nav-clips",
                    Icon::new(gpui_kit::assets::IconName::Film),
                    ts(cx, "clips"),
                    *route == Route::Clips
                        || (matches!(route, Route::Player { .. }) && library_tab == Route::Clips),
                )
                .on_click(
                    cx.listener(|this, _, window, cx| this.set_route(Route::Clips, window, cx)),
                ),
            )
            .child(
                nav(
                    "nav-screenshots",
                    Icon::new(gpui_kit::assets::IconName::Images),
                    ts(cx, "screenshots"),
                    *route == Route::Screenshots
                        || (matches!(route, Route::Player { .. })
                            && library_tab == Route::Screenshots),
                )
                .on_click(
                    cx.listener(|this, _, window, cx| {
                        this.set_route(Route::Screenshots, window, cx)
                    }),
                ),
            )
            .child(div().flex_1())
            .when_some(gauge, |sidebar, gauge| {
                let tooltip = t_with(cx, "storage_manage_open", &[("usage", &gauge.usage(cx))]);
                let color = gauge.color(cx);
                let value = gauge.compact_value.clone();
                let unit = gauge.compact_unit;
                sidebar.child(
                    Button::new("nav-storage")
                        .ghost()
                        .compact()
                        .px_0()
                        .py_1()
                        .w_10()
                        .h(px(44.))
                        .tooltip(tooltip)
                        .selected(matches!(route, Route::Storage { .. }))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_route(
                                Route::Storage {
                                    blocked_bytes: None,
                                },
                                window,
                                cx,
                            )
                        }))
                        .child(
                            v_flex()
                                .w_full()
                                .items_center()
                                .justify_center()
                                .gap_1()
                                .child(
                                    div()
                                        .w(px(28.))
                                        .h(px(3.))
                                        .rounded_full()
                                        .overflow_hidden()
                                        .bg(cx.theme().border)
                                        .child(
                                            div()
                                                .h_full()
                                                .rounded_full()
                                                .bg(color)
                                                .w(gpui_kit::relative(gauge.fill)),
                                        ),
                                )
                                .child(
                                    v_flex()
                                        .items_center()
                                        .gap_0()
                                        .child(
                                            div()
                                                .text_size(px(10.))
                                                .line_height(px(11.))
                                                .child(value),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(9.))
                                                .line_height(px(10.))
                                                .text_color(cx.theme().muted_foreground)
                                                .child(unit),
                                        ),
                                ),
                        ),
                )
            })
            .child(
                nav(
                    "nav-guide",
                    Icon::new(gpui_kit::assets::IconName::CircleQuestionMark),
                    ts(cx, "replay_guide"),
                    false,
                )
                .on_click(cx.listener(Self::open_guide)),
            )
            .child(
                nav(
                    "nav-diagnostics",
                    Icon::new(gpui_kit::assets::IconName::Activity),
                    ts(cx, "diagnostics"),
                    *route == Route::Diagnostics,
                )
                .on_click(
                    cx.listener(|this, _, window, cx| {
                        this.set_route(Route::Diagnostics, window, cx)
                    }),
                ),
            )
            .child(
                nav(
                    "nav-settings",
                    Icon::new(IconName::Settings),
                    ts(cx, "settings"),
                    matches!(route, Route::Settings { .. }),
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.set_route(
                        Route::Settings {
                            focus_storage: false,
                        },
                        window,
                        cx,
                    )
                })),
            )
    }

    fn render_titlebar(
        &self,
        route: &Route,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let control = |id: &'static str, icon: IconName, label: String| {
            Button::new(id)
                .ghost()
                .icon(icon)
                .h_full()
                .w_10()
                .tooltip(label)
        };
        h_flex()
            .h(px(TITLEBAR_HEIGHT))
            .flex_none()
            .gap_3()
            .bg(theme.title_bar)
            .border_b_1()
            .border_color(theme.title_bar_border)
            .child(
                div()
                    .id("titlebar-drag")
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            )
            .when(route.searchable(), |bar| {
                let search_width =
                    (f32::from(window.viewport_size().width) - 340.).clamp(140., 256.);
                bar.child(
                    div().w(px(search_width)).child(
                        Input::new(&self.search)
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).small()),
                    ),
                )
            })
            .child(
                h_flex()
                    .h_full()
                    .child(
                        control(
                            "window-minimize",
                            IconName::WindowMinimize,
                            t(cx, "minimize_to_tray"),
                        )
                        .on_click(|_, window, _| window.remove_window()),
                    )
                    .child(
                        control(
                            "window-maximize",
                            if window.is_maximized() {
                                IconName::WindowRestore
                            } else {
                                IconName::WindowMaximize
                            },
                            t(cx, "maximize_or_restore"),
                        )
                        .on_click(|_, window, _| window.zoom_window()),
                    )
                    .child(
                        control(
                            "window-close",
                            IconName::WindowClose,
                            t(cx, "close_library"),
                        )
                        .on_click(|_, window, _| window.remove_window()),
                    ),
            )
    }

    fn render_capture_bar(
        &self,
        update: Option<&updates::Status>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let config = service(cx).capture_bar_config();
        let library = self.library.read(cx);
        let upload = library
            .is_uploading()
            .then(|| library.is_upload_cancelling());
        let theme = cx.theme();
        let action = |id: &'static str, icon: Icon, label: SharedString| {
            Button::new(id).ghost().small().icon(icon).tooltip(label)
        };
        let dot = |color: Hsla| div().size_1p5().rounded_full().bg(color);
        let update_status: Option<AnyElement> = match update.filter(|_| config.check_for_updates) {
            Some(updates::Status::UpToDate) => Some(
                h_flex()
                    .gap_1p5()
                    .text_color(theme.muted_foreground)
                    .child(dot(theme.success))
                    .child(ts(cx, "up_to_date"))
                    .into_any_element(),
            ),
            Some(updates::Status::Available { .. }) => Some(
                Button::new("update-available")
                    .ghost()
                    .xsmall()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(dot(theme.warning))
                            .child(ts(cx, "new_version_available")),
                    )
                    .on_click(|_, window, cx| {
                        if let Err(error) = service(cx).open_update_release() {
                            window.push_notification(toast(error.to_string()), cx);
                        }
                    })
                    .into_any_element(),
            ),
            None => None,
        };
        h_flex()
            .h(px(CAPTURE_BAR_HEIGHT))
            .flex_none()
            .px_2()
            .gap_0p5()
            .bg(theme.status_bar)
            .border_t_1()
            .border_color(theme.status_bar_border)
            .when_some(upload, |bar, cancelling| {
                bar.child(
                    Button::new("upload-cancel")
                        .small()
                        .mr_1()
                        .label(ts(
                            cx,
                            if cancelling {
                                "upload_cancel_pending"
                            } else {
                                "upload_cancel"
                            },
                        ))
                        .disabled(cancelling)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.library
                                .update(cx, |library, cx| library.cancel_upload(cx))
                        })),
                )
            })
            .child(
                action(
                    "capture-clip",
                    Icon::new(gpui_kit::assets::IconName::Film),
                    ts(cx, "save_replay"),
                )
                .on_click(|_, window, cx| perform("clip", window, cx)),
            )
            .when(config.screenshots_enabled, |bar| {
                bar.child(
                    action(
                        "capture-screenshot",
                        Icon::new(gpui_kit::assets::IconName::Camera),
                        ts(cx, "screenshot"),
                    )
                    .on_click(|_, window, cx| perform("screenshot", window, cx)),
                )
            })
            .when(config.snipping_enabled, |bar| {
                bar.child(
                    action(
                        "capture-snip",
                        Icon::new(gpui_kit::assets::IconName::Scissors),
                        ts(cx, "snip"),
                    )
                    .on_click(|_, window, cx| perform("snip", window, cx)),
                )
            })
            .when(config.recording_enabled, |bar| {
                bar.child(
                    action(
                        "capture-record",
                        Icon::new(gpui_kit::assets::IconName::CircleDot),
                        ts(cx, "start_stop_recording"),
                    )
                    .on_click(|_, window, cx| perform("record", window, cx)),
                )
            })
            .child(
                h_flex()
                    .ml_auto()
                    .gap_3()
                    .text_xs()
                    .children(update_status)
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(self.version_label.clone()),
                    ),
            )
    }

    fn render_page(&self, route: &Route) -> AnyElement {
        match route {
            Route::Clips | Route::Screenshots => self.library.clone().into_any_element(),
            Route::Storage { .. } => self
                .storage
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            Route::Diagnostics => self
                .diagnostics
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            Route::Settings { .. } => self
                .settings
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            Route::Player { .. } => self
                .player
                .as_ref()
                .map(|(player, _)| player.clone().into_any_element())
                .unwrap_or_else(|| div().into_any_element()),
        }
    }
}

impl Render for ShellView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = shell_state(cx).read(cx);
        let gauge = state.disk.as_ref().map(DiskGauge::new);
        let update = state.update.clone();
        let route = state.route.clone();
        let theme = cx.theme();
        let player_fullscreen = window.is_fullscreen() && matches!(route, Route::Player { .. });
        h_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::focus_search))
            .on_action(cx.listener(Self::close_or_back))
            .map(|shell| {
                if player_fullscreen {
                    shell.child(
                        div()
                            .flex_1()
                            .size_full()
                            .min_h_0()
                            .min_w_0()
                            .overflow_hidden()
                            .child(self.render_page(&route)),
                    )
                } else {
                    shell
                        .child(self.render_sidebar(&route, gauge.as_ref(), cx))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .child(self.render_titlebar(&route, window, cx))
                                .child(
                                    div()
                                        .flex_1()
                                        .w_full()
                                        .min_h_0()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .child(self.render_page(&route)),
                                )
                                .child(self.render_capture_bar(update.as_ref(), cx)),
                        )
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(free: u64, total: u64, used: u64, limit: Option<u32>) -> DiskSpace {
        DiskSpace {
            path: "C:\\".into(),
            free,
            total,
            storage_used: used,
            storage_limit_gb: limit,
            spool: None,
            spool_free: None,
        }
    }

    #[test]
    fn the_gauge_shows_free_space_without_a_limit() {
        let gauge = DiskGauge::new(&disk(40_000_000_000, 200_000_000_000, 0, None));
        assert_eq!(gauge.level, DiskLevel::Critical);
        assert_eq!(gauge.free_gb, "40");
        assert!((gauge.fill - 0.8).abs() < 1e-6);
        assert_eq!(gauge.limit, None);
        let roomy = DiskGauge::new(&disk(75_500_000_000, 0, 0, None));
        assert_eq!((roomy.level, roomy.fill), (DiskLevel::Caution, 0.));
    }

    #[test]
    fn the_gauge_tracks_the_storage_limit() {
        let gauge = DiskGauge::new(&disk(
            500_000_000_000,
            1_000_000_000_000,
            9_000_000_000,
            Some(10),
        ));
        assert_eq!(gauge.level, DiskLevel::Caution);
        assert_eq!(gauge.limit, Some(("9".into(), "10".into())));
        let full = DiskGauge::new(&disk(0, 1, 12_000_000_000, Some(10)));
        assert_eq!((full.level, full.fill), (DiskLevel::Critical, 1.));
    }

    #[test]
    fn the_gauge_formats_compact_labels_for_the_sidebar_rail() {
        assert_eq!(compact_free(8.4), ("8.4".into(), "GB"));
        assert_eq!(compact_free(165.4), ("165".into(), "GB"));
        assert_eq!(compact_free(1_450.0), ("1.5".into(), "TB"));
        assert_eq!(compact_limit(8.5, 50), ("17%".into(), "LIM"));
        assert_eq!(compact_limit(9.0, 10), ("9/10".into(), "GB"));
        assert_eq!(compact_limit(42.4, 50), ("42/50".into(), "GB"));
        assert_eq!(compact_limit(125.0, 250), ("50%".into(), "LIM"));
    }

    #[test]
    fn initial_library_size_adapts_to_display_work_area() {
        assert_eq!(
            initial_library_size(None),
            (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
        );
        let (w720, h720) = initial_library_size(Some((1280., 672.)));
        assert!((960. ..=1280. - 48.).contains(&w720));
        assert!((620. ..=672. - 48.).contains(&h720));

        let (w1080, h1080) = initial_library_size(Some((1920., 1032.)));
        assert!((1200. ..=1440.).contains(&w1080));
        assert!((750. ..=900.).contains(&h1080));

        let (w4k, h4k) = initial_library_size(Some((3840., 2112.)));
        assert_eq!((w4k, h4k), (1440., 900.));

        let (wtiny, htiny) = initial_library_size(Some((800., 552.)));
        assert!(wtiny <= 800. - 48. && htiny <= 552. - 48.);
    }
}
