#!/usr/bin/env bash
# Put the GUI on a rust-os disk image: /gui/compositor and /gui/demo (on rust-os:
# /disk/gui/...). Builds them first (tools/build-rustos.sh).
#
#   tools/install-rustos.sh [IMAGE]       (default ../rust-os/disk.img)
#
# On rust-os: /disk/gui/compositor --exec /disk/gui/demo   (Ctrl+Alt+Backspace quits)
set -euo pipefail
cd "$(dirname "$0")/.."
img=${1:-../rust-os/disk.img}
[ -f "$img" ] || { echo "install-rustos: no image $img" >&2; exit 1; }
tools/build-rustos.sh >/dev/null
debugfs=$(command -v debugfs || echo /sbin/debugfs)
"$debugfs" -R "stat /gui" "$img" 2>/dev/null | grep -q "Type: directory" || "$debugfs" -w -R "mkdir /gui" "$img" >/dev/null 2>&1
for p in compositor demo; do
    "$debugfs" -w -R "rm /gui/$p" "$img" >/dev/null 2>&1 || true
    "$debugfs" -w -f - "$img" >/dev/null 2>&1 <<CMDS
write target/rustos/bin/$p /gui/$p
sif /gui/$p mode 0100755
CMDS
    "$debugfs" -R "dump /gui/$p target/rustos/check" "$img" >/dev/null 2>&1
    cmp -s "target/rustos/bin/$p" target/rustos/check || { echo "install-rustos: /gui/$p did not copy" >&2; exit 1; }
done
rm -f target/rustos/check
e2fsck=$(command -v e2fsck || echo /sbin/e2fsck)
"$e2fsck" -fn "$img" >/dev/null 2>&1 || { echo "install-rustos: $img fails fsck" >&2; exit 1; }
echo "install-rustos: /gui/compositor, /gui/demo on $img"
