//! System tools: sistem_info, app_kontrol (open app / volume / media),
//! clipboard (wl-clipboard), catatan (notes), ingat/lupa (facts).

use super::ToolOutcome;
use crate::backend::proc::{self, EnvMode};
use crate::backend::{truncate_chars, truncate_exact, Worker};
use crate::config::Config;
use crate::state::ActivityKind;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const SYSTEM_TIMEOUT_S: u64 = 10;

fn value_as_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn value_as_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn read_trim(path: &str) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn human_kb(kb: u64) -> String {
    if kb >= 1024 * 1024 {
        format!("{:.1} GB", kb as f64 / 1024.0 / 1024.0)
    } else {
        format!("{:.0} MB", kb as f64 / 1024.0)
    }
}

fn run_quick(
    program: &str,
    args: &[&str],
    cancel: &AtomicBool,
) -> Result<proc::ProcOutput, String> {
    let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let cwd = std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"));
    proc::run_process(
        program,
        &argv,
        &cwd,
        EnvMode::InheritSanitized,
        None,
        Duration::from_secs(SYSTEM_TIMEOUT_S),
        cancel,
        64 * 1024,
    )
}

fn err_text(out: &proc::ProcOutput) -> String {
    let e = out.stderr.trim();
    if !e.is_empty() {
        truncate_exact(e, 300)
    } else if !out.stdout.trim().is_empty() {
        truncate_exact(out.stdout.trim(), 300)
    } else {
        format!("exit code {:?}", out.exit_code)
    }
}

impl Worker {
    // ── sistem_info ─────────────────────────────────────────────────────────

