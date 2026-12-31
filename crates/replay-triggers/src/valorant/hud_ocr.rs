//! Zero-dependency, language-agnostic Valorant Replay HUD reader.
//!
//! Operates strictly on small RGB pixel crops captured passively from Valorant's window (zero
//! memory reads, zero DLL injection, zero WinRT OCR language packs, `< 0.5 ms` CPU per poll):
//! 1. **Bottom Replay Bar** (primary, when visible):
//!    - Play/Pause icon (`||` vs `▶`)
//!    - Exact elapsed match time (`HH:MM:SS`, e.g. `00:00:06` → `6_000 ms`)
//!    - Exact current round (`1 / 24` → `1`)
//!    - Exact playback speed (`0.1x`, `0.25x`, `0.5x`, `1.0x`, `2.0x`, `4.0x`, `8.0x`)
//! 2. **Top-Center Scoreboard** (fallback when the replay bar is hidden with the eye toggle):
//!    - Left score + Right score (`round = L + R + 1`)
//!    - Countdown clock (`M:SS`, e.g. `0:38`) or pulsing red Spike icon (`spike_planted = true`)
//! 3. **Spectated POV Portrait Matcher**:
//!    - Reads the bottom-left portrait team border (`Teal` = Left team, `Red` = Right team)
//!    - Matches the portrait against the 5 top-bar portraits on that side (`visual_slot 0..9`).
//!
//! All coordinates are normalized to `16:9` client bounds so `720p`, `1080p`, `1440p`, and `4K`
//! work automatically across all Valorant client languages.

use super::ability_icons::{AgentPortraitRef, lookup_agent_icons, lookup_agent_portrait};

/// Borrowed RGB24 image buffer (`len == width * height * 3`, row-major top-down).
#[derive(Clone, Copy, Debug)]
pub struct RgbView<'a> {
    pub data: &'a [u8],
    pub width: usize,
    pub height: usize,
}

impl<'a> RgbView<'a> {
    #[must_use]
    pub fn new(data: &'a [u8], width: usize, height: usize) -> Self {
        Self {
            data,
            width,
            height,
        }
    }

    #[inline]
    #[must_use]
    pub fn pixel(&self, x: usize, y: usize) -> [u8; 3] {
        let idx = (y * self.width + x) * 3;
        if idx + 2 < self.data.len() {
            [self.data[idx], self.data[idx + 1], self.data[idx + 2]]
        } else {
            [0, 0, 0]
        }
    }

    /// Borrow row `y` as packed RGB24 bytes (`width * 3` bytes) for bounds-check-free row scans.
    #[inline]
    #[must_use]
    pub fn row_bytes(&self, y: usize) -> Option<&'a [u8]> {
        let stride = self.width.checked_mul(3)?;
        let start = y.checked_mul(stride)?;
        let end = start.checked_add(stride)?;
        self.data.get(start..end)
    }

    #[inline]
    #[must_use]
    pub fn luma(&self, x: usize, y: usize) -> u8 {
        let [r, g, b] = self.pixel(x, y);
        ((u16::from(r) + u16::from(g) + u16::from(b)) / 3) as u8
    }
}

/// Normalized rectangle (`0.0..=1.0` relative to Valorant's client width & height).
#[derive(Clone, Copy, Debug)]
pub struct NormRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl NormRect {
    #[must_use]
    pub const fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    /// Resolve to `(x0, y0, x1, y1)` pixel bounds inside a `width × height` image.
    #[must_use]
    pub fn to_pixels(self, width: usize, height: usize) -> (usize, usize, usize, usize) {
        let w = width as f32;
        let h = height as f32;
        let x0 = (self.x0 * w).floor().clamp(0.0, w) as usize;
        let y0 = (self.y0 * h).floor().clamp(0.0, h) as usize;
        let x1 = (self.x1 * w).ceil().clamp(x0 as f32, w) as usize;
        let y1 = (self.y1 * h).ceil().clamp(y0 as f32, h) as usize;
        (x0, y0, x1, y1)
    }
}

/// Normalized crop covering Valorant's top-center scoreboard + 10 top portraits (`16:9`).
pub const CROP_TOP_HUD: NormRect = NormRect::new(0.220, 0.010, 0.780, 0.078);
/// Normalized crop covering Valorant's bottom replay control bar + white timeline track (`16:9`).
pub const CROP_REPLAY_BAR: NormRect = NormRect::new(0.212, 0.768, 0.788, 0.845);
/// Normalized crop covering Valorant's bottom-left spectated player portrait (`16:9`).
pub const CROP_BOTTOM_LEFT_PORTRAIT: NormRect = NormRect::new(0.013, 0.730, 0.062, 0.816);
/// Normalized crop covering Valorant's bottom-center `C | Q | E | X` ability icon bar (`16:9`).
pub const CROP_ABILITY_BAR: NormRect = NormRect::new(0.388, 0.902, 0.612, 0.966);

/// Team side of the spectated player shown on the top bar & bottom-left portrait frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HudTeamSide {
    /// Left 5 portraits (Teal/Cyan border on bottom-left card).
    Left,
    /// Right 5 portraits (Red/Coral border on bottom-left card).
    Right,
}

/// Parsed bottom Valorant replay control bar observation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplayBarObservation {
    /// `true` when Pause icon (`||`) is shown (replay is playing); `false` when Play (`▶`) is shown.
    pub playing: bool,
    /// Elapsed match seconds read from `HH:MM:SS` (`00:00:06` → `6`).
    pub elapsed_secs: Option<u32>,
    /// Current 1-based round number read from `R / N` (`1 / 24` → `1`).
    pub round_number: Option<u32>,
    /// Playback speed multiplier (`0.1`, `0.25`, `0.5`, `1.0`, `2.0`, `4.0`, `8.0`).
    pub speed_mul: Option<f32>,
    /// Zero-OCR normalized X position (`0.0..=1.0`) of Valorant's white timeline playhead marker.
    pub playhead_frac: Option<f32>,
}

/// Parsed top-center Valorant scoreboard observation (always visible even when replay bar is hidden).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TopScoreboardObservation {
    pub left_score: Option<u32>,
    pub right_score: Option<u32>,
    /// Remaining countdown seconds on the center clock (`M:SS`), or `None` if Spike icon is showing.
    pub clock_secs: Option<u32>,
    /// True when the center clock box displays the pulsing red Spike-planted icon.
    pub spike_planted: bool,
}

impl TopScoreboardObservation {
    #[must_use]
    pub fn inferred_round_number(&self) -> Option<u32> {
        Some(self.left_score? + self.right_score? + 1)
    }
}

/// Spectated player visual match against the 10 top-bar portraits (`0..=4` Left, `5..=9` Right).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpectatedPortraitObservation {
    pub side: HudTeamSide,
    /// 0-based slot within that team (`0..=4`).
    pub team_slot: u8,
    /// Visual slot across all 10 top portraits (`0..=9`).
    pub visual_slot: u8,
    /// Ratio `second_best_mse / best_mse` (`>= 1.15` indicates a clean portrait lock).
    pub margin_ratio: f32,
}

/// Spectated agent identified by matching bottom-center `C | Q | E | X` HUD icons against the
/// embedded official Valorant skill icon atlas + bottom-left Teal/Red team-side corners.
#[derive(Clone, Debug, PartialEq)]
pub struct SpectatedAbilityMatch {
    pub side: Option<HudTeamSide>,
    pub agent_name: String,
    /// Confidence gap `best_score - second_best_score` (`>= 0.05` is a strong lock).
    pub margin: f32,
}

/// Spectated agent identified directly by matching the opaque bottom-left HUD portrait against
/// the embedded official `20×20` Riot `displayIcon` portrait atlas + upper-corner Teal/Red side.
#[derive(Clone, Debug, PartialEq)]
pub struct SpectatedPortraitAgentMatch {
    pub side: Option<HudTeamSide>,
    pub agent_name: String,
    /// Zero-mean normalized cross-correlation (`-1.0..=1.0`, typically `0.60..=0.85` on live HUD).
    pub score: f32,
    /// Confidence gap `best_score - second_best_score` (`>= 0.14` is a decisive lock).
    pub margin: f32,
}

