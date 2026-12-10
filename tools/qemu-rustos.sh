#!/usr/bin/env bash
# Boot rust-os in QEMU (no window), with the GUI on its disk, start the compositor and
# the demo from its shell by typing over the QEMU monitor, move and click the PS/2
# mouse, and save screenshots.
#
#   tools/qemu-rustos.sh [RUST_OS_DIR]     (default ../rust-os)
#
# Output: target/qemu/shot*.png and target/qemu/serial.log. The binaries go to /disk/gui
# on a copy of rust-os's disk.img (target/qemu/disk.img); rust-os's own is not touched.
set -euo pipefail
cd "$(dirname "$0")/.."
gui=$PWD
os=$(cd "${1:-../rust-os}" && pwd)
out=$gui/target/qemu
mkdir -p "$out"
rm -f "$out"/shot*.p?m "$out"/shot*.png

tools/build-rustos.sh >/dev/null
(cd "$os" && cargo build -q 2>/dev/null)

# The disk: a copy, with /gui/{compositor,demo}.
cp "$os/disk.img" "$out/disk.img"
debugfs=$(command -v debugfs || echo /sbin/debugfs)
"$debugfs" -R "stat /gui" "$out/disk.img" 2>/dev/null | grep -q "^Inode:" || "$debugfs" -w -R "mkdir /gui" "$out/disk.img" >/dev/null 2>&1
for p in compositor demo; do
    "$debugfs" -w -R "rm /gui/$p" "$out/disk.img" >/dev/null 2>&1 || true
    "$debugfs" -w -f - "$out/disk.img" >/dev/null 2>&1 <<EOF
write $gui/target/rustos/bin/$p /gui/$p
sif /gui/$p mode 0100755
EOF
done

mon=$out/mon.sock
rm -f "$mon" "$out/q.pid"
RUSTOS_DISK="$out/disk.img" RUSTOS_DISPLAY=none RUSTOS_SERIAL="file:$out/serial.log" \
RUSTOS_QEMU_EXTRA="-monitor unix:$mon,server,nowait -daemonize -pidfile $out/q.pid" \
    "$os/tools/runner.sh" "$os/target/x86_64-rust_os/debug/rust-os"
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
            '&') k=shift-7 ;; '>') k=shift-dot ;; '=') k=equal ;;
            *) echo "typeline: no key for '$c'" >&2; exit 1 ;;
        esac
        m "sendkey $k"
    done
    m "sendkey ret"
}
shot() { m "screendump $out/$1.ppm"; sleep 0.5; convert "$out/$1.ppm" "$out/$1.png"; echo "saved $out/$1.png"; }

sleep "${BOOT_WAIT:-10}"
shot shot0-console
typeline "/disk/gui/compositor --exec /disk/gui/demo 2>/tmp/gui.log"
sleep 6
shot shot1-desktop
# The PS/2 mouse: from the middle (640,400) to the demo's Green button (~200,141), click.
for _ in 1 2 3 4 5; do m "mouse_move -88 -52"; sleep 0.1; done
sleep 0.5
m "mouse_button 1"; sleep 0.2; m "mouse_button 0"
sleep 1
typeline "typed on rust-os"
sleep 1
shot shot2-clicked
# Ctrl+Alt+Backspace: the compositor quits, the console comes back.
m "sendkey ctrl-alt-backspace"
sleep 2
typeline "cat /tmp/gui.log"
sleep 2
shot shot3-after
