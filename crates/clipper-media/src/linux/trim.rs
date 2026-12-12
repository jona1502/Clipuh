//! Non-destructive clip trimming for Linux: stream-copies a time range of an
//! MP4 into a new MP4 without re-encoding.
//!
//! Unlike the Windows backend (Media Foundation source reader and sink
//! writer) this one needs no media framework: the clip's own sample tables are
//! read in pure Rust ([`mp4`]) and the selected packets are written with the
//! `clipper-replay` MP4 writer, the same muxer that writes replay clips. The
//! module also hosts the pieces the other Linux modules share: GStreamer
//! start-up, the MP4 reader and the packet-to-file plumbing.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use clipper_replay::mp4::write_mp4;
use clipper_replay::plan::{ClipPlan, TrackPlan};
use clipper_replay::{
    CodecConfig, EncodedPacket, ReplayError, StreamLayout, TICKS_PER_SECOND, Ticks, TrackInfo,
};

const MIN_LEN: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq)]
pub struct MediaInfo {
    pub duration: Duration,
    pub width: u32,
    pub height: u32,
    pub audio_tracks: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrimOutcome {
    pub path: PathBuf,
    /// Actual start in the source (keyframe at or before the request).
    pub start: Duration,
    pub duration: Duration,
}

#[derive(Debug)]
pub enum TrimError {
    SourceMissing,
    InvalidRange,
    /// Destination equals source or already exists.
    DestinationExists,
    Cancelled,
    Media(String),
    Io(std::io::Error),
}

impl std::fmt::Display for TrimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceMissing => f.write_str("the clip file could not be found"),
            Self::InvalidRange => f.write_str("the selected range is not valid"),
            Self::DestinationExists => f.write_str("a file with that name already exists"),
            Self::Cancelled => f.write_str("the export was cancelled"),
            Self::Media(detail) => write!(f, "the clip could not be processed: {detail}"),
            Self::Io(error) => write!(f, "file error: {error}"),
        }
    }
}

impl std::error::Error for TrimError {}

impl From<std::io::Error> for TrimError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ReplayError> for TrimError {
    fn from(error: ReplayError) -> Self {
        match error {
            ReplayError::Io { source, .. } => Self::Io(source),
            other => Self::Media(other.to_string()),
        }
    }
}

impl From<gstreamer::glib::Error> for TrimError {
    fn from(error: gstreamer::glib::Error) -> Self {
        Self::Media(error.to_string())
    }
}

impl From<gstreamer::glib::BoolError> for TrimError {
    fn from(error: gstreamer::glib::BoolError) -> Self {
        Self::Media(error.to_string())
    }
}

pub(crate) fn media_error(message: impl Into<String>) -> TrimError {
    TrimError::Media(message.into())
}

/// Initialises GStreamer once per process. Cheap afterwards.
pub(crate) fn init() -> Result<(), TrimError> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| {
        gstreamer::init().map_err(|error| format!("GStreamer is not available: {error}"))
    })
    .clone()
    .map_err(TrimError::Media)
}

pub(crate) fn ticks(duration: Duration) -> Ticks {
    i64::try_from(duration.as_nanos() / 100).unwrap_or(i64::MAX)
}

pub(crate) fn duration_of(ticks: Ticks) -> Duration {
    Duration::from_nanos(ticks.max(0) as u64 * 100)
}

// ------------------------------------------------------------------ MP4

