//! Tracks that are captured by several streams ("parts").
//!
//! An application source captures one INCLUDE stream per root process of its
//! executable, and a desktop remainder (everything except some applications)
//! is composed from endpoint loopback, one EXCLUDE stream or several INCLUDE
//! streams, depending on what runs (see [`crate::desktop`]). Both are driven
//! by the same worker: it polls the process table, starts and stops parts,
//! collects what every part reports and condenses it into the one state the
//! track shows to the rest of the application.
//!
//! This module is platform independent. The decisions are pure ([`aggregate`],
//! [`Reporter`], [`crate::desktop::app_parts`],
//! [`crate::desktop::remainder_plan`]); the loop ([`PartsWorker`]) talks to the
//! operating system only through [`PartsBackend`], which the tests replace by a
//! fake.
//!
//! Threading: every blocking step (waiting for a part's thread to exit, which
//! can take as long as a stream activation) happens on the worker's own
//! thread. The thread that owns the capture only signals the worker's stop
//! event; the worker interrupts its parts and joins them itself.

use std::time::{Duration, Instant};

use crate::desktop::{self, ProcessEntry, Sessions};
use crate::routing::StreamPlan;
use crate::types::{AudioEvent, ProcessTarget};

/// One capture stream of a multi-stream track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartKind {
    /// Process loopback INCLUDE of the tree of this process. `exe` (ASCII
    /// lowercase) is the executable the process had when it was planned: a
    /// pid that was reused by another program is never captured.
    Include { pid: u32, exe: String },
    /// Process loopback EXCLUDE of the tree of this process (system-wide).
    Exclude { pid: u32, exe: String },
    /// Endpoint loopback of a render device (`None` follows the default).
    Endpoint { device: Option<String> },
}

/// What one part reports about its stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartState {
    /// Opening, not streaming yet.
    Starting,
    Streaming,
    /// The source is gone or cannot be opened right now; the part retries.
    Lost(String),
    /// The stream could not be opened (reported once, the part retries).
    Failed(String),
}

impl PartState {
    /// The state change an event of a part's stream thread stands for.
    pub fn from_event(event: &AudioEvent) -> Option<Self> {
        match event {
            AudioEvent::TrackStarted { .. } => Some(Self::Streaming),
            AudioEvent::SourceLost { reason, .. } => Some(Self::Lost(reason.clone())),
            AudioEvent::Failed { message, .. } => Some(Self::Failed(message.clone())),
            AudioEvent::DeviceChanged { .. } | AudioEvent::Overflow { .. } => None,
        }
    }
}

/// What a track as a whole is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackState {
    /// Nothing to report yet.
    Starting,
    /// At least one part streams, or the track is legitimately quiet.
    Capturing,
    /// Nothing is captured right now. `device`: the cause is a render device
    /// and not an application that is not running (only that is a loss that
    /// callers may count against the recording).
    Lost { reason: String, device: bool },
    /// Every part that exists failed to open. `device`: as for `Lost`.
    Failed { message: String, device: bool },
}

/// How the parts of a track are judged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// An application source: parts are its running instances. An activation
    /// error while an instance runs is an error of the source.
    Application,
    /// A desktop remainder: applications come and go; a process that cannot
    /// be captured only means that its audio is missing.
    Remainder,
}

/// Condenses the states of `parts` into the state of the track. `idle` is the
/// state of a track without any part (an application that is not running is
/// lost; a composed desktop nobody plays through is merely quiet).
///
/// A part that is gone while another one still streams is not a loss.
pub fn aggregate<'a>(
    role: Role,
    idle: &TrackState,
    parts: impl IntoIterator<Item = (&'a PartKind, &'a PartState)>,
) -> TrackState {
    let parts: Vec<(&PartKind, &PartState)> = parts.into_iter().collect();
    if parts.is_empty() {
        return idle.clone();
    }
    let any = |wanted: &PartState| parts.iter().any(|(_, state)| *state == wanted);
    if any(&PartState::Streaming) {
        return TrackState::Capturing;
    }
    if any(&PartState::Starting) {
        return TrackState::Starting;
    }
    // Every part is gone or failed. A part that captures a whole remainder
    // speaks for the track (an endpoint part is a device).
    if let Some((kind, state)) = parts
        .iter()
        .find(|(kind, _)| !matches!(kind, PartKind::Include { .. }))
    {
        let device = matches!(kind, PartKind::Endpoint { .. });
        return match state {
            PartState::Failed(message) => TrackState::Failed {
                message: message.clone(),
                device,
            },
            PartState::Lost(reason) => TrackState::Lost {
                reason: reason.clone(),
                device,
            },
            PartState::Starting | PartState::Streaming => TrackState::Starting,
        };
    }
    let first_failure = parts.iter().find_map(|(_, state)| match state {
        PartState::Failed(message) => Some(message),
        _ => None,
    });
    match (role, first_failure) {
        (Role::Application, Some(message)) => TrackState::Failed {
            message: message.clone(),
            device: false,
        },
        (Role::Remainder, Some(message)) => TrackState::Lost {
            reason: format!("An application could not be captured: {message}"),
            device: false,
        },
        (_, None) => TrackState::Lost {
            reason: parts
                .iter()
                .find_map(|(_, state)| match state {
                    PartState::Lost(reason) => Some(reason.clone()),
                    _ => None,
                })
                .unwrap_or_default(),
            device: false,
        },
    }
}

/// Turns the stream of track states into events: a state is passed on only
/// when it differs from the last one passed on, and `Starting` never is.
#[derive(Debug, Default)]
pub struct Reporter {
    last: Option<TrackState>,
}

