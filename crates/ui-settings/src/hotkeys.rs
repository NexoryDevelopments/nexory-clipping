//! The Shortcuts card: feature toggles and the shortcut editor, which pauses global hotkeys and
//! records the next key press within five seconds.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, h_flex,
};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Div, IntoElement, Keystroke, ParentElement as _,
    Styled as _, Subscription, Task, Window, div, prelude::FluentBuilder as _,
};
use nexory_core::Config;
use nexory_service::diagnostics::Issue;
use nexory_ui_shared::{t, t_with};

use crate::settings_view::SettingsView;
use crate::{card, child_id, label, row};

/// How long the editor waits for a key press.
const CAPTURE_SECONDS: u32 = 5;
const MODIFIERS: [&str; 4] = ["Ctrl", "Alt", "Shift", "Win"];

/// Serializes pausing and restoring global hotkeys in request order.
static HOTKEY_GATE: Mutex<()> = Mutex::new(());

/// Sets a feature toggle on the draft.
type SetFlag = fn(&mut Config, bool);

/// A shortcut the editor can record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Slot {
    /// `Config::hotkeys[i]`: replay, screenshot, snip, recording.
    Action(usize),
    /// The extra replay of this many seconds.
    Extra(u32),
}

impl Slot {
    fn key(self) -> String {
        match self {
            Self::Action(index) => format!("action-{index}"),
            Self::Extra(seconds) => format!("extra-{seconds}"),
        }
    }

    pub(crate) fn binding(self, config: &Config) -> Option<&str> {
        match self {
            Self::Action(index) => config.hotkeys.get(index).map(String::as_str),
            Self::Extra(seconds) => config
                .extra_replays
                .iter()
                .find(|clip| clip.seconds == seconds)
                .map(|clip| clip.hotkey.as_str()),
        }
    }

    pub(crate) fn set_binding(self, config: &mut Config, binding: String) {
        match self {
            Self::Action(index) => {
                if let Some(slot) = config.hotkeys.get_mut(index) {
                    *slot = binding;
                }
            }
            Self::Extra(seconds) => {
                if let Some(clip) = config
                    .extra_replays
                    .iter_mut()
                    .find(|clip| clip.seconds == seconds)
                {
                    clip.hotkey = binding;
                }
            }
        }
    }

    /// Whether the shortcut is active; disabled features keep their binding but do not register.
    pub(crate) fn enabled(self, config: &Config) -> bool {
        match self {
            Self::Action(1) => config.screenshots_enabled,
            Self::Action(2) => config.snipping_enabled,
            Self::Action(3) => config.recording_enabled,
            _ => true,
        }
    }
}

/// Every editable shortcut, in display order.
pub(crate) fn slots(config: &Config) -> Vec<Slot> {
    (0..config.hotkeys.len())
        .map(Slot::Action)
        .chain(
            config
                .extra_replays
                .iter()
                .map(|clip| Slot::Extra(clip.seconds)),
        )
        .collect()
}

/// The binding for a key press in the `Ctrl+Alt+F8` form the hotkey registrar parses, or `None`
/// for keys a Windows hotkey cannot use. Modifier-only presses are not bindings.
pub(crate) fn binding_from_keystroke(keystroke: &Keystroke) -> Option<String> {
    let key = match keystroke.key.as_str() {
        "space" => "Space".to_owned(),
        "tab" => "Tab".to_owned(),
        "enter" => "Enter".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "insert" => "Insert".to_owned(),
        "delete" => "Delete".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "printscreen" | "prtsc" | "prtscn" | "snapshot" => "PrintScreen".to_owned(),
        key if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => {
            key.to_ascii_uppercase()
        }
        key => match key.strip_prefix('f').map(str::parse::<u8>) {
            Some(Ok(number @ 1..=24)) => format!("F{number}"),
            _ => oem_binding_key(key)?,
        },
    };
    let modifiers = &keystroke.modifiers;
    let held = [
        modifiers.control,
        modifiers.alt,
        modifiers.shift,
        modifiers.platform,
    ];
    let mut parts: Vec<String> = MODIFIERS
        .iter()
        .zip(held)
        .filter(|(_, held)| *held)
        .map(|(name, _)| (*name).to_owned())
        .collect();
    parts.push(key);
    Some(parts.join("+"))
}

