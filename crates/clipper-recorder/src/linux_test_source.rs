//! A synthetic frame source for tests: `videotestsrc` frames on the shared
//! `CLOCK_MONOTONIC` timeline, so the whole recorder pipeline (pacing, VA-API
//! encoder, AAC, buffer, MP4 export) runs without the screen-cast portal and
//! its share dialog.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::linux_session::{Frame, FrameSource};
use crate::logic::{Failure, FailureKind};

pub(crate) struct SyntheticSource {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    size: (u32, u32),
    /// Monotonic time (ns) of running time 0.
    base_ns: u64,
    delivered: u64,
}

impl SyntheticSource {
    /// A live BGRx moving-ball picture of `size` at `fps` frames per second
    /// (set it below the encoder's rate to exercise repeated slots).
    pub fn new(size: (u32, u32), fps: u32) -> Self {
        gst::init().expect("gstreamer");
        let (width, height) = size;
        let description = format!(
            "videotestsrc is-live=true pattern=ball ! \
             video/x-raw,format=BGRx,width={width},height={height},framerate={fps}/1 ! \
             appsink name=sink max-buffers=3 drop=true sync=false"
        );
        let pipeline = gst::parse::launch(&description)
            .expect("test pipeline")
            .downcast::<gst::Pipeline>()
            .expect("a pipeline");
        let sink = pipeline
            .by_name("sink")
            .expect("sink")
            .downcast::<gst_app::AppSink>()
            .expect("appsink");
        pipeline.set_state(gst::State::Playing).expect("playing");
        let base_ns = pipeline.base_time().map_or(0, gst::ClockTime::nseconds);
        Self {
            pipeline,
            sink,
            size,
            base_ns,
            delivered: 0,
        }
    }
}

impl FrameSource for SyntheticSource {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn try_next(&mut self) -> Result<Option<Frame>, Failure> {
        let Some(sample) = self.sink.try_pull_sample(gst::ClockTime::ZERO) else {
            return Ok(None);
        };
        let pts = sample
            .buffer()
            .and_then(gst::BufferRef::pts)
            .ok_or_else(|| Failure::new(FailureKind::Other, "frame without a timestamp"))?;
        self.delivered += 1;
        Ok(Some(Frame {
            timestamp: ((self.base_ns + pts.nseconds()) / 100) as i64,
            sample,
        }))
    }

    fn delivered(&self) -> u64 {
        self.delivered
    }
}

impl Drop for SyntheticSource {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
