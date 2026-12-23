use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub ui: UiConfig,
    pub llm: LlmConfig,
    pub audio: AudioConfig,
    pub voice: VoiceConfig,
    /// v0.11 automatic per-turn screen context (screenshot sent to the model).
    pub screen: ScreenConfig,
    pub permissions: PermissionsConfig,
    pub workspace: WorkspaceConfig,
    pub skills: SkillsConfig,
    pub memory: MemoryConfig,
    pub jobs: JobsConfig,
    pub mcp: McpConfig,
    pub updates: UpdatesConfig,
    pub overlay: OverlayConfig,
    /// v0.12 native document overlay (PDF/Office/Markdown/text pages).
    pub documents: DocumentsConfig,
    pub backup: BackupConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ui: UiConfig::default(),
            llm: LlmConfig::default(),
            audio: AudioConfig::default(),
            voice: VoiceConfig::default(),
            screen: ScreenConfig::default(),
            permissions: PermissionsConfig::default(),
            workspace: WorkspaceConfig::default(),
            skills: SkillsConfig::default(),
            memory: MemoryConfig::default(),
            jobs: JobsConfig::default(),
            mcp: McpConfig::default(),
            updates: UpdatesConfig::default(),
            overlay: OverlayConfig::default(),
            documents: DocumentsConfig::default(),
            backup: BackupConfig::default(),
        }
    }
}

impl Config {
    pub fn load(paths: &AppPaths) -> Result<Self, String> {
        let file = paths.config_file();
        if !file.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&file).map_err(|e| format!("read config: {e}"))?;
        toml::from_str(&text).map_err(|e| format!("parse config: {e}"))
    }

    pub fn ensure(paths: &AppPaths) -> Result<Self, String> {
        paths.ensure_dirs()?;
        let file = paths.config_file();
        let config = if file.exists() {
            Self::load(paths)?
        } else {
            let cfg = Self::default();
            cfg.save(paths)?;
            cfg
        };
        Ok(config)
    }

    pub fn save(&self, paths: &AppPaths) -> Result<(), String> {
        paths.ensure_dirs()?;
        let file = paths.config_file();
        let text = toml::to_string_pretty(self).map_err(|e| format!("serialize config: {e}"))?;
        let tmp = file.with_extension("toml.tmp");
        fs::write(&tmp, text).map_err(|e| format!("write config: {e}"))?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, &file).map_err(|e| format!("replace config: {e}"))?;
        Ok(())
    }

    pub fn active_profile(&self) -> Result<&LlmProfile, String> {
        self.llm
            .profiles
            .iter()
            .find(|p| p.name == self.llm.active_profile)
            .or_else(|| self.llm.profiles.first())
            .ok_or_else(|| "no LLM profile configured".to_string())
    }

    pub fn active_profile_mut(&mut self) -> Option<&mut LlmProfile> {
        let name = self.llm.active_profile.clone();
        if let Some(idx) = self.llm.profiles.iter().position(|p| p.name == name) {
            return self.llm.profiles.get_mut(idx);
        }
        self.llm.profiles.first_mut()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// "auto" | "en" | "id"
    pub language: String,
    /// "plasma" | "reactor" | "particles"
    pub orb_preset: String,
    pub accent: String,
    pub intensity: f32,
    /// "compact" | "full" | "orb" (orb = overlay orb, default for this laptop;
    /// compact/full stay as fallback options).
    pub window_mode: String,
    pub always_on_top: bool,
    pub compact_size: f32,
    /// Keep a system tray (StatusNotifierItem) icon while running.
    pub tray_enabled: bool,
    /// Closing the window hides it to the tray instead of quitting.
    pub close_to_tray: bool,
    /// Minimizing the window hides it to the tray.
    pub minimize_to_tray: bool,
    /// Start the app hidden in the tray; wake word / `xyrion trigger` opens it.
    pub start_hidden: bool,
    /// Orb overlay: auto-hide after this many ms of idle (0 = never auto-hide).
    pub orb_auto_hide_ms: u64,
    /// Orb overlay: keep the orb visible (no auto-hide).
    pub orb_pin: bool,
    /// Orb overlay base size in logical px (idle; active scales up in QML).
    pub orb_size: f32,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            language: "auto".into(),
            orb_preset: "plasma".into(),
            accent: "#22d3ee".into(),
            intensity: 1.0,
            window_mode: "compact".into(),
            always_on_top: true,
            compact_size: 420.0,
            tray_enabled: true,
            close_to_tray: true,
            minimize_to_tray: true,
            start_hidden: true,
            orb_auto_hide_ms: 6000,
            orb_pin: false,
            orb_size: 64.0,
        }
    }
}

