//! Why a global hotkey could not be registered (shared by every backend).

use std::fmt;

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
