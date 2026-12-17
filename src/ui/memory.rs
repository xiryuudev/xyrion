//! Memory tab: facts (add / forget), quick notes (read-only + delete) and
//! token usage stats.

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Label, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, TextWrapMode, Ui, Vec2,
};

use crate::state::{BackendMsg, MemoryFact, NoteInfo};

use super::{theme, widgets, Ctx};

#[derive(Default)]
pub struct MemoryUi {
    pub fact_input: String,
}

pub fn show(ui: &mut Ui, ctx: &Ctx, state: &mut MemoryUi) {
    let theme = ctx.theme;
    let snap = ctx.snap;
    let facts: &[MemoryFact] = &snap.facts;
    let notes: &[NoteInfo] = &snap.notes;

    widgets::page_header(
        ui,
        theme,
        ctx.t("tab_memory"),
        ctx.t("tab_memory_sub"),
        |ui| {
            let fact_word = if facts.len() == 1 {
                ctx.t("memory_facts_one")
            } else {
                ctx.t("memory_facts_count")
            };
            widgets::pill(
                ui,
                &format!("{} {fact_word}", facts.len()),
                theme.muted,
                theme.card,
            );
        },
    );
    ui.add_space(8.0);

    let total_h = ui.available_height().max(120.0);
    ScrollArea::vertical()
        .id_salt("memory_scroll")
        .max_height(total_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let full_w = ui.available_width();
            let right_w = 262.0_f32.min(full_w * 0.36).max(210.0);
            let left_w = (full_w - right_w - 14.0).max(220.0);

            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;

                // ── Left: add fact, facts, notes ──────────────────────────
                ui.allocate_ui_with_layout(
                    Vec2::new(left_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(left_w);
                        // Add-fact row.
                        Frame::new()
                            .fill(theme.card)
                            .stroke(Stroke::new(1.0, theme.border))
                            .corner_radius(CornerRadius::same(11))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let btn_w = 96.0;
                                    let te_w = (ui.available_width() - btn_w - 6.0).max(120.0);
                                    let te = TextEdit::singleline(&mut state.fact_input)
                                        .hint_text(
                                            RichText::new(ctx.t("memory_add_ph"))
                                                .size(12.5)
                                                .color(theme.faint),
                                        )
                                        .desired_width(te_w)
                                        .margin(Margin::symmetric(8, 7))
                                        .text_color(theme.text);
                                    let resp = ui.add(te);
                                    let enter = resp.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                    let mut clicked = false;
                                    let can_add = !state.fact_input.trim().is_empty();
                                    let btn = egui::Button::new(
                                        RichText::new(ctx.t("memory_add"))
                                            .color(Color32::from_rgb(3, 12, 20))
                                            .strong(),
                                    )
                                    .fill(if can_add {
                                        theme.accent
                                    } else {
                                        theme::mix(theme.accent, theme.card, 0.72)
                                    })
                                    .stroke(Stroke::new(1.0, theme.accent_border))
                                    .corner_radius(CornerRadius::same(8))
                                    .min_size(Vec2::new(btn_w, 32.0));
                                    if ui.add_enabled(can_add, btn).clicked() {
                                        clicked = true;
                                    }
                                    if clicked || (enter && can_add) {
                                        let text = state.fact_input.trim().to_string();
                                        if !text.is_empty() {
                                            state.fact_input.clear();
                                            let _ = ctx.tx.send(BackendMsg::AddFact(text));
                                        }
                                    }
                                });
                            });
                        ui.add_space(12.0);

                        // Facts list.
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(ctx.t("memory_facts"))
                                    .size(13.5)
                                    .strong()
                                    .color(theme.text),
                            );
                            widgets::pill(ui, &format!("{}", facts.len()), theme.muted, theme.card);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(ctx.t("memory_delete_tip"))
                                        .size(10.0)
                                        .italics()
                                        .color(theme.faint),
                                );
                            });
                        });
                        ui.add_space(6.0);
                        if facts.is_empty() {
                            Frame::new()
                                .fill(theme.card)
                                .stroke(Stroke::new(1.0, theme.border))
                                .corner_radius(CornerRadius::same(11))
                                .inner_margin(Margin::same(14))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.add(
                                        Label::new(
                                            RichText::new(ctx.t("memory_empty_facts"))
                                                .size(12.0)
                                                .color(theme.muted),
                                        )
                                        .wrap_mode(TextWrapMode::Wrap),
                                    );
                                });
                        } else {
                            for fact in facts {
                                fact_row(ui, ctx, fact);
                                ui.add_space(6.0);
                            }
                        }
                        ui.add_space(12.0);

                        // Notes.
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(ctx.t("memory_notes"))
                                    .size(13.5)
                                    .strong()
                                    .color(theme.text),
                            );
                            widgets::pill(ui, &format!("{}", notes.len()), theme.muted, theme.card);
                        });
                        ui.add_space(6.0);
                        if notes.is_empty() {
                            Frame::new()
                                .fill(theme.card)
                                .stroke(Stroke::new(1.0, theme.border))
                                .corner_radius(CornerRadius::same(11))
                                .inner_margin(Margin::same(14))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.add(
                                        Label::new(
                                            RichText::new(ctx.t("memory_empty_notes"))
                                                .size(12.0)
                                                .color(theme.muted),
                                        )
                                        .wrap_mode(TextWrapMode::Wrap),
                                    );
                                });
                        } else {
                            for note in notes {
                                note_row(ui, ctx, note);
                                ui.add_space(6.0);
                            }
                        }
                        ui.add_space(8.0);
                    },
                );

                // ── Right: usage stats ────────────────────────────────────
                ui.allocate_ui_with_layout(
                    Vec2::new(right_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(right_w);
                        usage_card(ui, ctx);
                    },
                );
            });
        });
}

