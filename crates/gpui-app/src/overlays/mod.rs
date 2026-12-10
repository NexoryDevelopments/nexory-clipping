//! Native overlay windows the service asks for: the snip overlay and the monitor picker.

pub mod monitor_picker;
pub mod snip;

use std::ffi::c_void;
use std::mem::size_of;

use gpui_kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY,
    DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
    DwmSetWindowAttribute,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, HWND_TOPMOST, SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowLongW, SetWindowPos, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_POPUP,
};

/// The window's Win32 handle.
fn hwnd_of(window: &Window) -> Option<isize> {
    // `Window` also has an inherent `window_handle` returning GPUI's own handle.
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

/// Converts a hidden overlay window into a true borderless `WS_POPUP` with DWM frame/animations
/// disabled, moves it to the exact physical-pixel virtual-desktop rectangle, and reveals it
/// topmost in place so the frozen desktop stays pixel-locked to the live screen.
///
/// Call it outside any GPUI update: the move resizes the window synchronously, and GPUI can only
/// apply that resize while the app is not borrowed.
fn place_window(hwnd: isize, left: i32, top: i32, width: u32, height: u32) {
    let hwnd = HWND(hwnd as *mut _);
    let (width, height) = (width as i32, height as i32);
    let disable_transitions: i32 = 1;
    let disable_nc_rendering: DWMNCRENDERINGPOLICY = DWMNCRP_DISABLED;
    let sharp_corners: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND;
    let popup_style = (WS_POPUP | WS_CLIPSIBLINGS | WS_CLIPCHILDREN).0 as i32;
    // SAFETY: `hwnd` belongs to a window this process just created, and every attribute pointer
    // references a live stack value matching its byte size.
    unsafe {
        // GPUI creates `WindowKind::PopUp` with `dwStyle = 0` (`WS_OVERLAPPED`), whose default
        // `WM_NCCALCSIZE` insets left/right/bottom by ~8px and shifts the frozen desktop image up
        // and to the right. Switching to `WS_POPUP` eliminates all non-client insets so the client
        // area covers `(left, top, width, height)` 1:1.
        let _ = SetWindowLongW(hwnd, GWL_STYLE, popup_style);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            (&raw const disable_nc_rendering).cast::<c_void>(),
            size_of::<DWMNCRENDERINGPOLICY>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            (&raw const disable_transitions).cast::<c_void>(),
            size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const sharp_corners).cast::<c_void>(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        // Apply the new borderless frame and position completely while hidden so a cross-DPI move
        // onto another monitor finishes resizing before a single frame ever reaches the screen.
        for _ in 0..2 {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                left,
                top,
                width,
                height,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_HIDEWINDOW,
            );
        }
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            left,
            top,
            width,
            height,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
    }
}
