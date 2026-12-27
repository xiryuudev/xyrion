//! Chat tab: transcript with bubbles, collapsible tool-step summaries and the
//! multiline composer (Enter sends, Shift+Enter inserts a newline).

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Label, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, TextWrapMode, Ui, Vec2,
};

use std::sync::atomic::Ordering;

use crate::config::Config;
use crate::i18n::Lang;
use crate::state::{AssistantState, BackendMsg, ChatMessage, ChatRole};

use super::theme;
use super::{widgets, Ctx};

pub struct ChatUi {
    pub input: String,
    pub markdown: crate::ui::markdown::MarkdownCache,
    /// Model / reasoning / Live brain popover anchored under the header chip.
    model_menu_open: bool,
    /// Inline edit draft: (DB row id, text) of the user message being edited.
    editing: Option<(i64, String)>,
    /// Focus the composer on the next enabled frame (after a suggestion click).
    focus_input: bool,
    /// Session identity of the previous frame (viewing id + active session);
    /// when it changes we jump the transcript to the bottom once.
    last_session_key: String,
    /// Set on session change; consumed by the ScrollArea builder.
    jump_to_bottom: bool,
}

impl Default for ChatUi {
    fn default() -> Self {
        Self {
            input: String::new(),
            markdown: crate::ui::markdown::MarkdownCache::new(),
            model_menu_open: false,
            editing: None,
            focus_input: false,
            last_session_key: String::new(),
            jump_to_bottom: false,
        }
    }
}

/// One-off chat strings (the shared i18n table is owned elsewhere; same rule
/// as the other one-off strings in settings.rs).
fn tr<'a>(ctx: &Ctx, id: &'a str, en: &'a str) -> &'a str {
    if ctx.lang == Lang::Id {
        id
    } else {
        en
    }
}

/// Reasoning-effort choices in the header popover: `(config value, i18n key)`.
fn reasoning_options() -> [(&'static str, &'static str); 5] {
    [
        ("", "set_profile_reasoning_auto"),
        ("none", "set_effort_none"),
        ("low", "set_effort_low"),
        ("medium", "set_effort_medium"),
        ("high", "set_effort_high"),
    ]
}

fn parse_hms(s: &str) -> Option<i64> {
    let mut it = s.trim().split(':');
    let h: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let sec: i64 = it.next()?.parse().ok()?;
    Some(h * 3600 + m * 60 + sec)
}

/// Compact token count for the chat token meter (e.g. `1.2k`, `64k`).
fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        let k = n as f64 / 1_000.0;
        if k >= 100.0 {
            format!("{k:.0}k")
        } else {
            format!("{k:.1}k")
        }
    } else {
        n.to_string()
    }
}

/// Seconds between a user message and the assistant reply, if plausible.
fn reply_seconds(prev: Option<&ChatMessage>, cur: &ChatMessage) -> Option<i64> {
    let prev = prev?;
    if prev.role != ChatRole::User {
        return None;
    }
    let a = parse_hms(&prev.time)?;
    let b = parse_hms(&cur.time)?;
    let mut d = b - a;
    if d < 0 {
        d += 24 * 3600;
    }
    if (0..3600).contains(&d) {
        Some(d)
    } else {
        None
    }
}

fn state_hint(lang: Lang, state: AssistantState) -> &'static str {
    crate::i18n::t(lang, widgets::hint_key(state))
}

/// Why the chat header chip says "text model" instead of "Live".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BrainApiReason {
    /// `[llm.live] enabled = false`.
    Disabled,
    /// `[llm.live] brain = "api"`.
    ApiOnly,
    /// No key from any source (config / voice / env).
    NoKey,
}

/// Pure brain-chip decision: `(i18n label key, is_live)`.
///
/// Mirrors `Worker::live_brain_enabled` so the chip cannot claim Live when the
/// backend would use the HTTP profile: Live needs `enabled`, a brain other than
/// `api`, and a resolved key. No network, no environment mutation.
fn brain_chip(cfg: &Config) -> (&'static str, bool) {
    match brain_chip_reason(cfg) {
        None => ("chat_brain_live", true),
        Some(_) => ("chat_brain_api", false),
    }
}

/// Why the chip is on the API brain (`None` = Live).
fn brain_chip_reason(cfg: &Config) -> Option<BrainApiReason> {
    if !cfg.llm.live.enabled {
        return Some(BrainApiReason::Disabled);
    }
    if cfg.llm.live.brain.trim().eq_ignore_ascii_case("api") {
        return Some(BrainApiReason::ApiOnly);
    }
    if cfg.llm.live.resolved_api_key(&cfg.voice).is_empty() {
        return Some(BrainApiReason::NoKey);
    }
    None
}

/// One short hover line explaining the chip state.
fn brain_chip_hover(lang: Lang, live: bool, reason: Option<BrainApiReason>) -> &'static str {
    if live {
        return crate::i18n::t(lang, "chat_brain_live");
    }
    match reason {
        Some(BrainApiReason::NoKey) => crate::i18n::t(lang, "set_brain_not_configured"),
        Some(BrainApiReason::ApiOnly) => "brain = api",
        _ => "Live disabled",
    }
}

/// Header status pill showing which brain answers a conversational turn.
fn brain_pill(ui: &mut Ui, ctx: &Ctx) {
    let cfg = &ctx.snap.config;
    let (label_key, live) = brain_chip(cfg);
    let theme = ctx.theme;
    let (fg, bg) = if live {
        (
            theme::lighten(theme.accent, 0.18),
            theme::mix(theme.accent, theme.card, 0.84),
        )
    } else {
        (theme.muted, theme.card)
    };
    widgets::pill(ui, ctx.t(label_key), fg, bg).on_hover_text(brain_chip_hover(
        ctx.lang,
        live,
        brain_chip_reason(cfg),
    ));
}

/// Read-only preview state + display title for the header session chip.
fn session_view(ctx: &Ctx) -> (Option<String>, String) {
    let s = ctx.shared.lock().unwrap_or_else(|p| p.into_inner());
    let viewing = s.viewing_session.clone();
    let id = viewing.clone().unwrap_or_else(|| s.active_session.clone());
    let title = s
        .sessions
        .iter()
        .find(|x| x.id == id)
        .map(|x| x.title.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| id.clone());
    (viewing, widgets::shorten_middle(&title, 26))
}

