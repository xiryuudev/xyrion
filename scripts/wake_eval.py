#!/usr/bin/env python3
"""Replay a v0.10 wake dataset through a trained model + gate policy.

Evaluates positives per distance class (near/mid/far), negative classes
(talk/media/ambient), hard negatives and fan/room captures with the same
streaming windows and detection policy as `wake_custom.py`:

    detection = score >= threshold AND
                (noise_gate == false
                 OR score >= threshold + gate_policy.bypass_margin
                 OR energy gate ok)

where for models with `gate_policy` the energy gate is
`window_rms >= gate_policy.min_window_rms`; old models without a policy keep the
legacy energy gate and no bypass.

Usage:
    wake_eval.py --session-dir SESSION --model-dir MODEL [--feature-dir DIR]
                 [--fan WAV [WAV ...]] [--hard-neg-dir DIR] [--threshold FLOAT]
                 [--json-out PATH] [--debug]

`--fan` clips default to `session/noise/*.wav` (if any) plus `--noise-wav`.
Hard negatives default to `~/.local/share/xyrion/wake-training/hard-negatives`;
pass `--hard-neg-dir ""` or a temp dir in tests (no real user data is touched).

Exit code 0 on success (readable dataset/model), 1 on error.  The table is
printed to stdout; `--json-out` writes the full result JSON.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
import wake_common as wc  # noqa: E402
import wake_train as wt  # noqa: E402


def _policy_for_model(model: Dict[str, Any]) -> Tuple[bool, Optional[float], Optional[float]]:
    """Return (noise_gate, bypass_margin, min_window_rms) for a model."""
    noise_gate = bool(model.get("noise_gate", True))
    policy = model.get("gate_policy")
    if isinstance(policy, dict) and policy.get("mode") == "high_conf_bypass":
        return noise_gate, float(policy.get("bypass_margin", 0.10)), float(policy.get("min_window_rms", 0.012))
    return noise_gate, None, None


def _detect(model: Dict[str, Any], models: wc.FeatureModels, pcm: np.ndarray, threshold: float) -> int:
    """Run the runtime detector policy on one clip (1.5 s trailing silence)."""
    scorer = wc.ModelScorer(model)
    noise_gate, bypass, min_rms = _policy_for_model(model)
    det = wc.WakeDetector(
        models, scorer, threshold=threshold, noise_gate=noise_gate,
        bypass_margin=bypass, min_window_rms=min_rms,
    )
    det.feed(pcm)
    det.feed_silence(wc.TRAILING_SILENCE_SECONDS)
    return int(det.detections)


def _detect_ungated(model: Dict[str, Any], models: wc.FeatureModels, pcm: np.ndarray, threshold: float) -> int:
    """Detections with the energy gate forced OFF (pure model score >= threshold)."""
    scorer = wc.ModelScorer(model)
    det = wc.WakeDetector(models, scorer, threshold=threshold, noise_gate=False)
    det.feed(pcm)
    det.feed_silence(wc.TRAILING_SILENCE_SECONDS)
    return int(det.detections)


def _raw_scores(models: wc.FeatureModels, scorer: wc.ModelScorer, clips: Sequence[Tuple[str, np.ndarray]]) -> Dict[str, float]:
    out: Dict[str, float] = {}
    for name, pcm in clips:
        wins = models.streaming_windows(wt._context_audio(pcm, wc.TRAILING_SILENCE_SECONDS))
        out[name] = wt._max_score_windows(scorer, wins)
    return out


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="wake_eval.py",
        description="Replay a wake training session through a model + gate policy "
        "(positives near/mid/far, negatives talk/media/ambient, hard negatives, fan).",
    )
    p.add_argument("--session-dir", required=True, metavar="DIR")
    p.add_argument("--model-dir", required=True, metavar="DIR")
    p.add_argument("--feature-dir", default=None, metavar="DIR")
    p.add_argument(
        "--fan", action="extend", nargs="+", default=[], metavar="WAV",
        help="fan/room capture WAVs to test (default: session/noise/*.wav + --noise-wav)",
    )
    p.add_argument("--noise-wav", action="append", default=[], metavar="PATH")
    p.add_argument(
        "--hard-neg-dir", default=None, metavar="DIR",
        help="hard-negative bank directory (default ~/.local/share/xyrion/wake-training/hard-negatives)",
    )
    p.add_argument("--threshold", type=float, default=None, help="override the model threshold for replay")
    p.add_argument("--json-out", default=None, metavar="PATH")
    p.add_argument("--debug", action="store_true")
    return p


def main(argv: Optional[Sequence[str]] = None) -> int:
    started = time.monotonic()
    args = build_parser().parse_args(argv)
    try:
        session_dir = Path(args.session_dir).expanduser()
        model_dir = Path(args.model_dir).expanduser()
        if not session_dir.is_dir():
            raise wc.WakeError(f"session dir tidak ditemukan: {session_dir}")
        model = wc.load_model(model_dir)
        feature_dir = wc.resolve_feature_dir(feature_dir=args.feature_dir, model_dir=model_dir)
        models = wc.FeatureModels(feature_dir, ncpu=max(1, min(8, os.cpu_count() or 1)), debug=args.debug)
        scorer = wc.ModelScorer(model)
        threshold = float(args.threshold if args.threshold is not None else model["threshold"])
        noise_gate, bypass, min_rms = _policy_for_model(model)

        ds = wt.load_dataset(session_dir, args.hard_neg_dir, args.noise_wav, debug=args.debug)
        sp = wt.split_dataset_v2(ds, debug=args.debug)
        hold_pos = {n for n, _ in sp["eval_pos"]}
        hold_neg = {n for n, _ in sp["eval_neg"]}
        hard_names = set(sp["hard_names"])

        # fan clips: explicit --fan, else session/noise/*.wav (+ --noise-wav)
        if args.fan:
            fan_clips: List[Tuple[str, np.ndarray]] = []
            for raw in args.fan:
                path = Path(raw).expanduser()
                fan_clips.append((path.name, wc.read_wav_16k_int16(path)))
        else:
            fan_clips = wt.load_noise_wavs(list(args.noise_wav or []), session_dir, debug=args.debug)

        # ── positives ────────────────────────────────────────────────────────
        pos_clips = [(n, p) for n, p, _b in [c for cls in wt.POS_CLASSES for c in ds["pos_classes"][cls]]]
        pos_raw = _raw_scores(models, scorer, pos_clips)
        pos_gated = {n: _detect(model, models, pcm, threshold) for n, pcm in pos_clips}
        pos_ungated = {n: _detect_ungated(model, models, pcm, threshold) for n, pcm in pos_clips}

        pos_report: Dict[str, Any] = {}
        for cls in wt.POS_CLASSES:
            names = [n for n, _p, _b in ds["pos_classes"][cls]]
            if not names:
                continue
            held = [n for n in names if n in hold_pos]
            all_raw = sum(1 for n in names if pos_raw.get(n, 0.0) >= threshold)
            all_gated = sum(1 for n in names if pos_gated.get(n, 0) > 0)
            held_raw = sum(1 for n in held if pos_raw.get(n, 0.0) >= threshold)
            held_gated = sum(1 for n in held if pos_gated.get(n, 0) > 0)
            pos_report[cls] = {
                "clips": len(names),
                "raw_hits": all_raw, "raw_recall": round(all_raw / len(names), 6),
                "policy_hits": all_gated, "policy_recall": round(all_gated / len(names), 6),
                "ungated_hits": sum(1 for n in names if pos_ungated.get(n, 0) > 0),
                "heldout": len(held),
                "heldout_raw_hits": held_raw,
                "heldout_raw_recall": (round(held_raw / len(held), 6) if held else None),
                "heldout_policy_hits": held_gated,
                "heldout_policy_recall": (round(held_gated / len(held), 6) if held else None),
                "min_raw": round(min((pos_raw.get(n, 0.0) for n in names), default=0.0), 6),
                "median_raw": round(float(np.median([pos_raw.get(n, 0.0) for n in names])), 6) if names else 0.0,
                "scores": {n: round(pos_raw.get(n, 0.0), 6) for n in names},
            }

        # ── negatives ────────────────────────────────────────────────────────
        neg_clips = [(n, p) for n, p, _b in [c for cls in wt.NEG_CLASSES for c in ds["neg_classes"][cls]]]
        neg_clips += [(n, p, _b)[:2] for n, p, _b in ds["hard_clips"]]
        neg_raw = _raw_scores(models, scorer, neg_clips)
        neg_gated = {n: _detect(model, models, pcm, threshold) for n, pcm in neg_clips}
        neg_report: Dict[str, Any] = {}
        for cls in list(wt.NEG_CLASSES) + ["hard"]:
            if cls == "hard":
                names = [n for n in neg_raw if n in hard_names]
            else:
                names = [n for n, _p, _b in ds["neg_classes"][cls]]
            if not names:
                continue
            raw_fp = sum(1 for n in names if neg_raw.get(n, 0.0) >= threshold)
            gated_fp = sum(1 for n in names if neg_gated.get(n, 0) > 0)
            ungated_fp = sum(1 for n in names if (neg_raw.get(n, 0.0) >= threshold))
            held = [n for n in names if n in hold_neg]
            neg_report[cls] = {
                "clips": len(names),
                "raw_fp": raw_fp,
                "raw_fp_rate": round(raw_fp / len(names), 6),
                "policy_fp": gated_fp,
                "policy_fp_rate": round(gated_fp / len(names), 6),
                "raw_max": round(max((neg_raw.get(n, 0.0) for n in names), default=0.0), 6),
                "max_margin_below_threshold": round(threshold - max((neg_raw.get(n, 0.0) for n in names), default=0.0), 6),
                "heldout": len(held),
                "heldout_raw_fp": sum(1 for n in held if neg_raw.get(n, 0.0) >= threshold),
                "scores": {n: round(neg_raw.get(n, 0.0), 6) for n in names},
            }

        # ── fan/noise captures ───────────────────────────────────────────────
        fan_report: Dict[str, Any] = {}
        if fan_clips:
            fan_metrics = wt.compute_fan_metrics(models, scorer, fan_clips, debug=args.debug)
            fan_raw_scores = fan_metrics["fan_raw_scores"]
            fan_ungated = {n: _detect_ungated(model, models, pcm, threshold) for n, pcm in fan_clips}
            fan_gated = {n: _detect(model, models, pcm, threshold) for n, pcm in fan_clips}
            media_raw = neg_report.get("media", {}).get("raw_max")
            hard_raw = neg_report.get("hard", {}).get("raw_max")
            rec_gate, rec_reason = wt.decide_gate(threshold, fan_metrics, media_raw, hard_raw)
            fan_report = {
                "clips": [n for n, _p in fan_clips],
                "raw_scores": {k: round(float(v), 6) for k, v in fan_raw_scores.items()},
                "fan_raw_max": None if fan_metrics["fan_raw_max"] is None else round(float(fan_metrics["fan_raw_max"]), 6),
                "fan_raw_max_aug": None if fan_metrics["fan_raw_max_aug"] is None else round(float(fan_metrics["fan_raw_max_aug"]), 6),
                "margin_below_threshold": (None if fan_metrics["fan_raw_max"] is None else round(threshold - float(fan_metrics["fan_raw_max"]), 6)),
                "ungated_detections": int(sum(fan_ungated.values())),
                "gated_detections": int(sum(fan_gated.values())),
                "model_noise_gate": noise_gate,
                "recommended_noise_gate": rec_gate,
                "recommended_reason": rec_reason,
            }
        else:
            fan_report = {"clips": [], "note": "no fan/noise clips (pass --fan or add session/noise/*.wav)"}

        far = pos_report.get("far", {})
        # ── summary / target checks ──────────────────────────────────────────
        target = {
            "far_heldout_recall_target": 0.75,
            "far_heldout_recall_field_target": 0.85,
            "negative_raw_max_target": "<= threshold - 0.10 (ideal <= threshold - 0.20)",
            "fan_detections_target": "0 with and without gate",
        }
        checks: Dict[str, Any] = {}
        if far:
            frh = far.get("heldout_policy_recall")
            checks["far_heldout_recall_ok"] = (frh is not None and frh >= 0.75)
            checks["far_heldout_field_target"] = (frh is not None and frh >= 0.85)
        for cls in ("talk", "media", "ambient", "hard"):
            if cls in neg_report:
                checks[f"{cls}_raw_fp_zero"] = neg_report[cls]["raw_fp"] == 0
                checks[f"{cls}_margin_ok"] = neg_report[cls]["max_margin_below_threshold"] >= 0.10
                checks[f"{cls}_margin_ideal"] = neg_report[cls]["max_margin_below_threshold"] >= 0.20
        if fan_report.get("clips"):
            checks["fan_raw_below_threshold"] = (fan_report["margin_below_threshold"] or 0.0) > 0.0
            checks["fan_ungated_detections_zero"] = fan_report["ungated_detections"] == 0
            checks["fan_gated_detections_zero"] = fan_report["gated_detections"] == 0
            checks["fan_margin_ideal_0_20"] = (fan_report["margin_below_threshold"] or 0.0) >= 0.20

        result = {
            "session_dir": str(session_dir),
            "model_dir": str(model_dir),
            "threshold": round(threshold, 4),
            "threshold_source": "override" if args.threshold is not None else "model",
            "gate_policy": model.get("gate_policy"),
            "noise_gate": noise_gate,
            "bypass_margin": bypass,
            "min_window_rms": min_rms,
            "far_recall": far.get("heldout_policy_recall"),
            "far_raw_recall": far.get("heldout_raw_recall"),
            "positives": pos_report,
            "negatives": neg_report,
            "fan": fan_report,
            "target": target,
            "checks": checks,
            "elapsed_seconds": round(time.monotonic() - started, 3),
        }
        if args.json_out:
            wc.atomic_write_json(Path(args.json_out).expanduser(), result)

        # ── human-readable table ─────────────────────────────────────────────
        print(f"model: {model_dir} | threshold={threshold:.2f} ({result['threshold_source']}) | "
              f"noise_gate={noise_gate} | gate_policy={model.get('gate_policy')}")
        print(f"{'class':<8} {'clips':>5} {'raw>=t':>7} {'policy':>7} {'heldout':>8} {'held_raw':>8} {'held_policy':>11} {'min':>6} {'med':>6}")
        for cls in wt.POS_CLASSES:
            r = pos_report.get(cls)
            if not r:
                continue
            print(f"{cls:<8} {r['clips']:>5} {r['raw_hits']:>7} {r['policy_hits']:>7} "
                  f"{r['heldout']:>8} {str(r['heldout_raw_hits'])+'/'+str(r['heldout']) if r['heldout'] else '-':>8} "
                  f"{str(r['heldout_policy_hits'])+'/'+str(r['heldout']) if r['heldout'] else '-':>11} "
                  f"{r['min_raw']:>6.2f} {r['median_raw']:>6.2f}")
        print(f"{'neg':<8} {'clips':>5} {'raw_fp':>7} {'policy_fp':>9} {'raw_max':>8} {'margin':>7}")
        for cls in list(wt.NEG_CLASSES) + ["hard"]:
            r = neg_report.get(cls)
            if not r:
                continue
            print(f"{cls:<8} {r['clips']:>5} {r['raw_fp']:>7} {r['policy_fp']:>9} {r['raw_max']:>8.3f} {r['max_margin_below_threshold']:>+7.3f}")
        if fan_report.get("clips"):
            print(f"fan: raw_max={fan_report['fan_raw_max']:.3f} aug_max={fan_report['fan_raw_max_aug']} "
                  f"margin={fan_report['margin_below_threshold']:+.3f} | ungated_det={fan_report['ungated_detections']} "
                  f"gated_det={fan_report['gated_detections']} | model noise_gate={fan_report['model_noise_gate']} "
                  f"recommended={fan_report['recommended_noise_gate']}")
        else:
            print("fan: (no fan/noise clips given)")
        passed = sum(1 for v in checks.values() if v)
        failed = [k for k, v in checks.items() if not v]
        print(f"checks: {passed}/{len(checks)} ok" + (f"; not ok: {', '.join(failed)}" if failed else ""))
        return 0
    except wc.WakeError as exc:
        print(f"ERROR {exc}", file=sys.stderr, flush=True)
        return 1


if __name__ == "__main__":
    sys.exit(main())
