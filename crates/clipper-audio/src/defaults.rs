//! The Windows default audio devices: what is known about them, and the loop
//! that keeps that knowledge current.
//!
//! A source that follows the default device and an explicit choice of the same
//! device are one signal (see the recorder's `alias_default_devices`), so a
//! session has to notice when the default moves. The Windows part
//! (`windows::DefaultDeviceWatcher`) owns a thread that registers for the
//! notifications, queries the default ids on its own thread and publishes
//! them in a [`LatestDefaults`] cell. Everything that decides something lives
//! here, platform independent, and is tested with a fake backend
//! ([`WatchBackend`]):
//!
//! * **Latest only.** The cell holds one value, replaced as a whole. A
//!   generation counter says whether there is something new; every value is
//!   stamped with the moment its query finished, and a consumer applies a value
//!   only when it is newer than the one it already stands on
//!   ([`DefaultsUpdate::resolve_against`]). An older answer can never replace
//!   a newer one, whichever way it arrives (the first query of a session, a
//!   notification, a source change).
//! * **A failed query is not "no default device".** Only the definite answer
//!   `E_NOTFOUND` means there is none ([`answer_from_error`]). Any other
//!   failure (audio service down, RPC error) keeps the last known value of
//!   that flow and is retried after a delay ([`fold_answer`]).
//! * **Bursts.** Windows sends several notifications for one change (and the
//!   follow-up changes of a device that comes and goes). The first one starts
//!   a short settling wait ([`WatchTiming::settle`]); everything arriving
//!   meanwhile is answered by one query pass afterwards. The notification flag
//!   is cleared right before the queries, so a change during the pass starts
//!   another one instead of being lost.
//! * **Registration may fail** (the audio service is not up yet). The loop
//!   then queries every [`WatchTiming::retry`] instead and registers again.
//!   Even a registered watcher re-queries every [`WatchTiming::recheck`] as a
//!   backstop for notifications Windows does not deliver (an audio service
//!   restart).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::types::DeviceFlow;

/// Endpoint ids of the current Windows default devices (console role).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefaultDevices {
    pub render: Option<String>,
    pub capture: Option<String>,
}

/// What is known about the default of one flow. `None`: never answered;
/// `Some(None)`: Windows said there is no default device; `Some(Some(id))`.
pub type KnownDefault = Option<Option<String>>;

/// The answer of one query of a default device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefaultAnswer {
    Device(String),
    /// Definite: there is no default device of this flow (`E_NOTFOUND`).
    NoDevice,
    /// The query did not give an answer (error, audio service not running).
    Failed,
}

/// `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`, the real `E_NOTFOUND`
/// `IMMDeviceEnumerator::GetDefaultAudioEndpoint` returns without a device.
pub const E_NOTFOUND: i32 = 0x8007_0490_u32 as i32;

/// Maps the HRESULT of a failed `GetDefaultAudioEndpoint`: only `E_NOTFOUND`
/// is the definite "no default device"; every other failure is no answer.
pub fn answer_from_error(code: i32) -> DefaultAnswer {
    if code == E_NOTFOUND {
        DefaultAnswer::NoDevice
    } else {
        DefaultAnswer::Failed
    }
}

/// Folds an answer into what was known. Returns the new knowledge and
/// whether the query has to be repeated: a failure keeps the last known value
/// (never turns it into "no default").
pub fn fold_answer(known: KnownDefault, answer: DefaultAnswer) -> (KnownDefault, bool) {
    match answer {
        DefaultAnswer::Device(id) => (Some(Some(id)), false),
        DefaultAnswer::NoDevice => (Some(None), false),
        DefaultAnswer::Failed => (known, true),
    }
}

/// Knowledge about both flows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KnownDefaults {
    pub render: KnownDefault,
    pub capture: KnownDefault,
}

impl KnownDefaults {
    /// Nothing is known about either flow.
    pub fn is_empty(&self) -> bool {
        self.render.is_none() && self.capture.is_none()
    }

