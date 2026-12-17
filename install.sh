#!/usr/bin/env bash
#
# Xyrion installer — builds and installs Xyrion (holographic, local-first voice
# assistant for Linux) from this repository, then sets up the local speech
# models, the Piper TTS engine + Indonesian voice, and desktop integration.
#
# Usage:
#   ./install.sh                 Build + install (asks before optional extras)
#   ./install.sh --autostart     Also install the XDG autostart entry
#   ./install.sh --no-deps       Skip system package installation
#   ./install.sh --help          Show help
#
# The script is idempotent: existing models, voices, binaries and desktop
# entries are reused/overwritten in place, and it never deletes user data.
#
set -euo pipefail

# ---------------------------------------------------------------------------
# Configuration
# ---------------------------------------------------------------------------
WHISPER_MODEL_FILE="ggml-small-q5_1.bin"
WHISPER_MODEL_URL="https://huggingface.co/ggerganov/whisper.cpp/resolve/main/${WHISPER_MODEL_FILE}"
PIPER_VOICE_BASE="https://huggingface.co/rhasspy/piper-voices/resolve/main/id/id_ID/news_tts/medium"
PIPER_VOICE_ONNX="id_ID-news_tts-medium.onnx"
PIPER_VOICE_JSON="id_ID-news_tts-medium.onnx.json"

INSTALL_AUTOSTART=0
INSTALL_DEPS=1

# ---------------------------------------------------------------------------
# Pretty output
# ---------------------------------------------------------------------------
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
    C_RESET=$'\033[0m'
    C_CYAN=$'\033[36m'
    C_GREEN=$'\033[32m'
    C_YELLOW=$'\033[33m'
    C_RED=$'\033[31m'
    C_DIM=$'\033[2m'
else
    C_RESET=""; C_CYAN=""; C_GREEN=""; C_YELLOW=""; C_RED=""; C_DIM=""
fi

log()  { printf '\n%s==>%s %s\n' "$C_CYAN" "$C_RESET" "$*"; }
ok()   { printf '  %sok%s   %s\n' "$C_GREEN" "$C_RESET" "$*"; }
info() { printf '  %s...%s  %s\n' "$C_DIM" "$C_RESET" "$*"; }
warn() { printf '  %swarn%s %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
die()  { printf '\n%serror:%s %s\n' "$C_RED" "$C_RESET" "$*" >&2; exit 1; }

usage() {
    cat <<'EOF'
Xyrion installer

USAGE:
  ./install.sh [OPTIONS]

OPTIONS:
  --autostart   Also install an XDG autostart entry so Xyrion starts at login
  --no-deps     Skip system package installation (build deps + optional tools)
  -h, --help    Show this help and exit

WHAT IT DOES:
  1. Verifies Linux and detects the package manager (pacman / apt / dnf / zypper)
  2. Installs missing build dependencies (clang, cmake, pkg-config, ALSA,
     Wayland, X11, xkbcommon headers) unless --no-deps is given
  3. Installs Rust via rustup if cargo is missing
  4. Builds Xyrion in release mode and installs the binary to ~/.local/bin/xyrion
  5. Downloads the Whisper STT model (~181 MB) to ~/.local/share/xyrion/models/
  6. Installs Piper TTS (uv tool preferred, else Python venv) and the Indonesian
     voice id_ID-news_tts-medium to ~/.local/share/xyrion/models/piper/
  7. Optionally installs helper tools: grim, wl-clipboard, playerctl,
     pipewire (pw-cli), libnotify (notify-send)
  8. Installs the desktop entry and icon; --autostart adds the autostart entry

The script is idempotent and never deletes user data. Network downloads use
curl (or wget); TTS/voice/model failures are warnings, not fatal errors.

After installing, see the "Next steps" printed at the end.
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        -h|--help)
            usage
            exit 0
            ;;
        --autostart)
            INSTALL_AUTOSTART=1
            ;;
        --no-deps)
            INSTALL_DEPS=0
            ;;
        *)
            printf 'error: unknown option: %s\n\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

