//! Exact, non-destructive segment export for Linux: decode, cut at any frame,
//! re-encode H.264 on the GPU and AAC on the CPU.
//!
//! Same public API and semantics as the Windows module (Media Foundation
//! source reader and sink writer): the selected ranges are cut at frame
//! boundaries (the frames crossing a cut get clipped durations, so the file is
//! exactly as long as the selection), concatenated in the given order and
//! written as one MP4 whose streams share one time origin.
//!
//! Pipeline, all stages bounded and polled from the export worker:
//!
//! ```text
//! video: clip packets (clipper-media's MP4 reader, from the keyframe before
//!        the cut) -> appsrc -> h264parse -> vah264dec -> vapostproc (BGRx)
//!        -> appsink -> PacketEncoder (vapostproc + vah264enc, the recorder's
//!        encoder and tuning) -> H.264 packets
//! audio: the editor's audio decoders (`Decoder` per track, or the shared
//!        `MixDecoder`) -> cut to sample boundaries -> appsrc -> audioconvert
//!        -> AAC encoder -> raw AAC packets
//! both:  replay muxer (`clipper_replay::mp4`), written to a hidden partial
//!        file that is published without ever replacing an existing file.
//! ```
//!
//! Video is always re-encoded (never stream-copied, so a cut may fall on any
//! frame); the encoder is hardware only and without one the export fails with
//! the encoder's "no hardware H.264 encoder is available". The AAC encoder is
//! software (`fdkaacenc`, else `avenc_aac`, else `faac`).
//!
//! Timing rules: every video frame that overlaps a range is kept; its time is
//! its presentation time minus the range start (the first frame of a range
//! starts exactly at the range's start of the output, the last one ends
//! exactly at its end). PCM is cut at sample boundaries (rounded to the
//! nearest 48 kHz frame, cumulatively so segments never drift) and AAC encoder
//! delay is removed with an edit list, so audio and video stay in sync.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use clipper_core::recording::QualityProfile;
use clipper_encoder::backends::gstreamer_vaapi::{
    EncoderConfig, EncoderError, PacketEncoder, SubmitOutcome,
};
use clipper_replay::plan::TrackPlan;
use clipper_replay::{CodecConfig, EncodedPacket, TICKS_PER_SECOND, Ticks, TrackInfo};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::audio::{Decoder, MixDecoder};
use super::trim::{self, Source, duration_of, media_error, mp4, ticks};
use crate::model::{PcmChunk, SAMPLE_RATE, TrimError, TrimOutcome};

static NEXT_EXPORT: AtomicU64 = AtomicU64::new(0);

/// Shortest range the editor may export (same as the Windows backend).
const MIN_LEN: Duration = Duration::from_millis(100);
/// A clipped first or last frame shorter than this is dropped (its neighbour
/// takes over the span): sub-millisecond samples are not representable in the
/// MP4 timescale.
const MIN_SLIVER: Ticks = TICKS_PER_SECOND / 1000;
/// Encoded bytes allowed to wait in front of the video decoder.
const FEED_BYTES: u64 = 4 << 20;
/// Longest wait without any progress from a pipeline.
const STALL: Duration = Duration::from_secs(30);
const POLL: gst::ClockTime = gst::ClockTime::from_mseconds(5);
const AAC_FRAME: u64 = 1024;
const AAC_BITRATE: u32 = 192_000;
/// Share of the progress bar the video takes when audio is exported too.
const VIDEO_SHARE: f32 = 0.8;

/// Exports the ordered source ranges into a new H.264/AAC MP4. Blocking: run
/// on an export worker.
///
/// Every frame is decoded and re-encoded on the GPU (compressed stream copy
/// cannot cut between keyframes); every audio track is decoded and re-encoded
/// to AAC. The result keeps the source's frame size, one video stream and all
/// audio tracks with their names, and is exactly as long as the selection.
pub fn export(
    source: &Path,
    destination: &Path,
    ranges: &[(Duration, Duration)],
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<TrimOutcome, TrimError> {
    export_inner(source, destination, ranges, None, progress, cancel)
}

/// Exports the video selection with the editor's shared source-time audio mix.
/// Sources with audio produce one stereo 48 kHz AAC track, including silence
/// when every source track is muted. Video-only sources remain video-only.
pub fn export_audio(
    source: &Path,
    destination: &Path,
    ranges: &[(Duration, Duration)],
    tracks: &[clipper_editor::AudioTrack],
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<TrimOutcome, TrimError> {
    export_inner(source, destination, ranges, Some(tracks), progress, cancel)
}

fn export_inner(
    source: &Path,
    destination: &Path,
    ranges: &[(Duration, Duration)],
    audio_tracks: Option<&[clipper_editor::AudioTrack]>,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<TrimOutcome, TrimError> {
    if !source.is_file() {
        return Err(TrimError::SourceMissing);
    }
    let info = trim::probe(source)?;
    // Container and players may disagree on the duration by a few ms, so an
    // out-point at "the end" is clamped instead of rejected.
    let ranges: Vec<(Duration, Duration)> = ranges
        .iter()
        .map(|&(start, end)| (start, end.min(info.duration)))
        .collect();
    if ranges.is_empty()
        || ranges
            .iter()
            .any(|&(start, end)| start >= end || end - start < MIN_LEN)
    {
        return Err(TrimError::InvalidRange);
    }
    let total = ranges
        .iter()
        .try_fold(Duration::ZERO, |sum, &(start, end)| {
            sum.checked_add(end - start).ok_or(TrimError::InvalidRange)
        })?;
    if destination.exists() || trim::same_file(source, destination) {
        return Err(TrimError::DestinationExists);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(TrimError::Cancelled);
    }
    if destination
        .extension()
        .is_none_or(|ext| !ext.eq_ignore_ascii_case("mp4"))
    {
        return Err(media_error("exact export supports MP4 output only"));
    }
    let parent = match destination.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    // Reserve our own file; never touch another export's temporary file.
    let partial = loop {
        let id = NEXT_EXPORT.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".clipuh-export-{}-{id}.mp4", std::process::id()));
        if candidate == destination {
            continue;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => break candidate,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    let expected_audio = if audio_tracks.is_some() && info.audio_tracks > 0 {
        1
    } else {
        info.audio_tracks
    };
    let result = encode(
        source,
        &partial,
        &ranges,
        audio_tracks,
        &mut Progress::new(progress),
        cancel,
    )
    .and_then(|()| {
        let output = trim::probe(&partial)?;
        if output.width != info.width
            || output.height != info.height
            || output.audio_tracks != expected_audio
            || output.duration.abs_diff(total) > Duration::from_millis(100)
        {
            return Err(media_error(
                "exact export failed duration or stream verification",
            ));
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(TrimError::Cancelled);
        }
        trim::publish(&partial, destination)?;
        progress(1.0);
        Ok(TrimOutcome {
            path: destination.to_owned(),
            start: ranges[0].0,
            duration: total,
        })
    });
    let _ = std::fs::remove_file(partial);
    result
}

/// Progress reports, at most one per percent and never 100 % (the caller
/// reports completion once the file is published).
struct Progress<'a> {
    callback: &'a mut dyn FnMut(f32),
    last: i32,
}

impl<'a> Progress<'a> {
    fn new(callback: &'a mut dyn FnMut(f32)) -> Self {
        Self { callback, last: -1 }
    }

    fn report(&mut self, fraction: f32) {
        let percent = ((fraction.clamp(0.0, 1.0) * 100.0) as i32).min(99);
        if percent > self.last {
            self.last = percent;
            (self.callback)(percent as f32 / 100.0);
        }
    }
}

// ------------------------------------------------------------------ timing

/// Nearest 48 kHz frame count of `time`.
fn frames_at(time: Duration) -> u64 {
    ((time.as_nanos() * u128::from(SAMPLE_RATE) + 500_000_000) / 1_000_000_000) as u64
}

/// Ticks (100 ns) of `frames` 48 kHz frames, rounded.
fn ticks_of_frames(frames: u64) -> Ticks {
    ((u128::from(frames) * TICKS_PER_SECOND as u128 + u128::from(SAMPLE_RATE) / 2)
        / u128::from(SAMPLE_RATE)) as Ticks
}

/// One output frame of a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Planned {
    /// Presentation time of the source frame.
    source: Ticks,
    /// Time in the output.
    time: Ticks,
    duration: Ticks,
}

/// Which source frames (`(pts, duration)`, sorted by pts, no frame before
/// `first`) make up the range `[start, end)` and where they go in the output,
/// where the range begins at `offset`. A frame is kept when it overlaps the
/// range; the first one starts at `offset`, every following one at its source
/// distance from `start`, and the last one ends at `offset + (end - start)`,
/// so the segment is exactly as long as requested. Clipped first/last frames
/// under a millisecond are dropped.
fn plan_frames(
    frames: &[(Ticks, Ticks)],
    first: Ticks,
    start: Ticks,
    end: Ticks,
    offset: Ticks,
) -> Vec<Planned> {
    let mut kept: Vec<(Ticks, Ticks, Ticks)> = frames
        .iter()
        .filter(|&&(pts, duration)| pts >= first && pts + duration > start && pts < end)
        .map(|&(pts, duration)| (pts, pts.max(start), (pts + duration).min(end)))
        .collect();
    let sliver = |frame: &(Ticks, Ticks, Ticks)| frame.2 - frame.1 < MIN_SLIVER;
    if kept.len() > 1 && sliver(&kept[0]) {
        kept.remove(0);
    }
    if kept.len() > 1 && kept.last().is_some_and(sliver) {
        kept.pop();
    }
    let mut out: Vec<Planned> = Vec::with_capacity(kept.len());
    for (index, &(source, clip_start, _)) in kept.iter().enumerate() {
        let time = if index == 0 {
            offset
        } else {
            offset + clip_start - start
        };
        if out.last().is_some_and(|previous| time <= previous.time) {
            continue;
        }
        out.push(Planned {
            source,
            time,
            duration: 0,
        });
    }
    let segment_end = offset + (end - start);
    for index in 0..out.len() {
        let next = out.get(index + 1).map_or(segment_end, |next| next.time);
        out[index].duration = (next - out[index].time).max(1);
    }
    out
}

// ------------------------------------------------------------------- video

/// `avcC` record of the clip's H.264 stream (4-byte NAL lengths).
fn avcc_record(sps: &[u8], pps: &[Vec<u8>]) -> Option<Vec<u8>> {
    if sps.len() < 4 || pps.is_empty() {
        return None;
    }
    let mut out = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    out.extend_from_slice(&u16::try_from(sps.len()).ok()?.to_be_bytes());
    out.extend_from_slice(sps);
    out.push(u8::try_from(pps.len()).ok()?);
    for pps in pps {
        out.extend_from_slice(&u16::try_from(pps.len()).ok()?.to_be_bytes());
        out.extend_from_slice(pps);
    }
    Some(out)
}

fn element(factory: &str) -> Result<gst::Element, TrimError> {
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|_| media_error(format!("the GStreamer element {factory} is not installed")))
}

