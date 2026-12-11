use std::collections::{BTreeMap, btree_map::Entry};
use std::ffi::c_void;
use std::fs::{File, FileTimes, OpenOptions};
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

use nexory_core::{Result, atomic_write};
use serde::Deserialize;
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::{Error, w};

use crate::detection::Foreground;
use crate::events::EventSink;

const BUNDLED_TSV: &str = include_str!("discord_games.tsv");
const MAX_BYTES: usize = 24 * 1024 * 1024;
const FRESH_FOR: Duration = Duration::from_secs(24 * 60 * 60);
static LOCAL: RwLock<BTreeMap<String, String>> = RwLock::new(BTreeMap::new());
static GENERATION: AtomicU64 = AtomicU64::new(1);

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

fn bundled_title(key: &str) -> Option<&'static str> {
    search_tsv(BUNDLED_TSV, key)
}

fn search_tsv<'a>(tsv: &'a str, key: &str) -> Option<&'a str> {
    let bytes = tsv.as_bytes();
    let mut lo = 0usize;
    let mut hi = bytes.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let line_start = bytes[lo..mid]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(lo, |rel| lo + rel + 1);
        let line_end = bytes[line_start..hi]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(hi, |rel| line_start + rel);
        let line = tsv[line_start..line_end].trim_end_matches('\r');
        let Some((entry_key, title)) = line.split_once('\t') else {
            break;
        };
        match entry_key.cmp(key) {
            std::cmp::Ordering::Equal => return Some(title),
            std::cmp::Ordering::Less => lo = (line_end + 1).min(hi),
            std::cmp::Ordering::Greater => hi = line_start,
        }
    }
    None
}

pub fn title(path: &str) -> Option<String> {
    let local = LOCAL.read().unwrap_or_else(PoisonError::into_inner);
    let has_local = !local.is_empty();
    let mut suffix = path;
    loop {
        if has_local && let Some(title) = local.get(suffix) {
            return Some(title.clone());
        }
        if let Some(title) = bundled_title(suffix) {
            return Some(title.to_owned());
        }
        suffix = suffix.split_once('/')?.1;
    }
}

pub fn start(sink: Arc<dyn EventSink>, sender: Foreground, refresh_on_launch: bool) {
    let _ = std::thread::Builder::new()
        .name("nexory-catalog".into())
        .spawn(move || {
            let result = (|| -> Result<()> {
                let exe = std::env::current_exe()?;
                let path = exe.with_file_name("games.json");
                if let Some((games, modified)) = load(&path) {
                    publish(games, &sender);
                    if is_fresh(modified, SystemTime::now()) {
                        return Ok(());
                    }
                }
                if !refresh_on_launch {
                    return Ok(());
                }
                // Keep the HTTP client and full Discord response out of the resident tray process.
                let status = Command::new(exe)
                    .arg("--refresh-games")
                    .creation_flags(CREATE_NO_WINDOW.0)
                    .status()?;
                if !status.success() {
                    return Err(
                        format!("Refresh process failed ({status}); keeping local titles").into(),
                    );
                }
                if let Some((games, _)) = load(&path) {
                    publish(games, &sender);
                }
                Ok(())
            })();
            if let Err(error) = result {
                crate::service::log_issues(&*sink, crate::diagnostics::Issue::Catalog, 1);
                eprintln!("Game catalog: {error}");
            }
        });
}

fn is_fresh(modified: Option<SystemTime>, now: SystemTime) -> bool {
    modified
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age < FRESH_FOR)
}

fn load(path: &Path) -> Option<(BTreeMap<String, String>, Option<SystemTime>)> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if meta.len() > MAX_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_BYTES {
        return None;
    }
    Some((serde_json::from_slice(&bytes).ok()?, meta.modified().ok()))
}

pub fn refresh() -> Result<()> {
    let path = std::env::current_exe()?.with_file_name("games.json");
    refresh_cache(&path, || parse(&fetch()?))
}