# ---------------------------------------------------------------------------
# Paths & environment
# ---------------------------------------------------------------------------
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
ORIGINAL_PATH="$PATH"
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG_DIR="${XYRION_CONFIG_DIR:-$CONFIG_HOME/xyrion}"
DATA_DIR="${XYRION_DATA_DIR:-$DATA_HOME/xyrion}"
BIN_DIR="$HOME/.local/bin"
MODELS_DIR="$DATA_DIR/models"
PIPER_DIR="$MODELS_DIR/piper"
WHISPER_PATH="$MODELS_DIR/$WHISPER_MODEL_FILE"
PIPER_ONNX_PATH="$PIPER_DIR/$PIPER_VOICE_ONNX"
PIPER_JSON_PATH="$PIPER_DIR/$PIPER_VOICE_JSON"

PM=""
declare -a BUILD_PKGS=()
declare -a OPT_PKGS=()

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

# Run a command as root: directly when already root, via sudo otherwise.
as_root() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
    elif command -v sudo >/dev/null 2>&1; then
        sudo "$@"
    else
        return 127
    fi
}

detect_pm() {
    PM=""
    local candidate
    for candidate in pacman apt-get dnf zypper; do
        if command -v "$candidate" >/dev/null 2>&1; then
            PM="$candidate"
            return 0
        fi
    done
    return 0
}

setup_pm_lists() {
    case "$PM" in
        pacman)
            BUILD_PKGS=(base-devel clang cmake pkgconf alsa-lib libxkbcommon wayland libx11)
            OPT_PKGS=(grim wl-clipboard playerctl pipewire libnotify)
            ;;
        apt-get)
            BUILD_PKGS=(build-essential clang cmake pkg-config libasound2-dev libxkbcommon-dev libwayland-dev libx11-dev)
            OPT_PKGS=(grim wl-clipboard playerctl pipewire libnotify-bin)
            ;;
        dnf)
            BUILD_PKGS=(gcc clang cmake make pkgconf-pkg-config alsa-lib-devel libxkbcommon-devel wayland-devel libX11-devel)
            OPT_PKGS=(grim wl-clipboard playerctl pipewire libnotify)
            ;;
        zypper)
            BUILD_PKGS=(gcc clang cmake make pkg-config alsa-devel libxkbcommon-devel wayland-devel libX11-devel)
            OPT_PKGS=(grim wl-clipboard playerctl pipewire libnotify-tools)
            ;;
    esac
}

pm_install() {
    [ "$#" -gt 0 ] || return 0
    [ -n "$PM" ] || return 127
    case "$PM" in
        pacman)
            as_root pacman -S --needed --noconfirm "$@"
            ;;
        apt-get)
            as_root env DEBIAN_FRONTEND=noninteractive apt-get install -y "$@"
            ;;
        dnf)
            as_root dnf install -y "$@"
            ;;
        zypper)
            as_root zypper --non-interactive install "$@"
            ;;
        *)
            return 127
            ;;
    esac
}

# True when the toolchain needed to build Xyrion looks present.
build_deps_ok() {
    local tool module
    for tool in clang cmake make cc pkg-config; do
        command -v "$tool" >/dev/null 2>&1 || return 1
    done
    for module in alsa xkbcommon wayland-client x11; do
        pkg-config --exists "$module" 2>/dev/null || return 1
    done
    return 0
}

# Download URL -> destination with resume-friendly temp file + minimum size check.
# Usage: fetch_file <url> <dest> [min_bytes]
fetch_file() {
    local url="$1"
    local dest="$2"
    local min_bytes="${3:-1}"
    local part="${dest}.part"
    local got=""

    mkdir -p "$(dirname -- "$dest")"
    if command -v curl >/dev/null 2>&1; then
        if ! curl -fL --retry 3 --retry-delay 2 --connect-timeout 20 -C - -o "$part" "$url"; then
            rm -f -- "$part"
            if ! curl -fL --retry 3 --retry-delay 2 --connect-timeout 20 -o "$part" "$url"; then
                rm -f -- "$part"
                return 1
            fi
        fi
    elif command -v wget >/dev/null 2>&1; then
        if ! wget -q -c -O "$part" "$url"; then
            rm -f -- "$part"
            return 1
        fi
    else
        return 127
    fi

    got="$(wc -c < "$part" 2>/dev/null || echo 0)"
    got="${got//[!0-9]/}"
    if [ -z "$got" ] || [ "$got" -lt "$min_bytes" ]; then
        rm -f -- "$part"
        return 1
    fi
    mv -f -- "$part" "$dest"
}

# ---------------------------------------------------------------------------
# 1. Sanity checks
# ---------------------------------------------------------------------------
log "Xyrion installer"