/// Pure-Rust MP4 reader: stream layout, track names and sample tables.
pub(crate) mod mp4 {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};

    /// Larger movie headers are refused (a clip's is a few hundred KiB).
    const MAX_MOOV: u64 = 512 << 20;
    const MAX_SAMPLES: u64 = 50_000_000;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Kind {
        Video,
        Audio,
        Other,
    }

    #[derive(Clone, Debug)]
    pub struct Sample {
        pub offset: u64,
        pub size: u32,
        /// Decode and composition time in media timescale units.
        pub dts: i64,
        pub cts: i64,
        pub duration: u32,
        pub sync: bool,
    }

    #[derive(Clone, Debug)]
    pub struct Track {
        /// Position among all `trak` boxes (the stream index of the editor).
        pub index: u32,
        pub kind: Kind,
        pub timescale: u32,
        /// `udta/name`, else a non-generic handler name, else empty.
        pub name: String,
        pub codec: [u8; 4],
        pub width: u32,
        pub height: u32,
        pub channels: u16,
        pub sample_rate: u32,
        /// H.264: first SPS, every PPS, NAL length field size.
        pub sps: Vec<u8>,
        pub pps: Vec<Vec<u8>>,
        pub nal_length: u8,
        /// AAC AudioSpecificConfig.
        pub asc: Vec<u8>,
        /// First edit: media time (track units) shown at the edit's start.
        pub media_time: i64,
        /// Empty edit in front of the media, in 100 ns ticks.
        pub lead: Ticks,
        pub samples: Vec<Sample>,
    }

    impl Track {
        /// Media units to 100 ns ticks (rounded).
        pub fn ticks(&self, units: i64) -> Ticks {
            let scale = i128::from(self.timescale.max(1));
            let ticks = i128::from(TICKS_PER_SECOND);
            let value = i128::from(units) * ticks;
            let half = scale / 2;
            let rounded = if value >= 0 {
                (value + half) / scale
            } else {
                (value - half) / scale
            };
            rounded.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
        }

        /// Presentation time of `sample` on the clip timeline.
        pub fn pts(&self, sample: &Sample) -> Ticks {
            self.ticks(sample.cts - self.media_time) + self.lead
        }

        pub fn dts(&self, sample: &Sample) -> Ticks {
            self.ticks(sample.dts - self.media_time) + self.lead
        }

        pub fn duration(&self, sample: &Sample) -> Ticks {
            self.ticks(i64::from(sample.duration)).max(1)
        }
    }

    #[derive(Clone, Debug)]
    pub struct Movie {
        pub duration: Duration,
        pub tracks: Vec<Track>,
    }

    impl Movie {
        pub fn video(&self) -> Option<&Track> {
            self.tracks.iter().find(|t| t.kind == Kind::Video)
        }

        pub fn audio(&self) -> impl Iterator<Item = &Track> {
            self.tracks.iter().filter(|t| t.kind == Kind::Audio)
        }
    }

    fn be16(data: &[u8], at: usize) -> Option<u16> {
        Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
    }
    fn be32(data: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
    }
    fn be64(data: &[u8], at: usize) -> Option<u64> {
        Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
    }

    /// Child boxes of `data`; stops at the first malformed header.
    fn walk(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut out = Vec::new();
        let mut at = 0usize;
        while at + 8 <= data.len() {
            let size = u64::from(be32(data, at).unwrap_or(0));
            let kind: [u8; 4] = data[at + 4..at + 8].try_into().unwrap_or_default();
            let (head, total) = match size {
                1 => match be64(data, at + 8) {
                    Some(total) => (16usize, total),
                    None => break,
                },
                0 => (8, (data.len() - at) as u64),
                size => (8, size),
            };
            if total < head as u64 || at as u64 + total > data.len() as u64 {
                break;
            }
            out.push((kind, &data[at + head..at + total as usize]));
            at += total as usize;
        }
        out
    }

    fn find<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
        walk(data)
            .into_iter()
            .find_map(|(k, body)| (&k == kind).then_some(body))
    }

    /// The payload of the `moov` box, read without touching `mdat`.
    fn read_moov(file: &mut File) -> Result<Vec<u8>, String> {
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        let mut at = 0u64;
        while at + 8 <= len {
            let mut head = [0u8; 16];
            file.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
            let got = file.read(&mut head).map_err(|e| e.to_string())?;
            if got < 8 {
                break;
            }
            let size = u64::from(u32::from_be_bytes(head[..4].try_into().unwrap_or_default()));
            let (header, total) = match size {
                1 if got >= 16 => (
                    16,
                    u64::from_be_bytes(head[8..16].try_into().unwrap_or_default()),
                ),
                0 => (8, len - at),
                size => (8, size),
            };
            if total < header || at + total > len {
                return Err("the file is truncated or not an MP4 clip".into());
            }
            if &head[4..8] == b"moov" {
                if total - header > MAX_MOOV {
                    return Err("the movie header is too large".into());
                }
                let mut body = vec![0u8; (total - header) as usize];
                file.seek(SeekFrom::Start(at + header))
                    .map_err(|e| e.to_string())?;
                file.read_exact(&mut body).map_err(|e| e.to_string())?;
                return Ok(body);
            }
            at += total;
        }
        Err("the file is not a finished MP4 clip".into())
    }

    /// Reads track metadata; sample tables only when `samples` is set.
    pub fn read(path: &Path, samples: bool) -> Result<Movie, String> {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let moov = read_moov(&mut file)?;
        parse(&moov, samples)
    }

    pub fn parse(moov: &[u8], samples: bool) -> Result<Movie, String> {
        let mvhd = find(moov, b"mvhd").ok_or("the clip has no movie header")?;
        let version = mvhd.first().copied().unwrap_or(0);
        let (scale, units) = if version == 1 {
            (be32(mvhd, 20), be64(mvhd, 24))
        } else {
            (be32(mvhd, 12), be32(mvhd, 16).map(u64::from))
        };
        let (Some(movie_scale), Some(units)) = (scale.filter(|s| *s > 0), units) else {
            return Err("invalid movie header".into());
        };
        let duration = Duration::from_nanos(
            (u128::from(units) * 1_000_000_000 / u128::from(movie_scale)).min(u128::from(u64::MAX))
                as u64,
        );
        let mut tracks = Vec::new();
        for (index, (kind, body)) in walk(moov)
            .into_iter()
            .filter(|(kind, _)| kind == b"trak")
            .enumerate()
        {
            debug_assert_eq!(&kind, b"trak");
            tracks.push(parse_track(index as u32, body, movie_scale, samples)?);
        }
        Ok(Movie { duration, tracks })
    }

    fn parse_track(
        index: u32,
        trak: &[u8],
        movie_scale: u32,
        samples: bool,
    ) -> Result<Track, String> {
        let bad = |what: &str| format!("invalid track {index}: {what}");
        let mdia = find(trak, b"mdia").ok_or_else(|| bad("no media box"))?;
        let mdhd = find(mdia, b"mdhd").ok_or_else(|| bad("no media header"))?;
        let timescale = if mdhd.first() == Some(&1) {
            be32(mdhd, 20)
        } else {
            be32(mdhd, 12)
        }
        .filter(|s| *s > 0)
        .ok_or_else(|| bad("invalid timescale"))?;
        let hdlr = find(mdia, b"hdlr").unwrap_or_default();
        let handler: [u8; 4] = hdlr
            .get(8..12)
            .and_then(|h| h.try_into().ok())
            .unwrap_or_default();
        let kind = match &handler {
            b"vide" => Kind::Video,
            b"soun" => Kind::Audio,
            _ => Kind::Other,
        };
        let text = |bytes: &[u8]| {
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end])
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(128)
                .collect::<String>()
        };
        let generic = |name: &str| matches!(name, "VideoHandler" | "SoundHandler" | "");
        let mut name = find(trak, b"udta")
            .and_then(|udta| find(udta, b"name"))
            .map(text)
            .unwrap_or_default();
        if generic(&name) {
            name = hdlr.get(24..).map(text).unwrap_or_default();
        }
        if generic(&name) {
            name.clear();
        }

        let mut track = Track {
            index,
            kind,
            timescale,
            name,
            codec: [0; 4],
            width: 0,
            height: 0,
            channels: 0,
            sample_rate: 0,
            sps: Vec::new(),
            pps: Vec::new(),
            nal_length: 4,
            asc: Vec::new(),
            media_time: 0,
            lead: 0,
            samples: Vec::new(),
        };

        if let Some(tkhd) = find(trak, b"tkhd") {
            let at = if tkhd.first() == Some(&1) { 88 } else { 76 };
            track.width = be32(tkhd, at).unwrap_or(0) >> 16;
            track.height = be32(tkhd, at + 4).unwrap_or(0) >> 16;
        }

        let stbl = find(mdia, b"minf")
            .and_then(|minf| find(minf, b"stbl"))
            .ok_or_else(|| bad("no sample table"))?;
        if let Some(stsd) = find(stbl, b"stsd") {
            parse_entry(&mut track, stsd.get(8..).unwrap_or_default());
        }
        if let Some(elst) = find(trak, b"edts").and_then(|edts| find(edts, b"elst")) {
            parse_edits(&mut track, elst, movie_scale);
        }
        if samples {
            track.samples = sample_table(stbl, index)?;
        }
        Ok(track)
    }

    const FREQUENCIES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];

    fn parse_entry(track: &mut Track, entries: &[u8]) {
        let Some((codec, entry)) = walk(entries).into_iter().next() else {
            return;
        };
        track.codec = codec;
        match track.kind {
            Kind::Video => {
                if let (Some(w), Some(h)) = (be16(entry, 24), be16(entry, 26)) {
                    track.width = u32::from(w);
                    track.height = u32::from(h);
                }
                if let Some(avcc) = entry.get(78..).and_then(|c| find(c, b"avcC")) {
                    parse_avcc(track, avcc);
                }
            }
            Kind::Audio => {
                let version = be16(entry, 8).unwrap_or(0);
                track.channels = be16(entry, 16).unwrap_or(0);
                track.sample_rate = be32(entry, 24).unwrap_or(0) >> 16;
                let skip = if version == 1 { 44 } else { 28 };
                let children = entry.get(skip..).unwrap_or_default();
                let esds = find(children, b"esds")
                    .or_else(|| find(children, b"wave").and_then(|wave| find(wave, b"esds")));
                if let Some(esds) = esds {
                    track.asc = parse_esds(esds.get(4..).unwrap_or_default());
                }
                if let [first, second, ..] = track.asc[..] {
                    let bits = u16::from(first) << 8 | u16::from(second);
                    let rate = FREQUENCIES.get(usize::from((bits >> 7) & 0xF)).copied();
                    let channels = (bits >> 3) & 0xF;
                    if let Some(rate) = rate {
                        track.sample_rate = rate;
                    }
                    if channels != 0 {
                        track.channels = if channels == 7 { 8 } else { channels };
                    }
                }
                if track.sample_rate == 0 {
                    track.sample_rate = track.timescale;
                }
            }
            Kind::Other => {}
        }
    }

    fn parse_avcc(track: &mut Track, avcc: &[u8]) {
        track.nal_length = avcc.get(4).map_or(4, |b| (b & 3) + 1);
        let mut at = 6usize;
        for n in 0..avcc.get(5).map_or(0, |b| b & 0x1F) {
            let Some(len) = be16(avcc, at) else { return };
            let Some(sps) = avcc.get(at + 2..at + 2 + usize::from(len)) else {
                return;
            };
            if n == 0 {
                track.sps = sps.to_vec();
            }
            at += 2 + usize::from(len);
        }
        let count = avcc.get(at).copied().unwrap_or(0);
        at += 1;
        for _ in 0..count {
            let Some(len) = be16(avcc, at) else { return };
            let Some(pps) = avcc.get(at + 2..at + 2 + usize::from(len)) else {
                return;
            };
            track.pps.push(pps.to_vec());
            at += 2 + usize::from(len);
        }
    }

    /// `(tag, body)` of the MPEG-4 descriptor at `*at`.
    fn descriptor<'a>(data: &'a [u8], at: &mut usize) -> Option<(u8, &'a [u8])> {
        let tag = *data.get(*at)?;
        let mut len = 0usize;
        let mut pos = *at + 1;
        for _ in 0..4 {
            let byte = *data.get(pos)?;
            pos += 1;
            len = len << 7 | usize::from(byte & 0x7F);
            if byte & 0x80 == 0 {
                break;
            }
        }
        let body = data.get(pos..pos + len)?;
        *at = pos + len;
        Some((tag, body))
    }

    fn parse_esds(data: &[u8]) -> Vec<u8> {
        let mut at = 0;
        let Some((0x03, es)) = descriptor(data, &mut at) else {
            return Vec::new();
        };
        let flags = es.get(2).copied().unwrap_or(0);
        let mut pos = 3usize;
        if flags & 0x80 != 0 {
            pos += 2;
        }
        if flags & 0x40 != 0 {
            pos += 1 + usize::from(es.get(pos).copied().unwrap_or(0));
        }
        if flags & 0x20 != 0 {
            pos += 2;
        }
        let rest = es.get(pos..).unwrap_or_default();
        let mut at = 0;
        while let Some((tag, body)) = descriptor(rest, &mut at) {
            if tag != 0x04 {
                continue;
            }
            let inner = body.get(13..).unwrap_or_default();
            let mut at = 0;
            while let Some((tag, config)) = descriptor(inner, &mut at) {
                if tag == 0x05 {
                    return config.to_vec();
                }
            }
        }
        Vec::new()
    }

    /// Only the first real edit is honoured (what every Clipuh writer
    /// produces): an optional empty edit (`lead`), then the media start.
    fn parse_edits(track: &mut Track, elst: &[u8], movie_scale: u32) {
        let version = elst.first().copied().unwrap_or(0);
        let count = be32(elst, 4).unwrap_or(0) as usize;
        let mut at = 8usize;
        for _ in 0..count.min(4) {
            let (segment, media, step) = if version == 1 {
                (
                    be64(elst, at).map(|v| v as i64),
                    be64(elst, at + 8).map(|v| v as i64),
                    20,
                )
            } else {
                (
                    be32(elst, at).map(i64::from),
                    be32(elst, at + 4).map(|v| i64::from(v as i32)),
                    12,
                )
            };
            at += step;
            let (Some(segment), Some(media)) = (segment, media) else {
                return;
            };
            if media < 0 {
                let ticks = i128::from(segment) * i128::from(TICKS_PER_SECOND)
                    / i128::from(movie_scale.max(1));
                track.lead += ticks as Ticks;
            } else {
                track.media_time = media;
                return;
            }
        }
    }

    fn sample_table(stbl: &[u8], index: u32) -> Result<Vec<Sample>, String> {
        let bad = |what: &str| format!("invalid sample table of track {index}: {what}");
        let table = |kind: &[u8; 4]| find(stbl, kind);
        let stsz = table(b"stsz").ok_or_else(|| bad("no sample sizes"))?;
        let fixed = be32(stsz, 4).ok_or_else(|| bad("stsz"))?;
        let count = u64::from(be32(stsz, 8).ok_or_else(|| bad("stsz"))?);
        if count > MAX_SAMPLES {
            return Err(bad("too many samples"));
        }
        let count = count as usize;
        let size = |i: usize| -> Option<u32> {
            if fixed != 0 {
                Some(fixed)
            } else {
                be32(stsz, 12 + i * 4)
            }
        };

        let stts = table(b"stts").ok_or_else(|| bad("no sample durations"))?;
        let mut deltas = Vec::with_capacity(count);
        for entry in 0..be32(stts, 4).unwrap_or(0) as usize {
            let (Some(n), Some(delta)) = (be32(stts, 8 + entry * 8), be32(stts, 12 + entry * 8))
            else {
                return Err(bad("stts"));
            };
            for _ in 0..n {
                if deltas.len() >= count {
                    break;
                }
                deltas.push(delta);
            }
        }
        if deltas.len() < count {
            return Err(bad("stts is shorter than the sample count"));
        }

        let mut offsets = Vec::with_capacity(count);
        {
            let chunk_offsets: Vec<u64> = if let Some(stco) = table(b"stco") {
                (0..be32(stco, 4).unwrap_or(0) as usize)
                    .map(|i| be32(stco, 8 + i * 4).map(u64::from))
                    .collect::<Option<_>>()
                    .ok_or_else(|| bad("stco"))?
            } else if let Some(co64) = table(b"co64") {
                (0..be32(co64, 4).unwrap_or(0) as usize)
                    .map(|i| be64(co64, 8 + i * 8))
                    .collect::<Option<_>>()
                    .ok_or_else(|| bad("co64"))?
            } else {
                return Err(bad("no chunk offsets"));
            };
            let stsc = table(b"stsc").ok_or_else(|| bad("no sample-to-chunk table"))?;
            let runs: Vec<(u32, u32)> = (0..be32(stsc, 4).unwrap_or(0) as usize)
                .map(|i| Some((be32(stsc, 8 + i * 12)?, be32(stsc, 12 + i * 12)?)))
                .collect::<Option<_>>()
                .ok_or_else(|| bad("stsc"))?;
            let mut sample = 0usize;
            'chunks: for (chunk, &base) in chunk_offsets.iter().enumerate() {
                let number = chunk as u32 + 1;
                let per_chunk = runs
                    .iter()
                    .rev()
                    .find(|(first, _)| *first <= number)
                    .map_or(0, |(_, n)| *n);
                let mut at = base;
                for _ in 0..per_chunk {
                    if sample >= count {
                        break 'chunks;
                    }
                    offsets.push(at);
                    at += u64::from(size(sample).ok_or_else(|| bad("stsz"))?);
                    sample += 1;
                }
            }
            if offsets.len() < count {
                return Err(bad("fewer chunks than samples"));
            }
        }

        let mut offsets_composition = vec![0i64; count];
        if let Some(ctts) = table(b"ctts") {
            let signed = ctts.first() == Some(&1);
            let mut sample = 0usize;
            for entry in 0..be32(ctts, 4).unwrap_or(0) as usize {
                let (Some(n), Some(offset)) =
                    (be32(ctts, 8 + entry * 8), be32(ctts, 12 + entry * 8))
                else {
                    return Err(bad("ctts"));
                };
                let offset = if signed {
                    i64::from(offset as i32)
                } else {
                    i64::from(offset)
                };
                for _ in 0..n {
                    if sample >= count {
                        break;
                    }
                    offsets_composition[sample] = offset;
                    sample += 1;
                }
            }
        }
        let sync: Option<Vec<u32>> = table(b"stss").map(|stss| {
            (0..be32(stss, 4).unwrap_or(0) as usize)
                .filter_map(|i| be32(stss, 8 + i * 4))
                .collect()
        });

        let mut out = Vec::with_capacity(count);
        let mut dts = 0i64;
        for i in 0..count {
            out.push(Sample {
                offset: offsets[i],
                size: size(i).ok_or_else(|| bad("stsz"))?,
                dts,
                cts: dts + offsets_composition[i],
                duration: deltas[i],
                sync: sync
                    .as_ref()
                    .is_none_or(|keys| keys.binary_search(&(i as u32 + 1)).is_ok()),
            });
            dts += i64::from(deltas[i]);
        }
        Ok(out)
    }
}

