#!/usr/bin/env bash
# Put the GUI on a rust-os disk image: /gui/compositor, /gui/demo, /gui/term, /gui/edit, /gui/files, /gui/wlbridge (on rust-os:
# /disk/gui/...). Builds them first (tools/build-rustos.sh). The compositor is
# dynamically linked, so the image also needs glibc: if it has none, rust-os's
# tools/install-glibc.sh puts it there. For the Vulkan backend the image needs rust-os's
# tools/install-vulkan.sh too; without it the compositor uses /dev/fb0.
#
#   tools/install-rustos.sh [--no-autostart] [IMAGE]   (default ../rust-os/disk.img)
#
# It also installs /etc/profile.d/gui.sh (tools/gui-autostart.sh), so rust-os boots into
# the GUI with a terminal open; --no-autostart removes it instead.
#
# On rust-os: /disk/gui/compositor --exec /disk/gui/term   (Ctrl+Alt+Backspace quits)
set -euo pipefail
autostart=1
[ "${1:-}" = --no-autostart ] && { autostart=0; shift; }
img=$(realpath -m "${1:-$(dirname "$0")/../../rust-os/disk.img}")
cd "$(dirname "$0")/.."
[ -f "$img" ] || { echo "install-rustos: no image $img" >&2; exit 1; }
tools/build-rustos.sh >/dev/null
debugfs=$(command -v debugfs || echo /sbin/debugfs)
on_image() { "$debugfs" -R "stat $1" "$img" 2>/dev/null | grep -q "Type: regular"; }
need_glibc=0
for l in lib64/ld-linux-x86-64.so.2 lib/x86_64-linux-gnu/libc.so.6 lib/x86_64-linux-gnu/libgcc_s.so.1; do
    on_image "$l" || need_glibc=1
done
if [ $need_glibc = 1 ]; then
    os=$(cd "$(dirname "$img")" && pwd)
    [ -x "$os/tools/install-glibc.sh" ] || os=$(cd ../rust-os 2>/dev/null && pwd || true)
    [ -x "$os/tools/install-glibc.sh" ] || { echo "install-rustos: $img has no glibc and rust-os's tools/install-glibc.sh wasn't found" >&2; exit 1; }
    "$os/tools/install-glibc.sh" "$img" >/dev/null
    echo "install-rustos: installed glibc on $img"
fi
"$debugfs" -R "stat /gui" "$img" 2>/dev/null | grep -q "Type: directory" || "$debugfs" -w -R "mkdir /gui" "$img" >/dev/null 2>&1
for p in compositor demo term edit files wlbridge; do
    "$debugfs" -w -R "rm /gui/$p" "$img" >/dev/null 2>&1 || true
    "$debugfs" -w -f - "$img" >/dev/null 2>&1 <<CMDS
write target/rustos/bin/$p /gui/$p
sif /gui/$p mode 0100755
CMDS
    "$debugfs" -R "dump /gui/$p target/rustos/check" "$img" >/dev/null 2>&1
    cmp -s "target/rustos/bin/$p" target/rustos/check || { echo "install-rustos: /gui/$p did not copy" >&2; exit 1; }
done
rm -f target/rustos/check
"$debugfs" -w -R "rm /etc/profile.d/gui.sh" "$img" >/dev/null 2>&1 || true
if [ $autostart = 1 ]; then
    for d in /etc /etc/profile.d; do
        "$debugfs" -R "stat $d" "$img" 2>/dev/null | grep -q "Type: directory" || "$debugfs" -w -R "mkdir $d" "$img" >/dev/null 2>&1
    done
    "$debugfs" -w -f - "$img" >/dev/null 2>&1 <<CMDS
write tools/gui-autostart.sh /etc/profile.d/gui.sh
sif /etc/profile.d/gui.sh mode 0100644
CMDS
    on_image etc/profile.d/gui.sh || { echo "install-rustos: /etc/profile.d/gui.sh did not copy" >&2; exit 1; }
fi
e2fsck=$(command -v e2fsck || echo /sbin/e2fsck)
"$e2fsck" -fn "$img" >/dev/null 2>&1 || { echo "install-rustos: $img fails fsck" >&2; exit 1; }
echo "install-rustos: /gui/compositor, /gui/demo, /gui/term, /gui/edit, /gui/files, /gui/wlbridge on $img"
[ $autostart = 1 ] && echo "install-rustos: boots into the GUI (/etc/profile.d/gui.sh)"
on_image lib/x86_64-linux-gnu/libvulkan.so.1 && on_image usr/share/vulkan/icd.d/nvidia_icd.json ||
    echo "install-rustos: no Vulkan on $img (rust-os tools/install-vulkan.sh): the compositor will use /dev/fb0"
