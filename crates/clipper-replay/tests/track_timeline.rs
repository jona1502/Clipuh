//! Timed audio track names in exported clips: unused tracks are left out,
//! the rest are numbered and named from the snapshot's `TrackTimeline`. The
//! written MP4 is parsed back (box tree, sample tables, payload bytes), for
//! RAM and for disk-backed snapshots. Synthetic packets only.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use clipper_replay::disk::DiskConfig;
use clipper_replay::export::{ExportJob, SavedClip, export_clip};
use clipper_replay::hybrid::{GopRef, ReplayBuffer, ReplayConfig, ReplaySnapshot};
use clipper_replay::mp4::write_mp4;
use clipper_replay::plan::plan_clip;
use clipper_replay::{
    CodecConfig, EncodedPacket, StreamLayout, TICKS_PER_SECOND, Ticks, TrackInfo, TrackOwner,
    TrackTimeline,
};
use common::{TempDir, wait_for};

const SEC: Ticks = TICKS_PER_SECOND;
const VIDEO_FRAME: Ticks = SEC / 10;
const AAC_FRAME: Ticks = 213_333;
/// Keyframe every 2 s at 10 fps.
const GOP_FRAMES: i64 = 20;
const SLOT_LABELS: [&str; 5] = ["Mix", "Slot 1", "Slot 2", "Slot 3", "Slot 4"];

/// Video + mix + 4 reserve slots, like the replay session's fixed layout.
fn slot_layout() -> StreamLayout {
    let mut tracks = vec![TrackInfo {
        codec: CodecConfig::H264 {
            width: 1280,
            height: 720,
            sps: vec![0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40],
            pps: vec![0x68, 0xee, 0x3c, 0x80],
            extra_pps: Vec::new(),
        },
        label: "Video".into(),
    }];
    for label in SLOT_LABELS {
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

/// Video packets start with the NAL type, audio payloads with the layout
/// track number, so a parsed sample says which track it came from.
fn video_packet(frame: i64, bytes: usize) -> EncodedPacket {
    let key = frame % GOP_FRAMES == 0;
    let mut data = vec![0xA5u8; bytes.max(8)];
    let len = (data.len() - 4) as u32;
    data[..4].copy_from_slice(&len.to_be_bytes());
    data[4] = if key { 0x65 } else { 0x41 };
    EncodedPacket {
        track: 0,
        pts: frame * VIDEO_FRAME,
        dts: frame * VIDEO_FRAME,
        duration: VIDEO_FRAME,
        keyframe: key,
        data: Arc::from(data),
    }
}

fn audio_packet(track: u8, index: i64) -> EncodedPacket {
    let pts = index * AAC_FRAME;
    EncodedPacket {
        track,
        pts,
        dts: pts,
        duration: AAC_FRAME,
        keyframe: true,
        data: Arc::from(vec![track, (index >> 8) as u8, index as u8, 0x21]),
    }
}

/// Packets of `seconds` of footage in timestamp order (audio on all five
/// slots, so only the timeline decides what is written).
fn stream(seconds: i64, key_bytes: usize, p_bytes: usize) -> Vec<EncodedPacket> {
    let frames = seconds * 10;
    let mut packets = Vec::new();
    let mut next_audio = 0;
    for frame in 0..frames {
        while next_audio * AAC_FRAME <= frame * VIDEO_FRAME {
            for track in 1..=5 {
                packets.push(audio_packet(track, next_audio));
            }
            next_audio += 1;
        }
        let bytes = if frame % GOP_FRAMES == 0 {
            key_bytes
        } else {
            p_bytes
        };
        packets.push(video_packet(frame, bytes));
    }
    packets
}

fn owner(key: &str, label: &str) -> Option<TrackOwner> {
    Some(TrackOwner::new(key, label))
}

fn ram_buffer(seconds: i64) -> ReplayBuffer {
    let mut buffer = ReplayBuffer::new(
        ReplayConfig {
            duration: Duration::from_secs(60),
            memory_limit_bytes: 64 << 20,
            disk: None,
        },
        slot_layout(),
    )
    .unwrap();
    for packet in stream(seconds, 4096, 512) {
        buffer.push(packet).unwrap();
    }
    buffer
}

/// Last 4 s of 12 s of footage with `timeline` (clip = [8 s, 12 s)).
fn export(buffer: &mut ReplayBuffer, timeline: TrackTimeline, dir: &Path) -> (SavedClip, Vec<u8>) {
    let snapshot = buffer
        .snapshot(Duration::from_secs(4))
        .unwrap()
        .with_timeline(timeline);
    let path = dir.join("clip.mp4");
    let saved = export_clip(&ExportJob {
        snapshot,
        final_path: path.clone(),
    })
    .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(saved.bytes, bytes.len() as u64);
    let _ = std::fs::remove_file(&path);
    (saved, bytes)
}

// ------------------------------------------------------- MP4 parsing

struct Bx<'a> {
    kind: String,
    body: &'a [u8],
}

fn boxes(data: &[u8]) -> Vec<Bx<'_>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        assert!(size >= 8 && at + size <= data.len(), "bad box at {at}");
        out.push(Bx {
            kind: String::from_utf8_lossy(&data[at + 4..at + 8]).into_owned(),
            body: &data[at + 8..at + size],
        });
        at += size;
    }
    out
}

