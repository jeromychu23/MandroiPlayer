#!/usr/bin/env bash
set -euo pipefail

# Local single-machine offline standalone DMG build pipeline (`dist/MandroiPlayer-Standalone.dmg`).
#
# CRITICAL DISTRIBUTION BOUNDARY:
# - Bundles clean local Android SDK platform-tools, intact emulator (preserving Google's signature
#   and `com.apple.security.hypervisor` entitlement), and ONE selected ARM64 Google Play system image
#   into `Contents/Resources/runtime/` for offline single-machine self-use ONLY.
# - NEVER upload `dist/MandroiPlayer-Standalone.dmg`, `dist/MandroiPlayer-Standalone/`,
#   or any bundled SDK/system-image/GMS files to GitHub or public releases!

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
DIST_DIR="$ROOT_DIR/dist"
APP_NAME="MandroiPlayer"
WORK_DIR="$DIST_DIR/MandroiPlayer-Standalone"
APP_BUNDLE="$WORK_DIR/${APP_NAME}.app"
STAGE_DIR="$DIST_DIR/standalone-dmg-stage"
DMG_PATH="$DIST_DIR/${APP_NAME}-Standalone.dmg"
MANIFEST_PATH="$DIST_DIR/standalone-build-manifest.json"
BUNDLE_ID="io.github.jeromychu23.mandroiplayer"
BUILD_CHANNEL="local-standalone-offline"

SDK_ROOT="${MANDROIPLAYER_SDK_ROOT:-${ANDROID_SDK_ROOT:-${ANDROID_HOME:-$HOME/Library/Android/sdk}}}"
SELECTED_API="${MANDROIPLAYER_STANDALONE_API:-}"

cd "$ROOT_DIR"

if [[ ! -d "$SDK_ROOT/platform-tools" || ! -x "$SDK_ROOT/platform-tools/adb" ]]; then
  echo "ERROR: Local SDK platform-tools/adb missing under $SDK_ROOT" >&2
  exit 1
fi
if [[ ! -d "$SDK_ROOT/emulator" || ! -x "$SDK_ROOT/emulator/emulator" ]]; then
  echo "ERROR: Local SDK emulator/emulator missing under $SDK_ROOT" >&2
  exit 1
fi

# Auto-select highest available ARM64 Google Play system image unless overridden
if [[ -z "$SELECTED_API" ]]; then
  SELECTED_API="$(python3 - "$SDK_ROOT" <<'PY'
import pathlib, re, sys
root = pathlib.Path(sys.argv[1]) / "system-images"
cands = []
if root.is_dir():
    for d in root.iterdir():
        img = d / "google_apis_playstore" / "arm64-v8a"
        if (img / "system.img").is_file() and (img / "kernel-ranchu").is_file() and (img / "ramdisk.img").is_file():
            m = re.match(r"^android-(\d+)(?:\.(\d+))?$", d.name)
            key = (int(m.group(1)), int(m.group(2) or 0)) if m else (0, 0)
            cands.append((key, d.name))
cands.sort(reverse=True)
if cands:
    print(cands[0][1])
PY
)"
fi
SYSIMG_SRC="$SDK_ROOT/system-images/$SELECTED_API/google_apis_playstore/arm64-v8a"
if [[ -z "$SELECTED_API" || ! -f "$SYSIMG_SRC/system.img" || ! -f "$SYSIMG_SRC/kernel-ranchu" || ! -f "$SYSIMG_SRC/ramdisk.img" ]]; then
  echo "ERROR: Valid ARM64 Google Play system image not found at $SYSIMG_SRC" >&2
  exit 1
fi

APP_VERSION="$(python3 -c 'import re, pathlib; m = re.search(r"^version\s*=\s*\"([^\"]+)\"", pathlib.Path("Cargo.toml").read_text(), re.M); print(m.group(1))')"
GIT_SHA="$(git rev-parse HEAD 2>/dev/null || echo unknown)"
GIT_SHORT="$(git rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
if [ -n "$(git status --porcelain 2>/dev/null || true)" ]; then
  GIT_DIRTY="dirty"
else
  GIT_DIRTY="clean"
fi

echo "==> Verifying third-party open-source notices (offline)"
python3 "$ROOT_DIR/scripts/generate_third_party_notices.py" --check

