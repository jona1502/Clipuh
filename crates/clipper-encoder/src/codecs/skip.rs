//! Software "all-skip" H.264 pictures for repeated video slots.
//!
//! The replay buffer is constant frame rate. When the scene is static (or the
//! game renders below the target rate) the empty slots used to be filled by
//! converting the staged frame again and running a full hardware encode, which
//! costs the Video Encode engine the same as a real frame. A repeat does not
//! need an encoder: a P picture whose macroblocks are all `P_Skip` decodes to
//! an exact copy of the previous reference picture and is a few bytes long.
//! This module builds those pictures; it is platform independent and has no
//! Media Foundation dependency.
//!
//! # Why the pictures are valid (ITU-T H.264)
//!
//! * **Content.** `P_Skip` uses `refIdxL0 = 0` and a predicted motion vector
//!   that is zero when a neighbour is unavailable or has zero motion on
//!   `refIdxL0 = 0` (8.4.1.1). In an all-skip slice every neighbour is a
//!   skipped macroblock with zero motion, so by induction every vector is
//!   zero and the macroblock is a copy of `RefPicList0[0]`, the reference
//!   picture with the highest `PicNum` (8.2.4.2.1), i.e. the latest decoded
//!   reference picture. No residual is present. Deblocking has boundary
//!   strength 0 everywhere (same reference, same vector, no coefficients;
//!   8.7.2.1), and the slice also switches the filter off when the PPS allows
//!   it. The output is therefore bit exact to that reference picture.
//! * **Non-reference.** The picture has `nal_ref_idc = 0` (`nal_unit_type =
//!   1`), so it does not enter the DPB and the encoder's next real picture
//!   still finds exactly the references it was encoded against.
//! * **`frame_num`.** A non-reference picture after a reference picture gets
//!   `(PrevRefFrameNum + 1) % MaxFrameNum` (7.4.3); the encoder's next real
//!   picture carries the same value. Any number of skipped pictures in a row
//!   share it.
//! * **Entropy coding.** Real pictures are usually CABAC. A skip slice is
//!   written with CAVLC (`mb_skip_run = PicSizeInMbs`, one exp-Golomb code),
//!   which needs a PPS that differs from the encoder's only in
//!   `entropy_coding_mode_flag` and its id ([`SkipConfig::extra_pps`]). The
//!   entropy mode is a per-picture PPS property, so mixing is legal. The
//!   extra PPS is added to the stream's `avcC` record next to the encoder's.
//! * **Picture order count** (the part decoders are sensitive to). With
//!   `pic_order_cnt_type = 0` every picture needs a distinct POC that grows in
//!   output order, and the encoder's own numbering (steps of 2 per picture)
//!   leaves no room between two real pictures. The sequencer therefore gives
//!   each skipped picture the next POC and adds the number of skipped
//!   pictures to the `pic_order_cnt_lsb` of every later real picture of the
//!   GOP (a fixed-width field, patched in place). POC msb recovery needs the
//!   POC distance of two consecutive reference pictures to stay below
//!   `MaxPicOrderCntLsb / 2`, which bounds the run of skipped pictures
//!   ([`SkipConfig::max_run`]; 13 for the AMD encoder's 5-bit lsb). With
//!   `pic_order_cnt_type = 2` the POC follows `frame_num`, nothing is patched,
//!   and two non-reference pictures in a row are forbidden, so the run is 1.
//!   Type 1 is not supported.
//!
//! Anything this module cannot prove valid (interlaced, FMO, weighted
//! prediction, unparsable or unexpected headers, a non-reference real
//! picture, B slices) makes the session fall back to real encodes.

use std::collections::VecDeque;

/// Reason the stream is not eligible for skip pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unsupported(pub &'static str);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

// ---------------------------------------------------------------------------
// Bit reader / writer, emulation prevention
// ---------------------------------------------------------------------------

pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Position in bits.
    pub(crate) fn position(&self) -> usize {
        self.pos
    }

    pub(crate) fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos >> 3)?;
        let bit = (byte >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        Some(u32::from(bit))
    }

    pub(crate) fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | self.bit()?;
        }
        Some(value)
    }

    /// Unsigned exp-Golomb `ue(v)`.
    pub(crate) fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = self.bits(zeros)?;
        Some(((1u64 << zeros) - 1 + u64::from(rest)) as u32)
    }

    /// Signed exp-Golomb `se(v)`.
    pub(crate) fn se(&mut self) -> Option<i32> {
        let code = i64::from(self.ue()?);
        Some(if code & 1 == 1 {
            ((code + 1) / 2) as i32
        } else {
            (-(code / 2)) as i32
        })
    }
}

#[derive(Default)]
pub(crate) struct BitWriter {
    bytes: Vec<u8>,
    /// Bits used in the last byte (0 = the last byte is complete or absent).
    used: u32,
}

impl BitWriter {
    pub(crate) fn bit(&mut self, bit: u32) {
        if self.used == 0 {
            self.bytes.push(0);
        }
        if bit & 1 == 1 {
            let last = self.bytes.len() - 1;
            self.bytes[last] |= 0x80 >> self.used;
        }
        self.used = (self.used + 1) & 7;
    }

    pub(crate) fn bits(&mut self, value: u64, count: u32) {
        for shift in (0..count).rev() {
            self.bit(((value >> shift) & 1) as u32);
        }
    }

    pub(crate) fn ue(&mut self, value: u32) {
        let code = u64::from(value) + 1;
        let length = 64 - code.leading_zeros();
        self.bits(0, length - 1);
        self.bits(code, length);
    }

    pub(crate) fn se(&mut self, value: i32) {
        let code = if value > 0 {
            (i64::from(value) * 2 - 1) as u32
        } else {
            (i64::from(value).unsigned_abs() * 2) as u32
        };
        self.ue(code);
    }

    /// `rbsp_trailing_bits()`: a one bit, then zero bits up to the byte
    /// boundary.
    pub(crate) fn finish_rbsp(mut self) -> Vec<u8> {
        self.bit(1);
        self.bytes
    }
}

/// Raw byte sequence payload to NAL payload: inserts the emulation
/// prevention byte (`0x03`) after every `00 00` that is followed by a byte
/// `<= 3`, and after a trailing `00 00` (7.4.1).
pub(crate) fn escape_rbsp(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64 + 2);
    let mut zeros = 0u32;
    for &byte in rbsp {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    // An RBSP ends in a zero byte only with cabac_zero_words (00 00).
    if zeros >= 2 {
        out.push(3);
    }
    out
}

