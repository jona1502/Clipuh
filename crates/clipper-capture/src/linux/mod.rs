//! Linux screen capture: xdg-desktop-portal ScreenCast + PipeWire via
//! GStreamer.
//!
//! The counterpart of the Windows Graphics Capture backend, with the same
//! shape: [`CaptureSession::start`] with a signal handler, [`CaptureSession::
//! try_next_frame`] polled after [`CaptureSignal::FrameArrived`], per-frame
//! [`CapturedFrame::timestamp`] and [`CapturedFrame::content_size`],
//! [`CaptureSession::size`] following source resizes, and
//! [`CaptureSignal::SourceClosed`] when the stream ends.
//!
//! # Flow
//!
//! 1. The portal ScreenCast session is created (`ashpd`), with the cursor
//!    embedded in the frames and `persist_mode = ExplicitlyRevoked`. The
//!    first run shows the compositor's share dialog; the granted
//!    [`CaptureSession::restore_token`] must be stored by the caller and passed
//!    back in [`CaptureOptions::restore_token`] so later starts need no dialog.
//!    Portals may hand out a fresh token on every start: always store the
//!    newest one.
//! 2. The portal's PipeWire remote fd and node id feed
//!    `pipewiresrc fd=.. path=.. ! appsink`. DMA-BUF is requested first
//!    (`video/x-raw(memory:DMABuf)`), system memory (`BGRx`/`BGRA`) is the
//!    fallback. Frames are handed out as `gst::Sample`s, so a DMA-BUF frame
//!    can go straight into `appsrc ! vapostproc ! vah264enc` without a CPU
//!    copy.
//!
//! # Clock
//!
//! Frame timestamps are `CLOCK_MONOTONIC` in 100 ns ticks (see
//! [`clock`]), the unit of the Windows QPC timestamps, and the same clock as
//! `std::time::Instant`; [`monotonic_now_ticks`] is the matching "now".
//!
//! # Frame pacing
//!
//! Like WGC, PipeWire screen casts are change driven: a static screen delivers
//! no frames at all (the compositor sends one when something is damaged, at
//! most at the refresh rate). The recorder has to fill fixed-rate slots itself
//! by repeating the last frame; use [`CaptureSession::last_frame_ticks`] /
//! [`CaptureSession::frames_delivered`] to tell a stall from a closed source.
//!
//! Wayland only. The portal also works for X11 sessions on most desktops, but
//! that path is not tested.

mod clock;
mod portal;

use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clipper_core::recording::{CaptureSource, SourceKind};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

pub use clock::{TICKS_PER_SECOND, instant_from_ticks, monotonic_now_ticks};

/// How long [`CaptureSession::start`] waits for the stream to negotiate its
/// first caps before falling back to the size the portal reported.
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(3);
/// Frames kept in the appsink queue. Each one pins a PipeWire buffer of the
/// compositor, so this stays small.
const QUEUE_DEPTH: u32 = 3;
const DMABUF_FEATURE: &str = "memory:DMABuf";
/// DRM fourccs of the packed RGB formats screen casts deliver (`XRGB8888`,
/// `ARGB8888`, `XBGR8888`, `ABGR8888`).
const RGB_DRM_FOURCCS: [&str; 4] = ["XR24", "AR24", "XB24", "AB24"];

#[derive(Debug)]
pub enum CaptureError {
    /// No ScreenCast portal, or GStreamer / its PipeWire plugin is missing.
    Unsupported,
    /// The user dismissed the share dialog.
    Cancelled,
    /// The share was granted but no usable stream came with it.
    SourceUnavailable(String),
    /// The portal D-Bus conversation failed.
    Portal(String),
    /// GStreamer failed to build or start the pipeline.
    Pipeline(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("screen capture is not supported on this system"),
            Self::Cancelled => f.write_str("screen capture was cancelled"),
            Self::SourceUnavailable(name) => write!(f, "capture source unavailable: {name}"),
            Self::Portal(message) => write!(f, "screen capture portal failed: {message}"),
            Self::Pipeline(message) => write!(f, "capture pipeline failed: {message}"),
        }
    }
}

impl std::error::Error for CaptureError {}

impl From<gst::glib::Error> for CaptureError {
    fn from(error: gst::glib::Error) -> Self {
        Self::Pipeline(error.to_string())
    }
}

