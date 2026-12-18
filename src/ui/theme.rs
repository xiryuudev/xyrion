//! Hologram / Jarvis dark theme for Xyrion.
//!
//! All colours are derived from a small fixed palette plus the user's accent
//! colour (`config.ui.accent`, `#rrggbb`, fallback `#22d3ee`). [`Theme::apply`]
//! installs matching egui visuals + text styles on the context; it is cheap and
//! only called when the accent actually changes.

use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Margin, Stroke, TextStyle,
    Theme as EguiTheme, Visuals,
};

use crate::config::UiConfig;
use crate::state::AssistantState;

/// Window / app background.
pub const BG: Color32 = Color32::from_rgb(5, 9, 15);
/// Side panel / window background.
pub const PANEL: Color32 = Color32::from_rgb(9, 19, 31);
/// Sidebar background (a touch darker than the content area).
pub const SIDEBAR: Color32 = Color32::from_rgb(7, 15, 26);
/// Card / input background.
pub const CARD: Color32 = Color32::from_rgb(12, 24, 39);
/// Raised card background.
pub const CARD_HI: Color32 = Color32::from_rgb(16, 31, 49);
/// Subtle card border.
pub const BORDER: Color32 = Color32::from_rgb(23, 46, 68);
/// Slightly brighter border for hovered/selected items.
pub const BORDER_HI: Color32 = Color32::from_rgb(35, 68, 98);
/// Primary text.
pub const TEXT: Color32 = Color32::from_rgb(226, 238, 250);
/// Secondary text.
pub const MUTED: Color32 = Color32::from_rgb(130, 155, 180);
/// Very quiet text / hints.
pub const FAINT: Color32 = Color32::from_rgb(82, 105, 130);
/// Success green.
pub const SUCCESS: Color32 = Color32::from_rgb(52, 211, 153);
/// Warning amber.
pub const WARN: Color32 = Color32::from_rgb(251, 191, 36);
/// Error red.
pub const ERROR: Color32 = Color32::from_rgb(248, 113, 113);
/// Thinking violet.
pub const VIOLET: Color32 = Color32::from_rgb(167, 139, 250);
/// Speaking white-cyan.
pub const SPEAKING: Color32 = Color32::from_rgb(207, 250, 254);
/// Default accent (classic Jarvis cyan).
pub const DEFAULT_ACCENT: Color32 = Color32::from_rgb(0x22, 0xd3, 0xee);
/// Default accent as hex.
pub const DEFAULT_ACCENT_HEX: &str = "#22d3ee";

/// Build an opaque colour from components.
pub const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

/// Parse a `#rrggbb` (or `rrggbb` / `#rgb`) hex string. Returns `fallback` when
/// the input is not a valid colour.
pub fn parse_hex(input: &str, fallback: Color32) -> Color32 {
    let s = input.trim().trim_start_matches('#');
    let bytes: Option<Vec<u8>> = match s.len() {
        3 => s
            .chars()
            .map(|c| c.to_digit(16).map(|d| (d * 17) as u8))
            .collect(),
        6 => (0..3)
            .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok())
            .collect(),
        _ => None,
    };
    match bytes {
        Some(v) if v.len() == 3 => Color32::from_rgb(v[0], v[1], v[2]),
        _ => fallback,
    }
}

/// Returns `true` when `input` is a parseable hex colour.
pub fn is_valid_hex(input: &str) -> bool {
    let s = input.trim().trim_start_matches('#');
    match s.len() {
        3 | 6 => s.chars().all(|c| c.is_ascii_hexdigit()),
        _ => false,
    }
}

/// Accent colour from UI config, with the classic cyan fallback.
pub fn accent_from(ui: &UiConfig) -> Color32 {
    parse_hex(&ui.accent, DEFAULT_ACCENT)
}

