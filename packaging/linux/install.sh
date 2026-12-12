#!/usr/bin/env bash
# Installs clipuh for the current user from the unpacked release archive.
#
#   ./install.sh              # to ~/.local
#   PREFIX=/usr/local ./install.sh   # elsewhere (needs write access)
#   ./install.sh --uninstall
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
prefix="${PREFIX:-$HOME/.local}"
app_id="dev.clipuh.Clipuh"
sizes=(16 24 32 48 64 128 256 512)

# Best effort: a missing tool or a failing refresh must not fail the install.
refresh_caches() {
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$prefix/share/applications" >/dev/null 2>&1 || true
  fi
  if command -v gtk-update-icon-cache >/dev/null 2>&1 && [[ -f "$prefix/share/icons/hicolor/index.theme" ]]; then
    gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" >/dev/null 2>&1 || true
  fi
}

if [[ "${1:-}" == "--uninstall" ]]; then
  rm -f "$prefix/bin/clipuh" "$prefix/share/applications/$app_id.desktop" \
    "$prefix/share/applications/clipuh.desktop"
  for s in "${sizes[@]}"; do
    rm -f "$prefix/share/icons/hicolor/${s}x${s}/apps/clipuh.png"
  done
  refresh_caches
  echo "Removed clipuh from $prefix (settings and clips are kept)."
  exit 0
fi

install -Dm755 "$here/clipuh" "$prefix/bin/clipuh"
install -Dm644 "$here/$app_id.desktop" "$prefix/share/applications/$app_id.desktop"
rm -f "$prefix/share/applications/clipuh.desktop"  # old name from earlier builds
for s in "${sizes[@]}"; do
  install -Dm644 "$here/icons/hicolor/${s}x${s}/apps/clipuh.png" \
    "$prefix/share/icons/hicolor/${s}x${s}/apps/clipuh.png"
done
refresh_caches

echo "Installed clipuh to $prefix/bin/clipuh"
case ":$PATH:" in
  *":$prefix/bin:"*) ;;
  *) echo "Note: $prefix/bin is not in your PATH." ;;
esac
echo "See README-LINUX.md for the runtime packages clipuh needs."
