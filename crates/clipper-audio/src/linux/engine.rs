//! Public capture engine (Linux): plans routing, owns the rings and one
//! PipeWire thread, and hands packets to the consumer without blocking.
//!
//! The API mirrors the Windows engine. Tracks can be added and removed while
//! capture runs; track indexes are never reused within one capture, so a late
//! event or packet of a removed track can never be taken for a newer one. A
//! track may be captured by several PipeWire streams (every stream of an
//! application, the streams that make up a desktop remainder); each has its
//! own ring and key ([`AudioFrameRef::input`]).
//!
//! Nothing here blocks on PipeWire except [`AudioCapture::add_track`] of a
//! microphone, which waits at most [`CHANNELS_WAIT`] to learn the device's
//! channel count.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::clock::monotonic_now_ticks;
use super::levels::LevelCell;
use super::rt::{Command, Env, InputRing, RingMsg, TrackDef, TrackSpec, Worker};
use crate::parts::PartNotes;
use crate::routing::{self, PlannedTrack, RoutingPlan, RoutingWarning, StreamPlan};
use crate::types::{
    AudioConfig, AudioError, AudioEvent, AudioFrameRef, AudioLevels, AudioSelection, SAMPLE_RATE,
    TrackContent, TrackInfo,
};

/// How long `add_track` of a microphone waits for the device's channel count.
const CHANNELS_WAIT: Duration = Duration::from_millis(400);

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

struct Slot {
    inputs: Vec<InputRing>,
    levels: Arc<LevelCell>,
    notes: Arc<Mutex<PartNotes>>,
    /// `false` once removed: kept only until its rings are drained.
    active: bool,
    /// The PipeWire thread sent everything it will ever send for this track.
    closed: bool,
}

/// Running audio capture: one PipeWire thread, one ring per capture stream.
pub struct AudioCapture {
    /// Indexed by track index; `None` once removed and drained.
    slots: Vec<Option<Slot>>,
    /// Infos of the active tracks, ascending index.
    tracks: Vec<TrackInfo>,
    warnings: Vec<(u32, RoutingWarning)>,
    /// Started with the first track.
    worker: Option<Worker>,
    rings: Receiver<RingMsg>,
    rings_tx: std::sync::mpsc::Sender<RingMsg>,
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

fn spec_of(planned: &PlannedTrack) -> TrackSpec {
    match &planned.stream {
        StreamPlan::EndpointLoopback(device) => TrackSpec::Monitor {
            device: device.clone(),
        },
        StreamPlan::Microphone(choice) => TrackSpec::Microphone(choice.clone()),
        StreamPlan::ProcessInclude(target) => TrackSpec::Application {
            target: target.clone(),
            label: match &planned.content {
                TrackContent::Application(name) => name.clone(),
                other => other.label(),
            },
        },
        StreamPlan::DesktopRemainder { excluded, device } => TrackSpec::Remainder {
            excluded: excluded.clone(),
            device: device.clone(),
        },
    }
}

impl AudioCapture {
    /// Plans routing for `selection` and starts it (no consumer wake-up).
    pub fn start(selection: &AudioSelection, config: AudioConfig) -> Result<Self, AudioError> {
        let plan = routing::plan(selection, super::capabilities());
        Self::start_plan(&plan, config, None)
    }

    /// Starts exactly `plan`, waking the consumer only when packets/events
    /// arrive. A source that is not available (an application that is not
    /// running, a device that is gone) does not fail the start: its track
    /// reports `SourceLost` and starts as soon as the source appears. A plan
    /// without tracks is refused (`NothingToCapture`); an instant replay that
    /// may start without one uses [`Self::start_empty`].
    pub fn start_plan(
        plan: &RoutingPlan,
        config: AudioConfig,
        wake: Option<SyncSender<()>>,
    ) -> Result<Self, AudioError> {
        if plan.tracks.is_empty() {
            return Err(AudioError::NothingToCapture);
        }
        let mut this = Self::new(plan.warnings.clone(), config, wake);
        for planned in &plan.tracks {
            // On error `this` is dropped, which stops the PipeWire thread.
            this.add_track(planned)?;
        }
        Ok(this)
    }

    /// A capture without any track: no thread runs and nothing is delivered
    /// until [`Self::add_track`] starts one.
    pub fn start_empty(config: AudioConfig, wake: Option<SyncSender<()>>) -> Self {
        Self::new(Vec::new(), config, wake)
    }

