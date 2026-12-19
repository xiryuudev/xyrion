#!/usr/bin/env python3
"""Xyrion wake-word helper (sherpa-onnx KeywordSpotter).

Spawned by Xyrion as a long-lived child process (or run by hand for testing).
It loads a streaming KWS model and listens on stdin for binary PCM frames,
announcing keyword hits on stdout.  Both modes share the model/keyword options:

    wake_kws.py --model-dir DIR --keywords FILE [--threshold 0.20] [--debug]
    wake_kws.py --test-wav FILE [FILE ...] --model-dir DIR --keywords FILE [...]

Runtime protocol (no --test-wav)
--------------------------------
stdout carries protocol lines only, each terminated by "\\n" and flushed
immediately:

    READY                     the model and keywords are loaded; it is now
                              safe to send audio frames
    DETECTED <label>          a keyword was spotted; <label> is the @LABEL
                              from the keywords file (e.g. HEY_XIRYUU)

stdin carries a stream of *frames*, each a 4-byte little-endian unsigned
length followed by that many payload bytes:

    +------------------+------------------------------+
    | u32le length     | `length` bytes of PCM        |
    +------------------+------------------------------+

  * `length == 0` is a reset marker: in-flight audio is discarded and a fresh
    decoder stream is created (no reply is written).  Use it between
    utterances or when the wake phrase changes.
  * `0 < length <= 1600000` and even: little-endian signed 16-bit mono PCM at
    16 kHz.  It is normalized by /32768.0 and fed to the spotter.  One frame
    holds at most 50 s of audio (1600000 bytes = 800000 samples).
  * any other length, or a truncated frame, is a protocol error: a message is
    written to stderr and the helper exits nonzero.
  * EOF at a frame boundary is a clean shutdown: any audio still buffered in
    the decoder is flushed (so a keyword ending right at the boundary is still
    reported), the helper exits 0.

All human-readable logging, including `--debug`, goes to stderr so stdout
stays strictly machine-parseable.  Exit codes: 0 success/clean EOF; 1 setup or
model-load failure; 2 malformed frame/protocol error; 130 interrupted.

--test-wav mode
---------------
Reads each WAV file (8/16/32-bit PCM, any sample rate; multichannel is mixed
to mono), feeds it in ~80 ms chunks at the file's own rate (sherpa resamples
internally), appends 0.66 s of silence so a trailing keyword can fire, and
prints one line per successfully read file:

    WAV <path> <count> <label1,label2,...>

`count` is the number of detections in that file (0 is normal for negatives)
and labels are comma-separated in detection order (empty when count is 0).
The file path is echoed exactly as given on the command line.  The helper
exits 0 when every file could be read, nonzero otherwise; unreadable files are
reported on stderr and skipped.

Only `sherpa_onnx` and `numpy` are needed beyond the standard library.
`scripts/setup-wake-kws.sh` downloads the KWS model and creates a dedicated
virtualenv with both packages.  The model files are resolved inside
`--model-dir` by their fixed names:

    encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx
    decoder-epoch-13-avg-2-chunk-8-left-64.onnx
    joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx
    tokens.txt

`--keywords` defaults to `<model-dir>/keywords.txt`.
"""

from __future__ import annotations

import argparse
import math
import os
import struct
import sys
import wave
from pathlib import Path
from typing import List, Optional, Sequence, Tuple

try:
    import numpy as np
    import sherpa_onnx
except ImportError as exc:  # pragma: no cover - depends on the venv
    raise SystemExit(
        "wake_kws: error: the 'sherpa_onnx' and 'numpy' Python packages are not "
        f"importable ({exc}). Run scripts/setup-wake-kws.sh or invoke the helper "
        "with the wake-word venv's Python."
    )


# ── Constants ────────────────────────────────────────────────────────────────
SAMPLE_RATE = 16000
MAX_FRAME_BYTES = 1_600_000  # 800000 i16 samples = 50 s at 16 kHz
RUNTIME_CHUNK_SAMPLES = 1280  # 80 ms at 16 kHz (matches the Rust mic framing)
TRAILING_SILENCE_SECONDS = 0.66
DEFAULT_THRESHOLD = 0.20
KEYWORDS_FILE = "keywords.txt"
DEFAULT_MODEL_SUBDIR = ("xyrion", "models", "kws")
MODEL_FILES = {
    "encoder": "encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
    "decoder": "decoder-epoch-13-avg-2-chunk-8-left-64.onnx",
    "joiner": "joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx",
    "tokens": "tokens.txt",
}