fn find<'a>(parent: &'a [u8], kind: &str) -> &'a [u8] {
    boxes(parent)
        .into_iter()
        .find(|b| b.kind == kind)
        .unwrap_or_else(|| panic!("missing {kind}"))
        .body
}

fn be32(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(data[at..at + 4].try_into().unwrap())
}

fn cstr(data: &[u8]) -> String {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    String::from_utf8(data[..end].to_vec()).unwrap()
}

#[derive(Debug)]
struct Track {
    id: u32,
    /// tkhd flags: 7 = enabled + in movie + in preview (default), 1 = enabled.
    flags: u32,
    handler: String,
    hdlr_name: String,
    udta_name: String,
    samples: Vec<Vec<u8>>,
}

struct Mp4 {
    next_track_id: u32,
    movie_duration_ms: u32,
    tracks: Vec<Track>,
    mdat_len: usize,
    sample_bytes: usize,
}

fn parse(file: &[u8]) -> Mp4 {
    let top = boxes(file);
    assert_eq!(
        top.iter().map(|b| b.kind.as_str()).collect::<Vec<_>>(),
        ["ftyp", "mdat", "moov"]
    );
    let moov = top[2].body;
    let mvhd = find(moov, "mvhd");
    let mut tracks = Vec::new();
    let mut sample_bytes = 0;
    for trak in boxes(moov).into_iter().filter(|b| b.kind == "trak") {
        let tkhd = find(trak.body, "tkhd");
        let mdia = find(trak.body, "mdia");
        let hdlr = find(mdia, "hdlr");
        let stbl = find(find(mdia, "minf"), "stbl");
        let stsz = find(stbl, "stsz");
        let sizes: Vec<usize> = (0..be32(stsz, 8) as usize)
            .map(|i| be32(stsz, 12 + i * 4) as usize)
            .collect();
        let stsc = find(stbl, "stsc");
        let runs: Vec<(usize, usize)> = (0..be32(stsc, 4) as usize)
            .map(|i| {
                (
                    be32(stsc, 8 + i * 12) as usize,
                    be32(stsc, 12 + i * 12) as usize,
                )
            })
            .collect();
        let chunk_offsets: Vec<usize> = match boxes(stbl).iter().find(|b| b.kind == "co64") {
            Some(co64) => (0..be32(co64.body, 4) as usize)
                .map(|i| {
                    u64::from_be_bytes(co64.body[8 + i * 8..16 + i * 8].try_into().unwrap())
                        as usize
                })
                .collect(),
            None => {
                let stco = find(stbl, "stco");
                (0..be32(stco, 4) as usize)
                    .map(|i| be32(stco, 8 + i * 4) as usize)
                    .collect()
            }
        };
        let mut samples = Vec::new();
        for (chunk, &offset) in chunk_offsets.iter().enumerate() {
            let per = runs
                .iter()
                .rev()
                .find(|(first, _)| *first <= chunk + 1)
                .unwrap()
                .1;
            let mut at = offset;
            for _ in 0..per {
                let size = sizes[samples.len()];
                samples.push(file[at..at + size].to_vec());
                sample_bytes += size;
                at += size;
            }
        }
        assert_eq!(samples.len(), sizes.len(), "stsc covers every sample");
        tracks.push(Track {
            id: be32(tkhd, 12),
            flags: be32(tkhd, 0) & 0xFF_FFFF,
            handler: String::from_utf8(hdlr[8..12].to_vec()).unwrap(),
            hdlr_name: cstr(&hdlr[24..]),
            udta_name: cstr(find(find(trak.body, "udta"), "name")),
            samples,
        });
    }
    Mp4 {
        next_track_id: be32(mvhd, 96),
        movie_duration_ms: be32(mvhd, 16),
        tracks,
        mdat_len: top[1].body.len(),
        sample_bytes,
    }
}

