//! Q2/Q5: `xyrion doctor` checks + disk guard.
//!
//! Fast, non-destructive diagnostics for config, app socket, audio, TTS/STT,
//! wake (venv/helper/model/threshold/gate), overlay (qs/QML/socket/mode/state),
//! niri, ydotool/absptr, playerctl, disk space + cache/target sizes, battery,
//! active `reasoning_effort`, and version.
//!
//! Nothing here records audio, starts the app/overlay, restarts services, or
//! deletes user data. Only [`clean_safe`] deletes anything, and only safe
//! caches/temp files (see its docs); it defaults to dry-run at the CLI layer.
//!
//! Public API:
//! - [`CheckStatus`], [`CheckItem`], [`run`], [`disk_report`], [`clean_safe`],
//!   [`format_text`], [`to_json`], [`exit_code`], [`counts`], [`human_bytes`],
//!   [`assess_wake_model`] (pure threshold/gate evaluation; testable).
//!
//! `run` returns items in a stable order; `disk_report` returns the disk free
//! checks plus full size breakdown (`--disk`); `clean_safe(paths, dry_run)`
//! returns the absolute paths deleted (or that would be deleted in dry-run).

use crate::backup::is_mount_point;
use crate::config::{expand_tilde, AppPaths, Config};
use crate::live::session::LiveSessionConfig;
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(not(test))]
use std::time::Instant;
use std::time::{Duration, SystemTime};
// ───────────────────────────── thresholds ────────────────────────────────────

const GIB: u64 = 1024 * 1024 * 1024;
/// Root/`/mnt` free space below this → `Warn` ("< 15 GB").
pub const DISK_WARN_BYTES: u64 = 15 * GIB;
/// Root/`/mnt` free space below this → `Fail` ("< 8 GB").
pub const DISK_FAIL_BYTES: u64 = 8 * GIB;
/// `~/.cache/xyrion` size above this → `Warn`.
pub const CACHE_WARN_BYTES: u64 = 2 * GIB;
/// Repo `target/` size above this → `Warn` with `cargo clean`/move hint.
pub const TARGET_WARN_BYTES: u64 = 5 * GIB;
const SCREENSHOTS_WARN_BYTES: u64 = 2 * GIB;
const BACKUPS_WARN_BYTES: u64 = 10 * GIB;
const TRAINING_WARN_BYTES: u64 = 2 * GIB;
const MEDIA_CACHE_WARN_BYTES: u64 = 2 * GIB;
const TMP_WARN_BYTES: u64 = 2 * GIB;

/// `~/.cache/xyrion/*` entries older than this are cleaned by [`clean_safe`].
pub const CACHE_MAX_AGE_DAYS: u64 = 7;
/// `~/.local/share/xyrion/screenshots` images older than this are cleaned.
pub const SCREENSHOTS_MAX_AGE_DAYS: u64 = 30;
/// `/tmp/xyrion-<safe-prefix>*` temp entries older than this are cleaned.
pub const TMP_MAX_AGE_DAYS: u64 = 7;

/// Only `/tmp` entries with these prefixes are ever considered by
/// [`clean_safe`]. Deliberately excludes `xyrion-v010-*` (evidence dirs),
/// `xyrion-app*.log`, DB snapshots, etc.
const SAFE_TMP_PREFIXES: &[&str] = &[
    "xyrion-media-",
    "xyrion-selftest-",
    "xyrion-tmp-",
    "xyrion-temp-",
    "xyrion-tts-",
    "xyrion-cache-",
];

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "bmp"];

// ───────────────────────────── public types ──────────────────────────────────

/// Outcome of one doctor check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
    Skip,
}

impl CheckStatus {
    /// Short uppercase label used by [`format_text`].
    pub fn label(self) -> &'static str {
        match self {
            CheckStatus::Ok => "OK",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
            CheckStatus::Skip => "SKIP",
        }
    }
}

/// One diagnostic row. `hint` carries an actionable suggestion when useful.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckItem {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(default)]
    pub hint: Option<String>,
}

