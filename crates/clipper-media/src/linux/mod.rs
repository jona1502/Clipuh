//! Linux backend: GStreamer (VA-API hardware H.264) plus the pure-Rust MP4
//! pieces of `clipper-replay`. Mirrors the public API of the Windows modules.

pub mod audio;
pub mod exact;
pub mod thumbnail;
pub mod trim;
