//! Status-area (tray) icon through the StatusNotifierItem D-Bus protocol.
//!
//! Mirrors `windows::tray`: the UI thread pushes a [`TrayMenuState`] snapshot
//! whenever the app state changes, menu picks and icon clicks come back as
//! [`TrayCommand`]s through the `on_command` callback, which runs on the tray
//! service thread and must not block. Left click (SNI `Activate`) delivers
//! [`TrayCommand::OpenMain`]. Desktop notifications go through
//! [`super::notify::DesktopNotifier`].
//!
//! [`Tray::spawn`] fails (the app should carry on without a tray) when there
//! is no session bus or no `StatusNotifierWatcher`. If the watcher goes away
//! later the icon reappears when it returns.

use std::sync::{Arc, Mutex};

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{CheckmarkItem, MenuItem as KsniItem, StandardItem};

use super::notify::DesktopNotifier;

/// What a tray click or menu pick asks the app to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    OpenMain,
    ToggleReplay,
    SaveClip,
    OpenLibrary,
    OpenRecentClip,
    OpenClipFolder,
    OpenSettings,
    Exit,
}

/// Instant replay as the tray shows it; mirrors the app's replay phase.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TrayReplay {
    #[default]
    Off,
    Starting,
    On,
    /// On, but "only while a game is in the foreground" is set and none is:
    /// nothing is being recorded, the buffer can still be saved.
    Waiting,
    Stopping,
    /// Replay cannot be toggled right now (e.g. a manual recording runs).
    Unavailable,
}

/// Snapshot of the app state the tray menu needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayMenuState {
    pub replay: TrayReplay,
    /// A clip save can be requested right now.
    pub can_save: bool,
    /// The library knows at least one clip.
    pub has_recent_clip: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BalloonKind {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Balloon {
    pub kind: BalloonKind,
    pub title: String,
    pub body: String,
    pub sound: bool,
}

/// One row of the tray menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuEntry {
    Item {
        command: TrayCommand,
        label: &'static str,
        enabled: bool,
        checked: bool,
        default: bool,
    },
    Separator,
}

fn item(command: TrayCommand, label: &'static str, enabled: bool) -> MenuEntry {
    MenuEntry::Item {
        command,
        label,
        enabled,
        checked: false,
        default: false,
    }
}

/// The menu for `state`, top to bottom.
pub fn menu_entries(state: &TrayMenuState) -> Vec<MenuEntry> {
    let (replay_label, replay_enabled, checked) = match state.replay {
        TrayReplay::Off => ("Instant Replay: Off", true, false),
        TrayReplay::On => ("Instant Replay: On", true, true),
        TrayReplay::Waiting => ("Instant Replay: Waiting for a game", true, true),
        TrayReplay::Starting => ("Instant Replay: Starting…", false, false),
        TrayReplay::Stopping => ("Instant Replay: Stopping…", false, true),
        TrayReplay::Unavailable => ("Instant Replay: Unavailable", false, false),
    };
    vec![
        MenuEntry::Item {
            command: TrayCommand::OpenMain,
            label: "Open clipuh",
            enabled: true,
            checked: false,
            default: true,
        },
        MenuEntry::Separator,
        MenuEntry::Item {
            command: TrayCommand::ToggleReplay,
            label: replay_label,
            enabled: replay_enabled,
            checked,
            default: false,
        },
        item(TrayCommand::SaveClip, "Save Last Clip", state.can_save),
        MenuEntry::Separator,
        item(TrayCommand::OpenLibrary, "Open Library", true),
        item(
            TrayCommand::OpenRecentClip,
            "Open Recent Clip",
            state.has_recent_clip,
        ),
        item(TrayCommand::OpenClipFolder, "Open Clip Folder", true),
        item(TrayCommand::OpenSettings, "Settings", true),
        MenuEntry::Separator,
        item(TrayCommand::Exit, "Exit clipuh", true),
    ]
}

/// Hover text for the icon.
pub fn tooltip(state: &TrayMenuState) -> &'static str {
    match state.replay {
        TrayReplay::On => "clipuh · Instant Replay on",
        TrayReplay::Waiting => "clipuh · Instant Replay waiting for a game",
        TrayReplay::Starting => "clipuh · Instant Replay starting",
        TrayReplay::Stopping => "clipuh · Instant Replay stopping",
        TrayReplay::Off | TrayReplay::Unavailable => "clipuh · Instant Replay off",
    }
}