impl CheckItem {
    pub fn new(name: impl Into<String>, status: CheckStatus, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status,
            detail: detail.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

fn ok(name: &str, detail: impl Into<String>) -> CheckItem {
    CheckItem::new(name, CheckStatus::Ok, detail)
}
fn warn(name: &str, detail: impl Into<String>) -> CheckItem {
    CheckItem::new(name, CheckStatus::Warn, detail)
}
fn fail(name: &str, detail: impl Into<String>) -> CheckItem {
    CheckItem::new(name, CheckStatus::Fail, detail)
}
fn skip(name: &str, detail: impl Into<String>) -> CheckItem {
    CheckItem::new(name, CheckStatus::Skip, detail)
}

// ───────────────────────────── run ───────────────────────────────────────────

/// Run all health checks. Fast and read-only; safe while the app is running or
/// stopped. The returned order is stable (useful for `--json` consumers):
/// config, reasoning_effort, llm api key, live api key, live connection,
/// live tool declarations, wayland clipboard tools, app socket, audio
/// output/input, tts piper, whisper models, wake venv/helper/model/threshold/
/// gate, overlay qs/qml/socket/mode/state, niri, ydotool, absptr, playerctl,
/// disk /, disk /mnt/xiryuudrive, size cache, size target, battery, version.
pub fn run(paths: &AppPaths, cfg: &Config) -> Vec<CheckItem> {
    let mut items: Vec<CheckItem> = Vec::new();
    items.push(check_config(paths, cfg));
    items.push(check_reasoning_effort(cfg));
    items.push(check_llm_key(cfg));
    items.push(check_live_key(cfg));
    items.push(check_live_connect(cfg));
    items.push(check_live_tools(cfg));
    items.push(check_clipboard());
    items.push(check_app_socket(paths));
    items.extend(check_audio());
    items.push(check_piper(paths, cfg));
    items.push(check_whisper(paths, cfg));
    items.extend(check_wake(paths, cfg));
    items.extend(check_overlay(paths, cfg));
    items.extend(check_documents(cfg));
    items.push(check_niri());
    items.push(check_ydotool());
    items.push(check_dictation(cfg));
    items.push(check_absptr());
    items.push(check_playerctl());
    items.extend(disk_checks(paths, false));
    items.push(check_battery());
    items.push(check_version());
    items
}

/// Q5 `xyrion doctor --disk`: disk free space on `/` and `/mnt/xiryuudrive` plus
/// the full size breakdown (`~/.cache/xyrion`, screenshots, backups,
/// wake-training, media-cache, repo `target/`, `/tmp/xyrion-*`). Read-only.
pub fn disk_report(paths: &AppPaths) -> Vec<CheckItem> {
    disk_checks(paths, true)
}

/// Format checks for a terminal: aligned `[ OK ]`/`[WARN]`/`[FAIL]`/`[SKIP]`
/// rows, indented `hint:` lines, and a `Summary: N ok, N warn, N fail, N skip`
/// footer. Pure function (no filesystem access).
pub fn format_text(items: &[CheckItem]) -> String {
    let name_width = items
        .iter()
        .map(|i| i.name.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(12, 28);
    let mut out = String::new();
    out.push_str(&format!("Xyrion {} doctor\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&"-".repeat(64));
    out.push('\n');
    for item in items {
        out.push_str(&format!(
            "[{:^4}] {:<width$}  {}\n",
            item.status.label(),
            item.name,
            item.detail,
            width = name_width
        ));
        if let Some(hint) = &item.hint {
            out.push_str(&format!(
                "       {:<width$}  hint: {}\n",
                "",
                hint,
                width = name_width
            ));
        }
    }
    out.push_str(&"-".repeat(64));
    out.push('\n');
    let (n_ok, n_warn, n_fail, n_skip) = counts(items);
    out.push_str(&format!(
        "Summary: {n_ok} ok, {n_warn} warn, {n_fail} fail, {n_skip} skip\n"
    ));
    out
}

/// Pretty JSON array of checks (`--json`). Each item has `name`, `status`
/// (lowercase `ok|warn|fail|skip`), `detail`, and `hint` (`null` or string).
pub fn to_json(items: &[CheckItem]) -> String {
    serde_json::to_string_pretty(items).unwrap_or_else(|_| "[]".to_string())
}

/// `(ok, warn, fail, skip)` counts.
pub fn counts(items: &[CheckItem]) -> (usize, usize, usize, usize) {
    let mut out = (0, 0, 0, 0);
    for item in items {
        match item.status {
            CheckStatus::Ok => out.0 += 1,
            CheckStatus::Warn => out.1 += 1,
            CheckStatus::Fail => out.2 += 1,
            CheckStatus::Skip => out.3 += 1,
        }
    }
    out
}

/// Process exit code for the CLI: `1` when any check is `Fail`, else `0`
/// (`Warn`/`Skip` are informational and do not fail the command).
pub fn exit_code(items: &[CheckItem]) -> u8 {
    if items.iter().any(|i| i.status == CheckStatus::Fail) {
        1
    } else {
        0
    }
}

/// Human-readable byte size (1024-based, one decimal for >= 1 KB).
pub fn human_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    const TB: u64 = 1024 * GB;
    if bytes >= TB {
        format!("{:.1} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

// ───────────────────────────── config / LLM ──────────────────────────────────

fn check_config(paths: &AppPaths, _cfg: &Config) -> CheckItem {
    let file = paths.config_file();
    if !file.exists() {
        return warn(
            "config",
            format!("{} not found; defaults in use", file.display()),
        )
        .with_hint("run `xyrion` once to create the default config (or `xyrion restore <stamp>`)");
    }
    match Config::load(paths) {
        Ok(loaded) => {
            let active = loaded
                .active_profile()
                .map(|p| p.name.clone())
                .unwrap_or_else(|_| "(none)".to_string());
            ok(
                "config",
                format!(
                    "valid: {} ({} profile(s), active \"{}\", theme={})",
                    file.display(),
                    loaded.llm.profiles.len(),
                    active,
                    loaded.ui.theme_preset.trim()
                ),
            )
        }
        Err(e) => fail("config", format!("{}: {e}", file.display())).with_hint(
            "fix the TOML syntax in ~/.config/xyrion/config.toml, or restore a backup (`xyrion restore <stamp>`); the app refuses to start on invalid config",
        ),
    }
}

fn check_reasoning_effort(cfg: &Config) -> CheckItem {
    match cfg.active_profile() {
        Err(e) => warn("reasoning_effort", format!("no active LLM profile: {e}"))
            .with_hint("add [[llm.profiles]] and set [llm] active_profile in config.toml"),
        Ok(profile) => {
            let raw = profile.reasoning_effort.trim();
            let lower = raw.to_ascii_lowercase();
            let name = &profile.name;
            if raw.is_empty() || matches!(lower.as_str(), "auto" | "default") {
                warn(
                    "reasoning_effort",
                    format!("profile \"{name}\": auto/unset (gateway default; thinking may stay on → slower replies)"),
                )
                .with_hint("set reasoning_effort = \"none\" | \"low\" | \"medium\" | \"high\" | \"max\" in [[llm.profiles]]")
            } else if matches!(lower.as_str(), "none" | "off" | "disabled") {
                ok(
                    "reasoning_effort",
                    format!("profile \"{name}\": reasoning_effort={raw} (thinking off)"),
                )
            } else {
                ok(
                    "reasoning_effort",
                    format!("profile \"{name}\": reasoning_effort={raw}"),
                )
            }
        }
    }
}

fn check_llm_key(cfg: &Config) -> CheckItem {
    match cfg.active_profile() {
        Err(_) => skip("llm api key", "no active profile"),
        Ok(p) => {
            let key = p.resolved_api_key();
            if key.is_empty() {
                warn(
                    "llm api key",
                    format!(
                        "profile \"{}\": no API key in config and no env fallback",
                        p.name
                    ),
                )
                .with_hint(
                    "set api_key in [[llm.profiles]] or export DEEPSEEK_API_KEY / XYRION_API_KEY",
                )
            } else {
                let source = if !p.api_key.trim().is_empty() {
                    "config"
                } else {
                    "environment"
                };
                // Never print the key itself (nor its length) in doctor output.
                ok(
                    "llm api key",
                    format!("profile \"{}\": key present (source: {source})", p.name),
                )
            }
        }
    }
}

// ───────────────────────────── Live brain (v0.15) ────────────────────────────

/// Handshake bound passed to [`LiveSessionConfig::setup_timeout`].
const LIVE_SETUP_TIMEOUT: Duration = Duration::from_secs(8);
/// Hard budget for the whole probe, including DNS/TLS: doctor must never hang.
/// Only used by the real (non-test) handshake; tests skip the network.
#[cfg(not(test))]
const LIVE_CONNECT_BUDGET: Duration = Duration::from_secs(10);

/// `[llm.live]` API key presence. Like [`check_llm_key`], only "present" /
/// "missing" and the source are reported — never the key or its length.
fn check_live_key(cfg: &Config) -> CheckItem {
    let live = &cfg.llm.live;
    let key = live.resolved_api_key(&cfg.voice);
    let source = if !live.api_key.trim().is_empty() {
        Some("[llm.live] api_key")
    } else if !cfg.voice.stt_gemini_api_key.trim().is_empty() {
        Some("voice.stt_gemini_api_key")
    } else if !key.is_empty() {
        Some("environment (GEMINI_API_KEY / GOOGLE_API_KEY)")
    } else {
        None
    };
    live_key_item(source, &live.brain, live.enabled)
}

/// Pure presence evaluation for [`check_live_key`] (unit-tested).
///
/// `source` is `Some(where the key came from)` when a key resolved, `None` when
/// it is missing. The key value is deliberately not a parameter: nothing here
/// can leak it.
fn live_key_item(source: Option<&str>, brain: &str, enabled: bool) -> CheckItem {
    let brain = brain.trim();
    match source {
        None => warn(
            "live api key",
            format!(
                "missing — brain={brain}, live {}; the text model answers instead",
                live_state(enabled)
            ),
        )
        .with_hint(
            "set [llm.live] api_key (or voice.stt_gemini_api_key), or export GEMINI_API_KEY / GOOGLE_API_KEY; Live speaks natively without the text model",
        ),
        Some(source) => ok(
            "live api key",
            format!(
                "present — brain={brain}, live {}, source: {source}",
                live_state(enabled)
            ),
        ),
    }
}

fn live_state(enabled: bool) -> &'static str {
    if enabled {
        "enabled"
    } else {
        "disabled"
    }
}

/// Real setup handshake against the Live API with an empty tool list.
///
/// Runs on a worker thread behind a hard 10 s budget so a stuck DNS/TLS/socket
/// can never block `xyrion doctor`; the session is closed as soon as the
/// handshake ACKs. Errors are already key-redacted by the session module.
fn check_live_connect(cfg: &Config) -> CheckItem {
    let key = cfg.llm.live.resolved_api_key(&cfg.voice);
    if key.is_empty() {
        return skip("live connection", "no Live API key — handshake skipped")
            .with_hint("set the Gemini key first (see `live api key`)");
    }
    if !cfg.llm.live.enabled {
        return skip(
            "live connection",
            "live disabled in [llm.live] — handshake skipped",
        )
        .with_hint("set [llm.live] enabled = true to use the Live brain");
    }
    let session_cfg = LiveSessionConfig {
        api_key: key,
        model: cfg.llm.live.model.clone(),
        voice: cfg.llm.live.voice.clone(),
        language_code: cfg.llm.live.language_code.clone(),
        thinking_level: cfg.llm.live.thinking_level.clone(),
        system_instruction: "Balas sangat singkat.".to_string(),
        // Empty tools + no compression keeps the handshake as small as possible.
        tools: Vec::new(),
        context_tokens: 0,
        history_turns: 0,
        ws_url: None,
        setup_timeout: LIVE_SETUP_TIMEOUT,
    };
    live_handshake(session_cfg, &cfg.llm.live.model)
}

/// Dial the Live API and report the measured setup round-trip.
///
/// Isolated behind `cfg(not(test))`: unit tests must never depend on network
/// availability or on a Gemini key being present in the environment.
#[cfg(not(test))]
fn live_handshake(session_cfg: LiveSessionConfig, model: &str) -> CheckItem {
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let started = Instant::now();
    std::thread::spawn(move || {
        let result = match crate::live::session::LiveSession::connect(session_cfg) {
            Ok(mut session) => {
                session.close();
                Ok(())
            }
            Err(error) => Err(error),
        };
        let _ = tx.send(result);
    });
    match rx.recv_timeout(LIVE_CONNECT_BUDGET) {
        Ok(Ok(())) => ok(
            "live connection",
            format!(
                "handshake OK in {} ms (model {model}, tools withheld)",
                started.elapsed().as_millis()
            ),
        ),
        Ok(Err(error)) => fail("live connection", error).with_hint(
            "check network/firewall access to generativelanguage.googleapis.com and that [llm.live] model is available to this key",
        ),
        Err(_) => fail(
            "live connection",
            format!(
                "no setup ACK within {}s (model {model})",
                LIVE_CONNECT_BUDGET.as_secs()
            ),
        )
        .with_hint("the Live endpoint did not answer the setup frame; check network/DNS or retry later"),
    }
}

/// Test build: the handshake is not attempted (no network in tests).
#[cfg(test)]
fn live_handshake(_session_cfg: LiveSessionConfig, _model: &str) -> CheckItem {
    skip(
        "live connection",
        "network handshake not attempted under `cargo test`",
    )
}

/// Keys the Gemini Live API rejects anywhere in a declaration schema.
const LIVE_REJECTED_KEYS: &[&str] = &[
    "additionalProperties",
    "$ref",
    "$defs",
    "const",
    "examples",
    "patternProperties",
    "unevaluatedProperties",
];

/// Keys allowed at the root of a parameter object (mirrors `live::tools`; kept
/// as a local copy so doctor validates the *output* independently).
const LIVE_ALLOWED_ROOT_KEYS: &[&str] = &[
    "type",
    "properties",
    "required",
    "description",
    "items",
    "enum",
    "format",
    "default",
    "nullable",
    "anyOf",
    "oneOf",
    "title",
];

/// One way a declaration can make the Live API close the session (1007).
#[derive(Clone, Debug, PartialEq, Eq)]
enum DeclIssue {
    /// A construct Gemini does not understand (`additionalProperties`, `$ref`, …).
    RejectedKey(String),
    /// `type: "array"` without `items` ("items: missing field").
    ArrayWithoutItems,
    /// A non-schema key next to `properties` at the parameter root.
    IllegalRootKey(String),
}

impl DeclIssue {
    fn describe(&self) -> String {
        match self {
            DeclIssue::RejectedKey(key) => format!("rejected construct '{key}'"),
            DeclIssue::ArrayWithoutItems => "type \"array\" without \"items\"".to_string(),
            DeclIssue::IllegalRootKey(key) => format!("illegal root key '{key}'"),
        }
    }
}

/// Validate the final declaration JSON against the Live API's restrictions.
///
/// Pure: no network, no environment. Returns the offending tool name plus the
/// issue, so doctor can name the tool instead of a generic failure.
fn validate_live_declarations(decls: &[serde_json::Value]) -> Result<(), (String, DeclIssue)> {
    for decl in decls {
        let name = decl
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("(unnamed)")
            .to_string();
        if let Some(params) = decl.get("parameters") {
            if let Some(issue) = declaration_issue(params) {
                return Err((name, issue));
            }
        }
        if let Some(issue) = rejected_key_issue(decl) {
            return Err((name, issue));
        }
    }
    Ok(())
}

/// Walk a parameter schema looking for rejected keys, arrays without items and
/// root keys outside the allowlist.
fn declaration_issue(params: &serde_json::Value) -> Option<DeclIssue> {
    let obj = params.as_object()?;
    for key in obj.keys() {
        if !LIVE_ALLOWED_ROOT_KEYS.contains(&key.as_str()) {
            return Some(DeclIssue::IllegalRootKey(key.clone()));
        }
    }
    schema_issue(params)
}

fn schema_issue(value: &serde_json::Value) -> Option<DeclIssue> {
    match value {
        serde_json::Value::Object(map) => {
            for (key, nested) in map {
                if LIVE_REJECTED_KEYS.contains(&key.as_str()) {
                    return Some(DeclIssue::RejectedKey(key.clone()));
                }
                if let Some(issue) = schema_issue(nested) {
                    return Some(issue);
                }
            }
            // `type: "array"` without `items` makes the server reject the setup.
            if map.get("type").and_then(|t| t.as_str()) == Some("array")
                && !map.contains_key("items")
            {
                return Some(DeclIssue::ArrayWithoutItems);
            }
            None
        }
        serde_json::Value::Array(list) => list.iter().find_map(schema_issue),
        _ => None,
    }
}

/// Recursive rejected-key scan over the whole declaration (not just parameters),
/// so a stray construct outside `parameters` is caught too.
fn rejected_key_issue(value: &serde_json::Value) -> Option<DeclIssue> {
    match value {
        serde_json::Value::Object(map) => {
            for (key, nested) in map {
                if LIVE_REJECTED_KEYS.contains(&key.as_str()) {
                    return Some(DeclIssue::RejectedKey(key.clone()));
                }
                if let Some(issue) = rejected_key_issue(nested) {
                    return Some(issue);
                }
            }
            None
        }
        serde_json::Value::Array(list) => list.iter().find_map(rejected_key_issue),
        _ => None,
    }
}

/// Sanity-check the Live `function_declarations` doctor will actually send.
///
/// Reports which tools are exposed (`core` vs `all`), the declaration count,
/// the JSON byte size and the stable fingerprint used for warm-session reuse.
fn check_live_tools(cfg: &Config) -> CheckItem {
    let live = &cfg.llm.live;
    let mode = if live.tools.trim().eq_ignore_ascii_case("core") {
        "core"
    } else {
        "all"
    };
    let defs = crate::backend::tools::builtin_tool_defs();
    let decls = crate::live::tools::declarations(&defs, live);
    if decls.is_empty() {
        return fail(
            "live tool declarations",
            format!("0 declarations (tools={mode}) — Live cannot call any tool"),
        )
        .with_hint(
            "check [llm.live] tools; with tools=\"core\" only the core tool set is exposed",
        );
    }
    if let Err((tool, issue)) = validate_live_declarations(&decls) {
        return fail(
            "live tool declarations",
            format!(
                "tool \"{tool}\": {} — the Live API rejects the whole session (WebSocket 1007)",
                issue.describe()
            ),
        )
        .with_hint(
            "sanitise the tool schema in live::tools::sanitize_schema (union types, additionalProperties, $ref, array without items, unknown root keys are rejected)",
        );
    }
    let bytes = serde_json::to_string(&decls).map(|s| s.len()).unwrap_or(0);
    let fingerprint = crate::live::tools::fingerprint(&decls);
    ok(
        "live tool declarations",
        format!(
            "{} declarations, {bytes} bytes, fingerprint {fingerprint:016x} (tools={mode}; {} builtin defs)",
            decls.len(),
            defs.len()
        ),
    )
}

// ───────────────────────────── clipboard / Wayland ───────────────────────────

/// Wayland clipboard helpers (`wl-clipboard` package).
const CLIPBOARD_TOOLS: &[&str] = &["wl-copy", "wl-paste"];

/// True when every name in `names` resolves to a file on `search_path`.
///
/// Pure over the given `PATH` value (no env read, no spawning) so tests can
/// probe with an empty search path without mutating the process environment.
fn binaries_on_path(names: &[&str], search_path: Option<&std::ffi::OsStr>) -> bool {
    let Some(path) = search_path else {
        return false;
    };
    let dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    !dirs.is_empty()
        && names.iter().all(|name| {
            dirs.iter().any(|dir| {
                let candidate = dir.join(name);
                fs::metadata(&candidate)
                    .map(|meta| meta.is_file())
                    .unwrap_or(false)
            })
        })
}

/// `WAYLAND_DISPLAY` or `WAYLAND_SOCKET` set (we are inside a Wayland session).
fn wayland_session() -> bool {
    ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"].iter().any(|key| {
        std::env::var(key)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    })
}

/// Pure status evaluation for the clipboard check (unit-tested).
///
/// Missing `wl-copy`/`wl-paste` → Warn (egui fallback still copies, but may not
/// reach native Wayland clipboard managers). Tools present but no Wayland
/// session → Warn too: the binaries cannot talk to a compositor that is not
/// there.
fn clipboard_check_item(has_tools: bool, wayland: bool) -> CheckItem {
    let upstream = "install `wl-clipboard` (e.g. `sudo pacman -S wl-clipboard`); copying still works through the egui fallback but may not reach Wayland clipboard managers";
    if !has_tools {
        return warn(
            "wayland clipboard tools",
            format!(
                "{} not found in PATH — copying falls back to egui",
                CLIPBOARD_TOOLS.join(" / ")
            ),
        )
        .with_hint(upstream);
    }
    if wayland {
        ok(
            "wayland clipboard tools",
            "wl-copy + wl-paste ready, Wayland session detected",
        )
    } else {
        warn(
            "wayland clipboard tools",
            "wl-copy + wl-paste found but no WAYLAND_DISPLAY/WAYLAND_SOCKET — writes fall back to egui",
        )
        .with_hint(
            "run Xyrion inside the Wayland session (niri); the X11/XWayland clipboard bridge is unreliable for long text",
        )
    }
}

/// Run the clipboard check against an explicit `PATH` value (the CLI passes the
/// process `PATH`; tests pass an empty directory for a deterministic probe).
fn clipboard_check_at(search_path: Option<&std::ffi::OsStr>) -> CheckItem {
    clipboard_check_item(
        binaries_on_path(CLIPBOARD_TOOLS, search_path),
        wayland_session(),
    )
}

/// Wayland clipboard tooling (`wl-copy`/`wl-paste`) + session availability.
fn check_clipboard() -> CheckItem {
    clipboard_check_at(std::env::var_os("PATH").as_deref())
}

// ───────────────────────────── process / PATH helpers ────────────────────────

struct CmdOut {
    ok: bool,
    stdout: String,
    #[allow(dead_code)]
    stderr: String,
}

/// Run a command with a hard timeout (via coreutils `timeout` when present) so
/// doctor can never hang on a stuck service. Returns `None` when the binary
/// could not be spawned at all.
fn run_cmd(program: &str, args: &[&str], timeout_ms: u64) -> Option<CmdOut> {
    let out = if find_binary("timeout").is_some() {
        let secs = format!("{:.1}", (timeout_ms.max(100)) as f64 / 1000.0);
        Command::new("timeout")
            .arg("-k")
            .arg("1")
            .arg(&secs)
            .arg(program)
            .args(args)
            .output()
            .ok()?
    } else {
        Command::new(program).args(args).output().ok()?
    };
    Some(CmdOut {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    })
}

/// Resolve an executable by name through `PATH` (or an explicit path).
fn find_binary(name: &str) -> Option<PathBuf> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let p = expand_tilde(name);
        let meta = fs::metadata(&p).ok()?;
        if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
            return Some(p);
        }
        return None;
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let p = dir.join(name);
        if let Ok(meta) = fs::metadata(&p) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return Some(p);
            }
        }
    }
    None
}

fn runtime_dir() -> PathBuf {
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(d) if !d.trim().is_empty() => PathBuf::from(d),
        _ => PathBuf::from("/tmp"),
    }
}

fn cache_root() -> PathBuf {
    if let Ok(c) = std::env::var("XDG_CACHE_HOME") {
        if !c.trim().is_empty() {
            return PathBuf::from(c).join("xyrion");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".cache/xyrion")
}

// ───────────────────────────── app socket ────────────────────────────────────

fn check_app_socket(paths: &AppPaths) -> CheckItem {
    if !paths.socket_path.exists() {
        return skip(
            "app socket",
            format!(
                "xyrion app not running ({} not found)",
                paths.socket_path.display()
            ),
        )
        .with_hint("start `xyrion` to enable IPC commands (trigger/ask/orb/overlay/wake)");
    }
    if crate::backup::app_is_running(paths) {
        ok(
            "app socket",
            format!("app running: {}", paths.socket_path.display()),
        )
    } else {
        warn(
            "app socket",
            format!(
                "stale socket (no listener): {}",
                paths.socket_path.display()
            ),
        )
        .with_hint("the app may have crashed; start `xyrion` again (a stale socket is replaced on startup)")
    }
}

// ───────────────────────────── audio ─────────────────────────────────────────

struct AudioProbe {
    tool: &'static str,
    sink: Option<String>,
    source: Option<String>,
    sinks: usize,
    sources: usize,
}

enum AudioProbeResult {
    Ok(AudioProbe),
    NoTools,
    Unreachable,
}

fn check_audio() -> Vec<CheckItem> {
    match probe_audio() {
        AudioProbeResult::Ok(probe) => {
            let mut items = Vec::new();
            let tool = probe.tool;
            let out = match &probe.sink {
                Some(name) => ok(
                    "audio output",
                    format!(
                        "default sink: {name} ({} sink(s), via {tool})",
                        probe.sinks
                    ),
                ),
                None if probe.sinks > 0 => warn(
                    "audio output",
                    format!("no default sink; {} sink(s) available (via {tool})", probe.sinks),
                )
                .with_hint("check `wpctl status`; set a default with `wpctl set-default <id>`"),
                None => warn(
                    "audio output",
                    format!("no audio output device found (via {tool})"),
                )
                .with_hint("check `wpctl status` / PipeWire & WirePlumber"),
            };
            let inp = match &probe.source {
                Some(name) => ok(
                    "audio input",
                    format!(
                        "default source: {name} ({} source(s), via {tool})",
                        probe.sources
                    ),
                ),
                None if probe.sources > 0 => warn(
                    "audio input",
                    format!(
                        "no default source; {} source(s) available (via {tool})",
                        probe.sources
                    ),
                )
                .with_hint("check `wpctl status`; set a default with `wpctl set-default <id>`"),
                None => warn(
                    "audio input",
                    format!("no audio input device found (via {tool})"),
                )
                .with_hint("check `wpctl status` / PipeWire & WirePlumber; recording needs a source"),
            };
            items.push(out);
            items.push(inp);
            items
        }
        AudioProbeResult::NoTools => vec![
            skip("audio output", "wpctl/pactl not found; cannot inspect audio"),
            skip("audio input", "wpctl/pactl not found; cannot inspect audio"),
        ],
        AudioProbeResult::Unreachable => vec![
            warn(
                "audio output",
                "audio server not reachable (wpctl/pactl failed)",
            )
            .with_hint("check PipeWire/WirePlumber (`wpctl status`); restart the user session audio services"),
            warn(
                "audio input",
                "audio server not reachable (wpctl/pactl failed)",
            )
            .with_hint("check PipeWire/WirePlumber (`wpctl status`); restart the user session audio services"),
        ],
    }
}

fn probe_audio() -> AudioProbeResult {
    let have_wpctl = find_binary("wpctl").is_some();
    let have_pactl = find_binary("pactl").is_some();
    if !have_wpctl && !have_pactl {
        return AudioProbeResult::NoTools;
    }
    if have_wpctl {
        if let Some(out) = run_cmd("wpctl", &["status"], 2500) {
            if out.ok {
                let p = parse_wpctl_status(&out.stdout);
                if p.sinks > 0 || p.sources > 0 || p.sink.is_some() || p.source.is_some() {
                    return AudioProbeResult::Ok(AudioProbe {
                        tool: "wpctl",
                        sink: p.sink,
                        source: p.source,
                        sinks: p.sinks,
                        sources: p.sources,
                    });
                }
            }
        }
    }
    if have_pactl {
        if let Some(out) = run_cmd("pactl", &["info"], 2500) {
            if out.ok {
                let (sink, source) = parse_pactl_info(&out.stdout);
                if sink.is_some() || source.is_some() {
                    return AudioProbeResult::Ok(AudioProbe {
                        tool: "pactl",
                        sink: sink.clone(),
                        source: source.clone(),
                        sinks: if sink.is_some() { 1 } else { 0 },
                        sources: if source.is_some() { 1 } else { 0 },
                    });
                }
            }
        }
    }
    AudioProbeResult::Unreachable
}

/// Strip terminal tree glyphs (`│ ├ └ ─`) and leading whitespace from a
/// `wpctl status` line.
fn strip_tree_prefix(line: &str) -> &str {
    line.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '│' | '├' | '└' | '─'))
}

