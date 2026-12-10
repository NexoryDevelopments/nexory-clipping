use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use nexory_encode::{ComGuard, TICKS, qpc_now};
use windows::Win32::Foundation::{CloseHandle, E_NOINTERFACE, E_POINTER, HANDLE, S_OK};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

use crate::wasapi::WakeEvent;
use crate::{PCM_RATE, Pcm, Result};

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn audio_session_pids(include_names: bool) -> Result<BTreeMap<u32, (bool, Option<String>)>> {
    let _com = ComGuard::init_mta()?;
    let current_pid = unsafe { GetCurrentProcessId() };
    let mut sessions_by_pid: BTreeMap<u32, (bool, Option<String>)> = BTreeMap::new();
    // SAFETY: COM is initialized for this thread. Windows owns the session interfaces
    // and each returned display name is freed with CoTaskMemFree.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for index in 0..devices.GetCount()? {
            let sessions = devices
                .Item(index)
                .and_then(|device| {
                    device.Activate::<IAudioSessionManager2>(CLSCTX_INPROC_SERVER, None)
                })
                .and_then(|manager| manager.GetSessionEnumerator());
            let Ok(sessions) = sessions else { continue };
            for index in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(session) = sessions.GetSession(index) else {
                    continue;
                };
                let is_active = match session.GetState().ok() {
                    Some(state) if state == AudioSessionStateActive => true,
                    Some(state) if state == AudioSessionStateInactive => false,
                    _ => continue,
                };
                let Ok(control) = session.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                if control.IsSystemSoundsSession().0 == 0 {
                    continue;
                }
                let Ok(pid) = control.GetProcessId() else {
                    continue;
                };
                if pid == 0 || pid == current_pid {
                    continue;
                }
                let entry = sessions_by_pid.entry(pid).or_insert((false, None));
                entry.0 |= is_active;
                if include_names && entry.1.is_none() {
                    entry.1 = session.GetDisplayName().ok().and_then(|name| {
                        if name.is_null() {
                            return None;
                        }
                        let value = name.to_string().ok();
                        CoTaskMemFree(Some(name.0.cast()));
                        value.filter(|value| !value.trim().is_empty() && !value.starts_with('@'))
                    });
                }
            }
        }
    }
    Ok(sessions_by_pid)
}

pub fn running_audio_apps(names: &[&str], game_pid: Option<u32>) -> Result<Vec<(Vec<u32>, bool)>> {
    if names == ["auto-game"] {
        return Ok(vec![(game_pid.into_iter().collect(), false)]);
    }
    let session_pids = audio_session_pids(false).unwrap_or_default();
    let targets: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
    let processes = audio_processes(|name| targets.iter().any(|target| target == name))?;
    Ok(resolve_audio_routes(
        names,
        &processes,
        &session_pids,
        game_pid,
    ))
}

fn push_unique(pids: &mut Vec<u32>, pid: u32) {
    if !pids.contains(&pid) {
        pids.push(pid);
    }
}