    fn new(
        warnings: Vec<(u32, RoutingWarning)>,
        config: AudioConfig,
        wake: Option<SyncSender<()>>,
    ) -> Self {
        // Taken before any stream starts so no packet predates the origin.
        let started_at = monotonic_now_ticks();
        let (events_tx, events) = sync_channel(config.event_capacity.max(1));
        let (rings_tx, rings) = channel();
        Self {
            slots: Vec::new(),
            tracks: Vec::new(),
            warnings,
            worker: None,
            rings,
            rings_tx,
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

    fn worker(&mut self) -> Result<&Worker, AudioError> {
        if self.worker.is_none() {
            self.worker = Some(Worker::spawn(Env {
                events: self.events_tx.clone(),
                wake: self.wake.clone(),
                rings: self.rings_tx.clone(),
                keys: Arc::clone(&self.next_key),
                ring_ms: self.config.ring_ms,
            })?);
        }
        Ok(self.worker.as_ref().expect("just created"))
    }

    /// Starts one more track while capture runs and returns its index (new,
    /// never reused). Its packets carry `CLOCK_MONOTONIC` times like every
    /// other track, so it joins the shared timeline from its first packet on.
    /// The stream opens on the PipeWire thread and reports `TrackStarted` /
    /// `SourceLost` / `Failed` through [`Self::events`].
    pub fn add_track(&mut self, planned: &PlannedTrack) -> Result<usize, AudioError> {
        if self.stopped {
            return Err(AudioError::SourceUnavailable(
                "audio capture already stopped".to_owned(),
            ));
        }
        let index = self.slots.len();
        let levels = Arc::new(LevelCell::default());
        let notes = Arc::new(Mutex::new(PartNotes::default()));
        let spec = spec_of(planned);
        let microphone = matches!(spec, TrackSpec::Microphone(_));
        let (reply_tx, reply_rx) = sync_channel(1);
        let def = TrackDef {
            index,
            spec,
            levels: Arc::clone(&levels),
            notes: Arc::clone(&notes),
            channels_reply: microphone.then_some(reply_tx),
        };
        // The slot exists before the thread can send a ring for it.
        self.slots.push(Some(Slot {
            inputs: Vec::new(),
            levels,
            notes,
            active: true,
            closed: false,
        }));
        let sent = self.worker()?.send(Command::Add(Box::new(def)));
        if !sent {
            self.slots.pop();
            return Err(AudioError::Os("PipeWire thread is not running".to_owned()));
        }
        let channels = if microphone {
            reply_rx.recv_timeout(CHANNELS_WAIT).unwrap_or(2)
        } else {
            2
        };
        self.tracks.push(TrackInfo {
            index,
            source: planned.source,
            content: planned.content.clone(),
            channels,
            sample_rate: SAMPLE_RATE,
        });
        Ok(index)
    }

    /// Stops track `index` without waiting for its streams. Packets it already
    /// captured are still delivered by [`Self::read_frames`]; once drained,
    /// [`Finished::Track`] is reported. Unknown or removed indexes are
    /// ignored. Returns whether a track was removed.
    pub fn remove_track(&mut self, index: usize) -> bool {
        let Some(Some(slot)) = self.slots.get_mut(index) else {
            return false;
        };
        if !slot.active {
            return false;
        }
        slot.active = false;
        if let Some(worker) = &self.worker {
            worker.send(Command::Remove(index));
        }
        self.tracks.retain(|t| t.index != index);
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
    /// duplicating a separated application. Always empty on PipeWire: a
    /// desktop remainder is composed per stream, and a stream belongs to
    /// exactly one side.
    pub fn unseparable(&self, track: usize) -> Vec<String> {
        self.notes(track).unseparable
    }

    /// Applications of an application track that play more streams than are
    /// captured ([`crate::desktop::MAX_PARTS`]); the surplus is not recorded.
    pub fn capped(&self, track: usize) -> Vec<String> {
        self.notes(track).capped
    }

    fn notes(&self, track: usize) -> PartNotes {
        self.slot(track)
            .and_then(|slot| slot.notes.lock().ok().map(|notes| notes.clone()))
            .unwrap_or_default()
    }

    /// Streams currently feeding `track`.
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

    /// Adopts new rings and releases drained ones. Cheap; called from
    /// `read_frames`.
    fn maintain(&mut self) {
        while let Ok(message) = self.rings.try_recv() {
            match message {
                RingMsg::Ring { track, ring } => {
                    if let Some(Some(slot)) = self.slots.get_mut(track) {
                        slot.inputs.push(ring);
                    }
                }
                RingMsg::Closed(track) => {
                    if let Some(Some(slot)) = self.slots.get_mut(track) {
                        slot.closed = true;
                    }
                }
            }
        }
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let Some(current) = slot else { continue };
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
            if !current.active && current.inputs.is_empty() && current.closed {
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
        // Dropping the worker stops the PipeWire thread and joins it (every
        // capture stream is destroyed first).
        self.worker = None;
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
    /// the lossy event channel). `false` for an unknown track. An application
    /// that is not running is not a loss of the source in this sense: only a
    /// device that is gone (or failed) is latched.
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
        let per_track = |field: fn(&crate::ring::RingStats) -> &AtomicU64| -> Vec<u64> {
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

    /// `CLOCK_MONOTONIC` time (100 ns) taken just before the tracks started:
    /// timeline origin.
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A replay session may start without any source: the capture then has no
    /// track and no thread, delivers nothing and can still gain tracks later.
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
    fn plans_map_to_track_specs() {
        use crate::types::{MicrophoneChoice, ProcessTarget};
        let planned = |stream, content| PlannedTrack {
            source: 1,
            content,
            stream,
        };
        assert!(matches!(
            spec_of(&planned(
                StreamPlan::EndpointLoopback(None),
                TrackContent::DesktopFull
            )),
            TrackSpec::Monitor { device: None }
        ));
        assert!(matches!(
            spec_of(&planned(
                StreamPlan::Microphone(MicrophoneChoice::Default),
                TrackContent::Microphone
            )),
            TrackSpec::Microphone(MicrophoneChoice::Default)
        ));
        match spec_of(&planned(
            StreamPlan::ProcessInclude(ProcessTarget::Executable("firefox".into())),
            TrackContent::Application("firefox".into()),
        )) {
            TrackSpec::Application { label, .. } => assert_eq!(label, "firefox"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            spec_of(&planned(
                StreamPlan::DesktopRemainder {
                    excluded: vec![ProcessTarget::Pid(3)],
                    device: Some("d".into())
                },
                TrackContent::DesktopExcluding("x".into())
            )),
            TrackSpec::Remainder { .. }
        ));
    }
}
