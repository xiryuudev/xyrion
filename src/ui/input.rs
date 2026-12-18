//! User-facing input request UI: multi-field forms (`minta_input`) and
//! choice/opinion questions (`tanya_user`).
//!
//! * Dashboard mode: rendered as a card directly above the chat composer.
//! * Compact mode: rendered in its own fixed-size, always-on-top floating
//!   window (niri places it centered) so the small orb window can stay compact
//!   and the request stays visible even when the main window is hidden to tray.
//!
//! The draft state lives only in `InputUi` (UI memory), never in `SharedState`
//! or SQLite. Submitting validates the answers and delivers them to the worker
//! through `state::resolve_input`; password values are masked in summaries,
//! Activity details and logs.

use std::collections::{HashMap, HashSet};

use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, Frame, Label, Layout, Margin, RichText,
    ScrollArea, Sense, Stroke, TextEdit, TextWrapMode, Ui, Vec2,
};

use crate::i18n::Lang;
use crate::state::{
    FormValue, InputAnswers, InputFieldKind, InputFieldSpec, InputKind, InputRequest,
    InputResponse, QuestionAnswer, QuestionOption, Shared,
};

use super::theme::{self, Theme};
use super::{widgets, Ctx};

/// Fixed logical size of the compact-mode input window (auto-floats on niri).
const INPUT_W: f32 = 580.0;
const INPUT_H: f32 = 480.0;

#[derive(Clone, Debug)]
enum FieldDraft {
    Text(String),
    Bool(bool),
}