/// Combined live passive observation extracted from one Valorant HUD poll cycle.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveValorantHudSnapshot {
    pub replay_bar: Option<ReplayBarObservation>,
    pub scoreboard: Option<TopScoreboardObservation>,
    pub spectated: Option<SpectatedPortraitObservation>,
    pub portrait_agent: Option<SpectatedPortraitAgentMatch>,
    pub ability_agent: Option<SpectatedAbilityMatch>,
    /// Measured `"Blue"` or `"Red"` team currently occupying the Left 5 top-bar portraits,
    /// computed directly from the 10 top-bar portraits vs the official Riot `displayIcon` atlas.
    pub top_bar_left_team: Option<String>,
    /// Measured color of the Left 5 top-bar portraits (`Some(true)` when Left = Red/Attackers
    /// and Right = Teal/Defenders, e.g. 2nd half R13–24; `Some(false)` when Left = Teal and
    /// Right = Red). Used to map bottom-left Teal/Red portrait backdrops to the true top-bar side.
    pub top_bar_left_is_red: Option<bool>,
}

// ── 8×12 DIN-Next / Valorant HUD Digit Templates ─────────────────────────────────────────────

#[derive(Clone, Copy)]
struct DigitTemplate {
    digit: u8,
    /// Prefer narrow aspect ratio (`w / h <= 0.42`) for `1`.
    narrow: bool,
    rows: [u8; 12],
}

const fn rows_from_ascii(lines: [&str; 12]) -> [u8; 12] {
    let mut out = [0_u8; 12];
    let mut r = 0;
    while r < 12 {
        let bytes = lines[r].as_bytes();
        let mut bits = 0_u8;
        let mut c = 0;
        while c < 8 {
            if c < bytes.len() && bytes[c] == b'#' {
                bits |= 1 << (7 - c);
            }
            c += 1;
        }
        out[r] = bits;
        r += 1;
    }
    out
}

const DIGIT_TEMPLATES: &[DigitTemplate] = &[
    // 0 (regular & wide)
    DigitTemplate {
        digit: 0,
        narrow: false,
        rows: rows_from_ascii([
            "..####..", ".######.", "##....##", "##....##", "##....##", "##....##", "##....##",
            "##....##", "##....##", "##....##", ".######.", "..####..",
        ]),
    },
    // 1 (DIN Next angled top serif)
    DigitTemplate {
        digit: 1,
        narrow: true,
        rows: rows_from_ascii([
            "...#####", "########", "########", "..######", "..######", "..######", "..######",
            "..######", "..######", "..######", "..######", "..######",
        ]),
    },
    // 1 (thin straight variant in small timestamp)
    DigitTemplate {
        digit: 1,
        narrow: true,
        rows: rows_from_ascii([
            "....###.", "..#####.", ".######.", "....###.", "....###.", "....###.", "....###.",
            "....###.", "....###.", "....###.", "....###.", "....###.",
        ]),
    },
    // 2 (timestamp & clock)
    DigitTemplate {
        digit: 2,
        narrow: false,
        rows: rows_from_ascii([
            ".#####..", "#######.", "###..###", "......##", ".....##.", "....###.", "...####.",
            "..###...", ".###....", "###.....", "########", "########",
        ]),
    },
    // 2 (condensed round indicator)
    DigitTemplate {
        digit: 2,
        narrow: false,
        rows: rows_from_ascii([
            "#######.", "########", "###..###", "###..###", "....####", "...####.", "..#####.",
            ".#####..", "####....", "###.....", "########", "########",
        ]),
    },
    // 3
    DigitTemplate {
        digit: 3,
        narrow: false,
        rows: rows_from_ascii([
            ".#####..", "#######.", "##...###", "......##", ".....###", "...####.", "...#####",
            "......##", "......##", "##....##", "#######.", ".######.",
        ]),
    },
    // 4 (closed diagonal)
    DigitTemplate {
        digit: 4,
        narrow: false,
        rows: rows_from_ascii([
            "....###.", "...####.", "..#####.", "..#####.", ".###.##.", ".##..##.", "##...##.",
            "########", "########", ".....##.", ".....##.", ".....##.",
        ]),
    },
    // 4 (condensed round indicator)
    DigitTemplate {
        digit: 4,
        narrow: false,
        rows: rows_from_ascii([
            "...####.", "..#####.", "..#####.", "..#####.", ".######.", ".######.", ".##.###.",
            "###.###.", "########", "########", "....###.", "....###.",
        ]),
    },
    // 5
    DigitTemplate {
        digit: 5,
        narrow: false,
        rows: rows_from_ascii([
            "########", "########", "##......", "##......", "######..", "#######.", "##...###",
            "......##", "......##", "##...###", "#######.", ".#####..",
        ]),
    },
    // 6
    DigitTemplate {
        digit: 6,
        narrow: false,
        rows: rows_from_ascii([
            "...###..", "..####..", "..###...", ".###....", ".#####..", "#######.", "########",
            "###..###", "##....##", "###..###", "#######.", ".######.",
        ]),
    },
    // 7
    DigitTemplate {
        digit: 7,
        narrow: false,
        rows: rows_from_ascii([
            "########", "########", ".....###", ".....##.", "....###.", "....##..", "...###..",
            "...##...", "..###...", "..##....", ".###....", ".##.....",
        ]),
    },
    // 8
    DigitTemplate {
        digit: 8,
        narrow: false,
        rows: rows_from_ascii([
            "..####..", ".######.", "##....##", "##....##", ".##..##.", ".######.", ".######.",
            "##....##", "##....##", "##....##", ".######.", "..####..",
        ]),
    },
    // 9
    DigitTemplate {
        digit: 9,
        narrow: false,
        rows: rows_from_ascii([
            ".#####..", "#######.", "###..###", "##....##", "##...###", "########", ".######.",
            "...####.", "...###..", "..###...", "..###...", "..###...",
        ]),
    },
];

#[derive(Clone, Debug)]
struct GlyphBox {
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
    mask: Vec<bool>,
}

impl GlyphBox {
    fn width(&self) -> usize {
        self.x1.saturating_sub(self.x0)
    }

    fn height(&self) -> usize {
        self.y1.saturating_sub(self.y0)
    }

    /// Resample binary mask to `8×12` packed row bits.
    fn to_8x12(&self) -> [u8; 12] {
        let w = self.width().max(1);
        let h = self.height().max(1);
        let mut out = [0_u8; 12];
        for (ry, row_bits) in out.iter_mut().enumerate() {
            let sy_f = ((ry as f32 + 0.5) * h as f32 / 12.0) - 0.5;
            let sy0 = sy_f.floor().clamp(0.0, (h - 1) as f32) as usize;
            let sy1 = (sy0 + 1).min(h - 1);
            let fy = (sy_f - sy0 as f32).clamp(0.0, 1.0);
            let mut bits = 0_u8;
            for rx in 0..8 {
                let sx_f = ((rx as f32 + 0.5) * w as f32 / 8.0) - 0.5;
                let sx0 = sx_f.floor().clamp(0.0, (w - 1) as f32) as usize;
                let sx1 = (sx0 + 1).min(w - 1);
                let fx = (sx_f - sx0 as f32).clamp(0.0, 1.0);
                let v00 = if self.mask[sy0 * w + sx0] { 1.0 } else { 0.0 };
                let v10 = if self.mask[sy0 * w + sx1] { 1.0 } else { 0.0 };
                let v01 = if self.mask[sy1 * w + sx0] { 1.0 } else { 0.0 };
                let v11 = if self.mask[sy1 * w + sx1] { 1.0 } else { 0.0 };
                let top = v00 * (1.0 - fx) + v10 * fx;
                let bot = v01 * (1.0 - fx) + v11 * fx;
                let val = top * (1.0 - fy) + bot * fy;
                if val >= 0.43 {
                    bits |= 1 << (7 - rx);
                }
            }
            *row_bits = bits;
        }
        out
    }

    /// True if glyph looks like a `:` colon (narrow, two vertically separated dots, empty middle).
    fn is_colon(&self) -> bool {
        let w = self.width();
        let h = self.height();
        if w == 0 || h < 5 {
            return false;
        }
        let ratio = w as f32 / h as f32;
        if ratio > 0.38 {
            return false;
        }
        let r8 = self.to_8x12();
        let top_on: u32 = r8[0..4].iter().map(|b| b.count_ones()).sum();
        let mid_on: u32 = r8[4..8].iter().map(|b| b.count_ones()).sum();
        let bot_on: u32 = r8[8..12].iter().map(|b| b.count_ones()).sum();
        top_on >= 4 && bot_on >= 4 && mid_on <= 2
    }

