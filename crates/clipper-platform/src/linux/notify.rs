//! Overlay helpers: fullscreen detection, non-activating show, notification sound.
// TODO(linux): notification sound through GStreamer / PipeWire, overlay
// placement through the compositor (layer-shell where available).

use std::path::PathBuf;

/// True when an exclusive-fullscreen app is running; overlays cannot appear
/// above it.
pub fn exclusive_fullscreen_active() -> bool {
    false
}

/// True while the desktop asks for no interruptions (do not disturb).
pub fn notification_quiet_time_active() -> bool {
    false
}

/// Turns a hidden top-level window into a topmost, non-activating tool window,
/// sizes it to `width` x `height` logical px, docks it to the bottom-right of
/// the primary work area (`margin` logical px from the edges) and shows it
/// without taking focus. `hwnd` is the raw window handle value.
pub fn show_without_activation(
    _hwnd: isize,
    _width: i32,
    _height: i32,
    _margin: i32,
) -> std::io::Result<()> {
    Err(super::unsupported("overlay windows"))
}

/// True when the mouse pointer is inside the window `hwnd`.
pub fn cursor_over_window(_hwnd: isize) -> bool {
    false
}

/// Short system notification sound; returns immediately.
pub fn play_notification_sound() {}

/// The system error sound, for a clip that could not be saved. Returns
/// immediately.
pub fn play_error_sound() {}

/// clipuh's default clip-saved sound, embedded unmodified
/// (`assets/sounds/clipuh_05_synth_check.wav`).
pub const DEFAULT_SOUND_WAV: &[u8] =
    include_bytes!("../../../../assets/sounds/clipuh_05_synth_check.wav");

/// Plays the clip-saved sound without ever blocking the caller.
#[derive(Clone, Default)]
pub struct NotificationSoundPlayer;

impl NotificationSoundPlayer {
    pub fn new() -> Self {
        Self
    }

    /// Plays `custom` (a sound file) or the bundled default. Stub: silent.
    pub fn play(&self, _custom: Option<PathBuf>) {}
}
