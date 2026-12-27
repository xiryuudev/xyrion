//! Settings → Voice & wake: "Wake word training" panel.
//!
//! The backend trainer thread (`WakeTrainStart` / `WakeTrainCancel` /
//! `DeleteWakeModel`) drives `SharedState::wake_train`; this module only reads
//! the per-frame [`Ctx::snap`] snapshot and renders:
//!
//! 1. the personal-model health card (recall, far recall, false positives,
//!    threshold, energy gate + fan score, negative bank, synthetic negatives,
//!    trained-at, contextual warnings, inline delete confirmation) plus the
//!    "Salah deteksi" / "Tadi aku panggil" bank buttons, which queue a
//!    one-shot `SharedState.wake_save_request` for the wake listener;
//! 2. the full-session start form (phrase input, synthetic-negatives toggle,
//!    6-phase guide);
//! 3. a live progress panel while `wake_train.active`: 6 phase chips
//!    (near/mid/far + talking/media/ambient), big recording heading, backend
//!    message, progress bar, counters and cancel;
//! 4. the result / failure / cancelled cards once a run ends.
//!
//! The v0.10 wizard is driven by `wake_train.{phase, phase_index, phase_total,
//! pos_done, pos_target, pos_far_from, neg_done_ms, neg_target_ms, message}`;
//! targets are never hardcoded (the constants here are only fallbacks for old
//! backends). All visible strings go through `wake_train_*` i18n keys (EN +
//! ID). Phrase input / checkbox / delete-confirmation flags live in
//! [`SettingsUi`] so they survive frame-to-frame and tab switches without
//! being reset while typing.

use std::time::Duration;

use eframe::egui::{
    self, Align, CornerRadius, Frame, Label, Layout, Margin, RichText, Sense, Stroke, TextWrapMode,
    Ui, UiBuilder, Vec2,
};

use crate::i18n::Lang;
use crate::state::{BackendMsg, WakeModelInfo, WakeTrainMetrics, WakeTrainState};

use super::settings::SettingsUi;
use super::{theme, widgets, Ctx};

/// Fallback wake phrase shown when no model / no phrase was provided yet.
const DEFAULT_PHRASE: &str = "Hei Xyrion";
/// Positive clip count used for display before the backend reports a target
/// (v0.10 full wizard: 16 near + 12 mid + 12 far = 40).
const DEFAULT_POS_TARGET: u32 = 40;
/// 1-based index of the first far/standing positive clip (29 = 16 near + 12 mid + 1).
const DEFAULT_POS_FAR_FROM: u32 = 29;
/// Negative recording length per phase (talk / media / ambient) before the
/// backend reports one (4 × 5 s = 20 s).
const DEFAULT_NEG_TARGET_MS: u32 = 20_000;
/// Recording phases in the v0.10 wizard: 3 positive distances + 3 negative kinds.
const DEFAULT_PHASE_TOTAL: u32 = 6;
/// Ordered recording phases of the "full" wizard (3 distances, 3 negatives).
pub const PHASES: [&str; 6] = ["near", "mid", "far", "neg_talk", "neg_media", "ambient"];
/// Minimum metric-tile width; tiles wrap into balanced rows below this.
const TILE_MIN_W: f32 = 132.0;
/// Horizontal gap between metric tiles.
const TILE_GAP: f32 = 8.0;
/// Height of one metric tile.
const TILE_H: f32 = 56.0;
/// Maximum characters shown for a back-end error before ellipsizing (full
/// text stays available as a hover tooltip).
const ERROR_PREVIEW_CHARS: usize = 700;

// ─────────────────────────────── pure helpers ───────────────────────────────

/// Normalize `audio.wake_engine`: `auto` / `kws` / `custom` / `whisper`;
/// anything unknown falls back to `auto` (mirrors the Settings whitelist and
/// the backend engine selection).
pub fn normalize_wake_engine(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "kws" => "kws",
        "custom" => "custom",
        "whisper" => "whisper",
        _ => "auto",
    }
}

/// Whether an engine uses the personal custom model first (`auto` tries it
/// before KWS/Whisper; `custom` requires it).
pub fn is_using_personal_model(engine: &str) -> bool {
    matches!(normalize_wake_engine(engine), "auto" | "custom")
}

/// Default phrase to seed the form with: the stored model phrase when present,
/// otherwise [`DEFAULT_PHRASE`].
pub fn default_phrase(model: Option<&WakeModelInfo>) -> String {
    model
        .map(|m| m.phrase.trim())
        .filter(|p| !p.is_empty())
        .unwrap_or(DEFAULT_PHRASE)
        .to_string()
}

/// Replace the `{phrase}` placeholder in a translated template; an empty
/// phrase falls back to [`DEFAULT_PHRASE`].
pub fn fill_phrase(template: &str, phrase: &str) -> String {
    let p = phrase.trim();
    let p = if p.is_empty() { DEFAULT_PHRASE } else { p };
    template.replace("{phrase}", p)
}

/// Format a 0..1 fraction as a whole percentage (`0.875` → `"88%"`). Values
/// outside 0..1 / non-finite values clamp to 0% / 100%.
pub fn pct(fraction: f32) -> String {
    let f = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    format!("{:.0}%", f * 100.0)
}

/// Recall line: `hits/total (Z%)`. Uses the stored `recall` when available,
/// otherwise derives it from `hits/total`.
pub fn recall_text(pos_hits: u32, pos_total: u32, recall: Option<f32>) -> String {
    let fraction = match recall {
        Some(r) if r.is_finite() => r,
        _ if pos_total > 0 => pos_hits as f32 / pos_total as f32,
        _ => 0.0,
    };
    format!("{pos_hits}/{pos_total} ({})", pct(fraction))
}

/// False-positive line: `F/N` (false triggers on held-out negatives).
pub fn fp_text(false_positives: u32, neg_total: u32) -> String {
    format!("{false_positives}/{neg_total}")
}

/// Threshold with two decimals (`0.42`); missing/zero/NaN renders as `—`.
pub fn threshold_text(threshold: f32) -> String {
    if !threshold.is_finite() || threshold <= 0.0 {
        "—".to_string()
    } else {
        format!("{threshold:.2}")
    }
}

/// Model filename/timestamp line: RFC3339 / SQL-ish timestamps become local
/// `YYYY-MM-DD HH:MM`; unknown strings pass through trimmed; empty → `—`.
pub fn format_trained_at(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return "—".to_string();
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return dt
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string();
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return ndt.format("%Y-%m-%d %H:%M").to_string();
        }
    }
    s.to_string()
}

/// Human-readable training time: `8.4 s` below a minute, `1m 15 s` above.
pub fn duration_text(seconds: f32, sec_unit: &str) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return format!("0.0 {sec_unit}");
    }
    if seconds < 60.0 {
        format!("{seconds:.1} {sec_unit}")
    } else {
        let mins = (seconds / 60.0).floor() as u32;
        let rem = (seconds - mins as f32 * 60.0).round() as u32;
        format!("{mins}m {rem} {sec_unit}")
    }
}

/// Negative phase timer: `done/target` seconds (milliseconds in, seconds out).
pub fn timer_text(done_ms: u32, target_ms: u32, sec_unit: &str) -> String {
    format!(
        "{:.1}/{:.1} {sec_unit}",
        done_ms as f32 / 1000.0,
        target_ms as f32 / 1000.0
    )
}

/// Big recording heading, e.g. `REKAM 3/24`.
pub fn pos_heading(prefix: &str, done: u32, target: u32) -> String {
    format!("{} {done}/{target}", prefix.trim())
}

/// Drop a leading `Fase 1/6 · ` / `Fase 1/6 — ` prefix from a backend message
/// (v0.10 multi-phase wizard); other messages pass through untouched.
fn strip_fase_prefix(m: &str) -> &str {
    let trimmed = m.trim();
    if !trimmed.to_ascii_lowercase().starts_with("fase ") {
        return trimmed;
    }
    if let Some(i) = trimmed.find('·') {
        let rest = trimmed[i + '·'.len_utf8()..].trim();
        if !rest.is_empty() {
            return rest;
        }
    }
    if let Some(i) = trimmed.find('—') {
        let rest = trimmed[i + '—'.len_utf8()..].trim();
        if !rest.is_empty() {
            return rest;
        }
    }
    trimmed
}

/// Remove a redundant leading count/heading from a backend progress message so
/// it doesn't repeat the big recording heading. Works for both the old
/// two-phase messages (`REKAM 3/24 — ucapkan …`, `Rekam negatif 0/25000 dtk —
/// bicara biasa …`) and the v0.10 six-phase ones (`Fase 1/6 · REKAM 1/40 —
/// ucapkan …`, `Fase 4/6 · Rekam negatif talk 0/20000 dtk — BICARA …`).
/// Messages without such a prefix pass through unchanged.
pub fn strip_progress_prefix<'a>(msg: &'a str, heading: &str) -> &'a str {
    let m = strip_fase_prefix(msg);
    if m.is_empty() {
        return m;
    }
    // Count-prefixed instructions (`REKAM 1/40 — …`, `REKAM POSITIF 1/40 — …`,
    // `Rekam negatif talk 0/20000 dtk — …`): keep the guidance after the dash.
    let lower = m.to_ascii_lowercase();
    if (lower.starts_with("rekam ") || lower.starts_with("record ")) && m.contains('—') {
        if let Some((_, rest)) = m.split_once('—') {
            let rest = rest.trim();
            if !rest.is_empty() {
                return rest;
            }
        }
    }
    let heading = heading.trim();
    if !heading.is_empty()
        && m.len() >= heading.len()
        && m.is_char_boundary(heading.len())
        && m[..heading.len()].eq_ignore_ascii_case(heading)
    {
        let rest = m[heading.len()..]
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '—' | '-' | ':' | '·'));
        if !rest.is_empty() {
            return rest;
        }
    }
    m
}

/// i18n key for a backend training stage.
pub fn stage_key(stage: &str) -> &'static str {
    match stage.trim().to_ascii_lowercase().as_str() {
        "preparing" => "wake_train_stage_preparing",
        "recording_pos" => "wake_train_stage_recording_pos",
        "recording_neg" => "wake_train_stage_recording_neg",
        "synthetic" => "wake_train_stage_synthetic",
        "training" => "wake_train_stage_training",
        "evaluating" => "wake_train_stage_evaluating",
        "done" => "wake_train_stage_done",
        "failed" => "wake_train_stage_failed",
        "cancelled" => "wake_train_stage_cancelled",
        "idle" | "" => "wake_train_stage_idle",
        _ => "wake_train_stage_generic",
    }
}

/// Display-name i18n key for a wizard phase (`near`/`mid`/`far`/`neg_talk`/
/// `neg_media`/`ambient`; unknown/empty → generic "Recording").
pub fn phase_name_key(phase: &str) -> &'static str {
    match phase.trim().to_ascii_lowercase().as_str() {
        "near" => "wake_train_phase_near",
        "mid" => "wake_train_phase_mid",
        "far" => "wake_train_phase_far",
        "neg_talk" => "wake_train_phase_talk",
        "neg_media" => "wake_train_phase_media",
        "ambient" => "wake_train_phase_ambient",
        _ => "wake_train_phase_unknown",
    }
}

