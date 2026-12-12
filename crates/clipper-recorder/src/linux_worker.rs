//! Recorder worker on Linux: owns capture, encoder and output file on the one
//! worker thread, like `windows_worker`.
//!
//! Wiring (shared with Windows, see `lib.rs`): [`run`] is the body of the
//! worker thread. It blocks in `endpoint.commands.recv()` while idle and
//! answers with `emit(endpoint, event)` (important events, may block the
//! worker) or `endpoint.events.try_send` (lossy ones such as levels). It
//! returns after `RecorderCommand::Shutdown`; the caller then sends `Stopped`.
//!
//! The pieces it drives, all through the per-OS facades:
//! * capture: the ScreenCast portal and PipeWire (`clipper_capture::os`);
//!   frames carry `CLOCK_MONOTONIC` timestamps in 100 ns ticks, the same
//!   clock `clipper_audio::os::qpc_now_ticks` reads, so audio and video
//!   share one timeline (see the clock tests at the end of this file);
//! * encoder: VA-API H.264 and software AAC ([`crate::linux_encoder`]);
//! * the session ([`crate::linux_session`]) paces frames into the hybrid
//!   replay buffer of `clipper-replay`; a manual recording is the same
//!   session whose whole buffer is written as an MP4 when it stops;
//! * audio: `crate::recording_audio::RecordingAudio` on `clipper_audio::os`.
//!
//! Not ported from the Windows worker: the automatic restart after a GPU
//! device loss (there is no such failure class on Linux; a failed session
//! keeps its footage as an automatic save and waits for the user).

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use clipper_capture::os::list_sources;
use clipper_core::pipeline::recording_file_name;
use clipper_core::recording::{
    CaptureSource, REPLAY_NOT_RUNNING, RecorderCommand, RecorderEndpoint, RecorderEvent,
    RecordingOptions, ReplayOptions, StopReason,
};
use clipper_replay::error::ReplayError;
use clipper_replay::export::{ExportJob, ExportPrepare, Exporter, SavedClip, export_clip};

use crate::linux_session::{Finished, Link, Opened, Session, WAKE_WAIT};
use crate::logic::{
    ClipNames, Failure, Lifecycle, partial_path, replay_file_name, saved_notice,
    sweep_stale_partials, unique_file_name, validate_replay_options,
};
use crate::recording_audio::{AudioReporter, AudioTest};
use crate::worker_common::{Completions, STOP_REPLAY_FIRST};
use crate::{emit, log};

const MAX_WAIT: Duration = Duration::from_millis(250);
/// Clips that may wait behind the running export.
const EXPORT_QUEUE: usize = 3;
/// At shutdown, accepted saves get this long to finish before they fail.
const SHUTDOWN_EXPORT_WAIT: Duration = Duration::from_secs(10);
/// Stale `Clipper_Replay_*.mp4.partial` files older than this are removed.
const STALE_PARTIAL_AGE: Duration = Duration::from_secs(3600);

struct ActiveRecording {
    session: Session,
    final_path: PathBuf,
}

struct Worker<'a> {
    endpoint: &'a RecorderEndpoint,
    lifecycle: Lifecycle,
    recording: Option<ActiveRecording>,
    replay: Option<Session>,
    audio_test: Option<AudioTest>,
    /// Spawned on the first save and kept across replay sessions, so
    /// stopping the replay never cancels a running export.
    exporter: Option<Exporter>,
    /// Hands export results to the UI. Declared after `exporter`, whose queued
    /// jobs hold its senders, so it is dropped (joined) after it.
    completions: Option<Completions>,
    /// Id of the next save request, for the logs.
    next_save: u64,
    /// Clip names of queued and running exports.
    clip_names: ClipNames,
    /// Folder of the running replay's clips.
    replay_output: PathBuf,
    /// Set before shutdown joins the exporter: late completion events must
    /// not block on a UI queue nobody drains.
    shutting_down: Arc<AtomicBool>,
}

