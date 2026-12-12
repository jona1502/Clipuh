//! Application discovery: programs that currently play audio.

use super::feed::{FeedOptions, snapshot};
use super::graph::NodeState;
use super::procs::executable_of_pid;
use crate::types::AudioError;

/// A program with an audio output stream on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioApplication {
    /// What a `ProcessTarget::Executable` for this program is called: the
    /// `application.process.binary` PipeWire reports (else the name).
    pub executable: String,
    /// `application.name`.
    pub name: String,
    /// At least one of its streams is running (not idle or corked).
    pub playing: bool,
    /// Process id of one of its streams (Linux only).
    pub pid: Option<u32>,
    /// Icon name from `application.icon-name` (Linux only).
    pub icon: Option<String>,
}

/// Executable file name of the program owning a window. Linux windows have no
/// process id the audio engine could resolve (Wayland hides it, X11 ids are
/// not pids), so this is always `None`; a capture backend that knows the pid
/// of the window it captures resolves it with [`executable_of_pid`].
pub fn executable_of_window(_window: u64) -> Option<String> {
    None
}

/// Programs with an output stream, one per executable, sorted by name.
/// Blocking; call off the UI thread.
pub fn list_audio_applications() -> Result<Vec<AudioApplication>, AudioError> {
    let graph = snapshot(FeedOptions { stream_state: true })?;
    let own = std::process::id();
    let mut apps: Vec<AudioApplication> = Vec::new();
    for node in graph.output_streams() {
        let identity = graph.identity(node);
        if identity.pid == Some(own) {
            continue;
        }
        let executable = identity
            .binary
            .clone()
            .or_else(|| identity.pid.and_then(executable_of_pid))
            .unwrap_or_else(|| identity.name.clone());
        let playing = node.state == NodeState::Running;
        if let Some(existing) = apps
            .iter_mut()
            .find(|a| a.executable.eq_ignore_ascii_case(&executable))
        {
            existing.playing |= playing;
            existing.pid = existing.pid.or(identity.pid);
            existing.icon = existing.icon.take().or(identity.icon);
            continue;
        }
        apps.push(AudioApplication {
            executable,
            name: identity.name,
            playing,
            pid: identity.pid,
            icon: identity.icon,
        });
    }
    apps.sort_by_key(|a| a.name.to_lowercase());
    Ok(apps)
}
