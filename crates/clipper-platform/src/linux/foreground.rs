//! Samples the foreground window for the "only while a game is in the
//! foreground" replay setting. The decision itself is pure and lives in
//! `clipper_core::game`; this module only reads the facts from the desktop.
// TODO(linux): no portable way on Wayland; per-compositor (KDE, wlr) backends.

use clipper_core::game::{ForegroundWindow, NotificationState};

/// What the shell says about full-screen applications right now.
pub fn notification_state() -> NotificationState {
    NotificationState::Unknown
}

/// The foreground window, `None` while there is none or it cannot be read.
pub fn foreground_window() -> Option<ForegroundWindow> {
    None
}