pub(crate) fn run(endpoint: &RecorderEndpoint) {
    let mut worker = Worker {
        endpoint,
        lifecycle: Lifecycle::new(),
        recording: None,
        replay: None,
        audio_test: None,
        exporter: None,
        completions: None,
        next_save: 1,
        clip_names: ClipNames::default(),
        replay_output: PathBuf::new(),
        shutting_down: Arc::new(AtomicBool::new(false)),
    };

    let mut running = true;
    while running {
        if worker.recording.is_none() && worker.audio_test.is_none() && worker.replay.is_none() {
            // Idle: block on commands (no polling, no CPU use).
            match endpoint.commands.recv() {
                Ok(command) => running = worker.handle(command),
                Err(_) => break,
            }
            continue;
        }
        worker.service_recording();
        worker.service_replay();
        worker.service_audio_test();
        while let Ok(command) = endpoint.commands.try_recv() {
            if !worker.handle(command) {
                running = false;
                break;
            }
        }
    }
    worker.stop_recording(StopReason::Shutdown, None);
    worker.stop_replay(None, false);
    worker.stop_audio_test(None);
    // Accepted saves get a bounded time to finish (the UI normally keeps
    // draining events meanwhile). Afterwards completion events must not block
    // on a full UI queue and the exporter fails whatever is still queued.
    if let Some(exporter) = &worker.exporter {
        let pending = exporter.in_flight();
        if pending > 0 {
            log(format_args!(
                "shutdown: waiting for {pending} clip export(s)"
            ));
            if exporter.finish_queued(SHUTDOWN_EXPORT_WAIT) {
                log(format_args!("shutdown: clip exports drained"));
            } else {
                log(format_args!(
                    "shutdown: {} clip export(s) unfinished after {SHUTDOWN_EXPORT_WAIT:?}; queued ones fail",
                    exporter.in_flight()
                ));
            }
        }
    }
    worker.shutting_down.store(true, Ordering::Release);
    // Exporter first: its queued jobs own completion senders.
    drop(worker.exporter.take());
    drop(worker.completions.take());
}

/// Opens the frame source of a session: the portal, or in tests the source a
/// test installed.
fn open_source(
    source: &CaptureSource,
    options: &RecordingOptions,
    link: &Link,
) -> Result<Opened, Failure> {
    #[cfg(test)]
    if let Some(open) = test_hook::take() {
        return Ok(Opened {
            source: open(),
            token_change: None,
        });
    }
    crate::linux_session::open_portal(source, options.capture_token.as_deref(), options.fps, link)
}

/// A test's way of replacing the portal with a synthetic frame source.
#[cfg(test)]
pub(crate) mod test_hook {
    use std::sync::Mutex;

    use crate::linux_session::FrameSource;

    pub(crate) type Open = Box<dyn FnOnce() -> Box<dyn FrameSource> + Send>;

    static NEXT: Mutex<Option<Open>> = Mutex::new(None);

    /// The next session start uses `open` instead of the portal.
    pub(crate) fn install(open: Open) {
        *NEXT.lock().unwrap_or_else(|e| e.into_inner()) = Some(open);
    }

