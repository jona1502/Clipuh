# Instant Replay: software skip pictures for repeated frames

Follow-up to `replay-gpu-load.md`. Hardware: AMD Radeon RX 9070 XT (VCN 5.0),
"AMDh264Encoder" Media Foundation MFT, Windows 11, release builds, measured
2026-12-10. NVIDIA and Intel were not available (see "Not verified").

## Problem

The replay buffer is constant frame rate. When WGC delivers nothing (static
desktop) or the game renders below the target fps, the pacer fills the empty
slots with repeats. A repeat used to be a full encode: the staged BGRA frame
went through the video processor again (BGRA to NV12) and a hardware encode.
On a static desktop that kept the Video Encode engine as busy as for real
frames (34 % process utilisation at 1080p60 Quality, at the engine's low clock
state) for pictures that carry no information.

## What it does now

`PacketEncoder::submit_repeat` (`crates/clipper-encoder/src/backends/
packet_encoder.rs`) no longer touches the GPU for a repeat. It queues a
placeholder; once every real picture submitted before it has left the encoder
(the MFT is asynchronous), the placeholder becomes an **all-skip P picture
built in software** (`crates/clipper-encoder/src/codecs/skip.rs`, 8-10 bytes):
a non-reference P slice (`nal_ref_idc = 0`, `nal_unit_type = 1`) whose
`mb_skip_run` covers the whole picture. With zero motion and no residual it
decodes to a bit-exact copy of the latest reference picture, which is the
previous real picture. Timestamps stay on the slot grid, so the clip is still
constant frame rate with 0 irregular intervals.

### Why it is valid (spec points, each also covered by a unit test)

- **Content.** `P_Skip` predicts from `RefPicList0[0]` (the highest `PicNum`,
  the latest reference picture) with a zero vector when a neighbour is
  unavailable or still. In an all-skip slice that holds by induction for every
  macroblock. Deblocking has boundary strength 0 (same reference, same vector,
  no coefficients) and the slice also disables it where the PPS allows.
- **Non-reference.** The picture never enters the DPB, so the encoder's next
  real picture still finds the references it was encoded against.
- **`frame_num`.** `(PrevRefFrameNum + 1) % MaxFrameNum`, the value the next
  real picture carries too; any number of skip pictures in a row share it.
- **Entropy coding.** The AMD streams are CABAC. A skip slice is written with
  CAVLC, which is one exp-Golomb code (`mb_skip_run = PicSizeInMbs`). That
  needs a PPS that differs from the encoder's only in `entropy_coding_mode_flag`
  and `pps_id`. It is derived bit for bit from the encoder's PPS and carried
  next to it (`CodecConfig::H264::extra_pps`, written as a second PPS in the
  `avcC` record of every clip). The entropy mode is a per-picture PPS property,
  so mixing CABAC and CAVLC pictures is legal. (A CABAC-coded skip slice would
  avoid the second PPS, but needs the arithmetic coder and its context tables
  and is less simple to verify; the CAVLC twin is a few bits of change.)
- **Picture order count.** What the AMD encoder emits (captured with
  `replay_packets_smoke dump=`, all three profiles): `pic_order_cnt_type = 0`
  with a **5-bit** `pic_order_cnt_lsb`, steps of 2 per picture, `frame_num`
  4 bits, `max_num_ref_frames = 4`, one slice per picture, CABAC, deblocking
  control present, P pictures with `nal_ref_idc = 2`, High profile for Balanced
  and Quality, Main for Performance (CBR, with filler NAL units). Each picture
  needs a distinct POC that grows in output order and the encoder's numbering
  leaves no room between two pictures, so the sequencer gives every skip picture
  the next POC and **adds the number of skip pictures to
  `pic_order_cnt_lsb` of every later real picture of the GOP** (a fixed-width
  field, patched in place; the IDR resets the shift). POC msb recovery needs two
  consecutive reference pictures to be less than `MaxPicOrderCntLsb / 2` apart,
  which for a 5-bit lsb allows **13 skip pictures in a row**; then one real
  repeat is encoded (about 1 slot in 14, which also refreshes the picture).
  With `pic_order_cnt_type = 2` (other vendors may use it) nothing is patched,
  but two non-reference pictures in a row are forbidden, so at most one skip
  picture in a row. Type 1 is not supported.
