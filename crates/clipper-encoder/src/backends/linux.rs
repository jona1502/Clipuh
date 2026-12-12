//! Hardware H.264 encoding on Linux: GStreamer with VA-API (`vah264enc`).
//!
//! Mirrors the roles of the Windows `media_foundation` (file encoder with
//! audio) and `packet_encoder` (replay packets on the `clipper-replay`
//! timeline) backends; the frame payload differs (a D3D11 texture on Windows).
// TODO(linux): implement with `gstreamer-rs`; never fall back to software
// encoding. The shared tuning lives in `crate::codecs`.

/// Why an encoder could not start or continue.
#[derive(Debug)]
pub enum EncoderError {
    /// No hardware H.264 encoder is available (no silent CPU fallback).
    NoHardwareEncoder,
    /// The encoder rejected the requested format (resolution, fps, profile).
    UnsupportedFormat(String),
    DiskFull,
    AccessDenied,
    /// GStreamer failure with context.
    Os(String),
}

impl std::fmt::Display for EncoderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoHardwareEncoder => f.write_str("no hardware H.264 encoder is available"),
            Self::UnsupportedFormat(detail) => {
                write!(f, "the hardware encoder does not support {detail}")
            }
            Self::DiskFull => f.write_str("the output disk is full"),
            Self::AccessDenied => f.write_str("no permission to write the output file"),
            Self::Os(message) => write!(f, "encoder failed: {message}"),
        }
    }
}

impl std::error::Error for EncoderError {}

/// Names of the available hardware H.264 encoders.
pub fn hardware_h264_encoders() -> Result<Vec<String>, EncoderError> {
    Err(EncoderError::NoHardwareEncoder)
}

/// Vendor (`VEN_xxxx`) of this machine's primary hardware H.264 encoder,
/// looked up once; `None` when there is none or it reports no vendor.
pub fn primary_hardware_vendor() -> Option<&'static str> {
    None
}
