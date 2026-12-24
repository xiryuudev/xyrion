//! Q4: periodic backup + restore (DB, config, skills, wake model/metrics).
//!
//! A backup is one directory `<target>/YYYYMMDD-HHMMSS/` containing:
//!
//! ```text
//! MANIFEST.txt                  header + sha256 for every file below
//! xyrion.db                     online copy via `sqlite3 .backup` (VACUUM INTO fallback)
//! config.toml                   ~/.config/xyrion/config.toml (mode 0600)
//! skills/...                    ~/.config/xyrion/skills/
//! models/wake-custom/model.json
//! models/wake-custom/metrics.json
//! wake-training/...             only with include_recordings (opt-in; large)
//! ```
//!
//! Never included: whisper/piper/kws models, `wake-venv/`, `media-cache/`,
//! `screenshots/`, `target/`, anything else outside the list above.
//!
//! Default target is `/mnt/xiryuudrive/xyrion-backup` (or `XYRION_BACKUP_DIR`,
//! or `Config::backup.dir` via the `*_with_config` helpers / `target_for_config`).
//! Before writing to the default target we check `/mnt/xiryuudrive` is actually
//! mounted and return a clear error when it is not. Rotation keeps the newest
//! `keep` (default 14) `YYYYMMDD-HHMMSS` directories; everything else in the
//! target root (e.g. `pre-restore-*`) is left alone.
//!
//! Restore:
//! - refuses while the app socket is actively accepting connections
//!   (`app_is_running`), because replacing the DB under a live process is unsafe;
//! - resolves the stamp exactly or by unique prefix (`20261221`, `20261221-2145`);
//! - verifies every manifest sha256 **before** touching any user file;
//! - makes a local pre-restore backup (`<data>/backups/pre-restore-<ts>/`) of the
//!   current DB/config/skills/model, then copies the snapshot back (atomic
//!   rename for DB/config; skills/training are merged, extra current files are
//!   not deleted — they remain in the pre-restore backup);
//! - the app must be restarted afterwards so it reloads DB/config/model.
//!
//! All functions have testable variants that take an explicit destination /
//! source root and never touch the real `~/.local/share/xyrion` or `/mnt`.

use crate::config::{expand_tilde, AppPaths, Config};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Default external backup target (plan Q4).
pub const DEFAULT_BACKUP_TARGET: &str = "/mnt/xiryuudrive/xyrion-backup";
/// External drive mount point checked before touching the default target.
pub const EXTERNAL_MOUNT: &str = "/mnt/xiryuudrive";
/// Number of newest `YYYYMMDD-HHMMSS` backups kept by default.
pub const DEFAULT_KEEP: usize = 14;
/// Manifest file name inside each backup directory.
pub const MANIFEST_NAME: &str = "MANIFEST.txt";
/// First line of `MANIFEST.txt`.
pub const MANIFEST_HEADER: &str = "xyrion-backup v1";

/// Result of a backup or restore run.
///
/// - backup: `dir` is the new backup directory; `files` are paths relative to
///   it (including `MANIFEST.txt`); `skipped` explains what was intentionally
///   not included (or missing); `bytes` is the total size written.
/// - restore: `dir` is the backup directory that was restored from; `files`
///   are restored logical paths (`xyrion.db`, `config.toml`, `skills/...`,
///   `models/wake-custom/...`, optional `wake-training/...`); `skipped` lists
///   items missing from the snapshot / not restored; `pre_restore` is the
///   local pre-restore backup directory (if there was anything to save).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BackupReport {
    pub dir: String,
    pub files: Vec<String>,
    pub skipped: Vec<String>,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_restore: Option<String>,
}

/// Alias kept for callers that used the earlier placeholder name.
pub type ApproxReport = BackupReport;

/// Summary of one backup directory, as returned by [`list_backups`] /
/// [`list_backups_in`] (newest first).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BackupInfo {
    /// Directory name (`YYYYMMDD-HHMMSS`).
    pub stamp: String,
    /// Full path to the backup directory.
    pub dir: String,
    /// Creation timestamp from the manifest (falls back to directory mtime).
    pub created_at: String,
    /// App version recorded in the manifest (`""` when no manifest).
    pub app_version: String,
    /// Total size of the backup directory in bytes.
    pub bytes: u64,
    /// Number of files in the snapshot (manifest entries + MANIFEST.txt).
    pub files: usize,
    pub has_db: bool,
    pub has_model: bool,
    pub include_recordings: bool,
}

// ───────────────────────────── public API ────────────────────────────────────

/// Default backup target: `XYRION_BACKUP_DIR` env override, else
/// [`DEFAULT_BACKUP_TARGET`].
pub fn default_target() -> PathBuf {
    if let Ok(dir) = std::env::var("XYRION_BACKUP_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return expand_tilde(dir);
        }
    }
    PathBuf::from(DEFAULT_BACKUP_TARGET)
}

/// Effective target for a loaded [`Config`]: `XYRION_BACKUP_DIR` wins (useful
/// for tests/smoke runs), then `[backup] dir`, then [`DEFAULT_BACKUP_TARGET`].
pub fn target_for_config(cfg: &Config) -> PathBuf {
    if let Ok(dir) = std::env::var("XYRION_BACKUP_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return expand_tilde(dir);
        }
    }
    let dir = cfg.backup.dir.trim();
    if dir.is_empty() {
        PathBuf::from(DEFAULT_BACKUP_TARGET)
    } else {
        expand_tilde(dir)
    }
}

/// Effective rotation count for a loaded [`Config`] (clamped to at least 1).
pub fn keep_for_config(cfg: &Config) -> usize {
    (cfg.backup.keep.max(1)) as usize
}

/// Backup to the default target (`XYRION_BACKUP_DIR` or `/mnt/xiryuudrive/...`),
/// keeping the newest 14 backups.
pub fn backup_now(paths: &AppPaths, include_recordings: bool) -> Result<BackupReport, String> {
    backup_to_keep(paths, &default_target(), include_recordings, DEFAULT_KEEP)
}

/// Backup using `[backup]` from the loaded config (`dir`, `include_recordings`,
/// `keep`).
pub fn backup_now_with_config(paths: &AppPaths, cfg: &Config) -> Result<BackupReport, String> {
    backup_to_keep(
        paths,
        &target_for_config(cfg),
        cfg.backup.include_recordings,
        keep_for_config(cfg),
    )
}

/// Backup into `dest_root/<YYYYMMDD-HHMMSS>/`, keeping the newest 14 backups.
pub fn backup_to(
    paths: &AppPaths,
    dest_root: &Path,
    include_recordings: bool,
) -> Result<BackupReport, String> {
    backup_to_keep(paths, dest_root, include_recordings, DEFAULT_KEEP)
}

/// Backup into `dest_root/<YYYYMMDD-HHMMSS>/`, keeping `keep` newest backups.
pub fn backup_to_keep(
    paths: &AppPaths,
    dest_root: &Path,
    include_recordings: bool,
    keep: usize,
) -> Result<BackupReport, String> {
    ensure_backup_root(dest_root)?;
    let mut stamp = time_stamp();
    let mut dir = dest_root.join(&stamp);
    // Two backups within the same second: wait for the next second so the
    // directory name stays a sortable `YYYYMMDD-HHMMSS` stamp.
    for _ in 0..12 {
        if !dir.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        stamp = time_stamp();
        dir = dest_root.join(&stamp);
    }
    if dir.exists() {
        return Err(format!(
            "direktori backup {} sudah ada; coba lagi sebentar",
            dir.display()
        ));
    }
    let report = backup_into_dir(paths, &dir, include_recordings, &stamp)?;
    rotate_backups(dest_root, keep.max(1));
    Ok(report)
}

/// List backups in the default target, newest first. Returns an empty list
/// when the target does not exist / is not mounted.
pub fn list_backups() -> Vec<BackupInfo> {
    list_backups_in(&default_target())
}

/// List backups in `root`, newest first. Missing root → empty list.
pub fn list_backups_in(root: &Path) -> Vec<BackupInfo> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(root) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_backup_stamp(&name) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        out.push(backup_info_for(&entry.path(), &name));
    }
    out.sort_by(|a, b| b.stamp.cmp(&a.stamp));
    out
}

