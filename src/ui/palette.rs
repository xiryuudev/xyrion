//! Command palette (Ctrl+K, v0.18): search pages, actions, theme presets and
//! earlier sessions from a single keyboard-driven overlay.

use eframe::egui::{
    self, Area, Color32, CornerRadius, Frame, Key, Margin, Order, RichText, ScrollArea, Sense,
    Stroke, TextEdit, Vec2,
};

use crate::i18n::Lang;
use crate::state::BackendMsg;

use super::{theme, Ctx, Tab};

#[derive(Default)]
pub struct PaletteUi {
    pub open: bool,
    pub query: String,
    pub sel: usize,
    /// Focus the search field on the next frame (after opening).
    focus: bool,
}

impl PaletteUi {
    pub fn toggle(&mut self) {
        self.open = !self.open;
        if self.open {
            self.query.clear();
            self.sel = 0;
            self.focus = true;
        }
    }
}

fn tr<'a>(ctx: &Ctx, id: &'a str, en: &'a str) -> &'a str {
    if ctx.lang == Lang::Id {
        id
    } else {
        en
    }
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

#[derive(Clone)]
enum Action {
    Tab(Tab),
    NewChat,
    Stop,
    Export,
    Theme(&'static str),
    Session(String),
}

#[derive(Clone)]
struct Item {
    icon: &'static str,
    label: String,
    sub: String,
    action: Action,
}

fn build_items(c: &Ctx) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    let tabs = [
        (Tab::Chat, tr(c, "Obrolan", "Chat")),
        (Tab::Sessions, tr(c, "Sesi", "Sessions")),
        (Tab::Activity, tr(c, "Aktivitas", "Activity")),
        (Tab::Skills, tr(c, "Skill", "Skills")),
        (Tab::Diff, tr(c, "Diff", "Diff")),
        (Tab::Memory, tr(c, "Memori", "Memory")),
        (Tab::Inbox, tr(c, "Inbox", "Inbox")),
        (Tab::Jobs, tr(c, "Terjadwal", "Jobs")),
        (Tab::Settings, tr(c, "Pengaturan", "Settings")),
        (Tab::Kamus, tr(c, "Kamus", "Dictionary")),
    ];
    for (t, label) in tabs {
        items.push(Item {
            icon: tab_glyph(t),
            label: label.to_string(),
            sub: tr(c, "Halaman", "Page").to_string(),
            action: Action::Tab(t),
        });
    }
    items.push(Item {
        icon: "+",
        label: tr(c, "Chat baru", "New chat").to_string(),
        sub: tr(c, "Mulai percakapan baru", "Start a fresh conversation").to_string(),
        action: Action::NewChat,
    });
    items.push(Item {
        icon: "■",
        label: tr(c, "Stop / Batalkan", "Stop / Cancel").to_string(),
        sub: tr(
            c,
            "Hentikan ucapan atau giliran aktif",
            "Stop speech or the active turn",
        )
        .to_string(),
        action: Action::Stop,
    });
    items.push(Item {
        icon: "⇩",
        label: tr(
            c,
            "Export sesi ini ke Markdown",
            "Export this session to Markdown",
        )
        .to_string(),
        sub: tr(c, "Simpan .md ke Downloads", "Save .md to Downloads").to_string(),
        action: Action::Export,
    });
    for p in theme::presets() {
        items.push(Item {
            icon: "◐",
            label: format!("{}: {}", tr(c, "Tema", "Theme"), p.label),
            sub: tr(c, "Ganti preset tampilan", "Switch the visual preset").to_string(),
            action: Action::Theme(p.id),
        });
    }
    for s in c.snap.sessions.iter().take(8) {
        let title = if s.title.trim().is_empty() {
            tr(c, "(tanpa judul)", "(untitled)").to_string()
        } else {
            s.title.clone()
        };
        items.push(Item {
            icon: "☰",
            label: title,
            sub: format!(
                "{} · {} {}",
                s.last_at.get(..16).unwrap_or(&s.last_at),
                s.message_count,
                tr(c, "pesan", "messages")
            ),
            action: Action::Session(s.id.clone()),
        });
    }
    items
}

fn filter_items(items: Vec<Item>, query: &str) -> Vec<Item> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return items;
    }
    items
        .into_iter()
        .filter(|it| it.label.to_lowercase().contains(&q) || it.sub.to_lowercase().contains(&q))
        .collect()
}

