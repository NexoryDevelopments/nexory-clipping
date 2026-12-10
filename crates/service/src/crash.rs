//! Panic hook writing bounded crash diagnostics, and `catch` for worker thread boundaries.

use std::any::Any;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 256 * 1024;
const MAX_MESSAGE_CHARS: usize = 512;

/// Appends each panic to `%LOCALAPPDATA%\Nexory\crash.log` and stderr. Never panics itself.
pub fn install_panic_hook() {
    panic::set_hook(Box::new(|info| {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        let thread = std::thread::current();
        let location = info.location().map_or_else(
            || "unknown".to_owned(),
            |at| format!("{}:{}:{}", at.file(), at.line(), at.column()),
        );
        let entry = format_entry(
            time,
            thread.name().unwrap_or("unnamed"),
            &location,
            payload_message(info.payload()),
        );
        let _ = std::io::stderr().write_all(entry.as_bytes());
        if let Ok(folder) = nexory_core::data_dir() {
            let _ = append_entry(&folder.join("crash.log"), &entry);
        }
    }));
}

/// Runs `work`, turning a panic into an `Internal error …` message instead of unwinding further.
pub fn catch<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    panic::catch_unwind(AssertUnwindSafe(work))
        .map_err(|payload| format!("Internal error: {}", payload_message(&*payload)))
}

fn payload_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

/// One line per crash; control characters are flattened and the message is bounded.
fn format_entry(unix_time: u64, thread: &str, location: &str, message: &str) -> String {
    let clean = |text: &str, limit: usize| -> String {
        let mut out: String = text
            .chars()
            .take(limit)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if text.chars().nth(limit).is_some() {
            out.push('…');
        }
        out
    };
    format!(
        "{unix_time} thread={} at={} panic={}\n",
        clean(thread, 64),
        clean(location, 256),
        clean(message, MAX_MESSAGE_CHARS)
    )
}

