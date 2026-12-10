use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use nexory_core::{Result, atomic_write, data_dir};
use serde::{Deserialize, Serialize};

const LIMIT: usize = 200;
static GATE: Mutex<()> = Mutex::new(());

// Persist only known event codes. Raw errors can contain local paths or credentials.
#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Issue {
    NoFrames,
    Audio,
    Capture,
    Save,
    Import,
    Delete,
    Library,
    Move,
    Settings,
    Hotkeys,
    Recording,
    Snip,
    Edit,
    Upload,
    Download,
    Storage,
    Playback,
    Clipboard,
    Update,
    Catalog,
    App,
    Logs,
}

#[derive(Deserialize, Serialize)]
pub struct Entry {
    time: u64,
    issue: Issue,
    #[serde(default = "one")]
    count: u64,
}

fn one() -> u64 {
    1
}

impl Entry {
    /// When the issue last occurred, in Unix seconds.
    pub fn time(&self) -> u64 {
        self.time
    }

    /// How many times the issue occurred in a row.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// The issue's stable snake_case code, the suffix of its `diagnostic_*` localization keys.
    pub fn code(&self) -> &'static str {
        match self.issue {
            Issue::NoFrames => "no_frames",
            Issue::Audio => "audio",
            Issue::Capture => "capture",
            Issue::Save => "save",
            Issue::Import => "import",
            Issue::Delete => "delete",
            Issue::Library => "library",
            Issue::Move => "move",
            Issue::Settings => "settings",
            Issue::Hotkeys => "hotkeys",
            Issue::Recording => "recording",
            Issue::Snip => "snip",
            Issue::Edit => "edit",
            Issue::Upload => "upload",
            Issue::Download => "download",
            Issue::Storage => "storage",
            Issue::Playback => "playback",
            Issue::Clipboard => "clipboard",
            Issue::Update => "update",
            Issue::Catalog => "catalog",
            Issue::App => "app",
            Issue::Logs => "logs",
        }
    }
}