class SetupError(Exception):
    """A configuration/model/IO problem worth a clean message and exit 1."""


# ── Small output helpers ─────────────────────────────────────────────────────
def _err(message: str) -> None:
    print(f"wake_kws: error: {message}", file=sys.stderr, flush=True)


def _log(debug: bool, message: str) -> None:
    if debug:
        print(f"wake_kws: {message}", file=sys.stderr, flush=True)


def default_model_dir() -> Path:
    """~/.local/share/xyrion/models/kws, honoring XDG_DATA_HOME."""
    xdg = os.environ.get("XDG_DATA_HOME", "").strip()
    base = Path(xdg).expanduser() if xdg else Path.home() / ".local" / "share"
    return base.joinpath(*DEFAULT_MODEL_SUBDIR)


# ── CLI ──────────────────────────────────────────────────────────────────────
_EPILOG = """\
Runtime mode (default): loads the model, prints READY, then reads binary frames
from stdin and prints DETECTED <label> lines on stdout.  See the module
docstring for the exact frame format and reset/EOF semantics.

Examples:
  wake_kws.py --model-dir ~/.local/share/xyrion/models/kws \\
              --keywords ~/.local/share/xyrion/models/kws/keywords.txt
  wake_kws.py --test-wav wake.wav negative.wav --model-dir ~/.local/share/xyrion/models/kws
"""


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="wake_kws.py",
        description="Streaming wake-word spotter for Xyrion (sherpa-onnx KeywordSpotter).",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=_EPILOG,
    )
    parser.add_argument(
        "--model-dir",
        default=str(default_model_dir()),
        metavar="DIR",
        help="directory holding the KWS model files (default: %(default)s)",
    )
    parser.add_argument(
        "--keywords",
        default=None,
        metavar="FILE",
        help="sherpa keywords file (default: <model-dir>/%s)" % KEYWORDS_FILE,
    )
    parser.add_argument(
        "--threshold",
        type=float,
        default=DEFAULT_THRESHOLD,
        metavar="X",
        help="keywords_threshold in (0, 1]; lower is more sensitive (default: %(default)s)",
    )
    parser.add_argument(
        "--debug",
        action="store_true",
        help="write diagnostics to stderr (stdout stays protocol-only)",
    )
    parser.add_argument(
        "--test-wav",
        nargs="+",
        metavar="FILE",
        help="scan WAV file(s), print 'WAV <path> <count> <labels>', and exit "
        "instead of reading frames from stdin",
    )
    return parser


def resolve_paths(model_dir: Path, keywords: Path) -> dict:
    """Validate the model directory and keywords file; return resolved paths."""
    paths = {key: model_dir / name for key, name in MODEL_FILES.items()}
    missing = [
        str(p)
        for p in paths.values()
        if not p.is_file() or p.stat().st_size == 0
    ]
    if missing:
        raise SetupError(
            "missing or empty model file(s): "
            + ", ".join(missing)
            + ". Run scripts/setup-wake-kws.sh or pass --model-dir."
        )
    if not keywords.is_file():
        raise SetupError(
            f"keywords file not found: {keywords}. "
            "Run scripts/setup-wake-kws.sh or pass --keywords."
        )
    if keywords.stat().st_size == 0:
        raise SetupError(f"keywords file is empty: {keywords}")
    paths["keywords"] = keywords
    return paths


def build_spotter(paths: dict, threshold: float):
    """Load the streaming keyword spotter.  Raises SetupError on failure."""
    try:
        return sherpa_onnx.KeywordSpotter(
            tokens=str(paths["tokens"]),
            encoder=str(paths["encoder"]),
            decoder=str(paths["decoder"]),
            joiner=str(paths["joiner"]),
            num_threads=1,
            max_active_paths=4,
            keywords_file=str(paths["keywords"]),
            keywords_score=1.0,
            keywords_threshold=float(threshold),
            num_trailing_blanks=1,
            provider="cpu",
        )
    except Exception as exc:  # noqa: BLE001 - report any loader failure cleanly
        raise SetupError(f"failed to load the KeywordSpotter model: {exc}") from exc


