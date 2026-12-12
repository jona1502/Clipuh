//! Live tests of the PipeWire engine. They need a running PipeWire daemon
//! (and `pactl`, `pw-play`), so they are `#[ignore]`d in CI:
//!
//! `cargo test -p clipper-audio --test linux_capture -- --ignored --test-threads=1`
//!
//! The tests are silent: every tone goes to a private null sink that is
//! loaded for the test and unloaded afterwards, and the player refuses to
//! fall back to another device. Nothing is routed to the real output, the
//! default devices are never changed and no desktop service is touched. The
//! one exception to "private" is the microphone test, which only reads the
//! default input.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use clipper_audio::linux::{
    AudioCapture, DefaultDeviceWatcher, Finished, capabilities, list_audio_applications,
    list_devices, monotonic_now_ticks, query_default_devices,
};
use clipper_audio::routing;
use clipper_audio::{
    AudioConfig, AudioEvent, AudioSelection, DeviceFlow, MicrophoneChoice, ProcessTarget,
    SAMPLE_RATE, SourceRequest, SourceRequestKind, TICKS_PER_SECOND, TrackContent,
};

const TONE_AMPLITUDE: f32 = 0.3;

/// A null sink that is unloaded when dropped.
struct NullSink {
    module: String,
    name: String,
}

impl NullSink {
    fn load(name: &str) -> Self {
        let out = Command::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                &format!("sink_name={name}"),
                "sink_properties=device.description=ClipuhTest",
            ])
            .output()
            .expect("pactl runs");
        assert!(out.status.success(), "load-module failed: {out:?}");
        let module = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let sink = Self {
            module,
            name: name.to_owned(),
        };
        // The sink must be visible before anything plays to it.
        let deadline = Instant::now() + Duration::from_secs(3);
        while !list_devices(DeviceFlow::Render)
            .unwrap()
            .iter()
            .any(|d| d.id == name)
        {
            assert!(Instant::now() < deadline, "null sink did not appear");
            std::thread::sleep(Duration::from_millis(50));
        }
        sink
    }
}

impl Drop for NullSink {
    fn drop(&mut self) {
        let _ = Command::new("pactl")
            .args(["unload-module", &self.module])
            .status();
    }
}

/// A player process that is stopped when dropped.
struct Player(Child);

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A 440 Hz stereo f32 WAV of `seconds`.
fn tone_file(seconds: u32) -> PathBuf {
    let path = std::env::temp_dir().join(format!("clipuh-tone-{}.wav", std::process::id()));
    let frames = SAMPLE_RATE * seconds;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + frames * 8).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&3u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    bytes.extend_from_slice(&(SAMPLE_RATE * 8).to_le_bytes());
    bytes.extend_from_slice(&8u16.to_le_bytes());
    bytes.extend_from_slice(&32u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(frames * 8).to_le_bytes());
    for i in 0..frames {
        let phase = 2.0 * std::f32::consts::PI * 440.0 * i as f32 / SAMPLE_RATE as f32;
        let sample = (phase.sin() * TONE_AMPLITUDE).to_le_bytes();
        bytes.extend_from_slice(&sample);
        bytes.extend_from_slice(&sample);
    }
    std::fs::write(&path, bytes).expect("write tone");
    path
}

/// Plays the tone to the null sink `sink` (never anywhere else).
fn play(sink: &NullSink, wav: &Path) -> Player {
    let child = Command::new("pw-play")
        .arg("--target")
        .arg(&sink.name)
        .arg("-P")
        .arg("{ node.dont-fallback=true node.dont-reconnect=true }")
        .arg(wav)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("pw-play runs");
    Player(child)
}

fn app(id: u32, exe: &str) -> SourceRequest {
    SourceRequest {
        id,
        kind: SourceRequestKind::Process(ProcessTarget::Executable(exe.into())),
    }
}

fn desktop(id: u32, device: &str) -> SourceRequest {
    SourceRequest {
        id,
        kind: SourceRequestKind::Desktop {
            device: Some(device.into()),
        },
    }
}

fn capture(sources: Vec<SourceRequest>) -> AudioCapture {
    let plan = routing::plan(&AudioSelection { sources }, capabilities());
    AudioCapture::start_plan(&plan, AudioConfig::default(), None).expect("starts")
}

#[derive(Default, Debug)]
struct TrackStats {
    packets: usize,
    frames: u64,
    peak: f32,
    /// Largest |timestamp - end of the previous packet| of one stream, ticks.
    max_gap_ticks: i64,
    first_ts: Option<i64>,
    last_end: i64,
    /// Frames with |sample| above 0.05 (audible content).
    loud_frames: u64,
}