    /// The defaults with what is known laid over `current`: a flow that was
    /// never answered keeps the value `current` has.
    pub fn resolve(&self, current: &DefaultDevices) -> DefaultDevices {
        DefaultDevices {
            render: self
                .render
                .clone()
                .unwrap_or_else(|| current.render.clone()),
            capture: self
                .capture
                .clone()
                .unwrap_or_else(|| current.capture.clone()),
        }
    }
}

/// The newest published knowledge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefaultsUpdate {
    /// Grows with every published change; 0 is never published.
    pub generation: u64,
    /// When the query pass that produced the value finished.
    pub at: Instant,
    pub known: KnownDefaults,
}

impl DefaultsUpdate {
    /// The defaults a consumer that stands on `current` (obtained at
    /// `current_at`) moves to. `None` when this value is not newer than what
    /// the consumer has: an older answer never replaces a newer one.
    pub fn resolve_against(
        &self,
        current: &DefaultDevices,
        current_at: Instant,
    ) -> Option<DefaultDevices> {
        (self.at > current_at).then(|| self.known.resolve(current))
    }
}

/// The single, latest value shared between the watcher thread and its
/// consumer. Holds no COM object and is never touched by a notification
/// callback.
#[derive(Debug, Default)]
pub struct LatestDefaults {
    generation: AtomicU64,
    value: Mutex<Option<DefaultsUpdate>>,
}

impl LatestDefaults {
    /// Publishes `known` as the newest value, at the time `at`. Returns
    /// whether anything changed (nothing known, or the same as before, is not
    /// published).
    pub fn publish(&self, known: KnownDefaults, at: Instant) -> bool {
        if known.is_empty() {
            return false;
        }
        let mut value = self
            .value
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if value.as_ref().is_some_and(|latest| latest.known == known) {
            return false;
        }
        let generation = self.generation.load(Ordering::Relaxed) + 1;
        *value = Some(DefaultsUpdate {
            generation,
            at,
            known,
        });
        self.generation.store(generation, Ordering::Release);
        true
    }

    /// The latest value when it is newer than generation `after`. Cheap when
    /// nothing changed (one atomic load).
    pub fn poll(&self, after: u64) -> Option<DefaultsUpdate> {
        if self.generation.load(Ordering::Acquire) <= after {
            return None;
        }
        self.value
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .filter(|latest| latest.generation > after)
    }
}

/// Where a session gets changes of the default devices from. Implemented by
/// the Windows watcher; tests use a fake.
pub trait DefaultsFeed: Send {
    /// The latest value when its generation is greater than `after`. Must not
    /// block.
    fn poll(&self, after: u64) -> Option<DefaultsUpdate>;
}

/// Delays of the watch loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchTiming {
    /// After a notification, how long to collect more before querying.
    pub settle: Duration,
    /// Delay before a failed registration or query is repeated.
    pub retry: Duration,
    /// Query again after this long without any notification.
    pub recheck: Duration,
}

impl WatchTiming {
    pub const DEFAULT: Self = Self {
        settle: Duration::from_millis(250),
        retry: Duration::from_secs(2),
        recheck: Duration::from_secs(30),
    };
}

/// Why a wait of the watch loop ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchWake {
    Stop,
    Notified,
    Timeout,
}

/// What the watch loop needs from the platform. Every method runs on the
/// watcher thread.
pub trait WatchBackend {
    /// Registers for default-device notifications (idempotent while
    /// registered). `false`: not registered, to be retried.
    fn register(&mut self) -> bool;
    /// Undoes [`Self::register`]. Called once, on this thread, before the
    /// loop returns; never from a notification callback.
    fn unregister(&mut self);
    /// Queries the console-role default device of `flow`.
    fn query(&mut self, flow: DeviceFlow) -> DefaultAnswer;
    /// Forgets the notifications received so far.
    fn clear_notification(&mut self);
    /// A stop was requested.
    fn stopping(&mut self) -> bool;
    /// Waits for a notification, a stop or the timeout.
    fn wait(&mut self, timeout: Duration) -> WatchWake;
    /// Waits `duration` without ending early for notifications. `false` when
    /// a stop was requested meanwhile.
    fn settle(&mut self, duration: Duration) -> bool;
}

