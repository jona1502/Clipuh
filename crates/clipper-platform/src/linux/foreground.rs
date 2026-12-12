//! Samples the foreground window for the "only while a game is in the
//! foreground" replay setting. Mirrors `windows::foreground`
//! (`foreground_window`, `notification_state`); the decision itself is pure and
//! lives in `clipper_core::game`.
//!
//! # Backends
//!
//! Wayland has no generic "which window has focus" API, so the source depends
//! on the session, chosen once on first use:
//!
//! | Session                              | Source                                     | Answer |
//! |--------------------------------------|--------------------------------------------|--------|
//! | X11                                  | `_NET_ACTIVE_WINDOW` + geometry + RandR    | exact  |
//! | Hyprland                             | its IPC socket (`j/activewindow`)          | exact  |
//! | other Wayland (KDE, GNOME, sway, ..) | XWayland's `_NET_ACTIVE_WINDOW` (advisory) | games only |
//!
//! Proton/Wine games, the large majority, are X clients even on Wayland, so
//! the XWayland path sees them. When it sees no active X window the focus is
//! on a native Wayland window we cannot inspect, and then the sample is
//! **unknown**: a synthetic window that `is_game` accepts. Rationale: the
//! gate pauses the replay after a stretch without a game, so a wrongly
//! "no game" answer loses footage, while a wrongly "game" answer merely keeps
//! recording. Unknown therefore never pauses. A native Wayland game is thus
//! covered, and with an unreadable desktop the setting simply has no effect.
//!
//! KWin scripting (`org.kde.KWin` `loadScript` calling back over D-Bus) could
//! make KDE Wayland exact; it was deliberately left out as it cannot be
//! verified without loading scripts into the user's compositor.
//!
//! # Executable names
//!
//! `ForegroundWindow::exe` is the lowercase file name of the process. For Wine
//! and Proton processes `/proc/<pid>/exe` is the loader, so the Windows
//! program name (`game.exe`) is taken from the command line instead, which
//! makes allow-list entries identical to the Windows ones. A few well-known
//! native browsers and players are reported under the Windows name of the
//! same program (`firefox` -> `firefox.exe`) so the shared "never a game"
//! list applies to them as well.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use clipper_core::game::{ForegroundWindow, NotificationState, Rect};

/// Where the foreground window comes from (for diagnostics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// A real X11 session: exact.
    X11,
    /// Hyprland's IPC socket: exact.
    Hyprland,
    /// Wayland session: XWayland windows only; native windows are unknown.
    XWayland,
    /// Nothing to ask: every sample is unknown.
    Unknown,
}

/// What the shell says about full-screen applications right now. Linux has no
/// equivalent of `SHQueryUserNotificationState`.
pub fn notification_state() -> NotificationState {
    NotificationState::Unknown
}

/// The backend in use (starts it on first call).
pub fn backend() -> Backend {
    sampler()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .backend
}

/// The foreground window, `None` while there is none (empty desktop). When the
/// window cannot be determined this is a window `is_game` accepts, see the
/// module docs.
pub fn foreground_window() -> Option<ForegroundWindow> {
    let mut sampler = sampler().lock().unwrap_or_else(PoisonError::into_inner);
    match sampler.sample() {
        Sample::Window(window) => Some(window),
        Sample::Nothing => None,
        Sample::Unknown => Some(unknown_window()),
    }
}

enum Sample {
    Window(ForegroundWindow),
    /// Certainly no application window has focus.
    Nothing,
    /// Cannot tell.
    Unknown,
}

/// Stand-in for "cannot tell": a visible, borderless window covering its
/// monitor, owned by someone else, so the shared logic calls it a game.
fn unknown_window() -> ForegroundWindow {
    let screen = Rect::new(0, 0, 1, 1);
    ForegroundWindow {
        rect: screen,
        monitor: screen,
        exe: None,
        title: String::new(),
        class: "game".into(),
        own_process: false,
        visible: true,
        minimized: false,
        cloaked: false,
        decorated: false,
    }
}

struct Sampler {
    backend: Backend,
    x11: Option<x11::Source>,
}

fn sampler() -> &'static Mutex<Sampler> {
    static SAMPLER: OnceLock<Mutex<Sampler>> = OnceLock::new();
    SAMPLER.get_or_init(|| Mutex::new(Sampler::detect()))
}

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

