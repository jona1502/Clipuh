//! Watches the Windows default render and capture devices (console role).
//!
//! One thread per watcher, in the MTA, owns everything COM: the enumerator,
//! the `IMMNotificationClient` registration and every query. The loop and its
//! policies (burst settling, retries, keeping the last known value when a query
//! fails) are platform independent, see [`crate::defaults`]; this file is the
//! thin Windows backend of it.
//!
//! # Threading and shutdown
//!
//! * The callback object ([`DefaultChangeCallback`]) only calls `SetEvent` on a
//!   manual-reset event it owns an `Arc` of. It takes no lock, calls no COM or
//!   audio API, never joins and never unregisters. Windows runs it on a thread
//!   of its own.
//! * The registration ([`Registration`]: enumerator plus the callback's
//!   interface, unregistering in `Drop`) belongs to the watcher thread alone.
//!   It is created, used and dropped there, so it is unregistered on a thread
//!   that is in the MTA and is not a callback thread. The callback object never
//!   holds the registration, so releasing the last reference to the callback
//!   (possibly on Windows's thread, after unregistering) closes an event
//!   handle and nothing else.
//! * Use after free is impossible in either order: a callback that runs while
//!   the watcher shuts down touches only the event handle, which the callback
//!   object keeps alive through its own `Arc` for as long as Windows holds the
//!   object. A signal after the loop has ended is harmless.
//! * [`DefaultDeviceWatcher`]'s `Drop` signals the stop event and waits for the
//!   thread's completion event, for at most [`JOIN_LIMIT`], then joins. All
//!   waits of the loop (the idle wait, the settling wait, the retry delay) are
//!   waits on the stop event, so the thread leaves within one COM call. Only a
//!   COM call that hangs (an audio service that does not answer) can exceed the
//!   limit; the thread is then detached rather than blocking the recorder, and
//!   ends by itself as soon as the call returns. It owns everything it needs,
//!   so that is safe.
//! * Wake-ups of the consumer use `try_send` on the recorder's wake channel: a
//!   full channel already holds a pending wake, a disconnected one is a session
//!   that is over.

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, eCapture, eConsole, eRender,
};
use windows::Win32::System::Threading::{ResetEvent, WaitForMultipleObjects, WaitForSingleObject};
use windows::core::PCWSTR;

use super::devices::{create_enumerator, data_flow, device_id};
use super::stream::{ComGuard, OwnedHandle};
use crate::defaults::{
    DefaultAnswer, DefaultDevices, DefaultsFeed, DefaultsUpdate, KnownDefaults, LatestDefaults,
    WatchBackend, WatchTiming, WatchWake, answer_from_error, fold_answer, run_watch,
};
use crate::types::{AudioError, DeviceFlow};

/// Longest `Drop` waits for the watcher thread (see the module docs).
const JOIN_LIMIT: Duration = Duration::from_secs(3);

/// Milliseconds for a Win32 wait; never `INFINITE`.
fn wait_ms(duration: Duration) -> u32 {
    u32::try_from(duration.as_millis()).map_or(u32::MAX - 1, |ms| ms.min(u32::MAX - 1))
}

/// COM callback object. Its only effect is signaling an event; see the module
/// docs for why that is all it may do.
#[windows_core::implement(IMMNotificationClient)]
struct DefaultChangeCallback {
    notify: Arc<OwnedHandle>,
}

impl IMMNotificationClient_Impl for DefaultChangeCallback_Impl {
    fn OnDeviceStateChanged(
        &self,
        _device_id: &PCWSTR,
        _new_state: DEVICE_STATE,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _device_id: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _device_id: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _default_device_id: &PCWSTR,
    ) -> windows_core::Result<()> {
        if role == eConsole && (flow == eRender || flow == eCapture) {
            self.notify.signal();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _device_id: &PCWSTR,
        _key: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> windows_core::Result<()> {
        Ok(())
    }
}

/// A registered callback; unregisters on drop. Lives on the watcher thread
/// only.
struct Registration {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: `client` was registered on this enumerator in `register`.
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
        };
    }
}

