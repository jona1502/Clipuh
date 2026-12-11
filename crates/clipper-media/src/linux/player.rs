//! Video playback for the clip editor on GStreamer.
//!
//! One pipeline per player: `filesrc ! decodebin3`, video through
//! `videoconvertscale` into a BGRA `appsink` (hardware decode via VA-API when
//! the `va` plugin offers it, software otherwise), every audio stream into the
//! `audiomixer` of [`AudioOutput`]. A dedicated control thread owns the
//! pipeline; GStreamer callbacks only forward into its mailbox.
//!
//! Same public API as the Windows player.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use clipper_editor::AudioTrack;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video::{self as gst_video, VideoFrameExt};

use super::audio_preview::AudioOutput;

/// One decoded preview frame: BGRA8, alpha 255, tightly packed rows.
#[derive(Debug)]
pub struct PlayerFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub position: Duration,
}

#[derive(Clone, Debug)]
pub enum PlayerEvent {
    /// Metadata ready. width/height are the source video size.
    Loaded {
        duration: Duration,
        width: u32,
        height: u32,
        has_audio: bool,
    },
    Frame(Arc<PlayerFrame>),
    /// Playback position, ~every 100 ms while playing and after each seek.
    Position(Duration),
    Playing(bool),
    Ended,
    Error(String),
    /// Nonfatal output-device or multitrack decode failure; video keeps playing.
    AudioError(String),
}

enum Cmd {
    Play,
    Pause,
    Seek(Duration),
    AudioTracks,
    Shutdown,
}

enum Msg {
    Cmd(Cmd),
    Bus(gst::Message),
    Frame(Arc<PlayerFrame>),
    /// A pad could not be wired up.
    Fatal(String),
}

pub struct Player {
    tx: mpsc::Sender<Msg>,
    events: async_channel::Sender<PlayerEvent>,
    thread: Option<JoinHandle<()>>,
    audio_tracks: Arc<Mutex<Option<Vec<AudioTrack>>>>,
}

impl Player {
    /// Spawns the player thread and starts loading `path` (paused).
    /// Failures arrive as `PlayerEvent::Error`.
    pub fn open(path: &Path, max_width: u32) -> (Player, async_channel::Receiver<PlayerEvent>) {
        let (etx, erx) = async_channel::bounded(16);
        let (tx, rx) = mpsc::channel();
        let path = path.to_path_buf();
        let audio_tracks = Arc::new(Mutex::new(None));
        let thread_tracks = audio_tracks.clone();
        let (thread_tx, thread_etx) = (tx.clone(), etx.clone());
        let thread = std::thread::Builder::new()
            .name("clip-player".into())
            .spawn(move || {
                if let Err(message) = run(
                    &path,
                    max_width,
                    &rx,
                    thread_tx,
                    &thread_etx,
                    &thread_tracks,
                ) {
                    let _ = thread_etx.send_blocking(PlayerEvent::Error(message));
                }
            })
            .ok();
        if thread.is_none() {
            let _ = etx.try_send(PlayerEvent::Error("The player could not start.".into()));
        }
        (
            Player {
                tx,
                events: etx,
                thread,
                audio_tracks,
            },
            erx,
        )
    }

    pub fn play(&self) {
        let _ = self.tx.send(Msg::Cmd(Cmd::Play));
    }

    /// Replaces the source-domain audio mix. Applied as soon as the streams
    /// exist, also when set before the player has loaded.
    pub fn set_audio_tracks(&self, tracks: Vec<AudioTrack>) {
        let notify = self
            .audio_tracks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(tracks)
            .is_none();
        // Gain gestures keep one latest snapshot and at most one wake.
        if notify {
            let _ = self.tx.send(Msg::Cmd(Cmd::AudioTracks));
        }
    }

    pub fn pause(&self) {
        let _ = self.tx.send(Msg::Cmd(Cmd::Pause));
    }

