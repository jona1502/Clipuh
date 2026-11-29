//! WASAPI process loopback (include / exclude a process tree).
//!
//! Requires Windows 10 build 20348+ / Windows 11 (see [`capabilities`]).
//! Process loopback clients are activated asynchronously through
//! `ActivateAudioInterfaceAsync` on the virtual device
//! `VAD\Process_Loopback`; the result is then initialized like any other
//! loopback client by [`init_capture_client`].

use std::mem::ManuallyDrop;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, STILL_ACTIVE,
    WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioClient, PROCESS_LOOPBACK_MODE, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{BLOB, IAgileObject, IAgileObject_Impl};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, SetEvent,
    WaitForMultipleObjects,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::PWSTR;
use windows_core::{HRESULT, Interface, implement};

use super::endpoint::selected_loopback_source;
use super::stream::{OpenedStream, OwnedHandle, StreamSource, init_capture_client};
use crate::parts::PartKind;
use crate::types::{AudioCapabilities, AudioError, ProcessTarget};

/// First Windows build with process loopback (Windows 11 / Server 2022).
const MIN_PROCESS_LOOPBACK_BUILD: u32 = 20_348;
/// Upper bound for the asynchronous activation.
const ACTIVATION_TIMEOUT_MS: u32 = 5_000;
/// Minimum spacing of liveness checks of a stream without an exit handle.
const RESCAN_INTERVAL: Duration = Duration::from_secs(1);

/// OS build number from `RtlGetVersion` (not subject to manifest shimming,
/// unlike `GetVersionEx`). Cached. `0` when the call fails.
fn os_build() -> u32 {
    static BUILD: OnceLock<u32> = OnceLock::new();
    *BUILD.get_or_init(|| {
        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is a valid OSVERSIONINFOW with its size field set.
        let status = unsafe { RtlGetVersion(&mut info) };
        if status.is_ok() {
            info.dwBuildNumber
        } else {
            0
        }
    })
}

/// Probes process loopback support on this Windows build (build >= 20348).
/// Needs no COM; callable from any thread.
pub fn capabilities() -> AudioCapabilities {
    AudioCapabilities {
        process_loopback: os_build() >= MIN_PROCESS_LOOPBACK_BUILD,
    }
}

/// Whether per-application capture (process loopback) works on this Windows
/// build. When `false`, application sources are reported as unavailable and
/// never planned (see [`crate::routing::RoutingWarning`]).
pub fn process_loopback_supported() -> bool {
    capabilities().process_loopback
}

/// Root process id of `target` (for executables: the instance whose parent
/// is not the same executable), if running. Needs no COM.
///
/// Discord runs many `Discord.exe` processes; the voice engine lives in a
/// child, so the root (whose process tree includes the children) is used with
/// `INCLUDE_TARGET_PROCESS_TREE`. With several roots the one with the most
/// direct same-exe children wins, then the lowest pid. Capture does not use
/// this: an application source captures EVERY root
/// ([`crate::desktop::roots_of_exe`]).
pub fn find_process(target: &ProcessTarget) -> Option<u32> {
    match target {
        ProcessTarget::Pid(pid) => is_alive(*pid).then_some(*pid),
        ProcessTarget::Executable(name) => find_executable_root(name),
    }
}

fn is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: plain Win32 call; the returned handle is wrapped and closed.
    let raw = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(raw) => raw,
        // Protected / anti-cheat processes refuse the open but exist.
        Err(e) => return e.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0),
    };
    let process = OwnedHandle(raw);
    let mut code = 0u32;
    // SAFETY: `process` is a valid process handle, `code` a valid out pointer.
    let ok = unsafe { GetExitCodeProcess(process.0, &mut code) }.is_ok();
    ok && code == STILL_ACTIVE.0 as u32
}

fn exe_name(entry: &PROCESSENTRY32W) -> &[u16] {
    let len = entry
        .szExeFile
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(entry.szExeFile.len());
    &entry.szExeFile[..len]
}

