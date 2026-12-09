//! "Is a game in the foreground" and the pause/resume gate built on it, for
//! the optional "Instant Replay only while a game is in the foreground"
//! setting.
//!
//! Everything here is pure: the platform layer samples the foreground window
//! into a [`ForegroundWindow`] and a [`NotificationState`], [`is_game`] decides,
//! and [`ReplayGate`] turns the stream of decisions into debounced pause and
//! resume transitions.

use std::time::{Duration, Instant};

/// A screen rectangle, edges exclusive on the right and bottom like `RECT`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Pixels a window may stay short of an edge and still count as covering it.
const COVER_SLACK: i32 = 2;

impl Rect {
    pub fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    /// `true` when `self` spans all of `other` (a window that overshoots the
    /// monitor, as borderless and maximized windows do, still covers it).
    pub fn covers(&self, other: &Rect) -> bool {
        !other.is_empty()
            && self.left <= other.left + COVER_SLACK
            && self.top <= other.top + COVER_SLACK
            && self.right >= other.right - COVER_SLACK
            && self.bottom >= other.bottom - COVER_SLACK
    }
}

/// What `SHQueryUserNotificationState` says about the shell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotificationState {
    /// Query failed or the answer is not one of the others.
    #[default]
    Unknown,
    /// Normal desktop (`QUNS_ACCEPTS_NOTIFICATIONS`).
    Normal,
    /// A fullscreen app or a window covering the monitor (`QUNS_BUSY`). Also
    /// true for a browser in F11 mode, so it is not used to find games.
    Busy,
    /// An exclusive-mode Direct3D application is full screen
    /// (`QUNS_RUNNING_D3D_FULL_SCREEN`): a game, a video player never is.
    RunningD3dFullScreen,
    /// Presentation settings are applied (`QUNS_PRESENTATION_MODE`).
    Presentation,
    /// Quiet time or an app that asked for no interruptions.
    Quiet,
}

/// The foreground window as the platform layer sampled it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForegroundWindow {
    /// Window rectangle in virtual-screen pixels.
    pub rect: Rect,
    /// Rectangle of the monitor the window is mostly on.
    pub monitor: Rect,
    /// Executable file name of the owning process, lowercase; `None` when it
    /// could not be read (elevated process).
    pub exe: Option<String>,
    /// Window title, possibly empty.
    pub title: String,
    /// Window class name.
    pub class: String,
    /// Owned by this very process (the clipuh window).
    pub own_process: bool,
    pub visible: bool,
    pub minimized: bool,
    /// Hidden by the shell (suspended UWP app, other virtual desktop).
    pub cloaked: bool,
    /// Has a title bar or a sizing frame: a normal application window. Games
    /// that fill the screen are borderless popups.
    pub decorated: bool,
}

/// Window classes of the desktop, the taskbar and other shell surfaces.
const SHELL_CLASSES: &[&str] = &[
    "progman",
    "workerw",
    "shell_traywnd",
    "shell_secondarytraywnd",
    "xamlexplorerhostislandwindow",
    "windows.ui.core.corewindow",
    "foregroundstaging",
    "multitaskingviewframe",
    "taskswitcherwnd",
    "tasklistthumbnailwnd",
];

/// Shell and system programs that are never a game.
const SHELL_EXES: &[&str] = &[
    "explorer.exe",
    "searchhost.exe",
    "searchapp.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "textinputhost.exe",
    "lockapp.exe",
    "logonui.exe",
    "dwm.exe",
    "taskmgr.exe",
];

/// Programs that fill the screen (F11, full-screen video, slide shows) without
/// being games. A program in the user's list is a game regardless.
const NOT_GAMES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "iexplore.exe",
    "vlc.exe",
    "mpv.exe",
    "mpc-hc64.exe",
    "mpc-hc.exe",
    "potplayermini64.exe",
    "wmplayer.exe",
    "powerpnt.exe",
    "mstsc.exe",
    "obs64.exe",
];

