# Linux hardware H.264: GStreamer VA-API

`crates/clipper-encoder/src/backends/gstreamer_vaapi.rs`, the Linux
counterpart of `packet_encoder.rs`. Measured on CachyOS (kernel 7.3), KDE
Plasma 6 Wayland, AMD RX 7700 XT (VCN 4, radeonsi/Mesa 26.3), GStreamer 1.28.9,
release build, 2026-12-12, with other processes running on the machine.

## Pipeline

`appsrc (BGRx/BGRA, system memory or DMA-BUF) -> vapostproc (-> NV12 BT.709
limited range, scaling, VAMemory) -> vah264enc -> appsink (byte-stream, AU)`.
Only `va*h264enc` factories flagged `Hardware` are used; there is no x264 or
openh264 path, `NoHardwareEncoder` is returned without one.

## Stream the encoder produces (AMD)

High (Balanced, Quality) or Main (Performance), level 4.2 at 1080p60 and 5.1
at 1440p60, CABAC, one slice, `pic_order_cnt_type = 0`, P pictures with
`nal_ref_idc != 0`, SPS/PPS in front of every IDR, IDR every `key-int-max`
= 120 frames, `dts == pts`. The VUI carries no colour description, so players
assume BT.709 for HD themselves (the pixels are BT.709 limited range:
red 255,0,0 decodes to Y 63 U 103 V 241, white to 235/128/128).
`GstVideoEncoder` shifts output timestamps by 1000 h; the packet times are the
running times in the output segment, which equal the submitted times.

## Tuning

* CBR: `bitrate = mean`. VBR: `bitrate` is the **maximum**, `target-percentage`
  the mean as its percentage (50 to 100, so Quality's 2x peak is exactly 50).
* `target-usage = 7 - round(qvs * 6 / 100)` (0 -> 7, 50 -> 4, 100 -> 1).
* B-frames are always 0 (replay: `dts == pts`, latency, skip pictures); this
  differs from Windows Quality on non-AMD hardware, which uses 2.
* AMD Quality uses `H264Tuning::for_vendor` like Windows (QvS 50, 1.25x
  bitrate); the vendor is the PCI vendor of the encoder's render node.

## Results (Quality, base 16 Mbit/s -> AMD 30 Mbit/s target, textured moving content)

| | 1080p60 | 1440p60 |
|---|---|---|
| frames out of 600 (default queue 8; 1440p 12) | 600, 0 dropped | 600, 0 dropped |
| bitrate | 28.2 Mbit/s | 37.3 Mbit/s |
| process CPU (system memory input) | ~10 % of one core | ~20 % of one core |
| gpu_busy_percent | mean 5 %, max 8 | mean 7 %, max 11 |
| submit->packet latency p50 / p95 | 20 / 111 ms | 18 / 63 ms |

The latency tail and the drops at small queue depths come from the VCN clock
(`pp_dpm_vclk` swings between 24 MHz and 1.8 GHz several times a second under
this light load): one 1080p frame takes 6.6 ms in the fast and up to 25 ms in
the slow phase, in a ~0.75 s rhythm. With a queue of 4 about 8 % of the slots
were dropped at 1080p60; 6 gave 4 %, 8 and more gave none. Each frame in
flight pins its capture buffer (`PacketEncoder::set_max_in_flight`).

Output checks: the clips muxed by `clipper-replay` (`export_clip`) decode with
`ffmpeg -v error -i clip.mp4 -f null -` without a message; ffprobe shows
H.264 High, yuv420p, 60 fps, 600 frames.

## Skip pictures

Work with the `vah264enc` stream: the sequencer accepts it (POC lsb
patching), 526 of 526 skipped slots decode bit-identical to the previous
frame (checked with `framemd5`), 4 repeats went through the encoder (the
2 s IDR grid and the first pictures; those are re-encodes and differ by
design), timestamps stay regular. `CLIPUH_SKIP_REPEATS=0` disables.

## Not covered

NVIDIA is wired up but **was never run on NVIDIA hardware**; see the next
section. Intel uses the same `va`
elements (`vah264enc`/`vah264lpenc`) but was not tested. DMA-BUF input was
verified with a `vapostproc` DMA_DRM `XR24` producer; real PipeWire
screencast buffers (compositor modifiers) were not tried.

## NVIDIA (NVENC), unverified

`appsrc (system memory) -> cudaupload -> cudaconvertscale (NV12 BT.709,
CUDAMemory) -> nvcudah264enc | nvh264enc -> appsink`. Element and property
names were taken from the GStreamer 1.24.2 and 1.26.5 sources:

* 1.24 calls the maintained element `nvcudah264enc` (`rate-control`,
  `b-frames`, `zero-reorder-delay`), 1.26 `nvh264enc` (`rc-mode`, `bframes`,
  `zerolatency`). 1.24's own `nvh264enc` is a legacy element and is skipped.
* `bitrate` is the mean and `max-bitrate` the peak. Presets `p1`, `p3`, `p5`
  for Performance, Balanced, Quality; no B-frames, no lookahead.
* `cudaupload` cannot import DMA-BUF, so the capture asks for system memory
  when NVENC is the encoder (one copy per frame).
* VA-API is tried first. A machine with an AMD or Intel GPU that can encode
  next to the NVIDIA card therefore uses that one. If all VA-API encoders fail
  to open after the capture negotiated DMA-BUF, NVENC cannot take the frames.

To validate on an NVIDIA machine: the ignored tests and the benchmark below
(encoder name, 130 packets with IDRs at 0 and 120, no drops at 1080p60),
then a real replay with a static and a moving scene, and `ffmpeg -v error -i
clip.mp4 -f null -`.

Tools: `cargo run --release -p clipper-encoder --example gst_vaapi_bench --
size=1920x1080 seconds=10 profile=quality out=clip.mp4` and the ignored tests
(`cargo test -p clipper-encoder --lib gstreamer_vaapi -- --ignored`).