/// Localized instruction i18n key for a wizard phase. Positive phases contain
/// the `{phrase}` placeholder; negative phases don't.
pub fn phase_hint_key(phase: &str) -> &'static str {
    match phase.trim().to_ascii_lowercase().as_str() {
        "near" => "wake_train_phase_hint_near",
        "mid" => "wake_train_phase_hint_mid",
        "far" => "wake_train_phase_hint_far",
        "neg_talk" => "wake_train_phase_hint_talk",
        "neg_media" => "wake_train_phase_hint_media",
        "ambient" => "wake_train_phase_hint_ambient",
        _ => "wake_train_neg_instruction",
    }
}

/// 1-based index of a phase name within [`PHASES`] (0 when unknown).
pub fn phase_index_from(phase: &str) -> u32 {
    let p = phase.trim().to_ascii_lowercase();
    PHASES
        .iter()
        .position(|x| *x == p)
        .map(|i| i as u32 + 1)
        .unwrap_or(0)
}

/// Whether `phase` is one of the three positive recording distances.
pub fn phase_is_positive(phase: &str) -> bool {
    matches!(
        phase.trim().to_ascii_lowercase().as_str(),
        "near" | "mid" | "far"
    )
}

/// Whether `phase` is one of the three negative recording kinds.
pub fn phase_is_negative(phase: &str) -> bool {
    matches!(
        phase.trim().to_ascii_lowercase().as_str(),
        "neg_talk" | "neg_media" | "ambient"
    )
}

/// Replace `{index}` / `{total}` in a translated phase-counter template
/// (`"Fase {index}/{total}"` → `"Fase 2/6"`).
pub fn fill_phase_counter(template: &str, index: u32, total: u32) -> String {
    template
        .replace("{index}", &index.to_string())
        .replace("{total}", &total.to_string())
}

/// Localized instruction for a recording phase: positive phases fill the
/// phrase into their distance hint, negative phases use their own hint;
/// unknown phases fall back to the legacy generic instruction for the stage.
fn phase_hint_text(ctx: &Ctx, phase: &str, stage: &str, phrase: &str) -> String {
    if phase_is_positive(phase) {
        fill_phrase(ctx.t(phase_hint_key(phase)), phrase)
    } else if phase_is_negative(phase) {
        ctx.t(phase_hint_key(phase)).to_string()
    } else if stage == "recording_pos" {
        fill_phrase(ctx.t("wake_train_pos_instruction"), phrase)
    } else {
        ctx.t("wake_train_neg_instruction").to_string()
    }
}

/// i18n key for the progress heading / stage label. The trainer keeps
/// `stage = "training"` while the Python progress passes 60% and the backend
/// flips `phase` to `evaluating`; show "Evaluating" for that sub-phase.
pub fn progress_stage_key(stage: &str, phase: &str) -> &'static str {
    let st = stage.trim().to_ascii_lowercase();
    let ph = phase.trim().to_ascii_lowercase();
    if st == "training" && ph == "evaluating" {
        "wake_train_stage_evaluating"
    } else {
        stage_key(&st)
    }
}

/// Far-call recall line: `hits/total (Z%)`; falls back to the stored
/// `far_recall` percentage, then to `missing` when the model has no far data.
pub fn far_recall_text(
    far_hits: Option<u32>,
    far_total: Option<u32>,
    far_recall: Option<f32>,
    missing: &str,
) -> String {
    match (far_hits, far_total) {
        (Some(h), Some(t)) if t > 0 => recall_text(h, t, far_recall),
        _ => match far_recall {
            Some(r) if r.is_finite() => pct(r),
            _ => missing.to_string(),
        },
    }
}

/// Normalized far recall ratio (0..1) when known, used for the health warning.
pub fn far_ratio(
    far_hits: Option<u32>,
    far_total: Option<u32>,
    far_recall: Option<f32>,
) -> Option<f32> {
    if let Some(r) = far_recall {
        if r.is_finite() {
            return Some(r.clamp(0.0, 1.0));
        }
    }
    match (far_hits, far_total) {
        (Some(h), Some(t)) if t > 0 => Some(h as f32 / t as f32),
        _ => None,
    }
}

/// Gate tile value: `ON · fan 0.50` / `ON` / `OFF` / `—`.
pub fn gate_text(gate_on: Option<bool>, fan_raw_max_aug: Option<f32>) -> String {
    match gate_on {
        Some(true) => match fan_raw_max_aug {
            Some(f) if f.is_finite() => format!("ON · fan {f:.2}"),
            _ => "ON".to_string(),
        },
        Some(false) => "OFF".to_string(),
        None => "—".to_string(),
    }
}

/// Negative-bank tile value: `3 hard-neg · 1 near-miss`.
pub fn bank_text(hard_neg_count: u32, near_miss_count: u32) -> String {
    format!("{hard_neg_count} hard-neg · {near_miss_count} near-miss")
}

/// Synthetic-negative count for a model: prefer the stored count, else the
/// matching training result when available (older models don't store it).
pub fn model_synthetic_neg(model: &WakeModelInfo, result: Option<&WakeTrainMetrics>) -> u32 {
    if model.synthetic_neg > 0 {
        return model.synthetic_neg;
    }
    model_synthetic_counts(model, result)
        .map(|(_, n)| n)
        .unwrap_or(0)
}

/// Light warning rule: far recall missing or below 85% needs more far data.
pub fn far_needs_attention(ratio: Option<f32>) -> bool {
    ratio.map(|r| r < 0.85).unwrap_or(true)
}

/// Light warning rule: gate ON with a high (augmented) fan/noise raw score.
pub fn gate_fan_needs_attention(gate_on: Option<bool>, fan_raw_max_aug: Option<f32>) -> bool {
    gate_on == Some(true)
        && fan_raw_max_aug
            .map(|f| f.is_finite() && f > 0.30)
            .unwrap_or(false)
}

/// Synthetic sample counts for the current model, when the last training
/// result matches the model currently on disk (so a stale result from a
/// previous run is not attributed to a newly loaded/deleted model).
pub fn model_synthetic_counts(
    model: &WakeModelInfo,
    result: Option<&WakeTrainMetrics>,
) -> Option<(u32, u32)> {
    let r = result?;
    let trained_ok = model.trained_at.trim().is_empty()
        || r.trained_at.trim().is_empty()
        || model.trained_at.trim() == r.trained_at.trim();
    let path_ok = model.model_path.trim().is_empty()
        || r.model_path.trim().is_empty()
        || model.model_path.trim() == r.model_path.trim();
    if trained_ok && path_ok {
        Some((r.synthetic_pos, r.synthetic_neg))
    } else {
        None
    }
}

/// Number of balanced metric-tile columns for `avail` points and `count`
/// tiles. Keeps tiles readable at ~560 px (900 logical window) and ~790 px
/// (1125 logical window) without stretching or clipping.
pub fn tile_cols(avail: f32, count: usize) -> usize {
    if count == 0 {
        return 1;
    }
    let avail = if avail.is_finite() && avail > 0.0 {
        avail
    } else {
        320.0
    };
    let max_cols = (((avail + TILE_GAP) / (TILE_MIN_W + TILE_GAP)).floor() as usize).max(1);
    let max_cols = max_cols.min(count);
    let rows = (count + max_cols - 1) / max_cols;
    (count + rows - 1) / rows
}

/// Head-truncate a long error message (character-safe) for the failure card.
pub fn ellipsize_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn recall_value(recall: Option<f32>, hits: Option<u32>, total: Option<u32>) -> String {
    if recall.is_some() || hits.is_some() || total.is_some() {
        recall_text(hits.unwrap_or(0), total.unwrap_or(0), recall)
    } else {
        "—".to_string()
    }
}

fn fp_value(false_positives: Option<u32>, neg_total: Option<u32>) -> String {
    if false_positives.is_some() || neg_total.is_some() {
        fp_text(false_positives.unwrap_or(0), neg_total.unwrap_or(0))
    } else {
        "—".to_string()
    }
}

/// Metrics shown by the model-health card and the "training complete" card,
/// built either from the stored [`WakeModelInfo`] or a fresh training result.
#[derive(Clone, Debug)]
struct ModelHealth {
    phrase: String,
    recall: String,
    far: String,
    far_ratio: Option<f32>,
    false_positives: String,
    threshold: String,
    trained_at: String,
    gate: String,
    gate_on: Option<bool>,
    fan_raw_max_aug: Option<f32>,
    bank: String,
    synthetic_neg: u32,
    train_seconds: Option<f32>,
}

impl ModelHealth {
    fn from_metrics(r: &WakeTrainMetrics, missing_far: &str) -> Self {
        Self {
            phrase: r.phrase.clone(),
            recall: recall_text(r.pos_hits, r.pos_total, Some(r.recall)),
            far: far_recall_text(r.far_hits, r.far_total, r.far_recall, missing_far),
            far_ratio: far_ratio(r.far_hits, r.far_total, r.far_recall),
            false_positives: fp_text(r.false_positives, r.neg_total),
            threshold: threshold_text(r.threshold),
            trained_at: format_trained_at(&r.trained_at),
            gate: gate_text(r.gate_on, r.fan_raw_max_aug),
            gate_on: r.gate_on,
            fan_raw_max_aug: r.fan_raw_max_aug,
            bank: bank_text(r.hard_neg_count, r.near_miss_count),
            synthetic_neg: r.synthetic_neg,
            train_seconds: Some(r.train_seconds),
        }
    }

    fn from_model(m: &WakeModelInfo, result: Option<&WakeTrainMetrics>, missing_far: &str) -> Self {
        Self {
            phrase: m.phrase.clone(),
            recall: recall_value(m.recall, m.pos_hits, m.pos_total),
            far: far_recall_text(m.far_hits, m.far_total, m.far_recall, missing_far),
            far_ratio: far_ratio(m.far_hits, m.far_total, m.far_recall),
            false_positives: fp_value(m.false_positives, m.neg_total),
            threshold: threshold_text(m.threshold),
            trained_at: format_trained_at(&m.trained_at),
            gate: gate_text(m.gate_on, m.fan_raw_max_aug),
            gate_on: m.gate_on,
            fan_raw_max_aug: m.fan_raw_max_aug,
            bank: bank_text(m.hard_neg_count, m.near_miss_count),
            synthetic_neg: model_synthetic_neg(m, result),
            train_seconds: None,
        }
    }

    /// Tiles in display order: recall, far recall, false positives, threshold,
    /// energy gate, negative bank, synthetic negatives, [training time], trained.
    fn tiles(&self, ctx: &Ctx, include_train_time: bool) -> Vec<(&'static str, String)> {
        let mut tiles: Vec<(&'static str, String)> = vec![
            (ctx.t("wake_train_metric_recall"), self.recall.clone()),
            (ctx.t("wake_train_metric_far"), self.far.clone()),
            (ctx.t("wake_train_metric_fp"), self.false_positives.clone()),
            (ctx.t("wake_train_metric_threshold"), self.threshold.clone()),
            (ctx.t("wake_train_metric_gate"), self.gate.clone()),
            (ctx.t("wake_train_metric_bank"), self.bank.clone()),
            (
                ctx.t("wake_train_metric_synthetic"),
                self.synthetic_neg.to_string(),
            ),
        ];
        if include_train_time {
            if let Some(secs) = self.train_seconds {
                tiles.push((
                    ctx.t("wake_train_metric_train_time"),
                    duration_text(secs, ctx.t("wake_train_seconds")),
                ));
            }
        }
        tiles.push((ctx.t("wake_train_metric_trained"), self.trained_at.clone()));
        tiles
    }
}

