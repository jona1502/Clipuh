//! Linux media backends (GStreamer). Each file mirrors the public API of the
//! Windows Media Foundation module of the same name; `lib.rs` re-exports them
//! at the crate root, so shared code uses `clipper_media::player::Player` etc.
//! on every OS.

pub mod audio;
mod audio_preview;
pub mod exact;
pub mod notification_sound;
pub mod player;
pub mod thumbnail;
pub mod trim;

/// Error text of every backend that is not written yet.
pub(crate) const NOT_YET_SUPPORTED: &str =
    "media playback and editing are not yet supported on Linux";

/// Initialises GStreamer (idempotent).
pub(crate) fn init() -> Result<(), String> {
    gstreamer::init().map_err(|error| format!("GStreamer could not start: {error}"))
}
