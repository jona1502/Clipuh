//! Hardware video encoding. Windows uses Media Foundation hardware MFTs
//! (NVENC, AMF, Quick Sync); Linux uses GStreamer's VA-API (AMD and
//! Intel) and NVENC (NVIDIA) H.264 encoders. Neither ever falls back to software encoding.
//!
//! `unsafe` is denied crate-wide and allowed only inside the Windows FFI
//! backend, where each call documents its invariants. The Linux backend is
//! entirely safe code.
#![deny(unsafe_code)]

pub mod backends;
pub mod codecs;

/// `VEN_xxxx` of this machine's primary hardware H.264 encoder (looked up
/// once); `None` when there is none, it reports no vendor, or on a platform
/// without a backend.
pub fn primary_hardware_vendor() -> Option<&'static str> {
    #[cfg(target_os = "windows")]
    {
        backends::media_foundation::primary_hardware_vendor()
    }
    #[cfg(target_os = "linux")]
    {
        backends::gstreamer_vaapi::primary_hardware_vendor()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        None
    }
}
