//! Tray icon with a menu and desktop notifications.
// TODO(linux): StatusNotifierItem through `ksni`; notifications through
// org.freedesktop.Notifications.

pub use crate::tray_menu::{
    Balloon, BalloonKind, MenuEntry, TrayCommand, TrayMenuState, TrayReplay, menu_entries, tooltip,
};

/// Owner of the tray service; dropping it removes the icon.
pub struct Tray {
    handle: TrayHandle,
}

/// Cheap, `Send` handle for pushing state and balloons to the tray.
#[derive(Clone, Debug)]
pub struct TrayHandle;

impl Tray {
    /// Adds the icon. `on_command` runs on the tray thread and must not block.
    pub fn spawn(_on_command: impl Fn(TrayCommand) + Send + 'static) -> std::io::Result<Self> {
        Err(super::unsupported("the tray icon"))
    }

    pub fn handle(&self) -> TrayHandle {
        self.handle.clone()
    }
}

impl TrayHandle {
    /// Replaces the menu/tooltip state. Cheap; the icon updates asynchronously.
    pub fn set_state(&self, _state: TrayMenuState) {}

    /// Shows a desktop notification. Returns false when it cannot be shown.
    pub fn notify(&self, _balloon: Balloon) -> bool {
        false
    }
}

/// Shows and focuses a (possibly hidden or minimized) top-level window.
pub fn show_window(_hwnd: isize) {}

/// True when the window is visible and the foreground window.
pub fn is_foreground_window(_hwnd: isize) -> bool {
    false
}

/// True when the window is on screen (not hidden to the tray, not minimized).
pub fn is_shown(_hwnd: isize) -> bool {
    true
}

/// Hides a top-level window (it keeps running; [`show_window`] brings it back).
pub fn hide_window(_hwnd: isize) {}
