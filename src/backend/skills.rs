//! Skill framework: manifests, loading, multi-language runner (python / bash /
//! rhai sandbox), syntax validation, builtin materialization and helpers used
//! by the skill meta-tools.

use crate::backend::proc::{self, EnvMode};
use crate::backend::{truncate_chars, truncate_exact};
use crate::config::AppPaths;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const LANGS: [&str; 3] = ["python", "bash", "rhai"];

pub fn default_entry(lang: &str) -> Option<&'static str> {
    match lang {
        "python" => Some("run.py"),
        "bash" => Some("run.sh"),
        "rhai" => Some("run.rhai"),
        _ => None,
    }
}

fn default_params() -> Value {
    json!({ "type": "object", "properties": {} })
}
fn default_timeout_s() -> u64 {
    15
}
fn default_version() -> u32 {
    1
}
fn default_source() -> String {
    "learned".into()
}
fn default_enabled() -> bool {
    true
}

/// `manifest.json` of a skill. Unknown fields are ignored; optional fields have
/// defaults so hand-written manifests stay valid.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillManifest {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub lang: String,
    #[serde(default)]
    pub entry: String,
    #[serde(default = "default_params")]
    pub params: Value,
    #[serde(default = "default_timeout_s")]
    pub timeout_s: u64,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub changelog: Vec<String>,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl SkillManifest {
    pub fn timeout(&self) -> u64 {
        self.timeout_s.clamp(1, 120)
    }

    pub fn normalize(&mut self) {
        self.lang = self.lang.trim().to_ascii_lowercase();
        if self.entry.trim().is_empty() {
            self.entry = default_entry(&self.lang).unwrap_or("run.py").to_string();
        }
        if !self.params.is_object() {
            self.params = default_params();
        }
        if let Some(obj) = self.params.as_object_mut() {
            obj.entry("type").or_insert_with(|| json!("object"));
            let has_props = obj
                .get("properties")
                .map(|p| p.is_object())
                .unwrap_or(false);
            if !has_props {
                obj.insert("properties".into(), json!({}));
            }
        }
        if self.timeout_s == 0 {
            self.timeout_s = default_timeout_s();
        }
        if self.version == 0 {
            self.version = 1;
        }
        let src = self.source.trim().to_ascii_lowercase();
        self.source = if src == "builtin" {
            "builtin".into()
        } else {
            "learned".into()
        };
        if self.name.trim().is_empty() {
            self.name = self.entry.clone();
        }
    }
}

/// A loaded skill from disk.
#[derive(Clone, Debug)]
pub struct Skill {
    pub slug: String,
    pub manifest: SkillManifest,
    pub code: String,
    pub dir: PathBuf,
    pub entry_path: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct SkillRegistry {
    pub skills: Vec<Skill>,
}

impl SkillRegistry {
    /// Load every valid skill directory under `skills_dir` (sorted by slug).
    pub fn load(skills_dir: &Path) -> Self {
        let mut skills = Vec::new();
        let Ok(entries) = fs::read_dir(skills_dir) else {
            return Self { skills };
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let slug = entry.file_name().to_string_lossy().to_string();
            if slug.starts_with('.') {
                continue;
            }
            match load_skill_dir(&slug, &dir) {
                Ok(s) => skills.push(s),
                Err(e) => eprintln!("xyrion skills: lewati '{}': {e}", dir.display()),
            }
        }
        skills.sort_by(|a, b| a.slug.cmp(&b.slug));
        Self { skills }
    }

    pub fn get(&self, slug: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.slug == slug)
    }

    /// Look up by slug, slugified name, or manifest name (case-insensitive).
    pub fn find(&self, name_or_slug: &str) -> Option<&Skill> {
        let q = name_or_slug.trim();
        if q.is_empty() {
            return None;
        }
        if let Some(s) = self.get(q) {
            return Some(s);
        }
        let sq = slugify(q);
        if let Some(s) = self.get(&sq) {
            return Some(s);
        }
        self.skills
            .iter()
            .find(|s| s.manifest.name.eq_ignore_ascii_case(q))
    }

    pub fn enabled(&self) -> impl Iterator<Item = &Skill> {
        self.skills.iter().filter(|s| s.manifest.enabled)
    }

    pub fn slugs(&self) -> Vec<String> {
        self.skills.iter().map(|s| s.slug.clone()).collect()
    }
}