/// Restore from the default target (`XYRION_BACKUP_DIR` or
/// `/mnt/xiryuudrive/xyrion-backup`). `stamp` may be a full `YYYYMMDD-HHMMSS`
/// name or a unique prefix such as `20261221`.
pub fn restore_backup(stamp: &str, paths: &AppPaths) -> Result<BackupReport, String> {
    restore_from(stamp, paths, &default_target())
}

/// Restore using `[backup] dir` from the loaded config.
pub fn restore_backup_with_config(
    stamp: &str,
    paths: &AppPaths,
    cfg: &Config,
) -> Result<BackupReport, String> {
    restore_from(stamp, paths, &target_for_config(cfg))
}

/// Restore `stamp` from `source_root`. See the module docs for the exact
/// sequence (manifest verify → pre-restore backup → copy back).
pub fn restore_from(
    stamp: &str,
    paths: &AppPaths,
    source_root: &Path,
) -> Result<BackupReport, String> {
    if app_is_running(paths) {
        return Err(format!(
            "xyrion sedang berjalan (socket {} aktif); tutup aplikasi dulu sebelum restore, lalu jalankan ulang setelah selesai",
            paths.socket_path.display()
        ));
    }
    ensure_restore_source(source_root)?;
    let dir = resolve_backup_dir(source_root, stamp)?;
    restore_dir(&dir, paths)
}

/// True when the app IPC socket exists and accepts a connection (a live app
/// process). A stale socket file from a crashed app returns `false`.
pub fn app_is_running(paths: &AppPaths) -> bool {
    use std::os::unix::net::UnixStream;
    if !paths.socket_path.exists() {
        return false;
    }
    UnixStream::connect(&paths.socket_path).is_ok()
}

/// True when `path` is a mount point according to `/proc/self/mountinfo`
/// (with a `/proc/mounts` fallback).
pub fn is_mount_point(path: &Path) -> bool {
    let needle = path.to_string_lossy().to_string();
    let needle = needle.trim_end_matches('/');
    let needle = if needle.is_empty() { "/" } else { needle };
    if let Ok(text) = fs::read_to_string("/proc/self/mountinfo") {
        for line in text.lines() {
            if let Some(mp) = line.split_whitespace().nth(4) {
                if unescape_mount_field(mp).trim_end_matches('/') == needle
                    || (needle == "/" && mp == "/")
                {
                    return true;
                }
            }
        }
    }
    if let Ok(text) = fs::read_to_string("/proc/mounts") {
        for line in text.lines() {
            if let Some(mp) = line.split_whitespace().nth(1) {
                if unescape_mount_field(mp).trim_end_matches('/') == needle
                    || (needle == "/" && mp == "/")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// True when `name` is exactly a `YYYYMMDD-HHMMSS` backup stamp.
pub fn is_backup_stamp(name: &str) -> bool {
    let b = name.as_bytes();
    if b.len() != 15 || b[8] != b'-' {
        return false;
    }
    b[..8].iter().all(|c| c.is_ascii_digit()) && b[9..].iter().all(|c| c.is_ascii_digit())
}

// ───────────────────────────── internals ─────────────────────────────────────

fn time_stamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339()
}

fn unescape_mount_field(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    let bytes = field.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let esc = &field[i + 1..i + 4];
            let decoded = match esc {
                "040" => Some(' '),
                "011" => Some('\t'),
                "012" => Some('\n'),
                "134" => Some('\\'),
                _ => None,
            };
            if let Some(c) = decoded {
                out.push(c);
                i += 4;
                continue;
            }
        }
        let ch = field[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn path_on_external_drive(path: &Path) -> bool {
    path.starts_with(EXTERNAL_MOUNT)
}

fn ensure_backup_root(dest_root: &Path) -> Result<(), String> {
    if path_on_external_drive(dest_root) && !is_mount_point(Path::new(EXTERNAL_MOUNT)) {
        return Err(format!(
            "tujuan backup {} tidak tersedia: {} belum ter-mount. Colokkan drive lalu coba lagi (atau set XYRION_BACKUP_DIR ke folder lain).",
            dest_root.display(),
            EXTERNAL_MOUNT
        ));
    }
    fs::create_dir_all(dest_root)
        .map_err(|e| format!("buat direktori backup {}: {e}", dest_root.display()))?;
    if !dest_root.is_dir() {
        return Err(format!(
            "tujuan backup {} bukan direktori",
            dest_root.display()
        ));
    }
    Ok(())
}

fn ensure_restore_source(source_root: &Path) -> Result<(), String> {
    if path_on_external_drive(source_root) && !is_mount_point(Path::new(EXTERNAL_MOUNT)) {
        return Err(format!(
            "sumber backup {} tidak tersedia: {} belum ter-mount. Colokkan drive lalu coba lagi.",
            source_root.display(),
            EXTERNAL_MOUNT
        ));
    }
    if !source_root.is_dir() {
        return Err(format!(
            "direktori backup tidak ditemukan: {}",
            source_root.display()
        ));
    }
    Ok(())
}

fn resolve_backup_dir(root: &Path, stamp: &str) -> Result<PathBuf, String> {
    let stamp = stamp.trim();
    if stamp.is_empty() {
        return Err("stamp backup kosong (contoh: 20261221-214500 atau 20261221)".into());
    }
    if stamp.contains('/') || stamp.contains('\\') || stamp.contains("..") || stamp.contains('\0') {
        return Err(format!("stamp backup tidak valid: {stamp}"));
    }
    let direct = root.join(stamp);
    if direct.is_dir() && is_backup_stamp(stamp) {
        return Ok(direct);
    }
    // Unique prefix match: `20261221` or `20261221-2145`.
    let mut matches: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(root) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if entry.path().is_dir() && is_backup_stamp(&name) && name.starts_with(stamp) {
                matches.push(name);
            }
        }
    }
    matches.sort();
    match matches.len() {
        0 => {
            let available = list_backup_stamps(root);
            let avail = if available.is_empty() {
                "belum ada backup".to_string()
            } else {
                format!("tersedia: {}", available.join(", "))
            };
            Err(format!(
                "backup '{stamp}' tidak ditemukan di {} ({avail})",
                root.display()
            ))
        }
        1 => Ok(root.join(&matches[0])),
        _ => Err(format!(
            "stamp '{stamp}' cocok dengan lebih dari satu backup ({}); pakai nama lengkap YYYYMMDD-HHMMSS",
            matches.join(", ")
        )),
    }
}

fn list_backup_stamps(root: &Path) -> Vec<String> {
    let mut stamps = Vec::new();
    if let Ok(rd) = fs::read_dir(root) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if is_backup_stamp(&name) && entry.path().is_dir() {
                stamps.push(name);
            }
        }
    }
    stamps.sort();
    stamps
}

