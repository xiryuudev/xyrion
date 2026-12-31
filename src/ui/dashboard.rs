//! Dashboard sidebar (v0.18): brand + small orb, new-chat button, main nav,
//! session history (search + recent list), and bottom controls.

use eframe::egui::{
    self, Align, Button, CornerRadius, Frame, Label, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, Ui, Vec2,
};

use crate::i18n::t;
use crate::state::BackendMsg;

use super::chat::ChatUi;
use super::sessions::SessionsUi;
use super::{orb, theme, widgets, Ctx, Tab};

pub fn tabs() -> [(Tab, &'static str); 10] {
    [
        (Tab::Chat, "tab_chat"),
        (Tab::Sessions, "tab_sessions"),
        (Tab::Activity, "tab_activity"),
        (Tab::Skills, "tab_skills"),
        (Tab::Diff, "tab_diff"),
        (Tab::Memory, "tab_memory"),
        (Tab::Inbox, "tab_inbox"),
        (Tab::Jobs, "tab_jobs"),
        (Tab::Settings, "tab_settings"),
        (Tab::Kamus, "tab_kamus"),
    ]
}

fn tab_glyph(tab: Tab) -> &'static str {
    match tab {
        Tab::Chat => "◈",
        Tab::Sessions => "☰",
        Tab::Activity => "◷",
        Tab::Skills => "✦",
        Tab::Diff => "±",
        Tab::Memory => "◆",
        Tab::Inbox => "✉",
        Tab::Jobs => "◔",
        Tab::Settings => "⚙",
        Tab::Kamus => "▤",
    }
}

fn tr<'a>(ctx: &Ctx, id: &'a str, en: &'a str) -> &'a str {
    if ctx.lang == crate::i18n::Lang::Id {
        id
    } else {
        en
    }
}

/// Modern sidebar nav row: rounded pill, glyph icon, optional count badge.
fn nav_item(
    ui: &mut Ui,
    theme: &theme::Theme,
    glyph: &str,
    label: &str,
    badge: Option<String>,
    active: bool,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 38.0), egui::Sense::click());
    let hovered = resp.hovered();
    let p = ui.painter();
    let fill = if active {
        theme.accent_soft
    } else if hovered {
        theme.card
    } else {
        egui::Color32::TRANSPARENT
    };
    p.rect_filled(rect, CornerRadius::same(11), fill);
    if active {
        p.rect_stroke(
            rect,
            CornerRadius::same(11),
            Stroke::new(1.0, theme.accent_border),
            egui::StrokeKind::Inside,
        );
    }
    let fg = if active {
        theme.accent_bright
    } else if hovered {
        theme.text
    } else {
        theme.muted
    };
    let cy = rect.center().y;
    p.text(
        egui::pos2(rect.min.x + 18.0, cy),
        egui::Align2::CENTER_CENTER,
        glyph,
        egui::FontId::proportional(14.0),
        fg,
    );
    p.text(
        egui::pos2(rect.min.x + 36.0, cy),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.5),
        fg,
    );
    if let Some(badge) = badge {
        let w = 22.0;
        let brect = egui::Rect::from_min_size(
            egui::pos2(rect.max.x - w - 10.0, cy - 9.5),
            Vec2::new(w, 19.0),
        );
        p.rect_filled(brect, CornerRadius::same(9), theme.accent);
        p.text(
            brect.center(),
            egui::Align2::CENTER_CENTER,
            badge,
            egui::FontId::proportional(10.5),
            theme.bg,
        );
    }
    resp
}

fn section_label(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.add_space(4.0);
    ui.add(
        Label::new(
            RichText::new(text.to_ascii_uppercase())
                .size(10.0)
                .strong()
                .color(theme.faint)
                .extra_letter_spacing(1.5),
        )
        .selectable(false),
    );
    ui.add_space(2.0);
}

