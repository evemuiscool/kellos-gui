# Machine-specific settings, sourced by the tools: . tools/lib/config.sh "$ROOT"
#
# Reads kellos-gui.env (git-ignored; see kellos-gui.env.example) from the tree's root,
# or the main checkout's in a git worktree. The environment wins over the file.
#
#   KELLOS_DIR   the Kellos checkout (https://github.com/evemuiscool/kellos). Default:
#                ../kellos beside this tree, else ../rust-os.
kellos_gui_config() {
  local root="$1" f main saved d
  f="$root/kellos-gui.env"
  if [ ! -f "$f" ]; then
    main="$(git -c safe.directory="*" -C "$root" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)"
    [ -n "$main" ] && f="$(dirname "$main")/kellos-gui.env"
  fi
  if [ -f "$f" ]; then
    saved="$(declare -p KELLOS_DIR 2>/dev/null || true)"
    . "$f"
    eval "$saved"
  fi
  if [ -z "${KELLOS_DIR:-}" ]; then
    for d in "$root/../kellos" "$root/../rust-os"; do
      [ -x "$d/tools/mkusb.sh" ] && { KELLOS_DIR="$(cd "$d" && pwd)"; break; }
    done
  fi
  : "${KELLOS_DIR:=$(cd "$root/.." && pwd)/kellos}"
  export KELLOS_DIR
}
kellos_gui_config "$1"