/// User-maintained part of the detection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GameRules {
    /// Executable file names (`game.exe`, lowercase) that always count as a
    /// game while their window is in the foreground, windowed or not.
    pub executables: Vec<String>,
}

impl GameRules {
    /// Builds the rules from configured names: trimmed, any folder part
    /// dropped, lowercase, without empty entries and duplicates.
    pub fn from_names<S: AsRef<str>>(names: &[S]) -> Self {
        let mut executables: Vec<String> = Vec::new();
        for name in names {
            let name = name.as_ref().trim();
            let name = name.rsplit(['\\', '/']).next().unwrap_or(name).trim();
            if name.is_empty() {
                continue;
            }
            let name = name.to_lowercase();
            if !executables.contains(&name) {
                executables.push(name);
            }
        }
        Self { executables }
    }

    fn lists(&self, exe: &str) -> bool {
        self.executables.iter().any(|listed| listed == exe)
    }
}

/// Whether the foreground window is a game.
///
/// * Nothing, an invisible, minimized or cloaked window, clipuh itself and the
///   shell (desktop, taskbar, task switcher, start menu) never are.
/// * A program in the user's list always is.
/// * Browsers, video players and slide-show programs are not, even full screen.
/// * Otherwise a game is a borderless window that covers its whole monitor
///   (this is also what exclusive full screen looks like), or whatever the
///   shell reports as an exclusive-mode Direct3D full-screen application.
///
/// Windowed games that are not in the list are not found; that is the one
/// known gap.
pub fn is_game(
    window: Option<&ForegroundWindow>,
    notification: NotificationState,
    rules: &GameRules,
) -> bool {
    let Some(window) = window else {
        return false;
    };
    if !window.visible || window.minimized || window.cloaked || window.own_process {
        return false;
    }
    if SHELL_CLASSES
        .iter()
        .any(|class| window.class.eq_ignore_ascii_case(class))
    {
        return false;
    }
    let exe = window.exe.as_deref();
    if let Some(exe) = exe {
        if SHELL_EXES.contains(&exe) {
            return false;
        }
        if rules.lists(exe) {
            return true;
        }
        if NOT_GAMES.contains(&exe) {
            return false;
        }
    }
    let covers_monitor = !window.decorated && window.rect.covers(&window.monitor);
    covers_monitor || notification == NotificationState::RunningD3dFullScreen
}

/// How often the foreground window is looked at.
pub const GATE_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// No game this long pauses the replay: long enough for an alt-tab to a chat
/// window or a browser, short enough not to keep encoding on the desktop.
pub const GATE_PAUSE_AFTER: Duration = Duration::from_secs(10);
/// A game this long resumes it: just enough to skip the flicker of windows
/// that open and close while a game starts.
pub const GATE_RESUME_AFTER: Duration = Duration::from_millis(750);

/// A change of the gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateChange {
    Pause,
    Resume,
}

/// Debounced pause/resume decision.
///
/// Disabled, the replay always runs. Enabled, it starts waiting for a game,
/// resumes once a game has been in the foreground for `resume_after` without
/// a break, and pauses again after `pause_after` without one.
#[derive(Clone, Debug)]
pub struct ReplayGate {
    enabled: bool,
    waiting: bool,
    /// Since when the observation contradicts the current state.
    contrary_since: Option<Instant>,
    pause_after: Duration,
    resume_after: Duration,
}

impl ReplayGate {
    pub fn new(enabled: bool) -> Self {
        Self::with_timing(enabled, GATE_PAUSE_AFTER, GATE_RESUME_AFTER)
    }

