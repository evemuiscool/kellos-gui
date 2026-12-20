#!/usr/bin/env bash
# Boot kellos in QEMU (no window), with the GUI on its disk, start the compositor and
# the demo from its shell by typing over the QEMU monitor, move and click the PS/2
# mouse, and save screenshots.
#
#   tools/qemu-kellos.sh [KELLOS_DIR]     (default: KELLOS_DIR, tools/lib/config.sh)
#   GUI_APP=term tools/qemu-kellos.sh       the terminal instead: commands in bash, a
#                                           resize by the window's corner
#   GUI_APP=boot tools/qemu-kellos.sh       boot straight into the GUI (gui-autostart.sh),
#                                           Ctrl+Alt+T, then back to the console
#   GUI_APP=shell tools/qemu-kellos.sh      boot into the GUI, start Demo from the app
#                                           library, minimise and restore it from the dock
#
# Output: target/qemu/shot*.png and target/qemu/serial.log. The binaries go to /disk/gui
# on a copy of kellos's disk.img (target/qemu/disk.img); kellos's own is not touched.
set -euo pipefail
cd "$(dirname "$0")/.."
gui=$PWD
. tools/lib/config.sh "$PWD"
os=$(cd "${1:-$KELLOS_DIR}" && pwd)
out=$gui/target/qemu
mkdir -p "$out"
rm -f "$out"/shot*.p?m "$out"/shot*.png

(cd "$os" && cargo build -q 2>/dev/null)
# The disk: a copy of kellos's, with the GUI on it.
cp "$os/disk.img" "$out/disk.img"
if [ "${GUI_APP:-demo}" = taskbar ]; then GUI_APP=shell; fi
if [ "${GUI_APP:-demo}" = boot ] || [ "${GUI_APP:-demo}" = shell ]; then tools/install-kellos.sh "$out/disk.img" >/dev/null
else tools/install-kellos.sh --no-autostart "$out/disk.img" >/dev/null; fi

mon=$out/mon.sock
rm -f "$mon" "$out/q.pid"
KELLOS_DISK="$out/disk.img" KELLOS_DISPLAY=none KELLOS_SERIAL="file:$out/serial.log" \
KELLOS_QEMU_EXTRA="-monitor unix:$mon,server,nowait -daemonize -pidfile $out/q.pid" \
    "$os/tools/runner.sh" "$os/target/x86_64-kellos/debug/kellos"
trap 'kill "$(cat "$out/q.pid")" 2>/dev/null || true' EXIT

m() { echo "$1" | socat - "unix-connect:$mon" >/dev/null; }
# Type a line on the console: one sendkey per character.
typeline() {
    local s=$1 i c k
    for ((i = 0; i < ${#s}; i++)); do
        c=${s:i:1}
        case $c in
            [a-z0-9]) k=$c ;;
            [A-Z]) k="shift-${c,,}" ;;
            ' ') k=spc ;; '/') k=slash ;; '-') k=minus ;; '.') k=dot ;; '_') k=shift-minus ;;
            '&') k=shift-7 ;; '>') k=shift-dot ;; '=') k=equal ;; '|') k=shift-backslash ;;
            ';') k=semicolon ;; ':') k=shift-semicolon ;; '$') k=shift-4 ;; "'") k=apostrophe ;;
            '"') k=shift-apostrophe ;; '*') k=shift-8 ;; \\) k=backslash ;; '[') k=bracket_left ;;
            ']') k=bracket_right ;; ',') k=comma ;; '(') k=shift-9 ;; ')') k=shift-0 ;;
            *) echo "typeline: no key for '$c'" >&2; exit 1 ;;
        esac
        m "sendkey $k"
    done
    m "sendkey ret"
}
shot() { m "screendump $out/$1.ppm"; sleep 0.5; convert "$out/$1.ppm" "$out/$1.png"; echo "saved $out/$1.png"; }