fn resolve_audio_routes(
    names: &[&str],
    processes: &AudioProcesses,
    session_pids: &BTreeMap<u32, (bool, Option<String>)>,
    game_pid: Option<u32>,
) -> Vec<(Vec<u32>, bool)> {
    let targets: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
    let mut route_pids: Vec<Vec<u32>> = targets
        .iter()
        .map(|target| {
            if target == "auto-game" {
                game_pid.into_iter().collect()
            } else {
                processes.apps.get(target).cloned().unwrap_or_default()
            }
        })
        .collect();
    for &pid in session_pids.keys() {
        if pid == 0 {
            continue;
        }
        let mut matched = false;
        if let Some(exe) = processes.exes.get(&pid) {
            for (index, target) in targets.iter().enumerate() {
                if target != "auto-game" && exe == target {
                    push_unique(&mut route_pids[index], pid);
                    matched = true;
                }
            }
        }
        if matched || game_pid == Some(pid) {
            continue;
        }
        let mut child = pid;
        // Walk ancestors with a cycle guard so reparented/sandboxed utility audio processes
        // map back to their nearest selected app (or game) without stealing game children.
        for _ in 0..processes.parents.len() {
            let Some(&parent) = processes.parents.get(&child) else {
                break;
            };
            if parent == 0 || parent == pid {
                break;
            }
            if game_pid == Some(parent) {
                for (index, target) in targets.iter().enumerate() {
                    if target == "auto-game" {
                        push_unique(&mut route_pids[index], pid);
                    }
                }
                break;
            }
            if let Some(parent_exe) = processes.exes.get(&parent) {
                let mut ancestor_matched = false;
                for (index, target) in targets.iter().enumerate() {
                    if target != "auto-game" && parent_exe == target {
                        push_unique(&mut route_pids[index], pid);
                        ancestor_matched = true;
                    }
                }
                if ancestor_matched {
                    break;
                }
            }
            child = parent;
        }
    }
    audio_roots(
        route_pids.iter().map(Vec::as_slice).collect(),
        &processes.parents,
        game_pid,
    )
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlaybackApp {
    pub executable: String,
    pub label: String,
    pub active: bool,
}

fn collect_playback_apps(
    processes: &AudioProcesses,
    sessions: &BTreeMap<u32, (bool, Option<String>)>,
) -> Vec<PlaybackApp> {
    let mut by_exe: BTreeMap<String, Vec<u32>> = processes.apps.clone();
    for &pid in sessions.keys() {
        if pid == 0 {
            continue;
        }
        if let Some(exe) = processes.exes.get(&pid)
            && exe.ends_with(".exe")
        {
            push_unique(by_exe.entry(exe.clone()).or_default(), pid);
        }
    }
    let mut apps: Vec<_> = by_exe
        .into_iter()
        .filter_map(|(executable, pids)| {
            let mut active = false;
            let mut label = None;
            let mut matched = false;
            for pid in &pids {
                if let Some((is_active, display_name)) = sessions.get(pid) {
                    matched = true;
                    active |= *is_active;
                    if label.is_none() {
                        label = display_name.clone();
                    }
                }
            }
            if !matched {
                return None;
            }
            let label = label.unwrap_or_else(|| executable.trim_end_matches(".exe").to_owned());
            Some(PlaybackApp {
                executable,
                label,
                active,
            })
        })
        .collect();
    apps.sort_by_cached_key(|app| {
        (
            !app.active,
            app.label.to_lowercase(),
            app.executable.clone(),
        )
    });
    apps
}

pub fn playback_apps() -> Result<Vec<PlaybackApp>> {
    let sessions = audio_session_pids(true)?;
    let processes = audio_processes(|_| true)?;
    Ok(collect_playback_apps(&processes, &sessions))
}

// WASAPI loopback includes every descendant. Assign each tree to its outermost
// selected process, even when the intermediate ancestors aren't selected.
fn audio_roots(
    routes: Vec<&[u32]>,
    parents: &BTreeMap<u32, u32>,
    game: Option<u32>,
) -> Vec<(Vec<u32>, bool)> {
    // The built-in game route must keep its own tree even if a selected launcher is an ancestor.
    let mut game_ancestors = BTreeSet::new();
    if let Some(game) = game {
        let mut child = game;
        while let Some(&parent) = parents.get(&child) {
            if parent == 0 || parent == game || !game_ancestors.insert(parent) {
                break;
            }
            child = parent;
        }
    }
    let selected: BTreeSet<_> = routes
        .iter()
        .flat_map(|pids| pids.iter().copied())
        .filter(|pid| !game_ancestors.contains(pid))
        .collect();
    let mut assigned = BTreeSet::new();
    routes
        .into_iter()
        .map(|pids| {
            let suppressed =
                !pids.is_empty() && pids.iter().all(|pid| game_ancestors.contains(pid));
            let roots = pids
                .iter()
                .copied()
                .filter(|pid| {
                    if !selected.contains(pid) || !assigned.insert(*pid) {
                        return false;
                    }
                    let mut child = *pid;
                    // A stale PID in the snapshot can point back to a previous process.
                    for _ in 0..parents.len() {
                        let Some(&parent) = parents.get(&child) else {
                            break;
                        };
                        if parent == 0 || parent == *pid {
                            break;
                        }
                        if selected.contains(&parent) {
                            return false;
                        }
                        child = parent;
                    }
                    true
                })
                .collect();
            (roots, suppressed)
        })
        .collect()
}

#[test]
fn audit_audio_roots_deduplicate_across_routes_and_unselected_ancestors() {
    let parents = BTreeMap::from([(2, 1), (3, 2), (4, 3), (11, 10)]);
    let roots = audio_roots(vec![&[4, 11], &[1, 10], &[1, 20]], &parents, None);
    assert_eq!(
        roots,
        [(vec![], false), (vec![1, 10], false), (vec![20], false)]
    );
    let routes = audio_roots(vec![&[3], &[1], &[3, 4, 20]], &parents, Some(3));
    assert_eq!(
        routes,
        [(vec![3], false), (vec![], true), (vec![20], false)]
    );
}

#[test]
fn playback_apps_includes_inactive_sessions_and_sorts_active_first() {
    let processes = AudioProcesses {
        parents: BTreeMap::new(),
        exes: BTreeMap::from([
            (10, "spotify.exe".into()),
            (11, "spotify.exe".into()),
            (20, "discord.exe".into()),
            (30, "chrome.exe".into()),
            (40, "brave.exe".into()),
            (50, "alpha.exe".into()),
        ]),
        apps: BTreeMap::from([
            ("spotify.exe".into(), vec![10, 11]),
            ("discord.exe".into(), vec![20]),
            ("chrome.exe".into(), vec![30]),
            ("brave.exe".into(), vec![40]),
            // alpha.exe has no matching audio session and must be omitted
            ("alpha.exe".into(), vec![50]),
        ]),
    };
    let sessions = BTreeMap::from([
        (10, (false, None)),
        (11, (true, Some("Spotify".into()))),
        (20, (false, Some("Discord".into()))),
        (30, (true, Some("Chrome".into()))),
        (40, (false, Some("Browser".into()))),
    ]);
    let apps = collect_playback_apps(&processes, &sessions);
    assert_eq!(
        apps,
        vec![
            PlaybackApp {
                executable: "chrome.exe".into(),
                label: "Chrome".into(),
                active: true,
            },
            PlaybackApp {
                executable: "spotify.exe".into(),
                label: "Spotify".into(),
                active: true,
            },
            PlaybackApp {
                executable: "brave.exe".into(),
                label: "Browser".into(),
                active: false,
            },
            PlaybackApp {
                executable: "discord.exe".into(),
                label: "Discord".into(),
                active: false,
            },
        ]
    );
}

#[test]
fn resolve_audio_routes_recovers_orphaned_chromium_audio_service_without_doubling() {
    // 50 = explorer.exe
    // 100 = discord.exe (main), 101 = discord.exe (child renderer under 100)
    // 200 = discord.exe (orphaned AudioService whose intermediate parent 150 exited,
    //       and omitted from `apps` as if ProcessIdToSessionId failed)
    // 210 = discord.exe (sibling AudioService reparented under explorer 50)
    // 10 = steam.exe (launcher ancestor of game 30), 20 = steamwebhelper.exe (audio helper under 10)
    // 30 = game.exe (captured game), 40 = game_audio.exe (child audio process under 30)
    let processes = AudioProcesses {
        parents: BTreeMap::from([
            (100, 50),
            (101, 100),
            (200, 150),
            (210, 50),
            (10, 50),
            (20, 10),
            (30, 10),
            (40, 30),
        ]),
        exes: BTreeMap::from([
            (50, "explorer.exe".into()),
            (100, "discord.exe".into()),
            (101, "discord.exe".into()),
            (200, "discord.exe".into()),
            (210, "discord.exe".into()),
            (10, "steam.exe".into()),
            (20, "steamwebhelper.exe".into()),
            (30, "game.exe".into()),
            (40, "game_audio.exe".into()),
        ]),
        apps: BTreeMap::from([
            ("discord.exe".into(), vec![100, 101]),
            ("steam.exe".into(), vec![10]),
        ]),
    };
    let sessions = BTreeMap::from([
        (101, (true, Some("Discord".into()))),
        (200, (true, Some("Discord".into()))),
        (210, (false, None)),
        (20, (false, Some("Steam".into()))),
        (40, (true, Some("Game".into()))),
    ]);
    let routes = resolve_audio_routes(
        &["auto-game", "discord.exe", "steam.exe"],
        &processes,
        &sessions,
        Some(30),
    );
    assert_eq!(
        routes,
        vec![
            // Game tree deduplicates child 40 under game root 30.
            (vec![30], false),
            // Discord keeps main root 100 (deduplicating child 101) AND orphaned/sibling 200, 210.
            (vec![100, 200, 210], false),
            // Steam launcher 10 is suppressed as a game ancestor, while its non-game helper 20 is preserved.
            (vec![20], false),
        ]
    );
    // Without the sibling helper session, steam.exe remains suppressed as a game ancestor.
    let suppressed = resolve_audio_routes(
        &["auto-game", "steam.exe"],
        &processes,
        &BTreeMap::from([(40, (true, None))]),
        Some(30),
    );
    assert_eq!(suppressed, vec![(vec![30], false), (vec![], true)]);
}

#[derive(Default)]
struct AudioProcesses {
    parents: BTreeMap<u32, u32>,
    exes: BTreeMap<u32, String>,
    apps: BTreeMap<String, Vec<u32>>,
}

fn audio_processes(include: impl Fn(&str) -> bool) -> Result<AudioProcesses> {
    let mut processes = AudioProcesses::default();
    unsafe {
        let mut session = 0;
        let current_pid = GetCurrentProcessId();
        ProcessIdToSessionId(current_pid, &mut session)?;
        let snapshot = Handle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?);
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        Process32FirstW(snapshot.0, &mut entry)?;
        loop {
            let pid = entry.th32ProcessID;
            processes.parents.insert(pid, entry.th32ParentProcessID);
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase();
            if !name.is_empty() {
                processes.exes.insert(pid, name.clone());
            }
            if name.ends_with(".exe") && include(&name) && pid != current_pid {
                let mut process_session = 0;
                if ProcessIdToSessionId(pid, &mut process_session).is_ok()
                    && process_session == session
                {
                    processes.apps.entry(name).or_default().push(pid);
                }
            }
            if Process32NextW(snapshot.0, &mut entry).is_err() {
                break;
            }
        }
    }
    Ok(processes)
}

