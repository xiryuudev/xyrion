#!/usr/bin/env python3
"""Xyrion custom wake-word runtime helper.

Spawned by Xyrion as a long-lived child process (or run by hand for testing).
It loads the personal wake model trained by ``wake_train.py`` (``model.json``)
plus the two openWakeWord feature ONNX models, listens on stdin for binary PCM
frames and announces wake-phrase hits on stdout.  It is a drop-in protocol
replacement for ``wake_kws.py`` (sherpa-onnx KeywordSpotter):

    wake_custom.py --model-dir DIR [--feature-dir DIR] [--threshold X] [--debug]
    wake_custom.py --test-wav FILE [FILE ...] --model-dir DIR [--feature-dir DIR]
                   [--threshold X] [--debug]

Runtime protocol (no --test-wav)
--------------------------------
stdout carries protocol lines only, each terminated by "\\n" and flushed
immediately:

    READY                     the model + feature extractors are loaded; it is
                              now safe to send audio frames
    DETECTED WAKE <score> <window_rms> <energy_gate_ok>
                              v0.10: detected; score (3 dp), trailing 2 s window
                              RMS (3 dp), energy-gate ok flag (0/1). Old clients
                              reading the "DETECTED WAKE" prefix stay compatible.

stdin carries a stream of *frames*, each a 4-byte little-endian unsigned
length followed by that many payload bytes:

    +------------------+------------------------------+
    | u32le length     | `length` bytes of PCM        |
    +------------------+------------------------------+

  * `length == 0` is a reset marker: in-flight audio + feature state are
    discarded and a fresh stream starts (no reply is written).  Use it between
    utterances or when the wake phrase changes.
  * `0 < length <= 1600000` and even: little-endian signed 16-bit mono PCM at
    16 kHz.  One frame holds at most 50 s of audio (1600000 bytes = 800000
    samples).  Any frame size is fine; audio is processed internally in 80 ms
    (1280-sample) chunks exactly like the openWakeWord streaming features.
  * any other length, or a truncated frame, is a protocol error: a message is
    written to stderr and the helper exits 2.
  * EOF at a frame boundary is a clean shutdown: the helper exits 0.

Detection: every completed 80 ms chunk adds one 96-dim embedding frame to a
16-frame context window; the window is scored with the logistic-regression
model (sigmoid).  The first 24 chunks of a stream (2.0 s) are a warm-up: their
windows contain openWakeWord's initial mel-buffer padding and were measured to
false-trigger (0.8-0.9 on known negatives), so they are not scored.  The first
scored window is chunk 25 (audio 0.0-1.96 s); it is exactly the feature vector
``wake_train.py`` trains and evaluates on (row 0 of
``FeatureModels.streaming_windows``), so runtime scores match the trainer's
per-clip scores and ``--test-wav SCORE`` to ~1e-6.  When the score reaches the
threshold a ``DETECTED WAKE`` line is printed, the feature state is reset (a new
hit needs a fresh context and a new 2 s warm-up) and a ~0.8 s audio-time
cooldown starts.  The first possible hit is therefore ~2 s after audio starts
(or after a reset).

All human-readable logging, including `--debug`, goes to stderr so stdout
stays strictly machine-parseable.  Exit codes: 0 success/clean EOF; 1 setup or
model-load failure; 2 malformed frame/protocol error; 130 interrupted.

--test-wav mode
---------------
Reads each WAV file (8/16/24/32-bit PCM, any sample rate; multichannel mixed to
mono, resampled to 16 kHz), streams it through the same feature pipeline in
80 ms chunks, appends 1.5 s of silence so a phrase ending near the file boundary
is still covered, skips the 24 warm-up chunks, and prints per successfully read
file:

    WAV <path> <count> WAKE[,WAKE...]
    SCORE <max_score>

`count` is the number of runtime detections and the path is echoed exactly as
given.  `SCORE` is the maximum raw model score over the continuous stream (no
reset, same trailing silence, same warm-up skip) in 6 decimals; it is the same
per-clip score the trainer uses for threshold evaluation.  `count` uses the same
v0.10 detection policy as the runtime: `score >= threshold` AND (`noise_gate`
false OR `score >= threshold + gate_policy.bypass_margin` OR energy gate ok,
where for a model with `gate_policy` the energy gate is `window_rms >=
gate_policy.min_window_rms`; old models without `gate_policy` keep the legacy
energy gate as before).  `noise_gate=false` is only written by the trainer when
fan/media/hard-negative raw scores are safely below threshold; `--threshold`
overrides below the model's `fan_raw_max`/`fan_raw_max_aug` force the gate ON.  A reset+cooldown detector only
runs when `SCORE` crosses the threshold.  The helper exits 0 when every file
could be read, nonzero otherwise; unreadable files are reported on stderr and
skipped.

Model / feature files
---------------------
--model-dir holds ``model.json`` (default: ``<data>/models/wake-custom``).
--feature-dir holds ``melspectrogram.onnx`` and ``embedding_model.onnx``; when
omitted, the helper looks in --model-dir, then ``<model-dir>/../wake-oww``,
then the default ``<data>/models/wake-oww``.  ``scripts/setup-wake-kws.sh``
installs onnxruntime into the wake venv and downloads the feature models.

Only the standard library, ``numpy`` and ``onnxruntime`` are needed.
"""

