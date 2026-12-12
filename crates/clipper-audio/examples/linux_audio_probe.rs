//! Linux counterpart of `audio_smoke`: lists what PipeWire offers and shows
//! live levels.
//!
//! `linux_audio_probe [seconds=0] [--desktop[=sink]] [--mic] [--app exe]...`
//!
//! Without a source it only lists devices, applications and defaults. With
//! sources it captures for `seconds` and prints one level line per track
//! every 250 ms. Nothing is played or written.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("linux_audio_probe only runs on Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    use std::time::{Duration, Instant};

    use clipper_audio::linux::{
        AudioCapture, capabilities, list_audio_applications, list_devices, query_default_devices,
    };
    use clipper_audio::{
        AudioConfig, AudioSelection, DeviceFlow, MicrophoneChoice, ProcessTarget, SourceRequest,
        SourceRequestKind, routing,
    };

    println!("capabilities: {:?}", capabilities());
    println!("defaults: {:?}", query_default_devices());
    for flow in [DeviceFlow::Render, DeviceFlow::Capture] {
        match list_devices(flow) {
            Ok(devices) => devices.iter().for_each(|d| println!("{flow:?}: {d:?}")),
            Err(error) => eprintln!("{flow:?}: {error}"),
        }
    }
    match list_audio_applications() {
        Ok(apps) => apps.iter().for_each(|a| println!("app: {a:?}")),
        Err(error) => eprintln!("applications: {error}"),
    }

    let mut args = std::env::args().skip(1);
    let mut seconds = 0u64;
    let mut sources = Vec::new();
    while let Some(arg) = args.next() {
        let id = sources.len() as u32 + 1;
        let kind = if let Some(rest) = arg.strip_prefix("--desktop") {
            SourceRequestKind::Desktop {
                device: rest.strip_prefix('=').map(str::to_owned),
            }
        } else if arg == "--mic" {
            SourceRequestKind::Microphone(MicrophoneChoice::Default)
        } else if arg == "--app" {
            let exe = args.next().expect("--app needs an executable");
            SourceRequestKind::Process(ProcessTarget::Executable(exe))
        } else if let Ok(n) = arg.parse() {
            seconds = n;
            continue;
        } else {
            eprintln!("unknown argument {arg}");
            std::process::exit(2);
        };
        sources.push(SourceRequest { id, kind });
    }
    if sources.is_empty() || seconds == 0 {
        return;
    }
    let plan = routing::plan(&AudioSelection { sources }, capabilities());
    let mut capture = match AudioCapture::start_plan(&plan, AudioConfig::default(), None) {
        Ok(capture) => capture,
        Err(error) => {
            eprintln!("start: {error}");
            std::process::exit(1);
        }
    };
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        capture.read_frames(|_| {});
        while let Ok(event) = capture.events().try_recv() {
            println!("event: {event:?}");
        }
        for track in capture.tracks() {
            let levels = capture.levels(track.index);
            println!(
                "{:>2} {:<28} peak {:.3} rms {:.3} streams {}",
                track.index,
                track.content.label(),
                levels.peak,
                levels.rms,
                capture.input_count(track.index)
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    println!("summary: {:?}", capture.stop());
}
