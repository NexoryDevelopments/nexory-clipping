use std::io;
use std::os::windows::io::AsRawHandle;
use std::process::Child;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::WaitForSingleObject;

pub fn stop(child: &mut Child, grace: Duration) -> io::Result<bool> {
    if exited_by(child, Instant::now() + grace)? {
        return Ok(false);
    }
    // A process can exit on its own between the deadline and the kill call.
    if let Err(error) = child.kill()
        && child.try_wait()?.is_none()
    {
        return Err(error);
    }
    if !exited_by(child, Instant::now() + Duration::from_secs(1))? {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "capture worker did not exit",
        ));
    }
    Ok(true)
}

fn exited_by(child: &mut Child, deadline: Instant) -> io::Result<bool> {
    if child.try_wait()?.is_some() {
        return Ok(true);
    }
    let wait_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .min(u128::from(u32::MAX - 1)) as u32;
    if wait_ms == 0 {
        return Ok(false);
    }
    // SAFETY: `child` owns a live process handle across this call.
    let signaled = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), wait_ms) };
    if signaled == WAIT_OBJECT_0 {
        return Ok(child.try_wait()?.is_some());
    }
    Ok(child.try_wait()?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn hung_child_is_terminated_and_reaped() {
        let (program, args): (&str, &[&str]) = if cfg!(windows) {
            (
                "powershell.exe",
                &["-NoProfile", "-Command", "Start-Sleep -Seconds 10"],
            )
        } else {
            ("sleep", &["10"])
        };
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        assert!(stop(&mut child, Duration::from_millis(50)).unwrap());
        assert!(child.try_wait().unwrap().is_some());
    }
}
