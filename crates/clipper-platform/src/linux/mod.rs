//! Linux platform primitives. Mirrors the public API of the Windows
//! counterparts used by shared code.

pub mod dialog;
pub mod disk;
pub mod shell;
pub mod single_instance;
pub mod startup;
pub mod system_info;
pub mod watch;

/// Error text of every backend that is not written yet.
pub(crate) const NOT_YET_SUPPORTED: &str = "not yet supported on Linux";