from __future__ import annotations

import argparse
import math
import os
import struct
import sys
from pathlib import Path
from typing import List, Optional, Sequence

# Make `import wake_common` work no matter where the script is invoked from
# (Xyrion materializes all three helpers side by side in <data>/tools/).
sys.path.insert(0, str(Path(__file__).resolve().parent))

# Import wake_common first: it pins BLAS to one thread before numpy loads.
import wake_common as wc

import numpy as np

SAMPLE_RATE = wc.SAMPLE_RATE
MAX_FRAME_BYTES = 1_600_000  # 800000 i16 samples = 50 s at 16 kHz


# ── Small output helpers ─────────────────────────────────────────────────────
def _err(message: str) -> None:
    print(f"wake_custom: error: {message}", file=sys.stderr, flush=True)


def _log(debug: bool, message: str) -> None:
    if debug:
        print(f"wake_custom: {message}", file=sys.stderr, flush=True)


# ── CLI ──────────────────────────────────────────────────────────────────────
_EPILOG = """\
Runtime mode (default): loads model.json + feature models, prints READY, then
reads binary frames from stdin and prints DETECTED WAKE lines on stdout.  See
the module docstring for the exact frame format and reset/EOF semantics.

Examples:
  wake_custom.py --model-dir ~/.local/share/xyrion/models/wake-custom \\
                 --feature-dir ~/.local/share/xyrion/models/wake-oww
  wake_custom.py --test-wav wake.wav negative.wav \\
                 --model-dir ~/.local/share/xyrion/models/wake-custom
"""


class _Parser(argparse.ArgumentParser):
    """ArgumentParser that reports errors as a single clean line (exit 2)."""

    def error(self, message: str) -> None:  # type: ignore[override]
        self.print_usage(sys.stderr)
        print(f"wake_custom: error: {message}", file=sys.stderr, flush=True)
        raise SystemExit(2)


def build_parser() -> argparse.ArgumentParser:
    parser = _Parser(
        prog="wake_custom.py",
        description="Streaming custom wake-word helper for Xyrion "
        "(openWakeWord features + personal logistic-regression model).",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=_EPILOG,
    )
    parser.add_argument(
        "--model-dir",
        default=str(wc.default_custom_model_dir()),
        metavar="DIR",
        help="directory holding model.json (default: %(default)s)",
    )
    parser.add_argument(
        "--feature-dir",
        default=None,
        metavar="DIR",
        help="directory holding melspectrogram.onnx + embedding_model.onnx "
        "(default: try <model-dir>, <model-dir>/../wake-oww, then "
        "<data>/models/wake-oww)",
    )
    parser.add_argument(
        "--threshold",
        type=float,
        default=None,
        metavar="X",
        help="override the model's saved threshold, in (0, 1) "
        "(default: use model.json's threshold)",
    )
    parser.add_argument(
        "--debug",
        action="store_true",
        help="write diagnostics (including per-frame scores) to stderr; "
        "stdout stays protocol-only",
    )
    parser.add_argument(
        "--test-wav",
        nargs="+",
        metavar="FILE",
        help="scan WAV file(s), print 'WAV <path> <count> <labels>' + "
        "'SCORE <max>' lines, and exit instead of reading stdin frames",
    )
    return parser


