//! In-app updater: GitHub Releases check, download, checksum verification,
//! atomic binary replacement and re-exec.
//!
//! Release conventions (see `docs/RELEASING.md`):
//! - stable tags are `vX.Y.Z`;
//! - prerelease tags are `vX.Y.Z-alpha.N`, `vX.Y.Z-beta.N`, `vX.Y.Z-rc.N`;
//! - `nightly` is a moving tag rebuilt from `main` on every push.
//!
//! Channels (`updates.channel`):
//! - `stable`: stable only;
//! - `rc`: stable + `-rc.N`;
//! - `beta`: stable + `-rc.N` + `-beta.N`;
//! - `alpha`: stable + `-rc.N` + `-beta.N` + `-alpha.N`;
//! - `nightly`: the `nightly` release only.
//!
//! The worker thread owns the `shared.update` transitions (`checking`,
//! `available`, `error`, `message`); this module only records `last_checked`
//! after a successful check and writes install progress into `message`.

use crate::backend::truncate_exact;
use crate::config::AppPaths;
use crate::state::{with_shared, Shared};
use semver::Version;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const REPO: &str = "xiryuudev/xyrion";
const RELEASES_URL: &str = "https://api.github.com/repos/xiryuudev/xyrion/releases?per_page=100";
const TARBALL_SUFFIX: &str = "xyrion-linux-x86_64.tar.gz";
const CHECKSUM_ASSET: &str = "SHA256SUMS";
const NIGHTLY_TAG: &str = "nightly";
const MAX_NOTES_CHARS: usize = 4000;
const MAX_ERROR_BODY: usize = 240;
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

/// A release selected by [`check`] and consumed by [`install`].
#[derive(Clone, Debug)]
pub struct UpdatePlan {
    pub asset_url: String,
    pub version: String,
    pub tag: String,
    pub notes: String,
    pub prerelease: bool,
}

// ---------------------------------------------------------------------------
// Release selection
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReleaseKind {
    Stable,
    Rc,
    Beta,
    Alpha,
    Nightly,
}

enum TagKind {
    Nightly,
    Semver { version: Version, kind: ReleaseKind },
}

/// Releases considered by each channel.
fn channel_kinds(channel: &str) -> &'static [ReleaseKind] {
    match channel.trim().to_ascii_lowercase().as_str() {
        "nightly" => &[ReleaseKind::Nightly],
        "alpha" => &[
            ReleaseKind::Stable,
            ReleaseKind::Rc,
            ReleaseKind::Beta,
            ReleaseKind::Alpha,
        ],
        "beta" => &[ReleaseKind::Stable, ReleaseKind::Rc, ReleaseKind::Beta],
        "rc" => &[ReleaseKind::Stable, ReleaseKind::Rc],
        _ => &[ReleaseKind::Stable],
    }
}

/// Classify a release tag. Unknown prerelease tags (for example
/// `v0.2.0-nightly.1`) belong to no channel and are ignored.
fn classify_tag(tag: &str) -> Option<TagKind> {
    let tag = tag.trim();
    if tag.eq_ignore_ascii_case(NIGHTLY_TAG) {
        return Some(TagKind::Nightly);
    }
    let raw = tag
        .strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag);
    let version = Version::parse(raw).ok()?;
    if version.pre.is_empty() {
        return Some(TagKind::Semver {
            version,
            kind: ReleaseKind::Stable,
        });
    }
    let first = version.pre.as_str().split('.').next().unwrap_or("");
    let kind = if prerelease_label(first, "alpha") {
        ReleaseKind::Alpha
    } else if prerelease_label(first, "beta") {
        ReleaseKind::Beta
    } else if prerelease_label(first, "rc") {
        ReleaseKind::Rc
    } else {
        return None;
    };
    Some(TagKind::Semver { version, kind })
}

