//! One capture session on Linux: frames from the screen-cast portal (or a test
//! source) -> pacing -> fixed-rate slots -> hardware H.264 + AAC packets -> the
//! hybrid replay buffer, all driven from the recorder worker thread.
//!
//! It serves both Instant Replay and a manual recording, which differ only in
//! how the buffer is configured and what happens at the end:
//!
//! * a replay keeps the newest configured seconds in RAM and spills older
//!   footage to the SSD cache; a save snapshots it and the export thread
//!   writes the MP4;
//! * a recording keeps everything (RAM budget plus a spill directory next to
//!   the output file) and writes the MP4 from one snapshot when it stops, with
//!   the same writer as a replay clip, so a recording and a clip are the same
//!   kind of file.
//!
//! The logic mirrors the Windows `replay_session`: the video runs on a constant
//! frame grid (a static screen delivers no frames, so empty slots are filled
//! with repeats of the last frame, software skip pictures when the stream
//! allows it), audio is mixed against the shared monotonic clock and rendered
//! up to the end of the video, a stall of the whole process is cut out of every
//! timeline, and "only while a game is in the foreground" pauses encoding.
//!
//! The worker never performs file I/O in steady state; the exceptions are the
//! creation of the SSD cache directory when the first packet arrives and the
//! final export of a manual recording.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use clipper_audio::os::qpc_now_ticks;
use clipper_capture::CaptureSignal;
use clipper_capture::os::{CaptureError, CaptureOptions, CaptureSession, CaptureTarget};
use clipper_core::game::{GameInfo, GameRules, GameWatch, GateChange, is_game};
use clipper_core::pipeline::{FramePacer, RateMeter};
use clipper_core::recording::{
    CaptureSource, GameSettings, RecorderEndpoint, RecordingAudioOptions, RecordingOptions,
    RecordingStats, ReplayOptions, ReplayStatus, SourceKind,
};
use clipper_encoder::backends::gstreamer_vaapi::{EncoderConfig, SubmitOutcome, accepts_dmabuf};
use clipper_platform::os::foreground;
use clipper_replay::EncodedPacket;
use clipper_replay::disk::DiskConfig;
use clipper_replay::error::ReplayError;
use clipper_replay::hybrid::{ReplayBuffer, ReplayConfig, ReplaySnapshot};
use gstreamer as gst;

use crate::linux_encoder::LinuxEncoder;
use crate::log;
use crate::logic::{
    AudioLoss, Counters, Failure, FailureKind, OutputWatchdog, SlotTimeline, clock_shift,
    fit_output_size, repeat_lag_ticks, replay_status, replay_warning, valid_replay_duration,
};
use crate::recording_audio::{
    AudioPlan, AudioReporter, RecordingAudio, replay_labels, watch_default_devices,
};
use crate::track_log::prune_before;

/// Longest wait for a capture/audio wake. Short on purpose: a static screen
/// delivers no frames and the pump itself keeps the timeline moving.
pub(crate) const WAKE_WAIT: Duration = Duration::from_millis(30);
/// Real frames moved per service iteration (keeps audio and commands live).
const MAX_FRAMES_PER_PUMP: usize = 4;
/// Repeated frames submitted per service iteration.
const MAX_REPEATS_PER_PUMP: usize = 16;
/// Longest wait for the first captured frame before the session gives up.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the audio track timeline drops what the buffer no longer holds.
const TIMELINE_PRUNE_INTERVAL: Duration = Duration::from_secs(10);
/// RAM a manual recording keeps before it spills to the SSD.
const RECORDING_MEMORY_BYTES: usize = 128 << 20;
/// Space a manual recording's spill directory may take.
const RECORDING_DISK_BYTES: u64 = 1 << 50;
/// "Everything": a recording asks its snapshot for ten years.
const RECORDING_SPAN: Duration = Duration::from_secs(10 * 365 * 24 * 3600);
/// Longest wait at the end of a recording for the encoder to take the
/// repeats that reach the final frame.
const FINISH_FILL_TIMEOUT: Duration = Duration::from_secs(2);
/// Folder next to a recording's file that holds its temporary SSD segments.
pub(crate) const RECORDING_CACHE_DIR: &str = ".clipuh-recording-cache";

// ----------------------------------------------------------------- frames --

/// One captured picture on the shared clock.
pub(crate) struct Frame {
    pub sample: gst::Sample,
    /// `CLOCK_MONOTONIC` in 100 ns ticks, the audio engine's clock.
    pub timestamp: i64,
}

/// Where frames come from: the portal in the app, a synthetic source in tests.
pub(crate) trait FrameSource {
    fn size(&self) -> (u32, u32);
    /// The newest pending frame, if any.
    fn try_next(&mut self) -> Result<Option<Frame>, Failure>;
    /// Frames the source delivered so far, including superseded ones.
    fn delivered(&self) -> u64;
}

struct PortalSource(CaptureSession);

impl FrameSource for PortalSource {
    fn size(&self) -> (u32, u32) {
        self.0.size()
    }

    fn try_next(&mut self) -> Result<Option<Frame>, Failure> {
        let frame = self
            .0
            .try_next_frame()
            .map_err(|error| capture_failure(&error))?;
        Ok(frame.map(|frame| Frame {
            timestamp: frame.timestamp(),
            sample: frame.into_sample(),
        }))
    }