#[repr(C)]
struct Completion {
    vtable: *const IActivateAudioInterfaceCompletionHandler_Vtbl,
    refs: AtomicU32,
    complete: Arc<AtomicBool>,
    wake: Option<Arc<WakeEvent>>,
}

// The callback is agile. It only signals the recorder thread, which retrieves the COM result.
static COMPLETION_VTABLE: IActivateAudioInterfaceCompletionHandler_Vtbl =
    IActivateAudioInterfaceCompletionHandler_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: query_interface,
            AddRef: add_ref,
            Release: release,
        },
        ActivateCompleted: complete,
    };

unsafe extern "system" fn query_interface(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return E_POINTER;
    }
    unsafe {
        *out = std::ptr::null_mut();
        if [
            IUnknown::IID,
            IAgileObject::IID,
            IActivateAudioInterfaceCompletionHandler::IID,
        ]
        .contains(&*iid)
        {
            *out = this;
            add_ref(this);
            S_OK
        } else {
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    unsafe {
        (*this.cast::<Completion>())
            .refs
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    let this = this.cast::<Completion>();
    let remaining = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) - 1 };
    if remaining == 0 {
        unsafe {
            drop(Box::from_raw(this));
        }
    }
    remaining
}

unsafe extern "system" fn complete(this: *mut c_void, _: *mut c_void) -> HRESULT {
    let this = unsafe { &*this.cast::<Completion>() };
    this.complete.store(true, Ordering::Release);
    if let Some(wake) = &this.wake {
        wake.signal();
    }
    S_OK
}

