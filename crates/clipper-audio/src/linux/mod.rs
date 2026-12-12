//! Linux audio capture (PipeWire). Mirrors the public API of the `windows`
//! module that the recorder and the UI use: [`AudioCapture`],
//! [`DefaultDeviceWatcher`], [`list_devices`], [`list_audio_applications`],
//! [`capabilities`] and friends.
// TODO(linux): implement on PipeWire (`pipewire-rs`). Timestamps must stay on
// one monotonic clock in 100 ns units ([`qpc_now_ticks`]); packets carry that
// clock so every track joins the shared timeline.

use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Instant;

use crate::defaults::{DefaultDevices, DefaultsFeed, DefaultsUpdate};
use crate::live::TrackBackend;
use crate::routing::{PlannedTrack, RoutingPlan, RoutingWarning};
pub use crate::types::{AudioApplication, CaptureSummary, Finished};
use crate::types::{
    AudioCapabilities, AudioConfig, AudioDevice, AudioError, AudioEvent, AudioFrameRef,
    AudioLevels, AudioSelection, DeviceFlow, ProcessTarget, TICKS_PER_SECOND, TrackInfo,
};

const NOT_YET: &str = "audio capture is not yet supported on Linux";

fn not_yet() -> AudioError {
    AudioError::Unsupported(NOT_YET.to_owned())
}

/// Monotonic time in 100 ns units: the clock of every packet timestamp.
pub fn qpc_now_ticks() -> i64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = *START.get_or_init(Instant::now);
    (start.elapsed().as_nanos() / (1_000_000_000 / TICKS_PER_SECOND as u128)) as i64
}

/// Capture is not available yet: only the process-independent parts exist.
pub fn capabilities() -> AudioCapabilities {
    AudioCapabilities {
        process_loopback: false,
    }
}

/// Whether per-application capture works.
pub fn process_loopback_supported() -> bool {
    capabilities().process_loopback
}

/// Process id of `target` if it runs.
pub fn find_process(_target: &ProcessTarget) -> Option<u32> {
    None
}

/// Active render or capture devices.
pub fn list_devices(_flow: DeviceFlow) -> Result<Vec<AudioDevice>, AudioError> {
    Err(not_yet())
}

/// Applications currently playing audio, one per executable, sorted by name.
/// Blocking; call off the UI thread.
pub fn list_audio_applications() -> Result<Vec<AudioApplication>, AudioError> {
    Err(not_yet())
}

/// Executable file name of the process owning the top-level window `hwnd`.
pub fn executable_of_window(_hwnd: u64) -> Option<String> {
    None
}

/// One query of both default devices.
pub fn query_default_devices() -> DefaultDevices {
    DefaultDevices::default()
}

/// Watches the default devices and publishes the latest value.
pub struct DefaultDeviceWatcher;

impl DefaultDeviceWatcher {
    /// Starts watching; `wake` gets a `try_send(())` whenever a new value was
    /// published.
    pub fn start(_wake: SyncSender<()>) -> Result<Self, AudioError> {
        Err(not_yet())
    }

    /// The latest published value when its generation is greater than `after`.
    pub fn latest(&self, _after: u64) -> Option<DefaultsUpdate> {
        None
    }
}

impl DefaultsFeed for DefaultDeviceWatcher {
    fn poll(&self, after: u64) -> Option<DefaultsUpdate> {
        self.latest(after)
    }
}

/// Running audio capture. Packets come out of [`Self::read_frames`], events
/// out of [`Self::events`]; nothing blocks.
pub struct AudioCapture {
    warnings: Vec<(u32, RoutingWarning)>,
    events: Receiver<AudioEvent>,
    started_at: i64,
}

impl AudioCapture {
    /// Plans routing for `selection` and starts it (no consumer wake-up).
    pub fn start(_selection: &AudioSelection, _config: AudioConfig) -> Result<Self, AudioError> {
        Err(not_yet())
    }