/// NAL payload (after the one-byte NAL header) to RBSP: drops the emulation
/// prevention bytes.
pub(crate) fn unescape_rbsp(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0u32;
    for &byte in payload {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        zeros = if byte == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Bit index of the `rbsp_stop_one_bit` (the last set bit), if any.
fn stop_bit_position(rbsp: &[u8]) -> Option<usize> {
    let index = rbsp.iter().rposition(|byte| *byte != 0)?;
    Some(index * 8 + 7 - rbsp[index].trailing_zeros() as usize)
}

// ---------------------------------------------------------------------------
// Parameter sets
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PocType {
    /// `pic_order_cnt_type = 0` with `log2_max_pic_order_cnt_lsb`.
    Lsb { log2_max_lsb: u32 },
    /// `pic_order_cnt_type = 2`.
    FromFrameNum,
}

/// The fields of a sequence parameter set the skip slices depend on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sps {
    pub profile_idc: u8,
    pub sps_id: u32,
    pub log2_max_frame_num: u32,
    pub poc: PocType,
    pub max_num_ref_frames: u32,
    pub width_mbs: u32,
    pub height_mbs: u32,
}

impl Sps {
    pub fn pic_size_in_mbs(&self) -> u32 {
        self.width_mbs * self.height_mbs
    }
}

fn skip_scaling_list(reader: &mut BitReader<'_>, size: u32) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let delta = reader.se()?;
            next = (last + delta + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// Parses an SPS NAL unit (with its NAL header byte).
pub fn parse_sps(nal: &[u8]) -> Result<Sps, Unsupported> {
    const TRUNCATED: Unsupported = Unsupported("truncated SPS");
    if nal.len() < 5 || nal[0] & 0x1f != 7 {
        return Err(Unsupported("not an SPS"));
    }
    let rbsp = unescape_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let profile_idc = r.bits(8).ok_or(TRUNCATED)? as u8;
    r.bits(16).ok_or(TRUNCATED)?; // constraint flags, level_idc
    let sps_id = r.ue().ok_or(TRUNCATED)?;
    let mut chroma_format_idc = 1;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue().ok_or(TRUNCATED)?;
        if chroma_format_idc == 3 {
            r.bit().ok_or(TRUNCATED)?;
        }
        r.ue().ok_or(TRUNCATED)?; // bit_depth_luma_minus8
        r.ue().ok_or(TRUNCATED)?; // bit_depth_chroma_minus8
        r.bit().ok_or(TRUNCATED)?; // qpprime_y_zero_transform_bypass_flag
        if r.bit().ok_or(TRUNCATED)? == 1 {
            let lists = if chroma_format_idc != 3 { 8 } else { 12 };
            for index in 0..lists {
                if r.bit().ok_or(TRUNCATED)? == 1 {
                    skip_scaling_list(&mut r, if index < 6 { 16 } else { 64 }).ok_or(TRUNCATED)?;
                }
            }
        }
    }
    if chroma_format_idc != 1 {
        return Err(Unsupported("not 4:2:0"));
    }
    let log2_max_frame_num = r.ue().ok_or(TRUNCATED)? + 4;
    let poc = match r.ue().ok_or(TRUNCATED)? {
        0 => PocType::Lsb {
            log2_max_lsb: r.ue().ok_or(TRUNCATED)? + 4,
        },
        2 => PocType::FromFrameNum,
        _ => return Err(Unsupported("pic_order_cnt_type 1")),
    };
    let max_num_ref_frames = r.ue().ok_or(TRUNCATED)?;
    r.bit().ok_or(TRUNCATED)?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = r.ue().ok_or(TRUNCATED)? + 1;
    let height_map_units = r.ue().ok_or(TRUNCATED)? + 1;
    if r.bit().ok_or(TRUNCATED)? == 0 {
        return Err(Unsupported("interlaced (frame_mbs_only_flag = 0)"));
    }
    if log2_max_frame_num > 16
        || matches!(poc, PocType::Lsb { log2_max_lsb } if log2_max_lsb > 16)
        || max_num_ref_frames == 0
        || width_mbs > 1024
        || height_map_units > 1024
    {
        return Err(Unsupported("unusual SPS values"));
    }
    Ok(Sps {
        profile_idc,
        sps_id,
        log2_max_frame_num,
        poc,
        max_num_ref_frames,
        width_mbs,
        height_mbs: height_map_units,
    })
}

/// The fields of a picture parameter set the skip slices depend on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pps {
    pub pps_id: u32,
    pub sps_id: u32,
    pub cabac: bool,
    pub bottom_field_pic_order_in_frame_present: bool,
    pub weighted_pred: bool,
    pub deblocking_filter_control_present: bool,
    pub redundant_pic_cnt_present: bool,
    /// Bit position (in the RBSP) just after `entropy_coding_mode_flag`.
    after_entropy_flag: usize,
}

/// Parses a PPS NAL unit (with its NAL header byte).
pub fn parse_pps(nal: &[u8]) -> Result<Pps, Unsupported> {
    const TRUNCATED: Unsupported = Unsupported("truncated PPS");
    if nal.len() < 3 || nal[0] & 0x1f != 8 {
        return Err(Unsupported("not a PPS"));
    }
    let rbsp = unescape_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let pps_id = r.ue().ok_or(TRUNCATED)?;
    let sps_id = r.ue().ok_or(TRUNCATED)?;
    let cabac = r.bit().ok_or(TRUNCATED)? == 1;
    let after_entropy_flag = r.position();
    let bottom = r.bit().ok_or(TRUNCATED)? == 1;
    if r.ue().ok_or(TRUNCATED)? != 0 {
        return Err(Unsupported("slice groups (FMO)"));
    }
    r.ue().ok_or(TRUNCATED)?; // num_ref_idx_l0_default_active_minus1
    r.ue().ok_or(TRUNCATED)?; // num_ref_idx_l1_default_active_minus1
    let weighted_pred = r.bit().ok_or(TRUNCATED)? == 1;
    r.bits(2).ok_or(TRUNCATED)?; // weighted_bipred_idc
    r.se().ok_or(TRUNCATED)?; // pic_init_qp_minus26
    r.se().ok_or(TRUNCATED)?; // pic_init_qs_minus26
    r.se().ok_or(TRUNCATED)?; // chroma_qp_index_offset
    let deblocking = r.bit().ok_or(TRUNCATED)? == 1;
    r.bit().ok_or(TRUNCATED)?; // constrained_intra_pred_flag
    let redundant = r.bit().ok_or(TRUNCATED)? == 1;
    Ok(Pps {
        pps_id,
        sps_id,
        cabac,
        bottom_field_pic_order_in_frame_present: bottom,
        weighted_pred,
        deblocking_filter_control_present: deblocking,
        redundant_pic_cnt_present: redundant,
        after_entropy_flag,
    })
}

/// A copy of the PPS `nal` with `entropy_coding_mode_flag = 0` and id
/// `new_id`; every other bit is kept.
fn cavlc_variant(nal: &[u8], pps: &Pps, new_id: u32) -> Option<Vec<u8>> {
    let rbsp = unescape_rbsp(&nal[1..]);
    let stop = stop_bit_position(&rbsp)?;
    let mut reader = BitReader::new(&rbsp);
    let mut writer = BitWriter::default();
    writer.ue(new_id);
    writer.ue(pps.sps_id);
    writer.bit(0);
    reader.bits(pps.after_entropy_flag as u32)?; // skip the three leading fields
    while reader.position() < stop {
        writer.bit(reader.bit()?);
    }
    let mut out = vec![nal[0]];
    out.extend(escape_rbsp(&writer.finish_rbsp()));
    Some(out)
}

// ---------------------------------------------------------------------------
// Slices
// ---------------------------------------------------------------------------

/// What [`SkipConfig::inspect`] learns from a real slice NAL unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliceInfo {
    pub idr: bool,
    /// `nal_ref_idc != 0`.
    pub reference: bool,
    pub frame_num: u32,
    /// `pic_order_cnt_lsb` (type 0 only) and its bit position in the RBSP.
    pub poc_lsb: Option<(u32, usize)>,
    /// B slice (`slice_type` 1 or 6).
    pub bipredicted: bool,
}

