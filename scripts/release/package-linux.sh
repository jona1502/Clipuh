#!/usr/bin/env bash
# Packages a release build of clipuh for Linux x86_64.
#
#   scripts/release/package-linux.sh 0.1.0 [outdir] [path/to/clipuh]
#
# Expects `cargo build --release --locked -p clipper-app --bin clipuh` to have
# run. Writes to OUTDIR (default: dist):
#   clipuh-v<Version>-linux-x86_64.tar.gz         clipuh, desktop file, icons,
#                                                 notices, README-LINUX.md, install.sh
#   clipuh-v<Version>-linux-x86_64.tar.gz.sha256  "<hash>  <archive name>" (sha256sum -c)
set -euo pipefail

version="${1:?usage: package-linux.sh VERSION [OUTDIR] [BINARY]}"
outdir="${2:-dist}"
root="$(cd "$(dirname "$0")/../.." && pwd)"
exe="${3:-$root/target/release/clipuh}"
sizes=(16 24 32 48 64 128 256 512)

[[ -f "$exe" ]] || { echo "error: $exe not found (cargo build --release --locked -p clipper-app --bin clipuh)" >&2; exit 1; }

# Cheap ELF sanity check: 64-bit (class 2), little endian, x86-64 (machine 0x3e).
hdr="$(head -c 20 "$exe" | od -An -tx1 | tr -d ' \n')"
if [[ "${hdr:0:8}" != 7f454c46 || "${hdr:8:2}" != 02 || "${hdr:10:2}" != 01 || "${hdr:36:4}" != 3e00 ]]; then
  echo "error: $exe is not a 64-bit little-endian x86-64 ELF" >&2; exit 1
fi

name="clipuh-v$version-linux-x86_64"
mkdir -p "$outdir"
outdir="$(cd "$outdir" && pwd)"
archive="$outdir/$name.tar.gz"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
pkg="$stage/$name"
mkdir -p "$pkg"

install -m755 "$exe" "$pkg/clipuh"
install -m755 "$root/packaging/linux/install.sh" "$pkg/install.sh"
install -m644 "$root/packaging/linux/dev.clipuh.Clipuh.desktop" "$pkg/dev.clipuh.Clipuh.desktop"
install -m644 "$root/packaging/linux/README-LINUX.md" "$pkg/README-LINUX.md"
install -m644 "$root/THIRD_PARTY_NOTICES.md" "$pkg/THIRD_PARTY_NOTICES.md"
for s in "${sizes[@]}"; do
  install -Dm644 "$root/assets/branding/clipuh-icon-$s.png" "$pkg/icons/hicolor/${s}x${s}/apps/clipuh.png"
done

expected="$(
  { printf '%s\n' clipuh install.sh dev.clipuh.Clipuh.desktop README-LINUX.md THIRD_PARTY_NOTICES.md
    for s in "${sizes[@]}"; do echo "icons/hicolor/${s}x${s}/apps/clipuh.png"; done
  } | sed "s|^|$name/|" | sort)"

rm -f "$archive" "$archive.sha256"
# Reproducible: sorted names, fixed owner and mtime (SOURCE_DATE_EPOCH if set), no gzip timestamp.
(cd "$stage" && tar --sort=name --owner=0 --group=0 --numeric-owner \
  --mtime="@${SOURCE_DATE_EPOCH:-0}" -cf - "$name" | gzip -9n > "$archive")

# The archive must hold exactly the payload (files only, executables keep their bit).
actual="$(tar -tzf "$archive" | grep -v '/$' | sort)"
if [[ "$actual" != "$expected" ]]; then
  echo "error: unexpected archive contents:" >&2; echo "$actual" >&2; exit 1
fi
tar -tvzf "$archive" | awk -v n="$name" '$6 == n"/clipuh" || $6 == n"/install.sh" { if ($1 !~ /^-rwx/) { print "error: " $6 " is not executable" > "/dev/stderr"; bad=1 } } END { exit bad }'

hash="$(sha256sum "$archive" | cut -d' ' -f1)"
printf '%s  %s\n' "$hash" "$name.tar.gz" > "$archive.sha256"
echo "Packaged $archive ($(stat -c %s "$archive") bytes)"
echo "SHA-256 $hash"
