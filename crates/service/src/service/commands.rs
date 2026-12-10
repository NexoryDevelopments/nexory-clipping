//! Request handlers behind the frontend commands. All of them block; run them off the UI thread.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use nexory_core::{
    Config, FileRevision, Kind, Library, Result, Saved, copy_file, data_dir, media_path,
    relative_name, set_startup, unique_path,
};
use nexory_encode::MediaFoundation;
use serde::{Deserialize, Serialize};

use super::{AppService, MicMeter, WorkSlot};
use crate::catalog_query::update_catalog_entry;
use crate::diagnostics::Issue;
use crate::events::{AppEvent, CaptureStatus, ImportProgress};
use crate::lock::TieredMutex;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct MicMeterSample {
    pub level: f32,
    pub silent_seconds: u64,
    pub active: bool,
}

#[derive(Debug, Serialize)]
pub struct UploadReply {
    pub url: Option<String>,
    pub warning: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchCheck {
    CheckForUpdates,
    RefreshDiscordCatalog,
}

#[derive(Serialize)]
pub struct DiskSpace {
    pub path: PathBuf,
    pub free: u64,
    pub total: u64,
    pub storage_used: u64,
    pub storage_limit_gb: Option<u32>,
    pub spool: Option<PathBuf>,
    pub spool_free: Option<u64>,
}

#[derive(Serialize)]
pub struct LanguagePack {
    pub locale: String,
    pub name: String,
    pub messages: std::collections::BTreeMap<String, String>,
}

#[derive(Serialize)]
pub struct MedalImport {
    imported: usize,
    skipped: usize,
    failed: Vec<String>,
}

impl MedalImport {
    pub fn imported(&self) -> usize {
        self.imported
    }

    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// Files that could not be imported.
    pub fn failed(&self) -> &[String] {
        &self.failed
    }
}

#[derive(Serialize)]
pub struct SettingsSave {
    config: Config,
    move_message: Option<String>,
    move_retry: bool,
    capture_message: Option<String>,
    capture_pending: bool,
}

impl SettingsSave {
    /// The settings as saved, after validation normalized them.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// What happened to the capture engine and the media move, one line each.
    pub fn messages(&self) -> impl Iterator<Item = &str> {
        self.capture_message
            .iter()
            .chain(&self.move_message)
            .map(String::as_str)
    }