/// Checks everything the clip must keep consistent after tracks are left
/// out: consecutive ids, `next_track_ID`, the default flag on the first
/// audio track only, names in both places, sample tables covering `mdat`, and
/// every audio sample coming from the layout track the name belongs to.
fn assert_clip(mp4: &Mp4, expected: &[(&str, u8)]) {
    assert_eq!(mp4.tracks.len(), 1 + expected.len());
    assert_eq!(mp4.next_track_id as usize, mp4.tracks.len() + 1);
    assert_eq!(mp4.movie_duration_ms, 4000);
    assert_eq!(mp4.mdat_len, mp4.sample_bytes, "mdat holds written samples");
    for (index, track) in mp4.tracks.iter().enumerate() {
        assert_eq!(track.id as usize, index + 1, "consecutive track ids");
        assert_eq!(track.hdlr_name, track.udta_name);
    }
    let video = &mp4.tracks[0];
    assert_eq!((video.handler.as_str(), video.flags), ("vide", 7));
    assert_eq!(video.udta_name, "Video");
    assert_eq!(video.samples.len(), 40);
    assert!(video.samples[0][4] == 0x65);
    for (index, (name, source)) in expected.iter().enumerate() {
        let track = &mp4.tracks[index + 1];
        assert_eq!(&track.udta_name, name);
        assert_eq!(track.handler, "soun");
        assert_eq!(
            track.flags,
            if index == 0 { 7 } else { 1 },
            "only the first audio track is the default ({name})"
        );
        assert!(track.samples.len() >= 18, "{name}: {}", track.samples.len());
        assert!(
            track.samples.iter().all(|sample| sample[0] == *source),
            "{name} carries samples of layout track {source}"
        );
    }
}

fn audio_count(saved: &SavedClip) -> usize {
    saved.audio_tracks
}

// -------------------------------------------------------------- tests

#[test]
fn empty_timeline_writes_every_track_with_layout_labels_like_before() {
    let dir = TempDir::new("tl-empty");
    let mut buffer = ram_buffer(12);
    let (saved, file) = export(&mut buffer, TrackTimeline::new(), dir.path());
    assert_eq!(audio_count(&saved), 5);
    let mp4 = parse(&file);
    assert_clip(
        &parse(&file),
        &[
            ("Mix", 1),
            ("Slot 1", 2),
            ("Slot 2", 3),
            ("Slot 3", 4),
            ("Slot 4", 5),
        ],
    );
    assert_eq!(mp4.tracks.len(), 6);

    // Byte-identical to the container the previous code path produced
    // (plan_clip + write_mp4 without any timeline).
    let snapshot = buffer.snapshot(Duration::from_secs(4)).unwrap();
    let gops: Vec<_> = snapshot.gops.iter().map(|g| g.load().unwrap()).collect();
    let plan = plan_clip(&snapshot.layout, &gops, 4 * SEC, snapshot.end_pts).unwrap();
    let mut expected = Vec::new();
    write_mp4(&mut expected, Path::new("x.mp4"), &snapshot.layout, &plan).unwrap();
    assert!(
        expected == file,
        "output differs from the timeline-less path"
    );
}

