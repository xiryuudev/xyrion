//! Native `layar` tool (Q1/O1): screen info, window list, screenshot, OCR and
//! text search in logical screen coordinates. Used by the overlay tool for
//! anchors and directly by the LLM ("lihat layar", "cari teks …").
//!
//! niri currently does not expose absolute window positions over IPC, so
//! `windows` returns metadata + sizes; text anchors use OCR bounding boxes
//! (exact), region anchors are explicit, and window anchors are approximated
//! from the focused window's tile size (centered).

use crate::backend::tools::ToolOutcome;
use crate::backend::{truncate_exact, Worker};
use crate::config::Config;
use crate::state::ActivityKind;
use base64::Engine as _;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, serde::Serialize)]
pub struct OcrLine {
    pub text: String,
    pub conf: f32,
    /// Logical [x, y, w, h].
    pub bbox: [i32; 4],
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ScreenInfo {
    pub output: String,
    pub logical: [u32; 2],
    pub physical: [u32; 2],
    pub scale: f32,
}

fn niri_json(args: &[&str]) -> Result<Value, String> {
    let out = Command::new("niri")
        .arg("msg")
        .arg("--json")
        .args(args)
        .output()
        .map_err(|e| format!("niri: gagal menjalankan: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "niri msg {} gagal: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("niri: JSON tidak valid: {e}"))
}

/// Focused output's logical & physical dimensions (falls back to first output).
pub fn screen_info() -> Result<ScreenInfo, String> {
    let out = niri_json(&["focused-output"]).or_else(|_| {
        niri_json(&["outputs"]).map(|v| {
            v.as_object()
                .and_then(|m| m.values().next().cloned())
                .unwrap_or(Value::Null)
        })
    })?;
    let output = out
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("eDP-1")
        .to_string();
    let logical = out
        .get("logical")
        .and_then(|l| {
            let w = l.get("width")?.as_u64()? as u32;
            let h = l.get("height")?.as_u64()? as u32;
            Some([w, h])
        })
        .ok_or_else(|| "niri: output tidak punya logical size".to_string())?;
    let scale = out
        .get("logical")
        .and_then(|l| l.get("scale"))
        .and_then(|v| v.as_f64())
        .unwrap_or(1.0) as f32;
    let current = out
        .get("current_mode")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let physical = out
        .get("modes")
        .and_then(|m| m.as_array())
        .and_then(|a| a.get(current))
        .map(|m| {
            [
                m.get("width")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(logical[0] as u64) as u32,
                m.get("height")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(logical[1] as u64) as u32,
            ]
        })
        .unwrap_or(logical);
    Ok(ScreenInfo {
        output,
        logical,
        physical,
        scale,
    })
}

/// Focused window metadata for prompt context: (title, app_id). Empty fields
/// are filtered by callers; niri may omit either.
pub fn focused_window_title() -> Option<(String, String)> {
    let v = niri_json(&["focused-window"]).ok()?;
    let title = v
        .get("title")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let app_id = v
        .get("app_id")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    Some((title, app_id))
}

/// Screenshot cache directory (`~/.cache/xyrion/screenshots`).
pub fn screenshot_dir() -> PathBuf {
    let base = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            PathBuf::from(home).join(".cache")
        });
    base.join("xyrion/screenshots")
}

fn stamp() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{ms}")
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

/// Capture the screen (or focused window) to `path`. Hides the overlay while
/// capturing when `hide_overlay` is true (legacy tool path, 1.5 s hide).
pub fn capture(path: &Path, focused_window: bool, hide_overlay: bool) -> Result<(), String> {
    capture_with(
        path,
        focused_window,
        if hide_overlay { Some(1500) } else { None },
        false,
    )
}

