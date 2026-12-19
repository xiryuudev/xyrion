//! Extra display windows opened by the assistant (`tampilkan` tool / `show`).
//!
//! Each artifact gets its own immediate egui viewport, so several can be open
//! at once. Artifact content is Markdown (rendered by [`crate::ui::markdown`]),
//! including fenced code blocks and Mermaid diagrams.
//!
//! Windows are fixed-size so niri (and most tiling compositors) treat them as
//! floating. On niri, a background helper picks a free random position and
//! moves the window there via `niri msg action move-floating-window`, so
//! multiple artifacts don't stack on top of each other.

use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;

use crate::media::MediaCtx;
use crate::state::{Artifact, BackendMsg, BackendTx, Shared};
use crate::ui::markdown::{self, MarkdownCache};
use crate::ui::media::MediaUi;
use crate::ui::theme::{self, Theme};

/// Fixed logical size of a Markdown artifact window. Chosen so four windows
/// fit in a 2×2 grid on a 1536×864 logical desktop (1920×1080 @ 1.25 scale).
const ARTIFACT_W: f32 = 700.0;
const ARTIFACT_H: f32 = 420.0;
/// Default logical size of a media artifact window. Media windows are
/// resizable (and centered/fitted into the available output on niri); the
/// text artifacts stay fixed-size so several can float side by side.
const MEDIA_W: f32 = 900.0;
const MEDIA_H: f32 = 640.0;
const MEDIA_MIN_W: f32 = 520.0;
const MEDIA_MIN_H: f32 = 380.0;
/// Minimum space between an artifact and the screen edges / other windows.
const PLACE_MARGIN: f32 = 8.0;
const PLACE_GAP: f32 = 8.0;
/// Window IDs already claimed by a placement helper (so duplicate artifact
/// titles still match distinct niri windows).
static CLAIMED_WINDOWS: OnceLock<Mutex<HashSet<i64>>> = OnceLock::new();

#[derive(Default)]
pub struct ArtifactWindows {
    caches: HashMap<u64, MarkdownCache>,
    /// Artifacts whose placement helper has already been started.
    placement_started: HashSet<u64>,
}