    /// Clamped to [0, duration]; an exact frame for the target is delivered
    /// even while paused. Rapid seeks coalesce to the latest target.
    pub fn seek(&self, position: Duration) {
        let _ = self.tx.send(Msg::Cmd(Cmd::Seek(position)));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Cmd(Cmd::Shutdown));
        // Unblocks a thread stuck in send_blocking on a full, unread channel.
        self.events.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Preview size: aspect kept, never upscaled, even dimensions, at least 2.
fn preview_size(src_w: u32, src_h: u32, max_w: u32) -> (u32, u32) {
    let even = |v: u32| (v & !1).max(2);
    let w = src_w.min(max_w).max(2);
    let h = (u64::from(src_h) * u64::from(w) / u64::from(src_w.max(1))) as u32;
    (even(w), even(h))
}

const SEEK_TIMEOUT: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(25);
const POSITION_EVERY: Duration = Duration::from_millis(100);

fn to_duration(time: gst::ClockTime) -> Duration {
    Duration::from_nanos(time.nseconds())
}

fn to_clock(time: Duration) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(u64::try_from(time.as_nanos()).unwrap_or(u64::MAX))
}

type Collection = Arc<Mutex<Option<gst::StreamCollection>>>;

/// Source video size, filled in when the video pad appears.
type SourceSize = Arc<Mutex<Option<(u32, u32)>>>;

fn run(
    path: &Path,
    max_width: u32,
    rx: &mpsc::Receiver<Msg>,
    tx: mpsc::Sender<Msg>,
    events: &async_channel::Sender<PlayerEvent>,
    pending_tracks: &Mutex<Option<Vec<AudioTrack>>>,
) -> Result<(), String> {
    super::init()?;
    let audio = Arc::new(AudioOutput::default());
    let size: SourceSize = Arc::default();
    let pipeline = build(path, max_width, &tx, &audio, &size)?;
    let bus = pipeline.bus().ok_or("The pipeline has no bus.")?;
    let bus_tx = tx.clone();
    bus.set_sync_handler(move |_, message| {
        let _ = bus_tx.send(Msg::Bus(message.clone()));
        gst::BusSyncReply::Drop
    });
    let guard = PipelineGuard(pipeline.clone(), bus);
    pipeline
        .set_state(gst::State::Paused)
        .map_err(|_| "The file could not be opened.".to_string())?;

    let send = |event: PlayerEvent| {
        events
            .send_blocking(event)
            .map_err(|_| "closed".to_string())
    };
    let mut tracks: Option<Vec<AudioTrack>> = None;
    let mut duration = Duration::ZERO;
    let mut loaded = false;
    let mut playing = false;
    let mut ended = false;
    let mut seeking: Option<Instant> = None;
    let mut queued_seek: Option<Duration> = None;
    let mut position = Duration::ZERO;
    let mut held_frame: Option<Arc<PlayerFrame>> = None;
    let mut last_report = Instant::now();

    let seek_to = |target: Duration| {
        pipeline
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                to_clock(target),
            )
            .is_ok()
    };

    loop {
        let message = match rx.recv_timeout(TICK) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match message {
            Some(Msg::Cmd(Cmd::Shutdown)) => break,
            Some(Msg::Fatal(error)) => return Err(error),
            Some(Msg::Cmd(Cmd::AudioTracks)) => {
                tracks = pending_tracks
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                audio.apply(tracks.as_deref(), position);
            }
            Some(Msg::Frame(frame)) => {
                if !loaded {
                    held_frame = Some(frame);
                } else if playing {
                    // A slow UI skips frames instead of building a backlog.
                    let _ = events.try_send(PlayerEvent::Frame(frame));
                } else {
                    send(PlayerEvent::Frame(frame)).map_err(|_| "closed".to_string())?;
                }
            }
            Some(Msg::Cmd(Cmd::Play)) if loaded => {
                if ended {
                    ended = false;
                    position = Duration::ZERO;
                    seeking = Some(Instant::now());
                    seek_to(position);
                }
                audio.apply(tracks.as_deref(), position);
                pipeline.set_state(gst::State::Playing).ok();
                playing = true;
                send(PlayerEvent::Playing(true))?;
            }
            Some(Msg::Cmd(Cmd::Pause)) => {
                if loaded {
                    pipeline.set_state(gst::State::Paused).ok();
                }
                if playing {
                    playing = false;
                    send(PlayerEvent::Playing(false))?;
                }
            }
            Some(Msg::Cmd(Cmd::Seek(target))) if loaded => {
                ended = false;
                let target = target.min(duration);
                position = target;
                if seeking.is_some() {
                    queued_seek = Some(target);
                } else {
                    seeking = Some(Instant::now());
                    if !seek_to(target) {
                        seeking = None;
                    }
                }
            }
            Some(Msg::Cmd(_)) => {}
            Some(Msg::Bus(message)) => {
                use gst::MessageView as V;
                match message.view() {
                    V::AsyncDone(_) if message.src() == Some(pipeline.upcast_ref()) => {
                        if !loaded {
                            let (w, h) = size
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .ok_or("This file can't be played: it has no usable video.")?;
                            duration = pipeline
                                .query_duration::<gst::ClockTime>()
                                .map(to_duration)
                                .ok_or("This file can't be played: unknown duration.")?;
                            loaded = true;
                            send(PlayerEvent::Loaded {
                                duration,
                                width: w,
                                height: h,
                                has_audio: audio.has_audio(),
                            })?;
                            audio.apply(tracks.as_deref(), position);
                            if let Some(frame) = held_frame.take() {
                                send(PlayerEvent::Frame(frame))?;
                            }
                        } else if seeking.take().is_some() {
                            if let Some(target) = queued_seek.take() {
                                seeking = Some(Instant::now());
                                if !seek_to(target) {
                                    seeking = None;
                                }
                            } else {
                                audio.apply(tracks.as_deref(), position);
                                send(PlayerEvent::Position(position))?;
                            }
                        }
                    }
                    V::Eos(_) => {
                        playing = false;
                        ended = true;
                        position = duration;
                        pipeline.set_state(gst::State::Paused).ok();
                        send(PlayerEvent::Playing(false))?;
                        send(PlayerEvent::Position(duration))?;
                        send(PlayerEvent::Ended)?;
                    }
                    V::Error(error) => {
                        let text = error.error().to_string();
                        if message.src().is_some_and(|src| audio.is_sink(src)) {
                            let _ = send(PlayerEvent::AudioError(text));
                        } else {
                            return Err(match error.debug() {
                                Some(debug) if !loaded => format!("{text} ({debug})"),
                                _ => text,
                            });
                        }
                    }
                    V::Warning(warning) if message.src().is_some_and(|src| audio.is_sink(src)) => {
                        let _ = send(PlayerEvent::AudioError(warning.error().to_string()));
                    }
                    _ => {}
                }
            }
            None => {}
        }
        if let Some(since) = seeking
            && since.elapsed() > SEEK_TIMEOUT
        {
            // A lost async-done must not wedge later seeks.
            seeking = None;
            queued_seek = None;
        }
        if playing && loaded && seeking.is_none() {
            if let Some(now) = pipeline.query_position::<gst::ClockTime>() {
                position = to_duration(now).min(duration);
            }
            audio.apply(tracks.as_deref(), position);
            if last_report.elapsed() >= POSITION_EVERY {
                last_report = Instant::now();
                let _ = events.try_send(PlayerEvent::Position(position));
            }
        }
    }
    drop(guard);
    Ok(())
}

