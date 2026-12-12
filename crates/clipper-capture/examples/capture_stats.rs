//! Captures the screen for N seconds through the portal and prints frame
//! rate, interval jitter, timestamp quality, CPU use and the negotiated
//! format.
//!
//! ```text
//! cargo run --release -p clipper-capture --example capture_stats -- [seconds] [--sysmem] [--max-fps N] [--window] [--keepalive MS] [--trace] [--encode-check]
//! ```
//!
//! The restore token is kept in `$XDG_STATE_HOME/clipuh/capture-example-token`
//! (or `~/.local/state/...`), so only the first run shows the share dialog.
//! Set `CLIPPER_CAPTURE_TOKEN_FILE` to use another file.

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("capture_stats is Linux only");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;

    use clipper_capture::linux::{
        CaptureOptions, CaptureSession, CaptureSignal, CaptureTarget, TICKS_PER_SECOND,
        monotonic_now_ticks,
    };

    fn token_path() -> PathBuf {
        if let Some(path) = std::env::var_os("CLIPPER_CAPTURE_TOKEN_FILE") {
            return PathBuf::from(path);
        }
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state"))
            })
            .unwrap_or_else(std::env::temp_dir);
        state.join("clipuh").join("capture-example-token")
    }

    /// utime + stime of this process in seconds.
    fn cpu_seconds() -> f64 {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        // Fields after the ")" of the command name; utime/stime are 14/15.
        let rest = stat.rsplit_once(')').map_or("", |(_, r)| r);
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let tick = |i: usize| {
            fields
                .get(i)
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0)
        };
        (tick(11) + tick(12)) / 100.0
    }

    /// Feeds the captured samples to `appsrc ! vapostproc ! vah264enc` to show
    /// they are usable by the encoder path, DMA-BUF included.
    struct EncodeProbe {
        pipeline: gst::Pipeline,
        src: gst_app::AppSrc,
        out: Arc<AtomicU64>,
        error: Arc<std::sync::Mutex<Option<String>>>,
        pushed: AtomicU64,
    }

    impl EncodeProbe {
        fn new(first: &gst::Sample) -> Option<Self> {
            let description = "appsrc name=src format=time is-live=true do-timestamp=false ! \
                 vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! vah264enc ! \
                 appsink name=out sync=false";
            let pipeline = gst::parse::launch(description)
                .ok()?
                .downcast::<gst::Pipeline>()
                .ok()?;
            let src = pipeline
                .by_name("src")?
                .downcast::<gst_app::AppSrc>()
                .ok()?;
            src.set_caps(first.caps_owned().as_ref());
            let out_sink = pipeline
                .by_name("out")?
                .downcast::<gst_app::AppSink>()
                .ok()?;
            let out = Arc::new(AtomicU64::new(0));
            let counter = Arc::clone(&out);
            out_sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |sink| {
                        let _ = sink.pull_sample();
                        counter.fetch_add(1, Ordering::Relaxed);
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
            let error = Arc::new(std::sync::Mutex::new(None));
            let sink_error = Arc::clone(&error);
            pipeline.bus()?.set_sync_handler(move |_, message| {
                if let gst::MessageView::Error(e) = message.view() {
                    *sink_error.lock().unwrap() = Some(format!("{} ({:?})", e.error(), e.debug()));
                }
                gst::BusSyncReply::Drop
            });
            pipeline.set_state(gst::State::Playing).ok()?;
            Some(Self {
                pipeline,
                src,
                out,
                error,
                pushed: AtomicU64::new(0),
            })
        }

        fn push(&self, sample: &gst::Sample) {
            if self.src.push_sample(sample).is_ok() {
                self.pushed.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn finish(self) -> (u64, u64, Option<String>) {
            let _ = self.src.end_of_stream();
            std::thread::sleep(Duration::from_millis(500));
            let _ = self.pipeline.set_state(gst::State::Null);
            let error = self.error.lock().unwrap().clone();
            (
                self.pushed.load(Ordering::Relaxed),
                self.out.load(Ordering::Relaxed),
                error,
            )
        }
    }

    pub fn run() {
        let mut seconds = 10u64;
        let mut trace = false;
        let mut encode_check = false;
        let mut probe: Option<EncodeProbe> = None;
        let mut options = CaptureOptions::default();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--sysmem" => options.prefer_dmabuf = false,
                "--trace" => trace = true,
                "--encode-check" => encode_check = true,
                "--window" => options.target = CaptureTarget::Window,
                "--max-fps" => options.max_fps = args.next().and_then(|v| v.parse().ok()),
                "--keepalive" => {
                    options.keepalive = args
                        .next()
                        .and_then(|v| v.parse().ok())
                        .map(Duration::from_millis)
                }
                other => match other.parse() {
                    Ok(n) => seconds = n,
                    Err(_) => {
                        eprintln!("unknown argument {other}");
                        std::process::exit(2);
                    }
                },
            }
        }

        let path = token_path();
        options.restore_token = std::fs::read_to_string(&path)
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());
        eprintln!(
            "starting capture ({}); {}",
            path.display(),
            if options.restore_token.is_some() {
                "using the stored restore token"
            } else {
                "no token: approve the share dialog now"
            }
        );

        let wakes = Arc::new(AtomicU64::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let (w, c) = (Arc::clone(&wakes), Arc::clone(&closed));
        let started = Instant::now();
        let mut session = match CaptureSession::start_with(
            &options,
            Box::new(move |signal| match signal {
                CaptureSignal::FrameArrived => {
                    w.fetch_add(1, Ordering::Relaxed);
                }
                CaptureSignal::SourceClosed => c.store(true, Ordering::Release),
            }),
        ) {
            Ok(session) => session,
            Err(error) => {
                eprintln!("capture failed: {error}");
                std::process::exit(1);
            }
        };
        eprintln!(
            "portal + pipeline ready in {:.2} s; source {:?}, size {:?}",
            started.elapsed().as_secs_f64(),
            session.source().name,
            session.size()
        );
        match session.restore_token() {
            Some(token) => {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                match std::fs::write(&path, token) {
                    Ok(()) => eprintln!("restore token stored"),
                    Err(e) => eprintln!("could not store the restore token: {e}"),
                }
            }
            None => eprintln!("the portal returned no restore token"),
        }

        let cpu_start = cpu_seconds();
        let wall_start = Instant::now();
        let end = wall_start + Duration::from_secs(seconds);
        let mut frames = 0u64;
        let mut dmabuf_frames = 0u64;
        let mut last_ts: Option<i64> = None;
        let mut first_ts: Option<i64> = None;
        let mut intervals_ms: Vec<f64> = Vec::new();
        let mut latencies_ms: Vec<f64> = Vec::new();
        let mut longest_gap_ms = 0.0f64;
        let mut non_monotonic = 0u64;
        let mut formats: Vec<String> = Vec::new();
        let mut sizes: Vec<(u32, u32)> = Vec::new();
        let mut second_start = wall_start;
        let mut second_frames = 0u64;

        while Instant::now() < end && !closed.load(Ordering::Acquire) {
            match session.try_next_frame() {
                Ok(Some(frame)) => {
                    let now_ticks = monotonic_now_ticks();
                    frames += 1;
                    second_frames += 1;
                    dmabuf_frames += u64::from(frame.is_dmabuf());
                    let ts = frame.timestamp();
                    if let Some(prev) = last_ts {
                        let dt = (ts - prev) as f64 * 1000.0 / TICKS_PER_SECOND as f64;
                        if dt <= 0.0 {
                            non_monotonic += 1;
                        }
                        longest_gap_ms = longest_gap_ms.max(dt);
                        intervals_ms.push(dt);
                    }
                    last_ts = Some(ts);
                    if trace {
                        println!(
                            "frame {frames:>5} t={:>9.3} ms arrived {:>9.3} ms ago size {:?}",
                            (ts - first_ts.get_or_insert(ts).to_owned()) as f64 / 10_000.0,
                            (now_ticks - ts) as f64 / 10_000.0,
                            frame.content_size()
                        );
                    }
                    latencies_ms.push((now_ticks - ts) as f64 * 1000.0 / TICKS_PER_SECOND as f64);
                    let format = format!(
                        "{}{}",
                        frame.format(),
                        if frame.is_dmabuf() {
                            " (DMA-BUF)"
                        } else {
                            " (system memory)"
                        }
                    );
                    if frames == 1 {
                        eprintln!("negotiated caps: {}", frame.caps());
                        if encode_check {
                            probe = EncodeProbe::new(frame.sample());
                        }
                    }
                    if let Some(probe) = &probe {
                        probe.push(frame.sample());
                    }
                    if !formats.contains(&format) {
                        formats.push(format);
                    }
                    if !sizes.contains(&frame.content_size()) {
                        sizes.push(frame.content_size());
                    }
                }
                Ok(None) => std::thread::sleep(Duration::from_micros(500)),
                Err(error) => {
                    eprintln!("frame error: {error}");
                    break;
                }
            }
            if second_start.elapsed() >= Duration::from_secs(1) {
                eprintln!(
                    "  {:>4.1} s: {} fps (since last frame {:.0} ms)",
                    wall_start.elapsed().as_secs_f64(),
                    second_frames,
                    session.time_since_last_frame().as_secs_f64() * 1000.0
                );
                second_start = Instant::now();
                second_frames = 0;
            }
        }

        let wall = wall_start.elapsed().as_secs_f64();
        let cpu = cpu_seconds() - cpu_start;
        intervals_ms.sort_by(f64::total_cmp);
        latencies_ms.sort_by(f64::total_cmp);
        let pct = |v: &[f64], p: f64| {
            if v.is_empty() {
                f64::NAN
            } else {
                v[((v.len() - 1) as f64 * p) as usize]
            }
        };
        println!("duration        : {wall:.2} s");
        println!(
            "frames taken    : {frames}  ({:.1} fps)",
            frames as f64 / wall
        );
        println!(
            "frames received : {} (appsink, incl. superseded)  wakes: {}",
            session.frames_delivered(),
            wakes.load(Ordering::Relaxed)
        );
        println!("format          : {}", formats.join(", "));
        println!("sizes           : {sizes:?}");
        println!("DMA-BUF frames  : {dmabuf_frames}/{frames}");
        println!(
            "interval (ms)   : p50 {:.2}  p95 {:.2}  p99 {:.2}  max {:.2}",
            pct(&intervals_ms, 0.5),
            pct(&intervals_ms, 0.95),
            pct(&intervals_ms, 0.99),
            longest_gap_ms
        );
        println!("non-monotonic ts: {non_monotonic}");
        println!(
            "delivery lag ms : p50 {:.2}  p95 {:.2}  max {:.2}  (now - frame timestamp)",
            pct(&latencies_ms, 0.5),
            pct(&latencies_ms, 0.95),
            pct(&latencies_ms, 1.0)
        );
        println!(
            "CPU             : {:.1}% of one core ({cpu:.2} s over {wall:.1} s)",
            cpu / wall * 100.0
        );
        if let Some(probe) = probe {
            let (frames_in, frames_out, error) = probe.finish();
            println!(
                "encode check    : {frames_in} frames pushed into appsrc ! vapostproc ! vah264enc, {frames_out} encoded{}",
                error.map(|e| format!(", error: {e}")).unwrap_or_default()
            );
        }
        if closed.load(Ordering::Acquire) {
            println!(
                "source closed   : {}",
                session.close_reason().unwrap_or_default()
            );
        }
    }
}
