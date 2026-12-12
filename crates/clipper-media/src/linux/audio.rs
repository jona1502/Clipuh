//! Audio for the editor on Linux: track discovery, PCM decoding through
//! GStreamer, the shared preview/export mixer and waveform extraction.
//!
//! Mirrors the Windows module. Stream indices are the position of the track's
//! `trak` box in the file, so they match what the editor stores in a session.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use clipper_editor::{AudioTrack, effective_gain};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use super::trim::{self, mp4};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const MAX_FRAMES: usize = 8192;
pub const MAX_BUCKETS: usize = 16_384;
const MAX_TRACKS: usize = 32;
const CACHE_FILES: usize = 4;
const CANCELLED: &str = "audio operation cancelled";
/// How long one pull waits before cancellation and other streams are checked.
const POLL: gst::ClockTime = gst::ClockTime::from_mseconds(20);
/// A decode that yields nothing for this long has stalled.
const STALL: Duration = Duration::from_secs(20);

/// Stereo, interleaved 48 kHz float samples in the original source time domain.
/// Decoded chunks retain their actual stream index. Mixed chunks use u32::MAX.
#[derive(Debug)]
pub struct PcmChunk {
    pub stream_index: u32,
    pub timestamp: Duration,
    pub samples: Vec<f32>,
}

/// Discovers actual audio streams, including their original indices and format.
/// Missing semantic labels never become fabricated game/microphone identities.
pub fn discover(path: &Path) -> Result<Vec<AudioTrack>, String> {
    if !path.is_file() {
        return Err("the clip file could not be found".into());
    }
    let movie = mp4::read(path, false)?;
    let duration = Some(movie.duration)
        .filter(|d| !d.is_zero())
        .ok_or("invalid media duration")?;
    let mut tracks = Vec::new();
    for track in movie.audio() {
        if tracks.len() >= MAX_TRACKS {
            return Err("more than 32 audio streams are unsupported".into());
        }
        if track.channels == 0
            || track.channels > 32
            || track.sample_rate == 0
            || track.sample_rate > 384_000
        {
            return Err("invalid source audio format".into());
        }
        tracks.push(AudioTrack::new(
            track.index,
            track.name.clone(),
            track.channels,
            track.sample_rate,
            duration,
        ));
    }
    let single = tracks.len() == 1;
    for (index, track) in tracks.iter_mut().enumerate() {
        if track.label.is_empty() {
            track.label = if single {
                "Audio (single stream)".into()
            } else {
                format!("Audio {}", index + 1)
            };
        }
    }
    Ok(tracks)
}

/// First error message on the pipeline's bus, if any.
pub(crate) fn bus_error(pipeline: &gst::Pipeline) -> Option<String> {
    let bus = pipeline.bus()?;
    let message = bus.pop_filtered(&[gst::MessageType::Error])?;
    match message.view() {
        gst::MessageView::Error(error) => Some(format!("{} ({:?})", error.error(), error.debug())),
        _ => None,
    }
}

struct StreamSink {
    stream_index: u32,
    sink: gst_app::AppSink,
}

