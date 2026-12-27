//! In-app wake-word training: record a personal corpus (24 positive clips +
//! 25 s of negatives), optionally synthesize extra clips with Edge TTS/Piper,
//! train a lightweight openWakeWord-feature classifier on CPU, evaluate it on
//! held-out clips and activate the resulting `models/wake-custom/model.json`.
//!
//! The heavy lifting lives in three embedded Python helpers materialised to
//! `<data>/tools/` (stdlib + numpy + onnxruntime only):
//!   * `wake_common.py` — openWakeWord feature extraction + numpy classifier
//!   * `wake_train.py`  — synthetic TTS, feature windows, training, evaluation
//!   * `wake_custom.py` — streaming runtime helper (`READY` / `DETECTED WAKE`)
//!
//! `voice.rs` runs `wake_custom.py` through the same stdin/stdout protocol as
//! `wake_kws.py`; `audio.wake_engine = "auto"` prefers a trained custom model,
//! then KWS, then Whisper.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::AppPaths;
use crate::state::{Shared, WakeModelInfo, WakeTrainMetrics, WakeTrainState};

/// Positive clips (v0.10): 16 near the laptop + 12 at a medium distance + 12
/// at the user's usual far/standing calling position = 40 positives.
pub const POS_TARGET: u32 = 40;
/// Near-laptop positives (`pos/near/pos_*.wav`).
pub const POS_NEAR: u32 = 16;
/// Medium-distance positives (`pos/mid/pos_*.wav`).
pub const POS_MID: u32 = 12;
/// Far/standing positives (`pos/far/pos_*.wav`).
pub const POS_FAR: u32 = 12;
/// 1-based index of the first far/standing positive clip (0 = none).
pub const POS_FAR_FROM: u32 = POS_NEAR + POS_MID + 1; // 29
const POS_CLIP_MS: u64 = 2000;
/// Gap between consecutive clips (plan: 0.5–0.8 s).
const POS_GAP_MS: u64 = 650;
/// Negative recording target per phase (talk / media / ambient, 4 × 5 s).
pub const NEG_TARGET_MS: u32 = 20_000;
const NEG_CHUNK_MS: u64 = 5000;
const NEG_CHUNKS: u32 = 4;
/// Gap between negative chunks.
const NEG_GAP_MS: u64 = 600;
/// Number of recording phases in the v0.10 wizard (3 positive + 3 negative).
pub const PHASE_TOTAL: u32 = 6;
/// Quick retrain uses only the newest N hard-negative clips (24 min of audio
/// for all 244 clips made feature extraction alone take ~8 min).
const QUICK_HARD_NEG_LIMIT: usize = 80;

/// Overall progress estimate for recording phase `phase_index` (1..=6) at
/// fraction `frac` (0..=1) of that phase.
fn recording_progress(phase_index: u32, frac: f32) -> f32 {
    let idx = phase_index
        .saturating_sub(1)
        .min(PHASE_TOTAL.saturating_sub(1));
    let frac = if frac.is_finite() {
        frac.clamp(0.0, 1.0)
    } else {
        0.0
    };
    0.03 + 0.72 * ((idx as f32 + frac) / PHASE_TOTAL as f32)
}

const WAKE_COMMON_PY: &str = include_str!("../scripts/wake_common.py");
const WAKE_TRAIN_PY: &str = include_str!("../scripts/wake_train.py");
const WAKE_CUSTOM_PY: &str = include_str!("../scripts/wake_custom.py");

/// openWakeWord v0.5.1 shared feature models (Apache-2.0), tiny (~2.4 MB total).
const FEATURE_MODELS: [(&str, &str); 2] = [
    (
        "melspectrogram.onnx",
        "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/melspectrogram.onnx",
    ),
    (
        "embedding_model.onnx",
        "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/embedding_model.onnx",
    ),
];

// ─────────────────────────────── paths ──────────────────────────────────────

pub fn feature_dir(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("models").join("wake-oww")
}

pub fn model_dir(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("models").join("wake-custom")
}

pub fn model_file(paths: &AppPaths) -> PathBuf {
    model_dir(paths).join("model.json")
}

pub fn training_root(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("wake-training")
}

pub fn scripts_dir(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("tools")
}

/// True when a custom model file exists and is non-trivial. The wake listener
/// calls this on its idle loop; parsing the full JSON every 100 ms is avoided
/// here (`load_model_info` verifies later when starting the helper).
pub fn custom_model_available(paths: &AppPaths) -> bool {
    fs::metadata(model_file(paths))
        .map(|m| m.len() > 100)
        .unwrap_or(false)
}

// ───────────────────────────── helpers ──────────────────────────────────────

