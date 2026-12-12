//! PipeWire audio capture engine (Linux).
//!
//! Same API as the Windows engine (`crate::windows`): [`AudioCapture`] runs a
//! routing plan on one PipeWire thread and feeds one lock-free ring per
//! capture stream, [`list_devices`], [`list_audio_applications`],
//! [`DefaultDeviceWatcher`] and friends enumerate and follow the system.
//!
//! # What the sources are
//!
//! * **Desktop**: the monitor of a sink (the default output, followed when it
//!   changes, or a chosen one). Everything played to that device.
//! * **Microphone**: an `Audio/Source` node (default followed, or chosen).
//! * **Application**: the output stream(s) of a program, wherever they play.
//!
//! # Per-application routing (what PipeWire can and cannot do)
//!
//! Capturing a stream is a *copy*: the program keeps playing to its sink, so
//! the sink's monitor still contains it. PipeWire has no "everything except
//! this stream" capture, and moving programs onto a private sink would change
//! the user's routing. The guarantee that tracks never overlap is therefore
//! kept by composition, like Windows does when it cannot exclude:
//!
//! * An application track is every output stream whose owning process is the
//!   target or has it as an ancestor (the process-tree semantics of
//!   `INCLUDE_TARGET_PROCESS_TREE`). A bare pid and an executable name
//!   (`application.process.binary` or the `/proc` executable name, case
//!   insensitive) both match this way.
//! * "Desktop without applications" is the sink monitor while no stream of an
//!   excluded application plays to the device (it then contains nothing
//!   excluded). As soon as one does (or is about to: a stream that is not
//!   linked yet counts), the monitor is dropped and the track is composed of
//!   the output streams linked to the device that do *not* match the
//!   exclusions. The same predicate decides both sides, so a stream is in
//!   exactly one of them. Subtracting signals is never attempted.
//!
//! Consequences, all conservative towards "never record twice":
//!
//! * a gap of a few milliseconds when the monitor is replaced by the composed
//!   streams, and the very first milliseconds of an excluded stream can still
//!   be in the monitor before the switch;
//! * audio that reaches the device through a filter chain or virtual sink is
//!   attributed to the stream that feeds the device (the filter), not to the
//!   application in front of it: such an application is not separated;
//! * a composed desktop misses the first moments of very short streams
//!   (notification sounds) because a stream cannot be captured before it
//!   exists;
//! * per-stream capture is taken before the device's volume/mute, like a
//!   monitor.
//!
//! # Timestamps
//!
//! `AudioFrameRef::timestamp` and `AudioCapture::started_at` are
//! `CLOCK_MONOTONIC` in 100 ns ticks ([`monotonic_now_ticks`], also exported
//! as `qpc_now_ticks` for the recorder). A packet is stamped with the time its
//! first sample was captured: the graph cycle's time minus the packet's
//! duration, chained so that jitter never starts a new run (see
//! [`clock`]). Sources that go quiet deliver no packets (as with WASAPI
//! loopback); the gap shows in the next packet's timestamp.
//!
//! # Threads
//!
//! One PipeWire thread per capture (main loop, registry feed, stream
//! lifecycle, retries, reconnects after a daemon restart), plus PipeWire's own
//! real-time data thread, which runs the `process` callback of the streams.
//! Enumerations open a short-lived connection of their own.

mod apps;
mod capture;
mod clock;
mod devices;
mod engine;
mod feed;
mod graph;
mod levels;
mod plan;
mod procs;
mod rt;
mod watcher;

pub use apps::{AudioApplication, executable_of_window, list_audio_applications};
pub use clock::{monotonic_now_ticks, qpc_now_ticks};
pub use devices::{
    capabilities, find_process, list_devices, process_loopback_supported, query_default_devices,
};
pub use engine::{AudioCapture, CaptureSummary, Finished};
pub use procs::executable_of_pid;
pub use watcher::DefaultDeviceWatcher;
