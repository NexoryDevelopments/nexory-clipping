//! [`AppService`]: all application state and behavior, independent of any UI toolkit.

mod commands;
#[cfg(test)]
mod tests;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Once, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use nexory_capture::{DisplayTarget, FrozenDesktop, RecordingMonitor, freeze_desktop};
use nexory_core::{Action, Config, Hotkeys, Library, Result, Saved, data_dir, startup_enabled};
use nexory_encode::MediaFoundation;

use crate::catalog_query::{LibraryCatalog, update_catalog};
use crate::detection::ForegroundHook;
use crate::diagnostics::Issue;
use crate::events::{AppEvent, CaptureStatus, EventSink, Notification, NotifyTarget};
use crate::lock::{TieredGuard, TieredMutex};
use crate::recorder::{Engine, Event, Events, SavedAs};
use crate::updates;

pub use commands::{
    DiskSpace, LanguagePack, LaunchCheck, MedalImport, MicMeterSample, SettingsSave, StorageClip,
    TrimSave, UploadReply, read_language_packs,
};

type TimelineKeys = Lru<(PathBuf, String), Arc<[i64]>, MAX_TIMELINE_KEY_CACHE>;

/// Shared application state and every operation a frontend can request.
///
/// Blocking methods are synchronous; frontends run them on a worker thread.
///
/// # Lock hierarchy
///
/// Every mutex is a [`TieredMutex`]. A thread may only acquire a tier strictly greater than any
/// tier it already holds, so same-tier locks are never nested. Debug builds panic on violation.
///
/// 1. Operations: `library_operations`, `window_gate`. Long-running serialization of library
///    mutations (settings move, import, retry/dismiss move, timeline save, trim commit, snip save)
///    and library window open/close.
/// 2. Gates and settings: `cache_gate` (serializes index/cache disk updates) and `config`.
///    These two are never held together; read `Copy` settings before taking `cache_gate`.
/// 3. Library and shortcuts: `library` (taken under `cache_gate` or alone) and `hotkeys`
///    (taken under `config`). Never held together.
/// 4. Leaves: everything else (`catalog`, `engine`, UI/ephemeral slots). A tier-4 lock is never
///    held while acquiring any other lock.
///
/// Observed nestings: `library_operations → cache_gate → library → catalog`,
/// `library_operations | window_gate → config → hotkeys → engine`, `config → engine`.
///
/// No lock is held while emitting an [`AppEvent`], so a sink may call back into the service.
pub struct AppService {
    this: Weak<AppService>,
    pub(crate) sink: Arc<dyn EventSink>,
    updates: Arc<updates::State>,
    // Tier 1.
    window_gate: TieredMutex<1, ()>,
    pub(crate) library_operations: TieredMutex<1, ()>,
    // Tier 2.
    pub(crate) cache_gate: TieredMutex<2, ()>,
    pub(crate) config: TieredMutex<2, Config>,
    // Tier 3.
    pub(crate) library: TieredMutex<3, Library>,
    hotkeys: TieredMutex<3, Option<Hotkeys>>,
    // Tier 4: library caches.
    pub(crate) catalog: TieredMutex<4, Option<LibraryCatalog>>,
    pub(crate) storage_used_cache: TieredMutex<4, Option<(PathBuf, u64, std::time::Instant, u64)>>,
    pending_move: TieredMutex<4, Option<commands::PendingMove>>,
    timeline_keys: TieredMutex<4, TimelineKeys>,
    waveforms: TieredMutex<4, Waveforms>,
    upload_cancel: TieredMutex<4, Option<(u64, Arc<AtomicBool>)>>,
    recorded_upload_urls: TieredMutex<4, std::collections::BTreeSet<String>>,
    // Tier 4: capture runtime.
    engine: TieredMutex<4, Option<Engine>>,
    foreground: TieredMutex<4, Option<ForegroundHook>>,
    elevated_game: TieredMutex<4, Option<ElevatedGame>>,
    capture_status: TieredMutex<4, CaptureStatus>,
    relay: TieredMutex<4, Option<JoinHandle<()>>>,
    // Tier 4: UI overlays and pending notifications.
    snip: TieredMutex<4, Snip>,
    recording_monitors: TieredMutex<4, Vec<RecordingMonitor>>,
    mic_meter: TieredMutex<4, MicMeterSlot>,
    pending_media: TieredMutex<4, Option<PathBuf>>,
    pending_storage: TieredMutex<4, Option<u64>>,
    // Lock-free flags and counters.
    library_open: AtomicBool,
    settings_recovery: AtomicBool,
    pub(crate) media_generation: AtomicU64,
    pub(crate) library_window: AtomicU64,
    pub(crate) library_version: AtomicU64,
    pub(crate) scan_required: AtomicBool,
    elevated_hotkeys_active: AtomicBool,
    editing_hotkeys: AtomicBool,
    storage_shortfall: AtomicU64,
    capturing: AtomicBool,
    events: Events,
    relay_stop: AtomicBool,
    quitting: AtomicBool,
}

struct MicMeterSlot<T = MicMeter> {
    meter: Option<T>,
    owners: std::collections::BTreeSet<String>,
    generation: u64,
}

impl<T> Default for MicMeterSlot<T> {
    fn default() -> Self {
        Self {
            meter: None,
            owners: std::collections::BTreeSet::new(),
            generation: 0,
        }
    }
}

impl<T> MicMeterSlot<T> {
    fn register_owner(&mut self, label: &str) -> u64 {
        self.owners.insert(label.to_owned());
        self.generation
    }

