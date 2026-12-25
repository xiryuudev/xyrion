//! File tools (`baca_file`, `tulis_file`, `edit_file`) and path/sensitive-path
//! guards shared with bash and selftest.

use super::ToolOutcome;
use crate::backend::diff::{self, DiffInfo};
use crate::backend::Worker;
use crate::config::{Config, WorkspaceConfig};
use crate::state::ActivityKind;
use serde_json::Value;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// Safety cap for whole-file text tools (keeps diff/backup intact & bounded).
const MAX_TEXT_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// Expand `~`, resolve relative paths against the configured workspace root,
/// and lexically normalise `.` / `..`.
pub fn workspace_root(cfg: &WorkspaceConfig) -> PathBuf {
    let raw = cfg.root.trim();
    if raw.is_empty() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        return clean_path(Path::new(&home));
    }
    let p = crate::config::expand_tilde(raw);
    if p.is_absolute() {
        clean_path(&p)
    } else {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
        clean_path(&PathBuf::from(home).join(p))
    }
}

fn clean_path(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let absolute = p.is_absolute();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !absolute {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        if absolute {
            PathBuf::from("/")
        } else {
            PathBuf::from(".")
        }
    } else {
        out
    }
}

/// Resolve a user/LLM supplied path against the workspace root.
pub fn resolve_path(cfg: &WorkspaceConfig, raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw.is_empty() {
        return workspace_root(cfg);
    }
    let expanded = crate::config::expand_tilde(raw);
    if expanded.is_absolute() {
        clean_path(&expanded)
    } else {
        clean_path(&workspace_root(cfg).join(expanded))
    }
}

fn sensitive_bases(cfg: &WorkspaceConfig) -> Vec<PathBuf> {
    let root = workspace_root(cfg);
    let mut out = Vec::new();
    for raw in &cfg.sensitive_paths {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let expanded = crate::config::expand_tilde(raw);
        let abs = if expanded.is_absolute() {
            expanded
        } else {
            root.join(&expanded)
        };
        out.push(clean_path(&abs));
    }
    out
}

fn within(path: &Path, base: &Path) -> bool {
    path == base || path.starts_with(base)
}

/// True when an absolute path is inside (or equals) a configured sensitive dir.
pub fn path_hits_sensitive(cfg: &WorkspaceConfig, path: &Path) -> bool {
    let lexical = clean_path(path);
    let canonical = crate::config::normalize_path(&lexical);
    for base in sensitive_bases(cfg) {
        if within(&lexical, &base) {
            return true;
        }
        let norm_base = crate::config::normalize_path(&base);
        if within(&canonical, &norm_base) || within(&canonical, &base) {
            return true;
        }
    }
    false
}

/// Convenience: resolve `raw` and test whether it touches a sensitive path.
pub fn is_sensitive_path(cfg: &WorkspaceConfig, raw: &str) -> bool {
    let p = resolve_path(cfg, raw);
    path_hits_sensitive(cfg, &p) || path_hits_sensitive(cfg, Path::new(raw.trim()))
}

/// True when the command contains a `..` path segment; used to refuse the
/// skills-dir exception for traversal tricks like `~/.config/xyrion/skills/../config.toml`.
fn has_parent_traversal(lower_cmd: &str) -> bool {
    lower_cmd
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '/' | '\\' | ';' | '&' | '|' | '\'' | '"' | '`' | '(' | ')' | '$'
                )
        })
        .any(|seg| seg == "..")
}

