//! Theme system for Wisp UI, including solid & linear-gradient icon fills.
//!
//! Designed so today's default (`UiThemePreset::Obsidian`) preserves Wisp's crisp
//! high-contrast Obsidian Grid look pixel-for-pixel, while exposing semantic
//! [`IconFill`] tokens (`Solid` or `Gradient`) that future theme presets and
//! Rune Icons gradient experiments can override without touching widget code.

use egui::{Color32, Context, Id};
use replay_core::UiThemePreset;

/// Shared Obsidian Grid 2.0 palette tokens used across all `replay-ui` views.
#[allow(dead_code)]
pub(crate) mod palette {
    use egui::{Color32, Rect, pos2};

    pub(crate) const BG_OBSIDIAN: Color32 = Color32::from_rgb(9, 9, 11);
    pub(crate) const BG_SURFACE: Color32 = Color32::from_rgb(14, 14, 19);
    pub(crate) const BG_CELL: Color32 = Color32::from_rgb(20, 20, 28);
    pub(crate) const BG_CELL_HOVER: Color32 = Color32::from_rgb(29, 29, 40);
    pub(crate) const BORDER_GRID: Color32 = Color32::from_rgb(34, 34, 46);
    pub(crate) const DOT_GRID: Color32 = Color32::from_rgb(25, 25, 34);

    pub(crate) const TEXT_WHITE: Color32 = Color32::from_rgb(248, 248, 250);
    pub(crate) const TEXT_SECONDARY: Color32 = Color32::from_rgb(180, 180, 196);
    pub(crate) const TEXT_LABEL: Color32 = Color32::from_rgb(126, 126, 146);

    pub(crate) const INDIGO_SOLID: Color32 = Color32::from_rgb(79, 70, 229);
    pub(crate) const INDIGO_SOLID_HOVER: Color32 = Color32::from_rgb(99, 102, 241);
    pub(crate) const INDIGO_BORDER: Color32 = Color32::from_rgb(112, 116, 255);
    pub(crate) const INDIGO_TINT: Color32 = Color32::from_rgb(28, 27, 68);

    pub(crate) const EMERALD: Color32 = Color32::from_rgb(52, 211, 153);
    pub(crate) const EMERALD_BORDER: Color32 = Color32::from_rgb(34, 197, 94);
    pub(crate) const EMERALD_BG: Color32 = Color32::from_rgb(12, 46, 28);

    pub(crate) const AMBER: Color32 = Color32::from_rgb(251, 191, 36);
    pub(crate) const AMBER_BORDER: Color32 = Color32::from_rgb(217, 119, 6);
    pub(crate) const AMBER_BG: Color32 = Color32::from_rgb(52, 34, 8);

    pub(crate) const CYAN: Color32 = Color32::from_rgb(56, 189, 248);
    pub(crate) const CYAN_BORDER: Color32 = Color32::from_rgb(14, 165, 233);
    pub(crate) const CYAN_BG: Color32 = Color32::from_rgb(12, 40, 56);

    pub(crate) const BLURPLE: Color32 = Color32::from_rgb(165, 174, 255);
    pub(crate) const BLURPLE_BORDER: Color32 = Color32::from_rgb(88, 101, 242);
    pub(crate) const BLURPLE_BG: Color32 = Color32::from_rgb(30, 34, 78);

    pub(crate) const VIOLET: Color32 = Color32::from_rgb(192, 132, 252);
    pub(crate) const RED: Color32 = Color32::from_rgb(248, 113, 113);
    pub(crate) const CRIMSON: Color32 = Color32::from_rgb(252, 165, 165);
    pub(crate) const CRIMSON_BORDER: Color32 = Color32::from_rgb(220, 38, 38);
    pub(crate) const CRIMSON_BG: Color32 = Color32::from_rgb(54, 16, 22);

    pub(crate) const UV_FULL: Rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
}

/// Direction of a 2-stop linear gradient painted across an icon quad via
/// per-vertex `egui::Mesh` colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum GradientDirection {
    /// Top-left (`start`) to bottom-right (`end`) — classic Rune Icons gradient look.
    #[default]
    Diagonal,
}

/// Two-stop linear gradient for monochrome alpha-mask icons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IconGradient {
    pub start: Color32,
    pub end: Color32,
    pub direction: GradientDirection,
}