/// Contextual, non-alarmist health warnings for the model card.
fn health_warnings(ctx: &Ctx, h: &ModelHealth) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if far_needs_attention(h.far_ratio) {
        match h.far_ratio {
            Some(r) => out.push(format!("{} ({})", ctx.t("wake_train_warn_far"), pct(r))),
            None => out.push(ctx.t("wake_train_warn_far_missing").to_string()),
        }
    }
    if gate_fan_needs_attention(h.gate_on, h.fan_raw_max_aug) {
        let fan = h.fan_raw_max_aug.unwrap_or(0.0);
        out.push(format!(
            "{} (fan {fan:.2})",
            ctx.t("wake_train_warn_gate_fan")
        ));
    }
    out
}

/// One muted explanatory line for the gate state.
fn gate_note(ctx: &Ctx, h: &ModelHealth) -> &'static str {
    match h.gate_on {
        Some(true) => ctx.t("wake_train_gate_on_note"),
        Some(false) => ctx.t("wake_train_gate_off_note"),
        None => ctx.t("wake_train_gate_unknown_note"),
    }
}

// ─────────────────────────────── entry point ───────────────────────────────

/// Render the "Wake word training" card. Called from `settings::voice_section`
/// right after the Audio & wake controls (wake engine / threshold / note).
pub fn section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    let wt = &ctx.snap.wake_train;
    let engine = normalize_wake_engine(&state.draft.audio.wake_engine);
    let uses_model = is_using_personal_model(engine);
    let model = wt.model.as_ref().filter(|m| m.exists);
    let active = wt.active;

    // Seed the phrase input once (from the model phrase or "Hei Xyrion") and
    // follow the model phrase only while the user hasn't typed anything.
    seed_phrase(state, model);

    // Keep the live timer / progress fresh while the trainer runs even if the
    // backend only mutates SharedState without an explicit repaint request.
    if active {
        // Never leave a half-armed delete confirmation around while a run is
        // in flight (its buttons are disabled until the run ends).
        state.wake_train_confirm_delete = false;
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }

    // The Settings scroll area lays its content out a few points wider than
    // its visible viewport (the right edge is clipped by the scrollbar
    // gutter), which is why long hints elsewhere can lose their last letters.
    // Build this nested card inside an explicitly sized child UI so its
    // border, metric tiles and wrapped hints stay fully visible at 900 and
    // 1125 logical widths.
    let section_inner_left = ui.max_rect().left();
    let clip_right = ui.clip_rect().right();
    let safe_w = (clip_right - section_inner_left - 16.0).max(220.0);

    // `allocate_ui_with_layout` gives the card a child UI with an explicit
    // width (≈ 585–810 pt at 900/1125 logical windows); `set_max_width` on the
    // shared section UI is not enough because earlier, over-wide hints already
    // expanded its min rect.
    ui.allocate_ui_with_layout(Vec2::new(safe_w, 0.0), Layout::top_down(Align::Min), |ui| {
        Frame::new()
            .fill(theme.card)
            .stroke(Stroke::new(1.0, theme.border))
            .corner_radius(CornerRadius::same(16))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 7.0;

                    panel_header(ui, ctx);

                    // 1. Current personal model (always visible, also while
                    //    a retrain is running so the old model stays
                    //    inspectable).
                    model_status(ui, ctx, state, model, engine, uses_model, wt);

                    if active {
                        progress_panel(ui, ctx, state, wt);
                        ui.add_space(1.0);
                        hint_text(ui, theme, ctx.t("wake_train_stay_hint"));
                    } else {
                        outcome_cards(ui, ctx, model, uses_model, wt);
                        form_panel(ui, ctx, state, model.is_some());
                    }
                });
            });
    });
}

/// Seed / follow the form phrase without ever clobbering user typing.
fn seed_phrase(state: &mut SettingsUi, model: Option<&WakeModelInfo>) {
    if !state.wake_train_phrase_init {
        if state.wake_train_phrase.trim().is_empty() {
            state.wake_train_phrase = default_phrase(model);
        }
        state.wake_train_synthetic = state.draft.audio.wake_synthetic_neg;
        state.wake_train_phrase_init = true;
        return;
    }
    if !state.wake_train_phrase_user_edited {
        if let Some(m) = model {
            let p = m.phrase.trim();
            if !p.is_empty() && state.wake_train_phrase != p {
                state.wake_train_phrase = p.to_string();
            }
        }
    }
}

// ─────────────────────────────── header ────────────────────────────────────

fn panel_header(ui: &mut Ui, ctx: &Ctx) {
    let theme = ctx.theme;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 7.0;
        // Small "listening / wake" ring badge matching the empty-state rings.
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
        let c = rect.center();
        let p = ui.painter();
        p.circle_filled(c, 12.0, theme::with_alpha(theme.accent, 0.13));
        p.circle_stroke(
            c,
            12.0,
            Stroke::new(1.2, theme::with_alpha(theme.accent, 0.62)),
        );
        p.circle_stroke(
            c,
            7.0,
            Stroke::new(1.0, theme::with_alpha(theme.accent, 0.34)),
        );
        p.circle_filled(c, 3.2, theme.accent);
        ui.add(
            Label::new(
                RichText::new(ctx.t("wake_train_title"))
                    .size(14.5)
                    .strong()
                    .color(theme.text),
            )
            .selectable(false),
        );
    });
    ui.add(
        Label::new(
            RichText::new(ctx.t("wake_train_subtitle"))
                .size(11.5)
                .color(theme.muted),
        )
        .wrap_mode(TextWrapMode::Wrap)
        .selectable(false),
    );
}

// ─────────────────────────────── model status ──────────────────────────────

fn model_status(
    ui: &mut Ui,
    ctx: &Ctx,
    state: &mut SettingsUi,
    model: Option<&WakeModelInfo>,
    engine: &str,
    uses_model: bool,
    wt: &WakeTrainState,
) {
    let theme = ctx.theme;
    ui.add_space(2.0);
    ui.add(
        Label::new(
            RichText::new(ctx.t("wake_train_model_title"))
                .size(10.5)
                .strong()
                .color(theme.muted)
                .extra_letter_spacing(0.5),
        )
        .selectable(false),
    );

    let missing_far = ctx.t("wake_train_far_missing");
    let Some(m) = model else {
        state.wake_train_confirm_delete = false;
        Frame::new()
            .fill(theme.bg)
            .stroke(Stroke::new(1.0, theme.border))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    Label::new(
                        RichText::new(ctx.t("wake_train_no_model"))
                            .size(12.0)
                            .color(theme.muted),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(false),
                );
                if engine == "custom" {
                    ui.add_space(3.0);
                    ui.add(
                        Label::new(
                            RichText::new(ctx.t("wake_train_custom_no_model_hint"))
                                .size(11.0)
                                .color(theme.warn),
                        )
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(false),
                    );
                }
            });
        ui.add_space(6.0);
        // Bank clips are useful even before the first personal model exists.
        action_buttons(ui, ctx, wt);
        return;
    };

    let health = ModelHealth::from_model(m, wt.result.as_ref(), missing_far);

    // Chip + phrase.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        if uses_model {
            widgets::pill(
                ui,
                ctx.t("wake_train_model_chip_active"),
                theme::lighten(theme.success, 0.12),
                theme::mix(theme.success, theme.bg, 0.86),
            );
        } else {
            widgets::pill(
                ui,
                ctx.t("wake_train_model_chip_saved"),
                theme::lighten(theme.warn, 0.12),
                theme::mix(theme.warn, theme.bg, 0.88),
            );
        }
        let phrase = m.phrase.trim();
        if !phrase.is_empty() {
            ui.add(
                Label::new(
                    RichText::new(format!("“{phrase}”"))
                        .size(13.0)
                        .strong()
                        .color(theme.text),
                )
                .wrap_mode(TextWrapMode::Wrap)
                .selectable(false),
            );
        }
    });
    ui.add_space(4.0);

    // Health tiles: recall, far recall, FP, threshold, gate, bank, synthetic
    // negatives, trained-at (wrapped in balanced rows for 900/1125 widths).
    metric_tiles(ui, ctx, &health.tiles(ctx, false));
    ui.add_space(1.0);

    // Engine note / warning.
    if uses_model {
        hint_text(ui, theme, ctx.t("wake_train_model_note"));
    } else {
        widgets::banner(
            ui,
            theme,
            ctx.t("wake_train_engine_not_using"),
            widgets::BannerKind::Warn,
        );
    }

    // Gate explanation + contextual (light) warnings.
    hint_text(ui, theme, gate_note(ctx, &health));
    let warnings = health_warnings(ctx, &health);
    if !warnings.is_empty() {
        ui.add_space(2.0);
        warnings_box(ui, ctx, &warnings);
    }

    // Model file path (diagnostic, single muted line).
    let path = m.model_path.trim();
    if !path.is_empty() {
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(5.0, 2.0);
            ui.add(
                Label::new(
                    RichText::new(ctx.t("wake_train_metric_model_file"))
                        .size(9.5)
                        .color(theme.faint),
                )
                .selectable(false),
            );
            let resp = ui.add(
                Label::new(
                    RichText::new(widgets::shorten_middle(path, 52))
                        .size(10.0)
                        .monospace()
                        .color(theme.muted),
                )
                .selectable(true),
            );
            resp.on_hover_text(path);
        });
    }

    // "Salah deteksi" / "Tadi aku panggil" bank buttons (disabled while a
    // training run is active).
    ui.add_space(2.0);
    action_buttons(ui, ctx, wt);

    // Inline delete confirmation (disabled while a training run is active so
    // the model cannot disappear mid-run).
    ui.add_space(5.0);
    let can_delete = !wt.active;
    if state.wake_train_confirm_delete {
        Frame::new()
            .fill(theme::mix(theme.error, theme.bg, 0.90))
            .stroke(Stroke::new(1.0, theme::mix(theme.error, theme.border, 0.5)))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    Label::new(
                        RichText::new(ctx.t("wake_train_delete_confirm"))
                            .size(12.5)
                            .strong()
                            .color(theme::lighten(theme.error, 0.15)),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(false),
                );
                ui.add_space(2.0);
                ui.add(
                    Label::new(
                        RichText::new(ctx.t("wake_train_delete_note"))
                            .size(10.5)
                            .color(theme.muted),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(false),
                );
                ui.add_space(6.0);
                let mut confirm = false;
                let mut cancel = false;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                    if widgets::danger_button(ui, theme, ctx.t("wake_train_delete_yes"), can_delete)
                        .clicked()
                    {
                        confirm = true;
                    }
                    if widgets::ghost_button(
                        ui,
                        theme,
                        ctx.t("wake_train_delete_cancel"),
                        can_delete,
                    )
                    .clicked()
                    {
                        cancel = true;
                    }
                });
                if confirm {
                    state.wake_train_confirm_delete = false;
                    let _ = ctx.tx.send(BackendMsg::DeleteWakeModel);
                } else if cancel {
                    state.wake_train_confirm_delete = false;
                }
            });
    } else {
        let del = widgets::danger_button(ui, theme, ctx.t("wake_train_delete"), can_delete);
        if del.clicked() {
            state.wake_train_confirm_delete = true;
        }
    }
}

