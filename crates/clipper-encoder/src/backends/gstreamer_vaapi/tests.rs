use super::*;
use clipper_replay::h264::avcc_has_idr;

fn config(width: u32, height: u32, fps: u32) -> EncoderConfig {
    EncoderConfig {
        input_width: width,
        input_height: height,
        output_width: width,
        output_height: height,
        fps,
        bitrate_mbps: 8,
        profile: QualityProfile::Balanced,
    }
}

/// BGRA frame with a moving gradient and block pattern.
fn frame((width, height): (u32, u32), step: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let u = x + step * 3;
            let value = ((u ^ y) & 0xff) as u8;
            let block = if (u / 32 + y / 32).is_multiple_of(2) {
                40
            } else {
                0
            };
            out.extend_from_slice(&[
                value.saturating_add(block),
                (y * 255 / height) as u8,
                (u % 256) as u8,
                255,
            ]);
        }
    }
    out
}

/// Submits `count` frames at `fps`, retrying drops, and collects packets.
fn encode(
    encoder: &mut PacketEncoder,
    size: (u32, u32),
    fps: u32,
    range: std::ops::Range<u32>,
    out: &mut Vec<EncodedPacket>,
) {
    let interval = TICKS_PER_SECOND / i64::from(fps);
    for index in range {
        let bytes = frame(size, index);
        loop {
            let outcome = encoder
                .submit_bgra(&bytes, size, i64::from(index) * interval, interval)
                .expect("submit");
            encoder.poll(out).expect("poll");
            if outcome == SubmitOutcome::Submitted {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
fn factory_names() {
    for name in [
        "vah264enc",
        "vah264lpenc",
        "varenderD129h264enc",
        "varenderD128h264lpenc",
    ] {
        assert!(is_va_h264_factory(name), "{name}");
    }
    for name in [
        "vah265enc",
        "x264enc",
        "openh264enc",
        "nvh264enc",
        "vaav1enc",
        "vah264dec",
        "vapostproc",
    ] {
        assert!(!is_va_h264_factory(name), "{name}");
    }
    assert!(factory_order("vah264enc") < factory_order("vah264lpenc"));
    assert!(factory_order("vah264lpenc") < factory_order("varenderD129h264enc"));
}

#[test]
fn nvenc_factory_names() {
    for name in [
        "nvcudah264enc",
        "nvh264enc",
        "nvcudah264device1enc",
        "nvh264device1enc",
    ] {
        assert_eq!(Backend::of_factory(name), Some(Backend::Nvenc), "{name}");
    }
    for name in [
        "nvh265enc",
        "nvcudah265enc",
        "nvh264dec",
        "nvautogpuh264enc",
        "nvh264deviceenc",
        "nvh264devicexenc",
        "x264enc",
        "openh264enc",
    ] {
        assert_eq!(Backend::of_factory(name), None, "{name}");
    }
    assert_eq!(Backend::of_factory("vah264enc"), Some(Backend::Va));
    // Any VA-API device first, then the first NVIDIA GPU, then further ones.
    assert!(factory_order("varenderD129h264enc") < factory_order("nvh264enc"));
    assert!(factory_order("nvh264enc") < factory_order("nvh264device1enc"));
    assert!(factory_order("nvcudah264enc") < factory_order("nvcudah264device1enc"));
}

#[test]
fn nvenc_quality_is_vbr_with_mean_and_peak() {
    let tuning = H264Tuning::new(QualityProfile::Quality, 16, 60);
    let properties = nvenc_properties(&tuning);
    // Both the 1.24 and the 1.26 property names.
    for name in ["rate-control", "rc-mode"] {
        assert_eq!(property(&properties, name), Some("vbr"), "{name}");
    }
    // Unlike vah264enc: `bitrate` is the mean, not the peak.
    assert_eq!(property(&properties, "bitrate"), Some("24000"));
    assert_eq!(property(&properties, "max-bitrate"), Some("48000"));
    assert_eq!(property(&properties, "gop-size"), Some("120"));
    assert_eq!(property(&properties, "preset"), Some("p5"));
}

#[test]
fn nvenc_never_reorders_and_repeats_the_headers() {
    for profile in [
        QualityProfile::Performance,
        QualityProfile::Balanced,
        QualityProfile::Quality,
    ] {
        let properties = nvenc_properties(&H264Tuning::new(profile, 16, 60));
        for (name, value) in [
            ("b-frames", "0"),
            ("bframes", "0"),
            ("rc-lookahead", "0"),
            ("nonref-p", "false"),
            ("zero-reorder-delay", "true"),
            ("zerolatency", "true"),
            ("repeat-sequence-header", "true"),
        ] {
            assert_eq!(property(&properties, name), Some(value), "{name}");
        }
    }
}

#[test]
fn nvenc_performance_is_cbr_with_the_fastest_preset() {
    let properties = nvenc_properties(&H264Tuning::new(QualityProfile::Performance, 16, 60));
    for name in ["rate-control", "rc-mode"] {
        assert_eq!(property(&properties, name), Some("cbr"), "{name}");
    }
    assert_eq!(property(&properties, "bitrate"), Some("16000"));
    assert_eq!(property(&properties, "max-bitrate"), None);
    assert_eq!(property(&properties, "preset"), Some("p1"));
    assert_eq!(nvenc_preset(50), "p3");
    assert_eq!(nvenc_preset(1000), "p5");
}

#[test]
fn vendor_ids_match_the_shared_format() {
    assert_eq!(vendor_from_sysfs("0x1002\n").as_deref(), Some("VEN_1002"));
    assert_eq!(vendor_from_sysfs("0x10de").as_deref(), Some("VEN_10DE"));
    assert_eq!(vendor_from_sysfs("0x8086").as_deref(), Some("VEN_8086"));
    assert_eq!(vendor_from_sysfs("garbage"), None);
    assert_eq!(vendor_from_sysfs("0x1002").as_deref(), Some(AMD_VENDOR_ID));
}

fn property<'a>(properties: &'a [(&'static str, String)], name: &str) -> Option<&'a str> {
    properties
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.as_str())
}

#[test]
fn target_usage_spans_the_encoder_range() {
    assert_eq!(target_usage(0), 7);
    assert_eq!(target_usage(50), 4);
    assert_eq!(target_usage(100), 1);
    assert_eq!(target_usage(1000), 1);
}

#[test]
fn quality_is_vbr_with_a_two_times_peak() {
    let tuning = H264Tuning::new(QualityProfile::Quality, 16, 60);
    let properties = encoder_properties(&tuning, true);
    assert_eq!(property(&properties, "rate-control"), Some("vbr"));
    // 24 Mbit/s mean, 48 Mbit/s peak: bitrate is the peak, 50 % is the mean.
    assert_eq!(property(&properties, "bitrate"), Some("48000"));
    assert_eq!(property(&properties, "target-percentage"), Some("50"));
    assert_eq!(property(&properties, "key-int-max"), Some("120"));
    assert_eq!(property(&properties, "b-frames"), Some("0"));
}

#[test]
fn balanced_vbr_peak_is_one_and_a_half_times_the_mean() {
    let tuning = H264Tuning::new(QualityProfile::Balanced, 16, 60);
    let properties = encoder_properties(&tuning, true);
    assert_eq!(property(&properties, "bitrate"), Some("24000"));
    assert_eq!(property(&properties, "target-percentage"), Some("67"));
}

#[test]
fn performance_and_vbr_less_encoders_use_cbr_at_the_mean() {
    let performance = H264Tuning::new(QualityProfile::Performance, 16, 60);
    let quality = H264Tuning::new(QualityProfile::Quality, 16, 60);
    for (tuning, vbr, mean) in [(performance, true, "16000"), (quality, false, "24000")] {
        let properties = encoder_properties(&tuning, vbr);
        assert_eq!(property(&properties, "rate-control"), Some("cbr"));
        assert_eq!(property(&properties, "bitrate"), Some(mean));
        assert_eq!(property(&properties, "target-percentage"), None);
    }
}

#[test]
fn amd_quality_uses_the_vendor_tuning() {
    let base = H264Tuning::new(QualityProfile::Quality, 16, 60);
    let amd = base.for_vendor(QualityProfile::Quality, Some("VEN_1002"));
    let properties = encoder_properties(&amd, true);
    assert_eq!(property(&properties, "bitrate"), Some("60000"));
    assert_eq!(property(&properties, "target-usage"), Some("4"));
    assert_eq!(property(&properties, "b-frames"), Some("0"));
}

#[test]
fn tick_conversion_is_exact_and_rejects_negative_times() {
    assert_eq!(ticks_to_ns(10).unwrap().nseconds(), 1000);
    assert_eq!(ns_to_ticks(gst::ClockTime::from_nseconds(1000)), 10);
    assert!(ticks_to_ns(-1).is_err());
}

#[test]
fn bgra_sample_checks_the_size() {
    gst::init().unwrap();
    assert!(bgra_sample(&[0; 16], (2, 2), 30).is_ok());
    assert!(bgra_sample(&[0; 15], (2, 2), 30).is_err());
    assert!(bgra_sample(&[], (0, 0), 30).is_err());
}

#[test]
fn odd_sizes_are_rejected_before_any_pipeline_is_built() {
    let mut odd = config(1281, 720, 30);
    odd.output_width = 1281;
    assert!(matches!(
        PacketEncoder::create(&odd),
        Err(EncoderError::UnsupportedFormat(_))
    ));
}

// ---- real hardware (ignored in CI: needs a hardware H.264 encoder (VA-API or NVENC)) -----------

#[test]
#[ignore = "needs a hardware H.264 encoder (VA-API or NVENC)"]
fn lists_hardware_encoders_and_vendor() {
    let list = hardware_h264_encoders();
    println!("hardware H.264 encoders: {list:#?}");
    println!("primary vendor: {:?}", primary_hardware_vendor());
    assert!(!list.is_empty());
    assert!(primary_hardware_vendor().is_some());
}

#[test]
#[ignore = "needs a hardware H.264 encoder (VA-API or NVENC)"]
fn encodes_a_replay_stream() {
    let size = (1280, 720);
    let mut encoder = PacketEncoder::create(&config(size.0, size.1, 60)).expect("create");
    println!("encoder: {} vendor {:?}", encoder.name(), encoder.vendor());
    let layout = encoder.layout().expect("layout from creation on");
    let Some(CodecConfig::H264 {
        width,
        height,
        sps,
        pps,
        extra_pps,
    }) = layout.video().map(|track| track.codec.clone())
    else {
        panic!("track 0 must be H.264");
    };
    assert_eq!((width, height), size);
    assert_eq!(sps[0] & 0x1f, 7);
    assert_eq!(pps[0] & 0x1f, 8);
    println!(
        "sps {sps:02x?} pps {pps:02x?} extra {extra_pps:02x?} skip: {:?}",
        encoder.skip_unavailable_reason()
    );

    let mut packets = Vec::new();
    encode(&mut encoder, size, 60, 0..130, &mut packets);
    encoder.finish(&mut packets).expect("finish");
    assert_eq!(packets.len(), 130);
    let interval = TICKS_PER_SECOND / 60;
    for (index, packet) in packets.iter().enumerate() {
        assert_eq!(packet.track, StreamLayout::VIDEO_TRACK);
        assert_eq!(packet.pts, index as i64 * interval, "pts of {index}");
        assert_eq!(packet.dts, packet.pts, "no B-frames: dts == pts");
        assert!(packet.duration > 0);
        // AVCC: no start codes, no parameter sets, IDR flag matches the NAL.
        assert_eq!(packet.keyframe, avcc_has_idr(&packet.data));
        assert_eq!(&packet.data[..2], &[0, 0], "length prefix, not Annex B");
    }
    let keys: Vec<usize> = packets
        .iter()
        .enumerate()
        .filter(|(_, packet)| packet.keyframe)
        .map(|(index, _)| index)
        .collect();
    println!("keyframes at {keys:?}");
    assert_eq!(keys, [0, 120], "IDR on the 2 s grid");
}

#[test]
#[ignore = "needs a hardware H.264 encoder (VA-API or NVENC)"]
fn requested_keyframe_lands_on_the_chosen_frame() {
    let size = (1280, 720);
    let mut encoder = PacketEncoder::create(&config(size.0, size.1, 60)).expect("create");
    let mut packets = Vec::new();
    encode(&mut encoder, size, 60, 0..20, &mut packets);
    encoder.request_keyframe();
    encode(&mut encoder, size, 60, 20..40, &mut packets);
    encoder.request_keyframe();
    encode(&mut encoder, size, 60, 40..41, &mut packets);
    encode(&mut encoder, size, 60, 41..100, &mut packets);
    encoder.finish(&mut packets).expect("finish");
    let keys: Vec<i64> = packets
        .iter()
        .filter(|packet| packet.keyframe)
        .map(|packet| packet.pts / (TICKS_PER_SECOND / 60))
        .collect();
    println!("keyframes at frames {keys:?}");
    assert_eq!(keys, [0, 20, 40]);
}

#[test]
#[ignore = "needs a hardware H.264 encoder (VA-API or NVENC)"]
fn submit_drops_instead_of_blocking_when_the_encoder_is_behind() {
    let size = (1920, 1080);
    let mut encoder = PacketEncoder::create(&config(size.0, size.1, 60)).expect("create");
    let bytes = frame(size, 0);
    let mut dropped = 0;
    let started = Instant::now();
    for index in 0..60 {
        match encoder
            .submit_bgra(&bytes, size, index * 166_666, 166_666)
            .expect("submit")
        {
            SubmitOutcome::Submitted => {}
            SubmitOutcome::Dropped => dropped += 1,
        }
    }
    println!("{dropped} of 60 dropped in {:?}", started.elapsed());
    assert!(dropped > 0, "a burst must hit the in-flight bound");
    let mut packets = Vec::new();
    encoder.finish(&mut packets).expect("finish");
    assert!(packets.len() <= 60 - dropped);
}

/// DMA-BUF frames (what a PipeWire screencast delivers) go straight in: a
/// `vapostproc` producer stands in for `pipewiresrc`.
#[test]
#[ignore = "needs a VA-API H.264 encoder"]
fn encodes_dma_buf_samples() {
    gst::init().expect("gstreamer");
    let source = gst::parse::launch(
        "videotestsrc num-buffers=40 pattern=ball ! video/x-raw,format=BGRx,width=1280,height=720,framerate=60/1 \
         ! vapostproc ! video/x-raw(memory:DMABuf),format=DMA_DRM ! appsink name=sink sync=false max-buffers=2",
    )
    .expect("source pipeline")
    .downcast::<gst::Pipeline>()
    .expect("pipeline");
    let sink = source
        .by_name("sink")
        .expect("sink")
        .downcast::<gst_app::AppSink>()
        .expect("appsink");
    // Like pipewiresrc's consumers, announce VideoMeta support so the
    // producer may hand out DMA-BUF memory.
    sink.static_pad("sink").expect("pad").add_probe(
        gst::PadProbeType::QUERY_DOWNSTREAM,
        |_, info| {
            if let Some(gst::PadProbeData::Query(query)) = &mut info.data
                && let gst::QueryViewMut::Allocation(allocation) = query.view_mut()
            {
                allocation.add_allocation_meta::<gst_video::VideoMeta>(None);
            }
            gst::PadProbeReturn::Ok
        },
    );
    source.set_state(gst::State::Playing).expect("start");

    let mut encoder = PacketEncoder::create(&config(1280, 720, 60)).expect("create");
    let mut packets = Vec::new();
    let interval = TICKS_PER_SECOND / 60;
    let mut index = 0i64;
    let mut dma = false;
    while let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_seconds(2)) {
        if index == 0 {
            let caps = sample.caps().expect("caps").to_string();
            println!("capture caps: {caps}");
            dma = caps.contains("memory:DMABuf");
        }
        loop {
            let outcome = encoder
                .submit(&sample, index * interval, interval)
                .expect("submit");
            encoder.poll(&mut packets).expect("poll");
            if outcome == SubmitOutcome::Submitted {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        index += 1;
    }
    if let Some(message) = source
        .bus()
        .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]))
    {
        println!("producer error: {message:?}");
    }
    let _ = source.set_state(gst::State::Null);
    encoder.finish(&mut packets).expect("finish");
    assert!(dma, "the producer must deliver DMA-BUF memory");
    assert_eq!(packets.len(), index as usize);
    assert!(packets[0].keyframe);
}
