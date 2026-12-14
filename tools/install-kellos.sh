#!/usr/bin/env bash
# Put the GUI on a kellos disk image: /gui/compositor, /gui/demo, /gui/term, /gui/edit, /gui/files, /gui/wlbridge (on kellos:
# /disk/gui/...). Builds them first (tools/build-kellos.sh). The compositor is
# dynamically linked, so the image also needs glibc: if it has none, kellos's
# tools/install-glibc.sh puts it there. For the Vulkan backend the image needs kellos's
# tools/install-vulkan.sh too; without it the compositor uses /dev/fb0.
#
#   tools/install-kellos.sh [--no-autostart] [IMAGE]   (default: KELLOS_DIR's disk.img, tools/lib/config.sh)
#
# It also installs /etc/profile.d/gui.sh (tools/gui-autostart.sh), so kellos boots into
# the GUI with a terminal open; --no-autostart removes it instead.
#
# On kellos: /disk/gui/compositor --exec /disk/gui/term   (Ctrl+Alt+Backspace quits)
set -euo pipefail
autostart=1
[ "${1:-}" = --no-autostart ] && { autostart=0; shift; }
. "$(dirname "$0")/lib/config.sh" "$(cd "$(dirname "$0")/.." && pwd)"
img=$(realpath -m "${1:-$KELLOS_DIR/disk.img}")
cd "$(dirname "$0")/.."
[ -f "$img" ] || { echo "install-kellos: no image $img" >&2; exit 1; }
tools/build-kellos.sh >/dev/null
debugfs=$(command -v debugfs || echo /sbin/debugfs)
on_image() { "$debugfs" -R "stat $1" "$img" 2>/dev/null | grep -q "Type: regular"; }
need_glibc=0
for l in lib64/ld-linux-x86-64.so.2 lib/x86_64-linux-gnu/libc.so.6 lib/x86_64-linux-gnu/libgcc_s.so.1; do
    on_image "$l" || need_glibc=1
done
if [ $need_glibc = 1 ]; then
    os=$(cd "$(dirname "$img")" && pwd)
    [ -x "$os/tools/install-glibc.sh" ] || os=$KELLOS_DIR
    [ -x "$os/tools/install-glibc.sh" ] || { echo "install-kellos: $img has no glibc and kellos's tools/install-glibc.sh wasn't found" >&2; exit 1; }
    "$os/tools/install-glibc.sh" "$img" >/dev/null
    echo "install-kellos: installed glibc on $img"
fi
"$debugfs" -R "stat /gui" "$img" 2>/dev/null | grep -q "Type: directory" || "$debugfs" -w -R "mkdir /gui" "$img" >/dev/null 2>&1
for p in compositor demo term edit files wlbridge; do
    "$debugfs" -w -R "rm /gui/$p" "$img" >/dev/null 2>&1 || true
    "$debugfs" -w -f - "$img" >/dev/null 2>&1 <<CMDS
write target/kellos/bin/$p /gui/$p
sif /gui/$p mode 0100755
CMDS
    "$debugfs" -R "dump /gui/$p target/kellos/check" "$img" >/dev/null 2>&1
    cmp -s "target/kellos/bin/$p" target/kellos/check || { echo "install-kellos: /gui/$p did not copy" >&2; exit 1; }
done
rm -f target/kellos/check
"$debugfs" -w -R "rm /etc/profile.d/gui.sh" "$img" >/dev/null 2>&1 || true
if [ $autostart = 1 ]; then
    for d in /etc /etc/profile.d; do
        "$debugfs" -R "stat $d" "$img" 2>/dev/null | grep -q "Type: directory" || "$debugfs" -w -R "mkdir $d" "$img" >/dev/null 2>&1
    done
    "$debugfs" -w -f - "$img" >/dev/null 2>&1 <<CMDS
write tools/gui-autostart.sh /etc/profile.d/gui.sh
sif /etc/profile.d/gui.sh mode 0100644
CMDS
    on_image etc/profile.d/gui.sh || { echo "install-kellos: /etc/profile.d/gui.sh did not copy" >&2; exit 1; }
fi
e2fsck=$(command -v e2fsck || echo /sbin/e2fsck)
"$e2fsck" -fn "$img" >/dev/null 2>&1 || { echo "install-kellos: $img fails fsck" >&2; exit 1; }
echo "install-kellos: /gui/compositor, /gui/demo, /gui/term, /gui/edit, /gui/files, /gui/wlbridge on $img"
[ $autostart = 1 ] && echo "install-kellos: boots into the GUI (/etc/profile.d/gui.sh)"
on_image lib/x86_64-linux-gnu/libvulkan.so.1 && on_image usr/share/vulkan/icd.d/nvidia_icd.json ||
    echo "install-kellos: no Vulkan on $img (kellos tools/install-vulkan.sh): the compositor will use /dev/fb0"
