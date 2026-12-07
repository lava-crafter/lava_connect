#!/usr/bin/env bash
# Builds the ARM64 APK including the Rust core.
#
#   scripts/build-android.sh [debug|release]
#
# release needs the signing configuration described in README.md.
set -euo pipefail
PROFILE="${1:-debug}"
[[ "$PROFILE" == debug || "$PROFILE" == release ]] || { echo "usage: $0 [debug|release]" >&2; exit 2; }
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Android/Sdk}}"
export ANDROID_HOME="$SDK" ANDROID_SDK_ROOT="$SDK"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$SDK/ndk/30.0.16248370}"
cd "$ROOT"
command -v cargo >/dev/null || { echo 'cargo is required; install Rust and source "$HOME/.cargo/env"' >&2; exit 1; }
command -v cargo-ndk >/dev/null || { echo 'cargo-ndk is required (cargo install cargo-ndk)' >&2; exit 1; }
command -v jar >/dev/null || { echo 'JDK 17 is required (jar not found)' >&2; exit 1; }
cargo ndk --platform 26 -t arm64-v8a -o "$ROOT/android/app/src/main/jniLibs" build --locked --release -p lava-connect-android-jni
test -s "$ROOT/android/app/src/main/jniLibs/arm64-v8a/liblava_connect.so" || { echo 'Rust native library was not generated' >&2; exit 1; }
cd "$ROOT/android"
OUTPUT="$ROOT/android/app/build/outputs/apk/$PROFILE"
APK="$OUTPUT/app-$PROFILE.apk"
rm -f "$OUTPUT"/*.apk # a stale signed APK must not pass for a new unsigned build
./gradlew --no-daemon "assemble${PROFILE^}"
# Without signing configuration Gradle only produces app-release-unsigned.apk.
test -s "$APK" || { echo "Missing $APK; for release, configure ~/.android/release-signing.properties (see README.md)" >&2; exit 1; }
"$SDK/build-tools/37.0.0/apksigner" verify "$APK"
CONTENTS="$(jar tf "$APK")"
grep -Fxq 'lib/arm64-v8a/liblava_connect.so' <<< "$CONTENTS" || { echo 'APK is missing liblava_connect.so' >&2; exit 1; }
printf '\nAPK (ARM64, includes Rust core): %s\n' "$APK"