sleep "${BOOT_WAIT:-10}"
shot shot0-console
if [ "${GUI_APP:-demo}" = boot ]; then
    # No typing at the console: the login shell's profile starts the GUI at once.
    sleep 6
    typeline 'echo booted into $(tty); stty size'
    sleep 2
    shot shot1-autostart
    m "sendkey ctrl-alt-t"; sleep 3
    typeline "echo second terminal"
    sleep 2
    shot shot2-ctrl-alt-t
    m "sendkey ctrl-alt-backspace"; sleep 2
    typeline "cat /tmp/gui.log"
    sleep 2
    shot shot3-console
    exit 0
fi
if [ "${GUI_APP:-demo}" = shell ]; then
    # Booted into the GUI (one terminal), 1280x800. The PS/2 mouse from the middle
    # (640,400) to Applications in the top bar (52,16), click: the app library.
    sleep 6
    for _ in 1 2 3 4 5 6; do m "mouse_move -98 -64"; sleep 0.1; done
    sleep 0.5
    m "mouse_button 1"; sleep 0.2; m "mouse_button 0"; sleep 1
    # Its first entry, Demo (centre 232,200), hovered.
    m "mouse_move 90 92"; sleep 0.1; m "mouse_move 90 92"; sleep 1
    shot shot1-library
    m "mouse_button 1"; sleep 0.2; m "mouse_button 0"; sleep 4
    shot shot2-demo
    # Demo's own item, last in the dock after the library and the pinned Terminal,
    # Files, Text Editor and Firefox (centre 787,762): it has focus, so minimised.
    for _ in 1 2 3 4 5; do m "mouse_move 111 112"; sleep 0.1; done
    m "mouse_move 0 2"; sleep 0.5
    m "mouse_button 1"; sleep 0.2; m "mouse_button 0"; sleep 1.5
    shot shot3-minimised
    # Again: back.
    m "mouse_button 1"; sleep 0.2; m "mouse_button 0"; sleep 1.5
    shot shot4-restored
    m "sendkey ctrl-alt-backspace"; sleep 2
    typeline "cat /tmp/gui.log"; sleep 2
    shot shot5-console
    exit 0
fi
if [ "${GUI_APP:-demo}" = term ]; then
    typeline "/disk/gui/compositor --exec /disk/gui/term 2>/tmp/gui.log"
    sleep 6
    typeline 'echo $TERM; tty; stty size; ls /disk/gui'
    sleep 1
    typeline "printf '\\033[1;32mgreen \\033[0;7minverse\\033[0m \\033[38;5;208morange\\033[0m\\n'"
    sleep 2
    shot shot1-term
    # The window's bottom right corner (content 648x408 at 48,72) from the middle
    # (640,400), then 200 right and 96 down.
    m "mouse_move 59 83"; sleep 0.3
    m "mouse_button 1"; sleep 0.2
    for _ in 1 2 3 4; do m "mouse_move 50 24"; sleep 0.2; done
    m "mouse_button 0"; sleep 1.5
    typeline "clear; stty size; sleep 1 & jobs; seq 3 | cat"
    sleep 3
    shot shot2-resized
    # ^C in a program reading the terminal: back to the prompt.
    typeline "cat"
    sleep 1
    m "sendkey ctrl-c"; sleep 1
    typeline "echo after ctrl-c"
    sleep 2
    shot shot3-ctrlc
    m "sendkey ctrl-alt-backspace"
    sleep 2
    typeline "cat /tmp/gui.log"
    sleep 2
    shot shot4-after
    exit 0
fi
typeline "/disk/gui/compositor --exec /disk/gui/demo 2>/tmp/gui.log"
sleep 6
shot shot1-desktop
# The PS/2 mouse: from the middle (640,400) to the demo's Green button (~200,141), click.
for _ in 1 2 3 4 5; do m "mouse_move -88 -52"; sleep 0.1; done
sleep 0.5
m "mouse_button 1"; sleep 0.2; m "mouse_button 0"
sleep 1
typeline "typed on kellos"
sleep 1
shot shot2-clicked
# Ctrl+Alt+Backspace: the compositor quits, the console comes back.
m "sendkey ctrl-alt-backspace"
sleep 2
typeline "cat /tmp/gui.log"
sleep 2
shot shot3-after
