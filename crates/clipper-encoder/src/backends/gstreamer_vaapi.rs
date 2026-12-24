//! Linux hardware H.264 packet encoder over GStreamer: VA-API (`vapostproc` +
//! `vah264enc`) for AMD (radeonsi) and Intel (iHD/i965 through the same `va`
//! elements), NVENC (`cudaupload` + `cudaconvertscale` + `nvcudah264enc` /
//! `nvh264enc`) for NVIDIA. See [`Backend`].
//!
//! The counterpart of the Windows `packet_encoder::PacketEncoder` with the
//! same contract for the replay buffer (`clipper-replay`): the encoder hands
//! out [`EncodedPacket`]s on the session timeline (100 ns ticks), video is
//! track 0 of the [`StreamLayout`] and the payload is **AVCC** (4-byte
//! big-endian NAL lengths; SPS, PPS and AUD are removed and live in
//! [`CodecConfig::H264`]).
//!
//! ```text
//! appsrc (BGRx/BGRA, system memory or DMA-BUF)
//!   -> vapostproc (BGRx -> NV12 BT.709 limited range, scaling, VA memory)
//!   -> vah264enc (CBR / VBR, no B-frames, IDR every 2 s, byte-stream AU)
//!   -> appsink (bounded; polled by the caller, nothing blocks)
//!
//! NVIDIA:
//! appsrc (BGRx/BGRA, system memory only)
//!   -> cudaupload -> cudaconvertscale (NV12 BT.709, scaling, CUDA memory)
//!   -> nvcudah264enc (GStreamer 1.24) or nvh264enc (1.26 and newer)
//!   -> appsink
//! ```
//!
//! * Input is a [`gst::Sample`] (what a `pipewiresrc ! appsink` delivers) or,
//!   for tests and tools, raw BGRA bytes ([`PacketEncoder::submit_bgra`]).
//!   Caps changes (resolution, memory type) are forwarded to the pipeline;
//!   the encoded size stays `output_*` (vapostproc scales and keeps the
//!   aspect ratio with black borders).
//! * Queues are bounded: at most [`MAX_IN_FLIGHT`] frames are inside the
//!   pipeline, further ones are reported as [`SubmitOutcome::Dropped`].
//! * [`PacketEncoder::request_keyframe`] and the 2 s keyframe grid use
//!   `GstForceKeyUnit` events timed to the chosen frame, so exactly that
//!   frame becomes an IDR picture.
//! * Repeated slots (static scene) become software skip pictures like on
//!   Windows ([`crate::codecs::skip`]; the stream of `vah264enc` is eligible,
//!   see `docs/performance/linux-vaapi.md`). `CLIPUH_SKIP_REPEATS=0` turns
//!   them off.
//! * The layout (SPS/PPS) is known right after [`PacketEncoder::create`]: it
//!   encodes one throw-away black frame in a probe pipeline, which also makes
//!   an unusable encoder or format fail at creation instead of on the first
//!   frame. [`PacketEncoder::layout`] has a video track only; the caller
//!   appends its AAC tracks.
//! * Never software: only `va*h264enc` and NVENC elements flagged `Hardware`
//!   are used; without one [`EncoderError::NoHardwareEncoder`] is returned.
//! * `cudaupload` cannot import DMA-BUF. [`accepts_dmabuf`] tells the capture
//!   side whether to ask the compositor for it.
//!
//! Timestamps: `sample_time`/`duration` are ticks (100 ns); they become
//! buffer PTS/duration in nanoseconds (`ticks * 100`) and come back as the
//! packet's `pts`. Without B-frames `dts == pts`.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use clipper_core::recording::QualityProfile;
use clipper_replay::h264::annexb_to_avcc;
use clipper_replay::{CodecConfig, EncodedPacket, StreamLayout, TICKS_PER_SECOND, TrackInfo};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use crate::codecs::skip::{RepeatPlan, Schedule, SkipConfig, SkipPacket, SkipSequencer};
use crate::codecs::{H264Profile, H264Tuning, RateControl};

/// Default number of frames that may be inside the pipeline (pushed, no
/// packet out yet) before `submit` reports `Dropped`. The VCN clock on AMD
/// swings between idle and full speed every few hundred milliseconds under
/// a light load (encode time of one 1080p frame 6 ms to 25 ms), and a deeper
/// queue rides that out without dropping (`docs/performance/linux-vaapi.md`).
/// Each frame in flight pins a capture buffer.
pub const MAX_IN_FLIGHT: usize = 8;
/// Longest wait for the probe frame at creation.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded wait for the encoder to drain in `finish`.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Output access units the appsink holds before it back-pressures (never
/// reached while `poll` is called; the in-flight bound is smaller).
const SINK_BUFFERS: u32 = 16;
/// One tick is 100 ns.
const NS_PER_TICK: u64 = 100;

/// Environment variable that turns software skip pictures off (`0`, `off`,
/// `false`, `no`); every repeated slot is then encoded by the hardware.
pub const SKIP_REPEATS_ENV: &str = "CLIPUH_SKIP_REPEATS";

/// PCI vendor ids as the shared tuning code compares them (`VEN_xxxx`).
pub const AMD_VENDOR_ID: &str = crate::codecs::AMD_VENDOR_ID;

// ---------------------------------------------------------------------------
// Public types (same shape as the Windows backend)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum EncoderError {
    /// No hardware H.264 encoder is available (neither a `va*h264enc` nor an
    /// NVENC element, so no driver with H.264 encode). There is no software
    /// fallback.
    NoHardwareEncoder,
    /// The encoder rejected the requested format (resolution, fps, profile).
    UnsupportedFormat(String),
    /// GStreamer failed (pipeline error, state change, flow error).
    Gstreamer(String),
}

impl std::fmt::Display for EncoderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoHardwareEncoder => f.write_str("no hardware H.264 encoder is available"),
            Self::UnsupportedFormat(detail) => {
                write!(f, "the hardware encoder does not support {detail}")
            }
            Self::Gstreamer(detail) => write!(f, "encoder failed: {detail}"),
        }
    }
}

impl std::error::Error for EncoderError {}

