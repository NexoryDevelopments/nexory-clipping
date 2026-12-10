//! The recording monitor picker: a compact topmost window with the monitors to record and a
//! live microphone level.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, FocusHandle, Global,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, Styled as _,
    Task, Window, WindowBounds, WindowKind, WindowOptions, div, prelude::FluentBuilder as _, px,
    relative, size,
};
use nexory_capture::{MicrophoneHealth, RecordingMonitor};
use nexory_service::{AppService, MicMeterSample};
use nexory_ui_shared::mic_meter::{
    METER_GATE, METER_INTERVAL, SILENCE_HINT_SECONDS, meter_fill, mic_visual_key, next_generation,
};
use nexory_ui_shared::{service, t, t_with};

/// The mic meter owner name the service tracks for this window.
const METER_OWNER: &str = "record-monitor";
const WIDTH: f32 = 380.;

/// The open picker window.
#[derive(Default)]
struct PickerWindow(Option<AnyWindowHandle>);

impl Global for PickerWindow {}

/// Shows the picker for `monitors`, or focuses the open one.
pub fn open(monitors: Vec<RecordingMonitor>, cx: &mut App) {
    if let Some(window) = cx.default_global::<PickerWindow>().0
        && window
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    let service = service(cx);
    let height = service.prepare_recording_monitors(monitors) as f32;
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(WIDTH), px(height)),
            cx,
        ))),
        titlebar: None,
        kind: WindowKind::PopUp,
        is_resizable: false,
        is_minimizable: false,
        ..WindowOptions::default()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| MonitorPicker::new(service.clone(), window, cx))
    }) {
        Ok((window, _)) => cx.global_mut::<PickerWindow>().0 = Some(window),
        Err(error) => service.on_recording_monitors_failed(&error.to_string()),
    }
}

/// Closes the picker once recording has started.
pub fn close(cx: &mut App) {
    if let Some(window) = cx.default_global::<PickerWindow>().0.take() {
        let _ = window.update(cx, |_, window, _| window.remove_window());
    }
}

struct MonitorPicker {
    service: Arc<AppService>,
    monitors: Vec<RecordingMonitor>,
    microphone: bool,
    health: Option<MicrophoneHealth>,
    sample: Option<MicMeterSample>,
    closing: bool,
    error: Option<String>,
    focus: FocusHandle,
    meter: Option<Task<()>>,
    meter_generation: Arc<AtomicU64>,
    meter_stopped: bool,
}

impl MonitorPicker {
    fn new(service: Arc<AppService>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut picker = Self {
            monitors: service.recording_monitors(),
            microphone: service.settings().microphone,
            service,
            health: None,
            sample: None,
            closing: false,
            error: None,
            focus,
            meter: None,
            meter_generation: Arc::new(AtomicU64::new(0)),
            meter_stopped: false,
        };
        picker.start_meter(cx);
        picker
    }