fn update(shared: &Shared, f: impl FnOnce(&mut WakeTrainState)) {
    crate::state::with_shared(shared, |s| f(&mut s.wake_train));
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if p.is_file() { Some(p) } else { None };
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn find_binary(env_key: &str, name: &str) -> Option<PathBuf> {
    if let Ok(raw) = std::env::var(env_key) {
        let p = crate::config::expand_tilde(raw.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let local = home_dir().join(".local").join("bin").join(name);
    if local.is_file() {
        return Some(local);
    }
    find_in_path(name)
}

fn edge_tts_binary() -> Option<PathBuf> {
    find_binary("XYRION_EDGE_TTS", "edge-tts")
}

fn piper_binary() -> Option<PathBuf> {
    find_binary("XYRION_PIPER_BIN", "piper")
}

fn piper_models(paths: &AppPaths) -> Vec<PathBuf> {
    let dir = paths.data_dir.join("models").join("piper");
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("onnx") && p.is_file() {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples.iter().map(|s| s * s).sum();
    (sum / samples.len() as f32).sqrt()
}

fn sleep_cancel(ms: u64, cancel: &AtomicBool) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Write mono 16-bit PCM WAV at 16 kHz from normalized f32 samples.
pub fn write_wav_16k(path: &Path, samples: &[f32]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let data_len = (samples.len() * 2) as u32;
    let mut buf: Vec<u8> = Vec::with_capacity(44 + samples.len() * 2);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36u32 + data_len).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&16_000u32.to_le_bytes());
    buf.extend_from_slice(&(16_000u32 * 2).to_le_bytes());
    buf.extend_from_slice(&2u16.to_le_bytes());
    buf.extend_from_slice(&16u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        buf.extend_from_slice(&v.to_le_bytes());
    }
    fs::write(path, &buf).map_err(|e| format!("write {}: {e}", path.display()))
}

/// Materialise the embedded wake-training / custom-runtime helpers into
/// `<data>/tools/` (idempotent; rewrites only when the script changed).
pub fn materialize_scripts(paths: &AppPaths) -> Result<PathBuf, String> {
    let dir = scripts_dir(paths);
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    for (name, content) in [
        ("wake_common.py", WAKE_COMMON_PY),
        ("wake_train.py", WAKE_TRAIN_PY),
        ("wake_custom.py", WAKE_CUSTOM_PY),
    ] {
        let target = dir.join(name);
        let up_to_date = fs::read_to_string(&target)
            .map(|existing| existing == content)
            .unwrap_or(false);
        if !up_to_date {
            fs::write(&target, content).map_err(|e| format!("write {}: {e}", target.display()))?;
        }
    }
    Ok(dir)
}

fn python_has_onnxruntime(python: &Path) -> bool {
    Command::new(python)
        .args(["-c", "import onnxruntime, numpy"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Ensure `onnxruntime` is importable from the wake venv. Existing installs
/// (setup script) are a no-op; otherwise try `uv pip` then `pip` once.
pub fn ensure_onnxruntime(python: &Path) -> Result<(), String> {
    if python_has_onnxruntime(python) {
        return Ok(());
    }
    if let Some(uv) = find_in_path("uv") {
        let _ = Command::new(uv)
            .args(["pip", "install", "--python"])
            .arg(python)
            .arg("onnxruntime")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if python_has_onnxruntime(python) {
            return Ok(());
        }
    }
    let _ = Command::new(python)
        .args(["-m", "pip", "install", "--quiet", "onnxruntime"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if python_has_onnxruntime(python) {
        Ok(())
    } else {
        Err(
            "onnxruntime belum terpasang di venv wake. Jalankan `./scripts/setup-wake-kws.sh` lalu coba lagi."
                .to_string(),
        )
    }
}

fn download_file(url: &str, dest: &Path) -> Result<(), String> {
    let tmp = dest.with_extension("part");
    let _ = fs::remove_file(&tmp);
    if let Some(curl) = find_in_path("curl") {
        let ok = Command::new(curl)
            .args(["-fsSL", "--max-time", "90", "-o"])
            .arg(&tmp)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok
            && fs::metadata(&tmp)
                .map(|m| m.len() > 10_000)
                .unwrap_or(false)
        {
            fs::rename(&tmp, dest).map_err(|e| format!("rename {}: {e}", dest.display()))?;
            return Ok(());
        }
        let _ = fs::remove_file(&tmp);
    }
    if let Some(wget) = find_in_path("wget") {
        let ok = Command::new(wget)
            .args(["-q", "-T", "90", "-O"])
            .arg(&tmp)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok
            && fs::metadata(&tmp)
                .map(|m| m.len() > 10_000)
                .unwrap_or(false)
        {
            fs::rename(&tmp, dest).map_err(|e| format!("rename {}: {e}", dest.display()))?;
            return Ok(());
        }
        let _ = fs::remove_file(&tmp);
    }
    Err(format!(
        "gagal mengunduh {url}. Cek koneksi internet atau jalankan `./scripts/setup-wake-kws.sh`."
    ))
}

/// Download the two openWakeWord feature models if missing (~2.4 MB once).
pub fn ensure_feature_models(paths: &AppPaths) -> Result<(), String> {
    let dir = feature_dir(paths);
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    for (name, url) in FEATURE_MODELS {
        let dest = dir.join(name);
        let ok = fs::metadata(&dest)
            .map(|m| m.len() > 10_000)
            .unwrap_or(false);
        if !ok {
            download_file(url, &dest)?;
        }
    }
    Ok(())
}

// ───────────────────────────── model metadata ───────────────────────────────

/// Read `models/wake-custom/model.json` and expose it to the UI. Returns
/// `None` when the file is missing or unreadable/corrupt.
pub fn load_model_info(paths: &AppPaths) -> Option<WakeModelInfo> {
    let raw = fs::read_to_string(model_file(paths)).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    if !v.is_object() {
        return None;
    }
    let phrase = v
        .get("phrase")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let trained_at = v
        .get("trained_at")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let threshold = v.get("threshold").and_then(|x| x.as_f64()).unwrap_or(0.5) as f32;
    let metrics = v.get("metrics");
    let num = |key: &str| -> Option<f64> {
        metrics
            .and_then(|m| m.get(key))
            .and_then(|x| x.as_f64())
            .or_else(|| v.get(key).and_then(|x| x.as_f64()))
    };
    let uint = |key: &str| -> Option<u32> { num(key).map(|n| n.max(0.0) as u32) };
    let gate_on = v.get("noise_gate").and_then(|x| x.as_bool());
    let synthetic_neg = metrics
        .and_then(|m| m.get("synthetic"))
        .and_then(|s| s.get("neg"))
        .and_then(|x| x.as_u64())
        .map(|n| n as u32)
        .or_else(|| uint("synthetic_neg"))
        .unwrap_or(0);
    // Bank counts come from the directories on disk (the trainer reads them);
    // fall back to any counts recorded in metrics.json when the dirs are absent.
    let scanned_hard = count_wav_files(&crate::voice::wake_hard_negatives_dir(paths));
    let scanned_miss = count_wav_files(&crate::voice::wake_near_miss_dir(paths));
    let metric_hard = metrics
        .and_then(|m| m.get("hard_negatives"))
        .and_then(|h| h.get("count"))
        .and_then(|x| x.as_u64())
        .map(|n| n as u32)
        .or_else(|| uint("hard_neg_total"));
    let metric_miss = metrics
        .and_then(|m| m.get("near_miss"))
        .and_then(|h| h.get("count"))
        .and_then(|x| x.as_u64())
        .map(|n| n as u32);
    Some(WakeModelInfo {
        exists: true,
        phrase,
        trained_at,
        recall: num("recall").map(|x| x as f32),
        pos_hits: uint("pos_hits"),
        pos_total: uint("pos_total"),
        false_positives: uint("false_positives"),
        neg_total: uint("neg_total"),
        threshold,
        model_path: model_file(paths).display().to_string(),
        far_hits: uint("far_hits"),
        far_total: uint("far_total"),
        far_recall: num("far_recall").map(|x| x as f32),
        gate_on,
        fan_raw_max: num("fan_raw_max").map(|x| x as f32),
        fan_raw_max_aug: num("fan_raw_max_aug").map(|x| x as f32),
        hard_neg_count: scanned_hard.max(metric_hard.unwrap_or(0)),
        near_miss_count: scanned_miss.max(metric_miss.unwrap_or(0)),
        synthetic_neg,
    })
}

fn count_wav_files(dir: &Path) -> u32 {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    e.path()
                        .extension()
                        .and_then(|x| x.to_str())
                        .map(|x| x.eq_ignore_ascii_case("wav"))
                        .unwrap_or(false)
                })
                .count() as u32
        })
        .unwrap_or(0)
}

/// Refresh `SharedState.wake_train.model` from disk. Does not disturb an
/// in-flight training run (the trainer thread publishes the final model).
pub fn refresh_model_info(shared: &Shared, paths: &AppPaths) {
    let info = load_model_info(paths);
    crate::state::with_shared(shared, |s| {
        if s.wake_train.active {
            return;
        }
        s.wake_train.model = info;
        if s.wake_train.stage.is_empty() && s.wake_train.result.is_none() {
            s.wake_train.stage = "idle".to_string();
        }
    });
}

/// Delete the custom model AND the local training recordings (`wake-training/`).
pub fn delete_model(paths: &AppPaths) -> Result<(), String> {
    for dir in [model_dir(paths), training_root(paths)] {
        if dir.exists() {
            fs::remove_dir_all(&dir).map_err(|e| format!("hapus {}: {e}", dir.display()))?;
        }
    }
    Ok(())
}

// ───────────────────────────── training thread ──────────────────────────────

fn fail_training(shared: &Shared, msg: &str) {
    let msg = crate::backend::truncate_exact(msg.trim(), 400);
    update(shared, |t| {
        t.active = false;
        t.stage = "failed".to_string();
        t.phase = String::new();
        t.phase_index = 0;
        t.error = Some(msg.clone());
        t.message = format!("Pelatihan gagal: {msg}");
    });
    crate::state::with_shared(shared, |s| {
        s.toast(
            format!(
                "Pelatihan wake gagal: {}",
                crate::backend::truncate_exact(&msg, 120)
            ),
            true,
        );
    });
}

fn cancel_training_state(shared: &Shared) {
    update(shared, |t| {
        t.active = false;
        t.stage = "cancelled".to_string();
        t.phase = String::new();
        t.phase_index = 0;
        t.message = "Pelatihan dibatalkan.".to_string();
    });
}

fn read_metrics(path: &Path) -> Option<WakeTrainMetrics> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    if !v.is_object() {
        return None;
    }
    Some(parse_metrics(&v))
}

/// Parse `metrics.json` (v0.10 fields optional for older metrics files).
fn parse_metrics(v: &Value) -> WakeTrainMetrics {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let f = |k: &str| v.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0);
    let u = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    let of = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_f64())
            .filter(|x| x.is_finite())
            .map(|x| x as f32)
    };
    let ou = |k: &str| v.get(k).and_then(|x| x.as_u64()).map(|x| x as u32);
    let synthetic_neg = v
        .get("synthetic")
        .and_then(|x| x.get("neg"))
        .and_then(|x| x.as_u64())
        .map(|x| x as u32)
        .unwrap_or_else(|| u("synthetic_neg"));
    let hard_neg_count = v
        .get("hard_negatives")
        .and_then(|x| x.get("count"))
        .and_then(|x| x.as_u64())
        .map(|x| x as u32)
        .or_else(|| ou("hard_neg_total"))
        .unwrap_or(0);
    let near_miss_count = v
        .get("near_miss")
        .and_then(|x| x.get("count"))
        .and_then(|x| x.as_u64())
        .map(|x| x as u32)
        .unwrap_or(0);
    WakeTrainMetrics {
        phrase: s("phrase"),
        trained_at: s("trained_at"),
        recall: f("recall") as f32,
        pos_hits: u("pos_hits"),
        pos_total: u("pos_total"),
        false_positives: u("false_positives"),
        neg_total: u("neg_total"),
        threshold: f("threshold") as f32,
        synthetic_pos: u("synthetic_pos"),
        synthetic_neg,
        train_seconds: f("train_seconds") as f32,
        model_path: s("model_path"),
        far_hits: ou("far_hits"),
        far_total: ou("far_total"),
        far_recall: of("far_recall"),
        gate_on: v.get("noise_gate").and_then(|x| x.as_bool()),
        fan_raw_max: of("fan_raw_max"),
        fan_raw_max_aug: of("fan_raw_max_aug"),
        hard_neg_count,
        near_miss_count,
    }
}

