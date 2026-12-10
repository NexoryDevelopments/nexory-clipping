//! The bridge between [`AppService`] and GPUI: the service global, the event channel that wakes
//! the foreground executor, and the shell state the window renders.

use std::collections::VecDeque;
use std::sync::Arc;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::{App, Entity, Global};
use nexory_core::Kind;
use nexory_service::events::{CaptureStatus, ImportProgress};
use nexory_service::{AppEvent, AppService, DiskSpace, EventSink, updates};

/// The application service, as a GPUI global.
pub struct NexoryService(pub Arc<AppService>);

impl Global for NexoryService {}

/// Clones the global [`AppService`] handle.
pub fn service(cx: &App) -> Arc<AppService> {
    cx.global::<NexoryService>().0.clone()
}

/// Clones the global [`AppShellState`] entity handle.
pub fn shell_state(cx: &App) -> Entity<AppShellState> {
    cx.global::<ShellState>().0.clone()
}

/// Forwards service events to the GPUI foreground. Sending wakes the awaiting task directly, so
/// nothing polls.
pub struct EventBridge(mpsc::UnboundedSender<AppEvent>);

/// The receiving end of an [`EventBridge`].
pub struct EventReceiver(mpsc::UnboundedReceiver<AppEvent>);

impl EventBridge {
    pub fn new() -> (Self, EventReceiver) {
        let (sender, receiver) = mpsc::unbounded();
        (Self(sender), EventReceiver(receiver))
    }
}

impl EventReceiver {
    /// The next event, or `None` once every bridge is dropped.
    pub async fn next(&mut self) -> Option<AppEvent> {
        self.0.next().await
    }
}

impl EventSink for EventBridge {
    fn emit(&self, event: AppEvent) {
        let _ = self.0.unbounded_send(event);
    }
}

/// A library window page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Clips,
    Screenshots,
    Storage { blocked_bytes: Option<u64> },
    Diagnostics,
    Settings { focus_storage: bool },
    Player { file: String, open_trim: bool },
}

impl Route {
    /// Whether the titlebar search applies to this page.
    pub fn searchable(&self) -> bool {
        matches!(self, Self::Clips | Self::Screenshots)
    }
}

/// The active library filter when a media item is opened in the player, so Prev/Next follows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryFilter {
    pub kind: Kind,
    pub query: String,
    pub game: String,
    pub media_type: String,
    pub favorites_only: bool,
}

/// What the library window shows about the running service.
pub struct AppShellState {
    pub capture: Option<CaptureStatus>,
    pub update: Option<updates::Status>,
    pub disk: Option<DiskSpace>,
    pub import: Option<ImportProgress>,
    pub route: Route,
    /// The library tab the player returns to.
    pub library_tab: Route,
    pub query: String,
    /// The library filter active when opening a clip/screenshot in the player.
    pub library_filter: Option<LibraryFilter>,
    /// Bumped on every library change, so pages know to reload.
    pub library_revision: u64,
    /// Bumped on every diagnostics log change, so the Logs page reloads without polling.
    pub diagnostics_revision: u64,
    /// Status lines not yet shown as notifications.
    pub toasts: VecDeque<String>,
}

impl Default for AppShellState {
    fn default() -> Self {
        Self {
            capture: None,
            update: None,
            disk: None,
            import: None,
            route: Route::Clips,
            library_tab: Route::Clips,
            query: String::new(),
            library_filter: None,
            library_revision: 0,
            diagnostics_revision: 0,
            toasts: VecDeque::new(),
        }
    }
}

/// How the shell must react to an event after [`AppShellState::apply`].
#[derive(Debug, PartialEq, Eq)]
pub enum Refresh {
    /// Nothing in the window changed.
    None,
    /// Re-render the window.
    Render,
    /// Re-read disk usage, then re-render.
    Disk,
}

impl AppShellState {
    /// Shows `route`, remembering a library tab for the player to return to.
    pub fn navigate(&mut self, route: Route) {
        if matches!(route, Route::Clips | Route::Screenshots) {
            self.library_tab = route.clone();
        }
        self.route = route;
    }

