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

/// Positive clips: 24 near the laptop + 12 at the user's usual calling
/// distance ("far"/standing) so the model learns both levels, not just a
/// close-to-the-mic voice.
pub const POS_TARGET: u32 = 36;
/// Number of near-laptop positive clips; the remaining `POS_TARGET - POS_NEAR`
/// clips are recorded standing/far.
pub const POS_NEAR: u32 = 24;
const POS_CLIP_MS: u64 = 2000;
const POS_GAP_MS: u64 = 900;
pub const NEG_TARGET_MS: u32 = 25_000;
const NEG_CHUNK_MS: u64 = 5000;
const NEG_CHUNKS: u32 = 5;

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
    })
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
        t.message = "Pelatihan dibatalkan.".to_string();
    });
}

fn read_metrics(path: &Path) -> Option<WakeTrainMetrics> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let f = |k: &str| v.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0);
    let u = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    Some(WakeTrainMetrics {
        phrase: s("phrase"),
        trained_at: s("trained_at"),
        recall: f("recall") as f32,
        pos_hits: u("pos_hits"),
        pos_total: u("pos_total"),
        false_positives: u("false_positives"),
        neg_total: u("neg_total"),
        threshold: f("threshold") as f32,
        synthetic_pos: u("synthetic_pos"),
        synthetic_neg: u("synthetic_neg"),
        train_seconds: f("train_seconds") as f32,
        model_path: s("model_path"),
    })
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
            message: "Menyiapkan pelatihan…".into(),
            phrase: phrase.clone(),
            pos_done: 0,
            pos_target: POS_TARGET,
            pos_far_from: POS_NEAR + 1,
            neg_done_ms: 0,
            neg_target_ms: NEG_TARGET_MS,
            progress: 0.0,
            error: None,
            result: None,
            model: s.wake_train.model.clone(),
        };
    });
    let thread_shared = shared.clone();
    let spawned = std::thread::Builder::new()
        .name("xyrion-wake-train".into())
        .spawn(move || run_training(thread_shared, paths, phrase, synthetic, cancel));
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

