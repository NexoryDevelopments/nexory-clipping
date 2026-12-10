#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod overlays;
mod shell;
mod tray;

use std::env;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use nexory_core::Result;
use nexory_service::{catalog, crash, diagnostics, elevated_hotkeys, native, recorder};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::core::w;

fn main() -> ExitCode {
    crash::install_panic_hook();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if env::args_os()
                .nth(1)
                .is_none_or(|arg| arg == "--open" || arg == "--tray")
            {
                let _ = diagnostics::record(diagnostics::Issue::App, 1);
            }
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args
        .first()
        .is_some_and(|command| command == "list" || command == "record")
    {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    match args.as_slice() {
        [] => shell::run(true)?,
        [command] if command == "--open" => shell::run(true)?,
        [command] if command == "--tray" => shell::run(false)?,
        [command] if command == "--capture-worker" => recorder::capture_worker()?,
        [command, args @ ..] if command == "--hotkey-helper" => elevated_hotkeys::helper(args)?,
        [command] if command == "--refresh-games" => catalog::refresh()?,
        [command, path] if command == "--probe-media" => {
            nexory_service::probe_media_cli(Path::new(path))?
        }
        [command] if command == "--uninstall-remove-media" => {
            let _instance = SingleInstance::acquire(false)?
                .ok_or("Quit Nexory before removing saved media.")?;
            let config = nexory_core::Config::load()?;
            nexory_core::Library::open(config.output).remove_saved_media()?;
        }
        [command] if command == "--startup-on" || command == "--startup-off" => {
            let mut config = nexory_core::Config::load()?;
            let previous = config.start_with_windows;
            let enabled = command == "--startup-on";
            nexory_core::set_startup(enabled)?;
            config.start_with_windows = enabled;
            if let Err(error) = config.save() {
                let _ = nexory_core::set_startup(previous);
                return Err(error);
            }
        }
        [command] if command == "list" => {
            for title in nexory_capture::window_titles()? {
                println!("{title}");
            }
        }
        [command, title, seconds, output, codec @ ..] if command == "record" => {
            let title = title.to_str().ok_or("Invalid window title")?;
            let seconds = seconds.to_str().ok_or("Invalid duration")?.parse()?;
            let path = Path::new(output);
            let codec = match codec {
                [] => nexory_encode::VideoCodec::H264,
                [codec] if codec == "hevc" => nexory_encode::VideoCodec::Hevc,
                [codec] if codec == "av1" => nexory_encode::VideoCodec::Av1,
                _ => return Err("Optional recording codec must be hevc or av1".into()),
            };
            let frames =
                nexory_capture::record_window(title, path, Duration::from_secs(seconds), codec)?;
            println!("Saved {frames} frames to {}", path.display());
        }
        _ => {
            return Err(
                "Usage: \"Nexory Clipping.exe\" [--open | --tray] | list | record <window title> <seconds> <output.mp4> [hevc|av1]"
                    .into(),
            );
        }
    }
    Ok(())
}

/// The `Local\NexoryClipping` mutex: one tray process per session.
struct SingleInstance(HANDLE);

impl SingleInstance {
    /// `None` if another instance runs; with `open`, that instance is asked to show its library.
    fn acquire(open: bool) -> Result<Option<Self>> {
        unsafe {
            let handle = Self(CreateMutexW(None, false, w!("Local\\NexoryClipping"))?);
            if GetLastError() == ERROR_ALREADY_EXISTS {
                if open {
                    native::reopen()?;
                }
                return Ok(None);
            }
            Ok(Some(handle))
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
