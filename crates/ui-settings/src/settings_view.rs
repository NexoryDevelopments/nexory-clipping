//! The Settings page: a draft [`Config`] edited through Graphite cards, saved from a sticky bar.

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, BorrowAppContext as _, Context, Entity,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use nexory_core::{AudioMode, BufferMode, Config, Encoder, ImageType};
use nexory_encode::VideoCodec;
use nexory_service::AppService;
use nexory_service::diagnostics::Issue;
use nexory_ui_shared::i18n::{self, Language};
use nexory_ui_shared::{t, t_with};

use crate::audio_section::{AudioPicker, MicMeter};
use crate::hotkeys::Capture;
use crate::upload_section::{SaveDone, UploadSection};
use crate::{
    card, full_row, is_compact, label, muted, row, select_slot, service, settings_column,
    shell_state, window_handle,
};

type Options = Vec<SharedString>;

/// Whether the draft differs from the saved settings.
pub(crate) fn settings_dirty(saved: &Config, draft: &Config) -> bool {
    saved != draft
}

/// With the buffer locked, it follows the longest replay length, as saving does.
pub(crate) fn lock_buffer(config: &mut Config) {
    if config.buffer_locked {
        let longest = config
            .extra_replays
            .iter()
            .map(|clip| clip.seconds)
            .chain([config.clip_seconds])
            .max()
            .unwrap_or(0);
        config.buffer_seconds = longest.max(15);
    }
}

/// The capture presets of the original settings page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Preset {
    Low,
    Balanced,
    High,
}

impl Preset {
    const ALL: [Self; 3] = [Self::Low, Self::Balanced, Self::High];

    /// `(width, height, fps, bitrate Mbps, microphone)`.
    fn values(self) -> (u32, u32, u32, u32, bool) {
        match self {
            Self::Low => (1280, 720, 30, 5, false),
            Self::Balanced => (1920, 1080, 60, 12, true),
            Self::High => (2560, 1440, 60, 24, true),
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Low => "preset_low",
            Self::Balanced => "preset_balanced",
            Self::High => "preset_high",
        }
    }

    /// The preset `config` matches exactly, if any.
    pub(crate) fn of(config: &Config) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| {
            config.audio_mode == nexory_core::AudioMode::AllAudio
                && config.game_audio
                && preset.values()
                    == (
                        config.width,
                        config.height,
                        config.fps,
                        config.bitrate_mbps,
                        config.microphone,
                    )
        })
    }

    pub(crate) fn apply(self, config: &mut Config) {
        let (width, height, fps, bitrate, microphone) = self.values();
        config.width = width;
        config.height = height;
        config.fps = fps;
        config.bitrate_mbps = bitrate;
        config.microphone = microphone;
        config.audio_mode = nexory_core::AudioMode::AllAudio;
        config.game_audio = true;
    }
}

/// The settings edited through text fields, in `numbers` order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Number {
    Width,
    Height,
    Bitrate,
    Clip,
    Buffer,
    StorageGb,
}

impl Number {
    const ALL: [Self; 6] = [
        Self::Width,
        Self::Height,
        Self::Bitrate,
        Self::Clip,
        Self::Buffer,
        Self::StorageGb,
    ];
    const DEFAULT_STORAGE_GB: u32 = 50;

    fn get(self, config: &Config) -> u32 {
        match self {
            Self::Width => config.width,
            Self::Height => config.height,
            Self::Bitrate => config.bitrate_mbps,
            Self::Clip => config.clip_seconds,
            Self::Buffer => config.buffer_seconds,
            Self::StorageGb => config.storage_limit_gb.unwrap_or(Self::DEFAULT_STORAGE_GB),
        }
    }

    fn set(self, config: &mut Config, value: u32) {
        match self {
            Self::Width => config.width = value,
            Self::Height => config.height = value,
            Self::Bitrate => config.bitrate_mbps = value,
            Self::Clip => config.clip_seconds = value,
            Self::Buffer => config.buffer_seconds = value,
            Self::StorageGb => {
                if config.storage_limit_gb.is_some() {
                    config.storage_limit_gb = Some(value);
                }
            }
        }
    }
}

#[derive(Clone, PartialEq)]
enum Codecs {
    Loading,
    Supported(Vec<VideoCodec>),
    Failed,
}

#[derive(Default)]
struct MedalState {
    running: bool,
    message: Option<String>,
    errors: Vec<String>,
}

/// A labelled choice list backed by a `Select`, with the value behind each label.
pub(crate) struct Choices {
    pub(crate) select: Entity<SelectState<Options>>,
    values: Vec<String>,
}

impl Choices {
    fn new(window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        Self {
            select: cx.new(|cx| SelectState::new(Options::new(), None, window, cx)),
            values: Vec::new(),
        }
    }

    /// Replaces the options and selects `selected`.
    fn set(
        &mut self,
        options: Vec<(String, String)>,
        selected: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (values, labels): (Vec<_>, Vec<_>) = options
            .into_iter()
            .map(|(value, label)| (value, SharedString::from(label)))
            .unzip();
        let index = values.iter().position(|value| value == selected);
        self.values = values;
        self.select.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(index.map(IndexPath::new), window, cx);
        });
    }

    /// The value behind the selected label.
    fn selected(&self, cx: &App) -> Option<String> {
        let index = self.select.read(cx).selected_index(cx)?.row;
        self.values.get(index).cloned()
    }
}

/// The Settings navigation tabs.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum SettingsTab {
    #[default]
    Capture,
    Audio,
    Shortcuts,
    Storage,
    Uploads,
    General,
}

impl SettingsTab {
    const ALL: [Self; 6] = [
        Self::Capture,
        Self::Audio,
        Self::Shortcuts,
        Self::Storage,
        Self::Uploads,
        Self::General,
    ];

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|tab| *tab == self)
            .unwrap_or_default()
    }

    fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or_default()
    }

    fn label_key(self) -> &'static str {
        match self {
            Self::Capture => "capture",
            Self::Audio => "settings_audio",
            Self::Shortcuts => "shortcuts",
            Self::Storage => "storage_settings",
            Self::Uploads => "upload_settings",
            Self::General => "settings_general",
        }
    }
}

