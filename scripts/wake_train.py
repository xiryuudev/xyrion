#!/usr/bin/env python3
"""Xyrion in-app wake-word trainer.

Trains a small personal wake-phrase model from the clips the user recorded in
Settings → Voice & wake, augments them with synthetic TTS clips (Edge TTS
and/or local Piper) when available, and writes ``model.json`` + ``metrics.json``
for ``wake_custom.py`` (the runtime helper).

    wake_train.py --session-dir DIR --out-dir DIR --feature-dir DIR --phrase "Hei Xyrion"
                  [--synthetic auto|off] [--edge-tts BIN] [--piper BIN]
                  [--piper-model PATH]... [--json-out PATH] [--debug]

Session layout (created by Xyrion, one directory per training run)::

    <session>/pos/pos_01.wav .. pos_24.wav   2.0 s each, 16 kHz mono s16 (user)
    <session>/neg/neg_01.wav .. neg_05.wav   ~5 s each, 16 kHz mono s16 (user)
    <session>/synthetic/{pos,neg}/*.wav      written by this trainer

Any WAV sample rate / channel count / 8-16-24-32-bit PCM is accepted for the
user clips (downmixed and linearly resampled to 16 kHz mono).

Feature pipeline (shared with the runtime via ``wake_common.py``)
------------------------------------------------------------------
openWakeWord v0.5.1 feature models (melspectrogram.onnx + embedding_model.onnx,
Apache-2.0, © David Scripka; see wake_common.py): 80 ms frames -> 32-bin mel ->
96-dim speech embedding per 76-mel-frame window (80 ms stride).  A classifier
window is the last 16 embedding frames (16 x 96 = 1536 features; each window
covers 1.96 s of audio and runtime scores it at every 80 ms chunk).

Training and evaluation windows are produced by
``FeatureModels.streaming_windows``: the same incremental streaming mel /
embedding computation the runtime uses, returning exactly the padding-free
windows from stream chunk 25 onward (row j = runtime window at chunk 25+j).
This matters because the openWakeWord mel model normalises per call, so its
streaming (chunk-by-chunk) features differ from whole-clip offline features;
training on streaming windows makes training, per-clip evaluation, ``--test-wav
SCORE`` and the live detector use identical feature vectors (verified: trainer
eval scores and ``--test-wav SCORE`` agree to 1e-6).  The runtime skips the
first 24 chunks (2.0 s warm-up; see WARMUP_CHUNKS in wake_common.py) because
those windows contain the mel buffer's initial padding and are not represented
in training; the first scored window is chunk 25 (covers 0.0-1.96 s).

Training set (balanced, runtime-aligned)
----------------------------------------
* Positives: user ``pos/*.wav`` (train split) + embedded-phrase and standalone
  synthetic positives.  Each positive waveform is padded to >= 2.0 s and
  augmented with gain 0.7 / 1.3, mild Gaussian noise, +80 ms start-shift
  (prepend silence) and -80 ms start-shift (trim up to 80 ms of leading
  silence and pad the end); ``orig`` keeps the full 1.5 s trailing context,
  augmented variants only need 0.45 s.  A speech-activity estimate finds the
  utterance start/end and only windows that actually contain the phrase are
  kept, at 80 ms-spaced starts (j=0..a0/80ms, capped at 3 per variant) — so the
  phrase is trained at several positions within the 2 s context, like runtime
  windows.  Synthetic positives use the original waveform only.  Windows are
  de-duplicated.
* Negatives: user ``neg/*.wav`` (train split) + synthetic negatives.  Negatives
  are trained as *full-context sliding windows*: the clip is padded to >= 2.0 s
  and a further 1.5 s of trailing silence is appended (exactly what --test-wav
  and live trailing audio look like), and **every** padding-free runtime window
  (stride 1, 80 ms spacing, from chunk 25 to the end) is a negative example —
  including windows that cover only the tail of the sentence and the silence
  after it.  **Every** real user negative clip (fan recording, room tone,
  background speech) is additionally augmented with gain 0.5 / 0.7 / 1.3 / 1.5,
  mild Gaussian noise, a +80 ms start shift and a ``fanmix`` variant (the clip
  mixed with room/fan noise from the user's negatives at 12 dB SNR); windows
  are de-duplicated across variants, so the user's real mic/room domain is
  represented from many angles and still contributes every offset.  Capping
  negative windows was tried and rejected: gaps between sampled offsets let
  untrained offsets score 0.5-0.8 on known negatives.
* Fan/room robustness: the user's real model false-triggered on fan noise, so
  (a) real user-negative windows are weighted 4x synthetic ones (see below),
  (b) every synthetic positive and negative clip is mixed with the user's real
  negative audio (fan/room noise) at 15/20/25 dB SNR (deterministic per clip),
  and (c) the threshold must keep a safety margin above the *augmented* user
  negatives.  With fan chunks as user negatives the model scores unseen fan
  chunks near 0 (see report), and the runtime adds an energy/noise gate as a
  second line of defence.
* Synthetic clips are used for training only, never for evaluation.
* Every TTS voice used in the evaluation set is balanced across positive and
  negative synthetic clips, so the classifier cannot learn "voice X = wake
  word".  The embedded and near-miss variants are described below.
* Class balance: each positive *clip* contributes a fixed total weight (user
  and synthetic clips weight 1.0 each, split evenly over its windows); total
  negative weight is ``NEG_TO_POS_WEIGHT_RATIO`` (2.0) x total positive weight.
  Inside the negative class, real user-negative windows carry
  ``NEG_USER_TO_SYNTH_WEIGHT`` (4.0) x the per-window weight of synthetic
  negatives, so the user's real room/mic/voice domain dominates even with many
  TTS background clips; with ``--synthetic off`` all negative weight goes to the
  user's windows.  The trainer reports window counts and effective weights.
* Held-out evaluation split (last clips by natural filename order): user
  positives: ``min(5, max(2, round(n_pos/5)))`` (5 of 24); user negatives:
  last 2 (1 when only 2, 0 when only 1).  Synthetic clips are excluded.

Classifier
----------
L2-regularised logistic regression on standardised features, implemented in
pure numpy (``C = 0.1``, same objective convention as scikit-learn's
``LogisticRegression(C=0.1)``).  Small/medium sets use damped Newton / IRLS
solved through an exact Woodbury/KKT reformulation (O(N^2 D + N^3) per step);
sets with N >= 1000 (the hardened trainer's heavily augmented negatives) use
L-BFGS on the identical objective (O(N D) per iteration), verified against the
Newton optimum to ~1e-8 objective.
Deterministic (fixed seeds for the noise augmentation, zero-initialised
Newton).  Runtime scoring is ``sigmoid((x - mean)/std . weights + bias)``.

Threshold selection (all user negatives + augmented negatives + safety margin)
-----------------------------------------------------------------------------
Candidate thresholds 0.30, 0.35, ... 0.90.  For each candidate:
  * recall = fraction of held-out user positive clips whose per-clip max
    score reaches the threshold (target >= 0.8);
  * false positives on **all** user negatives (train + held-out, original
    clips) and on the **augmented** user negatives (train negatives with
    gain 0.5/0.7/1.3/1.5, noise, +80 ms shift, fan-mix variants) — both
    targets == 0.
A candidate is feasible when recall >= 0.8 and both FP counts are 0.  Among
feasible candidates, the trainer requires a safety margin ``NEG_MARGIN_TARGET``
(0.12) above the highest original/augmented user-negative score; if one or more
candidates meet that, it picks the one closest to the midpoint between the
lowest held-out positive score and the highest negative score (ties -> higher
threshold); mode ``recall>=0.8&neg_fp=0&margin>=0.12``.  If no candidate meets
the margin, the feasible candidate with the largest margin is chosen (mode
``recall>=0.8&neg_fp=0 (margin<0.12)``); if no candidate is feasible the best
available is reported as-is.  ``score_aug_neg_max`` /
``margin_above_strong_neg_max`` / ``margin_warning`` / the full scan are written
to metrics.json.  The real user's fan/room negatives (and their gain/noise/
shift/fan-mix variants) must therefore sit safely below the threshold before a
model is accepted.

stdout protocol (machine readable; everything else goes to stderr)
------------------------------------------------------------------
    PROGRESS <0-100> <short message>     flushed as work progresses
    RESULT <json>                        exactly one line, at the end

``RESULT`` fields (exactly 12): phrase, trained_at (local
``YYYY-MM-DD HH:MM:SS``), recall, pos_hits, pos_total (held-out user
positive clips), false_positives, neg_total (held-out user negative clips),
threshold, synthetic_pos, synthetic_neg, train_seconds (total wall-clock,
including synthetic TTS), model_path (absolute).  On error: ``ERROR <message>``
on stderr and exit 1.

Synthetic TTS (``--synthetic auto``, default)
---------------------------------------------
* Edge TTS (``--edge-tts BIN`` when given; otherwise ``shutil.which`` /
  ``~/.local/bin/edge-tts``), four voices: ``id-ID-GadisNeural``,
  ``id-ID-ArdiNeural``, ``en-US-AriaNeural`` and ``en-US-GuyNeural``.
  All four appear in both positives and negatives:
    - positives: phrase + ``Hai ...`` / ``Hey ...`` variants per voice (12) plus
      the embedded carrier sentence ``Tolong <phrase> buka browser ya.`` for two
      contrasting voices (Gadis, Guy) (2) -> 14 clips;
    - negatives: 10 background / TV / YouTube phrases per voice (40) —
      ``Terima kasih telah menonton!``, ``Terima kasih.``, ``Jangan lupa like,
      comment, dan subscribe.``, ``Sampai jumpa di video berikutnya.``,
      ``Halo semuanya apa kabar``, ``Halo semuanya apa kabar?``, ``Maaf, saya
      tidak mengerti.``, ``Apa kabar hari ini?``, ``Selamat pagi semuanya.``,
      ``Hmm.`` — plus 2 ordinary sentences per voice (``Tolong buka browser dan
      cari berita.``, ``Jangan lupa makan siang ya.``) (8) and both near-miss
      phrases ``Hey Siri`` / ``Hey Jarvis`` for every voice (8) -> 56 clips.
  Each call: ``edge-tts --voice ... --text ... --write-media out.mp3`` then
  ``ffmpeg`` decodes to 16 kHz mono WAV.  If ``--edge-tts`` is given explicitly
  and is not usable, Edge is disabled (no PATH fallback).
* Piper (``--piper BIN`` when given; otherwise ``shutil.which`` /
  ``~/.local/bin/piper``): for every existing ``--piper-model PATH`` (repeated
  or glob-expandable): 5 positive clips (phrase, ``Hai``/``Hey`` variants,
  embedded sentence) and 11 negative clips (7 background phrases incl.
  ``Terima kasih telah menonton!``/``Terima kasih.``/``Hmm.``, 2 ordinary
  sentences, both near-miss phrases), each via ``piper -m MODEL -f out.wav``
  with the text on stdin.  Missing models are skipped.  With the usual two
  Piper models (news, goreng) that is 10 positive + 22 negative clips.
* Totals for "Hei Xyrion" with 2 Piper models: 24 positive + 78 negative = 102
  clips.  Calls run concurrently (up to 10 workers) with a 15 s per-call
  timeout and a 90 s total synthetic budget; when the machine is heavily loaded
  some Piper calls can hit the timeout and are skipped (progress shows the
  count), and training continues with the clips that succeeded.  Any TTS failure (missing binary, network,
  timeout, missing model) is skipped with a progress message and never fails
  the training run; training continues with the user's clips.
* ``--synthetic off`` never invokes TTS and does not read the synthetic dir;
  only user clips are used (the real user negatives still get all augmentations
  and carry all negative weight).

Training cost (as measured on the 16-core test box under shared load):
synthetic TTS ~55-65 s (auto, 102 clips), feature extraction ~35-50 s with a
5 s fan-negative session (more user-negative variants + streaming extraction),
fit ~2-6 s (L-BFGS for N >= 1000; Newton for smaller sets), total ~95-115 s
with synthetic and ~15-25 s with ``--synthetic off``.  Extraction dominates because
streaming features need one mel call per 80 ms chunk and the mel model is
batch-normalised (batched mel calls do not equal per-chunk calls); embedding
calls are batched and exact.  The fit uses exact Newton/Woodbury for
N < LBFGS_MIN_SAMPLES and L-BFGS on the identical convex objective above that
(verified against Newton to ~1e-8 objective).

Outputs
-------
* ``<out-dir>/model.json``: version, phrase, trained_at, threshold,
  window_frames (16), feature_dim (96), standardization {mean, std}, weights,
  bias, metrics, synthetic {pos, neg}.  Self-contained for the runtime (only
  the feature ONNX models are needed alongside it).
* ``<out-dir>/metrics.json``: the RESULT fields plus diagnostics (all-neg FP,
  held-out sizes, threshold scan + margins, per-clip scores, window counts /
  weights, timings, etc.).
* ``--json-out PATH``: the same metrics JSON, additionally written to PATH.

Only the standard library + numpy + onnxruntime are required (no
openwakeword/sklearn/torch/TFLite).  Runs under the wake venv created by
``scripts/setup-wake-kws.sh``.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import glob
import json
import math
import os
import shutil
import subprocess
import sys
import tempfile
import time
import traceback
import zlib
from datetime import datetime
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

# Make `import wake_common` work no matter where the script is invoked from
# (Xyrion materializes all three helpers side by side in <data>/tools/).
sys.path.insert(0, str(Path(__file__).resolve().parent))

# Import wake_common first: it pins BLAS to one thread before numpy loads.
import wake_common as wc

import numpy as np

# ── Training configuration ───────────────────────────────────────────────────
SAMPLE_RATE = wc.SAMPLE_RATE

# Positive data: pad short clips to >= 2.0 s; the original variant gets 1.5 s of
# trailing silence, which is exactly the context used by --test-wav and by the
# trainer's evaluation pass (so training/eval/runtime windows line up).
POSITIVE_MIN_SECONDS = 2.0
POSITIVE_CONTEXT_SILENCE = 1.5
POSITIVE_AUG_TRAILING_SILENCE = 0.45
NEGATIVE_MIN_SECONDS = 2.0
NEGATIVE_TRAILING_SILENCE = 1.5

# Positive augmentation: gains, mild noise and an 80 ms start shift.  The
# "-80 ms" side (phrase earlier in the context) is covered by choosing context
# window starts j > 0 in positive_window_starts(); "+80 ms" additionally
# prepends 80 ms of silence so phrases slightly later in the context are seen.
AUGMENT_GAINS = (0.7, 1.3)
AUGMENT_NOISE_SIGMA = 0.010  # additive white Gaussian noise (~-40 dBFS)
AUGMENT_SHIFT_SECONDS = 0.08
POS_MAX_WINDOWS_PER_VARIANT = 3  # speech-aware context starts kept per variant

# Negative data: full-context sliding windows (stride 1 = every 80 ms start).
# Real user negatives are the only examples from the user's actual microphone,
# room and voice, so every user negative clip gets gain/noise/shift variants
# (windows are de-duplicated across variants; the plus/minus 80 ms shifts mostly
# duplicate interior sliding-window offsets and only add boundary windows).
# Short sessions gain robustness; long ones (5 x 5 s) make the real-room domain
# dominate the negative class.
NEGATIVE_GAINS = (0.5, 0.7, 1.3, 1.5)
NEGATIVE_EXTRA_VARIANTS = (
    "gain0.5",
    "gain0.7",
    "gain1.3",
    "gain1.5",
    "noise",
    "shift+80ms",
    "fanmix",
)
NEGATIVE_NOISE_SIGMA = AUGMENT_NOISE_SIGMA
# Room/fan noise mixed into synthetic clips and into a "fanmix" user-negative
# variant (SNR = speech RMS / noise RMS; lower dB = louder noise).
SYNTH_NOISE_SNRS = (15.0, 20.0, 25.0)
NEGATIVE_FANMIX_SNR_DB = 12.0
# Negative windows are never capped: every full-context window (stride 1, all
# offsets) is used.  Capping was tried and rejected because gaps between sampled
# offsets let untrained runtime offsets score 0.5-0.8 on known negatives.

# Class weights: each positive clip has total weight 1.0 (split over its
# windows); total negative weight = ratio * total positive weight.  Inside the
# negative class, real user-negative windows carry NEG_USER_TO_SYNTH_WEIGHT x
# the per-window weight of synthetic-negatives, so the user's real acoustic
# domain dominates even when many TTS background clips are present.  With
# --synthetic off all negative weight goes to the user windows.
POS_USER_CLIP_WEIGHT = 1.0
POS_SYNTH_CLIP_WEIGHT = 1.0
NEG_TO_POS_WEIGHT_RATIO = 2.0
NEG_USER_TO_SYNTH_WEIGHT = 4.0
# Threshold safety margin above the highest *augmented* user-negative score.
NEG_MARGIN_TARGET = 0.12

LOGREG_C = 0.1  # L2 strength (sklearn convention: 0.5||w||^2 + C*sum sw*loss)
LOGREG_MAX_ITER = 60
TRAIN_SEED = 0x585952  # "XYR"; deterministic noise augmentation

# Threshold selection.
THRESHOLD_TARGET_RECALL = 0.8
THRESHOLD_MIN_MARGIN = 0.05

# Synthetic TTS configuration.
# All six TTS voices used by the evaluation set (id-ID Gadis/Ardi, en-US
# Aria/Guy, Piper news/goreng) are balanced across synthetic positives and
# negatives so the classifier cannot learn "voice X = wake word".
EDGE_VOICES = (
    "id-ID-GadisNeural",
    "id-ID-ArdiNeural",
    "en-US-AriaNeural",
    "en-US-GuyNeural",
)
# The embedded carrier sentence is synthesized for two contrasting voices
# (one Indonesian female, one English male); it generalises to the others.
EDGE_EMBED_VOICES = (
    "id-ID-GadisNeural",
    "en-US-GuyNeural",
)
# Ordinary non-wake sentences (kept from the original eval set).
EDGE_ORDINARY_NEG_SENTENCES = (
    "Tolong buka browser dan cari berita.",
    "Jangan lupa makan siang ya.",
)
# Background / TV / YouTube speech that commonly plays while Xyrion listens.
# The user's real model false-triggered every 3-5 s on YouTube audio; STT heard
# "Terima kasih telah menonton!", "Terima kasih." and "Hmm.".  Includes short
# fillers, common sign-offs/CTAs and near-miss "Halo semuanya ..." phrases.
BACKGROUND_NEG_SENTENCES = (
    "Terima kasih telah menonton!",
    "Terima kasih.",
    "Jangan lupa like, comment, dan subscribe.",
    "Sampai jumpa di video berikutnya.",
    "Halo semuanya apa kabar",  # exact sentence from the original eval set
    "Halo semuanya apa kabar?",
    "Maaf, saya tidak mengerti.",
    "Apa kabar hari ini?",
    "Selamat pagi semuanya.",
    "Hmm.",
)
# Piper voices (news/goreng) get the six most important background phrases plus
# the exact "Halo semuanya apa kabar" clip; Edge voices get the full list.
PIPER_BACKGROUND_SENTENCES = (
    "Terima kasih telah menonton!",
    "Terima kasih.",
    "Jangan lupa like, comment, dan subscribe.",
    "Sampai jumpa di video berikutnya.",
    "Halo semuanya apa kabar",
    "Maaf, saya tidak mengerti.",
    "Hmm.",
)
# Both near-miss phrases for every Edge voice (near-miss "Hey Siri"/"Hey
# Jarvis" are the strongest false-trigger candidates for "Hey Xyrion").
EDGE_NEAR_MISS = tuple(
    (voice, phrase)
    for voice in EDGE_VOICES
    for phrase in ("Hey Siri", "Hey Jarvis")
)
PIPER_NEAR_MISS = ("Hey Siri", "Hey Jarvis")
PER_CALL_TIMEOUT_SECONDS = 15.0
SYNTHETIC_TOTAL_BUDGET_SECONDS = 90.0
SYNTHETIC_WORKERS = 10
TTS_MIN_SECONDS = 0.25
TTS_MAX_SECONDS = 20.0
TTS_SAMPLE_RATE = wc.SAMPLE_RATE

MODEL_FILENAME = "model.json"
METRICS_FILENAME = "metrics.json"


# ── Pretty output / progress protocol ────────────────────────────────────────
class Progress:
    """Emits ``PROGRESS <0-100> <message>`` lines to stdout (monotonic)."""

    def __init__(self) -> None:
        self.last = -1

    def __call__(self, pct: float, message: str) -> None:
        value = int(round(max(0.0, min(100.0, float(pct)))))
        if value < self.last:
            value = self.last
        self.last = value
        text = " ".join(str(message).split())  # single line, collapsed spaces
        if len(text) > 180:
            text = text[:177] + "..."
        print(f"PROGRESS {value} {text}", flush=True)


def _dbg(debug: bool, message: str) -> None:
    if debug:
        print(f"wake_train: {message}", file=sys.stderr, flush=True)


def _warn(message: str) -> None:
    print(f"wake_train: warning: {message}", file=sys.stderr, flush=True)


# ── CLI ──────────────────────────────────────────────────────────────────────
_EPILOG = """\
Examples:
  wake_train.py --session-dir ~/.local/share/xyrion/wake-training/2026-12-20-0900 \\
                --out-dir ~/.local/share/xyrion/models/wake-custom \\
                --feature-dir ~/.local/share/xyrion/models/wake-oww \\
                --phrase "Hei Xyrion" --synthetic auto
  wake_train.py --session-dir ./session --out-dir ./model --feature-dir ./oww \\
                --phrase "Hei Xyrion" --synthetic off --debug
