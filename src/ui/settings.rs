//! Settings tab: edits a local draft of [`Config`], validates on save and
//! writes `config.toml` through `Config::save`. Nothing is overwritten while
//! editing; the draft is only refreshed by "Reload from disk" or "Reset".

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use eframe::egui::{
    self, Align, CornerRadius, Frame, Label, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, TextWrapMode, Ui, Vec2,
};

use crate::config::{
    Config, LlmProfile, McpServerConfig, PermissionMode, TtsProvider, VoiceConfig,
    LIVE_IDLE_CLOSE_MAX_S, LIVE_IDLE_CLOSE_MIN_S,
};
use crate::live::session::{LiveSession, LiveSessionConfig};
use crate::state::{with_shared, BackendMsg, VoiceOption};

use super::{theme, wake_train, widgets, Ctx};

pub struct SettingsUi {
    pub draft: Config,
    pub dirty: bool,
    /// Per-profile "show API key" toggles.
    pub show_key: Vec<bool>,
    /// Text buffers mirroring `draft.mcp.servers[i].args` (space-separated).
    pub mcp_args: Vec<String>,
    /// Text buffers mirroring `draft.mcp.servers[i].allowlist` (comma-separated).
    pub mcp_allow: Vec<String>,
    /// Rows mirroring `draft.voice.language_voices` as (language code, voice id).
    pub language_voices: Vec<(String, String)>,
    /// Text buffer mirroring `draft.workspace.sensitive_paths` (one per line).
    pub sensitive_paths: String,
    /// Text buffer mirroring `draft.voice.stt_vocabulary` (comma/newline separated).
    pub stt_vocab_text: String,
    /// Per-key "show" toggles for cloud STT keys.
    pub show_gemini_key: bool,
    pub show_groq_key: bool,
    /// "Show" toggle for the Live API key override (masked field).
    pub show_live_key: bool,
    /// Live "Test connection" is in flight (drives the spinner + disabled button).
    pub brain_testing: bool,
    /// Shared with the background Live probe so a completion is noticed
    /// without blocking the UI thread (and double-clicks are refused).
    pub brain_test_running: Arc<AtomicBool>,
    /// Wake-word training: phrase input (seeded once from the saved model
    /// phrase or "Hei Xyrion"; never reset while the user is typing).
    pub wake_train_phrase: String,
    /// Wake-word training: include synthetic TTS samples (default on).
    pub wake_train_synthetic: bool,
    /// Wake-word training: inline "delete model?" confirmation is armed.
    pub wake_train_confirm_delete: bool,
    /// Wake-word training: inline "phrase can't be empty" validation error.
    pub wake_train_phrase_error: bool,
    /// Wake-word training: phrase has been seeded on the first render.
    pub wake_train_phrase_init: bool,
    /// Wake-word training: the user edited the phrase field (stop auto-follow).
    pub wake_train_phrase_user_edited: bool,
    /// `trained_at` of the last training result already mirrored into the
    /// draft's wake phrase (avoids clobbering a later manual edit every frame).
    pub wake_train_phrase_synced: String,
    pub error: Option<String>,
    /// Latest transient notice: (text, is_error, timestamp).
    pub notice: Option<(String, bool, Instant)>,
    pub confirm_reset: bool,
}

impl SettingsUi {
    pub fn new(cfg: &Config) -> Self {
        let mut s = Self {
            draft: cfg.clone(),
            dirty: false,
            show_key: vec![false; cfg.llm.profiles.len()],
            mcp_args: Vec::new(),
            mcp_allow: Vec::new(),
            language_voices: Vec::new(),
            sensitive_paths: String::new(),
            stt_vocab_text: String::new(),
            show_gemini_key: false,
            show_groq_key: false,
            show_live_key: false,
            brain_testing: false,
            brain_test_running: Arc::new(AtomicBool::new(false)),
            wake_train_phrase: String::new(),
            wake_train_synthetic: true,
            wake_train_confirm_delete: false,
            wake_train_phrase_error: false,
            wake_train_phrase_init: false,
            wake_train_phrase_user_edited: false,
            wake_train_phrase_synced: String::new(),
            error: None,
            notice: None,
            confirm_reset: false,
        };
        s.sync_aux();
        s
    }

    /// Refresh text buffers from the draft (after load / reset).
    pub fn sync_aux(&mut self) {
        self.sensitive_paths = self.draft.workspace.sensitive_paths.join("\n");
        self.stt_vocab_text = self.draft.voice.stt_vocabulary.join(", ");
        self.mcp_args = self
            .draft
            .mcp
            .servers
            .iter()
            .map(|s| s.args.join(" "))
            .collect();
        self.mcp_allow = self
            .draft
            .mcp
            .servers
            .iter()
            .map(|s| s.allowlist.join(", "))
            .collect();
        self.language_voices = self
            .draft
            .voice
            .language_voices
            .iter()
            .map(|(lang, voice)| (lang.clone(), voice.clone()))
            .collect();
        self.show_key = vec![false; self.draft.llm.profiles.len()];
        // Transient wake-training prompts do not survive a reload/reset; the
        // phrase text stays as the user left it, while the synthetic-negatives
        // toggle follows the saved `audio.wake_synthetic_neg` default
        // (true out of the box).
        self.wake_train_confirm_delete = false;
        self.wake_train_phrase_error = false;
        self.wake_train_synthetic = self.draft.audio.wake_synthetic_neg;
    }

    fn ensure_aux(&mut self) {
        let servers = self.draft.mcp.servers.len();
        while self.mcp_args.len() < servers {
            self.mcp_args.push("mcp".into());
        }
        self.mcp_args.truncate(servers);
        while self.mcp_allow.len() < servers {
            self.mcp_allow.push(String::new());
        }
        self.mcp_allow.truncate(servers);
        let profiles = self.draft.llm.profiles.len();
        while self.show_key.len() < profiles {
            self.show_key.push(false);
        }
        self.show_key.truncate(profiles);
    }

    /// Copy the text buffers (paths / MCP args / allowlists) into the draft.
    fn write_back(&mut self) {
        self.ensure_aux();
        self.draft.workspace.sensitive_paths = self
            .sensitive_paths
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect();
        self.draft.voice.stt_vocabulary = self
            .stt_vocab_text
            .split(['\n', ',', ';'])
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(String::from)
            .collect();
        let args = self.mcp_args.clone();
        let allow = self.mcp_allow.clone();
        for (i, server) in self.draft.mcp.servers.iter_mut().enumerate() {
            server.args = args
                .get(i)
                .map(|s| s.split_whitespace().map(String::from).collect())
                .unwrap_or_default();
            server.allowlist = allow
                .get(i)
                .map(|s| {
                    s.split(',')
                        .map(str::trim)
                        .filter(|x| !x.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
        }
        let mut lang_voices: BTreeMap<String, String> = BTreeMap::new();
        for (lang, voice) in &self.language_voices {
            let code = lang.trim();
            if !code.is_empty() {
                lang_voices.insert(code.to_string(), voice.trim().to_string());
            }
        }
        self.draft.voice.language_voices = lang_voices;
    }

    /// Clamp and repair the draft so what gets saved is always sane.
    fn normalize(&mut self) {
        self.write_back();
        let d = &mut self.draft;
        d.ui.intensity = d.ui.intensity.clamp(0.3, 2.0);
        d.ui.theme_preset = theme::normalize_preset(&d.ui.theme_preset).to_string();
        d.ui.accent = d.ui.accent.trim().to_string();
        d.screen.max_width = d.screen.max_width.clamp(640, 2560);
        d.screen.jpeg_quality = d.screen.jpeg_quality.clamp(40, 95);
        d.screen.hide_overlay_ms = d.screen.hide_overlay_ms.clamp(150, 1500);
        d.documents.max_pages = d.documents.max_pages.clamp(1, 256);
        d.documents.render_width = d.documents.render_width.clamp(640, 2560);
        d.documents.cache_ttl_days = d.documents.cache_ttl_days.clamp(1, 365);
        d.documents.cache_max_mb = d.documents.cache_max_mb.clamp(16, 8192);
        if d.ui.language != "auto" && d.ui.language != "en" && d.ui.language != "id" {
            d.ui.language = "auto".into();
        }
        if d.ui.orb_preset != "plasma"
            && d.ui.orb_preset != "reactor"
            && d.ui.orb_preset != "particles"
        {
            d.ui.orb_preset = "plasma".into();
        }
        if d.llm.profiles.is_empty() {
            d.llm.profiles.push(LlmProfile::default());
        }
        // Drop blank duplicate profile names; keep at least one valid name.
        let mut seen: Vec<String> = Vec::new();
        for p in d.llm.profiles.iter_mut() {
            let mut name = p.name.trim().to_string();
            if name.is_empty() {
                name = "profile".into();
            }
            let base = name.clone();
            let mut n = 2;
            while seen.contains(&name) {
                name = format!("{base}-{n}");
                n += 1;
            }
            p.name = name.clone();
            seen.push(name);
        }
        if !d
            .llm
            .profiles
            .iter()
            .any(|p| p.name == d.llm.active_profile)
        {
            d.llm.active_profile = d.llm.profiles[0].name.clone();
        }
        // Shared with the worker/LLM client: typed values such as 999
        // iterations or 3600 s timeout are kept as-is up to the generous caps.
        d.llm.max_tool_iterations = crate::config::clamp_tool_iterations(d.llm.max_tool_iterations);
        if d.llm.history_limit > 500 {
            d.llm.history_limit = 500;
        }
        d.llm.request_timeout_s = crate::config::clamp_request_timeout_s(d.llm.request_timeout_s);
        for p in d.llm.profiles.iter_mut() {
            p.temperature = p.temperature.clamp(0.0, 2.0);
            p.max_tokens = p.max_tokens.clamp(1, 131_072);
            p.context_window = p.context_window.min(10_000_000);
            p.reasoning_effort = p.reasoning_effort.trim().to_ascii_lowercase();
            if p.reasoning_effort == "auto" {
                p.reasoning_effort.clear();
            }
        }
        // v0.15 Live brain: clamp/reject values the Live API refuses (brain
        // name, thinking level, idle timeout, ...). The returned warnings are
        // informational only — the draft is already repaired in place.
        let _live_warnings = d.llm.live.normalized();
        d.voice.tts_speed = d.voice.tts_speed.clamp(0.25, 4.0);
        d.voice.volume = d.voice.volume.clamp(0.0, 1.0);
        d.voice.default_voice = d.voice.default_voice.trim().to_string();
        // v0.14 TTS provider chain: a config written before v0.14 has no
        // `tts_order`; persist the effective default so the UI combos always
        // have a concrete chain to edit. An explicit but unparseable value is
        // repaired to the default chain too (never saved as garbage).
        let chain_present = d
            .voice
            .tts_order
            .as_deref()
            .map(|raw| !crate::config::parse_tts_order(raw).is_empty())
            .unwrap_or(false);
        if !chain_present {
            let chain = d.voice.effective_tts_order();
            d.voice.set_tts_order_chain(&chain);
        }
        // Cloud STT / wake engine normalization (mirrors voice.rs).
        d.voice.stt_provider = match d.voice.stt_provider.trim().to_ascii_lowercase().as_str() {
            "gemini" => "gemini".into(),
            "groq" => "groq".into(),
            "local" => "local".into(),
            _ => "auto".into(),
        };
        // v0.13 Gemini Live streaming: auto = on when a Gemini key is present,
        // anything unknown falls back to auto so Live never gets stuck on.
        d.voice.stt_live = match d.voice.stt_live.trim().to_ascii_lowercase().as_str() {
            "on" => "on".into(),
            "off" => "off".into(),
            _ => "auto".into(),
        };
        // Cloud wake verification: cloud-first ("always", default) or local
        // only ("off"). The legacy "auto" behaved exactly like "always" in
        // worker dispatch, so it (and any unknown/blank value) normalizes to
        // "always" — behavior-preserving.
        d.voice.wake_verify_cloud = match d
            .voice
            .wake_verify_cloud
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "off" => "off".into(),
            _ => "always".into(),
        };
        d.voice.stt_gemini_api_key = d.voice.stt_gemini_api_key.trim().to_string();
        d.voice.stt_groq_api_key = d.voice.stt_groq_api_key.trim().to_string();
        d.voice.stt_gemini_model = d.voice.stt_gemini_model.trim().to_string();
        d.voice.stt_groq_model = d.voice.stt_groq_model.trim().to_string();
        // Dedupe vocab preserving order; cap at Gemini's 1000-term limit.
        let mut seen_vocab: Vec<String> = Vec::new();
        for term in d.voice.stt_vocabulary.iter() {
            let t = term.trim();
            if !t.is_empty() && !seen_vocab.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                seen_vocab.push(t.to_string());
            }
            if seen_vocab.len() >= 1000 {
                break;
            }
        }
        d.voice.stt_vocabulary = seen_vocab;
        d.audio.wake_engine = wake_train::normalize_wake_engine(&d.audio.wake_engine).to_string();
        // Post-wake phrase verification mode: strict (recommended default),
        // lenient or off; anything unknown (or blank) falls back to strict.
        d.audio.wake_verify = match d.audio.wake_verify.trim().to_ascii_lowercase().as_str() {
            "lenient" => "lenient".into(),
            "off" => "off".into(),
            _ => "strict".into(),
        };
        d.audio.wake_kws_threshold = if d.audio.wake_kws_threshold.is_finite() {
            d.audio.wake_kws_threshold.clamp(0.05, 0.8)
        } else {
            0.20
        };
        d.audio.wake_kws_model_dir = d.audio.wake_kws_model_dir.trim().to_string();
        d.updates.check_interval_hours = d.updates.check_interval_hours.clamp(1, 720);
        if !matches!(
            d.updates.channel.as_str(),
            "stable" | "rc" | "beta" | "alpha" | "nightly"
        ) {
            d.updates.channel = "stable".into();
        }
        d.voice.stt_language = match d.voice.stt_language.as_str() {
            "id" | "en" => d.voice.stt_language.clone(),
            _ => "auto".into(),
        };
        d.audio.vad_threshold = d.audio.vad_threshold.clamp(0.001, 0.5);
        d.audio.wake_threshold = d.audio.wake_threshold.clamp(0.0, 1.0);
        d.audio.max_record_ms = d.audio.max_record_ms.clamp(1000, 120_000);
        d.audio.silence_ms = d.audio.silence_ms.clamp(100, 10_000);
        if d.workspace.root.trim().is_empty() {
            d.workspace.root = "~".into();
        }
        if d.workspace.bash_timeout_s == 0 {
            d.workspace.bash_timeout_s = 1;
        }
        if d.workspace.max_output_chars < 100 {
            d.workspace.max_output_chars = 100;
        }
        if d.skills.timeout_s == 0 {
            d.skills.timeout_s = 1;
        }
        // Scheduled jobs: poll interval is bounded to 50–5000 ms (the worker
        // polls at this cadence), ask timeout 0–86400 s (0 = wait forever),
        // history 0–5000 rows (0 = unlimited), inbox 20–2000 rows, and the
        // catch-up policy is exactly "once" or "skip".
        d.jobs.poll_interval_ms = d.jobs.poll_interval_ms.clamp(50, 5_000);
        d.jobs.ask_timeout_s = d.jobs.ask_timeout_s.clamp(0, 86_400);
        d.jobs.history_limit = d.jobs.history_limit.min(5_000);
        d.jobs.inbox_limit = d.jobs.inbox_limit.clamp(20, 2_000);
        d.jobs.catch_up = if d.jobs.catch_up.trim().eq_ignore_ascii_case("skip") {
            "skip".into()
        } else {
            "once".into()
        };
        if d.memory.max_prompt_facts > 1000 {
            d.memory.max_prompt_facts = 1000;
        }
    }
}

// ─────────────────────────────── helpers ─────────────────────────────────────

fn text_field(
    ui: &mut Ui,
    theme: &theme::Theme,
    value: &mut String,
    hint: &str,
    width: f32,
) -> egui::Response {
    ui.add(
        TextEdit::singleline(value)
            .hint_text(RichText::new(hint).size(12.0).color(theme.faint))
            .desired_width(width)
            .font(egui::FontId::new(13.0, egui::FontFamily::Proportional))
            .margin(Margin::symmetric(9, 6))
            .text_color(theme.text),
    )
}

fn check(ui: &mut Ui, theme: &theme::Theme, value: &mut bool, label: &str) -> egui::Response {
    ui.checkbox(value, RichText::new(label).size(12.5).color(theme.text))
}

fn subhead(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        let (bar, _) = ui.allocate_exact_size(Vec2::new(2.0, 12.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), theme.accent);
        ui.add_space(2.0);
        ui.label(
            RichText::new(text)
                .size(11.5)
                .strong()
                .color(theme.accent_bright)
                .extra_letter_spacing(0.6),
        );
    });
    ui.add_space(3.0);
}

fn hint_text(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.add(
        Label::new(RichText::new(text).size(10.5).color(theme.faint)).wrap_mode(TextWrapMode::Wrap),
    );
}

/// Inline EN/ID translation for v0.18 theme strings handled locally in this
/// file (the shared i18n table is owned elsewhere; same rule as the other
/// one-off strings in settings.rs).
fn tr<'a>(ctx: &Ctx, id: &'a str, en: &'a str) -> &'a str {
    if ctx.lang == crate::i18n::Lang::Id {
        id
    } else {
        en
    }
}

/// Pick a theme preset in the draft and drop any accent override so the
/// preset's own accent takes effect.
fn apply_theme_preset(ui_cfg: &mut crate::config::UiConfig, id: &str) {
    ui_cfg.theme_preset = theme::normalize_preset(id).to_string();
    ui_cfg.accent.clear();
}

/// Localized label for the jobs catch-up policy (`once` / `skip`).
fn catch_up_label(ctx: &Ctx, policy: &str) -> &'static str {
    if policy == "skip" {
        ctx.t("set_jobs_catch_up_skip")
    } else {
        ctx.t("set_jobs_catch_up_once")
    }
}

/// Checkbox with a small muted hint stacked underneath (used in tight grids).
fn check_with_hint(
    ui: &mut Ui,
    theme: &theme::Theme,
    value: &mut bool,
    label: &str,
    hint: &str,
) -> egui::Response {
    ui.vertical(|ui| {
        ui.set_max_width(560.0);
        ui.spacing_mut().item_spacing.y = 2.0;
        let resp = check(ui, theme, value, label);
        hint_text(ui, theme, hint);
        resp
    })
    .inner
}

fn model_option_label(id: &str, name: &str) -> String {
    let name = name.trim();
    if name.is_empty() || name == id {
        id.to_string()
    } else {
        format!("{id} — {name}")
    }
}

fn effort_label(ctx: &Ctx, effort: &str) -> String {
    match effort {
        "" | "auto" => ctx.t("set_profile_reasoning_auto").to_string(),
        "none" | "off" | "disabled" => ctx.t("set_effort_none").to_string(),
        "low" => ctx.t("set_effort_low").to_string(),
        "medium" => ctx.t("set_effort_medium").to_string(),
        "high" => ctx.t("set_effort_high").to_string(),
        "max" => ctx.t("set_effort_max").to_string(),
        other => other.to_string(),
    }
}

