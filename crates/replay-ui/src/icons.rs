//! Unified Rune Icons + stroke-matched custom icon renderer for Wisp.
//!
//! All 53 icons (50 official Rune Icons + 3 custom stroke-matched icons:
//! `Skull`, `Crosshair`, `Maximize`) share a single pre-baked 8-bit grayscale
//! alpha-mask sprite atlas (`assets/runeicons_atlas.png`, ~12 KB, 0 runtime SVG
//! parsing cost, 1 GPU texture).
//!
//! Because the atlas stores a pure monochrome alpha mask, any icon can be tinted
//! with either a solid [`Color32`] OR a 2-stop [`crate::theme::IconGradient`] via
//! per-vertex `egui::Mesh` colors with zero extra shaders or draw-call bloat.
//!
//! ## Attribution
//! Rune Icons (`https://www.runeicons.com/`, `https://github.com/Runeicons/runeicons`)
//! are licensed under the Apache License, Version 2.0.

use crate::theme::{IconFill, active_theme};
use egui::{
    Align2, Color32, ColorImage, Context, CornerRadius, FontId, Id, Mesh, Painter, Pos2, Rect,
    Response, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, Vec2, epaint::Vertex,
    pos2, vec2,
};

const ATLAS_PNG_BYTES: &[u8] = include_bytes!("../assets/runeicons_atlas.png");

const ATLAS_COLS: u32 = 8;
const ATLAS_ROWS: u32 = 7;
const CELL_INNER: u32 = 48;
const CELL_PAD: u32 = 2;
const CELL_STRIDE: u32 = CELL_INNER + 2 * CELL_PAD; // 52 px
const ATLAS_W: u32 = ATLAS_COLS * CELL_STRIDE; // 416 px
const ATLAS_H: u32 = ATLAS_ROWS * CELL_STRIDE; // 364 px
const GAME_ATLAS_PNG_BYTES: &[u8] = include_bytes!("../assets/game_logo_atlas.png");
const GAME_ATLAS_COLS: u32 = 8;
const GAME_ATLAS_CELL: u32 = 64;

/// Every icon baked into `assets/runeicons_atlas.png`.
///
/// Order MUST stay 1:1 with `ICON_MANIFEST` in `_tools/bake_icons.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum WispIcon {
    // Row 0: Playback & Media
    Play = 0,
    PlayFilled = 1,
    Pause = 2,
    StepBack = 3,
    StepForward = 4,
    VolumeHigh = 5,
    VolumeOff = 6,
    Mic = 7,
    // Row 1: Audio, Trimming, Favourites, Bookmarks
    MicOff = 8,
    Scissors = 9,
    Star = 10,
    StarFilled = 11,
    Bookmark = 12,
    BookmarkFilled = 13,
    Folder = 14,
    FolderOpen = 15,
    // Row 2: Actions, Folders, Window Controls
    FolderPlus = 16,
    Trash = 17,
    Refresh = 18,
    ExternalLink = 19,
    Check = 20,
    ChevronRight = 21,
    ChevronDown = 22,
    Close = 23,
    // Row 3: Window, Status, HUD, Combat Timeline Markers
    Minimize = 24,
    Maximize = 25,
    Restore = 26,
    AlertTriangle = 27,
    GripVertical = 28,
    Skull = 29,
    Crosshair = 30,
    CircleX = 31,
    // Row 4: Combat & Sidebar Primary/Library Nav
    Zap = 32,
    CircleDot = 33,
    House = 34,
    Library = 35,
    Settings = 36,
    Film = 37,
    Image = 38,
    Camera = 39,
    // Row 5: Sidebar Sub-Nav & Settings
    Activity = 40,
    Cloud = 41,
    Clapperboard = 42,
    Sliders = 43,
    Terminal = 44,
    Sparkles = 45,
    Archive = 46,
    Monitor = 47,
    // Row 6: Diagnostics, Add, Games, Time, Save
    ShieldCheck = 48,
    Plus = 49,
    Video = 50,
    Clock = 51,
    Save = 52,
}