/// Embedded icon sizes (`assets/branding`), decoded lazily into SNI pixmaps.
const ICON_PNGS: &[&[u8]] = &[
    include_bytes!("../../../../assets/branding/clipuh-icon-16.png"),
    include_bytes!("../../../../assets/branding/clipuh-icon-24.png"),
    include_bytes!("../../../../assets/branding/clipuh-icon-32.png"),
    include_bytes!("../../../../assets/branding/clipuh-icon-48.png"),
    include_bytes!("../../../../assets/branding/clipuh-icon-64.png"),
    include_bytes!("../../../../assets/branding/clipuh-icon-128.png"),
];

/// Decodes a PNG into an SNI pixmap (ARGB32, network byte order).
fn decode_icon(bytes: &[u8]) -> Option<ksni::Icon> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buffer).ok()?;
    let pixels = &buffer[..info.buffer_size()];
    let argb = match info.color_type {
        png::ColorType::Rgba => pixels
            .chunks_exact(4)
            .flat_map(|p| [p[3], p[0], p[1], p[2]])
            .collect(),
        png::ColorType::Rgb => pixels
            .chunks_exact(3)
            .flat_map(|p| [255, p[0], p[1], p[2]])
            .collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .chunks_exact(2)
            .flat_map(|p| [p[1], p[0], p[0], p[0]])
            .collect(),
        png::ColorType::Grayscale => pixels.iter().flat_map(|&g| [255, g, g, g]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some(ksni::Icon {
        width: info.width as i32,
        height: info.height as i32,
        data: argb,
    })
}

struct ClipperTray {
    state: TrayMenuState,
    icons: Vec<ksni::Icon>,
    on_command: Box<dyn Fn(TrayCommand) + Send>,
}

impl ClipperTray {
    fn entry(&self, entry: MenuEntry) -> KsniItem<Self> {
        match entry {
            MenuEntry::Separator => KsniItem::Separator,
            MenuEntry::Item {
                command,
                label,
                enabled,
                checked,
                ..
            } if command == TrayCommand::ToggleReplay => CheckmarkItem {
                label: label.into(),
                enabled,
                checked,
                activate: Box::new(move |this: &mut Self| (this.on_command)(command)),
                ..Default::default()
            }
            .into(),
            MenuEntry::Item {
                command,
                label,
                enabled,
                ..
            } => StandardItem {
                label: label.into(),
                enabled,
                activate: Box::new(move |this: &mut Self| (this.on_command)(command)),
                ..Default::default()
            }
            .into(),
        }
    }
}

impl ksni::Tray for ClipperTray {
    fn id(&self) -> String {
        "clipuh".into()
    }

    fn title(&self) -> String {
        "clipuh".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn icon_name(&self) -> String {
        // The embedded pixmaps are used; a themed "clipuh" icon, when
        // installed, takes precedence in hosts that prefer names.
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icons.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: tooltip(&self.state).into(),
            description: String::new(),
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
        }
    }

    /// Left click.
    fn activate(&mut self, _x: i32, _y: i32) {
        (self.on_command)(TrayCommand::OpenMain);
    }

    fn menu(&self) -> Vec<KsniItem<Self>> {
        menu_entries(&self.state)
            .into_iter()
            .map(|entry| self.entry(entry))
            .collect()
    }
}

/// Owner of the tray service; dropping it removes the icon.
pub struct Tray {
    handle: TrayHandle,
}

/// Cheap, `Send` handle for pushing state and notifications to the tray.
#[derive(Clone)]
pub struct TrayHandle {
    inner: Handle<ClipperTrayHandleType>,
    last: Arc<Mutex<TrayMenuState>>,
    notifier: DesktopNotifier,
}

type ClipperTrayHandleType = ClipperTray;

impl std::fmt::Debug for TrayHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrayHandle").finish_non_exhaustive()
    }
}

impl Tray {
    /// Registers the icon with the StatusNotifierWatcher. `on_command` runs on
    /// the tray service thread and must not block. Errors (no session bus, no
    /// tray host) are not fatal for the app.
    pub fn spawn(on_command: impl Fn(TrayCommand) + Send + 'static) -> std::io::Result<Self> {
        let tray = ClipperTray {
            state: TrayMenuState::default(),
            icons: ICON_PNGS.iter().filter_map(|b| decode_icon(b)).collect(),
            on_command: Box::new(on_command),
        };
        let inner = tray.spawn().map_err(std::io::Error::other)?;
        Ok(Self {
            handle: TrayHandle {
                inner,
                last: Arc::new(Mutex::new(TrayMenuState::default())),
                notifier: DesktopNotifier::new(),
            },
        })
    }

    pub fn handle(&self) -> TrayHandle {
        self.handle.clone()
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.handle.inner.shutdown().wait();
    }
}