fn gst_error(error: impl std::fmt::Display) -> EncoderError {
    EncoderError::Gstreamer(error.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Size of the frames passed to `submit` (capture size at start). Later
    /// frames of another size are scaled to the output size.
    pub input_width: u32,
    pub input_height: u32,
    /// Encoded size; scaling happens on the GPU.
    pub output_width: u32,
    pub output_height: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub profile: QualityProfile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Submitted,
    /// [`MAX_IN_FLIGHT`] frames are still inside the encoder; the frame was
    /// not encoded (backpressure).
    Dropped,
}

/// How repeated video slots were filled so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SkipStats {
    /// Skip pictures are in use (stream supported and not given up).
    pub enabled: bool,
    /// Repeated slots filled with a software skip picture (no encoder work).
    pub skipped: u64,
    /// Repeated slots that went through the hardware encoder anyway.
    pub encoded: u64,
}

/// One hardware H.264 encoder element found on this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwareEncoderInfo {
    /// GStreamer element factory, e.g. `vah264enc`.
    pub factory: String,
    /// Human readable name, e.g. "VA-API H.264 Encoder in AMD Radeon RX 7700 XT".
    pub description: String,
    /// DRM render node, e.g. `/dev/dri/renderD128` (VA-API only).
    pub device_path: Option<String>,
    /// `VEN_xxxx` of the GPU's PCI vendor.
    pub vendor: Option<String>,
}

// ---------------------------------------------------------------------------
// Encoder discovery
// ---------------------------------------------------------------------------

fn init_gstreamer() -> Result<(), EncoderError> {
    gst::init().map_err(gst_error)
}

/// PCI vendor id of NVIDIA in the shared `VEN_xxxx` form.
pub const NVIDIA_VENDOR_ID: &str = "VEN_10DE";

/// The GStreamer element family an encoder belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    /// `va` plugin: AMD and Intel.
    Va,
    /// `nvcodec` plugin: NVIDIA, CUDA mode.
    Nvenc,
}

impl Backend {
    fn of_factory(name: &str) -> Option<Self> {
        if is_va_h264_factory(name) {
            Some(Self::Va)
        } else if is_nvenc_h264_factory(name) {
            Some(Self::Nvenc)
        } else {
            None
        }
    }

    /// Caps feature of the NV12 frames the encoder takes.
    fn memory_feature(self) -> &'static str {
        match self {
            Self::Va => "memory:VAMemory",
            Self::Nvenc => "memory:CUDAMemory",
        }
    }

    fn properties(self, tuning: &H264Tuning, vbr: bool) -> Vec<(&'static str, String)> {
        match self {
            Self::Va => encoder_properties(tuning, vbr),
            Self::Nvenc => nvenc_properties(tuning),
        }
    }
}

/// Whether `name` is an NVENC H.264 encoder factory in CUDA mode:
/// `nvcudah264enc` up to GStreamer 1.24, `nvh264enc` from 1.26 on, and their
/// second-GPU forms (`nvcudah264device1enc`, `nvh264device1enc`). GStreamer
/// 1.24 also has an older element called `nvh264enc`; `candidates` tells the
/// two apart by [`is_current_nvenc_element`].
fn is_nvenc_h264_factory(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix("nvcudah264")
        .or_else(|| name.strip_prefix("nvh264"))
    else {
        return false;
    };
    match rest.strip_prefix("device") {
        Some(device) => device.strip_suffix("enc").is_some_and(|index| {
            !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
        }),
        None => rest == "enc",
    }
}

/// The maintained NVENC element (presets `p1` to `p7`, `tune`). The legacy
/// `nvh264enc` of GStreamer 1.24 has neither and is never used.
fn is_current_nvenc_element(element: &gst::Element) -> bool {
    element.find_property("tune").is_some() && has_enum_nick(element, "preset", "p1")
}

/// Whether `name` is a VA-API H.264 encoder factory: `vah264enc`,
/// `vah264lpenc` (low power) or the per-device `varenderD129h264enc` form.
fn is_va_h264_factory(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("va") else {
        return false;
    };
    let rest = match rest.strip_prefix("render") {
        Some(device) => {
            let device = device.trim_start_matches(|c: char| c.is_ascii_alphabetic());
            device.trim_start_matches(|c: char| c.is_ascii_digit())
        }
        None => rest,
    };
    matches!(rest, "h264enc" | "h264lpenc")
}

/// Selection order: the default VA-API device's normal encoder, its low-power
/// variant, other VA-API devices by name, then NVENC. VA-API comes first
/// because it takes the compositor's DMA-BUF frames without a copy.
fn factory_order(name: &str) -> (u8, String) {
    let rank = match name {
        "vah264enc" => 0,
        "vah264lpenc" => 1,
        "nvcudah264enc" | "nvh264enc" => 3,
        _ if is_nvenc_h264_factory(name) => 4,
        _ => 2,
    };
    (rank, name.to_owned())
}

/// `VEN_xxxx` from the text of `/sys/class/drm/<node>/device/vendor`
/// (`0x1002`).
fn vendor_from_sysfs(text: &str) -> Option<String> {
    let hex = text.trim().strip_prefix("0x")?;
    let id = u16::from_str_radix(hex, 16).ok()?;
    Some(format!("VEN_{id:04X}"))
}

/// PCI vendor of a DRM render node path (`/dev/dri/renderD128`).
fn vendor_of_render_node(path: &str) -> Option<String> {
    let node = Path::new(path).file_name()?.to_str()?;
    let text = std::fs::read_to_string(format!("/sys/class/drm/{node}/device/vendor")).ok()?;
    vendor_from_sysfs(&text)
}

struct Candidate {
    backend: Backend,
    info: HardwareEncoderInfo,
    factory: gst::ElementFactory,
}

impl Candidate {
    /// The matching `vapostproc` factory: `varenderD129h264enc` pairs with
    /// `varenderD129postproc`.
    fn postproc_factory(&self) -> String {
        let name = &self.info.factory;
        if let Some(device) = name
            .strip_prefix("va")
            .filter(|rest| rest.starts_with("render"))
            .and_then(|rest| {
                rest.find("h264")
                    .map(|end| format!("va{}postproc", &rest[..end]))
            })
            && gst::ElementFactory::find(&device).is_some()
        {
            return device;
        }
        "vapostproc".to_owned()
    }
}