fn load_skill_dir(slug: &str, dir: &Path) -> Result<Skill, String> {
    let manifest_path = dir.join("manifest.json");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("gagal membaca {}: {e}", manifest_path.display()))?;
    let mut manifest: SkillManifest =
        serde_json::from_str(&raw).map_err(|e| format!("manifest.json tidak valid: {e}"))?;
    manifest.normalize();
    let lang = manifest.lang.clone();
    if default_entry(&lang).is_none() {
        return Err(format!("lang tidak dikenal: '{}'", manifest.lang));
    }
    if manifest.entry.contains("..") || manifest.entry.contains('/') {
        return Err(format!("entry tidak valid: '{}'", manifest.entry));
    }
    let entry_path = dir.join(&manifest.entry);
    let code = fs::read_to_string(&entry_path)
        .map_err(|e| format!("gagal membaca entry {}: {e}", entry_path.display()))?;
    Ok(Skill {
        slug: slug.to_string(),
        manifest,
        code,
        dir: dir.to_path_buf(),
        entry_path,
    })
}

/// Turn a display name into a tool-safe slug: lowercase ascii alnum + `_`,
/// collapsed separators, max 40 chars.
pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut last_sep = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_sep = false;
        } else if !last_sep {
            out.push('_');
            last_sep = true;
        }
    }
    let mut s = out.trim_matches('_').to_string();
    if s.len() > 40 {
        s.truncate(40);
        while s.ends_with('_') {
            s.pop();
        }
        // Do not cut in the middle of a UTF-8 sequence: all chars are ASCII here.
    }
    if s.is_empty() {
        s = "skill".into();
    }
    s
}

/// `lang` normalisation with a few friendly aliases.
pub fn normalize_lang(lang: &str) -> Result<&'static str, String> {
    match lang.trim().to_ascii_lowercase().as_str() {
        "python" | "py" | "python3" => Ok("python"),
        "bash" | "sh" | "shell" => Ok("bash"),
        "rhai" => Ok("rhai"),
        other => Err(format!(
            "lang '{}' tidak didukung. Pilih salah satu: python, bash, rhai.",
            other
        )),
    }
}

/// Normalise a params JSON-Schema object (must describe an object).
pub fn normalize_params(params: Option<&Value>) -> Result<Value, String> {
    match params {
        None | Some(Value::Null) => Ok(default_params()),
        Some(Value::Object(obj)) => {
            let mut p = Value::Object(obj.clone());
            if let Some(o) = p.as_object_mut() {
                o.entry("type").or_insert_with(|| json!("object"));
                if !o.contains_key("properties") {
                    o.insert("properties".into(), json!({}));
                }
            }
            if p.get("type").and_then(|t| t.as_str()) != Some("object") {
                return Err("params harus JSON Schema bertipe object ({\"type\":\"object\",\"properties\":{...}}).".into());
            }
            Ok(p)
        }
        Some(_) => Err(
            "params harus berupa objek JSON Schema ({\"type\":\"object\",\"properties\":{...}})."
                .into(),
        ),
    }
}

/// Guess `requires` metadata from the code (purely informational).
pub fn infer_requires(lang: &str, code: &str) -> Vec<String> {
    let mut reqs: Vec<String> = Vec::new();
    let lower = code.to_ascii_lowercase();
    let network = match lang {
        "python" => {
            lower.contains("urllib")
                || lower.contains("http.client")
                || lower.contains("requests")
                || lower.contains("httpx")
                || lower.contains("http://")
                || lower.contains("https://")
        }
        "bash" => {
            lower.contains("curl ")
                || lower.contains("curl\n")
                || lower.contains("wget ")
                || lower.contains("http://")
                || lower.contains("https://")
        }
        "rhai" => lower.contains("http_get") || lower.contains("http_post_json"),
        _ => false,
    };
    if network {
        reqs.push("network".into());
    }
    reqs
}

fn merge_requires(old: &[String], inferred: Vec<String>) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for r in old.iter().cloned().chain(inferred.into_iter()) {
        if seen.insert(r.clone()) {
            out.push(r);
        }
    }
    out
}

fn check_code_text(code: &str) -> Result<(), String> {
    if code.trim().is_empty() {
        return Err("code tidak boleh kosong.".into());
    }
    if code.len() > 400_000 {
        return Err("code terlalu besar (maks ~400 KB).".into());
    }
    Ok(())
}

