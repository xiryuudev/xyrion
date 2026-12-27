//! Sessions page (v0.18): full-page browser for earlier conversations —
//! search (title + content), pin, rename, delete (with confirmation), export
//! to Markdown, open read-only for preview and continue.

use eframe::egui::{self, Align, CornerRadius, Frame, Layout, Margin, RichText, TextEdit, Ui};

use crate::i18n::Lang;
use crate::state::BackendMsg;

use super::theme;
use super::{widgets, Ctx, Tab};

#[derive(Default)]
pub struct SessionsUi {
    /// Search query bound to the search box (synced from `snap.session_query`).
    pub query: String,
    /// Last query known to be applied in the worker (to avoid loops).
    pub last_query: String,
    /// Session id awaiting delete confirmation.
    pub pending_delete: Option<String>,
    /// Inline rename draft: (session id, title draft).
    pub renaming: Option<(String, String)>,
}

impl SessionsUi {
    /// Pull an externally-changed query (e.g. worker reset) into the field.
    pub fn sync_query(&mut self, c: &Ctx) {
        if self.last_query != c.snap.session_query {
            self.last_query = c.snap.session_query.clone();
            self.query = self.last_query.clone();
        }
    }

    /// Push the local query to the worker when it changed.
    pub fn apply_query(&mut self, c: &Ctx) {
        if self.query != self.last_query {
            self.last_query = self.query.clone();
            let _ = c.tx.send(BackendMsg::SearchSessions(self.query.clone()));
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

/// Date-group label for a session's `last_at` ("YYYY-MM-DD HH:MM:SS").
fn group_of(last_at: &str, today: chrono::NaiveDate) -> u8 {
    let date = chrono::NaiveDate::parse_from_str(last_at.get(..10).unwrap_or(""), "%Y-%m-%d").ok();
    match date {
        Some(d) if d == today => 0,                             // today
        Some(d) if d == today - chrono::Duration::days(1) => 1, // yesterday
        Some(_) => 2,                                           // earlier
        None => 2,
    }
}

fn group_label(ctx: &Ctx, group: u8) -> &'static str {
    match group {
        0 => tr(ctx, "Hari ini", "Today"),
        1 => tr(ctx, "Kemarin", "Yesterday"),
        _ => tr(ctx, "Lebih lama", "Earlier"),
    }
}

/// Short `HH:MM` time (or date when not today) from `last_at`.
fn short_when(last_at: &str, today: chrono::NaiveDate) -> String {
    if last_at.len() >= 16 && group_of(last_at, today) == 0 {
        last_at.get(11..16).unwrap_or("").to_string()
    } else {
        last_at.get(..16).unwrap_or(last_at).to_string()
    }
}

fn section_label(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.add_space(4.0);
    ui.add(
        egui::Label::new(
            RichText::new(text.to_ascii_uppercase())
                .size(10.5)
                .strong()
                .color(theme.muted)
                .extra_letter_spacing(1.4),
        )
        .selectable(false),
    );
    ui.add_space(2.0);
}

pub fn show(ui: &mut Ui, c: &Ctx, state: &mut SessionsUi, tab: &mut Tab) {
    let theme = c.theme;
    let snap = c.snap;
    let sessions = &snap.sessions;
    state.sync_query(c);

    widgets::page_header(
        ui,
        theme,
        tr(c, "Sesi", "Sessions"),
        tr(
            c,
            "Jelajahi percakapan sebelumnya — buka untuk membaca, atau lanjutkan.",
            "Browse earlier conversations — open to read, or continue them.",
        ),
        |ui| {
            if widgets::ghost_button(ui, theme, tr(c, "Muat ulang", "Refresh"), true).clicked() {
                let _ = c.tx.send(BackendMsg::RefreshSessions);
            }
            ui.add_space(4.0);
            if widgets::accent_button(ui, theme, tr(c, "+ Chat baru", "+ New chat"), true).clicked()
            {
                let _ = c.tx.send(BackendMsg::NewSession);
                *tab = Tab::Chat;
            }
        },
    );
    ui.add_space(10.0);

    // ── Search bar ───────────────────────────────────────────────────────
    Frame::new()
        .fill(theme.card)
        .stroke(egui::Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("⌕").size(14.0).color(theme.muted));
                let edit = TextEdit::singleline(&mut state.query)
                    .hint_text(tr(
                        c,
                        "Cari judul atau isi pesan…",
                        "Search titles or message content…",
                    ))
                    .frame(egui::Frame::NONE)
                    .desired_width(f32::INFINITY)
                    .text_color(theme.text)
                    .font(egui::FontId::proportional(14.0));
                let resp = ui.add(edit);
                if resp.changed() {
                    state.apply_query(c);
                }
                if !state.query.is_empty()
                    && widgets::ghost_button(ui, theme, "✕", true)
                        .on_hover_text(tr(c, "Bersihkan pencarian", "Clear search"))
                        .clicked()
                {
                    state.query.clear();
                    state.apply_query(c);
                }
            });
        });
    ui.add_space(8.0);

    let total = sessions.len();
    let pinned_count = sessions.iter().filter(|s| s.pinned).count();
    ui.add(
        egui::Label::new(
            RichText::new(format!(
                "{} {} · {} {}",
                total,
                tr(c, "sesi", "sessions"),
                pinned_count,
                tr(c, "dipin", "pinned")
            ))
            .size(11.0)
            .color(theme.faint),
        )
        .selectable(false),
    );
    ui.add_space(6.0);

    if total == 0 {
        let (title, body) = if state.query.trim().is_empty() {
            (
                tr(c, "Belum ada sesi", "No sessions yet"),
                tr(
                    c,
                    "Mulai percakapan baru dari tab Chat — sesi akan muncul di sini dan bisa dibuka lagi kapan saja.",
                    "Start a conversation in the Chat tab — sessions appear here and can be reopened anytime.",
                ),
            )
        } else {
            (
                tr(c, "Tidak ada sesi yang cocok", "No matching sessions"),
                tr(
                    c,
                    "Coba kata kunci lain, atau bersihkan pencarian.",
                    "Try another keyword, or clear the search.",
                ),
            )
        };
        widgets::empty_state(ui, theme, title, body);
        return;
    }

    let today = chrono::Local::now().date_naive();
    let mut current_group: Option<u8> = None;
    let mut shown_pinned_header = false;

    egui::ScrollArea::vertical()
        .id_salt("xyrion_sessions_list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            for s in sessions {
                if s.pinned && !shown_pinned_header {
                    section_label(ui, theme, tr(c, "Dipin", "Pinned"));
                    shown_pinned_header = true;
                }
                if !s.pinned {
                    let g = group_of(&s.last_at, today);
                    if current_group != Some(g) {
                        current_group = Some(g);
                        section_label(ui, theme, group_label(c, g));
                    }
                }
                let active = snap.active_session == s.id;
                let viewing = snap.viewing_session.as_deref() == Some(s.id.as_str());
                let delete_pending = state.pending_delete.as_deref() == Some(s.id.as_str());
                let renaming = state.renaming.as_ref().is_some_and(|(id, _)| id == &s.id);

                let card_fill = if viewing || active {
                    theme::mix(theme.accent, theme.card, 0.86)
                } else {
                    theme.card
                };
                let card_border = if viewing || active {
                    theme::mix(theme.accent, theme.border, 0.45)
                } else {
                    theme.border
                };
                let resp = Frame::new()
                    .fill(card_fill)
                    .stroke(egui::Stroke::new(1.0, card_border))
                    .corner_radius(CornerRadius::same(16))
                    .inner_margin(Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            // Title + status badges.
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(if s.title.trim().is_empty() {
                                                tr(c, "(tanpa judul)", "(untitled)")
                                            } else {
                                                s.title.as_str()
                                            })
                                            .size(14.5)
                                            .strong()
                                            .color(theme.text),
                                        )
                                        .selectable(false),
                                    );
                                    if s.pinned {
                                        widgets::pill(
                                            ui,
                                            tr(c, "★ Dipin", "★ Pinned"),
                                            theme.accent_bright,
                                            theme.accent_soft,
                                        );
                                    }
                                    if active {
                                        widgets::pill(
                                            ui,
                                            tr(c, "Aktif", "Active"),
                                            theme.success,
                                            theme::with_alpha(theme.success, 0.12),
                                        );
                                    } else if viewing {
                                        widgets::pill(
                                            ui,
                                            tr(c, "Dilihat", "Viewing"),
                                            theme.accent_bright,
                                            theme.accent_soft,
                                        );
                                    }
                                });
                                let meta = format!(
                                    "{} · {} {}",
                                    short_when(&s.last_at, today),
                                    s.message_count,
                                    tr(c, "pesan", "messages")
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(meta).size(11.0).color(theme.faint),
                                    )
                                    .selectable(false),
                                );
                            });
                            // Right-aligned actions.
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if widgets::ghost_button(
                                    ui,
                                    theme,
                                    tr(c, "Hapus", "Delete"),
                                    !delete_pending,
                                )
                                .clicked()
                                {
                                    state.pending_delete = Some(s.id.clone());
                                    state.renaming = None;
                                }
                                if widgets::ghost_button(ui, theme, tr(c, "Export", "Export"), true)
                                    .clicked()
                                {
                                    let _ = c.tx.send(BackendMsg::ExportSession {
                                        id: Some(s.id.clone()),
                                    });
                                }
                                if widgets::ghost_button(
                                    ui,
                                    theme,
                                    tr(c, "Rename", "Rename"),
                                    !renaming,
                                )
                                .clicked()
                                {
                                    state.renaming = Some((s.id.clone(), s.title.clone()));
                                    state.pending_delete = None;
                                }
                                if widgets::ghost_button(
                                    ui,
                                    theme,
                                    if s.pinned {
                                        tr(c, "Lepas pin", "Unpin")
                                    } else {
                                        tr(c, "Pin", "Pin")
                                    },
                                    true,
                                )
                                .clicked()
                                {
                                    let _ = c.tx.send(BackendMsg::PinSession {
                                        id: s.id.clone(),
                                        pinned: !s.pinned,
                                    });
                                }
                            });
                        });

                        // Inline rename (draft lives locally; actions commit after
                        // the row closure so `state.renaming` is not borrowed twice).
                        if let Some(initial) = state
                            .renaming
                            .as_ref()
                            .filter(|(id, _)| id == &s.id)
                            .map(|(_, d)| d.clone())
                        {
                            let mut draft = initial;
                            let mut commit: Option<String> = None;
                            let mut cancel = false;
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let edit = TextEdit::singleline(&mut draft)
                                    .desired_width(320.0)
                                    .text_color(theme.text)
                                    .font(egui::FontId::proportional(13.5));
                                let r = ui.add(edit);
                                if r.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                    && !draft.trim().is_empty()
                                {
                                    commit = Some(draft.trim().to_string());
                                }
                                if widgets::accent_button(
                                    ui,
                                    theme,
                                    tr(c, "Simpan", "Save"),
                                    !draft.trim().is_empty(),
                                )
                                .clicked()
                                {
                                    commit = Some(draft.trim().to_string());
                                }
                                if widgets::ghost_button(ui, theme, tr(c, "Batal", "Cancel"), true)
                                    .clicked()
                                {
                                    cancel = true;
                                }
                            });
                            if let Some(title) = commit {
                                let _ = c.tx.send(BackendMsg::RenameSession {
                                    id: s.id.clone(),
                                    title,
                                });
                                state.renaming = None;
                            } else if cancel {
                                state.renaming = None;
                            }
                        }

                        // Preview of the latest message.
                        if !s.preview.trim().is_empty() && !renaming {
                            ui.add_space(6.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(s.preview.as_str())
                                        .size(12.5)
                                        .color(theme.muted),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        }

                        // Delete confirmation.
                        if delete_pending {
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(tr(
                                        c,
                                        "Hapus sesi ini? Tindakan ini tidak bisa dibatalkan.",
                                        "Delete this session? This cannot be undone.",
                                    ))
                                    .size(12.0)
                                    .color(theme.warn),
                                );
                                if widgets::danger_button(ui, theme, tr(c, "Hapus", "Delete"), true)
                                    .clicked()
                                {
                                    let _ = c.tx.send(BackendMsg::DeleteSession(s.id.clone()));
                                    state.pending_delete = None;
                                }
                                if widgets::ghost_button(ui, theme, tr(c, "Batal", "Cancel"), true)
                                    .clicked()
                                {
                                    state.pending_delete = None;
                                }
                            });
                        }

                        // Open / continue row (not while renaming/deleting).
                        if !renaming && !delete_pending {
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if widgets::accent_button(ui, theme, tr(c, "Buka", "Open"), true)
                                    .clicked()
                                {
                                    let _ = c.tx.send(BackendMsg::OpenSession(s.id.clone()));
                                    *tab = Tab::Chat;
                                }
                                if widgets::ghost_button(
                                    ui,
                                    theme,
                                    tr(c, "Lanjutkan percakapan", "Continue conversation"),
                                    true,
                                )
                                .clicked()
                                {
                                    let _ = c.tx.send(BackendMsg::ResumeSession(s.id.clone()));
                                    *tab = Tab::Chat;
                                }
                            });
                        }
                    });
                let _ = resp;
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_groups_today_yesterday_earlier() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        assert_eq!(group_of("2026-12-27 09:00:00", today), 0);
        assert_eq!(group_of("2026-12-26 23:59:59", today), 1);
        assert_eq!(group_of("2026-12-20 10:00:00", today), 2);
        assert_eq!(group_of("garbage", today), 2);
    }

    #[test]
    fn short_when_uses_clock_for_today_and_date_otherwise() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        assert_eq!(short_when("2026-12-27 09:05:00", today), "09:05");
        assert_eq!(short_when("2026-12-25 14:20:00", today), "2026-12-25 14:20");
    }
}