pub fn sidebar(
    ui: &mut Ui,
    ctx: &Ctx,
    tab: &mut Tab,
    chat: &mut ChatUi,
    sessions: &mut SessionsUi,
) {
    let theme = ctx.theme;
    let lang = ctx.lang;
    let snap = ctx.snap;
    let w = ui.available_width();

    // ── Brand + small orb ────────────────────────────────────────────────
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let (area, _) = ui.allocate_exact_size(Vec2::splat(44.0), egui::Sense::hover());
        let orb_rect = egui::Rect::from_center_size(area.center(), Vec2::splat(42.0));
        orb::paint(ui, orb_rect, ctx.orb, ctx.orb_frame, theme);
        ui.vertical(|ui| {
            ui.add_space(6.0);
            ui.add(
                Label::new(
                    RichText::new("XYRION")
                        .size(17.0)
                        .strong()
                        .color(theme.text)
                        .extra_letter_spacing(3.2),
                )
                .selectable(false),
            );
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
            ui.add(
                Label::new(
                    RichText::new(widgets::shorten_middle(&subtitle, 28))
                        .size(10.5)
                        .color(theme.muted),
                )
                .truncate()
                .selectable(false),
            );
        });
    });
    ui.add_space(10.0);

    // State chip.
    let state = snap.state;
    let sc = theme.state_color(state);
    let state_text = t(lang, super::state_key(state));
    Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                widgets::dot(ui, sc, 9.0);
                ui.add(
                    Label::new(
                        RichText::new(state_text)
                            .size(10.5)
                            .strong()
                            .color(sc)
                            .extra_letter_spacing(0.8),
                    )
                    .selectable(false),
                );
            });
        });
    ui.add_space(10.0);

    // ── New chat ─────────────────────────────────────────────────────────
    let new_chat = Button::new(
        RichText::new(format!("+ {}", t(lang, "btn_new_chat")))
            .size(13.0)
            .strong()
            .color(theme.accent_bright),
    )
    .fill(theme.accent_soft)
    .stroke(Stroke::new(1.0, theme.accent_border))
    .corner_radius(CornerRadius::same(12))
    .min_size(Vec2::new(w, 38.0));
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
    ui.add_space(10.0);

    // ── Navigation (fixed) + history (flexible scroll) ───────────────────
    let unread = snap.inbox.iter().filter(|i| !i.read).count();
    let active_jobs = snap.jobs.iter().filter(|j| j.enabled).count();
    let bottom_reserved = if active_jobs > 0 { 96.0 } else { 72.0 };

    section_label(ui, theme, tr(ctx, "Menu", "Menu"));
    ui.spacing_mut().item_spacing.y = 3.0;
    for (tab_id, key) in tabs() {
        let badge = match tab_id {
            Tab::Inbox if unread > 0 => Some(unread.min(99).to_string()),
            Tab::Jobs if active_jobs > 0 => Some(active_jobs.min(99).to_string()),
            _ => None,
        };
        let active = *tab == tab_id;
        let resp = nav_item(ui, theme, tab_glyph(tab_id), t(lang, key), badge, active);
        if resp.clicked() {
            *tab = tab_id;
            ui.ctx().request_repaint();
        }
    }
    ui.spacing_mut().item_spacing.y = 6.0;

    ui.add_space(8.0);
    section_label(ui, theme, tr(ctx, "Riwayat", "History"));

    // Search box (title + content search executed by the worker).
    sessions.sync_query(ctx);
    Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(9, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(RichText::new("⌕").size(12.0).color(theme.muted));
                let edit = TextEdit::singleline(&mut sessions.query)
                    .hint_text(tr(ctx, "Cari sesi…", "Search sessions…"))
                    .frame(egui::Frame::NONE)
                    .desired_width(f32::INFINITY)
                    .text_color(theme.text)
                    .font(egui::FontId::proportional(12.5));
                if ui.add(edit).changed() {
                    sessions.apply_query(ctx);
                }
            });
        });
    ui.add_space(4.0);

    let recent: Vec<&crate::db::SessionSummary> = snap.sessions.iter().take(7).collect();
    // The history list scrolls in whatever vertical space is left above the
    // footer (and the "All sessions" button), so nav + footer never clip.
    let list_h = (ui.available_height() - bottom_reserved - 36.0).max(48.0);
    ScrollArea::vertical()
        .id_salt("xyrion_sidebar_history")
        .max_height(list_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            if recent.is_empty() {
                ui.add(
                    Label::new(
                        RichText::new(if sessions.query.trim().is_empty() {
                            tr(ctx, "Belum ada sesi lama", "No earlier sessions yet")
                        } else {
                            tr(ctx, "Tidak ada yang cocok", "Nothing matches")
                        })
                        .size(11.5)
                        .color(theme.faint),
                    )
                    .selectable(false),
                );
                ui.add_space(4.0);
            } else {
                ui.spacing_mut().item_spacing.y = 2.0;
                for s in recent {
                    let active = snap.active_session == s.id;
                    let viewing = snap.viewing_session.as_deref() == Some(s.id.as_str());
                    let (rect, resp) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), 32.0),
                        egui::Sense::click(),
                    );
                    let p = ui.painter();
                    let hovered = resp.hovered();
                    if viewing || active {
                        p.rect_filled(rect, CornerRadius::same(9), theme.accent_soft);
                    } else if hovered {
                        p.rect_filled(rect, CornerRadius::same(9), theme.card);
                    }
                    let fg = if viewing || active {
                        theme.accent_bright
                    } else if hovered {
                        theme.text
                    } else {
                        theme.muted
                    };
                    let label = if s.title.trim().is_empty() {
                        tr(ctx, "(tanpa judul)", "(untitled)")
                    } else {
                        s.title.as_str()
                    };
                    p.text(
                        egui::pos2(rect.min.x + 12.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        widgets::shorten_middle(label, 24),
                        egui::FontId::proportional(12.5),
                        fg,
                    );
                    if s.pinned {
                        p.text(
                            egui::pos2(rect.max.x - 12.0, rect.center().y),
                            egui::Align2::RIGHT_CENTER,
                            "★",
                            egui::FontId::proportional(11.0),
                            theme.accent,
                        );
                    }
                    if resp.clicked() {
                        let _ = ctx.tx.send(BackendMsg::OpenSession(s.id.clone()));
                        *tab = Tab::Chat;
                        ui.ctx().request_repaint();
                    }
                }
            }
        });
    ui.add_space(4.0);
    let see_all = Button::new(
        RichText::new(format!("{} →", tr(ctx, "Semua sesi", "All sessions")))
            .size(11.5)
            .color(theme.accent_bright),
    )
    .fill(egui::Color32::TRANSPARENT)
    .stroke(Stroke::new(1.0, theme::with_alpha(theme.accent, 0.28)))
    .corner_radius(CornerRadius::same(9))
    .min_size(Vec2::new(ui.available_width(), 28.0));
    if ui.add(see_all).clicked() {
        *tab = Tab::Sessions;
        ui.ctx().request_repaint();
    }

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
        if active_jobs > 0 {
            ui.add_space(4.0);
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
        }
        ui.add_space(4.0);
        // Profile / model quick chip → Settings.
        let profile = snap.config.active_profile().ok();
        let model_label = profile
            .map(|p| format!("{} · {}", p.name, widgets::shorten_middle(&p.model, 18)))
            .unwrap_or_else(|| t(lang, "no_profile").to_string());
        let chip = Button::new(
            RichText::new(format!("◈ {model_label}"))
                .size(11.0)
                .color(theme.muted),
        )
        .fill(theme.card)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(9))
        .min_size(Vec2::new(ui.available_width(), 30.0));
        if ui
            .add(chip)
            .on_hover_text(tr(
                ctx,
                "Buka pengaturan AI / model",
                "Open AI / model settings",
            ))
            .clicked()
        {
            *tab = Tab::Settings;
            ui.ctx().request_repaint();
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
    let text = t(lang, widgets::hint_key(state)).to_string();
    ui.add(
        Label::new(
            RichText::new(format!("· {text}"))
                .size(11.0)
                .color(theme.muted),
        )
        .truncate()
        .selectable(false),
    );
}