fn run_training(
    shared: Shared,
    paths: AppPaths,
    phrase: String,
    synthetic: bool,
    cancel: Arc<AtomicBool>,
) {
    let started = Instant::now();
    let cfg_audio = crate::state::with_shared(&shared, |s| s.config.audio.clone());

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

    // 2) Session directory.
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut session = training_root(&paths).join(&ts);
    let mut n = 1;
    while session.exists() {
        session = training_root(&paths).join(format!("{ts}-{n}"));
        n += 1;
    }
    let pos_dir = session.join("pos");
    let neg_dir = session.join("neg");
    if let Err(e) = fs::create_dir_all(&pos_dir).and_then(|_| fs::create_dir_all(&neg_dir)) {
        fail_training(&shared, &format!("gagal membuat folder sesi: {e}"));
        return;
    }

    // Give the wake listener time to drop its microphone stream (it backs off
    // as soon as `wake_train.active` is set).
    sleep_cancel(400, &cancel);

    // 3) Record positive clips: 24 near the laptop, then 12 far/standing.
    update(&shared, |t| {
        t.stage = "recording_pos".into();
        t.pos_target = POS_TARGET;
        t.pos_far_from = POS_NEAR + 1;
        t.pos_done = 0;
        t.message = format!(
            "Bersiap… {} klip dekat laptop, lalu {} klip jauh/berdiri — siapkan mengucapkan \"{phrase}\"",
            POS_NEAR,
            POS_TARGET - POS_NEAR
        );
        t.progress = 0.03;
    });
    sleep_cancel(1200, &cancel);
    let mut silent = 0u32;
    for i in 1..=POS_TARGET {
        if cancel.load(Ordering::SeqCst) {
            cancel_training_state(&shared);
            return;
        }
        update(&shared, |t| {
            t.pos_done = i - 1;
            t.message = if i <= POS_NEAR {
                format!("REKAM {i}/{POS_TARGET} — ucapkan \"{phrase}\" sekarang (dekat laptop)")
            } else {
                format!(
                    "REKAM {i}/{POS_TARGET} — JAUH: berdiri di posisi biasa memanggil, ucapkan \"{phrase}\" sekarang"
                )
            };
            t.progress = 0.03 + 0.47 * ((i - 1) as f32 / POS_TARGET as f32);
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
        let path = pos_dir.join(format!("pos_{i:02}.wav"));
        if let Err(e) = write_wav_16k(&path, &samples) {
            fail_training(&shared, &format!("gagal menyimpan rekaman: {e}"));
            return;
        }
        update(&shared, |t| {
            t.pos_done = i;
            t.progress = 0.03 + 0.47 * (i as f32 / POS_TARGET as f32);
        });
        if i < POS_TARGET {
            sleep_cancel(POS_GAP_MS, &cancel);
        }
    }
    if silent >= POS_TARGET {
        fail_training(
            &shared,
            "Tidak ada suara yang terekam. Cek mikrofon / izin mikrofon, lalu coba lagi.",
        );
        return;
    }

    // 4) Record 25 s of negatives (5 × 5 s chunks): the first 2 chunks (10 s)
    // are ambient-only (room/fan, stay silent) and are also saved under
    // `noise/` so the trainer gets pure fan/room negatives + a clean noise
    // source; the last 3 chunks (15 s) are normal speech in the user's voice.
    update(&shared, |t| {
        t.stage = "recording_neg".into();
        t.neg_target_ms = NEG_TARGET_MS;
        t.neg_done_ms = 0;
        t.message = format!(
            "Rekam negatif 0/{NEG_TARGET_MS} dtk — 10 dtk pertama: DIAM, biarkan suara ruangan/kipas terdengar (jangan ucapkan frasa wake)"
        );
        t.progress = 0.51;
    });
    sleep_cancel(500, &cancel);
    let noise_dir = session.join("noise");
    if let Err(e) = fs::create_dir_all(&noise_dir) {
        fail_training(&shared, &format!("gagal membuat folder noise: {e}"));
        return;
    }
    let mut neg_rms: Vec<f32> = Vec::with_capacity(NEG_CHUNKS as usize);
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
        let path = neg_dir.join(format!("neg_{j:02}.wav"));
        if let Err(e) = write_wav_16k(&path, &samples) {
            fail_training(&shared, &format!("gagal menyimpan rekaman negatif: {e}"));
            return;
        }
        // Keep the ambient-only chunks as pure room/fan recordings for the
        // trainer (`session/noise/*.wav`): pure-noise negatives + noise source.
        if j <= 2 {
            let noise_path = noise_dir.join(format!("room_{j:02}.wav"));
            if let Err(e) = write_wav_16k(&noise_path, &samples) {
                fail_training(&shared, &format!("gagal menyimpan rekaman ruangan: {e}"));
                return;
            }
        }
        let done = j * NEG_CHUNK_MS as u32;
        update(&shared, |t| {
            t.neg_done_ms = done;
            t.progress = 0.51 + 0.1 * (j as f32 / NEG_CHUNKS as f32);
            t.message = if j <= 2 {
                format!(
                    "Rekam negatif {done}/{NEG_TARGET_MS} dtk — DIAM dulu, biarkan suara ruangan/kipas terdengar (10 dtk pertama)…"
                )
            } else {
                format!(
                    "Rekam negatif {done}/{NEG_TARGET_MS} dtk — sekarang BICARA biasa dengan suaramu (hitung 1–10 / baca kalimat); kipas/ruangan tetap menyala…"
                )
            };
        });
    }
    // Sanity-check the recordings before spending a minute training. A muted
    // mic produces digital silence for the negatives (no fan/room noise at all),
    // and positives quieter than the background can never separate from it.
    let neg_max_rms = neg_rms.iter().copied().fold(0.0f32, f32::max);
    if neg_max_rms < 0.0003 {
        fail_training(
            &shared,
            "Rekaman negatif benar-benar hening (mikrofon mati?). Pastikan mic aktif — bicara biasa dengan suaramu sambil suara ruangan/kipas tetap terdengar selama 25 dtk, lalu coba lagi.",
        );
        return;
    }
    // 5) Trainer subprocess: synthetic TTS (optional) + features + training + eval.
    update(&shared, |t| {
        t.stage = "training".into();
        t.message = if synthetic {
            "Membuat sampel sintetis & melatih model…".into()
        } else {
            "Melatih model dari rekamanmu…".into()
        };
        t.progress = 0.62;
    });
    let model_out = model_dir(&paths);
    if let Err(e) = fs::create_dir_all(&model_out) {
        fail_training(&shared, &format!("gagal membuat folder model: {e}"));
        return;
    }
    let mut cmd = Command::new(&python);
    cmd.arg(scripts.join("wake_train.py"))
        .arg("--session-dir")
        .arg(&session)
        .arg("--out-dir")
        .arg(&model_out)
        .arg("--feature-dir")
        .arg(feature_dir(&paths))
        .arg("--phrase")
        .arg(&phrase)
        .arg("--synthetic")
        .arg(if synthetic { "auto" } else { "off" })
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
                        if !msg.is_empty() {
                            t.message = msg.to_string();
                        }
                        t.progress = (0.62 + 0.32 * (pct.clamp(0.0, 100.0) / 100.0)).min(0.94);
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
    };
    let summary = format!(
        "Model siap: recall {}/{} ({:.0}%) · false positive {}/{} · threshold {:.2} · {:.1} dtk{}",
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
        t.error = None;
        t.progress = 1.0;
        t.message = format!("{summary} · rekaman: {session_str}");
        t.result = Some(metrics.clone());
        t.model = Some(info);
    });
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
                "model: {}\nsesi: {}\nwaktu: {:.1} dtk\nsintetis: {} pos / {} neg",
                metrics.model_path,
                session_str,
                elapsed,
                metrics.synthetic_pos,
                metrics.synthetic_neg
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
}
