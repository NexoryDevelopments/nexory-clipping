//! The player page: one clip or screenshot, its transport and the trim timeline.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, DispatchPhase, Entity, EventEmitter,
    FocusHandle, FontFeatures, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement as _, Pixels, Point, Render,
    RenderImage, StatefulInteractiveElement as _, Styled as _, StyledImage as _, Subscription,
    Task, Window, canvas, div, fill, img, point, prelude::FluentBuilder as _, px, relative, size,
};
use nexory_core::{FileRevision, Kind};
use nexory_encode::{AudioEdit, TimelineEdit};
use nexory_player::{PlaybackSnapshot, Player, TrackMix, VideoFrame};
use nexory_service::AppService;
use nexory_service::catalog_query::{Card, LibraryPage};
use nexory_ui_shared::{
    NexoryService, Route, ShellState, generated_titles, list_library, t, t_with, title_of, toast,
};

use crate::timeline::{
    DragTarget, EXPORT_SPEEDS, LaneBackdropCache, LanePaint, PlaybackJump, TimelineState,
    paint_lane, time_at,
};
use crate::{
    KEY_CONTEXT, NextMedia, NudgeBack, NudgeForward, PrevMedia, RedoEdit, SplitSegment, StepBack,
    StepForward, ToggleFullscreen, ToggleMute, TogglePlay, UndoEdit,
};

/// The page column, as in the original player.
const MAX_WIDTH: f32 = 1320.;
const PLAYBACK_SPEEDS: [f32; 5] = [0.25, 0.5, 1.0, 1.5, 2.0];
/// How close to a trim edge a press grabs it.
const HANDLE_SLOP: f32 = 6.;
const LANE_HEIGHT: f32 = 40.;
/// Keyframe-snapped ranges closer than this to the request count as unchanged.
const SNAP_TOLERANCE: f64 = 0.005;

/// Asks the shell to leave the player.
pub enum PlayerEvent {
    Close,
}

/// Which bar a pointer drag scrubs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Area {
    Seek,
    Lanes,
}

enum Stage {
    Idle,
    Loading,
    Video,
    Still(Arc<RenderImage>),
    Busy,
    Failed(String),
}