fn execute(c: &Ctx, action: Action, tab: &mut Tab) {
    match action {
        Action::Tab(t) => {
            *tab = t;
        }
        Action::NewChat => {
            let _ = c.tx.send(BackendMsg::NewSession);
            *tab = Tab::Chat;
        }
        Action::Stop => {
            crate::state::with_shared(c.shared, |s| {
                s.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                s.toast(tr(c, "Dibatalkan", "Cancelled"), false);
            });
            let _ = c.tx.send(BackendMsg::Stop);
        }
        Action::Export => {
            let _ = c.tx.send(BackendMsg::ExportSession { id: None });
        }
        Action::Theme(preset) => {
            let mut cfg = {
                let s = c.shared.lock().unwrap_or_else(|p| p.into_inner());
                s.config.clone()
            };
            cfg.ui.theme_preset = preset.to_string();
            cfg.ui.accent.clear();
            match cfg.save(c.paths) {
                Ok(()) => {
                    crate::state::with_shared(c.shared, |s| s.config = cfg.clone());
                    let _ = c.tx.send(BackendMsg::SettingsChanged);
                    crate::state::with_shared(c.shared, |s| {
                        s.toast(
                            format!("{}: {}", tr(c, "Tema diganti", "Theme switched"), preset),
                            false,
                        );
                    });
                }
                Err(e) => {
                    crate::state::with_shared(c.shared, |s| {
                        s.toast(format!("Gagal menyimpan tema: {e}"), true);
                    });
                }
            }
        }
        Action::Session(id) => {
            let _ = c.tx.send(BackendMsg::OpenSession(id));
            *tab = Tab::Chat;
        }
    }
}