impl IconGradient {
    pub const fn new(start: Color32, end: Color32, direction: GradientDirection) -> Self {
        Self {
            start,
            end,
            direction,
        }
    }

    pub const fn diagonal(start: Color32, end: Color32) -> Self {
        Self::new(start, end, GradientDirection::Diagonal)
    }

    /// Return the 4 quad corner colors `[top_left, top_right, bottom_right, bottom_left]`.
    pub fn corner_colors(&self) -> [Color32; 4] {
        match self.direction {
            GradientDirection::Diagonal => {
                let mid = lerp_color32(self.start, self.end, 0.5);
                [self.start, mid, self.end, mid]
            }
        }
    }

    /// Scale alpha of both stops by `factor` (e.g. disabled / dimmed states).
    pub fn with_alpha_mul(self, factor: f32) -> Self {
        Self {
            start: mul_alpha(self.start, factor),
            end: mul_alpha(self.end, factor),
            direction: self.direction,
        }
    }
}

/// Fill style applied when painting a [`crate::icons::WispIcon`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconFill {
    /// Uniform monochrome tint.
    Solid(Color32),
    /// Per-vertex linear gradient across the icon bounds.
    Gradient(IconGradient),
}

impl IconFill {
    pub const fn solid(color: Color32) -> Self {
        Self::Solid(color)
    }

    pub const fn diagonal(start: Color32, end: Color32) -> Self {
        Self::Gradient(IconGradient::diagonal(start, end))
    }

    /// Multiply alpha for disabled or subdued states while keeping gradients intact.
    pub fn with_alpha_mul(self, factor: f32) -> Self {
        match self {
            Self::Solid(c) => Self::Solid(mul_alpha(c, factor)),
            Self::Gradient(g) => Self::Gradient(g.with_alpha_mul(factor)),
        }
    }
}

impl From<Color32> for IconFill {
    fn from(color: Color32) -> Self {
        Self::Solid(color)
    }
}

impl From<IconGradient> for IconFill {
    fn from(gradient: IconGradient) -> Self {
        Self::Gradient(gradient)
    }
}

/// Semantic UI palette + icon fill tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiTheme {
    pub id: UiThemePreset,
    // Surfaces & borders
    pub bg_base: Color32,
    pub bg_panel: Color32,
    pub bg_surface: Color32,
    pub bg_hover: Color32,
    pub border_grid: Color32,
    pub border_active: Color32,
    // Text
    pub text_white: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_label: Color32,
    // Semantic icon fills (solid or linear gradient)
    pub icon_default: IconFill,
    pub icon_muted: IconFill,
    pub icon_accent: IconFill,
    pub icon_on_accent: IconFill,
    pub icon_success: IconFill,
    pub icon_warning: IconFill,
    pub icon_danger: IconFill,
    pub icon_kill: IconFill,
    pub icon_headshot: IconFill,
}

impl UiTheme {
    /// Resolve a persisted [`UiThemePreset`] into its [`UiTheme`].
    pub const fn from_preset(preset: UiThemePreset) -> Self {
        match preset {
            UiThemePreset::Obsidian => Self::obsidian(),
            UiThemePreset::ObsidianPrism => Self::obsidian_prism(),
        }
    }

    /// Default Wisp Obsidian Grid theme (crisp solid monochrome icons).
    pub const fn obsidian() -> Self {
        Self {
            id: UiThemePreset::Obsidian,
            bg_base: Color32::from_rgb(0x0A, 0x0A, 0x0C),
            bg_panel: Color32::from_rgb(0x11, 0x11, 0x15),
            bg_surface: Color32::from_rgb(0x18, 0x18, 0x1E),
            bg_hover: Color32::from_rgb(0x21, 0x21, 0x29),
            border_grid: Color32::from_rgb(0x26, 0x26, 0x31),
            border_active: Color32::from_rgb(0x3B, 0x3B, 0x4E),
            text_white: Color32::from_rgb(0xF8, 0xFA, 0xFC),
            text_primary: Color32::from_rgb(0xE2, 0xE8, 0xF0),
            text_secondary: Color32::from_rgb(0x94, 0xA3, 0xB8),
            text_label: Color32::from_rgb(0x64, 0x74, 0x8B),
            icon_default: IconFill::solid(Color32::from_rgb(0xE2, 0xE8, 0xF0)),
            icon_muted: IconFill::solid(Color32::from_rgb(0x94, 0xA3, 0xB8)),
            icon_accent: IconFill::solid(Color32::from_rgb(0x81, 0x8C, 0xF8)),
            icon_on_accent: IconFill::solid(Color32::from_rgb(0xF8, 0xFA, 0xFC)),
            icon_success: IconFill::solid(Color32::from_rgb(0x10, 0xB9, 0x81)),
            icon_warning: IconFill::solid(Color32::from_rgb(0xF5, 0x9E, 0x0B)),
            icon_danger: IconFill::solid(Color32::from_rgb(0xF4, 0x3F, 0x5E)),
            icon_kill: IconFill::solid(Color32::from_rgb(0x10, 0xB9, 0x81)),
            icon_headshot: IconFill::solid(Color32::from_rgb(0x34, 0xD3, 0x99)),
        }
    }

