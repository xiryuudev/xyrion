//! Foreground overlays: the confirm-approval modal and toast notifications.

use std::time::Instant;

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Label, Layout, Margin, RichText, Stroke,
    TextWrapMode, Ui, Vec2,
};

use crate::i18n::t;
use crate::state::{with_shared, Toast};

use super::{theme, widgets, Ctx};

#[derive(Default)]
pub struct OverlayUi {
    /// Id of the confirm request we already saw; used to ignore the Enter key
    /// that may still be "pressed" on the frame the modal first appears.
    pub last_confirm_id: Option<u64>,
}

/// Show the approval modal when `shared.confirm` is set. Returns `true` when
/// the state was resolved this frame.
pub fn confirm_modal(egui_ctx: &egui::Context, c: &Ctx, overlay: &mut OverlayUi) -> bool {
    let Some(req) = c.snap.confirm.clone() else {
        overlay.last_confirm_id = None;
        return false;
    };
    let theme = c.theme;
    let lang = c.lang;

    let first_frame = overlay.last_confirm_id != Some(req.id);
    if first_frame {
        overlay.last_confirm_id = Some(req.id);
        // Don't let keystrokes leak into a text field behind the modal.
        egui_ctx.memory_mut(|m| m.stop_text_input());
    }

    let mut action: Option<bool> = None;
    if !first_frame {
        let no_focus = egui_ctx.memory(|m| m.focused().is_none());
        if no_focus {
            let (enter, esc) = egui_ctx.input(|i| {
                (
                    i.key_pressed(egui::Key::Enter),
                    i.key_pressed(egui::Key::Escape),
                )
            });
            if enter {
                action = Some(true);
            } else if esc {
                action = Some(false);
            }
        }
    }

    let max_w = (egui_ctx.content_rect().width() - 44.0).clamp(280.0, 640.0);
    egui::Modal::new(egui::Id::unique("xyrion_confirm_modal"))
        .backdrop_color(Color32::from_rgba_unmultiplied(2, 6, 12, 200))
        .frame(
            Frame::new()
                .fill(theme.panel)
                .stroke(Stroke::new(1.0, theme::mix(theme.warn, theme.border, 0.45)))
                .corner_radius(CornerRadius::same(16))
                .inner_margin(Margin::symmetric(18, 16)),
        )
        .show(egui_ctx, |ui| {
            ui.set_width(max_w);

            // Header: pulsing amber ring + title + category badge.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(34.0), egui::Sense::hover());
                let ctr = rect.center();
                let pulse = 0.55 + 0.45 * ((c.time * 4.0).sin() * 0.5 + 0.5);
                let p = ui.painter();
                p.circle_filled(
                    ctr,
                    17.0,
                    theme::with_alpha(theme.warn, 0.10 + 0.10 * pulse),
                );
                p.circle_stroke(
                    ctr,
                    15.0,
                    Stroke::new(1.6, theme::with_alpha(theme.warn, 0.55 + 0.35 * pulse)),
                );
                // "!" mark.
                p.text(
                    ctr,
                    egui::Align2::CENTER_CENTER,
                    "!",
                    egui::FontId::new(17.0, egui::FontFamily::Proportional),
                    theme::lighten(theme.warn, 0.25),
                );
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.add(
                        Label::new(
                            RichText::new(t(lang, "confirm_title"))
                                .size(18.0)
                                .strong()
                                .color(theme.text),
                        )
                        .selectable(false),
                    );
                    ui.add(
                        Label::new(
                            RichText::new(t(lang, "confirm_subtitle"))
                                .size(11.5)
                                .color(theme.muted),
                        )
                        .wrap_mode(TextWrapMode::Wrap)
                        .selectable(false),
                    );
                });
            });
            ui.add_space(10.0);

            // Request title + category.
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(7.0, 5.0);
                if !req.category.trim().is_empty() {
                    widgets::pill(
                        ui,
                        &req.category,
                        theme::lighten(theme.warn, 0.22),
                        theme::mix(theme.warn, theme.bg, 0.82),
                    );
                }
                ui.add(
                    Label::new(
                        RichText::new(if req.title.trim().is_empty() {
                            t(lang, "confirm_title")
                        } else {
                            req.title.as_str()
                        })
                        .size(14.0)
                        .strong()
                        .color(theme.text),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(true),
                );
            });
            ui.add_space(8.0);

            // Detail (monospace, scrollable).
            if !req.detail.trim().is_empty() {
                ui.add(
                    Label::new(
                        RichText::new(t(lang, "confirm_detail"))
                            .size(11.0)
                            .color(theme.muted),
                    )
                    .selectable(false),
                );
                ui.add_space(3.0);
                let detail_h = (egui_ctx.content_rect().height() * 0.34).clamp(90.0, 260.0);
                widgets::mono_block(ui, theme, &req.detail, detail_h, false, None);
                ui.add_space(8.0);
            }

            // Hints (approval is via the buttons or Enter/Esc; voice approval is
            // not supported in this build).
            ui.add(
                Label::new(
                    RichText::new(t(lang, "confirm_key_hint"))
                        .size(10.5)
                        .color(theme.faint),
                )
                .wrap_mode(TextWrapMode::Wrap)
                .selectable(false),
            );
            ui.add_space(10.0);

            // Actions.
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let approve = egui::Button::new(
                        RichText::new(t(lang, "confirm_approve"))
                            .size(13.0)
                            .strong()
                            .color(Color32::from_rgb(3, 12, 20)),
                    )
                    .fill(theme.accent)
                    .stroke(Stroke::new(1.0, theme::lighten(theme.accent, 0.25)))
                    .corner_radius(CornerRadius::same(9))
                    .min_size(Vec2::new(112.0, 36.0));
                    if ui.add(approve).clicked() {
                        action = Some(true);
                    }
                    let reject = egui::Button::new(
                        RichText::new(t(lang, "confirm_reject"))
                            .size(13.0)
                            .color(theme::lighten(theme.error, 0.15)),
                    )
                    .fill(theme::mix(theme.error, theme.bg, 0.86))
                    .stroke(Stroke::new(1.0, theme::mix(theme.error, theme.border, 0.5)))
                    .corner_radius(CornerRadius::same(9))
                    .min_size(Vec2::new(104.0, 36.0));
                    if ui.add(reject).clicked() {
                        action = Some(false);
                    }
                });
            });
        });

    if let Some(approved) = action {
        crate::state::resolve_confirm(c.shared, req.id, approved);
        overlay.last_confirm_id = None;
        return true;
    }
    false
}

