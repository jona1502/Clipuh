use super::*;

/// Parameter sets captured from the AMD hardware encoder on the dev machine
/// (1920x1080; Main profile for Performance, High for Balanced and Quality):
/// 4-bit frame_num, POC type 0 with a 5-bit lsb, four reference frames,
/// CABAC, deblocking control present, cropping.
const AMD_MAIN_SPS: &str = "674d042ae8a03c0113f2ffe00020002810000003001000000788f0884658";
const AMD_HIGH_SPS: &str = "6764042aacd140780227e5ffc00040005020000003002000000f11e1108cb0";
const AMD_PPS: &str = "68ee3c80";

fn hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn amd() -> SkipConfig {
    SkipConfig::new(&hex(AMD_HIGH_SPS), &hex(AMD_PPS)).unwrap()
}

fn bits_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:08b}")).collect()
}

/// A minimal SPS (frame coding, 4:2:0, one reference frame) for the given
/// profile, POC type, `log2_max_frame_num_minus4`, `log2_max_poc_lsb_minus4`
/// and size in macroblocks.
fn sps_nal(profile: u32, poc_type: u32, log2_frame: u32, log2_poc: u32, w: u32, h: u32) -> Vec<u8> {
    let mut sps = BitWriter::default();
    sps.bits(u64::from(profile), 8);
    sps.bits(0, 8);
    sps.bits(40, 8);
    sps.ue(0);
    sps.ue(log2_frame);
    sps.ue(poc_type);
    if poc_type == 0 {
        sps.ue(log2_poc);
    }
    sps.ue(1);
    sps.bit(0);
    sps.ue(w - 1);
    sps.ue(h - 1);
    sps.bit(1); // frame_mbs_only_flag
    sps.bit(1); // direct_8x8_inference_flag
    sps.bit(0); // frame_cropping_flag
    sps.bit(0); // vui_parameters_present_flag
    let mut nal = vec![0x67];
    nal.extend(escape_rbsp(&sps.finish_rbsp()));
    nal
}

#[test]
fn exp_golomb_codes_match_the_spec_table() {
    // Tables 9-3 (ue) and 9-4 (se).
    let ue = [
        (0, "1"),
        (1, "010"),
        (2, "011"),
        (3, "00100"),
        (4, "00101"),
        (7, "0001000"),
        (8, "0001001"),
    ];
    for (value, code) in ue {
        let mut w = BitWriter::default();
        w.ue(value);
        assert_eq!(&bits_of(&w.bytes)[..code.len()], code, "ue({value})");
        assert_eq!(BitReader::new(&w.bytes).ue(), Some(value));
    }
    let se = [
        (0, "1"),
        (1, "010"),
        (-1, "011"),
        (2, "00100"),
        (-2, "00101"),
    ];
    for (value, code) in se {
        let mut w = BitWriter::default();
        w.se(value);
        assert_eq!(&bits_of(&w.bytes)[..code.len()], code, "se({value})");
        assert_eq!(BitReader::new(&w.bytes).se(), Some(value));
    }
    for value in [255, 256, 8160, 65_535, 1_000_000, u32::MAX - 1] {
        let mut w = BitWriter::default();
        w.ue(value);
        assert_eq!(BitReader::new(&w.bytes).ue(), Some(value));
    }
}

#[test]
fn rbsp_trailing_bits_pad_to_a_byte() {
    let mut w = BitWriter::default();
    w.bits(0b101, 3);
    assert_eq!(w.finish_rbsp(), vec![0b1011_0000]);
    // Already aligned: the stop bit opens a new byte.
    let mut w = BitWriter::default();
    w.bits(0xAB, 8);
    assert_eq!(w.finish_rbsp(), vec![0xAB, 0x80]);
    assert_eq!(stop_bit_position(&[0xAB, 0x80]), Some(8));
    assert_eq!(stop_bit_position(&[0b1011_0000]), Some(3));
    assert_eq!(stop_bit_position(&[0, 0]), None);
}