    /// True if glyph looks like a `.` decimal dot (tiny, sitting near bottom baseline).
    fn is_dot(&self, line_y0: usize, line_h: usize) -> bool {
        let w = self.width();
        let h = self.height();
        if line_h < 6 {
            return false;
        }
        let rel_h = h as f32 / line_h as f32;
        let rel_top = self.y0.saturating_sub(line_y0) as f32 / line_h as f32;
        rel_h <= 0.35 && w <= (line_h / 2).max(3) && rel_top >= 0.55
    }

    /// True if glyph looks like a `/` forward slash (diagonal from bottom-left to top-right).
    fn is_slash(&self) -> bool {
        let w = self.width();
        let h = self.height();
        if w < 2 || h < 7 {
            return false;
        }
        let ratio = w as f32 / h as f32;
        if !(0.20..=0.62).contains(&ratio) {
            return false;
        }
        let r8 = self.to_8x12();
        let tl = (r8[0] >> 5).count_ones() + (r8[1] >> 5).count_ones();
        let tr = (r8[0] & 0x07).count_ones() + (r8[1] & 0x07).count_ones();
        let bl = (r8[10] >> 5).count_ones() + (r8[11] >> 5).count_ones();
        let br = (r8[10] & 0x07).count_ones() + (r8[11] & 0x07).count_ones();
        let mid_center = ((r8[5] >> 2) & 0x0F).count_ones() + ((r8[6] >> 2) & 0x0F).count_ones();
        tr >= 2 && bl >= 2 && tl == 0 && br == 0 && mid_center >= 2
    }
}

/// Segment vertically-projected foreground glyphs in `region` using luma threshold `thresh`.
fn segment_glyphs(
    img: RgbView<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    thresh: u8,
) -> Vec<GlyphBox> {
    let rw = x1.saturating_sub(x0);
    let rh = y1.saturating_sub(y0);
    if rw < 3 || rh < 4 {
        return Vec::new();
    }

    let mut bin = vec![false; rw * rh];
    let mut col_any = vec![false; rw];
    for ry in 0..rh {
        for rx in 0..rw {
            if img.luma(x0 + rx, y0 + ry) >= thresh {
                bin[ry * rw + rx] = true;
                col_any[rx] = true;
            }
        }
    }

    let mut out = Vec::new();
    let mut in_seg = false;
    let mut sx = 0;
    for rx in 0..=rw {
        let active = col_any.get(rx).copied().unwrap_or(false);
        if active && !in_seg {
            sx = rx;
            in_seg = true;
        } else if !active && in_seg {
            in_seg = false;
            let ex = rx;
            let mut min_y = rh;
            let mut max_y = 0;
            for ry in 0..rh {
                for cx in sx..ex {
                    if bin[ry * rw + cx] {
                        min_y = min_y.min(ry);
                        max_y = max_y.max(ry);
                    }
                }
            }
            if min_y <= max_y {
                let gw = ex - sx;
                let gh = max_y - min_y + 1;
                let mut mask = vec![false; gw * gh];
                for gy in 0..gh {
                    for gx in 0..gw {
                        mask[gy * gw + gx] = bin[(min_y + gy) * rw + (sx + gx)];
                    }
                }
                out.push(GlyphBox {
                    x0: sx,
                    x1: ex,
                    y0: min_y,
                    y1: max_y + 1,
                    mask,
                });
            }
        }
    }
    out
}

/// Classify one segmented glyph as a digit `0..=9` with confidence (`0.0..=1.0`).
fn classify_digit(g: &GlyphBox) -> Option<(u8, f32)> {
    let w = g.width();
    let h = g.height();
    if w < 2 || h < 6 {
        return None;
    }
    let ratio = w as f32 / h as f32;
    let bits = g.to_8x12();

    let mut best_digit = 0_u8;
    let mut best_score = -1.0_f32;

    for tmpl in DIGIT_TEMPLATES {
        let mut inter = 0_u32;
        let mut union = 0_u32;
        let mut exact_matches = 0_u32;
        for i in 0..12 {
            let a = bits[i];
            let b = tmpl.rows[i];
            inter += (a & b).count_ones();
            union += (a | b).count_ones();
            exact_matches += (!(a ^ b)).count_ones();
        }
        let iou = if union == 0 {
            0.0
        } else {
            inter as f32 / union as f32
        };
        let acc = exact_matches as f32 / 96.0;
        let mut score = iou * 0.65 + acc * 0.35;

        // Aspect-ratio prior: '1' is uniquely narrow (`w/h <= 0.42`) in Valorant's DIN Next font.
        if tmpl.narrow {
            if ratio <= 0.40 {
                score += 0.14;
            } else if ratio >= 0.50 {
                score -= 0.25;
            }
        } else if ratio <= 0.36 {
            score -= 0.18;
        }

        // Topological tie-breakers separating 0/6/8/9 cleanly even at 720p/1080p small text.
        let mid_bar = ((bits[5] & 0x3C).count_ones() + (bits[6] & 0x3C).count_ones()) as i32;
        let upper_left = ((bits[2] >> 5).count_ones() + (bits[3] >> 5).count_ones()) as i32;
        let lower_left = ((bits[8] >> 5).count_ones() + (bits[9] >> 5).count_ones()) as i32;
        let upper_right = ((bits[2] & 0x07).count_ones() + (bits[3] & 0x07).count_ones()) as i32;
        let lower_right = ((bits[8] & 0x07).count_ones() + (bits[9] & 0x07).count_ones()) as i32;
        match tmpl.digit {
            0 => {
                if mid_bar == 0
                    && upper_left >= 2
                    && lower_left >= 2
                    && upper_right >= 2
                    && lower_right >= 2
                {
                    score += 0.08;
                } else if mid_bar >= 4 {
                    score -= 0.10;
                }
            }
            8 if mid_bar >= 4
                && upper_left >= 2
                && lower_left >= 2
                && upper_right >= 2
                && lower_right >= 2 =>
            {
                score += 0.07;
            }
            6 if lower_left >= 2 && lower_right >= 2 && upper_right <= 1 => {
                score += 0.07;
            }
            9 if upper_left >= 2 && upper_right >= 2 && lower_left <= 1 => {
                score += 0.07;
            }
            3 if upper_left <= 1
                && lower_left <= 1
                && mid_bar >= 2
                && upper_right >= 2
                && lower_right >= 2 =>
            {
                score += 0.06;
            }
            _ => {}
        }

        if score > best_score {
            best_score = score;
            best_digit = tmpl.digit;
        }
    }

    if best_score >= 0.56 {
        Some((best_digit, best_score))
    } else {
        None
    }
}

/// Read an unsigned integer from a single horizontal text box (`thresh` separates bright digits).
fn read_uint_in_box(
    img: RgbView<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    thresh: u8,
    max_digits: usize,
) -> Option<u32> {
    let glyphs = segment_glyphs(img, x0, y0, x1, y1, thresh);
    if glyphs.is_empty() {
        return None;
    }
    let max_h = glyphs.iter().map(GlyphBox::height).max().unwrap_or(0);
    if max_h < 7 {
        return None;
    }
    let min_h = (max_h * 6) / 10;
    let mut val = 0_u32;
    let mut count = 0_usize;
    for g in &glyphs {
        if g.height() < min_h {
            continue;
        }
        let (d, _) = classify_digit(g)?;
        val = val.checked_mul(10)?.checked_add(u32::from(d))?;
        count += 1;
        if count > max_digits {
            return None;
        }
    }
    (count > 0).then_some(val)
}

/// Convert a global `NormRect` (`0..1` of full Valorant client) into pixel coordinates inside a
/// cropped buffer that itself corresponds to `crop_norm`.
fn sub_rect_in_crop(
    sub: NormRect,
    crop_norm: NormRect,
    crop_w: usize,
    crop_h: usize,
) -> (usize, usize, usize, usize) {
    let cw = (crop_norm.x1 - crop_norm.x0).max(1e-5);
    let ch = (crop_norm.y1 - crop_norm.y0).max(1e-5);
    let rx0 = ((sub.x0 - crop_norm.x0) / cw).clamp(0.0, 1.0);
    let ry0 = ((sub.y0 - crop_norm.y0) / ch).clamp(0.0, 1.0);
    let rx1 = ((sub.x1 - crop_norm.x0) / cw).clamp(rx0, 1.0);
    let ry1 = ((sub.y1 - crop_norm.y0) / ch).clamp(ry0, 1.0);
    NormRect::new(rx0, ry0, rx1, ry1).to_pixels(crop_w, crop_h)
}