/// Stops the pipeline on every exit path.
struct PipelineGuard(gst::Pipeline, gst::Bus);

impl Drop for PipelineGuard {
    fn drop(&mut self) {
        self.1.unset_sync_handler();
        let _ = self.0.set_state(gst::State::Null);
    }
}

fn make(factory: &str) -> Result<gst::Element, String> {
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|e| format!("GStreamer element {factory} is missing: {e}"))
}

fn build(
    path: &Path,
    max_width: u32,
    tx: &mpsc::Sender<Msg>,
    audio: &Arc<AudioOutput>,
    size: &SourceSize,
) -> Result<gst::Pipeline, String> {
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", path.to_string_lossy().as_ref())
        .build()
        .map_err(|e| e.to_string())?;
    let decode = make("decodebin3")?;
    pipeline
        .add_many([&src, &decode])
        .map_err(|e| e.to_string())?;
    src.link(&decode).map_err(|e| e.to_string())?;

    // Decode every audio stream (the editor mixes them) but only one video.
    let video_chosen = AtomicBool::new(false);
    let collection: Collection = Arc::default();
    let seen = collection.clone();
    decode.connect("select-stream", false, move |args| {
        if let Ok(found) = args[1].get::<gst::StreamCollection>() {
            *seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(found);
        }
        let stream = args[2].get::<gst::Stream>().ok();
        let wanted = match stream.map(|s| s.stream_type()) {
            Some(t) if t.contains(gst::StreamType::AUDIO) => true,
            Some(t) if t.contains(gst::StreamType::VIDEO) => {
                !video_chosen.swap(true, Ordering::SeqCst)
            }
            _ => false,
        };
        Some(i32::from(wanted).to_value())
    });

    let weak = pipeline.downgrade();
    let (tx, audio, size) = (tx.clone(), audio.clone(), size.clone());
    decode.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        if let Err(error) = wire(&pipeline, pad, max_width, &tx, &audio, &size, &collection) {
            let _ = tx.send(Msg::Fatal(error));
        }
    });
    Ok(pipeline)
}

