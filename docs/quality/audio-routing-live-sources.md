# Audio routing: desktop audio with separated apps, live source changes

Two reported bugs, fixed together because both live in the routing and the
capture lifecycle of the audio pipeline.

- **Bug 1**: Desktop Audio became silent when Spotify and Discord were
  recorded as separate sources.
- **Bug 2**: an audio source added while Instant Replay runs was not
  recorded until replay was restarted.

"Confirmed" below means verified in the code or by a test. "Assumption"
means not verifiable without real Windows hardware.

## 1. Existing architecture (before this change)

```
settings [[audio.sources]]
  -> clipper_storage AudioSettings::recording_options      (enabled sources)
  -> clipper_recorder AudioPlan::build                      (recording_audio.rs)
       resolve_selection -> alias_default_devices -> routing::plan
  -> clipper_audio AudioCapture::start_plan                (windows/engine.rs)
       one StreamThread per planned track (windows/stream.rs)
       endpoint loopback / process loopback INCLUDE|EXCLUDE / microphone
       -> bounded SPSC ring per track (ring.rs)
  -> RecordingAudio::ingest -> TimelineMixer::push          (mixer.rs, QPC timeline)
  -> TimelineMixer::render_until -> AudioSink::submit_audio
       stream 0 = mix, streams 1.. = isolated tracks (when separate tracks on)
  -> PacketEncoder (replay) / HardwareEncoder (manual recording)
```

- Source identity: the settings id (`u32`) of each mixer row. Applications
  are identified by executable name (`ProcessTarget::Executable`), re-resolved
  to a root pid after restarts (`process::find_process`).
- The encoder's audio track count is decided before the encoder is created
  (`AudioPlan::encoder_tracks`, `PacketEncoder::create_with_labels`).
- Statuses travel to the UI as `RecorderEvent::AudioSources`.

## 2. Root cause of Bug 1 (confirmed)

`clipper_audio::routing::plan` (crates/clipper-audio/src/routing.rs) planned
the desktop source as

- no app separated: endpoint loopback (full mix),
- one app separated: process loopback `EXCLUDE_TARGET_PROCESS_TREE` of it,
- **two or more apps separated: no track at all**, warning
  `DesktopRemainderUnavailable` ("Desktop audio is off ...").

So with Desktop + Spotify + Discord, the desktop source was never captured
and everything else (the game) was lost. The UI said so in small print
("Skipped while 2+ apps are recorded").

The underlying limit is real: `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS` has a
single `TargetProcessId`, so one process loopback client can exclude exactly
one process tree. There is no Windows API to exclude an arbitrary list of
processes from a loopback stream without a driver or virtual device.

## 3. Root cause of Bug 2 (confirmed)

- The recorder had no command for source changes. `RecorderCommand` had
  `SetAudioGain` and `SetAudioNoiseGate` only.
- `RecordingAudio` started a fixed set of capture threads and a fixed mixer
  (`TimelineMixer::new(origin, gains, separate)`), indexed by position.
- The UI (crates/clipper-ui/src/views/audio.rs) persisted the change and
  showed "Applies to the next recording or replay." (`topology_pending`).
- The module doc of recording_audio.rs stated it: "Enabling, disabling,
  adding or removing sources therefore applies to the NEXT session".

## 4. Supported exclusion semantics after the fix

| Selection | Desktop track | Content |
| --- | --- | --- |
| Desktop only | endpoint loopback of the chosen device | full mix |
| Desktop + 1 app (or Game), app not running | endpoint loopback of the chosen device (250 ms poll) | full mix until the app starts |
| Desktop + 1 app, one root process, no device selected | process loopback EXCLUDE of that tree (system-wide) | everything except that app |
| Desktop + 1 app with 2+ root processes, or a device selected while it runs | **composed** (below) | everything except all instances of that app |
| Desktop + 2+ apps | **composed**: one process loopback INCLUDE stream per other process with an audio session (on the chosen device), summed | everything except those apps, minus unseparable audio (below) |
| No process loopback (older Windows) | full mix, apps skipped with a warning | unchanged |

