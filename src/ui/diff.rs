//! Diff tab: unified diffs for every file the assistant touched, newest first,
//! colourised and with a one-click rollback.

use eframe::egui::text::LayoutJob;
use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Label, Layout, Margin, RichText, ScrollArea, Stroke,
    TextFormat, TextWrapMode, Ui,
};

use crate::state::{with_shared, BackendMsg, DiffEntry};

use super::{theme, widgets, Ctx};

/// Maximum number of diff lines rendered per entry; the rest is summarised.
const MAX_DIFF_LINES: usize = 800;

fn diff_job(theme: &theme::Theme, diff: &str) -> (LayoutJob, usize) {
    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    let total = diff.lines().count();
    let font = egui::FontId::new(11.5, egui::FontFamily::Monospace);
    for (i, line) in diff.lines().enumerate() {
        if i >= MAX_DIFF_LINES {
            break;
        }
        let (color, bg) = if line.starts_with("@@") {
            (theme.accent_bright, Color32::TRANSPARENT)
        } else if line.starts_with('+') {
            (
                theme::lighten(theme.success, 0.18),
                theme::with_alpha(theme.success, 0.07),
            )
        } else if line.starts_with('-') {
            (
                theme::lighten(theme.error, 0.18),
                theme::with_alpha(theme.error, 0.07),
            )
        } else {
            (Color32::from_rgb(190, 212, 230), Color32::TRANSPARENT)
        };
        job.append(
            line,
            0.0,
            TextFormat {
                font_id: font.clone(),
                color,
                background: bg,
                ..Default::default()
            },
        );
        job.append(
            "\n",
            0.0,
            TextFormat {
                font_id: font.clone(),
                color,
                background: bg,
                ..Default::default()
            },
        );
    }
    (job, total)
}

pub fn show(ui: &mut Ui, ctx: &Ctx) {
    let theme = ctx.theme;
    let diffs: &[DiffEntry] = &ctx.snap.diffs;

    let mut list: Vec<&DiffEntry> = diffs.iter().collect();
    list.sort_by_key(|d| std::cmp::Reverse(d.id));

    widgets::page_header(ui, theme, ctx.t("tab_diff"), ctx.t("tab_diff_sub"), |ui| {
        let word = if list.len() == 1 {
            ctx.t("diff_changes_one")
        } else {
            ctx.t("diff_changes")
        };
        widgets::pill(
            ui,
            &format!("{} {word}", list.len()),
            theme.muted,
            theme.card,
        );
    });
    ui.add_space(8.0);

    let scroll_h = (ui.available_height() - 2.0).max(80.0);
    ScrollArea::vertical()
        .id_salt("diff_scroll")
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if list.is_empty() {
                widgets::empty_state(
                    ui,
                    theme,
                    ctx.t("diff_empty_title"),
                    ctx.t("diff_empty_body"),
                );
                return;
            }
            for entry in list {
                diff_card(ui, ctx, entry);
                ui.add_space(10.0);
            }
        });
}

fn diff_card(ui: &mut Ui, ctx: &Ctx, entry: &DiffEntry) {
    let theme = ctx.theme;
    let rolled = entry.rolled_back;
    let border = if rolled {
        theme.border
    } else {
        theme::mix(theme.accent, theme.border, 0.62)
    };
    Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(13, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Header row: path + meta + rollback button.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                // Path + summary block.
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                        ui.add(
                            Label::new(
                                RichText::new(widgets::shorten_middle(&entry.path, 74))
                                    .size(12.5)
                                    .monospace()
                                    .color(theme.text),
                            )
                            .selectable(true),
                        );
                        if rolled {
                            widgets::pill(
                                ui,
                                ctx.t("diff_rolled_back"),
                                theme.warn,
                                theme::mix(theme.warn, theme.bg, 0.84),
                            );
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
                        ui.add(
                            Label::new(
                                RichText::new(&entry.time)
                                    .size(10.5)
                                    .monospace()
                                    .color(theme.faint),
                            )
                            .selectable(false),
                        );
                        if !entry.source.trim().is_empty() {
                            widgets::pill(
                                ui,
                                &entry.source,
                                theme.accent_bright,
                                theme::mix(theme.accent, theme.bg, 0.86),
                            );
                        }
                        if !entry.before_exists {
                            widgets::pill(
                                ui,
                                ctx.t("diff_original"),
                                theme.success,
                                theme::mix(theme.success, theme.bg, 0.86),
                            );
                        }
                        if !entry.summary.trim().is_empty() {
                            ui.add(
                                Label::new(
                                    RichText::new(&entry.summary).size(11.5).color(theme.muted),
                                )
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(true),
                            );
                        }
                    });
                });
                ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                    let rollback = if rolled {
                        widgets::ghost_button(ui, theme, ctx.t("diff_rollback"), false)
                    } else {
                        let b = widgets::ghost_button(ui, theme, ctx.t("diff_rollback"), true);
                        if b.clicked() {
                            let id = entry.id;
                            let _ = ctx.tx.send(BackendMsg::RollbackDiff(id));
                            with_shared(ctx.shared, |s| {
                                s.toast(crate::i18n::t(ctx.lang, "toast_rollback_sent"), false);
                            });
                        }
                        b
                    };
                    if rolled {
                        rollback.on_hover_text(ctx.t("diff_rolled_back"));
                    } else {
                        rollback.on_hover_text(ctx.t("diff_rollback_tip"));
                    }
                });
            });

            ui.add_space(6.0);

            // Coloured unified diff.
            if entry.diff.trim().is_empty() {
                ui.label(
                    RichText::new(ctx.t("diff_no_code"))
                        .size(11.5)
                        .italics()
                        .color(theme.faint),
                );
            } else {
                let (job, total) = diff_job(theme, &entry.diff);
                Frame::new()
                    .fill(theme.bg)
                    .stroke(Stroke::new(1.0, theme.border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ScrollArea::both()
                            .id_salt(("diff_body", entry.id))
                            .max_height(330.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.add(
                                    Label::new(job)
                                        .selectable(true)
                                        .wrap_mode(TextWrapMode::Extend),
                                );
                                if total > MAX_DIFF_LINES {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new(format!(
                                            "… {} {}",
                                            total - MAX_DIFF_LINES,
                                            if ctx.lang.code() == "id" {
                                                "baris lagi tidak ditampilkan"
                                            } else {
                                                "more lines not shown"
                                            }
                                        ))
                                        .size(10.5)
                                        .italics()
                                        .color(theme.faint),
                                    );
                                }
                            });
                    });
            }
        });
}