impl Sampler {
    fn detect() -> Self {
        let wayland = env_set("WAYLAND_DISPLAY")
            || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t.eq_ignore_ascii_case("wayland"));
        let backend = if !wayland && env_set("DISPLAY") {
            Backend::X11
        } else if hyprland::socket_path().is_some() {
            Backend::Hyprland
        } else if wayland && env_set("DISPLAY") {
            Backend::XWayland
        } else {
            Backend::Unknown
        };
        Self { backend, x11: None }
    }

    fn sample(&mut self) -> Sample {
        match self.backend {
            Backend::Hyprland => hyprland::sample(),
            Backend::X11 | Backend::XWayland => {
                // Connect lazily and again after a lost connection.
                if self.x11.is_none() {
                    self.x11 = x11::Source::connect().ok();
                }
                let Some(source) = &self.x11 else {
                    return Sample::Unknown;
                };
                match source.sample(self.backend == Backend::X11) {
                    Ok(sample) => sample,
                    Err(_) => {
                        self.x11 = None;
                        Sample::Unknown
                    }
                }
            }
            Backend::Unknown => Sample::Unknown,
        }
    }
}

// ---------------------------------------------------------------------------
// Process identity
// ---------------------------------------------------------------------------

/// Native programs reported under the name the shared "not a game" list knows.
const WINDOWS_ALIASES: &[(&str, &str)] = &[
    ("firefox", "firefox.exe"),
    ("firefox-bin", "firefox.exe"),
    ("chrome", "chrome.exe"),
    ("google-chrome", "chrome.exe"),
    ("google-chrome-stable", "chrome.exe"),
    ("chromium", "chrome.exe"),
    ("chromium-browser", "chrome.exe"),
    ("brave", "brave.exe"),
    ("brave-browser", "brave.exe"),
    ("vivaldi-bin", "vivaldi.exe"),
    ("vivaldi", "vivaldi.exe"),
    ("opera", "opera.exe"),
    ("msedge", "msedge.exe"),
    ("microsoft-edge", "msedge.exe"),
    ("vlc", "vlc.exe"),
    ("mpv", "mpv.exe"),
    ("obs", "obs64.exe"),
];

/// Desktop shell processes whose windows (panels, desktop, launchers) are
/// never a game.
const SHELL_PROGRAMS: &[&str] = &[
    "plasmashell",
    "krunner",
    "kwin_wayland",
    "kwin_x11",
    "gnome-shell",
    "xfdesktop",
    "xfce4-panel",
    "waybar",
    "hyprpaper",
    "swaybg",
    "rofi",
    "wofi",
    "fuzzel",
    "dunst",
];

fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path).trim()
}

/// Executable name for the process, see the module docs. `exe` is what
/// `/proc/<pid>/exe` points at, `cmdline` the raw NUL-separated arguments.
fn executable_name(exe: &str, cmdline: &[u8]) -> Option<String> {
    let base = file_name(exe).to_lowercase();
    let loader = base.starts_with("wine") || base.ends_with("-preloader");
    if loader {
        let first = cmdline.split(|&b| b == 0).next()?;
        let arg = String::from_utf8_lossy(first);
        let name = file_name(&arg).to_lowercase();
        // `wine64-preloader` run without a program shows its own name.
        if !name.is_empty() && !name.starts_with("wine") && !name.ends_with("-preloader") {
            return Some(name);
        }
        return None;
    }
    if base.is_empty() {
        return None;
    }
    Some(
        WINDOWS_ALIASES
            .iter()
            .find(|(native, _)| *native == base)
            .map_or(base, |(_, windows)| (*windows).to_owned()),
    )
}

fn process_executable(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    executable_name(&exe.to_string_lossy(), &cmdline)
}

fn is_shell_program(exe: Option<&str>) -> bool {
    exe.is_some_and(|exe| SHELL_PROGRAMS.contains(&exe))
}

// ---------------------------------------------------------------------------
// Hyprland
// ---------------------------------------------------------------------------

mod hyprland {
    use serde_json::Value;

    use super::*;

