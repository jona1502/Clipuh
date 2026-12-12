//! Audio capture engine.
//!
//! Pipeline: capture backends (one dedicated thread per stream, event-driven
//! WASAPI) -> bounded lock-free rings -> consumer (`read_frames`) ->
//! [`timeline`] alignment -> [`mix`] or separate tracks -> encoder (later).
//!
//! Routing ([`routing`]) guarantees that tracks never overlap, so mixing all
//! tracks never doubles a signal.
//!
//! `unsafe` is denied crate-wide and allowed only inside the Windows FFI
//! module and the documented spots that need it.
#![deny(unsafe_code)]

pub mod defaults;
pub mod desktop;
pub mod gate;
pub mod live;
#[cfg(test)]
mod live_slots_tests;
pub mod mix;
pub mod mixer;
pub mod parts;
pub mod ring;
pub mod routing;
pub mod timeline;
pub mod types;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

/// The current OS's capture engine: [`windows`] on Windows, [`linux`] on Linux.
#[cfg(target_os = "linux")]
pub use self::linux as os;
/// The current OS's capture engine: [`windows`] on Windows, [`linux`] on Linux.
/// Both expose the same API (`AudioCapture`, `DefaultDeviceWatcher`,
/// `list_devices`, `list_audio_applications`, `capabilities`, ...).
#[cfg(target_os = "windows")]
pub use self::windows as os;

pub use defaults::DefaultDevices;
pub use types::*;