An application source (`StreamPlan::ProcessInclude(Executable)`) captures every
ROOT process of the executable (an instance without a same-executable
instance above it), one INCLUDE stream each, at most `MAX_PARTS`; the rest is
reported in the status. The desktop remainder leaves out the same set (all
roots of all excluded executables). `StreamPlan::ProcessInclude(Pid)` stays a
single stream.

Desktop remainder (`StreamPlan::DesktopRemainder { excluded, device }`,
crates/clipper-audio/src/desktop.rs (`remainder_plan`), parts.rs (`PartsWorker`),
windows/sessions.rs, `PartsThread` in windows/engine.rs):

- A worker thread polls the process table once a second (250 ms while the
  endpoint part captures), picks the parts with `desktop::remainder_plan`,
  and stops AND joins the old parts before starting new ones, so nothing is
  recorded twice across a mode switch. It joins on its own thread, never on
  the recorder's.
- In composed mode it lists the audio sessions
  (`IAudioSessionManager2::GetSessionEnumerator`,
  `IAudioSessionControl2::GetProcessId`) of the selected device only (every
  active render endpoint without a selection); a device that is not active
  gives "lost", never the sessions of another device.
- `desktop::compose` picks the processes to include:
  - skipped: any process inside an excluded tree (itself or an ancestor
    matches an excluded executable, case-insensitive, or pid);
  - **unseparable**: a process whose own tree contains an excluded process
    (including it would record the excluded app twice), and the Windows
    system sounds session (pid 0, no capturable process);
  - a process under another included process is covered by that tree;
  - at most `MAX_PARTS` (16) streams.
- Each included process gets its own capture thread and ring; the mixer sums
  a source's inputs before its gate and gain (`TimelineMixer::push_input`).
  Nothing is subtracted.
- Unseparable applications are shown on the Desktop row
  ("Not in desktop audio (would duplicate a separated app): ...") and logged.
- A composed desktop nobody plays through is quiet and capturing, not lost.
  A selected device that is missing is lost and latched as a device loss; an
  application that exits is never.
- A part never captures a reused pid: before activating, the process behind
  the id is checked (through a handle that stays open, so the id cannot be
  reused in between). A planned part is held to its executable, as the
  process table names it (the table is what the plan came from; the image
  path of a renamed running executable differs, and only a failed snapshot
  falls back to it). The same executable under the same pid is accepted: the
  next poll corrects roots and exclusions. Only a bare pid target holds to
  the creation time of the process it first saw.
- When a part turns lost or failed, the worker polls at once instead of
  waiting for its timer, so a remainder whose excluded app exits becomes the
  endpoint loopback in the same step. While a whole-remainder part (EXCLUDE
  or endpoint) is in trouble the poll stays at the fast pace (250 ms),
  because the process table can still list an exiting process for a moment.
  Only a change of state triggers this; INCLUDE parts that keep failing stay
  at the slow pace.
- Recorder: for a remainder on a selected device a loss only aborts a strict
  start (and counts in the loss notice) when the engine's failure latch is
  set. The engine latches device losses only, so a composed remainder whose
  apps exited, a protected process or a failed session listing just leaves
  the source `Waiting`.

Why not the alternatives:

- Exclude one app and keep the other: the other app is then recorded in two
  tracks and twice in the mix. Rejected (silent duplication).
- Subtract the app streams from the full mix: independent loopback copies are
  not sample-aligned, Windows applies per-stream processing and the apps may
  render to other endpoints; residue or doubled audio is unavoidable. Rejected.
- Driver / virtual device: out of scope by requirement.

### Remaining limitations (honest)

- Audio that is not in any separable process tree is missing from the
  composed desktop track (system sounds; a launcher that parented Spotify or
  Discord, often `explorer.exe` when the app was started from the shell and
  explorer itself plays sounds). It is reported, not recorded twice.
- A process that opens its first audio session joins the desktop track
  within about 1 s plus activation time (polling interval of the worker;
  `Timing::DEFAULT`). Sessions are listed even while silent, so an
  app that already has a session is captured before it plays. Likewise a new
  instance of a separated app can be in both its own track and the desktop
  track, or in neither, until the remainder's next poll (1 s; 250 ms while it
  captures the endpoint).
