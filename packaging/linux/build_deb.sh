#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf 'Usage: %s <path-to-deepnode-gui-binary> <output-dir>\n' "$(basename -- "$0")"
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

if [[ $# -ne 2 ]]; then
  usage >&2
  exit 1
fi

abs_path() {
  local target="$1"
  if [[ -d "$target" ]]; then
    (cd -- "$target" && pwd)
  else
    local dir
    dir="$(cd -- "$(dirname -- "$target")" && pwd)"
    printf '%s/%s\n' "${dir%/}" "$(basename -- "$target")"
  fi
}

# Read PNG width and height directly from the IHDR chunk to avoid external image tools.
png_dimensions() {
  local png="$1"
  local hex
  hex="$(od -An -tx1 -j 16 -N 8 "$png" | tr -d '[:space:]')"
  if [[ "${#hex}" -ne 16 ]]; then
    return 1
  fi
  local w=$(( 16#${hex:0:8} ))
  local h=$(( 16#${hex:8:8} ))
  if [[ "$w" -le 0 || "$h" -le 0 ]]; then
    return 1
  fi
  printf '%dx%d\n' "$w" "$h"
}

detect_deb_arch() {
  local bin="$1"
  local machine=""
  if command -v readelf >/dev/null 2>&1; then
    machine="$(readelf -h "$bin" 2>/dev/null | awk -F: '/Machine:/ { gsub(/^[[:space:]]+|[[:space:]]+$/, "", $2); print $2; exit }' || true)"
  fi
  case "$machine" in
    *"X86-64"*|*"x86-64"*) printf 'amd64\n' ;;
    *"AArch64"*|*"aarch64"*) printf 'arm64\n' ;;
    *"ARM"*) printf 'armhf\n' ;;
    *"80386"*) printf 'i386\n' ;;
    *"RISC-V"*) printf 'riscv64\n' ;;
    *) dpkg --print-architecture ;;
  esac
}

if ! command -v dpkg-deb >/dev/null 2>&1; then
  printf 'Error: dpkg-deb is required.\n' >&2
  exit 1
fi

BINARY_IN="$1"
OUTPUT_DIR_IN="$2"

if [[ ! -f "$BINARY_IN" ]]; then
  printf 'Error: binary not found: %s\n' "$BINARY_IN" >&2
  exit 1
fi

mkdir -p "$OUTPUT_DIR_IN"
BINARY="$(abs_path "$BINARY_IN")"
OUTPUT_DIR="$(abs_path "$OUTPUT_DIR_IN")"
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/../.." && pwd)"
ICONS_DIR="$REPO_ROOT/src-tauri/icons"
LICENSE_FILE="$REPO_ROOT/LICENSE"

if [[ ! -f "$REPO_ROOT/Cargo.toml" ]]; then
  printf 'Error: root Cargo.toml not found at %s\n' "$REPO_ROOT/Cargo.toml" >&2
  exit 1
fi

if [[ ! -f "$LICENSE_FILE" ]]; then
  printf 'Error: LICENSE file not found at %s\n' "$LICENSE_FILE" >&2
  exit 1
fi

# Reproducible builds: deterministic locale, timezone, permissions, and timestamps.
export LC_ALL=C
export TZ=UTC
export SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-1735689600}"
umask 022

