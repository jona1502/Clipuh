//! Linux VA-API encoder benchmark and validation.
//!
//! Usage:
//!   cargo run --release -p clipper-encoder --example gst_vaapi_bench -- \
//!     [size=1920x1080] [fps=60] [seconds=10] [profile=quality] [base=16] \
//!     [pattern=move] [out=clip.mp4] [dmabuf=0]
//!
//! `pattern=move` submits only changing frames at the capture rate;
//! `pattern=repeat:60,static:120` style lists (`move:N` / `static:N`) go
//! through `submit_repeat` for the static parts (skip pictures).
//! Frames are generated up front (a loop of 90 textured frames), so the CPU
//! time printed is the encoder's (pipeline + driver + our glue).
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use clipper_core::recording::QualityProfile;
    use clipper_encoder::backends::gstreamer_vaapi::{EncoderConfig, PacketEncoder, SubmitOutcome};
    use clipper_replay::export::{ExportJob, export_clip};
    use clipper_replay::hybrid::{ReplayBuffer, ReplayConfig};
    use clipper_replay::{EncodedPacket, TICKS_PER_SECOND};

    let mut size = (1920u32, 1080u32);
    let mut fps = 60u32;
    let mut seconds = 10u32;
    let mut profile = QualityProfile::Quality;
    let mut base = 16u32;
    let mut pattern = None::<String>;
    let mut out = None::<String>;
    let mut dump = None::<String>;
    let mut paced = true;
    for arg in std::env::args().skip(1) {
        let (key, value) = arg.split_once('=').ok_or("arguments are key=value")?;
        match key {
            "size" => {
                let (w, h) = value.split_once('x').ok_or("size=WxH")?;
                size = (w.parse()?, h.parse()?);
            }
            "fps" => fps = value.parse()?,
            "seconds" => seconds = value.parse()?,
            "base" => base = value.parse()?,
            "profile" => {
                profile = match value {
                    "performance" => QualityProfile::Performance,
                    "balanced" => QualityProfile::Balanced,
                    _ => QualityProfile::Quality,
                }
            }
            "pattern" => pattern = Some(value.to_owned()),
            "out" => out = Some(value.to_owned()),
            "pace" => paced = value != "0",
            "dump" => dump = Some(value.to_owned()),
            _ => return Err(format!("unknown argument {key}").into()),
        }
    }
    // Slots: Some(frame index) = real frame, None = repeat.
    let mut slots: Vec<bool> = Vec::new();
    match &pattern {
        None => slots.resize((seconds * fps) as usize, true),
        Some(text) => {
            for part in text.split(',') {
                let (kind, count) = part.split_once(':').ok_or("pattern=move:N,static:N")?;
                let count: usize = count.parse()?;
                slots.extend(std::iter::repeat_n(kind == "move", count));
            }
        }
    }

    let config = EncoderConfig {
        input_width: size.0,
        input_height: size.1,
        output_width: size.0,
        output_height: size.1,
        fps,
        bitrate_mbps: base,
        profile,
    };
    let created = Instant::now();
    let mut encoder = PacketEncoder::create(&config)?;
    println!(
        "encoder: {} ({:?}); created in {:?}; skip: {:?}",
        encoder.name(),
        encoder.vendor(),
        created.elapsed(),
        encoder.skip_unavailable_reason()
    );
    if let Some(frames) = std::env::var("BENCH_IN_FLIGHT")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        encoder.set_max_in_flight(frames);
    }
    let layout = encoder.layout().ok_or("no layout")?;

    // `BENCH_SOLID=RRGGBB` encodes a flat color (color-space check).
    let textures: Vec<Vec<u8>> = match std::env::var("BENCH_SOLID") {
        Ok(hex) => {
            let rgb = u32::from_str_radix(&hex, 16)?;
            let pixel = [rgb as u8, (rgb >> 8) as u8, (rgb >> 16) as u8, 255];
            vec![pixel.repeat((size.0 * size.1) as usize)]
        }
        Err(_) => (0..90).map(|i| texture_frame(size, i * 7)).collect(),
    };
    let interval = TICKS_PER_SECOND / i64::from(fps);
    let period = Duration::from_nanos(1_000_000_000 / u64::from(fps));

    let mut packets: Vec<EncodedPacket> = Vec::new();
    let mut submit_at: Vec<Instant> = Vec::new();
    let mut latency: Vec<f64> = Vec::new();
    let (mut dropped, mut real) = (0u32, 0u32);
    let mut drops: Vec<usize> = Vec::new();
    let cpu_before = process_cpu();
    let gpu_samples = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u32>::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampler = {
        let (samples, stop) = (Arc::clone(&gpu_samples), Arc::clone(&stop));
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(busy) = gpu_busy() {
                    samples.lock().unwrap().push(busy);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    };
    let start = Instant::now();
    for (index, is_real) in slots.iter().enumerate() {
        let due = start + period * index as u32;
        while paced && Instant::now() < due {
            let mut batch = Vec::new();
            encoder.poll(&mut batch)?;
            record(
                &mut batch,
                &mut packets,
                &submit_at,
                start,
                &mut latency,
                interval,
            );
            std::thread::sleep(Duration::from_micros(500));
        }
        let time = index as i64 * interval;
        submit_at.push(Instant::now());
        let outcome = if *is_real {
            let frame = &textures[if std::env::var_os("BENCH_SAME").is_some() {
                0
            } else {
                real as usize % textures.len()
            }];
            real += 1;
            encoder.submit_bgra(frame, size, time, interval)?
        } else {
            encoder.submit_repeat(time, interval)?
        };
        if outcome == SubmitOutcome::Dropped {
            dropped += 1;
            drops.push(index);
        }
        let mut batch = Vec::new();
        encoder.poll(&mut batch)?;
        record(
            &mut batch,
            &mut packets,
            &submit_at,
            start,
            &mut latency,
            interval,
        );
    }
    let submit_wall = start.elapsed();
    let stats = encoder.skip_stats();
    let mut tail = Vec::new();
    encoder.finish(&mut tail)?;
    record(
        &mut tail,
        &mut packets,
        &submit_at,
        start,
        &mut latency,
        interval,
    );
    let cpu = process_cpu() - cpu_before;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sampler.join().ok();
    let wall = start.elapsed();

    let video: Vec<&EncodedPacket> = packets.iter().collect();
    let bytes: usize = video.iter().map(|p| p.data.len()).sum();
    let duration = slots.len() as f64 / f64::from(fps);
    let keys: Vec<usize> = video
        .iter()
        .enumerate()
        .filter(|(_, p)| p.keyframe)
        .map(|(i, _)| i)
        .collect();
    println!(
        "{}x{}@{fps} {:?} base {base} Mbit/s: {} slots, {} packets, {dropped} dropped",
        size.0,
        size.1,
        profile,
        slots.len(),
        video.len()
    );
    println!(
        "achieved {:.1} fps over {:.2} s (submit loop {:.2} s); bitrate {:.2} Mbit/s",
        video.len() as f64 / submit_wall.as_secs_f64(),
        wall.as_secs_f64(),
        submit_wall.as_secs_f64(),
        bytes as f64 * 8.0 / duration / 1e6
    );
    latency.sort_by(f64::total_cmp);
    if !latency.is_empty() {
        let pick = |q: f64| latency[((latency.len() - 1) as f64 * q) as usize];
        println!(
            "submit->packet latency ms: p50 {:.1} p95 {:.1} p99 {:.1} max {:.1}",
            pick(0.5),
            pick(0.95),
            pick(0.99),
            latency[latency.len() - 1]
        );
    }
    println!(
        "process CPU {:.2} s over {:.2} s wall = {:.1} % of one core ({:.1} % of the machine)",
        cpu,
        wall.as_secs_f64(),
        cpu / wall.as_secs_f64() * 100.0,
        cpu / wall.as_secs_f64() * 100.0 / std::thread::available_parallelism()?.get() as f64
    );
    let gpu = gpu_samples.lock().unwrap();
    if !gpu.is_empty() {
        println!(
            "gpu busy (gpu_busy_percent, 100 ms samples): mean {:.0} % max {} %",
            gpu.iter().sum::<u32>() as f64 / gpu.len() as f64,
            gpu.iter().max().unwrap()
        );
    }
    println!("keyframes at packets {keys:?}");
    println!("dropped slots {drops:?}");
    println!("skip stats: {stats:?}");
    if let Some(path) = dump {
        let text: String = video
            .iter()
            .enumerate()
            .map(|(i, p)| format!("{i} {} {} {}\n", p.pts, p.dts, p.data.len()))
            .collect();
        std::fs::write(path, text)?;
    }
    if let Some(path) = out {
        let secs = u64::from(seconds) + 60;
        let mut buffer = ReplayBuffer::new(
            ReplayConfig {
                duration: Duration::from_secs(secs),
                memory_limit_bytes: 512 << 20,
                disk: None,
            },
            layout,
        )?;
        for packet in packets {
            buffer.push(packet)?;
        }
        let snapshot = buffer.snapshot(Duration::from_secs(secs))?;
        let saved = export_clip(&ExportJob {
            snapshot,
            final_path: path.clone().into(),
        })?;
        println!(
            "wrote {path}: {:?} {} frames {} bytes",
            saved.duration, saved.video_frames, saved.bytes
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn record(
    batch: &mut Vec<clipper_replay::EncodedPacket>,
    packets: &mut Vec<clipper_replay::EncodedPacket>,
    submit_at: &[std::time::Instant],
    start: std::time::Instant,
    latency: &mut Vec<f64>,
    interval: i64,
) {
    for packet in batch.drain(..) {
        let slot = (packet.pts / interval) as usize;
        if let Some(at) = submit_at.get(slot) {
            latency.push((std::time::Instant::now() - *at).as_secs_f64() * 1000.0);
        }
        let _ = start;
        packets.push(packet);
    }
}

/// User + system CPU seconds of this process.
#[cfg(target_os = "linux")]
fn process_cpu() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .map_or("", |(_, rest)| rest)
        .split_whitespace()
        .collect();
    let ticks = |i: usize| {
        fields
            .get(i)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    (ticks(11) + ticks(12)) / 100.0
}

#[cfg(target_os = "linux")]
fn gpu_busy() -> Option<u32> {
    std::fs::read_to_string("/sys/class/drm/card1/device/gpu_busy_percent")
        .ok()
        .or_else(|| std::fs::read_to_string("/sys/class/drm/card0/device/gpu_busy_percent").ok())?
        .trim()
        .parse()
        .ok()
}

/// BGRA frame of a scrolled texture with fine structure, noise and edges.
#[cfg(target_os = "linux")]
fn texture_frame((width, height): (u32, u32), shift: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let u = x + shift;
            let mut hash = u.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA6B);
            hash ^= hash >> 15;
            hash = hash.wrapping_mul(0x2C1B_3C6D);
            let noise = ((hash >> 24) % 24) as f32 - 12.0;
            let base = 128.0
                + 60.0 * (u as f32 * 0.05).sin()
                + 50.0 * (y as f32 * 0.07 + u as f32 * 0.01).sin()
                + if (u / 32 + y / 32).is_multiple_of(2) {
                    30.0
                } else {
                    0.0
                };
            let value = (base + noise).clamp(0.0, 255.0) as u8;
            let tint = (u / 64 % 3) as u8 * 20;
            out.extend_from_slice(&[
                value.saturating_sub(tint),
                value,
                value.saturating_add(tint),
                255,
            ]);
        }
    }
    out
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Linux only");
}