impl From<gst::glib::BoolError> for CaptureError {
    fn from(error: gst::glib::BoolError) -> Self {
        Self::Pipeline(error.to_string())
    }
}

// `CaptureSignal::SourceClosed` on Linux means the stream ended: the portal
// share was revoked, the compositor or PipeWire went away, or the pipeline
// failed. It is raised once; [`CaptureSession::close_reason`] has the details.
pub use crate::{CaptureSignal, SignalHandler};

/// The sources the portal can be asked for. The portal shows its own picker
/// and reveals no monitor or window list beforehand, so these are two generic
/// entries (`id` 0) that select monitor or window mode for
/// [`CaptureSession::start`]. Fails with [`CaptureError::Unsupported`] when
/// GStreamer's PipeWire plugin is missing.
pub fn list_sources() -> Result<Vec<CaptureSource>, CaptureError> {
    gst::init().map_err(|error| CaptureError::Pipeline(error.to_string()))?;
    if gst::ElementFactory::find("pipewiresrc").is_none() {
        return Err(CaptureError::Unsupported);
    }
    let entry = |kind, name: &str| CaptureSource {
        kind,
        id: 0,
        name: name.to_owned(),
        width: 0,
        height: 0,
    };
    Ok(vec![
        entry(SourceKind::Monitor, "Screen (choose in the system dialog)"),
        entry(SourceKind::Window, "Window (choose in the system dialog)"),
    ])
}

/// What the portal dialog offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureTarget {
    #[default]
    Monitor,
    Window,
}

#[derive(Clone, Debug)]
pub struct CaptureOptions {
    pub target: CaptureTarget,
    /// Token from a previous [`CaptureSession::restore_token`]. A valid token
    /// skips the dialog; an invalid one just shows it again.
    pub restore_token: Option<String>,
    /// `persist_mode = ExplicitlyRevoked`, so the portal issues a token.
    pub persist: bool,
    /// Draw the cursor into the frames (the Windows backend does).
    pub embed_cursor: bool,
    /// Upper bound the stream may deliver (`max-framerate`), honoured by the
    /// compositor when its refresh rate allows it; `None` lets the
    /// compositor deliver at its refresh rate. WGC's counterpart is
    /// `set_target_fps`, but PipeWire fixes it at negotiation time.
    pub max_fps: Option<u32>,
    /// Ask for DMA-BUF frames first. System memory remains the fallback.
    pub prefer_dmabuf: bool,
    /// `drm-format` entries (`"XR24:0x0200000020801b04"`, a bare fourcc
    /// means linear) the consumer can import. PipeWire only negotiates
    /// DMA-BUF when the caps name concrete modifiers, so `None` takes them
    /// from `vapostproc`'s sink (the encoder's first element), or plain
    /// linear when that element is missing.
    pub dmabuf_drm_formats: Option<Vec<String>>,
    /// Resend the last frame when nothing new arrived for this long
    /// (`pipewiresrc keepalive-time`). Off by default: the recorder fills
    /// static periods itself. Only effective for system-memory frames.
    pub keepalive: Option<Duration>,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            target: CaptureTarget::Monitor,
            restore_token: None,
            persist: true,
            embed_cursor: true,
            max_fps: None,
            prefer_dmabuf: true,
            dmabuf_drm_formats: None,
            keepalive: None,
        }
    }
}

/// State shared with the GStreamer streaming and bus threads.
struct Shared {
    signal: SignalHandler,
    /// Frames the appsink received, including superseded ones.
    delivered: AtomicU64,
    /// `CLOCK_MONOTONIC` ticks when the last frame reached the appsink.
    last_arrival: AtomicI64,
    closed: AtomicBool,
    reason: Mutex<Option<String>>,
}

impl Shared {
    /// Marks the source closed and raises `SourceClosed` once.
    fn close(&self, reason: String) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            *self.reason.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
            (self.signal)(CaptureSignal::SourceClosed);
        }
    }
}

/// An active capture of one portal-selected source. Dropping it stops the
/// pipeline and closes the portal session.
pub struct CaptureSession {
    // Field order is drop order: stop the pipeline first, then the portal.
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    shared: Arc<Shared>,
    _portal: portal::PortalSession,
    /// Monotonic time (ns) of running time 0: buffer PTS + this = timestamp.
    base_time_ns: u64,
    node_id: u32,
    restore_token: Option<String>,
    size: (u32, u32),
    source: CaptureSource,
}