impl ArtifactWindows {
    /// Called every frame from the app. Opens/updates a viewport for each
    /// still-open artifact and removes caches for closed ones.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        shared: &Shared,
        artifacts: &[Artifact],
        theme: &Theme,
        media_ui: &mut MediaUi,
        mctx: &MediaCtx,
        tx: &BackendTx,
    ) {
        // Drop caches of artifacts that are no longer present or were closed.
        let live: HashSet<u64> = artifacts
            .iter()
            .filter(|a| !a.closed)
            .map(|a| a.id)
            .collect();
        self.caches.retain(|id, _| live.contains(id));
        self.placement_started.retain(|id| live.contains(id));

        for art in artifacts {
            if art.closed {
                continue;
            }
            let cache = self.caches.entry(art.id).or_insert_with(MarkdownCache::new);
            let viewport_id = egui::ViewportId::from_hash_of(format!("xyrion-artifact-{}", art.id));
            let short_title = shorten_title(&art.title);
            let title = format!("Xyrion — {short_title}");
            let is_media = art.media.is_some();
            let mut builder = egui::ViewportBuilder::default()
                .with_title(title.clone())
                .with_app_id("xyrion")
                .with_icon(crate::ui::icon::app_icon())
                .with_decorations(false);
            if is_media {
                // Media previews get a larger, user-resizable window; on niri
                // the placement helper moves the window into the floating
                // layout first so it behaves like the text artifacts.
                builder = builder
                    .with_inner_size([MEDIA_W, MEDIA_H])
                    .with_min_inner_size([MEDIA_MIN_W, MEDIA_MIN_H])
                    .with_resizable(true);
            } else {
                builder = builder
                    .with_inner_size([ARTIFACT_W, ARTIFACT_H])
                    .with_min_inner_size([ARTIFACT_W, ARTIFACT_H])
                    .with_max_inner_size([ARTIFACT_W, ARTIFACT_H])
                    .with_resizable(false);
            }
            let mut close_requested = false;
            let mut dropped_sources: Vec<String> = Vec::new();
            ctx.show_viewport_immediate(viewport_id, builder, |vctx, _class| {
                // Drag & drop of media files onto this artifact window opens a
                // new preview window for them (handled after the frame).
                vctx.input(|i| {
                    for f in &i.raw.dropped_files {
                        dropped_sources.push(f.path().to_string_lossy().to_string());
                    }
                });
                if vctx.input(|i| i.viewport().close_requested())
                    || vctx.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    close_requested = true;
                }
                let mut visuals = egui::Visuals::dark();
                visuals.panel_fill = theme.bg;
                visuals.window_fill = theme.panel;
                visuals.window_stroke = egui::Stroke::new(1.0, theme.border);
                visuals.hyperlink_color = theme.accent_bright;
                visuals.override_text_color = Some(theme.text);
                vctx.set_visuals(visuals);
                let cmd_ctx = vctx.clone();

                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.fill(theme.bg))
                    .show(vctx, |ui| {
                        // Custom title bar (windows are undecorated): drag to move,
                        // ✕ to close. Also works when niri floats/moves the window.
                        let bar = egui::Frame::NONE
                            .fill(theme.panel)
                            .inner_margin(egui::Margin::symmetric(14, 8));
                        bar.show(ui, |ui| {
                            let full_w = ui.available_width();
                            ui.set_min_width(full_w);
                            ui.horizontal(|ui| {
                                let drag = egui::Label::new(
                                    egui::RichText::new(&short_title)
                                        .size(12.5)
                                        .strong()
                                        .color(theme.text),
                                )
                                .selectable(false)
                                .sense(egui::Sense::click_and_drag());
                                let resp = ui.add(drag);
                                if resp.drag_started() {
                                    cmd_ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let close = egui::Button::new(
                                            egui::RichText::new("✕").size(14.0).color(theme.muted),
                                        )
                                        .frame(false)
                                        .min_size(egui::Vec2::new(26.0, 22.0));
                                        if ui.add(close).on_hover_text("Tutup / Close").clicked() {
                                            close_requested = true;
                                        }
                                    },
                                );
                            });
                        });
                        let sep = egui::Rect::from_min_size(
                            ui.cursor().min,
                            egui::vec2(ui.available_width(), 1.0),
                        );
                        ui.painter()
                            .rect_filled(sep, 0.0, theme::with_alpha(theme.border, 0.9));
                        ui.advance_cursor_after_rect(sep);

                        egui::Frame::NONE
                            .fill(theme.bg)
                            .inner_margin(egui::Margin::symmetric(18, 14))
                            .show(ui, |ui| {
                                if art.media.is_some() {
                                    media_ui.show_artifact(ui, art, mctx);
                                } else {
                                    egui::ScrollArea::vertical()
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            markdown::render_with_media(
                                                ui,
                                                &art.content,
                                                cache,
                                                theme.accent_bright,
                                                media_ui,
                                                mctx,
                                            );
                                        });
                                }
                            });
                    });
            });
            if !dropped_sources.is_empty() {
                let _ = tx.send(BackendMsg::OpenMedia {
                    title: None,
                    sources: dropped_sources,
                });
            }
            if close_requested {
                if let Ok(mut guard) = shared.lock() {
                    if let Some(found) = guard.artifacts.iter_mut().find(|a| a.id == art.id) {
                        found.closed = true;
                    }
                }
            } else if self.placement_started.insert(art.id) {
                spawn_niri_placement(art.id, title, is_media);
            }
        }
    }
}

fn shorten_title(title: &str) -> String {
    let single_line = title.trim().replace(['\n', '\r'], " ");
    if single_line.chars().count() <= 64 {
        single_line
    } else {
        let cut: String = single_line.chars().take(61).collect();
        format!("{cut}…")
    }
}

