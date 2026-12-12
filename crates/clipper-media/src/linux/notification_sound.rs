//! Decoding a notification sound the user picked into a 16-bit 48 kHz stereo
//! WAV image (at most 10 s, not silent, peaks at -1 dBFS).
// TODO(linux): decode WAV and MP3 with GStreamer, then `finish`/`encode_wav`
// as in the Windows module.

use std::path::Path;
use std::time::Duration;

/// File extensions the import accepts (lowercase).
pub const SUPPORTED_EXTENSIONS: [&str; 2] = ["wav", "mp3"];
/// Largest source file read.
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Longest notification sound.
pub const MAX_DURATION: Duration = Duration::from_secs(10);
/// Peaks are brought down to -1 dBFS (never amplified).
pub const PEAK_CEILING: f32 = 0.891;

#[derive(Debug, PartialEq, Eq)]
pub enum ImportError {
    Unsupported,
    TooLarge,
    TooLong,
    Silent,
    /// The file could not be decoded (corrupt or not really audio).
    Decode(String),
    /// Reading the source file failed.
    Io(String),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("Choose a WAV or MP3 file."),
            Self::TooLarge => f.write_str("The file is larger than 50 MB."),
            Self::TooLong => f.write_str("Notification sounds can be at most 10 seconds long."),
            Self::Silent => f.write_str("The sound is silent."),
            Self::Decode(error) => write!(f, "The file could not be read as audio: {error}"),
            Self::Io(error) => write!(f, "The file could not be read: {error}"),
        }
    }
}

impl std::error::Error for ImportError {}

/// `true` for a file name with a supported extension.
pub fn is_supported(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            SUPPORTED_EXTENSIONS
                .iter()
                .any(|supported| extension.eq_ignore_ascii_case(supported))
        })
}

/// Decodes `path` into a canonical WAV image. Blocking; run off the UI thread.
pub fn decode_to_wav(path: &Path) -> Result<Vec<u8>, ImportError> {
    if !is_supported(path) {
        return Err(ImportError::Unsupported);
    }
    Err(ImportError::Decode(super::NOT_YET_SUPPORTED.into()))
}