#[test]
fn emulation_prevention_escapes_and_restores() {
    assert_eq!(escape_rbsp(&[0, 0, 1]), vec![0, 0, 3, 1]);
    assert_eq!(escape_rbsp(&[0, 0, 0]), vec![0, 0, 3, 0]);
    assert_eq!(
        escape_rbsp(&[0, 0, 2, 0, 0, 3]),
        vec![0, 0, 3, 2, 0, 0, 3, 3]
    );
    assert_eq!(escape_rbsp(&[0, 0, 4]), vec![0, 0, 4]);
    assert_eq!(escape_rbsp(&[1, 0, 0]), vec![1, 0, 0, 3]);
    assert_eq!(escape_rbsp(&[1, 0]), vec![1, 0]);
    assert_eq!(escape_rbsp(&[0, 1, 0, 0, 1]), vec![0, 1, 0, 0, 3, 1]);
    for case in [
        vec![0, 0, 0, 0, 0, 1, 0, 0, 2, 3, 0, 0, 3],
        vec![0, 0],
        vec![0, 0, 0],
        vec![5, 0, 0, 0, 0, 0, 0, 7],
        vec![],
    ] {
        let escaped = escape_rbsp(&case);
        let restored = unescape_rbsp(&escaped);
        // A trailing 0x03 after a final zero is dropped again.
        assert_eq!(restored, case, "{case:?}");
        for window in escaped.windows(3) {
            assert!(!(window[0] == 0 && window[1] == 0 && window[2] <= 2));
        }
    }
    let mut seed = 12345u32;
    let data: Vec<u8> = (0..5000)
        .map(|_| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            if (seed >> 16).is_multiple_of(3) {
                0
            } else {
                (seed >> 20) as u8 % 5
            }
        })
        .collect();
    assert_eq!(unescape_rbsp(&escape_rbsp(&data)), data);
}

#[test]
fn parses_captured_amd_parameter_sets() {
    for (sps, profile) in [(AMD_MAIN_SPS, 77), (AMD_HIGH_SPS, 100)] {
        let sps = parse_sps(&hex(sps)).unwrap();
        assert_eq!(sps.profile_idc, profile);
        assert_eq!(sps.sps_id, 0);
        assert_eq!(sps.log2_max_frame_num, 4);
        assert_eq!(sps.poc, PocType::Lsb { log2_max_lsb: 5 });
        assert_eq!(sps.max_num_ref_frames, 4);
        assert_eq!((sps.width_mbs, sps.height_mbs), (120, 68));
        assert_eq!(sps.pic_size_in_mbs(), 8160);
    }
    let pps = parse_pps(&hex(AMD_PPS)).unwrap();
    assert_eq!((pps.pps_id, pps.sps_id), (0, 0));
    assert!(pps.cabac);
    assert!(!pps.weighted_pred && !pps.bottom_field_pic_order_in_frame_present);
    assert!(pps.deblocking_filter_control_present);
    assert!(!pps.redundant_pic_cnt_present);
}

#[test]
fn rejects_streams_it_cannot_prove() {
    assert!(parse_sps(&[0x67]).is_err());
    assert!(parse_sps(&hex(AMD_PPS)).is_err());
    assert!(parse_pps(&hex(AMD_HIGH_SPS)).is_err());
    assert!(SkipConfig::new(&hex(AMD_HIGH_SPS), &[0x68]).is_err());
    // POC type 1.
    let mut w = BitWriter::default();
    w.bits(77, 8);
    w.bits(0, 8);
    w.bits(40, 8);
    w.ue(0);
    w.ue(0);
    w.ue(1);
    let mut nal = vec![0x67];
    nal.extend(escape_rbsp(&w.finish_rbsp()));
    assert_eq!(parse_sps(&nal), Err(Unsupported("pic_order_cnt_type 1")));
    // Interlaced: frame_mbs_only_flag = 0.
    let mut w = BitWriter::default();
    w.bits(77, 8);
    w.bits(0, 8);
    w.bits(40, 8);
    w.ue(0);
    w.ue(0);
    w.ue(2);
    w.ue(1);
    w.bit(0);
    w.ue(10);
    w.ue(10);
    w.bit(0);
    let mut nal = vec![0x67];
    nal.extend(escape_rbsp(&w.finish_rbsp()));
    assert_eq!(
        parse_sps(&nal),
        Err(Unsupported("interlaced (frame_mbs_only_flag = 0)"))
    );
}

#[test]
fn cabac_pps_gets_a_cavlc_twin_that_differs_only_in_id_and_entropy_flag() {
    let config = amd();
    let twin = config
        .extra_pps()
        .expect("a CABAC stream needs a twin")
        .to_vec();
    let original = parse_pps(&hex(AMD_PPS)).unwrap();
    let parsed = parse_pps(&twin).unwrap();
    assert_eq!(parsed.pps_id, 1);
    assert!(!parsed.cabac);
    assert_eq!(
        Pps {
            pps_id: original.pps_id,
            cabac: true,
            after_entropy_flag: original.after_entropy_flag,
            ..parsed.clone()
        },
        original
    );
    // Every bit after the entropy flag is identical (stop bit included).
    let tail = |nal: &[u8], skip: usize| -> String {
        let rbsp = unescape_rbsp(&nal[1..]);
        let stop = stop_bit_position(&rbsp).unwrap();
        bits_of(&rbsp)[skip..=stop].to_owned()
    };
    assert_eq!(
        tail(&hex(AMD_PPS), original.after_entropy_flag),
        tail(&twin, parsed.after_entropy_flag)
    );
    assert_eq!(twin[0], 0x68);
    assert_eq!(config.skip_pps_id, 1);
    // A CAVLC encoder PPS is used as is.
    let cavlc = SkipConfig::new(&hex(AMD_HIGH_SPS), &twin).unwrap();
    assert!(cavlc.extra_pps().is_none());
    assert_eq!(cavlc.skip_pps_id, 1);
}