    pub fn with_timing(enabled: bool, pause_after: Duration, resume_after: Duration) -> Self {
        Self {
            enabled,
            waiting: enabled,
            contrary_since: None,
            pause_after,
            resume_after,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// `true` while the replay is paused for lack of a game.
    pub fn waiting(&self) -> bool {
        self.waiting
    }

    /// Turns the gate on or off live. Turning it off while waiting resumes at
    /// once; turning it on never pauses before `pause_after` has passed.
    pub fn set_enabled(&mut self, enabled: bool) -> Option<GateChange> {
        if self.enabled == enabled {
            return None;
        }
        self.enabled = enabled;
        self.contrary_since = None;
        if !enabled && self.waiting {
            self.waiting = false;
            return Some(GateChange::Resume);
        }
        None
    }

    /// Feeds one observation (`game`: a game is in the foreground at `now`).
    pub fn update(&mut self, now: Instant, game: bool) -> Option<GateChange> {
        if !self.enabled {
            return None;
        }
        // The observation agrees with the state: nothing is brewing.
        if game != self.waiting {
            self.contrary_since = None;
            return None;
        }
        let since = *self.contrary_since.get_or_insert(now);
        let needed = if self.waiting {
            self.resume_after
        } else {
            self.pause_after
        };
        if now.saturating_duration_since(since) < needed {
            return None;
        }
        self.contrary_since = None;
        self.waiting = !self.waiting;
        Some(if self.waiting {
            GateChange::Pause
        } else {
            GateChange::Resume
        })
    }
}

/// Identity of a game for "once per game session": its executable, else its
/// window class.
pub fn game_key(window: &ForegroundWindow) -> String {
    window
        .exe
        .clone()
        .unwrap_or_else(|| window.class.to_lowercase())
}

/// Longest game name shown in a notice, in characters.
const NAME_LIMIT: usize = 40;

/// Name to show for a game: its window title without copyright tails and
/// extra blanks, or, when that is empty or no name (a sentence), the
/// executable name without `.exe`.
pub fn game_name(window: &ForegroundWindow) -> String {
    let mut title = window
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // "Cyberpunk 2077 (C) 2020 by CD Projekt RED"
    if let Some(at) = title.to_lowercase().find(" (c)") {
        title.truncate(at);
    }
    let title = title.trim();
    let usable = !title.is_empty() && title.chars().count() <= 60;
    let name = if usable {
        title.to_owned()
    } else {
        let stem = window.exe.as_deref().map_or(window.class.as_str(), |exe| {
            exe.strip_suffix(".exe").unwrap_or(exe)
        });
        stem.replace('_', " ").trim().to_owned()
    };
    if name.chars().count() > NAME_LIMIT {
        let mut short: String = name.chars().take(NAME_LIMIT - 1).collect();
        short.truncate(short.trim_end().len());
        short.push('\u{2026}');
        return short;
    }
    name
}

/// A game found in the foreground.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameInfo {
    /// See [`game_key`].
    pub key: String,
    /// See [`game_name`].
    pub name: String,
}

impl GameInfo {
    pub fn of(window: &ForegroundWindow) -> Self {
        Self {
            key: game_key(window),
            name: game_name(window),
        }
    }
}

/// Decides when a game is announced: once per game session. A session is the
/// stretch in which the same game keeps coming back within `end_after`, so an
/// alt-tab (or a flicker while it starts) never announces it again, a game
/// that was gone for longer does, and so does another game.
#[derive(Clone, Debug)]
pub struct GameAnnouncer {
    current: Option<String>,
    candidate: Option<(String, Instant)>,
    absent_since: Option<Instant>,
    stable_for: Duration,
    end_after: Duration,
}

impl GameAnnouncer {
    pub fn new() -> Self {
        Self::with_timing(GATE_RESUME_AFTER, GATE_PAUSE_AFTER)
    }

    pub fn with_timing(stable_for: Duration, end_after: Duration) -> Self {
        Self {
            current: None,
            candidate: None,
            absent_since: None,
            stable_for,
            end_after,
        }
    }

