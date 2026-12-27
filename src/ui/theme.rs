//! Modern dark theme system for Xyrion (v0.18).
//!
//! Three presets (`dark_glass` default, `neon`, `ungu`) define the full
//! palette; `config.ui.accent` overrides the preset accent when it is a valid
//! `#rrggbb` colour (empty / `"auto"` follows the preset). [`Theme::apply`]
//! installs matching egui visuals + text styles on the context; it is cheap and
//! only called when the theme actually changes.

use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Margin, Stroke, TextStyle,
    Theme as EguiTheme, Visuals,
};

use crate::config::UiConfig;
use crate::state::AssistantState;

/// Fallback window / app background (dark_glass preset; kept for modules that
/// reference the constants directly).
pub const BG: Color32 = Color32::from_rgb(10, 12, 16);
pub const PANEL: Color32 = Color32::from_rgb(15, 18, 24);
pub const SIDEBAR: Color32 = Color32::from_rgb(13, 16, 21);
pub const CARD: Color32 = Color32::from_rgb(20, 24, 31);
pub const CARD_HI: Color32 = Color32::from_rgb(26, 32, 41);
pub const BORDER: Color32 = Color32::from_rgb(34, 41, 52);
pub const BORDER_HI: Color32 = Color32::from_rgb(48, 58, 72);
pub const TEXT: Color32 = Color32::from_rgb(233, 238, 245);
pub const MUTED: Color32 = Color32::from_rgb(152, 163, 179);
pub const FAINT: Color32 = Color32::from_rgb(103, 112, 128);
pub const SUCCESS: Color32 = Color32::from_rgb(61, 220, 151);
pub const WARN: Color32 = Color32::from_rgb(245, 184, 77);
pub const ERROR: Color32 = Color32::from_rgb(242, 109, 109);
pub const VIOLET: Color32 = Color32::from_rgb(167, 139, 250);
pub const SPEAKING: Color32 = Color32::from_rgb(186, 230, 253);
pub const DEFAULT_ACCENT: Color32 = Color32::from_rgb(0x3d, 0xdc, 0x97);
pub const DEFAULT_ACCENT_HEX: &str = "#3ddc97";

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

/// One selectable visual theme preset.
#[derive(Clone, Copy, Debug)]
pub struct ThemePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub accent: Color32,
    pub bg: Color32,
    pub sidebar: Color32,
    pub card: Color32,
}

/// All presets in display order.
pub fn presets() -> [ThemePreset; 3] {
    [
        ThemePreset {
            id: "dark_glass",
            label: "Dark Glass",
            accent: rgb(61, 220, 151),
            bg: BG,
            sidebar: SIDEBAR,
            card: CARD,
        },
        ThemePreset {
            id: "neon",
            label: "Neon",
            accent: rgb(255, 138, 61),
            bg: rgb(12, 10, 18),
            sidebar: rgb(17, 14, 24),
            card: rgb(26, 20, 39),
        },
        ThemePreset {
            id: "ungu",
            label: "Ungu",
            accent: rgb(167, 139, 250),
            bg: rgb(15, 13, 24),
            sidebar: rgb(20, 17, 32),
            card: rgb(31, 26, 48),
        },
    ]
}

/// Resolve a preset id (unknown → dark_glass).
pub fn normalize_preset(preset: &str) -> &'static str {
    match preset.trim().to_ascii_lowercase().as_str() {
        "neon" => "neon",
        "ungu" => "ungu",
        _ => "dark_glass",
    }
}

struct Palette {
    bg: Color32,
    sidebar: Color32,
    panel: Color32,
    card: Color32,
    card_hi: Color32,
    border: Color32,
    border_hi: Color32,
    text: Color32,
    muted: Color32,
    faint: Color32,
    success: Color32,
    warn: Color32,
    error: Color32,
    violet: Color32,
    speaking: Color32,
    accent: Color32,
}