#[test]
fn unused_middle_slot_is_left_out_and_slots_are_named() {
    let dir = TempDir::new("tl-gap");
    let mut buffer = ram_buffer(12);
    let mut timeline = TrackTimeline::new();
    timeline.set(1, 0, owner("mix", "Mix"));
    timeline.set(2, 0, None);
    timeline.set(3, 5 * SEC, owner("7:app:game", "Game"));
    timeline.set(4, 0, None);
    timeline.set(5, 0, None);
    let (saved, file) = export(&mut buffer, timeline, dir.path());
    assert_eq!(audio_count(&saved), 2);
    assert_clip(&parse(&file), &[("Mix", 1), ("Game", 3)]);
}

#[test]
fn dropped_mix_makes_the_first_slot_the_default_audio() {
    let dir = TempDir::new("tl-nomix");
    let mut buffer = ram_buffer(12);
    let mut timeline = TrackTimeline::new();
    timeline.set(1, 0, None);
    timeline.set(2, 0, owner("1:mic", "Microphone"));
    timeline.set(3, 0, owner("2:game", "Game"));
    timeline.set(4, 0, None);
    timeline.set(5, 0, None);
    let (saved, file) = export(&mut buffer, timeline, dir.path());
    assert_eq!(audio_count(&saved), 2);
    assert_clip(&parse(&file), &[("Microphone", 2), ("Game", 3)]);
}

#[test]
fn shared_slot_lists_the_owners_of_the_exported_interval_only() {
    let dir = TempDir::new("tl-shared");
    let mut buffer = ram_buffer(12);
    let mut timeline = TrackTimeline::new();
    timeline.set(1, 0, owner("mix", "Mix"));
    // Slot 1: A leaves before the clip starts (8 s), B is there from 6 s to
    // 10 s, then C: "B / C".
    timeline.set(2, 0, owner("a", "A"));
    timeline.set(2, 6 * SEC, owner("b", "Discord / Spotify"));
    timeline.set(2, 10 * SEC, owner("c", "Chrome"));
    // Slot 2: D leaves exactly at the clip start: not in the clip at all.
    timeline.set(3, 0, owner("d", "D"));
    timeline.set(3, 8 * SEC, None);
    // Slot 3: E arrives exactly at the clip end (12 s): not in the clip.
    timeline.set(4, 12 * SEC, owner("e", "E"));
    timeline.set(5, 0, None);
    let (saved, file) = export(&mut buffer, timeline, dir.path());
    assert_eq!(audio_count(&saved), 2);
    assert_clip(
        &parse(&file),
        &[("Mix", 1), ("Discord / Spotify / Chrome", 2)],
    );
}

#[test]
fn only_the_mix_used() {
    let dir = TempDir::new("tl-mix");
    let mut buffer = ram_buffer(12);
    let mut timeline = TrackTimeline::new();
    timeline.set(1, 0, owner("mix", "Mix"));
    for slot in 2..=5 {
        timeline.set(slot, 0, None);
    }
    let (saved, file) = export(&mut buffer, timeline, dir.path());
    assert_eq!(audio_count(&saved), 1);
    assert_clip(&parse(&file), &[("Mix", 1)]);
}