#[test]
fn skip_slice_is_the_expected_bit_string() {
    let config = amd();
    // first_mb 0 | P (5) | pps 1 | frame_num 1 | poc lsb 3 | override 0 |
    // list modification 0 | qp delta 0 | deblock idc 1 | mb_skip_run 8160 |
    // stop bit. The golden bytes were built independently from this string.
    assert_eq!(config.skip_nal(1, 3), hex("019908ca000ff0c0"));
    assert_eq!(config.skip_avcc(1, 3), hex("00000008019908ca000ff0c0"));
    // frame_num and lsb wrap to their field widths.
    assert_eq!(config.skip_nal(17, 35), config.skip_nal(1, 3));
}

/// Reads the syntax of a skip slice the way a decoder does.
fn read_skip(config: &SkipConfig, nal: &[u8]) -> (u32, u32, u32) {
    assert_eq!(nal[0], 0x01, "non-reference, type 1");
    let rbsp = unescape_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    assert_eq!(r.ue(), Some(0));
    assert_eq!(r.ue(), Some(5));
    assert_eq!(r.ue(), Some(config.skip_pps_id));
    let frame_num = r.bits(config.sps.log2_max_frame_num).unwrap();
    let lsb = match config.sps.poc {
        PocType::Lsb { log2_max_lsb } => r.bits(log2_max_lsb).unwrap(),
        PocType::FromFrameNum => 0,
    };
    assert_eq!(r.bit(), Some(0), "num_ref_idx_active_override_flag");
    assert_eq!(r.bit(), Some(0), "ref_pic_list_modification_flag_l0");
    assert_eq!(r.se(), Some(0), "slice_qp_delta");
    if config.pps.deblocking_filter_control_present {
        assert_eq!(r.ue(), Some(1), "disable_deblocking_filter_idc");
    }
    let run = r.ue().unwrap();
    assert_eq!(run, config.sps.pic_size_in_mbs());
    // rbsp_slice_trailing_bits and nothing else.
    assert_eq!(r.bit(), Some(1));
    while r.position() < rbsp.len() * 8 {
        assert_eq!(r.bit(), Some(0));
    }
    (frame_num, lsb, run)
}

#[test]
fn skip_slices_round_trip_for_both_amd_profiles_and_odd_sizes() {
    for sps in [AMD_MAIN_SPS, AMD_HIGH_SPS] {
        let config = SkipConfig::new(&hex(sps), &hex(AMD_PPS)).unwrap();
        for (frame_num, lsb) in [(0, 0), (1, 3), (15, 31), (7, 16)] {
            let nal = config.skip_nal(frame_num, lsb);
            assert_eq!(read_skip(&config, &nal), (frame_num, lsb, 8160));
        }
    }
    // Other sizes change the length of mb_skip_run and can produce
    // emulation prevention bytes; CAVLC PPS: reused, no twin.
    for (w, h) in [(1, 1), (2, 2), (45, 30), (80, 45), (120, 68), (240, 135)] {
        let config = SkipConfig::new(&sps_nal(66, 0, 12, 12, w, h), &hex("68ce3c80")).unwrap();
        let nal = config.skip_nal(65_535, 65_000);
        assert_eq!(read_skip(&config, &nal), (65_535, 65_000, w * h));
        assert!(config.extra_pps().is_none());
    }
}

#[test]
fn run_limit_follows_the_poc_range() {
    assert_eq!(amd().max_run(), 13); // 32 / 2 - 1 - 2
    let wide = SkipConfig::new(&sps_nal(77, 0, 0, 4, 120, 68), &hex(AMD_PPS)).unwrap();
    assert_eq!(wide.max_run(), 256 / 2 - 3);
    let type2 = SkipConfig::new(&sps_nal(77, 2, 0, 0, 120, 68), &hex(AMD_PPS)).unwrap();
    assert_eq!(type2.max_run(), 1);
    // A 4-bit lsb leaves 8 / 2 - 3 = 1; nothing is left below that.
    assert!(SkipConfig::new(&sps_nal(77, 0, 0, 0, 120, 68), &hex(AMD_PPS)).is_ok());
}

// ---- real pictures as the encoder would emit them -------------------------

