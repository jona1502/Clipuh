//! Public capture engine: plans routing, owns rings and one capture thread
//! per track, and hands packets to the consumer without blocking.
//!
//! Tracks can be added and removed while capture runs ([`AudioCapture::add_track`],
//! [`AudioCapture::remove_track`]). Track indexes are never reused within one
//! capture, so a late event or packet of a removed track can never be taken
//! for a newer one. Removing a track only signals its thread; the thread is
//! joined once it has exited, so the caller (the recorder thread) never waits
//! for a WASAPI shutdown.
//!
//! A track that is captured by several streams (every instance of an
//! application, a desktop remainder) has one worker thread that runs the
//! parts logic of [`crate::parts`]; the streams are its children. That worker
//! stops and joins them itself (a join can take as long as a stream
//! activation), so removing such a track never waits on the caller's thread
//! either.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::WAIT_TIMEOUT;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::WaitForSingleObject;

use super::stream::{ComGuard, LevelCell, OwnedHandle, StreamSource, StreamThread};
use super::{endpoint, process, sessions};
use crate::desktop::{self, ProcessEntry, Sessions};
use crate::parts::{
    self, PartHandle, PartKind, PartNotes, PartState, PartsBackend, Timing, TrackState, Want,
};
use crate::ring::{AudioConsumer, RingStats};
use crate::routing::{self, PlannedTrack, RoutingPlan, RoutingWarning, StreamPlan};
use crate::types::{
    AudioConfig, AudioError, AudioEvent, AudioFrameRef, AudioLevels, AudioSelection, ProcessTarget,
    SAMPLE_RATE, TICKS_PER_SECOND, TrackInfo,
};

/// Final counters per track after `stop`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureSummary {
    pub frames: Vec<u64>,
    pub dropped_frames: Vec<u64>,
}

/// Capture that ended after a removal or a part change; the consumer
/// releases the matching mixer state (see [`AudioCapture::take_finished`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finished {
    /// One stream of `track` stopped and every packet of it was read.
    Input { track: usize, input: u64 },
    /// A removed track stopped and every packet of it was read.
    Track(usize),
}

/// One capture stream's ring.
struct InputRing {
    key: u64,
    consumer: AudioConsumer,
    stats: Arc<RingStats>,
}

/// Thread(s) behind a track.
enum Worker {
    Stream(StreamThread),
    Parts(PartsThread),
}

impl Worker {
    fn signal_stop(&self) {
        match self {
            Self::Stream(thread) => thread.signal_stop(),
            Self::Parts(thread) => thread.stop.signal(),
        }
    }

    fn is_finished(&self) -> bool {
        match self {
            Self::Stream(thread) => thread.is_finished(),
            Self::Parts(thread) => thread.thread.as_ref().is_none_or(JoinHandle::is_finished),
        }
    }
}

struct Slot {
    inputs: Vec<InputRing>,
    levels: Arc<LevelCell>,
    /// New part rings of a track captured by several streams.
    new_inputs: Option<Receiver<InputRing>>,
    /// What such a track cannot contain (executable names).
    notes: Option<Arc<Mutex<PartNotes>>>,
    /// `false` once removed: kept only until its rings are drained.
    active: bool,
}

/// Running audio capture: one dedicated thread per track.
pub struct AudioCapture {
    /// Indexed by track index; `None` once removed and drained.
    slots: Vec<Option<Slot>>,
    /// Infos of the active tracks, ascending index.
    tracks: Vec<TrackInfo>,
    warnings: Vec<(u32, RoutingWarning)>,
    /// Workers of active tracks, by track index.
    workers: Vec<(usize, Worker)>,
    /// Signalled workers waiting to exit; joined once finished.
    retiring: Vec<Worker>,
    finished: Vec<Finished>,
    events_tx: SyncSender<AudioEvent>,
    events: Receiver<AudioEvent>,
    wake: Option<SyncSender<()>>,
    config: AudioConfig,
    next_key: Arc<AtomicU64>,
    /// Counters of rings that no longer exist (monotonic totals).
    removed_frames: u64,
    removed_dropped: u64,
    /// Set by `stop`/`stop_and_drain`: no track may start afterwards.
    stopped: bool,
    started_at: i64,
}

