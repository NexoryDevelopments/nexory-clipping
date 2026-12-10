//! The notification-area icon. A dedicated thread owns a hidden window, the `Shell_NotifyIconW`
//! icon and its message loop, so the tray keeps working while no GPUI window is open.

use std::cell::RefCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;

use nexory_core::Result;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, HICON,
    LR_DEFAULTCOLOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE, WM_APP,
    WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    WS_OVERLAPPED,
};
use windows::core::{HSTRING, w};

const ICON: &[u8] = include_bytes!("../../../assets/icons/icon.ico");
const TRAY_ID: u32 = 1;
const WM_TRAY: u32 = WM_APP + 1;
const DEFAULT_TIP: &str = "Nexory Clipping";

/// What a tray click asks the application to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    OpenLibrary,
    /// An [`nexory_service::AppService::on_tray_action`] id.
    Action(&'static str),
    Quit,
}

/// The context menu, in display order.
const MENU: [(&str, TrayCommand); 9] = [
    ("Open library", TrayCommand::OpenLibrary),
    ("Save replay clip", TrayCommand::Action("clip")),
    ("Screenshot", TrayCommand::Action("screenshot")),
    ("Snip", TrayCommand::Action("snip")),
    ("Start / stop recording", TrayCommand::Action("record")),
    (
        "Retry elevated hotkeys",
        TrayCommand::Action("retry-hotkeys"),
    ),
    ("Always capture last app", TrayCommand::Action("allow-game")),
    ("Ignore last app", TrayCommand::Action("ignore-game")),
    ("Quit Nexory Clipping", TrayCommand::Quit),
];

type Handler = Box<dyn Fn(TrayCommand)>;

thread_local! {
    static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
    static TRAY_ICON: RefCell<Option<HICON>> = const { RefCell::new(None) };
}

