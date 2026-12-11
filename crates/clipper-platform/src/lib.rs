//! OS integration shared by capture and encoder backends.
//!
//! Shared code (UI, app, recorder) uses [`os`], which is the module of the
//! current OS: [`windows`] on Windows, [`linux`] on Linux. Both expose the same
//! public API for everything shared code calls (tray, hotkey, dialog,
//! single_instance, startup, notify, shell, disk, watch, system_info,
//! foreground). Windows-only primitives (COM, D3D11) stay in [`windows`] and
//! are only used by Windows backends.
//!
//! `unsafe` is denied crate-wide and allowed only inside the Windows FFI
//! module, where each call documents its invariants.
#![deny(unsafe_code)]

pub mod disk_space;
pub mod hotkey_error;
pub mod tray_menu;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

/// The current OS's platform module.
#[cfg(target_os = "windows")]
pub use self::windows as os;

/// The current OS's platform module.
#[cfg(target_os = "linux")]
pub use self::linux as os;