fn real_au(config: &SkipConfig, idr: bool, frame_num: u32, lsb: u32) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.ue(0);
    w.ue(if idr { 7 } else { 5 });
    w.ue(0);
    w.bits(u64::from(frame_num), config.sps.log2_max_frame_num);
    if idr {
        w.ue(0);
    }
    if let PocType::Lsb { log2_max_lsb } = config.sps.poc {
        w.bits(u64::from(lsb), log2_max_lsb);
    }
    // Some payload (a real slice has CABAC data here).
    w.bits(0x00_00_01_5a_5a, 40);
    let mut nal = vec![if idr { 0x65 } else { 0x41 }];
    nal.extend(escape_rbsp(&w.finish_rbsp()));
    let mut out = (nal.len() as u32).to_be_bytes().to_vec();
    out.extend(nal);
    out
}

fn header(config: &SkipConfig, avcc: &[u8]) -> SliceInfo {
    config.inspect(avcc_nals(avcc)[0]).unwrap()
}

const SLOT: i64 = 166_667;

#[test]
fn inspect_reads_real_slice_headers() {
    let config = amd();
    let info = header(&config, &real_au(&config, true, 0, 0));
    assert!(info.idr && info.reference && !info.bipredicted);
    assert_eq!((info.frame_num, info.poc_lsb.map(|p| p.0)), (0, Some(0)));
    let info = header(&config, &real_au(&config, false, 9, 18));
    assert!(!info.idr && info.reference);
    assert_eq!((info.frame_num, info.poc_lsb.map(|p| p.0)), (9, Some(18)));
    // SEI / filler / a slice of another PPS are not slices of this stream.
    assert!(config.inspect(&[0x06, 0x01, 0x01]).is_none());
    let mut other = BitWriter::default();
    other.ue(0);
    other.ue(5);
    other.ue(3); // pps_id 3
    other.bits(0, 4);
    other.bits(0, 5);
    let mut nal = vec![0x41];
    nal.extend(escape_rbsp(&other.finish_rbsp()));
    assert!(config.inspect(&nal).is_none());
}

#[test]
fn poc_patch_keeps_every_other_bit_and_survives_emulation_prevention() {
    let config = amd();
    for lsb in 0..32 {
        for delta in [1, 7, 13, 31] {
            let nal = avcc_nals(&real_au(&config, false, 5, lsb))[0].to_vec();
            let patched = config.shift_poc_lsb(&nal, delta).unwrap();
            let info = config.inspect(&patched).unwrap();
            assert_eq!(info.poc_lsb.unwrap().0, (lsb + delta) % 32);
            assert_eq!(info.frame_num, 5);
            // Only the lsb field changed.
            let before = unescape_rbsp(&nal[1..]);
            let after = unescape_rbsp(&patched[1..]);
            assert_eq!(before.len(), after.len());
            let position = config.inspect(&nal).unwrap().poc_lsb.unwrap().1;
            let diff: Vec<usize> = (0..before.len() * 8)
                .filter(|bit| {
                    let mask = 0x80u8 >> (bit & 7);
                    (before[bit >> 3] & mask) != (after[bit >> 3] & mask)
                })
                .collect();
            assert!(
                diff.iter()
                    .all(|bit| (position..position + 5).contains(bit))
            );
        }
    }
}

#[test]
fn real_pictures_after_skipped_ones_get_a_shifted_poc() {
    let config = amd();
    let mut seq = SkipSequencer::new(config.clone());
    let mut out = Vec::new();
    for (index, (idr, frame_num, lsb)) in [(true, 0, 0), (false, 1, 2), (false, 2, 4)]
        .into_iter()
        .enumerate()
    {
        let pts = index as i64 * SLOT;
        seq.submit_real(pts);
        let mut au = real_au(&config, idr, frame_num, lsb);
        seq.real_output(&mut au, pts, pts, &mut out);
    }
    assert!(seq.ready());
    // Three skipped slots, then a real picture (encoder numbering 3, 6).
    for slot in 3..6 {
        seq.submit_skip(slot * SLOT, SLOT);
    }
    seq.submit_real(6 * SLOT);
    // Everything before the real picture in flight was output: the skip
    // pictures can be placed now (decode order: they precede it).
    seq.release_ready(&mut out);
    assert_eq!(out.len(), 3);
    let mut au = real_au(&config, false, 3, 6);
    seq.real_output(&mut au, 6 * SLOT, 6 * SLOT, &mut out);
    assert_eq!(out.len(), 3);
    for (index, packet) in out.iter().enumerate() {
        // frame_num 3 (after the last real picture's 2), POC lsb 5, 6, 7
        // right after the real picture's 4.
        assert_eq!(
            read_skip(&config, &packet.avcc[4..]),
            (3, 5 + index as u32, 8160)
        );
        assert_eq!(packet.pts, (3 + index as i64) * SLOT);
        assert_eq!(packet.dts, packet.pts);
    }
    // The real picture's lsb moved from 6 to 9; frame_num is unchanged.
    let info = header(&config, &au);
    assert_eq!((info.frame_num, info.poc_lsb.map(|p| p.0)), (3, Some(9)));
    assert_eq!(seq.skipped(), 3);
    // The next real picture carries the same shift; an IDR resets it.
    let mut au = real_au(&config, false, 4, 8);
    seq.submit_real(7 * SLOT);
    seq.real_output(&mut au, 7 * SLOT, 7 * SLOT, &mut out);
    assert_eq!(header(&config, &au).poc_lsb.map(|p| p.0), Some(11));
    let mut au = real_au(&config, true, 0, 0);
    seq.submit_real(8 * SLOT);
    seq.real_output(&mut au, 8 * SLOT, 8 * SLOT, &mut out);
    assert_eq!(header(&config, &au).poc_lsb.map(|p| p.0), Some(0));
    let mut au = real_au(&config, false, 1, 2);
    seq.submit_real(9 * SLOT);
    seq.real_output(&mut au, 9 * SLOT, 9 * SLOT, &mut out);
    assert_eq!(header(&config, &au).poc_lsb.map(|p| p.0), Some(2));
}