- Assumption to verify on hardware: Windows resolves "process tree" for
  process loopback from the same parent pids Toolhelp reports. If Windows
  treated a process differently, a part could contain an excluded app.
- Process loopback cannot be limited to a device: with a selected output
  device the remainder is composed from the processes that have a session on
  THAT device, but a process that plays on several devices is captured from
  all of them.
- Costs: one extra WASAPI process-loopback client and thread per captured
  process (typically a handful), 768 KiB mixer ring + 500 ms capture ring per
  part, and one process table snapshot per poll (one session enumeration per
  poll in composed mode). The other routing shapes are unchanged.

## 5. Live audio source changes (Bug 2)

Flow:

```
UI row change (toggle, add, remove, device/application choice)
  -> persist settings + RecorderCommand::SetAudioSources(recording_options)
  -> worker: only a running replay applies it (ReplaySession::reconfigure_audio)
  -> RecordingAudio::reconfigure
       AudioPlan::replan_with (same captured window, the new separate-tracks setting)
       LiveRouting::update (crates/clipper-audio/src/live.rs)
         separate tracks off: every slot is released first; on: after the changes
         LiveRouting::apply
         routing::diff(running, next): unchanged tracks keep running
         removed tracks: AudioCapture::remove_track (signal only) + mixer retire
         new tracks: device check, AudioCapture::add_track, mixer add_source
  -> statuses (Starting -> Capturing / Waiting / Failed) via AudioSources
```

- Desired configuration is the persisted settings; the applied state is the
  per-source status the recorder reports. A source that cannot start is
  `Failed(reason)`, never shown as capturing (TEST J).
- Video capture, the hardware encoder and the replay buffer are never
  touched; the replay keeps its history.
- A failure of a live-added device marks only that source `Failed`
  (`TrackRt::live_added`); devices present at session start keep their
  existing policy.
- Manual recordings and the audio test keep their sources and their track
  layout until they end (the UI shows "Applies to the next recording." there,
  also for the separate-tracks toggle; a running replay shows no such hint,
  it applies both live).
- A replay that started with no audio source has an audio session anyway
  (`AudioCapture::start_empty`, no thread): the mix and four reserve tracks
  encode silence until the first source is added, which then needs no
  restart. A clip made while no source was planned has no audio track.

### Worker lifecycle and concurrency

- Commands are processed in order on the single recorder thread, so the last
  `SetAudioSources` always wins; there is no pending asynchronous update that
  could overwrite a newer one (TEST K).
- `AudioCapture::add_track` only spawns a thread; WASAPI activation happens
  on that thread. `remove_track` only signals stop; the thread is joined once
  it has exited (`maintain`, `StreamThread::is_finished`), so the recorder
  never waits on a WASAPI shutdown and holds no lock while streams start.
- Track indexes are unique per capture and never reused; events and packets
  of removed tracks are ignored (generation-safe).
- After `stop`/`stop_and_drain`, `add_track` refuses (TEST L/U). Dropping the
  capture joins every worker, including retiring ones and the parts of multi-stream tracks.
- All channels are bounded (part hand-over channel `2 * MAX_PARTS`, events
  `event_capacity`, rings `ring_ms`).

### Replay slots (live tracks)

- Rules: with separate tracks on, every running source owns one of four slots.
  A source takes (1) the slot it owned last if free, else (2) a never used one,
  else (3) the one released longest ago (slots that still carry a tail last).
  A kept track never changes slots, also not when another source is replaced; a
  track restarted by `routing::diff` for the same source (another device, other
  exclusions, another application) is again its source's former slot; a failed
  `add_track` claims nothing. `separate_tracks` off releases all slots (every
  source stays in the mix, capture and gain untouched), on assigns them again,
  returning sources first.
