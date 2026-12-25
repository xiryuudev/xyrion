//! LLM tool `overlay` (O7): show images/galleries, pointer/highlight/draw/
//! text/HUD scenes on the Quickshell overlay; anchors resolved via `layar`.

use crate::backend::tools::layar;
use crate::backend::tools::ToolOutcome;
use crate::backend::{truncate_exact, Worker};
use crate::config::Config;
use crate::state::ActivityKind;
use serde_json::{json, Value};
use std::path::Path;

fn s_arg(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn f_arg(args: &Value, key: &str) -> Option<f32> {
    args.get(key).and_then(|v| v.as_f64()).map(|f| f as f32)
}

fn u_arg(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64())
}

fn actions_arg(args: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(arr) = args.get("actions").and_then(|v| v.as_array()) {
        for (i, a) in arr.iter().enumerate() {
            match a {
                Value::String(label) => {
                    out.push(json!({"id": format!("a{}", i + 1), "label": label}));
                }
                Value::Object(m) => {
                    let label = m
                        .get("label")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if label.is_empty() {
                        continue;
                    }
                    let id = m
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("a{}", i + 1));
                    let mut item = json!({"id": id, "label": truncate_exact(&label, 60)});
                    if let Some(role) = m.get("role").and_then(|v| v.as_str()) {
                        item["role"] = json!(role);
                    }
                    out.push(item);
                }
                _ => {}
            }
        }
    }
    out
}

/// Resolve `anchor` or explicit `x`/`y`/`rect` args to logical screen coords.
fn resolve_point(args: &Value) -> Result<(f32, f32, Option<[f32; 4]>, Option<String>), String> {
    if let Some(anchor) = args.get("anchor").filter(|a| a.is_object()) {
        return layar::resolve_anchor(anchor);
    }
    // Normalized coordinates (0-1000 of the logical screen): vision models
    // estimate proportions far better than absolute pixels; the server
    // multiplies by the logical size. Explicit x/y win when both are given.
    if let (Some(xn), Some(yn)) = (f_arg(args, "x_norm"), f_arg(args, "y_norm")) {
        let info = layar::screen_info()
            .map_err(|e| format!("x_norm/y_norm butuh ukuran layar logis: {e}"))?;
        let lw = info.logical[0].max(1) as f32;
        let lh = info.logical[1].max(1) as f32;
        let x = (xn.clamp(0.0, 1000.0) / 1000.0 * lw).min(lw - 1.0).max(0.0);
        let y = (yn.clamp(0.0, 1000.0) / 1000.0 * lh).min(lh - 1.0).max(0.0);
        return Ok((x, y, None, None));
    }
    let x = f_arg(args, "x");
    let y = f_arg(args, "y");
    match (x, y) {
        (Some(x), Some(y)) => {
            let rect = match args.get("rect").and_then(|r| r.as_array()) {
                Some(a) if a.len() == 4 => {
                    let nums: Vec<f32> = a
                        .iter()
                        .filter_map(|v| v.as_f64().map(|f| f as f32))
                        .collect();
                    if nums.len() == 4 {
                        Some([nums[0], nums[1], nums[2], nums[3]])
                    } else {
                        None
                    }
                }
                _ => None,
            };
            Ok((x, y, rect, None))
        }
        _ => Err(
            "butuh 'anchor' ({text}/{region}/{window}), koordinat 'x' + 'y' (piksel logis), atau 'x_norm' + 'y_norm' (0-1000, dikonversi server)."
                .into(),
        ),
    }
}

fn overlay_permission(
    worker: &mut Worker,
    cfg: &Config,
    title: &str,
    detail: &str,
) -> Result<(), String> {
    worker.require_permission(cfg, "overlay", title, detail)
}