/// Spawn the background trainer. Fails fast when setup is missing; all later
/// errors are surfaced through `SharedState.wake_train`.
pub fn start_training(
    shared: Shared,
    paths: AppPaths,
    phrase: String,
    synthetic: bool,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let phrase = phrase.trim().to_string();
    if phrase.is_empty() {
        return Err("Frasa wake tidak boleh kosong.".into());
    }
    if phrase.chars().count() > 48 {
        return Err("Frasa wake terlalu panjang (maks 48 karakter).".into());
    }
    spawn_training(shared, paths, phrase, synthetic, false, cancel)
}

/// v0.19: quick retrain from the existing corpus — no 4-stage recording.
/// Uses the latest training session + the 80 newest hard-negative clips + all
/// near-miss bank clips, synthetic negatives off, and the saved model's phrase.
/// The old model is backed up and restored automatically if training fails or
/// is cancelled.
pub fn start_quick_retrain(
    shared: Shared,
    paths: AppPaths,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let info = load_model_info(&paths)
        .ok_or_else(|| "Belum ada model wake pribadi untuk di-retrain.".to_string())?;
    let phrase = if info.phrase.trim().is_empty() {
        let p = crate::state::with_shared(&shared, |s| s.config.audio.wake_phrase.clone());
        if p.trim().is_empty() {
            "Hei Xyrion".to_string()
        } else {
            p.trim().to_string()
        }
    } else {
        info.phrase.trim().to_string()
    };
    if latest_training_session(&paths).is_none() {
        return Err(
            "Sesi latih lama tidak ditemukan (wake-training/*/pos & neg). Jalankan latih penuh 4 tahap dulu."
                .into(),
        );
    }
    spawn_training(shared, paths, phrase, false, true, cancel)
}

fn spawn_training(
    shared: Shared,
    paths: AppPaths,
    phrase: String,
    synthetic: bool,
    quick: bool,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let already = crate::state::with_shared(&shared, |s| s.wake_train.active);
    if already {
        return Err("Pelatihan wake masih berjalan.".into());
    }
    let python = paths.wake_venv_python();
    if !python.is_file() {
        return Err(format!(
            "Venv Python wake belum ada ({}). Jalankan `./scripts/setup-wake-kws.sh` dulu.",
            python.display()
        ));
    }
    cancel.store(false, Ordering::SeqCst);
    crate::state::with_shared(&shared, |s| {
        s.wake_train = WakeTrainState {
            active: true,
            stage: "preparing".into(),
            message: if quick {
                "Menyiapkan retrain cepat dari klip terbaru…".into()
            } else {
                "Menyiapkan pelatihan…".into()
            },
            phrase: phrase.clone(),
            pos_done: 0,
            pos_target: if quick { 0 } else { POS_TARGET },
            pos_far_from: if quick { 0 } else { POS_FAR_FROM },
            neg_done_ms: 0,
            neg_target_ms: if quick { 0 } else { NEG_TARGET_MS },
            progress: 0.0,
            phase: String::new(),
            phase_index: 0,
            phase_total: if quick { 0 } else { PHASE_TOTAL },
            error: None,
            result: None,
            model: s.wake_train.model.clone(),
        };
    });
    let thread_shared = shared.clone();
    let spawned = std::thread::Builder::new()
        .name("xyrion-wake-train".into())
        .spawn(move || run_training(thread_shared, paths, phrase, synthetic, quick, cancel));
    if let Err(e) = spawned {
        let msg = format!("gagal membuat thread pelatihan: {e}");
        update(&shared, |t| {
            t.active = false;
            t.stage = "failed".into();
            t.error = Some(msg.clone());
            t.message = format!("Pelatihan gagal: {msg}");
        });
        return Err(msg);
    }
    Ok(())
}

/// Latest existing training session directory (timestamped name) that has
/// both `pos/` and `neg/` subdirectories. Used by quick retrain.
fn latest_training_session(paths: &AppPaths) -> Option<PathBuf> {
    let root = training_root(paths);
    let mut dirs: Vec<PathBuf> = fs::read_dir(&root)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir() && p.join("pos").is_dir() && p.join("neg").is_dir())
        .collect();
    dirs.sort();
    dirs.pop()
}

/// Backup of the current model files for quick retrain. Restores on drop
/// unless `commit()` is called, so any failure/cancel path keeps the old model.
struct ModelBackup {
    dir: PathBuf,
    active: bool,
}

impl ModelBackup {
    fn create(paths: &AppPaths) -> Result<Option<Self>, String> {
        let dir = model_dir(paths);
        let model = dir.join("model.json");
        if !model.is_file() {
            return Ok(None);
        }
        fs::copy(&model, dir.join("model.json.bak"))
            .map_err(|e| format!("backup model.json: {e}"))?;
        let metrics = dir.join("metrics.json");
        if metrics.is_file() {
            fs::copy(&metrics, dir.join("metrics.json.bak"))
                .map_err(|e| format!("backup metrics.json: {e}"))?;
        }
        Ok(Some(Self { dir, active: true }))
    }

    fn commit(mut self) {
        self.active = false;
        let _ = fs::remove_file(self.dir.join("model.json.bak"));
        let _ = fs::remove_file(self.dir.join("metrics.json.bak"));
    }
}

impl Drop for ModelBackup {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let model_bak = self.dir.join("model.json.bak");
        if model_bak.is_file() {
            if let Err(e) = fs::copy(&model_bak, self.dir.join("model.json")) {
                eprintln!("xyrion wake train: gagal restore model.json: {e}");
            }
        }
        let metrics_bak = self.dir.join("metrics.json.bak");
        if metrics_bak.is_file() {
            if let Err(e) = fs::copy(&metrics_bak, self.dir.join("metrics.json")) {
                eprintln!("xyrion wake train: gagal restore metrics.json: {e}");
            }
        }
        let _ = fs::remove_file(model_bak);
        let _ = fs::remove_file(metrics_bak);
    }
}

/// Build the trainer CLI arguments (everything except the Python interpreter,
/// the script path, and the optional `--edge-tts`/`--piper`/`--piper-model`
/// binary args appended by the caller). Pure so the v0.10 contract
/// (`--synthetic-neg auto|off`, `--hard-neg-dir`) is unit-tested.
///
/// `synthetic` maps to `--synthetic-neg auto` (true) / `off` (false); there are
/// no synthetic positives in v0.10. `--noise-wav` is intentionally not passed:
/// ambient recordings live in `session/noise/*.wav` and are picked up
/// automatically by the trainer (same behaviour as before).
fn trainer_args(
    session: &Path,
    out_dir: &Path,
    feature_dir: &Path,
    phrase: &str,
    synthetic: bool,
    hard_neg_dir: &Path,
    near_miss_dir: &Path,
) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;
    let mut args: Vec<OsString> = Vec::new();
    args.push(OsString::from("--session-dir"));
    args.push(session.as_os_str().to_os_string());
    args.push(OsString::from("--out-dir"));
    args.push(out_dir.as_os_str().to_os_string());
    args.push(OsString::from("--feature-dir"));
    args.push(feature_dir.as_os_str().to_os_string());
    args.push(OsString::from("--phrase"));
    args.push(OsString::from(phrase));
    args.push(OsString::from("--synthetic-neg"));
    args.push(OsString::from(if synthetic { "auto" } else { "off" }));
    args.push(OsString::from("--hard-neg-dir"));
    args.push(hard_neg_dir.as_os_str().to_os_string());
    // v0.12: runtime near-miss feedback bank; verified clips join positives.
    args.push(OsString::from("--near-miss-dir"));
    args.push(near_miss_dir.as_os_str().to_os_string());
    args
}