    pub(crate) fn tool_sistem_info(&mut self, cfg: &Config, _args: &Value) -> ToolOutcome {
        let kind = ActivityKind::System;
        if let Err(e) = self.require_permission(
            cfg,
            "system",
            "Info sistem",
            "Membaca host, kernel, uptime, load, memori, baterai, dan disk (read-only).",
        ) {
            return ToolOutcome::err(kind, e);
        }
        let mut out = String::new();
        let host = read_trim("/proc/sys/kernel/hostname").unwrap_or_else(|| "?".into());
        out.push_str(&format!("Host: {host}\n"));
        if let Some(osrel) = read_trim("/etc/os-release") {
            if let Some(pretty) = osrel
                .lines()
                .find(|l| l.starts_with("PRETTY_NAME="))
                .map(|l| {
                    l.trim_start_matches("PRETTY_NAME=")
                        .trim_matches('"')
                        .to_string()
                })
            {
                out.push_str(&format!("Distro: {pretty}\n"));
            }
        }
        let kern = read_trim("/proc/sys/kernel/osrelease").unwrap_or_else(|| "?".into());
        out.push_str(&format!("Kernel: Linux {kern}\n"));
        if let Some(up) = read_trim("/proc/uptime") {
            let secs = up
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0) as u64;
            let d = secs / 86400;
            let h = (secs % 86400) / 3600;
            let m = (secs % 3600) / 60;
            out.push_str(&format!("Uptime: {} hari {} jam {} menit\n", d, h, m));
        }
        if let Some(load) = read_trim("/proc/loadavg") {
            let parts: Vec<&str> = load.split_whitespace().take(3).collect();
            out.push_str(&format!(
                "Load average (1/5/15 mnt): {}\n",
                parts.join(" / ")
            ));
        }
        // Memory from /proc/meminfo
        if let Some(mem) = read_trim("/proc/meminfo") {
            let mut total: u64 = 0;
            let mut avail: u64 = 0;
            let mut free: u64 = 0;
            let mut buffers: u64 = 0;
            let mut cached: u64 = 0;
            for line in mem.lines() {
                let mut it = line.split_whitespace();
                let key = it.next().unwrap_or("");
                let val: u64 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                match key {
                    "MemTotal:" => total = val,
                    "MemAvailable:" => avail = val,
                    "MemFree:" => free = val,
                    "Buffers:" => buffers = val,
                    "Cached:" => cached = val,
                    _ => {}
                }
            }
            if avail == 0 {
                avail = free + buffers + cached;
            }
            let used = total.saturating_sub(avail);
            out.push_str(&format!(
                "Memori: {} terpakai / {} total ({} tersedia)\n",
                human_kb(used),
                human_kb(total),
                human_kb(avail)
            ));
        }
        // Battery (if any)
        let mut batteries: Vec<String> = Vec::new();
        if let Ok(rd) = fs::read_dir("/sys/class/power_supply") {
            for entry in rd.flatten() {
                let dir = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                let cap = read_trim(&dir.join("capacity").to_string_lossy());
                let status = read_trim(&dir.join("status").to_string_lossy());
                if let Some(cap) = cap {
                    let st = status.unwrap_or_else(|| "?".into());
                    batteries.push(format!("{}: {}% ({})", name, cap, st));
                }
            }
        }
        batteries.sort();
        if batteries.is_empty() {
            out.push_str("Baterai: tidak ada baterai terdeteksi\n");
        } else {
            out.push_str(&format!("Baterai: {}\n", batteries.join(", ")));
        }
        // Disk via df -h
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        let mut targets: Vec<String> = vec!["/".into()];
        if home != "/" {
            targets.push(home);
        }
        match run_quick("df", &["-h"], &self.cancel) {
            Ok(o) if o.success => {
                out.push_str("Disk (df -h):\n");
                out.push_str(o.stdout.trim_end());
                out.push('\n');
            }
            _ => {
                // Fallback: just root + home rows.
                match run_quick("df", &["-h", "/"], &self.cancel) {
                    Ok(o) if o.success => {
                        out.push_str("Disk (df -h /):\n");
                        out.push_str(o.stdout.trim_end());
                        out.push('\n');
                    }
                    Ok(o) => out.push_str(&format!("Disk: df gagal: {}\n", err_text(&o))),
                    Err(e) => out.push_str(&format!("Disk: {e}\n")),
                }
            }
        }
        let summary = format!("{} · memori & disk", host);
        ToolOutcome::ok(kind, out, summary)
    }

    // ── app_kontrol ─────────────────────────────────────────────────────────

    fn spawn_app_detached(
        &mut self,
        bin: &PathBuf,
        args: &[String],
        what: &str,
    ) -> Result<(), String> {
        proc::spawn_detached(bin, args, None).map_err(|e| format!("gagal membuka {what}: {e}"))
    }

    pub(crate) fn tool_app_kontrol(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::System;
        let action = value_as_string(args.get("action")).to_ascii_lowercase();
        let value = value_as_string(args.get("value"));
        if action.is_empty() {
            return ToolOutcome::err(
                kind,
                "Argumen 'action' wajib diisi: open_app | volume_get | volume_set | media_play_pause | media_next | media_prev | media_status.",
            );
        }
        let detail = format!(
            "Aksi: {}\nValue: {}",
            action,
            if value.is_empty() { "-" } else { &value }
        );
        if let Err(e) = self.require_permission(
            cfg,
            "system",
            &format!("Kontrol sistem: {}", action),
            &detail,
        ) {
            return ToolOutcome::err(kind, e);
        }
        let cancel = self.cancel.clone();
        match action.as_str() {
            "open_app" => {
                if value.is_empty() {
                    return ToolOutcome::err(kind, "open_app butuh 'value' (nama aplikasi, file, atau URL).");
                }
                let handled = (|| -> Result<String, String> {
                    // URL or path → xdg-open
                    if value.contains("://") || value.starts_with('/') || value.starts_with('~') {
                        let bin = proc::resolve_binary("xdg-open")
                            .ok_or_else(|| "xdg-open tidak ditemukan di PATH".to_string())?;
                        self.spawn_app_detached(&bin, &[value.clone()], &value)?;
                        return Ok(format!("Membuka '{}' lewat xdg-open.", value));
                    }
                    // Application name → gtk-launch (desktop entry) first.
                    if let Some(gtk) = proc::resolve_binary("gtk-launch") {
                        for candidate in [value.clone(), format!("{}.desktop", value)] {
                            if let Ok(out) = run_quick(&gtk.to_string_lossy(), &[&candidate], &cancel) {
                                if out.success {
                                    return Ok(format!("Membuka aplikasi '{}' lewat gtk-launch.", value));
                                }
                            }
                        }
                    }
                    // Direct binary in PATH.
                    if let Some(bin) = proc::resolve_binary(&value) {
                        if bin.to_string_lossy().contains('/') {
                            self.spawn_app_detached(&bin, &[], &value)?;
                            return Ok(format!("Membuka aplikasi '{}' (binary {}).", value, bin.display()));
                        }
                    }
                    // Last resort: xdg-open with the name.
                    if let Some(xdg) = proc::resolve_binary("xdg-open") {
                        self.spawn_app_detached(&xdg, &[value.clone()], &value)?;
                        return Ok(format!("Mencoba membuka '{}' lewat xdg-open.", value));
                    }
                    Err(format!(
                        "Aplikasi '{}' tidak ditemukan (bukan binary di PATH dan tidak ada di gtk-launch/xdg-open).",
                        value
                    ))
                })();
                match handled {
                    Ok(msg) => ToolOutcome::ok(kind, msg, format!("open_app {}", value)),
                    Err(e) => ToolOutcome::err(kind, e),
                }
            }
            "volume_get" => {
                if proc::resolve_binary("pactl").is_none() {
                    return ToolOutcome::err(kind, "`pactl` tidak ditemukan di PATH (butuh PipeWire/PulseAudio).");
                }
                let vol = run_quick("pactl", &["get-sink-volume", "@DEFAULT_SINK@"], &cancel);
                let mute = run_quick("pactl", &["get-sink-mute", "@DEFAULT_SINK@"], &cancel);
                let vol_txt = match vol {
                    Ok(o) if o.success => o.stdout,
                    Ok(o) => return ToolOutcome::err(kind, format!("pactl volume gagal: {}", err_text(&o))),
                    Err(e) => return ToolOutcome::err(kind, e),
                };
                let pct = vol_txt
                    .split_whitespace()
                    .find(|w| w.ends_with('%'))
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "?".into());
                let muted = match mute {
                    Ok(o) if o.success => o.stdout.to_ascii_lowercase().contains("yes"),
                    _ => false,
                };
                ToolOutcome::ok(
                    kind,
                    format!("Volume: {} (mute: {})", pct.trim_end_matches('%'), if muted { "ya" } else { "tidak" }),
                    format!("volume_get {}%", pct.trim_end_matches('%')),
                )
            }
            "volume_set" => {
                if value.is_empty() {
                    return ToolOutcome::err(kind, "volume_set butuh 'value' (0-150 atau mute/unmute/toggle).");
                }
                if proc::resolve_binary("pactl").is_none() {
                    return ToolOutcome::err(kind, "`pactl` tidak ditemukan di PATH (butuh PipeWire/PulseAudio).");
                }
                let lower = value.to_ascii_lowercase();
                let (args_vec, desc): (Vec<String>, String) = if lower == "mute" {
                    (vec!["set-sink-mute".into(), "@DEFAULT_SINK@".into(), "1".into()], "mute".into())
                } else if lower == "unmute" {
                    (vec!["set-sink-mute".into(), "@DEFAULT_SINK@".into(), "0".into()], "unmute".into())
                } else if lower == "toggle" {
                    (vec!["set-sink-mute".into(), "@DEFAULT_SINK@".into(), "toggle".into()], "toggle mute".into())
                } else {
                    let num: Result<i64, String> = lower
                        .trim_end_matches('%')
                        .trim()
                        .parse::<i64>()
                        .ok()
                        .filter(|n| (0..=150).contains(n))
                        .ok_or_else(|| "value volume harus angka 0-150 (atau mute/unmute/toggle).".to_string());
                    match num {
                        Ok(n) => (
                            vec!["set-sink-volume".into(), "@DEFAULT_SINK@".into(), format!("{n}%")],
                            format!("volume {n}%"),
                        ),
                        Err(e) => return ToolOutcome::err(kind, e),
                    }
                };
                let arg_refs: Vec<&str> = args_vec.iter().map(|s| s.as_str()).collect();
                match run_quick("pactl", &arg_refs, &cancel) {
                    Ok(o) if o.success => ToolOutcome::ok(kind, format!("OK: {desc} diterapkan."), format!("volume_set {desc}")),
                    Ok(o) => ToolOutcome::err(kind, format!("pactl gagal: {}", err_text(&o))),
                    Err(e) => ToolOutcome::err(kind, e),
                }
            }
            "media_play_pause" | "media_next" | "media_prev" | "media_previous" => {
                if proc::resolve_binary("playerctl").is_none() {
                    return ToolOutcome::err(kind, "`playerctl` tidak ditemukan di PATH (install playerctl untuk kontrol media).");
                }
                let sub = match action.as_str() {
                    "media_play_pause" => "play-pause",
                    "media_next" => "next",
                    _ => "previous",
                };
                match run_quick("playerctl", &[sub], &cancel) {
                    Ok(o) if o.success => ToolOutcome::ok(kind, format!("OK: playerctl {sub}."), format!("media {}", sub)),
                    Ok(o) => ToolOutcome::err(
                        kind,
                        format!("playerctl {sub} gagal: {}", err_text(&o)),
                    ),
                    Err(e) => ToolOutcome::err(kind, e),
                }
            }
            "media_status" => {
                if proc::resolve_binary("playerctl").is_none() {
                    return ToolOutcome::err(kind, "`playerctl` tidak ditemukan di PATH (install playerctl untuk kontrol media).");
                }
                let fmt = "{{status}} | {{artist}} - {{title}}";
                match run_quick("playerctl", &["metadata", "--format", fmt], &cancel) {
                    Ok(o) if o.success => {
                        let txt = o.stdout.trim().to_string();
                        if txt.is_empty() {
                            ToolOutcome::ok(kind, "Tidak ada media yang sedang diputar.", "media_status kosong")
                        } else {
                            ToolOutcome::ok(kind, format!("Media: {txt}"), format!("media_status: {}", truncate_exact(&txt, 70)))
                        }
                    }
                    Ok(o) => ToolOutcome::err(
                        kind,
                        format!("playerctl gagal (mungkin tidak ada pemutar aktif): {}", err_text(&o)),
                    ),
                    Err(e) => ToolOutcome::err(kind, e),
                }
            }
            other => ToolOutcome::err(
                kind,
                format!(
                    "Aksi app_kontrol tidak dikenal: '{other}'. Pilih: open_app, volume_get, volume_set, media_play_pause, media_next, media_prev, media_status."
                ),
            ),
        }
    }

    // ── clipboard ───────────────────────────────────────────────────────────

    pub(crate) fn tool_clipboard(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::System;
        let action = value_as_string(args.get("action")).to_ascii_lowercase();
        let text = args
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if action.is_empty() {
            return ToolOutcome::err(kind, "Argumen 'action' wajib diisi: get | set.");
        }
        let detail = format!(
            "Aksi: {}\nTeks: {}",
            action,
            text.as_deref()
                .map(|t| truncate_exact(t, 300))
                .unwrap_or_else(|| "-".into())
        );
        if let Err(e) =
            self.require_permission(cfg, "system", &format!("Clipboard: {}", action), &detail)
        {
            return ToolOutcome::err(kind, e);
        }
        let cancel = self.cancel.clone();
        match action.as_str() {
            "get" | "paste" => {
                if proc::resolve_binary("wl-paste").is_none() {
                    return ToolOutcome::err(
                        kind,
                        "`wl-paste` tidak ditemukan di PATH (install wl-clipboard).",
                    );
                }
                match run_quick("wl-paste", &["--no-newline"], &cancel) {
                    Ok(o) if o.success => {
                        let max = cfg.workspace.max_output_chars.max(1000);
                        let t = truncate_chars(o.stdout.trim_end(), max);
                        let out = if t.trim().is_empty() {
                            "(clipboard kosong)".to_string()
                        } else {
                            t
                        };
                        ToolOutcome::ok(kind, out, "clipboard get")
                    }
                    Ok(o) => ToolOutcome::err(kind, format!("wl-paste gagal: {}", err_text(&o))),
                    Err(e) => ToolOutcome::err(kind, e),
                }
            }
            "set" | "copy" => {
                let Some(text) = text else {
                    return ToolOutcome::err(kind, "clipboard set butuh argumen 'text'.");
                };
                if proc::resolve_binary("wl-copy").is_none() {
                    return ToolOutcome::err(
                        kind,
                        "`wl-copy` tidak ditemukan di PATH (install wl-clipboard).",
                    );
                }
                let cwd = std::env::var("HOME")
                    .ok()
                    .map(PathBuf::from)
                    .filter(|p| p.is_dir())
                    .unwrap_or_else(|| PathBuf::from("/"));
                match proc::run_process(
                    "wl-copy",
                    &[],
                    &cwd,
                    EnvMode::InheritSanitized,
                    Some(text.as_bytes()),
                    Duration::from_secs(8),
                    &cancel,
                    32 * 1024,
                ) {
                    Ok(o) if o.success => ToolOutcome::ok(
                        kind,
                        format!(
                            "Teks disalin ke clipboard ({} karakter).",
                            text.chars().count()
                        ),
                        format!("clipboard set ({} char)", text.chars().count()),
                    ),
                    Ok(o) if o.timed_out => ToolOutcome::ok(
                        kind,
                        format!(
                            "Teks dikirim ke clipboard ({} karakter).",
                            text.chars().count()
                        ),
                        format!("clipboard set ({} char)", text.chars().count()),
                    ),
                    Ok(o) => ToolOutcome::err(kind, format!("wl-copy gagal: {}", err_text(&o))),
                    Err(e) => ToolOutcome::err(kind, e),
                }
            }
            other => ToolOutcome::err(
                kind,
                format!("Aksi clipboard tidak dikenal: '{other}'. Pilih: get, set."),
            ),
        }
    }

    // ── catatan ─────────────────────────────────────────────────────────────

    fn format_notes(&self, notes: &[crate::state::NoteInfo], limit: usize) -> String {
        if notes.is_empty() {
            return "(belum ada catatan)".into();
        }
        let mut out = String::new();
        for n in notes.iter().take(limit) {
            out.push_str(&format!(
                "#{} [{}] {}\n",
                n.id,
                n.created_at,
                truncate_exact(n.title.trim(), 80)
            ));
            let body = n.body.trim();
            if !body.is_empty() {
                for line in body.lines().take(4) {
                    out.push_str(&format!("   {}\n", truncate_exact(line, 200)));
                }
                if body.lines().count() > 4 {
                    out.push_str("   …\n");
                }
            }
        }
        out.trim_end().to_string()
    }

    pub(crate) fn tool_catatan(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::System;
        let action = value_as_string(args.get("action")).to_ascii_lowercase();
        if action.is_empty() {
            return ToolOutcome::err(
                kind,
                "Argumen 'action' wajib diisi: add | list | delete | search.",
            );
        }
        if let Err(e) = self.require_permission(
            cfg,
            "system",
            &format!("Catatan: {}", action),
            &format!(
                "Aksi: {}\nArgs: {}",
                action,
                truncate_exact(&args.to_string(), 300)
            ),
        ) {
            return ToolOutcome::err(kind, e);
        }
        match action.as_str() {
            "add" | "tambah" => {
                let title = value_as_string(args.get("title"));
                let body = args
                    .get("body")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let title = if title.is_empty() {
                    let b = body.trim();
                    if b.is_empty() {
                        return ToolOutcome::err(
                            kind,
                            "catatan add butuh 'title' dan/atau 'body'.",
                        );
                    }
                    truncate_exact(b.lines().next().unwrap_or("Catatan"), 60)
                } else {
                    truncate_exact(&title, 120)
                };
                match self.db.add_note(&title, &body) {
                    Ok(id) => {
                        self.refresh_notes();
                        ToolOutcome::ok(
                            kind,
                            format!("Catatan disimpan (#{}): {}", id, title),
                            format!("catatan add #{}", id),
                        )
                    }
                    Err(e) => ToolOutcome::err(kind, format!("Gagal menyimpan catatan: {e}")),
                }
            }
            "list" | "daftar" => {
                let notes = self.db.list_notes().unwrap_or_default();
                let total = notes.len();
                ToolOutcome::ok(
                    kind,
                    self.format_notes(&notes, 20),
                    format!("{} catatan", total),
                )
            }
            "delete" | "hapus" => {
                let Some(id) = value_as_i64(args.get("id")) else {
                    return ToolOutcome::err(kind, "catatan delete butuh 'id' (angka).");
                };
                let existed = self
                    .db
                    .list_notes()
                    .map(|list| list.iter().any(|n| n.id == id))
                    .unwrap_or(false);
                if !existed {
                    return ToolOutcome::err(kind, format!("Catatan #{} tidak ditemukan.", id));
                }
                match self.db.delete_note(id) {
                    Ok(()) => {
                        self.refresh_notes();
                        ToolOutcome::ok(
                            kind,
                            format!("Catatan #{} dihapus.", id),
                            format!("catatan delete #{}", id),
                        )
                    }
                    Err(e) => ToolOutcome::err(kind, format!("Gagal menghapus catatan: {e}")),
                }
            }
            "search" | "cari" => {
                let query = value_as_string(args.get("query")).to_ascii_lowercase();
                if query.is_empty() {
                    return ToolOutcome::err(kind, "catatan search butuh 'query'.");
                }
                let notes = self.db.list_notes().unwrap_or_default();
                let hits: Vec<crate::state::NoteInfo> = notes
                    .into_iter()
                    .filter(|n| {
                        n.title.to_ascii_lowercase().contains(&query)
                            || n.body.to_ascii_lowercase().contains(&query)
                    })
                    .collect();
                let count = hits.len();
                let text = if count == 0 {
                    format!("Tidak ada catatan yang cocok dengan '{}'.", query)
                } else {
                    self.format_notes(&hits, 20)
                };
                ToolOutcome::ok(kind, text, format!("{} catatan cocok", count))
            }
            other => ToolOutcome::err(
                kind,
                format!("Aksi catatan tidak dikenal: '{other}'. Pilih: add, list, delete, search."),
            ),
        }
    }

    // ── tampilkan (artifact window: Markdown or media preview / gallery) ────

    /// Show content in an extra artifact window. Classic Markdown / code /
    /// mermaid output stays a text artifact; a single existing path/URL or a
    /// `paths` array becomes a media preview (or gallery) artifact instead.
    /// Classification and validation live in `crate::media::plan_tampilkan`.
    pub(crate) fn tool_tampilkan(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::System;
        let title = value_as_string(args.get("title"));
        let raw_content = args
            .get("content")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                args.get("konten")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();
        let content = raw_content.trim();
        let format = value_as_string(args.get("format")).to_ascii_lowercase();
        let format = if format.is_empty() {
            "auto".to_string()
        } else {
            format
        };
        let target = value_as_string(args.get("target")).to_ascii_lowercase();
        let target = if target.is_empty() {
            "auto".to_string()
        } else {
            target
        };

        // `paths` (array of local paths / http(s) URLs) for media previews,
        // galleries, or when `content` is empty. `files` is a forgiving alias;
        // a bare string is accepted as a single path.
        let mut paths: Vec<String> = Vec::new();
        for key in ["paths", "files"] {
            match args.get(key) {
                Some(Value::Array(items)) => {
                    for item in items {
                        if let Some(s) = item.as_str() {
                            let s = s.trim();
                            if !s.is_empty() {
                                paths.push(s.to_string());
                            }
                        }
                    }
                }
                Some(Value::String(s)) => {
                    let s = s.trim();
                    if !s.is_empty() {
                        paths.push(s.to_string());
                    }
                }
                _ => {}
            }
            if !paths.is_empty() {
                break;
            }
        }
        if content.is_empty() && paths.is_empty() {
            return ToolOutcome::err(
                kind,
                "Tampilkan gagal: argumen 'content' atau 'paths' wajib diisi (Markdown/teks/diagram, atau path/URL media).",
            );
        }

        // Permission request: system category as before; detail mentions the
        // format, title and item count so the user knows what will open.
        let perm_label = if !title.is_empty() {
            truncate_exact(&title, 60)
        } else if let Some(t) = crate::media::suggest_title(content, &paths) {
            truncate_exact(&t, 60)
        } else if content.is_empty() {
            "Media".to_string()
        } else {
            truncate_exact(content, 60)
        };
        let item_count = if !paths.is_empty() {
            paths.len()
        } else {
            content
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count()
                .max(1)
        };
        if let Err(e) = self.require_permission(
            cfg,
            "system",
            &format!("Tampilkan jendela: {}", perm_label),
            &format!(
                "Format: {}\nJudul: {}\nItem: {}\nUkuran konten: {} karakter",
                format,
                if title.is_empty() {
                    "(otomatis)"
                } else {
                    title.as_str()
                },
                item_count,
                content.chars().count()
            ),
        ) {
            return ToolOutcome::err(kind, e);
        }

        let mctx = crate::media::MediaCtx::from_config(&self.paths, cfg);
        let plan = match crate::media::plan_tampilkan(content, &format, &paths, &mctx) {
            Ok(plan) => plan,
            Err(msg) => return ToolOutcome::err(kind, format!("Tampilkan gagal: {msg}")),
        };

        match plan {
            crate::media::TampilkanPlan::Markdown(body) => {
                let title = if title.is_empty() {
                    let first_line = content
                        .lines()
                        .map(|l| l.trim().trim_start_matches('#').trim())
                        .find(|l| !l.is_empty())
                        .unwrap_or("Jendela");
                    truncate_exact(first_line, 60)
                } else {
                    truncate_exact(&title, 120)
                };
                let chars = body.chars().count();
                // v0.12: Markdown/teks is a non-image document -> native overlay
                // slides (Chromium HTML->PDF). `target:"window"` keeps the old
                // egui artifact window; failures fall back for `auto`.
                if cfg.overlay.enabled && cfg.documents.overlay && target != "window" {
                    let perm = self.require_permission(
                        cfg,
                        "overlay",
                        &format!(
                            "Tampilkan dokumen di overlay: {}",
                            truncate_exact(&title, 60)
                        ),
                        "Markdown dirender menjadi slide overlay (geser kiri/kanan).",
                    );
                    if let Err(e) = perm {
                        if target == "overlay" {
                            return ToolOutcome::err(kind, e);
                        }
                        eprintln!("xyrion: overlay dokumen dilewati (izin): {e}");
                    } else {
                        match crate::media::document::show_markdown_overlay(
                            &self.shared,
                            &cfg.documents,
                            &title,
                            &body,
                        ) {
                            Ok(()) => {
                                return ToolOutcome::ok(
                                    kind,
                                    format!(
                                        "Dokumen ditampilkan di overlay: {} ({} karakter; geser kiri/kanan, Esc/klik luar menutup).",
                                        title, chars
                                    ),
                                    format!("overlay dokumen: {} ({} karakter)", title, chars),
                                );
                            }
                            Err(e) => {
                                if target == "overlay" {
                                    return ToolOutcome::err(
                                        kind,
                                        format!("Tampilkan gagal di overlay: {e}"),
                                    );
                                }
                                eprintln!("xyrion: overlay dokumen fallback ke jendela: {e}");
                            }
                        }
                    }
                }
                {
                    let title_clone = title.clone();
                    let body_clone = body.clone();
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_artifact(title_clone, body_clone);
                    });
                }
                ToolOutcome::ok(
                    kind,
                    format!("Ditampilkan di jendela: {}", title),
                    format!("jendela: {} ({} karakter, {})", title, chars, format),
                )
            }
            crate::media::TampilkanPlan::Media(spec) => {
                let title = if !title.is_empty() {
                    truncate_exact(&title, 120)
                } else if let Some(t) = crate::media::suggest_title(content, &paths) {
                    truncate_exact(&t, 120)
                } else if let Some(t) = spec.first_title() {
                    truncate_exact(&t, 120)
                } else {
                    "Media".to_string()
                };
                // O7 routing: images/galleries go to the layer-shell overlay when
                // enabled; docs/audio/video/PDF stay in egui artifact windows.
                // `target` (auto|overlay|window) overrides; overlay failure
                // falls back to the window for `auto` and errors for explicit
                // `overlay` (unless the overlay is simply disabled).
                let all_images = !spec.items.is_empty()
                    && spec
                        .items
                        .iter()
                        .all(|i| i.kind == crate::media::MediaKind::Image);
                let is_doc_kind = |k: crate::media::MediaKind| {
                    matches!(
                        k,
                        crate::media::MediaKind::Pdf
                            | crate::media::MediaKind::Office
                            | crate::media::MediaKind::Markdown
                            | crate::media::MediaKind::Text
                            | crate::media::MediaKind::Csv
                            | crate::media::MediaKind::Json
                    )
                };
                let all_docs =
                    !spec.items.is_empty() && spec.items.iter().all(|i| is_doc_kind(i.kind));
                // v0.12: a single non-image document opens in the native overlay
                // slide viewer (PDF / Office via LibreOffice / Markdown/text via
                // Chromium). Mixed sets or audio/video keep the artifact window.
                if cfg.overlay.enabled && cfg.documents.overlay && target != "window" && all_docs {
                    if spec.len() != 1 {
                        if target == "overlay" {
                            return ToolOutcome::err(
                                kind,
                                "Tampilkan: beberapa dokumen sekaligus belum didukung di overlay; tampilkan satu per satu atau pakai target:'window'.",
                            );
                        }
                    } else {
                        let item = &spec.items[0];
                        let perm = self.require_permission(
                            cfg,
                            "overlay",
                            &format!(
                                "Tampilkan dokumen di overlay: {}",
                                truncate_exact(&title, 60)
                            ),
                            "Dokumen dirender menjadi slide overlay (PDF/Office/Markdown/teks).",
                        );
                        if let Err(e) = perm {
                            if target == "overlay" {
                                return ToolOutcome::err(kind, e);
                            }
                            eprintln!("xyrion: overlay dokumen dilewati (izin): {e}");
                        } else {
                            let path = std::path::Path::new(&item.source);
                            match crate::media::document::show_path_overlay(
                                &self.shared,
                                &cfg.documents,
                                path,
                                &title,
                            ) {
                                Ok(()) => {
                                    return ToolOutcome::ok(
                                        kind,
                                        format!(
                                            "Dokumen ditampilkan di overlay: {} (geser kiri/kanan, Esc/klik luar menutup).",
                                            title
                                        ),
                                        format!(
                                            "overlay dokumen: {} ({})",
                                            title,
                                            item.kind.label()
                                        ),
                                    );
                                }
                                Err(e) => {
                                    if target == "overlay" {
                                        return ToolOutcome::err(
                                            kind,
                                            format!("Tampilkan gagal di overlay: {e}"),
                                        );
                                    }
                                    eprintln!("xyrion: overlay dokumen fallback ke jendela: {e}");
                                }
                            }
                        }
                    }
                }
                if cfg.overlay.enabled && target != "window" && all_images {
                    let mut resolved: Vec<String> = Vec::new();
                    let mut overlay_err: Option<String> = None;
                    for item in &spec.items {
                        match crate::overlay::resolve_image_src(
                            &item.source,
                            &cfg.workspace.root,
                            cfg.overlay.allow_remote_images,
                        ) {
                            Ok(p) => resolved.push(p),
                            Err(e) => {
                                overlay_err = Some(e);
                                break;
                            }
                        }
                    }
                    if overlay_err.is_none() {
                        let interval = args.get("interval_ms").and_then(|v| v.as_u64());
                        match crate::overlay::show_images(
                            &self.shared,
                            &resolved,
                            &title,
                            "",
                            0,
                            interval,
                            &[],
                        ) {
                            Ok(()) => {
                                let n = resolved.len();
                                return ToolOutcome::ok(
                                    kind,
                                    if n == 1 {
                                        format!("Ditampilkan di overlay: {} (gambar interaktif; Esc/klik luar menutup).", title)
                                    } else {
                                        format!("Ditampilkan di overlay: {} (galeri {} gambar; panah/kiri-kanan, Esc/klik luar menutup).", title, n)
                                    },
                                    format!("overlay: {} ({} gambar)", title, n),
                                );
                            }
                            Err(e) => {
                                overlay_err = Some(e);
                            }
                        }
                    }
                    if target == "overlay" {
                        return ToolOutcome::err(
                            kind,
                            format!(
                                "Tampilkan gagal di overlay: {}",
                                overlay_err.unwrap_or_else(|| "overlay tidak tersedia".into())
                            ),
                        );
                    }
                    // `auto`: fall through to the egui artifact window (with a log note).
                    if let Some(e) = &overlay_err {
                        eprintln!("xyrion: overlay fallback ke jendela: {e}");
                    }
                }
                let item_count = spec.len();
                let mut kind_labels: Vec<&'static str> = Vec::new();
                for item in &spec.items {
                    let label = item.kind.label();
                    if !kind_labels.contains(&label) {
                        kind_labels.push(label);
                    }
                }
                let kinds = if kind_labels.is_empty() {
                    "file".to_string()
                } else {
                    kind_labels.join(", ")
                };
                {
                    let title_clone = title.clone();
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_media_artifact(title_clone, spec);
                    });
                }
                ToolOutcome::ok(
                    kind,
                    format!("Ditampilkan di jendela: {}", title),
                    format!("jendela media: {} ({} item, {})", title, item_count, kinds),
                )
            }
        }
    }

    // ── ingat / lupa ────────────────────────────────────────────────────────

    pub(crate) fn tool_ingat(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::Memory;
        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if content.is_empty() {
            return ToolOutcome::err(
                kind,
                "Argumen 'content' wajib diisi (fakta/preferensi yang mau diingat).",
            );
        }
        let content = truncate_exact(&content, 400);
        if let Err(e) = self.require_permission(
            cfg,
            "system",
            "Simpan memori",
            &format!("Fakta: {}", content),
        ) {
            return ToolOutcome::err(kind, e);
        }
        match self.db.add_fact(&content) {
            Ok(true) => {
                self.refresh_facts();
                {
                    let c = content.clone();
                    crate::state::with_shared(&self.shared, |s| {
                        s.add_activity(
                            ActivityKind::Memory,
                            "Fakta diingat",
                            crate::backend::truncate_exact(&c, 140),
                            Some(c.clone()),
                            true,
                        );
                    });
                }
                ToolOutcome::ok(kind, format!("Diingat: {content}"), "fakta baru disimpan")
            }
            Ok(false) => ToolOutcome::ok(
                kind,
                format!("Fakta sudah ada di memori: {content}"),
                "fakta sudah tersimpan",
            ),
            Err(e) => ToolOutcome::err(kind, format!("Gagal menyimpan fakta: {e}")),
        }
    }

    pub(crate) fn tool_lupa(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let kind = ActivityKind::Memory;
        let id = value_as_i64(args.get("id"));
        let text = {
            let a = value_as_string(args.get("content"));
            if a.is_empty() {
                let b = value_as_string(args.get("text"));
                if b.is_empty() {
                    value_as_string(args.get("teks"))
                } else {
                    b
                }
            } else {
                a
            }
        };
        if id.is_none() && text.is_empty() {
            return ToolOutcome::err(
                kind,
                "Sertakan 'id' (angka) atau 'content' (teks fakta) yang mau dihapus.",
            );
        }
        if let Err(e) = self.require_permission(
            cfg,
            "system",
            "Hapus memori",
            &format!(
                "Target: {}",
                id.map(|i| format!("#{i}"))
                    .unwrap_or_else(|| format!("teks '{}'", truncate_exact(&text, 120)))
            ),
        ) {
            return ToolOutcome::err(kind, e);
        }
        let facts = match self.db.list_facts() {
            Ok(f) => f,
            Err(e) => return ToolOutcome::err(kind, format!("Gagal membaca memori: {e}")),
        };
        let mut targets: Vec<crate::state::MemoryFact> = Vec::new();
        if let Some(id) = id {
            if let Some(f) = facts.iter().find(|f| f.id == id) {
                targets.push(f.clone());
            } else {
                return ToolOutcome::err(kind, format!("Fakta #{} tidak ditemukan.", id));
            }
        } else {
            let q = text.trim().to_ascii_lowercase();
            // exact (case-insensitive) match first, then substring matches.
            let exact: Vec<_> = facts
                .iter()
                .filter(|f| f.content.trim().to_ascii_lowercase() == q)
                .cloned()
                .collect();
            if exact.is_empty() {
                targets = facts
                    .iter()
                    .filter(|f| f.content.to_ascii_lowercase().contains(&q))
                    .cloned()
                    .collect();
            } else {
                targets = exact;
            }
            if targets.is_empty() {
                return ToolOutcome::ok(
                    kind,
                    format!(
                        "Tidak ada fakta yang cocok dengan '{}'; tidak ada yang dihapus.",
                        text
                    ),
                    "tidak ada fakta cocok",
                );
            }
        }
        let mut deleted = Vec::new();
        for f in &targets {
            match self.db.delete_fact(f.id) {
                Ok(()) => deleted.push(f.clone()),
                Err(e) => {
                    return ToolOutcome::err(kind, format!("Gagal menghapus fakta #{}: {e}", f.id))
                }
            }
        }
        self.refresh_facts();
        {
            let detail = deleted
                .iter()
                .map(|f| format!("#{}: {}", f.id, f.content))
                .collect::<Vec<_>>()
                .join("\n");
            let n = deleted.len();
            crate::state::with_shared(&self.shared, |s| {
                s.add_activity(
                    ActivityKind::Memory,
                    "Fakta dihapus",
                    format!("{n} fakta dihapus"),
                    Some(detail),
                    true,
                );
            });
        }
        let list = deleted
            .iter()
            .map(|f| format!("#{} {}", f.id, f.content))
            .collect::<Vec<_>>()
            .join("; ");
        ToolOutcome::ok(
            kind,
            format!("Dihapus {} fakta: {}", deleted.len(), list),
            format!("{} fakta dihapus", deleted.len()),
        )
    }
}