impl WispIcon {
    /// Complete slice of all icons for exhaustive tests.
    pub const ALL: &'static [Self] = &[
        Self::Play,
        Self::PlayFilled,
        Self::Pause,
        Self::StepBack,
        Self::StepForward,
        Self::VolumeHigh,
        Self::VolumeOff,
        Self::Mic,
        Self::MicOff,
        Self::Scissors,
        Self::Star,
        Self::StarFilled,
        Self::Bookmark,
        Self::BookmarkFilled,
        Self::Folder,
        Self::FolderOpen,
        Self::FolderPlus,
        Self::Trash,
        Self::Refresh,
        Self::ExternalLink,
        Self::Check,
        Self::ChevronRight,
        Self::ChevronDown,
        Self::Close,
        Self::Minimize,
        Self::Maximize,
        Self::Restore,
        Self::AlertTriangle,
        Self::GripVertical,
        Self::Skull,
        Self::Crosshair,
        Self::CircleX,
        Self::Zap,
        Self::CircleDot,
        Self::House,
        Self::Library,
        Self::Settings,
        Self::Film,
        Self::Image,
        Self::Camera,
        Self::Activity,
        Self::Cloud,
        Self::Clapperboard,
        Self::Sliders,
        Self::Terminal,
        Self::Sparkles,
        Self::Archive,
        Self::Monitor,
        Self::ShieldCheck,
        Self::Plus,
        Self::Video,
        Self::Clock,
        Self::Save,
    ];

    /// Normalized UV rectangle in the sprite atlas, strictly inset past the 2px safety gutter.
    pub fn uv(self) -> Rect {
        let idx = self as u32;
        let col = idx % ATLAS_COLS;
        let row = idx / ATLAS_COLS;
        let x0 = (col * CELL_STRIDE + CELL_PAD) as f32 / ATLAS_W as f32;
        let y0 = (row * CELL_STRIDE + CELL_PAD) as f32 / ATLAS_H as f32;
        let x1 = (col * CELL_STRIDE + CELL_PAD + CELL_INNER) as f32 / ATLAS_W as f32;
        let y1 = (row * CELL_STRIDE + CELL_PAD + CELL_INNER) as f32 / ATLAS_H as f32;
        Rect::from_min_max(pos2(x0, y0), pos2(x1, y1))
    }
}

fn decode_atlas_image() -> ColorImage {
    let decoder = png::Decoder::new(std::io::Cursor::new(ATLAS_PNG_BYTES));
    let mut reader = decoder
        .read_info()
        .expect("embedded runeicons_atlas.png must have a valid PNG header");
    let mut buf = vec![
        0u8;
        reader
            .output_buffer_size()
            .expect("atlas PNG output buffer size must fit in usize")
    ];
    let info = reader
        .next_frame(&mut buf)
        .expect("embedded runeicons_atlas.png must decode cleanly");
    assert_eq!(info.width, ATLAS_W, "atlas width mismatch");
    assert_eq!(info.height, ATLAS_H, "atlas height mismatch");

    let px_count = (info.width * info.height) as usize;
    let mut rgba = Vec::with_capacity(px_count * 4);
    match info.color_type {
        png::ColorType::Grayscale => {
            for &a in &buf[..px_count] {
                rgba.extend_from_slice(&[255, 255, 255, a]);
            }
        }
        png::ColorType::Rgba => {
            rgba.extend_from_slice(&buf[..px_count * 4]);
        }
        other => panic!("unexpected atlas PNG color type: {other:?}"),
    }
    ColorImage::from_rgba_unmultiplied([info.width as usize, info.height as usize], &rgba)
}