/// Create the backup directory and write every artifact + manifest.
fn backup_into_dir(
    paths: &AppPaths,
    dir: &Path,
    include_recordings: bool,
    stamp: &str,
) -> Result<BackupReport, String> {
    fs::create_dir_all(dir).map_err(|e| format!("buat direktori backup {}: {e}", dir.display()))?;
    // Backups contain the DB and config (API keys): keep the directory private.
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));

    let mut ctx = CopyCtx::default();
    let mut skipped: Vec<String> = Vec::new();

    // 1. SQLite DB: online `.backup` (safe while the app has the DB open).
    let db = paths.db_file();
    if db.is_file() {
        let dest = dir.join("xyrion.db");
        backup_sqlite(&db, &dest)?;
        set_private(&dest);
        let (len, sha) = record_copied(&dest, "xyrion.db", &mut ctx)?;
        let _ = len;
        let _ = sha;
    } else {
        skipped.push("xyrion.db (tidak ditemukan)".into());
    }

    // 2. config.toml (contains API keys; 0600 in the backup).
    let cfg_file = paths.config_file();
    if cfg_file.is_file() {
        let dest = dir.join("config.toml");
        copy_private(&cfg_file, &dest)?;
        record_copied(&dest, "config.toml", &mut ctx)?;
    } else {
        skipped.push("config.toml (tidak ditemukan)".into());
    }

    // 3. Personal skills directory.
    let skills = paths.skills_dir();
    if skills.is_dir() {
        copy_tree_into(&skills, &dir.join("skills"), "skills", &mut ctx)?;
    } else {
        skipped.push("skills/ (tidak ditemukan)".into());
    }

    // 4. Wake custom model + metrics (rollback support).
    let wake_dir = paths.models_dir().join("wake-custom");
    for name in ["model.json", "metrics.json"] {
        let src = wake_dir.join(name);
        let rel = format!("models/wake-custom/{name}");
        if src.is_file() {
            let dest = dir.join(&rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("buat {}: {e}", parent.display()))?;
            }
            fs::copy(&src, &dest).map_err(|e| format!("salin {}: {e}", src.display()))?;
            record_copied(&dest, &rel, &mut ctx)?;
        } else {
            skipped.push(format!("{rel} (tidak ditemukan)"));
        }
    }

    // 5. Wake-training recordings: opt-in only.
    let training = paths.data_dir.join("wake-training");
    if include_recordings {
        if training.is_dir() {
            copy_tree_into(
                &training,
                &dir.join("wake-training"),
                "wake-training",
                &mut ctx,
            )?;
        } else {
            skipped.push("wake-training/ (tidak ditemukan)".into());
        }
    } else if training.is_dir() {
        skipped.push(
            "wake-training/ (rekaman wake; tidak dibackup default — pakai --with-recordings / include_recordings)"
                .into(),
        );
    }

    // 6. Explicitly excluded large/derived data (documented in `skipped`).
    let venv = paths.data_dir.join("wake-venv");
    if venv.is_dir() {
        skipped.push("wake-venv/ (venv Python; tidak dibackup)".into());
    }
    let media_cache = paths.data_dir.join("media-cache");
    if media_cache.is_dir() {
        skipped.push("media-cache/ (cache media; tidak dibackup)".into());
    }
    let models = paths.models_dir();
    if models.is_dir() {
        skipped.push("models/ selain wake-custom (whisper/piper/kws; tidak dibackup)".into());
    }
    // Symlink/non-regular entries encountered while walking skills/recordings.
    skipped.append(&mut ctx.skipped);

    if ctx.files.is_empty() {
        let _ = fs::remove_dir_all(dir);
        return Err(format!(
            "tidak ada data untuk dibackup di {} (DB, config, skills, dan model wake tidak ditemukan)",
            paths.data_dir.display()
        ));
    }

    // 7. Manifest: header + sha256 of every copied file, then the manifest itself.
    ctx.hashes.sort_by(|a, b| a.1.cmp(&b.1));
    let mut manifest = String::new();
    manifest.push_str(MANIFEST_HEADER);
    manifest.push('\n');
    manifest.push_str(&format!("stamp: {stamp}\n"));
    manifest.push_str(&format!("created_at: {}\n", now_rfc3339()));
    manifest.push_str(&format!("app_version: {}\n", env!("CARGO_PKG_VERSION")));
    manifest.push_str(&format!("include_recordings: {include_recordings}\n"));
    manifest.push_str(&format!("files: {}\n", ctx.hashes.len()));
    for (sha, rel) in &ctx.hashes {
        manifest.push_str(&format!("{sha}  {rel}\n"));
    }
    let manifest_path = dir.join(MANIFEST_NAME);
    fs::write(&manifest_path, manifest.as_bytes())
        .map_err(|e| format!("tulis {}: {e}", manifest_path.display()))?;
    let manifest_len = manifest.as_bytes().len() as u64;
    ctx.bytes += manifest_len;
    ctx.files.push(MANIFEST_NAME.to_string());

    Ok(BackupReport {
        dir: dir.display().to_string(),
        files: ctx.files,
        skipped,
        bytes: ctx.bytes,
        pre_restore: None,
    })
}

/// Rotate `root`: keep the newest `keep` `YYYYMMDD-HHMMSS` dirs, remove older
/// ones. Best effort; never touches non-stamp entries (e.g. `pre-restore-*`).
fn rotate_backups(root: &Path, keep: usize) -> Vec<String> {
    let keep = keep.max(1);
    let stamps = list_backup_stamps(root);
    let mut removed = Vec::new();
    if stamps.len() <= keep {
        return removed;
    }
    let remove_count = stamps.len() - keep;
    for stamp in stamps.into_iter().take(remove_count) {
        let dir = root.join(&stamp);
        if fs::remove_dir_all(&dir).is_ok() {
            removed.push(stamp);
        }
    }
    removed
}

fn backup_info_for(dir: &Path, stamp: &str) -> BackupInfo {
    let manifest = fs::read_to_string(dir.join(MANIFEST_NAME))
        .ok()
        .and_then(|t| parse_manifest(&t).ok());
    let bytes = dir_size(dir);
    let has_db = dir.join("xyrion.db").is_file();
    let has_model = dir.join("models/wake-custom/model.json").is_file();
    match manifest {
        Some(m) => BackupInfo {
            stamp: stamp.to_string(),
            dir: dir.display().to_string(),
            created_at: m.created_at,
            app_version: m.app_version,
            bytes,
            files: m.entries.len() + 1, // + MANIFEST.txt
            has_db,
            has_model,
            include_recordings: m.include_recordings,
        },
        None => {
            let created_at = fs::metadata(dir)
                .and_then(|m| m.modified())
                .map(|t| {
                    let dt: chrono::DateTime<chrono::Local> = t.into();
                    dt.format("%Y-%m-%d %H:%M:%S %:z").to_string()
                })
                .unwrap_or_default();
            BackupInfo {
                stamp: stamp.to_string(),
                dir: dir.display().to_string(),
                created_at,
                app_version: String::new(),
                bytes,
                files: 0,
                has_db,
                has_model,
                include_recordings: false,
            }
        }
    }
}

// ───────────────────────────── restore ───────────────────────────────────────

struct ManifestInfo {
    created_at: String,
    app_version: String,
    include_recordings: bool,
    entries: Vec<(String, String)>, // (sha256, rel path)
}

fn parse_manifest(text: &str) -> Result<ManifestInfo, String> {
    let mut info = ManifestInfo {
        created_at: String::new(),
        app_version: String::new(),
        include_recordings: false,
        entries: Vec::new(),
    };
    let mut saw_header = false;
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let lineno = idx + 1;
        if !saw_header {
            if line.trim() != MANIFEST_HEADER {
                return Err(format!(
                    "{MANIFEST_NAME} tidak dikenali (baris {lineno}: {:?})",
                    line
                ));
            }
            saw_header = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("created_at: ") {
            info.created_at = rest.trim().to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("app_version: ") {
            info.app_version = rest.trim().to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("include_recordings: ") {
            info.include_recordings = rest.trim() == "true";
            continue;
        }
        if line.starts_with("stamp: ") || line.starts_with("files: ") {
            continue;
        }
        // "<64 hex>  <relative path>"
        if line.len() > 66
            && line.as_bytes()[64] == b' '
            && line.as_bytes()[65] == b' '
            && line[..64].bytes().all(|b| b.is_ascii_hexdigit())
        {
            let sha = line[..64].to_ascii_lowercase();
            let rel = line[66..].to_string();
            info.entries.push((sha, rel));
            continue;
        }
        return Err(format!(
            "{MANIFEST_NAME} baris {lineno} tidak valid: {:?}",
            line
        ));
    }
    if !saw_header {
        return Err(format!("{MANIFEST_NAME} kosong"));
    }
    Ok(info)
}

fn safe_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') || rel.contains('\\') {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    !p.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    })
}

/// Verify `MANIFEST.txt` and every listed sha256. Nothing is modified.
fn verify_manifest(dir: &Path) -> Result<ManifestInfo, String> {
    let manifest_path = dir.join(MANIFEST_NAME);
    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("baca {}: {e}", manifest_path.display()))?;
    let info = parse_manifest(&text)?;
    if info.entries.is_empty() {
        return Err(format!(
            "{MANIFEST_NAME} tidak berisi file; backup tidak lengkap"
        ));
    }
    let mut bad: Vec<String> = Vec::new();
    for (sha, rel) in &info.entries {
        if !safe_rel_path(rel) {
            bad.push(format!("{rel} (path tidak aman)"));
            continue;
        }
        let path = dir.join(rel);
        if !path.is_file() {
            bad.push(format!("{rel} (hilang)"));
            continue;
        }
        match sha256_file(&path) {
            Ok(actual) if actual == *sha => {}
            Ok(actual) => bad.push(format!(
                "{rel} (checksum beda: manifest {}, file {})",
                &sha[..12.min(sha.len())],
                &actual[..12.min(actual.len())]
            )),
            Err(e) => bad.push(format!("{rel} ({e})")),
        }
    }
    if !bad.is_empty() {
        return Err(format!(
            "verifikasi checksum backup gagal ({} file): {}",
            bad.len(),
            bad.join("; ")
        ));
    }
    Ok(info)
}