/// Persist a header-switcher change: update shared config, save, notify worker.
/// Called without holding the shared lock so the save never blocks the worker.
fn apply_config(ctx: &Ctx, cfg: &Config) {
    {
        let mut s = ctx.shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config = cfg.clone();
    }
    match cfg.save(ctx.paths) {
        Ok(()) => {
            let _ = ctx.tx.send(BackendMsg::SettingsChanged);
            crate::state::with_shared(ctx.shared, |s| {
                s.toast(
                    tr(ctx, "Model/brain diperbarui", "Model/brain updated"),
                    false,
                )
            });
        }
        Err(e) => {
            crate::state::with_shared(ctx.shared, |s| {
                s.toast(
                    format!(
                        "{}: {e}",
                        tr(ctx, "Gagal menyimpan config", "Could not save the config",)
                    ),
                    true,
                )
            });
        }
    }
}

/// Copy a message body, toasting success/failure honestly (same rule as the
/// code-block copy in markdown.rs).
fn copy_message(ui_ctx: &egui::Context, ctx: &Ctx, text: &str) {
    match crate::clipboard::copy_text(ui_ctx, text) {
        crate::clipboard::CopyOutcome::WaylandVerified
        | crate::clipboard::CopyOutcome::EguiFallback => {
            crate::state::with_shared(ctx.shared, |s| s.toast(tr(ctx, "Disalin", "Copied"), false));
        }
        crate::clipboard::CopyOutcome::Failed => {
            crate::state::with_shared(ctx.shared, |s| s.toast(ctx.t("toast_copy_failed"), true));
        }
    }
}

/// Subtle action chip under a message bubble (transparent until hovered).
fn action_button(ui: &mut Ui, theme: &theme::Theme, label: &str) -> bool {
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = Vec2::new(8.0, 2.0);
        ui.add(
            egui::Button::new(RichText::new(label).size(10.5).color(theme.muted))
                .frame_when_inactive(false)
                .corner_radius(CornerRadius::same(7))
                .min_size(Vec2::new(0.0, 22.0)),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
    })
    .inner
}

/// Small section heading inside the model popover.
fn section_label(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.add_space(3.0);
    ui.label(
        RichText::new(text)
            .size(10.5)
            .strong()
            .color(theme.muted)
            .extra_letter_spacing(0.4),
    );
}

/// Clickable header chip (model switcher).
fn chip_button(ui: &mut Ui, theme: &theme::Theme, text: &str, active: bool) -> egui::Response {
    let (fill, border, fg) = if active {
        (theme.accent_soft, theme.accent_border, theme.accent_bright)
    } else {
        (theme.card, theme.border, theme.text)
    };
    ui.add(
        egui::Button::new(RichText::new(text).size(11.5).strong().color(fg))
            .fill(fill)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(10))
            .min_size(Vec2::new(0.0, 28.0)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Header popover: model profile, reasoning effort, Live brain order and Live
/// thinking level. `was_open` guards the click-outside close so the opening
/// click on the chip does not immediately dismiss the popover.
fn model_menu(ui: &mut Ui, ctx: &Ctx, state: &mut ChatUi, anchor: egui::Rect, was_open: bool) {
    let theme = ctx.theme;
    let egui_ctx = ui.ctx().clone();
    let screen = egui_ctx.content_rect();
    let width = 300.0;
    let max_x = (screen.right() - width - 8.0).max(screen.left() + 8.0);
    let x = (anchor.right() - width).clamp(screen.left() + 8.0, max_x);
    let mut cfg = ctx.snap.config.clone();
    let mut changed = false;

    let area = egui::Area::new(egui::Id::unique("xyrion_chat_model_menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(x, anchor.bottom() + 6.0))
        .show(&egui_ctx, |ui| {
            Frame::new()
                .fill(theme.panel)
                .stroke(Stroke::new(1.0, theme.border_hi))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::same(14))
                .show(ui, |ui| {
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 5.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(tr(ctx, "Otak & thinking", "Brain & thinking"))
                                .size(12.5)
                                .strong()
                                .color(theme.text),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            brain_pill(ui, ctx);
                        });
                    });

                    // ── Model profile ───────────────────────────────────
                    section_label(ui, theme, tr(ctx, "Profil model", "Model profile"));
                    let profiles: Vec<String> =
                        cfg.llm.profiles.iter().map(|p| p.name.clone()).collect();
                    if profiles.is_empty() {
                        ui.label(
                            RichText::new(tr(
                                ctx,
                                "Belum ada profil — tambahkan di Settings",
                                "No profiles yet — add one in Settings",
                            ))
                            .size(11.5)
                            .color(theme.faint),
                        );
                    }
                    for name in profiles {
                        let selected = name == cfg.llm.active_profile;
                        let label = RichText::new(if name.trim().is_empty() {
                            "(unnamed)".to_string()
                        } else {
                            name.clone()
                        })
                        .size(12.5)
                        .color(if selected {
                            theme.accent_bright
                        } else {
                            theme.text
                        });
                        if ui.selectable_label(selected, label).clicked() && !selected {
                            cfg.llm.active_profile = name;
                            changed = true;
                        }
                    }

                    // ── Reasoning effort (active profile) ──────────────
                    section_label(ui, theme, ctx.t("set_profile_reasoning"));
                    if let Some(idx) = cfg
                        .llm
                        .profiles
                        .iter()
                        .position(|p| p.name == cfg.llm.active_profile)
                    {
                        let current = cfg.llm.profiles[idx]
                            .reasoning_effort
                            .trim()
                            .to_ascii_lowercase();
                        for (value, key) in reasoning_options() {
                            let selected =
                                current == value || (value.is_empty() && current == "auto");
                            let label = RichText::new(ctx.t(key)).size(12.0).color(if selected {
                                theme.accent_bright
                            } else {
                                theme.text
                            });
                            if ui.selectable_label(selected, label).clicked() && !selected {
                                cfg.llm.profiles[idx].reasoning_effort = value.to_string();
                                changed = true;
                            }
                        }
                    } else {
                        ui.label(
                            RichText::new(tr(ctx, "Tidak ada profil aktif", "No active profile"))
                                .size(11.5)
                                .color(theme.faint),
                        );
                    }

                    // ── Brain order ────────────────────────────────────
                    section_label(ui, theme, tr(ctx, "Urutan otak", "Brain order"));
                    let brain = cfg.llm.live.brain.trim().to_ascii_lowercase();
                    for (value, key) in [
                        ("auto", "brain_auto"),
                        ("live", "brain_live"),
                        ("api", "brain_api"),
                    ] {
                        let selected = brain == value || (brain.is_empty() && value == "auto");
                        let label = RichText::new(ctx.t(key)).size(12.0).color(if selected {
                            theme.accent_bright
                        } else {
                            theme.text
                        });
                        if ui.selectable_label(selected, label).clicked() && !selected {
                            cfg.llm.live.brain = value.to_string();
                            changed = true;
                        }
                    }

                    // ── Live thinking level ────────────────────────────
                    section_label(ui, theme, ctx.t("set_brain_thinking"));
                    let thinking = cfg.llm.live.thinking_level.trim().to_ascii_lowercase();
                    for (value, key) in [
                        ("", "set_brain_thinking_default"),
                        ("minimal", "set_brain_thinking_minimal"),
                    ] {
                        let selected = thinking == value;
                        let label = RichText::new(ctx.t(key)).size(12.0).color(if selected {
                            theme.accent_bright
                        } else {
                            theme.text
                        });
                        if ui.selectable_label(selected, label).clicked() && !selected {
                            cfg.llm.live.thinking_level = value.to_string();
                            changed = true;
                        }
                    }
                });
        });

    if changed {
        apply_config(ctx, &cfg);
        egui_ctx.request_repaint();
    }
    if was_open
        && (area.response.clicked_elsewhere()
            || egui_ctx.input(|i| i.key_pressed(egui::Key::Escape)))
    {
        state.model_menu_open = false;
    }
}

