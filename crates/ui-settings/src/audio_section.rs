//! The Audio card: audio source, the selected-apps manager and the live microphone meter.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::Select;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, h_flex};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Styled as _, Task, Window, div, prelude::FluentBuilder as _, relative,
};
use nexory_capture::MicrophoneHealth;
use nexory_core::AudioMode;
use nexory_service::MicMeterSample;
use nexory_ui_shared::mic_meter::{
    METER_GATE, METER_INTERVAL, SILENCE_HINT_SECONDS, meter_fill, mic_visual_key, next_generation,
};
use nexory_ui_shared::{t, t_with};

use crate::settings_view::SettingsView;
use crate::{OWNER, card, child_id, full_row, label, muted, row, select_slot};

/// The warning or hint the meter shows, as a localization key, most severe first.
pub(crate) fn mic_warning(
    health: Option<&MicrophoneHealth>,
    sample: Option<&MicMeterSample>,
) -> Option<&'static str> {
    match health {
        Some(health) if health.access_denied => Some("mic_privacy_blocked"),
        Some(health) if !health.available => Some("mic_unavailable"),
        Some(health) if health.muted => Some("mic_windows_muted"),
        Some(health) if health.volume <= 0.001 => Some("mic_windows_zero_volume"),
        _ => sample
            .filter(|sample| sample.active && sample.silent_seconds >= SILENCE_HINT_SECONDS)
            .map(|_| "mic_silence_hint"),
    }
}

/// The running microphone meter, if the Settings page shows one.
#[derive(Default)]
pub(crate) struct MicMeter {
    health: Option<MicrophoneHealth>,
    sample: Option<MicMeterSample>,
    poll: Option<Task<()>>,
    /// Bumped on every stop, so a start still queued behind it does nothing.
    generation: Arc<AtomicU64>,
}

impl MicMeter {
    pub(crate) fn is_running(&self) -> bool {
        self.poll.is_some()
    }

    pub(crate) fn advance_generation(&self) -> (Arc<AtomicU64>, u64) {
        let gen_id = next_generation(&self.generation);
        (self.generation.clone(), gen_id)
    }
}

/// The running playback apps the selected-apps picker offers.
pub(crate) struct AudioPicker {
    open: bool,
    loading: bool,
    apps: Vec<(String, String)>,
    error: Option<String>,
    query: Entity<InputState>,
    custom: Entity<InputState>,
}

impl AudioPicker {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let query =
            cx.new(|cx| InputState::new(window, cx).placeholder(t(cx, "search_playback_apps")));
        let custom = cx.new(|cx| InputState::new(window, cx).placeholder("game.exe"));
        cx.subscribe(&query, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        cx.subscribe_in(
            &custom,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.add_custom_app(window, cx);
                }
            },
        )
        .detach();
        Self {
            open: false,
            loading: false,
            apps: Vec::new(),
            error: None,
            query,
            custom,
        }
    }
}