/// Build a manifest for a brand-new skill (source = learned, version 1).
pub fn prepare_new(
    name: &str,
    description: &str,
    lang: &str,
    code: &str,
    params: Option<&Value>,
    timeout_s: u64,
    reason: Option<&str>,
) -> Result<(String, SkillManifest), String> {
    let slug = slugify(name);
    if slug.is_empty() {
        return Err("name tidak boleh kosong.".into());
    }
    let lang = normalize_lang(lang)?;
    check_code_text(code)?;
    let description = description.trim();
    if description.is_empty() {
        return Err("description wajib diisi (jelaskan fungsi skill untuk katalog).".into());
    }
    let params = normalize_params(params)?;
    let entry = default_entry(lang).unwrap_or("run.py").to_string();
    let timeout = if timeout_s == 0 {
        15
    } else {
        timeout_s.clamp(1, 120)
    };
    let mut changelog = Vec::new();
    let note = reason
        .map(|r| r.trim())
        .filter(|r| !r.is_empty())
        .unwrap_or("dibuat");
    changelog.push(format!("v1: {}", truncate_exact(note, 180)));
    let requires = infer_requires(lang, code);
    let manifest = SkillManifest {
        name: slug.clone(),
        description: truncate_exact(description, 400),
        lang: lang.to_string(),
        entry,
        params,
        timeout_s: timeout,
        requires,
        version: 1,
        changelog,
        source: "learned".into(),
        enabled: true,
    };
    Ok((slug, manifest))
}

/// Build the next manifest version for an existing skill.
pub fn prepare_update(
    old: &Skill,
    code: &str,
    description: Option<&str>,
    params: Option<&Value>,
    lang: Option<&str>,
    reason: Option<&str>,
) -> Result<SkillManifest, String> {
    check_code_text(code)?;
    let new_lang = match lang {
        Some(l) if !l.trim().is_empty() => normalize_lang(l)?,
        _ => normalize_lang(&old.manifest.lang)?,
    };
    let entry = default_entry(new_lang).unwrap_or("run.py").to_string();
    let new_params = match params {
        Some(p) => normalize_params(Some(p))?,
        None => old.manifest.params.clone(),
    };
    let new_desc = match description {
        Some(d) if !d.trim().is_empty() => truncate_exact(d.trim(), 400),
        _ => old.manifest.description.clone(),
    };
    let version = old.manifest.version.saturating_add(1);
    let mut changelog = old.manifest.changelog.clone();
    let note = reason
        .map(|r| r.trim())
        .filter(|r| !r.is_empty())
        .unwrap_or("diperbarui");
    changelog.push(format!("v{}: {}", version, truncate_exact(note, 180)));
    if changelog.len() > 30 {
        let excess = changelog.len() - 30;
        changelog.drain(0..excess);
    }
    let requires = merge_requires(&old.manifest.requires, infer_requires(new_lang, code));
    Ok(SkillManifest {
        name: old.manifest.name.clone(),
        description: new_desc,
        lang: new_lang.to_string(),
        entry,
        params: new_params,
        timeout_s: old.manifest.timeout_s.clamp(1, 120),
        requires,
        version,
        changelog,
        source: old.manifest.source.clone(),
        enabled: old.manifest.enabled,
    })
}

/// Render a manifest as pretty JSON for `manifest.json`.
pub fn manifest_json(manifest: &SkillManifest) -> Result<String, String> {
    let mut m = manifest.clone();
    m.normalize();
    let mut text =
        serde_json::to_string_pretty(&m).map_err(|e| format!("serialize manifest: {e}"))?;
    text.push('\n');
    Ok(text)
}