/// Refuses a hand-made plan that needs process loopback on a Windows build
/// without it, instead of starting a thread that can only fail later. Plans
/// from [`routing::plan`] never trigger this (they drop such sources with a
/// warning).
fn check_supported(
    plan: &RoutingPlan,
    caps: crate::types::AudioCapabilities,
) -> Result<(), AudioError> {
    let needs_process = plan
        .tracks
        .iter()
        .any(|t| t.stream.needs_process_loopback());
    if needs_process && !caps.process_loopback {
        return Err(AudioError::Unsupported(
            RoutingWarning::ProcessLoopbackUnsupported
                .message()
                .to_owned(),
        ));
    }
    Ok(())
}

/// Current QPC time in 100 ns units.
pub fn qpc_now_ticks() -> i64 {
    let mut freq = 0i64;
    let mut counter = 0i64;
    // SAFETY: both pointers reference valid, live i64 locals.
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
        let _ = QueryPerformanceCounter(&mut counter);
    }
    if freq <= 0 {
        return 0;
    }
    (i128::from(counter) * i128::from(TICKS_PER_SECOND) / i128::from(freq)) as i64
}

impl AudioCapture {
    /// Plans routing for `selection` and starts it (no consumer wake-up).
    pub fn start(selection: &AudioSelection, config: AudioConfig) -> Result<Self, AudioError> {
        let plan = routing::plan(selection, process::capabilities());
        Self::start_plan(&plan, config, None)
    }

    /// Starts exactly `plan`, waking the consumer only when packets/events
    /// arrive. The callback must never block or allocate. A process source
    /// whose app is not running does not fail the start: its thread reports
    /// `SourceLost` and keeps retrying. A plan without tracks is refused
    /// (`NothingToCapture`): manual recordings and the audio test need a
    /// source; an instant replay that may start without one uses
    /// [`Self::start_empty`].
    pub fn start_plan(
        plan: &RoutingPlan,
        config: AudioConfig,
        wake: Option<SyncSender<()>>,
    ) -> Result<Self, AudioError> {
        if plan.tracks.is_empty() {
            return Err(AudioError::NothingToCapture);
        }
        check_supported(plan, process::capabilities())?;
        let mut this = Self::new(plan.warnings.clone(), config, wake);
        for planned in &plan.tracks {
            // On error `this` is dropped, which stops every started thread.
            this.add_track(planned)?;
        }
        Ok(this)
    }

    /// A capture without any track, for an instant replay that has no
    /// capturable source yet: no thread runs and nothing is delivered until
    /// [`Self::add_track`] starts one.
    pub fn start_empty(config: AudioConfig, wake: Option<SyncSender<()>>) -> Self {
        Self::new(Vec::new(), config, wake)
    }

    fn new(
        warnings: Vec<(u32, RoutingWarning)>,
        config: AudioConfig,
        wake: Option<SyncSender<()>>,
    ) -> Self {
        // Taken before any thread spawns so no packet predates the origin.
        let started_at = qpc_now_ticks();
        let (events_tx, events) = sync_channel(config.event_capacity.max(1));
        Self {
            slots: Vec::new(),
            tracks: Vec::new(),
            warnings,
            workers: Vec::new(),
            retiring: Vec::new(),
            finished: Vec::new(),
            events_tx,
            events,
            wake,
            config,
            next_key: Arc::new(AtomicU64::new(0)),
            removed_frames: 0,
            removed_dropped: 0,
            stopped: false,
            started_at,
        }
    }