fn refresh_cache(
    path: &Path,
    download: impl FnOnce() -> Result<BTreeMap<String, String>>,
) -> Result<()> {
    let downloaded = download()?;
    let mut games = load(path).map(|(games, _)| games).unwrap_or_default();
    let previous_count = games.len();
    for (key, name) in BUNDLED_TSV.lines().filter_map(|line| line.split_once('\t')) {
        games
            .entry(key.to_owned())
            .or_insert_with(|| name.to_owned());
    }
    for (key, name) in downloaded {
        games.entry(key).or_insert(name);
    }
    if games.len() != previous_count {
        let bytes = serde_json::to_vec(&games)?;
        if bytes.len() > MAX_BYTES {
            return Err("Merged game catalog exceeds the cache limit".into());
        }
        atomic_write(path, &bytes)?;
    } else {
        // An unchanged result still counts as a successful check.
        OpenOptions::new()
            .write(true)
            .open(path)?
            .set_times(FileTimes::new().set_modified(SystemTime::now()))?;
    }
    Ok(())
}

fn publish(mut games: BTreeMap<String, String>, sender: &Foreground) {
    games.retain(|key, name| bundled_title(key) != Some(name.as_str()));
    let changed = {
        let mut current = LOCAL.write().unwrap_or_else(PoisonError::into_inner);
        if *current == games {
            false
        } else {
            *current = games;
            true
        }
    };
    if changed {
        GENERATION.fetch_add(1, Ordering::Release);
        let hwnd = unsafe { GetForegroundWindow() }.0 as usize;
        sender.publish(hwnd);
    }
}

#[derive(Deserialize)]
struct Application {
    name: String,
    #[serde(default)]
    executables: Option<Vec<Executable>>,
}

#[derive(Deserialize)]
struct Executable {
    os: String,
    name: String,
    #[serde(default)]
    is_launcher: bool,
    arguments: Option<String>,
}

fn parse(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let applications: Vec<Application> = serde_json::from_slice(bytes)?;
    let mut games = BTreeMap::<String, Option<String>>::new();
    for app in applications {
        let title = app.name.trim();
        if title.is_empty() || title.len() > 256 || title.chars().any(char::is_control) {
            continue;
        }
        for executable in app.executables.into_iter().flatten() {
            let key = executable.name.to_lowercase().replace('\\', "/");
            if executable.os != "win32"
                || executable.is_launcher
                || executable.arguments.is_some_and(|args| !args.is_empty())
                || key.len() > 512
                || !key.ends_with(".exe")
                || key.chars().any(char::is_control)
                || key.split('/').any(|part| {
                    part.is_empty() || part == "." || part == ".." || part.contains(':')
                })
            {
                continue;
            }
            match games.entry(key) {
                Entry::Vacant(entry) => {
                    entry.insert(Some(title.to_owned()));
                }
                Entry::Occupied(mut entry) if entry.get().as_deref() != Some(title) => {
                    entry.insert(None);
                }
                _ => {}
            }
        }
    }
    let games: BTreeMap<_, _> = games
        .into_iter()
        .filter_map(|(key, name)| Some((key, name?)))
        .collect();
    if games.is_empty() {
        return Err("Discord returned no valid Windows games".into());
    }
    Ok(games)
}

pub(crate) struct Internet(pub(crate) *mut c_void);

