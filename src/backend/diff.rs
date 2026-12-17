//! Unified diffs, backups and directory history used by file edits and skills.

use crate::config::AppPaths;
use crate::state::{DiffEntry, Shared};
use std::fs;
use std::path::{Path, PathBuf};

/// Unified diff plus line statistics.
#[derive(Clone, Debug)]
pub struct DiffInfo {
    pub text: String,
    pub added: usize,
    pub removed: usize,
}

fn clean_label(label: &str) -> String {
    label.replace('\t', " ").replace('\n', " ")
}

/// Build a unified diff (3 lines of context) between `old` and `new`.
pub fn make_diff(old: &str, new: &str, old_label: &str, new_label: &str) -> DiffInfo {
    let diff = similar::TextDiff::from_lines(old, new);
    let mut added = 0usize;
    let mut removed = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    let text = diff
        .unified_diff()
        .context_radius(3)
        .header(&clean_label(old_label), &clean_label(new_label))
        .to_string();
    DiffInfo {
        text,
        added,
        removed,
    }
}

fn short_id() -> String {
    let s = uuid::Uuid::new_v4().simple().to_string();
    s.chars().take(8).collect()
}

fn sanitize_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
        if out.len() >= 64 {
            break;
        }
    }
    if out.is_empty() {
        "file".into()
    } else {
        out
    }
}

/// Push a diff entry into shared state (bounded history of 120 entries).
pub fn push_diff(
    shared: &Shared,
    path: &Path,
    diff: &str,
    summary: &str,
    before_exists: bool,
    backup_path: Option<String>,
    source: &str,
    prompt_note: Option<&str>,
) -> u64 {
    let path_str = path.to_string_lossy().to_string();
    let summary = summary.to_string();
    let diff = diff.to_string();
    let source = source.to_string();
    let prompt_note = prompt_note.map(|s| s.to_string());
    crate::state::with_shared(shared, |s| {
        let id = s.next_id();
        let now = chrono::Local::now().format("%H:%M:%S").to_string();
        s.diffs.push(DiffEntry {
            id,
            time: now,
            path: path_str.clone(),
            summary: summary.clone(),
            diff: diff.clone(),
            before_exists,
            backup_path,
            source,
            rolled_back: false,
        });
        let max = 120usize;
        if s.diffs.len() > max {
            let excess = s.diffs.len() - max;
            s.diffs.drain(0..excess);
        }
        if let Some(note) = prompt_note {
            s.toast(note, false);
        }
        id
    })
}

/// Save previous file bytes under `paths.backups_dir()`. Returns the backup path.
pub fn backup_file(paths: &AppPaths, target: &Path, previous: &[u8]) -> Result<PathBuf, String> {
    let dir = paths.backups_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("gagal membuat folder backup: {e}"))?;
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let base = target
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let file_name = format!("{}-{}-{}", ts, short_id(), sanitize_name(&base));
    let dest = dir.join(file_name);
    fs::write(&dest, previous)
        .map_err(|e| format!("gagal menulis backup {}: {e}", dest.display()))?;
    Ok(dest)
}

fn copy_dir_contents(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("gagal membuat folder {}: {e}", dst.display()))?;
    let entries =
        fs::read_dir(src).map_err(|e| format!("gagal membaca folder {}: {e}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("gagal membaca isi folder: {e}"))?;
        let from = entry.path();
        let name = entry.file_name();
        let to = dst.join(&name);
        let ft = entry
            .file_type()
            .map_err(|e| format!("gagal memeriksa {}: {e}", from.display()))?;
        if ft.is_dir() {
            copy_dir_contents(&from, &to)?;
        } else if ft.is_file() {
            fs::copy(&from, &to).map_err(|e| format!("gagal menyalin {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

/// Copy a skill directory into `paths.skills_history_dir()/<slug>/<timestamp>/`.
pub fn backup_skill_dir(paths: &AppPaths, slug: &str, dir: &Path) -> Result<PathBuf, String> {
    let base = paths.skills_history_dir().join(slug);
    fs::create_dir_all(&base).map_err(|e| format!("gagal membuat folder riwayat skill: {e}"))?;
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let mut dest = base.join(&ts);
    let mut n = 1;
    while dest.exists() {
        dest = base.join(format!("{}-{}", ts, n));
        n += 1;
        if n > 100 {
            break;
        }
    }
    copy_dir_contents(dir, &dest)?;
    Ok(dest)
}

/// Replace the contents of `dst` with the contents of `src` (used for skill
/// rollbacks). Missing `dst` is created.
pub fn replace_dir_contents(dst: &Path, src: &Path) -> Result<(), String> {
    if !src.is_dir() {
        return Err(format!("backup tidak ditemukan: {}", src.display()));
    }
    if dst.exists() {
        fs::remove_dir_all(dst)
            .map_err(|e| format!("gagal membersihkan {}: {e}", dst.display()))?;
    }
    copy_dir_contents(src, dst)
}

/// Remove a file, or a directory recursively when `path` is a directory.
pub fn remove_path(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(md) => {
            if md.is_dir() {
                fs::remove_dir_all(path)
                    .map_err(|e| format!("gagal menghapus folder {}: {e}", path.display()))
            } else {
                fs::remove_file(path)
                    .map_err(|e| format!("gagal menghapus file {}: {e}", path.display()))
            }
        }
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("gagal memeriksa {}: {e}", path.display())),
    }
}

/// Restore a file diff entry from its backup (or delete the file when new).
pub fn rollback_file_entry(paths: &AppPaths, entry: &DiffEntry) -> Result<(), String> {
    let target = PathBuf::from(&entry.path);
    if entry.before_exists {
        let backup = entry
            .backup_path
            .as_ref()
            .ok_or_else(|| "entri diff tidak punya path backup".to_string())?;
        let data = fs::read(backup).map_err(|e| format!("gagal membaca backup {}: {e}", backup))?;
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("gagal membuat folder {}: {e}", parent.display()))?;
            }
        }
        fs::write(&target, data)
            .map_err(|e| format!("gagal memulihkan {}: {e}", target.display()))?;
        Ok(())
    } else {
        remove_path(&target)
    }
    .map_err(|e| {
        let _ = paths;
        e
    })
}

/// Restore a skill diff entry: copy the backed-up skill directory back, or
/// remove the skill directory when the diff created it.
pub fn rollback_skill_entry(entry: &DiffEntry) -> Result<(), String> {
    let entry_path = PathBuf::from(&entry.path);
    let skill_dir = entry_path
        .parent()
        .ok_or_else(|| format!("path skill tidak valid: {}", entry.path))?
        .to_path_buf();
    if entry.before_exists {
        let backup = entry
            .backup_path
            .as_ref()
            .ok_or_else(|| "entri diff skill tidak punya folder backup".to_string())?;
        replace_dir_contents(&skill_dir, Path::new(backup))
    } else {
        remove_path(&skill_dir)
    }
}
