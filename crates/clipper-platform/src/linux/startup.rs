//! Launch at sign-in.
// TODO(linux): an XDG autostart entry (`~/.config/autostart/clipuh.desktop`)
// or the Background portal.

use std::io::Result;
use std::path::Path;

/// The command the desktop runs at sign-in.
pub fn launch_command(executable: &Path) -> String {
    format!("\"{}\"", executable.display())
}

/// Whether autostart is set up and starts `executable`.
pub fn is_enabled(_executable: &Path) -> Result<bool> {
    Ok(false)
}

/// Sets autostart up for `executable` (the installer calls this).
pub fn adopt(_executable: &Path) -> Result<()> {
    Err(super::unsupported("autostart"))
}

/// Removes autostart (the uninstaller calls this).
pub fn release(_executable: &Path) -> Result<()> {
    Ok(())
}

/// Turns autostart on or off.
pub fn set_enabled(_executable: &Path, enabled: bool) -> Result<()> {
    if enabled {
        Err(super::unsupported("autostart"))
    } else {
        Ok(())
    }
}
