//! Settings tab: edits a local draft of [`Config`], validates on save and
//! writes `config.toml` through `Config::save`. Nothing is overwritten while
//! editing; the draft is only refreshed by "Reload from disk" or "Reset".

use std::time::Instant;

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Label, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, TextWrapMode, Ui, Vec2,
};

use crate::config::{Config, LlmProfile, McpServerConfig, PermissionMode};
use crate::state::{with_shared, BackendMsg};

use super::{theme, widgets, Ctx};

pub struct SettingsUi {
    pub draft: Config,
    pub dirty: bool,
    /// Per-profile "show API key" toggles.
    pub show_key: Vec<bool>,
    /// Text buffers mirroring `draft.mcp.servers[i].args` (space-separated).
    pub mcp_args: Vec<String>,
    /// Text buffers mirroring `draft.mcp.servers[i].allowlist` (comma-separated).
    pub mcp_allow: Vec<String>,
    /// Text buffer mirroring `draft.workspace.sensitive_paths` (one per line).
    pub sensitive_paths: String,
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
            sensitive_paths: String::new(),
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
        self.show_key = vec![false; self.draft.llm.profiles.len()];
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
    }

    /// Clamp and repair the draft so what gets saved is always sane.
    fn normalize(&mut self) {
        self.write_back();
        let d = &mut self.draft;
        d.ui.intensity = d.ui.intensity.clamp(0.3, 2.0);
        d.ui.compact_size = d.ui.compact_size.clamp(300.0, 700.0);
        if d.ui.language != "auto" && d.ui.language != "en" && d.ui.language != "id" {
            d.ui.language = "auto".into();
        }
        if d.ui.orb_preset != "plasma"
            && d.ui.orb_preset != "reactor"
            && d.ui.orb_preset != "particles"
        {
            d.ui.orb_preset = "plasma".into();
        }
        if d.ui.window_mode != "compact" && d.ui.window_mode != "full" {
            d.ui.window_mode = "compact".into();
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
        if d.llm.max_tool_iterations == 0 {
            d.llm.max_tool_iterations = 1;
        }
        if d.llm.max_tool_iterations > 64 {
            d.llm.max_tool_iterations = 64;
        }
        if d.llm.history_limit > 500 {
            d.llm.history_limit = 500;
        }
        if d.llm.request_timeout_s == 0 {
            d.llm.request_timeout_s = 1;
        }
        for p in d.llm.profiles.iter_mut() {
            p.temperature = p.temperature.clamp(0.0, 2.0);
            p.max_tokens = p.max_tokens.clamp(1, 131_072);
        }
        d.voice.tts_speed = d.voice.tts_speed.clamp(0.25, 4.0);
        d.voice.volume = d.voice.volume.clamp(0.0, 1.0);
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
        if d.jobs.poll_interval_ms < 50 {
            d.jobs.poll_interval_ms = 50;
        }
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

            appearance_section(ui, ctx, state);
            ai_section(ui, ctx, state);
            voice_section(ui, ctx, state);
            permissions_section(ui, ctx, state);
            workspace_section(ui, ctx, state);
            skills_memory_jobs_section(ui, ctx, state);
            mcp_section(ui, ctx, state);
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

            // Accent.
            widgets::form_label(ui, theme, ctx.t("set_accent"), "");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                text_field(
                    ui,
                    theme,
                    &mut state.draft.ui.accent,
                    ctx.t("set_accent_hint"),
                    110.0,
                );
                let parsed = theme::parse_hex(&state.draft.ui.accent, theme.accent);
                let (sw, _) = ui.allocate_exact_size(Vec2::new(28.0, 28.0), egui::Sense::hover());
                ui.painter().rect(
                    sw,
                    CornerRadius::same(7),
                    parsed,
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

            // Startup window mode.
            widgets::form_label(ui, theme, ctx.t("set_window_mode"), "");
            let mode_label = if state.draft.ui.window_mode == "full" {
                ctx.t("mode_full")
            } else {
                ctx.t("mode_compact")
            };
            widgets::combo(ui, theme, "set_window_mode", 250.0, mode_label, |ui| {
                ui.selectable_value(
                    &mut state.draft.ui.window_mode,
                    "compact".to_string(),
                    RichText::new(ctx.t("mode_compact"))
                        .size(12.5)
                        .color(theme.text),
                );
                ui.selectable_value(
                    &mut state.draft.ui.window_mode,
                    "full".to_string(),
                    RichText::new(ctx.t("mode_full"))
                        .size(12.5)
                        .color(theme.text),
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

            // Compact size.
            widgets::form_label(
                ui,
                theme,
                ctx.t("set_compact_size"),
                ctx.t("set_compact_size_hint"),
            );
            ui.horizontal(|ui| {
                ui.add(
                    egui::Slider::new(&mut state.draft.ui.compact_size, 300.0..=700.0)
                        .step_by(10.0)
                        .fixed_decimals(0)
                        .suffix(" px"),
                );
            });
            ui.end_row();
        });
        ui.add_space(4.0);
        hint_text(ui, theme, ctx.t("set_window_mode_hint"));
        hint_text(ui, theme, ctx.t("settings_apply_window"));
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
                                Color32::from_rgb(3, 12, 20),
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
                        // Name.
                        widgets::form_label(ui, theme, ctx.t("set_profile_name"), "");
                        text_field(
                            ui,
                            theme,
                            &mut state.draft.llm.profiles[i].name,
                            "deepseek",
                            260.0,
                        );
                        ui.end_row();

                        // Base URL.
                        widgets::form_label(ui, theme, ctx.t("set_profile_base_url"), "");
                        text_field(
                            ui,
                            theme,
                            &mut state.draft.llm.profiles[i].base_url,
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
                                text_field(
                                    ui,
                                    theme,
                                    &mut state.draft.llm.profiles[i].api_key,
                                    "sk-…",
                                    300.0,
                                );
                            } else {
                                widgets::password_input(
                                    ui,
                                    theme,
                                    &mut state.draft.llm.profiles[i].api_key,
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

                        // Model.
                        widgets::form_label(ui, theme, ctx.t("set_profile_model"), "");
                        text_field(
                            ui,
                            theme,
                            &mut state.draft.llm.profiles[i].model,
                            "deepseek-chat",
                            320.0,
                        );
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
                                egui::Slider::new(
                                    &mut state.draft.llm.profiles[i].temperature,
                                    0.0..=2.0,
                                )
                                .fixed_decimals(2)
                                .show_value(true),
                            );
                        });
                        ui.end_row();

                        // Max tokens.
                        widgets::form_label(ui, theme, ctx.t("set_profile_max_tokens"), "");
                        ui.add(
                            egui::DragValue::new(&mut state.draft.llm.profiles[i].max_tokens)
                                .range(1..=131_072)
                                .speed(16.0),
                        );
                        ui.end_row();

                        // Capabilities.
                        widgets::form_label(ui, theme, ctx.t("set_profile_caps"), "");
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 18.0;
                            check(
                                ui,
                                theme,
                                &mut state.draft.llm.profiles[i].supports_tools,
                                ctx.t("set_profile_tools"),
                            );
                            check(
                                ui,
                                theme,
                                &mut state.draft.llm.profiles[i].vision,
                                ctx.t("set_profile_vision"),
                            );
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
            ui.add(
                egui::DragValue::new(&mut state.draft.llm.max_tool_iterations)
                    .range(1..=64)
                    .speed(0.2),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_history_limit"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.llm.history_limit)
                    .range(1..=500)
                    .speed(0.5),
            );
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_request_timeout"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.llm.request_timeout_s)
                    .range(1..=3600)
                    .speed(1.0)
                    .suffix(" s"),
            );
            ui.end_row();
        });
    });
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
            ui.add_space(4.0);

            grid("set_voice_grid").show(ui, |ui| {
                widgets::form_label(ui, theme, ctx.t("set_stt_model"), "");
                text_field(
                    ui,
                    theme,
                    &mut state.draft.voice.stt_model,
                    "~/.local/share/xyrion/models/ggml-small-q5_0.bin",
                    430.0,
                );
                ui.end_row();

                widgets::form_label(ui, theme, ctx.t("set_stt_language"), "");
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

                widgets::form_label(ui, theme, ctx.t("set_stt_initial_prompt"), "");
                text_field(
                    ui,
                    theme,
                    &mut state.draft.voice.stt_initial_prompt,
                    "Halo, ini percakapan bahasa Indonesia dan Inggris.",
                    480.0,
                );
                ui.end_row();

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
            widgets::banner(ui, theme, ctx.t("set_wake_note"), widgets::BannerKind::Warn);
            ui.add_space(8.0);
            grid("set_wake_grid").show(ui, |ui| {
                widgets::form_label(ui, theme, ctx.t("set_wake_enabled"), "");
                check(
                    ui,
                    theme,
                    &mut state.draft.audio.wake_enabled,
                    ctx.t("enabled"),
                );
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

                widgets::form_label(ui, theme, ctx.t("set_wake_model"), "");
                text_field(
                    ui,
                    theme,
                    &mut state.draft.audio.wake_model,
                    "~/.local/share/xyrion/models/wake/hey_xiryuu.onnx",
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
            });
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
                    "perm_screenshot",
                    ctx.t("perm_screenshot"),
                    &mut state.draft.permissions.screenshot,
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

        subhead(ui, theme, ctx.t("inbox_jobs"));
        grid("set_jobs_grid").show(ui, |ui| {
            widgets::form_label(ui, theme, ctx.t("set_jobs_enabled"), "");
            check(ui, theme, &mut state.draft.jobs.enabled, ctx.t("enabled"));
            ui.end_row();

            widgets::form_label(ui, theme, ctx.t("set_jobs_poll"), "");
            ui.add(
                egui::DragValue::new(&mut state.draft.jobs.poll_interval_ms)
                    .range(50..=60_000)
                    .speed(10.0)
                    .suffix(" ms"),
            );
            ui.end_row();
        });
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