/// Everything needed to build skip pictures for one stream.
#[derive(Clone, Debug)]
pub struct SkipConfig {
    sps: Sps,
    pps: Pps,
    /// PPS id the skip slices refer to.
    skip_pps_id: u32,
    /// Extra PPS (CAVLC twin) to publish next to the encoder's; `None` when
    /// the encoder's PPS is CAVLC already.
    extra_pps: Option<Vec<u8>>,
}

impl SkipConfig {
    /// `sps` and `pps` are the encoder's parameter sets (NAL units with
    /// header, no start code).
    pub fn new(sps: &[u8], pps: &[u8]) -> Result<Self, Unsupported> {
        let sps_info = parse_sps(sps)?;
        let pps_info = parse_pps(pps)?;
        if pps_info.sps_id != sps_info.sps_id {
            return Err(Unsupported("PPS refers to another SPS"));
        }
        if pps_info.weighted_pred {
            return Err(Unsupported("explicit weighted prediction"));
        }
        let (skip_pps_id, extra_pps) = if pps_info.cabac {
            let id = (pps_info.pps_id + 1) % 256;
            let twin = cavlc_variant(pps, &pps_info, id)
                .ok_or(Unsupported("cannot derive the CAVLC PPS"))?;
            // The twin must parse back as intended.
            let check = parse_pps(&twin)?;
            if check.cabac
                || check.pps_id != id
                || check.sps_id != pps_info.sps_id
                || check.deblocking_filter_control_present
                    != pps_info.deblocking_filter_control_present
            {
                return Err(Unsupported("CAVLC PPS did not round-trip"));
            }
            (id, Some(twin))
        } else {
            (pps_info.pps_id, None)
        };
        let config = Self {
            sps: sps_info,
            pps: pps_info,
            skip_pps_id,
            extra_pps,
        };
        if config.max_run() == 0 {
            return Err(Unsupported("no room for skipped pictures in the POC range"));
        }
        Ok(config)
    }