# ── Setup ────────────────────────────────────────────────────────────────────
def resolve_paths(model_dir: Path, feature_dir: Optional[str]) -> dict:
    """Load + validate model.json and locate the feature models."""
    model = wc.load_model(model_dir)
    resolved_model_dir = Path(model_dir).expanduser()
    if resolved_model_dir.is_file():
        resolved_model_dir = resolved_model_dir.parent
    fd = wc.resolve_feature_dir(feature_dir=feature_dir, model_dir=resolved_model_dir)
    return {"model": model, "model_dir": resolved_model_dir, "feature_dir": fd}


def build_detector(
    paths: dict,
    threshold: Optional[float],
    debug: bool = False,
    on_score=None,
) -> wc.WakeDetector:
    """Create the feature model + scorer + detector (raises WakeError)."""
    scorer = wc.ModelScorer(paths["model"])
    models = wc.FeatureModels(paths["feature_dir"], ncpu=1, debug=debug)
    model = paths["model"]
    # Adaptive energy gate: model.json noise_gate=False only when the trainer
    # verified fan_raw_max_aug/media/hard-neg safely below threshold; older
    # models have no field and default to the safe gate ON.
    noise_gate = bool(model.get("noise_gate", True))
    policy = model.get("gate_policy")
    bypass_margin: Optional[float] = None
    min_window_rms: Optional[float] = None
    if isinstance(policy, dict) and policy.get("mode") == "high_conf_bypass":
        bypass_margin = float(policy.get("bypass_margin", 0.10))
        min_window_rms = float(policy.get("min_window_rms", 0.012))
    return wc.WakeDetector(
        models,
        scorer,
        threshold=threshold,
        noise_gate=noise_gate,
        bypass_margin=bypass_margin,
        min_window_rms=min_window_rms,
        on_score=on_score,
    )


# ── Runtime mode (stdin frames -> stdout detections) ─────────────────────────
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


def run_protocol(detector: wc.WakeDetector, debug: bool = False) -> int:
    """Run the persistent stdin/stdout frame protocol.  Returns exit code."""
    stdin = sys.stdin.buffer
    frames = 0
    chunks = 0
    samples = 0
    detections = 0

    # Only now, with model + feature extractors warm, tell the parent it may
    # send audio.
    sys.stdout.write("READY\n")
    sys.stdout.flush()
    _log(debug, "READY sent; waiting for PCM frames on stdin")

    while True:
        header = _read_exact(stdin, 4)
        if not header:
            # Clean EOF at a frame boundary.  A partial <80 ms chunk cannot
            # complete a feature window, so there is nothing left to flush.
            _log(
                debug,
                f"stdin EOF after {frames} frame(s), {chunks} chunk(s), "
                f"{samples} sample(s), {detections} detection(s); exiting 0",
            )
            return 0

        if len(header) != 4:
            _err(f"truncated frame header: got {len(header)} of 4 bytes; exiting")
            return 2

        (length,) = struct.unpack("<I", header)

        if length == 0:
            # Reset marker: discard in-flight audio and feature state.
            detector.reset()
            _log(debug, f"reset: fresh stream (after {frames} frame(s))")
            continue

        if length > MAX_FRAME_BYTES:
            _err(
                f"invalid frame length {length}: maximum is {MAX_FRAME_BYTES} "
                f"bytes ({MAX_FRAME_BYTES // 2} samples); exiting"
            )
            return 2

        if length % 2 != 0:
            _err(f"invalid frame length {length}: must be even (16-bit PCM); exiting")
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

        # Little-endian signed 16-bit PCM; the detector converts/buffers it.
        pcm = np.frombuffer(payload, dtype="<i2")
        events = detector.feed(pcm)
        chunks += len(events)
        for seen, score, detected in events:
            if detected:
                detections += 1
                meta = getattr(detector, "last_detection", None)
                if meta is not None:
                    d_score, d_rms, d_ok = meta
                else:
                    d_score = float(score)
                    d_rms = float(getattr(detector, "gate_window_rms", 0.0))
                    d_ok = bool(getattr(detector, "gate_allowed", True))
                # v0.10 protocol: DETECTED WAKE <score> <window_rms> <energy_gate_ok>
                # (old clients that only read the "DETECTED WAKE" prefix stay compatible).
                print(
                    f"DETECTED WAKE {d_score:.3f} {d_rms:.3f} {1 if d_ok else 0}",
                    flush=True,
                )
                _log(
                    debug,
                    f"detection #{detections}: score={d_score:.6f} rms={d_rms:.6f} "
                    f"energy_gate_ok={int(d_ok)} at {seen / SAMPLE_RATE:.2f} s "
                    f"({chunks} chunk(s) this stream); feature state reset, cooldown active",
                )