/// Parse Valorant's bottom replay control bar from a crop corresponding to `crop_norm`
/// (pass `NormRect::new(0.0, 0.0, 1.0, 1.0)` when analyzing a full `16:9` screenshot).
#[must_use]
pub fn parse_replay_bar(img: RgbView<'_>, crop_norm: NormRect) -> Option<ReplayBarObservation> {
    // 1. Verify the signature solid dark-slate replay bar background (`RGB ≈ (23, 29, 37)`)
    //    is actually visible on screen (not hidden by user or obscured by another window).
    let (bx0, by0, bx1, by1) = sub_rect_in_crop(
        NormRect::new(0.227, 0.790, 0.780, 0.838),
        crop_norm,
        img.width,
        img.height,
    );
    let bw = bx1.saturating_sub(bx0);
    let bh = by1.saturating_sub(by0);
    if bw < 80 || bh < 10 {
        return None;
    }
    let step_x = (bw / 64).max(1);
    let step_y = (bh / 8).max(1);
    let mut total = 0_u32;
    let mut dark_slate = 0_u32;
    let mut y = by0;
    while y < by1 {
        let mut x = bx0;
        while x < bx1 {
            let [r, g, b] = img.pixel(x, y);
            total += 1;
            if (10..=48).contains(&r)
                && (14..=56).contains(&g)
                && (18..=68).contains(&b)
                && b >= r.saturating_sub(4)
            {
                dark_slate += 1;
            }
            x += step_x;
        }
        y += step_y;
    }
    if total == 0 || (dark_slate * 100) / total < 42 {
        return None;
    }

    // 2. Play (`▶`) vs Pause (`||`) icon at `x = 0.2328..0.2464, y = 0.8028..0.8269`.
    let (px0, py0, px1, py1) = sub_rect_in_crop(
        NormRect::new(0.2328, 0.8028, 0.2464, 0.8269),
        crop_norm,
        img.width,
        img.height,
    );
    let playing = detect_pause_icon_two_bars(img, px0, py0, px1, py1);

    // 3. Exact elapsed match time `HH:MM:SS` at `x = 0.280..0.319, y = 0.805..0.826`.
    //    Solid `#171D25` background (`luma ≈ 30`) with `#6C737B` digits (`luma ≈ 110`): threshold `60`.
    //    Stopped cleanly at `0.319` (`612 px` at 1080p) before the `/` separator (`620 px`) so `/`
    //    can never accidentally be classified as a `1` if any digit drops.
    let (tx0, ty0, tx1, ty1) = sub_rect_in_crop(
        NormRect::new(0.280, 0.805, 0.319, 0.826),
        crop_norm,
        img.width,
        img.height,
    );
    let elapsed_secs = parse_hh_mm_ss(img, tx0, ty0, tx1, ty1, 60);

    // 4. Current round `R / N` at `x = 0.478..0.522, y = 0.802..0.830`.
    let (rx0, ry0, rx1, ry1) = sub_rect_in_crop(
        NormRect::new(0.477, 0.802, 0.523, 0.830),
        crop_norm,
        img.width,
        img.height,
    );
    let round_number = parse_round_numerator(img, rx0, ry0, rx1, ry1, 115);

    // 5. Speed multiplier (`0.1x`, `0.25x`, `0.5x`, `1.0x`, `2.0x`, `4.0x`, `8.0x`) at `x = 0.646..0.676`.
    let (sx0, sy0, sx1, sy1) = sub_rect_in_crop(
        NormRect::new(0.646, 0.804, 0.676, 0.825),
        crop_norm,
        img.width,
        img.height,
    );
    let speed_mul = parse_speed_label(img, sx0, sy0, sx1, sy1, 110);

    // 6. Zero-OCR white timeline playhead marker position (`x = 0.2167..0.7833, y = 0.772..0.790`).
    let playhead_frac = detect_timeline_playhead_frac(img, crop_norm);

    Some(ReplayBarObservation {
        playing,
        elapsed_secs,
        round_number,
        speed_mul,
        playhead_frac,
    })
}

/// Locate the bright white vertical playhead stem sweeping across Valorant's replay timeline bar
/// (`x = 0.2167..0.7833, y = 0.772..0.790`), returning its normalized `0.0..=1.0` match progress.
fn detect_timeline_playhead_frac(img: RgbView<'_>, crop_norm: NormRect) -> Option<f32> {
    let (tx0, ty0, tx1, ty1) = sub_rect_in_crop(
        NormRect::new(0.2167, 0.772, 0.7833, 0.790),
        crop_norm,
        img.width,
        img.height,
    );
    let tw = tx1.saturating_sub(tx0);
    let th = ty1.saturating_sub(ty0);
    if tw < 120 || th < 6 {
        return None;
    }
    // The playhead stem is a narrow (1..3 px wide) FULL-height bright-white bar spanning all rows
    // (`top` AND `bottom` halves), distinguishing it cleanly from the `⇄` halftime box & `✦` star.
    let mut best_x: Option<usize> = None;
    let mut best_score = 0_u32;
    let mid_y = ty0 + th / 2;
    for x in tx0..tx1 {
        let mut top_w = 0_u32;
        let mut bot_w = 0_u32;
        for y in ty0..ty1 {
            let [r, g, b] = img.pixel(x, y);
            if r >= 205 && g >= 205 && b >= 205 {
                if y < mid_y {
                    top_w += 1;
                } else {
                    bot_w += 1;
                }
            }
        }
        let total = top_w + bot_w;
        if top_w >= (th as u32 / 3).max(2)
            && bot_w >= (th as u32 / 3).max(2)
            && total * 10 >= th as u32 * 7
            && total > best_score
        {
            // Verify it's a thin vertical line (not a wide white flash/box > 6 px wide).
            let mut wide = 0_u32;
            for dx in 1..=5_usize {
                if x + dx < tx1 {
                    let [r, g, b] = img.pixel(x + dx, mid_y);
                    if r >= 205 && g >= 205 && b >= 205 {
                        wide += 1;
                    }
                }
            }
            if wide <= 3 {
                best_score = total;
                best_x = Some(x);
            }
        }
    }
    let px = best_x?;
    Some(((px.saturating_sub(tx0)) as f32 / tw.saturating_sub(1).max(1) as f32).clamp(0.0, 1.0))
}

fn detect_pause_icon_two_bars(
    img: RgbView<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) -> bool {
    let glyphs = segment_glyphs(img, x0, y0, x1, y1, 115);
    // Pause icon (`||`) splits cleanly into 2 tall vertical bars of similar height (`>= 2` segments).
    let tall: Vec<&GlyphBox> = glyphs
        .iter()
        .filter(|g| g.height() >= (y1.saturating_sub(y0) * 4) / 10)
        .collect();
    if tall.len() == 2 {
        let gap = tall[1].x0.saturating_sub(tall[0].x1);
        return gap >= 2;
    }
    false
}

fn parse_hh_mm_ss(
    img: RgbView<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    thresh: u8,
) -> Option<u32> {
    let glyphs = segment_glyphs(img, x0, y0, x1, y1, thresh);
    // Expected: `H H : M M : S S` (8 segments: 6 digits + 2 colons).
    let mut digits: Vec<u8> = Vec::with_capacity(6);
    let mut colons = 0_u8;
    for g in &glyphs {
        if g.is_colon() {
            colons += 1;
            continue;
        }
        if g.height() < 6 {
            continue;
        }
        if let Some((d, _)) = classify_digit(g) {
            digits.push(d);
        }
        if digits.len() == 6 {
            break;
        }
    }
    if digits.len() == 6 && colons >= 2 {
        let h = u32::from(digits[0]) * 10 + u32::from(digits[1]);
        let m = u32::from(digits[2]) * 10 + u32::from(digits[3]);
        let s = u32::from(digits[4]) * 10 + u32::from(digits[5]);
        if h <= 3 && m < 60 && s < 60 {
            return Some(h * 3600 + m * 60 + s);
        }
    }
    None
}

