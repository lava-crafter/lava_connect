#!/usr/bin/env bash
# Builds the signed Android release APK and the Linux executable with its launcher into dist/.
#
#   scripts/build-release.sh [all|android|linux]
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
DIST="$ROOT/dist"
TARGET="${1:-all}"
[[ "$TARGET" == all || "$TARGET" == android || "$TARGET" == linux ]] || { echo "usage: $0 [all|android|linux]" >&2; exit 2; }
BUILT=()

if [[ "$TARGET" != linux ]]; then
    bash "$ROOT/scripts/build-android.sh" release
    output="$ROOT/android/app/build/outputs/apk/release"
    version="$(sed -n 's/.*"versionName": *"\([^"]*\)".*/\1/p' "$output/output-metadata.json")"
    [[ -n "$version" ]] || { echo 'Could not read the APK version' >&2; exit 1; }
    apk="$DIST/lava-connect-$version-android-arm64-v8a.apk"
    install -Dm644 "$output/app-release.apk" "$apk"
    BUILT+=("$apk")
fi

if [[ "$TARGET" != android ]]; then
    bash "$ROOT/scripts/build-linux.sh"
    dir="$DIST/linux-$(uname -m)"
    install -Dm755 "$ROOT/target/release/lava-connect" "$dir/lava-connect"
    install -Dm644 "$ROOT/linux/packaging/desktop/lava-connect.png" "$dir/lava-connect.png"
    # KWin matches Exec against the binary's canonical path, so the launcher is tied to this dir.
    sed -e "s|^Exec=.*|Exec=$dir/lava-connect|" -e "s|^Icon=.*|Icon=$dir/lava-connect.png|" \
        "$ROOT/linux/packaging/desktop/lava-connect.desktop" > "$dir/lava-connect.desktop"
    chmod 755 "$dir/lava-connect.desktop"
    BUILT+=("$dir/lava-connect" "$dir/lava-connect.desktop")
fi

printf '\nRelease files:\n'
printf '  %s\n' "${BUILT[@]}"