fn oem_binding_key(key: &str) -> Option<String> {
    let mut chars = key.chars();
    let ch = chars.next()?;
    if chars.next().is_some() || !nexory_core::is_current_layout_oem_key(ch) {
        return None;
    }
    if ch == '+' {
        return Some("Plus".to_owned());
    }
    let upper: String = ch.to_uppercase().collect();
    Some(if upper.chars().count() == 1 {
        upper
    } else {
        ch.to_string()
    })
}

/// A binding in canonical form for comparison: upper case, key first, then the sorted distinct
/// modifiers. Print Screen aliases compare equal.
pub(crate) fn shortcut_signature(binding: &str) -> String {
    let mut parts: Vec<String> = binding
        .split('+')
        .map(|part| part.trim().to_uppercase())
        .collect();
    let key = parts.pop().unwrap_or_default();
    let key = match key.as_str() {
        "PRTSC" | "PRTSCN" => "PRINTSCREEN".to_owned(),
        _ => key,
    };
    parts.sort();
    parts.dedup();
    std::iter::once(key)
        .chain(parts)
        .collect::<Vec<_>>()
        .join("+")
}

/// The display keys of a binding.
pub(crate) fn binding_keys(binding: &str) -> Vec<&str> {
    binding
        .split('+')
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .collect()
}

/// Whether `binding` is already used by another enabled shortcut or a monitor shortcut.
pub(crate) fn conflicts(config: &Config, slot: Slot, binding: &str) -> bool {
    let signature = shortcut_signature(binding);
    slots(config)
        .into_iter()
        .filter(|other| *other != slot && other.enabled(config))
        .filter_map(|other| other.binding(config))
        .chain(config.recording_hotkeys.iter().map(String::as_str))
        .filter(|other| !other.is_empty())
        .any(|other| shortcut_signature(other) == signature)
}

/// Whether two enabled shortcuts share a binding.
pub(crate) fn has_duplicates(config: &Config) -> bool {
    let mut seen = std::collections::HashSet::new();
    slots(config)
        .into_iter()
        .filter(|slot| slot.enabled(config))
        .filter_map(|slot| slot.binding(config))
        .chain(config.recording_hotkeys.iter().map(String::as_str))
        .filter(|binding| !binding.is_empty())
        .any(|binding| !seen.insert(shortcut_signature(binding)))
}

/// A shortcut being recorded. Dropping it stops listening.
pub(crate) struct Capture {
    slot: Slot,
    remaining: u32,
    _countdown: Task<()>,
    _keys: Subscription,
}

/// Identifies the latest capture, so a pause request still queued behind its restore does
/// nothing.
static CAPTURE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Serialized restore used on view drop so an in-flight `start_capture` pause cannot win the race.
pub(crate) fn restore_hotkeys_on_drop(service: &nexory_service::AppService) {
    let generation = CAPTURE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let _gate = HOTKEY_GATE.lock().unwrap_or_else(PoisonError::into_inner);
    if CAPTURE_GENERATION.load(Ordering::Acquire) == generation
        && let Err(error) = service.set_hotkeys_paused(false)
    {
        eprintln!("Restoring hotkeys: {error}");
    }
}