impl TrayHandle {
    /// Replaces the menu/tooltip state. Unchanged states are ignored.
    pub fn set_state(&self, state: TrayMenuState) {
        {
            let Ok(mut last) = self.last.lock() else {
                return;
            };
            if *last == state {
                return;
            }
            *last = state.clone();
        }
        let _ = self.inner.update(|tray| tray.state = state);
    }

    /// Shows a desktop notification. Returns false when the notification
    /// worker is gone; display itself is up to the notification daemon.
    pub fn notify(&self, balloon: Balloon) -> bool {
        self.notifier.notify(balloon)
    }
}

// Window helpers. Wayland offers no client-side way to show, hide, raise or
// query a foreign top-level by handle, and the Linux UI has no HWND; these
// keep the Windows signatures so shared code compiles. The UI layer should use
// its toolkit's window API on Linux.

/// No-op on Linux (see module note).
pub fn show_window(_hwnd: isize) {}

/// Always false: focus is not queryable by handle on Wayland.
pub fn is_foreground_window(_hwnd: isize) -> bool {
    false
}

/// Always true, so callers never suppress feedback for a window assumed hidden.
pub fn is_shown(_hwnd: isize) -> bool {
    true
}

/// No-op on Linux (see module note).
pub fn hide_window(_hwnd: isize) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(state: &TrayMenuState) -> Vec<&'static str> {
        menu_entries(state)
            .into_iter()
            .filter_map(|e| match e {
                MenuEntry::Item { label, .. } => Some(label),
                MenuEntry::Separator => None,
            })
            .collect()
    }

    #[test]
    fn menu_follows_state() {
        let mut state = TrayMenuState::default();
        assert!(labels(&state).contains(&"Instant Replay: Off"));
        state.replay = TrayReplay::On;
        assert!(labels(&state).contains(&"Instant Replay: On"));
        assert_eq!(tooltip(&state), "clipuh · Instant Replay on");
        let enabled = |state: &TrayMenuState, wanted: TrayCommand| {
            menu_entries(state).into_iter().any(|e| {
                matches!(e, MenuEntry::Item { command, enabled: true, .. } if command == wanted)
            })
        };
        assert!(!enabled(&state, TrayCommand::SaveClip));
        state.can_save = true;
        assert!(enabled(&state, TrayCommand::SaveClip));
        assert!(!enabled(&state, TrayCommand::OpenRecentClip));
    }

    #[test]
    fn embedded_icons_decode() {
        let icons: Vec<_> = ICON_PNGS.iter().filter_map(|b| decode_icon(b)).collect();
        assert_eq!(icons.len(), ICON_PNGS.len());
        for icon in &icons {
            assert_eq!(icon.data.len(), (icon.width * icon.height * 4) as usize);
        }
        assert_eq!(icons[0].width, 16);
        assert!(icons.iter().any(|i| i.data.chunks(4).any(|p| p[0] > 0)));
    }

    #[test]
    fn menu_activation_and_click_deliver_commands() {
        use ksni::Tray as _;
        let (tx, rx) = std::sync::mpsc::channel();
        let mut tray = ClipperTray {
            state: TrayMenuState::default(),
            icons: Vec::new(),
            on_command: Box::new(move |c| tx.send(c).unwrap()),
        };
        tray.activate(0, 0);
        assert_eq!(rx.try_recv().unwrap(), TrayCommand::OpenMain);
        let menu = tray.menu();
        let mut seen = Vec::new();
        for entry in menu {
            match entry {
                KsniItem::Standard(i) => (i.activate)(&mut tray),
                KsniItem::Checkmark(i) => (i.activate)(&mut tray),
                _ => continue,
            }
            seen.push(rx.try_recv().unwrap());
        }
        assert_eq!(seen.len(), 8);
        assert_eq!(seen[7], TrayCommand::Exit);
    }

    #[test]
    #[ignore = "needs a session bus with a StatusNotifierWatcher (run: cargo test -p clipper-platform live -- --ignored --nocapture)"]
    fn live_tray_appears_and_updates() {
        let tray = Tray::spawn(|c| println!("command: {c:?}")).expect("tray host");
        let handle = tray.handle();
        handle.set_state(TrayMenuState {
            replay: TrayReplay::On,
            can_save: true,
            has_recent_clip: true,
        });
        assert!(handle.notify(Balloon {
            kind: BalloonKind::Info,
            title: "clipuh".into(),
            body: "tray test".into(),
            sound: false,
        }));
        std::thread::sleep(std::time::Duration::from_secs(
            std::env::var("TRAY_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(2),
        ));
    }
}