- Tails: a removed source's slot is released only when the mixer no longer
  renders into it (`TimelineMixer::output_in_use`), and the timeline says so
  at that moment. If a source must take a slot that still carries a tail (four
  slots taken and one is replaced, or a source is retargeted), it owns the slot
  immediately but its isolated send is attached after the tail ended
  (`LiveRouting::settle`, every pump); until then it is in the mix only. So
  the tail is never mixed into the new owner's isolated track, never cut, and
  the timeline covers it. Moving a source between outputs (the toggle) is a
  one-block cross-fade of the isolated send (`TimelineMixer::set_output`):
  no click, the mix never changes.
- Timeline: every slot change is a `SlotChange` at the mixer's session
  position; key = source id + what it captures (`PlannedTrack::owner_key`; the
  desktop in full, without one app or without several shares one key and
  slot, a retargeted application or another output device is a new key). The
  recorder (`track_log.rs`) turns them into the `TrackTimeline` of every
  snapshot, with all five audio tracks explicit from session time 0.
- Tests: `crates/clipper-audio/src/live_slots_tests.rs` (rules, tails with the
  real mixer, toggle, failed add, retarget, desktop variants, and a seeded run
  of 1100 random operations that checks after every step that no slot is
  shared, a kept source never moves, no isolated block carries two sources and
  the timeline names the source that is really in each block, and after settling
  that timeline, routing and mixer agree and unused slots have no owner),
  `track_log.rs` (a session of changes resolved per clip interval) and
  `recording_audio.rs` (zero-source start, live changes, stall and late video
  start, manual layout unchanged).

### Mixer, replay continuity and timestamps

- The mixer is addressed by QPC position against the session origin. A new
  source contributes from its first packet's QPC position; nothing earlier is
  synthesized; the mix timeline is not reset or shifted (TEST P/Q/T).
- A removed source's already captured tail is rendered, then the source is
  dropped (`retire_source`); a finished part likewise
  (`retire_input`). In a replay the isolated output the source fed counts as
  occupied until then (`TimelineMixer::output_in_use`); see "Replay slots".
- Gain ramps, noise gates, dB mapping, the soft limiter and the Combined/Mix
  stream are unchanged; `TimelineMixer::new` keeps its exact behavior (all
  previous mixer and A/V-sync tests pass unchanged).
- The topology of a manual recording's file is fixed (an MP4 stream cannot
  gain tracks midway). With separate tracks, each isolated output stays owned
  by the source it was created for: a removed source leaves it silent, the
  same source re-enabled gets it back, and a newly added source is recorded
  in the mix only, with the status note "Recorded in the mix; its own track
  starts with the next session." (`LiveRouting::new`, fixed outputs). A manual
  recording never applies live source changes, so this only describes the
  routing layer.
- A replay always encodes the mix plus four reserve slots (`LiveRouting::replay`,
  see "Replay slots"); the source changes above and the separate-tracks toggle
  take effect live.
- Replacing one source's stream (other device, other app, desktop exclusion
  changed) stops the old stream before the new one starts: a short gap on
  that source only, never doubled audio.

## 6. Tests added

macOS-runnable (`cargo test -p clipper-audio -p clipper-recorder -p clipper-core`):

| Test | Scenario |
| --- | --- |
| `routing::desktop_and_two_apps_keeps_desktop_as_composite` | Bug 1 regression, TEST C/D |
| `routing::unseparated_apps_stay_in_the_desktop_remainder` | Desktop + 2 apps + other sources |
| `routing::source_ids_never_collide_across_many_sources`, `every_combination_is_disjoint` | TEST O, no duplicate routing |
| `routing::diff_*` (3) | minimal live diff, TEST H/I |
| `desktop::game_stays_in_desktop_while_two_apps_are_separated` | Bug 1: game kept, Spotify/Discord excluded |
| `desktop::*` (10 more) | children, nesting, unseparable ancestors, system sounds, pid targets, restart/pid reuse (TEST N), cycles, part bound, no sessions |
| `live::add_source_during_session_starts_only_that_track` | Bug 2 regression, TEST E |
| `live::remove_source_during_session_stops_only_that_track` | TEST F |
| `live::disable_and_re_enable_never_duplicates` | TEST G |
| `live::changed_process_selection_replaces_the_track` | TEST H |
| `live::changed_exclusion_reconfigures_only_the_desktop` | TEST I |
| `live::activation_failure_is_reported_and_isolated` | TEST J, V |
| `live::rapid_updates_converge_on_the_latest` | TEST K |
| `live::nothing_starts_after_shutdown` | TEST L, U |
| `live::many_sources_have_distinct_indexes` | TEST O |
| `live::added_source_joins_the_timeline_without_shifting_it` | TEST P, Q, R, T |
| `live::gains_survive_live_changes` | TEST S |
| `live::isolated_outputs_stay_owned_by_their_sources` | separate-track topology |
| `live::composed_desktop_keeps_rendering_next_to_two_apps` | TEST A-D at mixer level |

