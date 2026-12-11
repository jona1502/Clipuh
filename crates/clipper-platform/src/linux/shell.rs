//! Shell actions: open a file with its default app, reveal it in the file
//! manager, move it to the trash.
// TODO(linux): xdg-open / org.freedesktop.portal.OpenURI, FileManager1 on
// D-Bus, org.freedesktop.portal.Trash.

use std::io::Result;
use std::path::Path;

/// Opens `path` (file or folder) with its default handler.
pub fn open_path(_path: &Path) -> Result<()> {
    Err(super::unsupported("opening files"))
}

/// Shows `path` selected in the file manager.
pub fn reveal_in_folder(_path: &Path) -> Result<()> {
    Err(super::unsupported("revealing files"))
}

/// Moves `path` to the trash; the file is kept on failure.
pub fn recycle_file(_path: &Path) -> Result<()> {
    Err(super::unsupported("moving files to the trash"))
}