    /// Whether capture has not confirmed the new settings.
    pub fn capture_pending(&self) -> bool {
        self.capture_pending
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct PendingMove {
    from: PathBuf,
    to: PathBuf,
}

#[derive(Clone, Debug, Serialize)]
pub struct StorageClip {
    #[serde(flatten)]
    pub entry: nexory_core::Entry,
    pub revision: String,
    pub media_path: PathBuf,
    pub media_generation: u64,
}

#[derive(Serialize)]
pub struct TrimSave {
    pub file: String,
    pub indexed: bool,
}

pub(super) fn load_pending_move(data: &Path) -> Option<PendingMove> {
    let marker = data.join("pending-media-move.json");
    let read = fs::read(marker).ok()?;
    serde_json::from_slice::<PendingMove>(&read)
        .ok()
        .filter(|job| job.from.is_absolute() && job.to.is_absolute())
}

fn write_pending_move(job: Option<&PendingMove>) -> Result<()> {
    let marker = data_dir()?.join("pending-media-move.json");
    if let Some(job) = job {
        nexory_core::atomic_write(&marker, &serde_json::to_vec(job)?)
    } else {
        match fs::remove_file(marker) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn shortcut_settings_changed(current: &Config, next: &Config) -> bool {
    current.hotkeys != next.hotkeys
        || current.extra_replays != next.extra_replays
        || current.recording_hotkeys != next.recording_hotkeys
        || current.screenshots_enabled != next.screenshots_enabled
        || current.snipping_enabled != next.snipping_enabled
        || current.recording_enabled != next.recording_enabled
}

pub(super) fn validate_move_paths_before_prepare(
    old_output: &Path,
    new_output: &Path,
    has_pending_move: bool,
) -> Result<()> {
    if has_pending_move {
        return Err("Retry or dismiss the previous file move first.".into());
    }
    Library::check_move_paths(old_output, new_output)?;
    Ok(())
}

pub(super) fn record_upload_url(recorded: &mut std::collections::BTreeSet<String>, url: &str) {
    if recorded.len() >= 256 {
        recorded.pop_first();
    }
    recorded.insert(url.to_owned());
}

// Only links an upload actually returned may be copied; frontend input is not trusted.
pub(super) fn returned_link_allowed(
    recorded: &TieredMutex<4, std::collections::BTreeSet<String>>,
    library: &TieredMutex<3, Library>,
    url: &str,
) -> bool {
    recorded.lock().contains(url) || library.lock().has_upload_url(url)
}

pub(super) fn replace_clip(input: &Path, staged: &Path, backup: &Path) -> Result<()> {
    use windows::Win32::Storage::FileSystem::{REPLACE_FILE_FLAGS, ReplaceFileW};
    use windows::core::HSTRING;

    let input = HSTRING::from(input.as_os_str());
    let staged = HSTRING::from(staged.as_os_str());
    let backup_name = HSTRING::from(backup.as_os_str());
    for attempt in 0..=10 {
        match unsafe {
            ReplaceFileW(
                &input,
                &staged,
                &backup_name,
                REPLACE_FILE_FLAGS(0),
                None,
                None,
            )
        } {
            Ok(()) => return Ok(()),
            Err(error)
                if attempt < 10 && matches!(error.code().0 as u32, 0x80070005 | 0x80070020) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(error) if backup.exists() => {
                return Err(format!(
                    "Could not replace clip: {error}. Original preserved at {}",
                    backup.display()
                )
                .into());
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err("Could not replace clip".into())
}

/// Language packs shipped in the `languages` folder next to the executable.
pub fn read_language_packs() -> Result<Vec<LanguagePack>> {
    use std::io::Read;

    let exe = std::env::current_exe()?;
    let folder = exe
        .parent()
        .ok_or("Missing application folder")?
        .join("languages");
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut files: Vec<_> = entries.filter_map(|entry| entry.ok()).collect();
    files.sort_by_key(|entry| entry.file_name());
    let mut packs = Vec::new();
    for entry in files {
        let path = entry.path();
        let Some(locale) = path.file_stem().and_then(|name| name.to_str()) else {
            continue;
        };
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            || !locale.split('-').all(|part| {
                (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
            })
            || locale.len() > 40
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        const MAX_PACK_BYTES: u64 = 512 * 1024;
        let mut bytes = Vec::new();
        if file
            .take(MAX_PACK_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_PACK_BYTES
        {
            continue;
        }
        #[derive(serde::Deserialize)]
        struct PackFile {
            name: String,
            messages: std::collections::BTreeMap<String, String>,
        }
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        if let Ok(pack) = serde_json::from_slice::<PackFile>(bytes)
            && !pack.name.trim().is_empty()
        {
            packs.push(LanguagePack {
                locale: locale.into(),
                name: pack.name,
                messages: pack.messages,
            });
        }
    }
    Ok(packs)
}

impl AppService {
    pub fn status(&self) -> CaptureStatus {
        self.capture_status.lock().clone()
    }

    pub fn settings(&self) -> Config {
        self.config.lock().clone()
    }

    pub fn build_info(&self) -> crate::updates::BuildInfo {
        self.updates.info()
    }

    pub fn open_update_release(&self) -> Result<()> {
        if !self.config.lock().check_for_updates {
            return Err("Update checks are disabled.".into());
        }
        self.updates.open_release()
    }

    pub fn settings_recovery_required(&self) -> bool {
        self.settings_recovery.load(Ordering::Acquire)
    }

    /// Asks the recorder for fresh replay info. Returns whether a game is being captured.
    pub fn inspect_replay(&self) -> bool {
        let active = self.capturing.load(Ordering::Relaxed);
        if active && let Some(engine) = self.engine.lock().as_ref() {
            engine.inspect_replay();
        }
        active
    }

    pub fn open_discord_catalog(&self) -> Result<()> {
        crate::native::open_https_url("https://discord.com/api/v10/applications/detectable")
    }

    pub fn open_upload_docs(&self, provider: &str) -> Result<()> {
        let url = match provider {
            "fivemanage" => "https://docs.fivemanage.com/",
            "r2" => "https://developers.cloudflare.com/r2/get-started/",
            _ => return Err("No setup guide for this provider.".into()),
        };
        crate::native::open_https_url(url)
    }

    pub fn report_playback_error(&self) {
        self.log_issue(Issue::Playback);
    }

    pub fn copy_diagnostics(&self, text: &str) -> Result<()> {
        if text.len() > 131_072 {
            return Err("Diagnostics text is too large.".into());
        }
        nexory_core::copy_text(text)
    }

    /// Writes the redacted diagnostic bundle to `%LOCALAPPDATA%\Nexory\exports`, selects it in
    /// Explorer and returns its file name.
    pub fn export_diagnostics_bundle(&self) -> Result<String> {
        let config = self.config.lock().clone();
        let entries = self.library.lock().indexed_entries();
        let library = crate::diagnostics::LibrarySummary::new(&entries, config.storage_limit_gb);
        let issues = crate::diagnostics::list()?;
        let data = data_dir()?;
        let bundle =
            crate::diagnostics::build_bundle(&config, library, issues, &data.join("crash.log"));
        let path = crate::diagnostics::export_bundle(&data.join("exports"), &bundle)?;
        // The bundle is already saved; a failed Explorer launch should not report a failed export.
        if let Err(error) = crate::native::reveal_in_explorer(&path) {
            eprintln!("Showing diagnostic bundle: {error}");
        }
        Ok(path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default())
    }

    pub fn open_microphone_privacy_settings(&self) -> Result<()> {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::w;

        let _com = crate::native::StaComGuard::init()?;
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                w!("ms-settings:privacy-microphone"),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if (result.0 as isize) <= 32 {
            Err(format!(
                "Could not open Windows microphone privacy settings (code {})",
                result.0 as isize
            )
            .into())
        } else {
            Ok(())
        }
    }

    pub fn set_launch_check(&self, check: LaunchCheck, enabled: bool) -> Result<()> {
        let mut config = self.config.lock();
        if self.settings_recovery.load(Ordering::Acquire) {
            return Err("Review and save your settings before changing launch checks.".into());
        }
        let mut updated = config.clone();
        let setting = match check {
            LaunchCheck::CheckForUpdates => &mut updated.check_for_updates,
            LaunchCheck::RefreshDiscordCatalog => &mut updated.refresh_discord_catalog,
        };
        if *setting != enabled {
            *setting = enabled;
            updated.save()?;
            *config = updated;
        }
        Ok(())
    }

    pub fn disk_space(&self) -> Result<DiskSpace> {
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        use windows::core::HSTRING;

        fn space(path: &Path) -> Result<(u64, u64)> {
            let (mut free, mut total) = (0, 0);
            let directory = path
                .ancestors()
                .find(|directory| directory.is_dir())
                .ok_or("The output drive is unavailable")?;
            unsafe {
                GetDiskFreeSpaceExW(
                    &HSTRING::from(directory.as_os_str()),
                    Some(&mut free),
                    Some(&mut total),
                    None,
                )?;
            }
            Ok((free, total))
        }
        let (path, disk_mode, storage_limit_gb) = {
            let config = self.config.lock();
            (
                config.output.clone(),
                config.buffer_mode == nexory_core::BufferMode::Disk,
                config.storage_limit_gb,
            )
        };
        let (free, total) = space(&path)?;
        let spool = disk_mode
            .then(|| data_dir().map(|path| path.join("replay")))
            .transpose()?;
        let spool_free = spool
            .as_deref()
            .and_then(|path| space(path).ok().map(|(free, _)| free));
        const STORAGE_USED_CACHE_TTL: Duration = Duration::from_secs(120);
        let storage_used = if storage_limit_gb.is_some() {
            let version = self.library_version.load(Ordering::Acquire);
            let cached = self.storage_used_cache.lock().as_ref().and_then(
                |(root, cached_version, cached_at, bytes)| {
                    (*root == path
                        && *cached_version == version
                        && cached_at.elapsed() < STORAGE_USED_CACHE_TTL)
                        .then_some(*bytes)
                },
            );
            match cached {
                Some(bytes) => bytes,
                None => {
                    let measured_at = std::time::Instant::now();
                    let known_flat = {
                        let library = self.library.lock();
                        (library.root == path)
                            .then(|| library.managed_flat_files())
                            .flatten()
                    };
                    let bytes = Library::open(path.clone())
                        .storage_used_with_known_flat(known_flat.as_ref())?;
                    let same_output = self.config.lock().output == path;
                    if same_output && self.library_version.load(Ordering::Acquire) == version {
                        *self.storage_used_cache.lock() =
                            Some((path.clone(), version, measured_at, bytes));
                    }
                    bytes
                }
            }
        } else {
            0
        };
        Ok(DiskSpace {
            path,
            free,
            total,
            storage_used,
            storage_limit_gb,
            spool,
            spool_free,
        })
    }

    /// Starts or joins the microphone level meter for the frontend view `owner`.
    pub fn mic_meter_start(&self, owner: &str) -> nexory_capture::MicrophoneHealth {
        let health = nexory_capture::check_microphone_health();
        if health.access_denied || !health.available {
            self.release_mic_meter_owner(owner);
            return health;
        }
        let Ok(device_id) = nexory_capture::AudioInput::default_device_id(false) else {
            self.release_mic_meter_owner(owner);
            return health;
        };
        let (generation, stale) = {
            let mut slot = self.mic_meter.lock();
            if self.quitting.load(Ordering::Acquire) {
                return health;
            }
            let generation = slot.register_owner(owner);
            if let Some(meter) = slot.meter.as_mut()
                && meter.device_id == device_id
                && !meter.input.needs_reopen()
            {
                return health;
            }
            (generation, slot.meter.take())
        };
        drop(stale);
        if let Ok(input) = nexory_capture::AudioInput::open(&device_id, false) {
            let candidate = MicMeter {
                input,
                device_id,
                silent_since: None,
            };
            let to_drop = {
                let mut slot = self.mic_meter.lock();
                slot.install(
                    owner,
                    generation,
                    self.quitting.load(Ordering::Acquire),
                    candidate,
                )
            };
            drop(to_drop);
        }
        health
    }

    pub fn mic_meter_read(&self) -> MicMeterSample {
        let silent = MicMeterSample {
            level: 0.0,
            silent_seconds: 0,
            active: false,
        };
        let mut dead = None;
        let sample = {
            let mut slot = self.mic_meter.lock();
            let Some(meter) = slot.meter.as_mut() else {
                return silent;
            };
            if meter.input.needs_reopen() {
                dead = slot.meter.take();
                silent
            } else {
                let alive = meter
                    .input
                    .drain::<std::convert::Infallible>(usize::MAX, |_| Ok(()))
                    .unwrap_or(false);
                if !alive {
                    dead = slot.meter.take();
                    silent
                } else {
                    let level = meter.input.peak_rms();
                    let now = std::time::Instant::now();
                    let silent_seconds = if level == 0.0 {
                        let since = *meter.silent_since.get_or_insert(now);
                        now.saturating_duration_since(since).as_secs()
                    } else {
                        meter.silent_since = None;
                        0
                    };
                    MicMeterSample {
                        level,
                        silent_seconds,
                        active: true,
                    }
                }
            }
        };
        drop(dead);
        sample
    }

    pub fn mic_meter_stop(&self, owner: &str) {
        self.release_mic_meter_owner(owner);
    }

    pub fn add_game(&self, hwnd: usize, pid: u32) -> Result<()> {
        let reply = self
            .engine
            .lock()
            .as_ref()
            .ok_or("Recorder is offline")?
            .add_game(hwnd, pid)?;
        reply.recv()?
    }

    /// Shows a folder picker owned by window `hwnd`.
    pub fn choose_output_folder(&self, hwnd: usize, initial: &Path) -> Result<Option<PathBuf>> {
        crate::native::choose_path(hwnd, initial, true)
    }

    pub fn import_medal(&self, source: &Path) -> Result<MedalImport> {
        let _operation = self
            .library_operations
            .try_lock()
            .ok_or("Another library operation is in progress.")?;
        let config = self.config.lock().clone();
        let mut last = std::time::Instant::now();
        let result = Library::open(config.output).import_medal(
            source,
            config.storage_limit_gb,
            |done, total| {
                if done == 0 || done == total || last.elapsed().as_millis() >= 100 {
                    self.sink
                        .emit(AppEvent::MedalImportProgress(ImportProgress {
                            done,
                            total,
                        }));
                    last = std::time::Instant::now();
                }
            },
        );
        super::log_issues(
            &*self.sink,
            Issue::Import,
            result.as_ref().map_or(1, |(_, _, failed)| failed.len()),
        );
        let (imported, skipped, failed) = result?;
        if imported != 0 {
            self.invalidate_library(true);
            self.sink.emit(AppEvent::LibraryChanged);
        }
        Ok(MedalImport {
            imported,
            skipped,
            failed,
        })
    }

    /// Saves a copy of a library file where the user picks, with a dialog owned by `hwnd`.
    pub fn download_clip(&self, hwnd: usize, file: &str) -> Result<()> {
        let (source_path, original, root) = {
            let library = self.library.lock();
            let (path, entry, _) = library.open_indexed(file)?;
            (path, entry, library.root.clone())
        };
        if let Some(target) = crate::native::choose_path(hwnd, &source_path, false)? {
            let mut source = {
                let library = self.library.lock();
                let (_, current, source) = library.open_indexed(file)?;
                if library.root != root
                    || current.revision() != original.revision()
                    || current.size != original.size
                {
                    return Err("The clip changed while choosing a destination.".into());
                }
                source
            };
            nexory_core::download_file(&mut source, &target)?;
            self.storage_used_cache.lock().take();
        }
        Ok(())
    }

    fn move_library(&self, from: PathBuf, to: PathBuf) -> (String, bool) {
        let (reply, flushed) = mpsc::channel();
        if self
            .events
            .send(crate::recorder::Event::RelayBarrier(reply))
            .is_err()
            || flushed.recv_timeout(Duration::from_secs(3)).is_err()
        {
            self.log_issue(Issue::Move);
            *self.pending_move.lock() = Some(PendingMove { from, to });
            return (
                "The library is still receiving saved clips. Retry the move when it is ready."
                    .into(),
                true,
            );
        }
        let mut last = std::time::Instant::now();
        let max_gb = self.config.lock().storage_limit_gb;
        // Core locks the gate itself, so this path is not tier-tracked: it holds only tier 1 here.
        let result = Library::open(from.clone()).move_media_to_with_progress(
            &mut Library::open(to.clone()),
            max_gb,
            self.cache_gate.raw(),
            || {
                self.library.lock().release();
            },
            |done, total| {
                if done == 0 || done == total || last.elapsed().as_millis() >= 100 {
                    self.sink
                        .emit(AppEvent::MediaMoveProgress(ImportProgress { done, total }));
                    last = std::time::Instant::now();
                }
            },
        );
        self.invalidate_library(true);
        self.sink.emit(AppEvent::LibraryChanged);
        let (mut message, mut retry) = match result {
            Ok((moved, failed)) if failed.is_empty() => (format!("Moved {moved} files."), false),
            Ok((moved, failed)) => (
                format!("Moved {moved} files. Couldn’t move:\n{}", failed.join("\n")),
                true,
            ),
            Err(error) => (format!("Couldn’t finish moving files: {error}"), true),
        };
        if !retry && let Err(error) = write_pending_move(None) {
            message.push_str(&format!(" Couldn’t clear the retry entry: {error}"));
            retry = true;
        }
        if retry {
            self.log_issue(Issue::Move);
        }
        *self.pending_move.lock() = retry.then_some(PendingMove { from, to });
        (message, retry)
    }

    pub fn pending_media_move(&self) -> Option<String> {
        self.pending_move
            .lock()
            .as_ref()
            .map(|job| format!("{} → {}", job.from.display(), job.to.display()))
    }

    pub fn retry_media_move(&self) -> Result<(String, bool)> {
        let _operation = self.library_operations.lock();
        let job = self
            .pending_move
            .lock()
            .clone()
            .ok_or("No media move to retry")?;
        let config = self.config.lock().clone();
        if !Library::check_move_paths(&job.to, &config.output)? {
            return Err(
                "Set the output folder to the pending destination before retrying the move.".into(),
            );
        }
        let applied = self
            .engine
            .lock()
            .as_ref()
            .ok_or("Recorder is offline")?
            .configure(config)?;
        applied.recv_timeout(Duration::from_secs(8))??;
        Ok(self.move_library(job.from, job.to))
    }

    pub fn dismiss_media_move(&self) -> Result<()> {
        let _operation = self.library_operations.lock();
        write_pending_move(None)?;
        self.pending_move.lock().take();
        Ok(())
    }

    pub fn save_settings(
        &self,
        mut config: Config,
        move_media: Option<bool>,
    ) -> Result<SettingsSave> {
        config.validate()?;
        let _operation = self.library_operations.lock();
        let (old_output, shortcuts_changed) = {
            let current = self.config.lock();
            (
                current.output.clone(),
                shortcut_settings_changed(&current, &config),
            )
        };
        let moving = old_output != config.output && move_media == Some(true);
        if moving {
            validate_move_paths_before_prepare(
                &old_output,
                &config.output,
                self.pending_move.lock().is_some(),
            )?;
        }
        config.prepare_output()?;
        if moving && old_output.try_exists()? {
            Library::check_move_paths(&old_output, &config.output)?;
        }
        if shortcuts_changed {
            self.stop_elevated_hotkeys()?;
        }
        let mut current = self.config.lock();
        let mut hotkeys = self.hotkeys.lock();
        let replace_keys = shortcut_settings_changed(&current, &config)
            || (hotkeys.is_none() && !self.elevated_hotkeys_active.load(Ordering::Acquire));
        if replace_keys {
            hotkeys.take();
            match self.register(&config, true) {
                Ok(new) => *hotkeys = Some(new),
                Err(error) => {
                    *hotkeys = self.register(&current, false).ok();
                    return Err(error);
                }
            }
        }
        let change_startup = config.start_with_windows != current.start_with_windows;
        let result = (|| {
            let engine = self.engine.lock();
            let engine = engine.as_ref().ok_or("Recorder is offline")?;
            engine.check_online()?;
            if change_startup {
                set_startup(config.start_with_windows)?;
            }
            if moving {
                write_pending_move(Some(&PendingMove {
                    from: old_output.clone(),
                    to: config.output.clone(),
                }))?;
            }
            if let Err(error) = config.save() {
                if moving {
                    let _ = write_pending_move(None);
                }
                return Err(error);
            }
            match engine.configure(config.clone()) {
                Ok(applied) => Ok(applied),
                Err(error) => {
                    if moving {
                        let _ = write_pending_move(None);
                    }
                    current.save().map_err(|rollback| {
                        format!("{error}. Couldn’t restore previous settings: {rollback}")
                    })?;
                    Err(error)
                }
            }
        })();
        let applied = match result {
            Ok(applied) => applied,
            Err(error) => {
                if replace_keys {
                    hotkeys.take();
                    *hotkeys = self.register(&current, false).ok();
                }
                if change_startup {
                    let _ = set_startup(current.start_with_windows);
                }
                return Err(error);
            }
        };
        let new_output = config.output != old_output;
        *current = config.clone();
        self.settings_recovery.store(false, Ordering::Release);
        // `library` shares tier 3 with `hotkeys`; `library_operations` still serializes this swap.
        drop(hotkeys);
        drop(current);
        if new_output {
            let mut library = self.library.lock();
            *library = Library::open(config.output.clone());
            self.media_generation.fetch_add(1, Ordering::Release);
            self.invalidate_library(true);
        }
        let applied = applied.recv_timeout(Duration::from_secs(8));
        let capture_pending = !matches!(&applied, Ok(Ok(_)));
        if capture_pending {
            self.log_issue(Issue::Capture);
        }
        let capture_message = match applied {
            Ok(Ok(true)) => Some("Capture restarted. Replay is warming up again.".into()),
            Ok(Ok(false)) => None,
            Ok(Err(error)) => Some(format!("Settings saved, but capture could not apply them: {error}")),
            Err(_) => Some("Settings saved. The recorder has not confirmed the changes. Quit Nexory to stop capture if you need it to stop now.".into()),
        };
        let (message, move_retry) = if moving && capture_pending {
            *self.pending_move.lock() = Some(PendingMove {
                from: old_output,
                to: config.output.clone(),
            });
            ("The recorder has not released the old output folder. Retry the move after capture restarts.".into(), true)
        } else if moving {
            self.move_library(old_output, config.output.clone())
        } else {
            (String::new(), self.pending_move.lock().is_some())
        };
        Ok(SettingsSave {
            config,
            move_message: (!message.is_empty()).then_some(message),
            move_retry,
            capture_message,
            capture_pending,
        })
    }

    pub fn edit(&self, file: &str, title: String, game: String) -> Result<()> {
        let _cache = self.cache_gate.lock();
        let mut library = self.library.lock();
        let previous = library.indexed_entry(file).cloned();
        let result = library.edit(file, title, game);
        if result.is_ok() {
            update_catalog_entry(self, &library, file, previous);
        } else {
            self.invalidate_library(true);
        }
        result
    }

    pub fn set_favorite(&self, file: &str, revision: &str, favorite: bool) -> Result<()> {
        let _cache = self.cache_gate.lock();
        let mut library = self.library.lock();
        let previous = library.indexed_entry(file).cloned();
        let result = library.set_favorite(file, revision, favorite);
        if result.is_ok() {
            update_catalog_entry(self, &library, file, previous);
        } else {
            self.invalidate_library(true);
        }
        result
    }

    fn saved_upload_url(&self, file: &str) -> Result<String> {
        let library = self.library.lock();
        let entry = library.indexed_entry(file).ok_or("Clip is missing")?;
        if !entry.cloud_only {
            library.upload_entry(file)?;
        }
        entry
            .upload_url
            .clone()
            .ok_or_else(|| "This clip has no upload link".into())
    }

    pub fn copy_upload_link(&self, file: &str) -> Result<()> {
        nexory_core::copy_text(&self.saved_upload_url(file)?)
    }

    pub fn open_uploaded_clip(&self, file: &str) -> Result<()> {
        crate::native::open_https_url(&self.saved_upload_url(file)?)
    }

    pub fn upload_settings(&self) -> Result<crate::upload::UploadSettingsView> {
        crate::upload::settings_view()
    }

    pub fn save_upload_settings(
        &self,
        config: serde_json::Value,
        clear: &[String],
    ) -> Result<crate::upload::UploadSettingsView> {
        let config =
            serde_json::from_value(config).map_err(|_| "Invalid upload settings fields.")?;
        crate::upload::save(config, clear)?;
        crate::upload::settings_view()
    }

    pub fn upload_clip(&self, file: &str, size: u64, mtime: &str) -> Result<UploadReply> {
        static TRANSFER: AtomicBool = AtomicBool::new(false);
        let _transfer = WorkSlot::take(&TRANSFER)?;
        let generation = self.library_window.load(Ordering::Acquire);
        let cancelled = Arc::new(AtomicBool::new(false));
        *self.upload_cancel.lock() = Some((generation, cancelled.clone()));
        let result = self.upload_indexed(file, size, mtime, generation, &cancelled);
        self.upload_cancel.lock().take();
        if result.as_ref().is_ok_and(|reply| reply.warning.is_some())
            || result.as_ref().is_err_and(|error| {
                !matches!(
                    error.to_string().as_str(),
                    "Upload canceled" | "Library window closed"
                )
            })
        {
            self.log_issue(Issue::Upload);
        }
        result
    }

    fn upload_indexed(
        &self,
        file: &str,
        size: u64,
        mtime: &str,
        generation: u64,
        cancelled: &AtomicBool,
    ) -> Result<UploadReply> {
        if generation != self.library_window.load(Ordering::Acquire) {
            return Err("Library window closed".into());
        }
        let (root, original, source) = {
            let library = self.library.lock();
            let (_, entry, source) = library.open_indexed(file)?;
            if entry.kind != Kind::Clip || entry.size != size || entry.revision() != mtime {
                return Err("The clip changed. Refresh the library and try again.".into());
            }
            if let Some(url) = entry.upload_url {
                return Ok(UploadReply {
                    url: Some(url),
                    warning: None,
                });
            }
            (library.root.clone(), entry, source)
        };
        let config = crate::upload::load()?.resolve()?;
        let revision = original.upload_identity(&root);
        let url = match crate::upload::send(&config, source, &revision, cancelled)? {
            crate::upload::UploadOutcome::Linked(url) => {
                record_upload_url(&mut self.recorded_upload_urls.lock(), &url);
                url
            }
            crate::upload::UploadOutcome::AcceptedWithoutLink(error) => {
                return Ok(UploadReply {
                    url: None,
                    warning: Some(format!(
                        "The server accepted the clip. No link was returned: {error}. Check your storage before retrying."
                    )),
                });
            }
            crate::upload::UploadOutcome::Unknown(error) => {
                return Ok(UploadReply {
                    url: None,
                    warning: Some(format!(
                        "Upload outcome is unknown. Check your storage before retrying. {error}"
                    )),
                });
            }
        };
        let _cache = self.cache_gate.lock();
        let mut library = self.library.lock();
        let result = if library.root == root {
            let previous = library.indexed_entry(file).cloned();
            let result = library.set_upload_url(file, &original, url.clone());
            if result.is_ok() {
                update_catalog_entry(self, &library, file, previous);
            } else {
                self.invalidate_library(true);
            }
            result
        } else {
            Library::open(root).set_upload_url(file, &original, url.clone())
        };
        if let Err(error) = result {
            return Ok(UploadReply {
                url: Some(url),
                warning: Some(format!(
                    "Upload succeeded. Copy the link now because it couldn’t be saved: {error}"
                )),
            });
        }
        if !self.library_open.load(Ordering::Acquire) {
            library.release();
        } else {
            drop(library);
            self.sink.emit(AppEvent::LibraryChanged);
        }
        Ok(UploadReply {
            url: Some(url),
            warning: None,
        })
    }

    pub(super) fn cancel_window_upload(&self, generation: u64) {
        if let Some((owner, cancelled)) = self.upload_cancel.lock().as_ref()
            && *owner == generation
        {
            cancelled.store(true, Ordering::Release);
        }
    }

    pub fn cancel_upload(&self) {
        self.cancel_window_upload(self.library_window.load(Ordering::Acquire));
    }

    pub fn copy_returned_link(&self, url: &str) -> Result<()> {
        if url.len() > 8192 || !url.starts_with("https://") {
            return Err("Invalid upload link".into());
        }
        if !returned_link_allowed(&self.recorded_upload_urls, &self.library, url) {
            return Err("This link was not returned by an upload".into());
        }
        nexory_core::copy_text(url)
    }

    pub fn storage_clips(&self) -> Result<Vec<StorageClip>> {
        let (mut entries, root, generation) = {
            let library = self.library.lock();
            library.check_index()?;
            (
                library.indexed_entries(),
                library.root.clone(),
                self.media_generation.load(Ordering::Relaxed),
            )
        };
        entries.retain(|entry| entry.kind == Kind::Clip && !entry.cloud_only);
        entries.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.file.cmp(&b.file)));
        Ok(entries
            .into_iter()
            .map(|entry| StorageClip {
                revision: entry.revision(),
                media_path: root.join(&entry.file),
                media_generation: generation,
                entry,
            })
            .collect())
    }

    pub fn file_action(&self, action: &str, file: &str) -> Result<()> {
        let (path, _, _lease) = self.library.lock().open_indexed(file)?;
        match action {
            "copy" => copy_file(&path)?,
            "folder" => crate::native::reveal_in_explorer(&path)?,
            _ => return Err("Unknown file action".into()),
        }
        Ok(())
    }

    pub fn delete_files(&self, files: &[FileRevision], generation: u64) -> Result<Vec<String>> {
        static BUSY: AtomicBool = AtomicBool::new(false);
        if files.len() > 128 {
            return Err("Delete at most 128 files per request.".into());
        }
        let _job = WorkSlot::take(&BUSY)?;
        let _cache = self.cache_gate.lock();
        let mut library = self.library.lock();
        if generation != self.media_generation.load(Ordering::Relaxed) {
            return Err("The library folder changed. Refresh and select the files again.".into());
        }
        let result = library.delete_files(files);
        super::log_issues(
            &*self.sink,
            Issue::Delete,
            result.as_ref().map_or(1, Vec::len),
        );
        self.invalidate_library(result.is_err());
        result
    }

    pub fn clip_waveforms(
        &self,
        file: &str,
        revision: String,
        request: String,
    ) -> Result<Arc<Vec<Vec<f32>>>> {
        static BUSY: AtomicBool = AtomicBool::new(false);
        if request.len() > 64 {
            return Err("Invalid waveform request.".into());
        }
        let _job = WorkSlot::take(&BUSY)?;
        let generation = self.library_window.load(Ordering::Acquire);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.waveforms.lock().running = Some((request, cancelled.clone()));
        let result = (|| -> Result<Arc<Vec<Vec<f32>>>> {
            let (path, entry) = self.library.lock().upload_entry(file)?;
            if entry.revision() != revision {
                return Err("Clip changed. Reopen it before editing.".into());
            }
            let cancelled = || {
                cancelled.load(Ordering::Acquire)
                    || self.library_window.load(Ordering::Acquire) != generation
            };
            if cancelled() {
                return Err("Waveform request cancelled".into());
            }
            let key = (path, revision);
            if let Some(cached) = self.waveforms.lock().cached.get(&key) {
                return Ok(Arc::clone(cached));
            }
            let _media = MediaFoundation::start()?;
            let peaks = Arc::new(nexory_encode::waveforms_ordered(
                &key.0,
                entry.track_order_version == 0,
                cancelled,
            )?);
            {
                let mut waveforms = self.waveforms.lock();
                if !cancelled() {
                    waveforms.cached.put(key, Arc::clone(&peaks));
                }
            }
            Ok(peaks)
        })();
        self.waveforms.lock().running.take();
        result
    }

    pub fn cancel_waveforms(&self, request: &str) {
        if let Some((id, flag)) = self.waveforms.lock().running.as_ref()
            && id == request
        {
            flag.store(true, Ordering::Release);
        }
    }

    pub fn preview_trim(
        &self,
        file: &str,
        revision: String,
        video: &[[f64; 2]],
    ) -> Result<Vec<[f64; 2]>> {
        static BUSY: AtomicBool = AtomicBool::new(false);
        if video.len() > 512 {
            return Err("Too many timeline segments".into());
        }
        let _job = WorkSlot::take(&BUSY)?;
        let generation = self.library_window.load(Ordering::Acquire);
        let (path, entry) = self.library.lock().upload_entry(file)?;
        if entry.revision() != revision {
            return Err("Clip changed. Reopen it before exporting.".into());
        }
        nexory_encode::validate_video_ranges(video, entry.duration)?;
        let key = (path, revision);
        let cached = self.timeline_keys.lock().get(&key).cloned();
        let keys = if let Some(keys) = cached {
            keys
        } else {
            let _media = MediaFoundation::start()?;
            let open = || self.library_window.load(Ordering::Acquire) == generation;
            if !open() {
                return Err("Preview request cancelled".into());
            }
            let keys: Arc<[i64]> = nexory_encode::video_keyframes(&key.0, || !open())?.into();
            {
                let mut timeline_keys = self.timeline_keys.lock();
                if open() {
                    timeline_keys.put(key, keys.clone());
                }
            }
            keys
        };
        Ok(nexory_encode::video_export_ranges(
            &keys,
            video,
            entry.duration,
        )?)
    }

    pub fn save_timeline(
        &self,
        file: &str,
        revision: &str,
        timeline: nexory_encode::TimelineEdit,
    ) -> Result<()> {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let _job = WorkSlot::take(&BUSY)?;
        self.logged(Issue::Edit, || {
            let _operation = self.library_operations.lock();
            let _cache = self.cache_gate.lock();
            let mut library = self.library.lock();
            let previous = library.indexed_entry(file).cloned();
            let result = library.save_timeline(file, revision, timeline);
            if result.is_ok() {
                update_catalog_entry(self, &library, file, previous);
            }
            result
        })
    }

    pub fn trim_clip(
        &self,
        file: String,
        revision: &str,
        (start, end): (f64, f64),
        replace: bool,
        timeline: Option<nexory_encode::TimelineEdit>,
    ) -> Result<TrimSave> {
        static BUSY: AtomicBool = AtomicBool::new(false);
        let _job = WorkSlot::take(&BUSY)?;
        self.logged(Issue::Edit, || {
            self.trim_indexed(file, revision, (start, end), replace, timeline)
        })
    }

    fn trim_indexed(
        &self,
        file: String,
        revision: &str,
        (start, end): (f64, f64),
        replace: bool,
        timeline: Option<nexory_encode::TimelineEdit>,
    ) -> Result<TrimSave> {
        let _media = MediaFoundation::start()?;
        let (input, original, source, root) = {
            let library = self.library.lock();
            let (input, original, source) = library.open_indexed(&file)?;
            (input, original, source, library.root.clone())
        };
        if original.kind != Kind::Clip || original.revision() != revision {
            return Err("The clip changed. Reopen it before exporting.".into());
        }
        let game = original.game.clone();
        let staged = unique_path(
            input.parent().ok_or("Missing clip folder")?,
            ".nexory-trim",
            "mp4",
        );
        let labels = original.audio_tracks.as_deref();
        let legacy_reversed = original.track_order_version == 0;
        let export = if let Some(edit) = timeline {
            nexory_encode::export_timeline(&input, &staged, &edit, false, labels, legacy_reversed)
        } else {
            nexory_encode::trim(&input, &staged, start, end, false, labels, legacy_reversed)
        };
        let info = export.inspect_err(|_| {
            let _ = fs::remove_file(&staged);
        })?;
        let _operation = self.library_operations.lock();
        let max_gb = self.config.lock().storage_limit_gb;
        let cache = self.cache_gate.lock();
        drop(source);
        let result = (|| -> Result<PathBuf> {
            let library = self.library.lock();
            let (_, current) = library.upload_entry(&file)?;
            if library.root != root
                || current.upload_identity(&root) != original.upload_identity(&root)
            {
                return Err(
                    "The library or clip changed during export. Reopen the clip and try again."
                        .into(),
                );
            }
            if replace {
                let backup = media_path(&root, "Original", "mp4", game.as_deref())?;
                library.storage_commit(max_gb, fs::metadata(&staged)?.len(), || {
                    replace_clip(&input, &staged, &backup)?;
                    Ok(input)
                })
            } else {
                let output = media_path(&root, "Trim", "mp4", game.as_deref())?;
                library.publish_staged_media(max_gb, &staged, &output)?;
                Ok(output)
            }
        })();
        drop(cache);
        if result.is_err() {
            let _ = fs::remove_file(&staged);
        }
        if let Err(error) = &result
            && let Some(limit) = error.downcast_ref::<nexory_core::StorageLimit>()
        {
            self.storage_shortfall.store(limit.0, Ordering::Release);
            self.publish_status(error.to_string());
        }
        let output = result?;
        let thumbnail = nexory_core::thumbnail(&root, &output, Kind::Clip).ok();
        let file = if replace {
            file
        } else {
            relative_name(&root, &output)?
        };
        let _cache = self.cache_gate.lock();
        let indexed = self
            .library
            .lock()
            .add(
                Saved {
                    root,
                    path: output,
                    info,
                    kind: Kind::Clip,
                    game,
                },
                thumbnail,
            )
            .inspect_err(|error| eprintln!("Indexing saved edit: {error}"))
            .is_ok();
        self.invalidate_library(!indexed);
        Ok(TrimSave { file, indexed })
    }
}
