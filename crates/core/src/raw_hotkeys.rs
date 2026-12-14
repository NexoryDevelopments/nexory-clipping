use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

const GENERIC_DESKTOP: u16 = 0x01;
const KEYBOARD: u16 = 0x06;

pub(super) struct RawHotkeys {
    window: HWND,
    held: [bool; 256],
}

impl RawHotkeys {
    pub(super) fn start() -> windows::core::Result<Self> {
        // SAFETY: This message-only window and its registration stay on the hotkey thread.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )?
        };
        // SAFETY: The initialized registration points to the new live window.
        let registered = unsafe {
            RegisterRawInputDevices(
                &[registration(window, RIDEV_INPUTSINK)],
                size_of::<RAWINPUTDEVICE>() as u32,
            )
        };
        if let Err(error) = registered {
            // SAFETY: The window belongs to this thread and was not registered.
            unsafe {
                let _ = DestroyWindow(window);
            }
            return Err(error);
        }
        Ok(Self {
            window,
            held: [false; 256],
        })
    }

    pub(super) fn binding(
        &mut self,
        message: &MSG,
        bindings: &[(usize, HOT_KEY_MODIFIERS, u32)],
    ) -> Option<usize> {
        if message.hwnd != self.window {
            return None;
        }
        let keyboard = read_keyboard(message);
        // SAFETY: The caller is handling WM_INPUT for this message-only window.
        unsafe {
            DefWindowProcW(
                message.hwnd,
                message.message,
                message.wParam,
                message.lParam,
            )
        };
        let keyboard = keyboard?;
        let key = u32::from(keyboard.VKey);
        if !bindings
            .iter()
            .any(|&(_, _, binding_key)| key == binding_key)
            || !key_pressed(
                &mut self.held,
                key,
                keyboard.Flags & RI_KEY_BREAK as u16 != 0,
            )
            // F12 only uses raw input because Windows reserves it for the debugger.
            || (key != u32::from(VK_F12.0) && message.wParam.0 != RIM_INPUTSINK as usize)
        {
            return None;
        }
        let modifiers = current_modifiers();
        bindings.iter().find_map(|&(index, required, binding_key)| {
            (key == binding_key && modifiers == required).then_some(index)
        })
    }
}

impl Drop for RawHotkeys {
    fn drop(&mut self) {
        // SAFETY: Destruction runs on the window's creating thread.
        unsafe {
            let _ = RegisterRawInputDevices(
                &[registration(HWND::default(), RIDEV_REMOVE)],
                size_of::<RAWINPUTDEVICE>() as u32,
            );
            let _ = DestroyWindow(self.window);
        }
    }
}

fn registration(window: HWND, flags: RAWINPUTDEVICE_FLAGS) -> RAWINPUTDEVICE {
    RAWINPUTDEVICE {
        usUsagePage: GENERIC_DESKTOP,
        usUsage: KEYBOARD,
        dwFlags: flags,
        hwndTarget: window,
    }
}

fn read_keyboard(message: &MSG) -> Option<RAWKEYBOARD> {
    let mut raw = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    let header_size = size_of::<RAWINPUTHEADER>() as u32;
    // SAFETY: lParam is WM_INPUT's HRAWINPUT. The aligned buffer has size bytes available.
    let copied = unsafe {
        GetRawInputData(
            HRAWINPUT(message.lParam.0 as *mut _),
            RID_INPUT,
            Some((&raw mut raw).cast()),
            &mut size,
            header_size,
        )
    };
    if copied > size_of::<RAWINPUT>() as u32
        || copied < header_size + size_of::<RAWKEYBOARD>() as u32
        || raw.header.dwType != RIM_TYPEKEYBOARD.0
    {
        return None;
    }
    // SAFETY: The packet is large enough for RAWKEYBOARD and its header identifies a keyboard.
    Some(unsafe { raw.data.keyboard })
}

fn key_pressed(held: &mut [bool; 256], key: u32, released: bool) -> bool {
    held.get_mut(key as usize)
        .is_some_and(|slot| !std::mem::replace(slot, !released) && !released)
}

fn current_modifiers() -> HOT_KEY_MODIFIERS {
    let down = |key: VIRTUAL_KEY| (unsafe { GetAsyncKeyState(i32::from(key.0)) }) < 0;
    let mut modifiers = HOT_KEY_MODIFIERS::default();
    for (key, modifier) in [
        (VK_CONTROL, MOD_CONTROL),
        (VK_MENU, MOD_ALT),
        (VK_SHIFT, MOD_SHIFT),
    ] {
        if down(key) {
            modifiers |= modifier;
        }
    }
    if down(VK_LWIN) || down(VK_RWIN) {
        modifiers |= MOD_WIN;
    }
    modifiers
}