fn palette(preset: &str) -> Palette {
    match normalize_preset(preset) {
        "neon" => Palette {
            bg: rgb(12, 10, 18),
            sidebar: rgb(17, 14, 24),
            panel: rgb(20, 16, 29),
            card: rgb(26, 20, 39),
            card_hi: rgb(33, 26, 51),
            border: rgb(44, 34, 66),
            border_hi: rgb(63, 48, 94),
            text: rgb(240, 236, 248),
            muted: rgb(168, 157, 190),
            faint: rgb(112, 102, 134),
            success: rgb(45, 212, 191),
            warn: rgb(250, 204, 21),
            error: rgb(248, 113, 113),
            violet: rgb(167, 139, 250),
            speaking: rgb(207, 250, 254),
            accent: rgb(255, 138, 61),
        },
        "ungu" => Palette {
            bg: rgb(15, 13, 24),
            sidebar: rgb(20, 17, 32),
            panel: rgb(24, 20, 38),
            card: rgb(31, 26, 48),
            card_hi: rgb(39, 32, 64),
            border: rgb(51, 43, 82),
            border_hi: rgb(72, 60, 114),
            text: rgb(236, 232, 248),
            muted: rgb(166, 156, 190),
            faint: rgb(110, 101, 138),
            success: rgb(52, 211, 153),
            warn: rgb(251, 191, 36),
            error: rgb(248, 113, 113),
            violet: rgb(196, 181, 253),
            speaking: rgb(224, 231, 255),
            accent: rgb(167, 139, 250),
        },
        _ => Palette {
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
            accent: DEFAULT_ACCENT,
        },
    }
}