impl FieldDraft {
    fn from_spec(f: &InputFieldSpec) -> Self {
        match f.kind {
            InputFieldKind::Checkbox => FieldDraft::Bool(matches!(
                f.default.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "ya" | "on" | "checked" | "benar"
            )),
            InputFieldKind::Select => {
                let initial = if !f.default.is_empty() && f.options.contains(&f.default) {
                    f.default.clone()
                } else if f.required && f.options.len() == 1 {
                    f.options[0].clone()
                } else {
                    String::new()
                };
                FieldDraft::Text(initial)
            }
            _ => FieldDraft::Text(f.default.clone()),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct QuestionDraft {
    selected: Vec<usize>,
    custom: String,
}

#[derive(Clone, Debug, Default)]
struct Draft {
    fields: HashMap<String, FieldDraft>,
    questions: HashMap<String, QuestionDraft>,
    revealed: HashSet<String>,
    error: Option<String>,
    focus_set: bool,
}

impl Draft {
    fn ensure(&mut self, req: &InputRequest) {
        match &req.kind {
            InputKind::Form { fields } => {
                for f in fields {
                    self.fields
                        .entry(f.id.clone())
                        .or_insert_with(|| FieldDraft::from_spec(f));
                }
            }
            InputKind::Questions { questions } => {
                for q in questions {
                    self.questions.entry(q.id.clone()).or_default();
                }
            }
        }
    }
}

#[derive(Debug)]
enum Action {
    None,
    Submit(InputAnswers),
    Cancel,
}

#[derive(Default)]
pub struct InputUi {
    drafts: HashMap<u64, Draft>,
    /// Request ids whose compact window has already been spawned/placed.
    windows_started: HashSet<u64>,
    /// Number of frames each request's compact window has been shown (focus
    /// is nudged for the first few frames while the compositor maps it).
    window_frames: HashMap<u64, u8>,
}

impl InputUi {
    fn prune(&mut self, keep: Option<u64>) {
        if let Some(id) = keep {
            self.drafts.retain(|k, _| *k == id);
            self.windows_started.retain(|k| *k == id);
            self.window_frames.retain(|k, _| *k == id);
        } else {
            self.drafts.clear();
            self.windows_started.clear();
            self.window_frames.clear();
        }
    }

    fn draft_mut(&mut self, req: &InputRequest) -> &mut Draft {
        if !self.drafts.contains_key(&req.id) {
            self.drafts.insert(req.id, Draft::default());
        }
        let d = self.drafts.get_mut(&req.id).expect("draft just inserted");
        d.ensure(req);
        d
    }

    /// Dashboard panel shown above the composer in the Chat tab.
    pub fn show_dashboard(&mut self, ui: &mut Ui, c: &Ctx) {
        let Some(req) = c.snap.input_request.clone() else {
            self.prune(None);
            return;
        };
        self.prune(Some(req.id));
        let theme = c.theme;
        let lang = c.lang;
        let shared = c.shared;
        // Leave the transcript room on smaller dashboard windows: cap the
        // scrollable field area to roughly a third of the window height.
        let body_max_h = (ui.ctx().content_rect().height() * 0.30).clamp(140.0, 280.0);
        let draft = self.draft_mut(&req);
        let mut result: Option<InputResponse> = None;
        Frame::new()
            .fill(theme.panel)
            .stroke(Stroke::new(
                1.2,
                theme::mix(theme.accent, theme.border, 0.28),
            ))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                match render_card(ui, theme, lang, &req, draft, Some(body_max_h)) {
                    Action::None => {}
                    Action::Submit(a) => result = Some(InputResponse::Submitted(a)),
                    Action::Cancel => result = Some(InputResponse::Cancelled),
                }
            });
        if let Some(resp) = result {
            crate::state::resolve_input(shared, req.id, resp);
            self.drafts.remove(&req.id);
        }
    }

    /// Compact-mode floating window for the pending request.
    pub fn show_compact_window(
        &mut self,
        egui_ctx: &egui::Context,
        shared: &Shared,
        theme: &Theme,
        lang: Lang,
        req: &InputRequest,
    ) {
        self.prune(Some(req.id));
        let first = self.windows_started.insert(req.id);
        if first {
            super::artifacts::spawn_niri_center_window("Xyrion — Input".into(), INPUT_W, INPUT_H);
        }
        let frame_no = self.window_frames.entry(req.id).or_insert(0);
        *frame_no = frame_no.saturating_add(1);
        let focus_nudge = *frame_no <= 4;

        let viewport_id = egui::ViewportId::from_hash_of(format!("xyrion-input-{}", req.id));
        let builder = egui::ViewportBuilder::default()
            .with_title("Xyrion — Input")
            .with_app_id("xyrion")
            .with_icon(crate::ui::icon::app_icon())
            .with_inner_size([INPUT_W, INPUT_H])
            .with_min_inner_size([INPUT_W, INPUT_H])
            .with_max_inner_size([INPUT_W, INPUT_H])
            .with_resizable(false)
            .with_decorations(false)
            .with_window_level(egui::WindowLevel::AlwaysOnTop);

        let mut result: Option<InputResponse> = None;
        let mut close_requested = false;
        let draft = self.draft_mut(req);
        egui_ctx.show_viewport_immediate(viewport_id, builder, |vctx, _class| {
            if focus_nudge {
                vctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                vctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            if vctx.input(|i| i.viewport().close_requested()) {
                close_requested = true;
            }
            let mut visuals = egui::Visuals::dark();
            visuals.panel_fill = theme.panel;
            visuals.window_fill = theme.panel;
            visuals.window_stroke = egui::Stroke::new(1.0, theme.border);
            visuals.hyperlink_color = theme.accent_bright;
            visuals.override_text_color = Some(theme.text);
            vctx.set_visuals(visuals);
            let cmd_ctx = vctx.clone();

            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(theme.panel))
                .show(vctx, |ui| {
                    // Custom title bar (matches the artifact windows): drag to
                    // move, ✕ / Esc to cancel.
                    let bar = egui::Frame::NONE
                        .fill(theme.card)
                        .inner_margin(Margin::symmetric(14, 8));
                    bar.show(ui, |ui| {
                        let full_w = ui.available_width();
                        ui.set_min_width(full_w);
                        ui.horizontal(|ui| {
                            let drag = egui::Label::new(
                                RichText::new("Xyrion — Input")
                                    .size(12.0)
                                    .strong()
                                    .color(theme.text),
                            )
                            .selectable(false)
                            .sense(Sense::click_and_drag());
                            let resp = ui.add(drag);
                            if resp.drag_started() {
                                cmd_ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                            }
                            if resp.hovered() && !resp.dragged() {
                                cmd_ctx.set_cursor_icon(CursorIcon::Grab);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let close = egui::Button::new(
                                    RichText::new("✕").size(14.0).color(theme.muted),
                                )
                                .frame(false)
                                .min_size(Vec2::new(26.0, 22.0));
                                if ui.add(close).on_hover_text(tr(lang, "close_tip")).clicked() {
                                    close_requested = true;
                                }
                                widgets::pill(
                                    ui,
                                    tr(lang, "window_pill"),
                                    theme.accent_bright,
                                    theme.accent_soft,
                                );
                            });
                        });
                    });
                    let sep = egui::Rect::from_min_size(
                        ui.cursor().min,
                        egui::vec2(ui.available_width(), 1.0),
                    );
                    ui.painter()
                        .rect_filled(sep, 0.0, theme::with_alpha(theme.border, 0.9));
                    ui.advance_cursor_after_rect(sep);

                    egui::Frame::NONE
                        .fill(theme.panel)
                        .inner_margin(Margin::symmetric(14, 12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            match render_card(ui, theme, lang, req, draft, None) {
                                Action::None => {}
                                Action::Submit(a) => {
                                    result = Some(InputResponse::Submitted(a));
                                }
                                Action::Cancel => {
                                    result = Some(InputResponse::Cancelled);
                                }
                            }
                        });
                });
        });

        if let Some(resp) = result {
            crate::state::resolve_input(shared, req.id, resp);
            self.drafts.remove(&req.id);
            self.windows_started.remove(&req.id);
            self.window_frames.remove(&req.id);
        } else if close_requested {
            crate::state::resolve_input(shared, req.id, InputResponse::Cancelled);
            self.drafts.remove(&req.id);
            self.windows_started.remove(&req.id);
            self.window_frames.remove(&req.id);
        }
    }
}