// --------------------------------------------------------- shared plumbing

/// A clip's streams as the replay muxer sees them.
pub(crate) struct Source {
    pub movie: mp4::Movie,
    /// Track 0 is the video, tracks 1.. the AAC audio, in file order.
    pub layout: StreamLayout,
    /// Index into `movie.tracks` of every layout track.
    pub tracks: Vec<usize>,
}

/// Opens `path` as an H.264/AAC clip. Everything else (other codecs, more
/// than one video stream, non-length-prefixed NAL units) is reported, never
/// silently dropped.
pub(crate) fn open_source(path: &Path) -> Result<Source, TrimError> {
    if !path.is_file() {
        return Err(TrimError::SourceMissing);
    }
    let movie = mp4::read(path, true).map_err(TrimError::Media)?;
    let videos: Vec<_> = movie
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.kind == mp4::Kind::Video)
        .collect();
    let [(video_at, video)] = videos[..] else {
        return Err(media_error(if videos.is_empty() {
            "the clip has no video"
        } else {
            "clips with more than one video stream are not supported"
        }));
    };
    if !matches!(&video.codec, b"avc1" | b"avc3") || video.sps.len() < 4 || video.pps.is_empty() {
        return Err(media_error("the video is not H.264 in an MP4 container"));
    }
    if video.nal_length != 4 {
        return Err(media_error("unsupported H.264 NAL unit length field"));
    }
    if video.samples.is_empty() {
        return Err(media_error(
            "the clip has no video samples (fragmented MP4?)",
        ));
    }
    let mut tracks = vec![video_at];
    let mut infos = vec![TrackInfo {
        codec: CodecConfig::H264 {
            width: video.width,
            height: video.height,
            sps: video.sps.clone(),
            pps: video.pps[0].clone(),
            extra_pps: video.pps[1..].to_vec(),
        },
        label: "Video".into(),
    }];
    for (at, track) in movie
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.kind == mp4::Kind::Audio)
    {
        if &track.codec != b"mp4a" || track.asc.is_empty() {
            return Err(media_error("only AAC audio tracks are supported"));
        }
        tracks.push(at);
        infos.push(TrackInfo {
            codec: CodecConfig::Aac {
                sample_rate: track.sample_rate,
                channels: track.channels.max(1),
                audio_specific_config: track.asc.clone(),
            },
            label: track.name.clone(),
        });
    }
    Ok(Source {
        movie,
        layout: StreamLayout { tracks: infos },
        tracks,
    })
}