/// Accent colour from UI config: an explicit `#rrggbb` override wins, else the
/// selected preset's accent.
pub fn accent_from(ui: &UiConfig) -> Color32 {
    let base = palette(&ui.theme_preset).accent;
    let raw = ui.accent.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        base
    } else {
        parse_hex(raw, base)
    }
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
        Self::from_preset(
            &ui.theme_preset,
            accent_from(ui),
            ui.intensity.clamp(0.3, 2.0),
        )
    }

    pub fn from_accent(accent: Color32, intensity: f32) -> Self {
        Self::from_preset("dark_glass", accent, intensity)
    }

    pub fn from_preset(preset: &str, accent: Color32, intensity: f32) -> Self {
        let p = palette(preset);
        let accent_soft = mix(accent, p.card, 0.78);
        let accent_border = mix(accent, p.border, 0.50);
        Self {
            accent,
            accent_bright: lighten(accent, 0.30),
            accent_dim: mix(accent, p.bg, 0.48),
            accent_soft,
            accent_border,
            accent_glow: with_alpha(accent, 0.25),
            intensity,
            bg: p.bg,
            sidebar: p.sidebar,
            panel: p.panel,
            card: p.card,
            card_hi: p.card_hi,
            border: p.border,
            border_hi: p.border_hi,
            text: p.text,
            muted: p.muted,
            faint: p.faint,
            success: p.success,
            warn: p.warn,
            error: p.error,
            violet: p.violet,
            speaking: p.speaking,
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
        let bg = self.bg;
        let card = self.card;
        let card_hi = self.card_hi;
        let border = self.border;
        let border_hi = self.border_hi;

        ctx.set_theme(EguiTheme::Dark);
        ctx.all_styles_mut(|style| {
            let mut v = Visuals::dark();
            v.dark_mode = true;
            v.panel_fill = bg;
            v.window_fill = self.panel;
            v.window_stroke = Stroke::new(1.0, border);
            v.window_corner_radius = CornerRadius::same(16);
            v.window_shadow = egui::epaint::Shadow {
                offset: [0, 12],
                blur: 32,
                spread: 0,
                color: Color32::from_black_alpha(150),
            };
            v.popup_shadow = egui::epaint::Shadow {
                offset: [0, 8],
                blur: 24,
                spread: 0,
                color: Color32::from_black_alpha(160),
            };
            v.menu_corner_radius = CornerRadius::same(12);
            v.faint_bg_color = mix(bg, card, 0.55);
            v.extreme_bg_color = mix(bg, Color32::BLACK, 0.25);
            v.text_edit_bg_color = Some(mix(bg, card, 0.35));
            v.code.bg_color = mix(bg, card, 0.45);
            v.code.text_color = Some(lighten(self.text, 0.05));
            v.hyperlink_color = accent;
            v.warn_fg_color = self.warn;
            v.error_fg_color = self.error;
            v.selection.bg_fill = with_alpha(accent, 0.34);
            v.selection.stroke = Stroke::new(1.0, accent);
            v.button_frame = true;
            v.collapsing_header_frame = false;
            v.indent_has_left_vline = false;
            v.slider_trailing_fill = true;
            v.interact_cursor = Some(CursorIcon::PointingHand);
            v.weak_text_color = Some(self.muted);
            v.disabled_alpha = 0.42;

            let radius = CornerRadius::same(12);
            // Non-interactive text / containers.
            v.widgets.noninteractive.bg_fill = card;
            v.widgets.noninteractive.weak_bg_fill = card;
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.text);
            v.widgets.noninteractive.corner_radius = radius;

            // Resting buttons and inputs.
            v.widgets.inactive.bg_fill = card_hi;
            v.widgets.inactive.weak_bg_fill = mix(card, bg, 0.35);
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, border);
            v.widgets.inactive.fg_stroke = Stroke::new(1.0, self.text);
            v.widgets.inactive.corner_radius = radius;

            // Hovered.
            v.widgets.hovered.bg_fill = mix(card_hi, accent, 0.16);
            v.widgets.hovered.weak_bg_fill = mix(card, accent, 0.12);
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, border_hi);
            v.widgets.hovered.fg_stroke = Stroke::new(1.0, lighten(self.text, 0.06));
            v.widgets.hovered.corner_radius = radius;
            v.widgets.hovered.expansion = 0.0;

            // Pressed / focused.
            v.widgets.active.bg_fill = accent_soft;
            v.widgets.active.weak_bg_fill = accent_soft;
            v.widgets.active.bg_stroke = Stroke::new(1.0, accent);
            v.widgets.active.fg_stroke = Stroke::new(1.2, lighten(accent, 0.55));
            v.widgets.active.corner_radius = radius;

            // Open combo boxes.
            v.widgets.open.bg_fill = mix(card_hi, accent, 0.10);
            v.widgets.open.weak_bg_fill = mix(card_hi, accent, 0.10);
            v.widgets.open.bg_stroke = Stroke::new(1.0, accent);
            v.widgets.open.fg_stroke = Stroke::new(1.0, self.text);
            v.widgets.open.corner_radius = radius;

            style.visuals = v;
            style.spacing.item_spacing = egui::vec2(10.0, 10.0);
            style.spacing.button_padding = egui::vec2(14.0, 8.0);
            style.spacing.interact_size = egui::vec2(36.0, 30.0);
            style.spacing.indent = 18.0;
            style.spacing.scroll.floating = false;
            style.spacing.scroll.bar_width = 6.0;
            style.spacing.scroll.floating_width = 6.0;
            style.spacing.scroll.bar_inner_margin = 2.0;
            style.spacing.scroll.bar_outer_margin = 4.0;
            style.spacing.menu_margin = Margin::same(10);
            style.spacing.window_margin = Margin::same(16);
            style.spacing.combo_width = 190.0;
            style.spacing.text_edit_width = 220.0;
            style.spacing.slider_width = 180.0;
            style.animation_time = 0.14;

            style
                .text_styles
                .insert(TextStyle::Body, FontId::new(14.5, FontFamily::Proportional));
            style.text_styles.insert(
                TextStyle::Button,
                FontId::new(14.0, FontFamily::Proportional),
            );
            style.text_styles.insert(
                TextStyle::Small,
                FontId::new(11.5, FontFamily::Proportional),
            );
            style.text_styles.insert(
                TextStyle::Heading,
                FontId::new(24.0, FontFamily::Proportional),
            );
            style.text_styles.insert(
                TextStyle::Monospace,
                FontId::new(13.0, FontFamily::Monospace),
            );
        });
    }
}

/// A convenience frame for cards: rounded, softly bordered, slightly lighter
/// than the background. `inner` is the padding in points.
pub fn card_frame(theme: &Theme, inner: i8) -> egui::Frame {
    egui::Frame::new()
        .fill(theme.card)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::same(inner.max(12)))
}

/// A frame for nested / inset blocks (monospace details, code, diffs).
pub fn inset_frame(theme: &Theme) -> egui::Frame {
    egui::Frame::new()
        .fill(mix(theme.bg, theme.card, 0.4))
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(12))
}
