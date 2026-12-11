//! GStreamer implementations of the media API (Linux).

mod audio_preview;
pub mod notification_sound;
pub mod player;

/// Initialises GStreamer (idempotent).
pub(crate) fn init() -> Result<(), String> {
    gstreamer::init().map_err(|error| format!("GStreamer could not start: {error}"))
}