/// Write a skill to `<skills_dir>/<slug>/` (entry + manifest). Returns the
/// reloaded `Skill`; on write failure it attempts to leave the directory as-is
/// and reports the error.
pub fn write_skill(
    skills_dir: &Path,
    slug: &str,
    manifest: &SkillManifest,
    code: &str,
) -> Result<Skill, String> {
    let dir = skills_dir.join(slug);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("gagal membuat folder skill {}: {e}", dir.display()))?;
    let entry_name = if manifest.entry.trim().is_empty() {
        default_entry(&manifest.lang)
            .unwrap_or("run.py")
            .to_string()
    } else {
        manifest.entry.clone()
    };
    let entry_path = dir.join(&entry_name);
    // Remove a stale entry with a different filename (e.g. language changed).
    for other in ["run.py", "run.sh", "run.rhai"] {
        if other != entry_name {
            let p = dir.join(other);
            if p.exists() {
                let _ = fs::remove_file(&p);
            }
        }
    }
    fs::write(&entry_path, code)
        .map_err(|e| format!("gagal menulis {}: {e}", entry_path.display()))?;
    let manifest_text = manifest_json(manifest)?;
    let manifest_path = dir.join("manifest.json");
    fs::write(&manifest_path, manifest_text)
        .map_err(|e| format!("gagal menulis {}: {e}", manifest_path.display()))?;
    let mut manifest = manifest.clone();
    manifest.entry = entry_name;
    manifest.normalize();
    Ok(Skill {
        slug: slug.to_string(),
        manifest,
        code: code.to_string(),
        dir,
        entry_path,
    })
}

/// Materialize builtin skills into `paths.skills_dir()` when absent. Existing
/// user files are never overwritten; missing individual files are restored.
pub fn materialize_builtins(paths: &AppPaths) -> Result<usize, String> {
    let root = paths.skills_dir();
    fs::create_dir_all(&root).map_err(|e| format!("gagal membuat folder skills: {e}"))?;
    let mut written = 0usize;
    for b in crate::backend::builtin_skills::BUILTINS {
        let dir = root.join(b.slug);
        fs::create_dir_all(&dir)
            .map_err(|e| format!("gagal membuat folder {}: {e}", dir.display()))?;
        let manifest_path = dir.join("manifest.json");
        if !manifest_path.exists() {
            fs::write(&manifest_path, b.manifest)
                .map_err(|e| format!("gagal menulis {}: {e}", manifest_path.display()))?;
            written += 1;
        }
        let entry_path = dir.join(b.entry);
        if !entry_path.exists() {
            fs::write(&entry_path, b.code)
                .map_err(|e| format!("gagal menulis {}: {e}", entry_path.display()))?;
            written += 1;
        }
    }
    Ok(written)
}

/// Validate skill code syntax before saving.
/// python: `python3 -m py_compile`; bash: `bash -n`; rhai: compile in engine.
pub fn validate_code(lang: &str, code: &str, cancel: &Arc<AtomicBool>) -> Result<(), String> {
    let lang = normalize_lang(lang)?;
    check_code_text(code)?;
    match lang {
        "rhai" => {
            let engine = build_rhai_engine(Duration::from_secs(5), 50_000);
            engine
                .compile(code)
                .map(|_| ())
                .map_err(|e| format!("Syntax error Rhai: {e}"))
        }
        "python" | "bash" => {
            let tmp = std::env::temp_dir()
                .join(format!("xyrion-validate-{}", uuid::Uuid::new_v4().simple()));
            fs::create_dir_all(&tmp).map_err(|e| format!("gagal membuat folder temp: {e}"))?;
            let entry = default_entry(lang).unwrap_or("run.py");
            let file = tmp.join(entry);
            let res = (|| -> Result<(), String> {
                fs::write(&file, code).map_err(|e| format!("gagal menulis file sementara: {e}"))?;
                let (program, args) = if lang == "python" {
                    (
                        "python3",
                        vec![
                            "-m".to_string(),
                            "py_compile".to_string(),
                            file.to_string_lossy().to_string(),
                        ],
                    )
                } else {
                    (
                        "bash",
                        vec!["-n".to_string(), file.to_string_lossy().to_string()],
                    )
                };
                let out = proc::run_process(
                    program,
                    &args,
                    &tmp,
                    EnvMode::Minimal,
                    None,
                    Duration::from_secs(20),
                    cancel,
                    64 * 1024,
                )?;
                if out.success {
                    Ok(())
                } else {
                    let detail = if !out.stderr.trim().is_empty() {
                        out.stderr.trim().to_string()
                    } else if !out.stdout.trim().is_empty() {
                        out.stdout.trim().to_string()
                    } else {
                        format!("exit code {:?}", out.exit_code)
                    };
                    Err(format!(
                        "Syntax error {}:\n{}",
                        if lang == "python" { "Python" } else { "Bash" },
                        truncate_chars(&detail, 1800)
                    ))
                }
            })();
            let _ = fs::remove_dir_all(&tmp);
            res
        }
        other => Err(format!("lang tidak dikenal: {other}")),
    }
}

