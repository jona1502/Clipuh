//! Connection to the PipeWire daemon and the registry feed that keeps a
//! [`Graph`] current. Everything here runs on the thread that owns the
//! PipeWire main loop; none of it is `Send`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use pipewire as pw;
use pw::context::ContextRc;
use pw::core::CoreRc;
use pw::main_loop::MainLoopRc;
use pw::metadata::Metadata;
use pw::node::{Node, NodeState as PwNodeState};
use pw::proxy::{Listener, ProxyT};
use pw::registry::{GlobalObject, RegistryRc};
use pw::spa::utils::dict::DictRef;
use pw::types::ObjectType;

use super::graph::{CLASS_OUTPUT_STREAM, Graph, NodeState, Props};
use crate::types::AudioError;

/// Name of the metadata object that holds the default devices.
const DEFAULT_METADATA: &str = "default";

pub(crate) fn init() {
    static INIT: Once = Once::new();
    INIT.call_once(pw::init);
}

fn props_of(dict: Option<&DictRef>) -> Props {
    dict.map(|d| {
        d.iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    })
    .unwrap_or_default()
}

/// Whether a PipeWire daemon can be expected: its socket exists. Cheap, does
/// not connect.
pub(crate) fn daemon_socket_present() -> bool {
    if std::env::var_os("PIPEWIRE_REMOTE").is_some() {
        return true;
    }
    let name = std::env::var("PIPEWIRE_CORE").unwrap_or_else(|_| "pipewire-0".to_owned());
    let dir =
        std::env::var_os("PIPEWIRE_RUNTIME_DIR").or_else(|| std::env::var_os("XDG_RUNTIME_DIR"));
    dir.is_some_and(|dir| std::path::Path::new(&dir).join(name).exists())
}

/// A connection to the daemon: main loop, context and core, with the loss of
/// the connection noted.
pub(crate) struct Session {
    pub mainloop: MainLoopRc,
    // Declared before `context` so the core is released first.
    pub core: CoreRc,
    _context: ContextRc,
    _listener: pw::core::Listener,
    /// Set when the daemon went away (or the connection failed).
    pub lost: Rc<Cell<Option<String>>>,
}

impl Session {
    /// A connection on a main loop of its own, for one-shot queries. The loop
    /// stops when the connection is lost.
    pub fn connect() -> Result<Self, AudioError> {
        init();
        let mainloop = MainLoopRc::new(None)
            .map_err(|e| AudioError::Os(format!("PipeWire main loop: {e}")))?;
        Self::connect_on(&mainloop, true)
    }

    /// A connection on `mainloop`; `quit_on_loss` stops the loop when the
    /// daemon goes away (otherwise only [`Self::lost_reason`] tells).
    pub fn connect_on(mainloop: &MainLoopRc, quit_on_loss: bool) -> Result<Self, AudioError> {
        let mainloop = mainloop.clone();
        let context = ContextRc::new(&mainloop, None)
            .map_err(|e| AudioError::Os(format!("PipeWire context: {e}")))?;
        let core = context.connect_rc(None).map_err(|e| {
            AudioError::SourceUnavailable(format!("PipeWire is not reachable: {e}"))
        })?;
        let lost: Rc<Cell<Option<String>>> = Rc::new(Cell::new(None));
        let listener = {
            let lost = Rc::clone(&lost);
            let weak = mainloop.downgrade();
            core.add_listener_local()
                .error(move |id, _seq, res, message| {
                    // Errors on other objects (a refused stream) are theirs to
                    // handle; a core error is the connection (EPIPE).
                    if id == 0 {
                        lost.set(Some(format!("PipeWire connection lost ({res}): {message}")));
                        if quit_on_loss && let Some(mainloop) = weak.upgrade() {
                            mainloop.quit();
                        }
                    }
                })
                .register()
        };
        Ok(Self {
            mainloop,
            core,
            _context: context,
            _listener: listener,
            lost,
        })
    }

    pub fn lost_reason(&self) -> Option<String> {
        let reason = self.lost.take();
        self.lost.set(reason.clone());
        reason
    }
}

/// What the feed binds beyond the plain registry data.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FeedOptions {
    /// Follow the run state of application output streams (for "playing").
    pub stream_state: bool,
}

type Proxies = HashMap<u32, (Box<dyn ProxyT>, Vec<Box<dyn Listener>>)>;

/// Keeps `graph` current from the registry until dropped. `changed` runs
/// after every change of the graph, on the loop thread, outside of any
/// borrow of the graph.
pub(crate) struct Feed {
    pub graph: Rc<RefCell<Graph>>,
    _registry: RegistryRc,
    _listener: pw::registry::Listener,
    _proxies: Rc<RefCell<Proxies>>,
}

impl Feed {
    pub fn start(core: &CoreRc, options: FeedOptions, changed: impl Fn() + 'static) -> Self {
        let registry = core.get_registry_rc().expect("registry of a live core");
        let graph = Rc::new(RefCell::new(Graph::default()));
        let proxies: Rc<RefCell<Proxies>> = Rc::default();
        let changed: Rc<dyn Fn()> = Rc::new(changed);

        let listener = {
            let registry_weak = registry.downgrade();
            let graph_add = Rc::clone(&graph);
            let graph_remove = Rc::clone(&graph);
            let proxies_add = Rc::clone(&proxies);
            let proxies_remove = Rc::clone(&proxies);
            let changed_add = Rc::clone(&changed);
            let changed_remove = Rc::clone(&changed);
            registry
                .add_listener_local()
                .global(move |object| {
                    let Some(registry) = registry_weak.upgrade() else {
                        return;
                    };
                    let touched = on_global(
                        &registry,
                        object,
                        options,
                        &graph_add,
                        &proxies_add,
                        &changed_add,
                    );
                    if touched {
                        changed_add();
                    }
                })
                .global_remove(move |id| {
                    proxies_remove.borrow_mut().remove(&id);
                    graph_remove.borrow_mut().remove(id);
                    changed_remove();
                })
                .register()
        };
        Self {
            graph,
            _registry: registry,
            _listener: listener,
            _proxies: proxies,
        }
    }
}