pub struct ProcessAudio {
    state: State,
}

enum State {
    Pending {
        operation: IActivateAudioInterfaceAsyncOperation,
        complete: Arc<AtomicBool>,
        started: Instant,
    },
    Ready(Client),
}

const TIMESTAMP_ERROR_FALLBACK_THRESHOLD: u32 = 5;

#[derive(Debug, Default)]
struct ProcessTimestampState {
    expected_qpc: Option<i64>,
    extrapolate_qpc: Option<i64>,
    lost_timestamp: bool,
    bad_timestamp_packets: u32,
}

impl ProcessTimestampState {
    fn clear_extrapolation(&mut self) {
        self.extrapolate_qpc = None;
    }

    fn resolve(
        &mut self,
        frames: u32,
        raw_qpc: u64,
        timestamp_error: bool,
        discontinuity: bool,
        now_qpc: impl FnOnce() -> Option<i64>,
    ) -> Option<(i64, bool)> {
        if frames == 0 {
            return None;
        }
        let duration_ticks = (i128::from(frames) * i128::from(TICKS) / i128::from(PCM_RATE)) as i64;
        if !timestamp_error
            && raw_qpc != 0
            && let Ok(qpc) = i64::try_from(raw_qpc)
        {
            self.bad_timestamp_packets = 0;
            let discontinuous = discontinuity
                || self.lost_timestamp
                || self.expected_qpc.is_some_and(|expected| {
                    qpc.abs_diff(expected) > (2 * TICKS / i64::from(PCM_RATE)) as u64
                });
            let next_expected = qpc.saturating_add(duration_ticks);
            self.expected_qpc = Some(next_expected);
            self.extrapolate_qpc = Some(next_expected);
            self.lost_timestamp = false;
            return Some((qpc, discontinuous));
        }
        if discontinuity {
            self.extrapolate_qpc = None;
        }
        if let Some(qpc) = self.extrapolate_qpc {
            let discontinuous = self.lost_timestamp;
            let next_expected = qpc.saturating_add(duration_ticks);
            self.expected_qpc = Some(next_expected);
            self.extrapolate_qpc = Some(next_expected);
            self.lost_timestamp = false;
            return Some((qpc, discontinuous));
        }
        self.bad_timestamp_packets = self.bad_timestamp_packets.saturating_add(1);
        if self.bad_timestamp_packets > TIMESTAMP_ERROR_FALLBACK_THRESHOLD
            && let Some(now) = now_qpc()
        {
            let qpc = now.saturating_sub(duration_ticks);
            let next_expected = qpc.saturating_add(duration_ticks);
            self.expected_qpc = Some(next_expected);
            self.extrapolate_qpc = Some(next_expected);
            self.lost_timestamp = false;
            return Some((qpc, true));
        }
        self.lost_timestamp = true;
        None
    }
}