/// Keeps at most one rotated copy (`crash.log.old`) so the log never grows past the cap.
fn append_entry(path: &Path, entry: &str) -> std::io::Result<()> {
    if fs::metadata(path).is_ok_and(|meta| meta.len() + entry.len() as u64 > MAX_LOG_BYTES) {
        fs::rename(path, path.with_extension("log.old"))?;
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(entry.as_bytes())
}

/// Up to `max_lines` of the newest non-empty `crash.log` lines, redacted with [`redact_pii`].
/// Reads at most the last 64 KiB; a missing or unreadable log yields no lines.
pub fn recent_tail(path: &Path, max_lines: usize) -> Vec<String> {
    const TAIL_BYTES: u64 = 64 * 1024;
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let start = file
        .metadata()
        .map_or(0, |meta| meta.len().saturating_sub(TAIL_BYTES));
    let mut bytes = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err()
        || file.take(TAIL_BYTES).read_to_end(&mut bytes).is_err()
    {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if start > 0 {
        lines.next(); // The first line may be cut mid-way.
    }
    let lines: Vec<&str> = lines.filter(|line| !line.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(max_lines)..]
        .iter()
        .map(|line| redact_pii(line))
        .collect()
}

/// Replaces local paths, the Windows user name, URLs and token-like values with placeholders.
pub fn redact_pii(text: &str) -> String {
    let mut out = text.to_owned();
    // Longest values first: both AppData folders live under the profile folder.
    for (var, placeholder) in [
        ("LOCALAPPDATA", "<LOCALAPPDATA>"),
        ("APPDATA", "<APPDATA>"),
        ("USERPROFILE", "<USERPROFILE>"),
    ] {
        if let Some(value) = std::env::var_os(var) {
            let value = value.to_string_lossy();
            let value = value.trim_end_matches(['\\', '/']);
            out = replace_ignore_case(&out, value, placeholder, false);
        }
    }
    out = redact_user_paths(&out);
    if let Some(user) = std::env::var_os("USERNAME") {
        out = replace_ignore_case(&out, &user.to_string_lossy(), "<USER>", true);
    }
    redact_secrets(&out)
}

/// `needle` matched ASCII-case-insensitively; `whole_word` skips matches inside longer words.
fn replace_ignore_case(text: &str, needle: &str, replacement: &str, whole_word: bool) -> String {
    if needle.is_empty() {
        return text.to_owned();
    }
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let hit = rest
            .get(..needle.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(needle))
            && !(whole_word
                && (word(out.chars().next_back()) || word(rest[needle.len()..].chars().next())));
        if hit {
            out.push_str(replacement);
            rest = &rest[needle.len()..];
        } else {
            let c = rest.chars().next().unwrap_or_default();
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// `X:\Users\<name>` (either slash) becomes `<USER_PATH>`, whoever the user is.
fn redact_user_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(at) = [":\\users\\", ":/users/"]
            .into_iter()
            .filter_map(|pattern| lower.find(pattern))
            .min()
        else {
            break;
        };
        let drive = at
            .checked_sub(1)
            .filter(|&d| rest.as_bytes()[d].is_ascii_alphabetic());
        let Some(drive) = drive else {
            let skip = at + 1;
            out.push_str(&rest[..skip]);
            rest = &rest[skip..];
            continue;
        };
        out.push_str(&rest[..drive]);
        out.push_str("<USER_PATH>");
        let name = &rest[at + ":\\users\\".len()..];
        let end = name
            .find(|c: char| matches!(c, '\\' | '/' | '"' | '\'') || c.is_whitespace())
            .unwrap_or(name.len());
        rest = &name[end..];
    }
    out.push_str(rest);
    out
}

/// URLs and credential-looking values can reach panic messages from upload or update code.
fn redact_secrets(text: &str) -> String {
    const KEYS: [&str; 7] = [
        "token",
        "secret",
        "password",
        "key",
        "auth",
        "bearer",
        "signature",
    ];
    let mut redact_next = false;
    text.split(' ')
        .map(|word| {
            if std::mem::take(&mut redact_next) && !word.is_empty() {
                return "<REDACTED>".to_owned();
            }
            let (prefix, body) = match word.strip_prefix("panic=") {
                Some(rest) => ("panic=", rest),
                None => ("", word),
            };
            // Keep crash metadata (`thread=...`, `at=crates/.../hotkeys.rs:1:2`) intact while still
            // redacting long opaque tokens if any ever appear inside them.
            if prefix.is_empty() && (body.starts_with("at=") || body.starts_with("thread=")) {
                return redact_long_tokens(body);
            }
            let lower = body.to_ascii_lowercase();
            if lower.contains("://") {
                return format!("{prefix}<URL>");
            }
            if let Some(split) = body.find(['=', ':']) {
                let lhs = &lower[..split];
                if KEYS.iter().any(|key| lhs.contains(key)) {
                    if split + 1 < body.len() {
                        return format!("{prefix}{}<REDACTED>", &body[..=split]);
                    }
                    redact_next = true; // `token: value`
                    return format!("{prefix}{body}");
                }
            } else if lower == "bearer" {
                redact_next = true;
                return format!("{prefix}{body}");
            }
            format!("{prefix}{}", redact_long_tokens(body))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// shortcut: a heuristic for API keys (24+ base64-ish chars with 4+ digits and 4+ letters);
/// replace with structured panic payloads if a provider ever issues shorter secrets.
fn redact_long_tokens(word: &str) -> String {
    let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=');
    let mut out = String::with_capacity(word.len());
    let mut rest = word;
    while let Some(start) = rest.find(token) {
        out.push_str(&rest[..start]);
        let run = &rest[start..];
        let end = run.find(|c: char| !token(c)).unwrap_or(run.len());
        let (candidate, tail) = run.split_at(end);
        let digits = candidate.chars().filter(char::is_ascii_digit).count();
        let letters = candidate.chars().filter(char::is_ascii_alphabetic).count();
        if candidate.len() >= 24 && digits >= 4 && letters >= 4 {
            out.push_str("<REDACTED>");
        } else {
            out.push_str(candidate);
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_is_one_bounded_line() {
        let long = format!("secret\nline{}", "x".repeat(2000));
        let entry = format_entry(42, "nexory-remux", "daemon/src/recorder.rs:1:2", &long);
        assert!(
            entry.starts_with(
                "42 thread=nexory-remux at=daemon/src/recorder.rs:1:2 panic=secret line"
            )
        );
        assert_eq!(entry.matches('\n').count(), 1);
        assert!(entry.ends_with("…\n"));
        assert!(entry.chars().count() < MAX_MESSAGE_CHARS + 100);
    }

    #[test]
    fn log_rotates_at_cap() {
        let folder = nexory_core::unique_path(&std::env::temp_dir(), "nexory-crash-log", "dir");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("crash.log");
        let entry = format_entry(1, "t", "f:1:1", &"y".repeat(400));
        for _ in 0..1000 {
            append_entry(&path, &entry).unwrap();
        }
        assert!(fs::metadata(&path).unwrap().len() <= MAX_LOG_BYTES);
        assert!(fs::metadata(path.with_extension("log.old")).unwrap().len() <= MAX_LOG_BYTES);
        assert!(fs::read_to_string(&path).unwrap().ends_with(&entry));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn catch_converts_panics_to_errors() {
        assert_eq!(catch(|| 5), Ok(5));
        let error = catch(|| -> u8 { panic!("boom {}", 1) }).unwrap_err();
        assert_eq!(error, "Internal error: boom 1");
    }

    #[test]
    fn recent_tail_is_bounded_and_handles_missing_logs() {
        let folder = nexory_core::unique_path(&std::env::temp_dir(), "nexory-crash-tail", "dir");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("crash.log");
        assert!(recent_tail(&path, 25).is_empty());
        let mut log = String::new();
        for line in 0..4000 {
            log.push_str(&format!("{line} thread=t at=f:1:1 panic=entry {line}\n\n"));
        }
        fs::write(&path, &log).unwrap();
        let tail = recent_tail(&path, 25);
        assert_eq!(tail.len(), 25);
        assert_eq!(tail[24], "3999 thread=t at=f:1:1 panic=entry 3999");
        assert_eq!(tail[0], "3975 thread=t at=f:1:1 panic=entry 3975");
        assert_eq!(recent_tail(&path, 0), Vec::<String>::new());
        fs::write(&path, "only line").unwrap();
        assert_eq!(recent_tail(&path, 25), ["only line"]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn redaction_removes_users_paths_and_secrets() {
        let user = std::env::var("USERNAME").unwrap();
        let profile = std::env::var("USERPROFILE").unwrap();
        let local = std::env::var("LOCALAPPDATA").unwrap();
        let fake_stripe = format!("{}_{}", "sk_live", "51HxYzAbCdEf");
        let fake_pat = format!("{}_{}", "ghp", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let line = format!(
            "1 thread=main at=C:\\Users\\SomeoneElse\\.cargo\\registry\\x.rs:1:1 panic=open \
             e:/Users/Third/x {local}\\Nexory\\a.mp4 and {}\\Videos by {user} ({}) d:/users/other/clip.mp4 \
             api_key={fake_stripe} token: hunter2secret Bearer abc.def \
             https://bucket.example.com/upload?sig=1 {fake_pat}",
            profile.to_uppercase(),
            user.to_lowercase()
        );
        let clean = redact_pii(&line);
        for secret in [
            "SomeoneElse",
            "other",
            "Third",
            "sk_live",
            "hunter2secret",
            "abc.def",
            "bucket.example.com",
            "ghp_",
        ] {
            assert!(!clean.contains(secret), "{secret} leaked: {clean}");
        }
        assert!(
            !clean.to_lowercase().contains(&user.to_lowercase()),
            "{clean}"
        );
        assert!(clean.contains("<LOCALAPPDATA>\\Nexory\\a.mp4"), "{clean}");
        assert!(
            clean.contains("<USERPROFILE>\\Videos by <USER> (<USER>)"),
            "{clean}"
        );
        assert!(clean.contains("<USER_PATH>\\.cargo") && clean.contains("<USER_PATH>/clip.mp4"));
        assert!(clean.contains("panic=open"), "{clean}");
        assert_eq!(
            redact_pii("thread=nexory-capture-worker-1"),
            "thread=nexory-capture-worker-1"
        );
        assert_eq!(
            redact_pii(
                "1 thread=nexory-hotkey at=crates/service/src/elevated_hotkeys.rs:123:4 panic=keyframe missing"
            ),
            "1 thread=nexory-hotkey at=crates/service/src/elevated_hotkeys.rs:123:4 panic=keyframe missing"
        );
        let fake_key = format!(
            "1 thread=main at=src/upload.rs:9:1 panic=api_key={}_{}",
            "sk_live", "abc123"
        );
        assert_eq!(
            redact_pii(&fake_key),
            "1 thread=main at=src/upload.rs:9:1 panic=api_key=<REDACTED>"
        );
    }
}