pub struct PlayerView {
    service: Arc<AppService>,
    focus: FocusHandle,
    /// The route's file: a library key, or an absolute path from a notification.
    route_file: Option<String>,
    prev_file: Option<String>,
    next_file: Option<String>,
    card: Option<Card>,
    stage: Stage,
    player: Option<Player>,
    frame: Option<Arc<RenderImage>>,
    snapshot: PlaybackSnapshot,
    /// Quantized physical viewport bounds sent to the decoder's GPU downscaler.
    stage_max: Rc<Cell<(u32, u32)>>,
    applied_max: (u32, u32),
    resize_task: Option<Task<()>>,
    volume: f32,
    muted: bool,
    speed: f32,
    solo: Option<usize>,
    trimming: bool,
    timeline: Option<TimelineState>,
    /// Exporting, deleting or saving: controls are disabled and the page cannot close.
    busy: bool,
    waveform_request: Option<String>,
    requests: u64,
    drag: Option<(DragTarget, Area)>,
    seek_bounds: Rc<Cell<Bounds<Pixels>>>,
    lane_bounds: Rc<Cell<Bounds<Pixels>>>,
    lane_cache: LaneBackdropCache,
    master_slider: Entity<SliderState>,
    track_slider: Entity<SliderState>,
    /// Loading and frame delivery for the open file; cleared on close.
    tasks: Vec<Task<()>>,
    waveform_task: Option<Task<()>>,
    /// An export, delete or save; it outlives closing the decoder.
    job: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PlayerEvent> for PlayerView {}

impl PlayerView {
    pub fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let master_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(1.)
                .step(0.01)
                .default_value(1.)
        });
        let track_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(2.)
                .step(0.01)
                .default_value(1.)
        });
        let subscriptions = vec![
            cx.subscribe(&master_slider, |this, _, event: &SliderEvent, cx| {
                if let SliderEvent::Change(value) = event {
                    this.volume = value.start();
                    this.muted = false;
                    this.apply_mix();
                    cx.notify();
                }
            }),
            cx.subscribe(&track_slider, |this, _, event: &SliderEvent, cx| {
                if let SliderEvent::Change(value) = event {
                    let volume = f64::from(value.start());
                    this.edit_track_volume(volume, cx);
                }
            }),
        ];
        Self {
            service: cx.global::<NexoryService>().0.clone(),
            focus: cx.focus_handle(),
            route_file: None,
            prev_file: None,
            next_file: None,
            card: None,
            stage: Stage::Idle,
            player: None,
            frame: None,
            snapshot: PlaybackSnapshot::default(),
            stage_max: Rc::new(Cell::new((1280, 720))),
            applied_max: (1280, 720),
            resize_task: None,
            volume: 1.0,
            muted: false,
            speed: 1.0,
            solo: None,
            trimming: false,
            timeline: None,
            busy: false,
            waveform_request: None,
            requests: 0,
            drag: None,
            seek_bounds: Rc::default(),
            lane_bounds: Rc::default(),
            lane_cache: LaneBackdropCache::default(),
            master_slider,
            track_slider,
            tasks: Vec::new(),
            waveform_task: None,
            job: None,
            _subscriptions: subscriptions,
        }
    }

    /// The file this page shows, as the route names it.
    pub fn route_file(&self) -> Option<&str> {
        self.route_file.as_deref()
    }

    /// Whether the page may be left; an export or delete in flight keeps it open.
    pub fn can_close(&self) -> bool {
        !self.busy
    }

    /// Shows `file` (a library key or an absolute path), replacing whatever was open.
    pub fn open(
        &mut self,
        file: String,
        open_trim: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close(window, cx);
        self.route_file = Some(file.clone());
        self.trimming = open_trim;
        self.stage = Stage::Loading;
        self.focus.focus(window, cx);
        let service = self.service.clone();
        let filter = cx.global::<ShellState>().0.read(cx).library_filter.clone();
        let titles = generated_titles(cx);
        let page = LibraryPage {
            kind: Kind::Clip,
            query: String::new(),
            game: String::new(),
            media_type: String::new(),
            favorites_only: false,
            generated_titles: titles.clone(),
            offset: 0,
            version: None,
            scan: false,
            target: Some(file),
        };
        let lookup = cx.background_spawn(async move {
            let card = list_library(&service, page)
                .map(|cards| cards.cards.into_iter().next())
                .map_err(|error| error.to_string())?;
            let Some(card) = card else {
                return Ok(None);
            };
            let neighbor_page = match filter.filter(|f| f.kind == card.entry.kind) {
                Some(filter) => LibraryPage {
                    kind: filter.kind,
                    query: filter.query,
                    game: filter.game,
                    media_type: filter.media_type,
                    favorites_only: filter.favorites_only,
                    generated_titles: titles,
                    offset: 0,
                    version: None,
                    scan: false,
                    target: None,
                },
                None => LibraryPage {
                    kind: card.entry.kind,
                    query: String::new(),
                    game: String::new(),
                    media_type: String::new(),
                    favorites_only: false,
                    generated_titles: titles,
                    offset: 0,
                    version: None,
                    scan: false,
                    target: None,
                },
            };
            let (prev, next) = service
                .library_neighbors(neighbor_page, &card.entry.file)
                .unwrap_or((None, None));
            Ok(Some((card, prev, next)))
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = lookup.await;
            let _ = this.update_in(cx, |view, window, cx| match result {
                Ok(Some((card, prev, next))) => {
                    view.prev_file = prev;
                    view.next_file = next;
                    view.load(card, window, cx);
                }
                Ok(None) => view.fail(t(cx, "media_load_failed"), cx),
                Err(error) => view.fail(error, cx),
            });
        });
        self.tasks.push(task);
        cx.notify();
    }

    /// Stops playback and releases the decoder, WASAPI output and every frame.
    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.release_media(window, cx);
        self.route_file = None;
        self.prev_file = None;
        self.next_file = None;
        self.card = None;
        self.timeline = None;
        self.snapshot = PlaybackSnapshot::default();
        self.solo = None;
        self.speed = 1.0;
        self.trimming = false;
        cx.notify();
    }

    /// Drops the decoder off the foreground thread (pausing audio at once), cancels loads, and
    /// frees any active GPU frame, still image, or cached waveform lane images.
    fn release_media(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(player) = self.release_media_take_player(window, cx) {
            player.pause();
            cx.background_spawn(async move {
                drop(player);
            })
            .detach();
        }
    }

    fn release_media_take_player(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Player> {
        self.cancel_waveforms();
        self.tasks.clear();
        self.resize_task = None;
        let player = self.player.take();
        self.drag = None;
        self.lane_cache.clear(window, cx);
        if let Some(frame) = self.frame.take() {
            cx.drop_image(frame, Some(window));
        }
        if let Stage::Still(image) = std::mem::replace(&mut self.stage, Stage::Idle) {
            cx.drop_image(image, Some(window));
        }
        player
    }

    fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        self.service.report_playback_error();
        self.stage = Stage::Failed(message);
        cx.notify();
    }

    fn load(&mut self, card: Card, window: &mut Window, cx: &mut Context<Self>) {
        let service = self.service.clone();
        if card.entry.kind == Kind::Screenshot {
            let (generation, file) = (card.media_generation, card.entry.file.clone());
            let (max_w, max_h) = self.stage_max.get();
            let cap = (max_w.max(1920), max_h.max(1080));
            let decode =
                cx.background_spawn(async move { decode_still(&service, generation, &file, cap) });
            self.card = Some(card);
            self.trimming = false;
            let task = cx.spawn(async move |this, cx| {
                let image = decode.await;
                let _ = this.update(cx, |view, cx| match image {
                    Some(image) => {
                        view.stage = Stage::Still(image);
                        cx.notify();
                    }
                    None => view.fail(t(cx, "media_load_failed"), cx),
                });
            });
            self.tasks.push(task);
            return;
        }
        // The playback thread signals each new frame; one flag coalesces bursts into one wakeup.
        let (wake, mut wakeups) = mpsc::unbounded();
        let pending = Arc::new(AtomicBool::new(false));
        let signalled = pending.clone();
        let on_frame = move || {
            if !signalled.swap(true, Ordering::AcqRel) {
                let _ = wake.unbounded_send(());
            }
        };
        let path = card.media_path.clone();
        let labels = card.entry.audio_tracks.clone().unwrap_or_default();
        let order = card.entry.track_order_version;
        let initial_max = self.stage_max.get();
        self.applied_max = initial_max;
        let opening = cx.background_spawn(async move {
            Player::open_with_max_size(&path, &labels, order, initial_max, on_frame)
                .map_err(|error| error.message())
        });
        self.card = Some(card);
        let task = cx.spawn_in(window, async move |this, cx| {
            let player = opening.await;
            let attached = this
                .update_in(cx, |view, window, cx| view.attach(player, window, cx))
                .unwrap_or(false);
            if !attached {
                return;
            }
            while wakeups.next().await.is_some() {
                pending.store(false, Ordering::Release);
                if this
                    .update_in(cx, |view, window, cx| view.pull_frame(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        self.tasks.push(task);
    }

    fn attach(
        &mut self,
        player: Result<Player, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (player, Some(card)) = (player, &self.card) else {
            return false;
        };
        let player = match player {
            Ok(player) => player,
            Err(error) => {
                let message = format!("{} {error}", t(cx, "media_load_failed"));
                self.fail(message, cx);
                return false;
            }
        };
        let snapshot = player.snapshot();
        let labels = card.entry.audio_tracks.clone().unwrap_or_default();
        let timeline = TimelineState::new(
            snapshot.duration,
            &labels,
            snapshot.audio_track_count,
            card.entry.timeline.as_ref(),
        );
        let volume = timeline.tracks.first().map_or(1.0, |track| track.volume);
        self.track_slider
            .update(cx, |slider, cx| slider.set_value(volume as f32, window, cx));
        self.timeline = Some(timeline);
        self.snapshot = snapshot;
        self.player = Some(player);
        self.stage = Stage::Video;
        self.apply_mix();
        self.apply_speed();
        if self.trimming {
            self.load_waveforms(cx);
        }
        self.pull_frame(window, cx);
        true
    }

    fn pull_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(player) = &self.player else {
            return;
        };
        self.snapshot = player.snapshot();
        if self.trimming
            && self.snapshot.playing
            && let Some(timeline) = &self.timeline
            && let Some(jump) = timeline.next_playback_time(self.snapshot.position)
        {
            match jump {
                PlaybackJump::Seek(next) => {
                    player.seek(next);
                    self.snapshot.position = next;
                }
                PlaybackJump::End(end) => {
                    player.pause();
                    player.seek(end);
                    self.snapshot.position = end;
                    self.snapshot.playing = false;
                }
            }
        }
        if let Some(latest) = player.take_latest_frame()
            && let Some(image) = frame_image(latest)
            && let Some(old) = self.frame.replace(image)
        {
            cx.drop_image(old, Some(window));
        }
        let target_max = self.stage_max.get();
        if target_max != self.applied_max && self.resize_task.is_none() {
            self.schedule_preview_resize(window, cx);
        }
        cx.notify();
    }

    fn schedule_preview_resize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.resize_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let _ = this.update(cx, |view, _| {
                view.resize_task = None;
                let target = view.stage_max.get();
                if target != view.applied_max
                    && let Some(player) = &view.player
                {
                    view.applied_max = target;
                    player.set_max_preview_size(target.0, target.1);
                }
            });
        }));
    }

    fn cancel_waveforms(&mut self) {
        self.waveform_task = None;
        if let Some(request) = self.waveform_request.take() {
            self.service.cancel_waveforms(&request);
        }
        if let Some(timeline) = &mut self.timeline {
            timeline.waveforms_loading = false;
        }
    }

    fn load_waveforms(&mut self, cx: &mut Context<Self>) {
        let (Some(card), Some(timeline)) = (&self.card, &mut self.timeline) else {
            return;
        };
        if timeline.waveforms.is_some() || timeline.waveforms_loading || timeline.tracks.is_empty()
        {
            return;
        }
        timeline.waveforms_loading = true;
        timeline.waveform_error = false;
        self.requests += 1;
        let request = format!("player-{}", self.requests);
        self.waveform_request = Some(request.clone());
        let service = self.service.clone();
        let (file, revision) = (card.entry.file.clone(), card.revision.clone());
        let executor = cx.background_executor().clone();
        let load = cx.background_spawn(async move {
            // Another view's media request holds the slot briefly; retry like the web editor.
            for _ in 0..10 {
                match service.clip_waveforms(&file, revision.clone(), request.clone()) {
                    Err(error) if error.to_string().starts_with("Another media request") => {
                        executor.timer(Duration::from_millis(100)).await;
                    }
                    result => return result.map_err(|error| error.to_string()),
                }
            }
            Err("busy".to_owned())
        });
        self.waveform_task = Some(cx.spawn(async move |this, cx| {
            let result = load.await;
            let _ = this.update(cx, |view, cx| {
                view.waveform_request = None;
                if let Some(timeline) = &mut view.timeline {
                    timeline.waveforms_loading = false;
                    match result {
                        Ok(peaks) => timeline.waveforms = Some(peaks),
                        Err(_) => timeline.waveform_error = true,
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Sends the current mix to the audio thread. Outside trim mode the clip plays unedited.
    fn apply_mix(&self) {
        let (Some(player), Some(timeline)) = (&self.player, &self.timeline) else {
            return;
        };
        let solo = if self.trimming { None } else { self.solo };
        let mut mix = timeline.to_mix_config(self.volume, self.muted, solo);
        if !self.trimming {
            mix.trim_start = 0.0;
            mix.trim_end = f64::INFINITY;
            mix.tracks.fill(TrackMix::default());
        }
        player.set_mix(mix);
    }

    fn current_speed(&self) -> f32 {
        match &self.timeline {
            Some(timeline) if self.trimming => timeline.speed as f32,
            _ => self.speed,
        }
    }

    fn apply_speed(&self) {
        if let Some(player) = &self.player {
            player.set_speed(self.current_speed());
        }
    }

    fn set_speed(&mut self, speed: f32, cx: &mut Context<Self>) {
        match &mut self.timeline {
            Some(timeline) if self.trimming => {
                if (timeline.speed - f64::from(speed)).abs() > 1e-6 {
                    timeline.record_undo();
                    timeline.speed = f64::from(speed);
                }
            }
            _ => self.speed = speed,
        }
        self.apply_speed();
        cx.notify();
    }

    fn set_solo(&mut self, solo: Option<usize>, cx: &mut Context<Self>) {
        self.solo = solo;
        self.apply_mix();
        cx.notify();
    }

    fn toggle_trim(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.trimming = !self.trimming;
        if self.trimming {
            self.load_waveforms(cx);
        }
        self.apply_mix();
        self.apply_speed();
        cx.notify();
    }

    fn seek(&mut self, time: f64, cx: &mut Context<Self>) {
        if let Some(player) = &self.player {
            let time = time.clamp(0.0, self.snapshot.duration);
            player.seek(time);
            self.snapshot.position = time;
            cx.notify();
        }
    }

    fn toggle_play(&mut self, _: &TogglePlay, _: &mut Window, _: &mut Context<Self>) {
        if let Some(player) = self.player.as_ref().filter(|_| !self.busy) {
            player.toggle_play();
        }
    }

    fn step(&mut self, frames: i32, cx: &mut Context<Self>) {
        let Some(player) = self.player.as_ref().filter(|_| !self.busy) else {
            return;
        };
        if self.snapshot.playing {
            self.seek(self.snapshot.position + 5.0 * f64::from(frames), cx);
        } else {
            player.step_frame(frames);
        }
    }

    fn step_back(&mut self, _: &StepBack, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .card
            .as_ref()
            .is_some_and(|card| card.entry.kind == Kind::Screenshot)
        {
            self.open_prev(window, cx);
            return;
        }
        self.step(-1, cx);
    }

    fn step_forward(&mut self, _: &StepForward, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .card
            .as_ref()
            .is_some_and(|card| card.entry.kind == Kind::Screenshot)
        {
            self.open_next(window, cx);
            return;
        }
        self.step(1, cx);
    }

    fn open_prev(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy
            && let Some(file) = self.prev_file.clone()
        {
            self.navigate(file, window, cx);
        }
    }

    fn open_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.busy
            && let Some(file) = self.next_file.clone()
        {
            self.navigate(file, window, cx);
        }
    }

    fn on_prev_media(&mut self, _: &PrevMedia, window: &mut Window, cx: &mut Context<Self>) {
        self.open_prev(window, cx);
    }

    fn on_next_media(&mut self, _: &NextMedia, window: &mut Window, cx: &mut Context<Self>) {
        self.open_next(window, cx);
    }

    fn toggle_fullscreen(
        &mut self,
        _: &ToggleFullscreen,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.busy {
            window.toggle_fullscreen();
            cx.notify();
        }
    }

    fn nudge_back(&mut self, _: &NudgeBack, _: &mut Window, cx: &mut Context<Self>) {
        self.seek(self.snapshot.position - 1.0, cx);
    }

    fn nudge_forward(&mut self, _: &NudgeForward, _: &mut Window, cx: &mut Context<Self>) {
        self.seek(self.snapshot.position + 1.0, cx);
    }

    fn toggle_mute(&mut self, _: &ToggleMute, _: &mut Window, cx: &mut Context<Self>) {
        self.muted = !self.muted;
        self.apply_mix();
        cx.notify();
    }

    fn sync_track_slider(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let volume = self
            .timeline
            .as_ref()
            .and_then(|timeline| {
                let ix = timeline.selected_audio_track()?;
                timeline.tracks.get(ix).map(|track| track.volume)
            })
            .unwrap_or(1.0);
        self.track_slider
            .update(cx, |slider, cx| slider.set_value(volume as f32, window, cx));
    }

    fn select_lane(
        &mut self,
        lane: usize,
        at_time: Option<f64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(timeline) = &mut self.timeline else {
            return;
        };
        timeline.select_lane(lane, at_time);
        self.sync_track_slider(window, cx);
        cx.notify();
    }

    /// Changes the selected audio track's volume (coalesced into one undo step) and previews live.
    fn edit_track_volume(&mut self, volume: f64, cx: &mut Context<Self>) {
        let Some(timeline) = self.timeline.as_mut().filter(|_| !self.busy) else {
            return;
        };
        let Some(track_ix) = timeline.selected_audio_track() else {
            return;
        };
        if !timeline.track_editable(track_ix) {
            return;
        }
        if (timeline.tracks[track_ix].volume - volume).abs() <= 1e-6 {
            return;
        }
        timeline.record_volume_undo(track_ix);
        timeline.tracks[track_ix].volume = volume;
        self.apply_mix();
        cx.notify();
    }

    /// Changes the selected audio track and previews the result live.
    fn edit_track(&mut self, edit: impl FnOnce(&mut AudioEdit), cx: &mut Context<Self>) {
        let Some(timeline) = self.timeline.as_mut().filter(|_| !self.busy) else {
            return;
        };
        let Some(track_ix) = timeline.selected_audio_track() else {
            return;
        };
        if !timeline.track_editable(track_ix) {
            return;
        }
        timeline.record_undo();
        if let Some(track) = timeline.selected_audio() {
            edit(track);
        }
        self.apply_mix();
        cx.notify();
    }

    fn split_segment(&mut self, cx: &mut Context<Self>) {
        let Some(timeline) = self
            .timeline
            .as_mut()
            .filter(|_| self.trimming && !self.busy)
        else {
            return;
        };
        if timeline.split_at(self.snapshot.position) {
            self.apply_mix();
            cx.notify();
        }
    }

    fn remove_segment(&mut self, cx: &mut Context<Self>) {
        let Some(timeline) = self
            .timeline
            .as_mut()
            .filter(|_| self.trimming && !self.busy)
        else {
            return;
        };
        if timeline.remove_selected_segment() {
            self.apply_mix();
            cx.notify();
        }
    }

    fn reset_lane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(timeline) = self
            .timeline
            .as_mut()
            .filter(|_| self.trimming && !self.busy)
        else {
            return;
        };
        if timeline.reset_selected_lane() {
            self.sync_track_slider(window, cx);
            self.apply_mix();
            cx.notify();
        }
    }

    fn toggle_mute_segment(&mut self, cx: &mut Context<Self>) {
        let Some(timeline) = self
            .timeline
            .as_mut()
            .filter(|_| self.trimming && !self.busy)
        else {
            return;
        };
        if timeline.toggle_mute_selected_segment() {
            self.apply_mix();
            cx.notify();
        }
    }

    fn undo_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(timeline) = self
            .timeline
            .as_mut()
            .filter(|_| self.trimming && !self.busy)
        else {
            return;
        };
        if timeline.undo() {
            self.sync_track_slider(window, cx);
            self.apply_mix();
            self.apply_speed();
            cx.notify();
        }
    }

    fn redo_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(timeline) = self
            .timeline
            .as_mut()
            .filter(|_| self.trimming && !self.busy)
        else {
            return;
        };
        if timeline.redo() {
            self.sync_track_slider(window, cx);
            self.apply_mix();
            self.apply_speed();
            cx.notify();
        }
    }

    fn on_split_segment(&mut self, _: &SplitSegment, _: &mut Window, cx: &mut Context<Self>) {
        self.split_segment(cx);
    }

    fn on_undo_edit(&mut self, _: &UndoEdit, window: &mut Window, cx: &mut Context<Self>) {
        self.undo_edit(window, cx);
    }

    fn on_redo_edit(&mut self, _: &RedoEdit, window: &mut Window, cx: &mut Context<Self>) {
        self.redo_edit(window, cx);
    }

    fn bounds(&self, area: Area) -> Bounds<Pixels> {
        match area {
            Area::Seek => self.seek_bounds.get(),
            Area::Lanes => self.lane_bounds.get(),
        }
    }

    fn begin_drag(
        &mut self,
        area: Area,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.player.is_none() {
            return;
        }
        let bounds = self.bounds(area);
        let target = if area == Area::Lanes {
            let Some(timeline) = &mut self.timeline else {
                return;
            };
            let lane_count = 1 + timeline.tracks.len();
            let step = LANE_HEIGHT + 4.;
            let clicked_lane = ((f32::from(position.y - bounds.origin.y) / step)
                .floor()
                .max(0.) as usize)
                .min(lane_count.saturating_sub(1));
            let clicked_time = time_at(position.x, bounds, timeline.duration);
            let near = |time: f64| {
                let x = bounds.origin.x + bounds.size.width * timeline.fraction(time);
                f32::from(position.x - x).abs() <= HANDLE_SLOP
            };
            let grab = if clicked_lane == timeline.selected_lane
                && let Some([start, end]) = timeline.selected_range()
            {
                if near(start) {
                    Some(DragTarget::TrimStart)
                } else if near(end) {
                    Some(DragTarget::TrimEnd)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(edge) = grab {
                timeline.record_undo();
                edge
            } else {
                timeline.select_lane(clicked_lane, Some(clicked_time));
                self.sync_track_slider(window, cx);
                DragTarget::Playhead
            }
        } else {
            DragTarget::Playhead
        };
        if target != DragTarget::Playhead
            && let Some(player) = &self.player
        {
            // Trimming previews the edge frame, as the web editor did.
            player.pause();
        }
        self.drag = Some((target, area));
        self.drag_to(position, cx);
    }

    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some((target, area)) = self.drag else {
            return;
        };
        let bounds = self.bounds(area);
        let Some(timeline) = &mut self.timeline else {
            return;
        };
        let landed = timeline.set_edge(target, time_at(position.x, bounds, timeline.duration));
        if target != DragTarget::Playhead {
            self.apply_mix();
        }
        self.seek(landed, cx);
    }

    fn end_drag(&mut self, cx: &mut Context<Self>) {
        if self.drag.take().is_some() {
            cx.notify();
        }
    }

    fn file_action(&mut self, action: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = &self.card else {
            return;
        };
        let (service, file) = (self.service.clone(), card.entry.file.clone());
        let task = cx.background_spawn(async move {
            service
                .file_action(action, &file)
                .map_err(|error| error.to_string())
        });
        let copied = t(cx, "file_copied");
        cx.spawn_in(window, async move |_, cx| {
            let result = task.await;
            let _ = cx.update(|window, cx| match result {
                Ok(()) if action == "copy" => window.push_notification(toast(copied), cx),
                Ok(()) => {}
                Err(error) => window.push_notification(toast(error), cx),
            });
        })
        .detach();
    }

    fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = &self.card else {
            return;
        };
        let (service, file) = (self.service.clone(), card.entry.file.clone());
        let owner = window_handle(window);
        let task = cx.background_spawn(async move {
            service
                .download_clip(owner, &file)
                .map_err(|error| error.to_string())
        });
        cx.spawn_in(window, async move |_, cx| {
            if let Err(error) = task.await {
                let _ = cx.update(|window, cx| window.push_notification(toast(error), cx));
            }
        })
        .detach();
    }

    /// Shows `file` and points the route at it, so the shell keeps this page.
    fn navigate(&mut self, file: String, window: &mut Window, cx: &mut Context<Self>) {
        self.open(file.clone(), false, window, cx);
        cx.global::<ShellState>().0.clone().update(cx, |state, cx| {
            state.route = Route::Player {
                file,
                open_trim: false,
            };
            cx.notify();
        });
    }

    fn save_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(card), Some(timeline)) = (&self.card, &self.timeline) else {
            return;
        };
        if self.busy {
            return;
        }
        let edit = timeline.to_edit();
        let (service, file, revision) = (
            self.service.clone(),
            card.entry.file.clone(),
            card.revision.clone(),
        );
        let saved = edit.clone();
        let task = cx.background_spawn(async move {
            service
                .save_timeline(&file, &revision, saved)
                .map_err(|error| error.to_string())
        });
        self.busy = true;
        self.job = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.busy = false;
                match result {
                    Ok(()) => {
                        if let Some(card) = &mut view.card {
                            card.entry.timeline = Some(edit);
                        }
                        window.push_notification(toast(t(cx, "timeline_edit_saved")), cx);
                    }
                    Err(error) => window.push_notification(toast(error), cx),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Checks where keyframes put the cut, then exports or asks first.
    fn export(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(card), Some(timeline)) = (&self.card, &self.timeline) else {
            return;
        };
        if self.busy {
            return;
        }
        let edit = timeline.to_edit();
        let (service, file, revision) = (
            self.service.clone(),
            card.entry.file.clone(),
            card.revision.clone(),
        );
        let video = edit.video.clone();
        let preview = cx.background_spawn(async move {
            service
                .preview_trim(&file, revision, &video)
                .map_err(|error| error.to_string())
        });
        self.busy = true;
        self.job = Some(cx.spawn_in(window, async move |this, cx| {
            let actual = preview.await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.busy = false;
                cx.notify();
                match actual {
                    Ok(actual) => view.confirm_export(edit, actual, replace, window, cx),
                    Err(error) => window.push_notification(toast(error), cx),
                }
            });
        }));
        cx.notify();
    }

    fn confirm_export(
        &mut self,
        edit: TimelineEdit,
        actual: Vec<[f64; 2]>,
        replace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let snapped = !ranges_match(&actual, &edit.video);
        if !snapped && !replace {
            self.run_export(edit, false, window, cx);
            return;
        }
        let mut lines = Vec::new();
        if replace {
            lines.push(t(cx, "replace_original_help"));
        }
        if snapped {
            lines.push(t(cx, "export_keyframe_ranges"));
            lines.extend(actual.iter().map(|[lo, hi]| format!("{lo:.2}–{hi:.2} s")));
        }
        let description = lines.join("\n");
        let title = t(
            cx,
            if replace {
                "replace_original"
            } else {
                "continue_export"
            },
        );
        let cancel = t(cx, "cancel");
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (view, edit) = (view.clone(), edit.clone());
            alert
                .title(title.clone())
                .description(description.clone())
                .confirm()
                .ok_text(title.clone())
                .ok_variant(if replace {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Primary
                })
                .cancel_text(cancel.clone())
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |view, cx| {
                        view.run_export(edit.clone(), replace, window, cx)
                    });
                    true
                })
        });
    }

    fn run_export(
        &mut self,
        edit: TimelineEdit,
        replace: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(card), Some(timeline)) = (&self.card, &self.timeline) else {
            return;
        };
        if self.busy {
            return;
        }
        let (service, file, revision) = (
            self.service.clone(),
            card.entry.file.clone(),
            card.revision.clone(),
        );
        let range = (0.0, timeline.duration);
        let source = file.clone();
        self.busy = true;
        // Drop the decoder inside the background job before rewriting the file so the UI thread never blocks.
        let old_player = self.release_media_take_player(window, cx);
        if let Some(player) = &old_player {
            player.pause();
        }
        let task = cx.background_spawn(async move {
            drop(old_player);
            service
                .trim_clip(source, &revision, range, replace, Some(edit))
                .map_err(|error| error.to_string())
        });
        self.stage = Stage::Busy;
        self.job = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.busy = false;
                let next = match result {
                    Ok(saved) => {
                        let key = if saved.indexed {
                            "trim_saved"
                        } else {
                            "trim_saved_index_failed"
                        };
                        window.push_notification(toast(t(cx, key)), cx);
                        saved.file
                    }
                    Err(error) => {
                        window.push_notification(toast(error), cx);
                        file
                    }
                };
                view.navigate(next, window, cx);
            });
        }));
        cx.notify();
    }

    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = &self.card else {
            return;
        };
        if self.busy {
            return;
        }
        let uploaded = card.entry.upload_url.is_some();
        let title = t_with(cx, "delete_item", &[("title", &title_of(&card.entry, cx))]);
        let (title, description, ok) = if uploaded {
            (
                t(cx, "remove_local_copy"),
                t(cx, "remove_local_copy_help"),
                t(cx, "remove_local_copy"),
            )
        } else {
            (
                title,
                t(cx, "this_permanently_removes_the_file_from_disk"),
                t(cx, "delete_permanently"),
            )
        };
        let cancel = t(cx, "cancel");
        let view = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            alert
                .title(title.clone())
                .description(description.clone())
                .confirm()
                .ok_text(ok.clone())
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(cancel.clone())
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |view, cx| view.delete(window, cx));
                    true
                })
        });
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(card) = &self.card else {
            return;
        };
        if self.busy {
            return;
        }
        let files = [FileRevision {
            file: card.entry.file.clone(),
            size: card.entry.size,
            revision: card.revision.clone(),
        }];
        let (service, generation, file) = (
            self.service.clone(),
            card.media_generation,
            card.entry.file.clone(),
        );
        self.busy = true;
        // Drop the decoder inside the background job before deleting the file so the UI thread never blocks.
        let old_player = self.release_media_take_player(window, cx);
        if let Some(player) = &old_player {
            player.pause();
        }
        let task = cx.background_spawn(async move {
            drop(old_player);
            service
                .delete_files(&files, generation)
                .map_err(|error| error.to_string())
        });
        // Without a timeline the busy stage shows no "Exporting" label.
        self.timeline = None;
        self.stage = Stage::Busy;
        self.job = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.busy = false;
                match result {
                    Ok(failed) if failed.is_empty() => {
                        view.close(window, cx);
                        cx.emit(PlayerEvent::Close);
                    }
                    Ok(failed) => {
                        let count = failed.len().to_string();
                        let message = t_with(cx, "delete_failed", &[("count", &count)]);
                        window.push_notification(toast(message), cx);
                        view.open(file, false, window, cx);
                    }
                    Err(error) => {
                        window.push_notification(toast(error), cx);
                        view.open(file, false, window, cx);
                    }
                }
            });
        }));
        cx.notify();
    }

    fn render_header(
        &self,
        compact: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let card = self.card.as_ref();
        let is_clip = card.is_some_and(|card| card.entry.kind == Kind::Clip);
        let title = card
            .map(|card| title_of(&card.entry, cx))
            .unwrap_or_default();
        let ready = card.is_some() && !self.busy;
        let fullscreen = window.is_fullscreen();
        let action = |id: &'static str, icon: IconName, label: String| {
            Button::new(id)
                .ghost()
                .small()
                .icon(Icon::new(icon))
                .tooltip(label)
                .disabled(!ready)
        };
        h_flex()
            .flex_none()
            .gap(px(if compact { 4. } else { 8. }))
            .child(
                Button::new("player-back")
                    .ghost()
                    .icon(Icon::new(IconName::ArrowLeft))
                    .tooltip(t(cx, "back"))
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.can_close() {
                            cx.emit(PlayerEvent::Close);
                        }
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(compact, |el| el.text_base())
                    .when(!compact, |el| el.text_lg())
                    .font_semibold()
                    .child(title),
            )
            .child(
                action("player-copy", IconName::Copy, t(cx, "copy_file")).on_click(
                    cx.listener(|this, _, window, cx| this.file_action("copy", window, cx)),
                ),
            )
            .child(
                action("player-folder", IconName::FolderOpen, t(cx, "open_folder")).on_click(
                    cx.listener(|this, _, window, cx| this.file_action("folder", window, cx)),
                ),
            )
            .when(is_clip, |header| {
                header.child(
                    action("player-save-as", IconName::Download, t(cx, "download_clip"))
                        .on_click(cx.listener(|this, _, window, cx| this.save_as(window, cx))),
                )
            })
            .when(!is_clip && card.is_some(), |header| {
                header.child(
                    action(
                        "player-fullscreen",
                        if fullscreen {
                            IconName::Minimize
                        } else {
                            IconName::Maximize
                        },
                        t(
                            cx,
                            if fullscreen {
                                "exit_fullscreen"
                            } else {
                                "toggle_fullscreen"
                            },
                        ),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_fullscreen(&ToggleFullscreen, window, cx)
                    })),
                )
            })
            .child(
                action("player-delete", IconName::Trash, t(cx, "delete"))
                    .on_click(cx.listener(|this, _, window, cx| this.confirm_delete(window, cx))),
            )
            .when(is_clip && self.timeline.is_some(), |header| {
                header.child(
                    Button::new("player-trim")
                        .small()
                        .icon(Icon::new(IconName::Scissors))
                        .label(t(cx, if self.trimming { "done" } else { "trim" }))
                        .selected(self.trimming)
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_trim(cx))),
                )
            })
    }

    fn render_stage(
        &self,
        stage_height: Option<f32>,
        fullscreen: bool,
        is_clip: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, danger, background, border) = (
            theme.muted_foreground,
            theme.danger,
            theme.background,
            theme.border,
        );
        let centered = || {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_sm()
        };
        let content = match &self.stage {
            Stage::Video => self.frame.clone().map(|frame| {
                img(frame)
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element()
            }),
            Stage::Still(image) => Some(
                img(image.clone())
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
            ),
            Stage::Idle => None,
            Stage::Loading => Some(centered().child(Spinner::new()).into_any_element()),
            Stage::Busy => Some(
                centered()
                    .text_color(muted)
                    .child(Spinner::new())
                    .when(self.card.is_some() && self.timeline.is_some(), |busy| {
                        busy.child(t(cx, "exporting"))
                    })
                    .into_any_element(),
            ),
            Stage::Failed(message) => Some(
                centered()
                    .p_6()
                    .text_color(danger)
                    .child(message.clone())
                    .into_any_element(),
            ),
        };
        let show_overlay_arrows = fullscreen && !self.trimming && !self.busy;
        let nav_arrow = |id: &'static str, icon: IconName, label: String| {
            Button::new(id)
                .ghost()
                .size_10()
                .rounded_full()
                .bg(background.opacity(0.68))
                .border_1()
                .border_color(border)
                .icon(Icon::new(icon))
                .tooltip(label)
        };
        let prev_button = (show_overlay_arrows && self.prev_file.is_some()).then(|| {
            div()
                .absolute()
                .left_3()
                .top(relative(0.5))
                .mt(px(-20.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    nav_arrow("player-prev", IconName::ChevronLeft, t(cx, "previous_clip"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_prev(window, cx);
                        })),
                )
        });
        let next_button = (show_overlay_arrows && self.next_file.is_some()).then(|| {
            div()
                .absolute()
                .right_3()
                .top(relative(0.5))
                .mt(px(-20.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    nav_arrow("player-next", IconName::ChevronRight, t(cx, "next_clip")).on_click(
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_next(window, cx);
                        }),
                    ),
                )
        });
        let exit_still_fullscreen = (fullscreen && !is_clip).then(|| {
            div()
                .absolute()
                .top_3()
                .right_3()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    nav_arrow(
                        "player-exit-fullscreen",
                        IconName::Minimize,
                        t(cx, "exit_fullscreen"),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.toggle_fullscreen(&ToggleFullscreen, window, cx);
                    })),
                )
        });
        let stage_max = self.stage_max.clone();
        let entity = cx.entity();
        div()
            .id("player-stage")
            .relative()
            .w_full()
            .map(|stage| match stage_height {
                Some(height) => stage.h(px(height)),
                None => stage.flex_1().min_h_0(),
            })
            .overflow_hidden()
            .bg(background)
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let scale = window.scale_factor();
                        let next = quantize_preview_size(
                            f32::from(bounds.size.width) * scale,
                            f32::from(bounds.size.height) * scale,
                        );
                        if stage_max.replace(next) != next {
                            window.defer(cx, move |window, cx| {
                                entity.update(cx, |view, cx| {
                                    if view.player.is_some()
                                        && view.stage_max.get() != view.applied_max
                                    {
                                        view.schedule_preview_resize(window, cx);
                                    }
                                });
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .children(content)
            .children(prev_button)
            .children(next_button)
            .children(exit_still_fullscreen)
            .when(matches!(self.stage, Stage::Video), |stage| {
                stage.cursor_pointer().on_click(
                    cx.listener(|this, _, window, cx| this.toggle_play(&TogglePlay, window, cx)),
                )
            })
            .into_any_element()
    }

    /// Side-rail prev/next button rendered outside the clip frame in windowed mode, or an equal
    /// spacer when there is no neighbor on that side so the clip stays centered.
    fn render_side_arrow(&self, next: bool, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let size = if compact { 36. } else { 40. };
        let available = if next {
            self.next_file.is_some()
        } else {
            self.prev_file.is_some()
        };
        let slot = h_flex().w(px(size)).flex_none().justify_center();
        if !available || self.busy {
            return slot.into_any_element();
        }
        let (id, icon, label) = if next {
            ("player-next", IconName::ChevronRight, t(cx, "next_clip"))
        } else {
            ("player-prev", IconName::ChevronLeft, t(cx, "previous_clip"))
        };
        let theme = cx.theme();
        slot.child(
            Button::new(id)
                .ghost()
                .w(px(size))
                .h(px(size))
                .rounded_full()
                .bg(theme.group_box)
                .border_1()
                .border_color(theme.border)
                .icon(Icon::new(icon))
                .tooltip(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if next {
                        this.open_next(window, cx);
                    } else {
                        this.open_prev(window, cx);
                    }
                })),
        )
        .into_any_element()
    }

    fn render_controls(
        &self,
        viewport_width: f32,
        fullscreen: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let (bar, border, muted) = (theme.sidebar, theme.border, theme.muted_foreground);
        let ready = self.player.is_some() && !self.busy;
        let playing = self.snapshot.playing;
        let compact = viewport_width < 760.;
        let very_narrow = viewport_width < 640.;
        let tracks = self
            .timeline
            .as_ref()
            .map_or(0, |timeline| timeline.tracks.len());
        h_flex()
            .flex_none()
            .gap(px(if compact { 4. } else { 8. }))
            .px(px(if compact { 6. } else { 8. }))
            .py_1p5()
            .bg(bar)
            .border_t_1()
            .border_color(border)
            .child(
                Button::new("player-play")
                    .ghost()
                    .small()
                    .icon(Icon::new(if playing {
                        IconName::Pause
                    } else {
                        IconName::Play
                    }))
                    .tooltip(t(cx, if playing { "pause" } else { "play" }))
                    .disabled(!ready)
                    .on_click(
                        cx.listener(|this, _, window, cx| {
                            this.toggle_play(&TogglePlay, window, cx)
                        }),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .when(compact, |el| el.text_xs())
                    .when(!compact, |el| el.text_sm())
                    .text_color(muted)
                    .font_features(tabular_nums())
                    .child(format!(
                        "{} / {}",
                        timecode(self.snapshot.position),
                        timecode(self.snapshot.duration)
                    )),
            )
            .child(self.render_seek_bar(cx))
            .child(
                Button::new("player-mute")
                    .ghost()
                    .small()
                    .icon(Icon::new(if self.muted {
                        IconName::VolumeX
                    } else {
                        IconName::Volume2
                    }))
                    .tooltip(t(cx, if self.muted { "unmute" } else { "mute" }))
                    .disabled(!ready)
                    .on_click(
                        cx.listener(|this, _, window, cx| {
                            this.toggle_mute(&ToggleMute, window, cx)
                        }),
                    ),
            )
            .when(!very_narrow, |bar| {
                bar.child(
                    div()
                        .w(px(if compact { 64. } else { 96. }))
                        .flex_none()
                        .child(Slider::new(&self.master_slider).disabled(!ready)),
                )
            })
            .when(tracks > 1 && !self.trimming, |bar| {
                bar.child(self.render_track_menu(ready, cx))
            })
            .child(self.render_speed_menu(ready, cx))
            .child(
                Button::new("player-fullscreen")
                    .ghost()
                    .small()
                    .icon(Icon::new(if fullscreen {
                        IconName::Minimize
                    } else {
                        IconName::Maximize
                    }))
                    .tooltip(t(
                        cx,
                        if fullscreen {
                            "exit_fullscreen"
                        } else {
                            "toggle_fullscreen"
                        },
                    ))
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_fullscreen(&ToggleFullscreen, window, cx)
                    })),
            )
    }

    fn render_track_menu(&self, ready: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let labels = self
            .timeline
            .as_ref()
            .map(|timeline| timeline.track_labels.clone())
            .unwrap_or_default();
        let all = t(cx, "all_audio");
        let current = self
            .solo
            .and_then(|solo| labels.get(solo).cloned())
            .unwrap_or_else(|| all.clone());
        let (solo, view) = (self.solo, cx.entity().downgrade());
        Button::new("player-track")
            .ghost()
            .small()
            .icon(Icon::new(IconName::AudioLines))
            .label(current)
            .disabled(!ready)
            .dropdown_menu(move |menu, _, _| {
                let choices = std::iter::once((None, all.clone())).chain(
                    labels
                        .iter()
                        .cloned()
                        .enumerate()
                        .map(|(ix, l)| (Some(ix), l)),
                );
                choices.fold(menu, |menu, (choice, label)| {
                    let view = view.clone();
                    menu.item(PopupMenuItem::new(label).checked(choice == solo).on_click(
                        move |_, _, cx| {
                            let _ = view.update(cx, |view, cx| view.set_solo(choice, cx));
                        },
                    ))
                })
            })
    }

    fn render_speed_menu(&self, ready: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let options: Vec<f32> = if self.trimming {
            EXPORT_SPEEDS.iter().map(|&speed| speed as f32).collect()
        } else {
            PLAYBACK_SPEEDS.to_vec()
        };
        let (current, view) = (self.current_speed(), cx.entity().downgrade());
        Button::new("player-speed")
            .ghost()
            .small()
            .icon(Icon::new(IconName::Gauge))
            .label(format!("{current}×"))
            .tooltip(t(cx, "playback_speed"))
            .disabled(!ready)
            .dropdown_menu(move |menu, _, _| {
                options.iter().fold(menu, |menu, &speed| {
                    let view = view.clone();
                    menu.item(
                        PopupMenuItem::new(format!("{speed}×"))
                            .checked(speed == current)
                            .on_click(move |_, _, cx| {
                                let _ = view.update(cx, |view, cx| view.set_speed(speed, cx));
                            }),
                    )
                })
            })
    }

    fn render_seek_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let duration = self.snapshot.duration;
        let fraction = if duration > 0.0 {
            (self.snapshot.position / duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let cell = self.seek_bounds.clone();
        let dragging = self.drag.is_some_and(|(_, area)| area == Area::Seek);
        let view = cx.entity();
        div()
            .id("player-seek")
            .flex_1()
            .min_w_16()
            .h_6()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.begin_drag(Area::Seek, event.position, window, cx)
                }),
            )
            .child(
                canvas(
                    move |bounds, _, _| cell.set(bounds),
                    move |bounds, _, window, cx| {
                        paint_seek(bounds, fraction, window, cx);
                        if dragging {
                            track_drag(view, window);
                        }
                    },
                )
                .size_full(),
            )
    }

    fn render_trim_panel(
        &self,
        timeline: &TimelineState,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (panel, border, muted) = (theme.sidebar, theme.border, theme.muted_foreground);
        let foreground = theme.foreground;
        let radius = theme.radius_lg;
        // Lane 0 is always Video; lanes 1..=N are audio tracks in timeline order.
        let mut lanes: Vec<(usize, Option<usize>, String)> = vec![(0, None, t(cx, "video_track"))];
        lanes.extend(
            timeline
                .track_labels
                .iter()
                .cloned()
                .enumerate()
                .map(|(ix, label)| (ix + 1, Some(ix), label)),
        );
        let playhead = timeline.fraction(self.snapshot.position);
        let cell = self.lane_bounds.clone();
        let dragging = self.drag.is_some_and(|(_, area)| area == Area::Lanes);
        let view = cx.entity();
        let selected_lane = timeline.selected_lane;
        let selected_audio = timeline.selected_audio_track();
        let editable = !self.busy && timeline.lane_editable(selected_lane);
        let track = selected_audio.and_then(|ix| timeline.tracks.get(ix));
        let selected_bounds = timeline.selected_range().map(|[s, e]| {
            (
                timeline.fraction(s),
                timeline.fraction(e),
                selected_lane as f32 * (LANE_HEIGHT + 4.),
            )
        });
        let handle = |id: &'static str, at: f32, top_px: f32| {
            div()
                .id(id)
                .absolute()
                .top(px(top_px))
                .h(px(LANE_HEIGHT))
                .left(relative(at))
                .ml(px(-3.))
                .w(px(6.))
                .rounded_sm()
                .bg(foreground)
                .cursor_ew_resize()
        };
        let toolbar = h_flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("player-undo")
                    .secondary()
                    .small()
                    .label(t(cx, "undo"))
                    .disabled(self.busy || !timeline.can_undo())
                    .on_click(cx.listener(|this, _, window, cx| this.undo_edit(window, cx))),
            )
            .child(
                Button::new("player-redo")
                    .secondary()
                    .small()
                    .label(t(cx, "redo"))
                    .disabled(self.busy || !timeline.can_redo())
                    .on_click(cx.listener(|this, _, window, cx| this.redo_edit(window, cx))),
            )
            .child(
                Button::new("player-split")
                    .secondary()
                    .small()
                    .label(format!("{} (S)", t(cx, "split")))
                    .disabled(self.busy || !timeline.can_split(self.snapshot.position))
                    .on_click(cx.listener(|this, _, _, cx| this.split_segment(cx))),
            )
            .child(
                Button::new("player-remove-segment")
                    .secondary()
                    .small()
                    .label(t(cx, "remove_segment"))
                    .disabled(self.busy || !timeline.can_remove_segment())
                    .on_click(cx.listener(|this, _, _, cx| this.remove_segment(cx))),
            )
            .child(
                Button::new("player-reset-track")
                    .ghost()
                    .small()
                    .label(t(cx, "reset_track"))
                    .disabled(!editable)
                    .on_click(cx.listener(|this, _, window, cx| this.reset_lane(window, cx))),
            );
        let labels = v_flex()
            .w(px(if compact { 96. } else { 128. }))
            .flex_none()
            .gap_1()
            .children(lanes.iter().map(|(lane_ix, _, label)| {
                let lane_ix = *lane_ix;
                let id = ("player-lane-label", lane_ix);
                Button::new(id)
                    .ghost()
                    .small()
                    .h(px(LANE_HEIGHT))
                    .w_full()
                    .label(label.clone())
                    .tooltip(label.clone())
                    .selected(lane_ix == selected_lane)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_lane(lane_ix, Some(this.snapshot.position), window, cx)
                    }))
            }));
        let peaks = timeline.waveforms.clone();
        let lane_column = div()
            .id("player-lanes")
            .relative()
            .flex_1()
            .min_w_0()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.begin_drag(Area::Lanes, event.position, window, cx)
                }),
            )
            .child(
                v_flex()
                    .gap_1()
                    .children(lanes.iter().map(|&(lane_ix, track_ix, _)| {
                        let segments: Vec<(f32, f32)> = timeline
                            .lane_ranges(lane_ix)
                            .iter()
                            .map(|&[s, e]| (timeline.fraction(s), timeline.fraction(e)))
                            .collect();
                        let muted_ranges: Vec<(f32, f32)> = track_ix
                            .and_then(|ix| timeline.tracks.get(ix))
                            .map(|audio| {
                                audio
                                    .muted_ranges
                                    .iter()
                                    .map(|&[lo, hi]| (timeline.fraction(lo), timeline.fraction(hi)))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let muted = track_ix
                            .and_then(|ix| timeline.tracks.get(ix))
                            .is_some_and(|audio| audio.muted);
                        let paint = LanePaint {
                            lane_index: lane_ix,
                            peaks: peaks.clone(),
                            track: track_ix,
                            segments,
                            selected_segment: (lane_ix == selected_lane)
                                .then_some(timeline.selected_segment),
                            muted_ranges,
                            playhead,
                            active: lane_ix == selected_lane,
                            muted,
                        };
                        let cache = self.lane_cache.clone();
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, cx| {
                                paint_lane(bounds, paint, &cache, window, cx)
                            },
                        )
                        .w_full()
                        .h(px(LANE_HEIGHT))
                    })),
            )
            .child(
                canvas(
                    move |bounds, _, _| cell.set(bounds),
                    move |_, _, window, _| {
                        if dragging {
                            track_drag(view, window);
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .when_some(
                selected_bounds.filter(|_| editable),
                |col, (start, end, top_px)| {
                    col.child(handle("player-trim-start", start, top_px))
                        .child(handle("player-trim-end", end, top_px))
                },
            );
        let percent = track.map_or(100, |track| (track.volume * 100.).round() as i64);
        let seg_muted = timeline.selected_segment_muted();
        let has_selected_seg = timeline.selected_range().is_some();
        let audio_controls = track.map(|track| {
            let check = |id: &'static str, key: &str, checked: bool, enabled: bool| {
                Checkbox::new(id)
                    .label(t(cx, key))
                    .checked(checked)
                    .disabled(!enabled)
            };
            h_flex()
                .flex_wrap()
                .gap_4()
                .text_sm()
                .child(
                    h_flex()
                        .gap_2()
                        .child(t(cx, "volume"))
                        .child(
                            div()
                                .w_40()
                                .child(Slider::new(&self.track_slider).disabled(!editable)),
                        )
                        .child(div().w_12().text_color(muted).child(format!("{percent}%"))),
                )
                .child(
                    check("player-track-mute", "mute", track.muted, editable).on_click(
                        cx.listener(|this, checked: &bool, _, cx| {
                            let checked = *checked;
                            this.edit_track(|track| track.muted = checked, cx)
                        }),
                    ),
                )
                .child(
                    check(
                        "player-segment-mute",
                        "mute_segment",
                        seg_muted,
                        editable && has_selected_seg,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_mute_segment(cx))),
                )
                .child(
                    check("player-track-fade-in", "fade_in", track.fade_in, editable).on_click(
                        cx.listener(|this, checked: &bool, _, cx| {
                            let checked = *checked;
                            this.edit_track(|track| track.fade_in = checked, cx)
                        }),
                    ),
                )
                .child(
                    check(
                        "player-track-fade-out",
                        "fade_out",
                        track.fade_out,
                        editable,
                    )
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        let checked = *checked;
                        this.edit_track(|track| track.fade_out = checked, cx)
                    })),
                )
        });
        let note = if timeline.waveform_error {
            t(cx, "waveforms_unavailable")
        } else {
            t(cx, "cuts_snap_to_keyframes")
        };
        let ready = self.card.is_some() && !self.busy;
        v_flex()
            .gap_3()
            .p_3()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(panel)
            .child(toolbar)
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(labels)
                    .child(lane_column),
            )
            .children(audio_controls)
            .when(timeline.rebuilds_mix(), |panel| {
                panel.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(t(cx, "edited_export_rebuilds_mix")),
                )
            })
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(160.))
                            .text_xs()
                            .text_color(muted)
                            .child(note),
                    )
                    .child(
                        Button::new("player-save-edit")
                            .ghost()
                            .label(t(cx, "save_timeline_edit"))
                            .disabled(!ready)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.save_edit(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("player-replace")
                            .secondary()
                            .label(t(cx, "replace_original"))
                            .disabled(!ready)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.export(true, window, cx)),
                            ),
                    )
                    .child(
                        Button::new("player-save-copy")
                            .primary()
                            .label(t(
                                cx,
                                if self.busy {
                                    "exporting"
                                } else {
                                    "export_as_new"
                                },
                            ))
                            .disabled(!ready)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.export(false, window, cx)),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Drop for PlayerView {
    fn drop(&mut self) {
        self.cancel_waveforms();
        if let Some(player) = self.player.take() {
            player.pause();
            let _ = std::thread::Builder::new()
                .name("nexory-player-drop".into())
                .spawn(move || drop(player));
        }
    }
}

