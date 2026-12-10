use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use image::RgbaImage;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, GlobalFree, HANDLE, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::DROPFILES;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use crate::Result;
use crate::raw_hotkeys::{RawHotkeys, first_delivery};

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum Action {
    Clip,
    Replay(u32),
    Screenshot,
    Snip,
    Record,
    RecordDisplay(usize),
}

const ACTIONS: [Action; 4] = [
    Action::Clip,
    Action::Screenshot,
    Action::Snip,
    Action::Record,
];

pub struct Hotkeys {
    id: u32,
    worker: Option<JoinHandle<()>>,
    pub unavailable: Vec<String>,
}

impl Hotkeys {
    pub fn start(
        config: &crate::Config,
        require_all: bool,
        notify: impl Fn(Action) + Send + 'static,
    ) -> Result<Self> {
        let bindings: Vec<_> = config
            .hotkeys
            .iter()
            .cloned()
            .zip(ACTIONS)
            .filter(|(_, action)| config.action_enabled(*action))
            .chain(
                config
                    .extra_replays
                    .iter()
                    .filter(|clip| !clip.hotkey.is_empty())
                    .map(|clip| (clip.hotkey.clone(), Action::Replay(clip.seconds))),
            )
            .chain(
                config
                    .recording_hotkeys
                    .iter()
                    .enumerate()
                    .filter(|(_, key)| config.recording_enabled && !key.is_empty())
                    .map(|(index, key)| (key.clone(), Action::RecordDisplay(index + 1))),
            )
            .collect();
        let keys: Vec<_> = bindings
            .iter()
            .map(|(key, _)| parse(key))
            .collect::<Result<_>>()?;
        for (index, key) in keys.iter().enumerate() {
            if keys[..index].contains(key) {
                return Err(format!("Shortcut {} is already assigned.", bindings[index].0).into());
            }
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker =
            thread::Builder::new()
                .name("nexory-hotkeys".into())
                .spawn(move || unsafe {
                    let mut message = MSG::default();
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                    let mut registered = Vec::new();
                    let mut unavailable = Vec::new();
                    let mut raw_bindings = Vec::new();
                    for (index, &(modifiers, key)) in keys.iter().enumerate() {
                        if key == u32::from(VK_F12.0) {
                            raw_bindings.push((index, modifiers, key));
                            continue;
                        }
                        let id = index as i32 + 1;
                        match RegisterHotKey(None, id, modifiers | MOD_NOREPEAT, key) {
                            Ok(()) => {
                                registered.push(id);
                                if matches!(bindings[index].1, Action::Clip | Action::Replay(_)) {
                                    raw_bindings.push((index, modifiers, key));
                                }
                            }
                            Err(error) => {
                                unavailable.push(format!("{} ({error})", bindings[index].0));
                            }
                        }
                    }
                    let raw = if raw_bindings.is_empty() {
                        None
                    } else {
                        match RawHotkeys::start() {
                            Ok(raw) => Some(raw),
                            Err(error) => {
                                eprintln!("Raw input hotkeys: {error}");
                                for &(index, _, key) in &raw_bindings {
                                    if key == u32::from(VK_F12.0) {
                                        unavailable
                                            .push(format!("{} ({error})", bindings[index].0));
                                    }
                                }
                                None
                            }
                        }
                    };
                    if (registered.is_empty() && raw.is_none())
                        || (require_all && !unavailable.is_empty())
                    {
                        let _ = sender.send(Err(format!(
                            "Windows could not register: {}",
                            unavailable.join(", ")
                        )));
                    } else {
                        let mut raw = raw;
                        let mut recent = vec![None; keys.len()];
                        if sender.send(Ok((GetCurrentThreadId(), unavailable))).is_ok() {
                            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                                let index = match message.message {
                                    WM_HOTKEY => Some(message.wParam.0.wrapping_sub(1)),
                                    WM_INPUT => raw
                                        .as_mut()
                                        .and_then(|raw| raw.binding(&message, &raw_bindings)),
                                    _ => None,
                                };
                                if let Some(index) = index
                                    && let Some((_, action)) = bindings.get(index)
                                    && first_delivery(
                                        &mut recent[index],
                                        message.time,
                                        message.message == WM_INPUT,
                                    )
                                {
                                    notify(*action);
                                }
                            }
                        }
                    }
                    for id in registered {
                        let _ = UnregisterHotKey(None, id);
                    }
                })?;
        match receiver.recv()? {
            Ok((id, unavailable)) => Ok(Self {
                id,
                worker: Some(worker),
                unavailable,
            }),
            Err(error) => {
                let _ = worker.join();
                Err(error.into())
            }
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

const OEM_VKEYS: [VIRTUAL_KEY; 14] = [
    VK_OEM_1,
    VK_OEM_PLUS,
    VK_OEM_COMMA,
    VK_OEM_MINUS,
    VK_OEM_PERIOD,
    VK_OEM_2,
    VK_OEM_3,
    VK_OEM_4,
    VK_OEM_5,
    VK_OEM_6,
    VK_OEM_7,
    VK_OEM_8,
    VK_OEM_102,
    VK_ABNT_C1,
];

fn oem_char_for_vk(vk: VIRTUAL_KEY, layout: HKL) -> Option<char> {
    // SAFETY: MapVirtualKeyExW reads the specified keyboard layout without mutating state.
    let mapped = unsafe { MapVirtualKeyExW(u32::from(vk.0), MAPVK_VK_TO_CHAR, Some(layout)) };
    let code = mapped & 0xFFFF;
    (code != 0)
        .then(|| char::from_u32(code))
        .flatten()
        .filter(|ch| !ch.is_control() && !ch.is_whitespace())
}

fn oem_vk_in_layout(ch: char, layout: HKL) -> Option<u32> {
    if layout.is_invalid() {
        return None;
    }
    let target = ch.to_lowercase();
    OEM_VKEYS.into_iter().find_map(|vk| {
        let mapped = oem_char_for_vk(vk, layout)?;
        mapped
            .to_lowercase()
            .eq(target.clone())
            .then_some(u32::from(vk.0))
    })
}

/// Whether `ch` is produced by an unshifted OEM or dead key on the calling thread's layout.
pub fn is_current_layout_oem_key(ch: char) -> bool {
    if ch.is_control() || ch.is_whitespace() {
        return false;
    }
    // SAFETY: Reading the calling thread's current keyboard layout has no preconditions.
    let layout = unsafe { GetKeyboardLayout(0) };
    oem_vk_in_layout(ch, layout).is_some()
}

fn oem_virtual_key(ch: char) -> Option<u32> {
    if ch.is_control() || ch.is_whitespace() {
        return None;
    }
    // Check the foreground window's layout first: hotkey registration runs on worker threads
    // whose own layout may still be the system default after the user switches layouts.
    // SAFETY: Querying the foreground window and its thread keyboard layout is read-only.
    let foreground = unsafe { GetForegroundWindow() };
    if !foreground.is_invalid() {
        let thread_id = unsafe { GetWindowThreadProcessId(foreground, None) };
        if thread_id != 0 {
            let layout = unsafe { GetKeyboardLayout(thread_id) };
            if let Some(vk) = oem_vk_in_layout(ch, layout) {
                return Some(vk);
            }
        }
    }
    // SAFETY: Reading the calling thread's current keyboard layout has no preconditions.
    let current = unsafe { GetKeyboardLayout(0) };
    if let Some(vk) = oem_vk_in_layout(ch, current) {
        return Some(vk);
    }
    // Fall back to any keyboard layout loaded in the session (such as in the elevated helper).
    // SAFETY: First call queries the count; second call fills a buffer of that exact length.
    let count = unsafe { GetKeyboardLayoutList(None) };
    if count <= 0 {
        return None;
    }
    let mut layouts = vec![HKL::default(); count as usize];
    let written = unsafe { GetKeyboardLayoutList(Some(&mut layouts)) };
    let written = written.clamp(0, count) as usize;
    layouts[..written]
        .iter()
        .find_map(|&layout| oem_vk_in_layout(ch, layout))
}

fn parse_oem_key(key: &str) -> Option<u32> {
    if key == "PLUS" {
        return oem_virtual_key('+');
    }
    let mut chars = key.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    oem_virtual_key(ch)
}

fn parse(binding: &str) -> Result<(HOT_KEY_MODIFIERS, u32)> {
    let mut parts: Vec<_> = binding
        .split('+')
        .map(|part| part.trim().to_ascii_uppercase())
        .collect();
    let key = parts.pop().unwrap_or_default();
    let mut flags = HOT_KEY_MODIFIERS(0);
    for modifier in parts {
        flags |= match modifier.as_str() {
            "CTRL" => MOD_CONTROL,
            "ALT" => MOD_ALT,
            "SHIFT" => MOD_SHIFT,
            "WIN" => MOD_WIN,
            _ => return Err(format!("Unknown hotkey modifier {modifier}").into()),
        };
    }
    let named = match key.as_str() {
        "PRINTSCREEN" | "PRTSC" | "PRTSCN" => VK_SNAPSHOT,
        "SPACE" => VK_SPACE,
        "TAB" => VK_TAB,
        "ENTER" => VK_RETURN,
        "BACKSPACE" => VK_BACK,
        "INSERT" => VK_INSERT,
        "DELETE" => VK_DELETE,
        "HOME" => VK_HOME,
        "END" => VK_END,
        "PAGEUP" => VK_PRIOR,
        "PAGEDOWN" => VK_NEXT,
        "LEFT" => VK_LEFT,
        "UP" => VK_UP,
        "RIGHT" => VK_RIGHT,
        "DOWN" => VK_DOWN,
        _ => VIRTUAL_KEY(0),
    };
    let vk = if named.0 != 0 {
        u32::from(named.0)
    } else if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() {
        u32::from(key.as_bytes()[0])
    } else if let Some(number) = key
        .strip_prefix('F')
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|n| (1..=24).contains(n))
    {
        VK_F1.0 as u32 + number - 1
    } else if let Some(vk) = parse_oem_key(&key) {
        vk
    } else {
        return Err(format!("Windows shortcut {binding} is unsupported").into());
    };
    Ok((flags, vk))
}

pub fn copy_file(path: &Path) -> Result<()> {
    let mut bytes = Vec::new();
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        fWide: true.into(),
        ..Default::default()
    };
    unsafe {
        bytes.extend_from_slice(std::slice::from_raw_parts(
            (&raw const header).cast::<u8>(),
            size_of::<DROPFILES>(),
        ));
    }
    for unit in path.as_os_str().encode_wide().chain([0, 0]) {
        bytes.extend(unit.to_le_bytes());
    }
    clipboard(&[(CF_HDROP.0.into(), &bytes)])
}

pub fn copy_image(image: &RgbaImage) -> Result<()> {
    use image::ImageEncoder;
    let png_format = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    let mut png = Vec::new();
    let dib = clipboard_bitmap(image);
    if png_format != 0
        && image::codecs::png::PngEncoder::new_with_quality(
            &mut png,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::NoFilter,
        )
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgba8,
        )
        .is_ok()
    {
        clipboard(&[(png_format, &png), (CF_DIB.0.into(), &dib)])
    } else {
        clipboard(&[(CF_DIB.0.into(), &dib)])
    }
}