    pub(super) fn take() -> Option<Open> {
        NEXT.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl Worker<'_> {
    fn send(&self, event: RecorderEvent) {
        emit(self.endpoint, event);
    }

    fn error(&self, message: impl Into<String>) {
        self.send(RecorderEvent::Error {
            message: message.into(),
        });
    }

    /// Best-effort notification: never blocks the worker on a full UI queue.
    fn notify(&self, event: RecorderEvent) {
        let _ = self.endpoint.events.try_send(event);
    }

    /// Returns `false` when the worker must exit.
    fn handle(&mut self, command: RecorderCommand) -> bool {
        match command {
            RecorderCommand::StartAudioTest {
                options,
                output_directory,
            } => {
                if self.replay.is_some() {
                    self.send(RecorderEvent::AudioTestFinished {
                        path: None,
                        error: Some(STOP_REPLAY_FIRST.into()),
                    });
                } else if self.recording.is_some() || self.audio_test.is_some() {
                    self.error("Stop the current recording or audio test first.");
                } else {
                    match AudioTest::start(&options, &output_directory) {
                        Ok(test) => {
                            self.audio_test = Some(test);
                            self.send(RecorderEvent::AudioTestStarted);
                        }
                        Err(message) => self.send(RecorderEvent::AudioTestFinished {
                            path: None,
                            error: Some(message),
                        }),
                    }
                }
            }
            RecorderCommand::StopAudioTest => self.stop_audio_test(None),
            RecorderCommand::Shutdown => {
                self.stop_audio_test(None);
                self.stop_recording(StopReason::Shutdown, None);
                self.stop_replay(None, false);
                return false;
            }
            RecorderCommand::RefreshSources => match list_sources() {
                Ok(sources) => self.send(RecorderEvent::SourcesListed(sources)),
                Err(error) => self.error(format!("could not list capture sources: {error}")),
            },
            RecorderCommand::StartRecording { source, options } => {
                if self.replay.is_some() {
                    self.send(RecorderEvent::RecordingFailed {
                        message: STOP_REPLAY_FIRST.into(),
                    });
                } else if self.audio_test.is_some() {
                    self.error("Stop the audio test first.");
                } else {
                    self.start_recording(&source, &options);
                }
            }
            RecorderCommand::StopRecording => match self.lifecycle.begin_stop() {
                Ok(()) => self.stop_recording_started(StopReason::User, None),
                Err(message) => self.error(message),
            },
            RecorderCommand::StartReplay { source, options } => {
                self.start_replay(&source, &options);
            }
            RecorderCommand::StopReplay => self.stop_replay(None, true),
            RecorderCommand::SetReplayDuration(duration) => {
                // Ignored while idle and for out-of-range values.
                if let Some(replay) = &mut self.replay {
                    replay.set_duration(duration);
                }
            }
            RecorderCommand::SetReplayGames(games) => {
                let failed = self
                    .replay
                    .as_mut()
                    .and_then(|replay| replay.set_games(&games).err());
                if let Some(failure) = failed {
                    self.fail_replay(failure);
                }
            }
            // Gain and noise gate settings are live, and so is everything
            // about the sources of an instant replay.
            RecorderCommand::SetAudioGain {
                source,
                gain_percent,
            } => {
                if let Some(active) = &mut self.recording {
                    active.session.set_audio_gain(source, gain_percent);
                }
                if let Some(replay) = &mut self.replay {
                    replay.set_audio_gain(source, gain_percent);
                }
                if let Some(test) = &mut self.audio_test {
                    test.set_gain(source, gain_percent);
                }
            }
            RecorderCommand::SetAudioNoiseGate { source, settings } => {
                if let Some(active) = &mut self.recording {
                    active.session.set_audio_noise_gate(source, settings);
                }
                if let Some(replay) = &mut self.replay {
                    replay.set_audio_noise_gate(source, settings);
                }
                if let Some(test) = &mut self.audio_test {
                    test.set_noise_gate(source, settings);
                }
            }
            RecorderCommand::SetAudioSources(options) => {
                // Instant replay applies source changes and the separate-tracks
                // setting live; a manual recording or audio test keeps its
                // sources and its track layout until it ends (the file's track
                // list cannot change while it is written).
                if let Some(replay) = &mut self.replay {
                    replay.reconfigure_audio(&options);
                }
            }
            RecorderCommand::SaveReplay => self.queue_save(false),
        }
        true
    }

    /// Tells the UI to store the portal's new permission token, if it changed.
    fn report_token(&self, opened: &Opened) {
        if let Some(token) = &opened.token_change {
            self.send(RecorderEvent::CaptureTokenChanged(token.clone()));
        }
    }

    // ------------------------------------------------------------ replay --

    fn start_replay(&mut self, source: &CaptureSource, options: &ReplayOptions) {
        if let Some(replay) = &self.replay {
            // Idempotent: the UI is waiting for the running state.
            self.send(RecorderEvent::ReplayStarted {
                encoder: replay.encoder_name().to_owned(),
            });
            return;
        }
        let stopped = |error: String| RecorderEvent::ReplayStopped { error: Some(error) };
        if self.recording.is_some() || self.audio_test.is_some() {
            self.send(stopped("stop the current recording first".into()));
            return;
        }
        if let Err(message) = validate_replay_options(options) {
            self.send(stopped(message));
            return;
        }
        match self.try_start_replay(source, options) {
            Ok(replay) => {
                let encoder = replay.encoder_name().to_owned();
                self.replay_output = options.recording.output_directory.clone();
                self.sweep_stale_partials();
                self.replay = Some(replay);
                self.send(RecorderEvent::ReplayStarted { encoder });
            }
            Err(failure) => {
                log(format_args!(
                    "replay start failed: {:?} {}",
                    failure.kind, failure.detail
                ));
                self.send(stopped(failure.message()));
            }
        }
    }

    fn try_start_replay(
        &mut self,
        source: &CaptureSource,
        options: &ReplayOptions,
    ) -> Result<Session, Failure> {
        let link = Link::new();
        let opened = open_source(source, &options.recording, &link)?;
        self.report_token(&opened);
        Session::start_replay(link, opened.source, source, options)
    }

    /// Removes stale `Clipper_Replay_*.mp4.partial` files of crashed runs in
    /// the clip folder, once per replay start, on the export thread.
    fn sweep_stale_partials(&mut self) {
        if self.ensure_exporter().is_err() {
            return;
        }
        let Some(exporter) = &self.exporter else {
            return;
        };
        let directory = self.replay_output.clone();
        let _ = exporter.try_run(Box::new(move || {
            sweep_stale_partials(&directory, std::time::SystemTime::now(), STALE_PARTIAL_AGE);
        }));
    }

    /// Stops the replay buffer (also when idle, so the UI stays consistent)
    /// and reports it. Running exports are not touched.
    fn stop_replay(&mut self, error: Option<String>, report: bool) {
        let session = self.replay.take();
        let had_session = session.is_some();
        if let Some(session) = session {
            let exports = self.exporter.as_ref().map_or(0, Exporter::in_flight);
            log(format_args!(
                "replay stop: {}; {exports} clip export(s) in flight continue",
                error.as_deref().unwrap_or("requested")
            ));
            let started = Instant::now();
            let diagnostics = session.diagnostics();
            let delivered = session.capture_delivered();
            AudioReporter::finish(self.endpoint);
            // Releases capture, encoder, audio and buffer, in that order.
            drop(session);
            log(format_args!(
                "replay stop: released in {:?}; {diagnostics:?}, capture delivered {delivered} frames",
                started.elapsed()
            ));
            log(format_args!(
                "replay stop: a/v sync: {} audio re-anchors (largest {} frames at 48 kHz), {} repeated video frames ({} as software skip pictures), {} audio frames lost",
                diagnostics.audio_resyncs,
                diagnostics.audio_max_resync_frames,
                diagnostics.repeated_frames,
                diagnostics.skipped_repeats,
                diagnostics.audio_glitch_frames
            ));
        }
        if report || (had_session && error.is_some()) {
            self.send(RecorderEvent::ReplayStopped { error });
        }
    }

    fn service_replay(&mut self) {
        let Some(replay) = self.replay.as_mut() else {
            return;
        };
        match replay.wake.recv_timeout(WAKE_WAIT) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(10)),
        }
        if let Err(failure) = replay.pump() {
            self.fail_replay(failure);
            return;
        }
        replay.report_audio(self.endpoint);
        if let Some(name) = replay.take_announcement() {
            // Best effort: a notice is not worth blocking for.
            let _ = self
                .endpoint
                .events
                .try_send(RecorderEvent::GameDetected { name });
        }
        if replay.source_closed() {
            self.fail_replay(Failure::new(
                crate::logic::FailureKind::SourceLost,
                "the screen share was closed",
            ));
            return;
        }
        if replay.status_due() {
            let in_flight = self.exporter.as_ref().map_or(0, Exporter::in_flight);
            // Never block on status: drop it if the UI queue is full.
            let _ = self
                .endpoint
                .events
                .try_send(RecorderEvent::ReplayStatus(replay.status(in_flight)));
        }
    }

    /// Fatal runtime error: first try to keep the footage by saving the
    /// configured duration as an automatic save, then tear the session down.
    fn fail_replay(&mut self, failure: Failure) {
        log(format_args!(
            "replay failed: {:?} {}",
            failure.kind, failure.detail
        ));
        self.queue_save(true);
        self.stop_replay(Some(failure.message()), true);
    }

    fn save_failed(&self, message: impl Into<String>) {
        self.notify(RecorderEvent::ReplaySaveFailed {
            message: message.into(),
        });
    }

    /// Snapshots the buffer (no file I/O) and queues the export. `automatic`:
    /// save triggered by a fatal replay error; failures are silent when there
    /// is nothing to save yet.
    fn queue_save(&mut self, automatic: bool) {
        let id = self.next_save;
        self.next_save += 1;
        let reject = |worker: &Self, message: String| {
            log(format_args!("save #{id}: rejected: {message}"));
            worker.save_failed(message);
        };
        let Some(replay) = self.replay.as_mut() else {
            reject(self, REPLAY_NOT_RUNNING.to_owned());
            return;
        };
        let snapshot = match replay.snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) if automatic => {
                log(format_args!("save #{id}: nothing to keep: {error}"));
                return;
            }
            Err(ReplayError::NotReady) => {
                let message = if replay.waiting_for_game() {
                    "Nothing was recorded yet: Instant Replay is waiting for a game."
                } else {
                    "The replay buffer is still filling; try again in a moment."
                };
                reject(self, message.to_owned());
                return;
            }
            Err(error) => {
                reject(self, error.to_string());
                return;
            }
        };
        if let Err(error) = self.ensure_exporter() {
            reject(self, format!("Could not start the clip exporter: {error}"));
            return;
        }
        let (Some(exporter), Some(completed)) = (
            self.exporter.as_ref(),
            self.completions.as_ref().and_then(Completions::sender),
        ) else {
            return;
        };
        let directory = self.replay_output.clone();
        // In-memory reservation only: folder creation and the on-disk name
        // check run on the export thread (`prepare`).
        let name = self.clip_names.reserve(&replay_clip_base(), |_| false);
        let interval = format!(
            "last {:?} up to {:.3} s, {} GOPs",
            snapshot.requested,
            snapshot.end_pts as f64 / 1e7,
            snapshot.gops.len()
        );
        let job = ExportJob {
            snapshot,
            final_path: directory.join(&name),
        };
        let prepare: ExportPrepare = Box::new(move |job| {
            log(format_args!("save #{id}: export started"));
            fs::create_dir_all(&directory)
                .map_err(|error| ReplayError::io("creating the clip folder", &directory, error))?;
            let base = job
                .final_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let unique = unique_file_name(&base, |candidate| {
                let path = directory.join(candidate);
                path.exists() || partial_path(&path).exists()
            });
            job.final_path = directory.join(unique);
            Ok(())
        });
        let names = self.clip_names.clone();
        let reserved = name.clone();
        // Dropped with `done`: after it ran, or unrun when the job is rejected.
        let in_flight = self.endpoint.begin_save();
        let done = Box::new(move |result: Result<SavedClip, ReplayError>| {
            let _in_flight = in_flight;
            // Runs on the export thread, only after export_clip returned:
            // the file is finalized and renamed on Ok.
            let event = match result {
                Ok(saved) => {
                    log(format_args!(
                        "save #{id}: saved {} ({:?}, {} bytes)",
                        saved.path.display(),
                        saved.duration,
                        saved.bytes
                    ));
                    RecorderEvent::ReplaySaved {
                        path: saved.path,
                        duration: saved.duration,
                    }
                }
                Err(error) => {
                    log(format_args!("save #{id}: failed: {error}"));
                    RecorderEvent::ReplaySaveFailed {
                        message: error.to_string(),
                    }
                }
            };
            names.release(&reserved);
            // Never blocks: the forwarder thread waits for room in the UI queue.
            let _ = completed.send(event);
        });
        // Before submitting: a quick export could otherwise report
        // ReplaySaved ahead of ReplaySaving and leave "Saving…" on screen.
        self.notify(RecorderEvent::ReplaySaving);
        match exporter.try_submit_with(job, Some(prepare), done) {
            Ok(()) => log(format_args!("save #{id}: queued ({interval}) as {name}")),
            Err(error) => {
                self.clip_names.release(&name);
                let message = match error {
                    ReplayError::Busy => "Already saving clips; try again in a moment.".to_owned(),
                    other => other.to_string(),
                };
                reject(self, message);
            }
        }
    }

    /// Spawns the export thread and its completion forwarder, once.
    fn ensure_exporter(&mut self) -> std::io::Result<()> {
        if self.completions.is_none() {
            self.completions = Some(Completions::spawn(
                self.endpoint.events.clone(),
                Arc::clone(&self.shutting_down),
            )?);
        }
        if self.exporter.is_none() {
            self.exporter = Some(Exporter::spawn(EXPORT_QUEUE)?);
        }
        Ok(())
    }

    // -------------------------------------------------------- audio test --

    fn stop_audio_test(&mut self, failure: Option<String>) {
        let Some(test) = self.audio_test.take() else {
            return;
        };
        let result = test.finish().and_then(|path| {
            if let Some(message) = failure {
                let _ = fs::remove_file(path);
                Err(message)
            } else {
                Ok(path)
            }
        });
        let (path, error) = match result {
            Ok(path) => (Some(path), None),
            Err(error) => (None, Some(error)),
        };
        self.send(RecorderEvent::AudioTestFinished { path, error });
        AudioReporter::finish(self.endpoint);
    }

    fn service_audio_test(&mut self) {
        let Some(test) = &mut self.audio_test else {
            return;
        };
        let _ = test.wake.recv_timeout(MAX_WAIT);
        if let Err(message) = test.pump(false) {
            self.stop_audio_test(Some(message));
            return;
        }
        test.report(self.endpoint);
        if test.elapsed() >= Duration::from_secs(30) {
            self.stop_audio_test(None);
        }
    }

    // --------------------------------------------------------- recording --

    fn start_recording(&mut self, source: &CaptureSource, options: &RecordingOptions) {
        if let Err(message) = self.lifecycle.begin_start() {
            self.error(message);
            return;
        }
        match self.try_start_recording(source, options) {
            Ok(active) => {
                self.lifecycle.started();
                self.send(RecorderEvent::RecordingStarted {
                    path: active.final_path.clone(),
                    encoder: active.session.encoder_name().to_owned(),
                });
                self.recording = Some(active);
            }
            Err(message) => {
                self.lifecycle.start_failed(&message);
                self.send(RecorderEvent::RecordingFailed { message });
            }
        }
    }

    fn try_start_recording(
        &mut self,
        source: &CaptureSource,
        options: &RecordingOptions,
    ) -> Result<ActiveRecording, String> {
        if options.fps == 0 || options.width == 0 || options.height == 0 {
            return Err("the video settings are invalid".into());
        }
        fs::create_dir_all(&options.output_directory).map_err(|error| {
            format!(
                "could not create the output folder {}: {error}",
                options.output_directory.display()
            )
        })?;
        let final_path = choose_path(&options.output_directory);
        precheck_writable(&options.output_directory)?;
        let link = Link::new();
        let opened = open_source(source, options, &link).map_err(|failure| failure.message())?;
        self.report_token(&opened);
        let session = Session::start_recording(link, opened.source, source, options)
            .map_err(|failure| failure.message())?;
        Ok(ActiveRecording {
            session,
            final_path,
        })
    }

    /// Moves frames and reports stats of the manual recording.
    fn service_recording(&mut self) {
        let Some(active) = self.recording.as_mut() else {
            return;
        };
        let session = &mut active.session;
        match session.wake.recv_timeout(WAKE_WAIT) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(10)),
        }
        if let Err(failure) = session.pump() {
            self.stop_recording(StopReason::Error, Some(failure.message()));
            return;
        }
        session.report_audio(self.endpoint);
        if session.source_closed() {
            self.stop_recording(StopReason::SourceClosed, None);
            return;
        }
        if session.status_due() {
            // Never block on stats: drop them if the UI queue is full.
            let _ = self
                .endpoint
                .events
                .try_send(RecorderEvent::Stats(session.stats()));
        }
    }

    /// Stops an active recording (no-op when idle), validating via lifecycle.
    fn stop_recording(&mut self, reason: StopReason, failure: Option<String>) {
        if self.recording.is_none() {
            return;
        }
        let _ = self.lifecycle.begin_stop();
        self.stop_recording_started(reason, failure);
    }

    /// Finalizes the active recording after `begin_stop` succeeded: drains the
    /// encoders and writes the MP4 from the whole buffer.
    fn stop_recording_started(&mut self, reason: StopReason, failure: Option<String>) {
        let Some(ActiveRecording {
            mut session,
            final_path,
        }) = self.recording.take()
        else {
            self.lifecycle.stopped();
            return;
        };
        let Finished {
            snapshot,
            loss,
            stats,
            warning,
        } = session.finish_recording();
        AudioReporter::finish(self.endpoint);
        let result = if stats.frames_encoded == 0 {
            Err("no frames were captured".to_owned())
        } else {
            snapshot
                .map_err(|error| match error {
                    ReplayError::NotReady => "no frames were captured".to_owned(),
                    other => other.to_string(),
                })
                .and_then(|snapshot| write_recording(snapshot, &final_path))
        };
        session.clean_up();
        drop(session);
        self.lifecycle.stopped();
        match result {
            Ok(path) => {
                if path != final_path {
                    log(format_args!(
                        "recording: {} was taken meanwhile; saved as {}",
                        final_path.display(),
                        path.display()
                    ));
                }
                // The file is published: say what was lost, if anything,
                // together with the reason the recording stopped.
                let cause = match (failure, warning) {
                    (Some(a), Some(b)) => Some(format!("{a}; {b}")),
                    (a, b) => a.or(b),
                };
                if let Some(message) = saved_notice(cause, &loss) {
                    self.error(message);
                }
                self.send(RecorderEvent::RecordingFinished {
                    path,
                    stats,
                    reason,
                });
            }
            Err(message) => {
                let message = match failure {
                    Some(cause) if cause != message => format!("{cause}; {message}"),
                    _ => message,
                };
                self.send(RecorderEvent::RecordingFailed { message });
            }
        }
    }
}