impl Render for PlayerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_clip = self
            .card
            .as_ref()
            .is_some_and(|card| card.entry.kind == Kind::Clip);
        let theme = cx.theme();
        let (background, border, radius, muted) = (
            theme.background,
            theme.border,
            theme.radius_lg,
            theme.muted_foreground,
        );
        let viewport = window.viewport_size();
        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);
        let fullscreen = window.is_fullscreen();
        let compact = vw < 760.;
        let trim_panel = (!fullscreen)
            .then(|| {
                self.timeline
                    .as_ref()
                    .filter(|_| self.trimming && is_clip && self.player.is_some())
                    .map(|timeline| self.render_trim_panel(timeline, compact, cx))
            })
            .flatten();
        let status = self.snapshot.error.clone();
        let root = v_flex()
            .id("player-page")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::toggle_play))
            .on_action(cx.listener(Self::step_back))
            .on_action(cx.listener(Self::step_forward))
            .on_action(cx.listener(Self::nudge_back))
            .on_action(cx.listener(Self::nudge_forward))
            .on_action(cx.listener(Self::on_prev_media))
            .on_action(cx.listener(Self::on_next_media))
            .on_action(cx.listener(Self::toggle_mute))
            .on_action(cx.listener(Self::toggle_fullscreen))
            .on_action(cx.listener(Self::on_split_segment))
            .on_action(cx.listener(Self::on_undo_edit))
            .on_action(cx.listener(Self::on_redo_edit))
            .size_full();
        if fullscreen {
            return root
                .bg(background)
                .overflow_hidden()
                .child(self.render_stage(None, true, is_clip, cx))
                .when(is_clip, |page| {
                    page.child(self.render_controls(vw, true, cx))
                });
        }
        let pad = if compact { 12. } else { 20. };
        let show_side_arrows =
            !self.trimming && (self.prev_file.is_some() || self.next_file.is_some());
        let side_btn = if compact { 36. } else { 40. };
        let side_gap = if compact { 8. } else { 12. };
        let side_gutter = if show_side_arrows {
            side_btn + side_gap
        } else {
            0.
        };
        let stage_height = windowed_stage_height(vw, vh, pad, side_gutter, is_clip, self.trimming);
        let clip_card = v_flex()
            .flex_1()
            .min_w_0()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .child(self.render_stage(Some(stage_height), false, is_clip, cx))
            .when(is_clip, |stage| {
                stage.child(self.render_controls(vw - side_gutter * 2., false, cx))
            });
        root.overflow_y_scroll().items_center().p(px(pad)).child(
            v_flex()
                .w_full()
                .max_w(px(MAX_WIDTH + side_gutter * 2.))
                .gap_3()
                .child(
                    div()
                        .w_full()
                        .px(px(side_gutter))
                        .child(self.render_header(compact, window, cx)),
                )
                .map(|page| {
                    if show_side_arrows {
                        page.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap(px(side_gap))
                                .child(self.render_side_arrow(false, compact, cx))
                                .child(clip_card)
                                .child(self.render_side_arrow(true, compact, cx)),
                        )
                    } else {
                        page.child(clip_card)
                    }
                })
                .when_some(status, |page, status| {
                    page.child(
                        div()
                            .w_full()
                            .px(px(side_gutter))
                            .text_sm()
                            .text_color(muted)
                            .child(status),
                    )
                })
                .when_some(trim_panel, |page, panel| {
                    page.child(div().w_full().px(px(side_gutter)).child(panel))
                }),
        )
    }
}