/// "Salah deteksi" + "Tadi aku panggil" buttons: queue a one-shot
/// `WakeSaveRequest` for the wake listener thread, which snapshots the last
/// ~12 s of its ring buffer and shows the final toast. Disabled while a
/// training run is active (the mic/ring is owned by the trainer then).
fn action_buttons(ui: &mut Ui, ctx: &Ctx, wt: &WakeTrainState) {
    let theme = ctx.theme;
    let enabled = !wt.active;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
        let mut requested: Option<&'static str> = None;
        let wrong = widgets::ghost_button(ui, theme, ctx.t("wake_train_btn_wrong"), enabled);
        if wrong
            .on_hover_text(ctx.t("wake_train_btn_wrong_hint"))
            .clicked()
        {
            requested = Some("wrong");
        }
        let miss = widgets::ghost_button(ui, theme, ctx.t("wake_train_btn_miss"), enabled);
        if miss
            .on_hover_text(ctx.t("wake_train_btn_miss_hint"))
            .clicked()
        {
            requested = Some("miss");
        }
        if let Some(kind) = requested {
            let toast_key = if kind == "wrong" {
                "wake_train_toast_wrong"
            } else {
                "wake_train_toast_miss"
            };
            let toast = ctx.t(toast_key).to_string();
            crate::state::with_shared(ctx.shared, |s| {
                s.wake_save_request = Some(crate::state::WakeSaveRequest {
                    kind: kind.to_string(),
                    note: String::new(),
                    at: std::time::Instant::now(),
                    out_path: String::new(),
                });
                // Immediate ack; the wake listener replaces it with the final
                // "saved" toast once the clip is on disk.
                s.toast(toast, false);
            });
            ui.ctx().request_repaint();
        }
    });
    hint_text(ui, theme, ctx.t("wake_train_bank_hint"));
}

/// Soft attention-tinted box with one "⚠ …" line per contextual warning.
fn warnings_box(ui: &mut Ui, ctx: &Ctx, warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }
    let theme = ctx.theme;
    Frame::new()
        .fill(theme::mix(theme.warn, theme.bg, 0.90))
        .stroke(Stroke::new(1.0, theme::mix(theme.warn, theme.border, 0.55)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                for w in warnings {
                    ui.add(
                        Label::new(
                            RichText::new(format!("⚠ {w}"))
                                .size(10.5)
                                .color(theme::lighten(theme.warn, 0.18)),
                        )
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(false),
                    );
                }
            });
        });
}

// ─────────────────────────────── progress ──────────────────────────────────

fn progress_panel(ui: &mut Ui, ctx: &Ctx, state: &SettingsUi, wt: &WakeTrainState) {
    let theme = ctx.theme;
    let stage = wt.stage.trim().to_ascii_lowercase();
    let phase = wt.phase.trim().to_ascii_lowercase();
    let is_pos = stage == "recording_pos";
    let is_neg = stage == "recording_neg";
    let is_rec = is_pos || is_neg;
    let phase_total = if wt.phase_total > 0 {
        wt.phase_total
    } else {
        DEFAULT_PHASE_TOTAL
    };
    // After recording, every phase counts as completed (chips show ✓).
    let all_phases_done = matches!(stage.as_str(), "training" | "evaluating" | "done")
        || matches!(phase.as_str(), "training" | "evaluating" | "done");
    let phase_index = if wt.phase_index > 0 {
        wt.phase_index
    } else if is_rec {
        phase_index_from(&phase)
    } else {
        0
    };
    let stage_label = ctx.t(progress_stage_key(&stage, &phase));
    let phrase = if wt.phrase.trim().is_empty() {
        state.wake_train_phrase.trim()
    } else {
        wt.phrase.trim()
    };
    let pos_done = wt.pos_done;
    let pos_target = if wt.pos_target > 0 {
        wt.pos_target
    } else {
        DEFAULT_POS_TARGET
    };
    let pos_far_from = if wt.pos_far_from > 0 {
        wt.pos_far_from
    } else {
        DEFAULT_POS_FAR_FROM
    };
    let current_pos = (pos_done + 1).min(pos_target);
    // Fallback when an older backend doesn't send `phase` during recording_pos.
    let effective_phase: &str = if phase.is_empty() && is_pos {
        if current_pos >= pos_far_from {
            "far"
        } else {
            "near"
        }
    } else {
        phase.as_str()
    };
    let neg_done_ms = wt.neg_done_ms;
    let neg_target_ms = if wt.neg_target_ms > 0 {
        wt.neg_target_ms
    } else {
        DEFAULT_NEG_TARGET_MS
    };
    let progress = if wt.progress.is_finite() {
        wt.progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let now = ui.input(|i| i.time) as f32;
    let sec_unit = ctx.t("wake_train_seconds");
    let msg = wt.message.trim();

    Frame::new()
        .fill(theme::soften(theme.accent, 0.92))
        .stroke(Stroke::new(1.0, theme.accent_border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;

                // Row 1: live dot + card label + percentage.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if is_rec {
                        recording_dot(ui, theme, now);
                    }
                    ui.add(
                        Label::new(
                            RichText::new(ctx.t("wake_train_progress_title"))
                                .size(10.5)
                                .strong()
                                .color(theme.accent_bright)
                                .extra_letter_spacing(0.5),
                        )
                        .selectable(false),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            Label::new(
                                RichText::new(pct(progress))
                                    .size(12.5)
                                    .strong()
                                    .color(theme.accent_bright),
                            )
                            .selectable(false),
                        );
                    });
                });

                // 6 phase chips with done / active / pending state (hidden for
                // quick retrain, which has no recording phases).
                if wt.phase_total > 0 {
                    phase_chips(ui, ctx, phase_index, phase_total, all_phases_done);
                }

                // Big heading:
                //   positive: REKAM POSITIF 7/40 (live clip = pos_done + 1)
                //   negative: REKAM NEGATIF 5.0/20.0 dtk
                //   training/evaluating/preparing: localized stage label.
                let heading = if is_pos {
                    pos_heading(ctx.t("wake_train_big_pos_prefix"), current_pos, pos_target)
                } else if is_neg {
                    format!(
                        "{} {:.1}/{:.1} {sec_unit}",
                        ctx.t("wake_train_big_neg"),
                        neg_done_ms as f32 / 1000.0,
                        neg_target_ms as f32 / 1000.0
                    )
                } else {
                    stage_label.to_string()
                };
                ui.add(
                    Label::new(
                        RichText::new(&heading)
                            .size(if is_rec { 22.0 } else { 17.0 })
                            .strong()
                            .color(theme.text),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(false),
                );

                if is_rec {
                    // Phase label (`Fase 2/6 · Sedang`) + distance/kind hint.
                    let phase_name = ctx.t(phase_name_key(effective_phase));
                    let phase_line = if phase_index > 0 {
                        format!(
                            "{} · {phase_name}",
                            fill_phase_counter(
                                ctx.t("wake_train_phase_of"),
                                phase_index,
                                phase_total
                            )
                        )
                    } else {
                        phase_name.to_string()
                    };
                    ui.add(
                        Label::new(
                            RichText::new(phase_line)
                                .size(11.5)
                                .strong()
                                .color(theme.accent_bright),
                        )
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(false),
                    );
                    let fallback = phase_hint_text(ctx, effective_phase, &stage, phrase);
                    let body = if msg.is_empty() {
                        String::new()
                    } else {
                        strip_progress_prefix(msg, &heading).to_string()
                    };
                    let has_body = !body.is_empty()
                        && !body.eq_ignore_ascii_case(&heading)
                        && !body.eq_ignore_ascii_case(&fallback);
                    // The backend message is Indonesian; use it as the primary
                    // live instruction in the Indonesian UI, and the localized
                    // phase hint in English (with the backend line as muted
                    // detail so the live message is never lost).
                    let primary = if has_body && ctx.lang == Lang::Id {
                        body.clone()
                    } else {
                        fallback
                    };
                    ui.add(
                        Label::new(RichText::new(primary).size(12.5).color(theme.text))
                            .wrap_mode(TextWrapMode::Wrap)
                            .selectable(false),
                    );
                    if has_body && ctx.lang != Lang::Id {
                        ui.add(
                            Label::new(RichText::new(body).size(10.5).color(theme.muted))
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(false),
                        );
                    }
                } else {
                    // Preparing / training / evaluating: backend message +
                    // spinner + "please wait".
                    if !msg.is_empty() {
                        ui.add(
                            Label::new(RichText::new(msg).size(11.5).color(theme.muted))
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(false),
                        );
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add(egui::Spinner::new().size(14.0).color(theme.accent));
                        ui.add(
                            Label::new(
                                RichText::new(ctx.t("wake_train_please_wait"))
                                    .size(11.0)
                                    .color(theme.muted),
                            )
                            .selectable(false),
                        );
                    });
                }

                // Progress bar.
                ui.add_space(1.0);
                progress_bar(ui, theme, progress);

                // Counters: positive clips + negative timer (when known).
                let show_pos = is_pos || pos_done > 0 || wt.pos_target > 0;
                let show_neg = is_neg || neg_done_ms > 0 || wt.neg_target_ms > 0;
                if show_pos || show_neg {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        if show_pos {
                            counter_chip(
                                ui,
                                theme,
                                ctx.t("wake_train_counter_pos"),
                                &format!("{pos_done}/{pos_target}"),
                            );
                        }
                        if show_neg {
                            counter_chip(
                                ui,
                                theme,
                                ctx.t("wake_train_counter_neg"),
                                &timer_text(neg_done_ms, neg_target_ms, sec_unit),
                            );
                        }
                    });
                }

                // Cancel (no confirmation needed; the backend stops recording).
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    let cancel = widgets::ghost_button(ui, theme, ctx.t("wake_train_cancel"), true);
                    if cancel.clicked() {
                        let _ = ctx.tx.send(BackendMsg::WakeTrainCancel);
                        ui.ctx().request_repaint_after(Duration::from_millis(100));
                    }
                });
            });
        });
}

/// Row of 6 phase chips (`1 Near`, `2 Mid`, …): done chips get a `✓` and
/// success tint, the active phase gets the accent fill, pending phases stay
/// muted. Works for any `phase_total` the backend sends (labels fall back to a
/// generic "Recording" for phases beyond the known six).
fn phase_chips(ui: &mut Ui, ctx: &Ctx, phase_index: u32, phase_total: u32, all_done: bool) {
    let theme = ctx.theme;
    let total = phase_total.max(1);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
        for i in 1..=total {
            let phase = PHASES.get((i - 1) as usize).copied().unwrap_or("");
            let name = ctx.t(phase_name_key(phase));
            let done = all_done || i < phase_index;
            let active = !all_done && i == phase_index;
            let (fill, border, fg, text) = if done {
                (
                    theme::mix(theme.success, theme.bg, 0.88),
                    theme::mix(theme.success, theme.border, 0.55),
                    theme::lighten(theme.success, 0.15),
                    format!("✓ {i} {name}"),
                )
            } else if active {
                (
                    theme::soften(theme.accent, 0.82),
                    theme.accent_border,
                    theme.accent_bright,
                    format!("{i} {name}"),
                )
            } else {
                (theme.bg, theme.border, theme.muted, format!("{i} {name}"))
            };
            Frame::new()
                .fill(fill)
                .stroke(Stroke::new(1.0, border))
                .corner_radius(CornerRadius::same(9))
                .inner_margin(Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.add(
                        Label::new(RichText::new(text).size(10.0).strong().color(fg))
                            .selectable(false),
                    );
                });
        }
    });
}

/// Pulsing red recording dot (alpha follows time).
fn recording_dot(ui: &mut Ui, theme: &theme::Theme, time: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
    let c = rect.center();
    let pulse = 0.55 + 0.45 * (time * 4.2).sin();
    let p = ui.painter();
    p.circle_filled(c, 6.0, theme::with_alpha(theme.error, 0.18 + 0.16 * pulse));
    p.circle_filled(c, 3.4 + 0.6 * pulse, theme.error);
}