fn find_executable_root(name: &str) -> Option<u32> {
    let wanted: Vec<u16> = name.to_lowercase().encode_utf16().collect();
    if wanted.is_empty() {
        return None;
    }
    // SAFETY: plain Win32 call; handle wrapped for closing.
    let snapshot = OwnedHandle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?);

    // (pid, parent pid) of every instance of the executable.
    let mut instances: Vec<(u32, u32)> = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: valid snapshot handle and entry with dwSize set.
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) }.is_ok();
    while more {
        let exe = exe_name(&entry);
        if exe.len() == wanted.len() && exe.iter().zip(&wanted).all(|(&a, &b)| lower_utf16(a) == b)
        {
            instances.push((entry.th32ProcessID, entry.th32ParentProcessID));
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.0, &mut entry) }.is_ok();
    }

    let is_instance = |pid: u32| instances.iter().any(|&(p, _)| p == pid);
    instances
        .iter()
        .filter(|&&(pid, ppid)| ppid == pid || !is_instance(ppid))
        .map(|&(pid, _)| {
            let children = instances.iter().filter(|&&(_, pp)| pp == pid).count();
            (std::cmp::Reverse(children), pid)
        })
        .min()
        .map(|(_, pid)| pid)
}

/// Snapshot of the process table (pid, parent pid, executable name) for the
/// composed desktop remainder. Empty when the snapshot fails.
pub(crate) fn process_table() -> Vec<crate::desktop::ProcessEntry> {
    // SAFETY: plain Win32 call; handle wrapped for closing.
    let Ok(raw) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    let snapshot = OwnedHandle(raw);
    let mut out = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: valid snapshot handle and entry with dwSize set.
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) }.is_ok();
    while more {
        out.push(crate::desktop::ProcessEntry {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            exe: String::from_utf16_lossy(exe_name(&entry)),
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.0, &mut entry) }.is_ok();
    }
    out
}

/// Lowercases one UTF-16 unit (BMP simple mapping; exe names are ASCII in
/// practice, and the needle is lowercased with full Unicode rules).
fn lower_utf16(unit: u16) -> u16 {
    let Some(c) = char::from_u32(u32::from(unit)) else {
        return unit;
    };
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => u16::try_from(u32::from(l)).unwrap_or(unit),
        _ => unit,
    }
}

/// Win32 event shared between the completion handler and the waiting caller.
struct SharedEvent(HANDLE);

// SAFETY: an event handle may be signaled/waited from any thread; it is
// closed only when the last Arc is dropped.
unsafe impl Send for SharedEvent {}
// SAFETY: as above, the handle value is immutable and thread-agnostic.
unsafe impl Sync for SharedEvent {}

impl Drop for SharedEvent {
    fn drop(&mut self) {
        // SAFETY: we own the handle; closed exactly once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Completion handler. Must be agile: the callback arrives on an MTA worker
/// thread, so it also implements `IAgileObject` (otherwise activation fails).
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivationHandler {
    done: Arc<SharedEvent>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        _operation: windows_core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        // SAFETY: the event is kept alive by the Arc held in `self`.
        unsafe { SetEvent(self.done.0) }
    }
}

impl IAgileObject_Impl for ActivationHandler_Impl {}

/// Activates a process loopback `IAudioClient` for `pid`. The wait for the
/// asynchronous completion is interrupted by `stop` (`SourceUnavailable`).
fn activate_process_client(
    pid: u32,
    mode: PROCESS_LOOPBACK_MODE,
    stop: Option<&OwnedHandle>,
) -> Result<IAudioClient, AudioError> {
    let os = |what: &str, e: windows_core::Error| AudioError::Os(format!("{what}: {e}"));

    // SAFETY: plain Win32 call.
    let event =
        unsafe { CreateEventW(None, true, false, None) }.map_err(|e| os("CreateEventW", e))?;
    let done = Arc::new(SharedEvent(event));
    let handler: IActivateAudioInterfaceCompletionHandler =
        ActivationHandler { done: done.clone() }.into();

    // Heap-allocated so that, if the activation outlives this call (timeout /
    // stop), the memory it may still read can be leaked instead of freed.
    let params_ptr = Box::into_raw(Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: mode,
            },
        },
    }));
    // The PROPVARIANT only borrows the params blob; ManuallyDrop + never
    // calling PropVariantClear guarantees nothing tries to free it as COM
    // memory. Boxed for the same leak-on-timeout reason as the params.
    let prop = Box::new(ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: params_ptr.cast::<u8>(),
                    },
                },
            }),
        },
    }));

    // SAFETY: `prop` points at the heap `params_ptr` block, both alive for the
    // call; `handler` is a valid agile handler.
    let started = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&**prop),
            &handler,
        )
    };
    let operation = match started {
        Ok(operation) => operation,
        Err(e) => {
            // SAFETY: the call failed, so nothing retains the params block;
            // it came from `Box::into_raw` above and is freed once.
            drop(unsafe { Box::from_raw(params_ptr) });
            return Err(os("ActivateAudioInterfaceAsync", e));
        }
    };

    let mut waits = [done.0, HANDLE::default()];
    let count = match stop {
        Some(stop) => {
            waits[1] = stop.0;
            2
        }
        None => 1,
    };
    // SAFETY: valid event handles: `done` is kept alive by the Arc, `stop` by
    // the caller's reference.
    let wait = unsafe { WaitForMultipleObjects(&waits[..count], false, ACTIVATION_TIMEOUT_MS) };
    if wait != WAIT_OBJECT_0 {
        // The activation may still be running and reading the params / prop
        // blob. Leak both on purpose: a few bytes are cheaper than a
        // use-after-free in the audio service callback.
        Box::leak(prop);
        let _ = params_ptr;
        return Err(if wait.0 == WAIT_OBJECT_0.0 + 1 {
            AudioError::SourceUnavailable("stopping".to_owned())
        } else {
            AudioError::Os("process loopback activation timed out".to_owned())
        });
    }
    // SAFETY: activation completed, so nothing reads the blob any more; the
    // pointer came from `Box::into_raw` above and is freed exactly once.
    drop(unsafe { Box::from_raw(params_ptr) });
    drop(prop);

    let mut hr = windows_core::HRESULT(0);
    let mut unknown: Option<windows_core::IUnknown> = None;
    // SAFETY: valid out pointers; the operation has completed.
    unsafe { operation.GetActivateResult(&mut hr, &mut unknown) }
        .map_err(|e| os("GetActivateResult", e))?;
    hr.ok().map_err(|e| os("process loopback activation", e))?;
    unknown
        .ok_or_else(|| AudioError::Os("activation returned no interface".to_owned()))?
        .cast::<IAudioClient>()
        .map_err(|e| os("IAudioClient cast", e))
}

