//! Volume free/total space.
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeSpace {
    pub total_bytes: u64,
    /// Free bytes available to the calling user (respects quotas).
    pub free_bytes: u64,
}

/// Space on the volume holding `path`. Walks up to the nearest existing
/// ancestor (the recordings folder may not exist yet).
pub fn volume_space(path: &Path) -> io::Result<VolumeSpace> {
    let existing = path
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.exists())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no existing ancestor"))?;
    let stat = rustix::fs::statvfs(existing).map_err(io::Error::from)?;
    let block = if stat.f_frsize != 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    Ok(VolumeSpace {
        total_bytes: stat.f_blocks.saturating_mul(block),
        free_bytes: stat.f_bavail.saturating_mul(block),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_and_missing_paths() {
        let dir = std::env::temp_dir();
        for p in [dir.clone(), dir.join("clipper-no-such-dir").join("x")] {
            let s = volume_space(&p).unwrap();
            assert!(s.total_bytes > 0 && s.free_bytes <= s.total_bytes);
        }
    }

    #[test]
    fn relative_nonexistent_without_ancestor_errors() {
        assert!(volume_space(Path::new("")).is_err());
    }
}