# ── --test-wav mode ──────────────────────────────────────────────────────────
def _continuous_max_score(
    models: wc.FeatureModels,
    scorer: wc.ModelScorer,
    pcm: np.ndarray,
    debug: bool = False,
    given: str = "",
) -> tuple:
    """Score every 80 ms chunk of a clip without resets; return (max, at_samples).

    This is the same continuous stream the runtime scores (with 1.5 s trailing
    silence, skipping the first WARMUP_CHUNKS padded windows); the first
    threshold crossing happens before any reset, so the maximum here is
    consistent with both the trainer's per-clip evaluation and the detection
    count derived from it.
    """
    sf = wc.StreamingFeatures(models, scorer.window_frames)
    audio = np.concatenate(
        (
            pcm,
            np.zeros(int(round(wc.TRAILING_SILENCE_SECONDS * SAMPLE_RATE)), dtype=np.int16),
        )
    )
    best = -1.0
    best_at = 0
    seen = 0
    chunk_no = 0
    for i in range(0, audio.size - wc.CHUNK_SAMPLES + 1, wc.CHUNK_SAMPLES):
        for window in sf.process(audio[i : i + wc.CHUNK_SAMPLES]):
            seen += wc.CHUNK_SAMPLES
            chunk_no += 1
            # Skip the padding-contaminated warm-up chunks 1..24 (same rule as
            # the runtime detector and the trainer's per-clip evaluation); chunk
            # 25 (2.0 s) is the first fully real window (= streaming_windows
            # row 0).
            if chunk_no < wc.WARMUP_CHUNKS:
                continue
            score = scorer.score(window)
            if debug:
                print(
                    f"wake_custom: {given}: t={seen / SAMPLE_RATE:5.2f}s score={score:.6f}",
                    file=sys.stderr,
                    flush=True,
                )
            if score > best:
                best = score
                best_at = seen
    return best, best_at