/// Registers window-wide pointer listeners for the drag in progress, so it follows the pointer
/// outside the bar.
fn track_drag(view: Entity<PlayerView>, window: &mut Window) {
    let moved = view.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
        if phase == DispatchPhase::Bubble {
            moved.update(cx, |view, cx| {
                if event.dragging() {
                    view.drag_to(event.position, cx);
                } else {
                    view.end_drag(cx);
                }
            });
        }
    });
    window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
        if phase == DispatchPhase::Bubble {
            view.update(cx, |view, cx| view.end_drag(cx));
        }
    });
}

fn paint_seek(bounds: Bounds<Pixels>, fraction: f32, window: &mut Window, cx: &mut App) {
    let theme = cx.theme();
    let track_height = px(4.);
    let top = bounds.origin.y + (bounds.size.height - track_height) / 2.;
    let track = Bounds::new(
        point(bounds.origin.x, top),
        size(bounds.size.width, track_height),
    );
    window.paint_quad(fill(track, theme.border).corner_radii(px(2.)));
    let played = Bounds::new(
        track.origin,
        size(bounds.size.width * fraction, track_height),
    );
    window.paint_quad(fill(played, theme.foreground).corner_radii(px(2.)));
    let knob = px(10.);
    let center = point(
        bounds.origin.x + bounds.size.width * fraction,
        bounds.origin.y + bounds.size.height / 2.,
    );
    window.paint_quad(
        fill(
            Bounds::new(
                point(center.x - knob / 2., center.y - knob / 2.),
                size(knob, knob),
            ),
            theme.foreground,
        )
        .corner_radii(knob / 2.),
    );
}

