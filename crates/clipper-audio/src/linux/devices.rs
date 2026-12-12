//! Device enumeration and capability queries.

use super::feed::{FeedOptions, daemon_socket_present, snapshot};
use super::graph::Node;
use super::procs::{ProcFs, ProcView};
use crate::defaults::DefaultDevices;
use crate::types::{
    AudioCapabilities, AudioDevice, AudioError, DeviceFlow, ProcessTarget, SAMPLE_RATE,
};

fn device_of(node: &Node, flow: DeviceFlow, default: Option<&str>) -> AudioDevice {
    let rate = node
        .prop("audio.rate")
        .or_else(|| node.prop("clock.rate"))
        .and_then(|r| r.trim().parse().ok())
        .unwrap_or(SAMPLE_RATE);
    AudioDevice {
        id: node.name.clone(),
        name: node.description(),
        flow,
        is_default: default == Some(node.name.as_str()),
        channels: node.channels().unwrap_or(2),
        sample_rate: rate,
    }
}

/// Output devices (sinks) or input devices (sources) of the audio server.
/// The id is the node name, which is stable across restarts. Blocking (a few
/// milliseconds over a short connection); call off the UI thread.
pub fn list_devices(flow: DeviceFlow) -> Result<Vec<AudioDevice>, AudioError> {
    let graph = snapshot(FeedOptions::default())?;
    let devices = match flow {
        DeviceFlow::Render => {
            let default = graph.default_sink_name();
            graph.sinks().map(|n| device_of(n, flow, default)).collect()
        }
        DeviceFlow::Capture => {
            let default = graph.default_source_name();
            graph
                .sources()
                .map(|n| device_of(n, flow, default))
                .collect()
        }
    };
    Ok(devices)
}

/// The default output and input device ids, in one query. A failed query
/// reads as "no default".
pub fn query_default_devices() -> DefaultDevices {
    match snapshot(FeedOptions::default()) {
        Ok(graph) => DefaultDevices {
            render: graph.default_sink_name().map(str::to_owned),
            capture: graph.default_source_name().map(str::to_owned),
        },
        Err(_) => DefaultDevices::default(),
    }
}

/// Per-application capture works whenever a PipeWire daemon is there (the
/// field keeps its Windows name). Cheap: only looks for the daemon's socket.
pub fn capabilities() -> AudioCapabilities {
    AudioCapabilities {
        process_loopback: process_loopback_supported(),
    }
}

pub fn process_loopback_supported() -> bool {
    daemon_socket_present()
}

/// The pid of `target` if it runs: the pid itself, or the root process of the
/// executable (the instance with no other instance above it).
pub fn find_process(target: &ProcessTarget) -> Option<u32> {
    match target {
        ProcessTarget::Pid(pid) => std::path::Path::new(&format!("/proc/{pid}"))
            .exists()
            .then_some(*pid),
        ProcessTarget::Executable(name) => {
            let wanted = name.to_lowercase();
            let mut matching = Vec::new();
            for entry in std::fs::read_dir("/proc").ok()?.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse::<u32>().ok())
                else {
                    continue;
                };
                if ProcFs.names(pid).iter().any(|n| n.to_lowercase() == wanted) {
                    matching.push(pid);
                }
            }
            let roots: Vec<u32> = matching
                .iter()
                .copied()
                .filter(|pid| {
                    ProcFs
                        .parent(*pid)
                        .is_none_or(|parent| !matching.contains(&parent))
                })
                .collect();
            roots.into_iter().min()
        }
    }
}