/// Read-only banner above the transcript for a previewed old session.
fn viewing_banner(ui: &mut Ui, ctx: &Ctx, viewing: &str) {
    let theme = ctx.theme;
    Frame::new()
        .fill(theme::soften(theme.accent, 0.90))
        .stroke(Stroke::new(1.0, theme.accent_border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                widgets::dot(ui, theme.accent, 10.0);
                ui.add(
                    Label::new(
                        RichText::new(tr(
                            ctx,
                            "Melihat sesi lama — read-only",
                            "Viewing an old session — read-only",
                        ))
                        .size(12.0)
                        .strong()
                        .color(theme.accent_bright),
                    )
                    .selectable(false),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::accent_button(
                        ui,
                        theme,
                        tr(ctx, "Lanjutkan percakapan", "Continue conversation"),
                        true,
                    )
                    .clicked()
                    {
                        let _ = ctx.tx.send(BackendMsg::ResumeSession(viewing.to_string()));
                    }
                    if widgets::ghost_button(ui, theme, tr(ctx, "Sesi baru", "New session"), true)
                        .clicked()
                    {
                        let _ = ctx.tx.send(BackendMsg::NewSession);
                    }
                });
            });
        });
}

/// Suggested prompts shown under the empty-state welcome. Clicking fills the
/// composer and focuses it, so the user can tweak before sending.
fn suggestions(ui: &mut Ui, ctx: &Ctx, state: &mut ChatUi) {
    let theme = ctx.theme;
    let items: [(&'static str, &'static str); 3] = match ctx.lang {
        Lang::Id => [
            ("Ringkas aktivitas hari ini", "Ringkas aktivitas hari ini"),
            ("Apa yang bisa kamu lakukan?", "Apa yang bisa kamu lakukan?"),
            ("Buat rencana untuk tugasku", "Buat rencana untuk tugasku"),
        ],
        Lang::En => [
            ("Summarize today's activity", "Summarize today's activity"),
            ("What can you do?", "What can you do?"),
            ("Plan my next task", "Plan my next task"),
        ],
    };
    ui.vertical_centered(|ui| {
        ui.add_space(2.0);
        ui.label(
            RichText::new(tr(ctx, "Coba tanyakan", "Try asking"))
                .size(11.0)
                .color(theme.faint),
        );
        ui.add_space(6.0);
        ui.spacing_mut().item_spacing.y = 8.0;
        for (text, _) in items {
            let btn = egui::Button::new(RichText::new(text).size(12.5).color(theme.text))
                .fill(theme.card)
                .stroke(Stroke::new(1.0, theme.border))
                .corner_radius(CornerRadius::same(18))
                .min_size(Vec2::new(0.0, 34.0));
            if ui.add(btn).clicked() {
                state.input = text.to_string();
                state.focus_input = true;
            }
        }
    });
}

/// Maximum width of a message bubble for the available row width.
///
/// At most 70% of the row, capped at 600 logical px, and always leaving an
/// 8 px margin on the right so a long prompt can never touch or cross the
/// window edge (the user bubble is right-aligned).
fn bubble_max_width(available: f32) -> f32 {
    let avail = if available.is_finite() {
        available.max(0.0)
    } else {
        0.0
    };
    (avail * 0.70)
        .clamp(180.0, 600.0)
        .min((avail - 8.0).max(120.0))
}

/// Shorten the collapsed tool-step summary header ("3 steps: a → b → c") so a
/// long list of step names cannot widen the chat column.
fn steps_summary(n: usize, word: &str, steps: &[String]) -> String {
    let joined = steps.join(" → ");
    let mut chars = joined.chars();
    let short: String = chars.by_ref().take(96).collect();
    let suffix = if chars.next().is_some() { "…" } else { "" };
    format!("{n} {word}: {short}{suffix}")
}