/// Computes a 16:9 stage height that fits both the page width and the remaining window height
/// without pushing the transport controls off-screen.
fn windowed_stage_height(
    viewport_width: f32,
    viewport_height: f32,
    pad: f32,
    side_gutter: f32,
    is_clip: bool,
    trimming: bool,
) -> f32 {
    // Shell chrome: 48px sidebar, 39px titlebar, 43px capture bar.
    let content_w = (viewport_width - 48. - pad * 2. - side_gutter * 2.).clamp(280., MAX_WIDTH);
    let natural_h = (content_w * 9. / 16.).round();
    let page_h = (viewport_height - 82.).max(260.);
    if trimming {
        return natural_h.min((page_h * 0.46).clamp(180., 480.)).max(180.);
    }
    let chrome = pad * 2. + 36. + 12. + if is_clip { 42. } else { 0. } + 8.;
    natural_h.min((page_h - chrome).max(200.))
}

/// Quantizes physical viewport dimensions up to 128 px steps inside `[640×360 .. 3840×2160]`
/// so the GPU video processor scales once per resize tier without transferring unused pixels.
fn quantize_preview_size(width: f32, height: f32) -> (u32, u32) {
    let quant = |value: f32, min: u32, max: u32| -> u32 {
        let rounded = ((value.max(0.0) / 128.0).ceil() as u32).saturating_mul(128);
        rounded.clamp(min, max)
    };
    (quant(width, 640, 3840), quant(height, 360, 2160))
}

