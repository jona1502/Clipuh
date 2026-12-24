# Changelog

All notable changes to clipuh will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html). Release
process: [docs/versioning.md](docs/versioning.md).

## [Unreleased]

## [0.2.0-rc.3] - 2026-12-24

### Added

- Linux: NVIDIA graphics cards can record through NVENC (GStreamer's `nvcodec` plugin; needs the
  proprietary driver). Not yet verified on NVIDIA hardware. AMD and Intel keep using VA-API.

### Changed

- Instant Replay only records while a game is in the foreground by default, so clipuh does not
  use the video encoder on the desktop. To clip the desktop or games in a window, turn off
  "Only record while a game is in the foreground" in Settings > Replay. Settings files that
  already contain a choice keep it.
- Instant Replay with the Quality profile no longer uses B-frames on NVIDIA and Intel graphics
  cards (Windows), so repeated frames of a static screen can skip the encoder as on AMD. Not
  measured on that hardware yet. Manual recordings are unchanged.
- Linux: the message shown without a hardware encoder says what AMD, Intel and NVIDIA need.

## [0.2.0-rc.2] - 2026-12-12

### Added

- Linux (x86_64, Wayland and X11): a first build of clipuh, released as
  `clipuh-vX.Y.Z-linux-x86_64.tar.gz` (see `README-LINUX.md` inside). Instant Replay and
  manual recording capture the screen through the desktop's screen-share dialog
  (xdg-desktop-portal + PipeWire); the choice is remembered so the dialog does not return
  on every start. Video is encoded only on the GPU (VA-API H.264, e.g. AMD radeonsi);
  without a hardware encoder recording reports an error instead of falling back to the
  CPU. Audio is AAC. Playback, thumbnails, trimming and frame-exact export use GStreamer.
  Tray icon, notifications, autostart and the save-replay hotkey work through the desktop
  portals (on Hyprland: `bind = SUPER, F9, global, dev.clipuh.Clipuh:save-replay`).
  Updates are not offered on Linux yet. This build is experimental.
- New optional setting "Only record while a game is in the foreground" (Settings >
  Replay, off by default). While no game is in front, Instant Replay stops encoding
  video and audio, so the GPU video encoder goes idle on the desktop. It waits
  10 seconds after the last game window (a quick alt-tab does not pause it) and
  resumes within about a second of a game coming back. What is already buffered stays
  and can still be saved with the hotkey; a clip then continues where the game left
  off. The capture bar and the tray show "Waiting for game". A game is a borderless
  or full-screen window covering its monitor; browsers and video players are not.
  Windowed games can be listed by program name in `settings.toml`
  (`replay.game_executables = ["game.exe"]`).
- New setting "Show a notice when a game is clipped" (on by default): a silent
  "Clipping <game>" popup once per game session, whether or not the setting above is
  on. It never plays a sound, never takes focus from the game and is not shown over
  exclusive full screen.

### Changed

- AMD graphics cards: manual recordings now use the same lighter Quality encoder settings
  as Instant Replay (no B-frames, 1.25x bitrate), which costs far less GPU encoder time.
  Other graphics cards are unchanged.
- The Quality menu and the storage estimates show the bitrate the graphics card's encoder
  is really given, e.g. 30 Mbps instead of 24 Mbps for Quality at 16 Mbps on AMD.
- Installer: `clipuh-setup.exe` is now a setup wizard (German or English, by the Windows
  language) instead of a one-click setup. You choose the install folder (clipuh is installed
  into a `ClipuhApp` folder inside it, by default in `%LOCALAPPDATA%` as before), can add an
  optional desktop shortcut and can start clipuh when the setup finishes. It still needs no
  administrator rights, and updates and uninstalling (Windows settings) work as before.
  Folders under Program Files or Windows, network and removable drives, folders you cannot
  write to, an existing `ClipuhApp` folder with other files in it, and a second install in
  another folder while clipuh is already installed are refused. If clipuh is running, the
  setup asks to close it and clipuh exits the same way as with "Exit clipuh" in the tray
  menu, so a running recording is finished first. The setup never forces it to quit;
  clipuh versions before this one have to be exited from the tray menu.
- Instant Replay: repeated video frames (static desktop, or a game rendering below the
  target fps) no longer run through the GPU video encoder. They are written as tiny
  skip pictures that show exactly the previous frame, so the video encode engine stays
  nearly idle on a static screen (AMD 1080p60: 34 % to 2.5 % process utilisation).
  Frame rate, timestamps, keyframe spacing (2 s) and picture quality are unchanged;
  saved clips contain one extra picture parameter set. Hardware that cannot do this
  falls back to the previous behaviour. `CLIPUH_SKIP_REPEATS=0` turns it off. See
  [docs/performance/replay-skip-repeats.md](docs/performance/replay-skip-repeats.md).

## [0.2.0-rc.1] - 2026-12-09

### Added

- Updates: clipuh looks for new versions (can be turned off) and downloads and installs
  one when you choose to. It does not restart while it is recording, saving or exporting.
  If clipuh cannot start, it offers a newer version. Needs the new setup; the portable ZIP
  does not update itself. Uninstall a 0.1.1 that was installed with its setup first.
