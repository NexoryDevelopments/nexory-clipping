use std::cell::RefCell;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use image::DynamicImage;
use nexory_core::Result;
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
    SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_SYSTEM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_OVERWRITEPROMPT, FOS_PICKFOLDERS, FileOpenDialog,
    FileSaveDialog, IFileDialog, ILCreateFromPathW, ILFree, IShellItem,
    SHCreateItemFromParsingName, SHOpenFolderAndSelectItems, SIGDN_FILESYSPATH, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HRESULT, HSTRING, PCWSTR, w};

const CLASS: PCWSTR = w!("NexoryNativeWindow");
const OPEN_LIBRARY: u32 = WM_APP + 1;
const SLIDE_MS: i32 = 160;
const FADE_OUT_MS: i32 = 2160;
const EXPIRE_MS: i32 = 2400;
const TOAST_STYLE: WINDOW_EX_STYLE =
    WINDOW_EX_STYLE(WS_EX_LAYERED.0 | WS_EX_TOPMOST.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0);

pub struct StaComGuard(bool);

impl StaComGuard {
    pub fn init() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            Err(windows::core::Error::from(hr).into())
        }
    }
}

impl Drop for StaComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn https_url(value: &str) -> Result<url::Url> {
    let url = url::Url::parse(value).map_err(|_| "Invalid link")?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Only HTTPS links without credentials can be opened".into());
    }
    Ok(url)
}

/// Opens a validated HTTPS link in the default browser without spawning a shell process.
pub fn open_https_url(value: &str) -> Result<()> {
    let url = https_url(value)?;
    let _com = StaComGuard::init()?;
    // SAFETY: The URL string outlives the call; COM is initialized on this thread.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(url.as_str()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if (result.0 as isize) <= 32 {
        return Err(format!(
            "Windows could not open the link (code {})",
            result.0 as isize
        )
        .into());
    }
    Ok(())
}

struct ItemIdList(*mut windows::Win32::UI::Shell::Common::ITEMIDLIST);

impl Drop for ItemIdList {
    fn drop(&mut self) {
        // SAFETY: The PIDL came from ILCreateFromPathW and is freed once.
        unsafe { ILFree(Some(self.0)) };
    }
}

/// Opens Explorer with `path` selected, without passing the path through a command line.
pub fn reveal_in_explorer(path: &Path) -> Result<()> {
    let _com = StaComGuard::init()?;
    // SAFETY: The path string outlives the call.
    let pidl = unsafe { ILCreateFromPathW(&HSTRING::from(path.as_os_str())) };
    if pidl.is_null() {
        return Err("Could not find the file to show in Explorer".into());
    }
    let pidl = ItemIdList(pidl);
    // SAFETY: The absolute PIDL stays alive for the call; no child items are passed.
    unsafe { SHOpenFolderAndSelectItems(pidl.0, None, 0)? };
    Ok(())
}

pub fn choose_path(owner: usize, initial: &Path, folder: bool) -> Result<Option<PathBuf>> {
    let _com = StaComGuard::init()?;
    unsafe {
        let class = if folder {
            &FileOpenDialog
        } else {
            &FileSaveDialog
        };
        let dialog: IFileDialog = CoCreateInstance(class, None, CLSCTX_INPROC_SERVER)?;
        let options = if folder {
            FOS_PICKFOLDERS
        } else {
            FOS_OVERWRITEPROMPT
        };
        dialog
            .SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | options)?;
        dialog.SetTitle(if folder {
            w!("Choose output folder")
        } else {
            w!("Download clip")
        })?;
        let directory = if folder {
            Some(initial)
        } else {
            initial.parent()
        };
        if let Some(directory) = directory
            && let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(
                &HSTRING::from(directory.as_os_str()),
                None,
            )
        {
            let _ = dialog.SetFolder(&item);
        }
        if !folder {
            dialog.SetFileName(&HSTRING::from(initial.file_name().unwrap_or_default()))?;
            dialog.SetDefaultExtension(w!("mp4"))?;
        }
        match dialog.Show(Some(HWND(owner as *mut _))) {
            Ok(()) => {}
            Err(error) if error.code() == HRESULT::from_win32(1223) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let result = PathBuf::from(std::ffi::OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(result))
    }
}

type Relay = (HWND, Box<dyn Fn()>);

thread_local! {
    static RELAY: RefCell<Option<Relay>> = const { RefCell::new(None) };
    static TOAST: RefCell<Option<Toast>> = const { RefCell::new(None) };
}

pub fn setup(open: impl Fn() + 'static) -> Result<()> {
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        if RegisterClassW(&WNDCLASSW {
            hInstance: instance,
            lpszClassName: CLASS,
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        }) == 0
        {
            return Err(windows::core::Error::from_thread().into());
        }
        let relay = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("Nexory relay"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )?;
        RELAY.with(|slot| *slot.borrow_mut() = Some((relay, Box::new(open))));
    }
    Ok(())
}