    pub fn sps(&self) -> &Sps {
        &self.sps
    }

    /// The additional PPS to carry next to the encoder's one.
    pub fn extra_pps(&self) -> Option<&[u8]> {
        self.extra_pps.as_deref()
    }

    pub fn max_frame_num(&self) -> u32 {
        1 << self.sps.log2_max_frame_num
    }

    /// `MaxPicOrderCntLsb` (type 0) or 0.
    fn max_poc_lsb(&self) -> u32 {
        match self.sps.poc {
            PocType::Lsb { log2_max_lsb } => 1 << log2_max_lsb,
            PocType::FromFrameNum => 0,
        }
    }

    /// Longest run of skipped pictures between two real ones. The encoder's
    /// own step between consecutive pictures is 2 (see the module docs); the
    /// POC distance of two reference pictures, `step + run`, must stay below
    /// `MaxPicOrderCntLsb / 2`.
    pub fn max_run(&self) -> u32 {
        match self.sps.poc {
            PocType::Lsb { .. } => (self.max_poc_lsb() / 2).saturating_sub(1 + ENCODER_POC_STEP),
            PocType::FromFrameNum => 1,
        }
    }

    /// The skip picture as one NAL unit (header byte included, escaped).
    pub fn skip_nal(&self, frame_num: u32, poc_lsb: u32) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.ue(0); // first_mb_in_slice
        w.ue(5); // slice_type: P, every slice of the picture
        w.ue(self.skip_pps_id);
        w.bits(
            u64::from(frame_num % self.max_frame_num()),
            self.sps.log2_max_frame_num,
        );
        if let PocType::Lsb { log2_max_lsb } = self.sps.poc {
            w.bits(u64::from(poc_lsb % self.max_poc_lsb()), log2_max_lsb);
            if self.pps.bottom_field_pic_order_in_frame_present {
                w.se(0); // delta_pic_order_cnt_bottom
            }
        }
        if self.pps.redundant_pic_cnt_present {
            w.ue(0);
        }
        w.bit(0); // num_ref_idx_active_override_flag
        w.bit(0); // ref_pic_list_modification_flag_l0
        // nal_ref_idc = 0: no dec_ref_pic_marking; CAVLC: no cabac_init_idc.
        w.se(0); // slice_qp_delta
        if self.pps.deblocking_filter_control_present {
            w.ue(1); // disable_deblocking_filter_idc
        }
        w.ue(self.sps.pic_size_in_mbs()); // mb_skip_run: the whole picture
        let mut nal = vec![0x01]; // nal_ref_idc 0, nal_unit_type 1
        nal.extend(escape_rbsp(&w.finish_rbsp()));
        nal
    }

    /// The skip picture as an AVCC access unit (4-byte length prefix).
    pub fn skip_avcc(&self, frame_num: u32, poc_lsb: u32) -> Vec<u8> {
        let nal = self.skip_nal(frame_num, poc_lsb);
        let mut out = (nal.len() as u32).to_be_bytes().to_vec();
        out.extend(nal);
        out
    }

    /// Reads the slice header fields of a real slice NAL unit (type 1 or 5)
    /// the sequencer needs. `None` if it is not a slice of this stream's
    /// parameter sets.
    pub fn inspect(&self, nal: &[u8]) -> Option<SliceInfo> {
        let kind = nal.first()? & 0x1f;
        if kind != 1 && kind != 5 {
            return None;
        }
        let rbsp = unescape_rbsp(&nal[1..]);
        let mut r = BitReader::new(&rbsp);
        r.ue()?; // first_mb_in_slice
        let slice_type = r.ue()?;
        if r.ue()? != self.pps.pps_id {
            return None;
        }
        let frame_num = r.bits(self.sps.log2_max_frame_num)?;
        if kind == 5 {
            r.ue()?; // idr_pic_id
        }
        let poc_lsb = match self.sps.poc {
            PocType::Lsb { log2_max_lsb } => {
                let at = r.position();
                Some((r.bits(log2_max_lsb)?, at))
            }
            PocType::FromFrameNum => None,
        };
        Some(SliceInfo {
            idr: kind == 5,
            reference: (nal[0] >> 5) & 3 != 0,
            frame_num,
            poc_lsb,
            bipredicted: matches!(slice_type % 5, 1),
        })
    }

    /// Adds `delta` to `pic_order_cnt_lsb` of the slice NAL unit `nal`.
    fn shift_poc_lsb(&self, nal: &[u8], delta: u32) -> Option<Vec<u8>> {
        let info = self.inspect(nal)?;
        let (lsb, position) = info.poc_lsb?;
        let PocType::Lsb { log2_max_lsb } = self.sps.poc else {
            return None;
        };
        let new = (lsb + delta) % self.max_poc_lsb();
        let mut rbsp = unescape_rbsp(&nal[1..]);
        for index in 0..log2_max_lsb as usize {
            let at = position + index;
            let bit = (new >> (log2_max_lsb as usize - 1 - index)) & 1;
            let mask = 0x80u8 >> (at & 7);
            if bit == 1 {
                rbsp[at >> 3] |= mask;
            } else {
                rbsp[at >> 3] &= !mask;
            }
        }
        let mut out = vec![nal[0]];
        out.extend(escape_rbsp(&rbsp));
        Some(out)
    }
}

