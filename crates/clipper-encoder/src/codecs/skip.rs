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

#[cfg(test)]
mod tests;
