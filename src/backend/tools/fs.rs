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
        let raw = args
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if raw.is_empty() {
            return ToolOutcome::err(ActivityKind::File, "Argumen 'path' wajib diisi.");
        }
        let path = resolve_path(&cfg.workspace, &raw);
        if is_sensitive_path(&cfg.workspace, &raw) || path_hits_sensitive(&cfg.workspace, &path) {
            let msg = format!(
                "Akses ditolak: '{}' berada di path sensitif yang diblokir oleh pengaturan.",
                raw
            );
            crate::state::with_shared(&self.shared, |s| {
                s.toast(format!("Akses file sensitif ditolak: {}", raw), true)
            });
            return ToolOutcome::err(ActivityKind::File, msg);
        }
        if let Err(e) = self.require_permission(
            cfg,
            "file_read",
            &format!("Baca file: {}", raw),
            &format!("Path: {}\nAksi: baca isi file/folder", path.display()),
        ) {
            return ToolOutcome::err(ActivityKind::File, e);
        }
        let max_chars = cfg.workspace.max_output_chars.max(1000);
        let md = match fs::metadata(&path) {
            Ok(md) => md,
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
        };
        if md.is_dir() {
            let mut entries: Vec<String> = Vec::new();
            match fs::read_dir(&path) {
                Ok(rd) => {
                    for entry in rd.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                        entries.push(if is_dir { format!("{name}/") } else { name });
                    }
                }
                Err(e) => {
                    return ToolOutcome::err(
                        ActivityKind::File,
                        format!("Gagal membaca folder '{}': {e}", path.display()),
                    );
                }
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
            return ToolOutcome::ok(
                ActivityKind::File,
                out,
                format!("folder {} ({} entri)", raw, total),
            );
        }
        let byte_cap = max_chars.saturating_mul(4).saturating_add(8192);
        let (bytes, _truncated_bytes) = match read_limited(&path, byte_cap) {
            Ok(v) => v,
            Err(e) => return ToolOutcome::err(ActivityKind::File, e),
        };
        if bytes.iter().take(2048).any(|b| *b == 0) {
            return ToolOutcome::err(
                ActivityKind::File,
                format!(
                    "File '{}' tampak biner ({} byte) dan tidak ditampilkan sebagai teks.",
                    raw,
                    md.len()
                ),
            );
        }
        let text = String::from_utf8_lossy(&bytes).to_string();
        let truncated = md.len() as usize > bytes.len();
        let mut out = if text.trim().is_empty() {
            "(file kosong)".to_string()
        } else {
            text
        };
        if truncated {
            out = crate::backend::truncate_chars(&out, max_chars);
            out.push_str(&format!(
                "\n… (terpotong; ukuran file {} byte, batas output {} karakter)",
                md.len(),
                max_chars
            ));
        }
        let lines = out.lines().count();
        ToolOutcome::ok(
            ActivityKind::File,
            out,
            format!("{} ({} baris, {} byte)", raw, lines, md.len()),
        )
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