echo "==> Building standalone release binary (${APP_NAME} v${APP_VERSION}, commit=${GIT_SHORT}, state=${GIT_DIRTY}, channel=${BUILD_CHANNEL})"
MANDROIPLAYER_BUILD_CHANNEL="$BUILD_CHANNEL" cargo build --release --locked --offline

BIN_SRC="$ROOT_DIR/target/release/orbit"
if [ ! -x "$BIN_SRC" ]; then
  echo "ERROR: Expected release binary not found at $BIN_SRC" >&2
  exit 1
fi

# Optionally build our original MIT Android InputMethodService APK if a local JDK is present
IME_APK="$DIST_DIR/mandroi-ime.apk"
if [[ -x "$ROOT_DIR/scripts/build_ime_apk.sh" ]]; then
  if "$ROOT_DIR/scripts/build_ime_apk.sh" "$IME_APK" >/dev/null 2>&1; then
    echo "==> Built original MIT MandroiPlayer IME APK: $IME_APK"
  else
    echo "==> Skipping optional IME APK build (JDK or Android build-tools unavailable)"
    rm -f "$IME_APK"
  fi
fi

echo "==> Assembling standalone offline ${APP_BUNDLE} (system image: ${SELECTED_API})"
rm -rf "$WORK_DIR" "$STAGE_DIR" "$DMG_PATH" "$MANIFEST_PATH"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources/runtime"

cp "$BIN_SRC" "$APP_BUNDLE/Contents/MacOS/${APP_NAME}"
chmod 755 "$APP_BUNDLE/Contents/MacOS/${APP_NAME}"

cp "$ROOT_DIR/LICENSE" "$APP_BUNDLE/Contents/Resources/LICENSE"
cp -R "$ROOT_DIR/third_party" "$APP_BUNDLE/Contents/Resources/third_party"
if [[ -f "$IME_APK" ]]; then
  cp "$IME_APK" "$APP_BUNDLE/Contents/Resources/mandroi-ime.apk"
fi

# Generate programmatic AppIcon.icns
ICONSET_DIR="$DIST_DIR/StandaloneAppIcon.iconset"
BASE_PNG="$DIST_DIR/standalone_icon_1024.png"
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
            r, g, b, a = 111, 234, 199, 255
        elif 140 <= dist <= 152:
            r, g, b, a = 78, 170, 185, 255
        elif dist < 240:
            r, g, b, a = 24, 34, 52, 255
        else:
            r, g, b, a = 17, 23, 34, 255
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

# Copy CLEAN runtime components (preserving intact emulator/_CodeSignature & hypervisor entitlements!)
RUNTIME_DIR="$APP_BUNDLE/Contents/Resources/runtime"
echo "==> Copying clean platform-tools, intact emulator, and ${SELECTED_API} ARM64 Play image"
ditto --noqtn "$SDK_ROOT/platform-tools" "$RUNTIME_DIR/platform-tools"
ditto --noqtn "$SDK_ROOT/emulator" "$RUNTIME_DIR/emulator"
mkdir -p "$RUNTIME_DIR/system-images/$SELECTED_API/google_apis_playstore"
ditto --noqtn "$SYSIMG_SRC" "$RUNTIME_DIR/system-images/$SELECTED_API/google_apis_playstore/arm64-v8a"
printf "mode=bundled-standalone\napi=%s\n" "$SELECTED_API" > "$RUNTIME_DIR/.standalone-runtime"

# Strip any macOS AppleDouble/DS_Store noise ONLY outside emulator/_CodeSignature-sealed paths
find "$RUNTIME_DIR/platform-tools" "$RUNTIME_DIR/system-images" -name '.DS_Store' -delete 2>/dev/null || true

# Strict pre-sign hygiene audit: ZERO symlinks & ZERO private files inside bundled runtime!
echo "==> Auditing bundled runtime for zero symlinks and zero private files"
python3 - "$RUNTIME_DIR" <<'PY'
import pathlib, sys
rt = pathlib.Path(sys.argv[1])
forbidden_names = {
    "adbkey",
    "adbkey.pub",
    "userdata-qemu.img",
    "userdata-qemu.img.qcow2",
    "emulator-user.ini",
    "analytics.settings",
    "hardware-qemu.ini",
}
errs = []
for p in rt.rglob("*"):
    if p.is_symlink():
        errs.append(f"symlink found in bundled runtime: {p.relative_to(rt)}")
    if p.name in forbidden_names or p.name.endswith(".avd") or p.name.endswith(".lock"):
        errs.append(f"forbidden private/runtime state file found: {p.relative_to(rt)}")