fn atlas_texture(ctx: &Context) -> TextureHandle {
    let id = Id::new("wisp_runeicons_atlas_tex");
    if let Some(handle) = ctx.data(|d| d.get_temp::<TextureHandle>(id)) {
        return handle;
    }
    let img = decode_atlas_image();
    let handle = ctx.load_texture("wisp_runeicons_atlas", img, TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, handle.clone()));
    handle
}

/// Paint a [`WispIcon`] inside `rect` using either a solid [`Color32`] or a
/// 2-stop linear [`crate::theme::IconGradient`].
pub fn paint_icon(
    painter: &Painter,
    ctx: &Context,
    rect: Rect,
    icon: WispIcon,
    fill: impl Into<IconFill>,
) {
    let tex = atlas_texture(ctx);
    let uv = icon.uv();
    match fill.into() {
        IconFill::Solid(color) => {
            painter.image(tex.id(), rect, uv, color);
        }
        IconFill::Gradient(grad) => {
            let [tl, tr, br, bl] = grad.corner_colors();
            let mut mesh = Mesh::with_texture(tex.id());
            mesh.vertices.push(Vertex {
                pos: rect.left_top(),
                uv: uv.left_top(),
                color: tl,
            });
            mesh.vertices.push(Vertex {
                pos: rect.right_top(),
                uv: uv.right_top(),
                color: tr,
            });
            mesh.vertices.push(Vertex {
                pos: rect.right_bottom(),
                uv: uv.right_bottom(),
                color: br,
            });
            mesh.vertices.push(Vertex {
                pos: rect.left_bottom(),
                uv: uv.left_bottom(),
                color: bl,
            });
            mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
            painter.add(egui::Shape::mesh(mesh));
        }
    }
}

/// Paint a [`WispIcon`] centered at `center` with square side length `size`.
pub fn paint_icon_centered(
    painter: &Painter,
    ctx: &Context,
    center: Pos2,
    size: f32,
    icon: WispIcon,
    fill: impl Into<IconFill>,
) {
    paint_icon(
        painter,
        ctx,
        Rect::from_center_size(center, vec2(size, size)),
        icon,
        fill,
    );
}

fn decode_game_atlas_image() -> ColorImage {
    let decoder = png::Decoder::new(std::io::Cursor::new(GAME_ATLAS_PNG_BYTES));
    let mut reader = decoder
        .read_info()
        .expect("embedded game_logo_atlas.png must have a valid PNG header");
    let mut buf = vec![
        0_u8;
        reader
            .output_buffer_size()
            .expect("game logo atlas output buffer must fit in usize")
    ];
    let info = reader
        .next_frame(&mut buf)
        .expect("embedded game_logo_atlas.png must decode cleanly");
    assert_eq!(info.width, GAME_ATLAS_COLS * GAME_ATLAS_CELL);
    assert_eq!(info.height, 5 * GAME_ATLAS_CELL);
    ColorImage::from_rgba_unmultiplied(
        [info.width as usize, info.height as usize],
        &buf[..info.buffer_size()],
    )
}

fn game_atlas_texture(ctx: &Context) -> TextureHandle {
    let id = Id::new("wisp_game_logo_atlas_tex");
    if let Some(handle) = ctx.data(|d| d.get_temp::<TextureHandle>(id)) {
        return handle;
    }
    let handle = ctx.load_texture(
        "wisp_game_logo_atlas",
        decode_game_atlas_image(),
        TextureOptions::LINEAR,
    );
    ctx.data_mut(|d| d.insert_temp(id, handle.clone()));
    handle
}

