//! Finds, downloads and installs new clipuh versions with Velopack.
//!
//! Only installations made by the Velopack setup can update themselves; for
//! the portable ZIP and older installers [`Updater::detect`] returns `None`.
//!
//! Nothing here installs anything on its own. A download is started by the
//! user, and [`ReadyUpdate::install_after_exit`] must be called at the very
//! end of the process: Velopack's updater waits only 60 seconds for it to
//! exit, so recordings have to be finalized before.
//!
//! Velopack checks the size and checksum of a package against the release
//! feed. That detects broken downloads. It is not a signature: the trust
//! anchor is HTTPS and the GitHub repository.
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex, PoisonError};

#[cfg(windows)]
mod velopack_updater;
#[cfg(windows)]
pub use velopack_updater::{AvailableUpdate, ReadyUpdate, Updater, run_startup_hooks};

#[cfg(not(windows))]
mod unsupported;
#[cfg(not(windows))]
pub use unsupported::{AvailableUpdate, ReadyUpdate, Updater, run_startup_hooks};

/// The update the user chose to install, handed from the UI to the end of
/// `main`, where everything else has been shut down.
#[derive(Clone, Default)]
pub struct InstallOnExit(Arc<Mutex<Option<Requested>>>);

/// An update the user chose to install, and whether clipuh starts again
/// afterwards.
#[derive(Clone)]
pub struct Requested<U = ReadyUpdate> {
    pub update: U,
    pub restart: bool,
}

impl InstallOnExit {
    /// Installs `update` after exit and starts clipuh again.
    pub fn request(&self, update: ReadyUpdate) {
        set(&self.0, update, true);
    }

    /// Installs `update` after exit and does not start clipuh again.
    pub fn request_without_restart(&self, update: ReadyUpdate) {
        set(&self.0, update, false);
    }

    pub fn take(&self) -> Option<Requested> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// A later request replaces an earlier one, flag included.
fn set<U>(slot: &Mutex<Option<Requested<U>>>, update: U, restart: bool) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Requested { update, restart });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_carries_its_restart_flag_and_the_last_one_wins() {
        let slot = Mutex::new(None);
        set(&slot, "1.0", false);
        set(&slot, "2.0", true);
        let taken = slot.lock().unwrap().take().unwrap();
        assert_eq!((taken.update, taken.restart), ("2.0", true));
        set(&slot, "3.0", false);
        let taken = slot.lock().unwrap().take().unwrap();
        assert_eq!((taken.update, taken.restart), ("3.0", false));
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn a_build_outside_a_velopack_install_cannot_update() {
        assert!(Updater::detect().is_none());
        assert!(InstallOnExit::default().take().is_none());
    }
}
