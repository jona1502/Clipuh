#!/usr/bin/env bash
# Installs the packages needed to build and test clipuh on Ubuntu 24.04
# (CI and release runners). Derived from the Linux dependency tree
# (`cargo tree --target x86_64-unknown-linux-gnu -e normal -p clipper-app`):
#   gstreamer, -app, -audio, -video (-sys: gstreamer + plugins-base dev files)
#   pipewire, libspa (-sys: libpipewire/libspa dev files; bindgen needs clang)
#   gpui: wayland-sys (libwayland), xkbcommon (+x11, libxcb), fontconfig, freetype
# Pure Rust, nothing to install: x11rb, zbus, ashpd, ksni, rustls (no OpenSSL),
# ash/blade (Vulkan is loaded at run time), no ALSA, no zstd-sys.
# The plugin packages at the end are only for tests that build GStreamer pipelines.
set -euo pipefail

sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  build-essential pkg-config clang libclang-dev \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  libpipewire-0.3-dev libspa-0.2-dev \
  libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libx11-xcb-dev \
  libfontconfig-dev libfreetype-dev \
  gstreamer1.0-plugins-base gstreamer1.0-plugins-good