struct Client {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    pending: Option<(Pcm, Instant)>,
    spare: Option<Vec<i16>>,
    aligned: Pcm,
    timestamps: ProcessTimestampState,
}

/// Aligns `pcm` onto a 48 kHz sample grid. Returns `true` if resampled samples were written into
/// `out`, or `false` if `pcm.samples` can be consumed directly (with `out.qpc`/`out.discontinuous`).
fn align_packet_into(pcm: &Pcm, next: Option<&Pcm>, out: &mut Pcm) -> bool {
    let rate = i128::from(PCM_RATE);
    let ticks = i128::from(TICKS);
    let start = i128::from(pcm.qpc) * rate;
    let first = (start + ticks - 1) / ticks;
    out.qpc = (first * ticks / rate) as i64;
    out.discontinuous = pcm.discontinuous;
    out.samples.clear();
    let Some(next) = next.filter(|next| !next.discontinuous) else {
        return false;
    };
    let end = i128::from(next.qpc) * rate;
    let span = end - start;
    let frames = pcm.samples.len() / 2;
    let nominal = frames as i128 * ticks;
    // WASAPI can round each converted packet up, even when its timestamps span a fraction fewer frames.
    if frames == 0 || next.samples.len() < 2 || span <= 0 || (span - nominal).abs() > 2 * ticks {
        return false;
    }
    if span == nominal && start % ticks == 0 {
        return false;
    }
    let last = (end + ticks - 1) / ticks;
    let step = nominal as f64 / span as f64;
    let offset = (first * ticks - start) as f64 / TICKS as f64;
    out.samples.reserve((last - first) as usize * 2);
    for index in 0..(last - first) {
        let at = (offset + index as f64) * step;
        let from = (at as usize).min(frames - 1);
        let weight = (at - from as f64).min(1.0);
        let a = &pcm.samples[from * 2..from * 2 + 2];
        let b = pcm
            .samples
            .get((from + 1) * 2..(from + 2) * 2)
            .unwrap_or(&next.samples[..2]);
        out.samples.extend(a.iter().zip(b).map(|(&a, &b)| {
            (f64::from(a) + (f64::from(b) - f64::from(a)) * weight).round() as i16
        }));
    }
    true
}

