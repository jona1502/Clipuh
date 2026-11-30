//! Modal message boxes for errors that happen without a usable main window
//! (startup failures, crashes). A GUI-subsystem process has no console, so
//! these are the only way such errors reach the user.

use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_TASKMODAL, MB_YESNO,
    MESSAGEBOX_RESULT, MESSAGEBOX_STYLE, MessageBoxW,
};
use windows::core::HSTRING;

/// Shows a blocking error box with `title` and `text` and returns when the
/// user closes it. Without an interactive desktop it returns immediately.
///
/// The box runs on a fresh thread: on a thread whose message loop is ending
/// or unwinding (the UI thread in a panic) `MessageBoxW` returns at once
/// without showing anything.
pub fn show_error(title: &str, text: &str) {
    show(title, text, MB_OK | MB_ICONERROR);
}

/// Asks a yes/no question and waits for the answer. `false` if it could not
/// be shown. Runs on its own thread like [`show_error`].
pub fn confirm(title: &str, text: &str) -> bool {
    show(title, text, MB_YESNO | MB_ICONQUESTION) == Some(IDYES)
}

fn show(title: &str, text: &str, style: MESSAGEBOX_STYLE) -> Option<MESSAGEBOX_RESULT> {
    let title = HSTRING::from(title);
    let text = HSTRING::from(text);
    let shown = std::thread::Builder::new()
        .name("clipuh-message-box".into())
        .spawn(move || {
            // SAFETY: both strings are valid NUL-terminated UTF-16 for the
            // call; no owner window.
            unsafe { MessageBoxW(None, &text, &title, style | MB_TASKMODAL | MB_SETFOREGROUND) }
        });
    shown.ok()?.join().ok()
}