VERSION="$(tr -d '\r' < "$REPO_ROOT/Cargo.toml" | awk '
  /^\[workspace\.package\]/ { in_section=1; next }
  /^\[/ { in_section=0 }
  in_section && /^[[:space:]]*version[[:space:]]*=/ {
    sub(/^[^"]*"/, "")
    sub(/".*$/, "")
    print
    exit
  }
')"
if [[ -z "$VERSION" ]]; then
  printf 'Error: could not read workspace.package.version from %s\n' "$REPO_ROOT/Cargo.toml" >&2
  exit 1
fi

ARCH="$(detect_deb_arch "$BINARY")"

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT
PKG_DIR="$WORK_DIR/pkg"
mkdir -p "$PKG_DIR/DEBIAN"

install -Dm0755 "$BINARY" "$PKG_DIR/usr/bin/deepnode-copy"
install -Dm0644 "$SCRIPT_DIR/deepnode-copy.desktop" "$PKG_DIR/usr/share/applications/deepnode-copy.desktop"

# Install hicolor icons at each PNG's actual pixel dimensions.
ICON_COUNT=0
for icon_name in 32x32.png 64x64.png 128x128.png "128x128@2x.png" icon.png; do
  src_icon="$ICONS_DIR/$icon_name"
  [[ -f "$src_icon" ]] || continue
  dims="$(png_dimensions "$src_icon" || true)"
  [[ -n "$dims" ]] || continue
  w="${dims%x*}"
  h="${dims#*x}"
  [[ "$w" -eq "$h" ]] || continue
  dest_icon="$PKG_DIR/usr/share/icons/hicolor/${w}x${h}/apps/deepnode-copy.png"
  if [[ ! -f "$dest_icon" ]]; then
    install -Dm0644 "$src_icon" "$dest_icon"
    ICON_COUNT=$((ICON_COUNT + 1))
  fi
done

if [[ "$ICON_COUNT" -eq 0 ]]; then
  printf 'Error: no usable square PNG icons found in %s\n' "$ICONS_DIR" >&2
  exit 1
fi

# Debian Policy §12.5 expects the package license at /usr/share/doc/<pkg>/copyright.
mkdir -p "$PKG_DIR/usr/share/doc/deepnode-copy"
{
  printf 'Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/\n'
  printf 'Upstream-Name: DeepNode Copy\n'
  printf 'Source: https://github.com/deepnodestudios/deepnode-copy\n\n'
  printf 'Files: *\n'
  printf 'Copyright: 2026 DeepNode Studios\n'
  printf 'License: MIT\n'
  tr -d '\r' < "$LICENSE_FILE" | sed 's/^$/./; s/^/ /'
} > "$PKG_DIR/usr/share/doc/deepnode-copy/copyright"
chmod 0644 "$PKG_DIR/usr/share/doc/deepnode-copy/copyright"

# File manager context menu entries for KDE Dolphin, Nemo, and Nautilus.
install -Dm0644 "$SCRIPT_DIR/file-managers/deepnode-copy-kio.desktop" \
  "$PKG_DIR/usr/share/kio/servicemenus/deepnode-copy.desktop"
install -Dm0644 "$SCRIPT_DIR/file-managers/deepnode-copy.nemo_action" \
  "$PKG_DIR/usr/share/nemo/actions/deepnode-copy.nemo_action"
install -Dm0644 "$SCRIPT_DIR/file-managers/deepnode-copy-nautilus.py" \
  "$PKG_DIR/usr/share/nautilus-python/extensions/deepnode-copy.py"

# Resolve shared-library Depends with dpkg-shlibdeps when available.
SHLIB_DEPENDS=""
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
  SHLIB_DIR="$WORK_DIR/shlibdeps"
  mkdir -p "$SHLIB_DIR/debian"
  # dpkg-shlibdeps expects a minimal debian/control in its working directory.
  cat > "$SHLIB_DIR/debian/control" <<'EOF'
Source: deepnode-copy

Package: deepnode-copy
Architecture: any
EOF
  if SHLIB_OUT="$(cd -- "$SHLIB_DIR" && dpkg-shlibdeps -O "$PKG_DIR/usr/bin/deepnode-copy" 2>&1)"; then
    SHLIB_DEPENDS="$(printf '%s\n' "$SHLIB_OUT" | sed -n 's/^shlibs:Depends=//p' | head -n 1)"
  else
    printf 'Warning: dpkg-shlibdeps failed; continuing with xdg-utils only:\n%s\n' "$SHLIB_OUT" >&2
  fi
else
  printf 'Warning: dpkg-shlibdeps not found; continuing with xdg-utils only.\n' >&2
fi

# The window library loads these by name while it runs, so dpkg-shlibdeps cannot see them.
DEPENDS="libx11-6, libx11-xcb1, libxcursor1, libxi6, libxrandr2, libxkbcommon0, libxkbcommon-x11-0, libfontconfig1, xdg-utils"
if [[ -n "$SHLIB_DEPENDS" ]]; then
  DEPENDS="${SHLIB_DEPENDS}, ${DEPENDS}"
fi

INSTALLED_SIZE="$(du -sk "$PKG_DIR/usr" | awk '{ print $1 }')"

cat > "$PKG_DIR/DEBIAN/control" <<EOF
Package: deepnode-copy
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${INSTALLED_SIZE}
Maintainer: DeepNode Studios <deepnodestudios@gmail.com>
Homepage: https://deepnodestudios.net/deepnodecopy/
Depends: ${DEPENDS}
Recommends: xdg-desktop-portal, zenity
Suggests: python3-nautilus
Description: Fast file copy, move, and verification manager
 DeepNode Copy copies, moves, and verifies files with checksums,
 conflict handling, queueing, and transfer history.
EOF
chmod 0644 "$PKG_DIR/DEBIAN/control"

# Refresh desktop and icon caches without setting xdg-mime defaults,
# so DeepNode Copy never becomes the default handler for folders.
cat > "$PKG_DIR/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ]; then
  if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q /usr/share/applications || true
  fi
  if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
  fi
fi
EOF
chmod 0755 "$PKG_DIR/DEBIAN/postinst"

cat > "$PKG_DIR/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database -q /usr/share/applications || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
fi
EOF
chmod 0755 "$PKG_DIR/DEBIAN/postrm"

# Record sorted file checksums for dpkg --verify.
(
  cd -- "$PKG_DIR"
  find usr -type f | LC_ALL=C sort | while IFS= read -r relpath; do
    md5sum "$relpath"
  done
) > "$PKG_DIR/DEBIAN/md5sums"
chmod 0644 "$PKG_DIR/DEBIAN/md5sums"

# Clamp timestamps so the resulting tar members inside the .deb are reproducible.
find "$PKG_DIR" -exec touch -h -d "@${SOURCE_DATE_EPOCH}" {} +

OUTPUT_DEB="$OUTPUT_DIR/deepnode-copy_${VERSION}_${ARCH}.deb"
# --root-owner-group avoids sudo/fakeroot; -Zxz ensures compatibility across Debian and Ubuntu.
dpkg-deb --root-owner-group -Zxz --build "$PKG_DIR" "$OUTPUT_DEB"

printf 'Built %s\n' "$OUTPUT_DEB"
