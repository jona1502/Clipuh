#!/usr/bin/env bash
# Installs clipuh for the current user from the unpacked release archive.
#
#   ./install.sh              # to ~/.local
#   PREFIX=/usr/local ./install.sh   # elsewhere (needs write access)
#   ./install.sh --uninstall
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
prefix="${PREFIX:-$HOME/.local}"
sizes=(16 24 32 48 64 128 256 512)

if [[ "${1:-}" == "--uninstall" ]]; then
  rm -f "$prefix/bin/clipuh" "$prefix/share/applications/clipuh.desktop"
  for s in "${sizes[@]}"; do
    rm -f "$prefix/share/icons/hicolor/${s}x${s}/apps/clipuh.png"
  done
  echo "Removed clipuh from $prefix (settings and clips are kept)."
  exit 0
fi

install -Dm755 "$here/clipuh" "$prefix/bin/clipuh"
install -Dm644 "$here/clipuh.desktop" "$prefix/share/applications/clipuh.desktop"
for s in "${sizes[@]}"; do
  install -Dm644 "$here/icons/hicolor/${s}x${s}/apps/clipuh.png" \
    "$prefix/share/icons/hicolor/${s}x${s}/apps/clipuh.png"
done
command -v update-desktop-database >/dev/null && update-desktop-database "$prefix/share/applications" || true
command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" 2>/dev/null || true

echo "Installed clipuh to $prefix/bin/clipuh"
case ":$PATH:" in
  *":$prefix/bin:"*) ;;
  *) echo "Note: $prefix/bin is not in your PATH." ;;
esac
echo "See README-LINUX.md for the runtime packages clipuh needs."