impl Source {
    /// One packet per requested sample (payload read from `file`).
    pub fn packets(
        &self,
        file: &File,
        layout_track: usize,
        range: std::ops::Range<usize>,
        cancel: &AtomicBool,
    ) -> Result<Vec<EncodedPacket>, TrimError> {
        use std::os::unix::fs::FileExt;
        let track = &self.movie.tracks[self.tracks[layout_track]];
        let mut out = Vec::with_capacity(range.len());
        for sample in &track.samples[range] {
            if cancel.load(Ordering::Relaxed) {
                return Err(TrimError::Cancelled);
            }
            let mut data = vec![0u8; sample.size as usize];
            file.read_exact_at(&mut data, sample.offset)
                .map_err(|_| media_error("the clip is truncated"))?;
            let video = layout_track == 0;
            out.push(EncodedPacket {
                track: layout_track as u8,
                pts: track.pts(sample),
                dts: if video {
                    track.dts(sample)
                } else {
                    track.pts(sample)
                },
                duration: track.duration(sample),
                keyframe: video && sample.sync || !video,
                data: Arc::from(data),
            });
        }
        Ok(out)
    }
}

/// Packets of one audio track for the plan.
pub(crate) struct AudioPackets {
    /// Index into the layout (1-based).
    pub track: u8,
    pub label: Option<String>,
    /// Presentation order.
    pub packets: Vec<EncodedPacket>,
}

