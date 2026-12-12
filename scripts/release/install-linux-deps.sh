#!/usr/bin/env bash
# Installs the -dev packages needed to build and test clipuh on Ubuntu 24.04
# (CI and release runners). GStreamer, PipeWire and D-Bus for the Linux
# backends; the rest is what GPUI needs (Wayland, X11/XCB, xkbcommon, Vulkan,
# fontconfig, TLS), following Zed's script/linux.
set -euo pipefail

sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  build-essential pkg-config cmake clang libclang-dev \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev libgstreamer-plugins-bad1.0-dev \
  libpipewire-0.3-dev libspa-0.2-dev \
  libdbus-1-dev \
  libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libx11-xcb-dev libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
  libxcb-xkb-dev libxcb-randr0-dev libxcb-xinput-dev \
  libvulkan-dev libdrm-dev libgbm-dev libegl-dev \
  libfontconfig-dev libfreetype-dev libasound2-dev libssl-dev libzstd-dev