struct WpctlParsed {
    sink: Option<String>,
    source: Option<String>,
    sinks: usize,
    sources: usize,
}

fn parse_wpctl_status(text: &str) -> WpctlParsed {
    let mut out = WpctlParsed {
        sink: None,
        source: None,
        sinks: 0,
        sources: 0,
    };
    let mut section = "";
    let mut section_had_default = [false, false];
    for raw in text.lines() {
        let t = strip_tree_prefix(raw);
        if t.is_empty() {
            continue;
        }
        if t.starts_with("Sinks:") {
            section = "sink";
            continue;
        }
        if t.starts_with("Sources:") {
            section = "source";
            continue;
        }
        if t.starts_with("Devices:")
            || t.starts_with("Filters:")
            || t.starts_with("Streams:")
            || t.starts_with("Clients:")
            || t.starts_with("Video")
            || t.starts_with("Audio")
        {
            section = "";
            continue;
        }
        if section.is_empty() {
            continue;
        }
        let (is_default, rest) = match t.strip_prefix('*') {
            Some(r) => (true, r.trim_start()),
            None => (false, t),
        };
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 || rest.as_bytes().get(digits..digits + 2) != Some(&b". "[..]) {
            continue;
        }
        let mut name = rest[digits + 2..].trim().to_string();
        if let Some(idx) = name.rfind(" [vol:") {
            name.truncate(idx);
        }
        let name = name.trim().to_string();
        if section == "sink" {
            out.sinks += 1;
            if is_default && !section_had_default[0] {
                section_had_default[0] = true;
                out.sink = Some(name);
            }
        } else if section == "source" {
            out.sources += 1;
            if is_default && !section_had_default[1] {
                section_had_default[1] = true;
                out.source = Some(name);
            }
        }
    }
    out
}

fn parse_pactl_info(text: &str) -> (Option<String>, Option<String>) {
    let mut sink = None;
    let mut source = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Default Sink:") {
            sink = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("Default Source:") {
            source = Some(rest.trim().to_string());
        }
    }
    (
        sink.filter(|s| !s.is_empty()),
        source.filter(|s| !s.is_empty()),
    )
}

// ───────────────────────────── TTS / STT ─────────────────────────────────────

fn check_piper(paths: &AppPaths, cfg: &Config) -> CheckItem {
    if !cfg.voice.enabled {
        return skip(
            "tts piper",
            "voice disabled in config (`[voice] enabled=false`)",
        );
    }
    let bin_setting = cfg.voice.tts_binary.trim();
    let bin = if bin_setting.is_empty() || bin_setting == "piper" {
        find_binary("piper")
    } else {
        find_binary(bin_setting)
    };
    let model_setting = cfg.voice.tts_model.trim();
    let model = if model_setting.is_empty() {
        paths.default_tts_model()
    } else {
        expand_tilde(model_setting)
    };
    let model_ok = model.is_file();
    let voice = cfg.voice.default_voice.trim();
    let voice_note = if voice.is_empty() {
        "default_voice=legacy piper".to_string()
    } else {
        format!("default_voice={voice}")
    };
    match (bin, model_ok) {
        (Some(b), true) => ok(
            "tts piper",
            format!(
                "piper: {}; voice: {} ({voice_note})",
                b.display(),
                model.display()
            ),
        ),
        (Some(b), false) => warn(
            "tts piper",
            format!(
                "piper found at {} but the voice model is missing: {}",
                b.display(),
                model.display()
            ),
        )
        .with_hint("place the .onnx (+ .onnx.json) in models/piper or set [voice] tts_model; online voices (google/edge) still work"),
        (None, true) => warn(
            "tts piper",
            format!(
                "piper binary not found; voice model present: {} ({voice_note})",
                model.display()
            ),
        )
        .with_hint("install piper or set [voice] tts_binary; online voices (google/edge) still work"),
        (None, false) => warn(
            "tts piper",
            format!(
                "piper binary and voice model missing (model expected at {}, {voice_note})",
                model.display()
            ),
        )
        .with_hint("install piper + a voice under models/piper, or use online voices (google/edge)"),
    }
}

fn check_whisper(paths: &AppPaths, cfg: &Config) -> CheckItem {
    let models_dir = paths.models_dir();
    let mut found: Vec<(String, u64)> = Vec::new();
    for name in [
        "ggml-tiny-q5_1.bin",
        "ggml-base-q5_1.bin",
        "ggml-small-q5_1.bin",
    ] {
        let p = models_dir.join(name);
        if let Ok(meta) = fs::metadata(&p) {
            if meta.is_file() {
                found.push((name.to_string(), meta.len()));
            }
        }
    }
    let configured = {
        let s = cfg.voice.stt_model.trim();
        if s.is_empty() {
            paths.default_stt_model()
        } else {
            expand_tilde(s)
        }
    };
    if found.is_empty() && !configured.is_file() {
        return warn(
            "whisper models",
            format!(
                "no local Whisper model found in {} (cloud STT may still work)",
                models_dir.display()
            ),
        )
        .with_hint("place ggml-tiny/base/small-q5_1.bin in models/, or configure cloud STT (stt_provider=auto + API keys)");
    }
    let available: Vec<String> = found
        .iter()
        .map(|(n, s)| format!("{n} ({})", human_bytes(*s)))
        .collect();
    let avail_txt = if available.is_empty() {
        "none".to_string()
    } else {
        available.join(", ")
    };
    if configured.is_file() {
        ok(
            "whisper models",
            format!(
                "STT local: {}; available: {avail_txt}",
                configured.display()
            ),
        )
    } else {
        warn(
            "whisper models",
            format!(
                "configured STT model missing: {}; available: {avail_txt}",
                configured.display()
            ),
        )
        .with_hint(
            "set [voice] stt_model to an existing ggml file, or use cloud STT (stt_provider=auto)",
        )
    }
}

// ───────────────────────────── wake ──────────────────────────────────────────

