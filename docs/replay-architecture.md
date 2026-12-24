# Hybrid instant replay buffer

## Pipeline

```text
WGC capture ─▶ FramePacer ─▶ PacketEncoder (D3D11 VP BGRA→NV12, async HW H.264 MFT)
                                  │ AVCC packets (track 0)
WASAPI ─▶ TimelineMixer ─▶ AAC MFT ─┤ raw AAC packets (tracks 1..)
                                  ▼
                       ReplayBuffer::push  (recorder worker thread, no I/O)
                       ├── RAM tier: Vec<Arc<Gop>> within memory budget
                       └── spill thread ─▶ SegmentStore (SSD, *.tmp + rename)
SaveReplay ─▶ ReplayBuffer::snapshot (Arc clones, O(GOPs))
          ─▶ Exporter thread ─▶ plan (keyframe select, trim, rebase)
          ─▶ mp4 muxer ─▶ <clip>.mp4.partial ─▶ flush ─▶ rename ─▶ ReplaySaved
```

Crates: `clipper-replay` (pure Rust, no UI, no platform code except a free-space
query) owns buffer, segments, planning and MP4 muxing. `clipper-encoder` owns
the Windows packet encoder. `clipper-recorder` wires capture, audio, encoder,
buffer and exporter on its worker thread. The UI only sends commands and
renders events.

## Contract (`clipper-replay::packet`)

* Time base: 100 ns ticks, one monotonic session timeline for all tracks
  (QPC; zero = audio mixer origin, same as manual recordings).
* Track 0 = H.264 video (AVCC payload, SPS/PPS in `CodecConfig`), tracks 1..
  = AAC-LC raw access units. Track 1 is the primary mix, tracks 2..5 are four
  reserve slots. A replay always encodes all five audio tracks (silence
  included), whatever the sources are, so a source can be added, removed or
  retargeted and separate tracks switched on or off while it runs. The layout
  is fixed for the session, but which source feeds an audio track changes
  while it runs: the session records this in a `TrackTimeline` (same ticks),
  carried by every `ReplaySnapshot`. The exporter resolves each audio track against the
  exact video interval of the clip (after keyframe alignment): unused tracks
  (the mix included) are not written, so a clip may have no audio; the others
  are numbered 1.. in layout order and named after their owners (several
  owners of one slot joined with " / ").
* `dts <= pts`, `dts` strictly increasing per track. Audio: `pts == dts`.
* Packets are encoded data only: no raw frames are ever buffered beyond the
  4-texture encoder input pool.

## GOP grouping and keyframes

Packets are grouped by arrival into GOPs, each opened by a video IDR. The GOP
is the unit of eviction, spill and export. GOP length is 2 s (`gop_frames =
2 * fps`). Audio for the first ~100 ms of a GOP may arrive while the previous
GOP is still open, so retention and snapshots keep one extra GOP before the
first exported keyframe.

Without re-encoding a clip must start at an IDR. The exporter picks the
latest keyframe at or before `end - requested`, so a clip is between the
requested length and requested + one GOP (≤ 2 s) longer; the actual length is
reported in `SavedClip::duration`. Audio is trimmed to the video start/end on
AAC frame granularity (21.3 ms).

## Memory and SSD

RAM holds at most `memory_limit_bytes` (default 64 MiB) of charged packet
bytes (payload + 64 B overhead per packet). Older GOPs are handed to a spill
thread over a bounded channel and written as immutable segment files in a
locked per-session directory under the cache root. Segments are deleted when
evicted and no export snapshot references them (`Arc<Segment>` drop). Stale
session directories of crashed processes are removed on the next start; only
files under the app-owned cache root are ever deleted, never saved clips.

If the SSD tier fails (disk full, permissions) the buffer continues RAM only
and reports `RamOnlyDegraded` with the reason; the replay may then be shorter
than configured.

## Integration (`clipper-recorder`)

One worker thread owns everything; `windows_worker.rs` holds
`replay: Option<ReplaySession>` and a lazily spawned `Exporter` (queue 3) that
outlives replay sessions, so `StopReplay` never cancels a running export.

`ReplaySession` (`replay_session.rs`) owns capture, `PacketEncoder`,
`RecordingAudio`, the `ReplayBuffer` (created when the first packet defines
the layout) and one GPU texture with a copy of the last captured frame.
Teardown order: capture, encoder, audio, buffer, D3D device.

