//! Exact, non-destructive segment export (decode, cut, re-encode H.264/AAC).
// TODO(linux): GStreamer pipeline with VA-API encode.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::model::{TrimError, TrimOutcome};

/// Exports the ordered source ranges into a new H.264/AAC MP4. Blocking: run
/// on an export worker.
pub fn export(
    _source: &Path,
    _destination: &Path,
    _ranges: &[(Duration, Duration)],
    _progress: &mut dyn FnMut(f32),
    _cancel: &AtomicBool,
) -> Result<TrimOutcome, TrimError> {
    Err(TrimError::Media(super::NOT_YET_SUPPORTED.into()))
}

/// Exports the video selection with the editor's shared source-time audio mix.
pub fn export_audio(
    _source: &Path,
    _destination: &Path,
    _ranges: &[(Duration, Duration)],
    _tracks: &[clipper_editor::AudioTrack],
    _progress: &mut dyn FnMut(f32),
    _cancel: &AtomicBool,
) -> Result<TrimOutcome, TrimError> {
    Err(TrimError::Media(super::NOT_YET_SUPPORTED.into()))
}