/// v0.12: verify the runtime near-miss feedback bank in batch before a Retrain.
///
/// The "Tadi aku panggil" button saves the last ~12 s into
/// `<data>/wake-training/near-miss/miss-*.wav` (+ JSON). At Retrain we run a
/// local Whisper verification (fixed base model, threshold 0.5) on each clip
/// and write `verified: true|false` + transcript/model/time back into its JSON.
/// `wake_train.py --near-miss-dir` then adds only `verified=true` clips as
/// extra near positives (unverified clips stay diagnostic/eval only).
/// Already-processed clips (JSON has a boolean `verified`) are skipped, so
/// repeated Retrains are cheap. Never calls cloud STT.
fn verify_near_miss_bank(paths: &AppPaths, phrase: &str) -> (u32, u32, u32) {
    let dir = crate::voice::wake_near_miss_dir(paths);
    let Ok(entries) = fs::read_dir(&dir) else {
        return (0, 0, 0);
    };
    let mut wavs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .and_then(|x| x.to_str())
                .map(|x| x.eq_ignore_ascii_case("wav"))
                .unwrap_or(false)
        })
        .collect();
    wavs.sort();
    let threshold = 0.5f32;
    let mut checked = 0u32;
    let mut verified = 0u32;
    let mut failed = 0u32;
    for wav in wavs {
        let meta_path = wav.with_extension("json");
        let mut meta: serde_json::Map<String, Value> = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if meta
            .get("verified")
            .map(|v| v.is_boolean())
            .unwrap_or(false)
        {
            continue;
        }
        checked += 1;
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let t0 = Instant::now();
        let result = crate::voice::read_wav_16k_mono(&wav)
            .and_then(|samples| crate::voice::verify_wake_local(paths, &samples));
        let elapsed = t0.elapsed().as_millis() as u64;
        meta.insert("verified_by".into(), Value::from("retrain"));
        meta.insert("verified_at".into(), Value::from(now));
        meta.insert("verify_ms".into(), Value::from(elapsed));
        match result {
            Ok((text, model)) => {
                let found = crate::voice::matches_wake_phrase(&text, phrase, threshold);
                meta.insert("verified".into(), Value::from(found));
                meta.insert("verify_text".into(), Value::from(text));
                meta.insert("verify_model".into(), Value::from(model));
                meta.remove("verify_error");
                if found {
                    verified += 1;
                }
            }
            Err(e) => {
                meta.insert("verified".into(), Value::from(false));
                meta.insert("verify_error".into(), Value::from(e));
                failed += 1;
            }
        }
        let body = serde_json::to_string_pretty(&Value::Object(meta)).unwrap_or_default();
        let tmp = meta_path.with_extension("json.tmp");
        if fs::write(&tmp, body)
            .and_then(|_| fs::rename(&tmp, &meta_path))
            .is_err()
        {
            let _ = fs::remove_file(&tmp);
        }
    }
    (checked, verified, failed)
}

