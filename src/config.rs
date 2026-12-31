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
    /// v0.25 global hold-to-type dictation (speech-to-text into the focused app).
    pub dictation: DictationConfig,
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
            dictation: DictationConfig::default(),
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
        let mut config = if file.exists() {
            Self::load(paths)?
        } else {
            let cfg = Self::default();
            cfg.save(paths)?;
            cfg
        };
        config.migrate(paths);
        Ok(config)
    }

    /// One-time, non-destructive migrations of configs written by older
    /// versions. Each migration writes at most once and only touches its own
    /// key, so user choices are never overwritten afterwards.
    pub fn migrate(&mut self, paths: &AppPaths) {
        // v0.14: introduce `voice.tts_order` (default edge,google,piper).
        // `None` marks a pre-v0.14 config; the effective default respects a
        // user who had pinned a local Piper-only voice.
        if self.voice.tts_order.is_none() {
            let chain = self.voice.effective_tts_order();
            self.voice.set_tts_order_chain(&chain);
            if let Err(e) = self.save(paths) {
                eprintln!("xyrion: gagal menyimpan migrasi voice.tts_order: {e}");
            }
        }
        // v0.15: normalize the Live brain block (clamps + rejects thinking
        // levels that would silently disable tool calling).
        if !self.llm.live.enabled && self.llm.live.brain == "live" {
            self.llm.live.brain = "auto".into();
        }
        // v0.18: compact mode removed; the dashboard is the default window at
        // launch and themes are presets. Legacy configs still contain
        // `window_mode` / lack `theme_preset`; detect that once (the next save
        // drops the legacy key), reset the old `start_hidden=true` default so
        // the dashboard appears, and clear the old cyan accent default so the
        // preset's accent shows. User-set values are preserved from then on.
        let raw = fs::read_to_string(paths.config_file()).unwrap_or_default();
        let legacy_v018 = raw.contains("window_mode") || !raw.contains("theme_preset");
        let mut v018_changed = false;
        if legacy_v018 {
            if self.ui.start_hidden {
                self.ui.start_hidden = false;
            }
            if self.ui.accent.trim().eq_ignore_ascii_case("#22d3ee") {
                self.ui.accent.clear();
            }
            v018_changed = true;
        }
        let preset = self.ui.theme_preset.trim().to_ascii_lowercase();
        let preset = match preset.as_str() {
            "dark_glass" | "neon" | "ungu" => preset,
            _ => {
                v018_changed = true;
                "dark_glass".into()
            }
        };
        if v018_changed {
            self.ui.theme_preset = preset;
            if let Err(e) = self.save(paths) {
                eprintln!("xyrion: gagal menyimpan migrasi v0.18 (tema/start_hidden): {e}");
            }
        }
        // v0.19: wake verification was removed. Old configs still carry
        // `wake_verify*` keys; saving once drops them (serde ignores unknown
        // keys on load, so this is backward-compatible and non-destructive).
        if raw.contains("wake_verify") {
            if let Err(e) = self.save(paths) {
                eprintln!("xyrion: gagal menyimpan migrasi v0.19 (hapus wake_verify): {e}");
            }
        }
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
    /// Accent override (`#rrggbb`); empty/"auto" follows the theme preset.
    pub accent: String,
    /// v0.18 visual theme preset: "dark_glass" (default) | "neon" | "ungu".
    pub theme_preset: String,
    pub intensity: f32,
    pub always_on_top: bool,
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
            accent: String::new(),
            theme_preset: "dark_glass".into(),
            intensity: 1.0,
            always_on_top: true,
            tray_enabled: true,
            close_to_tray: true,
            minimize_to_tray: true,
            start_hidden: false,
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
    /// v0.15 Gemini Live conversational brain (`[llm.live]`).
    pub live: LiveConfig,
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
            live: LiveConfig::default(),
            max_tool_iterations: DEFAULT_TOOL_ITERATIONS,
            history_limit: 30,
            request_timeout_s: DEFAULT_REQUEST_TIMEOUT_S,
        }
    }
}

