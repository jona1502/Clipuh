//! Replay clips with timed track names, read back through Media Foundation:
//! the editor's `discover` sees only the written audio tracks, in layout
//! order, under the names the snapshot's `TrackTimeline` resolved. Synthetic
//! packets only; nothing is captured and no device is touched.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clipper_media::{audio, trim};
use clipper_replay::gop::Gop;
use clipper_replay::mp4::write_mp4;
use clipper_replay::plan::plan_clip_with_timeline;
use clipper_replay::{
    CodecConfig, EncodedPacket, StreamLayout, TICKS_PER_SECOND, Ticks, TrackInfo, TrackOwner,
    TrackTimeline,
};

const SEC: Ticks = TICKS_PER_SECOND;
const FRAME: Ticks = SEC / 10;
const AAC_FRAME: Ticks = 213_333;
const LABELS: [&str; 5] = ["Mix", "Slot 1", "Slot 2", "Slot 3", "Slot 4"];

fn layout() -> StreamLayout {
    let mut tracks = vec![TrackInfo {
        codec: CodecConfig::H264 {
            width: 320,
            height: 240,
            sps: vec![0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40],
            pps: vec![0x68, 0xee, 0x3c, 0x80],
            extra_pps: Vec::new(),
        },
        label: "Video".into(),
    }];
    for label in LABELS {
        tracks.push(TrackInfo {
            codec: CodecConfig::Aac {
                sample_rate: 48_000,
                channels: 2,
                audio_specific_config: vec![0x11, 0x90],
            },
            label: label.into(),
        });
    }
    StreamLayout { tracks }
}

/// 6 s: keyframes every 2 s at 10 fps, AAC on all five slots, one GOP each.
fn gops() -> Vec<Arc<Gop>> {
    let mut gops = Vec::new();
    let mut next_audio = 0i64;
    for index in 0..3i64 {
        let mut gop: Option<Gop> = None;
        for frame in index * 20..(index + 1) * 20 {
            let key = frame % 20 == 0;
            let mut data = vec![0, 0, 0, 3, if key { 0x65 } else { 0x41 }, 0, 1];
            data[6] = frame as u8;
            let video = EncodedPacket {
                track: 0,
                pts: frame * FRAME,
                dts: frame * FRAME,
                duration: FRAME,
                keyframe: key,
                data: Arc::from(data),
            };
            let gop = match &mut gop {
                Some(gop) => gop,
                None => gop.insert(Gop::new(index as u64, video.clone())),
            };
            if !key {
                gop.push(video);
            }
            while next_audio * AAC_FRAME <= frame * FRAME {
                for track in 1..=5u8 {
                    gop.push(EncodedPacket {
                        track,
                        pts: next_audio * AAC_FRAME,
                        dts: next_audio * AAC_FRAME,
                        duration: AAC_FRAME,
                        keyframe: true,
                        data: Arc::from(vec![0x21, track, next_audio as u8]),
                    });
                }
                next_audio += 1;
            }
        }
        gops.push(Arc::new(gop.unwrap()));
    }
    gops
}

fn write_clip(name: &str, timeline: &TrackTimeline) -> PathBuf {
    let layout = layout();
    let plan = plan_clip_with_timeline(&layout, &gops(), 2 * SEC, 6 * SEC, timeline).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "clipper-media-replay-names-{}-{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.mp4"));
    let mut file = std::fs::File::create(&path).unwrap();
    write_mp4(&mut file, &path, &layout, &plan).unwrap();
    path
}

fn owner(key: &str, label: &str) -> Option<TrackOwner> {
    Some(TrackOwner::new(key, label))
}

/// Names of the audio streams Media Foundation reports, sorted. Its MPEG-4
/// source lists the streams in reverse `trak` order (also for clips written
/// before track names were timed), so only the set is compared here.
fn labels(path: &Path) -> Vec<String> {
    let mut labels: Vec<String> = audio::discover(path)
        .unwrap()
        .into_iter()
        .map(|track| track.label)
        .collect();
    labels.sort();
    labels
}

#[test]
fn media_foundation_reads_the_resolved_names_of_the_written_tracks() {
    let mut timeline = TrackTimeline::new();
    timeline.set(1, 0, owner("mix", "Mix"));
    timeline.set(2, 0, None);
    timeline.set(3, 0, owner("a", "Discord / Spotify"));
    timeline.set(4, 0, None);
    timeline.set(5, 0, None);
    let path = write_clip("named", &timeline);
    assert_eq!(trim::probe(&path).unwrap().audio_tracks, 2);
    assert_eq!(labels(&path), ["Discord / Spotify", "Mix"]);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn without_the_mix_only_the_remaining_slots_are_streams() {
    let mut timeline = TrackTimeline::new();
    timeline.set(1, 0, None);
    timeline.set(2, 0, owner("a", "Microphone"));
    timeline.set(3, 0, None);
    timeline.set(4, 0, owner("b", "Game"));
    timeline.set(5, 0, None);
    let path = write_clip("nomix", &timeline);
    assert_eq!(labels(&path), ["Game", "Microphone"]);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_clip_without_any_audio_track_probes_and_discovers_empty() {
    let mut timeline = TrackTimeline::new();
    for slot in 1..=5 {
        timeline.set(slot, 0, None);
    }
    let path = write_clip("silent", &timeline);
    assert_eq!(trim::probe(&path).unwrap().audio_tracks, 0);
    assert!(audio::discover(&path).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn an_empty_timeline_keeps_the_layout_labels() {
    let path = write_clip("static", &TrackTimeline::new());
    assert_eq!(
        labels(&path),
        ["Mix", "Slot 1", "Slot 2", "Slot 3", "Slot 4"]
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