impl Internet {
    pub(crate) fn new(handle: *mut c_void) -> windows::core::Result<Self> {
        if handle.is_null() {
            Err(Error::from_thread())
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for Internet {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn fetch() -> Result<Vec<u8>> {
    unsafe {
        let session = Internet::new(WinHttpOpen(
            w!("Nexory Clipping"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            None,
            None,
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 5000, 5000, 5000, 5000)?;
        let host = Internet::new(WinHttpConnect(session.0, w!("discord.com"), 443, 0))?;
        let request = Internet::new(WinHttpOpenRequest(
            host.0,
            w!("GET"),
            w!("/api/v10/applications/detectable"),
            None,
            None,
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let disable =
            WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disable.to_ne_bytes()),
        )?;
        let response_timeout = 10_000u32;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT,
            Some(&response_timeout.to_ne_bytes()),
        )?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
        let mut status = 0u32;
        let mut size = size_of_val(&status) as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            None,
            Some((&raw mut status).cast()),
            &mut size,
            std::ptr::null_mut(),
        )?;
        if status != 200 {
            return Err(format!("Discord catalog returned HTTP {status}").into());
        }
        let started = Instant::now();
        let mut body = Vec::new();
        let mut chunk = vec![0u8; 32 * 1024];
        loop {
            let mut read = 0;
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut read,
            )?;
            if read == 0 {
                break;
            }
            if body.len() + read as usize > MAX_BYTES || started.elapsed() > Duration::from_secs(25)
            {
                return Err("Discord catalog exceeded the download limit".into());
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn freshness_expires_and_rejects_future_timestamps() {
        let now = SystemTime::UNIX_EPOCH + FRESH_FOR * 2;
        assert!(is_fresh(
            Some(now - FRESH_FOR + Duration::from_secs(1)),
            now
        ));
        assert!(!is_fresh(Some(now - FRESH_FOR), now));
        assert!(!is_fresh(Some(now + Duration::from_secs(1)), now));
        assert!(!is_fresh(None, now));
    }

    #[test]
    fn successful_refresh_extends_freshness_and_offline_preserves_cache() {
        let dir = nexory_core::unique_path(&std::env::temp_dir(), "nexory-catalog", "dir");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("games.json");
        refresh_cache(&path, || Ok(BTreeMap::new())).unwrap();
        let stored = fs::read(&path).unwrap();
        let old = SystemTime::now() - FRESH_FOR * 2;
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
        let old = load(&path).unwrap().1;
        assert!(refresh_cache(&path, || Err("offline".into())).is_err());
        assert_eq!(load(&path).unwrap().1, old);
        refresh_cache(&path, || Ok(BTreeMap::new())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), stored);
        assert!(is_fresh(load(&path).unwrap().1, SystemTime::now()));
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn refresh_filters_launchers_ambiguity_and_non_windows_entries() {
        let games = parse(br#"[
            {"name":"New game","executables":[{"os":"win32","name":"Bin/New.EXE"},{"os":"win32","name":"start.exe","is_launcher":true},{"os":"linux","name":"Linux.exe"}]},
            {"name":"One","executables":[{"os":"win32","name":"shared.exe"}]},
            {"name":"Two","executables":[{"os":"win32","name":"shared.exe"}]}
        ]"#).unwrap();
        assert_eq!(
            games,
            BTreeMap::from([("bin/new.exe".into(), "New game".into())])
        );
    }

    #[test]
    fn bundled_tsv_binary_search_finds_edges_and_rejects_missing() {
        assert_eq!(
            bundled_title("-arcane raise-/game.exe"),
            Some("Arcane Raise")
        );
        assert_eq!(
            bundled_title("100 doors games - escape from school/escapefromschool.exe"),
            Some("100 Doors Games: Escape from School")
        );
        assert_eq!(bundled_title("definitely-not-a-game/nope.exe"), None);
        assert_eq!(bundled_title(""), None);
        let crlf = "a.exe\tAlpha\r\nb.exe\tBeta\r\nc.exe\tGamma\r\n";
        assert_eq!(search_tsv(crlf, "a.exe"), Some("Alpha"));
        assert_eq!(search_tsv(crlf, "b.exe"), Some("Beta"));
        assert_eq!(search_tsv(crlf, "c.exe"), Some("Gamma"));
        assert_eq!(search_tsv(crlf, "d.exe"), None);
    }
}
