//! Screen capture backends. Windows uses Windows Graphics Capture, Linux the
//! ScreenCast portal and PipeWire.
//!
//! Shared code uses [`os`], the module of the current OS. Both modules expose
//! `list_sources`, `CaptureSession` (`start`, `size`, `set_target_fps`,
//! `frames_delivered`, `try_next_frame`), `CapturedFrame` and `CaptureError`;
//! the frame payload differs (a D3D11 texture on Windows).
//!
//! `unsafe` is denied crate-wide and allowed only inside the Windows FFI
//! module, where each call documents its invariants.
#![deny(unsafe_code)]

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

/// The current OS's capture backend.
#[cfg(target_os = "linux")]
pub use self::linux as os;
/// The current OS's capture backend.
#[cfg(target_os = "windows")]
pub use self::windows as os;

/// Notifications raised on a capture worker thread. Handlers must not block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureSignal {
    FrameArrived,
    SourceClosed,
}

pub type SignalHandler = Box<dyn Fn(CaptureSignal) + Send + Sync + 'static>;