/// Conservative scan for bash commands that reference a sensitive directory.
/// Matches the configured raw form, the expanded absolute path, `$HOME/...`,
/// `~/...` and the bare relative path (e.g. `.ssh`).
///
/// Exception: commands may read/execute the managed skills directory
/// (`~/.config/xyrion/skills/...`) so the assistant can debug skills with bash.
/// The rest of the config dir (API key in config.toml, database, …) stays
/// protected, and `..` traversal disables the exception.
pub fn command_touches_sensitive(cfg: &WorkspaceConfig, command: &str) -> bool {
    let lower_cmd = command.to_ascii_lowercase();
    let home = std::env::var("HOME").unwrap_or_default();
    let traversal = has_parent_traversal(&lower_cmd);
    for base in sensitive_bases(cfg) {
        let base_s = base.to_string_lossy().to_string();
        let is_config_dir = !home.is_empty()
            && (base_s == format!("{home}/.config/xyrion")
                || base_s.trim_end_matches('/') == format!("{home}/.config/xyrion"));
        let mut tokens: Vec<String> = vec![base_s.clone()];
        if !home.is_empty() && base_s.starts_with(&home) {
            let rel = base_s[home.len()..].trim_start_matches('/').to_string();
            if !rel.is_empty() {
                tokens.push(format!("$HOME/{rel}"));
                tokens.push(format!("${{HOME}}/{rel}"));
                tokens.push(format!("~/{rel}"));
                if rel.len() >= 3 {
                    tokens.push(rel.clone());
                    if rel.contains('/') {
                        tokens.push(format!("$HOME/{rel}"));
                        tokens.push(format!("{rel}/"));
                    }
                }
            }
        }
        if let Some(rel) = base_s.strip_prefix("/root/") {
            tokens.push(format!("~/{rel}"));
        }
        for tok in tokens {
            let t = tok.trim().to_ascii_lowercase();
            if t.len() < 4 {
                continue;
            }
            let mut from = 0usize;
            while let Some(pos) = lower_cmd[from..].find(&t) {
                let abs = from + pos;
                let after = &lower_cmd[abs + t.len()..];
                // `is_config_dir` + config base followed by `/skills` (or a token
                // that ends with `/` followed by `skills`) is the allowed skills dir.
                let skills_path = is_config_dir
                    && (after.starts_with("/skills")
                        || (t.ends_with('/') && after.starts_with("skills")));
                if skills_path && !traversal {
                    from = abs + t.len();
                    continue;
                }
                return true;
            }
        }
    }
    false
}

