#!/usr/bin/env bash
set -euo pipefail

# Reproducible build & packaging pipeline for native MandroiPlayer.app and single MandroiPlayer.dmg.
# Outputs strictly into gitignored `dist/` (never modifies tracked files or private directories).

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
DIST_DIR="$ROOT_DIR/dist"
APP_NAME="MandroiPlayer"
APP_BUNDLE="$DIST_DIR/${APP_NAME}.app"
STAGE_DIR="$DIST_DIR/dmg-stage"
DMG_PATH="$DIST_DIR/${APP_NAME}.dmg"
MANIFEST_PATH="$DIST_DIR/build-manifest.json"
BUNDLE_ID="io.github.jeromychu23.mandroiplayer"
BUILD_CHANNEL="${MANDROIPLAYER_BUILD_CHANNEL:-local-dev-prototype}"

cd "$ROOT_DIR"

APP_VERSION="$(python3 -c 'import re, pathlib; m = re.search(r"^version\s*=\s*\"([^\"]+)\"", pathlib.Path("Cargo.toml").read_text(), re.M); print(m.group(1))')"
GIT_SHA="$(git rev-parse HEAD 2>/dev/null || echo unknown)"
GIT_SHORT="$(git rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
if [ -n "$(git status --porcelain 2>/dev/null || true)" ]; then
  GIT_DIRTY="dirty"
else
  GIT_DIRTY="clean"
fi

echo "==> Building release binary (${APP_NAME} v${APP_VERSION}, commit=${GIT_SHORT}, state=${GIT_DIRTY}, channel=${BUILD_CHANNEL})"
MANDROIPLAYER_BUILD_CHANNEL="$BUILD_CHANNEL" cargo build --release --locked --offline

BIN_SRC="$ROOT_DIR/target/release/orbit"
if [ ! -x "$BIN_SRC" ]; then
  echo "ERROR: Expected release binary not found at $BIN_SRC" >&2
  exit 1
fi

echo "==> Assembling ${APP_BUNDLE}"
rm -rf "$APP_BUNDLE" "$STAGE_DIR" "$DMG_PATH" "$MANIFEST_PATH"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"

cp "$BIN_SRC" "$APP_BUNDLE/Contents/MacOS/${APP_NAME}"
chmod 755 "$APP_BUNDLE/Contents/MacOS/${APP_NAME}"

# Bundle project own MIT LICENSE into Contents/Resources/LICENSE (required)
if [ ! -f "$ROOT_DIR/LICENSE" ]; then
  echo "ERROR: Root LICENSE file missing at $ROOT_DIR/LICENSE" >&2
  exit 1
fi
cp "$ROOT_DIR/LICENSE" "$APP_BUNDLE/Contents/Resources/LICENSE"
HAS_BUNDLED_LICENSE="true"

# Generate clean vector-free programmatic .icns icon using Python + sips + iconutil (no binary assets in git)
ICONSET_DIR="$DIST_DIR/AppIcon.iconset"
BASE_PNG="$DIST_DIR/icon_1024.png"
rm -rf "$ICONSET_DIR" "$BASE_PNG"
mkdir -p "$ICONSET_DIR"

python3 - "$BASE_PNG" <<'PY'
import struct, zlib, sys

out_path = sys.argv[1]
w = h = 512

def png_chunk(chunk_type: bytes, data: bytes) -> bytes:
    return struct.pack(">I", len(data)) + chunk_type + data + struct.pack(">I", zlib.crc32(chunk_type + data) & 0xFFFFFFFF)

raw = bytearray()
cx = cy = w / 2.0
for y in range(h):
    raw.append(0)
    dy = y - cy
    for x in range(w):
        dx = x - cx
        dist = (dx * dx + dy * dy) ** 0.5
        if dist < 110:
            r, g, b, a = 111, 234, 199, 255  # Mint core
        elif 140 <= dist <= 152:
            r, g, b, a = 78, 170, 185, 255   # Orbit ring
        elif dist < 240:
            r, g, b, a = 24, 34, 52, 255     # Deep ink badge
        else:
            r, g, b, a = 17, 23, 34, 255     # Outer dark frame
        raw.extend((r, g, b, a))

ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
idat = zlib.compress(bytes(raw), 6)
png = b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", ihdr) + png_chunk(b"IDAT", idat) + png_chunk(b"IEND", b"")
with open(out_path, "wb") as f:
    f.write(png)
PY

for sz in 16 32 128 256 512; do
  sips -z "$sz" "$sz" "$BASE_PNG" --out "$ICONSET_DIR/icon_${sz}x${sz}.png" >/dev/null
  dbl=$((sz * 2))
  if [ "$dbl" -le 512 ]; then
    sips -z "$dbl" "$dbl" "$BASE_PNG" --out "$ICONSET_DIR/icon_${sz}x${sz}@2x.png" >/dev/null
  fi
done
iconutil -c icns "$ICONSET_DIR" -o "$APP_BUNDLE/Contents/Resources/AppIcon.icns"
rm -rf "$ICONSET_DIR" "$BASE_PNG"

