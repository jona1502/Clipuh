//! The PipeWire thread of a capture: owns the main loop, the connection, the
//! registry feed and every capture stream, and keeps each track's captures in
//! step with the graph.
//!
//! Everything here runs on one thread and is driven by events: commands from
//! the engine, registry changes, stream state changes and a 100 ms tick (levels,
//! overflow reports, retries, reconnects). The only code on another thread is
//! the real-time `process` callback of the capture streams
//! ([`super::capture`]).
//!
//! Re-entrancy: PipeWire calls back synchronously from some requests (a
//! stream reports its state while it connects). Callbacks therefore never
//! touch the [`State`]; they queue a [`Notice`] in [`Signals`] and the code
//! that owns the state drains the queue ([`Core::run`]).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::main_loop::MainLoopRc;

use super::capture::{self, Capture, CaptureSpec, CaptureState, LEVEL_IDLE_NS};
use super::clock::monotonic_now_ticks;
use super::feed::{Feed, FeedOptions, Session, init, settle_requests};
use super::graph::Node;
use super::levels::LevelCell;
use super::plan::{self, Availability, Plan, SourceKey};
use super::procs::{Owner, ProcFs};
use crate::parts::{PartNotes, Reporter, TrackState};
use crate::ring::{AudioConsumer, RingStats, audio_ring};
use crate::types::{AudioError, AudioEvent, MicrophoneChoice, ProcessTarget};

/// Spacing of reconnect attempts while the daemon is not reachable.
const RECONNECT: Duration = Duration::from_secs(2);
/// A failed capture is dropped and tried again after this long.
const RETRY_FAILED: Duration = Duration::from_secs(2);
/// A capture that is still connecting after this long counts as failed.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Spacing of `Overflow` events per track.
const OVERFLOW_EVERY: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(100);

/// One capture stream's ring on the consumer side.
pub(super) struct InputRing {
    pub key: u64,
    pub consumer: AudioConsumer,
    pub stats: Arc<RingStats>,
}

/// From the PipeWire thread to the engine.
pub(super) enum RingMsg {
    Ring {
        track: usize,
        ring: InputRing,
    },
    /// No more rings will come for this removed track.
    Closed(usize),
}

/// What a track captures, from its routing plan.
#[derive(Clone, Debug)]
pub(super) enum TrackSpec {
    /// The monitor of an output device (`None`: the default, followed).
    Monitor {
        device: Option<String>,
    },
    Microphone(MicrophoneChoice),
    Application {
        target: ProcessTarget,
        label: String,
    },
    Remainder {
        excluded: Vec<ProcessTarget>,
        device: Option<String>,
    },
}

impl TrackSpec {
    /// Whether losing the source is the loss of an audio device (counted
    /// against a recording) rather than an application that is not running.
    fn is_device(&self) -> bool {
        !matches!(self, Self::Application { .. })
    }
}

pub(super) struct TrackDef {
    pub index: usize,
    pub spec: TrackSpec,
    pub levels: Arc<LevelCell>,
    pub notes: Arc<Mutex<PartNotes>>,
    /// Answered with the channel count the track captures (microphones).
    pub channels_reply: Option<SyncSender<u16>>,
}

pub(super) enum Command {
    Add(Box<TrackDef>),
    Remove(usize),
    Shutdown,
}

/// What the PipeWire thread shares with the engine.
pub(super) struct Env {
    pub events: SyncSender<AudioEvent>,
    pub wake: Option<SyncSender<()>>,
    pub rings: Sender<RingMsg>,
    pub keys: Arc<AtomicU64>,
    pub ring_ms: u32,
}

impl Env {
    fn emit(&self, event: AudioEvent) {
        let _ = self.events.try_send(event);
        if let Some(wake) = &self.wake {
            let _ = wake.try_send(());
        }
    }
}

/// The PipeWire thread. Dropping it stops and joins.
pub(super) struct Worker {
    sender: pw::channel::Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn spawn(env: Env) -> Result<Self, AudioError> {
        let (sender, receiver) = pw::channel::channel::<Command>();
        let thread = std::thread::Builder::new()
            .name("clipper-pipewire".into())
            .spawn(move || run_thread(env, receiver))
            .map_err(|e| AudioError::Os(format!("spawn PipeWire thread: {e}")))?;
        Ok(Self {
            sender,
            thread: Some(thread),
        })
    }

    pub fn send(&self, command: Command) -> bool {
        self.sender.send(command).is_ok()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = self.sender.send(Command::Shutdown);
            let _ = thread.join();
        }
    }
}

enum Notice {
    Stream { ring_key: u64, state: CaptureState },
}

