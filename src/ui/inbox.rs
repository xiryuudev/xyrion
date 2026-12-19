//! Inbox tab: messages delivered by scheduled jobs and the assistant —
//! reminders, proactive chat messages and unanswered `ask` questions.
//!
//! Scheduled jobs themselves (create / edit / pause / history) live in the
//! dedicated Jobs tab ([`super::jobs`]); the Inbox only lists and clears the
//! messages they delivered.

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Label, Layout, Margin, RichText, ScrollArea, Stroke,
    TextWrapMode, Ui, Vec2,
};

use crate::state::{BackendMsg, InboxItem};

use super::{theme, widgets, Ctx};

pub fn show(ui: &mut Ui, ctx: &Ctx) {
    let theme = ctx.theme;
    let snap = ctx.snap;
    let inbox: &[InboxItem] = &snap.inbox;
    let unread = inbox.iter().filter(|i| !i.read).count();

    widgets::page_header(
        ui,
        theme,
        ctx.t("tab_inbox"),
        ctx.t("tab_inbox_sub"),
        |ui| {
            if unread > 0 {
                widgets::pill(
                    ui,
                    &format!("{} {}", unread, ctx.t("inbox_unread")),
                    Color32::from_rgb(3, 12, 20),
                    theme.accent,
                );
                ui.add_space(4.0);
            }
            let clear =
                widgets::ghost_button(ui, theme, ctx.t("inbox_clear_all"), !inbox.is_empty());
            if clear.clicked() {
                let _ = ctx.tx.send(BackendMsg::ClearInbox);
            }
        },
    );
    ui.add_space(8.0);

    let scroll_h = (ui.available_height() - 2.0).max(80.0);
    ScrollArea::vertical()
        .id_salt("inbox_scroll")
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());

            if inbox.is_empty() {
                Frame::new()
                    .fill(theme.card)
                    .stroke(Stroke::new(1.0, theme.border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(16, 18))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::splat(46.0), egui::Sense::hover());
                            let c = rect.center();
                            let p = ui.painter();
                            p.circle_filled(c, 21.0, theme::with_alpha(theme.accent, 0.07));
                            p.circle_stroke(
                                c,
                                21.0,
                                Stroke::new(1.2, theme::with_alpha(theme.accent, 0.35)),
                            );
                            // Simple envelope mark.
                            let env = egui::Rect::from_center_size(c, Vec2::new(18.0, 12.0));
                            p.rect_stroke(
                                env,
                                CornerRadius::same(2),
                                Stroke::new(1.2, theme.accent_bright),
                                egui::StrokeKind::Inside,
                            );
                            p.add(egui::Shape::line(
                                vec![
                                    egui::pos2(env.min.x + 1.0, env.min.y + 2.0),
                                    egui::pos2(c.x, c.y + 2.0),
                                    egui::pos2(env.max.x - 1.0, env.min.y + 2.0),
                                ],
                                Stroke::new(1.2, theme.accent_bright),
                            ));
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(ctx.t("inbox_empty_title"))
                                    .size(15.0)
                                    .strong()
                                    .color(theme.text),
                            );
                            ui.add_space(4.0);
                            ui.add(
                                Label::new(
                                    RichText::new(ctx.t("inbox_empty_body"))
                                        .size(12.0)
                                        .color(theme.muted),
                                )
                                .wrap_mode(TextWrapMode::Wrap),
                            );
                            ui.add_space(2.0);
                            ui.add(
                                Label::new(
                                    RichText::new(ctx.t("inbox_empty_jobs_hint"))
                                        .size(10.5)
                                        .color(theme.faint),
                                )
                                .wrap_mode(TextWrapMode::Wrap),
                            );
                        });
                    });
            } else {
                for item in inbox.iter().rev() {
                    inbox_card(ui, ctx, item);
                    ui.add_space(7.0);
                }
            }
            ui.add_space(8.0);
        });
}

fn inbox_card(ui: &mut Ui, ctx: &Ctx, item: &InboxItem) {
    let theme = ctx.theme;
    let unread = !item.read;
    let fill = if unread {
        theme::mix(theme.accent, theme.card, 0.90)
    } else {
        theme.card
    };
    let border = if unread {
        theme::mix(theme.accent, theme.border, 0.68)
    } else {
        theme.border
    };
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(11))
        .inner_margin(Margin::symmetric(13, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                // Reserve the "Mark as read" button's width so a long title +
                // timestamp never runs underneath it on narrow windows.
                let reserve = if unread { 112.0 } else { 0.0 };
                ui.vertical(|ui| {
                    ui.set_max_width((ui.available_width() - reserve).max(140.0));
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                        if unread {
                            widgets::pill(
                                ui,
                                ctx.t("inbox_unread"),
                                Color32::from_rgb(3, 12, 20),
                                theme.accent,
                            );
                        } else {
                            widgets::pill(ui, ctx.t("inbox_read"), theme.faint, theme.card_hi);
                        }
                        ui.add(
                            Label::new(
                                RichText::new(if item.title.trim().is_empty() {
                                    "—"
                                } else {
                                    item.title.as_str()
                                })
                                .size(13.5)
                                .strong()
                                .color(theme.text),
                            )
                            .wrap_mode(TextWrapMode::Wrap)
                            .selectable(true),
                        );
                        ui.add(
                            Label::new(
                                RichText::new(widgets::shorten_middle(&item.created_at, 24))
                                    .size(10.0)
                                    .monospace()
                                    .color(theme.faint),
                            )
                            .selectable(false),
                        );
                    });
                    if !item.body.trim().is_empty() {
                        ui.add(
                            Label::new(RichText::new(&item.body).size(12.5).color(if unread {
                                theme.text
                            } else {
                                theme.muted
                            }))
                            .wrap_mode(TextWrapMode::Wrap)
                            .selectable(true),
                        );
                    }
                });
                if unread {
                    ui.with_layout(Layout::right_to_left(Align::TOP), |ui| {
                        let b = widgets::accent_button(ui, theme, ctx.t("inbox_mark_read"), true);
                        if b.clicked() {
                            let _ = ctx.tx.send(BackendMsg::MarkInboxRead(item.id));
                        }
                    });
                }
            });
            // Unread accent bar spanning the card content.
            if unread {
                let content = ui.min_rect();
                let bar = egui::Rect::from_min_size(
                    egui::pos2(content.min.x - 10.0, content.min.y + 2.0),
                    egui::vec2(2.5, (content.height() - 4.0).max(8.0)),
                );
                ui.painter()
                    .rect_filled(bar, CornerRadius::same(2), theme.accent);
            }
        });
}