/// Cached tabular-numerals font feature so 60 Hz playback renders don't reallocate `Arc<Vec>`.
fn tabular_nums() -> FontFeatures {
    static TNUM: std::sync::OnceLock<FontFeatures> = std::sync::OnceLock::new();
    TNUM.get_or_init(|| FontFeatures(Arc::new(vec![("tnum".into(), 1)])))
        .clone()
}

/// GPUI draws `RenderImage` frames as BGRA, the order the decoder already produces.
/// Moves `frame.bgra` directly with zero copy on the UI thread.
fn frame_image(frame: VideoFrame) -> Option<Arc<RenderImage>> {
    nexory_ui_shared::bgra_render_image(frame.width, frame.height, frame.bgra)
}

/// Reads and decodes a library image, capping oversized captures to `max_size` so giant 4K+
/// screenshots do not consume 30+ MB of uncompressed GPU atlas memory in a smaller window.
fn decode_still(
    service: &AppService,
    generation: u64,
    file: &str,
    max_size: (u32, u32),
) -> Option<Arc<RenderImage>> {
    nexory_ui_shared::decode_media_image(service, generation, file, false, max_size)
}

/// `m:ss`, truncated so the clock never runs ahead of the frame.
fn timecode(seconds: f64) -> String {
    let whole = seconds.max(0.0).floor() as u64;
    format!("{}:{:02}", whole / 60, whole % 60)
}