/// What the watcher thread and its owner share.
struct Shared {
    latest: LatestDefaults,
    /// Manual-reset: the watcher is to stop.
    stop: OwnedHandle,
    /// Manual-reset: a default device changed (set by the callback).
    notify: Arc<OwnedHandle>,
    /// Manual-reset: the thread is done with everything it owns.
    done: OwnedHandle,
}

/// Signals `done` when the thread's closure ends, after everything it owned
/// (COM objects, the COM apartment) was released: it is declared first, so it
/// drops last.
struct SignalDone(Arc<Shared>);

impl Drop for SignalDone {
    fn drop(&mut self) {
        self.0.done.signal();
    }
}

struct WindowsBackend {
    shared: Arc<Shared>,
    registration: Option<Registration>,
}

impl WindowsBackend {
    fn enumerator(&self) -> Option<IMMDeviceEnumerator> {
        match &self.registration {
            Some(registration) => Some(registration.enumerator.clone()),
            None => create_enumerator().ok(),
        }
    }
}

impl WatchBackend for WindowsBackend {
    fn register(&mut self) -> bool {
        if self.registration.is_some() {
            return true;
        }
        let Ok(enumerator) = create_enumerator() else {
            return false;
        };
        let client: IMMNotificationClient = DefaultChangeCallback {
            notify: Arc::clone(&self.shared.notify),
        }
        .into();
        // SAFETY: valid enumerator and callback object; unregistered by
        // `Registration::drop` on this thread.
        if unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.is_err() {
            return false;
        }
        self.registration = Some(Registration { enumerator, client });
        true
    }

    fn unregister(&mut self) {
        self.registration = None;
    }

    fn query(&mut self, flow: DeviceFlow) -> DefaultAnswer {
        match self.enumerator() {
            Some(enumerator) => query_default(&enumerator, flow),
            None => DefaultAnswer::Failed,
        }
    }

    fn clear_notification(&mut self) {
        // SAFETY: valid event handle owned by `shared`.
        let _ = unsafe { ResetEvent(self.shared.notify.0) };
    }

    fn stopping(&mut self) -> bool {
        // SAFETY: valid event handle owned by `shared`.
        unsafe { WaitForSingleObject(self.shared.stop.0, 0) == WAIT_OBJECT_0 }
    }

    fn wait(&mut self, timeout: Duration) -> WatchWake {
        let handles = [self.shared.stop.0, self.shared.notify.0];
        // SAFETY: both handles are valid events owned by `shared`.
        let result = unsafe { WaitForMultipleObjects(&handles, false, wait_ms(timeout)) };
        if result == WAIT_OBJECT_0 {
            WatchWake::Stop
        } else if result.0 == WAIT_OBJECT_0.0 + 1 {
            WatchWake::Notified
        } else if result == WAIT_TIMEOUT {
            WatchWake::Timeout
        } else {
            // A failed wait must not spin: treat it like the delay passing.
            WatchWake::Timeout
        }
    }

    fn settle(&mut self, duration: Duration) -> bool {
        // SAFETY: valid event handle owned by `shared`.
        unsafe { WaitForSingleObject(self.shared.stop.0, wait_ms(duration)) != WAIT_OBJECT_0 }
    }
}

/// The console-role default device of `flow`. Only `E_NOTFOUND` is "there is
/// none"; any other failure is no answer.
fn query_default(enumerator: &IMMDeviceEnumerator, flow: DeviceFlow) -> DefaultAnswer {
    // SAFETY: valid enumerator.
    match unsafe { enumerator.GetDefaultAudioEndpoint(data_flow(flow), eConsole) } {
        Ok(device) => device_id(&device).map_or(DefaultAnswer::Failed, DefaultAnswer::Device),
        Err(error) => answer_from_error(error.code().0),
    }
}