// ─────────────────────────────── strings ────────────────────────────────────

/// Localized UI strings for the input panel. Kept here (next to the widgets
/// that use them) so the i18n table stays focused on the main shell.
pub fn tr(lang: Lang, key: &str) -> &'static str {
    match (lang, key) {
        (Lang::Id, "ai_badge") => "AI MEMINTA INPUT",
        (Lang::En, "ai_badge") => "AI NEEDS INPUT",
        (Lang::Id, "form_default_title") => "Input dari AI",
        (Lang::En, "form_default_title") => "Input from AI",
        (Lang::Id, "questions_default_title") => "Pertanyaan dari AI",
        (Lang::En, "questions_default_title") => "Questions from AI",
        (Lang::Id, "window_pill") => "INPUT",
        (Lang::En, "window_pill") => "INPUT",
        (Lang::Id, "required") => "wajib",
        (Lang::En, "required") => "required",
        (Lang::Id, "optional") => "opsional",
        (Lang::En, "optional") => "optional",
        (Lang::Id, "submit") => "Kirim",
        (Lang::En, "submit") => "Send",
        (Lang::Id, "cancel") => "Batal",
        (Lang::En, "cancel") => "Cancel",
        (Lang::Id, "show") => "Lihat",
        (Lang::En, "show") => "Show",
        (Lang::Id, "hide") => "Sembunyikan",
        (Lang::En, "hide") => "Hide",
        (Lang::Id, "recommended") => "Rekomendasi",
        (Lang::En, "recommended") => "Recommended",
        (Lang::Id, "multi_hint") => "bisa pilih lebih dari satu",
        (Lang::En, "multi_hint") => "select all that apply",
        (Lang::Id, "single_hint") => "pilih satu",
        (Lang::En, "single_hint") => "choose one",
        (Lang::Id, "custom_placeholder") => "Lainnya… tulis jawabanmu",
        (Lang::En, "custom_placeholder") => "Other… type your answer",
        (Lang::Id, "custom_label") => "Lainnya",
        (Lang::En, "custom_label") => "Other",
        (Lang::Id, "select_placeholder") => "Pilih…",
        (Lang::En, "select_placeholder") => "Select…",
        (Lang::Id, "empty_option") => "— tidak diisi —",
        (Lang::En, "empty_option") => "— none —",
        (Lang::Id, "enter_hint") => "Enter untuk kirim · Esc untuk batal",
        (Lang::En, "enter_hint") => "Enter to send · Esc to cancel",
        (Lang::Id, "answer_wait_hint") => {
            "Jawab input di atas dulu, atau tekan Stop untuk membatalkan."
        }
        (Lang::En, "answer_wait_hint") => "Answer the input above first, or press Stop to cancel.",
        (Lang::Id, "err_required") => "{} wajib diisi.",
        (Lang::En, "err_required") => "{} is required.",
        (Lang::Id, "err_required_check") => "{} wajib dicentang.",
        (Lang::En, "err_required_check") => "{} must be checked.",
        (Lang::Id, "err_number") => "{} harus berupa angka yang valid.",
        (Lang::En, "err_number") => "{} must be a valid number.",
        (Lang::Id, "err_select") => "{}: pilih salah satu opsi.",
        (Lang::En, "err_select") => "{}: choose one option.",
        (Lang::Id, "err_question") => "\"{}\" wajib dijawab.",
        (Lang::En, "err_question") => "\"{}\" must be answered.",
        (Lang::Id, "err_question_custom") => "\"{}\" wajib diisi (tulis jawabanmu).",
        (Lang::En, "err_question_custom") => "\"{}\" is required (type your answer).",
        (Lang::Id, "close_tip") => "Tutup / batalkan (Esc)",
        (Lang::En, "close_tip") => "Close / cancel (Esc)",
        (Lang::Id, "form_label") => "FORM",
        (Lang::En, "form_label") => "FORM",
        (Lang::Id, "questions_label") => "PERTANYAAN",
        (Lang::En, "questions_label") => "QUESTIONS",
        _ => "",
    }
}

fn fmt_err(lang: Lang, key: &str, arg: &str) -> String {
    tr(lang, key).replace("{}", arg)
}

// ─────────────────────────────── validation ────────────────────────────────