pub fn reopen() -> Result<()> {
    // A shortcut can be clicked while the first process is still initializing its UI shell.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        unsafe {
            if let Ok(relay) = FindWindowExW(Some(HWND_MESSAGE), None, CLASS, w!("Nexory relay")) {
                let mut pid = 0;
                GetWindowThreadProcessId(relay, Some(&mut pid));
                let _ = AllowSetForegroundWindow(pid);
                PostMessageW(Some(relay), OPEN_LIBRARY, WPARAM(0), LPARAM(0))?;
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err("Nexory is running but its shortcut relay is unavailable".into());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

pub fn shutdown() {
    TOAST.with(|slot| drop(slot.borrow_mut().take()));
    RELAY.with(|slot| {
        if let Some((hwnd, _)) = slot.borrow_mut().take() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    });
}

pub fn notify(
    title: &str,
    detail: &str,
    preview: Option<&DynamicImage>,
    open: Option<Box<dyn FnOnce()>>,
) -> Result<()> {
    let mut toast = Toast::new(title, detail, preview)?;
    if open.is_none() {
        unsafe {
            SetWindowLongW(
                toast.hwnd,
                GWL_EXSTYLE,
                (TOAST_STYLE.0 | WS_EX_TRANSPARENT.0) as i32,
            );
        }
    }
    toast.open = open;
    toast.draw()?;
    unsafe {
        let _ = ShowWindow(toast.hwnd, SW_SHOWNOACTIVATE);
        if SetTimer(Some(toast.hwnd), 1, 16, None) == 0 {
            return Err(windows::core::Error::from_thread().into());
        }
    }
    TOAST.with(|slot| *slot.borrow_mut() = Some(toast));
    Ok(())
}

pub fn play_chime() {
    // WinMM reads this static buffer after the asynchronous call returns.
    let chime = include_bytes!("../../../assets/sounds/notification.wav");
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(chime.as_ptr().cast()),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT | SND_SYSTEM,
        );
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        OPEN_LIBRARY => RELAY.with(|slot| {
            if let Some((relay, open)) = slot.borrow().as_ref()
                && *relay == hwnd
            {
                open();
            }
            LRESULT(0)
        }),
        WM_TIMER => TOAST.with(|slot| {
            let mut toast = slot.borrow_mut();
            if let Some(current) = toast.as_ref()
                && current.hwnd == hwnd
            {
                let ms = current.started.elapsed().as_millis() as i32;
                if ms >= EXPIRE_MS || current.draw().is_err() {
                    toast.take();
                } else {
                    let next = if (SLIDE_MS..FADE_OUT_MS).contains(&ms) {
                        FADE_OUT_MS - ms
                    } else {
                        16
                    };
                    if unsafe { SetTimer(Some(hwnd), 1, next as u32, None) } == 0 {
                        toast.take();
                    }
                }
            }
            LRESULT(0)
        }),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            if TOAST.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|toast| toast.hwnd == hwnd && toast.open.is_some())
            }) && let Ok(cursor) = unsafe { LoadCursorW(None, IDC_HAND) }
            {
                unsafe {
                    SetCursor(Some(cursor));
                }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_LBUTTONUP => {
            let toast = TOAST.with(|slot| {
                let mut slot = slot.borrow_mut();
                if slot
                    .as_ref()
                    .is_some_and(|toast| toast.hwnd == hwnd && toast.open.is_some())
                {
                    slot.take()
                } else {
                    None
                }
            });
            if let Some(mut toast) = toast {
                let open = toast.open.take();
                drop(toast);
                if let Some(open) = open {
                    open();
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

struct Toast {
    open: Option<Box<dyn FnOnce()>>,
    hwnd: HWND,
    surface: Surface,
    origin: POINT,
    size: SIZE,
    slide: i32,
    started: Instant,
}

impl Toast {
    fn new(title: &str, detail: &str, preview: Option<&DynamicImage>) -> Result<Self> {
        unsafe {
            let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(monitor, &mut info).ok()?;
            // Monitor work areas and the layer position use physical pixels in PMv2.
            let dpi = GetDpiForSystem().max(96) as i32;
            let scale = |value| (value * dpi + 48) / 96;
            let size = SIZE {
                cx: scale(352),
                cy: scale(76),
            };
            let origin = POINT {
                x: info.rcWork.right - size.cx - scale(18),
                y: info.rcWork.bottom - size.cy - scale(18),
            };
            let surface = Surface::new(size)?;
            let rect = |left, top, right, bottom| RECT {
                left: scale(left),
                top: scale(top),
                right: scale(right),
                bottom: scale(bottom),
            };
            let dc = surface.dc;
            fill(dc, rect(0, 0, 352, 76), 0x292926);
            fill(
                dc,
                RECT {
                    left: 1,
                    top: 1,
                    right: size.cx - 1,
                    bottom: size.cy - 1,
                },
                0x141111,
            );
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            if let Ok(icon) = LoadImageW(
                Some(instance),
                PCWSTR(32512 as *const u16),
                IMAGE_ICON,
                scale(32),
                scale(32),
                LR_DEFAULTCOLOR,
            ) {
                let icon = HICON(icon.0);
                let _ = DrawIconEx(
                    dc,
                    scale(13),
                    scale(22),
                    icon,
                    scale(32),
                    scale(32),
                    0,
                    None,
                    DI_NORMAL,
                );
                let _ = DestroyIcon(icon);
            }
            let right = if preview.is_some() { 238 } else { 339 };
            text(dc, title, rect(56, 17, right, 37), scale(15), 600, 0xf2f2f2);
            text(
                dc,
                detail,
                rect(56, 40, right, 59),
                scale(12),
                400,
                0xb0aaa8,
            );
            if let Some(preview) = preview {
                draw_preview(dc, preview, rect(247, 11, 341, 65));
            }
            let hwnd = CreateWindowExW(
                TOAST_STYLE,
                CLASS,
                w!("Nexory notification"),
                WS_POPUP,
                origin.x,
                origin.y,
                size.cx,
                size.cy,
                None,
                None,
                Some(instance),
                None,
            )?;
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            Ok(Self {
                open: None,
                hwnd,
                surface,
                origin,
                size,
                slide: scale(16),
                started: Instant::now(),
            })
        }
    }

    fn draw(&self) -> Result<()> {
        let ms = self.started.elapsed().as_millis() as i32;
        let slide = (SLIDE_MS - ms).clamp(0, SLIDE_MS);
        let alpha = (ms * 255 / SLIDE_MS)
            .min((EXPIRE_MS - ms) * 255 / (EXPIRE_MS - FADE_OUT_MS))
            .clamp(0, 255);
        let position = POINT {
            x: self.origin.x,
            y: self.origin.y + self.slide * slide * slide / (SLIDE_MS * SLIDE_MS),
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: alpha as u8,
            ..Default::default()
        };
        unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&position),
                Some(&self.size),
                Some(self.surface.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )?;
        }
        Ok(())
    }
}

impl Drop for Toast {
    fn drop(&mut self) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), 1);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
}

