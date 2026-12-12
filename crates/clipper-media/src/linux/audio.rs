//! Audio decoding for the editor: stream discovery, PCM decoding, the shared
//! source-time mix and waveform extraction.
// TODO(linux): GStreamer (`decodebin` ! `audioconvert` ! `appsink`, F32LE
// stereo 48 kHz).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use clipper_editor::AudioTrack;

pub use crate::model::{
    CHANNELS, MAX_BUCKETS, MAX_FRAMES, PcmChunk, SAMPLE_RATE, TrackWaveform, WaveformBucket,
    WaveformSet,
};

/// Discovers actual audio streams, including their original indices and format.
pub fn discover(path: &Path) -> Result<Vec<AudioTrack>, String> {
    if !path.is_file() {
        return Err("the clip file could not be found".into());
    }
    Err(super::NOT_YET_SUPPORTED.into())
}

/// A synchronous decoder owned and used by its creating worker thread.
pub struct Decoder {
    pub duration: Duration,
}

impl Decoder {
    pub fn open(_path: &Path, _streams: &[u32]) -> Result<Self, String> {
        Err(super::NOT_YET_SUPPORTED.into())
    }

    pub fn seek(&mut self, _at: Duration) -> Result<(), String> {
        Err(super::NOT_YET_SUPPORTED.into())
    }

    pub fn next(&mut self, _cancel: &AtomicBool) -> Result<Option<PcmChunk>, String> {
        Ok(None)
    }

    pub fn next_stream(
        &mut self,
        _stream_index: u32,
        _cancel: &AtomicBool,
    ) -> Result<Option<PcmChunk>, String> {
        Ok(None)
    }
}

/// Decoder of the editor's mix of all tracks at their gains.
pub struct MixDecoder;

impl MixDecoder {
    pub fn open(_path: &Path, _tracks: &[AudioTrack]) -> Result<Self, String> {
        Err(super::NOT_YET_SUPPORTED.into())
    }

    /// Applies new gains; `true` when the mix can continue without a reset.
    pub fn update_gains(&mut self, _tracks: &[AudioTrack]) -> bool {
        false
    }

    pub fn seek(&mut self, _at: Duration) -> Result<(), String> {
        Err(super::NOT_YET_SUPPORTED.into())
    }

    pub fn next(
        &mut self,
        _max_frames: usize,
        _cancel: &AtomicBool,
    ) -> Result<Option<PcmChunk>, String> {
        Ok(None)
    }
}

/// Extracts peak/RMS buckets of every audio stream. Dropping the receiver
/// cancels; channel capacity is 2.
pub fn waveform(_path: &Path) -> async_channel::Receiver<Result<Arc<WaveformSet>, String>> {
    let (sender, receiver) = async_channel::bounded(2);
    let _ = sender.try_send(Err(super::NOT_YET_SUPPORTED.into()));
    receiver
}