impl CaptureSession {
    /// The OS-neutral entry point (same signature as the Windows backend).
    /// The portal, not `source`, decides what is captured; the source only
    /// picks monitor or window mode (see [`list_sources`]). Uses the default
    /// [`CaptureOptions`]: no stored restore token, so the share dialog shows.
    /// Use [`start_with`](Self::start_with) to pass a token or tune the stream.
    pub fn start(source: &CaptureSource, signal: SignalHandler) -> Result<Self, CaptureError> {
        let options = CaptureOptions {
            target: match source.kind {
                SourceKind::Monitor => CaptureTarget::Monitor,
                SourceKind::Window => CaptureTarget::Window,
            },
            ..CaptureOptions::default()
        };
        Self::start_with(&options, signal)
    }

    /// Opens the portal (blocking while the user answers the dialog, if
    /// shown) and starts receiving frames. The signal handler is called on
    /// GStreamer / portal threads and must not block.
    pub fn start_with(
        options: &CaptureOptions,
        signal: SignalHandler,
    ) -> Result<Self, CaptureError> {
        gst::init().map_err(|e| CaptureError::Pipeline(e.to_string()))?;
        for factory in ["pipewiresrc", "appsink"] {
            if gst::ElementFactory::find(factory).is_none() {
                return Err(CaptureError::Unsupported);
            }
        }

        let shared = Arc::new(Shared {
            signal,
            delivered: AtomicU64::new(0),
            last_arrival: AtomicI64::new(clock::monotonic_now_ticks()),
            closed: AtomicBool::new(false),
            reason: Mutex::new(None),
        });

        let on_closed = Arc::clone(&shared);
        let (stream, portal) = portal::open(
            portal::PortalRequest {
                target: options.target,
                embed_cursor: options.embed_cursor,
                persist: options.persist,
                restore_token: options.restore_token.clone(),
            },
            Box::new(move || on_closed.close("the portal closed the screen cast".into())),
        )?;

        let src = gst::ElementFactory::make("pipewiresrc")
            .property("fd", stream.fd.as_raw_fd())
            .property("path", stream.node_id.to_string())
            .property("client-name", "clipuh-capture")
            // Report a vanished node as a bus error instead of staying silent.
            .property_from_str("on-disconnect", "error")
            .property("provide-clock", false)
            .property("min-buffers", 3i32)
            .build()?;
        if let Some(keepalive) = options.keepalive {
            src.set_property(
                "keepalive-time",
                keepalive.as_millis().min(i32::MAX as u128) as i32,
            );
        }

        let sink = gst_app::AppSink::builder()
            .caps(&build_caps(options))
            .sync(false)
            .max_buffers(QUEUE_DEPTH)
            .drop(true)
            .enable_last_sample(false)
            .build();
        let on_sample = Arc::clone(&shared);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |_| {
                    on_sample.delivered.fetch_add(1, Ordering::Relaxed);
                    on_sample
                        .last_arrival
                        .store(clock::monotonic_now_ticks(), Ordering::Release);
                    (on_sample.signal)(CaptureSignal::FrameArrived);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        let pipeline = gst::Pipeline::new();
        pipeline.add_many([&src, sink.upcast_ref()])?;
        src.link(&sink)?;

        // One clock for everything: the monotonic system clock, with base time
        // fixed now so `pts + base_time` is an absolute CLOCK_MONOTONIC time.
        let clock = gst::SystemClock::obtain();
        pipeline.use_clock(Some(&clock));
        pipeline.set_start_time(gst::ClockTime::NONE);
        let base_time = clock.time();
        pipeline.set_base_time(base_time);
        let base_time_ns = base_time.nseconds();

        let bus = pipeline.bus().expect("a pipeline has a bus");
        let on_bus = Arc::clone(&shared);
        bus.set_sync_handler(move |_, message| {
            match message.view() {
                gst::MessageView::Error(error) => {
                    let source = error
                        .src()
                        .map(|s| s.name().to_string())
                        .unwrap_or_default();
                    on_bus.close(format!("{source}: {}", error.error()));
                }
                gst::MessageView::Eos(_) => on_bus.close("the stream ended".into()),
                _ => {}
            }
            gst::BusSyncReply::Drop
        });

        if let Err(error) = pipeline.set_state(gst::State::Playing) {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(CaptureError::Pipeline(format!("could not start: {error}")));
        }

        let size = wait_for_size(&sink, &shared)
            .or(stream.size)
            .unwrap_or((0, 0));
        if shared.closed.load(Ordering::Acquire) {
            let reason = shared
                .reason
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_default();
            let _ = pipeline.set_state(gst::State::Null);
            return Err(CaptureError::Pipeline(reason));
        }

        let source = CaptureSource {
            kind: match stream.source_type {
                Some(ashpd::desktop::screencast::SourceType::Window) => SourceKind::Window,
                _ => SourceKind::Monitor,
            },
            id: u64::from(stream.node_id),
            name: format!("Portal screen cast (PipeWire node {})", stream.node_id),
            width: size.0,
            height: size.1,
        };
        Ok(Self {
            pipeline,
            sink,
            shared,
            _portal: portal,
            base_time_ns,
            node_id: stream.node_id,
            restore_token: stream.restore_token,
            size,
            source,
        })
    }

    /// Token to store and pass to the next [`CaptureOptions::restore_token`].
    /// `None` when the portal does not support persistence.
    pub fn restore_token(&self) -> Option<&str> {
        self.restore_token.as_deref()
    }

    /// The captured source as the recorder describes sources. `id` is the
    /// PipeWire node id; width/height are the first negotiated frame size.
    pub fn source(&self) -> &CaptureSource {
        &self.source
    }

    pub fn pipewire_node_id(&self) -> u32 {
        self.node_id
    }

    /// Current source content size in pixels (updated by
    /// [`try_next_frame`](Self::try_next_frame) when the stream is resized).
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Paces capture to the target frame rate. PipeWire fixes the rate when
    /// the stream negotiates ([`CaptureOptions::max_fps`]), so this cannot
    /// change a running session and always returns `false`.
    pub fn set_target_fps(&self, _fps: u32) -> bool {
        false
    }

    /// Frames received so far, including the ones superseded by a newer
    /// frame before they were taken. Diagnostics only.
    pub fn frames_delivered(&self) -> u64 {
        self.shared.delivered.load(Ordering::Relaxed)
    }

    /// `CLOCK_MONOTONIC` ticks when the last frame arrived (session start
    /// until the first one). Compare with [`monotonic_now_ticks`] to detect a
    /// static screen or a stalled stream.
    pub fn last_frame_ticks(&self) -> i64 {
        self.shared.last_arrival.load(Ordering::Acquire)
    }

    /// Time since the last frame arrived.
    pub fn time_since_last_frame(&self) -> Duration {
        let ticks = monotonic_now_ticks().saturating_sub(self.last_frame_ticks());
        Duration::from_nanos(ticks.max(0) as u64 * 100)
    }

    /// Whether the stream ended ([`CaptureSignal::SourceClosed`] was raised).
    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Why the stream ended, once it has.
    pub fn close_reason(&self) -> Option<String> {
        self.shared
            .reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the newest pending frame, if any, and drops older ones so
    /// the compositor's buffers are recycled promptly. Handles source resize.
    pub fn try_next_frame(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
        let Some(mut sample) = self.sink.try_pull_sample(gst::ClockTime::ZERO) else {
            return Ok(None);
        };
        while let Some(newer) = self.sink.try_pull_sample(gst::ClockTime::ZERO) {
            sample = newer;
        }
        let frame = CapturedFrame::from_sample(sample, self.base_time_ns)?;
        let (w, h) = frame.content_size;
        if (w, h) != self.size && w > 0 && h > 0 {
            self.size = (w, h);
        }
        Ok(Some(frame))
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(bus) = self.pipeline.bus() {
            bus.unset_sync_handler();
        }
    }
}

fn build_caps(options: &CaptureOptions) -> gst::Caps {
    let formats = options
        .prefer_dmabuf
        .then(|| {
            options
                .dmabuf_drm_formats
                .clone()
                .unwrap_or_else(default_dmabuf_formats)
        })
        .filter(|formats| !formats.is_empty());
    let dmabuf = formats.map(|formats| {
        format!(
            "video/x-raw({DMABUF_FEATURE}), format=(string)DMA_DRM, drm-format=(string){{ {} }}",
            formats.join(", ")
        )
    });
    let sysmem = "video/x-raw, format=(string){ BGRx, BGRA, RGBx, RGBA }".to_owned();
    let mut structures: Vec<String> = Vec::new();
    // An exact `max-framerate` first (a range would fixate to 0, which
    // disables the compositor's pacing); the same formats without it last, for
    // outputs that refresh slower than the cap (59.94 Hz < 60).
    if let Some(fps) = options.max_fps {
        let rate = format!(", max-framerate=(fraction){fps}/1");
        structures.extend(dmabuf.iter().chain([&sysmem]).map(|s| format!("{s}{rate}")));
    }
    structures.extend(dmabuf);
    structures.push(sysmem);
    structures.join("; ").parse().expect("caps description")
}

/// The RGB `drm-format` entries `vapostproc` accepts on its DMA-BUF sink
/// pad (they carry the GPU's preferred modifier), or the linear fourccs.
fn default_dmabuf_formats() -> Vec<String> {
    let from_vapostproc = gst::ElementFactory::find("vapostproc").and_then(|factory| {
        let caps = factory
            .static_pad_templates()
            .iter()
            .find(|t| t.direction() == gst::PadDirection::Sink)?
            .caps();
        let index = (0..caps.size())
            .find(|&i| caps.features(i).is_some_and(|f| f.contains(DMABUF_FEATURE)))?;
        let value = caps.structure(index)?.value("drm-format").ok()?.clone();
        let entries: Vec<String> = if let Ok(list) = value.get::<gst::List>() {
            list.iter().filter_map(|v| v.get::<String>().ok()).collect()
        } else {
            value.get::<String>().into_iter().collect()
        };
        Some(entries)
    });
    let rgb: Vec<String> = from_vapostproc
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| RGB_DRM_FOURCCS.iter().any(|f| entry.starts_with(f)))
        .collect();
    if rgb.is_empty() {
        RGB_DRM_FOURCCS.iter().map(|f| (*f).to_owned()).collect()
    } else {
        rgb
    }
}

/// Waits (bounded) until the appsink pad has negotiated caps, then reads the
/// frame size from them.
fn wait_for_size(sink: &gst_app::AppSink, shared: &Shared) -> Option<(u32, u32)> {
    let pad = sink.static_pad("sink")?;
    let deadline = Instant::now() + NEGOTIATION_TIMEOUT;
    while Instant::now() < deadline && !shared.closed.load(Ordering::Acquire) {
        if let Some(caps) = pad.current_caps() {
            return caps_size(&caps);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

fn caps_size(caps: &gst::CapsRef) -> Option<(u32, u32)> {
    let s = caps.structure(0)?;
    let w = s.get::<i32>("width").ok()?;
    let h = s.get::<i32>("height").ok()?;
    (w > 0 && h > 0).then_some((w as u32, h as u32))
}

/// A captured frame. Holds the PipeWire buffer (a DMA-BUF when
/// [`is_dmabuf`](Self::is_dmabuf)) until dropped, so consumers should hand it
/// on promptly (a `gst::Sample` can be pushed into an `appsrc` as is).
pub struct CapturedFrame {
    sample: gst::Sample,
    timestamp: i64,
    content_size: (u32, u32),
    dmabuf: bool,
}

impl CapturedFrame {
    fn from_sample(sample: gst::Sample, base_time_ns: u64) -> Result<Self, CaptureError> {
        let caps = sample
            .caps()
            .ok_or_else(|| CaptureError::Pipeline("sample without caps".into()))?;
        let buffer = sample
            .buffer()
            .ok_or_else(|| CaptureError::Pipeline("sample without buffer".into()))?;
        let dmabuf = caps.features(0).is_some_and(|f| f.contains(DMABUF_FEATURE));
        let mut content_size = caps_size(caps).unwrap_or((0, 0));
        // A valid-region smaller than the buffer arrives as crop meta.
        if let Some(crop) = buffer.meta::<gst_video::VideoCropMeta>() {
            let (_, _, w, h) = crop.rect();
            if w > 0 && h > 0 {
                content_size = (w, h);
            }
        }
        let timestamp = match buffer.pts() {
            Some(pts) => clock::ticks_from_ns(base_time_ns.saturating_add(pts.nseconds())),
            None => monotonic_now_ticks(),
        };
        Ok(Self {
            sample,
            timestamp,
            content_size,
            dmabuf,
        })
    }

    /// The GStreamer sample (buffer + caps), for pushing into an `appsrc`.
    pub fn sample(&self) -> &gst::Sample {
        &self.sample
    }

    pub fn into_sample(self) -> gst::Sample {
        self.sample
    }

    pub fn buffer(&self) -> &gst::BufferRef {
        self.sample.buffer().expect("checked in from_sample")
    }

    pub fn caps(&self) -> &gst::CapsRef {
        self.sample.caps().expect("checked in from_sample")
    }

    /// `CLOCK_MONOTONIC` time of the frame in 100 ns ticks (the unit and role
    /// of the Windows QPC timestamp; same clock as [`monotonic_now_ticks`]).
    pub fn timestamp(&self) -> i64 {
        self.timestamp
    }

    /// The timestamp as an `Instant`.
    pub fn captured_at(&self) -> Instant {
        instant_from_ticks(self.timestamp)
    }

    /// Valid content size inside the buffer.
    pub fn content_size(&self) -> (u32, u32) {
        self.content_size
    }

    /// Whether the buffer is DMA-BUF memory (`memory:DMABuf` caps feature).
    pub fn is_dmabuf(&self) -> bool {
        self.dmabuf
    }

    /// Pixel format: `DMA_DRM` plus the `drm-format` fourcc:modifier for
    /// DMA-BUF frames, else the raw format name (`BGRx`, ...).
    pub fn format(&self) -> String {
        let s = self.caps().structure(0);
        let field = |name: &str| s.and_then(|s| s.get::<String>(name).ok());
        match (field("format"), field("drm-format")) {
            (Some(f), Some(d)) => format!("{f} {d}"),
            (Some(f), None) => f,
            _ => "unknown".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_prefer_dmabuf_and_apply_the_rate_cap() {
        gst::init().unwrap();
        let caps = build_caps(&CaptureOptions {
            max_fps: Some(60),
            ..CaptureOptions::default()
        });
        // dmabuf@60, sysmem@60, dmabuf, sysmem.
        assert_eq!(caps.size(), 4);
        assert!(caps.features(0).unwrap().contains(DMABUF_FEATURE));
        assert!(caps.structure(0).unwrap().has_field("drm-format"));
        assert!(caps.structure(1).unwrap().has_field("max-framerate"));
        assert!(!caps.structure(3).unwrap().has_field("max-framerate"));
        let sysmem = build_caps(&CaptureOptions {
            prefer_dmabuf: false,
            ..CaptureOptions::default()
        });
        assert_eq!(sysmem.size(), 1);
    }

    #[test]
    fn frame_timestamp_adds_the_pipeline_base_time() {
        gst::init().unwrap();
        let mut buffer = gst::Buffer::new();
        buffer
            .get_mut()
            .unwrap()
            .set_pts(gst::ClockTime::from_mseconds(1500));
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "BGRx")
            .field("width", 1920i32)
            .field("height", 1080i32)
            .build();
        let sample = gst::Sample::builder().buffer(&buffer).caps(&caps).build();
        let frame = CapturedFrame::from_sample(sample, 10_000_000_000).unwrap();
        // 10 s base + 1.5 s PTS = 11.5 s = 115_000_000 ticks.
        assert_eq!(frame.timestamp(), 115_000_000);
        assert_eq!(frame.content_size(), (1920, 1080));
        assert!(!frame.is_dmabuf());
        assert_eq!(frame.format(), "BGRx");
    }

    #[test]
    #[ignore = "needs a Wayland session with the ScreenCast portal (shows a dialog without a token)"]
    fn monitor_capture_delivers_frame() {
        let mut session = CaptureSession::start_with(&CaptureOptions::default(), Box::new(|_| {}))
            .expect("start");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(frame) = session.try_next_frame().expect("frame") {
                assert!(frame.content_size().0 > 0 && frame.timestamp() > 0);
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no frame within 3s");
    }
}