/// Draw active toasts. Entries older than ~5s are skipped; the newest four are
/// shown, newest at the bottom of the stack. Compact mode anchors them near the
/// top (under the top bar) so they don't cover the control row; the dashboard
/// anchors them bottom-centre just above the composer.
pub fn toasts(egui_ctx: &egui::Context, c: &Ctx, expanded: bool) {
    let theme = c.theme;
    let now = Instant::now();
    let mut visible: Vec<&Toast> = c
        .snap
        .toasts
        .iter()
        .filter(|t| now.duration_since(t.created).as_secs_f32() < 5.0)
        .collect();
    if visible.is_empty() {
        return;
    }
    visible.sort_by_key(|t| t.id);
    let shown: Vec<&Toast> = visible.iter().rev().take(4).rev().copied().collect();

    let screen = egui_ctx.content_rect();
    let area_w = (screen.width() - 28.0).max(160.0);
    let (anchor, offset) = if expanded {
        (egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -92.0))
    } else {
        (egui::Align2::CENTER_TOP, Vec2::new(0.0, 42.0))
    };
    egui::Area::new(egui::Id::unique("xyrion_toasts"))
        .order(egui::Order::Foreground)
        .anchor(anchor, offset)
        .interactable(false)
        .default_size(Vec2::new(area_w, 0.0))
        .show(egui_ctx, |ui| {
            ui.set_width(area_w);
            ui.spacing_mut().item_spacing.y = 6.0;
            for toast in shown {
                toast_pill(ui, theme, toast, area_w);
            }
        });
    // Keep expiring toasts animating out promptly even if the app were idle.
    egui_ctx.request_repaint_after(std::time::Duration::from_millis(200));
}

/// One centred toast pill. Painted by hand so it is centred inside the full
/// area width (`Frame` widgets are not cross-axis centred by `vertical_centered`).
fn toast_pill(ui: &mut Ui, theme: &theme::Theme, toast: &Toast, area_w: f32) {
    let (fg, bg, border, dot) = if toast.error {
        (
            theme::lighten(theme.error, 0.22),
            theme::mix(theme.error, theme.bg, 0.84),
            theme::mix(theme.error, theme.border, 0.40),
            theme.error,
        )
    } else {
        (
            theme::lighten(theme.accent, 0.35),
            theme::mix(theme.accent, theme.bg, 0.86),
            theme.accent_border,
            theme.accent,
        )
    };
    let max_text_w = (area_w - 100.0).clamp(120.0, 470.0);
    let galley = ui.painter().layout(
        toast.text.clone(),
        egui::FontId::new(12.0, egui::FontFamily::Proportional),
        fg,
        max_text_w,
    );
    let text_size = galley.size();
    let pad_x = 12.0;
    let pad_y = 8.0;
    let dot_w = 9.0;
    let gap = 7.0;
    let pill_w = (text_size.x + dot_w + gap + pad_x * 2.0).min(area_w);
    let pill_h = (text_size.y + pad_y * 2.0).max(30.0);
    let (row_rect, _) = ui.allocate_exact_size(Vec2::new(area_w, pill_h), egui::Sense::hover());
    let pill = egui::Rect::from_min_size(
        egui::pos2(row_rect.center().x - pill_w * 0.5, row_rect.min.y),
        Vec2::new(pill_w, pill_h),
    );
    let p = ui.painter();
    // Soft drop shadow.
    p.rect_filled(
        pill.translate(Vec2::new(0.0, 2.0)).expand(1.5),
        CornerRadius::same(12),
        Color32::from_black_alpha(80),
    );
    p.rect(
        pill,
        CornerRadius::same(11),
        bg,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let cy = pill.center().y;
    let dc = egui::pos2(pill.min.x + pad_x + 4.5, cy);
    p.circle_filled(dc, 5.5, theme::with_alpha(dot, 0.20));
    p.circle_filled(dc, 3.0, dot);
    p.galley(
        egui::pos2(pill.min.x + pad_x + dot_w + gap, cy - text_size.y * 0.5),
        galley,
        fg,
    );
}

/// Public helper so other modules can push a toast without duplicating the
/// shared-state lock dance.
pub fn push_toast(c: &Ctx, text: impl Into<String>, error: bool) {
    let text = text.into();
    with_shared(c.shared, |s| s.toast(text, error));
}