/// A pull-mode decoder owned and used by one worker thread: a file source and
/// demuxer feeding one converter chain per selected audio stream, each ending
/// in an appsink that delivers stereo 48 kHz f32 PCM.
pub struct Decoder {
    pipeline: gst::Pipeline,
    streams: Vec<StreamSink>,
    pending: HashMap<u32, VecDeque<PcmChunk>>,
    ended: HashSet<u32>,
    next_stream: usize,
    pub duration: Duration,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Decoder {
    pub fn open(path: &Path, streams: &[u32]) -> Result<Self, String> {
        if !path.is_file() {
            return Err("the clip file could not be found".into());
        }
        if streams.is_empty() || streams.len() > MAX_TRACKS {
            return Err("select between 1 and 32 audio streams".into());
        }
        trim::init().map_err(|error| error.to_string())?;
        let movie = mp4::read(path, false)?;
        let duration = Some(movie.duration)
            .filter(|d| !d.is_zero())
            .ok_or("invalid media duration")?;
        let audio: Vec<u32> = movie.audio().map(|t| t.index).collect();
        let mut selected: Vec<u32> = Vec::new();
        for &index in streams {
            if !audio.contains(&index) {
                return Err("a selected audio stream does not exist".into());
            }
            if !selected.contains(&index) {
                selected.push(index);
            }
        }

        let make = |factory: &str| {
            gst::ElementFactory::make(factory)
                .build()
                .map_err(|_| format!("the GStreamer element {factory} is not installed"))
        };
        let pipeline = gst::Pipeline::new();
        let source = make("filesrc")?;
        source.set_property("location", path.to_string_lossy().as_ref());
        let demux = make("qtdemux")?;
        pipeline
            .add_many([&source, &demux])
            .map_err(|e| e.to_string())?;
        source.link(&demux).map_err(|e| e.to_string())?;

        let pcm = gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", SAMPLE_RATE as i32)
            .field("channels", i32::from(CHANNELS))
            .build();
        let mut sinks = Vec::new();
        // qtdemux names its pads audio_N by the order of the audio tracks.
        let mut entries: HashMap<String, gst::Element> = HashMap::new();
        for &index in &selected {
            let ordinal = audio
                .iter()
                .position(|&candidate| candidate == index)
                .unwrap_or(0);
            let queue = make("queue")?;
            queue.set_property("max-size-buffers", 0u32);
            queue.set_property("max-size-bytes", 0u32);
            queue.set_property("max-size-time", 2_000_000_000u64);
            let decode = make("decodebin")?;
            let convert = make("audioconvert")?;
            let resample = make("audioresample")?;
            let filter = make("capsfilter")?;
            filter.set_property("caps", &pcm);
            let sink = gst_app::AppSink::builder()
                .sync(false)
                .max_buffers(8)
                .build();
            pipeline
                .add_many([
                    &queue,
                    &decode,
                    &convert,
                    &resample,
                    &filter,
                    sink.upcast_ref(),
                ])
                .map_err(|e| e.to_string())?;
            queue.link(&decode).map_err(|e| e.to_string())?;
            gst::Element::link_many([&convert, &resample, &filter, sink.upcast_ref()])
                .map_err(|e| e.to_string())?;
            let convert_sink = convert.static_pad("sink").ok_or("no converter pad")?;
            decode.connect_pad_added(move |_, pad| {
                if !convert_sink.is_linked() {
                    let _ = pad.link(&convert_sink);
                }
            });
            entries.insert(format!("audio_{ordinal}"), queue);
            sinks.push(StreamSink {
                stream_index: index,
                sink,
            });
        }
        let weak = pipeline.downgrade();
        demux.connect_pad_added(move |_, pad| {
            if let Some(queue) = entries.get(pad.name().as_str()) {
                if let Some(sink_pad) = queue.static_pad("sink") {
                    let _ = pad.link(&sink_pad);
                }
            } else if let Some(pipeline) = weak.upgrade() {
                // Unwanted streams are drained behind their own queue: a sink
                // that prerolls on the demuxer's thread would block the others.
                let (Ok(queue), Ok(discard)) = (
                    gst::ElementFactory::make("queue").build(),
                    gst::ElementFactory::make("fakesink")
                        .property("sync", false)
                        .property("async", false)
                        .build(),
                ) else {
                    return;
                };
                if pipeline.add_many([&queue, &discard]).is_ok() && queue.link(&discard).is_ok() {
                    let _ = queue.sync_state_with_parent();
                    let _ = discard.sync_state_with_parent();
                    if let Some(sink_pad) = queue.static_pad("sink") {
                        let _ = pad.link(&sink_pad);
                    }
                }
            }
        });

        let mut decoder = Self {
            pipeline,
            streams: sinks,
            pending: HashMap::new(),
            ended: HashSet::new(),
            next_stream: 0,
            duration,
        };
        decoder.start()?;
        Ok(decoder)
    }

    /// Prerolls and starts the pipeline.
    fn start(&mut self) -> Result<(), String> {
        let started = self.pipeline.set_state(gst::State::Paused).is_ok()
            && self
                .pipeline
                .state(gst::ClockTime::from_seconds(10))
                .0
                .is_ok();
        if !started {
            return Err(bus_error(&self.pipeline)
                .unwrap_or_else(|| "the audio decoder could not start".into()));
        }
        self.pipeline
            .set_state(gst::State::Playing)
            .map_err(|_| "the audio decoder could not start".to_owned())?;
        Ok(())
    }

    pub fn seek(&mut self, at: Duration) -> Result<(), String> {
        let at = at.min(self.duration);
        self.pending.clear();
        self.ended.clear();
        self.pipeline
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::from_nseconds(at.as_nanos() as u64),
            )
            .map_err(|_| {
                bus_error(&self.pipeline).unwrap_or_else(|| "the audio seek failed".into())
            })?;
        Ok(())
    }