fn voice_status_label(ctx: &Ctx, v: &VoiceOption) -> &'static str {
    if v.provider == "google" {
        if v.installed {
            ctx.t("set_voice_status_google_ready")
        } else {
            ctx.t("set_voice_status_google_missing")
        }
    } else if v.provider == "edge" {
        if v.installed {
            ctx.t("set_voice_status_edge_ready")
        } else {
            ctx.t("set_voice_status_edge_missing")
        }
    } else if v.installed {
        if v.downloadable {
            ctx.t("set_voice_status_installed")
        } else {
            ctx.t("set_voice_status_local")
        }
    } else if v.downloadable {
        ctx.t("set_voice_status_available")
    } else {
        ctx.t("set_voice_status_missing")
    }
}

fn voice_option_label(ctx: &Ctx, v: &VoiceOption) -> String {
    format!(
        "{} · {} · {} · {}",
        v.label,
        v.language,
        v.provider,
        voice_status_label(ctx, v)
    )
}

/// Indonesian Live voices worth surfacing first. Live's prebuilt voices are
/// named like `id-id-assistant-1`; the catalog is a TTS catalog, so these are
/// matched by id when present and the rest of the catalog is offered as-is.
const LIVE_VOICE_PREFERRED: &[&str] = &[
    "id-id-assistant-1",
    "id-id-podcaster-1",
    "id-id-podcaster-2",
    "id-id-podcaster-3",
    "id-id-storyteller-1",
    "id-id-tutor-1",
];

fn live_voice_option_label(v: &VoiceOption) -> String {
    format!("{} · {}", v.id, v.label)
}

/// Options for the Live voice combo: the six Indonesian Live voice ids first
/// (when the catalog knows them), then every remaining non-Edge voice.
fn live_voice_options(catalog: &[VoiceOption]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for id in LIVE_VOICE_PREFERRED {
        if let Some(v) = catalog.iter().find(|v| v.id == *id) {
            out.push((v.id.clone(), live_voice_option_label(v)));
        } else {
            out.push(((*id).to_string(), (*id).to_string()));
        }
    }
    for v in catalog {
        if v.provider == "edge" || out.iter().any(|(id, _)| id == &v.id) {
            continue;
        }
        out.push((v.id.clone(), live_voice_option_label(v)));
    }
    out
}

/// Number of Gemini function declarations the Live session would open with.
///
/// The UI only has the builtin definitions (`build_tool_defs` needs the skill
/// registry and the MCP client); skills and MCP tools are reported as a suffix
/// in the label instead of being guessed into the number.
fn live_tool_count(live: &crate::config::LiveConfig) -> usize {
    let defs = crate::backend::tools::builtin_tool_defs();
    crate::live::tools::declarations(&defs, live).len()
}

/// Short display name for one TTS provider.
fn tts_provider_short_name(provider: TtsProvider) -> &'static str {
    match provider {
        TtsProvider::Edge => "Edge",
        TtsProvider::Google => "Google",
        TtsProvider::Piper => "Piper",
    }
}

/// `Edge → Google → Piper`, the label used by the engine-order combo.
fn tts_chain_label(chain: &[TtsProvider]) -> String {
    chain
        .iter()
        .map(|&p| tts_provider_short_name(p))
        .collect::<Vec<_>>()
        .join(" → ")
}

/// Move `provider` to the front of `chain`, inserting it when absent and
/// dropping any duplicates. Pure helper behind "picking a voice makes its
/// engine the first one tried".
fn move_provider_to_front(chain: &[TtsProvider], provider: TtsProvider) -> Vec<TtsProvider> {
    let mut out: Vec<TtsProvider> = Vec::with_capacity(chain.len() + 1);
    out.push(provider);
    for &p in chain {
        if p != provider && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Provider a stored voice id belongs to: `""` (legacy Piper) and bare Piper
/// names/paths are Piper; the prefix before the first `:` (lowercased) picks
/// Edge/Google, anything else is Piper.
fn preferred_voice_provider(voice_id: &str) -> TtsProvider {
    let id = voice_id.trim();
    if id.is_empty() {
        return TtsProvider::Piper;
    }
    match id
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "edge" => TtsProvider::Edge,
        "google" => TtsProvider::Google,
        _ => TtsProvider::Piper,
    }
}

/// Apply a Preferred-voice pick to a draft voice config (draft-only until
/// Save): store the voice, then move its provider to the front of the
/// effective chain (inserting it when absent), so it is always tried first.
fn apply_preferred_voice_pick(voice: &mut VoiceConfig, voice_id: &str) {
    voice.default_voice = voice_id.trim().to_string();
    let provider = preferred_voice_provider(voice_id);
    let chain = move_provider_to_front(&voice.effective_tts_order(), provider);
    voice.set_tts_order_chain(&chain);
}

/// One-line live preview of the effective chain, composed from the draft's
/// chain + preferred voice: the preferred voice's slot carries its id, the
/// other slots are bare provider names.
fn tts_chain_preview(ctx: &Ctx, voice: &VoiceConfig) -> String {
    let default_voice = voice.default_voice.trim();
    let preferred = preferred_voice_provider(default_voice);
    let slot = |provider: TtsProvider| -> String {
        let name = tts_provider_short_name(provider);
        if provider != preferred || default_voice.is_empty() {
            return name.to_string();
        }
        format!("{name} ({})", widgets::shorten_middle(default_voice, 44))
    };
    let mut slots: Vec<String> = voice
        .effective_tts_order()
        .iter()
        .map(|&p| slot(p))
        .collect();
    if slots.is_empty() {
        slots.push(tts_provider_short_name(TtsProvider::Edge).to_string());
    }
    let lead = ctx.t("set_tts_chain_preview_lead");
    if slots.len() == 1 {
        format!("{lead} {}.", slots[0])
    } else {
        let then = ctx.t("set_tts_chain_preview_then");
        format!(
            "{lead} {}, {} {}.",
            slots[0],
            then,
            slots[1..].join(&format!(", {then} "))
        )
    }
}

/// Preset TTS chains offered by the engine-order combo, with their labels.
fn tts_order_presets(ctx: &Ctx) -> Vec<(Vec<TtsProvider>, String)> {
    use TtsProvider::{Edge, Google, Piper};
    let full = vec![
        (vec![Edge, Google, Piper], None),
        (vec![Google, Edge, Piper], None),
        (vec![Edge, Piper], None),
        (vec![Google, Piper], None),
        (vec![Piper], Some(ctx.t("tts_order_piper_only"))),
    ];
    full.into_iter()
        .map(|(chain, only_label)| {
            let label = only_label
                .map(str::to_string)
                .unwrap_or_else(|| tts_chain_label(&chain));
            (chain, label)
        })
        .collect()
}

fn grid(id: &str) -> egui::Grid {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([14.0, 9.0])
        .min_col_width(widgets::LABEL_W)
}

fn perm_key(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Auto => "perm_auto",
        PermissionMode::Confirm => "perm_confirm",
        PermissionMode::Block => "perm_block",
    }
}

fn perm_desc_key(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Auto => "perm_auto_desc",
        PermissionMode::Confirm => "perm_confirm_desc",
        PermissionMode::Block => "perm_block_desc",
    }
}

fn perm_row(ui: &mut Ui, ctx: &Ctx, id: &str, label: &str, value: &mut PermissionMode) {
    let theme = ctx.theme;
    widgets::form_label(ui, theme, label, "");
    let selected = format!(
        "{} — {}",
        ctx.t(perm_key(*value)),
        ctx.t(perm_desc_key(*value))
    );
    widgets::combo(ui, theme, id, 230.0, &selected, |ui| {
        for mode in [
            PermissionMode::Auto,
            PermissionMode::Confirm,
            PermissionMode::Block,
        ] {
            let text = format!("{} — {}", ctx.t(perm_key(mode)), ctx.t(perm_desc_key(mode)));
            ui.selectable_value(
                value,
                mode,
                RichText::new(text).size(12.5).color(theme.text),
            );
        }
    });
    ui.end_row();
}

// ─────────────────────────────── entry point ────────────────────────────────

pub fn show(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;

    // Keep derived state in sync and recompute dirtiness against the saved config.
    state.write_back();
    // A completed training run updates the *saved* wake phrase in the backend
    // (the model phrase becomes the configured phrase for KWS/Whisper fallback).
    // Mirror that change into the draft once so the Settings form matches the
    // active model and clicking Save does not revert the phrase to the old one.
    if let Some(res) = &ctx.snap.wake_train.result {
        if !res.trained_at.is_empty() && state.wake_train_phrase_synced != res.trained_at {
            state.wake_train_phrase_synced = res.trained_at.clone();
            if !res.phrase.trim().is_empty() {
                state.draft.audio.wake_phrase = res.phrase.clone();
                state.wake_train_phrase = res.phrase.clone();
                state.wake_train_phrase_user_edited = true;
                state.wake_train_phrase_error = false;
            }
        }
    }
    let saved_toml = toml::to_string_pretty(&ctx.snap.config).unwrap_or_default();
    let draft_toml = toml::to_string_pretty(&state.draft).unwrap_or_default();
    state.dirty = draft_toml != saved_toml;

    let mut want_save = false;
    let mut want_reload = false;
    widgets::page_header(
        ui,
        theme,
        ctx.t("tab_settings"),
        ctx.t("tab_settings_sub"),
        |ui| {
            let save = widgets::accent_button(ui, theme, ctx.t("settings_save"), true);
            if save.clicked() {
                want_save = true;
            }
            let reload = widgets::ghost_button(ui, theme, ctx.t("settings_reload"), true);
            if reload.clicked() {
                want_reload = true;
            }
            if state.dirty {
                widgets::pill(
                    ui,
                    ctx.t("settings_dirty"),
                    theme.warn,
                    theme::mix(theme.warn, theme.bg, 0.84),
                );
            } else {
                widgets::pill(
                    ui,
                    ctx.t("settings_clean"),
                    theme.success,
                    theme::mix(theme.success, theme.bg, 0.86),
                );
            }
        },
    );
    ui.add_space(6.0);

    // Config path + language note.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 3.0);
        ui.label(
            RichText::new(ctx.t("settings_config_path"))
                .size(10.5)
                .color(theme.faint),
        );
        ui.add(
            Label::new(
                RichText::new(ctx.paths.config_file().display().to_string())
                    .size(10.5)
                    .monospace()
                    .color(theme.muted),
            )
            .selectable(true),
        );
    });
    ui.add_space(2.0);
    hint_text(ui, theme, ctx.t("settings_language_note"));
    ui.add_space(6.0);

    // Notice / error banners.
    if let Some((text, is_err, at)) = &state.notice {
        let fresh = at.elapsed().as_secs_f32() < 6.0;
        if fresh {
            if *is_err {
                widgets::banner(ui, theme, text, widgets::BannerKind::Error);
            } else {
                widgets::banner(ui, theme, text, widgets::BannerKind::Info);
            }
            ui.add_space(6.0);
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(250));
        }
    } else if let Some(err) = &state.error {
        widgets::banner(ui, theme, err, widgets::BannerKind::Error);
        ui.add_space(6.0);
    }

    // ── Scrollable form ──────────────────────────────────────────────────
    let scroll_h = (ui.available_height() - 2.0).max(100.0);
    ScrollArea::vertical()
        .id_salt("settings_scroll")
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 12.0;

            theme_section(ui, ctx, state);
            appearance_section(ui, ctx, state);
            ai_section(ui, ctx, state);
            brain_section(ui, ctx, state);
            voice_section(ui, ctx, state);
            permissions_section(ui, ctx, state);
            workspace_section(ui, ctx, state);
            skills_memory_jobs_section(ui, ctx, state);
            mcp_section(ui, ctx, state);
            updates_section(ui, ctx, state);
            footer_section(ui, ctx, state);
        });

    // ── Save / reload actions ────────────────────────────────────────────
    if want_save {
        do_save(ctx, ui, state);
    }
    if want_reload {
        do_reload(ctx, state);
    }
}

fn do_save(ctx: &Ctx, ui: &Ui, state: &mut SettingsUi) {
    state.normalize();
    let cfg = state.draft.clone();

    // Apply to shared state first (as specified), then persist.
    {
        let mut s = ctx.shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config = cfg.clone();
    }
    // Theme changes take effect live as soon as they are committed on save.
    theme::Theme::from_config(&cfg.ui).apply(ui.ctx());
    match cfg.save(ctx.paths) {
        Ok(()) => {
            state.dirty = false;
            state.error = None;
            state.notice = Some((ctx.t("settings_saved").to_string(), false, Instant::now()));
            state.confirm_reset = false;
            // Apply always-on-top immediately.
            let level = if cfg.ui.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
            let _ = ctx.tx.send(BackendMsg::SettingsChanged);
            with_shared(ctx.shared, |s| {
                s.toast(crate::i18n::t(ctx.lang, "toast_settings_saved"), false);
            });
        }
        Err(e) => {
            let msg = format!("{}: {e}", ctx.t("settings_save_failed"));
            state.error = Some(msg.clone());
            state.notice = Some((msg.clone(), true, Instant::now()));
            with_shared(ctx.shared, |s| {
                s.toast(msg, true);
            });
        }
    }
}

fn do_reload(ctx: &Ctx, state: &mut SettingsUi) {
    match Config::load(ctx.paths) {
        Ok(cfg) => {
            state.draft = cfg.clone();
            state.sync_aux();
            state.error = None;
            state.confirm_reset = false;
            state.notice = Some((
                ctx.t("settings_reloaded").to_string(),
                false,
                Instant::now(),
            ));
            {
                let mut s = ctx.shared.lock().unwrap_or_else(|p| p.into_inner());
                s.config = cfg;
            }
            let _ = ctx.tx.send(BackendMsg::SettingsChanged);
            with_shared(ctx.shared, |s| {
                s.toast(crate::i18n::t(ctx.lang, "toast_settings_reloaded"), false);
            });
        }
        Err(e) => {
            let msg = format!("{}: {e}", ctx.t("settings_reload_failed"));
            state.error = Some(msg.clone());
            state.notice = Some((msg.clone(), true, Instant::now()));
            with_shared(ctx.shared, |s| {
                s.toast(msg, true);
            });
        }
    }
}

// ─────────────────────────────── appearance ─────────────────────────────────

fn theme_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    let selected = theme::normalize_preset(&state.draft.ui.theme_preset);
    widgets::section_card(
        ui,
        theme,
        tr(ctx, "Tema", "Theme"),
        tr(
            ctx,
            "Preset mengatur palet; aksen bisa ditimpa di bawah.",
            "Presets set the palette; the accent can be overridden below.",
        ),
        |ui| {
            let presets = theme::presets();
            ui.columns(presets.len(), |cols| {
                for (col, preset) in cols.iter_mut().zip(presets.iter()) {
                    let is_selected = selected == preset.id;
                    let resp =
                        widgets::click_card(col, theme, 78.0, is_selected, preset.accent, |ui| {
                            ui.label(RichText::new(preset.label).size(13.5).strong().color(
                                if is_selected {
                                    theme.accent_bright
                                } else {
                                    theme.text
                                },
                            ));
                            ui.add_space(7.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                for color in [preset.bg, preset.card, preset.accent] {
                                    let (r, _) = ui.allocate_exact_size(
                                        Vec2::new(20.0, 20.0),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().rect(
                                        r,
                                        CornerRadius::same(6),
                                        color,
                                        Stroke::new(1.0, theme.border_hi),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                            });
                        });
                    if resp.clicked() {
                        apply_theme_preset(&mut state.draft.ui, preset.id);
                    }
                }
            });
            ui.add_space(8.0);

            grid("set_theme_grid").show(ui, |ui| {
                // Accent override (optional; empty/"auto" follows the preset).
                widgets::form_label(
                    ui,
                    theme,
                    tr(
                        ctx,
                        "Override aksen (opsional)",
                        "Accent override (optional)",
                    ),
                    "",
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    text_field(
                        ui,
                        theme,
                        &mut state.draft.ui.accent,
                        ctx.t("set_accent_hint"),
                        110.0,
                    );
                    let effective = theme::accent_from(&state.draft.ui);
                    let (sw, _) =
                        ui.allocate_exact_size(Vec2::new(28.0, 28.0), egui::Sense::hover());
                    ui.painter().rect(
                        sw,
                        CornerRadius::same(7),
                        effective,
                        Stroke::new(1.0, theme.border_hi),
                        egui::StrokeKind::Inside,
                    );
                    for hex in [
                        "#22d3ee", "#a78bfa", "#fbbf24", "#34d399", "#fb7185", "#60a5fa",
                    ] {
                        let col = theme::parse_hex(hex, theme.accent);
                        let (r, resp) =
                            ui.allocate_exact_size(Vec2::new(18.0, 18.0), egui::Sense::click());
                        let p = ui.painter();
                        p.circle_filled(r.center(), 8.0, col);
                        if resp.hovered() {
                            p.circle_stroke(
                                r.center(),
                                8.5,
                                Stroke::new(1.8, theme::lighten(col, 0.4)),
                            );
                        }
                        if resp.clicked() {
                            state.draft.ui.accent = hex.to_string();
                        }
                    }
                    let has_override = !state.draft.ui.accent.trim().is_empty();
                    if widgets::ghost_button(
                        ui,
                        theme,
                        tr(ctx, "Ikuti preset", "Follow preset"),
                        has_override,
                    )
                    .clicked()
                    {
                        state.draft.ui.accent.clear();
                    }
                });
                ui.end_row();
            });
            ui.add_space(2.0);
            hint_text(
                ui,
                theme,
                tr(
                    ctx,
                    "Kosongkan atau isi \"auto\" untuk memakai aksen preset. Tema diterapkan saat disimpan.",
                    "Leave empty or \"auto\" to use the preset accent. The theme applies when you save.",
                ),
            );
        },
    );
}