#[test]
fn skip_slots_wait_for_earlier_real_pictures_in_flight() {
    let config = amd();
    let mut seq = SkipSequencer::new(config.clone());
    let mut out = Vec::new();
    // Real pictures 0 and 1 in flight, then a skip slot, then picture 3.
    seq.submit_real(0);
    seq.submit_real(SLOT);
    seq.submit_skip(2 * SLOT, SLOT);
    seq.submit_real(3 * SLOT);
    let mut au = real_au(&config, true, 0, 0);
    seq.real_output(&mut au, 0, 0, &mut out);
    seq.release_ready(&mut out);
    assert!(out.is_empty(), "picture 1 is still in the encoder");
    assert_eq!(seq.waiting(), 1);
    let mut au = real_au(&config, false, 1, 2);
    seq.real_output(&mut au, SLOT, SLOT, &mut out);
    assert!(out.is_empty(), "picture 3 is submitted but not output");
    seq.release_ready(&mut out);
    // The skip slot (pts 2) precedes picture 3 (pts 3), which is the only
    // one still in flight: the skip picture can be placed now.
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].pts, 2 * SLOT);
    assert_eq!(read_skip(&config, &out[0].avcc[4..]), (2, 3, 8160));
}

#[test]
fn nothing_is_skipped_before_two_real_pictures_were_checked() {
    let config = amd();
    let mut seq = SkipSequencer::new(config.clone());
    let mut out = Vec::new();
    assert!(!seq.ready());
    seq.submit_real(0);
    let mut au = real_au(&config, true, 0, 0);
    seq.real_output(&mut au, 0, 0, &mut out);
    assert!(!seq.ready());
    seq.submit_real(SLOT);
    let mut au = real_au(&config, false, 1, 2);
    seq.real_output(&mut au, SLOT, SLOT, &mut out);
    assert!(seq.ready());
}

#[test]
fn non_reference_or_unparsable_real_pictures_stop_skipping() {
    let config = amd();
    let mut seq = SkipSequencer::new(config.clone());
    let mut out = Vec::new();
    for (index, (idr, frame_num, lsb)) in [(true, 0, 0), (false, 1, 2)].into_iter().enumerate() {
        let mut au = real_au(&config, idr, frame_num, lsb);
        let pts = index as i64 * SLOT;
        seq.submit_real(pts);
        seq.real_output(&mut au, pts, pts, &mut out);
    }
    assert!(seq.ready());
    // nal_ref_idc = 0.
    let mut au = real_au(&config, false, 2, 4);
    au[4] &= 0x1f;
    seq.submit_real(2 * SLOT);
    seq.real_output(&mut au, 2 * SLOT, 2 * SLOT, &mut out);
    assert!(!seq.ready());
    assert_eq!(seq.broken(), Some("non-reference real picture"));

    let mut seq = SkipSequencer::new(config.clone());
    let mut garbage = vec![0, 0, 0, 2, 0x41, 0x00];
    seq.submit_real(0);
    seq.real_output(&mut garbage, 0, 0, &mut out);
    assert_eq!(seq.broken(), Some("unparsable slice header"));

    // An encoder step above the assumed one leaves no room for the run limit.
    let mut seq = SkipSequencer::new(config.clone());
    for (index, (idr, frame_num, lsb)) in [(true, 0, 0), (false, 1, 4)].into_iter().enumerate() {
        let mut au = real_au(&config, idr, frame_num, lsb);
        let pts = index as i64 * SLOT;
        seq.submit_real(pts);
        seq.real_output(&mut au, pts, pts, &mut out);
    }
    assert_eq!(seq.broken(), Some("encoder POC step larger than expected"));
}