/// Whether keyframe snapping kept the requested ranges.
fn ranges_match(actual: &[[f64; 2]], requested: &[[f64; 2]]) -> bool {
    actual.len() == requested.len()
        && actual.iter().zip(requested).all(|(a, b)| {
            (a[0] - b[0]).abs() < SNAP_TOLERANCE && (a[1] - b[1]).abs() < SNAP_TOLERANCE
        })
}

/// The window's `HWND`, to own the Save As dialog.
fn window_handle(window: &Window) -> usize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get() as usize,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_frames_upload_their_bgra_bytes_unchanged() {
        let frame = VideoFrame {
            width: 1,
            height: 1,
            bgra: vec![10, 20, 30, 255],
            pts: 0.0,
        };
        let image = frame_image(frame.clone()).unwrap();
        assert_eq!(image.as_bytes(0), Some(&[10, 20, 30, 255][..]));
        let short = VideoFrame {
            bgra: vec![0; 3],
            ..frame
        };
        assert!(frame_image(short).is_none());
        assert_eq!(quantize_preview_size(900., 506.), (1024, 512));
        assert_eq!(quantize_preview_size(3840., 2160.), (3840, 2160));
        assert_eq!(quantize_preview_size(5120., 2880.), (3840, 2160));
        assert_eq!(quantize_preview_size(100., 100.), (640, 360));
        // On a 1366x768 or 1280x720 window, the stage shrinks so controls stay visible.
        assert!(windowed_stage_height(1366., 720., 20., 52., true, false) <= 720. - 82. - 138.);
        // In trim mode, the stage caps below half the page so the timeline stays visible.
        assert!(windowed_stage_height(1600., 900., 20., 0., true, true) <= 480.);
    }

    #[test]
    fn timecodes_and_snapped_ranges() {
        assert_eq!(timecode(0.0), "0:00");
        assert_eq!(timecode(59.9), "0:59");
        assert_eq!(timecode(125.0), "2:05");
        assert!(ranges_match(&[[0.0, 2.001]], &[[0.0, 2.0]]));
        assert!(!ranges_match(&[[0.5, 2.0]], &[[0.0, 2.0]]));
        assert!(!ranges_match(&[], &[[0.0, 2.0]]));
    }
}
