//! Linux platform primitives. Mirrors the public API of the [`windows`]
//! module for everything shared code uses (see the crate docs); each file here
//! is one backend and is replaced independently.
//!
//! [`windows`]: crate::windows

pub mod dialog;
pub mod disk;
pub mod foreground;
pub mod hotkey;
pub mod notify;
pub mod shell;
pub mod single_instance;
pub mod startup;
pub mod system_info;
pub mod tray;
pub mod watch;

/// Error text of every backend that is not written yet.
pub(crate) const NOT_YET_SUPPORTED: &str = "not yet supported on Linux";