/// The Settings page.
pub struct SettingsView {
    service: Arc<AppService>,
    saved: Config,
    pub(crate) draft: Config,
    recovery: bool,
    /// Whether the Settings route is showing; the microphone meter runs only on the Audio tab.
    visible: bool,
    focus_storage: bool,
    tab: SettingsTab,
    numbers: Vec<Entity<InputState>>,
    preset: Choices,
    fps: Choices,
    encoder: Choices,
    codec: Choices,
    buffer_mode: Choices,
    screenshot: Choices,
    pub(crate) audio_mode: Choices,
    language: Choices,
    source: Choices,
    windows: Vec<String>,
    codecs: Codecs,
    games: Option<Vec<(usize, u32, String)>>,
    game: Choices,
    adding_game: bool,
    pub(crate) audio: AudioPicker,
    pub(crate) mic: MicMeter,
    pub(crate) capture: Option<Capture>,
    pub(crate) hotkey_error: Option<String>,
    choosing_output: bool,
    /// Set once the output folder changes: whether saving moves the existing media.
    move_media: Option<bool>,
    medal: MedalState,
    saving: bool,
    status: Option<(String, bool)>,
    pending_move: Option<String>,
    upload: Entity<UploadSection>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl SettingsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let service = service(cx);
        let saved = service.settings();
        let mut subscriptions = Vec::new();
        let numbers = Number::ALL
            .into_iter()
            .map(|field| {
                let input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .default_value(field.get(&saved).to_string())
                        .validate(|value, _| {
                            value.len() <= 10 && value.bytes().all(|b| b.is_ascii_digit())
                        })
                });
                subscriptions.push(cx.subscribe_in(
                    &input,
                    window,
                    move |this, input, event: &InputEvent, window, cx| {
                        if matches!(event, InputEvent::Change) {
                            let value = input.read(cx).value().parse().unwrap_or(0);
                            this.set_number(field, value, window, cx);
                        }
                    },
                ));
                input
            })
            .collect();
        let preset = Choices::new(window, cx);
        let fps = Choices::new(window, cx);
        let encoder = Choices::new(window, cx);
        let codec = Choices::new(window, cx);
        let buffer_mode = Choices::new(window, cx);
        let screenshot = Choices::new(window, cx);
        let audio_mode = Choices::new(window, cx);
        let language = Choices::new(window, cx);
        let source = Choices::new(window, cx);
        let game = Choices::new(window, cx);
        for (choices, apply) in [
            (&preset.select, Self::confirm_preset as ConfirmFn),
            (&fps.select, Self::confirm_fps as ConfirmFn),
            (&encoder.select, Self::confirm_encoder as ConfirmFn),
            (&codec.select, Self::confirm_codec as ConfirmFn),
            (&buffer_mode.select, Self::confirm_buffer_mode as ConfirmFn),
            (&screenshot.select, Self::confirm_screenshot as ConfirmFn),
            (&audio_mode.select, Self::confirm_audio_mode as ConfirmFn),
            (&language.select, Self::confirm_language as ConfirmFn),
            (&source.select, Self::confirm_source as ConfirmFn),
        ] {
            subscriptions.push(cx.subscribe_in(
                choices,
                window,
                move |this, _, event: &SelectEvent<Options>, window, cx| {
                    let SelectEvent::Confirm(label) = event;
                    apply(this, label.as_ref(), window, cx);
                },
            ));
        }
        let upload = cx.new(|cx| UploadSection::new(window, cx));
        subscriptions.push(cx.observe(&upload, |_, _, cx| cx.notify()));
        let audio = AudioPicker::new(window, cx);
        let view = Self {
            service,
            draft: saved.clone(),
            saved,
            recovery: false,
            visible: false,
            focus_storage: false,
            tab: SettingsTab::Capture,
            numbers,
            preset,
            fps,
            encoder,
            codec,
            buffer_mode,
            screenshot,
            audio_mode,
            language,
            source,
            windows: Vec::new(),
            codecs: Codecs::Loading,
            games: None,
            game,
            adding_game: false,
            audio,
            mic: MicMeter::default(),
            capture: None,
            hotkey_error: None,
            choosing_output: false,
            move_media: None,
            medal: MedalState::default(),
            saving: false,
            status: None,
            pending_move: None,
            upload,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        // `set_visible(true, ...)` always follows `SettingsView::new`, which calls `reload`.
        view
    }

    /// Whether the page holds edits that are not saved yet.
    pub fn is_dirty(&self, cx: &App) -> bool {
        settings_dirty(&self.saved, &self.draft) || self.upload.read(cx).is_dirty()
    }

    /// Call when the Settings route is shown or left. Leaving stops the microphone meter and
    /// any shortcut capture; showing re-reads the settings unless edits are pending.
    pub fn set_visible(
        &mut self,
        visible: bool,
        focus_storage: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus_storage = visible && focus_storage;
        if visible == self.visible && focus_storage == self.focus_storage {
            return;
        }
        let shown = visible && !self.visible;
        self.visible = visible;
        self.focus_storage = focus_storage;
        if !visible {
            self.cancel_capture(cx);
        } else if shown {
            if !self.is_dirty(cx) && !self.saving {
                self.reload(window, cx);
            }
            self.load_options(window, cx);
        }
        if self.focus_storage {
            self.tab = SettingsTab::Storage;
            self.scroll.scroll_to_item(0);
        } else if visible && self.tab == SettingsTab::Uploads {
            self.upload
                .update(cx, |upload, cx| upload.ensure_loaded(window, cx));
        }
        self.sync_mic(cx);
        cx.notify();
    }

    fn select_tab(&mut self, tab: SettingsTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.cancel_capture(cx);
        self.tab = tab;
        self.focus_storage = false;
        self.scroll.scroll_to_item(0);
        if tab == SettingsTab::Uploads {
            self.upload
                .update(cx, |upload, cx| upload.ensure_loaded(window, cx));
        }
        self.sync_mic(cx);
        cx.notify();
    }

    /// Discards the draft and reads the saved settings and the machine's options again.
    pub fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.draft = self.saved.clone();
        self.move_media = None;
        self.status = None;
        self.upload
            .update(cx, |upload, cx| upload.discard(window, cx));
        self.sync_inputs(window, cx);
        self.sync_mic(cx);
        cx.notify();
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.saved = self.service.settings();
        self.draft = self.saved.clone();
        self.recovery = self.service.settings_recovery_required();
        self.pending_move = self.service.pending_media_move();
        self.move_media = None;
        self.sync_inputs(window, cx);
    }

    /// Pushes the draft into every text field and choice list.
    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, input) in Number::ALL.into_iter().zip(&self.numbers) {
            let value = field.get(&self.draft).to_string();
            if input.read(cx).value() != value {
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
        let mut languages = vec![("auto".to_owned(), t(cx, "auto"))];
        languages.extend(cx.global::<Language>().options());
        if !languages
            .iter()
            .any(|(locale, _)| *locale == self.draft.language)
        {
            languages.push((self.draft.language.clone(), t(cx, "language_unavailable")));
        }
        let language = self.draft.language.clone();
        self.language.set(languages, &language, window, cx);
        self.sync_preset(window, cx);
        self.sync_fps(window, cx);
        self.sync_encoder(window, cx);
        self.sync_codecs(window, cx);
        self.sync_buffer_mode(window, cx);
        self.sync_screenshot(window, cx);
        self.sync_audio_mode(window, cx);
        self.sync_sources(window, cx);
    }

    pub(crate) fn sync_preset(&mut self, window: &mut Window, cx: &mut App) {
        let current = Preset::of(&self.draft);
        let mut options: Vec<(String, String)> = Preset::ALL
            .into_iter()
            .map(|preset| (preset.key().to_owned(), t(cx, preset.key())))
            .collect();
        let selected = match current {
            Some(preset) => preset.key(),
            None => {
                options.push(("custom".to_owned(), t(cx, "preset_custom")));
                "custom"
            }
        };
        self.preset.set(options, selected, window, cx);
    }

    fn sync_fps(&mut self, window: &mut Window, cx: &mut App) {
        let mut rates = vec![30u32, 60, 120];
        if !rates.contains(&self.draft.fps) {
            rates.push(self.draft.fps);
            rates.sort_unstable();
        }
        let options = rates
            .into_iter()
            .map(|fps| (fps.to_string(), format!("{fps} FPS")))
            .collect();
        let selected = self.draft.fps.to_string();
        self.fps.set(options, &selected, window, cx);
    }

    fn sync_encoder(&mut self, window: &mut Window, cx: &mut App) {
        let options = vec![
            ("auto".to_owned(), t(cx, "auto")),
            ("nvenc".to_owned(), "NVENC".to_owned()),
            ("amf".to_owned(), "AMF".to_owned()),
            ("qsv".to_owned(), "QSV".to_owned()),
        ];
        let selected = match self.draft.encoder {
            Encoder::Auto => "auto",
            Encoder::Nvenc => "nvenc",
            Encoder::Amf => "amf",
            Encoder::Qsv => "qsv",
        };
        self.encoder.set(options, selected, window, cx);
    }

    fn sync_codecs(&mut self, window: &mut Window, cx: &mut App) {
        let current = self.draft.video_codec;
        let all = [
            (VideoCodec::H264, "h264", "H.264"),
            (VideoCodec::Hevc, "hevc", "H.265"),
            (VideoCodec::Av1, "av1", "AV1"),
        ];
        let options = all
            .into_iter()
            .filter(|(codec, _, _)| {
                *codec == current
                    || match &self.codecs {
                        Codecs::Supported(supported) => supported.contains(codec),
                        Codecs::Failed => *codec == VideoCodec::H264,
                        Codecs::Loading => true,
                    }
            })
            .map(|(_, key, name)| (key.to_owned(), name.to_owned()))
            .collect();
        let selected = match current {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
        };
        self.codec.set(options, selected, window, cx);
    }

    fn sync_buffer_mode(&mut self, window: &mut Window, cx: &mut App) {
        let options = vec![
            ("ram".to_owned(), t(cx, "ram")),
            ("disk".to_owned(), t(cx, "disk")),
        ];
        let selected = match self.draft.buffer_mode {
            BufferMode::Ram => "ram",
            BufferMode::Disk => "disk",
        };
        self.buffer_mode.set(options, selected, window, cx);
    }

    fn sync_screenshot(&mut self, window: &mut Window, cx: &mut App) {
        let options = vec![
            ("webp".to_owned(), "WebP".to_owned()),
            ("png".to_owned(), "PNG".to_owned()),
            ("jpeg".to_owned(), "JPEG".to_owned()),
        ];
        let selected = match self.draft.screenshot {
            ImageType::Webp => "webp",
            ImageType::Png => "png",
            ImageType::Jpeg => "jpeg",
        };
        self.screenshot.set(options, selected, window, cx);
    }

    fn sync_audio_mode(&mut self, window: &mut Window, cx: &mut App) {
        let options = vec![
            ("all".to_owned(), t(cx, "record_all_pc_audio")),
            ("selected".to_owned(), t(cx, "record_specific_apps")),
        ];
        let selected = match self.draft.audio_mode {
            AudioMode::AllAudio => "all",
            AudioMode::SelectedApps => "selected",
        };
        self.audio_mode.set(options, selected, window, cx);
    }

    fn sync_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut sources = vec![(String::new(), t(cx, "auto_detect_games"))];
        let current = (!self.draft.window.is_empty()).then(|| self.draft.window.clone());
        for title in current.into_iter().chain(self.windows.iter().cloned()) {
            if !sources.iter().any(|(value, _)| *value == title) {
                sources.push((title.clone(), title));
            }
        }
        let window_title = self.draft.window.clone();
        self.source.set(sources, &window_title, window, cx);
    }

    /// Reads window titles and (cached) codec support off the UI thread.
    fn load_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        static SUPPORTED_CODECS: std::sync::OnceLock<Option<Vec<nexory_encode::VideoCodec>>> =
            std::sync::OnceLock::new();
        let task = cx.background_spawn(async move {
            let windows = nexory_capture::window_titles().unwrap_or_default();
            let codecs = SUPPORTED_CODECS
                .get_or_init(|| nexory_capture::supported_video_codecs().ok())
                .clone();
            (windows, codecs)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (windows, codecs) = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.windows = windows
                    .into_iter()
                    .filter(|title| title != "Nexory Clipping")
                    .collect();
                this.codecs = codecs.map_or(Codecs::Failed, Codecs::Supported);
                this.sync_codecs(window, cx);
                this.sync_sources(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.saving || self.medal.running || self.choosing_output
    }

    pub(crate) fn is_audio_visible(&self) -> bool {
        self.visible && self.tab == SettingsTab::Audio
    }

    pub(crate) fn service(&self) -> &Arc<AppService> {
        &self.service
    }

    /// Applies a draft edit made by a control and re-renders.
    pub(crate) fn edit(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Config)) {
        let microphone = self.draft.microphone;
        change(&mut self.draft);
        lock_buffer(&mut self.draft);
        if microphone != self.draft.microphone {
            self.sync_mic(cx);
        }
        cx.notify();
    }

    /// Like [`Self::edit`], for a change that also moves values shown in text fields.
    fn edit_fields(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Config),
    ) {
        self.edit(cx, change);
        self.sync_inputs(window, cx);
    }

    fn set_number(
        &mut self,
        field: Number,
        value: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if field.get(&self.draft) == value {
            return;
        }
        self.edit(cx, |config| field.set(config, value));
        if field == Number::Clip && self.draft.buffer_locked {
            let buffer = self.draft.buffer_seconds.to_string();
            self.numbers[Number::Buffer as usize]
                .update(cx, |input, cx| input.set_value(buffer, window, cx));
        }
        if matches!(field, Number::Width | Number::Height | Number::Bitrate) {
            self.sync_preset(window, cx);
        }
    }

    fn confirm_preset(
        &mut self,
        label: Option<&SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(choice) = label.and(self.preset.selected(cx)) else {
            return;
        };
        if let Some(preset) = Preset::ALL
            .into_iter()
            .find(|preset| preset.key() == choice)
        {
            self.edit_fields(window, cx, |config| preset.apply(config));
        }
    }

    fn confirm_fps(
        &mut self,
        label: Option<&SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(fps) = label
            .and(self.fps.selected(cx))
            .and_then(|value| value.parse::<u32>().ok())
        {
            self.edit(cx, |config| config.fps = fps);
            self.sync_preset(window, cx);
        }
    }

    fn confirm_encoder(
        &mut self,
        label: Option<&SharedString>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let encoder = match label.and(self.encoder.selected(cx)).as_deref() {
            Some("auto") => Encoder::Auto,
            Some("nvenc") => Encoder::Nvenc,
            Some("amf") => Encoder::Amf,
            Some("qsv") => Encoder::Qsv,
            _ => return,
        };
        self.edit(cx, |config| config.encoder = encoder);
    }

    fn confirm_codec(
        &mut self,
        label: Option<&SharedString>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let codec = match label.and(self.codec.selected(cx)).as_deref() {
            Some("h264") => VideoCodec::H264,
            Some("hevc") => VideoCodec::Hevc,
            Some("av1") => VideoCodec::Av1,
            _ => return,
        };
        self.edit(cx, |config| config.video_codec = codec);
    }

    fn confirm_buffer_mode(
        &mut self,
        label: Option<&SharedString>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = match label.and(self.buffer_mode.selected(cx)).as_deref() {
            Some("ram") => BufferMode::Ram,
            Some("disk") => BufferMode::Disk,
            _ => return,
        };
        self.edit(cx, |config| config.buffer_mode = mode);
    }

    fn confirm_screenshot(
        &mut self,
        label: Option<&SharedString>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let format = match label.and(self.screenshot.selected(cx)).as_deref() {
            Some("webp") => ImageType::Webp,
            Some("png") => ImageType::Png,
            Some("jpeg") => ImageType::Jpeg,
            _ => return,
        };
        self.edit(cx, |config| config.screenshot = format);
    }

    fn confirm_audio_mode(
        &mut self,
        label: Option<&SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = match label.and(self.audio_mode.selected(cx)).as_deref() {
            Some("all") => AudioMode::AllAudio,
            Some("selected") => AudioMode::SelectedApps,
            _ => return,
        };
        self.edit(cx, |config| config.audio_mode = mode);
        self.sync_preset(window, cx);
    }

    fn confirm_language(
        &mut self,
        label: Option<&SharedString>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(locale) = label.and(self.language.selected(cx)) {
            self.edit(cx, |config| config.language = locale);
        }
    }

    fn confirm_source(
        &mut self,
        label: Option<&SharedString>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(title) = label.and(self.source.selected(cx)) {
            self.edit(cx, |config| config.window = title);
        }
    }

    fn list_games(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = cx.background_spawn(async { nexory_capture::capture_windows() });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(games) => {
                        let options = games
                            .iter()
                            .map(|(hwnd, _, title)| (hwnd.to_string(), title.clone()))
                            .collect();
                        this.game.set(options, "", window, cx);
                        this.games = Some(games);
                    }
                    Err(error) => this.status = Some((error.to_string(), true)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_game(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.game.selected(cx);
        let Some(game) = self.games.as_ref().and_then(|games| {
            games
                .iter()
                .find(|(hwnd, _, _)| Some(hwnd.to_string()) == selected)
                .cloned()
        }) else {
            return;
        };
        self.adding_game = true;
        let service = self.service.clone();
        let (hwnd, pid, title) = game;
        let task = cx.background_spawn(async move {
            service.logged(Issue::Settings, || service.add_game(hwnd, pid))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.adding_game = false;
                this.status = Some(match result {
                    Ok(()) => {
                        this.games = None;
                        (t_with(cx, "game_added", &[("game", &title)]), false)
                    }
                    Err(error) => (error.to_string(), true),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Picks a folder with the native dialog owned by this window.
    fn pick_folder(
        &mut self,
        initial: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.is_busy() {
            return;
        }
        self.choosing_output = true;
        cx.notify();
        let hwnd = window_handle(window);
        let service = self.service.clone();
        let task = cx.background_spawn(async move {
            service.logged(Issue::Storage, || {
                service.choose_output_folder(hwnd, &initial)
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.choosing_output = false;
                match result {
                    Ok(Some(path)) => then(this, path, window, cx),
                    Ok(None) => {}
                    Err(error) => this.status = Some((error.to_string(), true)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_output(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let initial = self.draft.output.clone();
        self.pick_folder(initial, window, cx, |this, path, window, cx| {
            if path == this.draft.output {
                return;
            }
            if path == this.saved.output {
                this.edit(cx, |config| config.output = path);
                this.move_media = None;
                return;
            }
            this.prompt_move(path, window, cx);
        });
    }

    /// Asks whether saving to `output` moves the existing media there.
    fn prompt_move(&mut self, output: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let detail = format!(
            "{}\n\n{}: {}\n{}: {}",
            t(cx, "move_files_prompt_help"),
            t(cx, "current_output_folder"),
            self.saved.output.display(),
            t(cx, "new_output_folder"),
            output.display()
        );
        let (title, move_text, keep_text) = (
            t(cx, "move_files_prompt"),
            t(cx, "move_files"),
            t(cx, "keep_files"),
        );
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let choose = |view: gpui_kit::WeakEntity<Self>, output: PathBuf, move_media| {
                move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| {
                        this.move_media = Some(move_media);
                        this.edit(cx, |config| config.output = output.clone());
                    });
                    true
                }
            };
            alert
                .title(title.clone())
                .description(detail.clone())
                .confirm()
                .ok_text(move_text.clone())
                .ok_variant(ButtonVariant::Primary)
                .cancel_text(keep_text.clone())
                .on_ok(choose(view.clone(), output.clone(), true))
                .on_cancel(choose(view.clone(), output.clone(), false))
        });
    }

    fn import_medal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pick_folder(
            PathBuf::from("D:\\Medal"),
            window,
            cx,
            |this, source, _, cx| {
                this.medal = MedalState {
                    running: true,
                    message: Some(t(cx, "counting_medal")),
                    errors: Vec::new(),
                };
                let service = this.service.clone();
                let task = cx.background_spawn(async move { service.import_medal(&source) });
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    let _ = this.update(cx, |this, cx| {
                        this.medal = match result {
                            Ok(import) => MedalState {
                                running: false,
                                message: Some(t_with(
                                    cx,
                                    "medal_import_result",
                                    &[
                                        ("imported", &import.imported().to_string()),
                                        ("skipped", &import.skipped().to_string()),
                                        ("failed", &import.failed().len().to_string()),
                                    ],
                                )),
                                errors: import.failed().to_vec(),
                            },
                            Err(error) => MedalState {
                                running: false,
                                message: Some(error.to_string()),
                                errors: Vec::new(),
                            },
                        };
                        cx.notify();
                    });
                })
                .detach();
            },
        );
    }

    /// Saves the capture settings, then the upload settings, then calls `done` with whether
    /// everything saved.
    pub fn save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(bool, &mut Window, &mut App) + 'static,
    ) {
        if self.is_busy() || self.capture.is_some() {
            done(false, window, cx);
            return;
        }
        let done: SaveDone = Box::new(done);
        if !settings_dirty(&self.saved, &self.draft) && !self.recovery {
            self.save_upload(done, window, cx);
            return;
        }
        self.saving = true;
        self.status = Some((t(cx, "saving"), false));
        cx.notify();
        let service = self.service.clone();
        let config = self.draft.clone();
        let move_media = self.move_media;
        let task = cx.background_spawn(async move {
            let saved = service.logged(Issue::Settings, || {
                service.save_settings(config, move_media)
            });
            (saved, service.pending_media_move())
        });
        cx.spawn_in(window, async move |this, cx| {
            let (result, pending_move) = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = false;
                this.pending_move = pending_move;
                let ok = match result {
                    Ok(saved) => {
                        let language_changed = saved.config().language != this.saved.language;
                        this.saved = saved.config().clone();
                        this.draft = this.saved.clone();
                        this.recovery = false;
                        this.move_media = None;
                        let message = saved.messages().collect::<Vec<_>>().join("\n");
                        let failed = saved.capture_pending();
                        this.status = Some(if message.is_empty() {
                            (t(cx, "saved"), false)
                        } else {
                            (message, failed)
                        });
                        if language_changed {
                            let preference = this.saved.language.clone();
                            cx.update_global::<Language, _>(|language, _| {
                                language.apply(&preference, &i18n::system_locales())
                            });
                            window.refresh();
                        }
                        this.sync_inputs(window, cx);
                        this.sync_mic(cx);
                        !failed
                    }
                    Err(error) => {
                        this.status = Some((error.to_string(), true));
                        false
                    }
                };
                cx.notify();
                if ok {
                    this.save_upload(done, window, cx);
                } else {
                    done(false, window, cx);
                }
            });
        })
        .detach();
    }

    fn save_upload(&mut self, done: SaveDone, window: &mut Window, cx: &mut Context<Self>) {
        if self.upload.read(cx).is_dirty() {
            self.upload
                .update(cx, |upload, cx| upload.save(window, cx, done));
        } else {
            done(true, window, cx);
        }
    }

    fn retry_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.saving = true;
        cx.notify();
        let service = self.service.clone();
        let task = cx.background_spawn(async move {
            let result = service.logged(Issue::Move, || service.retry_media_move());
            (result, service.pending_media_move())
        });
        cx.spawn_in(window, async move |this, cx| {
            let (result, pending) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                this.pending_move = pending;
                this.status = Some(match result {
                    Ok((message, retry)) => (message, retry),
                    Err(error) => (error.to_string(), true),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn dismiss_move(&mut self, cx: &mut Context<Self>) {
        match self.service.dismiss_media_move() {
            Ok(()) => {
                self.pending_move = None;
                self.status = None;
            }
            Err(error) => self.status = Some((error.to_string(), true)),
        }
        cx.notify();
    }

    fn number(&self, field: Number) -> Input {
        Input::new(&self.numbers[field as usize]).small().w_24()
    }

    fn render_capture(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.is_busy();
        let config = &self.draft;
        let codec_note = match &self.codecs {
            Codecs::Failed => Some(t(cx, "codec_probe_failed")),
            Codecs::Supported(supported) if !supported.contains(&config.video_codec) => {
                Some(t(cx, "saved_codec_unsupported"))
            }
            _ => None,
        };
        let status = shell_state(cx).read(cx).capture.clone();
        card(t(cx, "capture"), cx)
            .child(row(
                label(t(cx, "capture_preset"), None, cx),
                select_slot(
                    220.,
                    Select::new(&self.preset.select).small().disabled(busy),
                ),
                cx,
            ))
            .when_some(status, |card, status| {
                let problem = status
                    .last_problem
                    .filter(|problem| *problem != status.message)
                    .map(|problem| t_with(cx, "capture_last_problem", &[("problem", &problem)]));
                let dot_color = if problem.is_some() {
                    cx.theme().warning
                } else {
                    cx.theme().muted_foreground
                };
                card.child(row(
                    label(t(cx, "capture_status"), None, cx),
                    v_flex()
                        .items_end()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .child(div().size(px(7.)).rounded_full().bg(dot_color))
                                .child(status.message),
                        )
                        .when_some(problem, |col, problem| col.child(muted(problem, cx))),
                    cx,
                ))
            })
            .child(row(
                label(t(cx, "resolution"), Some(t(cx, "0_0_uses_source_size")), cx),
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(self.number(Number::Width).disabled(busy))
                    .child(muted("×", cx))
                    .child(self.number(Number::Height).disabled(busy)),
                cx,
            ))
            .child(row(
                label(t(cx, "frame_rate_fps"), None, cx),
                select_slot(220., Select::new(&self.fps.select).small().disabled(busy)),
                cx,
            ))
            .child(row(
                label(t(cx, "bitrate_mbps"), None, cx),
                self.number(Number::Bitrate).disabled(busy),
                cx,
            ))
            .child(row(
                label(t(cx, "encoder"), None, cx),
                select_slot(
                    220.,
                    Select::new(&self.encoder.select).small().disabled(busy),
                ),
                cx,
            ))
            .child(row(
                label(t(cx, "video_codec"), codec_note, cx),
                select_slot(220., Select::new(&self.codec.select).small().disabled(busy)),
                cx,
            ))
            .child(row(
                label(t(cx, "source"), None, cx),
                select_slot(
                    220.,
                    Select::new(&self.source.select).small().disabled(busy),
                ),
                cx,
            ))
            .child(self.render_games(cx))
            .into_any_element()
    }

    fn render_games(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy() || self.adding_game;
        let actions = h_flex().gap_2().flex_wrap().justify_end().child(
            Button::new("view-discord-catalog")
                .small()
                .outline()
                .label(t(cx, "view_discord_game_list"))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Err(error) = this.service.open_discord_catalog() {
                        this.status = Some((error.to_string(), true));
                        cx.notify();
                    }
                })),
        );
        match &self.games {
            None => row(
                label(t(cx, "add_game"), None, cx),
                actions.child(
                    Button::new("list-games")
                        .small()
                        .outline()
                        .label(t(cx, "add_game"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| this.list_games(window, cx))),
                ),
                cx,
            ),
            Some(games) => full_row(cx)
                .child(label(
                    t(cx, "running_windows"),
                    Some(t(cx, "pick_the_game_window_to_remember_it_for")),
                    cx,
                ))
                .child(if games.is_empty() {
                    muted(t(cx, "open_the_game_first_then_refresh"), cx).into_any_element()
                } else {
                    Select::new(&self.game.select)
                        .small()
                        .disabled(busy)
                        .into_any_element()
                })
                .child(
                    actions
                        .child(
                            Button::new("add-game")
                                .small()
                                .primary()
                                .label(t(cx, "add_game"))
                                .disabled(
                                    busy || self.game.select.read(cx).selected_index(cx).is_none(),
                                )
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.add_game(window, cx)),
                                ),
                        )
                        .child(
                            Button::new("refresh-games")
                                .small()
                                .outline()
                                .label(t(cx, "refresh"))
                                .disabled(busy)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.list_games(window, cx)),
                                ),
                        )
                        .child(
                            Button::new("cancel-games")
                                .small()
                                .outline()
                                .label(t(cx, "cancel"))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.games = None;
                                    cx.notify();
                                })),
                        ),
                ),
        }
    }

    fn render_replay(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.is_busy() || self.capture.is_some();
        let locked = self.draft.buffer_locked;
        let lock_label = t(
            cx,
            if locked {
                "unlock_buffer_length"
            } else {
                "lock_buffer_length"
            },
        );
        card(t(cx, "replay_buffer"), cx)
            .child(row(
                label(t(cx, "storage"), None, cx),
                select_slot(
                    220.,
                    Select::new(&self.buffer_mode.select).small().disabled(busy),
                ),
                cx,
            ))
            .child(row(
                label(
                    t(cx, "clip_length_seconds"),
                    Some(t(cx, "clip_performance_help")),
                    cx,
                ),
                self.number(Number::Clip).disabled(busy),
                cx,
            ))
            .child(row(
                label(t(cx, "buffer_length_seconds"), None, cx),
                h_flex()
                    .gap_1p5()
                    .child(self.number(Number::Buffer).disabled(busy || locked))
                    .child(
                        Button::new("buffer-lock")
                            .small()
                            .outline()
                            .icon(Icon::new(if locked {
                                gpui_kit::assets::IconName::Lock
                            } else {
                                gpui_kit::assets::IconName::LockOpen
                            }))
                            .tooltip(lock_label)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit_fields(window, cx, |config| {
                                    config.buffer_locked = !config.buffer_locked
                                })
                            })),
                    ),
                cx,
            ))
            .children(self.draft.extra_replays.iter().map(|clip| {
                let seconds = clip.seconds;
                row(
                    label(t(cx, "extra_replay_length"), None, cx),
                    h_flex().gap_2().child(seconds.to_string()).child(
                        Button::new(crate::child_id("remove-replay", seconds.to_string()))
                            .small()
                            .ghost()
                            .icon(IconName::Delete)
                            .tooltip(t(cx, "remove_replay_length"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_fields(window, cx, |config| {
                                    config.extra_replays.retain(|clip| clip.seconds != seconds)
                                })
                            })),
                    ),
                    cx,
                )
            }))
            .into_any_element()
    }

    fn render_storage(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.is_busy();
        let theme = cx.theme();
        let highlight = theme.ring;
        let output_changed = self.draft.output != self.saved.output;
        let limited = self.draft.storage_limit_gb.is_some();
        let progress = shell_state(cx).read(cx).import;
        let output_path = self.draft.output.display().to_string();
        card(t(cx, "storage_settings"), cx)
            .when(self.focus_storage, |card| card.border_color(highlight))
            .child(row(
                label(t(cx, "output_folder"), None, cx),
                Button::new("choose-output")
                    .small()
                    .outline()
                    .tooltip(output_path.clone())
                    .disabled(busy)
                    .child(
                        h_flex()
                            .max_w(px(280.))
                            .items_center()
                            .gap_1p5()
                            .child(Icon::new(IconName::Folder).small().flex_none())
                            .child(div().min_w_0().truncate().child(output_path)),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.choose_output(window, cx))),
                cx,
            ))
            .when_some(
                self.move_media.filter(|_| output_changed),
                |card, moving| {
                    card.child(row(
                        muted(
                            t(
                                cx,
                                if moving {
                                    "move_files_on_save"
                                } else {
                                    "keep_files_on_save"
                                },
                            ),
                            cx,
                        ),
                        Button::new("change-move-choice")
                            .small()
                            .outline()
                            .label(t(cx, "change_move_choice"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let output = this.draft.output.clone();
                                this.prompt_move(output, window, cx)
                            })),
                        cx,
                    ))
                },
            )
            .child(row(
                label(t(cx, "storage_limit"), None, cx),
                h_flex()
                    .items_center()
                    .gap_2()
                    .when(limited, |limit| {
                        limit
                            .child(self.number(Number::StorageGb).disabled(busy))
                            .child(muted("GB", cx))
                    })
                    .child(
                        Switch::new("storage-limited")
                            .checked(limited)
                            .accessibility_label(t(cx, "storage_max_gb"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                let checked = *checked;
                                this.edit_fields(window, cx, |config| {
                                    config.storage_limit_gb =
                                        checked.then_some(Number::DEFAULT_STORAGE_GB)
                                })
                            })),
                    ),
                cx,
            ))
            .child(row(
                label(t(cx, "screenshot_format"), None, cx),
                select_slot(
                    220.,
                    Select::new(&self.screenshot.select).small().disabled(busy),
                ),
                cx,
            ))
            .child(
                full_row(cx)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(t(cx, "import_clips_from")))
                            .when_some(progress.filter(|_| self.medal.running), |row, progress| {
                                row.child(muted(
                                    format!("{}/{}", progress.done, progress.total),
                                    cx,
                                ))
                            })
                            .child(
                                Button::new("import-medal")
                                    .small()
                                    .outline()
                                    .label("Medal")
                                    .loading(self.medal.running)
                                    .disabled(busy || output_changed)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.import_medal(window, cx)
                                    })),
                            ),
                    )
                    .when(output_changed, |row| {
                        row.child(muted(t(cx, "save_output_before_import"), cx))
                    })
                    .when_some(
                        self.medal.message.clone().filter(|_| !self.medal.running),
                        |row, message| row.child(muted(message, cx)),
                    )
                    .when(!self.medal.errors.is_empty(), |row| {
                        row.child(muted(t(cx, "medal_import_errors"), cx)).children(
                            self.medal
                                .errors
                                .iter()
                                .map(|error| muted(error.clone(), cx)),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_general(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.is_busy();
        let toggle = |id: &'static str,
                      key: &str,
                      hint: Option<&str>,
                      checked: bool,
                      set: fn(&mut Config, bool),
                      cx: &mut Context<Self>| {
            let text = t(cx, key);
            row(
                label(text.clone(), hint.map(|hint| t(cx, hint)), cx),
                Switch::new(id)
                    .checked(checked)
                    .accessibility_label(text)
                    .disabled(busy)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        let checked = *checked;
                        this.edit(cx, |config| set(config, checked))
                    })),
                cx,
            )
        };
        let config = &self.draft;
        card(t(cx, "settings_general"), cx)
            .child(row(
                label(t(cx, "language"), None, cx),
                select_slot(
                    220.,
                    Select::new(&self.language.select).small().disabled(busy),
                ),
                cx,
            ))
            .child(toggle(
                "start-with-windows",
                "start_with_windows",
                None,
                config.start_with_windows,
                |config, on| config.start_with_windows = on,
                cx,
            ))
            .child(toggle(
                "check-for-updates",
                "check_for_updates",
                Some("update_check_description"),
                config.check_for_updates,
                |config, on| config.check_for_updates = on,
                cx,
            ))
            .child(toggle(
                "refresh-discord-catalog",
                "refresh_discord_catalog",
                Some("refresh_discord_catalog_description"),
                config.refresh_discord_catalog,
                |config, on| config.refresh_discord_catalog = on,
                cx,
            ))
            .child(toggle(
                "notification-popups",
                "notification_popups",
                None,
                config.notification_popups,
                |config, on| config.notification_popups = on,
                cx,
            ))
            .child(toggle(
                "notification-sounds",
                "notification_sounds",
                None,
                config.notification_sounds,
                |config, on| config.notification_sounds = on,
                cx,
            ))
            .into_any_element()
    }

    fn render_save_bar(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let dirty = self.is_dirty(cx);
        let busy = self.is_busy() || self.capture.is_some();
        let moving = shell_state(cx)
            .read(cx)
            .import
            .filter(|_| self.saving && self.move_media == Some(true));
        let status = match moving {
            Some(progress) => Some((
                format!(
                    "{} {}/{}",
                    t(cx, "moving_files"),
                    progress.done,
                    progress.total
                ),
                false,
            )),
            None => self.status.clone(),
        };
        div()
            .flex_none()
            .w_full()
            .min_w_0()
            .bg(theme.background)
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .max_w(px(840.))
                    .mx_auto()
                    .flex_wrap()
                    .when(compact, |bar| bar.px_4())
                    .when(!compact, |bar| bar.px_6())
                    .py_3()
                    .gap_x_3()
                    .gap_y_2()
                    .items_center()
                    .child(
                        div()
                            .id("settings-status")
                            .flex_1()
                            .min_w(px(140.))
                            .text_sm()
                            .max_h_12()
                            .overflow_y_scroll()
                            .when_some(status, |text, (message, failed)| {
                                text.text_color(if failed {
                                    theme.danger
                                } else {
                                    theme.muted_foreground
                                })
                                .child(message)
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .when_some(self.pending_move.clone(), |bar, from| {
                                bar.child(
                                    Button::new("retry-move")
                                        .small()
                                        .outline()
                                        .label(t(cx, "retry_media_move"))
                                        .tooltip(from)
                                        .disabled(busy)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.retry_move(window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("dismiss-move")
                                        .small()
                                        .outline()
                                        .label(t(cx, "leave_remaining_files"))
                                        .disabled(busy)
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.dismiss_move(cx)),
                                        ),
                                )
                            })
                            .child(
                                Button::new("discard-settings")
                                    .small()
                                    .outline()
                                    .label(t(cx, "discard_changes"))
                                    .disabled(busy || !dirty)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.discard(window, cx)),
                                    ),
                            )
                            .child(
                                Button::new("save-settings")
                                    .small()
                                    .primary()
                                    .label(t(cx, "save_settings"))
                                    .loading(self.saving)
                                    .disabled(busy || !(dirty || self.recovery))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save(window, cx, |_, _, _| {})
                                    })),
                            ),
                    ),
            )
    }
}