fn build_answers(req: &InputRequest, draft: &Draft, lang: Lang) -> Result<InputAnswers, String> {
    let mut out = InputAnswers::default();
    match &req.kind {
        InputKind::Form { fields } => {
            for f in fields {
                match f.kind {
                    InputFieldKind::Checkbox => {
                        let checked =
                            matches!(draft.fields.get(&f.id), Some(FieldDraft::Bool(true)));
                        if f.required && !checked {
                            return Err(fmt_err(lang, "err_required_check", &f.label));
                        }
                        out.values.insert(f.id.clone(), FormValue::Bool(checked));
                    }
                    InputFieldKind::Select => {
                        let selected = match draft.fields.get(&f.id) {
                            Some(FieldDraft::Text(s)) => s.clone(),
                            _ => String::new(),
                        };
                        if selected.is_empty() {
                            if f.required {
                                return Err(fmt_err(lang, "err_select", &f.label));
                            }
                        } else if !f.options.contains(&selected) {
                            return Err(fmt_err(lang, "err_select", &f.label));
                        }
                        out.values.insert(f.id.clone(), FormValue::Text(selected));
                    }
                    InputFieldKind::Text
                    | InputFieldKind::Password
                    | InputFieldKind::Textarea
                    | InputFieldKind::Number => {
                        let raw = match draft.fields.get(&f.id) {
                            Some(FieldDraft::Text(s)) => s.clone(),
                            _ => String::new(),
                        };
                        let value = if f.is_secret() {
                            raw
                        } else {
                            raw.trim().to_string()
                        };
                        if f.required && value.is_empty() {
                            return Err(fmt_err(lang, "err_required", &f.label));
                        }
                        if f.kind == InputFieldKind::Number && !value.is_empty() {
                            let ok = value.parse::<f64>().map(|v| v.is_finite()).unwrap_or(false);
                            if !ok {
                                return Err(fmt_err(lang, "err_number", &f.label));
                            }
                        }
                        out.values.insert(f.id.clone(), FormValue::Text(value));
                    }
                }
            }
        }
        InputKind::Questions { questions } => {
            for q in questions {
                let qd = draft.questions.get(&q.id).cloned().unwrap_or_default();
                let custom = qd.custom.trim().to_string();
                let mut selected: Vec<String> = Vec::new();
                if q.multi_select {
                    for (i, opt) in q.options.iter().enumerate() {
                        if qd.selected.contains(&i) {
                            selected.push(opt.label.clone());
                        }
                    }
                } else if custom.is_empty() {
                    if let Some(i) = qd.selected.iter().find(|i| **i < q.options.len()).copied() {
                        selected.push(q.options[i].label.clone());
                    }
                }
                if q.required {
                    if q.options.is_empty() {
                        if custom.is_empty() {
                            return Err(fmt_err(lang, "err_question_custom", &q.question));
                        }
                    } else if selected.is_empty() && custom.is_empty() {
                        return Err(fmt_err(lang, "err_question", &q.question));
                    }
                }
                out.answers
                    .insert(q.id.clone(), QuestionAnswer { selected, custom });
            }
        }
    }
    Ok(out)
}

// ─────────────────────────────── rendering ─────────────────────────────────

