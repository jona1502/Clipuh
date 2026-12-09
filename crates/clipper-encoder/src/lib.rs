//! Hardware video encoding. Windows uses Media Foundation hardware MFTs
//! (NVENC, AMF, Quick Sync) and never falls back to software encoding.
//!
//! `unsafe` is denied crate-wide and allowed only inside the Windows FFI
//! backend, where each call documents its invariants.
#![deny(unsafe_code)]

pub mod backends;
pub mod codecs;

/// `VEN_xxxx` of this machine's primary hardware H.264 encoder (looked up
/// once); `None` when there is none, it reports no vendor, or off Windows.
pub fn primary_hardware_vendor() -> Option<&'static str> {
    #[cfg(target_os = "windows")]
    {
        backends::media_foundation::primary_hardware_vendor()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}
