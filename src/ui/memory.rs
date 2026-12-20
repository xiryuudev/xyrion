//! Memory tab: facts (add / forget), quick notes (read-only + delete) and
//! token usage stats.

use std::collections::HashSet;

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Label, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, TextWrapMode, Ui, Vec2,
};

use crate::state::{BackendMsg, MemoryFact, NoteInfo};

use super::{theme, widgets, Ctx};

#[derive(Default)]
pub struct MemoryUi {
    pub fact_input: String,
    /// Fact IDs hidden immediately after clicking Delete; reconciled with the
    /// backend snapshot below. This makes the row disappear on the very next
    /// frame even if the worker is busy with an LLM/TTS/recording turn and the
    /// queued `DeleteFact` has not been processed yet.
    pub(crate) pending_facts: HashSet<i64>,
    /// Same optimistic-delete set for quick notes.
    pub(crate) pending_notes: HashSet<i64>,
    facts_epoch: u64,
    notes_epoch: u64,
}

/// Reconcile pending deletes with a new backend snapshot. The snapshot is
/// authoritative: once the facts/notes epoch changes, every pending id is
/// either gone from the DB (delete succeeded -> nothing left to hide) or still
/// present (delete failed or was superseded -> the row must reappear instead
/// of vanishing forever). Any still-queued deletes keep their own follow-up
/// refresh, so clearing the set here is safe.
fn reconcile_pending(pending: &mut HashSet<i64>, epoch: &mut u64, snapshot_epoch: u64) {
    if *epoch != snapshot_epoch {
        *epoch = snapshot_epoch;
        pending.clear();
    }
}

fn visible_facts<'a>(facts: &'a [MemoryFact], pending: &HashSet<i64>) -> Vec<&'a MemoryFact> {
    facts.iter().filter(|f| !pending.contains(&f.id)).collect()
}

fn visible_notes<'a>(notes: &'a [NoteInfo], pending: &HashSet<i64>) -> Vec<&'a NoteInfo> {
    notes.iter().filter(|n| !pending.contains(&n.id)).collect()
}

pub fn show(ui: &mut Ui, ctx: &Ctx, state: &mut MemoryUi) {
    let theme = ctx.theme;
    let snap = ctx.snap;
    let facts: &[MemoryFact] = &snap.facts;
    let notes: &[NoteInfo] = &snap.notes;

    reconcile_pending(
        &mut state.pending_facts,
        &mut state.facts_epoch,
        snap.facts_epoch,
    );
    reconcile_pending(
        &mut state.pending_notes,
        &mut state.notes_epoch,
        snap.notes_epoch,
    );
    let visible_facts = visible_facts(facts, &state.pending_facts);
    let visible_notes = visible_notes(notes, &state.pending_notes);

    widgets::page_header(
        ui,
        theme,
        ctx.t("tab_memory"),
        ctx.t("tab_memory_sub"),
        |ui| {
            let fact_word = if visible_facts.len() == 1 {
                ctx.t("memory_facts_one")
            } else {
                ctx.t("memory_facts_count")
            };
            widgets::pill(
                ui,
                &format!("{} {fact_word}", visible_facts.len()),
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
                            widgets::pill(
                                ui,
                                &format!("{}", visible_facts.len()),
                                theme.muted,
                                theme.card,
                            );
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
                        if visible_facts.is_empty() {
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
                            for fact in &visible_facts {
                                if let Some(id) = fact_row(ui, ctx, fact) {
                                    state.pending_facts.insert(id);
                                    ui.ctx().request_repaint();
                                    let _ = ctx.tx.send(BackendMsg::DeleteFact(id));
                                }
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
                            widgets::pill(
                                ui,
                                &format!("{}", visible_notes.len()),
                                theme.muted,
                                theme.card,
                            );
                        });
                        ui.add_space(6.0);
                        if visible_notes.is_empty() {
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
                            for note in &visible_notes {
                                if let Some(id) = note_row(ui, ctx, note) {
                                    state.pending_notes.insert(id);
                                    ui.ctx().request_repaint();
                                    let _ = ctx.tx.send(BackendMsg::DeleteNote(id));
                                }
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

fn fact_row(ui: &mut Ui, ctx: &Ctx, fact: &MemoryFact) -> Option<i64> {
    let theme = ctx.theme;
    let mut clicked_id: Option<i64> = None;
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
                        clicked_id = Some(fact.id);
                    }
                });
            });
        });
    clicked_id
}

fn note_row(ui: &mut Ui, ctx: &Ctx, note: &NoteInfo) -> Option<i64> {
    let theme = ctx.theme;
    let mut clicked_id: Option<i64> = None;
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
                        clicked_id = Some(note.id);
                    }
                });
            });
        });
    clicked_id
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(id: i64) -> MemoryFact {
        MemoryFact {
            id,
            content: format!("fact {id}"),
            created_at: String::new(),
        }
    }

    fn note(id: i64) -> NoteInfo {
        NoteInfo {
            id,
            title: format!("note {id}"),
            body: String::new(),
            created_at: String::new(),
        }
    }

    #[test]
    fn pending_fact_is_hidden_immediately_then_pruned_when_snapshot_catches_up() {
        let mut pending: HashSet<i64> = HashSet::new();
        let mut epoch = 0u64;
        pending.insert(1);
        let facts = vec![fact(1), fact(2)];
        // The click frame hides the row at once, even before the backend runs.
        assert_eq!(
            visible_facts(&facts, &pending)
                .iter()
                .map(|f| f.id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        // Snapshot still at old epoch: keep the row hidden.
        reconcile_pending(&mut pending, &mut epoch, 0);
        assert!(pending.contains(&1));
        // Backend refresh: fact #1 is gone -> pending clears, list stays clean.
        let after = vec![fact(2)];
        reconcile_pending(&mut pending, &mut epoch, 1);
        assert!(pending.is_empty());
        assert_eq!(visible_facts(&after, &pending).len(), 1);
    }

    #[test]
    fn failed_fact_delete_restores_row_when_epoch_changes() {
        let mut pending: HashSet<i64> = HashSet::new();
        let mut epoch = 0u64;
        pending.insert(7);
        let facts = vec![fact(7), fact(8)];
        // Delete failed: backend bumps the epoch but the row is still in DB.
        reconcile_pending(&mut pending, &mut epoch, 1);
        assert!(
            pending.is_empty(),
            "failed delete must not hide the row forever"
        );
        assert_eq!(visible_facts(&facts, &pending).len(), 2);
    }

    #[test]
    fn pending_note_hides_immediately_and_reconciles() {
        let mut pending: HashSet<i64> = HashSet::new();
        let mut epoch = 0u64;
        pending.insert(3);
        let notes = vec![note(3), note(4)];
        assert_eq!(
            visible_notes(&notes, &pending)
                .iter()
                .map(|n| n.id)
                .collect::<Vec<_>>(),
            vec![4]
        );
        reconcile_pending(&mut pending, &mut epoch, 1);
        assert!(pending.is_empty());
        assert_eq!(visible_notes(&notes, &pending).len(), 2);
    }
}