fn bubble(
    ui: &mut Ui,
    ctx: &Ctx,
    msg: &ChatMessage,
    caption: &str,
    caption_color: Color32,
    fill: Color32,
    border: Color32,
    text_color: Color32,
    extra: Option<String>,
    render_markdown: bool,
    md_cache: &mut crate::ui::markdown::MarkdownCache,
    media_ui: &mut super::media::MediaUi,
    mctx: &crate::media::MediaCtx,
    radius: u8,
) {
    let theme = ctx.theme;
    let max_w = bubble_max_width(ui.available_width());
    // Frame adds 14 px inner margin on both sides; constrain the inner width so
    // the whole bubble (content + padding) stays within `max_w`.
    let inner_max = (max_w - 28.0).max(80.0);
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(radius))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_max_width(inner_max);
            // Explicit vertical layout: `Frame` inherits the parent layout, and
            // in a right-to-left row the caption/text would otherwise sit side
            // by side.
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.add(
                        Label::new(
                            RichText::new(caption)
                                .size(10.0)
                                .strong()
                                .color(caption_color)
                                .extra_letter_spacing(0.9),
                        )
                        .selectable(false),
                    );
                    ui.add(
                        Label::new(
                            RichText::new(format!("· {}", msg.time))
                                .size(10.0)
                                .color(theme.faint),
                        )
                        .selectable(false),
                    );
                    if let Some(extra) = extra {
                        ui.add(
                            Label::new(
                                RichText::new(format!("· {extra}"))
                                    .size(10.0)
                                    .color(theme.faint),
                            )
                            .selectable(false),
                        );
                    }
                });
                ui.add_space(4.0);
                if render_markdown {
                    crate::ui::markdown::render_with_media(
                        ui,
                        &msg.text,
                        md_cache,
                        theme.accent_bright,
                        media_ui,
                        mctx,
                    );
                } else {
                    // Plain user prompt: explicit width scope + Wrap; egui's
                    // Label breaks long unbroken tokens anywhere when wrapping.
                    ui.scope(|ui| {
                        ui.set_max_width(inner_max);
                        ui.add(
                            Label::new(RichText::new(&msg.text).size(14.0).color(text_color))
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(true),
                        );
                    });
                }
            });
        });
}

/// True when the active profile explicitly disables model reasoning. In that
/// mode the UI must not render live or historical "Thinking" blocks even if a
/// gateway misbehaves and leaks `reasoning_content`.
fn reasoning_off(ctx: &Ctx) -> bool {
    ctx.snap
        .config
        .active_profile()
        .map(|p| crate::backend::llm::reasoning_is_off(&p.reasoning_effort))
        .unwrap_or(false)
}

