//! Linux AAC-LC audio encoder over GStreamer: the counterpart of the Microsoft
//! AAC MFT stages of the Windows packet encoder.
//!
//! One independent branch per track
//!
//! ```text
//! appsrc (F32LE stereo 48 kHz) -> audioconvert -> <aac encoder>
//!   -> capsfilter (audio/mpeg raw) -> appsink
//! ```
//!
//! inside one pipeline. Only the encoder element is chosen at run time: the
//! first of `avenc_aac` (gst-libav), `fdkaacenc`, `voaacenc` and `faac` that
//! exists (software AAC is fine, the hardware requirement is for video only).
//!
//! Packets are raw AAC-LC access units (no ADTS) of 1024 samples on the
//! session timeline (100 ns ticks): the timestamp of the `n`-th unit is
//! derived from the first input time (exact, no accumulated rounding), and
//! the encoder's own output time is only followed while it stays within one
//! access unit of that, like the Windows stage. Timestamps are strictly
//! increasing per track.
//!
//! Nothing here blocks: input is queued with a bounded backlog
//! ([`MAX_BACKLOG_BYTES`]), output is collected by [`AacEncoder::poll`] (and
//! after every submit) from a bounded appsink.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clipper_core::recording::AAC_TRACK_BITRATE_BPS;
use clipper_replay::{CodecConfig, EncodedPacket, TICKS_PER_SECOND};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// Output sample rate and channel count (the mixer's format).
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
/// Samples per channel in one AAC access unit.
pub const AAC_FRAME_SAMPLES: i64 = 1024;
/// Duration of one access unit in ticks (1024 / 48000 s, rounded down).
pub const AAC_FRAME_TICKS: i64 = AAC_FRAME_SAMPLES * TICKS_PER_SECOND / SAMPLE_RATE as i64;
/// AudioSpecificConfig of AAC-LC, 48 kHz, stereo.
pub const AUDIO_SPECIFIC_CONFIG: [u8; 2] = [0x11, 0x90];

/// Encoder elements in order of preference.
const ENCODERS: [&str; 4] = ["avenc_aac", "fdkaacenc", "voaacenc", "faac"];
/// Input queued in one appsrc before `submit` reports an error (about 10 s).
const MAX_BACKLOG_BYTES: u64 = 4 << 20;
/// Output access units one appsink holds before it back-pressures.
const SINK_BUFFERS: u32 = 256;
/// Largest packet `submit` accepts, in f32 samples (same as the Windows one).
const MAX_PACKET_SAMPLES: usize = 96_000;
/// Bounded wait for the encoders to drain in `finish`.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum AacError {
    /// None of the known AAC encoder elements is installed.
    NoEncoder,
    /// GStreamer failed (pipeline error, state change, flow error).
    Gstreamer(String),
    /// A caller bug: a malformed packet or an unknown track.
    Invalid(String),
}

impl std::fmt::Display for AacError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEncoder => f.write_str(
                "no AAC audio encoder is installed (install gst-libav or gst-plugins-bad)",
            ),
            Self::Gstreamer(detail) => write!(f, "audio encoder failed: {detail}"),
            Self::Invalid(detail) => write!(f, "invalid audio data: {detail}"),
        }
    }
}

impl std::error::Error for AacError {}

fn gst_error(error: impl std::fmt::Display) -> AacError {
    AacError::Gstreamer(error.to_string())
}

/// Name of the first installed AAC encoder element.
pub fn encoder_factory() -> Option<&'static str> {
    gst::init().ok()?;
    ENCODERS
        .into_iter()
        .find(|name| gst::ElementFactory::find(name).is_some())
}

/// Presentation time of the `produced`-th access unit given the time of the
/// first input sample (exact, no per-unit rounding drift).
pub fn expected_time(first_time: i64, produced: i64) -> i64 {
    first_time
        + (i128::from(produced) * i128::from(AAC_FRAME_SAMPLES) * i128::from(TICKS_PER_SECOND)
            / i128::from(SAMPLE_RATE)) as i64
}

