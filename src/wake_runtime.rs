//! CLI/IPC helpers for wake capture diagnostics (W4/W5): `xyrion wake wrong`,
//! `xyrion wake miss`, `xyrion wake log [n]`, `xyrion wake test <wav>`,
//! `xyrion wake status`. Routed from `src/ipc.rs`; runs on the IPC handler
//! thread (never blocks the UI beyond the short `wake test` timeout).
use crate::config::AppPaths;
use crate::state::{BackendTx, Shared, WakeSaveRequest};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Hard timeout for `wake test <wav>` (helper model load + one clip).
const WAKE_TEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Handle an IPC line starting with `wake ` (or exactly `wake`).
///
/// Resolves the app paths from the environment (`XYRION_DATA_DIR`, like the
/// rest of the CLI); the data dir is only read for `status`/`log`/`test`, and
/// `wrong`/`miss` only enqueue a request on the shared state.
pub fn ipc_command(line: &str, shared: &Shared, tx: &BackendTx) -> Result<String, String> {
    let paths = AppPaths::discover();
    ipc_command_with_paths(line, shared, tx, &paths)
}

/// Testable core of [`ipc_command`] with explicit paths (no process-global env
/// dependency).
pub(crate) fn ipc_command_with_paths(
    line: &str,
    shared: &Shared,
    tx: &BackendTx,
    paths: &AppPaths,
) -> Result<String, String> {
    let _ = tx;
    let rest = line.trim().strip_prefix("wake").unwrap_or("").trim();
    if rest.is_empty() {
        return status_text(shared, paths);
    }
    let mut parts = rest.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").trim();
    let arg = parts.next().unwrap_or("").trim();
    match cmd {
        "status" => status_text(shared, paths),
        "log" => {
            let n = if arg.is_empty() {
                20usize
            } else {
                arg.split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or_else(|| format!("angka baris tidak valid: \"{arg}\" (pakai: wake log [n])"))?
            };
            Ok(log_text(paths, n))
        }
        "wrong" => {
            queue_save_request(shared, "wrong", arg);
            Ok("ok: permintaan simpan klip salah deteksi dikirim".into())
        }
        "miss" => {
            queue_save_request(shared, "miss", arg);
            Ok("ok: permintaan simpan klip panggilan terlewat dikirim".into())
        }
        "test" => {
            if arg.is_empty() {
                return Err("pakai: wake test <wav>".into());
            }
            test_wav(paths, shared, arg)
        }
        other => Err(format!(
            "perintah wake tidak dikenal: \"{other}\" (pakai: status | log [n] | test <wav> | wrong [catatan] | miss [catatan])"
        )),
    }
}

/// Enqueue a one-shot ring-buffer save request; the wake listener consumes it
/// on its next loop iteration (idle or not) and writes the clip + metadata.
fn queue_save_request(shared: &Shared, kind: &str, note: &str) {
    let kind = kind.to_string();
    let note = note.trim().to_string();
    crate::state::with_shared(shared, |s| {
        s.wake_save_request = Some(WakeSaveRequest {
            kind,
            note,
            at: Instant::now(),
            out_path: String::new(),
        });
    });
}