fn read_limited(path: &Path, max_bytes: usize) -> Result<(Vec<u8>, bool), String> {
    let file =
        fs::File::open(path).map_err(|e| format!("gagal membuka {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    let mut handle = file.take((max_bytes as u64).saturating_add(1));
    handle
        .read_to_end(&mut buf)
        .map_err(|e| format!("gagal membaca {}: {e}", path.display()))?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    Ok((buf, truncated))
}

fn diff_labels(path: &Path, before_exists: bool) -> (String, String) {
    let rel = path.to_string_lossy().trim_start_matches('/').to_string();
    let new_label = format!("b/{rel}");
    let old_label = if before_exists {
        format!("a/{rel}")
    } else {
        "/dev/null".to_string()
    };
    (old_label, new_label)
}

fn truncate_preview(diff: &str, max: usize) -> String {
    crate::backend::truncate_chars(diff, max)
}

impl Worker {
    /// Shared write path: write file, backup previous content, record diff +
    /// activity + toast. Returns the outcome for the LLM.
    fn finish_file_write(
        &mut self,
        path: &Path,
        raw: &str,
        old_bytes: Option<&[u8]>,
        new_str: &str,
        diff_info: &DiffInfo,
        verb: &str,
    ) -> Result<ToolOutcome, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("gagal membuat folder {}: {e}", parent.display()))?;
            }
        }
        fs::write(path, new_str.as_bytes())
            .map_err(|e| format!("gagal menulis {}: {e}", path.display()))?;
        let before_exists = old_bytes.is_some();
        let backup_path = match old_bytes {
            Some(bytes) => Some(
                diff::backup_file(&self.paths, path, bytes)
                    .map_err(|e| format!("gagal membuat backup: {e}"))?
                    .to_string_lossy()
                    .to_string(),
            ),
            None => None,
        };
        let summary = format!(
            "{} {} (+{} -{})",
            verb,
            path.display(),
            diff_info.added,
            diff_info.removed
        );
        let toast = format!("File diubah: {} (diff & backup tersimpan)", raw);
        let _ = diff::push_diff(
            &self.shared,
            path,
            &diff_info.text,
            &summary,
            before_exists,
            backup_path,
            "file",
            Some(&toast),
        );
        {
            let text = diff_info.text.clone();
            let detail = crate::backend::truncate_chars(&text, 4000);
            let summary2 = summary.clone();
            crate::state::with_shared(&self.shared, |s| {
                s.add_activity(
                    ActivityKind::File,
                    if before_exists {
                        "File diubah"
                    } else {
                        "File dibuat"
                    },
                    summary2,
                    Some(detail),
                    true,
                );
            });
        }
        let content = format!(
            "{}: {}\n{}",
            verb,
            path.display(),
            truncate_preview(&diff_info.text, 2500)
        );
        Ok(ToolOutcome::ok(ActivityKind::File, content, summary))
    }

    pub(crate) fn tool_baca_file(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        // Accept `path` (one file/folder) and/or `paths` (up to 6), deduped.
        let mut raws: Vec<String> = Vec::new();
        if let Some(p) = args.get("path").and_then(|v| v.as_str()) {
            let p = p.trim();
            if !p.is_empty() {
                raws.push(p.to_string());
            }
        }
        if let Some(arr) = args.get("paths").and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(p) = v.as_str() {
                    let p = p.trim();
                    if !p.is_empty() && !raws.iter().any(|x| x == p) {
                        raws.push(p.to_string());
                    }
                }
            }
        }
        if raws.is_empty() {
            return ToolOutcome::err(
                ActivityKind::File,
                "Argumen 'path' atau 'paths' wajib diisi: satu path file/folder, atau array hingga 6 path.",
            );
        }
        if raws.len() > MAX_INGEST_FILES {
            return ToolOutcome::err(
                ActivityKind::File,
                format!(
                    "Terlalu banyak path ({}); maksimal {} file per panggilan baca_file. Bagi menjadi beberapa panggilan.",
                    raws.len(),
                    MAX_INGEST_FILES
                ),
            );
        }
        let raw_label = if raws.len() == 1 {
            raws[0].clone()
        } else {
            format!("{} file", raws.len())
        };
        // Security: reject any sensitive path before reading anything.
        for raw in &raws {
            let path = resolve_path(&cfg.workspace, raw);
            if is_sensitive_path(&cfg.workspace, raw) || path_hits_sensitive(&cfg.workspace, &path)
            {
                let msg = format!(
                    "Akses ditolak: '{}' berada di path sensitif yang diblokir oleh pengaturan.",
                    raw
                );
                crate::state::with_shared(&self.shared, |s| {
                    s.toast(format!("Akses file sensitif ditolak: {}", raw), true)
                });
                return ToolOutcome::err(ActivityKind::File, msg);
            }
        }
        let detail = if raws.len() == 1 {
            format!(
                "Path: {}\nAksi: baca isi file/folder (auto-deteksi format: teks, PDF, Office, gambar, EPUB, email, subtitle, arsip, audio/video)",
                resolve_path(&cfg.workspace, &raws[0]).display()
            )
        } else {
            format!(
                "Path:\n{}\nAksi: baca isi {} file (auto-deteksi format)",
                raws.iter()
                    .map(|r| format!("- {r}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                raws.len()
            )
        };
        if let Err(e) = self.require_permission(
            cfg,
            "file_read",
            &format!("Baca file: {}", raw_label),
            &detail,
        ) {
            return ToolOutcome::err(ActivityKind::File, e);
        }
        // Resolve and verify existence up front so a typo fails cleanly.
        let mut resolved: Vec<(String, PathBuf, fs::Metadata)> = Vec::new();
        for raw in &raws {
            let path = resolve_path(&cfg.workspace, raw);
            match fs::metadata(&path) {
                Ok(md) => resolved.push((raw.clone(), path, md)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return ToolOutcome::err(
                        ActivityKind::File,
                        format!("File tidak ditemukan: '{}' (path: {})", raw, path.display()),
                    );
                }
                Err(e) => {
                    return ToolOutcome::err(
                        ActivityKind::File,
                        format!("Gagal mengakses '{}': {e}", path.display()),
                    );
                }
            }
        }
        let vision =
            cfg.active_profile().map(|p| p.vision).unwrap_or(false) || self.live_brain_enabled();
        let opts = crate::files::ReadOptions {
            allow_images: vision,
            ..Default::default()
        };
        // Overall per-call character budget (each file is capped again by
        // files::ReadOptions); generous enough for long reports/books while
        // keeping tool output + context bounded.
        const MAX_TOTAL_CHARS: usize = 220_000;
        let mut total_chars = 0usize;
        let mut pending: Vec<crate::backend::llm::VisionAttachment> = Vec::new();
        let mut dropped_images = 0usize;
        let mut sections: Vec<String> = Vec::new();
        let mut summaries: Vec<String> = Vec::new();
        let mut ok_count = 0usize;
        let mut failed = 0usize;
        for (raw, path, md) in &resolved {
            if md.is_dir() {
                match dir_listing_text(path) {
                    Ok((total, out)) => {
                        sections.push(format!("## {raw}\n{out}"));
                        summaries.push(format!("folder {raw} ({total} entri)"));
                        ok_count += 1;
                    }
                    Err(e) => {
                        failed += 1;
                        sections.push(format!("## {raw}\nERROR: {e}"));
                        summaries.push(format!("folder {raw}: gagal"));
                    }
                }
                continue;
            }
            // Audio/video: metadata + transcription via configured STT chain.
            if av_kind(path).is_some() {
                match self.read_av_for_model(cfg, path, raw) {
                    Ok((body, summary)) => {
                        sections.push(format!("## {raw}\n{body}"));
                        summaries.push(summary);
                        ok_count += 1;
                    }
                    Err(e) => {
                        failed += 1;
                        sections.push(format!("## {raw}\nERROR: {e}"));
                        summaries.push(format!("{raw}: gagal dibaca"));
                    }
                }
                continue;
            }
            match crate::files::read_path(path, &opts) {
                Ok(out) => {
                    ok_count += 1;
                    // files::ReadOutput.text already includes `Peringatan:` lines
                    // for its warnings; don't duplicate them here.
                    let body = out.text.clone();
                    let mut sec = format!("## {raw}\n{body}");
                    if total_chars + sec.chars().count() > MAX_TOTAL_CHARS {
                        let remaining = MAX_TOTAL_CHARS.saturating_sub(total_chars);
                        sec = crate::backend::truncate_chars(&sec, remaining.max(800));
                        sec.push_str(
                            "\n… (batas total karakter per panggilan baca_file tercapai; baca file ini terpisah untuk sisanya)",
                        );
                    }
                    total_chars += sec.chars().count();
                    sections.push(sec);
                    summaries.push(out.summary.clone());
                    for img in out.images {
                        if pending.len() < MAX_INGEST_IMAGES {
                            pending.push(crate::backend::llm::VisionAttachment {
                                data_url: img.data_url,
                                label: img.label,
                            });
                        } else {
                            dropped_images += 1;
                        }
                    }
                }
                Err(e) => {
                    failed += 1;
                    sections.push(format!("## {raw}\nERROR: {e}"));
                    summaries.push(format!("{raw}: gagal dibaca"));
                }
            }
        }
        if ok_count == 0 {
            return ToolOutcome::err(ActivityKind::File, sections.join("\n\n"));
        }
        let mut content = sections.join("\n\n");
        if failed > 0 {
            content.push_str(&format!(
                "\n\nCatatan: {} dari {} item gagal dibaca (lihat ERROR di atas).",
                failed,
                resolved.len()
            ));
        }
        if !pending.is_empty() && vision {
            content.push_str(&format!(
                "\n\nLampiran gambar ({}):\n{}",
                pending.len(),
                pending
                    .iter()
                    .enumerate()
                    .map(|(i, a)| format!("{}. {}", i + 1, a.label))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            if dropped_images > 0 {
                content.push_str(&format!(
                    "\n… ({} gambar lain tidak dilampirkan: batas {} gambar per panggilan)",
                    dropped_images, MAX_INGEST_IMAGES
                ));
            }
            content.push_str(
                "\nGambar-gambar tersebut dikirim ke model pada pesan berikutnya (urut sesuai daftar); gunakan untuk menjawab.",
            );
            self.pending_images = pending;
        } else if !vision {
            // `allow_images=false` already prevented attachments; never queue
            // images for a model that cannot see them.
            pending.clear();
        }
        let summary = if summaries.len() == 1 {
            summaries[0].clone()
        } else {
            format!(
                "{} file: {}",
                summaries.len(),
                crate::backend::truncate_exact(&summaries.join("; "), 180)
            )
        };
        ToolOutcome::ok(ActivityKind::File, content, summary)
    }

    pub(crate) fn tool_tulis_file(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let raw = args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if raw.is_empty() {
            return ToolOutcome::err(ActivityKind::File, "Argumen 'path' wajib diisi.");
        }
        let Some(content) = args.get("content").and_then(|v| v.as_str()) else {
            return ToolOutcome::err(
                ActivityKind::File,
                "Argumen 'content' wajib diisi (string; boleh string kosong).",
            );
        };
        let path = resolve_path(&cfg.workspace, &raw);
        if is_sensitive_path(&cfg.workspace, &raw) || path_hits_sensitive(&cfg.workspace, &path) {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Akses file sensitif ditolak: {}", raw), true)
            });
            return ToolOutcome::err(
                ActivityKind::File,
                format!(
                    "Akses ditolak: '{}' berada di path sensitif yang diblokir oleh pengaturan.",
                    raw
                ),
            );
        }
        let existing = match fs::metadata(&path) {
            Ok(md) if md.is_dir() => {
                return ToolOutcome::err(
                    ActivityKind::File,
                    format!(
                        "'{}' adalah folder; tulis_file hanya untuk file.",
                        path.display()
                    ),
                );
            }
            Ok(md) if md.is_file() => Some(md),
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return ToolOutcome::err(
                    ActivityKind::File,
                    format!("Gagal memeriksa '{}': {e}", path.display()),
                );
            }
        };
        if content.len() as u64 > MAX_TEXT_FILE_BYTES {
            return ToolOutcome::err(
                ActivityKind::File,
                format!(
                    "Konten terlalu besar ({} byte; maks {} MB) untuk tulis_file. Pecah menjadi beberapa file atau gunakan bash.",
                    content.len(),
                    MAX_TEXT_FILE_BYTES / (1024 * 1024)
                ),
            );
        }
        let old_bytes: Option<Vec<u8>> = match &existing {
            Some(md) => {
                if md.len() > MAX_TEXT_FILE_BYTES {
                    return ToolOutcome::err(
                        ActivityKind::File,
                        format!(
                            "File lama '{}' terlalu besar ({} MB; maks {} MB) untuk ditulis lewat tulis_file agar backup & diff tetap utuh. Gunakan bash (dengan konfirmasi) atau pecah file.",
                            path.display(),
                            md.len() / (1024 * 1024),
                            MAX_TEXT_FILE_BYTES / (1024 * 1024)
                        ),
                    );
                }
                let cap = md.len() as usize;
                match read_limited(&path, cap) {
                    Ok((b, _)) => Some(b),
                    Err(e) => {
                        return ToolOutcome::err(
                            ActivityKind::File,
                            format!("Gagal membaca file lama '{}': {e}", path.display()),
                        );
                    }
                }
            }
            None => None,
        };
        let old_str = old_bytes
            .as_ref()
            .map(|b| String::from_utf8_lossy(b).to_string())
            .unwrap_or_default();
        let before_exists = old_bytes.is_some();
        if let Some(b) = &old_bytes {
            if b.as_slice() == content.as_bytes() {
                return ToolOutcome::ok(
                    ActivityKind::File,
                    format!(
                        "Tidak ada perubahan: isi '{}' sudah sama; file tidak ditulis.",
                        path.display()
                    ),
                    format!("{} (tidak berubah)", raw),
                );
            }
        }
        let (old_label, new_label) = diff_labels(&path, before_exists);
        let diff_info = diff::make_diff(&old_str, content, &old_label, &new_label);
        let preview = truncate_preview(&diff_info.text, 3000);
        let mode = if before_exists {
            "ubah file yang ada"
        } else {
            "buat file baru"
        };
        let title = format!("Tulis file: {}", raw);
        let detail = format!(
            "Path: {}\nMode: {}\nPerubahan: +{} -{} baris\n\n{}",
            path.display(),
            mode,
            diff_info.added,
            diff_info.removed,
            preview
        );
        if let Err(e) = self.require_permission(cfg, "file_write", &title, &detail) {
            return ToolOutcome::err(ActivityKind::File, e);
        }
        match self.finish_file_write(
            &path,
            &raw,
            old_bytes.as_deref(),
            content,
            &diff_info,
            "File ditulis",
        ) {
            Ok(o) => o,
            Err(e) => ToolOutcome::err(ActivityKind::File, e),
        }
    }

    pub(crate) fn tool_edit_file(&mut self, cfg: &Config, args: &Value) -> ToolOutcome {
        let raw = args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if raw.is_empty() {
            return ToolOutcome::err(ActivityKind::File, "Argumen 'path' wajib diisi.");
        }
        let Some(old_text) = args.get("old_text").and_then(|v| v.as_str()) else {
            return ToolOutcome::err(ActivityKind::File, "Argumen 'old_text' wajib diisi.");
        };
        let Some(new_text) = args.get("new_text").and_then(|v| v.as_str()) else {
            return ToolOutcome::err(
                ActivityKind::File,
                "Argumen 'new_text' wajib diisi (boleh string kosong untuk menghapus).",
            );
        };
        if old_text.is_empty() {
            return ToolOutcome::err(
                ActivityKind::File,
                "old_text tidak boleh kosong; gunakan tulis_file untuk menulis ulang file.",
            );
        }
        let path = resolve_path(&cfg.workspace, &raw);
        if is_sensitive_path(&cfg.workspace, &raw) || path_hits_sensitive(&cfg.workspace, &path) {
            crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Akses file sensitif ditolak: {}", raw), true)
            });
            return ToolOutcome::err(
                ActivityKind::File,
                format!(
                    "Akses ditolak: '{}' berada di path sensitif yang diblokir oleh pengaturan.",
                    raw
                ),
            );
        }
        match fs::metadata(&path) {
            Ok(md) if md.is_file() && md.len() > MAX_TEXT_FILE_BYTES => {
                return ToolOutcome::err(
                    ActivityKind::File,
                    format!(
                        "File '{}' terlalu besar ({} MB; maks {} MB) untuk edit_file. Gunakan bash atau pecah file.",
                        path.display(),
                        md.len() / (1024 * 1024),
                        MAX_TEXT_FILE_BYTES / (1024 * 1024)
                    ),
                );
            }
            _ => {}
        }
        let old_bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return ToolOutcome::err(
                    ActivityKind::File,
                    format!(
                        "File tidak ditemukan: '{}' ({}). Gunakan tulis_file untuk membuat file baru.",
                        raw,
                        path.display()
                    ),
                );
            }
            Err(e) => {
                return ToolOutcome::err(
                    ActivityKind::File,
                    format!("Gagal membaca '{}': {e}", path.display()),
                );
            }
        };
        let old_str = match String::from_utf8(old_bytes.clone()) {
            Ok(s) => s,
            Err(_) => {
                return ToolOutcome::err(
                    ActivityKind::File,
                    format!(
                        "'{}' bukan teks UTF-8; edit_file tidak mendukung file biner.",
                        raw
                    ),
                );
            }
        };
        let count = old_str.matches(old_text).count();
        if count == 0 {
            return ToolOutcome::err(
                ActivityKind::File,
                format!(
                    "old_text tidak ditemukan di '{}'. Baca ulang file dengan baca_file dan pastikan old_text persis sama (termasuk spasi/indentasi/baris baru).",
                    path.display()
                ),
            );
        }
        if count > 1 {
            return ToolOutcome::err(
                ActivityKind::File,
                format!(
                    "old_text ditemukan {} kali di '{}'; harus tepat satu. Sertakan konteks lebih unik (beberapa baris di sekitarnya).",
                    count,
                    path.display()
                ),
            );
        }
        let new_str = old_str.replacen(old_text, new_text, 1);
        if new_str == old_str {
            return ToolOutcome::ok(
                ActivityKind::File,
                format!(
                    "Tidak ada perubahan pada '{}'; old_text dan new_text sama.",
                    path.display()
                ),
                format!("{} (tidak berubah)", raw),
            );
        }
        let (old_label, new_label) = diff_labels(&path, true);
        let diff_info = diff::make_diff(&old_str, &new_str, &old_label, &new_label);
        let preview = truncate_preview(&diff_info.text, 3000);
        let title = format!("Edit file: {}", raw);
        let detail = format!(
            "Path: {}\nPerubahan: +{} -{} baris\n\n{}",
            path.display(),
            diff_info.added,
            diff_info.removed,
            preview
        );
        if let Err(e) = self.require_permission(cfg, "file_write", &title, &detail) {
            return ToolOutcome::err(ActivityKind::File, e);
        }
        match self.finish_file_write(
            &path,
            &raw,
            Some(&old_bytes),
            &new_str,
            &diff_info,
            "File diedit",
        ) {
            Ok(o) => o,
            Err(e) => ToolOutcome::err(ActivityKind::File, e),
        }
    }
}

