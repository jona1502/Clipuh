//! Types and pure helpers shared by the per-OS media backends (Windows Media
//! Foundation in `player`/`thumbnail`/`trim`/`audio`, GStreamer on Linux).
//! Each backend module re-exports what belongs to its public API.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// One decoded preview frame: BGRA8, alpha 255, tightly packed rows.
#[derive(Debug)]
pub struct PlayerFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub position: Duration,
}

#[derive(Clone, Debug)]
pub enum PlayerEvent {
    /// Metadata ready. width/height are the source video size.
    Loaded {
        duration: Duration,
        width: u32,
        height: u32,
        has_audio: bool,
    },
    Frame(Arc<PlayerFrame>),
    /// Playback position, ~every 100 ms while playing and after each seek.
    Position(Duration),
    Playing(bool),
    Ended,
    Error(String),
    /// Nonfatal output-device or multitrack decode failure; video keeps playing.
    AudioError(String),
}

pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    /// Tightly packed BGRA, alpha 255.
    pub bgra: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaInfo {
    pub duration: Duration,
    pub width: u32,
    pub height: u32,
    pub audio_tracks: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrimOutcome {
    pub path: PathBuf,
    /// Actual start in the source (keyframe at or before the request).
    pub start: Duration,
    pub duration: Duration,
}

#[derive(Debug)]
pub enum TrimError {
    SourceMissing,
    InvalidRange,
    /// Destination equals source or already exists.
    DestinationExists,
    Cancelled,
    Media(String),
    Io(std::io::Error),
}

impl std::fmt::Display for TrimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceMissing => f.write_str("the clip file could not be found"),
            Self::InvalidRange => f.write_str("the selected range is not valid"),
            Self::DestinationExists => f.write_str("a file with that name already exists"),
            Self::Cancelled => f.write_str("the export was cancelled"),
            Self::Media(detail) => write!(f, "the clip could not be processed: {detail}"),
            Self::Io(error) => write!(f, "file error: {error}"),
        }
    }
}

impl std::error::Error for TrimError {}

impl From<std::io::Error> for TrimError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// `<stem> (trim 00m12s-00m45s).mp4` next to the source; adds ` 2`, ` 3`, ...
/// until the path doesn't exist. Never returns `source`.
pub fn export_path(source: &Path, start: Duration, end: Duration) -> PathBuf {
    let stem = source
        .file_stem()
        .map_or_else(|| "clip".into(), |s| s.to_string_lossy());
    let mmss = |d: Duration| format!("{:02}m{:02}s", d.as_secs() / 60, d.as_secs() % 60);
    let base = format!("{stem} (trim {}-{})", mmss(start), mmss(end));
    let dir = source.parent().unwrap_or(Path::new(""));
    let mut candidate = dir.join(format!("{base}.mp4"));
    let mut n = 2;
    while candidate == source || candidate.exists() {
        candidate = dir.join(format!("{base} {n}.mp4"));
        n += 1;
    }
    candidate
}

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const MAX_FRAMES: usize = 8192;
pub const MAX_BUCKETS: usize = 16_384;

/// Stereo, interleaved 48 kHz float samples in the original source time domain.
/// Decoded chunks retain their actual stream index. Mixed chunks use u32::MAX.
#[derive(Debug)]
pub struct PcmChunk {
    pub stream_index: u32,
    pub timestamp: Duration,
    pub samples: Vec<f32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WaveformBucket {
    pub peak: f32,
    pub rms: f32,
}
#[derive(Clone, Debug)]
pub struct TrackWaveform {
    pub stream_index: u32,
    pub buckets: Vec<WaveformBucket>,
}
#[derive(Clone, Debug)]
pub struct WaveformSet {
    pub duration: Duration,
    pub tracks: Vec<TrackWaveform>,
}