/// Builds the muxer plan for `video` (decode order, starting with the
/// keyframe that is presentation time `start`) and the audio packets around
/// it. Same rules as `clipper_replay::plan`: the first audio packet may begin
/// before the video (`media_time`) or after it (`lead`); a track with nothing
/// in range is left out.
pub(crate) fn build_plan(
    video: Vec<EncodedPacket>,
    audio: Vec<AudioPackets>,
    start: Ticks,
) -> Result<ClipPlan, TrimError> {
    let first = video.first().ok_or(TrimError::InvalidRange)?;
    let video_end = video
        .iter()
        .map(EncodedPacket::end)
        .max()
        .ok_or(TrimError::InvalidRange)?;
    let duration = video_end - start;
    let video_plan = TrackPlan {
        track: StreamLayout::VIDEO_TRACK,
        media_time: start - first.dts,
        lead: 0,
        edit_duration: duration,
        label: None,
        samples: video,
    };
    let mut audio_plans = Vec::new();
    for AudioPackets {
        track,
        label,
        mut packets,
    } in audio
    {
        packets.retain(|packet| packet.end() > start && packet.pts < video_end);
        let (Some(first), Some(last)) = (packets.first(), packets.last()) else {
            continue;
        };
        let lead = (first.pts - start).max(0);
        let media_time = (start - first.pts).max(0);
        let span = (last.end() - first.pts - media_time).min(duration - lead);
        if span <= 0 {
            continue;
        }
        audio_plans.push(TrackPlan {
            track,
            media_time,
            lead,
            edit_duration: lead + span,
            label,
            samples: packets,
        });
    }
    Ok(ClipPlan {
        start_pts: start,
        duration,
        video: video_plan,
        audio: audio_plans,
    })
}

/// Writes `plan` to a new file at `path`.
pub(crate) fn write_clip(
    path: &Path,
    layout: &StreamLayout,
    plan: &ClipPlan,
) -> Result<(), TrimError> {
    use std::io::Write;
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    let mut out = BufWriter::with_capacity(1 << 20, file);
    write_mp4(&mut out, path, layout, plan)?;
    out.flush()?;
    out.into_inner()
        .map_err(|e| TrimError::Io(e.into_error()))?
        .sync_all()?;
    Ok(())
}

/// Moves the finished `partial` to `destination` without ever replacing an
/// existing file, including one that appeared while exporting.
pub(crate) fn publish(partial: &Path, destination: &Path) -> Result<(), TrimError> {
    match std::fs::hard_link(partial, destination) {
        Ok(()) => {
            let _ = std::fs::remove_file(partial);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(TrimError::DestinationExists)
        }
        // No hard links on this file system: fall back to a rename.
        Err(_) => {
            if destination.exists() {
                return Err(TrimError::DestinationExists);
            }
            std::fs::rename(partial, destination)?;
            Ok(())
        }
    }
}

pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

// ------------------------------------------------------------ public API