fn parse_round_numerator(
    img: RgbView<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    thresh: u8,
) -> Option<u32> {
    let glyphs = segment_glyphs(img, x0, y0, x1, y1, thresh);
    if glyphs.len() < 3 {
        return None;
    }
    let slash_idx = glyphs.iter().position(GlyphBox::is_slash)?;
    if slash_idx == 0 || slash_idx > 2 {
        return None;
    }
    let mut round = 0_u32;
    for g in &glyphs[..slash_idx] {
        let (d, _) = classify_digit(g)?;
        round = round * 10 + u32::from(d);
    }
    (1..=40).contains(&round).then_some(round)
}

fn parse_speed_label(
    img: RgbView<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    thresh: u8,
) -> Option<f32> {
    let glyphs = segment_glyphs(img, x0, y0, x1, y1, thresh);
    if glyphs.is_empty() {
        return None;
    }
    let line_y0 = glyphs.iter().map(|g| g.y0).min().unwrap_or(0);
    let line_h = glyphs.iter().map(GlyphBox::height).max().unwrap_or(0);
    if line_h < 6 {
        return None;
    }
    let mut digits = Vec::new();
    let mut has_dot = false;
    for g in &glyphs {
        if g.is_dot(line_y0, line_h) {
            has_dot = true;
            continue;
        }
        // Stop before trailing `x` or caret triangle (shorter height than digits).
        if g.height() * 10 < line_h * 8 {
            break;
        }
        if let Some((d, _)) = classify_digit(g) {
            digits.push(d);
            if digits.len() >= 3 {
                break;
            }
        } else if !digits.is_empty() {
            break;
        }
    }
    let raw = match (digits.as_slice(), has_dot) {
        ([0, 1], true) => 0.1,
        ([0, 2, 5], true) => 0.25,
        ([0, 5], true) => 0.5,
        ([1, 0], true) | ([1], false) => 1.0,
        ([2, 0], true) | ([2], false) => 2.0,
        ([4, 0], true) | ([4], false) => 4.0,
        ([8, 0], true) | ([8], false) => 8.0,
        _ => return None,
    };
    Some(raw)
}

/// Parse Valorant's top-center scoreboard (`Left Score | M:SS Clock / Spike | Right Score`)
/// from a crop corresponding to `crop_norm`.
#[must_use]
pub fn parse_top_scoreboard(
    img: RgbView<'_>,
    crop_norm: NormRect,
) -> Option<TopScoreboardObservation> {
    let (lx0, ly0, lx1, ly1) = sub_rect_in_crop(
        NormRect::new(0.416, 0.031, 0.448, 0.060),
        crop_norm,
        img.width,
        img.height,
    );
    let (rx0, ry0, rx1, ry1) = sub_rect_in_crop(
        NormRect::new(0.552, 0.031, 0.584, 0.060),
        crop_norm,
        img.width,
        img.height,
    );
    let (cx0, cy0, cx1, cy1) = sub_rect_in_crop(
        NormRect::new(0.479, 0.026, 0.521, 0.060),
        crop_norm,
        img.width,
        img.height,
    );

    let left_score = read_uint_in_box(img, lx0, ly0, lx1, ly1, 185, 2).filter(|&s| s <= 25);
    let right_score = read_uint_in_box(img, rx0, ry0, rx1, ry1, 185, 2).filter(|&s| s <= 25);

    // Check if the center clock shows the pulsing red Spike icon.
    let mut red_px = 0_u32;
    let mut total_px = 0_u32;
    for y in cy0..cy1 {
        for x in cx0..cx1 {
            let [r, g, b] = img.pixel(x, y);
            total_px += 1;
            if r >= 175 && r.saturating_sub(g) >= 65 && r.saturating_sub(b) >= 65 {
                red_px += 1;
            }
        }
    }
    let spike_planted = total_px > 0 && (red_px * 100) / total_px >= 12;

    let clock_secs = if spike_planted {
        None
    } else {
        parse_m_ss(img, cx0, cy0, cx1, cy1, 185)
    };

    if left_score.is_none() && right_score.is_none() && clock_secs.is_none() && !spike_planted {
        return None;
    }

    Some(TopScoreboardObservation {
        left_score,
        right_score,
        clock_secs,
        spike_planted,
    })
}

fn parse_m_ss(
    img: RgbView<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    thresh: u8,
) -> Option<u32> {
    let glyphs = segment_glyphs(img, x0, y0, x1, y1, thresh);
    let mut digits = Vec::with_capacity(3);
    let mut saw_colon = false;
    for g in &glyphs {
        if g.is_colon() {
            saw_colon = true;
            continue;
        }
        if g.height() < 8 {
            continue;
        }
        let (d, _) = classify_digit(g)?;
        digits.push(d);
    }
    if saw_colon && digits.len() == 3 {
        let m = u32::from(digits[0]);
        let s = u32::from(digits[1]) * 10 + u32::from(digits[2]);
        if m <= 1 && s < 60 {
            return Some(m * 60 + s);
        }
    }
    None
}

/// Detect which team side (`Left` = Teal/Cyan vs `Right` = Red/Coral) is currently spectated
/// by inspecting ONLY the upper-left & upper-right backdrop corners of the bottom-left portrait
/// (never occluded by agent shoulders/clothing like Chamber's coat or Clove's jacket).
#[must_use]
pub fn detect_bottom_left_team_side(bl_img: RgbView<'_>, bl_norm: NormRect) -> Option<HudTeamSide> {
    let corners = [
        NormRect::new(0.0167, 0.7375, 0.0242, 0.7555),
        NormRect::new(0.0494, 0.7375, 0.0568, 0.7555),
    ];
    let mut teal_votes = 0_u32;
    let mut red_votes = 0_u32;
    let mut teal_sum = 0.0_f32;
    let mut red_sum = 0.0_f32;
    let mut count = 0_u32;

    for corner in corners {
        let (x0, y0, x1, y1) = sub_rect_in_crop(corner, bl_norm, bl_img.width, bl_img.height);
        for y in y0..y1 {
            for x in x0..x1 {
                let [r, g, b] = bl_img.pixel(x, y);
                let rf = f32::from(r);
                let gf = f32::from(g);
                let bf = f32::from(b);
                let gb = 0.5 * (gf + bf);
                let teal_ex = gb - rf;
                let red_ex = rf - gb;
                teal_sum += teal_ex;
                red_sum += red_ex;
                count += 1;
                if g >= 105 && b >= 95 && teal_ex >= 20.0 {
                    teal_votes += 1;
                } else if r >= 135 && red_ex >= 28.0 && r > g.saturating_add(25) {
                    red_votes += 1;
                }
            }
        }
    }

    if count == 0 {
        return None;
    }
    let avg_teal = teal_sum / count as f32;
    let avg_red = red_sum / count as f32;
    if (teal_votes >= 12 && teal_votes > red_votes * 2) || (avg_teal >= 24.0 && teal_votes >= 6) {
        Some(HudTeamSide::Left)
    } else if (red_votes >= 12 && red_votes > teal_votes * 2) || (avg_red >= 28.0 && red_votes >= 6)
    {
        Some(HudTeamSide::Right)
    } else {
        None
    }
}