/// Opens a handle that signals when the process exits and checks the process
/// is still running. `Ok(None)`: the process exists but the handle cannot be
/// obtained (protected process); callers then poll liveness instead.
/// `Err(SourceUnavailable)`: the process is gone.
fn open_exit_handle(pid: u32) -> Result<Option<OwnedHandle>, AudioError> {
    // SAFETY: plain Win32 call.
    let raw = match unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    } {
        Ok(raw) => raw,
        Err(e) if e.code() == HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) => {
            return Err(AudioError::SourceUnavailable(format!(
                "process {pid} is not running"
            )));
        }
        Err(_) => return Ok(None),
    };
    let handle = OwnedHandle(raw);
    let mut code = 0u32;
    // SAFETY: `handle` is a valid process handle, `code` a valid out pointer.
    let queried = unsafe { GetExitCodeProcess(handle.0, &mut code) }.is_ok();
    if queried && code != STILL_ACTIVE.0 as u32 {
        return Err(AudioError::SourceUnavailable(format!(
            "process {pid} has exited"
        )));
    }
    Ok(Some(handle))
}

/// How a process loopback stream relates to its process tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PartMode {
    /// Only this process tree.
    Include,
    /// Everything except this process tree (system-wide).
    Exclude,
}

impl PartMode {
    fn loopback(self) -> PROCESS_LOOPBACK_MODE {
        match self {
            Self::Include => PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            Self::Exclude => PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        }
    }
}

/// What the process behind a pid is called, as far as it can be told.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Seen {
    Name(String),
    /// A successfully read process table lacks the pid.
    NotRunning,
    /// Neither the table nor the image name could tell.
    Unknown,
}

/// The name of the process behind `pid`. Parts are planned from the process
/// table (`szExeFile`), so that table is the source of truth: the image path
/// of a running executable that was renamed (updaters do that) differs, and
/// comparing against it would refuse a valid process for good. Only when the
/// snapshot itself failed (an empty table; a real one is never empty) the
/// image name decides. `image` is only called then.
fn seen_name(
    pid: u32,
    table: &[crate::desktop::ProcessEntry],
    image: impl FnOnce() -> Option<String>,
) -> Seen {
    if table.is_empty() {
        return image().map_or(Seen::Unknown, Seen::Name);
    }
    table
        .iter()
        .find(|entry| entry.pid == pid)
        .map_or(Seen::NotRunning, |entry| Seen::Name(entry.exe.clone()))
}

