//! Activity tab: live feed of every step (wake, STT, LLM, tools, jobs…), with a
//! kind filter and expandable monospace detail.

use eframe::egui::{
    self, Color32, CornerRadius, Frame, Label, Margin, RichText, ScrollArea, Stroke, TextWrapMode,
    Ui,
};

use crate::state::{ActivityItem, ActivityKind};

use super::{theme, widgets, Ctx};

#[derive(Default)]
pub struct ActivityUi {
    pub filter: Option<ActivityKind>,
}

fn kind_key(k: ActivityKind) -> &'static str {
    match k {
        ActivityKind::Wake => "kind_wake",
        ActivityKind::Stt => "kind_stt",
        ActivityKind::Llm => "kind_llm",
        ActivityKind::Tool => "kind_tool",
        ActivityKind::Bash => "kind_bash",
        ActivityKind::Web => "kind_web",
        ActivityKind::Skill => "kind_skill",
        ActivityKind::File => "kind_file",
        ActivityKind::Tts => "kind_tts",
        ActivityKind::Job => "kind_job",
        ActivityKind::Memory => "kind_memory",
        ActivityKind::System => "kind_system",
        ActivityKind::Error => "kind_error",
        ActivityKind::Inbox => "kind_inbox",
        ActivityKind::Confirm => "kind_confirm",
    }
}

fn kind_color(theme: &theme::Theme, k: ActivityKind) -> Color32 {
    match k {
        ActivityKind::Wake | ActivityKind::Stt => theme.accent,
        ActivityKind::Llm | ActivityKind::Memory => theme.violet,
        ActivityKind::Tool | ActivityKind::File => theme.accent_bright,
        ActivityKind::Bash | ActivityKind::Job | ActivityKind::Confirm => theme.warn,
        ActivityKind::Web => theme.accent,
        ActivityKind::Skill => theme.success,
        ActivityKind::Tts => theme.speaking,
        ActivityKind::System => theme.muted,
        ActivityKind::Error => theme.error,
        ActivityKind::Inbox => theme.accent_bright,
    }
}

pub fn show(ui: &mut Ui, ctx: &Ctx, state: &mut ActivityUi) {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let items: &[ActivityItem] = &ctx.snap.activity;

    // If the selected filter no longer exists in the feed, fall back to "all".
    if let Some(f) = state.filter {
        if !items.iter().any(|it| it.kind == f) {
            state.filter = None;
        }
    }

    // Header with count.
    let total = items.len();
    let filtered_count = match state.filter {
        Some(f) => items.iter().filter(|it| it.kind == f).count(),
        None => total,
    };
    widgets::page_header(
        ui,
        theme,
        ctx.t("tab_activity"),
        ctx.t("tab_activity_sub"),
        |ui| {
            let count_word = if filtered_count == 1 {
                ctx.t("act_count_one")
            } else {
                ctx.t("act_count")
            };
            widgets::pill(
                ui,
                &format!("{filtered_count} {count_word}"),
                theme.muted,
                theme.card,
            );
        },
    );
    ui.add_space(8.0);

    // Kind filter chips: "All" + kinds currently present (newest first).
    let mut present: Vec<ActivityKind> = Vec::new();
    for it in items.iter().rev() {
        if !present.contains(&it.kind) {
            present.push(it.kind);
        }
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
        let all_active = state.filter.is_none();
        let all = chip(ui, theme, ctx.t("act_filter_all"), all_active, theme.accent);
        if all.clicked() {
            state.filter = None;
        }
        for k in present {
            let active = state.filter == Some(k);
            let label = crate::i18n::t(lang, kind_key(k));
            let c = chip(ui, theme, label, active, kind_color(theme, k));
            if c.clicked() {
                state.filter = if active { None } else { Some(k) };
            }
        }
    });
    ui.add_space(8.0);

    let scroll_h = (ui.available_height() - 2.0).max(80.0);
    ScrollArea::vertical()
        .id_salt("activity_scroll")
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .stick_to_bottom(false)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mut shown = 0usize;
            // Newest first.
            for it in items.iter().rev() {
                if let Some(f) = state.filter {
                    if it.kind != f {
                        continue;
                    }
                }
                shown += 1;
                item_card(ui, ctx, it);
                ui.add_space(6.0);
            }
            if shown == 0 {
                if items.is_empty() {
                    widgets::empty_state(
                        ui,
                        theme,
                        ctx.t("act_empty_title"),
                        ctx.t("act_empty_body"),
                    );
                } else {
                    ui.add_space(20.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(ctx.t("act_empty_title"))
                                .size(13.0)
                                .color(theme.muted),
                        );
                    });
                    ui.add_space(20.0);
                }
            }
        });
}

