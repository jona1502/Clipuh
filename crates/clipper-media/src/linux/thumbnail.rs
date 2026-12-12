//! One-frame poster thumbnails and timeline strips through a GStreamer
//! decode pipeline (hardware VA-API decode when available).

use std::path::Path;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

use super::trim::{self, mp4};

pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    /// Tightly packed BGRA, alpha 255.
    pub bgra: Vec<u8>,
}

/// Decodes one frame (~10% in, clamped to 0.5..=1 s) and downscales it to at
/// most `max_width` pixels wide. Blocking: run off the UI thread.
pub fn thumbnail(path: &Path, max_width: u32) -> Result<Thumbnail, String> {
    let reader = Reader::open(path, max_width)?;
    let duration = reader.duration;
    let at = (duration / 10)
        .clamp(Duration::from_millis(500), Duration::from_secs(1))
        .min(duration.saturating_sub(Duration::from_nanos(1)));
    reader.frame(at, || false).map(|(_, frame)| frame)
}

/// Extracts real timeline frames on one dedicated worker and decoder. The queue
/// holds at most two frames, and a request produces at most twelve 160 px frames.
/// Dropping the receiver cancels extraction before the next frame is decoded.
pub fn strip(
    path: &Path,
    count: usize,
    max_width: u32,
) -> async_channel::Receiver<Result<(Duration, Thumbnail), String>> {
    let (sender, receiver) = async_channel::bounded(2);
    let path = path.to_owned();
    let count = count.clamp(1, 12);
    let max_width = max_width.clamp(1, 160);
    let error_sender = sender.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("clip-thumbnails".into())
        .spawn(move || {
            let run = || -> Result<(), String> {
                let reader = Reader::open(&path, max_width)?;
                for index in 0..count {
                    if sender.is_closed() {
                        return Ok(());
                    }
                    let at = reader.duration.mul_f64((index as f64 + 0.5) / count as f64);
                    let thumbnail = reader.frame(at, || sender.is_closed())?;
                    if sender.send_blocking(Ok(thumbnail)).is_err() {
                        return Ok(());
                    }
                }
                Ok(())
            };
            if let Err(error) = run() {
                let _ = sender.send_blocking(Err(error));
            }
        })
    {
        let _ = error_sender.try_send(Err(format!(
            "Could not start thumbnail extraction: {error}"
        )));
    }
    receiver
}

/// Output size: at most `max_width` wide and tall, aspect ratio kept, never
/// larger than the source (a tall source cannot defeat the cache budget).
fn fit(w: usize, h: usize, max_width: u32) -> (usize, usize) {
    let (w, h) = (w.max(1), h.max(1));
    let limit = (max_width as usize).max(1);
    let mut ow = w.min(limit);
    let mut oh = (h * ow / w).max(1);
    if oh > limit {
        oh = limit;
        ow = (w * limit / h).max(1);
    }
    (ow, oh)
}