    /// Opens the microphone off the foreground, then samples its level until closed.
    fn start_meter(&mut self, cx: &mut Context<Self>) {
        if !self.microphone {
            return;
        }
        let service = self.service.clone();
        let current = self.meter_generation.clone();
        let generation = next_generation(&self.meter_generation);
        self.meter = Some(cx.spawn(async move |this, cx| {
            let meter = service.clone();
            let health = cx
                .background_spawn(async move {
                    let _gate = METER_GATE.lock().unwrap_or_else(PoisonError::into_inner);
                    (current.load(Ordering::Acquire) == generation)
                        .then(|| meter.mic_meter_start(METER_OWNER))
                })
                .await;
            let Some(health) = health else {
                return;
            };
            if this
                .update(cx, |this, cx| {
                    this.health = Some(health);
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
                        let changed = mic_visual_key(this.sample) != mic_visual_key(Some(sample));
                        this.sample = Some(sample);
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

    fn stop_meter_async(&mut self) {
        if self.meter_stopped {
            return;
        }
        self.meter_stopped = true;
        self.meter = None;
        if !self.microphone {
            return;
        }
        let generation = next_generation(&self.meter_generation);
        let current = self.meter_generation.clone();
        let service = self.service.clone();
        std::thread::spawn(move || {
            let _gate = METER_GATE.lock().unwrap_or_else(PoisonError::into_inner);
            if current.load(Ordering::Acquire) == generation {
                service.mic_meter_stop(METER_OWNER);
            }
        });
    }

    /// Records `number`, or cancels with `None`, and closes the picker.
    fn finish(&mut self, number: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.stop_meter_async();
        match self.service.select_recording_monitor(number) {
            Ok(display) => {
                window.remove_window();
                if let Some(display) = display {
                    let service = self.service.clone();
                    cx.background_spawn(async move { service.record_monitor(display) })
                        .detach();
                }
            }
            Err(error) => {
                self.error = Some(error.to_string());
                self.closing = false;
                self.start_meter(cx);
                cx.notify();
            }
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let number = match key {
            "escape" => None,
            _ => match key.parse::<usize>() {
                Ok(number @ 1..=9)
                    if self.monitors.iter().any(|monitor| monitor.number == number) =>
                {
                    Some(number)
                }
                _ => return,
            },
        };
        cx.stop_propagation();
        if !event.is_held {
            self.finish(number, window, cx);
        }
    }

    fn render_microphone(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let level = self.sample.map_or(0., |sample| sample.level).clamp(0., 1.);
        let warning = |key: &str| div().text_xs().text_color(theme.warning).child(t(cx, key));
        let status = match (&self.health, self.sample) {
            (Some(health), _) if health.access_denied => Some(
                v_flex()
                    .gap_1()
                    .child(warning("mic_privacy_blocked"))
                    .child(
                        Button::new("mic-privacy-settings")
                            .xsmall()
                            .label(t(cx, "open_mic_privacy_settings"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Err(error) = this.service.open_microphone_privacy_settings()
                                {
                                    this.error = Some(error.to_string());
                                    window.refresh();
                                }
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            ),
            (Some(health), _) if !health.available => {
                Some(warning("mic_unavailable").into_any_element())
            }
            (Some(health), _) if health.muted => {
                Some(warning("mic_windows_muted").into_any_element())
            }
            (Some(health), _) if health.volume <= 0.001 => {
                Some(warning("mic_windows_zero_volume").into_any_element())
            }
            (_, Some(sample)) if sample.active && sample.silent_seconds >= SILENCE_HINT_SECONDS => {
                Some(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(t(cx, "mic_silence_hint"))
                        .into_any_element(),
                )
            }
            _ => None,
        };
        v_flex()
            .mt_1()
            .pt_2()
            .gap_1p5()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(t(cx, "microphone_level")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h(px(7.))
                            .rounded_full()
                            .overflow_hidden()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.background)
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .bg(theme.primary)
                                    // Square-root scaling makes quiet speech visible.
                                    .w(relative(meter_fill(level))),
                            ),
                    ),
            )
            .children(status)
    }
}

impl Drop for MonitorPicker {
    fn drop(&mut self) {
        self.stop_meter_async();
        self.service.on_record_monitor_closed();
    }
}

impl Render for MonitorPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .size_full()
            .px_4()
            .py_3()
            .gap_1p5()
            .bg(theme.background)
            .text_color(theme.foreground)
            .border_1()
            .border_color(theme.border)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .font_semibold()
                            .child(t(cx, "choose_recording_monitor")),
                    )
                    .child(
                        Button::new("monitor-picker-close")
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .tooltip(t(cx, "cancel"))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.finish(None, window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(t(cx, "choose_recording_monitor_help")),
            )
            .when_some(self.error.clone(), |picker, error| {
                picker.child(div().text_sm().text_color(theme.danger).child(error))
            })
            .children(self.monitors.iter().map(|monitor| {
                let number = monitor.number;
                let name = monitor.display_number.unwrap_or(number).to_string();
                Button::new(("monitor", number))
                    .w_full()
                    .disabled(self.closing)
                    .on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.finish(Some(number), window, cx)
                        }),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .when(number <= 9, |row| row.child(Kbd::label(number.to_string())))
                            .child(div().flex_1().child(t_with(
                                cx,
                                "recording_monitor",
                                &[("number", &name)],
                            )))
                            .when(monitor.width > 0 && monitor.height > 0, |row| {
                                row.child(
                                    div()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!("{} × {}", monitor.width, monitor.height)),
                                )
                            }),
                    )
            }))
            .when(self.microphone, |picker| {
                picker.child(self.render_microphone(cx))
            })
    }
}
