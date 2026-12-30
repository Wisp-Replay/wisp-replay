//! Unified Rune Icons + stroke-matched custom icon renderer for Wisp.
//!
//! All 74 icons (71 official Rune Icons + 3 custom stroke-matched icons:
//! `Skull`, `Crosshair`, `Maximize`) share a single pre-baked 8-bit grayscale
//! alpha-mask sprite atlas (`assets/runeicons_atlas.png`, ~17 KB, 0 runtime SVG
//! parsing cost, 1 GPU texture).
//!
//! Because the atlas stores a pure monochrome alpha mask, any icon can be tinted
//! with either a solid [`Color32`] OR a 2-stop [`crate::theme::IconGradient`] via
//! per-vertex `egui::Mesh` colors with zero extra shaders or draw-call bloat.
//!
//! ## Attribution
//! Rune Icons (`https://www.runeicons.com/`, `https://github.com/Runeicons/runeicons`)
//! are licensed under the Apache License, Version 2.0.

use std::sync::{Mutex, OnceLock};

use crate::theme::{IconFill, active_theme};
use egui::{
    Align2, Color32, ColorImage, Context, CornerRadius, FontId, Id, Mesh, Painter, Pos2, Rect,
    Response, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, Vec2, epaint::Vertex,
    pos2, vec2,
};

const ATLAS_PNG_BYTES: &[u8] = include_bytes!("../assets/runeicons_atlas.png");
const WISP_LOGO_PNG_BYTES: &[u8] = include_bytes!("../assets/wisp_logo.png");

const ATLAS_COLS: u32 = 8;
const ATLAS_ROWS: u32 = 10;
const CELL_INNER: u32 = 48;
const CELL_PAD: u32 = 2;
const CELL_STRIDE: u32 = CELL_INNER + 2 * CELL_PAD; // 52 px
const ATLAS_W: u32 = ATLAS_COLS * CELL_STRIDE; // 416 px
const ATLAS_H: u32 = ATLAS_ROWS * CELL_STRIDE; // 520 px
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
    // Row 6: Diagnostics, Add, Games, Time, Save, Tray & Overlays
    ShieldCheck = 48,
    Plus = 49,
    Video = 50,
    Clock = 51,
    Save = 52,
    PanelTop = 53,
    Layers = 54,
    Lock = 55,
    // Row 7: System Tray Controls & Utility Actions
    CircleStop = 56,
    SquareStop = 57,
    History = 58,
    ChartLine = 59,
    FileText = 60,
    Download = 61,
    LogOut = 62,
    Package = 63,
    // Row 8: In-App Bug Report, Privacy & Inspection
    Flag = 64,
    Send = 65,
    Copy = 66,
    Paperclip = 67,
    MessageSquareText = 68,
    Fingerprint = 69,
    Braces = 70,
    ServerCog = 71,
    // Row 9: Feedback Alerts & Preview
    CircleAlert = 72,
    Eye = 73,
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
        Self::PanelTop,
        Self::Layers,
        Self::Lock,
        Self::CircleStop,
        Self::SquareStop,
        Self::History,
        Self::ChartLine,
        Self::FileText,
        Self::Download,
        Self::LogOut,
        Self::Package,
        Self::Flag,
        Self::Send,
        Self::Copy,
        Self::Paperclip,
        Self::MessageSquareText,
        Self::Fingerprint,
        Self::Braces,
        Self::ServerCog,
        Self::CircleAlert,
        Self::Eye,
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

