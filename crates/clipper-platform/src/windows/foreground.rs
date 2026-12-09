//! Samples the foreground window for the "only while a game is in the
//! foreground" replay setting. The decision itself is pure and lives in
//! `clipper_core::game`; this module only reads the facts from Windows.
//!
//! One sample is a handful of cheap user32/shell32 calls (no window
//! enumeration, no process snapshot), meant to run a few times per second.

use clipper_core::game::{ForegroundWindow, NotificationState, Rect};
use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{
    QUNS_ACCEPTS_NOTIFICATIONS, QUNS_BUSY, QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE,
    QUNS_QUIET_TIME, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, WS_CAPTION, WS_THICKFRAME,
};
use windows::core::PWSTR;

/// What the shell says about full-screen applications right now.
pub fn notification_state() -> NotificationState {
    // SAFETY: no pointers; the call has no preconditions.
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) if state == QUNS_RUNNING_D3D_FULL_SCREEN => {
            NotificationState::RunningD3dFullScreen
        }
        Ok(state) if state == QUNS_BUSY => NotificationState::Busy,
        Ok(state) if state == QUNS_PRESENTATION_MODE => NotificationState::Presentation,
        Ok(state) if state == QUNS_QUIET_TIME => NotificationState::Quiet,
        Ok(state) if state == QUNS_ACCEPTS_NOTIFICATIONS || state == QUNS_NOT_PRESENT => {
            NotificationState::Normal
        }
        _ => NotificationState::Unknown,
    }
}

/// The foreground window, `None` while there is none (lock screen, switching).
pub fn foreground_window() -> Option<ForegroundWindow> {
    // SAFETY: no preconditions; a null handle means "no foreground window".
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }
    let mut rect = RECT::default();
    // SAFETY: valid out-pointer; fails (and leaves zeros) for a dead window.
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    let mut pid = 0u32;
    // SAFETY: valid out-pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    // SAFETY: no pointers.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info.cbSize` is set; valid out-pointer.
    let monitor_known = unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool();
    // SAFETY: plain queries on the handle.
    let (visible, minimized, style) = unsafe {
        (
            IsWindowVisible(hwnd).as_bool(),
            IsIconic(hwnd).as_bool(),
            GetWindowLongPtrW(hwnd, GWL_STYLE) as u32,
        )
    };
    Some(ForegroundWindow {
        rect: rect_of(rect),
        // Unknown monitor: an empty rectangle is never covered.
        monitor: if monitor_known {
            rect_of(info.rcMonitor)
        } else {
            Rect::default()
        },
        exe: executable_path(pid).map(|path| file_name(&path)),
        title: window_title(hwnd),
        class: class_name(hwnd),
        // SAFETY: no preconditions.
        own_process: pid == unsafe { GetCurrentProcessId() },
        visible,
        minimized,
        cloaked: is_cloaked(hwnd),
        decorated: style & (WS_CAPTION.0 | WS_THICKFRAME.0) != 0,
    })
}

fn rect_of(rect: RECT) -> Rect {
    Rect::new(rect.left, rect.top, rect.right, rect.bottom)
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: the out-buffer is a live u32, its size is passed.
    let result = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    result.is_ok() && cloaked != 0
}

fn class_name(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: the slice is the output buffer.
    let length = unsafe { GetClassNameW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..usize::try_from(length).unwrap_or(0)])
}

/// Window title (what the title bar would show), possibly empty. Reads the
/// text of another process's window without sending it a message.
fn window_title(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: the slice is the output buffer.
    let length = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..usize::try_from(length).unwrap_or(0)])
}

/// Full image path of the process; `None` when the process cannot be opened
/// (elevated, protected) or has no path.
fn executable_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: plain call; the handle is closed below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buffer = [0u16; 1024];
    let mut length = buffer.len() as u32;
    // SAFETY: `buffer` and `length` describe the same live storage.
    let result = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    };
    // SAFETY: the handle came from OpenProcess above and is not used again.
    let _ = unsafe { CloseHandle(process) };
    result.ok()?;
    let path = String::from_utf16_lossy(&buffer[..length as usize]);
    (!path.trim().is_empty()).then_some(path)
}

/// Lowercase file name of a path.
fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .trim()
        .to_lowercase()
}