fn restore_dir(dir: &Path, paths: &AppPaths) -> Result<BackupReport, String> {
    // 1. Verify the snapshot BEFORE touching any user data.
    let manifest = verify_manifest(dir)?;
    let src_db = dir.join("xyrion.db");
    if src_db.is_file() {
        verify_sqlite(&src_db).map_err(|e| format!("DB di dalam backup rusak: {e}"))?;
    }

    // 2. Pre-restore backup of the current local state.
    let pre_restore = pre_restore_backup(paths)?;

    let mut files: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut bytes: u64 = 0;

    // 3. DB (atomic replace; stale WAL/SHM/journal removed since app is stopped).
    if src_db.is_file() {
        let dest = paths.db_file();
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("buat {}: {e}", parent.display()))?;
        }
        let tmp = dest.with_file_name(format!(".xyrion.db.restore-{}.tmp", std::process::id()));
        let _ = fs::remove_file(&tmp);
        copy_private(&src_db, &tmp)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let stale = PathBuf::from(format!("{}{}", dest.display(), suffix));
            if stale.exists() {
                let _ = fs::remove_file(&stale);
            }
        }
        fs::rename(&tmp, &dest).map_err(|e| format!("ganti DB {}: {e}", dest.display()))?;
        set_private(&dest);
        verify_sqlite(&dest).map_err(|e| format!("verifikasi DB hasil restore: {e}"))?;
        let restored_len = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        bytes += restored_len;
        files.push("xyrion.db".into());
    } else {
        skipped.push("xyrion.db (tidak ada di backup)".into());
    }

    // 4. config.toml (atomic replace, 0600).
    let src_cfg = dir.join("config.toml");
    if src_cfg.is_file() {
        let dest = paths.config_file();
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("buat {}: {e}", parent.display()))?;
        }
        let tmp = dest.with_file_name(format!(".config.toml.restore-{}.tmp", std::process::id()));
        let _ = fs::remove_file(&tmp);
        copy_private(&src_cfg, &tmp)?;
        fs::rename(&tmp, &dest).map_err(|e| format!("ganti config {}: {e}", dest.display()))?;
        set_private(&dest);
        let restored_len = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        bytes += restored_len;
        files.push("config.toml".into());
    } else {
        skipped.push("config.toml (tidak ada di backup)".into());
    }

    // 5. skills/ (merge: files from the snapshot overwrite matching paths;
    //    extra current files are kept and stay in the pre-restore backup).
    let src_skills = dir.join("skills");
    if src_skills.is_dir() {
        restore_tree(
            &src_skills,
            &paths.skills_dir(),
            "skills",
            &mut files,
            &mut skipped,
            &mut bytes,
        )?;
    } else {
        skipped.push("skills/ (tidak ada di backup)".into());
    }

    // 6. Wake custom model + metrics.
    for name in ["model.json", "metrics.json"] {
        let src = dir.join("models/wake-custom").join(name);
        let rel = format!("models/wake-custom/{name}");
        if src.is_file() {
            let dest = paths.models_dir().join("wake-custom").join(name);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("buat {}: {e}", parent.display()))?;
            }
            fs::copy(&src, &dest).map_err(|e| format!("salin {}: {e}", src.display()))?;
            let restored_len = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            bytes += restored_len;
            files.push(rel);
        } else {
            skipped.push(format!("{rel} (tidak ada di backup)"));
        }
    }

    // 7. Wake-training recordings (only when the snapshot included them).
    let src_training = dir.join("wake-training");
    if src_training.is_dir() {
        restore_tree(
            &src_training,
            &paths.data_dir.join("wake-training"),
            "wake-training",
            &mut files,
            &mut skipped,
            &mut bytes,
        )?;
    } else if manifest.include_recordings {
        skipped
            .push("wake-training/ (ditandai include_recordings tapi tidak ada di backup)".into());
    } else {
        skipped.push("wake-training/ (tidak termasuk backup)".into());
    }

    // 8. Anything in the manifest we don't know how to restore is reported, not
    //    silently dropped.
    for (_, rel) in &manifest.entries {
        let known = rel == "xyrion.db"
            || rel == "config.toml"
            || rel.starts_with("skills/")
            || rel == "models/wake-custom/model.json"
            || rel == "models/wake-custom/metrics.json"
            || rel.starts_with("wake-training/");
        if !known {
            skipped.push(format!("{rel} (tidak dikenal; dilewati)"));
        }
    }

    Ok(BackupReport {
        dir: dir.display().to_string(),
        files,
        skipped,
        bytes,
        pre_restore,
    })
}

fn pre_restore_backup(paths: &AppPaths) -> Result<Option<String>, String> {
    let root = paths.backups_dir();
    let mut stamp = format!("pre-restore-{}", time_stamp());
    let mut dir = root.join(&stamp);
    let mut n = 1;
    while dir.exists() {
        stamp = format!("pre-restore-{}-{}", time_stamp(), n);
        dir = root.join(&stamp);
        n += 1;
    }
    match backup_into_dir(paths, &dir, false, &stamp) {
        Ok(_) => Ok(Some(dir.display().to_string())),
        // Fresh install with nothing to protect: nothing to pre-restore.
        Err(e) if e.contains("tidak ada data untuk dibackup") => Ok(None),
        Err(e) => Err(format!("backup pre-restore gagal: {e}")),
    }
}

// ───────────────────────────── file helpers ──────────────────────────────────

#[derive(Default)]
struct CopyCtx {
    files: Vec<String>,
    hashes: Vec<(String, String)>,
    bytes: u64,
    skipped: Vec<String>,
}

/// Record a file already written to the backup dir: sha256 + size + relative path.
fn record_copied(dest: &Path, rel: &str, ctx: &mut CopyCtx) -> Result<(u64, String), String> {
    let len = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    let sha = sha256_file(dest)?;
    ctx.bytes += len;
    ctx.files.push(rel.to_string());
    ctx.hashes.push((sha.clone(), rel.to_string()));
    Ok((len, sha))
}

fn copy_tree_into(
    src: &Path,
    dest: &Path,
    rel_base: &str,
    ctx: &mut CopyCtx,
) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(src)
        .map_err(|e| format!("baca {}: {e}", src.display()))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    let _ = fs::create_dir_all(dest);
    for entry in entries {
        let name = entry.file_name();
        let name_s = name.to_string_lossy().to_string();
        let sp = entry.path();
        let rel = format!("{rel_base}/{name_s}");
        let meta = fs::symlink_metadata(&sp).map_err(|e| format!("stat {}: {e}", sp.display()))?;
        if meta.file_type().is_symlink() {
            ctx.skipped.push(format!("{rel} (symlink dilewati)"));
        } else if meta.is_dir() {
            copy_tree_into(&sp, &dest.join(&name), &rel, ctx)?;
        } else if meta.is_file() {
            let dp = dest.join(&name);
            if let Some(parent) = dp.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("buat {}: {e}", parent.display()))?;
            }
            fs::copy(&sp, &dp).map_err(|e| format!("salin {}: {e}", sp.display()))?;
            record_copied(&dp, &rel, ctx)?;
        } else {
            ctx.skipped
                .push(format!("{rel} (bukan file biasa; dilewati)"));
        }
    }
    Ok(())
}

