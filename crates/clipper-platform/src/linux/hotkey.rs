//! System-wide hotkey on a dedicated worker thread (zero CPU when idle).
//!
//! Mirrors `windows::hotkey` (`GlobalHotkey`, `HotkeyHandle`, `RegisterError`).
//! Two backends, picked once at [`GlobalHotkey::spawn`]:
//!
//! * **Wayland** (and anything without an X server): the
//!   `org.freedesktop.portal.GlobalShortcuts` portal through `ashpd`. Wayland
//!   clients cannot grab keys themselves; the compositor owns the binding, the
//!   user approves it, and the compositor reports presses.
//! * **X11**: `XGrabKey` on the root window (also with Caps/Num Lock held).
//!
//! # Portal semantics
//!
//! The portal treats the app's requested trigger only as a *preference*: once
//! a shortcut id is bound, later preferences are ignored and the user (not the
//! app) rebinds it in the desktop's settings. That would make the in-app
//! hotkey picker a lie, so on KDE (which keeps the binding in `kglobalaccel`)
//! the backend reads the real binding back and, when the app's hotkey
//! differs, drops the stale binding and binds again with the new preference.
//! A trigger another shortcut already owns comes back unbound and is reported
//! as [`RegisterError::InUse`]. Other desktops cannot be read back; there the
//! compositor's choice stands.
//!
//! Binding needs an app id the portal knows. For an unsandboxed program that
//! means an installed `dev.clipuh.Clipuh.desktop` file (see [`APP_ID`]);
//! without it, the portal derives an id from the launching scope (works, but
//! the shortcut is then listed under that scope's name).

use std::fmt;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use clipper_core::hotkey::{Hotkey, Key};

/// Desktop-entry id the GlobalShortcuts portal files our shortcut under. The
/// packaging must install `<APP_ID>.desktop`; without it registration fails
/// and the portal falls back to an id derived from the process' scope.
pub const APP_ID: &str = "dev.clipuh.Clipuh";

/// Id of the one shortcut this app binds.
const SHORTCUT_ID: &str = "save-replay";
const SHORTCUT_DESCRIPTION: &str = "Save the instant replay";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegisterError {
    InUse,
    Failed(String),
    Stopped,
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("Another app already uses this shortcut."),
            Self::Failed(m) => f.write_str(m),
            Self::Stopped => f.write_str("The hotkey service is not running."),
        }
    }
}

impl std::error::Error for RegisterError {}

type Reply = async_channel::Sender<Result<(), RegisterError>>;
type Request = (Option<Hotkey>, Reply);

/// Which mechanism grabs the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Portal,
    X11,
}

impl Backend {
    /// A Wayland session (or no X server at all) goes through the portal; a
    /// plain X11 session grabs the key itself. Under Wayland `DISPLAY` is the
    /// XWayland server, where a grab would only see X clients' keys.
    fn detect() -> Self {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t.eq_ignore_ascii_case("wayland"));
        let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if x11 && !wayland {
            Self::X11
        } else {
            Self::Portal
        }
    }
}

/// Owner of the hotkey thread; dropping it unregisters and stops the thread.
pub struct GlobalHotkey {
    handle: HotkeyHandle,
    thread: Option<JoinHandle<()>>,
    done: mpsc::Receiver<()>,
}

#[derive(Clone, Debug)]
pub struct HotkeyHandle {
    tx: async_channel::Sender<Request>,
}

impl GlobalHotkey {
    /// `on_press` runs on the hotkey thread for each press and must not block.
    pub fn spawn(on_press: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        Self::spawn_with(Backend::detect(), on_press)
    }

    fn spawn_with(backend: Backend, on_press: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        let (tx, rx) = async_channel::unbounded::<Request>();
        let (done_tx, done) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("clipper-hotkey".into())
            .spawn(move || {
                match backend {
                    Backend::Portal => portal::run(rx, on_press),
                    Backend::X11 => x11::run(rx, on_press),
                }
                let _ = done_tx.send(());
            })?;
        Ok(Self {
            handle: HotkeyHandle { tx },
            thread: Some(thread),
            done,
        })
    }

    pub fn handle(&self) -> HotkeyHandle {
        self.handle.clone()
    }
}