/// Render one message (bubble, thinking, steps and the action row). The action
/// row is a subtle row under the bubble; copy is always available, edit and
/// regenerate only when the session is not a read-only preview and the
/// assistant is idle.
#[allow(clippy::too_many_arguments)]
fn message(
    ui: &mut Ui,
    ctx: &Ctx,
    idx: usize,
    msgs: &[ChatMessage],
    last_assistant: Option<usize>,
    viewing: bool,
    busy: bool,
    state: &mut ChatUi,
    media_ui: &mut super::media::MediaUi,
    mctx: &crate::media::MediaCtx,
) {
    let theme = ctx.theme;
    let msg = &msgs[idx];
    let prev = if idx > 0 { Some(&msgs[idx - 1]) } else { None };

    match msg.role {
        ChatRole::System => {
            ui.vertical_centered(|ui| {
                ui.add(
                    Label::new(
                        RichText::new(format!("{} · {}", msg.time, msg.text))
                            .size(11.5)
                            .italics()
                            .color(theme.muted),
                    )
                    .wrap_mode(TextWrapMode::Wrap),
                );
            });
            ui.add_space(4.0);
        }
        ChatRole::User => {
            let editing_here = msg.db_id.is_some()
                && state
                    .editing
                    .as_ref()
                    .is_some_and(|(id, _)| Some(*id) == msg.db_id);
            if editing_here {
                let max_w = bubble_max_width(ui.available_width());
                let inner_max = (max_w - 28.0).max(80.0);
                let mut send: Option<(i64, String)> = None;
                let mut cancel = false;
                ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                    Frame::new()
                        .fill(theme.card)
                        .stroke(Stroke::new(1.0, theme.accent_border))
                        .corner_radius(CornerRadius::same(18))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.set_max_width(inner_max);
                            ui.vertical(|ui| {
                                ui.set_max_width(inner_max);
                                ui.label(
                                    RichText::new(tr(ctx, "Ubah pesan", "Edit message"))
                                        .size(10.5)
                                        .strong()
                                        .color(theme.muted),
                                );
                                if let Some((eid, buf)) = state.editing.as_mut() {
                                    ui.add(
                                        TextEdit::multiline(buf)
                                            .desired_rows(2)
                                            .desired_width(inner_max - 8.0)
                                            .font(egui::FontId::new(
                                                13.5,
                                                egui::FontFamily::Proportional,
                                            ))
                                            .margin(Margin::symmetric(8, 7))
                                            .text_color(theme.text),
                                    );
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        let can = !buf.trim().is_empty();
                                        if widgets::accent_button(
                                            ui,
                                            theme,
                                            tr(ctx, "Kirim ulang", "Send again"),
                                            can,
                                        )
                                        .clicked()
                                            && can
                                        {
                                            send = Some((*eid, buf.trim().to_string()));
                                        }
                                        if widgets::ghost_button(ui, theme, ctx.t("cancel"), true)
                                            .clicked()
                                        {
                                            cancel = true;
                                        }
                                    });
                                }
                            });
                        });
                });
                if cancel {
                    state.editing = None;
                } else if let Some((db_id, text)) = send {
                    let _ = ctx.tx.send(BackendMsg::EditAndResend { db_id, text });
                    state.editing = None;
                }
                ui.add_space(8.0);
            } else {
                let caption = ctx.t("chat_you").to_uppercase();
                ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                    bubble(
                        ui,
                        ctx,
                        msg,
                        &caption,
                        theme.muted,
                        theme.accent_soft,
                        theme.accent_border,
                        theme.text,
                        None,
                        false,
                        &mut state.markdown,
                        media_ui,
                        mctx,
                        18,
                    );
                });
                ui.add_space(2.0);
                // Fixed-height row: `with_layout(... Align::Center)` directly in
                // the transcript column would take the remaining ScrollArea
                // height and vertically centre the buttons, pushing the next
                // message far down (intermittent huge-gap bug).
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), 22.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        if !viewing && !busy {
                            if let Some(db_id) = msg.db_id {
                                if action_button(ui, theme, tr(ctx, "Ubah", "Edit")) {
                                    state.editing = Some((db_id, msg.text.clone()));
                                }
                            }
                        }
                        if action_button(ui, theme, tr(ctx, "Salin", "Copy")) {
                            copy_message(ui.ctx(), ctx, &msg.text);
                        }
                    },
                );
                ui.add_space(8.0);
            }
        }
        ChatRole::Assistant => {
            let caption = format!("{}", ctx.t("chat_assistant").to_uppercase());
            let secs = reply_seconds(prev, msg);
            let extra = secs.map(|s| {
                if s < 60 {
                    format!("{s}s")
                } else {
                    format!("{}m {:02}s", s / 60, s % 60)
                }
            });
            if msg.error {
                let fill = crate::ui::theme::mix(theme.error, theme.bg, 0.86);
                let border = crate::ui::theme::mix(theme.error, theme.border, 0.40);
                let text = crate::ui::theme::lighten(theme.error, 0.25);
                let caption = format!("{} · {}", caption, ctx.t("chat_error_badge").to_uppercase());
                ui.with_layout(Layout::left_to_right(Align::TOP), |ui| {
                    bubble(
                        ui,
                        ctx,
                        msg,
                        &caption,
                        theme.error,
                        fill,
                        border,
                        text,
                        extra,
                        true,
                        &mut state.markdown,
                        media_ui,
                        mctx,
                        16,
                    );
                });
            } else {
                ui.with_layout(Layout::left_to_right(Align::TOP), |ui| {
                    bubble(
                        ui,
                        ctx,
                        msg,
                        &caption,
                        theme.accent_bright,
                        theme.card,
                        theme.border,
                        theme.text,
                        extra,
                        true,
                        &mut state.markdown,
                        media_ui,
                        mctx,
                        16,
                    );
                });
            }

            // Model thinking/reasoning (in-memory only, collapsed by default).
            // Hidden entirely when the user explicitly turned reasoning off.
            if !reasoning_off(ctx) {
                if let Some(thinking) = msg.thinking.as_deref().filter(|t| !t.trim().is_empty()) {
                    ui.add_space(2.0);
                    let max_w = (ui.available_width() * 0.82).clamp(200.0, 720.0);
                    ui.scope(|ui| {
                        ui.set_max_width(max_w);
                        egui::CollapsingHeader::new(
                            RichText::new("Thinking")
                                .size(11.0)
                                .italics()
                                .color(theme.muted),
                        )
                        .id_salt(("chat_thinking", msg.id))
                        .default_open(false)
                        .show_background(false)
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt(("chat_thinking_scroll", msg.id))
                                .max_height(180.0)
                                .show(ui, |ui| {
                                    ui.add(
                                        Label::new(
                                            RichText::new(thinking)
                                                .size(11.0)
                                                .monospace()
                                                .color(theme.muted),
                                        )
                                        .wrap_mode(TextWrapMode::Wrap)
                                        .selectable(true),
                                    );
                                });
                        });
                    });
                }
            }

            // Collapsible step summary: "3 steps: a → b → c".
            if !msg.steps.is_empty() {
                let n = msg.steps.len();
                let word = if n == 1 {
                    ctx.t("chat_steps_one")
                } else {
                    ctx.t("chat_steps")
                };
                let header = steps_summary(n, word, &msg.steps);
                ui.add_space(2.0);
                let max_w = (ui.available_width() * 0.82).clamp(200.0, 720.0);
                ui.scope(|ui| {
                    ui.set_max_width(max_w);
                    egui::CollapsingHeader::new(
                        RichText::new(header)
                            .size(11.0)
                            .monospace()
                            .color(if msg.error { theme.error } else { theme.muted }),
                    )
                    .id_salt(("chat_steps", msg.id))
                    .default_open(false)
                    .show_background(false)
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("{}:", ctx.t("chat_steps_tip")))
                                .size(10.5)
                                .italics()
                                .color(theme.faint),
                        );
                        for (i, step) in msg.steps.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(
                                    RichText::new(format!("{:02}", i + 1))
                                        .size(10.5)
                                        .monospace()
                                        .color(theme.accent_dim),
                                );
                                ui.add(
                                    Label::new(
                                        RichText::new(step.as_str())
                                            .size(11.5)
                                            .monospace()
                                            .color(theme.text),
                                    )
                                    .wrap_mode(TextWrapMode::Wrap)
                                    .selectable(true),
                                );
                            });
                        }
                    });
                });
            }

            // Action row: copy always, regenerate only on the final assistant
            // message of a live (non-preview), idle session. Explicit 22px row
            // height (see the user-message action row comment).
            ui.add_space(2.0);
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 22.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    if action_button(ui, theme, tr(ctx, "Salin", "Copy")) {
                        copy_message(ui.ctx(), ctx, &msg.text);
                    }
                    if last_assistant == Some(idx) && !viewing && !busy {
                        if action_button(ui, theme, tr(ctx, "Buat ulang", "Regenerate")) {
                            let _ = ctx.tx.send(BackendMsg::RegenerateLast);
                        }
                    }
                },
            );
            ui.add_space(10.0);
        }
    }
}

