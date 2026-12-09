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

fn bits_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:08b}")).collect()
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