/// Queues between callbacks and the state (see the module docs).
struct Signals {
    notices: RefCell<VecDeque<Notice>>,
    dirty: Cell<bool>,
    busy: Cell<bool>,
    poke: pw::channel::Sender<()>,
}

impl Signals {
    fn wake(&self) {
        // While the state is running it drains the queues itself; sending
        // from inside the poke callback would also deadlock the channel.
        if !self.busy.get() {
            let _ = self.poke.send(());
        }
    }

    fn notice(&self, notice: Notice) {
        self.notices.borrow_mut().push_back(notice);
        self.wake();
    }

    fn mark_dirty(&self) {
        self.dirty.set(true);
        self.wake();
    }
}

struct Conn {
    // Captures live in the tracks and are dropped before this.
    feed: Feed,
    _settle: pw::core::Listener,
    session: Session,
    ready: Rc<Cell<bool>>,
}

struct TrackRt {
    def: TrackDef,
    captures: Vec<Capture>,
    reporter: Reporter,
    last_device: Option<String>,
    /// Keys whose capture failed, and when (not retried before
    /// [`RETRY_FAILED`]).
    failed: HashMap<SourceKey, Instant>,
    last_overflow: Instant,
    capped: Vec<String>,
    /// The state the last pass computed.
    state: TrackState,
}

struct State {
    env: Env,
    mainloop: MainLoopRc,
    signals: Rc<Signals>,
    conn: Option<Conn>,
    connect_error: Option<String>,
    next_connect: Instant,
    tracks: BTreeMap<usize, TrackRt>,
    owners: HashMap<u32, (u64, Rc<Owner>)>,
}

/// The state behind its borrow, with the queue draining logic.
struct Core {
    state: RefCell<State>,
    signals: Rc<Signals>,
}

impl Core {
    /// Runs `f` on the state, then everything it caused: stream notices and
    /// a pending reconcile.
    fn run(&self, f: impl FnOnce(&mut State)) {
        if self.signals.busy.replace(true) {
            // Re-entered from a callback of our own request: queue only.
            self.signals.dirty.set(true);
            return;
        }
        {
            let mut state = self.state.borrow_mut();
            f(&mut state);
            loop {
                let notice = self.signals.notices.borrow_mut().pop_front();
                if let Some(notice) = notice {
                    state.notice(notice);
                } else if self.signals.dirty.replace(false) {
                    state.reconcile_all();
                } else {
                    break;
                }
            }
        }
        self.signals.busy.set(false);
    }
}

fn run_thread(env: Env, receiver: pw::channel::Receiver<Command>) {
    init();
    let Ok(mainloop) = MainLoopRc::new(None) else {
        env.emit(AudioEvent::Failed {
            track: 0,
            message: "PipeWire main loop could not be created".into(),
        });
        return;
    };
    let (poke, poke_receiver) = pw::channel::channel::<()>();
    let signals = Rc::new(Signals {
        notices: RefCell::default(),
        dirty: Cell::new(false),
        busy: Cell::new(false),
        poke,
    });
    let core = Rc::new(Core {
        state: RefCell::new(State {
            env,
            mainloop: mainloop.clone(),
            signals: Rc::clone(&signals),
            conn: None,
            connect_error: None,
            next_connect: Instant::now(),
            tracks: BTreeMap::new(),
            owners: HashMap::new(),
        }),
        signals: Rc::clone(&signals),
    });
    let weak = Rc::downgrade(&core);
    let _commands = receiver.attach(mainloop.loop_(), {
        let weak = weak.clone();
        move |command| {
            if let Some(core) = weak.upgrade() {
                core.run(|state| state.command(command));
            }
        }
    });
    let _pokes = poke_receiver.attach(mainloop.loop_(), {
        let weak = weak.clone();
        move |()| {
            if let Some(core) = weak.upgrade() {
                core.run(|_| {});
            }
        }
    });
    let timer = mainloop.loop_().add_timer({
        let weak = weak.clone();
        move |_| {
            if let Some(core) = weak.upgrade() {
                core.run(State::tick);
            }
        }
    });
    timer.update_timer(Some(Duration::from_millis(1)), Some(TICK));
    mainloop.run();
    // Streams first, then the connection.
    core.run(State::shutdown);
}

fn is_ready(conn: &Option<Conn>) -> bool {
    conn.as_ref().is_some_and(|c| c.ready.get())
}