/// Default number of LLM rounds allowed per turn (shared by Settings and the
/// worker; see [`clamp_tool_iterations`]).
pub const DEFAULT_TOOL_ITERATIONS: usize = 12;
/// Lowest accepted tool-iteration budget.
pub const MIN_TOOL_ITERATIONS: usize = 1;
/// Highest accepted tool-iteration budget. The Settings UI, `normalize()` and
/// the worker all use this same bound, so a value typed by the user (e.g. 999)
/// is honored by the runtime instead of being silently capped at 32/64.
pub const MAX_TOOL_ITERATIONS: usize = 10_000;
/// Default per-LLM-request timeout in seconds.
pub const DEFAULT_REQUEST_TIMEOUT_S: u64 = 120;
/// Lowest accepted per-LLM-request timeout in seconds.
pub const MIN_REQUEST_TIMEOUT_S: u64 = 5;
/// Highest accepted per-LLM-request timeout in seconds (24 hours).
pub const MAX_REQUEST_TIMEOUT_S: u64 = 86_400;
/// Memory extraction is a background side task; keep its request timeout
/// bounded even when the user raises the main request timeout.
pub const MEMORY_EXTRACTION_TIMEOUT_CAP_S: u64 = 600;

/// Clamp a user-configured tool-iteration budget into `1..=MAX_TOOL_ITERATIONS`.
/// Used by both the Settings normalizer and the worker so the UI and runtime
/// can never disagree.
pub fn clamp_tool_iterations(value: usize) -> usize {
    value.clamp(MIN_TOOL_ITERATIONS, MAX_TOOL_ITERATIONS)
}

