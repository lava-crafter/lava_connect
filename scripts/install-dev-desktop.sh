#!/usr/bin/env bash
# Installs a desktop file that points at the locally built lava-connect, so KWin grants it the
# restricted interfaces the second screen needs (virtual output + input injection). KWin matches
# the desktop file by the canonical path of its Exec binary.
#
#   scripts/install-dev-desktop.sh [debug|release]
#
# Restart lava-connect afterwards. Remove with:
#   rm ~/.local/share/applications/lava-connect-dev.desktop
set -euo pipefail
cd "$(dirname "$0")/.."
profile="${1:-debug}"
[[ "$profile" == debug || "$profile" == release ]] || { echo "usage: $0 [debug|release]" >&2; exit 2; }
binary="$(pwd)/target/$profile/lava-connect"
[[ -x "$binary" ]] || { echo "build first: cargo build$([[ $profile == release ]] && echo ' --release') -p lava-connect" >&2; exit 1; }
binary="$(readlink -f "$binary")"
dir="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
mkdir -p "$dir"
cat > "$dir/lava-connect-dev.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Lava Connect (development)
Exec=$binary
Icon=lava-connect
Terminal=false
Categories=Network;Utility;
X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,org_kde_kwin_fake_input
DESKTOP
command -v kbuildsycoca6 >/dev/null && kbuildsycoca6 >/dev/null 2>&1 || true
echo "Installed $dir/lava-connect-dev.desktop -> $binary"