fn appearance_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    widgets::section_card(ui, theme, ctx.t("sec_appearance"), "", |ui| {
        grid("set_appearance_grid").show(ui, |ui| {
            // Language.
            widgets::form_label(ui, theme, ctx.t("set_language"), "");
            let lang_label = match state.draft.ui.language.as_str() {
                "en" => ctx.t("lang_en"),
                "id" => ctx.t("lang_id"),
                _ => ctx.t("lang_auto"),
            };
            widgets::combo(ui, theme, "set_language", 250.0, lang_label, |ui| {
                ui.selectable_value(
                    &mut state.draft.ui.language,
                    "auto".to_string(),
                    RichText::new(ctx.t("lang_auto"))
                        .size(12.5)
                        .color(theme.text),
                );
                ui.selectable_value(
                    &mut state.draft.ui.language,
                    "en".to_string(),
                    RichText::new(ctx.t("lang_en")).size(12.5).color(theme.text),
                );
                ui.selectable_value(
                    &mut state.draft.ui.language,
                    "id".to_string(),
                    RichText::new(ctx.t("lang_id")).size(12.5).color(theme.text),
                );
            });
            ui.end_row();

            // Orb preset.
            widgets::form_label(ui, theme, ctx.t("set_orb_preset"), "");
            let preset_label = match state.draft.ui.orb_preset.as_str() {
                "reactor" => ctx.t("preset_reactor"),
                "particles" => ctx.t("preset_particles"),
                _ => ctx.t("preset_plasma"),
            };
            widgets::combo(ui, theme, "set_orb_preset", 250.0, preset_label, |ui| {
                for (value, key) in [
                    ("plasma", "preset_plasma"),
                    ("reactor", "preset_reactor"),
                    ("particles", "preset_particles"),
                ] {
                    ui.selectable_value(
                        &mut state.draft.ui.orb_preset,
                        value.to_string(),
                        RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                    );
                }
            });
            ui.end_row();

            // Intensity.
            widgets::form_label(ui, theme, ctx.t("set_intensity"), "");
            ui.horizontal(|ui| {
                ui.add(
                    egui::Slider::new(&mut state.draft.ui.intensity, 0.3..=2.0)
                        .fixed_decimals(2)
                        .show_value(true),
                );
                ui.label(
                    RichText::new(format!("{}×", state.draft.ui.intensity.clamp(0.3, 2.0)))
                        .size(10.5)
                        .color(theme.faint),
                );
            });
            ui.end_row();

            // Always on top.
            widgets::form_label(ui, theme, ctx.t("set_always_on_top"), "");
            check(
                ui,
                theme,
                &mut state.draft.ui.always_on_top,
                ctx.t("enabled"),
            );
            ui.end_row();

            // Tray behavior.
            widgets::form_label(
                ui,
                theme,
                ctx.t("set_tray_enabled"),
                ctx.t("set_tray_enabled_hint"),
            );
            check_with_hint(
                ui,
                theme,
                &mut state.draft.ui.tray_enabled,
                ctx.t("enabled"),
                ctx.t("set_tray_enabled_hint"),
            );
            ui.end_row();

            widgets::form_label(
                ui,
                theme,
                ctx.t("set_close_to_tray"),
                ctx.t("set_close_to_tray_hint"),
            );
            check_with_hint(
                ui,
                theme,
                &mut state.draft.ui.close_to_tray,
                ctx.t("enabled"),
                ctx.t("set_close_to_tray_hint"),
            );
            ui.end_row();

            widgets::form_label(
                ui,
                theme,
                ctx.t("set_minimize_to_tray"),
                ctx.t("set_minimize_to_tray_hint"),
            );
            check_with_hint(
                ui,
                theme,
                &mut state.draft.ui.minimize_to_tray,
                ctx.t("enabled"),
                ctx.t("set_minimize_to_tray_hint"),
            );
            ui.end_row();

            let start_hidden_label = tr(
                ctx,
                "Mulai tersembunyi di tray saat autostart",
                "Start hidden in tray at login/--autostart",
            );
            let start_hidden_hint = tr(
                ctx,
                "Saat diluncurkan lewat login atau `--autostart`, jendela tidak ditampilkan; wake word, menu tray, atau `xyrion trigger` menampilkannya.",
                "When launched at login or with `--autostart`, the window stays hidden; the wake word, tray menu, or `xyrion trigger` shows it.",
            );
            widgets::form_label(ui, theme, start_hidden_label, start_hidden_hint);
            check_with_hint(
                ui,
                theme,
                &mut state.draft.ui.start_hidden,
                ctx.t("enabled"),
                start_hidden_hint,
            );
            ui.end_row();

            // Orb overlay: pin (no auto-hide).
            widgets::form_label(ui, theme, ctx.t("set_orb_pin"), ctx.t("set_orb_pin_hint"));
            check_with_hint(
                ui,
                theme,
                &mut state.draft.ui.orb_pin,
                ctx.t("enabled"),
                ctx.t("set_orb_pin_hint"),
            );
            ui.end_row();

            // Orb overlay: auto-hide after idle.
            widgets::form_label(
                ui,
                theme,
                ctx.t("set_orb_auto_hide"),
                ctx.t("set_orb_auto_hide_hint"),
            );
            ui.horizontal(|ui| {
                ui.add(
                    egui::Slider::new(&mut state.draft.ui.orb_auto_hide_ms, 0..=30_000)
                        .step_by(1000.0)
                        .fixed_decimals(0)
                        .suffix(" ms"),
                );
            });
            ui.end_row();

            // Orb/overlay: reduced motion.
            widgets::form_label(
                ui,
                theme,
                ctx.t("set_reduced_motion"),
                ctx.t("set_reduced_motion_hint"),
            );
            check_with_hint(
                ui,
                theme,
                &mut state.draft.overlay.reduced_motion,
                ctx.t("enabled"),
                ctx.t("set_reduced_motion_hint"),
            );
            ui.end_row();
        });
        ui.add_space(4.0);
        hint_text(ui, theme, ctx.t("settings_apply_window"));
        hint_text(ui, theme, ctx.t("set_tray_note"));
    });
}

// ─────────────────────────────── AI / LLM ───────────────────────────────────

fn ai_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    widgets::section_card(ui, theme, ctx.t("sec_ai"), "", |ui| {
        // Active profile.
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            widgets::form_label(ui, theme, ctx.t("set_active_profile"), "");
            let names: Vec<String> = state
                .draft
                .llm
                .profiles
                .iter()
                .map(|p| p.name.clone())
                .collect();
            let active = if names.contains(&state.draft.llm.active_profile) {
                state.draft.llm.active_profile.clone()
            } else {
                names
                    .first()
                    .cloned()
                    .unwrap_or_else(|| ctx.t("no_profile").to_string())
            };
            widgets::combo(ui, theme, "set_active_profile", 230.0, &active, |ui| {
                for name in &names {
                    ui.selectable_value(
                        &mut state.draft.llm.active_profile,
                        name.clone(),
                        RichText::new(name.as_str()).size(12.5).color(theme.text),
                    );
                }
            });
        });

        // Missing key hint for the active profile.
        let missing_key = {
            let name = &state.draft.llm.active_profile;
            match state.draft.llm.profiles.iter().find(|p| &p.name == name) {
                Some(p) => p.resolved_api_key().is_empty(),
                None => true,
            }
        };
        if missing_key {
            ui.add_space(6.0);
            widgets::banner(
                ui,
                theme,
                ctx.t("set_api_key_missing"),
                widgets::BannerKind::Warn,
            );
        }
        ui.add_space(8.0);

        // Model catalog fetch status (shared across every profile card).
        if ctx.snap.model_catalog_loading {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(
                    RichText::new(ctx.t("set_profile_fetching"))
                        .size(11.5)
                        .color(theme.muted),
                );
            });
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
            ui.add_space(6.0);
        }
        if let Some(err) = ctx.snap.model_catalog_error.as_deref() {
            widgets::banner(
                ui,
                theme,
                &format!("{}: {err}", ctx.t("set_profile_fetch_error")),
                widgets::BannerKind::Error,
            );
            ui.add_space(6.0);
        }

        // Profile cards.
        let mut remove_idx: Option<usize> = None;
        let count = state.draft.llm.profiles.len();
        for i in 0..count {
            let was_active = state.draft.llm.active_profile == state.draft.llm.profiles[i].name;
            let old_name = state.draft.llm.profiles[i].name.clone();
            let name_for_header = if old_name.trim().is_empty() {
                format!("{} #{}", ctx.t("set_profile_untitled"), i + 1)
            } else {
                old_name.clone()
            };
            Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(
                    1.0,
                    if was_active {
                        theme.accent_border
                    } else {
                        theme.border
                    },
                ))
                .corner_radius(CornerRadius::same(11))
                .inner_margin(Margin::symmetric(13, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::new(10.0, 10.0), egui::Sense::hover());
                        ui.painter().circle_filled(
                            dot_rect.center(),
                            3.6,
                            if was_active {
                                theme.accent
                            } else {
                                theme.faint
                            },
                        );
                        ui.label(
                            RichText::new(&name_for_header)
                                .size(13.5)
                                .strong()
                                .color(theme.text),
                        );
                        if was_active {
                            widgets::pill(
                                ui,
                                ctx.t("set_profile_active_badge"),
                                theme.bg,
                                theme.accent,
                            );
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let del = widgets::danger_button(
                                ui,
                                theme,
                                ctx.t("set_remove_profile"),
                                count > 1,
                            );
                            if count > 1 && del.clicked() {
                                remove_idx = Some(i);
                            } else if count == 1 {
                                del.on_disabled_hover_text(ctx.t("set_profile_last"));
                            }
                        });
                    });
                    ui.add_space(7.0);

                    let show = state.show_key.get(i).copied().unwrap_or(false);
                    let mut show_now = show;
                    grid(&format!("set_profile_grid_{i}")).show(ui, |ui| {
                        let profile = &mut state.draft.llm.profiles[i];
                        let catalog = &ctx.snap.model_catalog;
                        let catalog_for_me =
                            ctx.snap.model_catalog_for.as_deref() == Some(profile.name.as_str());

                        // Name.
                        widgets::form_label(ui, theme, ctx.t("set_profile_name"), "");
                        text_field(ui, theme, &mut profile.name, "deepseek", 260.0);
                        ui.end_row();

                        // Base URL.
                        widgets::form_label(ui, theme, ctx.t("set_profile_base_url"), "");
                        text_field(
                            ui,
                            theme,
                            &mut profile.base_url,
                            "https://api.deepseek.com/v1",
                            420.0,
                        );
                        ui.end_row();

                        // API key.
                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("set_profile_api_key"),
                            ctx.t("set_profile_key_env_hint"),
                        );
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if show_now {
                                text_field(ui, theme, &mut profile.api_key, "sk-…", 300.0);
                            } else {
                                widgets::password_input(
                                    ui,
                                    theme,
                                    &mut profile.api_key,
                                    "sk-…",
                                    300.0,
                                );
                            }
                            let toggle_key = if show_now {
                                "set_hide_key"
                            } else {
                                "set_show_key"
                            };
                            let toggle_label = ctx.t(toggle_key);
                            ui.checkbox(
                                &mut show_now,
                                RichText::new(toggle_label).size(11.5).color(theme.muted),
                            );
                        });
                        ui.end_row();

                        // Model: dropdown from the fetched catalog when available,
                        // editable text fallback otherwise.
                        widgets::form_label(ui, theme, ctx.t("set_profile_model"), "");
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if catalog_for_me && !catalog.is_empty() {
                                let mut options: Vec<(String, String)> = catalog
                                    .iter()
                                    .map(|e| (e.id.clone(), model_option_label(&e.id, &e.name)))
                                    .collect();
                                if !profile.model.trim().is_empty()
                                    && !options.iter().any(|(id, _)| id == &profile.model)
                                {
                                    options.insert(
                                        0,
                                        (
                                            profile.model.clone(),
                                            format!(
                                                "{} {}",
                                                profile.model.trim(),
                                                ctx.t("set_profile_model_current")
                                            ),
                                        ),
                                    );
                                }
                                let selected_label = options
                                    .iter()
                                    .find(|(id, _)| id == &profile.model)
                                    .map(|(_, label)| label.clone())
                                    .unwrap_or_else(|| {
                                        if profile.model.trim().is_empty() {
                                            ctx.t("set_profile_model_none").to_string()
                                        } else {
                                            profile.model.clone()
                                        }
                                    });
                                let combo_id = format!("set_profile_model_{i}");
                                widgets::combo(
                                    ui,
                                    theme,
                                    &combo_id,
                                    340.0,
                                    &selected_label,
                                    |ui| {
                                        for (id, label) in &options {
                                            let selected = id == &profile.model;
                                            let resp = ui.selectable_label(
                                                selected,
                                                RichText::new(label).size(12.5).color(theme.text),
                                            );
                                            if resp.clicked() {
                                                profile.model = id.clone();
                                                if let Some(entry) =
                                                    catalog.iter().find(|e| &e.id == id)
                                                {
                                                    if let Some(cw) = entry.context_window {
                                                        if cw > 0 {
                                                            profile.context_window = cw;
                                                        }
                                                    }
                                                    if let Some(mt) = entry.max_output_tokens {
                                                        if mt > 0 {
                                                            profile.max_tokens =
                                                                mt.clamp(1, 131_072);
                                                        }
                                                    }
                                                    if !entry.reasoning_efforts.is_empty() {
                                                        let current = profile
                                                            .reasoning_effort
                                                            .trim()
                                                            .to_ascii_lowercase();
                                                        let picked = entry
                                                            .reasoning_efforts
                                                            .iter()
                                                            .map(|e| e.trim().to_ascii_lowercase())
                                                            .find(|e| {
                                                                !e.is_empty() && *e == current
                                                            })
                                                            .or_else(|| {
                                                                entry
                                                                    .reasoning_efforts
                                                                    .iter()
                                                                    .map(|e| {
                                                                        e.trim()
                                                                            .to_ascii_lowercase()
                                                                    })
                                                                    .find(|e| !e.is_empty())
                                                            });
                                                        if let Some(effort) = picked {
                                                            profile.reasoning_effort = effort;
                                                        }
                                                    }
                                                    if !entry.input_modalities.is_empty() {
                                                        profile.vision =
                                                            entry.input_modalities.iter().any(
                                                                |m| m.eq_ignore_ascii_case("image"),
                                                            );
                                                    }
                                                    if let Some(tools) = entry.supports_tools {
                                                        profile.supports_tools = tools;
                                                    }
                                                }
                                            }
                                        }
                                    },
                                );
                            } else {
                                text_field(ui, theme, &mut profile.model, "deepseek-chat", 320.0);
                            }
                            let fetch = widgets::ghost_button(
                                ui,
                                theme,
                                ctx.t("set_profile_fetch_models"),
                                !ctx.snap.model_catalog_loading,
                            );
                            if fetch.clicked() {
                                let _ = ctx.tx.send(BackendMsg::FetchModels {
                                    profile_name: profile.name.clone(),
                                    base_url: profile.base_url.clone(),
                                    api_key: profile.api_key.clone(),
                                });
                                ui.ctx()
                                    .request_repaint_after(std::time::Duration::from_millis(150));
                            }
                        });
                        hint_text(ui, theme, ctx.t("set_profile_fetch_hint"));
                        ui.end_row();

                        // Context window.
                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("set_profile_context_window"),
                            ctx.t("set_profile_context_window_hint"),
                        );
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            ui.add(
                                egui::DragValue::new(&mut profile.context_window)
                                    .range(0..=10_000_000)
                                    .speed(64.0),
                            );
                            if profile.context_window == 0 {
                                ui.label(
                                    RichText::new(ctx.t("set_profile_context_unknown"))
                                        .size(10.5)
                                        .color(theme.faint),
                                );
                            }
                            ui.label(
                                RichText::new(ctx.t("unit_tokens"))
                                    .size(10.5)
                                    .color(theme.faint),
                            );
                        });
                        ui.end_row();

                        // Max output tokens.
                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("set_profile_max_tokens"),
                            ctx.t("set_profile_max_output_hint"),
                        );
                        ui.add(
                            egui::DragValue::new(&mut profile.max_tokens)
                                .range(1..=131_072)
                                .speed(16.0),
                        );
                        ui.end_row();

                        // Derived max input (read-only).
                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("set_profile_max_input"),
                            ctx.t("set_profile_max_input_hint"),
                        );
                        if profile.context_window == 0 {
                            ui.label(
                                RichText::new(ctx.t("set_profile_max_input_unknown"))
                                    .size(12.0)
                                    .color(theme.faint),
                            );
                        } else {
                            let max_input =
                                profile.context_window.saturating_sub(profile.max_tokens);
                            ui.label(
                                RichText::new(format!(
                                    "≈ {} {}",
                                    widgets::format_int(max_input as u64),
                                    ctx.t("unit_tokens")
                                ))
                                .size(12.5)
                                .monospace()
                                .color(theme.muted),
                            );
                        }
                        ui.end_row();

                        // Reasoning effort.
                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("set_profile_reasoning"),
                            ctx.t("set_profile_reasoning_hint"),
                        );
                        let mut efforts: Vec<String> = vec![
                            "low".to_string(),
                            "medium".to_string(),
                            "high".to_string(),
                            "max".to_string(),
                        ];
                        if catalog_for_me {
                            for entry in catalog {
                                for effort in &entry.reasoning_efforts {
                                    let norm = effort.trim().to_ascii_lowercase();
                                    if !norm.is_empty()
                                        && norm != "auto"
                                        && !efforts.contains(&norm)
                                    {
                                        efforts.push(norm);
                                    }
                                }
                            }
                        }
                        let current_effort = profile.reasoning_effort.trim().to_ascii_lowercase();
                        if !current_effort.is_empty()
                            && current_effort != "auto"
                            && !efforts.contains(&current_effort)
                        {
                            efforts.push(current_effort.clone());
                        }
                        let selected_effort = effort_label(ctx, &current_effort);
                        let effort_id = format!("set_profile_reasoning_{i}");
                        widgets::combo(ui, theme, &effort_id, 220.0, &selected_effort, |ui| {
                            let is_auto = current_effort.is_empty() || current_effort == "auto";
                            if ui
                                .selectable_label(
                                    is_auto,
                                    RichText::new(ctx.t("set_profile_reasoning_auto"))
                                        .size(12.5)
                                        .color(theme.text),
                                )
                                .clicked()
                            {
                                profile.reasoning_effort.clear();
                            }
                            for effort in &efforts {
                                let selected = current_effort == *effort;
                                if ui
                                    .selectable_label(
                                        selected,
                                        RichText::new(effort_label(ctx, effort))
                                            .size(12.5)
                                            .color(theme.text),
                                    )
                                    .clicked()
                                {
                                    profile.reasoning_effort = effort.clone();
                                }
                            }
                        });
                        ui.end_row();

                        // Temperature.
                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("set_profile_temperature"),
                            ctx.t("set_temperature_hint"),
                        );
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Slider::new(&mut profile.temperature, 0.0..=2.0)
                                    .fixed_decimals(2)
                                    .show_value(true),
                            );
                        });
                        ui.end_row();

                        // Capabilities.
                        widgets::form_label(ui, theme, ctx.t("set_profile_caps"), "");
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 18.0;
                            check(
                                ui,
                                theme,
                                &mut profile.supports_tools,
                                ctx.t("set_profile_tools"),
                            );
                            check(ui, theme, &mut profile.vision, ctx.t("set_profile_vision"));
                        });
                        ui.end_row();
                    });
                    if i < state.show_key.len() {
                        state.show_key[i] = show_now;
                    }
                    ui.add_space(5.0);
                    hint_text(ui, theme, ctx.t("set_profile_key_env_hint"));

                    // Keep active_profile in sync when renaming the active profile.
                    let new_name = state.draft.llm.profiles[i].name.clone();
                    if was_active && new_name != old_name && !new_name.trim().is_empty() {
                        state.draft.llm.active_profile = new_name;
                    }
                });
            ui.add_space(8.0);
        }
        if let Some(idx) = remove_idx {
            if state.draft.llm.profiles.len() > 1 {
                let removed_name = state.draft.llm.profiles[idx].name.clone();
                state.draft.llm.profiles.remove(idx);
                state.sync_aux();
                if state.draft.llm.active_profile == removed_name {
                    if let Some(first) = state.draft.llm.profiles.first() {
                        state.draft.llm.active_profile = first.name.clone();
                    }
                }
            }
        }

        let add =
            widgets::ghost_button(ui, theme, &format!("+ {}", ctx.t("set_add_profile")), true);
        if add.clicked() {
            let base = ctx.t("set_profile_new_name");
            let mut n = state.draft.llm.profiles.len() + 1;
            let mut name = format!("{base}-{n}");
            while state.draft.llm.profiles.iter().any(|p| p.name == name) {
                n += 1;
                name = format!("{base}-{n}");
            }
            let mut profile = LlmProfile::default();
            profile.name = name;
            state.draft.llm.profiles.push(profile);
            state.sync_aux();
        }

        ui.add_space(10.0);
        subhead(ui, theme, ctx.t("set_llm_limits"));
        grid("set_llm_limits_grid").show(ui, |ui| {
            widgets::form_label(ui, theme, ctx.t("set_max_tool_iterations"), "");
            // Free typed input: click the number and type any value; the range
            // is deliberately wide (1–10000) and matches the worker clamp.
            ui.add(
                egui::DragValue::new(&mut state.draft.llm.max_tool_iterations)
                    .range(crate::config::MIN_TOOL_ITERATIONS..=crate::config::MAX_TOOL_ITERATIONS)
                    .speed(1.0),
            )
            .on_hover_text(ctx.t("set_max_tool_iterations_hint"));
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_history_limit"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.llm.history_limit)
                    .range(1..=500)
                    .speed(0.5),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_request_timeout"), "");
            // Free typed input (5 s – 24 h); matches the worker/HTTP client
            // clamp, so a value like 3600 or 999 is actually honored.
            ui.add(
                egui::DragValue::new(&mut state.draft.llm.request_timeout_s)
                    .range(
                        crate::config::MIN_REQUEST_TIMEOUT_S..=crate::config::MAX_REQUEST_TIMEOUT_S,
                    )
                    .speed(5.0)
                    .suffix(" s"),
            )
            .on_hover_text(ctx.t("set_request_timeout_hint"));
            ui.end_row();
        });
        hint_text(ui, theme, ctx.t("set_llm_limits_hint"));

        ui.add_space(10.0);
        subhead(ui, theme, ctx.t("set_screen_title"));
        ui.add_space(2.0);
        check(
            ui,
            theme,
            &mut state.draft.screen.auto_context,
            ctx.t("set_screen_auto"),
        );
        hint_text(ui, theme, ctx.t("set_screen_auto_hint"));
        grid("set_screen_grid").show(ui, |ui| {
            widgets::form_label(ui, theme, ctx.t("set_screen_width"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.screen.max_width)
                    .range(640..=2560)
                    .speed(20.0),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_screen_quality"), "");
            ui.add(egui::Slider::new(
                &mut state.draft.screen.jpeg_quality,
                40..=95,
            ));
            ui.end_row();
        });
        check(
            ui,
            theme,
            &mut state.draft.screen.include_pointer,
            ctx.t("set_screen_pointer"),
        );
        check(
            ui,
            theme,
            &mut state.draft.screen.ocr_fallback,
            ctx.t("set_screen_ocr"),
        );
        hint_text(ui, theme, ctx.t("set_screen_hint"));

        ui.add_space(10.0);
        subhead(ui, theme, ctx.t("set_docs_title"));
        ui.add_space(2.0);
        check(
            ui,
            theme,
            &mut state.draft.documents.overlay,
            ctx.t("set_docs_overlay"),
        );
        hint_text(ui, theme, ctx.t("set_docs_overlay_hint"));
        grid("set_docs_grid").show(ui, |ui| {
            widgets::form_label(ui, theme, ctx.t("set_docs_max_pages"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.documents.max_pages)
                    .range(1..=256)
                    .speed(1.0),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_docs_render_width"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.documents.render_width)
                    .range(640..=2560)
                    .speed(20.0)
                    .suffix(" px"),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_docs_cache_ttl"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.documents.cache_ttl_days)
                    .range(1..=365)
                    .speed(1.0)
                    .suffix(" d"),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_docs_cache_max"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.documents.cache_max_mb)
                    .range(16..=8192)
                    .speed(16.0)
                    .suffix(" MB"),
            );
            ui.end_row();
        });
        hint_text(ui, theme, ctx.t("set_docs_hint"));
    });
}