pub fn show(
    ui: &mut Ui,
    ctx: &Ctx,
    state: &mut ChatUi,
    input_ui: &mut super::input::InputUi,
    media_ui: &mut super::media::MediaUi,
    mctx: &crate::media::MediaCtx,
) {
    let theme = ctx.theme;
    let snap = ctx.snap;
    let msgs: &[ChatMessage] = &snap.conversation;
    let (viewing_id, session_title) = session_view(ctx);
    let viewing = viewing_id.is_some();
    let busy = !matches!(
        snap.state,
        AssistantState::Idle | AssistantState::Error | AssistantState::Offline
    );
    // An inline edit is invalidated by a preview switch or a busy turn.
    if viewing || busy {
        state.editing = None;
    }

    let mut model_anchor: Option<egui::Rect> = None;
    let was_menu_open = state.model_menu_open;
    widgets::page_header(ui, theme, ctx.t("tab_chat"), ctx.t("tab_chat_sub"), |ui| {
        // Model / brain / thinking switcher (popover anchored under this chip).
        let profile = snap.config.llm.active_profile.trim();
        let profile = if profile.is_empty() { "—" } else { profile };
        let chip = format!("{}: {} →", tr(ctx, "Otak", "Brain"), profile);
        let chip_resp = chip_button(ui, theme, &chip, state.model_menu_open).on_hover_text(tr(
            ctx,
            "Pilih model, reasoning, dan otak Live",
            "Pick model, reasoning and the Live brain",
        ));
        if chip_resp.clicked() {
            state.model_menu_open = !state.model_menu_open;
        }
        model_anchor = Some(chip_resp.rect);

        if widgets::ghost_button(ui, theme, tr(ctx, "Ekspor", "Export"), true)
            .on_hover_text(tr(
                ctx,
                "Ekspor sesi ke Markdown",
                "Export the session to Markdown",
            ))
            .clicked()
        {
            let _ = ctx.tx.send(BackendMsg::ExportSession {
                id: viewing_id.clone(),
            });
        }

        if !session_title.is_empty() {
            let (fg, bg) = if viewing {
                (theme.accent_bright, theme.accent_soft)
            } else {
                (theme.muted, theme.card)
            };
            widgets::pill(
                ui,
                &format!("{} · {}", ctx.t("chat_session"), session_title),
                fg,
                bg,
            );
        }

        // Token meter: last prompt size vs. the active profile's context window.
        if let Some(used) = snap.last_prompt_tokens {
            let context = snap
                .config
                .llm
                .profiles
                .iter()
                .find(|p| p.name == snap.config.llm.active_profile)
                .map(|p| p.context_window)
                .unwrap_or(0);
            let text = if context > 0 {
                format!("{} / {} tok", fmt_tokens(used), fmt_tokens(context.into()))
            } else {
                format!("{} tok", fmt_tokens(used))
            };
            widgets::pill(ui, &text, theme.muted, theme.card);
        }
    });
    ui.add_space(8.0);

    // Old-session preview banner, above the transcript.
    if let Some(view_id) = viewing_id.as_deref() {
        viewing_banner(ui, ctx, view_id);
        ui.add_space(8.0);
    }

    if state.model_menu_open {
        if let Some(anchor) = model_anchor {
            model_menu(ui, ctx, state, anchor, was_menu_open);
        } else {
            state.model_menu_open = false;
        }
    }

    // Bottom area (input/question panel + state hint + composer). Using a
    // bottom panel lets the transcript above shrink/grow dynamically when the
    // assistant asks for input, without hard-coded heights.
    let confirm_pending = snap.confirm.is_some();
    let input_pending = snap.input_request.is_some();
    let listening = snap.state == AssistantState::Listening;
    let active = busy;
    // While listening, Enter anywhere (or Send) ends the recording and sends the
    // spoken transcript (typed text is kept in the box for later).
    let finish_enter = listening
        && !confirm_pending
        && !input_pending
        && !viewing
        && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
    let mut finish_requested = false;

    egui::Panel::bottom("xyrion_chat_bottom")
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::NONE)
        .show(ui, |ui| {
            // User input / questions requested by the assistant (dashboard
            // mode): card above the composer. In compact mode this renders as
            // a separate floating window instead (see ui::input).
            if input_pending {
                input_ui.show_dashboard(ui, ctx);
                ui.add_space(8.0);
            }

            // State hint pill (talking / listening / thinking…), always localized.
            let hint = state_hint(ctx.lang, snap.state);
            let (hint_rect, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), egui::Sense::hover());
            {
                let col = theme.state_color(snap.state);
                let pulse = 0.55 + 0.45 * (ctx.time * 5.0).sin();
                let p = ui.painter();
                p.rect_filled(
                    hint_rect,
                    CornerRadius::same(11),
                    theme::with_alpha(theme.card, 0.55),
                );
                let c = egui::pos2(hint_rect.min.x + 12.0, hint_rect.center().y);
                p.circle_filled(
                    c,
                    5.0,
                    crate::ui::theme::with_alpha(col, 0.18 * pulse + 0.12),
                );
                p.circle_filled(c, 2.6, col);
                p.text(
                    egui::pos2(c.x + 12.0, c.y),
                    egui::Align2::LEFT_CENTER,
                    hint,
                    egui::FontId::new(11.5, egui::FontFamily::Proportional),
                    if snap.state == AssistantState::Idle {
                        theme.muted
                    } else {
                        col
                    },
                );
            }
            ui.add_space(6.0);

            // v0.13 live interim transcript (Gemini Live) in the composer/chat.
            // Non-final, never touches history; the final transcript replaces it.
            let interim = snap.voice_interim.trim();
            if !interim.is_empty() {
                let pulse = 0.55 + 0.45 * (ctx.time * 6.0).sin();
                let live_col = theme::with_alpha(theme.accent, 0.55 + 0.35 * pulse);
                Frame::new()
                    .fill(theme::with_alpha(theme.card_hi, 0.92))
                    .stroke(Stroke::new(1.0, live_col))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            let (r, _) =
                                ui.allocate_exact_size(Vec2::new(7.0, 7.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 3.5, live_col);
                            ui.label(
                                RichText::new(ctx.t("voice_interim_label"))
                                    .size(11.0)
                                    .strong()
                                    .color(live_col),
                            );
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(crate::backend::truncate_exact(interim, 240))
                                    .size(12.5)
                                    .color(theme.text),
                            );
                        });
                    });
                ui.add_space(6.0);
                ui.ctx().request_repaint();
            }

            // Composer: rounded card, taller input, pill buttons.
            let composer_locked = confirm_pending || input_pending;
            let disabled = composer_locked || viewing;
            Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(
                    1.0,
                    if viewing {
                        theme.border_hi
                    } else {
                        theme.border
                    },
                ))
                .corner_radius(CornerRadius::same(18))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let mut send_requested = false;
                    let mut enter = false;
                    let mut shift = false;

                    let hint = if viewing {
                        tr(
                            ctx,
                            "Sesi lama — lanjutkan untuk mengetik",
                            "Old session — continue it to type",
                        )
                    } else if input_pending {
                        super::input::tr(ctx.lang, "answer_wait_hint")
                    } else if listening {
                        ctx.t("chat_input_hint_listening")
                    } else {
                        ctx.t("chat_input_hint")
                    };
                    let te = TextEdit::multiline(&mut state.input)
                        .hint_text(RichText::new(hint).size(13.0).color(theme.faint))
                        .desired_width(ui.available_width())
                        .desired_rows(2)
                        .return_key(None)
                        .font(egui::FontId::new(14.0, egui::FontFamily::Proportional))
                        .margin(Margin::symmetric(10, 8))
                        .text_color(theme.text);
                    let resp = ui.add_enabled(!disabled, te);
                    if state.focus_input && !disabled {
                        resp.request_focus();
                        state.focus_input = false;
                    }
                    let focused = resp.has_focus();
                    let key = ui.input(|i| (i.key_pressed(egui::Key::Enter), i.modifiers.shift));
                    let _ = (enter, shift);
                    enter = key.0;
                    shift = key.1;
                    ui.add_space(6.0);

                    let can_send = (!state.input.trim().is_empty() || listening) && !disabled;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        // Mic / Stop toggle (matches the compact orb's controls).
                        // Stop stays available while the assistant waits for
                        // input, so it can also cancel the request.
                        let (mic_label, mic_tip) = if active {
                            (ctx.t("btn_stop"), ctx.t("btn_stop_tip"))
                        } else {
                            (ctx.t("btn_trigger"), ctx.t("btn_trigger_tip"))
                        };
                        let mic =
                            egui::Button::new(RichText::new(mic_label).size(12.0).strong().color(
                                if active {
                                    theme.text
                                } else {
                                    Color32::from_rgb(3, 12, 20)
                                },
                            ))
                            .fill(if active { theme.card_hi } else { theme.accent })
                            .stroke(Stroke::new(
                                1.0,
                                if active {
                                    theme.border
                                } else {
                                    theme::lighten(theme.accent, 0.25)
                                },
                            ))
                            .corner_radius(CornerRadius::same(18))
                            .min_size(Vec2::new(78.0, 36.0));
                        if ui
                            .add_enabled(!disabled, mic)
                            .on_hover_text(mic_tip)
                            .clicked()
                        {
                            if active {
                                snap.cancel.store(true, Ordering::SeqCst);
                                let _ = ctx.tx.send(BackendMsg::Stop);
                            } else {
                                let _ = ctx.tx.send(BackendMsg::StartListening);
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let send_label = if listening {
                                ctx.t("chat_send_voice")
                            } else {
                                ctx.t("chat_send")
                            };
                            let send_tip = if listening {
                                ctx.t("chat_send_voice_tip")
                            } else {
                                ctx.t("chat_send_tip")
                            };
                            let btn = egui::Button::new(
                                RichText::new(format!("{send_label} ↑"))
                                    .color(Color32::from_rgb(3, 12, 20))
                                    .strong(),
                            )
                            .fill(if can_send {
                                theme.accent
                            } else {
                                theme::mix(theme.accent, theme.card, 0.72)
                            })
                            .stroke(Stroke::new(1.0, theme.accent_border))
                            .corner_radius(CornerRadius::same(18))
                            .min_size(Vec2::new(88.0, 36.0));
                            let btn = ui.add_enabled(can_send, btn);
                            if btn.on_hover_text(send_tip).clicked() {
                                send_requested = true;
                            }
                        });
                    });

                    // Enter sends; Shift+Enter inserts a newline (return_key is disabled
                    // so the widget itself never inserts newlines).
                    if focused && enter && !disabled {
                        if shift {
                            state.input.push('\n');
                        } else {
                            send_requested = true;
                        }
                    }
                    if send_requested && !disabled {
                        if listening {
                            finish_requested = true;
                        } else {
                            let text = state.input.trim().to_string();
                            if !text.is_empty() {
                                state.input.clear();
                                let _ = ctx.tx.send(BackendMsg::UserText { text, speak: true });
                            }
                        }
                    }
                });
        });

    let max_w = (ui.available_width() - 8.0).max(160.0);
    // Regenerate only applies to the final assistant message of the transcript.
    let last_assistant = msgs
        .iter()
        .rposition(|m| m.role == ChatRole::Assistant)
        .filter(|&i| i + 1 == msgs.len());
    // Jump to the newest message whenever the displayed session changes
    // (app start restore, Open/Resume session, new chat) — a fresh ScrollArea
    // otherwise starts at offset 0 (oldest message).
    let session_key = format!("{:?}|{}", viewing_id, snap.active_session);
    if state.last_session_key != session_key {
        state.last_session_key = session_key;
        state.jump_to_bottom = true;
    }
    let mut scroll = ScrollArea::vertical()
        .id_salt("chat_scroll")
        .max_height(ui.available_height().max(80.0))
        .auto_shrink([false, false])
        .stick_to_bottom(true);
    if state.jump_to_bottom {
        // A huge FINITE offset: egui clamps it to the content height in
        // `clamped_offset`; f32::INFINITY makes layout rects NaN and panics.
        scroll = scroll.vertical_scroll_offset(1.0e6);
        state.jump_to_bottom = false;
    }
    scroll.show(ui, |ui| {
        // Pin the transcript content to the viewport width. A wide child
        // (long token, table, code block, tool step) must never widen the
        // scroll content, because right-aligned user bubbles would then be
        // anchored to the expanded right edge and clipped by the window.
        ui.set_width(max_w);
        ui.set_max_width(max_w);
        if msgs.is_empty() {
            widgets::empty_state(
                ui,
                theme,
                ctx.t("chat_empty_title"),
                ctx.t("chat_empty_body"),
            );
            if !viewing {
                suggestions(ui, ctx, state);
            }
        } else {
            for idx in 0..msgs.len() {
                ui.scope(|ui| {
                    ui.set_width(max_w);
                    ui.set_max_width(max_w);
                    message(
                        ui,
                        ctx,
                        idx,
                        msgs,
                        last_assistant,
                        viewing,
                        busy,
                        state,
                        media_ui,
                        mctx,
                    );
                });
            }
            // Live thinking preview while the model reasons (hidden while
            // waiting for user input so the input panel is the focus).
            if snap.thinking.active
                && !reasoning_off(ctx)
                && snap.state != AssistantState::AwaitingInput
            {
                let elapsed = snap
                    .thinking
                    .started
                    .map(|s| s.elapsed().as_secs())
                    .unwrap_or(0);
                let title = format!("Thinking · {elapsed}s");
                egui::CollapsingHeader::new(
                    RichText::new(title)
                        .size(11.5)
                        .monospace()
                        .color(theme.muted),
                )
                .id_salt("chat_live_thinking")
                .default_open(true)
                .show_background(false)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("chat_live_thinking_scroll")
                        .max_height(220.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            let text = snap.thinking.text.trim();
                            if text.is_empty() {
                                ui.add(
                                    Label::new(
                                        RichText::new("…")
                                            .size(11.0)
                                            .monospace()
                                            .color(theme.faint),
                                    )
                                    .selectable(false),
                                );
                            } else {
                                ui.add(
                                    Label::new(
                                        RichText::new(text)
                                            .size(11.0)
                                            .monospace()
                                            .color(theme.muted),
                                    )
                                    .wrap_mode(TextWrapMode::Wrap)
                                    .selectable(true),
                                );
                            }
                        });
                });
                ui.add_space(6.0);
            }
        }
    });

    if finish_requested || finish_enter {
        let _ = ctx.tx.send(BackendMsg::FinishListening);
    }
}