/// Result of executing a skill (any language).
#[derive(Clone, Debug)]
pub struct SkillOutcome {
    pub ok: bool,
    pub output: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
}

impl SkillOutcome {
    fn failure(msg: impl Into<String>) -> Self {
        let msg = msg.into();
        Self {
            ok: false,
            output: msg.clone(),
            stdout: String::new(),
            stderr: msg,
            exit_code: None,
            timed_out: false,
            cancelled: false,
            duration_ms: 0,
        }
    }
}

/// Execute a skill with JSON args. Never panics; errors are returned as
/// `SkillOutcome { ok: false }` with a message suitable for the LLM.
pub fn run_skill(
    skill: &Skill,
    args: &Value,
    default_timeout_s: u64,
    max_output_chars: usize,
    cancel: &Arc<AtomicBool>,
) -> SkillOutcome {
    let timeout_s = {
        let t = skill.manifest.timeout_s;
        if t == 0 {
            default_timeout_s.clamp(1, 120)
        } else {
            t.clamp(1, 120)
        }
    };
    let args = if args.is_object() {
        args.clone()
    } else {
        json!({})
    };
    let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
    let max_out = max_output_chars.max(512);
    let lang = normalize_lang(&skill.manifest.lang).unwrap_or("python");
    match lang {
        "rhai" => run_rhai(
            skill,
            &args,
            Duration::from_secs(timeout_s),
            max_out,
            cancel,
        ),
        _ => {
            let (program, argv) = if lang == "python" {
                (
                    "python3",
                    vec![skill.entry_path.to_string_lossy().to_string()],
                )
            } else {
                ("bash", vec![skill.entry_path.to_string_lossy().to_string()])
            };
            let started = Instant::now();
            let res = proc::run_process(
                program,
                &argv,
                &skill.dir,
                EnvMode::Minimal,
                Some(args_json.as_bytes()),
                Duration::from_secs(timeout_s),
                cancel,
                max_out.saturating_mul(4).saturating_add(8192),
            );
            match res {
                Err(e) => {
                    let mut o = SkillOutcome::failure(format!(
                        "Skill '{}' gagal dijalankan: {e}",
                        skill.slug
                    ));
                    o.duration_ms = started.elapsed().as_millis() as u64;
                    o
                }
                Ok(out) => {
                    let stdout = truncate_chars(out.stdout.trim_end(), max_out);
                    let stderr = truncate_chars(out.stderr.trim_end(), max_out);
                    if out.cancelled {
                        return SkillOutcome {
                            ok: false,
                            output: "Skill dibatalkan oleh pengguna.".into(),
                            stdout,
                            stderr,
                            exit_code: out.exit_code,
                            timed_out: false,
                            cancelled: true,
                            duration_ms: out.duration_ms,
                        };
                    }
                    if out.timed_out {
                        let mut msg = format!(
                            "Skill '{}' timeout setelah {} dtk dan dihentikan.",
                            skill.slug, timeout_s
                        );
                        if !stderr.is_empty() {
                            msg.push_str(&format!("\nstderr:\n{stderr}"));
                        }
                        if !stdout.is_empty() {
                            msg.push_str(&format!("\nstdout (sebagian):\n{stdout}"));
                        }
                        return SkillOutcome {
                            ok: false,
                            output: msg,
                            stdout,
                            stderr,
                            exit_code: out.exit_code,
                            timed_out: true,
                            cancelled: false,
                            duration_ms: out.duration_ms,
                        };
                    }
                    if out.success {
                        let mut text = if stdout.is_empty() {
                            "(skill selesai tanpa output)".to_string()
                        } else {
                            stdout.clone()
                        };
                        if !stderr.is_empty() {
                            text.push_str(&format!("\n(stderr: {})", truncate_exact(&stderr, 500)));
                        }
                        SkillOutcome {
                            ok: true,
                            output: text,
                            stdout,
                            stderr,
                            exit_code: out.exit_code,
                            timed_out: false,
                            cancelled: false,
                            duration_ms: out.duration_ms,
                        }
                    } else {
                        let code = out
                            .exit_code
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "signal".to_string());
                        let mut msg = format!("Skill '{}' gagal (exit code {}).", skill.slug, code);
                        if !stderr.is_empty() {
                            msg.push_str(&format!("\nstderr:\n{stderr}"));
                        }
                        if !stdout.is_empty() {
                            msg.push_str(&format!("\nstdout:\n{stdout}"));
                        }
                        if stderr.is_empty() && stdout.is_empty() {
                            msg.push_str("\n(tanpa output)");
                        }
                        SkillOutcome {
                            ok: false,
                            output: msg,
                            stdout,
                            stderr,
                            exit_code: out.exit_code,
                            timed_out: false,
                            cancelled: false,
                            duration_ms: out.duration_ms,
                        }
                    }
                }
            }
        }
    }
}