    /// Where Back or Esc leads from the current page: the player returns to the library tab it
    /// was opened from, storage cleanup to Clips. Other pages have no back step.
    pub fn back_route(&self) -> Option<Route> {
        match self.route {
            Route::Player { .. } => Some(self.library_tab.clone()),
            Route::Storage { .. } => Some(Route::Clips),
            _ => None,
        }
    }

    /// Folds a service event into the state.
    pub fn apply(&mut self, event: &AppEvent) -> Refresh {
        match event {
            AppEvent::Status(message) => {
                const MAX_TOASTS: usize = 8;
                if self.toasts.len() == MAX_TOASTS {
                    self.toasts.pop_front();
                }
                self.toasts.push_back(message.clone());
                Refresh::Render
            }
            AppEvent::CaptureStatus(status) => {
                self.capture = Some(status.clone());
                Refresh::Render
            }
            AppEvent::UpdateStatus(status) => {
                self.update = Some(status.clone());
                Refresh::Render
            }
            AppEvent::MedalImportProgress(progress) | AppEvent::MediaMoveProgress(progress) => {
                self.import = (progress.done < progress.total).then_some(*progress);
                Refresh::Render
            }
            AppEvent::StorageBlocked(bytes) => {
                self.route = Route::Storage {
                    blocked_bytes: Some(*bytes),
                };
                Refresh::Disk
            }
            AppEvent::LibraryChanged => {
                self.library_revision += 1;
                Refresh::Disk
            }
            AppEvent::DiagnosticsChanged => {
                self.diagnostics_revision += 1;
                Refresh::Render
            }
            _ => Refresh::None,
        }
    }
}

/// The shell state entity, as a GPUI global so the event pump and the window share it.
pub struct ShellState(pub Entity<AppShellState>);

impl Global for ShellState {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_update_the_shell_state() {
        let mut state = AppShellState::default();
        let status = CaptureStatus {
            message: "Capturing Game".into(),
            last_problem: None,
        };
        assert_eq!(
            state.apply(&AppEvent::CaptureStatus(status)),
            Refresh::Render
        );
        assert_eq!(state.capture.as_ref().unwrap().message, "Capturing Game");
        assert_eq!(state.apply(&AppEvent::StorageBlocked(42)), Refresh::Disk);
        assert_eq!(
            state.route,
            Route::Storage {
                blocked_bytes: Some(42)
            }
        );
        assert_eq!(state.apply(&AppEvent::OpenLibrary), Refresh::None);
        assert_eq!(state.apply(&AppEvent::DiagnosticsChanged), Refresh::Render);
        assert_eq!(state.diagnostics_revision, 1);
        let progress = ImportProgress { done: 1, total: 2 };
        state.apply(&AppEvent::MediaMoveProgress(progress));
        assert!(state.import.is_some());
        let done = ImportProgress { done: 2, total: 2 };
        state.apply(&AppEvent::MediaMoveProgress(done));
        assert!(state.import.is_none());
    }

    #[test]
    fn status_toasts_are_bounded() {
        let mut state = AppShellState::default();
        for n in 0..20 {
            state.apply(&AppEvent::Status(n.to_string()));
        }
        assert_eq!(state.toasts.len(), 8);
        assert_eq!(state.toasts.front().map(String::as_str), Some("12"));
    }

    #[test]
    fn the_bridge_delivers_events_in_order() {
        let (bridge, mut events) = EventBridge::new();
        bridge.emit(AppEvent::LibraryChanged);
        bridge.emit(AppEvent::Status("Saved".into()));
        drop(bridge);
        let collected: Vec<_> = gpui_kit::block_on(async {
            let mut collected = Vec::new();
            while let Some(event) = events.next().await {
                collected.push(event);
            }
            collected
        });
        assert!(matches!(collected[0], AppEvent::LibraryChanged));
        assert!(matches!(&collected[1], AppEvent::Status(message) if message == "Saved"));
        assert_eq!(collected.len(), 2);
    }
}