/// Reads the capture for `duration` and returns the stats per track.
fn run_for(capture: &mut AudioCapture, duration: Duration, tracks: usize) -> Vec<TrackStats> {
    let mut stats: Vec<TrackStats> = (0..tracks).map(|_| TrackStats::default()).collect();
    let mut ends: Vec<Option<(u64, i64)>> = vec![None; tracks * 64];
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        capture.read_frames(|frame| {
            let s = &mut stats[frame.track];
            let frames = frame.frames() as u64;
            s.packets += 1;
            s.frames += frames;
            s.first_ts.get_or_insert(frame.timestamp);
            for sample in frame.samples {
                s.peak = s.peak.max(sample.abs());
            }
            s.loud_frames += frame
                .samples
                .chunks(usize::from(frame.channels))
                .filter(|f| f.iter().any(|v| v.abs() > 0.05))
                .count() as u64;
            let slot = frame.track * 64 + (frame.input % 64) as usize;
            if let Some((input, end)) = ends[slot]
                && input == frame.input
            {
                s.max_gap_ticks = s.max_gap_ticks.max((frame.timestamp - end).abs());
            }
            let end = frame.timestamp + frames as i64 * TICKS_PER_SECOND / i64::from(SAMPLE_RATE);
            ends[slot] = Some((frame.input, end));
            s.last_end = s.last_end.max(end);
        });
        std::thread::sleep(Duration::from_millis(10));
    }
    stats
}

fn wait_event(rx: &Receiver<AudioEvent>, wanted: impl Fn(&AudioEvent) -> bool) -> AudioEvent {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(event) if wanted(&event) => return event,
            Ok(_) => {}
            Err(_) => panic!("expected event did not arrive"),
        }
    }
}

#[test]
#[ignore = "needs PipeWire"]
fn desktop_monitor_captures_the_tone_with_monotonic_timestamps() {
    let sink = NullSink::load("clipuh_test_monitor");
    let wav = tone_file(12);
    let _player = play(&sink, &wav);
    std::thread::sleep(Duration::from_millis(300));
    let mut capture = capture(vec![desktop(1, &sink.name)]);
    assert_eq!(capture.tracks()[0].content, TrackContent::DesktopFull);
    let started = capture.started_at();
    wait_event(capture.events(), |e| {
        matches!(e, AudioEvent::TrackStarted { track: 0 })
    });
    let stats = run_for(&mut capture, Duration::from_millis(2500), 1);
    let s = &stats[0];
    let now = monotonic_now_ticks();
    println!(
        "monitor: {s:?}, now - last end = {} ticks",
        now - s.last_end
    );
    assert!(
        s.frames > u64::from(SAMPLE_RATE) * 2,
        "only {} frames in 2.5 s",
        s.frames
    );
    assert!(
        (TONE_AMPLITUDE * 0.9..TONE_AMPLITUDE * 1.2).contains(&s.peak),
        "peak {}",
        s.peak
    );
    assert!(
        s.first_ts.unwrap() >= started,
        "first packet predates start"
    );
    // Packets of one stream chain without gaps (2 ms is the mixer's bound).
    assert!(s.max_gap_ticks < 20_000, "gap {} ticks", s.max_gap_ticks);
    // The newest packet ended recently (no more than the headroom the
    // recorder keeps, 80 ms, plus a quantum) and not in the future.
    let behind = now - s.last_end;
    assert!(behind > -50_000 && behind < 1_500_000, "behind {behind}");
    let levels = capture.levels(0);
    println!("levels {levels:?}");
    assert!(!capture.track_failed(0));
    let summary = capture.stop();
    assert!(summary.frames[0] > 0 || summary.frames.is_empty());
}

#[test]
#[ignore = "needs PipeWire"]
fn an_application_and_the_desktop_without_it_never_overlap() {
    let sink = NullSink::load("clipuh_test_disjoint");
    let wav = tone_file(12);
    let _player = play(&sink, &wav);
    std::thread::sleep(Duration::from_millis(300));
    let mut capture = capture(vec![app(1, "pw-cat"), desktop(2, &sink.name)]);
    assert_eq!(capture.tracks().len(), 2);
    assert!(matches!(
        capture.tracks()[1].content,
        TrackContent::DesktopExcluding(_)
    ));
    let stats = run_for(&mut capture, Duration::from_millis(2500), 2);
    println!("app: {:?}\nrest: {:?}", stats[0], stats[1]);
    assert!(
        (TONE_AMPLITUDE * 0.9..TONE_AMPLITUDE * 1.2).contains(&stats[0].peak),
        "app peak {}",
        stats[0].peak
    );
    assert!(stats[0].frames > u64::from(SAMPLE_RATE) * 2);
    assert_eq!(stats[1].loud_frames, 0, "the tone leaked into the desktop");
    assert_eq!(capture.input_count(0), 1);
    assert!(capture.capped(0).is_empty() && capture.unseparable(1).is_empty());
    assert!(!capture.had_source_failure());
    capture.stop();
}