/// Step of `pic_order_cnt_lsb` between consecutive pictures of the supported
/// hardware encoders (2: one per field, frame coding).
const ENCODER_POC_STEP: u32 = 2;

/// The NAL units of an AVCC access unit (4-byte lengths); stops at the first
/// inconsistent length.
fn avcc_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut rest = data;
    while rest.len() >= 4 {
        let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        let Some(nal) = rest.get(4..4 + len) else {
            break;
        };
        if !nal.is_empty() {
            out.push(nal);
        }
        rest = &rest[4 + len..];
    }
    out
}

// ---------------------------------------------------------------------------
// Submission side: which slots get a skip picture
// ---------------------------------------------------------------------------

/// What to do with a repeated slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatPlan {
    /// Emit a software skip picture.
    Skip,
    /// Run the real encoder; `force_key` asks it for an IDR picture.
    Encode { force_key: bool },
}

/// Keeps keyframes on the wall-time grid. The encoder counts a GOP in frames
/// it received; skipped slots never reach it, so after a static stretch its
/// own IDR would come late. A real picture is forced to be an IDR when a GOP
/// worth of slots has passed since the last IDR; whatever the encoder does by
/// itself is mirrored (an IDR every `gop` real frames), so a stream without
/// skipped slots is never forced.
///
/// It is also the only place a keyframe is requested ([`Self::request_key`]):
/// the next real picture is an IDR whatever the grid says, nothing is skipped
/// before it, and the GOP cadence counts from it.
#[derive(Clone, Debug)]
pub struct Schedule {
    gop: u32,
    slots: u32,
    reals: u32,
    run: u32,
    /// An IDR was requested; the next real picture must be one.
    requested: bool,
}

impl Schedule {
    pub fn new(gop_frames: u32) -> Self {
        let gop = gop_frames.max(1);
        // The first real frame is an IDR by itself.
        Self {
            gop,
            slots: 0,
            reals: gop,
            run: 0,
            requested: false,
        }
    }

    /// The next real picture must be an IDR (a new buffer or a footage join
    /// after a pause starts there). Until it was committed no slot is skipped:
    /// a skip picture would repeat a picture from before the request.
    pub fn request_key(&mut self) {
        self.requested = true;
    }

    /// Whether the next real picture must be forced to be an IDR.
    pub fn plan_real(&self) -> bool {
        self.requested || (self.reals < self.gop && self.slots >= self.gop)
    }

    /// A real picture with the outcome of `plan_real` was handed to the
    /// encoder.
    pub fn commit_real(&mut self, forced: bool) {
        if forced || self.reals >= self.gop {
            self.slots = 0;
            self.reals = 0;
        }
        if forced {
            self.requested = false;
        }
        self.slots += 1;
        self.reals += 1;
        self.run = 0;
    }