    /// Starts one more track while capture runs and returns its index (new,
    /// never reused). Its packets carry QPC times like every other track, so
    /// it joins the shared timeline from its first packet on. Never blocks on
    /// WASAPI: the stream opens on its own thread and reports
    /// `TrackStarted` / `SourceLost` / `Failed` through [`Self::events`].
    pub fn add_track(&mut self, planned: &PlannedTrack) -> Result<usize, AudioError> {
        if self.stopped {
            return Err(AudioError::SourceUnavailable(
                "audio capture already stopped".to_owned(),
            ));
        }
        if planned.stream.needs_process_loopback() && !process::capabilities().process_loopback {
            return Err(AudioError::Unsupported(
                RoutingWarning::ProcessLoopbackUnsupported
                    .message()
                    .to_owned(),
            ));
        }
        let index = self.slots.len();
        let levels = Arc::new(LevelCell::default());
        let (channels, worker, inputs, new_inputs, notes) = match Want::for_stream(&planned.stream)
        {
            Some(want) => {
                let (tx, rx) = sync_channel(desktop::MAX_PARTS * 2);
                let notes = Arc::new(Mutex::new(PartNotes::default()));
                let thread = PartsThread::spawn(
                    want,
                    PartsEnv {
                        track: index,
                        ring_ms: self.config.ring_ms,
                        parts: tx,
                        events: self.events_tx.clone(),
                        wake: self.wake.clone(),
                        keys: Arc::clone(&self.next_key),
                        notes: Arc::clone(&notes),
                        levels: Arc::clone(&levels),
                    },
                )?;
                (2, Worker::Parts(thread), Vec::new(), Some(rx), Some(notes))
            }
            None => {
                let (channels, source): (u16, Box<dyn StreamSource>) = match &planned.stream {
                    StreamPlan::EndpointLoopback(device) => {
                        (2, endpoint::selected_loopback_source(device.as_deref()))
                    }
                    StreamPlan::Microphone(choice) => (
                        endpoint::microphone_channels(choice),
                        endpoint::microphone_source(choice.clone()),
                    ),
                    // A bare pid is a single stream; executables have one
                    // stream per root process (parts).
                    StreamPlan::ProcessInclude(ProcessTarget::Pid(pid)) => {
                        (2, process::pid_source(*pid))
                    }
                    StreamPlan::ProcessInclude(ProcessTarget::Executable(_))
                    | StreamPlan::DesktopRemainder { .. } => unreachable!("handled above"),
                };
                let (producer, consumer) = crate::ring::audio_ring(channels, self.config.ring_ms);
                let stats = Arc::clone(consumer.stats());
                let thread = StreamThread::spawn_with_wake(
                    index,
                    channels,
                    source,
                    producer,
                    Arc::clone(&levels),
                    self.events_tx.clone(),
                    self.wake.clone(),
                )?;
                let key = self.next_key.fetch_add(1, Ordering::Relaxed);
                (
                    channels,
                    Worker::Stream(thread),
                    vec![InputRing {
                        key,
                        consumer,
                        stats,
                    }],
                    None,
                    None,
                )
            }
        };
        let info = TrackInfo {
            index,
            source: planned.source,
            content: planned.content.clone(),
            channels,
            sample_rate: SAMPLE_RATE,
        };
        self.slots.push(Some(Slot {
            inputs,
            levels,
            new_inputs,
            notes,
            active: true,
        }));
        self.workers.push((index, worker));
        self.tracks.push(info);
        Ok(index)
    }

    /// Stops track `index` without waiting for its thread. Packets it already
    /// captured are still delivered by [`Self::read_frames`]; once drained,
    /// [`Finished::Track`] is reported. Unknown or removed indexes are
    /// ignored. Returns whether a track was removed.
    pub fn remove_track(&mut self, index: usize) -> bool {
        let Some(position) = self.workers.iter().position(|(i, _)| *i == index) else {
            return false;
        };
        let (_, worker) = self.workers.swap_remove(position);
        worker.signal_stop();
        self.retiring.push(worker);
        self.tracks.retain(|t| t.index != index);
        if let Some(Some(slot)) = self.slots.get_mut(index) {
            slot.active = false;
        }
        true
    }

    /// Active tracks, ascending index.
    pub fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    pub fn warnings(&self) -> &[(u32, RoutingWarning)] {
        &self.warnings
    }

    /// Applications a composed desktop track cannot contain without
    /// duplicating a separated application (empty for other tracks).
    pub fn unseparable(&self, track: usize) -> Vec<String> {
        self.notes(track).unseparable
    }

    /// Applications of an application track that run more instances than
    /// are captured ([`desktop::MAX_PARTS`]); the surplus is not recorded
    /// (executable names, empty for other tracks).
    pub fn capped(&self, track: usize) -> Vec<String> {
        self.notes(track).capped
    }

    fn notes(&self, track: usize) -> PartNotes {
        self.slot(track)
            .and_then(|slot| slot.notes.as_ref())
            .and_then(|notes| notes.lock().ok().map(|notes| notes.clone()))
            .unwrap_or_default()
    }

    /// Streams currently feeding `track` (an application has one per root
    /// process, a composed desktop one per captured process).
    pub fn input_count(&self, track: usize) -> usize {
        self.slot(track).map_or(0, |slot| slot.inputs.len())
    }

    fn slot(&self, track: usize) -> Option<&Slot> {
        self.slots.get(track).and_then(Option::as_ref)
    }