    pub fn socket_path() -> Option<std::path::PathBuf> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
        let signature = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
        let path = std::path::Path::new(&runtime)
            .join("hypr")
            .join(signature)
            .join(".socket.sock");
        path.exists().then_some(path)
    }

    fn request(command: &str) -> std::io::Result<Value> {
        let path = socket_path().ok_or_else(|| std::io::Error::other("no Hyprland socket"))?;
        let mut stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;
        stream.set_write_timeout(Some(Duration::from_millis(500)))?;
        stream.write_all(command.as_bytes())?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        serde_json::from_str(&reply).map_err(std::io::Error::other)
    }

    pub fn sample() -> Sample {
        let (Ok(window), Ok(monitors)) = (request("j/activewindow"), request("j/monitors")) else {
            return Sample::Unknown;
        };
        parse(&window, &monitors, std::process::id())
    }

    fn int(value: &Value) -> i32 {
        value.as_f64().map_or(0, |v| {
            v.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
        })
    }

    fn pair(value: &Value) -> (i32, i32) {
        (int(&value[0]), int(&value[1]))
    }

    /// Logical rectangle of the monitor (layout pixels, like window `at`).
    fn monitor_rect(monitor: &Value) -> Rect {
        let scale = monitor["scale"]
            .as_f64()
            .filter(|s| *s > 0.0)
            .unwrap_or(1.0);
        let (mut w, mut h) = (
            monitor["width"].as_f64().unwrap_or(0.0),
            monitor["height"].as_f64().unwrap_or(0.0),
        );
        // Rotated outputs (transform 1, 3, 5, 7) swap the axes.
        if monitor["transform"].as_i64().is_some_and(|t| t % 2 == 1) {
            std::mem::swap(&mut w, &mut h);
        }
        let (x, y) = (int(&monitor["x"]), int(&monitor["y"]));
        Rect::new(
            x,
            y,
            x + (w / scale).round() as i32,
            y + (h / scale).round() as i32,
        )
    }

    /// `activewindow` answers `{}` when nothing has focus.
    pub(super) fn parse(window: &Value, monitors: &Value, own_pid: u32) -> Sample {
        let Some(class) = window.get("class").and_then(Value::as_str) else {
            return Sample::Nothing;
        };
        let (x, y) = pair(&window["at"]);
        let (w, h) = pair(&window["size"]);
        let monitor_id = window["monitor"].as_i64();
        let monitor = monitors
            .as_array()
            .and_then(|all| all.iter().find(|m| m["id"].as_i64() == monitor_id))
            .map(monitor_rect)
            .unwrap_or_default();
        let pid = window["pid"].as_u64().unwrap_or(0) as u32;
        let exe = process_executable(pid);
        // `fullscreen` is 0/1/2 (older) or a bool; any non-zero is full screen.
        let fullscreen = match &window["fullscreen"] {
            Value::Bool(b) => *b,
            other => other.as_i64().unwrap_or(0) != 0,
        };
        let shell = is_shell_program(exe.as_deref());
        Sample::Window(ForegroundWindow {
            rect: Rect::new(x, y, x + w, y + h),
            monitor,
            exe,
            title: window["title"].as_str().unwrap_or_default().to_owned(),
            class: class.to_owned(),
            own_process: pid == own_pid,
            visible: window["mapped"].as_bool().unwrap_or(true)
                && !window["hidden"].as_bool().unwrap_or(false)
                && !shell,
            minimized: false,
            cloaked: false,
            // A tiling compositor has no title bars, so "decorated" cannot
            // tell a game from a maximized app; only real full screen counts
            // as borderless (games on the allow-list count regardless).
            decorated: !fullscreen,
        })
    }
}

// ---------------------------------------------------------------------------
// X11 / XWayland
// ---------------------------------------------------------------------------

