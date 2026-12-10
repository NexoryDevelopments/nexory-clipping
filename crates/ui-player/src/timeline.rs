//! The multi-segment timeline: edit state, undo/redo, live mix/export conversion and waveform lanes.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Bounds, Corners, Hsla, Pixels, RenderImage, Window, fill, point, px, size};
use nexory_encode::{AudioEdit, TimelineEdit};
use nexory_player::{MixConfig, TrackMix};

use crate::track_order::{is_muted, set_muted};

/// The narrowest kept range, in seconds.
pub const MIN_RANGE: f64 = 0.01;
const MAX_SEGMENTS: usize = 512;
const MAX_UNDO: usize = 64;
/// Speeds an export accepts.
pub const EXPORT_SPEEDS: [f64; 4] = [0.5, 1.0, 1.5, 2.0];
const COMBINED_MIX: &str = "Combined Mix";

/// What a pointer drag on the timeline moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragTarget {
    Playhead,
    TrimStart,
    TrimEnd,
}

/// How live playback should react to multi-segment video cuts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PlaybackJump {
    /// Jump forward over a removed video gap to the next kept segment.
    Seek(f64),
    /// Pause cleanly at the end of the final kept segment.
    End(f64),
}

#[derive(Clone)]
struct UndoSnapshot {
    video: Vec<[f64; 2]>,
    tracks: Vec<AudioEdit>,
    speed: f64,
    selected_lane: usize,
    selected_segment: usize,
}

/// The editor's state for one clip.
///
/// Lane `0` is the video lane (`video`); lanes `1..=tracks.len()` map to `tracks[lane - 1]`.
pub struct TimelineState {
    pub duration: f64,
    pub video: Vec<[f64; 2]>,
    /// Export speed, one of [`EXPORT_SPEEDS`].
    pub speed: f64,
    /// One label per audio track, in timeline order.
    pub track_labels: Vec<String>,
    pub tracks: Vec<AudioEdit>,
    /// Normalized peaks per track, in timeline order.
    pub waveforms: Option<Arc<Vec<Vec<f32>>>>,
    pub waveforms_loading: bool,
    pub waveform_error: bool,
    /// Active lane (`0` = video, `1..` = audio track `lane - 1`).
    pub selected_lane: usize,
    /// Active segment index inside [`Self::selected_lane`].
    pub selected_segment: usize,
    undo_stack: VecDeque<UndoSnapshot>,
    redo_stack: Vec<UndoSnapshot>,
    volume_undo_track: Option<usize>,
}

fn fresh_track(duration: f64) -> AudioEdit {
    AudioEdit {
        ranges: vec![[0.0, duration]],
        volume: 1.0,
        muted: false,
        muted_ranges: Vec::new(),
        fade_in: false,
        fade_out: false,
    }
}

fn is_full_range(ranges: &[[f64; 2]], duration: f64) -> bool {
    ranges.len() == 1 && ranges[0][0] <= 1e-6 && (ranges[0][1] - duration).abs() <= 1e-3
}

/// Converts an `AudioEdit` into the player's live `TrackMix`, folding removed segment gaps into
/// `muted_ranges` so live WASAPI playback matches export silence exactly.
fn track_mix(track: &AudioEdit, duration: f64) -> TrackMix {
    let mut muted_ranges = track.muted_ranges.clone();
    let mut cursor = 0.0;
    for &[start, end] in &track.ranges {
        if start > cursor + 1e-6 {
            muted_ranges = set_muted(&muted_ranges, [cursor, start], true);
        }
        cursor = cursor.max(end);
    }
    if cursor + 1e-6 < duration {
        muted_ranges = set_muted(&muted_ranges, [cursor, duration], true);
    }
    TrackMix {
        muted: track.muted,
        volume: track.volume as f32,
        fade_in: track.fade_in,
        fade_out: track.fade_out,
        muted_ranges,
    }
}

fn track_is_edited(track: &AudioEdit, duration: f64) -> bool {
    !is_full_range(&track.ranges, duration)
        || !track.muted_ranges.is_empty()
        || (track.volume - 1.0).abs() > 1e-6
        || track.muted
        || track.fade_in
        || track.fade_out
}

