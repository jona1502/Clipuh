//! End-to-end runs of the Linux worker with a synthetic frame source (no
//! portal dialog) and a silent audio track, validated with `ffprobe` and
//! `ffmpeg`. Ignored by default: they need a VA-API H.264 encoder, GStreamer
//! with an AAC encoder, PipeWire and the ffmpeg tools, and take seconds.
//!
//! `cargo test -p clipper-recorder --lib linux_e2e -- --ignored --test-threads=1`

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use clipper_core::recording::{
    AudioSourceTarget, CaptureSource, NoiseGateSettings, QualityProfile, RecorderCommand,
    RecorderEvent, RecorderHandle, RecordingAudioOptions, RecordingAudioSource, RecordingOptions,
    ReplayOptions, SourceKind,
};

use crate::Recorder;
use crate::linux_test_source::SyntheticSource;
use crate::linux_worker::test_hook;

/// The hook is process wide: one end-to-end test at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

const SIZE: (u32, u32) = (1280, 720);

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("clipuh-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn source() -> CaptureSource {
    CaptureSource {
        kind: SourceKind::Monitor,
        id: 0,
        name: "synthetic".into(),
        width: SIZE.0,
        height: SIZE.1,
    }
}

/// Audio that is silent whatever the machine plays: an application that does
/// not run keeps its track and renders silence.
fn silent_audio() -> RecordingAudioOptions {
    RecordingAudioOptions {
        sources: vec![RecordingAudioSource {
            id: 1,
            target: AudioSourceTarget::Application("clipuh-e2e-silent-app".into()),
            gain_percent: 100,
            noise_gate: NoiseGateSettings::default(),
        }],
        separate_tracks: false,
    }
}

fn recording_options(output: &Path) -> RecordingOptions {
    RecordingOptions {
        audio: silent_audio(),
        width: SIZE.0,
        height: SIZE.1,
        fps: 60,
        bitrate_mbps: 8,
        profile: QualityProfile::Balanced,
        output_directory: output.to_path_buf(),
        capture_token: None,
    }
}