/// Reads duration, video size and audio track count without decoding.
pub fn probe(path: &Path) -> Result<MediaInfo, TrimError> {
    if !path.is_file() {
        return Err(TrimError::SourceMissing);
    }
    let movie = mp4::read(path, false).map_err(TrimError::Media)?;
    let (width, height) = movie.video().map_or((0, 0), |v| (v.width, v.height));
    Ok(MediaInfo {
        duration: movie.duration,
        width,
        height,
        audio_tracks: movie.audio().count(),
    })
}

/// `<stem> (trim 00m12s-00m45s).mp4` next to the source; adds ` 2`, ` 3`, ...
/// until the path doesn't exist. Never returns `source`.
pub fn export_path(source: &Path, start: Duration, end: Duration) -> PathBuf {
    let stem = source
        .file_stem()
        .map_or_else(|| "clip".into(), |s| s.to_string_lossy());
    let mmss = |d: Duration| format!("{:02}m{:02}s", d.as_secs() / 60, d.as_secs() % 60);
    let base = format!("{stem} (trim {}-{})", mmss(start), mmss(end));
    let dir = source.parent().unwrap_or(Path::new(""));
    let mut candidate = dir.join(format!("{base}.mp4"));
    let mut n = 2;
    while candidate == source || candidate.exists() {
        candidate = dir.join(format!("{base} {n}.mp4"));
        n += 1;
    }
    candidate
}

