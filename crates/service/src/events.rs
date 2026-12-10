//! UI-bound notifications. A frontend implements [`EventSink`] and translates each [`AppEvent`].

use std::path::PathBuf;
use std::sync::mpsc;

use nexory_capture::RecordingMonitor;
use serde::Serialize;

use crate::recorder::ReplayInfo;
use crate::updates;

/// Receives every UI-bound notification from [`crate::AppService`].
///
/// `emit` may be called from any thread, including a UI thread, so it must not block on UI work.
pub trait EventSink: Send + Sync {
    fn emit(&self, event: AppEvent);
}

#[derive(Clone, Debug)]
pub enum AppEvent {
    /// A status line for every window and the tray tooltip.
    Status(String),
    /// The capture state for the library window and the tray tooltip.
    CaptureStatus(CaptureStatus),
    ReplayInfo(ReplayInfo),
    LibraryChanged,
    DiagnosticsChanged,
    /// Bytes that must be freed before saving can resume.
    StorageBlocked(u64),
    UpdateStatus(updates::Status),
    MedalImportProgress(ImportProgress),
    MediaMoveProgress(ImportProgress),
    /// Show the monitor picker. The frontend calls
    /// [`crate::AppService::prepare_recording_monitors`] before opening it.
    ChooseRecordingMonitor(Vec<RecordingMonitor>),
    /// Close the monitor picker: manual recording has started.
    RecordingStarted,
    /// Open the snip overlay over the frozen desktop at this physical position and size.
    OpenSnipOverlay {
        left: i32,
        top: i32,
        width: u32,
        height: u32,
    },
    CloseSnipOverlay,
    OpenLibrary,
    /// Release unused memory if nothing is capturing and no window is open.
    TrimMemory,
    /// A desktop notification. The frontend plays the chime and/or shows the popup.
    Notify(Notification),
}

#[derive(Clone, Debug)]
pub struct Notification {
    pub title: String,
    pub detail: String,
    pub popup: bool,
    pub sound: bool,
    /// Image shown in the popup.
    pub preview: Option<PathBuf>,
    /// What clicking the popup opens.
    pub open: Option<NotifyTarget>,
}

#[derive(Clone, Debug)]
pub enum NotifyTarget {
    /// Select this saved file in the library.
    Media(PathBuf),
    /// Open storage cleanup for this many bytes.
    Storage(u64),
}

#[derive(Clone, Debug, Serialize)]
pub struct CaptureStatus {
    pub message: String,
    pub last_problem: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ImportProgress {
    pub done: usize,
    pub total: usize,
}

/// Forwards events to a channel, for headless use and frontends that drain events on their own
/// executor.
pub struct ChannelEventSink(mpsc::Sender<AppEvent>);

impl ChannelEventSink {
    pub fn new() -> (Self, mpsc::Receiver<AppEvent>) {
        let (sender, receiver) = mpsc::channel();
        (Self(sender), receiver)
    }
}

impl EventSink for ChannelEventSink {
    fn emit(&self, event: AppEvent) {
        let _ = self.0.send(event);
    }
}

#[test]
fn channel_sink_delivers_events_in_order() {
    let (sink, events) = ChannelEventSink::new();
    sink.emit(AppEvent::LibraryChanged);
    sink.emit(AppEvent::Status("Saved".into()));
    assert!(matches!(events.try_recv(), Ok(AppEvent::LibraryChanged)));
    assert!(matches!(events.try_recv(), Ok(AppEvent::Status(message)) if message == "Saved"));
}