    /// How to fill the next repeated slot; `can_skip` is the caller's
    /// verdict on everything else (stream supported, enough real pictures
    /// seen). Pure: commit the outcome with `commit_real` or `commit_skip`.
    pub fn plan_repeat(&self, can_skip: bool, max_run: u32) -> RepeatPlan {
        if can_skip && !self.requested && self.slots < self.gop && self.run < max_run {
            RepeatPlan::Skip
        } else {
            RepeatPlan::Encode {
                force_key: self.plan_real(),
            }
        }
    }

    pub fn commit_skip(&mut self) {
        self.slots += 1;
        self.run += 1;
    }
}

// ---------------------------------------------------------------------------
// Decode order side: placing skip pictures between real ones
// ---------------------------------------------------------------------------

/// A skip picture ready for the packet stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkipPacket {
    pub avcc: Vec<u8>,
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
}

#[derive(Clone, Copy, Debug)]
struct LastReal {
    frame_num: u32,
    /// `pic_order_cnt_lsb` as the encoder wrote it.
    enc_lsb: u32,
    /// `pic_order_cnt_lsb` as written to the stream (after patching).
    out_lsb: u32,
    pts: i64,
    dts: i64,
}

struct Waiting {
    pts: i64,
    duration: i64,
}

/// Turns skip slots into pictures in decode order. Real pictures leave the
/// asynchronous encoder some time after they were submitted, so a skip slot
/// is a placeholder until every real picture submitted before it has been
/// output; only then are `frame_num` and the POC known.
pub struct SkipSequencer {
    config: SkipConfig,
    /// pts of real pictures submitted and not yet output.
    inflight: VecDeque<i64>,
    waiting: VecDeque<Waiting>,
    last: Option<LastReal>,
    /// Skipped pictures output since the last real one (decode order).
    run: u32,
    /// Added to the lsb of real pictures (mod `MaxPicOrderCntLsb`).
    poc_offset: u32,
    /// Real pictures output so far that fit the assumptions.
    verified: u32,
    broken: Option<&'static str>,
    skipped: u64,
}

/// Real pictures that must have been output and checked before skipping.
const VERIFIED_REALS: u32 = 2;

impl SkipSequencer {
    pub fn new(config: SkipConfig) -> Self {
        Self {
            config,
            inflight: VecDeque::new(),
            waiting: VecDeque::new(),
            last: None,
            run: 0,
            poc_offset: 0,
            verified: 0,
            broken: None,
            skipped: 0,
        }
    }

    pub fn config(&self) -> &SkipConfig {
        &self.config
    }

    /// Skipping is allowed: the first real pictures were checked and nothing
    /// unexpected was seen.
    pub fn ready(&self) -> bool {
        self.broken.is_none() && self.verified >= VERIFIED_REALS
    }

