#!/usr/bin/env bash
# Reproducibly compiles MandroiPlayer's minimal original MIT Android InputMethodService APK
# (`android-ime/`) into `dist/mandroi-ime.apk` using local Android SDK build-tools + javac.
# Zero third-party dependencies; output APK is gitignored (local/bundle build artifact only).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SDK_ROOT="${ANDROID_SDK_ROOT:-${ANDROID_HOME:-$HOME/Library/Android/sdk}}"
OUT_APK="${1:-$ROOT/dist/mandroi-ime.apk}"

BUILD_TOOLS_DIR="$(ls -1d "$SDK_ROOT/build-tools"/* 2>/dev/null | sort -V | tail -n 1 || true)"
ANDROID_JAR="$(ls -1 "$SDK_ROOT/platforms"/android-*/android.jar 2>/dev/null | sort -V | tail -n 1 || true)"

if [[ -z "$BUILD_TOOLS_DIR" || ! -x "$BUILD_TOOLS_DIR/aapt2" || ! -x "$BUILD_TOOLS_DIR/d8" || ! -x "$BUILD_TOOLS_DIR/apksigner" ]]; then
  echo "ERROR: Android SDK build-tools (aapt2, d8, apksigner) not found under $SDK_ROOT/build-tools" >&2
  exit 1
fi
if [[ -z "$ANDROID_JAR" || ! -f "$ANDROID_JAR" ]]; then
  echo "ERROR: android.jar not found under $SDK_ROOT/platforms" >&2
  exit 1
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

# Locate a real JDK (macOS /usr/bin/javac is a stub when JAVA_HOME is unset)
find_jdk_home() {
  if [[ -n "${JAVA_HOME:-}" && -x "${JAVA_HOME}/bin/javac" ]]; then
    echo "$JAVA_HOME"
    return 0
  fi
  local candidate
  for candidate in \
    /Library/Java/JavaVirtualMachines/*/Contents/Home \
    "/Applications/Android Studio.app/Contents/jbr/Contents/Home" \
    /opt/homebrew/opt/openjdk*/libexec/openjdk.jdk/Contents/Home \
    "$HOME/Library/Application Support"/*/engines/jdk/*/Contents/Home; do
    if [[ -x "$candidate/bin/javac" && -x "$candidate/bin/keytool" ]]; then
      echo "$candidate"
      return 0
    fi
  done
  return 1
}

JDK_HOME="$(find_jdk_home || true)"
if [[ -z "$JDK_HOME" ]]; then
  echo "ERROR: No usable JDK (javac + keytool) found. Set JAVA_HOME to a JDK 11+ installation." >&2
  exit 1
fi
export JAVA_HOME="$JDK_HOME"
export PATH="$JDK_HOME/bin:$PATH"

mkdir -p "$TMP_DIR/res_flat" "$TMP_DIR/classes" "$TMP_DIR/dex" "$(dirname "$OUT_APK")"

"$BUILD_TOOLS_DIR/aapt2" compile \
  --dir "$ROOT/android-ime/res" \
  -o "$TMP_DIR/res.zip"

"$BUILD_TOOLS_DIR/aapt2" link \
  -I "$ANDROID_JAR" \
  --manifest "$ROOT/android-ime/AndroidManifest.xml" \
  --java "$TMP_DIR/gen" \
  -o "$TMP_DIR/base.apk" \
  "$TMP_DIR/res.zip"

javac --release 11 \
  -classpath "$ANDROID_JAR" \
  -d "$TMP_DIR/classes" \
  "$ROOT/android-ime/src/io/github/mandroiplayer/ime/MandroiImeService.java"

find "$TMP_DIR/classes" -name '*.class' -print0 | xargs -0 \
  "$BUILD_TOOLS_DIR/d8" --min-api 29 --lib "$ANDROID_JAR" --output "$TMP_DIR/dex"

cp "$TMP_DIR/base.apk" "$TMP_DIR/unaligned.apk"
(cd "$TMP_DIR/dex" && /usr/bin/zip -q -j "$TMP_DIR/unaligned.apk" classes.dex)

"$BUILD_TOOLS_DIR/zipalign" -f -p 4 "$TMP_DIR/unaligned.apk" "$TMP_DIR/aligned.apk"

# Generate ephemeral local signing key strictly inside temp dir (never committed to repo)
keytool -genkeypair -noprompt \
  -keystore "$TMP_DIR/local-ime.jks" \
  -storepass mandroi-local-ime \
  -keypass mandroi-local-ime \
  -alias mandroi-ime \
  -keyalg RSA -keysize 2048 -validity 3650 \
  -dname "CN=MandroiPlayer Local IME, O=MandroiPlayer" >/dev/null 2>&1

"$BUILD_TOOLS_DIR/apksigner" sign \
  --ks "$TMP_DIR/local-ime.jks" \
  --ks-pass pass:mandroi-local-ime \
  --key-pass pass:mandroi-local-ime \
  --ks-key-alias mandroi-ime \
  --out "$OUT_APK" \
  "$TMP_DIR/aligned.apk"

"$BUILD_TOOLS_DIR/apksigner" verify "$OUT_APK"
echo "Built original MIT MandroiPlayer IME APK: $OUT_APK ($(stat -f%z "$OUT_APK") bytes)"
