#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf 'Usage: %s <binary-arch-1> <binary-arch-2> <output-dir>\n' "$(basename -- "$0")"
  printf 'Example: %s target/aarch64-apple-darwin/release/deepnode-gui target/x86_64-apple-darwin/release/deepnode-gui dist\n' "$(basename -- "$0")"
}

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  usage
  exit 0
fi

if [[ $# -ne 3 ]]; then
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

for tool in lipo sips iconutil codesign hdiutil; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    printf 'Error: required macOS tool not found: %s\n' "$tool" >&2
    exit 1
  fi
done

BIN_1_IN="$1"
BIN_2_IN="$2"
OUTPUT_DIR_IN="$3"

if [[ ! -f "$BIN_1_IN" ]]; then
  printf 'Error: first binary not found: %s\n' "$BIN_1_IN" >&2
  exit 1
fi

if [[ ! -f "$BIN_2_IN" ]]; then
  printf 'Error: second binary not found: %s\n' "$BIN_2_IN" >&2
  exit 1
fi

mkdir -p "$OUTPUT_DIR_IN"
BIN_1="$(abs_path "$BIN_1_IN")"
BIN_2="$(abs_path "$BIN_2_IN")"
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

# Find the largest square PNG in src-tauri/icons so downscaling preserves sharpness.
LARGEST_PNG=""
LARGEST_WIDTH=0
for png in "$ICONS_DIR"/*.png; do
  [[ -f "$png" ]] || continue
  dims="$(sips -g pixelWidth -g pixelHeight "$png" 2>/dev/null || true)"
  w="$(printf '%s\n' "$dims" | awk '/pixelWidth:/ { print $2; exit }')"
  h="$(printf '%s\n' "$dims" | awk '/pixelHeight:/ { print $2; exit }')"
  if [[ -n "$w" && -n "$h" && "$w" -eq "$h" && "$w" -gt "$LARGEST_WIDTH" ]]; then
    LARGEST_WIDTH="$w"
    LARGEST_PNG="$png"
  fi
done

if [[ -z "$LARGEST_PNG" ]]; then
  printf 'Error: no square PNG icons found in %s\n' "$ICONS_DIR" >&2
  exit 1
fi

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

DMG_STAGE="$WORK_DIR/dmg"
APP_DIR="$DMG_STAGE/DeepNode Copy.app"
ICONSET_DIR="$WORK_DIR/AppIcon.iconset"

mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources" "$ICONSET_DIR"

# Combine both architectures (arm64 and x86_64) into one universal Mach-O binary.
lipo -create "$BIN_1" "$BIN_2" -output "$APP_DIR/Contents/MacOS/deepnode-copy"
chmod 0755 "$APP_DIR/Contents/MacOS/deepnode-copy"

# Generate the full Retina iconset and compile it to AppIcon.icns.
icon_specs=(
  "16:icon_16x16.png"
  "32:icon_16x16@2x.png"
  "32:icon_32x32.png"
  "64:icon_32x32@2x.png"
  "128:icon_128x128.png"
  "256:icon_128x128@2x.png"
  "256:icon_256x256.png"
  "512:icon_256x256@2x.png"
  "512:icon_512x512.png"
  "1024:icon_512x512@2x.png"
)
for spec in "${icon_specs[@]}"; do
  px="${spec%%:*}"
  name="${spec#*:}"
  sips -z "$px" "$px" "$LARGEST_PNG" --out "$ICONSET_DIR/$name" >/dev/null
done
iconutil -c icns "$ICONSET_DIR" -o "$APP_DIR/Contents/Resources/AppIcon.icns"

tr -d '\r' < "$LICENSE_FILE" > "$APP_DIR/Contents/Resources/LICENSE"
chmod 0644 "$APP_DIR/Contents/Resources/LICENSE"

# Omit CFBundleDocumentTypes because the app does not handle Apple open-file events.
cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>DeepNode Copy</string>
	<key>CFBundleExecutable</key>
	<string>deepnode-copy</string>
	<key>CFBundleIconFile</key>
	<string>AppIcon</string>
	<key>CFBundleIdentifier</key>
	<string>com.deepnodestudios.deepnodecopy</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>DeepNode Copy</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>${VERSION}</string>
	<key>CFBundleVersion</key>
	<string>${VERSION}</string>
	<key>LSApplicationCategoryType</key>
	<string>public.app-category.utilities</string>
	<key>LSMinimumSystemVersion</key>
	<string>11.0</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSHumanReadableCopyright</key>
	<string>Copyright (c) 2026 DeepNode Studios</string>
</dict>
</plist>
EOF
chmod 0644 "$APP_DIR/Contents/Info.plist"

# Remove extended attributes (such as Finder/quarantine metadata) before signing.
xattr -cr "$APP_DIR" 2>/dev/null || true

# Ad-hoc signature so macOS arm64 permits running the unsigned bundle.
codesign --force --deep -s - "$APP_DIR"

ln -s /Applications "$DMG_STAGE/Applications"

# Normalize timestamps in the staging folder; -h avoids touching /Applications through the symlink.
TOUCH_TS="$(date -u -r "$SOURCE_DATE_EPOCH" '+%Y%m%d%H%M.%S')"
find "$DMG_STAGE" -exec touch -h -t "$TOUCH_TS" {} +

OUTPUT_DMG="$OUTPUT_DIR/DeepNode_Copy-${VERSION}-universal.dmg"
rm -f "$OUTPUT_DMG"
hdiutil create \
  -volname "DeepNode Copy" \
  -srcfolder "$DMG_STAGE" \
  -ov \
  -format UDZO \
  -fs HFS+ \
  "$OUTPUT_DMG"

printf 'Built %s\n' "$OUTPUT_DMG"
