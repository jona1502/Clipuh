//! Multitrack preview audio: one `audiomixer` input per audio stream, a
//! per-track gain from the editor's mix (mute, solo, gain, source-time
//! segments), rendered through the default audio sink (PipeWire/Pulse).
//!
//! The mixer lives inside the player's pipeline, so audio follows the same
//! clock as the video and seeks flush both together.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use clipper_editor::{AudioTrack, effective_gain};
use gst::prelude::*;
use gstreamer as gst;

/// Gain for the stream at `position`: the editor's effective gain, silent
/// outside the track's segments.
pub(crate) fn gain_at(tracks: &[AudioTrack], stream_index: u32, position: Duration) -> f64 {
    let Some(track) = tracks.iter().find(|t| t.stream_index == stream_index) else {
        return 0.;
    };
    if !track.contains(position) {
        return 0.;
    }
    f64::from(effective_gain(tracks, stream_index))
}

struct Input {
    stream_index: u32,
    pad: gst::Pad,
    gain: f64,
}

#[derive(Default)]
struct Inner {
    mixer: Option<gst::Element>,
    sink: Option<gst::Element>,
    inputs: Vec<Input>,
}

#[derive(Default)]
pub(crate) struct AudioOutput {
    inner: Mutex<Inner>,
}

impl AudioOutput {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn has_audio(&self) -> bool {
        !self.lock().inputs.is_empty()
    }

    /// True when `element` is the audio sink or lives inside it.
    pub(crate) fn is_sink(&self, element: &gst::Object) -> bool {
        self.lock().sink.as_ref().is_some_and(|sink| {
            sink.upcast_ref::<gst::Object>() == element || element.has_as_ancestor(sink)
        })
    }

    /// Routes a decoded audio pad into the mixer (created on first use).
    pub(crate) fn attach(
        &self,
        pipeline: &gst::Pipeline,
        src: &gst::Pad,
        stream_index: u32,
    ) -> Result<(), String> {
        let mut inner = self.lock();
        if inner.mixer.is_none() {
            let make = |factory: &str| {
                gst::ElementFactory::make(factory)
                    .build()
                    .map_err(|e| format!("GStreamer element {factory} is missing: {e}"))
            };
            let mixer = make("audiomixer")?;
            let convert = make("audioconvert")?;
            let resample = make("audioresample")?;
            let caps = gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::builder("audio/x-raw")
                        .field("rate", 48_000i32)
                        .field("channels", 2i32)
                        .build(),
                )
                .build()
                .map_err(|e| e.to_string())?;
            let sink = default_sink();
            pipeline
                .add_many([&mixer, &convert, &resample, &caps, &sink])
                .map_err(|e| e.to_string())?;
            gst::Element::link_many([&mixer, &convert, &resample, &caps, &sink])
                .map_err(|e| e.to_string())?;
            for element in [&sink, &caps, &resample, &convert, &mixer] {
                element
                    .sync_state_with_parent()
                    .map_err(|e| e.to_string())?;
            }
            inner.mixer = Some(mixer);
            inner.sink = Some(sink);
        }
        let mixer = inner.mixer.clone().expect("mixer was just created");
        let convert = gst::ElementFactory::make("audioconvert")
            .build()
            .map_err(|e| e.to_string())?;
        let resample = gst::ElementFactory::make("audioresample")
            .build()
            .map_err(|e| e.to_string())?;
        pipeline
            .add_many([&convert, &resample])
            .map_err(|e| e.to_string())?;
        gst::Element::link_many([&convert, &resample]).map_err(|e| e.to_string())?;
        let pad = mixer
            .request_pad_simple("sink_%u")
            .ok_or("The audio mixer has no free input.")?;
        resample
            .static_pad("src")
            .ok_or("audioresample without a src pad")?
            .link(&pad)
            .map_err(|e| e.to_string())?;
        src.link(
            &convert
                .static_pad("sink")
                .ok_or("audioconvert without a sink pad")?,
        )
        .map_err(|e| e.to_string())?;
        for element in [&resample, &convert] {
            element
                .sync_state_with_parent()
                .map_err(|e| e.to_string())?;
        }
        // Until the editor supplies a mix, only the first stream is audible,
        // like the default audio of a plain player.
        let gain = if inner.inputs.is_empty() { 1. } else { 0. };
        pad.set_property("volume", gain);
        inner.inputs.push(Input {
            stream_index,
            pad,
            gain,
        });
        Ok(())
    }

    /// Applies the mix at `position`. `tracks == None` keeps the default
    /// (first stream audible). Only changed gains touch the pipeline.
    pub(crate) fn apply(&self, tracks: Option<&[AudioTrack]>, position: Duration) {
        let mut inner = self.lock();
        for (n, input) in inner.inputs.iter_mut().enumerate() {
            let gain = match tracks {
                Some(tracks) => gain_at(tracks, input.stream_index, position),
                None => f64::from(u8::from(n == 0)),
            };
            if (gain - input.gain).abs() > f64::EPSILON {
                input.pad.set_property("volume", gain);
                input.gain = gain;
            }
        }
    }
}

/// The user's default audio output, or a clock-only `fakesink` when no
/// output exists, so video still plays.
fn default_sink() -> gst::Element {
    if let Ok(sink) = gst::ElementFactory::make("autoaudiosink").build()
        && sink.set_state(gst::State::Ready).is_ok()
    {
        // Keep it READY; the pipeline raises the state with its siblings.
        return sink;
    }
    gst::ElementFactory::make("fakesink")
        .property("sync", true)
        .build()
        .expect("fakesink is part of gstreamer core")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(index: u32) -> AudioTrack {
        AudioTrack::new(index, "t".into(), 2, 48_000, Duration::from_secs(4))
    }

    #[test]
    fn gain_follows_mute_solo_gain_and_segments() {
        let mut tracks = vec![track(1), track(2)];
        let at = Duration::from_secs(1);
        assert_eq!(gain_at(&tracks, 1, at), 1.);
        assert_eq!(gain_at(&tracks, 9, at), 0.);
        tracks[0].gain_percent = 50;
        assert_eq!(gain_at(&tracks, 1, at), 0.5);
        tracks[1].solo = true;
        assert_eq!(gain_at(&tracks, 1, at), 0.);
        assert_eq!(gain_at(&tracks, 2, at), 1.);
        tracks[1].muted = true;
        assert_eq!(gain_at(&tracks, 2, at), 0.);
        assert_eq!(gain_at(&tracks, 1, at), 0.5);
        tracks[0].segments[0].end = Duration::from_millis(500);
        assert_eq!(gain_at(&tracks, 1, at), 0.);
    }
}
