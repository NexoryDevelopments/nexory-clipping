//! The snip overlay: a frameless, topmost window over the frozen desktop where a drag or the
//! arrow keys select the region to save.

use std::sync::Arc;

use gpui_kit::component::{ActiveTheme as _, StyledExt as _, h_flex};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, FocusHandle, Global,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement as _, Pixels, Point, Render,
    RenderImage, Styled as _, StyledImage as _, Window, WindowBounds, WindowKind, WindowOptions,
    black, div, img, point, prelude::FluentBuilder as _, px, size,
};
use nexory_service::AppService;
use nexory_ui_shared::t;
use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::core::BOOL;

use super::{hwnd_of, place_window};

/// A rectangle in frozen-desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Region {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

impl Region {
    fn contains(&self, (x, y): (i64, i64)) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

/// Moves a keyboard selection by `(dx, dy)`, or resizes it with `resize`. With no selection it
/// starts a 320 × 180 region centered on `cursor`. The result stays inside the `width` ×
/// `height` desktop.
fn move_snip(
    selection: Option<Region>,
    (width, height): (i64, i64),
    cursor: (f64, f64),
    (dx, dy): (i64, i64),
    resize: bool,
) -> Region {
    let start_width = width.min(320);
    let start_height = height.min(180);
    // `floor(v + 0.5)` rounds halves up.
    let centered = |at: f64, span: i64| (at - span as f64 / 2. + 0.5).floor() as i64;
    let region = selection.unwrap_or(Region {
        x: centered(cursor.0, start_width).clamp(0, width - start_width),
        y: centered(cursor.1, start_height).clamp(0, height - start_height),
        width: start_width,
        height: start_height,
    });
    if resize {
        Region {
            width: (region.width + dx).clamp(1, width - region.x),
            height: (region.height + dy).clamp(1, height - region.y),
            ..region
        }
    } else {
        Region {
            x: (region.x + dx).clamp(0, width - region.width),
            y: (region.y + dy).clamp(0, height - region.height),
            ..region
        }
    }
}

/// The open snip window.
#[derive(Default)]
struct SnipWindow(Option<AnyWindowHandle>);

impl Global for SnipWindow {}

/// Opens the overlay over the frozen desktop at this physical position and size.
pub fn open(left: i32, top: i32, width: u32, height: u32, cx: &mut App) {
    if let Some(window) = cx.default_global::<SnipWindow>().0
        && window
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    let service = nexory_ui_shared::service(cx);
    let preview = service.clone();
    // Single-pass RGBA→BGRA copy off the foreground thread (avoids an extra ~33 MB copy).
    let image = cx.background_spawn(async move {
        let (width, height, bgra) = preview.snip_preview_bgra()?;
        nexory_ui_shared::bgra_render_image(width, height, bgra)
    });
    cx.spawn(async move |cx| {
        let Some(image) = image.await else {
            service.on_snip_failed("Snip image is unavailable");
            return;
        };
        let hwnd =
            cx.update(|cx| open_window(service.clone(), image, (left, top), (width, height), cx));
        match hwnd {
            // Positioned in physical pixels outside any GPUI update, so the resize the move
            // causes reaches the window.
            Some(hwnd) => place_window(hwnd, left, top, width, height),
            None => service.on_snip_failed("Couldn’t open the snip overlay"),
        }
    })
    .detach();
}

fn open_window(
    service: Arc<AppService>,
    image: Arc<RenderImage>,
    origin: (i32, i32),
    (width, height): (u32, u32),
    cx: &mut App,
) -> Option<isize> {
    // Open hidden so `place_window` can disable DWM transitions and span the full virtual desktop
    // in physical pixels before revealing a single frame.
    let bounds = cx
        .primary_display()
        .map(|display| display.bounds())
        .unwrap_or_else(|| Bounds::new(point(px(0.), px(0.)), size(px(800.), px(600.))));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        show: false,
        focus: false,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        ..WindowOptions::default()
    };
    let monitors = monitors(origin);
    let cursor = cursor(origin);
    let built = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| {
            SnipOverlay::new(
                service,
                image,
                (width, height),
                monitors,
                cursor,
                window,
                cx,
            )
        })
    });
    let (window, _) = built.ok()?;
    cx.global_mut::<SnipWindow>().0 = Some(window);
    window
        .update(cx, |_, window, _| hwnd_of(window))
        .ok()
        .flatten()
}

/// Closes the overlay after a snip was taken.
pub fn close(cx: &mut App) {
    if let Some(window) = cx.default_global::<SnipWindow>().0.take() {
        // A window the user already closed has nothing left to close.
        let _ = window.update(cx, |_, window, _| window.remove_window());
    }
}

