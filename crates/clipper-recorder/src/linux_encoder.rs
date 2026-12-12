//! The Linux session encoder: hardware H.264 video (VA-API through GStreamer)
//! plus one software AAC-LC encoder per audio track, behind the one API the
//! recorder session needs. The counterpart of the Windows `PacketEncoder`
//! with its audio stages.
//!
//! Output is [`EncodedPacket`]s on the session timeline (100 ns ticks) in the
//! shape `clipper-replay` defines: track 0 is the H.264 video (AVCC), tracks
//! `1..` are raw AAC-LC access units. Both layers are bounded and never block
//! the worker thread.

use clipper_encoder::backends::gstreamer_aac::{AacEncoder, AacError};
use clipper_encoder::backends::gstreamer_vaapi::{
    EncoderConfig, EncoderError, PacketEncoder, SkipStats, SubmitOutcome,
};
use clipper_replay::{EncodedPacket, StreamLayout, TrackInfo};
use gstreamer as gst;

use crate::logic::{Failure, FailureKind};
use crate::recording_audio::AudioSink;

/// What the user is told when the machine has no VA-API H.264 encoder.
const NO_ENCODER_HINT: &str = "no hardware H.264 encoder is available (a VA-API driver such as mesa or intel-media-driver is needed)";

/// Encoder errors as session failures: unsupported hardware or settings are
/// `Configuration` (retrying cannot help), pipeline errors `EncoderFailure`.
pub(crate) fn encoder_failure(error: &EncoderError) -> Failure {
    match error {
        EncoderError::NoHardwareEncoder => {
            Failure::new(FailureKind::Configuration, NO_ENCODER_HINT)
        }
        EncoderError::UnsupportedFormat(_) => {
            Failure::new(FailureKind::Configuration, error.to_string())
        }
        EncoderError::Gstreamer(detail) => Failure::new(FailureKind::EncoderFailure, detail),
    }
}

fn aac_failure(error: &AacError) -> Failure {
    let kind = match error {
        AacError::NoEncoder => FailureKind::Configuration,
        AacError::Gstreamer(_) | AacError::Invalid(_) => FailureKind::Other,
    };
    Failure::new(kind, error.to_string())
}

pub(crate) struct LinuxEncoder {
    video: Option<PacketEncoder>,
    aac: Option<AacEncoder>,
    layout: StreamLayout,
    name: String,
}

impl LinuxEncoder {
    /// Opens the hardware encoder and one AAC stage per label (none for a
    /// video-only recording). The layout is complete from here on.
    pub fn create(config: &EncoderConfig, labels: &[String]) -> Result<Self, Failure> {
        let video = PacketEncoder::create(config).map_err(|error| encoder_failure(&error))?;
        let aac = if labels.is_empty() {
            None
        } else {
            Some(AacEncoder::create(labels.len()).map_err(|error| aac_failure(&error))?)
        };
        let mut layout = video.layout().ok_or_else(|| {
            Failure::new(FailureKind::EncoderFailure, "the encoder has no layout")
        })?;
        if let Some(aac) = &aac {
            for label in labels {
                layout.tracks.push(TrackInfo {
                    codec: aac.codec(),
                    label: label.clone(),
                });
            }
        }
        Ok(Self {
            name: video.name().to_owned(),
            video: Some(video),
            aac,
            layout,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn layout(&self) -> &StreamLayout {
        &self.layout
    }

    fn video(&mut self) -> Result<&mut PacketEncoder, Failure> {
        self.video
            .as_mut()
            .ok_or_else(|| Failure::new(FailureKind::Other, "the encoder was finished"))
    }

    pub fn submit(
        &mut self,
        sample: &gst::Sample,
        time: i64,
        duration: i64,
    ) -> Result<SubmitOutcome, Failure> {
        self.video()?
            .submit(sample, time, duration)
            .map_err(|error| encoder_failure(&error))
    }

    pub fn stage(&mut self, sample: &gst::Sample) -> Result<(), Failure> {
        self.video()?.stage(sample);
        Ok(())
    }

    pub fn has_frame(&self) -> bool {
        self.video.as_ref().is_some_and(PacketEncoder::has_frame)
    }

    pub fn submit_repeat(&mut self, time: i64, duration: i64) -> Result<SubmitOutcome, Failure> {
        self.video()?
            .submit_repeat(time, duration)
            .map_err(|error| encoder_failure(&error))
    }

    pub fn request_keyframe(&mut self) {
        if let Some(video) = &mut self.video {
            video.request_keyframe();
        }
    }

    pub fn skip_stats(&self) -> SkipStats {
        self.video
            .as_ref()
            .map(PacketEncoder::skip_stats)
            .unwrap_or_default()
    }

    pub fn skip_unavailable_reason(&self) -> Option<&'static str> {
        self.video
            .as_ref()
            .and_then(PacketEncoder::skip_unavailable_reason)
    }

    /// Appends the packets available now (video and audio).
    pub fn poll(&mut self, out: &mut Vec<EncodedPacket>) -> Result<(), Failure> {
        self.video()?
            .poll(out)
            .map_err(|error| encoder_failure(&error))?;
        if let Some(aac) = &mut self.aac {
            aac.poll(out).map_err(|error| aac_failure(&error))?;
        }
        Ok(())
    }

    /// Drains both encoders into `out`; afterwards only `layout` and `name`
    /// are meaningful.
    pub fn finish(&mut self, out: &mut Vec<EncodedPacket>) -> Result<(), Failure> {
        if let Some(video) = self.video.take() {
            video.finish(out).map_err(|error| encoder_failure(&error))?;
        }
        if let Some(aac) = self.aac.take() {
            aac.finish(out).map_err(|error| aac_failure(&error))?;
        }
        Ok(())
    }
}

impl AudioSink for LinuxEncoder {
    fn submit_audio(&mut self, track: usize, samples: &[f32], time: i64) -> Result<(), String> {
        self.aac
            .as_mut()
            .ok_or_else(|| "the recording has no audio track".to_owned())?
            .submit(track, samples, time)
            .map_err(|error| error.to_string())
    }
}
