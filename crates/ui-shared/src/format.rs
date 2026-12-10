//! Display formatting shared by library, player and storage views.

use std::time::Duration;

/// `m:ss`, rounded to whole seconds, the way clip cards show length.
pub fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Decimal units (GB/MB/KB) with at most one fraction digit, matching Windows Explorer's drive
/// figures.
pub fn format_size(bytes: u64) -> String {
    let (value, unit) = match bytes {
        1_000_000_000.. => (bytes as f64 / 1e9, "GB"),
        1_000_000.. => (bytes as f64 / 1e6, "MB"),
        _ => (bytes as f64 / 1e3, "KB"),
    };
    format!("{} {unit}", one_decimal(value))
}

/// At most one fraction digit, without a trailing `.0`.
pub fn one_decimal(value: f64) -> String {
    let rounded = (value * 10.0).round() / 10.0;
    if rounded.fract() == 0.0 {
        format!("{rounded:.0}")
    } else {
        format!("{rounded:.1}")
    }
}

/// How long ago something happened, given the elapsed time. `just_now` is the localized
/// "Just now" text used under a minute.
pub fn format_relative_time(elapsed: Duration, just_now: &str) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..60 => just_now.into(),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86400 => plural(seconds / 3600, "hour"),
        _ => plural(seconds / 86400, "day"),
    }
}

fn plural(count: u64, unit: &str) -> String {
    match count {
        1 if unit == "day" => "Yesterday".into(),
        1 => format!("1 {unit} ago"),
        _ => format!("{count} {unit}s ago"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_round_to_whole_seconds() {
        assert_eq!(format_duration(0.0), "0:00");
        assert_eq!(format_duration(-3.0), "0:00");
        assert_eq!(format_duration(59.6), "1:00");
        assert_eq!(format_duration(125.2), "2:05");
        assert_eq!(format_duration(3725.0), "62:05");
    }

    #[test]
    fn sizes_use_decimal_units() {
        assert_eq!(format_size(512), "0.5 KB");
        assert_eq!(format_size(1_500_000), "1.5 MB");
        assert_eq!(format_size(2_000_000_000), "2 GB");
        assert_eq!(format_size(12_345_678_901), "12.3 GB");
    }

    #[test]
    fn relative_times_pick_the_largest_unit() {
        let ago = |secs| format_relative_time(Duration::from_secs(secs), "Just now");
        assert_eq!(ago(5), "Just now");
        assert_eq!(ago(125), "2 min ago");
        assert_eq!(ago(3600), "1 hour ago");
        assert_eq!(ago(7300), "2 hours ago");
        assert_eq!(ago(86_400), "Yesterday");
        assert_eq!(ago(3 * 86_400 + 5), "3 days ago");
    }
}
