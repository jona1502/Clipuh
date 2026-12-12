//! Pure model of the parts of the PipeWire graph the audio engine cares
//! about: nodes (sinks, sources, application output streams), the links
//! between them, the clients that own them and the default devices.
//!
//! The model is fed by registry events (see [`super::feed`]) and holds no
//! PipeWire object, so everything that decides something (which node is the
//! default output, which application owns a stream, which streams reach a
//! sink) is unit tested without a PipeWire daemon.

use std::collections::{BTreeMap, HashMap};

/// Property bag of a graph object (every key and value as text).
pub(crate) type Props = BTreeMap<String, String>;

pub(crate) const CLASS_OUTPUT_STREAM: &str = "Stream/Output/Audio";

/// What the daemon says a node is doing (`node info` state).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum NodeState {
    #[default]
    Unknown,
    Error,
    Creating,
    Suspended,
    Idle,
    Running,
}

#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub id: u32,
    /// `object.serial`: unique for the lifetime of the daemon (ids are
    /// reused), what `target.object` should name.
    pub serial: u64,
    pub name: String,
    pub class: String,
    pub props: Props,
    pub state: NodeState,
}

impl Node {
    pub fn prop(&self, key: &str) -> Option<&str> {
        self.props.get(key).map(String::as_str)
    }

    pub fn is_sink(&self) -> bool {
        self.class.starts_with("Audio/Sink")
    }

    pub fn is_source(&self) -> bool {
        self.class.starts_with("Audio/Source")
    }

    pub fn is_output_stream(&self) -> bool {
        self.class == CLASS_OUTPUT_STREAM
    }

    /// Human readable name of a device node.
    pub fn description(&self) -> String {
        self.prop("node.description")
            .or_else(|| self.prop("node.nick"))
            .unwrap_or(&self.name)
            .to_owned()
    }

    /// Channel count of a device node, when it says.
    pub fn channels(&self) -> Option<u16> {
        self.prop("audio.channels")?.trim().parse().ok()
    }

    pub fn client_id(&self) -> Option<u32> {
        self.prop("client.id")?.trim().parse().ok()
    }
}

/// Who plays a stream, as far as PipeWire knows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AppIdentity {
    pub pid: Option<u32>,
    /// `application.process.binary` (file name only).
    pub binary: Option<String>,
    /// `application.name`, falling back to the node description.
    pub name: String,
    pub icon: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct Graph {
    nodes: BTreeMap<u32, Node>,
    /// link id -> (output node, input node). One link per channel pair, so
    /// two nodes are usually joined by several links.
    links: HashMap<u32, (u32, u32)>,
    clients: HashMap<u32, Props>,
    default_sink: Option<String>,
    default_source: Option<String>,
}

fn parse_u32(text: Option<&String>) -> Option<u32> {
    text?.trim().parse().ok()
}

impl Graph {
    pub fn add_node(&mut self, id: u32, props: Props) {
        let class = props.get("media.class").cloned().unwrap_or_default();
        let name = props.get("node.name").cloned().unwrap_or_default();
        let serial = props
            .get("object.serial")
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(u64::from(id));
        let state = self.nodes.get(&id).map_or(NodeState::Unknown, |n| n.state);
        self.nodes.insert(
            id,
            Node {
                id,
                serial,
                name,
                class,
                props,
                state,
            },
        );
    }