// ── Rhai sandbox ────────────────────────────────────────────────────────────

static RNG_STATE: AtomicU64 = AtomicU64::new(0);

fn next_random() -> u64 {
    let mut x = RNG_STATE.load(Ordering::Relaxed);
    if x == 0 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        let pid = std::process::id() as u64;
        x = nanos ^ (pid.rotate_left(32)) ^ 0x2545_f491_4f6c_dd1d;
        if x == 0 {
            x = 0x9e37_79b9_7f4a_7c15;
        }
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    RNG_STATE.store(x, Ordering::Relaxed);
    x
}

fn random_int(min: i64, max: i64) -> i64 {
    let (lo, hi) = if min <= max { (min, max) } else { (max, min) };
    let span = (hi as i128 - lo as i128 + 1) as u128;
    if span <= 1 {
        return lo;
    }
    let r = next_random() as u128 % span;
    (lo as i128 + r as i128) as i64
}

fn json_to_dynamic(v: &Value) -> rhai::Dynamic {
    match v {
        Value::Null => rhai::Dynamic::UNIT,
        Value::Bool(b) => rhai::Dynamic::from(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                rhai::Dynamic::from(i)
            } else if let Some(f) = n.as_f64() {
                rhai::Dynamic::from(f)
            } else {
                rhai::Dynamic::UNIT
            }
        }
        Value::String(s) => rhai::Dynamic::from(s.clone()),
        Value::Array(items) => {
            let arr: rhai::Array = items.iter().map(json_to_dynamic).collect();
            rhai::Dynamic::from_array(arr)
        }
        Value::Object(map) => {
            let mut m = rhai::Map::new();
            for (k, val) in map {
                m.insert(k.as_str().into(), json_to_dynamic(val));
            }
            rhai::Dynamic::from_map(m)
        }
    }
}

fn dynamic_to_json(d: &rhai::Dynamic) -> Value {
    if d.is_unit() {
        return Value::Null;
    }
    if d.is_bool() {
        return json!(d.as_bool().unwrap_or(false));
    }
    if d.is_int() {
        return json!(d.as_int().unwrap_or(0));
    }
    if d.is_float() {
        let f = d.as_float().unwrap_or(0.0);
        return serde_json::Number::from_f64(f)
            .map(Value::Number)
            .unwrap_or(Value::Null);
    }
    if d.is_string() {
        return Value::String(d.clone().into_string().unwrap_or_default());
    }
    if d.is_array() {
        if let Ok(arr) = d.as_array_ref() {
            return Value::Array(arr.iter().map(dynamic_to_json).collect());
        }
    }
    if d.is_map() {
        if let Ok(map) = d.as_map_ref() {
            let mut out = serde_json::Map::new();
            for (k, v) in map.iter() {
                out.insert(k.to_string(), dynamic_to_json(v));
            }
            return Value::Object(out);
        }
    }
    Value::String(d.to_string())
}

fn rhai_http_get(url: &str) -> Result<String, Box<rhai::EvalAltResult>> {
    let url = validate_http_url(url).map_err(|e| -> Box<rhai::EvalAltResult> { e.into() })?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) xyrion-skill/0.1")
        .build()
        .map_err(|e| -> Box<rhai::EvalAltResult> { format!("http_get: {e}").into() })?;
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| -> Box<rhai::EvalAltResult> { format!("http_get gagal: {e}").into() })?;
    let status = resp.status();
    let text = resp.text().map_err(|e| -> Box<rhai::EvalAltResult> {
        format!("http_get baca respons gagal: {e}").into()
    })?;
    if !status.is_success() {
        return Err(format!(
            "http_get HTTP {} dari {}: {}",
            status.as_u16(),
            url,
            truncate_exact(text.trim(), 300)
        )
        .into());
    }
    Ok(truncate_chars(&text, 400_000))
}