# ── Decoding helpers ─────────────────────────────────────────────────────────
def _result_label(result) -> str:
    """Normalize a KeywordSpotter result to a plain label string.

    sherpa-onnx 2.x returns a str (e.g. "HEY_XIRYUU"); newer/older bindings
    may return an object with a `.keyword` attribute.  Handle both.
    """
    if not result:
        return ""
    if isinstance(result, str):
        return result.strip()
    keyword = getattr(result, "keyword", None)
    if keyword is not None:
        return str(keyword).strip()
    return str(result).strip()


def _decode_ready(spotter, stream) -> List[str]:
    """Decode every ready chunk on `stream` and return detected labels.

    The stream is reset right after each detection, matching sherpa-onnx's
    documented KeywordSpotter usage so a second utterance can still fire.
    """
    labels: List[str] = []
    while spotter.is_ready(stream):
        spotter.decode_stream(stream)
        label = _result_label(spotter.get_result(stream))
        if label:
            labels.append(label)
            spotter.reset_stream(stream)
    return labels


def _read_exact(stream, count: int) -> bytes:
    """Read up to `count` bytes from a binary pipe, looping over short reads."""
    chunks: List[bytes] = []
    remaining = count
    while remaining > 0:
        chunk = stream.read(remaining)
        if not chunk:
            break
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


# ── Runtime mode (stdin frames -> stdout detections) ─────────────────────────
def run_protocol(spotter, debug: bool = False) -> int:
    """Run the persistent stdin/stdout frame protocol.  Returns exit code."""
    stdin = sys.stdin.buffer
    stream = spotter.create_stream()
    frames = 0
    samples = 0
    detections = 0

    # Only now, with the model loaded, tell the parent it may send audio.
    sys.stdout.write("READY\n")
    sys.stdout.flush()
    _log(debug, "READY sent; waiting for PCM frames on stdin")

    while True:
        header = _read_exact(stdin, 4)
        if not header:
            # Clean EOF at a frame boundary.  Flush whatever audio is still
            # buffered in the decoder so a keyword ending right at the stream
            # boundary is not lost, then exit 0.
            stream.input_finished()
            for label in _decode_ready(spotter, stream):
                print(f"DETECTED {label}", flush=True)
                detections += 1
                _log(debug, f"detection #{detections}: {label} flushed at EOF")
            _log(
                debug,
                f"stdin EOF after {frames} frame(s), {samples} sample(s), "
                f"{detections} detection(s); exiting 0",
            )
            return 0

        if len(header) != 4:
            _err(
                f"truncated frame header: got {len(header)} of 4 bytes; exiting"
            )
            return 2

        (length,) = struct.unpack("<I", header)

        if length == 0:
            # Reset marker: start a fresh decoder stream, drop in-flight audio.
            stream = spotter.create_stream()
            _log(debug, f"reset: fresh decoder stream (after {frames} frame(s))")
            continue

        if length > MAX_FRAME_BYTES:
            _err(
                f"invalid frame length {length}: maximum is {MAX_FRAME_BYTES} "
                f"bytes ({MAX_FRAME_BYTES // 2} samples); exiting"
            )
            return 2

        if length % 2 != 0:
            _err(
                f"invalid frame length {length}: must be even (16-bit PCM); exiting"
            )
            return 2

        payload = _read_exact(stdin, length)
        if len(payload) != length:
            _err(
                f"truncated frame payload: expected {length} bytes, "
                f"got {len(payload)}; exiting"
            )
            return 2

        frames += 1
        samples += length // 2

        # Little-endian signed 16-bit PCM -> float32 in [-1, 1).
        pcm = np.frombuffer(payload, dtype="<i2").astype(np.float32)
        pcm *= 1.0 / 32768.0
        stream.accept_waveform(SAMPLE_RATE, pcm)

        for label in _decode_ready(spotter, stream):
            print(f"DETECTED {label}", flush=True)
            detections += 1
            _log(
                debug,
                f"detection #{detections}: {label} after {frames} frame(s) / "
                f"{samples / SAMPLE_RATE:.2f} s",
            )