impl Reporter {
    /// The state to announce, if `state` is news.
    pub fn update(&mut self, state: TrackState) -> Option<TrackState> {
        if state == TrackState::Starting
            || self
                .last
                .as_ref()
                .is_some_and(|last| same_news(last, &state))
        {
            return None;
        }
        self.last = Some(state.clone());
        Some(state)
    }
}

/// Whether announcing `now` after `last` would tell nothing new: a loss is
/// the same loss whatever its wording, a failure is a new one when its
/// message differs.
fn same_news(last: &TrackState, now: &TrackState) -> bool {
    match (last, now) {
        (TrackState::Lost { device: a, .. }, TrackState::Lost { device: b, .. }) => a == b,
        _ => last == now,
    }
}

/// What a parts track cannot contain, for the status line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartNotes {
    /// Audio that would duplicate a separated application (executable names).
    pub unseparable: Vec<String>,
    /// Applications with more instances than [`desktop::MAX_PARTS`]; the
    /// surplus is not captured (executable names).
    pub capped: Vec<String>,
}

/// A running part, as the worker sees it.
pub trait PartHandle {
    /// Asks the part to stop; returns at once.
    fn signal_stop(&self);
    /// Waits until the part has stopped (called on the worker's thread).
    fn join(self: Box<Self>);
}

/// Everything the worker needs from its environment.
pub trait PartsBackend {
    /// The process table; `None` when it could not be read (nothing changes).
    fn processes(&mut self) -> Option<Vec<ProcessEntry>>;
    /// Processes with an audio session on `device` (`None`: any device).
    fn sessions(&mut self, device: Option<&str>) -> Result<Sessions, String>;
    /// Starts part `id`. Its state changes come back through
    /// [`Self::part_states`]. `None`: it could not be started (retried by the
    /// next poll).
    fn start_part(&mut self, id: usize, kind: &PartKind) -> Option<Box<dyn PartHandle>>;
    /// State changes of parts since the last call.
    fn part_states(&mut self, out: &mut Vec<(usize, PartState)>);
    /// The track's state changed.
    fn emit(&mut self, state: &TrackState);
    fn notes(&mut self, notes: &PartNotes);
    /// Waits up to `timeout` for the stop request; `true` once it came.
    fn wait_stop(&mut self, timeout: Duration) -> bool;
}

/// What a worker keeps alive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    /// One INCLUDE part per root process of this executable.
    Application { exe: String },
    /// Everything except `excluded` on `device`.
    Remainder {
        excluded: Vec<ProcessTarget>,
        device: Option<String>,
    },
}

impl Want {
    /// What a worker has to keep alive for `stream`; `None` for a stream
    /// that is a single capture stream (device, microphone, bare pid).
    pub fn for_stream(stream: &StreamPlan) -> Option<Self> {
        match stream {
            StreamPlan::ProcessInclude(ProcessTarget::Executable(exe)) => {
                Some(Self::Application { exe: exe.clone() })
            }
            StreamPlan::DesktopRemainder { excluded, device } => Some(Self::Remainder {
                excluded: excluded.clone(),
                device: device.clone(),
            }),
            StreamPlan::EndpointLoopback(_)
            | StreamPlan::ProcessInclude(ProcessTarget::Pid(_))
            | StreamPlan::Microphone(_) => None,
        }
    }
}

/// Timing of the worker.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// Granularity of part events and of the stop check.
    pub tick: Duration,
    /// Spacing of process table polls.
    pub slow_poll: Duration,
    /// Spacing while an endpoint part captures the remainder (the switch to
    /// exclusion, and with it the end of any overlap, comes quickly).
    pub fast_poll: Duration,
}

impl Timing {
    pub const DEFAULT: Self = Self {
        tick: Duration::from_millis(100),
        slow_poll: Duration::from_secs(1),
        fast_poll: Duration::from_millis(250),
    };
}

/// Whether a part is gone or failed.
fn is_trouble(state: &PartState) -> bool {
    matches!(state, PartState::Lost(_) | PartState::Failed(_))
}

/// Whether two states are the same kind (a loss is the same loss whatever
/// its wording).
fn same_kind(a: &PartState, b: &PartState) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

struct Running {
    id: usize,
    kind: PartKind,
    handle: Box<dyn PartHandle>,
    state: PartState,
}

/// The loop behind a parts track, advanced by [`Self::step`].
pub struct PartsWorker {
    want: Want,
    timing: Timing,
    running: Vec<Running>,
    next_id: usize,
    idle: TrackState,
    notes: PartNotes,
    reporter: Reporter,
    next_poll: Option<Instant>,
}

impl PartsWorker {
    pub fn new(want: Want, timing: Timing) -> Self {
        Self {
            want,
            timing,
            running: Vec::new(),
            next_id: 0,
            idle: TrackState::Starting,
            notes: PartNotes::default(),
            reporter: Reporter::default(),
            next_poll: None,
        }
    }

    /// Ids and kinds of the parts that run.
    pub fn parts(&self) -> Vec<(usize, PartKind)> {
        self.running
            .iter()
            .map(|r| (r.id, r.kind.clone()))
            .collect()
    }

    /// One pass: takes in part events, polls when due, announces news.
    pub fn step(&mut self, backend: &mut dyn PartsBackend, now: Instant) {
        let mut states = Vec::new();
        backend.part_states(&mut states);
        // A part that turns lost or failed may mean its process is gone: do
        // not wait for the timer to look (for the remainder that is a gap of
        // desktop audio). Only a CHANGE counts, so a part that stays in
        // trouble cannot make the worker poll in a loop.
        let mut trouble = false;
        for (id, state) in states {
            if let Some(part) = self.running.iter_mut().find(|r| r.id == id) {
                trouble |= is_trouble(&state) && !same_kind(&part.state, &state);
                part.state = state;
            }
        }
        if trouble || self.next_poll.is_none_or(|due| now >= due) {
            let interval = self.poll(backend);
            self.next_poll = Some(now + interval);
        }
        let role = match self.want {
            Want::Application { .. } => Role::Application,
            Want::Remainder { .. } => Role::Remainder,
        };
        let state = aggregate(
            role,
            &self.idle,
            self.running.iter().map(|r| (&r.kind, &r.state)),
        );
        if let Some(news) = self.reporter.update(state) {
            backend.emit(&news);
        }
    }

