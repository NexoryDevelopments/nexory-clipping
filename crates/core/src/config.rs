use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use nexory_encode::{VideoCodec, VideoSettings};
use serde::{Deserialize, Serialize};

use crate::{Result, atomic_write};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BufferMode {
    #[default]
    Ram,
    Disk,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    #[default]
    AllAudio,
    SelectedApps,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Encoder {
    #[default]
    Auto,
    Nvenc,
    Amf,
    Qsv,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImageType {
    #[default]
    Webp,
    Png,
    Jpeg,
}

impl ImageType {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Webp => "webp",
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub language: String,
    pub output: PathBuf,
    pub storage_limit_gb: Option<u32>,
    pub window: String,
    pub buffer_mode: BufferMode,
    pub buffer_seconds: u32,
    pub buffer_locked: bool,
    pub clip_seconds: u32,
    pub extra_replays: Vec<ReplayShortcut>,
    pub notification_popups: bool,
    pub notification_sounds: bool,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub bitrate_mbps: u32,
    pub encoder: Encoder,
    pub video_codec: VideoCodec,
    pub audio_mode: AudioMode,
    pub audio_apps: Vec<String>,
    pub game_audio: bool,
    pub microphone: bool,
    pub screenshot: ImageType,
    pub screenshots_enabled: bool,
    pub snipping_enabled: bool,
    pub recording_enabled: bool,
    pub start_with_windows: bool,
    pub check_for_updates: bool,
    pub refresh_discord_catalog: bool,
    pub hotkeys: [String; 4],
    pub recording_hotkeys: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReplayShortcut {
    pub seconds: u32,
    pub hotkey: String,
}

impl Default for Config {
    fn default() -> Self {
        let videos = PathBuf::from(env::var_os("USERPROFILE").unwrap_or_default()).join("Videos");
        let legacy = videos.join("Nexory");
        Self {
            language: "auto".into(),
            output: if legacy.is_dir() {
                legacy
            } else {
                videos.join("nexory-clips")
            },
            storage_limit_gb: None,
            window: String::new(),
            buffer_mode: BufferMode::Ram,
            buffer_seconds: 120,
            buffer_locked: true,
            clip_seconds: 120,
            extra_replays: Vec::new(),
            notification_popups: true,
            notification_sounds: true,
            fps: 60,
            width: 1920,
            height: 1080,
            bitrate_mbps: 12,
            encoder: Encoder::Auto,
            video_codec: VideoCodec::H264,
            audio_mode: AudioMode::AllAudio,
            audio_apps: Vec::new(),
            game_audio: true,
            microphone: true,
            screenshot: ImageType::default(),
            screenshots_enabled: true,
            snipping_enabled: true,
            recording_enabled: true,
            start_with_windows: false,
            check_for_updates: false,
            refresh_discord_catalog: false,
            recording_hotkeys: Vec::new(),
            hotkeys: [
                "Ctrl+Alt+F8".into(),
                "Ctrl+Alt+F9".into(),
                "Ctrl+Alt+F10".into(),
                "Ctrl+Alt+F11".into(),
            ],
        }
    }
}

impl Config {
    pub const MAX_RECORDING_HOTKEYS: usize = 64;

    pub fn action_enabled(&self, action: crate::Action) -> bool {
        match action {
            crate::Action::Screenshot => self.screenshots_enabled,
            crate::Action::Snip => self.snipping_enabled,
            crate::Action::Record | crate::Action::RecordDisplay(_) => self.recording_enabled,
            crate::Action::Clip | crate::Action::Replay(_) => true,
        }
    }

    pub fn load() -> Result<Self> {
        Self::load_file(&data_dir()?.join("config.toml"))
    }

    fn load_file(path: &Path) -> Result<Self> {
        let mut config: Self = match fs::read_to_string(path) {
            Ok(contents) => toml::from_str(&contents)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => return Err(error.into()),
        };
        config.buffer_seconds = config.buffer_seconds.clamp(15, 600);
        if !config.buffer_locked {
            config.clip_seconds = config.clip_seconds.min(config.buffer_seconds);
        }
        config.validate()?;
        Ok(config)
    }

    pub fn current_storage_limit(&self) -> Option<u32> {
        Self::load()
            .ok()
            .filter(|current| current.output == self.output)
            .map_or(self.storage_limit_gb, |current| current.storage_limit_gb)
    }

    pub fn save(&self) -> Result<()> {
        atomic_write(
            &data_dir()?.join("config.toml"),
            toml::to_string_pretty(self)?.as_bytes(),
        )
    }

    pub fn validate(&mut self) -> Result<()> {
        if self.storage_limit_gb == Some(0) {
            return Err("The storage limit must be at least 1 GB.".into());
        }
        let mut lengths = std::collections::HashSet::from([self.clip_seconds]);
        if self.recording_hotkeys.len() > Self::MAX_RECORDING_HOTKEYS {
            return Err("Too many monitor shortcuts.".into());
        }
        if self.extra_replays.len() > 8
            || self
                .extra_replays
                .iter()
                .any(|clip| !(1..=600).contains(&clip.seconds) || !lengths.insert(clip.seconds))
        {
            return Err("Use distinct replay lengths between 1 and 600 seconds.".into());
        }
        let longest = lengths.into_iter().max().unwrap_or(self.clip_seconds);
        if self.buffer_locked {
            self.buffer_seconds = longest.max(15);
        }
        if !(15..=600).contains(&self.buffer_seconds)
            || self.clip_seconds == 0
            || longest > self.buffer_seconds
        {
            return Err(
                "Replay buffer must be 15–600 seconds. Clip length must fit the buffer.".into(),
            );
        }
        let mut seen = std::collections::HashSet::new();
        for name in &mut self.audio_apps {
            *name = name.trim().to_lowercase();
            if name != "auto-game"
                && (!name.ends_with(".exe")
                    || name.len() <= 4
                    || name.contains(['/', '\\', ':'])
                    || name.chars().any(char::is_control))
            {
                return Err("Select audio apps by executable name.".into());
            }
        }
        self.audio_apps
            .retain(|name| name != "auto-game" && seen.insert(name.clone()));
        if self.audio_apps.len() > 252 {
            return Err("Too many selected audio apps.".into());
        }
        self.fps = self.fps.clamp(15, 120);
        self.bitrate_mbps = self.bitrate_mbps.clamp(1, 100);
        let native = self.width == 0 && self.height == 0;
        let even = self.width.is_multiple_of(2) && self.height.is_multiple_of(2);
        if !(native
            || even && (64..=4096).contains(&self.width) && (64..=4096).contains(&self.height))
        {
            return Err("Resolution must be two even dimensions between 64 and 4096, or 0 × 0 for the capture size".into());
        }
        self.window = self.window.trim().to_owned();
        if !self.output.is_absolute() {
            return Err("Enter an absolute output folder path".into());
        }
        Ok(())
    }

    pub fn prepare_output(&self) -> Result<()> {
        fs::create_dir_all(&self.output).map_err(|error| {
            format!(
                "Output folder unavailable ({}): {error}",
                self.output.display()
            )
            .into()
        })
    }

    pub fn video(&self) -> VideoSettings {
        VideoSettings {
            codec: self.video_codec,
            fps: self.fps,
            bitrate: self.bitrate_mbps * 1_000_000,
            width: self.width,
            height: self.height,
            vendor: match self.encoder {
                Encoder::Auto => 0,
                Encoder::Nvenc => 0x10de,
                Encoder::Amf => 0x1002,
                Encoder::Qsv => 0x8086,
            },
        }
    }
}

pub fn data_dir() -> Result<PathBuf> {
    let path = PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is unavailable")?)
        .join("Nexory");
    fs::create_dir_all(&path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_catalog_refresh_requires_opt_in() {
        let old: Config = toml::from_str("").unwrap();
        assert!(!old.refresh_discord_catalog);
        let opted_in: Config = toml::from_str("refresh_discord_catalog = true").unwrap();
        assert!(opted_in.refresh_discord_catalog);
    }

    #[test]
    fn optional_capture_controls_leave_replays_enabled() {
        let config = Config {
            screenshots_enabled: false,
            snipping_enabled: false,
            recording_enabled: false,
            ..Config::default()
        };
        for action in [
            crate::Action::Screenshot,
            crate::Action::Snip,
            crate::Action::Record,
        ] {
            assert!(!config.action_enabled(action));
        }
        assert!(config.action_enabled(crate::Action::Clip));
        assert!(config.action_enabled(crate::Action::Replay(60)));
    }

    #[test]
    fn unavailable_output_keeps_saved_audio_preferences() {
        let root = crate::unique_path(&std::env::temp_dir(), "nexory-config-test", "dir");
        fs::create_dir(&root).unwrap();
        let occupied = root.join("unavailable");
        fs::write(&occupied, b"not a directory").unwrap();
        let config = Config {
            output: occupied.join("media"),
            microphone: false,
            game_audio: false,
            ..Config::default()
        };
        let path = root.join("config.toml");
        fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
        let loaded = Config::load_file(&path).unwrap();
        assert_eq!(loaded.output, config.output);
        assert!(!loaded.microphone && !loaded.game_audio);
        assert!(loaded.prepare_output().is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