/// A paused decode pipeline that is seeked once per requested frame.
struct Reader {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    duration: Duration,
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Reader {
    fn open(path: &Path, max_width: u32) -> Result<Self, String> {
        if !path.is_file() {
            return Err("clip not found".into());
        }
        trim::init().map_err(|e| e.to_string())?;
        let movie = mp4::read(path, false)?;
        let video = movie.video().ok_or("the clip has no video")?;
        let duration = Some(movie.duration)
            .filter(|d| !d.is_zero())
            .ok_or("invalid clip duration")?;
        let make = |factory: &str| {
            gst::ElementFactory::make(factory)
                .build()
                .map_err(|_| format!("the GStreamer element {factory} is not installed"))
        };
        let pipeline = gst::Pipeline::new();
        let source = make("filesrc")?;
        source.set_property("location", path.to_string_lossy().as_ref());
        let demux = make("qtdemux")?;
        let queue = make("queue")?;
        let decode = make("decodebin")?;
        let convert = make("videoconvert")?;
        let scale = make("videoscale")?;
        let filter = make("capsfilter")?;
        let (width, height) = fit(video.width as usize, video.height as usize, max_width);
        filter.set_property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", "BGRA")
                .field("width", width as i32)
                .field("height", height as i32)
                .build(),
        );
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(1)
            .build();
        pipeline
            .add_many([
                &source,
                &demux,
                &queue,
                &decode,
                &convert,
                &scale,
                &filter,
                sink.upcast_ref(),
            ])
            .map_err(|e| e.to_string())?;
        source.link(&demux).map_err(|e| e.to_string())?;
        queue.link(&decode).map_err(|e| e.to_string())?;
        gst::Element::link_many([&convert, &scale, &filter, sink.upcast_ref()])
            .map_err(|e| e.to_string())?;
        let ordinal = movie
            .tracks
            .iter()
            .filter(|t| t.kind == mp4::Kind::Video && t.index < video.index)
            .count();
        let wanted = format!("video_{ordinal}");
        let queue_sink = queue.static_pad("sink").ok_or("no queue pad")?;
        let convert_sink = convert.static_pad("sink").ok_or("no converter pad")?;
        decode.connect_pad_added(move |_, pad| {
            if !convert_sink.is_linked() {
                let _ = pad.link(&convert_sink);
            }
        });
        let weak = pipeline.downgrade();
        demux.connect_pad_added(move |_, pad| {
            if pad.name() == wanted.as_str() {
                let _ = pad.link(&queue_sink);
            } else if let Some(pipeline) = weak.upgrade() {
                // Drained behind a queue so it cannot block the demuxer.
                let (Ok(queue), Ok(discard)) = (
                    gst::ElementFactory::make("queue").build(),
                    gst::ElementFactory::make("fakesink")
                        .property("sync", false)
                        .property("async", false)
                        .build(),
                ) else {
                    return;
                };
                if pipeline.add_many([&queue, &discard]).is_ok() && queue.link(&discard).is_ok() {
                    let _ = queue.sync_state_with_parent();
                    let _ = discard.sync_state_with_parent();
                    if let Some(sink_pad) = queue.static_pad("sink") {
                        let _ = pad.link(&sink_pad);
                    }
                }
            }
        });
        let reader = Self {
            pipeline,
            sink,
            duration,
        };
        let started = reader.pipeline.set_state(gst::State::Paused).is_ok()
            && reader
                .pipeline
                .state(gst::ClockTime::from_seconds(15))
                .0
                .is_ok();
        if !started {
            return Err(super::audio::bus_error(&reader.pipeline)
                .unwrap_or_else(|| "the video decoder could not start".into()));
        }
        Ok(reader)
    }