impl State {
    fn command(&mut self, command: Command) {
        match command {
            Command::Add(def) => {
                let index = def.index;
                self.tracks.insert(
                    index,
                    TrackRt {
                        def: *def,
                        captures: Vec::new(),
                        reporter: Reporter::default(),
                        last_device: None,
                        failed: HashMap::new(),
                        last_overflow: Instant::now(),
                        capped: Vec::new(),
                        state: TrackState::Starting,
                    },
                );
                if is_ready(&self.conn) {
                    self.reconcile(index);
                } else {
                    self.report_connection(index);
                }
            }
            Command::Remove(index) => {
                if let Some(track) = self.tracks.remove(&index) {
                    // Dropping the captures finishes their rings.
                    drop(track);
                    let _ = self.env.rings.send(RingMsg::Closed(index));
                }
            }
            Command::Shutdown => self.mainloop.quit(),
        }
    }

    fn shutdown(&mut self) {
        self.tracks.clear();
        self.conn = None;
    }

    // ---- connection ------------------------------------------------------

    fn try_connect(&mut self) {
        match Session::connect_on(&self.mainloop, false) {
            Ok(session) => {
                self.connect_error = None;
                let signals = Rc::clone(&self.signals);
                let feed = Feed::start(&session.core, FeedOptions::default(), move || {
                    signals.mark_dirty();
                });
                let ready = Rc::new(Cell::new(false));
                let listener_ready = Rc::clone(&ready);
                let signals = Rc::clone(&self.signals);
                // The replay of the registry and of the metadata is complete
                // after two round trips; only then can "not running" or
                // "no such device" be said.
                let settle = settle_requests(&session, 2, move || {
                    listener_ready.set(true);
                    signals.mark_dirty();
                });
                self.conn = Some(Conn {
                    feed,
                    _settle: settle,
                    session,
                    ready,
                });
            }
            Err(error) => {
                self.connect_error = Some(error.to_string());
                self.next_connect = Instant::now() + RECONNECT;
                let indexes: Vec<usize> = self.tracks.keys().copied().collect();
                for index in indexes {
                    self.report_connection(index);
                }
            }
        }
    }

    /// The daemon is gone: every capture ends, the tracks wait for it.
    fn lose_connection(&mut self, reason: String) {
        for track in self.tracks.values_mut() {
            track.captures.clear();
            track.failed.clear();
        }
        self.owners.clear();
        self.conn = None;
        self.connect_error = Some(reason);
        self.next_connect = Instant::now() + RECONNECT;
        let indexes: Vec<usize> = self.tracks.keys().copied().collect();
        for index in indexes {
            self.report_connection(index);
        }
    }

    /// Reports a track as failed because there is no connection.
    fn report_connection(&mut self, index: usize) {
        let message = self
            .connect_error
            .clone()
            .unwrap_or_else(|| "PipeWire is starting".to_owned());
        if self.connect_error.is_none() {
            return;
        }
        let Some(track) = self.tracks.get_mut(&index) else {
            return;
        };
        let state = TrackState::Failed {
            message,
            device: track.def.spec.is_device(),
        };
        Self::announce(&self.env, track, state);
    }

    // ---- events ----------------------------------------------------------

    fn announce(env: &Env, track: &mut TrackRt, state: TrackState) {
        track.state = state.clone();
        let Some(news) = track.reporter.update(state) else {
            return;
        };
        let index = track.def.index;
        let (event, device) = match news {
            TrackState::Starting => return,
            TrackState::Capturing => (AudioEvent::TrackStarted { track: index }, false),
            TrackState::Lost { reason, device } => (
                AudioEvent::SourceLost {
                    track: index,
                    reason,
                },
                device,
            ),
            TrackState::Failed { message, device } => (
                AudioEvent::Failed {
                    track: index,
                    message,
                },
                device,
            ),
        };
        if device {
            track.def.levels.mark_failed();
        }
        env.emit(event);
    }

    fn notice(&mut self, notice: Notice) {
        let Notice::Stream { ring_key, state } = notice;
        let Some(track) = self
            .tracks
            .values_mut()
            .find(|t| t.captures.iter().any(|c| c.ring_key == ring_key))
        else {
            return;
        };
        if let Some(capture) = track.captures.iter_mut().find(|c| c.ring_key == ring_key) {
            // An error is final for this capture; a later "unconnected"
            // (the stream tearing down) must not hide it.
            if !matches!(capture.state, CaptureState::Error(_)) {
                capture.state = state;
            }
        }
        let index = track.def.index;
        self.refresh_state(index);
    }

    // ---- reconcile -------------------------------------------------------

    fn reconcile_all(&mut self) {
        if !is_ready(&self.conn) {
            return;
        }
        if let Some(conn) = &self.conn {
            let graph = conn.feed.graph.borrow();
            self.owners
                .retain(|id, (serial, _)| graph.node(*id).is_some_and(|n| n.serial == *serial));
        }
        self.answer_channel_queries();
        let indexes: Vec<usize> = self.tracks.keys().copied().collect();
        for index in indexes {
            self.reconcile(index);
        }
    }