    /// Starts exactly `plan`, waking the consumer only when packets/events
    /// arrive. The callback must never block or allocate. A plan without
    /// tracks is refused (`NothingToCapture`).
    pub fn start_plan(
        plan: &RoutingPlan,
        _config: AudioConfig,
        _wake: Option<SyncSender<()>>,
    ) -> Result<Self, AudioError> {
        if plan.tracks.is_empty() {
            return Err(AudioError::NothingToCapture);
        }
        Err(not_yet())
    }

    /// A capture without any track, for an instant replay that has no
    /// capturable source yet.
    pub fn start_empty(config: AudioConfig, _wake: Option<SyncSender<()>>) -> Self {
        let (_events_tx, events) = sync_channel(config.event_capacity.max(1));
        Self {
            warnings: Vec::new(),
            events,
            started_at: qpc_now_ticks(),
        }
    }

    /// Starts one more track while capture runs and returns its index (new,
    /// never reused).
    pub fn add_track(&mut self, _planned: &PlannedTrack) -> Result<usize, AudioError> {
        Err(not_yet())
    }

    /// Stops track `index` without waiting for its thread. Returns whether a
    /// track was removed.
    pub fn remove_track(&mut self, _index: usize) -> bool {
        false
    }

    /// Active tracks, ascending index.
    pub fn tracks(&self) -> &[TrackInfo] {
        &[]
    }

    pub fn warnings(&self) -> &[(u32, RoutingWarning)] {
        &self.warnings
    }

    /// Applications a composed desktop track cannot contain without
    /// duplicating a separated application.
    pub fn unseparable(&self, _track: usize) -> Vec<String> {
        Vec::new()
    }

    /// Applications of an application track whose surplus instances are not
    /// recorded.
    pub fn capped(&self, _track: usize) -> Vec<String> {
        Vec::new()
    }

    /// Streams currently feeding `track`.
    pub fn input_count(&self, _track: usize) -> usize {
        0
    }

    /// Capture that ended since the previous call.
    pub fn take_finished(&mut self) -> Vec<Finished> {
        Vec::new()
    }

    /// Drains all available packets of all tracks, non-blocking. Returns the
    /// number of packets delivered.
    pub fn read_frames(&mut self, _f: impl FnMut(AudioFrameRef<'_>)) -> usize {
        0
    }

    /// Latest peak/RMS of `track` (lock-free).
    pub fn levels(&self, _track: usize) -> AudioLevels {
        AudioLevels::default()
    }

    /// Highest peak of `track` since the previous call; 0 when no audio
    /// arrived meanwhile.
    pub fn take_peak(&self, _track: usize) -> f32 {
        0.0
    }

    pub fn events(&self) -> &Receiver<AudioEvent> {
        &self.events
    }

    /// Stops producers, then drains their remaining packets.
    pub fn stop_and_drain(&mut self, _f: impl FnMut(AudioFrameRef<'_>)) -> CaptureSummary {
        CaptureSummary::default()
    }

    /// Latched even if the bounded event channel drops the failure notification.
    pub fn had_source_failure(&self) -> bool {
        false
    }

    /// Whether `track` ever lost its source or failed.
    pub fn track_failed(&self, _track: usize) -> bool {
        false
    }

    /// Monotonic counter of frames dropped because a ring was full.
    pub fn dropped_frames(&self) -> u64 {
        0
    }

    /// Stops all threads and returns counters. Unread packets are discarded.
    pub fn stop(self) -> CaptureSummary {
        CaptureSummary::default()
    }

    /// Clock time (100 ns, [`qpc_now_ticks`]) taken just before the tracks
    /// started: the timeline origin.
    pub fn started_at(&self) -> i64 {
        self.started_at
    }
}

impl TrackBackend for AudioCapture {
    fn add_track(&mut self, planned: &PlannedTrack) -> Result<usize, AudioError> {
        AudioCapture::add_track(self, planned)
    }

    fn remove_track(&mut self, index: usize) -> bool {
        AudioCapture::remove_track(self, index)
    }
}