// ---- whole-stream model -----------------------------------------------------

/// What a conforming decoder derives from the packets: the frame_num rule
/// (7.4.3), POC type 0 (8.2.1.1) with its growth requirement in output
/// order, and the picture a P_Skip copy shows (the latest reference picture,
/// 8.2.4.2.1).
struct Decoder {
    config: SkipConfig,
    prev_ref_frame_num: u32,
    prev_poc_msb: i64,
    prev_poc_lsb: i64,
    reference: Option<u32>,
    last_poc: Option<i64>,
    shown: Vec<u32>,
    idr_slots: Vec<i64>,
}

impl Decoder {
    fn new(config: SkipConfig) -> Self {
        Self {
            config,
            prev_ref_frame_num: 0,
            prev_poc_msb: 0,
            prev_poc_lsb: 0,
            reference: None,
            last_poc: None,
            shown: Vec::new(),
            idr_slots: Vec::new(),
        }
    }

    /// `content` is the source frame a real picture shows; `None` marks a
    /// skip picture.
    fn decode(&mut self, avcc: &[u8], slot: i64, content: Option<u32>) {
        let nal = avcc_nals(avcc)[0];
        let max_frame_num = self.config.max_frame_num();
        let (idr, reference, frame_num, lsb) = match content {
            None => {
                let (frame_num, lsb, _) = read_skip(&self.config, nal);
                (false, false, frame_num, i64::from(lsb))
            }
            Some(_) => {
                let info = self.config.inspect(nal).unwrap();
                (
                    info.idr,
                    info.reference,
                    info.frame_num,
                    i64::from(info.poc_lsb.unwrap().0),
                )
            }
        };
        let max_lsb = i64::from(self.config.max_poc_lsb());
        if idr {
            assert_eq!(frame_num, 0);
            self.prev_poc_msb = 0;
            self.prev_poc_lsb = 0;
            self.last_poc = None;
            self.idr_slots.push(slot);
        } else {
            assert_eq!(
                frame_num,
                (self.prev_ref_frame_num + 1) % max_frame_num,
                "frame_num rule at slot {slot}"
            );
        }
        let msb = if idr {
            0
        } else if lsb < self.prev_poc_lsb && self.prev_poc_lsb - lsb >= max_lsb / 2 {
            self.prev_poc_msb + max_lsb
        } else if lsb > self.prev_poc_lsb && lsb - self.prev_poc_lsb > max_lsb / 2 {
            self.prev_poc_msb - max_lsb
        } else {
            self.prev_poc_msb
        };
        let poc = msb + lsb;
        if let Some(last) = self.last_poc {
            assert!(
                poc > last,
                "POC must grow in decode order at slot {slot} ({last} -> {poc})"
            );
        }
        self.last_poc = Some(poc);
        if reference {
            self.prev_poc_msb = msb;
            self.prev_poc_lsb = lsb;
            self.prev_ref_frame_num = frame_num;
            self.reference = content;
        }
        self.shown.push(match content {
            Some(id) => id,
            None => self.reference.expect("skip picture needs a reference"),
        });
    }
}

type Pending = (i64, bool, u32);

struct Model {
    config: SkipConfig,
    gop: u32,
    seq: SkipSequencer,
    packets: Vec<(i64, Vec<u8>, Option<u32>)>,
    frame_num: u32,
    lsb: u32,
    since_idr: u32,
}

impl Model {
    /// The model encoder: an IDR on its first picture, every `gop` pictures
    /// and when forced; frame_num and lsb advance per picture.
    fn output(&mut self, queue: &mut VecDeque<Pending>, keep: usize) {
        while queue.len() > keep {
            let (pts, force, id) = queue.pop_front().unwrap();
            let idr = force || self.since_idr == 0 || self.since_idr >= self.gop;
            if idr {
                self.frame_num = 0;
                self.lsb = 0;
                self.since_idr = 0;
            }
            let mut au = real_au(&self.config, idr, self.frame_num, self.lsb);
            let mut released = Vec::new();
            self.seq.real_output(&mut au, pts, pts, &mut released);
            self.seq.release_ready(&mut released);
            let (before, after) = released.split_at(released.partition_point(|s| s.pts < pts));
            for skip in before {
                self.packets.push((skip.pts, skip.avcc.clone(), None));
            }
            self.packets.push((pts, au, Some(id)));
            for skip in after {
                self.packets.push((skip.pts, skip.avcc.clone(), None));
            }
            self.frame_num = (self.frame_num + 1) % self.config.max_frame_num();
            self.lsb = (self.lsb + 2) % self.config.max_poc_lsb().max(1);
            self.since_idr += 1;
        }
    }
}