if [ "$(uname -s 2>/dev/null || echo unknown)" != "Linux" ]; then
    die "Xyrion currently supports Linux only (detected: $(uname -s 2>/dev/null || echo unknown))."
fi

if [ ! -f "$SCRIPT_DIR/Cargo.toml" ] || [ ! -f "$SCRIPT_DIR/src/main.rs" ]; then
    die "Run this script from the Xyrion repository checkout (Cargo.toml not found in $SCRIPT_DIR)."
fi
ok "Linux detected; repository: $SCRIPT_DIR"

if command -v curl >/dev/null 2>&1; then
    ok "Downloader: curl"
elif command -v wget >/dev/null 2>&1; then
    ok "Downloader: wget"
else
    warn "Neither curl nor wget found; model/voice downloads and rustup will not work."
fi

detect_pm
setup_pm_lists
if [ -n "$PM" ]; then
    ok "Package manager: $PM"
else
    info "No supported package manager found (looked for pacman, apt-get, dnf, zypper)."
fi

# ---------------------------------------------------------------------------
# 2. Build dependencies
# ---------------------------------------------------------------------------
log "Checking build dependencies"

if build_deps_ok; then
    ok "Build dependencies already satisfied."
else
    if [ "$INSTALL_DEPS" -eq 0 ]; then
        warn "--no-deps given: skipping system build dependency installation."
        warn "If the build fails, install: ${BUILD_PKGS[*]:-clang cmake pkg-config alsa/xkbcommon/wayland/x11 headers}"
    elif [ -z "$PM" ]; then
        warn "Build dependencies look incomplete and no supported package manager was found."
        warn "Please install clang, cmake, pkg-config/make, ALSA, xkbcommon, Wayland and X11 headers manually, then re-run."
    else
        info "Installing build dependencies with $PM: ${BUILD_PKGS[*]}"
        if [ "$PM" = "apt-get" ]; then
            as_root apt-get update -qq || warn "apt-get update failed; trying install anyway."
        fi
        if pm_install "${BUILD_PKGS[@]}"; then
            if build_deps_ok; then
                ok "Build dependencies installed."
            else
                warn "Some build dependencies still look missing; continuing anyway."
            fi
        else
            if [ "$(id -u)" -ne 0 ] && ! command -v sudo >/dev/null 2>&1; then
                warn "Cannot install system packages: not root and sudo is not available."
                warn "Install these packages manually, then re-run: ${BUILD_PKGS[*]}"
            else
                warn "Installing build dependencies failed; continuing. If the build fails, install them manually:"
                warn "  ${BUILD_PKGS[*]}"
            fi
        fi
    fi
fi

# ---------------------------------------------------------------------------
# 3. Rust toolchain
# ---------------------------------------------------------------------------
log "Checking Rust toolchain"

if command -v cargo >/dev/null 2>&1 && command -v rustc >/dev/null 2>&1; then
    ok "Rust already installed: $(cargo --version 2>/dev/null | head -1)"