    fn release_owner(&mut self, label: &str) -> Option<T> {
        self.owners.remove(label);
        if self.owners.is_empty() {
            self.generation = self.generation.wrapping_add(1);
            self.meter.take()
        } else {
            None
        }
    }

    fn stop_all(&mut self) -> Option<T> {
        self.owners.clear();
        self.generation = self.generation.wrapping_add(1);
        self.meter.take()
    }

    fn install(&mut self, label: &str, generation: u64, quitting: bool, meter: T) -> Option<T> {
        if !quitting && self.generation == generation && self.owners.contains(label) {
            self.meter.replace(meter)
        } else {
            Some(meter)
        }
    }
}

struct MicMeter {
    input: nexory_capture::AudioInput,
    device_id: String,
    silent_since: Option<std::time::Instant>,
}

struct ElevatedGame {
    pid: u32,
    created: u64,
    name: String,
    phase: ElevatedPhase,
}

enum ElevatedPhase {
    Unavailable,
    Offer,
    Attempt(Arc<crate::elevated_hotkeys::Attempt>),
    Retry,
    Declined,
}

enum Snip {
    Off,
    Freezing,
    /// The frozen desktop ready for overlay display and crop.
    Ready(Arc<FrozenDesktop>),
    Saving,
}

/// A tiny most-recently-used cache: hits move to the back, the front is evicted when full.
struct Lru<K, V, const CAP: usize>(std::collections::VecDeque<(K, V)>);

impl<K, V, const CAP: usize> Default for Lru<K, V, CAP> {
    fn default() -> Self {
        Self(std::collections::VecDeque::with_capacity(CAP))
    }
}

impl<K: PartialEq, V, const CAP: usize> Lru<K, V, CAP> {
    fn get(&mut self, key: &K) -> Option<&V> {
        let index = self.0.iter().position(|(cached, _)| cached == key)?;
        let hit = self.0.remove(index)?;
        self.0.push_back(hit);
        self.0.back().map(|(_, value)| value)
    }