- **Keyframes.** The MFT counts a GOP in frames it receives, so a static
  stretch would stretch the keyframe distance in time. The submit side mirrors
  the encoder's cadence (`Schedule`) and, when a GOP worth of slots passed since
  the last IDR, the next real or repeated slot goes through the hardware with
  `CODECAPI_AVEncVideoForceKeyFrame` set just before `ProcessInput` of that
  frame. Keyframes stay exactly 2.000 s apart (measured, see below). A stream
  without skipped slots is never forced.
  `PacketEncoder::request_keyframe` (the first frame after a pause) goes through
  the same `Schedule`: the next real or repeated slot is an IDR, nothing is
  skipped before it (a skip picture would repeat a picture from before the
  pause), the sequencer drops its POC shift at that IDR, and the 2 s cadence
  counts from it.
- **Async ordering.** The sequencer tracks the pts of real pictures still in
  the MFT (including frames waiting for an input credit) and releases a skip
  picture only when all earlier ones are out, so `frame_num` and the POC are
  derived from the right predecessor and packets leave in decode order.

### Fallbacks (the old real-encode repeat path)

Any of these keeps the behaviour of `0.2.0-rc.1` for repeated slots:

- `CLIPUH_SKIP_REPEATS=0` (also `off`, `false`, `no`) in the environment, for
  A/B runs; `PacketEncoder::set_skip_repeats(false)` before the first frame.
- B-frames observed (reordered output). Replay no longer configures any, on any
  vendor (`H264Tuning::for_replay`).
- The MFT does not support `CODECAPI_AVEncVideoForceKeyFrame`.
- SPS/PPS not supported: interlaced, `pic_order_cnt_type = 1`, slice groups,
  explicit weighted prediction, not 4:2:0, unusual sizes.
- A real picture that is a B slice, has `nal_ref_idc = 0`, has an unparsable
  slice header or a larger POC step than 2: skipping stops for the session
  (the POC shift of later pictures keeps being applied so the numbering stays
  valid).
- The first two real pictures, a keyframe that is due, and the run limit above
  are encoded for real.

The reason is logged at replay start (`replay: repeated video slots: ...`) and
the number of software skip pictures at stop (`ReplayDiagnostics::
skipped_repeats`, `repeated_frames` still counts every filled slot).

## Measurements (AMD, 1080p60)

### Live replay, static desktop

`encoder_ab.py live replay_smoke label run=32 duration=30 fps=60 desktop=1
mic=0 profile=quality`, process counters, 20 s after 8 s warm-up. `before` is
`CLIPUH_SKIP_REPEATS=0` (the old behaviour) on the same binary.

| Metric | Before | After |
|---|---:|---:|
| Video Codec (process), median / mean | 34.45 / 34.21 % | **2.52 / 3.66 %** |
| Video Codec (system), median | 60.2 % | 26.8 % |
| GPU 3D (process), median | 0.86 % | 0.07 % |
| GPU Copy (system), median | 0.24 % | 0.04 % |
| CPU time of the process at 31 s | 3.3 s | 1.8 s |
| RAM tier at 30 s buffered | 21.9 MiB | 9.2 MiB |
| Encoded fps / dropped | 60.0 / 0 | 60.0 / 0 |
| Saves | 4/4 | 4/4 |
| Clip (probe_clip, Media Foundation decode) | 1919 frames, 60.000 fps, 0 long intervals, 0 errors | 1802 frames, 60.000 fps, 0 long intervals, 0 errors |
| Frames bit-identical to their predecessor (OpenCV/FFmpeg decode) | 10.5 % | 91.1 % |

The system figure includes about 25 % from other processes that were running.
The clip length differs because a clip starts at the keyframe at or before the
requested start (30 to 32 s). The "before" clip is mostly *not* identical
frame to frame because each hardware repeat re-quantises the picture; the
"after" frames are identical in every skip run.

### Paced synthetic load (clean comparison)

`scripts/perf/skip_gpu.py skip_repeat_check.exe SKIP move:600,static:600,
move:600,static:600` (real time 60 fps, 1080p, Quality), mean process Video
Codec utilisation per phase, 2 runs each, same session:

| Phase | skip=0 (old) | skip=1 (new) |
|---|---:|---:|
| moving | 10.14 / 10.04 % | 9.02 / 9.01 % |
| static | 8.77 / 8.66 % | **1.11 / 1.07 %** |

Static is about 1/14 of real work (one real picture per 14 slots plus the
keyframes). Moving content is unchanged (the small difference is the phase
alignment of the 1 s samples).

### Moving content live (animation workload, `replay_bench.ps1 -Workload anim`)

Quality, 1080p60. 12-17 % of the slots there are repeats. Process Video Codec
34.6 % before (one valid run; the other had a counter glitch) vs 7.7 / 7.8 %
after (two runs). The drop is larger than the repeat share alone predicts, so
the engine's clock state (utilisation is relative to the current clock)
contributes; do not read it as a per-frame saving. All saves 4/4, 60.0 fps,
0 dropped, `repeated_frames` 420 / 339 of which 414 / 338 software skip
pictures.

### Correctness and quality

- `skip_repeat_check` (production `PacketEncoder` path, random move/static
  patterns, Performance/Balanced/Quality, 1080p and 720p) written through the
  real replay buffer and MP4 exporter: one packet per slot on the slot grid,
  dts strictly increasing, keyframes exactly 2.000 s apart in every run,
  `probe_clip` (Media Foundation) decodes every frame with 0 errors at exactly
  60.000 fps with 0 long intervals.
- OpenCV/FFmpeg decode (an independent decoder): in every run every skip
  picture decodes **bit-identical to the picture before it** (0 mismatches in
  1387 + 722 + 722 + 1161 skip slots).
- The same patterns with `skip=0` vs `skip=1`, PSNR frame by frame: min
  63.6-64.4 dB, mean about 73.5 dB, i.e. including every real picture after a
  skip run (POC patched) the pictures are the same up to encoder noise.
- Rich static texture (`detail=`, 1920x1080 noise and edges, 36.8 dB against
  the source): PSNR of static frames against the source 36.86 / 36.60 dB with
  skip pictures vs 36.83 / 36.81 dB with hardware repeats (within 0.2 dB), and
  the clip is 4.0 MB instead of 9.7 MB. A hardware repeat of a static picture
  does not buy visible refinement here; the real picture every 14 slots and
  the keyframe every 2 s still refresh it.
- Encoder wall time of the synthetic 1590-slot pattern (throughput mode): 0.34 s
  vs 2.45 s.

## Not verified

- **NVIDIA and Intel** hardware encoders were not available. They are covered
  by the fallbacks above, not by measurement. Expected differences: NVENC and
  Intel MFTs support `ForceKeyFrame`; their SPS may use a larger POC lsb (fewer
  forced real repeats) or `pic_order_cnt_type = 2` (one skip picture in a row);
  B-frames are off for replay on all vendors, so Quality can skip there too.
- Hardware decoders other than Media Foundation's and FFmpeg's software path
  (browsers, phones, TVs). Mixing CAVLC and CABAC pictures and two PPS in
  `avcC` is standard, but only the two decoders above were run.
- Dark/particle content, long (hour) sessions, `frame_num` / POC wrap in a real
  encoder over many minutes (wrap is covered by the unit model and by the
  random patterns, which wrap frame_num and the POC lsb many times).
- Gaming fps impact (not measured, as in the earlier phases).

## Reproduce

```text
cargo build --release -p clipper-encoder --example skip_repeat_check --example probe_clip
cargo build --release -p clipper-recorder --example replay_smoke
skip_repeat_check out=on.mp4 dump=on.txt pattern=move:60,static:600,move:30,static:900 skip=1
skip_repeat_check out=off.mp4 pattern=move:60,static:600,move:30,static:900 skip=0
probe_clip on.mp4
python scripts/perf/skip_check.py on.mp4 on.txt --ref off.mp4
python scripts/perf/skip_gpu.py <skip_repeat_check.exe> 1 move:600,static:600,move:600,static:600 40
CLIPUH_SKIP_REPEATS=0 python scripts/perf/encoder_ab.py live <replay_smoke.exe> before run=32 duration=30 fps=60 desktop=1 mic=0 profile=quality
python scripts/perf/encoder_ab.py live <replay_smoke.exe> after run=32 duration=30 fps=60 desktop=1 mic=0 profile=quality
```
