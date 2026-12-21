#!/usr/bin/env python3
"""Shared audio, feature-extraction and scoring helpers for Xyrion custom wake word.

This module is materialized by Xyrion into ``<data>/tools/wake_common.py`` and
imported by both ``wake_train.py`` (the in-app trainer) and ``wake_custom.py``
(the runtime helper).  It only needs the standard library, ``numpy`` and
``onnxruntime``.

Feature pipeline
----------------
The audio features are produced by the two openWakeWord v0.5.1 ONNX models
(``melspectrogram.onnx`` -> 32-bin mel frames every 10 ms, then
``embedding_model.onnx`` -> a 96-dimensional speech-embedding vector for every
76-frame / 760 ms mel window, strided by 8 mel frames / 80 ms).  The streaming
and offline feature code below is adapted from openWakeWord's
``AudioFeatures`` class:

    Copyright 2022 David Scripka. All rights reserved.
    Licensed under the Apache License, Version 2.0 (the "License");
    you may not use this file except in compliance with the License.
    You may obtain a copy of the License at
        http://www.apache.org/licenses/LICENSE-2.0
    Source: https://github.com/dscripka/openWakeWord (v0.5.1,
    ``openwakeword/utils.py``, ``AudioFeatures``).

Only the feature extraction is adapted; the classifier is a small pure-numpy
logistic regression trained by ``wake_train.py`` (the openWakeWord/sklearn/
torch/TFLite packages are NOT required at runtime or at training time).

A window fed to the classifier is the last 16 embedding frames (16 x 96 =
1536 floats; 1.28 s of feature frames, each summarising a 760 ms mel window,
i.e. roughly the last 2 seconds of audio).  At the very start of a stream the
missing frames are zero-padded (at the beginning of the window).
"""

from __future__ import annotations

import json
import math
import os
import wave
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

# The linear algebra here is small (<= ~2000x2000) and BLAS thread pools add a
# large fixed overhead per call on many-core machines (a 300x300 solve can take
# 100 ms with 16 threads vs 4 ms single-threaded).  Pin BLAS to one thread
# before numpy loads; ONNX Runtime uses its own thread configuration and is
# unaffected.  Respect any explicit user override.
for _thread_env in ("OPENBLAS_NUM_THREADS", "OMP_NUM_THREADS", "MKL_NUM_THREADS", "NUMEXPR_NUM_THREADS"):
    os.environ.setdefault(_thread_env, "1")

try:
    import numpy as np
except ImportError as exc:  # pragma: no cover - depends on the wake venv
    raise SystemExit(
        "wake_common: error: the 'numpy' Python package is not importable "
        f"({exc}). Run scripts/setup-wake-kws.sh or invoke the helper with the "
        "wake-word venv's Python."
    )


# ── Constants ────────────────────────────────────────────────────────────────
SAMPLE_RATE = 16000
CHUNK_SAMPLES = 1280  # 80 ms at 16 kHz (also the Rust mic framing)
CHUNK_SECONDS = CHUNK_SAMPLES / SAMPLE_RATE

# openWakeWord feature geometry (v0.5.1).
MEL_CONTEXT_SAMPLES = 480  # 3 mel frames of left context passed back to the mel model
MEL_FRAMES = 76  # mel frames per embedding window (760 ms)
MEL_BINS = 32  # mel bins per frame
MEL_STEP_FRAMES = 8  # 80 ms stride between embedding windows
EMBEDDING_DIM = 96  # speech-embedding vector size

# Classifier geometry saved in model.json.
WINDOW_FRAMES = 16  # 16 x 80 ms = 1.28 s of feature frames
FEATURE_DIM = EMBEDDING_DIM

FEATURE_FILES = ("melspectrogram.onnx", "embedding_model.onnx")
MODEL_FILENAME = "model.json"
MODEL_VERSION = 1

# Runtime detection cooldown after a hit (~0.8 s of audio time).
DETECTION_COOLDOWN_SECONDS = 0.8

# Streaming warm-up: openWakeWord's streaming feature buffer starts with 76
# synthetic mel rows and the first 80 ms chunk only adds 5 real mel frames, so
# embedding frames 1..9 contain padding rather than audio.  A 16-frame window is
# free of that padding from chunk 25 (= 2.0 s of audio) onward; only such windows
# match the training/evaluation windows (FeatureModels.streaming_windows row 0
# is chunk 25).  Scoring the padded windows 1..24 produced false triggers
# (measured 0.8-0.9 on known negatives), so the runtime skips chunks
# 1..WARMUP_CHUNKS-1 (i.e. < 25) and scores from chunk 25 (= 2.0 s) onward.
WARMUP_CHUNKS = WINDOW_FRAMES + 9  # first scoreable chunk (1-based) = 25 = 2.0 s

# Energy / noise gate applied before a scored window is allowed to trigger.
# A model can score stationary fan/room noise moderately; the gate estimates
# the noise floor from the 24 warm-up chunks and only allows a detection when
# the trailing 2.0 s window RMS shows speech-like energy:
#   * quiet room (warm-up median < 0.020):  window >= 0.045 and >= 1.5x p20;
#   * audible stationary fan/room (0.020 <= median < 0.060): window >= 0.060
#     or (window >= 0.045 and >= 2.5x p20);
#   * warm-up already loud/speech (median >= 0.060, e.g. a --test-wav clip
#     that starts mid-phrase): window >= 0.045 and >= 1.5x p20.
# Calibrated on the user's real fan recordings (fan25: window RMS max 0.036;
# fan60 + 5 s chunks: max 0.051) versus TTS positives (min 0.052) and speech
# mixed with fan at 10-20 dB SNR (>= 0.087).  The gate only blocks triggers; raw
# model scores (score_history / --test-wav SCORE) are unchanged.
NOISE_GATE_ABS_MIN = 0.045
NOISE_GATE_STRONG_RMS = 0.060
NOISE_GATE_QUIET_MED = 0.020
NOISE_GATE_LOUD_MED = 0.060
NOISE_GATE_REL_QUIET = 1.5
NOISE_GATE_REL_LOUD = 2.5
NOISE_GATE_WINDOW_CHUNKS = 25  # 2.0 s trailing window RMS

# Silence appended after a WAV in --test-wav / trainer evaluation so a phrase
# that ends near the file boundary is still covered by a full context window.
TRAILING_SILENCE_SECONDS = 1.5

# Candidate thresholds scanned by the trainer (0.30, 0.35, ... 0.90).
THRESHOLD_CANDIDATES = tuple(round(0.30 + 0.05 * i, 2) for i in range(13))
THRESHOLD_TARGET_RECALL = 0.8

# Data directory layout (mirrors setup-wake-kws.sh and the Rust side).
DEFAULT_DATA_LEAF = "xyrion"
DEFAULT_FEATURE_SUBPATH = ("models", "wake-oww")
DEFAULT_CUSTOM_MODEL_SUBPATH = ("models", "wake-custom")
DEFAULT_TRAINING_SUBPATH = ("wake-training",)


class WakeError(Exception):
    """A user-facing configuration / model / audio problem worth a clean error."""


# ── Small helpers ────────────────────────────────────────────────────────────
def default_data_dir() -> Path:
    """Return Xyrion's data dir (``${XDG_DATA_HOME:-~/.local/share}/xyrion``)."""
    xdg = os.environ.get("XDG_DATA_HOME", "").strip()
    base = Path(xdg).expanduser() if xdg else Path.home() / ".local" / "share"
    return base / DEFAULT_DATA_LEAF


def default_feature_dir() -> Path:
    """Default directory holding the openWakeWord feature ONNX models."""
    return default_data_dir().joinpath(*DEFAULT_FEATURE_SUBPATH)


def default_custom_model_dir() -> Path:
    """Default directory holding the trained custom wake model (model.json)."""
    return default_data_dir().joinpath(*DEFAULT_CUSTOM_MODEL_SUBPATH)


