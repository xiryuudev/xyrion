//! Skills tab: master-detail. Left: cards of learned/installed skills. Right:
//! manifest fields, parameters, source code and a JSON test playground.

use std::collections::HashMap;

use eframe::egui::{
    self, Align, Color32, CornerRadius, Label, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, TextWrapMode, Ui, Vec2,
};

use crate::state::{with_shared, BackendMsg, SkillInfo};

use super::{theme, widgets, Ctx};

#[derive(Default)]
pub struct SkillsUi {
    pub selected: Option<String>,
    /// Per-skill "Test args (JSON)" buffer, keyed by slug.
    pub test_args: HashMap<String, String>,
    pub test_error: Option<String>,
}

pub fn show(ui: &mut Ui, ctx: &Ctx, state: &mut SkillsUi) {
    let theme = ctx.theme;
    let skills: &[SkillInfo] = &ctx.snap.skills;

    widgets::page_header(
        ui,
        theme,
        ctx.t("tab_skills"),
        ctx.t("tab_skills_sub"),
        |ui| {
            let word = if skills.len() == 1 {
                ctx.t("skills_loaded_one")
            } else {
                ctx.t("skills_loaded")
            };
            widgets::pill(
                ui,
                &format!("{} {word}", skills.len()),
                theme.muted,
                theme.card,
            );
        },
    );
    ui.add_space(8.0);
    widgets::banner(ui, theme, ctx.t("skills_hint"), widgets::BannerKind::Info);
    ui.add_space(10.0);

    if skills.is_empty() {
        ScrollArea::vertical()
            .id_salt("skills_empty_scroll")
            .max_height(ui.available_height().max(80.0))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                widgets::empty_state(
                    ui,
                    theme,
                    ctx.t("skills_empty_title"),
                    ctx.t("skills_empty_body"),
                );
            });
        return;
    }

    // Keep the selection valid.
    let mut selected = state.selected.clone();
    if selected
        .as_ref()
        .map(|slug| !skills.iter().any(|s| &s.slug == slug))
        .unwrap_or(true)
    {
        selected = skills.first().map(|s| s.slug.clone());
        state.selected = selected.clone();
    }
    let current: Option<&SkillInfo> = selected
        .as_ref()
        .and_then(|slug| skills.iter().find(|s| &s.slug == slug));

    let total_h = ui.available_height().max(120.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;

        // ── Left: skill cards ─────────────────────────────────────────────
        ui.allocate_ui_with_layout(
            Vec2::new(276.0, total_h),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(276.0);
                ScrollArea::vertical()
                    .id_salt("skills_list_scroll")
                    .max_height(total_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for skill in skills {
                            let is_sel = state.selected.as_deref() == Some(skill.slug.as_str());
                            let resp = skill_card(ui, ctx, skill, is_sel);
                            if resp.clicked() {
                                state.selected = Some(skill.slug.clone());
                                state.test_error = None;
                            }
                            ui.add_space(7.0);
                        }
                    });
            },
        );

        // ── Right: detail pane ────────────────────────────────────────────
        let right_w = ui.available_width().max(200.0);
        ui.allocate_ui_with_layout(
            Vec2::new(right_w, total_h),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(right_w);
                ScrollArea::vertical()
                    .id_salt("skill_detail_scroll")
                    .max_height(total_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if let Some(skill) = current {
                            skill_detail(ui, ctx, state, skill);
                        } else {
                            widgets::empty_state(
                                ui,
                                theme,
                                ctx.t("skills_empty_title"),
                                ctx.t("skills_select"),
                            );
                        }
                    });
            },
        );
    });
}