fn game_icon_slot(game: &str) -> Option<u32> {
    match game.to_ascii_lowercase().as_str() {
        "valorant" => Some(0),
        "cs2" => Some(1),
        "cs:go" => Some(2),
        "apex legends" => Some(3),
        "minecraft" => Some(4),
        "fortnite" => Some(5),
        "overwatch 2" => Some(6),
        "league of legends" => Some(7),
        "dota 2" => Some(8),
        "call of duty" => Some(9),
        "rainbow six siege" => Some(10),
        "pubg: battlegrounds" => Some(11),
        "rocket league" => Some(12),
        "destiny 2" => Some(13),
        "deadlock" => Some(14),
        "elden ring" => Some(15),
        "grand theft auto v" => Some(16),
        "roblox" => Some(17),
        "rust" => Some(18),
        "terraria" => Some(19),
        "among us" => Some(20),
        "helldivers 2" => Some(21),
        "the finals" => Some(22),
        "warframe" => Some(23),
        "escape from tarkov" => Some(24),
        "dayz" => Some(25),
        "arma 3" => Some(26),
        "genshin impact" => Some(27),
        "honkai: star rail" => Some(28),
        "zenless zone zero" => Some(29),
        "baldur's gate 3" => Some(30),
        "path of exile" => Some(31),
        "diablo iv" => Some(32),
        _ => None,
    }
}

/// Paint an embedded game logo. Unknown or newly added games use the existing semantic game
/// glyph, so the library never falls back to a text abbreviation.
pub fn paint_game_icon(painter: &Painter, ctx: &Context, rect: Rect, game: &str) {
    if let Some(slot) = game_icon_slot(game) {
        let texture = game_atlas_texture(ctx);
        let col = slot % GAME_ATLAS_COLS;
        let row = slot / GAME_ATLAS_COLS;
        let atlas_w = (GAME_ATLAS_COLS * GAME_ATLAS_CELL) as f32;
        let atlas_h = (5 * GAME_ATLAS_CELL) as f32;
        let uv = Rect::from_min_max(
            pos2(
                col as f32 * GAME_ATLAS_CELL as f32 / atlas_w,
                row as f32 * GAME_ATLAS_CELL as f32 / atlas_h,
            ),
            pos2(
                (col + 1) as f32 * GAME_ATLAS_CELL as f32 / atlas_w,
                (row + 1) as f32 * GAME_ATLAS_CELL as f32 / atlas_h,
            ),
        );
        painter.image(texture.id(), rect, uv, Color32::WHITE);
        return;
    }
    paint_icon(
        painter,
        ctx,
        rect,
        WispIcon::Video,
        Color32::from_rgb(148, 163, 184),
    );
}

/// Allocate and paint a non-interactive icon widget of size `size x size`.
pub fn icon_widget(ui: &mut Ui, icon: WispIcon, size: f32, fill: impl Into<IconFill>) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    if ui.is_rect_visible(rect) {
        paint_icon(ui.painter(), ui.ctx(), rect, icon, fill);
    }
    resp
}

/// Compact square/rectangular icon-only button matching Obsidian Grid styling.
pub fn icon_only_button(
    ui: &mut Ui,
    icon: WispIcon,
    icon_size: f32,
    icon_fill: impl Into<IconFill>,
    active: bool,
    min_size: Vec2,
) -> Response {
    let theme = active_theme(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(min_size, Sense::click());
    let enabled = ui.is_enabled();
    let fill_bg = if active {
        Color32::from_rgb(0x1E, 0x1B, 0x4B)
    } else if enabled && resp.hovered() {
        theme.bg_hover
    } else {
        theme.bg_surface
    };
    let border = if active {
        Color32::from_rgb(0x4F, 0x46, 0xE5)
    } else if enabled && resp.hovered() {
        theme.border_active
    } else {
        theme.border_grid
    };
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(2), fill_bg);
        p.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, border),
            StrokeKind::Inside,
        );
        let tint: IconFill = icon_fill.into();
        let tint = if enabled {
            tint
        } else {
            tint.with_alpha_mul(0.35)
        };
        paint_icon_centered(p, ui.ctx(), rect.center(), icon_size, icon, tint);
    }
    resp
}