/// The watch loop: keeps `latest` current until a stop is requested.
/// `published` runs after every change that was published (the Windows
/// watcher wakes the recorder with it).
pub fn run_watch(
    backend: &mut dyn WatchBackend,
    latest: &LatestDefaults,
    timing: WatchTiming,
    published: &mut dyn FnMut(),
) {
    let mut known = KnownDefaults::default();
    let mut registered = false;
    // Every iteration queries: the first one at the start, the later ones
    // after a notification (once settled) or a timeout.
    loop {
        let mut retry = false;
        if !registered {
            // Before the queries: a change in between notifies.
            registered = backend.register();
            retry = !registered;
        }
        if backend.stopping() {
            break;
        }
        // Before the queries: a change during them notifies again.
        backend.clear_notification();
        let (render, render_retry) =
            fold_answer(known.render.take(), backend.query(DeviceFlow::Render));
        known.render = render;
        let (capture, capture_retry) =
            fold_answer(known.capture.take(), backend.query(DeviceFlow::Capture));
        known.capture = capture;
        retry |= render_retry || capture_retry;
        if latest.publish(known.clone(), Instant::now()) {
            published();
        }
        let timeout = if retry { timing.retry } else { timing.recheck };
        match backend.wait(timeout) {
            WatchWake::Stop => break,
            WatchWake::Timeout => {}
            WatchWake::Notified => {
                if !backend.settle(timing.settle) {
                    break;
                }
            }
        }
    }
    if registered {
        backend.unregister();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn only_e_notfound_is_no_default_device() {
        assert_eq!(answer_from_error(E_NOTFOUND), DefaultAnswer::NoDevice);
        // HRESULT_FROM_WIN32(ERROR_NOT_FOUND) spelled out.
        assert_eq!(E_NOTFOUND as u32, 0x8007_0490);
        for failure in [
            0x8000_4005_u32, // E_FAIL
            0x8889_0010_u32, // AUDCLNT_E_SERVICE_NOT_RUNNING
            0x8007_06BA_u32, // RPC_S_SERVER_UNAVAILABLE
            0x8007_0005_u32, // E_ACCESSDENIED
            0x8007_000E_u32, // E_OUTOFMEMORY
            0x8889_0004_u32, // AUDCLNT_E_DEVICE_INVALIDATED
        ] {
            assert_eq!(
                answer_from_error(failure as i32),
                DefaultAnswer::Failed,
                "{failure:#x}"
            );
        }
    }

    fn id(text: &str) -> KnownDefault {
        Some(Some(text.to_owned()))
    }

    #[test]
    fn a_failed_query_keeps_the_last_known_value_and_asks_for_a_retry() {
        assert_eq!(
            fold_answer(id("a"), DefaultAnswer::Failed),
            (id("a"), true),
            "the alias must not disappear"
        );
        assert_eq!(
            fold_answer(Some(None), DefaultAnswer::Failed),
            (Some(None), true)
        );
        assert_eq!(
            fold_answer(None, DefaultAnswer::Failed),
            (None, true),
            "never answered stays unknown, not 'no default'"
        );
        assert_eq!(
            fold_answer(id("a"), DefaultAnswer::NoDevice),
            (Some(None), false),
            "a definite 'no default device' is a real value"
        );
        assert_eq!(
            fold_answer(Some(None), DefaultAnswer::Device("b".into())),
            (id("b"), false)
        );
    }

    #[test]
    fn unknown_flows_keep_the_value_the_consumer_has() {
        let current = DefaultDevices {
            render: Some("r".into()),
            capture: Some("c".into()),
        };
        let known = KnownDefaults {
            render: Some(None),
            capture: None,
        };
        assert_eq!(
            known.resolve(&current),
            DefaultDevices {
                render: None,
                capture: Some("c".into())
            }
        );
        assert!(KnownDefaults::default().is_empty());
        assert!(!known.is_empty());
    }

    #[test]
    fn an_older_value_is_never_applied_over_a_newer_one() {
        let base = Instant::now();
        let update = DefaultsUpdate {
            generation: 1,
            at: base + Duration::from_secs(5),
            known: KnownDefaults {
                render: id("new"),
                capture: None,
            },
        };
        let current = DefaultDevices {
            render: Some("old".into()),
            capture: Some("c".into()),
        };
        let applied = update
            .resolve_against(&current, base + Duration::from_secs(4))
            .unwrap();
        assert_eq!(applied.render.as_deref(), Some("new"));
        assert_eq!(applied.capture.as_deref(), Some("c"));
        for newer in [5, 6, 60] {
            assert_eq!(
                update.resolve_against(&current, base + Duration::from_secs(newer)),
                None,
                "the consumer's value is from {newer} s"
            );
        }
    }

    fn known(render: &str, capture: &str) -> KnownDefaults {
        KnownDefaults {
            render: id(render),
            capture: id(capture),
        }
    }

    #[test]
    fn the_cell_keeps_only_the_latest_value_and_a_generation() {
        let cell = LatestDefaults::default();
        let t0 = Instant::now();
        assert!(cell.poll(0).is_none());
        assert!(!cell.publish(KnownDefaults::default(), t0), "nothing known");
        assert!(cell.poll(0).is_none());
        assert!(cell.publish(known("a", "m"), t0));
        assert!(!cell.publish(known("a", "m"), t0 + Duration::from_secs(1)));
        assert!(cell.publish(known("b", "m"), t0 + Duration::from_secs(2)));
        assert!(cell.publish(known("c", "m"), t0 + Duration::from_secs(3)));
        let latest = cell.poll(0).unwrap();
        assert_eq!(
            latest.generation, 3,
            "generations only grow when it changed"
        );
        assert_eq!(latest.known, known("c", "m"), "the older values are gone");
        assert_eq!(latest.at, t0 + Duration::from_secs(3));
        assert!(cell.poll(3).is_none(), "nothing newer than generation 3");
        assert!(cell.poll(2).is_some());
    }

    /// One scripted event of the fake platform.
    #[derive(Debug)]
    enum Step {
        Notified,
        Timeout,
        Stop,
    }

    /// Records every call of the loop and answers from scripts.
    struct Fake {
        log: Vec<String>,
        steps: VecDeque<Step>,
        register: VecDeque<bool>,
        render: VecDeque<DefaultAnswer>,
        capture: VecDeque<DefaultAnswer>,
        /// `settle` reports a stop.
        stop_in_settle: bool,
    }

    impl Fake {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                log: Vec::new(),
                steps: steps.into(),
                register: VecDeque::new(),
                render: VecDeque::new(),
                capture: VecDeque::new(),
                stop_in_settle: false,
            }
        }

        fn answers(mut self, render: Vec<DefaultAnswer>, capture: Vec<DefaultAnswer>) -> Self {
            self.render = render.into();
            self.capture = capture.into();
            self
        }

        fn next(queue: &mut VecDeque<DefaultAnswer>) -> DefaultAnswer {
            // The last answer repeats.
            if queue.len() > 1 {
                queue.pop_front().unwrap()
            } else {
                queue.front().cloned().unwrap_or(DefaultAnswer::Failed)
            }
        }
    }

    impl WatchBackend for Fake {
        fn register(&mut self) -> bool {
            let ok = self.register.pop_front().unwrap_or(true);
            self.log.push(format!("register {ok}"));
            ok
        }

        fn unregister(&mut self) {
            self.log.push("unregister".into());
        }

        fn query(&mut self, flow: DeviceFlow) -> DefaultAnswer {
            let answer = match flow {
                DeviceFlow::Render => Self::next(&mut self.render),
                DeviceFlow::Capture => Self::next(&mut self.capture),
            };
            self.log.push(format!("query {flow:?}"));
            answer
        }

        fn clear_notification(&mut self) {
            self.log.push("clear".into());
        }

        fn stopping(&mut self) -> bool {
            false
        }

        fn wait(&mut self, timeout: Duration) -> WatchWake {
            self.log.push(format!("wait {}ms", timeout.as_millis()));
            match self.steps.pop_front().unwrap_or(Step::Stop) {
                Step::Notified => WatchWake::Notified,
                Step::Timeout => WatchWake::Timeout,
                Step::Stop => WatchWake::Stop,
            }
        }

        fn settle(&mut self, duration: Duration) -> bool {
            self.log.push(format!("settle {}ms", duration.as_millis()));
            !self.stop_in_settle
        }
    }

    const TIMING: WatchTiming = WatchTiming::DEFAULT;

    fn dev(text: &str) -> DefaultAnswer {
        DefaultAnswer::Device(text.to_owned())
    }

    fn run(fake: &mut Fake) -> (LatestDefaults, usize) {
        let latest = LatestDefaults::default();
        let mut wakes = 0;
        run_watch(fake, &latest, TIMING, &mut || wakes += 1);
        (latest, wakes)
    }

    #[test]
    fn the_first_pass_registers_first_then_publishes_both_flows() {
        let mut fake = Fake::new(vec![Step::Stop]).answers(vec![dev("r")], vec![dev("m")]);
        let (latest, wakes) = run(&mut fake);
        assert_eq!(
            fake.log,
            [
                "register true",
                "clear",
                "query Render",
                "query Capture",
                "wait 30000ms",
                "unregister"
            ]
        );
        assert_eq!(wakes, 1);
        assert_eq!(latest.poll(0).unwrap().known, known("r", "m"));
    }

    #[test]
    fn no_default_device_is_published_as_a_value() {
        let mut fake =
            Fake::new(vec![]).answers(vec![DefaultAnswer::NoDevice], vec![DefaultAnswer::NoDevice]);
        let (latest, _) = run(&mut fake);
        let update = latest.poll(0).unwrap();
        assert_eq!(update.known.render, Some(None));
        assert_eq!(update.known.capture, Some(None));
    }

    #[test]
    fn a_failed_query_keeps_the_alias_and_is_retried_after_the_delay() {
        let mut fake = Fake::new(vec![Step::Notified, Step::Timeout, Step::Stop]).answers(
            vec![dev("a"), DefaultAnswer::Failed, dev("b")],
            vec![dev("m")],
        );
        let (latest, wakes) = run(&mut fake);
        // Pass 1 publishes a; pass 2 (render failed) keeps a and asks for the
        // short retry delay; pass 3 learns b.
        assert_eq!(wakes, 2, "the failed pass changed nothing to publish");
        let waits: Vec<&String> = fake.log.iter().filter(|l| l.starts_with("wait")).collect();
        assert_eq!(waits, ["wait 30000ms", "wait 2000ms", "wait 30000ms"]);
        assert_eq!(latest.poll(0).unwrap().known, known("b", "m"));
    }

    #[test]
    fn a_failure_before_any_answer_publishes_nothing() {
        let mut fake = Fake::new(vec![Step::Timeout, Step::Stop])
            .answers(vec![DefaultAnswer::Failed], vec![DefaultAnswer::Failed]);
        let (latest, wakes) = run(&mut fake);
        assert_eq!(wakes, 0);
        assert!(latest.poll(0).is_none(), "unknown is not 'no default'");
        let waits: Vec<&String> = fake.log.iter().filter(|l| l.starts_with("wait")).collect();
        assert_eq!(waits, ["wait 2000ms", "wait 2000ms"]);
    }

    #[test]
    fn a_failed_flow_does_not_hold_back_the_other_one() {
        let mut fake = Fake::new(vec![]).answers(vec![DefaultAnswer::Failed], vec![dev("m")]);
        let (latest, _) = run(&mut fake);
        let update = latest.poll(0).unwrap();
        assert_eq!(update.known.render, None);
        assert_eq!(update.known.capture, id("m"));
    }

    #[test]
    fn a_failed_registration_polls_and_registers_again() {
        let mut fake = Fake::new(vec![Step::Timeout, Step::Timeout, Step::Stop])
            .answers(vec![dev("a")], vec![dev("m")]);
        fake.register = VecDeque::from([false, true]);
        let (latest, wakes) = run(&mut fake);
        assert_eq!(
            fake.log
                .iter()
                .filter(|l| l.starts_with("register") || l.starts_with("wait"))
                .collect::<Vec<_>>(),
            [
                "register false",
                "wait 2000ms",
                "register true",
                "wait 30000ms",
                "wait 30000ms"
            ]
        );
        assert_eq!(wakes, 1, "an unchanged value is not published again");
        assert_eq!(latest.poll(0).unwrap().known, known("a", "m"));
        assert_eq!(
            fake.log.iter().filter(|l| *l == "unregister").count(),
            1,
            "unregistered once"
        );
    }

    #[test]
    fn nothing_is_unregistered_that_was_never_registered() {
        let mut fake = Fake::new(vec![Step::Stop]).answers(vec![dev("a")], vec![dev("m")]);
        fake.register = VecDeque::from([false]);
        run(&mut fake);
        assert!(!fake.log.iter().any(|l| l == "unregister"));
    }

    /// A notification starts one settling wait and one query pass; the flag is
    /// cleared after the wait and before the queries, so what arrived during
    /// the wait is answered by that pass and what arrives later notifies
    /// again.
    #[test]
    fn a_burst_of_notifications_is_one_pass() {
        let mut fake = Fake::new(vec![Step::Notified, Step::Stop])
            .answers(vec![dev("a"), dev("b")], vec![dev("m")]);
        let (latest, wakes) = run(&mut fake);
        let after_first: Vec<&str> = fake.log.iter().map(String::as_str).skip(4).collect();
        assert_eq!(
            after_first,
            [
                "wait 30000ms",
                "settle 250ms",
                "clear",
                "query Render",
                "query Capture",
                "wait 30000ms",
                "unregister"
            ]
        );
        assert_eq!(wakes, 2);
        assert_eq!(latest.poll(0).unwrap().known, known("b", "m"));
    }

    #[test]
    fn a_stop_during_the_settling_wait_ends_without_another_query() {
        let mut fake = Fake::new(vec![Step::Notified]).answers(vec![dev("a")], vec![dev("m")]);
        fake.stop_in_settle = true;
        run(&mut fake);
        assert_eq!(fake.log.iter().filter(|l| *l == "query Render").count(), 1);
        assert_eq!(fake.log.last().unwrap(), "unregister");
    }

    #[test]
    fn a_stop_after_registering_skips_the_queries() {
        struct StopAtOnce(Fake);
        impl WatchBackend for StopAtOnce {
            fn register(&mut self) -> bool {
                self.0.register()
            }
            fn unregister(&mut self) {
                self.0.unregister();
            }
            fn query(&mut self, flow: DeviceFlow) -> DefaultAnswer {
                self.0.query(flow)
            }
            fn clear_notification(&mut self) {
                self.0.clear_notification();
            }
            fn stopping(&mut self) -> bool {
                true
            }
            fn wait(&mut self, timeout: Duration) -> WatchWake {
                self.0.wait(timeout)
            }
            fn settle(&mut self, duration: Duration) -> bool {
                self.0.settle(duration)
            }
        }
        let mut backend = StopAtOnce(Fake::new(vec![]));
        let latest = LatestDefaults::default();
        run_watch(&mut backend, &latest, TIMING, &mut || {});
        assert_eq!(backend.0.log, ["register true", "unregister"]);
    }
}