    /// The frame shown at `at`: the decoder runs from the previous keyframe
    /// and drops what precedes the seek position.
    fn frame(
        &self,
        at: Duration,
        cancelled: impl Fn() -> bool,
    ) -> Result<(Duration, Thumbnail), String> {
        if cancelled() {
            return Err("thumbnail extraction cancelled".into());
        }
        let target = gst::ClockTime::from_nseconds(
            u64::try_from(at.as_nanos()).map_err(|_| "thumbnail timestamp overflow")?,
        );
        self.pipeline
            .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, target)
            .map_err(|_| {
                super::audio::bus_error(&self.pipeline)
                    .unwrap_or_else(|| "the thumbnail seek failed".into())
            })?;
        let sample = loop {
            if cancelled() {
                return Err("thumbnail extraction cancelled".into());
            }
            if let Some(sample) = self
                .sink
                .try_pull_preroll(gst::ClockTime::from_mseconds(100))
            {
                break sample;
            }
            if let Some(error) = super::audio::bus_error(&self.pipeline) {
                return Err(error);
            }
            if self.sink.is_eos() {
                return Err("no video frame at requested time".into());
            }
        };
        let buffer = sample.buffer().ok_or("empty video sample")?;
        let caps = sample.caps().ok_or("video sample without caps")?;
        let info = gst_video::VideoInfo::from_caps(caps).map_err(|e| e.to_string())?;
        let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
            .map_err(|e| e.to_string())?;
        let (w, h) = (frame.width() as usize, frame.height() as usize);
        if w == 0 || h == 0 || w > 16_384 || h > 16_384 {
            return Err("invalid video frame size".into());
        }
        let stride = frame.plane_stride()[0] as usize;
        let data = frame.plane_data(0).map_err(|e| e.to_string())?;
        if stride < w * 4 || data.len() < stride * (h - 1) + w * 4 {
            return Err("short frame buffer".into());
        }
        let mut bgra = Vec::with_capacity(w * h * 4);
        for row in data.chunks(stride).take(h) {
            for pixel in row[..w * 4].chunks_exact(4) {
                bgra.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
            }
        }
        let time = buffer
            .pts()
            .map(|pts| {
                sample
                    .segment()
                    .and_then(|s| s.downcast_ref::<gst::ClockTime>())
                    .and_then(|s| s.to_stream_time(pts))
                    .unwrap_or(pts)
            })
            .map_or(at, |t| Duration::from_nanos(t.nseconds()));
        Ok((
            time,
            Thumbnail {
                width: w as u32,
                height: h as u32,
                bgra,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::trim::tests::{ffmpeg_clip, temp_dir};

    #[test]
    fn output_size_keeps_aspect_and_has_a_pixel_budget() {
        assert_eq!(fit(320, 240, 160), (160, 120));
        assert_eq!(fit(320, 240, 1000), (320, 240));
        assert_eq!(fit(4, 10_000, 160), (1, 160));
        assert_eq!(fit(1920, 1080, 0), (1, 1));
    }

    #[test]
    fn strip_missing_file_reports_one_error() {
        let receiver = strip(Path::new("missing-editor-thumbnail.mp4"), 4, 160);
        assert_eq!(receiver.capacity(), Some(2));
        assert!(receiver.recv_blocking().unwrap().is_err());
        assert!(receiver.recv_blocking().is_err());
    }

    #[test]
    #[ignore = "needs ffmpeg and the GStreamer plugins"]
    fn strip_is_bounded_and_decodes_distinct_frames() {
        let dir = temp_dir("strip");
        let clip = dir.join("a.mp4");
        ffmpeg_clip(&clip, 12, 0, false);
        let receiver = strip(&clip, usize::MAX, u32::MAX);
        let mut frames = Vec::new();
        while let Ok(frame) = receiver.recv_blocking() {
            frames.push(frame.unwrap());
        }
        assert_eq!(frames.len(), 12);
        assert!(frames.windows(2).all(|pair| pair[0].0 < pair[1].0));
        // Frame times track the requested cell centres (0.5 s apart steps of 1 s).
        for (index, (time, _)) in frames.iter().enumerate() {
            let wanted = index as f64 + 0.5;
            assert!(
                (time.as_secs_f64() - wanted).abs() < 0.07,
                "{index}: {time:?}"
            );
        }
        assert!(frames.iter().all(|(_, frame)| frame.width <= 160));
        assert_ne!(frames[0].1.bgra, frames[6].1.bgra);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "needs ffmpeg and the GStreamer plugins"]
    fn strip_normalizes_zero_requests_and_cancellation_prevents_decode() {
        let dir = temp_dir("strip-zero");
        let clip = dir.join("a.mp4");
        ffmpeg_clip(&clip, 1, 0, false);
        let receiver = strip(&clip, 0, 0);
        let (_, thumbnail) = receiver.recv_blocking().unwrap().unwrap();
        assert_eq!(thumbnail.width, 1);
        assert!(receiver.recv_blocking().is_err());
        let reader = Reader::open(&clip, 160).unwrap();
        assert!(reader.frame(Duration::ZERO, || true).is_err());
        drop(reader);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "needs ffmpeg and the GStreamer plugins"]
    fn thumbnail_of_test_clip_and_portrait_budget() {
        let dir = temp_dir("thumb");
        let clip = dir.join("a.mp4");
        ffmpeg_clip(&clip, 2, 1, true);
        let t = thumbnail(&clip, 160).unwrap();
        assert_eq!((t.width, t.height), (160, 120));
        assert_eq!(t.bgra.len(), 160 * 120 * 4);
        assert!(t.bgra.chunks(4).all(|p| p[3] == 255));
        assert!(t.bgra.chunks(4).any(|p| p[0] > 30), "frame is not blank");
        // Never enlarged.
        let small = thumbnail(&clip, 1000).unwrap();
        assert_eq!((small.width, small.height), (320, 240));

        let portrait = dir.join("p.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x2000:rate=30",
            ])
            .args(["-t", "1", "-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&portrait)
            .status()
            .unwrap();
        assert!(status.success());
        let tall = thumbnail(&portrait, 160).unwrap();
        assert!(
            tall.width <= 160 && tall.height <= 160,
            "{}x{}",
            tall.width,
            tall.height
        );
        assert!(tall.bgra.len() <= 160 * 160 * 4);
        let _ = std::fs::remove_dir_all(dir);
    }
}