/// Monitor rectangles relative to the desktop origin.
fn monitors((left, top): (i32, i32)) -> Vec<Region> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..MONITORINFO::default()
        };
        // SAFETY: `data` is the `Vec<RECT>` passed below, alive for the enumeration.
        unsafe {
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                (*(data.0 as *mut Vec<RECT>)).push(info.rcMonitor);
            }
        }
        BOOL(1)
    }
    let mut rects: Vec<RECT> = Vec::new();
    // SAFETY: the callback only writes into `rects`, which outlives the call.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut rects as *mut _ as isize),
        );
    }
    rects
        .into_iter()
        .map(|rect| Region {
            x: i64::from(rect.left - left),
            y: i64::from(rect.top - top),
            width: i64::from(rect.right - rect.left),
            height: i64::from(rect.bottom - rect.top),
        })
        .collect()
}

fn cursor((left, top): (i32, i32)) -> (f64, f64) {
    let mut position = POINT::default();
    // SAFETY: `position` is a valid out pointer.
    match unsafe { GetCursorPos(&mut position) } {
        Ok(()) => (f64::from(position.x - left), f64::from(position.y - top)),
        Err(_) => (0., 0.),
    }
}

struct SnipOverlay {
    service: Arc<AppService>,
    image: Arc<RenderImage>,
    /// Frozen desktop size in pixels.
    size: (i64, i64),
    monitors: Vec<Region>,
    /// The monitor under the pointer, for the hint.
    monitor: Region,
    cursor: (f64, f64),
    start: Option<(i64, i64)>,
    end: Option<(i64, i64)>,
    dragging: bool,
    saving: bool,
    failed: bool,
    focus: FocusHandle,
}