// ===========================================================================
// niri floating placement (best-effort; other compositors fall back to the
// fixed-size auto-float/default placement).
// ===========================================================================

fn debug_enabled() -> bool {
    std::env::var("XYRION_ARTIFACT_DEBUG")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

/// niri exposes its IPC socket through `NIRI_SOCKET`; only try the IPC helper
/// when running inside niri.
fn niri_available() -> bool {
    std::env::var_os("NIRI_SOCKET").is_some()
}

fn spawn_niri_placement(artifact_id: u64, title: String, allow_tiled: bool) {
    if !niri_available() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("xyrion-artifact-place".into())
        .spawn(
            move || match place_artifact_on_niri(artifact_id, &title, allow_tiled) {
                Ok((x, y)) => {
                    if debug_enabled() {
                        eprintln!(
                            "xyrion artifact {artifact_id}: placed at screen ({x:.1}, {y:.1})"
                        );
                    }
                }
                Err(e) => {
                    if debug_enabled() {
                        eprintln!("xyrion artifact {artifact_id}: niri placement skipped: {e}");
                    }
                }
            },
        );
}

/// Center a fixed-size auxiliary window (used by the compact-mode input
/// window) on the focused niri output. Best-effort; other compositors use
/// their own floating placement.
pub(crate) fn spawn_niri_center_window(title: String, w: f32, h: f32) {
    if !niri_available() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("xyrion-window-center".into())
        .spawn(move || {
            if let Err(e) = place_center_on_niri(&title, w, h) {
                if debug_enabled() {
                    eprintln!("xyrion window '{title}': niri center skipped: {e}");
                }
            }
        });
}

fn place_center_on_niri(title: &str, w: f32, h: f32) -> Result<(f32, f32), String> {
    let deadline = Instant::now() + Duration::from_millis(3_000);
    let wid = loop {
        if let Some(id) = claim_niri_window(title, true) {
            break id;
        }
        if Instant::now() >= deadline {
            return Err(format!("window titled '{title}' not found/floating"));
        }
        std::thread::sleep(Duration::from_millis(80));
    };
    let _ = niri_move_window(wid, 0, 0);
    std::thread::sleep(Duration::from_millis(340));
    let windows = niri_windows().ok_or("niri msg windows failed")?;
    let target = windows
        .iter()
        .find(|win| win.get("id").and_then(|v| v.as_i64()) == Some(wid))
        .ok_or("window disappeared")?;
    let (ox, oy) = window_float_rect(target)
        .map(|(x, y, _, _)| (x, y))
        .unwrap_or((0.0, 0.0));
    let (win_w, win_h) = window_float_rect(target)
        .map(|(_, _, ww, hh)| (ww, hh))
        .unwrap_or((w, h));
    let output = niri_output(&["msg", "--json", "focused-output"]).ok_or("niri output failed")?;
    let output: serde_json::Value =
        serde_json::from_str(&output).map_err(|e| format!("bad niri output JSON: {e}"))?;
    let out_w = output
        .pointer("/logical/width")
        .and_then(|v| v.as_f64())
        .ok_or("missing logical width")? as f32;
    let out_h = output
        .pointer("/logical/height")
        .and_then(|v| v.as_f64())
        .ok_or("missing logical height")? as f32;
    let desired_x = ((out_w - win_w) / 2.0).clamp(
        PLACE_MARGIN,
        (out_w - win_w - PLACE_MARGIN).max(PLACE_MARGIN),
    );
    let desired_y = ((out_h - win_h) / 2.0).clamp(
        PLACE_MARGIN,
        (out_h - win_h - PLACE_MARGIN).max(PLACE_MARGIN),
    );
    let req_x = ((desired_x - ox).round() as i64).max(0);
    let req_y = ((desired_y - oy).round() as i64).max(0);
    if !niri_move_window(wid, req_x, req_y) {
        return Err("niri move-floating-window failed".into());
    }
    std::thread::sleep(Duration::from_millis(260));
    let final_pos = niri_windows()
        .and_then(|ws| {
            ws.into_iter()
                .find(|win| win.get("id").and_then(|v| v.as_i64()) == Some(wid))
        })
        .and_then(|win| window_float_rect(&win))
        .map(|(x, y, _, _)| (x, y))
        .unwrap_or((desired_x, desired_y));
    Ok(final_pos)
}

fn niri_output(args: &[&str]) -> Option<String> {
    let out = Command::new("niri").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn niri_windows() -> Option<Vec<serde_json::Value>> {
    let raw = niri_output(&["msg", "--json", "windows"])?;
    serde_json::from_str(&raw).ok()
}

fn window_float_rect(w: &serde_json::Value) -> Option<(f32, f32, f32, f32)> {
    let pos = w
        .pointer("/layout/tile_pos_in_workspace_view")?
        .as_array()?;
    let size = w.pointer("/layout/window_size")?.as_array()?;
    Some((
        pos.first()?.as_f64()? as f32,
        pos.get(1)?.as_f64()? as f32,
        size.first()?.as_f64()? as f32,
        size.get(1)?.as_f64()? as f32,
    ))
}

fn window_is_floating(w: &serde_json::Value) -> bool {
    w.get("is_floating")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn is_xyrion_title(title: &str) -> bool {
    title == "Xyrion" || title.starts_with("Xyrion — ") || title.starts_with("Xyrion - ")
}

fn claim_niri_window(title: &str, allow_tiled: bool) -> Option<i64> {
    let windows = niri_windows()?;
    let claimed = CLAIMED_WINDOWS.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = claimed.lock().unwrap_or_else(|p| p.into_inner());
    for w in &windows {
        if w.get("title").and_then(|t| t.as_str()) != Some(title) {
            continue;
        }
        let Some(id) = w.get("id").and_then(|v| v.as_i64()) else {
            continue;
        };
        if window_is_floating(w) {
            if guard.insert(id) {
                return Some(id);
            }
            continue;
        }
        if allow_tiled {
            // Resizable media windows are tiled by niri by default; move them
            // into the floating layout before placing them. Claims the id so
            // a concurrent helper cannot grab the same window.
            if !guard.insert(id) {
                continue;
            }
            if niri_move_to_floating(id) {
                // Give niri a moment to finish the layout transition; the
                // placement code re-reads the actual floating rect afterwards.
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(50));
                    if niri_windows()
                        .map(|ws| {
                            ws.iter().any(|x| {
                                x.get("id").and_then(|v| v.as_i64()) == Some(id)
                                    && window_is_floating(x)
                            })
                        })
                        .unwrap_or(false)
                    {
                        return Some(id);
                    }
                }
                return Some(id);
            }
            guard.remove(&id);
        }
    }
    None
}

/// Resize a floating niri window (used for resizable media artifacts whose
/// initial size was overridden by the tiling layout before they were floated).
fn niri_set_window_size(id: i64, w: i64, h: i64) {
    let id_s = id.to_string();
    let w_s = w.to_string();
    let h_s = h.to_string();
    let _ = Command::new("niri")
        .args(["msg", "action", "set-window-width", "--id", &id_s, &w_s])
        .status();
    let _ = Command::new("niri")
        .args(["msg", "action", "set-window-height", "--id", &id_s, &h_s])
        .status();
}

fn niri_move_to_floating(id: i64) -> bool {
    let id_s = id.to_string();
    Command::new("niri")
        .args(["msg", "action", "move-window-to-floating", "--id", &id_s])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn niri_move_window(id: i64, x: i64, y: i64) -> bool {
    let id_s = id.to_string();
    let x_s = x.to_string();
    let y_s = y.to_string();
    Command::new("niri")
        .args([
            "msg",
            "action",
            "move-floating-window",
            "--id",
            &id_s,
            "-x",
            &x_s,
            "-y",
            &y_s,
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Find the new artifact window, measure niri's workspace-view offset and the
/// screen size, pick a random non-overlapping position and move the window.
/// Returns the final reported top-left position.
fn place_artifact_on_niri(
    artifact_id: u64,
    title: &str,
    allow_tiled: bool,
) -> Result<(f32, f32), String> {
    // 1) Wait until niri reports the new window; resizable media windows are
    //    moved into the floating layout first.
    let deadline = Instant::now() + Duration::from_millis(3_000);
    let wid = loop {
        if let Some(id) = claim_niri_window(title, allow_tiled) {
            break id;
        }
        if Instant::now() >= deadline {
            return Err(format!("window titled '{title}' not found/floating"));
        }
        std::thread::sleep(Duration::from_millis(80));
    };

    // 1b) A resizable media window is tiled by niri at first, so moving it to
    //     the floating layout keeps the tile size (e.g. 720x832). Restore the
    //     intended media size before measuring/placing it.
    if allow_tiled {
        niri_set_window_size(wid, MEDIA_W.round() as i64, MEDIA_H.round() as i64);
        std::thread::sleep(Duration::from_millis(280));
    }

    // 2) Move to (0, 0) to learn niri's workspace-view offset (left panel/bar
    //    exclusive zones shift the reported coordinates), then read it back.
    let _ = niri_move_window(wid, 0, 0);
    std::thread::sleep(Duration::from_millis(340));
    let windows = niri_windows().ok_or("niri msg windows failed")?;
    let target = windows
        .iter()
        .find(|w| w.get("id").and_then(|v| v.as_i64()) == Some(wid))
        .ok_or("artifact window disappeared")?;
    let (ox, oy) = window_float_rect(target)
        .map(|(x, y, _, _)| (x, y))
        .unwrap_or((0.0, 0.0));
    let (win_w, win_h) = window_float_rect(target)
        .map(|(_, _, w, h)| (w, h))
        .unwrap_or((ARTIFACT_W, ARTIFACT_H));

    // 3) Logical screen size from the focused output.
    let output = niri_output(&["msg", "--json", "focused-output"]).ok_or("niri output failed")?;
    let output: serde_json::Value =
        serde_json::from_str(&output).map_err(|e| format!("bad niri output JSON: {e}"))?;
    let out_w = output
        .pointer("/logical/width")
        .and_then(|v| v.as_f64())
        .ok_or("missing logical width")? as f32;
    let out_h = output
        .pointer("/logical/height")
        .and_then(|v| v.as_f64())
        .ok_or("missing logical height")? as f32;

    // 4) Existing floating Xyrion windows (other artifacts and the compact orb)
    //    are obstacles too, so an artifact never covers the parent orb.
    let mut occupied: Vec<(f32, f32, f32, f32)> = Vec::new();
    for w in &windows {
        if w.get("id").and_then(|v| v.as_i64()) == Some(wid) || !window_is_floating(w) {
            continue;
        }
        let is_ours = w
            .get("title")
            .and_then(|t| t.as_str())
            .map(is_xyrion_title)
            .unwrap_or(false);
        if is_ours {
            if let Some(rect) = window_float_rect(w) {
                occupied.push(rect);
            }
        }
    }

    // 5) Choose a free position and issue the absolute move. niri treats a
    //    signed coordinate ("-100") as relative and an unsigned one as absolute;
    //    requested x/y must stay >= 0, hence the offset subtraction.
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ artifact_id.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (std::process::id() as u64) << 17;
    let (desired_x, desired_y) =
        pick_artifact_position(out_w, out_h, ox, oy, win_w, win_h, &occupied, seed);
    let req_x = ((desired_x - ox).round() as i64).max(0);
    let req_y = ((desired_y - oy).round() as i64).max(0);
    if debug_enabled() {
        eprintln!(
            "xyrion artifact {artifact_id}: niri wid={wid} screen={out_w}x{out_h} offset=({ox:.1},{oy:.1}) size={win_w}x{win_h} occupied={} pos=({desired_x:.1},{desired_y:.1}) req=({req_x},{req_y})",
            occupied.len()
        );
    }
    if !niri_move_window(wid, req_x, req_y) {
        return Err("niri move-floating-window failed".into());
    }
    std::thread::sleep(Duration::from_millis(260));
    let final_pos = niri_windows()
        .and_then(|ws| {
            ws.into_iter()
                .find(|w| w.get("id").and_then(|v| v.as_i64()) == Some(wid))
        })
        .and_then(|w| window_float_rect(&w))
        .map(|(x, y, _, _)| (x, y))
        .unwrap_or((desired_x, desired_y));
    Ok(final_pos)
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next_u64(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn unit(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u64 << 24) as f32)
    }
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        if hi <= lo {
            lo
        } else {
            lo + self.unit() * (hi - lo)
        }
    }
}

fn rects_overlap(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    a.0 < b.0 + b.2 && a.0 + a.2 > b.0 && a.1 < b.1 + b.3 && a.1 + a.3 > b.1
}

fn overlap_area(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> f32 {
    let w = (a.0 + a.2).min(b.0 + b.2) - a.0.max(b.0);
    let h = (a.1 + a.3).min(b.1 + b.3) - a.1.max(b.1);
    if w > 0.0 && h > 0.0 {
        w * h
    } else {
        0.0
    }
}

/// Pick a top-left reported position (niri workspace-view coordinates) for a
/// `win_w`×`win_h` artifact on an `out_w`×`out_h` output, given the workspace
/// offset `(ox, oy)` and occupied floating windows. Random free grid slots are
/// tried first; if none fit, random positions are sampled and the least
/// overlapping one is used (only happens when more windows are open than fit).
fn pick_artifact_position(
    out_w: f32,
    out_h: f32,
    ox: f32,
    oy: f32,
    win_w: f32,
    win_h: f32,
    occupied: &[(f32, f32, f32, f32)],
    seed: u64,
) -> (f32, f32) {
    let area_left = ox + PLACE_MARGIN;
    let area_top = oy + PLACE_MARGIN;
    let area_right = (out_w - PLACE_MARGIN).max(area_left + 1.0);
    let area_bottom = (out_h - PLACE_MARGIN).max(area_top + 1.0);
    let usable_w = (area_right - area_left).max(win_w);
    let usable_h = (area_bottom - area_top).max(win_h);
    let max_x = (area_left + usable_w - win_w).max(area_left);
    let max_y = (area_top + usable_h - win_h).max(area_top);

    // Expand obstacles by the desired gap; touching edges are allowed (grids
    // often fit exactly with zero slack).
    let inflated: Vec<(f32, f32, f32, f32)> = occupied
        .iter()
        .map(|&(x, y, w, h)| {
            (
                x - PLACE_GAP,
                y - PLACE_GAP,
                w + 2.0 * PLACE_GAP,
                h + 2.0 * PLACE_GAP,
            )
        })
        .collect();
    let fits = |x: f32, y: f32| -> bool {
        let cand = (x, y, win_w, win_h);
        !inflated.iter().any(|&o| rects_overlap(cand, o))
    };

    // Grid slots with independent jitter inside leftover slack.
    let cols = if usable_w >= win_w {
        (((usable_w + PLACE_GAP) / (win_w + PLACE_GAP)).floor() as i32).max(1)
    } else {
        1
    };
    let rows = if usable_h >= win_h {
        (((usable_h + PLACE_GAP) / (win_h + PLACE_GAP)).floor() as i32).max(1)
    } else {
        1
    };
    let slack_x = ((usable_w - (cols as f32 * win_w + (cols as f32 - 1.0) * PLACE_GAP))
        / cols as f32)
        .max(0.0);
    let slack_y = ((usable_h - (rows as f32 * win_h + (rows as f32 - 1.0) * PLACE_GAP))
        / rows as f32)
        .max(0.0);
    let step_x = win_w + PLACE_GAP + slack_x;
    let step_y = win_h + PLACE_GAP + slack_y;

    let mut rng = Rng::new(seed);
    let mut slots: Vec<(i32, i32)> = Vec::with_capacity((cols * rows) as usize);
    for r in 0..rows {
        for c in 0..cols {
            slots.push((c, r));
        }
    }
    // Fisher–Yates shuffle so the chosen quadrant is random.
    for i in (1..slots.len()).rev() {
        let j = (rng.next_u64() % (i as u64 + 1)) as usize;
        slots.swap(i, j);
    }
    for &(c, r) in &slots {
        let x = area_left + c as f32 * step_x + rng.range(0.0, slack_x);
        let y = area_top + r as f32 * step_y + rng.range(0.0, slack_y);
        if fits(x, y) {
            return (x.min(max_x), y.min(max_y));
        }
    }

    // Fallback: random sampling across the whole usable area; choose the first
    // non-overlapping candidate, otherwise the one with the least overlap.
    let mut best = (area_left, area_top, f32::INFINITY);
    for _ in 0..500 {
        let x = rng.range(area_left, max_x);
        let y = rng.range(area_top, max_y);
        let cand = (x, y, win_w, win_h);
        let overlap: f32 = inflated.iter().map(|&o| overlap_area(cand, o)).sum();
        if overlap <= 0.0 {
            return (x, y);
        }
        if overlap < best.2 {
            best = (x, y, overlap);
        }
    }
    (best.0, best.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_artifacts_fit_without_overlap_on_user_screen() {
        let (w, h) = (1536.0, 864.0);
        // Reported x gets a +47.2 offset from niri's left exclusive zone.
        let (ox, oy) = (47.2, 0.0);
        let mut occupied: Vec<(f32, f32, f32, f32)> = Vec::new();
        for i in 0..4u64 {
            let (x, y) = pick_artifact_position(
                w,
                h,
                ox,
                oy,
                ARTIFACT_W,
                ARTIFACT_H,
                &occupied,
                0x1234 + i * 0x9E37,
            );
            assert!(x >= ox + PLACE_MARGIN - 0.01, "x={x} too far left");
            assert!(x + ARTIFACT_W <= w - PLACE_MARGIN + 0.01, "x={x} off right");
            assert!(y >= oy + PLACE_MARGIN - 0.01, "y={y} too high");
            assert!(
                y + ARTIFACT_H <= h - PLACE_MARGIN + 0.01,
                "y={y} off bottom"
            );
            let cand = (x, y, ARTIFACT_W, ARTIFACT_H);
            for &o in &occupied {
                assert!(
                    !rects_overlap(cand, o),
                    "artifact {i} overlaps {o:?}: {cand:?}"
                );
            }
            occupied.push(cand);
        }
        // 5th artifact cannot fit; must still stay inside the screen.
        let (x, y) = pick_artifact_position(w, h, ox, oy, ARTIFACT_W, ARTIFACT_H, &occupied, 99);
        assert!(x >= ox + PLACE_MARGIN - 0.01 && x + ARTIFACT_W <= w - PLACE_MARGIN + 0.01);
        assert!(y >= oy + PLACE_MARGIN - 0.01 && y + ARTIFACT_H <= h - PLACE_MARGIN + 0.01);
    }

    #[test]
    fn compact_orb_is_avoided_when_room_allows() {
        let (w, h) = (1536.0, 864.0);
        let (ox, oy) = (47.2, 0.0);
        // Orb sitting in the top-left area.
        let occupied = vec![(60.0, 20.0, 420.0, 420.0)];
        let (x, y) = pick_artifact_position(w, h, ox, oy, ARTIFACT_W, ARTIFACT_H, &occupied, 7);
        let cand = (x, y, ARTIFACT_W, ARTIFACT_H);
        assert!(!rects_overlap(cand, occupied[0]), "cand={cand:?}");
    }

    #[test]
    fn random_positions_vary_with_seed() {
        let a = pick_artifact_position(1536.0, 864.0, 47.2, 0.0, 700.0, 420.0, &[], 1);
        let b = pick_artifact_position(1536.0, 864.0, 47.2, 0.0, 700.0, 420.0, &[], 2);
        assert_ne!(a, b);
    }
}
