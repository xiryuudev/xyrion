#!/usr/bin/env bash
#
# Xyrion wake-word setup — installs everything the wake-word stack needs:
#   * sherpa-onnx KWS model + keywords.txt (scripts/wake_kws.py)
#   * openWakeWord mel/embedding feature models (scripts/wake_custom.py /
#     scripts/wake_train.py; Apache-2.0, from dscripka/openWakeWord v0.5.1)
#   * a dedicated Python virtualenv with sherpa-onnx + numpy + onnxruntime
#   * the custom-model and training data directories
#
# Usage:
#   ./scripts/setup-wake-kws.sh [OPTIONS]
#
# Options:
#   --dest DIR        Xyrion data directory
#                     (default: ${XDG_DATA_HOME:-$HOME/.local/share}/xyrion)
#   --model-dir DIR   Directory for the KWS model files and keywords.txt
#                     (default: <dest>/models/kws)
#   --feature-dir DIR Directory for the openWakeWord feature models
#                     (default: <dest>/models/wake-oww)
#   --venv DIR        Python virtualenv for sherpa-onnx + numpy + onnxruntime
#                     (default: <dest>/wake-venv)
#   --no-venv         Install only the model/feature files and directories;
#                     skip the Python venv and helper verification
#   --force           Re-download the KWS model and feature models even if
#                     the files already exist
#   --force-keywords  Overwrite keywords.txt even if one already exists
#   -h, --help        Show help and exit
#
# What it does:
#   1. Downloads sherpa-onnx-kws-zipformer-zh-en-3M-2025-12-20.tar.bz2
#      (~33 MB) from the k2-fsa/sherpa-onnx GitHub release into a temp dir.
#   2. Copies only the files wake_kws.py needs into the model dir (~5.3 MB):
#        encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx
#        decoder-epoch-13-avg-2-chunk-8-left-64.onnx
#        joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx
#        tokens.txt
#      and writes a default keywords.txt (4 "Hey Xiryuu" variants) when none
#      exists yet.  Xyrion rewrites keywords.txt for the configured wake
#      phrase, so an existing file is never clobbered unless --force-keywords
#      is passed.
#   3. Downloads the openWakeWord v0.5.1 feature models (melspectrogram.onnx
#      ~1.1 MB + embedding_model.onnx ~1.3 MB; Apache-2.0) into the feature
#      dir, and creates <dest>/models/wake-custom/ (trained custom model.json)
#      and <dest>/wake-training/ (training sessions).  Existing non-empty
#      files and directories are reused; --force re-downloads the files.
#   4. Creates a dedicated virtualenv with sherpa-onnx + numpy + onnxruntime.
#      Uses `uv` when available (fast, works on Python 3.14), else
#      python3 -m venv + pip.  An existing venv that already imports all three
#      packages is reused; an existing venv missing only onnxruntime gets
#      onnxruntime added without recreating it.
#   5. Verifies the helpers next to this script:
#        - wake_kws.py --help plus a silent-WAV --test-wav run
#        - wake_custom.py --help (when present)
#        - wake_common.FeatureModels loads the downloaded feature models and
#          extracts embeddings (needs onnxruntime)
#
# The script is safe and idempotent: it never uses sudo, never deletes user
# data, reuses existing model/feature files and venvs, and always removes its
# temp dir (also on failure or Ctrl-C).
#
set -euo pipefail