    /// Experimental gradient-icon preset built for future theme customization.
    /// Keeps the Obsidian Grid dark surfaces while applying Rune Icons linear
    /// gradients to accent, status, and combat timeline icons.
    pub const fn obsidian_prism() -> Self {
        Self {
            id: UiThemePreset::ObsidianPrism,
            icon_accent: IconFill::diagonal(
                Color32::from_rgb(0x81, 0x8C, 0xF8),
                Color32::from_rgb(0x22, 0xD3, 0xEE),
            ),
            icon_success: IconFill::diagonal(
                Color32::from_rgb(0x34, 0xD3, 0x99),
                Color32::from_rgb(0x22, 0xD3, 0xEE),
            ),
            icon_warning: IconFill::diagonal(
                Color32::from_rgb(0xFB, 0xBF, 0x24),
                Color32::from_rgb(0xF9, 0x73, 0x16),
            ),
            icon_danger: IconFill::diagonal(
                Color32::from_rgb(0xFB, 0x71, 0x85),
                Color32::from_rgb(0xF9, 0x73, 0x16),
            ),
            icon_kill: IconFill::diagonal(
                Color32::from_rgb(0x10, 0xB9, 0x81),
                Color32::from_rgb(0x38, 0xBD, 0xF8),
            ),
            icon_headshot: IconFill::diagonal(
                Color32::from_rgb(0x34, 0xD3, 0x99),
                Color32::from_rgb(0x22, 0xD3, 0xEE),
            ),
            ..Self::obsidian()
        }
    }
}

fn theme_storage_id() -> Id {
    Id::new("wisp_active_ui_theme")
}

/// Read the active [`UiTheme`] stored on the `egui::Context` (defaults to [`UiTheme::obsidian`]).
pub fn active_theme(ctx: &Context) -> UiTheme {
    ctx.data(|d| d.get_temp::<UiTheme>(theme_storage_id()))
        .unwrap_or_else(UiTheme::obsidian)
}

/// Set the active [`UiTheme`] on the `egui::Context` for all widgets & icons.
pub fn set_active_theme(ctx: &Context, theme: UiTheme) {
    ctx.data_mut(|d| d.insert_temp(theme_storage_id(), theme));
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    let v = f32::from(a) + (f32::from(b) - f32::from(a)) * t.clamp(0.0, 1.0);
    v.round().clamp(0.0, 255.0) as u8
}

pub(crate) fn lerp_color32(a: Color32, b: Color32, t: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        lerp_u8(a.r(), b.r(), t),
        lerp_u8(a.g(), b.g(), t),
        lerp_u8(a.b(), b.b(), t),
        lerp_u8(a.a(), b.a(), t),
    )
}

fn mul_alpha(c: Color32, factor: f32) -> Color32 {
    let a = (f32::from(c.a()) * factor.clamp(0.0, 1.0)).round() as u8;
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gradient_corners_and_alpha_scaling_work() {
        let g = IconGradient::diagonal(
            Color32::from_rgb(0, 100, 200),
            Color32::from_rgb(100, 200, 100),
        );
        let [tl, tr, br, bl] = g.corner_colors();
        assert_eq!(tl, g.start);
        assert_eq!(br, g.end);
        assert_eq!(tr, bl);
        assert_eq!(tr, Color32::from_rgb(50, 150, 150));

        let dim = IconFill::Gradient(g).with_alpha_mul(0.5);
        match dim {
            IconFill::Gradient(dg) => {
                assert_eq!(dg.start.a(), 128);
                assert_eq!(dg.end.a(), 128);
            }
            IconFill::Solid(_) => panic!("expected gradient"),
        }
    }
}