/// Writes the recording's MP4 under a name that is free now.
fn write_recording(
    snapshot: clipper_replay::hybrid::ReplaySnapshot,
    final_path: &Path,
) -> Result<PathBuf, String> {
    let directory = final_path.parent().unwrap_or(Path::new("."));
    let base = final_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = unique_file_name(&base, |candidate| {
        let path = directory.join(candidate);
        path.exists() || partial_path(&path).exists()
    });
    let job = ExportJob {
        snapshot,
        final_path: directory.join(name),
    };
    export_clip(&job)
        .map(|saved| saved.path)
        .map_err(|error| error.to_string())
}

/// Local time as `(year, month, day, hour, minute, second)`.
fn local_time() -> (u16, u16, u16, u16, u16, u16) {
    let Ok(now) = gstreamer::glib::DateTime::now_local() else {
        return (1970, 1, 1, 0, 0, 0);
    };
    let part = |value: i32| u16::try_from(value).unwrap_or(0);
    (
        part(now.year()),
        part(now.month()),
        part(now.day_of_month()),
        part(now.hour()),
        part(now.minute()),
        part(now.second()),
    )
}

fn replay_clip_base() -> String {
    let (year, month, day, hour, minute, second) = local_time();
    replay_file_name(year, month, day, hour, minute, second)
}