/// High-contrast white primary action button matching Obsidian Grid sharp geometric controls.
pub fn icon_white_primary_button(
    ui: &mut Ui,
    icon: WispIcon,
    label: &str,
    min_size: Vec2,
) -> Response {
    icon_button_styled(
        ui,
        icon,
        12.5,
        label,
        10.5,
        Color32::from_rgb(0x07, 0x07, 0x0A),
        Color32::from_rgb(0x07, 0x07, 0x0A),
        Color32::from_rgb(0xF4, 0xF5, 0xF8),
        Color32::from_rgb(0xE2, 0xE6, 0xF0),
        Color32::from_rgb(0xF4, 0xF5, 0xF8),
        Color32::from_rgb(0xFF, 0xFF, 0xFF),
        min_size,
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

struct CachedAlphaAtlas {
    width: usize,
    alpha: Vec<u8>,
}

fn cached_alpha_atlas() -> &'static CachedAlphaAtlas {
    static CACHE: OnceLock<CachedAlphaAtlas> = OnceLock::new();
    CACHE.get_or_init(|| {
        let decoder = png::Decoder::new(std::io::Cursor::new(ATLAS_PNG_BYTES));
        let mut reader = decoder
            .read_info()
            .expect("embedded runeicons_atlas.png must have a valid PNG header");
        let mut buf = vec![
            0_u8;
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
        let alpha = match info.color_type {
            png::ColorType::Grayscale => buf[..px_count].to_vec(),
            png::ColorType::Rgba => buf[..px_count * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[3])
                .collect(),
            other => panic!("unexpected atlas PNG color type: {other:?}"),
        };
        CachedAlphaAtlas {
            width: info.width as usize,
            alpha,
        }
    })
}

struct CachedLogoRgba {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
}

fn cached_wisp_logo_rgba() -> &'static CachedLogoRgba {
    static CACHE: OnceLock<CachedLogoRgba> = OnceLock::new();
    CACHE.get_or_init(|| {
        let decoder = png::Decoder::new(std::io::Cursor::new(WISP_LOGO_PNG_BYTES));
        let mut reader = decoder
            .read_info()
            .expect("embedded wisp_logo.png must have a valid PNG header");
        let mut buf = vec![
            0_u8;
            reader
                .output_buffer_size()
                .expect("wisp_logo.png output buffer size must fit in usize")
        ];
        let info = reader
            .next_frame(&mut buf)
            .expect("embedded wisp_logo.png must decode cleanly");
        let px_count = (info.width * info.height) as usize;
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf[..px_count * 4].to_vec(),
            png::ColorType::Rgb => {
                let mut out = Vec::with_capacity(px_count * 4);
                for p in buf[..px_count * 3].as_chunks::<3>().0 {
                    out.extend_from_slice(&[p[0], p[1], p[2], 255]);
                }
                out
            }
            other => panic!("unexpected wisp_logo.png color type: {other:?}"),
        };
        CachedLogoRgba {
            width: info.width as usize,
            height: info.height as usize,
            rgba,
        }
    })
}

/// Maximum total pixel-buffer bytes retained by the software BGRA icon/logo sprite cache.
/// Kept strictly below 64 KiB (even including vector/entry metadata) while holding all active
/// Tray Menu sprites simultaneously across 100%, 150%, and 200% DPI monitors (~40 KiB total).
const MAX_SPRITE_CACHE_BYTES: usize = 56 * 1024;
/// Upper bound on cached square sprite dimensions (largest 200% DPI menu sprite is 40×40).
const MAX_CACHED_SPRITE_SIZE: usize = 64;

struct CachedIconMask {
    key: (WispIcon, u16),
    alpha: Box<[u8]>,
}

struct CachedLogoBitmap {
    size: u16,
    /// Premultiplied BGRA pixels `[pb, pg, pr, alpha]`, length `size * size * 4`.
    premul_bgra: Box<[u8]>,
}

#[derive(Default)]
struct SpriteCache {
    icons: Vec<CachedIconMask>,
    logos: Vec<CachedLogoBitmap>,
    total_bytes: usize,
}

impl SpriteCache {
    fn evict_to_fit(&mut self, incoming_bytes: usize) {
        while self.total_bytes.saturating_add(incoming_bytes) > MAX_SPRITE_CACHE_BYTES {
            if !self.icons.is_empty() {
                let removed = self.icons.remove(0);
                self.total_bytes = self.total_bytes.saturating_sub(removed.alpha.len());
            } else if !self.logos.is_empty() {
                let removed = self.logos.remove(0);
                self.total_bytes = self.total_bytes.saturating_sub(removed.premul_bgra.len());
            } else {
                break;
            }
        }
    }

