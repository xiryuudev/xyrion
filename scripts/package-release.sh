#!/usr/bin/env bash
# Build Linux release packages from an already-built target/release/xyrion:
#   dist/xyrion-linux-x86_64.tar.gz   (portable binary, used by the in-app updater)
#   dist/Xyrion-x86_64.AppImage
#   dist/xyrion-linux-amd64.deb
#   dist/SHA256SUMS
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

BIN="target/release/xyrion"
OUT="dist"
VERSION="${XYRION_BUILD_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}"
# Debian versions sort pre-releases before the final release with `~`.
DEB_VERSION="$(printf '%s' "$VERSION" | sed 's/-/~/g')"
# PNG icon theme sizes shipped in the AppImage and .deb (from assets/icons/).
ICON_SIZES="16 24 32 48 64 128 256 512"

if [ ! -x "$BIN" ]; then
    echo "error: $BIN not found; build with 'cargo build --release' first" >&2
    exit 1
fi

rm -rf "$OUT"
mkdir -p "$OUT"

# ── 1. Portable tarball ─────────────────────────────────────────────────────
STAGE="$OUT/stage/xyrion-linux-x86_64"
mkdir -p "$STAGE"
cp "$BIN" "$STAGE/xyrion"
chmod 0755 "$STAGE/xyrion"
cp LICENSE "$STAGE/LICENSE"
cp README.md "$STAGE/README.md"
tar -C "$OUT/stage" -czf "$OUT/xyrion-linux-x86_64.tar.gz" xyrion-linux-x86_64

# ── 2. AppImage ─────────────────────────────────────────────────────────────
APPDIR="$OUT/Xyrion.AppDir"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications"
cp "$BIN" "$APPDIR/usr/bin/xyrion"
chmod 0755 "$APPDIR/usr/bin/xyrion"
cp packaging/xyrion.desktop "$APPDIR/xyrion.desktop"
cp packaging/xyrion.desktop "$APPDIR/usr/share/applications/xyrion.desktop"
# AppImage root icon (512px master) + .DirIcon symlink; full PNG hicolor set.
cp assets/xyrion.png "$APPDIR/xyrion.png"
ln -sf xyrion.png "$APPDIR/.DirIcon"
for size in $ICON_SIZES; do
    icon_dir="$APPDIR/usr/share/icons/hicolor/${size}x${size}/apps"
    mkdir -p "$icon_dir"
    cp "assets/icons/xyrion-${size}.png" "$icon_dir/xyrion.png"
done
cat > "$APPDIR/AppRun" <<'APPEOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
export PATH="$HERE/usr/bin:$PATH"
exec "$HERE/usr/bin/xyrion" "$@"
APPEOF
chmod 0755 "$APPDIR/AppRun"

APPIMAGETOOL="$OUT/appimagetool-x86_64.AppImage"
curl -fsSL -o "$APPIMAGETOOL" \
  "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage"
chmod 0755 "$APPIMAGETOOL"
ARCH=x86_64 "$APPIMAGETOOL" --appimage-extract-and-run "$APPDIR" "$OUT/Xyrion-x86_64.AppImage" >/dev/null
rm -f "$APPIMAGETOOL"
rm -rf "$APPDIR"

# ── 3. Debian package ───────────────────────────────────────────────────────
DEB_ROOT="$OUT/deb/xyrion-linux-amd64"
mkdir -p "$DEB_ROOT/DEBIAN" "$DEB_ROOT/usr/bin" \
         "$DEB_ROOT/usr/share/applications" \
         "$DEB_ROOT/usr/share/doc/xyrion"
cp "$BIN" "$DEB_ROOT/usr/bin/xyrion"
chmod 0755 "$DEB_ROOT/usr/bin/xyrion"
cp packaging/xyrion.desktop "$DEB_ROOT/usr/share/applications/xyrion.desktop"
for size in $ICON_SIZES; do
    icon_dir="$DEB_ROOT/usr/share/icons/hicolor/${size}x${size}/apps"
    mkdir -p "$icon_dir"
    cp "assets/icons/xyrion-${size}.png" "$icon_dir/xyrion.png"
done
cp README.md LICENSE "$DEB_ROOT/usr/share/doc/xyrion/"
cat > "$DEB_ROOT/DEBIAN/control" <<CONTROL
Package: xyrion
Version: ${DEB_VERSION}
Section: utils
Priority: optional
Architecture: amd64
Maintainer: xiryuudev <xiryuudev@users.noreply.github.com>
Homepage: https://github.com/xiryuudev/xyrion
Depends: libc6 (>= 2.35), libasound2 | libasound2t64, libstdc++6, libgcc-s1
Recommends: wireplumber | pipewire-pulse, piper-tts, ffmpeg, wl-clipboard
Description: Holographic, local-first voice assistant for Linux
 Xyrion is a native Rust desktop assistant with a holographic orb UI,
 local Whisper speech-to-text, Piper/Edge text-to-speech, a self-growing
 skill library, MCP web and browser tools, and optional DeepSeek or
 OpenAI-compatible LLM backends.
CONTROL
dpkg-deb --build --root-owner-group "$DEB_ROOT" "$OUT/xyrion-linux-amd64.deb" >/dev/null
rm -rf "$OUT/deb"

# ── 4. Checksums ────────────────────────────────────────────────────────────
rm -rf "$OUT/stage"
(
    cd "$OUT"
    sha256sum xyrion-linux-x86_64.tar.gz Xyrion-x86_64.AppImage xyrion-linux-amd64.deb > SHA256SUMS
)
ls -lh "$OUT"