/// Rounded progress bar in the app accent colour.
fn progress_bar(ui: &mut Ui, theme: &theme::Theme, fraction: f32) {
    let width = ui.available_width().max(40.0);
    let height = 10.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let radius = CornerRadius::same(5);
    let p = ui.painter();
    p.rect_filled(rect, radius, theme::mix(theme.accent, theme.bg, 0.86));
    p.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, theme::mix(theme.accent, theme.border, 0.62)),
        egui::StrokeKind::Inside,
    );
    let f = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if f > 0.0 {
        let w = (rect.width() * f).clamp(height, rect.width());
        let fill = egui::Rect::from_min_size(rect.min, Vec2::new(w, rect.height()));
        p.rect_filled(fill, radius, theme.accent);
        // Soft bright highlight along the filled part.
        let hi = egui::Rect::from_min_size(rect.min, Vec2::new(w, rect.height() * 0.5));
        p.rect_filled(hi, radius, theme::with_alpha(theme.accent_bright, 0.22));
    }
}

/// Small bordered chip: muted label + strong value.
fn counter_chip(ui: &mut Ui, theme: &theme::Theme, label: &str, value: &str) {
    Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.add(
                    Label::new(RichText::new(label).size(10.0).color(theme.faint))
                        .selectable(false),
                );
                ui.add(
                    Label::new(RichText::new(value).size(11.5).strong().color(theme.text))
                        .selectable(false),
                );
            });
        });
}

// ─────────────────────────────── outcome cards ─────────────────────────────

fn outcome_cards(
    ui: &mut Ui,
    ctx: &Ctx,
    model: Option<&WakeModelInfo>,
    uses_model: bool,
    wt: &WakeTrainState,
) {
    match wt.stage.trim().to_ascii_lowercase().as_str() {
        "failed" => failed_card(ui, ctx, wt),
        "cancelled" => {
            widgets::banner(
                ui,
                ctx.theme,
                ctx.t("wake_train_cancelled"),
                widgets::BannerKind::Info,
            );
        }
        "done" => {
            // Only show the "complete" card when the freshly trained model is
            // still the one on disk (a delete clears `model`).
            if model.is_some() {
                let missing_far = ctx.t("wake_train_far_missing");
                if let Some(r) = wt.result.as_ref() {
                    let h = ModelHealth::from_metrics(r, missing_far);
                    result_card(ui, ctx, &h, uses_model);
                } else if let Some(m) = model {
                    let h = ModelHealth::from_model(m, None, missing_far);
                    result_card(ui, ctx, &h, uses_model);
                }
            }
        }
        _ => {}
    }
}

fn failed_card(ui: &mut Ui, ctx: &Ctx, wt: &WakeTrainState) {
    let theme = ctx.theme;
    let raw = wt
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let m = wt.message.trim();
            if m.is_empty() {
                None
            } else {
                Some(m)
            }
        });
    let (shown, full) = match raw {
        Some(text) => {
            let truncated = text.chars().count() > ERROR_PREVIEW_CHARS;
            (
                ellipsize_chars(text, ERROR_PREVIEW_CHARS),
                if truncated {
                    Some(text.to_string())
                } else {
                    None
                },
            )
        }
        None => (ctx.t("wake_train_failed_unknown").to_string(), None),
    };

    Frame::new()
        .fill(theme::mix(theme.error, theme.bg, 0.90))
        .stroke(Stroke::new(1.0, theme::mix(theme.error, theme.border, 0.5)))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    ui.add(
                        Label::new(
                            RichText::new("⚠")
                                .size(14.0)
                                .color(theme::lighten(theme.error, 0.15)),
                        )
                        .selectable(false),
                    );
                    ui.add(
                        Label::new(
                            RichText::new(ctx.t("wake_train_failed_title"))
                                .size(13.5)
                                .strong()
                                .color(theme::lighten(theme.error, 0.15)),
                        )
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(false),
                    );
                });
                let err = ui.add(
                    Label::new(
                        RichText::new(shown)
                            .size(12.0)
                            .color(theme::lighten(theme.error, 0.25)),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(true),
                );
                if let Some(full) = full {
                    err.on_hover_text(full);
                }
                ui.add(
                    Label::new(
                        RichText::new(ctx.t("wake_train_failed_hint"))
                            .size(10.5)
                            .color(theme.muted),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(false),
                );
            });
        });
}

fn result_card(ui: &mut Ui, ctx: &Ctx, h: &ModelHealth, uses_model: bool) {
    let theme = ctx.theme;
    let tiles = h.tiles(ctx, true);
    let warnings = health_warnings(ctx, h);

    Frame::new()
        .fill(theme::mix(theme.success, theme.bg, 0.92))
        .stroke(Stroke::new(
            1.0,
            theme::mix(theme.success, theme.border, 0.55),
        ))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                    let c = rect.center();
                    let p = ui.painter();
                    p.circle_filled(c, 9.5, theme::mix(theme.success, theme.bg, 0.76));
                    p.text(
                        c,
                        egui::Align2::CENTER_CENTER,
                        "✓",
                        egui::FontId::new(11.5, egui::FontFamily::Proportional),
                        theme::lighten(theme.success, 0.2),
                    );
                    ui.add(
                        Label::new(
                            RichText::new(ctx.t("wake_train_done_title"))
                                .size(13.5)
                                .strong()
                                .color(theme::lighten(theme.success, 0.15)),
                        )
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(false),
                    );
                    if uses_model {
                        widgets::pill(
                            ui,
                            ctx.t("wake_train_model_chip_active"),
                            theme::lighten(theme.success, 0.12),
                            theme::mix(theme.success, theme.bg, 0.82),
                        );
                    }
                    let phrase = h.phrase.trim();
                    if !phrase.is_empty() {
                        ui.add(
                            Label::new(
                                RichText::new(format!("“{phrase}”"))
                                    .size(12.0)
                                    .color(theme.text),
                            )
                            .wrap_mode(TextWrapMode::Wrap)
                            .selectable(false),
                        );
                    }
                });
                metric_tiles(ui, ctx, &tiles);
                if !warnings.is_empty() {
                    warnings_box(ui, ctx, &warnings);
                }
                let note = if uses_model {
                    ctx.t("wake_train_done_note_active")
                } else {
                    ctx.t("wake_train_done_note_engine")
                };
                hint_text(ui, theme, note);
            });
        });
}

// ─────────────────────────────── start form ─────────────────────────────────

fn form_panel(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi, has_model: bool) {
    let theme = ctx.theme;
    ui.add_space(2.0);
    ui.add(
        Label::new(
            RichText::new(ctx.t("wake_train_form_title"))
                .size(10.5)
                .strong()
                .color(theme.muted)
                .extra_letter_spacing(0.5),
        )
        .selectable(false),
    );
    ui.add_space(1.0);

    // Phrase label + hint.
    ui.add(
        Label::new(
            RichText::new(ctx.t("wake_train_phrase_input"))
                .size(12.5)
                .color(theme.text),
        )
        .selectable(false),
    );
    ui.add(
        Label::new(
            RichText::new(ctx.t("wake_train_phrase_hint"))
                .size(10.5)
                .color(theme.faint),
        )
        .wrap_mode(TextWrapMode::Wrap)
        .selectable(false),
    );
    ui.add_space(2.0);
    let field_w = (ui.available_width() - 2.0).clamp(220.0, 460.0);
    let phrase_resp = widgets::text_input(
        ui,
        theme,
        &mut state.wake_train_phrase,
        ctx.t("wake_train_phrase_placeholder"),
        field_w,
    );
    if phrase_resp.changed() {
        state.wake_train_phrase_error = false;
        state.wake_train_phrase_user_edited = true;
    }
    if state.wake_train_phrase_error {
        ui.add_space(1.0);
        ui.add(
            Label::new(
                RichText::new(format!("⚠ {}", ctx.t("wake_train_phrase_required")))
                    .size(11.0)
                    .color(theme.error),
            )
            .wrap_mode(TextWrapMode::Wrap)
            .selectable(false),
        );
    }
    ui.add_space(5.0);

    // Synthetic negatives (other voices): the only synthetic data v0.10
    // generates. Toggling it also updates the saved trainer default
    // (`audio.wake_synthetic_neg`, true out of the box).
    let synth_resp = ui.checkbox(
        &mut state.wake_train_synthetic,
        RichText::new(ctx.t("wake_train_synthetic"))
            .size(12.5)
            .color(theme.text),
    );
    if synth_resp.changed() {
        state.draft.audio.wake_synthetic_neg = state.wake_train_synthetic;
    }
    ui.add(
        Label::new(
            RichText::new(ctx.t("wake_train_synthetic_hint"))
                .size(10.5)
                .color(theme.faint),
        )
        .wrap_mode(TextWrapMode::Wrap)
        .selectable(false),
    );
    ui.add_space(6.0);

    // Primary action: Start training / Retrain.
    let button_label = if has_model {
        ctx.t("wake_train_retrain")
    } else {
        ctx.t("wake_train_start")
    };
    ui.horizontal_wrapped(|ui| {
        let start = widgets::accent_button(ui, theme, button_label, true);
        if start.clicked() {
            let phrase = state.wake_train_phrase.trim().to_string();
            if phrase.is_empty() {
                state.wake_train_phrase_error = true;
            } else {
                state.wake_train_phrase_error = false;
                state.wake_train_phrase = phrase.clone();
                let synthetic = state.wake_train_synthetic;
                let _ = ctx
                    .tx
                    .send(BackendMsg::WakeTrainStart { phrase, synthetic });
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
        }
        if has_model {
            let quick = widgets::ghost_button(ui, theme, ctx.t("wake_train_quick_retrain"), true);
            if quick
                .on_hover_text(ctx.t("wake_train_quick_hint"))
                .clicked()
            {
                let _ = ctx.tx.send(BackendMsg::WakeTrainQuick);
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
        }
    });
    if has_model {
        ui.add(
            Label::new(
                RichText::new(ctx.t("wake_train_quick_hint"))
                    .size(10.5)
                    .color(theme.faint),
            )
            .wrap_mode(TextWrapMode::Wrap)
            .selectable(false),
        );
    }
    ui.add_space(4.0);

    // Short numbered guide (inside a lightly inset block).
    let phrase = if state.wake_train_phrase.trim().is_empty() {
        DEFAULT_PHRASE
    } else {
        state.wake_train_phrase.trim()
    };
    let steps = [
        fill_phrase(ctx.t("wake_train_step_near"), phrase),
        fill_phrase(ctx.t("wake_train_step_mid"), phrase),
        fill_phrase(ctx.t("wake_train_step_far"), phrase),
        ctx.t("wake_train_step_talk").to_string(),
        ctx.t("wake_train_step_media").to_string(),
        ctx.t("wake_train_step_ambient").to_string(),
    ];
    Frame::new()
        .fill(theme.bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.add(
                    Label::new(
                        RichText::new(ctx.t("wake_train_steps_title"))
                            .size(10.5)
                            .strong()
                            .color(theme.muted),
                    )
                    .selectable(false),
                );
                for (i, step) in steps.iter().enumerate() {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(16.0, 16.0), Sense::hover());
                        let c = rect.center();
                        let p = ui.painter();
                        p.circle_filled(c, 8.0, theme::soften(theme.accent, 0.86));
                        p.text(
                            c,
                            egui::Align2::CENTER_CENTER,
                            (i + 1).to_string(),
                            egui::FontId::new(9.0, egui::FontFamily::Proportional),
                            theme.accent_bright,
                        );
                        ui.add(
                            Label::new(RichText::new(step).size(11.0).color(theme.muted))
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(false),
                        );
                    });
                }
                ui.add_space(3.0);
                ui.add(
                    Label::new(
                        RichText::new(ctx.t("wake_train_steps_after"))
                            .size(10.0)
                            .strong()
                            .color(theme.muted),
                    )
                    .selectable(false),
                );
                for step in [
                    ctx.t("wake_train_step_train"),
                    ctx.t("wake_train_step_eval"),
                ] {
                    ui.add(
                        Label::new(
                            RichText::new(format!("→ {step}"))
                                .size(10.5)
                                .color(theme.muted),
                        )
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(false),
                    );
                }
            });
        });
    ui.add_space(3.0);
    hint_text(ui, theme, ctx.t("wake_train_stay_hint"));
}