    fn put(&mut self, key: K, value: V) {
        self.0.retain(|(cached, _)| *cached != key);
        if self.0.len() >= CAP {
            self.0.pop_front();
        }
        self.0.push_back((key, value));
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

const MAX_WAVEFORM_CACHE: usize = 8;
const MAX_TIMELINE_KEY_CACHE: usize = 16;

#[derive(Default)]
struct Waveforms {
    running: Option<(String, Arc<AtomicBool>)>,
    cached: Lru<(PathBuf, String), Arc<Vec<Vec<f32>>>, MAX_WAVEFORM_CACHE>,
}

/// Flags rendered by the bottom capture bar, copied without cloning `Config`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureBarConfig {
    pub check_for_updates: bool,
    pub screenshots_enabled: bool,
    pub snipping_enabled: bool,
    pub recording_enabled: bool,
}

/// Records `count` diagnostics of `issue` and tells the frontend.
pub(crate) fn log_issues(sink: &dyn EventSink, issue: Issue, count: usize) {
    if count == 0 {
        return;
    }
    match crate::diagnostics::record(issue, count as u64) {
        Ok(()) => sink.emit(AppEvent::DiagnosticsChanged),
        Err(error) => eprintln!("Could not write diagnostics: {error}"),
    }
}

/// A one-at-a-time slot for a request kind; dropping it frees the slot.
pub struct WorkSlot(&'static AtomicBool);

impl WorkSlot {
    pub fn take(flag: &'static AtomicBool) -> Result<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self(flag))
            .map_err(|_| "Another media request is running. Try again.".into())
    }
}

impl Drop for WorkSlot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn parse_action(action: &str) -> Result<Action> {
    match action {
        "clip" => Ok(Action::Clip),
        "screenshot" => Ok(Action::Screenshot),
        "snip" => Ok(Action::Snip),
        "record" => Ok(Action::Record),
        _ => Err("Unknown recorder action".into()),
    }
}

impl AppService {
    /// Loads settings, starts the recorder, hotkeys, event relay and launch checks.
    ///
    /// Events may reach `sink` before this returns.
    pub fn start(sink: Arc<dyn EventSink>) -> Result<Arc<Self>> {
        let data = data_dir()?;
        let (mut config, settings_recovery) = match Config::load() {
            Ok(config) => (config, false),
            Err(error) => {
                let config = Config {
                    microphone: false,
                    game_audio: false,
                    ..Config::default()
                };
                eprintln!("Loading settings: {error}");
                log_issues(&*sink, Issue::Settings, 1);
                (config, true)
            }
        };
        match startup_enabled() {
            Ok(enabled) => config.start_with_windows = enabled,
            Err(error) => {
                eprintln!("Reading Windows startup setting: {error}");
                log_issues(&*sink, Issue::Settings, 1);
            }
        }
        if !settings_recovery && !data.join("config.toml").exists() {
            config.save()?;
        }
        let problem = if settings_recovery {
            Some("Capture paused. Review and save your settings to resume.".into())
        } else {
            config.prepare_output().err().map(|error| error.to_string())
        };
        let (events, receiver) = Events::channel();
        let foreground_update = crate::detection::Foreground::default();
        let engine = Engine::start(
            config.clone(),
            !settings_recovery,
            data.join("replay"),
            events.clone(),
            foreground_update.clone(),
        )?;
        let foreground = ForegroundHook::start(foreground_update.clone())?;
        crate::catalog::start(
            sink.clone(),
            foreground_update,
            config.refresh_discord_catalog,
        );
        let service = Arc::new_cyclic(|this| AppService {
            this: this.clone(),
            sink,
            updates: Arc::default(),
            window_gate: TieredMutex::new(()),
            library: TieredMutex::new(Library::open(config.output.clone())),
            library_open: AtomicBool::new(false),
            media_generation: AtomicU64::new(0),
            library_window: AtomicU64::new(0),
            library_version: AtomicU64::new(0),
            storage_used_cache: TieredMutex::new(None),
            scan_required: AtomicBool::new(true),
            catalog: TieredMutex::new(None),
            library_operations: TieredMutex::new(()),
            cache_gate: TieredMutex::new(()),
            pending_move: TieredMutex::new(commands::load_pending_move(&data)),
            timeline_keys: TieredMutex::default(),
            waveforms: TieredMutex::new(Waveforms::default()),
            upload_cancel: TieredMutex::new(None),
            recorded_upload_urls: TieredMutex::default(),
            config: TieredMutex::new(config.clone()),
            settings_recovery: AtomicBool::new(settings_recovery),
            engine: TieredMutex::new(Some(engine)),
            foreground: TieredMutex::new(Some(foreground)),
            hotkeys: TieredMutex::new(None),
            elevated_game: TieredMutex::new(None),
            elevated_hotkeys_active: AtomicBool::new(false),
            editing_hotkeys: AtomicBool::new(false),
            capture_status: TieredMutex::new(CaptureStatus {
                message: "Starting…".into(),
                last_problem: None,
            }),
            pending_media: TieredMutex::new(None),
            pending_storage: TieredMutex::new(None),
            storage_shortfall: AtomicU64::new(0),
            capturing: AtomicBool::new(false),
            snip: TieredMutex::new(Snip::Off),
            recording_monitors: TieredMutex::new(Vec::new()),
            mic_meter: TieredMutex::new(MicMeterSlot::default()),
            events: events.clone(),
            relay: TieredMutex::new(None),
            relay_stop: AtomicBool::new(false),
            quitting: AtomicBool::new(false),
        });
        match service.register(&config, false) {
            Ok(hotkeys) => *service.hotkeys.lock() = Some(hotkeys),
            Err(error) => {
                service.log_issue(Issue::Hotkeys);
                let _ = events.send(Event::Status(format!("Global hotkeys · {error}")));
            }
        }
        if let Some(problem) = problem {
            if !settings_recovery {
                service.log_issue(Issue::Storage);
            }
            let _ = events.send(Event::Status(problem));
        }
        let relay = service.clone();
        let relay = std::thread::Builder::new()
            .name("nexory-library".into())
            .spawn(move || relay.receive_events(receiver))?;
        *service.relay.lock() = Some(relay);
        if config.check_for_updates {
            updates::start(
                service.sink.clone(),
                service.updates.clone(),
                data.join("update-check.json"),
            );
        }
        Ok(service)
    }

    pub fn log_issue(&self, issue: Issue) {
        log_issues(&*self.sink, issue, 1);
    }

    /// Runs `work`, turning a panic into an error and recording `issue` when it fails.
    pub fn logged<T>(&self, issue: Issue, work: impl FnOnce() -> Result<T>) -> Result<T> {
        crate::crash::catch(work)
            .map_err(Into::into)
            .and_then(|result| result)
            .inspect_err(|_| self.log_issue(issue))
    }

    fn register(&self, config: &Config, require_all: bool) -> Result<Hotkeys> {
        let service = self.this.clone();
        let hotkeys = Hotkeys::start(config, require_all, move |action| {
            if let Some(service) = service.upgrade() {
                service.dispatch(action);
            }
        })?;
        if !hotkeys.unavailable.is_empty() {
            log_issues(&*self.sink, Issue::Hotkeys, hotkeys.unavailable.len());
            let _ = self.events.send(Event::Status(format!(
                "Unavailable shortcuts: {}",
                hotkeys.unavailable.join(", ")
            )));
        }
        Ok(hotkeys)
    }

    fn release_mic_meter_owner(&self, label: &str) {
        let meter = { self.mic_meter.lock().release_owner(label) };
        drop(meter);
    }

    fn stop_all_mic_meters(&self) {
        let meter = { self.mic_meter.lock().stop_all() };
        drop(meter);
    }

    fn offer_elevated_hotkeys(self: &Arc<Self>, pid: u32, created: u64, name: String) {
        use crate::elevated_hotkeys::Process;
        let eligible = !self.quitting.load(Ordering::Acquire)
            && matches!(
                Process::open(pid)
                    .and_then(|game| Ok(game.created()? == created && game.elevated()?)),
                Ok(true)
            )
            && matches!(
                Process::open(std::process::id()).and_then(|process| process.elevated()),
                Ok(false)
            );
        {
            let mut current = self.elevated_game.lock();
            if current
                .as_ref()
                .is_some_and(|game| game.pid == pid && game.created == created)
            {
                return;
            }
            if let Some(ElevatedGame {
                phase: ElevatedPhase::Attempt(previous),
                ..
            }) = current.as_ref()
            {
                previous.cancelled.store(true, Ordering::Release);
            }
            *current = Some(ElevatedGame {
                pid,
                created,
                name,
                phase: if eligible {
                    ElevatedPhase::Offer
                } else {
                    ElevatedPhase::Unavailable
                },
            });
        }
        if eligible {
            self.start_elevated_hotkeys(false);
        }
    }

    fn start_elevated_hotkeys(self: &Arc<Self>, retry: bool) {
        use crate::elevated_hotkeys::{self, Attempt, Process, SessionEnd};
        static PROMPT_OPEN: AtomicBool = AtomicBool::new(false);

        if self.quitting.load(Ordering::Acquire) || !self.capturing.load(Ordering::Acquire) {
            if retry {
                self.publish_status("No elevated game is being captured.".into());
            }
            return;
        }
        let reserve = || -> Result<_> {
            let mut current = self.elevated_game.lock();
            let current = current
                .as_mut()
                .ok_or("No elevated hotkey attempt to retry.")?;
            match (&current.phase, retry) {
                (ElevatedPhase::Offer, false) | (ElevatedPhase::Retry, true) => {}
                (ElevatedPhase::Declined, _) => {
                    return Err("Elevated hotkeys were declined for this game.".into());
                }
                (ElevatedPhase::Attempt(_), _) => {
                    return Err("Elevated hotkeys are already running or starting.".into());
                }
                _ => return Err("No elevated hotkey attempt to retry.".into()),
            }
            // If a previous game still has a Windows prompt open, keep this game available to retry.
            current.phase = ElevatedPhase::Retry;
            if self.editing_hotkeys.load(Ordering::Acquire) {
                return Err("Finish editing hotkeys before retrying.".into());
            }
            let prompt = WorkSlot::take(&PROMPT_OPEN)
                .map_err(|_| "Another elevation prompt is still open.")?;
            let game = Process::open(current.pid)?;
            if !game.alive() || game.created()? != current.created {
                current.phase = ElevatedPhase::Unavailable;
                return Err("The elevated game has closed.".into());
            }
            let attempt = Arc::new(Attempt::default());
            current.phase = ElevatedPhase::Attempt(attempt.clone());
            Ok((
                game,
                current.pid,
                current.created,
                current.name.clone(),
                attempt,
                prompt,
            ))
        };
        let (game, pid, created, name, attempt, prompt) = match reserve() {
            Ok(values) => values,
            Err(error) => {
                if retry {
                    self.publish_status(error.to_string());
                }
                return;
            }
        };
        let service = self.clone();
        std::thread::spawn(move || {
            let result = if !game.alive() || attempt.cancelled.load(Ordering::Acquire) {
                Ok(SessionEnd::Closed)
            } else {
                elevated_hotkeys::run(
                    &game,
                    pid,
                    created,
                    &attempt,
                    || {
                        drop(prompt);
                        let (bindings, old) = {
                            let config = service.config.lock();
                            let mut hotkeys = service.hotkeys.lock();
                            if attempt.cancelled.load(Ordering::Acquire)
                                || service.quitting.load(Ordering::Acquire)
                                || service.editing_hotkeys.load(Ordering::Acquire)
                                || service.elevated_hotkeys_active.swap(true, Ordering::AcqRel)
                            {
                                return Err("Hotkeys are already in use or being edited.".into());
                            }
                            attempt.owns_hotkeys.store(true, Ordering::Release);
                            (elevated_hotkeys::Bindings::from(&*config), hotkeys.take())
                        };
                        drop(old);
                        Ok(bindings)
                    },
                    || service.publish_status(format!("Hotkeys enabled for {name}")),
                    |action| service.dispatch(action),
                )
            };
            if attempt.owns_hotkeys.load(Ordering::Acquire) {
                let restore = {
                    let config = service.config.lock();
                    let mut hotkeys = service.hotkeys.lock();
                    service
                        .elevated_hotkeys_active
                        .store(false, Ordering::Release);
                    if hotkeys.is_none()
                        && !service.quitting.load(Ordering::Acquire)
                        && !service.editing_hotkeys.load(Ordering::Acquire)
                    {
                        service
                            .register(&config, false)
                            .map(|restored| *hotkeys = Some(restored))
                    } else {
                        Ok(())
                    }
                };
                // publish_status may lock `config`, so report only after releasing it.
                if let Err(error) = restore {
                    service.publish_status(format!("Restoring hotkeys: {error}"));
                }
            }
            {
                let mut current = service.elevated_game.lock();
                if let Some(current) = current.as_mut()
                    && matches!(&current.phase, ElevatedPhase::Attempt(active) if Arc::ptr_eq(active, &attempt))
                {
                    current.phase = elevated_phase_after_attempt(
                        matches!(&result, Ok(SessionEnd::Declined)),
                        game.alive() && !service.quitting.load(Ordering::Acquire),
                    );
                }
            }
            if let Err(error) = result
                && !attempt.cancelled.load(Ordering::Acquire)
            {
                service.log_issue(Issue::Hotkeys);
                eprintln!("Elevated hotkeys: {error}");
                service.publish_status(format!("Could not enable elevated hotkeys. {error}"));
            }
        });
    }

    fn cancel_elevated_hotkeys(&self) {
        if let Some(ElevatedGame {
            phase: ElevatedPhase::Attempt(attempt),
            ..
        }) = self.elevated_game.lock().as_ref()
        {
            attempt.cancelled.store(true, Ordering::Release);
        }
    }

    fn stop_elevated_hotkeys(&self) -> Result<()> {
        self.cancel_elevated_hotkeys();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while self.elevated_hotkeys_active.load(Ordering::Acquire) {
            if std::time::Instant::now() >= deadline {
                return Err("The elevated hotkey helper is still closing. Try again.".into());
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    /// Runs a capture action from a hotkey, the tray or the frontend.
    pub fn dispatch(self: &Arc<Self>, action: Action) {
        if self.quitting.load(Ordering::Acquire) {
            return;
        }
        if self.settings_recovery.load(Ordering::Acquire) {
            self.publish_status("Capture paused. Review and save your settings to resume.".into());
            return;
        }
        if matches!(action, Action::Snip) {
            self.start_snip();
        } else {
            let result = self
                .engine
                .lock()
                .as_ref()
                .ok_or_else(|| "Recorder is offline".into())
                .and_then(|engine| engine.action(action));
            if let Err(error) = result {
                self.log_issue(Issue::Capture);
                self.publish_status(error.to_string());
            }
        }
    }

    /// Handles a tray menu item other than opening the library or quitting.
    pub fn on_tray_action(self: &Arc<Self>, id: &str) {
        match id {
            "retry-hotkeys" => self.start_elevated_hotkeys(true),
            "allow-game" | "ignore-game" => {
                if let Some(engine) = self.engine.lock().as_ref() {
                    let _ = engine.rule(id == "allow-game");
                }
            }
            action => {
                if let Ok(action) = parse_action(action)
                    && self.config.lock().action_enabled(action)
                {
                    self.dispatch(action);
                }
            }
        }
    }

    /// The `perform` command: runs an enabled capture action by name.
    pub fn perform(self: &Arc<Self>, action: &str) -> Result<()> {
        let action = parse_action(action)?;
        if !self.config.lock().action_enabled(action) {
            return Err("This capture action is off in Settings.".into());
        }
        self.dispatch(action);
        Ok(())
    }

    pub fn publish_status(&self, message: String) {
        let storage = message.contains(nexory_core::STORAGE_LIMIT_REACHED);
        let bytes = self.storage_shortfall.swap(0, Ordering::AcqRel);
        if storage {
            self.sink.emit(AppEvent::StorageBlocked(bytes));
            if self.config.lock().notification_popups {
                self.sink.emit(AppEvent::Notify(Notification {
                    title: "Storage limit reached".into(),
                    detail: "Click to manage storage".into(),
                    popup: true,
                    sound: false,
                    preview: None,
                    open: Some(NotifyTarget::Storage(bytes)),
                }));
            }
        }
        self.sink.emit(AppEvent::Status(message));
    }

    pub(crate) fn invalidate_library(&self, scan: bool) {
        if scan {
            self.scan_required.store(true, Ordering::Release);
        }
        self.library_version.fetch_add(1, Ordering::AcqRel);
    }

    fn set_capture_status(&self, message: &str, problem: bool, new_session: bool) {
        let status = {
            let mut status = self.capture_status.lock();
            status.message = message.to_owned();
            if problem {
                status.last_problem = Some(message.to_owned());
            } else if new_session {
                status.last_problem = None;
            }
            status.clone()
        };
        self.sink.emit(AppEvent::CaptureStatus(status));
    }

    /// Popup-only notification for capture problems.
    fn notify_problem(&self, title: &str, detail: String) {
        if self.config.lock().notification_popups {
            self.sink.emit(AppEvent::Notify(Notification {
                title: title.into(),
                detail,
                popup: true,
                sound: false,
                preview: None,
                open: None,
            }));
        }
    }

    fn notify(
        &self,
        title: &str,
        detail: String,
        preview: Option<PathBuf>,
        media: Option<PathBuf>,
    ) {
        let (popup, sound) = {
            let config = self.config.lock();
            (config.notification_popups, config.notification_sounds)
        };
        if popup || sound {
            self.sink.emit(AppEvent::Notify(Notification {
                title: title.into(),
                detail,
                popup,
                sound,
                preview: preview.filter(|_| popup),
                open: media.map(NotifyTarget::Media),
            }));
        }
    }

    /// Call when the user clicks a notification that has an [`NotifyTarget`].
    pub fn on_notification_clicked(&self, target: NotifyTarget) {
        match target {
            NotifyTarget::Media(path) => *self.pending_media.lock() = Some(path),
            NotifyTarget::Storage(bytes) => *self.pending_storage.lock() = Some(bytes),
        }
        self.sink.emit(AppEvent::OpenLibrary);
    }

    pub fn take_storage_cleanup(&self) -> Option<u64> {
        self.pending_storage.lock().take()
    }

    pub fn take_saved_media(&self) -> Option<PathBuf> {
        self.pending_media.lock().take()
    }

    /// Stops capture and background work, then calls `exit` (after at most 9 seconds).
    /// Later calls do nothing.
    pub fn shutdown(self: &Arc<Self>, exit: impl FnOnce() + Send + 'static) {
        if self.quitting.swap(true, Ordering::AcqRel) {
            return;
        }
        self.cancel_elevated_hotkeys();
        let (finished, wait) = mpsc::sync_channel(1);
        let service = self.clone();
        std::thread::spawn(move || {
            service.stop_all_mic_meters();
            let engine = service.engine.lock().take();
            if let Some(engine) = engine {
                engine.shutdown();
            }
            let foreground = service.foreground.lock().take();
            drop(foreground);
            let hotkeys = service.hotkeys.lock().take();
            drop(hotkeys);
            service.relay_stop.store(true, Ordering::Release);
            // Wake the idle relay so it can drain events queued before shutdown.
            let (wake, _) = mpsc::channel();
            let _ = service.events.send(Event::RelayBarrier(wake));
            let relay = service.relay.lock().take();
            if let Some(relay) = relay {
                let _ = relay.join();
            }
            let _ = finished.send(());
        });
        std::thread::spawn(move || {
            if wait.recv_timeout(Duration::from_secs(9)).is_err() {
                eprintln!("Recorder or library cleanup did not finish before exit");
            }
            exit();
        });
    }

    fn receive_events(self: Arc<Self>, receiver: mpsc::Receiver<Event>) {
        let mut pending = None;
        loop {
            let stopping = self.relay_stop.load(Ordering::Acquire);
            let event = if let Some(event) = pending.take() {
                event
            } else if stopping {
                match receiver.try_recv() {
                    Ok(event) => event,
                    Err(_) => break,
                }
            } else {
                match receiver.recv() {
                    Ok(event) => event,
                    Err(_) => break,
                }
            };
            // A bug handling one event must not stop the relay for the rest of the session.
            let handled = crate::crash::catch(|| match event {
                Event::RelayBarrier(reply) => {
                    let _ = reply.send(());
                }
                Event::Idle => {
                    self.capturing.store(false, Ordering::Relaxed);
                    self.set_capture_status("Waiting for game", false, false);
                    self.sink.emit(AppEvent::TrimMemory);
                }
                Event::Capturing(game, pid, created) => {
                    self.capturing.store(true, Ordering::Relaxed);
                    self.set_capture_status(&format!("Capturing {game}"), false, true);
                    self.offer_elevated_hotkeys(pid, created, game);
                }
                Event::State(message) => self.set_capture_status(&message, false, false),
                Event::Issue(issue) => self.log_issue(issue),
                Event::CaptureProblem(message) => {
                    let issue = if message.starts_with("No new video") {
                        Issue::NoFrames
                    } else if message.starts_with("Capture audio interrupted") {
                        Issue::Audio
                    } else if message.starts_with("Replay storage is slow") {
                        Issue::Storage
                    } else {
                        Issue::Capture
                    };
                    self.log_issue(issue);
                    self.set_capture_status(&message, true, false);
                    self.sink.emit(AppEvent::Status(message.clone()));
                    self.notify_problem("Capture interrupted", message);
                }
                Event::ReplayInfo(info) => {
                    if self.capturing.load(Ordering::Relaxed) {
                        self.sink.emit(AppEvent::ReplayInfo(info));
                    }
                }
                Event::Status(message) => self.publish_status(message),
                Event::StorageBlocked(bytes) => {
                    self.storage_shortfall.store(bytes, Ordering::Release);
                }
                Event::ActionFailed(message) => {
                    let issue = action_failed_issue(&message);
                    let storage = message.contains(nexory_core::STORAGE_LIMIT_REACHED);
                    self.log_issue(issue);
                    self.publish_status(message.clone());
                    if !storage {
                        self.notify_problem("Capture action failed", message);
                    }
                }
                Event::ChooseRecordingMonitor(monitors) => {
                    self.sink.emit(AppEvent::ChooseRecordingMonitor(monitors));
                }
                Event::RecordingStarted => {
                    self.sink.emit(AppEvent::RecordingStarted);
                    self.publish_status("Recording · press the record hotkey to stop".into());
                    self.notify(
                        "Recording started",
                        "Press the record hotkey to stop".into(),
                        None,
                        None,
                    );
                }
                Event::Saved(saved, thumbnail, notice) => {
                    let root = saved.root.clone();
                    let mut batch = vec![(saved, thumbnail, notice)];
                    // Only batch work already waiting, and never cross a root or relay barrier.
                    while batch.len() < 8 {
                        match receiver.try_recv() {
                            Ok(Event::Saved(saved, thumbnail, notice)) if saved.root == root => {
                                batch.push((saved, thumbnail, notice));
                            }
                            Ok(next) => {
                                pending = Some(next);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    self.index_saved(root, batch);
                }
            });
            if let Err(error) = handled {
                self.log_issue(Issue::App);
                eprintln!("Event relay: {error}");
            }
        }
    }

    fn index_saved(&self, root: PathBuf, batch: Vec<(Saved, Option<String>, SavedAs)>) {
        let needs_media = batch.iter().any(|(_, thumbnail, notice)| {
            thumbnail.is_none()
                && matches!(notice, SavedAs::Recording | SavedAs::RecoveredRecording)
        });
        let media = needs_media
            .then(MediaFoundation::start)
            .transpose()
            .ok()
            .flatten();
        let (saves, notices): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .map(|(saved, mut thumbnail, notice)| {
                if thumbnail.is_none()
                    && media.is_some()
                    && matches!(notice, SavedAs::Recording | SavedAs::RecoveredRecording)
                {
                    thumbnail = nexory_core::thumbnail(&root, &saved.path, saved.kind).ok();
                }
                let notice = (saved.path.clone(), thumbnail.clone(), notice);
                ((saved, thumbnail), notice)
            })
            .unzip();
        let errors = {
            let _cache = self.cache_gate.lock();
            let mut library = self.library.lock();
            let active = library.root == root;
            let result = if active {
                library.add_batch(saves)
            } else {
                Library::open(root.clone()).add_batch(saves)
            };
            let mut changes = Vec::new();
            let errors: Vec<_> = match result {
                Ok(updates) => updates
                    .into_iter()
                    .map(|update| match update {
                        Ok(change) => {
                            changes.push(change);
                            None
                        }
                        Err(error) => Some(error.to_string()),
                    })
                    .collect(),
                Err(error) => vec![Some(error.to_string()); notices.len()],
            };
            if active {
                if errors.iter().any(Option::is_some) {
                    self.invalidate_library(true);
                } else {
                    update_catalog(self, &root, changes);
                }
            }
            if !self.library_open.load(Ordering::Acquire) {
                library.release();
            }
            errors
        };
        self.sink.emit(AppEvent::LibraryChanged);
        for ((path, thumbnail, notice), error) in notices.into_iter().zip(errors) {
            let file = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if let Some(error) = error {
                self.log_issue(Issue::Save);
                eprintln!("Updating library for {file}: {error}");
                self.publish_status("Saved. Library update failed.".into());
            } else {
                self.publish_status("Saved".into());
            }
            let preview =
                thumbnail.map(|name| root.join(".nexory-cache/thumbnails").join(name));
            self.notify(notice.title(), file, preview, Some(path));
        }
    }

    /// Whether a game is being captured right now.
    pub fn capturing(&self) -> bool {
        self.capturing.load(Ordering::Relaxed)
    }

    /// Serializes library window open/close with hotkey pausing. Tier 1.
    pub fn lock_library_window(&self) -> TieredGuard<'_, 1, ()> {
        self.window_gate.lock()
    }

    /// Call with [`Self::lock_library_window`] held, before the library window is shown.
    pub fn on_library_opened(&self) {
        self.library_open.store(true, Ordering::Release);
        self.library_window.fetch_add(1, Ordering::AcqRel);
        if let Err(error) = self.set_hotkeys_paused(false) {
            eprintln!("Restoring hotkeys: {error}");
        }
    }

    /// Asks Windows once per session to drop the capture border, then reapplies capture settings.
    pub fn request_borderless_once(&self) {
        static BORDERLESS_REQUEST: Once = Once::new();
        BORDERLESS_REQUEST.call_once(|| match nexory_capture::request_borderless() {
            Ok(true) => {
                let config = self.config.lock();
                if !self.settings_recovery.load(Ordering::Acquire)
                    && config.prepare_output().is_ok()
                    && let Some(engine) = self.engine.lock().as_ref()
                {
                    let _ = engine.configure(config.clone());
                }
            }
            Ok(false) => {}
            Err(error) => eprintln!("Windows capture border permission: {error}"),
        });
    }

    /// Call after the library window is destroyed. Releases its caches in the background.
    pub fn on_library_closed(self: &Arc<Self>) {
        self.library_open.store(false, Ordering::Release);
        let generation = self.library_window.fetch_add(1, Ordering::AcqRel);
        self.cancel_window_upload(generation);
        let service = self.clone();
        std::thread::spawn(move || {
            let _opening = service.window_gate.lock();
            service.release_mic_meter_owner("library");
            if service.library_window.load(Ordering::Acquire) != generation.wrapping_add(1) {
                return;
            }
            if let Err(error) = service.set_hotkeys_paused(false) {
                eprintln!("Restoring hotkeys: {error}");
            }
            service.library.lock().release();
            {
                let mut keys = service.timeline_keys.lock();
                keys.clear();
                keys.0.shrink_to_fit();
            }
            {
                let mut waveforms = service.waveforms.lock();
                waveforms.cached.clear();
                waveforms.cached.0.shrink_to_fit();
            }
            service.catalog.lock().take();
            service.scan_required.store(true, Ordering::Release);
            service.sink.emit(AppEvent::TrimMemory);
        });
    }

    /// Pauses global hotkeys while the user edits shortcuts, or restores them.
    pub fn set_hotkeys_paused(&self, paused: bool) -> Result<()> {
        self.editing_hotkeys.store(paused, Ordering::Release);
        if paused && let Err(error) = self.stop_elevated_hotkeys() {
            self.editing_hotkeys.store(false, Ordering::Release);
            return Err(error);
        }
        let config = self.config.lock();
        let mut hotkeys = self.hotkeys.lock();
        if self.quitting.load(Ordering::Acquire) {
            return Ok(());
        }
        if paused {
            hotkeys.take();
        } else if hotkeys.is_none() && !self.elevated_hotkeys_active.load(Ordering::Acquire) {
            *hotkeys = Some(self.register(&config, false)?);
        }
        Ok(())
    }

    fn start_snip(self: &Arc<Self>) {
        {
            let mut snip = self.snip.lock();
            if !matches!(*snip, Snip::Off) {
                return;
            }
            *snip = Snip::Freezing;
        }
        let service = self.clone();
        std::thread::spawn(move || match freeze_desktop() {
            Ok(desktop) => {
                let (left, top) = (desktop.left, desktop.top);
                let (width, height) = (desktop.image.width(), desktop.image.height());
                *service.snip.lock() = Snip::Ready(Arc::new(desktop));
                service.sink.emit(AppEvent::OpenSnipOverlay {
                    left,
                    top,
                    width,
                    height,
                });
            }
            Err(error) => service.on_snip_failed(&error.to_string()),
        });
    }

    /// Call when the snip overlay could not be opened.
    pub fn on_snip_failed(&self, error: &str) {
        self.log_issue(Issue::Snip);
        self.clear_snip();
        self.publish_status(format!("Snip failed · {error}"));
    }

    /// Call after the snip overlay is destroyed.
    pub fn on_snip_closed(&self) {
        self.clear_snip();
        self.sink.emit(AppEvent::TrimMemory);
    }

    fn clear_snip(&self) {
        *self.snip.lock() = Snip::Off;
    }

    fn snip_desktop(&self) -> Option<Arc<FrozenDesktop>> {
        match &*self.snip.lock() {
            Snip::Ready(desktop) => Some(desktop.clone()),
            _ => None,
        }
    }

    /// Lightweight copy of the flags shown by the bottom capture bar without cloning `Config`.
    pub fn capture_bar_config(&self) -> CaptureBarConfig {
        let config = self.config.lock();
        CaptureBarConfig {
            check_for_updates: config.check_for_updates,
            screenshots_enabled: config.screenshots_enabled,
            snipping_enabled: config.snipping_enabled,
            recording_enabled: config.recording_enabled,
        }
    }

    /// The frozen desktop converted directly to BGRA in one allocation for GPUI `RenderImage`.
    pub fn snip_preview_bgra(&self) -> Option<(u32, u32, Vec<u8>)> {
        let desktop = self.snip_desktop()?;
        let mut bgra = desktop.image.as_raw().to_vec();
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        Some((desktop.image.width(), desktop.image.height(), bgra))
    }

    /// Crops the snip selection, closes the overlay, then copies and saves the image. Blocking.
    pub fn finish_snip(&self, x: u32, y: u32, width: u32, height: u32) -> Result<()> {
        let cropped = {
            let mut snip = self.snip.lock();
            let Snip::Ready(desktop) = &*snip else {
                return Err("Snip image is unavailable".into());
            };
            if width == 0
                || height == 0
                || x.saturating_add(width) > desktop.image.width()
                || y.saturating_add(height) > desktop.image.height()
            {
                return Err("Invalid selection".into());
            }
            let cropped = image::imageops::crop_imm(&desktop.image, x, y, width, height).to_image();
            *snip = Snip::Saving;
            cropped
        };
        self.sink.emit(AppEvent::CloseSnipOverlay);
        let copied = nexory_core::copy_image(&cropped);
        let _operation = self.library_operations.lock();
        let config = self.config.lock().clone();
        match crate::recorder::save_still(&config, cropped, "Snip") {
            Ok(saved) => {
                crate::recorder::publish_saved(&self.events, saved, SavedAs::Snip);
                if let Err(error) = copied {
                    self.log_issue(Issue::Clipboard);
                    let _ = self.events.send(Event::Status(format!(
                        "Snip saved. Couldn’t copy it to the clipboard: {error}"
                    )));
                }
            }
            Err(error) => {
                self.log_issue(Issue::Snip);
                if let Some(limit) = error.downcast_ref::<nexory_core::StorageLimit>() {
                    self.storage_shortfall.store(limit.0, Ordering::Release);
                }
                eprintln!("Saving snip: {error}");
                self.publish_status(format!(
                    "{} {}",
                    if copied.is_ok() {
                        "Snip copied."
                    } else {
                        "Snip couldn’t be copied or saved."
                    },
                    crate::recorder::save_error(&*error, &config.output)
                ));
            }
        }
        Ok(())
    }

    /// Stores the monitors for the picker about to open. Returns the picker height in logical
    /// pixels.
    pub fn prepare_recording_monitors(&self, monitors: Vec<RecordingMonitor>) -> f64 {
        let mic_extra = if self.config.lock().microphone {
            76.0
        } else {
            0.0
        };
        let height = 105.0 + 42.0 * (monitors.len().min(6) as f64) + mic_extra;
        *self.recording_monitors.lock() = monitors;
        height
    }

    /// Call when the monitor picker could not be opened.
    pub fn on_recording_monitors_failed(&self, error: &str) {
        self.recording_monitors.lock().clear();
        self.log_issue(Issue::Recording);
        self.publish_status(format!("Could not open the monitor picker: {error}"));
    }

    /// The monitors the open picker offers.
    pub fn recording_monitors(&self) -> Vec<RecordingMonitor> {
        self.recording_monitors.lock().clone()
    }

    /// Ends the monitor picker session, returning the chosen monitor's display.
    pub fn select_recording_monitor(&self, number: Option<usize>) -> Result<Option<DisplayTarget>> {
        self.release_mic_meter_owner("record-monitor");
        let mut monitors = self.recording_monitors.lock();
        let display = number
            .map(|number| {
                monitors
                    .iter()
                    .find(|monitor| monitor.number == number)
                    .map(|monitor| monitor.target.clone())
                    .ok_or("That monitor is not available.")
            })
            .transpose()?;
        monitors.clear();
        Ok(display)
    }

    /// Starts recording `display` after the picker closed.
    pub fn record_monitor(&self, display: DisplayTarget) {
        if self.quitting.load(Ordering::Acquire) || self.settings_recovery.load(Ordering::Acquire) {
            return;
        }
        let result = self
            .engine
            .lock()
            .as_ref()
            .ok_or_else(|| "Recorder is offline".into())
            .and_then(|engine| engine.record_monitor(display));
        if let Err(error) = result {
            self.log_issue(Issue::Recording);
            self.publish_status(error.to_string());
        }
    }

    /// Call after the monitor picker is destroyed.
    pub fn on_record_monitor_closed(&self) {
        self.recording_monitors.lock().clear();
        self.release_mic_meter_owner("record-monitor");
        self.sink.emit(AppEvent::TrimMemory);
    }

    /// Opens a library media file (clip, image, or thumbnail). Blocking.
    ///
    /// Returns `None` when the file is missing, not supported media, or the library folder changed
    /// since `generation`.
    pub fn open_media(&self, generation: u64, path: &str, thumbnail: bool) -> Option<fs::File> {
        let current = || generation == self.media_generation.load(Ordering::Acquire);
        let target = {
            let library = self.library.lock();
            if !current() {
                return None;
            }
            library.preview_target(path, thumbnail).ok()?
        };
        // The library lock is released before any file system call.
        let (path, file) = nexory_core::open_library_preview(&target).ok()?;
        let ext = path.extension()?.to_str()?;
        let supported = ext.eq_ignore_ascii_case("mp4")
            || ext.eq_ignore_ascii_case("webp")
            || ext.eq_ignore_ascii_case("png")
            || ext.eq_ignore_ascii_case("jpg")
            || ext.eq_ignore_ascii_case("jpeg");
        (supported && current()).then_some(file)
    }
}

fn elevated_phase_after_attempt(declined: bool, game_alive: bool) -> ElevatedPhase {
    match (declined, game_alive) {
        (true, true) => ElevatedPhase::Declined,
        (false, true) => ElevatedPhase::Retry,
        (_, false) => ElevatedPhase::Unavailable,
    }
}

pub(crate) fn action_failed_issue(message: &str) -> Issue {
    if message.contains(nexory_core::STORAGE_LIMIT_REACHED) {
        Issue::Storage
    } else if message.starts_with("Desktop recording")
        || message.starts_with("Recording stopped:")
        || message.starts_with("Recording recovery failed:")
    {
        Issue::Recording
    } else {
        Issue::Save
    }
}