    pub fn set_node_state(&mut self, id: u32, state: NodeState) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.state = state;
        }
    }

    /// Merges properties reported by a later node info (they win).
    pub fn update_node_props(&mut self, id: u32, props: Props) {
        if let Some(node) = self.nodes.get_mut(&id) {
            node.props.extend(props);
            if let Some(name) = node.props.get("node.name") {
                node.name.clone_from(name);
            }
        }
    }

    pub fn add_link(&mut self, id: u32, props: &Props) {
        if let (Some(out), Some(input)) = (
            parse_u32(props.get("link.output.node")),
            parse_u32(props.get("link.input.node")),
        ) {
            self.links.insert(id, (out, input));
        }
    }

    pub fn add_client(&mut self, id: u32, props: Props) {
        self.clients.insert(id, props);
    }

    /// Removes whatever object `id` was. Returns `true` when it was a node.
    pub fn remove(&mut self, id: u32) -> bool {
        self.links.remove(&id);
        self.clients.remove(&id);
        let node = self.nodes.remove(&id).is_some();
        if node {
            self.links
                .retain(|_, (out, input)| *out != id && *input != id);
        }
        node
    }

    /// One property of the `default` metadata object. `value` is the JSON
    /// text PipeWire stores (`{"name":"alsa_output..."}`); `None` clears it.
    /// Returns whether a default changed.
    pub fn set_default(&mut self, key: Option<&str>, value: Option<&str>) -> bool {
        let parsed = value.and_then(json_name);
        match key {
            Some("default.audio.sink") if self.default_sink != parsed => {
                self.default_sink = parsed;
                true
            }
            Some("default.audio.source") if self.default_source != parsed => {
                self.default_source = parsed;
                true
            }
            // `None` key clears the whole object.
            None if self.default_sink.is_some() || self.default_source.is_some() => {
                self.default_sink = None;
                self.default_source = None;
                true
            }
            _ => false,
        }
    }

    pub fn default_sink_name(&self) -> Option<&str> {
        self.default_sink.as_deref()
    }

    pub fn default_source_name(&self) -> Option<&str> {
        self.default_source.as_deref()
    }

    pub fn node(&self, id: u32) -> Option<&Node> {
        self.nodes.get(&id)
    }

    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    pub fn sinks(&self) -> impl Iterator<Item = &Node> {
        self.nodes().filter(|n| n.is_sink())
    }

    pub fn sources(&self) -> impl Iterator<Item = &Node> {
        self.nodes().filter(|n| n.is_source())
    }

    pub fn output_streams(&self) -> impl Iterator<Item = &Node> {
        self.nodes().filter(|n| n.is_output_stream())
    }

    /// The sink an output selection names: the node called `device`, or the
    /// default sink for `None`. Never another device.
    pub fn resolve_sink(&self, device: Option<&str>) -> Option<&Node> {
        let wanted = device.or(self.default_sink.as_deref())?;
        self.sinks().find(|n| n.name == wanted)
    }

    /// The source a microphone selection names (`None`: the default).
    pub fn resolve_source(&self, device: Option<&str>) -> Option<&Node> {
        let wanted = device.or(self.default_source.as_deref())?;
        self.sources().find(|n| n.name == wanted)
    }

    /// Whether any link feeds `sink`'s input from `node`.
    fn linked_into(&self, node: u32, sink: u32) -> bool {
        self.links.values().any(|&(o, i)| o == node && i == sink)
    }

    fn has_output_link(&self, node: u32) -> bool {
        self.links.values().any(|&(o, _)| o == node)
    }

    /// Output streams that play into `sink` right now.
    pub fn streams_into(&self, sink: u32) -> Vec<&Node> {
        self.output_streams()
            .filter(|n| self.linked_into(n.id, sink))
            .collect()
    }

    /// Output streams that are not (yet) linked anywhere: they appear a
    /// moment before the session manager links them.
    pub fn unlinked_streams(&self) -> Vec<&Node> {
        self.output_streams()
            .filter(|n| !self.has_output_link(n.id))
            .collect()
    }

    pub fn identity(&self, node: &Node) -> AppIdentity {
        let client = node.client_id().and_then(|id| self.clients.get(&id));
        let from_client = |key: &str| client.and_then(|c| c.get(key)).map(String::as_str);
        let pick = |key: &str| node.prop(key).or_else(|| from_client(key));
        // Pulse clients are proxied by the pipewire-pulse server: the
        // connection's `pipewire.sec.pid` is the server, not the program.
        let proxied = from_client("client.api") == Some("pipewire-pulse")
            || node.prop("client.api") == Some("pipewire-pulse");
        let pid = pick("application.process.id")
            .and_then(|p| p.trim().parse::<u32>().ok())
            .or_else(|| {
                if proxied {
                    None
                } else {
                    from_client("pipewire.sec.pid").and_then(|p| p.trim().parse().ok())
                }
            })
            .filter(|pid| *pid > 0);
        let binary = pick("application.process.binary")
            .map(|b| b.rsplit('/').next().unwrap_or(b).trim().to_owned())
            .filter(|b| !b.is_empty());
        let name = pick("application.name")
            .or_else(|| node.prop("node.description"))
            .unwrap_or(&node.name)
            .to_owned();
        let icon = ["application.icon-name", "application.icon_name"]
            .iter()
            .find_map(|key| pick(key))
            .map(str::to_owned)
            .filter(|i| !i.is_empty());
        AppIdentity {
            pid,
            binary,
            name,
            icon,
        }
    }
}

