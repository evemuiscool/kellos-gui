#!/bin/sh
# Firefox as a Wayland client of wlbridge, with a throwaway profile (target/wl/profile).
# Run it under wlbridge, which sets WAYLAND_DISPLAY:
#
#   wlbridge --exec tools/wl-firefox.sh [URL]
#
# or from the compositor's scripts: spawn target/debug/wlbridge --exec tools/wl-firefox.sh
root=$(cd "$(dirname "$0")/.." && pwd)
dir=${WL_FIREFOX_DIR:-$root/target/wl}
mkdir -p "$dir/profile" "$dir/home"
ff=$(command -v firefox-esr || command -v firefox) || { echo "wl-firefox: no firefox" >&2; exit 1; }
export HOME="$dir/home" MOZ_ENABLE_WAYLAND=1
exec "$ff" --no-remote --profile "$dir/profile" "${1:-about:blank}"