    /// Capture that ended since the previous call.
    pub fn take_finished(&mut self) -> Vec<Finished> {
        std::mem::take(&mut self.finished)
    }

    /// Joins exited workers, adopts new composite parts and releases drained
    /// rings. Cheap; called from `read_frames`.
    fn maintain(&mut self) {
        self.retiring.retain(|worker| !worker.is_finished());
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let Some(current) = slot else { continue };
            // A composite's part channel disconnects once its thread exited.
            let mut parts_closed = true;
            if let Some(parts) = &current.new_inputs {
                loop {
                    match parts.try_recv() {
                        Ok(ring) => current.inputs.push(ring),
                        Err(TryRecvError::Empty) => {
                            parts_closed = false;
                            break;
                        }
                        Err(TryRecvError::Disconnected) => break,
                    }
                }
            }
            let mut i = 0;
            while i < current.inputs.len() {
                if current.inputs[i].consumer.is_finished() {
                    let ring = current.inputs.swap_remove(i);
                    self.removed_frames += ring.stats.frames.load(Ordering::Relaxed);
                    self.removed_dropped += ring.stats.dropped_frames.load(Ordering::Relaxed);
                    if current.active {
                        self.finished.push(Finished::Input {
                            track: index,
                            input: ring.key,
                        });
                    }
                } else {
                    i += 1;
                }
            }
            if !current.active && current.inputs.is_empty() && parts_closed {
                *slot = None;
                self.finished.push(Finished::Track(index));
            }
        }
    }

    /// Drains all available packets of all tracks, non-blocking. Returns the
    /// number of packets delivered.
    pub fn read_frames(&mut self, mut f: impl FnMut(AudioFrameRef<'_>)) -> usize {
        self.maintain();
        let mut count = 0;
        for (track, slot) in self.slots.iter_mut().enumerate() {
            let Some(slot) = slot else { continue };
            for ring in &mut slot.inputs {
                let channels = ring.consumer.channels();
                let input = ring.key;
                while ring
                    .consumer
                    .pop_with(|header, samples| {
                        f(AudioFrameRef {
                            track,
                            input,
                            timestamp: header.timestamp,
                            channels,
                            samples,
                            flags: header.flags,
                        });
                    })
                    .is_some()
                {
                    count += 1;
                }
            }
        }
        count
    }

    /// Latest peak/RMS of `track` (lock-free).
    pub fn levels(&self, track: usize) -> AudioLevels {
        self.slot(track)
            .map(|slot| slot.levels.load())
            .unwrap_or_default()
    }

    /// Highest peak of `track` since the previous call (lock-free); 0 when
    /// no audio arrived meanwhile. One reader per track (the meter).
    pub fn take_peak(&self, track: usize) -> f32 {
        self.slot(track).map_or(0.0, |slot| slot.levels.take_peak())
    }

    pub fn events(&self) -> &Receiver<AudioEvent> {
        &self.events
    }

    fn stop_threads(&mut self) {
        self.stopped = true;
        // Signal all first so the threads wind down in parallel.
        for (_, worker) in &self.workers {
            worker.signal_stop();
        }
        let workers: Vec<Worker> = self
            .workers
            .drain(..)
            .map(|(_, worker)| worker)
            .chain(self.retiring.drain(..))
            .collect();
        // Dropping joins (StreamThread and PartsThread both join on drop).
        drop(workers);
    }

    /// Stops producers, then drains their remaining packets before finalization.
    pub fn stop_and_drain(&mut self, f: impl FnMut(AudioFrameRef<'_>)) -> CaptureSummary {
        self.stop_threads();
        self.read_frames(f);
        self.summary()
    }

    /// Latched even if the bounded event channel drops the failure notification.
    pub fn had_source_failure(&self) -> bool {
        self.tracks.iter().any(|t| self.track_failed(t.index))
    }

    /// Whether `track` ever lost its source or failed (latched, independent of
    /// the lossy event channel). `false` for an unknown track. Applications
    /// that are not running are not a loss of the source in this sense: only
    /// a device that is gone (or a failed device stream) is latched.
    pub fn track_failed(&self, track: usize) -> bool {
        self.slot(track)
            .is_some_and(|slot| slot.levels.source_failed())
    }

    /// Persistent counters do not depend on delivery of lossy/throttled events.
    /// Monotonic: includes rings that were already released.
    pub fn dropped_frames(&self) -> u64 {
        self.removed_dropped
            + self
                .slots
                .iter()
                .flatten()
                .flat_map(|slot| &slot.inputs)
                .map(|ring| ring.stats.dropped_frames.load(Ordering::Relaxed))
                .sum::<u64>()
    }

    fn summary(&self) -> CaptureSummary {
        let per_track = |field: fn(&RingStats) -> &AtomicU64| -> Vec<u64> {
            self.tracks
                .iter()
                .map(|t| {
                    self.slot(t.index).map_or(0, |slot| {
                        slot.inputs
                            .iter()
                            .map(|ring| field(&ring.stats).load(Ordering::Relaxed))
                            .sum()
                    })
                })
                .collect()
        };
        CaptureSummary {
            frames: per_track(|s| &s.frames),
            dropped_frames: per_track(|s| &s.dropped_frames),
        }
    }

    /// Stops all threads and returns counters. Unread packets are discarded.
    pub fn stop(mut self) -> CaptureSummary {
        self.stop_threads();
        self.summary()
    }

    /// QPC time (100 ns) taken just before the tracks started: timeline origin.
    pub fn started_at(&self) -> i64 {
        self.started_at
    }
}

impl crate::live::TrackBackend for AudioCapture {
    fn add_track(&mut self, planned: &PlannedTrack) -> Result<usize, AudioError> {
        AudioCapture::add_track(self, planned)
    }

    fn remove_track(&mut self, index: usize) -> bool {
        AudioCapture::remove_track(self, index)
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop_threads();
    }
}

/// Capacity of the channel that carries the events of all parts of a track to
/// its worker. Parts report few events (one per change of state, at most one
/// overflow note a second each), and the worker drains it every tick; the
/// reserve covers a worker that is busy joining a part.
const PART_EVENT_CAPACITY: usize = 256;

/// What the worker of a parts track shares with the engine.
struct PartsEnv {
    track: usize,
    ring_ms: u32,
    /// New part rings, adopted by [`AudioCapture::maintain`].
    parts: SyncSender<InputRing>,
    events: SyncSender<AudioEvent>,
    wake: Option<SyncSender<()>>,
    keys: Arc<AtomicU64>,
    notes: Arc<Mutex<PartNotes>>,
    /// The track's levels (peaks of all parts) and failure latch.
    levels: Arc<LevelCell>,
}

/// The worker thread of a track captured by several streams (see
/// [`crate::parts`]): it polls the process table, starts and stops one
/// capture stream per part, each with its own ring handed to the engine over
/// `parts`, and reports the state of the whole track.
struct PartsThread {
    stop: Arc<OwnedHandle>,
    thread: Option<JoinHandle<()>>,
}

impl PartsThread {
    fn spawn(want: Want, env: PartsEnv) -> Result<Self, AudioError> {
        let stop = Arc::new(OwnedHandle::new_event(true)?);
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name(format!("clipper-parts-{}", env.track))
            .spawn(move || {
                let _com = ComGuard::init();
                let (part_events_tx, part_events) = sync_channel::<AudioEvent>(PART_EVENT_CAPACITY);
                let mut backend = EngineParts {
                    env,
                    stop: thread_stop,
                    part_events_tx,
                    part_events,
                };
                parts::run(want, Timing::DEFAULT, &mut backend);
            })
            .map_err(|e| AudioError::Os(format!("spawn parts thread: {e}")))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for PartsThread {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.stop.signal();
            let _ = thread.join();
        }
    }
}

impl PartHandle for StreamThread {
    fn signal_stop(&self) {
        StreamThread::signal_stop(self);
    }

    fn join(self: Box<Self>) {
        (*self).stop();
    }
}

/// [`PartsBackend`] on WASAPI, the process table and the audio sessions.
struct EngineParts {
    env: PartsEnv,
    stop: Arc<OwnedHandle>,
    /// Events of the part threads. Not the engine's: a part whose process
    /// exits is routine and must not mark the track as lost; the worker
    /// judges all of them (its `track` is the part id).
    part_events_tx: SyncSender<AudioEvent>,
    part_events: Receiver<AudioEvent>,
}

impl PartsBackend for EngineParts {
    fn processes(&mut self) -> Option<Vec<ProcessEntry>> {
        // A snapshot that failed reads as empty; a real table never is.
        Some(process::process_table()).filter(|table| !table.is_empty())
    }

    fn sessions(&mut self, device: Option<&str>) -> Result<Sessions, String> {
        sessions::session_pids(device).map_err(|e| e.to_string())
    }

    fn start_part(&mut self, id: usize, kind: &PartKind) -> Option<Box<dyn PartHandle>> {
        let (producer, consumer) = crate::ring::audio_ring(2, self.env.ring_ms);
        let stats = Arc::clone(consumer.stats());
        let thread = StreamThread::spawn_part(
            id,
            process::part_source(kind),
            producer,
            Arc::clone(&self.env.levels),
            self.part_events_tx.clone(),
            self.env.wake.clone(),
        )
        .ok()?;
        let ring = InputRing {
            key: self.env.keys.fetch_add(1, Ordering::Relaxed),
            consumer,
            stats,
        };
        // Bounded: if the engine stopped reading, the part is dropped (and
        // joined) again and the next poll tries once more.
        self.env.parts.try_send(ring).ok()?;
        Some(Box::new(thread))
    }

    fn part_states(&mut self, out: &mut Vec<(usize, PartState)>) {
        while let Ok(event) = self.part_events.try_recv() {
            let part = match &event {
                AudioEvent::TrackStarted { track }
                | AudioEvent::SourceLost { track, .. }
                | AudioEvent::DeviceChanged { track, .. }
                | AudioEvent::Overflow { track, .. }
                | AudioEvent::Failed { track, .. } => *track,
            };
            if let Some(state) = PartState::from_event(&event) {
                out.push((part, state));
            }
        }
    }

    fn emit(&mut self, state: &TrackState) {
        let track = self.env.track;
        let (event, device_loss) = match state {
            TrackState::Starting => return,
            TrackState::Capturing => (AudioEvent::TrackStarted { track }, false),
            TrackState::Lost { reason, device } => (
                AudioEvent::SourceLost {
                    track,
                    reason: reason.clone(),
                },
                *device,
            ),
            TrackState::Failed { message, device } => (
                AudioEvent::Failed {
                    track,
                    message: message.clone(),
                },
                *device,
            ),
        };
        // Only a render device that is gone counts against a recording; an
        // application that is not running does not.
        if device_loss {
            self.env.levels.mark_failed();
        }
        let _ = self.env.events.try_send(event);
        if let Some(wake) = &self.env.wake {
            let _ = wake.try_send(());
        }
    }

    fn notes(&mut self, notes: &PartNotes) {
        if let Ok(mut shared) = self.env.notes.lock() {
            shared.clone_from(notes);
        }
    }

    fn wait_stop(&mut self, timeout: Duration) -> bool {
        // SAFETY: `stop` is a valid event handle owned by the Arc.
        let wait = unsafe { WaitForSingleObject(self.stop.0, timeout.as_millis() as u32) };
        wait != WAIT_TIMEOUT
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AudioCapabilities, ProcessTarget, TrackContent};

    fn process_plan() -> RoutingPlan {
        RoutingPlan {
            tracks: vec![routing::PlannedTrack {
                source: 1,
                content: TrackContent::Application("a.exe".into()),
                stream: StreamPlan::ProcessInclude(ProcessTarget::Executable("a.exe".into())),
            }],
            warnings: Vec::new(),
        }
    }

    /// A replay session may start without any source: the capture then has no
    /// track and no thread, delivers nothing and can still gain tracks later.
    /// Manual recordings and the audio test keep refusing an empty plan.
    #[test]
    fn an_empty_capture_starts_only_for_a_replay() {
        let config = AudioConfig::default();
        assert_eq!(
            AudioCapture::start_plan(&RoutingPlan::default(), config, None).err(),
            Some(AudioError::NothingToCapture)
        );
        assert_eq!(
            AudioCapture::start(&AudioSelection::default(), config).err(),
            Some(AudioError::NothingToCapture)
        );
        let mut capture = AudioCapture::start_empty(config, None);
        assert!(capture.tracks().is_empty());
        assert!(capture.warnings().is_empty());
        assert_eq!(capture.read_frames(|_| panic!("no packet expected")), 0);
        assert!(capture.take_finished().is_empty());
        assert_eq!(capture.dropped_frames(), 0);
        assert!(!capture.had_source_failure());
        assert!(!capture.remove_track(0));
        assert!(capture.started_at() > 0);
        let summary = capture.stop();
        assert!(summary.frames.is_empty());
    }

    #[test]
    fn process_plan_is_refused_without_process_loopback() {
        let legacy = AudioCapabilities {
            process_loopback: false,
        };
        let modern = AudioCapabilities {
            process_loopback: true,
        };
        assert!(matches!(
            check_supported(&process_plan(), legacy),
            Err(AudioError::Unsupported(_))
        ));
        assert!(check_supported(&process_plan(), modern).is_ok());
        let endpoint = RoutingPlan {
            tracks: vec![routing::PlannedTrack {
                source: 1,
                content: TrackContent::DesktopFull,
                stream: StreamPlan::EndpointLoopback(None),
            }],
            warnings: Vec::new(),
        };
        assert!(check_supported(&endpoint, legacy).is_ok());
    }

    #[test]
    fn unavailable_endpoint_failure_stays_latched_without_consuming_notifications() {
        let plan = RoutingPlan {
            tracks: vec![routing::PlannedTrack {
                source: 1,
                content: crate::types::TrackContent::DesktopFull,
                stream: StreamPlan::EndpointLoopback(Some(
                    "clipper-nonexistent-test-endpoint".to_owned(),
                )),
            }],
            warnings: Vec::new(),
        };
        let capture = AudioCapture::start_plan(
            &plan,
            AudioConfig {
                event_capacity: 1,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !capture.had_source_failure() {
            assert!(
                std::time::Instant::now() < deadline,
                "source failure was not latched"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        while capture.events().try_recv().is_ok() {}
        assert!(capture.had_source_failure());
        capture.stop();
    }

    fn plan_of(stream: StreamPlan, content: TrackContent) -> RoutingPlan {
        RoutingPlan {
            tracks: vec![routing::PlannedTrack {
                source: 1,
                content,
                stream,
            }],
            warnings: Vec::new(),
        }
    }

    /// First event of `track` of `capture`, within a few seconds.
    fn first_event(capture: &AudioCapture) -> AudioEvent {
        capture
            .events()
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("an event")
    }

    /// The real parts worker against an application that does not run: no
    /// stream is opened (nothing to capture), the track is reported lost at
    /// the first poll, and an application that is not running is never a
    /// device loss. Removing the track returns at once; the worker joins.
    #[test]
    fn application_that_is_not_running_is_lost_but_not_latched() {
        let exe = "clipper-no-such-app-for-tests.exe";
        let plan = plan_of(
            StreamPlan::ProcessInclude(ProcessTarget::Executable(exe.into())),
            TrackContent::Application(exe.into()),
        );
        let mut capture = AudioCapture::start_plan(&plan, AudioConfig::default(), None).unwrap();
        match first_event(&capture) {
            AudioEvent::SourceLost { track: 0, reason } => {
                assert!(reason.contains("not running"), "{reason}")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(capture.input_count(0), 0);
        assert!(
            !capture.track_failed(0),
            "an exited app is not a device loss"
        );
        assert!(capture.capped(0).is_empty() && capture.unseparable(0).is_empty());
        let started = std::time::Instant::now();
        assert!(capture.remove_track(0));
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
        capture.stop();
    }

    /// A desktop remainder on a device that does not exist: nothing is
    /// captured (never another device), the loss is latched as a device
    /// loss, in composed mode (two exclusions: its sessions are asked for
    /// that device only, which is missing) and in endpoint mode (one
    /// exclusion that is not running).
    #[test]
    fn remainder_on_a_missing_device_is_a_latched_device_loss() {
        let bad = "clipper-nonexistent-test-endpoint";
        let exe = |name: &str| ProcessTarget::Executable(name.into());
        for excluded in [
            vec![
                exe("clipper-no-such-app-a.exe"),
                exe("clipper-no-such-app-b.exe"),
            ],
            vec![exe("clipper-no-such-app-a.exe")],
        ] {
            let plan = plan_of(
                StreamPlan::DesktopRemainder {
                    excluded,
                    device: Some(bad.to_owned()),
                },
                TrackContent::DesktopExcluding("x".into()),
            );
            let capture = AudioCapture::start_plan(&plan, AudioConfig::default(), None).unwrap();
            match first_event(&capture) {
                AudioEvent::SourceLost { track: 0, .. } => {}
                other => panic!("{other:?}"),
            }
            assert!(capture.track_failed(0));
            assert_eq!(capture.input_count(0), 0);
            capture.stop();
        }
    }
}
