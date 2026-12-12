//! Multitrack preview audio output synchronized to the player.
// TODO(linux): GStreamer `appsrc` ! `audioconvert` ! `autoaudiosink` (or
// PipeWire) fed from `crate::audio::MixDecoder`.
#![allow(dead_code)]

use std::path::Path;
use std::time::Duration;

use clipper_editor::AudioTrack;

use crate::model::PlayerEvent;

pub(crate) struct AudioPreview;

impl AudioPreview {
    pub(crate) fn open(
        _path: &Path,
        _events: async_channel::Sender<PlayerEvent>,
    ) -> Result<Self, String> {
        Err(super::NOT_YET_SUPPORTED.into())
    }

    /// True after initialization or an explicit failure.
    pub(crate) fn owns_audio(&self) -> bool {
        false
    }

    /// Called only after the player's own audio is muted.
    pub(crate) fn activate(&self) {}

    pub(crate) fn set_tracks(&self, _tracks: Vec<AudioTrack>) {}

    pub(crate) fn synchronize(&self, _position: Duration, _playing: bool, _reset: bool) {}
}
