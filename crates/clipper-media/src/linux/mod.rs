//! Linux backend: GStreamer (VA-API hardware H.264) plus the pure-Rust MP4
//! pieces of `clipper-replay`. Mirrors the public API of the Windows modules.

pub mod audio;
pub mod exact;
pub mod thumbnail;
pub mod trim;

/// Initialises GStreamer (idempotent).
pub(crate) fn init() -> Result<(), String> {
    gstreamer::init().map_err(|error| format!("GStreamer could not start: {error}"))
}