#[cfg(test)]
fn align_packet(mut pcm: Pcm, next: Option<&Pcm>) -> Pcm {
    let mut out = Pcm {
        samples: Vec::new(),
        qpc: 0,
        discontinuous: false,
    };
    if align_packet_into(&pcm, next, &mut out) {
        out
    } else {
        pcm.qpc = out.qpc;
        pcm.discontinuous = out.discontinuous;
        pcm
    }
}

#[test]
fn process_packet_alignment_handles_44100_conversion_without_closing_real_gaps() {
    let captured = |index: i64| Pcm {
        qpc: TICKS + index * 101_587,
        samples: vec![300; 488 * 2],
        discontinuous: false,
    };
    let frame_at = |qpc| (qpc * i64::from(PCM_RATE) + TICKS / 2) / TICKS;
    let aligned = |index| align_packet(captured(index), Some(&captured(index + 1)));
    for index in 0..16 {
        let packet = aligned(index);
        assert_eq!(
            frame_at(packet.qpc) + (packet.samples.len() / 2) as i64,
            frame_at(aligned(index + 1).qpc)
        );
        assert!(packet.samples.iter().all(|sample| *sample == 300));
    }
    let separated = align_packet(captured(0), Some(&captured(3)));
    assert_eq!(separated.qpc, TICKS);
    assert_eq!(separated.samples.len(), 488 * 2);
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

impl ProcessAudio {
    pub fn open(pid: u32) -> Result<Self> {
        Self::open_with_wake(pid, None)
    }

    /// Like `open`, also signaling `wake` once activation completes.
    /// Process loopback is not event-driven, so ready clients still need periodic `drain` calls.
    pub fn open_with_wake(pid: u32, wake: Option<Arc<WakeEvent>>) -> Result<Self> {
        let complete = Arc::new(AtomicBool::new(false));
        let handler = Box::new(Completion {
            vtable: &COMPLETION_VTABLE,
            refs: AtomicU32::new(1),
            complete: complete.clone(),
            wake,
        });
        unsafe {
            let handler =
                IActivateAudioInterfaceCompletionHandler::from_raw(Box::into_raw(handler).cast());
            let mut parameters = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            };
            // The blob borrows stack storage for this call. PROPVARIANT's Drop would free it.
            let value = ManuallyDrop::new(PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_BLOB,
                        Anonymous: PROPVARIANT_0_0_0 {
                            blob: BLOB {
                                cbSize: size_of_val(&parameters) as u32,
                                pBlobData: (&raw mut parameters).cast(),
                            },
                        },
                        ..Default::default()
                    }),
                },
            });
            let operation = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*value),
                &handler,
            )?;
            Ok(Self {
                state: State::Pending {
                    operation,
                    complete,
                    started: Instant::now(),
                },
            })
        }
    }

    pub fn is_ready(&self) -> bool {
        matches!(self.state, State::Ready(_))
    }

    pub fn drain(&mut self, consume: impl FnMut(&Pcm)) -> Result<()> {
        if let State::Pending {
            operation,
            complete,
            started,
        } = &self.state
        {
            if !complete.load(Ordering::Acquire) {
                if started.elapsed() >= Duration::from_secs(3) {
                    return Err("Process audio activation timed out".into());
                }
                return Ok(());
            }
            self.state = State::Ready(Client::start(operation)?);
        }
        let State::Ready(client) = &mut self.state else {
            return Err("Process audio client is not ready".into());
        };
        client.drain(32, consume)
    }

    pub fn stop(mut self, mut consume: impl FnMut(&Pcm)) -> Result<()> {
        if let State::Ready(client) = &mut self.state {
            let stopped = unsafe { client.client.Stop() };
            let drained = client.drain(if stopped.is_ok() { usize::MAX } else { 32 }, &mut consume);
            if let Some((pcm, _)) = client.pending.take() {
                align_packet_into(&pcm, None, &mut client.aligned);
                consume(&client.aligned);
                client.spare = Some(pcm.samples);
            }
            stopped?;
            drained?;
        }
        Ok(())
    }
}

