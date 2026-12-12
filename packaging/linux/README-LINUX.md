# clipuh for Linux (x86_64)

Unpack the archive and run `./install.sh` to install for your account:

- `~/.local/bin/clipuh`
- `~/.local/share/applications/clipuh.desktop`
- `~/.local/share/icons/hicolor/<size>/apps/clipuh.png`

`./install.sh --uninstall` removes them again (settings and clips are kept). You can also
run `./clipuh` straight from the unpacked folder.

## Runtime requirements

The binary is built on Ubuntu 24.04 (glibc 2.39) and links the system libraries, so it needs
a distribution at least that recent. GStreamer plugins and the portal come from your system:

- GStreamer 1.24 or newer: base, good and bad plugin sets, including the VA plugin
  (`vah264enc`; needs a VA-API driver for your GPU, for example `mesa-va-drivers` or
  `intel-media-va-driver`), plus `gstreamer1.0-pipewire`.
- PipeWire (with WirePlumber) for screen and audio capture.
- `xdg-desktop-portal` and a backend for your desktop (`-gnome`, `-kde`, `-gtk`, `-wlr`,
  `-hyprland`). Screen capture asks for permission through it.
- A Wayland or X11 session, Vulkan drivers, a D-Bus session bus. A system tray (StatusNotifier)
  is optional; GNOME needs the AppIndicator extension.

Debian/Ubuntu:

```text
sudo apt install gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad \
  gstreamer1.0-pipewire pipewire wireplumber xdg-desktop-portal xdg-desktop-portal-gnome \
  mesa-va-drivers mesa-vulkan-drivers
```

Fedora: `gstreamer1-plugins-{base,good,bad-free} pipewire-gstreamer pipewire xdg-desktop-portal-gnome`
(H.264 encoders may need RPM Fusion). Arch: `gst-plugins-base gst-plugins-good gst-plugins-bad
gst-plugin-pipewire gst-plugin-va pipewire xdg-desktop-portal-<backend>`.

## Updates

The Linux build does not update itself. Download the new archive from the GitHub Releases
page and run `./install.sh` again. Verify downloads with `sha256sum -c clipuh-vX.Y.Z-linux-x86_64.tar.gz.sha256`.
The files are not signed.
