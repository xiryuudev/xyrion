//! Kamus tab (v0.25): dictation settings + custom voice commands. The custom
//! STT vocabulary stays in Settings → Suara; this page owns only dictation.

use eframe::egui::{
    self, CornerRadius, Frame, Label, Margin, RichText, ScrollArea, Stroke, TextEdit, TextWrapMode,
    Ui,
};
use std::time::Instant;

use crate::config::{Config, DictationCommand, DictationConfig};
use crate::state::{with_shared, BackendMsg};

use super::{theme, widgets, Ctx};

#[derive(Clone, Debug, PartialEq, Eq)]
struct CmdRow {
    name: String,
    text: String,
}

pub struct KamusUi {
    draft: DictationConfig,
    rows: Vec<CmdRow>,
    new_name: String,
    new_text: String,
    dirty: bool,
    notice: Option<(String, bool, Instant)>,
    error: Option<String>,
}

impl Default for KamusUi {
    fn default() -> Self {
        Self {
            draft: DictationConfig::default(),
            rows: Vec::new(),
            new_name: String::new(),
            new_text: String::new(),
            dirty: false,
            notice: None,
            error: None,
        }
    }
}

impl KamusUi {
    /// Copy the shared config's dictation section into the editable draft unless
    /// the user has unsaved edits.
    fn sync_from_shared(&mut self, ctx: &Ctx) {
        if self.dirty {
            return;
        }
        let d = &ctx.snap.config.dictation;
        if self.draft == *d && self.rows.len() == d.commands.len() {
            return;
        }
        self.draft = d.clone();
        self.rows = d
            .commands
            .iter()
            .map(|c| CmdRow {
                name: c.name.clone(),
                text: c.text.clone(),
            })
            .collect();
    }

    fn to_draft(&self) -> DictationConfig {
        let mut d = self.draft.clone();
        d.commands = self
            .rows
            .iter()
            .filter(|r| !r.name.trim().is_empty() && !r.text.is_empty())
            .map(|r| DictationCommand {
                name: r.name.clone(),
                text: r.text.clone(),
            })
            .collect();
        d
    }
}

/// Validate + add a custom command row. Returns Err with a user-facing message.
fn add_command_row(rows: &mut Vec<CmdRow>, name: &str, text: &str) -> Result<(), String> {
    let n = name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if n.is_empty() {
        return Err("nama perintah kosong".into());
    }
    if text.is_empty() {
        return Err("teks perintah kosong".into());
    }
    if rows.iter().any(|r| r.name.trim().to_ascii_lowercase() == n) {
        return Err(format!("perintah '{n}' sudah ada"));
    }
    rows.push(CmdRow {
        name: n,
        text: text.to_string(),
    });
    Ok(())
}

/// Apply a draft's normalization + persist it to config.toml/shared state.
fn commit_draft(ctx: &Ctx, draft: DictationConfig) -> Result<DictationConfig, String> {
    let mut d = draft;
    let _warnings = d.normalized();
    let mut cfg = ctx.snap.config.clone();
    cfg.dictation = d.clone();
    {
        let mut s = ctx.shared.lock().unwrap_or_else(|p| p.into_inner());
        s.config = cfg.clone();
    }
    cfg.save(ctx.paths)?;
    let _ = ctx.tx.send(BackendMsg::SettingsChanged);
    Ok(d)
}