impl Worker {
    /// `overlay` tool (O7): image | gallery | pointer | highlight | draw | text | hud | clear | status | scene.
    pub(crate) fn tool_overlay(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::System;
        let action = s_arg(args, "action").to_ascii_lowercase();
        let action = if action.is_empty() {
            "status".to_string()
        } else {
            action
        };
        let workspace = cfg.workspace.root.clone();
        let allow_remote = cfg.overlay.allow_remote_images;
        let lanjut = || format!("overlay: {action}");
        let _ = lanjut;
        match action.as_str() {
            "status" => {
                let s = self.shared.lock().unwrap_or_else(|p| p.into_inner());
                let body = json!({
                    "enabled": s.config.overlay.enabled,
                    "running": s.overlay.running,
                    "available": s.overlay.available,
                    "active": s.overlay.active,
                    "mode": s.overlay.mode,
                    "title": s.overlay.title,
                    "orb_visible": s.overlay.orb_visible,
                    "orb_state": s.overlay.orb_state,
                    "last_error": s.overlay.last_error,
                });
                ToolOutcome::ok(kind, body.to_string(), "overlay: status")
            }
            "image" | "gallery" => {
                let mut raw_paths: Vec<String> = Vec::new();
                if let Some(arr) = args.get("paths").and_then(|v| v.as_array()) {
                    for p in arr {
                        if let Some(s) = p.as_str().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                            raw_paths.push(s.to_string());
                        }
                    }
                }
                for key in ["path", "src", "file"] {
                    if let Some(s) = args.get(key).and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        if !raw_paths.iter().any(|x| x == s) {
                            raw_paths.push(s.to_string());
                        }
                    }
                }
                if raw_paths.is_empty() {
                    return ToolOutcome::err(kind, "overlay image/gallery butuh 'path' atau 'paths'.");
                }
                if raw_paths.len() > 24 {
                    return ToolOutcome::err(kind, "overlay: maksimal 24 gambar per scene.");
                }
                let mut resolved = Vec::new();
                for raw in &raw_paths {
                    match crate::overlay::resolve_image_src(raw, &workspace, allow_remote) {
                        Ok(p) => resolved.push(p),
                        Err(e) => return ToolOutcome::err(kind, format!("overlay: {e}")),
                    }
                }
                let title = s_arg(args, "title");
                let caption = s_arg(args, "caption");
                let index = u_arg(args, "index").unwrap_or(0) as usize;
                let interval = u_arg(args, "interval_ms");
                let actions = actions_arg(args);
                if let Err(e) = overlay_permission(
                    self,
                    cfg,
                    &format!("Tampilkan overlay: {}", if title.is_empty() { truncate_exact(&resolved[0], 60) } else { truncate_exact(&title, 60) }),
                    &format!("{} gambar\nMode: interactive\nJudul: {}", resolved.len(), if title.is_empty() { "(otomatis)" } else { &title }),
                ) {
                    return ToolOutcome::err(kind, e);
                }
                if let Err(e) = crate::overlay::show_images(&self.shared, &resolved, &title, &caption, index, interval, &actions) {
                    return ToolOutcome::err(kind, format!("overlay gagal: {e}"));
                }
                let title2 = if title.is_empty() {
                    Path::new(&resolved[0])
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "Gambar".into())
                } else {
                    title.clone()
                };
                let txt = if resolved.len() == 1 {
                    format!("Ditampilkan di overlay: {} (gambar, interaktif; Esc/klik luar menutup).", title2)
                } else {
                    format!("Ditampilkan di overlay: {} (galeri {} gambar; panah/kiri-kanan, Esc/klik luar menutup).", title2, resolved.len())
                };
                ToolOutcome::ok(kind, txt, format!("overlay: {} ({})", title2, resolved.len()))
            }
            "pointer" => {
                // steps[] optional; each step may use anchor or x/y.
                let mut steps: Vec<Value> = Vec::new();
                let mut last_xy: Option<(f32, f32)> = None;
                let mut last_label = s_arg(args, "label");
                if let Some(arr) = args.get("steps").and_then(|v| v.as_array()) {
                    for st in arr.iter().take(16) {
                        let (x, y, _r, _lbl) = match resolve_point(st) {
                            Ok(v) => v,
                            Err(e) => return ToolOutcome::err(kind, format!("overlay pointer step: {e}")),
                        };
                        let label = s_arg(st, "label");
                        let dur = u_arg(st, "duration_ms");
                        let mut item = json!({"x": x, "y": y, "label": if label.is_empty() { last_label.clone() } else { label.clone() }});
                        if let Some(d) = dur {
                            item["duration_ms"] = json!(d);
                        }
                        steps.push(item);
                        last_xy = Some((x, y));
                        if !label.is_empty() {
                            last_label = label;
                        }
                    }
                }
                if steps.is_empty() {
                    let (x, y, rect, lbl) = match resolve_point(args) {
                        Ok(v) => v,
                        Err(e) => return ToolOutcome::err(kind, format!("overlay pointer: {e}")),
                    };
                    let mut item = json!({"x": x, "y": y, "label": if last_label.is_empty() { lbl.clone().unwrap_or_default() } else { last_label.clone() }});
                    if let Some(d) = u_arg(args, "duration_ms") {
                        item["duration_ms"] = json!(d);
                    }
                    steps.push(item);
                    last_xy = Some((x, y));
                    let _ = rect;
                    if !last_label.is_empty() {
                        let _ = lbl;
                    }
                }
                let move_cursor = args.get("move_cursor").and_then(|v| v.as_bool()).unwrap_or(false);
                let ttl = u_arg(args, "ttl_ms").unwrap_or(8000);
                let mut pointer_layer = json!({
                    "type": "pointer",
                    "x": steps[0]["x"],
                    "y": steps[0]["y"],
                    "label": steps[0]["label"],
                    "style": s_arg(args, "style"),
                    "ttl_ms": ttl,
                });
                if steps.len() > 1 {
                    pointer_layer["steps"] = json!(steps);
                }
                let scene = json!({
                    "mode": "passive",
                    "layers": [pointer_layer],
                    "ttl_ms": ttl,
                    "title": s_arg(args, "title"),
                });
                if let Err(e) = overlay_permission(
                    self,
                    cfg,
                    "Tunjuk di layar",
                    &format!("Pointer di {:?}\nLabel: {}", last_xy, if last_label.is_empty() { "(tanpa)" } else { &last_label }),
                ) {
                    return ToolOutcome::err(kind, e);
                }
                if let Err(e) = crate::overlay::show_scene(&self.shared, scene) {
                    return ToolOutcome::err(kind, format!("overlay gagal: {e}"));
                }
                // Orb as AI cursor: glide to the target; move the real pointer
                // only when explicitly requested.
                let orb_mode = cfg.ui.window_mode == "orb" && cfg.overlay.orb_enabled;
                if let Some((x, y)) = last_xy {
                    if orb_mode {
                        let _ = crate::overlay::orb_glide(&self.shared, x, y, &last_label);
                    }
                    if move_cursor {
                        let _ = crate::cursor::move_to(x, y);
                    }
                }
                let moved = if move_cursor { " (kursor nyata digerakkan)" } else { "" };
                ToolOutcome::ok(
                    kind,
                    format!("Pointer ditampilkan di layar (passive){moved}; auto-hide {} dtk.", ttl / 1000),
                    format!("overlay pointer: {:?}", last_xy),
                )
            }
            "highlight" => {
                let (x, y, rect, lbl) = match resolve_point(args) {
                    Ok(v) => v,
                    Err(e) => return ToolOutcome::err(kind, format!("overlay highlight: {e}")),
                };
                let rect = rect.unwrap_or_else(|| {
                    let w = f_arg(args, "w").or_else(|| f_arg(args, "width")).unwrap_or(140.0);
                    let h = f_arg(args, "h").or_else(|| f_arg(args, "height")).unwrap_or(44.0);
                    [x - w / 2.0, y - h / 2.0, w, h]
                });
                let label = s_arg(args, "label");
                let label = if label.is_empty() { lbl.clone().unwrap_or_default() } else { label };
                let shape = {
                    let s = s_arg(args, "shape");
                    if s.is_empty() { "rect".to_string() } else { s }
                };
                let ttl = u_arg(args, "ttl_ms").unwrap_or(8000);
                let mut layer = json!({
                    "type": "highlight",
                    "rect": rect,
                    "label": label,
                    "shape": shape,
                    "color": s_arg(args, "color"),
                    "ttl_ms": ttl,
                });
                if let Some(c) = args.get("text") {
                    if !layer["label"].is_string() || layer["label"].as_str().unwrap_or("").is_empty() {
                        layer["label"] = c.clone();
                    }
                }
                let scene = json!({"mode": "passive", "layers": [layer], "ttl_ms": ttl});
                if let Err(e) = overlay_permission(
                    self,
                    cfg,
                    "Sorot area layar",
                    &format!("Highlight {} di {:?}\nLabel: {}", shape, rect, if label.is_empty() { "(tanpa)" } else { &label }),
                ) {
                    return ToolOutcome::err(kind, e);
                }
                if let Err(e) = crate::overlay::show_scene(&self.shared, scene) {
                    return ToolOutcome::err(kind, format!("overlay gagal: {e}"));
                }
                ToolOutcome::ok(
                    kind,
                    format!("Highlight ditampilkan (passive, auto-hide {} dtk).", ttl / 1000),
                    format!("overlay highlight: {:?}", rect),
                )
            }
            "draw" | "ink" => {
                // strokes / shapes / write are passed through to QML DrawLayer.
                let mut layer = json!({"type": "draw"});
                let mut any = false;
                for key in ["strokes", "shapes", "write", "points"] {
                    if let Some(v) = args.get(key) {
                        if key == "points" {
                            layer["strokes"] = json!([{"points": v}]);
                        } else {
                            layer[key] = v.clone();
                        }
                        any = true;
                    }
                }
                if !any {
                    return ToolOutcome::err(
                        kind,
                        "overlay draw butuh 'strokes' ([{points:[[x,y],…], color?, width?, arrow?, close?}]) atau 'shapes'/'write'/'points'.",
                    );
                }
                let ttl = u_arg(args, "ttl_ms").unwrap_or(8000);
                layer["ttl_ms"] = json!(ttl);
                if let Some(c) = args.get("color") {
                    layer["color"] = c.clone();
                }
                if let Some(w) = args.get("width") {
                    layer["width"] = w.clone();
                }
                let scene = json!({"mode": "passive", "layers": [layer], "ttl_ms": ttl});
                if let Err(e) = overlay_permission(self, cfg, "Gambar di layar", "Coret-coret/ink di layar (passive, auto-hide).") {
                    return ToolOutcome::err(kind, e);
                }
                if let Err(e) = crate::overlay::show_scene(&self.shared, scene) {
                    return ToolOutcome::err(kind, format!("overlay gagal: {e}"));
                }
                ToolOutcome::ok(
                    kind,
                    format!("Coretan ditampilkan di layar (passive, auto-hide {} dtk).", ttl / 1000),
                    "overlay draw",
                )
            }
            "text" | "hud" => {
                let text = s_arg(args, "text");
                if text.is_empty() {
                    return ToolOutcome::err(kind, "overlay text/hud butuh 'text'.");
                }
                let ttl = u_arg(args, "ttl_ms").unwrap_or(if action == "hud" { 12000 } else { 8000 });
                let mut layer = if action == "hud" {
                    let mut l = json!({"type": "hud", "text": text, "ttl_ms": ttl});
                    if let Some(p) = args.get("progress") {
                        l["progress"] = p.clone();
                    }
                    if let Some(t) = args.get("title") {
                        l["title"] = t.clone();
                    }
                    l
                } else {
                    let mut l = json!({"type": "text", "text": text, "ttl_ms": ttl});
                    for k in ["title", "position", "style"] {
                        let v = s_arg(args, k);
                        if !v.is_empty() {
                            l[k] = json!(v);
                        }
                    }
                    if let Some(x) = f_arg(args, "x") {
                        l["x"] = json!(x);
                    }
                    if let Some(y) = f_arg(args, "y") {
                        l["y"] = json!(y);
                    }
                    l
                };
                if let Some(c) = args.get("color") {
                    layer["color"] = c.clone();
                }
                let scene = json!({"mode": "passive", "layers": [layer], "ttl_ms": ttl});
                if let Err(e) = overlay_permission(self, cfg, "Teks/HUD di layar", &format!("{action}: {}", truncate_exact(&text, 80))) {
                    return ToolOutcome::err(kind, e);
                }
                if let Err(e) = crate::overlay::show_scene(&self.shared, scene) {
                    return ToolOutcome::err(kind, format!("overlay gagal: {e}"));
                }
                ToolOutcome::ok(
                    kind,
                    format!("Teks {action} ditampilkan di layar (passive, auto-hide {} dtk).", ttl / 1000),
                    format!("overlay {action}"),
                )
            }
            "document" | "doc" | "pdf" => {
                let title = s_arg(args, "title");
                // Inline Markdown (or text) is accepted too, mirroring `tampilkan`.
                let inline = args
                    .get("content")
                    .or_else(|| args.get("markdown"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let raw = args
                    .get("path")
                    .or_else(|| args.get("file"))
                    .or_else(|| args.get("src"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if raw.is_empty() && inline.is_empty() {
                    return ToolOutcome::err(
                        kind,
                        "overlay document butuh 'path' (PDF/Office/Markdown/teks) atau 'content' Markdown.",
                    );
                }
                if let Err(e) = overlay_permission(
                    self,
                    cfg,
                    &format!(
                        "Tampilkan dokumen di overlay: {}",
                        if title.is_empty() {
                            if raw.is_empty() {
                                "Markdown".to_string()
                            } else {
                                truncate_exact(&raw, 60)
                            }
                        } else {
                            truncate_exact(&title, 60)
                        }
                    ),
                    "Dokumen dirender menjadi slide overlay (PDF/Office/Markdown/teks).",
                ) {
                    return ToolOutcome::err(kind, e);
                }
                if raw.is_empty() {
                    if inline.is_empty() {
                        return ToolOutcome::err(kind, "overlay document: konten kosong.");
                    }
                    if let Err(e) = crate::media::document::show_markdown_overlay(
                        &self.shared,
                        &cfg.documents,
                        &title,
                        &inline,
                    ) {
                        return ToolOutcome::err(kind, format!("overlay document gagal: {e}"));
                    }
                    return ToolOutcome::ok(
                        kind,
                        "Dokumen Markdown ditampilkan di overlay (geser kiri/kanan, Esc/klik luar menutup).",
                        "overlay document: markdown",
                    );
                }
                let resolved = match crate::overlay::resolve_local_path(&raw, &workspace) {
                    Ok(p) => p,
                    Err(e) => return ToolOutcome::err(kind, format!("overlay document: {e}")),
                };
                let path = std::path::Path::new(&resolved);
                if !crate::media::document::is_document_path(path) {
                    return ToolOutcome::err(
                        kind,
                        format!(
                            "overlay document: '{}' bukan dokumen yang didukung (PDF/Office/Markdown/teks/CSV/JSON/HTML).",
                            truncate_exact(&raw, 80)
                        ),
                    );
                }
                match crate::media::document::show_path_overlay(
                    &self.shared,
                    &cfg.documents,
                    path,
                    &title,
                ) {
                    Ok(()) => ToolOutcome::ok(
                        kind,
                        format!(
                            "Dokumen ditampilkan di overlay: {} (geser kiri/kanan, Esc/klik luar menutup).",
                            if title.is_empty() {
                                path.file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("dokumen")
                            } else {
                                title.as_str()
                            }
                        ),
                        "overlay document",
                    ),
                    Err(e) => ToolOutcome::err(kind, format!("overlay document gagal: {e}")),
                }
            }
            "clear" => {
                if let Err(e) = crate::overlay::clear_scene(&self.shared) {
                    return ToolOutcome::err(kind, format!("overlay clear gagal: {e}"));
                }
                ToolOutcome::ok(kind, "Overlay dibersihkan.", "overlay clear")
            }
            "scene" => {
                let scene = match args.get("scene") {
                    Some(v) if v.is_object() => v.clone(),
                    _ => return ToolOutcome::err(kind, "overlay scene butuh objek 'scene'."),
                };
                if let Err(e) = overlay_permission(self, cfg, "Tampilkan scene overlay", "Scene JSON kustom (lihat plan §4.3).") {
                    return ToolOutcome::err(kind, e);
                }
                if let Err(e) = crate::overlay::show_scene(&self.shared, scene) {
                    return ToolOutcome::err(kind, format!("overlay gagal: {e}"));
                }
                ToolOutcome::ok(kind, "Scene overlay ditampilkan.", "overlay scene")
            }
            other => ToolOutcome::err(
                kind,
                format!("overlay: action tidak dikenal '{other}' (image|gallery|document|pointer|highlight|draw|text|hud|clear|status|scene)."),
            ),
        }
    }
}