# ── --test-wav mode ──────────────────────────────────────────────────────────
def read_wave(path: Path) -> Tuple[np.ndarray, int]:
    """Read a WAV file into (float32 mono samples in [-1, 1], sample rate)."""
    with wave.open(str(path), "rb") as wav:
        channels = wav.getnchannels()
        sample_width = wav.getsampwidth()
        rate = wav.getframerate()
        frame_count = wav.getnframes()
        raw = wav.readframes(frame_count)
    if rate <= 0:
        raise ValueError(f"invalid sample rate {rate}")
    if sample_width == 2:
        pcm = np.frombuffer(raw, dtype="<i2").astype(np.float32) / 32768.0
    elif sample_width == 1:
        pcm = (np.frombuffer(raw, dtype=np.uint8).astype(np.float32) - 128.0) / 128.0
    elif sample_width == 4:
        pcm = np.frombuffer(raw, dtype="<i4").astype(np.float32) / 2147483648.0
    else:
        raise ValueError(
            f"unsupported sample width {sample_width * 8}-bit (need 8/16/32-bit PCM)"
        )
    if channels > 1:
        usable = (len(pcm) // channels) * channels
        pcm = pcm[:usable].reshape(-1, channels).mean(axis=1, dtype=np.float32)
    return pcm, rate


def scan_wav(spotter, samples: np.ndarray, rate: int) -> List[str]:
    """Feed one waveform through a fresh stream and return detected labels.

    Audio is fed in ~80 ms chunks at the file's native rate (sherpa resamples
    internally, exactly like the runtime 16 kHz stream), followed by 0.66 s of
    silence and input_finished(), matching the reference KeywordSpotter usage.
    """
    stream = spotter.create_stream()
    hits: List[str] = []
    chunk = max(1, int(round(rate * RUNTIME_CHUNK_SAMPLES / SAMPLE_RATE)))

    def feed(block: np.ndarray) -> None:
        for start in range(0, len(block), chunk):
            stream.accept_waveform(rate, block[start : start + chunk])
            hits.extend(_decode_ready(spotter, stream))

    feed(samples)
    feed(np.zeros(int(TRAILING_SILENCE_SECONDS * rate), dtype=np.float32))
    stream.input_finished()
    hits.extend(_decode_ready(spotter, stream))
    return hits


def run_test_wav(
    spotter, files: Sequence[str], threshold: float, debug: bool = False
) -> int:
    """Scan WAV files, print one `WAV <path> <count> <labels>` line each."""
    _log(debug, f"scanning {len(files)} WAV file(s) at threshold {threshold:g}")
    failures = 0
    for given in files:
        path = Path(given).expanduser()
        try:
            samples, rate = read_wave(path)
        except Exception as exc:  # noqa: BLE001 - report each bad file, keep going
            _err(f"cannot read WAV {given}: {exc}")
            failures += 1
            continue
        hits = scan_wav(spotter, samples, rate)
        # Echo the path exactly as the caller wrote it so output is easy to
        # correlate with the command line / test harness.
        print(f"WAV {given} {len(hits)} {','.join(hits)}", flush=True)
        _log(
            debug,
            f"{given}: {rate} Hz, {len(samples) / rate:.2f} s, "
            f"threshold {threshold:g}, {len(hits)} detection(s): {hits}",
        )
    return 1 if failures else 0


# ── Entry point ──────────────────────────────────────────────────────────────
def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    model_dir = Path(args.model_dir).expanduser()
    keywords = (
        Path(args.keywords).expanduser()
        if args.keywords
        else model_dir / KEYWORDS_FILE
    )
    if not math.isfinite(args.threshold) or not (0.0 < args.threshold <= 1.0):
        parser.error(
            f"--threshold must be a finite number in (0, 1], got {args.threshold!r}"
        )

    debug = bool(args.debug)
    try:
        paths = resolve_paths(model_dir, keywords)
        _log(debug, f"model dir: {model_dir}")
        _log(debug, f"encoder:   {paths['encoder']}")
        _log(debug, f"decoder:   {paths['decoder']}")
        _log(debug, f"joiner:    {paths['joiner']}")
        _log(debug, f"tokens:    {paths['tokens']}")
        _log(debug, f"keywords:  {keywords}")
        _log(debug, f"threshold: {args.threshold:g}")
        spotter = build_spotter(paths, args.threshold)
        _log(debug, "keyword spotter loaded")
        if args.test_wav:
            return run_test_wav(
                spotter, args.test_wav, args.threshold, debug=debug
            )
        return run_protocol(spotter, debug=debug)
    except SetupError as exc:
        _err(str(exc))
        return 1
    except BrokenPipeError:
        # The parent closed our stdout pipe (probably shutting down).  Point
        # stdout at /dev/null so interpreter shutdown does not spout a
        # "Exception ignored ... BrokenPipeError" traceback, and exit quietly.
        try:
            devnull = os.open(os.devnull, os.O_WRONLY)
            os.dup2(devnull, sys.stdout.fileno())
            os.close(devnull)
        except OSError:
            pass
        return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