fn chip(
    ui: &mut Ui,
    theme: &theme::Theme,
    text: &str,
    active: bool,
    color: Color32,
) -> egui::Response {
    let (fg, bg, border) = if active {
        (
            theme::mix(color, Color32::WHITE, 0.25),
            theme::mix(color, theme.card, 0.78),
            theme::mix(color, theme.border, 0.35),
        )
    } else {
        (theme.muted, theme.card, theme.border)
    };
    let btn = egui::Button::new(RichText::new(text).size(11.0).color(fg))
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(14))
        .min_size(egui::vec2(0.0, 24.0));
    ui.add(btn)
}

fn item_card(ui: &mut Ui, ctx: &Ctx, it: &ActivityItem) {
    let theme = ctx.theme;
    let col = kind_color(theme, it.kind);
    let fill = if it.ok {
        theme.card
    } else {
        theme::mix(theme.error, theme.card, 0.86)
    };
    let border = if it.ok {
        theme.border
    } else {
        theme::mix(theme.error, theme.border, 0.55)
    };
    let inner = Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(7.0, 4.0);
                ui.add(
                    Label::new(
                        RichText::new(&it.time)
                            .size(10.5)
                            .monospace()
                            .color(theme.faint),
                    )
                    .selectable(false),
                );
                widgets::pill(
                    ui,
                    crate::i18n::t(ctx.lang, kind_key(it.kind)),
                    theme::lighten(col, 0.18),
                    theme::mix(col, theme.bg, 0.82),
                );
                ui.add(
                    Label::new(
                        RichText::new(&it.title)
                            .size(13.0)
                            .strong()
                            .color(if it.ok {
                                theme.text
                            } else {
                                theme::lighten(theme.error, 0.25)
                            }),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(true),
                );
                if !it.ok {
                    widgets::pill(
                        ui,
                        ctx.t("act_failed"),
                        theme::lighten(theme.error, 0.2),
                        theme::mix(theme.error, theme.bg, 0.78),
                    );
                }
            });
            if !it.summary.trim().is_empty() {
                ui.add_space(3.0);
                ui.add(
                    Label::new(RichText::new(&it.summary).size(12.0).color(theme.muted))
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(true),
                );
            }
            if let Some(detail) = it.detail.as_deref().filter(|d| !d.trim().is_empty()) {
                ui.add_space(4.0);
                egui::CollapsingHeader::new(
                    RichText::new(format!(
                        "{} ({})",
                        ctx.t("act_detail"),
                        detail.lines().count()
                    ))
                    .size(11.0)
                    .color(theme.accent_bright),
                )
                .id_salt(("act_detail", it.id))
                .default_open(false)
                .show_background(false)
                .show(ui, |ui| {
                    widgets::mono_block(ui, theme, detail, 260.0, false, None);
                });
            }

            // Accent line on the left edge of the card, spanning the content.
            let content = ui.min_rect();
            let bar = egui::Rect::from_min_size(
                egui::pos2(content.min.x - 9.0, content.min.y + 2.0),
                egui::vec2(2.5, (content.height() - 4.0).max(8.0)),
            );
            ui.painter().rect_filled(bar, CornerRadius::same(2), col);
        });
    let _ = inner;
}