    fn answer_channel_queries(&mut self) {
        let Some(conn) = &self.conn else { return };
        let graph = conn.feed.graph.borrow();
        for track in self.tracks.values_mut() {
            if let Some(reply) = track.def.channels_reply.take() {
                let channels = match &track.def.spec {
                    TrackSpec::Microphone(choice) => {
                        let device = match choice {
                            MicrophoneChoice::Default => None,
                            MicrophoneChoice::Device(id) => Some(id.as_str()),
                        };
                        graph
                            .resolve_source(device)
                            .and_then(Node::channels)
                            .map_or(2, |c| c.clamp(1, 2))
                    }
                    _ => 2,
                };
                let _ = reply.try_send(channels);
            }
        }
    }

    fn plan_for(&mut self, spec: &TrackSpec) -> Option<Plan> {
        let conn = self.conn.as_ref()?;
        let graph = conn.feed.graph.borrow();
        let owners = &mut self.owners;
        let mut owner_of = |node: &Node| -> Rc<Owner> {
            if let Some((serial, owner)) = owners.get(&node.id)
                && *serial == node.serial
            {
                return Rc::clone(owner);
            }
            let owner = Rc::new(Owner::of(&graph.identity(node), &ProcFs));
            owners.insert(node.id, (node.serial, Rc::clone(&owner)));
            owner
        };
        Some(match spec {
            TrackSpec::Monitor { device } => plan::monitor(&graph, device.as_deref()),
            TrackSpec::Microphone(choice) => plan::microphone(&graph, choice),
            TrackSpec::Application { target, label } => {
                plan::application(&graph, &mut owner_of, target, label)
            }
            TrackSpec::Remainder { excluded, device } => {
                plan::remainder(&graph, &mut owner_of, excluded, device.as_deref())
            }
        })
    }

    fn reconcile(&mut self, index: usize) {
        let Some(spec) = self.tracks.get(&index).map(|t| t.def.spec.clone()) else {
            return;
        };
        let Some(plan) = self.plan_for(&spec) else {
            return;
        };
        let Some(core) = self.conn.as_ref().map(|c| c.session.core.clone()) else {
            return;
        };
        let signals = Rc::clone(&self.signals);
        let State { env, tracks, .. } = self;
        let Some(track) = tracks.get_mut(&index) else {
            return;
        };

        // Stop what is no longer wanted first: a switch from the monitor to
        // composed streams leaves a gap, never an overlap.
        track
            .captures
            .retain(|c| plan.wants.iter().any(|w| w.key == c.key));
        track.failed.retain(|_, at| at.elapsed() < RETRY_FAILED);
        for want in &plan.wants {
            if track.captures.iter().any(|c| c.key == want.key)
                || track.failed.contains_key(&want.key)
            {
                continue;
            }
            let monitor = matches!(want.key, SourceKey::Monitor(_));
            let microphone = matches!(want.key, SourceKey::Device(_));
            let channels = if microphone {
                // Never more channels than the device has.
                self.conn.as_ref().map_or(2, |c| {
                    let graph = c.feed.graph.borrow();
                    graph
                        .nodes()
                        .find(|n| n.serial == want.target)
                        .and_then(Node::channels)
                        .map_or(2, |c| c.clamp(1, 2))
                })
            } else {
                2
            };
            let ring_key = env.keys.fetch_add(1, Ordering::Relaxed);
            let (producer, consumer) = audio_ring(channels, env.ring_ms);
            let stats = Arc::clone(consumer.stats());
            let capture_spec = CaptureSpec {
                key: want.key,
                target: want.target,
                monitor,
                passive: !microphone,
                channels,
                label: want.label.clone(),
                name: format!("clipuh-capture-{index}-{ring_key}"),
            };
            let weak_signals = Rc::downgrade(&signals);
            let started = capture::start(
                &core,
                &capture_spec,
                ring_key,
                producer,
                Arc::clone(&track.def.levels),
                env.wake.clone(),
                move |ring_key, state| {
                    if let Some(signals) = weak_signals.upgrade() {
                        signals.notice(Notice::Stream { ring_key, state });
                    }
                },
            );
            match started {
                Ok(capture) => {
                    let _ = env.rings.send(RingMsg::Ring {
                        track: index,
                        ring: InputRing {
                            key: ring_key,
                            consumer,
                            stats,
                        },
                    });
                    track.captures.push(capture);
                }
                Err(message) => {
                    track.failed.insert(want.key, Instant::now());
                    Self::announce(
                        env,
                        track,
                        TrackState::Failed {
                            message,
                            device: spec.is_device(),
                        },
                    );
                    return;
                }
            }
        }

        if let Ok(mut notes) = track.def.notes.lock() {
            notes.capped.clone_from(&plan.capped);
            notes.unseparable.clear();
        }
        track.capped.clone_from(&plan.capped);
        if let Some(device) = &plan.device {
            if track
                .last_device
                .as_ref()
                .is_some_and(|last| last != device)
            {
                env.emit(AudioEvent::DeviceChanged {
                    track: index,
                    device: device.clone(),
                });
            }
            track.last_device = Some(device.clone());
        }
        self.apply_plan_state(index, &plan);
    }