if errs:
    for e in errs:
        print(f"ERROR: {e}", file=sys.stderr)
    raise SystemExit(1)
print("Clean runtime hygiene audit passed (0 symlinks, 0 private files).")
PY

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
  <key>MandroiPlayerRuntimeMode</key>
  <string>bundled-standalone</string>
</dict>
</plist>
EOF

# CRITICAL: Ad-hoc sign ONLY the outer bundle WITHOUT `--deep`, so Google's signed
# emulator/qemu-system-aarch64 retains its `com.apple.security.hypervisor` entitlement!
echo "==> Ad-hoc signing outer ${APP_BUNDLE} (preserving bundled emulator hypervisor entitlements)"
codesign --force --sign - "$APP_BUNDLE"
codesign --verify --deep --strict "$APP_BUNDLE"

QEMU_BIN="$RUNTIME_DIR/emulator/qemu/darwin-aarch64/qemu-system-aarch64"
if [[ ! -x "$QEMU_BIN" ]]; then
  echo "ERROR: Expected bundled qemu-system-aarch64 missing at $QEMU_BIN" >&2
  exit 1
fi
if ! codesign -d --entitlements - "$QEMU_BIN" 2>&1 | grep -q "com.apple.security.hypervisor"; then
  echo "ERROR: Bundled qemu-system-aarch64 lost com.apple.security.hypervisor entitlement!" >&2
  exit 1
fi
echo "==> Verified com.apple.security.hypervisor entitlement intact on bundled qemu-system-aarch64"

echo "==> Packaging single offline DMG (${DMG_PATH})"
mkdir -p "$STAGE_DIR"
ditto --noqtn "$APP_BUNDLE" "$STAGE_DIR/${APP_NAME}.app"
ln -s /Applications "$STAGE_DIR/Applications"

hdiutil create \
  -volname "${APP_NAME} Standalone" \
  -srcfolder "$STAGE_DIR" \
  -ov \
  -format UDZO \
  "$DMG_PATH" >/dev/null

rm -rf "$STAGE_DIR"

DMG_SIZE_BYTES="$(stat -f%z "$DMG_PATH")"
DMG_SHA256="$(shasum -a 256 "$DMG_PATH" | awk '{print $1}')"
BIN_SHA256="$(shasum -a 256 "$APP_BUNDLE/Contents/MacOS/${APP_NAME}" | awk '{print $1}')"

python3 - "$MANIFEST_PATH" "$APP_VERSION" "$GIT_SHA" "$GIT_DIRTY" "$BUILD_CHANNEL" "$DMG_SIZE_BYTES" "$DMG_SHA256" "$BIN_SHA256" "$APP_BUNDLE/Contents/Resources/third_party" "$ROOT_DIR/scripts/signing_notarization_spec.json" "$SELECTED_API" "$APP_BUNDLE/Contents/Resources/mandroi-ime.apk" <<'PY'
import hashlib, json, sys, pathlib

(
    manifest_path,
    app_version,
    git_sha,
    git_dirty,
    build_channel,
    dmg_size_bytes,
    dmg_sha256,
    bin_sha256,
    tp_dir_arg,
    sig_spec_path_arg,
    selected_api,
    ime_apk_arg,
) = sys.argv[1:]

sig_specs = json.loads(pathlib.Path(sig_spec_path_arg).read_text(encoding="utf-8"))
sig_spec = sig_specs[build_channel]

tp_dir = pathlib.Path(tp_dir_arg)
runtime = tp_dir.parent / "runtime"
runtime_hashes = {}
for path in runtime.rglob("*"):
    if path.is_file():
        digest = hashlib.sha256()
        with path.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
        runtime_hashes[path.relative_to(runtime).as_posix()] = digest.hexdigest()
tp_inv = json.loads((tp_dir / "inventory.json").read_text(encoding="utf-8"))
bundled_tp_files = {}
for f in sorted(tp_dir.rglob("*")):
    if f.is_file():
        rel = f.relative_to(tp_dir).as_posix()
        bundled_tp_files[rel] = hashlib.sha256(f.read_bytes()).hexdigest()

tc_meta = tp_inv["rust_toolchain"]
tc_notice_files = [tc_meta["copyright_library_file"]["bundled_path"]] + [
    sl["bundled_path"] for sl in tc_meta["sysroot_license_files"]
]

ime_apk_path = pathlib.Path(ime_apk_arg)
has_ime_apk = ime_apk_path.is_file()