fn read_file(path: &Path) -> Result<Vec<Entry>> {
    let mut bytes = Vec::new();
    match fs::File::open(path) {
        Ok(file) => file.take(65_536).read_to_end(&mut bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut entries: Vec<Entry> = serde_json::from_slice(&bytes)?;
    entries.retain(|entry| entry.time <= 253_402_300_799 && entry.count > 0);
    entries.truncate(LIMIT);
    Ok(entries)
}

pub fn list() -> Result<Vec<Entry>> {
    let _gate = crate::lock::lock_unpoisoned(&GATE);
    read_file(&data_dir()?.join("diagnostics.json"))
}

pub fn record(issue: Issue, count: u64) -> Result<()> {
    let _gate = crate::lock::lock_unpoisoned(&GATE);
    let path = data_dir()?.join("diagnostics.json");
    let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    write_issue(&path, issue, time, count)
}

fn write_issue(path: &Path, issue: Issue, time: u64, count: u64) -> Result<()> {
    let mut entries = match read_file(path) {
        Ok(entries) => entries,
        Err(error) if error.is::<serde_json::Error>() => {
            let backup = nexory_core::unique_path(
                path.parent().unwrap_or(Path::new(".")),
                "diagnostics-damaged",
                "json",
            );
            fs::copy(path, backup)?;
            vec![Entry {
                time,
                issue: Issue::Logs,
                count: 1,
            }]
        }
        Err(error) => return Err(error),
    };
    insert(&mut entries, issue, time, count);
    atomic_write(path, &serde_json::to_vec(&entries)?)
}

fn insert(entries: &mut Vec<Entry>, issue: Issue, time: u64, count: u64) {
    if let Some(entry) = entries.first_mut()
        && entry.issue == issue
        && (entry.time..entry.time.saturating_add(30)).contains(&time)
    {
        entry.time = time;
        entry.count = entry.count.saturating_add(count);
    } else {
        entries.insert(0, Entry { time, issue, count });
        entries.truncate(LIMIT);
    }
}

/// Opt-in support bundle. Holds only typed, privacy-safe values: no paths, window titles,
/// upload settings or free text beyond redacted crash lines.
#[derive(Deserialize, Serialize)]
pub struct DiagnosticBundle {
    pub schema_version: u32,
    pub exported_at_unix: u64,
    pub app_version: String,
    pub os: OsInfo,
    pub settings: SanitizedSettings,
    pub library: LibrarySummary,
    pub issues: Vec<Entry>,
    pub recent_crashes: Vec<String>,
}

#[derive(Deserialize, Serialize)]
pub struct OsInfo {
    pub windows_major: u32,
    pub windows_minor: u32,
    pub windows_build: u32,
    pub arch: String,
}

#[derive(Deserialize, Serialize)]
pub struct SanitizedSettings {
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub bitrate_mbps: u32,
    pub encoder: nexory_core::Encoder,
    pub video_codec: nexory_encode::VideoCodec,
    pub buffer_mode: nexory_core::BufferMode,
    pub buffer_seconds: u32,
    pub clip_seconds: u32,
    pub extra_replay_count: usize,
    pub audio_mode: nexory_core::AudioMode,
    pub custom_audio_apps_count: usize,
    pub game_audio: bool,
    pub microphone: bool,
    pub still_format: nexory_core::ImageType,
    pub storage_limit_gb: Option<u32>,
    pub language: String,
    pub start_with_windows: bool,
    pub check_for_updates: bool,
    pub discord_catalog_refresh: bool,
    pub recording_enabled: bool,
    pub screenshots_enabled: bool,
    pub snipping_enabled: bool,
}

#[derive(Default, Deserialize, Serialize)]
pub struct LibrarySummary {
    pub total_items: usize,
    pub clip_count: usize,
    pub still_count: usize,
    pub total_bytes: u64,
    pub storage_limit_bytes: Option<u64>,
}

impl SanitizedSettings {
    fn from(config: &nexory_core::Config) -> Self {
        // `language` is free text in config.toml; keep it only when it looks like a locale code.
        let locale = config.language.len() <= 16
            && config
                .language
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-');
        Self {
            fps: config.fps,
            width: config.width,
            height: config.height,
            bitrate_mbps: config.bitrate_mbps,
            encoder: config.encoder,
            video_codec: config.video_codec,
            buffer_mode: config.buffer_mode,
            buffer_seconds: config.buffer_seconds,
            clip_seconds: config.clip_seconds,
            extra_replay_count: config.extra_replays.len(),
            audio_mode: config.audio_mode,
            custom_audio_apps_count: config.audio_apps.len(),
            game_audio: config.game_audio,
            microphone: config.microphone,
            still_format: config.screenshot,
            storage_limit_gb: config.storage_limit_gb,
            language: if locale {
                config.language.clone()
            } else {
                "custom".into()
            },
            start_with_windows: config.start_with_windows,
            check_for_updates: config.check_for_updates,
            discord_catalog_refresh: config.refresh_discord_catalog,
            recording_enabled: config.recording_enabled,
            screenshots_enabled: config.screenshots_enabled,
            snipping_enabled: config.snipping_enabled,
        }
    }
}

impl LibrarySummary {
    pub fn new(entries: &[nexory_core::Entry], storage_limit_gb: Option<u32>) -> Self {
        let clips = entries
            .iter()
            .filter(|entry| entry.kind == nexory_core::Kind::Clip)
            .count();
        Self {
            total_items: entries.len(),
            clip_count: clips,
            still_count: entries.len() - clips,
            total_bytes: entries
                .iter()
                .filter(|entry| !entry.cloud_only)
                .map(|entry| entry.size)
                .sum(),
            // Same decimal gigabytes as `Library::storage_remaining`.
            storage_limit_bytes: storage_limit_gb.map(|gb| u64::from(gb) * 1_000_000_000),
        }
    }
}

fn os_info() -> OsInfo {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: `version` is a correctly sized OSVERSIONINFOW that outlives the call.
    let ok = unsafe { RtlGetVersion(&mut version) }.is_ok();
    OsInfo {
        windows_major: if ok { version.dwMajorVersion } else { 0 },
        windows_minor: if ok { version.dwMinorVersion } else { 0 },
        windows_build: if ok { version.dwBuildNumber } else { 0 },
        arch: std::env::consts::ARCH.into(),
    }
}

pub fn build_bundle(
    config: &nexory_core::Config,
    library: LibrarySummary,
    issues: Vec<Entry>,
    crash_log_path: &Path,
) -> DiagnosticBundle {
    DiagnosticBundle {
        schema_version: 1,
        exported_at_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs()),
        app_version: env!("CARGO_PKG_VERSION").into(),
        os: os_info(),
        settings: SanitizedSettings::from(config),
        library,
        issues,
        recent_crashes: crate::crash::recent_tail(crash_log_path, 25),
    }
}

/// Writes `nexory-diagnostics-<unix>.json` into `export_dir` and returns its path.
pub fn export_bundle(export_dir: &Path, bundle: &DiagnosticBundle) -> Result<PathBuf> {
    fs::create_dir_all(export_dir)?;
    let path = export_dir.join(format!(
        "nexory-diagnostics-{}.json",
        bundle.exported_at_unix
    ));
    atomic_write(&path, &serde_json::to_vec_pretty(bundle)?)?;
    Ok(path)
}

#[test]
fn counts_repeated_issues_and_keeps_the_most_recent_groups() {
    let mut entries: Vec<Entry> = serde_json::from_str(r#"[{"time":1,"issue":"save"}]"#).unwrap();
    insert(&mut entries, Issue::Save, 5, 3);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].count, 4);
    insert(&mut entries, Issue::Save, 40, 1);
    assert_eq!(entries.len(), 2);
    for time in 41..(LIMIT as u64 + 41) {
        let issue = if time % 2 == 0 {
            Issue::Delete
        } else {
            Issue::Move
        };
        insert(&mut entries, issue, time, 1);
    }
    assert_eq!(entries.len(), LIMIT);
    assert_eq!(entries.last().unwrap().time, 41);
}

