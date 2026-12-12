//! System-wide hotkey.
// TODO(linux): org.freedesktop.portal.GlobalShortcuts through `ashpd`.

use clipper_core::hotkey::Hotkey;

pub use crate::hotkey_error::RegisterError;

/// Owner of the hotkey service; dropping it releases the hotkey.
pub struct GlobalHotkey {
    handle: HotkeyHandle,
}

/// Cheap, `Send` handle for changing the hotkey.
#[derive(Clone, Debug)]
pub struct HotkeyHandle;

impl GlobalHotkey {
    /// `on_press` runs on the hotkey thread for each press and must not block.
    pub fn spawn(_on_press: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        Ok(Self {
            handle: HotkeyHandle,
        })
    }

    pub fn handle(&self) -> HotkeyHandle {
        self.handle.clone()
    }
}

impl Drop for GlobalHotkey {
    fn drop(&mut self) {
        // The real backend releases the shortcut here (shared code drops it
        // explicitly at shutdown).
    }
}

impl HotkeyHandle {
    /// Replaces the registered hotkey (None unregisters). The new one is
    /// registered before the old is released, so failure keeps the old one.
    /// Stub: unregistering succeeds, registering fails.
    pub fn set(
        &self,
        hotkey: Option<Hotkey>,
    ) -> async_channel::Receiver<Result<(), RegisterError>> {
        let (reply, rx) = async_channel::bounded(1);
        let _ = reply.try_send(match hotkey {
            None => Ok(()),
            Some(_) => Err(RegisterError::Failed(format!(
                "Global shortcuts are {}.",
                super::NOT_YET_SUPPORTED
            ))),
        });
        rx
    }
}