/// Links one decoded pad: video to the BGRA appsink, audio to the mixer.
fn wire(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    max_width: u32,
    tx: &mpsc::Sender<Msg>,
    audio: &AudioOutput,
    size: &SourceSize,
    collection: &Collection,
) -> Result<(), String> {
    // The pad's own caps are still unfixed here; the stream collection
    // describes the stream (type, encoded size) and its container order.
    let id = pad.stream_id().ok_or("A stream has no id.")?;
    let (index, stream) = collection
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|collection| {
            collection
                .iter()
                .enumerate()
                .find(|(_, stream)| stream.stream_id().as_ref() == Some(&id))
        })
        .ok_or("A stream has no description.")?;
    let kind = stream.stream_type();
    if kind.contains(gst::StreamType::AUDIO) {
        // Index among all streams of the file, in container order.
        return audio.attach(pipeline, pad, index as u32);
    }
    if !kind.contains(gst::StreamType::VIDEO) {
        return Ok(());
    }
    let caps = stream.caps().ok_or("The video format is unknown.")?;
    let structure = caps.structure(0).ok_or("The video format is unknown.")?;
    let (Ok(w), Ok(h)) = (
        structure.get::<i32>("width"),
        structure.get::<i32>("height"),
    ) else {
        return Err(format!("The video size is unknown. {caps}"));
    };
    let (w, h) = (w.max(1) as u32, h.max(1) as u32);
    let mut slot = size.lock().unwrap_or_else(PoisonError::into_inner);
    if slot.is_some() {
        return Ok(());
    }
    *slot = Some((w, h));
    drop(slot);
    let (pw, ph) = preview_size(w, h, max_width);
    let convert = make("videoconvertscale")?;
    let filter = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", "BGRA")
                .field("width", pw as i32)
                .field("height", ph as i32)
                .build(),
        )
        .build()
        .map_err(|e| e.to_string())?;
    let sink = gst_app::AppSink::builder()
        .sync(true)
        .max_buffers(1)
        .enable_last_sample(false)
        .build();
    let (tp, ts) = (tx.clone(), tx.clone());
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_preroll(move |sink| {
                if let Some(frame) = sink.pull_preroll().ok().and_then(|s| frame_of(&s)) {
                    let _ = tp.send(Msg::Frame(Arc::new(frame)));
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .new_sample(move |sink| {
                if let Some(frame) = sink.pull_sample().ok().and_then(|s| frame_of(&s)) {
                    let _ = ts.send(Msg::Frame(Arc::new(frame)));
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    let sink = sink.upcast::<gst::Element>();
    pipeline
        .add_many([&convert, &filter, &sink])
        .map_err(|e| e.to_string())?;
    gst::Element::link_many([&convert, &filter, &sink]).map_err(|e| e.to_string())?;
    for element in [&sink, &filter, &convert] {
        element
            .sync_state_with_parent()
            .map_err(|e| e.to_string())?;
    }
    pad.link(&convert.static_pad("sink").ok_or("no sink pad")?)
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Copies a BGRA sample into a tightly packed frame.
fn frame_of(sample: &gst::Sample) -> Option<PlayerFrame> {
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let buffer = sample.buffer()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).ok()?;
    let (width, height) = (info.width() as usize, info.height() as usize);
    let stride = usize::try_from(frame.plane_stride()[0]).ok()?;
    let data = frame.plane_data(0).ok()?;
    let row = width * 4;
    let mut bgra = Vec::with_capacity(row * height);
    for y in 0..height {
        bgra.extend_from_slice(data.get(y * stride..y * stride + row)?);
    }
    // BGRA from a source without alpha can carry zeros; the UI expects 255.
    for pixel in bgra.chunks_exact_mut(4) {
        pixel[3] = 255;
    }
    let pts = buffer.pts()?;
    let stream_time = sample
        .segment()
        .and_then(|s| s.downcast_ref::<gst::ClockTime>())
        .and_then(|s| s.to_stream_time(pts))
        .unwrap_or(pts);
    Some(PlayerFrame {
        width: width as u32,
        height: height as u32,
        bgra,
        position: to_duration(stream_time),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_size_keeps_aspect_never_upscales_and_stays_even() {
        assert_eq!(preview_size(1920, 1080, 960), (960, 540));
        assert_eq!(preview_size(640, 360, 960), (640, 360));
        assert_eq!(preview_size(1001, 563, 501), (500, 280));
        assert_eq!(preview_size(1, 1, 960), (2, 2));
    }

    use std::process::Command;

    /// 6 s, 30 fps; luma ramps with time (Y = 40 t); audio 0 is 440 Hz,
    /// audio 1 is 880 Hz.
    fn test_clip(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("clip.mp4");
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "nullsrc=s=320x180:r=30:d=6,geq=lum='40*T':cb=128:cr=128",
            ])
            .args(["-f", "lavfi", "-i", "sine=f=440:r=48000:d=6"])
            .args(["-f", "lavfi", "-i", "sine=f=880:r=48000:d=6"])
            .args(["-map", "0:v", "-map", "1:a", "-map", "2:a"])
            .args([
                "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "60", "-c:a", "aac",
            ])
            .arg(&path)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        path
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("clipuh-player-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn next(events: &async_channel::Receiver<PlayerEvent>, secs: u64) -> Option<PlayerEvent> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            match events.try_recv() {
                Ok(PlayerEvent::Error(e)) => panic!("player error: {e}"),
                Ok(event) => return Some(event),
                Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        None
    }

    fn wait_loaded(events: &async_channel::Receiver<PlayerEvent>) -> (Duration, u32, u32, bool) {
        loop {
            if let PlayerEvent::Loaded {
                duration,
                width,
                height,
                has_audio,
            } = next(events, 10).expect("Loaded")
            {
                return (duration, width, height, has_audio);
            }
        }
    }

    fn gray(frame: &PlayerFrame) -> f64 {
        let mid = ((frame.height / 2 * frame.width + frame.width / 2) * 4) as usize;
        f64::from(frame.bgra[mid + 1])
    }

    fn expected_gray(t: f64) -> f64 {
        (40. * t - 16.) * 255. / 219.
    }

    #[test]
    #[ignore = "needs GStreamer, ffmpeg and (for audio) a default output"]
    fn loads_seeks_exactly_plays_and_ends() {
        let dir = temp_dir("seek");
        let clip = test_clip(&dir);
        let (player, events) = Player::open(&clip, 160);
        let (duration, w, h, has_audio) = wait_loaded(&events);
        assert!((duration.as_secs_f64() - 6.0).abs() < 0.1, "{duration:?}");
        assert_eq!((w, h, has_audio), (320, 180, true));
        // Initial preroll frame at 0, with preview scaling.
        let Some(PlayerEvent::Frame(f)) = next(&events, 5) else {
            panic!("first frame")
        };
        assert_eq!((f.width, f.height), (160, 90));

        for target in [2.5f64, 4.3, 0.7, 5.9, 3.0] {
            player.seek(Duration::from_secs_f64(target));
            let mut got_frame = None;
            let mut got_pos = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && !(got_frame.is_some() && got_pos) {
                match next(&events, 5).unwrap() {
                    PlayerEvent::Frame(f) => got_frame = Some(f),
                    PlayerEvent::Position(_) => got_pos = true,
                    _ => {}
                }
            }
            let f = got_frame.expect("frame after seek");
            assert!(got_pos, "position after seek");
            let err = (f.position.as_secs_f64() - target).abs();
            assert!(err < 0.035, "seek {target}: frame at {:?}", f.position);
            let g = gray(&f);
            assert!(
                (g - expected_gray(f.position.as_secs_f64())).abs() < 6.,
                "seek {target}: gray {g} at {:?}",
                f.position
            );
        }

        // Rapid scrubbing coalesces; the last target wins.
        for ms in (0..4000).step_by(50) {
            player.seek(Duration::from_millis(ms));
        }
        player.seek(Duration::from_millis(1200));
        let mut last = None;
        let quiet = Instant::now() + Duration::from_secs(2);
        while Instant::now() < quiet {
            if let Some(PlayerEvent::Frame(f)) = next(&events, 1) {
                last = Some(f.position);
            }
        }
        let last = last.unwrap().as_secs_f64();
        assert!((last - 1.2).abs() < 0.035, "{last}");

        // Real-time delivery rate while playing.
        player.seek(Duration::from_millis(500));
        std::thread::sleep(Duration::from_millis(300));
        while events.try_recv().is_ok() {}
        player.play();
        let start = Instant::now();
        let (mut frames, mut positions, mut playing) = (0u32, 0u32, false);
        let mut first_pos = None;
        let mut last_pos = Duration::ZERO;
        while start.elapsed() < Duration::from_secs(3) {
            match next(&events, 1) {
                Some(PlayerEvent::Frame(f)) => {
                    frames += 1;
                    first_pos.get_or_insert(f.position);
                    last_pos = f.position;
                }
                Some(PlayerEvent::Position(_)) => positions += 1,
                Some(PlayerEvent::Playing(true)) => playing = true,
                _ => {}
            }
        }
        let fps = f64::from(frames) / 3.0;
        println!("delivered {fps:.1} fps, {positions} position events");
        assert!(playing);
        assert!(fps > 27., "fps {fps}");
        assert!(positions >= 20, "positions {positions}");
        let advanced = (last_pos - first_pos.unwrap()).as_secs_f64();
        assert!((advanced - 3.0).abs() < 0.3, "advanced {advanced}");

        // Plays to the end: Playing(false), Position(duration), Ended.
        let mut ended = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !ended {
            ended = matches!(next(&events, 5), Some(PlayerEvent::Ended));
        }
        assert!(ended, "Ended");
        // Play after the end restarts from the beginning.
        player.play();
        let mut restarted = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !restarted {
            if let Some(PlayerEvent::Frame(f)) = next(&events, 3) {
                restarted = f.position < Duration::from_secs(1);
            }
        }
        assert!(restarted);
        drop(player);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "needs GStreamer, ffmpeg and a default output"]
    fn audio_tracks_before_and_after_load_and_drop_while_playing() {
        let dir = temp_dir("tracks");
        let clip = test_clip(&dir);
        let (player, events) = Player::open(&clip, 160);
        let mut tracks = vec![
            AudioTrack::new(1, "a".into(), 2, 48_000, Duration::from_secs(6)),
            AudioTrack::new(2, "b".into(), 2, 48_000, Duration::from_secs(6)),
        ];
        tracks[0].muted = true;
        player.set_audio_tracks(tracks.clone());
        wait_loaded(&events);
        player.play();
        std::thread::sleep(Duration::from_millis(800));
        for gain in 50..=150 {
            tracks[1].gain_percent = gain;
            player.set_audio_tracks(tracks.clone());
            std::thread::sleep(Duration::from_millis(2));
        }
        tracks[0].muted = false;
        tracks[1].segments.clear();
        player.set_audio_tracks(tracks);
        player.seek(Duration::from_millis(1250));
        std::thread::sleep(Duration::from_millis(800));
        let start = Instant::now();
        drop(player);
        assert!(start.elapsed() < Duration::from_secs(2), "drop is prompt");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Plays the clip for `CLIPUH_LISTEN_SECS` with the mix of
    /// `CLIPUH_LISTEN_MIX` (e.g. "1:100,2:0"); used with pw-record.
    #[test]
    #[ignore = "manual: records the default sink monitor"]
    fn play_mix_for_recording() {
        let dir = temp_dir("listen");
        let clip = test_clip(&dir);
        let (player, events) = Player::open(&clip, 160);
        let mix = std::env::var("CLIPUH_LISTEN_MIX").unwrap_or_else(|_| "1:100,2:100".into());
        let mut tracks: Vec<AudioTrack> = (1..=2)
            .map(|i| AudioTrack::new(i, "t".into(), 2, 48_000, Duration::from_secs(6)))
            .collect();
        for part in mix.split(',') {
            let (i, gain) = part.split_once(':').unwrap();
            let t = &mut tracks[i.parse::<usize>().unwrap() - 1];
            t.gain_percent = gain.parse().unwrap();
            t.muted = t.gain_percent == 0;
        }
        player.set_audio_tracks(tracks);
        wait_loaded(&events);
        player.play();
        let secs: u64 = std::env::var("CLIPUH_LISTEN_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(3);
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            let _ = next(&events, 1);
        }
    }
}
