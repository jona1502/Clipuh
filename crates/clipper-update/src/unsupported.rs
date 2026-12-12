//! Off Windows nothing installs updates: installations are not made by the
//! Velopack setup, so [`Updater::detect`] finds no updater and the UI never
//! shows update controls.
// TODO(linux): AppImage / package-manager updates are not planned yet.

/// Handles install and uninstall callbacks of the installer. There are none here.
pub fn run_startup_hooks(_after_install: impl FnOnce(), _before_uninstall: impl FnOnce()) {}

/// Updates this installation. Never constructed off Windows.
#[derive(Clone)]
pub struct Updater {
    _never: std::convert::Infallible,
}

impl Updater {
    /// Always `None` off Windows.
    pub fn detect() -> Option<Self> {
        None
    }

    /// A newer version, if there is one.
    pub fn check(&self) -> Result<Option<AvailableUpdate>, String> {
        match self._never {}
    }

    /// Downloads and verifies `update`; `on_progress` gets percentages.
    pub fn download(
        &self,
        _update: &AvailableUpdate,
        _on_progress: impl FnMut(u8) + Send,
    ) -> Result<ReadyUpdate, String> {
        match self._never {}
    }

    /// An update that was downloaded earlier and not installed yet.
    pub fn downloaded(&self) -> Option<ReadyUpdate> {
        match self._never {}
    }
}

/// A newer version that can be downloaded. Never constructed off Windows.
#[derive(Clone)]
pub struct AvailableUpdate {
    _never: std::convert::Infallible,
}

impl AvailableUpdate {
    pub fn version(&self) -> &str {
        match self._never {}
    }
}

/// A downloaded update that can be installed. Never constructed off Windows.
#[derive(Clone)]
pub struct ReadyUpdate {
    _never: std::convert::Infallible,
}

impl ReadyUpdate {
    pub fn version(&self) -> &str {
        match self._never {}
    }

    pub fn install_after_exit(&self, _restart: bool) -> Result<(), String> {
        match self._never {}
    }
}