"""


class _Parser(argparse.ArgumentParser):
    """ArgumentParser that reports errors as `ERROR <message>` (exit 1)."""

    def error(self, message: str) -> None:  # type: ignore[override]
        print(f"ERROR {message}", file=sys.stderr, flush=True)
        raise SystemExit(1)


def build_parser() -> argparse.ArgumentParser:
    parser = _Parser(
        prog="wake_train.py",
        description="Train Xyrion's personal wake-word model from recorded clips "
        "(openWakeWord features + pure-numpy logistic regression).",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=_EPILOG,
    )
    parser.add_argument(
        "--session-dir",
        required=True,
        metavar="DIR",
        help="training session directory containing pos/*.wav and neg/*.wav",
    )
    parser.add_argument(
        "--out-dir",
        required=True,
        metavar="DIR",
        help="output directory for model.json and metrics.json (created if missing)",
    )
    parser.add_argument(
        "--feature-dir",
        default=None,
        metavar="DIR",
        help="directory holding melspectrogram.onnx + embedding_model.onnx "
        "(default: <out-dir>/../wake-oww, then <data>/models/wake-oww)",
    )
    parser.add_argument(
        "--phrase",
        required=True,
        metavar="TEXT",
        help="wake phrase the user was asked to say (e.g. 'Hei Xyrion')",
    )
    parser.add_argument(
        "--synthetic",
        choices=("auto", "off"),
        default="auto",
        help="synthetic TTS augmentation: 'auto' (default; use Edge TTS/Piper "
        "when available, otherwise skip) or 'off' (no synthetic clips at all)",
    )
    parser.add_argument(
        "--edge-tts",
        default=None,
        metavar="BIN",
        help="edge-tts binary. When given explicitly it is authoritative: if it "
        "is not usable, Edge TTS is disabled (no PATH fallback). When omitted, "
        "the trainer looks on PATH and in ~/.local/bin.",
    )
    parser.add_argument(
        "--piper",
        default=None,
        metavar="BIN",
        help="piper binary. When given explicitly it is authoritative; when "
        "omitted, the trainer looks on PATH and in ~/.local/bin.",
    )
    parser.add_argument(
        "--piper-model",
        action="extend",
        nargs="+",
        default=[],
        metavar="PATH",
        help="Piper voice model(s) (.onnx); may be repeated and may contain "
        "glob patterns. Missing/non-existent models are skipped.",
    )
    parser.add_argument(
        "--json-out",
        default=None,
        metavar="PATH",
        help="additionally write the full metrics JSON to this path",
    )
    parser.add_argument(
        "--debug",
        action="store_true",
        help="write detailed diagnostics to stderr (stdout stays PROGRESS/RESULT only)",
    )
    return parser


# ── Session loading / split ──────────────────────────────────────────────────
def list_wav_files(directory: Path) -> List[Path]:
    """Return WAV files in `directory`, naturally sorted (missing dir -> [])."""
    if not directory.is_dir():
        return []
    files = [
        p for p in directory.iterdir() if p.is_file() and p.suffix.lower() == ".wav"
    ]
    return sorted(files, key=lambda p: wc.natural_sort_key(p.name))


def load_clip_list(
    directory: Path,
    debug: bool,
) -> List[Tuple[str, np.ndarray]]:
    """Read every WAV in `directory` as 16 kHz mono int16; skip unreadable files."""
    clips: List[Tuple[str, np.ndarray]] = []
    for path in list_wav_files(directory):
        try:
            pcm = wc.read_wav_16k_int16(path)
        except wc.WakeError as exc:
            _warn(f"melewati {path}: {exc}")
            _dbg(debug, f"skip unreadable {path}: {exc}")
            continue
        if pcm.size == 0:
            _warn(f"melewati {path}: tidak berisi sampel audio")
            continue
        clips.append((path.name, pcm))
    return clips


def holdout_counts(n_pos: int, n_neg: int) -> Tuple[int, int]:
    """How many of the last user clips to hold out for evaluation.

    Positives: min(5, max(2, round(n_pos/5))) for n_pos >= 8 (5 of 24, 2 of 12),
    fewer (max 2) for tiny sessions, never leaving zero training positives.
    Negatives: last 2 (1 when only 2 clips, 0 when only 1) so at least one
    negative stays in training.
    """
    if n_pos <= 1:
        hp = 0
    elif n_pos < 8:
        hp = min(2, max(1, n_pos // 2))
        hp = min(hp, n_pos - 1)
    else:
        hp = min(5, max(2, int(round(n_pos / 5.0))))
        hp = min(hp, n_pos - 1)
    if n_neg <= 1:
        hn = 0
    elif n_neg == 2:
        hn = 1
    else:
        hn = 2
    return hp, hn


# ── Phrase variants ──────────────────────────────────────────────────────────
def phrase_variants(phrase: str) -> List[str]:
    """Return the phrase plus spelling variants (Hei/Hai/Hey + rest).

    For "Hei Xyrion": ["Hei Xyrion", "Hai Xyrion", "Hey Xyrion"].  A phrase that
    does not start with Hei/Hai/Hey has no variants (just itself).
    """
    clean = " ".join(str(phrase).split())
    if not clean:
        return [clean]
    low = clean.lower()
    for prefix, swaps in (
        ("hei ", ("Hai ", "Hey ")),
        ("hai ", ("Hei ", "Hey ")),
        ("hey ", ("Hei ", "Hai ")),
    ):
        if low.startswith(prefix):
            rest = clean[len(prefix) :]
            return [clean] + [swap + rest for swap in swaps]
    return [clean]


def embedded_phrase_text(phrase: str) -> str:
    """Carrier sentence with the wake phrase embedded early ("Tolong <phrase> ...")."""
    clean = " ".join(str(phrase).split())
    return f"Tolong {clean} buka browser ya."


# ── TTS binary / model resolution ────────────────────────────────────────────
def _resolve_bin(explicit: Optional[str], name: str) -> Optional[str]:
    """Resolve a TTS binary.

    If `explicit` was given it is authoritative (no PATH fallback): the value
    may be a path or a bare command name; when it is not usable, return None.
    When omitted, look on PATH and in ~/.local/bin.
    """
    if explicit is not None:
        raw = str(explicit).strip()
        if not raw:
            return None
        p = Path(raw).expanduser()
        if p.is_file() and os.access(p, os.X_OK):
            return str(p)
        if "/" not in raw and os.sep not in raw:
            found = shutil.which(raw)
            if found:
                return found
        return None
    found = shutil.which(name)
    if found:
        return found
    local = Path.home() / ".local" / "bin" / name
    if local.is_file() and os.access(local, os.X_OK):
        return str(local)
    return None


def resolve_ffmpeg() -> Optional[str]:
    """Locate ffmpeg (needed to decode Edge TTS mp3 output)."""
    return shutil.which("ffmpeg")


def expand_piper_models(values: Sequence[str], debug: bool = False) -> List[str]:
    """Expand --piper-model values (paths, directories, globs) to existing files."""
    out: List[str] = []
    seen = set()
    for raw in values or []:
        text = str(raw).strip()
        if not text:
            continue
        expanded = os.path.expanduser(text)
        if any(ch in text for ch in "*?["):
            matches = sorted(glob.glob(expanded))
        else:
            p = Path(expanded)
            if p.is_dir():
                matches = sorted(glob.glob(str(p / "*.onnx")))
            else:
                matches = [expanded]
        for m in matches:
            mp = Path(m)
            if not mp.is_file() or mp.stat().st_size <= 0:
                _dbg(debug, f"piper model dilewati (tidak ada/kosong): {mp}")
                continue
            config = mp.with_name(mp.name + ".json")
            if not config.is_file():
                _dbg(debug, f"piper model dilewati (config .onnx.json tidak ada): {mp}")
                continue
            resolved = str(mp.resolve())
            if resolved not in seen:
                seen.add(resolved)
                out.append(resolved)
    return out


# ── Synthetic TTS jobs ───────────────────────────────────────────────────────
def build_tts_jobs(
    phrase: str,
    session_dir: Path,
    edge_bin: Optional[str],
    ffmpeg_bin: Optional[str],
    piper_bin: Optional[str],
    piper_models: Sequence[str],
    debug: bool = False,
) -> Tuple[List[Dict[str, Any]], List[str]]:
    """Build the deterministic list of TTS jobs + human-readable skip reasons."""
    synth_dir = session_dir / "synthetic"
    pos_dir = synth_dir / "pos"
    neg_dir = synth_dir / "neg"
    variants = phrase_variants(phrase)
    embedded = embedded_phrase_text(phrase)
    jobs: List[Dict[str, Any]] = []
    reasons: List[str] = []

    if edge_bin and ffmpeg_bin:
        n = 0
        for voice in EDGE_VOICES:
            texts = list(variants) + ([embedded] if voice in EDGE_EMBED_VOICES else [])
            for text in texts:
                n += 1
                jobs.append(
                    {
                        "engine": "edge",
                        "polarity": "pos",
                        "text": text,
                        "voice": voice,
                        "out": pos_dir / f"edge_pos_{n:02d}.wav",
                        "index": len(jobs),
                        "label": f"Edge positif {voice}",
                    }
                )
        n = 0
        for voice in EDGE_VOICES:
            for text in BACKGROUND_NEG_SENTENCES:
                n += 1
                jobs.append(
                    {
                        "engine": "edge",
                        "polarity": "neg",
                        "text": text,
                        "voice": voice,
                        "out": neg_dir / f"edge_neg_{n:02d}.wav",
                        "index": len(jobs),
                        "label": f"Edge latar {voice}",
                    }
                )
        for voice in EDGE_VOICES:
            for text in EDGE_ORDINARY_NEG_SENTENCES:
                n += 1
                jobs.append(
                    {
                        "engine": "edge",
                        "polarity": "neg",
                        "text": text,
                        "voice": voice,
                        "out": neg_dir / f"edge_neg_{n:02d}.wav",
                        "index": len(jobs),
                        "label": f"Edge negatif {voice}",
                    }
                )
        for voice, text in EDGE_NEAR_MISS:
            n += 1
            jobs.append(
                {
                    "engine": "edge",
                    "polarity": "neg",
                    "text": text,
                    "voice": voice,
                    "out": neg_dir / f"edge_neg_{n:02d}.wav",
                    "index": len(jobs),
                    "label": f"Edge near-miss {voice}",
                }
            )
    else:
        if not edge_bin:
            reasons.append("Edge TTS tidak ditemukan")
        if not ffmpeg_bin:
            reasons.append("ffmpeg tidak ditemukan (Edge TTS dilewati)")

    if piper_bin and piper_models:
        for mi, model in enumerate(piper_models):
            model_name = Path(model).stem
            pos_texts = list(variants) + [embedded]
            for pi, text in enumerate(pos_texts):
                jobs.append(
                    {
                        "engine": "piper",
                        "polarity": "pos",
                        "text": text,
                        "model": model,
                        "out": pos_dir / f"piper_pos_{mi + 1:02d}_{pi + 1:02d}.wav",
                        "index": len(jobs),
                        "label": f"Piper positif {model_name}",
                    }
                )
            neg_texts = (
                list(PIPER_BACKGROUND_SENTENCES)
                + list(EDGE_ORDINARY_NEG_SENTENCES)
                + list(PIPER_NEAR_MISS)
            )
            for ni, text in enumerate(neg_texts):
                jobs.append(
                    {
                        "engine": "piper",
                        "polarity": "neg",
                        "text": text,
                        "model": model,
                        "out": neg_dir / f"piper_neg_{mi + 1:02d}_{ni + 1:02d}.wav",
                        "index": len(jobs),
                        "label": f"Piper negatif {model_name}",
                    }
                )
    else:
        if not piper_bin:
            reasons.append("Piper tidak ditemukan")
        elif not piper_models:
            reasons.append("model Piper tidak ditemukan")

    _dbg(
        debug,
        f"tts: edge_bin={edge_bin} ffmpeg={ffmpeg_bin} piper_bin={piper_bin} "
        f"piper_models={len(piper_models)} -> {len(jobs)} job(s), "
        f"skip reasons={reasons}",
    )
    return jobs, reasons


def _clip_audio(pcm: np.ndarray) -> np.ndarray:
    """Validate/cap a decoded TTS clip; raise ValueError when unusable."""
    seconds = pcm.size / float(TTS_SAMPLE_RATE)
    if seconds < TTS_MIN_SECONDS:
        raise ValueError(f"audio terlalu pendek ({seconds:.2f} dtk)")
    if seconds > TTS_MAX_SECONDS:
        pcm = pcm[: int(TTS_MAX_SECONDS * TTS_SAMPLE_RATE)]
    return pcm


def _run_subprocess(
    cmd: Sequence[str],
    timeout: float,
    stdin_bytes: Optional[bytes] = None,
) -> Tuple[int, str]:
    """Run a TTS subprocess; return (returncode, short stderr text)."""
    try:
        proc = subprocess.run(
            list(cmd),
            input=stdin_bytes,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=max(0.2, float(timeout)),
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise TimeoutError(f"timeout {float(timeout):.1f} dtk") from exc
    except FileNotFoundError as exc:
        raise RuntimeError(f"binary tidak ditemukan: {cmd[0]}") from exc
    except OSError as exc:
        raise RuntimeError(f"gagal menjalankan {cmd[0]}: {exc}") from exc
    err = (proc.stderr or b"").decode("utf-8", "replace").strip()
    if len(err) > 300:
        err = "..." + err[-297:]
    return proc.returncode, err


def run_tts_job(
    job: Dict[str, Any],
    tmp_dir: Path,
    edge_bin: Optional[str],
    ffmpeg_bin: Optional[str],
    piper_bin: Optional[str],
    deadline: float,
) -> Tuple[bool, str, float, Optional[str]]:
    """Execute one synthetic TTS job; never raises.

    Returns ``(ok, message, seconds, out_path)``.  All failures (missing
    binary, network error, timeout, undecodable audio, budget exhausted) are
    reported as ``ok=False`` so the caller can skip the clip and continue.
    """
    started = time.monotonic()
    out_path = job["out"]
    engine = job["engine"]
    text = job["text"]
    short_text = text if len(text) <= 28 else text[:25] + "..."
    try:
        remaining = deadline - time.monotonic()
        if remaining < 0.5:
            return False, "batas waktu sintetis habis", time.monotonic() - started, None
        timeout = min(PER_CALL_TIMEOUT_SECONDS, remaining)
        tag = f"{engine}_{job['index']:02d}"
        if engine == "edge":
            if not edge_bin or not ffmpeg_bin:
                return False, "Edge TTS/ffmpeg tidak tersedia", 0.0, None
            mp3 = tmp_dir / f"{tag}.mp3"
            rc, err = _run_subprocess(
                [edge_bin, "--voice", job["voice"], "--text", text, "--write-media", str(mp3)],
                timeout=timeout,
            )
            if rc != 0:
                raise RuntimeError(f"edge-tts gagal (exit {rc}): {err or 'tanpa pesan'}")
            if not mp3.is_file() or mp3.stat().st_size <= 0:
                raise RuntimeError("edge-tts tidak menghasilkan file media")
            remaining = deadline - time.monotonic()
            if remaining < 0.5:
                return False, "batas waktu sintetis habis setelah Edge TTS", time.monotonic() - started, None
            decoded = tmp_dir / f"{tag}.decoded.wav"
            rc, err = _run_subprocess(
                [
                    ffmpeg_bin,
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-i",
                    str(mp3),
                    "-ar",
                    str(TTS_SAMPLE_RATE),
                    "-ac",
                    "1",
                    "-c:a",
                    "pcm_s16le",
                    str(decoded),
                ],
                timeout=min(PER_CALL_TIMEOUT_SECONDS, remaining),
            )
            if rc != 0:
                raise RuntimeError(f"ffmpeg gagal mendekode mp3 (exit {rc}): {err or 'tanpa pesan'}")
            pcm = wc.read_wav_16k_int16(decoded)
            pcm = _clip_audio(pcm)
            wc.write_wav_mono16k(out_path, pcm)
            seconds = pcm.size / float(TTS_SAMPLE_RATE)
            return True, f"Edge {job['polarity']} {job['voice']} ({seconds:.1f} dtk)", time.monotonic() - started, str(out_path)
        if engine == "piper":
            if not piper_bin:
                return False, "Piper tidak tersedia", 0.0, None
            raw_wav = tmp_dir / f"{tag}.raw.wav"
            rc, err = _run_subprocess(
                [piper_bin, "-m", job["model"], "-f", str(raw_wav)],
                timeout=timeout,
                stdin_bytes=text.encode("utf-8"),
            )
            if rc != 0:
                raise RuntimeError(f"piper gagal (exit {rc}): {err or 'tanpa pesan'}")
            if not raw_wav.is_file() or raw_wav.stat().st_size <= 0:
                raise RuntimeError("piper tidak menghasilkan file WAV")
            pcm = wc.read_wav_16k_int16(raw_wav)
            pcm = _clip_audio(pcm)
            wc.write_wav_mono16k(out_path, pcm)
            seconds = pcm.size / float(TTS_SAMPLE_RATE)
            return True, f"Piper {job['polarity']} {Path(job['model']).stem} ({seconds:.1f} dtk)", time.monotonic() - started, str(out_path)
        return False, f"engine tidak dikenal: {engine}", time.monotonic() - started, None
    except TimeoutError as exc:
        return False, f"timeout {text!r}: {exc}", time.monotonic() - started, None
    except Exception as exc:  # noqa: BLE001 - TTS failures must never abort training
        return False, f"gagal ({short_text}): {exc}", time.monotonic() - started, None


def prepare_synthetic_dirs(session_dir: Path, debug: bool = False) -> None:
    """(Re)create session/synthetic/{pos,neg} and drop stale wav/mp3 from prior runs."""
    synth_dir = session_dir / "synthetic"
    for sub in (synth_dir / "pos", synth_dir / "neg"):
        sub.mkdir(parents=True, exist_ok=True)
        removed = 0
        for p in sub.iterdir():
            if p.is_file() and p.suffix.lower() in (".wav", ".mp3", ".tmp"):
                try:
                    p.unlink()
                    removed += 1
                except OSError:
                    pass
        _dbg(debug, f"synthetic dir {sub}: bersih (hapus {removed} file lama)")


def generate_synthetic(
    session_dir: Path,
    phrase: str,
    edge_arg: Optional[str],
    piper_arg: Optional[str],
    piper_model_args: Sequence[str],
    progress: Progress,
    debug: bool = False,
) -> Tuple[List[str], List[str], float, List[str]]:
    """Generate synthetic TTS clips; returns (pos_paths, neg_paths, seconds, reasons).

    Never raises on TTS problems; logs progress and returns what succeeded.
    """
    started = time.monotonic()
    deadline = started + SYNTHETIC_TOTAL_BUDGET_SECONDS
    edge_bin = _resolve_bin(edge_arg, "edge-tts")
    piper_bin = _resolve_bin(piper_arg, "piper")
    ffmpeg_bin = resolve_ffmpeg()
    piper_models = expand_piper_models(piper_model_args, debug=debug)
    _dbg(debug, f"tts bins: edge={edge_bin} piper={piper_bin} ffmpeg={ffmpeg_bin} piper_models={piper_models}")

    prepare_synthetic_dirs(session_dir, debug=debug)
    jobs, reasons = build_tts_jobs(
        phrase, session_dir, edge_bin, ffmpeg_bin, piper_bin, piper_models, debug=debug
    )
    synth_pos_dir = session_dir / "synthetic" / "pos"
    synth_neg_dir = session_dir / "synthetic" / "neg"
    if not jobs:
        progress(10, "Sintetis dilewati: " + ("; ".join(reasons) if reasons else "tidak ada sumber TTS"))
        _dbg(debug, "no synthetic jobs: " + "; ".join(reasons))
        return [], [], time.monotonic() - started, reasons

    note = ("; " + "; ".join(reasons)) if reasons else ""
    progress(10, f"Menyiapkan {len(jobs)} klip sintetis (Edge TTS + Piper){note}")
    tmp_dir = Path(tempfile.mkdtemp(prefix="xyrion-wake-tts-"))
    workers = min(SYNTHETIC_WORKERS, len(jobs))
    futures: Dict[concurrent.futures.Future, Dict[str, Any]] = {}
    done = 0
    ok_count = 0
    failed: List[str] = []
    executor = concurrent.futures.ThreadPoolExecutor(
        max_workers=workers, thread_name_prefix="wake-tts"
    )
    try:
        for job in jobs:
            fut = executor.submit(
                run_tts_job, job, tmp_dir, edge_bin, ffmpeg_bin, piper_bin, deadline
            )
            futures[fut] = job
        try:
            iterator = concurrent.futures.as_completed(
                futures, timeout=SYNTHETIC_TOTAL_BUDGET_SECONDS + PER_CALL_TIMEOUT_SECONDS + 10.0
            )
            for fut in iterator:
                job = futures[fut]
                try:
                    ok, message, seconds, out_path = fut.result()
                except Exception as exc:  # noqa: BLE001 - defensive; run_tts_job catches
                    ok, message, seconds, out_path = False, f"error internal: {exc}", 0.0, None
                done += 1
                pct = 10.0 + 48.0 * (done / float(len(jobs)))
                if ok:
                    ok_count += 1
                    progress(pct, f"Sintetis {done}/{len(jobs)}: {job['label']} — {message}")
                    _dbg(debug, f"tts ok [{job['label']}] {seconds:.2f}s -> {out_path}")
                else:
                    failed.append(f"{job['label']}: {message}")
                    progress(pct, f"Sintetis {done}/{len(jobs)}: dilewati — {job['label']}")
                    _warn(f"sintetis dilewati [{job['label']}]: {message}")
        except concurrent.futures.TimeoutError:
            _warn(
                f"batas waktu total sintetis ({SYNTHETIC_TOTAL_BUDGET_SECONDS:.0f} dtk) "
                "terlampaui; sisa klip dilewati"
            )
            for fut in list(futures):
                fut.cancel()
    finally:
        executor.shutdown(wait=False, cancel_futures=True)
        shutil.rmtree(tmp_dir, ignore_errors=True)

    # Collect what actually landed on disk (readable, canonical 16 kHz mono).
    pos_paths: List[str] = []
    neg_paths: List[str] = []
    for path in list_wav_files(synth_pos_dir):
        try:
            pcm = wc.read_wav_16k_int16(path)
            if pcm.size >= int(TTS_MIN_SECONDS * SAMPLE_RATE):
                pos_paths.append(str(path))
            else:
                _warn(f"melewati klip sintetis positif terlalu pendek: {path.name}")
        except wc.WakeError as exc:
            _warn(f"melewati klip sintetis positif {path.name}: {exc}")
    for path in list_wav_files(synth_neg_dir):
        try:
            pcm = wc.read_wav_16k_int16(path)
            if pcm.size >= int(TTS_MIN_SECONDS * SAMPLE_RATE):
                neg_paths.append(str(path))
            else:
                _warn(f"melewati klip sintetis negatif terlalu pendek: {path.name}")
        except wc.WakeError as exc:
            _warn(f"melewati klip sintetis negatif {path.name}: {exc}")

    elapsed = time.monotonic() - started
    if failed:
        _dbg(debug, f"tts: {ok_count}/{len(jobs)} berhasil, {len(failed)} dilewati: {failed}")
    progress(
        60,
        f"Sintetis selesai: {len(pos_paths)} positif, {len(neg_paths)} negatif"
        + (f" ({len(failed)} dilewati)" if failed else ""),
    )
    return pos_paths, neg_paths, elapsed, reasons


# ── Speech-aware positive window selection ───────────────────────────────────
def _pad_to_seconds(pcm: np.ndarray, seconds: float) -> np.ndarray:
    """Append silence so `pcm` is at least `seconds` long (int16 unchanged)."""
    need = int(round(seconds * SAMPLE_RATE))
    if pcm.size >= need:
        return pcm
    pad = np.zeros(need - pcm.size, dtype=np.int16)
    return np.concatenate((pcm, pad))


def speech_active_region(pcm: np.ndarray) -> Tuple[float, float]:
    """Estimate the speech-active interval ``(start, end)`` in seconds.

    Simple 10 ms RMS gate: frames above ``max(0.008, 7 % of peak frame RMS)``
    count as speech.  Used only to pick positive context windows; tolerant of
    synthesis silence, breaths and TTS edge padding.
    """
    x = wc.int16_to_float(pcm)
    n = 160
    if x.size < n:
        return 0.0, x.size / float(SAMPLE_RATE)
    frames = x[: (x.size // n) * n].reshape(-1, n)
    rms = np.sqrt(np.mean(frames * frames, axis=1))
    peak = float(rms.max())
    if peak < 0.003:
        return 0.0, x.size / float(SAMPLE_RATE)
    thr = max(0.008, 0.07 * peak)
    idx = np.where(rms >= thr)[0]
    if idx.size == 0:
        return 0.0, x.size / float(SAMPLE_RATE)
    a0 = float(idx[0]) * n / float(SAMPLE_RATE)
    a1 = float(idx[-1] + 1) * n / float(SAMPLE_RATE)
    return a0, a1


def _select_spread(starts: List[int], max_windows: int) -> List[int]:
    """Pick at most `max_windows` entries from `starts`, keeping both ends."""
    if len(starts) <= max_windows:
        return list(starts)
    if max_windows <= 1:
        return [starts[0]]
    idx = sorted(
        set(int(round(float(v))) for v in np.linspace(0, len(starts) - 1, max_windows))
    )
    idx[0] = 0
    idx[-1] = len(starts) - 1
    return [starts[i] for i in idx]


def positive_window_starts(
    pcm: np.ndarray,
    available_windows: int,
    max_windows: int = POS_MAX_WINDOWS_PER_VARIANT,
) -> List[int]:
    """Return 80 ms context-window starts that contain the wake phrase.

    A 16-frame window starting at frame ``j`` covers audio
    ``[j*0.08, j*0.08 + 1.96]``.  ``available_windows`` is the number of
    padding-free runtime windows available (rows returned by
    ``FeatureModels.streaming_windows`` = chunks 25..N).  For a standalone phrase (speech shorter than
    1.96 s) the window must start at or before the detected speech start and
    end at or after the speech end, so starts ``0..floor(a0/0.08)`` are valid
    (phrase lead decreasing from ``a0`` to (almost) 0).  For long utterances
    (embedded phrase, e.g. "Tolong <phrase> buka browser ya.") the phrase is
    assumed to be near the beginning of the speech; we allow two extra 80 ms
    starts so windows with the phrase slightly earlier are also covered.
    At most ``max_windows`` starts are kept (first, last, evenly spaced between).
    """
    a0, a1 = speech_active_region(pcm)
    step = wc.CHUNK_SECONDS
    span = (wc.WINDOW_FRAMES - 1) * step + 0.76  # 1.96 s covered by 16 frames
    max_start = int(available_windows) - 1
    if max_start < 0:
        return []
    speech = max(0.0, a1 - a0)
    jmax = int(math.floor((a0 + 1e-6) / step))
    if speech > span - 0.08:
        jmax += 2
    jmin = 0
    if speech <= span:
        jmin = max(0, int(math.ceil((a1 - span) / step - 1e-9)))
    jmax = min(jmax, max_start, 16)
    jmin = min(jmin, jmax)
    return _select_spread(list(range(jmin, jmax + 1)), max(1, int(max_windows)))


# ── Positive / negative training examples ────────────────────────────────────
def positive_variants(
    pcm: np.ndarray,
    noise_seed: int,
    augment: bool = True,
) -> List[Tuple[str, np.ndarray, float]]:
    """Build ``(tag, waveform, trailing_silence_seconds)`` variants for one positive clip.

    ``orig`` gets the full 1.5 s context (also used for evaluation); augmented
    variants get 0.5 s trailing silence, enough for their context windows.
    Augmentations: gain 0.7, gain 1.3, mild Gaussian noise, +80 ms start shift
    (prepend silence), -80 ms start shift (trim up to 80 ms of leading silence
    and pad the end).  Nothing is trimmed past the start of speech.
    """
    clip = _pad_to_seconds(pcm, POSITIVE_MIN_SECONDS)
    base = wc.int16_to_float(clip)
    variants: List[Tuple[str, np.ndarray, float]] = [
        ("orig", clip, POSITIVE_CONTEXT_SILENCE)
    ]
    if not augment:
        return variants
    for gain in AUGMENT_GAINS:
        variants.append(
            (
                f"gain{gain:g}",
                wc.float_to_int16(base * np.float32(gain)),
                POSITIVE_AUG_TRAILING_SILENCE,
            )
        )
    rng = np.random.default_rng(int(noise_seed) & 0xFFFFFFFF)
    noise = rng.normal(0.0, AUGMENT_NOISE_SIGMA, size=base.shape[0]).astype(np.float32)
    variants.append(
        ("noise", wc.float_to_int16(base + noise), POSITIVE_AUG_TRAILING_SILENCE)
    )
    shift = int(round(AUGMENT_SHIFT_SECONDS * SAMPLE_RATE))
    if shift > 0 and clip.size > shift:
        zeros = np.zeros(shift, dtype=np.int16)
        # +80 ms: prepend silence -> the phrase starts 80 ms later in the context.
        variants.append(
            (
                f"shift+{int(round(AUGMENT_SHIFT_SECONDS * 1000))}ms",
                np.concatenate((zeros, clip)),
                POSITIVE_AUG_TRAILING_SILENCE,
            )
        )
        # -80 ms: remove up to 80 ms of leading silence, pad the end to keep the
        # clip length (phrase starts earlier in the context).  Windows that
        # duplicate the original are dropped by the caller's de-duplication.
        a0, _a1 = speech_active_region(clip)
        trim = shift if a0 >= AUGMENT_SHIFT_SECONDS else 0
        if trim:
            shifted = np.concatenate((clip[trim:], np.zeros(trim, dtype=np.int16)))
        else:
            shifted = np.concatenate((clip, zeros))
        variants.append(
            (
                f"shift-{int(round(AUGMENT_SHIFT_SECONDS * 1000))}ms",
                shifted,
                POSITIVE_AUG_TRAILING_SILENCE,
            )
        )
    return variants


def _context_audio(waveform: np.ndarray, trailing_seconds: float) -> np.ndarray:
    """Append `trailing_seconds` of silence to a waveform."""
    n = int(round(float(trailing_seconds) * SAMPLE_RATE))
    if n <= 0:
        return waveform
    return np.concatenate((waveform, np.zeros(n, dtype=np.int16)))


def build_positive_examples(
    models: wc.FeatureModels,
    pcm: np.ndarray,
    name: str,
    augment: bool,
    debug: bool = False,
) -> Tuple[np.ndarray, Optional[np.ndarray]]:
    """Extract positive training windows + runtime-equivalent eval windows.

    Features come from :meth:`wc.FeatureModels.streaming_windows`, i.e. row
    ``j`` is exactly the window the runtime/``--test-wav`` scores at stream
    chunk ``25 + j`` (fully real features, no mel-buffer padding).  Therefore
    training, per-clip evaluation and runtime all use identical features.
    Returns ``(train_windows, eval_windows)``; ``eval_windows`` (original
    variant only) is every padding-free window of ``clip + 1.5 s silence`` and
    equals the set ``--test-wav`` takes its ``SCORE`` from.
    """
    seed = (TRAIN_SEED + zlib.crc32(name.encode("utf-8"))) & 0xFFFFFFFF
    variants = positive_variants(pcm, seed, augment=augment)
    seen = set()
    blocks: List[np.ndarray] = []
    eval_windows: Optional[np.ndarray] = None
    dim = wc.WINDOW_FRAMES * wc.EMBEDDING_DIM
    for tag, waveform, trailing in variants:
        ctx = _context_audio(waveform, trailing)
        win_rows = models.streaming_windows(ctx)
        if win_rows.shape[0] == 0:
            _dbg(debug, f"pos {name} [{tag}]: terlalu pendek (< 2.0 dtk), dilewati")
            continue
        if tag == "orig":
            eval_windows = win_rows
        starts = positive_window_starts(waveform, win_rows.shape[0])
        kept = 0
        for j in starts:
            if j < 0 or j >= win_rows.shape[0]:
                continue
            w = win_rows[j]
            key = w.tobytes()
            if key in seen:
                continue
            seen.add(key)
            blocks.append(w)
            kept += 1
        _dbg(
            debug,
            f"pos {name} [{tag}]: ctx={ctx.size / SAMPLE_RATE:.2f}s, "
            f"{win_rows.shape[0]} runtime window(s) -> starts={starts}, kept {kept} new",
        )
    if blocks:
        train_wins = np.stack(blocks).astype(np.float32)
    else:
        train_wins = np.zeros((0, dim), dtype=np.float32)
    return train_wins, eval_windows


def mix_noise_into_clip(
    pcm: np.ndarray,
    noise_source: Optional[np.ndarray],
    snr_db: float,
    seed: int,
) -> np.ndarray:
    """Add room/fan noise from `noise_source` to `pcm` at the given SNR (dB).

    SNR is defined on RMS: noise_rms = clip_rms / 10^(snr_db/20).  A random
    slice of the tiled noise source is used (deterministic from `seed`) so the
    model sees varied fan/room phases; the source is the user's real negative
    audio, i.e. their actual fan/mic/room noise.
    """
    src = np.asarray(noise_source if noise_source is not None else [], dtype=np.int16).reshape(-1)
    clip = np.asarray(pcm, dtype=np.int16).reshape(-1)
    if src.size == 0 or clip.size == 0:
        return clip
    need = clip.size
    reps = int(math.ceil(need / float(src.size))) + 1
    tiled = np.tile(src, reps)
    rng = np.random.default_rng(int(seed) & 0xFFFFFFFF)
    offset = int(rng.integers(0, max(1, tiled.size - need)))
    noise = tiled[offset : offset + need]
    x = wc.int16_to_float(clip)
    nz = wc.int16_to_float(noise)
    rms_x = float(np.sqrt(np.mean(x * x)))
    rms_n = float(np.sqrt(np.mean(nz * nz)))
    if rms_x <= 1e-9 or rms_n <= 1e-9:
        return clip
    gain = rms_x / (10.0 ** (float(snr_db) / 20.0)) / rms_n
    return wc.float_to_int16(x + nz * np.float32(gain))


def negative_variants(
    pcm: np.ndarray,
    noise_seed: int,
    augment: bool,
    noise_source: Optional[np.ndarray] = None,
) -> List[Tuple[str, np.ndarray]]:
    """Build ``(tag, waveform)`` variants for one negative clip (no trailing yet).

    Augmentations: gain 0.5/0.7/1.3/1.5, mild Gaussian noise, +80 ms start
    shift and a room/fan-noise mix (`fanmix`, noise taken from the user's real
    negatives).  -80 ms shifts are already covered by the full-context sliding
    windows at 80 ms stride.
    """
    clip = _pad_to_seconds(pcm, NEGATIVE_MIN_SECONDS)
    base = wc.int16_to_float(clip)
    variants: List[Tuple[str, np.ndarray]] = [("orig", clip)]
    if not augment:
        return variants
    for gain in NEGATIVE_GAINS:
        variants.append((f"gain{gain:g}", wc.float_to_int16(base * np.float32(gain))))
    rng = np.random.default_rng(int(noise_seed) & 0xFFFFFFFF)
    noise = rng.normal(0.0, NEGATIVE_NOISE_SIGMA, size=base.shape[0]).astype(np.float32)
    variants.append(("noise", wc.float_to_int16(base + noise)))
    shift = int(round(AUGMENT_SHIFT_SECONDS * SAMPLE_RATE))
    if shift > 0 and clip.size > shift:
        zeros = np.zeros(shift, dtype=np.int16)
        # +80 ms: prepend silence (audio arrives 80 ms later in the context).
        variants.append(("shift+80ms", np.concatenate((zeros, clip))))
    fanmix = mix_noise_into_clip(clip, noise_source, NEGATIVE_FANMIX_SNR_DB, noise_seed ^ 0x9E3779B9)
    if noise_source is not None and np.asarray(noise_source).size:
        variants.append(("fanmix", fanmix))
    return variants


def build_negative_examples(
    models: wc.FeatureModels,
    pcm: np.ndarray,
    name: str,
    variant_tags: Sequence[str],
    noise_source: Optional[np.ndarray] = None,
    debug: bool = False,
) -> Tuple[np.ndarray, np.ndarray]:
    """Extract full-context negative windows, runtime-identical.

    Every window is clipped to ``clip + 1.5 s silence`` (matching --test-wav
    and live trailing audio) and **all** padding-free runtime windows (chunks
    25..N) are used, stride 1, via :meth:`FeatureModels.streaming_windows`.
    Returns ``(windows, orig_windows)``; ``orig_windows`` are the original
    variant's windows and double as the runtime-equivalent evaluation windows.
    """
    seed = (TRAIN_SEED + zlib.crc32(name.encode("utf-8"))) & 0xFFFFFFFF
    variants = dict(
        negative_variants(
            pcm, seed, augment=any(t != "orig" for t in variant_tags), noise_source=noise_source
        )
    )
    blocks: List[np.ndarray] = []
    orig_windows: Optional[np.ndarray] = None
    seen = set()
    dim = wc.WINDOW_FRAMES * wc.EMBEDDING_DIM
    for tag in variant_tags:
        waveform = variants.get(tag)
        if waveform is None:
            continue
        ctx = _context_audio(waveform, NEGATIVE_TRAILING_SILENCE)
        win_rows = models.streaming_windows(ctx)
        if tag == "orig":
            orig_windows = win_rows
        kept = 0
        if win_rows.shape[0]:
            rows = []
            for row in win_rows:
                key = row.tobytes()
                if key in seen:
                    continue
                seen.add(key)
                rows.append(row)
            kept = len(rows)
            if kept:
                blocks.append(np.stack(rows))
        _dbg(
            debug,
            f"neg {name} [{tag}]: ctx={ctx.size / SAMPLE_RATE:.2f}s -> "
            f"{win_rows.shape[0]} full-context runtime window(s), {kept} new",
        )
    if blocks:
        windows = np.vstack(blocks).astype(np.float32)
    else:
        windows = np.zeros((0, dim), dtype=np.float32)
    if orig_windows is None:
        orig_windows = np.zeros((0, dim), dtype=np.float32)
    return windows, orig_windows


# ── Threshold selection ──────────────────────────────────────────────────────
def select_threshold(
    heldout_pos_scores: Sequence[float],
    all_user_neg_scores: Sequence[float],
    heldout_neg_scores: Optional[Sequence[float]] = None,
    candidates: Sequence[float] = wc.THRESHOLD_CANDIDATES,
    target_recall: float = THRESHOLD_TARGET_RECALL,
    min_margin: float = NEG_MARGIN_TARGET,
    aug_neg_scores: Optional[Sequence[float]] = None,
) -> Tuple[float, str, List[Dict[str, Any]], Dict[str, Any]]:
    """Pick the detection threshold from candidates using held-out/all-user scores.

    Recall is measured on held-out user positives; FP is measured on **all**
    user negatives (train + held-out) and on the **augmented** user negatives
    (train negatives with gain/noise/shift/fan-mix variants).  A candidate is
    feasible only with recall >= target and zero FP on both negative sets.  The
    preferred candidate keeps a safety margin ``min_margin`` (default 0.12)
    above the highest augmented/user-negative score while recall stays >= 0.8;
    if none reaches that margin, the feasible candidate with the largest margin
    is chosen and the mode says so.

    Returns ``(threshold, mode, scan_rows, diagnostics)``.
    """
    pos = [float(s) for s in heldout_pos_scores]
    neg = [float(s) for s in all_user_neg_scores]
    hneg = [float(s) for s in heldout_neg_scores] if heldout_neg_scores is not None else []
    aug = [float(s) for s in aug_neg_scores] if aug_neg_scores is not None else []
    cand = [float(t) for t in candidates]
    if not cand:
        raise wc.WakeError("no threshold candidates")
    pos_min = min(pos) if pos else 1.0
    pos_max = max(pos) if pos else 1.0
    pos_med = float(np.median(pos)) if pos else 1.0
    neg_max = max(neg) if neg else 0.0
    neg_med = float(np.median(neg)) if neg else 0.0
    hneg_max = max(hneg) if hneg else 0.0
    aug_max = max(aug) if aug else neg_max
    strong_max = max(neg_max, aug_max)
    ideal = (pos_min + strong_max) / 2.0
    ideal = min(max(ideal, cand[0]), cand[-1])

    scan: List[Dict[str, Any]] = []
    for t in cand:
        hits = sum(1 for s in pos if s >= t)
        fp_all = sum(1 for s in neg if s >= t)
        fp_hold = sum(1 for s in hneg if s >= t)
        fp_aug = sum(1 for s in aug if s >= t)
        recall = (hits / float(len(pos))) if pos else 0.0
        scan.append(
            {
                "threshold": round(float(t), 4),
                "recall": round(recall, 6),
                "pos_hits": int(hits),
                "pos_total": int(len(pos)),
                "false_positives": int(fp_hold),
                "neg_total": int(len(hneg)),
                "all_neg_false_positives": int(fp_all),
                "all_neg_total": int(len(neg)),
                "aug_neg_false_positives": int(fp_aug),
                "aug_neg_total": int(len(aug)),
                "margin_above_neg_max": round(float(t) - neg_max, 6),
                "margin_above_aug_neg_max": round(float(t) - aug_max, 6),
                "margin_above_strong_neg_max": round(float(t) - strong_max, 6),
                "margin_below_pos_min": round(pos_min - float(t), 6),
            }
        )

    def _clean(row: Dict[str, Any]) -> bool:
        return row["all_neg_false_positives"] == 0 and row["aug_neg_false_positives"] == 0

    feasible = [
        row
        for row in scan
        if _clean(row) and row["recall"] >= target_recall - 1e-12
    ]
    safe = [
        row
        for row in feasible
        if row["margin_above_strong_neg_max"] >= float(min_margin) - 1e-12
    ]
    if safe:
        # Balanced choice among candidates that keep the safety margin above
        # every negative (original or augmented) and satisfy recall: closest to
        # the midpoint between the lowest held-out positive and the highest
        # (augmented) negative score; ties go to the higher threshold.
        best = min(
            safe,
            key=lambda r: (abs(r["threshold"] - ideal), -r["threshold"]),
        )
        mode = f"recall>=0.8&neg_fp=0&margin>={min_margin:g}"
    elif feasible:
        best = max(
            feasible,
            key=lambda r: (r["margin_above_strong_neg_max"], -abs(r["threshold"] - ideal), r["threshold"]),
        )
        mode = f"recall>=0.8&neg_fp=0 (margin<{min_margin:g})"
    else:
        clean = [row for row in scan if _clean(row)]
        if clean:
            best = max(
                clean,
                key=lambda r: (r["recall"], r["margin_above_strong_neg_max"], -abs(r["threshold"] - ideal)),
            )
            mode = "neg_fp=0 (recall<0.8)"
        else:
            min_fp = min(
                row["all_neg_false_positives"] + row["aug_neg_false_positives"]
                for row in scan
            )
            cand_rows = [
                row
                for row in scan
                if row["all_neg_false_positives"] + row["aug_neg_false_positives"] == min_fp
            ]
            best = max(
                cand_rows,
                key=lambda r: (
                    r["recall"],
                    -(r["all_neg_false_positives"] + r["aug_neg_false_positives"]),
                    r["margin_above_strong_neg_max"],
                    -abs(r["threshold"] - ideal),
                ),
            )
            mode = "best-effort (neg_fp>0)"

    margin_above = float(best["threshold"]) - neg_max
    margin_above_aug = float(best["threshold"]) - aug_max
    margin_above_strong = float(best["threshold"]) - strong_max
    margin_below = pos_min - float(best["threshold"])
    diag = {
        "ideal_threshold": round(float(ideal), 4),
        "score_pos_min": round(pos_min, 6),
        "score_pos_median": round(pos_med, 6),
        "score_pos_max": round(pos_max, 6),
        "score_neg_max": round(neg_max, 6),
        "score_neg_median": round(neg_med, 6),
        "score_holdout_neg_max": round(hneg_max, 6),
        "score_aug_neg_max": round(aug_max, 6),
        "score_strong_neg_max": round(strong_max, 6),
        "aug_neg_total": int(len(aug)),
        "margin_above_neg_max": round(margin_above, 6),
        "margin_above_aug_neg_max": round(margin_above_aug, 6),
        "margin_above_strong_neg_max": round(margin_above_strong, 6),
        "margin_below_pos_min": round(margin_below, 6),
        "margin_target": float(min_margin),
        "margin_warning": bool(margin_above_strong < min_margin),
        "mode": mode,
    }
    return float(best["threshold"]), mode, scan, diag


# ── Scoring helpers ──────────────────────────────────────────────────────────
def _sigmoid_array(z: np.ndarray) -> np.ndarray:
    z = np.clip(z, -60.0, 60.0)
    return 1.0 / (1.0 + np.exp(-z))


def _max_score_windows(scorer: wc.ModelScorer, windows: np.ndarray) -> float:
    """Maximum runtime score over a clip's precomputed 16-frame windows."""
    w = np.asarray(windows, dtype=np.float64)
    if w.ndim != 2 or w.shape[0] == 0:
        return 0.0
    if w.shape[1] != scorer.dim:
        raise wc.WakeError(f"eval windows dim {w.shape[1]} != model dim {scorer.dim}")
    logits = w @ scorer.coef + scorer.intercept
    return float(_sigmoid_array(logits).max())