    pub fn next(&mut self, cancel: &AtomicBool) -> Result<Option<PcmChunk>, String> {
        self.next_cancelled(|| cancel.load(Ordering::Relaxed))
    }

    fn next_cancelled(&mut self, cancelled: impl Fn() -> bool) -> Result<Option<PcmChunk>, String> {
        self.read(None, cancelled)
    }

    pub fn next_stream(
        &mut self,
        stream_index: u32,
        cancel: &AtomicBool,
    ) -> Result<Option<PcmChunk>, String> {
        if !self.streams.iter().any(|s| s.stream_index == stream_index) {
            return Err("audio stream is not selected".into());
        }
        self.read(Some(stream_index), || cancel.load(Ordering::Relaxed))
    }

    /// The next chunk of `only`, or of any selected stream when `None`.
    fn read(
        &mut self,
        only: Option<u32>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<PcmChunk>, String> {
        let idle_since = std::time::Instant::now();
        loop {
            if cancelled() {
                return Err(CANCELLED.into());
            }
            let queued = match only {
                Some(index) => Some(index).filter(|i| self.pending.contains_key(i)),
                None => self.pending.keys().next().copied(),
            };
            if let Some(index) = queued {
                let queue = self.pending.get_mut(&index).expect("queued chunk");
                let chunk = queue.pop_front();
                if queue.is_empty() {
                    self.pending.remove(&index);
                }
                if let Some(chunk) = chunk {
                    return Ok(Some(chunk));
                }
            }
            let wanted: Vec<usize> = (0..self.streams.len())
                .filter(|&i| {
                    let index = self.streams[i].stream_index;
                    !self.ended.contains(&index) && only.is_none_or(|only| only == index)
                })
                .collect();
            if wanted.is_empty() {
                return Ok(None);
            }
            // Round robin, so one quiet stream never starves the others.
            let turn = wanted
                .iter()
                .copied()
                .find(|&i| i >= self.next_stream)
                .unwrap_or(wanted[0]);
            self.next_stream = turn + 1;
            let (stream_index, sink) = {
                let stream = &self.streams[turn];
                (stream.stream_index, stream.sink.clone())
            };
            match sink.try_pull_sample(POLL) {
                Some(sample) => {
                    let chunks = chunks_of(stream_index, &sample)?;
                    self.pending.entry(stream_index).or_default().extend(chunks);
                    // A specific stream was requested: also drain the others
                    // so a full queue cannot stall the demuxer.
                    if only.is_some() {
                        self.drain_others(stream_index)?;
                    }
                }
                None if sink.is_eos() => {
                    self.ended.insert(stream_index);
                }
                None => {
                    if let Some(error) = bus_error(&self.pipeline) {
                        return Err(error);
                    }
                    if only.is_some() {
                        self.drain_others(stream_index)?;
                    }
                    if idle_since.elapsed() > STALL {
                        return Err("audio decoder made no progress".into());
                    }
                }
            }
        }
    }

    fn drain_others(&mut self, except: u32) -> Result<(), String> {
        for stream in &self.streams {
            if stream.stream_index == except || self.ended.contains(&stream.stream_index) {
                continue;
            }
            while let Some(sample) = stream.sink.try_pull_sample(gst::ClockTime::ZERO) {
                let chunks = chunks_of(stream.stream_index, &sample)?;
                self.pending
                    .entry(stream.stream_index)
                    .or_default()
                    .extend(chunks);
            }
        }
        Ok(())
    }
}

/// Splits one decoded buffer into chunks of at most [`MAX_FRAMES`] frames.
fn chunks_of(stream_index: u32, sample: &gst::Sample) -> Result<Vec<PcmChunk>, String> {
    let buffer = sample.buffer().ok_or("decoder returned an empty sample")?;
    let map = buffer.map_readable().map_err(|e| e.to_string())?;
    let bytes = map.as_slice();
    if !bytes.len().is_multiple_of(8) {
        return Err("invalid PCM sample".into());
    }
    // Buffer times are raw media times; the segment applies the edit list
    // (AAC priming) and the seek position to get the clip's own timeline.
    let start = buffer
        .pts()
        .map(|pts| {
            sample
                .segment()
                .and_then(|segment| segment.downcast_ref::<gst::ClockTime>())
                .and_then(|segment| segment.to_stream_time(pts))
                .unwrap_or(pts)
        })
        .map_or(0, gst::ClockTime::nseconds);
    let mut out = Vec::new();
    let mut frame = 0usize;
    let frames = bytes.len() / 8;
    while frame < frames {
        let count = (frames - frame).min(MAX_FRAMES);
        let samples = bytes[frame * 8..(frame + count) * 8]
            .chunks_exact(4)
            .map(|b| {
                let value = f32::from_le_bytes(b.try_into().expect("four PCM bytes"));
                if value.is_finite() { value } else { 0.0 }
            })
            .collect();
        let at = u128::from(start) + frame as u128 * 1_000_000_000 / u128::from(SAMPLE_RATE);
        out.push(PcmChunk {
            stream_index,
            timestamp: Duration::from_nanos(at.min(u128::from(u64::MAX)) as u64),
            samples,
        });
        frame += count;
    }
    Ok(out)
}

fn source_frame(at: Duration) -> u64 {
    ((at.as_nanos() * u128::from(SAMPLE_RATE) + 500_000_000) / 1_000_000_000)
        .min(u128::from(u64::MAX)) as u64
}
fn frame_time(frame: u64) -> Duration {
    Duration::from_nanos(
        (u128::from(frame) * 1_000_000_000 / u128::from(SAMPLE_RATE)).min(u128::from(u64::MAX))
            as u64,
    )
}

struct MixTrack {
    decoder: Decoder,
    track: AudioTrack,
    gain: f32,
    chunk: Option<PcmChunk>,
    ended: bool,
}

/// Shared preview/export mixer. All edits are masks in source time; absent
/// samples are silence. Summed gain is clamped once after every track is mixed.
pub struct MixDecoder {
    configuration: Vec<AudioTrack>,
    tracks: Vec<MixTrack>,
    cursor: u64,
    end: u64,
}
impl MixDecoder {
    pub fn open(path: &Path, tracks: &[AudioTrack]) -> Result<Self, String> {
        let actual = discover(path)?;
        if tracks.len() > MAX_TRACKS
            || tracks.iter().enumerate().any(|(index, track)| {
                !actual
                    .iter()
                    .any(|candidate| candidate.stream_index == track.stream_index)
                    || tracks[..index]
                        .iter()
                        .any(|other| other.stream_index == track.stream_index)
            })
        {
            return Err("mix refers to missing or duplicate audio streams".into());
        }
        let info = super::trim::probe(path).map_err(|error| error.to_string())?;
        let audible: Vec<_> = tracks
            .iter()
            .filter(|track| {
                effective_gain(tracks, track.stream_index) > 0.0 && !track.segments.is_empty()
            })
            .map(|track| track.stream_index)
            .collect();
        let configuration = tracks.to_vec();
        // Each decoder selects only its own stream. A sparse track cannot
        // accumulate another track's demux packets inside a shared MF reader.
        let tracks = tracks
            .iter()
            .filter(|track| audible.contains(&track.stream_index))
            .map(|track| {
                Ok(MixTrack {
                    decoder: Decoder::open(path, &[track.stream_index])?,
                    track: track.clone(),
                    gain: effective_gain(tracks, track.stream_index),
                    chunk: None,
                    ended: false,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let end = info
            .duration
            .as_nanos()
            .saturating_mul(u128::from(SAMPLE_RATE))
            .div_ceil(1_000_000_000)
            .min(u128::from(u64::MAX)) as u64;
        Ok(Self {
            configuration,
            tracks,
            cursor: 0,
            end,
        })
    }
    /// Updates linear gains without reopening readers, discarding PCM, or
    /// changing the source cursor. Changes requiring a different decoder set or
    /// source masks return false without modifying the active mix.
    pub fn update_gains(&mut self, tracks: &[AudioTrack]) -> bool {
        if tracks.len() != self.configuration.len()
            || self.configuration.iter().any(|previous| {
                tracks
                    .iter()
                    .find(|track| track.stream_index == previous.stream_index)
                    .is_none_or(|track| track.segments != previous.segments)
            })
        {
            return false;
        }
        let audible: Vec<_> = tracks
            .iter()
            .filter(|track| {
                effective_gain(tracks, track.stream_index) > 0.0 && !track.segments.is_empty()
            })
            .map(|track| track.stream_index)
            .collect();
        if audible.len() != self.tracks.len()
            || self
                .tracks
                .iter()
                .any(|track| !audible.contains(&track.track.stream_index))
        {
            return false;
        }
        for track in &mut self.tracks {
            track.gain = effective_gain(tracks, track.track.stream_index);
        }
        true
    }

    pub fn seek(&mut self, at: Duration) -> Result<(), String> {
        self.cursor = at
            .as_nanos()
            .saturating_mul(u128::from(SAMPLE_RATE))
            .div_ceil(1_000_000_000)
            .min(u128::from(self.end)) as u64;
        for track in &mut self.tracks {
            track.chunk = None;
            track.ended = false;
            track.decoder.seek(frame_time(self.cursor))?;
        }
        Ok(())
    }
    pub fn next(
        &mut self,
        max_frames: usize,
        cancel: &AtomicBool,
    ) -> Result<Option<PcmChunk>, String> {
        if max_frames == 0 {
            return Err("audio block length must be positive".into());
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        if self.cursor >= self.end {
            return Ok(None);
        }
        let frames = (self.end - self.cursor).min(max_frames.min(MAX_FRAMES) as u64) as usize;
        let mut samples = vec![0.0f32; frames * 2];
        for track in &mut self.tracks {
            let mut output = 0usize;
            while output < frames {
                if cancel.load(Ordering::Relaxed) {
                    return Err(CANCELLED.into());
                }
                let at = self.cursor + output as u64;
                if let Some(chunk) = &track.chunk {
                    let start = source_frame(chunk.timestamp);
                    let end = start + chunk.samples.len() as u64 / 2;
                    if end <= at {
                        track.chunk = None;
                        continue;
                    }
                    if start > at {
                        output += (start - at).min((frames - output) as u64) as usize;
                        continue;
                    }
                    let source_offset = (at - start) as usize;
                    let count = (chunk.samples.len() / 2 - source_offset).min(frames - output);
                    for offset in 0..count {
                        if track.track.contains(frame_time(at + offset as u64)) {
                            for channel in 0..2 {
                                samples[(output + offset) * 2 + channel] += chunk.samples
                                    [(source_offset + offset) * 2 + channel]
                                    * track.gain;
                            }
                        }
                    }
                    output += count;
                } else if track.ended {
                    break;
                } else {
                    track.chunk = track.decoder.next(cancel)?;
                    track.ended = track.chunk.is_none();
                }
            }
        }
        for sample in &mut samples {
            *sample = sample.clamp(-1.0, 1.0);
        }
        let chunk = PcmChunk {
            stream_index: u32::MAX,
            timestamp: frame_time(self.cursor),
            samples,
        };
        self.cursor += frames as u64;
        Ok(Some(chunk))
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WaveformBucket {
    pub peak: f32,
    pub rms: f32,
}
#[derive(Clone, Debug)]
pub struct TrackWaveform {
    pub stream_index: u32,
    pub buckets: Vec<WaveformBucket>,
}
#[derive(Clone, Debug)]
pub struct WaveformSet {
    pub duration: Duration,
    pub tracks: Vec<TrackWaveform>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}
impl Fingerprint {
    fn read(path: &Path) -> Result<Self, String> {
        let metadata = std::fs::metadata(path).map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err("the clip file could not be found".into());
        }
        Ok(Self {
            path: canonical_media_path(path)?,
            bytes: metadata.len(),
            modified: metadata.modified().map_err(|error| error.to_string())?,
        })
    }
}
fn canonical_media_path(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize().map_err(|error| error.to_string())
}

type Cache = VecDeque<(Fingerprint, Arc<WaveformSet>)>;
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
static WORKERS: AtomicUsize = AtomicUsize::new(0);
struct Worker;
impl Drop for Worker {
    fn drop(&mut self) {
        WORKERS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Extracts actual peak/RMS buckets once per fingerprint. At most four files and
/// four workers are retained. Zoom only reads these cached source-time buckets.
/// Dropping the receiver cancels before the next PCM read; channel capacity is 2.
pub fn waveform(path: &Path) -> async_channel::Receiver<Result<Arc<WaveformSet>, String>> {
    let (sender, receiver) = async_channel::bounded(2);
    let fingerprint = match Fingerprint::read(path) {
        Ok(value) => value,
        Err(error) => {
            let _ = sender.try_send(Err(error));
            return receiver;
        }
    };
    if let Some(cached) = cached(&fingerprint) {
        let _ = sender.try_send(Ok(cached));
        return receiver;
    }
    if WORKERS
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |workers| {
            (workers < 4).then_some(workers + 1)
        })
        .is_err()
    {
        let _ = sender.try_send(Err("too many active waveform requests".into()));
        return receiver;
    }
    let worker = Worker;
    let error_sender = sender.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("clip-waveforms".into())
        .spawn(move || {
            let _worker = worker;
            if sender.is_closed() {
                return;
            }
            let result = generate(&fingerprint, || sender.is_closed());
            if let Ok(waveform) = &result
                && !sender.is_closed()
            {
                let mut cache = CACHE
                    .get_or_init(|| Mutex::new(VecDeque::new()))
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                cache_store(&mut cache, fingerprint, waveform.clone());
            }
            let _ = sender.send_blocking(result);
        })
    {
        let _ = error_sender.try_send(Err(format!("could not start waveform extraction: {error}")));
    }
    receiver
}
fn cache_store(cache: &mut Cache, fingerprint: Fingerprint, waveform: Arc<WaveformSet>) {
    cache.retain(|(key, _)| key.path != fingerprint.path);
    cache.push_back((fingerprint, waveform));
    while cache.len() > CACHE_FILES {
        cache.pop_front();
    }
}

fn cached(fingerprint: &Fingerprint) -> Option<Arc<WaveformSet>> {
    let mut cache = CACHE
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let index = cache.iter().position(|(key, _)| key == fingerprint)?;
    let entry = cache.remove(index)?;
    let result = entry.1.clone();
    cache.push_back(entry);
    Some(result)
}
#[derive(Clone, Default)]
struct Accumulator {
    peak: f32,
    squares: f64,
    count: u64,
}
fn generate(
    fingerprint: &Fingerprint,
    cancelled: impl Fn() -> bool,
) -> Result<Arc<WaveformSet>, String> {
    let tracks = discover(&fingerprint.path)?;
    let info = super::trim::probe(&fingerprint.path).map_err(|error| error.to_string())?;
    let count = (info.duration.as_secs_f64() * 100.0)
        .ceil()
        .clamp(1.0, MAX_BUCKETS as f64) as usize;
    let mut values = vec![vec![Accumulator::default(); count]; tracks.len()];
    if !tracks.is_empty() {
        let indices: Vec<_> = tracks.iter().map(|track| track.stream_index).collect();
        let mut decoder = Decoder::open(&fingerprint.path, &indices)?;
        loop {
            if cancelled() {
                return Err(CANCELLED.into());
            }
            let Some(chunk) = decoder.next_cancelled(&cancelled)? else {
                break;
            };
            let track_index = indices
                .iter()
                .position(|index| *index == chunk.stream_index)
                .ok_or("unknown waveform stream")?;
            for (offset, frame) in chunk.samples.chunks_exact(2).enumerate() {
                let at = chunk.timestamp.as_nanos()
                    + offset as u128 * 1_000_000_000 / u128::from(SAMPLE_RATE);
                if at >= info.duration.as_nanos() {
                    continue;
                }
                let bucket = (at * count as u128 / info.duration.as_nanos()) as usize;
                let accumulator = &mut values[track_index][bucket];
                for &sample in frame {
                    accumulator.peak = accumulator.peak.max(sample.abs());
                    accumulator.squares += f64::from(sample) * f64::from(sample);
                    accumulator.count += 1;
                }
            }
        }
    }
    if cancelled() {
        return Err(CANCELLED.into());
    }
    if Fingerprint::read(&fingerprint.path)? != *fingerprint {
        return Err("clip changed during waveform extraction".into());
    }
    Ok(Arc::new(WaveformSet {
        duration: info.duration,
        tracks: tracks
            .into_iter()
            .zip(values)
            .map(|(track, values)| TrackWaveform {
                stream_index: track.stream_index,
                buckets: values
                    .into_iter()
                    .map(|value| WaveformBucket {
                        peak: value.peak,
                        rms: if value.count == 0 {
                            0.0
                        } else {
                            (value.squares / value.count as f64).sqrt() as f32
                        },
                    })
                    .collect(),
            })
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::trim::tests::{ffmpeg_clip, temp_dir, write_fake_clip};

    #[test]
    fn waveform_cache_evicts_old_files_and_replaces_changed_identity() {
        let mut cache = Cache::new();
        let empty = Arc::new(WaveformSet {
            duration: Duration::from_secs(1),
            tracks: Vec::new(),
        });
        for index in 0..8 {
            cache_store(
                &mut cache,
                Fingerprint {
                    path: PathBuf::from(format!("{index}.mp4")),
                    bytes: 10,
                    modified: SystemTime::UNIX_EPOCH,
                },
                empty.clone(),
            );
        }
        assert_eq!(cache.len(), CACHE_FILES);
        assert_eq!(cache.front().unwrap().0.path, PathBuf::from("4.mp4"));
        cache_store(
            &mut cache,
            Fingerprint {
                path: PathBuf::from("6.mp4"),
                bytes: 20,
                modified: SystemTime::UNIX_EPOCH,
            },
            empty,
        );
        assert_eq!(cache.len(), CACHE_FILES);
        assert_eq!(cache.back().unwrap().0.bytes, 20);
        assert_eq!(
            cache
                .iter()
                .filter(|(key, _)| key.path == Path::new("6.mp4"))
                .count(),
            1
        );
    }

    #[test]
    fn discovery_keeps_trak_indices_and_names_tracks() {
        let dir = temp_dir("audio-discover");
        let path = dir.join("clip.mp4");
        write_fake_clip(&path, 2, &["Desktop", "", "Microphone"]);
        let tracks = discover(&path).unwrap();
        let found: Vec<_> = tracks
            .iter()
            .map(|t| (t.stream_index, t.label.as_str(), t.channels, t.sample_rate))
            .collect();
        assert_eq!(
            found,
            [
                (1, "Desktop", 2, 48_000),
                (2, "Audio 2", 2, 48_000),
                (3, "Microphone", 2, 48_000)
            ]
        );
        write_fake_clip(&dir.join("one.mp4"), 1, &[""]);
        assert_eq!(
            discover(&dir.join("one.mp4")).unwrap()[0].label,
            "Audio (single stream)"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_corrupt_and_no_audio_have_explicit_results() {
        let dir = temp_dir("audio-invalid");
        assert!(discover(&dir.join("missing.mp4")).is_err());
        let corrupt = dir.join("corrupt.mp4");
        std::fs::write(&corrupt, b"not media").unwrap();
        assert!(discover(&corrupt).is_err());
        let path = dir.join("silent.mp4");
        write_fake_clip(&path, 1, &[]);
        assert!(discover(&path).unwrap().is_empty());
        assert!(Decoder::open(&path, &[1]).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Dominant frequency from zero crossings of the left channel.
    fn frequency(chunks: &[PcmChunk]) -> f64 {
        let left: Vec<f32> = chunks
            .iter()
            .flat_map(|c| c.samples.chunks_exact(2).map(|f| f[0]))
            .collect();
        let crossings = left
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count();
        crossings as f64 * f64::from(SAMPLE_RATE) / left.len() as f64
    }

    fn collect(decoder: &mut Decoder, frames: usize) -> Vec<PcmChunk> {
        let cancel = AtomicBool::new(false);
        let mut chunks = Vec::new();
        let mut got = 0;
        while got < frames {
            let Some(chunk) = decoder.next(&cancel).unwrap() else {
                break;
            };
            got += chunk.samples.len() / 2;
            chunks.push(chunk);
        }
        chunks
    }

    #[test]
    #[ignore = "needs ffmpeg and the GStreamer plugins"]
    fn real_clip_streams_decode_to_their_own_audio_and_seek_accurately() {
        let dir = temp_dir("audio-real");
        let path = dir.join("clip.mp4");
        ffmpeg_clip(&path, 4, 3, false);
        let tracks = discover(&path).unwrap();
        assert_eq!(
            tracks.iter().map(|t| t.stream_index).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        // Tones are 440, 880 and 1320 Hz: every stream must map to its own.
        for (track, hz) in tracks.iter().zip([440.0, 880.0, 1320.0]) {
            let mut decoder = Decoder::open(&path, &[track.stream_index]).unwrap();
            let chunks = collect(&mut decoder, 48_000);
            let found = frequency(&chunks);
            assert!(
                (found - hz).abs() < 15.0,
                "stream {} {found}",
                track.stream_index
            );
            assert!(chunks.iter().all(|c| c.stream_index == track.stream_index));
            assert!(chunks.iter().all(|c| c.samples.len() <= MAX_FRAMES * 2));
        }
        // Decode everything: total length matches the clip, then seek after EOS.
        let mut decoder = Decoder::open(&path, &[1, 3]).unwrap();
        let cancel = AtomicBool::new(false);
        let mut frames = HashMap::new();
        while let Some(chunk) = decoder.next(&cancel).unwrap() {
            *frames.entry(chunk.stream_index).or_insert(0usize) += chunk.samples.len() / 2;
        }
        for (stream, count) in &frames {
            assert!(
                (190_000..=194_000).contains(count),
                "stream {stream}: {count} frames"
            );
        }
        assert_eq!(frames.len(), 2);
        decoder.seek(Duration::from_millis(1500)).unwrap();
        let chunk = decoder.next_stream(3, &cancel).unwrap().unwrap();
        assert!(
            chunk.timestamp.abs_diff(Duration::from_millis(1500)) < Duration::from_millis(25),
            "{:?}",
            chunk.timestamp
        );
        assert!(decoder.next_stream(2, &cancel).is_err());
        assert!(decoder.next(&AtomicBool::new(true)).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "needs ffmpeg and the GStreamer plugins"]
    fn real_clip_waveform_and_mix() {
        let dir = temp_dir("audio-wave");
        let path = dir.join("clip.mp4");
        ffmpeg_clip(&path, 2, 2, false);
        let receiver = waveform(&path);
        assert_eq!(receiver.capacity(), Some(2));
        let first = receiver.recv_blocking().unwrap().unwrap();
        assert_eq!(first.tracks.len(), 2);
        for track in &first.tracks {
            assert!(!track.buckets.is_empty() && track.buckets.len() <= MAX_BUCKETS);
            assert!(
                track
                    .buckets
                    .iter()
                    .skip(2)
                    .all(|b| b.peak > 0.1 && b.rms > 0.05 && b.rms <= b.peak + 0.0001)
            );
        }
        let second = waveform(&path).recv_blocking().unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second));

        let mut tracks = discover(&path).unwrap();
        tracks[1].enabled = false;
        let cancel = AtomicBool::new(false);
        let start = Duration::from_millis(123);
        let mut single = MixDecoder::open(&path, &tracks).unwrap();
        single.seek(start).unwrap();
        let one = single.next(1024, &cancel).unwrap().unwrap();
        assert!(one.timestamp.abs_diff(start) <= Duration::from_micros(21));
        assert!(
            one.samples.iter().any(|v| v.abs() > 0.1),
            "{:?}",
            &one.samples[..16]
        );
        tracks[0].gain_percent = 200;
        let mut double = MixDecoder::open(&path, &tracks).unwrap();
        double.seek(start).unwrap();
        let two = double.next(1024, &cancel).unwrap().unwrap();
        assert!(
            one.samples
                .iter()
                .zip(&two.samples)
                .all(|(a, b)| (a * 2.0 - b).abs() < 0.001)
        );
        tracks[0].segments.clear();
        let mut silent = MixDecoder::open(&path, &tracks).unwrap();
        silent.seek(start).unwrap();
        let silence = silent.next(usize::MAX, &cancel).unwrap().unwrap();
        assert_eq!(silence.samples.len(), MAX_FRAMES * 2);
        assert!(silence.samples.iter().all(|&v| v == 0.0));
        assert!(silent.next(0, &cancel).is_err());
        silent.seek(Duration::from_secs(5)).unwrap();
        assert!(silent.next(100, &cancel).unwrap().is_none());
        std::fs::write(&path, b"changed fingerprint").unwrap();
        assert!(waveform(&path).recv_blocking().unwrap().is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
