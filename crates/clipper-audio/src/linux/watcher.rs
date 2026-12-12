//! Watches the default output and input devices of the audio server.
//!
//! One thread with its own PipeWire connection follows the `default`
//! metadata object, so a change is delivered the moment the session manager
//! makes it (no polling). Everything that decides what a published value
//! means ([`LatestDefaults`]) is platform independent, see [`crate::defaults`].
//! A lost connection keeps the last known value and is retried.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::main_loop::MainLoopRc;

use super::feed::{Feed, FeedOptions, Session, init, settle_requests};
use super::graph::Graph;
use crate::defaults::{DefaultsFeed, DefaultsUpdate, KnownDefaults, LatestDefaults};
use crate::types::AudioError;

const RETRY: Duration = Duration::from_secs(2);

/// Publishes defaults and keeps the loop's lifetime in one place.
pub struct DefaultDeviceWatcher {
    latest: Arc<LatestDefaults>,
    stop: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl DefaultDeviceWatcher {
    /// Starts watching; `wake` gets a `try_send(())` whenever a new value was
    /// published. Fails only when the thread cannot be created; a daemon that
    /// is not there (yet) is retried by the thread.
    pub fn start(wake: SyncSender<()>) -> Result<Self, AudioError> {
        let latest = Arc::new(LatestDefaults::default());
        let (stop, stop_receiver) = pw::channel::channel::<()>();
        let thread_latest = Arc::clone(&latest);
        let thread = std::thread::Builder::new()
            .name("clipper-default-devices".into())
            .spawn(move || run(&thread_latest, &wake, stop_receiver))
            .map_err(|e| AudioError::Os(format!("default device watcher thread: {e}")))?;
        Ok(Self {
            latest,
            stop,
            thread: Some(thread),
        })
    }

    /// The latest published value when its generation is greater than `after`.
    pub fn latest(&self, after: u64) -> Option<DefaultsUpdate> {
        self.latest.poll(after)
    }
}

impl DefaultsFeed for DefaultDeviceWatcher {
    fn poll(&self, after: u64) -> Option<DefaultsUpdate> {
        self.latest(after)
    }
}

impl Drop for DefaultDeviceWatcher {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(latest: &Arc<LatestDefaults>, wake: &SyncSender<()>, stop: pw::channel::Receiver<()>) {
    init();
    let Ok(mainloop) = MainLoopRc::new(None) else {
        return;
    };
    let stopped = Rc::new(Cell::new(false));
    let _stop = stop.attach(mainloop.loop_(), {
        let stopped = Rc::clone(&stopped);
        let weak = mainloop.downgrade();
        move |()| {
            stopped.set(true);
            if let Some(mainloop) = weak.upgrade() {
                mainloop.quit();
            }
        }
    });
    while !stopped.get() {
        if let Ok(session) = Session::connect_on(&mainloop, true) {
            watch(&session, latest, wake);
        }
        if stopped.get() {
            break;
        }
        // Wait out the retry delay on the loop so a stop request ends it.
        let weak = mainloop.downgrade();
        let timer = mainloop.loop_().add_timer(move |_| {
            if let Some(mainloop) = weak.upgrade() {
                mainloop.quit();
            }
        });
        timer.update_timer(Some(RETRY), None);
        mainloop.run();
    }
}

/// Follows one connection until it is lost or a stop quits the loop.
fn watch(session: &Session, latest: &Arc<LatestDefaults>, wake: &SyncSender<()>) {
    let ready = Rc::new(Cell::new(false));
    // The feed owns the graph but needs the publisher at creation, and the
    // publisher reads the graph: the slot closes the circle.
    let graph: Rc<RefCell<Option<Rc<RefCell<Graph>>>>> = Rc::default();
    let publish: Rc<dyn Fn()> = {
        let (ready, graph) = (Rc::clone(&ready), Rc::clone(&graph));
        let (latest, wake) = (Arc::clone(latest), wake.clone());
        // Published once the registry replay is complete (before it, "no
        // default" would only mean "not heard yet").
        Rc::new(move || {
            if !ready.get() {
                return;
            }
            let known = graph.borrow().as_ref().map(|graph| {
                let graph = graph.borrow();
                KnownDefaults {
                    render: Some(graph.default_sink_name().map(str::to_owned)),
                    capture: Some(graph.default_source_name().map(str::to_owned)),
                }
            });
            if let Some(known) = known
                && latest.publish(known, Instant::now())
            {
                let _ = wake.try_send(());
            }
        })
    };
    let feed = {
        let publish = Rc::clone(&publish);
        Feed::start(&session.core, FeedOptions::default(), move || publish())
    };
    *graph.borrow_mut() = Some(Rc::clone(&feed.graph));
    let _settle = {
        let publish = Rc::clone(&publish);
        settle_requests(session, 2, move || {
            ready.set(true);
            publish();
        })
    };
    session.mainloop.run();
    // The closures hold the graph; release it before the feed goes.
    *graph.borrow_mut() = None;
}