fn skill_card(ui: &mut Ui, ctx: &Ctx, skill: &SkillInfo, selected: bool) -> egui::Response {
    let theme = ctx.theme;
    let accent = if skill.enabled {
        theme.accent
    } else {
        theme.faint
    };
    let resp = widgets::click_card(ui, theme, 92.0, selected, accent, |ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 2.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let name = if skill.name.trim().is_empty() {
                &skill.slug
            } else {
                &skill.name
            };
            ui.add(
                Label::new(RichText::new(name).size(13.0).strong().color(theme.text))
                    .truncate()
                    .selectable(false),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if skill.enabled {
                    widgets::pill(
                        ui,
                        ctx.t("skills_enabled"),
                        theme.success,
                        theme::mix(theme.success, theme.bg, 0.84),
                    );
                } else {
                    widgets::pill(ui, ctx.t("skills_disabled"), theme.faint, theme.card_hi);
                }
            });
        });
        ui.add(
            Label::new(
                RichText::new(format!("/{}", skill.slug))
                    .size(10.5)
                    .monospace()
                    .color(theme.faint),
            )
            .truncate()
            .selectable(false),
        );
        let desc = if skill.description.trim().is_empty() {
            "—".to_string()
        } else if skill.description.chars().count() > 74 {
            format!(
                "{}…",
                skill.description.chars().take(73).collect::<String>()
            )
        } else {
            skill.description.clone()
        };
        ui.add(
            Label::new(RichText::new(desc).size(11.5).color(theme.muted))
                .wrap_mode(TextWrapMode::Wrap)
                .selectable(false),
        );
        ui.add_space(1.0);
        let meta = format!(
            "v{} · {} · {}",
            skill.version,
            if skill.lang.trim().is_empty() {
                "?"
            } else {
                skill.lang.as_str()
            },
            if skill.source.trim().is_empty() {
                "local"
            } else {
                skill.source.as_str()
            },
        );
        ui.add(
            Label::new(RichText::new(meta).size(10.0).color(theme.faint))
                .truncate()
                .selectable(false),
        );
    });
    resp.on_hover_text(skill.description.as_str())
}

fn detail_row(ui: &mut Ui, theme: &theme::Theme, label: &str, value: &str, mono: bool) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.add_sized(
            [112.0, 20.0],
            Label::new(RichText::new(label).size(11.5).color(theme.muted)).selectable(false),
        );
        let mut text = RichText::new(value).size(12.0).color(theme.text);
        if mono {
            text = text.monospace();
        }
        ui.add(
            Label::new(text)
                .wrap_mode(TextWrapMode::Wrap)
                .selectable(true),
        );
    });
}