Per service iteration (wake wait at most 30 ms, never more than ~250 ms of
work): at most 4 captured frames -> `FramePacer` (audio origin, same as manual
recordings) -> constant frame rate grid -> `PacketEncoder::submit`; then, when
WGC was silent (static scene), the last frame is re-submitted up to real time
minus one frame interval; then `RecordingAudio::pump` through the `AudioSink`
trait (shared with manual recording); then `poll` -> `ReplayBuffer::push`.
The encoder's audio layout is always `Mix` plus four reserve tracks
(`track_log::REPLAY_AUDIO_LABELS`; the labels are never written to a clip, the
timeline names or drops every track). `RecordingAudio` exists in every replay
session, also without any capturable source (`AudioCapture::start_empty`, no
thread): it takes the session origin, renders silence into the five tracks and
gains its first source live. Manual recordings and the audio test keep their
fixed layout (the mix plus one track per planned source, `NothingToCapture`
without a source).

Audio track timeline (`track_log.rs`): the session starts by setting every one
of the five tracks at session time 0 (the mix to "Mix" while a source is
planned, the slots to nobody), so no track is ever `Static` and a track nobody
fed is never written. Afterwards `LiveRouting` reports every change of who
owns a slot (`SlotChange`) at the mixer's output position
(`TimelineMixer::position_ticks`: session time, unchanged by a skipped stall,
jumping with the start of the video timeline), and the mix follows the planned
sources (unused again once the last removed source's tail was rendered). A
source's key is its id plus what it captures (`PlannedTrack::owner_key`); all
desktop shapes of one source share it. The timeline is pruned against the
buffer's start about every 10 s and a clone goes into every snapshot, also the
automatic save of a failing session.

Slots and tails (`clipper_audio::live`): with separate tracks on every running
source owns one slot. A source takes the slot it owned last if that is free,
else a slot never used, else the one released longest ago. A kept track never
moves and a failed start claims no slot. A removed source stops capturing at
once, but the samples it already delivered are still rendered (about 80 ms,
the mixer's jitter headroom): a slot counts as free only when the mixer renders
nothing into it any more, and the timeline releases it at that moment, so a
clip neither loses nor mislabels the tail. A source that has to take a slot
that still carries a tail (all other slots are taken, or the same source is
restarted for another application) owns it right away but is attached only
after the tail, so the tail never leaks into the new owner's isolated track;
until then it is in the mix only. Switching separate tracks off or on moves
the isolated send of every running source with a one-block cross-fade; no
capture is restarted and gain, gate and mix are untouched, and a source gets
its former slot back.

Constant frame rate: the video timeline is a grid of slots of one frame
interval (`SlotTimeline`). A real frame goes to slot `round(sample_time / I)`
and is submitted at `slot * I`; a frame whose slot is already taken is
discarded (counted); every empty slot before it is filled with a repeat of the
previous frame (at most 16 repeats per iteration, the real frame stays pending
and the rest carries over). A repeat is a software-built all-skip P picture
(`clipper-encoder` `codecs::skip`, `docs/performance/replay-skip-repeats.md`):
no GPU conversion and no encoder call; the stream carries a CAVLC twin of the
encoder's PPS (`CodecConfig::H264::extra_pps`) for it, at most 13 skip pictures
come in a row before a real repeat is encoded, and a keyframe due by wall time
is forced through the encoder. Unsupported streams, B-frames and
`CLIPUH_SKIP_REPEATS=0` use a hardware re-encode as before. Output is therefore exactly the configured fps (59.9-60.1 measured by
`probe_clip`), also for 17-59 fps content.

First frame: until the first video frame exists, audio is read and discarded
(rings never back up), the status warning is "waiting for the first video
frame", the audio/video clock drift check is off, and after 30 s without a
frame the session stops with `ReplayStopped{"the capture source delivered no
frames"}`. The audio timeline then starts at the first video sample.

Without any source a replay encodes silence into all five audio tracks until the
first source is added; the A/V start, the clock-stall skip, the encoder
watchdog (video packets only) and saves behave as with sources, and a clip
without sources contains no audio track.

Audio resilience (replay only; manual recording stays strict): dropped capture
frames and frames that miss the mixing window are counted, the mixer renders
silence for the gap and the status warning reads "audio glitch: N frames
lost". Loss or failure of a source (device removed) still stops the replay. A
`ReplayBuffer::push` `Invalid` error (dts not increasing) drops that packet,
counts it and warns. Pacer skips, late discards, audio glitches and invalid
packets are logged to stderr when the session stops.

File I/O on the worker thread: `ReplayBuffer::new` creates the SSD session
directory once. Clip folder creation and the on-disk name check run on the
export thread (`Exporter::try_submit_with` prepare hook); the worker only
reserves the name in memory (`ClipNames`). Once per replay start the export
thread removes `Clipper_Replay_*.mp4.partial` files older than 1 h in the clip
folder (no other file). Spilling runs on the spill thread, export on the
export thread.

### Games only (pause while no game is in front)

Setting `replay.games_only`, on by default since the version after 0.2.0-rc.2
(settings files that already name a value keep it). While it is on and no game is
in the foreground, the session does not encode: the GPU Video Encode engine and
the AAC encoders are idle.

* Detection (`clipper_core::game`, pure; `clipper_platform::windows::foreground`
  samples the facts, about 4 times per second, a few user32 calls). A game is a
  visible, not minimized, not cloaked window of another process that is a
  borderless popup (no title bar or sizing frame) covering its whole monitor
  (this is what exclusive full screen looks like too), or whatever
  `SHQueryUserNotificationState` reports as `QUNS_RUNNING_D3D_FULL_SCREEN`.
  Never a game: the desktop, taskbar, task switcher, start menu and the other
  shell windows, clipuh itself, and full-screen browsers, video players and
  slide shows (`QUNS_BUSY` is deliberately not used: F11 in a browser sets it).
  `replay.game_executables` (hand-edited in `settings.toml`) lists programs that
  always count while their window is in front: the answer for windowed games,
  the one known gap, and for a browser game.
* Hysteresis (`ReplayGate`): a game for 750 ms resumes, no game for 10 s
  pauses. An alt-tab to a chat or browser therefore never pauses; the poll
  interval is 250 ms, so a game coming back is recording about a second later.
  A replay started with the setting on waits for its first game.
* Paused means: nothing is submitted to the encoder (no frames, no repeats, no
  audio); capture and audio capture stay open (cheap, restarting them is slow)
  and only throw their data away (WGC is slowed to 2 updates per second, the
  newest frame is held); the status warning and `ReplayStatus::waiting_for_game`
  say so. The buffer is kept untouched, so a save while paused works and
  produces the footage from before the pause. If nothing was recorded yet
  (paused since the start) the save fails with "Nothing was recorded yet:
  Instant Replay is waiting for a game" and a pointer to the setting.
* Resume reuses the clock stall mechanism (`skip_stall`): the time that
  passed is cut out of the audio, video and pacer timelines by one shift, so
  time stamps continue without a gap, the muxer and exporter see one seamless
  stream, and no clip can stall or contain a hole. The first frame after resume
  is a forced IDR (`PacketEncoder::request_keyframe`: the keyframe schedule of
  the skip pictures forces it, ICodecAPI `AVEncVideoForceKeyFrame`, best effort;
  no skip picture is placed before it and the 2 s keyframe cadence counts from
  it) and the static-scene repeat source is
  re-staged from the newest captured frame, so the old desktop picture is never
  repeated into the game footage. A clip across a pause is therefore the last
  N seconds of footage with a hard cut at the join (no black or frozen filler).
  A pause at least as long as the replay length starts the buffer over (old
  footage would be gone from a running buffer anyway), which keeps a game
  session from yesterday out of today's clip.
* Audio pauses with the video: audio is rendered up to the video end when the
  pause begins and discarded afterwards, so audio and video can never drift
  apart over a pause.
* Status: tray label and tooltip "Waiting for a game", capture bar label
  "Waiting for game". The setting and the program list apply live
  (`RecorderCommand::SetReplayGames`) and are remembered for automatic restarts.

Game notice: with `replay.announce_clipping` (on by default, independent of
games only) the same sampling announces a game with the silent overlay toast
"Clipping <name>" (`RecorderEvent::GameDetected`). The name is the window
title without copyright tails (at most 40 characters), else the executable
name. `GameAnnouncer` announces once per game session: a game that has been in
front for 750 ms, and not again until no game was in front for 10 s (the same
window as the pause) or another game takes over, so alt-tabbing back and
flickers while a game starts do not repeat it. It uses the existing
non-activating, topmost toast window (`WS_EX_NOACTIVATE`, shown with
`SWP_NOACTIVATE`) and never the sound path: the toast plan has no sound
for it, whatever the sound setting says. Like every toast it is skipped over
exclusive full screen (where no overlay can be drawn) and honours the master
notification switch. Without either setting nothing is polled.

### Event flows

* `StartReplay` ok: `ReplayStarted{encoder}`, then `ReplayStatus` every
  second (`try_send`). Failure: `ReplayStopped{error: Some(reason)}`
  (lowercase fragment). Already running: `ReplayStarted` again. While a manual
  recording or audio test runs: `ReplayStopped{"stop the current recording first"}`.
* `StopReplay` (running or not): `ReplayStopped{None}`.
* Runtime failure (capture closed, encoder, lost audio source, buffer): the
  footage is kept first. If the buffer holds a complete keyframe-aligned span,
  an automatic save of the configured duration is queued exactly like a normal
  save (`ReplaySaving`, later `ReplaySaved`/`ReplaySaveFailed`), then the session is torn
  down and `ReplayStopped{Some(reason)}` is sent. Nothing is saved when the
  buffer is not ready yet. A user `StopReplay` or app shutdown never
  auto-saves.
* `SetReplayDuration`: ignored when idle; live `ReplayBuffer::set_duration`.
* `SaveReplay`: idle -> `ReplaySaveFailed{REPLAY_NOT_RUNNING}`; buffer not
  ready -> "The replay buffer is still filling; try again in a moment.";
  exporter queue full -> "Already saving clips; try again in a moment.";
  accepted -> `ReplaySaving`; the export thread sends `ReplaySaved{path,
  duration}` only after `export_clip` returned `Ok` (file renamed), otherwise
  `ReplaySaveFailed`. Names are `Clipper_Replay_YYYY-MM-DD_HH-MM-SS[_n].mp4`;
  names of queued/running exports are reserved (`ClipNames`).
* `StartRecording` / `StartAudioTest` while replay runs: `RecordingFailed` /
  `AudioTestFinished{error}` with "Stop instant replay first.".

Save jobs: every request gets an id (`save #N` in the logs) and an in-memory
name reservation; the same or an overlapping interval saved twice gives two
files. Lifecycle: `ReplaySaving` is sent before the job is submitted (so it
always precedes the result), then queued -> `export started` -> `ReplaySaved`
(only after the rename) or `ReplaySaveFailed`. Up to 4 jobs (1 running + 3
queued); a further request fails at once with "Already saving clips". Each job
owns its snapshot (`Arc` GOPs / segments), so eviction and `StopReplay` never
take its input away.

Completion delivery: the export thread hands results to a small forwarder
thread (`Completions`, unbounded channel, at most one pending event per
accepted job) that waits for room in the UI queue (`try_send` plus a 10 ms
sleep). A slow or stalled UI therefore never holds up the export thread or the
saves queued behind it.

Stop policy: `StopReplay` rejects nothing that was accepted. It releases
capture, encoder, audio and buffer synchronously (tens of ms), sends
`ReplayStopped{None}`, and lets accepted exports finish from their snapshots
on the export thread; their results arrive later. Stop never waits for disk
I/O.

UI: the recorder event loop runs on the main window. gpui refuses a window
update while that window is mid-update (a nested Win32 message loop can poll
the task then); the loop retries a frame later instead of exiting. Exiting
there used to stop event draining for good: completions piled up, the worker
blocked emitting `ReplayStopped`, so saves stalled and the toggle stayed on
"Stopping…".

Shutdown: the worker first lets already accepted saves finish
(`Exporter::finish_queued`, at most 10 s; the UI keeps draining events
meanwhile), then sets `shutting_down` (pending completion events are given up
if the queue is still full), drops the exporter, which fails whatever is still
queued with `Shutdown`, and then the forwarder. `Recorder::drop` also drains
events while joining.

Logs (stderr, `clipuh replay:` prefix): save accepted/rejected with interval,
export started, saved/failed, stop requested and release time, shutdown drain.

Stress check: `cargo run --release -p clipper-recorder --example
replay_stress` (back-to-back saves, stop right after a save, restart, stop with
queued saves, write failure then recovery).

Hardware check: `cargo run --release -p clipper-recorder --example
replay_smoke -- run=45 duration=30` then `probe_clip` on every clip.