    /// Reads the process table and brings the running parts in line with
    /// it. Returns the time until the next poll.
    fn poll(&mut self, backend: &mut dyn PartsBackend) -> Duration {
        let slow = self.timing.slow_poll;
        let Some(processes) = backend.processes() else {
            return slow;
        };
        let (wanted, notes, idle, fast) = match &self.want {
            Want::Application { exe } => {
                let app = desktop::app_parts(&processes, exe);
                (
                    app.parts,
                    PartNotes {
                        unseparable: Vec::new(),
                        capped: app.capped,
                    },
                    TrackState::Lost {
                        reason: format!("{exe} is not running"),
                        device: false,
                    },
                    false,
                )
            }
            Want::Remainder { excluded, device } => {
                let plan = desktop::remainder_plan(&processes, excluded, device.as_deref(), || {
                    backend.sessions(device.as_deref())
                });
                match plan {
                    Ok(plan) => (
                        plan.parts,
                        PartNotes {
                            unseparable: plan.unseparable,
                            capped: Vec::new(),
                        },
                        if plan.device_missing {
                            TrackState::Lost {
                                reason: "The selected audio device is not available.".to_owned(),
                                device: true,
                            }
                        } else {
                            // Nobody plays: legitimately quiet.
                            TrackState::Capturing
                        },
                        plan.fast_poll,
                    ),
                    Err(error) => {
                        // Keep what runs; without parts the track cannot say.
                        self.idle = TrackState::Lost {
                            reason: format!("audio sessions could not be listed: {error}"),
                            device: false,
                        };
                        return slow;
                    }
                }
            }
        };
        self.idle = idle;
        if notes != self.notes {
            backend.notes(&notes);
            self.notes = notes;
        }

        let running: Vec<PartKind> = self.running.iter().map(|r| r.kind.clone()).collect();
        let (stop, start) = desktop::part_changes(&running, &wanted);
        if !stop.is_empty() {
            // Everything that goes is signalled first, so the parts wind
            // down in parallel; then they are joined here, on the worker's
            // own thread, before anything new opens (nothing may be
            // captured twice).
            let (gone, kept): (Vec<Running>, Vec<Running>) = std::mem::take(&mut self.running)
                .into_iter()
                .partition(|r| stop.contains(&r.kind));
            self.running = kept;
            for part in &gone {
                part.handle.signal_stop();
            }
            for part in gone {
                part.handle.join();
            }
        }
        for kind in start {
            if backend.wait_stop(Duration::ZERO) {
                break;
            }
            let id = self.next_id;
            self.next_id += 1;
            if let Some(handle) = backend.start_part(id, &kind) {
                self.running.push(Running {
                    id,
                    kind,
                    handle,
                    state: PartState::Starting,
                });
            }
        }
        // A part that captures a whole remainder and is in trouble keeps the
        // fast pace: the process table can still list an exiting process
        // for a moment, and the remainder must become the endpoint (or
        // the exclusion of the next root) as soon as the table agrees.
        let whole_in_trouble = self
            .running
            .iter()
            .any(|r| !matches!(r.kind, PartKind::Include { .. }) && is_trouble(&r.state));
        if fast || whole_in_trouble {
            self.timing.fast_poll
        } else {
            slow
        }
    }

    /// Stops every part (signals all first, then joins them).
    pub fn shutdown(&mut self) {
        let parts = std::mem::take(&mut self.running);
        for part in &parts {
            part.handle.signal_stop();
        }
        for part in parts {
            part.handle.join();
        }
    }
}

