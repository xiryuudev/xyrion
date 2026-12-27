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
# Level augmentation for user positives spans quiet -> loud (0.6x .. 2.2x) so
# the model cannot learn "quiet = wake phrase" (real user positives are quiet,
# ~0.015-0.04 RMS, while their talking negatives are louder, ~0.045-0.06 RMS).
POSITIVE_GAINS = (0.6, 0.8, 1.3, 1.7, 2.2)
# Far-field positives: the user standing away from the laptop -> speech is
# attenuated while room/fan noise remains at its natural level.  Variants:
# (tag, speech_attenuation, noise_gain).  Noise gain 1.0 = user's room-tone
# RMS (from low-energy frames), 1.8-2.2 = fan audible, 3.0 = loud fan.
FAR_VARIANTS = (
    ("far0.35", 0.35, 1.0),
    ("far0.5", 0.5, 1.0),
    ("far0.35quiet", 0.35, 0.5),
)
FAR_FALLBACK_NOISE_RMS = 0.011
# Adaptive runtime energy gate: without noise clips the model is not verified on
# fan audio, so the gate stays ON.  With fan/room clips (session/noise/*.wav or
# --noise-wav) the trainer evaluates their raw streaming scores; the gate is
# turned OFF only when the model itself keeps fan_raw_max at least this far
# below the selected threshold (so far/quiet wake calls are not energy-gated).
NOISE_GATE_MARGIN = 0.20
# Conservative absolute cap on the augmented fan/noise score (see 5b): in the
# v0.9.3 36-clip simulations a model whose augmented noise-clip max was > 0.30
# still scored 0.72-0.93 on longer/full fan captures (margin +0.03 / -0.08 vs
# threshold), so the gate is only turned OFF when BOTH the relative margin and
# this absolute cap hold.  Models with aug max <= 0.30 had full-fan margin
# >= +0.15 (0.64 vs 0.80).
NOISE_GATE_ABS_MAX = 0.30
# Augmented fan/noise evaluation: each noise clip is scored at several gains
# and the clips are also scored as longer tiled streams (both orders), because
# short clips at 1.0x can miss bursts/continuation effects that a longer fan
# capture triggers.
FAN_AUG_GAINS = (1.0, 1.5, 2.0, 2.2)
FAN_AUG_STREAM_SECONDS = 30.0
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
# Negative level augmentation spans quieter-than-fan up to loud talking
# (0.4x .. 1.3x) so quiet/fan-level audio is represented as negative too.
NEGATIVE_GAINS = (0.6, 0.8, 1.3)
NEGATIVE_EXTRA_VARIANTS = (
    "gain0.6",
    "gain0.8",
    "gain1.3",
    "noise",
    "shift+80ms",
    "fanmix",
)
NEGATIVE_NOISE_SIGMA = AUGMENT_NOISE_SIGMA
# Clean room/fan noise is extracted ONLY from low-energy user frames (never
# full talking clips): 80 ms chunks with RMS <= NOISE_FRAME_RMS_MAX, joined to
# up to 15 s (fallback: quietest frames if the room is too loud for the fixed
# threshold).  It is used for (a) mixing into synthetic clips, (b) the user-neg
# `fanmix` variant, and (c) explicit pure-noise negatives.
NOISE_FRAME_RMS_MAX = 0.015
NOISE_SOURCE_MAX_SECONDS = 15.0
NOISE_SOURCE_MIN_SECONDS = 4.0
NOISE_FALLBACK_MAX_SECONDS = 8.0
# Room/fan noise mixed into synthetic clips and the `fanmix` variant at
# SNR = clip RMS / noise RMS (lower dB = louder noise).  With the user's fan
# floor (~0.011 RMS) and level-matched synthetic clips (0.02-0.04 RMS),
# 6-12 dB reproduces the real room's fan-to-speech ratio.
SYNTH_NOISE_SNRS = (10.0, 14.0, 18.0)
NEGATIVE_FANMIX_SNR_DB = 8.0
# Explicit pure-noise negatives built from the clean noise source at several
# gains; 0.6x..3.5x spans quiet room tone up to loud fan captures.
NOISE_NEG_GAINS = (0.6, 1.0, 1.7, 2.5, 3.5)
# External fan/room recordings (--noise-wav / session/noise/*.wav) may be added
# to the clean noise source: the user's in-session quiet frames are often just
# room tone / noise-suppressed mic (not the audible fan), so a short fan-only
# capture is the most reliable hard-negative source.  Up to this many seconds
# of external noise is blended with the quiet-frame noise.
NOISE_EXTERNAL_MAX_SECONDS = 20.0
NOISE_SOURCE_MAX_SECONDS = 20.0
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
NEG_NOISE_TO_SYNTH_WEIGHT = 6.0
# Threshold safety margin above the highest *augmented* user-negative score.
NEG_MARGIN_TARGET = 0.12
# Synthetic clips are level-matched to the user's real clips: target RMS drawn
# from the user-positive / user-negative RMS distribution times a jitter factor
# (so synthetic positives are not always louder than real positives).
SYNTH_POS_LEVEL_JITTER = (0.8, 1.0, 1.3)
SYNTH_NEG_LEVEL_JITTER = (0.7, 1.0, 1.3)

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
        "--synthetic-neg",
        choices=("auto", "off", "force"),
        default=None,
        help="v0.10 synthetic NEGATIVES only (positives are never generated): "
        "'auto' (default; Edge TTS 4 voices + Piper when available, skip failures), "
        "'off' (no synthetic clips), 'force' (error if none could be generated). "
        "Legacy --synthetic is still accepted (off -> off, auto -> auto).",
    )
    parser.add_argument(
        "--synthetic",
        choices=("auto", "off"),
        default=None,
        help="legacy alias for --synthetic-neg auto|off (kept for back-compat)",
    )
    parser.add_argument(
        "--hard-neg-dir",
        default=None,
        metavar="DIR",
        help="hard-negative bank directory (*.wav; default "
        "~/.local/share/xyrion/wake-training/hard-negatives); all clips are "
        "trained and evaluated for false positives",
    )
    parser.add_argument(
        "--hard-neg-limit",
        type=int,
        default=None,
        metavar="N",
        help="use only the N newest hard-negative clips (natural filename order); "
        "default: all clips",
    )
    parser.add_argument(
        "--near-miss-dir",
        default=None,
        metavar="DIR",
        help="near-miss feedback bank directory (*.wav + *.json; default "
        "~/.local/share/xyrion/wake-training/near-miss). Clips whose JSON is "
        "marked verified=true are added as extra near positives (v0.12).",
    )
    parser.add_argument(
        "--eval-only",
        action="store_true",
        help="evaluate the existing model.json in --out-dir on the dataset "
        "(no training); writes metrics.json and prints RESULT",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="load the dataset + holdout plan and print counts, then exit without training",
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
        "--noise-wav",
        action="append",
        default=[],
        metavar="PATH",
        help="optional fan/room-noise recording(s) to add to the clean noise "
        "source (repeatable; session/noise/*.wav are picked up automatically); "
        "used for synthetic noise mixing and pure-noise negatives",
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


def stratified_holdout_indices(n: int, k: int) -> List[int]:
    """Pick ``k`` evenly spread indices across recording order (0..n-1).

    The last-N holdout is confounded with recording order: users often record
    near/loud clips first and far/standing clips last (or try a new position at
    the end), so a last-N holdout evaluates ONLY the hard far clips while
    training gets only near clips.  Evenly spaced indices keep every recording
    phase (near and far) represented in both train and held-out sets.
    """
    if k <= 0 or n <= 0:
        return []
    k = min(k, n)
    picked: List[int] = []
    for i in range(k):
        j = int(math.floor((i + 0.5) * n / float(k)))
        j = min(n - 1, max(0, j))
        while j in picked and j + 1 < n:
            j += 1
        while j in picked and j - 1 >= 0:
            j -= 1
        picked.append(j)
    return sorted(set(picked))


def holdout_counts(n_pos: int, n_neg: int) -> Tuple[int, int]:
    """How many of the last user clips to hold out for evaluation.

    Positives: min(5, max(2, round(n_pos/5))) for n_pos >= 8 (5 of 24, 5 of 36,
    2 of 12), fewer (max 2) for tiny sessions, never leaving zero training
    positives.  Negatives: 1 when there are 2-5 clips (v0.9.3: 2 silent fan +
    3 talking -> all talking negatives stay in training; the one held-out
    negative is the second silent clip), 2 when more than 5, 0 when only 1.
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
    elif n_neg <= 5:
        # v0.9.3 negative plan: 2 silent fan/room clips + 3 talking clips.  Hold
        # out only ONE negative (the interleaved index 1, i.e. the second silent
        # clip) so ALL talking negatives stay in training: holding out an unseen
        # talking style risks a false positive on the user's own ordinary speech
        # (measured: hardest held-out talking clip scored 0.96 when excluded).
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
    negative_only: bool = True,
) -> Tuple[List[str], List[str], float, List[str]]:
    """Generate synthetic TTS clips; returns (pos_paths, neg_paths, seconds, reasons).

    v0.10: synthetic POSITIVES are never generated (``negative_only=True``);
    only negative TTS clips are created (existing phrase/background/near-miss
    lists, Edge 4 voices + Piper).  Never raises on TTS problems; logs progress
    and returns what succeeded.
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
    if negative_only:
        jobs = [j for j in jobs if j.get("polarity") == "neg"]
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
    for path in ([] if negative_only else list_wav_files(synth_pos_dir)):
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
def _make_far_variant(
    pcm: np.ndarray,
    atten: float,
    noise_source: Optional[np.ndarray],
    noise_rms: float,
    noise_gain: float,
    seed: int,
) -> np.ndarray:
    """Simulate a far-field capture: attenuated speech + natural room/fan noise."""
    clip = np.asarray(pcm, dtype=np.int16).reshape(-1)
    base = wc.int16_to_float(clip)
    need = clip.size
    if need == 0:
        return clip
    rng = np.random.default_rng(int(seed) & 0xFFFFFFFF)
    src = np.asarray(noise_source if noise_source is not None else [], dtype=np.int16).reshape(-1)
    target = float(noise_rms or FAR_FALLBACK_NOISE_RMS) * float(noise_gain)
    if src.size:
        reps = int(math.ceil(need / float(src.size))) + 1
        tiled = np.tile(src, reps)
        off = int(rng.integers(0, max(1, tiled.size - need)))
        nz = wc.int16_to_float(tiled[off : off + need])
        cur = float(np.sqrt(np.mean(nz * nz)))
        if cur > 1e-9 and target > 0.0:
            nz = nz * np.float32(target / cur)
        else:
            nz = rng.normal(0.0, max(0.005, target), size=need).astype(np.float32)
    else:
        nz = rng.normal(0.0, max(0.005, target), size=need).astype(np.float32)
    out = base * np.float32(atten) + nz.astype(np.float32)
    return wc.float_to_int16(out)


def positive_variants(
    pcm: np.ndarray,
    noise_seed: int,
    augment: bool = True,
    noise_source: Optional[np.ndarray] = None,
    noise_rms: float = 0.0,
    include_far: bool = True,
) -> List[Tuple[str, np.ndarray, float]]:
    """Build ``(tag, waveform, trailing_silence_seconds)`` variants for one positive clip.

    ``orig`` gets the full 1.5 s context (also used for evaluation); augmented
    variants get 0.5 s trailing silence, enough for their context windows.
    Augmentations: gain 0.6/0.8/1.3/1.7/2.2, mild Gaussian noise, +80 ms start
    shift (prepend silence), -80 ms start shift (trim up to 80 ms of leading
    silence and pad the end), and far-field simulation (speech attenuated
    0.35/0.45/0.5x plus room/fan noise at natural/louder levels; see
    FAR_VARIANTS) so the model learns the user calling from away from the
    laptop (standing, far from mic) instead of only near/loud clips.
    Nothing is trimmed past the start of speech.
    """
    clip = _pad_to_seconds(pcm, POSITIVE_MIN_SECONDS)
    base = wc.int16_to_float(clip)
    variants: List[Tuple[str, np.ndarray, float]] = [
        ("orig", clip, POSITIVE_CONTEXT_SILENCE)
    ]
    if not augment:
        return variants
    for gain in POSITIVE_GAINS:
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
    # Far-field variants: v0.10 adds them to mid/far clips (and to all clips of
    # flat/old sessions where no distance classes exist).
    if include_far:
        for i, (tag, atten, noise_gain) in enumerate(FAR_VARIANTS):
            seed = (int(noise_seed) ^ (0xFA4 + i * 0x101)) & 0xFFFFFFFF
            variants.append(
                (
                    tag,
                    _make_far_variant(clip, atten, noise_source, noise_rms, noise_gain, seed),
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
    noise_source: Optional[np.ndarray] = None,
    noise_rms: float = 0.0,
    include_far: bool = True,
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
    variants = positive_variants(
        pcm, seed, augment=augment, noise_source=noise_source, noise_rms=noise_rms,
        include_far=include_far,
    )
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


def _clip_rms(pcm: np.ndarray) -> float:
    x = wc.int16_to_float(pcm)
    return float(np.sqrt(np.mean(x * x))) if x.size else 0.0


def scale_clip_to_rms(pcm: np.ndarray, target_rms: float) -> np.ndarray:
    """Scale a clip to `target_rms` (full-scale units); clipped to int16."""
    clip = np.asarray(pcm, dtype=np.int16).reshape(-1)
    cur = _clip_rms(clip)
    if clip.size == 0 or cur <= 1e-9 or target_rms <= 0.0:
        return clip
    return wc.float_to_int16(wc.int16_to_float(clip) * np.float32(target_rms / cur))


def load_noise_wavs(
    values: Sequence[str], session_dir: Path, debug: bool = False
) -> List[Tuple[str, np.ndarray]]:
    """Load external fan/room-noise WAVs (--noise-wav + session/noise/*.wav)."""
    paths: List[Path] = []
    for raw in values or []:
        text = os.path.expanduser(str(raw).strip())
        if not text:
            continue
        p = Path(text)
        if p.is_dir():
            paths.extend(sorted(p.glob("*.wav")))
        elif any(ch in text for ch in "*?["):
            paths.extend(Path(m) for m in sorted(glob.glob(text)))
        else:
            paths.append(p)
    noise_dir = session_dir / "noise"
    if noise_dir.is_dir():
        paths.extend(sorted(noise_dir.glob("*.wav")))
    out: List[Tuple[str, np.ndarray]] = []
    seen = set()
    for p in paths:
        rp = str(p.resolve()) if p.exists() else str(p)
        if rp in seen:
            continue
        seen.add(rp)
        try:
            pcm = wc.read_wav_16k_int16(p)
        except Exception as exc:
            _warn(f"melewati noise WAV {p}: {exc}")
            continue
        if pcm.size:
            out.append((p.name, pcm))
            _dbg(debug, f"external noise {p.name}: {pcm.size / SAMPLE_RATE:.2f}s rms={_clip_rms(pcm):.4f}")
    return out


def extract_noise_source(
    clips: Sequence[Tuple[str, np.ndarray]],
    extra_noise: Optional[Sequence[Tuple[str, np.ndarray]]] = None,
    debug: bool = False,
) -> np.ndarray:
    """Build a clean fan/room noise buffer from low-energy frames of user clips.

    Only 80 ms chunks whose RMS is <= NOISE_FRAME_RMS_MAX (0.015) are eligible,
    so talking frames never leak into the noise source.  If that yields less
    than NOISE_SOURCE_MIN_SECONDS (e.g. a loud room), fall back to the quietest
    frames (up to NOISE_FALLBACK_MAX_SECONDS) whose RMS <= max(threshold, p20).
    The selected chunks are deterministically shuffled across all clips and
    capped at NOISE_SOURCE_MAX_SECONDS.
    """
    chunks: List[Tuple[float, np.ndarray]] = []
    for _name, pcm in clips:
        x = wc.int16_to_float(pcm)
        n = wc.CHUNK_SAMPLES
        for i in range(0, x.size - n + 1, n):
            seg = pcm[i : i + n]
            rms = float(np.sqrt(np.mean(x[i : i + n] ** 2)))
            chunks.append((rms, np.ascontiguousarray(seg, dtype=np.int16)))
    selected = [c for c in chunks if c[0] <= NOISE_FRAME_RMS_MAX]
    source = "quiet-frames<=%.3f" % NOISE_FRAME_RMS_MAX
    if chunks and len(selected) * wc.CHUNK_SECONDS < NOISE_SOURCE_MIN_SECONDS:
        all_rms = np.array([c[0] for c in chunks], dtype=np.float64)
        limit = max(NOISE_FRAME_RMS_MAX, float(np.percentile(all_rms, 20)))
        cand = sorted(
            [c for c in chunks if c[0] <= limit], key=lambda t: t[0]
        )
        need = int(round(NOISE_FALLBACK_MAX_SECONDS / wc.CHUNK_SECONDS))
        selected = cand[:need]
        source = "fallback-quietest<=%.3f" % limit
    # External fan/room captures are pure noise: keep them CONTIGUOUS (a random
    # slice per file), never shuffled 80 ms chunks.  Shuffling destroys the
    # fan's temporal/spectral continuity; a model trained on shuffled noise did
    # not reject real continuous fan (measured: pure-noise 0.05 vs real fan
    # 0.99).  Quiet user frames contribute the room-tone part.
    ext_segments: List[np.ndarray] = []
    if extra_noise:
        per_file = NOISE_EXTERNAL_MAX_SECONDS / float(len(extra_noise))
        rng_e = np.random.default_rng(TRAIN_SEED ^ 0x46414E21)  # "FAN!"
        for _name, pcm in extra_noise:
            n = min(pcm.size, int(round(per_file * SAMPLE_RATE)))
            if n <= 0:
                continue
            start = int(rng_e.integers(0, max(1, pcm.size - n + 1)))
            ext_segments.append(np.ascontiguousarray(pcm[start : start + n], dtype=np.int16))
        source += (
            f" + external-fan-contiguous({sum(x.size for x in ext_segments) / SAMPLE_RATE:.1f}s)"
        )
    max_user_quiet = max(
        0.0, NOISE_SOURCE_MAX_SECONDS - sum(x.size for x in ext_segments) / SAMPLE_RATE
    )
    user_room: List[np.ndarray] = []
    if selected and max_user_quiet > 0.0:
        rng = np.random.default_rng(TRAIN_SEED ^ 0x4E4F4953)  # "NOIS"
        order_u = rng.permutation(len(selected))
        n_u = min(len(selected), int(round(max_user_quiet / wc.CHUNK_SECONDS)))
        user_room = [selected[int(i)][1] for i in order_u[:n_u]]
    if ext_segments or user_room:
        # Room tone (stationary chunks) first, then the contiguous fan capture,
        # so random slices through the source still contain long continuous fan
        # segments for mixing and pure-noise negatives.
        out = np.concatenate(user_room + ext_segments).astype(np.int16)
    elif selected:
        rng = np.random.default_rng(TRAIN_SEED ^ 0x4E4F4953)
        order = rng.permutation(len(selected))
        take = min(len(selected), int(round(NOISE_SOURCE_MAX_SECONDS / wc.CHUNK_SECONDS)))
        out = np.concatenate([selected[int(i)][1] for i in order[:take]]).astype(np.int16)
    else:
        return np.zeros(0, dtype=np.int16)
    _dbg(
        debug,
        f"noise source: {len(chunks)} user frames inspected, {len(selected)} eligible "
        f"({source}); room-tone {sum(x.size for x in user_room) / SAMPLE_RATE:.2f}s + "
        f"fan {sum(x.size for x in ext_segments) / SAMPLE_RATE:.2f}s -> "
        f"{out.size / SAMPLE_RATE:.2f}s, rms={_clip_rms(out):.4f}",
    )
    return out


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
    noise_neg_scores: Optional[Sequence[float]] = None,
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
    noise = [float(s) for s in noise_neg_scores] if noise_neg_scores is not None else []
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
    noise_max = max(noise) if noise else aug_max
    strong_max = max(neg_max, aug_max, noise_max)
    ideal = (pos_min + strong_max) / 2.0
    ideal = min(max(ideal, cand[0]), cand[-1])

    scan: List[Dict[str, Any]] = []
    for t in cand:
        hits = sum(1 for s in pos if s >= t)
        fp_all = sum(1 for s in neg if s >= t)
        fp_hold = sum(1 for s in hneg if s >= t)
        fp_aug = sum(1 for s in aug if s >= t)
        fp_noise = sum(1 for s in noise if s >= t)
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
                "noise_neg_false_positives": int(fp_noise),
                "noise_neg_total": int(len(noise)),
                "margin_above_neg_max": round(float(t) - neg_max, 6),
                "margin_above_aug_neg_max": round(float(t) - aug_max, 6),
                "margin_above_noise_neg_max": round(float(t) - noise_max, 6),
                "margin_above_strong_neg_max": round(float(t) - strong_max, 6),
                "margin_below_pos_min": round(pos_min - float(t), 6),
            }
        )

    def _clean(row: Dict[str, Any]) -> bool:
        return (
            row["all_neg_false_positives"] == 0
            and row["aug_neg_false_positives"] == 0
            and row["noise_neg_false_positives"] == 0
        )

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
            def _fp_total(row: Dict[str, Any]) -> int:
                return (
                    row["all_neg_false_positives"]
                    + row["aug_neg_false_positives"]
                    + row["noise_neg_false_positives"]
                )

            min_fp = min(_fp_total(row) for row in scan)
            cand_rows = [row for row in scan if _fp_total(row) == min_fp]
            best = max(
                cand_rows,
                key=lambda r: (
                    r["recall"],
                    -_fp_total(r),
                    r["margin_above_strong_neg_max"],
                    -abs(r["threshold"] - ideal),
                ),
            )
            mode = "best-effort (neg_fp>0)"

    margin_above = float(best["threshold"]) - neg_max
    margin_above_aug = float(best["threshold"]) - aug_max
    margin_above_noise = float(best["threshold"]) - noise_max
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
        "score_noise_neg_max": round(noise_max, 6),
        "score_strong_neg_max": round(strong_max, 6),
        "aug_neg_total": int(len(aug)),
        "noise_neg_total": int(len(noise)),
        "margin_above_neg_max": round(margin_above, 6),
        "margin_above_aug_neg_max": round(margin_above_aug, 6),
        "margin_above_noise_neg_max": round(margin_above_noise, 6),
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
# ════════════════════════════════════════════════════════════════════════════
# v0.10 trainer: 3-distance positives, classified negatives, synthetic
# NEGATIVES only, hard-negative bank, gate_policy + high-confidence bypass.
# ════════════════════════════════════════════════════════════════════════════


def _level_and_mix(
    clips: List[Tuple[str, np.ndarray]],
    targets: Sequence[float],
    jitter: Sequence[float],
    tag: str,
    noise_source: Optional[np.ndarray],
) -> List[Tuple[str, np.ndarray]]:
    """Level-match synthetic clips to user RMS targets and mix clean fan noise."""
    out: List[Tuple[str, np.ndarray]] = []
    for i, (nm, pcm) in enumerate(clips):
        rng = np.random.default_rng(
            (TRAIN_SEED + zlib.crc32(f"{tag}:{nm}".encode("utf-8"))) & 0xFFFFFFFF
        )
        target = float(rng.choice(np.asarray(targets, dtype=np.float64))) * float(
            rng.choice(np.asarray(jitter, dtype=np.float64))
        )
        scaled = scale_clip_to_rms(pcm, target)
        snr = SYNTH_NOISE_SNRS[i % len(SYNTH_NOISE_SNRS)]
        seed = (TRAIN_SEED + zlib.crc32(f"mix:{tag}:{nm}".encode("utf-8"))) & 0xFFFFFFFF
        out.append((nm, mix_noise_into_clip(scaled, noise_source, snr, seed)))
    return out


POS_CLASSES = ("near", "mid", "far")
NEG_CLASSES = ("talk", "media", "ambient")
FAR_CLASS = "far"
GATE_BYPASS_MARGIN = 0.10
GATE_MIN_WINDOW_RMS = 0.012
FAR_RECALL_TARGET = 0.75
HOLDOUT_POS_TARGET = 5


def _default_hard_neg_dir() -> Path:
    return Path.home() / ".local/share/xyrion/wake-training/hard-negatives"


def _default_near_miss_dir() -> Path:
    return Path.home() / ".local/share/xyrion/wake-training/near-miss"


def load_dataset(
    session_dir: Path,
    hard_neg_dir: Optional[str],
    noise_wav_args: Sequence[str],
    debug: bool = False,
    near_miss_dir: Optional[str] = None,
    hard_neg_limit: Optional[int] = None,
) -> Dict[str, Any]:
    """Load a v0.10 session with backward compatibility for flat sessions.

    New layout: pos/{near,mid,far}/*.wav, neg/{talk,media,ambient}/*.wav,
    noise/*.wav, near-miss/*.wav (+ .json), hard-negatives/*.wav (--hard-neg-dir
    or <data>/wake-training/hard-negatives).  Old flat pos/*.wav + neg/*.wav
    (36/5/2 sessions) are mapped to a single positive class "near" and negative
    class "talk" (warned: far recall is not measurable).
    """
    pos_dir = session_dir / "pos"
    neg_dir = session_dir / "neg"
    pos_multi = any((pos_dir / c).is_dir() for c in POS_CLASSES)
    pos_classes: Dict[str, List[Tuple[str, np.ndarray, str]]] = {c: [] for c in POS_CLASSES}
    if pos_multi:
        for c in POS_CLASSES:
            for base, pcm in load_clip_list(pos_dir / c, debug):
                pos_classes[c].append((f"{c}/{base}", pcm, base))
        for base, pcm in load_clip_list(pos_dir, debug):
            pos_classes["near"].append((f"near/{base}", pcm, base))
    else:
        for base, pcm in load_clip_list(pos_dir, debug):
            pos_classes["near"].append((base, pcm, base))
    near_miss: List[Tuple[str, bool]] = []
    # v0.12: read near-miss from the session AND from the runtime feedback bank
    # (--near-miss-dir / <data>/wake-training/near-miss). Only clips whose JSON
    # was verified by local Whisper during Retrain (verified=true) join the
    # positives; unverified clips are counted for diagnostics only.
    nm_dirs: List[Any] = []
    for cand in [session_dir / "near-miss", Path(near_miss_dir).expanduser() if near_miss_dir else _default_near_miss_dir()]:
        try:
            key = cand.resolve()
        except OSError:
            key = cand
        if key in [d[0] for d in nm_dirs]:
            continue
        if cand.is_dir():
            nm_dirs.append((key, cand))  # type: ignore[arg-type]
    seen_miss: set[str] = set()
    for nm_i, (_key, nm_dir) in enumerate(nm_dirs):
        for base, pcm in load_clip_list(nm_dir, debug):
            label = base if nm_i == 0 else f"bank_{base}"
            if label in seen_miss:
                continue
            seen_miss.add(label)
            verified = False
            meta = nm_dir / (Path(base).stem + ".json")
            if meta.is_file():
                try:
                    md = json.loads(meta.read_text(encoding="utf-8"))
                    verified = bool(
                        md.get("verified") or md.get("include_positive") or md.get("phrase_found")
                    )
                except (OSError, ValueError):
                    verified = False
            near_miss.append((label, verified))
            if verified:
                cls = "near"
                pos_classes[cls].append((f"near/{label}" if pos_multi else label, pcm, base))

    neg_multi = any((neg_dir / c).is_dir() for c in NEG_CLASSES)
    neg_classes: Dict[str, List[Tuple[str, np.ndarray, str]]] = {c: [] for c in NEG_CLASSES}
    if neg_multi:
        for c in NEG_CLASSES:
            for base, pcm in load_clip_list(neg_dir / c, debug):
                neg_classes[c].append((f"{c}/{base}", pcm, base))
        for base, pcm in load_clip_list(neg_dir, debug):
            neg_classes["talk"].append((f"talk/{base}", pcm, base))
    else:
        for base, pcm in load_clip_list(neg_dir, debug):
            neg_classes["talk"].append((base, pcm, base))

    # Fan/room noise clips: --noise-wav + session/noise/*.wav.
    fan_clips = load_noise_wavs(list(noise_wav_args or []), session_dir, debug=debug)
    # Media/ambient clips are also used (contiguously) in the noise source.
    media_clips = [(n, p) for n, p, _b in neg_classes["media"]]
    ambient_clips = [(n, p) for n, p, _b in neg_classes["ambient"]]
    ext_for_source: List[Tuple[str, np.ndarray]] = list(fan_clips)
    ext_for_source += [(f"media:{n}", p) for n, p in media_clips]
    if not fan_clips:
        ext_for_source += [(f"ambient:{n}", p) for n, p in ambient_clips]

    hard_dir = Path(hard_neg_dir).expanduser() if hard_neg_dir else _default_hard_neg_dir()
    hard_clips: List[Tuple[str, np.ndarray, str]] = []
    if hard_dir.is_dir():
        for base, pcm in load_clip_list(hard_dir, debug):
            hard_clips.append((f"hard/{base}", pcm, base))
    if hard_neg_limit is not None and hard_neg_limit > 0 and len(hard_clips) > hard_neg_limit:
        hard_clips = hard_clips[-hard_neg_limit:]
    return {
        "pos_classes": pos_classes,
        "neg_classes": neg_classes,
        "pos_multi": pos_multi,
        "neg_multi": neg_multi,
        "near_miss": near_miss,
        "fan_clips": fan_clips,
        "ext_for_source": ext_for_source,
        "hard_clips": hard_clips,
        "hard_dir": str(hard_dir),
    }


def plan_holdout_v2(pos_classes: Dict[str, list], neg_classes: Dict[str, list]) -> Tuple[Dict[str, int], Dict[str, int]]:
    """Stratified per-class holdout allocation (v0.10)."""
    counts = {c: len(pos_classes.get(c, [])) for c in POS_CLASSES}
    total = sum(counts.values())
    if total <= 1:
        hp = 0
    elif total < 8:
        hp = min(2, max(1, total // 2))
        hp = min(hp, total - 1)
    else:
        hp = min(HOLDOUT_POS_TARGET, max(2, int(round(total / 5.0))))
        if all(counts[c] >= 2 for c in POS_CLASSES) and total >= 9:
            hp = max(hp, 3)
        hp = min(hp, total - 1)
    caps = {c: max(0, counts[c] - 1) for c in POS_CLASSES}
    alloc = {c: 0 for c in POS_CLASSES}
    if hp > 0 and counts["far"] >= 2 and caps["far"] > 0:
        if counts["far"] >= 8:
            alloc["far"] = min(2, hp, caps["far"])
        elif hp >= 2:
            alloc["far"] = 1
    rem = hp - sum(alloc.values())
    if rem > 0 and alloc["mid"] == 0 and counts["mid"] >= 2:
        alloc["mid"] = 1
        rem -= 1
    for _ in range(16):
        if rem <= 0:
            break
        weights = {c: max(0, counts[c] - alloc[c]) for c in POS_CLASSES}
        tot = sum(weights.values())
        if tot <= 0:
            break
        progressed = False
        for c in POS_CLASSES:
            if rem <= 0:
                break
            if alloc[c] >= caps[c] or weights[c] <= 0:
                continue
            share = rem * weights[c] / float(tot)
            add = min(caps[c] - alloc[c], rem, max(1, int(round(share))))
            if add > 0:
                alloc[c] += add
                rem -= add
                progressed = True
                tot = sum(max(0, counts[x] - alloc[x]) for x in POS_CLASSES)
        if not progressed:
            break
    for c in POS_CLASSES:
        alloc[c] = min(alloc[c], caps[c], counts[c])
    while sum(alloc.values()) > hp:
        for c in reversed(POS_CLASSES):
            if sum(alloc.values()) <= hp:
                break
            if alloc[c] > 0:
                alloc[c] -= 1
    nalloc = {c: 0 for c in NEG_CLASSES}
    for c in NEG_CLASSES:
        n = len(neg_classes.get(c, []))
        if c == "talk":
            # never hold out talking clips when the talk class is small (<4)
            nalloc[c] = 2 if n >= 8 else (1 if n >= 4 else 0)
        else:
            nalloc[c] = 1 if n >= 2 else 0
    return alloc, nalloc


def split_dataset_v2(
    ds: Dict[str, Any], debug: bool = False
) -> Dict[str, Any]:
    """Split dataset into train/held-out clips per class (stratified)."""
    pos_classes = ds["pos_classes"]
    neg_classes = ds["neg_classes"]
    alloc, nalloc = plan_holdout_v2(pos_classes, neg_classes)
    pos_multi = bool(ds["pos_multi"])
    train_pos: List[Tuple[str, np.ndarray]] = []
    eval_pos: List[Tuple[str, np.ndarray]] = []
    pos_class: Dict[str, str] = {}
    pos_all: List[Tuple[str, np.ndarray]] = []
    pos_hold_names: List[str] = []
    pos_hold_by_class: Dict[str, List[str]] = {c: [] for c in POS_CLASSES}
    for c in POS_CLASSES:
        clips = pos_classes[c]
        idx = set(stratified_holdout_indices(len(clips), alloc[c]))
        for i, (name, pcm, _base) in enumerate(clips):
            pos_class[name] = c
            pos_all.append((name, pcm))
            if i in idx:
                eval_pos.append((name, pcm))
                pos_hold_names.append(name)
                pos_hold_by_class[c].append(name)
            else:
                train_pos.append((name, pcm))
    # negatives: user clips (talk/media/ambient) + hard negatives (always trained + evaluated)
    train_neg: List[Tuple[str, np.ndarray]] = []
    eval_neg: List[Tuple[str, np.ndarray]] = []
    neg_class: Dict[str, str] = {}
    neg_all: List[Tuple[str, np.ndarray]] = []
    neg_hold_names: List[str] = []
    for c in NEG_CLASSES:
        clips = neg_classes[c]
        idx = set(stratified_holdout_indices(len(clips), nalloc[c]))
        for i, (name, pcm, _base) in enumerate(clips):
            neg_class[name] = c
            neg_all.append((name, pcm))
            if i in idx:
                eval_neg.append((name, pcm))
                neg_hold_names.append(name)
            else:
                train_neg.append((name, pcm))
    hard_names: List[str] = []
    for name, pcm, _base in ds["hard_clips"]:
        neg_class[name] = "hard"
        neg_all.append((name, pcm))
        train_neg.append((name, pcm))
        hard_names.append(name)
    if debug:
        _dbg(
            debug,
            f"holdout alloc: pos={alloc} -> heldout {[n for n, _ in eval_pos]}; "
            f"neg={nalloc} -> heldout {[n for n, _ in eval_neg]}; hard={len(hard_names)} "
            f"(all trained+evaluated)",
        )
    return {
        "train_pos": train_pos,
        "eval_pos": eval_pos,
        "pos_all": pos_all,
        "pos_class": pos_class,
        "pos_hold_names": pos_hold_names,
        "pos_hold_by_class": pos_hold_by_class,
        "train_neg": train_neg,
        "eval_neg": eval_neg,
        "neg_all": neg_all,
        "neg_class": neg_class,
        "neg_hold_names": neg_hold_names,
        "hard_names": hard_names,
        "alloc": alloc,
        "nalloc": nalloc,
    }


def select_threshold_v2(
    heldout_pos_scores: Sequence[float],
    pos_by_class: Dict[str, Sequence[float]],
    all_user_neg_scores: Sequence[float],
    heldout_neg_scores: Optional[Sequence[float]] = None,
    aug_neg_scores: Optional[Sequence[float]] = None,
    noise_neg_scores: Optional[Sequence[float]] = None,
    candidates: Sequence[float] = wc.THRESHOLD_CANDIDATES,
    target_recall: float = THRESHOLD_TARGET_RECALL,
    far_target: float = FAR_RECALL_TARGET,
    min_margin: float = NEG_MARGIN_TARGET,
) -> Tuple[float, str, List[Dict[str, Any]], Dict[str, Any]]:
    """v0.10 threshold selection: overall recall + far recall + FP=0 everywhere.

    Feasible = overall held-out recall >= 0.8, far held-out recall >= 0.75 (when
    a far class exists), FP == 0 on all user+hard negatives, augmented
    negatives and pure-noise negatives.  Prefer candidates with a >= 0.12
    safety margin above the highest negative score; pick the one closest to the
    midpoint between held-out pos minimum and that highest negative score.
    """
    pos = [float(s) for s in heldout_pos_scores]
    neg = [float(s) for s in all_user_neg_scores]
    hneg = [float(s) for s in heldout_neg_scores] if heldout_neg_scores is not None else []
    aug = [float(s) for s in aug_neg_scores] if aug_neg_scores is not None else []
    noise = [float(s) for s in noise_neg_scores] if noise_neg_scores is not None else []
    by_cls = {c: [float(s) for s in vals] for c, vals in (pos_by_class or {}).items() if vals}
    far_scores = by_cls.get(FAR_CLASS, [])
    far_total = len(far_scores)
    cand = [float(t) for t in candidates]
    if not cand:
        raise wc.WakeError("no threshold candidates")
    if not pos:
        raise wc.WakeError("tidak ada skor positif untuk memilih threshold")
    pos_min = min(pos)
    pos_med = float(np.median(pos))
    pos_max = max(pos)
    neg_max = max(neg) if neg else 0.0
    neg_med = float(np.median(neg)) if neg else 0.0
    hneg_max = max(hneg) if hneg else 0.0
    aug_max = max(aug) if aug else neg_max
    noise_max = max(noise) if noise else aug_max
    strong_max = max(neg_max, aug_max, noise_max)
    ideal = (pos_min + strong_max) / 2.0
    ideal = min(max(ideal, cand[0]), cand[-1])
    scan: List[Dict[str, Any]] = []
    for t in cand:
        hits = sum(1 for s in pos if s >= t)
        fp_all = sum(1 for s in neg if s >= t)
        fp_hold = sum(1 for s in hneg if s >= t)
        fp_aug = sum(1 for s in aug if s >= t)
        fp_noise = sum(1 for s in noise if s >= t)
        recall = hits / float(len(pos))
        far_hits = sum(1 for s in far_scores if s >= t)
        far_recall = (far_hits / float(far_total)) if far_total else 0.0
        cls_recall = {
            c: {"hits": int(sum(1 for s in vals if s >= t)), "total": int(len(vals)),
                "recall": round(sum(1 for s in vals if s >= t) / float(len(vals)), 6)}
            for c, vals in by_cls.items()
        }
        scan.append(
            {
                "threshold": round(float(t), 4),
                "recall": round(recall, 6),
                "pos_hits": int(hits),
                "pos_total": int(len(pos)),
                "far_recall": round(far_recall, 6),
                "far_hits": int(far_hits),
                "far_total": int(far_total),
                "class_recall": cls_recall,
                "false_positives": int(fp_hold),
                "neg_total": int(len(hneg)),
                "all_neg_false_positives": int(fp_all),
                "all_neg_total": int(len(neg)),
                "aug_neg_false_positives": int(fp_aug),
                "aug_neg_total": int(len(aug)),
                "noise_neg_false_positives": int(fp_noise),
                "noise_neg_total": int(len(noise)),
                "margin_above_neg_max": round(float(t) - neg_max, 6),
                "margin_above_aug_neg_max": round(float(t) - aug_max, 6),
                "margin_above_noise_neg_max": round(float(t) - noise_max, 6),
                "margin_above_strong_neg_max": round(float(t) - strong_max, 6),
                "margin_below_pos_min": round(pos_min - float(t), 6),
            }
        )

    def _clean(row: Dict[str, Any]) -> bool:
        return (
            row["all_neg_false_positives"] == 0
            and row["aug_neg_false_positives"] == 0
            and row["noise_neg_false_positives"] == 0
        )

    def _far_ok(row: Dict[str, Any]) -> bool:
        return far_total == 0 or row["far_recall"] >= far_target - 1e-12

    feasible = [r for r in scan if _clean(r) and r["recall"] >= target_recall - 1e-12 and _far_ok(r)]
    safe = [r for r in feasible if r["margin_above_strong_neg_max"] >= float(min_margin) - 1e-12]
    far_tag = f"far>={far_target:g}&" if far_total else ""
    if safe:
        best = min(safe, key=lambda r: (abs(r["threshold"] - ideal), -r["threshold"]))
        mode = f"recall>={target_recall:g}&{far_tag}neg_fp=0&margin>={min_margin:g}"
    elif feasible:
        best = max(feasible, key=lambda r: (r["margin_above_strong_neg_max"], -abs(r["threshold"] - ideal), r["threshold"]))
        mode = f"recall>={target_recall:g}&{far_tag}neg_fp=0 (margin<{min_margin:g})"
    else:
        def _ok_core(row: Dict[str, Any]) -> bool:
            return _clean(row) and _far_ok(row)
        core = [r for r in scan if _ok_core(r)]
        if core:
            best = max(core, key=lambda r: (r["recall"], r["margin_above_strong_neg_max"], -abs(r["threshold"] - ideal)))
            mode = f"neg_fp=0&{far_tag}recall<{target_recall:g}"
        else:
            def _fp_total(row: Dict[str, Any]) -> int:
                return row["all_neg_false_positives"] + row["aug_neg_false_positives"] + row["noise_neg_false_positives"]
            min_fp = min(_fp_total(r) for r in scan)
            cand_rows = [r for r in scan if _fp_total(r) == min_fp]
            best = max(cand_rows, key=lambda r: (r["far_recall"] if far_total else 0.0, r["recall"], -_fp_total(r), r["margin_above_strong_neg_max"], -abs(r["threshold"] - ideal)))
            mode = "best-effort (neg_fp>0)"
    thr = float(best["threshold"])
    diag = {
        "ideal_threshold": round(float(ideal), 4),
        "score_pos_min": round(pos_min, 6),
        "score_pos_median": round(pos_med, 6),
        "score_pos_max": round(pos_max, 6),
        "score_neg_max": round(neg_max, 6),
        "score_neg_median": round(neg_med, 6),
        "score_holdout_neg_max": round(hneg_max, 6),
        "score_aug_neg_max": round(aug_max, 6),
        "score_noise_neg_max": round(noise_max, 6),
        "score_strong_neg_max": round(strong_max, 6),
        "aug_neg_total": int(len(aug)),
        "noise_neg_total": int(len(noise)),
        "margin_above_neg_max": round(thr - neg_max, 6),
        "margin_above_aug_neg_max": round(thr - aug_max, 6),
        "margin_above_noise_neg_max": round(thr - noise_max, 6),
        "margin_above_strong_neg_max": round(thr - strong_max, 6),
        "margin_below_pos_min": round(pos_min - thr, 6),
        "margin_target": float(min_margin),
        "margin_warning": bool(thr - strong_max < min_margin),
        "far_recall": best["far_recall"],
        "far_hits": best["far_hits"],
        "far_total": best["far_total"],
        "far_recall_target": float(far_target),
        "class_recall": best["class_recall"],
    }
    return thr, mode, scan, diag


def _orig_windows(
    models: wc.FeatureModels,
    clips: Sequence[Tuple[str, np.ndarray]],
    debug: bool = False,
) -> Dict[str, np.ndarray]:
    """Runtime-equivalent windows for original clips (+1.5 s trailing silence)."""
    out: Dict[str, np.ndarray] = {}
    for name, pcm in clips:
        wins = models.streaming_windows(_context_audio(pcm, wc.TRAILING_SILENCE_SECONDS))
        if wins.shape[0]:
            out[name] = wins
    return out


def compute_fan_metrics(
    models: wc.FeatureModels,
    scorer: wc.ModelScorer,
    fan_clips: Sequence[Tuple[str, np.ndarray]],
    debug: bool = False,
) -> Dict[str, Any]:
    """Raw + conservative augmented/tiled fan/noise scores (same streaming eval)."""
    fan_raw_scores: Dict[str, float] = {}
    fan_aug_scores: Dict[str, float] = {}
    for nm, pcm in fan_clips:
        nw = models.streaming_windows(_context_audio(pcm, wc.TRAILING_SILENCE_SECONDS))
        fan_raw_scores[nm] = _max_score_windows(scorer, nw)
        base = wc.int16_to_float(pcm)
        for gain in FAN_AUG_GAINS:
            gw = models.streaming_windows(
                _context_audio(wc.float_to_int16(base * np.float32(gain)), wc.TRAILING_SILENCE_SECONDS)
            )
            fan_aug_scores[f"{nm}@{gain:g}x"] = _max_score_windows(scorer, gw)
    if fan_clips:
        clips_i16 = [pcm for _nm, pcm in fan_clips]
        stream_n = int(round(FAN_AUG_STREAM_SECONDS * SAMPLE_RATE))
        for order_tag, ordered in (("fwd", clips_i16), ("rev", list(reversed(clips_i16)))):
            unit = np.concatenate(ordered).astype(np.int16)
            reps = int(math.ceil(stream_n / float(max(1, unit.size))))
            lw = models.streaming_windows(
                _context_audio(np.tile(unit, reps)[:stream_n].astype(np.int16), wc.TRAILING_SILENCE_SECONDS)
            )
            fan_aug_scores[f"tiled_{order_tag}"] = _max_score_windows(scorer, lw)
    return {
        "fan_raw_scores": fan_raw_scores,
        "fan_aug_scores": fan_aug_scores,
        "fan_raw_max": max(fan_raw_scores.values()) if fan_raw_scores else None,
        "fan_raw_max_aug": max(fan_aug_scores.values()) if fan_aug_scores else None,
        "noise_clips": [nm for nm, _p in fan_clips],
    }


def decide_gate(
    threshold: float,
    fan_metrics: Dict[str, Any],
    media_raw_max: Optional[float],
    hard_neg_raw_max: Optional[float],
) -> Tuple[bool, str]:
    """Conservative noise_gate rule (v0.10, same as v0.9.3 + media/hard)."""
    fan_aug = fan_metrics.get("fan_raw_max_aug")
    fan_max = fan_metrics.get("fan_raw_max")
    problems: List[str] = []
    if not fan_metrics.get("noise_clips"):
        problems.append("no fan/noise clips (session/noise/*.wav or --noise-wav)")
    else:
        rel = float(threshold) - NOISE_GATE_MARGIN
        if fan_aug is None or fan_aug > rel:
            problems.append(f"fan_raw_max_aug {fan_aug} > threshold-{NOISE_GATE_MARGIN:g} ({rel:.2f})")
        if fan_aug is None or fan_aug > NOISE_GATE_ABS_MAX:
            problems.append(f"fan_raw_max_aug {fan_aug} > {NOISE_GATE_ABS_MAX:g}")
    rel = float(threshold) - NOISE_GATE_MARGIN
    if media_raw_max is not None and media_raw_max > rel:
        problems.append(f"media_raw_max {media_raw_max:.3f} > threshold-{NOISE_GATE_MARGIN:g} ({rel:.2f})")
    if hard_neg_raw_max is not None and hard_neg_raw_max > rel:
        problems.append(f"hard_neg_raw_max {hard_neg_raw_max:.3f} > threshold-{NOISE_GATE_MARGIN:g} ({rel:.2f})")
    if problems:
        return True, "energy gate ON: " + "; ".join(problems)
    return (
        False,
        f"noise_gate OFF: fan_raw_max_aug {fan_aug:.3f} <= min(threshold-{NOISE_GATE_MARGIN:g}={rel:.2f}, "
        f"{NOISE_GATE_ABS_MAX:g}) and media/hard-neg raw <= {rel:.2f}",
    )


def _gate_policy_dict() -> Dict[str, Any]:
    return {
        "mode": "high_conf_bypass",
        "bypass_margin": float(GATE_BYPASS_MARGIN),
        "min_window_rms": float(GATE_MIN_WINDOW_RMS),
    }


def _log_gate(debug: bool, tag: str, threshold: float, fan_metrics: Dict[str, Any], media_raw_max, hard_neg_raw_max, noise_gate: bool, reason: str) -> None:
    _dbg(
        debug,
        f"{tag}: fan_raw_max={fan_metrics.get('fan_raw_max')} "
        f"fan_raw_max_aug={fan_metrics.get('fan_raw_max_aug')} "
        f"media_raw_max={media_raw_max} hard_neg_raw_max={hard_neg_raw_max} "
        f"threshold={threshold:.2f} -> noise_gate={noise_gate} ({reason}); "
        "raw=" + ", ".join(f"{k}={v:.3f}" for k, v in fan_metrics.get("fan_raw_scores", {}).items())
        + "; aug=" + ", ".join(f"{k}={v:.3f}" for k, v in fan_metrics.get("fan_aug_scores", {}).items()),
    )


def _resolve_synthetic_neg(args: argparse.Namespace) -> str:
    """Resolve --synthetic-neg (auto|off|force) with legacy --synthetic fallback."""
    sn = getattr(args, "synthetic_neg", None)
    legacy = getattr(args, "synthetic", None)
    if sn:
        mode = str(sn)
    elif legacy is not None:
        mode = "off" if legacy == "off" else "auto"
    else:
        mode = "auto"
    return mode


# ── v0.10 trainer ────────────────────────────────────────────────────────────
def run(args: argparse.Namespace, progress: Progress, t_start: float) -> int:
    debug = bool(args.debug)
    if getattr(args, "eval_only", False):
        return run_eval_only(args, progress, t_start)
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
    synth_mode = _resolve_synthetic_neg(args)
    feature_dir = wc.resolve_feature_dir(feature_dir=args.feature_dir, model_dir=out_dir)
    _dbg(debug, f"session dir: {session_dir}")
    _dbg(debug, f"out dir:     {out_dir}")
    _dbg(debug, f"feature dir: {feature_dir}")
    _dbg(debug, f"phrase:      {phrase!r}")
    _dbg(debug, f"synthetic-neg: {synth_mode} (legacy --synthetic={getattr(args, 'synthetic', None)}); synthetic positives: never generated")
    progress(2, "Menyiapkan model fitur openWakeWord…")
    train_ncpu = max(1, min(8, os.cpu_count() or 1))
    models = wc.FeatureModels(feature_dir, ncpu=train_ncpu, debug=debug)
    _dbg(debug, f"feature models loaded (ncpu={train_ncpu})")

    # ── 1. Read v0.10 dataset (multi-class; flat sessions map to near/talk) ──
    progress(4, "Membaca sesi latih…")
    ds = load_dataset(
        session_dir,
        getattr(args, "hard_neg_dir", None),
        getattr(args, "noise_wav", []) or [],
        debug=debug,
        near_miss_dir=getattr(args, "near_miss_dir", None),
        hard_neg_limit=getattr(args, "hard_neg_limit", None),
    )
    sp = split_dataset_v2(ds, debug=debug)
    train_pos_clips = sp["train_pos"]
    eval_pos_clips = sp["eval_pos"]
    pos_all = sp["pos_all"]
    pos_class = sp["pos_class"]
    train_neg_clips = sp["train_neg"]
    eval_neg_clips = sp["eval_neg"]
    neg_class = sp["neg_class"]
    hard_names = set(sp["hard_names"])
    pos_multi = bool(ds["pos_multi"])
    if not pos_all:
        raise wc.WakeError(f"tidak ada klip positif yang bisa dibaca di {session_dir / 'pos'} (butuh pos/*.wav atau pos/{near,mid,far}/*.wav)")
    if not sp["neg_all"]:
        raise wc.WakeError(f"tidak ada klip negatif yang bisa dibaca di {session_dir / 'neg'} (butuh neg/*.wav atau neg/{talk,media,ambient}/*.wav)")
    if not pos_multi:
        _warn("sesi flat lama: semua positif dianggap satu kelas (near); far recall tidak terukur")
    for c in POS_CLASSES:
        n = len(ds["pos_classes"][c])
        if n:
            _dbg(debug, f"  pos/{c}: {n} klip")
    for c in NEG_CLASSES:
        n = len(ds["neg_classes"][c])
        if n:
            _dbg(debug, f"  neg/{c}: {n} klip")
    _dbg(debug, f"  noise clips: {[nm for nm, _p in ds['fan_clips']]}; hard negatives: {len(hard_names)} from {ds['hard_dir']}")
    _dbg(debug, f"  near-miss: {ds['near_miss']}")
    for name, pcm in pos_all:
        _dbg(debug, f"  user pos {name}: {pcm.size / SAMPLE_RATE:.2f}s")
    for name, pcm in sp["neg_all"]:
        _dbg(debug, f"  user neg {name}: {pcm.size / SAMPLE_RATE:.2f}s")
    progress(
        6,
        f"Membaca {len(pos_all)} klip positif ({', '.join(f'{c}={len(ds['pos_classes'][c])}' for c in POS_CLASSES if ds['pos_classes'][c])}), "
        f"{len(sp['neg_all'])} negatif (talk={len(ds['neg_classes']['talk'])}, media={len(ds['neg_classes']['media'])}, "
        f"ambient={len(ds['neg_classes']['ambient'])}, hard={len(hard_names)}; held-out: {len(eval_pos_clips)} pos, {len(eval_neg_clips)} neg)",
    )

    if getattr(args, "dry_run", False):
        progress(100, f"Dry-run: {len(pos_all)} pos, {len(sp['neg_all'])} neg ({len(hard_names)} hard), "
                      f"{len(ds['fan_clips'])} noise, holdout pos={sp['alloc']} neg={sp['nalloc']}")
        return 0

    # ── 2. Synthetic TTS: NEGATIVES ONLY ─────────────────────────────────────
    synth_neg_paths: List[str] = []
    synthetic_seconds = 0.0
    synth_reasons: List[str] = []
    if synth_mode in ("auto", "force"):
        _sp, synth_neg_paths, synthetic_seconds, synth_reasons = generate_synthetic(
            session_dir=session_dir,
            phrase=phrase,
            edge_arg=args.edge_tts,
            piper_arg=args.piper,
            piper_model_args=args.piper_model,
            progress=progress,
            debug=debug,
        )
        if synth_mode == "force" and not synth_neg_paths:
            raise wc.WakeError(
                "synthetic-neg mode=force tetapi tidak ada klip sintetis negatif yang berhasil dibuat: "
                + ("; ".join(synth_reasons) if synth_reasons else "TTS tidak tersedia")
            )
    else:
        progress(10, "Sintetis dimatikan (--synthetic-neg off); memakai klip user saja")
        _dbg(debug, "synthetic-neg off: skipping TTS and session/synthetic/*")
    synth_neg_clips: List[Tuple[str, np.ndarray]] = []
    for path in synth_neg_paths:
        try:
            synth_neg_clips.append((Path(path).name, wc.read_wav_16k_int16(path)))
        except wc.WakeError as exc:
            _warn(f"melewati klip sintetis negatif {path}: {exc}")
    synth_pos_clips: List[Tuple[str, np.ndarray]] = []  # synthetic positives are NEVER generated

    # ── 2b. Clean noise source (quiet user frames + contiguous fan/ambient/media)
    user_all_for_noise = list(pos_all) + [(n, p) for n, p in sp["neg_all"]]
    noise_source = extract_noise_source(user_all_for_noise, extra_noise=ds["ext_for_source"], debug=debug)
    noise_rms = _clip_rms(noise_source) if noise_source.size else 0.0
    _dbg(
        debug,
        f"noise source: {noise_source.size / SAMPLE_RATE:.2f}s, rms={noise_rms:.4f}; "
        f"external segments from: {[nm for nm, _p in ds['ext_for_source']]}",
    )
    neg_rms = [_clip_rms(pcm) for _n, pcm in train_neg_clips] or [0.05]
    neg_rms = [r for r in neg_rms if r > 1e-4] or [0.05]
    if synth_neg_clips:
        synth_neg_clips = _level_and_mix(synth_neg_clips, neg_rms, SYNTH_NEG_LEVEL_JITTER, "mixneg", noise_source)
        _dbg(debug, f"synth level+mix: {len(synth_neg_clips)} neg clips, targets user neg RMS [{min(neg_rms):.3f},{max(neg_rms):.3f}], SNRs {SYNTH_NOISE_SNRS}")

    # ── 3. Feature extraction ────────────────────────────────────────────────
    t_feat = time.monotonic()
    progress(66, f"Mengekstrak fitur positif ({len(train_pos_clips)} klip user, tanpa sintetis)…")
    pos_blocks: List[np.ndarray] = []
    pos_weights: List[np.ndarray] = []
    eval_pos_windows: Dict[str, np.ndarray] = {}

    def _add_pos_clip(name: str, windows: np.ndarray, total_weight: float) -> None:
        if windows.shape[0] == 0:
            return
        pos_blocks.append(windows.astype(np.float64))
        pos_weights.append(np.full(windows.shape[0], float(total_weight) / windows.shape[0]))

    for name, pcm in train_pos_clips:
        cls = pos_class.get(name, "near")
        include_far = (not pos_multi) or cls in ("mid", "far")
        wins, eval_w = build_positive_examples(
            models, pcm, name, augment=True, noise_source=noise_source, noise_rms=noise_rms,
            include_far=include_far, debug=debug,
        )
        _add_pos_clip(name, wins, POS_USER_CLIP_WEIGHT)
        if eval_w is not None:
            eval_pos_windows[name] = eval_w
    for name, pcm in eval_pos_clips:
        _wins, eval_w = build_positive_examples(models, pcm, name, augment=False, debug=debug)
        if eval_w is not None:
            eval_pos_windows[name] = eval_w
    if not pos_blocks:
        raise wc.WakeError("tidak ada window positif yang bisa dibentuk dari klip yang ada")
    X_pos = np.vstack(pos_blocks)
    W_pos = np.concatenate(pos_weights)
    progress(68, f"Fitur positif siap: {X_pos.shape[0]} window dari {len(train_pos_clips)} klip user (tanpa sintetis; bobot efektif {W_pos.sum():.1f})")

    # 3b. Negatives: user classes + hard negatives (augmented, 4x), pure noise (6x), synthetic (1x)
    progress(70, f"Mengekstrak fitur negatif ({len(train_neg_clips)} klip user+hard + {len(synth_neg_clips)} sintetis + noise)…")
    user_neg_tags: Tuple[str, ...] = ("orig",) + tuple(NEGATIVE_EXTRA_VARIANTS)
    user_neg_blocks: List[np.ndarray] = []
    noise_neg_blocks: List[np.ndarray] = []
    synth_neg_blocks: List[np.ndarray] = []
    eval_neg_windows: Dict[str, np.ndarray] = {}
    train_aug_windows: Dict[str, np.ndarray] = {}
    noise_neg_windows: Dict[str, np.ndarray] = {}
    for name, pcm in train_neg_clips:
        wins, orig_wins = build_negative_examples(models, pcm, name, user_neg_tags, noise_source=noise_source, debug=debug)
        if wins.shape[0]:
            user_neg_blocks.append(wins.astype(np.float64))
            train_aug_windows[name] = wins
        if orig_wins.shape[0]:
            eval_neg_windows[name] = orig_wins
    for name, pcm in eval_neg_clips:
        _wins, orig_wins = build_negative_examples(models, pcm, name, ("orig",), noise_source=noise_source, debug=debug)
        if orig_wins.shape[0]:
            eval_neg_windows[name] = orig_wins
    if noise_source.size:
        for gain in NOISE_NEG_GAINS:
            gain = float(gain)
            wave = wc.float_to_int16(wc.int16_to_float(noise_source) * np.float32(gain))
            wins = models.streaming_windows(_context_audio(wave, NEGATIVE_TRAILING_SILENCE))
            nm = f"noise_gain{gain:g}"
            if wins.shape[0]:
                noise_neg_blocks.append(wins.astype(np.float64))
                noise_neg_windows[nm] = wins
    for name, pcm in synth_neg_clips:
        wins, _orig_wins = build_negative_examples(models, pcm, name, ("orig",), debug=debug)
        if wins.shape[0]:
            synth_neg_blocks.append(wins.astype(np.float64))
    if not user_neg_blocks and not synth_neg_blocks and not noise_neg_blocks:
        raise wc.WakeError("tidak ada window negatif yang bisa dibentuk dari klip yang ada")
    n_user_neg = int(sum(b.shape[0] for b in user_neg_blocks))
    n_noise_neg = int(sum(b.shape[0] for b in noise_neg_blocks))
    n_synth_neg = int(sum(b.shape[0] for b in synth_neg_blocks))
    X_neg = np.vstack(user_neg_blocks + noise_neg_blocks + synth_neg_blocks)
    feature_seconds = time.monotonic() - t_feat
    progress(72, f"Fitur negatif siap: {X_neg.shape[0]} window dari {len(train_neg_clips)} klip user+hard + {len(synth_neg_clips)} sintetis + noise")

    # Class weights: total negative = 2x positive.  Inside negatives: pure-noise
    # 6x, user/hard negatives 4x, synthetic negatives 1x (per window).
    pos_total_weight = float(W_pos.sum())
    total_neg_weight = NEG_TO_POS_WEIGHT_RATIO * pos_total_weight
    if n_synth_neg == 0:
        synth_neg_window_weight = 0.0
        if n_noise_neg == 0 or n_user_neg == 0:
            user_neg_window_weight = total_neg_weight / float(max(1, n_user_neg))
            noise_neg_window_weight = total_neg_weight / float(max(1, n_noise_neg)) if n_noise_neg and not n_user_neg else 0.0
        else:
            denom = NEG_USER_TO_SYNTH_WEIGHT * float(n_user_neg) + NEG_NOISE_TO_SYNTH_WEIGHT * float(n_noise_neg)
            unit_weight = total_neg_weight / denom
            user_neg_window_weight = NEG_USER_TO_SYNTH_WEIGHT * unit_weight
            noise_neg_window_weight = NEG_NOISE_TO_SYNTH_WEIGHT * unit_weight
    else:
        denom = NEG_USER_TO_SYNTH_WEIGHT * float(n_user_neg) + NEG_NOISE_TO_SYNTH_WEIGHT * float(n_noise_neg) + float(n_synth_neg)
        synth_neg_window_weight = total_neg_weight / denom
        user_neg_window_weight = NEG_USER_TO_SYNTH_WEIGHT * synth_neg_window_weight
        noise_neg_window_weight = NEG_NOISE_TO_SYNTH_WEIGHT * synth_neg_window_weight
    W_neg = np.concatenate([
        np.full(n_user_neg, user_neg_window_weight, dtype=np.float64),
        np.full(n_noise_neg, noise_neg_window_weight, dtype=np.float64),
        np.full(n_synth_neg, synth_neg_window_weight, dtype=np.float64),
    ])
    user_neg_weight = float(W_neg[:n_user_neg].sum())
    noise_neg_weight = float(W_neg[n_user_neg : n_user_neg + n_noise_neg].sum())
    synth_neg_weight = float(W_neg[n_user_neg + n_noise_neg :].sum())
    _dbg(
        debug,
        f"training data: pos windows={X_pos.shape[0]} weight={pos_total_weight:.2f}; "
        f"neg windows={X_neg.shape[0]} weight={W_neg.sum():.2f} "
        f"[user+hard {n_user_neg}/{user_neg_weight:.2f} wt; noise {n_noise_neg}/{noise_neg_weight:.2f} wt; "
        f"synth {n_synth_neg}/{synth_neg_weight:.2f} wt; per-window user:noise:synth=4:6:1]; "
        f"ratio neg:pos={W_neg.sum() / pos_total_weight:.2f}; feature extraction {feature_seconds:.2f}s",
    )

    # ── 4. Fit logistic regression ───────────────────────────────────────────
    progress(74, f"Melatih model logistic regression (C={LOGREG_C:g}, {X_pos.shape[0]}+{X_neg.shape[0]} window)…")
    t_fit = time.monotonic()
    X_all = np.vstack((X_pos, X_neg))
    y_all = np.concatenate((np.ones(X_pos.shape[0], dtype=np.float64), np.zeros(X_neg.shape[0], dtype=np.float64)))
    sw_all = np.concatenate((W_pos, W_neg))
    mean, std = wc.fit_standardizer(X_all)
    X_std = (X_all - mean) / std
    weights, bias, fit_info = wc.fit_logistic_regression(
        X_std, y_all, C=LOGREG_C, max_iter=LOGREG_MAX_ITER, sample_weight=sw_all,
        debug=(lambda msg: _dbg(debug, msg)) if debug else None,
    )
    fit_seconds = time.monotonic() - t_fit
    train_acc = float(np.mean(((X_std @ weights + bias) >= 0.0) == (y_all > 0.5)))
    _dbg(debug, f"fit: {X_all.shape[0]}x{X_all.shape[1]}, C={LOGREG_C}, weights pos={W_pos.sum():.1f} neg={W_neg.sum():.1f}, iters={fit_info['iterations']}, obj={fit_info['objective']:.6f}, train_acc={train_acc:.4f}, fit={fit_seconds:.2f}s")
    progress(84, f"Model terlatih ({fit_info['iterations']} iterasi, {fit_seconds:.1f} dtk, akurasi latih {train_acc * 100:.0f}%)")
    base_model: Dict[str, Any] = {
        "version": wc.MODEL_VERSION,
        "phrase": phrase,
        "trained_at": "",
        "threshold": 0.5,
        "window_frames": wc.WINDOW_FRAMES,
        "feature_dim": wc.FEATURE_DIM,
        "standardization": {"mean": [float(v) for v in mean.tolist()], "std": [float(v) for v in std.tolist()]},
        "weights": [float(v) for v in weights.tolist()],
        "bias": float(bias),
        "metrics": {},
        "synthetic": {"pos": 0, "neg": len(synth_neg_clips)},
    }
    scorer = wc.ModelScorer(base_model)

    # ── 5. Runtime-style evaluation + threshold selection ────────────────────
    t_eval = time.monotonic()
    progress(86, "Mengevaluasi klip held-out per kelas dan semua negatif user/hard/media/ambient…")
    all_pos_scores = {n: _max_score_windows(scorer, w) for n, w in eval_pos_windows.items()}
    all_neg_scores = {n: _max_score_windows(scorer, w) for n, w in eval_neg_windows.items()}
    aug_neg_scores = {n: _max_score_windows(scorer, w) for n, w in train_aug_windows.items()}
    noise_neg_scores = {n: _max_score_windows(scorer, w) for n, w in noise_neg_windows.items()}
    heldout_pos_names = [n for n, _ in eval_pos_clips if n in all_pos_scores]
    if not heldout_pos_names:
        heldout_pos_names = list(all_pos_scores.keys())
    heldout_pos_scores = {n: all_pos_scores[n] for n in heldout_pos_names}
    pos_hold_by_class: Dict[str, List[float]] = {c: [] for c in POS_CLASSES}
    for n in heldout_pos_names:
        pos_hold_by_class.setdefault(pos_class.get(n, "near"), []).append(all_pos_scores[n])
    heldout_neg_names = [n for n, _ in eval_neg_clips if n in all_neg_scores]
    heldout_neg_scores = {n: all_neg_scores[n] for n in heldout_neg_names}
    _dbg(debug, "held-out pos scores: " + ", ".join(f"{k}={v:.4f}" for k, v in heldout_pos_scores.items()))
    _dbg(debug, "all neg (user+hard) scores: " + ", ".join(f"{k}={v:.4f}" for k, v in all_neg_scores.items()))
    _dbg(debug, "aug neg scores: " + ", ".join(f"{k}={v:.4f}" for k, v in aug_neg_scores.items()))
    _dbg(debug, "pure-noise neg scores: " + ", ".join(f"{k}={v:.4f}" for k, v in noise_neg_scores.items()))
    if not heldout_pos_scores:
        raise wc.WakeError("tidak ada skor positif held-out untuk memilih threshold")
    progress(90, "Memilih threshold 0.30–0.90 (overall recall, far recall, FP=0 user/hard/media/ambient/noise, margin)…")
    threshold, threshold_mode, threshold_scan, threshold_diag = select_threshold_v2(
        list(heldout_pos_scores.values()), pos_hold_by_class,
        list(all_neg_scores.values()), list(heldout_neg_scores.values()),
        aug_neg_scores=list(aug_neg_scores.values()), noise_neg_scores=list(noise_neg_scores.values()),
    )
    pos_hits = int(sum(1 for s in heldout_pos_scores.values() if s >= threshold))
    pos_total = int(len(heldout_pos_scores))
    recall = pos_hits / float(pos_total) if pos_total else 0.0
    false_positives = int(sum(1 for s in heldout_neg_scores.values() if s >= threshold))
    neg_total = int(len(heldout_neg_scores))
    all_pos_hits = int(sum(1 for s in all_pos_scores.values() if s >= threshold))
    all_neg_fp = int(sum(1 for s in all_neg_scores.values() if s >= threshold))
    media_names = [n for n, c in neg_class.items() if c == "media"]
    ambient_names = [n for n, c in neg_class.items() if c == "ambient"]
    talk_names = [n for n, c in neg_class.items() if c == "talk"]
    hard_neg_scores = {n: all_neg_scores[n] for n in hard_names if n in all_neg_scores}
    media_scores = {n: all_neg_scores[n] for n in media_names if n in all_neg_scores}
    media_raw_max = max(media_scores.values()) if media_scores else None
    media_neg_fp = int(sum(1 for s in media_scores.values() if s >= threshold))
    hard_neg_raw_max = max(hard_neg_scores.values()) if hard_neg_scores else None
    hard_neg_fp = int(sum(1 for s in hard_neg_scores.values() if s >= threshold))
    ambient_raw_max = max((all_neg_scores[n] for n in ambient_names if n in all_neg_scores), default=None)
    ambient_neg_fp = int(sum(1 for n in ambient_names if n in all_neg_scores and all_neg_scores[n] >= threshold))
    # per-class recall (held-out) and all-pos per-class hits
    holdout_by_class: Dict[str, Any] = {}
    for c in POS_CLASSES:
        hs = pos_hold_by_class.get(c, [])
        ah = [all_pos_scores[n] for n in all_pos_scores if pos_class.get(n) == c]
        holdout_by_class[c] = {
            "hits": int(sum(1 for s in hs if s >= threshold)),
            "total": int(len(hs)),
            "recall": (round(sum(1 for s in hs if s >= threshold) / float(len(hs)), 6) if hs else None),
            "scores": {n: round(float(all_pos_scores[n]), 6) for n in heldout_pos_names if pos_class.get(n) == c},
            "all_hits": int(sum(1 for s in ah if s >= threshold)),
            "all_total": int(len(ah)),
        }
    far_recall = holdout_by_class[FAR_CLASS]["recall"]
    far_hits = holdout_by_class[FAR_CLASS]["hits"]
    far_total = holdout_by_class[FAR_CLASS]["total"]
    eval_seconds = time.monotonic() - t_eval
    _dbg(
        debug,
        f"threshold={threshold:.2f} mode={threshold_mode} ideal={threshold_diag['ideal_threshold']:.2f} "
        f"heldout overall={pos_hits}/{pos_total} far={far_hits}/{far_total} "
        f"heldout_neg_fp={false_positives}/{neg_total} all_neg_fp={all_neg_fp}/{len(all_neg_scores)} "
        f"media_fp={media_neg_fp}/{len(media_scores)} hard_fp={hard_neg_fp}/{len(hard_neg_scores)} "
        f"userneg_max={threshold_diag['score_neg_max']:.4f} aug_max={threshold_diag['score_aug_neg_max']:.4f} "
        f"noise_max={threshold_diag['score_noise_neg_max']:.4f} margin_strong={threshold_diag['margin_above_strong_neg_max']:+.4f}",
    )
    progress(
        91,
        f"Evaluasi held-out: recall {pos_hits}/{pos_total} (overall), far {far_hits}/{far_total}, "
        f"FP heldout {false_positives}/{neg_total}, FP semua neg {all_neg_fp}/{len(all_neg_scores)}, threshold {threshold:.2f}",
    )

    # ── 5b. Gate decision: fan aug + media + hard-negative raw scores ────────
    fan_metrics = compute_fan_metrics(models, scorer, ds["fan_clips"], debug=debug)
    noise_gate, noise_gate_reason = decide_gate(threshold, fan_metrics, media_raw_max, hard_neg_raw_max)
    _log_gate(debug, "noise gate", threshold, fan_metrics, media_raw_max, hard_neg_raw_max, noise_gate, noise_gate_reason)
    fan_raw_max = fan_metrics["fan_raw_max"]
    fan_raw_max_aug = fan_metrics["fan_raw_max_aug"]

    progress(
        95,
        f"Semua klip user: {all_pos_hits}/{len(all_pos_scores)} positif terdeteksi "
        f"(far {holdout_by_class[FAR_CLASS]['all_hits']}/{holdout_by_class[FAR_CLASS]['all_total']}), "
        f"FP {all_neg_fp}/{len(all_neg_scores)} neg; noise_gate={noise_gate}",
    )

    # ── 6. Assemble metrics + write model.json / metrics.json / --json-out ───
    trained_at = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
    model_path = (out_dir / MODEL_FILENAME).resolve()
    train_seconds = round(time.monotonic() - t_start, 3)
    gate_policy = _gate_policy_dict()
    result: Dict[str, Any] = {
        "phrase": phrase,
        "trained_at": trained_at,
        "recall": round(float(recall), 6),
        "pos_hits": int(pos_hits),
        "pos_total": int(pos_total),
        "false_positives": int(false_positives),
        "neg_total": int(neg_total),
        "threshold": round(float(threshold), 4),
        "synthetic_pos": 0,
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
            "dataset_version": 2,
            "synthetic": {"pos": 0, "neg": int(len(synth_neg_clips))},
            "synthetic_neg_mode": synth_mode,
            "synthetic_seconds": round(float(synthetic_seconds), 3),
            "synthetic_skipped_reasons": list(synth_reasons),
            "feature_seconds": round(float(feature_seconds), 3),
            "fit_seconds": round(float(fit_seconds), 3),
            "eval_seconds": round(float(eval_seconds), 3),
            "ml_seconds": round(float(feature_seconds + fit_seconds + eval_seconds), 3),
            "eval_method": "window streaming runtime dari klip+1.5dtk trailing silence, chunk 25+ (identik dengan runtime dan --test-wav SCORE)",
            "user_pos_clips": len(pos_all),
            "user_neg_clips": len([n for n in neg_class if n not in hard_names]),
            "hard_neg_clips": len(hard_names),
            "train_pos_clips": len(train_pos_clips),
            "train_neg_clips": len(train_neg_clips),
            "heldout_pos": len(heldout_pos_names),
            "heldout_neg": len(heldout_neg_names),
            "eval_pos_on_train": len(heldout_pos_names) == 0,
            "eval_neg_on_train": len(heldout_neg_names) == 0,
            "pos_classes": {c: len(ds["pos_classes"][c]) for c in POS_CLASSES},
            "neg_classes": {c: len(ds["neg_classes"][c]) for c in NEG_CLASSES},
            "hard_negatives": {"dir": ds["hard_dir"], "count": len(hard_names), "included": True},
            "near_miss": {"count": len(ds["near_miss"]), "verified_positives": sum(1 for _n, v in ds["near_miss"] if v)},
            "holdout_alloc": {"pos": sp["alloc"], "neg": sp["nalloc"]},
            "holdout_by_class": holdout_by_class,
            "far_recall": far_recall,
            "far_hits": int(far_hits),
            "far_total": int(far_total),
            "far_recall_target": float(FAR_RECALL_TARGET),
            "media_neg_fp": int(media_neg_fp),
            "media_neg_total": int(len(media_scores)),
            "media_raw_max": None if media_raw_max is None else round(float(media_raw_max), 6),
            "media_scores": {k: round(float(v), 6) for k, v in media_scores.items()},
            "hard_neg_fp": int(hard_neg_fp),
            "hard_neg_total": int(len(hard_neg_scores)),
            "hard_neg_raw_max": None if hard_neg_raw_max is None else round(float(hard_neg_raw_max), 6),
            "hard_neg_scores": {k: round(float(v), 6) for k, v in hard_neg_scores.items()},
            "ambient_raw_max": None if ambient_raw_max is None else round(float(ambient_raw_max), 6),
            "ambient_neg_fp": int(ambient_neg_fp),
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
            "neg_noise_to_synth_weight": float(NEG_NOISE_TO_SYNTH_WEIGHT),
            "neg_to_pos_weight_ratio": float(NEG_TO_POS_WEIGHT_RATIO),
            "user_neg_variants": list(user_neg_tags),
            "train_pos_sources": {"user": len(train_pos_clips), "synthetic": 0},
            "train_neg_sources": {"user": len(train_neg_clips) - len(hard_names), "hard": len(hard_names), "synthetic": len(synth_neg_clips)},
            "pos_max_windows_per_variant": int(POS_MAX_WINDOWS_PER_VARIANT),
            "far_augmentation": {"variants": [t for t, _a, _g in FAR_VARIANTS], "applied_to": "mid/far (flat sessions: all)"},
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
            "score_noise_neg_max": threshold_diag["score_noise_neg_max"],
            "score_strong_neg_max": threshold_diag["score_strong_neg_max"],
            "aug_neg_total": threshold_diag["aug_neg_total"],
            "noise_neg_total": threshold_diag["noise_neg_total"],
            "aug_neg_scores": {k: round(float(v), 6) for k, v in aug_neg_scores.items()},
            "noise_neg_scores": {k: round(float(v), 6) for k, v in noise_neg_scores.items()},
            "noise_neg_windows": int(n_noise_neg),
            "noise_neg_weight": round(float(noise_neg_weight), 4),
            "noise_neg_gains": list(NOISE_NEG_GAINS),
            "noise_frame_rms_max": float(NOISE_FRAME_RMS_MAX),
            "noise_source_rms": round(float(noise_rms), 6),
            "noise_source_seconds": round(float(noise_source.size) / wc.SAMPLE_RATE, 3),
            "margin_above_neg_max": threshold_diag["margin_above_neg_max"],
            "margin_above_aug_neg_max": threshold_diag["margin_above_aug_neg_max"],
            "margin_above_noise_neg_max": threshold_diag["margin_above_noise_neg_max"],
            "margin_above_strong_neg_max": threshold_diag["margin_above_strong_neg_max"],
            "margin_below_pos_min": threshold_diag["margin_below_pos_min"],
            "margin_target": threshold_diag["margin_target"],
            "neg_margin_target": float(NEG_MARGIN_TARGET),
            "margin_warning": bool(threshold_diag["margin_warning"]),
            "threshold_scan": threshold_scan,
            "gate_policy": gate_policy,
            "noise_gate": bool(noise_gate),
            "fan_raw_max": None if fan_raw_max is None else round(float(fan_raw_max), 6),
            "fan_raw_max_aug": None if fan_raw_max_aug is None else round(float(fan_raw_max_aug), 6),
            "fan_raw_scores": {k: round(float(v), 6) for k, v in fan_metrics["fan_raw_scores"].items()},
            "fan_aug_scores": {k: round(float(v), 6) for k, v in fan_metrics["fan_aug_scores"].items()},
            "fan_aug_gains": list(FAN_AUG_GAINS),
            "fan_aug_stream_seconds": float(FAN_AUG_STREAM_SECONDS),
            "noise_clips": list(fan_metrics["noise_clips"]),
            "noise_gate_margin": float(NOISE_GATE_MARGIN),
            "noise_gate_abs_max": float(NOISE_GATE_ABS_MAX),
            "noise_gate_reason": noise_gate_reason,
            "holdout_pos_scores": {k: round(float(v), 6) for k, v in heldout_pos_scores.items()},
            "holdout_neg_scores": {k: round(float(v), 6) for k, v in heldout_neg_scores.items()},
            "all_pos_hits": int(all_pos_hits),
            "all_pos_total": int(len(all_pos_scores)),
            "all_neg_false_positives": int(all_neg_fp),
            "all_neg_total": int(len(all_neg_scores)),
            "all_pos_scores": {k: round(float(v), 6) for k, v in all_pos_scores.items()},
            "all_neg_scores": {k: round(float(v), 6) for k, v in all_neg_scores.items()},
            "neg_class_map": dict(neg_class),
            "pos_class_map": dict(pos_class),
        }
    )

    base_model["phrase"] = phrase
    base_model["trained_at"] = trained_at
    base_model["threshold"] = round(float(threshold), 4)
    base_model["gate_policy"] = gate_policy
    base_model["noise_gate"] = bool(noise_gate)
    base_model["fan_raw_max"] = None if fan_raw_max is None else round(float(fan_raw_max), 6)
    base_model["fan_raw_max_aug"] = None if fan_raw_max_aug is None else round(float(fan_raw_max_aug), 6)
    base_model["media_raw_max"] = None if media_raw_max is None else round(float(media_raw_max), 6)
    base_model["hard_neg_raw_max"] = None if hard_neg_raw_max is None else round(float(hard_neg_raw_max), 6)
    base_model["metrics"] = metrics

    progress(98, f"Menulis model ke {out_dir}…")
    wc.atomic_write_json(out_dir / MODEL_FILENAME, base_model)
    wc.atomic_write_json(out_dir / METRICS_FILENAME, metrics)
    if args.json_out:
        json_out = Path(args.json_out).expanduser()
        wc.atomic_write_json(json_out, metrics)
        _dbg(debug, f"metrics juga ditulis ke {json_out}")
    progress(
        100,
        f"Selesai — recall {pos_hits}/{pos_total} (far {far_hits}/{far_total}), FP {all_neg_fp}/{len(all_neg_scores)} neg, "
        f"threshold {threshold:.2f}, noise_gate={noise_gate}",
    )
    print("RESULT " + json.dumps(result, ensure_ascii=False, allow_nan=False), flush=True)
    return 0


# ── --eval-only: evaluate an existing model on the dataset (no training) ─────
def run_eval_only(args: argparse.Namespace, progress: Progress, t_start: float) -> int:
    debug = bool(args.debug)
    phrase = " ".join(str(args.phrase).split())
    session_dir = Path(args.session_dir).expanduser()
    out_dir = Path(args.out_dir).expanduser()
    if not session_dir.is_dir():
        raise wc.WakeError(f"session dir tidak ditemukan: {session_dir}")
    feature_dir = wc.resolve_feature_dir(feature_dir=args.feature_dir, model_dir=out_dir)
    model = wc.load_model(out_dir)
    phrase = str(model.get("phrase") or phrase)
    threshold = float(model["threshold"])
    progress(2, "Menyiapkan model fitur openWakeWord…")
    models = wc.FeatureModels(feature_dir, ncpu=max(1, min(8, os.cpu_count() or 1)), debug=debug)
    progress(4, "Membaca sesi latih…")
    ds = load_dataset(
        session_dir,
        getattr(args, "hard_neg_dir", None),
        getattr(args, "noise_wav", []) or [],
        debug=debug,
        near_miss_dir=getattr(args, "near_miss_dir", None),
        hard_neg_limit=getattr(args, "hard_neg_limit", None),
    )
    sp = split_dataset_v2(ds, debug=debug)
    pos_all = sp["pos_all"]
    pos_class = sp["pos_class"]
    neg_class = sp["neg_class"]
    hard_names = set(sp["hard_names"])
    if not pos_all or not sp["neg_all"]:
        raise wc.WakeError("sesi tidak punya positif/negatif untuk dievaluasi")
    progress(40, f"Mengekstrak fitur evaluasi ({len(pos_all)} pos, {len(sp['neg_all'])} neg, {len(ds['fan_clips'])} fan)…")
    scorer = wc.ModelScorer(model)
    pos_wins = _orig_windows(models, pos_all, debug)
    neg_wins = _orig_windows(models, sp["neg_all"], debug)
    pos_scores = {n: _max_score_windows(scorer, w) for n, w in pos_wins.items()}
    neg_scores = {n: _max_score_windows(scorer, w) for n, w in neg_wins.items()}
    eval_pos_names = [n for n, _ in sp["eval_pos"] if n in pos_scores]
    eval_neg_names = [n for n, _ in sp["eval_neg"] if n in neg_scores]
    holdout_by_class: Dict[str, Any] = {}
    for c in POS_CLASSES:
        hs = [pos_scores[n] for n in eval_pos_names if pos_class.get(n) == c]
        ah = [pos_scores[n] for n in pos_scores if pos_class.get(n) == c]
        holdout_by_class[c] = {"hits": int(sum(1 for s in hs if s >= threshold)), "total": int(len(hs)),
                               "recall": (round(sum(1 for s in hs if s >= threshold) / float(len(hs)), 6) if hs else None),
                               "all_hits": int(sum(1 for s in ah if s >= threshold)), "all_total": int(len(ah))}
    far = holdout_by_class[FAR_CLASS]
    pos_hits = int(sum(1 for n in eval_pos_names if pos_scores[n] >= threshold))
    pos_total = len(eval_pos_names)
    recall = pos_hits / float(pos_total) if pos_total else 0.0
    heldout_neg_fp = int(sum(1 for n in eval_neg_names if neg_scores[n] >= threshold))
    media_names = [n for n, c in neg_class.items() if c == "media"]
    media_scores = {n: neg_scores[n] for n in media_names if n in neg_scores}
    hard_scores = {n: neg_scores[n] for n in hard_names if n in neg_scores}
    media_raw_max = max(media_scores.values()) if media_scores else None
    hard_neg_raw_max = max(hard_scores.values()) if hard_scores else None
    fan_metrics = compute_fan_metrics(models, scorer, ds["fan_clips"], debug=debug)
    noise_gate_rec, reason = decide_gate(threshold, fan_metrics, media_raw_max, hard_neg_raw_max)
    all_neg_fp = int(sum(1 for n, s in neg_scores.items() if s >= threshold))
    result: Dict[str, Any] = {
        "phrase": phrase, "trained_at": str(model.get("trained_at", "")), "recall": round(float(recall), 6),
        "pos_hits": pos_hits, "pos_total": pos_total, "false_positives": heldout_neg_fp,
        "neg_total": len(eval_neg_names), "threshold": round(threshold, 4),
        "synthetic_pos": 0, "synthetic_neg": int(model.get("synthetic", {}).get("neg", 0)),
        "train_seconds": round(time.monotonic() - t_start, 3), "model_path": str((out_dir / MODEL_FILENAME).resolve()),
    }
    metrics: Dict[str, Any] = dict(result)
    metrics.update({
        "eval_only": True,
        "holdout_by_class": holdout_by_class,
        "far_recall": far["recall"], "far_hits": far["hits"], "far_total": far["total"],
        "all_pos_hits": int(sum(1 for s in pos_scores.values() if s >= threshold)),
        "all_pos_total": len(pos_scores),
        "all_neg_false_positives": all_neg_fp, "all_neg_total": len(neg_scores),
        "media_neg_fp": int(sum(1 for s in media_scores.values() if s >= threshold)),
        "media_raw_max": None if media_raw_max is None else round(float(media_raw_max), 6),
        "hard_neg_fp": int(sum(1 for s in hard_scores.values() if s >= threshold)),
        "hard_neg_raw_max": None if hard_neg_raw_max is None else round(float(hard_neg_raw_max), 6),
        "fan_raw_max": None if fan_metrics["fan_raw_max"] is None else round(float(fan_metrics["fan_raw_max"]), 6),
        "fan_raw_max_aug": None if fan_metrics["fan_raw_max_aug"] is None else round(float(fan_metrics["fan_raw_max_aug"]), 6),
        "fan_raw_scores": {k: round(float(v), 6) for k, v in fan_metrics["fan_raw_scores"].items()},
        "fan_aug_scores": {k: round(float(v), 6) for k, v in fan_metrics["fan_aug_scores"].items()},
        "gate_policy": model.get("gate_policy"), "noise_gate": bool(model.get("noise_gate", True)),
        "noise_gate_recommended": bool(noise_gate_rec), "noise_gate_reason": reason,
        "holdout_pos_scores": {n: round(float(pos_scores[n]), 6) for n in eval_pos_names},
        "holdout_neg_scores": {n: round(float(neg_scores[n]), 6) for n in eval_neg_names},
        "all_pos_scores": {k: round(float(v), 6) for k, v in pos_scores.items()},
        "all_neg_scores": {k: round(float(v), 6) for k, v in neg_scores.items()},
        "pos_class_map": dict(pos_class), "neg_class_map": dict(neg_class),
        "synthetic": {"pos": 0, "neg": int(model.get("synthetic", {}).get("neg", 0))},
    })
    wc.atomic_write_json(out_dir / METRICS_FILENAME, metrics)
    if args.json_out:
        wc.atomic_write_json(Path(args.json_out).expanduser(), metrics)
    _dbg(debug, f"eval-only: threshold={threshold:.2f} recall={pos_hits}/{pos_total} far={far['hits']}/{far['total']} "
                f"all_neg_fp={all_neg_fp}/{len(neg_scores)} media_max={media_raw_max} hard_max={hard_neg_raw_max} "
                f"fan_max={fan_metrics['fan_raw_max']} fan_aug={fan_metrics['fan_raw_max_aug']} "
                f"noise_gate(model)={model.get('noise_gate', True)} recommended={noise_gate_rec}")
    progress(100, f"Eval-only selesai — threshold {threshold:.2f}, recall {pos_hits}/{pos_total}, far {far['hits']}/{far['total']}, FP {all_neg_fp}/{len(neg_scores)}")
    print("RESULT " + json.dumps(result, ensure_ascii=False, allow_nan=False), flush=True)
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