/// One query of both defaults, for the start of a session (and for manual
/// recordings, which never watch): `GetDefaultAudioEndpoint` directly, no
/// device listing. A failed query counts as "no default" here, there being
/// nothing known to keep.
pub fn query_default_devices() -> DefaultDevices {
    let _com = ComGuard::init();
    let enumerator = create_enumerator().ok();
    let answer = |flow| {
        let answer = enumerator
            .as_ref()
            .map_or(DefaultAnswer::Failed, |e| query_default(e, flow));
        fold_answer(None, answer).0
    };
    KnownDefaults {
        render: answer(DeviceFlow::Render),
        capture: answer(DeviceFlow::Capture),
    }
    .resolve(&DefaultDevices::default())
}

/// Watches the default devices on a thread of its own and publishes the
/// latest value; wakes the owner's channel when it changes. Dropping it stops
/// and joins the thread (see the module docs).
pub struct DefaultDeviceWatcher {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl DefaultDeviceWatcher {
    /// Starts watching; `wake` gets a `try_send(())` whenever a new value was
    /// published. Fails only when the thread or its events cannot be created.
    /// A registration that does not work (yet) is retried by the thread.
    pub fn start(wake: std::sync::mpsc::SyncSender<()>) -> Result<Self, AudioError> {
        Self::start_with(wake, WatchTiming::DEFAULT)
    }