def run_test_wav(
    models: wc.FeatureModels,
    scorer: wc.ModelScorer,
    files: Sequence[str],
    threshold: Optional[float],
    noise_gate: bool = True,
    fan_raw_max: Optional[float] = None,
    fan_raw_max_aug: Optional[float] = None,
    bypass_margin: Optional[float] = None,
    min_window_rms: Optional[float] = None,
    debug: bool = False,
) -> int:
    """Scan WAV files, print `WAV <path> <count> <labels>` + `SCORE <max>`.

    ``SCORE`` is the maximum score over the continuous 80 ms stream (with 1.5 s
    trailing silence; no reset), i.e. the same per-clip score the trainer
    evaluates.  ``count`` is the number of runtime detections at the effective
    threshold (reset + 0.8 s cooldown after each hit); because the first hit is
    the first threshold crossing of that same stream, ``count > 0`` exactly
    when ``SCORE >= threshold``.
    """
    effective_threshold = float(scorer.threshold if threshold is None else threshold)
    _log(
        debug,
        f"scanning {len(files)} WAV file(s) at threshold {effective_threshold:g} "
        f"(trailing silence {wc.TRAILING_SILENCE_SECONDS:g} s)",
    )
    failures = 0
    for given in files:
        path = Path(given).expanduser()
        try:
            pcm = wc.read_wav_16k_int16(path)
        except wc.WakeError as exc:
            _err(f"cannot read WAV {given}: {exc}")
            failures += 1
            continue
        if pcm.size == 0:
            _err(f"cannot read WAV {given}: file has no audio samples")
            failures += 1
            continue

        max_score, max_at = _continuous_max_score(models, scorer, pcm, debug=debug, given=given)
        detections = 0
        if max_score >= effective_threshold:
            # Count runtime detections with reset + cooldown semantics.  Only
            # needed when the clip crosses the threshold at least once.  The
            # model's adaptive noise_gate is applied; if --threshold is lowered
            # below the model's fan_raw_max, force the gate ON for safety.
            gate = bool(noise_gate)
            if not gate and fan_raw_max is not None and effective_threshold < float(fan_raw_max):
                gate = True
            if not gate and fan_raw_max_aug is not None and effective_threshold < float(fan_raw_max_aug):
                gate = True
            detector = wc.WakeDetector(
                models,
                scorer,
                threshold=effective_threshold,
                noise_gate=gate,
                bypass_margin=bypass_margin,
                min_window_rms=min_window_rms,
            )
            detector.feed(pcm)
            detector.feed_silence(wc.TRAILING_SILENCE_SECONDS)
            detections = detector.detections
        labels = ["WAKE"] * detections
        # Echo the path exactly as the caller wrote it so output is easy to
        # correlate with the command line / test harness.
        print(f"WAV {given} {len(labels)} {','.join(labels)}", flush=True)
        print(f"SCORE {max_score:.6f}", flush=True)
        _log(
            debug,
            f"{given}: {pcm.size / SAMPLE_RATE:.2f} s, max_score={max_score:.6f} "
            f"at {max_at / SAMPLE_RATE:.2f} s, threshold {effective_threshold:g}, "
            f"{len(labels)} detection(s)",
        )
    return 1 if failures else 0


# ── Entry point ──────────────────────────────────────────────────────────────
def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    debug = bool(args.debug)
    if args.threshold is not None:
        if not math.isfinite(args.threshold) or not (0.0 < args.threshold < 1.0):
            parser.error(
                f"--threshold must be a finite number in (0, 1), got {args.threshold!r}"
            )

    model_dir = Path(args.model_dir).expanduser()
    try:
        paths = resolve_paths(model_dir, args.feature_dir)
        _log(debug, f"model dir:   {paths['model_dir']}")
        _log(debug, f"feature dir: {paths['feature_dir']}")
        _log(debug, f"phrase:      {paths['model']['phrase']!r}")
        _log(
            debug,
            "threshold:   "
            + (
                f"{args.threshold:g} (override)"
                if args.threshold is not None
                else f"{float(paths['model']['threshold']):g} (from model.json)"
            ),
        )
        if args.test_wav:
            scorer = wc.ModelScorer(paths["model"])
            models = wc.FeatureModels(paths["feature_dir"], ncpu=1, debug=debug)
            _log(debug, "feature models + scorer loaded")
            model = paths["model"]
            return run_test_wav(
                models,
                scorer,
                args.test_wav,
                args.threshold,
                noise_gate=bool(model.get("noise_gate", True)),
                fan_raw_max=(
                    float(model["fan_raw_max"])
                    if isinstance(model.get("fan_raw_max"), (int, float))
                    else None
                ),
                fan_raw_max_aug=(
                    float(model["fan_raw_max_aug"])
                    if isinstance(model.get("fan_raw_max_aug"), (int, float))
                    else None
                ),
                bypass_margin=(
                    float(model["gate_policy"].get("bypass_margin", 0.10))
                    if isinstance(model.get("gate_policy"), dict)
                    and model["gate_policy"].get("mode") == "high_conf_bypass"
                    else None
                ),
                min_window_rms=(
                    float(model["gate_policy"].get("min_window_rms", 0.012))
                    if isinstance(model.get("gate_policy"), dict)
                    and model["gate_policy"].get("mode") == "high_conf_bypass"
                    else None
                ),
                debug=debug,
            )

        def on_score(seen: int, score: float) -> None:
            _log(debug, f"t={seen / SAMPLE_RATE:5.2f}s score={score:.6f}")

        detector = build_detector(paths, args.threshold, debug=debug, on_score=on_score)
        _log(debug, "model + feature models loaded; starting runtime protocol")
        return run_protocol(detector, debug=debug)
    except wc.WakeError as exc:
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
