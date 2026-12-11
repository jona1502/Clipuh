//! Launch on sign-in through an XDG autostart entry,
//! `$XDG_CONFIG_HOME/autostart/clipuh.desktop` (default `~/.config`).
//!
//! The file is the only source of truth: callers read it back instead of
//! trusting a saved flag.

use std::fs;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};

const ENTRY_NAME: &str = "clipuh.desktop";

/// The `Exec` value that starts `executable`: the quoted path, escaped per
/// the Desktop Entry specification.
pub fn launch_command(executable: &Path) -> String {
    let path = executable.to_string_lossy();
    let mut quoted = String::from("\"");
    for c in path.chars() {
        match c {
            // Quoted-argument escapes, then the string-level backslash doubling.
            '\\' => quoted.push_str("\\\\\\\\"),
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(c);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

fn entry_path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".config"))
                .filter(|p| p.is_absolute())
        })
        .ok_or_else(|| Error::new(ErrorKind::NotFound, "no home directory"))?;
    Ok(base.join("autostart").join(ENTRY_NAME))
}

fn desktop_entry(executable: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=clipuh\nComment=Instant Replay recorder\n\
         Exec={}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        launch_command(executable)
    )
}

/// The `Exec` value of the entry, if there is an active one (`Hidden=true`
/// entries count as absent).
fn stored_command(path: &Path) -> Result<Option<String>> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(parse_exec(&content))
}

fn parse_exec(content: &str) -> Option<String> {
    let mut in_entry = false;
    let (mut exec, mut hidden) = (None, false);
    for line in content.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
        } else if in_entry && let Some(v) = line.strip_prefix("Exec=") {
            exec = Some(v.to_string());
        } else if in_entry && line.eq_ignore_ascii_case("Hidden=true") {
            hidden = true;
        }
    }
    if hidden { None } else { exec }
}

/// Whether the entry exists and starts `executable` (a stale entry for a
/// moved executable counts as off).
pub fn is_enabled(executable: &Path) -> Result<bool> {
    Ok(stored_command(&entry_path()?)?.is_some_and(|stored| stored == launch_command(executable)))
}

/// Points an existing entry (of an older installation) at `executable`.
/// Never adds one: launching at sign-in stays the user's choice.
pub fn adopt(executable: &Path) -> Result<()> {
    if stored_command(&entry_path()?)?.is_some() {
        set_enabled(executable, true)?;
    }
    Ok(())
}

/// Removes the entry if it starts `executable`; another installation's entry
/// is kept.
pub fn release(executable: &Path) -> Result<()> {
    if is_enabled(executable)? {
        set_enabled(executable, false)?;
    }
    Ok(())
}

/// Adds or removes the autostart entry for `executable`.
pub fn set_enabled(executable: &Path, enabled: bool) -> Result<()> {
    write_entry(&entry_path()?, executable, enabled)
}

fn write_entry(path: &Path, executable: &Path, enabled: bool) -> Result<()> {
    if !enabled {
        return match fs::remove_file(path) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    let dir = path.parent().ok_or_else(|| Error::other("no parent"))?;
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".{ENTRY_NAME}.{}.tmp", std::process::id()));
    let result = fs::write(&temp, desktop_entry(executable)).and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_command_quotes_paths_with_spaces() {
        assert_eq!(
            launch_command(Path::new("/opt/my apps/clipuh")),
            "\"/opt/my apps/clipuh\""
        );
        assert_eq!(launch_command(Path::new("/a/$b%")), "\"/a/\\\\$b%%\"");
    }

    #[test]
    fn write_read_release_roundtrip() {
        let dir = std::env::temp_dir().join(format!("clipper-startup-{}", std::process::id()));
        let path = dir.join("autostart").join(ENTRY_NAME);
        let exe = Path::new("/opt/x y/clipuh");
        assert_eq!(stored_command(&path).unwrap(), None);
        write_entry(&path, exe, true).unwrap();
        assert_eq!(stored_command(&path).unwrap(), Some(launch_command(exe)));
        let hidden = fs::read_to_string(&path).unwrap() + "Hidden=true\n";
        assert_eq!(parse_exec(&hidden), None);
        write_entry(&path, exe, false).unwrap();
        write_entry(&path, exe, false).unwrap();
        assert_eq!(stored_command(&path).unwrap(), None);
        let _ = fs::remove_dir_all(dir);
    }
}