#[test]
#[ignore = "needs PipeWire"]
fn the_desktop_remainder_switches_when_the_excluded_app_starts() {
    let sink = NullSink::load("clipuh_test_switch");
    let wav = tone_file(12);
    let mut capture = capture(vec![app(1, "pw-cat"), desktop(2, &sink.name)]);
    // Nothing plays: the application is not running, the desktop is the
    // monitor and quiet.
    let lost = wait_event(capture.events(), |e| {
        matches!(e, AudioEvent::SourceLost { track: 0, .. })
    });
    println!("{lost:?}");
    assert!(!capture.track_failed(0), "an idle app is not a device loss");
    let before = run_for(&mut capture, Duration::from_millis(500), 2);
    assert_eq!(before[1].loud_frames, 0);
    let _player = play(&sink, &wav);
    wait_event(capture.events(), |e| {
        matches!(e, AudioEvent::TrackStarted { track: 0 })
    });
    let after = run_for(&mut capture, Duration::from_millis(2500), 2);
    println!("app: {:?}\nrest: {:?}", after[0], after[1]);
    assert!(after[0].peak > TONE_AMPLITUDE * 0.9);
    // Leak while switching from the monitor to the composed streams: bounded
    // by the time the daemon needs to announce the stream (documented).
    let leak_ms = after[1].loud_frames * 1000 / u64::from(SAMPLE_RATE);
    println!("leak into the desktop: {leak_ms} ms");
    assert!(leak_ms < 200, "{leak_ms} ms of the excluded app leaked");
    capture.stop();
}

#[test]
#[ignore = "needs PipeWire"]
fn removing_a_track_finishes_it_and_stop_is_prompt() {
    let sink = NullSink::load("clipuh_test_remove");
    let wav = tone_file(12);
    let _player = play(&sink, &wav);
    let mut capture = capture(vec![desktop(1, &sink.name)]);
    run_for(&mut capture, Duration::from_millis(700), 1);
    assert!(capture.remove_track(0));
    assert!(!capture.remove_track(0));
    let mut finished = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !finished.contains(&Finished::Track(0)) {
        assert!(
            Instant::now() < deadline,
            "track never finished: {finished:?}"
        );
        capture.read_frames(|_| {});
        finished.extend(capture.take_finished());
        std::thread::sleep(Duration::from_millis(10));
    }
    let begin = Instant::now();
    capture.stop();
    assert!(begin.elapsed() < Duration::from_secs(2));
}

#[test]
#[ignore = "needs PipeWire"]
fn a_missing_device_is_a_latched_device_loss() {
    let capture = capture(vec![desktop(1, "clipuh-no-such-device")]);
    let event = wait_event(capture.events(), |e| {
        matches!(e, AudioEvent::SourceLost { .. })
    });
    println!("{event:?}");
    assert!(capture.track_failed(0));
    assert!(capture.had_source_failure());
    capture.stop();
}

#[test]
#[ignore = "needs PipeWire and a default input"]
fn the_default_microphone_delivers_packets() {
    let inputs = list_devices(DeviceFlow::Capture).unwrap();
    if inputs.is_empty() {
        println!("no input device: nothing to test");
        return;
    }
    let mut capture = capture(vec![SourceRequest {
        id: 1,
        kind: SourceRequestKind::Microphone(MicrophoneChoice::Default),
    }]);
    println!("mic track: {:?}", capture.tracks()[0]);
    wait_event(capture.events(), |e| {
        matches!(e, AudioEvent::TrackStarted { .. })
    });
    let stats = run_for(&mut capture, Duration::from_millis(1500), 1);
    println!("mic: {:?}", stats[0]);
    assert!(stats[0].packets > 10);
    assert!(stats[0].max_gap_ticks < 20_000);
    capture.stop();
}

#[test]
#[ignore = "needs PipeWire"]
fn enumeration_finds_devices_applications_and_defaults() {
    let sink = NullSink::load("clipuh_test_list");
    let wav = tone_file(12);
    let _player = play(&sink, &wav);
    std::thread::sleep(Duration::from_millis(500));
    let outputs = list_devices(DeviceFlow::Render).unwrap();
    assert!(outputs.iter().any(|d| d.id == sink.name && !d.is_default));
    assert_eq!(outputs.iter().filter(|d| d.is_default).count(), 1);
    assert!(outputs.iter().all(|d| d.channels > 0 && d.sample_rate > 0));
    let inputs = list_devices(DeviceFlow::Capture).unwrap();
    assert!(inputs.iter().all(|d| d.flow == DeviceFlow::Capture));
    let defaults = query_default_devices();
    assert_eq!(
        defaults.render,
        outputs.iter().find(|d| d.is_default).map(|d| d.id.clone())
    );
    let apps = list_audio_applications().unwrap();
    for a in &apps {
        println!("app: {a:?}");
    }
    let tone = apps
        .iter()
        .find(|a| a.executable.eq_ignore_ascii_case("pw-cat"))
        .expect("the test player is listed");
    assert!(tone.playing);
    assert!(tone.pid.is_some());
    assert!(capabilities().process_loopback);
}

#[test]
#[ignore = "needs PipeWire"]
fn the_default_watcher_publishes_the_current_defaults() {
    let (wake, wakes) = std::sync::mpsc::sync_channel(1);
    let watcher = DefaultDeviceWatcher::start(wake).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let update = loop {
        if let Some(update) = watcher.latest(0) {
            break update;
        }
        assert!(Instant::now() < deadline, "nothing published");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(wakes.try_recv().is_ok());
    let queried = query_default_devices();
    let resolved = update.known.resolve(&Default::default());
    assert_eq!(resolved, queried);
    let begin = Instant::now();
    drop(watcher);
    assert!(begin.elapsed() < Duration::from_secs(1));
}
