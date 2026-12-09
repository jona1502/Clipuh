//! Instant replay session: WGC capture -> pacing -> packet encoder -> hybrid
//! replay buffer, all driven from the recorder worker thread.
//!
//! The worker never performs file I/O in steady state. The only exception is
//! `ReplayBuffer::new`, which creates the SSD session directory once when the
//! first packet defines the layout. Spilling to the SSD runs on the buffer's
//! own spill thread; clip folders, names and files are handled by the exporter
//! thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

use clipper_capture::windows::{CaptureError, CaptureSession, CapturedFrame};
use clipper_core::game::{GameInfo, GameRules, GameWatch, GateChange, is_game};
use clipper_core::pipeline::{FramePacer, RateMeter};
use clipper_core::recording::{
    CaptureSource, GameSettings, RecorderEndpoint, ReplayOptions, ReplayStatus,
};
use clipper_encoder::backends::media_foundation::{
    EncoderConfig, EncoderError, MediaFoundation, SubmitOutcome,
};
use clipper_encoder::backends::packet_encoder::PacketEncoder;
use clipper_platform::windows::D3DContext;
use clipper_platform::windows::foreground;
use clipper_replay::EncodedPacket;
use clipper_replay::disk::DiskConfig;
use clipper_replay::error::ReplayError;
use clipper_replay::hybrid::{ReplayBuffer, ReplayConfig, ReplaySnapshot};

use crate::log;
use crate::logic::{
    Counters, Failure, FailureKind, OutputWatchdog, SlotTimeline, clock_shift, fit_output_size,
    repeat_lag_ticks, replay_status, replay_warning, valid_replay_duration,
};
use crate::recording_audio::{
    AudioPlan, AudioReporter, RecordingAudio, replay_labels, watch_default_devices,
};
use crate::track_log::prune_before;
use crate::windows_worker::{encoder_message, round_up_even, signal_handler};

/// Longest wait for a capture/audio wake. Short on purpose: on a static scene
/// WGC is silent and the pump itself must keep the 60 fps timeline moving.
pub const WAKE_WAIT: Duration = Duration::from_millis(30);
// A change of the default audio devices wakes the session through its wake
// channel, and is picked up by the next step in any case: this wait is what
// bounds the delay if that wake is lost.
const _: () = assert!(WAKE_WAIT.as_millis() <= 50);
/// Real frames moved per service iteration (keeps audio and commands live).
const MAX_FRAMES_PER_PUMP: usize = 4;
/// Repeated frames submitted per service iteration.
const MAX_REPEATS_PER_PUMP: usize = 16;
/// Longest wait for the first captured frame before the session gives up.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the audio track timeline drops what the buffer no longer holds.
const TIMELINE_PRUNE_INTERVAL: Duration = Duration::from_secs(10);
/// Capture rate while the replay waits for a game: the frames are thrown away,
/// so WGC only has to keep the newest one fresh.
const WAITING_CAPTURE_FPS: u32 = 2;

/// A real frame waiting for the repeats that fill the slots before it.
struct PendingFrame {
    frame: CapturedFrame,
    slot: i64,
}

/// Capture errors: a vanished source is `SourceLost`; Windows errors are
/// classified by HRESULT (device removal) and are otherwise not retried.
pub(crate) fn capture_failure(error: &CaptureError) -> Failure {
    match error {
        CaptureError::SourceUnavailable(_) => {
            Failure::new(FailureKind::SourceLost, error.to_string())
        }
        CaptureError::Unsupported => Failure::new(FailureKind::Configuration, error.to_string()),
        CaptureError::Windows(win) => {
            Failure::from_code(FailureKind::Other, win.code().0 as u32, error.to_string())
        }
    }
}

/// Encoder errors: settings the hardware rejects are `Configuration`; Windows
/// errors are `EncoderFailure` unless the HRESULT says the device was lost.
pub(crate) fn encoder_failure(error: &EncoderError) -> Failure {
    match error {
        EncoderError::Windows(win) => Failure::from_code(
            FailureKind::EncoderFailure,
            win.code().0 as u32,
            encoder_message(error),
        ),
        _ => Failure::new(FailureKind::Configuration, encoder_message(error)),
    }
}