/// Hardware H.264 encoders in the order they are tried. Empty without a
/// working driver (the `va` and `nvcodec` plugins only register encoders the
/// driver supports).
fn candidates() -> Vec<Candidate> {
    if gst::init().is_err() {
        return Vec::new();
    }
    let mut found: Vec<Candidate> = gst::ElementFactory::factories_with_type(
        gst::ElementFactoryType::VIDEO_ENCODER,
        gst::Rank::NONE,
    )
    .into_iter()
    // Software encoders are never acceptable: demand the Hardware klass.
    .filter(|factory| {
        factory
            .metadata(gst::ELEMENT_METADATA_KLASS)
            .is_some_and(|klass| klass.split('/').any(|part| part == "Hardware"))
    })
    .filter_map(|factory| {
        let backend = Backend::of_factory(factory.name().as_str())?;
        let element = factory.create().build().ok();
        let (device_path, vendor) = match backend {
            Backend::Va => {
                let device_path = element
                    .filter(|element| element.find_property("device-path").is_some())
                    .map(|element| element.property::<String>("device-path"));
                let vendor = device_path.as_deref().and_then(vendor_of_render_node);
                (device_path, vendor)
            }
            Backend::Nvenc => {
                element.filter(is_current_nvenc_element)?;
                (None, Some(NVIDIA_VENDOR_ID.to_owned()))
            }
        };
        Some(Candidate {
            backend,
            info: HardwareEncoderInfo {
                factory: factory.name().to_string(),
                description: factory
                    .metadata(gst::ELEMENT_METADATA_LONGNAME)
                    .unwrap_or("Hardware H.264 encoder")
                    .to_owned(),
                device_path,
                vendor,
            },
            factory,
        })
    })
    .collect();
    found.sort_by_key(|candidate| factory_order(&candidate.info.factory));
    found
}

/// Hardware H.264 encoders on this system in selection order.
pub fn hardware_h264_encoders() -> Vec<HardwareEncoderInfo> {
    candidates().into_iter().map(|c| c.info).collect()
}

/// `VEN_xxxx` of the hardware H.264 encoder the recorder will use (the first
/// of [`hardware_h264_encoders`]), looked up once per process. `None` when
/// there is none or its render node reports no vendor.
pub fn primary_hardware_vendor() -> Option<&'static str> {
    static VENDOR: OnceLock<Option<String>> = OnceLock::new();
    VENDOR
        .get_or_init(|| {
            hardware_h264_encoders()
                .into_iter()
                .next()
                .and_then(|info| info.vendor)
        })
        .as_deref()
}

/// Whether the encoder the recorder will use takes DMA-BUF frames. `false`
/// for NVENC: the capture then has to ask for system memory, otherwise the
/// compositor hands out buffers `cudaupload` cannot read.
pub fn accepts_dmabuf() -> bool {
    static ACCEPTS: OnceLock<bool> = OnceLock::new();
    *ACCEPTS.get_or_init(|| {
        candidates()
            .first()
            .is_none_or(|candidate| candidate.backend == Backend::Va)
    })
}

// ---------------------------------------------------------------------------
// Tuning -> element properties
// ---------------------------------------------------------------------------

/// `target-usage` (1 = best quality ... 7 = fastest) for a
/// `quality_vs_speed` of 0 (fastest) to 100 (best quality).
fn target_usage(quality_vs_speed: u32) -> u32 {
    7 - (quality_vs_speed.min(100) * 6 + 50) / 100
}

/// `vah264enc` properties (as GStreamer property strings) for `tuning`.
///
/// `vbr`: the encoder offers a VBR mode. In VBR `bitrate` is the *maximum*
/// bitrate and `target-percentage` the mean as its percentage, so a tuning
/// with mean `A` and peak `P` becomes `bitrate = P`, `target-percentage =
/// A / P` (the element allows 50 to 100, which covers peak = 2x mean).
/// B-frames are always off: replay needs `dts == pts`, lowest latency, and
/// skip pictures need a reference chain without reordering.
fn encoder_properties(tuning: &H264Tuning, vbr: bool) -> Vec<(&'static str, String)> {
    let mean_kbps = (tuning.bitrate_bps / 1000).max(1);
    let peak_kbps = (tuning.peak_bitrate_bps / 1000).max(mean_kbps);
    let mut properties = vec![
        ("key-int-max", tuning.gop_frames.to_string()),
        ("b-frames", "0".to_owned()),
        (
            "target-usage",
            target_usage(tuning.quality_vs_speed).to_string(),
        ),
        ("aud", "false".to_owned()),
        ("qos", "false".to_owned()),
    ];
    match tuning.rate_control {
        RateControl::PeakConstrainedVbr if vbr && peak_kbps > mean_kbps => {
            let percentage = (u64::from(mean_kbps) * 100).div_ceil(u64::from(peak_kbps));
            properties.push(("rate-control", "vbr".to_owned()));
            properties.push(("bitrate", peak_kbps.to_string()));
            properties.push(("target-percentage", percentage.clamp(50, 100).to_string()));
        }
        _ => {
            properties.push(("rate-control", "cbr".to_owned()));
            properties.push(("bitrate", mean_kbps.to_string()));
        }
    }
    if let Some(cabac) = tuning.cabac {
        properties.push(("cabac", cabac.to_string()));
    }
    if let Some(refs) = tuning.max_ref_frames {
        properties.push(("ref-frames", refs.to_string()));
    }
    properties
}

/// NVENC preset for a `quality_vs_speed` of 0 (`p1`, fastest) to 100 (`p5`).
/// `p6` and `p7` are left out: they cost far more encoder time, and the
/// encoder has to keep up with a game at up to 120 fps.
fn nvenc_preset(quality_vs_speed: u32) -> String {
    format!("p{}", 1 + (quality_vs_speed.min(100) * 4 + 50) / 100)
}