// ─────────────────────────────── brain ──────────────────────────────────────

/// v0.15 Gemini Live brain card: brain order, Live model/voice/language, tool
/// exposure, thinking level, API key override, same-turn fallback and the warm
/// session idle timeout. The "Test connection" probe runs on a helper thread so
/// a slow handshake never blocks the UI thread.
fn brain_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    // The probe clears the shared flag when it finishes; mirror that into the
    // local spinner state so the button re-enables on the next frame.
    state.brain_testing = state.brain_test_running.load(Ordering::SeqCst);
    let ready = !state
        .draft
        .llm
        .live
        .resolved_api_key(&state.draft.voice)
        .is_empty();

    widgets::section_card(ui, theme, ctx.t("sec_brain"), "", |ui| {
        // ── Status + connection test ─────────────────────────────────────
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if ready {
                widgets::pill(
                    ui,
                    ctx.t("set_brain_test_ok"),
                    theme.success,
                    theme::mix(theme.success, theme.bg, 0.86),
                );
            } else {
                widgets::pill(
                    ui,
                    ctx.t("set_brain_not_configured"),
                    theme.warn,
                    theme::mix(theme.warn, theme.bg, 0.88),
                );
            }
            let testing = state.brain_testing;
            let test = widgets::ghost_button(ui, theme, ctx.t("set_brain_test"), ready && !testing);
            if testing {
                ui.add(egui::Spinner::new().size(13.0));
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(120));
            }
            if test.clicked() && ready && !testing {
                spawn_live_test(ctx, state);
            }
        });
        ui.add_space(8.0);

        grid("set_brain_grid").show(ui, |ui| {
            // ── Brain order ─────────────────────────────────────────────
            widgets::form_label(
                ui,
                theme,
                ctx.t("set_brain_order"),
                ctx.t("set_brain_order_hint"),
            );
            let brain = state.draft.llm.live.brain.trim().to_ascii_lowercase();
            let brain_label = match brain.as_str() {
                "live" => ctx.t("brain_live"),
                "api" => ctx.t("brain_api"),
                _ => ctx.t("brain_auto"),
            };
            widgets::combo(ui, theme, "set_brain_order", 330.0, brain_label, |ui| {
                for (value, key) in [
                    ("auto", "brain_auto"),
                    ("live", "brain_live"),
                    ("api", "brain_api"),
                ] {
                    ui.selectable_value(
                        &mut state.draft.llm.live.brain,
                        value.to_string(),
                        RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                    );
                }
            });
            ui.end_row();

            // ── Live model ──────────────────────────────────────────────
            widgets::form_label(ui, theme, ctx.t("set_brain_model"), "");
            ui.vertical(|ui| {
                ui.set_max_width(430.0);
                ui.spacing_mut().item_spacing.y = 3.0;
                let current = state.draft.llm.live.model.trim().to_string();
                let selected = if current.is_empty() {
                    "gemini-4-live".to_string()
                } else {
                    current.clone()
                };
                widgets::combo(ui, theme, "set_brain_model", 330.0, &selected, |ui| {
                    if !current.is_empty()
                        && current != "gemini-4-live"
                        && current != "gemini-live-1"
                    {
                        ui.selectable_value(
                            &mut state.draft.llm.live.model,
                            current.clone(),
                            RichText::new(&current).size(12.5).color(theme.muted),
                        );
                    }
                    for id in ["gemini-4-live", "gemini-live-1"] {
                        ui.selectable_value(
                            &mut state.draft.llm.live.model,
                            id.to_string(),
                            RichText::new(id).size(12.5).color(theme.text),
                        );
                    }
                });
                if selected == "gemini-live-1" {
                    // No i18n key exists for this one-off cost warning.
                    let warn = if ctx.lang == crate::i18n::Lang::Id {
                        "Tier gratis: 20 permintaan/hari."
                    } else {
                        "Free tier: 20 requests/day."
                    };
                    hint_text(ui, theme, warn);
                }
            });
            ui.end_row();

            // ── Live voice ──────────────────────────────────────────────
            widgets::form_label(ui, theme, ctx.t("set_brain_voice"), "");
            let current_voice = state.draft.llm.live.voice.trim().to_string();
            let voice_options = live_voice_options(&ctx.snap.voice_catalog);
            let voice_label = voice_options
                .iter()
                .find(|(id, _)| id == &current_voice)
                .map(|(_, label)| label.clone())
                .unwrap_or_else(|| {
                    if current_voice.is_empty() {
                        "id-id-assistant-1".to_string()
                    } else {
                        current_voice.clone()
                    }
                });
            widgets::combo(ui, theme, "set_brain_voice", 380.0, &voice_label, |ui| {
                if !current_voice.is_empty()
                    && !voice_options.iter().any(|(id, _)| id == &current_voice)
                {
                    ui.selectable_value(
                        &mut state.draft.llm.live.voice,
                        current_voice.clone(),
                        RichText::new(&current_voice).size(12.5).color(theme.muted),
                    );
                }
                for (id, label) in &voice_options {
                    ui.selectable_value(
                        &mut state.draft.llm.live.voice,
                        id.clone(),
                        RichText::new(label).size(12.5).color(theme.text),
                    );
                }
            });
            ui.end_row();

            // ── Voice language ──────────────────────────────────────────
            widgets::form_label(ui, theme, ctx.t("set_brain_language"), "");
            let language = state.draft.llm.live.language_code.trim().to_string();
            let language_label = if language.is_empty() {
                ctx.t("set_brain_language_auto").to_string()
            } else {
                language.clone()
            };
            widgets::combo(
                ui,
                theme,
                "set_brain_language",
                330.0,
                &language_label,
                |ui| {
                    ui.selectable_value(
                        &mut state.draft.llm.live.language_code,
                        String::new(),
                        RichText::new(ctx.t("set_brain_language_auto"))
                            .size(12.5)
                            .color(theme.text),
                    );
                    for code in ["id-ID", "en-US", "en-GB"] {
                        ui.selectable_value(
                            &mut state.draft.llm.live.language_code,
                            code.to_string(),
                            RichText::new(code).size(12.5).color(theme.text),
                        );
                    }
                },
            );
            ui.end_row();

            // ── Tool exposure ───────────────────────────────────────────
            widgets::form_label(
                ui,
                theme,
                ctx.t("set_brain_tools"),
                ctx.t("set_brain_tools_all"),
            );
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 9.0;
                let tools = state.draft.llm.live.tools.trim().to_ascii_lowercase();
                let tools_label = if tools == "core" {
                    ctx.t("set_brain_tools_core")
                } else {
                    ctx.t("set_brain_tools_all")
                };
                widgets::combo(ui, theme, "set_brain_tools", 330.0, tools_label, |ui| {
                    for (value, key) in [
                        ("all", "set_brain_tools_all"),
                        ("core", "set_brain_tools_core"),
                    ] {
                        ui.selectable_value(
                            &mut state.draft.llm.live.tools,
                            value.to_string(),
                            RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                        );
                    }
                });
                // Only builtins can be counted from the UI (skill/MCP defs need
                // the worker's registry); say exactly that, never a guessed total.
                let n = live_tool_count(&state.draft.llm.live);
                let core_only = state
                    .draft
                    .llm
                    .live
                    .tools
                    .trim()
                    .eq_ignore_ascii_case("core");
                let suffix = if core_only { "" } else { " (+ skills)" };
                ui.label(
                    RichText::new(format!("{n} {}{suffix}", ctx.t("set_brain_tools_counts")))
                        .size(10.5)
                        .color(theme.faint),
                );
            });
            ui.end_row();

            // ── Thinking level ──────────────────────────────────────────
            widgets::form_label(
                ui,
                theme,
                ctx.t("set_brain_thinking"),
                ctx.t("set_brain_thinking_warning"),
            );
            ui.vertical(|ui| {
                ui.set_max_width(430.0);
                ui.spacing_mut().item_spacing.y = 3.0;
                let level = state
                    .draft
                    .llm
                    .live
                    .thinking_level
                    .trim()
                    .to_ascii_lowercase();
                let level_label = if level == "minimal" {
                    ctx.t("set_brain_thinking_minimal")
                } else {
                    ctx.t("set_brain_thinking_default")
                };
                widgets::combo(ui, theme, "set_brain_thinking", 330.0, level_label, |ui| {
                    for (value, key) in [
                        ("", "set_brain_thinking_default"),
                        ("minimal", "set_brain_thinking_minimal"),
                    ] {
                        ui.selectable_value(
                            &mut state.draft.llm.live.thinking_level,
                            value.to_string(),
                            RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                        );
                    }
                });
                hint_text(ui, theme, ctx.t("set_brain_thinking_warning"));
            });
            ui.end_row();

            // ── API key override (masked) ───────────────────────────────
            widgets::form_label(
                ui,
                theme,
                ctx.t("set_brain_key"),
                ctx.t("set_brain_key_hint"),
            );
            ui.vertical(|ui| {
                ui.set_max_width(470.0);
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let key_hint = "AIza… (or env GEMINI_API_KEY)";
                    if state.show_live_key {
                        text_field(
                            ui,
                            theme,
                            &mut state.draft.llm.live.api_key,
                            key_hint,
                            300.0,
                        );
                    } else {
                        widgets::password_input(
                            ui,
                            theme,
                            &mut state.draft.llm.live.api_key,
                            key_hint,
                            300.0,
                        );
                    }
                    let toggle_key = if state.show_live_key {
                        "set_hide_key"
                    } else {
                        "set_show_key"
                    };
                    ui.checkbox(
                        &mut state.show_live_key,
                        RichText::new(ctx.t(toggle_key))
                            .size(11.5)
                            .color(theme.muted),
                    );
                    let clear =
                        widgets::ghost_button(ui, theme, ctx.t("set_brain_key_clear"), true);
                    if clear.clicked() {
                        state.draft.llm.live.api_key.clear();
                    }
                });
                hint_text(ui, theme, ctx.t("set_brain_key_hint"));
            });
            ui.end_row();

            // ── Warm session idle timeout ───────────────────────────────
            widgets::form_label(ui, theme, ctx.t("set_brain_idle"), "");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                ui.add(
                    egui::DragValue::new(&mut state.draft.llm.live.idle_close_s)
                        .range(LIVE_IDLE_CLOSE_MIN_S..=LIVE_IDLE_CLOSE_MAX_S)
                        .speed(1.0)
                        .suffix(" s"),
                );
                ui.label(
                    RichText::new(format!(
                        "{}–{} s",
                        LIVE_IDLE_CLOSE_MIN_S, LIVE_IDLE_CLOSE_MAX_S
                    ))
                    .size(10.5)
                    .color(theme.faint),
                );
            });
            ui.end_row();
        });
        ui.add_space(6.0);

        // Same-turn fallback is a sentence, so it gets a full-width checkbox
        // row instead of a 190 px grid label.
        ui.vertical(|ui| {
            ui.set_max_width(620.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            check(
                ui,
                theme,
                &mut state.draft.llm.live.fallback_same_turn,
                ctx.t("set_brain_fallback"),
            );
        });
        ui.add_space(4.0);
        hint_text(ui, theme, ctx.t("sec_brain_hint"));
    });
}

/// Spawn the Live handshake probe on a helper thread and report the outcome as
/// a toast. Never blocks the UI thread; refuses a second concurrent probe.
fn spawn_live_test(ctx: &Ctx, state: &mut SettingsUi) {
    if state.brain_test_running.swap(true, Ordering::SeqCst) {
        return;
    }
    let live = state.draft.llm.live.clone();
    let api_key = live.resolved_api_key(&state.draft.voice);
    let shared = ctx.shared.clone();
    let lang = ctx.lang;
    let running = state.brain_test_running.clone();
    let cfg = LiveSessionConfig {
        api_key,
        model: live.model.clone(),
        voice: live.voice.clone(),
        language_code: live.language_code.clone(),
        thinking_level: live.thinking_level.clone(),
        system_instruction: "Kamu Xyrion.".to_string(),
        tools: Vec::new(),
        context_tokens: live.context_tokens,
        history_turns: 0,
        ws_url: None,
        setup_timeout: std::time::Duration::from_secs(8),
    };
    let spawned = std::thread::Builder::new()
        .name("xyrion-live-test".into())
        .spawn(move || {
            let started = Instant::now();
            let result = match LiveSession::connect(cfg) {
                Ok(mut session) => {
                    session.close();
                    Ok(started.elapsed().as_millis() as u64)
                }
                Err(e) => Err(e),
            };
            // Clear the guard before the toast so a fast next click is allowed
            // and the button re-enables even when the toast is dismissed.
            running.store(false, Ordering::SeqCst);
            match result {
                Ok(ms) => with_shared(&shared, |s| {
                    s.toast(
                        format!("{} ({} ms)", crate::i18n::t(lang, "set_brain_test_ok"), ms),
                        false,
                    );
                }),
                Err(e) => with_shared(&shared, |s| {
                    s.toast(
                        format!("{}: {e}", crate::i18n::t(lang, "set_brain_test_fail")),
                        true,
                    );
                }),
            }
        });
    if spawned.is_err() {
        state.brain_test_running.store(false, Ordering::SeqCst);
        state.brain_testing = false;
        with_shared(ctx.shared, |s| {
            s.toast(
                format!(
                    "{}: {}",
                    crate::i18n::t(ctx.lang, "set_brain_test_fail"),
                    "could not start the probe thread"
                ),
                true,
            );
        });
    } else {
        state.brain_testing = true;
    }
}

// ─────────────────────────────── voice ──────────────────────────────────────