/// Waits for an event the predicate picks, failing after `timeout`.
fn wait_for<T>(
    handle: &RecorderHandle,
    timeout: Duration,
    mut pick: impl FnMut(RecorderEvent) -> Option<T>,
) -> T {
    let events = handle.events();
    let deadline = Instant::now() + timeout;
    loop {
        while let Ok(event) = events.try_recv() {
            if let Some(found) = pick(event) {
                return found;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for an event");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Keeps the event queue drained for `duration`.
fn drain_for(handle: &RecorderHandle, duration: Duration) {
    let events = handle.events();
    let end = Instant::now() + duration;
    while Instant::now() < end {
        while let Ok(event) = events.try_recv() {
            if let RecorderEvent::ReplayStopped { error: Some(error) } = event {
                panic!("replay stopped: {error}");
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[derive(Debug)]
struct Stream {
    kind: String,
    codec: String,
    duration: f64,
}

fn ffprobe_streams(path: &Path) -> Vec<Stream> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries"])
        .arg("stream=codec_type,codec_name,duration")
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("ffprobe is installed");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let mut parts = line.split(',');
            // csv order follows the stream's own field order: codec_name,
            // codec_type, duration.
            let codec = parts.next().unwrap().to_owned();
            let kind = parts.next().unwrap().to_owned();
            let duration = parts.next().unwrap().parse().unwrap_or(f64::NAN);
            Stream {
                kind,
                codec,
                duration,
            }
        })
        .collect()
}

/// Per stream (in file order) the `(pts, dts)` of every packet in seconds.
fn ffprobe_packets(path: &Path) -> Vec<Vec<(f64, f64)>> {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries"])
        .arg("packet=stream_index,pts_time,dts_time")
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("ffprobe is installed");
    assert!(output.status.success(), "{output:?}");
    let mut streams: Vec<Vec<(f64, f64)>> = Vec::new();
    for line in String::from_utf8(output.stdout).unwrap().lines() {
        let mut parts = line.split(',');
        let index: usize = parts.next().unwrap().parse().unwrap();
        let pts: f64 = parts.next().unwrap().parse().unwrap();
        let dts: f64 = parts.next().unwrap().parse().unwrap();
        if streams.len() <= index {
            streams.resize(index + 1, Vec::new());
        }
        streams[index].push((pts, dts));
    }
    streams
}

/// Checks one clip: H.264 + AAC, decodable, equal stream durations, strictly
/// increasing timestamps; returns the video duration.
fn validate(path: &Path) -> f64 {
    let streams = ffprobe_streams(path);
    println!("ffprobe streams: {streams:?}");
    let video: Vec<_> = streams.iter().filter(|s| s.kind == "video").collect();
    let audio: Vec<_> = streams.iter().filter(|s| s.kind == "audio").collect();
    assert_eq!(video.len(), 1, "{streams:?}");
    assert_eq!(video[0].codec, "h264");
    assert!(!audio.is_empty(), "no audio track: {streams:?}");
    for track in &audio {
        assert_eq!(track.codec, "aac");
        assert!(
            (track.duration - video[0].duration).abs() <= 0.1,
            "audio {} s vs video {} s",
            track.duration,
            video[0].duration
        );
    }
    for (index, packets) in ffprobe_packets(path).iter().enumerate() {
        assert!(!packets.is_empty(), "stream {index} has no packets");
        for pair in packets.windows(2) {
            assert!(pair[1].1 > pair[0].1, "stream {index} dts not increasing");
        }
        // No B-frames: presentation order is decode order.
        if index == 0 {
            for pair in packets.windows(2) {
                assert!(pair[1].0 > pair[0].0, "video pts not increasing");
            }
        }
        println!(
            "stream {index}: {} packets, first {:.3} last {:.3}",
            packets.len(),
            packets[0].0,
            packets[packets.len() - 1].0
        );
    }
    let decode = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg is installed");
    assert!(
        decode.status.success() && decode.stderr.is_empty(),
        "decode errors: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
    video[0].duration
}

#[test]
#[ignore = "needs VA-API, GStreamer AAC, PipeWire and ffmpeg; runs a 5 s replay"]
fn linux_e2e_replay_saves_a_valid_clip() {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let clips = scratch("replay-clips");
    let cache = scratch("replay-cache");
    // A 30 fps source under a 60 fps encoder: every other slot is a repeat.
    test_hook::install(Box::new(|| Box::new(SyntheticSource::new(SIZE, 30))));
    let recorder = Recorder::spawn(16, 256).unwrap();
    let handle = recorder.handle();
    handle
        .send(RecorderCommand::StartReplay {
            source: source(),
            options: ReplayOptions {
                recording: recording_options(&clips),
                duration: Duration::from_secs(30),
                memory_limit_bytes: 64 << 20,
                cache_directory: Some(cache.clone()),
                disk_limit_bytes: 1 << 30,
                games: Default::default(),
            },
        })
        .unwrap();
    let encoder = wait_for(&handle, Duration::from_secs(60), |event| match event {
        RecorderEvent::ReplayStarted { encoder } => Some(encoder),
        RecorderEvent::ReplayStopped { error } => panic!("replay did not start: {error:?}"),
        _ => None,
    });
    println!("replay encoder: {encoder}");
    drain_for(&handle, Duration::from_secs(5));

    handle.send(RecorderCommand::SaveReplay).unwrap();
    let (path, duration) = wait_for(&handle, Duration::from_secs(30), |event| match event {
        RecorderEvent::ReplaySaved { path, duration } => Some((path, duration)),
        RecorderEvent::ReplaySaveFailed { message } => panic!("save failed: {message}"),
        _ => None,
    });
    println!("saved {} ({duration:?})", path.display());
    let video = validate(&path);
    assert!(
        (4.0..=7.0).contains(&video),
        "a clip of the 5 s the replay ran: {video}"
    );
    assert!(
        (video - duration.as_secs_f64()).abs() <= 0.1,
        "{video} vs {duration:?}"
    );

    handle.send(RecorderCommand::StopReplay).unwrap();
    wait_for(&handle, Duration::from_secs(10), |event| match event {
        RecorderEvent::ReplayStopped { error } => {
            assert_eq!(error, None);
            Some(())
        }
        _ => None,
    });
    drop(recorder);
    let _ = std::fs::remove_dir_all(&clips);
    let _ = std::fs::remove_dir_all(&cache);
}

#[test]
#[ignore = "needs VA-API, GStreamer AAC, PipeWire and ffmpeg; records 5 s"]
fn linux_e2e_manual_recording_writes_a_valid_mp4() {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let out = scratch("recording");
    test_hook::install(Box::new(|| Box::new(SyntheticSource::new(SIZE, 60))));
    let recorder = Recorder::spawn(16, 256).unwrap();
    let handle = recorder.handle();
    handle
        .send(RecorderCommand::StartRecording {
            source: source(),
            options: recording_options(&out),
        })
        .unwrap();
    let started = Instant::now();
    wait_for(&handle, Duration::from_secs(60), |event| match event {
        RecorderEvent::RecordingStarted { .. } => Some(()),
        RecorderEvent::RecordingFailed { message } => panic!("did not start: {message}"),
        _ => None,
    });
    drain_for(&handle, Duration::from_secs(5));
    handle.send(RecorderCommand::StopRecording).unwrap();
    let (path, stats) = wait_for(&handle, Duration::from_secs(60), |event| match event {
        RecorderEvent::RecordingFinished { path, stats, .. } => Some((path, stats)),
        RecorderEvent::RecordingFailed { message } => panic!("recording failed: {message}"),
        _ => None,
    });
    let wall = started.elapsed().as_secs_f64();
    println!("recorded {} in {wall:.2} s, {stats:?}", path.display());
    let video = validate(&path);
    assert!(
        (video - 5.0).abs() <= 1.0,
        "5 s recording came out as {video} s"
    );
    assert!(stats.frames_encoded >= 250, "{stats:?}");
    assert!(
        !out.join(crate::linux_session::RECORDING_CACHE_DIR).exists(),
        "the spill folder is cleaned up"
    );
    drop(recorder);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
#[ignore = "needs a running PipeWire; records 2 s of silence"]
fn linux_e2e_audio_test_writes_a_silent_wav() {
    let out = scratch("audio-test");
    let recorder = Recorder::spawn(16, 256).unwrap();
    let handle = recorder.handle();
    handle
        .send(RecorderCommand::StartAudioTest {
            options: silent_audio(),
            output_directory: out.clone(),
        })
        .unwrap();
    wait_for(&handle, Duration::from_secs(30), |event| match event {
        RecorderEvent::AudioTestStarted => Some(()),
        RecorderEvent::AudioTestFinished { error, .. } => panic!("did not start: {error:?}"),
        _ => None,
    });
    let mut levels = 0;
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        while let Ok(event) = handle.events().try_recv() {
            if matches!(event, RecorderEvent::AudioLevels(_)) {
                levels += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    handle.send(RecorderCommand::StopAudioTest).unwrap();
    let path = wait_for(&handle, Duration::from_secs(10), |event| match event {
        RecorderEvent::AudioTestFinished { path, error } => {
            assert_eq!(error, None);
            path
        }
        _ => None,
    });
    println!("{levels} level reports; wav {}", path.display());
    let wave = std::fs::read(&path).unwrap();
    assert_eq!(&wave[..4], b"RIFF");
    assert_eq!(&wave[8..12], b"WAVE");
    let data = u32::from_le_bytes(wave[40..44].try_into().unwrap()) as usize;
    assert_eq!(wave.len(), data + 44);
    let seconds = data as f64 / 192_000.0;
    assert!((1.0..=3.0).contains(&seconds), "{seconds} s of audio");
    assert!(wave[44..].iter().all(|byte| *byte == 0), "silent source");
    drop(recorder);
    let _ = std::fs::remove_dir_all(&out);
}
