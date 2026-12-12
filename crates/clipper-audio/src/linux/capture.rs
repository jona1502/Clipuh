//! One PipeWire capture stream feeding one ring.
//!
//! The stream is created on the loop thread. Its `process` callback runs on
//! PipeWire's real-time data thread (`RT_PROCESS`): it converts the buffer to
//! interleaved f32, stamps it, writes it into the lock-free ring and stores
//! the levels. It takes no lock, allocates nothing after the first packet and
//! never blocks; the only thing it can do beyond atomics is `try_send` the
//! consumer wake-up, like the WASAPI capture threads.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::Instant;

use pipewire as pw;
use pw::core::CoreRc;
use pw::properties::PropertiesBox;
use pw::spa;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};

use super::clock::{StampChain, monotonic_now_ticks, ns_to_ticks};
use super::levels::LevelCell;
use super::plan::SourceKey;
use crate::mix;
use crate::ring::{AudioProducer, PacketHeader, RingStats};
use crate::timeline::frames_to_ticks;
use crate::types::{AudioLevels, FrameFlags, SAMPLE_RATE};

/// `SPA_CHUNK_FLAG_EMPTY`: the data is silence and need not be read.
const CHUNK_FLAG_EMPTY: i32 = 1 << 1;

/// Without a packet for this long the published levels fall back to zero.
pub(crate) const LEVEL_IDLE_NS: i64 = 200_000_000;

/// Where a capture stream stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CaptureState {
    /// Connecting or negotiating.
    Starting,
    /// Linked and ready; data flows whenever the source is active.
    Ready,
    Error(String),
}

/// What the real-time callback shares with the loop thread.
#[derive(Debug, Default)]
pub(crate) struct CaptureShared {
    /// `CLOCK_MONOTONIC` ns of the last packet; 0 before the first.
    pub last_packet_ns: AtomicI64,
}

struct Data {
    producer: AudioProducer,
    levels: Arc<LevelCell>,
    shared: Arc<CaptureShared>,
    wake: Option<SyncSender<()>>,
    channels: usize,
    scratch: Vec<f32>,
    chain: StampChain,
}

/// What `start` needs to know about the stream to create.
pub(crate) struct CaptureSpec {
    pub key: SourceKey,
    /// Serial of the node to capture (`target.object`).
    pub target: u64,
    /// Capture the monitor of a sink (`stream.capture.sink`).
    pub monitor: bool,
    /// Do not keep the node alive: the link follows its activity. Right for
    /// sinks and application streams, wrong for a microphone.
    pub passive: bool,
    pub channels: u16,
    pub label: String,
    pub name: String,
}

/// A started capture stream. Dropping it destroys the stream, which drops
/// the ring producer and so finishes the consumer's ring.
pub(crate) struct Capture {
    pub key: SourceKey,
    pub ring_key: u64,
    pub label: String,
    pub state: CaptureState,
    pub started: Instant,
    pub shared: Arc<CaptureShared>,
    pub stats: Arc<RingStats>,
    /// Frames of `stats.dropped_frames` already reported.
    pub reported_dropped: u64,
    // The listener goes first: it must not outlive the stream it listens to.
    _listener: StreamListener<Data>,
    stream: StreamRc,
}

fn position(channels: u16) -> [u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize] {
    let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    match channels {
        1 => position[0] = spa::sys::SPA_AUDIO_CHANNEL_MONO,
        _ => {
            position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        }
    }
    position
}

/// The one format the stream accepts: interleaved f32 at 48 kHz. The stream's
/// adapter converts rate, layout and channel count from whatever the node
/// produces, so no resampling happens in Rust.
fn format_param(channels: u16) -> Result<Vec<u8>, String> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(u32::from(channels));
    info.set_position(position(channels));
    let object = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("format pod: {e}"))
}