#[cfg(test)]
mod wrap_tests {
    use super::*;

    #[test]
    fn brain_chip_label_switches_with_config() {
        // Defaults: Live enabled, brain=auto, but no key → text model.
        let mut cfg = Config::default();
        assert_eq!(brain_chip(&cfg), ("chat_brain_api", false));
        assert_eq!(brain_chip_reason(&cfg), Some(BrainApiReason::NoKey));

        // A real key makes it Live.
        cfg.llm.live.api_key = "AIza_TEST_KEY".into();
        assert_eq!(brain_chip(&cfg), ("chat_brain_live", true));
        assert_eq!(brain_chip_reason(&cfg), None);

        // Voice key fallback counts too.
        let mut voice_cfg = Config::default();
        voice_cfg.voice.stt_gemini_api_key = "AIza_VOICE".into();
        assert_eq!(brain_chip(&voice_cfg).1, true);

        // brain = "api" forces the text model even with a key.
        let mut api_cfg = Config::default();
        api_cfg.llm.live.api_key = "AIza_TEST_KEY".into();
        api_cfg.llm.live.brain = "api".into();
        assert_eq!(brain_chip(&api_cfg), ("chat_brain_api", false));
        assert_eq!(brain_chip_reason(&api_cfg), Some(BrainApiReason::ApiOnly));

        // Disabled wins over brain/key.
        let mut off_cfg = Config::default();
        off_cfg.llm.live.api_key = "AIza_TEST_KEY".into();
        off_cfg.llm.live.enabled = false;
        assert_eq!(brain_chip(&off_cfg), ("chat_brain_api", false));
        assert_eq!(brain_chip_reason(&off_cfg), Some(BrainApiReason::Disabled));

        // Hover text names the concrete reason in one line.
        assert_eq!(
            brain_chip_hover(Lang::En, false, Some(BrainApiReason::NoKey)),
            "No Gemini key — Live disabled"
        );
        assert_eq!(
            brain_chip_hover(Lang::En, false, Some(BrainApiReason::ApiOnly)),
            "brain = api"
        );
        assert_eq!(
            brain_chip_hover(Lang::En, false, Some(BrainApiReason::Disabled)),
            "Live disabled"
        );
        assert_eq!(brain_chip_hover(Lang::En, true, None), "Brain: Live");
        for reason in [
            BrainApiReason::Disabled,
            BrainApiReason::ApiOnly,
            BrainApiReason::NoKey,
        ] {
            assert!(!brain_chip_hover(Lang::En, false, Some(reason)).contains('\n'));
        }
    }