# ---------------------------------------------------------------------------
# Configuration
# ---------------------------------------------------------------------------
MODEL_NAME="sherpa-onnx-kws-zipformer-zh-en-3M-2025-12-20"
MODEL_URL="https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/${MODEL_NAME}.tar.bz2"
ENCODER_FILE="encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx"
DECODER_FILE="decoder-epoch-13-avg-2-chunk-8-left-64.onnx"
JOINER_FILE="joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx"
TOKENS_FILE="tokens.txt"
MODEL_FILES=("$ENCODER_FILE" "$DECODER_FILE" "$JOINER_FILE" "$TOKENS_FILE")
KEYWORDS_FILE="keywords.txt"
FEATURE_BASE_URL="https://github.com/dscripka/openWakeWord/releases/download/v0.5.1"
FEATURE_FILES=("melspectrogram.onnx" "embedding_model.onnx")
# Verified keyword lines for "Hey Xiryuu" (sherpa format: tokens @LABEL).
# All four map to the same label, so the helper reports DETECTED HEY_XIRYUU.
KEYWORDS_CONTENT=$'HH EY1 S IH1 R IY0 Y UW1 @HEY_XIRYUU\nHH EY1 S IH1 R IY0 @HEY_XIRYUU\nHH EY1 Z IH1 R IY0 Y UW1 @HEY_XIRYUU\nHH EY1 Z IH1 R IY0 @HEY_XIRYUU'

# ---------------------------------------------------------------------------
# Pretty output (same conventions as install.sh)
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
    cat <<EOF
Xyrion wake-word setup (sherpa-onnx KWS + openWakeWord custom-model stack)

USAGE:
  ./scripts/setup-wake-kws.sh [OPTIONS]

OPTIONS:
  --dest DIR        Xyrion data directory
                    (default: \${XDG_DATA_HOME:-\$HOME/.local/share}/xyrion)
  --model-dir DIR   Directory for the KWS model files and keywords.txt
                    (default: <dest>/models/kws)
  --feature-dir DIR Directory for the openWakeWord feature models
                    (default: <dest>/models/wake-oww)
  --venv DIR        Python virtualenv for sherpa-onnx + numpy + onnxruntime
                    (default: <dest>/wake-venv)
  --no-venv         Install only the model/feature files and directories; skip
                    the Python venv and helper verification
  --force           Re-download the KWS model and feature models even if the
                    files already exist
  --force-keywords  Overwrite the default keywords.txt even if one exists
  -h, --help        Show this help and exit

WHAT IT DOES:
  1. Downloads the KWS release archive (~33 MB):
       ${MODEL_NAME}.tar.bz2
     from the k2-fsa/sherpa-onnx GitHub release into a temporary directory and
     copies only what wake_kws.py needs into the model directory (~5.3 MB):
       ${ENCODER_FILE}
       ${DECODER_FILE}
       ${JOINER_FILE}
       ${TOKENS_FILE}
     Skipped when all four files already exist and are non-empty (unless --force).
  2. Writes a default keywords.txt (4 "Hey Xiryuu" variants) if missing; an
     existing file is only replaced with --force-keywords.
  3. Downloads the openWakeWord v0.5.1 feature models (Apache-2.0) into the
     feature directory:
       ${FEATURE_FILES[0]}   (~1.1 MB)
       ${FEATURE_FILES[1]}   (~1.3 MB)
     from ${FEATURE_BASE_URL}/
     Skipped when both files already exist and are non-empty (unless --force).
  4. Creates <dest>/models/wake-custom/ (trained custom model.json; written by
     scripts/wake_train.py) and <dest>/wake-training/ (training sessions).
  5. Creates a dedicated virtualenv with sherpa-onnx + numpy + onnxruntime using
     uv when available, otherwise python3 -m venv + pip.  An existing venv that
     already imports all three packages is reused; one that is missing only
     onnxruntime gets onnxruntime added without being recreated.
  6. Verifies the helpers next to this script: wake_kws.py --help and a
     silent-WAV --test-wav run, wake_custom.py --help (when present), and that
     wake_common.FeatureModels loads the feature models and extracts embeddings.

The default keywords.txt is only a starting point: Xyrion rewrites keywords
for the configured wake phrase when wake detection starts.  The script never
uses sudo and is safe to re-run; pass --no-venv to skip the Python step.

After setup, run the helpers as:
  "\${VENV:-<dest>/wake-venv}/bin/python" "<repo>/scripts/wake_kws.py" \\
      --model-dir "<dest>/models/kws" --keywords "<dest>/models/kws/keywords.txt"
  "\${VENV:-<dest>/wake-venv}/bin/python" "<repo>/scripts/wake_custom.py" \\
      --model-dir "<dest>/models/wake-custom" \\
      --feature-dir "<dest>/models/wake-oww"