impl TimelineState {
    /// A fresh timeline, or the multi-segment edit saved with the clip when it still fits.
    pub fn new(
        duration: f64,
        labels: &[String],
        track_count: usize,
        saved: Option<&TimelineEdit>,
    ) -> Self {
        let track_labels = (0..track_count)
            .map(|ix| match labels.get(ix) {
                Some(label) if labels.len() == track_count => label.clone(),
                _ => format!("Audio {}", ix + 1),
            })
            .collect();
        let mut state = Self {
            duration,
            video: vec![[0.0, duration]],
            speed: 1.0,
            track_labels,
            tracks: vec![fresh_track(duration); track_count],
            waveforms: None,
            waveforms_loading: false,
            waveform_error: false,
            selected_lane: 0,
            selected_segment: 0,
            undo_stack: VecDeque::new(),
            redo_stack: Vec::new(),
            volume_undo_track: None,
        };
        if let Some(saved) = saved.filter(|saved| saved.validate(duration, track_count).is_ok()) {
            state.video = saved.video.clone();
            state.speed = saved.speed;
            state.tracks = saved.audio.clone();
        }
        state
    }

    fn snapshot(&self) -> UndoSnapshot {
        UndoSnapshot {
            video: self.video.clone(),
            tracks: self.tracks.clone(),
            speed: self.speed,
            selected_lane: self.selected_lane,
            selected_segment: self.selected_segment,
        }
    }

    fn restore(&mut self, snapshot: UndoSnapshot) {
        self.video = snapshot.video;
        self.tracks = snapshot.tracks;
        self.speed = snapshot.speed;
        self.selected_lane = snapshot.selected_lane.min(self.tracks.len());
        self.selected_segment = snapshot.selected_segment;
        self.clamp_selected_segment();
        self.volume_undo_track = None;
    }

    /// Saves an undo checkpoint before a discrete edit.
    pub fn record_undo(&mut self) {
        self.volume_undo_track = None;
        self.push_undo();
    }

    /// Coalesces continuous slider ticks on `track` into a single undo step.
    pub fn record_volume_undo(&mut self, track: usize) {
        if self.volume_undo_track != Some(track) {
            self.push_undo();
            self.volume_undo_track = Some(track);
        }
    }