fn count_wavs(dir: &Path) -> u32 {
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

fn opt_num(v: Option<f64>) -> String {
    match v {
        Some(x) if x.is_finite() => format!("{x:.3}"),
        _ => "-".into(),
    }
}

/// `xyrion wake status` — model/metrics/gate/bank/state/log summary.
fn status_text(shared: &Shared, paths: &AppPaths) -> Result<String, String> {
    let mut out: Vec<String> = Vec::new();
    let (enabled, engine, verify, verify_model, state_name, paused_left, suppressed_left) = {
        let s = shared.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let paused = s
            .wake_paused_until
            .and_then(|t| t.checked_duration_since(now))
            .map(|d| d.as_secs().max(1));
        let suppressed = s
            .wake_custom_suppressed_until
            .and_then(|t| t.checked_duration_since(now))
            .map(|d| d.as_secs().max(1));
        (
            s.config.audio.wake_enabled,
            s.config.audio.wake_engine.clone(),
            s.config.audio.wake_verify.clone(),
            s.config.audio.wake_verify_model.clone(),
            match s.state {
                crate::state::AssistantState::Idle => "idle",
                crate::state::AssistantState::Listening => "listening",
                crate::state::AssistantState::Thinking => "thinking",
                crate::state::AssistantState::Speaking => "speaking",
                crate::state::AssistantState::Executing => "executing",
                crate::state::AssistantState::Booting => "booting",
                crate::state::AssistantState::AwaitingConfirm => "awaiting_confirm",
                crate::state::AssistantState::AwaitingInput => "awaiting_input",
                crate::state::AssistantState::Error => "error",
                crate::state::AssistantState::Offline => "offline",
            },
            paused,
            suppressed,
        )
    };
    out.push(format!(
        "Wake: {} (engine={}, verifikasi={}, model verifikasi={})",
        if enabled { "aktif" } else { "nonaktif" },
        if engine.trim().is_empty() {
            "auto"
        } else {
            engine.trim()
        },
        if verify.trim().is_empty() {
            "strict"
        } else {
            verify.trim()
        },
        if verify_model.trim().is_empty() {
            "base"
        } else {
            verify_model.trim()
        },
    ));
    out.push(format!(
        "Status: {state_name} · wake dijeda: {} · model pribadi dijeda: {}",
        paused_left
            .map(|s| format!("ya ({s} dtk lagi)"))
            .unwrap_or_else(|| "tidak".into()),
        suppressed_left
            .map(|s| format!("ya ({s} dtk lagi)"))
            .unwrap_or_else(|| "tidak".into()),
    ));
    // Model + metrics.
    let info = crate::wake_train::load_model_info(paths);
    let raw_model: Option<Value> = fs::read_to_string(crate::wake_train::model_file(paths))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok());
    match &info {
        Some(m) => {
            out.push(format!(
                "Model: ada — frasa \"{}\", dilatih {}",
                m.phrase,
                if m.trained_at.is_empty() {
                    "-"
                } else {
                    &m.trained_at
                }
            ));
            let recall = match (m.pos_hits, m.pos_total) {
                (Some(h), Some(t)) => format!("{h}/{t}"),
                _ => "-".into(),
            };
            let far = match (m.far_hits, m.far_total) {
                (Some(h), Some(t)) => format!("{h}/{t}"),
                _ => "-".into(),
            };
            let fp = match (m.false_positives, m.neg_total) {
                (Some(f), Some(t)) => format!("{f}/{t}"),
                _ => "-".into(),
            };
            out.push(format!(
                "  recall {recall} · jauh {far} · FP {fp} · threshold {:.2}",
                m.threshold
            ));
            out.push(format!(
                "  gate: {} · fan_raw_max {} · fan_raw_max_aug {}",
                match m.gate_on {
                    Some(true) => "ON",
                    Some(false) => "OFF",
                    None => "-",
                },
                opt_num(m.fan_raw_max.map(|x| x as f64)),
                opt_num(m.fan_raw_max_aug.map(|x| x as f64)),
            ));
        }
        None => {
            out.push(format!(
                "Model: belum ada ({})",
                crate::wake_train::model_file(paths).display()
            ));
        }
    }
    if let Some(m) = &raw_model {
        let media = m.get("media_raw_max").and_then(|x| x.as_f64());
        let hard = m.get("hard_neg_raw_max").and_then(|x| x.as_f64());
        if media.is_some() || hard.is_some() {
            out.push(format!(
                "  media_raw_max {} · hard_neg_raw_max {}",
                opt_num(media),
                opt_num(hard)
            ));
        }
    }
    let hard_n = info
        .as_ref()
        .map(|m| m.hard_neg_count)
        .unwrap_or_else(|| count_wavs(&crate::voice::wake_hard_negatives_dir(paths)));
    let miss_n = info
        .as_ref()
        .map(|m| m.near_miss_count)
        .unwrap_or_else(|| count_wavs(&crate::voice::wake_near_miss_dir(paths)));
    out.push(format!(
        "Bank: hard-negatives {hard_n} klip ({}) · near-miss {miss_n} klip ({})",
        crate::voice::wake_hard_negatives_dir(paths).display(),
        crate::voice::wake_near_miss_dir(paths).display()
    ));
    // Last few events.
    let log_path = crate::voice::wake_log_file(paths);
    let tail = crate::voice::tail_wake_log(paths, 5);
    if tail.is_empty() {
        out.push(format!("Log: belum ada ({})", log_path.display()));
    } else {
        out.push(format!("Log terakhir ({}):", log_path.display()));
        for line in tail {
            out.push(format!("  {}", summarize_log_line(&line)));
        }
    }
    Ok(out.join("\n"))
}

