//! Shell actions: open a file with its default app, reveal it in the file
//! manager, move it to the trash.
// TODO(linux): xdg-open / org.freedesktop.portal.OpenURI, FileManager1 on
// D-Bus, org.freedesktop.portal.Trash.

use std::io::{Error, ErrorKind, Result};
use std::path::Path;

fn not_found(path: &Path) -> Error {
    Error::new(
        ErrorKind::NotFound,
        format!("{} does not exist", path.display()),
    )
}

/// Opens `path` (file or folder) with its default handler.
pub fn open_path(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(not_found(path));
    }
    Err(super::unsupported("opening files"))
}

/// Shows `path` selected in the file manager.
pub fn reveal_in_folder(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(not_found(path));
    }
    Err(super::unsupported("revealing files"))
}

/// Moves `path` to the trash; the file is kept on failure.
pub fn recycle_file(_path: &Path) -> Result<()> {
    Err(super::unsupported("moving files to the trash"))
}