/// v0.15: Gemini Live API as the primary conversational brain.
///
/// Conversation turns (voice + typed chat) are handled by a native-audio Live
/// session; background jobs, memory extraction and skill maintenance keep using
/// the HTTP `LlmProfile` (they need structured text output, not speech).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveConfig {
    pub enabled: bool,
    /// Which brain handles a conversational turn: "auto" (Live, fall back to
    /// the HTTP profile on failure), "live" (Live only) or "api" (HTTP only).
    pub brain: String,
    /// Live model id without the `models/` prefix.
    pub model: String,
    /// Prebuilt voice name, e.g. "id-id-assistant-1". See `GET /v1beta/voices`.
    pub voice: String,
    /// BCP-47 locale for the voice accent ("" = model default). Lives in
    /// `speech_config.language_code` — putting it under `generation_config`
    /// makes the server close the socket with 1007.
    pub language_code: String,
    /// API key override. Empty = use `voice.stt_gemini_api_key`, then
    /// GEMINI_API_KEY / GOOGLE_API_KEY.
    pub api_key: String,
    /// Thinking level: "" (default, best tool calling) or "minimal".
    /// LOW/MEDIUM/HIGH disable synchronous tool calls (measured: 0/3 actions
    /// called), so they are rejected by normalization.
    pub thinking_level: String,
    /// Tool exposure: "all" (builtin + skills + MCP, default) or "core".
    pub tools: String,
    /// Truncate tool/parameter descriptions to this many chars (0 = keep full).
    /// Measured 68.8 KB -> 53.4 KB of schema JSON with no accuracy loss.
    pub tool_desc_chars: usize,
    /// Close the warm session after this many seconds of idleness. Must stay
    /// below the server's 120 s client-inactivity timeout.
    pub idle_close_s: u64,
    /// While a tool call is pending (slow tool, user prompt), stream 100 ms of
    /// silence this often so the session is not closed for inactivity.
    pub keepalive_s: u64,
    /// Context window compression target (tokens). Audio costs ~25 tokens/s
    /// and every turn is billed for the whole window, so keep it small.
    pub context_tokens: u32,
    /// Conversation turns seeded from the DB when a cold session starts.
    pub history_turns: usize,
    /// On a Live failure before any audio played, answer the same turn through
    /// the HTTP profile instead of dropping it.
    pub fallback_same_turn: bool,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            brain: "auto".into(),
            model: "gemini-4-live".into(),
            voice: "id-id-assistant-1".into(),
            language_code: String::new(),
            api_key: String::new(),
            thinking_level: String::new(),
            tools: "all".into(),
            // 600 (was 150): at 150 chars the layar/overlay descriptions lost
            // their anchor/find/move_cursor semantics entirely, and the Live
            // model guessed raw coordinates. Token cost stays modest.
            tool_desc_chars: 600,
            idle_close_s: 90,
            keepalive_s: 30,
            context_tokens: 24_000,
            history_turns: 12,
            fallback_same_turn: true,
        }
    }
}

/// Bounds for `LiveConfig` normalization (shared by Settings/doctor/tests).
pub const LIVE_IDLE_CLOSE_MIN_S: u64 = 30;
pub const LIVE_IDLE_CLOSE_MAX_S: u64 = 110;
pub const LIVE_KEEPALIVE_MIN_S: u64 = 15;
pub const LIVE_KEEPALIVE_MAX_S: u64 = 60;
pub const LIVE_TOOL_DESC_MIN_CHARS: usize = 0;
pub const LIVE_TOOL_DESC_MAX_CHARS: usize = 2000;
pub const LIVE_CONTEXT_MIN_TOKENS: u32 = 8_000;
pub const LIVE_CONTEXT_MAX_TOKENS: u32 = 100_000;

