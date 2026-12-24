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
}

impl Default for ChatUi {
    fn default() -> Self {
        Self {
            input: String::new(),
            markdown: crate::ui::markdown::MarkdownCache::new(),
        }
    }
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
    crate::i18n::t(lang, super::compact::hint_key(state))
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

/// Header chip showing which brain answers a conversational turn.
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
) {
    let theme = ctx.theme;
    let max_w = bubble_max_width(ui.available_width());
    // Frame adds 12 px inner margin on both sides; constrain the inner width so
    // the whole bubble (content + padding) stays within `max_w`.
    let inner_max = (max_w - 24.0).max(80.0);
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(12, 9))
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
                                .extra_letter_spacing(0.8),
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
                ui.add_space(3.0);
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
                            Label::new(RichText::new(&msg.text).size(13.5).color(text_color))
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

fn message(
    ui: &mut Ui,
    ctx: &Ctx,
    idx: usize,
    msgs: &[ChatMessage],
    md_cache: &mut crate::ui::markdown::MarkdownCache,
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
                    md_cache,
                    media_ui,
                    mctx,
                );
            });
            ui.add_space(6.0);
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
                        md_cache,
                        media_ui,
                        mctx,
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
                        md_cache,
                        media_ui,
                        mctx,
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
            ui.add_space(8.0);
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

    widgets::page_header(ui, theme, ctx.t("tab_chat"), ctx.t("tab_chat_sub"), |ui| {
        if !snap.active_session.is_empty() {
            widgets::pill(
                ui,
                &format!(
                    "{} · {}",
                    ctx.t("chat_session"),
                    widgets::shorten_middle(&snap.active_session, 18)
                ),
                theme.muted,
                theme.card,
            );
        }
        // Which brain answers: Live (native audio) or the text model. Read from
        // the active config at render time; never triggers a connection.
        brain_pill(ui, ctx);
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

    // Bottom area (input/question panel + state hint + composer). Using a
    // bottom panel lets the transcript above shrink/grow dynamically when the
    // assistant asks for input, without hard-coded heights.
    let confirm_pending = snap.confirm.is_some();
    let input_pending = snap.input_request.is_some();
    let listening = snap.state == AssistantState::Listening;
    let active = !matches!(
        snap.state,
        AssistantState::Idle | AssistantState::Error | AssistantState::Offline
    );
    // While listening, Enter anywhere (or Send) ends the recording and sends the
    // spoken transcript (typed text is kept in the box for later).
    let finish_enter = listening
        && !confirm_pending
        && !input_pending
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
                ui.add_space(6.0);
            }

            // State hint row (talking / listening / thinking…), always localized.
            let hint = state_hint(ctx.lang, snap.state);
            let (hint_rect, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), egui::Sense::hover());
            {
                let col = theme.state_color(snap.state);
                let pulse = 0.55 + 0.45 * (ctx.time * 5.0).sin();
                let p = ui.painter();
                let c = egui::pos2(hint_rect.min.x + 8.0, hint_rect.center().y);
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
            ui.add_space(4.0);

            // v0.13 live interim transcript (Gemini Live) in the composer/chat.
            // Non-final, never touches history; the final transcript replaces it.
            let interim = snap.voice_interim.trim();
            if !interim.is_empty() {
                let pulse = 0.55 + 0.45 * (ctx.time * 6.0).sin();
                let live_col = theme::with_alpha(theme.accent, 0.55 + 0.35 * pulse);
                Frame::new()
                    .fill(theme::with_alpha(theme.card_hi, 0.92))
                    .stroke(Stroke::new(1.0, live_col))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(10, 7))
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

            // Composer.
            let composer_locked = confirm_pending || input_pending;
            Frame::new()
                .fill(theme.card)
                .stroke(Stroke::new(1.0, theme.border))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let mut send_requested = false;
                    let mut enter = false;
                    let mut shift = false;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let btn_w = 78.0;
                        let mic_w = 66.0;
                        let te_w = (ui.available_width() - btn_w - mic_w - 16.0).max(120.0);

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
                            .corner_radius(CornerRadius::same(9))
                            .min_size(Vec2::new(mic_w, 38.0));
                        if ui
                            .add_enabled(!confirm_pending, mic)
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

                        let hint = if input_pending {
                            super::input::tr(ctx.lang, "answer_wait_hint")
                        } else if listening {
                            ctx.t("chat_input_hint_listening")
                        } else {
                            ctx.t("chat_input_hint")
                        };
                        let te = TextEdit::multiline(&mut state.input)
                            .hint_text(RichText::new(hint).size(12.5).color(theme.faint))
                            .desired_width(te_w)
                            .desired_rows(2)
                            .return_key(None)
                            .font(egui::FontId::new(13.5, egui::FontFamily::Proportional))
                            .margin(Margin::symmetric(8, 7))
                            .text_color(theme.text);
                        let resp = ui.add_enabled(!composer_locked, te);
                        let focused = resp.has_focus();
                        let key =
                            ui.input(|i| (i.key_pressed(egui::Key::Enter), i.modifiers.shift));
                        enter = key.0;
                        shift = key.1;
                        let can_send =
                            (!state.input.trim().is_empty() || listening) && !composer_locked;
                        let send_label = if listening {
                            ctx.t("chat_send_voice")
                        } else {
                            ctx.t("chat_send")
                        };
                        let btn = egui::Button::new(
                            RichText::new(send_label)
                                .color(Color32::from_rgb(3, 12, 20))
                                .strong(),
                        )
                        .fill(if can_send {
                            theme.accent
                        } else {
                            theme::mix(theme.accent, theme.card, 0.72)
                        })
                        .stroke(Stroke::new(1.0, theme.accent_border))
                        .corner_radius(CornerRadius::same(9))
                        .min_size(Vec2::new(btn_w, 38.0));
                        let btn = ui.add_enabled(can_send, btn);
                        let send_tip = if listening {
                            ctx.t("chat_send_voice_tip")
                        } else {
                            ctx.t("chat_send_tip")
                        };
                        if btn.on_hover_text(send_tip).clicked() {
                            send_requested = true;
                        }
                        // Enter sends; Shift+Enter inserts a newline (return_key is disabled
                        // so the widget itself never inserts newlines).
                        if focused && enter && !composer_locked {
                            if shift {
                                state.input.push('\n');
                            } else {
                                send_requested = true;
                            }
                        }
                    });
                    if send_requested && !composer_locked {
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
    ScrollArea::vertical()
        .id_salt("chat_scroll")
        .max_height(ui.available_height().max(80.0))
        .auto_shrink([false, false])
        .stick_to_bottom(true)
        .show(ui, |ui| {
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
            } else {
                for idx in 0..msgs.len() {
                    ui.scope(|ui| {
                        ui.set_width(max_w);
                        ui.set_max_width(max_w);
                        message(ui, ctx, idx, msgs, &mut state.markdown, media_ui, mctx);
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
