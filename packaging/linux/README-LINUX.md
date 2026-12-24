# clipuh for Linux (x86_64)

Unpack the archive and run `./install.sh` to install for your account:

- `~/.local/bin/clipuh`
- `~/.local/share/applications/dev.clipuh.Clipuh.desktop`
- `~/.local/share/icons/hicolor/<size>/apps/clipuh.png`

`./install.sh --uninstall` removes them again (settings and clips are kept). You can also
run `./clipuh` straight from the unpacked folder.

## Runtime requirements

The binary is built on Ubuntu 24.04 (glibc 2.39) and links the system libraries, so it needs
a distribution at least that recent. GStreamer plugins and the portal come from your system:

- GStreamer 1.24 or newer: the base, good and bad plugin sets, including the VA plugin
  (`vah264enc`; needs a Mesa VA-API driver such as radeonsi, or `intel-media-va-driver`
  (iHD) on Intel). `pipewiresrc` comes from PipeWire's GStreamer plugin
  (`gstreamer1.0-pipewire` on Debian/Ubuntu, `gst-plugin-pipewire` on Arch).
- NVIDIA: the proprietary driver with its CUDA and NVENC libraries (`libcuda.so.1`,
  `libnvidia-encode.so.1`) and the `nvcodec` plugin from the GStreamer bad plugins. Check with
  `gst-inspect-1.0 nvcodec`: it must list `nvcudah264enc` (GStreamer 1.24) or `nvh264enc`
  (1.26 and newer). NVIDIA support is new and has not been tested on many cards.
- An AAC encoder plugin for audio: `gst-libav` (`avenc_aac`; `gstreamer1.0-libav` on
  Debian/Ubuntu).
- PipeWire (with WirePlumber) for screen and audio capture.
- `xdg-desktop-portal` and a backend for your desktop (`-hyprland`, `-kde`, `-gnome`, `-wlr`,
  `-gtk`). Screen capture and the global hotkey go through it.
- A Wayland or X11 session, Vulkan drivers, a D-Bus session bus. A system tray (StatusNotifier)
  is optional; GNOME needs the AppIndicator extension.

Debian/Ubuntu:

```text
sudo apt install gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad \
  gstreamer1.0-libav gstreamer1.0-pipewire pipewire wireplumber xdg-desktop-portal \
  xdg-desktop-portal-gnome mesa-va-drivers mesa-vulkan-drivers
```

Fedora: `gstreamer1-plugins-{base,good,bad-free} gstreamer1-plugin-libav pipewire-gstreamer
pipewire xdg-desktop-portal-gnome` (H.264 encoders may need RPM Fusion). Arch:
`gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav gst-plugin-pipewire gst-plugin-va
pipewire xdg-desktop-portal-<backend>`.

## First start and the global hotkey

The first time you start Instant Replay, the desktop shows a screen sharing (screencast)
permission dialog. Choose the monitor or window to record; the choice is remembered, so later
starts do not ask again.

The "save replay" hotkey is a global shortcut that goes through the GlobalShortcuts portal, using the
app id `dev.clipuh.Clipuh` (hence the desktop file `dev.clipuh.Clipuh.desktop`).

- KDE and GNOME: the portal asks once to confirm or change the key. Change it later in the
  desktop's keyboard shortcut settings.
- Hyprland: the key is bound in `hyprland.conf`, for example
  `bind = SUPER, F9, global, dev.clipuh.Clipuh:save-replay`
  (then `hyprctl reload`). The shortcut id is `save-replay`.
- sway and other wlroots compositors: `xdg-desktop-portal-wlr` does not implement the
  GlobalShortcuts portal, so clipuh cannot register the hotkey there. A compositor that
  offers the portal binds it in its own config the way Hyprland does (app id
  `dev.clipuh.Clipuh`, shortcut id `save-replay`); otherwise save replays from the app or tray.

## Updates

The Linux build does not update itself. Download the new archive from the GitHub Releases
page and run `./install.sh` again. Verify downloads with `sha256sum -c clipuh-vX.Y.Z-linux-x86_64.tar.gz.sha256`.
The files are not signed.
