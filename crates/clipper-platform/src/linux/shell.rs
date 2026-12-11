//! Shell actions: open a file with its default app, reveal it in the file
//! manager, move it to the trash.
//!
//! `open_path` and `reveal_in_folder` return right after their checks; the
//! helper process runs on a short-lived thread and failures are logged.

use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn not_found(path: &Path) -> Error {
    Error::new(
        ErrorKind::NotFound,
        format!("{} does not exist", path.display()),
    )
}

fn quiet(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Opens `path` (file or folder) with its default handler through
/// `xdg-open`. Returns after checking the path.
pub fn open_path(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(not_found(path));
    }
    let mut child = quiet("xdg-open")
        .arg(path)
        .spawn()
        .map_err(|error| Error::new(error.kind(), format!("could not run xdg-open: {error}")))?;
    let path = path.to_path_buf();
    // Reap the helper (xdg-open forks the real handler and returns quickly).
    std::thread::Builder::new()
        .name("shell-open".into())
        .spawn(move || match child.wait() {
            Ok(status) if !status.success() => {
                log::warn!("xdg-open failed for {}: {status}", path.display());
            }
            Ok(_) => {}
            Err(error) => log::warn!("xdg-open wait failed: {error}"),
        })?;
    Ok(())
}

/// Opens the file manager with `path` selected. If the file is gone but its
/// folder exists, opens the folder instead. Returns after checking the path.
pub fn reveal_in_folder(path: &Path) -> Result<()> {
    if !path.exists() {
        return match path.parent() {
            Some(dir) if dir.is_dir() => open_path(dir),
            _ => Err(not_found(path)),
        };
    }
    let path = std::path::absolute(path)?;
    let parent = path.parent().map(Path::to_path_buf);
    std::thread::Builder::new()
        .name("shell-reveal".into())
        .spawn(move || {
            if show_items(&path) {
                return;
            }
            // No FileManager1 service: open the containing folder.
            match parent {
                Some(dir) => {
                    if let Err(error) = open_path(&dir) {
                        log::warn!("reveal fallback failed: {error}");
                    }
                }
                None => log::warn!("cannot reveal {}", path.display()),
            }
        })?;
    Ok(())
}

/// `org.freedesktop.FileManager1.ShowItems` through `dbus-send`; true when
/// the call was answered.
fn show_items(path: &Path) -> bool {
    let uri = file_uri(path);
    quiet("dbus-send")
        .args([
            "--session",
            "--print-reply",
            "--reply-timeout=3000",
            "--dest=org.freedesktop.FileManager1",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
        ])
        .arg(format!("array:string:{uri}"))
        .arg("string:")
        .status()
        .is_ok_and(|status| status.success())
}

/// `file://` URI with percent-encoding of everything outside the unreserved
/// set and `/`.
fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

/// Moves a file to the desktop trash (`gio trash`, else KDE's `kioclient`,
/// else `trash-put`).
///
/// Never deletes permanently: where the file cannot be trashed (no trash on
/// that volume, no helper installed) it is kept and `ErrorKind::Unsupported`
/// is returned.
pub fn recycle_file(path: &Path) -> Result<()> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "path contains an interior NUL",
        ));
    }
    if std::fs::symlink_metadata(path).is_err() {
        return Err(not_found(path));
    }
    let path: PathBuf = std::path::absolute(path)?;
    let attempts: [(&str, Vec<&std::ffi::OsStr>); 3] = [
        (
            "gio",
            vec!["trash".as_ref(), "--".as_ref(), path.as_os_str()],
        ),
        (
            "kioclient6",
            vec!["move".as_ref(), path.as_os_str(), "trash:/".as_ref()],
        ),
        ("trash-put", vec!["--".as_ref(), path.as_os_str()]),
    ];
    for (program, args) in attempts {
        match quiet(program).args(args).status() {
            Ok(status) if status.success() => {
                // `gio` can exit 0 only after the file is gone; verify anyway.
                if std::fs::symlink_metadata(&path).is_err() {
                    return Ok(());
                }
            }
            Ok(_) | Err(_) => {}
        }
    }
    Err(Error::new(
        ErrorKind::Unsupported,
        "the trash is not available for this file, so it was kept",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_encoding() {
        assert_eq!(
            file_uri(Path::new("/home/a b/c#d.mp4")),
            "file:///home/a%20b/c%23d.mp4"
        );
    }

    #[test]
    fn missing_paths_error() {
        let missing = Path::new("/nonexistent-clipper-dir/x.mp4");
        assert_eq!(open_path(missing).unwrap_err().kind(), ErrorKind::NotFound);
        assert_eq!(
            reveal_in_folder(missing).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            recycle_file(missing).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    #[ignore = "needs a desktop session with gio trash"]
    fn recycles_a_file() {
        let path = std::env::temp_dir().join(format!("clipper-trash-{}.txt", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        // /tmp may have no trash; use $HOME for a realistic check.
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
        let in_home = home.join(format!(".clipper-trash-test-{}", std::process::id()));
        std::fs::rename(&path, &in_home)
            .or_else(|_| std::fs::write(&in_home, b"x"))
            .unwrap();
        recycle_file(&in_home).unwrap();
        assert!(!in_home.exists());
    }
}