/// Drives schedule + sequencer + model encoder over `slots` slots and checks
/// what a decoder would see. `is_static(slot)` repeats the previous frame.
/// Returns the slots that carried an IDR and the number of skip pictures.
fn simulate(
    config: &SkipConfig,
    gop: u32,
    slots: u32,
    is_static: impl Fn(u32) -> bool,
    latency: usize,
) -> (Vec<i64>, u64) {
    simulate_with_requests(config, gop, slots, is_static, latency, &[])
}

/// [`simulate`] with a keyframe request (a resume after a pause) just before
/// each slot in `requests`. The pause itself leaves no trace: the session
/// clock is shifted so the slots on both sides of it are consecutive.
fn simulate_with_requests(
    config: &SkipConfig,
    gop: u32,
    slots: u32,
    is_static: impl Fn(u32) -> bool,
    latency: usize,
    requests: &[u32],
) -> (Vec<i64>, u64) {
    let mut schedule = Schedule::new(gop);
    let mut model = Model {
        config: config.clone(),
        gop,
        seq: SkipSequencer::new(config.clone()),
        packets: Vec::new(),
        frame_num: 0,
        lsb: 0,
        since_idr: 0,
    };
    let mut queue: VecDeque<Pending> = VecDeque::new();
    let (mut next_id, mut current) = (0u32, 0u32);
    let mut expected = Vec::new();
    for slot in 0..slots {
        let pts = i64::from(slot) * SLOT;
        let mut encode = |force: bool, id: u32, model: &mut Model| {
            model.seq.submit_real(pts);
            queue.push_back((pts, force, id));
        };
        if requests.contains(&slot) {
            schedule.request_key();
        }
        if slot == 0 || !is_static(slot) {
            next_id += 1;
            current = next_id;
            let force = schedule.plan_real();
            schedule.commit_real(force);
            encode(force, current, &mut model);
        } else {
            match schedule.plan_repeat(model.seq.ready(), config.max_run()) {
                RepeatPlan::Skip => {
                    schedule.commit_skip();
                    model.seq.submit_skip(pts, SLOT);
                }
                RepeatPlan::Encode { force_key } => {
                    schedule.commit_real(force_key);
                    encode(force_key, current, &mut model);
                }
            }
        }
        expected.push(current);
        model.output(&mut queue, latency);
    }
    model.output(&mut queue, 0);
    let mut rest = Vec::new();
    model.seq.release_all(&mut rest);
    for skip in rest {
        model.packets.push((skip.pts, skip.avcc, None));
    }
    // Every slot produced exactly one packet, in order.
    assert_eq!(model.packets.len() as u32, slots);
    let mut decoder = Decoder::new(config.clone());
    for (slot, (pts, avcc, content)) in model.packets.iter().enumerate() {
        assert_eq!(*pts, slot as i64 * SLOT, "packet order and timestamps");
        decoder.decode(avcc, slot as i64, *content);
    }
    // Each slot shows the latest source frame at or before it.
    assert_eq!(decoder.shown, expected, "pictures shown");
    (decoder.idr_slots, model.seq.skipped())
}

#[test]
fn static_scene_is_skipped_with_valid_numbering_and_a_wall_time_gop() {
    let config = amd();
    for latency in [0, 1, 3] {
        let (idrs, skipped) = simulate(&config, 120, 1200, |slot| slot > 3, latency);
        assert_eq!(
            idrs,
            (0..10).map(|i| i * 120).collect::<Vec<i64>>(),
            "keyframes stay on the 120-slot grid (latency {latency})"
        );
        // 13 of every 14 slots, minus the keyframes.
        assert!(skipped > 1000, "latency {latency}: skipped {skipped}");
    }
}

#[test]
fn a_requested_keyframe_restarts_the_skip_state_and_the_gop_grid() {
    let config = amd();
    // 500 lands inside a skip run, 777 on another one, 1000 on a moving
    // frame; skip slots are still waiting for pictures in flight.
    for latency in [0, 1, 3] {
        let (idrs, skipped) = simulate_with_requests(
            &config,
            120,
            1300,
            |slot| slot > 3 && slot != 1000,
            latency,
            &[500, 777, 1000],
        );
        assert_eq!(
            idrs,
            [
                0, 120, 240, 360, 480, // grid from the first picture
                500, 620, 740, // restarted by the request
                777, 897, // and again
                1000, 1120, 1240, // the moving frame requested at 1000
            ]
            .to_vec(),
            "latency {latency}"
        );
        assert!(skipped > 900, "latency {latency}: skipped {skipped}");
    }
}