else
    if ! command -v curl >/dev/null 2>&1; then
        die "Rust is not installed and curl is missing. Install Rust from https://rustup.rs (or install curl) and re-run."
    fi
    info "Installing Rust via rustup (minimal profile)..."
    if ! curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable; then
        die "rustup installation failed. Install Rust manually from https://rustup.rs and re-run this script."
    fi
    # shellcheck disable=SC1091
    [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
    export PATH="$HOME/.cargo/bin:$PATH"
    if ! command -v cargo >/dev/null 2>&1; then
        die "cargo still not found after rustup install. Open a new shell (or 'source ~/.cargo/env') and re-run."
    fi
    ok "Rust installed: $(cargo --version 2>/dev/null | head -1)"
fi

# ---------------------------------------------------------------------------
# 4. Build & install the binary
# ---------------------------------------------------------------------------
log "Building Xyrion (release). This can take several minutes on the first build."

if ! (cd "$SCRIPT_DIR" && cargo build --release); then
    die "cargo build --release failed. Check the compiler output above.
Tips: make sure build dependencies are installed (re-run without --no-deps), or run 'cargo build --release' manually in $SCRIPT_DIR."
fi

BIN_SRC="$SCRIPT_DIR/target/release/xyrion"
[ -x "$BIN_SRC" ] || die "Build finished but $BIN_SRC is missing."

mkdir -p "$BIN_DIR"
# Install atomically so a running Xyrion is not clobbered mid-write.
install -m 0755 "$BIN_SRC" "$BIN_DIR/.xyrion.new"
mv -f "$BIN_DIR/.xyrion.new" "$BIN_DIR/xyrion"
ok "Installed binary: $BIN_DIR/xyrion ($("$BIN_DIR/xyrion" --version 2>/dev/null | head -1))"

# ---------------------------------------------------------------------------
# 5. Config & data directories + Whisper STT model
# ---------------------------------------------------------------------------
log "Preparing config and data directories"

mkdir -p "$CONFIG_DIR/skills" "$MODELS_DIR" "$PIPER_DIR" "$DATA_DIR/backups" "$DATA_DIR/skills-history"
ok "Config: $CONFIG_DIR"
ok "Data:   $DATA_DIR"

log "Checking Whisper STT model"
if [ -s "$WHISPER_PATH" ]; then
    ok "Whisper model already present: $WHISPER_PATH ($(du -h "$WHISPER_PATH" 2>/dev/null | cut -f1 || echo 'unknown size'))"
else
    info "Downloading $WHISPER_MODEL_FILE (~181 MB) from Hugging Face..."
    if fetch_file "$WHISPER_MODEL_URL" "$WHISPER_PATH" 100000000; then
        ok "Whisper model downloaded: $WHISPER_PATH ($(du -h "$WHISPER_PATH" 2>/dev/null | cut -f1 || echo 'unknown size'))"
    else
        warn "Could not download the Whisper model; speech-to-text will not work until it is present."
        warn "Manual download:"
        warn "  curl -L --fail -o \"$WHISPER_PATH\" \"$WHISPER_MODEL_URL\""
    fi
fi

# ---------------------------------------------------------------------------
# 6. Piper TTS + Indonesian voice (best effort; the app also runs without TTS)
# ---------------------------------------------------------------------------
log "Checking Piper TTS"

piper_ready=0

if [ -x "$BIN_DIR/piper" ] && "$BIN_DIR/piper" --version >/dev/null 2>&1; then
    ok "Piper already installed: $BIN_DIR/piper ($("$BIN_DIR/piper" --version 2>/dev/null | head -1))"
    piper_ready=1
elif command -v piper >/dev/null 2>&1 && piper --version >/dev/null 2>&1; then
    ok "Piper already available on PATH: $(command -v piper) ($(piper --version 2>/dev/null | head -1))"
    piper_ready=1
fi

if [ "$piper_ready" -eq 0 ]; then
    piper_src=""

    # Preferred: uv tool install (works on modern distros, including Python 3.14).
    if command -v uv >/dev/null 2>&1; then
        info "Installing piper-tts with 'uv tool install piper-tts'..."
        if uv tool install piper-tts >/dev/null 2>&1 || uv tool install piper-tts; then
            uv_bin_dir="$(uv tool dir --bin 2>/dev/null || true)"
            [ -n "$uv_bin_dir" ] || uv_bin_dir="$BIN_DIR"
            if [ -x "$uv_bin_dir/piper" ]; then
                piper_src="$uv_bin_dir/piper"
            fi
        fi
    fi

    # Fallback: isolated Python venv + pip.
    if [ -z "$piper_src" ] && command -v python3 >/dev/null 2>&1; then
        venv_dir="$DATA_DIR/piper-venv"
        info "Trying pip fallback in a virtualenv at $venv_dir ..."
        if [ ! -x "$venv_dir/bin/python" ]; then
            python3 -m venv "$venv_dir" >/dev/null 2>&1 || true
        fi
        if [ -x "$venv_dir/bin/python" ] && [ -x "$venv_dir/bin/pip" ]; then
            "$venv_dir/bin/pip" install --quiet --upgrade pip >/dev/null 2>&1 || true
            if "$venv_dir/bin/pip" install --quiet piper-tts; then
                if [ -x "$venv_dir/bin/piper" ]; then
                    piper_src="$venv_dir/bin/piper"
                fi
            fi
        fi
    fi

    if [ -z "$piper_src" ]; then
        warn "Could not install Piper automatically (TTS is optional; the app still works with text and STT)."
        warn "Install it later with one of:"
        warn "  uv tool install piper-tts"
        warn "  python3 -m venv \"$DATA_DIR/piper-venv\" && \"$DATA_DIR/piper-venv/bin/pip\" install piper-tts && ln -s \"$DATA_DIR/piper-venv/bin/piper\" \"$BIN_DIR/piper\""
    else
        mkdir -p "$BIN_DIR"
        if [ "$piper_src" = "$BIN_DIR/piper" ]; then
            ok "Piper installed: $BIN_DIR/piper ($("$BIN_DIR/piper" --version 2>/dev/null | head -1))"
        elif [ -L "$BIN_DIR/piper" ] && [ ! -e "$BIN_DIR/piper" ]; then
            # Stale/broken symlink owned by a previous install: replace it.
            rm -f -- "$BIN_DIR/piper"
            ln -s "$piper_src" "$BIN_DIR/piper"
            ok "Piper installed (replaced stale symlink): $BIN_DIR/piper -> $piper_src ($("$piper_src" --version 2>/dev/null | head -1))"
        elif [ -e "$BIN_DIR/piper" ] || [ -L "$BIN_DIR/piper" ]; then
            if [ -L "$BIN_DIR/piper" ] && [ "$(readlink -f "$BIN_DIR/piper" 2>/dev/null || true)" = "$(readlink -f "$piper_src" 2>/dev/null || true)" ]; then
                ok "Piper ready: $BIN_DIR/piper -> $piper_src"
            else
                warn "$BIN_DIR/piper already exists and was left untouched; piper is available at $piper_src"
            fi
        else
            ln -s "$piper_src" "$BIN_DIR/piper"
            ok "Piper installed: $BIN_DIR/piper -> $piper_src ($("$piper_src" --version 2>/dev/null | head -1))"
        fi
    fi
fi

log "Checking Indonesian Piper voice"
if [ -s "$PIPER_ONNX_PATH" ] && [ -s "$PIPER_JSON_PATH" ]; then
    ok "Piper voice already present: $PIPER_ONNX_PATH"
else
    if [ -s "$PIPER_ONNX_PATH" ]; then
        info "Downloading the missing Indonesian Piper voice config ($PIPER_VOICE_JSON)..."
    else
        info "Downloading Indonesian voice $PIPER_VOICE_ONNX (~60 MB) from Hugging Face..."
    fi
    voice_ok=1
    if [ ! -s "$PIPER_ONNX_PATH" ]; then
        if ! fetch_file "$PIPER_VOICE_BASE/$PIPER_VOICE_ONNX" "$PIPER_ONNX_PATH" 10000000; then
            voice_ok=0
            warn "Could not download $PIPER_VOICE_ONNX."
        fi
    fi
    if [ ! -s "$PIPER_JSON_PATH" ]; then
        if ! fetch_file "$PIPER_VOICE_BASE/$PIPER_VOICE_JSON" "$PIPER_JSON_PATH" 500; then
            voice_ok=0
            warn "Could not download $PIPER_VOICE_JSON."
        fi
    fi
    if [ "$voice_ok" -eq 1 ]; then
        ok "Indonesian Piper voice installed: $PIPER_ONNX_PATH"
    else
        warn "Voice files are incomplete; TTS may not work until both files are present:"
        warn "  curl -L --fail -o \"$PIPER_ONNX_PATH\" \"$PIPER_VOICE_BASE/$PIPER_VOICE_ONNX\""
        warn "  curl -L --fail -o \"$PIPER_JSON_PATH\" \"$PIPER_VOICE_BASE/$PIPER_VOICE_JSON\""
    fi
fi

# ---------------------------------------------------------------------------
# 7. Optional helper tools (best effort, never fatal)
# ---------------------------------------------------------------------------
log "Checking optional helper tools"

if [ "$INSTALL_DEPS" -eq 0 ]; then
    info "--no-deps given: skipping optional helper tools."
elif [ -z "$PM" ]; then
    info "No supported package manager: skipping optional helper tools."
    info "Optional helpers: grim (screenshot), wl-clipboard (wl-copy/wl-paste), playerctl, pipewire (pw-cli), libnotify (notify-send)."
else
    declare -a missing_opt=()
    command -v grim >/dev/null 2>&1 || missing_opt+=("${OPT_PKGS[0]}")
    { command -v wl-copy >/dev/null 2>&1 || command -v wl-paste >/dev/null 2>&1; } || missing_opt+=("${OPT_PKGS[1]}")
    command -v playerctl >/dev/null 2>&1 || missing_opt+=("${OPT_PKGS[2]}")
    { command -v pw-cli >/dev/null 2>&1 || command -v pw-dump >/dev/null 2>&1; } || missing_opt+=("${OPT_PKGS[3]}")
    command -v notify-send >/dev/null 2>&1 || missing_opt+=("${OPT_PKGS[4]}")

    if [ "${#missing_opt[@]}" -eq 0 ]; then
        ok "Optional helper tools already present."
    else
        do_optional=1
        if [ -t 0 ]; then
            printf '  Install optional helper tools (%s)? [Y/n] ' "${missing_opt[*]}"
            reply=""
            read -r reply || reply=""
            case "${reply:-y}" in
                [Yy]*|"") ;;
                *) do_optional=0 ;;
            esac
        fi
        if [ "$do_optional" -eq 0 ]; then
            info "Skipped optional helper tools."
        else
            info "Installing optional helper tools: ${missing_opt[*]}"
            if pm_install "${missing_opt[@]}"; then
                ok "Optional helper tools installed."
            else
                warn "Could not install optional helper tools: ${missing_opt[*]}"
                warn "Screenshot/media/notification helpers are optional; you can install them later with your package manager."
            fi
        fi
    fi
