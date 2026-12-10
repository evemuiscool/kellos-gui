#!/usr/bin/env bash
# Static (glibc, crt-static) release builds of the compositor and apps, for rust-os:
# no shared libraries needed on its disk. Output: target/rustos/bin/.
set -euo pipefail
cd "$(dirname "$0")/.."
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target x86_64-unknown-linux-gnu \
    --target-dir target/rustos -p compositor -p demo
mkdir -p target/rustos/bin
for p in compositor demo; do cp target/rustos/x86_64-unknown-linux-gnu/release/$p target/rustos/bin/; done
ls -la target/rustos/bin
