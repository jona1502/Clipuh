//! Hardware encoder backends.

#[cfg(target_os = "linux")]
pub mod gstreamer_vaapi;
#[cfg(target_os = "windows")]
pub mod media_foundation;
#[cfg(target_os = "windows")]
pub mod packet_encoder;

#[cfg(target_os = "linux")]
pub mod linux;