    fn start_with(
        wake: std::sync::mpsc::SyncSender<()>,
        timing: WatchTiming,
    ) -> Result<Self, AudioError> {
        let shared = Arc::new(Shared {
            latest: LatestDefaults::default(),
            stop: OwnedHandle::new_event(true)?,
            notify: Arc::new(OwnedHandle::new_event(true)?),
            done: OwnedHandle::new_event(true)?,
        });
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("clipper-default-devices".into())
            .spawn(move || {
                // Declaration order is reverse drop order: `done` last.
                let _done = SignalDone(Arc::clone(&thread_shared));
                let _com = ComGuard::init();
                let mut backend = WindowsBackend {
                    shared: Arc::clone(&thread_shared),
                    registration: None,
                };
                let mut published = || {
                    let _ = wake.try_send(());
                };
                run_watch(&mut backend, &thread_shared.latest, timing, &mut published);
                // Unregisters (if it still is) before COM goes away.
                drop(backend);
            })
            .map_err(|e| AudioError::Os(format!("default device watcher thread: {e}")))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// The latest published value when its generation is greater than
    /// `after`.
    pub fn latest(&self, after: u64) -> Option<DefaultsUpdate> {
        self.shared.latest.poll(after)
    }
}

impl DefaultsFeed for DefaultDeviceWatcher {
    fn poll(&self, after: u64) -> Option<DefaultsUpdate> {
        self.latest(after)
    }
}

impl Drop for DefaultDeviceWatcher {
    fn drop(&mut self) {
        self.shared.stop.signal();
        if let Some(thread) = self.thread.take() {
            // SAFETY: valid event handle owned by `shared`.
            let finished = unsafe { WaitForSingleObject(self.shared.done.0, wait_ms(JOIN_LIMIT)) }
                == WAIT_OBJECT_0;
            if finished {
                let _ = thread.join();
            }
            // Otherwise a COM call hangs: detached (module docs).
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    use std::time::Instant;
    use windows::Win32::Media::Audio::{eAll, eCommunications};

    fn quick() -> WatchTiming {
        WatchTiming {
            settle: Duration::from_millis(5),
            retry: Duration::from_millis(20),
            recheck: Duration::from_millis(50),
        }
    }

    /// The callback signals the event for the console role of either flow and
    /// for nothing else; it does nothing but signal.
    #[test]
    fn the_callback_only_signals_for_console_default_changes() {
        let notify = Arc::new(OwnedHandle::new_event(true).unwrap());
        let client: IMMNotificationClient = DefaultChangeCallback {
            notify: Arc::clone(&notify),
        }
        .into();
        let signaled = || {
            // SAFETY: valid event handle.
            unsafe { WaitForSingleObject(notify.0, 0) == WAIT_OBJECT_0 }
        };
        let call = |flow, role| {
            // SAFETY: valid COM object; a null id is allowed by the callback.
            unsafe { client.OnDefaultDeviceChanged(flow, role, PCWSTR::null()) }.unwrap();
        };
        assert!(!signaled());
        call(eRender, eCommunications);
        call(eCapture, windows::Win32::Media::Audio::eMultimedia);
        call(eAll, eConsole);
        assert!(!signaled());
        call(eRender, eConsole);
        assert!(signaled());
        // SAFETY: valid event handle.
        unsafe { ResetEvent(notify.0) }.unwrap();
        call(eCapture, eConsole);
        assert!(signaled());
    }

    /// Start and stop the real watcher (real COM thread, real registration
    /// attempt, no device is opened and no default is changed) many times. It
    /// needs no audio hardware and no audio service: a missing service only
    /// makes the thread retry. Every cycle must end promptly and release
    /// everything the thread owned.
    #[test]
    fn start_stop_stress_works_without_hardware_and_stops_promptly() {
        let begin = Instant::now();
        let mut slowest = Duration::ZERO;
        for round in 0..60_u32 {
            let (wake, wakes) = sync_channel(1);
            let timing = if round % 2 == 0 {
                WatchTiming::DEFAULT
            } else {
                quick()
            };
            let watcher = DefaultDeviceWatcher::start_with(wake, timing).expect("starts");
            let weak = Arc::downgrade(&watcher.shared);
            // Immediately, mid-startup, and after a settled loop.
            match round % 3 {
                0 => {}
                1 => std::thread::sleep(Duration::from_millis(3)),
                _ => std::thread::sleep(Duration::from_millis(40)),
            }
            let stop = Instant::now();
            drop(watcher);
            slowest = slowest.max(stop.elapsed());
            assert!(
                weak.upgrade().is_none(),
                "round {round}: the thread still holds the shared state"
            );
            // The thread's clone of the wake sender is gone with it.
            while wakes.try_recv().is_ok() {}
            assert!(
                matches!(
                    wakes.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Disconnected)
                ),
                "round {round}: the wake sender outlived the watcher"
            );
        }
        let total = begin.elapsed();
        println!("60 start/stop cycles in {total:?}, slowest drop {slowest:?}");
        assert!(slowest < Duration::from_secs(1), "slowest drop {slowest:?}");
        assert!(total < Duration::from_secs(30), "total {total:?}");
    }

    /// A watcher that sits in its idle wait stops at once, whatever the delay
    /// of that wait (here: the 30 s backstop).
    #[test]
    fn an_idle_watcher_stops_without_waiting_for_its_delays() {
        let (wake, _wakes) = sync_channel(1);
        let watcher = DefaultDeviceWatcher::start(wake).expect("starts");
        std::thread::sleep(Duration::from_millis(200));
        let stop = Instant::now();
        drop(watcher);
        let elapsed = stop.elapsed();
        println!("idle watcher stopped in {elapsed:?}");
        assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
    }

    /// Whatever the machine has (devices, none, or no audio service), the
    /// watcher publishes at most consistent values and wakes its owner once
    /// per published value. Reads default ids only.
    #[test]
    fn the_watcher_publishes_what_it_finds_and_wakes_its_owner() {
        let (wake, wakes) = sync_channel(1);
        let watcher = DefaultDeviceWatcher::start_with(wake, quick()).expect("starts");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut update = None;
        while update.is_none() && Instant::now() < deadline {
            update = watcher.latest(0);
            std::thread::sleep(Duration::from_millis(5));
        }
        match update {
            Some(update) => {
                println!("first value: {update:?}");
                assert_eq!(update.generation, 1);
                assert!(!update.known.is_empty());
                assert!(wakes.try_recv().is_ok(), "published without a wake");
            }
            None => println!("no value within 3 s (no audio service?)"),
        }
    }

    #[test]
    fn the_start_query_reads_default_ids_without_failing() {
        let defaults = query_default_devices();
        println!("defaults: {defaults:?}");
    }
}