/// Handles one new global. Returns whether the graph changed.
fn on_global(
    registry: &RegistryRc,
    object: &GlobalObject<&DictRef>,
    options: FeedOptions,
    graph: &Rc<RefCell<Graph>>,
    proxies: &Rc<RefCell<Proxies>>,
    changed: &Rc<dyn Fn()>,
) -> bool {
    match object.type_ {
        ObjectType::Node => {
            let props = props_of(object.props);
            let stream = props.get("media.class").map(String::as_str) == Some(CLASS_OUTPUT_STREAM);
            graph.borrow_mut().add_node(object.id, props);
            if options.stream_state
                && stream
                && let Ok(node) = registry.bind::<Node, _>(object)
            {
                let id = object.id;
                let graph = Rc::clone(graph);
                let changed = Rc::clone(changed);
                let listener = node
                    .add_listener_local()
                    .info(move |info| {
                        let state = match info.state() {
                            PwNodeState::Error(_) => NodeState::Error,
                            PwNodeState::Creating => NodeState::Creating,
                            PwNodeState::Suspended => NodeState::Suspended,
                            PwNodeState::Idle => NodeState::Idle,
                            PwNodeState::Running => NodeState::Running,
                        };
                        {
                            let mut graph = graph.borrow_mut();
                            graph.set_node_state(id, state);
                            graph.update_node_props(id, props_of(info.props()));
                        }
                        changed();
                    })
                    .register();
                proxies
                    .borrow_mut()
                    .insert(id, (Box::new(node), vec![Box::new(listener)]));
            }
            true
        }
        ObjectType::Link => {
            graph
                .borrow_mut()
                .add_link(object.id, &props_of(object.props));
            true
        }
        ObjectType::Client => {
            graph
                .borrow_mut()
                .add_client(object.id, props_of(object.props));
            true
        }
        ObjectType::Metadata => {
            let is_default = object
                .props
                .and_then(|p| p.get("metadata.name"))
                .is_some_and(|name| name == DEFAULT_METADATA);
            if is_default && let Ok(metadata) = registry.bind::<Metadata, _>(object) {
                let graph = Rc::clone(graph);
                let changed = Rc::clone(changed);
                let listener = metadata
                    .add_listener_local()
                    .property(move |subject, key, _type, value| {
                        // Subject 0 is the daemon itself; other subjects are
                        // per-node settings (stream targets).
                        if subject == 0 && graph.borrow_mut().set_default(key, value) {
                            changed();
                        }
                        0
                    })
                    .register();
                proxies
                    .borrow_mut()
                    .insert(object.id, (Box::new(metadata), vec![Box::new(listener)]));
            }
            false
        }
        _ => false,
    }
}

/// Asks the daemon for `rounds` round trips in a row (the registry replay
/// and the metadata properties that follow the binding of their object need
/// two) and calls `done` when the last one returned. The returned listener
/// must be kept alive until then.
pub(crate) fn settle_requests(
    session: &Session,
    rounds: u32,
    done: impl Fn() + 'static,
) -> pw::core::Listener {
    let seen = Rc::new(Cell::new(0u32));
    let core = session.core.clone();
    let listener = session
        .core
        .add_listener_local()
        .done(move |_id, _seq| {
            seen.set(seen.get() + 1);
            if seen.get() == rounds {
                done();
            } else if seen.get() < rounds {
                let _ = core.sync(0);
            }
        })
        .register();
    let _ = session.core.sync(0);
    listener
}

/// Runs `session`'s loop until the replay finished, the connection is lost or
/// `timeout` passes.
pub(crate) fn settle(session: &Session, timeout: Duration) -> Result<(), AudioError> {
    let weak = session.mainloop.downgrade();
    let _listener = settle_requests(session, 2, move || {
        if let Some(mainloop) = weak.upgrade() {
            mainloop.quit();
        }
    });
    let timed_out = Rc::new(Cell::new(false));
    let timer = {
        let timed_out = Rc::clone(&timed_out);
        let weak = session.mainloop.downgrade();
        session.mainloop.loop_().add_timer(move |_| {
            timed_out.set(true);
            if let Some(mainloop) = weak.upgrade() {
                mainloop.quit();
            }
        })
    };
    timer.update_timer(Some(timeout), None);
    session.mainloop.run();
    if let Some(reason) = session.lost_reason() {
        return Err(AudioError::SourceUnavailable(reason));
    }
    if timed_out.get() {
        return Err(AudioError::SourceUnavailable(
            "PipeWire did not answer in time".to_owned(),
        ));
    }
    Ok(())
}

/// A consistent copy of the graph, taken over a short-lived connection.
/// Blocking (typically a few milliseconds); call off the UI thread.
pub(crate) fn snapshot(options: FeedOptions) -> Result<Graph, AudioError> {
    let session = Session::connect()?;
    let feed = Feed::start(&session.core, options, || {});
    settle(&session, Duration::from_secs(3))?;
    let graph = std::mem::take(&mut *feed.graph.borrow_mut());
    Ok(graph)
}