fn skill_detail(ui: &mut Ui, ctx: &Ctx, state: &mut SkillsUi, skill: &SkillInfo) {
    let theme = ctx.theme;
    let name = if skill.name.trim().is_empty() {
        &skill.slug
    } else {
        &skill.name
    };

    // Title + badges.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(7.0, 6.0);
        ui.add(
            Label::new(RichText::new(name).size(19.0).strong().color(theme.text)).selectable(true),
        );
        widgets::pill(ui, &format!("/{}", skill.slug), theme.muted, theme.card);
        if skill.enabled {
            widgets::pill(
                ui,
                ctx.t("skills_enabled"),
                theme.success,
                theme::mix(theme.success, theme.bg, 0.84),
            );
        } else {
            widgets::pill(ui, ctx.t("skills_disabled"), theme.faint, theme.card_hi);
        }
        widgets::pill(
            ui,
            &format!("v{}", skill.version),
            theme.accent_bright,
            theme::mix(theme.accent, theme.bg, 0.86),
        );
        if !skill.lang.trim().is_empty() {
            widgets::pill(
                ui,
                &skill.lang,
                theme.violet,
                theme::mix(theme.violet, theme.bg, 0.86),
            );
        }
        if !skill.source.trim().is_empty() {
            widgets::pill(ui, &skill.source, theme.muted, theme.card);
        }
    });
    ui.add_space(8.0);

    // Manifest card.
    eframe::egui::Frame::new()
        .fill(theme.panel)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 5.0;
            if !skill.description.trim().is_empty() {
                detail_row(
                    ui,
                    theme,
                    ctx.t("skills_description"),
                    &skill.description,
                    false,
                );
            }
            detail_row(
                ui,
                theme,
                ctx.t("skills_last_used"),
                skill.last_used.as_deref().unwrap_or(ctx.t("skills_never")),
                true,
            );
            if !skill.path.trim().is_empty() {
                detail_row(ui, theme, ctx.t("skills_path"), &skill.path, true);
            }
            ui.add_space(4.0);
            ui.add(
                Label::new(
                    RichText::new(ctx.t("skills_params"))
                        .size(11.5)
                        .color(theme.muted),
                )
                .selectable(false),
            );
            let params = skill.params_json.trim();
            if params.is_empty() || params == "{}" || params == "null" {
                ui.label(
                    RichText::new(ctx.t("skills_params_empty"))
                        .size(11.5)
                        .italics()
                        .color(theme.faint),
                );
            } else {
                let pretty = serde_json::from_str::<serde_json::Value>(params)
                    .ok()
                    .and_then(|v| serde_json::to_string_pretty(&v).ok())
                    .unwrap_or_else(|| params.to_string());
                widgets::mono_block(ui, theme, &pretty, 170.0, false, None);
            }
        });
    ui.add_space(10.0);

    // Code viewer.
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(ctx.t("skills_code"))
                .size(13.0)
                .strong()
                .color(theme.text),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{} · {}", skill.lang, skill.path))
                    .size(10.0)
                    .monospace()
                    .color(theme.faint),
            );
        });
    });
    ui.add_space(4.0);
    if skill.code.trim().is_empty() {
        ui.label(
            RichText::new(ctx.t("skills_code_empty"))
                .size(12.0)
                .italics()
                .color(theme.faint),
        );
    } else {
        widgets::mono_block(
            ui,
            theme,
            &skill.code,
            300.0,
            true,
            Some(Color32::from_rgb(196, 228, 246)),
        );
    }
    ui.add_space(12.0);

    // Test playground.
    widgets::section_card(ui, theme, ctx.t("skills_test"), "", |ui| {
        ui.label(
            RichText::new(ctx.t("skills_test_args"))
                .size(11.5)
                .color(theme.muted),
        );
        ui.add_space(3.0);
        let args = state
            .test_args
            .entry(skill.slug.clone())
            .or_insert_with(|| "{}".to_string());
        let te = TextEdit::multiline(args)
            .desired_width(ui.available_width())
            .desired_rows(3)
            .code_editor()
            .font(egui::FontId::new(12.0, egui::FontFamily::Monospace))
            .margin(Margin::symmetric(9, 7))
            .text_color(theme.text);
        ui.add(te);
        ui.add_space(4.0);
        if let Some(err) = &state.test_error {
            widgets::banner(ui, theme, err, widgets::BannerKind::Error);
            ui.add_space(4.0);
        }
        ui.horizontal(|ui| {
            let run = widgets::accent_button(ui, theme, ctx.t("skills_run_test"), true);
            if run.clicked() {
                let raw = args.trim().to_string();
                match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(v) if v.is_object() => {
                        state.test_error = None;
                        let slug = skill.slug.clone();
                        let _ = ctx.tx.send(BackendMsg::RunSkillTest {
                            slug: slug.clone(),
                            args_json: raw,
                        });
                        with_shared(ctx.shared, |s| {
                            s.toast(
                                format!(
                                    "{}: {}",
                                    crate::i18n::t(ctx.lang, "toast_test_started"),
                                    slug
                                ),
                                false,
                            );
                        });
                    }
                    _ => {
                        state.test_error = Some(ctx.t("skills_test_invalid").to_string());
                    }
                }
            }
            ui.add(
                Label::new(
                    RichText::new(ctx.t("skills_test_hint"))
                        .size(11.0)
                        .color(theme.faint),
                )
                .wrap_mode(TextWrapMode::Wrap),
            );
        });
    });
}
