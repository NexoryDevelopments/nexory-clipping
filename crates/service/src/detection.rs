use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::fs;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

use nexory_core::{Result, atomic_create, atomic_write, unique_path};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM,
    WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PWSTR;

const EMPTY_HWND: usize = usize::MAX;

#[derive(Clone, Default)]
pub struct Foreground(Arc<ForegroundState>);

struct ForegroundState {
    latest: AtomicUsize,
    recorder: OnceLock<thread::Thread>,
}

impl Default for ForegroundState {
    fn default() -> Self {
        Self {
            latest: AtomicUsize::new(EMPTY_HWND),
            recorder: OnceLock::new(),
        }
    }
}

impl Foreground {
    pub fn publish(&self, hwnd: usize) {
        self.0.latest.store(hwnd, Ordering::Release);
        if let Some(recorder) = self.0.recorder.get() {
            recorder.unpark();
        }
    }

    pub fn wake_recorder(&self, recorder: thread::Thread) {
        let _ = self.0.recorder.set(recorder);
    }

    pub fn take(&self) -> Option<usize> {
        let hwnd = self.0.latest.swap(EMPTY_HWND, Ordering::AcqRel);
        (hwnd != EMPTY_HWND).then_some(hwnd)
    }
}

#[test]
fn audit_foreground_publication_wakes_idle_recorder() {
    use std::time::{Duration, Instant};

    let foreground = Foreground::default();
    let (ready, waiting) = mpsc::channel();
    let (result, receiver) = mpsc::channel();
    let recorder = foreground.clone();
    let thread = thread::spawn(move || {
        ready.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            if let Some(hwnd) = recorder.take() {
                result.send(hwnd).unwrap();
                break;
            }
        }
    });
    foreground.wake_recorder(thread.thread().clone());
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    foreground.publish(42);
    let observed = receiver.recv_timeout(Duration::from_secs(2));
    thread.join().unwrap();
    assert_eq!(observed.unwrap(), 42);
}

thread_local! {
    static FOREGROUND: RefCell<Option<(HWINEVENTHOOK, Foreground)>> = const { RefCell::new(None) };
}

// Out-of-context callbacks run on the registering GUI thread. Keep them free of I/O.
pub struct ForegroundHook {
    id: u32,
    thread: Option<JoinHandle<()>>,
}

impl ForegroundHook {
    pub fn start(sender: Foreground) -> Result<Self> {
        let (ready, receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("nexory-foreground".into())
            .spawn(move || {
                let mut message = MSG::default();
                unsafe {
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                }
                if let Err(error) = hook(sender) {
                    let _ = ready.send(Err(error));
                    return;
                }
                let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
                unsafe {
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        DispatchMessageW(&message);
                    }
                }
                unhook();
            })?;
        Ok(Self {
            id: receiver.recv()??,
            thread: Some(thread),
        })
    }
}

impl Drop for ForegroundHook {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn hook(sender: Foreground) -> Result<()> {
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        return Err(windows::core::Error::from_thread().into());
    }
    sender.publish(unsafe { GetForegroundWindow() }.0 as usize);
    FOREGROUND.with(|slot| *slot.borrow_mut() = Some((hook, sender)));
    Ok(())
}

