//! Clip playback for the editor: decoded preview frames, position and audio.
// TODO(linux): GStreamer pipeline (`playbin3` or filesrc ! decodebin ! appsink
// BGRA) with VA-API decoding; multitrack audio through `audio_preview`.

use std::path::Path;
use std::time::Duration;

use clipper_editor::AudioTrack;

pub use crate::model::{PlayerEvent, PlayerFrame};

pub struct Player {
    _events: async_channel::Sender<PlayerEvent>,
}

impl Player {
    /// Spawns the player and starts loading `path` (paused). Failures arrive
    /// as `PlayerEvent::Error`.
    pub fn open(_path: &Path, _max_width: u32) -> (Player, async_channel::Receiver<PlayerEvent>) {
        let (events, receiver) = async_channel::bounded(16);
        let _ = events.try_send(PlayerEvent::Error(super::NOT_YET_SUPPORTED.into()));
        (Player { _events: events }, receiver)
    }

    pub fn play(&self) {}

    /// Replaces the source-domain audio mix.
    pub fn set_audio_tracks(&self, _tracks: Vec<AudioTrack>) {}

    pub fn pause(&self) {}

    /// Clamped to [0, duration]; a frame for the target is delivered even while paused.
    pub fn seek(&self, _position: Duration) {}
}