// ─────────────────────────────── layout pieces ──────────────────────────────

/// Rows of bordered metric tiles balanced for the available width.
fn metric_tiles(ui: &mut Ui, ctx: &Ctx, tiles: &[(&str, String)]) {
    if tiles.is_empty() {
        return;
    }
    let theme = ctx.theme;
    let avail = ui.available_width().max(120.0);
    let cols = tile_cols(avail, tiles.len());
    let tile_w = ((avail - TILE_GAP * (cols as f32 - 1.0)) / cols as f32 - 0.5).max(80.0);
    for row in tiles.chunks(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = TILE_GAP;
            for (label, value) in row {
                metric_tile(ui, theme, tile_w, label, value);
            }
        });
    }
}

/// One metric tile: tiny muted label + strong value, painted like a
/// soft inset card (same visual language as the Jobs cards).
fn metric_tile(ui: &mut Ui, theme: &theme::Theme, width: f32, label: &str, value: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, TILE_H), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        CornerRadius::same(12),
        theme.bg,
        Stroke::new(1.0, theme.border),
        egui::StrokeKind::Inside,
    );
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(rect.shrink2(Vec2::new(8.0, 6.0)))
            .layout(Layout::top_down(Align::Min)),
    );
    child.set_width((width - 16.0).max(20.0));
    child.spacing_mut().item_spacing.y = 1.0;
    child.add(
        Label::new(RichText::new(label).size(9.5).color(theme.faint))
            .wrap_mode(TextWrapMode::Wrap)
            .selectable(false),
    );
    child.add(
        Label::new(RichText::new(value).size(12.0).strong().color(theme.text))
            .wrap_mode(TextWrapMode::Wrap)
            .selectable(false),
    );
}

/// Small muted hint line, wrapped so it never clips at narrow widths.
fn hint_text(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.add(
        Label::new(RichText::new(text).size(10.5).color(theme.faint))
            .wrap_mode(TextWrapMode::Wrap)
            .selectable(false),
    );
}

