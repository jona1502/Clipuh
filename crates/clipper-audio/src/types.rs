//! Platform-independent audio API types.

/// Internal sample rate of every track. Backends request it from the OS
/// (WASAPI converts in shared mode), so no resampling happens in Rust.
pub const SAMPLE_RATE: u32 = 48_000;

/// 100 ns ticks per second: the QPC-based timebase shared with video capture
/// (WGC `SystemRelativeTime`) and WASAPI `GetBuffer` QPC positions.
pub const TICKS_PER_SECOND: i64 = 10_000_000;

/// A process to capture, identified so it can be found again after a restart.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProcessTarget {
    /// Exact process id. Lost for good when the process exits.
    Pid(u32),
    /// Executable file name, case-insensitive (e.g. `"Discord.exe"`). The
    /// root of the process tree is used and re-resolved after restarts.
    Executable(String),
}

impl ProcessTarget {
    /// Whether both targets certainly name the same process. Executable names
    /// compare ASCII case-insensitively, pids exactly. A `Pid` and an
    /// `Executable` are never equal here: the platform-independent planner
    /// cannot resolve an exe name to a pid, so the same process selected both
    /// ways is not detected.
    pub fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Pid(a), Self::Pid(b)) => a == b,
            (Self::Executable(a), Self::Executable(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum MicrophoneChoice {
    /// Follows the Windows default communications/console capture device.
    #[default]
    Default,
    /// A specific endpoint id from [`AudioDevice::id`].
    Device(String),
}

/// One user-selected source; `id` is the mixer source id from settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRequest {
    pub id: u32,
    pub kind: SourceRequestKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceRequestKind {
    /// Application / game process tree (process loopback INCLUDE).
    Process(ProcessTarget),
    /// Render endpoint loopback; `None` = default device.
    Desktop {
        device: Option<String>,
    },
    Microphone(MicrophoneChoice),
}

/// What the user wants to record, in order. Routed so tracks never overlap
/// (see [`crate::routing`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioSelection {
    pub sources: Vec<SourceRequest>,
}

/// What the running Windows version supports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioCapabilities {
    /// WASAPI process loopback (`ActivateAudioInterfaceAsync` with
    /// `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`), Windows 10 build
    /// 20348+ / Windows 11.
    pub process_loopback: bool,
}

/// Exact content of a track. Labels are honest: a full desktop mix is never
/// presented as a cleaned remainder.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TrackContent {
    /// Executable name, or `"pid N"`.
    Application(String),
    /// Everything the render device plays (only planned when no process is
    /// captured separately).
    DesktopFull,
    /// Desktop playback without the process tree of this executable.
    DesktopExcluding(String),
    /// Desktop playback without these (two or more) applications, composed
    /// from per-process streams (see [`crate::desktop`]).
    DesktopExcludingMany(Vec<String>),
    Microphone,
}

impl TrackContent {
    pub fn label(&self) -> String {
        match self {
            Self::Application(name) => name.clone(),
            Self::DesktopFull => "Desktop (full mix)".to_owned(),
            Self::DesktopExcluding(name) => format!("Desktop (without {name})"),
            Self::DesktopExcludingMany(names) => format!("Desktop (without {})", names.join(", ")),
            Self::Microphone => "Microphone".to_owned(),
        }
    }
}

/// A running output track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackInfo {
    pub index: usize,
    /// Mixer source id this track was planned for.
    pub source: u32,
    pub content: TrackContent,
    /// 2 for playback sources; device-dependent (1 or 2) for microphones.
    pub channels: u16,
    pub sample_rate: u32,
}

/// Per-packet flags reported by the backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameFlags {
    /// The OS marked the packet as silence; samples are zero.
    pub silent: bool,
    /// The OS reported a glitch/gap before this packet.
    pub discontinuity: bool,
}

/// One captured packet, borrowed from the engine (no allocation).
#[derive(Clone, Copy, Debug)]
pub struct AudioFrameRef<'a> {
    pub track: usize,
    /// Capture stream of the track that delivered the packet. A track has a
    /// single stream (`0`) except a composed desktop remainder, which has
    /// one per captured process; keys are never reused within a capture.
    pub input: u64,
    /// QPC time of the first sample, 100 ns ticks.
    pub timestamp: i64,
    pub channels: u16,
    /// Interleaved f32 samples, `frames * channels` long.
    pub samples: &'a [f32],
    pub flags: FrameFlags,
}

impl AudioFrameRef<'_> {
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels.max(1))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioLevels {
    /// Linear peak of the last packet, 0.0..=1.0 (can exceed 1.0 for float).
    pub peak: f32,
    /// Linear RMS of the last packet.
    pub rms: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeviceFlow {
    Render,
    Capture,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    /// Stable endpoint id string.
    pub id: String,
    pub name: String,
    pub flow: DeviceFlow,
    pub is_default: bool,
    /// Native channel count of the shared-mode mix format.
    pub channels: u16,
    /// Native sample rate of the shared-mode mix format.
    pub sample_rate: u32,
}

/// Asynchronous notifications from capture threads (bounded channel; if the
/// consumer does not drain it, further events are dropped, never blocking).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioEvent {
    /// The track's stream is running (also after a restore).
    TrackStarted { track: usize },
    /// The source vanished (process exited, device removed). The thread keeps
    /// trying to reopen it.
    SourceLost { track: usize, reason: String },
    /// The default device changed and the track switched to it.
    DeviceChanged { track: usize, device: String },
    /// The ring was full; `frames` were discarded (consumer too slow).
    Overflow { track: usize, frames: u64 },
    /// The track could not be opened after its startup retries. Reported once;
    /// the thread keeps retrying every 2 s and `TrackStarted` follows on
    /// success. Only `AudioError::Unsupported` is final (the thread exits).
    Failed { track: usize, message: String },
}

/// Final counters per track after `stop`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureSummary {
    pub frames: Vec<u64>,
    pub dropped_frames: Vec<u64>,
}

/// Capture that ended after a removal or a part change; the consumer
/// releases the matching mixer state (see [`AudioCapture::take_finished`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finished {
    /// One stream of `track` stopped and every packet of it was read.
    Input { track: usize, input: u64 },
    /// A removed track stopped and every packet of it was read.
    Track(usize),
}

/// An application with an audio session on an active render endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioApplication {
    /// Executable file name (`game.exe`, or `game` where there is no extension).
    pub executable: String,
    /// Session display name, or the executable without `.exe`.
    pub name: String,
    pub playing: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AudioError {
    /// Requested feature needs a newer Windows version.
    Unsupported(String),
    /// Device or process not found / not capturable right now.
    SourceUnavailable(String),
    /// The routing plan contains no track.
    NothingToCapture,
    /// OS API failure with context.
    Os(String),
}

impl std::fmt::Display for AudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "not supported on this system: {what}"),
            Self::SourceUnavailable(what) => write!(f, "audio source unavailable: {what}"),
            Self::NothingToCapture => f.write_str("no audio source selected"),
            Self::Os(message) => write!(f, "audio error: {message}"),
        }
    }
}

impl std::error::Error for AudioError {}

/// Engine tuning. Defaults keep RAM small: 500 ms of stereo f32 per track is
/// 192 KB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioConfig {
    /// Ring capacity per track in milliseconds.
    pub ring_ms: u32,
    /// Capacity of the [`AudioEvent`] channel.
    pub event_capacity: usize,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            ring_ms: 500,
            event_capacity: 64,
        }
    }
}