fn choose_path(directory: &Path) -> PathBuf {
    let (year, month, day, hour, minute, second) = local_time();
    let base = recording_file_name(year, month, day, hour, minute, second);
    let name = unique_file_name(&base, |candidate| {
        let path = directory.join(candidate);
        path.exists() || partial_path(&path).exists()
    });
    directory.join(name)
}

/// Fails early with a clear message if the output location is not writable.
fn precheck_writable(directory: &Path) -> Result<(), String> {
    let probe = directory.join(format!(".clipuh-write-test-{}", std::process::id()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            Err(format!("no permission to write to {}", directory.display()))
        }
        Err(error) => Err(format!("cannot create the output file: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audio packets and video frames are stamped by two different crates;
    /// the recorder subtracts the one origin from both. They must read the
    /// same absolute `CLOCK_MONOTONIC` in 100 ns ticks.
    #[test]
    fn audio_and_video_share_one_monotonic_clock() {
        for _ in 0..50 {
            let audio_before = clipper_audio::os::qpc_now_ticks();
            let video = clipper_capture::os::monotonic_now_ticks();
            let audio_after = clipper_audio::os::qpc_now_ticks();
            // The video read sits between the two audio reads: no offset, no
            // other unit, no other epoch. The real gap is microseconds; a few
            // milliseconds is the tolerance.
            assert!(
                audio_before <= video && video <= audio_after,
                "audio {audio_before}..{audio_after} vs video {video}"
            );
            assert!(audio_after - audio_before < 50_000, "5 ms between reads");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Against a clock neither crate owns: `std::time::Instant` is
    /// `CLOCK_MONOTONIC` on Linux, and the capture crate converts its ticks
    /// to one.
    #[test]
    fn the_shared_clock_is_the_one_instant_reads() {
        let instant = Instant::now();
        let ticks = clipper_audio::os::qpc_now_ticks();
        let back = clipper_capture::os::instant_from_ticks(ticks);
        let apart = if back > instant {
            back - instant
        } else {
            instant - back
        };
        assert!(apart < Duration::from_millis(5), "{apart:?}");
    }

    #[test]
    fn recording_names_follow_the_shared_scheme() {
        let name = recording_file_name(2026, 3, 4, 5, 6, 7);
        assert_eq!(name, "Clipper_Recording_2026-03-04_05-06-07.mp4");
        let (year, ..) = local_time();
        assert!(year >= 2024, "{year}");
    }

    #[test]
    fn the_output_folder_must_be_writable() {
        let dir = std::env::temp_dir().join(format!("clipuh-precheck-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(precheck_writable(&dir), Ok(()));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "probe is removed");
        assert!(precheck_writable(&dir.join("missing")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_taken_recording_name_gets_a_suffix() {
        let dir = std::env::temp_dir().join(format!("clipuh-names-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let first = choose_path(&dir);
        fs::write(&first, b"x").unwrap();
        let second = choose_path(&dir);
        assert_ne!(first, second);
        fs::remove_dir_all(&dir).unwrap();
    }
}