    /// Feeds one observation; `true` once when the game must be announced.
    pub fn update(&mut self, now: Instant, game: Option<&GameInfo>) -> bool {
        let Some(game) = game else {
            self.candidate = None;
            let since = *self.absent_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= self.end_after {
                self.current = None;
            }
            return false;
        };
        self.absent_since = None;
        if self.current.as_deref() == Some(game.key.as_str()) {
            self.candidate = None;
            return false;
        }
        let since = match &self.candidate {
            Some((key, since)) if *key == game.key => *since,
            _ => {
                self.candidate = Some((game.key.clone(), now));
                now
            }
        };
        if now.saturating_duration_since(since) < self.stable_for {
            return false;
        }
        self.current = Some(game.key.clone());
        self.candidate = None;
        true
    }
}

impl Default for GameAnnouncer {
    fn default() -> Self {
        Self::new()
    }
}

/// What one look at the foreground led to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    pub change: Option<GateChange>,
    /// Name of a game to announce now.
    pub announce: Option<String>,
}

/// The gate and the announcer together: everything a replay session needs to
/// follow the foreground.
#[derive(Clone, Debug)]
pub struct GameWatch {
    gate: ReplayGate,
    announcer: GameAnnouncer,
    announce: bool,
    last_poll: Option<Instant>,
}

impl GameWatch {
    pub fn new(games_only: bool, announce: bool) -> Self {
        Self {
            gate: ReplayGate::new(games_only),
            announcer: GameAnnouncer::new(),
            announce,
            last_poll: None,
        }
    }

    /// `true` while the replay waits for a game.
    pub fn waiting(&self) -> bool {
        self.gate.waiting()
    }

    /// Whether the foreground has to be looked at at all: with neither
    /// setting on, nothing is polled.
    pub fn needed(&self) -> bool {
        self.gate.enabled() || self.announce
    }

    /// `true` when the next look is due (every [`GATE_POLL_INTERVAL`]).
    pub fn poll_due(&mut self, now: Instant) -> bool {
        if !self.needed() {
            return false;
        }
        if self
            .last_poll
            .is_some_and(|last| now.saturating_duration_since(last) < GATE_POLL_INTERVAL)
        {
            return false;
        }
        self.last_poll = Some(now);
        true
    }

    /// Applies new settings live; `Resume` when the replay no longer waits.
    pub fn configure(&mut self, games_only: bool, announce: bool) -> Option<GateChange> {
        self.announce = announce;
        self.gate.set_enabled(games_only)
    }