fn check_wake(paths: &AppPaths, cfg: &Config) -> Vec<CheckItem> {
    let enabled = cfg.audio.wake_enabled;
    let disabled_detail = "wake disabled in config (`[audio] wake_enabled=false`)";
    let mut items: Vec<CheckItem> = Vec::new();

    // 1. venv python
    let venv_python = paths.wake_venv_python();
    items.push(if !enabled {
        skip("wake venv", disabled_detail)
    } else if venv_python.is_file() {
        ok("wake venv", format!("venv python: {}", venv_python.display()))
    } else {
        warn(
            "wake venv",
            format!("venv python not found: {}", venv_python.display()),
        )
        .with_hint("custom wake training/runtime need the dedicated venv (scripts/setup-wake-kws.sh or the wake setup); legacy whisper wake may still work")
    });

    // 2. helper scripts in <data>/tools/
    let tools = paths.data_dir.join("tools");
    let engine = cfg.audio.wake_engine.trim().to_ascii_lowercase();
    let mut needed: Vec<&str> = vec!["wake_custom.py", "wake_common.py"];
    if engine != "whisper" {
        needed.push("wake_kws.py");
    }
    let missing: Vec<&str> = needed
        .iter()
        .copied()
        .filter(|f| !tools.join(f).is_file())
        .collect();
    items.push(if !enabled {
        skip("wake helper", disabled_detail)
    } else if missing.is_empty() {
        ok(
            "wake helper",
            format!(
                "scripts present in {}: {}",
                tools.display(),
                needed.join(", ")
            ),
        )
    } else {
        warn(
            "wake helper",
            format!(
                "missing helper script(s) in {}: {}",
                tools.display(),
                missing.join(", ")
            ),
        )
        .with_hint("start `xyrion` once to materialize the embedded wake scripts into tools/, or refresh them by updating the app")
    });

    // 3-5. model / threshold / gate
    let model_path = paths.models_dir().join("wake-custom").join("model.json");
    let metrics_path = paths.models_dir().join("wake-custom").join("metrics.json");
    if !enabled {
        items.push(skip("wake model", disabled_detail));
        items.push(skip("wake threshold", disabled_detail));
        items.push(skip("wake gate", disabled_detail));
        return items;
    }
    let model_text = match fs::read_to_string(&model_path) {
        Ok(t) => t,
        Err(_) => {
            items.push(
                warn(
                    "wake model",
                    format!("custom wake model not found: {}", model_path.display()),
                )
                .with_hint("train a custom model in Settings → Voice & wake (legacy whisper/KWS wake stays active until then)"),
            );
            items.push(skip(
                "wake threshold",
                "no custom model (audio.wake_kws_threshold applies to the KWS engine only)",
            ));
            items.push(skip("wake gate", "no custom model"));
            return items;
        }
    };
    let model: serde_json::Value = match serde_json::from_str(&model_text) {
        Ok(v) => v,
        Err(e) => {
            items.push(
                fail(
                    "wake model",
                    format!("{}: invalid JSON: {e}", model_path.display()),
                )
                .with_hint("re-train/re-export the model (Settings → Voice & wake); the runtime falls back to the legacy engine"),
            );
            items.push(skip("wake threshold", "model.json invalid"));
            items.push(skip("wake gate", "model.json invalid"));
            return items;
        }
    };
    let metrics: Option<serde_json::Value> = fs::read_to_string(&metrics_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    items.extend(assess_wake_model(&model, metrics.as_ref(), cfg));
    items
}

/// Pure evaluation of `model.json` (+ optional `metrics.json`): returns exactly
/// three items named `wake model`, `wake threshold`, and `wake gate`.
///
/// Threshold rules: valid `0 < t < 1`; recommended `0.50..=0.95` (below →
/// false-wake risk, above → may miss far calls); mismatch with
/// `metrics.json.threshold` → stale-metrics warning.
/// Gate rules: with `noise_gate=false`, fan/media/hard-negative raw scores must
/// be safely below `threshold - 0.20` (and `fan_raw_max_aug <= 0.30`), and
/// `gate_policy.mode == "high_conf_bypass"` must be valid; with
/// `noise_gate=true`, scores within `0.05` of the threshold warn; a legacy
/// model without gate fields keeps the energy gate on (warn: no bypass
/// recorded).
pub fn assess_wake_model(
    model: &serde_json::Value,
    metrics: Option<&serde_json::Value>,
    _cfg: &Config,
) -> Vec<CheckItem> {
    let fnum = |v: &serde_json::Value, key: &str| v.get(key).and_then(|x| x.as_f64());
    let threshold = fnum(model, "threshold");
    let threshold_valid = matches!(threshold, Some(t) if t > 0.0 && t < 1.0);
    let version = model.get("version").and_then(|v| v.as_u64()).unwrap_or(1);
    let phrase = model
        .get("phrase")
        .and_then(|v| v.as_str())
        .unwrap_or("(no phrase)");
    let trained_at = model
        .get("trained_at")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let has_weights = model
        .get("weights")
        .and_then(|w| w.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    let has_bias = model.get("bias").and_then(|v| v.as_f64()).is_some();

    // ── wake model ──
    let model_item = if !threshold_valid {
        fail(
            "wake model",
            format!(
                "{}: threshold missing or out of range (need 0 < threshold < 1)",
                "model.json"
            ),
        )
        .with_hint("re-train or re-export the model (Settings → Voice & wake)")
    } else if !has_weights || !has_bias {
        warn(
            "wake model",
            format!(
                "v{version} \"{phrase}\": weights/bias missing, threshold {:.2} (incomplete model.json)",
                threshold.unwrap_or(0.0)
            ),
        )
        .with_hint("model.json looks incomplete; re-train/re-export")
    } else {
        ok(
            "wake model",
            format!(
                "v{version} \"{phrase}\": threshold {:.2}, trained {trained_at}",
                threshold.unwrap_or(0.0)
            ),
        )
    };

    // ── wake threshold ──
    let threshold_item = match threshold {
        None => fail(
            "wake threshold",
            "threshold missing in model.json (need 0 < threshold < 1)",
        )
        .with_hint("re-train or re-export the model"),
        Some(t) if t <= 0.0 || t >= 1.0 => fail(
            "wake threshold",
            format!("threshold {t:.2} is outside (0, 1)"),
        )
        .with_hint("re-train or re-export the model; 0.50–0.95 is the recommended range"),
        Some(t) => {
            let metrics_t = metrics.and_then(|m| fnum(m, "threshold"));
            let mismatch = metrics_t.map(|mt| (mt - t).abs() > 0.001).unwrap_or(false);
            let range_note = if t < 0.5 {
                Some(format!(
                    "threshold {t:.2} is below recommended 0.50 (false-wake risk)"
                ))
            } else if t > 0.95 {
                Some(format!(
                    "threshold {t:.2} is above recommended 0.95 (may miss far calls)"
                ))
            } else {
                None
            };
            match (range_note, mismatch) {
                (None, false) => ok(
                    "wake threshold",
                    format!("threshold {t:.2} within recommended 0.50–0.95"),
                ),
                (Some(note), false) => warn("wake threshold", note).with_hint(
                    "re-train with the v0.10 trainer (threshold scan 0.30–0.90 + margin); adjust via trainer rather than hand-editing",
                ),
                (range, true) => {
                    let mt = metrics_t.unwrap_or(t);
                    let detail = match range {
                        Some(r) => format!("{r}; metrics.json says {mt:.2}"),
                        None => format!(
                            "threshold {t:.2} vs metrics.json says {mt:.2} (stale metrics?)"
                        ),
                    };
                    warn("wake threshold", detail)
                        .with_hint("metrics.json does not match model.json; re-export/re-train so the UI and reports agree")
                }
            }
        }
    };

    // ── wake gate ──
    let gate_item = match threshold {
        None => warn(
            "wake gate",
            "cannot evaluate gate: model.json has no valid threshold",
        )
        .with_hint("fix/re-train the model first"),
        Some(t) if !(t > 0.0 && t < 1.0) => warn(
            "wake gate",
            format!("cannot evaluate gate: threshold {t:.2} is invalid"),
        )
        .with_hint("fix/re-train the model first"),
        Some(t) => {
            let noise_gate = model.get("noise_gate").and_then(|v| v.as_bool());
            let fan = fnum(model, "fan_raw_max");
            let fan_aug = fnum(model, "fan_raw_max_aug");
            let media = fnum(model, "media_raw_max");
            let hard = fnum(model, "hard_neg_raw_max");
            let policy = model.get("gate_policy");
            let policy_mode = policy.and_then(|p| p.get("mode")).and_then(|v| v.as_str());
            let bypass = policy
                .and_then(|p| p.get("bypass_margin"))
                .and_then(|v| v.as_f64());
            let min_rms = policy
                .and_then(|p| p.get("min_window_rms"))
                .and_then(|v| v.as_f64());
            let opt = |v: Option<f64>| match v {
                Some(x) => format!("{x:.3}"),
                None => "n/a".to_string(),
            };
            let mut detail = format!(
                "noise_gate={}, fan_raw_max={}, fan_raw_max_aug={}, margin={}",
                match noise_gate {
                    Some(true) => "ON",
                    Some(false) => "OFF",
                    None => "absent (legacy → ON)",
                },
                opt(fan),
                opt(fan_aug),
                match fan_aug {
                    Some(f) => format!("{:.3}", t - f),
                    None => "n/a".to_string(),
                }
            );
            if media.is_some() || hard.is_some() {
                detail.push_str(&format!(
                    ", media_raw_max={}, hard_neg_raw_max={}",
                    opt(media),
                    opt(hard)
                ));
            }
            detail.push_str(&format!(
                ", policy={}",
                match (policy_mode, bypass, min_rms) {
                    (Some(m), Some(b), Some(r)) => {
                        format!("{m} (bypass_margin={b:.2}, min_window_rms={r:.3})")
                    }
                    _ => "legacy (no high-conf bypass)".to_string(),
                }
            ));
            let mut status = CheckStatus::Ok;
            let mut hint: Option<String> = None;
            // Malformed gate_policy (trainer always writes all three fields).
            if let Some(p) = policy {
                let well_formed = p.is_object()
                    && policy_mode == Some("high_conf_bypass")
                    && bypass.map(|b| b > 0.0 && b < 1.0).unwrap_or(false)
                    && min_rms.map(|r| r > 0.0).unwrap_or(false);
                if !well_formed {
                    status = CheckStatus::Warn;
                    hint = Some(
                        "gate_policy malformed; expected {\"mode\":\"high_conf_bypass\",\"bypass_margin\":0.10,\"min_window_rms\":0.012} — re-train/re-export"
                            .to_string(),
                    );
                }
            }
            match noise_gate {
                Some(false) => {
                    let fan_safe = fan_aug.map(|f| f <= t - 0.20 && f <= 0.30).unwrap_or(false);
                    let media_safe = media.map(|m| m <= t - 0.20).unwrap_or(true);
                    let hard_safe = hard.map(|m| m <= t - 0.20).unwrap_or(true);
                    if fan_aug.is_none() {
                        status = CheckStatus::Warn;
                        hint = Some(
                            "noise_gate=false but fan_raw_max_aug is missing; cannot verify fan safety"
                                .to_string(),
                        );
                    } else if !(fan_safe && media_safe && hard_safe) {
                        status = CheckStatus::Warn;
                        hint = Some(format!(
                            "noise_gate=false is unsafe: negative scores must be <= threshold-0.20 ({:.3}) and fan_raw_max_aug <= 0.30; keep the noise gate ON or re-train with more fan/media negatives",
                            t - 0.20
                        ));
                    } else if policy.is_none() {
                        status = CheckStatus::Warn;
                        hint = Some(
                            "noise_gate=false without gate_policy; the trainer always records gate_policy — re-train to get high_conf_bypass + energy gate"
                                .to_string(),
                        );
                    }
                }
                Some(true) => {
                    let close = |v: Option<f64>| v.map(|x| x > t - 0.05).unwrap_or(false);
                    if close(fan_aug) || close(media) || close(hard) {
                        status = CheckStatus::Warn;
                        hint = Some(
                            "negative scores are within 0.05 of the threshold; add fan/media negatives and re-train"
                                .to_string(),
                        );
                    }
                }
                None => {
                    status = CheckStatus::Warn;
                    if hint.is_none() {
                        hint = Some(
                            "legacy model without noise_gate/gate_policy: the runtime keeps the energy gate ON and never high-confidence-bypasses; re-train with the v0.10 trainer to record gate metrics"
                                .to_string(),
                        );
                    }
                }
            }
            let mut item = CheckItem::new("wake gate", status, detail);
            item.hint = hint;
            item
        }
    };

    vec![model_item, threshold_item, gate_item]
}

// ───────────────────────────── overlay ───────────────────────────────────────

fn check_overlay(paths: &AppPaths, cfg: &Config) -> Vec<CheckItem> {
    let mut items: Vec<CheckItem> = Vec::new();

    // 1. qs binary (+ version)
    let qs_item = match find_binary("qs") {
        Some(p) => {
            let version = run_cmd("qs", &["--version"], 1500)
                .filter(|o| o.ok)
                .map(|o| {
                    o.stdout
                        .lines()
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_string()
                })
                .filter(|s| !s.is_empty());
            match version {
                Some(v) => ok("overlay qs", format!("{v} ({})", p.display())),
                None => ok("overlay qs", format!("qs: {}", p.display())),
            }
        }
        None => warn(
            "overlay qs",
            "qs (Quickshell) not found in PATH",
        )
        .with_hint("install quickshell / noctalia-qs; until then overlay falls back to egui windows and orb mode falls back to compact"),
    };
    items.push(qs_item);

    // 2. QML directory
    let qml_dir = find_overlay_qml_dir(paths, cfg);
    let qml_item = match qml_dir {
        Some((dir, count)) => ok(
            "overlay qml",
            format!("{} ({count} QML file(s))", dir.display()),
        ),
        None => warn(
            "overlay qml",
            format!(
                "overlay QML not found (looked in {}, {}/overlay, {}/assets/overlay)",
                paths.data_dir.join("tools/overlay").display(),
                env!("CARGO_MANIFEST_DIR"),
                env!("CARGO_MANIFEST_DIR")
            ),
        )
        .with_hint("the overlay QML is materialized to <data>/tools/overlay when the app starts (or ships in overlay/); `tampilkan` images fall back to egui windows until then"),
    };
    items.push(qml_item);

    // 3. overlay socket
    let sock = runtime_dir().join("xyrion-overlay.sock");
    let orb_mode = cfg.overlay.enabled && cfg.overlay.orb_enabled;
    let sock_item = if sock.exists() {
        ok(
            "overlay socket",
            format!("overlay running: {}", sock.display()),
        )
    } else {
        let mut it = skip(
            "overlay socket",
            format!("overlay not running ({} not found)", sock.display()),
        );
        if orb_mode {
            it = it.with_hint(
                "the overlay is spawned lazily by the app; start `xyrion` (and `qs -p overlay --allow-duplicate` manually only for debugging)",
            );
        }
        it
    };
    items.push(sock_item);

    // 4. overlay / orb config (v0.18: dashboard + orb overlay always active)
    let mode_item = if !cfg.overlay.enabled {
        warn(
            "overlay mode",
            "[overlay] enabled=false — orb overlay disabled, `tampilkan` images open in windows",
        )
        .with_hint("set [overlay] enabled=true to restore the orb overlay")
    } else if !cfg.overlay.orb_enabled {
        warn(
            "overlay mode",
            "[overlay] orb_enabled=false — orb overlay disabled",
        )
        .with_hint("set [overlay] orb_enabled=true to restore the orb overlay")
    } else {
        ok(
            "overlay mode",
            format!(
                "dashboard + orb overlay (overlay on, orb on, reduced_motion={}, orb_persist_position={}, orb_fps={})",
                cfg.overlay.reduced_motion,
                cfg.overlay.orb_persist_position,
                cfg.overlay.orb_fps
            ),
        )
    };
    items.push(mode_item);

    // 5. orb position state
    let orb_file = paths.data_dir.join("overlay").join("orb.json");
    let reduced_env = std::env::var("XYRION_OVERLAY_REDUCED_MOTION")
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes"
        })
        .unwrap_or(false);
    let state_item = if !cfg.overlay.orb_persist_position && !reduced_env {
        skip(
            "overlay state",
            "orb position persistence disabled (`[overlay] orb_persist_position=false`)",
        )
    } else if !orb_file.exists() {
        skip(
            "overlay state",
            format!(
                "no {} yet (default orb position; saved on drag)",
                orb_file.display()
            ),
        )
    } else {
        match fs::read_to_string(&orb_file)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        {
            Some(v) if v.is_object() => {
                let x = v.get("x").and_then(|x| x.as_f64());
                let y = v.get("y").and_then(|y| y.as_f64());
                let mut detail = match (x, y) {
                    (Some(x), Some(y)) => format!("orb position saved: x={x:.0}, y={y:.0}"),
                    _ => "orb.json present (no x/y)".to_string(),
                };
                if let Some(pinned) = v.get("pinned").and_then(|p| p.as_bool()) {
                    detail.push_str(&format!(", pinned={pinned}"));
                }
                if cfg.overlay.reduced_motion || reduced_env {
                    detail.push_str(", reduced_motion=true");
                }
                ok("overlay state", detail)
            }
            _ => warn(
                "overlay state",
                format!("{} is not valid JSON", orb_file.display()),
            )
            .with_hint(
                "delete it or run `xyrion orb reset` to fall back to the default orb position",
            ),
        }
    };
    items.push(state_item);

    items
}

fn find_overlay_qml_dir(paths: &AppPaths, cfg: &Config) -> Option<(PathBuf, usize)> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let configured = cfg.overlay.qml_dir.trim();
    if !configured.is_empty() {
        candidates.push(expand_tilde(configured));
    }
    if let Ok(env_dir) = std::env::var("XYRION_OVERLAY_DIR") {
        let env_dir = env_dir.trim();
        if !env_dir.is_empty() {
            candidates.push(expand_tilde(env_dir));
        }
    }
    candidates.push(paths.data_dir.join("tools").join("overlay"));
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    candidates.push(manifest.join("overlay"));
    candidates.push(manifest.join("assets").join("overlay"));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("overlay"));
        candidates.push(cwd.join("assets").join("overlay"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("overlay"));
            candidates.push(dir.join("assets").join("overlay"));
        }
    }
    for cand in candidates {
        if !cand.is_dir() {
            continue;
        }
        let count = count_qml_files(&cand, 0);
        if count > 0 || cand.join("shell.qml").is_file() {
            let count = count.max(1);
            return Some((cand, count));
        }
    }
    None
}

fn count_qml_files(dir: &Path, depth: usize) -> usize {
    if depth > 6 {
        return 0;
    }
    let mut n = 0;
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            n += count_qml_files(&p, depth + 1);
        } else if meta.is_file()
            && p.extension()
                .map(|e| e.eq_ignore_ascii_case("qml"))
                .unwrap_or(false)
        {
            n += 1;
        }
    }
    n
}

// ───────────────────────────── desktop tools ─────────────────────────────────

/// v0.12 native document overlay tooling: PDF pages need poppler-utils;
/// Markdown/text need Chromium; Office needs LibreOffice. Missing optional
/// tools are warnings because the feature falls back to artifact windows.
fn check_documents(cfg: &Config) -> Vec<CheckItem> {
    let mut items = Vec::new();
    let pdftoppm = find_binary("pdftoppm");
    let pdfinfo = find_binary("pdfinfo");
    match (&pdftoppm, &pdfinfo) {
        (Some(_), Some(_)) => items.push(ok("documents pdf", "poppler-utils (pdftoppm + pdfinfo) available")),
        _ => items.push(warn(
            "documents pdf",
            "poppler-utils missing (pdftoppm/pdfinfo) — PDF overlay falls back to the artifact window",
        )),
    }
    let chrome = if !cfg.documents.chromium_bin.trim().is_empty() {
        find_binary(cfg.documents.chromium_bin.trim())
    } else {
        [
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
        ]
        .iter()
        .find_map(|n| find_binary(n))
    };
    match chrome {
        Some(p) => items.push(ok(
            "documents markdown",
            format!("Chromium available ({})", p.display()),
        )),
        None => items.push(warn(
            "documents markdown",
            "Chromium not found — Markdown/text overlay falls back to the artifact window (set [documents] chromium_bin)",
        )),
    }
    let soffice = find_binary("soffice").or_else(|| find_binary("libreoffice"));
    match soffice {
        Some(p) => items.push(ok(
            "documents office",
            format!("LibreOffice available ({})", p.display()),
        )),
        None => items.push(warn(
            "documents office",
            "LibreOffice not installed — DOCX/XLSX/PPTX overlay falls back to the artifact window (install libreoffice-fresh)",
        )),
    }
    items
}

fn check_niri() -> CheckItem {
    if let Ok(sock) = std::env::var("NIRI_SOCKET") {
        let sock = sock.trim();
        if !sock.is_empty() {
            let p = Path::new(sock);
            if p.exists() {
                return ok("niri", format!("NIRI_SOCKET={sock} (active)"));
            }
            return warn("niri", format!("NIRI_SOCKET={sock} does not exist"))
                .with_hint("is niri running? start a niri session or unset the stale NIRI_SOCKET");
        }
    }
    let rt = runtime_dir();
    if let Ok(rd) = fs::read_dir(&rt) {
        let mut found: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .map(|n| {
                        let n = n.to_string_lossy();
                        n.starts_with("niri.") && n.ends_with(".sock")
                    })
                    .unwrap_or(false)
            })
            .collect();
        found.sort();
        if let Some(p) = found.first() {
            return ok("niri", format!("niri IPC socket: {}", p.display()));
        }
    }
    warn(
        "niri",
        format!(
            "niri socket not found (NIRI_SOCKET unset; no niri.*.sock in {})",
            rt.display()
        ),
    )
    .with_hint("niri is the target compositor: real-window open/move and overlay layer-shell need niri; run inside niri or set NIRI_SOCKET")
}

fn check_ydotool() -> CheckItem {
    match find_binary("ydotool") {
        Some(p) => ok("ydotool", format!("ydotool: {}", p.display())),
        None => warn("ydotool", "ydotool not found in PATH").with_hint(
            "install ydotool for keyboard/mouse fallback (computer_use); pointer moves alone can use xyrion-absptr",
        ),
    }
}

