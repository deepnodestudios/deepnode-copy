#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf 'Usage: APPIMAGETOOL=/path/to/appimagetool %s <path-to-deepnode-gui-binary> <output-dir>\n' "$(basename -- "$0")"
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

detect_appimage_arch() {
  local bin="$1"
  local machine=""
  if command -v readelf >/dev/null 2>&1; then
    machine="$(readelf -h "$bin" 2>/dev/null | awk -F: '/Machine:/ { gsub(/^[[:space:]]+|[[:space:]]+$/, "", $2); print $2; exit }' || true)"
  fi
  case "$machine" in
    *"X86-64"*|*"x86-64"*) printf 'x86_64\n' ;;
    *"AArch64"*|*"aarch64"*) printf 'aarch64\n' ;;
    *"ARM"*) printf 'armhf\n' ;;
    *"80386"*) printf 'i686\n' ;;
    *"RISC-V"*) printf 'riscv64\n' ;;
    *) uname -m ;;
  esac
}

if [[ -z "${APPIMAGETOOL:-}" ]]; then
  printf 'Error: APPIMAGETOOL environment variable must be set (no downloads are performed).\n' >&2
  usage >&2
  exit 1
fi

APPIMAGETOOL_BIN="$(command -v -- "$APPIMAGETOOL" 2>/dev/null || true)"
if [[ -z "$APPIMAGETOOL_BIN" || ! -x "$APPIMAGETOOL_BIN" ]]; then
  printf 'Error: APPIMAGETOOL is not an executable file: %s\n' "$APPIMAGETOOL" >&2
  exit 1
fi
APPIMAGETOOL_BIN="$(abs_path "$APPIMAGETOOL_BIN")"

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

APPIMAGE_ARCH="$(detect_appimage_arch "$BINARY")"

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT
APPDIR="$WORK_DIR/DeepNodeCopy.AppDir"
mkdir -p "$APPDIR"

install -Dm0755 "$BINARY" "$APPDIR/usr/bin/deepnode-copy"
install -Dm0644 "$SCRIPT_DIR/deepnode-copy.desktop" "$APPDIR/deepnode-copy.desktop"
install -Dm0644 "$SCRIPT_DIR/deepnode-copy.desktop" "$APPDIR/usr/share/applications/deepnode-copy.desktop"

mkdir -p "$APPDIR/usr/share/doc/deepnode-copy"
tr -d '\r' < "$LICENSE_FILE" > "$APPDIR/usr/share/doc/deepnode-copy/LICENSE"
chmod 0644 "$APPDIR/usr/share/doc/deepnode-copy/LICENSE"

# Populate hicolor icons and pick a top-level icon for AppDir/.DirIcon.
TOP_ICON=""
TOP_ICON_SIZE=0
ICON_COUNT=0
for icon_name in 32x32.png 64x64.png 128x128.png "128x128@2x.png" icon.png; do
  src_icon="$ICONS_DIR/$icon_name"
  [[ -f "$src_icon" ]] || continue
  dims="$(png_dimensions "$src_icon" || true)"
  [[ -n "$dims" ]] || continue
  w="${dims%x*}"
  h="${dims#*x}"
  [[ "$w" -eq "$h" ]] || continue
  dest_icon="$APPDIR/usr/share/icons/hicolor/${w}x${h}/apps/deepnode-copy.png"
  if [[ ! -f "$dest_icon" ]]; then
    install -Dm0644 "$src_icon" "$dest_icon"
    ICON_COUNT=$((ICON_COUNT + 1))
  fi
  # Prefer 256x256 for the top-level AppDir icon (universally accepted by appimagetool);
  # fall back to the largest available square icon.
  if [[ "$w" -eq 256 ]]; then
    TOP_ICON="$src_icon"
    TOP_ICON_SIZE=256
  elif [[ "$TOP_ICON_SIZE" -ne 256 && "$w" -gt "$TOP_ICON_SIZE" ]]; then
    TOP_ICON="$src_icon"
    TOP_ICON_SIZE="$w"
  fi
done

if [[ "$ICON_COUNT" -eq 0 || -z "$TOP_ICON" ]]; then
  printf 'Error: no usable square PNG icons found in %s\n' "$ICONS_DIR" >&2
  exit 1
fi

install -Dm0644 "$TOP_ICON" "$APPDIR/deepnode-copy.png"
ln -s "deepnode-copy.png" "$APPDIR/.DirIcon"

# The window library loads these by name, and not every system has them.
mkdir -p "$APPDIR/usr/lib"
for library in libxkbcommon-x11.so.0 libxcb-xkb.so.1; do
  found="$(ldconfig -p | awk -v name="$library" '$1 == name && !seen++ { print $NF }')"
  if [[ -z "$found" ]]; then
    printf 'Error: %s is not installed on this computer.\n' "$library" >&2
    exit 1
  fi
  install -m0644 "$(readlink -f -- "$found")" "$APPDIR/usr/lib/$library"
done

# AppRun passes all arguments straight through without shell word-splitting.
cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
set -eu
HERE="$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)"
export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec "$HERE/usr/bin/deepnode-copy" "$@"
EOF
chmod 0755 "$APPDIR/AppRun"

find "$APPDIR" -exec touch -h -d "@${SOURCE_DATE_EPOCH}" {} +

OUTPUT_APPIMAGE="$OUTPUT_DIR/DeepNode_Copy-${VERSION}-${APPIMAGE_ARCH}.AppImage"
# --no-appstream avoids requiring AppStream XML and prevents any network checks.
# It gives mksquashfs a time of its own, which refuses to have two.
env -u SOURCE_DATE_EPOCH ARCH="$APPIMAGE_ARCH" "$APPIMAGETOOL_BIN" --no-appstream "$APPDIR" "$OUTPUT_APPIMAGE"

printf 'Built %s\n' "$OUTPUT_APPIMAGE"