/// Clamp a per-LLM-request timeout into `5..=86400` seconds (24 hours).
/// Used by Settings, the worker and the HTTP client builder.
pub fn clamp_request_timeout_s(value: u64) -> u64 {
    value.clamp(MIN_REQUEST_TIMEOUT_S, MAX_REQUEST_TIMEOUT_S)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    pub active_profile: String,
    pub profiles: Vec<LlmProfile>,
    /// Maximum LLM/tool rounds per turn. Accepts 1–10000 in Settings and is
    /// honored by the worker up to the same bound (default 12).
    pub max_tool_iterations: usize,
    pub history_limit: usize,
    /// Per-LLM-request timeout in seconds (5–86400 = 24 h; default 120).
    /// Memory extraction uses `min(this, 600)`.
    pub request_timeout_s: u64,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            active_profile: "deepseek".into(),
            profiles: vec![LlmProfile::default()],
            max_tool_iterations: DEFAULT_TOOL_ITERATIONS,
            history_limit: 30,
            request_timeout_s: DEFAULT_REQUEST_TIMEOUT_S,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmProfile {
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub temperature: f32,
    pub max_tokens: u32,
    pub supports_tools: bool,
    pub vision: bool,
    /// Total context window in tokens (input + output). 0 = unknown.
    pub context_window: u32,
    /// Reasoning effort: "" (auto/default), "low", "medium", "high", "max",
    /// or "none" (also "off"/"disabled"). Explicit levels are sent as
    /// `reasoning_effort`; "none" disables thinking via `enable_thinking:
    /// false` because some gateways ignore `reasoning_effort: "none"`.
    pub reasoning_effort: String,
}

impl Default for LlmProfile {
    fn default() -> Self {
        Self {
            name: "deepseek".into(),
            base_url: "https://api.deepseek.com/v1".into(),
            api_key: String::new(),
            model: "deepseek-chat".into(),
            temperature: 0.6,
            max_tokens: 2048,
            supports_tools: true,
            vision: false,
            context_window: 0,
            reasoning_effort: String::new(),
        }
    }
}

impl LlmProfile {
    /// Resolve the API key from the profile, then from environment variables.
    pub fn resolved_api_key(&self) -> String {
        if !self.api_key.trim().is_empty() {
            return self.api_key.trim().to_string();
        }
        let name = self.name.to_ascii_lowercase();
        let env_candidates: Vec<String> = if name.contains("deepseek") {
            vec!["DEEPSEEK_API_KEY".into(), "XYRION_API_KEY".into()]
        } else {
            vec!["XYRION_API_KEY".into(), "OPENAI_API_KEY".into()]
        };
        for key in env_candidates {
            if let Ok(v) = std::env::var(&key) {
                if !v.trim().is_empty() {
                    return v.trim().to_string();
                }
            }
        }
        String::new()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub input_device: String,
    pub output_device: String,
    pub vad_threshold: f32,
    pub silence_ms: u64,
    pub max_record_ms: u64,
    pub follow_up_ms: u64,
    pub wake_enabled: bool,
    pub wake_phrase: String,
    /// Wake-word engine: "auto" (sherpa-onnx KWS when available, else Whisper
    /// tiny), "kws" (sherpa-onnx keyword spotting), or "whisper" (legacy
    /// VAD-gated Whisper tiny + fuzzy phrase match).
    pub wake_engine: String,
    /// Whisper tiny GGML model used by the legacy/fuzzy wake matcher or as
    /// fallback when the KWS helper is unavailable.
    pub wake_model: String,
    /// Fuzzy-match threshold for the Whisper wake engine (0.05–1.0).
    pub wake_threshold: f32,
    /// Detection threshold for the sherpa-onnx KWS helper (0.05–0.8; the
    /// default 0.20 was tuned on Indonesian/English TTS: 6/7 positives, 0/14
    /// false positives; raise it to reduce false wakes, lower to catch more).
    pub wake_kws_threshold: f32,
    /// Directory holding the sherpa-onnx KWS model files. Empty =
    /// `<data>/models/kws`.
    pub wake_kws_model_dir: String,
    pub barge_in: bool,
    /// Post-wake STT verification of the pre-roll + command: "strict"
    /// (default), "lenient", or "off".
    pub wake_verify: String,
    /// Whisper model for verification: "base" (default), "tiny", or "small".
    pub wake_verify_model: String,
    /// Minimum wake-phrase fuzzy score to accept a verified command (0–1).
    pub wake_verify_threshold: f32,
    /// High-confidence bypass margin: score >= threshold + margin skips the
    /// energy gate when gate_policy.mode == "high_conf_bypass".
    pub wake_bypass_margin: f32,
    /// Minimum window RMS (energy) for the gate; below this a detection is
    /// treated as ambient noise unless high-confidence bypass applies.
    pub wake_min_window_rms: f32,
    /// Ring buffer length kept for pre-roll / false-trigger clips (seconds).
    pub wake_ring_seconds: f32,
    /// Pre-roll included before the command recording for STT verification.
    pub wake_pre_roll_ms: u64,
    /// Trainer default: synthesize negative clips only (no synthetic positives).
    pub wake_synthetic_neg: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            input_device: String::new(),
            output_device: String::new(),
            vad_threshold: 0.02,
            silence_ms: 800,
            max_record_ms: 15_000,
            follow_up_ms: 6_000,
            wake_enabled: true,
            wake_phrase: "Hei Xyrion".into(),
            wake_engine: "auto".into(),
            wake_model: String::new(),
            wake_threshold: 0.5,
            wake_kws_threshold: 0.20,
            wake_kws_model_dir: String::new(),
            barge_in: true,
            wake_verify: "strict".into(),
            wake_verify_model: "base".into(),
            wake_verify_threshold: 0.5,
            wake_bypass_margin: 0.10,
            wake_min_window_rms: 0.012,
            wake_ring_seconds: 15.0,
            wake_pre_roll_ms: 3000,
            wake_synthetic_neg: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    pub enabled: bool,
    /// Primary STT provider: "auto" / "groq" (default) / "gemini" / "local".
    /// v0.13: `auto` and the default prefer Groq Whisper (fast), then Gemini
    /// Transcribe 1, then local Whisper; explicit providers try the other
    /// cloud provider first when available, then local.
    pub stt_provider: String,
    /// Google AI Studio API key for Gemini Transcribe 1. Empty = env
    /// GEMINI_API_KEY / GOOGLE_API_KEY. Stored mode 0600 when saved.
    pub stt_gemini_api_key: String,
    /// Gemini transcription model (empty = gemini-transcribe-1).
    pub stt_gemini_model: String,
    /// Groq API key for Whisper. Empty = env GROQ_API_KEY.
    pub stt_groq_api_key: String,
    /// Groq Whisper model (empty = whisper-large-v3).
    pub stt_groq_model: String,
    /// v0.13 Gemini Live streaming STT (`gemini-transcribe-live-1`):
    /// "auto" (default; on when a Gemini key is present), "on", or "off".
    pub stt_live: String,
    /// v0.13 wake pre-roll verification via cloud: "always" (default; Live
    /// final or batch Groq/Gemini), "auto" (local first, cloud if slow), or
    /// "off" (local only). Sending pre-roll audio shares the wake phrase with
    /// the configured cloud provider.
    pub wake_verify_cloud: String,
    /// Custom vocabulary for cloud STT (Gemini custom_vocabulary up to 1000
    /// terms; appended to the Groq prompt), e.g. course codes and names.
    pub stt_vocabulary: Vec<String>,
    /// Local Whisper GGML model path. Empty = ~/.local/share/xyrion/models/ggml-small-q5_1.bin
    pub stt_model: String,
    /// "auto" or a Whisper language code such as "id" / "en". Cloud providers
    /// map id→id-ID/id, en→en-US/en; "auto" lets the provider detect.
    pub stt_language: String,
    pub stt_initial_prompt: String,
    /// Piper executable. Empty or "piper" = search PATH.
    pub tts_binary: String,
    /// Piper .onnx voice path. Empty = ~/.local/share/xyrion/models/piper/id_ID-news_tts-medium.onnx
    pub tts_model: String,
    pub tts_speed: f32,
    pub volume: f32,
    /// Default voice id, e.g. "google:auto" (free Google Translate TTS, falls
    /// back Google → Edge → Piper), "piper:id_ID-news_tts-medium" (fully local)
    /// or "edge:id-ID-GadisNeural". Empty = legacy Piper `tts_model`.
    pub default_voice: String,
    /// edge-tts executable (only used when an edge:* voice is selected).
    pub edge_binary: String,
    /// Optional per-language voice overrides, e.g. id = "piper:id_ID-news_tts-medium".
    pub language_voices: BTreeMap<String, String>,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stt_provider: "groq".into(),
            stt_gemini_api_key: String::new(),
            stt_gemini_model: "gemini-transcribe-1".into(),
            stt_groq_api_key: String::new(),
            stt_groq_model: "whisper-large-v3".into(),
            stt_live: "auto".into(),
            wake_verify_cloud: "always".into(),
            stt_vocabulary: Vec::new(),
            stt_model: String::new(),
            stt_language: "auto".into(),
            stt_initial_prompt: "Halo, ini percakapan bahasa Indonesia dan Inggris.".into(),
            tts_binary: "piper".into(),
            tts_model: String::new(),
            tts_speed: 1.0,
            volume: 1.0,
            // Free Google Translate TTS is the default online voice (no API
            // key); it falls back to Edge then local Piper. Pick
            // "piper:id_ID-news_tts-medium" for fully local/offline speech.
            default_voice: "google:auto".into(),
            edge_binary: "edge-tts".into(),
            language_voices: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionMode {
    Auto,
    Confirm,
    Block,
}

impl PermissionMode {
    pub fn label(&self) -> &'static str {
        match self {
            PermissionMode::Auto => "auto",
            PermissionMode::Confirm => "confirm",
            PermissionMode::Block => "block",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PermissionsConfig {
    pub file_read: PermissionMode,
    pub file_write: PermissionMode,
    pub bash: PermissionMode,
    pub web: PermissionMode,
    pub browser: PermissionMode,
    pub skill_run: PermissionMode,
    pub skill_manage: PermissionMode,
    pub system: PermissionMode,
    pub jobs: PermissionMode,
    /// Overlay tool (`overlay`) / `xyrion overlay` - default Auto.
    pub overlay: PermissionMode,
    /// Inbox tool (`inbox`) - default Auto (reads/marks app inbox).
    pub inbox: PermissionMode,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        Self {
            file_read: PermissionMode::Auto,
            file_write: PermissionMode::Confirm,
            bash: PermissionMode::Confirm,
            web: PermissionMode::Auto,
            browser: PermissionMode::Confirm,
            skill_run: PermissionMode::Auto,
            skill_manage: PermissionMode::Auto,
            system: PermissionMode::Auto,
            jobs: PermissionMode::Auto,
            overlay: PermissionMode::Auto,
            inbox: PermissionMode::Auto,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    /// AI working directory. "~" expands to $HOME.
    pub root: String,
    pub sensitive_paths: Vec<String>,
    pub bash_timeout_s: u64,
    pub max_output_chars: usize,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            root: "~".into(),
            sensitive_paths: vec![
                "~/.ssh".into(),
                "~/.gnupg".into(),
                "~/.password-store".into(),
                "~/.aws".into(),
                "~/.kube".into(),
                "~/.docker".into(),
                "~/.config/xyrion".into(),
                "~/.dsh".into(),
                "~/.hermes".into(),
            ],
            bash_timeout_s: 30,
            max_output_chars: 20_000,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    pub auto_create: bool,
    pub auto_update: bool,
    pub timeout_s: u64,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            auto_create: true,
            auto_update: true,
            timeout_s: 15,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub enabled: bool,
    pub auto_extract: bool,
    pub max_prompt_facts: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_extract: true,
            max_prompt_facts: 50,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct JobsConfig {
    /// Master switch for scheduled jobs (polling, catch-up, firing).
    pub enabled: bool,
    /// How often due jobs are checked (100..=5000 ms).
    pub poll_interval_ms: u64,
    /// Default: show a desktop notification (`notify-send`) for scheduled
    /// `notify`/`chat`/`ask`/`routine` alerts. Per-job overrides can change it.
    pub notify_desktop: bool,
    /// Default: play a notification sound for scheduled alerts.
    pub sound: bool,
    /// Default: read scheduled prompts/questions/messages aloud via TTS.
    pub speak: bool,
    /// Default: reveal/focus the Xyrion chat window when a scheduled alert fires.
    pub open_window: bool,
    /// Seconds to wait for the user to answer a scheduled `ask` question
    /// before it is recorded as unanswered (0 = wait indefinitely).
    pub ask_timeout_s: u64,
    /// Missed-job policy at startup: `once` (fire each overdue job once, late),
    /// `skip` (do not fire, record as missed, reschedule next).
    pub catch_up: String,
    /// Maximum job-run history rows kept (0 = unlimited, max 5000).
    pub history_limit: usize,
    /// Maximum Inbox items kept; oldest are pruned when exceeded (20..=2000).
    pub inbox_limit: usize,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_interval_ms: 500,
            notify_desktop: true,
            sound: true,
            speak: true,
            open_window: true,
            ask_timeout_s: 900,
            catch_up: "once".into(),
            history_limit: 200,
            inbox_limit: 200,
        }
    }
}

impl JobsConfig {
    /// Effective wait limit for scheduled `ask` questions: `None` = no timeout.
    pub fn ask_timeout(&self) -> Option<std::time::Duration> {
        if self.ask_timeout_s == 0 {
            None
        } else {
            Some(std::time::Duration::from_secs(
                self.ask_timeout_s.clamp(1, 86_400),
            ))
        }
    }

    /// Normalized catch-up policy string (unknown values fall back to `once`).
    pub fn catch_up_policy(&self) -> &'static str {
        match self.catch_up.trim().to_ascii_lowercase().as_str() {
            "skip" | "lewati" => "skip",
            _ => "once",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub servers: Vec<McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            servers: Self::default_servers(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub enabled: bool,
    /// Optional allowlist of upstream MCP tool names.
    pub allowlist: Vec<String>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            command: String::new(),
            args: vec!["mcp".into()],
            enabled: true,
            allowlist: Vec::new(),
        }
    }
}

impl McpConfig {
    pub fn default_servers() -> Vec<McpServerConfig> {
        vec![
            McpServerConfig {
                name: "donsetch".into(),
                command: "donsetch".into(),
                args: vec!["mcp".into()],
                enabled: true,
                allowlist: vec!["web_search".into(), "web_fetch".into(), "web_crawl".into()],
            },
            McpServerConfig {
                name: "bladebro".into(),
                command: "bladebro".into(),
                args: vec!["mcp".into()],
                enabled: true,
                allowlist: vec![
                    "act".into(),
                    "see".into(),
                    "run".into(),
                    "state".into(),
                    "vision".into(),
                ],
            },
        ]
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesConfig {
    /// "stable" | "rc" | "beta" | "alpha" | "nightly"
    pub channel: String,
    pub auto_check: bool,
    pub check_interval_hours: u64,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            channel: "stable".into(),
            auto_check: true,
            check_interval_hours: 6,
        }
    }
}

/// Overlay 2.0 + orb overlay settings (see plan §4). All optional; defaults
/// keep the feature safe to disable (`enabled=false` falls back to windows).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    /// Master switch for the Quickshell overlay (false = `tampilkan` images
    /// open in egui windows again; orb mode falls back to compact).
    pub enabled: bool,
    /// Orb overlay enabled in `window_mode="orb"` (false = compact fallback).
    pub orb_enabled: bool,
    /// Default interactive scene mode: "interactive" | "passive" | "mixed".
    pub default_mode: String,
    /// Hard watchdog for interactive scenes (ms); 0 disables.
    pub max_session_s: u64,
    /// Idle shutdown for the overlay process when no scene/orb is visible (ms).
    pub idle_shutdown_s: u64,
    /// Optional override for the materialized QML directory (empty = data dir
    /// `tools/overlay`).
    pub qml_dir: String,
    /// Optional override for the image cache directory.
    pub image_cache_dir: String,
    /// Allow http(s) image URLs in overlay scenes (default: local paths only).
    pub allow_remote_images: bool,
    /// Global overlay dim override (0–80; None = scene default).
    pub dim: Option<f32>,
    /// Reduce motion: short fades only, no spring/trail/draw-on.
    pub reduced_motion: bool,
    /// Remember orb position in `overlay/orb.json`.
    pub orb_persist_position: bool,
    /// Frame budget hint for the orb (30 or 60).
    pub orb_fps: u32,
    /// Prewarm the overlay process on startup in `window_mode="orb"`.
    pub prewarm: bool,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            orb_enabled: true,
            default_mode: "interactive".into(),
            max_session_s: 600,
            idle_shutdown_s: 300,
            qml_dir: String::new(),
            image_cache_dir: String::new(),
            allow_remote_images: false,
            dim: None,
            reduced_motion: false,
            orb_persist_position: true,
            orb_fps: 60,
            prewarm: true,
        }
    }
}

/// v0.12 native document overlay: PDF / Office / Markdown / text / code / CSV
/// pages rendered lazily into a Quickshell overlay gallery. Configured under
/// `[documents]`; all fields are optional and clamped at use.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DocumentsConfig {
    /// Route non-image documents to the overlay gallery (false = artifact windows).
    pub overlay: bool,
    /// Maximum pages shown in the overlay; longer docs fall back to the window.
    pub max_pages: u32,
    /// Target width for page PNGs (640–2560; default 1280).
    pub render_width: u32,
    /// Cache directory (empty = `~/.cache/xyrion/doc-cache`).
    pub cache_dir: String,
    /// Delete cached docs older than this many days (default 7).
    pub cache_ttl_days: u32,
    /// Maximum total cache size in MB; oldest docs evicted above this (default 512).
    pub cache_max_mb: u32,
    /// Optional path to Chromium/Chrome for Markdown/text -> PDF (empty = PATH).
    pub chromium_bin: String,
}

impl Default for DocumentsConfig {
    fn default() -> Self {
        Self {
            overlay: true,
            max_pages: 64,
            render_width: 1280,
            cache_dir: String::new(),
            cache_ttl_days: 7,
            cache_max_mb: 512,
            chromium_bin: String::new(),
        }
    }
}

impl DocumentsConfig {
    pub fn max_pages(&self) -> u32 {
        self.max_pages.clamp(1, 256)
    }
    pub fn render_width(&self) -> u32 {
        self.render_width.clamp(640, 2560)
    }
    pub fn cache_ttl_days(&self) -> u32 {
        self.cache_ttl_days.clamp(1, 365)
    }
    pub fn cache_max_mb(&self) -> u32 {
        self.cache_max_mb.clamp(16, 8192)
    }
}

/// v0.11 automatic per-turn screen context.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenConfig {
    /// Attach a fresh screenshot to every foreground user turn before the
    /// first LLM request. Background jobs never capture.
    pub auto_context: bool,
    /// Maximum screenshot width; height follows the aspect ratio.
    pub max_width: u32,
    /// JPEG quality (40–95).
    pub jpeg_quality: u8,
    /// Hide the overlay/orb for this long while capturing (ms).
    pub hide_overlay_ms: u64,
    /// Include the mouse pointer in the screenshot.
    pub include_pointer: bool,
    /// When the active model has no vision, send OCR text + window title.
    pub ocr_fallback: bool,
}