fi

# ---------------------------------------------------------------------------
# 8. Desktop entry, icon, optional autostart
# ---------------------------------------------------------------------------
log "Installing desktop integration"

APPS_DIR="$DATA_HOME/applications"
ICON_DIR="$DATA_HOME/icons/hicolor/scalable/apps"
mkdir -p "$APPS_DIR" "$ICON_DIR"

if [ -f "$SCRIPT_DIR/packaging/xyrion.desktop" ]; then
    cp -f "$SCRIPT_DIR/packaging/xyrion.desktop" "$APPS_DIR/xyrion.desktop"
    ok "Desktop entry: $APPS_DIR/xyrion.desktop"
else
    warn "packaging/xyrion.desktop not found; skipping desktop entry."
fi

if [ -f "$SCRIPT_DIR/assets/xyrion.svg" ]; then
    cp -f "$SCRIPT_DIR/assets/xyrion.svg" "$ICON_DIR/xyrion.svg"
    ok "Icon: $ICON_DIR/xyrion.svg"
else
    warn "assets/xyrion.svg not found; skipping icon."
fi

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$APPS_DIR" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t "$DATA_HOME/icons/hicolor" >/dev/null 2>&1 || true
fi

if [ "$INSTALL_AUTOSTART" -eq 1 ]; then
    AUTOSTART_DIR="$CONFIG_HOME/autostart"
    mkdir -p "$AUTOSTART_DIR"
    if [ -f "$SCRIPT_DIR/packaging/xyrion-autostart.desktop" ]; then
        cp -f "$SCRIPT_DIR/packaging/xyrion-autostart.desktop" "$AUTOSTART_DIR/xyrion-autostart.desktop"
        ok "Autostart entry: $AUTOSTART_DIR/xyrion-autostart.desktop"
    else
        warn "packaging/xyrion-autostart.desktop not found; skipping autostart."
    fi