    #[test]
    fn reasoning_options_are_accepted_config_values() {
        let opts = reasoning_options();
        let values: Vec<&str> = opts.iter().map(|(v, _)| *v).collect();
        assert_eq!(values, ["", "none", "low", "medium", "high"]);
        assert!(crate::backend::llm::reasoning_is_off(opts[1].0));
        assert!(!crate::backend::llm::reasoning_is_off(opts[0].0));
        assert!(!crate::backend::llm::reasoning_is_off(opts[4].0));
        for (value, key) in opts {
            // The value is stored verbatim on the active profile.
            let mut cfg = Config::default();
            cfg.llm.profiles[0].reasoning_effort = value.to_string();
            assert_eq!(cfg.active_profile().unwrap().reasoning_effort, value);
            // Every option has a visible label in both languages.
            for lang in [Lang::En, Lang::Id] {
                assert!(
                    !crate::i18n::t(lang, key).is_empty(),
                    "missing i18n key {key}"
                );
            }
        }
    }

    #[test]
    fn bubble_width_never_exceeds_the_row_or_600px() {
        for avail in [0.0f32, 120.0, 320.0, 800.0, 1115.0, 1475.0, 1920.0] {
            let w = bubble_max_width(avail);
            assert!(w <= 600.0, "avail {avail}: {w} > 600");
            assert!(
                w <= (avail - 8.0).max(120.0) + 0.001,
                "avail {avail}: {w} exceeds row minus margin"
            );
            assert!(w >= 120.0);
        }
        // 70% of a narrow row, 180 px floor, 600 px cap.
        assert!((bubble_max_width(300.0) - 210.0).abs() < 0.01);
        assert!((bubble_max_width(100.0) - 120.0).abs() < 0.01);
        assert!((bubble_max_width(1475.0) - 600.0).abs() < 0.01);
    }

    #[test]
    fn steps_summary_is_truncated_so_it_cannot_widen_the_chat() {
        let steps = vec!["a".repeat(120), "b".repeat(80)];
        let header = steps_summary(2, "steps", &steps);
        assert!(header.ends_with('…'));
        assert!(header.chars().count() <= 2 + 1 + 5 + 2 + 97);
        let short = vec!["baca_file".to_string(), "tampilkan".to_string()];
        assert_eq!(
            steps_summary(2, "steps", &short),
            "2 steps: baca_file → tampilkan"
        );
    }
}