fn other_failure(message: impl Into<String>) -> Failure {
    Failure::new(FailureKind::Other, message)
}

/// Internal health counters of a session (logged when it stops).
#[derive(Clone, Copy, Debug, Default)]
pub struct ReplayDiagnostics {
    /// Frames the pacer skipped (source faster than the target rate).
    pub pacer_skipped: u64,
    /// Frames discarded because their slot was already filled.
    pub late_discarded: u64,
    /// Audio frames lost to ring overflow or the mixing window.
    pub audio_glitch_frames: u64,
    /// Packets the buffer rejected (timestamps not increasing).
    pub invalid_packets: u64,
    /// Video slots filled with a repeat of the previous frame (static scene,
    /// dropped or late capture frames).
    pub repeated_frames: u64,
    /// Of those, the slots filled with a software skip picture (no encoder
    /// work); the rest went through the hardware encoder again.
    pub skipped_repeats: u64,
    /// Audio packets re-anchored to their QPC time by the mixer (drift or
    /// discontinuity) and the largest such correction in 48 kHz frames.
    pub audio_resyncs: u64,
    pub audio_max_resync_frames: u64,
    /// Stalls of the whole process (sleep/resume, a suspended process, a
    /// blocked recorder thread) skipped by rebasing the session clock.
    pub clock_shifts: u64,
}

pub struct ReplaySession {
    // Field order is drop order: release the held frame and stop capture
    // first, then the encoder, audio and the buffer, and the device last.
    pending: Option<PendingFrame>,
    /// Newest frame seen while the replay waits for a game: the picture the
    /// static-scene repeats start from when it resumes.
    held: Option<CapturedFrame>,
    capture: CaptureSession,
    encoder: PacketEncoder,
    /// Always present: a replay without sources encodes silence and gains
    /// its first source live, so every step may feed the audio.
    audio: RecordingAudio,
    audio_reporter: AudioReporter,
    buffer: Option<ReplayBuffer>,
    /// Keeps the device alive until everything above is released.
    _d3d: D3DContext,
    config: ReplayConfig,
    origin: i64,
    fps: u32,
    pacer: FramePacer,
    meter: RateMeter,
    counters: Counters,
    started: Instant,
    /// Since when the session waits for its first video frame (restarted
    /// when a replay that waited for a game from the start resumes).
    video_wait: Instant,
    last_prune: Instant,
    /// "Only while a game is in the foreground" and the game notice.
    watch: GameWatch,
    rules: GameRules,
    /// Since when the replay waits for a game.
    waiting_since: Option<Instant>,
    /// A game to announce, taken by the worker.
    announcement: Option<String>,
    /// Constant frame rate grid of the video.
    timeline: SlotTimeline,
    /// Session time of the first submitted frame.
    video_start: Option<i64>,
    diagnostics: ReplayDiagnostics,
    /// Detects an encoder that silently stops producing video.
    watchdog: OutputWatchdog,
    packets: Vec<EncodedPacket>,
    pub wake: Receiver<()>,
    source_closed: Arc<AtomicBool>,
    encoder_name: String,
}

