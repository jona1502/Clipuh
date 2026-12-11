//! Volume free/total space.
// TODO(linux): statvfs on the nearest existing ancestor of `path`.

use std::io;
use std::path::Path;

pub use crate::disk_space::VolumeSpace;

/// Space on the volume holding `path`. Walks up to the nearest existing
/// ancestor (the recordings folder may not exist yet).
pub fn volume_space(_path: &Path) -> io::Result<VolumeSpace> {
    Err(super::unsupported("volume space"))
}