/// Identify the currently spectated agent by matching the 4 bottom-center `C | Q | E | X` HUD
/// skill icons against the official embedded 28×28 alpha-mask atlas for `candidate_agents`.
#[must_use]
pub fn match_spectated_agent_by_ability_bar(
    ab_img: RgbView<'_>,
    ab_norm: NormRect,
    bl_side: Option<HudTeamSide>,
    candidate_agents: &[&str],
) -> Option<SpectatedAbilityMatch> {
    if candidate_agents.is_empty() {
        return None;
    }
    // Exact centers of Valorant's 4 ability icons (`C, Q, E, X`) at 16:9 (`789, 902, 1015, 1128 / 1920`).
    const SLOT_CENTERS_X: [f32; 4] = [0.4109, 0.4698, 0.5286, 0.5875];
    const HALF_W: f32 = 0.0145;
    const Y0: f32 = 0.9080;
    const Y1: f32 = 0.9585;

    let mut hud_patches: [[f32; 28 * 28]; 4] = [[0.0; 28 * 28]; 4];
    let mut hud_weights = [0.0_f32; 4];

    for (si, &cx) in SLOT_CENTERS_X.iter().enumerate() {
        let (x0, y0, x1, y1) = sub_rect_in_crop(
            NormRect::new(cx - HALF_W, Y0, cx + HALF_W, Y1),
            ab_norm,
            ab_img.width,
            ab_img.height,
        );
        let rw = x1.saturating_sub(x0);
        let rh = y1.saturating_sub(y0);
        if rw < 10 || rh < 10 {
            continue;
        }
        // Sample `28×28` luma patch, estimate dark backdrop from 25th percentile, isolate bright icon strokes.
        let mut raw = [0.0_f32; 28 * 28];
        let mut sorted = Vec::with_capacity(28 * 28);
        for gy in 0..28 {
            let sy = y0 + ((gy * rh + rh / 2) / 28).min(rh - 1);
            for gx in 0..28 {
                let sx = x0 + ((gx * rw + rw / 2) / 28).min(rw - 1);
                let l = f32::from(ab_img.luma(sx, sy));
                raw[gy * 28 + gx] = l;
                sorted.push(l);
            }
        }
        sorted.sort_by(|a, b| a.total_cmp(b));
        let bg = sorted[sorted.len() / 4];
        let peak = sorted[sorted.len().saturating_sub(12)];
        let contrast = (peak - bg).max(0.0);
        if contrast < 18.0 {
            continue;
        }

        let mut mean = 0.0_f32;
        for i in 0..(28 * 28) {
            let v = (raw[i] - bg - 6.0).max(0.0);
            hud_patches[si][i] = v;
            mean += v;
        }
        mean /= (28 * 28) as f32;
        let mut norm_sq = 0.0_f32;
        for v in &mut hud_patches[si] {
            *v -= mean;
            norm_sq += *v * *v;
        }
        let norm = norm_sq.sqrt();
        if norm > 1e-3 {
            for v in &mut hud_patches[si] {
                *v /= norm;
            }
            // Bright ready/active icons carry stronger weight than heavily dimmed empty charges.
            hud_weights[si] = (contrast / 95.0).clamp(0.25, 1.5);
        }
    }

    let total_w: f32 = hud_weights.iter().sum();
    if total_w < 0.35 {
        return None;
    }

    // Deduplicate candidate agent names (case-insensitively) so two Yorus don't zero the margin.
    let unique_agents = dedup_agents_ascii(candidate_agents);

    let mut top = TopTwo::new();

    for &ag in &unique_agents {
        let Some(icons) = lookup_agent_icons(ag) else {
            continue;
        };
        let mut score_sum = 0.0_f32;
        for (si, icon) in icons.iter().enumerate() {
            let w = hud_weights[si];
            if w <= 0.0 || icon.alpha.len() != 28 * 28 {
                continue;
            }
            // Zero-mean unit-norm correlation against the embedded official icon mask.
            let mut mean = 0.0_f32;
            for &a in icon.alpha {
                mean += f32::from(a);
            }
            mean /= (28 * 28) as f32;
            let mut dot = 0.0_f32;
            let mut t_norm_sq = 0.0_f32;
            for (i, &a) in icon.alpha.iter().enumerate() {
                let tv = f32::from(a) - mean;
                t_norm_sq += tv * tv;
                dot += hud_patches[si][i] * tv;
            }
            let t_norm = t_norm_sq.sqrt();
            if t_norm > 1e-3 {
                score_sum += w * (dot / t_norm);
            }
        }
        top.push(ag, score_sum / total_w);
    }

    let (agent, best_score, margin) = top.finish()?;
    if best_score >= 0.22 && margin >= 0.035 {
        Some(SpectatedAbilityMatch {
            side: bl_side,
            agent_name: agent.to_string(),
            margin,
        })
    } else {
        None
    }
}

/// Identify the currently spectated agent directly from the **opaque bottom-left HUD portrait**
/// (`x = 0.0161..0.0573, y = 0.7361..0.8093`) matched against ALL unique agents in the match using
/// the official embedded `20×20` Riot `displayIcon` portrait atlas.
///
/// Never filters out agents using a guessed team side — instead attaches `side = detect_bottom_left_team_side`
/// so unique agents lock cleanly even if teams switch sides, and mirror agents disambiguate via `side`.
#[must_use]
pub fn match_spectated_agent_by_portrait(
    bl_img: RgbView<'_>,
    bl_norm: NormRect,
    all_candidates: &[&str],
) -> Option<SpectatedPortraitAgentMatch> {
    let side = detect_bottom_left_team_side(bl_img, bl_norm);
    let (bx0, by0, bx1, by1) = sub_rect_in_crop(
        NormRect::new(0.0161, 0.7361, 0.0573, 0.8093),
        bl_norm,
        bl_img.width,
        bl_img.height,
    );
    if bx1 <= bx0 + 14 || by1 <= by0 + 14 {
        return None;
    }
    let patch = downsample_rgb::<20, 400>(bl_img, bx0, by0, bx1, by1, false);

    let unique = dedup_agents_ascii(all_candidates);
    if unique.is_empty() {
        return None;
    }

    let mut top = TopTwo::new();

    for &ag in &unique {
        let Some(tmpl) = lookup_agent_portrait(ag) else {
            continue;
        };
        let s_norm = portrait_zncc_masked(&patch, tmpl, false);
        let s_flip = portrait_zncc_masked(&patch, tmpl, true);
        top.push(ag, s_norm.max(s_flip));
    }

    let (agent, best_score, margin) = top.finish()?;
    if best_score >= 0.40 && margin >= 0.09 {
        Some(SpectatedPortraitAgentMatch {
            side,
            agent_name: agent.to_string(),
            score: best_score,
            margin,
        })
    } else {
        None
    }
}

const TOP_BAR_LEFT_X: f32 = 0.2328;
const TOP_BAR_RIGHT_X: f32 = 0.6104;
const TOP_BAR_STEP_X: f32 = 0.034_375;
const TOP_BAR_PORTRAIT_W: f32 = 0.019_8;

fn dedup_agents_ascii<'a>(candidates: &[&'a str]) -> Vec<&'a str> {
    let mut unique: Vec<&'a str> = Vec::with_capacity(candidates.len());
    for &ag in candidates {
        if !unique.iter().any(|u| u.eq_ignore_ascii_case(ag)) {
            unique.push(ag);
        }
    }
    unique
}

struct TopTwo<'a> {
    best: Option<&'a str>,
    best_score: f32,
    second_score: f32,
}

impl<'a> TopTwo<'a> {
    fn new() -> Self {
        Self {
            best: None,
            best_score: -2.0,
            second_score: -2.0,
        }
    }

    fn push(&mut self, item: &'a str, score: f32) {
        if score > self.best_score {
            self.second_score = self.best_score;
            self.best_score = score;
            self.best = Some(item);
        } else if score > self.second_score {
            self.second_score = score;
        }
    }

    fn finish(self) -> Option<(&'a str, f32, f32)> {
        let item = self.best?;
        let margin = if self.second_score > -1.5 {
            self.best_score - self.second_score
        } else {
            self.best_score
        };
        Some((item, self.best_score, margin))
    }
}

fn sample_top_bar_side_patches(
    top_img: RgbView<'_>,
    top_norm: NormRect,
    base_x: f32,
) -> Vec<(usize, [[f32; 3]; 400])> {
    let mut patches = Vec::with_capacity(5);
    for slot_i in 0..5_usize {
        let px0_n = base_x + slot_i as f32 * TOP_BAR_STEP_X;
        let (tx0, ty0, tx1, ty1) = sub_rect_in_crop(
            NormRect::new(px0_n, 0.0241, px0_n + TOP_BAR_PORTRAIT_W, 0.0685),
            top_norm,
            top_img.width,
            top_img.height,
        );
        if tx1 > tx0 + 6 && ty1 > ty0 + 6 {
            patches.push((
                slot_i,
                downsample_rgb::<20, 400>(top_img, tx0, ty0, tx1, ty1, false),
            ));
        }
    }
    patches
}

fn greedy_assign_top_bar_portraits(
    patches: &[(usize, [[f32; 3]; 400])],
    candidates: &[&str],
    min_score: Option<f32>,
) -> Vec<(f32, usize, usize)> {
    let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
    for &(slot_i, ref patch) in patches {
        for (ci, &ag) in candidates.iter().enumerate() {
            if let Some(tmpl) = lookup_agent_portrait(ag) {
                let s = portrait_zncc_masked(patch, tmpl, false)
                    .max(portrait_zncc_masked(patch, tmpl, true));
                if min_score.is_none_or(|min_s| s >= min_s) {
                    pairs.push((s, slot_i, ci));
                }
            }
        }
    }
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut slot_used = [false; 5];
    let mut cand_used = vec![false; candidates.len()];
    let mut assigned = Vec::new();
    for (s, slot_i, ci) in pairs {
        if !slot_used[slot_i] && !cand_used[ci] {
            slot_used[slot_i] = true;
            cand_used[ci] = true;
            assigned.push((s, slot_i, ci));
        }
    }
    assigned
}

