use std::ffi::{OsString, c_void};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nexory_core::{Action, Config, Hotkeys, ReplayShortcut, Result};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING,
    ERROR_PIPE_NOT_CONNECTED, FILETIME, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
    WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_QUERY,
    TOKEN_USER, TokenElevation, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, PIPE_NOWAIT, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT, PeekNamedPipe, SetNamedPipeHandleState,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessId, GetProcessTimes, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::core::{HRESULT, HSTRING, PWSTR, w};

const POLL: Duration = Duration::from_millis(100);
// Pipe reads poll for data so cancellation stays responsive without overlapped I/O.
const PIPE_POLL: Duration = Duration::from_millis(10);
const CONFIG_LIMIT: usize = 4096;
const PIPE_BUFFER: u32 = 8192;

#[derive(Default)]
pub struct Attempt {
    pub cancelled: AtomicBool,
    pub owns_hotkeys: AtomicBool,
}

pub enum SessionEnd {
    Declined,
    Closed,
}

pub struct Process(OwnedHandle);

impl Process {
    pub fn open(pid: u32) -> Result<Self> {
        // SAFETY: Only query/synchronization rights are requested. OpenProcess returns ownership.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )?
        };
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle.0) }))
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    pub fn alive(&self) -> bool {
        // SAFETY: The owned process handle remains open for the call.
        unsafe { WaitForSingleObject(self.handle(), 0) == WAIT_TIMEOUT }
    }

    pub fn created(&self) -> Result<u64> {
        let mut times = [FILETIME::default(); 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: The process is open, and the four FILETIME outputs do not alias.
        unsafe { GetProcessTimes(self.handle(), created, exited, kernel, user)? };
        Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }

    pub fn elevated(&self) -> Result<bool> {
        let mut token = HANDLE::default();
        // SAFETY: OpenProcessToken writes a valid owned token on success.
        unsafe { OpenProcessToken(self.handle(), TOKEN_QUERY, &mut token)? };
        let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
        let mut elevation = TOKEN_ELEVATION::default();
        let mut written = 0;
        // SAFETY: The initialized buffer is the correct size for TokenElevation.
        unsafe {
            GetTokenInformation(
                HANDLE(token.as_raw_handle()),
                TokenElevation,
                Some((&raw mut elevation).cast()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut written,
            )?;
        }
        Ok(elevation.TokenIsElevated != 0)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bindings {
    hotkeys: [String; 4],
    extra_replays: Vec<ReplayShortcut>,
    #[serde(default)]
    recording_hotkeys: Vec<String>,
    screenshots_enabled: bool,
    snipping_enabled: bool,
    recording_enabled: bool,
}

impl From<&Config> for Bindings {
    fn from(config: &Config) -> Self {
        Self {
            hotkeys: config.hotkeys.clone(),
            extra_replays: config.extra_replays.clone(),
            recording_hotkeys: config.recording_hotkeys.clone(),
            screenshots_enabled: config.screenshots_enabled,
            snipping_enabled: config.snipping_enabled,
            recording_enabled: config.recording_enabled,
        }
    }
}

impl Bindings {
    fn config(self) -> Result<Config> {
        if self.extra_replays.len() > 8
            || self
                .extra_replays
                .iter()
                .any(|shortcut| !(1..=600).contains(&shortcut.seconds))
        {
            return Err("Invalid replay shortcuts".into());
        }
        if self.recording_hotkeys.len() > Config::MAX_RECORDING_HOTKEYS {
            return Err("Too many monitor shortcuts.".into());
        }
        Ok(Config {
            hotkeys: self.hotkeys,
            extra_replays: self.extra_replays,
            recording_hotkeys: self.recording_hotkeys,
            screenshots_enabled: self.screenshots_enabled,
            snipping_enabled: self.snipping_enabled,
            recording_enabled: self.recording_enabled,
            ..Config::default()
        })
    }

    fn decode(&self, value: u32) -> Option<Action> {
        match value {
            1 => Some(Action::Clip),
            2 if self.screenshots_enabled => Some(Action::Screenshot),
            3 if self.snipping_enabled => Some(Action::Snip),
            4 if self.recording_enabled => Some(Action::Record),
            2001..=2064
                if self.recording_enabled
                    && self
                        .recording_hotkeys
                        .get((value - 2001) as usize)
                        .is_some_and(|key| !key.is_empty()) =>
            {
                Some(Action::RecordDisplay((value - 2000) as usize))
            }
            1001..=1600
                if self
                    .extra_replays
                    .iter()
                    .any(|replay| !replay.hotkey.is_empty() && replay.seconds == value - 1000) =>
            {
                Some(Action::Replay(value - 1000))
            }
            _ => None,
        }
    }
}

fn encode(action: Action) -> u32 {
    match action {
        Action::Clip => 1,
        Action::Screenshot => 2,
        Action::Snip => 3,
        Action::Record => 4,
        Action::Replay(seconds) => 1000 + seconds,
        Action::RecordDisplay(number) => 2000 + number as u32,
    }
}

fn launch(args: &str) -> Result<Option<Process>> {
    let exe = HSTRING::from(std::env::current_exe()?.as_os_str());
    let args = HSTRING::from(args);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(exe.as_ptr()),
        lpParameters: windows::core::PCWSTR(args.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: The strings and structure remain valid for ShellExecuteEx. COM is balanced on this thread.
    let result = unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = ShellExecuteExW(&mut info);
        CoUninitialize();
        result
    };
    match result {
        Ok(()) if !info.hProcess.is_invalid() => Ok(Some(Process(unsafe {
            OwnedHandle::from_raw_handle(info.hProcess.0)
        }))),
        Ok(()) => Err("Windows did not return a hotkey helper process".into()),
        Err(error) if error.code() == HRESULT::from_win32(1223) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct LocalMemory(*mut c_void);

impl Drop for LocalMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: The pointer was allocated by a Win32 API documented to require LocalFree.
            unsafe { LocalFree(Some(HLOCAL(self.0))) };
        }
    }
}

fn random_id() -> Result<String> {
    let mut random = [0; 16];
    // SAFETY: This initialized buffer is exclusively writable during the call.
    unsafe { BCryptGenRandom(None, &mut random, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok()? };
    Ok(crate::upload::hex(&random))
}

fn valid_pipe_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn pipe_name(id: &str) -> HSTRING {
    HSTRING::from(format!(r"\\.\pipe\nexory-hotkeys-{id}"))
}

fn user_sid() -> Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: The current-process pseudo handle is always valid; the token is owned on success.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)? };
    let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let token = HANDLE(token.as_raw_handle());
    let mut size = 0;
    // SAFETY: A size query with no buffer only writes the required length.
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut size) };
    // u64 storage keeps TOKEN_USER and its SID pointer aligned.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    // SAFETY: The buffer holds `size` writable bytes.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        )?
    };
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut text = PWSTR::null();
    // SAFETY: The SID points into `buffer`, which outlives the call; the string is LocalFree'd.
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text)? };
    let _text = LocalMemory(text.0.cast());
    Ok(unsafe { text.to_string()? })
}

