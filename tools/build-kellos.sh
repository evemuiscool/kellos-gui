#!/usr/bin/env bash
# Release builds for kellos. Output: target/kellos/bin/.
#
#   demo, term, edit, files, wlbridge, installer  static (glibc, crt-static): need nothing on kellos's disk.
#   compositor  dynamically linked against the host's glibc, because its Vulkan backend
#               dlopens libvulkan.so.1 and the GPU driver, which a static glibc binary
#               can't do. kellos needs glibc on its disk (install-kellos.sh sees to it).
set -euo pipefail
cd "$(dirname "$0")/.."
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target x86_64-unknown-linux-gnu \
    --target-dir target/kellos -p demo -p term -p edit -p files -p wlbridge -p installer
cargo build --release --target-dir target/kellos-dyn -p compositor
mkdir -p target/kellos/bin
cp target/kellos/x86_64-unknown-linux-gnu/release/{demo,term,edit,files,wlbridge,installer} target/kellos/bin/
cp target/kellos-dyn/release/compositor target/kellos/bin/
ls -la target/kellos/bin