impl LiveConfig {
    /// Normalize to values the Live API accepts. Returns warnings to show in
    /// Settings (empty when everything was already valid).
    pub fn normalized(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();
        self.brain = match self.brain.trim().to_ascii_lowercase().as_str() {
            "live" => "live".into(),
            "api" => "api".into(),
            _ => "auto".into(),
        };
        self.model = self.model.trim().to_string();
        if self.model.is_empty() {
            self.model = "gemini-4-live".into();
        }
        self.voice = self.voice.trim().to_string();
        if self.voice.is_empty() {
            self.voice = "id-id-assistant-1".into();
        }
        self.language_code = self.language_code.trim().to_string();
        self.api_key = self.api_key.trim().to_string();
        let level = self.thinking_level.trim().to_ascii_lowercase();
        self.thinking_level = match level.as_str() {
            "" | "default" => String::new(),
            "minimal" => "minimal".into(),
            // LOW/MEDIUM/HIGH silently disable tool calling; refuse them.
            "low" | "medium" | "high" => {
                warnings.push(format!(
                    "thinking_level '{level}' mematikan tool calling di Live; dipakai default."
                ));
                String::new()
            }
            other => {
                warnings.push(format!(
                    "thinking_level '{other}' tidak dikenal; dipakai default."
                ));
                String::new()
            }
        };
        self.tools = match self.tools.trim().to_ascii_lowercase().as_str() {
            "core" => "core".into(),
            _ => "all".into(),
        };
        // Configs persisted by the v0.15 migration carry the old 150 default;
        // bump that exact legacy value once. (No settings UI exposes this
        // knob, so 150 can only be the old default, never a deliberate pick.)
        if self.tool_desc_chars == 150 {
            self.tool_desc_chars = 600;
        }
        let desc = self
            .tool_desc_chars
            .clamp(LIVE_TOOL_DESC_MIN_CHARS, LIVE_TOOL_DESC_MAX_CHARS);
        if desc != self.tool_desc_chars {
            self.tool_desc_chars = desc;
        }
        let idle = self
            .idle_close_s
            .clamp(LIVE_IDLE_CLOSE_MIN_S, LIVE_IDLE_CLOSE_MAX_S);
        if idle != self.idle_close_s {
            warnings.push(format!(
                "idle_close_s harus {}–{} detik (batas idle server 120 s); disesuaikan.",
                LIVE_IDLE_CLOSE_MIN_S, LIVE_IDLE_CLOSE_MAX_S
            ));
            self.idle_close_s = idle;
        }
        let keep = self
            .keepalive_s
            .clamp(LIVE_KEEPALIVE_MIN_S, LIVE_KEEPALIVE_MAX_S);
        if keep != self.keepalive_s {
            self.keepalive_s = keep;
        }
        let ctx = self
            .context_tokens
            .clamp(LIVE_CONTEXT_MIN_TOKENS, LIVE_CONTEXT_MAX_TOKENS);
        if ctx != self.context_tokens {
            self.context_tokens = ctx;
        }
        self.history_turns = self.history_turns.min(40);
        warnings
    }

    /// Resolve the Live API key: explicit override, then the Gemini STT key,
    /// then the documented environment variables.
    pub fn resolved_api_key(&self, voice: &VoiceConfig) -> String {
        if !self.api_key.trim().is_empty() {
            return self.api_key.trim().to_string();
        }
        if !voice.stt_gemini_api_key.trim().is_empty() {
            return voice.stt_gemini_api_key.trim().to_string();
        }
        for name in ["GEMINI_API_KEY", "GOOGLE_API_KEY"] {
            if let Ok(v) = std::env::var(name) {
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
    /// Global hold-to-talk key combo (join key names with '+'; empty = off).
    /// Default `lctrl+lalt`; read at startup by the built-in global listener.
    pub hold_keys: String,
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
            hold_keys: "lctrl+lalt".into(),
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
    /// v0.14 ordered TTS provider chain, first = primary. Values: `edge`,
    /// `google`, `piper`. `None` on configs written before v0.14 triggers a
    /// one-time migration to the effective default (see `effective_tts_order`).
    ///
    /// The field-level `#[serde(default)]` is load-bearing: `VoiceConfig` has a
    /// container-level `#[serde(default)]`, so without it a missing key would
    /// inherit `VoiceConfig::default().tts_order` (= `Some(DEFAULT_TTS_ORDER)`)
    /// and the migration could never tell a fresh config from a pre-v0.14 one —
    /// which silently broke the "keep a pinned local Piper voice local" promise.
    #[serde(default)]
    pub tts_order: Option<String>,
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
            tts_order: Some(DEFAULT_TTS_ORDER.into()),
            language_voices: BTreeMap::new(),
        }
    }
}

/// v0.14 default TTS provider chain: Edge (best quality) → Google Translate
/// (free, no key) → local Piper.
pub const DEFAULT_TTS_ORDER: &str = "edge,google,piper";

/// v0.14: one TTS provider in the ordered fallback chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TtsProvider {
    Edge,
    Google,
    Piper,
}

impl TtsProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            TtsProvider::Edge => "edge",
            TtsProvider::Google => "google",
            TtsProvider::Piper => "piper",
        }
    }
}

/// Parse a `voice.tts_order` string into providers, dropping unknown values and
/// duplicates while preserving order. Empty result means "no explicit order".
pub fn parse_tts_order(raw: &str) -> Vec<TtsProvider> {
    let mut out: Vec<TtsProvider> = Vec::new();
    for part in raw.split(',') {
        let normalized = part.trim().to_ascii_lowercase();
        let provider = match normalized.as_str() {
            "edge" | "edge-tts" | "edge_tts" => TtsProvider::Edge,
            "google" | "google-translate" | "gtranslate" => TtsProvider::Google,
            "piper" | "local" => TtsProvider::Piper,
            _ => continue,
        };
        if !out.contains(&provider) {
            out.push(provider);
        }
    }
    out
}

