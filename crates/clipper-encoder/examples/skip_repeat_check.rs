//! Feeds a scripted moving/static pattern through the production
//! `PacketEncoder` and writes the result as an MP4, to check skip pictures
//! for repeated slots (`crates/clipper-encoder/src/codecs/skip.rs`).
//!
//! Usage:
//!   cargo run --release -p clipper-encoder --example skip_repeat_check -- \
//!     out=clip.mp4 [pattern=move:60,static:600,move:30,static:900] [fps=60] \
//!     [profile=quality] [skip=1] [size=1920x1080] [dump=slots.txt] [detail=last.bgra]
//!
//! `move:N` submits N changing frames, `static:N` fills N slots with
//! `submit_repeat` (the production path of a static scene). `skip=0` turns the
//! skip pictures off (hardware repeats, the old behaviour). The slot list in
//! `dump` has one line per slot: `slot kind` with kind `real`, `skip` or
//! `repeat` (a repeat that went through the encoder), for pixel checks
//! against the decoded clip (`scripts/perf/skip_check.py`).
//!
//! `detail=<file>` replaces the moving blocks with a scrolling high-detail
//! texture (hard to encode, so refinement of a static picture would show) and
//! writes the last frame, which every static slot repeats, as raw BGRA.
//!
//! Prints the packet statistics, keyframe distances and the encoder time
//! spent (wall clock of the submit loop; not GPU utilisation).
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use clipper_core::recording::QualityProfile;
    use clipper_encoder::backends::media_foundation::{
        EncoderConfig, MediaFoundation, SubmitOutcome,
    };
    use clipper_encoder::backends::packet_encoder::PacketEncoder;
    use clipper_platform::windows::{ComApartment, D3DContext};
    use clipper_replay::export::{ExportJob, export_clip};
    use clipper_replay::hybrid::{ReplayBuffer, ReplayConfig};
    use clipper_replay::{EncodedPacket, TICKS_PER_SECOND};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::core::Interface;

    let mut out = None::<String>;
    let mut pattern = "move:60,static:600,move:30,static:900".to_owned();
    let mut fps = 60u32;
    let mut profile = QualityProfile::Quality;
    let mut skip = true;
    let mut size = (1920u32, 1080u32);
    let mut dump = None::<String>;
    let mut realtime = false;
    let mut detail = None::<String>;
    for arg in std::env::args().skip(1) {
        let (key, value) = arg.split_once('=').ok_or("arguments are key=value")?;
        match key {
            "out" => out = Some(value.to_owned()),
            "pattern" => pattern = value.to_owned(),
            "fps" => fps = value.parse()?,
            "skip" => skip = value != "0",
            "dump" => dump = Some(value.to_owned()),
            "realtime" => realtime = value != "0",
            "detail" => detail = Some(value.to_owned()),
            "size" => {
                let (w, h) = value.split_once('x').ok_or("size=WxH")?;
                size = (w.parse()?, h.parse()?);
            }
            "profile" => {
                profile = match value {
                    "performance" => QualityProfile::Performance,
                    "balanced" => QualityProfile::Balanced,
                    "quality" => QualityProfile::Quality,
                    _ => return Err("profile=performance|balanced|quality".into()),
                }
            }
            _ => return Err(format!("unknown argument {key}").into()),
        }
    }
    let mut script: Vec<(bool, u32)> = Vec::new();
    for part in pattern.split(',') {
        let (kind, count) = part.split_once(':').ok_or("pattern=move:N,static:N,...")?;
        script.push((
            match kind {
                "move" => true,
                "static" => false,
                _ => return Err("pattern parts are move:N or static:N".into()),
            },
            count.parse()?,
        ));
    }
    let total: u32 = script.iter().map(|(_, n)| n).sum();

    let _com = ComApartment::init_multithreaded()?;
    let mf = MediaFoundation::start()?;
    let d3d = D3DContext::new()?;
    let config = EncoderConfig {
        input_width: size.0,
        input_height: size.1,
        output_width: size.0,
        output_height: size.1,
        fps,
        bitrate_mbps: 16,
        profile,
    };
    let mut encoder = PacketEncoder::create(&mf, &d3d, &config, 0)?;
    encoder.set_skip_repeats(skip);
    println!(
        "encoder: {}  {}x{} @{fps} {profile:?}  skip={skip}  slots={total}",
        encoder.name(),
        size.0,
        size.1
    );
    println!(
        "skip pictures: {}",
        encoder
            .skip_unavailable_reason()
            .map_or("available".to_owned(), |why| format!("not used: {why}"))
    );

    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    let mut view = None;
    // SAFETY: valid device, descriptor and out-pointers.
    unsafe {
        d3d.device()
            .CreateTexture2D(&desc, None, Some(&mut texture))?;
        d3d.device().CreateRenderTargetView(
            texture.as_ref().ok_or("texture")?,
            None,
            Some(&mut view),
        )?;
    }
    let texture = texture.ok_or("texture")?;
    let view: ID3D11RenderTargetView = view.ok_or("view")?;
    let context1: Option<ID3D11DeviceContext1> = d3d.context().cast().ok();

    let frame = TICKS_PER_SECOND / i64::from(fps);
    let mut packets: Vec<EncodedPacket> = Vec::new();
    let mut kinds: Vec<&'static str> = Vec::new();
    let mut motion_step = 0u32;
    let mut last_image: Vec<u8> = Vec::new();
    let started = Instant::now();
    let mut slot = 0u32;
    for (moving, count) in script {
        for _ in 0..count {
            let time = i64::from(slot) * frame;
            if (moving || slot == 0) && detail.is_some() {
                // Scrolling texture: detail everywhere, new content per frame.
                let image = texture_frame(size, motion_step * 3);
                // SAFETY: the buffer holds `size.1` rows of `4 * size.0` bytes.
                unsafe {
                    d3d.context().UpdateSubresource(
                        &texture,
                        0,
                        None,
                        image.as_ptr().cast(),
                        size.0 * 4,
                        0,
                    );
                }
                motion_step += 1;
                last_image = image;
                while encoder.submit(&texture, size, time, frame)? == SubmitOutcome::Dropped {
                    encoder.poll(&mut packets)?;
                    std::thread::sleep(Duration::from_micros(200));
                }
                kinds.push("real");
            } else if moving || slot == 0 {
                // A changing scene: gradient plus moving blocks with detail.
                let t = (motion_step % 90) as f32 / 90.0;
                // SAFETY: valid view on the shared device; rects lie inside
                // the target.
                unsafe {
                    d3d.context()
                        .ClearRenderTargetView(&view, &[t, 0.2, 1.0 - t, 1.0]);
                    if let Some(context) = &context1 {
                        for block in 0..12u32 {
                            let x = ((motion_step * (3 + block * 2) + block * 97) % (size.0 - 120))
                                as i32;
                            let y =
                                ((motion_step * (2 + block) + block * 61) % (size.1 - 120)) as i32;
                            let rect = RECT {
                                left: x,
                                top: y,
                                right: x + 120,
                                bottom: y + 120,
                            };
                            let color = [(block as f32) / 12.0, 1.0 - t, t, 1.0];
                            context.ClearView(&view, &color, Some(&[rect]));
                        }
                    }
                }
                motion_step += 1;
                while encoder.submit(&texture, size, time, frame)? == SubmitOutcome::Dropped {
                    encoder.poll(&mut packets)?;
                    std::thread::sleep(Duration::from_micros(200));
                }
                kinds.push("real");
            } else {
                while encoder.submit_repeat(time, frame)? == SubmitOutcome::Dropped {
                    encoder.poll(&mut packets)?;
                    std::thread::sleep(Duration::from_micros(200));
                }
                // Told apart from the packets once they are out.
                kinds.push("repeat");
            }
            encoder.poll(&mut packets)?;
            if realtime {
                let due = started
                    + Duration::from_nanos((u64::from(slot) + 1) * 1_000_000_000 / u64::from(fps));
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
            }
            slot += 1;
        }
    }
    let layout = encoder.layout().ok_or("layout never became known")?;
    let stats = encoder.skip_stats();
    let note = encoder.skip_unavailable_reason();
    encoder.finish(&mut packets)?;
    let elapsed = started.elapsed();

    let video: Vec<&EncodedPacket> = packets.iter().filter(|p| p.track == 0).collect();
    let bytes: usize = video.iter().map(|p| p.data.len()).sum();
    // A skip picture is a tiny non-reference slice (NAL header 0x01).
    let is_skip = |p: &EncodedPacket| p.data.len() < 64 && p.data.get(4) == Some(&0x01);
    let skip_packets = video.iter().filter(|p| is_skip(p)).count();
    for packet in &video {
        let index = (packet.pts / frame) as usize;
        if is_skip(packet) && kinds.get(index) == Some(&"repeat") {
            kinds[index] = "skip";
        }
    }
    let keys: Vec<f64> = video
        .iter()
        .filter(|p| p.keyframe)
        .map(|p| p.pts as f64 / TICKS_PER_SECOND as f64)
        .collect();
    println!(
        "video packets {} (expected {total}), {bytes} bytes",
        video.len()
    );
    println!(
        "skip pictures {skip_packets}; stats {stats:?}; reason {note:?}; slots real {} skip {} repeat {}",
        kinds.iter().filter(|k| **k == "real").count(),
        kinds.iter().filter(|k| **k == "skip").count(),
        kinds.iter().filter(|k| **k == "repeat").count(),
    );
    let gaps: Vec<String> = keys
        .windows(2)
        .map(|w| format!("{:.3}", w[1] - w[0]))
        .collect();
    println!("keyframes at {keys:.3?}\nkeyframe gaps {gaps:?}");
    let mut regular = true;
    for (index, p) in video.iter().enumerate() {
        regular &= p.pts == index as i64 * frame && p.dts <= p.pts;
    }
    for pair in video.windows(2) {
        regular &= pair[1].dts > pair[0].dts;
    }
    println!("pts on the slot grid and dts increasing: {regular}");
    println!("wall {:.2} s for {total} slots", elapsed.as_secs_f64());

    if let Some(path) = detail {
        std::fs::write(path, &last_image)?;
    }
    if let Some(path) = dump {
        let text: String = kinds
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{i} {k}\n"))
            .collect();
        std::fs::write(path, text)?;
    }
    if let Some(path) = out {
        let seconds = u64::from(total / fps) + 10;
        let mut buffer = ReplayBuffer::new(
            ReplayConfig {
                duration: Duration::from_secs(seconds),
                memory_limit_bytes: 256 << 20,
                disk: None,
            },
            layout,
        )?;
        for packet in packets {
            buffer.push(EncodedPacket {
                data: Arc::clone(&packet.data),
                ..packet
            })?;
        }
        let snapshot = buffer.snapshot(Duration::from_secs(seconds))?;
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

/// BGRA frame of a scrolled texture with fine structure, noise and edges.
#[cfg(windows)]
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

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows only");
}