pub(super) fn first_delivery(last: &mut Option<(u32, bool)>, time: u32, from_raw: bool) -> bool {
    // WM_HOTKEY can jump the queue ahead of WM_INPUT from the same press.
    let duplicate = last.is_some_and(|(previous, raw)| {
        raw != from_raw && time.wrapping_sub(previous).min(previous.wrapping_sub(time)) <= 64
    });
    *last = (!duplicate).then_some((time, from_raw));
    !duplicate
}

/// Tracks Print Screen (`VK_SNAPSHOT`) presses during UI shortcut capture.
/// Windows does not deliver `WM_KEYDOWN` for `VK_SNAPSHOT`, so key-down interceptors miss it.
pub struct PrintScreenCapture {
    held: bool,
}

impl PrintScreenCapture {
    pub fn start() -> Self {
        // SAFETY: Querying async key state has no preconditions.
        let state = unsafe { GetAsyncKeyState(i32::from(VK_SNAPSHOT.0)) };
        Self { held: state < 0 }
    }

    /// Returns a binding like `"PrintScreen"` or `"Ctrl+PrintScreen"` on a fresh press.
    pub fn poll(&mut self) -> Option<String> {
        // SAFETY: Querying async key state has no preconditions.
        let state = unsafe { GetAsyncKeyState(i32::from(VK_SNAPSHOT.0)) };
        if !print_screen_pressed(&mut self.held, state) {
            return None;
        }
        Some(format_print_screen_binding(current_modifiers()))
    }
}

fn print_screen_pressed(held: &mut bool, state: i16) -> bool {
    let down = state < 0;
    let pressed = (state & 1) != 0 || (down && !*held);
    *held = down;
    pressed
}

fn format_print_screen_binding(modifiers: HOT_KEY_MODIFIERS) -> String {
    let mut parts = Vec::with_capacity(5);
    for (flag, name) in [
        (MOD_CONTROL, "Ctrl"),
        (MOD_ALT, "Alt"),
        (MOD_SHIFT, "Shift"),
        (MOD_WIN, "Win"),
    ] {
        if modifiers.contains(flag) {
            parts.push(name);
        }
    }
    parts.push("PrintScreen");
    parts.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_hotkey_ignores_held_key_repeats() {
        let mut held = [false; 256];
        let f8 = u32::from(VK_F8.0);
        assert!(key_pressed(&mut held, f8, false));
        assert!(!key_pressed(&mut held, f8, false));
        assert!(!key_pressed(&mut held, f8, true));
        assert!(key_pressed(&mut held, f8, false));
    }

    #[test]
    fn replay_hotkey_dispatches_once_when_both_input_paths_fire() {
        let mut last = None;
        assert!(first_delivery(&mut last, 100, false));
        assert!(!first_delivery(&mut last, 98, true));
        assert!(first_delivery(&mut last, 150, true));
        assert!(!first_delivery(&mut last, 151, false));
        assert!(first_delivery(&mut last, 220, true));
        assert!(first_delivery(&mut last, 240, true));
        assert!(first_delivery(&mut last, 400, false));
    }

    #[test]
    fn print_screen_binding_formats_modifiers_in_canonical_order() {
        assert_eq!(
            format_print_screen_binding(HOT_KEY_MODIFIERS::default()),
            "PrintScreen"
        );
        assert_eq!(
            format_print_screen_binding(MOD_CONTROL),
            "Ctrl+PrintScreen"
        );
        assert_eq!(format_print_screen_binding(MOD_ALT), "Alt+PrintScreen");
        assert_eq!(format_print_screen_binding(MOD_SHIFT), "Shift+PrintScreen");
        assert_eq!(format_print_screen_binding(MOD_WIN), "Win+PrintScreen");
        assert_eq!(
            format_print_screen_binding(MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_WIN),
            "Ctrl+Alt+Shift+Win+PrintScreen"
        );
    }

    #[test]
    fn print_screen_pressed_tracks_edges_repeats_and_fast_taps() {
        // Stale held key on start does not trigger on the first poll.
        let mut held = true;
        assert!(!print_screen_pressed(&mut held, i16::MIN));
        assert!(held);

        // Release clears held state without triggering.
        assert!(!print_screen_pressed(&mut held, 0));
        assert!(!held);

        // Fresh rising edge triggers once and suppresses held repeats.
        assert!(print_screen_pressed(&mut held, i16::MIN));
        assert!(held);
        assert!(!print_screen_pressed(&mut held, i16::MIN));
        assert!(held);

        // Release then fast tap (pressed and released between polls: LSB set, MSB clear).
        assert!(!print_screen_pressed(&mut held, 0));
        assert!(!held);
        assert!(print_screen_pressed(&mut held, 1));
        assert!(!held);
    }
}
