//! Dashboard sidebar: small orb, brand, profile/model subtitle, "New chat" and
//! the tab navigation, plus the collar controls at the bottom.

use eframe::egui::{
    self, Align, Button, Color32, CornerRadius, Label, Layout, RichText, Stroke, Ui, Vec2,
};

use crate::i18n::t;
use crate::state::BackendMsg;

use super::chat::ChatUi;
use super::{orb, widgets, Ctx, Tab};

pub fn tabs() -> [(Tab, &'static str); 8] {
    [
        (Tab::Chat, "tab_chat"),
        (Tab::Activity, "tab_activity"),
        (Tab::Skills, "tab_skills"),
        (Tab::Diff, "tab_diff"),
        (Tab::Memory, "tab_memory"),
        (Tab::Inbox, "tab_inbox"),
        (Tab::Jobs, "tab_jobs"),
        (Tab::Settings, "tab_settings"),
    ]
}

pub fn sidebar(ui: &mut Ui, ctx: &Ctx, tab: &mut Tab, expanded: &mut bool, chat: &mut ChatUi) {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let snap = ctx.snap;
    let w = ui.available_width();

    // ── Small orb ────────────────────────────────────────────────────────
    let side = 170.0_f32.min(w);
    let (area, _) = ui.allocate_exact_size(Vec2::new(w, side + 2.0), egui::Sense::hover());
    let orb_rect = egui::Rect::from_center_size(area.center(), Vec2::splat(side));
    orb::paint(ui, orb_rect, ctx.orb, ctx.orb_frame, theme);
    ui.add_space(2.0);

    // ── Brand ────────────────────────────────────────────────────────────
    ui.vertical_centered(|ui| {
        ui.add(
            Label::new(
                RichText::new("XYRION")
                    .size(21.0)
                    .strong()
                    .color(theme.text)
                    .extra_letter_spacing(4.5),
            )
            .selectable(false),
        );
    });
    ui.add_space(1.0);

    let profile = snap.config.active_profile().ok();
    let subtitle = match profile {
        Some(p) => {
            let model = p.model.trim();
            if model.is_empty() {
                p.name.clone()
            } else {
                format!("{} · {}", p.name, model)
            }
        }
        None => t(lang, "no_profile").to_string(),
    };
    ui.vertical_centered(|ui| {
        ui.add(
            Label::new(
                RichText::new(widgets::shorten_middle(&subtitle, 32))
                    .size(10.5)
                    .color(theme.muted),
            )
            .truncate()
            .selectable(false),
        );
    });
    ui.add_space(5.0);

    // State chip, centered (ui.horizontal spans full width, so pad it).
    let state = snap.state;
    let sc = theme.state_color(state);
    let state_text = t(lang, super::state_key(state));
    let text_w = ui
        .painter()
        .layout_no_wrap(
            state_text.to_string(),
            egui::FontId::new(10.0, egui::FontFamily::Proportional),
            sc,
        )
        .size()
        .x
        + state_text.chars().count() as f32;
    let content_w = 9.0 + 5.0 + text_w;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.add_space(((w - content_w) * 0.5).max(0.0));
        widgets::dot(ui, sc, 9.0);
        ui.add(
            Label::new(
                RichText::new(state_text)
                    .size(10.0)
                    .strong()
                    .color(sc)
                    .extra_letter_spacing(1.0),
            )
            .selectable(false),
        );
    });
    ui.add_space(10.0);

    // ── New chat ─────────────────────────────────────────────────────────
    let new_chat = Button::new(
        RichText::new(format!("+ {}", t(lang, "btn_new_chat")))
            .size(12.5)
            .strong()
            .color(theme.accent_bright),
    )
    .fill(theme.accent_soft)
    .stroke(Stroke::new(1.0, theme.accent_border))
    .corner_radius(CornerRadius::same(9))
    .min_size(Vec2::new(w, 34.0));
    if ui
        .add(new_chat)
        .on_hover_text(t(lang, "btn_new_chat_tip"))
        .clicked()
    {
        chat.input.clear();
        *tab = Tab::Chat;
        ui.ctx().request_repaint();
        let _ = ctx.tx.send(BackendMsg::NewSession);
    }
    ui.add_space(9.0);

    // ── Navigation ───────────────────────────────────────────────────────
    // The list is height-limited to leave room for the bottom controls: a
    // plain bottom_up layout used to overlap/overdraw the last nav rows
    // (Settings) whenever the "jobs active" pill was present on shorter
    // windows. With a ScrollArea the nav scrolls instead of colliding, and the
    // reserved height always fits footer + Compact + (optional) jobs pill.
    let unread = snap.inbox.iter().filter(|i| !i.read).count();
    let active_jobs = snap.jobs.iter().filter(|j| j.enabled).count();
    let bottom_reserved = if active_jobs > 0 { 86.0 } else { 62.0 };
    let nav_h = (ui.available_height() - bottom_reserved).max(140.0);
    egui::ScrollArea::vertical()
        .id_salt("xyrion_sidebar_nav")
        .max_height(nav_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            for (tab_id, key) in tabs() {
                let badge = match tab_id {
                    Tab::Inbox if unread > 0 => Some(unread.min(99).to_string()),
                    Tab::Jobs if active_jobs > 0 => Some(active_jobs.min(99).to_string()),
                    _ => None,
                };
                let active = *tab == tab_id;
                let resp = widgets::nav_row(ui, theme, t(lang, key), badge, active);
                if resp.clicked() {
                    *tab = tab_id;
                    // Sidebar rows are emitted before the main content, so the
                    // rest of this frame draws the new tab while the highlight,
                    // breadcrumb and tab-specific snapshot data are still from
                    // the previous frame. Repaint once with the new tab.
                    ui.ctx().request_repaint();
                }
            }
        });
    ui.spacing_mut().item_spacing.y = 6.0;

    // ── Bottom controls ──────────────────────────────────────────────────
    ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
        ui.add_space(2.0);
        ui.add(
            Label::new(
                RichText::new(t(lang, "footer_made_for"))
                    .size(9.5)
                    .color(theme.faint)
                    .extra_letter_spacing(0.4),
            )
            .selectable(false),
        );
        ui.add_space(4.0);
        let bw = ui.available_width();
        let collapse = Button::new(
            RichText::new(format!("‹ {}", t(lang, "collapse")))
                .size(12.0)
                .color(theme.text),
        )
        .fill(theme.card_hi)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(9))
        .min_size(Vec2::new(bw, 32.0));
        if ui
            .add(collapse)
            .on_hover_text(t(lang, "btn_dashboard_tip"))
            .clicked()
        {
            super::set_expanded(ui.ctx(), expanded, false, &snap.config.ui);
        }
        ui.add_space(7.0);
        if active_jobs > 0 {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                widgets::dot(ui, theme.warn, 9.0);
                ui.add(
                    Label::new(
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
                        .size(10.5)
                        .color(theme.warn),
                    )
                    .selectable(false),
                );
            });
            ui.add_space(2.0);
        }
    });
}

/// Live mini status strip used in the dashboard top bar.
pub fn state_strip(ui: &mut Ui, ctx: &Ctx) {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let snap = ctx.snap;
    let state = snap.state;
    let col = theme.state_color(state);
    ui.spacing_mut().item_spacing.x = 6.0;
    widgets::dot(ui, col, 10.0);
    ui.add(
        Label::new(
            RichText::new(t(lang, super::state_key(state)))
                .size(10.5)
                .strong()
                .color(col)
                .extra_letter_spacing(1.0),
        )
        .selectable(false),
    );
    // Backend status strings are internal/Indonesian; the UI shows its own
    // localized per-state hint (full backend status stays in Activity/logs).
    let text = t(lang, super::compact::hint_key(state)).to_string();
    ui.add(
        Label::new(
            RichText::new(format!("· {text}"))
                .size(11.0)
                .color(theme.muted),
        )
        .truncate()
        .selectable(false),
    );
    let _ = Color32::TRANSPARENT;
}