fn rhai_http_post_json(url: &str, body_json: &str) -> Result<String, Box<rhai::EvalAltResult>> {
    let url = validate_http_url(url).map_err(|e| -> Box<rhai::EvalAltResult> { e.into() })?;
    let parsed: Value =
        serde_json::from_str(body_json).map_err(|e| -> Box<rhai::EvalAltResult> {
            format!("http_post_json: body bukan JSON valid: {e}").into()
        })?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) xyrion-skill/0.1")
        .build()
        .map_err(|e| -> Box<rhai::EvalAltResult> { format!("http_post_json: {e}").into() })?;
    let resp = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(serde_json::to_string(&parsed).unwrap_or_else(|_| body_json.to_string()))
        .send()
        .map_err(|e| -> Box<rhai::EvalAltResult> { format!("http_post_json gagal: {e}").into() })?;
    let status = resp.status();
    let text = resp.text().map_err(|e| -> Box<rhai::EvalAltResult> {
        format!("http_post_json baca respons gagal: {e}").into()
    })?;
    if !status.is_success() {
        return Err(format!(
            "http_post_json HTTP {} dari {}: {}",
            status.as_u16(),
            url,
            truncate_exact(text.trim(), 300)
        )
        .into());
    }
    Ok(truncate_chars(&text, 400_000))
}

/// Only allow http/https URLs in network-capable host functions and tools.
pub fn validate_http_url(raw: &str) -> Result<String, String> {
    let u = raw.trim();
    if u.is_empty() {
        return Err("URL kosong.".into());
    }
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        if u.chars().any(|c| c.is_whitespace()) {
            return Err("URL mengandung spasi; encode dulu.".into());
        }
        return Ok(u.to_string());
    }
    Err(format!(
        "URL harus diawali http:// atau https:// (ditolak: {})",
        truncate_exact(u, 80)
    ))
}

fn build_rhai_engine(timeout: Duration, max_ops: u64) -> rhai::Engine {
    let mut engine = rhai::Engine::new();
    engine.set_max_operations(max_ops);
    engine.set_max_call_levels(64);
    engine.set_max_string_size(2_000_000);
    engine.set_max_array_size(20_000);
    engine.set_max_map_size(5_000);
    let _ = engine.disable_symbol("eval");
    let _ = engine.disable_symbol("import");
    let _ = engine.disable_symbol("export");
    let _ = timeout;
    engine.register_fn("now", || {
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
    });
    engine.register_fn(
        "http_get",
        |url: &str| -> Result<String, Box<rhai::EvalAltResult>> { rhai_http_get(url) },
    );
    engine.register_fn(
        "http_post_json",
        |url: &str, body: &str| -> Result<String, Box<rhai::EvalAltResult>> {
            rhai_http_post_json(url, body)
        },
    );
    engine.register_fn(
        "json_parse",
        |s: &str| -> Result<rhai::Dynamic, Box<rhai::EvalAltResult>> {
            let v: Value = serde_json::from_str(s).map_err(|e| -> Box<rhai::EvalAltResult> {
                format!("json_parse: JSON tidak valid: {e}").into()
            })?;
            Ok(json_to_dynamic(&v))
        },
    );
    engine.register_fn("random_int", |min: i64, max: i64| -> i64 {
        random_int(min, max)
    });
    engine
}