/// Maximum files read in a single `baca_file(paths=[...])` call.
const MAX_INGEST_FILES: usize = 6;
/// Maximum vision images attached from one `baca_file` call.
const MAX_INGEST_IMAGES: usize = 6;

/// List a directory for `baca_file` (names, dirs with trailing slash, capped).
fn dir_listing_text(path: &Path) -> Result<(usize, String), String> {
    let mut entries: Vec<String> = Vec::new();
    let rd = fs::read_dir(path)
        .map_err(|e| format!("Gagal membaca folder '{}': {e}", path.display()))?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push(if is_dir { format!("{name}/") } else { name });
    }
    entries.sort();
    let total = entries.len();
    let shown: Vec<String> = entries.iter().take(300).cloned().collect();
    let mut out = format!(
        "Direktori {} ({} entri):\n{}",
        path.display(),
        total,
        shown.join("\n")
    );
    if total > shown.len() {
        out.push_str(&format!(
            "\n… ({} entri lain tidak ditampilkan)",
            total - shown.len()
        ));
    }
    Ok((total, out))
}

// ───────────────────────── audio/video ingestion helpers ──────────────────
// Used by `baca_file` for audio and video files: metadata via the existing
// ffprobe-backed media probes, audio extracted with ffmpeg to 16 kHz mono and
// transcribed through the configured STT chain (Gemini → Groq → local
// Whisper). Chunked so long recordings stay within cloud request sizes.