    fn push_undo(&mut self) {
        let snapshot = self.snapshot();
        if self.undo_stack.len() == MAX_UNDO {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(snapshot);
        self.redo_stack.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(previous) = self.undo_stack.pop_back() else {
            return false;
        };
        self.redo_stack.push(self.snapshot());
        self.restore(previous);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push_back(self.snapshot());
        self.restore(next);
        true
    }

    /// Track 0 is a premix of tracks `1..`.
    pub fn has_combined_mix(&self) -> bool {
        self.tracks.len() > 1 && self.track_labels.first().is_some_and(|l| l == COMBINED_MIX)
    }

    /// Whether an individual track is edited, so export rebuilds Combined Mix from them.
    pub fn rebuilds_mix(&self) -> bool {
        self.has_combined_mix()
            && self.tracks[1..]
                .iter()
                .any(|t| track_is_edited(t, self.duration))
    }

    /// Whether `track` (0-based audio index) can be edited.
    pub fn track_editable(&self, track: usize) -> bool {
        !(track == 0 && self.rebuilds_mix())
    }

    /// Whether `lane` (`0` = video, `1..` = audio) can be edited.
    pub fn lane_editable(&self, lane: usize) -> bool {
        match lane.checked_sub(1) {
            None => true,
            Some(track) => self.track_editable(track),
        }
    }

    /// The selected audio track index, when an audio lane (`1..`) is active.
    pub fn selected_audio_track(&self) -> Option<usize> {
        self.selected_lane
            .checked_sub(1)
            .filter(|&ix| ix < self.tracks.len())
    }

    pub fn lane_ranges(&self, lane: usize) -> &[[f64; 2]] {
        match lane.checked_sub(1) {
            None => &self.video,
            Some(track) => self
                .tracks
                .get(track)
                .map_or(&[], |audio| audio.ranges.as_slice()),
        }
    }

    fn lane_ranges_mut(&mut self, lane: usize) -> Option<&mut Vec<[f64; 2]>> {
        match lane.checked_sub(1) {
            None => Some(&mut self.video),
            Some(track) => self.tracks.get_mut(track).map(|audio| &mut audio.ranges),
        }
    }

    pub fn selected_range(&self) -> Option<[f64; 2]> {
        self.lane_ranges(self.selected_lane)
            .get(self.selected_segment)
            .copied()
    }

    fn clamp_selected_segment(&mut self) {
        let len = self.lane_ranges(self.selected_lane).len();
        self.selected_segment = if len == 0 {
            0
        } else {
            self.selected_segment.min(len - 1)
        };
    }

    /// Selects `lane` and, when `at_time` falls inside a segment, selects that segment.
    pub fn select_lane(&mut self, lane: usize, at_time: Option<f64>) {
        self.selected_lane = lane.min(self.tracks.len());
        self.volume_undo_track = None;
        if let Some(time) = at_time
            && let Some(ix) = self
                .lane_ranges(self.selected_lane)
                .iter()
                .position(|&[start, end]| start <= time && time <= end)
        {
            self.selected_segment = ix;
            return;
        }
        self.clamp_selected_segment();
    }

    /// Outer kept video bounds for the player's trim clamp.
    pub fn outer_video_bounds(&self) -> (f64, f64) {
        match (self.video.first(), self.video.last()) {
            (Some(first), Some(last)) => (first[0], last[1]),
            _ => (0.0, self.duration),
        }
    }

    /// The tracks as export and preview use them: a rebuilt Combined Mix keeps no edits of its
    /// own, as `editor.rs` omits it.
    fn effective_tracks(&self) -> Vec<AudioEdit> {
        let mut tracks = self.tracks.clone();
        if self.rebuilds_mix() {
            tracks[0] = fresh_track(self.duration);
        }
        tracks
    }

    pub fn to_mix_config(
        &self,
        master_volume: f32,
        master_muted: bool,
        solo_track: Option<usize>,
    ) -> MixConfig {
        let (trim_start, trim_end) = self.outer_video_bounds();
        let duration = self.duration;
        MixConfig {
            master_volume,
            master_muted,
            trim_start,
            trim_end,
            solo_track,
            tracks: self
                .effective_tracks()
                .iter()
                .map(|track| track_mix(track, duration))
                .collect(),
            has_combined_mix: self.has_combined_mix(),
        }
    }

    pub fn to_edit(&self) -> TimelineEdit {
        TimelineEdit {
            video: self.video.clone(),
            audio: self.effective_tracks(),
            speed: self.speed,
        }
    }

    /// Whether the active lane has a kept segment that can be split at `time`.
    pub fn can_split(&self, time: f64) -> bool {
        if !self.lane_editable(self.selected_lane) {
            return false;
        }
        let ranges = self.lane_ranges(self.selected_lane);
        ranges.len() < MAX_SEGMENTS
            && ranges
                .iter()
                .any(|&[start, end]| start + MIN_RANGE <= time && time <= end - MIN_RANGE)
    }

    /// Splits the segment containing `time` on the active lane.
    pub fn split_at(&mut self, time: f64) -> bool {
        if !self.lane_editable(self.selected_lane) {
            return false;
        }
        let Some(index) = self
            .lane_ranges(self.selected_lane)
            .iter()
            .position(|&[start, end]| start + MIN_RANGE <= time && time <= end - MIN_RANGE)
        else {
            return false;
        };
        if self.lane_ranges(self.selected_lane).len() >= MAX_SEGMENTS {
            return false;
        }
        self.record_undo();
        let lane = self.selected_lane;
        if let Some(ranges) = self.lane_ranges_mut(lane) {
            let [start, end] = ranges[index];
            ranges[index] = [start, time];
            ranges.insert(index + 1, [time, end]);
            self.selected_segment = index + 1;
            true
        } else {
            false
        }
    }

    /// Whether the selected segment can be removed (the video lane always keeps at least one).
    pub fn can_remove_segment(&self) -> bool {
        if !self.lane_editable(self.selected_lane) {
            return false;
        }
        let len = self.lane_ranges(self.selected_lane).len();
        self.selected_segment < len && (self.selected_lane != 0 || len > 1)
    }

    pub fn remove_selected_segment(&mut self) -> bool {
        if !self.can_remove_segment() {
            return false;
        }
        self.record_undo();
        let (lane, ix) = (self.selected_lane, self.selected_segment);
        if let Some(ranges) = self.lane_ranges_mut(lane) {
            ranges.remove(ix);
            self.clamp_selected_segment();
            true
        } else {
            false
        }
    }

    /// Resets the selected lane back to the full unedited clip.
    pub fn reset_selected_lane(&mut self) -> bool {
        if !self.lane_editable(self.selected_lane) {
            return false;
        }
        self.record_undo();
        match self.selected_lane.checked_sub(1) {
            None => self.video = vec![[0.0, self.duration]],
            Some(track) => {
                if let Some(slot) = self.tracks.get_mut(track) {
                    *slot = fresh_track(self.duration);
                }
            }
        }
        self.selected_segment = 0;
        true
    }

    /// Whether the active audio lane's selected segment is muted in `muted_ranges`.
    pub fn selected_segment_muted(&self) -> bool {
        let Some(track_ix) = self.selected_audio_track() else {
            return false;
        };
        let Some(seg) = self.selected_range() else {
            return false;
        };
        is_muted(&self.tracks[track_ix].muted_ranges, seg)
    }

    /// Toggles muting on the active audio lane's selected segment.
    pub fn toggle_mute_selected_segment(&mut self) -> bool {
        let Some(track_ix) = self.selected_audio_track() else {
            return false;
        };
        if !self.track_editable(track_ix) {
            return false;
        }
        let Some(seg) = self.selected_range() else {
            return false;
        };
        let currently = is_muted(&self.tracks[track_ix].muted_ranges, seg);
        let updated = set_muted(&self.tracks[track_ix].muted_ranges, seg, !currently);
        if updated.len() > MAX_SEGMENTS {
            return false;
        }
        self.record_undo();
        self.tracks[track_ix].muted_ranges = updated;
        true
    }

    /// Moves a trim edge of the active lane's selected segment, clamped between neighboring
    /// segments, and returns where the edge landed.
    pub fn set_edge(&mut self, target: DragTarget, time: f64) -> f64 {
        if target == DragTarget::Playhead {
            return time.clamp(0.0, self.duration);
        }
        if !self.lane_editable(self.selected_lane) {
            return time.clamp(0.0, self.duration);
        }
        let lane = self.selected_lane;
        let ix = self.selected_segment;
        let duration = self.duration;
        let Some(ranges) = self.lane_ranges_mut(lane) else {
            return time.clamp(0.0, duration);
        };
        let Some(&[start, end]) = ranges.get(ix) else {
            return time.clamp(0.0, duration);
        };
        let prev_end = ix.checked_sub(1).map_or(0.0, |p| ranges[p][1]);
        let next_start = ranges.get(ix + 1).map_or(duration, |n| n[0]);
        match target {
            DragTarget::TrimStart => {
                let landed = time.clamp(prev_end, (end - MIN_RANGE).max(prev_end));
                ranges[ix][0] = landed;
                landed
            }
            DragTarget::TrimEnd => {
                let landed = time.clamp((start + MIN_RANGE).min(next_start), next_start);
                ranges[ix][1] = landed;
                landed
            }
            DragTarget::Playhead => unreachable!(),
        }
    }

    pub fn selected_audio(&mut self) -> Option<&mut AudioEdit> {
        let ix = self.selected_audio_track()?;
        self.tracks.get_mut(ix)
    }

    /// Checks whether `position` fell into a cut-out video gap during trim-mode playback.
    pub fn next_playback_time(&self, position: f64) -> Option<PlaybackJump> {
        const EPS: f64 = 0.015;
        if self
            .video
            .iter()
            .any(|&[start, end]| start - EPS <= position && position < end - EPS)
        {
            return None;
        }
        if let Some(&[next_start, _]) = self
            .video
            .iter()
            .find(|&&[start, end]| start > position + EPS && end > start)
        {
            return Some(PlaybackJump::Seek(next_start));
        }
        let last_end = self.video.last().map_or(self.duration, |seg| seg[1]);
        (position >= last_end - EPS).then_some(PlaybackJump::End(last_end))
    }

    /// `time` as a fraction of the clip.
    pub fn fraction(&self, time: f64) -> f32 {
        if self.duration > 0.0 {
            (time / self.duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    }
}

/// The time under `x` in a lane spanning `bounds`.
pub fn time_at(x: Pixels, bounds: Bounds<Pixels>, duration: f64) -> f64 {
    let width = f32::from(bounds.size.width);
    if width <= 0.0 {
        return 0.0;
    }
    let fraction = (f32::from(x - bounds.origin.x) / width).clamp(0.0, 1.0);
    f64::from(fraction) * duration
}

/// What one lane paints.
pub struct LanePaint {
    pub lane_index: usize,
    pub peaks: Option<Arc<Vec<Vec<f32>>>>,
    pub track: Option<usize>,
    pub segments: Vec<(f32, f32)>,
    pub selected_segment: Option<usize>,
    pub muted_ranges: Vec<(f32, f32)>,
    pub playhead: f32,
    pub active: bool,
    pub muted: bool,
}

struct CachedLane {
    fingerprint: u64,
    image: Arc<RenderImage>,
}

/// Caches static waveform + segment backdrops per lane as `RenderImage`s so 60 Hz playback
/// paints 1 image + 1 playhead quad per lane instead of thousands of waveform quads per frame.
#[derive(Clone, Default)]
pub struct LaneBackdropCache {
    lanes: Rc<RefCell<HashMap<usize, CachedLane>>>,
}

impl LaneBackdropCache {
    pub fn clear(&self, window: &mut Window, cx: &mut App) {
        let mut lanes = self.lanes.borrow_mut();
        for (_, cached) in lanes.drain() {
            cx.drop_image(cached.image, Some(window));
        }
    }
}

fn hsla_to_bgra(color: Hsla) -> [u8; 4] {
    let rgb = color.to_rgb();
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [to_u8(rgb.b), to_u8(rgb.g), to_u8(rgb.r), to_u8(rgb.a)]
}

fn blend_pixel(dst: &mut [u8; 4], src: [u8; 4]) {
    let sa = u32::from(src[3]);
    if sa == 0 {
        return;
    }
    if sa == 255 {
        *dst = src;
        return;
    }
    let inv = 255 - sa;
    let da = u32::from(dst[3]);
    let out_a = sa + (da * inv + 127) / 255;
    if out_a == 0 {
        *dst = [0, 0, 0, 0];
        return;
    }
    for c in 0..3 {
        let num = u32::from(src[c]) * sa + (u32::from(dst[c]) * da * inv + 127) / 255;
        dst[c] = ((num + out_a / 2) / out_a).min(255) as u8;
    }
    dst[3] = out_a.min(255) as u8;
}

struct BgraCanvas<'a> {
    buf: &'a mut [u8],
    width: usize,
    height: usize,
}

impl BgraCanvas<'_> {
    fn fill_rect(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, color: [u8; 4]) {
        let x0 = x0.min(self.width);
        let x1 = x1.min(self.width);
        let y0 = y0.min(self.height);
        let y1 = y1.min(self.height);
        if x0 >= x1 || y0 >= y1 || color[3] == 0 {
            return;
        }
        let pixels = self.buf.as_chunks_mut::<4>().0;
        if color[3] == 255 {
            for y in y0..y1 {
                let row = y * self.width;
                pixels[row + x0..row + x1].fill(color);
            }
        } else {
            for y in y0..y1 {
                let row = y * self.width;
                for dst in &mut pixels[row + x0..row + x1] {
                    blend_pixel(dst, color);
                }
            }
        }
    }
}

fn lane_fingerprint(w: u32, h: u32, lane: &LanePaint, colors: &[[u8; 4]]) -> u64 {
    let mut hasher = DefaultHasher::new();
    w.hash(&mut hasher);
    h.hash(&mut hasher);
    lane.track.hash(&mut hasher);
    lane.selected_segment.hash(&mut hasher);
    lane.active.hash(&mut hasher);
    lane.muted.hash(&mut hasher);
    lane.peaks
        .as_ref()
        .map(|arc| Arc::as_ptr(arc) as usize)
        .hash(&mut hasher);
    lane.segments.len().hash(&mut hasher);
    for &(s, e) in &lane.segments {
        s.to_bits().hash(&mut hasher);
        e.to_bits().hash(&mut hasher);
    }
    lane.muted_ranges.len().hash(&mut hasher);
    for &(lo, hi) in &lane.muted_ranges {
        lo.to_bits().hash(&mut hasher);
        hi.to_bits().hash(&mut hasher);
    }
    colors.hash(&mut hasher);
    hasher.finish()
}

fn rasterize_lane_backdrop(
    w: u32,
    h: u32,
    lane: &LanePaint,
    theme: &gpui_kit::component::Theme,
) -> Option<Arc<RenderImage>> {
    let width_px = w as usize;
    let height_px = h as usize;
    let width_f = w as f32;
    let height_f = h as f32;
    let mut buf = vec![0u8; width_px * height_px * 4];

    let bg = hsla_to_bgra(theme.background.opacity(0.65));
    for px_slot in buf.as_chunks_mut::<4>().0 {
        *px_slot = bg;
    }

    let mut canvas = BgraCanvas {
        buf: &mut buf,
        width: width_px,
        height: height_px,
    };
    for (ix, &(start, end)) in lane.segments.iter().enumerate() {
        let is_selected = lane.active && lane.selected_segment == Some(ix);
        let fill_color = hsla_to_bgra(if is_selected {
            theme.secondary_active
        } else if lane.active {
            theme.secondary_hover
        } else {
            theme.secondary
        });
        let border_color = hsla_to_bgra(if is_selected {
            theme.ring
        } else {
            theme.border
        });
        let x0 = (start * width_f).round().max(0.0) as usize;
        let x1 = (end * width_f).round().max(0.0) as usize;
        canvas.fill_rect(x0, 0, x1, height_px, fill_color);
        canvas.fill_rect(x0, 0, x1, 1, border_color);
        if height_px > 1 {
            canvas.fill_rect(x0, height_px - 1, x1, height_px, border_color);
        }
    }

    let warn_fill = hsla_to_bgra(theme.warning.opacity(0.22));
    let warn_stripe = hsla_to_bgra(theme.warning.opacity(0.28));
    for &(lo, hi) in &lane.muted_ranges {
        let x0 = (lo * width_f).round().max(0.0) as usize;
        let x1 = (hi * width_f).round().max(0.0) as usize;
        canvas.fill_rect(x0, 0, x1, height_px, warn_fill);
        let mut cursor = x0;
        while cursor < x1 {
            let stripe_end = (cursor + 2).min(x1);
            canvas.fill_rect(cursor, 0, stripe_end, height_px, warn_stripe);
            cursor += 6;
        }
    }

    let peaks = lane
        .peaks
        .as_ref()
        .zip(lane.track)
        .and_then(|(peaks, track)| peaks.get(track))
        .filter(|peaks| !peaks.is_empty());
    if let Some(peaks) = peaks {
        let scale = peaks.iter().copied().fold(0.015f32, f32::max);
        let columns = (width_px / 2).max(1);
        let base_fg = if lane.muted {
            theme.muted_foreground.opacity(0.35)
        } else {
            theme.muted_foreground
        };
        let fg_active = hsla_to_bgra(base_fg);
        let fg_dim = hsla_to_bgra(base_fg.opacity(0.32));
        let mut seg_ix = 0usize;
        let mut mute_ix = 0usize;
        for column in 0..columns {
            let ix = column * peaks.len() / columns;
            let peak = peaks[ix.min(peaks.len() - 1)];
            let bar_h = (height_f * (peak / scale * 0.82)).max(1.0);
            let y0 = ((height_f - bar_h) * 0.5).floor().max(0.0) as usize;
            let y1 = (y0 + bar_h.ceil().max(1.0) as usize).min(height_px);
            let x0 = column * 2;
            let x1 = (x0 + 1).min(width_px);
            let fraction = column as f32 / columns as f32;
            while seg_ix < lane.segments.len() && lane.segments[seg_ix].1 < fraction {
                seg_ix += 1;
            }
            let in_kept = seg_ix < lane.segments.len() && lane.segments[seg_ix].0 <= fraction;
            while mute_ix < lane.muted_ranges.len() && lane.muted_ranges[mute_ix].1 < fraction {
                mute_ix += 1;
            }
            let in_muted =
                mute_ix < lane.muted_ranges.len() && lane.muted_ranges[mute_ix].0 <= fraction;
            let color = if in_kept && !in_muted {
                fg_active
            } else {
                fg_dim
            };
            canvas.fill_rect(x0, y0, x1, y1, color);
        }
    }

    nexory_ui_shared::bgra_render_image(w, h, buf)
}

/// Paints a multi-segment lane using a cached backdrop `RenderImage` plus a single playhead quad.
pub fn paint_lane(
    bounds: Bounds<Pixels>,
    lane: LanePaint,
    cache: &LaneBackdropCache,
    window: &mut Window,
    cx: &mut App,
) {
    let theme = cx.theme();
    let playhead_color = theme.foreground;
    let (width, height) = (bounds.size.width, bounds.size.height);
    let w = (f32::from(width).round() as i32).clamp(1, 4096) as u32;
    let h = (f32::from(height).round() as i32).clamp(1, 256) as u32;
    let theme_colors = [
        hsla_to_bgra(theme.background.opacity(0.65)),
        hsla_to_bgra(theme.secondary),
        hsla_to_bgra(theme.secondary_hover),
        hsla_to_bgra(theme.secondary_active),
        hsla_to_bgra(theme.border),
        hsla_to_bgra(theme.ring),
        hsla_to_bgra(theme.warning),
        hsla_to_bgra(theme.muted_foreground),
    ];
    let fingerprint = lane_fingerprint(w, h, &lane, &theme_colors);

    let image = {
        let lanes = cache.lanes.borrow();
        lanes
            .get(&lane.lane_index)
            .filter(|cached| cached.fingerprint == fingerprint)
            .map(|cached| Arc::clone(&cached.image))
    };
    let (image, evicted) = match image {
        Some(image) => (Some(image), None),
        None => {
            let built = rasterize_lane_backdrop(w, h, &lane, theme);
            let old = if let Some(ref fresh) = built {
                cache.lanes.borrow_mut().insert(
                    lane.lane_index,
                    CachedLane {
                        fingerprint,
                        image: Arc::clone(fresh),
                    },
                )
            } else {
                None
            };
            (built, old)
        }
    };
    if let Some(old) = evicted {
        cx.drop_image(old.image, Some(window));
    }
    if let Some(image) = image {
        let _ = window.paint_image(bounds, bounds, Corners::default(), image, 0, false);
    }

    // Playhead (the only dynamic element at 60 Hz).
    let playhead_x = bounds.origin.x + width * lane.playhead;
    window.paint_quad(fill(
        Bounds::new(
            point(playhead_x - px(1.), bounds.origin.y),
            size(px(2.), height),
        ),
        playhead_color,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_fresh_timeline_exports_the_whole_clip_unchanged() {
        let timeline = TimelineState::new(10.0, &labels(&["Combined Mix", "Mic"]), 2, None);
        let edit = timeline.to_edit();
        assert_eq!(edit.video, [[0.0, 10.0]]);
        assert!(edit.validate(10.0, 2).is_ok());
        assert!(!timeline.rebuilds_mix());
        let mix = timeline.to_mix_config(0.5, false, None);
        assert!(mix.has_combined_mix);
        assert!(mix.tracks.iter().all(|track| !track.is_edited()));
    }

    #[test]
    fn editing_an_individual_track_rebuilds_combined_mix_without_its_edits() {
        let names = labels(&["Combined Mix", "System Audio", "Microphone"]);
        let mut timeline = TimelineState::new(8.0, &names, 3, None);
        timeline.tracks[0].volume = 1.5;
        assert!(!timeline.rebuilds_mix());
        assert!(timeline.track_editable(0));
        timeline.tracks[2].muted = true;
        assert!(timeline.rebuilds_mix());
        assert!(!timeline.track_editable(0));
        let edit = timeline.to_edit();
        assert_eq!(edit.audio[0], fresh_track(8.0));
        assert!(edit.audio[2].muted);
        let mix = timeline.to_mix_config(1.0, false, None);
        assert!(!mix.tracks[0].is_edited());
        assert!(!nexory_player::mix::track_active(&mix, 0, 3));
        assert!(nexory_player::mix::track_active(&mix, 1, 3));
    }

    #[test]
    fn split_remove_and_edge_clamping_preserve_non_overlapping_segments() {
        let mut timeline = TimelineState::new(10.0, &[], 0, None);
        assert!(timeline.split_at(3.0));
        assert_eq!(timeline.video, [[0.0, 3.0], [3.0, 10.0]]);
        assert_eq!(timeline.selected_segment, 1);
        assert!(timeline.split_at(7.0));
        assert_eq!(timeline.video, [[0.0, 3.0], [3.0, 7.0], [7.0, 10.0]]);
        // Remove the middle segment.
        timeline.selected_segment = 1;
        assert!(timeline.remove_selected_segment());
        assert_eq!(timeline.video, [[0.0, 3.0], [7.0, 10.0]]);
        // Dragging segment 0's end cannot cross into segment 1's start (7.0).
        timeline.selected_segment = 0;
        assert_eq!(timeline.set_edge(DragTarget::TrimEnd, 9.0), 7.0);
        assert_eq!(timeline.video[0], [0.0, 7.0]);
        // Dragging segment 1's start cannot cross before segment 0's end (7.0).
        timeline.selected_segment = 1;
        assert_eq!(timeline.set_edge(DragTarget::TrimStart, 5.0), 7.0);
        assert!(timeline.to_edit().validate(10.0, 0).is_ok());
    }

    #[test]
    fn undo_and_redo_restore_split_remove_and_mute_segment_edits() {
        let names = labels(&["Combined Mix", "Game Audio", "Microphone"]);
        let mut timeline = TimelineState::new(10.0, &names, 3, None);
        // Split and mute a sub-range on Microphone (lane 3 -> track 2).
        timeline.select_lane(3, Some(5.0));
        assert!(timeline.split_at(4.0));
        assert!(timeline.split_at(7.0));
        timeline.selected_segment = 1; // [4.0, 7.0]
        assert!(timeline.toggle_mute_selected_segment());
        assert!(timeline.selected_segment_muted());
        assert_eq!(timeline.tracks[2].muted_ranges, [[4.0, 7.0]]);
        assert!(timeline.rebuilds_mix());
        // Undo mute, then redo mute.
        assert!(timeline.undo());
        assert!(!timeline.selected_segment_muted());
        assert!(timeline.redo());
        assert!(timeline.selected_segment_muted());
        // Undo back to clean state.
        assert!(timeline.undo());
        assert!(timeline.undo());
        assert!(timeline.undo());
        assert!(!timeline.can_undo());
        assert_eq!(timeline.tracks[2].ranges, [[0.0, 10.0]]);
    }

    #[test]
    fn saved_multi_segment_edits_round_trip_to_export_and_live_mix() {
        let mut mic = fresh_track(10.0);
        mic.ranges = vec![[1.0, 4.0], [6.0, 9.0]];
        mic.muted_ranges = vec![[2.0, 3.0]];
        let saved = TimelineEdit {
            video: vec![[1.0, 4.0], [6.0, 9.0]],
            audio: vec![fresh_track(10.0), mic],
            speed: 1.5,
        };
        let restored = TimelineState::new(10.0, &labels(&["Combined Mix", "Mic"]), 2, Some(&saved));
        assert_eq!(restored.video, [[1.0, 4.0], [6.0, 9.0]]);
        assert_eq!(restored.speed, 1.5);
        assert!(restored.rebuilds_mix());
        assert_eq!(restored.to_edit().video, [[1.0, 4.0], [6.0, 9.0]]);
        let mix = restored.to_mix_config(1.0, false, None);
        assert_eq!((mix.trim_start, mix.trim_end), (1.0, 9.0));
        // Removed audio ranges ([0,1], [4,6], [9,10]) plus [2,3] are all muted in live WASAPI mix.
        assert_eq!(
            mix.tracks[1].muted_ranges,
            [[0.0, 1.0], [2.0, 3.0], [4.0, 6.0], [9.0, 10.0]]
        );
    }

    #[test]
    fn playback_jumps_across_removed_video_gaps_and_stops_at_final_end() {
        let mut timeline = TimelineState::new(10.0, &[], 0, None);
        timeline.video = vec![[1.0, 3.0], [6.0, 8.0]];
        assert_eq!(
            timeline.next_playback_time(0.2),
            Some(PlaybackJump::Seek(1.0))
        );
        assert_eq!(timeline.next_playback_time(2.0), None);
        assert_eq!(
            timeline.next_playback_time(3.05),
            Some(PlaybackJump::Seek(6.0))
        );
        assert_eq!(timeline.next_playback_time(7.0), None);
        assert_eq!(
            timeline.next_playback_time(8.02),
            Some(PlaybackJump::End(8.0))
        );
    }

    #[test]
    fn times_map_from_lane_pixels() {
        let bounds = Bounds::new(point(px(100.), px(0.)), size(px(200.), px(10.)));
        assert_eq!(time_at(px(200.), bounds, 10.0), 5.0);
        assert_eq!(time_at(px(50.), bounds, 10.0), 0.0);
        assert_eq!(time_at(px(400.), bounds, 10.0), 10.0);
    }
}