impl Drop for GlobalHotkey {
    fn drop(&mut self) {
        self.handle.tx.close();
        // A portal call can block on a user dialog; do not hang shutdown on it.
        if self.done.recv_timeout(Duration::from_secs(3)).is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

impl HotkeyHandle {
    /// Replaces the registered hotkey (None unregisters). A failed change
    /// keeps the previous hotkey when the backend can (X11 always does).
    pub fn set(
        &self,
        hotkey: Option<Hotkey>,
    ) -> async_channel::Receiver<Result<(), RegisterError>> {
        let (reply, rx) = async_channel::bounded(1);
        if self.tx.try_send((hotkey, reply.clone())).is_err() {
            let _ = reply.try_send(Err(RegisterError::Stopped));
        }
        rx
    }
}

/// Fails every request with `message` until the channel closes: the backend
/// could not start, but the app should see why instead of a dead channel.
fn serve_failures(rx: &async_channel::Receiver<Request>, message: &str) {
    while let Ok((want, reply)) = rx.recv_blocking() {
        let result = match want {
            Some(_) => Err(RegisterError::Failed(message.to_owned())),
            None => Ok(()),
        };
        let _ = reply.try_send(result);
    }
}

// ---------------------------------------------------------------------------
// Key naming shared by the backends
// ---------------------------------------------------------------------------

/// X11 keysym of the key (the unshifted symbol).
fn keysym(key: Key) -> u32 {
    match key {
        Key::Letter(c) => c.to_ascii_lowercase() as u32,
        Key::Digit(d) => 0x30 + u32::from(d),
        Key::Function(n) => 0xffbe + u32::from(n) - 1,
    }
}

/// Trigger text of the XDG shortcuts specification (`CTRL+SHIFT+F10`).
fn portal_trigger(hotkey: &Hotkey) -> String {
    let m = hotkey.modifiers;
    let mut out = String::new();
    for (on, name) in [
        (m.ctrl, "CTRL"),
        (m.alt, "ALT"),
        (m.shift, "SHIFT"),
        (m.win, "LOGO"),
    ] {
        if on {
            out.push_str(name);
            out.push('+');
        }
    }
    match hotkey.key {
        Key::Letter(c) => out.push(c.to_ascii_lowercase()),
        other => out.push_str(&other.to_string()),
    }
    out
}

/// Qt key code of the hotkey, as `kglobalaccel` stores it.
fn qt_key_code(hotkey: &Hotkey) -> i32 {
    let m = hotkey.modifiers;
    let mut code = match hotkey.key {
        Key::Letter(c) => c.to_ascii_uppercase() as i32,
        Key::Digit(d) => 0x30 + i32::from(d),
        Key::Function(n) => 0x0100_0030 + i32::from(n) - 1,
    };
    if m.shift {
        code |= 0x0200_0000;
    }
    if m.ctrl {
        code |= 0x0400_0000;
    }
    if m.alt {
        code |= 0x0800_0000;
    }
    if m.win {
        code |= 0x1000_0000;
    }
    code
}

// ---------------------------------------------------------------------------
// Portal backend (Wayland)
// ---------------------------------------------------------------------------

mod portal {
    use std::pin::{Pin, pin};

    use ashpd::desktop::Session;
    use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
    use futures_util::future::{Either, select};
    use futures_util::stream::{self, Stream, StreamExt};

    use super::*;

    enum Event {
        Pressed,
        Closed,
    }

    /// A bound shortcut session and its signals.
    struct Live {
        shortcuts: GlobalShortcuts<'static>,
        session: Session<'static, GlobalShortcuts<'static>>,
        events: Pin<Box<dyn Stream<Item = Event>>>,
    }

    pub fn run(rx: async_channel::Receiver<Request>, on_press: impl Fn() + Send + 'static) {
        async_io::block_on(serve(rx, on_press));
    }

    async fn serve(rx: async_channel::Receiver<Request>, on_press: impl Fn()) {
        // Without this the portal cannot name the app (needs the .desktop
        // file); the shortcut still works under a derived id.
        if let Err(error) = ashpd::register_host_app(APP_ID.try_into().expect("valid app id")).await
        {
            log::info!("hotkey: portal app id {APP_ID} not registered: {error}");
        }
        let mut live: Option<Live> = None;
        // The hotkey that is bound (or wanted again after the portal restarts).
        let mut current: Option<Hotkey> = None;
        loop {
            let event = match live.as_mut() {
                Some(l) => match select(pin!(rx.recv()), pin!(l.events.next())).await {
                    Either::Left((request, _)) => Either::Left(request),
                    Either::Right((event, _)) => Either::Right(event),
                },
                None => Either::Left(rx.recv().await),
            };
            match event {
                Either::Left(Err(_)) => break,
                Either::Left(Ok((want, reply))) => {
                    let result = apply(&mut live, &mut current, want).await;
                    let _ = reply.try_send(result);
                }
                Either::Right(Some(Event::Pressed)) => on_press(),
                // The portal dropped the session (service restart, user
                // removed the binding): bind again from scratch if wanted.
                Either::Right(Some(Event::Closed) | None) => {
                    log::info!("hotkey: portal session ended");
                    live = None;
                    if let Some(hotkey) = current
                        && let Err(error) = bind(&mut live, hotkey).await
                    {
                        log::warn!("hotkey: could not rebind {hotkey}: {error}");
                    }
                }
            }
        }
        if let Some(l) = live {
            let _ = l.session.close().await;
        }
    }

    async fn apply(
        live: &mut Option<Live>,
        current: &mut Option<Hotkey>,
        want: Option<Hotkey>,
    ) -> Result<(), RegisterError> {
        let Some(hotkey) = want else {
            // The portal has no "unbind"; closing the session releases the keys.
            if let Some(l) = live.take() {
                let _ = l.session.close().await;
            }
            *current = None;
            return Ok(());
        };
        if live.is_some() && *current == Some(hotkey) {
            return Ok(());
        }
        let previous = *current;
        match bind(live, hotkey).await {
            Ok(()) => {
                *current = Some(hotkey);
                Ok(())
            }
            Err(error) => {
                // Keep what worked before, like RegisterHotKey-then-release.
                if let Some(old) = previous
                    && bind(live, old).await.is_err()
                {
                    *current = None;
                }
                Err(error)
            }
        }
    }

    /// Opens a session when needed and binds `hotkey`; a binding the desktop
    /// kept from earlier (or the user changed) must not win over it.
    async fn bind(live: &mut Option<Live>, hotkey: Hotkey) -> Result<(), RegisterError> {
        for attempt in 0..2 {
            if live.is_none() {
                *live = Some(open().await?);
            }
            let l = live.as_ref().expect("opened above");
            let trigger = portal_trigger(&hotkey);
            let shortcut = NewShortcut::new(SHORTCUT_ID, SHORTCUT_DESCRIPTION)
                .preferred_trigger(Some(trigger.as_str()));
            let response = l
                .shortcuts
                .bind_shortcuts(&l.session, &[shortcut], None)
                .await
                .and_then(|request| request.response())
                .map_err(map_error)?;
            let description = response
                .shortcuts()
                .iter()
                .find(|s| s.id() == SHORTCUT_ID)
                .map(|s| s.trigger_description().to_owned())
                .unwrap_or_default();
            match kde::bound_keys().await {
                // Not KDE (or no component): the compositor owns the key (Hyprland,
                // sway: bound in its config, no trigger reported). Nothing to verify.
                None => return Ok(()),
                Some(keys) if keys.is_empty() => return Err(RegisterError::InUse),
                Some(keys) if keys.contains(&qt_key_code(&hotkey)) => {
                    // KDE lets two actions share a key; the other one keeps
                    // working, so ours would never fire. Undo and report.
                    if kde::taken_by_other(qt_key_code(&hotkey)).await {
                        if let Some(l) = live.take() {
                            let _ = l.session.close().await;
                        }
                        kde::forget().await;
                        return Err(RegisterError::InUse);
                    }
                    return Ok(());
                }
                Some(_) if attempt == 0 => {
                    // Bound, but to what an earlier run or the user chose. The
                    // app's hotkey is the truth: drop the binding, bind anew.
                    log::info!("hotkey: desktop binding differs from {hotkey}, rebinding");
                    if let Some(l) = live.take() {
                        let _ = l.session.close().await;
                    }
                    kde::forget().await;
                }
                Some(_) => {
                    return Err(RegisterError::Failed(format!(
                        "The desktop bound this shortcut to {description}; change it in the \
                         system shortcut settings."
                    )));
                }
            }
        }
        Err(RegisterError::Failed(
            "The shortcut could not be bound.".into(),
        ))
    }

    async fn open() -> Result<Live, RegisterError> {
        let shortcuts = GlobalShortcuts::new().await.map_err(map_error)?;
        let session = shortcuts.create_session().await.map_err(map_error)?;
        let pressed = shortcuts
            .receive_activated()
            .await
            .map_err(map_error)?
            .filter(|a| std::future::ready(a.shortcut_id() == SHORTCUT_ID))
            .map(|_| Event::Pressed);
        let closed = session
            .receive_closed()
            .await
            .map_err(map_error)?
            .map(|()| Event::Closed);
        Ok(Live {
            shortcuts,
            session,
            events: Box::pin(stream::select(pressed, closed)),
        })
    }

    fn map_error(error: ashpd::Error) -> RegisterError {
        use ashpd::desktop::ResponseError;
        match &error {
            ashpd::Error::Response(ResponseError::Cancelled) => {
                RegisterError::Failed("The shortcut was not approved in the system dialog.".into())
            }
            ashpd::Error::PortalNotFound(_) => RegisterError::Failed(
                "This desktop has no global shortcuts portal (xdg-desktop-portal GlobalShortcuts)."
                    .into(),
            ),
            ashpd::Error::Zbus(zbus::Error::MethodError(name, ..))
                if name.as_str().ends_with("UnknownMethod")
                    || name.as_str().ends_with("ServiceUnknown")
                    || name.as_str().ends_with("UnknownInterface") =>
            {
                RegisterError::Failed(
                    "This desktop does not support global shortcuts through the portal.".into(),
                )
            }
            _ => RegisterError::Failed(format!("Global shortcut portal: {error}")),
        }
    }

    /// KDE keeps portal shortcuts in `kglobalaccel`, which the portal API
    /// cannot read or reset. Everything here is best effort: no KDE or no
    /// matching component means `None`/no-op, never an error.
    pub(super) mod kde {
        use super::*;
        use zbus::Connection;
        use zbus::zvariant::OwnedObjectPath;

        const SERVICE: &str = "org.kde.kglobalaccel";
        const MANAGER: &str = "org.kde.KGlobalAccel";

        /// Component unique name holding our shortcut.
        async fn component(conn: &Connection) -> Option<String> {
            let paths: Vec<OwnedObjectPath> = conn
                .call_method(
                    Some(SERVICE),
                    "/kglobalaccel",
                    Some(MANAGER),
                    "allComponents",
                    &(),
                )
                .await
                .ok()?
                .body()
                .deserialize()
                .ok()?;
            let mut fallback = None;
            for path in paths {
                let reply = conn
                    .call_method(
                        Some(SERVICE),
                        path.as_str(),
                        Some("org.kde.kglobalaccel.Component"),
                        "shortcutNames",
                        &(),
                    )
                    .await
                    .ok()?;
                let names: Vec<String> = reply.body().deserialize().ok()?;
                if !names.iter().any(|n| n == SHORTCUT_ID) {
                    continue;
                }
                let unique = unique_name(&path);
                if unique == APP_ID.replace('.', "_") {
                    return Some(APP_ID.to_owned());
                }
                // A scope-derived id: the object path escapes dots as `_`,
                // so ask the component for its real name.
                let name = conn
                    .call_method(
                        Some(SERVICE),
                        path.as_str(),
                        Some("org.freedesktop.DBus.Properties"),
                        "Get",
                        &("org.kde.kglobalaccel.Component", "uniqueName"),
                    )
                    .await
                    .ok()
                    .and_then(|r| {
                        r.body()
                            .deserialize::<zbus::zvariant::OwnedValue>()
                            .ok()
                            .and_then(|v| String::try_from(v).ok())
                    });
                fallback = fallback.or(name);
            }
            fallback
        }

        fn unique_name(path: &OwnedObjectPath) -> String {
            path.as_str()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned()
        }

        /// Qt key codes currently bound to our shortcut; `None` when KDE (or
        /// the component) is not there.
        pub(crate) async fn bound_keys() -> Option<Vec<i32>> {
            let conn = Connection::session().await.ok()?;
            let component = component(&conn).await?;
            let id = [component.as_str(), SHORTCUT_ID, "", ""];
            let reply = conn
                .call_method(
                    Some(SERVICE),
                    "/kglobalaccel",
                    Some(MANAGER),
                    "shortcutKeys",
                    &(&id[..],),
                )
                .await
                .ok()?;
            let keys: Vec<(Vec<i32>,)> = reply.body().deserialize().ok()?;
            Some(
                keys.into_iter()
                    .filter_map(|(sequence,)| sequence.first().copied())
                    .filter(|&k| k != 0)
                    .collect(),
            )
        }

        /// `true` when a global shortcut other than ours uses `key`.
        pub(crate) async fn taken_by_other(key: i32) -> bool {
            type Info = (
                String,
                String,
                String,
                String,
                String,
                String,
                Vec<i32>,
                Vec<i32>,
            );
            let Ok(conn) = Connection::session().await else {
                return false;
            };
            let Some(component) = component(&conn).await else {
                return false;
            };
            let Ok(reply) = conn
                .call_method(
                    Some(SERVICE),
                    "/kglobalaccel",
                    Some(MANAGER),
                    "getGlobalShortcutsByKey",
                    &(key,),
                )
                .await
            else {
                return false;
            };
            let holders: Vec<Info> = reply.body().deserialize().unwrap_or_default();
            holders
                .iter()
                .any(|h| !(h.2 == component && h.0 == SHORTCUT_ID))
        }

        /// Removes our shortcut from `kglobalaccel` so the next bind takes the
        /// preferred trigger.
        pub(crate) async fn forget() {
            let Ok(conn) = Connection::session().await else {
                return;
            };
            let Some(component) = component(&conn).await else {
                return;
            };
            let _ = conn
                .call_method(
                    Some(SERVICE),
                    "/kglobalaccel",
                    Some(MANAGER),
                    "unregister",
                    &(component.as_str(), SHORTCUT_ID),
                )
                .await;
        }
    }
}

// ---------------------------------------------------------------------------
// X11 backend
// ---------------------------------------------------------------------------

mod x11 {
    use std::sync::{Arc, Mutex, PoisonError};

    use x11rb::connection::Connection;
    use x11rb::errors::ReplyError;
    use x11rb::protocol::xkb::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{
        self, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode,
        ModMask, WindowClass,
    };
    use x11rb::protocol::{ErrorKind, Event};
    use x11rb::rust_connection::RustConnection;

    use super::*;

    /// Modifiers that matter when matching a press (the rest are lock bits).
    const RELEVANT: u16 = 0x0001 /* shift */ | 0x0004 /* ctrl */ | 0x0008 /* alt */ | 0x0040 /* super */;
    const SHIFT: u16 = 0x0001;
    const LOCK: u16 = 0x0002;
    const CONTROL: u16 = 0x0004;
    const MOD1: u16 = 0x0008;
    const MOD2: u16 = 0x0010;
    const MOD4: u16 = 0x0040;

    struct Shared {
        conn: RustConnection,
        root: xproto::Window,
        /// Our own input-only window: the target of the wake-up message.
        helper: xproto::Window,
        /// The grabbed key; read by the event thread.
        grabbed: Mutex<Option<Grab>>,
    }

    #[derive(Clone, Copy)]
    struct Grab {
        keycode: u8,
        modifiers: u16,
        hotkey: Hotkey,
    }

    pub(super) fn modifier_mask(hotkey: &Hotkey) -> u16 {
        let m = hotkey.modifiers;
        let mut mask = 0;
        if m.shift {
            mask |= SHIFT;
        }
        if m.ctrl {
            mask |= CONTROL;
        }
        if m.alt {
            mask |= MOD1;
        }
        if m.win {
            mask |= MOD4;
        }
        mask
    }

    pub fn run(rx: async_channel::Receiver<Request>, on_press: impl Fn() + Send + 'static) {
        let shared = match connect() {
            Ok(shared) => Arc::new(shared),
            Err(message) => return serve_failures(&rx, &message),
        };
        let events = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("clipper-hotkey-x11".into())
                .spawn(move || listen(&shared, on_press))
        };
        let Ok(events) = events else {
            return serve_failures(&rx, "could not start the X11 event thread");
        };
        while let Ok((want, reply)) = rx.recv_blocking() {
            let _ = reply.try_send(apply(&shared, want));
        }
        // Unblock the event thread: it waits for X events.
        let wake = ClientMessageEvent::new(32, shared.helper, shared.helper_atom(), [0u32; 5]);
        let _ = shared
            .conn
            .send_event(false, shared.helper, EventMask::NO_EVENT, wake);
        let _ = shared.conn.flush();
        let _ = events.join();
        let _ = apply(&shared, None);
    }

    fn connect() -> Result<Shared, String> {
        let (conn, screen) = RustConnection::connect(None).map_err(|e| format!("X11: {e}"))?;
        let root = conn.setup().roots[screen].root;
        let helper = conn.generate_id().map_err(|e| format!("X11: {e}"))?;
        conn.create_window(
            0,
            helper,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .map_err(|e| format!("X11: {e}"))?;
        // Report keys as plain presses while held (no fake release/press
        // pairs); without XKB the held-flag below degrades to a debounce.
        if conn
            .xkb_use_extension(1, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.supported)
        {
            let flag = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
            let _ = conn.xkb_per_client_flags(
                xkb::ID::USE_CORE_KBD.into(),
                flag,
                flag,
                xkb::BoolCtrl::default(),
                xkb::BoolCtrl::default(),
                xkb::BoolCtrl::default(),
            );
        }
        // Keyboard layout changes arrive as MappingNotify (always delivered).
        conn.flush().map_err(|e| format!("X11: {e}"))?;
        Ok(Shared {
            conn,
            root,
            helper,
            grabbed: Mutex::new(None),
        })
    }

    impl Shared {
        /// Any atom does; the message only has to reach this connection.
        fn helper_atom(&self) -> xproto::Atom {
            xproto::AtomEnum::STRING.into()
        }
    }

    fn listen(shared: &Shared, on_press: impl Fn()) {
        let mut held = false;
        loop {
            let Ok(event) = shared.conn.wait_for_event() else {
                return;
            };
            match event {
                Event::KeyPress(press) => {
                    let grab = *shared
                        .grabbed
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some(g) = grab
                        && press.detail == g.keycode
                        && u16::from(press.state) & RELEVANT == g.modifiers
                        && !held
                    {
                        held = true;
                        on_press();
                    }
                }
                Event::KeyRelease(_) => held = false,
                Event::MappingNotify(m) if m.request == xproto::Mapping::KEYBOARD => {
                    // New layout: the key may now live on another keycode.
                    let want = shared
                        .grabbed
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .map(|g| g.hotkey);
                    if want.is_some() {
                        let _ = apply(shared, want);
                    }
                }
                Event::ClientMessage(m) if m.window == shared.helper => return,
                Event::Error(_) => {}
                _ => {}
            }
        }
    }

    /// Keycode that produces `keysym` in any shift level of the current layout.
    fn keycode_of(conn: &RustConnection, keysym: u32) -> Result<u8, RegisterError> {
        let setup = conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let failed = |e: &dyn std::fmt::Display| RegisterError::Failed(format!("X11: {e}"));
        let map = conn
            .get_keyboard_mapping(min, max - min + 1)
            .map_err(|e| failed(&e))?
            .reply()
            .map_err(|e| failed(&e))?;
        let per = usize::from(map.keysyms_per_keycode).max(1);
        // Prefer the first column (the unshifted symbol) over later levels.
        (0..per)
            .find_map(|column| {
                map.keysyms
                    .chunks(per)
                    .position(|syms| syms.get(column) == Some(&keysym))
                    .map(|index| min + index as u8)
            })
            .ok_or_else(|| {
                RegisterError::Failed("This key is not on the current keyboard layout.".into())
            })
    }

    /// Grabs with every Caps/Num Lock combination. Fails with `InUse` when
    /// another client holds the key.
    fn grab(shared: &Shared, keycode: u8, modifiers: u16) -> Result<(), RegisterError> {
        let mut cookies = Vec::new();
        for locks in [0, LOCK, MOD2, LOCK | MOD2] {
            cookies.push(
                xproto::grab_key(
                    &shared.conn,
                    true,
                    shared.root,
                    ModMask::from(modifiers | locks),
                    keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .map_err(|e| RegisterError::Failed(format!("X11: {e}")))?,
            );
        }
        let mut result = Ok(());
        for cookie in cookies {
            match cookie.check() {
                Ok(()) => {}
                Err(ReplyError::X11Error(e)) if e.error_kind == ErrorKind::Access => {
                    result = Err(RegisterError::InUse);
                }
                Err(e) => result = Err(RegisterError::Failed(format!("X11: {e}"))),
            }
        }
        if result.is_err() {
            ungrab(shared, keycode, modifiers);
        }
        result
    }

    fn ungrab(shared: &Shared, keycode: u8, modifiers: u16) {
        for locks in [0, LOCK, MOD2, LOCK | MOD2] {
            let _ = xproto::ungrab_key(
                &shared.conn,
                keycode,
                shared.root,
                ModMask::from(modifiers | locks),
            );
        }
        let _ = shared.conn.flush();
    }

    fn apply(shared: &Shared, want: Option<Hotkey>) -> Result<(), RegisterError> {
        let mut grabbed = shared
            .grabbed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let old = *grabbed;
        let Some(hotkey) = want else {
            if let Some(g) = old {
                ungrab(shared, g.keycode, g.modifiers);
            }
            *grabbed = None;
            return Ok(());
        };
        let keycode = keycode_of(&shared.conn, keysym(hotkey.key))?;
        let modifiers = modifier_mask(&hotkey);
        let new = Grab {
            keycode,
            modifiers,
            hotkey,
        };
        if let Some(g) = old
            && g.keycode == keycode
            && g.modifiers == modifiers
        {
            return Ok(());
        }
        // The new grab first: when it fails the old one stays in place.
        grab(shared, keycode, modifiers)?;
        if let Some(g) = old {
            ungrab(shared, g.keycode, g.modifiers);
        }
        *grabbed = Some(new);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipper_core::hotkey::Modifiers;

    fn hk(text: &str) -> Hotkey {
        text.parse().unwrap()
    }

    fn set(h: &HotkeyHandle, k: Option<Hotkey>) -> Result<(), RegisterError> {
        h.set(k).recv_blocking().unwrap()
    }

    #[test]
    fn portal_trigger_follows_the_xdg_shortcuts_spec() {
        assert_eq!(portal_trigger(&hk("Ctrl+Shift+F10")), "CTRL+SHIFT+F10");
        assert_eq!(portal_trigger(&hk("Alt+Ctrl+S")), "CTRL+ALT+s");
        assert_eq!(portal_trigger(&hk("Ctrl+Win+7")), "CTRL+LOGO+7");
        assert_eq!(portal_trigger(&hk("F9")), "F9");
    }

    #[test]
    fn qt_codes_match_kglobalaccel() {
        // Qt::CTRL | Qt::SHIFT | Qt::Key_F10, as kglobalshortcutsrc stores it.
        assert_eq!(qt_key_code(&hk("Ctrl+Shift+F10")), 0x0700_0039);
        assert_eq!(qt_key_code(&hk("Ctrl+Alt+S")), 0x0c00_0053);
        assert_eq!(qt_key_code(&hk("Ctrl+Win+5")), 0x1400_0035);
    }

    #[test]
    fn keysyms_are_the_unshifted_symbols() {
        assert_eq!(keysym(Key::Letter('A')), 0x61);
        assert_eq!(keysym(Key::Digit(0)), 0x30);
        assert_eq!(keysym(Key::Function(1)), 0xffbe);
        assert_eq!(keysym(Key::Function(10)), 0xffc7);
        assert_eq!(keysym(Key::Function(24)), 0xffd5);
    }

    #[test]
    fn x11_modifier_masks() {
        let all = Hotkey {
            modifiers: Modifiers {
                ctrl: true,
                alt: true,
                shift: true,
                win: true,
            },
            key: Key::Function(9),
        };
        assert_eq!(x11::modifier_mask(&all), 0x0001 | 0x0004 | 0x0008 | 0x0040);
        assert_eq!(x11::modifier_mask(&hk("F9")), 0);
    }

    #[test]
    fn stopped_after_drop() {
        let g = GlobalHotkey::spawn_with(Backend::Portal, || {}).unwrap();
        let h = g.handle();
        drop(g);
        assert_eq!(set(&h, None), Err(RegisterError::Stopped));
    }

    #[test]
    fn unset_without_binding_is_ok() {
        let g = GlobalHotkey::spawn_with(Backend::Portal, || {}).unwrap();
        assert_eq!(set(&g.handle(), None), Ok(()));
    }

    // ---- X11 (needs an X server; XWayland counts) --------------------------

    mod live_x11 {
        use super::*;
        use std::sync::mpsc;
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::protocol::xtest::ConnectionExt as _;
        use x11rb::wrapper::ConnectionExt as _;

        fn press(keycode: u8, mods: &[u8]) {
            let (conn, screen) = x11rb::connect(None).unwrap();
            let root = conn.setup().roots[screen].root;
            for &m in mods {
                conn.xtest_fake_input(2, m, 0, root, 0, 0, 0).unwrap();
            }
            conn.xtest_fake_input(2, keycode, 0, root, 0, 0, 0)
                .unwrap()
                .check()
                .unwrap();
            conn.xtest_fake_input(3, keycode, 0, root, 0, 0, 0).unwrap();
            for &m in mods.iter().rev() {
                conn.xtest_fake_input(3, m, 0, root, 0, 0, 0).unwrap();
            }
            conn.sync().unwrap();
        }

        fn code(conn: &impl Connection, sym: u32) -> u8 {
            let setup = conn.setup();
            let (min, max) = (setup.min_keycode, setup.max_keycode);
            let map = conn
                .get_keyboard_mapping(min, max - min + 1)
                .unwrap()
                .reply()
                .unwrap();
            let per = map.keysyms_per_keycode as usize;
            min + map
                .keysyms
                .chunks(per)
                .position(|s| s.first() == Some(&sym))
                .unwrap() as u8
        }

        /// Grabs a key, injects it with XTest, measures press to callback.
        /// `cargo test -p clipper-platform -- --ignored --nocapture x11_`
        #[test]
        #[ignore = "needs an X server (DISPLAY)"]
        fn x11_press_fires_callback_and_conflicts_are_reported() {
            let (tx, rx) = mpsc::channel();
            let g = GlobalHotkey::spawn_with(Backend::X11, move || {
                let _ = tx.send(std::time::Instant::now());
            })
            .unwrap();
            let other = GlobalHotkey::spawn_with(Backend::X11, || {}).unwrap();
            let h = g.handle();
            // No modifiers: XWayland (the only X server here) takes modifier
            // state from Wayland, so XTest cannot fake a held Ctrl.
            let combo = hk("F9");
            assert_eq!(set(&h, Some(combo)), Ok(()));
            assert_eq!(set(&h, Some(combo)), Ok(()));
            assert_eq!(set(&other.handle(), Some(combo)), Err(RegisterError::InUse));

            let (conn, _) = x11rb::connect(None).unwrap();
            let f9 = code(&conn, 0xffc6);
            let mut samples = Vec::new();
            for _ in 0..10 {
                let sent = std::time::Instant::now();
                press(f9, &[]);
                let fired = rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("hotkey fired");
                samples.push(fired - sent);
            }
            samples.sort();
            println!(
                "x11 hotkey latency: p50 {:?}, max {:?}",
                samples[5], samples[9]
            );
            // Another key must not fire.
            press(code(&conn, 0xffc4), &[]);
            assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());

            // Change: new combo works, old one is free again.
            let next = hk("F8");
            assert_eq!(set(&h, Some(next)), Ok(()));
            assert_eq!(set(&other.handle(), Some(combo)), Ok(()));
            assert_eq!(set(&other.handle(), Some(next)), Err(RegisterError::InUse));
            // A failed change keeps the previous grab.
            assert_eq!(set(&h, Some(combo)), Err(RegisterError::InUse));
            press(code(&conn, 0xffc5), &[]);
            rx.recv_timeout(Duration::from_secs(2))
                .expect("old hotkey kept");
            assert_eq!(set(&h, None), Ok(()));
        }
    }

    // ---- Portal (needs a desktop with GlobalShortcuts; presses via KDE) ----

    mod live_portal {
        use super::*;
        use std::sync::mpsc;
        use zbus::blocking::Connection;
        use zbus::zvariant::OwnedObjectPath;

        /// Triggers the shortcut the way a key press would: through
        /// `kglobalaccel`, which is what KWin calls too.
        fn invoke() {
            if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
                let status = std::process::Command::new("hyprctl")
                    .args([
                        "dispatch",
                        &format!("hl.dsp.global(\"{APP_ID}:{SHORTCUT_ID}\")"),
                    ])
                    .output()
                    .unwrap();
                assert!(status.status.success());
                return;
            }
            let conn = Connection::session().unwrap();
            let svc = Some("org.kde.kglobalaccel");
            let paths: Vec<OwnedObjectPath> = conn
                .call_method(
                    svc,
                    "/kglobalaccel",
                    Some("org.kde.KGlobalAccel"),
                    "allComponents",
                    &(),
                )
                .unwrap()
                .body()
                .deserialize()
                .unwrap();
            let component = "org.kde.kglobalaccel.Component";
            for path in paths {
                let names: Vec<String> = conn
                    .call_method(svc, path.as_str(), Some(component), "shortcutNames", &())
                    .unwrap()
                    .body()
                    .deserialize()
                    .unwrap();
                if names.iter().any(|n| n == SHORTCUT_ID) {
                    conn.call_method(
                        svc,
                        path.as_str(),
                        Some(component),
                        "invokeShortcut",
                        &(SHORTCUT_ID,),
                    )
                    .unwrap();
                    return;
                }
            }
            panic!("no kglobalaccel component holds {SHORTCUT_ID}");
        }

        /// KDE files portal shortcuts under an installed desktop entry only;
        /// the test provides one for its duration.
        struct DesktopEntry(std::path::PathBuf);

        impl DesktopEntry {
            fn install() -> Option<Self> {
                let dir = std::path::PathBuf::from(std::env::var_os("HOME")?)
                    .join(".local/share/applications");
                let path = dir.join(format!("{APP_ID}.desktop"));
                if path.exists() {
                    return None;
                }
                std::fs::create_dir_all(&dir).ok()?;
                std::fs::write(
                    &path,
                    "[Desktop Entry]\nType=Application\nName=Clipuh (test)\nExec=true\nNoDisplay=true\n",
                )
                .ok()?;
                Some(Self(path))
            }
        }

        impl Drop for DesktopEntry {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        fn bound() -> Option<Vec<i32>> {
            async_io::block_on(portal::kde::bound_keys())
        }

        /// Plasma (presses via `kglobalaccel`) or Hyprland (`hyprctl dispatch
        /// global`); the readback asserts only run on KDE. Installs a temporary
        /// `~/.local/share/applications/dev.clipuh.Clipuh.desktop`.
        /// `cargo test -p clipper-platform -- --ignored --nocapture portal_`
        #[test]
        #[ignore = "needs a Plasma or Hyprland session; registers a real global shortcut"]
        fn portal_bind_rebind_and_press() {
            let _entry = DesktopEntry::install();
            let kde = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none();
            let (tx, rx) = mpsc::channel();
            let g = GlobalHotkey::spawn_with(Backend::Portal, move || {
                let _ = tx.send(());
            })
            .unwrap();
            let h = g.handle();
            let first = hk("Ctrl+Shift+F9");
            let started = std::time::Instant::now();
            assert_eq!(set(&h, Some(first)), Ok(()));
            println!("first bind took {:?}", started.elapsed());
            if kde {
                assert_eq!(bound(), Some(vec![qt_key_code(&first)]));
            }
            assert_eq!(set(&h, Some(first)), Ok(()));

            invoke();
            rx.recv_timeout(Duration::from_secs(3))
                .expect("press delivered");

            // The user changed the hotkey in the app: the desktop follows.
            let second = hk("Ctrl+Shift+F8");
            let started = std::time::Instant::now();
            assert_eq!(set(&h, Some(second)), Ok(()));
            println!("rebind took {:?}", started.elapsed());
            if kde {
                assert_eq!(bound(), Some(vec![qt_key_code(&second)]));
            }
            invoke();
            rx.recv_timeout(Duration::from_secs(3))
                .expect("press after rebind");

            // A fresh service instance finds the stale binding and replaces it.
            drop(g);
            let (tx, rx) = mpsc::channel();
            let g = GlobalHotkey::spawn_with(Backend::Portal, move || {
                let _ = tx.send(());
            })
            .unwrap();
            assert_eq!(set(&g.handle(), Some(first)), Ok(()));
            if kde {
                assert_eq!(bound(), Some(vec![qt_key_code(&first)]));
            }
            invoke();
            rx.recv_timeout(Duration::from_secs(3))
                .expect("press after restart");

            assert_eq!(set(&g.handle(), None), Ok(()));
            async_io::block_on(portal::kde::forget());
        }
    }
}