pub(crate) fn advance_capture_generation() -> u64 {
    CAPTURE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

impl SettingsView {
    fn start_capture(&mut self, slot: Slot, window: &mut Window, cx: &mut Context<Self>) {
        if self.capture.is_some() || self.is_busy() {
            return;
        }
        self.hotkey_error = None;
        let generation = CAPTURE_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
        let service = self.service().clone();
        let pause = cx.background_spawn(async move {
            let _gate = HOTKEY_GATE.lock().unwrap_or_else(PoisonError::into_inner);
            if CAPTURE_GENERATION.load(Ordering::Acquire) != generation {
                return Ok(());
            }
            service.logged(Issue::Hotkeys, || service.set_hotkeys_paused(true))
        });
        let owner = window.window_handle();
        let countdown = cx.spawn(async move |this, cx| {
            const POLL_MS: u64 = 25;
            const TICKS_PER_SECOND: u32 = 40;
            if pause.await.is_err() {
                let _ = this.update(cx, |this, cx| {
                    this.finish_capture(cx);
                    this.hotkey_error = Some(t(cx, "could_not_start_shortcut_capture"));
                });
                return;
            }
            let mut print_screen = nexory_core::PrintScreenCapture::start();
            for remaining in (0..CAPTURE_SECONDS).rev() {
                for _ in 0..TICKS_PER_SECOND {
                    cx.background_executor()
                        .timer(Duration::from_millis(POLL_MS))
                        .await;
                    let binding = print_screen.poll();
                    let active = cx
                        .update_window(owner, |_, window, _| window.is_window_active())
                        .unwrap_or(false);
                    if active && let Some(binding) = binding {
                        let _ = this.update(cx, |this, cx| {
                            this.apply_captured_binding(binding, cx);
                        });
                        return;
                    }
                }
                let alive = this.update(cx, |this, cx| match this.capture.as_mut() {
                    Some(capture) if remaining > 0 => {
                        capture.remaining = remaining;
                        cx.notify();
                    }
                    _ => this.finish_capture(cx),
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        let view = cx.entity().downgrade();
        // Interceptors run before key bindings, so shell shortcuts such as Esc or Ctrl+F are
        // recorded instead of triggering.
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle() != owner {
                return;
            }
            let keystroke = event.keystroke.clone();
            if view
                .update(cx, |this, cx| this.on_capture_key(&keystroke, cx))
                .is_ok()
            {
                cx.stop_propagation();
            }
        });
        self.capture = Some(Capture {
            slot,
            remaining: CAPTURE_SECONDS,
            _countdown: countdown,
            _keys: keys,
        });
        cx.notify();
    }

    fn on_capture_key(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) {
        if self.capture.is_none() || keystroke.is_modifier_key() {
            return;
        }
        if keystroke.key == "escape" && !keystroke.modifiers.modified() {
            self.finish_capture(cx);
            return;
        }
        match binding_from_keystroke(keystroke) {
            None => {
                self.hotkey_error = Some(t(cx, "press_one_shortcut_key"));
                self.finish_capture(cx);
            }
            Some(binding) => self.apply_captured_binding(binding, cx),
        }
    }

    fn apply_captured_binding(&mut self, binding: String, cx: &mut Context<Self>) {
        let Some(slot) = self.capture.as_ref().map(|capture| capture.slot) else {
            return;
        };
        if conflicts(&self.draft, slot, &binding) {
            self.hotkey_error = Some(t(cx, "shortcut_already_assigned"));
        } else {
            self.edit(cx, |config| slot.set_binding(config, binding));
        }
        self.finish_capture(cx);
    }

    /// Stops a running capture and restores global hotkeys.
    pub(crate) fn cancel_capture(&mut self, cx: &mut Context<Self>) {
        if self.capture.is_some() {
            self.finish_capture(cx);
        }
    }

    fn finish_capture(&mut self, cx: &mut Context<Self>) {
        self.capture = None;
        CAPTURE_GENERATION.fetch_add(1, Ordering::AcqRel);
        let service = self.service().clone();
        let restore = cx.background_spawn(async move {
            let _gate = HOTKEY_GATE.lock().unwrap_or_else(PoisonError::into_inner);
            service.logged(Issue::Hotkeys, || service.set_hotkeys_paused(false))
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = restore.await {
                let _ = this.update(cx, |this, cx| {
                    this.hotkey_error = Some(error.to_string());
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn render_shortcut(&self, slot: Slot, cx: &mut Context<Self>) -> Div {
        let config = &self.draft;
        let enabled = slot.enabled(config);
        let text = match slot {
            Slot::Action(0) => t_with(
                cx,
                "save_replay_length",
                &[("seconds", &config.clip_seconds.to_string())],
            ),
            Slot::Action(1) => t(cx, "screenshot"),
            Slot::Action(2) => t(cx, "snip"),
            Slot::Action(_) => t(cx, "start_stop_recording"),
            Slot::Extra(seconds) => t_with(
                cx,
                "save_replay_length",
                &[("seconds", &seconds.to_string())],
            ),
        };
        let listening = self.capture.as_ref().filter(|capture| capture.slot == slot);
        let locked = self.is_busy() || (self.capture.is_some() && listening.is_none());
        let toggle: Option<(&'static str, SetFlag, bool)> = match slot {
            Slot::Action(1) => Some((
                "screenshots-enabled",
                |config, on| config.screenshots_enabled = on,
                config.screenshots_enabled,
            )),
            Slot::Action(2) => Some((
                "snipping-enabled",
                |config, on| config.snipping_enabled = on,
                config.snipping_enabled,
            )),
            Slot::Action(3) => Some((
                "recording-enabled",
                |config, on| config.recording_enabled = on,
                config.recording_enabled,
            )),
            _ => None,
        };
        let name: AnyElement = match toggle {
            Some((id, set, checked)) => Checkbox::new(id)
                .checked(checked)
                .label(text.clone())
                .disabled(locked || listening.is_some())
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    let checked = *checked;
                    this.edit(cx, |config| set(config, checked))
                }))
                .into_any_element(),
            None => label(text.clone(), None, cx).into_any_element(),
        };
        let binding = slot.binding(config).unwrap_or_default();
        let face: AnyElement = match listening {
            Some(capture) => h_flex()
                .gap_2()
                .child(t(cx, "press_keys"))
                .child(div().text_color(cx.theme().muted_foreground).child(format!(
                    "{}{}",
                    capture.remaining,
                    t(cx, "s")
                )))
                .into_any_element(),
            None if binding.is_empty() => div().child(t(cx, "set_shortcut")).into_any_element(),
            None => h_flex()
                .gap_1()
                .children(
                    binding_keys(binding)
                        .into_iter()
                        .map(|key| Kbd::label(key.to_owned())),
                )
                .into_any_element(),
        };
        row(
            name,
            Button::new(child_id("shortcut", slot.key()))
                .small()
                .outline()
                .selected(listening.is_some())
                .tooltip(t_with(cx, "change_shortcut", &[("action", &text)]))
                .disabled(!enabled || locked)
                .child(face)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.capture.is_some() {
                        this.cancel_capture(cx);
                    } else {
                        this.start_capture(slot, window, cx);
                    }
                })),
            cx,
        )
    }

    pub(crate) fn render_shortcuts(&self, cx: &mut Context<Self>) -> AnyElement {
        let warning = has_duplicates(&self.draft).then(|| t(cx, "shortcut_already_assigned"));
        let error = self.hotkey_error.clone().or(warning);
        let danger = cx.theme().danger;
        card(t(cx, "shortcuts"), cx)
            .when_some(error, |card, error| {
                card.child(
                    div()
                        .px_3p5()
                        .pb_2()
                        .text_xs()
                        .text_color(danger)
                        .child(error),
                )
            })
            .children(
                slots(&self.draft)
                    .into_iter()
                    .map(|slot| self.render_shortcut(slot, cx)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Modifiers;

    fn press(key: &str, modifiers: Modifiers) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.into(),
            key_char: None,
        }
    }

    #[test]
    fn key_presses_become_registrar_bindings() {
        let ctrl_alt = Modifiers {
            control: true,
            alt: true,
            ..Modifiers::default()
        };
        assert_eq!(
            binding_from_keystroke(&press("f8", ctrl_alt)).as_deref(),
            Some("Ctrl+Alt+F8")
        );
        assert_eq!(
            binding_from_keystroke(&press("k", Modifiers::shift())).as_deref(),
            Some("Shift+K")
        );
        let all = Modifiers {
            control: true,
            alt: true,
            shift: true,
            platform: true,
            function: false,
        };
        assert_eq!(
            binding_from_keystroke(&press("pageup", all)).as_deref(),
            Some("Ctrl+Alt+Shift+Win+PageUp")
        );
        assert_eq!(
            binding_from_keystroke(&press("7", Modifiers::default())).as_deref(),
            Some("7")
        );
        let ctrl_shift = Modifiers {
            control: true,
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(
            binding_from_keystroke(&press("printscreen", Modifiers::default())).as_deref(),
            Some("PrintScreen")
        );
        assert_eq!(
            binding_from_keystroke(&press("printscreen", ctrl_shift)).as_deref(),
            Some("Ctrl+Shift+PrintScreen")
        );
        assert_eq!(binding_from_keystroke(&press("f25", ctrl_alt)), None);
        assert_eq!(binding_from_keystroke(&press("menu", ctrl_alt)), None);
        assert_eq!(binding_from_keystroke(&press("!", ctrl_alt)), None);
        if nexory_core::is_current_layout_oem_key('¨') {
            assert_eq!(
                binding_from_keystroke(&press("¨", Modifiers::default())).as_deref(),
                Some("¨")
            );
            assert_eq!(
                binding_from_keystroke(&press("¨", ctrl_alt)).as_deref(),
                Some("Ctrl+Alt+¨")
            );
        }
        if nexory_core::is_current_layout_oem_key('-') {
            assert_eq!(
                binding_from_keystroke(&press("-", Modifiers::default())).as_deref(),
                Some("-")
            );
        }
        if nexory_core::is_current_layout_oem_key('+') {
            assert_eq!(
                binding_from_keystroke(&press("+", ctrl_alt)).as_deref(),
                Some("Ctrl+Alt+Plus")
            );
        }
        if nexory_core::is_current_layout_oem_key('å') {
            assert_eq!(
                binding_from_keystroke(&press("å", Modifiers::default())).as_deref(),
                Some("Å")
            );
        }
    }

    #[test]
    fn signatures_ignore_case_order_and_print_screen_aliases() {
        assert_eq!(
            shortcut_signature("ctrl+alt+f8"),
            shortcut_signature("Alt + Ctrl + F8")
        );
        assert_eq!(
            shortcut_signature("PrtSc"),
            shortcut_signature("PrintScreen")
        );
        assert_eq!(shortcut_signature("ctrl+¨"), shortcut_signature("Ctrl + ¨"));
        assert_eq!(shortcut_signature("ctrl+å"), shortcut_signature("Ctrl+Å"));
        assert_ne!(shortcut_signature("Ctrl+F8"), shortcut_signature("Alt+F8"));
        assert_eq!(binding_keys("Ctrl+ Alt +F8"), ["Ctrl", "Alt", "F8"]);
        assert_eq!(binding_keys("¨"), ["¨"]);
        assert_eq!(binding_keys("Ctrl+¨"), ["Ctrl", "¨"]);
        assert!(binding_keys("").is_empty());
    }

    #[test]
    fn conflicts_skip_the_edited_slot_and_disabled_features() {
        let mut config = Config::default();
        assert!(!has_duplicates(&config));
        assert!(conflicts(&config, Slot::Action(0), "alt+ctrl+f9"));
        assert!(!conflicts(&config, Slot::Action(1), "Ctrl+Alt+F9"));
        config.screenshots_enabled = false;
        assert!(!conflicts(&config, Slot::Action(0), "Ctrl+Alt+F9"));
        config.extra_replays.push(nexory_core::ReplayShortcut {
            seconds: 30,
            hotkey: "Ctrl+Alt+F8".into(),
        });
        assert!(has_duplicates(&config));
        Slot::Extra(30).set_binding(&mut config, "Ctrl+Alt+F12".into());
        assert!(!has_duplicates(&config));
        assert_eq!(Slot::Extra(30).binding(&config), Some("Ctrl+Alt+F12"));
        config.recording_hotkeys = vec!["Ctrl+Alt+F12".into()];
        assert!(has_duplicates(&config));
    }
}