/// Draw the palette overlay when open (also maps Ctrl+K / Esc / arrows / Enter).
pub fn show(ctx: &egui::Context, c: &Ctx, state: &mut PaletteUi, tab: &mut Tab) {
    if !state.open {
        return;
    }
    let theme = c.theme;
    let screen = ctx.content_rect();
    let items = filter_items(build_items(c), &state.query);
    if items.is_empty() {
        state.sel = 0;
    } else if state.sel >= items.len() {
        state.sel = items.len() - 1;
    }

    // Keyboard handling (consumed so the search field does not see them).
    let (down, up, enter, esc) = ctx.input_mut(|i| {
        (
            i.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
            i.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
            i.consume_key(egui::Modifiers::NONE, Key::Enter),
            i.consume_key(egui::Modifiers::NONE, Key::Escape),
        )
    });
    if esc {
        state.open = false;
        return;
    }
    if down && !items.is_empty() {
        state.sel = (state.sel + 1) % items.len();
    }
    if up && !items.is_empty() {
        state.sel = (state.sel + items.len() - 1) % items.len();
    }
    if enter && !items.is_empty() {
        let action = match items.into_iter().nth(state.sel) {
            Some(it) => it.action,
            None => return,
        };
        state.open = false;
        execute(c, action, tab);
        return;
    }

    // Backdrop (click outside closes).
    Area::new(egui::Id::unique("xyrion_palette_backdrop"))
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(150));
            if resp.clicked() {
                state.open = false;
            }
        });

    // Panel.
    let panel_w = 640.0_f32.min(screen.width() - 64.0).max(360.0);
    let x = screen.min.x + (screen.width() - panel_w) * 0.5;
    let y = screen.min.y + 90.0;
    Area::new(egui::Id::unique("xyrion_palette_panel"))
        .order(Order::Foreground)
        .fixed_pos(egui::pos2(x, y))
        .show(ctx, |ui| {
            Frame::new()
                .fill(theme.panel)
                .stroke(Stroke::new(1.0, theme.border_hi))
                .corner_radius(CornerRadius::same(18))
                .shadow(egui::epaint::Shadow {
                    offset: [0, 16],
                    blur: 44,
                    spread: 0,
                    color: Color32::from_black_alpha(190),
                })
                .inner_margin(Margin::same(14))
                .show(ui, |ui| {
                    ui.set_width(panel_w - 28.0);

                    // Search field.
                    Frame::new()
                        .fill(theme.card)
                        .stroke(Stroke::new(1.0, theme.border))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("⌕").size(15.0).color(theme.muted));
                                let edit = TextEdit::singleline(&mut state.query)
                                    .hint_text(tr(
                                        c,
                                        "Cari halaman, aksi, sesi…",
                                        "Search pages, actions, sessions…",
                                    ))
                                    .frame(egui::Frame::NONE)
                                    .desired_width(f32::INFINITY)
                                    .text_color(theme.text)
                                    .font(egui::FontId::proportional(15.0));
                                let resp = ui.add(edit);
                                if state.focus {
                                    resp.request_focus();
                                    state.focus = false;
                                }
                                if resp.changed() {
                                    state.sel = 0;
                                }
                            });
                        });
                    ui.add_space(8.0);

                    if items.is_empty() {
                        ui.add_space(16.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new(tr(
                                    c,
                                    "Tidak ada yang cocok",
                                    "Nothing matches that search",
                                ))
                                .size(13.0)
                                .color(theme.muted),
                            );
                        });
                        ui.add_space(16.0);
                    } else {
                        ScrollArea::vertical()
                            .id_salt("xyrion_palette_list")
                            .max_height(380.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                let mut clicked: Option<usize> = None;
                                for (idx, it) in items.iter().enumerate() {
                                    let selected = idx == state.sel;
                                    let (rect, resp) = ui.allocate_exact_size(
                                        Vec2::new(ui.available_width(), 44.0),
                                        Sense::click(),
                                    );
                                    if resp.hovered() {
                                        state.sel = idx;
                                    }
                                    let p = ui.painter();
                                    let fill = if selected {
                                        theme.accent_soft
                                    } else if resp.hovered() {
                                        theme.card
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    p.rect_filled(rect, CornerRadius::same(11), fill);
                                    if selected {
                                        p.rect_stroke(
                                            rect,
                                            CornerRadius::same(11),
                                            Stroke::new(1.0, theme.accent_border),
                                            egui::StrokeKind::Inside,
                                        );
                                    }
                                    let icon_fg = if selected {
                                        theme.accent_bright
                                    } else {
                                        theme.muted
                                    };
                                    p.text(
                                        egui::pos2(rect.min.x + 20.0, rect.center().y),
                                        egui::Align2::CENTER_CENTER,
                                        it.icon,
                                        egui::FontId::proportional(15.0),
                                        icon_fg,
                                    );
                                    p.text(
                                        egui::pos2(rect.min.x + 42.0, rect.center().y - 8.0),
                                        egui::Align2::LEFT_CENTER,
                                        &it.label,
                                        egui::FontId::proportional(13.5),
                                        if selected { theme.text } else { theme.text },
                                    );
                                    p.text(
                                        egui::pos2(rect.min.x + 42.0, rect.center().y + 9.0),
                                        egui::Align2::LEFT_CENTER,
                                        &it.sub,
                                        egui::FontId::proportional(10.5),
                                        theme.muted,
                                    );
                                    if resp.clicked() {
                                        clicked = Some(idx);
                                    }
                                }
                                if let Some(idx) = clicked {
                                    if let Some(it) = items.into_iter().nth(idx) {
                                        state.open = false;
                                        execute(c, it.action, tab);
                                    }
                                }
                            });
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(tr(
                                c,
                                "↑↓ pilih · Enter buka · Esc tutup",
                                "↑↓ select · Enter open · Esc close",
                            ))
                            .size(10.5)
                            .color(theme.faint),
                        );
                    });
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, sub: &str) -> Item {
        Item {
            icon: "•",
            label: label.to_string(),
            sub: sub.to_string(),
            action: Action::Tab(Tab::Chat),
        }
    }

    #[test]
    fn filter_matches_label_and_sub_case_insensitively() {
        let items = vec![
            item("Pengaturan", "Halaman"),
            item("Tema: Neon", "Switch the visual preset"),
            item("Export sesi ini", "Simpan .md ke Downloads"),
        ];
        let out = filter_items(items.clone(), "NEON");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].label, "Tema: Neon");
        let out = filter_items(items.clone(), "downloads");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].label, "Export sesi ini");
        let out = filter_items(items.clone(), "visual preset");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].label, "Tema: Neon");
        assert_eq!(filter_items(items.clone(), "").len(), 3);
        assert_eq!(filter_items(items, "zzz").len(), 0);
    }
}