/// The `name` of a default-device JSON value (`{"name":"x"}`), or a bare
/// string. Handles the escapes PipeWire writes; not a general JSON parser.
pub(crate) fn json_name(text: &str) -> Option<String> {
    let text = text.trim();
    let Some(start) = text.find("\"name\"") else {
        return (!text.is_empty() && !text.starts_with('{')).then(|| text.to_owned());
    };
    let rest = text[start + "\"name\"".len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return (!out.is_empty()).then_some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn props(pairs: &[(&str, &str)]) -> Props {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    pub fn sink(graph: &mut Graph, id: u32, name: &str) {
        graph.add_node(
            id,
            props(&[
                ("media.class", "Audio/Sink"),
                ("node.name", name),
                ("object.serial", &format!("{}", 1000 + id)),
            ]),
        );
    }

    pub fn stream(graph: &mut Graph, id: u32, name: &str, client: u32) {
        graph.add_node(
            id,
            props(&[
                ("media.class", CLASS_OUTPUT_STREAM),
                ("node.name", name),
                ("client.id", &client.to_string()),
                ("object.serial", &format!("{}", 1000 + id)),
            ]),
        );
    }

    pub fn link(graph: &mut Graph, id: u32, out: u32, input: u32) {
        graph.add_link(
            id,
            &props(&[
                ("link.output.node", &out.to_string()),
                ("link.input.node", &input.to_string()),
            ]),
        );
    }

    #[test]
    fn default_names_come_from_json() {
        assert_eq!(
            json_name(r#"{"name":"alsa_output.usb-X.analog-stereo"}"#).as_deref(),
            Some("alsa_output.usb-X.analog-stereo")
        );
        assert_eq!(
            json_name(r#"{ "name" : "a\"bA" }"#).as_deref(),
            Some("a\"bA")
        );
        assert_eq!(json_name("plain").as_deref(), Some("plain"));
        assert_eq!(json_name(r#"{"name":""}"#), None);
        assert_eq!(json_name("{}"), None);
        assert_eq!(json_name(r#"{"name":"open"#), None);
    }

    #[test]
    fn defaults_follow_metadata_and_resolve_to_nodes() {
        let mut g = Graph::default();
        sink(&mut g, 60, "speakers");
        sink(&mut g, 62, "hdmi");
        assert!(g.resolve_sink(None).is_none(), "no default known yet");
        assert!(g.set_default(Some("default.audio.sink"), Some(r#"{"name":"hdmi"}"#)));
        assert!(!g.set_default(Some("default.audio.sink"), Some(r#"{"name":"hdmi"}"#)));
        assert_eq!(g.resolve_sink(None).map(|n| n.id), Some(62));
        assert_eq!(g.resolve_sink(Some("speakers")).map(|n| n.id), Some(60));
        assert!(g.resolve_sink(Some("gone")).is_none());
        // A default naming a node that does not exist resolves to nothing,
        // never to another device.
        g.set_default(Some("default.audio.sink"), Some(r#"{"name":"unplugged"}"#));
        assert!(g.resolve_sink(None).is_none());
        assert!(g.set_default(Some("default.audio.sink"), None));
        assert_eq!(g.default_sink_name(), None);
    }

    #[test]
    fn streams_into_a_sink_follow_links_and_removals() {
        let mut g = Graph::default();
        sink(&mut g, 60, "speakers");
        sink(&mut g, 62, "hdmi");
        stream(&mut g, 10, "a", 1);
        stream(&mut g, 11, "b", 1);
        stream(&mut g, 12, "c", 1);
        // Two links per stream (left and right).
        link(&mut g, 100, 10, 60);
        link(&mut g, 101, 10, 60);
        link(&mut g, 102, 11, 62);
        let ids = |g: &Graph, sink| {
            g.streams_into(sink)
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&g, 60), vec![10]);
        assert_eq!(ids(&g, 62), vec![11]);
        assert_eq!(
            g.unlinked_streams()
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            vec![12]
        );
        assert!(g.remove(10));
        assert!(ids(&g, 60).is_empty());
        // Removing a node drops the links that touched it.
        assert!(g.remove(62));
        assert!(ids(&g, 62).is_empty());
        assert!(!g.remove(102), "a link is not a node");
    }

    #[test]
    fn identity_prefers_the_application_pid_over_the_socket_pid() {
        let mut g = Graph::default();
        g.add_client(
            5,
            props(&[
                ("application.name", "Discord"),
                ("application.process.binary", "/opt/discord/Discord"),
                ("application.process.id", "126575"),
                ("pipewire.sec.pid", "30524"),
                ("client.api", "pipewire-pulse"),
            ]),
        );
        g.add_client(
            6,
            props(&[
                ("application.name", "Spotify"),
                ("pipewire.sec.pid", "310913"),
                ("application.icon-name", "spotify-client"),
            ]),
        );
        g.add_client(
            7,
            props(&[
                ("application.name", "Proxy"),
                ("pipewire.sec.pid", "30524"),
                ("client.api", "pipewire-pulse"),
            ]),
        );
        stream(&mut g, 1, "WEBRTC VoiceEngine", 5);
        stream(&mut g, 2, "spotify", 6);
        stream(&mut g, 3, "anon", 7);
        let id = |n| g.identity(g.node(n).unwrap());
        let discord = id(1);
        assert_eq!(discord.pid, Some(126_575));
        assert_eq!(discord.binary.as_deref(), Some("Discord"));
        assert_eq!(discord.name, "Discord");
        let spotify = id(2);
        assert_eq!(spotify.pid, Some(310_913), "native client: socket pid");
        assert_eq!(spotify.icon.as_deref(), Some("spotify-client"));
        let proxied = id(3);
        assert_eq!(proxied.pid, None, "the pulse server is not the program");
    }

    #[test]
    fn node_helpers_read_properties() {
        let mut g = Graph::default();
        g.add_node(
            9,
            props(&[
                ("media.class", "Audio/Source"),
                ("node.name", "mic"),
                ("node.description", "Microphone"),
                ("audio.channels", "1"),
            ]),
        );
        let node = g.node(9).unwrap();
        assert!(node.is_source() && !node.is_sink());
        assert_eq!(node.description(), "Microphone");
        assert_eq!(node.channels(), Some(1));
        assert_eq!(node.serial, 9, "falls back to the id");
        assert_eq!(g.resolve_source(Some("mic")).map(|n| n.id), Some(9));
        assert!(g.resolve_source(None).is_none());
    }
}
