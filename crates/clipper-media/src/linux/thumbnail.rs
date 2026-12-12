//! One-frame poster thumbnails and timeline strips.
// TODO(linux): GStreamer (`uridecodebin` ! `videoconvert` ! `appsink`).

use std::path::Path;
use std::time::Duration;

pub use crate::model::Thumbnail;

/// Decodes one frame (~10% in, clamped to 0.5..=1 s) and downscales it to at
/// most `max_width` pixels wide. Blocking: run off the UI thread.
pub fn thumbnail(_path: &Path, _max_width: u32) -> Result<Thumbnail, String> {
    Err(super::NOT_YET_SUPPORTED.into())
}

/// Real timeline frames, at most `count` (<= 12) of at most `max_width`
/// (<= 160) px. Dropping the receiver cancels extraction.
pub fn strip(
    _path: &Path,
    _count: usize,
    _max_width: u32,
) -> async_channel::Receiver<Result<(Duration, Thumbnail), String>> {
    let (sender, receiver) = async_channel::bounded(2);
    let _ = sender.try_send(Err(super::NOT_YET_SUPPORTED.into()));
    receiver
}
