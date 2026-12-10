//! The full-width player page: native video playback, the still viewer and the trim timeline.

mod player_view;
mod timeline;
mod track_order;

use gpui_kit::{App, KeyBinding, actions};

pub use player_view::{PlayerEvent, PlayerView};

gpui_kit::assets::icon_assets!(
    pub PlayerIcons,
    [
        Volume2,
        VolumeX,
        Download,
        Gauge,
        Scissors,
        Trash,
        AudioLines,
        ChevronLeft,
        ChevronRight,
        Maximize,
        Minimize
    ]
);

actions!(
    nexory_player,
    [
        TogglePlay,
        /// A frame back when paused, five seconds back while playing.
        StepBack,
        StepForward,
        /// One second back.
        NudgeBack,
        NudgeForward,
        ToggleMute,
        /// Navigate to the previous or next item in the library.
        PrevMedia,
        NextMedia,
        /// Toggle fullscreen playback.
        ToggleFullscreen,
        /// Splits the selected timeline lane at the current playhead.
        SplitSegment,
        UndoEdit,
        RedoEdit,
    ]
);

pub(crate) const KEY_CONTEXT: &str = "NexoryPlayer";

/// Binds the player's keyboard shortcuts. Call once at startup.
pub fn init(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("space", TogglePlay, context),
        KeyBinding::new("left", StepBack, context),
        KeyBinding::new("right", StepForward, context),
        KeyBinding::new("shift-left", NudgeBack, context),
        KeyBinding::new("shift-right", NudgeForward, context),
        KeyBinding::new("alt-left", PrevMedia, context),
        KeyBinding::new("alt-right", NextMedia, context),
        KeyBinding::new("m", ToggleMute, context),
        KeyBinding::new("f", ToggleFullscreen, context),
        KeyBinding::new("s", SplitSegment, context),
        KeyBinding::new("ctrl-z", UndoEdit, context),
        KeyBinding::new("ctrl-y", RedoEdit, context),
        KeyBinding::new("ctrl-shift-z", RedoEdit, context),
    ]);
}