impl Surface {
    fn new(size: SIZE) -> Result<Self> {
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err("Could not get screen device context".into());
            }
            let dc = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, size.cx, size.cy);
            ReleaseDC(None, screen);
            let previous = if dc.is_invalid() || bitmap.is_invalid() {
                HGDIOBJ::default()
            } else {
                SelectObject(dc, bitmap.into())
            };
            let surface = Self {
                dc,
                bitmap,
                previous,
            };
            if previous.is_invalid() {
                return Err("Could not allocate notification bitmap".into());
            }
            Ok(surface)
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.dc, self.previous);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
            if !self.dc.is_invalid() {
                let _ = DeleteDC(self.dc);
            }
        }
    }
}

fn fill(dc: HDC, rect: RECT, color: u32) {
    unsafe {
        SetDCBrushColor(dc, COLORREF(color));
        FillRect(dc, &rect, HBRUSH(GetStockObject(DC_BRUSH).0));
    }
}

fn text(dc: HDC, label: &str, mut rect: RECT, height: i32, weight: i32, color: u32) {
    let mut wide: Vec<_> = label.encode_utf16().collect();
    unsafe {
        let font = CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Segoe UI"),
        );
        let previous = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(color));
        DrawTextW(
            dc,
            &mut wide,
            &mut rect,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(dc, previous);
        let _ = DeleteObject(font.into());
    }
}

fn draw_preview(dc: HDC, preview: &DynamicImage, bounds: RECT) {
    let max_width = bounds.right - bounds.left;
    let max_height = bounds.bottom - bounds.top;
    let mut preview = preview
        .thumbnail(max_width as u32, max_height as u32)
        .to_rgba8();
    let (width, height) = (preview.width() as i32, preview.height() as i32);
    for pixel in preview.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        StretchDIBits(
            dc,
            bounds.left + (max_width - width) / 2,
            bounds.top + (max_height - height) / 2,
            width,
            height,
            0,
            0,
            width,
            height,
            Some(preview.as_ptr().cast()),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sta_com_guard_handles_fresh_sta_and_mta_threads() {
        let sta = std::thread::spawn(|| {
            let guard = StaComGuard::init().unwrap();
            assert!(guard.0);
        });
        sta.join().unwrap();

        let mta = std::thread::spawn(|| {
            use windows::Win32::System::Com::COINIT_MULTITHREADED;
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            assert!(hr == S_OK || hr == S_FALSE);
            {
                let guard = StaComGuard::init().unwrap();
                assert!(!guard.0);
            }
            unsafe { CoUninitialize() };
        });
        mta.join().unwrap();
    }

    #[test]
    fn shell_links_must_be_plain_https() {
        assert!(https_url("https://docs.fivemanage.com/").is_ok());
        for bad in [
            "http://example.com/",
            "file:///C:/Windows/System32/cmd.exe",
            "ms-settings:privacy",
            "https://user:pass@example.com/",
            r"C:\Windows\System32\calc.exe",
            "\"https://example.com\" /select,C:\\",
        ] {
            assert!(open_https_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn reveal_in_explorer_rejects_missing_files() {
        let missing = std::env::temp_dir()
            .join("nexory-missing-dir-7f3a")
            .join("clip.mp4");
        assert!(reveal_in_explorer(&missing).is_err());
    }
}