/// Explorer broadcasts this after it restarts; the icon must be added again.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// The running tray icon. Dropping it removes the icon and stops its thread.
pub struct TrayHandle {
    hwnd: usize,
    last_tip: Mutex<String>,
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    /// Shows the icon. `handler` runs on the tray thread for every click and menu choice.
    pub fn start(handler: impl Fn(TrayCommand) + Send + 'static) -> Result<Self> {
        let (ready, started) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("nexory-tray".into())
            .spawn(move || {
                let hwnd = match create_window() {
                    Ok(hwnd) => hwnd,
                    Err(error) => {
                        let _ = ready.send(Err(error.to_string()));
                        return;
                    }
                };
                HANDLER.with(|slot| *slot.borrow_mut() = Some(Box::new(handler)));
                match load_icon() {
                    Ok(icon) => TRAY_ICON.with(|slot| *slot.borrow_mut() = Some(icon)),
                    Err(error) => eprintln!("Tray icon: {error}"),
                }
                // Explorer may not be running yet at sign-in; `TaskbarCreated` retries.
                if !add_icon(hwnd) {
                    eprintln!("Tray icon: the notification area is unavailable");
                }
                let _ = ready.send(Ok(hwnd.0 as usize));
                let mut message = MSG::default();
                // SAFETY: a standard message loop for windows owned by this thread.
                unsafe {
                    while GetMessageW(&mut message, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                    if let Ok(instance) = GetModuleHandleW(None) {
                        let _ = UnregisterClassW(w!("NexoryTray"), Some(instance.into()));
                    }
                }
            })?;
        let hwnd = started.recv().map_err(|_| "The tray thread exited")??;
        Ok(Self {
            hwnd,
            last_tip: Mutex::new(DEFAULT_TIP.to_owned()),
            thread: Some(thread),
        })
    }

    /// Replaces the hover text, truncated to the 127 characters Windows shows.
    pub fn set_tooltip(&self, message: &str) {
        {
            let mut last = self
                .last_tip
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *last == message {
                return;
            }
            last.clear();
            last.push_str(message);
        }
        let mut data = notify_data(self.window());
        data.uFlags = NIF_TIP;
        write_tip(&mut data.szTip, message);
        // SAFETY: `data` is a fully initialized NOTIFYICONDATAW for this process's icon.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    fn window(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        // SAFETY: posting to a window handle is safe even if it was already destroyed.
        unsafe {
            let _ = PostMessageW(Some(self.window()), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn create_window() -> Result<HWND> {
    // SAFETY: registers this module's window class and creates a hidden window on this thread.
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = w!("NexoryTray");
        if RegisterClassW(&WNDCLASSW {
            hInstance: instance,
            lpszClassName: class,
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        }) == 0
        {
            return Err(windows::core::Error::from_thread().into());
        }
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(w!("TaskbarCreated")),
            Ordering::Relaxed,
        );
        // A real (hidden) top-level window: message-only windows cannot own a popup menu.
        Ok(CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Nexory Clipping tray"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?)
    }
}

fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        ..Default::default()
    }
}

fn add_icon(hwnd: HWND) -> bool {
    let mut data = notify_data(hwnd);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = TRAY_ICON.with(|slot| slot.borrow().unwrap_or_default());
    write_tip(&mut data.szTip, DEFAULT_TIP);
    // SAFETY: `data` is a fully initialized NOTIFYICONDATAW.
    unsafe { Shell_NotifyIconW(NIM_ADD, &data).as_bool() }
}

fn load_icon() -> Result<HICON> {
    // SAFETY: GetSystemMetrics has no preconditions.
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
    let (offset, len) = pick_icon(ICON, size as u32).ok_or("The tray icon file is invalid")?;
    // SAFETY: the slice is one image from the bundled .ico, bounds-checked by `pick_icon`.
    let icon = unsafe {
        CreateIconFromResourceEx(
            &ICON[offset..offset + len],
            true,
            0x0003_0000,
            size,
            size,
            LR_DEFAULTCOLOR,
        )?
    };
    Ok(icon)
}

/// The offset and length of the .ico image closest to `size`, preferring larger images.
fn pick_icon(ico: &[u8], size: u32) -> Option<(usize, usize)> {
    let read_u32 = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().unwrap_or_default());
    if ico.get(0..4)? != [0, 0, 1, 0] {
        return None;
    }
    let count = u16::from_le_bytes(ico.get(4..6)?.try_into().ok()?) as usize;
    (0..count)
        .filter_map(|index| {
            let entry = ico.get(6 + index * 16..22 + index * 16)?;
            let width = if entry[0] == 0 { 256 } else { entry[0] as u32 };
            let len = read_u32(&entry[8..12]) as usize;
            let offset = read_u32(&entry[12..16]) as usize;
            (len > 0 && offset.checked_add(len)? <= ico.len()).then_some((width, offset, len))
        })
        .min_by_key(|&(width, ..)| (width < size, width.abs_diff(size)))
        .map(|(_, offset, len)| (offset, len))
}

/// Writes `text` as a NUL-terminated UTF-16 tip without splitting a surrogate pair.
fn write_tip(tip: &mut [u16; 128], text: &str) {
    tip.fill(0);
    let max_units = tip.len() - 1;
    let mut len = 0usize;
    for unit in text.encode_utf16().take(max_units) {
        tip[len] = unit;
        len += 1;
    }
    if len > 0 && (0xD800..0xDC00).contains(&tip[len - 1]) {
        tip[len - 1] = 0;
    }
}

fn run(command: TrayCommand) {
    HANDLER.with(|slot| {
        if let Some(handler) = slot.borrow().as_ref() {
            handler(command);
        }
    });
}

fn show_menu(hwnd: HWND) -> Result<()> {
    // SAFETY: the menu is created, tracked and destroyed on this thread, owned by `hwnd`.
    unsafe {
        let menu = CreatePopupMenu()?;
        for (index, (label, _)) in MENU.iter().enumerate() {
            AppendMenuW(menu, MF_STRING, index + 1, &HSTRING::from(*label))?;
        }
        let mut point = POINT::default();
        GetCursorPos(&mut point)?;
        // Without this the menu does not close when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            point.x,
            point.y,
            None,
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some((_, command)) = (chosen.0 as usize)
            .checked_sub(1)
            .and_then(|index| MENU.get(index))
        {
            run(*command);
        }
    }
    Ok(())
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TRAY => {
            match lparam.0 as u32 {
                WM_LBUTTONUP => run(TrayCommand::OpenLibrary),
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    if let Err(error) = show_menu(hwnd) {
                        eprintln!("Tray menu: {error}");
                    }
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            // SAFETY: removes this window's icon, frees the icon handle and ends the loop.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &notify_data(hwnd));
                if let Some(icon) = TRAY_ICON.with(|slot| slot.borrow_mut().take()) {
                    let _ = DestroyIcon(icon);
                }
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        message if message != 0 && message == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            add_icon(hwnd);
        }
        _ => {}
    }
    // SAFETY: default handling for a window this thread owns.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_lists_every_tray_action_in_order() {
        let ids: Vec<_> = MENU
            .iter()
            .map(|(_, command)| match command {
                TrayCommand::OpenLibrary => "library",
                TrayCommand::Action(id) => id,
                TrayCommand::Quit => "quit",
            })
            .collect();
        assert_eq!(
            ids,
            [
                "library",
                "clip",
                "screenshot",
                "snip",
                "record",
                "retry-hotkeys",
                "allow-game",
                "ignore-game",
                "quit"
            ]
        );
    }

    #[test]
    fn the_bundled_icon_has_a_small_image() {
        let (offset, len) = pick_icon(ICON, 16).unwrap();
        assert!(offset + len <= ICON.len());
        assert!(pick_icon(b"not an icon", 16).is_none());
        let mut truncated = ICON[..22].to_vec();
        truncated[4] = 1;
        assert!(pick_icon(&truncated, 16).is_none());
    }

    #[test]
    fn tooltips_are_truncated_on_character_boundaries() {
        let mut tip = [1u16; 128];
        write_tip(&mut tip, "Nexory");
        assert_eq!(String::from_utf16_lossy(&tip[..6]), "Nexory");
        assert_eq!(tip[6], 0);
        let long = format!("{}😀", "a".repeat(126));
        write_tip(&mut tip, &long);
        assert_eq!(tip[125], u16::from(b'a'));
        assert_eq!(tip[126], 0, "a split surrogate pair is dropped");
        assert_eq!(tip[127], 0);
    }

    #[test]
    fn the_tray_starts_and_stops() {
        let tray = TrayHandle::start(|_| {}).unwrap();
        tray.set_tooltip("Nexory Clipping · test");
        drop(tray);
    }
}
