//! Desktop notifications, notification sounds and overlay helpers.
//!
//! Mirrors `windows::notify`. Native notifications go to the
//! `org.freedesktop.Notifications` daemon (see [`DesktopNotifier`]); sounds are
//! played by the first available PipeWire/PulseAudio/ALSA command line player,
//! so no audio library is linked. Wayland has no client-side window
//! positioning, always-on-top or global fullscreen queries, so the overlay
//! helpers degrade (documented per function) and the app should use native
//! notifications instead of its own toast window.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

use super::tray::{Balloon, BalloonKind};

/// Exclusive fullscreen does not exist on Wayland (compositors always
/// composite notifications over games); always false.
pub fn exclusive_fullscreen_active() -> bool {
    false
}

/// True when the notification daemon reports "do not disturb" (the
/// `Inhibited` property of `org.freedesktop.Notifications`, implemented by
/// KDE Plasma and recent GNOME). False when unknown or no daemon runs.
pub fn notification_quiet_time_active() -> bool {
    inhibited().unwrap_or(false)
}

fn inhibited() -> zbus::Result<bool> {
    let connection = zbus::blocking::Connection::session()?;
    let properties = zbus::blocking::fdo::PropertiesProxy::builder(&connection)
        .destination("org.freedesktop.Notifications")?
        .path("/org/freedesktop/Notifications")?
        .build()?;
    let value = properties.get(
        zbus::names::InterfaceName::try_from("org.freedesktop.Notifications")?,
        "Inhibited",
    )?;
    Ok(bool::try_from(zbus::zvariant::Value::from(value)).unwrap_or(false))
}

/// A Wayland client cannot place or raise its own window without activating
/// it, so the in-app overlay toast is unsupported: always
/// `ErrorKind::Unsupported`. Use [`DesktopNotifier`] instead.
pub fn show_without_activation(
    _hwnd: isize,
    _width: i32,
    _height: i32,
    _margin: i32,
) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

/// The pointer position over a window is only known to that window on
/// Wayland; always false.
pub fn cursor_over_window(_hwnd: isize) -> bool {
    false
}

/// clipuh's default clip-saved sound, embedded unmodified.
pub const DEFAULT_SOUND_WAV: &[u8] =
    include_bytes!("../../../../assets/sounds/clipuh_05_synth_check.wav");

/// Players tried in order; each takes the file as its last argument.
const PLAYERS: &[(&str, &[&str])] = &[("pw-play", &[]), ("paplay", &[]), ("aplay", &["-q"])];