fn fact_row(ui: &mut Ui, ctx: &Ctx, fact: &MemoryFact) {
    let theme = ctx.theme;
    Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::symmetric(11, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
                        widgets::pill(ui, &format!("#{}", fact.id), theme.faint, theme.bg);
                        if !fact.created_at.trim().is_empty() {
                            ui.add(
                                Label::new(
                                    RichText::new(format!(
                                        "{} {}",
                                        ctx.t("memory_created"),
                                        widgets::shorten_middle(&fact.created_at, 19)
                                    ))
                                    .size(10.0)
                                    .color(theme.faint),
                                )
                                .selectable(false),
                            );
                        }
                    });
                    ui.add(
                        Label::new(RichText::new(&fact.content).size(12.5).color(theme.text))
                            .wrap_mode(TextWrapMode::Wrap)
                            .selectable(true),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                    let del = widgets::ghost_button(ui, theme, ctx.t("delete"), true);
                    if del.on_hover_text(ctx.t("memory_delete_tip")).clicked() {
                        let _ = ctx.tx.send(BackendMsg::DeleteFact(fact.id));
                    }
                });
            });
        });
}

fn note_row(ui: &mut Ui, ctx: &Ctx, note: &NoteInfo) {
    let theme = ctx.theme;
    Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::symmetric(11, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
                        let title = if note.title.trim().is_empty() {
                            "—"
                        } else {
                            note.title.as_str()
                        };
                        ui.add(
                            Label::new(RichText::new(title).size(12.5).strong().color(theme.text))
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(true),
                        );
                        if !note.created_at.trim().is_empty() {
                            ui.add(
                                Label::new(
                                    RichText::new(widgets::shorten_middle(&note.created_at, 19))
                                        .size(10.0)
                                        .color(theme.faint),
                                )
                                .selectable(false),
                            );
                        }
                    });
                    if !note.body.trim().is_empty() {
                        ui.add(
                            Label::new(RichText::new(&note.body).size(12.0).color(theme.muted))
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(true),
                        );
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                    let del = widgets::ghost_button(ui, theme, ctx.t("delete"), true);
                    if del.clicked() {
                        let _ = ctx.tx.send(BackendMsg::DeleteNote(note.id));
                    }
                });
            });
        });
}

fn usage_card(ui: &mut Ui, ctx: &Ctx) {
    let theme = ctx.theme;
    let usage = &ctx.snap.usage;
    let total = usage.prompt_tokens.saturating_add(usage.completion_tokens);
    widgets::section_card(ui, theme, ctx.t("memory_usage"), "", |ui| {
        ui.set_width(ui.available_width());
        let rows: [(&str, u64, Color32); 4] = [
            (ctx.t("memory_usage_requests"), usage.requests, theme.accent),
            (
                ctx.t("memory_usage_prompt"),
                usage.prompt_tokens,
                theme.violet,
            ),
            (
                ctx.t("memory_usage_completion"),
                usage.completion_tokens,
                theme.success,
            ),
            (ctx.t("memory_usage_total"), total, theme.warn),
        ];
        for (i, (label, value, color)) in rows.into_iter().enumerate() {
            if i > 0 {
                ui.add_space(7.0);
                let (rect, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 1.0),
                    egui::Sense::hover(),
                );
                ui.painter().rect_filled(rect, 0, theme.border);
                ui.add_space(7.0);
            }
            ui.horizontal(|ui| {
                ui.label(RichText::new(label).size(11.5).color(theme.muted));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(widgets::format_int(value))
                            .size(16.0)
                            .monospace()
                            .strong()
                            .color(color),
                    );
                });
            });
        }
    });
}