impl SettingsView {
    /// Runs the meter while the Audio tab is showing and the microphone is on; stops it otherwise.
    pub(crate) fn sync_mic(&mut self, cx: &mut Context<Self>) {
        let wanted = self.is_audio_visible() && self.draft.microphone;
        if wanted == self.mic.is_running() {
            return;
        }
        let generation = self.mic.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let service = self.service().clone();
        if !wanted {
            self.mic.poll = None;
            self.mic.health = None;
            self.mic.sample = None;
            let current = self.mic.generation.clone();
            cx.background_spawn(async move {
                let _gate = METER_GATE.lock().unwrap_or_else(PoisonError::into_inner);
                // A later start owns the meter now.
                if current.load(Ordering::Acquire) == generation {
                    service.mic_meter_stop(OWNER);
                }
            })
            .detach();
            return;
        }
        let current = self.mic.generation.clone();
        self.mic.poll = Some(cx.spawn(async move |this, cx| {
            let start = cx.background_spawn({
                let service = service.clone();
                async move {
                    let _gate = METER_GATE.lock().unwrap_or_else(PoisonError::into_inner);
                    (current.load(Ordering::Acquire) == generation)
                        .then(|| service.mic_meter_start(OWNER))
                }
            });
            let Some(health) = start.await else {
                return;
            };
            if this
                .update(cx, |this, cx| {
                    this.mic.health = Some(health);
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
            loop {
                cx.background_executor().timer(METER_INTERVAL).await;
                let read = cx.background_spawn({
                    let service = service.clone();
                    async move { service.mic_meter_read() }
                });
                let sample = read.await;
                if this
                    .update(cx, |this, cx| {
                        let changed =
                            mic_visual_key(this.mic.sample) != mic_visual_key(Some(sample));
                        this.mic.sample = Some(sample);
                        if changed {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
        }));
    }

    fn open_audio_picker(&mut self, cx: &mut Context<Self>) {
        self.audio.open = !self.audio.open;
        if self.audio.open {
            self.refresh_audio_apps(cx);
        }
        cx.notify();
    }

    fn refresh_audio_apps(&mut self, cx: &mut Context<Self>) {
        if self.audio.loading {
            return;
        }
        self.audio.loading = true;
        self.audio.error = None;
        let task = cx.background_spawn(async { nexory_capture::playback_apps() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.audio.loading = false;
                match result {
                    Ok(apps) => {
                        this.audio.apps = apps
                            .into_iter()
                            .map(|app| (app.executable, app.label))
                            .collect()
                    }
                    Err(error) => this.audio.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_audio_app(&mut self, executable: String, cx: &mut Context<Self>) {
        self.edit(cx, |config| {
            if !config.audio_apps.contains(&executable) {
                config.audio_apps.push(executable);
            }
        });
    }

    fn add_custom_app(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.audio.custom.read(cx).value().trim().to_lowercase();
        if name.len() > 4 && name.ends_with(".exe") && !name.contains(['/', '\\', ':']) {
            self.add_audio_app(name, cx);
            self.audio
                .custom
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    fn open_privacy_settings(&mut self, cx: &mut Context<Self>) {
        let service = self.service().clone();
        cx.background_spawn(async move {
            if let Err(error) = service.open_microphone_privacy_settings() {
                eprintln!("Microphone privacy settings: {error}");
            }
        })
        .detach();
    }

    pub(crate) fn render_audio(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.is_busy();
        let config = &self.draft;
        let selected_apps = config.audio_mode == AudioMode::SelectedApps;
        let mode_hint = t(
            cx,
            if selected_apps {
                "records_game_and_selected_apps"
            } else {
                "records_everything_playing_on_your_default_output"
            },
        );
        card(t(cx, "settings_audio"), cx)
            .child(row(
                label(t(cx, "audio_source"), Some(mode_hint), cx),
                select_slot(
                    220.,
                    Select::new(&self.audio_mode.select).small().disabled(busy),
                ),
                cx,
            ))
            .map(|card| {
                if selected_apps {
                    card.child(row(
                        label(
                            t(cx, "game_being_recorded"),
                            Some(t(cx, "game_audio_automatic")),
                            cx,
                        ),
                        div(),
                        cx,
                    ))
                    .child(self.render_selected_apps(cx))
                } else {
                    card.child(row(
                        label(t(cx, "system_audio"), None, cx),
                        Switch::new("game-audio")
                            .checked(config.game_audio)
                            .accessibility_label(t(cx, "system_audio"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                let checked = *checked;
                                this.edit(cx, |config| config.game_audio = checked);
                                this.sync_preset(window, cx);
                            })),
                        cx,
                    ))
                }
            })
            .child(row(
                label(
                    t(cx, "microphone"),
                    Some(t(cx, "microphone_separate_track")),
                    cx,
                ),
                Switch::new("microphone")
                    .checked(config.microphone)
                    .accessibility_label(t(cx, "microphone"))
                    .disabled(busy)
                    .on_click(cx.listener(|this, checked: &bool, window, cx| {
                        let checked = *checked;
                        this.edit(cx, |config| config.microphone = checked);
                        this.sync_preset(window, cx);
                    })),
                cx,
            ))
            .when(config.microphone, |card| card.child(self.render_meter(cx)))
            .into_any_element()
    }

    fn render_selected_apps(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let picker = &self.audio;
        full_row(cx)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(t(cx, "apps_to_record")))
                    .child(
                        Button::new("audio-picker")
                            .small()
                            .outline()
                            .label(t(
                                cx,
                                if picker.open {
                                    "cancel"
                                } else {
                                    "add_audio_app"
                                },
                            ))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.open_audio_picker(cx))),
                    ),
            )
            .when(picker.open, |section| {
                let query = picker.query.read(cx).value().trim().to_lowercase();
                let matching: Vec<_> = picker
                    .apps
                    .iter()
                    .filter(|(executable, _)| !self.draft.audio_apps.contains(executable))
                    .filter(|(executable, label)| {
                        executable.contains(&query) || label.to_lowercase().contains(&query)
                    })
                    .cloned()
                    .collect();
                section
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Input::new(&picker.query).small().cleanable(true))
                            .child(
                                Button::new("refresh-audio-apps")
                                    .small()
                                    .outline()
                                    .icon(IconName::RefreshCw)
                                    .tooltip(t(cx, "refresh"))
                                    .loading(picker.loading)
                                    .disabled(busy)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.refresh_audio_apps(cx)),
                                    ),
                            ),
                    )
                    .map(|section| match () {
                        () if picker.loading => section.child(muted(t(cx, "scanning"), cx)),
                        () if matching.is_empty() && picker.error.is_none() => {
                            section.child(muted(
                                t(
                                    cx,
                                    if query.is_empty() {
                                        "playback_apps_empty"
                                    } else {
                                        "no_matches"
                                    },
                                ),
                                cx,
                            ))
                        }
                        () => section.child(h_flex().flex_wrap().gap_1p5().children(
                            matching.into_iter().map(|(executable, label)| {
                                Button::new(child_id("add-audio-app", executable.clone()))
                                    .small()
                                    .outline()
                                    .label(label)
                                    .tooltip(executable.clone())
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.add_audio_app(executable.clone(), cx)
                                    }))
                            }),
                        )),
                    })
                    .when_some(picker.error.clone(), |section, error| {
                        section.child(muted(error, cx))
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Input::new(&picker.custom).small().disabled(busy))
                            .child(
                                Button::new("add-custom-audio-app")
                                    .small()
                                    .outline()
                                    .icon(IconName::Plus)
                                    .tooltip(t(cx, "add_audio_app"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_custom_app(window, cx)
                                    })),
                            ),
                    )
            })
            .children(self.draft.audio_apps.iter().map(|name| {
                let app = name.clone();
                h_flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(name.clone()))
                    .child(
                        Button::new(child_id("remove-audio-app", name.clone()))
                            .small()
                            .ghost()
                            .label(t(cx, "remove_audio_app"))
                            .tooltip(t_with(cx, "remove_audio_app_named", &[("app", name)]))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.edit(cx, |config| {
                                    config.audio_apps.retain(|name| *name != app)
                                })
                            })),
                    )
            }))
    }

    fn render_meter(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let level = self.mic.sample.map_or(0., |sample| sample.level);
        let warning = mic_warning(self.mic.health.as_ref(), self.mic.sample.as_ref());
        let blocked = warning == Some("mic_privacy_blocked");
        full_row(cx)
            .bg(theme.background)
            .child(
                h_flex()
                    .gap_2p5()
                    .child(muted(t(cx, "microphone_level"), cx))
                    .child(
                        div()
                            .id("mic-meter")
                            .flex_1()
                            .h_2()
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.group_box)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(theme.primary)
                                    .w(relative(meter_fill(level))),
                            ),
                    ),
            )
            .when_some(warning, |row, key| {
                row.child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(if key == "mic_silence_hint" {
                                    theme.muted_foreground
                                } else {
                                    theme.warning
                                })
                                .child(t(cx, key)),
                        )
                        .when(blocked, |row| {
                            row.child(
                                Button::new("mic-privacy-settings")
                                    .small()
                                    .outline()
                                    .label(t(cx, "open_mic_privacy_settings"))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.open_privacy_settings(cx)
                                        }),
                                    ),
                            )
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(available: bool, access_denied: bool, muted: bool, volume: f32) -> MicrophoneHealth {
        MicrophoneHealth {
            available,
            access_denied,
            muted,
            volume,
        }
    }

    #[test]
    fn the_meter_is_square_root_scaled_and_clamped() {
        assert_eq!(meter_fill(0.), 0.);
        assert!((meter_fill(0.25) - 0.5).abs() < 1e-6);
        assert_eq!(meter_fill(4.), 1.);
        assert_eq!(meter_fill(-1.), 0.);
    }

    #[test]
    fn microphone_warnings_pick_the_most_severe() {
        let silent = MicMeterSample {
            level: 0.,
            silent_seconds: 12,
            active: true,
        };
        assert_eq!(
            mic_warning(Some(&health(true, true, true, 0.)), Some(&silent)),
            Some("mic_privacy_blocked")
        );
        assert_eq!(
            mic_warning(Some(&health(false, false, false, 1.)), None),
            Some("mic_unavailable")
        );
        assert_eq!(
            mic_warning(Some(&health(true, false, true, 1.)), None),
            Some("mic_windows_muted")
        );
        assert_eq!(
            mic_warning(Some(&health(true, false, false, 0.)), None),
            Some("mic_windows_zero_volume")
        );
        let ok = health(true, false, false, 0.8);
        assert_eq!(
            mic_warning(Some(&ok), Some(&silent)),
            Some("mic_silence_hint")
        );
        let brief = MicMeterSample {
            silent_seconds: 3,
            ..silent
        };
        assert_eq!(mic_warning(Some(&ok), Some(&brief)), None);
    }
}
