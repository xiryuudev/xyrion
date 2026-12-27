//! Small shared UI building blocks for the Xyrion panels.

use eframe::egui::{
    self, Align, Button, Color32, CornerRadius, Frame, Label, Layout, Margin, Response, RichText,
    ScrollArea, Stroke, TextEdit, TextWrapMode, Ui, Vec2,
};

use super::theme::{self, Theme};

/// Width used for form labels in the settings grids.
pub const LABEL_W: f32 = 190.0;

/// Pill-shaped badge.
pub fn pill(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) -> Response {
    Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.add(Label::new(RichText::new(text).size(10.0).color(fg).strong()).selectable(false))
        })
        .inner
}

/// Small status dot.
pub fn dot(ui: &mut Ui, color: Color32, size: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let c = rect.center();
        ui.painter()
            .circle_filled(c, size * 0.62, theme::with_alpha(color, 0.22));
        ui.painter().circle_filled(c, size * 0.34, color);
    }
    resp
}

/// Primary, accent-filled button.
pub fn accent_button(ui: &mut Ui, theme: &Theme, text: &str, enabled: bool) -> Response {
    let btn = Button::new(
        RichText::new(text)
            .color(Color32::from_rgb(3, 12, 20))
            .strong(),
    )
    .fill(theme.accent)
    .stroke(Stroke::new(1.0, theme::lighten(theme.accent, 0.25)))
    .corner_radius(CornerRadius::same(8))
    .min_size(Vec2::new(0.0, 32.0));
    ui.add_enabled(enabled, btn)
}

/// Secondary, card-coloured button.
pub fn ghost_button(ui: &mut Ui, theme: &Theme, text: &str, enabled: bool) -> Response {
    let btn = Button::new(RichText::new(text).color(theme.text))
        .fill(theme.card_hi)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(0.0, 30.0));
    ui.add_enabled(enabled, btn)
}

/// Destructive / negative button.
pub fn danger_button(ui: &mut Ui, theme: &Theme, text: &str, enabled: bool) -> Response {
    let btn = Button::new(RichText::new(text).color(theme::lighten(theme.error, 0.12)))
        .fill(theme::mix(theme.error, theme.bg, 0.82))
        .stroke(Stroke::new(
            1.0,
            theme::mix(theme.error, theme.border, 0.45),
        ))
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::new(0.0, 30.0));
    ui.add_enabled(enabled, btn)
}

/// Compact square-ish button for window controls and row actions.
pub fn icon_button(ui: &mut Ui, theme: &Theme, glyph: &str, tooltip: &str) -> Response {
    let btn = Button::new(RichText::new(glyph).size(14.0).color(theme.muted))
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(7))
        .min_size(Vec2::new(30.0, 28.0));
    let resp = ui.add(btn);
    if tooltip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tooltip)
    }
}

/// Styled single-line text input.
pub fn text_input(
    ui: &mut Ui,
    theme: &Theme,
    value: &mut String,
    hint: &str,
    width: f32,
) -> Response {
    let te = TextEdit::singleline(value)
        .hint_text(RichText::new(hint).color(theme.faint))
        .desired_width(width)
        .font(egui::FontId::new(13.0, egui::FontFamily::Proportional))
        .margin(Margin::symmetric(9, 6))
        .text_color(theme.text);
    ui.add(te)
}

/// Styled password input.
pub fn password_input(
    ui: &mut Ui,
    theme: &Theme,
    value: &mut String,
    hint: &str,
    width: f32,
) -> Response {
    let te = TextEdit::singleline(value)
        .hint_text(RichText::new(hint).color(theme.faint))
        .desired_width(width)
        .password(true)
        .font(egui::FontId::new(13.0, egui::FontFamily::Proportional))
        .margin(Margin::symmetric(9, 6))
        .text_color(theme.text);
    ui.add(te)
}

/// Styled multiline text input.
pub fn mono_input(
    ui: &mut Ui,
    theme: &Theme,
    value: &mut String,
    hint: &str,
    rows: usize,
    width: f32,
) -> Response {
    let te = TextEdit::multiline(value)
        .hint_text(RichText::new(hint).color(theme.faint))
        .desired_width(width)
        .desired_rows(rows)
        .font(egui::FontId::new(12.0, egui::FontFamily::Monospace))
        .margin(Margin::symmetric(9, 7))
        .text_color(theme.text);
    ui.add(te)
}

/// A labelled row for the two-column settings grids.
pub fn form_label(ui: &mut Ui, theme: &Theme, text: &str, hint: &str) {
    let label = Label::new(RichText::new(text).size(13.0).color(theme.text))
        .selectable(false)
        .wrap_mode(TextWrapMode::Wrap);
    if hint.is_empty() {
        ui.add_sized([LABEL_W, 24.0], label);
    } else {
        ui.add_sized([LABEL_W, 24.0], label).on_hover_text(hint);
    }
}