fn voice_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    widgets::section_card(
        ui,
        theme,
        ctx.t("sec_voice"),
        ctx.t("set_voice_hint"),
        |ui| {
            check(ui, theme, &mut state.draft.voice.enabled, ctx.t("enabled"));
            ui.add_space(6.0);
            let catalog = &ctx.snap.voice_catalog;

            // ── Default voice ────────────────────────────────────────────
            subhead(ui, theme, ctx.t("set_voice_tts_section"));
            grid("set_voice_default_grid").show(ui, |ui| {
                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_voice_preferred"),
                    ctx.t("set_voice_preferred_hint"),
                );
                let current = state.draft.voice.default_voice.trim().to_string();
                let selected_label = if current.is_empty() {
                    ctx.t("set_voice_none").to_string()
                } else if let Some(v) = catalog.iter().find(|v| v.id == current) {
                    voice_option_label(ctx, v)
                } else {
                    format!("{} {}", current, ctx.t("set_voice_current_missing"))
                };
                let mut picked_voice: Option<String> = None;
                widgets::combo(
                    ui,
                    theme,
                    "set_voice_preferred",
                    430.0,
                    &selected_label,
                    |ui| {
                        if !current.is_empty() && !catalog.iter().any(|v| v.id == current) {
                            let resp = ui.selectable_label(
                                true,
                                RichText::new(format!(
                                    "{} {}",
                                    current,
                                    ctx.t("set_voice_current_missing")
                                ))
                                .size(12.5)
                                .color(theme.muted),
                            );
                            if resp.clicked() {
                                picked_voice = Some(current.clone());
                            }
                        }
                        let resp = ui.selectable_label(
                            current.is_empty(),
                            RichText::new(ctx.t("set_voice_none"))
                                .size(12.5)
                                .color(theme.text),
                        );
                        if resp.clicked() {
                            picked_voice = Some(String::new());
                        }
                        for v in catalog {
                            let resp = ui.selectable_label(
                                v.id == current,
                                RichText::new(voice_option_label(ctx, v))
                                    .size(12.5)
                                    .color(theme.text),
                            );
                            if resp.clicked() {
                                picked_voice = Some(v.id.clone());
                            }
                        }
                    },
                );
                if let Some(picked) = picked_voice {
                    apply_preferred_voice_pick(&mut state.draft.voice, &picked);
                }
                ui.end_row();

                // Engine order presets (plus "custom" when the draft chain
                // matches none of them). Picking a voice above already moved
                // its provider first; this combo sets the full fallback chain.
                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_tts_engine_order"),
                    ctx.t("set_tts_order_hint"),
                );
                let chain = state.draft.voice.effective_tts_order();
                let presets = tts_order_presets(ctx);
                let selected_label = presets
                    .iter()
                    .find(|(preset, _)| *preset == chain)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| ctx.t("tts_order_custom").to_string());
                let mut chosen: Option<Vec<TtsProvider>> = None;
                widgets::combo(
                    ui,
                    theme,
                    "set_tts_engine_order",
                    300.0,
                    &selected_label,
                    |ui| {
                        for (preset, label) in &presets {
                            let selected = *preset == chain;
                            let resp = ui.selectable_label(
                                selected,
                                RichText::new(label).size(12.5).color(theme.text),
                            );
                            if resp.clicked() {
                                chosen = Some(preset.clone());
                            }
                        }
                    },
                );
                if let Some(preset) = chosen {
                    state.draft.voice.set_tts_order_chain(&preset);
                }
                ui.end_row();
            });
            ui.add_space(4.0);

            let current = state.draft.voice.default_voice.trim().to_string();
            let provider_key = if current.is_empty() {
                "set_voice_provider_legacy"
            } else if let Some(v) = catalog.iter().find(|v| v.id == current) {
                match v.provider.as_str() {
                    "google" => "set_voice_provider_google",
                    "edge" => "set_voice_provider_edge",
                    _ => "set_voice_provider_piper",
                }
            } else if current.starts_with("google:") {
                "set_voice_provider_google"
            } else if current.starts_with("edge:") {
                "set_voice_provider_edge"
            } else {
                "set_voice_provider_piper"
            };
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new(ctx.t("set_voice_provider_info"))
                        .size(10.5)
                        .color(theme.faint),
                );
                ui.label(
                    RichText::new(ctx.t(provider_key))
                        .size(11.0)
                        .color(theme.muted),
                );
            });
            let chain_preview = tts_chain_preview(ctx, &state.draft.voice);
            hint_text(ui, theme, &chain_preview);
            hint_text(ui, theme, ctx.t("set_voice_fallback_hint"));
            hint_text(ui, theme, ctx.t("set_tts_voice_note"));
            if current.is_empty() {
                // Legacy Piper model path is selected; nothing to warn about.
            } else if catalog.is_empty() {
                hint_text(ui, theme, ctx.t("set_voice_catalog_missing"));
            } else {
                match catalog.iter().find(|v| v.id == current) {
                    Some(v) if !v.installed => {
                        let msg = match v.provider.as_str() {
                            "edge" => ctx.t("set_voice_not_installed_edge"),
                            "google" => ctx.t("set_voice_not_installed_google"),
                            _ => ctx.t("set_voice_not_installed_warn"),
                        };
                        widgets::banner(ui, theme, msg, widgets::BannerKind::Warn);
                    }
                    None => {
                        widgets::banner(
                            ui,
                            theme,
                            ctx.t("set_voice_unknown_warn"),
                            widgets::BannerKind::Warn,
                        );
                    }
                    Some(_) => {}
                }
            }

            // ── Per-language voice mappings ──────────────────────────────
            ui.add_space(10.0);
            subhead(ui, theme, ctx.t("set_voice_lang_voices"));
            hint_text(ui, theme, ctx.t("set_voice_lang_hint"));
            ui.add_space(4.0);
            if state.language_voices.is_empty() {
                ui.label(
                    RichText::new(ctx.t("set_voice_lang_empty"))
                        .size(11.5)
                        .italics()
                        .color(theme.faint),
                );
            }
            let mut remove_row: Option<usize> = None;
            let rows = state.language_voices.len();
            for r in 0..rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    ui.add(
                        TextEdit::singleline(&mut state.language_voices[r].0)
                            .hint_text(
                                RichText::new(ctx.t("set_voice_lang_code_hint"))
                                    .size(11.0)
                                    .color(theme.faint),
                            )
                            .desired_width(90.0)
                            .font(egui::FontId::new(12.5, egui::FontFamily::Monospace))
                            .margin(Margin::symmetric(8, 5))
                            .text_color(theme.text),
                    );
                    let current_id = state.language_voices[r].1.trim().to_string();
                    let selected_label = if current_id.is_empty() {
                        ctx.t("set_voice_none").to_string()
                    } else if let Some(v) = catalog.iter().find(|v| v.id == current_id) {
                        voice_option_label(ctx, v)
                    } else {
                        format!("{} {}", current_id, ctx.t("set_voice_current_missing"))
                    };
                    let combo_id = format!("set_voice_lang_voice_{r}");
                    widgets::combo(ui, theme, &combo_id, 380.0, &selected_label, |ui| {
                        if !current_id.is_empty() && !catalog.iter().any(|v| v.id == current_id) {
                            ui.selectable_value(
                                &mut state.language_voices[r].1,
                                current_id.clone(),
                                RichText::new(format!(
                                    "{} {}",
                                    current_id,
                                    ctx.t("set_voice_current_missing")
                                ))
                                .size(12.5)
                                .color(theme.muted),
                            );
                        }
                        ui.selectable_value(
                            &mut state.language_voices[r].1,
                            String::new(),
                            RichText::new(ctx.t("set_voice_none"))
                                .size(12.5)
                                .color(theme.text),
                        );
                        for v in catalog {
                            ui.selectable_value(
                                &mut state.language_voices[r].1,
                                v.id.clone(),
                                RichText::new(voice_option_label(ctx, v))
                                    .size(12.5)
                                    .color(theme.text),
                            );
                        }
                    });
                    let del =
                        widgets::icon_button(ui, theme, "✕", ctx.t("set_voice_remove_mapping"));
                    if del.clicked() {
                        remove_row = Some(r);
                    }
                });
            }
            if let Some(r) = remove_row {
                if r < state.language_voices.len() {
                    state.language_voices.remove(r);
                }
            }
            let add = widgets::ghost_button(
                ui,
                theme,
                &format!("+ {}", ctx.t("set_voice_add_mapping")),
                true,
            );
            if add.clicked() {
                let default_id = state.draft.voice.default_voice.trim().to_string();
                state.language_voices.push((String::new(), default_id));
            }

            // ── Voice catalog ────────────────────────────────────────────
            ui.add_space(10.0);
            subhead(ui, theme, ctx.t("set_voice_catalog"));
            hint_text(ui, theme, ctx.t("set_voice_catalog_hint"));
            hint_text(ui, theme, ctx.t("set_voice_google_hint"));
            hint_text(ui, theme, ctx.t("set_voice_edge_hint"));
            ui.add_space(5.0);
            if catalog.is_empty() {
                ui.label(
                    RichText::new(ctx.t("set_voice_catalog_missing"))
                        .size(11.5)
                        .italics()
                        .color(theme.faint),
                );
            } else {
                ScrollArea::vertical()
                    .id_salt("set_voice_catalog_scroll")
                    .max_height(230.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for v in catalog {
                            Frame::new()
                                .fill(theme.card)
                                .stroke(Stroke::new(1.0, theme.border))
                                .corner_radius(CornerRadius::same(9))
                                .inner_margin(Margin::symmetric(10, 7))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        let dot_color = if v.installed {
                                            theme.success
                                        } else {
                                            theme.faint
                                        };
                                        widgets::dot(ui, dot_color, 9.0);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            ui.label(
                                                RichText::new(&v.label)
                                                    .size(12.5)
                                                    .color(theme.text),
                                            );
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} · {} · {}",
                                                    v.id, v.language, v.provider
                                                ))
                                                .size(10.0)
                                                .monospace()
                                                .color(theme.faint),
                                            );
                                        });
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                if v.provider == "google" {
                                                    let (text, color) = if v.installed {
                                                        (
                                                            ctx.t("set_voice_status_google_ready"),
                                                            theme.success,
                                                        )
                                                    } else {
                                                        (
                                                            ctx.t(
                                                                "set_voice_status_google_missing",
                                                            ),
                                                            theme.warn,
                                                        )
                                                    };
                                                    ui.label(
                                                        RichText::new(text).size(10.0).color(color),
                                                    );
                                                } else if v.provider == "edge" {
                                                    let (text, color) = if v.installed {
                                                        (
                                                            ctx.t("set_voice_status_edge_ready"),
                                                            theme.success,
                                                        )
                                                    } else {
                                                        (
                                                            ctx.t("set_voice_status_edge_missing"),
                                                            theme.warn,
                                                        )
                                                    };
                                                    ui.label(
                                                        RichText::new(text).size(10.0).color(color),
                                                    );
                                                } else if v.installed {
                                                    let text = if v.downloadable {
                                                        ctx.t("set_voice_status_installed")
                                                    } else {
                                                        ctx.t("set_voice_status_local")
                                                    };
                                                    ui.label(
                                                        RichText::new(text)
                                                            .size(10.0)
                                                            .color(theme.success),
                                                    );
                                                } else {
                                                    if v.downloadable {
                                                        let dl = widgets::ghost_button(
                                                            ui,
                                                            theme,
                                                            ctx.t("set_voice_download"),
                                                            true,
                                                        );
                                                        if dl.clicked() {
                                                            let _ = ctx.tx.send(
                                                                BackendMsg::DownloadVoice {
                                                                    voice_id: v.id.clone(),
                                                                },
                                                            );
                                                            ui.ctx().request_repaint_after(
                                                                std::time::Duration::from_millis(
                                                                    150,
                                                                ),
                                                            );
                                                        }
                                                    }
                                                    ui.label(
                                                        RichText::new(
                                                            ctx.t("set_voice_status_available"),
                                                        )
                                                        .size(10.0)
                                                        .color(theme.muted),
                                                    );
                                                }
                                            },
                                        );
                                    });
                                });
                            ui.add_space(5.0);
                        }
                    });
            }

            // ── Speech recognition (STT) ─────────────────────────────────
            ui.add_space(10.0);
            subhead(ui, theme, ctx.t("set_voice_stt_section"));
            grid("set_voice_grid").show(ui, |ui| {
                // ── Primary cloud STT (auto: Groq → Gemini → local) ──────
                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_stt_engine"),
                    ctx.t("set_stt_engine_hint"),
                );
                let provider = state.draft.voice.stt_provider.trim().to_ascii_lowercase();
                let provider_label = match provider.as_str() {
                    "gemini" => ctx.t("set_stt_engine_gemini"),
                    "groq" => ctx.t("set_stt_engine_groq"),
                    "local" => ctx.t("set_stt_engine_local"),
                    _ => ctx.t("set_stt_engine_auto"),
                };
                widgets::combo(ui, theme, "set_stt_engine", 300.0, provider_label, |ui| {
                    for (value, key) in [
                        ("auto", "set_stt_engine_auto"),
                        ("groq", "set_stt_engine_groq"),
                        ("gemini", "set_stt_engine_gemini"),
                        ("local", "set_stt_engine_local"),
                    ] {
                        ui.selectable_value(
                            &mut state.draft.voice.stt_provider,
                            value.to_string(),
                            RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                        );
                    }
                });
                ui.end_row();

                // ── Gemini Live streaming (v0.13) ────────────────────────
                widgets::form_label(ui, theme, ctx.t("set_stt_live"), ctx.t("set_stt_live_hint"));
                let live = state.draft.voice.stt_live.trim().to_ascii_lowercase();
                let live_label = match live.as_str() {
                    "on" => ctx.t("set_stt_live_on"),
                    "off" => ctx.t("set_stt_live_off"),
                    _ => ctx.t("set_stt_live_auto"),
                };
                widgets::combo(ui, theme, "set_stt_live", 300.0, live_label, |ui| {
                    for (value, key) in [
                        ("auto", "set_stt_live_auto"),
                        ("on", "set_stt_live_on"),
                        ("off", "set_stt_live_off"),
                    ] {
                        ui.selectable_value(
                            &mut state.draft.voice.stt_live,
                            value.to_string(),
                            RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                        );
                    }
                });
                ui.end_row();

                // Gemini key (masked, optional show).
                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_stt_gemini_key"),
                    ctx.t("set_stt_gemini_key_hint"),
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if state.show_gemini_key {
                        text_field(
                            ui,
                            theme,
                            &mut state.draft.voice.stt_gemini_api_key,
                            "AIza… (or env GEMINI_API_KEY)",
                            300.0,
                        );
                    } else {
                        widgets::password_input(
                            ui,
                            theme,
                            &mut state.draft.voice.stt_gemini_api_key,
                            "AIza… (or env GEMINI_API_KEY)",
                            300.0,
                        );
                    }
                    let toggle_key = if state.show_gemini_key {
                        "set_hide_key"
                    } else {
                        "set_show_key"
                    };
                    ui.checkbox(
                        &mut state.show_gemini_key,
                        RichText::new(ctx.t(toggle_key))
                            .size(11.5)
                            .color(theme.muted),
                    );
                });
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_stt_gemini_model"), "");
                text_field(
                    ui,
                    theme,
                    &mut state.draft.voice.stt_gemini_model,
                    "gemini-transcribe-1",
                    300.0,
                );
                ui.end_row();

                // Groq key (masked, optional show).
                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_stt_groq_key"),
                    ctx.t("set_stt_groq_key_hint"),
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if state.show_groq_key {
                        text_field(
                            ui,
                            theme,
                            &mut state.draft.voice.stt_groq_api_key,
                            "gsk_… (or env GROQ_API_KEY)",
                            300.0,
                        );
                    } else {
                        widgets::password_input(
                            ui,
                            theme,
                            &mut state.draft.voice.stt_groq_api_key,
                            "gsk_… (or env GROQ_API_KEY)",
                            300.0,
                        );
                    }
                    let toggle_key = if state.show_groq_key {
                        "set_hide_key"
                    } else {
                        "set_show_key"
                    };
                    ui.checkbox(
                        &mut state.show_groq_key,
                        RichText::new(ctx.t(toggle_key))
                            .size(11.5)
                            .color(theme.muted),
                    );
                });
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_stt_groq_model"), "");
                text_field(
                    ui,
                    theme,
                    &mut state.draft.voice.stt_groq_model,
                    "whisper-large-v3",
                    300.0,
                );
                ui.end_row();

                // Custom vocabulary (Gemini custom_vocabulary / Groq prompt).
                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_stt_vocabulary"),
                    ctx.t("set_stt_vocabulary_hint"),
                );
                ui.add(
                    TextEdit::multiline(&mut state.stt_vocab_text)
                        .desired_width(430.0)
                        .desired_rows(3)
                        .font(egui::FontId::new(12.0, egui::FontFamily::Monospace))
                        .margin(Margin::symmetric(9, 7))
                        .text_color(theme.text),
                );
                ui.end_row();

                // ── Local Whisper fallback ───────────────────────────────
                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_stt_model"),
                    ctx.t("set_stt_model_hint"),
                );
                text_field(
                    ui,
                    theme,
                    &mut state.draft.voice.stt_model,
                    "~/.local/share/xyrion/models/ggml-small-q5_1.bin",
                    430.0,
                );
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_stt_language"),
                    ctx.t("set_stt_language_hint"),
                );
                let stt_lang_label = match state.draft.voice.stt_language.as_str() {
                    "id" => ctx.t("lang_id"),
                    "en" => ctx.t("lang_en"),
                    _ => ctx.t("set_stt_auto"),
                };
                widgets::combo(ui, theme, "set_stt_language", 230.0, stt_lang_label, |ui| {
                    for (value, key) in [
                        ("auto", "set_stt_auto"),
                        ("id", "lang_id"),
                        ("en", "lang_en"),
                    ] {
                        ui.selectable_value(
                            &mut state.draft.voice.stt_language,
                            value.to_string(),
                            RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                        );
                    }
                });
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_stt_initial_prompt"),
                    ctx.t("set_stt_initial_prompt_hint"),
                );
                text_field(
                    ui,
                    theme,
                    &mut state.draft.voice.stt_initial_prompt,
                    "Halo, ini percakapan bahasa Indonesia dan Inggris.",
                    480.0,
                );
                ui.end_row();
            });
            ui.add_space(4.0);
            hint_text(ui, theme, ctx.t("set_stt_cloud_hint"));

            // ── Speech output tuning (TTS) ───────────────────────────────
            ui.add_space(8.0);
            subhead(ui, theme, ctx.t("set_tts_tuning"));
            grid("set_voice_tts_grid").show(ui, |ui| {
                widgets::form_label(ui, theme, ctx.t("set_tts_speed"), "");
                ui.add(
                    egui::Slider::new(&mut state.draft.voice.tts_speed, 0.5..=2.0)
                        .fixed_decimals(2)
                        .show_value(true),
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_volume"), "");
                ui.add(
                    egui::Slider::new(&mut state.draft.voice.volume, 0.0..=1.0)
                        .fixed_decimals(2)
                        .show_value(true),
                );
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_voice_edge_binary"),
                    ctx.t("set_voice_edge_binary_hint"),
                );
                text_field(
                    ui,
                    theme,
                    &mut state.draft.voice.edge_binary,
                    "edge-tts",
                    240.0,
                );
                ui.end_row();
            });

            // ── Legacy Piper settings ────────────────────────────────────
            ui.add_space(8.0);
            egui::CollapsingHeader::new(
                RichText::new(ctx.t("set_voice_legacy"))
                    .size(12.0)
                    .strong()
                    .color(theme.muted),
            )
            .id_salt("set_voice_legacy_header")
            .default_open(false)
            .show_background(false)
            .show(ui, |ui| {
                hint_text(ui, theme, ctx.t("set_voice_legacy_hint"));
                grid("set_voice_legacy_grid").show(ui, |ui| {
                    widgets::form_label(ui, theme, ctx.t("set_tts_binary"), "");
                    text_field(ui, theme, &mut state.draft.voice.tts_binary, "piper", 240.0);
                    ui.end_row();

                    widgets::form_label(ui, theme, ctx.t("set_tts_model"), "");
                    text_field(
                        ui,
                        theme,
                        &mut state.draft.voice.tts_model,
                        "~/.local/share/xyrion/models/piper/id_ID-news_tts-medium.onnx",
                        430.0,
                    );
                    ui.end_row();
                });
            });

            ui.add_space(10.0);
            subhead(ui, theme, ctx.t("set_audio_section"));
            grid("set_audio_grid").show(ui, |ui| {
                widgets::form_label(ui, theme, ctx.t("set_input_device"), "");
                text_field(
                    ui,
                    theme,
                    &mut state.draft.audio.input_device,
                    ctx.t("set_device_default"),
                    300.0,
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_output_device"), "");
                text_field(
                    ui,
                    theme,
                    &mut state.draft.audio.output_device,
                    ctx.t("set_device_default"),
                    300.0,
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_vad_threshold"), "");
                ui.add(
                    egui::Slider::new(&mut state.draft.audio.vad_threshold, 0.005..=0.2)
                        .fixed_decimals(3)
                        .show_value(true),
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_silence_ms"), "");
                ui.add(
                    egui::DragValue::new(&mut state.draft.audio.silence_ms)
                        .range(100..=10_000)
                        .speed(25.0)
                        .suffix(" ms"),
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_max_record_ms"), "");
                ui.add(
                    egui::DragValue::new(&mut state.draft.audio.max_record_ms)
                        .range(1_000..=120_000)
                        .speed(500.0)
                        .suffix(" ms"),
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_follow_up_ms"), "");
                ui.add(
                    egui::DragValue::new(&mut state.draft.audio.follow_up_ms)
                        .range(0..=60_000)
                        .speed(250.0)
                        .suffix(" ms"),
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_barge_in"), "");
                check(ui, theme, &mut state.draft.audio.barge_in, ctx.t("enabled"));
                ui.end_row();
            });

            ui.add_space(10.0);
            subhead(ui, theme, ctx.t("set_wake_section"));
            grid("set_wake_grid").show(ui, |ui| {
                widgets::form_label(ui, theme, ctx.t("set_wake_enabled"), "");
                check(
                    ui,
                    theme,
                    &mut state.draft.audio.wake_enabled,
                    ctx.t("enabled"),
                );
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_wake_engine"),
                    ctx.t("set_wake_engine_hint"),
                );
                let wake_engine = state.draft.audio.wake_engine.trim().to_ascii_lowercase();
                let wake_engine_label = match wake_engine.as_str() {
                    "kws" => ctx.t("set_wake_engine_kws"),
                    "custom" => ctx.t("set_wake_engine_custom"),
                    "whisper" => ctx.t("set_wake_engine_whisper"),
                    _ => ctx.t("set_wake_engine_auto"),
                };
                widgets::combo(
                    ui,
                    theme,
                    "set_wake_engine",
                    300.0,
                    wake_engine_label,
                    |ui| {
                        for (value, key) in [
                            ("auto", "set_wake_engine_auto"),
                            ("kws", "set_wake_engine_kws"),
                            ("custom", "set_wake_engine_custom"),
                            ("whisper", "set_wake_engine_whisper"),
                        ] {
                            ui.selectable_value(
                                &mut state.draft.audio.wake_engine,
                                value.to_string(),
                                RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                            );
                        }
                    },
                );
                ui.end_row();

                // Post-wake phrase verification: strict (default/recommended),
                // lenient, or off (legacy; can accept random speech).
                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_wake_phrase_verify"),
                    ctx.t("set_wake_verify_hint"),
                );
                let verify_mode = state.draft.audio.wake_verify.trim().to_ascii_lowercase();
                let verify_label = match verify_mode.as_str() {
                    "lenient" => ctx.t("set_wake_verify_lenient"),
                    "off" => ctx.t("set_wake_verify_off"),
                    _ => ctx.t("set_wake_verify_strict"),
                };
                widgets::combo(
                    ui,
                    theme,
                    "set_wake_phrase_verify",
                    340.0,
                    verify_label,
                    |ui| {
                        for (value, key) in [
                            ("strict", "set_wake_verify_strict"),
                            ("lenient", "set_wake_verify_lenient"),
                            ("off", "set_wake_verify_off"),
                        ] {
                            ui.selectable_value(
                                &mut state.draft.audio.wake_verify,
                                value.to_string(),
                                RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                            );
                        }
                    },
                );
                ui.end_row();

                // Verify via cloud/local. Only used while phrase verification
                // runs above; greyed out (with an explanatory hint below the
                // grid) when verification is Off.
                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_wake_verify_via"),
                    ctx.t("set_wake_verify_cloud_hint"),
                );
                let verify_off = state
                    .draft
                    .audio
                    .wake_verify
                    .trim()
                    .eq_ignore_ascii_case("off");
                let wake_cloud = state
                    .draft
                    .voice
                    .wake_verify_cloud
                    .trim()
                    .to_ascii_lowercase();
                let wake_cloud_label = match wake_cloud.as_str() {
                    "off" => ctx.t("set_wake_verify_cloud_off"),
                    _ => ctx.t("set_wake_verify_cloud_always"),
                };
                ui.add_enabled_ui(!verify_off, |ui| {
                    widgets::combo(
                        ui,
                        theme,
                        "set_wake_verify_cloud",
                        340.0,
                        wake_cloud_label,
                        |ui| {
                            for (value, key) in [
                                ("always", "set_wake_verify_cloud_always"),
                                ("off", "set_wake_verify_cloud_off"),
                            ] {
                                ui.selectable_value(
                                    &mut state.draft.voice.wake_verify_cloud,
                                    value.to_string(),
                                    RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                                );
                            }
                        },
                    );
                });
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_wake_phrase"), "");
                text_field(
                    ui,
                    theme,
                    &mut state.draft.audio.wake_phrase,
                    "hey xiryuu",
                    280.0,
                );
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_wake_kws_threshold"),
                    ctx.t("set_wake_kws_threshold_hint"),
                );
                ui.add(
                    egui::Slider::new(&mut state.draft.audio.wake_kws_threshold, 0.05..=0.8)
                        .fixed_decimals(2)
                        .show_value(true),
                );
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_wake_model"),
                    ctx.t("set_wake_model_hint"),
                );
                text_field(
                    ui,
                    theme,
                    &mut state.draft.audio.wake_model,
                    "~/.local/share/xyrion/models/ggml-tiny-q5_1.bin",
                    430.0,
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_wake_threshold"), "");
                ui.add(
                    egui::Slider::new(&mut state.draft.audio.wake_threshold, 0.05..=1.0)
                        .fixed_decimals(2)
                        .show_value(true),
                );
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_wake_kws_model_dir"),
                    ctx.t("set_wake_kws_model_dir_hint"),
                );
                text_field(
                    ui,
                    theme,
                    &mut state.draft.audio.wake_kws_model_dir,
                    "~/.local/share/xyrion/models/kws",
                    430.0,
                );
                ui.end_row();
            });
            // Show the verification explanation inline (not only as the row's
            // hover tooltip), then a warning banner when verification is off.
            hint_text(ui, theme, ctx.t("set_wake_verify_hint"));
            if state
                .draft
                .audio
                .wake_verify
                .trim()
                .eq_ignore_ascii_case("off")
            {
                ui.add_space(4.0);
                hint_text(ui, theme, ctx.t("set_wake_verify_via_unused"));
                widgets::banner(
                    ui,
                    theme,
                    ctx.t("set_wake_verify_off_warn"),
                    widgets::BannerKind::Warn,
                );
            }
            hint_text(ui, theme, ctx.t("set_wake_note"));

            // Personal wake-word training lives right after the Audio & wake
            // controls (still inside the Voice & wake card).
            ui.add_space(10.0);
            wake_train::section(ui, ctx, state);
        },
    );
}