/// NVENC properties for `tuning`. GStreamer 1.26 renamed several of them, so
/// both names are listed and [`apply_properties`] skips the unknown one.
/// Unlike `vah264enc`, `bitrate` is the mean and `max-bitrate` the VBR peak.
/// No B-frames and no lookahead, for the reasons in [`encoder_properties`].
fn nvenc_properties(tuning: &H264Tuning) -> Vec<(&'static str, String)> {
    let mean_kbps = (tuning.bitrate_bps / 1000).max(1);
    let peak_kbps = (tuning.peak_bitrate_bps / 1000).max(mean_kbps);
    let off = || "false".to_owned();
    let on = || "true".to_owned();
    let mut properties = vec![
        ("preset", nvenc_preset(tuning.quality_vs_speed)),
        ("tune", "high-quality".to_owned()),
        ("gop-size", tuning.gop_frames.to_string()),
        // 1.24 name, then the 1.26 name.
        ("b-frames", "0".to_owned()),
        ("bframes", "0".to_owned()),
        ("zero-reorder-delay", on()),
        ("zerolatency", on()),
        ("rc-lookahead", "0".to_owned()),
        // Skip pictures need every P picture to be a reference.
        ("nonref-p", off()),
        ("aud", off()),
        ("qos", off()),
        // SPS/PPS in front of every IDR, like the VA-API stream.
        ("repeat-sequence-header", on()),
        ("bitrate", mean_kbps.to_string()),
    ];
    let mode = match tuning.rate_control {
        RateControl::PeakConstrainedVbr if peak_kbps > mean_kbps => {
            properties.push(("max-bitrate", peak_kbps.to_string()));
            "vbr"
        }
        _ => "cbr",
    };
    properties.push(("rate-control", mode.to_owned()));
    properties.push(("rc-mode", mode.to_owned()));
    if let Some(cabac) = tuning.cabac {
        properties.push(("cabac", cabac.to_string()));
    }
    properties
}

fn has_enum_nick(element: &gst::Element, property: &str, nick: &str) -> bool {
    element.find_property(property).is_some_and(|spec| {
        gst::glib::EnumClass::with_type(spec.value_type())
            .is_some_and(|class| class.value_by_nick(nick).is_some())
    })
}