else
    info "Autostart not installed (re-run with --autostart to enable it)."
fi

# ---------------------------------------------------------------------------
# 9. PATH notice + next steps
# ---------------------------------------------------------------------------
case ":$ORIGINAL_PATH:" in
    *":$BIN_DIR:"*) ;;
    *)
        warn "$BIN_DIR is not in your current PATH."
        warn "Add this line to your shell profile (~/.bashrc, ~/.zshrc, or ~/.config/niri/config.kdl env):"
        warn "  export PATH=\"\$HOME/.local/bin:\$PATH\""
        ;;
esac

cat <<EOF

${C_GREEN}${C_RESET}Xyrion is installed. Next steps:

  1. API key: launch Xyrion and paste your DeepSeek API key in Settings -> AI,
     or export it in your shell environment (used when the profile key is empty):
       export DEEPSEEK_API_KEY="sk-..."
     Config file: $CONFIG_DIR/config.toml
  2. Launch the app:
       xyrion
  3. Run the backend self-test (no API key or network required):
       xyrion selftest
  4. Bind a hotkey for push-to-talk (niri example, in ~/.config/niri/config.kdl):
       Mod+Space { spawn "xyrion" "trigger"; }
     Other CLI commands: xyrion toggle | xyrion ask "..." | xyrion stop
  5. Optional speech-to-text check: record with the mic (xyrion trigger) and watch
     the Activity panel. If the STT/TTS model paths differ, set them in Settings.

Docs: $SCRIPT_DIR/README.md
EOF