/// Crisp Obsidian Grid button with a left-aligned Rune Icon + monospace label.
#[allow(clippy::too_many_arguments)]
pub fn icon_button_styled(
    ui: &mut Ui,
    icon: WispIcon,
    icon_size: f32,
    label: &str,
    font_size: f32,
    icon_fill: impl Into<IconFill>,
    text_color: Color32,
    bg_fill: Color32,
    bg_hover: Color32,
    border: Color32,
    border_hover: Color32,
    min_size: Vec2,
) -> Response {
    let font = FontId::monospace(font_size);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, text_color);
    let gap = if label.is_empty() { 0.0 } else { 5.0 };
    let pad_x = 8.0;
    let content_w = icon_size + gap + galley.size().x;
    let w = min_size.x.max(content_w + pad_x * 2.0);
    let h = min_size.y.max(icon_size + 6.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let enabled = ui.is_enabled();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = enabled && resp.hovered();
        p.rect_filled(
            rect,
            CornerRadius::same(2),
            if hovered { bg_hover } else { bg_fill },
        );
        p.rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(1.0_f32, if hovered { border_hover } else { border }),
            StrokeKind::Inside,
        );
        let start_x = rect.center().x - content_w * 0.5;
        let icon_center = pos2(start_x + icon_size * 0.5, rect.center().y);
        let tint: IconFill = icon_fill.into();
        let tint = if enabled {
            tint
        } else {
            tint.with_alpha_mul(0.35)
        };
        paint_icon_centered(p, ui.ctx(), icon_center, icon_size, icon, tint);
        if !label.is_empty() {
            let text_pos = pos2(start_x + icon_size + gap, rect.center().y);
            let tc = if enabled {
                text_color
            } else {
                Color32::from_rgba_unmultiplied(
                    text_color.r(),
                    text_color.g(),
                    text_color.b(),
                    (f32::from(text_color.a()) * 0.35) as u8,
                )
            };
            p.text(
                text_pos,
                Align2::LEFT_CENTER,
                label,
                FontId::monospace(font_size),
                tc,
            );
        }
    }
    resp
}

/// Standard Obsidian sharp button with Rune Icon + monospace text.
pub fn icon_sharp_button(
    ui: &mut Ui,
    icon: WispIcon,
    label: &str,
    active: bool,
    min_size: Vec2,
) -> Response {
    let theme = active_theme(ui.ctx());
    let (bg, bg_h, bd, bd_h, txt, ic) = if active {
        (
            Color32::from_rgb(0x1E, 0x1B, 0x4B),
            Color32::from_rgb(0x28, 0x24, 0x62),
            Color32::from_rgb(0x4F, 0x46, 0xE5),
            Color32::from_rgb(0x63, 0x66, 0xF1),
            theme.text_white,
            theme.icon_accent,
        )
    } else {
        (
            theme.bg_surface,
            theme.bg_hover,
            theme.border_grid,
            theme.border_active,
            theme.text_primary,
            theme.icon_default,
        )
    };
    icon_button_styled(
        ui, icon, 12.5, label, 10.0, ic, txt, bg, bg_h, bd, bd_h, min_size,
    )
}

/// Primary Indigo CTA button with Rune Icon + crisp white label.
pub fn icon_primary_button(ui: &mut Ui, icon: WispIcon, label: &str, min_size: Vec2) -> Response {
    let theme = active_theme(ui.ctx());
    icon_button_styled(
        ui,
        icon,
        12.5,
        label,
        10.5,
        theme.icon_on_accent,
        theme.text_white,
        Color32::from_rgb(0x4F, 0x46, 0xE5),
        Color32::from_rgb(0x63, 0x66, 0xF1),
        Color32::from_rgb(0x63, 0x66, 0xF1),
        Color32::from_rgb(0x81, 0x8C, 0xF8),
        min_size,
    )
}