- Settings > General update controls:
  - Turning on "Check for updates automatically" checks right away.
  - Shows how long ago updates were checked once clipuh is up to date, and says
    "Last check failed. Try again." when a background check failed and nothing else
    is going on.
  - Shows the available version and a progress bar while an update downloads.
  - A failed download keeps the offered update, so retrying is one click.
  - "Restart and Update" is dimmed up front, with the reason, while a recording,
    clip save or export is running; clicking it checks again.
  - Portable and development copies explain why they cannot update themselves.
  - New optional setting "Download updates automatically" (off by default). It only
    downloads; installing still needs a click.
  - New "Install When I Quit" button for a downloaded update: it installs when you quit
    clipuh, without restarting it. While clipuh minimises to the tray (the
    default), closing the window does not quit, so quit it from the tray.

### Fixed

- Desktop Audio keeps recording when two or more applications are recorded as
  separate sources; the separated apps are left out of it instead of the whole
  desktop track being dropped.
- Audio sources added, removed, enabled, disabled or retargeted while Instant
  Replay runs are applied immediately, without restarting the replay.
- Deleting a clip never deletes it permanently: where no Recycle Bin is available
  (for example on network paths), the clip is kept and an error is shown.
- A manual recording is no longer discarded because of an audio problem. Missing
  audio is recorded as silence and reported once the file is saved.
- Instant Replay and manual recordings with audio survive a stall of the recorder
  (for example a suspended process). The stalled time is skipped, and the replay
  buffer is kept.
- Instant Replay starts even if a selected audio device is missing, and records it
  once it is available.
- Audio sources that failed to open or lost their device reconnect automatically.
- An automatic replay restart keeps the audio settings and replay length changed
  since the replay was started.
- Sources added while Instant Replay runs get their own track right away when
  separate tracks are on, and turning separate tracks on or off takes effect
  immediately. Instant Replay can also start without any audio source and record
  sources added later.
- Saved replays contain only the audio tracks that were used, named after their
  sources. A track that several sources used in turn lists all of them, for
  example "Discord / Spotify".
- The ID of a deleted audio source is not reused, so a new source can no longer
  take over its track or name.
- An application source records all separately started instances of the
  application (up to 16) instead of just one, and Desktop Audio leaves all of them
  out.
- A selected output device is kept when applications are recorded separately.
- Instant Replay adjusts its audio sources when the Windows default device changes,
  so a device is neither left out nor recorded twice after the switch.

## [0.1.1] - 2026-11-20

### Fixed

- More reliable instant replay buffering and replay saves. (#62)
- More reliable recovery from capture and encoder failures. (#61)
- Safer clip saving and finalization when storage operations fail. (#60)

## [0.1.0] - 2026-11-15

First prerelease: a GitHub prerelease in the private repository for tag `v0.1.0` (`a7c45d9`),
with a manually attached `clipuh-v0.1.0-windows-x64.exe`, published before the automated
release workflow existed.

### Added

- Instant replay with a hybrid RAM/disk buffer (15 s to 5 min), saved to MP4 without
  re-encoding through a global, rebindable hotkey (default `Ctrl+Shift+F10`). (#10, #5)
- Manual recording of a monitor or window using Windows Graphics Capture and Media Foundation
  hardware H.264 encoding, without software fallback. (#1, #2)
- Video settings for 720p to 4K, 30/60/120 fps and bitrate, with storage estimates derived
  from the encoder settings. (#8, #9)
- Multi-source audio mixer: desktop, microphones and per-application loopback, up to 8
  sources, with one mixed track plus up to 4 isolated tracks per recording. (#4, #6, #17, #20)
- Per-source gain in dB and noise gates. (#42)
- Clip library with persistent index, grid and list views, search, filters, favourites,
  multi-select, rename, delete and show-in-folder. (#22, #27, #39, #40)
- Editor with video timeline, trim/split/delete, undo/redo and exact segment export. (#11, #25)
- Multi-track audio editing with waveforms, per-track gain, mute and solo, resizable tracks
  and timeline zoom; export with one mixed stereo AAC track. (#28, #41)
- Clip-saved notifications with quick actions, a bundled default sound and custom WAV/MP3
  sounds. (#26, #44, #45)
- App shell with Capture, Library, Editor and Settings pages, command palette and keyboard
  navigation; Capture dashboard cards. (#13, #14, #16, #47)
- Settings with category navigation: dark/light/system theme, accent colours, UI density,
  start with Windows, tray icon and minimise to tray, diagnostics logging with debug-log
  export. (#24, #37)
- clipuh logo and Windows application icon. (#21, #34)
- Single instance: a second start brings the running window to the front. (#53)
- Error dialogs and logged crash reports when clipuh cannot start or stops unexpectedly. (#53)
- CI for formatting, Clippy and tests on Windows. (#7)

### Changed

- Release builds run as a Windows GUI application without a console window. (#53)
- Lower encoder load for the Quality replay profile on AMD GPUs. (#50, #51)
- Smoother scrolling in the library and editor timeline. (#32)

### Fixed

- Consecutive replay saves and reliable shutdown of the replay buffer. (#30)
- Opening files and folders no longer blocks the UI. (#48)
- Timeline scrolling, audio track order and the initial window size. (#52)

[Unreleased]: https://github.com/jona1502/Clipuh/compare/v0.2.0-rc.3...HEAD
[0.2.0-rc.3]: https://github.com/jona1502/Clipuh/compare/v0.2.0-rc.2...v0.2.0-rc.3
[0.2.0-rc.2]: https://github.com/jona1502/Clipuh/compare/v0.2.0-rc.1...v0.2.0-rc.2
[0.2.0-rc.1]: https://github.com/jona1502/Clipuh/compare/v0.1.1...v0.2.0-rc.1
[0.1.1]: https://github.com/jona1502/Clipuh/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/jona1502/Clipuh/releases/tag/v0.1.0
