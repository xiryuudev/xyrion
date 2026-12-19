//! Compact 420×420 (configurable) floating orb view: big orb, status line,
//! HUD accent text, Mic / Stop / Dashboard buttons and unread-inbox badge.

use std::sync::atomic::Ordering;

use eframe::egui::{
    self, Align, Color32, CornerRadius, Label, Layout, RichText, Stroke, Ui, UiBuilder, Vec2,
};

use crate::i18n::t;
use crate::state::{AssistantState, BackendMsg};

use super::{orb, theme, widgets, Ctx, Tab};

/// Default idle hint when the backend has no status string.
pub fn hint_key(state: AssistantState) -> &'static str {
    match state {
        AssistantState::Booting => "hint_booting",
        AssistantState::Idle => "hint_idle",
        AssistantState::Listening => "hint_listening",
        AssistantState::Thinking => "hint_thinking",
        AssistantState::Executing => "hint_executing",
        AssistantState::Speaking => "hint_speaking",
        AssistantState::AwaitingConfirm => "hint_awaiting",
        AssistantState::AwaitingInput => "hint_awaiting_input",
        AssistantState::Error => "hint_error",
        AssistantState::Offline => "hint_offline",
    }
}

pub fn show(ui: &mut Ui, ctx: &Ctx, expanded: &mut bool, tab: &mut Tab) {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let snap = ctx.snap;
    let state = snap.state;
    let state_col = theme.state_color(state);

    let total = ui.available_size();
    let bottom_h = 120.0_f32;
    let orb_h = (total.y - bottom_h).max(90.0);
    let (orb_area, _) = ui.allocate_exact_size(Vec2::new(total.x, orb_h), egui::Sense::hover());
    let side = (total.x.min(total.y) * 0.65)
        .min(orb_area.height())
        .clamp(90.0, 420.0);
    let orb_rect = egui::Rect::from_center_size(orb_area.center(), Vec2::splat(side));
    orb::paint(ui, orb_rect, ctx.orb, ctx.orb_frame, theme);

    // Bottom control strip (slightly inset from the window edges).
    let avail = ui.available_rect_before_wrap();
    let bottom_rect = egui::Rect::from_min_max(
        egui::pos2(avail.min.x + 20.0, avail.min.y + 1.0),
        egui::pos2(avail.max.x - 20.0, avail.max.y),
    );
    if bottom_rect.width() < 40.0 || bottom_rect.height() < 20.0 {
        return;
    }
    let mut bui = ui.new_child(
        UiBuilder::new()
            .max_rect(bottom_rect)
            .layout(Layout::top_down(Align::Center)),
    );
    bui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

    let unread = snap.inbox.iter().filter(|i| !i.read).count();
    let active_jobs = snap.jobs.iter().filter(|j| j.enabled).count();
    let mut go_inbox = false;
    let mut go_jobs = false;
    let mut go_settings = false;

    // ── Row 1: state label + unread inbox pill ──────────────────────────
    bui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        widgets::dot(ui, state_col, 10.0);
        ui.add(
            Label::new(
                RichText::new(t(lang, super::state_key(state)))
                    .size(10.5)
                    .strong()
                    .color(state_col)
                    .extra_letter_spacing(1.2),
            )
            .selectable(false),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if unread > 0 {
                let pill = egui::Button::new(
                    RichText::new(format!("{} · {}", t(lang, "tab_inbox"), unread))
                        .size(10.0)
                        .strong()
                        .color(Color32::from_rgb(3, 12, 20)),
                )
                .fill(theme.accent)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(10))
                .min_size(Vec2::new(0.0, 20.0));
                if ui
                    .add(pill)
                    .on_hover_text(t(lang, "btn_dashboard_tip"))
                    .clicked()
                {
                    go_inbox = true;
                }
            } else if active_jobs > 0 {
                let pill = egui::Button::new(
                    RichText::new(format!(
                        "{} {}",
                        active_jobs,
                        t(
                            lang,
                            if active_jobs == 1 {
                                "jobs_active_one"
                            } else {
                                "jobs_active"
                            }
                        )
                    ))
                    .size(10.0)
                    .strong()
                    .color(theme.warn),
                )
                .fill(theme::mix(theme.warn, theme.bg, 0.88))
                .stroke(Stroke::new(1.0, theme::mix(theme.warn, theme.border, 0.55)))
                .corner_radius(CornerRadius::same(10))
                .min_size(Vec2::new(0.0, 20.0));
                if ui
                    .add(pill)
                    .on_hover_text(t(lang, "jobs_open_tip"))
                    .clicked()
                {
                    go_jobs = true;
                }
            }
        });
    });

    // ── Row 2: status / hint ────────────────────────────────────────────
    // State hints are localized in the UI; the backend's internal status
    // strings stay in Activity/logs and are never shown raw here.
    let status = t(lang, hint_key(state)).to_string();
    bui.add(
        Label::new(RichText::new(status).size(12.0).color(theme.muted))
            .truncate()
            .selectable(false),
    );

    // ── Row 3: HUD accent text, or the missing-API-key hint ─────────────
    let missing_key = snap
        .config
        .active_profile()
        .map(|p| p.resolved_api_key().is_empty())
        .unwrap_or(true);
    if missing_key {
        let hint = egui::Button::new(
            RichText::new(format!("! {}", t(lang, "hint_no_key")))
                .size(10.5)
                .color(theme.warn),
        )
        .fill(theme::mix(theme.warn, theme.bg, 0.92))
        .stroke(Stroke::new(1.0, theme::mix(theme.warn, theme.border, 0.55)))
        .corner_radius(CornerRadius::same(9))
        .min_size(Vec2::new(0.0, 22.0));
        if ui_add_hover(&mut bui, hint, t(lang, "hint_no_key_click")).clicked() {
            go_settings = true;
        }
    } else {
        let preset = snap.config.ui.orb_preset.as_str();
        let preset_key = match preset {
            "reactor" => "preset_reactor_short",
            "particles" => "preset_particles_short",
            _ => "preset_plasma_short",
        };
        let model = snap
            .config
            .active_profile()
            .map(|p| p.model.trim().to_string())
            .ok()
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "xyrion".to_string());
        let hud = format!("{} // {}", t(lang, preset_key), model);
        bui.add(
            Label::new(
                RichText::new(hud.to_uppercase())
                    .size(9.5)
                    .strong()
                    .color(theme.accent_dim)
                    .extra_letter_spacing(1.4),
            )
            .truncate()
            .selectable(false),
        );
    }

    // ── Row 4: Mic / Stop / Dashboard ───────────────────────────────────
    let row_w = bui.available_width();
    bui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        // `ui.horizontal` spans the full width, so pad the button row to center it.
        let buttons_w = 98.0 + 8.0 + 82.0 + 8.0 + 104.0;
        ui.add_space(((row_w - buttons_w) * 0.5).max(0.0));

        // Mic / trigger.
        let mic = egui::Button::new(
            RichText::new(t(lang, "btn_trigger"))
                .size(12.5)
                .strong()
                .color(Color32::from_rgb(3, 12, 20)),
        )
        .fill(theme.accent)
        .stroke(Stroke::new(1.0, theme::lighten(theme.accent, 0.25)))
        .corner_radius(CornerRadius::same(9))
        .min_size(Vec2::new(98.0, 32.0));
        if ui
            .add(mic)
            .on_hover_text(t(lang, "btn_trigger_tip"))
            .clicked()
        {
            let _ = ctx.tx.send(BackendMsg::StartListening);
        }

        // Stop.
        let stop = egui::Button::new(
            RichText::new(t(lang, "btn_stop"))
                .size(12.0)
                .color(theme.text),
        )
        .fill(theme.card_hi)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(9))
        .min_size(Vec2::new(82.0, 32.0));
        if ui
            .add(stop)
            .on_hover_text(t(lang, "btn_stop_tip"))
            .clicked()
        {
            snap.cancel.store(true, Ordering::SeqCst);
            let _ = ctx.tx.send(BackendMsg::Stop);
        }

        // Dashboard.
        let dash = egui::Button::new(
            RichText::new(format!("{} ›", t(lang, "btn_dashboard")))
                .size(12.0)
                .color(theme.accent_bright),
        )
        .fill(theme.accent_soft)
        .stroke(Stroke::new(1.0, theme.accent_border))
        .corner_radius(CornerRadius::same(9))
        .min_size(Vec2::new(104.0, 32.0));
        if ui
            .add(dash)
            .on_hover_text(t(lang, "btn_dashboard_tip"))
            .clicked()
        {
            super::set_expanded(ui.ctx(), expanded, true, &snap.config.ui);
        }
    });

    if go_inbox {
        *tab = Tab::Inbox;
        super::set_expanded(ui.ctx(), expanded, true, &snap.config.ui);
        ui.ctx().request_repaint();
    }
    if go_jobs {
        *tab = Tab::Jobs;
        super::set_expanded(ui.ctx(), expanded, true, &snap.config.ui);
        ui.ctx().request_repaint();
    }
    if go_settings {
        *tab = Tab::Settings;
        super::set_expanded(ui.ctx(), expanded, true, &snap.config.ui);
        ui.ctx().request_repaint();
    }
}

/// Tiny helper so `on_hover_text` can be applied to a freshly built button.
fn ui_add_hover(ui: &mut Ui, button: egui::Button<'_>, tip: &str) -> egui::Response {
    ui.add(button)
        .on_hover_text(tip)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}