// ─────────────────────────────── permissions ────────────────────────────────

fn permissions_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    widgets::section_card(
        ui,
        theme,
        ctx.t("sec_permissions"),
        ctx.t("perm_intro"),
        |ui| {
            widgets::banner(
                ui,
                theme,
                ctx.t("perm_safety_note"),
                widgets::BannerKind::Warn,
            );
            ui.add_space(8.0);
            grid("set_permissions_grid").show(ui, |ui| {
                perm_row(
                    ui,
                    ctx,
                    "perm_file_read",
                    ctx.t("perm_file_read"),
                    &mut state.draft.permissions.file_read,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_file_write",
                    ctx.t("perm_file_write"),
                    &mut state.draft.permissions.file_write,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_bash",
                    ctx.t("perm_bash"),
                    &mut state.draft.permissions.bash,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_web",
                    ctx.t("perm_web"),
                    &mut state.draft.permissions.web,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_browser",
                    ctx.t("perm_browser"),
                    &mut state.draft.permissions.browser,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_skill_run",
                    ctx.t("perm_skill_run"),
                    &mut state.draft.permissions.skill_run,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_skill_manage",
                    ctx.t("perm_skill_manage"),
                    &mut state.draft.permissions.skill_manage,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_system",
                    ctx.t("perm_system"),
                    &mut state.draft.permissions.system,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_jobs",
                    ctx.t("perm_jobs"),
                    &mut state.draft.permissions.jobs,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_overlay",
                    ctx.t("perm_overlay"),
                    &mut state.draft.permissions.overlay,
                );
                perm_row(
                    ui,
                    ctx,
                    "perm_inbox",
                    ctx.t("perm_inbox"),
                    &mut state.draft.permissions.inbox,
                );
            });
        },
    );
}

// ─────────────────────────────── workspace ──────────────────────────────────

fn workspace_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    widgets::section_card(ui, theme, ctx.t("sec_workspace"), "", |ui| {
        grid("set_workspace_grid").show(ui, |ui| {
            widgets::form_label(
                ui,
                theme,
                ctx.t("set_workspace_root"),
                ctx.t("set_workspace_root_hint"),
            );
            text_field(ui, theme, &mut state.draft.workspace.root, "~", 260.0);
            ui.end_row();

            widgets::form_label(
                ui,
                theme,
                ctx.t("set_sensitive_paths"),
                ctx.t("set_sensitive_paths_hint"),
            );
            ui.add(
                TextEdit::multiline(&mut state.sensitive_paths)
                    .desired_width(420.0)
                    .desired_rows(7)
                    .font(egui::FontId::new(12.0, egui::FontFamily::Monospace))
                    .margin(Margin::symmetric(9, 7))
                    .text_color(theme.text),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_bash_timeout"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.workspace.bash_timeout_s)
                    .range(1..=600)
                    .speed(1.0)
                    .suffix(" s"),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_max_output"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.workspace.max_output_chars)
                    .range(100..=500_000)
                    .speed(500.0),
            );
            ui.end_row();
        });
        ui.add_space(4.0);
        hint_text(ui, theme, ctx.t("set_workspace_root_hint"));
        hint_text(ui, theme, ctx.t("set_sensitive_paths_hint"));
    });
}

// ─────────────────────── skills / memory / jobs ─────────────────────────────

fn skills_memory_jobs_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    widgets::section_card(ui, theme, ctx.t("sec_skills_memory"), "", |ui| {
        subhead(ui, theme, ctx.t("tab_skills"));
        grid("set_skills_grid").show(ui, |ui| {
            widgets::form_label(ui, theme, ctx.t("set_skills_auto_create"), "");
            check(
                ui,
                theme,
                &mut state.draft.skills.auto_create,
                ctx.t("enabled"),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_skills_auto_update"), "");
            check(
                ui,
                theme,
                &mut state.draft.skills.auto_update,
                ctx.t("enabled"),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_skills_timeout"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.skills.timeout_s)
                    .range(1..=600)
                    .speed(1.0)
                    .suffix(" s"),
            );
            ui.end_row();
        });
        hint_text(ui, theme, ctx.t("set_skills_note"));
        ui.add_space(8.0);

        subhead(ui, theme, ctx.t("tab_memory"));
        grid("set_memory_grid").show(ui, |ui| {
            widgets::form_label(ui, theme, ctx.t("set_memory_enabled"), "");
            check(ui, theme, &mut state.draft.memory.enabled, ctx.t("enabled"));
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_memory_auto_extract"), "");
            check(
                ui,
                theme,
                &mut state.draft.memory.auto_extract,
                ctx.t("enabled"),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_memory_max_prompt_facts"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.memory.max_prompt_facts)
                    .range(1..=1000)
                    .speed(1.0),
            );
            ui.end_row();
        });
        ui.add_space(8.0);

        subhead(ui, theme, ctx.t("set_jobs_section"));
        grid("set_jobs_grid").show(ui, |ui| {
            widgets::form_label(ui, theme, ctx.t("set_jobs_enabled"), "");
            check(ui, theme, &mut state.draft.jobs.enabled, ctx.t("enabled"));
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_jobs_poll"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.jobs.poll_interval_ms)
                    .range(50..=5_000)
                    .speed(10.0)
                    .suffix(" ms"),
            );
            ui.end_row();
        });
        hint_text(ui, theme, ctx.t("set_jobs_defaults_hint"));
        grid("set_jobs_alerts_grid").show(ui, |ui| {
            widgets::form_label(ui, theme, ctx.t("set_jobs_notify"), "");
            check(
                ui,
                theme,
                &mut state.draft.jobs.notify_desktop,
                ctx.t("enabled"),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_jobs_sound"), "");
            check(ui, theme, &mut state.draft.jobs.sound, ctx.t("enabled"));
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_jobs_speak"), "");
            check(ui, theme, &mut state.draft.jobs.speak, ctx.t("enabled"));
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_jobs_open_window"), "");
            check(
                ui,
                theme,
                &mut state.draft.jobs.open_window,
                ctx.t("enabled"),
            );
            ui.end_row();
        });
        grid("set_jobs_policy_grid").show(ui, |ui| {
            widgets::form_label(ui, theme, ctx.t("set_jobs_ask_timeout"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.jobs.ask_timeout_s)
                    .range(0..=86_400)
                    .speed(10.0)
                    .suffix(" s"),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_jobs_catch_up"), "");
            let policy_now = state.draft.jobs.catch_up_policy();
            widgets::combo(
                ui,
                theme,
                "set_jobs_catch_up",
                240.0,
                catch_up_label(ctx, policy_now),
                |ui| {
                    for policy in ["once", "skip"] {
                        if ui
                            .selectable_label(
                                policy_now == policy,
                                RichText::new(catch_up_label(ctx, policy))
                                    .size(12.5)
                                    .color(theme.text),
                            )
                            .clicked()
                        {
                            state.draft.jobs.catch_up = policy.to_string();
                        }
                    }
                },
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_jobs_history_limit"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.jobs.history_limit)
                    .range(0..=5_000)
                    .speed(1.0),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_jobs_inbox_limit"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.jobs.inbox_limit)
                    .range(20..=2_000)
                    .speed(1.0),
            );
            ui.end_row();
        });
        hint_text(ui, theme, ctx.t("set_jobs_ask_timeout_hint"));
        hint_text(ui, theme, ctx.t("set_jobs_catch_up_hint"));
        hint_text(ui, theme, ctx.t("set_jobs_history_limit_hint"));
        hint_text(ui, theme, ctx.t("set_jobs_inbox_limit_hint"));
        hint_text(ui, theme, ctx.t("set_jobs_note"));
    });
}

// ─────────────────────────────── MCP servers ────────────────────────────────

fn mcp_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    widgets::section_card(ui, theme, ctx.t("sec_mcp"), "", |ui| {
        widgets::banner(ui, theme, ctx.t("set_mcp_hint"), widgets::BannerKind::Info);
        ui.add_space(8.0);
        state.ensure_aux();
        if state.draft.mcp.servers.is_empty() {
            ui.label(
                RichText::new(ctx.t("set_mcp_empty"))
                    .size(12.0)
                    .italics()
                    .color(theme.faint),
            );
        }
        let mut remove_idx: Option<usize> = None;
        let count = state.draft.mcp.servers.len();
        for i in 0..count {
            let title = {
                let name = state.draft.mcp.servers[i].name.trim();
                if name.is_empty() {
                    format!("{} #{}", ctx.t("set_mcp_new_name"), i + 1)
                } else {
                    name.to_string()
                }
            };
            Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(1.0, theme.border))
                .corner_radius(CornerRadius::same(11))
                .inner_margin(Margin::symmetric(13, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&title).size(13.0).strong().color(theme.text));
                        ui.add_space(4.0);
                        check(
                            ui,
                            theme,
                            &mut state.draft.mcp.servers[i].enabled,
                            ctx.t("enabled"),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let del = widgets::danger_button(ui, theme, ctx.t("remove"), true);
                            if del.clicked() {
                                remove_idx = Some(i);
                            }
                        });
                    });
                    ui.add_space(6.0);
                    grid(&format!("set_mcp_grid_{i}")).show(ui, |ui| {
                        widgets::form_label(ui, theme, ctx.t("set_mcp_name"), "");
                        text_field(
                            ui,
                            theme,
                            &mut state.draft.mcp.servers[i].name,
                            "donsetch",
                            240.0,
                        );
                        ui.end_row();

                        widgets::form_label(ui, theme, ctx.t("set_mcp_command"), "");
                        text_field(
                            ui,
                            theme,
                            &mut state.draft.mcp.servers[i].command,
                            "donsetch",
                            300.0,
                        );
                        ui.end_row();

                        widgets::form_label(ui, theme, ctx.t("set_mcp_args"), "");
                        text_field(ui, theme, &mut state.mcp_args[i], "mcp", 300.0);
                        ui.end_row();

                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("set_mcp_allowlist"),
                            ctx.t("set_mcp_allow_hint"),
                        );
                        text_field(
                            ui,
                            theme,
                            &mut state.mcp_allow[i],
                            ctx.t("set_mcp_allow_hint"),
                            420.0,
                        );
                        ui.end_row();
                    });
                });
            ui.add_space(8.0);
        }
        if let Some(idx) = remove_idx {
            if idx < state.draft.mcp.servers.len() {
                state.draft.mcp.servers.remove(idx);
                state.sync_aux();
            }
        }
        let add = widgets::ghost_button(ui, theme, &format!("+ {}", ctx.t("set_mcp_add")), true);
        if add.clicked() {
            let base = ctx.t("set_mcp_new_name");
            let mut n = state.draft.mcp.servers.len() + 1;
            let mut name = format!("{base}-{n}");
            while state.draft.mcp.servers.iter().any(|s| s.name == name) {
                n += 1;
                name = format!("{base}-{n}");
            }
            let mut server = McpServerConfig::default();
            server.name = name;
            server.command = String::new();
            server.args = vec!["mcp".into()];
            state.draft.mcp.servers.push(server);
            state.sync_aux();
        }
    });
}

