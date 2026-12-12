//! Probing and lossless trimming of clips.
// TODO(linux): GStreamer discoverer for `probe`; `trim` remuxes (qtdemux !
// mp4mux, no re-encode) from the keyframe at or before `start`.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub use crate::model::{MediaInfo, TrimError, TrimOutcome, export_path};

/// Reads duration, video size and audio track count without decoding.
pub fn probe(path: &Path) -> Result<MediaInfo, TrimError> {
    if !path.is_file() {
        return Err(TrimError::SourceMissing);
    }
    Err(TrimError::Media(super::NOT_YET_SUPPORTED.into()))
}

/// Copies `[start, end)` of `source` into `destination` without re-encoding.
/// Blocking: callers run it on a background thread. `progress` receives
/// 0.0..=1.0; `cancel` is polled.
pub fn trim(
    source: &Path,
    _destination: &Path,
    _start: Duration,
    _end: Duration,
    _progress: &mut dyn FnMut(f32),
    _cancel: &AtomicBool,
) -> Result<TrimOutcome, TrimError> {
    if !source.is_file() {
        return Err(TrimError::SourceMissing);
    }
    Err(TrimError::Media(super::NOT_YET_SUPPORTED.into()))
}