/// Starts a capture. `notify` is called (on the loop thread) whenever the
/// stream state changes, with the ring key and the new state.
pub(crate) fn start(
    core: &CoreRc,
    spec: &CaptureSpec,
    ring_key: u64,
    producer: AudioProducer,
    levels: Arc<LevelCell>,
    wake: Option<SyncSender<()>>,
    notify: impl Fn(u64, CaptureState) + 'static,
) -> Result<Capture, String> {
    let mut props = PropertiesBox::new();
    props.insert(*pw::keys::MEDIA_TYPE, "Audio");
    props.insert(*pw::keys::MEDIA_CATEGORY, "Capture");
    props.insert(*pw::keys::APP_NAME, "Clipuh");
    props.insert(*pw::keys::NODE_NAME, spec.name.as_str());
    props.insert(*pw::keys::NODE_DESCRIPTION, "Clipuh audio capture");
    props.insert("target.object", spec.target.to_string());
    // The capture goes exactly where it was told: never to another device
    // when the target goes away, and never re-linked by the session manager.
    props.insert("node.dont-reconnect", "true");
    props.insert("node.dont-fallback", "true");
    if spec.monitor {
        props.insert("stream.capture.sink", "true");
    }
    if spec.passive {
        props.insert("node.passive", "true");
    }
    let stream = StreamRc::new(core.clone(), &spec.name, props)
        .map_err(|e| format!("create capture stream: {e}"))?;
    let channels = spec.channels.clamp(1, 2);
    let shared = Arc::new(CaptureShared::default());
    let stats = Arc::clone(producer.stats());
    let data = Data {
        producer,
        levels,
        shared: Arc::clone(&shared),
        wake,
        channels: usize::from(channels),
        scratch: Vec::with_capacity(8192 * usize::from(channels)),
        chain: StampChain::default(),
    };
    let listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(move |_stream, _data, _old, new| {
            notify(
                ring_key,
                match new {
                    StreamState::Paused | StreamState::Streaming => CaptureState::Ready,
                    StreamState::Error(message) => CaptureState::Error(message),
                    StreamState::Unconnected | StreamState::Connecting => CaptureState::Starting,
                },
            );
        })
        .process(on_process)
        .register()
        .map_err(|e| format!("register stream listener: {e}"))?;
    let bytes = format_param(channels)?;
    let pod = spa::pod::Pod::from_bytes(&bytes).ok_or("invalid format pod")?;
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            StreamFlags::AUTOCONNECT
                | StreamFlags::MAP_BUFFERS
                | StreamFlags::RT_PROCESS
                | StreamFlags::DONT_RECONNECT,
            &mut [pod],
        )
        .map_err(|e| format!("connect capture stream: {e}"))?;
    Ok(Capture {
        key: spec.key,
        ring_key,
        label: spec.label.clone(),
        state: CaptureState::Starting,
        started: Instant::now(),
        shared,
        stats,
        reported_dropped: 0,
        _listener: listener,
        stream,
    })
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Disconnecting synchronizes with the real-time thread: afterwards
        // the `process` callback can no longer run, so the listener (and
        // the ring producer in its data) may be dropped.
        let _ = self.stream.disconnect();
    }
}

/// Measured time of the first sample of a packet, in ticks: the cycle's time
/// minus the packet's duration. The device's input latency is not subtracted:
/// it is not known for every node, and a timestamp older than the packet's
/// arrival by more than the consumer's jitter headroom would drop the audio
/// as late.
pub(crate) fn first_sample_ticks(now_ns: i64, frames: u32) -> i64 {
    ns_to_ticks(now_ns) - frames_to_ticks(i64::from(frames))
}

/// Interleaved little-endian f32 bytes into `out` (cleared first).
fn decode(bytes: &[u8], out: &mut Vec<f32>) {
    out.clear();
    out.extend(
        bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
    );
}

fn on_process(stream: &pw::stream::Stream, data: &mut Data) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let Some(block) = buffer.datas_mut().first_mut() else {
        return;
    };
    let chunk = block.chunk();
    let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
    let empty = chunk.flags().bits() & CHUNK_FLAG_EMPTY != 0;
    let Some(bytes) = block.data() else {
        return;
    };
    let end = offset.saturating_add(size).min(bytes.len());
    if offset >= end {
        return;
    }
    let bytes = &bytes[offset..end];
    let frame_bytes = 4 * data.channels;
    let frames = u32::try_from(bytes.len() / frame_bytes).unwrap_or(0);
    if frames == 0 {
        return;
    }
    let now_ns = stream
        .time()
        .map(|t| t.now())
        .unwrap_or_else(|_| monotonic_now_ticks() * 100);
    let (timestamp, discontinuity) = data.chain.stamp(first_sample_ticks(now_ns, frames), frames);
    let header = PacketHeader {
        timestamp,
        frames,
        flags: FrameFlags {
            silent: empty,
            discontinuity,
        },
    };
    data.shared.last_packet_ns.store(now_ns, Ordering::Relaxed);
    if empty {
        data.levels.store(AudioLevels::default());
        data.producer.push(header, None);
    } else {
        decode(&bytes[..frames as usize * frame_bytes], &mut data.scratch);
        data.levels.store(mix::measure(&data.scratch));
        data.producer.push(header, Some(&data.scratch));
    }
    if let Some(wake) = &data.wake {
        let _ = wake.try_send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn little_endian_bytes_become_samples() {
        let mut out = vec![9.0];
        let bytes: Vec<u8> = [0.5f32, -1.0, 0.25]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        decode(&bytes, &mut out);
        assert_eq!(out, vec![0.5, -1.0, 0.25]);
        decode(&bytes[..7], &mut out);
        assert_eq!(out, vec![0.5], "a partial sample is ignored");
    }

    #[test]
    fn a_packet_is_stamped_at_its_start() {
        // 1024 frames = 21.333 ms = 213_333 ticks before the cycle time.
        assert_eq!(
            first_sample_ticks(10_000_000_000, 1024),
            100_000_000 - 213_333
        );
    }

    #[test]
    fn the_format_pod_serializes() {
        assert!(format_param(2).unwrap().len() > 32);
        assert!(format_param(1).unwrap().len() > 32);
    }
}