/// Measure from the opaque upper backdrop corners of the 5 Left vs 5 Right top-bar portraits
/// whether the Left team is currently colored **Red** (`Some(true)` — Attackers, e.g. 2nd half
/// Rounds 13–24) or **Teal** (`Some(false)` — Defenders, e.g. 1st half Rounds 1–12).
///
/// Uses the Left-minus-Right `red_ex` differential across all 10 opaque portrait frames so warm
/// or cool map sky lighting cancels out cleanly.
#[must_use]
pub fn detect_top_bar_left_is_red(top_img: RgbView<'_>, top_norm: NormRect) -> Option<bool> {
    const STEP_X: f32 = 0.034_375;
    const PORTRAIT_W: f32 = 0.019_8;

    let side_red_ex = |base_x: f32| -> Option<f32> {
        let mut sum = 0.0_f32;
        let mut n = 0_u32;
        for slot_i in 0..5_usize {
            let px0_n = base_x + slot_i as f32 * STEP_X;
            let (tx0, ty0, tx1, ty1) = sub_rect_in_crop(
                NormRect::new(px0_n, 0.0241, px0_n + PORTRAIT_W, 0.0325),
                top_norm,
                top_img.width,
                top_img.height,
            );
            if tx1 <= tx0 || ty1 <= ty0 {
                continue;
            }
            for y in ty0..ty1 {
                for x in tx0..tx1 {
                    let [r, g, b] = top_img.pixel(x, y);
                    let gb = 0.5 * (f32::from(g) + f32::from(b));
                    sum += f32::from(r) - gb;
                    n += 1;
                }
            }
        }
        (n >= 40).then_some(sum / n as f32)
    };

    let left_red = side_red_ex(0.2328)?;
    let right_red = side_red_ex(0.6104)?;
    let diff = left_red - right_red;
    if diff >= 14.0 && left_red >= 5.0 {
        Some(true)
    } else if -diff >= 14.0 && right_red >= 5.0 {
        Some(false)
    } else {
        None
    }
}

/// Measure directly from the 10 top-bar portraits whether `"Blue"` or `"Red"` is currently shown on
/// the Left side of Valorant's replay HUD, by comparing Hypothesis A (`Left=Blue, Right=Red`)
/// against Hypothesis B (`Left=Red, Right=Blue`) via our official `20×20` Riot `displayIcon` atlas.
///
/// Works regardless of which team the local player is on, works across Round 13 side switches, and
/// works when watching someone else's downloaded `.vrf` replay.
#[must_use]
pub fn detect_top_bar_left_team(
    top_img: RgbView<'_>,
    top_norm: NormRect,
    blue_agents: &[&str],
    red_agents: &[&str],
) -> Option<String> {
    if blue_agents.is_empty() || red_agents.is_empty() {
        return None;
    }

    let left_patches = sample_top_bar_side_patches(top_img, top_norm, TOP_BAR_LEFT_X);
    let right_patches = sample_top_bar_side_patches(top_img, top_norm, TOP_BAR_RIGHT_X);
    if left_patches.len() < 3 || right_patches.len() < 3 {
        return None;
    }

    let side_assignment_score = |patches: &[(usize, [[f32; 3]; 400])], team: &[&str]| -> f32 {
        greedy_assign_top_bar_portraits(patches, team, None)
            .into_iter()
            .map(|(s, _, _)| s.max(0.0))
            .sum()
    };

    let score_blue_left = side_assignment_score(&left_patches, blue_agents)
        + side_assignment_score(&right_patches, red_agents);
    let score_red_left = side_assignment_score(&left_patches, red_agents)
        + side_assignment_score(&right_patches, blue_agents);

    let diff = score_blue_left - score_red_left;
    if diff >= 0.35 && score_blue_left >= 2.2 {
        Some("Blue".into())
    } else if -diff >= 0.35 && score_red_left >= 2.2 {
        Some("Red".into())
    } else {
        None
    }
}

/// Identify all 10 top-bar agent portraits (`0..=4` Left team, `5..=9` Right team) directly
/// against the official embedded `20×20` Riot `displayIcon` atlas using greedy 1-to-1 assignment
/// per side so Valorant's true visual HUD slot order is known without ever guessing `PlayerId` order.
#[must_use]
pub fn identify_top_bar_agents(
    top_img: RgbView<'_>,
    top_norm: NormRect,
    left_candidates: &[&str],
    right_candidates: &[&str],
) -> [Option<String>; 10] {
    let mut out: [Option<String>; 10] = Default::default();

    for (base_x, offset, candidates) in [
        (TOP_BAR_LEFT_X, 0_usize, left_candidates),
        (TOP_BAR_RIGHT_X, 5_usize, right_candidates),
    ] {
        let unique = dedup_agents_ascii(candidates);
        if unique.is_empty() {
            continue;
        }
        let patches = sample_top_bar_side_patches(top_img, top_norm, base_x);
        for (_, slot_i, ci) in greedy_assign_top_bar_portraits(&patches, &unique, Some(0.25)) {
            out[offset + slot_i] = Some(unique[ci].to_string());
        }
    }
    out
}

fn downsample_rgb<const N: usize, const NN: usize>(
    img: RgbView<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    flip_x: bool,
) -> [[f32; 3]; NN] {
    debug_assert_eq!(N * N, NN);
    let mut out = [[0.0_f32; 3]; NN];
    let w = x1.saturating_sub(x0).max(1);
    let h = y1.saturating_sub(y0).max(1);
    for gy in 0..N {
        let sy = y0 + ((gy * h + h / 2) / N).min(h - 1);
        for gx in 0..N {
            let src_gx = if flip_x { N - 1 - gx } else { gx };
            let sx = x0 + ((src_gx * w + w / 2) / N).min(w - 1);
            let [r, g, b] = img.pixel(sx, sy);
            out[gy * N + gx] = [f32::from(r), f32::from(g), f32::from(b)];
        }
    }
    out
}

fn portrait_zncc_masked(hud: &[[f32; 3]; 400], tmpl: AgentPortraitRef, flip_x: bool) -> f32 {
    if tmpl.size != 20 || tmpl.rgba.len() != 400 * 4 {
        return -1.0;
    }
    let mut count = 0_u32;
    let mut sum_a = 0.0_f32;
    let mut sum_b = 0.0_f32;
    for gy in 0..20 {
        for gx in 0..20 {
            let tgx = if flip_x { 19 - gx } else { gx };
            let ti = (gy * 20 + tgx) * 4;
            if tmpl.rgba[ti + 3] <= 180 {
                continue;
            }
            let h = hud[gy * 20 + gx];
            sum_a += h[0] + h[1] + h[2];
            sum_b += f32::from(tmpl.rgba[ti])
                + f32::from(tmpl.rgba[ti + 1])
                + f32::from(tmpl.rgba[ti + 2]);
            count += 3;
        }
    }
    if count < 60 {
        return -1.0;
    }
    let mean_a = sum_a / count as f32;
    let mean_b = sum_b / count as f32;
    let mut dot = 0.0_f32;
    let mut na_sq = 0.0_f32;
    let mut nb_sq = 0.0_f32;
    for gy in 0..20 {
        for gx in 0..20 {
            let tgx = if flip_x { 19 - gx } else { gx };
            let ti = (gy * 20 + tgx) * 4;
            if tmpl.rgba[ti + 3] <= 180 {
                continue;
            }
            let h = hud[gy * 20 + gx];
            for ch in 0..3 {
                let da = h[ch] - mean_a;
                let db = f32::from(tmpl.rgba[ti + ch]) - mean_b;
                dot += da * db;
                na_sq += da * da;
                nb_sq += db * db;
            }
        }
    }
    let denom = (na_sq * nb_sq).sqrt();
    if denom > 1e-4 { dot / denom } else { -1.0 }
}