fn render_card(
    ui: &mut Ui,
    theme: &Theme,
    lang: Lang,
    req: &InputRequest,
    draft: &mut Draft,
    dashboard_body_max_h: Option<f32>,
) -> Action {
    let is_form = matches!(req.kind, InputKind::Form { .. });
    let mut changed = false;
    let mut submit_hit = false;
    let mut cancel_hit = false;
    // Capture raw keys *before* rendering TextEdits: egui's single-line
    // TextEdit consumes Enter (and can consume Esc), so checking `ui.input`
    // after adding the widget would miss the key press.
    let (enter_pressed, ctrl_enter_pressed, esc_pressed) = ui.input(|i| {
        (
            i.key_pressed(egui::Key::Enter) && !i.modifiers.shift,
            (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(egui::Key::Enter),
            i.key_pressed(egui::Key::Escape),
        )
    });
    // Textareas need plain Enter for newlines; everything else submits on Enter.
    let mut multiline_focused = false;

    // Header: icon badge + title + description + pill.
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 9.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
        let ctr = rect.center();
        let p = ui.painter();
        p.circle_filled(ctr, 15.0, theme::with_alpha(theme.accent, 0.14));
        p.circle_stroke(
            ctr,
            13.5,
            Stroke::new(1.4, theme::with_alpha(theme.accent, 0.75)),
        );
        p.text(
            ctr,
            egui::Align2::CENTER_CENTER,
            if is_form { "✎" } else { "?" },
            egui::FontId::new(15.0, egui::FontFamily::Proportional),
            theme.accent_bright,
        );
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                ui.add(
                    Label::new(
                        RichText::new(if req.title.trim().is_empty() {
                            if is_form {
                                tr(lang, "form_default_title")
                            } else {
                                tr(lang, "questions_default_title")
                            }
                        } else {
                            req.title.as_str()
                        })
                        .size(14.0)
                        .strong()
                        .color(theme.text),
                    )
                    .selectable(false),
                );
                widgets::pill(
                    ui,
                    tr(lang, "ai_badge"),
                    theme.accent_bright,
                    theme.accent_soft,
                );
            });
            if !req.description.trim().is_empty() {
                ui.add(
                    Label::new(
                        RichText::new(req.description.trim())
                            .size(11.5)
                            .color(theme.muted),
                    )
                    .wrap_mode(TextWrapMode::Wrap)
                    .selectable(false),
                );
            }
        });
    });
    ui.add_space(7.0);

    // Body (scrollable when there are many fields/questions).
    let scroll = ScrollArea::vertical()
        .id_salt(("xyrion_input_body", req.id))
        .auto_shrink([false, true]);
    let scroll = match dashboard_body_max_h {
        Some(h) => scroll.max_height(h),
        None => {
            // Compact window: leave room for the header/buttons/footer, which
            // are rendered after the scroll area.
            let avail = ui.available_height();
            scroll.max_height((avail - 8.0).max(120.0))
        }
    };
    // Note: in the compact window the error/buttons/footer below are rendered
    // *after* this scroll area, so reserve their space up-front.
    let footer_reserve = if dashboard_body_max_h.is_none() {
        let base = 86.0;
        if draft.error.is_some() {
            base + 24.0
        } else {
            base
        }
    } else {
        0.0
    };
    let scroll = if dashboard_body_max_h.is_none() {
        let avail = (ui.available_height() - footer_reserve).max(100.0);
        scroll.max_height(avail)
    } else {
        scroll
    };

    scroll.show(ui, |ui| {
        ui.set_width(ui.available_width());
        match &req.kind {
            InputKind::Form { fields } => {
                for (fi, f) in fields.iter().enumerate() {
                    if fi > 0 {
                        ui.add_space(8.0);
                    }
                    let revealed = draft.revealed.contains(&f.id);
                    let secret = f.is_secret();
                    // Label row (checkbox draws its own inline label).
                    if f.kind != InputFieldKind::Checkbox {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.add(
                                Label::new(
                                    RichText::new(&f.label)
                                        .size(12.0)
                                        .strong()
                                        .color(theme.text),
                                )
                                .selectable(false),
                            );
                            if f.required {
                                ui.add(
                                    Label::new(
                                        RichText::new(format!("* {}", tr(lang, "required")))
                                            .size(10.0)
                                            .color(theme.warn),
                                    )
                                    .selectable(false),
                                );
                            } else {
                                ui.add(
                                    Label::new(
                                        RichText::new(tr(lang, "optional"))
                                            .size(10.0)
                                            .color(theme.faint),
                                    )
                                    .selectable(false),
                                );
                            }
                        });
                    }
                    if !f.help.trim().is_empty() {
                        ui.add(
                            Label::new(RichText::new(f.help.trim()).size(10.5).color(theme.muted))
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(false),
                        );
                    }
                    let mut toggle_secret = false;
                    {
                        let entry = draft
                            .fields
                            .entry(f.id.clone())
                            .or_insert_with(|| FieldDraft::from_spec(f));
                        match (f.kind, entry) {
                            (InputFieldKind::Select, FieldDraft::Text(selected)) => {
                                let before = selected.clone();
                                let selected_label = if selected.is_empty() {
                                    tr(lang, "select_placeholder").to_string()
                                } else {
                                    selected.clone()
                                };
                                egui::ComboBox::from_id_salt(("xyrion_input_sel", req.id, &f.id))
                                    .width((ui.available_width() - 4.0).max(120.0))
                                    .selected_text(RichText::new(selected_label).size(12.5).color(
                                        if selected.is_empty() {
                                            theme.faint
                                        } else {
                                            theme.text
                                        },
                                    ))
                                    .show_ui(ui, |ui| {
                                        if !f.required {
                                            ui.selectable_value(
                                                selected,
                                                String::new(),
                                                RichText::new(tr(lang, "empty_option"))
                                                    .size(12.5)
                                                    .color(theme.muted),
                                            );
                                        }
                                        for opt in &f.options {
                                            ui.selectable_value(
                                                selected,
                                                opt.clone(),
                                                RichText::new(opt).size(12.5).color(theme.text),
                                            );
                                        }
                                    });
                                if *selected != before {
                                    changed = true;
                                }
                            }
                            (InputFieldKind::Checkbox, FieldDraft::Bool(checked)) => {
                                let (rect, resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), 26.0),
                                    Sense::click(),
                                );
                                let box_rect = egui::Rect::from_min_size(
                                    egui::pos2(rect.min.x + 1.0, rect.center().y - 9.0),
                                    Vec2::splat(18.0),
                                );
                                let p = ui.painter();
                                p.rect(
                                    box_rect,
                                    CornerRadius::same(5),
                                    if *checked { theme.accent } else { theme.card },
                                    Stroke::new(
                                        1.2,
                                        if *checked {
                                            theme.accent_bright
                                        } else {
                                            theme.border_hi
                                        },
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                                if *checked {
                                    p.text(
                                        box_rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        "✓",
                                        egui::FontId::new(13.0, egui::FontFamily::Proportional),
                                        Color32::from_rgb(3, 12, 20),
                                    );
                                }
                                let inline_label = if f.required {
                                    format!("{} *", f.label)
                                } else {
                                    f.label.clone()
                                };
                                p.text(
                                    egui::pos2(box_rect.max.x + 8.0, rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    inline_label,
                                    egui::FontId::new(12.5, egui::FontFamily::Proportional),
                                    theme.text,
                                );
                                if resp.clicked() {
                                    *checked = !*checked;
                                    changed = true;
                                }
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                }
                            }
                            (InputFieldKind::Textarea, FieldDraft::Text(value)) => {
                                let hint = if f.placeholder.is_empty() {
                                    "".to_string()
                                } else {
                                    f.placeholder.clone()
                                };
                                let te = TextEdit::multiline(value)
                                    .hint_text(RichText::new(hint).size(12.5).color(theme.faint))
                                    .desired_width(ui.available_width())
                                    .desired_rows(3)
                                    .font(egui::FontId::new(13.0, egui::FontFamily::Proportional))
                                    .margin(Margin::symmetric(9, 7))
                                    .text_color(theme.text);
                                let resp = ui.add(te);
                                if resp.changed() {
                                    changed = true;
                                }
                                if resp.has_focus() {
                                    multiline_focused = true;
                                }
                                if !draft.focus_set && !resp.has_focus() {
                                    resp.request_focus();
                                    draft.focus_set = true;
                                } else if resp.has_focus() {
                                    draft.focus_set = true;
                                }
                            }
                            (InputFieldKind::Password, FieldDraft::Text(value))
                            | (InputFieldKind::Text, FieldDraft::Text(value))
                            | (InputFieldKind::Number, FieldDraft::Text(value)) => {
                                let hint = if !f.placeholder.is_empty() {
                                    f.placeholder.clone()
                                } else if f.kind == InputFieldKind::Number {
                                    "123".into()
                                } else {
                                    String::new()
                                };
                                let show_toggle = secret;
                                let te_w = if show_toggle {
                                    (ui.available_width() - 86.0).max(80.0)
                                } else {
                                    ui.available_width()
                                };
                                let mut resp = None;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let te = TextEdit::singleline(value)
                                        .hint_text(
                                            RichText::new(hint).size(12.5).color(theme.faint),
                                        )
                                        .desired_width(te_w)
                                        .password(secret && !revealed)
                                        .font(egui::FontId::new(
                                            13.0,
                                            egui::FontFamily::Proportional,
                                        ))
                                        .margin(Margin::symmetric(9, 6))
                                        .text_color(theme.text);
                                    let r = ui.add(te);
                                    if r.changed() {
                                        changed = true;
                                    }
                                    resp = Some(r);
                                    if show_toggle {
                                        let label = if revealed {
                                            tr(lang, "hide")
                                        } else {
                                            tr(lang, "show")
                                        };
                                        let btn = egui::Button::new(
                                            RichText::new(label).size(11.0).color(theme.muted),
                                        )
                                        .fill(theme.card)
                                        .stroke(Stroke::new(1.0, theme.border))
                                        .corner_radius(CornerRadius::same(7))
                                        .min_size(Vec2::new(74.0, 30.0));
                                        if ui.add(btn).clicked() {
                                            toggle_secret = true;
                                        }
                                    }
                                });
                                if let Some(r) = resp {
                                    if !draft.focus_set && !r.has_focus() {
                                        r.request_focus();
                                        draft.focus_set = true;
                                    } else if r.has_focus() {
                                        draft.focus_set = true;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if toggle_secret {
                        if revealed {
                            draft.revealed.remove(&f.id);
                        } else {
                            draft.revealed.insert(f.id.clone());
                        }
                        changed = true;
                    }
                }
            }
            InputKind::Questions { questions } => {
                for (qi, q) in questions.iter().enumerate() {
                    if qi > 0 {
                        ui.add_space(10.0);
                    }
                    Frame::new()
                        .fill(theme.card)
                        .stroke(Stroke::new(1.0, theme.border))
                        .corner_radius(CornerRadius::same(11))
                        .inner_margin(Margin::symmetric(11, 9))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if !q.header.trim().is_empty() {
                                    ui.add(
                                        Label::new(
                                            RichText::new(q.header.trim().to_uppercase())
                                                .size(9.5)
                                                .strong()
                                                .color(theme.accent_dim)
                                                .extra_letter_spacing(0.8),
                                        )
                                        .selectable(false),
                                    );
                                }
                                ui.add(
                                    Label::new(
                                        RichText::new(
                                            if q.required {
                                                tr(lang, "required")
                                            } else {
                                                tr(lang, "optional")
                                            }
                                            .to_uppercase(),
                                        )
                                        .size(9.0)
                                        .color(if q.required { theme.warn } else { theme.faint }),
                                    )
                                    .selectable(false),
                                );
                            });
                            ui.add(
                                Label::new(
                                    RichText::new(&q.question)
                                        .size(13.0)
                                        .strong()
                                        .color(theme.text),
                                )
                                .wrap_mode(TextWrapMode::Wrap)
                                .selectable(true),
                            );
                            ui.add_space(2.0);
                            ui.add(
                                Label::new(
                                    RichText::new(if q.multi_select {
                                        tr(lang, "multi_hint")
                                    } else {
                                        tr(lang, "single_hint")
                                    })
                                    .size(10.0)
                                    .color(theme.faint),
                                )
                                .selectable(false),
                            );
                            ui.add_space(5.0);

                            let qd = draft.questions.entry(q.id.clone()).or_default();
                            for (oi, opt) in q.options.iter().enumerate() {
                                let selected = qd.selected.contains(&oi);
                                let resp = option_row(
                                    ui,
                                    theme,
                                    lang,
                                    req.id,
                                    &q.id,
                                    oi,
                                    selected,
                                    q.multi_select,
                                    opt,
                                );
                                if resp.clicked() {
                                    if q.multi_select {
                                        if let Some(pos) = qd.selected.iter().position(|x| *x == oi)
                                        {
                                            qd.selected.remove(pos);
                                        } else {
                                            qd.selected.push(oi);
                                            qd.selected.sort_unstable();
                                        }
                                    } else {
                                        qd.selected = vec![oi];
                                        qd.custom.clear();
                                    }
                                    changed = true;
                                }
                                ui.add_space(4.0);
                            }

                            if q.allow_custom {
                                let hint = tr(lang, "custom_placeholder");
                                let resp = ui.add(
                                    TextEdit::singleline(&mut qd.custom)
                                        .hint_text(
                                            RichText::new(hint).size(12.0).color(theme.faint),
                                        )
                                        .desired_width(ui.available_width())
                                        .font(egui::FontId::new(
                                            12.5,
                                            egui::FontFamily::Proportional,
                                        ))
                                        .margin(Margin::symmetric(9, 6))
                                        .text_color(theme.text),
                                );
                                if resp.changed() {
                                    changed = true;
                                    if !q.multi_select && !qd.custom.trim().is_empty() {
                                        qd.selected.clear();
                                    }
                                }
                                if !draft.focus_set && !resp.has_focus() && q.options.is_empty() {
                                    resp.request_focus();
                                    draft.focus_set = true;
                                } else if resp.has_focus() {
                                    draft.focus_set = true;
                                }
                            }
                        });
                }
            }
        }
    });

    if changed && !submit_hit {
        draft.error = None;
    }

    // Keyboard shortcuts: Esc cancels; Enter submits unless a textarea has
    // focus (there Enter inserts a newline); Ctrl/Cmd+Enter always submits.
    if esc_pressed {
        cancel_hit = true;
    }
    if ctrl_enter_pressed || (enter_pressed && !multiline_focused) {
        submit_hit = true;
    }

    // Error line.
    if let Some(err) = &draft.error {
        ui.add_space(4.0);
        ui.add(
            Label::new(RichText::new(err).size(11.5).color(theme.error))
                .wrap_mode(TextWrapMode::Wrap)
                .selectable(false),
        );
    }

    ui.add_space(7.0);
    let mut submit_clicked = false;
    let mut cancel_clicked = false;
    ui.horizontal(|ui| {
        ui.add(
            Label::new(
                RichText::new(tr(lang, "enter_hint"))
                    .size(10.0)
                    .color(theme.faint),
            )
            .selectable(false),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 7.0;
            let submit_label = if req.submit_label.trim().is_empty() {
                tr(lang, "submit")
            } else {
                req.submit_label.trim()
            };
            if widgets::accent_button(ui, theme, submit_label, true).clicked() {
                submit_clicked = true;
            }
            if widgets::ghost_button(ui, theme, tr(lang, "cancel"), true).clicked() {
                cancel_clicked = true;
            }
        });
    });

    if cancel_clicked || cancel_hit {
        return Action::Cancel;
    }
    if submit_clicked || submit_hit {
        match build_answers(req, draft, lang) {
            Ok(answers) => return Action::Submit(answers),
            Err(err) => {
                draft.error = Some(err);
            }
        }
    }
    Action::None
}