/// `xyrion wake log [n]` — compact tail of `logs/wake.jsonl`.
fn log_text(paths: &AppPaths, n: usize) -> String {
    let n = n.clamp(1, 500);
    let lines = crate::voice::tail_wake_log(paths, n);
    if lines.is_empty() {
        return format!(
            "Belum ada log wake ({})",
            crate::voice::wake_log_file(paths).display()
        );
    }
    lines
        .iter()
        .map(|l| summarize_log_line(l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn fmt_num(v: Option<f64>) -> String {
    match v {
        Some(x) if x.is_finite() => {
            if x.fract() == 0.0 {
                format!("{}", x as i64)
            } else {
                format!("{x:.3}")
            }
        }
        _ => "-".into(),
    }
}

/// One-line human summary of a `wake.jsonl` event (falls back to the raw line
/// for unknown/corrupt entries).
fn summarize_log_line(line: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return line.trim().to_string();
    };
    let at = v
        .get("at")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let event = v.get("event").and_then(|x| x.as_str()).unwrap_or("?");
    let s = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .map(|x| x.to_string())
            .unwrap_or_else(|| "-".into())
    };
    let n = |k: &str| v.get(k).and_then(|x| x.as_f64());
    let b = |k: &str| v.get(k).and_then(|x| x.as_bool());
    let body = match event {
        "detected" => format!(
            "engine={} score={} rms={} gate={} bypass={}",
            s("engine"),
            fmt_num(n("score")),
            fmt_num(n("rms")),
            b("gate")
                .map(|x| x.to_string())
                .unwrap_or_else(|| "-".into()),
            b("bypass")
                .map(|x| x.to_string())
                .unwrap_or_else(|| "-".into()),
        ),
        "verification" => format!(
            "accepted={} mode={} reason={} cmd=\"{}\" pre=\"{}\" ms={} model={}",
            b("accepted")
                .map(|x| x.to_string())
                .unwrap_or_else(|| "-".into()),
            s("mode"),
            s("reason"),
            truncate_line(&s("cmd"), 60),
            truncate_line(&s("pre"), 80),
            fmt_num(n("ms")),
            s("model"),
        ),
        "verify_error" => format!(
            "mode={} error=\"{}\" ms={}",
            s("mode"),
            truncate_line(&s("error"), 100),
            fmt_num(n("ms")),
        ),
        "saved_wrong" | "saved_miss" | "saved_false_neg" => {
            format!(
                "file={} note=\"{}\"",
                s("file"),
                truncate_line(&s("note"), 40)
            )
        }
        "save_error" | "preroll_error" | "preroll_meta_error" | "preroll_read_error" => {
            format!("error=\"{}\"", truncate_line(&s("error"), 100))
        }
        "saved_skipped" => format!("reason={} kind={}", s("reason"), s("kind")),
        _ => line.trim().to_string(),
    };
    if at.is_empty() {
        format!("{event}: {body}")
    } else {
        format!("{at} {event}: {body}")
    }
}

fn truncate_line(s: &str, max: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let mut out: String = t.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Parse `wake_custom.py --test-wav` stdout: `WAV <path> <count> <labels>` and
/// `SCORE <max>`. The path may contain spaces and is echoed exactly as passed,
/// so it is matched against `given` first; an empty labels field (no detections)
/// leaves only `<path> <count>` tokens. Falls back to matching the trailing
/// `<count> <labels>` tokens when the helper normalised the path.
fn parse_test_wav_output(stdout: &str, given: &Path) -> Option<(u32, String, Option<f64>)> {
    let given_str = given.display().to_string();
    let mut count: Option<u32> = None;
    let mut labels = String::new();
    let mut score: Option<f64> = None;
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("WAV ") {
            let mut parsed = None;
            if let Some(after) = rest.strip_prefix(given_str.as_str()) {
                let mut toks = after.split_whitespace();
                if let Some(c) = toks.next().and_then(|t| t.parse::<u32>().ok()) {
                    parsed = Some((c, toks.next().unwrap_or("").to_string()));
                }
            }
            if parsed.is_none() {
                let toks: Vec<&str> = rest.split_whitespace().collect();
                if toks.len() >= 2 {
                    if let Ok(c) = toks[toks.len() - 2].parse::<u32>() {
                        parsed = Some((c, toks[toks.len() - 1].to_string()));
                    } else if let Ok(c) = toks[toks.len() - 1].parse::<u32>() {
                        // `<path> <count>` with an empty labels field.
                        parsed = Some((c, String::new()));
                    }
                }
            }
            if let Some((c, l)) = parsed {
                count = Some(c);
                labels = l;
            }
        } else if let Some(rest) = line.strip_prefix("SCORE ") {
            score = rest.trim().parse::<f64>().ok();
        }
    }
    count.map(|c| (c, labels, score))
}

/// Find the Python interpreter for `wake test`: the wake venv when present,
/// else `python3`.
fn wake_test_python(paths: &AppPaths) -> Result<PathBuf, String> {
    if let Ok(raw) = std::env::var("XYRION_WAKE_PYTHON") {
        let p = crate::config::expand_tilde(raw.trim());
        if p.is_file() {
            return Ok(p);
        }
    }
    let venv = paths.wake_venv_python();
    if venv.is_file() {
        return Ok(venv);
    }
    let python3 = PathBuf::from("python3");
    Ok(python3)
}

/// `xyrion wake test <wav>` — replay a WAV through the custom-model helper
/// (`wake_custom.py --test-wav`) and summarise the max score + detections.
fn test_wav(paths: &AppPaths, _shared: &Shared, wav: &str) -> Result<String, String> {
    let wav_path = crate::config::expand_tilde(wav.trim());
    if !wav_path.is_file() {
        return Err(format!("file WAV tidak ditemukan: {}", wav_path.display()));
    }
    let python = wake_test_python(paths)?;
    let scripts = crate::wake_train::materialize_scripts(paths)?;
    let script = scripts.join("wake_custom.py");
    let model_dir = crate::wake_train::model_dir(paths);
    if !crate::wake_train::model_file(paths).is_file() {
        return Err(format!(
            "model wake custom belum ada di {} — latih dulu di Settings → Voice & wake",
            model_dir.display()
        ));
    }
    let feature_dir = crate::wake_train::feature_dir(paths);
    let mut cmd = Command::new(&python);
    cmd.arg(&script)
        .arg("--test-wav")
        .arg(&wav_path)
        .arg("--model-dir")
        .arg(&model_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PYTHONUNBUFFERED", "1");
    if feature_dir.is_dir() {
        cmd.arg("--feature-dir").arg(&feature_dir);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("gagal menjalankan helper wake ({}): {e}", python.display()))?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let deadline = Instant::now() + WAKE_TEST_TIMEOUT;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break None,
        }
    };
    // Read whatever the helper wrote (pipes are closed once the child exits or
    // is killed).
    let mut stdout = String::new();
    if let Some(p) = stdout_pipe.as_mut() {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(p, &mut buf);
        stdout = String::from_utf8_lossy(&buf).into_owned();
    }
    let mut stderr = String::new();
    if let Some(p) = stderr_pipe.as_mut() {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(p, &mut buf);
        stderr = String::from_utf8_lossy(&buf).into_owned();
    }
    if timed_out {
        return Err(format!(
            "wake test timeout setelah {} dtk (helper terlalu lama memuat model?)",
            WAKE_TEST_TIMEOUT.as_secs()
        ));
    }
    let ok = status.map(|s| s.success()).unwrap_or(false);
    if !ok {
        let tail = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("helper wake gagal tanpa pesan")
            .trim()
            .to_string();
        return Err(format!("wake test gagal: {tail}"));
    }
    // Parse `WAV <path> <count> <labels>` + `SCORE <max>`.
    let Some((count, labels, score)) = parse_test_wav_output(&stdout, &wav_path) else {
        return Err(format!(
            "output helper wake tidak dikenali: {}",
            truncate_line(&stdout.replace('\n', " | "), 160)
        ));
    };
    let threshold = crate::wake_train::load_model_info(paths)
        .map(|m| m.threshold)
        .unwrap_or(0.5);
    let mut out = vec![
        format!("wake test: {}", wav_path.display()),
        format!("  score maksimum: {}", fmt_num(score)),
        format!(
            "  deteksi: {} ({})",
            count,
            if labels.trim().is_empty() {
                "-"
            } else {
                labels.trim()
            }
        ),
        format!("  threshold model: {threshold:.2}"),
        format!(
            "  hasil: {}",
            if count > 0 {
                "WAKE terdeteksi (policy model+gate)"
            } else {
                "tidak ada deteksi"
            }
        ),
    ];
    if !stderr.trim().is_empty() {
        let last = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        if !last.is_empty() {
            out.push(format!("  catatan helper: {}", truncate_line(last, 140)));
        }
    }
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::{new_shared, BackendMsg};
    use std::sync::mpsc;

    fn temp_paths(tag: &str) -> AppPaths {
        let base = std::env::temp_dir().join(format!(
            "xyrion-wakeruntime-{tag}-{}-{}",
            std::process::id(),
            chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        AppPaths {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            socket_path: base.join("xyrion.sock"),
        }
    }

    fn shared_with_model(threshold: f32, phrase: &str) -> Shared {
        let mut cfg = Config::default();
        cfg.audio.wake_verify = "strict".into();
        cfg.audio.wake_verify_model = "base".into();
        cfg.audio.wake_threshold = threshold;
        cfg.audio.wake_phrase = phrase.to_string();
        new_shared(cfg)
    }

    #[test]
    fn wrong_and_miss_queue_save_requests_with_note() {
        let paths = temp_paths("queue");
        let shared = shared_with_model(0.5, "Hei Xyrion");
        let (tx, _rx) = mpsc::channel::<BackendMsg>();
        let out = ipc_command_with_paths("wake wrong \"video youtube 2\"", &shared, &tx, &paths)
            .expect("wrong");
        assert!(out.starts_with("ok:"), "out={out}");
        assert!(out.contains("salah deteksi"));
        let req = {
            let s = shared.lock().unwrap();
            s.wake_save_request.clone().expect("request queued")
        };
        assert_eq!(req.kind, "wrong");
        assert_eq!(req.note, "\"video youtube 2\"");

        let out =
            ipc_command_with_paths("wake miss panggilan jauh", &shared, &tx, &paths).expect("miss");
        assert!(out.contains("panggilan terlewat"));
        let req = {
            let s = shared.lock().unwrap();
            s.wake_save_request.clone().expect("request queued")
        };
        assert_eq!(req.kind, "miss");
        assert_eq!(req.note, "panggilan jauh");
        let _ = fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn bare_wake_and_status_show_model_gate_and_counts() {
        let paths = temp_paths("status");
        let shared = shared_with_model(0.42, "Hei Xyrion");
        let (tx, _rx) = mpsc::channel::<BackendMsg>();
        // Write a model.json + bank clips + log lines into the temp data dir.
        let model_dir = crate::wake_train::model_dir(&paths);
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(
            model_dir.join("model.json"),
            r#"{
                "phrase": "Hei Xyrion",
                "trained_at": "2026-12-21 05:44:00",
                "threshold": 0.8,
                "noise_gate": true,
                "fan_raw_max": 0.253,
                "fan_raw_max_aug": 0.501,
                "media_raw_max": 0.22,
                "hard_neg_raw_max": 0.31,
                "metrics": {
                    "recall": 1.0, "pos_hits": 5, "pos_total": 5,
                    "false_positives": 0, "neg_total": 2,
                    "far_hits": 3, "far_total": 3,
                    "fan_raw_max": 0.253, "fan_raw_max_aug": 0.501
                }
            }"#,
        )
        .unwrap();
        let hard = crate::voice::wake_hard_negatives_dir(&paths);
        fs::create_dir_all(&hard).unwrap();
        fs::write(hard.join("wrong-1.wav"), b"x").unwrap();
        fs::write(hard.join("false-2.wav"), b"x").unwrap();
        let miss = crate::voice::wake_near_miss_dir(&paths);
        fs::create_dir_all(&miss).unwrap();
        fs::write(miss.join("miss-1.wav"), b"x").unwrap();
        crate::voice::log_wake_event(
            &paths,
            serde_json::json!({"event": "detected", "engine": "custom", "score": 0.83, "rms": 0.04, "gate": true, "bypass": false}),
        );
        crate::voice::log_wake_event(
            &paths,
            serde_json::json!({"event": "verification", "accepted": false, "mode": "strict", "reason": "verify_no_phrase", "cmd": "Terima kasih telah menonton", "pre": "Terima kasih", "ms": 420, "model": "base"}),
        );

        let text = ipc_command_with_paths("wake", &shared, &tx, &paths).expect("status");
        assert!(text.contains("Wake: aktif"), "{text}");
        assert!(text.contains("verifikasi=strict"), "{text}");
        assert!(text.contains("model verifikasi=base"), "{text}");
        assert!(text.contains("Model: ada"), "{text}");
        assert!(
            text.contains("Frasa") || text.contains("frasa \"Hei Xyrion\""),
            "{text}"
        );
        assert!(text.contains("recall 5/5"), "{text}");
        assert!(text.contains("jauh 3/3"), "{text}");
        assert!(text.contains("threshold 0.80"), "{text}");
        assert!(text.contains("gate: ON"), "{text}");
        assert!(text.contains("fan_raw_max 0.253"), "{text}");
        assert!(text.contains("fan_raw_max_aug 0.501"), "{text}");
        assert!(text.contains("media_raw_max 0.220"), "{text}");
        assert!(text.contains("hard-negatives 2 klip"), "{text}");
        assert!(text.contains("near-miss 1 klip"), "{text}");
        assert!(text.contains("detected: engine=custom"), "{text}");
        assert!(text.contains("verify_no_phrase"), "{text}");
        assert!(text.contains("wake dijeda: tidak"), "{text}");

        let text = ipc_command_with_paths("wake status", &shared, &tx, &paths).expect("status2");
        assert!(text.contains("Wake: aktif"), "{text}");
        let _ = fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn status_without_model_reports_missing() {
        let paths = temp_paths("nomodel");
        let shared = shared_with_model(0.5, "Hei Xyrion");
        let (tx, _rx) = mpsc::channel::<BackendMsg>();
        let text = ipc_command_with_paths("wake status", &shared, &tx, &paths).expect("status");
        assert!(text.contains("Model: belum ada"), "{text}");
        assert!(text.contains("hard-negatives 0 klip"), "{text}");
        assert!(text.contains("Log: belum ada"), "{text}");
        let _ = fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn log_returns_compact_tail_and_respects_n() {
        let paths = temp_paths("log");
        let shared = shared_with_model(0.5, "Hei Xyrion");
        let (tx, _rx) = mpsc::channel::<BackendMsg>();
        for i in 0..5 {
            crate::voice::log_wake_event(
                &paths,
                serde_json::json!({
                    "event": "detected", "engine": "custom",
                    "score": 0.80 + i as f64 * 0.01, "rms": 0.03, "gate": true, "bypass": false
                }),
            );
        }
        crate::voice::log_wake_event(
            &paths,
            serde_json::json!({"event": "saved_wrong", "file": "/tmp/wrong-1.wav", "note": "youtube"}),
        );
        let text = ipc_command_with_paths("wake log", &shared, &tx, &paths).expect("log");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 6, "{text}");
        assert!(
            lines[0].contains("detected: engine=custom score=0.800"),
            "{text}"
        );
        assert!(
            lines[5].contains("saved_wrong: file=/tmp/wrong-1.wav"),
            "{text}"
        );

        let text = ipc_command_with_paths("wake log 2", &shared, &tx, &paths).expect("log2");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(
            lines[0].contains("detected: engine=custom score=0.840"),
            "{text}"
        );
        assert!(lines[1].contains("saved_wrong"), "{text}");

        assert!(ipc_command_with_paths("wake log abc", &shared, &tx, &paths).is_err());
        let _ = fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn unknown_and_malformed_commands_return_clear_errors() {
        let paths = temp_paths("errors");
        let shared = shared_with_model(0.5, "Hei Xyrion");
        let (tx, _rx) = mpsc::channel::<BackendMsg>();
        let err = ipc_command_with_paths("wake bogus", &shared, &tx, &paths).unwrap_err();
        assert!(err.contains("tidak dikenal"), "{err}");
        let err = ipc_command_with_paths("wake test", &shared, &tx, &paths).unwrap_err();
        assert!(err.contains("pakai: wake test"), "{err}");
        let err = ipc_command_with_paths(
            "wake test /tmp/definitely-not-here-xyz.wav",
            &shared,
            &tx,
            &paths,
        )
        .unwrap_err();
        assert!(err.contains("tidak ditemukan"), "{err}");
        let _ = fs::remove_dir_all(&paths.data_dir);
    }

    #[test]
    fn parse_test_wav_output_handles_empty_labels_spaces_and_score() {
        // Real helper output on a gated-out fan clip: empty labels field.
        let out = "WAV /tmp/wake-debug/fan25.wav 0 \nSCORE 0.985439\n";
        let (c, l, sc) = parse_test_wav_output(out, Path::new("/tmp/wake-debug/fan25.wav"))
            .expect("gate-blocked output");
        assert_eq!(c, 0);
        assert_eq!(l, "");
        assert!((sc.unwrap() - 0.985439).abs() < 1e-6);

        let out = "WAV /tmp/x.wav 1 WAKE\nSCORE 0.812000\n";
        let (c, l, sc) = parse_test_wav_output(out, Path::new("/tmp/x.wav")).unwrap();
        assert_eq!(c, 1);
        assert_eq!(l, "WAKE");
        assert!((sc.unwrap() - 0.812).abs() < 1e-6);

        // Path containing spaces is echoed verbatim; matched against `given`.
        let out = "WAV /tmp/my clip.wav 2 WAKE,WAKE\nSCORE 0.900000\n";
        let (c, l, _) = parse_test_wav_output(out, Path::new("/tmp/my clip.wav")).unwrap();
        assert_eq!(c, 2);
        assert_eq!(l, "WAKE,WAKE");

        // Helper normalised the path -> trailing-token fallback still works.
        let out = "WAV /tmp/./x.wav 3 WAKE\nSCORE 0.5\n";
        let (c, l, _) = parse_test_wav_output(out, Path::new("/tmp/x.wav")).unwrap();
        assert_eq!(c, 3);
        assert_eq!(l, "WAKE");
        let out = "WAV /tmp/./x.wav 0 \nSCORE 0.1\n";
        let (c, l, sc) = parse_test_wav_output(out, Path::new("/tmp/x.wav")).unwrap();
        assert_eq!(c, 0);
        assert_eq!(l, "");
        assert!((sc.unwrap() - 0.1).abs() < 1e-6);

        assert!(parse_test_wav_output("READY\n", Path::new("/tmp/x.wav")).is_none());
        assert!(parse_test_wav_output("", Path::new("/tmp/x.wav")).is_none());
    }

    /// Optional smoke: replays a real fan clip through the real personal model
    /// with the venv helper (read-only; the real data dir is only symlinked
    /// into a temp dir, scripts are materialised under the temp dir). Skips
    /// when the real model/clip/venv are absent (e.g. CI).
    #[test]
    fn wake_test_smoke_with_real_model_if_available() {
        let real = PathBuf::from("/home/xiryuu/.local/share/xyrion");
        let wav = PathBuf::from("/tmp/wake-debug/fan25.wav");
        if !real.join("models/wake-custom/model.json").is_file()
            || !real.join("models/wake-oww/melspectrogram.onnx").is_file()
            || !real.join("wake-venv/bin/python").is_file()
            || !wav.is_file()
        {
            eprintln!("wake test smoke skipped: real model/fan clip/venv not present");
            return;
        }
        let paths = temp_paths("smoke");
        fs::create_dir_all(&paths.data_dir).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(real.join("models"), paths.data_dir.join("models")).unwrap();
            std::os::unix::fs::symlink(real.join("wake-venv"), paths.data_dir.join("wake-venv"))
                .unwrap();
        }
        let shared = shared_with_model(0.5, "Hei Xyrion");
        let (tx, _rx) = mpsc::channel::<BackendMsg>();
        let out = ipc_command_with_paths(
            &format!("wake test {}", wav.display()),
            &shared,
            &tx,
            &paths,
        )
        .expect("wake test should run the helper");
        assert!(out.contains("score maksimum:"), "{out}");
        assert!(out.contains("deteksi:"), "{out}");
        assert!(out.contains("threshold model:"), "{out}");
        assert!(out.contains("hasil:"), "{out}");
        eprintln!("wake test smoke output:\n{out}");
        let _ = fs::remove_dir_all(&paths.data_dir);
    }
}
