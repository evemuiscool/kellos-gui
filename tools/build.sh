#!/usr/bin/env bash
# Build kellos-gui for Kellos, and optionally a Kellos boot image with it.
#
#   tools/build.sh                  the GUI's programs for Kellos: target/kellos/bin/
#                                   (compositor, demo, term, edit, files, wlbridge)
#   tools/build.sh --image [ARGS]   then a Kellos boot image with this GUI in it: runs
#                                   Kellos's tools/build.sh with KELLOS_GUI = this tree
#                                   (ARGS go to it: --release, --nvidia, --update-disk DEV,
#                                   --flash DEV, ...; see its --help)
#   tools/build.sh --disk IMG       then install the GUI onto a Kellos disk image
#                                   (tools/install-kellos.sh IMG)
#   tools/build.sh --check          only check the host has what the build needs
#
# Kellos's checkout: KELLOS_DIR (kellos-gui.env, see kellos-gui.env.example; default
# ../kellos, else ../rust-os). --image clones it there if it is missing.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
. tools/lib/config.sh "$ROOT"
KELLOS_REPO="${KELLOS_REPO:-https://github.com/evemuiscool/kellos.git}"

mode=bin disk="" check_only=false image_args=()
case "${1:-}" in
  --image) mode=image; shift; image_args=("$@") ;;
  --disk) mode=disk; disk="${2:?--disk IMG}" ;;
  --check) check_only=true ;;
  -h|--help) sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
  "") ;;
  *) echo "build: unknown option $1 (--help)" >&2; exit 2 ;;
esac

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
die() { echo "build: $*" >&2; exit 1; }

step "checking the host"
missing=()
for c in cargo rustup gcc git; do command -v "$c" >/dev/null || missing+=("$c"); done
[ -f /usr/lib/x86_64-linux-gnu/libc.a ] || missing+=("libc6-dev (static glibc)")
[ ${#missing[@]} -eq 0 ] || die "missing: ${missing[*]} (Rust: https://rustup.rs; the rest: sudo apt install gcc git libc6-dev)"
rustup target list --installed 2>/dev/null | grep -qx x86_64-unknown-linux-gnu || rustup target add x86_64-unknown-linux-gnu
echo "ok: kellos-gui $(git describe --always --dirty 2>/dev/null) ($(git rev-parse --abbrev-ref HEAD 2>/dev/null))"
echo "    Kellos: $KELLOS_DIR$([ -d "$KELLOS_DIR" ] || echo ' (not there)')"
$check_only && exit 0

step "the GUI's programs (tools/build-kellos.sh)"
tools/build-kellos.sh | tail -n +2 | awk '{ print $NF, "(" $5 " bytes)" }'

case $mode in
  image)
    if [ ! -d "$KELLOS_DIR" ]; then
      step "cloning Kellos into $KELLOS_DIR"
      git clone "$KELLOS_REPO" "$KELLOS_DIR" || die "can't clone $KELLOS_REPO (set KELLOS_DIR in kellos-gui.env to your checkout)"
    fi
    [ -x "$KELLOS_DIR/tools/build.sh" ] || die "$KELLOS_DIR has no tools/build.sh: update it (git pull) or set KELLOS_DIR"
    step "Kellos boot image with this GUI ($KELLOS_DIR/tools/build.sh)"
    KELLOS_GUI="$ROOT" exec "$KELLOS_DIR/tools/build.sh" ${image_args[@]+"${image_args[@]}"}
    ;;
  disk)
    step "installing onto $disk"
    tools/install-kellos.sh "$disk"
    ;;
  bin)
    echo
    echo "Next: tools/build.sh --image   (a Kellos boot image with it), or"
    echo "      tools/build.sh --disk IMG (onto a Kellos disk image)"
    ;;
esac