fn check_dictation(cfg: &Config) -> CheckItem {
    let d = &cfg.dictation;
    if !d.enabled {
        return skip(
            "dikte",
            "dictation disabled in config ([dictation] enabled=false)",
        );
    }
    let key_ok = crate::hold_key::parse_hold_keys(&d.keys)
        .ok()
        .flatten()
        .is_some();
    let sock_ok = std::env::var("YDOTOOL_SOCKET")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| runtime_dir().join(".ydotool_socket"))
        .exists();
    let bin = find_binary("ydotool");
    let keymap = crate::dictation::typing::Keymap::detect();
    let layout = crate::dictation::typing::detect_layout();
    let layout_txt = if layout.1.is_empty() {
        layout.0.clone()
    } else {
        format!("{}/{}", layout.0, layout.1)
    };
    if !key_ok {
        return warn("dikte", format!("keybind tidak valid: {:?}", d.keys)).with_hint(
            "perbaiki [dictation] keys di config.toml atau tab Kamus (mis. lalt+lsuper)",
        );
    }
    match (bin, sock_ok, keymap) {
        (Some(p), true, Ok(_)) => ok(
            "dikte",
            format!(
                "siap: {} · keybind {} · layout {} · {} perintah kustom · trigger {:?}",
                p.display(),
                d.keys,
                layout_txt,
                d.commands.len(),
                d.trigger
            ),
        ),
        (Some(p), true, Err(e)) => warn(
            "dikte",
            format!("ydotool {} siap, tetapi keymap xkb gagal: {e}", p.display()),
        )
        .with_hint("pastikan libxkbcommon terpasang"),
        (Some(p), false, _) => warn(
            "dikte",
            format!("ydotool {} ada, tetapi ydotoold socket tidak ditemukan", p.display()),
        )
        .with_hint("jalankan `ydotoold` (socket $XDG_RUNTIME_DIR/.ydotool_socket); dikte akan berhenti dengan error saat mulai tanpa daemon"),
        (None, _, _) => warn("dikte", "ydotool tidak ditemukan di PATH")
            .with_hint("install ydotool atau nonaktifkan [dictation] enabled=false"),
    }
}

fn check_absptr() -> CheckItem {
    let sock = runtime_dir().join("xyrion-absptr.sock");
    let bin = find_binary("xyrion-absptr");
    if sock.exists() {
        ok(
            "absptr",
            match &bin {
                Some(b) => format!(
                    "daemon active (socket {}; binary {})",
                    sock.display(),
                    b.display()
                ),
                None => format!("daemon active (socket {})", sock.display()),
            },
        )
    } else if let Some(b) = bin {
        warn(
            "absptr",
            format!(
                "daemon not running ({} missing; binary: {})",
                sock.display(),
                b.display()
            ),
        )
        .with_hint("start `xyrion-absptr` in the niri session so the AI cursor can move/click the real pointer")
    } else {
        warn(
            "absptr",
            format!(
                "xyrion-absptr binary and socket not found (expected {})",
                sock.display()
            ),
        )
        .with_hint("build/install xyrion-absptr and run it in the niri session (AI pointer move/click via computer_use unavailable until then)")
    }
}

fn check_playerctl() -> CheckItem {
    match find_binary("playerctl") {
        Some(p) => ok("playerctl", format!("playerctl: {}", p.display())),
        None => skip(
            "playerctl",
            "optional: playerctl not installed (media_* controls unavailable)",
        )
        .with_hint("install playerctl with your package manager for media controls (e.g. `sudo pacman -S playerctl`)"),
    }
}

// ───────────────────────────── disk guard ────────────────────────────────────

/// Parse `df -Pk <path>` → `(available_bytes, total_bytes)`.
fn disk_free(path: &Path) -> Option<(u64, u64)> {
    let path_str = path.to_string_lossy().to_string();
    let out = run_cmd("df", &["-Pk", &path_str], 2500)?;
    if !out.ok {
        return None;
    }
    let line = out.stdout.lines().rev().find(|l| !l.trim().is_empty())?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 4 {
        return None;
    }
    let total_kb = cols[1].parse::<u64>().ok()?;
    let avail_kb = cols[3].parse::<u64>().ok()?;
    Some((avail_kb.saturating_mul(1024), total_kb.saturating_mul(1024)))
}

/// Pure disk threshold evaluation (unit-tested): `< Fail` → Fail, `< Warn` →
/// Warn, else Ok. Detail shows GB free/total and % free.
fn disk_free_item(name: &str, mount: &str, avail: u64, total: u64) -> CheckItem {
    let avail_gb = avail as f64 / GIB as f64;
    let total_gb = total as f64 / GIB as f64;
    let pct_free = if total > 0 {
        (avail as f64 / total as f64) * 100.0
    } else {
        0.0
    };
    let detail =
        format!("{mount}: {avail_gb:.1} GB free of {total_gb:.1} GB ({pct_free:.0}% free)");
    let hint = "free space: `xyrion doctor --clean` (dry-run first; safe caches only), `cargo clean`, or move target/ to /mnt with CARGO_TARGET_DIR";
    if avail < DISK_FAIL_BYTES {
        fail(name, format!("{detail} — below 8 GB, critically low"))
            .with_hint("free space now: `xyrion doctor --clean`, `cargo clean`; move target/ to /mnt; check `xyrion doctor --disk`")
    } else if avail < DISK_WARN_BYTES {
        warn(name, format!("{detail} — below 15 GB warning")).with_hint(hint)
    } else {
        ok(name, detail)
    }
}

fn check_disk_space(name: &str, mount: &str) -> CheckItem {
    let path = Path::new(mount);
    if mount != "/" && (!path.is_dir() || !is_mount_point(path)) {
        return warn(
            name,
            format!("{mount} is not mounted (backup target unavailable)"),
        )
        .with_hint("connect/mount the external drive; or point [backup] dir / XYRION_BACKUP_DIR at another folder");
    }
    match disk_free(path) {
        Some((avail, total)) => disk_free_item(name, mount, avail, total),
        None => warn(
            name,
            format!("could not read disk usage for {mount} (`df -Pk` failed)"),
        )
        .with_hint("check `df -h` manually"),
    }
}

fn disk_checks(paths: &AppPaths, full: bool) -> Vec<CheckItem> {
    let mut items: Vec<CheckItem> = Vec::new();
    items.push(check_disk_space("disk /", "/"));
    items.push(check_disk_space(
        "disk /mnt/xiryuudrive",
        "/mnt/xiryuudrive",
    ));
    items.extend(size_items(paths, full));
    items
}

fn size_item(
    name: &str,
    path: &Path,
    warn_bytes: Option<u64>,
    hint: Option<&str>,
    missing_detail: &str,
) -> CheckItem {
    if !path.exists() {
        return skip(name, format!("{missing_detail} ({})", path.display()));
    }
    let size = dir_size(path);
    let detail = format!("{} ({})", human_bytes(size), path.display());
    match warn_bytes {
        Some(limit) if size > limit => {
            let mut it = warn(
                name,
                format!("{detail} — above {} threshold", human_bytes(limit)),
            );
            if let Some(h) = hint {
                it = it.with_hint(h);
            }
            it
        }
        _ => {
            let mut it = ok(name, detail);
            if let Some(h) = hint {
                // Informational hint even below the threshold (e.g. target/).
                it = it.with_hint(h);
            }
            it
        }
    }
}

fn repo_target_dir() -> Option<PathBuf> {
    if let Ok(t) = std::env::var("CARGO_TARGET_DIR") {
        let p = PathBuf::from(t);
        if p.is_dir() {
            return Some(p);
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cand = manifest.join("target");
    if cand.is_dir() {
        return Some(cand);
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cand = cwd.join("target");
        if cand.is_dir() {
            return Some(cand);
        }
    }
    None
}

fn size_items(paths: &AppPaths, full: bool) -> Vec<CheckItem> {
    let mut items: Vec<CheckItem> = Vec::new();
    let cache = cache_root();
    items.push(size_item(
        "size cache",
        &cache,
        Some(CACHE_WARN_BYTES),
        Some("`xyrion doctor --clean` (dry-run first) removes ~/.cache/xyrion entries older than 7 days"),
        "cache dir not present",
    ));
    if full {
        items.push(size_item(
            "size screenshots",
            &paths.data_dir.join("screenshots"),
            Some(SCREENSHOTS_WARN_BYTES),
            Some(
                "`xyrion doctor --clean` removes screenshots older than 30 days (image files only)",
            ),
            "screenshots dir not present",
        ));
        items.push(size_item(
            "size backups",
            &paths.data_dir.join("backups"),
            Some(BACKUPS_WARN_BYTES),
            Some(
                "local pre-restore backups; keep the newest few or move them to the external drive",
            ),
            "backups dir not present",
        ));
        items.push(size_item(
            "size wake-training",
            &paths.data_dir.join("wake-training"),
            Some(TRAINING_WARN_BYTES),
            Some("wake recordings are NEVER deleted by --clean; archive old sessions manually if needed (they are excluded from backups by default)"),
            "wake-training dir not present",
        ));
        items.push(size_item(
            "size media-cache",
            &paths.data_dir.join("media-cache"),
            Some(MEDIA_CACHE_WARN_BYTES),
            Some("media cache; not touched by --clean (safe to clear manually only while the app is stopped)"),
            "media-cache dir not present",
        ));
    }
    match repo_target_dir() {
        Some(target) => items.push(size_item(
            "size target",
            &target,
            Some(TARGET_WARN_BYTES),
            Some("`cargo clean` or move the build dir to /mnt (e.g. CARGO_TARGET_DIR=/mnt/xiryuudrive/xyrion-target)"),
            "target dir not present",
        )),
        None => items.push(skip(
            "size target",
            "no repo target/ checkout found (installed build or CARGO_TARGET_DIR unset)",
        )),
    }
    if full {
        items.push(check_tmp_xyrion());
    }
    items
}

fn check_tmp_xyrion() -> CheckItem {
    let tmp = Path::new("/tmp");
    let mut count = 0usize;
    let mut total = 0u64;
    let mut names: Vec<String> = Vec::new();
    let mut old = 0usize;
    let cutoff = Duration::from_secs(TMP_MAX_AGE_DAYS * 86400);
    let now = SystemTime::now();
    if let Ok(rd) = fs::read_dir(tmp) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with("xyrion-") {
                continue;
            }
            count += 1;
            total = total.saturating_add(size_walk(&entry.path()));
            if names.len() < 6 {
                names.push(name.clone());
            }
            if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                if is_older_than(&meta, now, cutoff) {
                    old += 1;
                }
            }
        }
    }
    if count == 0 {
        return ok("size /tmp/xyrion-*", "none");
    }
    let mut detail = format!(
        "{count} entries, {} ({}{})",
        human_bytes(total),
        names.join(", "),
        if count > names.len() { ", …" } else { "" }
    );
    if old > 0 {
        detail.push_str(&format!("; {old} older than {TMP_MAX_AGE_DAYS} days"));
    }
    let clean_hint = "`xyrion doctor --clean` (dry-run default) removes only known-safe temp prefixes older than 7 days; evidence dirs, logs and DB snapshots are never touched";
    if total > TMP_WARN_BYTES {
        warn(
            "size /tmp/xyrion-*",
            format!("{detail} — above {} threshold", human_bytes(TMP_WARN_BYTES)),
        )
        .with_hint(clean_hint)
    } else if old > 0 {
        ok("size /tmp/xyrion-*", detail).with_hint(clean_hint)
    } else {
        ok("size /tmp/xyrion-*", detail)
    }
}

// ───────────────────────────── battery / version ─────────────────────────────

fn read_battery() -> Option<(String, u8, String)> {
    let base = Path::new("/sys/class/power_supply");
    let rd = fs::read_dir(base).ok()?;
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("BAT") {
            continue;
        }
        let cap = fs::read_to_string(entry.path().join("capacity"))
            .ok()?
            .trim()
            .parse::<u8>()
            .ok()?;
        let status = fs::read_to_string(entry.path().join("status"))
            .unwrap_or_default()
            .trim()
            .to_string();
        return Some((name, cap, status));
    }
    None
}

fn check_battery() -> CheckItem {
    match read_battery() {
        None => skip(
            "battery",
            "no battery found in /sys/class/power_supply/BAT* (desktop/AC)",
        ),
        Some((name, cap, status)) => {
            let detail = format!("{name}: {cap}% ({status})");
            if status.eq_ignore_ascii_case("Discharging") && cap <= 20 {
                warn("battery", detail)
                    .with_hint("battery at or below 20% while discharging; connect the charger")
            } else {
                ok("battery", detail)
            }
        }
    }
}

fn check_version() -> CheckItem {
    let mut detail = format!("xyrion {}", env!("CARGO_PKG_VERSION"));
    if let Some(short) = git_short_hash() {
        detail.push_str(&format!(" (git {short})"));
    }
    ok("version", detail)
}

fn git_short_hash() -> Option<String> {
    let manifest = env!("CARGO_MANIFEST_DIR");
    let out = run_cmd(
        "git",
        &["-C", manifest, "rev-parse", "--short", "HEAD"],
        1500,
    )?;
    if !out.ok {
        return None;
    }
    let s = out.stdout.trim().to_string();
    if s.is_empty() || s.len() > 24 {
        None
    } else {
        Some(s)
    }
}

// ───────────────────────────── clean_safe ────────────────────────────────────

/// Q5 `xyrion doctor --clean`: delete only safe caches/temp. Returns the
/// absolute paths deleted (or that would be deleted when `dry_run` is true).
///
/// Never touches: `~/Pictures`, `xyrion.db` (+ WAL/SHM/journal), `models/`,
/// `wake-training/`, `skills/`, `config.toml`, `backups/`, logs, screenshots
/// newer than 30 days, non-image files, or `/tmp/xyrion-v010-*` evidence.
///
/// Rules:
/// 1. entries directly under `~/.cache/xyrion/` (or `$XDG_CACHE_HOME/xyrion/`)
///    older than 7 days — regular files or directories, symlinks skipped;
/// 2. image files directly under `<data>/screenshots/` older than 30 days;
/// 3. `/tmp/xyrion-<safe-prefix>*` older than 7 days, where safe prefixes are
///    `xyrion-media-`, `xyrion-selftest-`, `xyrion-tmp-`, `xyrion-temp-`,
///    `xyrion-tts-`, `xyrion-cache-` (and names containing `v010`/`shot`/
///    `backup` are always skipped).
///
/// Symlinked scan roots (`~/.cache/xyrion`, `screenshots/`) are refused so a
/// link can never make the cleaner walk into e.g. `~/Pictures`.
pub fn clean_safe(paths: &AppPaths, dry_run: bool) -> Vec<String> {
    clean_safe_at(
        paths,
        &cache_root(),
        Path::new("/tmp"),
        SystemTime::now(),
        dry_run,
    )
}

/// Testable core of [`clean_safe`]: explicit cache base, temp root, and "now".
fn clean_safe_at(
    paths: &AppPaths,
    cache_base: &Path,
    tmp_root: &Path,
    now: SystemTime,
    dry_run: bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    // 1. cache entries older than 7 days.
    if is_real_dir(cache_base) {
        let cutoff = Duration::from_secs(CACHE_MAX_AGE_DAYS * 86400);
        for entry in read_dir_sorted(cache_base) {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if !is_older_than(&meta, now, cutoff) {
                continue;
            }
            if !p.starts_with(cache_base) {
                continue;
            }
            if remove_entry(&p, meta.is_dir(), dry_run) {
                out.push(p.display().to_string());
            }
        }
    }

    // 2. screenshots: image files directly in <data>/screenshots older than 30 days.
    let shots = paths.data_dir.join("screenshots");
    if is_real_dir(&shots) {
        let cutoff = Duration::from_secs(SCREENSHOTS_MAX_AGE_DAYS * 86400);
        for entry in read_dir_sorted(&shots) {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if !meta.is_file() || !is_screenshot_file(&p) {
                continue;
            }
            if !is_older_than(&meta, now, cutoff) {
                continue;
            }
            if !p.starts_with(&shots) {
                continue;
            }
            if remove_entry(&p, false, dry_run) {
                out.push(p.display().to_string());
            }
        }
    }

    // 3. known-safe /tmp temp entries older than 7 days.
    if is_real_dir(tmp_root) {
        let cutoff = Duration::from_secs(TMP_MAX_AGE_DAYS * 86400);
        for entry in read_dir_sorted(tmp_root) {
            let name = entry.file_name().to_string_lossy().to_string();
            if !is_safe_tmp_name(&name) {
                continue;
            }
            // Defense in depth: never touch evidence dirs or the app's real data/config.
            if name.contains("v010") || name.contains("shot") || name.contains("backup") {
                continue;
            }
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if !is_older_than(&meta, now, cutoff) {
                continue;
            }
            if p.starts_with(&paths.data_dir) || p.starts_with(&paths.config_dir) {
                continue;
            }
            if remove_entry(&p, meta.is_dir(), dry_run) {
                out.push(p.display().to_string());
            }
        }
    }

    out.sort();
    out
}