fn restore_tree(
    src: &Path,
    dest: &Path,
    rel_base: &str,
    files: &mut Vec<String>,
    skipped: &mut Vec<String>,
    bytes: &mut u64,
) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(src)
        .map_err(|e| format!("baca {}: {e}", src.display()))?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_s = name.to_string_lossy().to_string();
        let sp = entry.path();
        let rel = format!("{rel_base}/{name_s}");
        let meta = fs::symlink_metadata(&sp).map_err(|e| format!("stat {}: {e}", sp.display()))?;
        if meta.file_type().is_symlink() {
            skipped.push(format!("{rel} (symlink dilewati)"));
        } else if meta.is_dir() {
            restore_tree(&sp, &dest.join(&name), &rel, files, skipped, bytes)?;
        } else if meta.is_file() {
            let dp = dest.join(&name);
            if let Some(parent) = dp.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("buat {}: {e}", parent.display()))?;
            }
            fs::copy(&sp, &dp).map_err(|e| format!("salin {}: {e}", sp.display()))?;
            let len = fs::metadata(&dp).map(|m| m.len()).unwrap_or(0);
            *bytes += len;
            files.push(rel);
        } else {
            skipped.push(format!("{rel} (bukan file biasa; dilewati)"));
        }
    }
    Ok(())
}

fn set_private(path: &Path) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

/// Copy `src` to `dest` and force mode 0600 on the destination.
fn copy_private(src: &Path, dest: &Path) -> Result<(), String> {
    fs::copy(src, dest)
        .map_err(|e| format!("salin {} -> {}: {e}", src.display(), dest.display()))?;
    set_private(dest);
    Ok(())
}

fn sql_quote_path(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

/// Online SQLite backup: `sqlite3 <db> ".backup '<dest>'"`, with a rusqlite
/// `VACUUM INTO` fallback when the `sqlite3` CLI is unavailable/fails.
fn backup_sqlite(src: &Path, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("buat {}: {e}", parent.display()))?;
    }
    let _ = fs::remove_file(dest);
    let dest_str = dest.to_string_lossy().to_string();
    if !dest_str.contains('\'') {
        let dot_backup = format!(".backup '{dest_str}'");
        // sqlite3 CLI: `sqlite3 <dbfile> <command>...`; the DB path must come
        // first, then `.timeout` and `.backup`.
        let out = Command::new("sqlite3")
            .arg(src)
            .arg(".timeout 5000")
            .arg(&dot_backup)
            .output();
        if let Ok(out) = out {
            if out.status.success() && dest.is_file() {
                if verify_sqlite(dest).is_ok() {
                    return Ok(());
                }
            }
        }
    }
    // Fallback: rusqlite `VACUUM INTO` (consistent snapshot; SQLite >= 3.27).
    let _ = fs::remove_file(dest);
    let conn =
        rusqlite::Connection::open(src).map_err(|e| format!("buka DB {}: {e}", src.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(5000));
    let sql = format!("VACUUM INTO '{}'", sql_quote_path(dest));
    conn.execute_batch(&sql)
        .map_err(|e| format!("backup DB gagal (sqlite3 .backup & VACUUM INTO): {e}"))?;
    drop(conn);
    if !dest.is_file() {
        return Err(format!("backup DB gagal: {} tidak dibuat", dest.display()));
    }
    verify_sqlite(dest)?;
    Ok(())
}

/// `PRAGMA quick_check` on a SQLite file (read-only).
fn verify_sqlite(path: &Path) -> Result<(), String> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("buka {}: {e}", path.display()))?;
    let res: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|e| format!("quick_check {}: {e}", path.display()))?;
    if res.eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        Err(format!("quick_check {}: {res}", path.display()))
    }
}