/// Whether the first prerelease identifier is `label` (optionally followed by
/// digits, e.g. `rc` or `rc1`).
fn prerelease_label(first: &str, label: &str) -> bool {
    match first.strip_prefix(label) {
        Some(rest) => rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
}

#[derive(Clone, Debug)]
struct ParsedRelease {
    tag: String,
    kind: ReleaseKind,
    /// Parsed semver for tagged releases (`None` for nightly).
    version: Option<Version>,
    /// Version baked into a nightly build, extracted from the release notes.
    nightly_version: Option<String>,
    notes: String,
    asset_url: String,
    prerelease: bool,
    target_commitish: String,
}

fn json_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// URL of the portable tarball asset, if the release carries one.
fn tarball_asset_url(value: &Value) -> Option<String> {
    let assets = value.get("assets").and_then(Value::as_array)?;
    for asset in assets {
        let name = asset.get("name").and_then(Value::as_str).unwrap_or("");
        if !name.trim().ends_with(TARBALL_SUFFIX) {
            continue;
        }
        let url = asset
            .get("browser_download_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !url.is_empty() {
            return Some(url.to_string());
        }
    }
    None
}

/// Extract the nightly version (e.g. `0.2.0-nightly.42`) from the release
/// name or notes. The release workflow writes `(version <build_version>)` into
/// the body; older/manual releases may carry it in the title instead.
fn extract_nightly_version(name: &str, notes: &str) -> Option<String> {
    for text in [name, notes] {
        for token in
            text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+'))
        {
            let token = token.trim_matches(|c: char| c == '.' || c == '-');
            if !token.contains("-nightly.") {
                continue;
            }
            if let Ok(version) = Version::parse(token) {
                return Some(version.to_string());
            }
        }
    }
    None
}

fn parse_release(value: &Value) -> Option<ParsedRelease> {
    if value.get("draft").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let tag = json_str(value, "tag_name");
    if tag.is_empty() {
        return None;
    }
    let tag_kind = classify_tag(&tag)?;
    let asset_url = tarball_asset_url(value)?;
    let flag_prerelease = value
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let name = json_str(value, "name");
    let notes = value
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let target_commitish = json_str(value, "target_commitish");
    let (kind, version, nightly_version, prerelease) = match tag_kind {
        TagKind::Nightly => (
            ReleaseKind::Nightly,
            None,
            extract_nightly_version(&name, &notes),
            true,
        ),
        TagKind::Semver { version, kind } => {
            let prerelease = flag_prerelease || !version.pre.is_empty();
            (kind, Some(version), None, prerelease)
        }
    };
    Some(ParsedRelease {
        tag,
        kind,
        version,
        nightly_version,
        notes,
        asset_url,
        prerelease,
        target_commitish,
    })
}

fn is_nightly_version(version: &str) -> bool {
    version.trim().to_ascii_lowercase().contains("nightly")
}

/// Compare two commit references, tolerating short-vs-full SHA lengths.
fn sha_matches(a: &str, b: &str) -> bool {
    let a = a.trim().to_ascii_lowercase();
    let b = b.trim().to_ascii_lowercase();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b
        || (a.len() >= 7 && b.starts_with(a.as_str()))
        || (b.len() >= 7 && a.starts_with(b.as_str()))
}

/// Pick the best release for `channel`, or `None` when the running build is
/// already up to date. Pure (no network / shared state) so it can be unit
/// tested offline.
fn select_plan(
    releases: &[Value],
    channel: &str,
    current_version: &str,
    git_sha: &str,
) -> Option<UpdatePlan> {
    let parsed: Vec<ParsedRelease> = releases.iter().filter_map(parse_release).collect();
    let allowed = channel_kinds(channel);
    let current = current_version.trim();

    if allowed.contains(&ReleaseKind::Nightly) {
        let best = parsed.iter().find(|r| r.kind == ReleaseKind::Nightly)?;
        let version = best
            .nightly_version
            .clone()
            .unwrap_or_else(|| NIGHTLY_TAG.to_string());
        let version_differs = match &best.nightly_version {
            Some(v) => v.as_str() != current,
            None => !is_nightly_version(current),
        };
        let target = best.target_commitish.trim();
        let sha_differs = if target.is_empty() {
            false
        } else {
            let built = git_sha.trim();
            built.is_empty() || !sha_matches(built, target)
        };
        if !(version_differs || sha_differs) {
            return None;
        }
        return Some(UpdatePlan {
            asset_url: best.asset_url.clone(),
            version,
            tag: best.tag.clone(),
            notes: truncate_exact(&best.notes, MAX_NOTES_CHARS),
            prerelease: best.prerelease,
        });
    }

    // Semver channels: pick the highest allowed version. Ties keep the first
    // release in the list (GitHub returns newest first).
    let mut best: Option<&ParsedRelease> = None;
    for release in &parsed {
        if !allowed.contains(&release.kind) {
            continue;
        }
        let version = match &release.version {
            Some(v) => v,
            None => continue,
        };
        let replace = match best {
            Some(current_best) => match &current_best.version {
                Some(best_version) => version > best_version,
                None => true,
            },
            None => true,
        };
        if replace {
            best = Some(release);
        }
    }
    let best = best?;
    let best_version = best.version.as_ref()?;
    let plan = UpdatePlan {
        asset_url: best.asset_url.clone(),
        version: best_version.to_string(),
        tag: best.tag.clone(),
        notes: truncate_exact(&best.notes, MAX_NOTES_CHARS),
        prerelease: best.prerelease,
    };
    // A nightly (or non-semver local) build compares by version string so a
    // channel switch can still move to a tagged release; ordinary builds need
    // a strictly newer semver.
    let available = match Version::parse(current) {
        Ok(current_semver) if !is_nightly_version(current) => best_version > &current_semver,
        _ => plan.version != current,
    };
    if available {
        Some(plan)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Check
// ---------------------------------------------------------------------------

fn user_agent() -> String {
    format!("xyrion/{} (+https://github.com/{REPO})", crate::version())
}

fn github_error(status: u16, body: &str) -> String {
    let lower = body.to_ascii_lowercase();
    if (status == 403 || status == 429) && lower.contains("rate limit") {
        return "GitHub API rate limit tercapai; coba lagi beberapa saat lagi.".into();
    }
    let snippet = truncate_exact(body.trim(), MAX_ERROR_BODY);
    if snippet.is_empty() {
        format!("GitHub API mengembalikan HTTP {status}.")
    } else {
        format!("GitHub API mengembalikan HTTP {status}: {snippet}")
    }
}

/// Fetch the release list from GitHub and pick the newest release for
/// `channel`. Records `shared.update.last_checked` on success; the caller owns
/// the `checking` / `available` / `error` fields.
pub fn check(shared: &Shared, channel: &str) -> Result<Option<UpdatePlan>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(CHECK_TIMEOUT)
        .user_agent(user_agent())
        .build()
        .map_err(|e| format!("Gagal membuat HTTP client: {e}"))?;
    let response = client
        .get(RELEASES_URL)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .map_err(|e| format!("Gagal menghubungi GitHub: {e}"))?;
    let status = response.status();
    let body = response
        .text()
        .map_err(|e| format!("Gagal membaca respons GitHub: {e}"))?;
    if !status.is_success() {
        return Err(github_error(status.as_u16(), &body));
    }
    let json: Value =
        serde_json::from_str(&body).map_err(|e| format!("Respons GitHub bukan JSON valid: {e}"))?;
    let releases = json
        .as_array()
        .ok_or_else(|| "Respons GitHub tidak berisi daftar rilis.".to_string())?;
    let plan = select_plan(releases, channel, crate::version(), crate::git_sha());
    with_shared(shared, |s| {
        s.update.last_checked = Some(chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string());
    });
    Ok(plan)
}

// ---------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------

/// Remove tracked temporary files on every exit path, including `?` errors.
struct TempCleanup {
    files: Vec<PathBuf>,
}

impl TempCleanup {
    fn new() -> Self {
        Self { files: Vec::new() }
    }

    fn track(&mut self, path: PathBuf) -> PathBuf {
        self.files.push(path.clone());
        path
    }

    fn forget(&mut self, path: &Path) {
        self.files.retain(|p| p.as_path() != path);
    }

    fn cleanup(&mut self) {
        for path in self.files.drain(..) {
            let _ = fs::remove_file(&path);
        }
    }
}

impl Drop for TempCleanup {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Plain file name for a downloaded asset; never escapes the updates folder.
fn asset_file_name(asset_url: &str) -> String {
    let base = asset_url.split('?').next().unwrap_or(asset_url);
    let base = base.split('#').next().unwrap_or(base);
    let name = base
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim();
    if name.is_empty() || name == "." || name == ".." || name.contains('\\') {
        return TARBALL_SUFFIX.to_string();
    }
    name.to_string()
}

/// URL of `SHA256SUMS` alongside the tarball asset.
fn checksum_url(asset_url: &str) -> String {
    let base = asset_url.split('?').next().unwrap_or(asset_url);
    let base = base.split('#').next().unwrap_or(base);
    match base.rfind('/') {
        Some(index) => format!("{}/{CHECKSUM_ASSET}", &base[..index]),
        None => CHECKSUM_ASSET.to_string(),
    }
}

fn download_error(url: &str, status: u16, body: &str) -> String {
    let snippet = truncate_exact(body.trim(), MAX_ERROR_BODY);
    if snippet.is_empty() {
        format!("Unduhan {url} gagal (HTTP {status}).")
    } else {
        format!("Unduhan {url} gagal (HTTP {status}): {snippet}")
    }
}

fn download_to_file(
    client: &reqwest::blocking::Client,
    url: &str,
    dest: &Path,
) -> Result<(), String> {
    let mut response = client
        .get(url)
        .send()
        .map_err(|e| format!("Gagal mengunduh {url}: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        return Err(download_error(url, status.as_u16(), &body));
    }
    let mut file =
        File::create(dest).map_err(|e| format!("Gagal membuat file {}: {e}", dest.display()))?;
    io::copy(&mut response, &mut file)
        .map_err(|e| format!("Gagal menulis {}: {e}", dest.display()))?;
    file.flush()
        .map_err(|e| format!("Gagal menyimpan {}: {e}", dest.display()))?;
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|e| format!("Gagal membuka {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("Gagal membaca {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &byte in digest.iter() {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(out)
}

/// Parse a `sha256sum`-style checksum list (`<hex>  <name>`, binary marker `*`
/// tolerated) and return the hex digest for `asset_name`.
fn parse_checksum(text: &str, asset_name: &str) -> Option<String> {
    let wanted = asset_name.trim();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let hash = match parts.next() {
            Some(h) => h,
            None => continue,
        };
        let file = match parts.next() {
            Some(f) => f,
            None => continue,
        };
        let file = file.trim_start_matches('*');
        let base = file.rsplit('/').next().unwrap_or(file);
        if base != wanted {
            continue;
        }
        let hash = hash.trim();
        if hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hash.to_string());
        }
    }
    None
}

fn validate_checksum(tarball: &Path, sums_path: &Path, asset_name: &str) -> Result<(), String> {
    let text = fs::read_to_string(sums_path)
        .map_err(|e| format!("Gagal membaca {}: {e}", sums_path.display()))?;
    let expected = parse_checksum(&text, asset_name).ok_or_else(|| {
        format!("Checksum untuk '{asset_name}' tidak ditemukan di {CHECKSUM_ASSET}.")
    })?;
    let actual = sha256_file(tarball)?;
    if actual.eq_ignore_ascii_case(&expected) {
        Ok(())
    } else {
        Err(format!(
            "Checksum SHA-256 tidak cocok untuk '{asset_name}': diharapkan {expected}, didapat {actual}. Pembaruan dibatalkan."
        ))
    }
}

/// Extract the `xyrion` binary from the release tarball into `dest`.
fn extract_binary(tarball: &Path, dest: &Path) -> Result<(), String> {
    let file = File::open(tarball)
        .map_err(|e| format!("Gagal membuka arsip {}: {e}", tarball.display()))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|e| format!("Gagal membaca arsip tar.gz: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("Gagal membaca entri arsip: {e}"))?;
        let is_target = match entry.path() {
            Ok(path) => path.file_name().and_then(|n| n.to_str()) == Some("xyrion"),
            Err(_) => false,
        };
        if !is_target || !entry.header().entry_type().is_file() {
            continue;
        }
        let mut out =
            File::create(dest).map_err(|e| format!("Gagal membuat {}: {e}", dest.display()))?;
        io::copy(&mut entry, &mut out)
            .map_err(|e| format!("Gagal mengekstrak binary xyrion: {e}"))?;
        out.flush()
            .map_err(|e| format!("Gagal menyimpan {}: {e}", dest.display()))?;
        return Ok(());
    }
    Err(format!(
        "Binary 'xyrion' tidak ditemukan di dalam {}.",
        tarball.display()
    ))
}

/// Download, verify and install `plan`, then re-exec the new binary with the
/// current arguments. On success this function does not return on Unix (the
/// process image is replaced); every failure leaves the running binary intact
/// and cleans up temporary files.
pub fn install(shared: &Shared, paths: &AppPaths, plan: &UpdatePlan) -> Result<(), String> {
    with_shared(shared, |s| {
        s.update.error = None;
        s.update.message = Some(format!("Mengunduh pembaruan {}…", plan.version));
    });
    match install_inner(shared, paths, plan) {
        Ok(()) => {
            with_shared(shared, |s| {
                s.update.error = None;
                s.update.message = Some(format!(
                    "Pembaruan {} terpasang. Memulai ulang Xyrion…",
                    plan.version
                ));
            });
            Ok(())
        }
        Err(err) => {
            with_shared(shared, |s| {
                s.update.error = Some(err.clone());
            });
            Err(err)
        }
    }
}

fn install_inner(shared: &Shared, paths: &AppPaths, plan: &UpdatePlan) -> Result<(), String> {
    let asset_url = plan.asset_url.trim();
    if asset_url.is_empty() {
        return Err("URL aset pembaruan kosong; jalankan pemeriksaan ulang.".into());
    }
    let asset_name = asset_file_name(asset_url);
    let updates_dir = paths.data_dir.join("updates");
    fs::create_dir_all(&updates_dir)
        .map_err(|e| format!("Gagal membuat folder {}: {e}", updates_dir.display()))?;

    let mut temps = TempCleanup::new();
    let tarball_path = temps.track(updates_dir.join(&asset_name));
    let sums_path = temps.track(updates_dir.join(CHECKSUM_ASSET));

    let client = reqwest::blocking::Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .user_agent(user_agent())
        .build()
        .map_err(|e| format!("Gagal membuat HTTP client: {e}"))?;

    with_shared(shared, |s| {
        s.update.message = Some(format!("Mengunduh pembaruan {}…", plan.version));
    });
    download_to_file(&client, asset_url, &tarball_path)?;

    with_shared(shared, |s| {
        s.update.message = Some("Memverifikasi checksum SHA-256…".into());
    });
    download_to_file(&client, &checksum_url(asset_url), &sums_path)?;
    validate_checksum(&tarball_path, &sums_path, &asset_name)?;

    with_shared(shared, |s| {
        s.update.message = Some("Memasang pembaruan…".into());
    });
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Gagal menemukan lokasi executable Xyrion saat ini: {e}"))?;
    let exe_dir = exe_path
        .parent()
        .ok_or_else(|| format!("Lokasi executable tidak valid: {}", exe_path.display()))?
        .to_path_buf();
    let exe_name = exe_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("xyrion");
    let temp_path =
        temps.track(exe_dir.join(format!(".{exe_name}.update-{}.tmp", std::process::id())));

    extract_binary(&tarball_path, &temp_path).map_err(|e| {
        format!(
            "Gagal menyiapkan executable baru di {}: {e}. Pastikan folder tersebut bisa ditulis \
             (instalasi .deb atau AppImage tidak mendukung pembaruan mandiri).",
            exe_dir.display()
        )
    })?;
    fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("Gagal mengatur izin executable baru: {e}"))?;

    fs::rename(&temp_path, &exe_path).map_err(|e| {
        format!(
            "Gagal mengganti executable di {}: {e}. Pastikan folder tersebut bisa ditulis \
             (instalasi .deb atau AppImage tidak mendukung pembaruan mandiri).",
            exe_path.display()
        )
    })?;
    temps.forget(&temp_path);

    // The new binary is in place. Drop downloads before re-exec because `exec`
    // replaces the process image without running destructors.
    temps.cleanup();
    with_shared(shared, |s| {
        s.update.error = None;
        s.update.message = Some(format!(
            "Pembaruan {} terpasang. Memulai ulang Xyrion…",
            plan.version
        ));
    });

    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut command = Command::new(&exe_path);
    command.args(&args);
    let err = command.exec();
    Err(format!(
        "Pembaruan terpasang di {}, tetapi gagal memulai ulang otomatis: {err}. Jalankan ulang Xyrion secara manual.",
        exe_path.display()
    ))
}

// ---------------------------------------------------------------------------
// Tests (offline; selection/parsing only)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tarball_release(tag: &str, body: &str, target: &str) -> Value {
        json!({
            "tag_name": tag,
            "name": format!("Xyrion {tag}"),
            "body": body,
            "draft": false,
            "prerelease": tag.contains('-'),
            "target_commitish": target,
            "assets": [
                {
                    "name": "xyrion-linux-x86_64.tar.gz",
                    "browser_download_url": format!("https://example.test/{tag}/xyrion-linux-x86_64.tar.gz")
                },
                {
                    "name": "SHA256SUMS",
                    "browser_download_url": format!("https://example.test/{tag}/SHA256SUMS")
                }
            ]
        })
    }

    #[test]
    fn channel_selection_picks_newest_compatible_release() {
        let releases = vec![
            tarball_release("v0.2.1-rc.1", "rc notes", "abc"),
            tarball_release("v0.2.1-beta.1", "beta notes", "abc"),
            tarball_release("v0.2.1-alpha.1", "alpha notes", "abc"),
            tarball_release("v0.2.0", "stable notes", "abc"),
        ];
        // Running 0.2.0 stable: nothing newer on the stable channel.
        assert!(select_plan(&releases, "stable", "0.2.0", "").is_none());
        // rc/beta/alpha allow the RC, which is the highest allowed semver.
        let rc = select_plan(&releases, "rc", "0.2.0", "").expect("rc update");
        assert_eq!(rc.version, "0.2.1-rc.1");
        assert_eq!(rc.tag, "v0.2.1-rc.1");
        assert!(rc.prerelease);
        assert_eq!(
            rc.asset_url,
            "https://example.test/v0.2.1-rc.1/xyrion-linux-x86_64.tar.gz"
        );
        let beta = select_plan(&releases, "beta", "0.2.0", "").expect("beta update");
        assert_eq!(beta.version, "0.2.1-rc.1");
        // An older running version sees the stable release.
        let stable = select_plan(&releases, "stable", "0.1.9", "").expect("stable update");
        assert_eq!(stable.version, "0.2.0");
        assert!(!stable.prerelease);
        // A nightly build moving to the stable channel compares by version.
        let from_nightly =
            select_plan(&releases, "stable", "0.2.0-nightly.9", "").expect("nightly to stable");
        assert_eq!(from_nightly.version, "0.2.0");
        // The same nightly version on the alpha channel can move to a tagged
        // prerelease because the strings differ.
        let nightly_to_alpha =
            select_plan(&releases, "alpha", "0.2.0-nightly.9", "").expect("nightly to alpha");
        assert_eq!(nightly_to_alpha.version, "0.2.1-rc.1");
    }

    #[test]
    fn nightly_requires_version_or_commit_change() {
        let releases = vec![
            tarball_release("v0.2.0", "stable", "abc"),
            json!({
                "tag_name": "nightly",
                "name": "Xyrion Nightly",
                "body": "Automated nightly build from `main` at commit abc1234 (version 0.2.0-nightly.42).",
                "draft": false,
                "prerelease": true,
                "target_commitish": "0123456789abcdef0123456789abcdef01234567",
                "assets": [
                    {
                        "name": "xyrion-linux-x86_64.tar.gz",
                        "browser_download_url": "https://example.test/nightly/xyrion-linux-x86_64.tar.gz"
                    }
                ]
            }),
        ];
        let sha = "0123456789abcdef0123456789abcdef01234567";
        // Same version and same commit: up to date.
        assert!(select_plan(&releases, "nightly", "0.2.0-nightly.42", sha).is_none());
        // Different commit: update available even with the same version string.
        let by_sha = select_plan(&releases, "nightly", "0.2.0-nightly.42", &"f".repeat(40))
            .expect("nightly by sha");
        assert_eq!(by_sha.tag, "nightly");
        assert_eq!(by_sha.version, "0.2.0-nightly.42");
        assert!(by_sha.prerelease);
        // Newer nightly version: update available.
        let by_version =
            select_plan(&releases, "nightly", "0.2.0-nightly.41", sha).expect("nightly by version");
        assert_eq!(by_version.version, "0.2.0-nightly.42");
        // Stable binary asking for nightly: version differs.
        let from_stable =
            select_plan(&releases, "nightly", "0.2.0", "").expect("nightly from stable");
        assert_eq!(from_stable.tag, "nightly");
        // The nightly channel ignores tagged releases.
        assert!(select_plan(
            &[tarball_release("v9.9.9", "x", "abc")],
            "nightly",
            "0.2.0",
            ""
        )
        .is_none());
        // Short SHAs compare against full SHAs.
        assert!(select_plan(&releases, "nightly", "0.2.0-nightly.42", "0123456").is_none());
    }

    #[test]
    fn tags_and_checksums_are_parsed() {
        assert!(matches!(
            classify_tag("v0.2.0"),
            Some(TagKind::Semver {
                kind: ReleaseKind::Stable,
                ..
            })
        ));
        assert!(matches!(
            classify_tag("v0.2.0-rc.1"),
            Some(TagKind::Semver {
                kind: ReleaseKind::Rc,
                ..
            })
        ));
        assert!(matches!(
            classify_tag("v0.2.0-beta.2"),
            Some(TagKind::Semver {
                kind: ReleaseKind::Beta,
                ..
            })
        ));
        assert!(matches!(
            classify_tag("v0.2.0-alpha.3"),
            Some(TagKind::Semver {
                kind: ReleaseKind::Alpha,
                ..
            })
        ));
        assert!(matches!(classify_tag("nightly"), Some(TagKind::Nightly)));
        assert!(classify_tag("v0.2.0-nightly.1").is_none());
        assert!(classify_tag("not-a-version").is_none());

        assert_eq!(
            checksum_url(
                "https://github.com/xiryuudev/xyrion/releases/download/nightly/xyrion-linux-x86_64.tar.gz"
            ),
            "https://github.com/xiryuudev/xyrion/releases/download/nightly/SHA256SUMS"
        );
        assert_eq!(
            asset_file_name(
                "https://github.com/xiryuudev/xyrion/releases/download/v0.2.0/xyrion-linux-x86_64.tar.gz"
            ),
            "xyrion-linux-x86_64.tar.gz"
        );

        let sums = "abc  other.tar.gz\n\
                    0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  xyrion-linux-x86_64.tar.gz\n";
        assert_eq!(
            parse_checksum(sums, "xyrion-linux-x86_64.tar.gz").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert!(parse_checksum(
            "deadbeef  xyrion-linux-x86_64.tar.gz\n",
            "xyrion-linux-x86_64.tar.gz"
        )
        .is_none());
        assert_eq!(
            parse_checksum(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef *xyrion-linux-x86_64.tar.gz\n",
                "xyrion-linux-x86_64.tar.gz"
            )
            .as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn drafts_and_missing_assets_are_skipped() {
        let draft = json!({
            "tag_name": "v0.3.0",
            "draft": true,
            "prerelease": false,
            "assets": [{
                "name": "xyrion-linux-x86_64.tar.gz",
                "browser_download_url": "https://example.test/v0.3.0/xyrion-linux-x86_64.tar.gz"
            }]
        });
        assert!(parse_release(&draft).is_none());

        let no_tarball = json!({
            "tag_name": "v0.3.0",
            "draft": false,
            "prerelease": false,
            "assets": [{
                "name": "Xyrion-x86_64.AppImage",
                "browser_download_url": "https://example.test/v0.3.0/Xyrion-x86_64.AppImage"
            }]
        });
        assert!(parse_release(&no_tarball).is_none());
        assert!(select_plan(&[no_tarball], "stable", "0.2.0", "").is_none());

        let long_notes = "x".repeat(MAX_NOTES_CHARS + 500);
        let long = tarball_release("v0.4.0", &long_notes, "abc");
        let plan = select_plan(&[long], "stable", "0.2.0", "").expect("update with long notes");
        assert_eq!(plan.notes.chars().count(), MAX_NOTES_CHARS);
    }
}