fn is_real_dir(p: &Path) -> bool {
    match fs::symlink_metadata(p) {
        Ok(meta) => meta.is_dir() && !meta.file_type().is_symlink(),
        Err(_) => false,
    }
}

fn read_dir_sorted(dir: &Path) -> Vec<fs::DirEntry> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    entries
}

fn is_screenshot_file(p: &Path) -> bool {
    p.extension()
        .map(|e| {
            let ext = e.to_string_lossy().to_ascii_lowercase();
            IMAGE_EXTENSIONS.contains(&ext.as_str())
        })
        .unwrap_or(false)
}

fn is_safe_tmp_name(name: &str) -> bool {
    SAFE_TMP_PREFIXES
        .iter()
        .any(|prefix| name.len() > prefix.len() && name.starts_with(*prefix))
}

fn is_older_than(meta: &fs::Metadata, now: SystemTime, cutoff: Duration) -> bool {
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
    age >= cutoff
}

/// Delete (or pretend to) one entry; returns true when it was/would be removed.
fn remove_entry(path: &Path, is_dir: bool, dry_run: bool) -> bool {
    if dry_run {
        return true;
    }
    if is_dir {
        fs::remove_dir_all(path).is_ok()
    } else {
        fs::remove_file(path).is_ok()
    }
}

// ───────────────────────────── size helpers ──────────────────────────────────