/// Decides whether the process behind a pid is still the one that was
/// planned (a pid can be reused by another program once its process has
/// exited).
///
/// - `expected`: the executable of a planned part. It is the whole identity:
///   the same executable under the same pid (it was restarted) is accepted,
///   and the next poll of the worker corrects the roots and exclusions. Any
///   creation time is fine then;
/// - `expected` is `None` for a bare pid target, which is lost for good when
///   its process exits: `latched` holds the creation time seen by the first
///   open, later opens must see the same one;
/// - `actual` / `created`: what the process behind the pid is now (`None`:
///   unknown, which never disproves anything).
fn check_identity(
    expected: Option<&str>,
    latched: &mut Option<u64>,
    actual: Option<&str>,
    created: Option<u64>,
) -> Result<(), String> {
    match expected {
        Some(expected) => {
            if let Some(actual) = actual
                && !expected.eq_ignore_ascii_case(actual)
            {
                return Err(format!("the process is now {actual}, not {expected}"));
            }
        }
        None => {
            if let Some(created) = created {
                match latched {
                    Some(first) if *first != created => {
                        return Err("the process id was reused by another process".to_owned());
                    }
                    Some(_) => {}
                    None => *latched = Some(created),
                }
            }
        }
    }
    Ok(())
}

/// Executable file name of the process behind `handle`.
fn image_name(handle: &OwnedHandle) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` is valid for `len` u16s; `len` is updated to the written
    // length; the handle is a valid process handle.
    unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    path.rsplit(['\\', '/']).next().map(str::to_owned)
}

/// Creation time of the process behind `handle`, in 100 ns units.
fn creation_time(handle: &OwnedHandle) -> Option<u64> {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: valid process handle and out pointers.
    unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// Process loopback of one fixed process id, INCLUDE or EXCLUDE. The id is
/// never trusted blindly: before activating, the process behind it is
/// checked ([`check_identity`]) through the handle that stays open until the
/// stream ends, so the id cannot be reused in between. A planned part is held
/// to its executable (as the process table names it), a bare pid target to
/// the creation time of the process it first saw.
struct PidSource {
    pid: u32,
    /// Executable of the planned process (`None`: a bare pid target, only
    /// its creation time is held to).
    exe: Option<String>,
    mode: PartMode,
    stop: Option<OwnedHandle>,
    created: Option<u64>,
    watch: LivenessWatch,
}

impl PidSource {
    fn verify(&mut self, exit: Option<&OwnedHandle>) -> Result<(), AudioError> {
        let unavailable = |reason: String| {
            AudioError::SourceUnavailable(format!("process {}: {reason}", self.pid))
        };
        let actual = match &self.exe {
            // A planned part: the executable is the identity, read from the
            // same process table the plan came from. The exit handle is
            // already open, so the pid cannot be reused while this runs. A
            // protected process has no handle; the table is all there is
            // (a small window remains).
            Some(_) => {
                let table = process_table();
                match seen_name(self.pid, &table, || exit.and_then(image_name)) {
                    Seen::Name(name) => Some(name),
                    Seen::NotRunning => return Err(unavailable("is not running".to_owned())),
                    Seen::Unknown => return Err(unavailable("cannot be identified".to_owned())),
                }
            }
            None => None,
        };
        // Only a bare pid target holds to the creation time.
        let created = exit.filter(|_| self.exe.is_none()).and_then(creation_time);
        check_identity(
            self.exe.as_deref(),
            &mut self.created,
            actual.as_deref(),
            created,
        )
        .map_err(unavailable)
    }

    fn description(&self) -> String {
        match &self.exe {
            Some(exe) => format!("{exe} (pid {})", self.pid),
            None => format!("process {}", self.pid),
        }
    }
}

impl StreamSource for PidSource {
    fn open(&mut self, channels: u16) -> Result<OpenedStream, AudioError> {
        // Opened first and kept: while it is open the id cannot be reused.
        let exit = open_exit_handle(self.pid)?;
        self.verify(exit.as_ref())?;
        let client = activate_process_client(self.pid, self.mode.loopback(), self.stop.as_ref())?;
        let mut stream = init_capture_client(client, channels, true, self.description())?;
        self.watch.arm(self.pid, exit.is_some());
        stream.reopen = exit;
        Ok(stream)
    }

    fn needs_reopen(&mut self) -> bool {
        self.watch.changed(&ProcessTarget::Pid(self.pid))
    }

    fn set_stop_handle(&mut self, stop: OwnedHandle) {
        self.stop = Some(stop);
    }
}

/// Fallback liveness check for a stream without an exit handle: about once a
/// second, reports that the process is gone.
#[derive(Default)]
struct LivenessWatch {
    /// Pid being streamed; `None` while no handle-less stream is active.
    pid: Option<u32>,
    last_scan: Option<Instant>,
}

impl LivenessWatch {
    fn arm(&mut self, pid: u32, has_exit_handle: bool) {
        self.pid = (!has_exit_handle).then_some(pid);
        self.last_scan = Some(Instant::now());
    }

    fn changed(&mut self, target: &ProcessTarget) -> bool {
        let Some(pid) = self.pid else {
            return false;
        };
        let now = Instant::now();
        if self
            .last_scan
            .is_some_and(|t| now.duration_since(t) < RESCAN_INTERVAL)
        {
            return false;
        }
        self.last_scan = Some(now);
        find_process(target) != Some(pid)
    }
}

/// Captures the process tree of one fixed pid (`ProcessTarget::Pid`): lost
/// for good when the process exits, and never another program that reuses
/// the id.
pub(crate) fn pid_source(pid: u32) -> Box<dyn StreamSource> {
    part_source_of(pid, None, PartMode::Include)
}

fn part_source_of(pid: u32, exe: Option<String>, mode: PartMode) -> Box<dyn StreamSource> {
    Box::new(PidSource {
        pid,
        exe,
        mode,
        stop: None,
        created: None,
        watch: LivenessWatch::default(),
    })
}

/// The stream source of one part of a multi-stream track.
pub(crate) fn part_source(kind: &PartKind) -> Box<dyn StreamSource> {
    match kind {
        PartKind::Include { pid, exe } => {
            part_source_of(*pid, Some(exe.clone()), PartMode::Include)
        }
        PartKind::Exclude { pid, exe } => {
            part_source_of(*pid, Some(exe.clone()), PartMode::Exclude)
        }
        PartKind::Endpoint { device } => selected_loopback_source(device.as_deref()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    /// A pid that another program took over is never captured, but the same
    /// executable under the same pid is the planned one: the next poll
    /// corrects roots and exclusions.
    #[test]
    fn a_reused_pid_is_refused() {
        let mut latched = None;
        // Same executable (any case): accepted; the creation time is no
        // identity of a planned part.
        assert!(check_identity(Some("App.exe"), &mut latched, Some("app.EXE"), Some(7)).is_ok());
        assert_eq!(latched, None);
        // The same executable started again under the same pid.
        assert!(check_identity(Some("app.exe"), &mut latched, Some("app.exe"), Some(9)).is_ok());
        // Another program under the same pid.
        let error =
            check_identity(Some("app.exe"), &mut latched, Some("other.exe"), Some(7)).unwrap_err();
        assert!(error.contains("other.exe"), "{error}");
    }

    #[test]
    fn unknown_identity_never_disproves_and_pid_targets_hold_to_the_creation_time() {
        let mut latched = None;
        assert!(check_identity(Some("app.exe"), &mut latched, None, None).is_ok());
        assert_eq!(latched, None);
        // A bare pid target has no executable: only the creation time counts.
        assert!(check_identity(None, &mut latched, Some("x.exe"), Some(5)).is_ok());
        assert!(check_identity(None, &mut latched, Some("y.exe"), Some(5)).is_ok());
        assert!(check_identity(None, &mut latched, Some("y.exe"), Some(6)).is_err());
    }

    fn entry(pid: u32, exe: &str) -> crate::desktop::ProcessEntry {
        crate::desktop::ProcessEntry {
            pid,
            parent: 1,
            exe: exe.into(),
        }
    }

    /// Parts are planned from the process table, so the table decides, not
    /// the image path (a renamed running executable differs).
    #[test]
    fn the_table_name_decides_and_the_image_only_backs_up_a_failed_snapshot() {
        let table = [entry(7, "app.exe"), entry(8, "other.exe")];
        let image = || Some("app-renamed.exe".to_owned());
        assert_eq!(seen_name(7, &table, image), Seen::Name("app.exe".into()));
        // A pid that a successfully read table lacks does not run.
        assert_eq!(seen_name(9, &table, image), Seen::NotRunning);
        // The snapshot failed (empty table): the image name decides.
        assert_eq!(
            seen_name(7, &[], image),
            Seen::Name("app-renamed.exe".into())
        );
        assert_eq!(seen_name(7, &[], || None), Seen::Unknown);
        // The image is not even read when the table answers.
        assert_eq!(
            seen_name(7, &table, || panic!("image not needed")),
            Seen::Name("app.exe".into())
        );
    }

    /// Our own process: its image name and creation time are readable and
    /// stable, and the identity check accepts it only under its own name.
    #[test]
    fn the_identity_of_a_live_process_is_read_from_its_handle() {
        let handle = open_exit_handle(std::process::id())
            .expect("own process")
            .expect("own process can be opened");
        let name = image_name(&handle).expect("image name");
        let exe = std::env::current_exe().unwrap();
        assert!(
            name.eq_ignore_ascii_case(exe.file_name().unwrap().to_str().unwrap()),
            "{name}"
        );
        let created = creation_time(&handle).expect("creation time");
        assert_eq!(creation_time(&handle), Some(created));
        assert!(created > 0);
        let mut source = PidSource {
            pid: std::process::id(),
            exe: Some("not-this-program.exe".into()),
            mode: PartMode::Include,
            stop: None,
            created: None,
            watch: LivenessWatch::default(),
        };
        assert!(matches!(
            source.verify(Some(&handle)),
            Err(AudioError::SourceUnavailable(_))
        ));
        source.exe = Some(name);
        assert!(source.verify(Some(&handle)).is_ok());
    }

    #[test]
    fn capabilities_reports_build() {
        let caps = capabilities();
        println!("build {} -> {caps:?}", os_build());
        assert!(os_build() > 0);
    }

    #[test]
    fn find_process_cases() {
        assert!(find_process(&ProcessTarget::Executable("explorer.exe".into())).is_some());
        assert!(find_process(&ProcessTarget::Executable("EXPLORER.EXE".into())).is_some());
        assert!(find_process(&ProcessTarget::Executable("no_such_thing_xyz.exe".into())).is_none());
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(find_process(&ProcessTarget::Pid(pid)).is_none());
        assert!(find_process(&ProcessTarget::Pid(std::process::id())).is_some());
    }

    fn write_sine_wav(path: &std::path::Path) {
        let rate = 48_000u32;
        let frames = rate * 8;
        let mut data = Vec::with_capacity(frames as usize * 4);
        for n in 0..frames {
            let s = (f64::from(n) * 1000.0 * std::f64::consts::TAU / f64::from(rate)).sin();
            let v = (s * 0.5 * 32767.0) as i16;
            data.extend_from_slice(&v.to_le_bytes());
            data.extend_from_slice(&v.to_le_bytes());
        }
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(path, wav).unwrap();
    }

    /// Drains all pending packets and returns their peak.
    fn drain_peak(stream: &OpenedStream) -> f32 {
        let mut peak = 0f32;
        loop {
            // SAFETY: standard capture-client packet loop.
            unsafe {
                let n = stream.capture.GetNextPacketSize().unwrap();
                if n == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                stream
                    .capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .unwrap();
                if flags & 2 == 0 && !data.is_null() {
                    let s = std::slice::from_raw_parts(
                        data.cast::<f32>(),
                        frames as usize * usize::from(stream.channels),
                    );
                    peak = s.iter().fold(peak, |m, v| m.max(v.abs()));
                }
                stream.capture.ReleaseBuffer(frames).unwrap();
            }
        }
        peak
    }

    #[test]
    #[ignore = "needs audio hardware; plays a test tone through the speakers"]
    fn include_vs_exclude_tone() {
        // SAFETY: test thread joins the MTA.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let path = std::env::temp_dir().join("clipper_sine_1k.wav");
        write_sine_wav(&path);
        let mut child = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-c",
                &format!(
                    "(New-Object Media.SoundPlayer '{}').PlaySync()",
                    path.display()
                ),
            ])
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut inc = part_source_of(pid, None, PartMode::Include);
        let mut exc = part_source_of(pid, None, PartMode::Exclude);
        let a = inc.open(2);
        let b = exc.open(2);
        let (a, b) = match (a, b) {
            (Ok(a), Ok(b)) => (a, b),
            (a, b) => {
                let _ = child.kill();
                panic!("open failed: {:?} / {:?}", a.err(), b.err());
            }
        };
        // SAFETY: initialized clients with event handles set.
        unsafe {
            a.client.Start().unwrap();
            b.client.Start().unwrap();
        }
        std::thread::sleep(Duration::from_millis(1000));
        let (mut pi, mut pe) = (0f32, 0f32);
        let end = Instant::now() + Duration::from_millis(1000);
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
            pi = pi.max(drain_peak(&a));
            pe = pe.max(drain_peak(&b));
        }
        let _ = child.kill();
        let _ = child.wait();
        println!("include peak {pi} exclude peak {pe}");
        assert!(pi > 0.05, "include peak too low");
        assert!(pi > 4.0 * pe, "exclude contains the tone");
    }
}
