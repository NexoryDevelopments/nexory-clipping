use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nexory_capture::{DisplayTarget, RecordingMonitor};
use nexory_core::{Action, Config, Result, Saved, StorageLimit};
use serde::{Deserialize, Serialize};

use crate::detection::Foreground;

mod audio_pipeline;
mod engine;
mod manual_recording;
mod replay_saver;
mod session;
#[cfg(test)]
mod tests;
mod worker_ipc;

use audio_pipeline::*;
use engine::*;
use manual_recording::*;
pub use replay_saver::publish_saved;
use replay_saver::*;
pub use session::save_still;
use session::*;
pub use worker_ipc::capture_worker;
use worker_ipc::*;

const MIX_TRACK: u8 = 3;
const PLAYBACK_TRACK: u8 = 1;
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const WORKER_GRACE: Duration = Duration::from_secs(5);
const ENGINE_POLL: Duration = Duration::from_millis(100);
const ENGINE_QUEUE: usize = 16;
const DESKTOP_FINALIZE_GRACE: Duration = Duration::from_secs(300);
const STALL_PROBE_INTERVAL: Duration = Duration::from_secs(60);
const HIDDEN_VIDEO_GRACE: Duration = Duration::from_millis(500);
/// Housekeeping cadence when no capture data or command wakes the worker.
const WORKER_IDLE_WAIT: Duration = Duration::from_millis(500);
/// Process loopback and settling mixes are polled, not event-signaled.
const WORKER_AUDIO_POLL: Duration = Duration::from_millis(20);

#[derive(Deserialize, Serialize)]
pub enum Event {
    Idle,
    Capturing(String, u32, u64),
    State(String),
    Status(String),
    ActionFailed(String),
    StorageBlocked(u64),
    CaptureProblem(String),
    Issue(crate::diagnostics::Issue),
    RecordingStarted,
    ChooseRecordingMonitor(Vec<RecordingMonitor>),
    ReplayInfo(ReplayInfo),
    Saved(Saved, Option<String>, SavedAs),
    #[serde(skip)]
    RelayBarrier(Sender<()>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReplayInfo {
    pub game: String,
    pub codec: Option<String>,
    pub seconds: u32,
    pub last_frame_age: Option<u64>,
    pub live: bool,
    pub disk_degraded: bool,
    #[serde(default)]
    pub memory_limited: bool,
}

#[derive(Deserialize, Serialize)]
pub enum SavedAs {
    Clip,
    Screenshot,
    Snip,
    Recording,
    RecoveredRecording,
}

impl SavedAs {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Clip => "Clip saved",
            Self::Screenshot => "Screenshot saved",
            Self::Snip => "Snip saved",
            Self::Recording => "Recording saved",
            Self::RecoveredRecording => "Recording recovered",
        }
    }
}

#[derive(Clone)]
pub struct Events(SyncSender<Event>);

impl Events {
    pub fn channel() -> (Self, Receiver<Event>) {
        let (sender, receiver) = mpsc::sync_channel(64);
        (Self(sender), receiver)
    }

    pub fn send(&self, event: Event) -> Result<()> {
        let mut event = event;
        let deadline = Instant::now() + Duration::from_millis(350);
        loop {
            match self.0.try_send(event) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(
                    pending @ (Event::Saved(..)
                    | Event::ActionFailed(_)
                    | Event::CaptureProblem(_)
                    | Event::Issue(_)
                    | Event::StorageBlocked(_)
                    | Event::RelayBarrier(_)),
                )) if Instant::now() < deadline => {
                    event = pending;
                    thread::sleep(Duration::from_millis(10));
                }
                Err(
                    TrySendError::Full(Event::Saved(saved, ..))
                    | TrySendError::Disconnected(Event::Saved(saved, ..)),
                ) => {
                    eprintln!(
                        "Saved {}, but the library event relay is unavailable",
                        saved.path.display()
                    );
                    return Err("Recorder event relay busy or closed".into());
                }
                Err(
                    TrySendError::Full(Event::ActionFailed(message))
                    | TrySendError::Disconnected(Event::ActionFailed(message)),
                ) => {
                    eprintln!("{message}");
                    return Err("Recorder event relay busy or closed".into());
                }
                Err(_) => return Err("Recorder event relay busy or closed".into()),
            }
        }
    }
}

enum Message {
    Foreground(usize),
    ForegroundSettled(usize),
    Exited,
    WorkerEnded(String),
    RetryWorker,
    Rule(bool),
    AddGame(usize, u32, Sender<Result<()>>),
    Action(Action),
    RecordMonitor(DisplayTarget),
    InspectReplay,
    Configure(Box<Config>, Sender<Result<bool>>),
}