/// The encoder's output time unless it is missing or more than one access
/// unit away from `expected`; the flag says that the output was overruled.
pub fn presentation_time(output: Option<i64>, expected: i64) -> (i64, bool) {
    match output {
        Some(time) if (time - expected).abs() <= AAC_FRAME_TICKS => (time, false),
        Some(_) => (expected, true),
        None => (expected, false),
    }
}

fn ticks_to_ns(ticks: i64) -> Result<u64, AacError> {
    u64::try_from(ticks)
        .ok()
        .and_then(|ticks| ticks.checked_mul(100))
        .ok_or_else(|| AacError::Invalid("a negative audio time".into()))
}

struct Track {
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    /// Session time of the first input sample.
    first_time: Option<i64>,
    produced: i64,
    last_pts: Option<i64>,
    corrections: u64,
}

impl Track {
    /// Converts what the appsink holds into packets of track `index + 1`.
    fn collect(&mut self, index: usize, ready: &mut VecDeque<EncodedPacket>) {
        while let Some(sample) = self.sink.try_pull_sample(gst::ClockTime::ZERO) {
            self.convert(index, &sample, ready);
        }
    }

    fn convert(&mut self, index: usize, sample: &gst::Sample, out: &mut VecDeque<EncodedPacket>) {
        let Some(buffer) = sample.buffer() else {
            return;
        };
        let Ok(map) = buffer.map_readable() else {
            return;
        };
        if map.is_empty() {
            return;
        }
        let output = buffer.pts().map(|pts| (pts.nseconds() / 100) as i64);
        let expected = expected_time(self.first_time.unwrap_or(0), self.produced);
        let (mut pts, corrected) = presentation_time(output, expected);
        self.corrections += u64::from(corrected);
        if let Some(last) = self.last_pts
            && pts <= last
        {
            pts = last + 1;
        }
        self.last_pts = Some(pts);
        self.produced += 1;
        out.push_back(EncodedPacket {
            track: (index + 1) as u8,
            pts,
            dts: pts,
            duration: AAC_FRAME_TICKS,
            keyframe: true,
            data: Arc::from(map.as_slice()),
        });
    }
}

/// AAC-LC encoder for `n` stereo 48 kHz tracks (tracks `1..=n` of a replay
/// layout).
pub struct AacEncoder {
    pipeline: gst::Pipeline,
    bus: gst::Bus,
    tracks: Vec<Track>,
    ready: VecDeque<EncodedPacket>,
    factory: &'static str,
    finished: bool,
}