fn clipboard_bitmap(image: &RgbaImage) -> Vec<u8> {
    let row = (image.width() as usize * 3 + 3) & !3;
    let mut data = Vec::with_capacity(40 + row * image.height() as usize);
    data.extend(40u32.to_le_bytes());
    data.extend((image.width() as i32).to_le_bytes());
    data.extend((image.height() as i32).to_le_bytes());
    data.extend(1u16.to_le_bytes());
    data.extend(24u16.to_le_bytes());
    data.extend([0; 24]);
    // Bottom-up BGR has no alpha byte for paste targets to misinterpret as transparent.
    for pixels in image
        .as_raw()
        .chunks_exact(image.width() as usize * 4)
        .rev()
    {
        for rgba in pixels.as_chunks::<4>().0 {
            data.extend([rgba[2], rgba[1], rgba[0]]);
        }
        data.resize(data.len() + row - image.width() as usize * 3, 0);
    }
    data
}

pub fn copy_text(text: &str) -> Result<()> {
    let bytes: Vec<_> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    clipboard(&[(CF_UNICODETEXT.0.into(), &bytes)])
}

fn clipboard(formats: &[(u32, &[u8])]) -> Result<()> {
    unsafe {
        let owner = CreateWindowExW(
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
        )?;
        let result = (|| -> Result<()> {
            for attempt in 0..=6 {
                match OpenClipboard(Some(owner)) {
                    Ok(()) => break,
                    Err(_) if attempt < 6 => {
                        std::thread::sleep(std::time::Duration::from_millis(15))
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            let result = (|| -> Result<()> {
                EmptyClipboard()?;
                let mut last_error = None;
                let mut copied = false;
                for &(format, bytes) in formats {
                    match set_clipboard_format(format, bytes) {
                        Ok(()) => copied = true,
                        Err(error) => last_error = Some(error),
                    }
                }
                if copied {
                    Ok(())
                } else {
                    Err(last_error.unwrap_or_else(|| "Clipboard is empty".into()))
                }
            })();
            let _ = CloseClipboard();
            result
        })();
        let _ = DestroyWindow(owner);
        result
    }
}

fn set_clipboard_format(format: u32, bytes: &[u8]) -> Result<()> {
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let result = (|| -> Result<()> {
            let pointer = GlobalLock(memory);
            if pointer.is_null() {
                return Err(windows::core::Error::from_thread().into());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(memory);
            SetClipboardData(format, Some(HANDLE(memory.0)))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = GlobalFree(Some(memory));
        }
        result
    }
}

const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const STARTUP_NAME: windows::core::PCWSTR = w!("Nexory Clipping");

pub fn startup_enabled() -> Result<bool> {
    for name in [STARTUP_NAME, w!("Nexory")] {
        let mut bytes = 0;
        // Only query the value size. A nonempty UTF-16 string has more than the terminator.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                name,
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut bytes),
            )
        };
        if status != ERROR_FILE_NOT_FOUND {
            status.ok()?;
            if bytes > 2 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub fn set_startup(enabled: bool) -> Result<()> {
    let key = RUN_KEY;
    let name = STARTUP_NAME;
    unsafe {
        if enabled {
            let mut command = OsString::from("\"");
            command.push(std::env::current_exe()?.as_os_str());
            command.push("\" --tray");
            let data: Vec<_> = command.encode_wide().chain([0]).collect();
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key,
                name,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as u32,
            )
            .ok()?;
        } else {
            let result = RegDeleteKeyValueW(HKEY_CURRENT_USER, key, name);
            if result != ERROR_FILE_NOT_FOUND {
                result.ok()?;
            }
        }
        let legacy = RegDeleteKeyValueW(HKEY_CURRENT_USER, key, w!("Nexory"));
        if legacy != ERROR_FILE_NOT_FOUND {
            legacy.ok()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_available_hotkeys_when_windows_rejects_one() {
        let config = crate::Config {
            hotkeys: [
                "Ctrl+Alt+Shift+F21",
                "Ctrl+Alt+Shift+F22",
                "Ctrl+Alt+Shift+F23",
                "Ctrl+Alt+Shift+F24",
            ]
            .map(str::to_owned),
            ..Default::default()
        };
        let (_, key) = parse(&config.hotkeys[0]).unwrap();
        unsafe {
            RegisterHotKey(None, 1, MOD_CONTROL | MOD_ALT | MOD_SHIFT, key).unwrap();
        }
        let unavailable =
            Hotkeys::start(&config, false, |_| {}).map(|partial| partial.unavailable.clone());
        let strict = Hotkeys::start(&config, true, |_| {});
        unsafe {
            UnregisterHotKey(None, 1).unwrap();
        }
        let unavailable = unavailable.unwrap();
        assert_eq!(unavailable.len(), 1);
        assert!(unavailable[0].starts_with(&config.hotkeys[0]));
        assert!(strict.is_err());
    }

    #[test]
    fn parses_print_screen_and_navigation_keys() {
        assert_eq!(
            parse("PrintScreen").unwrap(),
            (HOT_KEY_MODIFIERS(0), u32::from(VK_SNAPSHOT.0))
        );
        assert_eq!(
            parse("Ctrl+PrtSc").unwrap(),
            (MOD_CONTROL, u32::from(VK_SNAPSHOT.0))
        );
        assert_eq!(
            parse("Shift+Left").unwrap(),
            (MOD_SHIFT, u32::from(VK_LEFT.0))
        );
        assert_eq!(
            parse("F12").unwrap(),
            (HOT_KEY_MODIFIERS(0), u32::from(VK_F12.0))
        );
        assert_eq!(
            parse("Ctrl+F12").unwrap(),
            (MOD_CONTROL, u32::from(VK_F12.0))
        );
    }

    #[test]
    fn parses_and_registers_layout_oem_and_dead_keys() {
        let layout = unsafe { GetKeyboardLayout(0) };
        if let Some(ch) = oem_char_for_vk(VK_OEM_1, layout) {
            let label = if ch == '+' {
                "Plus".to_owned()
            } else {
                ch.to_string()
            };
            assert!(is_current_layout_oem_key(ch));
            assert_eq!(
                parse(&label).unwrap(),
                (HOT_KEY_MODIFIERS(0), u32::from(VK_OEM_1.0))
            );
            assert_eq!(
                parse(&format!("Ctrl+{label}")).unwrap(),
                (MOD_CONTROL, u32::from(VK_OEM_1.0))
            );
            let config = crate::Config {
                hotkeys: [
                    format!("Ctrl+Alt+Shift+{label}"),
                    String::new(),
                    String::new(),
                    String::new(),
                ],
                screenshots_enabled: false,
                snipping_enabled: false,
                recording_enabled: false,
                ..Default::default()
            };
            let hotkeys = Hotkeys::start(&config, true, |_| {}).unwrap();
            assert!(hotkeys.unavailable.is_empty());
        }
        if is_current_layout_oem_key('+') {
            assert_eq!(
                parse("Plus").unwrap(),
                (HOT_KEY_MODIFIERS(0), u32::from(VK_OEM_PLUS.0))
            );
            assert_eq!(
                parse("Ctrl+Plus").unwrap(),
                (MOD_CONTROL, u32::from(VK_OEM_PLUS.0))
            );
        }
        if is_current_layout_oem_key('å') {
            assert_eq!(parse("å").unwrap(), parse("Å").unwrap());
        }
        assert!(parse("!").is_err());
        assert!(parse("Ctrl+!").is_err());
    }

    #[test]
    fn clipboard_dib_uses_padded_bottom_up_rows_without_alpha() {
        let image = RgbaImage::from_raw(1, 2, vec![255, 1, 0, 0, 2, 0, 255, 255]).unwrap();
        let dib = clipboard_bitmap(&image);
        assert_eq!(u32::from_le_bytes(dib[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 24);
        assert_eq!(&dib[40..], &[255, 0, 2, 0, 0, 1, 255, 0]);
    }
}