manifest = {
    "app_name": "MandroiPlayer",
    "app_version": app_version,
    "own_source_license": "MIT (applies only to MandroiPlayer original source code; bundled Android SDK/Emulator, system images, and Google Play/GMS remain under their respective original licenses and are strictly for local single-machine self-use only)",
    "source_commit": git_sha,
    "git_dirty": git_dirty,
    "build_channel": build_channel,
    "artifacts": {
        "app_bundle": "dist/MandroiPlayer-Standalone/MandroiPlayer.app",
        "dmg_file": "dist/MandroiPlayer-Standalone.dmg",
        "dmg_size_bytes": int(dmg_size_bytes),
        "dmg_sha256": dmg_sha256,
        "executable_sha256": bin_sha256,
        "bundled_own_license": True,
        "bundled_third_party_notices": True,
        "bundled_ime_apk": has_ime_apk,
    },
    "standalone_runtime": {
        "runtime_mode": "bundled-standalone",
        "no_external_fallback": True,
        "bundled_play_api_dir": selected_api,
        "files_sha256": runtime_hashes,
        "bundled_components": [
            "Contents/Resources/runtime/platform-tools",
            "Contents/Resources/runtime/emulator",
            f"Contents/Resources/runtime/system-images/{selected_api}/google_apis_playstore/arm64-v8a",
        ],
        "hypervisor_entitlement_verified": True,
        "zero_external_symlinks": True,
        "zero_private_files": True,
        "distribution_warning": "LOCAL SINGLE-MACHINE SELF-USE ONLY. NEVER upload to GitHub or redistribute.",
    },
    "third_party": {
        "bundle_dir": "Contents/Resources/third_party",
        "inventory_path": "Contents/Resources/third_party/inventory.json",
        "inventory_sha256": bundled_tp_files["inventory.json"],
        "notices_path": "Contents/Resources/third_party/THIRD_PARTY_NOTICES.md",
        "notices_sha256": bundled_tp_files["THIRD_PARTY_NOTICES.md"],
        "cargo_lock_normal_deps_sha256": tp_inv["cargo_lock_normal_deps_sha256"],
        "normal_dependencies_count": tp_inv["summary"]["normal_dependencies_count"],
        "embedded_assets_count": tp_inv["summary"]["embedded_assets_count"],
        "rust_toolchain_rlibs_count": tp_inv["summary"]["rust_toolchain_rlibs_count"],
        "license_text_gaps_count": tp_inv["summary"]["license_text_gaps_count"],
        "toolchain_notice_files": tc_notice_files,
        "bundled_files_count": len(bundled_tp_files),
        "bundled_files": bundled_tp_files,
        "scope_note": "Covers MandroiPlayer launcher open-source dependencies, embedded assets, and Rust toolchain notices only; bundled local Android SDK/Emulator/system image/GMS remain under Google's original terms for local single-machine self-use only.",
    },
    "signing_and_notarization": {
        "app_signature_status": sig_spec["app_signature_status"],
        "app_signature_detail": sig_spec["app_signature_detail"],
        "dmg_signature_status": sig_spec["dmg_signature_status"],
        "dmg_signature_detail": sig_spec["dmg_signature_detail"],
        "notarization_status": sig_spec["notarization_status"],
        "notarization_detail": sig_spec["notarization_detail"],
    },
    "local_dev_vs_public_release_difference": {
        "local_dev_prototype": sig_spec["local_dev_prototype"],
        "public_github_release_blockers": [
            "Bundled Android SDK, ARM64 system image, and Google Play / GMS cannot be redistributed publicly (local single-machine self-use only).",
            "Apple Developer ID signing and Apple notarization are not performed on local builds.",
            "Upstream Rust crate license-text gaps remain unresolved at locked commits.",
        ],
    },
}

out = pathlib.Path(manifest_path)
out.write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
PY

echo ""
echo "Built standalone offline DMG (LOCAL SINGLE-MACHINE SELF-USE ONLY):"
echo "  App:       ${APP_BUNDLE}"
echo "  DMG:       ${DMG_PATH}"
echo "  Size:      ${DMG_SIZE_BYTES} bytes"
echo "  SHA-256:   ${DMG_SHA256}"
echo "  Manifest:  ${MANIFEST_PATH}"
echo "  Version:   ${APP_VERSION} (${GIT_SHORT}, ${GIT_DIRTY}, ${BUILD_CHANNEL})"
