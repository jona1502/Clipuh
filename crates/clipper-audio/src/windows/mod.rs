//! WASAPI backends (shared mode, event-driven) for Windows 10/11.
#![allow(unsafe_code)]

mod apps;
mod default_watcher;
mod devices;
mod endpoint;
mod engine;
mod process;
mod sessions;
mod stream;

pub use apps::{AudioApplication, executable_of_window, list_audio_applications};
pub use default_watcher::{DefaultDeviceWatcher, query_default_devices};
pub use devices::list_devices;
pub use engine::{AudioCapture, CaptureSummary, Finished, qpc_now_ticks};
pub use process::{capabilities, find_process, process_loopback_supported};