#[test]
fn nothing_used_writes_a_valid_video_only_clip() {
    let dir = TempDir::new("tl-none");
    let mut buffer = ram_buffer(12);
    let mut timeline = TrackTimeline::new();
    for slot in 1..=5 {
        timeline.set(slot, 0, None);
    }
    let (saved, file) = export(&mut buffer, timeline, dir.path());
    assert_eq!(audio_count(&saved), 0);
    assert_eq!(saved.video_frames, 40);
    assert_clip(&parse(&file), &[]);
}

#[test]
fn disk_backed_snapshots_resolve_and_name_the_same_way() {
    let root = TempDir::new("tl-disk-root");
    let dir = TempDir::new("tl-disk");
    // GOPs of about 150 KiB against a 256 KiB RAM budget: older ones spill.
    let mut buffer = ReplayBuffer::new(
        ReplayConfig {
            duration: Duration::from_secs(60),
            memory_limit_bytes: 256 << 10,
            disk: Some(DiskConfig {
                root: root.path().to_path_buf(),
                max_bytes: 256 << 20,
            }),
        },
        slot_layout(),
    )
    .unwrap();
    let packets = stream(40, 100 << 10, 2 << 10);
    let mut last_gop = 0;
    for packet in packets {
        if packet.track == 0 && packet.keyframe && packet.pts / SEC / 2 != last_gop {
            last_gop = packet.pts / SEC / 2;
            // Pace like a real capture so the spill thread keeps up.
            wait_for(Duration::from_secs(20), || {
                buffer.stats().ram_bytes <= 400 << 10
            });
        }
        buffer.push(packet).unwrap();
    }
    assert!(
        wait_for(Duration::from_secs(20), || buffer.stats().disk_gops > 0),
        "nothing spilled: {:?}",
        buffer.stats()
    );

    // Clip of the last 24 s of 40 s: [16 s, 40 s). The snapshot's first
    // GOPs (audio lookback and keyframe reserve) come from disk.
    let snapshot: ReplaySnapshot = buffer.snapshot(Duration::from_secs(24)).unwrap();
    assert!(
        snapshot
            .gops
            .iter()
            .any(|g| matches!(g, GopRef::Disk { .. })),
        "snapshot has no disk GOP"
    );
    let mut timeline = TrackTimeline::new();
    timeline.set(1, 0, owner("mix", "Mix"));
    timeline.set(2, 0, owner("a", "Left early"));
    timeline.set(2, 10 * SEC, None);
    timeline.set(3, 0, owner("b", "Spotify"));
    timeline.set(3, 30 * SEC, owner("c", "Discord"));
    timeline.set(4, 0, None);
    timeline.set(5, 0, None);
    let saved = export_clip(&ExportJob {
        snapshot: snapshot.with_timeline(timeline),
        final_path: dir.path().join("disk.mp4"),
    })
    .unwrap();
    assert_eq!(audio_count(&saved), 2);
    let file = std::fs::read(dir.path().join("disk.mp4")).unwrap();
    let mp4 = parse(&file);
    assert_eq!(mp4.tracks.len(), 3);
    assert_eq!(mp4.next_track_id, 4);
    assert_eq!(mp4.tracks[1].udta_name, "Mix");
    assert_eq!(mp4.tracks[2].udta_name, "Spotify / Discord");
    assert_eq!(mp4.tracks[2].id, 3);
    assert_eq!(mp4.tracks[1].flags, 7);
    assert_eq!(mp4.tracks[2].flags, 1);
    assert_eq!(mp4.mdat_len, mp4.sample_bytes);
    assert!(mp4.tracks[1].samples.iter().all(|s| s[0] == 1));
    assert!(mp4.tracks[2].samples.iter().all(|s| s[0] == 3));
    drop(buffer);
}

#[test]
fn snapshots_without_a_timeline_stay_static() {
    let mut buffer = ram_buffer(12);
    let snapshot = buffer.snapshot(Duration::from_secs(4)).unwrap();
    assert!(snapshot.timeline.is_empty());
}