mod x11 {
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::ConnectionExt as _;
    use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, Window};
    use x11rb::rust_connection::RustConnection;

    use super::*;

    pub struct Source {
        conn: RustConnection,
        root: Window,
        atoms: Atoms,
    }

    struct Atoms {
        active_window: Atom,
        wm_pid: Atom,
        wm_state: Atom,
        fullscreen: Atom,
        hidden: Atom,
        frame_extents: Atom,
        motif_hints: Atom,
        net_wm_name: Atom,
        utf8: Atom,
        window_type: Atom,
        type_desktop: Atom,
        type_dock: Atom,
    }

    fn atom(conn: &RustConnection, name: &str) -> Result<Atom, Box<dyn std::error::Error>> {
        Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
    }

    impl Source {
        pub fn connect() -> Result<Self, Box<dyn std::error::Error>> {
            let (conn, screen) = RustConnection::connect(None)?;
            let root = conn.setup().roots[screen].root;
            let atoms = Atoms {
                active_window: atom(&conn, "_NET_ACTIVE_WINDOW")?,
                wm_pid: atom(&conn, "_NET_WM_PID")?,
                wm_state: atom(&conn, "_NET_WM_STATE")?,
                fullscreen: atom(&conn, "_NET_WM_STATE_FULLSCREEN")?,
                hidden: atom(&conn, "_NET_WM_STATE_HIDDEN")?,
                frame_extents: atom(&conn, "_NET_FRAME_EXTENTS")?,
                motif_hints: atom(&conn, "_MOTIF_WM_HINTS")?,
                net_wm_name: atom(&conn, "_NET_WM_NAME")?,
                utf8: atom(&conn, "UTF8_STRING")?,
                window_type: atom(&conn, "_NET_WM_WINDOW_TYPE")?,
                type_desktop: atom(&conn, "_NET_WM_WINDOW_TYPE_DESKTOP")?,
                type_dock: atom(&conn, "_NET_WM_WINDOW_TYPE_DOCK")?,
            };
            Ok(Self { conn, root, atoms })
        }

        fn words(&self, window: Window, property: Atom, kind: Atom) -> Vec<u32> {
            self.conn
                .get_property(false, window, property, kind, 0, 64)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|r| r.value32().map(Iterator::collect))
                .unwrap_or_default()
        }

        fn text(&self, window: Window, property: Atom, kind: Atom) -> Option<String> {
            let reply = self
                .conn
                .get_property(false, window, property, kind, 0, 256)
                .ok()?
                .reply()
                .ok()?;
            (!reply.value.is_empty()).then(|| String::from_utf8_lossy(&reply.value).into_owned())
        }

        /// `authoritative`: a real X11 session, where "no active window" means
        /// none; under Wayland it means "a Wayland window", i.e. unknown.
        pub fn sample(&self, authoritative: bool) -> Result<Sample, Box<dyn std::error::Error>> {
            let a = &self.atoms;
            let active = self.words(self.root, a.active_window, AtomEnum::WINDOW.into());
            let Some(&window) = active.first().filter(|w| **w != 0) else {
                return Ok(if authoritative {
                    Sample::Nothing
                } else {
                    Sample::Unknown
                });
            };
            let geometry = self.conn.get_geometry(window)?.reply()?;
            let origin = self
                .conn
                .translate_coordinates(window, self.root, 0, 0)?
                .reply()?;
            let (x, y) = (i32::from(origin.dst_x), i32::from(origin.dst_y));
            let rect = Rect::new(
                x,
                y,
                x + i32::from(geometry.width),
                y + i32::from(geometry.height),
            );

            let pid = self
                .words(window, a.wm_pid, AtomEnum::CARDINAL.into())
                .first()
                .copied()
                .unwrap_or(0);
            let exe = process_executable(pid);
            let state = self.words(window, a.wm_state, AtomEnum::ATOM.into());
            let fullscreen = state.contains(&a.fullscreen);
            let minimized = state.contains(&a.hidden);
            let types = self.words(window, a.window_type, AtomEnum::ATOM.into());
            let shell = types.contains(&a.type_desktop)
                || types.contains(&a.type_dock)
                || is_shell_program(exe.as_deref());

            // WM_CLASS is "instance\0class\0"; the class is the second part.
            let class = self
                .text(window, AtomEnum::WM_CLASS.into(), AtomEnum::STRING.into())
                .and_then(|raw| raw.split('\0').nth(1).map(str::to_owned))
                .unwrap_or_default();
            let title = self
                .text(window, a.net_wm_name, a.utf8)
                .or_else(|| self.text(window, AtomEnum::WM_NAME.into(), AtomEnum::ANY.into()))
                .unwrap_or_default();

            let extents = self.words(window, a.frame_extents, AtomEnum::CARDINAL.into());
            let motif = self.words(window, a.motif_hints, a.motif_hints);
            let decorated =
                !fullscreen && !motif_undecorated(&motif) && extents.iter().any(|&e| e != 0);

            Ok(Sample::Window(ForegroundWindow {
                rect,
                monitor: self.monitor_of(&rect),
                exe,
                title,
                class,
                own_process: pid == std::process::id(),
                visible: !shell,
                minimized,
                cloaked: false,
                decorated,
            }))
        }

        /// The RandR monitor the window overlaps most; the whole screen when
        /// RandR cannot say.
        fn monitor_of(&self, rect: &Rect) -> Rect {
            let monitors = self
                .conn
                .randr_get_monitors(self.root, true)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|r| r.monitors)
                .unwrap_or_default();
            monitors
                .iter()
                .map(|m| {
                    Rect::new(
                        i32::from(m.x),
                        i32::from(m.y),
                        i32::from(m.x) + i32::from(m.width),
                        i32::from(m.y) + i32::from(m.height),
                    )
                })
                .max_by_key(|m| overlap(rect, m))
                .unwrap_or_else(|| {
                    let screen = &self.conn.setup().roots[0];
                    Rect::new(
                        0,
                        0,
                        i32::from(screen.width_in_pixels),
                        i32::from(screen.height_in_pixels),
                    )
                })
        }
    }

    fn overlap(a: &Rect, b: &Rect) -> i64 {
        let w = (a.right.min(b.right) - a.left.max(b.left)).max(0);
        let h = (a.bottom.min(b.bottom) - a.top.max(b.top)).max(0);
        i64::from(w) * i64::from(h)
    }

    /// `_MOTIF_WM_HINTS`: flags, functions, decorations, ... A set
    /// "decorations" flag (bit 1) with value 0 asks for no frame at all.
    pub(super) fn motif_undecorated(hints: &[u32]) -> bool {
        hints.len() >= 3 && hints[0] & 0b10 != 0 && hints[2] == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_programs_use_their_name_or_the_windows_alias() {
        assert_eq!(executable_name("/usr/bin/cs2", b""), Some("cs2".into()));
        assert_eq!(
            executable_name("/usr/lib/firefox/firefox", b""),
            Some("firefox.exe".into())
        );
        assert_eq!(
            executable_name("/opt/Brave/brave", b""),
            Some("brave.exe".into())
        );
        assert_eq!(executable_name("", b""), None);
    }

    #[test]
    fn wine_processes_report_the_windows_program() {
        let cmdline = b"Z:\\home\\j\\Games\\Elden Ring\\Game\\EldenRing.exe\0-flag\0";
        assert_eq!(
            executable_name("/usr/lib/wine/wine64-preloader", cmdline),
            Some("eldenring.exe".into())
        );
        assert_eq!(
            executable_name(
                "/opt/proton/files/bin/wine-preloader",
                b"/games/a/Foo.EXE\0"
            ),
            Some("foo.exe".into())
        );
        // The loader without a program is no game name.
        assert_eq!(
            executable_name("/usr/lib/wine/wine64-preloader", b"wine64-preloader\0"),
            None
        );
    }

    #[test]
    fn unknown_sample_counts_as_a_game() {
        use clipper_core::game::{GameRules, is_game};
        let window = unknown_window();
        assert!(is_game(
            Some(&window),
            NotificationState::Unknown,
            &GameRules::default()
        ));
        assert!(!window.own_process);
    }

    #[test]
    fn shell_programs_are_recognised() {
        assert!(is_shell_program(Some("plasmashell")));
        assert!(!is_shell_program(Some("cs2")));
        assert!(!is_shell_program(None));
    }

    #[test]
    fn motif_hints_without_decorations_are_borderless() {
        assert!(x11::motif_undecorated(&[2, 0, 0, 0, 0]));
        assert!(!x11::motif_undecorated(&[2, 0, 1, 0, 0]));
        assert!(!x11::motif_undecorated(&[1, 0, 0, 0, 0]));
        assert!(!x11::motif_undecorated(&[]));
    }

    fn monitors() -> serde_json::Value {
        json!([
            {"id": 0, "x": 0, "y": 0, "width": 2560, "height": 1440, "scale": 1.0, "transform": 0},
            {"id": 1, "x": 2560, "y": 0, "width": 3840, "height": 2160, "scale": 1.5, "transform": 0}
        ])
    }

    fn window(fullscreen: i64, at: [i32; 2], size: [i32; 2], monitor: i64) -> serde_json::Value {
        json!({
            "class": "steam_app_730", "title": "Counter-Strike 2", "pid": 0,
            "at": at, "size": size, "monitor": monitor, "mapped": true, "hidden": false,
            "fullscreen": fullscreen
        })
    }

    #[test]
    fn hyprland_fullscreen_window_covers_its_scaled_monitor() {
        use clipper_core::game::{GameRules, is_game};
        // 3840x2160 at scale 1.5 is 2560x1440 logical, starting at x = 2560.
        let sample = hyprland::parse(&window(2, [2560, 0], [2560, 1440], 1), &monitors(), 1);
        let Sample::Window(w) = sample else {
            panic!("a window")
        };
        assert_eq!(w.monitor, Rect::new(2560, 0, 5120, 1440));
        assert_eq!(w.rect, w.monitor);
        assert!(!w.decorated && w.visible && !w.own_process);
        assert_eq!(w.class, "steam_app_730");
        assert!(is_game(
            Some(&w),
            NotificationState::Unknown,
            &GameRules::default()
        ));
    }

    #[test]
    fn hyprland_tiled_window_is_not_a_game_unless_listed() {
        use clipper_core::game::{GameRules, is_game};
        let sample = hyprland::parse(&window(0, [0, 0], [2560, 1440], 0), &monitors(), 1);
        let Sample::Window(w) = sample else {
            panic!("a window")
        };
        assert!(w.decorated);
        assert!(!is_game(
            Some(&w),
            NotificationState::Unknown,
            &GameRules::default()
        ));
    }

    #[test]
    fn hyprland_without_focus_is_nothing_and_own_pid_is_flagged() {
        assert!(matches!(
            hyprland::parse(&json!({}), &monitors(), 1),
            Sample::Nothing
        ));
        let mut own = window(0, [0, 0], [10, 10], 0);
        own["pid"] = json!(4242);
        let Sample::Window(w) = hyprland::parse(&own, &monitors(), 4242) else {
            panic!("a window")
        };
        // /proc/4242 is not ours to read; ownership still comes from the pid.
        assert!(w.own_process);
    }

    /// Prints what each source sees right now:
    /// `cargo test -p clipper-platform -- --ignored --nocapture foreground_now`
    #[test]
    #[ignore = "needs a desktop session"]
    fn foreground_now() {
        println!("backend: {:?}", backend());
        for _ in 0..3 {
            println!("{:#?}", foreground_window());
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// The X11 path against whatever X server `DISPLAY` names (XWayland
    /// under Wayland, where "no active X window" is `Unknown`).
    #[test]
    #[ignore = "needs an X server (DISPLAY)"]
    fn x11_source_samples() {
        let source = x11::Source::connect().expect("X server");
        for authoritative in [true, false] {
            match source.sample(authoritative).expect("sample") {
                Sample::Window(w) => println!(
                    "window: class={:?} exe={:?} rect={:?} monitor={:?}",
                    w.class, w.exe, w.rect, w.monitor
                ),
                Sample::Nothing => println!("nothing (authoritative={authoritative})"),
                Sample::Unknown => println!("unknown (authoritative={authoritative})"),
            }
        }
    }

    /// Hyprland only: the sample must agree with `hyprctl activewindow`.
    #[test]
    #[ignore = "needs a Hyprland session"]
    fn hyprland_matches_hyprctl() {
        assert_eq!(backend(), Backend::Hyprland);
        let out = std::process::Command::new("hyprctl")
            .args(["activewindow", "-j"])
            .output()
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        match foreground_window() {
            Some(w) if json.get("class").is_some() => {
                assert_eq!(w.class, json["class"].as_str().unwrap());
                assert_eq!(w.title, json["title"].as_str().unwrap());
                assert_eq!(w.rect.left, json["at"][0].as_i64().unwrap() as i32);
            }
            None => assert!(json.get("class").is_none()),
            other => panic!("disagrees with hyprctl: {other:?} vs {json}"),
        }
    }
}
