//! Local calendar dates for library timestamps, formatted by Windows for the active locale.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Globalization::{
    DATE_SHORTDATE, DATE_YEARMONTH, ENUM_DATE_FORMATS_FLAGS, GetDateFormatEx,
};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::core::{HSTRING, PCWSTR};

/// 100 ns ticks between 1601-01-01 and the Unix epoch.
const EPOCH_TICKS: u64 = 116_444_736_000_000_000;

/// The local calendar time of a Unix timestamp in nanoseconds.
fn local(mtime_ns: u64) -> Option<SYSTEMTIME> {
    let ticks = mtime_ns / 100 + EPOCH_TICKS;
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: both pointers reference live stack values for the duration of the calls.
    unsafe {
        FileTimeToSystemTime(&file_time, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    Some(local)
}

/// `(year, month)` in local time, the key cards are grouped by.
pub fn month_key(mtime_ns: u64) -> (u16, u16) {
    local(mtime_ns).map_or((1970, 1), |time| (time.wYear, time.wMonth))
}

/// "December 2026" in `locale`.
pub fn format_month((year, month): (u16, u16), locale: &str) -> String {
    let date = SYSTEMTIME {
        wYear: year,
        wMonth: month,
        wDay: 1,
        ..SYSTEMTIME::default()
    };
    format(&date, DATE_YEARMONTH, locale).unwrap_or_else(|| format!("{year}-{month:02}"))
}

/// The locale's short date for a Unix timestamp in nanoseconds.
pub fn format_date(mtime_ns: u64, locale: &str) -> String {
    local(mtime_ns)
        .and_then(|date| format(&date, DATE_SHORTDATE, locale))
        .unwrap_or_default()
}

/// Time since a Unix timestamp in nanoseconds relative to `now`; zero for future times.
pub fn elapsed_since_now(now: SystemTime, mtime_ns: u64) -> Duration {
    let then = UNIX_EPOCH + Duration::from_nanos(mtime_ns);
    now.duration_since(then).unwrap_or_default()
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

fn format(date: &SYSTEMTIME, flags: ENUM_DATE_FORMATS_FLAGS, locale: &str) -> Option<String> {
    let locale = HSTRING::from(locale);
    let mut buffer = [0u16; 128];
    // SAFETY: `date` is a valid SYSTEMTIME and `buffer` is a writable slice.
    let written = unsafe {
        GetDateFormatEx(
            &locale,
            flags,
            Some(date),
            PCWSTR::null(),
            Some(&mut buffer),
            PCWSTR::null(),
        )
    };
    // `written` counts the terminating NUL.
    (written > 1).then(|| String::from_utf16_lossy(&buffer[..written as usize - 1]))
}