// Protected DACL: only Administrators and the exact current user may open the pipe.
fn pipe_sddl() -> Result<String> {
    Ok(format!("D:P(A;;GRGW;;;BA)(A;;GRGW;;;{})", user_sid()?))
}

struct Pipe(OwnedHandle);

impl Pipe {
    fn create(id: &str) -> Result<Self> {
        let sddl = HSTRING::from(pipe_sddl()?);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: The SDDL string is valid; the descriptor is LocalFree'd by the guard.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &sddl,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?
        };
        let _descriptor = LocalMemory(descriptor.0);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        // PIPE_NOWAIT only while listening, so ConnectNamedPipe can poll for cancellation.
        // SAFETY: The name and security attributes stay valid for the call.
        let handle = unsafe {
            CreateNamedPipeW(
                &pipe_name(id),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                PIPE_BUFFER,
                PIPE_BUFFER,
                0,
                Some(&attributes),
            )
        };
        if handle.is_invalid() {
            return Err(windows::core::Error::from_thread().into());
        }
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle.0) }))
    }

    fn open(id: &str, server: u32) -> Result<Self> {
        if !valid_pipe_id(id) {
            return Err("Invalid relay pipe".into());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let handle = loop {
            // SAFETY: The pipe name is valid; Identification level stops the server impersonating us.
            match unsafe {
                CreateFileW(
                    &pipe_name(id),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    None,
                )
            } {
                Ok(handle) => break handle,
                Err(error)
                    if error.code() == ERROR_PIPE_BUSY.to_hresult()
                        && Instant::now() < deadline =>
                {
                    std::thread::sleep(PIPE_POLL);
                }
                Err(error) => return Err(error.into()),
            }
        };
        let pipe = Self(unsafe { OwnedHandle::from_raw_handle(handle.0) });
        let mut pid = 0;
        // SAFETY: The pipe handle is open and `pid` is writable.
        unsafe { GetNamedPipeServerProcessId(pipe.raw(), &mut pid)? };
        if pid != server {
            return Err("The hotkey relay pipe belongs to another process".into());
        }
        Ok(pipe)
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    /// Waits for the exact expected peer. Returns false when `live` ends first.
    fn accept(&self, peer: (u32, u64), deadline: Instant, live: &dyn Fn() -> bool) -> Result<bool> {
        loop {
            if !live() {
                return Ok(false);
            }
            if Instant::now() >= deadline {
                return Err("Hotkey helper did not connect".into());
            }
            // SAFETY: The pipe handle is open; nonblocking mode makes this return at once.
            let connected = match unsafe { ConnectNamedPipe(self.raw(), None) } {
                Ok(()) => true,
                Err(error) if error.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                Err(error) if error.code() == ERROR_NO_DATA.to_hresult() => {
                    unsafe { DisconnectNamedPipe(self.raw())? };
                    false
                }
                Err(error) if error.code() == ERROR_PIPE_LISTENING.to_hresult() => false,
                Err(error) => return Err(error.into()),
            };
            if connected {
                let mut pid = 0;
                // SAFETY: The pipe is connected and `pid` is writable.
                unsafe { GetNamedPipeClientProcessId(self.raw(), &mut pid)? };
                if peer_matches(pid, peer) {
                    // SAFETY: The server handle has full access to its own pipe.
                    unsafe {
                        SetNamedPipeHandleState(
                            self.raw(),
                            Some(&(PIPE_READMODE_BYTE | PIPE_WAIT)),
                            None,
                            None,
                        )?
                    };
                    return Ok(true);
                }
                // Never talk to any process other than the helper this session launched.
                unsafe { DisconnectNamedPipe(self.raw())? };
            }
            std::thread::sleep(PIPE_POLL);
        }
    }

    /// Returns None once the other end has closed.
    fn available(&self) -> Result<Option<u32>> {
        let mut available = 0;
        // SAFETY: Peeking without a buffer only writes the available byte count.
        match unsafe { PeekNamedPipe(self.raw(), None, 0, None, Some(&mut available), None) } {
            Ok(()) => Ok(Some(available)),
            Err(error)
                if [ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, ERROR_NO_DATA]
                    .iter()
                    .any(|code| error.code() == code.to_hresult()) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Fills `buffer`. Returns false when the pipe closes or `live` ends first.
    fn read_exact(
        &self,
        buffer: &mut [u8],
        deadline: Option<Instant>,
        live: &dyn Fn() -> bool,
    ) -> Result<bool> {
        let mut offset = 0;
        while offset < buffer.len() {
            let Some(available) = self.available()? else {
                return Ok(false);
            };
            if available > 0 {
                let end = buffer.len().min(offset + available as usize);
                let mut read = 0;
                // SAFETY: Data is waiting, so this blocking read returns at once.
                unsafe {
                    ReadFile(
                        self.raw(),
                        Some(&mut buffer[offset..end]),
                        Some(&mut read),
                        None,
                    )?
                };
                offset += read as usize;
                continue;
            }
            if !live() {
                return Ok(false);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err("The hotkey relay timed out".into());
            }
            std::thread::sleep(PIPE_POLL);
        }
        Ok(true)
    }

    fn write_all(&self, bytes: &[u8]) -> Result<()> {
        let mut written = 0;
        // SAFETY: The pipe is in blocking byte mode and the buffer outlives the call.
        unsafe { WriteFile(self.raw(), Some(bytes), Some(&mut written), None)? };
        if written as usize != bytes.len() {
            return Err("The hotkey relay closed during a write".into());
        }
        Ok(())
    }
}

// The helper handle stays open for the session, so its PID cannot be reused meanwhile.
fn peer_matches(pid: u32, (expected_pid, expected_created): (u32, u64)) -> bool {
    pid == expected_pid
        && Process::open(pid)
            .and_then(|process| process.created())
            .is_ok_and(|created| created == expected_created)
}

pub fn run(
    game: &Process,
    game_pid: u32,
    game_created: u64,
    attempt: &Attempt,
    claim: impl FnOnce() -> Result<Bindings>,
    ready: impl FnOnce(),
    action: impl Fn(Action),
) -> Result<SessionEnd> {
    let pipe_id = random_id()?;
    let pipe = Pipe::create(&pipe_id)?;
    let parent = std::process::id();
    let parent_created = Process::open(parent)?.created()?;
    let args =
        format!("--hotkey-helper {parent} {parent_created} {game_pid} {game_created} {pipe_id}");
    let Some(child) = launch(&args)? else {
        return Ok(SessionEnd::Declined);
    };
    // SAFETY: The ShellExecuteEx process handle is owned for the duration of the relay.
    let helper = (unsafe { GetProcessId(child.handle()) }, child.created()?);
    let game_live = || !attempt.cancelled.load(Ordering::Acquire) && game.alive();
    let live = || game_live() && child.alive();
    let end = || -> Result<()> {
        if game_live() {
            return Err("The elevated hotkey helper disconnected".into());
        }
        Ok(())
    };
    let result = (|| -> Result<()> {
        if !pipe.accept(helper, Instant::now() + Duration::from_secs(5), &live)? || !live() {
            return end();
        }
        let bindings = claim()?;
        send_bindings(&pipe, &bindings)?;
        ready();
        let mut frame = [0; 4];
        while pipe.read_exact(&mut frame, None, &live)? {
            if let Some(key) = bindings.decode(u32::from_le_bytes(frame))
                && live()
            {
                action(key);
            }
        }
        end()
    })();
    drop(pipe);
    // SAFETY: The pipe has closed. Wait briefly for the owned helper to unregister its shortcuts.
    unsafe { WaitForSingleObject(child.handle(), 2500) };
    result.map(|()| SessionEnd::Closed)
}

fn send_bindings(pipe: &Pipe, bindings: &Bindings) -> Result<()> {
    let config = serde_json::to_vec(bindings)?;
    if config.len() > CONFIG_LIMIT {
        return Err("Hotkey configuration is too large".into());
    }
    pipe.write_all(&(config.len() as u16).to_le_bytes())?;
    pipe.write_all(&config)?;
    let mut confirmation = [0];
    if !pipe.read_exact(
        &mut confirmation,
        Some(Instant::now() + Duration::from_secs(2)),
        &|| true,
    )? {
        return Err("The hotkey helper closed before registering shortcuts".into());
    }
    if confirmation != [1] {
        return Err("Hotkey helper could not register the shortcuts".into());
    }
    Ok(())
}

/// Returns None when `live` ends or the parent closes the pipe before sending bindings.
fn receive_bindings(pipe: &Pipe, live: &dyn Fn() -> bool) -> Result<Option<Bindings>> {
    let deadline = Some(Instant::now() + Duration::from_secs(3));
    let mut size = [0; 2];
    if !pipe.read_exact(&mut size, deadline, live)? {
        return Ok(None);
    }
    let size = usize::from(u16::from_le_bytes(size));
    if size > CONFIG_LIMIT {
        return Err("Hotkey configuration is too large".into());
    }
    let mut bytes = vec![0; size];
    if !pipe.read_exact(&mut bytes, deadline, live)? {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub fn helper(args: &[OsString]) -> Result<()> {
    let [parent_pid, parent_created, game, game_created, pipe_id] = args else {
        return Err("Invalid hotkey helper arguments".into());
    };
    let parent_pid = parent_pid.to_str().ok_or("Invalid parent PID")?.parse()?;
    let parent = Process::open(parent_pid)?;
    let game = Process::open(game.to_str().ok_or("Invalid game PID")?.parse()?)?;
    let pipe_id = pipe_id.to_str().ok_or("Invalid relay pipe")?;
    if !valid_pipe_id(pipe_id)
        || !game.elevated()?
        || parent.created()?.to_string()
            != parent_created.to_str().ok_or("Invalid parent identity")?
        || game.created()?.to_string() != game_created.to_str().ok_or("Invalid game identity")?
    {
        return Err("Invalid hotkey helper session".into());
    }
    let pipe = Pipe::open(pipe_id, parent_pid)?;
    let live = || parent.alive() && game.alive();
    let Some(bindings) = receive_bindings(&pipe, &live)? else {
        return Ok(());
    };
    let config = bindings.config()?;
    if !live() {
        return Ok(());
    }
    let (send, receive) = mpsc::sync_channel(16);
    let hotkeys = Hotkeys::start(&config, true, move |action| {
        let _ = send.try_send(action);
    })?;
    pipe.write_all(&[1])?;
    while live() {
        match receive.recv_timeout(POLL) {
            Ok(action) => pipe.write_all(&encode(action).to_le_bytes())?,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        // The parent never writes after the bindings; any data or a close ends the session.
        if pipe.available()? != Some(0) {
            break;
        }
    }
    drop(hotkeys);
    Ok(())
}

#[test]
fn hotkey_pipe_is_user_only_and_first_instance() {
    let sddl = pipe_sddl().unwrap();
    assert!(sddl.starts_with("D:P(A;;GRGW;;;BA)(A;;GRGW;;;S-1-5-"));
    assert_eq!(sddl.matches("(A;").count(), 2);
    let id = random_id().unwrap();
    assert!(valid_pipe_id(&id));
    let _pipe = Pipe::create(&id).unwrap();
    // FILE_FLAG_FIRST_PIPE_INSTANCE: nobody can squat or add a second instance of our name.
    assert!(Pipe::create(&id).is_err());
    for bad in [
        "",
        "..\\..\\x",
        "0123456789abcdef0123456789abcdeg",
        "0123456789abcdef",
    ] {
        assert!(!valid_pipe_id(bad));
        assert!(Pipe::open(bad, std::process::id()).is_err());
    }
}

#[test]
fn hotkey_peer_must_match_pid_and_creation_time() {
    let pid = std::process::id();
    let created = Process::open(pid).unwrap().created().unwrap();
    assert!(peer_matches(pid, (pid, created)));
    assert!(!peer_matches(pid, (pid, created + 1)));
    assert!(!peer_matches(pid, (pid + 4, created)));
}

#[test]
fn hotkey_pipe_rejects_unexpected_clients() {
    let id = random_id().unwrap();
    let pipe = Pipe::create(&id).unwrap();
    let pid = std::process::id();
    let created = Process::open(pid).unwrap().created().unwrap();
    let client = Pipe::open(&id, pid).unwrap();
    let deadline = Instant::now() + Duration::from_millis(300);
    assert!(pipe.accept((pid, created + 1), deadline, &|| true).is_err());
    // The rejected client was disconnected and never receives data.
    assert_eq!(client.available().unwrap(), None);
    assert!(Pipe::open(&id, pid + 4).is_err());
}

#[test]
fn hotkey_pipe_handshake_relays_bindings_and_actions() {
    let id = random_id().unwrap();
    let pipe = Pipe::create(&id).unwrap();
    let pid = std::process::id();
    let created = Process::open(pid).unwrap().created().unwrap();
    let helper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        let pipe = Pipe::open(&id, pid).unwrap();
        let bindings = receive_bindings(&pipe, &|| true).unwrap().unwrap();
        assert!(bindings.config().is_ok());
        std::thread::sleep(Duration::from_millis(50));
        pipe.write_all(&[1]).unwrap();
        pipe.write_all(&encode(Action::Clip).to_le_bytes()).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    assert!(pipe.accept((pid, created), deadline, &|| true).unwrap());
    let bindings = Bindings::from(&Config::default());
    send_bindings(&pipe, &bindings).unwrap();
    let mut frame = [0; 4];
    assert!(
        pipe.read_exact(&mut frame, Some(deadline), &|| true)
            .unwrap()
    );
    assert!(matches!(
        bindings.decode(u32::from_le_bytes(frame)),
        Some(Action::Clip)
    ));
    helper.join().unwrap();
    assert!(
        !pipe
            .read_exact(&mut frame, Some(deadline), &|| true)
            .unwrap()
    );
}

#[test]
fn elevated_hotkey_relay_accepts_only_configured_actions() {
    let config = Config {
        recording_enabled: false,
        extra_replays: vec![ReplayShortcut {
            hotkey: "Ctrl+F7".into(),
            seconds: 30,
        }],
        ..Config::default()
    };
    let bindings = Bindings::from(&config);
    assert!(matches!(
        bindings.decode(encode(Action::Clip)),
        Some(Action::Clip)
    ));
    assert!(matches!(
        bindings.decode(encode(Action::Replay(30))),
        Some(Action::Replay(30))
    ));
    assert!(bindings.decode(encode(Action::Replay(31))).is_none());
    assert!(bindings.decode(encode(Action::Record)).is_none());
    assert!(bindings.decode(u32::MAX).is_none());
}

#[test]
fn monitor_shortcuts_round_trip_and_keep_the_windows_display_number() {
    let mut config = Config {
        recording_enabled: true,
        recording_hotkeys: vec![String::new(), String::new(), "Ctrl+Alt+3".into()],
        ..Config::default()
    };
    let saved = toml::to_string(&config).unwrap();
    let loaded: Config = toml::from_str(&saved).unwrap();
    assert_eq!(loaded.recording_hotkeys, config.recording_hotkeys);
    let shortcut = encode(Action::RecordDisplay(3));
    let bindings = Bindings::from(&loaded);
    assert!(matches!(
        bindings.decode(shortcut),
        Some(Action::RecordDisplay(3))
    ));
    assert!(bindings.decode(encode(Action::RecordDisplay(2))).is_none());
    config.recording_enabled = false;
    assert!(Bindings::from(&config).decode(shortcut).is_none());
}