    /// Why skipping was given up, if it was.
    pub fn broken(&self) -> Option<&'static str> {
        self.broken
    }

    /// Gives up skipping for the rest of the session (the caller saw
    /// something this module cannot judge, e.g. reordered output).
    pub fn give_up(&mut self, reason: &'static str) {
        self.broken.get_or_insert(reason);
    }

    /// Skip pictures produced so far.
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// A real picture with presentation time `pts` was queued for the
    /// encoder.
    pub fn submit_real(&mut self, pts: i64) {
        self.inflight.push_back(pts);
    }

    /// A skip slot at `pts`.
    pub fn submit_skip(&mut self, pts: i64, duration: i64) {
        self.waiting.push_back(Waiting { pts, duration });
    }

    fn skip_picture(&mut self, waiting: Waiting, out: &mut Vec<SkipPacket>) {
        let Some(last) = self.last else {
            return;
        };
        let frame_num = (last.frame_num + 1) % self.config.max_frame_num();
        let max_lsb = self.config.max_poc_lsb();
        let lsb = if max_lsb == 0 {
            0
        } else {
            (last.out_lsb + 1 + self.run) % max_lsb
        };
        self.run += 1;
        if max_lsb != 0 {
            self.poc_offset = (self.poc_offset + 1) % max_lsb;
        }
        // Same pts-to-dts lead as the encoder's pictures (0 without B-frames).
        let lead = (last.pts - last.dts).max(0);
        self.skipped += 1;
        out.push(SkipPacket {
            avcc: self.config.skip_avcc(frame_num, lsb),
            pts: waiting.pts,
            dts: waiting.pts - lead,
            duration: waiting.duration,
        });
    }

    /// Releases the waiting skip slots whose pts is below `bound` (all of
    /// them for `None`).
    fn release(&mut self, bound: Option<i64>, out: &mut Vec<SkipPacket>) {
        while let Some(front) = self.waiting.front() {
            if bound.is_some_and(|bound| front.pts >= bound) {
                break;
            }
            let Some(waiting) = self.waiting.pop_front() else {
                break;
            };
            self.skip_picture(waiting, out);
        }
    }

    /// Skip pictures that became placeable since: every real picture before
    /// them has been output. Call after `real_output` and when idle.
    pub fn release_ready(&mut self, out: &mut Vec<SkipPacket>) {
        let bound = self.inflight.front().copied();
        self.release(bound, out);
    }

    /// Releases everything (the encoder was drained).
    pub fn release_all(&mut self, out: &mut Vec<SkipPacket>) {
        self.inflight.clear();
        self.release(None, out);
    }

    /// A real picture left the encoder (decode order). Appends the skip
    /// pictures that precede it to `out` and patches `avcc` (its POC) when
    /// earlier skipped pictures shifted the numbering.
    pub fn real_output(
        &mut self,
        avcc: &mut Vec<u8>,
        pts: i64,
        dts: i64,
        out: &mut Vec<SkipPacket>,
    ) {
        self.release(Some(pts), out);
        while self.inflight.front().is_some_and(|front| *front <= pts) {
            self.inflight.pop_front();
        }
        let mut first: Option<SliceInfo> = None;
        for nal in avcc_nals(avcc) {
            let kind = nal[0] & 0x1f;
            if kind != 1 && kind != 5 {
                continue;
            }
            let Some(info) = self.config.inspect(nal) else {
                self.broken.get_or_insert("unparsable slice header");
                return;
            };
            first.get_or_insert(info);
        }
        let Some(info) = first else {
            return; // parameter sets / SEI only
        };
        let max_lsb = self.config.max_poc_lsb();
        if info.idr {
            self.poc_offset = 0;
        } else if max_lsb != 0 && self.poc_offset != 0 {
            // Keep the numbering consistent even when skipping was given up:
            // pictures after skipped ones must still follow them.
            match self.shift_au(avcc, self.poc_offset) {
                Some(patched) => *avcc = patched,
                None => {
                    self.broken.get_or_insert("cannot patch the POC");
                    return;
                }
            }
        }
        let enc_lsb = info.poc_lsb.map_or(0, |(lsb, _)| lsb);
        let out_lsb = (enc_lsb + self.poc_offset) % max_lsb.max(1);
        if info.bipredicted {
            self.broken.get_or_insert("B slice");
        } else if !info.reference {
            self.broken.get_or_insert("non-reference real picture");
        } else if let (Some(last), false) = (self.last, info.idr || max_lsb == 0) {
            // The encoder's own step must leave room for the run limit.
            if (enc_lsb + max_lsb - last.enc_lsb) % max_lsb > ENCODER_POC_STEP {
                self.broken
                    .get_or_insert("encoder POC step larger than expected");
            }
        }
        self.last = Some(LastReal {
            frame_num: info.frame_num,
            enc_lsb,
            out_lsb,
            pts,
            dts,
        });
        self.run = 0;
        if self.broken.is_none() {
            self.verified += 1;
        }
    }

    /// The access unit with `delta` added to the POC lsb of every slice.
    fn shift_au(&self, avcc: &[u8], delta: u32) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(avcc.len());
        for nal in avcc_nals(avcc) {
            let patched;
            let nal = if nal[0] & 0x1f == 1 {
                patched = self.config.shift_poc_lsb(nal, delta)?;
                &patched[..]
            } else {
                nal
            };
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        Some(out)
    }

    /// Slots still waiting for a placeholder release.
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }
}

#[cfg(test)]
mod tests;
