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
#![cfg(windows)]
#![forbid(unsafe_code)]

use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use velopack::sources::{GithubSource, UpdateSource};
use velopack::{UpdateCheck, UpdateInfo, UpdateManager, VelopackApp, VelopackAsset};

/// Public repository whose GitHub Releases carry the update packages.
const REPOSITORY: &str = "https://github.com/jona1502/Clipuh";

/// Velopack's requests have no timeout of their own.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// Handles Velopack's install, update and uninstall callbacks. Must be the
/// first thing `main` does: for a callback it runs the hook and ends the
/// process. Does nothing for other installations.
pub fn run_startup_hooks(after_install: impl FnOnce(), before_uninstall: impl FnOnce()) {
    VelopackApp::build()
        // The default would install a downloaded update on the next start
        // (also at sign-in) without asking.
        .set_auto_apply_on_startup(false)
        .on_after_install_fast_callback(|_| after_install())
        .on_before_uninstall_fast_callback(|_| before_uninstall())
        .run();
}

/// Prerelease builds are offered newer prereleases, stable builds never are.
fn follows_prereleases(version: &str) -> bool {
    semver::Version::parse(version).is_ok_and(|version| !version.pre.is_empty())
}

/// Runs `work` on its own thread and stops waiting for it after `timeout`.
fn with_timeout<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("clipuh-update-check".into())
        .spawn(move || {
            let _ = sender.send(work());
        })
        .map_err(|error| error.to_string())?;
    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err("the update server did not answer in time".into()),
        Err(RecvTimeoutError::Disconnected) => Err("the update check stopped unexpectedly".into()),
    }
}

/// Updates this installation. Cheap to clone; the methods that use the
/// network block, so call those off the UI thread.
#[derive(Clone)]
pub struct Updater {
    manager: UpdateManager,
}

impl Updater {
    /// The updater of this installation, or `None` if it was not installed by
    /// the Velopack setup. Does not use the network.
    pub fn detect() -> Option<Self> {
        let prereleases = follows_prereleases(env!("CARGO_PKG_VERSION"));
        Self::with_source(GithubSource::new(REPOSITORY, None, prereleases))
    }

    /// [`Updater::detect`] with another release source (for tests).
    pub fn with_source(source: impl UpdateSource + 'static) -> Option<Self> {
        match UpdateManager::new(source, None, None) {
            Ok(manager) => Some(Self { manager }),
            Err(error) => {
                log::info!("updates: not available for this installation: {error}");
                None
            }
        }
    }

    /// A newer version, if there is one.
    pub fn check(&self) -> Result<Option<AvailableUpdate>, String> {
        let manager = self.manager.clone();
        with_timeout(CHECK_TIMEOUT, move || match manager.check_for_updates() {
            Ok(UpdateCheck::UpdateAvailable(info)) => Ok(Some(AvailableUpdate { info })),
            Ok(UpdateCheck::NoUpdateAvailable | UpdateCheck::RemoteIsEmpty) => Ok(None),
            Err(error) => Err(error.to_string()),
        })
    }

    /// Downloads and verifies `update`; `on_progress` gets percentages.
    pub fn download(
        &self,
        update: &AvailableUpdate,
        mut on_progress: impl FnMut(u8) + Send,
    ) -> Result<ReadyUpdate, String> {
        let (sender, receiver) = mpsc::channel::<i16>();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                for percent in receiver {
                    on_progress(percent.clamp(0, 100) as u8);
                }
            });
            // Drops `sender` when it returns, which ends the thread above.
            self.manager.download_updates(&update.info, Some(sender))
        })
        .map_err(|error| error.to_string())?;
        Ok(ReadyUpdate {
            manager: self.manager.clone(),
            asset: update.info.TargetFullRelease.clone(),
        })
    }

    /// An update that was downloaded earlier and not installed yet.
    pub fn downloaded(&self) -> Option<ReadyUpdate> {
        let asset = self.manager.get_update_pending_restart()?;
        Some(ReadyUpdate {
            manager: self.manager.clone(),
            asset,
        })
    }
}

/// A newer version that can be downloaded.
#[derive(Clone)]
pub struct AvailableUpdate {
    info: Box<UpdateInfo>,
}

impl AvailableUpdate {
    pub fn version(&self) -> &str {
        &self.info.TargetFullRelease.Version
    }
}

/// A downloaded update that can be installed.
#[derive(Clone)]
pub struct ReadyUpdate {
    manager: UpdateManager,
    asset: VelopackAsset,
}

impl ReadyUpdate {
    pub fn version(&self) -> &str {
        &self.asset.Version
    }

    /// Starts Velopack's updater, which waits for this process to exit and
    /// installs the update. With `restart` it then starts clipuh again;
    /// without, the new version only runs the next time the user starts it.
    /// The caller must exit right away: the updater gives up after 60
    /// seconds.
    pub fn install_after_exit(&self, restart: bool) -> Result<(), String> {
        self.manager
            .wait_exit_then_apply_updates(&self.asset, false, restart, Vec::<String>::new())
            .map_err(|error| error.to_string())
    }
}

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
    fn only_prerelease_builds_follow_prereleases() {
        assert!(!follows_prereleases("0.2.0"));
        assert!(follows_prereleases("0.2.0-rc.1"));
        assert!(!follows_prereleases("not a version"));
    }

    #[test]
    fn a_hanging_check_times_out() {
        let (_keep, never) = mpsc::channel::<()>();
        let result = with_timeout(Duration::from_millis(20), move || {
            let _ = never.recv();
            Ok(())
        });
        assert!(result.unwrap_err().contains("in time"));
    }

    #[test]
    fn a_check_result_or_panic_is_reported() {
        let wait = Duration::from_secs(10);
        assert_eq!(with_timeout(wait, || Ok(7)), Ok(7));
        assert_eq!(
            with_timeout::<()>(wait, || Err("offline".into())),
            Err("offline".into())
        );
        assert!(with_timeout::<()>(wait, || panic!("expected by this test")).is_err());
    }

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
