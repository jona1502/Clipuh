//! Clip playback and non-destructive trimming for the editor. Windows uses
//! Media Foundation (hardware decode, no FFmpeg, no WebView), Linux GStreamer.
//!
//! The module paths (`player`, `thumbnail`, `trim`, `exact`, `audio`,
//! `notification_sound`) are the same on every OS; the per-OS files mirror each
//! other's public API.

mod model;

#[cfg(windows)]
pub mod player;
#[cfg(windows)]
pub mod thumbnail;
#[cfg(windows)]
pub mod trim;

#[cfg(windows)]
pub mod exact;

#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
mod audio_preview;

#[cfg(windows)]
pub mod notification_sound;

// Linux: GStreamer backed implementations of the same public API.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{notification_sound, player};