pub fn show(ui: &mut Ui, ctx: &Ctx, state: &mut KamusUi) {
    let theme = ctx.theme;
    state.sync_from_shared(ctx);

    widgets::page_header(
        ui,
        theme,
        ctx.t("tab_kamus"),
        ctx.t("kamus_subtitle"),
        |_ui| {},
    );
    ui.add_space(8.0);

    if let Some((text, is_err, at)) = &state.notice {
        if at.elapsed().as_secs_f32() < 6.0 {
            widgets::banner(
                ui,
                theme,
                text,
                if *is_err {
                    widgets::BannerKind::Error
                } else {
                    widgets::BannerKind::Info
                },
            );
            ui.add_space(6.0);
        }
    }
    if let Some(err) = &state.error {
        widgets::banner(ui, theme, err, widgets::BannerKind::Error);
        ui.add_space(6.0);
    }

    let mut want_save = false;
    let mut want_reload = false;
    let scroll_h = (ui.available_height() - 2.0).max(100.0);
    ScrollArea::vertical()
        .id_salt("kamus_scroll")
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 12.0;

            // ── Dikte ────────────────────────────────────────────────
            widgets::section_card(ui, theme, ctx.t("kamus_sec_dictation"), "", |ui| {
                if ui
                    .checkbox(
                        &mut state.draft.enabled,
                        RichText::new(ctx.t("kamus_enabled"))
                            .size(12.5)
                            .color(theme.text),
                    )
                    .changed()
                {
                    state.dirty = true;
                }
                ui.add_space(4.0);
                egui::Grid::new("kamus_grid")
                    .num_columns(2)
                    .spacing([14.0, 9.0])
                    .show(ui, |ui| {
                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("kamus_keys"),
                            ctx.t("kamus_keys_hint"),
                        );
                        if widgets::text_input(
                            ui,
                            theme,
                            &mut state.draft.keys,
                            "lalt+lsuper",
                            240.0,
                        )
                        .changed()
                        {
                            state.dirty = true;
                        }
                        ui.end_row();

                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("kamus_max_seconds"),
                            ctx.t("kamus_max_seconds_hint"),
                        );
                        let secs = state.draft.max_seconds;
                        let secs_u32 = &mut (secs as u32);
                        if ui
                            .add(egui::DragValue::new(secs_u32).range(10..=3600).speed(5))
                            .changed()
                        {
                            state.draft.max_seconds = *secs_u32 as u64;
                            state.dirty = true;
                        }
                        ui.end_row();

                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("kamus_voice_commands"),
                            ctx.t("kamus_voice_commands_hint"),
                        );
                        if ui
                            .checkbox(
                                &mut state.draft.voice_commands,
                                RichText::new(ctx.t("enabled")).size(12.0).color(theme.text),
                            )
                            .changed()
                        {
                            state.dirty = true;
                        }
                        ui.end_row();

                        widgets::form_label(
                            ui,
                            theme,
                            ctx.t("kamus_trigger"),
                            ctx.t("kamus_trigger_hint"),
                        );
                        if widgets::text_input(ui, theme, &mut state.draft.trigger, "ketik", 200.0)
                            .changed()
                        {
                            state.dirty = true;
                        }
                        ui.end_row();
                    });
                ui.add_space(4.0);
                hint_text(ui, theme, ctx.t("kamus_stop_hint"));
            });
            ui.add_space(4.0);

            // ── Perintah kustom ──────────────────────────────────────
            widgets::section_card(ui, theme, ctx.t("kamus_sec_custom"), "", |ui| {
                hint_text(ui, theme, ctx.t("kamus_custom_hint"));
                ui.add_space(6.0);

                let mut remove_idx: Option<usize> = None;
                for (i, row) in state.rows.iter_mut().enumerate() {
                    Frame::new()
                        .fill(theme.card)
                        .stroke(Stroke::new(1.0, theme.border))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(ctx.t("kamus_cmd_name"))
                                        .size(11.0)
                                        .color(theme.muted),
                                );
                                if widgets::text_input(ui, theme, &mut row.name, "nama", 170.0)
                                    .changed()
                                {
                                    state.dirty = true;
                                }
                                if widgets::danger_button(ui, theme, ctx.t("kamus_remove"), true)
                                    .clicked()
                                {
                                    remove_idx = Some(i);
                                }
                            });
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(ctx.t("kamus_cmd_text"))
                                    .size(11.0)
                                    .color(theme.muted),
                            );
                            if ui
                                .add(
                                    TextEdit::multiline(&mut row.text)
                                        .desired_rows(2)
                                        .desired_width(f32::INFINITY)
                                        .font(egui::TextStyle::Monospace)
                                        .hint_text(ctx.t("kamus_cmd_text_hint")),
                                )
                                .changed()
                            {
                                state.dirty = true;
                            }
                        });
                    ui.add_space(6.0);
                }
                if let Some(i) = remove_idx {
                    state.rows.remove(i);
                    state.dirty = true;
                }

                ui.add_space(2.0);
                ui.label(
                    RichText::new(ctx.t("kamus_add_title"))
                        .size(11.5)
                        .strong()
                        .color(theme.accent_bright),
                );
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(ctx.t("kamus_cmd_name"))
                            .size(11.0)
                            .color(theme.muted),
                    );
                    widgets::text_input(
                        ui,
                        theme,
                        &mut state.new_name,
                        ctx.t("kamus_new_name_hint"),
                        170.0,
                    );
                });
                if ui
                    .add(
                        TextEdit::multiline(&mut state.new_text)
                            .desired_rows(2)
                            .desired_width(f32::INFINITY)
                            .font(egui::TextStyle::Monospace)
                            .hint_text(ctx.t("kamus_new_text_hint")),
                    )
                    .changed()
                {
                    // newly typed new command does not mark the draft dirty
                }
                ui.add_space(4.0);
                if widgets::accent_button(ui, theme, ctx.t("kamus_add"), true).clicked() {
                    match add_command_row(&mut state.rows, &state.new_name, &state.new_text) {
                        Ok(()) => {
                            state.new_name.clear();
                            state.new_text.clear();
                            state.error = None;
                            state.dirty = true;
                        }
                        Err(e) => state.error = Some(e),
                    }
                }
            });
            ui.add_space(4.0);

            // ── Perintah suara standar (referensi) ───────────────────
            widgets::section_card(
                ui,
                theme,
                ctx.t("kamus_sec_std"),
                ctx.t("kamus_std_hint"),
                |ui| {
                    for key in [
                        "kamus_std_words",
                        "kamus_std_nwords",
                        "kamus_std_sentence",
                        "kamus_std_all",
                        "kamus_std_newline",
                        "kamus_std_punct",
                        "kamus_std_space",
                    ] {
                        ui.label(
                            RichText::new(format!("• {}", ctx.t(key)))
                                .size(11.5)
                                .color(theme.text),
                        );
                        ui.add_space(2.0);
                    }
                },
            );
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if widgets::accent_button(ui, theme, ctx.t("settings_save"), true).clicked() {
                    want_save = true;
                }
                if widgets::ghost_button(ui, theme, ctx.t("settings_reload"), true).clicked() {
                    want_reload = true;
                }
            });
        });

    if want_reload {
        match Config::load(ctx.paths) {
            Ok(cfg) => {
                state.draft = cfg.dictation.clone();
                state.rows = cfg
                    .dictation
                    .commands
                    .iter()
                    .map(|c| CmdRow {
                        name: c.name.clone(),
                        text: c.text.clone(),
                    })
                    .collect();
                state.dirty = false;
                state.error = None;
                state.notice = Some((
                    ctx.t("toast_settings_reloaded").to_string(),
                    false,
                    Instant::now(),
                ));
                {
                    let mut s = ctx.shared.lock().unwrap_or_else(|p| p.into_inner());
                    s.config = cfg;
                }
                let _ = ctx.tx.send(BackendMsg::SettingsChanged);
            }
            Err(e) => state.error = Some(format!("{}: {e}", ctx.t("toast_reload_error"))),
        }
    }
    if want_save {
        let draft = state.to_draft();
        match commit_draft(ctx, draft) {
            Ok(d) => {
                state.draft = d;
                state.dirty = false;
                state.error = None;
                state.notice = Some((
                    ctx.t("toast_settings_saved").to_string(),
                    false,
                    Instant::now(),
                ));
                with_shared(ctx.shared, |s| {
                    s.toast(crate::i18n::t(ctx.lang, "toast_settings_saved"), false);
                });
            }
            Err(e) => {
                let msg = format!("{}: {e}", ctx.t("toast_settings_error"));
                state.error = Some(msg);
            }
        }
    }
}

fn hint_text(ui: &mut Ui, theme: &theme::Theme, text: &str) {
    ui.add(
        Label::new(RichText::new(text).size(10.5).color(theme.faint)).wrap_mode(TextWrapMode::Wrap),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_command_row_validates_and_dedupes() {
        let mut rows = Vec::new();
        assert!(add_command_row(&mut rows, "  ", "x").is_err());
        assert!(add_command_row(&mut rows, "email", "").is_err());
        add_command_row(&mut rows, "  Email   Kantor ", "a@b.id").unwrap();
        assert_eq!(rows[0].name, "email kantor");
        assert!(add_command_row(&mut rows, "email kantor", "dup").is_err());
        assert_eq!(rows.len(), 1);
    }
}
