//! Test app for the real update path, without touching an installed clipuh
//! or its settings. scripts/release/test-update.ps1 packages it twice with
//! `vpk` and lets the old version update itself from a local folder.
//!
//! Reads the release folder (or URL) from `CLIPUH_PROBE_FEED` and appends what it does
//! to the file in `CLIPUH_PROBE_LOG`. With `--no-restart`, a downloaded update is
//! installed without starting the app again.

#[cfg(windows)]
fn main() {
    use std::io::Write;

    clipper_update::run_startup_hooks(|| {}, || {});
    let (Some(feed), Some(log)) = (
        std::env::var_os("CLIPUH_PROBE_FEED"),
        std::env::var_os("CLIPUH_PROBE_LOG"),
    ) else {
        return;
    };
    let say = |line: String| {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log);
        writeln!(file.expect("probe log"), "{line}").expect("probe log");
    };
    let exe = std::env::current_exe().expect("own path");
    let version = std::fs::read_to_string(exe.with_file_name("probe-version.txt"));
    say(format!("started {}", version.unwrap_or_default().trim()));

    let source = velopack::sources::AutoSource::new(&feed.to_string_lossy());
    let Some(updater) = clipper_update::Updater::with_source(source) else {
        return say("not installed".into());
    };
    if let Some(ready) = updater.downloaded() {
        // Reached only if a downloaded update was not installed on its own.
        say(format!("pending {}", ready.version()));
        let restart = !std::env::args().any(|argument| argument == "--no-restart");
        return match ready.install_after_exit(restart) {
            Ok(()) if restart => say(format!("installing {}", ready.version())),
            Ok(()) => say(format!("installing {} without restart", ready.version())),
            Err(error) => say(format!("install failed: {error}")),
        };
    }
    match updater.check() {
        Ok(None) => say("up to date".into()),
        Ok(Some(update)) => match updater.download(&update, |_| {}) {
            Ok(ready) => say(format!("downloaded {}", ready.version())),
            Err(error) => say(format!("download failed: {error}")),
        },
        Err(error) => say(format!("check failed: {error}")),
    }
}

#[cfg(not(windows))]
fn main() {}