fn apply_properties(element: &gst::Element, properties: &[(&'static str, String)]) {
    for (name, value) in properties {
        // Unknown properties belong to other driver/plugin versions: skip.
        if element.find_property(name).is_some() {
            element.set_property_from_str(name, value);
        }
    }
}

fn profile_name(profile: H264Profile) -> &'static str {
    match profile {
        H264Profile::Main => "main",
        H264Profile::High => "high",
    }
}

// ---------------------------------------------------------------------------
// Pipeline
// ---------------------------------------------------------------------------

struct Pipeline {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    encoder: gst::Element,
    bus: gst::Bus,
}

fn parse_caps(text: &str) -> Result<gst::Caps, EncoderError> {
    text.parse::<gst::Caps>().map_err(gst_error)
}

/// Caps of system-memory BGRA frames.
fn raw_caps(format: &str, width: u32, height: u32, fps: u32) -> Result<gst::Caps, EncoderError> {
    parse_caps(&format!(
        "video/x-raw,format={format},width={width},height={height},framerate={fps}/1,pixel-aspect-ratio=1/1"
    ))
}

impl Pipeline {
    fn build(
        candidate: &Candidate,
        config: &EncoderConfig,
        tuning: &H264Tuning,
    ) -> Result<Self, EncoderError> {
        let make = |factory: &str| -> Result<gst::Element, EncoderError> {
            gst::ElementFactory::make(factory)
                .build()
                .map_err(|_| EncoderError::NoHardwareEncoder)
        };
        let encoder = candidate.factory.create().build().map_err(gst_error)?;
        let vbr = has_enum_nick(&encoder, "rate-control", "vbr");
        apply_properties(&encoder, &candidate.backend.properties(tuning, vbr));

        let (width, height, fps) = (config.output_width, config.output_height, config.fps);
        let src = gst_app::AppSrc::builder()
            .caps(&raw_caps(
                "BGRx",
                config.input_width,
                config.input_height,
                fps,
            )?)
            .format(gst::Format::Time)
            .is_live(true)
            .do_timestamp(false)
            .block(false)
            .build();
        // The last element converts and scales; NVENC needs an upload first.
        let (upload, postproc) = match candidate.backend {
            Backend::Va => (None, make(&candidate.postproc_factory())?),
            Backend::Nvenc => (Some(make("cudaupload")?), make("cudaconvertscale")?),
        };
        if postproc.find_property("qos").is_some() {
            postproc.set_property("qos", false);
        }
        if postproc.find_property("add-borders").is_some() {
            postproc.set_property("add-borders", true);
        }
        let nv12 = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                parse_caps(&format!(
                    "video/x-raw({}),format=NV12,width={width},height={height},framerate={fps}/1,pixel-aspect-ratio=1/1,colorimetry=bt709",
                    candidate.backend.memory_feature()
                ))?,
            )
            .build()
            .map_err(gst_error)?;
        let h264 = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                parse_caps(&format!(
                    "video/x-h264,stream-format=byte-stream,alignment=au,profile={}",
                    profile_name(tuning.profile)
                ))?,
            )
            .build()
            .map_err(gst_error)?;
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(SINK_BUFFERS)
            .build();

        let pipeline = gst::Pipeline::new();
        let mut elements: Vec<&gst::Element> = vec![src.upcast_ref()];
        elements.extend(upload.as_ref());
        elements.extend([&postproc, &nv12, &encoder, &h264, sink.upcast_ref()]);
        pipeline.add_many(&elements).map_err(gst_error)?;
        gst::Element::link_many(&elements).map_err(gst_error)?;
        let bus = pipeline
            .bus()
            .ok_or_else(|| gst_error("pipeline has no bus"))?;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|error| gst_error(format!("cannot start the encoder pipeline: {error}")))?;
        Ok(Self {
            pipeline,
            src,
            sink,
            encoder,
            bus,
        })
    }

    /// The first pipeline error, if one is queued.
    fn error(&self) -> Option<EncoderError> {
        let message = self.bus.pop_filtered(&[gst::MessageType::Error])?;
        let gst::MessageView::Error(error) = message.view() else {
            return None;
        };
        let text = format!(
            "{}{}",
            error.error(),
            error
                .debug()
                .map(|debug| format!(" ({debug})"))
                .unwrap_or_default()
        );
        let negotiation = error.error().matches(gst::CoreError::Negotiation)
            || error.error().matches(gst::StreamError::Format);
        Some(if negotiation {
            EncoderError::UnsupportedFormat(text)
        } else {
            EncoderError::Gstreamer(text)
        })
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

// ---------------------------------------------------------------------------
// Packet encoder
// ---------------------------------------------------------------------------

/// One encoder output access unit before conversion to a packet.
struct RawVideo {
    avcc: Vec<u8>,
    idr: bool,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    pts: i64,
    duration: i64,
}

/// State of the software skip pictures (see [`crate::codecs::skip`]).
struct SkipRuntime {
    seq: SkipSequencer,
    max_run: u32,
}

fn skip_repeats_wanted() -> bool {
    std::env::var(SKIP_REPEATS_ENV).map_or(true, |value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

fn skip_packet(skip: SkipPacket) -> EncodedPacket {
    EncodedPacket {
        track: StreamLayout::VIDEO_TRACK,
        pts: skip.pts,
        dts: skip.dts,
        duration: skip.duration,
        keyframe: false,
        data: skip.avcc.into(),
    }
}

fn ticks_to_ns(ticks: i64) -> Result<gst::ClockTime, EncoderError> {
    u64::try_from(ticks)
        .ok()
        .and_then(|ticks| ticks.checked_mul(NS_PER_TICK))
        .map(gst::ClockTime::from_nseconds)
        .ok_or_else(|| EncoderError::UnsupportedFormat("a negative frame time".into()))
}

fn ns_to_ticks(time: gst::ClockTime) -> i64 {
    (time.nseconds() / NS_PER_TICK) as i64
}

/// Hardware H.264 encoder producing replay-buffer packets. See the module
/// documentation.
pub struct PacketEncoder {
    gst: Pipeline,
    name: String,
    vendor: Option<String>,
    size: (u32, u32),
    frame_ticks: i64,
    /// Caps currently set on the appsrc.
    caps: gst::Caps,
    layout: StreamLayout,
    /// Last staged frame (a reference to the capture buffer, no copy); the
    /// source of repeats that go through the encoder.
    last: Option<gst::Sample>,
    /// PTS (ns) of frames pushed and not yet output.
    in_flight: VecDeque<u64>,
    raw: Vec<RawVideo>,
    ready: VecDeque<EncodedPacket>,
    last_dts: Option<i64>,
    submitted: u64,
    skip_wanted: bool,
    /// Which real pictures are forced to be IDR (the 2 s grid and
    /// [`Self::request_keyframe`]).
    schedule: Schedule,
    skip: Option<SkipRuntime>,
    skip_note: Option<&'static str>,
    encoded_repeats: u64,
    key_events: u32,
    max_in_flight: usize,
    finished: bool,
    /// A stream problem found while converting output; raised by `pump`.
    fatal: Option<String>,
}

impl PacketEncoder {
    /// Opens the first working hardware H.264 encoder with the tuning
    /// `config.profile` implies (adapted to the encoder's vendor).
    pub fn create(config: &EncoderConfig) -> Result<Self, EncoderError> {
        let tuning = H264Tuning::new(config.profile, config.bitrate_mbps, config.fps);
        Self::create_inner(config, tuning, true)
    }

    /// [`PacketEncoder::create`] with explicit H.264 settings, for A/B
    /// benchmarks; the app always goes through the profile.
    pub fn create_with_tuning(
        config: &EncoderConfig,
        tuning: H264Tuning,
    ) -> Result<Self, EncoderError> {
        Self::create_inner(config, tuning, false)
    }

    fn create_inner(
        config: &EncoderConfig,
        tuning: H264Tuning,
        per_vendor: bool,
    ) -> Result<Self, EncoderError> {
        let detail = format!(
            "{}x{}@{}",
            config.output_width, config.output_height, config.fps
        );
        let dimensions = [
            config.input_width,
            config.input_height,
            config.output_width,
            config.output_height,
            config.fps,
        ];
        if dimensions.contains(&0)
            || !config.output_width.is_multiple_of(2)
            || !config.output_height.is_multiple_of(2)
        {
            return Err(EncoderError::UnsupportedFormat(detail));
        }
        init_gstreamer()?;
        let candidates = candidates();
        if candidates.is_empty() {
            return Err(EncoderError::NoHardwareEncoder);
        }
        let mut last = EncoderError::NoHardwareEncoder;
        for candidate in &candidates {
            let tuning = if per_vendor {
                tuning.for_vendor(config.profile, candidate.info.vendor.as_deref())
            } else {
                tuning
            };
            match Self::open(candidate, config, &tuning, &detail) {
                Ok(encoder) => return Ok(encoder),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    fn open(
        candidate: &Candidate,
        config: &EncoderConfig,
        tuning: &H264Tuning,
        detail: &str,
    ) -> Result<Self, EncoderError> {
        // The probe learns the stream's parameter sets (the layout) and
        // proves the encoder runs at this format.
        let (sps, pps) = probe(candidate, config, tuning, detail)?;
        let gst = Pipeline::build(candidate, config, tuning)?;
        let caps = raw_caps("BGRx", config.input_width, config.input_height, config.fps)?;
        let mut encoder = Self {
            gst,
            name: candidate.info.description.clone(),
            vendor: candidate.info.vendor.clone(),
            size: (config.output_width, config.output_height),
            frame_ticks: TICKS_PER_SECOND / i64::from(config.fps.max(1)),
            caps,
            layout: StreamLayout { tracks: Vec::new() },
            last: None,
            in_flight: VecDeque::new(),
            raw: Vec::new(),
            ready: VecDeque::new(),
            last_dts: None,
            submitted: 0,
            skip_wanted: skip_repeats_wanted(),
            schedule: Schedule::new(tuning.gop_frames),
            skip: None,
            skip_note: None,
            encoded_repeats: 0,
            key_events: 0,
            max_in_flight: MAX_IN_FLIGHT,
            finished: false,
            fatal: None,
        };
        encoder.set_layout(sps, pps);
        Ok(encoder)
    }

    /// Sets how many frames may be inside the encoder before `submit` drops
    /// (default [`MAX_IN_FLIGHT`], at least 1). Every frame in flight pins
    /// its capture buffer, so keep it below the capture pool size.
    pub fn set_max_in_flight(&mut self, frames: usize) {
        self.max_in_flight = frames.max(1);
    }

    /// Description of the hardware encoder in use.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `VEN_xxxx` of the GPU behind the encoder, if it reports one.
    pub fn vendor(&self) -> Option<&str> {
        self.vendor.as_deref()
    }

    /// The track list: the H.264 video track (index 0). Known from creation
    /// on. The caller appends its AAC tracks before building the replay
    /// buffer, as audio is not encoded here.
    pub fn layout(&self) -> Option<StreamLayout> {
        Some(self.layout.clone())
    }

    fn prepare_skip(&mut self, sps: &[u8], pps: &[u8]) -> Vec<Vec<u8>> {
        self.skip = None;
        self.skip_note = None;
        if !self.skip_wanted {
            self.skip_note = Some("disabled");
            return Vec::new();
        }
        match SkipConfig::new(sps, pps) {
            Ok(config) => {
                let extra = config.extra_pps().map(<[u8]>::to_vec).into_iter().collect();
                self.skip = Some(SkipRuntime {
                    max_run: config.max_run(),
                    seq: SkipSequencer::new(config),
                });
                extra
            }
            Err(unsupported) => {
                self.skip_note = Some(unsupported.0);
                Vec::new()
            }
        }
    }

    fn set_layout(&mut self, sps: Vec<u8>, pps: Vec<u8>) {
        let extra_pps = self.prepare_skip(&sps, &pps);
        self.layout = StreamLayout {
            tracks: vec![TrackInfo {
                codec: CodecConfig::H264 {
                    width: self.size.0,
                    height: self.size.1,
                    sps,
                    pps,
                    extra_pps,
                },
                label: "Video".to_owned(),
            }],
        };
    }

    /// Turns the software skip pictures for repeated slots on or off. Only
    /// effective before the first frame was submitted (it changes the stream
    /// description); the default follows [`SKIP_REPEATS_ENV`].
    pub fn set_skip_repeats(&mut self, enabled: bool) {
        if self.submitted > 0 {
            return;
        }
        self.skip_wanted = enabled;
        if let Some(TrackInfo {
            codec: CodecConfig::H264 { sps, pps, .. },
            ..
        }) = self.layout.tracks.first().cloned()
        {
            self.set_layout(sps, pps);
        }
    }

    /// How repeated slots were filled so far.
    pub fn skip_stats(&self) -> SkipStats {
        SkipStats {
            enabled: self
                .skip
                .as_ref()
                .is_some_and(|skip| skip.seq.broken().is_none()),
            skipped: self.skip.as_ref().map_or(0, |skip| skip.seq.skipped()),
            encoded: self.encoded_repeats,
        }
    }

    /// Why repeated slots are not (or no longer) skipped, if so.
    pub fn skip_unavailable_reason(&self) -> Option<&'static str> {
        self.skip_note
            .or_else(|| self.skip.as_ref().and_then(|skip| skip.seq.broken()))
    }

    // -- output side --------------------------------------------------------

    /// Pulls every finished access unit from the pipeline (never blocks) and
    /// raises a queued pipeline error.
    fn pump(&mut self) -> Result<(), EncoderError> {
        while let Some(sample) = self.gst.sink.try_pull_sample(gst::ClockTime::ZERO) {
            self.convert(&sample)?;
        }
        self.absorb();
        if let Some(fatal) = &self.fatal {
            return Err(gst_error(fatal));
        }
        match self.gst.error() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn convert(&mut self, sample: &gst::Sample) -> Result<(), EncoderError> {
        let Some(buffer) = sample.buffer() else {
            return Ok(());
        };
        let map = buffer.map_readable().map_err(gst_error)?;
        let unit = annexb_to_avcc(map.as_slice());
        drop(map);
        // GstVideoEncoder shifts its output by a large offset (1000 h) so
        // that DTS can precede PTS; the output segment starts there. The
        // running time is the timestamp the frame was submitted with.
        let pts_ns = buffer.pts().map(|pts| {
            sample
                .segment()
                .and_then(|segment| segment.downcast_ref::<gst::ClockTime>())
                .and_then(|segment| segment.to_running_time(pts))
                .unwrap_or(pts)
        });
        if let Some(pts_ns) = pts_ns {
            // Everything pushed up to this picture has left the encoder.
            while self
                .in_flight
                .front()
                .is_some_and(|front| *front <= pts_ns.nseconds())
            {
                self.in_flight.pop_front();
            }
        }
        if unit.avcc.is_empty() {
            return Ok(());
        }
        let pts = pts_ns.map_or(self.last_dts.map_or(0, |dts| dts + 1), ns_to_ticks);
        let duration = buffer
            .duration()
            .map(ns_to_ticks)
            .filter(|duration| *duration > 0)
            .unwrap_or(self.frame_ticks);
        self.raw.push(RawVideo {
            avcc: unit.avcc,
            idr: unit.idr,
            sps: unit.sps,
            pps: unit.pps,
            pts,
            duration,
        });
        Ok(())
    }

    /// Turns raw encoder output into packets.
    fn absorb(&mut self) {
        let raw = std::mem::take(&mut self.raw);
        for unit in raw {
            if let (Some(sps), Some(pps)) = (&unit.sps, &unit.pps)
                && !self.layout_matches(sps, pps)
            {
                // The probe stream and the live stream must agree: the
                // layout's avcC record describes every packet.
                self.fatal = Some("the encoder changed its parameter sets".to_owned());
                return;
            }
            // No B-frames: decode order is presentation order and dts == pts.
            let mut dts = unit.pts;
            if let Some(last) = self.last_dts
                && dts <= last
            {
                // Reordered output: the replay buffer would reject it; keep
                // the numbering valid and stop skipping.
                dts = last + 1;
                if let Some(skip) = &mut self.skip {
                    skip.seq.give_up("the encoder reorders pictures (B-frames)");
                }
            }
            self.last_dts = Some(dts);
            let mut avcc = unit.avcc;
            if let Some(skip) = &mut self.skip {
                let mut before = Vec::new();
                skip.seq.real_output(&mut avcc, unit.pts, dts, &mut before);
                self.ready.extend(before.into_iter().map(skip_packet));
            }
            self.ready.push_back(EncodedPacket {
                track: StreamLayout::VIDEO_TRACK,
                pts: unit.pts,
                dts,
                duration: unit.duration,
                keyframe: unit.idr,
                data: avcc.into(),
            });
        }
        if let Some(skip) = &mut self.skip {
            let mut ready = Vec::new();
            skip.seq.release_ready(&mut ready);
            self.ready.extend(ready.into_iter().map(skip_packet));
        }
    }

    fn layout_matches(&self, sps: &[u8], pps: &[u8]) -> bool {
        matches!(
            self.layout.tracks.first().map(|track| &track.codec),
            Some(CodecConfig::H264 { sps: s, pps: p, .. }) if s == sps && p == pps
        )
    }

    // -- input side ---------------------------------------------------------

    /// Queues `sample` (BGRx/BGRA, system memory or DMA-BUF) for encoding.
    /// `sample_time`/`duration` are 100 ns ticks on the session timeline.
    /// Never blocks: returns `Dropped` when [`MAX_IN_FLIGHT`] frames are
    /// already inside the pipeline. A dropped frame is not staged. The sample
    /// is kept (a reference, no copy) as the repeat source until the next
    /// frame, so a capture buffer pool must have one buffer to spare.
    pub fn submit(
        &mut self,
        sample: &gst::Sample,
        sample_time: i64,
        duration: i64,
    ) -> Result<SubmitOutcome, EncoderError> {
        let force_key = self.schedule.plan_real();
        let outcome = self.queue(Some(sample), sample_time, duration, force_key)?;
        if outcome == SubmitOutcome::Submitted {
            self.schedule.commit_real(force_key);
        }
        Ok(outcome)
    }

    /// [`Self::submit`] for tightly packed BGRA bytes (`width * height * 4`).
    /// Copies the bytes; meant for tests and tools.
    pub fn submit_bgra(
        &mut self,
        bgra: &[u8],
        (width, height): (u32, u32),
        sample_time: i64,
        duration: i64,
    ) -> Result<SubmitOutcome, EncoderError> {
        let sample = bgra_sample(bgra, (width, height), self.fps())?;
        self.submit(&sample, sample_time, duration)
    }

    fn fps(&self) -> u32 {
        (TICKS_PER_SECOND / self.frame_ticks.max(1)) as u32
    }

    /// Makes `sample` the staged frame without encoding it, so
    /// [`Self::submit_repeat`] can start from it.
    pub fn stage(&mut self, sample: &gst::Sample) {
        self.last = Some(sample.clone());
    }

    /// `true` once a frame was staged (submitted or [`Self::stage`]d).
    pub fn has_frame(&self) -> bool {
        self.last.is_some()
    }

    /// Fills a slot with the most recently staged frame again (static scene
    /// fill). Same outcomes as [`Self::submit`]; an error when nothing was
    /// staged yet.
    ///
    /// Normally no encoder work happens: the slot becomes an all-skip P
    /// picture built in software (see [`crate::codecs::skip`]) that decodes to
    /// exactly the previous picture. The frame goes through the hardware
    /// again when the stream does not allow that (unsupported parameter sets,
    /// the first pictures, a keyframe that is due, the POC run limit) or
    /// [`SKIP_REPEATS_ENV`] turned it off.
    pub fn submit_repeat(
        &mut self,
        sample_time: i64,
        duration: i64,
    ) -> Result<SubmitOutcome, EncoderError> {
        if !self.has_frame() {
            return Err(EncoderError::UnsupportedFormat("no frame to repeat".into()));
        }
        let (can_skip, max_run) = self
            .skip
            .as_ref()
            .map_or((false, 0), |skip| (skip.seq.ready(), skip.max_run));
        let force_key = match self.schedule.plan_repeat(can_skip, max_run) {
            RepeatPlan::Skip => {
                // Keep the output flowing, then queue the slot.
                self.pump()?;
                self.schedule.commit_skip();
                if let Some(skip) = &mut self.skip {
                    skip.seq.submit_skip(sample_time, duration);
                }
                self.absorb();
                return Ok(SubmitOutcome::Submitted);
            }
            RepeatPlan::Encode { force_key } => force_key,
        };
        let outcome = self.queue(None, sample_time, duration, force_key)?;
        if outcome == SubmitOutcome::Submitted {
            self.encoded_repeats += 1;
            self.schedule.commit_real(force_key);
        }
        Ok(outcome)
    }

    /// Makes the next picture the encoder produces (a real frame or the
    /// hardware encode of a repeat) an IDR picture, so a new buffer or a
    /// footage join after a pause starts on a keyframe. Nothing is skipped
    /// before it and the 2 s cadence counts from it.
    pub fn request_keyframe(&mut self) {
        self.schedule.request_key();
    }

    fn queue(
        &mut self,
        source: Option<&gst::Sample>,
        sample_time: i64,
        duration: i64,
        force_key: bool,
    ) -> Result<SubmitOutcome, EncoderError> {
        if self.finished {
            return Err(gst_error("the encoder was finished"));
        }
        let pts = ticks_to_ns(sample_time)?;
        let duration = ticks_to_ns(duration.max(1))?;
        self.pump()?;
        if self.in_flight.len() >= self.max_in_flight {
            return Ok(SubmitOutcome::Dropped);
        }
        let sample = match source {
            Some(sample) => sample.clone(),
            None => self
                .last
                .clone()
                .ok_or_else(|| EncoderError::UnsupportedFormat("no frame to repeat".into()))?,
        };
        let frame = sample
            .buffer()
            .ok_or_else(|| gst_error("sample without a buffer"))?;
        if let Some(caps) = sample.caps() {
            // The pipeline runs at the configured rate, whatever the source
            // calls its own (a screen cast says 0/1, "variable"; a test
            // source its own rate): `vapostproc` cannot change the rate and
            // the encoder's caps filter names it.
            let caps = with_framerate(caps, self.fps());
            if caps != self.caps {
                self.gst.src.set_caps(Some(&caps));
                self.caps = caps;
            }
        }
        // A shallow copy shares the memory; the caller's buffer keeps its
        // own timestamps.
        let mut buffer = frame.copy();
        {
            let buffer = buffer.get_mut().ok_or_else(|| gst_error("shared buffer"))?;
            buffer.set_pts(pts);
            buffer.set_dts(None);
            buffer.set_duration(duration);
        }
        if force_key {
            self.force_keyframe_at(pts);
        }
        self.gst.src.push_buffer(buffer).map_err(|flow| {
            self.gst
                .error()
                .unwrap_or_else(|| gst_error(format!("cannot queue a frame: {flow:?}")))
        })?;
        self.in_flight.push_back(pts.nseconds());
        if let Some(skip) = &mut self.skip {
            skip.seq.submit_real(ns_to_ticks(pts));
        }
        if source.is_some() {
            self.last = Some(sample);
        }
        self.submitted += 1;
        Ok(SubmitOutcome::Submitted)
    }

    /// Asks the encoder for an IDR picture on the first frame whose time is
    /// `pts` or later (`GstForceKeyUnit`, upstream event).
    fn force_keyframe_at(&mut self, pts: gst::ClockTime) {
        self.key_events = self.key_events.wrapping_add(1);
        let event = gst_video::UpstreamForceKeyUnitEvent::builder()
            .running_time(pts)
            .all_headers(true)
            .count(self.key_events)
            .build();
        // Best effort: an encoder without the event keeps its own GOP rhythm.
        let _ = self.gst.encoder.send_event(event);
    }

    /// Non-blocking: appends every packet available now to `out`.
    pub fn poll(&mut self, out: &mut Vec<EncodedPacket>) -> Result<(), EncoderError> {
        self.pump()?;
        out.extend(self.ready.drain(..));
        Ok(())
    }

    /// Drains the encoder (wait bounded by 2 s) and appends the remaining
    /// packets to `out`.
    pub fn finish(mut self, out: &mut Vec<EncodedPacket>) -> Result<(), EncoderError> {
        self.finished = true;
        let _ = self.gst.src.end_of_stream();
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while Instant::now() < deadline {
            match self
                .gst
                .sink
                .try_pull_sample(gst::ClockTime::from_mseconds(5))
            {
                Some(sample) => self.convert(&sample)?,
                None if self.gst.sink.is_eos() => break,
                None => {}
            }
        }
        self.absorb();
        if let Some(skip) = &mut self.skip {
            let mut rest = Vec::new();
            skip.seq.release_all(&mut rest);
            self.ready.extend(rest.into_iter().map(skip_packet));
        }
        out.extend(self.ready.drain(..));
        Ok(())
    }
}

/// `caps` with `framerate` set to `fps/1` (every structure).
fn with_framerate(caps: &gst::CapsRef, fps: u32) -> gst::Caps {
    let mut caps = caps.to_owned();
    for structure in caps.make_mut().iter_mut() {
        structure.set("framerate", gst::Fraction::new(fps as i32, 1));
    }
    caps
}

/// A `gst::Sample` of tightly packed BGRA bytes.
fn bgra_sample(
    bgra: &[u8],
    (width, height): (u32, u32),
    fps: u32,
) -> Result<gst::Sample, EncoderError> {
    let expected = u64::from(width) * u64::from(height) * 4;
    if width == 0 || height == 0 || bgra.len() as u64 != expected {
        return Err(EncoderError::UnsupportedFormat(format!(
            "a {width}x{height} BGRA frame of {} bytes",
            bgra.len()
        )));
    }
    Ok(gst::Sample::builder()
        .buffer(&gst::Buffer::from_slice(bgra.to_vec()))
        .caps(&raw_caps("BGRA", width, height, fps)?)
        .build())
}

/// Encodes one black frame in a throw-away pipeline and returns the SPS and
/// PPS of its IDR picture.
fn probe(
    candidate: &Candidate,
    config: &EncoderConfig,
    tuning: &H264Tuning,
    detail: &str,
) -> Result<(Vec<u8>, Vec<u8>), EncoderError> {
    let pipeline = Pipeline::build(candidate, config, tuning)?;
    let size = u64::from(config.input_width) * u64::from(config.input_height) * 4;
    let mut buffer = gst::Buffer::from_slice(vec![0u8; size as usize]);
    {
        let buffer = buffer.get_mut().ok_or_else(|| gst_error("shared buffer"))?;
        buffer.set_pts(gst::ClockTime::ZERO);
        buffer.set_duration(gst::ClockTime::from_nseconds(
            1_000_000_000 / u64::from(config.fps.max(1)),
        ));
    }
    pipeline
        .src
        .push_buffer(buffer)
        .map_err(|flow| gst_error(format!("cannot queue the probe frame: {flow:?}")))?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(error) = pipeline.error() {
            return Err(match error {
                EncoderError::UnsupportedFormat(_) => {
                    EncoderError::UnsupportedFormat(detail.to_owned())
                }
                other => other,
            });
        }
        let Some(sample) = pipeline
            .sink
            .try_pull_sample(gst::ClockTime::from_mseconds(20))
        else {
            continue;
        };
        let Some(buffer) = sample.buffer() else {
            continue;
        };
        let map = buffer.map_readable().map_err(gst_error)?;
        let unit = annexb_to_avcc(map.as_slice());
        if let (Some(sps), Some(pps)) = (unit.sps, unit.pps) {
            return Ok((sps, pps));
        }
        return Err(gst_error("the encoder wrote no parameter sets"));
    }
    Err(gst_error(
        "the encoder produced no output for the probe frame",
    ))
}

#[cfg(test)]
mod tests;
