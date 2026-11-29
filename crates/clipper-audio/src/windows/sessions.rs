//! Audio session discovery for the desktop remainder ([`crate::desktop`]):
//! which processes currently own an audio session on the render endpoints.

use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2, IMMDevice, eRender,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows_core::Interface;

use super::devices::{create_enumerator, device_id};
use super::stream::map_os_error;
use crate::desktop::{SessionRow, Sessions, sessions_of};
use crate::types::AudioError;

/// Process ids owning an audio session, in enumeration order (may repeat).
/// `device`: only the sessions of that render endpoint, which must be active
/// (`Sessions::DeviceMissing` otherwise, never the sessions of another
/// device); `None`: those of every active render endpoint. The system sounds
/// session is reported as pid `0`. Needs COM on the calling thread.
///
/// Sessions are listed whether or not they are playing right now: an app
/// that opened its audio stream is captured before its first sound. Sessions
/// of processes that already exited may still be listed; callers drop pids
/// missing from the process table.
pub(crate) fn session_pids(device: Option<&str>) -> Result<Sessions, AudioError> {
    let enumerator = create_enumerator()?;
    // SAFETY: valid enumerator; COM is initialized on this thread.
    let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
        .map_err(|e| map_os_error("EnumAudioEndpoints", &e))?;
    // SAFETY: valid collection.
    let count = unsafe { devices.GetCount() }.map_err(|e| map_os_error("GetCount", &e))?;
    let mut active = Vec::new();
    let mut rows = Vec::new();
    for index in 0..count {
        // SAFETY: index < count.
        let Ok(endpoint) = (unsafe { devices.Item(index) }) else {
            continue;
        };
        let Ok(id) = device_id(&endpoint) else {
            continue;
        };
        // Only the selected device is asked for its sessions.
        if device.is_none_or(|selected| selected.eq_ignore_ascii_case(&id)) {
            rows_of(&endpoint, &id, &mut rows);
        }
        active.push(id);
    }
    Ok(sessions_of(&rows, &active, device))
}

/// Appends the sessions of `endpoint`. A device that disappears meanwhile
/// contributes nothing, it is not an error.
fn rows_of(endpoint: &IMMDevice, id: &str, rows: &mut Vec<SessionRow>) {
    // SAFETY: valid device; Activate returns an owned interface.
    let Ok(manager) = (unsafe { endpoint.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
    else {
        return;
    };
    // SAFETY: valid session manager.
    let Ok(sessions) = (unsafe { manager.GetSessionEnumerator() }) else {
        return;
    };
    // SAFETY: valid session enumerator.
    let Ok(total) = (unsafe { sessions.GetCount() }) else {
        return;
    };
    for session in 0..total {
        // SAFETY: session < total.
        let Ok(control) = (unsafe { sessions.GetSession(session) }) else {
            continue;
        };
        let Ok(control) = control.cast::<IAudioSessionControl2>() else {
            continue;
        };
        // SAFETY: valid session control. S_OK means the system sounds
        // session, S_FALSE any other.
        if unsafe { control.IsSystemSoundsSession() }.0 == 0 {
            rows.push(SessionRow {
                device: id.to_owned(),
                pid: 0,
            });
            continue;
        }
        // A multi-process session reports AUDCLNT_S_NO_SINGLE_PROCESS (a
        // success code) with one of its pids: that process is used.
        // SAFETY: valid session control.
        if let Ok(pid) = unsafe { control.GetProcessId() } {
            rows.push(SessionRow {
                device: id.to_owned(),
                pid,
            });
        }
    }
}
