use std::sync::mpsc;
use std::time::{Duration, Instant};

use image::{RgbaImage, imageops};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;

use crate::{Result, Snapshot, settings};

pub(crate) fn read_frame(frame: &mut Frame<'_>) -> Result<RgbaImage> {
    let (width, height) = (frame.width(), frame.height());
    let buffer = frame.buffer()?;
    let mut packed = Vec::new();
    let bytes = buffer.as_nopadding_buffer(&mut packed);
    let mut pixels = if buffer.has_padding() {
        packed
    } else {
        bytes.to_vec()
    };
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    RgbaImage::from_raw(width, height, pixels)
        .ok_or_else(|| "Invalid screenshot frame dimensions".into())
}

struct Grab(Option<Snapshot>);

impl GraphicsCaptureApiHandler for Grab {
    type Flags = Snapshot;
    type Error = windows::core::Error;

    fn new(ctx: Context<Self::Flags>) -> windows::core::Result<Self> {
        Ok(Self(Some(ctx.flags)))
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        control: InternalCaptureControl,
    ) -> windows::core::Result<()> {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(read_frame(frame));
        }
        control.stop();
        Ok(())
    }
}

pub struct FrozenDesktop {
    pub left: i32,
    pub top: i32,
    pub image: RgbaImage,
}

fn stop_grab(control: CaptureControl<Grab, windows::core::Error>) -> Result<()> {
    if control.is_finished() {
        control.wait()?;
    } else {
        control.stop()?;
    }
    Ok(())
}

pub fn screenshot_display() -> Result<RgbaImage> {
    let (sender, receiver) = mpsc::channel();
    let control = Grab::start_free_threaded(settings(Monitor::primary()?, sender, true))?;
    let frame = receiver.recv_timeout(Duration::from_secs(2));
    stop_grab(control)?;
    frame?
}

pub fn freeze_desktop() -> Result<FrozenDesktop> {
    let mut targets = Vec::new();
    for monitor in Monitor::enumerate()? {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            GetMonitorInfoW(HMONITOR(monitor.as_raw_hmonitor()), &mut info).ok()?;
        }
        targets.push((monitor, info.rcMonitor));
    }
    let mut captures = Vec::new();
    for (monitor, rect) in targets {
        let (sender, receiver) = mpsc::channel();
        match Grab::start_free_threaded(settings(monitor, sender, false)) {
            Ok(control) => captures.push((rect, control, receiver)),
            Err(error) => {
                for (_, control, _) in captures {
                    if let Err(error) = stop_grab(control) {
                        eprintln!("Stopping desktop snip capture: {error}");
                    }
                }
                return Err(error.into());
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut frames = Vec::new();
    let mut error = None;
    for (rect, control, receiver) in captures {
        let frame = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        if let Err(cause) = stop_grab(control) {
            error.get_or_insert(cause);
        }
        match frame {
            Ok(Ok(image)) => frames.push((rect, image)),
            Ok(Err(cause)) => {
                error.get_or_insert(cause);
            }
            Err(cause) => {
                error.get_or_insert(cause.into());
            }
        }
    }
    if let Some(error) = error {
        return Err(error);
    }
    let (left, top, width, height) = virtual_desktop_bounds(frames.iter().map(|(rect, _)| *rect))?;
    if frames.len() == 1 && frames[0].1.dimensions() == (width, height) {
        let (_, image) = frames.into_iter().next().expect("single monitor frame");
        return Ok(FrozenDesktop { left, top, image });
    }
    let mut image = RgbaImage::new(width, height);
    for (rect, frame) in frames {
        imageops::replace(
            &mut image,
            &frame,
            i64::from(rect.left) - i64::from(left),
            i64::from(rect.top) - i64::from(top),
        );
    }
    Ok(FrozenDesktop { left, top, image })
}

const MAX_FREEZE_DIM: u32 = 16_384;
// About 256 MiB of RGBA.
const MAX_FREEZE_PIXELS: u64 = 64_000_000;

/// Origin and size of the box around every display, rejecting empty or oversized desktops.
fn virtual_desktop_bounds(rects: impl IntoIterator<Item = RECT>) -> Result<(i32, i32, u32, u32)> {
    let (left, top, right, bottom) = rects
        .into_iter()
        .map(|rect| (rect.left, rect.top, rect.right, rect.bottom))
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
        .ok_or("No connected displays")?;
    let size = |low: i32, high: i32| {
        u32::try_from(i64::from(high) - i64::from(low))
            .ok()
            .filter(|&size| (1..=MAX_FREEZE_DIM).contains(&size))
    };
    match (size(left, right), size(top, bottom)) {
        (Some(width), Some(height))
            if u64::from(width) * u64::from(height) <= MAX_FREEZE_PIXELS =>
        {
            Ok((left, top, width, height))
        }
        _ => Err(format!(
            "Desktop area {left},{top} to {right},{bottom} is empty or too large to snip"
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn desktop_bounds_cover_negative_multi_monitor_layouts() {
        let displays = [rect(-1920, -200, 0, 880), rect(0, 0, 2560, 1440)];
        assert_eq!(
            virtual_desktop_bounds(displays).unwrap(),
            (-1920, -200, 4480, 1640)
        );
    }

    #[test]
    fn desktop_bounds_reject_empty_inverted_and_oversized_areas() {
        assert!(virtual_desktop_bounds([]).is_err());
        assert!(virtual_desktop_bounds([rect(0, 0, 0, 1080)]).is_err());
        assert!(virtual_desktop_bounds([rect(100, 100, 0, 0)]).is_err());
        assert!(virtual_desktop_bounds([rect(i32::MIN, 0, i32::MAX, 1080)]).is_err());
        assert!(virtual_desktop_bounds([rect(0, 0, 16_385, 10)]).is_err());
        // Each side fits but the area exceeds the pixel budget.
        assert!(virtual_desktop_bounds([rect(0, 0, 16_384, 16_384)]).is_err());
        assert_eq!(
            virtual_desktop_bounds([rect(0, 0, 16_384, 3_900)]).unwrap(),
            (0, 0, 16_384, 3_900)
        );
    }
}