/// v0.11 capture variant used by automatic screen context: configurable
/// overlay-hide duration and an optional visible mouse pointer.
pub fn capture_with(
    path: &Path,
    focused_window: bool,
    hide_overlay_ms: Option<u64>,
    show_pointer: bool,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let _ = std::fs::remove_file(path);
    if let Some(ms) = hide_overlay_ms {
        crate::overlay::suspend(ms);
        std::thread::sleep(Duration::from_millis(110));
    }
    let action = if focused_window {
        "screenshot-window"
    } else {
        "screenshot-screen"
    };
    let out = Command::new("niri")
        .args([
            "msg",
            "action",
            action,
            "--show-pointer",
            if show_pointer { "true" } else { "false" },
            "--path",
        ])
        .arg(path)
        .output()
        .map_err(|e| format!("niri screenshot: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "niri {action} gagal: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // niri writes the file asynchronously in some versions; wait briefly.
    for _ in 0..40 {
        if path.exists()
            && std::fs::metadata(path)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("screenshot tidak tertulis: {}", path.display()))
}

/// Run tesseract TSV on an image and return lines in **logical** coordinates.
pub fn ocr_image(path: &Path, logical: [u32; 2], lang: &str) -> Result<Vec<OcrLine>, String> {
    let lang = if lang.trim().is_empty() {
        "eng"
    } else {
        lang.trim()
    };
    let out = Command::new("tesseract")
        .arg(path)
        .arg("stdout")
        .args(["-l", lang, "--psm", "3", "tsv"])
        .output()
        .map_err(|e| format!("tesseract: gagal menjalankan: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "tesseract gagal: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let (iw, ih) = image::image_dimensions(path)
        .map_err(|e| format!("gagal membaca ukuran gambar {}: {e}", path.display()))?;
    if iw == 0 || ih == 0 {
        return Err("ukuran gambar nol".into());
    }
    let sx = logical[0] as f32 / iw as f32;
    let sy = logical[1] as f32 / ih as f32;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut groups: BTreeMap<(i32, i32, i32), (String, f32, f32, i32, i32, i32, i32)> =
        BTreeMap::new();
    for (idx, line) in text.lines().enumerate() {
        if idx == 0 {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        let level = cols[0].parse::<i32>().unwrap_or(0);
        if level != 5 {
            continue;
        }
        let word = cols[11..].join(" ").trim().to_string();
        if word.is_empty() {
            continue;
        }
        let block = cols[2].parse::<i32>().unwrap_or(0);
        let par = cols[3].parse::<i32>().unwrap_or(0);
        let line_no = cols[4].parse::<i32>().unwrap_or(0);
        let left = cols[6].parse::<i32>().unwrap_or(0);
        let top = cols[7].parse::<i32>().unwrap_or(0);
        let w = cols[8].parse::<i32>().unwrap_or(0);
        let h = cols[9].parse::<i32>().unwrap_or(0);
        let conf = cols[10].parse::<f32>().unwrap_or(-1.0);
        let e = groups.entry((block, par, line_no)).or_insert((
            String::new(),
            0.0,
            0.0,
            left,
            top,
            left + w,
            top + h,
        ));
        if !e.0.is_empty() {
            e.0.push(' ');
        }
        e.0.push_str(&word);
        if conf >= 0.0 {
            e.1 += conf;
            e.2 += 1.0;
        }
        e.3 = e.3.min(left);
        e.4 = e.4.min(top);
        e.5 = e.5.max(left + w);
        e.6 = e.6.max(top + h);
    }
    let mut lines: Vec<OcrLine> = groups
        .into_values()
        .filter(|(t, _, _, _, _, _, _)| !t.trim().is_empty())
        .map(|(t, conf_sum, conf_n, l, top, r, b)| {
            let conf = if conf_n > 0.0 {
                (conf_sum / conf_n / 100.0).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let x = (l as f32 * sx).round() as i32;
            let y = (top as f32 * sy).round() as i32;
            let x2 = (r as f32 * sx).round() as i32;
            let y2 = (b as f32 * sy).round() as i32;
            OcrLine {
                text: t,
                conf: (conf * 100.0).round() / 100.0,
                bbox: [x, y, (x2 - x).max(1), (y2 - y).max(1)],
            }
        })
        .collect();
    lines.sort_by_key(|l| (l.bbox[1], l.bbox[0]));
    Ok(lines)
}

/// Fuzzy-search OCR lines for `query`; returns (score 0..1, line) sorted best-first.
pub fn find_lines<'a>(lines: &'a [OcrLine], query: &str) -> Vec<(f32, &'a OcrLine)> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let tokens: Vec<&str> = q.split_whitespace().filter(|t| !t.is_empty()).collect();
    let mut out: Vec<(f32, &OcrLine)> = Vec::new();
    for line in lines {
        let t = line.text.to_lowercase();
        let score = if t == q {
            1.0
        } else if t.contains(&q) {
            0.95
        } else {
            let matched = tokens.iter().filter(|tok| t.contains(**tok)).count();
            if matched == 0 {
                continue;
            }
            matched as f32 / tokens.len() as f32 * 0.8
        };
        out.push((score, line));
    }
    out.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.bbox[1].cmp(&b.1.bbox[1]))
    });
    out
}

/// Resolve an overlay anchor (`{text}` / `{region:[x,y,w,h]}` / `{window}`) to
/// logical screen coordinates + optional highlight rect.
pub fn resolve_anchor(
    anchor: &Value,
) -> Result<(f32, f32, Option<[f32; 4]>, Option<String>), String> {
    if let Some(text) = anchor.get("text").and_then(|v| v.as_str()) {
        let text = text.trim();
        if text.is_empty() {
            return Err("anchor.text kosong".into());
        }
        let info = screen_info()?;
        let path = screenshot_dir().join(format!("layar-anchor-{}.png", stamp()));
        capture(&path, false, true)?;
        let lines = ocr_image(&path, info.logical, "eng")?;
        let hits = find_lines(&lines, text);
        let (score, line) = hits
            .first()
            .ok_or_else(|| format!("anchor text '{text}' tidak ditemukan di layar (OCR)"))?;
        if *score < 0.5 {
            return Err(format!(
                "anchor text '{text}' tidak cocok cukup yakin (skor {score:.2}; baris terdekat: '{}')",
                line.text
            ));
        }
        let [x, y, w, h] = line.bbox;
        return Ok((
            x as f32 + w as f32 / 2.0,
            y as f32 + h as f32 / 2.0,
            Some([x as f32, y as f32, w as f32, h as f32]),
            Some(line.text.clone()),
        ));
    }
    if let Some(region) = anchor.get("region").and_then(|v| v.as_array()) {
        if region.len() == 4 {
            let vals: Vec<f32> = region
                .iter()
                .filter_map(|v| v.as_f64().map(|f| f as f32))
                .collect();
            if vals.len() == 4 {
                return Ok((
                    vals[0] + vals[2] / 2.0,
                    vals[1] + vals[3] / 2.0,
                    Some([vals[0], vals[1], vals[2], vals[3]]),
                    None,
                ));
            }
        }
        return Err("anchor.region harus [x,y,w,h]".into());
    }
    if anchor.get("window").is_some() || anchor.get("focused").is_some() {
        // niri does not expose window positions; approximate using focused
        // window tile size centered on the logical screen.
        let info = screen_info()?;
        let fw = niri_json(&["focused-window"]).ok();
        let (w, h) = fw
            .as_ref()
            .and_then(|w| w.get("layout"))
            .map(|l| {
                let t = l.get("tile_size").and_then(|v| v.as_array());
                match t {
                    Some(a) if a.len() >= 2 => (
                        a[0].as_f64().unwrap_or(info.logical[0] as f64) as f32,
                        a[1].as_f64().unwrap_or(info.logical[1] as f64) as f32,
                    ),
                    _ => (info.logical[0] as f32, info.logical[1] as f32),
                }
            })
            .unwrap_or((info.logical[0] as f32, info.logical[1] as f32));
        let x = ((info.logical[0] as f32 - w) / 2.0).max(0.0);
        let y = ((info.logical[1] as f32 - h) / 2.0).max(0.0);
        return Ok((x + w / 2.0, y + h / 2.0, Some([x, y, w, h]), None));
    }
    Err("anchor harus berisi 'text', 'region', atau 'window'".into())
}

fn attach_image(worker: &mut Worker, path: &Path, cfg: &Config, label: &str) -> bool {
    let vision =
        cfg.active_profile().map(|p| p.vision).unwrap_or(false) || worker.live_brain_enabled();
    if !vision {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    worker
        .pending_images
        .push(crate::backend::llm::VisionAttachment {
            data_url: format!("data:image/png;base64,{b64}"),
            label: label.to_string(),
        });
    true
}

impl Worker {
    /// `layar` tool: info | windows | screenshot | ocr | find.
    pub(crate) fn tool_layar(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::System;
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("info")
            .trim()
            .to_ascii_lowercase();
        let action = if action.is_empty() {
            "info".to_string()
        } else {
            action
        };
        match action.as_str() {
            "info" => {
                let info = match screen_info() {
                    Ok(i) => i,
                    Err(e) => return ToolOutcome::err(kind, format!("layar info gagal: {e}")),
                };
                let cursor = crate::cursor::status().ok().and_then(|(c, _)| c);
                let focused = niri_json(&["focused-window"]).unwrap_or(Value::Null);
                let fw = if focused.is_null() {
                    Value::Null
                } else {
                    json!({
                        "id": focused.get("id"),
                        "title": focused.get("title"),
                        "app_id": focused.get("app_id"),
                        "workspace_id": focused.get("workspace_id"),
                        "floating": focused.get("is_floating"),
                        "tile_size": focused.get("layout").and_then(|l| l.get("tile_size")),
                    })
                };
                let overlay = {
                    let s = self.shared.lock().unwrap_or_else(|p| p.into_inner());
                    json!({
                        "running": s.overlay.running,
                        "active": s.overlay.active,
                        "mode": s.overlay.mode,
                        "title": s.overlay.title,
                        "orb_visible": s.overlay.orb_visible,
                        "orb_state": s.overlay.orb_state,
                    })
                };
                let body = json!({
                    "ok": true,
                    "screen": {"output": info.output, "logical": info.logical, "physical": info.physical, "scale": info.scale},
                    "cursor": cursor.map(|(x, y)| json!([x.round() as i32, y.round() as i32])),
                    "focused_window": fw,
                    "overlay": overlay,
                    "coords": format!("Semua koordinat overlay memakai piksel logis ({}x{}), bukan fisik; gambar screenshot berukuran fisik, jadi kali dengan logical/image_size bila mengonversi dari piksel gambar.", info.logical[0], info.logical[1]),
                });
                ToolOutcome::ok(
                    kind,
                    serde_json::to_string_pretty(&body).unwrap_or_else(|_| body.to_string()),
                    format!("layar: {}×{} logis; kursor {:?}", info.logical[0], info.logical[1], cursor),
                )
            }
            "windows" => {
                let wins = match niri_json(&["windows"]) {
                    Ok(v) => v,
                    Err(e) => return ToolOutcome::err(kind, format!("layar windows gagal: {e}")),
                };
                let list: Vec<Value> = wins
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|w| {
                                json!({
                                    "id": w.get("id"),
                                    "title": w.get("title"),
                                    "app_id": w.get("app_id"),
                                    "pid": w.get("pid"),
                                    "workspace_id": w.get("workspace_id"),
                                    "focused": w.get("is_focused"),
                                    "floating": w.get("is_floating"),
                                    "urgent": w.get("is_urgent"),
                                    "tile_size": w.get("layout").and_then(|l| l.get("tile_size")),
                                    "window_size": w.get("layout").and_then(|l| l.get("window_size")),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let out = json!({
                    "ok": true,
                    "count": list.len(),
                    "windows": list,
                    "note": "niri tidak mengekspos posisi absolut window; gunakan anchor text/OCR atau region untuk koordinat tepat.",
                });
                ToolOutcome::ok(
                    kind,
                    serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
                    format!("layar windows: {} window", list.len()),
                )
            }
            "screenshot" => {
                let focused = args
                    .get("window")
                    .map(|v| v.as_bool().unwrap_or(false) || v.as_str() == Some("focused"))
                    .unwrap_or(false);
                let info = match screen_info() {
                    Ok(i) => i,
                    Err(e) => return ToolOutcome::err(kind, format!("layar screenshot gagal: {e}")),
                };
                let dir = screenshot_dir();
                let path = dir.join(format!(
                    "layar-{}-{}.png",
                    if focused { "window" } else { "screen" },
                    stamp()
                ));
                if let Err(e) = capture(&path, focused, true) {
                    return ToolOutcome::err(kind, format!("layar screenshot gagal: {e}"));
                }
                let attached = attach_image(self, &path, cfg, "Layar (screenshot)");
                let image_size = image::ImageReader::open(&path)
                    .ok()
                    .and_then(|r| r.with_guessed_format().ok())
                    .and_then(|r| r.into_dimensions().ok());
                let out = json!({
                    "ok": true,
                    "path": path.display().to_string(),
                    "window": if focused { "focused" } else { "screen" },
                    "logical": info.logical,
                    "physical": info.physical,
                    "scale": info.scale,
                    "image_size": image_size.map(|(w, h)| [w, h]),
                    "coords_hint": "Koordinat tool = piksel logis. Bila menghitung dari gambar: x_logis = x_gambar x logical/image_size.",
                    "attached_to_model": attached,
                });
                let mut content = serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string());
                if attached {
                    content.push_str("\nGambar layar dilampirkan ke model pada pesan berikutnya.");
                } else {
                    content.push_str("\nProfil model tidak mendukung vision; gunakan layar ocr/find untuk membaca teks.");
                }
                ToolOutcome::ok(
                    kind,
                    content,
                    format!("layar screenshot: {}", path.display()),
                )
            }
            "ocr" | "find" => {
                let text = args
                    .get("text")
                    .or_else(|| args.get("query"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if action == "find" && text.is_empty() {
                    return ToolOutcome::err(kind, "layar find butuh argumen 'text'.");
                }
                let lang = args.get("lang").and_then(|v| v.as_str()).unwrap_or("eng");
                let info = match screen_info() {
                    Ok(i) => i,
                    Err(e) => return ToolOutcome::err(kind, format!("layar {action} gagal: {e}")),
                };
                let explicit = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(expand_tilde);
                let focused = args
                    .get("window")
                    .map(|v| v.as_bool().unwrap_or(false) || v.as_str() == Some("focused"))
                    .unwrap_or(false);
                let path = match explicit {
                    Some(p) => p,
                    None => {
                        let p = screenshot_dir().join(format!(
                            "layar-{}-{}.png",
                            if focused { "win" } else { "ocr" },
                            stamp()
                        ));
                        if let Err(e) = capture(&p, focused, true) {
                            return ToolOutcome::err(kind, format!("layar {action} gagal: {e}"));
                        }
                        p
                    }
                };
                let lines = match ocr_image(&path, info.logical, lang) {
                    Ok(l) => l,
                    Err(e) => return ToolOutcome::err(kind, format!("layar {action} gagal: {e}")),
                };
                if action == "find" {
                    let hits = find_lines(&lines, &text);
                    let matches: Vec<Value> = hits
                        .iter()
                        .take(8)
                        .map(|(score, l)| {
                            json!({
                                "text": l.text,
                                "score": (score * 100.0).round() / 100.0,
                                "conf": l.conf,
                                "bbox": l.bbox,
                            })
                        })
                        .collect();
                    let out = json!({
                        "ok": true,
                        "query": text,
                        "logical": info.logical,
                        "image": path.display().to_string(),
                        "matches": matches,
                        "note": "bbox = [x, y, w, h] piksel logis; titik tengah = x+w/2, y+h/2.",
                    });
                    let n = matches.len();
                    ToolOutcome::ok(
                        kind,
                        serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
                        format!("layar find: {n} cocok untuk '{text}'"),
                    )
                } else {
                    let full: String = lines
                        .iter()
                        .map(|l| l.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let out = json!({
                        "ok": true,
                        "logical": info.logical,
                        "image": path.display().to_string(),
                        "lang": lang,
                        "line_count": lines.len(),
                        "lines": lines.iter().take(100).collect::<Vec<_>>(),
                        "text": truncate_exact(&full, 6000),
                    });
                    ToolOutcome::ok(
                        kind,
                        serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
                        format!("layar ocr: {} baris teks", lines.len()),
                    )
                }
            }
            other => ToolOutcome::err(
                kind,
                format!("layar: action tidak dikenal '{other}' (pakai info|windows|screenshot|ocr|find)."),
            ),
        }
    }
}
