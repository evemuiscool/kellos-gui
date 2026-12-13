#!/bin/sh
# Compile compositor/shaders/*.{vert,frag} to SPIR-V (*.spv, committed, so building
# the compositor needs no shader compiler). Uses glslangValidator from PATH, else the
# copy kellos unpacks into its third_party/glslang.
set -e
cd "$(dirname "$0")/../compositor/shaders"
g=$(command -v glslangValidator || echo "${KELLOS:-$HOME/kellos}/third_party/glslang/usr/bin/glslangValidator")
[ -x "$g" ] || { echo "build-shaders: no glslangValidator (apt install glslang-tools)" >&2; exit 1; }
for s in *.vert *.frag; do "$g" -V --quiet "$s" -o "$s.spv"; done
ls -l *.spv
