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