/// Copies `[start, end)` of `source` into `destination` without re-encoding.
/// Blocking: callers run it on a background thread. `progress` receives
/// 0.0..=1.0 (at most about every 1%); `cancel` is polled per sample.
///
/// Accuracy: the start snaps back to the previous keyframe (Clipper encodes a
/// keyframe every 2 s), so the export may begin up to ~2 s before the chosen
/// in-point. The end is frame-accurate without B-frames; with B-frames it can
/// end up to two frames early, because cutting at the first frame decoded
/// past the out-point never leaves a frame without its reference. The real
/// start is in the outcome. Every audio track is kept, cut to the video span.
pub fn trim(
    source: &Path,
    destination: &Path,
    start: Duration,
    end: Duration,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<TrimOutcome, TrimError> {
    if !source.is_file() {
        return Err(TrimError::SourceMissing);
    }
    let info = probe(source)?;
    // Players and the container may report the duration a few ms apart, so
    // an out-point at "the end" is clamped instead of rejected.
    let end = end.min(info.duration);
    if start >= end || end - start < MIN_LEN {
        return Err(TrimError::InvalidRange);
    }
    if same_file(source, destination) || destination.exists() {
        return Err(TrimError::DestinationExists);
    }
    let mut partial = destination.as_os_str().to_owned();
    partial.push(".partial.mp4");
    let partial = PathBuf::from(partial);

    let result = copy_range(source, &partial, start, end, progress, cancel).and_then(
        |(start_at, length)| {
            publish(&partial, destination)?;
            Ok(TrimOutcome {
                path: destination.to_owned(),
                start: start_at,
                duration: length,
            })
        },
    );
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

/// Stream-copies into `partial`, verifies it, and returns the actual start
/// and length of the copy.
fn copy_range(
    source: &Path,
    partial: &Path,
    start: Duration,
    end: Duration,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(Duration, Duration), TrimError> {
    let src = open_source(source)?;
    let file = File::open(source)?;
    let video = &src.movie.tracks[src.tracks[0]];
    let (start_ticks, end_ticks) = (ticks(start), ticks(end));

    // Video in decode order from the keyframe the cut starts at up to (not
    // including) the first frame that reaches past the out-point: later
    // B-frames may reference it, so keeping them would produce garbage.
    let keyframe = video
        .samples
        .iter()
        .enumerate()
        .filter(|(_, s)| s.sync)
        .map(|(i, s)| (i, video.pts(s)))
        .filter(|(_, pts)| *pts <= start_ticks)
        .max_by_key(|(_, pts)| *pts)
        .or_else(|| {
            video
                .samples
                .iter()
                .enumerate()
                .filter(|(_, s)| s.sync)
                .map(|(i, s)| (i, video.pts(s)))
                .min_by_key(|(_, pts)| *pts)
        })
        .ok_or_else(|| media_error("the video has no keyframes"))?;
    let (first, start_pts) = keyframe;
    if start_pts >= end_ticks {
        return Err(TrimError::InvalidRange);
    }
    let mut last = first;
    for (index, sample) in video.samples.iter().enumerate().skip(first) {
        if video.pts(sample) >= end_ticks {
            break;
        }
        last = index;
    }

    let mut video_packets = src.packets(&file, 0, first..last + 1, cancel)?;
    // Open-GOP leading pictures that precede the keyframe are undecodable.
    video_packets.retain(|p| p.pts >= start_pts);
    progress(0.1);

    let mut audio = Vec::new();
    let video_end = video_packets
        .iter()
        .map(EncodedPacket::end)
        .max()
        .ok_or(TrimError::InvalidRange)?;
    for layout_track in 1..src.layout.tracks.len() {
        let track = &src.movie.tracks[src.tracks[layout_track]];
        let overlapping = |sample: &mp4::Sample| {
            let pts = track.pts(sample);
            pts + track.duration(sample) > start_pts && pts < video_end
        };
        let Some(from) = track.samples.iter().position(overlapping) else {
            continue;
        };
        let to = track
            .samples
            .iter()
            .rposition(overlapping)
            .map_or(from, |i| i + 1);
        audio.push(AudioPackets {
            track: layout_track as u8,
            label: None,
            packets: src.packets(&file, layout_track, from..to, cancel)?,
        });
        progress(0.1 + 0.8 * layout_track as f32 / src.layout.tracks.len() as f32);
    }
    let expected_audio = src.movie.audio().count();
    if audio.len() != expected_audio {
        return Err(media_error(
            "an audio track has no samples in the selected range",
        ));
    }

    let plan = build_plan(video_packets, audio, start_pts)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(TrimError::Cancelled);
    }
    write_clip(partial, &src.layout, &plan)?;
    progress(1.0);

    let out = probe(partial)?;
    if out.duration.is_zero() || out.width == 0 || out.audio_tracks != expected_audio {
        return Err(media_error("the exported file failed verification"));
    }
    Ok((duration_of(start_pts), duration_of(plan.duration)))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Test scratch directory, removed by the caller.
    pub(crate) fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clipper-trim-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(crate) fn secs(s: f64) -> Duration {
        Duration::from_secs_f64(s)
    }

    /// Synthetic clip written with the replay muxer. The payloads are not
    /// decodable, which is all stream copying needs: 30 fps video with a
    /// keyframe every second, one 48 kHz AAC track per `audio` name, the
    /// frame number in the payload.
    pub(crate) fn write_fake_clip(path: &Path, seconds: u32, audio: &[&str]) {
        use clipper_replay::packet::TICKS_PER_SECOND as S;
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
        for name in audio {
            tracks.push(TrackInfo {
                codec: CodecConfig::Aac {
                    sample_rate: 48_000,
                    channels: 2,
                    audio_specific_config: vec![0x11, 0x90],
                },
                label: (*name).into(),
            });
        }
        let layout = StreamLayout { tracks };
        let frame = S / 30;
        let mut video = Vec::new();
        for n in 0..i64::from(seconds) * 30 {
            let key = n % 30 == 0;
            let mut data = vec![0, 0, 0, 5, if key { 0x65 } else { 0x41 }];
            data.extend_from_slice(&(n as u32).to_be_bytes());
            video.push(EncodedPacket {
                track: 0,
                pts: n * frame,
                dts: n * frame,
                duration: frame,
                keyframe: key,
                data: Arc::from(data),
            });
        }
        let total = i64::from(seconds) * S;
        let aac = 1024 * S / 48_000;
        let mut audio_tracks = Vec::new();
        for track in 1..=audio.len() {
            let packets: Vec<_> = (0..)
                .map(|n| n * aac)
                .take_while(|pts| *pts < total)
                .enumerate()
                .map(|(n, pts)| EncodedPacket {
                    track: track as u8,
                    pts,
                    dts: pts,
                    duration: aac,
                    keyframe: true,
                    data: Arc::from(vec![0x21, track as u8, (n >> 8) as u8, n as u8]),
                })
                .collect();
            audio_tracks.push(AudioPackets {
                track: track as u8,
                label: None,
                packets,
            });
        }
        let plan = build_plan(video, audio_tracks, 0).unwrap();
        write_clip(path, &layout, &plan).unwrap();
    }

    /// Real H.264 + AAC clip made by ffmpeg (test tooling only): 30 fps
    /// `testsrc2` with a keyframe every second, `audio` sine tracks (440 Hz
    /// and up, one per track) and optionally B-frames.
    pub(crate) fn ffmpeg_clip(path: &Path, seconds: u32, audio: usize, bframes: bool) {
        let mut command = std::process::Command::new("ffmpeg");
        command.args(["-v", "error", "-y", "-f", "lavfi", "-i"]);
        command.arg("testsrc2=size=320x240:rate=30");
        for n in 0..audio {
            command.args(["-f", "lavfi", "-i"]);
            command.arg(format!(
                "sine=frequency={}:sample_rate=48000",
                440 * (n + 1)
            ));
        }
        command.args(["-map", "0:v"]);
        for n in 0..audio {
            command.arg("-map").arg(format!("{}:a", n + 1));
        }
        command
            .args(["-t", &seconds.to_string(), "-c:v", "libx264", "-g", "30"])
            .args([
                "-keyint_min",
                "30",
                "-sc_threshold",
                "0",
                "-pix_fmt",
                "yuv420p",
            ])
            .args(["-bf", if bframes { "2" } else { "0" }])
            .args(["-c:a", "aac", "-b:a", "96k"])
            .arg(path);
        let status = command.status().expect("ffmpeg is installed");
        assert!(status.success(), "ffmpeg could not make the test clip");
    }

    /// `(pts, dts, keyframe)` of every packet of stream `index`, in file order.
    pub(crate) fn ffprobe_packets(path: &Path, index: usize) -> Vec<(f64, f64, bool)> {
        let output = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", &index.to_string()])
            .args([
                "-show_entries",
                "packet=pts_time,dts_time,flags",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .expect("ffprobe is installed");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.split(',');
                let pts = parts.next()?.parse().ok()?;
                let dts = parts.next()?.parse().ok()?;
                Some((pts, dts, parts.next()?.starts_with('K')))
            })
            .collect()
    }

    /// Decodes every stream; any message on stderr is a failure.
    pub(crate) fn assert_decodes_cleanly(path: &Path) {
        let output = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-f", "null", "-"])
            .output()
            .expect("ffmpeg is installed");
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn probe_reports_clip_properties() {
        let dir = temp_dir("probe");
        let clip = dir.join("clip.mp4");
        write_fake_clip(&clip, 4, &["Game", "Microphone"]);
        let info = probe(&clip).unwrap();
        assert!(
            (3.9..4.1).contains(&info.duration.as_secs_f64()),
            "{info:?}"
        );
        assert_eq!((info.width, info.height, info.audio_tracks), (320, 240, 2));
        let movie = mp4::read(&clip, false).unwrap();
        let names: Vec<_> = movie.audio().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Game", "Microphone"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trim_copies_range_keeps_every_track_and_leaves_source_untouched() {
        let dir = temp_dir("trim");
        let clip = dir.join("clip.mp4");
        write_fake_clip(&clip, 4, &["Game", "Microphone"]);
        let before = std::fs::read(&clip).unwrap();
        let out = export_path(&clip, secs(1.5), secs(3.0));
        let mut last = 0.0;
        let outcome = trim(
            &clip,
            &out,
            secs(1.5),
            secs(3.0),
            &mut |p| last = p,
            &cancel(),
        )
        .unwrap();
        assert_eq!(outcome.path, out);
        // Keyframes are one second apart: the cut starts at 1.0 s.
        assert_eq!(outcome.start, secs(1.0));
        assert_eq!(last, 1.0);
        let info = probe(&out).unwrap();
        assert!(
            (1.9..2.1).contains(&info.duration.as_secs_f64()),
            "{info:?}"
        );
        assert_eq!(info.audio_tracks, 2);
        assert_eq!(std::fs::read(&clip).unwrap(), before);
        assert!(!PathBuf::from(format!("{}.partial.mp4", out.display())).exists());

        // Frames 30..90 of the source, in order, and both audio tracks.
        let movie = mp4::read(&out, true).unwrap();
        let video = movie.video().unwrap();
        assert_eq!(video.samples.len(), 60);
        assert!(video.samples[0].sync);
        let names: Vec<_> = movie.audio().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["Game", "Microphone"]);
        let file = File::open(&out).unwrap();
        let mut payload = [0u8; 9];
        std::os::unix::fs::FileExt::read_exact_at(&file, &mut payload, video.samples[0].offset)
            .unwrap();
        assert_eq!(u32::from_be_bytes(payload[5..9].try_into().unwrap()), 30);
        for audio in movie.audio() {
            let seconds = audio
                .samples
                .iter()
                .map(|s| u64::from(s.duration))
                .sum::<u64>() as f64
                / 48_000.0;
            assert!((1.9..2.1).contains(&seconds), "{seconds}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trim_of_a_trim_is_stable() {
        let dir = temp_dir("trim-twice");
        let clip = dir.join("clip.mp4");
        write_fake_clip(&clip, 4, &["Game"]);
        let first = dir.join("first.mp4");
        trim(&clip, &first, secs(1.0), secs(4.0), &mut |_| {}, &cancel()).unwrap();
        let second = dir.join("second.mp4");
        let outcome = trim(
            &first,
            &second,
            secs(1.0),
            secs(2.5),
            &mut |_| {},
            &cancel(),
        )
        .unwrap();
        assert_eq!(outcome.start, secs(1.0));
        let info = probe(&second).unwrap();
        assert!(
            (1.4..1.6).contains(&info.duration.as_secs_f64()),
            "{info:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_bad_requests() {
        let dir = temp_dir("invalid");
        let clip = dir.join("clip.mp4");
        write_fake_clip(&clip, 2, &["Game"]);
        let go = |src: &Path, dst: &Path, a: f64, b: f64| {
            trim(src, dst, secs(a), secs(b), &mut |_| {}, &cancel())
        };
        let dst = dir.join("out.mp4");
        assert!(matches!(
            go(&clip, &dst, 1.5, 1.0),
            Err(TrimError::InvalidRange)
        ));
        // An out-point past the end is clamped; a range starting after it is invalid.
        assert!(matches!(
            go(&clip, &dst, 3.0, 4.0),
            Err(TrimError::InvalidRange)
        ));
        let missing = dir.join("nope.mp4");
        assert!(matches!(
            go(&missing, &dst, 0.0, 1.0),
            Err(TrimError::SourceMissing)
        ));
        assert!(matches!(
            go(&clip, &clip, 0.0, 1.0),
            Err(TrimError::DestinationExists)
        ));
        std::fs::write(&dst, b"keep").unwrap();
        assert!(matches!(
            go(&clip, &dst, 0.0, 1.0),
            Err(TrimError::DestinationExists)
        ));
        assert_eq!(std::fs::read(&dst).unwrap(), b"keep");
        assert!(go(&clip, &dir.join("late.mp4"), 1.5, 9.0).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_leaves_no_files() {
        let dir = temp_dir("cancel");
        let clip = dir.join("clip.mp4");
        write_fake_clip(&clip, 2, &["Game"]);
        let dst = dir.join("out.mp4");
        let cancelled = AtomicBool::new(true);
        let result = trim(&clip, &dst, secs(0.0), secs(1.0), &mut |_| {}, &cancelled);
        assert!(matches!(result, Err(TrimError::Cancelled)));
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["clip.mp4"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn export_path_avoids_source_and_existing_files() {
        let dir = temp_dir("names");
        let clip = dir.join("clip.mp4");
        let first = export_path(&clip, secs(12.0), secs(45.0));
        assert_eq!(first.file_name().unwrap(), "clip (trim 00m12s-00m45s).mp4");
        std::fs::write(&first, b"x").unwrap();
        let second = export_path(&clip, secs(12.0), secs(45.0));
        assert_eq!(
            second.file_name().unwrap(),
            "clip (trim 00m12s-00m45s) 2.mp4"
        );
        assert_ne!(second, clip);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "needs ffmpeg"]
    fn real_clip_trim_keeps_tracks_in_sync_and_decodes() {
        for bframes in [false, true] {
            let dir = temp_dir(if bframes { "real-b" } else { "real" });
            let clip = dir.join("clip.mp4");
            ffmpeg_clip(&clip, 6, 3, bframes);
            let out = dir.join("out.mp4");
            let outcome = trim(&clip, &out, secs(2.4), secs(4.6), &mut |_| {}, &cancel()).unwrap();
            assert_eq!(outcome.start, secs(2.0), "bframes {bframes}");
            assert_decodes_cleanly(&out);
            let video = ffprobe_packets(&out, 0);
            assert!(video[0].2, "starts on a keyframe");
            let frames = video.len();
            // 2.0 s start, last frame before 4.6 s: 78 frames (76 with B-frame loss).
            assert!(
                (frames == 78 && !bframes) || (76..=78).contains(&frames),
                "{frames} frames"
            );
            let first_pts = video.iter().map(|p| p.0).fold(f64::MAX, f64::min);
            assert!(first_pts.abs() < 0.001, "first pts {first_pts}");
            let (a, b, c) = (
                ffprobe_packets(&out, 1),
                ffprobe_packets(&out, 2),
                ffprobe_packets(&out, 3),
            );
            assert_eq!((a.len(), b.len()), (b.len(), c.len()));
            assert!(
                a.len() >= 120 && a.len() <= 126,
                "{} audio packets",
                a.len()
            );
            // Audio starts within one AAC frame of the video start.
            for track in [&a, &b, &c] {
                assert!(track[0].0.abs() < 0.03, "audio start {}", track[0].0);
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
