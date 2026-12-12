//! Linux screen capture: org.freedesktop.portal.ScreenCast plus PipeWire.
//!
//! Mirrors the Windows module: `list_sources` -> `CaptureSession::start` ->
//! `try_next_frame` polled by the recorder after a [`CaptureSignal::FrameArrived`]
//! wake-up. Frames carry timestamps in 100 ns ticks on the clock of
//! `clipper_audio::os::qpc_now_ticks`.
// TODO(linux): implement with `ashpd` (portal session, source selection, the
// PipeWire node) and `pipewire-rs` / GStreamer `pipewiresrc`. The frame
// payload (DMA-BUF / GStreamer buffer) is defined by the real backend.

use clipper_core::recording::CaptureSource;

pub use crate::{CaptureSignal, SignalHandler};

/// Why capture could not start or continue.
#[derive(Debug)]
pub enum CaptureError {
    /// Screen capture is not available (yet) on this system.
    Unsupported,
    /// The monitor or window no longer exists or cannot be captured.
    SourceUnavailable(String),
    /// Portal, PipeWire or D-Bus failure with context.
    Os(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("screen capture is not yet supported on Linux"),
            Self::SourceUnavailable(name) => write!(f, "capture source unavailable: {name}"),
            Self::Os(message) => write!(f, "capture failed: {message}"),
        }
    }
}

impl std::error::Error for CaptureError {}

/// Lists capturable monitors and windows (the portal asks the user instead).
pub fn list_sources() -> Result<Vec<CaptureSource>, CaptureError> {
    Err(CaptureError::Unsupported)
}

/// An active capture of one source. Dropping it stops capture.
pub struct CaptureSession;

impl CaptureSession {
    pub fn start(_source: &CaptureSource, _signal: SignalHandler) -> Result<Self, CaptureError> {
        Err(CaptureError::Unsupported)
    }

    /// Current source content size in pixels.
    pub fn size(&self) -> (u32, u32) {
        (0, 0)
    }

    /// Paces capture to the target frame rate. Returns `false` when the
    /// source cannot be paced.
    pub fn set_target_fps(&self, _fps: u32) -> bool {
        false
    }

    /// Frames delivered so far, including superseded ones. Diagnostics only.
    pub fn frames_delivered(&self) -> u64 {
        0
    }

    /// Returns the newest pending frame, if any. Handles source resize.
    pub fn try_next_frame(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
        Ok(None)
    }
}

/// A captured frame, valid until dropped (it belongs to a PipeWire buffer).
pub struct CapturedFrame;

impl CapturedFrame {
    /// Time in 100 ns ticks on the shared monotonic timeline.
    pub fn timestamp(&self) -> i64 {
        0
    }

    /// Valid content size inside the frame.
    pub fn content_size(&self) -> (u32, u32) {
        (0, 0)
    }
}