fn unhook() {
    FOREGROUND.with(|slot| {
        if let Some((hook, _)) = slot.borrow_mut().take() {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    });
}

unsafe extern "system" fn foreground(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    FOREGROUND.with(|slot| {
        if let Some((_, sender)) = slot.borrow().as_ref() {
            sender.publish(hwnd.0 as usize);
        }
    });
}

#[derive(Clone)]
pub struct Game {
    pub pid: u32,
    pub created: u64,
    pub hwnd: usize,
    pub name: String,
    path: String,
    automatic: bool,
    title_match: bool,
}

impl Game {
    pub fn executable(&self) -> &str {
        Path::new(&self.path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&self.path)
    }
}

#[derive(Default)]
pub struct Detector {
    processes: HashMap<(u32, u64), Evidence>,
}

#[derive(Default)]
struct Evidence {
    path: String,
    normalized_path: String,
    name: String,
    skip: bool,
    catalog_cache: Option<(u64, Option<String>)>,
}

impl Detector {
    pub fn inspect(&mut self, raw: usize, override_title: &str) -> Option<Game> {
        let hwnd = HWND(raw as *mut c_void);
        let mut pid = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if raw == 0
            || pid == 0
            || pid == std::process::id()
            || !unsafe { IsWindowVisible(hwnd).as_bool() }
        {
            return None;
        }
        let process = Process::open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
        let created = process.created().ok()?;
        if self.processes.len() >= 64 && !self.processes.contains_key(&(pid, created)) {
            self.processes.clear();
        }
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.processes.entry((pid, created))
        {
            entry.insert(evidence(&process.path().ok()?));
        }
        let evidence = self.processes.get_mut(&(pid, created))?;
        if evidence.skip {
            return None;
        }
        let title_match = if override_title.is_empty() {
            false
        } else {
            let needed = unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize + 1;
            if needed <= 256 {
                let mut stack = [0u16; 256];
                let length = unsafe { GetWindowTextW(hwnd, &mut stack[..needed]) }.max(0) as usize;
                String::from_utf16_lossy(&stack[..length]) == override_title
            } else {
                let mut text = vec![0u16; needed];
                let length = unsafe { GetWindowTextW(hwnd, &mut text) }.max(0) as usize;
                String::from_utf16_lossy(&text[..length]) == override_title
            }
        };
        let generation = crate::catalog::generation();
        let catalog = match &evidence.catalog_cache {
            Some((cached_gen, title)) if *cached_gen == generation => title.clone(),
            _ => {
                let title = crate::catalog::title(&evidence.normalized_path);
                evidence.catalog_cache = Some((generation, title.clone()));
                title
            }
        };
        Some(Game {
            pid,
            created,
            hwnd: raw,
            automatic: catalog.is_some(),
            name: catalog.unwrap_or_else(|| evidence.name.clone()),
            path: evidence.path.clone(),
            title_match,
        })
    }
}

fn evidence(path: &Path) -> Evidence {
    let key = path.to_string_lossy().to_lowercase();
    let normalized_path = key.replace('\\', "/");
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let skip = matches!(
        stem.to_ascii_lowercase().as_str(),
        "explorer"
            | "shellexperiencehost"
            | "startmenuexperiencehost"
            | "searchhost"
            | "lockapp"
            | "systemsettings"
            | "textinputhost"
    );
    Evidence {
        path: key,
        normalized_path,
        name: stem.into_owned(),
        skip,
        catalog_cache: None,
    }
}
pub struct Rules {
    file: PathBuf,
    apps: BTreeMap<String, bool>,
    recovery_required: bool,
}

impl Rules {
    pub fn load(file: PathBuf) -> (Self, Option<String>) {
        let (apps, problem) = match read_rules(&file).and_then(|bytes| parse_rules(&bytes)) {
            Ok(apps) => (apps, None),
            Err(error) => (
                BTreeMap::new(),
                Some(format!(
                    "Automatic capture rules could not be read from {}: {error}. Choose Add Game or set a capture rule to recover.",
                    file.display()
                )),
            ),
        };
        let recovery_required = problem.is_some();
        (
            Self {
                file,
                apps,
                recovery_required,
            },
            problem,
        )
    }

    pub fn accepts(&self, game: &Game, override_title: &str) -> bool {
        if self.recovery_required {
            return false;
        }
        self.apps
            .get(&game.path)
            .copied()
            .unwrap_or(if override_title.is_empty() {
                game.automatic
            } else {
                game.title_match
            })
    }

    pub fn save(&mut self, game: &Game, allow: bool) -> Result<()> {
        let mut next = if self.recovery_required {
            let contents = read_rules(&self.file)?;
            match parse_rules(&contents) {
                Ok(apps) => apps,
                Err(_) => {
                    let root = self
                        .file
                        .parent()
                        .ok_or("Rules file has no parent directory")?;
                    let backup = unique_path(root, "games", "toml.corrupt");
                    atomic_create(&backup, &contents)?;
                    eprintln!(
                        "Preserved the previous capture rules in {}",
                        backup.display()
                    );
                    BTreeMap::new()
                }
            }
        } else {
            self.apps.clone()
        };
        next.insert(game.path.clone(), allow);
        atomic_write(&self.file, toml::to_string_pretty(&next)?.as_bytes())?;
        self.apps = next;
        self.recovery_required = false;
        Ok(())
    }
}

fn read_rules(file: &Path) -> Result<Vec<u8>> {
    match fs::read(file) {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn parse_rules(contents: &[u8]) -> Result<BTreeMap<String, bool>> {
    Ok(toml::from_str(std::str::from_utf8(contents)?)?)
}

struct Process(HANDLE);
impl Process {
    fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> windows::core::Result<Self> {
        unsafe { Ok(Self(OpenProcess(access, false, pid)?)) }
    }
    fn created(&self) -> windows::core::Result<u64> {
        let mut times = [FILETIME::default(); 4];
        let [created, exit, kernel, user] = &mut times;
        unsafe {
            GetProcessTimes(self.0, created, exit, kernel, user)?;
        }
        Ok(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }
    fn path(&self) -> windows::core::Result<PathBuf> {
        let mut stack = [0u16; 512];
        let mut length = stack.len() as u32;
        match unsafe {
            QueryFullProcessImageNameW(
                self.0,
                PROCESS_NAME_WIN32,
                PWSTR(stack.as_mut_ptr()),
                &mut length,
            )
        } {
            Ok(()) => return Ok(std::ffi::OsString::from_wide(&stack[..length as usize]).into()),
            Err(error) if error.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() => {
                return Err(error);
            }
            Err(_) => {}
        }
        let mut heap = vec![0u16; 32768];
        let mut length = heap.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                self.0,
                PROCESS_NAME_WIN32,
                PWSTR(heap.as_mut_ptr()),
                &mut length,
            )?;
        }
        Ok(std::ffi::OsString::from_wide(&heap[..length as usize]).into())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

unsafe extern "system" fn unpark_on_wait(context: *mut c_void, _timed_out: bool) {
    if !context.is_null() {
        // SAFETY: `context` stays valid until `UnregisterWaitEx(..., INVALID_HANDLE_VALUE)` completes in `Drop`.
        unsafe {
            (*context.cast::<thread::Thread>()).unpark();
        }
    }
}

pub struct ProcessWait {
    process: Process,
    wait_handle: Option<HANDLE>,
    wake_ctx: Option<Box<thread::Thread>>,
}

impl ProcessWait {
    pub fn start(game: &Game) -> Result<Self> {
        let process = Process::open(
            game.pid,
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
        )?;
        if process.created()? != game.created {
            return Err("Game process exited".into());
        }
        Ok(Self {
            process,
            wait_handle: None,
            wake_ctx: None,
        })
    }

    pub fn start_with_wake(game: &Game, wake: thread::Thread) -> Result<Self> {
        let mut wait = Self::start(game)?;
        let mut wake_ctx = Box::new(wake);
        let mut wait_handle = HANDLE::default();
        let registered = unsafe {
            RegisterWaitForSingleObject(
                &mut wait_handle,
                wait.process.0,
                Some(unpark_on_wait),
                Some((&raw mut *wake_ctx).cast()),
                INFINITE,
                WT_EXECUTEONLYONCE,
            )
        };
        if registered.is_ok() {
            wait.wait_handle = Some(wait_handle);
            wait.wake_ctx = Some(wake_ctx);
        }
        Ok(wait)
    }

    pub fn is_event_driven(&self) -> bool {
        self.wait_handle.is_some()
    }

    pub fn exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for ProcessWait {
    fn drop(&mut self) {
        if let Some(wait_handle) = self.wait_handle.take() {
            // SAFETY: `INVALID_HANDLE_VALUE` blocks until any in-flight callback finishes,
            // guaranteeing `wake_ctx` is no longer accessed before it is dropped.
            unsafe {
                let _ = UnregisterWaitEx(wait_handle, Some(INVALID_HANDLE_VALUE));
            }
        }
        drop(self.wake_ctx.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_rules_pause_detection_and_preserve_the_original_on_recovery() {
        let root = unique_path(&std::env::temp_dir(), "nexory-rules", "test");
        fs::create_dir(&root).unwrap();
        let path = root.join("games.toml");
        let broken = b"bad = [";
        fs::write(&path, broken).unwrap();
        let game = Game {
            hwnd: 0,
            pid: 1,
            created: 1,
            path: "c:\\game.exe".into(),
            name: "Game".into(),
            automatic: true,
            title_match: true,
        };
        let (mut rules, problem) = Rules::load(path.clone());
        assert!(problem.is_some());
        assert!(!rules.accepts(&game, ""));
        assert_eq!(fs::read(&path).unwrap(), broken);
        rules.save(&game, true).unwrap();
        let (saved, problem) = Rules::load(path);
        assert!(problem.is_none());
        assert!(saved.accepts(&game, ""));
        let backup = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "corrupt"))
            .unwrap();
        assert_eq!(fs::read(&backup).unwrap(), broken);
        fs::remove_file(backup).unwrap();
        fs::remove_file(root.join("games.toml")).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn recognizes_catalog_games_and_leaves_unknown_apps_unmatched() {
        assert_eq!(
            crate::catalog::title("c:/roblox/robloxplayerbeta.exe"),
            Some("ROBLOX".into())
        );
        assert_eq!(
            crate::catalog::title("c:/example/_retail_/wow.exe"),
            Some("World of Warcraft".into())
        );
        assert_eq!(
            crate::catalog::title("c:/example/not-robloxplayerbeta.exe"),
            None
        );
        assert_eq!(
            crate::catalog::title("c:/example/robloxplayerinstaller.exe"),
            None
        );
    }
}
