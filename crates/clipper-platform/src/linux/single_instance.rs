//! One running app per user session; a later start asks the first instance to
//! come to the front.
// TODO(linux): a D-Bus well-known name (or a lock file plus a socket) in the
// session; activation and quit requests arrive over it.

use std::io::Result;

use async_channel::Sender;

/// Outcome of [`acquire`].
pub enum Instance {
    /// This process is the first instance; keep the lock alive while running.
    Primary(InstanceLock),
    /// Another instance of the same `name` runs in this session.
    AlreadyRunning(Activator),
}

/// Held by the first instance. Dropping it releases the name.
pub struct InstanceLock;

/// Lets a later start bring the first instance to the front.
pub struct Activator;

/// Delivers activation requests; dropping it stops its thread.
pub struct ActivationListener;

/// Claims `name` for this user session. Stub: always the primary instance.
pub fn acquire(_name: &str) -> Result<Instance> {
    Ok(Instance::Primary(InstanceLock))
}

/// Asks the running instance called `name` to exit. Returns `false` when no
/// such instance runs. Stub: none does.
pub fn request_quit(_name: &str) -> Result<bool> {
    Ok(false)
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // The real backend releases the name here.
    }
}

impl Drop for ActivationListener {
    fn drop(&mut self) {
        // The real backend stops its listener thread here.
    }
}

impl InstanceLock {
    /// Sends `()` on `activated` for every activation request and on `quit` for
    /// every [`request_quit`].
    pub fn listen(&self, _activated: Sender<()>, _quit: Sender<()>) -> Result<ActivationListener> {
        Ok(ActivationListener)
    }
}

impl Activator {
    /// Asks the first instance to show its window.
    pub fn activate(&self) -> Result<()> {
        Err(super::unsupported("activating a running instance"))
    }
}