// ─────────────────────────────── tests ──────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{t, Lang};

    /// Every i18n key owned by this panel (EN + ID must both define it).
    const WAKE_TRAIN_KEYS: &[&str] = &[
        "wake_train_bank_hint",
        "wake_train_big_neg",
        "wake_train_big_pos_prefix",
        "wake_train_btn_miss",
        "wake_train_btn_miss_hint",
        "wake_train_btn_wrong",
        "wake_train_btn_wrong_hint",
        "wake_train_cancel",
        "wake_train_cancelled",
        "wake_train_counter_neg",
        "wake_train_counter_pos",
        "wake_train_custom_no_model_hint",
        "wake_train_delete",
        "wake_train_delete_cancel",
        "wake_train_delete_confirm",
        "wake_train_delete_note",
        "wake_train_delete_yes",
        "wake_train_done_note_active",
        "wake_train_done_note_engine",
        "wake_train_done_title",
        "wake_train_engine_not_using",
        "wake_train_failed_hint",
        "wake_train_failed_title",
        "wake_train_failed_unknown",
        "wake_train_far_missing",
        "wake_train_form_title",
        "wake_train_gate_off_note",
        "wake_train_gate_on_note",
        "wake_train_gate_unknown_note",
        "wake_train_metric_bank",
        "wake_train_metric_far",
        "wake_train_metric_fp",
        "wake_train_metric_gate",
        "wake_train_metric_model_file",
        "wake_train_metric_recall",
        "wake_train_metric_synthetic",
        "wake_train_metric_threshold",
        "wake_train_metric_train_time",
        "wake_train_metric_trained",
        "wake_train_model_chip_active",
        "wake_train_model_chip_saved",
        "wake_train_model_note",
        "wake_train_model_title",
        "wake_train_neg_instruction",
        "wake_train_no_model",
        "wake_train_phase_ambient",
        "wake_train_phase_far",
        "wake_train_phase_hint_ambient",
        "wake_train_phase_hint_far",
        "wake_train_phase_hint_media",
        "wake_train_phase_hint_mid",
        "wake_train_phase_hint_near",
        "wake_train_phase_hint_talk",
        "wake_train_phase_media",
        "wake_train_phase_mid",
        "wake_train_phase_near",
        "wake_train_phase_of",
        "wake_train_phase_talk",
        "wake_train_phase_unknown",
        "wake_train_phrase_hint",
        "wake_train_phrase_input",
        "wake_train_phrase_placeholder",
        "wake_train_phrase_required",
        "wake_train_please_wait",
        "wake_train_pos_instruction",
        "wake_train_pos_instruction_far",
        "wake_train_progress_title",
        "wake_train_quick_hint",
        "wake_train_quick_retrain",
        "wake_train_retrain",
        "wake_train_seconds",
        "wake_train_stage_cancelled",
        "wake_train_stage_done",
        "wake_train_stage_evaluating",
        "wake_train_stage_failed",
        "wake_train_stage_generic",
        "wake_train_stage_idle",
        "wake_train_stage_preparing",
        "wake_train_stage_recording_neg",
        "wake_train_stage_recording_pos",
        "wake_train_stage_synthetic",
        "wake_train_stage_training",
        "wake_train_start",
        "wake_train_stay_hint",
        "wake_train_step_ambient",
        "wake_train_step_eval",
        "wake_train_step_far",
        "wake_train_step_media",
        "wake_train_step_mid",
        "wake_train_step_near",
        "wake_train_step_neg",
        "wake_train_step_pos",
        "wake_train_step_talk",
        "wake_train_step_train",
        "wake_train_steps_after",
        "wake_train_steps_title",
        "wake_train_subtitle",
        "wake_train_synthetic",
        "wake_train_synthetic_hint",
        "wake_train_title",
        "wake_train_toast_miss",
        "wake_train_toast_wrong",
        "wake_train_warn_far",
        "wake_train_warn_far_missing",
        "wake_train_warn_gate_fan",
    ];

    fn assert_both_langs(key: &str) {
        let en = t(Lang::En, key);
        let id = t(Lang::Id, key);
        assert!(!en.trim().is_empty(), "missing EN translation for {key}");
        assert!(!id.trim().is_empty(), "missing ID translation for {key}");
    }

    #[test]
    fn wake_train_keys_exist_in_en_and_id() {
        for key in WAKE_TRAIN_KEYS {
            assert_both_langs(key);
        }
    }

    #[test]
    fn every_wake_train_key_used_in_this_file_is_translated() {
        // Build the needle at runtime so this test's own source text doesn't
        // look like a translation lookup call.
        let needle = concat!("ctx", ".t(", "\"");
        let src = include_str!("wake_train.rs");
        let mut seen: Vec<String> = Vec::new();
        for (idx, _) in src.match_indices(needle) {
            let rest = &src[idx + needle.len()..];
            let key = rest.split('"').next().unwrap_or("");
            assert!(
                key.starts_with("wake_train_"),
                "unexpected i18n key in wake_train.rs: {key:?}"
            );
            assert!(
                WAKE_TRAIN_KEYS.contains(&key),
                "key {key} missing from WAKE_TRAIN_KEYS"
            );
            seen.push(key.to_string());
        }
        assert!(seen.len() >= 30, "scanned too few keys: {}", seen.len());
        seen.sort();
        seen.dedup();
        for key in &seen {
            assert_both_langs(key);
        }
    }

    #[test]
    fn i18n_table_has_no_orphan_wake_train_keys() {
        let dict = include_str!("../i18n.rs");
        let mut found = 0;
        for line in dict.lines() {
            let trimmed = line.trim_start();
            let Some(rest) = trimmed.strip_prefix("\"wake_train_") else {
                continue;
            };
            let key = format!("wake_train_{}", rest.split('"').next().unwrap_or(""));
            assert!(
                WAKE_TRAIN_KEYS.contains(&key.as_str()),
                "i18n key {key} not listed in WAKE_TRAIN_KEYS"
            );
            found += 1;
        }
        assert_eq!(
            found,
            WAKE_TRAIN_KEYS.len(),
            "key list / i18n table mismatch"
        );
    }

    #[test]
    fn normalize_engine_accepts_custom_and_falls_back_to_auto() {
        assert_eq!(normalize_wake_engine("custom"), "custom");
        assert_eq!(normalize_wake_engine("  Custom "), "custom");
        assert_eq!(normalize_wake_engine("CUSTOM"), "custom");
        assert_eq!(normalize_wake_engine("auto"), "auto");
        assert_eq!(normalize_wake_engine("KWS"), "kws");
        assert_eq!(normalize_wake_engine(" whisper "), "whisper");
        assert_eq!(normalize_wake_engine(""), "auto");
        assert_eq!(normalize_wake_engine("bogus"), "auto");
        assert_eq!(normalize_wake_engine("custom-model"), "auto");
    }

    #[test]
    fn personal_model_engine_detection() {
        assert!(is_using_personal_model("auto"));
        assert!(is_using_personal_model(" Custom "));
        assert!(!is_using_personal_model("kws"));
        assert!(!is_using_personal_model("whisper"));
        // Unknown / empty engines normalize to `auto`, which does try the
        // personal model before KWS/Whisper.
        assert!(is_using_personal_model("bogus"));
        assert!(is_using_personal_model(""));
    }

    #[test]
    fn default_phrase_prefers_model_phrase() {
        assert_eq!(default_phrase(None), "Hei Xyrion");
        let mut m = WakeModelInfo {
            exists: true,
            phrase: "  Halo Xyrion  ".into(),
            ..Default::default()
        };
        assert_eq!(default_phrase(Some(&m)), "Halo Xyrion");
        m.phrase = "   ".into();
        assert_eq!(default_phrase(Some(&m)), "Hei Xyrion");
    }

    #[test]
    fn phrase_placeholder_is_filled_safely() {
        assert_eq!(
            fill_phrase("Say \"{phrase}\" clearly", "Halo Xyrion"),
            "Say \"Halo Xyrion\" clearly"
        );
        assert_eq!(
            fill_phrase("Say \"{phrase}\" clearly", "   "),
            "Say \"Hei Xyrion\" clearly"
        );
        assert_eq!(fill_phrase("no placeholder", "X"), "no placeholder");
        assert_eq!(
            fill_phrase(t(Lang::Id, phase_hint_key("far")), "Hei Xyrion"),
            "Dari jauh/berdiri (2,5–3,5 m, volume biasa). Ucapkan \"Hei Xyrion\" dengan jelas."
        );
        assert_eq!(
            fill_phase_counter(t(Lang::En, "wake_train_phase_of"), 2, 6),
            "Phase 2/6"
        );
        assert_eq!(
            fill_phase_counter(t(Lang::Id, "wake_train_phase_of"), 5, 6),
            "Fase 5/6"
        );
    }

    #[test]
    fn percent_and_metric_formatting() {
        assert_eq!(pct(0.0), "0%");
        assert_eq!(pct(0.875), "88%");
        assert_eq!(pct(1.0), "100%");
        assert_eq!(pct(1.5), "100%");
        assert_eq!(pct(-1.0), "0%");
        assert_eq!(pct(f32::NAN), "0%");

        assert_eq!(recall_text(21, 24, Some(0.875)), "21/24 (88%)");
        assert_eq!(recall_text(21, 24, None), "21/24 (88%)");
        assert_eq!(recall_text(24, 24, Some(1.0)), "24/24 (100%)");
        assert_eq!(recall_text(0, 0, None), "0/0 (0%)");
        assert_eq!(recall_text(1, 4, Some(0.25)), "1/4 (25%)");
        // Out-of-range / non-finite recall clamps instead of printing huge %.
        assert_eq!(recall_text(5, 5, Some(2.0)), "5/5 (100%)");
        assert_eq!(recall_text(5, 5, Some(f32::NAN)), "5/5 (100%)");

        assert_eq!(fp_text(0, 25), "0/25");
        assert_eq!(fp_text(2, 24), "2/24");

        assert_eq!(threshold_text(0.42), "0.42");
        assert_eq!(threshold_text(0.2), "0.20");
        assert_eq!(threshold_text(0.0), "—");
        assert_eq!(threshold_text(f32::NAN), "—");

        assert_eq!(duration_text(8.42, "s"), "8.4 s");
        assert_eq!(duration_text(75.0, "dtk"), "1m 15 dtk");
        assert_eq!(duration_text(0.0, "s"), "0.0 s");
        assert_eq!(duration_text(f32::NAN, "s"), "0.0 s");

        assert_eq!(timer_text(12_300, 25_000, "dtk"), "12.3/25.0 dtk");
        assert_eq!(timer_text(0, 25_000, "s"), "0.0/25.0 s");
        assert_eq!(timer_text(5_000, 20_000, "dtk"), "5.0/20.0 dtk");

        assert_eq!(pos_heading("REKAM", 3, 24), "REKAM 3/24");
        assert_eq!(pos_heading(" RECORD ", 24, 24), "RECORD 24/24");
        assert_eq!(pos_heading("REKAM POSITIF", 7, 40), "REKAM POSITIF 7/40");

        // Old two-phase backend messages: drop the count prefix, keep guidance.
        assert_eq!(
            strip_progress_prefix("REKAM 3/24 — ucapkan \"Hei Xyrion\" sekarang", "REKAM 3/24"),
            "ucapkan \"Hei Xyrion\" sekarang"
        );
        assert_eq!(
            strip_progress_prefix(
                "Rekam negatif 0/25000 dtk — bicara biasa / suara ruangan…",
                "REKAM NEGATIF"
            ),
            "bicara biasa / suara ruangan…"
        );
        // No matching prefix: the message passes through untouched.
        assert_eq!(
            strip_progress_prefix("Bersiap… siapkan mengucapkan \"Hei Xyrion\"", "REKAM 1/24"),
            "Bersiap… siapkan mengucapkan \"Hei Xyrion\""
        );
        assert_eq!(strip_progress_prefix("", "REKAM 1/24"), "");
        // Prefix equal to the whole message falls back to the raw message
        // (caller then substitutes the localized instruction).
        assert_eq!(
            strip_progress_prefix("REKAM 1/24", "REKAM 1/24"),
            "REKAM 1/24"
        );
    }

    #[test]
    fn strip_prefix_handles_v010_phase_messages() {
        // Positive phase start: `Fase 1/6 — 16 klip: ucapkan … Bersiap…`
        assert_eq!(
            strip_progress_prefix(
                "Fase 1/6 — 16 klip: ucapkan \"Hei Xyrion\" dekat laptop (duduk normal, ~0,3–0,6 m). Bersiap…",
                "REKAM POSITIF 1/40"
            ),
            "16 klip: ucapkan \"Hei Xyrion\" dekat laptop (duduk normal, ~0,3–0,6 m). Bersiap…"
        );
        // Positive clip: `Fase 1/6 · REKAM 1/40 — ucapkan …`
        assert_eq!(
            strip_progress_prefix(
                "Fase 1/6 · REKAM 1/40 — ucapkan \"Hei Xyrion\" dekat laptop (duduk normal, ~0,3–0,6 m)",
                "REKAM POSITIF 1/40"
            ),
            "ucapkan \"Hei Xyrion\" dekat laptop (duduk normal, ~0,3–0,6 m)"
        );
        // Mid phase uses the same shape with its own hint.
        assert_eq!(
            strip_progress_prefix(
                "Fase 2/6 · REKAM 17/40 — ucapkan \"Hei Xyrion\" jarak sedang (~1,2–1,8 m dari laptop)",
                "REKAM POSITIF 17/40"
            ),
            "ucapkan \"Hei Xyrion\" jarak sedang (~1,2–1,8 m dari laptop)"
        );
        // Negative phases: `Fase 4/6 · Rekam negatif talk 0/20000 dtk — …`
        assert_eq!(
            strip_progress_prefix(
                "Fase 4/6 · Rekam negatif talk 0/20000 dtk — BICARA biasa dengan suaramu (hitung 1–10 / baca kalimat / telepon) — TANPA frasa wake",
                "REKAM NEGATIF 0.0/20.0 dtk"
            ),
            "BICARA biasa dengan suaramu (hitung 1–10 / baca kalimat / telepon) — TANPA frasa wake"
        );
        assert_eq!(
            strip_progress_prefix(
                "Fase 5/6 · Rekam negatif media 5000/20000 dtk — PUTAR YouTube/lofi/video yang biasa kamu tonton (volume normal), rekam lewat mic — jangan bicara",
                "REKAM NEGATIF 5.0/20.0 dtk"
            ),
            "PUTAR YouTube/lofi/video yang biasa kamu tonton (volume normal), rekam lewat mic — jangan bicara"
        );
        assert_eq!(
            strip_progress_prefix(
                "Fase 6/6 · Rekam negatif ambient 20000/20000 dtk — DIAM — biarkan suara ruangan/kipas terdengar seperti biasa (jangan ucapkan apa pun)",
                "REKAM NEGATIF 20.0/20.0 dtk"
            ),
            "DIAM — biarkan suara ruangan/kipas terdengar seperti biasa (jangan ucapkan apa pun)"
        );
        // Non-phase messages pass through untouched.
        assert_eq!(
            strip_progress_prefix(
                "Membuat sampel sintetis negatif & melatih model…",
                "Melatih model"
            ),
            "Membuat sampel sintetis negatif & melatih model…"
        );
    }

    #[test]
    fn trained_at_is_human_readable() {
        assert_eq!(format_trained_at(""), "—");
        assert_eq!(format_trained_at("   "), "—");
        // RFC3339 → local "YYYY-MM-DD HH:MM" (length/shape only: timezone varies).
        let formatted = format_trained_at("2026-12-20T02:57:09Z");
        assert_eq!(formatted.len(), 16, "unexpected format: {formatted}");
        assert!(formatted.contains('-') && formatted.contains(':'));
        assert!(!formatted.contains('T'));
        // SQL-ish timestamp without zone is shown minus seconds.
        assert_eq!(format_trained_at("2026-12-20 09:10:11"), "2026-12-20 09:10");
        // Unknown strings pass through so raw backend values stay visible.
        assert_eq!(format_trained_at("kemarin"), "kemarin");
    }

    #[test]
    fn stage_keys_cover_all_backend_stages() {
        for stage in [
            "idle",
            "preparing",
            "recording_pos",
            "recording_neg",
            "synthetic",
            "training",
            "evaluating",
            "done",
            "failed",
            "cancelled",
        ] {
            let key = stage_key(stage);
            assert_ne!(key, "wake_train_stage_generic", "stage {stage}");
            assert_both_langs(key);
        }
        assert_eq!(stage_key("recording_pos"), "wake_train_stage_recording_pos");
        assert_eq!(
            stage_key(" Recording_Neg "),
            "wake_train_stage_recording_neg"
        );
        assert_eq!(stage_key(""), "wake_train_stage_idle");
        assert_eq!(stage_key("something-new"), "wake_train_stage_generic");

        // Evaluating is a sub-phase of stage=training in the v0.10 backend.
        assert_eq!(
            progress_stage_key("training", "evaluating"),
            "wake_train_stage_evaluating"
        );
        assert_eq!(
            progress_stage_key("training", "training"),
            "wake_train_stage_training"
        );
        assert_eq!(
            progress_stage_key(" Training ", " Evaluating "),
            "wake_train_stage_evaluating"
        );
        assert_eq!(
            progress_stage_key("preparing", ""),
            "wake_train_stage_preparing"
        );
        assert_eq!(
            progress_stage_key("recording_pos", "near"),
            "wake_train_stage_recording_pos"
        );
        assert_eq!(
            progress_stage_key("evaluating", "evaluating"),
            "wake_train_stage_evaluating"
        );
        assert_both_langs(progress_stage_key("training", "evaluating"));
    }

    #[test]
    fn phase_helpers_cover_all_six_phases() {
        assert_eq!(
            PHASES,
            ["near", "mid", "far", "neg_talk", "neg_media", "ambient"]
        );
        assert_eq!(DEFAULT_PHASE_TOTAL, 6);
        for (i, phase) in PHASES.iter().enumerate() {
            assert_eq!(phase_index_from(phase), i as u32 + 1);
            assert_eq!(phase_index_from(&format!(" {phase} ")), i as u32 + 1);
            let nk = phase_name_key(phase);
            let hk = phase_hint_key(phase);
            assert_both_langs(nk);
            assert_both_langs(hk);
            if i < 3 {
                assert!(phase_is_positive(phase), "{phase}");
                assert!(!phase_is_negative(phase), "{phase}");
                // Positive hints always include the wake phrase placeholder.
                assert!(t(Lang::En, hk).contains("{phrase}"), "{hk}");
                assert!(t(Lang::Id, hk).contains("{phrase}"), "{hk}");
            } else {
                assert!(!phase_is_positive(phase), "{phase}");
                assert!(phase_is_negative(phase), "{phase}");
                assert!(!t(Lang::En, hk).contains("{phrase}"), "{hk}");
                assert!(!t(Lang::Id, hk).contains("{phrase}"), "{hk}");
            }
        }
        assert_eq!(phase_name_key(""), "wake_train_phase_unknown");
        assert_eq!(phase_name_key("nope"), "wake_train_phase_unknown");
        assert_eq!(phase_index_from("nope"), 0);
        assert!(!phase_is_positive("neg_talk"));
        assert!(!phase_is_negative("far"));
        assert_both_langs(phase_name_key("nope"));
        assert_both_langs(phase_hint_key("nope"));
        // Each phase has a distinct display name (no accidental alias).
        let names: std::collections::BTreeSet<&str> = PHASES
            .iter()
            .map(|p| t(Lang::Id, phase_name_key(p)))
            .collect();
        assert_eq!(names.len(), 6);
    }

    #[test]
    fn far_and_gate_helpers() {
        let missing = "— (needs far data)";
        assert_eq!(
            far_recall_text(Some(4), Some(5), Some(0.8), missing),
            "4/5 (80%)"
        );
        assert_eq!(
            far_recall_text(Some(4), Some(5), None, missing),
            "4/5 (80%)"
        );
        assert_eq!(far_recall_text(None, None, Some(0.9), missing), "90%");
        assert_eq!(far_recall_text(None, None, None, missing), missing);
        assert_eq!(far_recall_text(Some(0), Some(0), None, missing), missing);
        assert_eq!(
            far_recall_text(Some(4), Some(0), Some(f32::NAN), missing),
            missing
        );

        assert!((far_ratio(Some(4), Some(5), None).unwrap() - 0.8).abs() < 1e-6);
        assert_eq!(far_ratio(None, None, Some(0.9)), Some(0.9));
        assert_eq!(far_ratio(None, None, None), None);
        assert_eq!(far_ratio(None, None, Some(f32::NAN)), None);
        assert_eq!(far_ratio(Some(1), Some(0), None), None);

        assert_eq!(gate_text(Some(true), Some(0.50)), "ON · fan 0.50");
        assert_eq!(gate_text(Some(true), Some(0.3)), "ON · fan 0.30");
        assert_eq!(gate_text(Some(true), None), "ON");
        assert_eq!(gate_text(Some(false), Some(0.50)), "OFF");
        assert_eq!(gate_text(None, Some(0.50)), "—");
        assert_eq!(gate_text(None, None), "—");

        assert_eq!(bank_text(3, 1), "3 hard-neg · 1 near-miss");
        assert_eq!(bank_text(0, 0), "0 hard-neg · 0 near-miss");
        assert_eq!(bank_text(12, 4), "12 hard-neg · 4 near-miss");
    }

    #[test]
    fn health_warning_rules_are_light() {
        // Far data missing or below 85% → attention; 85%+ is fine.
        assert!(far_needs_attention(None));
        assert!(far_needs_attention(Some(0.0)));
        assert!(far_needs_attention(Some(0.84)));
        assert!(!far_needs_attention(Some(0.85)));
        assert!(!far_needs_attention(Some(1.0)));

        // Gate warning only when gate is ON and fan_raw_max_aug > 0.30.
        assert!(gate_fan_needs_attention(Some(true), Some(0.31)));
        assert!(gate_fan_needs_attention(Some(true), Some(0.501)));
        assert!(!gate_fan_needs_attention(Some(true), Some(0.30)));
        assert!(!gate_fan_needs_attention(Some(true), Some(0.253)));
        assert!(!gate_fan_needs_attention(Some(true), None));
        assert!(!gate_fan_needs_attention(Some(false), Some(0.50)));
        assert!(!gate_fan_needs_attention(None, Some(0.50)));
        assert!(!gate_fan_needs_attention(Some(true), Some(f32::NAN)));
    }

    fn sample_model() -> WakeModelInfo {
        WakeModelInfo {
            exists: true,
            phrase: "Hei Xyrion".into(),
            trained_at: "2026-12-20 09:10:00".into(),
            recall: Some(0.875),
            pos_hits: Some(21),
            pos_total: Some(24),
            false_positives: Some(1),
            neg_total: Some(25),
            threshold: 0.42,
            model_path: "/home/u/.local/share/xyrion/models/wake-custom/model.json".into(),
            far_hits: Some(4),
            far_total: Some(5),
            far_recall: Some(0.8),
            gate_on: Some(true),
            fan_raw_max: Some(0.25),
            fan_raw_max_aug: Some(0.50),
            hard_neg_count: 3,
            near_miss_count: 1,
            synthetic_neg: 12,
            ..Default::default()
        }
    }

    fn sample_result() -> WakeTrainMetrics {
        WakeTrainMetrics {
            phrase: "Hei Xyrion".into(),
            trained_at: "2026-12-20 09:10:00".into(),
            recall: 0.875,
            pos_hits: 21,
            pos_total: 24,
            false_positives: 1,
            neg_total: 25,
            threshold: 0.42,
            synthetic_pos: 0,
            synthetic_neg: 37,
            train_seconds: 8.42,
            model_path: "/home/u/.local/share/xyrion/models/wake-custom/model.json".into(),
            far_hits: Some(4),
            far_total: Some(5),
            far_recall: Some(0.8),
            gate_on: Some(true),
            fan_raw_max: Some(0.25),
            fan_raw_max_aug: Some(0.50),
            hard_neg_count: 3,
            near_miss_count: 1,
            ..Default::default()
        }
    }

    #[test]
    fn synthetic_counts_only_apply_to_matching_model() {
        let m = sample_model();
        let r = sample_result();
        assert_eq!(model_synthetic_counts(&m, Some(&r)), Some((0, 37)));

        let mut other = r.clone();
        other.trained_at = "2026-12-21 10:00:00".into();
        assert_eq!(model_synthetic_counts(&m, Some(&other)), None);

        let mut other_path = r.clone();
        other_path.model_path = "/elsewhere/model.json".into();
        assert_eq!(model_synthetic_counts(&m, Some(&other_path)), None);

        // Missing metadata on either side is treated as a match (best effort).
        let mut blank = r.clone();
        blank.trained_at.clear();
        blank.model_path.clear();
        assert_eq!(model_synthetic_counts(&m, Some(&blank)), Some((0, 37)));
        assert_eq!(model_synthetic_counts(&m, None), None);

        // Stored synthetic_neg wins; fall back to the matching result, else 0.
        assert_eq!(model_synthetic_neg(&m, None), 12);
        assert_eq!(model_synthetic_neg(&m, Some(&r)), 12);
        let mut no_store = m.clone();
        no_store.synthetic_neg = 0;
        assert_eq!(model_synthetic_neg(&no_store, Some(&r)), 37);
        assert_eq!(model_synthetic_neg(&no_store, None), 0);
    }

    #[test]
    fn model_health_from_result_and_model() {
        let missing = "— (needs far data)";
        let r = sample_result();
        let h = ModelHealth::from_metrics(&r, missing);
        assert_eq!(h.phrase, "Hei Xyrion");
        assert_eq!(h.recall, "21/24 (88%)");
        assert_eq!(h.far, "4/5 (80%)");
        assert_eq!(h.false_positives, "1/25");
        assert_eq!(h.threshold, "0.42");
        assert_eq!(h.trained_at, "2026-12-20 09:10");
        assert_eq!(h.gate, "ON · fan 0.50");
        assert_eq!(h.gate_on, Some(true));
        assert_eq!(h.fan_raw_max_aug, Some(0.50));
        assert_eq!(h.bank, "3 hard-neg · 1 near-miss");
        assert_eq!(h.synthetic_neg, 37);
        assert_eq!(h.train_seconds, Some(8.42));
        // 80% far recall + gate ON with fan_aug 0.50 → both light warnings apply.
        assert!(far_needs_attention(h.far_ratio));
        assert!(gate_fan_needs_attention(h.gate_on, h.fan_raw_max_aug));

        let m = sample_model();
        let h = ModelHealth::from_model(&m, None, missing);
        assert_eq!(h.recall, "21/24 (88%)");
        assert_eq!(h.far, "4/5 (80%)");
        assert_eq!(h.false_positives, "1/25");
        assert_eq!(h.threshold, "0.42");
        assert_eq!(h.trained_at, "2026-12-20 09:10");
        assert_eq!(h.gate, "ON · fan 0.50");
        assert_eq!(h.bank, "3 hard-neg · 1 near-miss");
        assert_eq!(h.synthetic_neg, 12);
        assert_eq!(h.train_seconds, None);

        // Older models without stored metrics / far / gate data render dashes
        // and trigger only the "needs far data" attention rule.
        let bare = WakeModelInfo {
            exists: true,
            phrase: "Halo".into(),
            ..Default::default()
        };
        let h = ModelHealth::from_model(&bare, None, missing);
        assert_eq!(h.recall, "—");
        assert_eq!(h.far, missing);
        assert_eq!(h.false_positives, "—");
        assert_eq!(h.threshold, "—");
        assert_eq!(h.trained_at, "—");
        assert_eq!(h.gate, "—");
        assert_eq!(h.bank, "0 hard-neg · 0 near-miss");
        assert_eq!(h.synthetic_neg, 0);
        assert!(h.far_ratio.is_none());
        assert!(far_needs_attention(h.far_ratio));
        assert!(!gate_fan_needs_attention(h.gate_on, h.fan_raw_max_aug));
    }

    #[test]
    fn health_warning_copy_exists_in_both_languages() {
        for key in [
            "wake_train_metric_far",
            "wake_train_far_missing",
            "wake_train_metric_gate",
            "wake_train_metric_bank",
            "wake_train_gate_on_note",
            "wake_train_gate_off_note",
            "wake_train_gate_unknown_note",
            "wake_train_warn_far",
            "wake_train_warn_far_missing",
            "wake_train_warn_gate_fan",
            "wake_train_bank_hint",
            "wake_train_btn_wrong",
            "wake_train_btn_miss",
            "wake_train_btn_wrong_hint",
            "wake_train_btn_miss_hint",
            "wake_train_toast_wrong",
            "wake_train_toast_miss",
        ] {
            assert_both_langs(key);
        }
        assert_eq!(t(Lang::Id, "wake_train_btn_wrong"), "Salah deteksi");
        assert_eq!(t(Lang::Id, "wake_train_btn_miss"), "Tadi aku panggil");
        assert_eq!(
            t(Lang::Id, "wake_train_synthetic"),
            "Negatif sintetis (suara lain)"
        );
    }

    #[test]
    fn tile_columns_balance_at_900_and_1125_widths() {
        // ~564 px inner width (900 logical window) and ~789 px (1125 window).
        assert_eq!(tile_cols(564.0, 4), 4);
        assert_eq!(tile_cols(564.0, 5), 3);
        assert_eq!(tile_cols(564.0, 6), 3);
        assert_eq!(tile_cols(564.0, 8), 4);
        assert_eq!(tile_cols(789.0, 4), 4);
        assert_eq!(tile_cols(789.0, 5), 5);
        assert_eq!(tile_cols(789.0, 6), 3);
        assert_eq!(tile_cols(300.0, 4), 2);
        assert_eq!(tile_cols(150.0, 3), 1);
        assert_eq!(tile_cols(0.0, 0), 1);
        // Never returns zero columns for finite positive input.
        for avail in [120.0, 240.0, 360.0, 480.0, 564.0, 789.0, 1200.0] {
            for count in 1..=9 {
                let cols = tile_cols(avail, count);
                assert!(cols >= 1 && cols <= count, "avail={avail} count={count}");
            }
        }
    }

    #[test]
    fn long_errors_are_ellipsized_without_breaking_utf8() {
        assert_eq!(ellipsize_chars("short", 10), "short");
        let long = "é".repeat(50);
        let cut = ellipsize_chars(&long, 10);
        assert_eq!(cut.chars().count(), 10);
        assert!(cut.ends_with('…'));
        assert!(cut.starts_with('é'));
    }

    #[test]
    fn default_phrase_constant_is_used_by_form_steps() {
        assert_eq!(DEFAULT_PHRASE, "Hei Xyrion");
        assert_eq!(DEFAULT_POS_TARGET, 40);
        assert_eq!(DEFAULT_POS_FAR_FROM, 29);
        assert_eq!(DEFAULT_NEG_TARGET_MS, 20_000);
        assert_eq!(DEFAULT_PHASE_TOTAL, 6);
        assert_eq!(PHASES.len(), 6);
    }
}