#[test]
fn a_damaged_log_is_preserved_without_blocking_new_issues() {
    let folder = nexory_core::unique_path(&std::env::temp_dir(), "nexory-log-recovery", "dir");
    fs::create_dir(&folder).unwrap();
    let path = folder.join("diagnostics.json");
    fs::write(&path, b"[{").unwrap();
    write_issue(&path, Issue::Delete, 10, 2).unwrap();
    let entries = read_file(&path).unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries[0].issue == Issue::Delete && entries[0].count == 2);
    assert!(entries[1].issue == Issue::Logs);
    let backup = fs::read_dir(&folder)
        .unwrap()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("diagnostics-damaged-")
        })
        .unwrap();
    assert_eq!(fs::read(backup.path()).unwrap(), b"[{");
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn exported_bundle_is_structured_and_leaks_no_private_values() {
    let folder = nexory_core::unique_path(&std::env::temp_dir(), "nexory-bundle", "dir");
    fs::create_dir(&folder).unwrap();
    let user = std::env::var("USERNAME").unwrap();
    let profile = std::env::var("USERPROFILE").unwrap();
    let crash_log = folder.join("crash.log");
    fs::write(
        &crash_log,
        format!(
            "1 thread=main at=src/a.rs:1:1 panic=upload to {profile}\\Videos failed for {user} \
             secret_key=R2SECRETabcdef0123456789 token=fm_TOKEN_9f8e7d6c5b4a3210zz\n"
        ),
    )
    .unwrap();
    let mut config: nexory_core::Config = toml::from_str("").unwrap();
    config.output = PathBuf::from(&profile).join("PrivateClipsFolder");
    config.window = "Secret Window Title - Discord".into();
    config.audio_apps = vec!["game.exe".into(), "voice.exe".into()];
    config.language = format!("{profile}\\x");
    let library = LibrarySummary::new(&[], Some(5));
    let issues = vec![Entry {
        time: 7,
        issue: Issue::Upload,
        count: 2,
    }];
    let bundle = build_bundle(&config, library, issues, &crash_log);
    let path = export_bundle(&folder.join("exports"), &bundle).unwrap();
    assert_eq!(
        path.file_name().unwrap().to_string_lossy(),
        format!("nexory-diagnostics-{}.json", bundle.exported_at_unix)
    );
    let text = fs::read_to_string(&path).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["app_version"], env!("CARGO_PKG_VERSION"));
    assert!(json["os"]["windows_major"].as_u64().unwrap() >= 10);
    assert_eq!(json["os"]["arch"], std::env::consts::ARCH);
    assert_eq!(json["settings"]["custom_audio_apps_count"], 2);
    assert_eq!(json["settings"]["language"], "custom");
    assert_eq!(json["library"]["storage_limit_bytes"], 5_000_000_000u64);
    assert_eq!(json["issues"][0]["issue"], "upload");
    assert_eq!(json["recent_crashes"].as_array().unwrap().len(), 1);
    let roundtrip: DiagnosticBundle = serde_json::from_str(&text).unwrap();
    assert_eq!(roundtrip.schema_version, 1);
    let lower = text.to_lowercase();
    for private in [
        user.as_str(),
        profile.as_str(),
        &profile.replace('\\', "\\\\"),
        "privateclipsfolder",
        "secret window title",
        "game.exe",
        "r2secret",
        "fm_token",
    ] {
        assert!(
            !lower.contains(&private.to_lowercase()),
            "{private} leaked:\n{text}"
        );
    }
    fs::remove_dir_all(folder).unwrap();
}