/// Match the bottom-left spectated agent portrait (`bl_img`, `bl_norm`) against the 10 top-bar
/// agent portraits (`top_img`, `top_norm`), using upper-corner Teal/Red detection and mirroring
/// right-team portraits so both Blue and Red sides match accurately.
#[must_use]
pub fn match_spectated_portrait(
    top_img: RgbView<'_>,
    top_norm: NormRect,
    bl_img: RgbView<'_>,
    bl_norm: NormRect,
) -> Option<SpectatedPortraitObservation> {
    let side = detect_bottom_left_team_side(bl_img, bl_norm)?;

    let (bx0, by0, bx1, by1) = sub_rect_in_crop(
        NormRect::new(0.0161, 0.7361, 0.0573, 0.8093),
        bl_norm,
        bl_img.width,
        bl_img.height,
    );
    let bw = bx1.saturating_sub(bx0);
    let bh = by1.saturating_sub(by0);
    if bw < 16 || bh < 16 {
        return None;
    }

    let border = (bw / 10).clamp(2, 5);
    let bl_patch = downsample_rgb::<16, 256>(
        bl_img,
        bx0 + border,
        by0 + border,
        bx1 - border,
        by1 - border,
        false,
    );

    let mut best_slot = 0_u8;
    let mut best_mse = f32::MAX;
    let mut second_mse = f32::MAX;

    let (base_x, team_offset, flip_x) = match side {
        HudTeamSide::Left => (TOP_BAR_LEFT_X, 0_u8, false),
        HudTeamSide::Right => (TOP_BAR_RIGHT_X, 5_u8, true),
    };

    for i in 0..5_u8 {
        let px0_n = base_x + f32::from(i) * TOP_BAR_STEP_X;
        let (tx0, ty0, tx1, ty1) = sub_rect_in_crop(
            NormRect::new(px0_n, 0.0241, px0_n + TOP_BAR_PORTRAIT_W, 0.0685),
            top_norm,
            top_img.width,
            top_img.height,
        );
        if tx1 <= tx0 + 4 || ty1 <= ty0 + 4 {
            continue;
        }
        let top_patch = downsample_rgb::<16, 256>(top_img, tx0, ty0, tx1, ty1, flip_x);
        let mse = patch_mse(&bl_patch, &top_patch);
        if mse < best_mse {
            second_mse = best_mse;
            best_mse = mse;
            best_slot = i;
        } else if mse < second_mse {
            second_mse = mse;
        }
    }

    if best_mse >= f32::MAX / 2.0 || best_mse <= 0.001 {
        return None;
    }
    let margin_ratio = if second_mse < f32::MAX / 2.0 {
        second_mse / best_mse
    } else {
        1.0
    };

    Some(SpectatedPortraitObservation {
        side,
        team_slot: best_slot,
        visual_slot: team_offset + best_slot,
        margin_ratio,
    })
}

fn patch_mse(a: &[[f32; 3]; 256], b: &[[f32; 3]; 256]) -> f32 {
    let mut sum = 0.0_f32;
    for i in 0..256 {
        let dr = a[i][0] - b[i][0];
        let dg = a[i][1] - b[i][1];
        let db = a[i][2] - b[i][2];
        sum += dr * dr + dg * dg + db * db;
    }
    sum / (256.0 * 3.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_digits_image(chars: &[&[&str]], fg: u8, bg: u8) -> (Vec<u8>, usize, usize) {
        let pad_x = 4;
        let gap = 3;
        let pad_y = 4;
        let h = 12 + pad_y * 2;
        let total_w: usize = pad_x * 2
            + chars.iter().map(|c| c[0].len()).sum::<usize>()
            + gap * chars.len().saturating_sub(1);
        let mut buf = vec![bg; total_w * h * 3];
        let mut cx = pad_x;
        for ch in chars {
            for (ry, row) in ch.iter().enumerate() {
                for (rx, b) in row.bytes().enumerate() {
                    if b == b'#' {
                        let idx = ((pad_y + ry) * total_w + cx + rx) * 3;
                        buf[idx] = fg;
                        buf[idx + 1] = fg;
                        buf[idx + 2] = fg;
                    }
                }
            }
            cx += ch[0].len() + gap;
        }
        (buf, total_w, h)
    }

    #[test]
    fn classifies_all_ten_digits_from_templates() {
        for tmpl in DIGIT_TEMPLATES {
            let mut mask = vec![false; 8 * 12];
            for r in 0..12 {
                for c in 0..8 {
                    mask[r * 8 + c] = (tmpl.rows[r] & (1 << (7 - c))) != 0;
                }
            }
            let (w, adj_mask) = if tmpl.narrow {
                let mut m = vec![false; 4 * 12];
                for r in 0..12 {
                    for c in 0..4 {
                        m[r * 4 + c] = mask[r * 8 + (c * 2)];
                    }
                }
                (4, m)
            } else {
                (8, mask)
            };
            let g = GlyphBox {
                x0: 0,
                x1: w,
                y0: 0,
                y1: 12,
                mask: adj_mask,
            };
            let (pred, score) = classify_digit(&g).expect("should classify digit");
            assert_eq!(
                pred, tmpl.digit,
                "misclassified template {} (score {score})",
                tmpl.digit
            );
        }
    }

    #[test]
    fn parses_synthetic_hh_mm_ss_and_m_ss() {
        let zero: &[&str] = &[
            "..####..", ".######.", "##....##", "##....##", "##....##", "##....##", "##....##",
            "##....##", "##....##", "##....##", ".######.", "..####..",
        ];
        let six: &[&str] = &[
            "...###..", "..####..", "..###...", ".###....", ".#####..", "#######.", "########",
            "###..###", "##....##", "###..###", "#######.", ".######.",
        ];
        let three: &[&str] = &[
            ".#####..", "#######.", "##...###", "......##", ".....###", "...####.", "...#####",
            "......##", "......##", "##....##", "#######.", ".######.",
        ];
        let eight: &[&str] = &[
            "..####..", ".######.", "##....##", "##....##", ".##..##.", ".######.", ".######.",
            "##....##", "##....##", "##....##", ".######.", "..####..",
        ];
        let colon: &[&str] = &[
            "..", "##", "##", "..", "..", "..", "..", "..", "..", "##", "##", "..",
        ];

        let (buf, w, h) =
            render_digits_image(&[zero, zero, colon, zero, zero, colon, zero, six], 110, 29);
        assert_eq!(
            parse_hh_mm_ss(RgbView::new(&buf, w, h), 0, 0, w, h, 60),
            Some(6)
        );

        let (buf2, w2, h2) = render_digits_image(&[zero, colon, three, eight], 235, 35);
        assert_eq!(
            parse_m_ss(RgbView::new(&buf2, w2, h2), 0, 0, w2, h2, 185),
            Some(38)
        );
    }

    #[test]
    fn detect_top_bar_left_is_red_handles_half1_and_half2_color_swap() {
        let w = 1075_usize; // ~0.56 * 1920
        let h = 74_usize; // ~0.068 * 1080
        let paint = |left_rgb: [u8; 3], right_rgb: [u8; 3]| -> Vec<u8> {
            let mut rgb = vec![40_u8; w * h * 3];
            const STEP_X: f32 = 0.034_375;
            const PORTRAIT_W: f32 = 0.019_8;
            for (base_x, col) in [(0.2328_f32, left_rgb), (0.6104_f32, right_rgb)] {
                for slot_i in 0..5_usize {
                    let px0 = base_x + slot_i as f32 * STEP_X;
                    let (x0, y0, x1, y1) = sub_rect_in_crop(
                        NormRect::new(px0, 0.0241, px0 + PORTRAIT_W, 0.0330),
                        CROP_TOP_HUD,
                        w,
                        h,
                    );
                    for y in y0..y1 {
                        for x in x0..x1 {
                            let idx = (y * w + x) * 3;
                            rgb[idx] = col[0];
                            rgb[idx + 1] = col[1];
                            rgb[idx + 2] = col[2];
                        }
                    }
                }
            }
            rgb
        };

        // Half 1: Left = Teal, Right = Red
        let h1 = paint([85, 175, 160], [185, 95, 90]);
        assert_eq!(
            detect_top_bar_left_is_red(RgbView::new(&h1, w, h), CROP_TOP_HUD),
            Some(false)
        );
        // Half 2 (like Sunset R13 / Abyss R19): Left = Red, Right = Teal
        let h2 = paint([185, 95, 90], [85, 175, 160]);
        assert_eq!(
            detect_top_bar_left_is_red(RgbView::new(&h2, w, h), CROP_TOP_HUD),
            Some(true)
        );
    }
}