fn run_training(
    shared: Shared,
    paths: AppPaths,
    phrase: String,
    synthetic: bool,
    quick: bool,
    cancel: Arc<AtomicBool>,
) {
    let started = Instant::now();
    let backup = if quick {
        match ModelBackup::create(&paths) {
            Ok(b) => b,
            Err(e) => {
                fail_training(&shared, &format!("gagal backup model lama: {e}"));
                return;
            }
        }
    } else {
        None
    };

    update(&shared, |t| {
        t.stage = "preparing".into();
        t.message = "Menyiapkan runtime & model fitur…".into();
    });

    // 1) Scripts + runtime + feature models.
    let scripts = match materialize_scripts(&paths) {
        Ok(d) => d,
        Err(e) => {
            fail_training(&shared, &format!("gagal menyiapkan script: {e}"));
            return;
        }
    };
    let python = paths.wake_venv_python();
    if !python.is_file() {
        fail_training(
            &shared,
            "Venv Python wake belum ada. Jalankan `./scripts/setup-wake-kws.sh` lalu coba lagi.",
        );
        return;
    }
    if !python_has_onnxruntime(&python) {
        update(&shared, |t| {
            t.message = "Memasang onnxruntime ke venv wake (sekali saja, ±17 MB)…".into();
        });
    }
    if let Err(e) = ensure_onnxruntime(&python) {
        fail_training(&shared, &e);
        return;
    }
    if fs::metadata(feature_dir(&paths).join("melspectrogram.onnx"))
        .map(|m| m.len() > 10_000)
        .unwrap_or(false)
        == false
    {
        update(&shared, |t| {
            t.message = "Mengunduh model fitur wake (±2,4 MB)…".into();
        });
    }
    if let Err(e) = ensure_feature_models(&paths) {
        fail_training(&shared, &e);
        return;
    }
    if cancel.load(Ordering::SeqCst) {
        cancel_training_state(&shared);
        return;
    }

    // 2) Session directory + hard-negative bank dir. Quick retrain reuses the
    // latest existing session (no recording); full training creates a new one.
    let session = if quick {
        match latest_training_session(&paths) {
            Some(s) => s,
            None => {
                fail_training(
                    &shared,
                    "Sesi latih lama tidak ditemukan (wake-training/*/pos & neg).",
                );
                return;
            }
        }
    } else {
        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let mut session = training_root(&paths).join(&ts);
        let mut n = 1;
        while session.exists() {
            session = training_root(&paths).join(format!("{ts}-{n}"));
            n += 1;
        }
        session
    };
    let pos_dir = session.join("pos");
    let neg_dir = session.join("neg");
    if !quick {
        if let Err(e) = fs::create_dir_all(&pos_dir)
            .and_then(|_| fs::create_dir_all(&neg_dir))
            .and_then(|_| fs::create_dir_all(crate::voice::wake_hard_negatives_dir(&paths)))
        {
            fail_training(&shared, &format!("gagal membuat folder sesi: {e}"));
            return;
        }
    } else if let Err(e) = fs::create_dir_all(crate::voice::wake_hard_negatives_dir(&paths)) {
        fail_training(&shared, &format!("gagal membuat folder hard-negative: {e}"));
        return;
    }

    if !quick {
        let cfg_audio = crate::state::with_shared(&shared, |s| s.config.audio.clone());
        // Give the wake listener time to drop its microphone stream (it backs off
        // as soon as `wake_train.active` is set).
        sleep_cancel(400, &cancel);

        // 3) Record positives (v0.10): near(16) -> mid(12) -> far(12) = 40 clips,
        // 2 s each with ~0.65 s gaps. Each distance is its own class under
        // `pos/{near,mid,far}/` so the trainer can hold out per class and report
        // far recall.
        let pos_plan: [(&str, &str, u32, u32); 3] = [
            (
                "near",
                "dekat laptop (duduk normal, ~0,3–0,6 m)",
                POS_NEAR,
                1,
            ),
            ("mid", "jarak sedang (~1,2–1,8 m dari laptop)", POS_MID, 2),
            (
                "far",
                "dari jauh/berdiri (2,5–3,5 m, volume biasa)",
                POS_FAR,
                3,
            ),
        ];
        let mut silent = 0u32;
        let mut pos_index = 0u32;
        for (class_dir, hint, count, phase_idx) in pos_plan {
            if cancel.load(Ordering::SeqCst) {
                cancel_training_state(&shared);
                return;
            }
            let dir = pos_dir.join(class_dir);
            if let Err(e) = fs::create_dir_all(&dir) {
                fail_training(&shared, &format!("gagal membuat folder positif: {e}"));
                return;
            }
            update(&shared, |t| {
                t.stage = "recording_pos".into();
                t.phase = class_dir.to_string();
                t.phase_index = phase_idx;
                t.phase_total = PHASE_TOTAL;
                t.pos_target = POS_TARGET;
                t.pos_far_from = POS_FAR_FROM;
                t.pos_done = pos_index;
                t.message = format!(
                "Fase {phase_idx}/{PHASE_TOTAL} — {count} klip: ucapkan \"{phrase}\" {hint}. Bersiap…"
            );
                t.progress = recording_progress(phase_idx, 0.0);
            });
            sleep_cancel(900, &cancel);
            for i in 1..=count {
                if cancel.load(Ordering::SeqCst) {
                    cancel_training_state(&shared);
                    return;
                }
                pos_index += 1;
                update(&shared, |t| {
                    t.pos_done = pos_index - 1;
                    t.message = format!(
                    "Fase {phase_idx}/{PHASE_TOTAL} · REKAM {pos_index}/{POS_TARGET} — ucapkan \"{phrase}\" {hint}"
                );
                    t.progress = recording_progress(phase_idx, (i - 1) as f32 / count as f32);
                });
                let samples = match crate::voice::record_training_clip(
                    &cfg_audio,
                    Duration::from_millis(POS_CLIP_MS),
                    &cancel,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        if cancel.load(Ordering::SeqCst) {
                            cancel_training_state(&shared);
                        } else {
                            fail_training(&shared, &format!("gagal merekam: {e}"));
                        }
                        return;
                    }
                };
                if rms(&samples) < 0.0025 {
                    silent += 1;
                }
                let path = dir.join(format!("pos_{pos_index:02}.wav"));
                if let Err(e) = write_wav_16k(&path, &samples) {
                    fail_training(&shared, &format!("gagal menyimpan rekaman: {e}"));
                    return;
                }
                update(&shared, |t| {
                    t.pos_done = pos_index;
                    t.progress = recording_progress(phase_idx, i as f32 / count as f32);
                });
                if i < count {
                    sleep_cancel(POS_GAP_MS, &cancel);
                }
            }
        }
        if silent >= POS_TARGET {
            fail_training(
                &shared,
                "Tidak ada suara yang terekam. Cek mikrofon / izin mikrofon, lalu coba lagi.",
            );
            return;
        }

        // 4) Record negatives (v0.10): talk 4×5 s, media 4×5 s, ambient 4×5 s =
        // 60 s across three phases. Ambient chunks are also copied to
        // `noise/ambient_*.wav` as pure fan/room negatives + noise source.
        let noise_dir = session.join("noise");
        if let Err(e) = fs::create_dir_all(&noise_dir) {
            fail_training(&shared, &format!("gagal membuat folder noise: {e}"));
            return;
        }
        let neg_plan: [(&str, &str, &str, u32); 3] = [
        (
            "talk",
            "neg_talk",
            "BICARA biasa dengan suaramu (hitung 1–10 / baca kalimat / telepon) — TANPA frasa wake",
            4,
        ),
        (
            "media",
            "neg_media",
            "PUTAR YouTube/lofi/video yang biasa kamu tonton (volume normal), rekam lewat mic — jangan bicara",
            5,
        ),
        (
            "ambient",
            "ambient",
            "DIAM — biarkan suara ruangan/kipas terdengar seperti biasa (jangan ucapkan apa pun)",
            6,
        ),
    ];
        let mut neg_rms: Vec<f32> = Vec::with_capacity((NEG_CHUNKS * 3) as usize);
        for (class_dir, phase_name, hint, phase_idx) in neg_plan {
            if cancel.load(Ordering::SeqCst) {
                cancel_training_state(&shared);
                return;
            }
            let dir = neg_dir.join(class_dir);
            if let Err(e) = fs::create_dir_all(&dir) {
                fail_training(&shared, &format!("gagal membuat folder negatif: {e}"));
                return;
            }
            let copy_noise = class_dir == "ambient";
            update(&shared, |t| {
                t.stage = "recording_neg".into();
                t.phase = phase_name.to_string();
                t.phase_index = phase_idx;
                t.phase_total = PHASE_TOTAL;
                t.neg_target_ms = NEG_TARGET_MS;
                t.neg_done_ms = 0;
                t.message = format!(
                "Fase {phase_idx}/{PHASE_TOTAL} · Rekam negatif {class_dir} 0/{NEG_TARGET_MS} dtk — {hint}"
            );
                t.progress = recording_progress(phase_idx, 0.0);
            });
            sleep_cancel(800, &cancel);
            for j in 1..=NEG_CHUNKS {
                if cancel.load(Ordering::SeqCst) {
                    cancel_training_state(&shared);
                    return;
                }
                let samples = match crate::voice::record_training_clip(
                    &cfg_audio,
                    Duration::from_millis(NEG_CHUNK_MS),
                    &cancel,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        if cancel.load(Ordering::SeqCst) {
                            cancel_training_state(&shared);
                        } else {
                            fail_training(&shared, &format!("gagal merekam negatif: {e}"));
                        }
                        return;
                    }
                };
                neg_rms.push(rms(&samples));
                let path = dir.join(format!("neg_{j:02}.wav"));
                if let Err(e) = write_wav_16k(&path, &samples) {
                    fail_training(&shared, &format!("gagal menyimpan rekaman negatif: {e}"));
                    return;
                }
                if copy_noise {
                    let noise_path = noise_dir.join(format!("ambient_{j:02}.wav"));
                    if let Err(e) = write_wav_16k(&noise_path, &samples) {
                        fail_training(&shared, &format!("gagal menyimpan rekaman ambient: {e}"));
                        return;
                    }
                }
                let done = j * NEG_CHUNK_MS as u32;
                update(&shared, |t| {
                    t.neg_done_ms = done;
                    t.progress = recording_progress(phase_idx, j as f32 / NEG_CHUNKS as f32);
                    t.message = format!(
                    "Fase {phase_idx}/{PHASE_TOTAL} · Rekam negatif {class_dir} {done}/{NEG_TARGET_MS} dtk — {hint}"
                );
                });
                if j < NEG_CHUNKS {
                    sleep_cancel(NEG_GAP_MS, &cancel);
                }
            }
        }
        // Sanity-check the recordings before spending a minute training. A muted
        // mic produces digital silence for the negatives (no fan/room noise at all),
        // and positives quieter than the background can never separate from it.
        let neg_max_rms = neg_rms.iter().copied().fold(0.0f32, f32::max);
        if neg_max_rms < 0.0003 {
            fail_training(
            &shared,
            "Rekaman negatif benar-benar hening (mikrofon mati?). Pastikan mic aktif — bicara biasa dengan suaramu sambil suara ruangan/kipas tetap terdengar selama 60 dtk, lalu coba lagi.",
        );
            return;
        }
    } // end if !quick (recording stages)

    // 4b) v0.12: batch-verify near-miss feedback clips with local Whisper
    // (never cloud). Verified clips become extra near positives in the trainer.
    let nm_bank = crate::voice::wake_near_miss_dir(&paths);
    if nm_bank.is_dir() {
        update(&shared, |t| {
            t.message = "Memverifikasi bank near-miss (feedback panggilan terlewat)…".into();
            t.progress = 0.78;
        });
        let (checked, verified, failed) = verify_near_miss_bank(&paths, &phrase);
        if checked > 0 {
            update(&shared, |t| {
                t.message = format!(
                    "Near-miss diverifikasi: {verified}/{checked} cocok{} — lanjut training…",
                    if failed > 0 {
                        format!(", {failed} gagal diverifikasi")
                    } else {
                        String::new()
                    }
                );
            });
        }
    }
    // 5) Trainer subprocess: synthetic TTS (optional) + features + training + eval.
    update(&shared, |t| {
        t.stage = "training".into();
        t.phase = "training".into();
        t.phase_index = if quick { 0 } else { PHASE_TOTAL };
        t.phase_total = if quick { 0 } else { PHASE_TOTAL };
        t.message = if synthetic {
            "Membuat sampel sintetis negatif & melatih model…".into()
        } else {
            "Melatih model dari rekamanmu (tanpa sampel sintetis)…".into()
        };
        t.progress = 0.80;
    });
    let model_out = model_dir(&paths);
    if let Err(e) = fs::create_dir_all(&model_out) {
        fail_training(&shared, &format!("gagal membuat folder model: {e}"));
        return;
    }
    let mut cmd = Command::new(&python);
    let mut targs = trainer_args(
        &session,
        &model_out,
        &feature_dir(&paths),
        &phrase,
        synthetic,
        &crate::voice::wake_hard_negatives_dir(&paths),
        &crate::voice::wake_near_miss_dir(&paths),
    );
    if quick {
        targs.push("--hard-neg-limit".into());
        targs.push(QUICK_HARD_NEG_LIMIT.to_string().into());
    }
    cmd.arg(scripts.join("wake_train.py"))
        .args(targs)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PYTHONUNBUFFERED", "1");
    if let Some(edge) = edge_tts_binary() {
        cmd.arg("--edge-tts").arg(edge);
    }
    if let Some(piper) = piper_binary() {
        cmd.env("XYRION_PIPER_BIN", &piper);
        cmd.arg("--piper").arg(&piper);
    }
    for model in piper_models(&paths) {
        cmd.arg("--piper-model").arg(model);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            fail_training(&shared, &format!("gagal menjalankan trainer: {e}"));
            return;
        }
    };
    enum Ev {
        Out(String),
        Err(String),
    }
    let (tx, rx) = mpsc::channel::<Ev>();
    if let Some(out) = child.stdout.take() {
        let tx = tx.clone();
        let _ = std::thread::Builder::new()
            .name("xyrion-wake-train-out".into())
            .spawn(move || {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    if tx.send(Ev::Out(line)).is_err() {
                        break;
                    }
                }
            });
    }
    if let Some(err) = child.stderr.take() {
        let tx = tx.clone();
        let _ = std::thread::Builder::new()
            .name("xyrion-wake-train-err".into())
            .spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    if tx.send(Ev::Err(line)).is_err() {
                        break;
                    }
                }
            });
    }
    drop(tx);

    let mut exit_status: Option<std::process::ExitStatus> = None;
    let mut stderr_tail: Vec<String> = Vec::new();
    let mut explicit_error: Option<String> = None;
    let debug = std::env::var("XYRION_WAKE_DEBUG")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);
    loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            cancel_training_state(&shared);
            return;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ev::Out(line)) => {
                if debug {
                    eprintln!("xyrion wake train: {line}");
                }
                if let Some(rest) = line.strip_prefix("PROGRESS ") {
                    let mut parts = rest.splitn(2, ' ');
                    let pct: f32 = parts.next().unwrap_or("0").parse().unwrap_or(0.0);
                    let msg = parts.next().unwrap_or("").trim();
                    update(&shared, |t| {
                        t.stage = "training".into();
                        t.phase_index = if quick { 0 } else { PHASE_TOTAL };
                        t.phase_total = if quick { 0 } else { PHASE_TOTAL };
                        t.phase = if pct >= 60.0 {
                            "evaluating".into()
                        } else {
                            "training".into()
                        };
                        if !msg.is_empty() {
                            t.message = msg.to_string();
                        }
                        t.progress = (0.80 + 0.14 * (pct.clamp(0.0, 100.0) / 100.0)).min(0.95);
                    });
                } else if line.starts_with("ERROR ") {
                    explicit_error = Some(line.trim_start_matches("ERROR ").trim().to_string());
                }
            }
            Ok(Ev::Err(line)) => {
                if debug {
                    eprintln!("xyrion wake train (stderr): {line}");
                }
                if line.trim().len() > 0 {
                    stderr_tail.push(line);
                    if stderr_tail.len() > 12 {
                        stderr_tail.remove(0);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(Some(st)) = child.try_wait() {
                    exit_status = Some(st);
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if exit_status.is_none() {
        exit_status = child.wait().ok();
    }
    // Drain lines the reader threads may still have buffered right as the
    // process exited (including ERROR/RESULT lines).
    let drain_deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < drain_deadline {
        match rx.recv_timeout(Duration::from_millis(60)) {
            Ok(Ev::Out(line)) => {
                if let Some(rest) = line.strip_prefix("PROGRESS ") {
                    let mut parts = rest.splitn(2, ' ');
                    let _ = parts.next();
                    let msg = parts.next().unwrap_or("").trim();
                    if !msg.is_empty() {
                        update(&shared, |t| t.message = msg.to_string());
                    }
                } else if line.starts_with("ERROR ") {
                    explicit_error = Some(line.trim_start_matches("ERROR ").trim().to_string());
                }
            }
            Ok(Ev::Err(line)) => {
                if line.trim().len() > 0 {
                    stderr_tail.push(line);
                    if stderr_tail.len() > 12 {
                        stderr_tail.remove(0);
                    }
                }
            }
            Err(_) => break,
        }
    }
    let success = exit_status.map(|s| s.success()).unwrap_or(false);
    let metrics_path = model_out.join("metrics.json");
    let metrics = read_metrics(&metrics_path);
    if !success || metrics.is_none() {
        let msg = explicit_error
            .or_else(|| stderr_tail.last().cloned())
            .unwrap_or_else(|| {
                format!(
                    "trainer tidak menghasilkan model (exit {:?})",
                    exit_status.map(|s| s.code())
                )
            });
        fail_training(&shared, &format!("trainer gagal: {msg}"));
        return;
    }
    let metrics = metrics.expect("checked above");
    let elapsed = started.elapsed().as_secs_f32();
    let hard_neg_count = if quick {
        metrics.hard_neg_count
    } else {
        metrics
            .hard_neg_count
            .max(count_wav_files(&crate::voice::wake_hard_negatives_dir(
                &paths,
            )))
    };
    let near_miss_count = metrics
        .near_miss_count
        .max(count_wav_files(&crate::voice::wake_near_miss_dir(&paths)));
    let info = WakeModelInfo {
        exists: true,
        phrase: metrics.phrase.clone(),
        trained_at: metrics.trained_at.clone(),
        recall: Some(metrics.recall),
        pos_hits: Some(metrics.pos_hits),
        pos_total: Some(metrics.pos_total),
        false_positives: Some(metrics.false_positives),
        neg_total: Some(metrics.neg_total),
        threshold: metrics.threshold,
        model_path: metrics.model_path.clone(),
        far_hits: metrics.far_hits,
        far_total: metrics.far_total,
        far_recall: metrics.far_recall,
        gate_on: metrics.gate_on,
        fan_raw_max: metrics.fan_raw_max,
        fan_raw_max_aug: metrics.fan_raw_max_aug,
        hard_neg_count,
        near_miss_count,
        synthetic_neg: metrics.synthetic_neg,
    };
    let far_part = match (metrics.far_hits, metrics.far_total) {
        (Some(h), Some(t)) if t > 0 => {
            let r = metrics.far_recall.unwrap_or(h as f32 / t as f32);
            format!(" · jauh {h}/{t} ({:.0}%)", r * 100.0)
        }
        _ => String::new(),
    };
    let summary = format!(
        "Model siap: recall {}/{} ({:.0}%){far_part} · false positive {}/{} · threshold {:.2} · {:.1} dtk{}",
        metrics.pos_hits,
        metrics.pos_total,
        metrics.recall * 100.0,
        metrics.false_positives,
        metrics.neg_total,
        metrics.threshold,
        elapsed,
        if metrics.synthetic_pos + metrics.synthetic_neg > 0 {
            format!(
                " · sintetis {} pos/{} neg",
                metrics.synthetic_pos, metrics.synthetic_neg
            )
        } else {
            String::new()
        }
    );
    let session_str = session.display().to_string();
    update(&shared, |t| {
        t.active = false;
        t.stage = "done".into();
        t.phase = "done".into();
        t.phase_index = if quick { 0 } else { PHASE_TOTAL };
        t.phase_total = if quick { 0 } else { PHASE_TOTAL };
        t.error = None;
        t.progress = 1.0;
        t.message = if quick {
            format!("{summary} · retrain cepat dari {session_str}")
        } else {
            format!("{summary} · rekaman: {session_str}")
        };
        t.result = Some(metrics.clone());
        t.model = Some(info);
    });
    if let Some(b) = backup {
        b.commit();
    }
    // Keep the configured wake phrase in sync with the trained phrase so the
    // KWS/Whisper fallback and the Settings field match what was just trained.
    let (cfg, phrase_changed) = crate::state::with_shared(&shared, |s| {
        let changed = s.config.audio.wake_phrase.trim() != metrics.phrase.trim();
        if changed {
            s.config.audio.wake_phrase = metrics.phrase.clone();
        }
        (s.config.clone(), changed)
    });
    if phrase_changed {
        if let Err(e) = cfg.save(&paths) {
            eprintln!("xyrion wake train: gagal menyimpan wake_phrase: {e}");
        }
    }
    crate::state::with_shared(&shared, |s| {
        s.toast(
            format!(
                "Model wake pribadi siap: recall {:.0}%",
                metrics.recall * 100.0
            ),
            false,
        );
        s.add_activity(
            crate::state::ActivityKind::Wake,
            "Model wake pribadi dilatih",
            format!(
                "\"{}\" · recall {}/{} · FP {}/{} · threshold {:.2}",
                metrics.phrase,
                metrics.pos_hits,
                metrics.pos_total,
                metrics.false_positives,
                metrics.neg_total,
                metrics.threshold
            ),
            Some(format!(
                "model: {}\nsesi: {}\nwaktu: {:.1} dtk\nsintetis: {} pos / {} neg\njauh: {}/{}\ngate: {}\nhard-negative: {} klip · near-miss: {} klip",
                metrics.model_path,
                session_str,
                elapsed,
                metrics.synthetic_pos,
                metrics.synthetic_neg,
                metrics.far_hits.map(|x| x.to_string()).unwrap_or_else(|| "-".into()),
                metrics.far_total.map(|x| x.to_string()).unwrap_or_else(|| "-".into()),
                match metrics.gate_on {
                    Some(true) => "ON",
                    Some(false) => "OFF",
                    None => "-",
                },
                hard_neg_count,
                near_miss_count,
            )),
            true,
        );
    });
}

/// Cancel a running training session (the thread notices the flag and kills
/// the trainer subprocess / stops recording).
pub fn request_cancel(cancel: &AtomicBool) {
    cancel.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> AppPaths {
        let base = std::env::temp_dir().join(format!(
            "xyrion-waketrain-{tag}-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        AppPaths {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            socket_path: base.join("xyrion.sock"),
        }
    }

    #[test]
    fn write_wav_16k_has_valid_header_and_samples() {
        let p = temp_paths("wav");
        let path = p.data_dir.join("out.wav");
        let samples = vec![0.0, 0.5, -0.5, 1.0, -1.0];
        write_wav_16k(&path, &samples).expect("write wav");
        let raw = fs::read(&path).expect("read wav");
        assert_eq!(&raw[0..4], b"RIFF");
        assert_eq!(&raw[8..12], b"WAVE");
        assert_eq!(&raw[36..40], b"data");
        assert_eq!(u32::from_le_bytes(raw[40..44].try_into().unwrap()), 10);
        assert_eq!(raw.len(), 44 + 10);
        let first = i16::from_le_bytes(raw[44..46].try_into().unwrap());
        let second = i16::from_le_bytes(raw[46..48].try_into().unwrap());
        assert_eq!(first, 0);
        assert_eq!(second, 16384); // 0.5 * 32767 ≈ 16384
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn model_info_parses_metrics_and_delete_removes_model_and_recordings() {
        let p = temp_paths("info");
        let dir = model_dir(&p);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("model.json"),
            r#"{
                "version": 1,
                "phrase": "Hei Xyrion",
                "trained_at": "2026-12-20 09:10:00",
                "threshold": 0.42,
                "metrics": {
                    "recall": 0.8, "pos_hits": 4, "pos_total": 5,
                    "false_positives": 0, "neg_total": 2
                }
            }"#,
        )
        .unwrap();
        fs::create_dir_all(training_root(&p).join("sess/pos")).unwrap();
        assert!(custom_model_available(&p));
        let info = load_model_info(&p).expect("model info");
        assert!(info.exists);
        assert_eq!(info.phrase, "Hei Xyrion");
        assert_eq!(info.trained_at, "2026-12-20 09:10:00");
        assert!((info.threshold - 0.42).abs() < 1e-6);
        assert_eq!(info.pos_hits, Some(4));
        assert_eq!(info.pos_total, Some(5));
        assert_eq!(info.false_positives, Some(0));
        assert_eq!(info.neg_total, Some(2));
        assert!((info.recall.unwrap() - 0.8).abs() < 1e-6);

        delete_model(&p).expect("delete");
        assert!(!model_dir(&p).exists());
        assert!(!training_root(&p).exists());
        assert!(!custom_model_available(&p));
        assert!(load_model_info(&p).is_none());
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn corrupt_model_is_not_available_for_runtime_and_load_returns_none() {
        let p = temp_paths("corrupt");
        let dir = model_dir(&p);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("model.json"),
            format!("not json at all: {}", "x".repeat(160)),
        )
        .unwrap();
        assert!(custom_model_available(&p));
        assert!(load_model_info(&p).is_none());
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn ensure_feature_models_accepts_existing_files() {
        let p = temp_paths("features");
        let dir = feature_dir(&p);
        fs::create_dir_all(&dir).unwrap();
        for (name, _) in FEATURE_MODELS {
            fs::write(dir.join(name), vec![0u8; 12_000]).unwrap();
        }
        ensure_feature_models(&p).expect("existing models must not be re-downloaded");
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn recording_phase_plan_matches_v010_contract() {
        assert_eq!(POS_TARGET, 40);
        assert_eq!(POS_NEAR + POS_MID + POS_FAR, POS_TARGET);
        assert_eq!(POS_NEAR, 16);
        assert_eq!(POS_MID, 12);
        assert_eq!(POS_FAR, 12);
        assert_eq!(POS_FAR_FROM, 29);
        assert_eq!(PHASE_TOTAL, 6);
        assert_eq!(QUICK_HARD_NEG_LIMIT, 80);
        assert_eq!(NEG_TARGET_MS, 20_000);
        assert_eq!(NEG_CHUNKS, 4);
        assert_eq!(NEG_CHUNK_MS, 5000);
        // Progress rises monotonically across the 6 recording phases and ends at 0.75.
        let mut prev = 0.0f32;
        for phase in 1..=PHASE_TOTAL {
            let start = recording_progress(phase, 0.0);
            let end = recording_progress(phase, 1.0);
            assert!(
                start >= prev - 1e-6,
                "phase {phase} start={start} prev={prev}"
            );
            assert!(start < end, "phase {phase}");
            prev = end;
        }
        assert!((prev - 0.75).abs() < 1e-5, "end={prev}");
        // Out-of-range phase indices clamp instead of panicking/overflowing.
        assert!(recording_progress(0, 0.5).is_finite());
        assert!(recording_progress(99, 2.0).is_finite());
        assert!(recording_progress(3, f32::NAN).is_finite());
    }

    #[test]
    fn trainer_args_use_synthetic_neg_and_hard_neg_dir() {
        let session = Path::new("/tmp/sess");
        let out = Path::new("/tmp/out");
        let feat = Path::new("/tmp/feat");
        let hard = Path::new("/tmp/hard");
        let near = Path::new("/tmp/near");
        let to_pairs = |a: Vec<std::ffi::OsString>| -> Vec<(String, String)> {
            let v: Vec<String> = a.iter().map(|x| x.to_string_lossy().into_owned()).collect();
            v.windows(2).map(|w| (w[0].clone(), w[1].clone())).collect()
        };
        let pairs = to_pairs(trainer_args(
            session,
            out,
            feat,
            "Hei Xyrion",
            true,
            hard,
            near,
        ));
        let has = |k: &str, val: &str| pairs.iter().any(|(a, b)| a == k && b == val);
        assert!(has("--synthetic-neg", "auto"), "{pairs:?}");
        assert!(has("--hard-neg-dir", "/tmp/hard"), "{pairs:?}");
        assert!(has("--near-miss-dir", "/tmp/near"), "{pairs:?}");
        assert!(has("--session-dir", "/tmp/sess"), "{pairs:?}");
        assert!(has("--out-dir", "/tmp/out"), "{pairs:?}");
        assert!(has("--feature-dir", "/tmp/feat"), "{pairs:?}");
        assert!(has("--phrase", "Hei Xyrion"), "{pairs:?}");
        // No legacy --synthetic flag, no synthetic positives flag.
        let pairs = to_pairs(trainer_args(
            session,
            out,
            feat,
            "Hei Xyrion",
            false,
            hard,
            near,
        ));
        let has = |k: &str, val: &str| pairs.iter().any(|(a, b)| a == k && b == val);
        assert!(has("--synthetic-neg", "off"), "{pairs:?}");
        assert!(pairs.iter().all(|(a, _)| a != "--synthetic"), "{pairs:?}");
        assert!(pairs.iter().all(|(a, _)| a != "--noise-wav"), "{pairs:?}");
    }

    #[test]
    fn parse_metrics_reads_v010_fields_and_stays_backcompat() {
        let v = serde_json::json!({
            "phrase": "Hei Xyrion", "trained_at": "2026-12-21 22:00:00",
            "recall": 0.875, "pos_hits": 35, "pos_total": 40,
            "false_positives": 0, "neg_total": 9,
            "threshold": 0.62, "synthetic_pos": 0, "synthetic_neg": 37,
            "train_seconds": 123.4, "model_path": "/x/model.json",
            "synthetic": {"pos": 0, "neg": 37},
            "hard_negatives": {"dir": "/x/hard", "count": 3, "included": true},
            "near_miss": {"count": 2, "verified_positives": 1},
            "holdout_by_class": {"near": {"hits": 4, "total": 4, "recall": 1.0}},
            "far_recall": 0.8333, "far_hits": 10, "far_total": 12,
            "noise_gate": true,
            "fan_raw_max": 0.253, "fan_raw_max_aug": 0.501,
            "media_raw_max": 0.22, "hard_neg_raw_max": 0.31,
            "gate_policy": {"mode": "high_conf_bypass", "bypass_margin": 0.1, "min_window_rms": 0.012}
        });
        let m = parse_metrics(&v);
        assert_eq!(m.pos_total, 40);
        assert_eq!(m.synthetic_neg, 37);
        assert_eq!(m.far_hits, Some(10));
        assert_eq!(m.far_total, Some(12));
        assert!((m.far_recall.unwrap() - 0.8333).abs() < 1e-4);
        assert_eq!(m.gate_on, Some(true));
        assert!((m.fan_raw_max.unwrap() - 0.253).abs() < 1e-6);
        assert!((m.fan_raw_max_aug.unwrap() - 0.501).abs() < 1e-6);
        assert_eq!(m.hard_neg_count, 3);
        assert_eq!(m.near_miss_count, 2);

        // Old flat metrics (v0.9): new fields absent -> None/0, no panic.
        let old = serde_json::json!({
            "phrase": "Hei Xyrion", "trained_at": "t", "recall": 0.8,
            "pos_hits": 4, "pos_total": 5, "false_positives": 0, "neg_total": 2,
            "threshold": 0.42, "synthetic_pos": 24, "synthetic_neg": 0,
            "train_seconds": 8.0, "model_path": "/m"
        });
        let m = parse_metrics(&old);
        assert_eq!(m.pos_hits, 4);
        assert_eq!(m.far_hits, None);
        assert_eq!(m.far_total, None);
        assert_eq!(m.far_recall, None);
        assert_eq!(m.gate_on, None);
        assert_eq!(m.fan_raw_max, None);
        assert_eq!(m.fan_raw_max_aug, None);
        assert_eq!(m.hard_neg_count, 0);
        assert_eq!(m.near_miss_count, 0);
        assert_eq!(m.synthetic_neg, 0);
    }

    #[test]
    fn model_info_reads_v010_fields_and_scans_banks() {
        let p = temp_paths("info-v010");
        let dir = model_dir(&p);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("model.json"),
            serde_json::json!({
                "phrase": "Hei Xyrion", "trained_at": "2026-12-21 22:00:00",
                "threshold": 0.62, "noise_gate": true,
                "fan_raw_max": 0.253, "fan_raw_max_aug": 0.501,
                "media_raw_max": 0.22, "hard_neg_raw_max": 0.31,
                "gate_policy": {"mode": "high_conf_bypass", "bypass_margin": 0.10, "min_window_rms": 0.012},
                "metrics": {
                    "recall": 0.875, "pos_hits": 35, "pos_total": 40,
                    "false_positives": 0, "neg_total": 9,
                    "far_hits": 10, "far_total": 12, "far_recall": 0.8333,
                    "synthetic": {"pos": 0, "neg": 37},
                    "hard_negatives": {"count": 2}, "near_miss": {"count": 1}
                }
            })
            .to_string(),
        )
        .unwrap();
        let hard = crate::voice::wake_hard_negatives_dir(&p);
        fs::create_dir_all(&hard).unwrap();
        for i in 0..4 {
            fs::write(hard.join(format!("clip-{i}.wav")), b"x").unwrap();
        }
        let miss = crate::voice::wake_near_miss_dir(&p);
        fs::create_dir_all(&miss).unwrap();
        fs::write(miss.join("miss-1.wav"), b"x").unwrap();
        let info = load_model_info(&p).expect("info");
        assert_eq!(info.far_hits, Some(10));
        assert_eq!(info.far_total, Some(12));
        assert!((info.far_recall.unwrap() - 0.8333).abs() < 1e-4);
        assert_eq!(info.gate_on, Some(true));
        assert!((info.fan_raw_max.unwrap() - 0.253).abs() < 1e-6);
        assert!((info.fan_raw_max_aug.unwrap() - 0.501).abs() < 1e-6);
        assert_eq!(info.hard_neg_count, 4); // actual files on disk win over metrics
        assert_eq!(info.near_miss_count, 1);
        assert_eq!(info.synthetic_neg, 37);
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn verify_near_miss_bank_batch_marks_and_skips() {
        let p = temp_paths("nearmiss");
        let bank = crate::voice::wake_near_miss_dir(&p);
        fs::create_dir_all(&bank).unwrap();
        let wav = bank.join("miss-test.wav");
        write_wav_16k(&wav, &vec![0.02f32; 16_000]).unwrap();
        let meta = bank.join("miss-test.json");
        fs::write(&meta, r#"{"kind":"miss","phrase":"Hei Xyrion"}"#).unwrap();
        // No Whisper model in the temp data dir -> the clip is marked
        // verified=false with an error, never silently included; the batch
        // reports one failure instead of panicking.
        let (checked, verified, failed) = verify_near_miss_bank(&p, "Hei Xyrion");
        assert_eq!((checked, verified, failed), (1, 0, 1));
        let v: Value = serde_json::from_str(&fs::read_to_string(&meta).unwrap()).unwrap();
        assert_eq!(v["verified"], Value::Bool(false));
        assert_eq!(v["verified_by"], Value::from("retrain"));
        assert!(v["verify_error"].as_str().is_some_and(|e| !e.is_empty()));
        assert!(v["verified_at"].as_str().is_some());
        // A second Retrain skips clips whose JSON already has a boolean
        // `verified` (no repeated Whisper work, no loop).
        assert_eq!(verify_near_miss_bank(&p, "Hei Xyrion"), (0, 0, 0));
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn verify_near_miss_bank_real_model_marks_verified() {
        // Uses the user's real base Whisper model + a real recorded wake clip
        // when present (skips cleanly on CI/other machines).
        let real =
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share/xyrion");
        let model = real.join("models/ggml-base-q5_1.bin");
        if !model.is_file() {
            eprintln!("skip: real whisper base model not present");
            return;
        }
        let sessions = real.join("wake-training");
        let mut clips: Vec<PathBuf> = Vec::new();
        if let Ok(rd) = fs::read_dir(&sessions) {
            let mut dirs: Vec<PathBuf> = rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("2026"))
                })
                .collect();
            dirs.sort();
            for d in dirs.into_iter().rev() {
                for sub in ["pos/near", "pos"] {
                    if let Ok(files) = fs::read_dir(d.join(sub)) {
                        let mut wavs: Vec<PathBuf> = files
                            .filter_map(|e| e.ok().map(|e| e.path()))
                            .filter(|p| {
                                p.extension()
                                    .and_then(|x| x.to_str())
                                    .is_some_and(|x| x.eq_ignore_ascii_case("wav"))
                            })
                            .collect();
                        wavs.sort();
                        clips.extend(wavs.into_iter().take(3));
                    }
                }
                if clips.len() >= 3 {
                    break;
                }
            }
        }
        if clips.is_empty() {
            eprintln!("skip: no recorded positive clip available");
            return;
        }
        let mut verified_one: Option<(PathBuf, Value)> = None;
        for (idx, clip) in clips.iter().enumerate() {
            let p = temp_paths(&format!("nearmissreal{idx}"));
            fs::create_dir_all(&p.data_dir).unwrap();
            let real_models = real.join("models");
            #[cfg(unix)]
            std::os::unix::fs::symlink(&real_models, p.data_dir.join("models")).unwrap();
            let bank = crate::voice::wake_near_miss_dir(&p);
            fs::create_dir_all(&bank).unwrap();
            let wav = bank.join("miss-real.wav");
            fs::copy(clip, &wav).unwrap();
            let meta = bank.join("miss-real.json");
            fs::write(&meta, r#"{"kind":"miss","phrase":"Hei Xyrion"}"#).unwrap();
            let (checked, verified, failed) = verify_near_miss_bank(&p, "Hei Xyrion");
            let value: Value = serde_json::from_str(&fs::read_to_string(&meta).unwrap()).unwrap();
            let ok = checked == 1
                && failed == 0
                && verified == 1
                && value["verified"] == Value::Bool(true)
                && value["verified_by"] == Value::from("retrain")
                && value["verify_text"].as_str().is_some_and(|t| !t.is_empty());
            if ok {
                verified_one = Some((clip.clone(), value));
            }
            let _ = fs::remove_dir_all(&p.data_dir);
            if verified_one.is_some() {
                break;
            }
        }
        let (clip, v) = verified_one
            .expect("at least one recorded positive wake clip should verify with the real model");
        eprintln!("verified wake clip: {}", clip.display());
        assert_eq!(v["verified"], Value::Bool(true));
        assert_eq!(v["verified_by"], Value::from("retrain"));
        assert!(v["verify_text"].as_str().is_some_and(|t| !t.is_empty()));
    }
    #[test]
    fn latest_training_session_picks_newest_complete_session() {
        let p = temp_paths("quick-session");
        let root = training_root(&p);
        for name in ["20260101-000000", "20260102-000000"] {
            fs::create_dir_all(root.join(name).join("pos")).unwrap();
            fs::create_dir_all(root.join(name).join("neg")).unwrap();
        }
        // Newer directory without neg/ is incomplete and must be ignored.
        fs::create_dir_all(root.join("20260103-000000").join("pos")).unwrap();
        assert_eq!(
            latest_training_session(&p),
            Some(root.join("20260102-000000"))
        );
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn model_backup_restores_on_drop_and_commits_on_success() {
        let p = temp_paths("quick-backup");
        let dir = model_dir(&p);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("model.json"), "old-model").unwrap();
        fs::write(dir.join("metrics.json"), "old-metrics").unwrap();
        {
            let _backup = ModelBackup::create(&p).unwrap().expect("backup");
            fs::write(dir.join("model.json"), "new-model").unwrap();
            fs::write(dir.join("metrics.json"), "new-metrics").unwrap();
        }
        assert_eq!(
            fs::read_to_string(dir.join("model.json")).unwrap(),
            "old-model"
        );
        assert_eq!(
            fs::read_to_string(dir.join("metrics.json")).unwrap(),
            "old-metrics"
        );
        {
            let backup = ModelBackup::create(&p).unwrap().expect("backup");
            fs::write(dir.join("model.json"), "kept-model").unwrap();
            fs::write(dir.join("metrics.json"), "kept-metrics").unwrap();
            backup.commit();
        }
        assert_eq!(
            fs::read_to_string(dir.join("model.json")).unwrap(),
            "kept-model"
        );
        assert!(!dir.join("model.json.bak").exists());
        let _ = fs::remove_dir_all(&p.data_dir);
    }

    #[test]
    fn quick_retrain_requires_existing_model() {
        let p = temp_paths("quick-no-model");
        let shared = crate::state::new_shared(crate::config::Config::default());
        let cancel = Arc::new(AtomicBool::new(false));
        let err = start_quick_retrain(shared, p.clone(), cancel).unwrap_err();
        assert!(err.contains("model wake pribadi"), "err={err}");
        let _ = fs::remove_dir_all(&p.data_dir);
    }
}