type ConfirmFn =
    fn(&mut SettingsView, Option<&SharedString>, &mut Window, &mut Context<SettingsView>);

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let compact = is_compact(window);
        let tabs = TabBar::new("settings-tabs")
            .underline()
            .when(compact, |tabs| tabs.small())
            .selected_index(self.tab.index())
            .children(
                SettingsTab::ALL
                    .into_iter()
                    .map(|tab| Tab::new().label(t(cx, tab.label_key()))),
            )
            .on_click(cx.listener(|this, index: &usize, window, cx| {
                this.select_tab(SettingsTab::from_index(*index), window, cx)
            }));
        let header = div()
            .flex_none()
            .w_full()
            .min_w_0()
            .border_b_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(840.))
                    .mx_auto()
                    .when(compact, |hdr| hdr.px_4().pt_4())
                    .when(!compact, |hdr| hdr.px_6().pt_5())
                    .gap_2()
                    .child(div().text_xl().font_semibold().child(t(cx, "settings")))
                    .child(tabs),
            );
        let banner = self.recovery.then(|| {
            h_flex()
                .gap_2()
                .p_3()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.warning)
                .text_sm()
                .text_color(theme.warning)
                .child(Icon::new(IconName::TriangleAlert))
                .child(t(cx, "capture_settings_recovery"))
        });
        let content = match self.tab {
            SettingsTab::Capture => settings_column(compact)
                .children(banner)
                .child(self.render_capture(cx))
                .child(self.render_replay(cx)),
            SettingsTab::Audio => settings_column(compact)
                .children(banner)
                .child(self.render_audio(cx)),
            SettingsTab::Shortcuts => settings_column(compact)
                .children(banner)
                .child(self.render_shortcuts(cx)),
            SettingsTab::Storage => settings_column(compact)
                .children(banner)
                .child(self.render_storage(cx)),
            SettingsTab::Uploads => settings_column(compact)
                .children(banner)
                .child(self.upload.clone()),
            SettingsTab::General => settings_column(compact)
                .children(banner)
                .child(self.render_general(cx)),
        };
        v_flex()
            .id("settings")
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .child(header)
            .child(
                v_flex()
                    .id("settings-scroll")
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .min_w_0()
                    .py_5()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(content),
            )
            .child(self.render_save_bar(compact, cx))
    }
}

