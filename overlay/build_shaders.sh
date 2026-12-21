#!/bin/sh
# Compile the overlay's GLSL shaders into Qt `.qsb` bundles.
# Qt 6.12 requires ShaderEffect.fragmentShader to point at a .qsb file;
# raw GLSL strings are no longer accepted. Requires `qsb` (qt6-shadertools).
set -eu
DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
QSB="${QSB:-/usr/lib/qt6/bin/qsb}"
if [ ! -x "$QSB" ]; then
    QSB="$(command -v qsb || true)"
fi
if [ -z "${QSB:-}" ] || [ ! -x "$QSB" ]; then
    echo "qsb not found (install qt6-shadertools); keeping existing .qsb files" >&2
    exit 0
fi
"$QSB" --qt6 -o "$DIR/components/orb.frag.qsb" "$DIR/components/orb.frag"
echo "built components/orb.frag.qsb"
