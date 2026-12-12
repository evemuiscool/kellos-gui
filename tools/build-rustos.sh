#!/usr/bin/env bash
# Release builds for rust-os. Output: target/rustos/bin/.
#
#   demo, term, edit, files, wlbridge  static (glibc, crt-static): need nothing on rust-os's disk.
#   compositor  dynamically linked against the host's glibc, because its Vulkan backend
#               dlopens libvulkan.so.1 and the GPU driver, which a static glibc binary
#               can't do. rust-os needs glibc on its disk (install-rustos.sh sees to it).
set -euo pipefail
cd "$(dirname "$0")/.."
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target x86_64-unknown-linux-gnu \
    --target-dir target/rustos -p demo -p term -p edit -p files -p wlbridge
cargo build --release --target-dir target/rustos-dyn -p compositor
mkdir -p target/rustos/bin
cp target/rustos/x86_64-unknown-linux-gnu/release/{demo,term,edit,files,wlbridge} target/rustos/bin/
cp target/rustos-dyn/release/compositor target/rustos/bin/
ls -la target/rustos/bin