fn run_rhai(
    skill: &Skill,
    args: &Value,
    timeout: Duration,
    max_out: usize,
    cancel: &Arc<AtomicBool>,
) -> SkillOutcome {
    let started = Instant::now();
    let printed = Arc::new(Mutex::new(String::new()));
    let stop_reason = Arc::new(AtomicU8::new(0));
    let max_ops = (timeout.as_secs().max(1) * 250_000).min(30_000_000);

    let mut engine = build_rhai_engine(timeout, max_ops);

    // Capture `print()` output instead of polluting the app's stdout.
    {
        let printed = printed.clone();
        engine.on_print(move |s| {
            if let Ok(mut buf) = printed.lock() {
                if buf.len() < 200_000 {
                    buf.push_str(s);
                    buf.push('\n');
                }
            }
        });
    }
    // Cancel + deadline checks during long-running scripts.
    {
        let cancel = cancel.clone();
        let stop = stop_reason.clone();
        let deadline = started + timeout;
        engine.on_progress(move |_ops| {
            if cancel.load(Ordering::SeqCst) {
                stop.store(1, Ordering::SeqCst);
                return Some(rhai::Dynamic::from("dibatalkan".to_string()));
            }
            if Instant::now() >= deadline {
                stop.store(2, Ordering::SeqCst);
                return Some(rhai::Dynamic::from("timeout".to_string()));
            }
            None
        });
    }

    let ast = match engine.compile(&skill.code) {
        Ok(ast) => ast,
        Err(e) => {
            let mut o = SkillOutcome::failure(format!(
                "Skill '{}' gagal dikompilasi (Rhai): {e}",
                skill.slug
            ));
            o.duration_ms = started.elapsed().as_millis() as u64;
            return o;
        }
    };

    let args_dynamic = json_to_dynamic(args);
    let mut scope = rhai::Scope::new();
    let result = engine.call_fn::<rhai::Dynamic>(&mut scope, &ast, "run", (args_dynamic,));

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let printed_text = printed
        .lock()
        .map(|b| b.trim().to_string())
        .unwrap_or_default();

    match result {
        Ok(value) => {
            let text = if value.is_unit() {
                printed_text.clone()
            } else if value.is_string() {
                let s = value.clone().into_string().unwrap_or_default();
                if s.trim().is_empty() && !printed_text.is_empty() {
                    printed_text.clone()
                } else {
                    s
                }
            } else {
                let json = dynamic_to_json(&value);
                serde_json::to_string(&json).unwrap_or_else(|_| value.to_string())
            };
            let mut out = text.trim().to_string();
            if out.is_empty() {
                out = "(skill selesai tanpa output)".to_string();
            }
            let out = truncate_chars(&out, max_out);
            SkillOutcome {
                ok: true,
                output: out.clone(),
                stdout: out,
                stderr: String::new(),
                exit_code: Some(0),
                timed_out: false,
                cancelled: false,
                duration_ms: elapsed_ms,
            }
        }
        Err(e) => {
            let reason = stop_reason.load(Ordering::SeqCst);
            let cancelled = reason == 1 || cancel.load(Ordering::SeqCst);
            let timed_out = reason == 2;
            let msg = if cancelled {
                "Skill dibatalkan oleh pengguna.".to_string()
            } else if timed_out {
                format!(
                    "Skill '{}' timeout setelah {} dtk dan dihentikan.",
                    skill.slug,
                    timeout.as_secs()
                )
            } else {
                let raw = e.to_string();
                if raw.contains("Too many operations") {
                    format!(
                        "Skill '{}' melebihi batas operasi Rhai ({max_ops} operasi) — kemungkinan loop tak berujung.",
                        skill.slug
                    )
                } else if raw.contains("Function not found") && raw.contains("run") {
                    format!(
                        "Skill '{}' tidak mendefinisikan `fn run(args)`. Error: {raw}",
                        skill.slug
                    )
                } else {
                    format!("Skill '{}' error saat dijalankan: {raw}", skill.slug)
                }
            };
            let msg = truncate_chars(&msg, max_out);
            SkillOutcome {
                ok: false,
                output: msg.clone(),
                stdout: String::new(),
                stderr: msg,
                exit_code: None,
                timed_out,
                cancelled,
                duration_ms: elapsed_ms,
            }
        }
    }
}

/// Truncate helper re-exported for tool modules.
pub fn truncate_output(s: &str, max: usize) -> String {
    truncate_chars(s, max)
}

/// Build `SkillInfo` snapshots for shared state / the prompt catalog.
pub fn skill_infos(
    registry: &SkillRegistry,
    last_used: &std::collections::HashMap<String, String>,
) -> Vec<crate::state::SkillInfo> {
    registry
        .skills
        .iter()
        .map(|sk| crate::state::SkillInfo {
            slug: sk.slug.clone(),
            name: sk.manifest.name.clone(),
            description: sk.manifest.description.clone(),
            lang: sk.manifest.lang.clone(),
            version: sk.manifest.version,
            enabled: sk.manifest.enabled,
            source: sk.manifest.source.clone(),
            params_json: serde_json::to_string(&sk.manifest.params).unwrap_or_else(|_| "{}".into()),
            code: sk.code.clone(),
            path: sk.entry_path.display().to_string(),
            last_used: last_used.get(&sk.slug).cloned(),
        })
        .collect()
}