    fn delivered(&self) -> u64 {
        self.0.frames_delivered()
    }
}

/// Stands in for the source while a finished session winds down.
struct ClosedSource;

impl FrameSource for ClosedSource {
    fn size(&self) -> (u32, u32) {
        (0, 0)
    }

    fn try_next(&mut self) -> Result<Option<Frame>, Failure> {
        Ok(None)
    }

    fn delivered(&self) -> u64 {
        0
    }
}

/// Capture errors: a vanished source is `SourceLost`, a missing portal or a
/// dismissed dialog cannot be fixed by retrying.
pub(crate) fn capture_failure(error: &CaptureError) -> Failure {
    match error {
        CaptureError::SourceUnavailable(_) => {
            Failure::new(FailureKind::SourceLost, error.to_string())
        }
        CaptureError::Unsupported | CaptureError::Cancelled => {
            Failure::new(FailureKind::Configuration, error.to_string())
        }
        CaptureError::Portal(_) | CaptureError::Pipeline(_) => {
            Failure::new(FailureKind::Other, error.to_string())
        }
    }
}

/// Shared between the worker and the capture callbacks.
pub(crate) struct Link {
    wake_tx: SyncSender<()>,
    pub wake: Receiver<()>,
    pub closed: Arc<AtomicBool>,
}

impl Link {
    pub fn new() -> Self {
        let (wake_tx, wake) = sync_channel(1);
        Self {
            wake_tx,
            wake,
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Runs on a GStreamer thread: must never block or allocate much.
    pub fn handler(&self) -> clipper_capture::SignalHandler {
        let wake = self.wake_tx.clone();
        let closed = Arc::clone(&self.closed);
        Box::new(move |signal| {
            if signal == CaptureSignal::SourceClosed {
                closed.store(true, Ordering::Release);
            }
            // Full means a wake is already pending, which is enough.
            let _ = wake.try_send(());
        })
    }
}

/// What the portal start decided about the permission token.
pub(crate) struct Opened {
    pub source: Box<dyn FrameSource>,
    /// The token to store, when it differs from the one passed in.
    pub token_change: Option<Option<String>>,
}

/// Opens the screen-cast portal. A stored token skips the share dialog; when
/// the portal fails with it, the start is repeated once without it, so the
/// dialog appears once instead of the capture failing for good. The newest
/// token the portal granted is reported in [`Opened::token_change`].
pub(crate) fn open_portal(
    source: &CaptureSource,
    token: Option<&str>,
    fps: u32,
    link: &Link,
) -> Result<Opened, Failure> {
    let target = match source.kind {
        SourceKind::Monitor => CaptureTarget::Monitor,
        SourceKind::Window => CaptureTarget::Window,
    };
    let start = |restore_token: Option<String>| {
        CaptureSession::start_with(
            &CaptureOptions {
                target,
                restore_token,
                max_fps: Some(fps),
                // NVENC takes system memory only.
                prefer_dmabuf: accepts_dmabuf(),
                ..CaptureOptions::default()
            },
            link.handler(),
        )
    };
    let session = match start(token.map(str::to_owned)) {
        Ok(session) => session,
        Err(error) if token.is_some() && retry_without_token(&error) => {
            log(format_args!(
                "capture: the stored share permission failed ({error}); asking again"
            ));
            start(None).map_err(|error| capture_failure(&error))?
        }
        Err(error) => return Err(capture_failure(&error)),
    };
    Ok(Opened {
        token_change: token_change(token, session.restore_token()),
        source: Box::new(PortalSource(session)),
    })
}

/// What to tell the settings after a start: `None` when the stored token is
/// still the one to keep, `Some(new)` when it must be replaced by `new` (a
/// fresh grant), `Some(None)` when the stored one was rejected and the portal
/// granted nothing (it must not be offered again).
fn token_change(stored: Option<&str>, granted: Option<&str>) -> Option<Option<String>> {
    (granted != stored).then(|| granted.map(str::to_owned))
}

/// Whether a failed start with a stored token is worth repeating without it:
/// the user did not decline anything and the portal is there.
fn retry_without_token(error: &CaptureError) -> bool {
    matches!(
        error,
        CaptureError::Portal(_) | CaptureError::SourceUnavailable(_) | CaptureError::Pipeline(_)
    )
}

// ---------------------------------------------------------------- session --

/// A real frame waiting for the repeats that fill the slots before it.
struct PendingFrame {
    frame: Frame,
    slot: i64,
}

/// Internal health counters of a session (logged when it stops).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Diagnostics {
    /// Frames the pacer skipped (source faster than the target rate).
    pub pacer_skipped: u64,
    /// Frames discarded because their slot was already filled.
    pub late_discarded: u64,
    /// Audio frames lost to ring overflow or the mixing window.
    pub audio_glitch_frames: u64,
    /// Packets the buffer rejected (timestamps not increasing).
    pub invalid_packets: u64,
    /// Video slots filled with a repeat of the previous frame.
    pub repeated_frames: u64,
    /// Of those, the slots filled with a software skip picture.
    pub skipped_repeats: u64,
    /// Audio packets re-anchored by the mixer and the largest correction.
    pub audio_resyncs: u64,
    pub audio_max_resync_frames: u64,
    /// Stalls of the whole process skipped by rebasing the session clock.
    pub clock_shifts: u64,
}

#[derive(Clone, Debug)]
enum Purpose {
    Replay,
    Recording,
}

/// What a manual recording left behind when it stopped.
pub(crate) struct Finished {
    pub snapshot: Result<ReplaySnapshot, ReplayError>,
    pub loss: AudioLoss,
    pub stats: RecordingStats,
    /// A problem that cost footage (the spill disk failed).
    pub warning: Option<String>,
}

pub(crate) struct Session {
    // Field order is drop order: release the held frames and stop capture
    // first, then the encoder, audio and the buffer.
    pending: Option<PendingFrame>,
    /// Newest frame seen while the replay waits for a game: the picture the
    /// static-scene repeats start from when it resumes.
    held: Option<Frame>,
    capture: Box<dyn FrameSource>,
    encoder: LinuxEncoder,
    /// A replay always has one (silence without sources); a recording only
    /// with sources.
    audio: Option<RecordingAudio>,
    audio_reporter: AudioReporter,
    buffer: Option<ReplayBuffer>,
    purpose: Purpose,
    config: ReplayConfig,
    cache_root: Option<PathBuf>,
    origin: i64,
    pacer: FramePacer,
    meter: RateMeter,
    counters: Counters,
    started: Instant,
    /// Since when the session waits for its first video frame.
    video_wait: Instant,
    last_prune: Instant,
    watch: GameWatch,
    rules: GameRules,
    waiting_since: Option<Instant>,
    announcement: Option<String>,
    timeline: SlotTimeline,
    /// Session time of the first submitted frame.
    video_start: Option<i64>,
    diagnostics: Diagnostics,
    watchdog: OutputWatchdog,
    packets: Vec<EncodedPacket>,
    pub wake: Receiver<()>,
    source_closed: Arc<AtomicBool>,
    encoder_name: String,
}

fn round_up_even(value: u32) -> u32 {
    value.max(2).saturating_add(1) & !1
}

/// Audio is rendered a little behind the video (it can only be mixed once the
/// devices delivered it) and the AAC encoder holds back a frame or two, so a
/// snapshot taken right now would end with video that has no audio yet. The
/// clip ends where the audio does instead, which keeps the tracks the same
/// length to within an AAC frame. `audio_end`: where the audio has been
/// rendered to and where the video started, session time.
pub(crate) fn clip_end(video_end: i64, audio_end: Option<(i64, i64)>) -> i64 {
    /// Encoder latency of the AAC stage: two access units.
    const ENCODER_TAIL: i64 = 2 * clipper_encoder::backends::gstreamer_aac::AAC_FRAME_TICKS;
    match audio_end {
        Some((rendered, video_start)) => {
            let limit = rendered - ENCODER_TAIL;
            // Never cut the clip down to nothing (audio not running yet).
            if limit > video_start + clipper_replay::TICKS_PER_SECOND {
                video_end.min(limit)
            } else {
                video_end
            }
        }
        None => video_end,
    }
}

fn audio_failure(message: String) -> Failure {
    Failure::new(FailureKind::Other, message)
}

impl Session {
    pub fn start_replay(
        link: Link,
        capture: Box<dyn FrameSource>,
        source: &CaptureSource,
        options: &ReplayOptions,
    ) -> Result<Self, Failure> {
        let config = ReplayConfig {
            duration: options.duration,
            memory_limit_bytes: usize::try_from(options.memory_limit_bytes).unwrap_or(usize::MAX),
            disk: options.cache_directory.clone().map(|root| DiskConfig {
                root,
                max_bytes: options.disk_limit_bytes,
            }),
        };
        Self::build(
            link,
            capture,
            source,
            &options.recording,
            Purpose::Replay,
            config,
            None,
            &options.games,
        )
    }