impl VoiceConfig {
    /// Resolve the effective TTS chain for this config.
    ///
    /// * Explicit `tts_order` wins (unknown values dropped); if it parses to
    ///   nothing the default is used.
    /// * `None` (config written before v0.14) → default chain, except a user
    ///   who had clearly pinned a local Piper voice and no online provider gets
    ///   `piper` only (no surprise network calls after upgrading).
    pub fn effective_tts_order(&self) -> Vec<TtsProvider> {
        if let Some(raw) = self.tts_order.as_deref() {
            let parsed = parse_tts_order(raw);
            if !parsed.is_empty() {
                return parsed;
            }
        }
        if self.tts_order.is_none() {
            let default_voice = self.default_voice.trim().to_ascii_lowercase();
            let piper_only = default_voice.starts_with("piper:")
                || (default_voice.is_empty() && !self.tts_model.trim().is_empty());
            let has_online = self.language_voices.values().any(|v| {
                let v = v.trim().to_ascii_lowercase();
                v.starts_with("edge:") || v.starts_with("google:")
            });
            if piper_only && !has_online {
                return vec![TtsProvider::Piper];
            }
        }
        parse_tts_order(DEFAULT_TTS_ORDER)
    }

    /// Serialize an ordered chain back into the config string form.
    pub fn set_tts_order_chain(&mut self, chain: &[TtsProvider]) {
        if chain.is_empty() {
            self.tts_order = Some(DEFAULT_TTS_ORDER.into());
            return;
        }
        let mut parts: Vec<&str> = Vec::new();
        for p in chain {
            if !parts.contains(&p.as_str()) {
                parts.push(p.as_str());
            }
        }
        self.tts_order = Some(parts.join(","));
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
/// v0.25 dictation: global hotkey opens a Gemini Live streaming transcription
/// session and types the result into the focused window via ydotool.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DictationConfig {
    pub enabled: bool,
    /// Global toggle key combo (join names with '+'; empty = off). Default
    /// `lalt+lsuper` (niri: Alt+Mod).
    pub keys: String,
    /// Safety cap on one dictation session (seconds).
    pub max_seconds: u64,
    /// Recognize standard spoken edit commands (`hapus kata`, `baris baru`, ...).
    pub voice_commands: bool,
    /// Trigger word for custom commands (default `ketik`).
    pub trigger: String,
    /// Custom commands: say `<trigger> <name>` to type `text` instead.
    pub commands: Vec<DictationCommand>,
}

impl Default for DictationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            keys: "lalt+lsuper".into(),
            max_seconds: 300,
            voice_commands: true,
            trigger: "ketik".into(),
            commands: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DictationCommand {
    /// Spoken name after the trigger, e.g. "email kantor".
    pub name: String,
    /// Fixed text typed when the command is recognized (may contain newlines).
    pub text: String,
}

impl DictationConfig {
    /// Trim, lowercase, dedupe and bound the dictation config. Returns warnings.
    pub fn normalized(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();
        self.keys = self.keys.trim().to_ascii_lowercase();
        self.max_seconds = self.max_seconds.clamp(10, 3600);
        self.trigger = self
            .trigger
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if self.trigger.is_empty() {
            self.trigger = "ketik".into();
        }
        let mut seen: Vec<String> = Vec::new();
        let mut commands: Vec<DictationCommand> = Vec::new();
        for c in &self.commands {
            let name = c
                .name
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            if name.is_empty() || c.text.is_empty() {
                continue;
            }
            if seen.iter().any(|s| s == &name) {
                warnings.push(format!("perintah kustom ganda diabaikan: {name}"));
                continue;
            }
            seen.push(name.clone());
            commands.push(DictationCommand {
                name,
                text: c.text.clone(),
            });
            if commands.len() >= 500 {
                break;
            }
        }
        self.commands = commands;
        warnings
    }