/// Tinted semantic action button (e.g. Emerald Trim/Save, Amber Star, Crimson Delete).
#[allow(clippy::too_many_arguments)]
pub fn icon_tinted_button(
    ui: &mut Ui,
    icon: WispIcon,
    label: &str,
    icon_fill: impl Into<IconFill>,
    text_color: Color32,
    bg_fill: Color32,
    border: Color32,
    min_size: Vec2,
) -> Response {
    let bg_hover = Color32::from_rgb(
        bg_fill.r().saturating_add(14),
        bg_fill.g().saturating_add(14),
        bg_fill.b().saturating_add(18),
    );
    let bd_hover = Color32::from_rgb(
        border.r().saturating_add(24),
        border.g().saturating_add(24),
        border.b().saturating_add(24),
    );
    icon_button_styled(
        ui, icon, 12.5, label, 10.0, icon_fill, text_color, bg_fill, bg_hover, border, bd_hover,
        min_size,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_atlas_decodes_and_every_icon_has_clean_alpha_and_gutter() {
        let img = decode_atlas_image();
        assert_eq!(img.size, [ATLAS_W as usize, ATLAS_H as usize]);

        for &icon in WispIcon::ALL {
            let uv = icon.uv();
            assert!(uv.min.x >= 0.0 && uv.min.y >= 0.0);
            assert!(uv.max.x <= 1.0 && uv.max.y <= 1.0);
            assert!(uv.max.x > uv.min.x && uv.max.y > uv.min.y);

            let idx = icon as u32;
            let col = idx % ATLAS_COLS;
            let row = idx / ATLAS_COLS;
            let cx0 = col * CELL_STRIDE;
            let cy0 = row * CELL_STRIDE;

            // Inner 48x48 must have substantial visible alpha
            let mut lit = 0usize;
            for y in (cy0 + CELL_PAD)..(cy0 + CELL_PAD + CELL_INNER) {
                for x in (cx0 + CELL_PAD)..(cx0 + CELL_PAD + CELL_INNER) {
                    let px = img.pixels[(y * ATLAS_W + x) as usize];
                    if px.a() > 25 {
                        lit += 1;
                    }
                }
            }
            assert!(
                lit >= 25,
                "icon {icon:?} has unexpectedly few lit pixels ({lit})"
            );

            // Outer 1px border of cell must be completely transparent (zero neighbor bleed)
            for x in cx0..(cx0 + CELL_STRIDE) {
                assert_eq!(
                    img.pixels[(cy0 * ATLAS_W + x) as usize].a(),
                    0,
                    "top gutter non-zero for {icon:?}"
                );
                assert_eq!(
                    img.pixels[((cy0 + CELL_STRIDE - 1) * ATLAS_W + x) as usize].a(),
                    0,
                    "bottom gutter non-zero for {icon:?}"
                );
            }
            for y in cy0..(cy0 + CELL_STRIDE) {
                assert_eq!(
                    img.pixels[(y * ATLAS_W + cx0) as usize].a(),
                    0,
                    "left gutter non-zero for {icon:?}"
                );
                assert_eq!(
                    img.pixels[(y * ATLAS_W + cx0 + CELL_STRIDE - 1) as usize].a(),
                    0,
                    "right gutter non-zero for {icon:?}"
                );
            }
        }
    }

    #[test]
    fn embedded_game_logo_atlas_decodes_with_all_slots() {
        let img = decode_game_atlas_image();
        assert_eq!(
            img.size,
            [GAME_ATLAS_COLS as usize * GAME_ATLAS_CELL as usize, 320]
        );
        for slot in 0..33_u32 {
            let x0 = (slot % GAME_ATLAS_COLS) * GAME_ATLAS_CELL;
            let y0 = (slot / GAME_ATLAS_COLS) * GAME_ATLAS_CELL;
            let lit = (y0..y0 + GAME_ATLAS_CELL).any(|y| {
                (x0..x0 + GAME_ATLAS_CELL).any(|x| {
                    img.pixels[(y * GAME_ATLAS_COLS * GAME_ATLAS_CELL + x) as usize].a() > 0
                })
            });
            assert!(lit, "game logo slot {slot} is empty");
        }
    }
}