    /// A manual recording: nothing is ever evicted, older footage spills to
    /// `<output directory>/.clipuh-recording-cache`.
    pub fn start_recording(
        link: Link,
        capture: Box<dyn FrameSource>,
        source: &CaptureSource,
        options: &RecordingOptions,
    ) -> Result<Self, Failure> {
        let root = options.output_directory.join(RECORDING_CACHE_DIR);
        let config = ReplayConfig {
            duration: RECORDING_SPAN,
            memory_limit_bytes: RECORDING_MEMORY_BYTES,
            disk: Some(DiskConfig {
                root: root.clone(),
                max_bytes: RECORDING_DISK_BYTES,
            }),
        };
        Self::build(
            link,
            capture,
            source,
            options,
            Purpose::Recording,
            config,
            Some(root),
            &GameSettings::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        link: Link,
        capture: Box<dyn FrameSource>,
        source: &CaptureSource,
        recording: &RecordingOptions,
        purpose: Purpose,
        config: ReplayConfig,
        cache_root: Option<PathBuf>,
        games: &GameSettings,
    ) -> Result<Self, Failure> {
        let Link {
            wake_tx,
            wake,
            closed,
        } = link;
        let watch = GameWatch::new(games.games_only, games.announce);
        let (width, height) = capture.size();
        let (output_width, output_height) =
            fit_output_size((width, height), (recording.width, recording.height));
        let encoder_config = EncoderConfig {
            input_width: round_up_even(width),
            input_height: round_up_even(height),
            output_width,
            output_height,
            fps: recording.fps,
            bitrate_mbps: recording.bitrate_mbps,
            profile: recording.profile,
        };
        // The track topology is fixed per session. A replay always encodes
        // the mix plus the reserve tracks, whatever the sources are; a
        // recording the tracks its plan resolved to.
        let plan = AudioPlan::for_session(&recording.audio, Some(source));
        let audio_reporter = AudioReporter::new(plan.idle_states());
        let labels = match purpose {
            Purpose::Replay => replay_labels(),
            Purpose::Recording => plan.labels(),
        };
        let encoder = LinuxEncoder::create(&encoder_config, &labels)?;
        let encoder_name = encoder.name().to_owned();
        log(format_args!(
            "session: encoder {encoder_name}; repeated video slots: {}",
            encoder.skip_unavailable_reason().map_or_else(
                || "software skip pictures".to_owned(),
                |why| format!("hardware re-encode ({why})")
            )
        ));

        // Expensive resources first, then the audio capture: starting it
        // earlier would only fill its rings while the encoder is created.
        let audio = match purpose {
            Purpose::Replay => {
                let defaults = watch_default_devices(wake_tx.clone());
                Some(RecordingAudio::start_replay(plan, wake_tx, defaults).map_err(audio_failure)?)
            }
            Purpose::Recording => {
                let mut audio =
                    RecordingAudio::start(plan, wake_tx, false).map_err(audio_failure)?;
                // From here on a device that goes away costs silence and a
                // report, never the recording.
                if let Some(audio) = &mut audio {
                    audio.set_tolerant(true);
                }
                audio
            }
        };
        let origin = audio
            .as_ref()
            .map_or_else(qpc_now_ticks, RecordingAudio::origin);
        let pacer = FramePacer::with_origin(recording.fps, origin);
        let interval = pacer.interval();
        Ok(Self {
            pending: None,
            held: None,
            capture,
            encoder,
            audio,
            audio_reporter,
            buffer: None,
            purpose,
            config,
            cache_root,
            origin,
            pacer,
            meter: RateMeter::new(),
            counters: Counters::default(),
            started: Instant::now(),
            video_wait: Instant::now(),
            last_prune: Instant::now(),
            waiting_since: watch.waiting().then(Instant::now),
            watch,
            rules: GameRules::from_names(&games.executables),
            announcement: None,
            timeline: SlotTimeline::new(interval),
            video_start: None,
            diagnostics: Diagnostics::default(),
            watchdog: OutputWatchdog::default(),
            packets: Vec::with_capacity(64),
            wake,
            source_closed: closed,
            encoder_name,
        })
    }

    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    pub fn is_replay(&self) -> bool {
        matches!(self.purpose, Purpose::Replay)
    }

    /// Applies a new replay length live. Returns `false` for an invalid one.
    pub fn set_duration(&mut self, duration: Duration) -> bool {
        if !self.is_replay() || !valid_replay_duration(duration) {
            return false;
        }
        self.config.duration = duration;
        if let Some(buffer) = &mut self.buffer {
            buffer.set_duration(duration);
        }
        true
    }

    /// Applies the game detection settings live. Turning "only while a game is
    /// in the foreground" off resumes a waiting replay at once.
    pub fn set_games(&mut self, games: &GameSettings) -> Result<(), Failure> {
        self.rules = GameRules::from_names(&games.executables);
        match self.watch.configure(games.games_only, games.announce) {
            Some(GateChange::Resume) => self.leave_waiting(),
            _ => Ok(()),
        }
    }

    /// "Only while a game is in the foreground" is on and no game is.
    pub fn waiting_for_game(&self) -> bool {
        self.watch.waiting()
    }

    /// The game to announce with a notice, once.
    pub fn take_announcement(&mut self) -> Option<String> {
        self.announcement.take()
    }

    pub fn set_audio_gain(&mut self, source: u32, gain_percent: u16) {
        if let Some(audio) = &mut self.audio {
            audio.set_gain(source, gain_percent);
        }
    }

    pub fn set_audio_noise_gate(
        &mut self,
        source: u32,
        settings: clipper_core::recording::NoiseGateSettings,
    ) {
        if let Some(audio) = &mut self.audio {
            audio.set_noise_gate(source, settings);
        }
    }

    /// Applies changed audio sources live (replay only: the track list of a
    /// recording's file cannot change while it is written).
    pub fn reconfigure_audio(&mut self, options: &RecordingAudioOptions) {
        if self.is_replay()
            && let Some(audio) = &mut self.audio
        {
            audio.reconfigure(options);
        }
    }

    /// Source statuses and levels for the UI.
    pub fn report_audio(&mut self, endpoint: &RecorderEndpoint) {
        self.audio_reporter.report(endpoint, self.audio.as_mut());
    }

    pub fn source_closed(&self) -> bool {
        self.source_closed.load(Ordering::Acquire)
    }

    /// `true` about once per second.
    pub fn status_due(&mut self) -> bool {
        self.meter
            .update(self.started.elapsed(), Duration::from_secs(1))
    }

    pub fn stats(&self) -> RecordingStats {
        self.counters
            .snapshot(self.started.elapsed(), self.meter.rate())
    }

    pub fn status(&self, exports_in_flight: usize) -> ReplayStatus {
        let buffer = self.buffer.as_ref().map(ReplayBuffer::stats);
        let mut status = replay_status(
            buffer.as_ref(),
            self.config.duration,
            exports_in_flight,
            self.stats(),
        );
        status.waiting_for_game = self.watch.waiting();
        status.warning = replay_warning(
            status.warning.as_deref(),
            self.video_start.is_none() && !self.watch.waiting(),
            self.diagnostics().audio_glitch_frames,
            self.diagnostics.invalid_packets,
        );
        status
    }

    pub fn diagnostics(&self) -> Diagnostics {
        let (glitched, resync) = self.audio.as_ref().map_or_else(Default::default, |audio| {
            (audio.glitched_frames(), audio.resync_stats())
        });
        Diagnostics {
            audio_glitch_frames: glitched,
            audio_resyncs: resync.count,
            audio_max_resync_frames: resync.max_frames,
            skipped_repeats: self.encoder.skip_stats().skipped,
            ..self.diagnostics
        }
    }

    /// Frames the source delivered so far, before pacing.
    pub fn capture_delivered(&self) -> u64 {
        self.capture.delivered()
    }

    /// Cheap snapshot of the configured duration; no file I/O. It carries the
    /// audio track timeline, so the clip writes only the tracks that were used
    /// in it, under their owners' names.
    pub fn snapshot(&mut self) -> Result<ReplaySnapshot, ReplayError> {
        let duration = self.config.duration;
        let timeline = self
            .audio
            .as_ref()
            .and_then(RecordingAudio::timeline)
            .unwrap_or_default();
        let audio_end = self
            .audio
            .as_ref()
            .map(RecordingAudio::position_ticks)
            .zip(self.video_start);
        match &mut self.buffer {
            Some(buffer) => buffer.snapshot(duration).map(|mut snapshot| {
                snapshot.end_pts = clip_end(snapshot.end_pts, audio_end);
                snapshot.with_timeline(timeline)
            }),
            None => Err(ReplayError::NotReady),
        }
    }

    /// Drops audio track timeline entries older than the buffered footage.
    fn prune_timeline(&mut self) {
        if self.last_prune.elapsed() < TIMELINE_PRUNE_INTERVAL {
            return;
        }
        self.last_prune = Instant::now();
        let Some(buffer) = &self.buffer else {
            return;
        };
        let before = prune_before(self.timeline.end_ticks(), buffer.stats().buffered);
        if let Some(audio) = &mut self.audio {
            audio.prune(before);
        }
    }

    /// Skips a stall of the whole process (sleep/resume, a suspended process)
    /// instead of ending the session: the real time that passed without the
    /// recorder running is cut out of the timelines by one shift, so the
    /// footage before and after joins seamlessly. Must run before new frames
    /// are taken, and only once the video has started.
    fn skip_stall(&mut self) -> Result<(), Failure> {
        if self.video_start.is_none() {
            return Ok(());
        }
        let end = self.timeline.end_ticks();
        let now = qpc_now_ticks() - self.origin;
        let Some(shift) = clock_shift(now, end) else {
            return Ok(());
        };
        self.shift_clock(end, shift)
    }

    /// Cuts `shift` ticks of real time out of every timeline; `end` is where
    /// the video timeline stands.
    fn shift_clock(&mut self, end: i64, shift: i64) -> Result<(), Failure> {
        // A frame waiting for its slot was captured before the stall.
        if self.pending.take().is_some() {
            self.counters.dropped += 1;
        }
        let audio = match &mut self.audio {
            Some(audio) => audio.rebase(&mut self.encoder, end, shift),
            None => Ok(()),
        };
        self.origin += shift;
        self.pacer.rebase(shift);
        self.diagnostics.clock_shifts += 1;
        log(format_args!(
            "session: clock stalled for {:.1} s; skipped (shift {})",
            shift as f64 / 10_000_000.0,
            self.diagnostics.clock_shifts
        ));
        audio.map_err(audio_failure)
    }

    /// One bounded service step: frames, repeated frames, audio, packets.
    pub fn pump(&mut self) -> Result<(), Failure> {
        self.follow_foreground()?;
        if self.watch.waiting() {
            return self.pump_waiting();
        }
        self.skip_stall()?;
        // Cheap while nothing changed; a changed default device replans the
        // sources here, never in a callback and never on a query.
        if let Some(audio) = &mut self.audio {
            audio.follow_default_devices();
        }
        let interval = self.pacer.interval();
        if self.video_start.is_none()
            && !self.encoder.has_frame()
            && self.pending.is_none()
            && self.video_wait.elapsed() > FIRST_FRAME_TIMEOUT
        {
            return Err(Failure::new(
                FailureKind::Other,
                "the capture source delivered no frames",
            ));
        }
        let mut repeats_left = MAX_REPEATS_PER_PUMP;
        let mut pulled = 0;
        loop {
            if self.pending.is_none() {
                if pulled >= MAX_FRAMES_PER_PUMP {
                    break;
                }
                let Some(frame) = self.capture.try_next()? else {
                    break;
                };
                pulled += 1;
                self.counters.captured += 1;
                let Some(sample_time) = self.pacer.accept(frame.timestamp) else {
                    self.diagnostics.pacer_skipped += 1;
                    // Before the shared origin (an initial frame delivered
                    // while audio was starting): keep it as the repeat source
                    // so a static screen still produces video.
                    if !self.encoder.has_frame() {
                        self.encoder.stage(&frame.sample)?;
                    }
                    continue;
                };
                let slot = self.timeline.slot_of(sample_time);
                if self.timeline.is_late(slot) {
                    // Its slot is taken (a repeat or an earlier frame).
                    self.diagnostics.late_discarded += 1;
                    continue;
                }
                self.pending = Some(PendingFrame { frame, slot });
            }
            if !self.flush_pending(interval, &mut repeats_left)? {
                break;
            }
        }

        self.fill_static_scene(interval, &mut repeats_left)?;

        let result = match &mut self.audio {
            None => Ok(()),
            // No video to align with yet: keep the capture rings empty.
            Some(audio) if self.video_start.is_none() => audio.discard(),
            Some(audio) => audio.pump(&mut self.encoder, false, self.timeline.end_ticks()),
        };
        result.map_err(audio_failure)?;
        if self.video_start.is_some() {
            // Video is due from now on, so output must follow.
            self.watchdog.expect_output(Instant::now());
        }
        self.drain_packets()?;
        self.prune_timeline();
        if self.watchdog.stalled(Instant::now()) {
            return Err(Failure::new(
                FailureKind::EncoderFailure,
                "the video encoder stopped producing output",
            ));
        }
        Ok(())
    }

    /// Looks at the foreground window now and then ("only while a game is in
    /// the foreground", the game notice) and acts on what it finds.
    fn follow_foreground(&mut self) -> Result<(), Failure> {
        let now = Instant::now();
        if !self.watch.poll_due(now) {
            return Ok(());
        }
        let window = foreground::foreground_window();
        let found = is_game(
            window.as_ref(),
            foreground::notification_state(),
            &self.rules,
        );
        let game = window.as_ref().filter(|_| found).map(GameInfo::of);
        let seen = self.watch.observe(now, game.as_ref());
        match seen.change {
            Some(GateChange::Pause) => self.enter_waiting()?,
            Some(GateChange::Resume) => self.leave_waiting()?,
            None => {}
        }
        if let Some(name) = seen.announce {
            log(format_args!("session: clipping {name}"));
            self.announcement = Some(name);
        }
        Ok(())
    }

    /// No game for long enough: stop encoding. Capture, encoder and buffer
    /// stay; what the buffer holds can still be saved.
    fn enter_waiting(&mut self) -> Result<(), Failure> {
        log(format_args!("session: no game in the foreground; waiting"));
        // A frame waiting for its slot is not worth a late encoder submit.
        self.pending = None;
        if self.video_start.is_some()
            && let Some(audio) = &mut self.audio
        {
            // Render the audio up to the end of the video; the rest is not
            // recorded: from here on audio is read and thrown away.
            audio
                .pump(&mut self.encoder, false, self.timeline.end_ticks())
                .map_err(audio_failure)?;
        }
        // Nothing is submitted any more, so no output is due.
        self.watchdog.output();
        self.waiting_since = Some(Instant::now());
        Ok(())
    }

    /// A game is there: encode again, seamlessly. The real time that passed is
    /// cut out of every timeline exactly like a stalled process, and the first
    /// new frame is a keyframe. A pause as long as the replay length would
    /// have pushed all old footage out of the buffer anyway: it starts over.
    fn leave_waiting(&mut self) -> Result<(), Failure> {
        let waited = self
            .waiting_since
            .take()
            .map_or(Duration::ZERO, |since| since.elapsed());
        log(format_args!(
            "session: a game is in the foreground; recording again after {:.1} s",
            waited.as_secs_f64()
        ));
        self.video_wait = Instant::now();
        if let Some(frame) = self.held.take() {
            // The picture repeats start from must be the current one, not the
            // one from before the pause.
            self.encoder.stage(&frame.sample)?;
        }
        if waited >= self.config.duration && self.buffer.take().is_some() {
            log(format_args!(
                "session: old footage is older than the replay length; the buffer starts over"
            ));
        }
        let now = qpc_now_ticks() - self.origin;
        let end = self.timeline.end_ticks();
        if now > end {
            self.shift_clock(end, now - end)?;
        }
        self.encoder.request_keyframe();
        Ok(())
    }

    /// One service step while the session waits for a game: nothing is
    /// encoded. Capture frames and audio are read and thrown away so nothing
    /// backs up; the encoder's last packets still reach the buffer.
    fn pump_waiting(&mut self) -> Result<(), Failure> {
        if let Some(audio) = &mut self.audio {
            audio.follow_default_devices();
        }
        // The newest frame only (capture drops the superseded ones).
        if let Some(frame) = self.capture.try_next()? {
            self.counters.captured += 1;
            self.held = Some(frame);
        }
        if let Some(audio) = &mut self.audio {
            audio.discard().map_err(audio_failure)?;
        }
        self.drain_packets()?;
        self.prune_timeline();
        Ok(())
    }

    /// Starts the video (and audio) timeline at `slot`.
    fn begin_video(&mut self, slot: i64) {
        if self.timeline.started() {
            return;
        }
        self.timeline.begin(slot);
        let start = self.timeline.time_of(slot);
        self.video_start = Some(start);
        if let Some(audio) = &mut self.audio {
            audio.start_at(self.origin + start);
        }
    }

    /// Submits the held real frame once the slots before it are filled with
    /// repeats. `Ok(false)`: out of budget or the encoder is busy, the frame
    /// stays pending for the next iteration.
    fn flush_pending(&mut self, interval: i64, repeats_left: &mut usize) -> Result<bool, Failure> {
        let Some(pending) = self.pending.take() else {
            return Ok(true);
        };
        let slot = pending.slot;
        if self.timeline.is_late(slot) {
            self.diagnostics.late_discarded += 1;
            return Ok(true);
        }
        if !self.timeline.started() {
            // A remembered pre-origin frame lets the video start at 0.
            self.begin_video(if self.encoder.has_frame() { 0 } else { slot });
        }
        while self.timeline.next() < slot {
            if *repeats_left == 0 || !self.submit_repeat(interval)? {
                self.pending = Some(pending);
                return Ok(false);
            }
            *repeats_left -= 1;
        }
        let outcome =
            self.encoder
                .submit(&pending.frame.sample, self.timeline.time_of(slot), interval)?;
        match outcome {
            SubmitOutcome::Submitted => {
                self.counters.encoded += 1;
                self.meter.record();
                // The encoder keeps this frame as the source of repeats.
                self.timeline.advance();
            }
            // The slot stays empty; the static-scene fill repeats the last
            // frame there.
            SubmitOutcome::Dropped => self.counters.dropped += 1,
        }
        Ok(true)
    }

    /// Fills the next slot with the last frame. `Ok(false)` when the encoder
    /// is busy.
    fn submit_repeat(&mut self, interval: i64) -> Result<bool, Failure> {
        if !self.encoder.has_frame() {
            // Nothing to repeat (cannot happen once video started).
            self.timeline.advance();
            return Ok(true);
        }
        let time = self.timeline.time_of(self.timeline.next());
        match self.encoder.submit_repeat(time, interval)? {
            SubmitOutcome::Submitted => {
                self.counters.encoded += 1;
                self.diagnostics.repeated_frames += 1;
                self.meter.record();
                self.timeline.advance();
                Ok(true)
            }
            SubmitOutcome::Dropped => Ok(false),
        }
    }

    /// Re-submits the last frame while the source is silent, up to real time
    /// minus a small lag, so the timeline keeps moving at the frame rate.
    fn fill_static_scene(
        &mut self,
        interval: i64,
        repeats_left: &mut usize,
    ) -> Result<(), Failure> {
        let now = qpc_now_ticks() - self.origin;
        if self.pending.is_some() || !self.encoder.has_frame() {
            return Ok(());
        }
        let due = now - repeat_lag_ticks(interval);
        while *repeats_left > 0 {
            if self.timeline.end_ticks() + interval > due {
                break;
            }
            self.begin_video(0);
            if !self.submit_repeat(interval)? {
                break;
            }
            *repeats_left -= 1;
        }
        Ok(())
    }

    fn drain_packets(&mut self) -> Result<(), Failure> {
        self.encoder.poll(&mut self.packets)?;
        self.push_packets()
    }

    /// Moves `self.packets` into the buffer, creating it with the first ones.
    fn push_packets(&mut self) -> Result<(), Failure> {
        if self.packets.is_empty() {
            return Ok(());
        }
        if self.packets.iter().any(|packet| packet.track == 0) {
            self.watchdog.output();
        }
        if self.buffer.is_none() {
            let buffer = ReplayBuffer::new(self.config.clone(), self.encoder.layout().clone())
                .map_err(|error| Failure::new(FailureKind::Other, error.to_string()))?;
            self.buffer = Some(buffer);
        }
        let Some(buffer) = self.buffer.as_mut() else {
            return Ok(());
        };
        for packet in self.packets.drain(..) {
            match buffer.push(packet) {
                Ok(()) => {}
                // Timestamps not increasing: lose this packet, keep recording.
                Err(ReplayError::Invalid(_)) => self.diagnostics.invalid_packets += 1,
                Err(error) => return Err(Failure::new(FailureKind::Other, error.to_string())),
            }
        }
        Ok(())
    }

    /// Ends a manual recording: stops the source, fills the video up to now,
    /// renders the audio up to the end of the video, drains both encoders and
    /// returns the snapshot of everything that was recorded. A failing step
    /// does not lose the footage already in the buffer; it is reported with it.
    pub fn finish_recording(&mut self) -> Finished {
        self.pending = None;
        self.held = None;
        self.capture = Box::new(ClosedSource);
        let mut problem = None;
        let mut note = |failure: Failure| {
            log(format_args!("recording: {}", failure.detail));
            problem.get_or_insert(failure.message());
        };
        if let Err(failure) = self.skip_stall() {
            note(failure);
        }
        if let Err(failure) = self.fill_to_now() {
            note(failure);
        }
        let end = self.timeline.end_ticks();
        let audio_error = match &mut self.audio {
            Some(audio) if self.video_start.is_some() => {
                audio.pump(&mut self.encoder, true, end).err()
            }
            _ => None,
        };
        let loss = self
            .audio
            .as_ref()
            .map_or_else(AudioLoss::default, |audio| audio.loss(audio_error));
        let mut finishing = || -> Result<(), Failure> {
            self.encoder.poll(&mut self.packets)?;
            self.encoder.finish(&mut self.packets)?;
            self.push_packets()
        };
        if let Err(failure) = finishing() {
            note(failure);
        }
        let stats = self.stats();
        let dropped = self
            .buffer
            .as_ref()
            .map_or(0, |buffer| buffer.stats().dropped_gops);
        let warning = problem.or_else(|| {
            (dropped > 0).then(|| {
                format!("the recording is incomplete: {dropped} part(s) were lost (disk full?)")
            })
        });
        let snapshot = match &mut self.buffer {
            Some(buffer) => buffer.snapshot(RECORDING_SPAN),
            None => Err(ReplayError::NotReady),
        };
        Finished {
            snapshot: snapshot.map(|snapshot| snapshot.with_timeline(Default::default())),
            loss,
            stats,
            warning,
        }
    }

    /// Fills the video with repeats up to now, so the file ends where the
    /// user stopped it (bounded: the encoder may need time for each).
    fn fill_to_now(&mut self) -> Result<(), Failure> {
        if !self.timeline.started() || !self.encoder.has_frame() {
            return Ok(());
        }
        let interval = self.pacer.interval();
        let target = qpc_now_ticks() - self.origin;
        let deadline = Instant::now() + FINISH_FILL_TIMEOUT;
        while self.timeline.end_ticks() + interval <= target {
            if self.submit_repeat(interval)? {
                continue;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
            self.drain_packets()?;
        }
        Ok(())
    }

    /// Removes the temporary spill folder of a recording (best effort).
    pub fn clean_up(&mut self) {
        self.buffer = None;
        if let Some(root) = self.cache_root.take() {
            // Only succeeds when the folder is empty: never touches anything
            // another session might own.
            let _ = std::fs::remove_dir(root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_up_to_even() {
        assert_eq!(round_up_even(1920), 1920);
        assert_eq!(round_up_even(1081), 1082);
        assert_eq!(round_up_even(0), 2);
        assert_eq!(round_up_even(u32::MAX), u32::MAX - 1);
    }

    #[test]
    fn capture_errors_are_classified_for_the_user() {
        let lost = capture_failure(&CaptureError::SourceUnavailable("gone".into()));
        assert_eq!(lost.kind, FailureKind::SourceLost);
        let none = capture_failure(&CaptureError::Unsupported);
        assert_eq!(none.kind, FailureKind::Configuration);
        let cancelled = capture_failure(&CaptureError::Cancelled);
        assert_eq!(cancelled.kind, FailureKind::Configuration);
        assert_eq!(cancelled.message(), "screen capture was cancelled");
        let portal = capture_failure(&CaptureError::Portal("dbus".into()));
        assert_eq!(portal.kind, FailureKind::Other);
    }

    #[test]
    fn a_clip_ends_where_its_audio_does() {
        let second = clipper_replay::TICKS_PER_SECOND;
        let tail = 2 * clipper_encoder::backends::gstreamer_aac::AAC_FRAME_TICKS;
        // Audio trails the video by 100 ms: the clip is cut by the tail too.
        let video_end = 10 * second;
        let rendered = video_end - 1_000_000;
        assert_eq!(clip_end(video_end, Some((rendered, 0))), rendered - tail);
        // Audio ahead of the video changes nothing.
        assert_eq!(
            clip_end(video_end, Some((video_end + second, 0))),
            video_end
        );
        // No audio, or audio that only just started: the video decides.
        assert_eq!(clip_end(video_end, None), video_end);
        assert_eq!(clip_end(video_end, Some((second / 2, 0))), video_end);
        assert_eq!(
            clip_end(video_end, Some((video_end - 1_000_000, 9 * second))),
            video_end
        );
    }

    #[test]
    fn the_stored_token_follows_what_the_portal_grants() {
        // First start: no token yet, the dialog grants one.
        assert_eq!(token_change(None, Some("a")), Some(Some("a".to_owned())));
        // Later start with the stored token: unchanged, nothing to store.
        assert_eq!(token_change(Some("a"), Some("a")), None);
        // The portal rotates tokens: always keep the newest.
        assert_eq!(
            token_change(Some("a"), Some("b")),
            Some(Some("b".to_owned()))
        );
        // A rejected token and a portal that grants none: forget it.
        assert_eq!(token_change(Some("a"), None), Some(None));
        assert_eq!(token_change(None, None), None);
    }

    #[test]
    fn a_dismissed_dialog_is_not_retried_but_a_broken_token_is() {
        assert!(!retry_without_token(&CaptureError::Cancelled));
        assert!(!retry_without_token(&CaptureError::Unsupported));
        assert!(retry_without_token(&CaptureError::Portal("x".into())));
        assert!(retry_without_token(&CaptureError::SourceUnavailable(
            "x".into()
        )));
        assert!(retry_without_token(&CaptureError::Pipeline("x".into())));
    }

    #[test]
    fn the_link_handler_wakes_and_flags_a_closed_source() {
        let link = Link::new();
        let handler = link.handler();
        handler(CaptureSignal::FrameArrived);
        assert!(link.wake.try_recv().is_ok());
        assert!(!link.closed.load(Ordering::Acquire));
        // A second signal while one is pending must not block.
        handler(CaptureSignal::FrameArrived);
        handler(CaptureSignal::SourceClosed);
        assert!(link.closed.load(Ordering::Acquire));
    }
}