/// SHA-256 of a file as lowercase hex. Uses the `sha256sum` command (per
/// contract) and falls back to the `sha2` crate when the command is missing or
/// its output is malformed.
fn sha256_file(path: &Path) -> Result<String, String> {
    if let Ok(out) = Command::new("sha256sum").arg("--").arg(path).output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(tok) = text.split_whitespace().next() {
                if tok.len() == 64 && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Ok(tok.to_ascii_lowercase());
                }
            }
        }
    }
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = fs::File::open(path).map_err(|e| format!("buka {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("baca {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Total bytes under `path` (regular files only; symlinks not followed).
///
/// Deliberately a manual walk rather than `du -sb`: GNU du counts directory
/// inodes themselves, whose apparent size is filesystem-dependent (0 on
/// btrfs, 4096 on ext4), so `BackupInfo.bytes` would disagree with
/// `BackupReport.bytes` (file content bytes) on CI/ext4 and other filesystems.
fn dir_size(path: &Path) -> u64 {
    size_walk(path)
}

fn size_walk(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(rd) = fs::read_dir(path) {
        for entry in rd.flatten() {
            total = total.saturating_add(size_walk(&entry.path()));
        }
    }
    total
}

// ───────────────────────────────── tests ─────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "xyrion-v010-qw-backup-{}-{}-{}",
                tag,
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn make_paths(root: &Path) -> AppPaths {
        AppPaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            socket_path: root.join("run/xyrion.sock"),
        }
    }

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    const CONFIG_ORIGINAL: &str = "[ui]\nwindow_mode = \"compact\"\n\n[llm]\nactive_profile = \"deepseek\"\n\n[[llm.profiles]]\nname = \"deepseek\"\nbase_url = \"https://api.example.com/v1\"\nmodel = \"deepseek-chat\"\nreasoning_effort = \"none\"\n";

    /// Build a realistic mini user-data tree (DB, config, skills, wake model,
    /// recordings, venv, media cache) under temp dirs — never the real one.
    fn create_user_data(paths: &AppPaths) {
        paths.ensure_dirs().unwrap();
        write(&paths.config_file(), CONFIG_ORIGINAL.as_bytes());
        write(
            &paths.skills_dir().join("hello/SKILL.md"),
            b"# hello skill\n",
        );
        write(&paths.skills_dir().join("notes.txt"), b"skill notes\n");

        // Mini SQLite DB with the app's shape.
        let db = paths.db_file();
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             INSERT INTO notes (body) VALUES ('first note');
             INSERT INTO notes (body) VALUES ('second note');",
        )
        .unwrap();
        drop(conn);

        let wake = paths.models_dir().join("wake-custom");
        write(
            &wake.join("model.json"),
            br#"{"version":1,"threshold":0.8,"phrase":"Hei Xyrion","noise_gate":true}"#,
        );
        write(
            &wake.join("metrics.json"),
            br#"{"threshold":0.8,"recall":1.0}"#,
        );
        // Large/excluded assets that must NOT end up in the backup.
        write(
            &paths.models_dir().join("ggml-tiny-q5_1.bin"),
            b"fake whisper model",
        );
        write(&paths.data_dir.join("wake-venv/bin/python"), b"#!/bin/sh\n");
        write(&paths.data_dir.join("media-cache/x.bin"), b"cache");
        // Recordings (opt-in only).
        write(
            &paths
                .data_dir
                .join("wake-training/20261221-054124/pos/pos_01.wav"),
            b"RIFFfake-pos",
        );
        write(
            &paths
                .data_dir
                .join("wake-training/20261221-054124/neg/neg_01.wav"),
            b"RIFFfake-neg",
        );
    }

    fn count_notes(db: &Path) -> i64 {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0))
            .unwrap()
    }

    fn notes_contains(db: &Path, needle: &str) -> bool {
        let conn = rusqlite::Connection::open(db).unwrap();
        let mut stmt = conn.prepare("SELECT body FROM notes").unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        let mut found = false;
        for row in rows {
            if row.unwrap().contains(needle) {
                found = true;
                break;
            }
        }
        found
    }

    fn add_note(db: &Path, body: &str) {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute("INSERT INTO notes (body) VALUES (?1)", [body])
            .unwrap();
    }

    fn stamp_from_report(report: &BackupReport) -> String {
        Path::new(&report.dir)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string()
    }

    #[test]
    fn sha256_file_matches_known_vector() {
        let t = TestDir::new("sha");
        let f = t.path.join("abc.txt");
        write(&f, b"abc");
        assert_eq!(
            sha256_file(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let empty = t.path.join("empty.txt");
        write(&empty, b"");
        assert_eq!(
            sha256_file(&empty).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn mount_point_detection() {
        assert!(is_mount_point(Path::new("/")));
        let t = TestDir::new("mount");
        assert!(!is_mount_point(&t.path));
        assert!(path_on_external_drive(Path::new(
            "/mnt/xiryuudrive/xyrion-backup"
        )));
        assert!(!path_on_external_drive(&t.path));
    }

    #[test]
    fn backup_copies_db_config_skills_wake_model_with_manifest() {
        let t = TestDir::new("basic");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");

        let report = backup_to(&paths, &dest, false).unwrap();
        let dir = PathBuf::from(&report.dir);
        let stamp = stamp_from_report(&report);
        assert!(is_backup_stamp(&stamp), "stamp was {stamp}");
        assert!(dir.is_dir());
        assert_eq!(dir.parent().unwrap(), dest.as_path());

        // Expected snapshot contents.
        for rel in [
            "xyrion.db",
            "config.toml",
            "skills/notes.txt",
            "skills/hello/SKILL.md",
            "models/wake-custom/model.json",
            "models/wake-custom/metrics.json",
            "MANIFEST.txt",
        ] {
            assert!(
                report.files.contains(&rel.to_string()),
                "missing {rel} in {:?}",
                report.files
            );
            assert!(dir.join(rel).is_file(), "missing file {rel}");
        }
        // Recordings excluded by default; venv/cache/whisper excluded.
        assert!(!report.files.iter().any(|f| f.starts_with("wake-training/")));
        assert!(!dir.join("wake-training").exists());
        assert!(!dir.join("wake-venv").exists());
        assert!(!dir.join("media-cache").exists());
        assert!(!report.files.iter().any(|f| f.contains("ggml")));
        assert!(report
            .skipped
            .iter()
            .any(|s| s.starts_with("wake-training/")));
        assert!(report.skipped.iter().any(|s| s.starts_with("wake-venv/")));
        assert!(report.skipped.iter().any(|s| s.starts_with("media-cache/")));
        assert!(report
            .skipped
            .iter()
            .any(|s| s.contains("whisper/piper/kws")));
        assert!(report.bytes > 0);
        assert!(report.pre_restore.is_none());

        // DB copy is a valid SQLite snapshot with the same rows.
        assert_eq!(count_notes(&dir.join("xyrion.db")), 2);
        assert!(notes_contains(&dir.join("xyrion.db"), "first note"));

        // Config copy matches and is private (0600); DB too.
        assert_eq!(
            fs::read_to_string(dir.join("config.toml")).unwrap(),
            CONFIG_ORIGINAL
        );
        let cfg_mode = fs::metadata(dir.join("config.toml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(cfg_mode, 0o600);
        let db_mode = fs::metadata(dir.join("xyrion.db"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(db_mode, 0o600);
        assert_eq!(
            fs::read(dir.join("models/wake-custom/model.json")).unwrap(),
            fs::read(paths.models_dir().join("wake-custom/model.json")).unwrap()
        );

        // Manifest: header, metadata, one sha256 line per copied file plus MANIFEST.
        let manifest = fs::read_to_string(dir.join(MANIFEST_NAME)).unwrap();
        assert!(manifest.starts_with(MANIFEST_HEADER));
        assert!(manifest.contains(&format!("stamp: {stamp}\n")));
        assert!(manifest.contains("app_version: "));
        assert!(manifest.contains("include_recordings: false\n"));
        let info = verify_manifest(&dir).unwrap();
        assert_eq!(info.entries.len(), report.files.len() - 1);
        for (sha, rel) in &info.entries {
            assert_eq!(sha.len(), 64);
            assert_eq!(&sha256_file(&dir.join(rel)).unwrap(), sha);
        }
        // SHA line for config matches an independent sha256sum run.
        let expected = String::from_utf8(
            Command::new("sha256sum")
                .arg(dir.join("config.toml"))
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let expected = expected.split_whitespace().next().unwrap();
        assert!(manifest.contains(&format!("{expected}  config.toml\n")));
    }

    #[test]
    fn backup_includes_recordings_when_opted_in() {
        let t = TestDir::new("recordings");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");

        let report = backup_to(&paths, &dest, true).unwrap();
        let dir = PathBuf::from(&report.dir);
        for rel in [
            "wake-training/20261221-054124/pos/pos_01.wav",
            "wake-training/20261221-054124/neg/neg_01.wav",
        ] {
            assert!(report.files.contains(&rel.to_string()), "missing {rel}");
            assert!(dir.join(rel).is_file());
        }
        assert!(dir.join("xyrion.db").is_file());
        assert!(dir.join("models/wake-custom/model.json").is_file());
        let manifest = fs::read_to_string(dir.join(MANIFEST_NAME)).unwrap();
        assert!(manifest.contains("include_recordings: true\n"));
        assert!(verify_manifest(&dir).is_ok());
        // Still no venv/cache/whisper models.
        assert!(!report.files.iter().any(|f| f.starts_with("wake-venv/")));
        assert!(!report.files.iter().any(|f| f.starts_with("media-cache/")));
    }

    #[test]
    fn restore_roundtrip_restores_state_and_makes_pre_restore_backup() {
        let t = TestDir::new("restore");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");
        let backup = backup_to(&paths, &dest, false).unwrap();
        let stamp = stamp_from_report(&backup);
        let backup_dir = PathBuf::from(&backup.dir);

        // Mutate the live state after the backup.
        add_note(&paths.db_file(), "after backup note");
        write(
            &paths.config_file(),
            b"[ui]\nwindow_mode = \"orb\"\n# modified after backup\n",
        );
        write(
            &paths.models_dir().join("wake-custom/model.json"),
            br#"{"version":1,"threshold":0.99}"#,
        );
        fs::remove_file(paths.skills_dir().join("notes.txt")).unwrap();
        write(
            &paths.skills_dir().join("added-later.txt"),
            b"newer skill\n",
        );
        assert_eq!(count_notes(&paths.db_file()), 3);

        let restored = restore_from(&stamp, &paths, &dest).unwrap();
        assert_eq!(PathBuf::from(&restored.dir), backup_dir);
        assert!(restored.bytes > 0);

        // DB back to snapshot content.
        assert_eq!(count_notes(&paths.db_file()), 2);
        assert!(!notes_contains(&paths.db_file(), "after backup note"));
        assert!(notes_contains(&paths.db_file(), "second note"));
        // Config + model restored.
        assert_eq!(
            fs::read_to_string(paths.config_file()).unwrap(),
            CONFIG_ORIGINAL
        );
        assert_eq!(
            fs::read_to_string(paths.models_dir().join("wake-custom/model.json")).unwrap(),
            r#"{"version":1,"threshold":0.8,"phrase":"Hei Xyrion","noise_gate":true}"#
        );
        // Skills: snapshot file restored, extra current file kept (merge), no deletion.
        assert!(paths.skills_dir().join("notes.txt").is_file());
        assert!(paths.skills_dir().join("hello/SKILL.md").is_file());
        assert!(paths.skills_dir().join("added-later.txt").is_file());
        // Restored logical paths & skipped notes.
        for rel in [
            "xyrion.db",
            "config.toml",
            "skills/notes.txt",
            "skills/hello/SKILL.md",
            "models/wake-custom/model.json",
            "models/wake-custom/metrics.json",
        ] {
            assert!(
                restored.files.contains(&rel.to_string()),
                "restore missing {rel} in {:?}",
                restored.files
            );
        }
        assert!(restored
            .skipped
            .iter()
            .any(|s| s.starts_with("wake-training/")));
        assert!(restored
            .files
            .iter()
            .all(|f| !f.starts_with("wake-training/")));

        // Pre-restore backup captured the mutated ("after backup") state.
        let pre = restored.pre_restore.clone().expect("pre-restore backup");
        let pre_dir = PathBuf::from(&pre);
        assert!(pre_dir.is_dir(), "pre-restore dir missing: {pre}");
        assert!(pre_dir.starts_with(paths.backups_dir()));
        let pre_name = pre_dir.file_name().unwrap().to_string_lossy().to_string();
        assert!(pre_name.starts_with("pre-restore-"));
        assert!(pre_dir.join(MANIFEST_NAME).is_file());
        assert_eq!(count_notes(&pre_dir.join("xyrion.db")), 3);
        assert!(notes_contains(
            &pre_dir.join("xyrion.db"),
            "after backup note"
        ));
        assert!(fs::read_to_string(pre_dir.join("config.toml"))
            .unwrap()
            .contains("modified after backup"));
        assert!(
            fs::read_to_string(pre_dir.join("models/wake-custom/model.json"))
                .unwrap()
                .contains("0.99")
        );
        assert!(pre_dir.join("skills/added-later.txt").is_file());
        assert!(verify_manifest(&pre_dir).is_ok());
        // Pre-restore must not be treated as a regular backup stamp.
        assert!(!is_backup_stamp(&pre_name));
        assert!(list_backups_in(&paths.backups_dir()).is_empty());
        // Backup source itself is untouched.
        assert_eq!(count_notes(&backup_dir.join("xyrion.db")), 2);
    }

    #[test]
    fn restore_restores_recordings_when_snapshot_included_them() {
        let t = TestDir::new("restore-rec");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");
        let backup = backup_to(&paths, &dest, true).unwrap();
        let stamp = stamp_from_report(&backup);

        // Delete the live recordings after the backup.
        fs::remove_dir_all(paths.data_dir.join("wake-training")).unwrap();
        let restored = restore_from(&stamp, &paths, &dest).unwrap();
        assert!(paths
            .data_dir
            .join("wake-training/20261221-054124/pos/pos_01.wav")
            .is_file());
        assert!(restored
            .files
            .contains(&"wake-training/20261221-054124/pos/pos_01.wav".to_string()));
        // Recordings were restored, not skipped.
        assert!(!restored
            .skipped
            .iter()
            .any(|s| s.contains("tidak ada di backup")));
    }

    #[test]
    fn restore_without_recordings_leaves_existing_sessions_alone() {
        let t = TestDir::new("restore-keep-rec");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");
        let backup = backup_to(&paths, &dest, false).unwrap();
        let stamp = stamp_from_report(&backup);
        // New recording session created after the backup must survive restore.
        write(
            &paths
                .data_dir
                .join("wake-training/20261222-000000/pos/pos_99.wav"),
            b"newer",
        );
        let restored = restore_from(&stamp, &paths, &dest).unwrap();
        assert!(paths
            .data_dir
            .join("wake-training/20261222-000000/pos/pos_99.wav")
            .is_file());
        assert!(restored
            .files
            .iter()
            .all(|f| !f.starts_with("wake-training/")));
    }

    #[test]
    fn restore_rejects_tampered_backup_before_touching_user_data() {
        let t = TestDir::new("tamper");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");
        let backup = backup_to(&paths, &dest, false).unwrap();
        let stamp = stamp_from_report(&backup);
        let backup_dir = PathBuf::from(&backup.dir);

        // Tamper with the backed-up config and add a new live note.
        write(&backup_dir.join("config.toml"), b"tampered");
        add_note(&paths.db_file(), "live note kept on failed restore");

        let err = restore_from(&stamp, &paths, &dest).unwrap_err();
        assert!(
            err.contains("verifikasi checksum"),
            "unexpected error: {err}"
        );
        assert!(err.contains("config.toml"), "unexpected error: {err}");
        // Live state untouched, no pre-restore backup created.
        assert_eq!(count_notes(&paths.db_file()), 3);
        assert!(notes_contains(
            &paths.db_file(),
            "live note kept on failed restore"
        ));
        assert!(fs::read_to_string(paths.config_file())
            .unwrap()
            .contains("deepseek-chat"));
        assert!(!paths.backups_dir().join("pre-restore").exists());
        let leftovers: Vec<_> = fs::read_dir(paths.backups_dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("pre-restore-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "unexpected pre-restore dirs: {leftovers:?}"
        );

        // Missing file is reported too.
        fs::remove_file(backup_dir.join("skills/notes.txt")).unwrap();
        let err = restore_from(&stamp, &paths, &dest).unwrap_err();
        assert!(err.contains("hilang"), "unexpected error: {err}");
    }

    #[test]
    fn restore_refuses_while_app_is_running() {
        let t = TestDir::new("running");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");
        let backup = backup_to(&paths, &dest, false).unwrap();
        let stamp = stamp_from_report(&backup);

        fs::create_dir_all(paths.socket_path.parent().unwrap()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&paths.socket_path).unwrap();
        assert!(app_is_running(&paths));
        let err = restore_from(&stamp, &paths, &dest).unwrap_err();
        assert!(err.contains("sedang berjalan"), "unexpected error: {err}");
        drop(listener);
        // Stale socket file (no listener) no longer counts as running.
        //
        // `app_is_running` connects; right after the listener is dropped the
        // kernel may still complete a connect from the closed listener's accept
        // backlog, which made this assertion flaky when the backup tests ran in
        // parallel. The property is eventually true, so poll briefly instead of
        // asserting on the immediate state. (A conservative false positive is
        // safe in production: it only declines to restore over a live app.)
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while app_is_running(&paths) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !app_is_running(&paths),
            "a stale socket without a listener must not count as a running app"
        );
        let _ = fs::remove_file(&paths.socket_path);
    }

    #[test]
    fn restore_resolves_full_stamp_and_unique_prefix() {
        let t = TestDir::new("resolve");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");
        fs::create_dir_all(&dest).unwrap();

        // Two fake snapshot dirs with valid manifests (only DB + config copied).
        for (stamp, note) in [("20261220-101010", "older"), ("20261221-111111", "newer")] {
            let d = dest.join(stamp);
            fs::create_dir_all(&d).unwrap();
            write(&d.join("config.toml"), CONFIG_ORIGINAL.as_bytes());
            let conn = rusqlite::Connection::open(d.join("xyrion.db")).unwrap();
            conn.execute_batch("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);")
                .unwrap();
            conn.execute("INSERT INTO notes (body) VALUES (?1)", [note])
                .unwrap();
            drop(conn);
            let mut m = String::new();
            m.push_str(MANIFEST_HEADER);
            m.push('\n');
            m.push_str(&format!("stamp: {stamp}\ncreated_at: 2026-12-21T10:00:00+07:00\napp_version: 0.2.0\ninclude_recordings: false\nfiles: 2\n"));
            for rel in ["config.toml", "xyrion.db"] {
                m.push_str(&format!(
                    "{}  {}\n",
                    sha256_file(&d.join(rel)).unwrap(),
                    rel
                ));
            }
            write(&d.join(MANIFEST_NAME), m.as_bytes());
        }

        let full = restore_from("20261221-111111", &paths, &dest).unwrap();
        assert!(full.dir.ends_with("20261221-111111"));
        assert!(notes_contains(&paths.db_file(), "newer"));

        let by_date = restore_from("20261220", &paths, &dest).unwrap();
        assert!(by_date.dir.ends_with("20261220-101010"));
        assert!(notes_contains(&paths.db_file(), "older"));

        // Prefix matching both → ambiguous.
        let err = restore_from("202612", &paths, &dest).unwrap_err();
        assert!(err.contains("lebih dari satu"), "unexpected error: {err}");
        // Unknown stamp → clear error listing available.
        let err = restore_from("20270101", &paths, &dest).unwrap_err();
        assert!(err.contains("tidak ditemukan"), "unexpected error: {err}");
        assert!(err.contains("20261220-101010"), "unexpected error: {err}");
        // Path traversal / bogus stamps rejected.
        for bad in ["../config", "a/b", "..", ""] {
            let err = restore_from(bad, &paths, &dest).unwrap_err();
            assert!(!err.is_empty());
        }
        // Missing source root → clear error.
        let err =
            restore_from("20261221-111111", &paths, &t.path.join("no-such-root")).unwrap_err();
        assert!(err.contains("tidak ditemukan"), "unexpected error: {err}");
    }

    #[test]
    fn rotation_keeps_newest_14_and_ignores_non_stamps() {
        let t = TestDir::new("rotate");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");
        fs::create_dir_all(&dest).unwrap();

        // 16 old backup dirs (all older than "now").
        for i in 1..=16 {
            let stamp = format!("202501{:02}-000000", i);
            let d = dest.join(&stamp);
            fs::create_dir_all(&d).unwrap();
            write(&d.join("marker.txt"), stamp.as_bytes());
        }
        // Non-stamp entries must never be removed.
        fs::create_dir_all(dest.join("pre-restore-20250101-000000")).unwrap();
        write(&dest.join("pre-restore-20250101-000000/x.txt"), b"keep me");
        write(&dest.join("README.txt"), b"not a backup dir");

        let report = backup_to(&paths, &dest, false).unwrap();
        let new_stamp = stamp_from_report(&report);
        assert!(is_backup_stamp(&new_stamp));

        let stamps = list_backup_stamps(&dest);
        assert_eq!(stamps.len(), 14, "stamps: {stamps:?}");
        // Newest 14 kept: the new backup + 20250103..=20250116.
        assert!(stamps.contains(&new_stamp));
        assert!(!stamps.contains(&"20250101-000000".to_string()));
        assert!(!stamps.contains(&"20250102-000000".to_string()));
        assert!(!stamps.contains(&"20250103-000000".to_string()));
        assert!(stamps.contains(&"20250104-000000".to_string()));
        assert!(stamps.contains(&"20250116-000000".to_string()));
        assert!(!dest.join("20250101-000000").exists());
        assert!(!dest.join("20250103-000000").exists());
        assert!(dest.join("20250104-000000").is_dir());
        // Non-stamp entries untouched.
        assert!(dest.join("pre-restore-20250101-000000/x.txt").is_file());
        assert!(dest.join("README.txt").is_file());
    }

    #[test]
    fn rotation_respects_custom_keep() {
        let t = TestDir::new("rotate-keep");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");
        fs::create_dir_all(&dest).unwrap();
        for i in 1..=5 {
            fs::create_dir_all(dest.join(format!("2025010{i}-000000"))).unwrap();
        }
        backup_to_keep(&paths, &dest, false, 3).unwrap();
        let stamps = list_backup_stamps(&dest);
        assert_eq!(stamps.len(), 3, "stamps: {stamps:?}");
        assert!(stamps.contains(&"20250104-000000".to_string()));
        assert!(stamps.contains(&"20250105-000000".to_string()));
    }

    #[test]
    fn list_backups_returns_metadata_newest_first() {
        let t = TestDir::new("list");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let dest = t.path.join("backup-root");
        let report = backup_to(&paths, &dest, false).unwrap();
        let stamp = stamp_from_report(&report);

        let list = list_backups_in(&dest);
        assert_eq!(list.len(), 1);
        let info = &list[0];
        assert_eq!(info.stamp, stamp);
        assert_eq!(PathBuf::from(&info.dir), PathBuf::from(&report.dir));
        assert!(info.has_db);
        assert!(info.has_model);
        assert!(!info.include_recordings);
        assert_eq!(info.app_version, env!("CARGO_PKG_VERSION"));
        assert!(!info.created_at.is_empty());
        assert_eq!(info.files, report.files.len());
        assert_eq!(info.bytes, report.bytes);

        // An older fake snapshot (no manifest) sorts after and reports mtime.
        let older = dest.join("20250101-000000");
        fs::create_dir_all(&older).unwrap();
        write(&older.join("xyrion.db"), b"not really a db");
        let list = list_backups_in(&dest);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].stamp, stamp);
        assert_eq!(list[1].stamp, "20250101-000000");
        assert!(!list[1].has_model);
        assert_eq!(list[1].files, 0);

        // Missing root → empty, no panic.
        assert!(list_backups_in(&t.path.join("nope")).is_empty());
    }

    #[test]
    fn empty_data_dir_errors_cleanly_without_leaving_partial_dir() {
        let t = TestDir::new("empty");
        let paths = make_paths(&t.path);
        let dest = t.path.join("backup-root");
        let err = backup_to(&paths, &dest, false).unwrap_err();
        assert!(err.contains("tidak ada data"), "unexpected error: {err}");
        // No stamp directory left behind.
        assert!(list_backup_stamps(&dest).is_empty());
    }

    #[test]
    fn backup_without_db_or_config_still_works_and_reports_skips() {
        let t = TestDir::new("partial");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        fs::remove_file(paths.db_file()).unwrap();
        fs::remove_file(paths.config_file()).unwrap();
        let dest = t.path.join("backup-root");
        let report = backup_to(&paths, &dest, false).unwrap();
        assert!(!report.files.iter().any(|f| f == "xyrion.db"));
        assert!(!report.files.iter().any(|f| f == "config.toml"));
        assert!(report.skipped.iter().any(|s| s.starts_with("xyrion.db")));
        assert!(report.skipped.iter().any(|s| s.starts_with("config.toml")));
        assert!(report
            .files
            .iter()
            .any(|f| f == "models/wake-custom/model.json"));
        assert!(verify_manifest(Path::new(&report.dir)).is_ok());
    }

    #[test]
    fn backup_on_fresh_install_with_nothing_but_config_restores_fine() {
        let t = TestDir::new("fresh");
        let paths = make_paths(&t.path);
        paths.ensure_dirs().unwrap();
        write(&paths.config_file(), CONFIG_ORIGINAL.as_bytes());
        let dest = t.path.join("backup-root");
        let report = backup_to(&paths, &dest, false).unwrap();
        assert!(report.files.contains(&"config.toml".to_string()));
        // Simulate a fresh target with no DB/config at all.
        let fresh = make_paths(&t.path.join("fresh-install"));
        fresh.ensure_dirs().unwrap();
        let stamp = stamp_from_report(&report);
        let restored = restore_from(&stamp, &fresh, &dest).unwrap();
        assert!(
            restored.pre_restore.is_none(),
            "nothing to pre-restore on fresh install"
        );
        assert_eq!(
            fs::read_to_string(fresh.config_file()).unwrap(),
            CONFIG_ORIGINAL
        );
        assert!(!fresh.db_file().exists());
        assert!(restored.skipped.iter().any(|s| s.starts_with("xyrion.db")));
        assert_eq!(
            fs::metadata(fresh.config_file())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn target_for_config_prefers_env_then_config_then_default() {
        // No env override in tests: config value wins; empty falls back to default.
        let env_override = std::env::var("XYRION_BACKUP_DIR")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        let mut cfg = Config::default();
        assert_eq!(keep_for_config(&cfg), 14);
        cfg.backup.keep = 5;
        assert_eq!(keep_for_config(&cfg), 5);
        cfg.backup.keep = 0;
        assert_eq!(keep_for_config(&cfg), 1);
        if !env_override {
            // Only meaningful without XYRION_BACKUP_DIR set (it has top priority).
            assert_eq!(
                target_for_config(&cfg),
                PathBuf::from(DEFAULT_BACKUP_TARGET)
            );
            cfg.backup.dir = "/tmp/some-backup-root".into();
            assert_eq!(
                target_for_config(&cfg),
                PathBuf::from("/tmp/some-backup-root")
            );
            cfg.backup.dir = "~/xyrion-backup".into();
            let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
            assert_eq!(
                target_for_config(&cfg),
                PathBuf::from(home).join("xyrion-backup")
            );
        }
        // Keep default `backup_now_with_config` honest: config dir under temp.
        let t = TestDir::new("cfg");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let mut cfg = Config::default();
        cfg.backup.dir = t.path.join("cfg-root").display().to_string();
        cfg.backup.keep = 2;
        cfg.backup.include_recordings = false;
        let report = backup_now_with_config(&paths, &cfg).unwrap();
        assert!(PathBuf::from(&report.dir).starts_with(t.path.join("cfg-root")));
        assert!(report.files.contains(&"xyrion.db".to_string()));
        let restored =
            restore_backup_with_config(&stamp_from_report(&report), &paths, &cfg).unwrap();
        assert!(restored.dir.ends_with(&stamp_from_report(&report)));
    }

    #[test]
    fn symlinks_in_skills_are_skipped_not_followed() {
        use std::os::unix::fs::symlink;
        let t = TestDir::new("symlink");
        let paths = make_paths(&t.path);
        create_user_data(&paths);
        let outside = t.path.join("outside-secret.txt");
        write(&outside, b"outside");
        symlink(&outside, paths.skills_dir().join("link.txt")).unwrap();
        let dest = t.path.join("backup-root");
        let report = backup_to(&paths, &dest, false).unwrap();
        let dir = PathBuf::from(&report.dir);
        assert!(!dir.join("skills/link.txt").exists());
        assert!(report.skipped.iter().any(|s| s.contains("symlink")));
        assert!(verify_manifest(&dir).is_ok());
    }
}