/// Runs a parts track until the backend reports the stop request.
pub fn run(want: Want, timing: Timing, backend: &mut dyn PartsBackend) {
    let mut worker = PartsWorker::new(want, timing);
    loop {
        worker.step(backend, Instant::now());
        if backend.wait_stop(timing.tick) {
            break;
        }
    }
    worker.shutdown();
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn include(pid: u32) -> PartKind {
        PartKind::Include {
            pid,
            exe: "app.exe".into(),
        }
    }

    fn endpoint() -> PartKind {
        PartKind::Endpoint { device: None }
    }

    fn exclude(pid: u32) -> PartKind {
        PartKind::Exclude {
            pid,
            exe: "app.exe".into(),
        }
    }

    fn not_running() -> TrackState {
        TrackState::Lost {
            reason: "app.exe is not running".into(),
            device: false,
        }
    }

    fn lost(reason: &str) -> PartState {
        PartState::Lost(reason.into())
    }

    fn failed(message: &str) -> PartState {
        PartState::Failed(message.into())
    }

    fn agg(role: Role, idle: &TrackState, parts: &[(PartKind, PartState)]) -> TrackState {
        aggregate(role, idle, parts.iter().map(|(k, s)| (k, s)))
    }

    #[test]
    fn only_multi_stream_plans_get_a_parts_worker() {
        use crate::types::MicrophoneChoice;
        let exe = |name: &str| ProcessTarget::Executable(name.into());
        assert_eq!(
            Want::for_stream(&StreamPlan::ProcessInclude(exe("a.exe"))),
            Some(Want::Application {
                exe: "a.exe".into()
            })
        );
        assert_eq!(
            Want::for_stream(&StreamPlan::DesktopRemainder {
                excluded: vec![exe("a.exe")],
                device: Some("dev".into())
            }),
            Some(Want::Remainder {
                excluded: vec![exe("a.exe")],
                device: Some("dev".into())
            })
        );
        for single in [
            StreamPlan::ProcessInclude(ProcessTarget::Pid(4)),
            StreamPlan::EndpointLoopback(None),
            StreamPlan::Microphone(MicrophoneChoice::Default),
        ] {
            assert_eq!(Want::for_stream(&single), None, "{single:?}");
        }
    }

    // ----- aggregate -----

    #[test]
    fn a_track_without_parts_shows_its_idle_state() {
        assert_eq!(agg(Role::Application, &not_running(), &[]), not_running());
        assert_eq!(
            agg(Role::Remainder, &TrackState::Capturing, &[]),
            TrackState::Capturing
        );
    }

    #[test]
    fn capturing_means_a_part_really_streams() {
        let starting = [(include(1), PartState::Starting)];
        assert_eq!(
            agg(Role::Application, &not_running(), &starting),
            TrackState::Starting
        );
        let streaming = [(include(1), PartState::Streaming)];
        assert_eq!(
            agg(Role::Application, &not_running(), &streaming),
            TrackState::Capturing
        );
    }

    #[test]
    fn a_part_that_exits_while_another_streams_is_not_a_loss() {
        let parts = [
            (include(1), lost("process 1 has exited")),
            (include(2), PartState::Streaming),
            (include(3), failed("access denied")),
        ];
        for role in [Role::Application, Role::Remainder] {
            assert_eq!(
                agg(role, &not_running(), &parts),
                TrackState::Capturing,
                "{role:?}"
            );
        }
    }

    #[test]
    fn a_part_that_is_still_opening_keeps_the_track_starting() {
        let parts = [
            (include(1), lost("gone")),
            (include(2), PartState::Starting),
        ];
        assert_eq!(
            agg(Role::Application, &not_running(), &parts),
            TrackState::Starting
        );
    }

    #[test]
    fn an_application_whose_instances_are_all_gone_is_lost_not_failed() {
        let parts = [(include(1), lost("process 1 has exited"))];
        assert_eq!(
            agg(Role::Application, &not_running(), &parts),
            TrackState::Lost {
                reason: "process 1 has exited".into(),
                device: false
            }
        );
    }

    /// An activation error while an instance runs must reach the user as an
    /// error and must not be shown as capturing.
    #[test]
    fn an_application_instance_that_cannot_be_opened_is_an_error() {
        let parts = [
            (include(1), lost("process 1 has exited")),
            (include(2), failed("process loopback activation: denied")),
        ];
        assert_eq!(
            agg(Role::Application, &not_running(), &parts),
            TrackState::Failed {
                message: "process loopback activation: denied".into(),
                device: false
            }
        );
    }

    #[test]
    fn a_composed_remainder_that_captures_nothing_is_lost_not_failed() {
        let parts = [(include(1), failed("denied")), (include(2), lost("gone"))];
        match agg(Role::Remainder, &TrackState::Capturing, &parts) {
            TrackState::Lost { reason, device } => {
                assert!(!device);
                assert!(reason.contains("denied"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn whole_remainder_parts_pass_their_state_through() {
        assert_eq!(
            agg(
                Role::Remainder,
                &TrackState::Capturing,
                &[(endpoint(), lost("device removed"))]
            ),
            TrackState::Lost {
                reason: "device removed".into(),
                device: true
            }
        );
        assert_eq!(
            agg(
                Role::Remainder,
                &TrackState::Capturing,
                &[(exclude(5), failed("boom"))]
            ),
            TrackState::Failed {
                message: "boom".into(),
                device: false
            }
        );
        assert_eq!(
            agg(
                Role::Remainder,
                &TrackState::Capturing,
                &[(endpoint(), PartState::Streaming)]
            ),
            TrackState::Capturing
        );
    }

    #[test]
    fn events_map_to_part_states() {
        let event = |e| PartState::from_event(&e);
        assert_eq!(
            event(AudioEvent::TrackStarted { track: 3 }),
            Some(PartState::Streaming)
        );
        assert_eq!(
            event(AudioEvent::SourceLost {
                track: 3,
                reason: "x".into()
            }),
            Some(lost("x"))
        );
        assert_eq!(
            event(AudioEvent::Failed {
                track: 3,
                message: "y".into()
            }),
            Some(failed("y"))
        );
        assert_eq!(
            event(AudioEvent::Overflow {
                track: 3,
                frames: 1
            }),
            None
        );
    }

    // ----- Reporter -----

    #[test]
    fn the_reporter_passes_on_changes_only_and_never_starting() {
        let mut reporter = Reporter::default();
        assert_eq!(reporter.update(TrackState::Starting), None);
        assert_eq!(
            reporter.update(TrackState::Capturing),
            Some(TrackState::Capturing)
        );
        assert_eq!(reporter.update(TrackState::Capturing), None);
        // A part that is opening again does not announce anything.
        assert_eq!(reporter.update(TrackState::Starting), None);
        assert_eq!(reporter.update(TrackState::Capturing), None);
        let lost = |reason: &str| TrackState::Lost {
            reason: reason.into(),
            device: false,
        };
        assert_eq!(reporter.update(lost("a")), Some(lost("a")));
        // Only the kind of state counts for a loss, not its wording.
        assert_eq!(reporter.update(lost("b")), None);
        assert_eq!(
            reporter.update(TrackState::Capturing),
            Some(TrackState::Capturing)
        );
    }

    #[test]
    fn a_new_failure_message_is_news() {
        let mut reporter = Reporter::default();
        let failed = |message: &str| TrackState::Failed {
            message: message.into(),
            device: false,
        };
        assert_eq!(reporter.update(failed("a")), Some(failed("a")));
        assert_eq!(reporter.update(failed("a")), None);
        assert_eq!(reporter.update(failed("b")), Some(failed("b")));
    }

    // ----- the loop, against a fake environment -----

    type Log = Arc<Mutex<Vec<String>>>;

    struct FakeHandle {
        id: usize,
        log: Log,
    }

    impl PartHandle for FakeHandle {
        fn signal_stop(&self) {
            self.log.lock().unwrap().push(format!("signal {}", self.id));
        }

        fn join(self: Box<Self>) {
            self.log.lock().unwrap().push(format!(
                "join {} on {:?}",
                self.id,
                std::thread::current().name().unwrap_or("?")
            ));
        }
    }

    struct Fake {
        processes: Option<Vec<ProcessEntry>>,
        sessions: Result<Sessions, String>,
        pending: Vec<(usize, PartState)>,
        log: Log,
        emitted: Vec<TrackState>,
        notes: Vec<PartNotes>,
        stop: bool,
        process_calls: usize,
        session_calls: Vec<Option<String>>,
        refuse_start: bool,
    }

    impl Fake {
        fn new(processes: Vec<ProcessEntry>) -> Self {
            Self {
                processes: Some(processes),
                sessions: Ok(Sessions::Listed(Vec::new())),
                pending: Vec::new(),
                log: Log::default(),
                emitted: Vec::new(),
                notes: Vec::new(),
                stop: false,
                process_calls: 0,
                session_calls: Vec::new(),
                refuse_start: false,
            }
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    impl PartsBackend for Fake {
        fn processes(&mut self) -> Option<Vec<ProcessEntry>> {
            self.process_calls += 1;
            self.processes.clone()
        }

        fn sessions(&mut self, device: Option<&str>) -> Result<Sessions, String> {
            self.session_calls.push(device.map(str::to_owned));
            self.sessions.clone()
        }

        fn start_part(&mut self, id: usize, kind: &PartKind) -> Option<Box<dyn PartHandle>> {
            if self.refuse_start {
                return None;
            }
            self.log
                .lock()
                .unwrap()
                .push(format!("start {id} {kind:?}"));
            Some(Box::new(FakeHandle {
                id,
                log: Arc::clone(&self.log),
            }))
        }

        fn part_states(&mut self, out: &mut Vec<(usize, PartState)>) {
            out.append(&mut self.pending);
        }

        fn emit(&mut self, state: &TrackState) {
            self.emitted.push(state.clone());
        }

        fn notes(&mut self, notes: &PartNotes) {
            self.notes.push(notes.clone());
        }

        fn wait_stop(&mut self, _timeout: Duration) -> bool {
            self.stop
        }
    }

    fn proc(pid: u32, parent: u32, exe: &str) -> ProcessEntry {
        ProcessEntry {
            pid,
            parent,
            exe: exe.into(),
        }
    }

    const TIMING: Timing = Timing {
        tick: Duration::from_millis(5),
        slow_poll: Duration::from_millis(1000),
        fast_poll: Duration::from_millis(250),
    };

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn app(exe: &str) -> PartsWorker {
        PartsWorker::new(Want::Application { exe: exe.into() }, TIMING)
    }

    fn remainder(excluded: &[&str], device: Option<&str>) -> PartsWorker {
        PartsWorker::new(
            Want::Remainder {
                excluded: excluded
                    .iter()
                    .map(|e| ProcessTarget::Executable((*e).into()))
                    .collect(),
                device: device.map(str::to_owned),
            },
            TIMING,
        )
    }

    fn pids(worker: &PartsWorker) -> Vec<u32> {
        worker
            .parts()
            .into_iter()
            .map(|(_, kind)| match kind {
                PartKind::Include { pid, .. } | PartKind::Exclude { pid, .. } => pid,
                PartKind::Endpoint { .. } => 0,
            })
            .collect()
    }

    fn lost_state(reason: &str) -> TrackState {
        TrackState::Lost {
            reason: reason.into(),
            device: false,
        }
    }

    /// Two independent instances: both are captured, the track starts when
    /// the first one streams, survives the loss of one and is lost only when
    /// none is left; a new instance brings it back.
    #[test]
    fn application_follows_its_instances() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(10, 1, "app.exe"), proc(20, 1, "APP.exe")]);
        let mut worker = app("app.exe");
        worker.step(&mut fake, t0);
        assert_eq!(pids(&worker), [10, 20]);
        assert!(fake.emitted.is_empty(), "nothing streams yet");

        fake.pending.push((0, PartState::Streaming));
        worker.step(&mut fake, t0 + ms(10));
        assert_eq!(fake.emitted, [TrackState::Capturing]);

        // The second instance streams and then exits: no event.
        fake.pending.push((1, PartState::Streaming));
        worker.step(&mut fake, t0 + ms(20));
        fake.pending.push((1, lost("process 20 has exited")));
        worker.step(&mut fake, t0 + ms(30));
        assert_eq!(fake.emitted, [TrackState::Capturing]);

        // The first one goes too: lost.
        fake.pending.push((0, lost("process 10 has exited")));
        worker.step(&mut fake, t0 + ms(40));
        assert_eq!(
            fake.emitted.last().unwrap(),
            &lost_state("process 10 has exited")
        );

        // Next poll: both gone from the table, parts dropped, still lost
        // (not announced again).
        fake.processes = Some(vec![proc(1, 0, "explorer.exe")]);
        let announced = fake.emitted.len();
        worker.step(&mut fake, t0 + ms(1100));
        assert!(worker.parts().is_empty());
        assert_eq!(fake.emitted.len(), announced);

        // A new instance appears and streams.
        fake.processes = Some(vec![proc(30, 1, "app.exe")]);
        worker.step(&mut fake, t0 + ms(2200));
        assert_eq!(pids(&worker), [30]);
        let id = worker.parts()[0].0;
        fake.pending.push((id, PartState::Streaming));
        worker.step(&mut fake, t0 + ms(2210));
        assert_eq!(fake.emitted.last().unwrap(), &TrackState::Capturing);
    }

    #[test]
    fn a_stopped_application_is_lost_at_the_first_poll() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(1, 0, "explorer.exe")]);
        let mut worker = app("app.exe");
        worker.step(&mut fake, t0);
        assert_eq!(fake.emitted, [lost_state("app.exe is not running")]);
        assert!(fake.log().is_empty());
    }

    /// The activation of a running instance fails: the user sees an error,
    /// never "capturing".
    #[test]
    fn an_activation_error_of_a_running_instance_reaches_the_track() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(10, 1, "app.exe")]);
        let mut worker = app("app.exe");
        worker.step(&mut fake, t0);
        fake.pending.push((0, failed("activation: access denied")));
        worker.step(&mut fake, t0 + ms(10));
        assert_eq!(
            fake.emitted,
            [TrackState::Failed {
                message: "activation: access denied".into(),
                device: false
            }]
        );
        // The part retries by itself and succeeds.
        fake.pending.push((0, PartState::Streaming));
        worker.step(&mut fake, t0 + ms(20));
        assert_eq!(fake.emitted.last().unwrap(), &TrackState::Capturing);
    }

    #[test]
    fn instances_beyond_the_cap_are_reported_not_silently_dropped() {
        let t0 = Instant::now();
        let table: Vec<ProcessEntry> = (0..desktop::MAX_PARTS as u32 + 4)
            .map(|i| proc(100 + i, 1, "app.exe"))
            .collect();
        let mut fake = Fake::new(table);
        let mut worker = app("app.exe");
        worker.step(&mut fake, t0);
        assert_eq!(worker.parts().len(), desktop::MAX_PARTS);
        assert_eq!(
            fake.notes.last().unwrap(),
            &PartNotes {
                unseparable: vec![],
                capped: vec!["app.exe".into()]
            }
        );
    }

    #[test]
    fn nothing_is_polled_before_it_is_due() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(10, 1, "app.exe")]);
        let mut worker = app("app.exe");
        worker.step(&mut fake, t0);
        worker.step(&mut fake, t0 + ms(500));
        worker.step(&mut fake, t0 + ms(999));
        assert_eq!(fake.process_calls, 1);
        worker.step(&mut fake, t0 + ms(1000));
        assert_eq!(fake.process_calls, 2);
    }

    #[test]
    fn an_unreadable_process_table_changes_nothing() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(10, 1, "app.exe")]);
        let mut worker = app("app.exe");
        worker.step(&mut fake, t0);
        fake.processes = None;
        worker.step(&mut fake, t0 + ms(1000));
        assert_eq!(pids(&worker), [10]);
        assert!(!fake.log().iter().any(|l| l.starts_with("signal")));
    }

    #[test]
    fn a_reused_pid_is_a_different_part() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(10, 1, "app.exe")]);
        let mut worker = app("app.exe");
        worker.step(&mut fake, t0);
        // pid 10 now belongs to another program; the app runs as pid 11.
        fake.processes = Some(vec![proc(10, 1, "other.exe"), proc(11, 1, "app.exe")]);
        worker.step(&mut fake, t0 + ms(1000));
        assert_eq!(pids(&worker), [11]);
        let log = fake.log();
        let signal = log.iter().position(|l| l == "signal 0").unwrap();
        let join = log.iter().position(|l| l.starts_with("join 0")).unwrap();
        let start = log.iter().position(|l| l.starts_with("start 1")).unwrap();
        assert!(signal < join && join < start, "{log:?}");
    }

    #[test]
    fn a_part_that_cannot_be_started_is_retried_at_the_next_poll() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(10, 1, "app.exe")]);
        fake.refuse_start = true;
        let mut worker = app("app.exe");
        worker.step(&mut fake, t0);
        assert!(worker.parts().is_empty());
        fake.refuse_start = false;
        worker.step(&mut fake, t0 + ms(1000));
        assert_eq!(pids(&worker), [10]);
    }

    #[test]
    fn nothing_starts_once_stop_was_requested() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(10, 1, "app.exe")]);
        fake.stop = true;
        let mut worker = app("app.exe");
        worker.step(&mut fake, t0);
        assert!(worker.parts().is_empty());
    }

    /// Discord (the one excluded app) is not running: the remainder is the
    /// endpoint loopback and polls fast; when it starts, the endpoint part is
    /// stopped AND joined before the EXCLUDE part opens, so nothing is
    /// recorded twice.
    #[test]
    fn mode_switch_stops_and_joins_the_old_part_before_the_new_one_starts() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(1, 0, "explorer.exe")]);
        let mut worker = remainder(&["Discord.exe"], None);
        worker.step(&mut fake, t0);
        assert_eq!(
            worker
                .parts()
                .into_iter()
                .map(|(_, k)| k)
                .collect::<Vec<_>>(),
            [endpoint()]
        );
        assert!(fake.session_calls.is_empty(), "no session listing needed");
        // Polls every 250 ms while the endpoint part captures.
        worker.step(&mut fake, t0 + ms(249));
        assert_eq!(fake.process_calls, 1);
        fake.pending.push((0, PartState::Streaming));
        fake.processes = Some(vec![proc(40, 9, "Discord.exe")]);
        worker.step(&mut fake, t0 + ms(250));
        let log = fake.log();
        let positions: Vec<usize> = ["signal 0", "join 0", "start 1"]
            .iter()
            .map(|prefix| log.iter().position(|l| l.starts_with(prefix)).unwrap())
            .collect();
        assert!(positions.windows(2).all(|w| w[0] < w[1]), "{log:?}");
        assert!(
            log.last().unwrap().contains("Exclude"),
            "excludes the single running root: {log:?}"
        );
        // Back in exclusion mode the poll is slow again.
        let calls = fake.process_calls;
        worker.step(&mut fake, t0 + ms(500));
        assert_eq!(fake.process_calls, calls);
    }

    /// The part that joins is joined on the worker's own thread: the thread
    /// that owns the capture never waits for it.
    #[test]
    fn run_joins_parts_on_its_own_thread_and_stops_promptly() {
        struct Threaded {
            fake: Fake,
            stop: std::sync::mpsc::Receiver<()>,
        }
        impl PartsBackend for Threaded {
            fn processes(&mut self) -> Option<Vec<ProcessEntry>> {
                self.fake.processes()
            }
            fn sessions(&mut self, device: Option<&str>) -> Result<Sessions, String> {
                self.fake.sessions(device)
            }
            fn start_part(&mut self, id: usize, kind: &PartKind) -> Option<Box<dyn PartHandle>> {
                self.fake.start_part(id, kind)
            }
            fn part_states(&mut self, out: &mut Vec<(usize, PartState)>) {
                self.fake.part_states(out);
            }
            fn emit(&mut self, state: &TrackState) {
                self.fake.emit(state);
            }
            fn notes(&mut self, notes: &PartNotes) {
                self.fake.notes(notes);
            }
            fn wait_stop(&mut self, timeout: Duration) -> bool {
                !matches!(
                    self.stop.recv_timeout(timeout),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                )
            }
        }
        let (stop_tx, stop) = std::sync::mpsc::channel();
        let fake = Fake::new(vec![proc(10, 1, "app.exe"), proc(20, 1, "app.exe")]);
        let log = Arc::clone(&fake.log);
        let thread = std::thread::Builder::new()
            .name("parts-test-worker".into())
            .spawn(move || {
                let mut backend = Threaded { fake, stop };
                run(
                    Want::Application {
                        exe: "app.exe".into(),
                    },
                    TIMING,
                    &mut backend,
                );
            })
            .unwrap();
        // Let it start both parts.
        let deadline = Instant::now() + Duration::from_secs(5);
        while log.lock().unwrap().len() < 2 && Instant::now() < deadline {
            std::thread::sleep(ms(5));
        }
        let stopped_at = Instant::now();
        stop_tx.send(()).unwrap();
        thread.join().unwrap();
        assert!(stopped_at.elapsed() < Duration::from_secs(1));
        let log = log.lock().unwrap().clone();
        let signals = log.iter().filter(|l| l.starts_with("signal")).count();
        let joins: Vec<&String> = log.iter().filter(|l| l.starts_with("join")).collect();
        assert_eq!((signals, joins.len()), (2, 2), "{log:?}");
        assert!(
            joins.iter().all(|l| l.ends_with("\"parts-test-worker\"")),
            "{log:?}"
        );
        // Every stop signal came before the first join (parts wind down
        // in parallel).
        let first_join = log.iter().position(|l| l.starts_with("join")).unwrap();
        assert_eq!(
            log[..first_join]
                .iter()
                .filter(|l| l.starts_with("signal"))
                .count(),
            2
        );
    }

    // ----- remainder through the loop -----

    #[test]
    fn composed_remainder_without_playing_processes_is_quiet_not_lost() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(40, 9, "Discord.exe"), proc(50, 9, "Spotify.exe")]);
        let mut worker = remainder(&["Discord.exe", "Spotify.exe"], None);
        worker.step(&mut fake, t0);
        assert!(worker.parts().is_empty());
        assert_eq!(fake.emitted, [TrackState::Capturing]);
        assert_eq!(fake.session_calls, [None]);
    }

    #[test]
    fn composed_remainder_captures_playing_processes_of_the_selected_device() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(40, 9, "Discord.exe"), proc(21, 9, "game.exe")]);
        fake.sessions = Ok(Sessions::Listed(vec![21]));
        let mut worker = remainder(&["Discord.exe"], Some("dev"));
        worker.step(&mut fake, t0);
        // A selected device while the target runs cannot use EXCLUDE.
        assert_eq!(fake.session_calls, [Some("dev".to_owned())]);
        assert_eq!(pids(&worker), [21]);
        assert!(fake.emitted.is_empty(), "the part has not started yet");
        fake.pending.push((0, PartState::Streaming));
        worker.step(&mut fake, t0 + ms(10));
        assert_eq!(fake.emitted, [TrackState::Capturing]);
    }

    #[test]
    fn a_missing_selected_device_is_a_device_loss_and_captures_nothing() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(40, 9, "Discord.exe")]);
        fake.sessions = Ok(Sessions::DeviceMissing);
        let mut worker = remainder(&["Discord.exe"], Some("gone"));
        worker.step(&mut fake, t0);
        assert!(worker.parts().is_empty());
        assert!(matches!(
            fake.emitted.as_slice(),
            [TrackState::Lost { device: true, .. }]
        ));
        // The device comes back: quiet but capturing.
        fake.sessions = Ok(Sessions::Listed(Vec::new()));
        worker.step(&mut fake, t0 + ms(1000));
        assert_eq!(fake.emitted.last().unwrap(), &TrackState::Capturing);
    }

    #[test]
    fn a_session_listing_error_keeps_the_running_parts() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(40, 9, "Discord.exe"), proc(21, 9, "game.exe")]);
        fake.sessions = Ok(Sessions::Listed(vec![21]));
        let mut worker = remainder(&["Discord.exe"], Some("dev"));
        worker.step(&mut fake, t0);
        fake.sessions = Err("boom".into());
        worker.step(&mut fake, t0 + ms(1000));
        assert_eq!(pids(&worker), [21]);
        assert!(!fake.log().iter().any(|l| l.starts_with("signal")));
    }

    #[test]
    fn unseparable_audio_is_reported_as_a_note() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![
            proc(60, 10, "launcher.exe"),
            proc(61, 60, "Spotify.exe"),
            proc(40, 9, "Discord.exe"),
        ]);
        fake.sessions = Ok(Sessions::Listed(vec![60]));
        let mut worker = remainder(&["Discord.exe", "Spotify.exe"], None);
        worker.step(&mut fake, t0);
        assert!(worker.parts().is_empty());
        assert_eq!(
            fake.notes.last().unwrap(),
            &PartNotes {
                unseparable: vec!["launcher.exe".into()],
                capped: vec![]
            }
        );
    }

    // ----- reacting to trouble -----

    fn log_has(fake: &Fake, prefix: &str) -> bool {
        fake.log().iter().any(|l| l.starts_with(prefix))
    }

    /// The excluded app exits: the EXCLUDE part is lost and the remainder
    /// has to become the endpoint loopback in the same step, not at the next
    /// timer poll (desktop audio would be missing for a second).
    #[test]
    fn a_lost_exclude_part_is_replaced_in_the_same_step() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(40, 9, "Discord.exe")]);
        let mut worker = remainder(&["Discord.exe"], None);
        worker.step(&mut fake, t0);
        assert!(matches!(
            worker.parts()[0].1,
            PartKind::Exclude { pid: 40, .. }
        ));
        fake.pending.push((0, PartState::Streaming));
        worker.step(&mut fake, t0 + ms(10));
        // The app exits well before the next timer poll.
        fake.processes = Some(vec![proc(1, 0, "explorer.exe")]);
        fake.pending.push((0, lost("process 40 has exited")));
        worker.step(&mut fake, t0 + ms(20));
        let log = fake.log();
        let signal = log.iter().position(|l| l == "signal 0").unwrap();
        let join = log.iter().position(|l| l.starts_with("join 0")).unwrap();
        let start = log.iter().position(|l| l.starts_with("start 1")).unwrap();
        assert!(signal < join && join < start, "{log:?}");
        assert!(log[start].contains("Endpoint"), "{log:?}");
    }

    /// The process table can still list an exiting process for a moment:
    /// the lost part stays, and the table is read again after `fast_poll`
    /// (not after `slow_poll`).
    #[test]
    fn a_lost_whole_part_polls_fast_until_the_table_agrees() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(40, 9, "Discord.exe")]);
        let mut worker = remainder(&["Discord.exe"], None);
        worker.step(&mut fake, t0);
        fake.pending.push((0, PartState::Streaming));
        worker.step(&mut fake, t0 + ms(10));
        let calls = fake.process_calls;
        // Lost, but the table still lists the target.
        fake.pending.push((0, lost("process 40 has exited")));
        worker.step(&mut fake, t0 + ms(20));
        assert_eq!(fake.process_calls, calls + 1, "polled at once");
        assert_eq!(pids(&worker), [40], "still listed: nothing switches");
        worker.step(&mut fake, t0 + ms(20 + 249));
        assert_eq!(fake.process_calls, calls + 1);
        // The table has caught up.
        fake.processes = Some(vec![proc(1, 0, "explorer.exe")]);
        worker.step(&mut fake, t0 + ms(20 + 250));
        assert_eq!(fake.process_calls, calls + 2);
        assert!(log_has(&fake, "join 0"));
        assert!(fake.log().last().unwrap().contains("Endpoint"));
    }

    /// No hot loop: the same state again does not poll again, and an
    /// INCLUDE part that fails for good costs one extra poll, then the slow
    /// pace.
    #[test]
    fn repeated_trouble_does_not_speed_up_polling() {
        let t0 = Instant::now();
        let mut fake = Fake::new(vec![proc(40, 9, "Discord.exe")]);
        let mut worker = remainder(&["Discord.exe"], None);
        worker.step(&mut fake, t0);
        fake.pending.push((0, lost("gone")));
        worker.step(&mut fake, t0 + ms(10));
        let calls = fake.process_calls;
        // The same loss again, with another wording, and again.
        fake.pending.push((0, lost("gone again")));
        worker.step(&mut fake, t0 + ms(20));
        fake.pending.push((0, lost("gone again")));
        worker.step(&mut fake, t0 + ms(30));
        assert_eq!(fake.process_calls, calls);

        // A composed remainder whose INCLUDE part fails permanently.
        let mut fake = Fake::new(vec![proc(40, 9, "Discord.exe"), proc(21, 9, "game.exe")]);
        fake.sessions = Ok(Sessions::Listed(vec![21]));
        let mut worker = remainder(&["Discord.exe"], Some("dev"));
        worker.step(&mut fake, t0);
        fake.pending.push((0, failed("access denied")));
        worker.step(&mut fake, t0 + ms(10));
        let calls = fake.process_calls;
        assert_eq!(calls, 2, "one extra poll for the change");
        fake.pending.push((0, failed("access denied")));
        worker.step(&mut fake, t0 + ms(20));
        worker.step(&mut fake, t0 + ms(500));
        worker.step(&mut fake, t0 + ms(1009));
        assert_eq!(fake.process_calls, calls, "slow pace, not fast");
        worker.step(&mut fake, t0 + ms(1010));
        assert_eq!(fake.process_calls, calls + 1);
    }
}
