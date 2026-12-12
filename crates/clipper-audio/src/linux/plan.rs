//! Decides, from the current graph, which PipeWire nodes a track captures.
//!
//! Pure and re-run on every graph change: the engine then starts the
//! captures that are new and stops the ones that are no longer wanted.
//!
//! What can be captured on PipeWire:
//!
//! * the **monitor of a sink** (everything played to that device),
//! * a **source** (a microphone),
//! * the **output stream of one application** (before it reaches any sink).
//!
//! A capture of a stream is a copy: the application keeps playing to its sink,
//! so the sink monitor still contains it. PipeWire has no "everything except
//! this stream" capture, so a desktop track that must not contain an
//! application is *composed* from the streams of all the other applications
//! (see [`remainder`]) and the monitor is used only while nothing excluded
//! plays to the device.

use std::rc::Rc;

use super::graph::{Graph, Node};
use super::procs::Owner;
use crate::desktop::MAX_PARTS;
use crate::types::{MicrophoneChoice, ProcessTarget};

/// What one PipeWire capture stream is attached to. Serials never repeat
/// within a daemon, so a node that went away and a new node never alias.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SourceKey {
    /// The monitor of a sink.
    Monitor(u64),
    /// A source device.
    Device(u64),
    /// The output stream of an application.
    Stream(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Want {
    pub key: SourceKey,
    /// Value for `target.object`.
    pub target: u64,
    /// Device description or application name, for events.
    pub label: String,
}

/// Whether a track has something to capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Availability {
    /// Captures `wants` (possibly none: a composed desktop nobody plays
    /// through is merely quiet).
    Capturing,
    /// Nothing can be captured. `device`: the cause is an audio device that
    /// is not there, not an application that is not running.
    Lost { reason: String, device: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub wants: Vec<Want>,
    pub availability: Availability,
    /// Applications with more streams than [`MAX_PARTS`]; the surplus is not
    /// captured.
    pub capped: Vec<String>,
    /// The device captured (monitor or source), for `DeviceChanged`.
    pub device: Option<String>,
}

impl Plan {
    fn lost(reason: impl Into<String>, device: bool) -> Self {
        Self {
            wants: Vec::new(),
            availability: Availability::Lost {
                reason: reason.into(),
                device,
            },
            capped: Vec::new(),
            device: None,
        }
    }

    fn capturing(wants: Vec<Want>) -> Self {
        Self {
            wants,
            availability: Availability::Capturing,
            capped: Vec::new(),
            device: None,
        }
    }
}

fn monitor_of(sink: &Node) -> Want {
    Want {
        key: SourceKey::Monitor(sink.serial),
        target: sink.serial,
        label: sink.description(),
    }
}

fn stream_of(node: &Node, graph: &Graph) -> Want {
    Want {
        key: SourceKey::Stream(node.serial),
        target: node.serial,
        label: graph.identity(node).name,
    }
}

fn missing_output(device: Option<&str>) -> Plan {
    match device {
        Some(id) => Plan::lost(format!("Audio output {id} is not available"), true),
        None => Plan::lost("There is no default audio output", true),
    }
}

/// The monitor of a sink: desktop audio of that device (`None`: the default,
/// which is followed when it changes).
pub(crate) fn monitor(graph: &Graph, device: Option<&str>) -> Plan {
    let Some(sink) = graph.resolve_sink(device) else {
        return missing_output(device);
    };
    let want = monitor_of(sink);
    Plan {
        device: Some(want.label.clone()),
        ..Plan::capturing(vec![want])
    }
}

/// A microphone.
pub(crate) fn microphone(graph: &Graph, choice: &MicrophoneChoice) -> Plan {
    let wanted = match choice {
        MicrophoneChoice::Default => None,
        MicrophoneChoice::Device(id) => Some(id.as_str()),
    };
    let Some(source) = graph.resolve_source(wanted) else {
        return Plan::lost(
            match wanted {
                Some(id) => format!("Audio input {id} is not available"),
                None => "There is no default audio input".to_owned(),
            },
            true,
        );
    };
    let want = Want {
        key: SourceKey::Device(source.serial),
        target: source.serial,
        label: source.description(),
    };
    Plan {
        device: Some(want.label.clone()),
        ..Plan::capturing(vec![want])
    }
}

/// Keeps at most [`MAX_PARTS`] wants; the application names of the rest are
/// reported.
fn cap(mut wants: Vec<Want>, name: impl Fn(&Want) -> String) -> (Vec<Want>, Vec<String>) {
    let mut capped = Vec::new();
    if wants.len() > MAX_PARTS {
        for dropped in wants.split_off(MAX_PARTS) {
            let name = name(&dropped);
            if !capped.contains(&name) {
                capped.push(name);
            }
        }
    }
    (wants, capped)
}

/// Every output stream of the process tree of `target`, wherever it plays.
pub(crate) fn application(
    graph: &Graph,
    owner_of: &mut dyn FnMut(&Node) -> Rc<Owner>,
    target: &ProcessTarget,
    label: &str,
) -> Plan {
    let wants: Vec<Want> = graph
        .output_streams()
        .filter(|node| owner_of(node).matches(target))
        .map(|node| stream_of(node, graph))
        .collect();
    if wants.is_empty() {
        return Plan::lost(
            format!("{label} is not running or is not playing audio"),
            false,
        );
    }
    let (wants, capped) = cap(wants, |_| label.to_owned());
    Plan {
        capped,
        ..Plan::capturing(wants)
    }
}

/// Desktop audio of a device without the applications in `excluded`.
///
/// * While no stream of an excluded application plays to the device (or is
///   about to: a stream that is not linked yet counts), this is the monitor:
///   the device's complete mix, which then contains nothing excluded.
/// * Otherwise it is composed of the output streams linked to the device that
///   do not belong to an excluded tree. The monitor is dropped first, so a
///   switch leaves a gap of a few milliseconds and never records anything
///   twice.
///
/// Audio that does not reach the device through an application stream (a
/// filter chain or virtual sink between an application and the device) is
/// attributed to the stream that feeds the device, not to the application.
pub(crate) fn remainder(
    graph: &Graph,
    owner_of: &mut dyn FnMut(&Node) -> Rc<Owner>,
    excluded: &[ProcessTarget],
    device: Option<&str>,
) -> Plan {
    let Some(sink) = graph.resolve_sink(device) else {
        return missing_output(device);
    };
    let label = sink.description();
    let mut into = graph.streams_into(sink.id);
    let excluded_present = into
        .iter()
        .chain(graph.unlinked_streams().iter())
        .any(|node| owner_of(node).matches_any(excluded));
    if !excluded_present {
        return Plan {
            device: Some(label),
            ..Plan::capturing(vec![monitor_of(sink)])
        };
    }
    into.retain(|node| !owner_of(node).matches_any(excluded));
    let wants: Vec<Want> = into.iter().map(|node| stream_of(node, graph)).collect();
    let (wants, capped) = cap(wants, |want| want.label.clone());
    Plan {
        capped,
        device: Some(label),
        ..Plan::capturing(wants)
    }
}

#[cfg(test)]
mod tests {
    use super::super::graph::tests::{link, props, sink, stream};
    use super::*;
    use std::collections::HashMap;

    /// Owners by node id; a node without an entry belongs to nobody.
    fn owners(map: &[(u32, &[&str])]) -> impl FnMut(&Node) -> Rc<Owner> {
        let map: HashMap<u32, Vec<String>> = map
            .iter()
            .map(|(id, names)| (*id, names.iter().map(|n| (*n).to_owned()).collect()))
            .collect();
        move |node| {
            Rc::new(Owner {
                pids: Vec::new(),
                names: map.get(&node.id).cloned().unwrap_or_default(),
            })
        }
    }

    fn exe(name: &str) -> ProcessTarget {
        ProcessTarget::Executable(name.to_owned())
    }

    fn world() -> Graph {
        let mut g = Graph::default();
        sink(&mut g, 60, "speakers");
        sink(&mut g, 62, "hdmi");
        g.set_default(Some("default.audio.sink"), Some(r#"{"name":"speakers"}"#));
        stream(&mut g, 10, "music", 1);
        stream(&mut g, 11, "game", 2);
        stream(&mut g, 12, "game-other-sink", 2);
        link(&mut g, 100, 10, 60);
        link(&mut g, 101, 11, 60);
        link(&mut g, 102, 12, 62);
        g
    }

    fn keys(plan: &Plan) -> Vec<SourceKey> {
        plan.wants.iter().map(|w| w.key).collect()
    }

    #[test]
    fn desktop_captures_the_monitor_of_the_default_or_the_chosen_sink() {
        let g = world();
        assert_eq!(keys(&monitor(&g, None)), vec![SourceKey::Monitor(1060)]);
        assert_eq!(
            keys(&monitor(&g, Some("hdmi"))),
            vec![SourceKey::Monitor(1062)]
        );
        let missing = monitor(&g, Some("gone"));
        assert!(missing.wants.is_empty());
        assert!(matches!(
            missing.availability,
            Availability::Lost { device: true, .. }
        ));
        let mut none = Graph::default();
        sink(&mut none, 1, "x");
        assert!(matches!(
            monitor(&none, None).availability,
            Availability::Lost { device: true, .. }
        ));
    }

    #[test]
    fn microphones_resolve_by_name_or_default() {
        let mut g = Graph::default();
        g.add_node(
            5,
            props(&[
                ("media.class", "Audio/Source"),
                ("node.name", "mic"),
                ("object.serial", "55"),
            ]),
        );
        g.set_default(Some("default.audio.source"), Some(r#"{"name":"mic"}"#));
        assert_eq!(
            keys(&microphone(&g, &MicrophoneChoice::Default)),
            vec![SourceKey::Device(55)]
        );
        assert_eq!(
            keys(&microphone(&g, &MicrophoneChoice::Device("mic".into()))),
            vec![SourceKey::Device(55)]
        );
        assert!(matches!(
            microphone(&g, &MicrophoneChoice::Device("other".into())).availability,
            Availability::Lost { device: true, .. }
        ));
    }

    #[test]
    fn an_application_is_every_stream_of_its_tree_wherever_it_plays() {
        let g = world();
        let mut owner = owners(&[(11, &["game"]), (12, &["game"]), (10, &["music"])]);
        let plan = application(&g, &mut owner, &exe("Game"), "Game");
        assert_eq!(
            keys(&plan),
            vec![SourceKey::Stream(1011), SourceKey::Stream(1012)]
        );
        assert_eq!(plan.availability, Availability::Capturing);
        let none = application(&g, &mut owner, &exe("nothing"), "nothing");
        assert!(none.wants.is_empty());
        assert!(matches!(
            none.availability,
            Availability::Lost { device: false, .. }
        ));
    }

    #[test]
    fn an_application_with_too_many_streams_reports_the_surplus() {
        let mut g = Graph::default();
        sink(&mut g, 1, "s");
        let mut names = Vec::new();
        for id in 100..100 + MAX_PARTS as u32 + 3 {
            stream(&mut g, id, "tab", 1);
            names.push((id, ["browser"]));
        }
        let table: Vec<(u32, &[&str])> = names.iter().map(|(i, n)| (*i, &n[..])).collect();
        let mut owner = owners(&table);
        let plan = application(&g, &mut owner, &exe("browser"), "Browser");
        assert_eq!(plan.wants.len(), MAX_PARTS);
        assert_eq!(plan.capped, vec!["Browser".to_owned()]);
    }

    #[test]
    fn the_remainder_is_the_monitor_while_nothing_excluded_plays() {
        let g = world();
        let mut owner = owners(&[(10, &["music"]), (11, &["game"])]);
        // `game` plays to speakers: composed. `hdmi` has no game stream
        // linked (its stream plays elsewhere): the monitor is exact.
        let hdmi = remainder(&g, &mut owner, &[exe("game")], Some("hdmi"));
        assert_eq!(keys(&hdmi), vec![SourceKey::Monitor(1062)]);
        let mut owner = owners(&[(10, &["music"])]);
        let idle = remainder(&g, &mut owner, &[exe("game")], None);
        assert_eq!(keys(&idle), vec![SourceKey::Monitor(1060)]);
    }

    #[test]
    fn the_remainder_is_composed_without_the_excluded_streams() {
        let g = world();
        let mut owner = owners(&[(10, &["music"]), (11, &["game"]), (12, &["game"])]);
        let plan = remainder(&g, &mut owner, &[exe("GAME")], None);
        // Only the music stream: the game and the stream that plays to the
        // other device are not part of the default device's desktop.
        assert_eq!(keys(&plan), vec![SourceKey::Stream(1010)]);
        assert_eq!(plan.availability, Availability::Capturing);
        let both = remainder(&g, &mut owner, &[exe("game"), exe("music")], None);
        assert!(both.wants.is_empty(), "everything excluded: quiet");
        assert_eq!(both.availability, Availability::Capturing);
    }

    #[test]
    fn a_stream_that_is_not_linked_yet_switches_to_composition_early() {
        let mut g = world();
        stream(&mut g, 20, "new game", 3);
        let mut owner = owners(&[(10, &["music"]), (20, &["game"])]);
        let plan = remainder(&g, &mut owner, &[exe("game")], None);
        // The game is about to be linked: the monitor is already dropped.
        assert_eq!(
            keys(&plan),
            vec![SourceKey::Stream(1010), SourceKey::Stream(1011)]
        );
        let mut owner = owners(&[(10, &["music"]), (20, &["game"]), (11, &["other"])]);
        let plan = remainder(&g, &mut owner, &[exe("game")], None);
        assert_eq!(
            keys(&plan),
            vec![SourceKey::Stream(1010), SourceKey::Stream(1011)]
        );
    }

    #[test]
    fn a_remainder_on_a_missing_device_captures_nothing() {
        let g = world();
        let mut owner = owners(&[]);
        let plan = remainder(&g, &mut owner, &[exe("game")], Some("gone"));
        assert!(plan.wants.is_empty());
        assert!(matches!(
            plan.availability,
            Availability::Lost { device: true, .. }
        ));
    }

    #[test]
    fn an_application_track_and_the_remainder_never_share_a_stream() {
        let g = world();
        let table: &[(u32, &[&str])] = &[(10, &["music"]), (11, &["game"]), (12, &["game"])];
        let target = exe("game");
        let app = application(&g, &mut owners(table), &target, "game");
        let rest = remainder(&g, &mut owners(table), std::slice::from_ref(&target), None);
        for want in &app.wants {
            assert!(!rest.wants.iter().any(|w| w.key == want.key), "{want:?}");
        }
    }
}