impl Default for ScreenConfig {
    fn default() -> Self {
        Self {
            auto_context: true,
            max_width: 1280,
            jpeg_quality: 80,
            hide_overlay_ms: 400,
            include_pointer: true,
            ocr_fallback: true,
        }
    }
}

/// Daily backup settings (Q4).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct BackupConfig {
    /// Target root on the external drive; one `YYYYMMDD-HHMMSS` folder per run.
    pub dir: String,
    /// Number of newest backup folders to keep.
    pub keep: u32,
    /// Include wake-training recordings (large; default false).
    pub include_recordings: bool,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            dir: "/mnt/xiryuudrive/xyrion-backup".into(),
            keep: 14,
            include_recordings: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub socket_path: PathBuf,
}

impl AppPaths {
    pub fn discover() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        let config_dir = std::env::var("XYRION_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|_| std::env::var("XDG_CONFIG_HOME").map(|d| PathBuf::from(d).join("xyrion")))
            .unwrap_or_else(|_| PathBuf::from(&home).join(".config/xyrion"));
        let data_dir = std::env::var("XYRION_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|_| std::env::var("XDG_DATA_HOME").map(|d| PathBuf::from(d).join("xyrion")))
            .unwrap_or_else(|_| PathBuf::from(&home).join(".local/share/xyrion"));
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
        let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
        let socket_path = if std::env::var("XDG_RUNTIME_DIR").is_ok() {
            PathBuf::from(runtime_dir).join("xyrion.sock")
        } else {
            PathBuf::from("/tmp").join(format!("xyrion-{user}.sock"))
        };
        Self {
            config_dir,
            data_dir,
            socket_path,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.config_dir.join("skills")
    }

    pub fn models_dir(&self) -> PathBuf {
        self.data_dir.join("models")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    pub fn skills_history_dir(&self) -> PathBuf {
        self.data_dir.join("skills-history")
    }

    pub fn db_file(&self) -> PathBuf {
        self.data_dir.join("xyrion.db")
    }

    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join("xyrion.log")
    }

    pub fn ensure_dirs(&self) -> Result<(), String> {
        for d in [
            &self.config_dir,
            &self.data_dir,
            &self.models_dir(),
            &self.backups_dir(),
            &self.skills_history_dir(),
        ] {
            fs::create_dir_all(d).map_err(|e| format!("create dir {}: {e}", d.display()))?;
        }
        fs::create_dir_all(self.skills_dir()).map_err(|e| format!("create skills dir: {e}"))?;
        Ok(())
    }

    /// Default STT model path.
    pub fn default_stt_model(&self) -> PathBuf {
        self.models_dir().join("ggml-small-q5_1.bin")
    }

    /// Default Piper voice path.
    pub fn default_tts_model(&self) -> PathBuf {
        self.models_dir()
            .join("piper")
            .join("id_ID-news_tts-medium.onnx")
    }

    /// Default Whisper tiny model used for wake-word spotting.
    pub fn default_wake_model(&self) -> PathBuf {
        self.models_dir().join("ggml-tiny-q5_1.bin")
    }

    /// Directory holding the sherpa-onnx KWS model files (installed by
    /// `scripts/setup-wake-kws.sh`; empty config falls back here).
    pub fn default_wake_kws_dir(&self) -> PathBuf {
        self.models_dir().join("kws")
    }

    /// Dedicated Python venv for the wake-word KWS helper.
    pub fn wake_venv_python(&self) -> PathBuf {
        self.data_dir.join("wake-venv").join("bin").join("python")
    }

    /// Where the embedded wake helper script is materialised at runtime.
    pub fn wake_helper_script(&self) -> PathBuf {
        self.data_dir.join("tools").join("wake_kws.py")
    }

    /// Directory holding Piper voices.
    pub fn piper_voices_dir(&self) -> PathBuf {
        self.models_dir().join("piper")
    }
}

/// Expand a leading `~` to $HOME.
pub fn expand_tilde(input: &str) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    if input == "~" {
        return PathBuf::from(home);
    }
    if let Some(rest) = input.strip_prefix("~/") {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(input)
}

/// Canonicalize a path that may not exist yet by canonicalizing its nearest ancestor.
pub fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    let mut current = path.to_path_buf();
    let mut tail = Vec::new();
    while let Some(name) = current.file_name() {
        tail.push(name.to_os_string());
        current.pop();
        if let Ok(p) = current.canonicalize() {
            let mut out = p;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return out;
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_limit_clamps_allow_high_values_and_keep_defaults() {
        let d = LlmConfig::default();
        assert_eq!(d.max_tool_iterations, DEFAULT_TOOL_ITERATIONS);
        assert_eq!(d.request_timeout_s, DEFAULT_REQUEST_TIMEOUT_S);

        // Cloud STT / trained wake defaults.
        let v = VoiceConfig::default();
        assert_eq!(v.stt_provider, "groq");
        assert_eq!(v.stt_live, "auto");
        assert_eq!(v.wake_verify_cloud, "always");
        assert_eq!(v.stt_language, "auto");
        assert_eq!(v.stt_gemini_model, "gemini-transcribe-1");
        assert_eq!(v.stt_groq_model, "whisper-large-v3");
        assert!(v.stt_gemini_api_key.is_empty() && v.stt_groq_api_key.is_empty());
        assert!(v.stt_vocabulary.is_empty());
        let a = AudioConfig::default();
        assert_eq!(a.wake_engine, "auto");
        assert!((a.wake_kws_threshold - 0.20).abs() < 1e-6);
        assert_eq!(a.wake_threshold, 0.5);

        // Tool iterations: 999 used to be clamped to 64 in Settings and to 32
        // in the worker; both now share the same generous bound.
        assert_eq!(clamp_tool_iterations(0), MIN_TOOL_ITERATIONS);
        assert_eq!(clamp_tool_iterations(12), 12);
        assert_eq!(clamp_tool_iterations(64), 64);
        assert_eq!(clamp_tool_iterations(999), 999);
        assert_eq!(
            clamp_tool_iterations(MAX_TOOL_ITERATIONS),
            MAX_TOOL_ITERATIONS
        );
        assert_eq!(clamp_tool_iterations(usize::MAX), MAX_TOOL_ITERATIONS);

        // Request timeout: 3600 s used to be clamped to 600 s in the worker
        // and HTTP client; it is now honored up to 24 hours.
        assert_eq!(clamp_request_timeout_s(0), MIN_REQUEST_TIMEOUT_S);
        assert_eq!(clamp_request_timeout_s(120), 120);
        assert_eq!(clamp_request_timeout_s(999), 999);
        assert_eq!(clamp_request_timeout_s(3600), 3600);
        assert_eq!(
            clamp_request_timeout_s(MAX_REQUEST_TIMEOUT_S),
            MAX_REQUEST_TIMEOUT_S
        );
        assert_eq!(clamp_request_timeout_s(999_999), MAX_REQUEST_TIMEOUT_S);

        // TOML round-trip keeps high values (no hidden save-time 64 cap).
        let mut c = Config::default();
        c.llm.max_tool_iterations = 999;
        c.llm.request_timeout_s = 3600;
        let text = toml::to_string(&c).expect("serialize config");
        let back: Config = toml::from_str(&text).expect("deserialize config");
        assert_eq!(back.llm.max_tool_iterations, 999);
        assert_eq!(back.llm.request_timeout_s, 3600);
    }
}