EOF
}

# ---------------------------------------------------------------------------
# Options
# ---------------------------------------------------------------------------
DEST=""
MODEL_DIR=""
FEATURE_DIR=""
VENV_DIR=""
INSTALL_VENV=1
FORCE=0
FORCE_KEYWORDS=0

need_value() {
    [ "$2" -ge 2 ] || die "option $1 requires a value (try --help)"
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dest)
            need_value "$1" "$#"
            DEST="$2"; [ -n "$DEST" ] || die "--dest must not be empty"; shift 2
            ;;
        --dest=*)
            DEST="${1#*=}"; [ -n "$DEST" ] || die "--dest must not be empty"; shift
            ;;
        --model-dir)
            need_value "$1" "$#"
            MODEL_DIR="$2"; [ -n "$MODEL_DIR" ] || die "--model-dir must not be empty"; shift 2
            ;;
        --model-dir=*)
            MODEL_DIR="${1#*=}"; [ -n "$MODEL_DIR" ] || die "--model-dir must not be empty"; shift
            ;;
        --feature-dir)
            need_value "$1" "$#"
            FEATURE_DIR="$2"; [ -n "$FEATURE_DIR" ] || die "--feature-dir must not be empty"; shift 2
            ;;
        --feature-dir=*)
            FEATURE_DIR="${1#*=}"; [ -n "$FEATURE_DIR" ] || die "--feature-dir must not be empty"; shift
            ;;
        --venv)
            need_value "$1" "$#"
            VENV_DIR="$2"; [ -n "$VENV_DIR" ] || die "--venv must not be empty"; shift 2
            ;;
        --venv=*)
            VENV_DIR="${1#*=}"; [ -n "$VENV_DIR" ] || die "--venv must not be empty"; shift
            ;;
        --no-venv)
            INSTALL_VENV=0; shift
            ;;
        --force)
            FORCE=1; shift
            ;;
        --force-keywords)
            FORCE_KEYWORDS=1; shift
            ;;
        -h|--help)
            usage; exit 0
            ;;
        --)
            shift; break
            ;;
        -*)
            die "unknown option: $1 (try --help)"
            ;;
        *)
            die "unexpected argument: $1 (try --help)"
            ;;
    esac
done
[ "$#" -eq 0 ] || die "unexpected argument: $1 (try --help)"

DEST="${DEST:-${XDG_DATA_HOME:-$HOME/.local/share}/xyrion}"
MODEL_DIR="${MODEL_DIR:-$DEST/models/kws}"
FEATURE_DIR="${FEATURE_DIR:-$DEST/models/wake-oww}"
CUSTOM_DIR="$DEST/models/wake-custom"
TRAIN_DIR="$DEST/wake-training"
VENV_DIR="${VENV_DIR:-$DEST/wake-venv}"

[ -n "$DEST" ] || die "--dest must not be empty"
[ -n "$MODEL_DIR" ] || die "--model-dir must not be empty"
[ -n "$FEATURE_DIR" ] || die "--feature-dir must not be empty"
[ -n "$VENV_DIR" ] || die "--venv must not be empty"

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
HELPER="$SCRIPT_DIR/wake_kws.py"
CUSTOM_HELPER="$SCRIPT_DIR/wake_custom.py"

PY=""              # resolved venv interpreter, set by setup_venv
TMP_DIR=""         # lazily-created temp dir, always removed by cleanup()