    /// Custom vocabulary additions for Gemini Live so the trigger + command
    /// names are recognized correctly.
    pub fn vocabulary_additions(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.trigger.trim().is_empty() {
            return out;
        }
        out.push(self.trigger.clone());
        for c in &self.commands {
            if !c.name.trim().is_empty() {
                out.push(format!("{} {}", self.trigger, c.name));
            }
        }
        out
    }
}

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
    fn v018_migration_resets_legacy_window_and_theme_once() {
        let root =
            std::env::temp_dir().join(format!("xyrion-cfg-v018-{}", uuid::Uuid::new_v4().simple()));
        let paths = AppPaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            socket_path: root.join("x.sock"),
        };
        paths.ensure_dirs().unwrap();
        // Legacy config: window_mode (removed in v0.18), old start_hidden=true
        // default, old cyan accent default, no theme_preset.
        let legacy = "[ui]\nwindow_mode = \"orb\"\nstart_hidden = true\naccent = \"#22d3ee\"\n";
        fs::write(paths.config_file(), legacy).unwrap();
        let cfg = Config::ensure(&paths).expect("ensure");
        assert_eq!(cfg.ui.theme_preset, "dark_glass");
        assert!(cfg.ui.accent.is_empty(), "accent lama dibersihkan");
        assert!(!cfg.ui.start_hidden, "dashboard tampil di launch");
        let on_disk = fs::read_to_string(paths.config_file()).unwrap();
        assert!(
            !on_disk.contains("window_mode"),
            "kunci legacy hilang: {on_disk}"
        );
        assert!(on_disk.contains("theme_preset"));

        // A user who explicitly re-enables start_hidden keeps it on next launch.
        let mut cfg = cfg;
        cfg.ui.start_hidden = true;
        cfg.ui.theme_preset = "neon".into();
        cfg.save(&paths).unwrap();
        let cfg2 = Config::ensure(&paths).expect("ensure2");
        assert!(
            cfg2.ui.start_hidden,
            "pilihan user dihormati setelah migrasi"
        );
        assert_eq!(cfg2.ui.theme_preset, "neon");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn v019_migration_removes_removed_wake_verify_keys() {
        let root =
            std::env::temp_dir().join(format!("xyrion-cfg-v019-{}", uuid::Uuid::new_v4().simple()));
        let paths = AppPaths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            socket_path: root.join("x.sock"),
        };
        paths.ensure_dirs().unwrap();
        let legacy = "[audio]\nwake_phrase = \"Hei Xyrion\"\nwake_verify = \"strict\"\nwake_verify_model = \"base\"\nwake_verify_threshold = 0.5\n[voice]\nwake_verify_cloud = \"always\"\n";
        fs::write(paths.config_file(), legacy).unwrap();
        let cfg = Config::ensure(&paths).expect("ensure");
        assert_eq!(cfg.audio.wake_phrase, "Hei Xyrion");
        let on_disk = fs::read_to_string(paths.config_file()).unwrap();
        assert!(
            !on_disk.contains("wake_verify"),
            "kunci wake_verify lama harus hilang: {on_disk}"
        );
        assert!(on_disk.contains("wake_phrase"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn llm_limit_clamps_allow_high_values_and_keep_defaults() {
        let d = LlmConfig::default();
        assert_eq!(d.max_tool_iterations, DEFAULT_TOOL_ITERATIONS);
        assert_eq!(d.request_timeout_s, DEFAULT_REQUEST_TIMEOUT_S);

        // Cloud STT / trained wake defaults.
        let v = VoiceConfig::default();
        assert_eq!(v.stt_provider, "groq");
        assert_eq!(v.stt_live, "auto");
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

    #[test]
    fn dictation_config_defaults_roundtrip_and_normalizes() {
        let d = DictationConfig::default();
        assert!(d.enabled);
        assert_eq!(d.keys, "lalt+lsuper");
        assert_eq!(d.trigger, "ketik");
        assert!(d.voice_commands);
        assert!(d.commands.is_empty());

        let mut c = Config::default();
        c.dictation.commands = vec![
            DictationCommand {
                name: "  Email   Kantor ".into(),
                text: "a@b.id".into(),
            },
            DictationCommand {
                name: "email kantor".into(),
                text: "dup".into(),
            },
            DictationCommand {
                name: "".into(),
                text: "x".into(),
            },
            DictationCommand {
                name: "kosong".into(),
                text: "".into(),
            },
        ];
        c.dictation.trigger = "  Ketik  ".into();
        c.dictation.keys = " LALT+LSUPER ".into();
        c.dictation.max_seconds = 5;
        let warn = c.dictation.normalized();
        assert_eq!(c.dictation.trigger, "ketik");
        assert_eq!(c.dictation.keys, "lalt+lsuper");
        assert_eq!(c.dictation.max_seconds, 10);
        assert_eq!(c.dictation.commands.len(), 1);
        assert_eq!(c.dictation.commands[0].name, "email kantor");
        assert!(c.dictation.commands[0].text == "a@b.id");
        assert!(!warn.is_empty());
        assert!(c
            .dictation
            .vocabulary_additions()
            .contains(&"ketik email kantor".to_string()));

        let text = toml::to_string(&c).expect("serialize");
        let back: Config = toml::from_str(&text).expect("deserialize");
        assert_eq!(back.dictation, c.dictation);
    }
}