fn play_file(path: &Path) -> bool {
    PLAYERS.iter().any(|(program, args)| {
        Command::new(program)
            .args(*args)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// Writes the embedded WAV once per user to the runtime directory.
fn bundled_default_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let path = dir.join("clipuh-default-sound.wav");
    let current = std::fs::metadata(&path).is_ok_and(|m| m.len() == DEFAULT_SOUND_WAV.len() as u64);
    if !current {
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        let mut file = std::fs::File::create(&tmp).ok()?;
        file.write_all(DEFAULT_SOUND_WAV).ok()?;
        drop(file);
        std::fs::rename(&tmp, &path).ok()?;
    }
    Some(path)
}

fn spawn_detached(path: PathBuf) {
    let _ = std::thread::Builder::new()
        .name("clipper-sound".into())
        .spawn(move || {
            play_file(&path);
        });
}

fn theme_sound(name: &str) -> Option<PathBuf> {
    ["oga", "ogg", "wav"]
        .iter()
        .map(|ext| PathBuf::from(format!("/usr/share/sounds/freedesktop/stereo/{name}.{ext}")))
        .find(|p| p.is_file())
}

/// Short system notification sound; returns immediately.
pub fn play_notification_sound() {
    if let Some(path) = theme_sound("message").or_else(bundled_default_path) {
        spawn_detached(path);
    }
}

/// The system error sound, for a clip that could not be saved (never the
/// clip-saved sound). Returns immediately.
pub fn play_error_sound() {
    if let Some(path) = theme_sound("dialog-error") {
        spawn_detached(path);
    }
}

/// A single idle worker owns custom sound file loading and playback. Sending
/// never waits for a file, audio device or earlier sound. The one-slot
/// mailbox and 500 ms suppression prevent notification bursts from building a
/// backlog or overlapping sounds.
#[derive(Clone)]
pub struct NotificationSoundPlayer {
    sender: Option<SyncSender<Option<PathBuf>>>,
}

impl Default for NotificationSoundPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationSoundPlayer {
    pub fn new() -> Self {
        let (sender, receiver) = sync_channel::<Option<PathBuf>>(1);
        let worker = std::thread::Builder::new()
            .name("notification-sound".into())
            .spawn(move || {
                let mut previous = None::<Instant>;
                while let Ok(custom) = receiver.recv() {
                    if previous.is_some_and(|at| at.elapsed() < Duration::from_millis(500)) {
                        continue;
                    }
                    previous = Some(Instant::now());
                    play_custom_or_default(custom.as_deref());
                    let _ = receiver.try_recv();
                }
            });
        Self {
            sender: worker.ok().map(|_| sender),
        }
    }

    pub fn play(&self, custom: Option<PathBuf>) {
        if let Some(sender) = &self.sender {
            let _ = sender.try_send(custom);
        } else {
            play_notification_sound();
        }
    }
}

/// Plays `custom` (a regular file up to 5 MiB) or else the bundled sound.
/// Returns true when the custom file played.
fn play_custom_or_default(custom: Option<&Path>) -> bool {
    if let Some(path) = custom.filter(|path| {
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= 5 * 1024 * 1024)
    }) && play_file(path)
    {
        return true;
    }
    if !bundled_default_path().is_some_and(|path| play_file(&path)) {
        // Run on the worker already: the detached helper is fine here.
        play_notification_sound();
    }
    false
}

/// Sends native notifications to the freedesktop notification daemon from a
/// worker thread, so callers never wait on D-Bus. The queue is bounded: while
/// the daemon is slow or absent, further notifications are dropped rather than
/// piling up stale alerts. The worker ends when every clone is dropped.
#[derive(Clone)]
pub struct DesktopNotifier {
    sender: Option<SyncSender<Balloon>>,
}

/// Pending notifications beyond this are dropped.
const MAX_PENDING: usize = 3;

impl DesktopNotifier {
    pub fn new() -> Self {
        let (sender, receiver) = sync_channel::<Balloon>(MAX_PENDING);
        let worker = std::thread::Builder::new()
            .name("clipper-notify".into())
            .spawn(move || {
                while let Ok(balloon) = receiver.recv() {
                    if let Err(error) = show_balloon(&balloon) {
                        log::warn!("desktop notification failed: {error}");
                    }
                }
            });
        Self {
            sender: worker.ok().map(|_| sender),
        }
    }

    /// Queues `balloon` without blocking; false when the worker is gone. A
    /// full queue drops the notification and still returns true.
    pub fn notify(&self, balloon: Balloon) -> bool {
        match &self.sender {
            Some(sender) => !matches!(
                sender.try_send(balloon),
                Err(std::sync::mpsc::TrySendError::Disconnected(_))
            ),
            None => false,
        }
    }
}

impl Default for DesktopNotifier {
    fn default() -> Self {
        Self::new()
    }
}

/// Shows one notification synchronously (call from a worker thread).
pub fn show_balloon(balloon: &Balloon) -> Result<(), notify_rust::error::Error> {
    use notify_rust::{Hint, Notification, Urgency};
    let (urgency, icon, timeout_ms) = match balloon.kind {
        BalloonKind::Info => (Urgency::Normal, "clipuh", 5_000),
        BalloonKind::Warning => (Urgency::Normal, "dialog-warning", 8_000),
        BalloonKind::Error => (Urgency::Critical, "dialog-error", 0),
    };
    Notification::new()
        .appname("clipuh")
        .summary(&balloon.title)
        .body(&balloon.body)
        .icon(icon)
        .urgency(urgency)
        .hint(Hint::DesktopEntry("clipuh".into()))
        .hint(Hint::SuppressSound(true))
        .timeout(notify_rust::Timeout::Milliseconds(timeout_ms))
        .show()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_default_is_the_approved_wav() {
        assert_eq!(&DEFAULT_SOUND_WAV[0..4], b"RIFF");
        assert_eq!(&DEFAULT_SOUND_WAV[8..12], b"WAVE");
        assert_eq!(DEFAULT_SOUND_WAV.len(), 138_284);
    }

    #[test]
    fn play_never_blocks_on_a_full_mailbox() {
        let (sender, receiver) = sync_channel(1);
        let player = NotificationSoundPlayer {
            sender: Some(sender),
        };
        player.play(Some(PathBuf::from("first.wav")));
        player.play(Some(PathBuf::from("second.wav")));
        assert_eq!(
            receiver.try_recv().unwrap(),
            Some(PathBuf::from("first.wav"))
        );
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn overlay_helpers_degrade() {
        assert!(!exclusive_fullscreen_active());
        assert!(!cursor_over_window(0));
        assert_eq!(
            show_without_activation(0, 1, 1, 1).unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn notifier_queue_is_bounded_and_never_blocks() {
        let (sender, receiver) = sync_channel(MAX_PENDING);
        let notifier = DesktopNotifier {
            sender: Some(sender),
        };
        for n in 0..10 {
            assert!(notifier.notify(Balloon {
                kind: BalloonKind::Info,
                title: n.to_string(),
                body: String::new(),
                sound: false,
            }));
        }
        assert_eq!(receiver.try_iter().count(), MAX_PENDING);
        drop(receiver);
        let balloon = Balloon {
            kind: BalloonKind::Info,
            title: String::new(),
            body: String::new(),
            sound: false,
        };
        assert!(!notifier.notify(balloon));
    }

    #[test]
    #[ignore = "needs a notification daemon, audio output and a desktop session"]
    fn live_notification_sound_and_inhibited() {
        show_balloon(&Balloon {
            kind: BalloonKind::Info,
            title: "clipuh test".into(),
            body: "Clip saved".into(),
            sound: false,
        })
        .unwrap();
        println!("inhibited = {}", notification_quiet_time_active());
        assert!(!play_custom_or_default(None));
        assert!(bundled_default_path().unwrap().is_file());
    }
}