/// Replace the alpha channel of a colour.
pub fn with_alpha(c: Color32, a: f32) -> Color32 {
    let a = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// Blend two colours; `t = 0` → `a`, `t = 1` → `b`.
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

/// Blend `c` toward white by `t`.
pub fn lighten(c: Color32, t: f32) -> Color32 {
    mix(c, Color32::WHITE, t)
}

/// Blend `c` toward the app background by `t` (used for soft accent fills).
pub fn soften(c: Color32, t: f32) -> Color32 {
    mix(c, BG, t)
}

/// Per-frame theme derived from config.
#[derive(Clone, Debug)]
pub struct Theme {
    pub accent: Color32,
    pub accent_bright: Color32,
    pub accent_dim: Color32,
    pub accent_soft: Color32,
    pub accent_border: Color32,
    pub accent_glow: Color32,
    pub intensity: f32,
    pub bg: Color32,
    pub sidebar: Color32,
    pub panel: Color32,
    pub card: Color32,
    pub card_hi: Color32,
    pub border: Color32,
    pub border_hi: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub faint: Color32,
    pub success: Color32,
    pub warn: Color32,
    pub error: Color32,
    pub violet: Color32,
    pub speaking: Color32,
}

impl Default for Theme {
    fn default() -> Self {
        Self::from_accent(DEFAULT_ACCENT, 1.0)
    }
}

impl Theme {
    pub fn from_config(ui: &UiConfig) -> Self {
        Self::from_accent(accent_from(ui), ui.intensity.clamp(0.3, 2.0))
    }

    pub fn from_accent(accent: Color32, intensity: f32) -> Self {
        let accent_soft = mix(accent, CARD_HI, 0.80);
        let accent_border = mix(accent, BORDER, 0.55);
        Self {
            accent,
            accent_bright: lighten(accent, 0.35),
            accent_dim: mix(accent, BG, 0.45),
            accent_soft,
            accent_border,
            accent_glow: with_alpha(accent, 0.28),
            intensity,
            bg: BG,
            sidebar: SIDEBAR,
            panel: PANEL,
            card: CARD,
            card_hi: CARD_HI,
            border: BORDER,
            border_hi: BORDER_HI,
            text: TEXT,
            muted: MUTED,
            faint: FAINT,
            success: SUCCESS,
            warn: WARN,
            error: ERROR,
            violet: VIOLET,
            speaking: SPEAKING,
        }
    }

    /// Accent (in linear-ish 0..1 RGB) used by the orb uniforms.
    pub fn accent_f32(&self) -> [f32; 3] {
        [
            self.accent.r() as f32 / 255.0,
            self.accent.g() as f32 / 255.0,
            self.accent.b() as f32 / 255.0,
        ]
    }

    /// Semantic colour for an assistant state.
    pub fn state_color(&self, state: AssistantState) -> Color32 {
        match state {
            AssistantState::Booting | AssistantState::Idle | AssistantState::Listening => {
                self.accent
            }
            AssistantState::Thinking => self.violet,
            AssistantState::Executing => self.warn,
            AssistantState::Speaking => self.speaking,
            AssistantState::AwaitingConfirm | AssistantState::AwaitingInput => self.warn,
            AssistantState::Error => self.error,
            AssistantState::Offline => self.faint,
        }
    }

    /// Install the theme's dark visuals and text styles on the egui context.
    pub fn apply(&self, ctx: &egui::Context) {
        let accent = self.accent;
        let accent_soft = self.accent_soft;
        let accent_glow = self.accent_glow;

        ctx.set_theme(EguiTheme::Dark);
        ctx.all_styles_mut(|style| {
            let mut v = Visuals::dark();
            v.dark_mode = true;
            v.panel_fill = BG;
            v.window_fill = PANEL;
            v.window_stroke = Stroke::new(1.0, self.border);
            v.window_corner_radius = CornerRadius::same(12);
            v.window_shadow = egui::epaint::Shadow {
                offset: [0, 8],
                blur: 28,
                spread: 0,
                color: Color32::from_black_alpha(140),
            };
            v.popup_shadow = egui::epaint::Shadow {
                offset: [0, 6],
                blur: 20,
                spread: 0,
                color: Color32::from_black_alpha(150),
            };
            v.menu_corner_radius = CornerRadius::same(10);
            v.faint_bg_color = Color32::from_rgb(11, 23, 38);
            v.extreme_bg_color = Color32::from_rgb(6, 13, 23);
            v.text_edit_bg_color = Some(Color32::from_rgb(7, 16, 28));
            v.code.bg_color = Color32::from_rgb(7, 15, 26);
            v.code.text_color = Some(Color32::from_rgb(190, 225, 245));
            v.hyperlink_color = accent;
            v.warn_fg_color = WARN;
            v.error_fg_color = ERROR;
            v.selection.bg_fill = with_alpha(accent, 0.32);
            v.selection.stroke = Stroke::new(1.0, accent);
            v.button_frame = true;
            v.collapsing_header_frame = false;
            v.indent_has_left_vline = true;
            v.slider_trailing_fill = true;
            v.interact_cursor = Some(CursorIcon::PointingHand);
            v.weak_text_color = Some(MUTED);
            v.disabled_alpha = 0.42;

            // Non-interactive text.
            v.widgets.noninteractive.bg_fill = CARD;
            v.widgets.noninteractive.weak_bg_fill = CARD;
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, self.border);
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
            v.widgets.noninteractive.corner_radius = CornerRadius::same(8);

            // Resting buttons and inputs.
            v.widgets.inactive.bg_fill = Color32::from_rgb(16, 33, 52);
            v.widgets.inactive.weak_bg_fill = Color32::from_rgb(14, 29, 46);
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, self.border);
            v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
            v.widgets.inactive.corner_radius = CornerRadius::same(8);

            // Hovered.
            v.widgets.hovered.bg_fill = Color32::from_rgb(22, 44, 67);
            v.widgets.hovered.weak_bg_fill = Color32::from_rgb(20, 40, 62);
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, self.border_hi);
            v.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::from_rgb(240, 248, 255));
            v.widgets.hovered.corner_radius = CornerRadius::same(8);
            v.widgets.hovered.expansion = 0.0;

            // Pressed / focused.
            v.widgets.active.bg_fill = accent_soft;
            v.widgets.active.weak_bg_fill = accent_soft;
            v.widgets.active.bg_stroke = Stroke::new(1.0, accent);
            v.widgets.active.fg_stroke = Stroke::new(1.2, lighten(accent, 0.55));
            v.widgets.active.corner_radius = CornerRadius::same(8);

            // Open combo boxes.
            v.widgets.open.bg_fill = Color32::from_rgb(18, 38, 59);
            v.widgets.open.weak_bg_fill = Color32::from_rgb(18, 38, 59);
            v.widgets.open.bg_stroke = Stroke::new(1.0, accent);
            v.widgets.open.fg_stroke = Stroke::new(1.0, TEXT);
            v.widgets.open.corner_radius = CornerRadius::same(8);

            style.visuals = v;
            style.spacing.item_spacing = egui::vec2(8.0, 8.0);
            style.spacing.button_padding = egui::vec2(12.0, 6.0);
            style.spacing.interact_size = egui::vec2(36.0, 26.0);
            style.spacing.indent = 16.0;
            style.spacing.scroll.floating = false;
            style.spacing.scroll.bar_width = 7.0;
            style.spacing.scroll.floating_width = 7.0;
            style.spacing.scroll.bar_inner_margin = 2.0;
            style.spacing.scroll.bar_outer_margin = 4.0;
            style.spacing.menu_margin = Margin::same(8);
            style.spacing.window_margin = Margin::same(14);
            style.spacing.combo_width = 180.0;
            style.spacing.text_edit_width = 220.0;
            style.spacing.slider_width = 180.0;
            style.animation_time = 0.14;

            style
                .text_styles
                .insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
            style.text_styles.insert(
                TextStyle::Button,
                FontId::new(13.5, FontFamily::Proportional),
            );
            style.text_styles.insert(
                TextStyle::Small,
                FontId::new(11.0, FontFamily::Proportional),
            );
            style.text_styles.insert(
                TextStyle::Heading,
                FontId::new(22.0, FontFamily::Proportional),
            );
            style.text_styles.insert(
                TextStyle::Monospace,
                FontId::new(12.5, FontFamily::Monospace),
            );
        });
        // Make sure popups / tooltips pick up the accent-tinted selection too.
        let _ = accent_glow;
    }
}

/// A convenience frame for cards: rounded, bordered, slightly lighter than the
/// background. `inner` is the padding in points.
pub fn card_frame(theme: &Theme, inner: i8) -> egui::Frame {
    egui::Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(inner))
}

/// A frame for nested / inset blocks (monospace details, code, diffs).
pub fn inset_frame(theme: &Theme) -> egui::Frame {
    egui::Frame::new()
        .fill(theme.bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(10))
}