    pub fn observe(&mut self, now: Instant, game: Option<&GameInfo>) -> Observation {
        let change = self.gate.update(now, game.is_some());
        let announce = if self.announce {
            // While the replay waits, the game is announced only once it is
            // recorded: the notice says "clipping".
            let recording = !self.gate.waiting();
            let announced = self.announcer.update(now, game);
            game.filter(|_| announced && recording)
                .map(|game| game.name.clone())
        } else {
            None
        };
        Observation { change, announce }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITOR: Rect = Rect {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };

    fn window(exe: &str) -> ForegroundWindow {
        ForegroundWindow {
            rect: MONITOR,
            monitor: MONITOR,
            exe: Some(exe.into()),
            title: "Some Game".into(),
            class: "UnrealWindow".into(),
            own_process: false,
            visible: true,
            minimized: false,
            cloaked: false,
            decorated: false,
        }
    }

    fn game(window: &ForegroundWindow) -> bool {
        is_game(
            Some(window),
            NotificationState::Normal,
            &GameRules::default(),
        )
    }

    #[test]
    fn rect_covers_with_a_little_slack() {
        let overshoot = Rect::new(-8, -8, 2568, 1448);
        assert!(overshoot.covers(&MONITOR));
        assert!(Rect::new(1, 1, 2559, 1439).covers(&MONITOR));
        // The work area of a maximized window leaves the taskbar out.
        assert!(!Rect::new(0, 0, 2560, 1400).covers(&MONITOR));
        assert!(!Rect::new(0, 0, 1280, 720).covers(&MONITOR));
        assert!(!MONITOR.covers(&Rect::default()));
    }

    #[test]
    fn borderless_window_over_the_monitor_is_a_game() {
        assert!(game(&window("game.exe")));
        // Second monitor: compared with its own monitor.
        let mut second = window("game.exe");
        second.monitor = Rect::new(2560, 0, 4480, 1080);
        second.rect = second.monitor;
        assert!(game(&second));
    }

    #[test]
    fn nothing_in_front_is_no_game() {
        assert!(!is_game(
            None,
            NotificationState::RunningD3dFullScreen,
            &GameRules::default()
        ));
    }

    #[test]
    fn windows_that_are_not_really_there_are_no_game() {
        for edit in [
            (|w: &mut ForegroundWindow| w.visible = false) as fn(&mut ForegroundWindow),
            |w| w.minimized = true,
            |w| w.cloaked = true,
            |w| w.own_process = true,
        ] {
            let mut w = window("game.exe");
            edit(&mut w);
            assert!(!game(&w));
        }
    }

    #[test]
    fn desktop_and_shell_are_no_game() {
        let mut desktop = window("explorer.exe");
        desktop.class = "Progman".into();
        assert!(!game(&desktop));
        // Covers the monitor and the shell says so, still the shell.
        for class in ["WorkerW", "XamlExplorerHostIslandWindow", "TaskSwitcherWnd"] {
            let mut w = window("explorer.exe");
            w.class = class.into();
            assert!(!is_game(
                Some(&w),
                NotificationState::RunningD3dFullScreen,
                &GameRules::default()
            ));
        }
        let mut unknown_exe = window("game.exe");
        unknown_exe.class = "Shell_TrayWnd".into();
        assert!(!game(&unknown_exe));
        assert!(!game(&window("startmenuexperiencehost.exe")));
    }

    #[test]
    fn maximized_application_windows_are_no_game() {
        let mut ide = window("devenv.exe");
        ide.decorated = true;
        // Auto-hidden taskbar: the maximized window overshoots the monitor.
        ide.rect = Rect::new(-8, -8, 2568, 1448);
        assert!(!game(&ide));
        // Not covering the monitor at all.
        let mut windowed = window("game.exe");
        windowed.rect = Rect::new(100, 100, 1380, 820);
        assert!(!game(&windowed));
    }

    #[test]
    fn fullscreen_browsers_and_players_are_no_game_unless_listed() {
        for exe in ["chrome.exe", "msedge.exe", "vlc.exe", "powerpnt.exe"] {
            assert!(!game(&window(exe)), "{exe}");
        }
        let rules = GameRules::from_names(&["Chrome.exe"]);
        assert!(is_game(
            Some(&window("chrome.exe")),
            NotificationState::Normal,
            &rules
        ));
    }

    #[test]
    fn listed_program_is_a_game_even_windowed() {
        let rules = GameRules::from_names(&[" C:\\Games\\Old\\Game.EXE ", "", "game.exe"]);
        assert_eq!(rules.executables, ["game.exe"]);
        let mut windowed = window("game.exe");
        windowed.rect = Rect::new(100, 100, 900, 700);
        windowed.decorated = true;
        assert!(!game(&windowed));
        assert!(is_game(Some(&windowed), NotificationState::Normal, &rules));
        // The user's list does not turn the desktop into a game.
        let mut shell = window("explorer.exe");
        shell.class = "Progman".into();
        let rules = GameRules::from_names(&["explorer.exe"]);
        assert!(!is_game(Some(&shell), NotificationState::Normal, &rules));
    }

    #[test]
    fn exclusive_direct3d_fullscreen_is_a_game_from_the_shell_state() {
        // A window the geometry does not reveal (decorated, odd size).
        let mut w = window("game.exe");
        w.decorated = true;
        w.rect = Rect::new(0, 0, 1920, 1080);
        assert!(!game(&w));
        assert!(is_game(
            Some(&w),
            NotificationState::RunningD3dFullScreen,
            &GameRules::default()
        ));
        // Busy alone says nothing: browsers in F11 mode report it as well.
        assert!(!is_game(
            Some(&w),
            NotificationState::Busy,
            &GameRules::default()
        ));
        // Not even D3D full screen makes a browser a game.
        assert!(!is_game(
            Some(&window("chrome.exe")),
            NotificationState::RunningD3dFullScreen,
            &GameRules::default()
        ));
    }

    fn gate() -> (ReplayGate, Instant) {
        (
            ReplayGate::with_timing(true, Duration::from_secs(10), Duration::from_millis(750)),
            Instant::now(),
        )
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn disabled_gate_never_waits() {
        let mut gate = ReplayGate::new(false);
        assert!(!gate.waiting());
        let now = Instant::now();
        for step in 0..100 {
            assert_eq!(gate.update(now + Duration::from_secs(step), false), None);
        }
        assert!(!gate.waiting());
    }

    #[test]
    fn enabled_gate_starts_waiting_and_resumes_after_a_steady_game() {
        let (mut gate, t0) = gate();
        assert!(gate.waiting());
        assert_eq!(gate.update(t0, true), None);
        assert_eq!(gate.update(at(t0, 250), true), None);
        assert_eq!(gate.update(at(t0, 500), true), None);
        assert_eq!(gate.update(at(t0, 750), true), Some(GateChange::Resume));
        assert!(!gate.waiting());
    }

    #[test]
    fn a_flickering_game_does_not_resume() {
        let (mut gate, t0) = gate();
        assert_eq!(gate.update(t0, true), None);
        assert_eq!(gate.update(at(t0, 500), false), None);
        // The streak starts over.
        assert_eq!(gate.update(at(t0, 750), true), None);
        assert_eq!(gate.update(at(t0, 1000), true), None);
        assert_eq!(gate.update(at(t0, 1500), true), Some(GateChange::Resume));
    }

    #[test]
    fn pauses_only_after_a_long_absence_and_alt_tab_is_forgiven() {
        let (mut gate, t0) = gate();
        gate.update(t0, true);
        gate.update(at(t0, 750), true);
        assert!(!gate.waiting());
        // Alt-tab for nine seconds, back to the game: nothing happens.
        assert_eq!(gate.update(at(t0, 2_000), false), None);
        assert_eq!(gate.update(at(t0, 10_999), false), None);
        assert_eq!(gate.update(at(t0, 11_000), true), None);
        assert!(!gate.waiting());
        // The absence clock restarted: another nine seconds is still fine.
        assert_eq!(gate.update(at(t0, 12_000), false), None);
        assert_eq!(gate.update(at(t0, 21_999), false), None);
        // Ten seconds without a game pauses.
        assert_eq!(gate.update(at(t0, 22_000), false), Some(GateChange::Pause));
        assert!(gate.waiting());
        // And it stays quiet while nothing changes.
        assert_eq!(gate.update(at(t0, 30_000), false), None);
    }

    #[test]
    fn switching_the_setting_live() {
        let (mut gate, t0) = gate();
        // Off while waiting resumes immediately.
        assert_eq!(gate.set_enabled(false), Some(GateChange::Resume));
        assert!(!gate.waiting());
        assert_eq!(gate.set_enabled(false), None);
        // On while running keeps running until the grace period passed.
        assert_eq!(gate.set_enabled(true), None);
        assert!(!gate.waiting());
        assert_eq!(gate.update(t0, false), None);
        assert_eq!(gate.update(at(t0, 9_000), false), None);
        assert_eq!(gate.update(at(t0, 10_000), false), Some(GateChange::Pause));
        // Off and on again in between forgets the absence so far.
        gate.set_enabled(false);
        gate.set_enabled(true);
        gate.update(at(t0, 11_000), true);
        gate.update(at(t0, 12_000), true);
        assert!(!gate.waiting());
    }
    fn info(key: &str) -> GameInfo {
        GameInfo {
            key: key.into(),
            name: key.trim_end_matches(".exe").into(),
        }
    }

    fn announcer() -> (GameAnnouncer, Instant) {
        (
            GameAnnouncer::with_timing(Duration::from_millis(750), Duration::from_secs(10)),
            Instant::now(),
        )
    }

    #[test]
    fn game_is_announced_once_when_it_has_been_there_for_a_moment() {
        let (mut announcer, t0) = announcer();
        let game = info("game.exe");
        assert!(!announcer.update(t0, Some(&game)));
        assert!(!announcer.update(at(t0, 500), Some(&game)));
        assert!(announcer.update(at(t0, 750), Some(&game)));
        // Never again while it stays.
        for ms in [1_000, 5_000, 60_000] {
            assert!(!announcer.update(at(t0, ms), Some(&game)));
        }
    }

    #[test]
    fn a_flicker_while_the_game_starts_is_not_announced_twice_or_early() {
        let (mut announcer, t0) = announcer();
        let game = info("game.exe");
        assert!(!announcer.update(t0, Some(&game)));
        assert!(!announcer.update(at(t0, 500), None));
        // The streak starts over after the gap.
        assert!(!announcer.update(at(t0, 750), Some(&game)));
        assert!(!announcer.update(at(t0, 1_250), Some(&game)));
        assert!(announcer.update(at(t0, 1_500), Some(&game)));
        assert!(!announcer.update(at(t0, 1_750), Some(&game)));
    }

    #[test]
    fn alt_tab_back_within_the_grace_period_is_not_announced_again() {
        let (mut announcer, t0) = announcer();
        let game = info("game.exe");
        announcer.update(t0, Some(&game));
        assert!(announcer.update(at(t0, 750), Some(&game)));
        // Away for just under ten seconds.
        assert!(!announcer.update(at(t0, 2_000), None));
        assert!(!announcer.update(at(t0, 11_999), None));
        assert!(!announcer.update(at(t0, 12_000), Some(&game)));
        assert!(!announcer.update(at(t0, 13_000), Some(&game)));
        // The absence clock restarted with the return.
        assert!(!announcer.update(at(t0, 14_000), None));
        assert!(!announcer.update(at(t0, 23_999), None));
        assert!(!announcer.update(at(t0, 24_000), Some(&game)));
        assert!(!announcer.update(at(t0, 25_000), Some(&game)));
    }

    #[test]
    fn a_game_that_was_gone_for_long_or_another_game_is_announced() {
        let (mut announcer, t0) = announcer();
        let first = info("first.exe");
        announcer.update(t0, Some(&first));
        assert!(announcer.update(at(t0, 750), Some(&first)));
        // Ten seconds without any game end the session.
        announcer.update(at(t0, 1_000), None);
        announcer.update(at(t0, 11_000), None);
        assert!(!announcer.update(at(t0, 20_000), Some(&first)));
        assert!(announcer.update(at(t0, 20_750), Some(&first)));
        // Another game right away is a new session of its own.
        let second = info("second.exe");
        assert!(!announcer.update(at(t0, 21_000), Some(&second)));
        assert!(announcer.update(at(t0, 21_750), Some(&second)));
    }

    #[test]
    fn game_names_come_from_the_title_or_the_executable() {
        let mut w = window("eldenring.exe");
        w.title = "  ELDEN   RING\u{2122} ".into();
        assert_eq!(game_name(&w), "ELDEN RING\u{2122}");
        w.title = "Cyberpunk 2077 (C) 2020 by CD Projekt RED".into();
        assert_eq!(game_name(&w), "Cyberpunk 2077");
        // No title, or a sentence rather than a name: the program's name.
        w.title = String::new();
        w.exe = Some("dark_souls_iii.exe".into());
        assert_eq!(game_name(&w), "dark souls iii");
        w.title = "x".repeat(80);
        assert_eq!(game_name(&w), "dark souls iii");
        // No program known either: the window class.
        w.title = String::new();
        w.exe = None;
        w.class = "UnrealWindow".into();
        assert_eq!(game_name(&w), "UnrealWindow");
        // A long, still plausible title is cut.
        w.title = "A".repeat(55);
        assert_eq!(game_name(&w).chars().count(), NAME_LIMIT);
        assert!(game_name(&w).ends_with('\u{2026}'));
    }

    #[test]
    fn game_key_prefers_the_executable() {
        let mut w = window("game.exe");
        assert_eq!(game_key(&w), "game.exe");
        w.exe = None;
        assert_eq!(game_key(&w), "unrealwindow");
    }

    fn watch_step(watch: &mut GameWatch, t0: Instant, ms: u64, game: bool) -> Observation {
        let game = game.then(|| info("game.exe"));
        watch.observe(at(t0, ms), game.as_ref())
    }

    #[test]
    fn games_only_resumes_and_announces_in_the_same_step_once() {
        let mut watch = GameWatch::new(true, true);
        let t0 = Instant::now();
        assert!(watch.waiting());
        assert_eq!(watch_step(&mut watch, t0, 0, true), Observation::default());
        let seen = watch_step(&mut watch, t0, 750, true);
        assert_eq!(seen.change, Some(GateChange::Resume));
        assert_eq!(seen.announce.as_deref(), Some("game"));
        assert!(!watch.waiting());
        // Alt-tab for five seconds and back: still one announcement.
        assert_eq!(
            watch_step(&mut watch, t0, 2_000, false),
            Observation::default()
        );
        assert_eq!(
            watch_step(&mut watch, t0, 7_000, true),
            Observation::default()
        );
        assert_eq!(
            watch_step(&mut watch, t0, 8_000, true),
            Observation::default()
        );
    }

    #[test]
    fn game_without_games_only_is_announced_but_never_paused() {
        let mut watch = GameWatch::new(false, true);
        let t0 = Instant::now();
        assert!(!watch.waiting());
        assert!(watch.needed());
        assert_eq!(watch_step(&mut watch, t0, 0, true), Observation::default());
        let seen = watch_step(&mut watch, t0, 750, true);
        assert_eq!(seen.change, None);
        assert_eq!(seen.announce.as_deref(), Some("game"));
        // Hours at the desktop: no pause.
        assert_eq!(
            watch_step(&mut watch, t0, 3_600_000, false),
            Observation::default()
        );
        assert!(!watch.waiting());
    }

    #[test]
    fn announcement_can_be_turned_off_and_nothing_is_polled_without_a_setting() {
        let mut watch = GameWatch::new(true, false);
        let t0 = Instant::now();
        watch_step(&mut watch, t0, 0, true);
        let seen = watch_step(&mut watch, t0, 750, true);
        assert_eq!(seen.change, Some(GateChange::Resume));
        assert_eq!(seen.announce, None);
        let mut off = GameWatch::new(false, false);
        assert!(!off.needed());
        assert!(!off.poll_due(t0));
        // Settings applied live.
        assert_eq!(off.configure(false, true), None);
        assert!(off.needed());
        assert_eq!(watch.configure(false, false), None);
        assert!(!watch.waiting());
    }

    #[test]
    fn polling_is_paced() {
        let mut watch = GameWatch::new(true, false);
        let t0 = Instant::now();
        assert!(watch.poll_due(t0));
        assert!(!watch.poll_due(at(t0, 100)));
        assert!(!watch.poll_due(at(t0, 249)));
        assert!(watch.poll_due(at(t0, 250)));
    }
}