# ── Main training pipeline ───────────────────────────────────────────────────
def run(args: argparse.Namespace, progress: Progress, t_start: float) -> int:
    debug = bool(args.debug)
    phrase = " ".join(str(args.phrase).split())
    if not phrase:
        raise wc.WakeError("--phrase tidak boleh kosong")

    session_dir = Path(args.session_dir).expanduser()
    out_dir = Path(args.out_dir).expanduser()
    if not session_dir.is_dir():
        raise wc.WakeError(f"session dir tidak ditemukan: {session_dir}")
    try:
        out_dir.mkdir(parents=True, exist_ok=True)
    except OSError as exc:
        raise wc.WakeError(f"tidak bisa membuat out-dir {out_dir}: {exc}") from exc

    # Resolve + load the feature models BEFORE synthetic TTS so a missing
    # onnxruntime / feature models fails fast (no 30 s wasted on TTS).
    feature_dir = wc.resolve_feature_dir(feature_dir=args.feature_dir, model_dir=out_dir)
    _dbg(debug, f"session dir: {session_dir}")
    _dbg(debug, f"out dir:     {out_dir}")
    _dbg(debug, f"feature dir: {feature_dir}")
    _dbg(debug, f"phrase:      {phrase!r}")
    _dbg(debug, f"synthetic:   {args.synthetic}")
    progress(2, "Menyiapkan model fitur openWakeWord…")
    # More ORT threads for offline feature extraction (speed); the runtime
    # helper uses 1 thread to keep CPU low, and BLAS is pinned to 1 thread by
    # wake_common so the Newton solve stays fast.
    train_ncpu = max(1, min(8, os.cpu_count() or 1))
    models = wc.FeatureModels(feature_dir, ncpu=train_ncpu, debug=debug)
    _dbg(debug, f"feature models loaded (ncpu={train_ncpu})")

    # ── 1. Read user clips, split train / held-out ───────────────────────────
    progress(4, "Membaca sesi latih…")
    user_pos = load_clip_list(session_dir / "pos", debug)
    user_neg = load_clip_list(session_dir / "neg", debug)
    if not user_pos:
        raise wc.WakeError(
            f"tidak ada klip positif yang bisa dibaca di {session_dir / 'pos'} "
            "(butuh pos/*.wav)"
        )
    if not user_neg:
        raise wc.WakeError(
            f"tidak ada klip negatif yang bisa dibaca di {session_dir / 'neg'} "
            "(butuh neg/*.wav)"
        )
    hp, hn = holdout_counts(len(user_pos), len(user_neg))
    n_train_pos = len(user_pos) - hp
    train_pos_clips = user_pos[:n_train_pos]
    eval_pos_clips = user_pos[n_train_pos:] if hp > 0 else list(user_pos)
    train_neg_clips = user_neg[: len(user_neg) - hn]
    eval_neg_clips = user_neg[len(user_neg) - hn :] if hn > 0 else list(user_neg)
    eval_pos_on_train = hp == 0
    eval_neg_on_train = hn == 0
    _dbg(
        debug,
        f"user clips: pos={len(user_pos)} (train={len(train_pos_clips)}, heldout={hp}), "
        f"neg={len(user_neg)} (train={len(train_neg_clips)}, heldout={hn})",
    )
    for name, pcm in user_pos:
        _dbg(debug, f"  user pos {name}: {pcm.size / SAMPLE_RATE:.2f}s")
    for name, pcm in user_neg:
        _dbg(debug, f"  user neg {name}: {pcm.size / SAMPLE_RATE:.2f}s")
    progress(
        6,
        f"Membaca {len(user_pos)} klip positif, {len(user_neg)} klip negatif "
        f"(held-out: {len(eval_pos_clips)} positif, {len(eval_neg_clips)} negatif)",
    )

    # ── 2. Synthetic TTS augmentation ────────────────────────────────────────
    synth_pos_paths: List[str] = []
    synth_neg_paths: List[str] = []
    synthetic_seconds = 0.0
    synth_reasons: List[str] = []
    if args.synthetic == "auto":
        synth_pos_paths, synth_neg_paths, synthetic_seconds, synth_reasons = generate_synthetic(
            session_dir=session_dir,
            phrase=phrase,
            edge_arg=args.edge_tts,
            piper_arg=args.piper,
            piper_model_args=args.piper_model,
            progress=progress,
            debug=debug,
        )
    else:
        # Explicitly off: no synthetic generation and no reading of any
        # pre-existing session/synthetic files.
        progress(10, "Sintetis dimatikan (--synthetic off); memakai klip user saja")
        _dbg(debug, "synthetic off: skipping TTS and session/synthetic/*")

    # Read synthetic clips (canonical 16 kHz wavs written by generate_synthetic).
    synth_pos_clips: List[Tuple[str, np.ndarray]] = []
    for path in synth_pos_paths:
        try:
            synth_pos_clips.append((Path(path).name, wc.read_wav_16k_int16(path)))
        except wc.WakeError as exc:
            _warn(f"melewati klip sintetis positif {path}: {exc}")
    synth_neg_clips: List[Tuple[str, np.ndarray]] = []
    for path in synth_neg_paths:
        try:
            synth_neg_clips.append((Path(path).name, wc.read_wav_16k_int16(path)))
        except wc.WakeError as exc:
            _warn(f"melewati klip sintetis negatif {path}: {exc}")

    # Room/fan noise source for domain mixing: the user's real negative audio
    # (fan recording / room tone / background).  Synthetic positives and
    # negatives are mixed with it at 15/20/25 dB SNR so the model sees the wake
    # phrase and background speech under the user's actual fan/mic noise.
    if train_neg_clips:
        noise_source = np.concatenate(
            [_pad_to_seconds(pcm, NEGATIVE_MIN_SECONDS) for _n, pcm in train_neg_clips]
        )
    else:
        noise_source = np.zeros(0, dtype=np.int16)
    if noise_source.size:
        def _mix_list(clips, tag):
            out = []
            for i, (nm, pcm) in enumerate(clips):
                snr = SYNTH_NOISE_SNRS[i % len(SYNTH_NOISE_SNRS)]
                seed = (TRAIN_SEED + zlib.crc32(f"{tag}:{nm}".encode("utf-8"))) & 0xFFFFFFFF
                out.append((nm, mix_noise_into_clip(pcm, noise_source, snr, seed)))
            return out
        synth_pos_clips = _mix_list(synth_pos_clips, "mixpos")
        synth_neg_clips = _mix_list(synth_neg_clips, "mixneg")
        _dbg(
            debug,
            f"noise mix: source={noise_source.size / SAMPLE_RATE:.2f}s from user train "
            f"negatives; {len(synth_pos_clips)} synth pos + {len(synth_neg_clips)} synth neg "
            f"mixed at SNRs {SYNTH_NOISE_SNRS} dB; user-neg fanmix variant at "
            f"{NEGATIVE_FANMIX_SNR_DB:g} dB",
        )

    # ── 3. Feature extraction (runtime-aligned windows) ──────────────────────
    t_feat = time.monotonic()
    dim = wc.WINDOW_FRAMES * wc.EMBEDDING_DIM

    # 3a. Positive clips: user train clips (augmented) + all user clips for
    # evaluation (eval windows come from the original context) + synthetic.
    progress(
        62,
        f"Mengekstrak fitur positif ({len(train_pos_clips)} klip user + "
        f"{len(synth_pos_clips)} sintetis)…",
    )
    pos_blocks: List[np.ndarray] = []
    pos_weights: List[np.ndarray] = []
    eval_pos_windows: Dict[str, np.ndarray] = {}
    user_pos_by_name = dict(user_pos)

    def _add_pos_clip(windows: np.ndarray, total_weight: float) -> None:
        if windows.shape[0] == 0:
            return
        pos_blocks.append(windows.astype(np.float64))
        pos_weights.append(np.full(windows.shape[0], float(total_weight) / windows.shape[0]))

    for name, pcm in train_pos_clips:
        wins, eval_w = build_positive_examples(models, pcm, name, augment=True, debug=debug)
        _add_pos_clip(wins, POS_USER_CLIP_WEIGHT)
        if eval_w is not None:
            eval_pos_windows[name] = eval_w
    # Held-out user positives: only the original variant is needed (evaluation).
    for name, pcm in eval_pos_clips:
        _wins, eval_w = build_positive_examples(models, pcm, name, augment=False, debug=debug)
        if eval_w is not None:
            eval_pos_windows[name] = eval_w
    for name, pcm in synth_pos_clips:
        wins, _eval_w = build_positive_examples(models, pcm, name, augment=False, debug=debug)
        _add_pos_clip(wins, POS_SYNTH_CLIP_WEIGHT)
    if not pos_blocks:
        raise wc.WakeError("tidak ada window positif yang bisa dibentuk dari klip yang ada")
    X_pos = np.vstack(pos_blocks)
    W_pos = np.concatenate(pos_weights)
    progress(
        68,
        f"Fitur positif siap: {X_pos.shape[0]} window dari {len(train_pos_clips)} klip user + "
        f"{len(synth_pos_clips)} sintetis (bobot efektif {W_pos.sum():.1f})",
    )

    # 3b. Negative clips: full-context sliding windows for user train negatives
    # (extra gain/noise variants when the session is short) + synthetic negatives.
    progress(
        70,
        f"Mengekstrak fitur negatif ({len(train_neg_clips)} klip user + "
        f"{len(synth_neg_clips)} sintetis)…",
    )
    # Every real user negative gets all augmentation variants (gain
    # 0.5/0.7/1.3/1.5, noise, +80 ms shift, room/fan-noise mix); windows are
    # de-duplicated across variants.  `train_aug_windows` keeps the combined
    # original+augmented windows for threshold safety-margin evaluation.
    user_neg_tags: Tuple[str, ...] = ("orig",) + tuple(NEGATIVE_EXTRA_VARIANTS)
    user_neg_blocks: List[np.ndarray] = []
    synth_neg_blocks: List[np.ndarray] = []
    eval_neg_windows: Dict[str, np.ndarray] = {}
    train_aug_windows: Dict[str, np.ndarray] = {}
    for name, pcm in train_neg_clips:
        wins, orig_wins = build_negative_examples(
            models, pcm, name, user_neg_tags, noise_source=noise_source, debug=debug
        )
        if wins.shape[0]:
            user_neg_blocks.append(wins.astype(np.float64))
            train_aug_windows[name] = wins
        if orig_wins.shape[0]:
            eval_neg_windows[name] = orig_wins
    for name, pcm in eval_neg_clips:
        _wins, orig_wins = build_negative_examples(
            models, pcm, name, ("orig",), noise_source=noise_source, debug=debug
        )
        if orig_wins.shape[0]:
            eval_neg_windows[name] = orig_wins
    for name, pcm in synth_neg_clips:
        wins, _orig_wins = build_negative_examples(
            models, pcm, name, ("orig",), debug=debug
        )
        if wins.shape[0]:
            synth_neg_blocks.append(wins.astype(np.float64))
    if not user_neg_blocks and not synth_neg_blocks:
        raise wc.WakeError("tidak ada window negatif yang bisa dibentuk dari klip yang ada")
    n_user_neg = int(sum(b.shape[0] for b in user_neg_blocks))
    n_synth_neg = int(sum(b.shape[0] for b in synth_neg_blocks))
    neg_all_blocks = user_neg_blocks + synth_neg_blocks
    X_neg = np.vstack(neg_all_blocks)
    feature_seconds = time.monotonic() - t_feat
    progress(
        72,
        f"Fitur negatif siap: {X_neg.shape[0]} window dari {len(train_neg_clips)} klip user + "
        f"{len(synth_neg_clips)} sintetis",
    )

    # Class weights: positive clips carry POS_*_CLIP_WEIGHT each; total negative
    # weight = NEG_TO_POS_WEIGHT_RATIO x total positive weight.  Real user
    # negative windows get NEG_USER_TO_SYNTH_WEIGHT x the per-window weight of
    # synthetic negatives (so the user's room/mic/voice domain dominates); with
    # --synthetic off all negative weight goes to user windows.
    pos_total_weight = float(W_pos.sum())
    total_neg_weight = NEG_TO_POS_WEIGHT_RATIO * pos_total_weight
    if n_synth_neg == 0:
        user_neg_window_weight = total_neg_weight / float(max(1, n_user_neg))
        synth_neg_window_weight = 0.0
    elif n_user_neg == 0:
        user_neg_window_weight = 0.0
        synth_neg_window_weight = total_neg_weight / float(n_synth_neg)
    else:
        denom = NEG_USER_TO_SYNTH_WEIGHT * float(n_user_neg) + float(n_synth_neg)
        synth_neg_window_weight = total_neg_weight / denom
        user_neg_window_weight = NEG_USER_TO_SYNTH_WEIGHT * synth_neg_window_weight
    W_neg = np.concatenate(
        [
            np.full(n_user_neg, user_neg_window_weight, dtype=np.float64),
            np.full(n_synth_neg, synth_neg_window_weight, dtype=np.float64),
        ]
    )
    user_neg_weight = float(W_neg[:n_user_neg].sum())
    synth_neg_weight = float(W_neg[n_user_neg:].sum())
    _dbg(
        debug,
        f"training data: pos windows={X_pos.shape[0]} weight={pos_total_weight:.2f}; "
        f"neg windows={X_neg.shape[0]} weight={W_neg.sum():.2f} "
        f"[user {n_user_neg} win / {user_neg_weight:.2f} wt; synth {n_synth_neg} win / "
        f"{synth_neg_weight:.2f} wt; user:synth per-window={NEG_USER_TO_SYNTH_WEIGHT:.1f}x]; "
        f"ratio neg:pos={W_neg.sum() / pos_total_weight:.2f}; "
        f"feature extraction {feature_seconds:.2f}s",
    )

    # ── 4. Standardise + fit logistic regression (pure numpy) ────────────────
    progress(
        74,
        f"Melatih model logistic regression (C={LOGREG_C:g}, "
        f"{X_pos.shape[0]}+{X_neg.shape[0]} window)…",
    )
    t_fit = time.monotonic()
    X_all = np.vstack((X_pos, X_neg))
    y_all = np.concatenate(
        (np.ones(X_pos.shape[0], dtype=np.float64), np.zeros(X_neg.shape[0], dtype=np.float64))
    )
    sw_all = np.concatenate((W_pos, W_neg))
    mean, std = wc.fit_standardizer(X_all)
    X_std = (X_all - mean) / std
    weights, bias, fit_info = wc.fit_logistic_regression(
        X_std,
        y_all,
        C=LOGREG_C,
        max_iter=LOGREG_MAX_ITER,
        sample_weight=sw_all,
        debug=(lambda msg: _dbg(debug, msg)) if debug else None,
    )
    fit_seconds = time.monotonic() - t_fit
    train_pred = (X_std @ weights + bias) >= 0.0
    train_acc = float(np.mean(train_pred == (y_all > 0.5)))
    _dbg(
        debug,
        f"fit: {X_all.shape[0]}x{X_all.shape[1]}, C={LOGREG_C}, weights pos={W_pos.sum():.1f} "
        f"neg={W_neg.sum():.1f}, iters={fit_info['iterations']}, "
        f"obj={fit_info['objective']:.6f}, train_acc={train_acc:.4f}, fit={fit_seconds:.2f}s",
    )
    progress(
        84,
        f"Model terlatih ({fit_info['iterations']} iterasi, {fit_seconds:.1f} dtk, "
        f"akurasi latih {train_acc * 100:.0f}%)",
    )

    # Build the exact model dict (without metrics yet) so the scorer used for
    # evaluation is identical to the runtime scorer.
    base_model: Dict[str, Any] = {
        "version": wc.MODEL_VERSION,
        "phrase": phrase,
        "trained_at": "",
        "threshold": 0.5,
        "window_frames": wc.WINDOW_FRAMES,
        "feature_dim": wc.FEATURE_DIM,
        "standardization": {
            "mean": [float(v) for v in mean.tolist()],
            "std": [float(v) for v in std.tolist()],
        },
        "weights": [float(v) for v in weights.tolist()],
        "bias": float(bias),
        "metrics": {},
        "synthetic": {"pos": len(synth_pos_clips), "neg": len(synth_neg_clips)},
    }
    scorer = wc.ModelScorer(base_model)

    # ── 5. Runtime-style evaluation + threshold selection ────────────────────
    t_eval = time.monotonic()
    progress(86, "Mengevaluasi klip held-out dan semua klip negatif user…")
    all_pos_scores: Dict[str, float] = {}
    for name, windows in eval_pos_windows.items():
        all_pos_scores[name] = _max_score_windows(scorer, windows)
    all_neg_scores: Dict[str, float] = {}
    for name, windows in eval_neg_windows.items():
        all_neg_scores[name] = _max_score_windows(scorer, windows)
    # Augmented user negatives (train negatives with gain/noise/shift/fan-mix
    # variants): threshold selection must keep a safety margin above these too.
    aug_neg_scores: Dict[str, float] = {}
    for name, windows in train_aug_windows.items():
        aug_neg_scores[name] = _max_score_windows(scorer, windows)

    heldout_pos_names = [name for name, _ in eval_pos_clips]
    heldout_neg_names = [name for name, _ in eval_neg_clips]
    heldout_pos_scores = {
        n: all_pos_scores[n] for n in heldout_pos_names if n in all_pos_scores
    }
    heldout_neg_scores = {
        n: all_neg_scores[n] for n in heldout_neg_names if n in all_neg_scores
    }
    # Threshold selection uses held-out positives and *all* user negatives
    # (train + held-out) so it cannot sit on top of a training negative.
    selection_pos = list(heldout_pos_scores.values())
    selection_neg = list(all_neg_scores.values())
    if not selection_pos:
        selection_pos = list(all_pos_scores.values())
    if not selection_neg:
        selection_neg = list(heldout_neg_scores.values())
    _dbg(
        debug,
        "held-out pos scores: "
        + ", ".join(f"{k}={v:.4f}" for k, v in heldout_pos_scores.items()),
    )
    _dbg(
        debug,
        "all user neg scores: "
        + ", ".join(f"{k}={v:.4f}" for k, v in all_neg_scores.items()),
    )
    _dbg(
        debug,
        "augmented user neg scores: "
        + ", ".join(f"{k}={v:.4f}" for k, v in aug_neg_scores.items()),
    )
    progress(
        90,
        "Memilih threshold dari kandidat 0.30–0.90 (semua neg user + neg teraugmentasi + margin)…",
    )
    threshold, threshold_mode, threshold_scan, threshold_diag = select_threshold(
        selection_pos,
        selection_neg,
        list(heldout_neg_scores.values()),
        aug_neg_scores=list(aug_neg_scores.values()),
    )
    pos_scores = list(heldout_pos_scores.values())
    neg_scores = list(heldout_neg_scores.values())
    pos_hits = sum(1 for s in pos_scores if s >= threshold)
    pos_total = len(pos_scores)
    false_positives = sum(1 for s in neg_scores if s >= threshold)
    neg_total = len(neg_scores)
    recall = (pos_hits / float(pos_total)) if pos_total else 0.0
    all_pos_hits = sum(1 for s in all_pos_scores.values() if s >= threshold)
    all_neg_fp = sum(1 for s in all_neg_scores.values() if s >= threshold)
    eval_seconds = time.monotonic() - t_eval
    margin_note = ""
    if threshold_diag["margin_warning"]:
        margin_note = f" (margin {threshold_diag['margin_above_strong_neg_max']:+.2f} di atas neg max — tipis)"
        _warn(
            "threshold margin thd negatif user/teraugmentasi tertinggi hanya "
            f"{threshold_diag['margin_above_strong_neg_max']:+.3f} "
            f"(target >= {NEG_MARGIN_TARGET:g}); pertimbangkan data negatif lebih banyak"
        )
    _dbg(
        debug,
        f"threshold={threshold:.2f} mode={threshold_mode} ideal={threshold_diag['ideal_threshold']:.2f} "
        f"heldpos_min={threshold_diag['score_pos_min']:.4f} userneg_max={threshold_diag['score_neg_max']:.4f} "
        f"augneg_max={threshold_diag['score_aug_neg_max']:.4f} "
        f"margin_strong={threshold_diag['margin_above_strong_neg_max']:+.4f}",
    )
    progress(
        91,
        f"Evaluasi held-out: recall {pos_hits}/{pos_total} ({recall * 100:.0f}%), "
        f"FP held-out {false_positives}/{neg_total}, FP semua neg user {all_neg_fp}/{len(all_neg_scores)}, "
        f"threshold {threshold:.2f}{margin_note}",
    )
    progress(
        95,
        f"Semua klip user: {all_pos_hits}/{len(all_pos_scores)} positif terdeteksi, "
        f"FP {all_neg_fp}/{len(all_neg_scores)} negatif",
    )

    # ── 6. Assemble metrics, write model.json + metrics.json + --json-out ────
    trained_at = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
    model_path = (out_dir / MODEL_FILENAME).resolve()
    train_seconds = round(time.monotonic() - t_start, 3)

    result: Dict[str, Any] = {
        "phrase": phrase,
        "trained_at": trained_at,
        "recall": round(float(recall), 6),
        "pos_hits": int(pos_hits),
        "pos_total": int(pos_total),
        "false_positives": int(false_positives),
        "neg_total": int(neg_total),
        "threshold": round(float(threshold), 4),
        "synthetic_pos": int(len(synth_pos_clips)),
        "synthetic_neg": int(len(synth_neg_clips)),
        "train_seconds": float(train_seconds),
        "model_path": str(model_path),
    }
    metrics: Dict[str, Any] = dict(result)
    metrics.update(
        {
            "version": wc.MODEL_VERSION,
            "window_frames": wc.WINDOW_FRAMES,
            "feature_dim": wc.FEATURE_DIM,
            "synthetic": {"pos": int(len(synth_pos_clips)), "neg": int(len(synth_neg_clips))},
            "synthetic_seconds": round(float(synthetic_seconds), 3),
            "synthetic_skipped_reasons": list(synth_reasons),
            "feature_seconds": round(float(feature_seconds), 3),
            "fit_seconds": round(float(fit_seconds), 3),
            "eval_seconds": round(float(eval_seconds), 3),
            "ml_seconds": round(float(feature_seconds + fit_seconds + eval_seconds), 3),
            "eval_method": "window streaming runtime dari klip+1.5dtk trailing silence, chunk 25+ (identik dengan runtime dan --test-wav SCORE; diverifikasi sampai 1e-6)",
            "user_pos_clips": len(user_pos),
            "user_neg_clips": len(user_neg),
            "train_pos_clips": len(train_pos_clips),
            "train_neg_clips": len(train_neg_clips),
            "heldout_pos": int(hp),
            "heldout_neg": int(hn),
            "eval_pos_on_train": bool(eval_pos_on_train),
            "eval_neg_on_train": bool(eval_neg_on_train),
            "train_pos_windows": int(X_pos.shape[0]),
            "train_neg_windows": int(X_neg.shape[0]),
            "train_pos_weight": round(float(pos_total_weight), 4),
            "train_neg_weight": round(float(W_neg.sum()), 4),
            "user_neg_windows": int(n_user_neg),
            "synth_neg_windows": int(n_synth_neg),
            "user_neg_weight": round(float(user_neg_weight), 4),
            "synth_neg_weight": round(float(synth_neg_weight), 4),
            "user_neg_window_weight": round(float(user_neg_window_weight), 6),
            "synth_neg_window_weight": round(float(synth_neg_window_weight), 6),
            "neg_user_to_synth_weight": float(NEG_USER_TO_SYNTH_WEIGHT),
            "neg_to_pos_weight_ratio": float(NEG_TO_POS_WEIGHT_RATIO),
            "user_neg_variants": list(user_neg_tags),
            "train_pos_sources": {"user": len(train_pos_clips), "synthetic": len(synth_pos_clips)},
            "train_neg_sources": {"user": len(train_neg_clips), "synthetic": len(synth_neg_clips)},
            "pos_max_windows_per_variant": int(POS_MAX_WINDOWS_PER_VARIANT),
            "logreg_C": float(LOGREG_C),
            "logreg_solver": str(fit_info.get("solver", "newton")),
            "logreg_iterations": int(fit_info["iterations"]),
            "logreg_objective": round(float(fit_info["objective"]), 6),
            "train_accuracy": round(train_acc, 6),
            "threshold_mode": threshold_mode,
            "threshold_ideal": threshold_diag["ideal_threshold"],
            "score_pos_min": threshold_diag["score_pos_min"],
            "score_pos_median": threshold_diag["score_pos_median"],
            "score_pos_max": threshold_diag["score_pos_max"],
            "score_neg_max": threshold_diag["score_neg_max"],
            "score_neg_median": threshold_diag["score_neg_median"],
            "score_holdout_neg_max": threshold_diag["score_holdout_neg_max"],
            "score_aug_neg_max": threshold_diag["score_aug_neg_max"],
            "score_strong_neg_max": threshold_diag["score_strong_neg_max"],
            "aug_neg_total": threshold_diag["aug_neg_total"],
            "aug_neg_scores": {k: round(float(v), 6) for k, v in aug_neg_scores.items()},
            "margin_above_neg_max": threshold_diag["margin_above_neg_max"],
            "margin_above_aug_neg_max": threshold_diag["margin_above_aug_neg_max"],
            "margin_above_strong_neg_max": threshold_diag["margin_above_strong_neg_max"],
            "margin_below_pos_min": threshold_diag["margin_below_pos_min"],
            "margin_target": threshold_diag["margin_target"],
            "neg_margin_target": float(NEG_MARGIN_TARGET),
            "margin_warning": bool(threshold_diag["margin_warning"]),
            "noise_source_seconds": round(float(noise_source.size) / wc.SAMPLE_RATE, 3),
            "synth_noise_snrs_db": list(SYNTH_NOISE_SNRS),
            "negative_fanmix_snr_db": float(NEGATIVE_FANMIX_SNR_DB),
            "negative_gains": list(NEGATIVE_GAINS),
            "threshold_scan": threshold_scan,
            "holdout_pos_scores": {k: round(float(v), 6) for k, v in heldout_pos_scores.items()},
            "holdout_neg_scores": {k: round(float(v), 6) for k, v in heldout_neg_scores.items()},
            "all_pos_hits": int(all_pos_hits),
            "all_pos_total": int(len(all_pos_scores)),
            "all_neg_false_positives": int(all_neg_fp),
            "all_neg_total": int(len(all_neg_scores)),
            "all_pos_scores": {k: round(float(v), 6) for k, v in all_pos_scores.items()},
            "all_neg_scores": {k: round(float(v), 6) for k, v in all_neg_scores.items()},
        }
    )

    base_model["phrase"] = phrase
    base_model["trained_at"] = trained_at
    base_model["threshold"] = round(float(threshold), 4)
    base_model["metrics"] = metrics

    progress(98, f"Menulis model ke {out_dir}…")
    wc.atomic_write_json(out_dir / MODEL_FILENAME, base_model)
    wc.atomic_write_json(out_dir / METRICS_FILENAME, metrics)
    if args.json_out:
        json_out = Path(args.json_out).expanduser()
        wc.atomic_write_json(json_out, metrics)
        _dbg(debug, f"metrics juga ditulis ke {json_out}")
    _dbg(
        debug,
        f"model.json: {model_path} ({model_path.stat().st_size if model_path.exists() else 0} bytes); "
        f"metrics.json: {out_dir / METRICS_FILENAME}; train_seconds={train_seconds}",
    )
    progress(
        100,
        f"Selesai — recall {pos_hits}/{pos_total}, FP {all_neg_fp}/{len(all_neg_scores)} neg user, "
        f"threshold {threshold:.2f}",
    )
    # Exactly one RESULT line, at the very end (12 fields in the documented order).
    print(
        "RESULT " + json.dumps(result, ensure_ascii=False, allow_nan=False),
        flush=True,
    )
    return 0


def main(argv: Optional[Sequence[str]] = None) -> int:
    t_start = time.monotonic()
    parser = build_parser()
    args = parser.parse_args(argv)
    progress = Progress()
    try:
        return run(args, progress, t_start)
    except wc.WakeError as exc:
        print(f"ERROR {exc}", file=sys.stderr, flush=True)
        return 1
    except KeyboardInterrupt:
        raise
    except Exception as exc:  # noqa: BLE001 - always emit the protocol error line
        if getattr(args, "debug", False):
            traceback.print_exc()
        print(f"ERROR {type(exc).__name__}: {exc}", file=sys.stderr, flush=True)
        return 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
