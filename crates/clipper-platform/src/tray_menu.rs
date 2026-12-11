//! Platform-neutral tray model: the menu rows, tooltip and notification
//! balloons every tray backend shows. The per-OS `tray` modules re-export it.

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