impl Client {
    fn drain(&mut self, limit: usize, mut consume: impl FnMut(&Pcm)) -> Result<()> {
        unsafe {
            for _ in 0..limit {
                if self.capture.GetNextPacketSize()? == 0 {
                    break;
                }
                let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0);
                match self.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    None,
                    Some(&mut qpc),
                ) {
                    Ok(()) => {}
                    Err(error) if error.code() == AUDCLNT_S_BUFFER_EMPTY => break,
                    Err(error) => return Err(error.into()),
                }
                if frames == 0 {
                    let _ = self.capture.ReleaseBuffer(0);
                    break;
                }
                struct CaptureRelease<'a> {
                    capture: &'a IAudioCaptureClient,
                    frames: u32,
                    released: bool,
                }
                impl Drop for CaptureRelease<'_> {
                    fn drop(&mut self) {
                        if !self.released {
                            let _ = unsafe { self.capture.ReleaseBuffer(self.frames) };
                        }
                    }
                }
                let mut guard = CaptureRelease {
                    capture: &self.capture,
                    frames,
                    released: false,
                };
                let count = frames as usize * 2;
                let mut samples = self.spare.take().unwrap_or_default();
                samples.clear();
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    samples.resize(count, 0);
                } else {
                    // SAFETY: `GetBuffer` returned a valid non-null buffer of `frames` stereo i16 frames
                    // (`count * 2` bytes) until `ReleaseBuffer` runs.
                    let raw = std::slice::from_raw_parts(data, count * 2);
                    samples.reserve(count);
                    if (data as usize).is_multiple_of(std::mem::align_of::<i16>()) {
                        samples.extend_from_slice(std::slice::from_raw_parts(
                            data.cast::<i16>(),
                            count,
                        ));
                    } else {
                        for chunk in raw.as_chunks::<2>().0 {
                            samples.push(i16::from_le_bytes(*chunk));
                        }
                    }
                }
                guard.released = true;
                self.capture.ReleaseBuffer(frames)?;
                let discontinuity = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
                let timestamp_error = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0;
                let previous = self.pending.take().map(|(pcm, _)| pcm);
                let next = match self.timestamps.resolve(
                    frames,
                    qpc,
                    timestamp_error,
                    discontinuity,
                    || qpc_now().ok(),
                ) {
                    Some((qpc, discontinuous)) => Some(Pcm {
                        samples,
                        qpc,
                        discontinuous,
                    }),
                    None => {
                        self.spare = Some(samples);
                        None
                    }
                };
                if let Some(mut previous) = previous {
                    if align_packet_into(&previous, next.as_ref(), &mut self.aligned) {
                        consume(&self.aligned);
                    } else {
                        previous.qpc = self.aligned.qpc;
                        previous.discontinuous = self.aligned.discontinuous;
                        consume(&previous);
                    }
                    self.spare = Some(previous.samples);
                }
                self.pending = next.map(|pcm| (pcm, Instant::now()));
            }
        }
        // Flush the final audible packet if the app goes silent and no successor arrives.
        if self
            .pending
            .as_ref()
            .is_some_and(|(_, received)| received.elapsed() >= Duration::from_millis(35))
            && let Some((mut pcm, _)) = self.pending.take()
        {
            self.timestamps.clear_extrapolation();
            if align_packet_into(&pcm, None, &mut self.aligned) {
                consume(&self.aligned);
            } else {
                pcm.qpc = self.aligned.qpc;
                pcm.discontinuous = self.aligned.discontinuous;
                consume(&pcm);
            }
            self.spare = Some(pcm.samples);
        }
        Ok(())
    }
    fn start(operation: &IActivateAudioInterfaceAsyncOperation) -> Result<Self> {
        unsafe {
            let (mut status, mut object) = (HRESULT(0), None);
            operation.GetActivateResult(&mut status, &mut object)?;
            status.ok()?;
            let client: IAudioClient = object.ok_or("Missing process audio interface")?.cast()?;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: PCM_RATE,
                nAvgBytesPerSec: PCM_RATE * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                2_000_000,
                0,
                &format,
                None,
            )?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Self {
                capture,
                client,
                pending: None,
                spare: None,
                aligned: Pcm {
                    samples: Vec::new(),
                    qpc: 0,
                    discontinuous: false,
                },
                timestamps: ProcessTimestampState::default(),
            })
        }
    }
}

