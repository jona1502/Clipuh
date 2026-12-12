//! One running app per user session: an exclusive `flock` on a lock file in
//! `$XDG_RUNTIME_DIR` marks the first instance, and a unix socket next to it
//! lets a later start ask it to come to the front ([`Activator::activate`])
//! or to exit ([`request_quit`]).
//!
//! The runtime directory is private to the user (mode 0700), so only
//! processes of the same user can reach the socket. The kernel releases the
//! lock when the owner dies, so a crash never leaves the name taken.

use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use async_channel::{Sender, TrySendError};

/// Outcome of [`acquire`].
pub enum Instance {
    /// This process is the first instance; keep the lock alive while running.
    Primary(InstanceLock),
    /// Another instance of the same `name` runs in this session.
    AlreadyRunning(Activator),
}

/// Held by the first instance. Dropping it releases the name.
pub struct InstanceLock {
    _lock: File,
    listener: UnixListener,
    socket: PathBuf,
}

/// Lets a later start bring the first instance to the front.
pub struct Activator {
    socket: PathBuf,
}

/// Delivers activation requests; dropping it stops and joins its thread.
pub struct ActivationListener {
    socket: PathBuf,
    worker: Option<JoinHandle<()>>,
}

const ACTIVATE: &[u8] = b"activate\n";
const QUIT: &[u8] = b"quit\n";
const STOP: &[u8] = b"stop\n";

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(|| {
            // No session runtime dir: a per-user private directory in /tmp.
            let dir =
                std::env::temp_dir().join(format!("clipuh-{}", rustix::process::getuid().as_raw()));
            let _ = std::fs::create_dir(&dir);
            let _ =
                std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));
            dir
        })
}

fn paths(name: &str) -> (PathBuf, PathBuf) {
    // The name is a constant of the app; keep path separators out regardless.
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dir = runtime_dir();
    (
        dir.join(format!("{safe}.lock")),
        dir.join(format!("{safe}.sock")),
    )
}

/// Claims `name` for this user session.
pub fn acquire(name: &str) -> Result<Instance> {
    let (lock_path, socket) = paths(name);
    acquire_at(&lock_path, &socket)
}

fn acquire_at(lock_path: &Path, socket: &Path) -> Result<Instance> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Ok(Instance::AlreadyRunning(Activator {
                socket: socket.to_path_buf(),
            }));
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    // We own the name, so any socket file is stale.
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)?;
    Ok(Instance::Primary(InstanceLock {
        _lock: lock,
        listener,
        socket: socket.to_path_buf(),
    }))
}

fn send(socket: &Path, message: &[u8]) -> Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(message)
}

/// Like [`send`], but retries briefly: a first instance that holds the lock
/// may not have bound its socket yet.
fn send_retrying(socket: &Path, message: &[u8]) -> Result<()> {
    let mut last = None;
    for _ in 0..20 {
        match send(socket, message) {
            Ok(()) => return Ok(()),
            Err(error) => last = Some(error),
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(last.unwrap_or_else(|| Error::other("unreachable")))
}

/// Asks the running instance called `name` to exit, the same way the tray
/// menu's "Exit clipuh" does. Returns `false` when no such instance runs. It
/// does not wait for the exit.
pub fn request_quit(name: &str) -> Result<bool> {
    let (_, socket) = paths(name);
    match send(&socket, QUIT) {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

impl InstanceLock {
    /// Sends `()` on `activated` for every activation request and on `quit` for
    /// every [`request_quit`] (a full channel drops the request; one pending
    /// request is enough, and one made before this call is kept in the socket
    /// backlog).
    pub fn listen(&self, activated: Sender<()>, quit: Sender<()>) -> Result<ActivationListener> {
        let listener = self.listener.try_clone()?;
        let worker = thread::Builder::new()
            .name("clipuh-single-instance".into())
            .spawn(move || listen_loop(&listener, &activated, &quit))?;
        Ok(ActivationListener {
            socket: self.socket.clone(),
            worker: Some(worker),
        })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // The lock is released when the file closes; remove the socket first
        // so a new first instance never races with our stale path.
        let _ = std::fs::remove_file(&self.socket);
    }
}

impl Activator {
    /// Asks the first instance to show its window. Wayland offers no way to
    /// hand over the foreground; the first instance uses an activation token
    /// or the compositor's own policy.
    pub fn activate(&self) -> Result<()> {
        send_retrying(&self.socket, ACTIVATE)
    }
}

impl Drop for ActivationListener {
    fn drop(&mut self) {
        let _ = send(&self.socket, STOP);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn listen_loop(listener: &UnixListener, activated: &Sender<()>, quit: &Sender<()>) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let mut buffer = Vec::with_capacity(16);
        // Messages are short; a misbehaving peer is cut off after 32 bytes.
        let _ = (&mut stream).take(32).read_to_end(&mut buffer);
        let sender = match buffer.as_slice() {
            ACTIVATE => activated,
            QUIT => quit,
            STOP => return,
            _ => continue,
        };
        if matches!(sender.try_send(()), Err(TrySendError::Closed(()))) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "clipper-si-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        (dir.join("t.lock"), dir.join("t.sock"), dir)
    }

    #[test]
    fn first_is_primary_second_activates_and_quits() {
        let (lock_path, socket, dir) = temp();
        let Instance::Primary(lock) = acquire_at(&lock_path, &socket).unwrap() else {
            panic!("expected primary");
        };
        let Instance::AlreadyRunning(activator) = acquire_at(&lock_path, &socket).unwrap() else {
            panic!("expected already running");
        };
        // A request made before `listen` is kept.
        activator.activate().unwrap();
        let (a_tx, a_rx) = async_channel::bounded(1);
        let (q_tx, q_rx) = async_channel::bounded(1);
        let listener = lock.listen(a_tx, q_tx).unwrap();
        a_rx.recv_blocking().unwrap();
        send(&socket, QUIT).unwrap();
        q_rx.recv_blocking().unwrap();
        drop(listener);
        drop(lock);
        assert!(!socket.exists());
        // The name is free again.
        assert!(matches!(
            acquire_at(&lock_path, &socket).unwrap(),
            Instance::Primary(_)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn quit_without_instance_is_false() {
        assert!(!request_quit("clipper-test-no-such-instance").unwrap());
    }
}