def default_training_dir() -> Path:
    """Default parent directory for recorded training sessions."""
    return default_data_dir().joinpath(*DEFAULT_TRAINING_SUBPATH)


def natural_sort_key(name: str) -> Tuple[Any, ...]:
    """Sort key that orders ``pos_2.wav`` before ``pos_10.wav``.

    Splits the basename into alternating non-digit / digit runs; digit runs are
    compared as integers.  Deterministic for any filename.
    """
    parts: List[Any] = []
    buf = ""
    is_digit: Optional[bool] = None
    for ch in name:
        d = ch.isdigit()
        if is_digit is None or d == is_digit:
            buf += ch
            is_digit = d
        else:
            parts.append(int(buf) if is_digit else buf.lower())
            buf = ch
            is_digit = d
    if buf:
        parts.append(int(buf) if is_digit else buf.lower())
    return tuple(parts)


def warn(message: str) -> None:
    """Write a non-fatal warning to stderr (stdout stays protocol-only)."""
    print(f"warn: {message}", file=os.sys.stderr, flush=True)


# ── WAV I/O (8/16/24/32-bit PCM, mono/stereo/multichannel, any rate) ─────────
def _decode_pcm(raw: bytes, sample_width: int) -> np.ndarray:
    """Convert raw little-endian PCM bytes to float32 samples in [-1, 1)."""
    if sample_width == 1:
        u8 = np.frombuffer(raw, dtype=np.uint8).astype(np.float32)
        return (u8 - 128.0) / 128.0
    if sample_width == 2:
        i16 = np.frombuffer(raw, dtype="<i2").astype(np.float32)
        return i16 / 32768.0
    if sample_width == 3:
        if len(raw) % 3 != 0:
            raw = raw[: len(raw) - (len(raw) % 3)]
        if not raw:
            return np.zeros(0, dtype=np.float32)
        b = np.frombuffer(raw, dtype=np.uint8).reshape(-1, 3).astype(np.int32)
        vals = b[:, 0] | (b[:, 1] << 8) | (b[:, 2] << 16)
        vals = np.where(vals >= 0x800000, vals - 0x1000000, vals)
        return vals.astype(np.float32) / 8388608.0
    if sample_width == 4:
        i32 = np.frombuffer(raw, dtype="<i4").astype(np.float64)
        return (i32 / 2147483648.0).astype(np.float32)
    raise WakeError(
        f"unsupported sample width {sample_width * 8}-bit (need 8/16/24/32-bit PCM)"
    )


def resample_linear(samples: np.ndarray, src_rate: int, dst_rate: int = SAMPLE_RATE) -> np.ndarray:
    """Linear-interpolation resampler (no scipy needed).  Returns float32."""
    x = np.asarray(samples, dtype=np.float32)
    if src_rate <= 0:
        raise WakeError(f"invalid sample rate {src_rate}")
    if x.size == 0 or src_rate == dst_rate:
        return x
    out_len = int(round(x.size * dst_rate / float(src_rate)))
    if out_len <= 0:
        return np.zeros(0, dtype=np.float32)
    if x.size == 1:
        return np.full(out_len, float(x[0]), dtype=np.float32)
    # Position in the source signal for every output sample.
    xp = np.arange(x.size, dtype=np.float64)
    xnew = np.linspace(0.0, float(x.size - 1), out_len, dtype=np.float64)
    return np.interp(xnew, xp, x).astype(np.float32)


def read_wav_mono(path: os.PathLike | str) -> Tuple[np.ndarray, int]:
    """Read a PCM WAV file into ``(float32 mono samples in [-1, 1], rate)``.

    Supports 8/16/24/32-bit PCM, any channel count (mixed to mono by averaging)
    and any sample rate.  Raises :class:`WakeError` with a readable message on
    unsupported or corrupt files.
    """
    p = Path(path)
    try:
        with wave.open(str(p), "rb") as wav:
            channels = wav.getnchannels()
            sample_width = wav.getsampwidth()
            rate = wav.getframerate()
            frame_count = wav.getnframes()
            raw = wav.readframes(frame_count)
    except (wave.Error, EOFError, OSError) as exc:
        raise WakeError(f"cannot read WAV {p}: {exc}") from exc
    if rate <= 0:
        raise WakeError(f"invalid sample rate {rate} in {p}")
    if channels <= 0:
        raise WakeError(f"invalid channel count {channels} in {p}")
    try:
        pcm = _decode_pcm(raw, sample_width)
    except WakeError as exc:
        raise WakeError(f"{p}: {exc}") from exc
    if channels > 1:
        usable = (pcm.size // channels) * channels
        pcm = pcm[:usable].reshape(-1, channels).mean(axis=1, dtype=np.float32)
    return pcm.astype(np.float32, copy=False), int(rate)


def resample_to_16k(samples: np.ndarray, rate: int) -> np.ndarray:
    """Resample float32 mono samples at ``rate`` to 16 kHz float32."""
    return resample_linear(samples, int(rate), SAMPLE_RATE)


def read_wav_16k(path: os.PathLike | str) -> np.ndarray:
    """Read a WAV file and return 16 kHz mono float32 samples in [-1, 1]."""
    samples, rate = read_wav_mono(path)
    return resample_to_16k(samples, rate)


def float_to_int16(samples: np.ndarray) -> np.ndarray:
    """Convert float samples in [-1, 1] to signed 16-bit PCM."""
    x = np.asarray(samples, dtype=np.float32)
    return np.clip(np.round(x * 32768.0), -32768.0, 32767.0).astype(np.int16)


def int16_to_float(samples: np.ndarray) -> np.ndarray:
    """Convert signed 16-bit PCM to float32 samples in [-1, 1)."""
    return np.asarray(samples, dtype=np.int16).astype(np.float32) / 32768.0


def read_wav_16k_int16(path: os.PathLike | str) -> np.ndarray:
    """Read a WAV file and return 16 kHz mono int16 samples (for the models)."""
    return float_to_int16(read_wav_16k(path))


def write_wav_mono16k(path: os.PathLike | str, pcm: np.ndarray) -> None:
    """Write mono 16 kHz signed 16-bit PCM WAV; accepts int16 or float arrays."""
    p = Path(path)
    arr = np.asarray(pcm)
    if arr.dtype != np.int16:
        arr = float_to_int16(arr)
    arr = np.ascontiguousarray(arr.reshape(-1), dtype="<i2")
    p.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(p), "wb") as wav:
        wav.setnchannels(1)
        wav.setsampwidth(2)
        wav.setframerate(SAMPLE_RATE)
        wav.writeframes(arr.tobytes())


# ── Path resolution ──────────────────────────────────────────────────────────
def feature_dir_candidates(
    feature_dir: Optional[os.PathLike | str] = None,
    model_dir: Optional[os.PathLike | str] = None,
) -> List[Path]:
    """Candidate feature dirs in lookup order (explicit, model dir, sibling, default)."""
    out: List[Path] = []
    if feature_dir:
        out.append(Path(feature_dir).expanduser())
    if model_dir:
        md = Path(model_dir).expanduser()
        out.append(md)
        out.append(md.parent / "wake-oww")
    out.append(default_feature_dir())
    # De-duplicate while keeping order.
    seen = set()
    uniq: List[Path] = []
    for d in out:
        key = str(d)
        if key not in seen:
            seen.add(key)
            uniq.append(d)
    return uniq


def resolve_feature_dir(
    feature_dir: Optional[os.PathLike | str] = None,
    model_dir: Optional[os.PathLike | str] = None,
) -> Path:
    """Locate the directory containing both openWakeWord feature ONNX models.

    Lookup order: ``--feature-dir`` (if given), the custom model directory, its
    ``../wake-oww`` sibling, and the default data dir's ``models/wake-oww``.
    """
    candidates = feature_dir_candidates(feature_dir, model_dir)
    for d in candidates:
        if all((d / name).is_file() and (d / name).stat().st_size > 0 for name in FEATURE_FILES):
            return d
    tried = ", ".join(str(d) for d in candidates)
    raise WakeError(
        "model fitur openWakeWord (melspectrogram.onnx + embedding_model.onnx) "
        f"tidak ditemukan; sudah mencari di: {tried}. "
        "Jalankan scripts/setup-wake-kws.sh untuk mengunduhnya ke "
        "<data>/models/wake-oww."
    )