#[test]
fn process_timestamp_state_falls_back_after_threshold_and_recovers_on_valid_qpc() {
    let mut state = ProcessTimestampState::default();
    let frames = 480u32; // 10 ms at 48 kHz
    let step = TICKS / 100;
    let base_now = 10 * TICKS;

    // First 5 consecutive TIMESTAMP_ERROR packets wait for a valid QPC.
    for index in 0..5 {
        assert_eq!(
            state.resolve(frames, 0, true, false, || Some(base_now + index * step)),
            None
        );
    }

    // Packet 6 anchors via `now_qpc - duration` and flags discontinuity on the first fallback.
    let anchor_now = base_now + 5 * step;
    let expected_first = anchor_now - step;
    assert_eq!(
        state.resolve(frames, 0, true, false, || Some(anchor_now)),
        Some((expected_first, true))
    );

    // Packets 7..=20 advance monotonically with zero drops and no spurious discontinuities.
    for offset in 1..=14 {
        assert_eq!(
            state.resolve(frames, 0, true, false, || {
                panic!("extrapolated packets should not re-query now_qpc")
            }),
            Some((expected_first + offset * step, false))
        );
    }

    // Recovery when a valid hardware QPC arrives contiguous with the extrapolated timeline.
    let contiguous_valid = expected_first + 15 * step;
    assert_eq!(
        state.resolve(frames, contiguous_valid as u64, false, false, || None),
        Some((contiguous_valid, false))
    );
    assert_eq!(state.bad_timestamp_packets, 0);

    // A subsequent valid QPC with a real jump sets discontinuous and re-anchors.
    let jumped_valid = contiguous_valid + 10 * step;
    assert_eq!(
        state.resolve(frames, jumped_valid as u64, false, false, || None),
        Some((jumped_valid, true))
    );

    // A single transient TIMESTAMP_ERROR after recovery extrapolates without dropping.
    assert_eq!(
        state.resolve(frames, 0, true, false, || None),
        Some((jumped_valid + step, false))
    );
}