cleanup() {
    if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
        rm -rf -- "$TMP_DIR"
    fi
    TMP_DIR=""
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

make_tmp_dir() {
    if [ -z "$TMP_DIR" ]; then
        TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/xyrion-wake-kws.XXXXXX")" \
            || die "cannot create a temporary directory under ${TMPDIR:-/tmp}"
    fi
}

# ---------------------------------------------------------------------------
# Model download + install
# ---------------------------------------------------------------------------
model_ready() {
    local f
    for f in "${MODEL_FILES[@]}"; do
        [ -s "$MODEL_DIR/$f" ] || return 1
    done
    return 0
}

download_file() {
    local url="$1" out="$2"
    if command -v curl >/dev/null 2>&1; then
        if [ -t 2 ] && [ -z "${NO_COLOR:-}" ]; then
            curl -fL --retry 3 --retry-delay 1 --connect-timeout 20 --progress-bar -o "$out" "$url"
        else
            curl -fsSL --retry 3 --retry-delay 1 --connect-timeout 20 -o "$out" "$url"
        fi
    elif command -v wget >/dev/null 2>&1; then
        wget -q --tries=3 --timeout=20 -O "$out" "$url"
    else
        die "neither curl nor wget is available; install one, or download $url and extract the four model files into $MODEL_DIR by hand"
    fi
}

feature_model_ready() {
    local f
    for f in "${FEATURE_FILES[@]}"; do
        [ -s "$FEATURE_DIR/$f" ] || return 1
    done
    return 0
}

install_feature_models() {
    if [ "$FORCE" -eq 0 ] && feature_model_ready; then
        ok "Feature models already present in $FEATURE_DIR (use --force to re-download)"
        return 0
    fi
    if [ "$FORCE" -eq 1 ] && feature_model_ready; then
        info "--force: re-downloading the openWakeWord feature models"
    fi
    if ! mkdir -p -- "$FEATURE_DIR"; then
        die "cannot create feature directory $FEATURE_DIR"
    fi
    make_tmp_dir
    log "Downloading openWakeWord feature models (~2.4 MB) ..."
    info "url: $FEATURE_BASE_URL/"
    local f url tmp
    for f in "${FEATURE_FILES[@]}"; do
        url="$FEATURE_BASE_URL/$f"
        tmp="$FEATURE_DIR/.$f.tmp.$$"
        if ! download_file "$url" "$tmp"; then
            rm -f -- "$tmp"
            die "failed to download $url (check your network connection and try again)"
        fi
        if [ ! -s "$tmp" ]; then
            rm -f -- "$tmp"
            die "downloaded feature model is empty: $url"
        fi
        chmod 0644 -- "$tmp" 2>/dev/null || true
        if ! mv -f -- "$tmp" "$FEATURE_DIR/$f"; then
            rm -f -- "$tmp"
            die "failed to install $FEATURE_DIR/$f"
        fi
        info "installed $f ($(wc -c < "$FEATURE_DIR/$f" | tr -d ' ') bytes)"
    done
    ok "Installed openWakeWord feature models into $FEATURE_DIR"
}

install_model() {
    if [ "$FORCE" -eq 0 ] && model_ready; then
        ok "KWS model already present in $MODEL_DIR (use --force to re-download)"
        return 0
    fi
    if [ "$FORCE" -eq 1 ] && model_ready; then
        info "--force: re-downloading the model"
    fi

    command -v tar >/dev/null 2>&1 || die "tar is required to extract the model archive"
    make_tmp_dir

    local archive="$TMP_DIR/$MODEL_NAME.tar.bz2"
    log "Downloading KWS model (~33 MB) ..."
    info "url: $MODEL_URL"
    if ! download_file "$MODEL_URL" "$archive"; then
        die "failed to download $MODEL_URL (check your network connection and try again)"
    fi
    [ -s "$archive" ] || die "downloaded archive is empty: $archive"
    info "archive: $archive ($(wc -c < "$archive" | tr -d ' ') bytes)"

    info "Extracting archive ..."
    if ! tar xf "$archive" -C "$TMP_DIR" 2>/dev/null; then
        # Some tar builds need the compression flag spelled out.
        tar -xjf "$archive" -C "$TMP_DIR" \
            || die "failed to extract $archive (tar and bzip2 support are required)"
    fi

    local src="$TMP_DIR/$MODEL_NAME"
    if [ ! -d "$src" ]; then
        # Defensive: tolerate an archive wrapped in another directory level.
        src="$(find "$TMP_DIR" -mindepth 1 -maxdepth 2 -type d | head -n 1 || true)"
    fi
    [ -n "$src" ] && [ -d "$src" ] \
        || die "unexpected archive layout: top-level directory $MODEL_NAME not found"

    local f tmp
    for f in "${MODEL_FILES[@]}"; do
        [ -s "$src/$f" ] \
            || die "archive is missing $f (unexpected model archive contents)"
    done

    if ! mkdir -p -- "$MODEL_DIR"; then
        die "cannot create model directory $MODEL_DIR"
    fi
    for f in "${MODEL_FILES[@]}"; do
        # Copy next to the destination, then rename into place, so an
        # interrupted run never leaves a half-written model file behind.
        tmp="$MODEL_DIR/.$f.tmp.$$"
        if ! cp -- "$src/$f" "$tmp"; then
            rm -f -- "$tmp"
            die "failed to copy $f into $MODEL_DIR"
        fi
        chmod 0644 -- "$tmp" 2>/dev/null || true
        if ! mv -f -- "$tmp" "$MODEL_DIR/$f"; then
            rm -f -- "$tmp"
            die "failed to install $MODEL_DIR/$f"
        fi
    done
    ok "Installed model files into $MODEL_DIR ($(du -sh "$MODEL_DIR" 2>/dev/null | cut -f1 || true) total)"
}

install_keywords() {
    local kw="$MODEL_DIR/$KEYWORDS_FILE"
    if [ "$FORCE_KEYWORDS" -eq 0 ] && [ -s "$kw" ]; then
        info "Keeping existing keywords file: $kw"
        return 0
    fi
    local tmp="$MODEL_DIR/.$KEYWORDS_FILE.tmp.$$"
    if ! printf '%s\n' "$KEYWORDS_CONTENT" > "$tmp"; then
        rm -f -- "$tmp"
        die "failed to write $tmp"
    fi
    chmod 0644 -- "$tmp" 2>/dev/null || true
    if ! mv -f -- "$tmp" "$kw"; then
        rm -f -- "$tmp"
        die "failed to install $kw"
    fi
    ok "Wrote default keywords file: $kw (4 'Hey Xiryuu' variants)"
}

# ---------------------------------------------------------------------------
# Python virtualenv
# ---------------------------------------------------------------------------
venv_base_works() {
    [ -x "$VENV_DIR/bin/python" ] \
        && "$VENV_DIR/bin/python" -c 'import sherpa_onnx, numpy' >/dev/null 2>&1
}

venv_works() {
    [ -x "$VENV_DIR/bin/python" ] \
        && "$VENV_DIR/bin/python" -c 'import sherpa_onnx, numpy, onnxruntime' >/dev/null 2>&1
}

# Install one or more pip packages into an existing venv (uv preferred, pip
# fallback).  Used both for fresh venvs and for adding onnxruntime to a venv
# created by an older run of this script.
venv_pip_install() {
    local py="$VENV_DIR/bin/python"
    [ -x "$py" ] || { warn "virtualenv interpreter not found at $py"; return 1; }
    if command -v uv >/dev/null 2>&1; then
        info "Installing $* with uv ..."
        if uv pip install --python "$py" "$@"; then
            return 0
        fi
        warn "uv pip install failed; trying python3 -m pip ..."
    fi
    if ! "$py" -m pip --version >/dev/null 2>&1; then
        warn "pip is not available inside $VENV_DIR"
        return 1
    fi
    info "Installing $* with pip ..."
    "$py" -m pip install "$@"
}

ensure_onnxruntime() {
    "$VENV_DIR/bin/python" -c 'import onnxruntime' >/dev/null 2>&1 && return 0
    log "Adding onnxruntime to existing virtualenv $VENV_DIR ..."
    if ! venv_pip_install onnxruntime; then
        die "could not install onnxruntime into $VENV_DIR. Check network access to PyPI and re-run, or delete the venv and run again."
    fi
    "$VENV_DIR/bin/python" -c 'import onnxruntime' >/dev/null 2>&1 \
        || die "onnxruntime is still not importable in $VENV_DIR after installation"
    ok "Installed onnxruntime in $VENV_DIR"
}

install_venv_with_uv() {
    command -v uv >/dev/null 2>&1 || return 1
    if [ -e "$VENV_DIR" ]; then
        if [ -f "$VENV_DIR/pyvenv.cfg" ]; then
            # A previous virtualenv exists but is incomplete/broken (its
            # interpreter no longer imports sherpa-onnx/numpy).  Rebuild it
            # cleanly with --clear; pyvenv.cfg proves it is ours to replace.
            info "Existing virtualenv at $VENV_DIR is incomplete; rebuilding with uv ..."
            if ! uv venv --python python3 --clear "$VENV_DIR"; then
                warn "uv venv --clear failed"
                return 1
            fi
        else
            # Never let uv wipe a directory that is not a virtualenv; the
            # python3 -m venv fallback populates it without deleting files.
            warn "$VENV_DIR exists but is not a virtualenv; skipping uv to avoid deleting files"
            return 1
        fi
    else
        info "Creating virtualenv with uv at $VENV_DIR ..."
        if ! uv venv --python python3 "$VENV_DIR"; then
            warn "uv venv failed"
            return 1
        fi
    fi
    info "Installing sherpa-onnx, numpy and onnxruntime with uv ..."
    if ! uv pip install --python "$VENV_DIR/bin/python" sherpa-onnx numpy onnxruntime; then
        warn "uv pip install failed"
        return 1
    fi
    return 0
}

install_venv_with_pip() {
    command -v python3 >/dev/null 2>&1 || { warn "python3 was not found on PATH"; return 1; }
    info "Creating virtualenv with python3 -m venv at $VENV_DIR ..."
    if ! python3 -m venv "$VENV_DIR"; then
        warn "python3 -m venv failed (on Debian/Ubuntu install the python3-venv package)"
        return 1
    fi
    # Use "<venv>/bin/python -m pip" rather than the bare pip script: it keeps
    # working when the venv path contains spaces (shebangs cannot) and gives a
    # clearer error when ensurepip/python3-venv is missing.
    local py="$VENV_DIR/bin/python"
    if [ ! -x "$py" ]; then
        warn "the new virtualenv has no interpreter at $py"
        return 1
    fi
    if ! "$py" -m pip --version >/dev/null 2>&1; then
        warn "pip is not available inside the new virtualenv (on Debian/Ubuntu install python3-venv / python3-pip)"
        return 1
    fi
    "$py" -m pip install --quiet --upgrade pip >/dev/null 2>&1 || true
    info "Installing sherpa-onnx, numpy and onnxruntime with pip ..."
    if ! "$py" -m pip install sherpa-onnx numpy onnxruntime; then
        warn "pip install sherpa-onnx numpy onnxruntime failed"
        return 1
    fi
    return 0
}

setup_venv() {
    [ -f "$HELPER" ] \
        || die "helper script not found at $HELPER; keep setup-wake-kws.sh next to wake_kws.py"
    if ! mkdir -p -- "$(dirname -- "$VENV_DIR")"; then
        die "cannot create the parent directory for $VENV_DIR"
    fi

    if venv_works; then
        ok "Reusing existing virtualenv at $VENV_DIR (sherpa-onnx + numpy + onnxruntime already importable)"
    elif venv_base_works; then
        # Older venv from before the custom wake-word trainer: keep it and
        # only add onnxruntime.
        ensure_onnxruntime
    else
        log "Creating Python virtualenv for the wake-word helpers ..."
        if command -v uv >/dev/null 2>&1; then
            if ! install_venv_with_uv; then
                warn "uv-based install failed; falling back to python3 -m venv + pip"
                install_venv_with_pip || die "could not install sherpa-onnx + numpy + onnxruntime into $VENV_DIR (tried uv, then python3 -m venv + pip). Check network access to PyPI, or install 'uv' / Python 3.11+ with venv support and re-run. Use --no-venv to skip the Python step."
            fi
        else
            install_venv_with_pip || die "could not install sherpa-onnx + numpy + onnxruntime into $VENV_DIR (python3 -m venv + pip failed). Install Python 3.11+ with venv and pip support (on Debian/Ubuntu: python3-venv python3-pip), or install 'uv' and re-run. Use --no-venv to skip the Python step."
        fi
        venv_works \
            || die "virtualenv at $VENV_DIR was created but 'import sherpa_onnx, numpy, onnxruntime' still fails; check the install output above. Use --no-venv to skip the Python step."
        ok "Installed sherpa-onnx + numpy + onnxruntime in $VENV_DIR"
    fi

    PY="$VENV_DIR/bin/python"
    [ -x "$PY" ] || die "virtualenv interpreter not found at $PY"
    local versions
    versions="$("$PY" -c 'import numpy, onnxruntime, sherpa_onnx; print("sherpa-onnx %s, numpy %s, onnxruntime %s" % (getattr(sherpa_onnx, "__version__", "?"), numpy.__version__, onnxruntime.__version__))' 2>/dev/null || true)"
    [ -n "$versions" ] && ok "Python packages: $versions"
    return 0
}

# ---------------------------------------------------------------------------
# Helper self-check
# ---------------------------------------------------------------------------
verify_helper() {
    [ -f "$HELPER" ] || die "helper script not found at $HELPER"
    local py="${PY:-$VENV_DIR/bin/python}"
    [ -x "$py" ] || die "virtualenv interpreter not found at $py"

    log "Verifying wake-word helper ..."
    if ! "$py" "$HELPER" --help >/dev/null 2>&1; then
        die "helper --help failed; run: $py $HELPER --help"
    fi
    ok "Helper --help works"

    make_tmp_dir
    local silence="$TMP_DIR/silence-16k.wav"
    local helper_err="$TMP_DIR/helper-check.err"
    if ! "$py" - "$silence" <<'PYEOF'
import sys
import wave

with wave.open(sys.argv[1], "wb") as wav:
    wav.setnchannels(1)
    wav.setsampwidth(2)
    wav.setframerate(16000)
    wav.writeframes(b"\x00\x00" * 8000)  # 0.5 s of silence
PYEOF
    then
        die "could not create a silence WAV for the helper self-check"
    fi

    local out
    if ! out="$("$py" "$HELPER" --test-wav "$silence" \
            --model-dir "$MODEL_DIR" \
            --keywords "$MODEL_DIR/$KEYWORDS_FILE" 2>"$helper_err")"; then
        warn "helper self-check command failed:"
        printf '  %s %s --test-wav %s --model-dir %s --keywords %s\n' \
            "$py" "$HELPER" "$silence" "$MODEL_DIR" "$MODEL_DIR/$KEYWORDS_FILE" >&2
        if [ -s "$helper_err" ]; then
            sed 's/^/  | /' "$helper_err" >&2
        fi
        die "wake-word helper self-check failed (see error above)"
    fi
    case "$out" in
        "WAV $silence 0 "|"WAV $silence 0")
            ok "Helper self-check passed: model loaded, silence scanned, 0 detections"
            ;;
        *)
            warn "unexpected helper self-check output: $out"
            if [ -s "$helper_err" ]; then
                sed 's/^/  | /' "$helper_err" >&2
            fi
            die "wake-word helper self-check produced unexpected output (expected 'WAV $silence 0 ')"
            ;;
    esac

    # --- openWakeWord feature models + custom wake helper ---
    log "Verifying openWakeWord feature models and custom wake helper ..."
    local feat_out
    if ! feat_out="$("$py" - "$SCRIPT_DIR" "$FEATURE_DIR" <<'PYCHK'