/// A dark inset block for monospace text (read-only, selectable, scrollable).
/// When `both` is true both axes scroll (for diffs / code); otherwise only the
/// vertical axis scrolls and long lines wrap.
pub fn mono_block(
    ui: &mut Ui,
    theme: &Theme,
    text: &str,
    max_height: f32,
    both: bool,
    color: Option<Color32>,
) {
    let color = color.unwrap_or_else(|| Color32::from_rgb(198, 222, 240));
    Frame::new()
        .fill(theme.bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(9))
        .show(ui, |ui| {
            let mut area = if both {
                ScrollArea::both()
            } else {
                ScrollArea::vertical()
            };
            area = area
                .id_salt(ui.next_auto_id())
                .max_height(max_height.max(40.0))
                .auto_shrink([false, true]);
            area.show(ui, |ui| {
                ui.set_width(ui.available_width());
                let mut label = Label::new(RichText::new(text).size(12.0).monospace().color(color))
                    .selectable(true);
                label = if both {
                    label.wrap_mode(TextWrapMode::Extend)
                } else {
                    label.wrap_mode(TextWrapMode::Wrap)
                };
                ui.add(label);
            });
        });
}

/// A section card with a small accent bar, title and optional subtitle.
pub fn section_card<R>(
    ui: &mut Ui,
    theme: &Theme,
    title: &str,
    subtitle: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    Frame::new()
        .fill(theme.panel)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(16, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (bar_rect, _) =
                    ui.allocate_exact_size(Vec2::new(3.0, 18.0), egui::Sense::hover());
                let r = CornerRadius::same(2);
                ui.painter().rect_filled(bar_rect, r, theme.accent);
                ui.add_space(2.0);
                ui.label(RichText::new(title).size(15.0).strong().color(theme.text));
            });
            if !subtitle.is_empty() {
                ui.add_space(2.0);
                ui.label(RichText::new(subtitle).size(11.5).color(theme.muted));
            }
            ui.add_space(8.0);
            add_contents(ui)
        })
        .inner
}

/// Page header for a dashboard tab: big title, muted subtitle, right-aligned
/// optional action area.
pub fn page_header<R>(
    ui: &mut Ui,
    theme: &Theme,
    title: &str,
    subtitle: &str,
    actions: impl FnOnce(&mut Ui) -> R,
) -> R {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new(title).size(22.0).strong().color(theme.text));
            ui.add_space(1.0);
            ui.label(RichText::new(subtitle).size(12.0).color(theme.muted));
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| actions(ui))
            .inner
    })
    .inner
}

/// Friendly empty state: a soft ring + title + explanation.
pub fn empty_state(ui: &mut Ui, theme: &Theme, title: &str, body: &str) {
    ui.add_space(36.0);
    ui.vertical_centered(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(54.0), egui::Sense::hover());
        let c = rect.center();
        let p = ui.painter();
        p.circle_filled(c, 25.0, theme::with_alpha(theme.accent, 0.07));
        p.circle_stroke(
            c,
            25.0,
            Stroke::new(1.2, theme::with_alpha(theme.accent, 0.35)),
        );
        p.circle_stroke(
            c,
            16.0,
            Stroke::new(1.0, theme::with_alpha(theme.accent, 0.55)),
        );
        p.circle_filled(c, 4.0, theme.accent);
        ui.add_space(10.0);
        ui.label(RichText::new(title).size(16.0).strong().color(theme.text));
        ui.add_space(4.0);
        ui.add(
            Label::new(RichText::new(body).size(12.5).color(theme.muted))
                .wrap_mode(TextWrapMode::Wrap),
        );
    });
    ui.add_space(30.0);
}

/// Horizontal thin rule.
pub fn hrule(ui: &mut Ui, theme: &Theme) {
    ui.add_space(2.0);
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0, theme.border);
    ui.add_space(2.0);
}

/// A small tinted hint banner (info / warning / error).
pub fn banner(ui: &mut Ui, theme: &Theme, text: &str, kind: BannerKind) {
    let (fg, bg, border) = match kind {
        BannerKind::Info => (
            theme.accent_bright,
            theme::soften(theme.accent, 0.90),
            theme.accent_border,
        ),
        BannerKind::Warn => (
            theme::lighten(theme.warn, 0.2),
            theme::mix(theme.warn, theme.bg, 0.90),
            theme::mix(theme.warn, theme.border, 0.55),
        ),
        BannerKind::Error => (
            theme::lighten(theme.error, 0.15),
            theme::mix(theme.error, theme.bg, 0.88),
            theme::mix(theme.error, theme.border, 0.45),
        ),
    };
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(11, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(
                Label::new(RichText::new(text).size(12.0).color(fg)).wrap_mode(TextWrapMode::Wrap),
            );
        });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerKind {
    Info,
    Warn,
    Error,
}

/// Format a large integer with thin separators (`1 234 567`).
pub fn format_int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('\u{2009}');
        }
        out.push(ch);
    }
    out
}