fn dir_size(path: &Path) -> u64 {
    if let Ok(out) = Command::new("du").arg("-sb").arg("--").arg(path).output() {
        if out.status.success() {
            if let Some(tok) = String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
            {
                if let Ok(n) = tok.parse::<u64>() {
                    return n;
                }
            }
        }
    }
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
                "xyrion-v010-qw-doctor-{}-{}-{}",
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

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn make_paths(root: &Path) -> AppPaths {
        AppPaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            socket_path: root.join("run/xyrion.sock"),
        }
    }

    fn days(n: u64) -> Duration {
        Duration::from_secs(n * 86400)
    }

    // ── format / status / JSON / exit code ──

    #[test]
    fn format_text_aligns_rows_hints_and_summary() {
        let items = vec![
            ok("config", "valid: /tmp/config.toml"),
            warn(
                "disk /",
                "/: 10.0 GB free of 100.0 GB (10% free) — below 15 GB warning",
            )
            .with_hint("run `xyrion doctor --clean`"),
            fail("audio output", "no audio output device found"),
            skip("playerctl", "optional: not installed"),
        ];
        let text = format_text(&items);
        assert!(text.starts_with("Xyrion "));
        assert!(text.contains("doctor\n"));
        assert!(text.contains("[ OK ] config"));
        assert!(text.contains("[WARN] disk /"));
        assert!(text.contains("[FAIL] audio output"));
        assert!(text.contains("[SKIP] playerctl"));
        assert!(text.contains("hint: run `xyrion doctor --clean`"));
        // Hint line aligns under the detail column (not the status column).
        let hint_line = text.lines().find(|l| l.contains("hint: run")).unwrap();
        assert!(hint_line.starts_with("       "));
        assert!(hint_line.trim_start().starts_with("hint:"));
        assert!(text.contains("Summary: 1 ok, 1 warn, 1 fail, 1 skip"));
        // Deterministic width/order.
        assert_eq!(text, format_text(&items));
    }

    #[test]
    fn format_text_handles_empty_list() {
        let text = format_text(&[]);
        assert!(text.contains("Summary: 0 ok, 0 warn, 0 fail, 0 skip"));
    }

    #[test]
    fn to_json_is_valid_and_carries_status_names_and_hints() {
        let items = vec![
            ok("config", "valid"),
            warn("disk /", "low").with_hint("free space"),
            fail("audio", "down"),
            skip("playerctl", "optional"),
        ];
        let json = to_json(&items);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 4);
        assert_eq!(arr[0]["name"], "config");
        assert_eq!(arr[0]["status"], "ok");
        assert_eq!(arr[0]["detail"], "valid");
        assert!(arr[0]["hint"].is_null());
        assert_eq!(arr[1]["status"], "warn");
        assert_eq!(arr[1]["hint"], "free space");
        assert_eq!(arr[2]["status"], "fail");
        assert_eq!(arr[3]["status"], "skip");
        // Round-trips through CheckItem.
        let back: Vec<CheckItem> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, items);
    }

    #[test]
    fn exit_code_only_fails_on_fail_items() {
        assert_eq!(exit_code(&[]), 0);
        assert_eq!(
            exit_code(&[ok("a", "x"), warn("b", "y"), skip("c", "z")]),
            0
        );
        assert_eq!(exit_code(&[ok("a", "x"), fail("b", "y")]), 1);
        assert_eq!(exit_code(&[fail("b", "y"), warn("c", "z")]), 1);
    }

    #[test]
    fn counts_and_human_bytes() {
        let items = vec![
            ok("a", ""),
            ok("b", ""),
            warn("c", ""),
            fail("d", ""),
            skip("e", ""),
        ];
        assert_eq!(counts(&items), (2, 1, 1, 1));
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(human_bytes(GIB), "1.0 GB");
        assert_eq!(human_bytes(20 * GIB), "20.0 GB");
        assert_eq!(human_bytes(2 * 1024 * GIB), "2.0 TB");
    }

    // ── disk thresholds ──

    #[test]
    fn disk_free_thresholds_warn_below_15gb_fail_below_8gb() {
        let total = 100 * GIB;
        // Plenty of space → Ok.
        let it = disk_free_item("disk /", "/", 20 * GIB, total);
        assert_eq!(it.status, CheckStatus::Ok);
        assert!(it.detail.contains("20.0 GB free of 100.0 GB"));
        assert!(it.detail.contains("20% free"));
        assert!(it.hint.is_none());
        // Exactly 15 GiB → still Ok (warning is strictly below 15 GB).
        assert_eq!(
            disk_free_item("disk /", "/", 15 * GIB, total).status,
            CheckStatus::Ok
        );
        // 15 GiB - 1 → Warn.
        let it = disk_free_item("disk /", "/", 15 * GIB - 1, total);
        assert_eq!(it.status, CheckStatus::Warn);
        assert!(it.detail.contains("below 15 GB"));
        assert!(it.hint.as_deref().unwrap().contains("--clean"));
        // 10 GiB → Warn.
        assert_eq!(
            disk_free_item("disk /", "/", 10 * GIB, total).status,
            CheckStatus::Warn
        );
        // Exactly 8 GiB → Warn (fail is strictly below 8 GB).
        assert_eq!(
            disk_free_item("disk /", "/", 8 * GIB, total).status,
            CheckStatus::Warn
        );
        // 8 GiB - 1 → Fail.
        let it = disk_free_item("disk /", "/", 8 * GIB - 1, total);
        assert_eq!(it.status, CheckStatus::Fail);
        assert!(it.detail.contains("below 8 GB"));
        assert!(it.hint.as_deref().unwrap().contains("--clean"));
        // 2 GiB → Fail.
        assert_eq!(
            disk_free_item("disk /", "/", 2 * GIB, total).status,
            CheckStatus::Fail
        );
        // Zero total (weird df) does not divide by zero.
        let it = disk_free_item("disk /", "/", 20 * GIB, 0);
        assert_eq!(it.status, CheckStatus::Ok);
        assert!(it.detail.contains("0% free"));
    }

    // ── wake model / threshold / gate ──

    fn good_model() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "phrase": "Hei Xyrion",
            "trained_at": "2026-12-21 05:44:21",
            "threshold": 0.80,
            "window_frames": 16,
            "feature_dim": 96,
            "weights": [0.1, -0.2, 0.3],
            "bias": -0.5,
            "noise_gate": true,
            "fan_raw_max": 0.253,
            "fan_raw_max_aug": 0.501,
            "metrics": {"threshold": 0.80}
        })
    }

    fn by_name<'a>(items: &'a [CheckItem], name: &str) -> &'a CheckItem {
        items.iter().find(|i| i.name == name).unwrap_or_else(|| {
            panic!(
                "missing check {name} in {:?}",
                items.iter().map(|i| &i.name).collect::<Vec<_>>()
            )
        })
    }

    #[test]
    fn wake_good_model_all_ok() {
        let cfg = Config::default();
        let m = good_model();
        let metrics = serde_json::json!({"threshold": 0.80, "recall": 1.0});
        let items = assess_wake_model(&m, Some(&metrics), &cfg);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].name, "wake model");
        assert_eq!(items[1].name, "wake threshold");
        assert_eq!(items[2].name, "wake gate");
        assert_eq!(by_name(&items, "wake model").status, CheckStatus::Ok);
        assert!(by_name(&items, "wake model")
            .detail
            .contains("v1 \"Hei Xyrion\": threshold 0.80"));
        let th = by_name(&items, "wake threshold");
        assert_eq!(th.status, CheckStatus::Ok);
        assert!(th.detail.contains("within recommended 0.50–0.95"));
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Ok);
        assert!(gate.detail.contains("noise_gate=ON"));
        assert!(gate.detail.contains("fan_raw_max=0.253"));
        assert!(gate.detail.contains("fan_raw_max_aug=0.501"));
        assert!(gate.detail.contains("margin=0.299"));
        assert!(gate.detail.contains("policy=legacy (no high-conf bypass)"));
        assert!(gate.hint.is_none());
    }

    #[test]
    fn wake_threshold_range_warnings() {
        let cfg = Config::default();
        let mut m = good_model();
        m["threshold"] = serde_json::json!(0.40);
        m["metrics"]["threshold"] = serde_json::json!(0.40);
        let items = assess_wake_model(&m, None, &cfg);
        let th = by_name(&items, "wake threshold");
        assert_eq!(th.status, CheckStatus::Warn);
        assert!(th.detail.contains("below recommended 0.50"));
        assert!(th.hint.is_some());
        assert_eq!(by_name(&items, "wake model").status, CheckStatus::Ok);

        let mut m = good_model();
        m["threshold"] = serde_json::json!(0.98);
        m["metrics"]["threshold"] = serde_json::json!(0.98);
        // Keep gate safe so only threshold warns.
        m["fan_raw_max_aug"] = serde_json::json!(0.40);
        let items = assess_wake_model(&m, None, &cfg);
        let th = by_name(&items, "wake threshold");
        assert_eq!(th.status, CheckStatus::Warn);
        assert!(th.detail.contains("above recommended 0.95"));
        assert_eq!(by_name(&items, "wake gate").status, CheckStatus::Ok);

        // Boundaries 0.50 and 0.95 are Ok.
        for t in [0.50_f64, 0.95_f64] {
            let mut m = good_model();
            m["threshold"] = serde_json::json!(t);
            m["metrics"]["threshold"] = serde_json::json!(t);
            m["fan_raw_max_aug"] = serde_json::json!(0.30);
            let items = assess_wake_model(&m, None, &cfg);
            assert_eq!(
                by_name(&items, "wake threshold").status,
                CheckStatus::Ok,
                "threshold {t}"
            );
        }
    }

    #[test]
    fn wake_missing_or_invalid_threshold_fails() {
        let cfg = Config::default();
        let mut m = good_model();
        let _ = m.as_object_mut().unwrap().remove("threshold");
        let items = assess_wake_model(&m, None, &cfg);
        assert_eq!(by_name(&items, "wake model").status, CheckStatus::Fail);
        assert!(by_name(&items, "wake model").detail.contains("threshold"));
        assert_eq!(by_name(&items, "wake threshold").status, CheckStatus::Fail);
        assert_eq!(by_name(&items, "wake gate").status, CheckStatus::Warn);

        let mut m = good_model();
        m["threshold"] = serde_json::json!(1.5);
        let items = assess_wake_model(&m, None, &cfg);
        assert_eq!(by_name(&items, "wake threshold").status, CheckStatus::Fail);
        assert!(by_name(&items, "wake threshold")
            .detail
            .contains("outside (0, 1)"));
    }

    #[test]
    fn wake_incomplete_model_warns_but_threshold_gate_still_evaluated() {
        let cfg = Config::default();
        let mut m = good_model();
        let _ = m.as_object_mut().unwrap().remove("weights");
        let items = assess_wake_model(&m, None, &cfg);
        let model = by_name(&items, "wake model");
        assert_eq!(model.status, CheckStatus::Warn);
        assert!(model.detail.contains("weights/bias missing"));
        assert_eq!(by_name(&items, "wake threshold").status, CheckStatus::Ok);
        assert_eq!(by_name(&items, "wake gate").status, CheckStatus::Ok);
    }

    #[test]
    fn wake_threshold_metrics_mismatch_warns() {
        let cfg = Config::default();
        let m = good_model();
        let metrics = serde_json::json!({"threshold": 0.70});
        let items = assess_wake_model(&m, Some(&metrics), &cfg);
        let th = by_name(&items, "wake threshold");
        assert_eq!(th.status, CheckStatus::Warn);
        assert!(th.detail.contains("metrics.json says 0.70"));
        assert!(th.hint.as_deref().unwrap().contains("re-export"));
        // Matching metrics stays Ok.
        let metrics = serde_json::json!({"threshold": 0.8004});
        let items = assess_wake_model(&m, Some(&metrics), &cfg);
        assert_eq!(by_name(&items, "wake threshold").status, CheckStatus::Ok);
    }

    #[test]
    fn wake_gate_noise_off_safe_and_valid_policy_is_ok() {
        let cfg = Config::default();
        let mut m = good_model();
        m["noise_gate"] = serde_json::json!(false);
        m["fan_raw_max_aug"] = serde_json::json!(0.28);
        m["media_raw_max"] = serde_json::json!(0.30);
        m["hard_neg_raw_max"] = serde_json::json!(0.25);
        m["gate_policy"] = serde_json::json!({
            "mode": "high_conf_bypass",
            "bypass_margin": 0.10,
            "min_window_rms": 0.012
        });
        let items = assess_wake_model(&m, None, &cfg);
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Ok, "detail: {}", gate.detail);
        assert!(gate.detail.contains("noise_gate=OFF"));
        assert!(gate.detail.contains("media_raw_max=0.300"));
        assert!(gate.detail.contains("hard_neg_raw_max=0.250"));
        assert!(gate
            .detail
            .contains("policy=high_conf_bypass (bypass_margin=0.10, min_window_rms=0.012)"));
        assert!(gate.hint.is_none());
    }

    #[test]
    fn wake_gate_noise_off_unsafe_scores_warn() {
        let cfg = Config::default();
        // fan_raw_max_aug 0.501 > 0.30 absolute and > threshold-0.20? threshold-0.20=0.60;
        // 0.501 > 0.30 → unsafe.
        let mut m = good_model();
        m["noise_gate"] = serde_json::json!(false);
        m["gate_policy"] = serde_json::json!({
            "mode": "high_conf_bypass", "bypass_margin": 0.10, "min_window_rms": 0.012
        });
        let items = assess_wake_model(&m, None, &cfg);
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Warn);
        assert!(gate.detail.contains("noise_gate=OFF"));
        assert!(
            gate.hint.as_deref().unwrap().contains("unsafe"),
            "hint: {:?}",
            gate.hint
        );

        // Fan safe, but media_raw_max too close to threshold → unsafe.
        let mut m = good_model();
        m["noise_gate"] = serde_json::json!(false);
        m["fan_raw_max_aug"] = serde_json::json!(0.25);
        m["media_raw_max"] = serde_json::json!(0.70); // > 0.60
        m["gate_policy"] = serde_json::json!({
            "mode": "high_conf_bypass", "bypass_margin": 0.10, "min_window_rms": 0.012
        });
        let items = assess_wake_model(&m, None, &cfg);
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Warn);
        assert!(gate.hint.as_deref().unwrap().contains("unsafe"));

        // Fan missing while noise_gate=false → cannot verify.
        let mut m = good_model();
        m["noise_gate"] = serde_json::json!(false);
        let _ = m.as_object_mut().unwrap().remove("fan_raw_max_aug");
        let items = assess_wake_model(&m, None, &cfg);
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Warn);
        assert!(gate.hint.as_deref().unwrap().contains("missing"));
    }

    #[test]
    fn wake_gate_noise_off_without_policy_warns() {
        let cfg = Config::default();
        let mut m = good_model();
        m["noise_gate"] = serde_json::json!(false);
        m["fan_raw_max_aug"] = serde_json::json!(0.25);
        // fan safe (<= 0.30 and <= 0.60), but gate_policy absent.
        let items = assess_wake_model(&m, None, &cfg);
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Warn);
        assert!(gate
            .hint
            .as_deref()
            .unwrap()
            .contains("without gate_policy"));
        assert!(gate.detail.contains("noise_gate=OFF"));
    }

    #[test]
    fn wake_gate_noise_on_close_scores_warn() {
        let cfg = Config::default();
        let mut m = good_model();
        m["fan_raw_max_aug"] = serde_json::json!(0.78); // threshold 0.80 → within 0.05
        let items = assess_wake_model(&m, None, &cfg);
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Warn);
        assert!(gate.hint.as_deref().unwrap().contains("within 0.05"));
        assert!(gate.detail.contains("noise_gate=ON"));
    }

    #[test]
    fn wake_gate_legacy_model_without_fields_warns() {
        let cfg = Config::default();
        let mut m = good_model();
        let obj = m.as_object_mut().unwrap();
        let _ = obj.remove("noise_gate");
        let _ = obj.remove("fan_raw_max");
        let _ = obj.remove("fan_raw_max_aug");
        let items = assess_wake_model(&m, None, &cfg);
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Warn);
        assert!(gate.detail.contains("absent (legacy → ON)"));
        assert!(gate.hint.as_deref().unwrap().contains("legacy model"));
        assert_eq!(by_name(&items, "wake model").status, CheckStatus::Ok);
    }

    #[test]
    fn wake_gate_malformed_policy_warns() {
        let cfg = Config::default();
        let mut m = good_model();
        m["gate_policy"] = serde_json::json!({"mode": "high_conf_bypass"});
        let items = assess_wake_model(&m, None, &cfg);
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Warn);
        assert!(gate
            .hint
            .as_deref()
            .unwrap()
            .contains("gate_policy malformed"));

        let mut m = good_model();
        m["gate_policy"] = serde_json::json!({
            "mode": "something_else", "bypass_margin": 0.10, "min_window_rms": 0.012
        });
        let items = assess_wake_model(&m, None, &cfg);
        let gate = by_name(&items, "wake gate");
        assert_eq!(gate.status, CheckStatus::Warn);
        assert!(gate.hint.as_deref().unwrap().contains("malformed"));
    }

    // ── clean_safe ──

    /// Backdate an entry's mtime (`touch -d "40 days ago"`). Test-only helper;
    /// coreutils `touch` is present wherever the app's runtime is tested.
    fn make_old(path: &Path) {
        let st = Command::new("touch")
            .args(["-d", "40 days ago"])
            .arg(path)
            .status()
            .expect("spawn touch");
        assert!(st.success(), "touch failed for {}", path.display());
    }

    #[test]
    fn clean_safe_dry_run_then_real_only_safe_old_caches() {
        let t = TestDir::new("clean");
        let paths = make_paths(&t.path);
        let cache = t.path.join("cache/xyrion");
        let tmp = t.path.join("tmp");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&tmp).unwrap();

        // Protected user data (backdated 40 days so age is never the reason it
        // survives — the cleaner simply never scans these locations).
        let protected = [
            paths.data_dir.join("xyrion.db"),
            paths.data_dir.join("xyrion.db-wal"),
            paths.config_dir.join("config.toml"),
            paths.data_dir.join("skills/skill.md"),
            paths.data_dir.join("models/wake-custom/model.json"),
            paths.data_dir.join("wake-training/s/pos_01.wav"),
            paths.data_dir.join("backups/pre-restore-x/xyrion.db"),
            t.path.join("Pictures/holiday.jpg"),
        ];
        for p in &protected {
            write(p, b"protected");
            make_old(p);
        }

        // Old cache entries: old file, old dir with nested file, old symlink (skipped).
        write(&cache.join("computer_use/old.bin"), b"old-cache");
        write(&cache.join("old-single.bin"), b"old");
        make_old(&cache.join("computer_use/old.bin"));
        make_old(&cache.join("computer_use"));
        make_old(&cache.join("old-single.bin"));
        let outside = t.path.join("outside.txt");
        write(&outside, b"outside");
        make_old(&outside);
        std::os::unix::fs::symlink(&outside, cache.join("link-out")).unwrap();
        make_old(&cache.join("link-out"));
        // Fresh cache entry must survive.
        write(&cache.join("fresh.bin"), b"fresh");

        // Screenshots: old image, fresh image, old non-image, old subdir image.
        let shots = paths.data_dir.join("screenshots");
        write(&shots.join("old.png"), b"old-shot");
        write(&shots.join("old.jpg"), b"old-shot2");
        write(&shots.join("old.txt"), b"not an image");
        write(&shots.join("sub/old.png"), b"nested not scanned");
        write(&shots.join("fresh.png"), b"fresh shot");
        make_old(&shots.join("old.png"));
        make_old(&shots.join("old.jpg"));
        make_old(&shots.join("old.txt"));
        make_old(&shots.join("sub/old.png"));
        make_old(&shots.join("sub"));

        // Tmp: old safe-prefix entries, old evidence/other names, old symlink.
        write(&tmp.join("xyrion-media-old/part.bin"), b"media-temp");
        write(&tmp.join("xyrion-selftest-tmp/x"), b"selftest");
        write(&tmp.join("xyrion-tmp-abc"), b"tmpfile");
        write(
            &tmp.join("xyrion-v010-shots/quickwins/evidence.txt"),
            b"evidence",
        );
        write(&tmp.join("xyrion-v010-qw-other/x"), b"other agent temp");
        write(&tmp.join("xyrion-app-e2e.log"), b"log");
        write(&tmp.join("xyrion-backup-old/x"), b"backup-like");
        write(&tmp.join("other-dir/x"), b"other");
        for p in [
            tmp.join("xyrion-media-old/part.bin"),
            tmp.join("xyrion-media-old"),
            tmp.join("xyrion-selftest-tmp/x"),
            tmp.join("xyrion-selftest-tmp"),
            tmp.join("xyrion-tmp-abc"),
            tmp.join("xyrion-v010-shots/quickwins/evidence.txt"),
            tmp.join("xyrion-v010-shots/quickwins"),
            tmp.join("xyrion-v010-shots"),
            tmp.join("xyrion-v010-qw-other/x"),
            tmp.join("xyrion-v010-qw-other"),
            tmp.join("xyrion-app-e2e.log"),
            tmp.join("xyrion-backup-old/x"),
            tmp.join("xyrion-backup-old"),
            tmp.join("other-dir/x"),
            tmp.join("other-dir"),
        ] {
            make_old(&p);
        }
        let target = t.path.join("tmp-target");
        write(&target.join("keep.txt"), b"keep");
        make_old(&target.join("keep.txt"));
        std::os::unix::fs::symlink(&target, tmp.join("xyrion-media-link")).unwrap();
        make_old(&tmp.join("xyrion-media-link"));
        // Fresh safe-prefix tmp entry must survive (age < 7 days).
        write(&tmp.join("xyrion-media-fresh"), b"fresh temp");

        let now = SystemTime::now();

        // Dry-run: lists only the old safe cache/screenshot/tmp entries; deletes nothing.
        let candidates = clean_safe_at(&paths, &cache, &tmp, now, true);
        let has = |suffix: &str| candidates.iter().any(|p| p.ends_with(suffix));
        assert!(has("computer_use"), "{candidates:?}");
        assert!(has("old-single.bin"), "{candidates:?}");
        assert!(has("old.png"), "{candidates:?}");
        assert!(has("old.jpg"), "{candidates:?}");
        assert!(has("xyrion-media-old"), "{candidates:?}");
        assert!(has("xyrion-selftest-tmp"), "{candidates:?}");
        assert!(has("xyrion-tmp-abc"), "{candidates:?}");
        // Never listed: fresh things, non-images, nested screenshots, protected data.
        for suffix in [
            "fresh.bin",
            "fresh.png",
            "old.txt",
            "sub",
            "xyrion-media-fresh",
            "xyrion-media-link",
            "xyrion-v010-shots",
            "xyrion-v010-qw-other",
            "xyrion-app-e2e.log",
            "xyrion-backup-old",
            "other-dir",
            "Pictures/holiday.jpg",
            "xyrion.db",
        ] {
            assert!(
                !candidates.iter().any(|p| p.ends_with(suffix)),
                "unexpected {suffix} in {candidates:?}"
            );
        }
        // Dry-run deleted nothing.
        assert!(cache.join("computer_use/old.bin").is_file());
        assert!(cache.join("old-single.bin").is_file());
        assert!(shots.join("old.png").is_file());
        assert!(tmp.join("xyrion-media-old/part.bin").is_file());

        // Real run: deletes exactly the same list.
        let deleted = clean_safe_at(&paths, &cache, &tmp, now, false);
        assert_eq!(deleted, candidates, "dry-run and real list must match");
        assert!(!cache.join("computer_use").exists());
        assert!(!cache.join("old-single.bin").exists());
        assert!(cache.join("fresh.bin").is_file());
        assert!(!shots.join("old.png").exists());
        assert!(!shots.join("old.jpg").exists());
        assert!(shots.join("fresh.png").is_file());
        assert!(shots.join("old.txt").is_file());
        assert!(shots.join("sub/old.png").is_file());
        assert!(!tmp.join("xyrion-media-old").exists());
        assert!(!tmp.join("xyrion-selftest-tmp").exists());
        assert!(!tmp.join("xyrion-tmp-abc").exists());
        assert!(tmp.join("xyrion-media-fresh").is_file());
        assert!(tmp.join("xyrion-media-link").symlink_metadata().is_ok());
        assert!(target.join("keep.txt").is_file());
        // Cache symlink skipped, target intact.
        assert!(cache.join("link-out").symlink_metadata().is_ok());
        assert!(outside.is_file());
        // Evidence, logs, backup-like, unknown tmp entries untouched even when old.
        assert!(tmp
            .join("xyrion-v010-shots/quickwins/evidence.txt")
            .is_file());
        assert!(tmp.join("xyrion-v010-qw-other/x").is_file());
        assert!(tmp.join("xyrion-app-e2e.log").is_file());
        assert!(tmp.join("xyrion-backup-old/x").is_file());
        assert!(tmp.join("other-dir/x").is_file());
        // Protected tree untouched even when old.
        for p in &protected {
            assert!(p.is_file(), "protected file removed: {}", p.display());
        }
        // Re-running removes nothing.
        assert!(clean_safe_at(&paths, &cache, &tmp, now, false).is_empty());
    }

    #[test]
    fn clean_safe_age_thresholds_cache7_shots30_tmp7() {
        let t = TestDir::new("clean-ages");
        let paths = make_paths(&t.path);
        let cache = t.path.join("cache/xyrion");
        let tmp = t.path.join("tmp");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&tmp).unwrap();
        write(&cache.join("c.bin"), b"c");
        write(&paths.data_dir.join("screenshots/s.png"), b"s");
        write(&tmp.join("xyrion-media-t"), b"t");

        let now = SystemTime::now();
        // +6 days: nothing crosses a threshold yet (cache 6<7, tmp 6<7, shots 6<30).
        assert!(clean_safe_at(&paths, &cache, &tmp, now + days(6), true).is_empty());
        // +8 days: cache (>7) and tmp (>7) are due; screenshots (8<30) are not.
        let due = clean_safe_at(&paths, &cache, &tmp, now + days(8), true);
        assert!(due.iter().any(|p| p.ends_with("c.bin")), "{due:?}");
        assert!(due.iter().any(|p| p.ends_with("xyrion-media-t")), "{due:?}");
        assert!(!due.iter().any(|p| p.contains("screenshots")), "{due:?}");
        // Delete cache+tmp, keep screenshot.
        let deleted = clean_safe_at(&paths, &cache, &tmp, now + days(8), false);
        assert!(deleted.iter().any(|p| p.ends_with("c.bin")));
        assert!(!cache.join("c.bin").exists());
        assert!(!tmp.join("xyrion-media-t").exists());
        let shot = paths.data_dir.join("screenshots/s.png");
        assert!(shot.is_file());
        // +29 days: screenshot still fresh enough (cache/tmp already gone).
        let due = clean_safe_at(&paths, &cache, &tmp, now + days(29), true);
        assert!(due.is_empty(), "{due:?}");
        // +31 days: screenshot older than 30 days → due and deleted.
        let due = clean_safe_at(&paths, &cache, &tmp, now + days(31), true);
        assert!(due.iter().any(|p| p.ends_with("s.png")), "{due:?}");
        let deleted = clean_safe_at(&paths, &cache, &tmp, now + days(31), false);
        assert!(deleted.iter().any(|p| p.ends_with("s.png")));
        assert!(!shot.exists());
    }

    #[test]
    fn clean_safe_refuses_symlinked_scan_roots() {
        let t = TestDir::new("clean-symlink");
        let paths = make_paths(&t.path);
        // A "screenshots" symlink pointing at a Pictures-like directory must not
        // be followed (would delete user photos).
        let pictures = t.path.join("Pictures");
        write(&pictures.join("old.png"), b"photo");
        fs::create_dir_all(paths.data_dir.clone()).unwrap();
        std::os::unix::fs::symlink(&pictures, paths.data_dir.join("screenshots")).unwrap();
        // Same for a symlinked cache root.
        let cache_target = t.path.join("cache-target");
        write(&cache_target.join("old.bin"), b"cache");
        let cache_link = t.path.join("cache-link");
        std::os::unix::fs::symlink(&cache_target, &cache_link).unwrap();
        let tmp = t.path.join("tmp");
        fs::create_dir_all(&tmp).unwrap();

        let future = SystemTime::now() + days(40);
        let deleted = clean_safe_at(&paths, &cache_link, &tmp, future, false);
        assert!(
            deleted.is_empty(),
            "symlinked roots must be refused: {deleted:?}"
        );
        assert!(pictures.join("old.png").is_file());
        assert!(cache_target.join("old.bin").is_file());
    }

    #[test]
    fn clean_safe_empty_tree_is_a_noop() {
        // Uses a temp data dir; only the given cache/tmp roots are scanned, so
        // real user data (and ~/Pictures) is never referenced by the cleaner.
        let t = TestDir::new("clean-empty");
        let paths = make_paths(&t.path);
        let cache = t.path.join("cache/xyrion");
        let tmp = t.path.join("tmp");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&tmp).unwrap();
        let future = SystemTime::now() + days(100);
        // Missing data dir (no screenshots) is fine.
        assert!(clean_safe_at(&paths, &cache, &tmp, future, false).is_empty());
        assert!(clean_safe_at(&paths, &t.path.join("no-cache"), &tmp, future, false).is_empty());
    }

    // ── run / disk_report smoke ──

    #[test]
    fn run_produces_core_items_and_formats_on_temp_paths() {
        // Temp paths: no config, no socket, no data — deterministic + read-only.
        // System probes (audio/qs/df/git/battery) run but only structure is asserted.
        let t = TestDir::new("run");
        let paths = make_paths(&t.path);
        let cfg = Config::default();
        let items = run(&paths, &cfg);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        for expected in [
            "config",
            "reasoning_effort",
            "llm api key",
            "live api key",
            "live connection",
            "live tool declarations",
            "wayland clipboard tools",
            "app socket",
            "audio output",
            "audio input",
            "tts piper",
            "whisper models",
            "wake venv",
            "wake helper",
            "wake model",
            "wake threshold",
            "wake gate",
            "overlay qs",
            "overlay qml",
            "overlay socket",
            "overlay mode",
            "overlay state",
            "niri",
            "ydotool",
            "absptr",
            "playerctl",
            "disk /",
            "disk /mnt/xiryuudrive",
            "size cache",
            "size target",
            "battery",
            "version",
        ] {
            assert!(
                names.contains(&expected),
                "missing check {expected}; got {names:?}"
            );
        }
        // Deterministic structure for the temp paths.
        let cfg_item = by_name(&items, "config");
        assert_eq!(cfg_item.status, CheckStatus::Warn);
        assert!(cfg_item.detail.contains("not found"));
        let sock = by_name(&items, "app socket");
        assert_eq!(sock.status, CheckStatus::Skip);
        assert!(sock.detail.contains("not running"));
        // Default config: reasoning_effort empty → Warn; API key absent unless an
        // env fallback (DEEPSEEK_API_KEY / XYRION_API_KEY / OPENAI_API_KEY) is set.
        assert_eq!(
            by_name(&items, "reasoning_effort").status,
            CheckStatus::Warn
        );
        assert!(by_name(&items, "reasoning_effort")
            .detail
            .contains("auto/unset"));
        let key = by_name(&items, "llm api key");
        assert!(
            matches!(key.status, CheckStatus::Warn | CheckStatus::Ok),
            "unexpected api key status: {:?}",
            key.status
        );
        if key.status == CheckStatus::Warn {
            assert!(key.detail.contains("no API key"), "detail: {}", key.detail);
        } else {
            assert!(key.detail.contains("key present"), "detail: {}", key.detail);
        }
        // Temp data dir → no wake model.
        assert_eq!(by_name(&items, "wake model").status, CheckStatus::Warn);
        assert_eq!(by_name(&items, "wake threshold").status, CheckStatus::Skip);
        // version carries package version.
        let ver = by_name(&items, "version");
        assert_eq!(ver.status, CheckStatus::Ok);
        assert!(ver
            .detail
            .starts_with(&format!("xyrion {}", env!("CARGO_PKG_VERSION"))));

        // Formatting + JSON + exit code all coherent.
        let text = format_text(&items);
        assert!(text.contains("Summary: "));
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&to_json(&items)).unwrap();
        assert_eq!(parsed.len(), items.len());
        let (n_ok, n_warn, n_fail, n_skip) = counts(&items);
        assert_eq!(n_ok + n_warn + n_fail + n_skip, items.len());
        assert!(text.contains(&format!(
            "{n_ok} ok, {n_warn} warn, {n_fail} fail, {n_skip} skip"
        )));
        assert_eq!(exit_code(&items), if n_fail > 0 { 1 } else { 0 });
        // run() wrote nothing into the temp data/config dirs.
        assert!(!paths.config_dir.exists());
        assert!(!paths.data_dir.exists());
    }

    #[test]
    fn run_reports_missing_config_file_parse_error() {
        let t = TestDir::new("badconfig");
        let paths = make_paths(&t.path);
        write(&paths.config_file(), b"[ui\nwindow_mode = ");
        let cfg = Config::default();
        let items = run(&paths, &cfg);
        let it = by_name(&items, "config");
        assert_eq!(it.status, CheckStatus::Fail);
        assert!(
            it.detail.contains("parse config") || it.detail.contains("config.toml"),
            "detail: {}",
            it.detail
        );
        assert!(it.hint.as_deref().unwrap().contains("restore"));
        assert_eq!(exit_code(&items), 1);
    }

    #[test]
    fn run_with_config_and_app_socket_reports_ok() {
        let t = TestDir::new("goodcfg");
        let paths = make_paths(&t.path);
        let mut cfg = Config::default();
        cfg.llm.profiles[0].api_key = "sk-fake-test-key-not-real".into();
        cfg.llm.profiles[0].reasoning_effort = "none".into();
        cfg.save(&paths).unwrap();
        // Live listener at the IPC socket → "app running".
        fs::create_dir_all(paths.socket_path.parent().unwrap()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&paths.socket_path).unwrap();
        let items = run(&paths, &cfg);
        let c = by_name(&items, "config");
        assert_eq!(c.status, CheckStatus::Ok, "detail: {}", c.detail);
        assert!(c.detail.contains("active \"deepseek\""));
        let sock = by_name(&items, "app socket");
        assert_eq!(sock.status, CheckStatus::Ok, "detail: {}", sock.detail);
        assert!(sock.detail.contains("app running"));
        let re = by_name(&items, "reasoning_effort");
        assert_eq!(re.status, CheckStatus::Ok);
        assert!(re.detail.contains("reasoning_effort=none (thinking off)"));
        let key = by_name(&items, "llm api key");
        assert_eq!(key.status, CheckStatus::Ok);
        assert!(
            !key.detail.contains("sk-fake"),
            "doctor must not print the key"
        );
        drop(listener);
    }

    #[test]
    fn disk_report_covers_space_and_all_sizes() {
        let t = TestDir::new("disk");
        let paths = make_paths(&t.path);
        write(&paths.data_dir.join("screenshots/a.png"), b"x");
        write(&paths.data_dir.join("backups/x/y"), b"x");
        write(&paths.data_dir.join("wake-training/s/p.wav"), b"x");
        write(&paths.data_dir.join("media-cache/m.bin"), b"x");
        let items = disk_report(&paths);
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        for expected in [
            "disk /",
            "disk /mnt/xiryuudrive",
            "size cache",
            "size screenshots",
            "size backups",
            "size wake-training",
            "size media-cache",
            "size target",
            "size /tmp/xyrion-*",
        ] {
            assert!(
                names.contains(&expected),
                "missing {expected}; got {names:?}"
            );
        }
        // Items created in the temp data dir are reported with real sizes.
        let shots = by_name(&items, "size screenshots");
        assert_eq!(shots.status, CheckStatus::Ok);
        assert!(shots.detail.contains("1.0 MB") || shots.detail.contains("B"));
        assert!(shots
            .detail
            .contains(&paths.data_dir.join("screenshots").display().to_string()));
        // Absent dirs → Skip, not errors.
        let backups = by_name(&items, "size backups");
        assert_eq!(backups.status, CheckStatus::Ok); // has 1 byte file
        let reader = by_name(&items, "size wake-training");
        assert_eq!(reader.status, CheckStatus::Ok);
        // disk / is Ok/Warn/Fail depending on the host, never Skip.
        let root = by_name(&items, "disk /");
        assert_ne!(root.status, CheckStatus::Skip);
        assert!(root.detail.starts_with("/: "));
        assert!(root.detail.contains("GB free of"));
        // Formatting works on disk_report too.
        assert!(format_text(&items).contains("Summary: "));
    }

    // ── Live brain (key / declarations / connection skip) ──

    #[test]
    fn live_key_presence_check() {
        // No key anywhere: Warn, and the detail never carries key material.
        let it = live_key_item(None, "auto", true);
        assert_eq!(it.status, CheckStatus::Warn);
        assert!(it.detail.contains("missing"), "detail: {}", it.detail);
        assert!(it.detail.contains("brain=auto"));
        assert!(it.hint.as_deref().unwrap().contains("GEMINI_API_KEY"));

        // Key present: Ok and names only where it came from.
        let it = live_key_item(Some("[llm.live] api_key"), "live", false);
        assert_eq!(it.status, CheckStatus::Ok);
        assert!(it.detail.contains("present"));
        assert!(it.detail.contains("source: [llm.live] api_key"));
        assert!(it.detail.contains("live disabled"));

        // A configured key must not leak into the output, not even its length.
        let mut cfg = Config::default();
        cfg.llm.live.api_key = "AIzaSy_SECRET_LIVE_KEY_9f31".into();
        let it = check_live_key(&cfg);
        assert_eq!(it.status, CheckStatus::Ok);
        assert!(!it.detail.contains("AIzaSy"));
        assert!(!it.detail.contains("9f31"));
        assert!(!it
            .detail
            .contains(&format!("{}", "AIzaSy_SECRET_LIVE_KEY_9f31".len())));

        // `resolved_api_key` falls through to voice.stt_gemini_api_key.
        let mut cfg = Config::default();
        cfg.voice.stt_gemini_api_key = "VOICE_FALLBACK_KEY".into();
        let it = check_live_key(&cfg);
        assert_eq!(it.status, CheckStatus::Ok);
        assert!(it.detail.contains("voice.stt_gemini_api_key"));
        assert!(!it.detail.contains("VOICE_FALLBACK_KEY"));
    }

    #[test]
    fn live_tool_declarations_are_clean() {
        // The builtins must pass the same validator doctor runs.
        let cfg = Config::default();
        let defs = crate::backend::tools::builtin_tool_defs();
        let decls = crate::live::tools::declarations(&defs, &cfg.llm.live);
        assert!(!decls.is_empty(), "no Live declarations produced");
        assert!(
            validate_live_declarations(&decls).is_ok(),
            "builtin declarations are not Live-clean: {:?}",
            validate_live_declarations(&decls)
        );

        let it = check_live_tools(&cfg);
        assert_eq!(it.status, CheckStatus::Ok, "detail: {}", it.detail);
        assert!(it.detail.contains("declarations"));
        assert!(it.detail.contains("bytes"));
        assert!(it.detail.contains("fingerprint"));
        // The exposed count must say which mode produced it.
        assert!(it.detail.contains("tools=all"), "detail: {}", it.detail);

        // tools="core" exposes a strict subset and reports the mode.
        let mut core = Config::default();
        core.llm.live.tools = "core".into();
        let core_decls = crate::live::tools::declarations(&defs, &core.llm.live);
        assert!(!core_decls.is_empty());
        assert!(core_decls.len() < decls.len());
        let it = check_live_tools(&core);
        assert_eq!(it.status, CheckStatus::Ok, "detail: {}", it.detail);
        assert!(it.detail.contains("tools=core"), "detail: {}", it.detail);

        // Nested unsupported constructs are caught and name the tool.
        let mut bad = decls.clone();
        bad[0]["parameters"] = serde_json::json!({
            "type": "object",
            "properties": {"x": {"type": "array"}},
        });
        let tool = bad[0]["name"].as_str().unwrap().to_string();
        match validate_live_declarations(&bad) {
            Err((name, issue)) => {
                assert_eq!(name, tool);
                assert_eq!(issue, DeclIssue::ArrayWithoutItems);
            }
            Ok(()) => panic!("array without items must be rejected"),
        }
        bad[0]["parameters"] = serde_json::json!({
            "type": "object",
            "properties": {"x": {"type": "string", "additionalProperties": true}},
        });
        assert!(matches!(
            validate_live_declarations(&bad),
            Err((_, DeclIssue::RejectedKey(key))) if key == "additionalProperties"
        ));
        // Non-schema root key (the `tampilkan.target` regression shape).
        bad[0]["parameters"] = serde_json::json!({
            "type": "object",
            "properties": {},
            "target": "window",
        });
        assert!(matches!(
            validate_live_declarations(&bad),
            Err((_, DeclIssue::IllegalRootKey(key))) if key == "target"
        ));
        // $ref anywhere is rejected.
        bad[0]["parameters"] = serde_json::json!({
            "type": "object",
            "properties": {"x": {"$ref": "#/$defs/X"}},
        });
        assert!(matches!(
            validate_live_declarations(&bad),
            Err((_, DeclIssue::RejectedKey(key))) if key == "$ref"
        ));
    }

    #[test]
    fn live_connect_skips_without_key_or_when_disabled() {
        // No key → Skip (no thread, no network).
        let cfg = Config::default();
        let it = check_live_connect(&cfg);
        assert_eq!(it.status, CheckStatus::Skip);
        assert!(it.detail.contains("no Live API key"));

        // Key but disabled → Skip.
        let mut cfg = Config::default();
        cfg.llm.live.api_key = "AIza_TEST_ONLY".into();
        cfg.llm.live.enabled = false;
        let it = check_live_connect(&cfg);
        assert_eq!(it.status, CheckStatus::Skip);
        assert!(it.detail.contains("live disabled"));
    }

    #[test]
    fn clipboard_check_reports_missing_tools() {
        // An empty search directory: neither wl-copy nor wl-paste resolves, so
        // the check warns regardless of the host's real PATH / Wayland state.
        let t = TestDir::new("clipboard");
        let empty = t.path.to_string_lossy().to_string();
        let it = clipboard_check_at(Some(std::ffi::OsStr::new(&empty)));
        assert_eq!(it.status, CheckStatus::Warn, "detail: {}", it.detail);
        assert!(it.detail.contains("wl-copy"), "detail: {}", it.detail);
        assert!(it.detail.contains("wl-paste"), "detail: {}", it.detail);
        assert!(
            it.hint.as_deref().unwrap().contains("wl-clipboard"),
            "hint: {:?}",
            it.hint
        );

        // Unset PATH → no tools either.
        assert!(!binaries_on_path(CLIPBOARD_TOOLS, None));
        // Pure evaluation: tools present + Wayland session → Ok.
        assert_eq!(clipboard_check_item(true, true).status, CheckStatus::Ok);
        // Tools present but no Wayland session → Warn with the niri hint.
        let it = clipboard_check_item(true, false);
        assert_eq!(it.status, CheckStatus::Warn);
        assert!(it.detail.contains("WAYLAND_DISPLAY"));
    }
}