cat > "$APP_BUNDLE/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>${APP_NAME}</string>
  <key>CFBundleDisplayName</key>
  <string>${APP_NAME}</string>
  <key>CFBundleIdentifier</key>
  <string>${BUNDLE_ID}</string>
  <key>CFBundleVersion</key>
  <string>${APP_VERSION}+${GIT_SHORT}</string>
  <key>CFBundleShortVersionString</key>
  <string>${APP_VERSION}</string>
  <key>CFBundleExecutable</key>
  <string>${APP_NAME}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>MandroiPlayerSourceCommit</key>
  <string>${GIT_SHA}</string>
  <key>MandroiPlayerGitDirty</key>
  <string>${GIT_DIRTY}</string>
  <key>MandroiPlayerBuildChannel</key>
  <string>${BUILD_CHANNEL}</string>
</dict>
</plist>
EOF

echo "==> Ad-hoc signing ${APP_BUNDLE}"
codesign --force --deep --sign - "$APP_BUNDLE"
codesign --verify --deep --strict "$APP_BUNDLE"

echo "==> Packaging single DMG (${DMG_PATH})"
mkdir -p "$STAGE_DIR"
cp -R "$APP_BUNDLE" "$STAGE_DIR/"
ln -s /Applications "$STAGE_DIR/Applications"

hdiutil create \
  -volname "$APP_NAME" \
  -srcfolder "$STAGE_DIR" \
  -ov \
  -format UDZO \
  "$DMG_PATH" >/dev/null

rm -rf "$STAGE_DIR"

DMG_SIZE_BYTES="$(stat -f%z "$DMG_PATH")"
DMG_SHA256="$(shasum -a 256 "$DMG_PATH" | awk '{print $1}')"
BIN_SHA256="$(shasum -a 256 "$APP_BUNDLE/Contents/MacOS/${APP_NAME}" | awk '{print $1}')"

python3 - "$MANIFEST_PATH" "$APP_VERSION" "$GIT_SHA" "$GIT_DIRTY" "$BUILD_CHANNEL" "$DMG_SIZE_BYTES" "$DMG_SHA256" "$BIN_SHA256" "$HAS_BUNDLED_LICENSE" <<'PY'
import json, sys, pathlib

(
    manifest_path,
    app_version,
    git_sha,
    git_dirty,
    build_channel,
    dmg_size_bytes,
    dmg_sha256,
    bin_sha256,
    has_license,
) = sys.argv[1:]

manifest = {
    "app_name": "MandroiPlayer",
    "app_version": app_version,
    "own_source_license": "MIT (applies only to MandroiPlayer original source code; third-party crates, Android SDK/Emulator, system images, and Google Play/GMS remain under their respective original licenses)",
    "source_commit": git_sha,
    "git_dirty": git_dirty,
    "build_channel": build_channel,
    "artifacts": {
        "app_bundle": "dist/MandroiPlayer.app",
        "dmg_file": "dist/MandroiPlayer.dmg",
        "dmg_size_bytes": int(dmg_size_bytes),
        "dmg_sha256": dmg_sha256,
        "executable_sha256": bin_sha256,
        "bundled_own_license": has_license == "true",
    },
    "signing_and_notarization": {
        "app_signature_status": "ad-hoc-signed",
        "app_signature_detail": "MandroiPlayer.app is ad-hoc signed only (codesign --force --deep --sign -; no Apple Developer ID certificate; does not pass Gatekeeper spctl).",
        "dmg_signature_status": "unsigned",
        "dmg_signature_detail": "MandroiPlayer.dmg is unsigned (code object is not signed at all).",
        "notarization_status": "not-notarized",
        "notarization_detail": "Local development pipeline does not submit for Apple notarization and does not staple a notarization ticket.",
    },
    "local_dev_dependencies": [
        "macOS Apple Silicon (arm64) with Hypervisor.framework",
        "Android SDK platform-tools (adb) - local dev environment only, not bundled",
        "Android SDK emulator (arm64) - local dev environment only, not bundled",
        "Android ARM64 Google Play system image (google_apis_playstore;arm64-v8a) - local dev environment only, not bundled",
    ],
    "local_dev_vs_public_release_difference": {
        "local_dev_prototype": "MandroiPlayer.app is ad-hoc signed only (no Developer ID); MandroiPlayer.dmg is unsigned; both artifacts are not notarized and not stapled. Discovers local developer Android SDK without relying on shell PATH; runs dedicated isolated AVD for local end-to-end verification.",
        "public_github_release_blockers": [
            "No publicly licensed free offline bundle containing Google Play Store / Play Services (GMS) + ARM64 Android system image (P0 remains unpassed).",
            "Apple Developer ID signing for both .app and .dmg, plus Apple notarization and ticket stapling, are not performed on local development builds.",
        ],
    },
}

pathlib.Path(manifest_path).write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
PY

echo "==> Build complete"
echo "APP_BUNDLE=dist/${APP_NAME}.app"
echo "DMG_FILE=dist/${APP_NAME}.dmg"
echo "APP_VERSION=${APP_VERSION}"
echo "SOURCE_COMMIT=${GIT_SHA} (${GIT_DIRTY})"
echo "APP_SIGNATURE=ad-hoc-signed (no Developer ID; not Gatekeeper spctl verified)"
echo "DMG_SIGNATURE=unsigned"
echo "NOTARIZATION=not-notarized (no stapled ticket)"
echo "DMG_SIZE_BYTES=${DMG_SIZE_BYTES}"
echo "DMG_SHA256=${DMG_SHA256}"
echo "BIN_SHA256=${BIN_SHA256}"
echo "BUNDLED_LICENSE=${HAS_BUNDLED_LICENSE}"
echo "MANIFEST=dist/build-manifest.json"