/// Shorten a string for single-line display, keeping the tail if it looks like
/// a path (`/home/…/file`).
pub fn shorten_middle(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let head = keep / 3;
    let tail = keep - head;
    let h: String = s.chars().take(head).collect();
    let t: String = s.chars().skip(count - tail).collect();
    format!("{h}…{t}")
}

/// A compact selectable option combo used across settings.
pub fn combo<'a>(
    ui: &mut Ui,
    theme: &Theme,
    id: &str,
    width: f32,
    selected_text: &str,
    add_contents: impl FnOnce(&mut Ui),
) {
    egui::ComboBox::from_id_salt(id)
        .width(width)
        .selected_text(RichText::new(selected_text).color(theme.text))
        .show_ui(ui, |ui| {
            ui.set_min_width(width);
            add_contents(ui);
        });
}

/// A full-width clickable card with hover/selected styling. Allocates `height`
/// points and lets `add_contents` draw inside it.
pub fn click_card(
    ui: &mut Ui,
    theme: &Theme,
    height: f32,
    selected: bool,
    accent: Color32,
    add_contents: impl FnOnce(&mut Ui),
) -> Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::click());
    let hovered = resp.hovered();
    let fill = if selected {
        theme::mix(accent, theme.card, 0.82)
    } else if hovered {
        theme.card_hi
    } else {
        theme.card
    };
    let border = if selected {
        theme::mix(accent, theme.border, 0.42)
    } else if hovered {
        theme.border_hi
    } else {
        theme.border
    };
    let p = ui.painter();
    p.rect(
        rect,
        CornerRadius::same(11),
        fill,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    if selected {
        let bar = egui::Rect::from_min_size(
            rect.min + Vec2::new(0.0, 9.0),
            Vec2::new(3.0, (height - 18.0).max(6.0)),
        );
        p.rect_filled(bar, CornerRadius::same(2), accent);
    }
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(Vec2::new(12.0, 9.0)))
            .layout(Layout::top_down(Align::Min)),
    );
    child.set_width((width - 24.0).max(20.0));
    add_contents(&mut child);
    resp
}

/// A simple full-width selectable row used for navigation lists.
pub fn nav_row(
    ui: &mut Ui,
    theme: &Theme,
    label: &str,
    badge: Option<String>,
    active: bool,
) -> Response {
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 36.0), egui::Sense::click());
    let hovered = resp.hovered();
    let p = ui.painter();
    if active {
        p.rect_filled(rect, CornerRadius::same(9), theme.accent_soft);
        // Left glow bar.
        let bar = egui::Rect::from_min_size(rect.min + Vec2::new(0.0, 8.0), Vec2::new(3.0, 20.0));
        p.rect_filled(bar, CornerRadius::same(2), theme.accent);
        p.rect_filled(
            egui::Rect::from_min_size(rect.min + Vec2::new(0.0, 5.0), Vec2::new(12.0, 26.0)),
            CornerRadius::same(5),
            theme::with_alpha(theme.accent, 0.10),
        );
    } else if hovered {
        p.rect_filled(rect, CornerRadius::same(9), theme.card);
    }
    let dot_col = if active {
        theme.accent
    } else if hovered {
        theme.border_hi
    } else {
        theme.faint
    };
    let cy = rect.center().y;
    p.circle_filled(egui::pos2(rect.min.x + 18.0, cy), 3.2, dot_col);
    let text_col = if active {
        theme.accent_bright
    } else if hovered {
        theme.text
    } else {
        theme.muted
    };
    p.text(
        egui::pos2(rect.min.x + 32.0, cy),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::new(13.5, egui::FontFamily::Proportional),
        text_col,
    );
    if let Some(badge) = badge {
        let w = 8.0 + badge.chars().count() as f32 * 6.6;
        let br = egui::Rect::from_min_size(
            egui::pos2(rect.max.x - w - 10.0, cy - 9.0),
            Vec2::new(w, 18.0),
        );
        p.rect_filled(br, CornerRadius::same(9), theme.accent);
        p.text(
            br.center(),
            egui::Align2::CENTER_CENTER,
            badge,
            egui::FontId::new(10.0, egui::FontFamily::Proportional),
            Color32::from_rgb(3, 12, 20),
        );
    }
    resp
}

/// i18n key for the short per-state status hint (formerly in `compact.rs`).
pub fn hint_key(state: crate::state::AssistantState) -> &'static str {
    use crate::state::AssistantState as S;
    match state {
        S::Booting => "hint_booting",
        S::Idle => "hint_idle",
        S::Listening => "hint_listening",
        S::Thinking => "hint_thinking",
        S::Executing => "hint_executing",
        S::Speaking => "hint_speaking",
        S::AwaitingConfirm => "hint_awaiting",
        S::AwaitingInput => "hint_awaiting_input",
        S::Error => "hint_error",
        S::Offline => "hint_offline",
    }
}