// ─────────────────────────────── updates ────────────────────────────────────

fn updates_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    let update = &ctx.snap.update;
    widgets::section_card(
        ui,
        theme,
        ctx.t("sec_updates"),
        ctx.t("set_updates_hint"),
        |ui| {
            let version = crate::version();
            let sha = crate::git_sha().trim();
            let short_sha: String = sha.chars().take(7).collect();
            let version_line = if short_sha.is_empty() {
                format!("v{} · {}", version, ctx.t("set_updates_local_build"))
            } else {
                format!("v{} · {}", version, short_sha)
            };
            grid("set_updates_grid").show(ui, |ui| {
                widgets::form_label(ui, theme, ctx.t("set_updates_current"), "");
                ui.label(
                    RichText::new(&version_line)
                        .size(12.5)
                        .monospace()
                        .color(theme.text),
                );
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_updates_channel"),
                    ctx.t("set_updates_channel_hint"),
                );
                let channels: [(&str, &str); 5] = [
                    ("stable", "update_channel_stable"),
                    ("rc", "update_channel_rc"),
                    ("beta", "update_channel_beta"),
                    ("alpha", "update_channel_alpha"),
                    ("nightly", "update_channel_nightly"),
                ];
                let current_channel = state.draft.updates.channel.trim().to_string();
                let channel_label = channels
                    .iter()
                    .find(|(value, _)| *value == current_channel.as_str())
                    .map(|(_, key)| ctx.t(*key))
                    .unwrap_or_else(|| ctx.t("update_channel_stable"));
                widgets::combo(
                    ui,
                    theme,
                    "set_updates_channel",
                    230.0,
                    channel_label,
                    |ui| {
                        for (value, key) in channels {
                            ui.selectable_value(
                                &mut state.draft.updates.channel,
                                value.to_string(),
                                RichText::new(ctx.t(key)).size(12.5).color(theme.text),
                            );
                        }
                    },
                );
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_updates_auto_check"),
                    ctx.t("set_updates_auto_check_hint"),
                );
                check(
                    ui,
                    theme,
                    &mut state.draft.updates.auto_check,
                    ctx.t("enabled"),
                );
                ui.end_row();

                widgets::form_label(
                    ui,
                    theme,
                    ctx.t("set_updates_interval"),
                    ctx.t("set_updates_interval_hint"),
                );
                ui.add(
                    egui::DragValue::new(&mut state.draft.updates.check_interval_hours)
                        .range(1..=720)
                        .speed(1.0)
                        .suffix(" h"),
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_updates_last_checked"), "");
                let last = update
                    .last_checked
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                ui.label(
                    RichText::new(last.unwrap_or_else(|| ctx.t("set_updates_never")))
                        .size(12.0)
                        .color(if last.is_some() {
                            theme.muted
                        } else {
                            theme.faint
                        }),
                );
                ui.end_row();
            });
            ui.add_space(8.0);

            // Status lines.
            if update.checking {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(
                        RichText::new(ctx.t("set_updates_checking"))
                            .size(12.0)
                            .color(theme.muted),
                    );
                });
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
                ui.add_space(4.0);
            }
            if update.installing && update.available.is_none() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(
                        RichText::new(ctx.t("set_updates_installing"))
                            .size(12.0)
                            .color(theme.warn),
                    );
                });
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
                ui.add_space(4.0);
            }
            if let Some(err) = update
                .error
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
            {
                widgets::banner(
                    ui,
                    theme,
                    &format!("{}: {err}", ctx.t("set_updates_error")),
                    widgets::BannerKind::Error,
                );
                ui.add_space(6.0);
            }
            if let Some(msg) = update
                .message
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                widgets::banner(ui, theme, msg, widgets::BannerKind::Info);
                ui.add_space(6.0);
            }

            // Available update details + install action.
            if let Some(info) = &update.available {
                Frame::new()
                    .fill(theme.card)
                    .stroke(Stroke::new(1.0, theme.accent_border))
                    .corner_radius(CornerRadius::same(11))
                    .inner_margin(Margin::symmetric(13, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(
                                RichText::new(ctx.t("set_updates_available"))
                                    .size(13.0)
                                    .strong()
                                    .color(theme.accent_bright),
                            );
                            if info.prerelease {
                                widgets::pill(
                                    ui,
                                    ctx.t("set_updates_prerelease"),
                                    theme.warn,
                                    theme::mix(theme.warn, theme.bg, 0.84),
                                );
                            }
                        });
                        ui.add_space(4.0);
                        let version = info.version.trim().trim_start_matches('v');
                        let tag = info.tag.trim();
                        let details = if tag.is_empty() || tag == version {
                            format!("v{version}")
                        } else {
                            format!("v{version} · {tag}")
                        };
                        ui.label(
                            RichText::new(details)
                                .size(12.5)
                                .monospace()
                                .color(theme.text),
                        );
                        if !info.published_at.trim().is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "{} {}",
                                    ctx.t("set_updates_published"),
                                    info.published_at.trim()
                                ))
                                .size(10.5)
                                .color(theme.faint),
                            );
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(ctx.t("set_updates_notes"))
                                .size(11.5)
                                .strong()
                                .color(theme.muted),
                        );
                        ui.add_space(2.0);
                        let notes = info.notes.trim();
                        if notes.is_empty() {
                            ui.label(
                                RichText::new(ctx.t("set_updates_no_notes"))
                                    .size(11.5)
                                    .italics()
                                    .color(theme.faint),
                            );
                        } else {
                            Frame::new()
                                .fill(theme.panel)
                                .stroke(Stroke::new(1.0, theme.border))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ScrollArea::vertical()
                                        .id_salt("set_updates_notes_scroll")
                                        .max_height(150.0)
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            ui.add(
                                                Label::new(
                                                    RichText::new(notes)
                                                        .size(11.5)
                                                        .color(theme.muted),
                                                )
                                                .wrap_mode(TextWrapMode::Wrap)
                                                .selectable(true),
                                            );
                                        });
                                });
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let install = widgets::accent_button(
                                ui,
                                theme,
                                ctx.t("set_updates_install"),
                                !update.installing,
                            );
                            if install.clicked() && !update.installing {
                                let _ = ctx.tx.send(BackendMsg::InstallUpdate);
                                ui.ctx()
                                    .request_repaint_after(std::time::Duration::from_millis(150));
                            }
                            if update.installing {
                                ui.add(egui::Spinner::new().size(14.0));
                                ui.label(
                                    RichText::new(ctx.t("set_updates_installing"))
                                        .size(11.5)
                                        .color(theme.warn),
                                );
                                ui.ctx()
                                    .request_repaint_after(std::time::Duration::from_millis(100));
                            }
                        });
                        ui.add_space(4.0);
                        hint_text(ui, theme, ctx.t("set_updates_install_hint"));
                    });
                ui.add_space(8.0);
            }

            // Actions.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let check_now = widgets::ghost_button(
                    ui,
                    theme,
                    ctx.t("set_updates_check_now"),
                    !update.checking && !update.installing,
                );
                if check_now.clicked() {
                    let _ = ctx.tx.send(BackendMsg::CheckUpdate);
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(150));
                }
                if update.checking {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(
                        RichText::new(ctx.t("set_updates_checking"))
                            .size(11.5)
                            .color(theme.muted),
                    );
                }
            });
            ui.add_space(4.0);
            if update.available.is_none()
                && !update.checking
                && !update.installing
                && update.error.is_none()
                && update.message.is_none()
                && update.last_checked.is_some()
            {
                hint_text(ui, theme, ctx.t("set_updates_up_to_date"));
            }
            hint_text(ui, theme, ctx.t("set_updates_check_hint"));
        },
    );
}