import sys

import numpy as np

script_dir, feature_dir = sys.argv[1], sys.argv[2]
sys.path.insert(0, script_dir)
import wake_common as wc

models = wc.FeatureModels(feature_dir, ncpu=1)
emb = models.extract_embeddings(np.zeros(16000, dtype=np.int16))  # 1.0 s silence
assert emb.shape == (3, 96), f"unexpected embedding shape {emb.shape}"
print(f"feature models ok: {emb.shape[0]}x{emb.shape[1]} embeddings from 1.0 s silence")
PYCHK
)"; then
        die "feature-model self-check failed (feature dir: $FEATURE_DIR); verify that $FEATURE_DIR contains melspectrogram.onnx and embedding_model.onnx and that onnxruntime is importable in $py"
    fi
    ok "$feat_out"

    if [ -f "$CUSTOM_HELPER" ]; then
        if ! "$py" "$CUSTOM_HELPER" --help >/dev/null 2>&1; then
            die "wake_custom.py --help failed; run: $py $CUSTOM_HELPER --help"
        fi
        ok "wake_custom.py --help works"
    else
        warn "wake_custom.py not found next to setup-wake-kws.sh; skipping its --help check"
    fi
    return 0
}

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------
main() {
    log "Xyrion wake-word setup (sherpa-onnx KWS + custom model stack)"
    info "data dir:    $DEST"
    info "model dir:   $MODEL_DIR"
    info "feature dir: $FEATURE_DIR"
    if [ "$INSTALL_VENV" -eq 1 ]; then
        info "venv:        $VENV_DIR"
    else
        info "venv:        skipped (--no-venv)"
    fi

    local d
    for d in "$MODEL_DIR" "$FEATURE_DIR" "$CUSTOM_DIR" "$TRAIN_DIR"; do
        if ! mkdir -p -- "$d"; then
            die "cannot create directory $d"
        fi
    done
    ok "Data directories ready: $CUSTOM_DIR, $TRAIN_DIR"

    install_model
    install_feature_models
    install_keywords

    if [ "$INSTALL_VENV" -eq 1 ]; then
        setup_venv
        verify_helper
    else
        warn "Skipping Python venv and helper verification (--no-venv)"
    fi

    echo
    log "Wake-word setup complete"
    ok "KWS model dir:      $MODEL_DIR"
    ok "Keywords:           $MODEL_DIR/$KEYWORDS_FILE"
    ok "Feature models:     $FEATURE_DIR"
    ok "Custom model dir:   $CUSTOM_DIR (train with scripts/wake_train.py)"
    ok "Training sessions:  $TRAIN_DIR"
    if [ "$INSTALL_VENV" -eq 1 ]; then
        ok "Python:             $PY"
        ok "KWS helper:         $HELPER"
        [ -f "$CUSTOM_HELPER" ] && ok "Custom helper:      $CUSTOM_HELPER"
        echo
        info "Run the KWS helper:"
        printf '  "%s" "%s" --model-dir "%s" --keywords "%s"\n' \
            "$PY" "$HELPER" "$MODEL_DIR" "$MODEL_DIR/$KEYWORDS_FILE"
        info "Run the custom wake-word helper:"
        printf '  "%s" "%s" --model-dir "%s" --feature-dir "%s"\n' \
            "$PY" "$CUSTOM_HELPER" "$CUSTOM_DIR" "$FEATURE_DIR"
        info "Train a custom model (writes <dest>/models/wake-custom):"
        printf '  "%s" "%s/wake_train.py" --session-dir "%s/<session>" --out-dir "%s" --feature-dir "%s" --phrase "Hei Xyrion"\n' \
            "$PY" "$SCRIPT_DIR" "$TRAIN_DIR" "$CUSTOM_DIR" "$FEATURE_DIR"
        info "Try WAV files with the custom helper:"
        printf '  "%s" "%s" --test-wav <file.wav> [...] --model-dir "%s" --feature-dir "%s"\n' \
            "$PY" "$CUSTOM_HELPER" "$CUSTOM_DIR" "$FEATURE_DIR"
    else
        info "Python:             skipped (--no-venv)"
        ok "KWS helper:         $HELPER"
        [ -f "$CUSTOM_HELPER" ] && ok "Custom helper:      $CUSTOM_HELPER"
        echo
        info "Re-run without --no-venv to create the virtualenv and verify the helpers."
    fi
}

main "$@"