pub struct Engine {
    commands: SyncSender<Message>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(
        config: Config,
        settings_ready: bool,
        spool: PathBuf,
        events: Events,
        foreground: Foreground,
    ) -> Result<Self> {
        let (commands, receiver) = mpsc::sync_channel(ENGINE_QUEUE);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let rules = spool.with_file_name("games.toml");
        let thread = thread::Builder::new()
            .name("nexory-recorder".into())
            .spawn(move || {
                foreground.wake_recorder(thread::current());
                let result = crate::crash::catch(|| {
                    run(EngineParams {
                        config,
                        settings_ready,
                        spool: &spool,
                        rules_path: rules,
                        foreground: &foreground,
                        commands: &receiver,
                        events: &events,
                        stopping: &stopping,
                    })
                })
                .map_err(Into::into)
                .and_then(|result| result);
                if let Err(error) = result {
                    let _ = events.send(Event::Issue(crate::diagnostics::Issue::Capture));
                    status(&events, format!("Recorder stopped · {error}"));
                }
            })?;
        Ok(Self {
            commands,
            stop,
            thread: Some(thread),
        })
    }

    fn send(&self, message: Message) -> Result<()> {
        match self.commands.try_send(message) {
            Ok(()) => {
                if let Some(thread) = &self.thread {
                    thread.thread().unpark();
                }
                Ok(())
            }
            Err(TrySendError::Full(_)) => Err("Recorder is busy. Try again.".into()),
            Err(TrySendError::Disconnected(_)) => Err("Recorder is offline".into()),
        }
    }

    pub fn rule(&self, allow: bool) -> Result<()> {
        self.send(Message::Rule(allow))
    }

    pub fn add_game(&self, hwnd: usize, pid: u32) -> Result<Receiver<Result<()>>> {
        let (reply, result) = mpsc::channel();
        self.send(Message::AddGame(hwnd, pid, reply))?;
        Ok(result)
    }

    pub fn action(&self, action: Action) -> Result<()> {
        self.send(Message::Action(action))
    }

    pub fn record_monitor(&self, display: DisplayTarget) -> Result<()> {
        self.send(Message::RecordMonitor(display))
    }

    pub fn inspect_replay(&self) {
        let _ = self.send(Message::InspectReplay);
    }

    pub fn configure(&self, config: Config) -> Result<Receiver<Result<bool>>> {
        let (reply, result) = mpsc::channel();
        self.send(Message::Configure(Box::new(config), reply))?;
        Ok(result)
    }

    pub fn shutdown(mut self) {
        self.stop.store(true, Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }

    pub fn check_online(&self) -> Result<()> {
        if self
            .thread
            .as_ref()
            .is_none_or(|thread| thread.is_finished())
        {
            return Err("Recorder is offline".into());
        }
        Ok(())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }
}

fn capture_problem(events: &Events, message: String) {
    eprintln!("{message}");
    let _ = events.send(Event::CaptureProblem(format!(
        "Capture audio interrupted · {message}"
    )));
}

fn status(events: &Events, text: impl Into<String>) {
    let _ = events.send(Event::Status(text.into()));
}

pub(crate) fn report_storage_block(events: &Events, error: &(dyn std::error::Error + 'static)) {
    if let Some(limit) = error.downcast_ref::<StorageLimit>() {
        let _ = events.send(Event::StorageBlocked(limit.0));
    }
}

fn report_action_failure(
    events: &Events,
    error: &(dyn std::error::Error + 'static),
    output: &Path,
) {
    let message = error.to_string();
    let event = match message.as_str() {
        "No game is being captured"
        | "Replay is still warming up"
        | "Wait for a clip to finish saving"
        | "A screenshot is already being saved" => Event::Status(message),
        _ => Event::ActionFailed(save_error(error, output)),
    };
    let _ = events.send(event);
}

pub(crate) fn save_error(error: &(dyn std::error::Error + 'static), output: &Path) -> String {
    let full = |code| matches!(code, 39 | 112);
    if error
        .downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::raw_os_error)
        .is_some_and(full)
        || error
            .downcast_ref::<windows::core::Error>()
            .is_some_and(|error| {
                matches!(error.code().0 as u32, 0x80070027 | 0x80070070 | 0x80030070)
            })
    {
        format!(
            "The drive is full. Free up space in {} or choose a different output folder in Settings.",
            output.display()
        )
    } else {
        error.to_string()
    }
}