fn first_bus_error(pipeline: &gst::Pipeline) -> Option<String> {
    let bus = pipeline.bus()?;
    let message = bus.pop_filtered(&[gst::MessageType::Error])?;
    let gst::MessageView::Error(error) = message.view() else {
        return None;
    };
    Some(match error.debug() {
        Some(debug) => format!("{} ({debug})", error.error()),
        None => error.error().to_string(),
    })
}

/// Clip packets in, BGRx frames out (hardware decode, system memory result).
struct VideoDecoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl VideoDecoder {
    fn new(track: &mp4::Track) -> Result<Self, TrimError> {
        let codec_data = avcc_record(&track.sps, &track.pps)
            .ok_or_else(|| media_error("the video has no usable H.264 parameter sets"))?;
        let caps = gst::Caps::builder("video/x-h264")
            .field("stream-format", "avc")
            .field("alignment", "au")
            .field("width", track.width as i32)
            .field("height", track.height as i32)
            .field("codec_data", gst::Buffer::from_slice(codec_data))
            .build();
        let src = gst_app::AppSrc::builder()
            .caps(&caps)
            .format(gst::Format::Time)
            .is_live(false)
            .block(false)
            .max_bytes(64 << 20)
            .build();
        let hardware = gst::ElementFactory::find("vah264dec").is_some()
            && gst::ElementFactory::find("vapostproc").is_some();
        let (decoder, convert) = if hardware {
            ("vah264dec", "vapostproc")
        } else {
            ("avdec_h264", "videoconvert")
        };
        let parse = element("h264parse")?;
        let decode = element(decoder)?;
        if decode.find_property("qos").is_some() {
            decode.set_property("qos", false);
        }
        let convert = element(convert)?;
        if convert.find_property("qos").is_some() {
            convert.set_property("qos", false);
        }
        let bgrx = gst::Caps::builder("video/x-raw")
            .field("format", "BGRx")
            .build();
        let filter = gst::ElementFactory::make("capsfilter")
            .property("caps", &bgrx)
            .build()?;
        let sink = gst_app::AppSink::builder()
            .caps(&bgrx)
            .sync(false)
            .max_buffers(4)
            .build();
        let pipeline = gst::Pipeline::new();
        let chain: [&gst::Element; 5] = [src.upcast_ref(), &parse, &decode, &convert, &filter];
        pipeline.add_many(chain)?;
        pipeline.add(sink.upcast_ref::<gst::Element>())?;
        gst::Element::link_many(chain)?;
        filter.link(sink.upcast_ref::<gst::Element>())?;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|error| media_error(format!("the video decoder could not start: {error}")))?;
        Ok(Self {
            pipeline,
            src,
            sink,
        })
    }

    fn push(&self, packet: &EncodedPacket) -> Result<(), TrimError> {
        let mut buffer = gst::Buffer::from_slice(packet.data.clone());
        {
            let buffer = buffer
                .get_mut()
                .ok_or_else(|| media_error("shared buffer"))?;
            buffer.set_pts(gst::ClockTime::from_nseconds(
                packet.pts.max(0) as u64 * 100,
            ));
            buffer.set_duration(gst::ClockTime::from_nseconds(
                packet.duration.max(1) as u64 * 100,
            ));
            if !packet.keyframe {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        self.src.push_buffer(buffer).map_err(|flow| {
            media_error(
                first_bus_error(&self.pipeline)
                    .unwrap_or_else(|| format!("the video decoder stopped: {flow:?}")),
            )
        })?;
        Ok(())
    }
}

fn encoder_error(error: EncoderError) -> TrimError {
    TrimError::Media(error.to_string())
}

/// The part of a source clip one segment decodes.
struct SegmentSource {
    /// Samples (decode order) to feed: `first..=last`.
    first: usize,
    last: usize,
    planned: Vec<Planned>,
}

/// Plans the segment `[start, end)` of `video`: where decoding starts (the
/// keyframe at or before `start`, else the first one), how far it has to go
/// (every frame up to the last one shown before `end`, in decode order) and
/// which decoded frames end up in the output.
fn plan_segment(
    video: &mp4::Track,
    start: Ticks,
    end: Ticks,
    offset: Ticks,
) -> Result<SegmentSource, TrimError> {
    let keyframes = || {
        video
            .samples
            .iter()
            .enumerate()
            .filter(|(_, sample)| sample.sync)
            .map(|(index, sample)| (index, video.pts(sample)))
    };
    let (first, first_pts) = keyframes()
        .filter(|&(_, pts)| pts <= start)
        .max_by_key(|&(_, pts)| pts)
        .or_else(|| keyframes().min_by_key(|&(_, pts)| pts))
        .ok_or_else(|| media_error("the video has no keyframes"))?;
    let last = video
        .samples
        .iter()
        .enumerate()
        .skip(first)
        .filter(|(_, sample)| video.pts(sample) < end)
        .map(|(index, _)| index)
        .max()
        .ok_or(TrimError::InvalidRange)?;
    let mut frames: Vec<(Ticks, Ticks)> = video
        .samples
        .iter()
        .map(|sample| (video.pts(sample), video.duration(sample)))
        .collect();
    frames.sort_unstable();
    let planned = plan_frames(&frames, first_pts, start, end, offset);
    if planned.is_empty() {
        return Err(media_error("a selected segment contains no video frames"));
    }
    Ok(SegmentSource {
        first,
        last,
        planned,
    })
}

struct VideoJob<'a, 'p> {
    src: &'a Source,
    file: &'a File,
    encoder: &'a mut PacketEncoder,
    packets: Vec<EncodedPacket>,
    caps: gst::Caps,
    cancel: &'a AtomicBool,
    progress: &'a mut Progress<'p>,
    done: usize,
    total: usize,
    share: f32,
}

impl VideoJob<'_, '_> {
    /// Decodes one segment and hands its frames to the encoder.
    fn run(&mut self, segment: &SegmentSource) -> Result<(), TrimError> {
        let track = &self.src.movie.tracks[self.src.tracks[0]];
        let decoder = VideoDecoder::new(track)?;
        let mut next = segment.first;
        let mut ended = false;
        let mut matched = 0usize;
        let mut stalled = Instant::now();
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(TrimError::Cancelled);
            }
            self.encoder
                .poll(&mut self.packets)
                .map_err(encoder_error)?;
            while next <= segment.last && decoder.src.current_level_bytes() < FEED_BYTES {
                let packet = self
                    .src
                    .packets(self.file, 0, next..next + 1, self.cancel)?
                    .remove(0);
                decoder.push(&packet)?;
                next += 1;
            }
            if next > segment.last && !ended {
                ended = true;
                let _ = decoder.src.end_of_stream();
            }
            match decoder.sink.try_pull_sample(POLL) {
                Some(sample) => {
                    stalled = Instant::now();
                    if self.submit(&sample, segment, &mut matched)? {
                        self.done += 1;
                        self.progress
                            .report(self.done as f32 / self.total as f32 * self.share);
                    }
                }
                None if decoder.sink.is_eos() => break,
                None => {
                    if let Some(error) = first_bus_error(&decoder.pipeline) {
                        return Err(media_error(error));
                    }
                    if stalled.elapsed() > STALL {
                        return Err(media_error("the video decoder made no progress"));
                    }
                }
            }
        }
        if matched != segment.planned.len() {
            return Err(media_error(format!(
                "the video decoder produced {matched} of {} frames",
                segment.planned.len()
            )));
        }
        Ok(())
    }

    /// Queues one decoded frame if it belongs to the output; `true` if it did.
    fn submit(
        &mut self,
        sample: &gst::Sample,
        segment: &SegmentSource,
        matched: &mut usize,
    ) -> Result<bool, TrimError> {
        let (Some(buffer), Some(pts)) =
            (sample.buffer_owned(), sample.buffer().and_then(|b| b.pts()))
        else {
            return Ok(false);
        };
        let pts = (pts.nseconds() / 100) as Ticks;
        let Ok(index) = segment.planned.binary_search_by_key(&pts, |p| p.source) else {
            return Ok(false);
        };
        if index < *matched {
            return Ok(false);
        }
        let planned = segment.planned[index];
        // The decoder's caps carry no frame rate; the encoder's input is
        // declared with its own.
        let frame = gst::Sample::builder()
            .buffer(&buffer)
            .caps(&self.caps)
            .build();
        loop {
            match self
                .encoder
                .submit(&frame, planned.time, planned.duration)
                .map_err(encoder_error)?
            {
                SubmitOutcome::Submitted => break,
                SubmitOutcome::Dropped => {
                    if self.cancel.load(Ordering::Relaxed) {
                        return Err(TrimError::Cancelled);
                    }
                    self.encoder
                        .poll(&mut self.packets)
                        .map_err(encoder_error)?;
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
        *matched = index + 1;
        Ok(true)
    }
}

// ------------------------------------------------------------------- audio

/// Cuts a stream of PCM chunks (stereo, interleaved, placed at absolute 48 kHz
/// frame numbers) to exactly `frames` frames starting at `start`: gaps become
/// silence, overlap and everything outside is dropped.
struct SliceBuilder {
    next: u64,
    end: u64,
}

impl SliceBuilder {
    fn new(start: u64, frames: u64) -> Self {
        Self {
            next: start,
            end: start + frames,
        }
    }

    fn done(&self) -> bool {
        self.next >= self.end
    }

    /// The part of `samples` (a chunk starting at frame `at`) that belongs to
    /// the slice, preceded by silence for a gap.
    fn push(&mut self, at: u64, samples: &[f32]) -> Vec<f32> {
        let frames = (samples.len() / 2) as u64;
        let chunk_end = at + frames;
        if self.done() || chunk_end <= self.next {
            return Vec::new();
        }
        let mut out = Vec::new();
        if at > self.next {
            let gap = at.min(self.end) - self.next;
            out.resize(gap as usize * 2, 0.0);
            self.next += gap;
            if self.done() {
                return out;
            }
        }
        let skip = self.next - at;
        let take = chunk_end.min(self.end) - self.next;
        out.extend_from_slice(&samples[skip as usize * 2..(skip + take) as usize * 2]);
        self.next += take;
        out
    }

    /// Silence for whatever the source did not deliver.
    fn finish(&mut self) -> Vec<f32> {
        let missing = self.end.saturating_sub(self.next);
        self.next = self.end;
        vec![0.0; missing as usize * 2]
    }
}

/// Encoder factories in order of preference, with their delay in samples
/// (measured: the decoded signal starts that many frames after the first AAC
/// packet).
const AAC_ENCODERS: [(&str, u64); 3] = [("fdkaacenc", 2048), ("avenc_aac", 1024), ("faac", 1024)];

struct AacOutput {
    packets: Vec<Vec<u8>>,
    /// AudioSpecificConfig.
    config: Vec<u8>,
    /// Frames before the signal starts.
    delay: u64,
}

/// PCM (stereo 48 kHz f32) in, raw AAC-LC access units out.
struct AacEncoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    delay: u64,
    pushed: u64,
    packets: Vec<Vec<u8>>,
    config: Vec<u8>,
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl AacEncoder {
    fn new() -> Result<Self, TrimError> {
        let (factory, delay) = AAC_ENCODERS
            .iter()
            .copied()
            .find(|(name, _)| gst::ElementFactory::find(name).is_some())
            .ok_or_else(|| media_error("no AAC encoder is installed (fdkaacenc or avenc_aac)"))?;
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", SAMPLE_RATE as i32)
            .field("channels", 2i32)
            .field("channel-mask", gst::Bitmask::new(3))
            .build();
        let src = gst_app::AppSrc::builder()
            .caps(&caps)
            .format(gst::Format::Time)
            .is_live(false)
            .block(false)
            .max_bytes(1 << 20)
            .build();
        let convert = element("audioconvert")?;
        let encoder = element(factory)?;
        if encoder.find_property("bitrate").is_some() {
            encoder.set_property_from_str("bitrate", &AAC_BITRATE.to_string());
        }
        let parse = element("aacparse")?;
        let filter = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/mpeg")
                    .field("mpegversion", 4i32)
                    .field("stream-format", "raw")
                    .build(),
            )
            .build()?;
        let sink = gst_app::AppSink::builder().sync(false).build();
        let pipeline = gst::Pipeline::new();
        let chain: [&gst::Element; 5] = [src.upcast_ref(), &convert, &encoder, &parse, &filter];
        pipeline.add_many(chain)?;
        pipeline.add(sink.upcast_ref::<gst::Element>())?;
        gst::Element::link_many(chain)?;
        filter.link(sink.upcast_ref::<gst::Element>())?;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|error| media_error(format!("the AAC encoder could not start: {error}")))?;
        Ok(Self {
            pipeline,
            src,
            sink,
            delay,
            pushed: 0,
            packets: Vec::new(),
            config: Vec::new(),
        })
    }

    fn collect(&mut self, sample: &gst::Sample) {
        if self.config.is_empty()
            && let Some(data) = sample
                .caps()
                .and_then(|caps| caps.structure(0))
                .and_then(|structure| structure.get::<gst::Buffer>("codec_data").ok())
            && let Ok(map) = data.map_readable()
        {
            self.config = map.as_slice().to_vec();
        }
        if let Some(buffer) = sample.buffer()
            && let Ok(map) = buffer.map_readable()
            && !map.is_empty()
        {
            self.packets.push(map.as_slice().to_vec());
        }
    }

    fn drain(&mut self) {
        while let Some(sample) = self.sink.try_pull_sample(gst::ClockTime::ZERO) {
            self.collect(&sample);
        }
    }

    fn check(&self, cancel: &AtomicBool) -> Result<(), TrimError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(TrimError::Cancelled);
        }
        match first_bus_error(&self.pipeline) {
            Some(error) => Err(media_error(error)),
            None => Ok(()),
        }
    }

    /// Queues `pcm` (interleaved stereo) without ever buffering much.
    fn push(&mut self, pcm: &[f32], cancel: &AtomicBool) -> Result<(), TrimError> {
        for block in pcm.chunks(SAMPLE_RATE as usize * 2) {
            let frames = (block.len() / 2) as u64;
            let bytes: Vec<u8> = block.iter().flat_map(|value| value.to_le_bytes()).collect();
            let mut buffer = gst::Buffer::from_slice(bytes);
            {
                let buffer = buffer
                    .get_mut()
                    .ok_or_else(|| media_error("shared buffer"))?;
                buffer.set_pts(gst::ClockTime::from_nseconds(
                    self.pushed * 1_000_000_000 / u64::from(SAMPLE_RATE),
                ));
                buffer.set_duration(gst::ClockTime::from_nseconds(
                    frames * 1_000_000_000 / u64::from(SAMPLE_RATE),
                ));
            }
            self.pushed += frames;
            self.src
                .push_buffer(buffer)
                .map_err(|flow| media_error(format!("the AAC encoder stopped: {flow:?}")))?;
            self.drain();
            let waiting = Instant::now();
            while self.src.current_level_bytes() > 1 << 20 {
                self.check(cancel)?;
                self.drain();
                if waiting.elapsed() > STALL {
                    return Err(media_error("the AAC encoder made no progress"));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            self.check(cancel)?;
        }
        Ok(())
    }

    fn finish(mut self, cancel: &AtomicBool) -> Result<AacOutput, TrimError> {
        let _ = self.src.end_of_stream();
        let waiting = Instant::now();
        loop {
            self.check(cancel)?;
            match self.sink.try_pull_sample(gst::ClockTime::from_mseconds(20)) {
                Some(sample) => self.collect(&sample),
                None if self.sink.is_eos() => break,
                None => {
                    if waiting.elapsed() > STALL {
                        return Err(media_error("the AAC encoder did not finish"));
                    }
                }
            }
        }
        if self.packets.is_empty() {
            return Err(media_error("the AAC encoder produced no audio"));
        }
        if self.config.is_empty() {
            // AAC-LC, 48 kHz, stereo.
            self.config = vec![0x11, 0x90];
        }
        Ok(AacOutput {
            packets: std::mem::take(&mut self.packets),
            config: std::mem::take(&mut self.config),
            delay: self.delay,
        })
    }
}

/// Where the PCM of one output track comes from.
trait PcmSource {
    fn seek(&mut self, at: Duration) -> Result<(), String>;
    fn next(&mut self, cancel: &AtomicBool) -> Result<Option<PcmChunk>, String>;
}

impl PcmSource for Decoder {
    fn seek(&mut self, at: Duration) -> Result<(), String> {
        Decoder::seek(self, at)
    }

    fn next(&mut self, cancel: &AtomicBool) -> Result<Option<PcmChunk>, String> {
        Decoder::next(self, cancel)
    }
}

impl PcmSource for MixDecoder {
    fn seek(&mut self, at: Duration) -> Result<(), String> {
        MixDecoder::seek(self, at)
    }

    fn next(&mut self, cancel: &AtomicBool) -> Result<Option<PcmChunk>, String> {
        MixDecoder::next(self, 4096, cancel)
    }
}

/// Progress of the audio phase over all its tracks.
struct AudioProgress<'a, 'p> {
    progress: &'a mut Progress<'p>,
    done: u64,
    total: u64,
    base: f32,
    share: f32,
}

/// Decodes the ranges of `pcm`, cuts them to the output timeline and encodes
/// them as one AAC track.
fn encode_track(
    pcm: &mut dyn PcmSource,
    ranges: &[(Duration, Duration)],
    audio: &mut AudioProgress<'_, '_>,
    cancel: &AtomicBool,
) -> Result<AacOutput, TrimError> {
    let failed = |message: String| {
        if cancel.load(Ordering::Relaxed) {
            TrimError::Cancelled
        } else {
            TrimError::Media(message)
        }
    };
    let mut encoder = AacEncoder::new()?;
    let mut offset = Duration::ZERO;
    for &(start, end) in ranges {
        let length = end - start;
        let frames = frames_at(offset + length) - frames_at(offset);
        let mut slice = SliceBuilder::new(frames_at(start), frames);
        pcm.seek(start).map_err(failed)?;
        while !slice.done() {
            let Some(chunk) = pcm.next(cancel).map_err(failed)? else {
                break;
            };
            let piece = slice.push(frames_at(chunk.timestamp), &chunk.samples);
            encoder.push(&piece, cancel)?;
            audio.done += (piece.len() / 2) as u64;
            audio
                .progress
                .report(audio.base + audio.done as f32 / audio.total.max(1) as f32 * audio.share);
        }
        let rest = slice.finish();
        encoder.push(&rest, cancel)?;
        audio.done += (rest.len() / 2) as u64;
        offset += length;
    }
    encoder.finish(cancel)
}

/// AAC packets as muxer input: packet `n` is presented at `n * 1024` frames
/// (the encoder delay is skipped by the plan's edit list).
fn aac_packets(track: u8, packets: Vec<Vec<u8>>) -> Vec<EncodedPacket> {
    packets
        .into_iter()
        .enumerate()
        .map(|(n, data)| {
            let pts = ticks_of_frames(n as u64 * AAC_FRAME);
            EncodedPacket {
                track,
                pts,
                dts: pts,
                duration: ticks_of_frames((n as u64 + 1) * AAC_FRAME) - pts,
                keyframe: true,
                data: Arc::from(data),
            }
        })
        .collect()
}

// ------------------------------------------------------------------ export

/// Frame rate the encoder is configured with.
fn frame_rate(video: &mp4::Track) -> u32 {
    let first = video.samples.iter().map(|s| video.pts(s)).min();
    let last = video
        .samples
        .iter()
        .map(|s| video.pts(s) + video.duration(s))
        .max();
    match (first, last) {
        (Some(first), Some(last)) if last > first => {
            let rate = video.samples.len() as f64 * TICKS_PER_SECOND as f64 / (last - first) as f64;
            (rate.round() as u32).clamp(1, 240)
        }
        _ => 30,
    }
}

/// Average bitrate in Mbit/s for a frame size and rate: 0.2 bit per pixel,
/// like the Windows export.
fn bitrate_mbps(width: u32, height: u32, fps: u32) -> u32 {
    let bits = u64::from(width) * u64::from(height) * u64::from(fps) / 5;
    bits.div_ceil(1_000_000).clamp(1, 60) as u32
}

fn encode(
    source: &Path,
    partial: &Path,
    ranges: &[(Duration, Duration)],
    audio_tracks: Option<&[clipper_editor::AudioTrack]>,
    progress: &mut Progress,
    cancel: &AtomicBool,
) -> Result<(), TrimError> {
    trim::init()?;
    let src = trim::open_source(source)?;
    let file = File::open(source)?;
    let video = &src.movie.tracks[src.tracks[0]];
    let (width, height) = (video.width, video.height);
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(media_error(
            "H.264 exact export requires even frame dimensions",
        ));
    }
    let fps = frame_rate(video);
    let config = EncoderConfig {
        input_width: width,
        input_height: height,
        output_width: width,
        output_height: height,
        fps,
        bitrate_mbps: bitrate_mbps(width, height, fps),
        profile: QualityProfile::Balanced,
    };
    // Fails here, before any decoding, on a machine without hardware H.264.
    let mut encoder = PacketEncoder::create(&config).map_err(encoder_error)?;
    let mut layout = encoder
        .layout()
        .ok_or_else(|| media_error("the encoder has no stream layout"))?;

    let mut segments = Vec::new();
    let mut offset = 0;
    for &(start, end) in ranges {
        let (start, end) = (ticks(start), ticks(end));
        segments.push(plan_segment(video, start, end, offset)?);
        offset += end - start;
    }
    let total_ticks = offset;
    let audio_wanted = src.layout.audio_tracks() > 0;
    let share = if audio_wanted { VIDEO_SHARE } else { 1.0 };

    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRx")
        .field("width", width as i32)
        .field("height", height as i32)
        .field("framerate", gst::Fraction::new(fps as i32, 1))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    let total_frames = segments.iter().map(|s| s.planned.len()).sum();
    let mut job = VideoJob {
        src: &src,
        file: &file,
        encoder: &mut encoder,
        packets: Vec::new(),
        caps,
        cancel,
        progress: &mut *progress,
        done: 0,
        total: total_frames,
        share,
    };
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            // Every segment starts on a keyframe.
            job.encoder.request_keyframe();
        }
        job.run(segment)?;
    }
    let mut video_packets = std::mem::take(&mut job.packets);
    drop(job);
    encoder.finish(&mut video_packets).map_err(encoder_error)?;
    if video_packets.len() != total_frames {
        return Err(media_error(format!(
            "the encoder returned {} of {total_frames} frames",
            video_packets.len()
        )));
    }
    if !video_packets.first().is_some_and(|p| p.keyframe) {
        return Err(media_error(
            "the encoded video does not start on a keyframe",
        ));
    }

    let mut plan = trim::build_plan(video_packets, Vec::new(), 0)?;
    let duration = plan.duration;
    if duration.abs_diff(total_ticks) > (TICKS_PER_SECOND / 10) as u64 {
        return Err(media_error("the encoded video has the wrong length"));
    }

    if audio_wanted {
        let total_frames = frames_at(duration_of(total_ticks));
        let mut outputs: Vec<(String, AacOutput)> = Vec::new();
        let mut audio = AudioProgress {
            progress: &mut *progress,
            done: 0,
            total: 0,
            base: share,
            share: 1.0 - share,
        };
        if audio_tracks.is_none() {
            audio.total = total_frames * src.layout.audio_tracks() as u64;
            for layout_track in 1..src.layout.tracks.len() {
                let stream = src.movie.tracks[src.tracks[layout_track]].index;
                let mut decoder = Decoder::open(source, &[stream]).map_err(media_error)?;
                let output = encode_track(&mut decoder, ranges, &mut audio, cancel)?;
                outputs.push((src.layout.tracks[layout_track].label.clone(), output));
            }
        } else if let Some(tracks) = audio_tracks {
            audio.total = total_frames;
            let mut mix = MixDecoder::open(source, tracks).map_err(media_error)?;
            let output = encode_track(&mut mix, ranges, &mut audio, cancel)?;
            outputs.push(("Mix".to_owned(), output));
        }
        for (label, output) in outputs {
            let track = layout.tracks.len() as u8;
            layout.tracks.push(TrackInfo {
                codec: CodecConfig::Aac {
                    sample_rate: SAMPLE_RATE,
                    channels: 2,
                    audio_specific_config: output.config,
                },
                label,
            });
            let media_time = ticks_of_frames(output.delay);
            let samples = aac_packets(track, output.packets);
            let span = samples.last().map_or(0, EncodedPacket::end) - media_time;
            plan.audio.push(TrackPlan {
                track,
                samples,
                media_time,
                lead: 0,
                edit_duration: span.min(duration),
                label: None,
            });
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(TrimError::Cancelled);
    }
    trim::write_clip(partial, &layout, &plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::audio;
    use crate::linux::trim::tests::{assert_decodes_cleanly, secs, temp_dir, write_fake_clip};

    const S: Ticks = TICKS_PER_SECOND;
    const F60: Ticks = S / 60;

    fn cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    fn grid(frames: i64) -> Vec<(Ticks, Ticks)> {
        (0..frames).map(|n| (n * F60, F60)).collect()
    }

    // -- pure logic ---------------------------------------------------------

    #[test]
    fn frames_keep_overlapping_ones_and_fill_the_range_exactly() {
        // 2.37 s .. 4.19 s of a 60 fps grid.
        let (start, end) = (23_700_000, 41_900_000);
        let plan = plan_frames(&grid(480), 0, start, end, 0);
        assert_eq!(plan.len(), 110);
        assert_eq!(plan[0].source, 142 * F60);
        assert_eq!(plan[0].time, 0);
        assert_eq!(plan.last().unwrap().source, 251 * F60);
        let last = plan.last().unwrap();
        assert_eq!(last.time + last.duration, end - start);
        // Contiguous: every frame ends where the next one starts.
        for pair in plan.windows(2) {
            assert_eq!(pair[0].time + pair[0].duration, pair[1].time);
        }
        // The frame that straddles the in-point starts the output.
        assert_eq!(plan[1].time, 143 * F60 - start);
    }

    #[test]
    fn frames_on_exact_boundaries_and_offsets() {
        let plan = plan_frames(&grid(120), 0, 10 * F60, 70 * F60, 5 * S);
        assert_eq!(plan.len(), 60);
        assert_eq!(plan[0].time, 5 * S);
        assert!(plan.iter().all(|p| p.duration == F60));
        let last = plan.last().unwrap();
        assert_eq!(last.time + last.duration, 5 * S + 60 * F60);
    }

    #[test]
    fn slivers_at_the_cut_are_merged_into_their_neighbour() {
        // The in-point is 0.2 ms before the end of frame 10, the out-point
        // 0.3 ms after the start of frame 20.
        let (start, end) = (11 * F60 - 2_000, 20 * F60 + 3_000);
        let plan = plan_frames(&grid(60), 0, start, end, 0);
        assert_eq!(plan[0].source, 11 * F60);
        assert_eq!(plan[0].time, 0);
        assert_eq!(plan.last().unwrap().source, 19 * F60);
        let last = plan.last().unwrap();
        assert_eq!(last.time + last.duration, end - start);
    }

    #[test]
    fn frames_before_the_first_keyframe_are_dropped() {
        // Open-GOP leading frames precede the keyframe at frame 5.
        let plan = plan_frames(&grid(30), 5 * F60, 6 * F60, 10 * F60, 0);
        assert_eq!(plan[0].source, 6 * F60);
        let plan = plan_frames(&grid(30), 5 * F60, 0, 10 * F60, 0);
        assert_eq!(plan[0].source, 5 * F60);
    }

    #[test]
    fn variable_frame_rate_holds_until_the_next_frame() {
        let frames = [(0, S / 10), (S / 2, S / 10)];
        let plan = plan_frames(&frames, 0, 0, S, 0);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].duration, S / 2);
        assert_eq!(plan[1].duration, S / 2);
    }

    #[test]
    fn audio_frames_round_cumulatively() {
        assert_eq!(frames_at(secs(1.0)), 48_000);
        assert_eq!(frames_at(Duration::from_nanos(10_416)), 0);
        assert_eq!(frames_at(Duration::from_nanos(10_417)), 1);
        assert_eq!(ticks_of_frames(48_000), S);
        // Whatever the segment lengths, the pieces add up to the whole.
        let lengths = [secs(0.3333), secs(1.2001), secs(0.7777), secs(2.0)];
        let mut offset = Duration::ZERO;
        let mut sum = 0;
        for length in lengths {
            sum += frames_at(offset + length) - frames_at(offset);
            offset += length;
        }
        assert_eq!(sum, frames_at(offset));
    }

    fn stereo(frames: u64, value: f32) -> Vec<f32> {
        vec![value; frames as usize * 2]
    }

    #[test]
    fn slices_are_cut_padded_and_deduplicated() {
        let mut slice = SliceBuilder::new(100, 50);
        // Entirely before the slice.
        assert!(slice.push(0, &stereo(100, 1.0)).is_empty());
        // Overlaps the start: only frames 100..110 count.
        assert_eq!(slice.push(90, &stereo(20, 2.0)).len(), 20);
        // Gap of 5 frames (110..115) is silence, then 10 frames of data.
        let out = slice.push(115, &stereo(10, 3.0));
        assert_eq!(out.len(), 30);
        assert!(out[..10].iter().all(|v| *v == 0.0));
        assert!(out[10..].iter().all(|v| *v == 3.0));
        // Overlap with what was already taken adds nothing.
        assert!(slice.push(120, &stereo(5, 4.0)).is_empty());
        // The chunk crossing the end is truncated.
        let out = slice.push(125, &stereo(100, 5.0));
        assert_eq!(out.len(), 50);
        assert!(slice.done());
        assert!(slice.finish().is_empty());
        assert!(slice.push(150, &stereo(5, 6.0)).is_empty());
    }

    #[test]
    fn missing_audio_becomes_silence() {
        let mut slice = SliceBuilder::new(0, 10);
        assert_eq!(slice.push(0, &stereo(4, 1.0)).len(), 8);
        let rest = slice.finish();
        assert_eq!(rest.len(), 12);
        assert!(rest.iter().all(|v| *v == 0.0));
        assert!(slice.done());
    }

    #[test]
    fn avcc_record_describes_the_parameter_sets() {
        let sps = vec![0x67, 0x64, 0x00, 0x28, 0xAC];
        let pps = vec![vec![0x68, 0xEE], vec![0x68, 0xEF, 0x01]];
        let record = avcc_record(&sps, &pps).unwrap();
        assert_eq!(&record[..6], &[1, 0x64, 0x00, 0x28, 0xFF, 0xE1]);
        assert_eq!(&record[6..8], &[0, 5]);
        assert_eq!(&record[8..13], &sps[..]);
        assert_eq!(record[13], 2);
        assert_eq!(&record[14..16], &[0, 2]);
        assert_eq!(record.len(), 13 + 1 + 2 + 2 + 2 + 3);
        assert!(avcc_record(&[0x67], &pps).is_none());
        assert!(avcc_record(&sps, &[]).is_none());
    }

    #[test]
    fn aac_packets_follow_the_1024_sample_grid() {
        let packets = aac_packets(3, vec![vec![1], vec![2], vec![3]]);
        assert_eq!(packets[0].pts, 0);
        assert_eq!(packets[1].pts, ticks_of_frames(1024));
        assert_eq!(packets[2].end(), ticks_of_frames(3 * 1024));
        assert!(packets.iter().all(|p| p.track == 3 && p.keyframe));
        assert_eq!(
            packets.iter().map(|p| p.duration).sum::<Ticks>(),
            ticks_of_frames(3 * 1024)
        );
    }

    #[test]
    fn bitrate_follows_pixels_and_clamps() {
        assert_eq!(bitrate_mbps(1920, 1080, 60), 25);
        assert_eq!(bitrate_mbps(1280, 720, 30), 6);
        assert_eq!(bitrate_mbps(320, 240, 30), 1);
        assert_eq!(bitrate_mbps(7680, 4320, 120), 60);
    }

    // -- request validation (no media pipeline needed) ----------------------

    #[test]
    fn rejects_bad_requests_and_leaves_no_files() {
        let dir = temp_dir("exact-bad");
        let clip = dir.join("clip.mp4");
        write_fake_clip(&clip, 4, &["Game"]);
        let run = |destination: &Path, ranges: &[(Duration, Duration)], flag: &AtomicBool| {
            export(&clip, destination, ranges, &mut |_| {}, flag)
        };
        let out = dir.join("out.mp4");
        let ok = [(secs(1.0), secs(2.0))];
        assert!(matches!(
            export(&dir.join("missing.mp4"), &out, &ok, &mut |_| {}, &cancel()),
            Err(TrimError::SourceMissing)
        ));
        assert!(matches!(
            run(&out, &[], &cancel()),
            Err(TrimError::InvalidRange)
        ));
        assert!(matches!(
            run(&out, &[(secs(2.0), secs(1.0))], &cancel()),
            Err(TrimError::InvalidRange)
        ));
        assert!(matches!(
            run(&out, &[(secs(1.0), secs(1.05))], &cancel()),
            Err(TrimError::InvalidRange)
        ));
        assert!(matches!(
            run(&out, &[(secs(5.0), secs(6.0))], &cancel()),
            Err(TrimError::InvalidRange)
        ));
        assert!(matches!(
            run(&clip, &ok, &cancel()),
            Err(TrimError::DestinationExists)
        ));
        let taken = dir.join("taken.mp4");
        std::fs::write(&taken, b"x").unwrap();
        assert!(matches!(
            run(&taken, &ok, &cancel()),
            Err(TrimError::DestinationExists)
        ));
        assert!(matches!(
            run(&out, &ok, &AtomicBool::new(true)),
            Err(TrimError::Cancelled)
        ));
        assert!(matches!(
            run(&dir.join("out.mkv"), &ok, &cancel()),
            Err(TrimError::Media(_))
        ));
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["clip.mp4", "taken.mp4"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    // -- real clips (ffmpeg, GStreamer, hardware H.264) ---------------------

    /// 8 s of `width`x`height` at 60 fps with two AAC tracks. White flash
    /// frames at exactly 3.0 s; a 1 kHz beep at 3.0 s in the first track and a
    /// 2 kHz beep at 5.0 s in the second.
    fn fixture(path: &Path, width: u32, height: u32, bframes: bool) {
        let beep = |at: u32, hz: u32, hum: u32| {
            format!(
                "aevalsrc='if(between(t,{at},{at}+0.1),0.8*sin(2*PI*{hz}*t),0.05*sin(2*PI*{hum}*t))|if(between(t,{at},{at}+0.1),0.8*sin(2*PI*{hz}*t),0.05*sin(2*PI*{hum}*t))':s=48000:d=8"
            )
        };
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!(
                "testsrc=size={width}x{height}:rate=60:duration=8,geq=lum='if(between(T,3,3.0167),235,lum(X,Y))':cb=128:cr=128,format=yuv420p"
            ))
            .args(["-f", "lavfi", "-i"])
            .arg(beep(3, 1000, 220))
            .args(["-f", "lavfi", "-i"])
            .arg(beep(5, 2000, 330))
            .args(["-map", "0:v", "-map", "1:a", "-map", "2:a"])
            .args(["-c:v", "libx264", "-preset", "veryfast", "-g", "120"])
            .args(["-bf", if bframes { "2" } else { "0" }, "-b:v", "6M"])
            .args(["-c:a", "aac", "-b:a", "128k"])
            .args(["-metadata:s:a:0", "handler_name=Desktop"])
            .args(["-metadata:s:a:1", "handler_name=Mic"])
            .arg(path)
            .status()
            .expect("ffmpeg is installed");
        assert!(status.success(), "ffmpeg could not make the test clip");
    }

    /// Presentation times of the video frames, sorted.
    fn video_times(path: &Path) -> Vec<f64> {
        let output = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .expect("ffprobe is installed");
        let mut times: Vec<f64> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect();
        times.sort_by(f64::total_cmp);
        times
    }

    /// Time of the first white frame, if any.
    fn flash_time(path: &Path, times: &[f64]) -> Option<f64> {
        let output = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-vf", "scale=16:9,format=gray"])
            .args(["-fps_mode", "passthrough", "-f", "rawvideo", "-"])
            .output()
            .expect("ffmpeg is installed");
        assert!(output.status.success());
        output
            .stdout
            .chunks_exact(16 * 9)
            .position(|frame| frame.iter().map(|v| u32::from(*v)).sum::<u32>() / 144 > 200)
            .map(|index| times[index])
    }

    /// Mono 48 kHz samples of audio stream `index` as the file plays them.
    fn audio_samples(path: &Path, index: usize) -> Vec<f32> {
        let output = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", &format!("0:a:{index}"), "-ac", "1", "-ar", "48000"])
            .args(["-f", "f32le", "-"])
            .output()
            .expect("ffmpeg is installed");
        assert!(output.status.success());
        output
            .stdout
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect()
    }

    /// Start times (s) of every loud burst (separated by >0.5 s of quiet).
    fn beeps(samples: &[f32]) -> Vec<f64> {
        let mut found = Vec::new();
        let mut last_loud: Option<usize> = None;
        for (index, value) in samples.iter().enumerate() {
            if value.abs() > 0.4 {
                if last_loud.is_none_or(|last| index - last > 24_000) {
                    found.push(index as f64 / 48_000.0);
                }
                last_loud = Some(index);
            }
        }
        found
    }

    /// `(codec, handler_name)` of every stream.
    fn streams(path: &Path) -> Vec<(String, String)> {
        let output = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries"])
            .arg("stream=codec_name:stream_tags=handler_name")
            .args(["-of", "csv=p=0"])
            .arg(path)
            .output()
            .expect("ffprobe is installed");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                let (codec, name) = line.split_once(',').unwrap_or((line, ""));
                (codec.to_owned(), name.to_owned())
            })
            .collect()
    }

    fn container_duration(path: &Path) -> f64 {
        let output = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries", "format=duration"])
            .args(["-of", "csv=p=0"])
            .arg(path)
            .output()
            .expect("ffprobe is installed");
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap()
    }

    fn near(actual: f64, expected: f64, tolerance: f64, what: &str) {
        eprintln!("  {what}: {actual:.4} s (expected {expected:.4})");
        assert!(
            (actual - expected).abs() <= tolerance,
            "{what}: {actual:.4} s, expected {expected:.4} s (+-{tolerance})"
        );
    }

    /// Average PSNR (dB) of `out` against `frames` source frames starting at
    /// frame `first` of `clip`: proves frame alignment and colour fidelity.
    fn psnr(out: &Path, clip: &Path, first: u32, frames: u32) -> f64 {
        let output = std::process::Command::new("ffmpeg")
            .args(["-v", "info", "-i"])
            .arg(out)
            .arg("-i")
            .arg(clip)
            .arg("-filter_complex")
            .arg(format!(
                "[1:v]trim=start_frame={first}:end_frame={},setpts=PTS-STARTPTS,fps=60[a];[0:v]trim=end_frame={frames},setpts=PTS-STARTPTS,fps=60[b];[b][a]psnr",
                first + frames
            ))
            .args(["-f", "null", "-"])
            .output()
            .expect("ffmpeg is installed");
        let text = String::from_utf8_lossy(&output.stderr);
        let value = text
            .split("average:")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or_else(|| panic!("no psnr in {text}"));
        eprintln!("  psnr {value} dB");
        value.parse().unwrap()
    }

    /// Prints the numbers the checks below assert on.
    fn report(label: &str, path: &Path) {
        let times = video_times(path);
        eprintln!(
            "{label}: {} frames, first {:.4} s, last {:.4} s, container {:.4} s, flash {:?}, streams {:?}",
            times.len(),
            times[0],
            times[times.len() - 1],
            container_duration(path),
            flash_time(path, &times),
            streams(path)
        );
    }

    fn check_single_range(bframes: bool) {
        let dir = temp_dir(if bframes { "exact-b" } else { "exact-1" });
        let clip = dir.join("clip.mp4");
        fixture(&clip, 1920, 1080, bframes);
        let out = dir.join("out.mp4");
        let before = std::fs::read(&clip).unwrap();
        // Neither cut is on a keyframe (keyframes at 0, 2, 4, 6 s) or a frame.
        let (start, end) = (2.37, 4.19);
        let mut last_progress = 0.0f32;
        let outcome = export(
            &clip,
            &out,
            &[(secs(start), secs(end))],
            &mut |p| {
                assert!(p >= last_progress && p <= 1.0);
                last_progress = p;
            },
            &cancel(),
        )
        .unwrap();
        assert_eq!(last_progress, 1.0);
        assert_eq!(outcome.path, out);
        assert_eq!(outcome.start, secs(start));
        assert_eq!(outcome.duration, secs(end) - secs(start));
        assert_eq!(std::fs::read(&clip).unwrap(), before, "source untouched");
        report("single", &out);
        assert_decodes_cleanly(&out);

        let times = video_times(&out);
        let length = end - start;
        // Frames 142 ..= 251 of the source overlap the range.
        assert_eq!(times.len(), 110);
        near(times[0], 0.0, 0.001, "first frame");
        near(
            *times.last().unwrap(),
            length - 1.0 / 60.0,
            1.0 / 60.0,
            "last frame",
        );
        near(container_duration(&out), length, 0.03, "duration");
        // Frame k of the output is source frame 142 + k, and looks like it.
        assert!(psnr(&out, &clip, 142, 110) > 40.0);
        // The flash (source 3.0 s) is where the cut puts it.
        near(
            flash_time(&out, &times).expect("flash frame"),
            3.0 - start,
            1.0 / 60.0,
            "flash",
        );
        let kinds = streams(&out);
        assert_eq!(
            kinds.iter().map(|k| k.0.as_str()).collect::<Vec<_>>(),
            ["h264", "aac", "aac"]
        );
        assert_eq!(
            (kinds[1].1.as_str(), kinds[2].1.as_str()),
            ("Desktop", "Mic")
        );
        // Track 1's beep (source 3.0 s) lands with the flash.
        let first = audio_samples(&out, 0);
        near(first.len() as f64 / 48_000.0, length, 0.05, "audio length");
        let found = beeps(&first);
        assert_eq!(found.len(), 1, "{found:?}");
        near(found[0], 3.0 - start, 0.015, "beep vs cut");
        assert!(beeps(&audio_samples(&out, 1)).is_empty());
        assert_eq!(trim::probe(&out).unwrap().audio_tracks, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "needs ffmpeg and hardware H.264 (VA-API)"]
    fn real_clip_cut_between_keyframes_is_frame_exact() {
        check_single_range(false);
    }

    #[test]
    #[ignore = "needs ffmpeg and hardware H.264 (VA-API)"]
    fn real_clip_with_b_frames_is_cut_exactly() {
        check_single_range(true);
    }

    #[test]
    #[ignore = "needs ffmpeg and hardware H.264 (VA-API)"]
    fn real_clip_segments_are_joined_in_order_with_synced_audio() {
        let dir = temp_dir("exact-join");
        let clip = dir.join("clip.mp4");
        // 854x480: a width that is not a multiple of 16.
        fixture(&clip, 854, 480, false);
        let out = dir.join("out.mp4");
        // Second segment first: beep 2 (5.0 s) and the flash (3.0 s).
        let ranges = [(secs(4.55), secs(5.5)), (secs(2.8), secs(3.3))];
        export(&clip, &out, &ranges, &mut |_| {}, &cancel()).unwrap();
        report("joined", &out);
        assert_decodes_cleanly(&out);
        let times = video_times(&out);
        // 0.95 s + 0.5 s at 60 fps.
        assert!((86..=88).contains(&times.len()), "{} frames", times.len());
        near(container_duration(&out), 1.45, 0.03, "duration");
        // Time-stamps are continuous across the join.
        for pair in times.windows(2) {
            assert!(pair[1] - pair[0] < 2.0 / 60.0, "gap at {}", pair[0]);
        }
        // The first segment is source frames 273 .. 330, unchanged by padding.
        assert!(psnr(&out, &clip, 273, 57) > 40.0);
        near(
            flash_time(&out, &times).expect("flash frame"),
            0.95 + 0.2,
            1.0 / 60.0,
            "flash",
        );
        let desktop = beeps(&audio_samples(&out, 0));
        assert_eq!(desktop.len(), 1, "{desktop:?}");
        near(desktop[0], 0.95 + 0.2, 0.015, "desktop beep");
        let mic = beeps(&audio_samples(&out, 1));
        assert_eq!(mic.len(), 1, "{mic:?}");
        near(mic[0], 0.45, 0.015, "mic beep");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "needs ffmpeg and hardware H.264 (VA-API)"]
    fn real_clip_mix_export_has_one_synced_track() {
        let dir = temp_dir("exact-mix");
        let clip = dir.join("clip.mp4");
        fixture(&clip, 1280, 720, false);
        let out = dir.join("out.mp4");
        let mut tracks = audio::discover(&clip).unwrap();
        let (start, end) = (2.37, 5.6);
        export_audio(
            &clip,
            &out,
            &[(secs(start), secs(end))],
            &tracks,
            &mut |_| {},
            &cancel(),
        )
        .unwrap();
        report("mix", &out);
        assert_decodes_cleanly(&out);
        assert_eq!(trim::probe(&out).unwrap().audio_tracks, 1);
        let found = beeps(&audio_samples(&out, 0));
        assert_eq!(found.len(), 2, "{found:?}");
        near(found[0], 3.0 - start, 0.015, "first beep");
        near(found[1], 5.0 - start, 0.015, "second beep");

        // Everything muted: one silent track, still in the file.
        for track in &mut tracks {
            track.muted = true;
        }
        let silent = dir.join("silent.mp4");
        export_audio(
            &clip,
            &silent,
            &[(secs(start), secs(end))],
            &tracks,
            &mut |_| {},
            &cancel(),
        )
        .unwrap();
        assert_decodes_cleanly(&silent);
        let samples = audio_samples(&silent, 0);
        near(
            samples.len() as f64 / 48_000.0,
            end - start,
            0.05,
            "silence",
        );
        assert!(samples.iter().all(|v| v.abs() < 0.01));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "needs ffmpeg and hardware H.264 (VA-API)"]
    fn real_clip_without_audio_stays_video_only() {
        let dir = temp_dir("exact-silent");
        let clip = dir.join("clip.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=640x360:rate=30:duration=3")
            .args(["-c:v", "libx264", "-g", "30", "-pix_fmt", "yuv420p"])
            .arg(&clip)
            .status()
            .expect("ffmpeg is installed");
        assert!(status.success());
        let ranges = [(secs(0.45), secs(2.2))];
        let plain = dir.join("plain.mp4");
        export(&clip, &plain, &ranges, &mut |_| {}, &cancel()).unwrap();
        let mixed = dir.join("mixed.mp4");
        export_audio(&clip, &mixed, &ranges, &[], &mut |_| {}, &cancel()).unwrap();
        for out in [&plain, &mixed] {
            assert_decodes_cleanly(out);
            assert_eq!(streams(out).len(), 1);
            assert_eq!(video_times(out).len(), 53);
            assert_eq!(trim::probe(out).unwrap().audio_tracks, 0);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "needs ffmpeg and hardware H.264 (VA-API)"]
    fn real_clip_cancel_leaves_no_files() {
        let dir = temp_dir("exact-cancel");
        let clip = dir.join("clip.mp4");
        fixture(&clip, 1280, 720, false);
        let out = dir.join("out.mp4");
        let flag = AtomicBool::new(false);
        let result = export(
            &clip,
            &out,
            &[(secs(0.5), secs(7.0))],
            &mut |p| {
                if p >= 0.2 {
                    flag.store(true, Ordering::Relaxed);
                }
            },
            &flag,
        );
        assert!(matches!(result, Err(TrimError::Cancelled)), "{result:?}");
        assert!(!out.exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
}