impl SnipOverlay {
    fn new(
        service: Arc<AppService>,
        image: Arc<RenderImage>,
        (width, height): (u32, u32),
        monitors: Vec<Region>,
        cursor: (f64, f64),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let size = (i64::from(width), i64::from(height));
        let desktop = Region {
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
        };
        let at = (cursor.0 as i64, cursor.1 as i64);
        let monitor = monitors
            .iter()
            .copied()
            .find(|monitor| monitor.contains(at))
            .or(monitors.first().copied())
            .unwrap_or(desktop);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            service,
            image,
            size,
            monitors,
            monitor,
            cursor,
            start: None,
            end: None,
            dragging: false,
            saving: false,
            failed: false,
            focus,
        }
    }

    fn selection(&self) -> Option<Region> {
        let ((x1, y1), (x2, y2)) = (self.start?, self.end?);
        let region = Region {
            x: x1.min(x2),
            y: y1.min(y2),
            width: (x1 - x2).abs(),
            height: (y1 - y2).abs(),
        };
        (region.width > 0 && region.height > 0).then_some(region)
    }

    /// A window position in desktop pixels.
    fn point(&self, position: Point<Pixels>, window: &Window) -> (i64, i64) {
        let viewport = window.viewport_size();
        let scale = |at: Pixels, span: Pixels, pixels: i64| {
            ((at / span).clamp(0., 1.) as f64 * pixels as f64).round() as i64
        };
        (
            scale(position.x, viewport.width, self.size.0),
            scale(position.y, viewport.height, self.size.1),
        )
    }

    fn locate(&mut self, at: (i64, i64)) {
        if let Some(monitor) = self.monitors.iter().find(|monitor| monitor.contains(at)) {
            self.monitor = *monitor;
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let at = self.point(event.position, window);
        self.start = Some(at);
        self.end = Some(at);
        self.dragging = true;
        self.failed = false;
        self.locate(at);
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let at = self.point(event.position, window);
        let monitor = self.monitor;
        let prev_end = self.end;
        self.locate(at);
        if self.dragging {
            self.end = Some(at);
        }
        if (self.dragging && self.end != prev_end) || monitor != self.monitor {
            cx.notify();
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dragging {
            return;
        }
        self.dragging = false;
        let at = self.point(event.position, window);
        self.end = Some(at);
        self.locate(at);
        self.capture(cx);
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let keystroke = &event.keystroke;
        let offset = match keystroke.key.as_str() {
            "escape" => {
                cx.drop_image(self.image.clone(), Some(window));
                cx.default_global::<SnipWindow>().0 = None;
                window.remove_window();
                return;
            }
            _ if self.dragging => return,
            "enter" => {
                self.capture(cx);
                return;
            }
            "left" => (-1, 0),
            "right" => (1, 0),
            "up" => (0, -1),
            "down" => (0, 1),
            _ => return,
        };
        cx.stop_propagation();
        let step = if keystroke.modifiers.control { 1 } else { 10 };
        let region = move_snip(
            self.selection(),
            self.size,
            self.cursor,
            (offset.0 * step, offset.1 * step),
            keystroke.modifiers.shift,
        );
        self.start = Some((region.x, region.y));
        let end = (region.x + region.width, region.y + region.height);
        self.end = Some(end);
        self.locate(end);
        self.failed = false;
        cx.notify();
    }

    /// Saves the selection; an empty selection is dropped.
    fn capture(&mut self, cx: &mut Context<Self>) {
        let Some(region) = self.selection() else {
            self.start = None;
            self.end = None;
            cx.notify();
            return;
        };
        self.saving = true;
        cx.notify();
        let service = self.service.clone();
        let task = cx.background_spawn(async move {
            service.finish_snip(
                region.x as u32,
                region.y as u32,
                region.width as u32,
                region.height as u32,
            )
        });
        cx.spawn(async move |this, cx| {
            // Success closes the overlay through `AppEvent::CloseSnipOverlay`.
            if let Err(error) = task.await {
                eprintln!("Snip: {error}");
                let _ = this.update(cx, |this, cx| {
                    this.saving = false;
                    this.failed = true;
                    this.start = None;
                    this.end = None;
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

impl Drop for SnipOverlay {
    fn drop(&mut self) {
        self.service.on_snip_closed();
    }
}

impl Render for SnipOverlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let (sx, sy) = (
            f32::from(viewport.width) / self.size.0.max(1) as f32,
            f32::from(viewport.height) / self.size.1.max(1) as f32,
        );
        let x = |value: i64| px(value as f32 * sx);
        let y = |value: i64| px(value as f32 * sy);
        let scrim = |left: i64, top: i64, width: i64, height: i64| {
            div()
                .absolute()
                .left(x(left))
                .top(y(top))
                .w(x(width))
                .h(y(height))
                .bg(black().opacity(0.45))
        };
        let theme = cx.theme();
        let (width, height) = self.size;
        let selection = self.selection();
        let monitor = self.monitor;
        div()
            .size_full()
            .relative()
            .overflow_hidden()
            .cursor_crosshair()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .child(
                img(self.image.clone())
                    .absolute()
                    .size_full()
                    .object_fit(ObjectFit::Fill),
            )
            .map(|overlay| match selection {
                None => overlay.child(div().absolute().size_full().bg(black().opacity(0.32))),
                Some(region) => {
                    let right = region.x + region.width;
                    let bottom = region.y + region.height;
                    overlay
                        .child(scrim(0, 0, width, region.y))
                        .child(scrim(0, bottom, width, height - bottom))
                        .child(scrim(0, region.y, region.x, region.height))
                        .child(scrim(right, region.y, width - right, region.height))
                        .child(
                            div()
                                .absolute()
                                .left(x(region.x))
                                .top(y(region.y))
                                .w(x(region.width))
                                .h(y(region.height))
                                .border_1()
                                .border_color(theme.foreground),
                        )
                }
            })
            .when(!self.saving, |overlay| {
                overlay.child(
                    h_flex()
                        .absolute()
                        .left(x(monitor.x))
                        .top(y(monitor.y) + px(16.))
                        .w(x(monitor.width))
                        .justify_center()
                        .child(
                            h_flex()
                                .gap_2()
                                .px_3()
                                .py_1p5()
                                .rounded_full()
                                .bg(theme.popover)
                                .border_1()
                                .border_color(theme.border)
                                .text_sm()
                                .text_color(theme.popover_foreground)
                                .child(t(cx, "snip_pointer_hint"))
                                .when(self.failed, |pill| {
                                    pill.child(
                                        div()
                                            .text_color(theme.danger)
                                            .child(t(cx, "snip_copy_failed")),
                                    )
                                }),
                        ),
                )
            })
            .when_some(
                selection.filter(|_| !self.saving).zip(self.end),
                |overlay, (region, end)| {
                    // Flip the badge left or above near the monitor's edge so it stays visible.
                    let left = f32::from(x(monitor.x + monitor.width - end.0)) < 128.;
                    let above = f32::from(y(monitor.y + monitor.height - end.1)) < 40.;
                    let badge = div()
                        .absolute()
                        .px_1p5()
                        .py_0p5()
                        .rounded(theme.radius)
                        .bg(theme.popover)
                        .text_xs()
                        .font_medium()
                        .text_color(theme.popover_foreground)
                        .child(format!("{} × {} px", region.width, region.height));
                    let badge = if left {
                        badge.right(viewport.width - x(end.0) + px(8.))
                    } else {
                        badge.left(x(end.0) + px(8.))
                    };
                    let badge = if above {
                        badge.bottom(viewport.height - y(end.1) + px(8.))
                    } else {
                        badge.top(y(end.1) + px(8.))
                    };
                    overlay.child(badge)
                },
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_snip_starts_at_the_cursor_and_stays_inside_the_desktop() {
        let desktop = (600, 400);
        let cursor = (599., 399.);
        let region = move_snip(None, desktop, cursor, (10, 0), false);
        assert_eq!(
            region,
            Region {
                x: 280,
                y: 220,
                width: 320,
                height: 180
            }
        );
        assert_eq!(
            move_snip(Some(region), desktop, cursor, (-10, 0), false),
            Region { x: 270, ..region }
        );
        assert_eq!(
            move_snip(Some(region), desktop, cursor, (100, -300), true),
            Region {
                height: 1,
                ..region
            }
        );
    }
}