fn footer_section(ui: &mut Ui, ctx: &Ctx, state: &mut SettingsUi) {
    let theme = ctx.theme;
    ui.add_space(2.0);
    if state.confirm_reset {
        Frame::new()
            .fill(theme::mix(theme.warn, theme.bg, 0.90))
            .stroke(Stroke::new(1.0, theme::mix(theme.warn, theme.border, 0.55)))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(11, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    Label::new(
                        RichText::new(ctx.t("settings_reset_confirm"))
                            .size(12.0)
                            .color(theme::lighten(theme.warn, 0.2)),
                    )
                    .wrap_mode(TextWrapMode::Wrap),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let reset =
                        widgets::danger_button(ui, theme, ctx.t("settings_reset_defaults"), true);
                    if reset.clicked() {
                        state.draft = Config::default();
                        state.sync_aux();
                        state.ensure_aux();
                        state.confirm_reset = false;
                        state.notice = Some((
                            ctx.t("settings_reset_done").to_string(),
                            false,
                            Instant::now(),
                        ));
                    }
                    let cancel = widgets::ghost_button(ui, theme, ctx.t("cancel"), true);
                    if cancel.clicked() {
                        state.confirm_reset = false;
                    }
                });
            });
    } else {
        let reset = widgets::ghost_button(ui, theme, ctx.t("settings_reset_defaults"), true);
        if reset.clicked() {
            state.confirm_reset = true;
        }
    }
    ui.add_space(6.0);
    hint_text(ui, theme, ctx.t("settings_save_note"));
    ui.add_space(8.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_keeps_high_llm_limits_and_clamps_extremes() {
        let mut s = SettingsUi::new(&Config::default());

        // Values like the ones the user tried (999 iterations / 3600 s) must
        // survive Settings normalization untouched.
        s.draft.llm.max_tool_iterations = 999;
        s.draft.llm.request_timeout_s = 3600;
        s.normalize();
        assert_eq!(s.draft.llm.max_tool_iterations, 999);
        assert_eq!(s.draft.llm.request_timeout_s, 3600);

        // Zero/garbage values are repaired to the shared minimums.
        s.draft.llm.max_tool_iterations = 0;
        s.draft.llm.request_timeout_s = 0;
        s.normalize();
        assert_eq!(
            s.draft.llm.max_tool_iterations,
            crate::config::MIN_TOOL_ITERATIONS
        );
        assert_eq!(
            s.draft.llm.request_timeout_s,
            crate::config::MIN_REQUEST_TIMEOUT_S
        );

        // Extreme values clamp to the same high bounds the worker uses.
        s.draft.llm.max_tool_iterations = 999_999;
        s.draft.llm.request_timeout_s = 999_999;
        s.normalize();
        assert_eq!(
            s.draft.llm.max_tool_iterations,
            crate::config::MAX_TOOL_ITERATIONS
        );
        assert_eq!(
            s.draft.llm.request_timeout_s,
            crate::config::MAX_REQUEST_TIMEOUT_S
        );

        // Cloud STT / wake engine normalization: unknown engines fall back to
        // auto, vocabulary is trimmed/deduped (case-insensitive) and capped
        // later by Gemini's 1000-term limit, thresholds clamp to sane bounds.
        s.draft.voice.stt_provider = " Gemini ".into();
        s.draft.audio.wake_engine = "kws".into();
        // The UI edits the text buffer; normalize() writes it back into the
        // config vec, trims, dedupes case-insensitively and skips blanks.
        s.stt_vocab_text = " Xyrion , xyrion, , UAA009, Har 201 ".into();
        s.draft.audio.wake_kws_threshold = 9.0;
        s.normalize();
        assert_eq!(s.draft.voice.stt_provider, "gemini");
        assert_eq!(s.draft.audio.wake_engine, "kws");
        assert_eq!(
            s.draft.voice.stt_vocabulary,
            vec![
                "Xyrion".to_string(),
                "UAA009".to_string(),
                "Har 201".to_string()
            ]
        );
        assert!((s.draft.audio.wake_kws_threshold - 0.8).abs() < 1e-6);

        s.draft.voice.stt_provider = "bogus".into();
        s.draft.audio.wake_engine = "nope".into();
        s.draft.audio.wake_kws_threshold = 0.0;
        s.stt_vocab_text = "   ".into();
        s.normalize();
        assert_eq!(s.draft.voice.stt_provider, "auto");
        assert_eq!(s.draft.audio.wake_engine, "auto");
        assert!((s.draft.audio.wake_kws_threshold - 0.05).abs() < 1e-6);
        assert!(s.draft.voice.stt_vocabulary.is_empty());
        s.draft.audio.wake_kws_threshold = f32::NAN;
        s.normalize();
        assert!((s.draft.audio.wake_kws_threshold - 0.20).abs() < 1e-6);

        // Settings text buffers round-trip into the config fields.
        s.stt_vocab_text = "G2-20, Kealmatan\nUAA009; Xyrion".into();
        s.normalize();
        assert_eq!(
            s.draft.voice.stt_vocabulary,
            vec![
                "G2-20".to_string(),
                "Kealmatan".to_string(),
                "UAA009".to_string(),
                "Xyrion".to_string()
            ]
        );
    }

    #[test]
    fn normalize_clamps_jobs_settings() {
        let mut s = SettingsUi::new(&Config::default());
        assert_eq!(s.draft.jobs.poll_interval_ms, 500);
        assert_eq!(s.draft.jobs.ask_timeout_s, 900);
        assert_eq!(s.draft.jobs.catch_up, "once");
        assert_eq!(s.draft.jobs.history_limit, 200);
        assert_eq!(s.draft.jobs.inbox_limit, 200);

        // Out-of-range values clamp to the documented bounds; a valid policy
        // keeps its value (case/whitespace-insensitive).
        s.draft.jobs.poll_interval_ms = 9;
        s.draft.jobs.ask_timeout_s = 999_999;
        s.draft.jobs.history_limit = 99_999;
        s.draft.jobs.inbox_limit = 3;
        s.draft.jobs.catch_up = "  Skip ".into();
        s.normalize();
        assert_eq!(s.draft.jobs.poll_interval_ms, 50);
        assert_eq!(s.draft.jobs.ask_timeout_s, 86_400);
        assert_eq!(s.draft.jobs.history_limit, 5_000);
        assert_eq!(s.draft.jobs.inbox_limit, 20);
        assert_eq!(s.draft.jobs.catch_up, "skip");

        // Upper bounds, unlimited history (0), zero timeout and unknown policy.
        s.draft.jobs.poll_interval_ms = 99_999;
        s.draft.jobs.ask_timeout_s = 0;
        s.draft.jobs.history_limit = 0;
        s.draft.jobs.inbox_limit = 9_999;
        s.draft.jobs.catch_up = "garbage".into();
        s.normalize();
        assert_eq!(s.draft.jobs.poll_interval_ms, 5_000);
        assert_eq!(s.draft.jobs.ask_timeout_s, 0);
        assert_eq!(s.draft.jobs.history_limit, 0);
        assert_eq!(s.draft.jobs.inbox_limit, 2_000);
        assert_eq!(s.draft.jobs.catch_up, "once");
        assert_eq!(s.draft.jobs.catch_up_policy(), "once");
        // `ask_timeout()`: 0 means wait forever, otherwise clamped duration.
        assert!(s.draft.jobs.ask_timeout().is_none());
        s.draft.jobs.ask_timeout_s = 30;
        assert_eq!(
            s.draft.jobs.ask_timeout(),
            Some(std::time::Duration::from_secs(30))
        );
    }

    #[test]
    fn normalize_accepts_custom_wake_engine_and_falls_back_to_auto() {
        let mut s = SettingsUi::new(&Config::default());
        s.draft.audio.wake_engine = " Custom ".into();
        s.normalize();
        assert_eq!(s.draft.audio.wake_engine, "custom");

        s.draft.audio.wake_engine = "CUSTOM".into();
        s.normalize();
        assert_eq!(s.draft.audio.wake_engine, "custom");

        s.draft.audio.wake_engine = "kws".into();
        s.normalize();
        assert_eq!(s.draft.audio.wake_engine, "kws");

        s.draft.audio.wake_engine = "whisper".into();
        s.normalize();
        assert_eq!(s.draft.audio.wake_engine, "whisper");

        s.draft.audio.wake_engine = "nope".into();
        s.normalize();
        assert_eq!(s.draft.audio.wake_engine, "auto");
    }

    #[test]
    fn wake_train_state_defaults() {
        let s = SettingsUi::new(&Config::default());
        assert!(s.wake_train_phrase.is_empty());
        assert!(s.wake_train_synthetic, "synthetic samples default on");
        assert!(!s.wake_train_confirm_delete);
        assert!(!s.wake_train_phrase_error);
        assert!(!s.wake_train_phrase_init);
        assert!(!s.wake_train_phrase_user_edited);
    }

    #[test]
    fn wake_engine_combo_keys_exist_in_en_and_id() {
        for key in [
            "set_wake_engine_auto",
            "set_wake_engine_kws",
            "set_wake_engine_custom",
            "set_wake_engine_whisper",
            "set_wake_engine_hint",
        ] {
            assert!(
                !crate::i18n::t(crate::i18n::Lang::En, key).is_empty(),
                "missing EN translation for {key}"
            );
            assert!(
                !crate::i18n::t(crate::i18n::Lang::Id, key).is_empty(),
                "missing ID translation for {key}"
            );
        }
        // The custom option is labelled "Custom (model pribadi)" in Indonesian.
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::Id, "set_wake_engine_custom"),
            "Custom (model pribadi)"
        );
    }

    #[test]
    fn normalize_wake_verify_accepts_strict_lenient_off_and_falls_back() {
        let mut s = SettingsUi::new(&Config::default());
        assert_eq!(s.draft.audio.wake_verify, "strict");

        s.draft.audio.wake_verify = " Lenient ".into();
        s.normalize();
        assert_eq!(s.draft.audio.wake_verify, "lenient");

        s.draft.audio.wake_verify = "OFF".into();
        s.normalize();
        assert_eq!(s.draft.audio.wake_verify, "off");

        s.draft.audio.wake_verify = "strict".into();
        s.normalize();
        assert_eq!(s.draft.audio.wake_verify, "strict");

        for bogus in ["", "nope", "strictish", "on"] {
            s.draft.audio.wake_verify = bogus.into();
            s.normalize();
            assert_eq!(s.draft.audio.wake_verify, "strict", "input {bogus:?}");
        }
    }

    #[test]
    fn wake_verify_keys_exist_in_en_and_id() {
        for key in [
            "set_wake_phrase_verify",
            "set_wake_verify_strict",
            "set_wake_verify_lenient",
            "set_wake_verify_off",
            "set_wake_verify_hint",
            "set_wake_verify_off_warn",
        ] {
            assert!(
                !crate::i18n::t(crate::i18n::Lang::En, key).is_empty(),
                "missing EN translation for {key}"
            );
            assert!(
                !crate::i18n::t(crate::i18n::Lang::Id, key).is_empty(),
                "missing ID translation for {key}"
            );
        }
        // Clear group/option labels for the merged verification group.
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::En, "set_wake_phrase_verify"),
            "Wake-phrase verification"
        );
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::Id, "set_wake_phrase_verify"),
            "Verifikasi frasa wake"
        );
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::En, "set_wake_verify_off"),
            "Off — accept commands without phrase check"
        );
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::Id, "set_wake_verify_off"),
            "Mati — langsung terima perintah tanpa cek frasa"
        );
    }

    #[test]
    fn synthetic_negatives_default_on_and_follow_config() {
        // Defaults: config.wake_synthetic_neg = true and the wizard checkbox on.
        let s = SettingsUi::new(&Config::default());
        assert!(s.draft.audio.wake_synthetic_neg);
        assert!(s.wake_train_synthetic);

        // Reloading a config with the default off turns the checkbox off too.
        let mut cfg = Config::default();
        cfg.audio.wake_synthetic_neg = false;
        let mut s = SettingsUi::new(&cfg);
        s.sync_aux();
        assert!(!s.wake_train_synthetic);
    }

    #[test]
    fn normalize_primary_stt_keeps_all_v013_providers() {
        let mut s = SettingsUi::new(&Config::default());
        // v0.13 default is Groq-first ("groq"), not the legacy "auto".
        assert_eq!(s.draft.voice.stt_provider, "groq");

        for (raw, want) in [
            (" Auto ", "auto"),
            ("GROQ", "groq"),
            (" Gemini ", "gemini"),
            ("local", "local"),
        ] {
            s.draft.voice.stt_provider = raw.into();
            s.normalize();
            assert_eq!(s.draft.voice.stt_provider, want, "input {raw:?}");
        }

        // Unknown/blank values keep the auto (Groq → Gemini → local) order.
        for bogus in ["", "   ", "nope", "whisper"] {
            s.draft.voice.stt_provider = bogus.into();
            s.normalize();
            assert_eq!(s.draft.voice.stt_provider, "auto", "input {bogus:?}");
        }
    }

    #[test]
    fn normalize_stt_live_accepts_auto_on_off_and_falls_back() {
        let mut s = SettingsUi::new(&Config::default());
        assert_eq!(s.draft.voice.stt_live, "auto");

        for (raw, want) in [(" ON ", "on"), ("Off", "off"), ("auto", "auto")] {
            s.draft.voice.stt_live = raw.into();
            s.normalize();
            assert_eq!(s.draft.voice.stt_live, want, "input {raw:?}");
        }

        for bogus in ["", "   ", "always", "batch", "true"] {
            s.draft.voice.stt_live = bogus.into();
            s.normalize();
            assert_eq!(s.draft.voice.stt_live, "auto", "input {bogus:?}");
        }
    }

    #[test]
    fn normalize_wake_verify_cloud_is_always_or_off() {
        let mut s = SettingsUi::new(&Config::default());
        assert_eq!(s.draft.voice.wake_verify_cloud, "always");

        // Legacy "auto" behaved exactly like "always", so it normalizes there.
        for (raw, want) in [
            (" Auto ", "always"),
            ("AUTO", "always"),
            ("OFF", "off"),
            ("always", "always"),
            (" off ", "off"),
        ] {
            s.draft.voice.wake_verify_cloud = raw.into();
            s.normalize();
            assert_eq!(s.draft.voice.wake_verify_cloud, want, "input {raw:?}");
        }

        // Blank/unknown values keep the recommended, fastest "always".
        for bogus in ["", "   ", "on", "cloud", "strict"] {
            s.draft.voice.wake_verify_cloud = bogus.into();
            s.normalize();
            assert_eq!(s.draft.voice.wake_verify_cloud, "always", "input {bogus:?}");
        }
    }

    #[test]
    fn normalize_wake_verify_cloud_only_yields_always_or_off() {
        // The combo only ever offers Cloud-first / Local-only, so no other
        // stored value (including legacy "auto") may survive normalize().
        let mut s = SettingsUi::new(&Config::default());
        for raw in ["always", "off", "auto", "", "  ", "on", "AUTO", "cloud"] {
            s.draft.voice.wake_verify_cloud = raw.into();
            s.normalize();
            assert!(
                matches!(s.draft.voice.wake_verify_cloud.as_str(), "always" | "off"),
                "input {raw:?} normalized to {:?}",
                s.draft.voice.wake_verify_cloud
            );
        }
    }

    #[test]
    fn stt_live_and_wake_verify_cloud_keys_exist_in_en_and_id() {
        for key in [
            "set_stt_live",
            "set_stt_live_hint",
            "set_stt_live_auto",
            "set_stt_live_on",
            "set_stt_live_off",
            "set_wake_verify_via",
            "set_wake_verify_via_unused",
            "set_wake_verify_cloud_hint",
            "set_wake_verify_cloud_always",
            "set_wake_verify_cloud_off",
        ] {
            assert!(
                !crate::i18n::t(crate::i18n::Lang::En, key).is_empty(),
                "missing EN translation for {key}"
            );
            assert!(
                !crate::i18n::t(crate::i18n::Lang::Id, key).is_empty(),
                "missing ID translation for {key}"
            );
        }

        // The primary-provider control is labelled as requested.
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::En, "set_stt_engine"),
            "Primary STT"
        );
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::Id, "set_stt_engine"),
            "STT utama (primary)"
        );
        // Auto order is documented as Groq first.
        assert!(crate::i18n::t(crate::i18n::Lang::En, "set_stt_engine_auto").contains("Groq"));
        assert!(crate::i18n::t(crate::i18n::Lang::Id, "set_stt_engine_hint").contains("Groq"));
        // The cloud wake hint must carry the privacy warning about pre-roll audio.
        assert!(
            crate::i18n::t(crate::i18n::Lang::En, "set_wake_verify_cloud_hint")
                .to_ascii_lowercase()
                .contains("privacy")
        );
        assert!(
            crate::i18n::t(crate::i18n::Lang::Id, "set_wake_verify_cloud_hint").contains("Privasi")
        );
        // Verify-via offers exactly Cloud-first / Local-only (no fake "Auto").
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::En, "set_wake_verify_via"),
            "Verify via"
        );
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::Id, "set_wake_verify_via"),
            "Verifikasi via"
        );
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::En, "set_wake_verify_cloud_always"),
            "Cloud first"
        );
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::Id, "set_wake_verify_cloud_off"),
            "Lokal saja"
        );
        assert!(
            crate::i18n::t(crate::i18n::Lang::En, "set_wake_verify_cloud_auto").is_empty(),
            "the dropped Auto option must not keep a translation"
        );
    }

    // ── v0.15 Live brain + v0.14 TTS provider order ──────────────────────

    #[test]
    fn brain_order_normalizes() {
        let mut s = SettingsUi::new(&Config::default());
        // Default is auto (Live first, then the text model).
        assert_eq!(s.draft.llm.live.brain, "auto");

        s.draft.llm.live.brain = "".into();
        s.normalize();
        assert_eq!(s.draft.llm.live.brain, "auto", "blank falls back to auto");

        s.draft.llm.live.brain = "AUTO".into();
        s.normalize();
        assert_eq!(s.draft.llm.live.brain, "auto", "case-insensitive");

        s.draft.llm.live.brain = "bogus".into();
        s.normalize();
        assert_eq!(s.draft.llm.live.brain, "auto", "unknown falls back to auto");

        s.draft.llm.live.brain = "api".into();
        s.normalize();
        assert_eq!(s.draft.llm.live.brain, "api", "explicit api is kept");
    }

    #[test]
    fn brain_thinking_low_is_rejected() {
        let mut s = SettingsUi::new(&Config::default());
        assert_eq!(s.draft.llm.live.thinking_level, "");
        s.draft.llm.live.thinking_level = "low".into();
        let warnings = s.draft.llm.live.normalized();
        assert_eq!(
            s.draft.llm.live.thinking_level, "",
            "low thinking disables Live tool calling, so it is rejected"
        );
        assert!(
            !warnings.is_empty(),
            "rejecting a thinking level must report a warning"
        );

        // The full Settings normalize() path repairs it the same way.
        s.draft.llm.live.thinking_level = "low".into();
        s.normalize();
        assert_eq!(s.draft.llm.live.thinking_level, "");

        // "minimal" stays allowed; it does not disable tool calling on Live.
        s.draft.llm.live.thinking_level = "minimal".into();
        s.normalize();
        assert_eq!(s.draft.llm.live.thinking_level, "minimal");
    }

    #[test]
    fn move_provider_to_front_reorders_and_inserts() {
        let mut cfg = Config::default();
        cfg.voice.set_tts_order_chain(&[
            TtsProvider::Edge,
            TtsProvider::Google,
            TtsProvider::Piper,
        ]);
        let mut s = SettingsUi::new(&cfg);
        assert_eq!(
            s.draft.voice.effective_tts_order(),
            vec![TtsProvider::Edge, TtsProvider::Google, TtsProvider::Piper]
        );

        // What picking a voice does: take the current chain and put the
        // pick's provider first (the rest keep their order).
        let chain =
            move_provider_to_front(&s.draft.voice.effective_tts_order(), TtsProvider::Google);
        s.draft.voice.set_tts_order_chain(&chain);
        assert_eq!(
            s.draft.voice.effective_tts_order(),
            vec![TtsProvider::Google, TtsProvider::Edge, TtsProvider::Piper]
        );
        assert_eq!(
            s.draft.voice.tts_order.as_deref(),
            Some("google,edge,piper")
        );

        // Picking the current front provider keeps the chain unchanged (no dupe).
        let chain =
            move_provider_to_front(&s.draft.voice.effective_tts_order(), TtsProvider::Google);
        s.draft.voice.set_tts_order_chain(&chain);
        assert_eq!(
            s.draft.voice.tts_order.as_deref(),
            Some("google,edge,piper")
        );

        // An absent provider is inserted at the front, never dropped.
        assert_eq!(
            move_provider_to_front(
                &[TtsProvider::Edge, TtsProvider::Piper],
                TtsProvider::Google
            ),
            vec![TtsProvider::Google, TtsProvider::Edge, TtsProvider::Piper]
        );
        assert_eq!(
            move_provider_to_front(&[TtsProvider::Piper], TtsProvider::Edge),
            vec![TtsProvider::Edge, TtsProvider::Piper]
        );
        // Duplicates in the input chain collapse.
        assert_eq!(
            move_provider_to_front(
                &[TtsProvider::Edge, TtsProvider::Edge, TtsProvider::Piper],
                TtsProvider::Edge
            ),
            vec![TtsProvider::Edge, TtsProvider::Piper]
        );
    }

    #[test]
    fn preferred_voice_provider_detection() {
        for (id, want) in [
            ("", TtsProvider::Piper),
            ("   ", TtsProvider::Piper),
            ("edge:id-ID-ArdiNeural", TtsProvider::Edge),
            ("EDGE:id-ID-ArdiNeural", TtsProvider::Edge),
            ("google:auto", TtsProvider::Google),
            ("google:id-ID", TtsProvider::Google),
            (" Google:en-US ", TtsProvider::Google),
            ("piper:foo", TtsProvider::Piper),
            ("foo.onnx", TtsProvider::Piper),
            ("foo", TtsProvider::Piper),
            ("/home/user/voices/foo.onnx", TtsProvider::Piper),
        ] {
            assert_eq!(preferred_voice_provider(id), want, "input {id:?}");
        }
    }

    #[test]
    fn preferred_voice_pick_moves_its_provider_first() {
        let mut s = SettingsUi::new(&Config::default());
        s.draft.voice.set_tts_order_chain(&[
            TtsProvider::Edge,
            TtsProvider::Google,
            TtsProvider::Piper,
        ]);

        apply_preferred_voice_pick(&mut s.draft.voice, "google:auto");
        assert_eq!(s.draft.voice.default_voice, "google:auto");
        assert_eq!(
            s.draft.voice.effective_tts_order(),
            vec![TtsProvider::Google, TtsProvider::Edge, TtsProvider::Piper]
        );

        // The empty "None — legacy Piper" pick moves Piper to the front.
        apply_preferred_voice_pick(&mut s.draft.voice, "");
        assert_eq!(s.draft.voice.default_voice, "");
        assert_eq!(
            s.draft.voice.effective_tts_order(),
            vec![TtsProvider::Piper, TtsProvider::Google, TtsProvider::Edge]
        );

        // An Edge pick inserts Edge at the front when the chain lacked it.
        s.draft.voice.set_tts_order_chain(&[TtsProvider::Piper]);
        apply_preferred_voice_pick(&mut s.draft.voice, "edge:id-ID-ArdiNeural");
        assert_eq!(s.draft.voice.default_voice, "edge:id-ID-ArdiNeural");
        assert_eq!(
            s.draft.voice.effective_tts_order(),
            vec![TtsProvider::Edge, TtsProvider::Piper]
        );
        assert_eq!(s.draft.voice.tts_order.as_deref(), Some("edge,piper"));

        // A bare Piper voice name keeps Piper first.
        apply_preferred_voice_pick(&mut s.draft.voice, "foo.onnx");
        assert_eq!(
            s.draft.voice.effective_tts_order(),
            vec![TtsProvider::Piper, TtsProvider::Edge]
        );
    }

    #[test]
    fn tts_order_piper_only_preset() {
        let mut s = SettingsUi::new(&Config::default());
        s.draft.voice.set_tts_order_chain(&[TtsProvider::Piper]);
        assert_eq!(s.draft.voice.tts_order.as_deref(), Some("piper"));
        assert_eq!(
            s.draft.voice.effective_tts_order(),
            vec![TtsProvider::Piper]
        );
        // Normalization keeps a valid explicit chain untouched.
        s.normalize();
        assert_eq!(s.draft.voice.tts_order.as_deref(), Some("piper"));
        assert_eq!(
            s.draft.voice.effective_tts_order(),
            vec![TtsProvider::Piper]
        );
    }

    #[test]
    fn tts_order_normalize_fills_missing() {
        let mut s = SettingsUi::new(&Config::default());
        s.draft.voice.tts_order = None;
        s.normalize();
        let order = s
            .draft
            .voice
            .tts_order
            .as_deref()
            .expect("normalize must persist an explicit TTS chain");
        assert_eq!(
            crate::config::parse_tts_order(order),
            vec![TtsProvider::Edge, TtsProvider::Google, TtsProvider::Piper],
            "a pre-v0.14 config migrates to the default chain"
        );

        // Garbage is repaired rather than saved as an unparseable chain.
        s.draft.voice.tts_order = Some("".into());
        s.normalize();
        assert_eq!(
            crate::config::parse_tts_order(s.draft.voice.tts_order.as_deref().unwrap()),
            vec![TtsProvider::Edge, TtsProvider::Google, TtsProvider::Piper]
        );
    }

    #[test]
    fn brain_settings_i18n_keys_resolve() {
        for key in [
            // Live brain card.
            "sec_brain",
            "sec_brain_hint",
            "set_brain_order",
            "set_brain_order_hint",
            "brain_auto",
            "brain_live",
            "brain_api",
            "set_brain_model",
            "set_brain_voice",
            "set_brain_language",
            "set_brain_language_auto",
            "set_brain_tools",
            "set_brain_tools_all",
            "set_brain_tools_core",
            "set_brain_tools_counts",
            "set_brain_thinking",
            "set_brain_thinking_default",
            "set_brain_thinking_minimal",
            "set_brain_thinking_warning",
            "set_brain_key",
            "set_brain_key_hint",
            "set_brain_key_clear",
            "set_brain_fallback",
            "set_brain_idle",
            "set_brain_test",
            "set_brain_test_ok",
            "set_brain_test_fail",
            "set_brain_not_configured",
            // TTS provider order (Voice card).
            "set_tts_engine_order",
            "set_tts_tuning",
            "set_tts_chain_preview_lead",
            "set_tts_chain_preview_then",
            "set_voice_preferred",
            "set_voice_preferred_hint",
            "set_tts_order_hint",
            "tts_order_custom",
            "tts_order_piper_only",
            "set_tts_voice_note",
            // The masked key field reuses the shared show/hide toggle labels.
            "set_show_key",
            "set_hide_key",
        ] {
            assert!(
                !crate::i18n::t(crate::i18n::Lang::En, key).is_empty(),
                "missing EN translation for {key}"
            );
            assert!(
                !crate::i18n::t(crate::i18n::Lang::Id, key).is_empty(),
                "missing ID translation for {key}"
            );
        }
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::En, "set_tts_engine_order"),
            "Engine order (fallback chain)"
        );
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::En, "set_voice_preferred"),
            "Preferred voice"
        );
        assert_eq!(
            crate::i18n::t(crate::i18n::Lang::Id, "set_voice_preferred"),
            "Suara utama"
        );
    }

    #[test]
    fn theme_preset_pick_clears_accent_override_and_uses_preset_accent() {
        let mut s = SettingsUi::new(&Config::default());
        s.draft.ui.theme_preset = "neon".into();
        s.draft.ui.accent = "#ff8a3d".into();
        // Clicking a preset card switches the preset and drops the override.
        apply_theme_preset(&mut s.draft.ui, "ungu");
        assert_eq!(s.draft.ui.theme_preset, "ungu");
        assert!(s.draft.ui.accent.is_empty());
        assert_eq!(theme::accent_from(&s.draft.ui), theme::presets()[2].accent);

        // Unknown ids normalize to dark_glass.
        apply_theme_preset(&mut s.draft.ui, "solarized");
        assert_eq!(s.draft.ui.theme_preset, "dark_glass");
        assert!(s.draft.ui.accent.is_empty());
        assert_eq!(theme::accent_from(&s.draft.ui), theme::presets()[0].accent);
    }

    #[test]
    fn normalize_accepts_three_theme_presets_and_repairs_garbage() {
        let mut s = SettingsUi::new(&Config::default());
        for preset in ["dark_glass", "neon", "ungu"] {
            s.draft.ui.theme_preset = format!(" {preset} ");
            s.normalize();
            assert_eq!(s.draft.ui.theme_preset, preset);
        }
        s.draft.ui.theme_preset = "solarized".into();
        s.normalize();
        assert_eq!(s.draft.ui.theme_preset, "dark_glass");

        // An accent override is trimmed; "auto" follows the preset accent.
        s.draft.ui.accent = "  #ff00aa  ".into();
        s.normalize();
        assert_eq!(s.draft.ui.accent, "#ff00aa");
        assert_eq!(
            theme::accent_from(&s.draft.ui),
            theme::parse_hex("#ff00aa", theme::DEFAULT_ACCENT)
        );
        s.draft.ui.accent = " auto ".into();
        s.normalize();
        assert_eq!(s.draft.ui.accent, "auto");
        assert_eq!(theme::accent_from(&s.draft.ui), theme::presets()[0].accent);
    }

    #[test]
    fn start_hidden_defaults_off_and_normalize_keeps_it() {
        let mut s = SettingsUi::new(&Config::default());
        assert!(!s.draft.ui.start_hidden);
        s.draft.ui.start_hidden = true;
        s.normalize();
        assert!(s.draft.ui.start_hidden);
    }
}