/// Default transcription cap for one audio/video file (10 minutes).
const MAX_AV_SECONDS: f64 = 600.0;
/// Longest audio chunk sent per STT request (4 minutes ≈ 7.7 MB WAV).
const AV_CHUNK_SECONDS: usize = 240;
/// When only local Whisper is available (no cloud STT key), cap transcription
/// to 2 minutes: CPU-only Whisper is far too slow for long recordings.
const AV_LOCAL_ONLY_SECONDS: usize = 120;

/// Classify a path as audio/video using content sniffing first, then extension.
/// Returns `Some(true)` for video, `Some(false)` for audio, `None` otherwise.
fn av_kind(path: &Path) -> Option<bool> {
    match crate::media::sniff_local(path) {
        crate::media::MediaKind::Video => return Some(true),
        crate::media::MediaKind::Audio => return Some(false),
        _ => {}
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    const VIDEO: &[&str] = &[
        "mp4", "mkv", "webm", "mov", "avi", "flv", "m4v", "ts", "3gp", "mpg", "mpeg", "ogv", "wmv",
        "mts", "m2ts",
    ];
    const AUDIO: &[&str] = &[
        "mp3", "wav", "ogg", "flac", "m4a", "aac", "opus", "wma", "amr", "aiff", "aif", "oga",
        "mka", "mid", "midi",
    ];
    if VIDEO.contains(&ext.as_str()) {
        Some(true)
    } else if AUDIO.contains(&ext.as_str()) {
        Some(false)
    } else {
        None
    }
}

fn av_time(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Decode the first `max_secs` of a file's audio to 16 kHz mono f32 with ffmpeg.
fn extract_audio_16k(path: &Path, max_secs: f64) -> Result<Vec<f32>, String> {
    let ffmpeg =
        crate::backend::proc::resolve_binary("ffmpeg").unwrap_or_else(|| PathBuf::from("ffmpeg"));
    let out = Command::new(&ffmpeg)
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args([
            "-t",
            &format!("{max_secs:.1}"),
            "-vn",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-f",
            "f32le",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("ffmpeg tidak bisa dijalankan untuk mengekstrak audio: {e}"))?;
    if !out.status.success() && out.stdout.is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.trim();
        return Err(format!(
            "Gagal mengekstrak audio dari '{}': {}",
            path.display(),
            if msg.is_empty() {
                format!("ffmpeg exit {:?}", out.status.code())
            } else {
                msg.chars().take(300).collect()
            }
        ));
    }
    let max_bytes = ((max_secs.ceil() as usize) + 2) * 16_000 * 4;
    let bytes = &out.stdout[..out.stdout.len().min(max_bytes)];
    let mut samples: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // ffmpeg f32le output is already normalized; guard against rare NaN/inf.
    for s in samples.iter_mut() {
        if !s.is_finite() {
            *s = 0.0;
        }
    }
    if samples.is_empty() {
        return Err(format!(
            "Tidak ada audio yang bisa diekstrak dari '{}' (file tanpa audio stream atau rusak).",
            path.display()
        ));
    }
    Ok(samples)
}

impl Worker {
    /// Read an audio/video file for the model: metadata + transcription.
    /// Returns `(body_text, summary)`; errors are actionable strings.
    fn read_av_for_model(
        &mut self,
        cfg: &Config,
        path: &Path,
        raw: &str,
    ) -> Result<(String, String), String> {
        let is_video = av_kind(path).unwrap_or(false);
        let mut lines: Vec<String> = Vec::new();
        let kind_label = if is_video { "video" } else { "audio" };
        let duration_s: Option<f64>;
        let mut has_audio = true;
        let format_label: String;
        if is_video {
            match crate::media::video::probe_file(path) {
                Ok(p) => {
                    format_label = p.format.clone();
                    duration_s = p.duration_s;
                    has_audio = p.has_audio;
                    let dims = match (p.width, p.height) {
                        (Some(w), Some(h)) => format!("{w}×{h}"),
                        _ => "?".into(),
                    };
                    lines.push(format!(
                        "Video {} · {} · {} · audio: {}",
                        p.format,
                        dims,
                        p.duration_s.map(av_time).unwrap_or_else(|| "?".into()),
                        if p.has_audio { "ya" } else { "tidak" }
                    ));
                    if let Some(t) = &p.title {
                        lines.push(format!("Judul: {t}"));
                    }
                }
                Err(e) => {
                    return Err(format!(
                        "Gagal membaca metadata video '{}': {}",
                        raw, e.message
                    ));
                }
            }
        } else {
            match crate::media::audio::probe_file(path) {
                Ok(p) => {
                    format_label = p.format.clone();
                    duration_s = p.duration_s;
                    let mut parts = vec![format!(
                        "Audio {} · {}",
                        p.format,
                        p.duration_s.map(av_time).unwrap_or_else(|| "?".into())
                    )];
                    if let Some(r) = p.sample_rate {
                        parts.push(format!("{r} Hz"));
                    }
                    if let Some(c) = p.channels {
                        parts.push(format!("{c} ch"));
                    }
                    lines.push(parts.join(" · "));
                    if let Some(t) = &p.title {
                        lines.push(format!("Judul: {t}"));
                    }
                    if let Some(a) = &p.artist {
                        lines.push(format!("Artis: {a}"));
                    }
                }
                Err(e) => {
                    return Err(format!(
                        "Gagal membaca metadata audio '{}': {}",
                        raw, e.message
                    ));
                }
            }
        }

        // How much audio may we transcribe? Cloud STT handles 10 minutes in
        // 4-minute chunks; local-only Whisper is capped at 2 minutes.
        let cloud_cfg = crate::voice::cloud_stt_config_for(&cfg.voice);
        let cloud_available = !crate::stt::cloud_plan(&cloud_cfg).is_empty();
        let cap_secs = if cloud_available {
            MAX_AV_SECONDS
        } else {
            AV_LOCAL_ONLY_SECONDS as f64
        };
        let cap_note = if !cloud_available && duration_s.unwrap_or(0.0) > cap_secs {
            format!(
                "Catatan: tidak ada API key cloud STT (Gemini/Groq), jadi hanya {} pertama yang ditranskripsi dengan Whisper lokal (pasang key cloud untuk audio lebih panjang).",
                av_time(cap_secs)
            )
        } else if duration_s.unwrap_or(0.0) > cap_secs {
            format!(
                "Catatan: hanya {} pertama yang ditranskripsi (batas {}).",
                av_time(cap_secs),
                av_time(cap_secs)
            )
        } else {
            String::new()
        };

        let mut body = lines.join("\n");
        if !has_audio {
            body.push_str("\nTidak ada audio stream; transkripsi dilewati.");
            return Ok((
                body,
                format!(
                    "{} {} ({} {}, tanpa audio)",
                    kind_label,
                    raw,
                    format_label,
                    duration_s.map(av_time).unwrap_or_default()
                ),
            ));
        }

        let samples = extract_audio_16k(path, cap_secs)?;
        let audio_secs = samples.len() as f64 / 16_000.0;
        let chunk_samples = AV_CHUNK_SECONDS * 16_000;
        let chunks: Vec<&[f32]> = samples.chunks(chunk_samples).collect();
        let mut parts: Vec<String> = Vec::new();
        let mut engines: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            if chunk.len() < 1_600 {
                continue;
            }
            match crate::voice::transcribe_detailed(&self.shared, &self.paths, &cfg.voice, chunk) {
                Ok(t) => {
                    if !engines.iter().any(|e| e == &t.engine) {
                        engines.push(t.engine.clone());
                    }
                    let text = t.text.trim();
                    if !text.is_empty() {
                        if chunks.len() > 1 {
                            parts.push(format!("[Bagian {}/{}] {}", i + 1, chunks.len(), text));
                        } else {
                            parts.push(text.to_string());
                        }
                    }
                }
                Err(e) => errors.push(format!("bagian {}: {e}", i + 1)),
            }
        }
        let engine_label = if engines.is_empty() {
            "tidak ada".to_string()
        } else {
            engines.join("+")
        };
        if parts.is_empty() && !errors.is_empty() {
            return Err(format!(
                "Transkripsi '{}' gagal: {}",
                raw,
                crate::backend::truncate_exact(&errors.join("; "), 300)
            ));
        }
        body.push_str(&format!(
            "\nTranskripsi ({} audio, engine: {}):\n{}",
            av_time(audio_secs),
            engine_label,
            if parts.is_empty() {
                "(tidak ada suara yang dikenali)".to_string()
            } else {
                parts.join("\n\n")
            }
        ));
        if !errors.is_empty() {
            body.push_str(&format!(
                "\nCatatan: {} bagian gagal ditranskripsi: {}",
                errors.len(),
                crate::backend::truncate_exact(&errors.join("; "), 200)
            ));
        }
        if !cap_note.is_empty() {
            body.push_str(&format!("\n{cap_note}"));
        }
        let summary = format!(
            "{} {} ({}, {}, transkripsi: {})",
            kind_label,
            raw,
            format_label,
            duration_s
                .map(av_time)
                .unwrap_or_else(|| av_time(audio_secs)),
            engine_label
        );
        Ok((body, summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WorkspaceConfig;

    fn cfg() -> WorkspaceConfig {
        WorkspaceConfig::default()
    }

    #[test]
    fn bash_sensitive_guard_allows_skills_dir_but_blocks_config() {
        let c = cfg();
        let home = std::env::var("HOME").unwrap_or_default();
        assert!(
            command_touches_sensitive(
                &c,
                &format!("python3 {home}/.config/xyrion/skills/lokasi/run.py")
            ) == false
        );
        assert!(command_touches_sensitive(&c, "ls ~/.config/xyrion/skills/lokasi") == false);
        assert!(command_touches_sensitive(
            &c,
            "cat ~/.config/xyrion/config.toml"
        ));
        assert!(command_touches_sensitive(
            &c,
            "cat ~/.config/xyrion/skills/../config.toml"
        ));
        assert!(command_touches_sensitive(
            &c,
            "cp ~/.config/xyrion/skills/lokasi/run.py ~/.config/xyrion/config.toml"
        ));
        assert!(command_touches_sensitive(&c, "cat ~/.ssh/id_rsa"));
        // Ordinary commands are untouched.
        assert!(!command_touches_sensitive(&c, "ls -la /tmp && df -h"));
    }
}