# ── Feature extraction (openWakeWord v0.5.1, adapted) ────────────────────────
class FeatureModels:
    """Loads and runs the two openWakeWord feature ONNX models on CPU."""

    def __init__(
        self,
        feature_dir: os.PathLike | str,
        ncpu: int = 1,
        debug: bool = False,
    ) -> None:
        self.feature_dir = Path(feature_dir)
        self.debug = bool(debug)
        self.mel_path = self.feature_dir / FEATURE_FILES[0]
        self.embedding_path = self.feature_dir / FEATURE_FILES[1]
        missing = [
            str(p)
            for p in (self.mel_path, self.embedding_path)
            if not p.is_file() or p.stat().st_size == 0
        ]
        if missing:
            raise WakeError(
                "model fitur openWakeWord hilang/kosong: "
                + ", ".join(missing)
                + ". Jalankan scripts/setup-wake-kws.sh."
            )
        try:
            import onnxruntime as ort  # imported lazily so --help works without it
        except ImportError as exc:
            raise WakeError(
                "paket Python 'onnxruntime' belum terpasang di lingkungan ini "
                f"({exc}). Jalankan scripts/setup-wake-kws.sh (atau 'pip install "
                "onnxruntime' di wake-venv) lalu coba lagi."
            ) from exc

        opts = ort.SessionOptions()
        opts.intra_op_num_threads = max(1, int(ncpu))
        opts.inter_op_num_threads = 1
        opts.log_severity_level = 3
        try:
            self._mel_session = ort.InferenceSession(
                str(self.mel_path),
                sess_options=opts,
                providers=["CPUExecutionProvider"],
            )
            self._emb_session = ort.InferenceSession(
                str(self.embedding_path),
                sess_options=opts,
                providers=["CPUExecutionProvider"],
            )
        except Exception as exc:  # noqa: BLE001 - any loader failure is fatal
            raise WakeError(
                "gagal memuat model fitur openWakeWord "
                f"({self.mel_path.name}, {self.embedding_path.name}): {exc}"
            ) from exc
        self._mel_input = self._mel_session.get_inputs()[0].name
        self._emb_input = self._emb_session.get_inputs()[0].name
        # Warm up both sessions so the first real frame is not slowed down by
        # lazy allocation inside onnxruntime.
        self._warmup()

    def _warmup(self) -> None:
        try:
            self.mel_spectrogram(np.zeros(CHUNK_SAMPLES, dtype=np.int16))
            self.embed_melspec(np.zeros((1, MEL_FRAMES, MEL_BINS), dtype=np.float32))
        except Exception:  # pragma: no cover - warmup must never break loading
            pass

    def mel_spectrogram(self, pcm_int16: np.ndarray) -> np.ndarray:
        """Compute the openWakeWord mel spectrogram for 16 kHz int16 PCM.

        Returns ``(n_mel_frames, 32)`` float32, including openWakeWord's
        ``spec / 10 + 2`` transform (so silent frames sit near +1.2 instead of
        -8.0).  For ``n`` samples the model returns ``n / 160 - 3`` frames.
        """
        x = np.asarray(pcm_int16)
        if x.dtype != np.int16:
            x = float_to_int16(x)
        x = x.reshape(-1)
        if x.size == 0:
            return np.zeros((0, MEL_BINS), dtype=np.float32)
        out = self._mel_session.run(
            None, {self._mel_input: x.astype(np.float32, copy=False)[None, :]}
        )[0]
        spec = np.asarray(out, dtype=np.float32).reshape(-1, MEL_BINS)
        return spec * np.float32(0.1) + np.float32(2.0)

    def embed_melspec(self, batch: np.ndarray) -> np.ndarray:
        """Run the embedding model on ``(B, 76, 32)`` or ``(76, 32)`` mel windows."""
        b = np.asarray(batch, dtype=np.float32)
        if b.ndim == 2:
            b = b[None, :, :]
        if b.ndim != 3 or b.shape[1] != MEL_FRAMES or b.shape[2] != MEL_BINS:
            raise WakeError(
                f"embedding input must be (B, {MEL_FRAMES}, {MEL_BINS}), got {b.shape}"
            )
        b = np.ascontiguousarray(b[..., None], dtype=np.float32)
        out = self._emb_session.run(None, {self._emb_input: b})[0]
        emb = np.asarray(out, dtype=np.float32).reshape(-1, EMBEDDING_DIM)
        if emb.shape[0] != b.shape[0]:
            raise WakeError(
                f"embedding model returned {emb.shape[0]} rows for batch {b.shape[0]}"
            )
        return emb

    def embed_melspec_batch(self, batch: np.ndarray, batch_size: int = 64) -> np.ndarray:
        """Batched embedding model over ``(B, 76, 32)`` mel windows -> ``(B, 96)``."""
        b = np.asarray(batch, dtype=np.float32)
        if b.ndim == 2:
            b = b[None, :, :]
        out = []
        step = max(1, int(batch_size))
        for i in range(0, b.shape[0], step):
            out.append(self.embed_melspec(b[i : i + step]))
        if not out:
            return np.zeros((0, EMBEDDING_DIM), dtype=np.float32)
        return np.vstack(out)

    def streaming_windows(
        self,
        pcm_int16: np.ndarray,
        embed_batch_size: int = 64,
    ) -> np.ndarray:
        """Compute runtime streaming windows efficiently, batched.

        Returns ``(n_windows, window_frames*96)`` where row ``j`` is exactly the
        flattened window ``StreamingFeatures`` produces at stream chunk
        ``WARMUP_CHUNKS + j`` (chunk 25+j) for ``pcm_int16`` followed by
        silence.  Rows are the padding-free windows the runtime scores; this is
        identical to feeding ``pcm_int16`` through :class:`StreamingFeatures`
        and dropping the first ``WARMUP_CHUNKS`` windows, but the mel frames and
        embeddings are evaluated in batches (one mel batch + one embedding batch
        per waveform instead of one model call per 80 ms chunk).

        This is how ``wake_train.py`` builds training and evaluation windows, so
        the classifier is trained on exactly the features the runtime sees.
        """
        pcm = np.asarray(pcm_int16)
        if pcm.dtype != np.int16:
            pcm = float_to_int16(pcm)
        pcm = np.ascontiguousarray(pcm.reshape(-1))
        n_chunks = int(pcm.size // CHUNK_SAMPLES)
        dim = WINDOW_FRAMES * EMBEDDING_DIM
        if n_chunks < WARMUP_CHUNKS:
            return np.zeros((0, dim), dtype=np.float32)
        # The mel model normalises across its batch dimension, so a batched
        # call does NOT equal per-chunk calls (batch rows share the loudest
        # row's range).  Mel must be computed one chunk at a time exactly as
        # StreamingFeatures does; only the embedding calls are batched.
        # Chunk 1: 1280 samples -> 5 mel frames.  Chunk k>=2: last 1760
        # samples -> 8 mel frames.
        mel_parts = [self.mel_spectrogram(pcm[:CHUNK_SAMPLES])]
        for k in range(1, n_chunks):
            end = (k + 1) * CHUNK_SAMPLES
            start = end - (CHUNK_SAMPLES + MEL_CONTEXT_SAMPLES)
            mel_parts.append(self.mel_spectrogram(pcm[start:end]))
        mel_rows = np.vstack(mel_parts)  # total 8*n_chunks - 3 rows
        # Feature frame for chunk k (1-based) uses the last 76 mel rows of the
        # real stream so far = rows [8k-79, 8k-3).  Padding-free from k=10.
        ks = np.arange(10, n_chunks + 1, dtype=np.int64)
        starts = 8 * ks - 79
        feat_mels = np.stack([mel_rows[s : s + MEL_FRAMES] for s in starts])
        feats = self.embed_melspec_batch(feat_mels, batch_size=embed_batch_size)
        # Window at chunk k uses feature frames k-15..k; for k=25+j that is
        # feats[j : j+16] (feats[0] is chunk 10).
        n_win = n_chunks - WARMUP_CHUNKS + 1
        out = np.empty((n_win, dim), dtype=np.float32)
        for j in range(n_win):
            out[j] = feats[j : j + WINDOW_FRAMES].reshape(-1)
        return out

    def extract_embeddings(self, pcm_int16: np.ndarray) -> np.ndarray:
        """Offline openWakeWord features: return ``(T, 96)`` float32 embeddings.

        Equivalent to openWakeWord's ``AudioFeatures._get_embeddings``: one
        embedding for every 80 ms (8 mel frames) over the transformed
        spectrogram, each from a 76-frame mel window.  Short clips produce
        fewer than 16 frames (callers pad the waveform to >= 2 s first).
        """
        spec = self.mel_spectrogram(pcm_int16)
        n = spec.shape[0]
        if n < MEL_FRAMES:
            return np.zeros((0, EMBEDDING_DIM), dtype=np.float32)
        starts = list(range(0, n - MEL_FRAMES + 1, MEL_STEP_FRAMES))
        if not starts:
            return np.zeros((0, EMBEDDING_DIM), dtype=np.float32)
        batch = np.stack([spec[s : s + MEL_FRAMES] for s in starts]).astype(np.float32)
        return self.embed_melspec(batch)


class StreamingFeatures:
    """Incremental openWakeWord features for live audio (80 ms chunks).

    Adapted from ``AudioFeatures._streaming_features``: raw audio is fed in
    1280-sample (80 ms) chunks; every chunk appends 8 new mel frames (the very
    first chunk appends 5, exactly like openWakeWord) and one new 96-dim
    embedding computed from the last 76 mel frames.  The embedding buffer starts
    empty; :meth:`current_window` returns the last ``window_frames`` embeddings
    zero-padded at the start.

    Unlike openWakeWord's first call, any input length is accepted: samples are
    internally split into 80 ms chunks, so features do not depend on how the
    caller happened to frame the audio.
    """

    def __init__(
        self,
        models: FeatureModels,
        window_frames: int = WINDOW_FRAMES,
        mel_buffer_max: int = 160,
        feature_buffer_max: int = 160,
    ) -> None:
        self.models = models
        self.window_frames = int(window_frames)
        if self.window_frames < 1:
            raise WakeError(f"invalid window_frames {window_frames}")
        self.mel_buffer_max = max(MEL_FRAMES, int(mel_buffer_max))
        self.feature_buffer_max = max(self.window_frames, int(feature_buffer_max))
        self.reset()

    def reset(self) -> None:
        """Drop all buffered audio / features (fresh stream)."""
        # openWakeWord initialises its mel buffer with 76 rows of ones; the
        # equivalent melspec transform maps -8.0 -> 1.2, so use ones (192/160?),
        # matching the reference implementation closely.
        self._mel_buffer = np.ones((MEL_FRAMES, MEL_BINS), dtype=np.float32)
        self._feature_buffer = np.zeros((0, EMBEDDING_DIM), dtype=np.float32)
        self._raw = np.zeros(0, dtype=np.int16)
        self._pending = np.zeros(0, dtype=np.int16)
        self.raw_samples = 0  # total raw samples fed (including remainder)
        self.chunks = 0  # completed 80 ms chunks since reset
        self.samples = 0  # samples consumed in completed chunks

    @property
    def feature_buffer(self) -> np.ndarray:
        """Copy of the embedding frames produced since reset: ``(T, 96)``."""
        return self._feature_buffer.copy()

    def current_window(self) -> np.ndarray:
        """Flattened last-``window_frames`` embeddings, zero-padded at the start."""
        fb = self._feature_buffer
        n = fb.shape[0]
        if n >= self.window_frames:
            return np.ascontiguousarray(fb[-self.window_frames :]).reshape(-1)
        window = np.zeros((self.window_frames, EMBEDDING_DIM), dtype=np.float32)
        if n:
            window[self.window_frames - n :] = fb
        return window.reshape(-1)

    def _process_chunk(self, chunk: np.ndarray) -> np.ndarray:
        """Process exactly one 1280-sample chunk and return its window."""
        if self._raw.size:
            self._raw = np.concatenate((self._raw, chunk))
        else:
            self._raw = chunk.astype(np.int16, copy=True)
        # The mel model needs the last 480 samples of context before the chunk.
        keep = CHUNK_SAMPLES + MEL_CONTEXT_SAMPLES
        if self._raw.size > keep:
            self._raw = self._raw[-keep:]
        mel = self.models.mel_spectrogram(self._raw)
        if mel.shape[0]:
            self._mel_buffer = np.vstack((self._mel_buffer, mel))
            if self._mel_buffer.shape[0] > self.mel_buffer_max:
                self._mel_buffer = self._mel_buffer[-self.mel_buffer_max :]
        window = self._mel_buffer[-MEL_FRAMES:]
        emb = self.models.embed_melspec(window[None, :, :])[0]
        self._feature_buffer = np.vstack((self._feature_buffer, emb[None, :]))
        if self._feature_buffer.shape[0] > self.feature_buffer_max:
            self._feature_buffer = self._feature_buffer[-self.feature_buffer_max :]
        self.chunks += 1
        self.samples += CHUNK_SAMPLES
        return self.current_window()

    def process(self, pcm_int16: np.ndarray) -> List[np.ndarray]:
        """Feed 16 kHz int16 PCM of any length; return one window per 80 ms chunk.

        Samples that do not fill a whole 80 ms chunk are kept for the next call.
        """
        pcm = np.asarray(pcm_int16)
        if pcm.dtype != np.int16:
            pcm = float_to_int16(pcm)
        pcm = pcm.reshape(-1)
        if pcm.size == 0:
            return []
        self.raw_samples += int(pcm.size)
        if self._pending.size:
            buf = np.concatenate((self._pending, pcm))
        else:
            buf = pcm
        n_full = int(buf.size // CHUNK_SAMPLES)
        out: List[np.ndarray] = []
        for i in range(n_full):
            chunk = np.ascontiguousarray(buf[i * CHUNK_SAMPLES : (i + 1) * CHUNK_SAMPLES])
            out.append(self._process_chunk(chunk))
        rest = buf[n_full * CHUNK_SAMPLES :]
        self._pending = rest.astype(np.int16, copy=True) if rest.size else np.zeros(0, dtype=np.int16)
        return out


# ── Classifier model (model.json) + scoring ──────────────────────────────────
def load_model(model_dir: os.PathLike | str) -> Dict[str, Any]:
    """Load and validate ``model.json`` from a model directory (or file path)."""
    given = Path(model_dir).expanduser()
    if given.is_file():
        path = given
    else:
        path = given / MODEL_FILENAME
    if not path.is_file():
        raise WakeError(
            f"model.json tidak ditemukan di {path}. Latih model dulu lewat "
            "Settings → Voice & wake (atau jalankan wake_train.py)."
        )
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise WakeError(f"tidak bisa membaca {path}: {exc}") from exc
    try:
        model = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise WakeError(f"model.json rusak (JSON tidak valid di {path}): {exc}") from exc
    except ValueError as exc:
        raise WakeError(f"model.json rusak ({path}): {exc}") from exc
    validate_model(model, path)
    return model


def _is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(float(value))


def validate_model(model: Any, source: os.PathLike | str = MODEL_FILENAME) -> None:
    """Validate the model.json structure; raise :class:`WakeError` if corrupt."""
    where = str(source)
    if not isinstance(model, dict):
        raise WakeError(f"model.json rusak ({where}): isi harus objek JSON")
    version = model.get("version")
    if version != MODEL_VERSION:
        raise WakeError(
            f"model.json rusak ({where}): versi model tidak didukung: {version!r} "
            f"(didukung: {MODEL_VERSION})"
        )
    for key in ("phrase", "trained_at", "threshold", "window_frames", "feature_dim",
                "standardization", "weights", "bias"):
        if key not in model:
            raise WakeError(f"model.json rusak ({where}): field '{key}' tidak ada")
    if not isinstance(model.get("phrase"), str):
        raise WakeError(f"model.json rusak ({where}): 'phrase' harus string")
    if not _is_number(model.get("threshold")):
        raise WakeError(f"model.json rusak ({where}): 'threshold' harus angka")
    threshold = float(model["threshold"])
    if not (0.0 < threshold < 1.0):
        raise WakeError(
            f"model.json rusak ({where}): 'threshold' harus di (0, 1), dapat {threshold}"
        )
    wf = model.get("window_frames")
    fd = model.get("feature_dim")
    if not isinstance(wf, int) or isinstance(wf, bool) or wf < 1:
        raise WakeError(f"model.json rusak ({where}): 'window_frames' tidak valid: {wf!r}")
    if not isinstance(fd, int) or isinstance(fd, bool) or fd < 1:
        raise WakeError(f"model.json rusak ({where}): 'feature_dim' tidak valid: {fd!r}")
    std_obj = model.get("standardization")
    if not isinstance(std_obj, dict) or "mean" not in std_obj or "std" not in std_obj:
        raise WakeError(
            f"model.json rusak ({where}): 'standardization' harus berisi 'mean' dan 'std'"
        )
    mean = std_obj.get("mean")
    std = std_obj.get("std")
    weights = model.get("weights")
    expected = int(wf) * int(fd)
    for name, arr in (("standardization.mean", mean), ("standardization.std", std), ("weights", weights)):
        if not isinstance(arr, list):
            raise WakeError(f"model.json rusak ({where}): '{name}' harus berupa array")
        if len(arr) != expected:
            raise WakeError(
                f"model.json rusak ({where}): panjang '{name}' {len(arr)}, "
                f"seharusnya window_frames*feature_dim = {wf}*{fd} = {expected}"
            )
        for i, v in enumerate(arr):
            if not _is_number(v):
                raise WakeError(
                    f"model.json rusak ({where}): '{name}[{i}]' bukan angka valid ({v!r})"
                )
    for i, v in enumerate(std):
        if float(v) <= 0.0:
            raise WakeError(
                f"model.json rusak ({where}): 'standardization.std[{i}]' harus > 0 (dapat {v!r})"
            )
    if not _is_number(model.get("bias")):
        raise WakeError(f"model.json rusak ({where}): 'bias' harus angka")


def sigmoid(z: float) -> float:
    """Numerically stable scalar logistic sigmoid."""
    z = float(z)
    if z >= 0.0:
        if z > 50.0:
            return 1.0
        return 1.0 / (1.0 + math.exp(-z))
    if z < -50.0:
        return 0.0
    e = math.exp(z)
    return e / (1.0 + e)


class ModelScorer:
    """Scores flattened feature windows with a trained logistic-regression model.

    Standardisation is folded into the coefficients once (``coef = w / std``,
    ``intercept = b - mean . coef``) so scoring is a single dot product + sigmoid
    on the raw 16x96 window (1536 floats, C order: frame-major).
    """

    def __init__(self, model: Dict[str, Any]) -> None:
        validate_model(model)
        self.model = model
        self.phrase = str(model["phrase"])
        self.window_frames = int(model["window_frames"])
        self.feature_dim = int(model["feature_dim"])
        self.dim = self.window_frames * self.feature_dim
        self.threshold = float(model["threshold"])
        std_obj = model["standardization"]
        mean = np.asarray(std_obj["mean"], dtype=np.float64)
        std = np.asarray(std_obj["std"], dtype=np.float64)
        weights = np.asarray(model["weights"], dtype=np.float64)
        bias = float(model["bias"])
        self.coef = weights / std
        self.intercept = bias - float(np.dot(self.coef, mean))

    def score(self, flat_window: np.ndarray) -> float:
        """Return the wake score in [0, 1] for one flattened feature window."""
        x = np.asarray(flat_window, dtype=np.float64).reshape(-1)
        if x.size != self.dim:
            raise WakeError(
                f"feature window size {x.size} != window_frames*feature_dim ({self.dim})"
            )
        return sigmoid(float(np.dot(self.coef, x)) + self.intercept)


# ── Runtime detection state ──────────────────────────────────────────────────
class WakeDetector:
    """Streaming wake detector shared by the runtime helper and the trainer eval.

    Feed 16 kHz int16 PCM via :meth:`feed`; it returns a list of
    ``(samples_seen, score, detected)`` triples (one per completed 80 ms chunk,
    including zero-padded early windows).  When ``score >= threshold`` and the
    cooldown has elapsed, ``detected`` is True, the feature state is reset (a
    fresh detection needs a fresh context) and a ~0.8 s audio-time cooldown
    starts.  :attr:`max_score` and :attr:`detections` summarise the stream.
    """

    def __init__(
        self,
        models: FeatureModels,
        scorer: ModelScorer,
        threshold: Optional[float] = None,
        cooldown_seconds: float = DETECTION_COOLDOWN_SECONDS,
        warmup_chunks: int = WARMUP_CHUNKS,
        noise_gate: bool = True,
        bypass_margin: Optional[float] = None,
        min_window_rms: Optional[float] = None,
        on_score=None,
    ) -> None:
        self.models = models
        self.scorer = scorer
        self.threshold = float(scorer.threshold if threshold is None else threshold)
        if not (0.0 < self.threshold < 1.0):
            raise WakeError(f"threshold harus di (0, 1), dapat {self.threshold!r}")
        self.cooldown_samples = max(0, int(round(float(cooldown_seconds) * SAMPLE_RATE)))
        self.window_frames = scorer.window_frames
        # Chunks 1..warmup_chunks-1 are skipped; chunk `warmup_chunks` is the
        # first padding-free window (chunk 25 = 2.0 s, see WARMUP_CHUNKS).
        self.warmup_chunks = max(1, int(warmup_chunks))
        self.noise_gate = bool(noise_gate)
        # v0.10 gate_policy (high_conf_bypass): when bypass_margin is given and
        # min_window_rms is given, a window is allowed when score >= threshold +
        # bypass_margin (high confidence) OR window_rms >= min_window_rms (the
        # anti-silence floor replaces the legacy 0.045 floor).  None keeps the
        # legacy v0.9 energy gate + no bypass (old models).
        self.bypass_margin = None if bypass_margin is None else float(bypass_margin)
        self.min_window_rms = None if min_window_rms is None else float(min_window_rms)
        self._on_score = on_score
        self.reset()

    def reset(self) -> None:
        """Reset feature state, cooldown and counters (fresh stream)."""
        self.features = StreamingFeatures(self.models, self.window_frames)
        self._pending = np.zeros(0, dtype=np.int16)
        self.samples_seen = 0
        self.chunks_seen = 0
        self.cooldown_until = 0
        self.max_score = 0.0
        self.max_score_at = 0
        self.detections = 0
        self.score_history: List[Tuple[int, float]] = []
        # Noise gate state: per-chunk RMS, warm-up floor, last gate decision.
        self._chunk_rms: List[float] = []
        self.gate_floor_p20 = 0.0
        self.gate_floor_med = 0.0
        self.gate_window_rms = 0.0
        self.gate_allowed = False
        self.gate_ready = False
        self.gate_blocks = 0
        # v0.10 protocol metadata for the most recent scored window / detection.
        self.last_window_rms = 0.0
        self.last_gate_ok = False
        self.last_detection: Optional[Tuple[float, float, bool]] = None

    @staticmethod
    def _noise_gate_allows(window_rms: float, floor_p20: float, floor_med: float) -> bool:
        """Return True when the trailing 2 s window may trigger (see constants)."""
        if floor_med >= NOISE_GATE_LOUD_MED:
            # Warm-up already loud/speech-like (e.g. --test-wav clip that starts
            # mid-phrase): use the absolute floor plus relative-to-p20 check.
            return (
                window_rms >= NOISE_GATE_ABS_MIN
                and window_rms >= NOISE_GATE_REL_QUIET * max(floor_p20, 0.0)
            )
        if floor_med >= NOISE_GATE_QUIET_MED:
            # Audible stationary fan/room: reject stationary windows; accept
            # clearly louder windows or bursts far above the p20 floor.
            return window_rms >= NOISE_GATE_STRONG_RMS or (
                window_rms >= NOISE_GATE_ABS_MIN
                and window_rms >= NOISE_GATE_REL_LOUD * max(floor_p20, 0.0)
            )
        # Quiet room: absolute speech-energy floor plus relative check.
        return (
            window_rms >= NOISE_GATE_ABS_MIN
            and window_rms >= NOISE_GATE_REL_QUIET * max(floor_p20, 0.0)
        )

    def feed(self, pcm_int16: np.ndarray) -> List[Tuple[int, float, bool]]:
        """Feed PCM (any length); return ``(samples_seen, score, detected)`` per chunk."""
        pcm = np.asarray(pcm_int16)
        if pcm.dtype != np.int16:
            pcm = float_to_int16(pcm)
        pcm = pcm.reshape(-1)
        if pcm.size == 0:
            return []
        if self._pending.size:
            buf = np.concatenate((self._pending, pcm))
        else:
            buf = pcm
        n_full = int(buf.size // CHUNK_SAMPLES)
        events: List[Tuple[int, float, bool]] = []
        for i in range(n_full):
            chunk = np.ascontiguousarray(buf[i * CHUNK_SAMPLES : (i + 1) * CHUNK_SAMPLES])
            # Per-chunk RMS in full-scale units (int16 / 32768), used by the
            # noise gate.  Computed for every chunk including the warm-up.
            cf = chunk.astype(np.float32) * np.float32(1.0 / 32768.0)
            self._chunk_rms.append(float(np.sqrt(np.mean(cf * cf))))
            windows = self.features.process(chunk)
            if not windows:
                continue
            self.chunks_seen += 1
            self.samples_seen += CHUNK_SAMPLES
            # Warm-up: see WARMUP_CHUNKS.  Chunks 1..24 contain openWakeWord's
            # mel-buffer padding and are not represented in training, so they
            # are neither scored nor allowed to trigger.  Chunk 25 (2.0 s) is
            # the first fully real window and matches streaming_windows row 0.
            if self.chunks_seen < self.warmup_chunks:
                continue
            if self.chunks_seen == self.warmup_chunks and not self.gate_ready:
                warm = self._chunk_rms[: self.warmup_chunks - 1]
                if warm:
                    self.gate_floor_p20 = float(np.percentile(warm, 20))
                    self.gate_floor_med = float(np.median(warm))
                self.gate_ready = True
            window = windows[0]
            score = self.scorer.score(window)
            if score > self.max_score:
                self.max_score = score
                self.max_score_at = self.samples_seen
            # Energy/noise gate: only windows with speech-like energy may
            # trigger; stationary fan/room noise is rejected even when the
            # model score is high.  Raw scores are still recorded.
            win_rms_list = self._chunk_rms[-NOISE_GATE_WINDOW_CHUNKS:]
            self.gate_window_rms = (
                float(np.sqrt(np.mean(np.square(win_rms_list)))) if win_rms_list else 0.0
            )
            self.gate_allowed = self._noise_gate_allows(
                self.gate_window_rms, self.gate_floor_p20, self.gate_floor_med
            )
            # v0.10 gate policy: energy_gate_ok = min_window_rms floor when a
            # gate_policy is active, else the legacy energy gate result.
            if self.min_window_rms is not None:
                energy_ok = self.gate_window_rms >= self.min_window_rms
            else:
                energy_ok = self.gate_allowed
            self.last_window_rms = self.gate_window_rms
            self.last_gate_ok = bool(energy_ok)
            allowed = not self.noise_gate
            if not allowed and self.bypass_margin is not None:
                allowed = score >= self.threshold + self.bypass_margin
            if not allowed:
                allowed = bool(energy_ok)
            self.score_history.append((self.samples_seen, score))
            if self._on_score is not None:
                self._on_score(self.samples_seen, score)
            detected = False
            if self.noise_gate and not allowed:
                self.gate_blocks += 1
            elif score >= self.threshold and self.samples_seen >= self.cooldown_until:
                detected = True
                self.last_detection = (float(score), float(self.gate_window_rms), bool(energy_ok))
                self.detections += 1
                self.cooldown_until = self.samples_seen + self.cooldown_samples
                # Reset the feature stream right after a hit so a repeated or
                # trailing audio cannot re-trigger on the same context.  The
                # noise-gate state restarts with the new stream (next 2 s are
                # warm-up again).
                self.features.reset()
                self.chunks_seen = 0
                self._chunk_rms = []
                self.gate_ready = False
                self.gate_floor_p20 = 0.0
                self.gate_floor_med = 0.0
            events.append((self.samples_seen, score, detected))
        rest = buf[n_full * CHUNK_SAMPLES :]
        self._pending = rest.astype(np.int16, copy=True) if rest.size else np.zeros(0, dtype=np.int16)
        return events

    def feed_silence(self, seconds: float = TRAILING_SILENCE_SECONDS) -> List[Tuple[int, float, bool]]:
        """Feed ``seconds`` of silence (used to flush a clip's trailing context)."""
        n = max(0, int(round(float(seconds) * SAMPLE_RATE)))
        if n == 0:
            return []
        return self.feed(np.zeros(n, dtype=np.int16))


def score_clip_streaming(
    models: FeatureModels,
    scorer: ModelScorer,
    pcm_int16: np.ndarray,
    threshold: Optional[float] = None,
    trailing_silence_seconds: float = TRAILING_SILENCE_SECONDS,
    cooldown_seconds: float = DETECTION_COOLDOWN_SECONDS,
) -> Tuple[float, int]:
    """Score one 16 kHz int16 clip exactly like the runtime helper.

    Returns ``(max_score, detections)``.  A fresh detector is used and
    ``trailing_silence_seconds`` of silence are appended so phrases ending near
    the file boundary are still covered by a full / shifting context window.
    """
    detector = WakeDetector(
        models,
        scorer,
        threshold=threshold,
        cooldown_seconds=cooldown_seconds,
    )
    detector.feed(pcm_int16)
    detector.feed_silence(trailing_silence_seconds)
    return detector.max_score, detector.detections


# ── Feature-window helpers (shared with the trainer) ─────────────────────────
def feature_windows(
    embeddings: np.ndarray,
    window_frames: int = WINDOW_FRAMES,
    stride: int = 1,
) -> np.ndarray:
    """Build flattened ``(n_windows, window_frames*96)`` windows from ``(T, 96)``.

    Uses every ``stride``-th start position.  If the clip is shorter than
    ``window_frames`` frames the embeddings are zero-padded at the end so at
    least one window is produced (callers normally pad the waveform first).
    """
    emb = np.asarray(embeddings, dtype=np.float32)
    if emb.ndim != 2 or emb.shape[1] != EMBEDDING_DIM:
        raise WakeError(f"embeddings must be (T, {EMBEDDING_DIM}), got {emb.shape}")
    stride = max(1, int(stride))
    n = emb.shape[0]
    if n == 0:
        return np.zeros((0, window_frames * EMBEDDING_DIM), dtype=np.float32)
    if n < window_frames:
        pad = np.zeros((window_frames - n, EMBEDDING_DIM), dtype=np.float32)
        emb = np.vstack((emb, pad))
        n = window_frames
    starts = list(range(0, n - window_frames + 1, stride))
    return np.stack([emb[s : s + window_frames].reshape(-1) for s in starts]).astype(np.float32)


# ── Pure-numpy logistic regression (trainer) ─────────────────────────────────
def fit_standardizer(features: np.ndarray) -> Tuple[np.ndarray, np.ndarray]:
    """Return population mean/std per feature column (zero-variance -> std 1)."""
    x = np.asarray(features, dtype=np.float64)
    if x.ndim != 2 or x.shape[0] == 0:
        raise WakeError(f"cannot standardize features with shape {x.shape}")
    mean = x.mean(axis=0)
    std = x.std(axis=0)
    std = np.where(std < 1e-6, 1.0, std)
    return mean, std


def _expit(z: np.ndarray) -> np.ndarray:
    """Numerically stable vectorised logistic sigmoid."""
    out = np.empty_like(z, dtype=np.float64)
    pos = z >= 0.0
    out[pos] = 1.0 / (1.0 + np.exp(-z[pos]))
    ez = np.exp(z[~pos])
    out[~pos] = ez / (1.0 + ez)
    return out


# Above this many samples the N x N Newton solve (O(N^2 D + N^3)) becomes the
# training bottleneck; L-BFGS on the same convex objective is O(N D) per
# iteration and converges to the same optimum far faster for the large,
# heavily augmented negative sets used by the hardened trainer.
LBFGS_MIN_SAMPLES = 1000
LBFGS_MEMORY = 15
LBFGS_MAX_ITER = 250


def _fit_logistic_lbfgs(
    X: np.ndarray,
    y: np.ndarray,
    sw: np.ndarray,
    C: float,
    max_iter: int = LBFGS_MAX_ITER,
    tol: float = 1e-7,
    debug=None,
) -> Tuple[np.ndarray, float, Dict[str, Any]]:
    """L-BFGS minimiser for the same objective as :func:`fit_logistic_regression`."""
    n, d = X.shape
    X = np.ascontiguousarray(X, dtype=np.float64)
    y = np.asarray(y, dtype=np.float64).reshape(-1)
    sw = np.asarray(sw, dtype=np.float64).reshape(-1)

    def obj_grad(x: np.ndarray) -> Tuple[float, np.ndarray]:
        w = x[:d]
        b = x[d]
        z = X @ w + b
        loss = np.logaddexp(0.0, z) - y * z
        obj = 0.5 * float(np.dot(w, w)) + C * float(np.dot(sw, loss))
        p = _expit(z)
        r = sw * (p - y)
        gw = w + C * (X.T @ r)
        gb = C * float(np.sum(r))
        g = np.empty(d + 1, dtype=np.float64)
        g[:d] = gw
        g[d] = gb
        return obj, g

    x = np.zeros(d + 1, dtype=np.float64)
    f, g = obj_grad(x)
    s_hist: List[np.ndarray] = []
    y_hist: List[np.ndarray] = []
    rho_hist: List[float] = []
    deltas: List[float] = []
    iters_done = 0
    for it in range(1, int(max_iter) + 1):
        gnorm = float(np.linalg.norm(g))
        if gnorm <= 1e-9:
            break
        # Two-loop recursion.
        q = g.copy()
        alphas: List[float] = []
        for s_i, y_i, rho_i in zip(
            reversed(s_hist), reversed(y_hist), reversed(rho_hist)
        ):
            a = rho_i * float(np.dot(s_i, q))
            q -= a * y_i
            alphas.append(a)
        if s_hist:
            sy = float(np.dot(s_hist[-1], y_hist[-1]))
            yy = float(np.dot(y_hist[-1], y_hist[-1]))
            gamma = sy / yy if yy > 1e-18 and sy > 0.0 else 1.0
        else:
            gamma = 1.0 / max(1.0, gnorm)
        r = gamma * q
        for s_i, y_i, rho_i, a in zip(
            s_hist, y_hist, rho_hist, reversed(alphas)
        ):
            beta = rho_i * float(np.dot(y_i, r))
            r += (a - beta) * s_i
        direction = -r
        gd = float(np.dot(g, direction))
        if gd >= 0.0:
            direction = -g
            gd = -gnorm * gnorm
        # Armijo backtracking line search.
        step = 1.0
        f_new = f
        x_new = x
        for _ in range(40):
            x_try = x + step * direction
            f_try, g_try = obj_grad(x_try)
            if math.isfinite(f_try) and f_try <= f + 1e-4 * step * gd:
                x_new, f_new, g_new = x_try, f_try, g_try
                break
            step *= 0.5
        else:
            break
        s_vec = x_new - x
        y_vec = g_new - g
        sy = float(np.dot(s_vec, y_vec))
        if sy > 1e-14:
            if len(s_hist) >= LBFGS_MEMORY:
                s_hist.pop(0)
                y_hist.pop(0)
                rho_hist.pop(0)
            s_hist.append(s_vec)
            y_hist.append(y_vec)
            rho_hist.append(1.0 / sy)
        delta = abs(f - f_new)
        delta_rel = delta / max(1.0, abs(f))
        x, f, g = x_new, f_new, g_new
        deltas.append(delta_rel)
        iters_done = it
        if debug is not None and (it == 1 or it % 10 == 0 or delta_rel < tol):
            debug(
                f"lbfgs iter {it:3d}: objective={f:.8f} step={step:g} "
                f"delta_rel={delta_rel:.3e} gnorm={float(np.linalg.norm(g)):.3e}"
            )
        if delta_rel < float(tol) or (step * float(np.max(np.abs(direction))) < 1e-10):
            break
    info = {
        "iterations": iters_done,
        "objective": float(f),
        "deltas": deltas,
        "n_samples": int(n),
        "n_features": int(d),
        "C": float(C),
        "solver": "lbfgs",
        "grad_norm": float(np.linalg.norm(g)),
    }
    return x[:d].copy(), float(x[d]), info


def fit_logistic_regression(
    features: np.ndarray,
    labels: np.ndarray,
    C: float = 0.1,
    max_iter: int = 60,
    tol: float = 1e-7,
    sample_weight: Optional[np.ndarray] = None,
    debug=None,
) -> Tuple[np.ndarray, float, Dict[str, Any]]:
    """Fit L2-regularised logistic regression with a pure-numpy Newton solver.

    Minimises ``0.5 * ||w||^2 + C * sum_i sw_i * log(1 + exp(-y_i (x_i . w + b)))``
    with ``y_i`` in {-1, +1}, per-sample weights ``sw_i`` (default 1) and an
    unregularised intercept ``b`` — the same objective/regularisation
    convention as scikit-learn's ``LogisticRegression(C=C)`` (sklearn's ``C``
    multiplies the summed loss), but implemented with numpy only (damped
    Newton / IRLS with backtracking).  Deterministic: no random initialisation.

    Returns ``(weights, bias, info)`` where ``info`` holds iteration count,
    final objective and per-iteration deltas.
    """
    X = np.asarray(features, dtype=np.float64)
    y = np.asarray(labels, dtype=np.float64).reshape(-1)
    if X.ndim != 2 or X.shape[0] == 0 or X.shape[1] == 0:
        raise WakeError(f"invalid training feature matrix shape {X.shape}")
    n, d = X.shape
    if y.size != n:
        raise WakeError(f"labels length {y.size} != feature rows {n}")
    if not np.all((y == 0.0) | (y == 1.0)):
        raise WakeError("labels must be 0/1")
    C = float(C)
    if not math.isfinite(C) or C <= 0.0:
        raise WakeError(f"C must be a positive finite number, got {C!r}")
    if sample_weight is None:
        sw = np.ones(n, dtype=np.float64)
    else:
        sw = np.asarray(sample_weight, dtype=np.float64).reshape(-1)
        if sw.size != n:
            raise WakeError(f"sample_weight length {sw.size} != feature rows {n}")
        if not np.all(np.isfinite(sw)) or np.any(sw < 0.0):
            raise WakeError("sample_weight must be finite and non-negative")
        if float(np.sum(sw)) <= 0.0:
            raise WakeError("sample_weight must have positive total weight")

    if n >= int(LBFGS_MIN_SAMPLES):
        w, b, info = _fit_logistic_lbfgs(
            X, y, sw, C,
            max_iter=max(60, int(max_iter)),
            tol=min(float(tol), 1e-9),
            debug=debug,
        )
        info["solver"] = "lbfgs"
        return w, float(b), info

    w = np.zeros(d, dtype=np.float64)
    b = 0.0

    def objective(wv: np.ndarray, bv: float) -> float:
        z = X @ wv + bv
        loss = np.logaddexp(0.0, z) - y * z
        return float(0.5 * float(np.dot(wv, wv)) + C * float(np.sum(sw * loss)))

    # Precompute the N x N Gram matrix; with N << D the full (D+1)x(D+1)
    # Hessian is never formed.  Each Newton system is solved through an
    # (N+1)x(N+1) KKT system (Woodbury identity — exact, not an approximation):
    #
    #   H = R + Z^T diag(C*s) Z,  Z = [X, 1], R = diag([1...1, 0])
    #   B = sqrt(C*s)[:, None] * X,  u = sqrt(C*s)
    #   (I + B B^T) alpha - u v_b = B g_w ;  u^T alpha = g_b
    #   step_w = g_w - B^T alpha ;           step_b = v_b
    #
    # This makes each iteration ~O(N^2 D + N^3) instead of O(D^3), cutting the
    # fit from ~10 s to well under a second at D=1536, N~300-600.
    # The Gram matrix / KKT solve dominate the runtime for N ~ 1000-1500 and
    # D = 1536.  Do those two linear-algebra steps in float32 when the problem
    # is large (2x faster sgemm/sgesv); gradients, objective and weights stay
    # float64, and the final objective/predictions match the float64 path to
    # ~1e-6.
    use_f32 = n >= 400 and d >= 512
    X32 = X.astype(np.float32) if use_f32 else None
    if use_f32:
        gram = (X32 @ X32.T).astype(np.float64)  # (N, N), symmetric PSD
    else:
        gram = X @ X.T  # (N, N), symmetric PSD
    eye_n = np.eye(n, dtype=np.float64)
    prev_obj = objective(w, b)
    deltas: List[float] = []
    iters_done = 0
    for it in range(1, int(max_iter) + 1):
        z = X @ w + b
        p = _expit(z)
        r = sw * (p - y)
        g_w = w + C * (X.T @ r)
        g_b = C * float(np.sum(r))
        s = sw * p * (1.0 - p)
        sqrt_s = np.sqrt(np.maximum(C * s, 0.0))
        # KKT matrix [[I + B B^T, -u], [u^T, 0]] where B B^T = sqrt_s G sqrt_s^T.
        if use_f32:
            ss32 = sqrt_s.astype(np.float32)
            g32 = gram.astype(np.float32)
            bb_t = (ss32[:, None] * g32) * ss32[None, :]
            kkt32 = np.empty((n + 1, n + 1), dtype=np.float32)
            kkt32[:n, :n] = np.eye(n, dtype=np.float32) + bb_t
            kkt32[:n, n] = -ss32
            kkt32[n, :n] = ss32
            kkt32[n, n] = 0.0
            rhs32 = np.empty(n + 1, dtype=np.float32)
            rhs32[:n] = ss32 * (X32 @ g_w.astype(np.float32))
            rhs32[n] = np.float32(g_b)
            try:
                sol = np.linalg.solve(kkt32, rhs32).astype(np.float64)
            except np.linalg.LinAlgError:
                sol = np.linalg.lstsq(kkt32, rhs32, rcond=None)[0].astype(np.float64)
        else:
            bb_t = (sqrt_s[:, None] * gram) * sqrt_s[None, :]
            kkt = np.empty((n + 1, n + 1), dtype=np.float64)
            kkt[:n, :n] = eye_n + bb_t
            kkt[:n, n] = -sqrt_s
            kkt[n, :n] = sqrt_s
            kkt[n, n] = 0.0
            rhs = np.empty(n + 1, dtype=np.float64)
            rhs[:n] = sqrt_s * (X @ g_w)
            rhs[n] = g_b
            try:
                sol = np.linalg.solve(kkt, rhs)
            except np.linalg.LinAlgError:
                sol = np.linalg.lstsq(kkt, rhs, rcond=None)[0]
        if not np.all(np.isfinite(sol)):
            raise WakeError("logistic regression diverged (non-finite Newton step)")
        alpha = sol[:n]
        step_w = g_w - X.T @ (sqrt_s * alpha)
        step_b = float(sol[n])
        if not (np.all(np.isfinite(step_w)) and math.isfinite(step_b)):
            raise WakeError("logistic regression diverged (non-finite Newton step)")

        # Backtracking line search: the Newton step is a descent direction and
        # the L2-regularised objective is strictly convex, so a small alpha
        # always reduces it unless we are already at the optimum.
        alpha_ls = 1.0
        w_new = w - alpha_ls * step_w
        b_new = b - alpha_ls * step_b
        obj_new = objective(w_new, b_new)
        while (not math.isfinite(obj_new) or obj_new > prev_obj + 1e-12) and alpha_ls > 1e-8:
            alpha_ls *= 0.5
            w_new = w - alpha_ls * step_w
            b_new = b - alpha_ls * step_b
            obj_new = objective(w_new, b_new)
        if not math.isfinite(obj_new):
            break
        delta = max(float(np.max(np.abs(alpha_ls * step_w))), abs(alpha_ls * step_b))
        w, b = w_new, b_new
        prev_obj = obj_new
        deltas.append(delta)
        iters_done = it
        if debug is not None:
            debug(
                f"newton iter {it:2d}: objective={prev_obj:.8f} "
                f"alpha={alpha_ls:g} delta={delta:.3e}"
            )
        if delta < float(tol):
            break

    info = {
        "iterations": iters_done,
        "objective": float(prev_obj),
        "deltas": deltas,
        "n_samples": int(n),
        "n_features": int(d),
        "C": float(C),
        "solver": "newton",
    }
    return w, float(b), info


def feature_windows_at(
    embeddings: np.ndarray,
    starts: Sequence[int],
    window_frames: int = WINDOW_FRAMES,
) -> np.ndarray:
    """Build flattened windows starting at the given frame indices."""
    emb = np.asarray(embeddings, dtype=np.float32)
    if emb.ndim != 2 or emb.shape[1] != EMBEDDING_DIM:
        raise WakeError(f"embeddings must be (T, {EMBEDDING_DIM}), got {emb.shape}")
    n = emb.shape[0]
    valid = [int(s) for s in starts if 0 <= int(s) and int(s) + window_frames <= n]
    if not valid:
        return np.zeros((0, window_frames * EMBEDDING_DIM), dtype=np.float32)
    return np.stack([emb[s : s + window_frames].reshape(-1) for s in valid]).astype(
        np.float32
    )


# ── JSON helpers ─────────────────────────────────────────────────────────────
def atomic_write_json(path: os.PathLike | str, data: Any, indent: Optional[int] = 2) -> None:
    """Write JSON atomically (temp file in the same dir + ``os.replace``)."""
    p = Path(path)
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_name(f".{p.name}.tmp.{os.getpid()}")
    try:
        text = json.dumps(data, ensure_ascii=False, indent=indent, allow_nan=False)
        tmp.write_text(text + "\n", encoding="utf-8")
        os.replace(tmp, p)
    finally:
        if tmp.exists():
            try:
                tmp.unlink()
            except OSError:
                pass