impl AacEncoder {
    /// `tracks` branches (at least one) at [`AAC_TRACK_BITRATE_BPS`] each.
    pub fn create(tracks: usize) -> Result<Self, AacError> {
        gst::init().map_err(gst_error)?;
        if tracks == 0 {
            return Err(AacError::Invalid("no audio tracks".into()));
        }
        let factory = encoder_factory().ok_or(AacError::NoEncoder)?;
        let pipeline = gst::Pipeline::new();
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", SAMPLE_RATE as i32)
            .field("channels", i32::from(CHANNELS))
            .field("channel-mask", gst::Bitmask::new(0x3))
            .build();
        let raw_aac = gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("stream-format", "raw")
            .build();
        let mut branches = Vec::with_capacity(tracks);
        for _ in 0..tracks {
            let src = gst_app::AppSrc::builder()
                .caps(&caps)
                .format(gst::Format::Time)
                .is_live(false)
                .do_timestamp(false)
                .block(false)
                .max_bytes(MAX_BACKLOG_BYTES)
                .build();
            let convert = gst::ElementFactory::make("audioconvert")
                .build()
                .map_err(gst_error)?;
            let encoder = gst::ElementFactory::make(factory)
                .build()
                .map_err(gst_error)?;
            encoder.set_property_from_str("bitrate", &AAC_TRACK_BITRATE_BPS.to_string());
            let filter = gst::ElementFactory::make("capsfilter")
                .property("caps", &raw_aac)
                .build()
                .map_err(gst_error)?;
            let sink = gst_app::AppSink::builder()
                .sync(false)
                .max_buffers(SINK_BUFFERS)
                .build();
            let elements: [&gst::Element; 5] = [
                src.upcast_ref(),
                &convert,
                &encoder,
                &filter,
                sink.upcast_ref(),
            ];
            pipeline.add_many(elements).map_err(gst_error)?;
            gst::Element::link_many(elements).map_err(gst_error)?;
            branches.push(Track {
                src,
                sink,
                first_time: None,
                produced: 0,
                last_pts: None,
                corrections: 0,
            });
        }
        let bus = pipeline
            .bus()
            .ok_or_else(|| gst_error("pipeline has no bus"))?;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|error| gst_error(format!("cannot start the audio encoder: {error}")))?;
        Ok(Self {
            pipeline,
            bus,
            tracks: branches,
            ready: VecDeque::new(),
            factory,
            finished: false,
        })
    }

    /// The encoder element in use, e.g. `avenc_aac`.
    pub fn name(&self) -> &str {
        self.factory
    }

    pub fn tracks(&self) -> usize {
        self.tracks.len()
    }

    /// The codec description of every track, for the stream layout.
    pub fn codec(&self) -> CodecConfig {
        CodecConfig::Aac {
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS,
            audio_specific_config: AUDIO_SPECIFIC_CONFIG.to_vec(),
        }
    }

    /// Output times the encoder disagreed with the input-derived time on.
    pub fn corrections(&self) -> u64 {
        self.tracks.iter().map(|track| track.corrections).sum()
    }

    /// Queues aligned interleaved stereo f32 samples at 48 kHz for `track`
    /// (0-based, the layout's track `track + 1`); `time` is on the session
    /// timeline. Never blocks.
    pub fn submit(&mut self, track: usize, samples: &[f32], time: i64) -> Result<(), AacError> {
        if self.finished {
            return Err(AacError::Invalid("the encoder was finished".into()));
        }
        if samples.is_empty()
            || !samples.len().is_multiple_of(usize::from(CHANNELS))
            || samples.len() > MAX_PACKET_SAMPLES
        {
            return Err(AacError::Invalid("invalid audio packet".into()));
        }
        let pts = ticks_to_ns(time)?;
        self.check_error()?;
        let stage = self
            .tracks
            .get_mut(track)
            .ok_or_else(|| AacError::Invalid("unknown audio stream".into()))?;
        if stage.src.current_level_bytes() > MAX_BACKLOG_BYTES * 2 {
            return Err(gst_error("the audio encoder is not keeping up"));
        }
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for sample in samples {
            let clean = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            bytes.extend_from_slice(&clean.to_le_bytes());
        }
        let frames = (samples.len() / usize::from(CHANNELS)) as u64;
        let mut buffer = gst::Buffer::from_mut_slice(bytes);
        {
            let buffer = buffer.get_mut().ok_or_else(|| gst_error("shared buffer"))?;
            buffer.set_pts(gst::ClockTime::from_nseconds(pts));
            buffer.set_duration(gst::ClockTime::from_nseconds(
                frames * 1_000_000_000 / u64::from(SAMPLE_RATE),
            ));
        }
        stage.first_time.get_or_insert(time);
        stage
            .src
            .push_buffer(buffer)
            .map_err(|flow| gst_error(format!("cannot queue audio: {flow:?}")))?;
        self.collect();
        Ok(())
    }

    fn collect(&mut self) {
        for (index, track) in self.tracks.iter_mut().enumerate() {
            track.collect(index, &mut self.ready);
        }
    }

    fn check_error(&self) -> Result<(), AacError> {
        let Some(message) = self.bus.pop_filtered(&[gst::MessageType::Error]) else {
            return Ok(());
        };
        let gst::MessageView::Error(error) = message.view() else {
            return Ok(());
        };
        Err(gst_error(format!(
            "{}{}",
            error.error(),
            error
                .debug()
                .map(|debug| format!(" ({debug})"))
                .unwrap_or_default()
        )))
    }

    /// Non-blocking: appends every packet available now to `out` (all
    /// tracks, in the order they were produced).
    pub fn poll(&mut self, out: &mut Vec<EncodedPacket>) -> Result<(), AacError> {
        self.check_error()?;
        self.collect();
        out.extend(self.ready.drain(..));
        Ok(())
    }

    /// Drains every track (wait bounded by 2 s) and appends the remaining
    /// packets to `out`.
    pub fn finish(mut self, out: &mut Vec<EncodedPacket>) -> Result<(), AacError> {
        self.finished = true;
        for track in &self.tracks {
            let _ = track.src.end_of_stream();
        }
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        for index in 0..self.tracks.len() {
            while Instant::now() < deadline {
                let track = &mut self.tracks[index];
                match track.sink.try_pull_sample(gst::ClockTime::from_mseconds(5)) {
                    Some(sample) => track.convert(index, &sample, &mut self.ready),
                    None if track.sink.is_eos() => break,
                    None => {}
                }
            }
        }
        out.extend(self.ready.drain(..));
        Ok(())
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_unit_times_are_exact_and_follow_the_input() {
        assert_eq!(AAC_FRAME_TICKS, 213_333);
        assert_eq!(expected_time(1000, 0), 1000);
        // 46_875 units of 1024 samples are exactly 1000 s.
        assert_eq!(expected_time(0, 46_875), 1000 * TICKS_PER_SECOND);
        let near = expected_time(5, 100) + 7;
        assert_eq!(
            presentation_time(Some(near), expected_time(5, 100)),
            (near, false)
        );
        let far = expected_time(5, 100) + AAC_FRAME_TICKS + 1;
        assert_eq!(
            presentation_time(Some(far), expected_time(5, 100)),
            (expected_time(5, 100), true)
        );
        assert_eq!(
            presentation_time(None, expected_time(5, 100)),
            (expected_time(5, 100), false)
        );
    }

    #[test]
    fn invalid_input_is_rejected() {
        let Some(_) = encoder_factory() else { return };
        let mut encoder = AacEncoder::create(1).unwrap();
        assert!(encoder.submit(0, &[], 0).is_err());
        assert!(encoder.submit(0, &[0.0; 3], 0).is_err());
        assert!(encoder.submit(1, &[0.0; 4], 0).is_err());
        assert!(encoder.submit(0, &[0.0; 4], -1).is_err());
    }

    /// Two seconds of a quiet noise-like signal on two tracks come out as
    /// raw access units with regular times starting at the input time.
    #[test]
    fn encodes_regular_access_units() {
        let Some(factory) = encoder_factory() else {
            eprintln!("no AAC encoder installed; skipped");
            return;
        };
        let mut encoder = AacEncoder::create(2).unwrap();
        assert_eq!(encoder.name(), factory);
        let start = 123_456_789_i64;
        let chunk = 960usize; // 20 ms
        let mut packets = Vec::new();
        for step in 0..100i64 {
            let samples: Vec<f32> = (0..chunk * 2)
                .map(|i| ((i as i64 * 7919 + step * 31) % 2001 - 1000) as f32 * 1e-5)
                .collect();
            let time = start + step * (chunk as i64) * TICKS_PER_SECOND / 48_000;
            for track in 0..2 {
                encoder.submit(track, &samples, time).unwrap();
            }
            encoder.poll(&mut packets).unwrap();
        }
        encoder.finish(&mut packets).unwrap();
        for track in 1..=2u8 {
            let times: Vec<i64> = packets
                .iter()
                .filter(|p| p.track == track)
                .map(|p| p.pts)
                .collect();
            assert!(times.len() >= 90, "track {track}: {} packets", times.len());
            assert!((times[0] - start).abs() <= AAC_FRAME_TICKS, "{}", times[0]);
            assert!(times.windows(2).all(|w| w[1] > w[0]));
            for pair in times.windows(2) {
                assert!(
                    (pair[1] - pair[0] - AAC_FRAME_TICKS).abs() <= 2,
                    "irregular step {}",
                    pair[1] - pair[0]
                );
            }
        }
        assert!(
            packets
                .iter()
                .all(|p| !p.data.is_empty() && p.data[0] & 0xf0 != 0xf0)
        );
    }
}