    fn get_or_insert_icon(&mut self, icon: WispIcon, size: u16) -> &[u8] {
        let key = (icon, size);
        if let Some(pos) = self.icons.iter().position(|e| e.key == key) {
            return &self.icons[pos].alpha;
        }
        let mask = sample_icon_alpha_mask(icon, usize::from(size));
        let len = mask.len();
        self.evict_to_fit(len);
        self.total_bytes += len;
        self.icons.push(CachedIconMask { key, alpha: mask });
        &self.icons[self.icons.len() - 1].alpha
    }

    fn get_or_insert_logo(&mut self, size: u16) -> &[u8] {
        if let Some(pos) = self.logos.iter().position(|e| e.size == size) {
            return &self.logos[pos].premul_bgra;
        }
        let bitmap = sample_logo_premul_bgra(usize::from(size));
        let len = bitmap.len();
        self.evict_to_fit(len);
        self.total_bytes += len;
        self.logos.push(CachedLogoBitmap {
            size,
            premul_bgra: bitmap,
        });
        &self.logos[self.logos.len() - 1].premul_bgra
    }
}

fn sprite_cache() -> &'static Mutex<SpriteCache> {
    static CACHE: OnceLock<Mutex<SpriteCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(SpriteCache::default()))
}

#[inline]
fn div_255_round(x: u32) -> u32 {
    // Exact round-to-nearest for `x / 255` over `0..=65025` (matches `(x + 127) / 255`).
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

/// Exact area-box downsample of a 48×48 embedded Rune Icon cell into a `size × size` 8-bit alpha mask.
fn sample_icon_alpha_mask(icon: WispIcon, size: usize) -> Box<[u8]> {
    let atlas = cached_alpha_atlas();
    let idx = icon as u32;
    let cell_x0 = ((idx % ATLAS_COLS) * CELL_STRIDE + CELL_PAD) as f32;
    let cell_y0 = ((idx / ATLAS_COLS) * CELL_STRIDE + CELL_PAD) as f32;
    let inner = CELL_INNER as f32;
    let scale = inner / size as f32;

    let mut out = vec![0_u8; size * size];
    for ly in 0..size {
        let sy0 = cell_y0 + ly as f32 * scale;
        let sy1 = (sy0 + scale).min(cell_y0 + inner);
        let iy0 = (sy0.floor() as usize).min(ATLAS_H as usize - 1);
        let iy1 = (sy1.ceil() as usize).min(ATLAS_H as usize).max(iy0 + 1);

        let dst_row = ly * size;
        for lx in 0..size {
            let sx0 = cell_x0 + lx as f32 * scale;
            let sx1 = (sx0 + scale).min(cell_x0 + inner);
            let ix0 = (sx0.floor() as usize).min(ATLAS_W as usize - 1);
            let ix1 = (sx1.ceil() as usize).min(ATLAS_W as usize).max(ix0 + 1);

            let mut acc = 0.0_f32;
            let mut weight = 0.0_f32;
            for iy in iy0..iy1 {
                let wy = ((iy as f32 + 1.0).min(sy1) - (iy as f32).max(sy0)).max(0.0);
                if wy <= 0.0 {
                    continue;
                }
                let src_row = iy * atlas.width;
                for ix in ix0..ix1 {
                    let wx = ((ix as f32 + 1.0).min(sx1) - (ix as f32).max(sx0)).max(0.0);
                    if wx <= 0.0 {
                        continue;
                    }
                    let w = wx * wy;
                    acc += f32::from(atlas.alpha[src_row + ix]) * w;
                    weight += w;
                }
            }
            if weight > 0.0 {
                let a = acc / weight;
                if a > 0.51 {
                    out[dst_row + lx] = a.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
    out.into_boxed_slice()
}

/// Exact area-box downsample of the embedded Wisp logo into a `size × size` premultiplied BGRA bitmap.
fn sample_logo_premul_bgra(size: usize) -> Box<[u8]> {
    let logo = cached_wisp_logo_rgba();
    let scale_x = logo.width as f32 / size as f32;
    let scale_y = logo.height as f32 / size as f32;

    let mut out = vec![0_u8; size * size * 4];
    for ly in 0..size {
        let sy0 = ly as f32 * scale_y;
        let sy1 = (sy0 + scale_y).min(logo.height as f32);
        let iy0 = (sy0.floor() as usize).min(logo.height - 1);
        let iy1 = (sy1.ceil() as usize).min(logo.height).max(iy0 + 1);

        let dst_row = ly * size * 4;
        for lx in 0..size {
            let sx0 = lx as f32 * scale_x;
            let sx1 = (sx0 + scale_x).min(logo.width as f32);
            let ix0 = (sx0.floor() as usize).min(logo.width - 1);
            let ix1 = (sx1.ceil() as usize).min(logo.width).max(ix0 + 1);

            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;
            let mut weight = 0.0_f32;
            for iy in iy0..iy1 {
                let wy = ((iy as f32 + 1.0).min(sy1) - (iy as f32).max(sy0)).max(0.0);
                if wy <= 0.0 {
                    continue;
                }
                let src_row = iy * logo.width;
                for ix in ix0..ix1 {
                    let wx = ((ix as f32 + 1.0).min(sx1) - (ix as f32).max(sx0)).max(0.0);
                    if wx <= 0.0 {
                        continue;
                    }
                    let w = wx * wy;
                    let idx = (src_row + ix) * 4;
                    let pa = f32::from(logo.rgba[idx + 3]) / 255.0;
                    acc_r += f32::from(logo.rgba[idx]) * pa * w;
                    acc_g += f32::from(logo.rgba[idx + 1]) * pa * w;
                    acc_b += f32::from(logo.rgba[idx + 2]) * pa * w;
                    acc_a += pa * w;
                    weight += w;
                }
            }
            if weight <= 0.0 {
                continue;
            }
            let a = (acc_a / weight).clamp(0.0, 1.0);
            if a <= 0.002 {
                continue;
            }
            let off = dst_row + lx * 4;
            out[off] = (acc_b / weight).round().clamp(0.0, 255.0) as u8;
            out[off + 1] = (acc_g / weight).round().clamp(0.0, 255.0) as u8;
            out[off + 2] = (acc_r / weight).round().clamp(0.0, 255.0) as u8;
            out[off + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out.into_boxed_slice()
}

#[allow(clippy::too_many_arguments)]
fn composite_alpha_mask_bgra(
    dst_bgra: &mut [u8],
    dst_w: usize,
    mask: &[u8],
    mask_size: usize,
    dst_x: i32,
    dst_y: i32,
    x_start: i32,
    y_start: i32,
    x_end: i32,
    y_end: i32,
    rgb: (u8, u8, u8),
    opacity: u8,
) {
    let (sr, sg, sb) = (u32::from(rgb.0), u32::from(rgb.1), u32::from(rgb.2));
    let op = u32::from(opacity);
    let src_x0 = (x_start - dst_x) as usize;
    let span = (x_end - x_start) as usize;

    for py in y_start..y_end {
        let src_row_start = ((py - dst_y) as usize) * mask_size + src_x0;
        let dst_row_start = ((py as usize) * dst_w + (x_start as usize)) * 4;
        let mask_row = &mask[src_row_start..src_row_start + span];
        let dst_row = &mut dst_bgra[dst_row_start..dst_row_start + span * 4];

        if opacity == 255 {
            for (i, &ma) in mask_row.iter().enumerate() {
                if ma == 0 {
                    continue;
                }
                let off = i * 4;
                if ma == 255 {
                    dst_row[off] = rgb.2;
                    dst_row[off + 1] = rgb.1;
                    dst_row[off + 2] = rgb.0;
                    continue;
                }
                let a = u32::from(ma);
                let inv = 255 - a;
                dst_row[off] = div_255_round(sb * a + u32::from(dst_row[off]) * inv) as u8;
                dst_row[off + 1] = div_255_round(sg * a + u32::from(dst_row[off + 1]) * inv) as u8;
                dst_row[off + 2] = div_255_round(sr * a + u32::from(dst_row[off + 2]) * inv) as u8;
            }
        } else {
            for (i, &ma) in mask_row.iter().enumerate() {
                if ma == 0 {
                    continue;
                }
                let a = div_255_round(u32::from(ma) * op);
                if a == 0 {
                    continue;
                }
                let off = i * 4;
                let inv = 255 - a;
                dst_row[off] = div_255_round(sb * a + u32::from(dst_row[off]) * inv) as u8;
                dst_row[off + 1] = div_255_round(sg * a + u32::from(dst_row[off + 1]) * inv) as u8;
                dst_row[off + 2] = div_255_round(sr * a + u32::from(dst_row[off + 2]) * inv) as u8;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_premul_bgra(
    dst_bgra: &mut [u8],
    dst_w: usize,
    src_premul: &[u8],
    src_size: usize,
    dst_x: i32,
    dst_y: i32,
    x_start: i32,
    y_start: i32,
    x_end: i32,
    y_end: i32,
) {
    let src_x0 = (x_start - dst_x) as usize;
    let span = (x_end - x_start) as usize;

    for py in y_start..y_end {
        let src_row_start = (((py - dst_y) as usize) * src_size + src_x0) * 4;
        let dst_row_start = ((py as usize) * dst_w + (x_start as usize)) * 4;
        let src_row = &src_premul[src_row_start..src_row_start + span * 4];
        let dst_row = &mut dst_bgra[dst_row_start..dst_row_start + span * 4];

        for (sp, dp) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            let a = sp[3];
            if a == 0 {
                continue;
            }
            if a == 255 {
                dp[0] = sp[0];
                dp[1] = sp[1];
                dp[2] = sp[2];
                continue;
            }
            let inv = 255 - u32::from(a);
            dp[0] = (u32::from(sp[0]) + div_255_round(u32::from(dp[0]) * inv)).min(255) as u8;
            dp[1] = (u32::from(sp[1]) + div_255_round(u32::from(dp[1]) * inv)).min(255) as u8;
            dp[2] = (u32::from(sp[2]) + div_255_round(u32::from(dp[2]) * inv)).min(255) as u8;
        }
    }
}

/// Software-composite a tinted [`WispIcon`] directly into a top-down 32-bit BGRA surface
/// (`dst_bgra.len() >= dst_w * dst_h * 4`) using pre-downsampled area-box integer alpha masks
/// cached per `(icon, dst_size)`. Keeps Win32 DirectComposition overlays crisp at every DPI
/// without requiring an `egui` or OpenGL context.
#[allow(clippy::too_many_arguments)]
pub fn blit_icon_bgra(
    dst_bgra: &mut [u8],
    dst_w: usize,
    dst_h: usize,
    dst_x: i32,
    dst_y: i32,
    dst_size: i32,
    icon: WispIcon,
    rgb: (u8, u8, u8),
    opacity: u8,
) {
    if dst_size <= 0 || opacity == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let expected = dst_w.saturating_mul(dst_h).saturating_mul(4);
    if dst_bgra.len() < expected {
        return;
    }

    let x_start = dst_x.max(0);
    let y_start = dst_y.max(0);
    let x_end = (dst_x + dst_size).min(dst_w as i32);
    let y_end = (dst_y + dst_size).min(dst_h as i32);
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let size = dst_size as usize;
    if size <= MAX_CACHED_SPRITE_SIZE {
        let mut cache = sprite_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mask = cache.get_or_insert_icon(icon, size as u16);
        composite_alpha_mask_bgra(
            dst_bgra, dst_w, mask, size, dst_x, dst_y, x_start, y_start, x_end, y_end, rgb, opacity,
        );
    } else {
        let mask = sample_icon_alpha_mask(icon, size);
        composite_alpha_mask_bgra(
            dst_bgra, dst_w, &mask, size, dst_x, dst_y, x_start, y_start, x_end, y_end, rgb,
            opacity,
        );
    }
}

/// Software-composite the official embedded Wisp brand mark (`wisp_logo.png`) directly into a
/// top-down 32-bit BGRA surface using pre-downsampled area-box premultiplied BGRA bitmaps cached
/// per `dst_size`.
pub fn blit_wisp_logo_bgra(
    dst_bgra: &mut [u8],
    dst_w: usize,
    dst_h: usize,
    dst_x: i32,
    dst_y: i32,
    dst_size: i32,
) {
    if dst_size <= 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let expected = dst_w.saturating_mul(dst_h).saturating_mul(4);
    if dst_bgra.len() < expected {
        return;
    }

    let x_start = dst_x.max(0);
    let y_start = dst_y.max(0);
    let x_end = (dst_x + dst_size).min(dst_w as i32);
    let y_end = (dst_y + dst_size).min(dst_h as i32);
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let size = dst_size as usize;
    if size <= MAX_CACHED_SPRITE_SIZE {
        let mut cache = sprite_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let premul = cache.get_or_insert_logo(size as u16);
        composite_premul_bgra(
            dst_bgra, dst_w, premul, size, dst_x, dst_y, x_start, y_start, x_end, y_end,
        );
    } else {
        let premul = sample_logo_premul_bgra(size);
        composite_premul_bgra(
            dst_bgra, dst_w, &premul, size, dst_x, dst_y, x_start, y_start, x_end, y_end,
        );
    }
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

    #[test]
    fn bgra_icon_and_logo_blitters_composite_and_clip_safely() {
        let mut buf = vec![0_u8; 32 * 32 * 4];
        blit_icon_bgra(
            &mut buf,
            32,
            32,
            8,
            8,
            16,
            WispIcon::Download,
            (112, 116, 255),
            255,
        );
        let tinted_pixels = buf
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] > 0 || p[1] > 0 || p[2] > 0)
            .count();
        assert!(
            tinted_pixels >= 20,
            "expected visible composited icon pixels"
        );

        // Partially out-of-bounds blit must clip cleanly without panicking.
        blit_icon_bgra(
            &mut buf,
            32,
            32,
            -6,
            24,
            16,
            WispIcon::LogOut,
            (255, 255, 255),
            255,
        );

        let mut logo_buf = vec![0_u8; 24 * 24 * 4];
        blit_wisp_logo_bgra(&mut logo_buf, 24, 24, 2, 2, 20);
        let logo_pixels = logo_buf
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] > 10 || p[1] > 10 || p[2] > 10)
            .count();
        assert!(logo_pixels >= 100, "expected visible composited Wisp logo");
    }

    #[allow(clippy::too_many_arguments)]
    fn blit_icon_bgra_reference(
        dst_bgra: &mut [u8],
        dst_w: usize,
        dst_h: usize,
        dst_x: i32,
        dst_y: i32,
        dst_size: i32,
        icon: WispIcon,
        rgb: (u8, u8, u8),
        opacity: u8,
    ) {
        let atlas = cached_alpha_atlas();
        let idx = icon as u32;
        let cell_x0 = ((idx % ATLAS_COLS) * CELL_STRIDE + CELL_PAD) as f32;
        let cell_y0 = ((idx / ATLAS_COLS) * CELL_STRIDE + CELL_PAD) as f32;
        let inner = CELL_INNER as f32;
        let scale = inner / dst_size as f32;
        let x_start = dst_x.max(0);
        let y_start = dst_y.max(0);
        let x_end = (dst_x + dst_size).min(dst_w as i32);
        let y_end = (dst_y + dst_size).min(dst_h as i32);
        let (sr, sg, sb) = (f32::from(rgb.0), f32::from(rgb.1), f32::from(rgb.2));
        let op_mul = f32::from(opacity) / 255.0;

        for py in y_start..y_end {
            let sy0 = cell_y0 + (py - dst_y) as f32 * scale;
            let sy1 = (sy0 + scale).min(cell_y0 + inner);
            let iy0 = (sy0.floor() as usize).min(ATLAS_H as usize - 1);
            let iy1 = (sy1.ceil() as usize).min(ATLAS_H as usize).max(iy0 + 1);
            let row_off = (py as usize) * dst_w * 4;
            for px in x_start..x_end {
                let sx0 = cell_x0 + (px - dst_x) as f32 * scale;
                let sx1 = (sx0 + scale).min(cell_x0 + inner);
                let ix0 = (sx0.floor() as usize).min(ATLAS_W as usize - 1);
                let ix1 = (sx1.ceil() as usize).min(ATLAS_W as usize).max(ix0 + 1);
                let mut acc = 0.0_f32;
                let mut weight = 0.0_f32;
                for iy in iy0..iy1 {
                    let wy = ((iy as f32 + 1.0).min(sy1) - (iy as f32).max(sy0)).max(0.0);
                    if wy <= 0.0 {
                        continue;
                    }
                    let src_row = iy * atlas.width;
                    for ix in ix0..ix1 {
                        let wx = ((ix as f32 + 1.0).min(sx1) - (ix as f32).max(sx0)).max(0.0);
                        if wx <= 0.0 {
                            continue;
                        }
                        let w = wx * wy;
                        acc += f32::from(atlas.alpha[src_row + ix]) * w;
                        weight += w;
                    }
                }
                if weight <= 0.0 {
                    continue;
                }
                let a = (acc / (weight * 255.0)) * op_mul;
                if a <= 0.002 {
                    continue;
                }
                let inv = 1.0 - a;
                let off = row_off + (px as usize) * 4;
                dst_bgra[off] = (sb * a + f32::from(dst_bgra[off]) * inv).round() as u8;
                dst_bgra[off + 1] = (sg * a + f32::from(dst_bgra[off + 1]) * inv).round() as u8;
                dst_bgra[off + 2] = (sr * a + f32::from(dst_bgra[off + 2]) * inv).round() as u8;
            }
        }
    }

    fn blit_wisp_logo_bgra_reference(
        dst_bgra: &mut [u8],
        dst_w: usize,
        dst_h: usize,
        dst_x: i32,
        dst_y: i32,
        dst_size: i32,
    ) {
        let logo = cached_wisp_logo_rgba();
        let scale_x = logo.width as f32 / dst_size as f32;
        let scale_y = logo.height as f32 / dst_size as f32;
        let x_start = dst_x.max(0);
        let y_start = dst_y.max(0);
        let x_end = (dst_x + dst_size).min(dst_w as i32);
        let y_end = (dst_y + dst_size).min(dst_h as i32);

        for py in y_start..y_end {
            let sy0 = (py - dst_y) as f32 * scale_y;
            let sy1 = (sy0 + scale_y).min(logo.height as f32);
            let iy0 = (sy0.floor() as usize).min(logo.height - 1);
            let iy1 = (sy1.ceil() as usize).min(logo.height).max(iy0 + 1);
            let row_off = (py as usize) * dst_w * 4;
            for px in x_start..x_end {
                let sx0 = (px - dst_x) as f32 * scale_x;
                let sx1 = (sx0 + scale_x).min(logo.width as f32);
                let ix0 = (sx0.floor() as usize).min(logo.width - 1);
                let ix1 = (sx1.ceil() as usize).min(logo.width).max(ix0 + 1);
                let mut acc_r = 0.0_f32;
                let mut acc_g = 0.0_f32;
                let mut acc_b = 0.0_f32;
                let mut acc_a = 0.0_f32;
                let mut weight = 0.0_f32;
                for iy in iy0..iy1 {
                    let wy = ((iy as f32 + 1.0).min(sy1) - (iy as f32).max(sy0)).max(0.0);
                    if wy <= 0.0 {
                        continue;
                    }
                    let src_row = iy * logo.width;
                    for ix in ix0..ix1 {
                        let wx = ((ix as f32 + 1.0).min(sx1) - (ix as f32).max(sx0)).max(0.0);
                        if wx <= 0.0 {
                            continue;
                        }
                        let w = wx * wy;
                        let idx = (src_row + ix) * 4;
                        let pa = f32::from(logo.rgba[idx + 3]) / 255.0;
                        acc_r += f32::from(logo.rgba[idx]) * pa * w;
                        acc_g += f32::from(logo.rgba[idx + 1]) * pa * w;
                        acc_b += f32::from(logo.rgba[idx + 2]) * pa * w;
                        acc_a += pa * w;
                        weight += w;
                    }
                }
                if weight <= 0.0 {
                    continue;
                }
                let a = (acc_a / weight).clamp(0.0, 1.0);
                if a <= 0.002 {
                    continue;
                }
                let pr = acc_r / weight;
                let pg = acc_g / weight;
                let pb = acc_b / weight;
                let inv = 1.0 - a;
                let off = row_off + (px as usize) * 4;
                dst_bgra[off] = (pb + f32::from(dst_bgra[off]) * inv)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                dst_bgra[off + 1] = (pg + f32::from(dst_bgra[off + 1]) * inv)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                dst_bgra[off + 2] = (pr + f32::from(dst_bgra[off + 2]) * inv)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
        }
    }

    #[test]
    fn cached_icon_and_logo_blits_match_area_box_reference() {
        let cases = [
            (WispIcon::History, 14, (52, 211, 153), 255, 6, 6),
            (WispIcon::Zap, 15, (165, 174, 255), 255, 10, 12),
            (WispIcon::ChevronRight, 12, (251, 191, 36), 220, -3, 4),
            (WispIcon::Settings, 24, (230, 230, 240), 180, 44, 44),
            (WispIcon::LogOut, 32, (248, 113, 113), 255, 12, 12),
        ];

        for (icon, size, rgb, opacity, x, y) in cases {
            let mut fast = vec![24_u8; 64 * 64 * 4];
            let mut reference = vec![24_u8; 64 * 64 * 4];
            // Call twice to cover both cache miss and cache hit paths.
            blit_icon_bgra(&mut fast, 64, 64, x, y, size, icon, rgb, opacity);
            let mut fast_hit = vec![24_u8; 64 * 64 * 4];
            blit_icon_bgra(&mut fast_hit, 64, 64, x, y, size, icon, rgb, opacity);
            assert_eq!(
                fast, fast_hit,
                "cache hit must be bit-exact with cache miss"
            );

            blit_icon_bgra_reference(&mut reference, 64, 64, x, y, size, icon, rgb, opacity);
            let max_diff = fast
                .iter()
                .zip(reference.iter())
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            assert!(
                max_diff <= 1,
                "icon {icon:?} size={size} opacity={opacity} exceeded 1 LSB diff: {max_diff}"
            );
        }

        for (size, x, y) in [(20, 8, 8), (30, 6, 6), (40, -5, 32)] {
            let mut fast = vec![18_u8; 64 * 64 * 4];
            let mut reference = vec![18_u8; 64 * 64 * 4];
            blit_wisp_logo_bgra(&mut fast, 64, 64, x, y, size);
            let mut fast_hit = vec![18_u8; 64 * 64 * 4];
            blit_wisp_logo_bgra(&mut fast_hit, 64, 64, x, y, size);
            assert_eq!(fast, fast_hit, "logo cache hit must be bit-exact with miss");

            blit_wisp_logo_bgra_reference(&mut reference, 64, 64, x, y, size);
            let max_diff = fast
                .iter()
                .zip(reference.iter())
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            assert!(
                max_diff <= 1,
                "logo size={size} exceeded 1 LSB diff against reference: {max_diff}"
            );
        }
    }

    #[test]
    fn sprite_cache_stays_strictly_bounded_under_64_kib() {
        let mut cache = SpriteCache::default();
        for &size in &[16_u16, 24, 32, 48] {
            for &icon in WispIcon::ALL {
                let mask = cache.get_or_insert_icon(icon, size);
                assert_eq!(mask.len(), usize::from(size) * usize::from(size));
                assert!(
                    cache.total_bytes <= MAX_SPRITE_CACHE_BYTES,
                    "cache exceeded bound: {} > {}",
                    cache.total_bytes,
                    MAX_SPRITE_CACHE_BYTES
                );
            }
        }
        for &size in &[20_u16, 30, 40, 64] {
            let logo = cache.get_or_insert_logo(size);
            assert_eq!(logo.len(), usize::from(size) * usize::from(size) * 4);
            assert!(cache.total_bytes <= MAX_SPRITE_CACHE_BYTES);
        }
        const { assert!(MAX_SPRITE_CACHE_BYTES < 64 * 1024) };
    }
}