impl ReplaySession {
    pub fn start(
        mf: &MediaFoundation,
        source: &CaptureSource,
        options: &ReplayOptions,
    ) -> Result<Self, Failure> {
        let recording = &options.recording;
        let d3d = D3DContext::new().map_err(|error| {
            Failure::from_code(
                FailureKind::Other,
                error.code().0 as u32,
                format!("could not create the GPU device: {error}"),
            )
        })?;

        let (wake_tx, wake) = sync_channel::<()>(1);
        let source_closed = Arc::new(AtomicBool::new(false));
        let capture = CaptureSession::start(
            &d3d,
            source,
            signal_handler(wake_tx.clone(), Arc::clone(&source_closed)),
        )
        .map_err(|error| capture_failure(&error))?;
        // Optional (Windows 11 24H2+); older builds keep the WGC default.
        let _ = capture.set_target_fps(recording.fps);

        let watch = GameWatch::new(options.games.games_only, options.games.announce);
        if watch.waiting() {
            let _ = capture.set_target_fps(WAITING_CAPTURE_FPS);
        }
        let (width, height) = capture.size();
        let (output_width, output_height) =
            fit_output_size((width, height), (recording.width, recording.height));
        let config = EncoderConfig {
            input_width: round_up_even(width),
            input_height: round_up_even(height),
            output_width,
            output_height,
            fps: recording.fps,
            bitrate_mbps: recording.bitrate_mbps,
            profile: recording.profile,
        };
        // The packet topology is the same for every session: the mix plus the
        // reserve tracks, whatever the sources are. Sources that start late,
        // vanish or are added while the replay runs own a reserve track or
        // render silence in it; the track timeline tells an exported clip
        // which of them to write and how to name them.
        let plan = AudioPlan::for_session(&recording.audio, Some(source));
        let audio_reporter = AudioReporter::new(plan.idle_states());
        let encoder = PacketEncoder::create_with_labels(mf, &d3d, &config, &replay_labels())
            .map_err(|error| encoder_failure(&error))?;
        let encoder_name = encoder.name().to_owned();
        log(format_args!(
            "replay: repeated video slots: {}",
            encoder.skip_unavailable_reason().map_or_else(
                || "software skip pictures".to_owned(),
                |why| format!("hardware re-encode ({why})")
            )
        ));

        // Initialize expensive GPU/codec resources before audio starts,
        // otherwise hardware encoder discovery can overflow the audio rings.
        // The watcher belongs to the audio session from here on (it is stopped
        // and joined with it, whichever way the session ends). Without one the
        // session keeps the defaults of the query the plan was made with.
        let defaults = watch_default_devices(wake_tx.clone());
        let audio = RecordingAudio::start_replay(plan, wake_tx, defaults).map_err(other_failure)?;
        let origin = audio.origin();

        let interval = clipper_core::pipeline::FramePacer::new(recording.fps).interval();
        Ok(Self {
            pending: None,
            held: None,
            capture,
            encoder,
            audio,
            audio_reporter,
            buffer: None,
            _d3d: d3d,
            config: ReplayConfig {
                duration: options.duration,
                memory_limit_bytes: usize::try_from(options.memory_limit_bytes)
                    .unwrap_or(usize::MAX),
                disk: options.cache_directory.clone().map(|root| DiskConfig {
                    root,
                    max_bytes: options.disk_limit_bytes,
                }),
            },
            origin,
            fps: recording.fps,
            pacer: FramePacer::with_origin(recording.fps, origin),
            meter: RateMeter::new(),
            counters: Counters::default(),
            started: Instant::now(),
            video_wait: Instant::now(),
            last_prune: Instant::now(),
            waiting_since: watch.waiting().then(Instant::now),
            watch,
            rules: GameRules::from_names(&options.games.executables),
            announcement: None,
            timeline: SlotTimeline::new(interval),
            video_start: None,
            diagnostics: ReplayDiagnostics::default(),
            watchdog: OutputWatchdog::default(),
            packets: Vec::with_capacity(64),
            wake,
            source_closed,
            encoder_name,
        })
    }

    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    /// Applies a new replay length live. Returns `false` for an invalid one.
    pub fn set_duration(&mut self, duration: Duration) -> bool {
        if !valid_replay_duration(duration) {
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

    /// Live gain of one source; ignored when the session does not capture it.
    pub fn set_audio_gain(&mut self, source: u32, gain_percent: u16) {
        self.audio.set_gain(source, gain_percent);
    }

    pub fn set_audio_noise_gate(
        &mut self,
        source: u32,
        settings: clipper_core::recording::NoiseGateSettings,
    ) {
        self.audio.set_noise_gate(source, settings);
    }

    /// Applies changed audio sources and the separate-tracks setting live (no
    /// capture, encoder or buffer restart), also to a session that started
    /// without any source. The new states reach the UI with the next report.
    pub fn reconfigure_audio(&mut self, options: &clipper_core::recording::RecordingAudioOptions) {
        self.audio.reconfigure(options);
    }

    /// Source statuses and levels for the UI.
    pub fn report_audio(&mut self, endpoint: &RecorderEndpoint) {
        self.audio_reporter.report(endpoint, Some(&mut self.audio));
    }

    /// Clears the UI's audio meters and statuses once the session is over.
    pub fn finish_audio_report(&self, endpoint: &RecorderEndpoint) {
        AudioReporter::finish(endpoint);
    }

    pub fn source_closed(&self) -> bool {
        self.source_closed.load(Ordering::Acquire)
    }

    /// `true` about once per second.
    pub fn status_due(&mut self) -> bool {
        self.meter
            .update(self.started.elapsed(), Duration::from_secs(1))
    }

    pub fn status(&self, exports_in_flight: usize) -> ReplayStatus {
        let stats = self
            .counters
            .snapshot(self.started.elapsed(), self.meter.rate());
        let buffer = self.buffer.as_ref().map(ReplayBuffer::stats);
        let mut status = replay_status(
            buffer.as_ref(),
            self.config.duration,
            exports_in_flight,
            stats,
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

    pub fn diagnostics(&self) -> ReplayDiagnostics {
        let resync = self.audio.resync_stats();
        ReplayDiagnostics {
            audio_glitch_frames: self.audio.glitched_frames(),
            audio_resyncs: resync.count,
            audio_max_resync_frames: resync.max_frames,
            skipped_repeats: self.encoder.skip_stats().skipped,
            ..self.diagnostics
        }
    }

    /// Frames WGC delivered so far, including superseded ones: the source
    /// frame rate as the capture sees it, before pacing.
    pub fn capture_delivered(&self) -> u64 {
        self.capture.frames_delivered()
    }

    /// Cheap Arc-clone snapshot of the configured duration; no file I/O. It
    /// carries the audio track timeline, so the clip writes only the tracks
    /// that were used in it, under their owners' names (also for the
    /// automatic save of a failing session).
    pub fn snapshot(&mut self) -> Result<ReplaySnapshot, ReplayError> {
        let duration = self.config.duration;
        let timeline = self.audio.timeline().unwrap_or_default();
        match &mut self.buffer {
            Some(buffer) => buffer
                .snapshot(duration)
                .map(|snapshot| snapshot.with_timeline(timeline)),
            None => Err(ReplayError::NotReady),
        }
    }

    /// Drops audio track timeline entries older than the buffered footage
    /// (the buffer's start, session time), now and then.
    fn prune_timeline(&mut self) {
        if self.last_prune.elapsed() < TIMELINE_PRUNE_INTERVAL {
            return;
        }
        self.last_prune = Instant::now();
        let Some(buffer) = &self.buffer else {
            return;
        };
        let before = prune_before(self.timeline.end_ticks(), buffer.stats().buffered);
        self.audio.prune(before);
    }

    /// Skips a stall of the whole process instead of ending the session: the
    /// real time that passed without the recorder running is cut out of the
    /// timelines (audio, video, frame pacer) by one shift, so the encoder, the
    /// buffer and every submitted timestamp stay as they are and the footage
    /// before and after the stall joins seamlessly. Nothing is invented for
    /// it: repeating frames or silence for hours is not an option.
    ///
    /// Must run before new frames are taken: otherwise the first frame after
    /// the stall would open a huge gap. Only once the video has started (it
    /// defines the end the clock is compared with). The audio session always
    /// exists (a replay without sources renders silence), so it is rebased
    /// by the very same shift in every case.
    fn skip_stall(&mut self) -> Result<(), Failure> {
        if self.video_start.is_none() {
            return Ok(());
        }
        let end = self.timeline.end_ticks();
        let now = clipper_audio::windows::qpc_now_ticks() - self.origin;
        let Some(shift) = clock_shift(now, end) else {
            return Ok(());
        };
        self.shift_clock(end, shift)
    }

    /// Cuts `shift` ticks of real time out of every timeline (see
    /// [`Self::skip_stall`]); `end` is where the video timeline stands.
    fn shift_clock(&mut self, end: i64, shift: i64) -> Result<(), Failure> {
        // A frame waiting for its slot was captured before the stall.
        if self.pending.take().is_some() {
            self.counters.dropped += 1;
        }
        // Audio first, up to the old video end, with the very same shift.
        let audio = self.audio.rebase(&mut self.encoder, end, shift);
        self.origin += shift;
        self.pacer.rebase(shift);
        self.diagnostics.clock_shifts += 1;
        log(format_args!(
            "replay: clock stalled for {:.1} s; skipped (shift {})",
            shift as f64 / 10_000_000.0,
            self.diagnostics.clock_shifts
        ));
        audio.map_err(other_failure)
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
        self.audio.follow_default_devices();
        let interval = self.pacer.interval();
        if self.video_start.is_none()
            && !self.encoder.has_frame()
            && self.pending.is_none()
            && self.video_wait.elapsed() > FIRST_FRAME_TIMEOUT
        {
            return Err(other_failure("the capture source delivered no frames"));
        }
        let mut repeats_left = MAX_REPEATS_PER_PUMP;
        let mut pulled = 0;
        loop {
            if self.pending.is_none() {
                if pulled >= MAX_FRAMES_PER_PUMP {
                    break;
                }
                let Some(frame) = self
                    .capture
                    .try_next_frame()
                    .map_err(|error| capture_failure(&error))?
                else {
                    break;
                };
                pulled += 1;
                self.counters.captured += 1;
                let Some(sample_time) = self.pacer.accept(frame.timestamp()) else {
                    self.diagnostics.pacer_skipped += 1;
                    // Before the shared origin (initial WGC frame delivered
                    // while audio was starting): keep it as the repeat source
                    // so a static scene still produces video.
                    if !self.encoder.has_frame() {
                        self.encoder
                            .stage(frame.texture(), frame.content_size())
                            .map_err(|error| encoder_failure(&error))?;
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

        let result = if self.video_start.is_none() {
            // No video to align with yet: keep the capture rings empty.
            self.audio.discard()
        } else {
            self.audio
                .pump(&mut self.encoder, false, self.timeline.end_ticks())
        };
        if let Err(message) = result {
            return Err(other_failure(message));
        }
        if self.video_start.is_some() {
            // Video is due from now on: real frames or static-scene repeats
            // are submitted at the frame rate, so output must follow.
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
            log(format_args!("replay: clipping {name}"));
            self.announcement = Some(name);
        }
        Ok(())
    }

    /// No game for long enough: stop encoding. Capture, encoder and buffer
    /// stay; what the buffer holds can still be saved.
    fn enter_waiting(&mut self) -> Result<(), Failure> {
        log(format_args!("replay: no game in the foreground; waiting"));
        // A frame waiting for its slot is not worth a late encoder submit.
        self.pending = None;
        if self.video_start.is_some() {
            // Render the audio up to the end of the video; the rest is not
            // recorded: from here on audio is read and thrown away.
            let end = self.timeline.end_ticks();
            self.audio
                .pump(&mut self.encoder, false, end)
                .map_err(other_failure)?;
        }
        // Nothing is submitted any more, so no output is due.
        self.watchdog.output();
        self.waiting_since = Some(Instant::now());
        let _ = self.capture.set_target_fps(WAITING_CAPTURE_FPS);
        Ok(())
    }

    /// A game is there: encode again, seamlessly. The real time that passed is
    /// cut out of every timeline exactly like a stalled process (nothing is
    /// invented for it), so the footage before and after joins without a gap
    /// in time stamps, and the first new frame is a keyframe. A pause as long
    /// as the replay length would have pushed all old footage out of a running
    /// buffer anyway: it starts over instead of splicing a long gone game
    /// session into a new one.
    fn leave_waiting(&mut self) -> Result<(), Failure> {
        let waited = self
            .waiting_since
            .take()
            .map_or(Duration::ZERO, |since| since.elapsed());
        log(format_args!(
            "replay: a game is in the foreground; recording again after {:.1} s",
            waited.as_secs_f64()
        ));
        let _ = self.capture.set_target_fps(self.fps);
        self.video_wait = Instant::now();
        if let Some(frame) = self.held.take() {
            // The picture repeats start from must be the current one, not the
            // one from before the pause.
            self.encoder
                .stage(frame.texture(), frame.content_size())
                .map_err(|error| encoder_failure(&error))?;
        }
        if waited >= self.config.duration && self.buffer.take().is_some() {
            log(format_args!(
                "replay: old footage is older than the replay length; the buffer starts over"
            ));
        }
        let now = clipper_audio::windows::qpc_now_ticks() - self.origin;
        let end = self.timeline.end_ticks();
        if now > end {
            self.shift_clock(end, now - end)?;
        }
        self.encoder.request_keyframe();
        Ok(())
    }

    /// One service step while the replay waits for a game: nothing is encoded.
    /// Capture frames and audio are read and thrown away so nothing backs up;
    /// the encoder's last packets still reach the buffer.
    fn pump_waiting(&mut self) -> Result<(), Failure> {
        self.audio.follow_default_devices();
        // The newest frame only (capture drops the superseded ones).
        if let Some(frame) = self
            .capture
            .try_next_frame()
            .map_err(|error| capture_failure(&error))?
        {
            self.counters.captured += 1;
            self.held = Some(frame);
        }
        self.audio.discard().map_err(other_failure)?;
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
        self.audio.start_at(self.origin + start);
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
        let size = pending.frame.content_size();
        let outcome = self
            .encoder
            .submit(
                pending.frame.texture(),
                size,
                self.timeline.time_of(slot),
                interval,
            )
            .map_err(|error| encoder_failure(&error))?;
        match outcome {
            SubmitOutcome::Submitted => {
                self.counters.encoded += 1;
                self.meter.record();
                // The encoder's staging texture now holds this frame and
                // serves as the repeat source: no extra GPU copy.
                self.timeline.advance();
            }
            // The slot stays empty; the static-scene fill repeats the last
            // frame there.
            SubmitOutcome::Dropped => self.counters.dropped += 1,
        }
        // `pending` drops here, returning its slot to the WGC pool.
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
        let outcome = self
            .encoder
            .submit_repeat(time, interval)
            .map_err(|error| encoder_failure(&error))?;
        match outcome {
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

    /// Re-submits the last frame while WGC is silent, up to real time minus a
    /// small lag, so the timeline keeps moving at the configured frame rate.
    fn fill_static_scene(
        &mut self,
        interval: i64,
        repeats_left: &mut usize,
    ) -> Result<(), Failure> {
        let now = clipper_audio::windows::qpc_now_ticks() - self.origin;
        // A larger gap between the clocks was skipped at the start of the
        // step (`skip_stall`), so this only ever fills what is left.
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
        self.encoder
            .poll(&mut self.packets)
            .map_err(|error| encoder_failure(&error))?;
        if self.packets.is_empty() {
            return Ok(());
        }
        if self.packets.iter().any(|packet| packet.track == 0) {
            self.watchdog.output();
        }
        if self.buffer.is_none() {
            // The encoder guarantees the layout before its first packet.
            let layout = self.encoder.layout().ok_or_else(|| {
                Failure::new(
                    FailureKind::EncoderFailure,
                    "the encoder produced packets without a stream layout",
                )
            })?;
            let buffer = ReplayBuffer::new(self.config.clone(), layout)
                .map_err(|error| other_failure(error.to_string()))?;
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
                Err(error) => return Err(other_failure(error.to_string())),
            }
        }
        Ok(())
    }
}