impl Drop for SettingsView {
    fn drop(&mut self) {
        // The window is closing: serialize teardown against in-flight start/pause tasks off the UI thread.
        let service = self.service.clone();
        let capturing = self.capture.is_some();
        let metering = self.mic.is_running();
        let mic_token = metering.then(|| self.mic.advance_generation());
        if capturing {
            let _ = crate::hotkeys::advance_capture_generation();
        }
        if capturing || metering {
            std::thread::spawn(move || {
                if let Some((current, generation)) = mic_token {
                    let _gate = nexory_ui_shared::mic_meter::METER_GATE
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if current.load(std::sync::atomic::Ordering::Acquire) == generation {
                        service.mic_meter_stop(crate::OWNER);
                    }
                }
                if capturing {
                    crate::hotkeys::restore_hotkeys_on_drop(&service);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_tracks_any_draft_change() {
        let saved = Config::default();
        let mut draft = saved.clone();
        assert!(!settings_dirty(&saved, &draft));
        draft.fps = 120;
        assert!(settings_dirty(&saved, &draft));
        draft.fps = saved.fps;
        draft.hotkeys[2] = "Ctrl+Shift+S".into();
        assert!(settings_dirty(&saved, &draft));
        assert!(!settings_dirty(&draft.clone(), &draft));
    }

    #[test]
    fn a_locked_buffer_follows_the_longest_replay() {
        let mut config = Config {
            clip_seconds: 10,
            ..Config::default()
        };
        lock_buffer(&mut config);
        assert_eq!(config.buffer_seconds, 15);
        config.extra_replays.push(nexory_core::ReplayShortcut {
            seconds: 300,
            hotkey: String::new(),
        });
        lock_buffer(&mut config);
        assert_eq!(config.buffer_seconds, 300);
        config.buffer_locked = false;
        config.buffer_seconds = 42;
        lock_buffer(&mut config);
        assert_eq!(config.buffer_seconds, 42);
    }

    #[test]
    fn presets_match_and_apply() {
        let mut config = Config::default();
        assert_eq!(Preset::of(&config), Some(Preset::Balanced));
        config.bitrate_mbps = 13;
        assert_eq!(Preset::of(&config), None);
        Preset::High.apply(&mut config);
        assert_eq!(Preset::of(&config), Some(Preset::High));
        config.game_audio = false;
        assert_eq!(Preset::of(&config), None);
    }

    #[test]
    fn the_storage_field_only_edits_an_active_limit() {
        let mut config = Config::default();
        Number::StorageGb.set(&mut config, 20);
        assert_eq!(config.storage_limit_gb, None);
        assert_eq!(Number::StorageGb.get(&config), Number::DEFAULT_STORAGE_GB);
        config.storage_limit_gb = Some(10);
        Number::StorageGb.set(&mut config, 20);
        assert_eq!(config.storage_limit_gb, Some(20));
    }

    #[test]
    fn settings_tabs_round_trip_by_index() {
        for (i, tab) in SettingsTab::ALL.into_iter().enumerate() {
            assert_eq!(tab.index(), i);
            assert_eq!(SettingsTab::from_index(i), tab);
        }
        assert_eq!(SettingsTab::from_index(99), SettingsTab::Capture);
    }
}