/// One selectable option row for `tanya_user` questions.
#[allow(clippy::too_many_arguments)]
fn option_row(
    ui: &mut Ui,
    theme: &Theme,
    lang: Lang,
    req_id: u64,
    qid: &str,
    oi: usize,
    selected: bool,
    multi: bool,
    opt: &QuestionOption,
) -> egui::Response {
    let full_w = ui.available_width();
    let fill = if selected {
        theme::mix(theme.accent, theme.card, 0.84)
    } else {
        theme.card_hi
    };
    let border = if selected {
        theme::mix(theme.accent, theme.border_hi, 0.40)
    } else {
        theme.border
    };
    let inner = Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(9, 7))
        .show(ui, |ui| {
            ui.set_width((full_w - 20.0).max(60.0));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 9.0;
                // Radio / checkbox indicator.
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
                let ctr = rect.center();
                let p = ui.painter();
                if multi {
                    p.rect(
                        rect,
                        CornerRadius::same(5),
                        if selected { theme.accent } else { theme.card },
                        Stroke::new(
                            1.2,
                            if selected {
                                theme.accent_bright
                            } else {
                                theme.border_hi
                            },
                        ),
                        egui::StrokeKind::Inside,
                    );
                    if selected {
                        p.text(
                            ctr,
                            egui::Align2::CENTER_CENTER,
                            "✓",
                            egui::FontId::new(12.0, egui::FontFamily::Proportional),
                            Color32::from_rgb(3, 12, 20),
                        );
                    }
                } else {
                    p.circle_stroke(
                        ctr,
                        8.0,
                        Stroke::new(
                            1.4,
                            if selected {
                                theme.accent_bright
                            } else {
                                theme.border_hi
                            },
                        ),
                    );
                    if selected {
                        p.circle_filled(ctr, 4.6, theme.accent);
                    }
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add(
                            Label::new(
                                RichText::new(&opt.label)
                                    .size(12.5)
                                    .strong()
                                    .color(theme.text),
                            )
                            .wrap_mode(TextWrapMode::Wrap)
                            .selectable(false),
                        );
                        if opt.recommended {
                            widgets::pill(
                                ui,
                                tr(lang, "recommended"),
                                theme.accent_bright,
                                theme.accent_soft,
                            );
                        }
                    });
                    if !opt.description.trim().is_empty() {
                        ui.add(
                            Label::new(
                                RichText::new(opt.description.trim())
                                    .size(11.0)
                                    .color(theme.muted),
                            )
                            .wrap_mode(TextWrapMode::Wrap)
                            .selectable(false),
                        );
                    }
                });
            });
        });
    let rect = inner.response.rect;
    let resp = ui.interact(
        rect,
        ui.make_persistent_id(("xyrion_input_opt", req_id, qid, oi)),
        Sense::click(),
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{InputFieldSpec, QuestionSpec};

    fn text_field(id: &str, label: &str, kind: InputFieldKind, required: bool) -> InputFieldSpec {
        InputFieldSpec {
            id: id.into(),
            label: label.into(),
            kind,
            placeholder: String::new(),
            help: String::new(),
            required,
            options: vec![],
            default: String::new(),
        }
    }

    #[test]
    fn form_validation_requires_fields_and_number() {
        let req = InputRequest {
            id: 7,
            title: "Login".into(),
            description: String::new(),
            submit_label: String::new(),
            kind: InputKind::Form {
                fields: vec![
                    text_field("username", "Username", InputFieldKind::Text, true),
                    text_field("password", "Password", InputFieldKind::Password, true),
                    text_field("umur", "Umur", InputFieldKind::Number, false),
                ],
            },
        };
        let mut d = Draft::default();
        d.ensure(&req);
        let err = build_answers(&req, &d, Lang::Id).unwrap_err();
        assert!(err.contains("Username"), "err={err}");

        d.fields
            .insert("username".into(), FieldDraft::Text("budi".into()));
        d.fields
            .insert("password".into(), FieldDraft::Text("s3cret".into()));
        d.fields
            .insert("umur".into(), FieldDraft::Text("abc".into()));
        let err = build_answers(&req, &d, Lang::Id).unwrap_err();
        assert!(err.contains("angka"), "err={err}");

        d.fields
            .insert("umur".into(), FieldDraft::Text("21".into()));
        let ans = build_answers(&req, &d, Lang::Id).unwrap();
        assert_eq!(
            ans.values.get("username"),
            Some(&FormValue::Text("budi".into()))
        );
        assert_eq!(
            ans.values.get("password"),
            Some(&FormValue::Text("s3cret".into()))
        );
        assert_eq!(ans.values.get("umur"), Some(&FormValue::Text("21".into())));
    }

    #[test]
    fn question_validation_single_multi_custom() {
        let q = QuestionSpec {
            id: "framework".into(),
            header: "Pilihan".into(),
            question: "Framework mana?".into(),
            options: vec![
                QuestionOption {
                    label: "Rust".into(),
                    description: "Cepat".into(),
                    recommended: true,
                },
                QuestionOption {
                    label: "Go".into(),
                    description: String::new(),
                    recommended: false,
                },
            ],
            multi_select: true,
            allow_custom: true,
            required: true,
        };
        let req = InputRequest {
            id: 8,
            title: "Pertanyaan".into(),
            description: String::new(),
            submit_label: String::new(),
            kind: InputKind::Questions { questions: vec![q] },
        };
        let mut d = Draft::default();
        d.ensure(&req);
        let err = build_answers(&req, &d, Lang::En).unwrap_err();
        assert!(err.contains("Framework"), "err={err}");

        d.questions.get_mut("framework").unwrap().selected = vec![0, 1];
        let ans = build_answers(&req, &d, Lang::En).unwrap();
        let a = ans.answers.get("framework").unwrap();
        assert_eq!(a.selected, vec!["Rust".to_string(), "Go".to_string()]);
        assert!(a.custom.is_empty());

        // Custom-only answer.
        let mut d = Draft::default();
        d.ensure(&req);
        d.questions.get_mut("framework").unwrap().custom = "Zig".into();
        let ans = build_answers(&req, &d, Lang::En).unwrap();
        assert!(ans.answers["framework"].selected.is_empty());
        assert_eq!(ans.answers["framework"].custom, "Zig");
    }
}