    fn apply_plan_state(&mut self, index: usize, plan: &Plan) {
        let State { env, tracks, .. } = self;
        let Some(track) = tracks.get_mut(&index) else {
            return;
        };
        let state = match &plan.availability {
            Availability::Lost { reason, device } => TrackState::Lost {
                reason: reason.clone(),
                device: *device,
            },
            Availability::Capturing => Self::capture_state(track, plan.wants.is_empty()),
        };
        Self::announce(env, track, state);
    }

    fn capture_state(track: &TrackRt, quiet: bool) -> TrackState {
        if quiet
            || track
                .captures
                .iter()
                .any(|c| c.state == CaptureState::Ready)
        {
            return TrackState::Capturing;
        }
        let failure = track.captures.iter().find_map(|c| match &c.state {
            CaptureState::Error(message) => Some(message.clone()),
            _ => None,
        });
        match failure {
            Some(message) => TrackState::Failed {
                message,
                device: track.def.spec.is_device(),
            },
            None => TrackState::Starting,
        }
    }

    /// Re-evaluates a track after one of its streams changed state.
    fn refresh_state(&mut self, index: usize) {
        let State { env, tracks, .. } = self;
        let Some(track) = tracks.get_mut(&index) else {
            return;
        };
        // A track that is lost (nothing wanted) keeps that state.
        if matches!(track.state, TrackState::Lost { .. }) && track.captures.is_empty() {
            return;
        }
        let state = Self::capture_state(track, track.captures.is_empty());
        Self::announce(env, track, state);
    }

    // ---- tick ------------------------------------------------------------

    fn tick(&mut self) {
        let now = Instant::now();
        if let Some(conn) = &self.conn {
            if let Some(reason) = conn.session.lost_reason() {
                self.lose_connection(reason);
                return;
            }
        } else if now >= self.next_connect {
            self.try_connect();
        }
        let now_ns = monotonic_now_ticks() * 100;
        let mut retry = false;
        let State { env, tracks, .. } = self;
        for track in tracks.values_mut() {
            let index = track.def.index;
            // Levels fall back to zero when nothing arrives.
            let last = track
                .captures
                .iter()
                .map(|c| c.shared.last_packet_ns.load(Ordering::Relaxed))
                .max()
                .unwrap_or(0);
            if last == 0 || now_ns - last > LEVEL_IDLE_NS {
                track.def.levels.store(crate::types::AudioLevels::default());
            }
            // Captures that cannot connect or broke are dropped and retried.
            for capture in &mut track.captures {
                if capture.state == CaptureState::Starting
                    && capture.started.elapsed() > CONNECT_TIMEOUT
                {
                    capture.state = CaptureState::Error(format!(
                        "Could not connect to {} in time",
                        capture.label
                    ));
                    retry = true;
                }
            }
            let before = track.captures.len();
            let mut dropped_errors = Vec::new();
            track.captures.retain(|c| {
                let expired = matches!(c.state, CaptureState::Error(_))
                    && c.started.elapsed() > CONNECT_TIMEOUT.min(RETRY_FAILED) + RETRY_FAILED;
                if expired {
                    dropped_errors.push(c.key);
                }
                !expired
            });
            if track.captures.len() != before {
                retry = true;
            }
            // Ring overflow, at most once a second.
            if track.last_overflow.elapsed() >= OVERFLOW_EVERY {
                let mut frames = 0;
                for capture in &mut track.captures {
                    let dropped = capture.stats.dropped_frames.load(Ordering::Relaxed);
                    frames += dropped - capture.reported_dropped;
                    capture.reported_dropped = dropped;
                }
                track.last_overflow = Instant::now();
                if frames > 0 {
                    env.emit(AudioEvent::Overflow {
                        track: index,
                        frames,
                    });
                }
            }
        }
        if retry {
            self.signals.dirty.set(true);
        }
    }
}