#[test]
fn nothing_is_skipped_between_a_request_and_its_keyframe() {
    let mut schedule = Schedule::new(120);
    schedule.commit_real(false);
    for _ in 0..5 {
        assert_eq!(schedule.plan_repeat(true, 13), RepeatPlan::Skip);
        schedule.commit_skip();
    }
    schedule.request_key();
    // A repeat is encoded as the IDR itself, so is a real frame; a frame the
    // encoder did not take (dropped) leaves the request standing.
    assert_eq!(
        schedule.plan_repeat(true, 13),
        RepeatPlan::Encode { force_key: true }
    );
    assert!(schedule.plan_real());
    assert!(schedule.plan_real());
    schedule.commit_real(true);
    assert!(!schedule.plan_real());
    // The run counts from zero again and the keyframe cadence from the
    // forced picture: the next one is due 120 slots after it.
    for _ in 0..13 {
        assert_eq!(schedule.plan_repeat(true, 13), RepeatPlan::Skip);
        schedule.commit_skip();
    }
    assert_eq!(
        schedule.plan_repeat(true, 13),
        RepeatPlan::Encode { force_key: false }
    );
    schedule.commit_real(false);
    for _ in 0..104 {
        schedule.commit_skip();
    }
    assert!(!schedule.plan_real(), "slot 119 after the IDR");
    schedule.commit_skip();
    assert!(schedule.plan_real(), "slot 120 after the IDR");
}

#[test]
fn mixed_content_keeps_every_decoder_rule() {
    let config = amd();
    let mut seed = 7u32;
    let pattern: Vec<bool> = (0..3000)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            !(seed >> 24).is_multiple_of(7)
        })
        .collect();
    for latency in [0, 2, 4] {
        let (idrs, skipped) = simulate(&config, 120, 3000, |slot| pattern[slot as usize], latency);
        assert!(skipped > 500);
        for pair in idrs.windows(2) {
            assert!(pair[1] - pair[0] <= 120, "keyframe distance");
        }
    }
    // Long static stretches with a few moving frames in between.
    for latency in [0, 3] {
        let (_, skipped) = simulate(&config, 120, 5000, |slot| slot % 900 > 5, latency);
        assert!(skipped > 3000);
    }
}

#[test]
fn long_static_runs_alternate_with_real_pictures_to_keep_the_poc_range() {
    let config = amd();
    let (_, skipped) = simulate(&config, 240, 480, |slot| slot > 1, 0);
    // 13 skips and one real picture per 14 slots.
    assert!(skipped >= 13 * 30, "skipped {skipped}");
    assert!(skipped <= 480 / 14 * 13 + 13);
}

#[test]
fn moving_content_is_never_forced_or_skipped() {
    let config = amd();
    let (idrs, skipped) = simulate(&config, 120, 600, |_| false, 1);
    assert_eq!(skipped, 0);
    assert_eq!(idrs, vec![0, 120, 240, 360, 480]);
}

#[test]
fn type2_streams_never_skip_two_slots_in_a_row() {
    let config = SkipConfig::new(&sps_nal(77, 2, 0, 0, 120, 68), &hex(AMD_PPS)).unwrap();
    assert_eq!(config.max_run(), 1);
    let mut schedule = Schedule::new(120);
    schedule.commit_real(false);
    let (mut run, mut longest, mut skips) = (0, 0, 0);
    for _ in 0..100 {
        match schedule.plan_repeat(true, config.max_run()) {
            RepeatPlan::Skip => {
                schedule.commit_skip();
                run += 1;
                skips += 1;
            }
            RepeatPlan::Encode { force_key } => {
                schedule.commit_real(force_key);
                run = 0;
            }
        }
        longest = longest.max(run);
    }
    assert_eq!(longest, 1);
    assert_eq!(skips, 50);
}

#[test]
fn schedule_forces_a_keyframe_only_when_skipped_slots_delayed_it() {
    // Without skipped slots the encoder's own cadence is mirrored.
    let mut schedule = Schedule::new(4);
    for _ in 0..20 {
        assert!(!schedule.plan_real());
        schedule.commit_real(false);
    }
    // Skipped slots stretch the encoder's GOP: force on the wall-time grid.
    let mut schedule = Schedule::new(4);
    schedule.commit_real(false); // IDR at slot 0
    schedule.commit_skip(); // slot 1
    schedule.commit_skip(); // slot 2
    schedule.commit_skip(); // slot 3
    assert_eq!(
        schedule.plan_repeat(true, 13),
        RepeatPlan::Encode { force_key: true }
    );
    assert!(schedule.plan_real());
    schedule.commit_real(true); // IDR at slot 4
    assert!(!schedule.plan_real());
    assert_eq!(schedule.plan_repeat(true, 13), RepeatPlan::Skip);
    // A cannot-skip verdict always encodes.
    assert_eq!(
        schedule.plan_repeat(false, 13),
        RepeatPlan::Encode { force_key: false }
    );
}