Windows-only unit tests (run by CI on `windows-latest`, no audio hardware):

| Test | Scenario |
| --- | --- |
| `recording_audio::every_source_has_a_track_or_a_reason` (updated) | Bug 1 regression in the session plan |
| `recording_audio::states_report_outputs_refusals_and_notes` | applied-state reporting, TEST J |
| `recording_audio::failed_live_added_device_is_failed_not_fatal` | TEST J, M |
| `recording_audio::worker_loss_after_start_leaves_capturing` | TEST M |
| `views::audio::desktop_note_names_every_separated_app`, `running_note_is_shown_only_while_capturing` | UI text |

Test A (desktop only) and B (desktop + one app) are covered by the existing
routing tests (`desktop_alone_is_an_honestly_labelled_full_mix`,
`desktop_and_one_app_use_exclusion`), which still pass.

## 7. Results

- macOS: `cargo fmt --all -- --check` clean; `cargo test -p clipper-audio
  -p clipper-recorder -p clipper-core` all passing (clipper-audio 86 unit
  tests).
- macOS cross-check: `cargo clippy -p clipper-audio -p clipper-recorder
  --target x86_64-pc-windows-msvc --all-targets -- -D warnings` clean
  (type-checks the WASAPI code; nothing is executed). `clipper-ui` cannot be
  cross-checked on macOS (a C dependency of GPUI needs the Windows SDK).
- Windows CI: see the pull request checks.
- Nothing here proves real capture of Spotify, Discord or a game. The plan
  below is required on Windows hardware.

## 8. Manual Windows validation plan (not yet run)

Record for each: expected routing, actual routing, recorded tracks (open the
saved clip in the editor), replay restarted (should be no), replay history
kept, A/V sync, `clipuh` log lines (`audio sources changed live`, `audio
source N: Not in desktop audio ...`), pass/fail.

| # | Scenario | Expected |
| --- | --- | --- |
| 1 | Desktop only | full mix |
| 2 | Desktop + Spotify | Desktop (without Spotify.exe) + Spotify |
| 3 | Desktop + Discord | Desktop (without Discord.exe) + Discord, incl. voice |
| 4 | Desktop + Spotify + Discord | Desktop (without Spotify.exe, Discord.exe) + both apps |
| 5 | as 4, both apps playing | no Spotify/Discord in the Desktop track |
| 6 | as 4 with a game playing | game audible in the Desktop track |
| 7 | add Spotify while replay runs | Spotify `Capturing` within ~1 s, no restart |
| 8 | add Discord while replay runs | as 7; desktop switches to composed |
| 9 | remove Spotify while replay runs | Spotify gone, desktop keeps game |
| 10 | disable and re-enable Desktop during replay | gap only while off |
| 11 | change Desktop exclusion during replay | only desktop restarts |
| 12 | close and restart Spotify | Spotify `Waiting` then `Capturing`; never in Desktop |
| 13 | close and restart Discord | as 12 |
| 14 | stop replay right after adding a source | clean stop, no orphan threads |
| 15 | save replay before and after live changes | both valid, history kept |
| 16 | levels, gain, mute, solo, gate after live changes | unchanged behavior |
| 17 | separate tracks on, add source live | in Mix and in its own reserve track from then on, no restart; the clip names it |
| 18 | no duplicate or missing game audio | game exactly once in the mix |
| 19 | Spotify started from Explorer, Explorer plays a sound | Desktop note lists explorer.exe |
| 20 | Windows notification sound with 2 apps separated | missing from Desktop, note lists system sounds |
