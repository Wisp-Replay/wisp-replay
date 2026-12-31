//! Passive, zero-injection Valorant live-match auto-clipping detector (Slice 03).
//!
//! Operates strictly on ONE tiny RGB crop (`top-right killfeed`) staged from Wisp's already-captured
//! WGC video frames at 5 Hz, paired with read-only `ShooterGame.log` anchors (`InGame` gate, exact
//! live `match_id`, live `ValorantGameMode`, exact local agent, and exact `OnRoundEnded` /
//! `Gameplay started` round boundaries).
//!
//! Designed to remain accurate even when:
//! - **Streamer Mode** is enabled (detects the solid vertical yellow-gold local-player border +
//!   ally-teal killer half, never username OCR).
//! - **Performance Stats Graphs** (`Client FPS`, `Network RTT`, `Packet Loss`) overlap lower
//!   killfeed rows 4–5 (the solid vertical gold strip, ally-teal killer half, and left Roman numeral
//!   streak badge stay unobstructed, and cyan/1px white chart lines are masked before weapon/ability
//!   icon classification).
//! - **Bright map walls** (green Bind teleporter walls, red Haven walls) sit directly behind the
//!   killfeed (direct gold-band scanning anchors strictly to Valorant's bright yellow-gold frame).
//! - **Yellow-themed enemy agents** (Killjoy, Raze, Gekko) appear on enemy-red bars (rejected by
//!   requiring an ally-teal killer half + solid vertical gold strip + top/bottom gold border).
//! - **Deathmatch / TDM** (no rounds): streaks sync to Valorant's Roman numeral badge (`II`, `III`,
//!   `IV`, `V`, `VI`, `VII`...), reset on local death or single kills, and label 5+ streaks `5K`/`6K`
//!   instead of falsely claiming a round `ACE`.

use replay_core::{HNS_PER_SECOND, QpcTimestamp, ReplayTrigger, ValorantAutoClipConfig};

#[cfg(test)]
use super::ability_icons::lookup_agent_portrait;
use super::ability_icons::{
    AbilitySlot, PreparedAgentPortrait, lookup_ability_icon, lookup_prepared_agent_portrait,
};
use super::hud_ocr::{NormRect, RgbView};
use super::replay_log::{ValorantGameMode, ValorantReplayLogState};

/// Normalized full-screen ROI covering Valorant's top-right killfeed (`5` stacked rows) with extra
/// left margin for long usernames, assist portraits, and multi-kill Roman numeral badges (`I..X`).
pub const LIVE_KILLFEED_NORM: NormRect = NormRect::new(0.675, 0.062, 0.995, 0.355);

/// How a local kill was scored (classified from the killfeed center icon).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum KillMethod {
    #[default]
    Gun,
    Knife,
    Utility,
}

/// High-level local-player event parsed from one killfeed row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KillfeedRowEventKind {
    LocalKill { method: KillMethod, headshot: bool },
    LocalDeath,
    LocalAssist,
}

impl KillfeedRowEventKind {
    #[inline]
    const fn category_id(self) -> u8 {
        match self {
            Self::LocalKill { .. } => 1,
            Self::LocalDeath => 2,
            Self::LocalAssist => 3,
        }
    }
}

/// One detected local-player event row inside the top-right killfeed ROI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetectedKillfeedRow {
    pub y_center: f32,
    pub row_height: usize,
    /// Stable horizontal pixel anchor (`gold_x0` for kills, `gold_x1` for deaths, `bar_x0` for
    /// assists). Constant to ±1 px across a row's entire vertical scroll lifetime because Valorant
    /// right-aligns every killfeed row to the same right margin.
    pub anchor_x: usize,
    pub kind: KillfeedRowEventKind,
    /// Authoritative multi-kill Roman numeral badge immediately left of the gold chevron:
    /// - `None`: no teal streak badge present (solo / 1st kill)
    /// - `Some(n)` (`1..=10`): parsed Roman numeral (`I`..`X`)
    /// - `Some(0)`: teal streak badge clearly present, numeral glyphs blurred/unreadable
    pub streak_badge: Option<u8>,
    /// 4×4 box-averaged RGB thumbnail (`48` bytes) of the opaque right-side portrait for fuzzy matching.
    pub portrait_thumb: [u8; 48],
}

pub use replay_core::AutoClipDirective;

/// True for Valorant's bright yellow-gold local-player self-highlight chevron & border frame
/// (empirically calibrated to `RGB ≈ (224..255, 198..240, 75..130)` on real 1080p killfeed frames).
#[inline]
fn is_local_gold_pixel([r, g, b]: [u8; 3]) -> bool {
    r >= 195
        && g >= 175
        && b <= 145
        && r.saturating_sub(b) >= 65
        && g.saturating_sub(b) >= 50
        && r.abs_diff(g) <= 55
}

/// True for Valorant's ally seafoam/mint-teal killfeed row background (`G/B` clearly dominate `R`,
/// with `B <= G + 8` rejecting bright blue Breeze/Lotus sky and `G - B <= 34` rejecting sunlit
/// green palm foliage). Empirically calibrated: real ally-teal pixels have `B - G ∈ [-27, -5]`.
#[inline]
fn is_ally_teal_pixel([r, g, b]: [u8; 3]) -> bool {
    g >= 115
        && b >= 105
        && g.saturating_sub(r) >= 28
        && b.saturating_sub(r) >= 20
        && b.saturating_sub(g) <= 8
        && g.saturating_sub(b) <= 34
}

/// True for Valorant's mint-teal multi-kill streak flame badge immediately left of the gold
/// chevron (`G` strongly exceeds `R` and `G >= B - 10`), rejecting bright blue sky/clouds
/// (`B > G + 15`, e.g. Lotus `(155, 222, 255)`) that otherwise match general teal.
#[inline]
fn is_teal_streak_badge_pixel([r, g, b]: [u8; 3]) -> bool {
    g >= 145
        && b >= 125
        && g.saturating_sub(r) >= 50
        && b.saturating_sub(r) >= 30
        && b.saturating_sub(g) <= 10
}

/// True for Valorant's enemy coral/red killfeed row background (`R` clearly dominates `G/B`).
#[inline]
fn is_enemy_red_pixel([r, g, b]: [u8; 3]) -> bool {
    r >= 150 && r.saturating_sub(g) >= 45 && r.saturating_sub(b) >= 45
}

/// True for Valorant's built-in Client FPS / Network RTT / Packet Loss cyan graph trace pixels
/// so overlapping telemetry charts never corrupt center weapon/knife/ability icon matching.
#[inline]
fn is_stats_graph_cyan([r, g, b]: [u8; 3]) -> bool {
    b >= 175 && g >= 155 && b.saturating_sub(r) >= 45 && g.saturating_sub(r) >= 35
}

/// Fast 8-pixel (24-byte) SWAR gold counter over a packed RGB24 row.
///
/// Since `is_local_gold_pixel` requires `r >= 195`, any pixel with `r < 192` (high two bits not
/// both `1`) cannot be gold. Testing `(w & (w << 1)) & R_MSB_MASK` skips 8 dark/non-red pixels
/// per 3 `u64` loads while falling back to exact `is_local_gold_pixel` whenever any of the 8 red
/// channels is `>= 192` — 100% bit-for-bit identical to the scalar pixel loop.
#[inline]
fn count_gold_pixels_in_row(row: &[u8]) -> usize {
    const R_MASK_0: u64 = 0x0080_0000_8000_0080; // bytes 0, 3, 6
    const R_MASK_1: u64 = 0x8000_0080_0000_8000; // bytes 1, 4, 7 (offsets 9, 12, 15)
    const R_MASK_2: u64 = 0x0000_8000_0080_0000; // bytes 2, 5    (offsets 18, 21)

    let mut count = 0_usize;
    let (chunks24, rem) = row.as_chunks::<24>();
    for chunk in chunks24 {
        let w0 = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        let w1 = u64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        let w2 = u64::from_le_bytes([
            chunk[16], chunk[17], chunk[18], chunk[19], chunk[20], chunk[21], chunk[22], chunk[23],
        ]);
        let hit = ((w0 & (w0 << 1)) & R_MASK_0)
            | ((w1 & (w1 << 1)) & R_MASK_1)
            | ((w2 & (w2 << 1)) & R_MASK_2);
        if hit != 0 {
            for &px in chunk.as_chunks::<3>().0 {
                if is_local_gold_pixel(px) {
                    count += 1;
                }
            }
        }
    }
    for &px in rem.as_chunks::<3>().0 {
        if is_local_gold_pixel(px) {
            count += 1;
        }
    }
    count
}

/// Fast 8-pixel (24-byte) SWAR red counter (`is_enemy_red_pixel` requires `r >= 150 >= 128`).
#[inline]
fn count_enemy_red_pixels_in_row(row: &[u8]) -> usize {
    const R_MASK_0: u64 = 0x0080_0000_8000_0080;
    const R_MASK_1: u64 = 0x8000_0080_0000_8000;
    const R_MASK_2: u64 = 0x0000_8000_0080_0000;

    let mut count = 0_usize;
    let (chunks24, rem) = row.as_chunks::<24>();
    for chunk in chunks24 {
        let w0 = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        let w1 = u64::from_le_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        let w2 = u64::from_le_bytes([
            chunk[16], chunk[17], chunk[18], chunk[19], chunk[20], chunk[21], chunk[22], chunk[23],
        ]);
        if ((w0 & R_MASK_0) | (w1 & R_MASK_1) | (w2 & R_MASK_2)) != 0 {
            for &px in chunk.as_chunks::<3>().0 {
                if is_enemy_red_pixel(px) {
                    count += 1;
                }
            }
        }
    }
    for &px in rem.as_chunks::<3>().0 {
        if is_enemy_red_pixel(px) {
            count += 1;
        }
    }
    count
}

/// Scan the top-right killfeed ROI (`LIVE_KILLFEED_NORM`) for local-player kills, deaths, and
/// (when `check_assists` is true) assists.
#[must_use]
pub fn scan_killfeed_rows(
    img: RgbView<'_>,
    local_agent: Option<&str>,
    check_assists: bool,
) -> Vec<DetectedKillfeedRow> {
    if img.width < 120 || img.height < 40 {
        return Vec::new();
    }

    // Expected killfeed row height inside `LIVE_KILLFEED_NORM` (~34 px at 1080p inside ~316 px ROI).
    // Real rows sit tightly at ~32..36 px (`94..106%`); capping `max_h` at `126%` (`~42 px`) blocks
    // tall yellow foliage / rainbow ability bands (`44..49 px`) while tolerating minor scaling drift.
    let exp_h = ((img.height as f32) * 0.107).round() as usize;
    let min_h = ((exp_h * 65) / 100).max(12);
    let max_h = ((exp_h * 126) / 100).max(min_h + 6);

    // Detect Valorant's "KILLED BY <AGENT>" death-cam player card occupying the lower-right of
    // `LIVE_KILLFEED_NORM` (`y ≈ 60..100%` of ROI, anchored by its solid full-width pink-red
    // killer-name strip along `y = 91..100%`, `x = 50..99%`). Masking `y >= 55%` when that card
    // is visible prevents yellow enemy portraits/player-card artwork (e.g. Killjoy + sunflowers)
    // from firing phantom LocalKills while preserving upper-half killfeed rows (including deaths).
    let scan_max_y = if has_death_banner_in_lower_roi(img) {
        (img.height * 55) / 100
    } else {
        img.height
    };

    // 1. Direct gold-band scan for LocalKill & LocalDeath (immune to solid green/red map walls!).
    let mut gold_per_row = vec![0_usize; scan_max_y];
    for (y, count) in gold_per_row.iter_mut().enumerate() {
        *count = if let Some(row) = img.row_bytes(y) {
            count_gold_pixels_in_row(row)
        } else {
            let mut c = 0_usize;
            for x in 0..img.width {
                if is_local_gold_pixel(img.pixel(x, y)) {
                    c += 1;
                }
            }
            c
        };
    }

    let min_gold_per_row = (exp_h / 10).max(3);
    let mut gold_bands: Vec<(usize, usize)> = Vec::new();
    let mut run_start: Option<usize> = None;
    let mut gap = 0_usize;
    for (y, &cnt) in gold_per_row.iter().enumerate() {
        if cnt >= min_gold_per_row {
            if run_start.is_none() {
                run_start = Some(y);
            }
            gap = 0;
        } else if let Some(s) = run_start {
            gap += 1;
            if gap >= 3 {
                let end_y = y + 1 - gap;
                push_split_gold_band(&gold_per_row, s, end_y, min_h, max_h, &mut gold_bands);
                run_start = None;
                gap = 0;
            }
        }
    }
    if let Some(s) = run_start {
        let end_y = scan_max_y.saturating_sub(gap);
        push_split_gold_band(&gold_per_row, s, end_y, min_h, max_h, &mut gold_bands);
    }

    let mut out = Vec::new();
    let mut occupied_y: Vec<(usize, usize)> = Vec::new();

    for (y0, y1) in gold_bands.into_iter().take(6) {
        let bh = y1.saturating_sub(y0);
        if bh < min_h {
            continue;
        }
        let Some(bar_x1) = find_bar_right_edge(img, y0, y1) else {
            continue;
        };
        // Real Valorant killfeed bars are ALWAYS anchored flush to the right side of the screen
        // (`bar_x1 >= 80%` of `LIVE_KILLFEED_NORM`). Rejects left-side HUD elements (e.g. Tab
        // Scoreboard gold local-player row sitting at `x = 0..28%` of ROI).
        if bar_x1 * 100 < img.width * 80 {
            continue;
        }

        // 1a. Check solid vertical yellow-gold LEFT strip -> LocalKill.
        let left_limit = bar_x1.saturating_sub(bh * 4).min((img.width * 72) / 100);
        if let Some(gold_x0) = find_vertical_gold_strip(img, 0, left_limit, y0, y1, 62, false)
            && let Some((gy0, gy1)) =
                tighten_gold_vertical_bounds(img, gold_x0, gold_x0 + 5, y0, y1)
        {
            let gbh = gy1.saturating_sub(gy0);
            if (min_h..=max_h).contains(&gbh)
                && gold_strip_is_isolated_box(img, gold_x0, gy0, gy1)
                && has_gold_top_bottom_border(
                    img,
                    gold_x0,
                    (gold_x0 + gbh * 2).min(bar_x1),
                    gy0,
                    gy1,
                    gbh,
                )
                && verify_local_kill_team_colors(img, gold_x0, bar_x1, gy0, gy1, gbh)
            {
                // Locate the teal→red center seam and check for Valorant's white headshot/crit
                // reticle BEFORE weapon classification so we can exclude the reticle column from
                // the weapon crop. Note: Valorant ALSO draws the crit reticle on right-click
                // backstab Knife kills (`150 dmg`), so a confirmed `Knife` icon ALWAYS wins over
                // `Gun` and clears `headshot` so knife kills are tagged `KNIFE`, never `[HS]`.
                let seam_x = find_killfeed_team_seam(img, gold_x0, bar_x1, gy0, gy1);
                let has_hs_reticle =
                    seam_x.is_some_and(|sx| detect_headshot_reticle_at_seam(img, gy0, gy1, sx));
                let method = classify_kill_method(
                    img,
                    gold_x0,
                    bar_x1,
                    gy0,
                    gy1,
                    seam_x,
                    has_hs_reticle,
                    local_agent,
                );
                let headshot = method == KillMethod::Gun && has_hs_reticle;
                let streak_badge = detect_roman_streak_badge(img, gold_x0, gy0, gy1);
                let vx0 = bar_x1.saturating_sub(gbh).max(gold_x0);
                let vx1 = bar_x1.saturating_sub(2).max(vx0 + 1);
                let portrait_thumb =
                    extract_portrait_thumb_4x4(img, vx0, vx1, gy0 + 2, gy1.saturating_sub(2));
                occupied_y.push((gy0, gy1));
                out.push(DetectedKillfeedRow {
                    y_center: (gy0 + gy1) as f32 * 0.5,
                    row_height: gbh,
                    anchor_x: gold_x0,
                    kind: KillfeedRowEventKind::LocalKill { method, headshot },
                    streak_badge,
                    portrait_thumb,
                });
                continue;
            }
        }

        // 1b. Check solid vertical yellow-gold RIGHT strip -> LocalDeath.
        let right_lo = (img.width * 75) / 100;
        let right_hi = bar_x1.min(img.width.saturating_sub(4));
        if right_hi > right_lo
            && let Some(gold_strip_left) =
                find_vertical_gold_strip(img, right_lo, right_hi, y0, y1, 58, true)
        {
            let gold_x1 = (gold_strip_left + 4).min(img.width);
            if let Some((gy0, gy1)) =
                tighten_gold_vertical_bounds(img, gold_x1.saturating_sub(5), gold_x1, y0, y1)
            {
                let gbh = gy1.saturating_sub(gy0);
                if (min_h..=max_h).contains(&gbh)
                    && has_gold_top_bottom_border(
                        img,
                        gold_x1.saturating_sub(gbh * 2),
                        gold_x1,
                        gy0,
                        gy1,
                        gbh,
                    )
                    && verify_local_death_team_colors(img, gold_x1, gy0, gy1, gbh)
                {
                    let vx0 = gold_x1.saturating_sub(gbh);
                    let vx1 = gold_x1.saturating_sub(2).max(vx0 + 1);
                    let portrait_thumb =
                        extract_portrait_thumb_4x4(img, vx0, vx1, gy0 + 2, gy1.saturating_sub(2));
                    occupied_y.push((gy0, gy1));
                    out.push(DetectedKillfeedRow {
                        y_center: (gy0 + gy1) as f32 * 0.5,
                        row_height: gbh,
                        anchor_x: gold_x1,
                        kind: KillfeedRowEventKind::LocalDeath,
                        streak_badge: None,
                        portrait_thumb,
                    });
                }
            }
        }
    }

    // 2. Optional teammate-kill Assist scan (only when user enabled Assist auto-clipping).
    if check_assists && let Some(agent) = local_agent {
        scan_assist_rows(img, agent, min_h, max_h, &occupied_y, &mut out);
    }

    out.sort_by(|a, b| a.y_center.total_cmp(&b.y_center));
    out
}

/// True when Valorant's "KILLED BY <AGENT>" death-cam card is visible in the lower-right of
/// `LIVE_KILLFEED_NORM` (identified by its solid full-width pink-red killer name footer strip
/// along `y = 91..100%`, `x = 50..99%` — empirically ~87% red when present vs ~0% normally).
fn has_death_banner_in_lower_roi(img: RgbView<'_>) -> bool {
    let y0 = (img.height * 91) / 100;
    let x0 = (img.width * 50) / 100;
    let x1 = (img.width * 99) / 100;
    let area = img.height.saturating_sub(y0) * x1.saturating_sub(x0);
    if area < 40 {
        return false;
    }
    let mut red_px = 0_usize;
    for y in y0..img.height {
        if let Some(row) = img.row_bytes(y) {
            red_px += count_enemy_red_pixels_in_row(&row[x0 * 3..x1 * 3]);
        } else {
            for x in x0..x1 {
                if is_enemy_red_pixel(img.pixel(x, y)) {
                    red_px += 1;
                }
            }
        }
    }
    red_px * 100 >= area * 45
}

/// Verify that the detected vertical gold strip at `gold_x0` is bounded vertically like a crisp
/// thin killfeed frame (`~3..6 px` border around an agent portrait) rather than sliced out of a
/// taller solid yellow portrait, sunlit palm frond, or wide yellow ability ribbon.
fn gold_strip_is_isolated_box(img: RgbView<'_>, gold_x0: usize, gy0: usize, gy1: usize) -> bool {
    let x1 = (gold_x0 + 4).min(img.width);
    let check_span = |ya: usize, yb: usize| -> bool {
        let h = yb.saturating_sub(ya);
        if h < 6 {
            return false;
        }
        let mut hit_rows = 0_usize;
        for y in ya..yb {
            if (gold_x0..x1).any(|x| is_local_gold_pixel(img.pixel(x, y))) {
                hit_rows += 1;
            }
        }
        hit_rows * 100 >= h * 80
    };
    let solid_above = gy0 >= 8 && check_span(gy0 - 8, gy0);
    let solid_below = gy1 + 8 <= img.height && check_span(gy1, gy1 + 8);
    if solid_above || solid_below {
        return false;
    }

    // Reject wide solid yellow blobs (sunlit foliage / rainbow ribbons): a genuine local-kill
    // highlight is a thin vertical border followed by the agent portrait, NOT solid gold fill.
    let bh = gy1.saturating_sub(gy0);
    let ix0 = (gold_x0 + 7).min(img.width);
    let ix1 = (gold_x0 + bh).min(img.width);
    let iy0 = (gy0 + 4).min(gy1);
    let iy1 = gy1.saturating_sub(4).max(iy0);
    let iarea = ix1.saturating_sub(ix0) * iy1.saturating_sub(iy0);
    if iarea >= 32 {
        let mut igold = 0_usize;
        for y in iy0..iy1 {
            for x in ix0..ix1 {
                if is_local_gold_pixel(img.pixel(x, y)) {
                    igold += 1;
                }
            }
        }
        if igold * 100 >= iarea * 55 {
            return false;
        }
    }

    true
}

/// Push a vertical gold band `(y0, y1)`, splitting it at internal low-gold valleys if two adjacent
/// local-player rows were bridged by yellow background geometry.
fn push_split_gold_band(
    gold_per_row: &[usize],
    y0: usize,
    y1: usize,
    min_h: usize,
    max_h: usize,
    out: &mut Vec<(usize, usize)>,
) {
    let h = y1.saturating_sub(y0);
    if h < min_h {
        return;
    }
    if h <= max_h {
        out.push((y0, y1));
        return;
    }
    if h > max_h * 4 {
        return;
    }
    // Split on valleys where gold count drops below 16 pixels.
    let mut sub_start: Option<usize> = None;
    for (y, &cnt) in gold_per_row.iter().enumerate().take(y1).skip(y0) {
        if cnt >= 16 {
            if sub_start.is_none() {
                sub_start = Some(y);
            }
        } else if let Some(s) = sub_start.take() {
            let sh = y.saturating_sub(s);
            if (min_h..=max_h).contains(&sh) {
                out.push((s, y));
            }
        }
    }
    if let Some(s) = sub_start {
        let sh = y1.saturating_sub(s);
        if (min_h..=max_h).contains(&sh) {
            out.push((s, y1));
        }
    }
}

fn find_bar_right_edge(img: RgbView<'_>, y0: usize, y1: usize) -> Option<usize> {
    let bh = y1.saturating_sub(y0);
    let ym0 = y0 + bh / 4;
    let ym1 = y1.saturating_sub(bh / 4).max(ym0 + 1);
    let span = ym1 - ym0;
    for x in (0..img.width).rev() {
        let mut hits = 0_usize;
        for y in ym0..ym1 {
            let px = img.pixel(x, y);
            if is_ally_teal_pixel(px) || is_enemy_red_pixel(px) || is_local_gold_pixel(px) {
                hits += 1;
            }
        }
        if hits * 100 >= span * 35 {
            return Some(x + 1);
        }
    }
    None
}

/// Find a solid 4 px-wide vertical yellow-gold strip inside `x_lo..x_hi` covering at least
/// `min_pct%` of the band height `y0..y1`.
fn find_vertical_gold_strip(
    img: RgbView<'_>,
    x_lo: usize,
    x_hi: usize,
    y0: usize,
    y1: usize,
    min_pct: usize,
    from_right: bool,
) -> Option<usize> {
    let bh = y1.saturating_sub(y0);
    if bh == 0 || x_hi <= x_lo || x_lo + 4 > img.width {
        return None;
    }
    let max_x = x_hi.min(img.width.saturating_sub(4));
    let span = max_x - x_lo + 1;
    let threshold = (bh * min_pct).div_ceil(100);
    let mut stack_hits = [0_u16; 1600];
    let mut heap_hits: Vec<u16> = Vec::new();
    let col_hits: &mut [u16] = if span <= stack_hits.len() {
        &mut stack_hits[..span]
    } else {
        heap_hits.resize(span, 0);
        &mut heap_hits[..span]
    };

    // Single row-major pass with a 4-pixel sliding gold bitmask (`win != 0` iff any pixel in
    // `x..x+4` is gold) — eliminates 4x redundant reads and column-major cache misses.
    let row_end_x = max_x + 4;
    for y in y0..y1 {
        if let Some(row) = img.row_bytes(y) {
            let sub = &row[x_lo * 3..row_end_x * 3];
            let pixels = sub.as_chunks::<3>().0;
            let mut win = 0_u8;
            for &px in &pixels[..3] {
                win = (win << 1) | u8::from(is_local_gold_pixel(px));
            }
            let tail_pixels = &pixels[3..];
            let mut idx = 0_usize;
            // Skip 8-pixel dark chunks with zero gold candidates (`r < 192`) when `win == 0`.
            const R_MASK_0: u64 = 0x0080_0000_8000_0080;
            const R_MASK_1: u64 = 0x8000_0080_0000_8000;
            const R_MASK_2: u64 = 0x0000_8000_0080_0000;
            let tail_bytes = &sub[9..];
            while idx + 8 <= tail_pixels.len() {
                if win == 0 {
                    let b = &tail_bytes[idx * 3..idx * 3 + 24];
                    let w0 = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                    let w1 =
                        u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
                    let w2 = u64::from_le_bytes([
                        b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23],
                    ]);
                    let hit = ((w0 & (w0 << 1)) & R_MASK_0)
                        | ((w1 & (w1 << 1)) & R_MASK_1)
                        | ((w2 & (w2 << 1)) & R_MASK_2);
                    if hit == 0 {
                        idx += 8;
                        continue;
                    }
                }
                for step in 0..8 {
                    let px = tail_pixels[idx + step];
                    win = ((win << 1) | u8::from(is_local_gold_pixel(px))) & 0x0F;
                    if win != 0 {
                        col_hits[idx + step] = col_hits[idx + step].saturating_add(1);
                    }
                }
                idx += 8;
            }
            while idx < tail_pixels.len() {
                let px = tail_pixels[idx];
                win = ((win << 1) | u8::from(is_local_gold_pixel(px))) & 0x0F;
                if win != 0 {
                    col_hits[idx] = col_hits[idx].saturating_add(1);
                }
                idx += 1;
            }
        } else {
            let mut win = 0_u8;
            for cx in x_lo..x_lo + 3 {
                win = (win << 1) | u8::from(is_local_gold_pixel(img.pixel(cx, y)));
            }
            for (idx, hit) in col_hits.iter_mut().enumerate().take(span) {
                win = ((win << 1) | u8::from(is_local_gold_pixel(img.pixel(x_lo + idx + 3, y))))
                    & 0x0F;
                if win != 0 {
                    *hit = hit.saturating_add(1);
                }
            }
        }
    }

    if from_right {
        (0..span)
            .rev()
            .find(|&idx| usize::from(col_hits[idx]) >= threshold)
            .map(|idx| x_lo + idx)
    } else {
        (0..span)
            .find(|&idx| usize::from(col_hits[idx]) >= threshold)
            .map(|idx| x_lo + idx)
    }
}

fn tighten_gold_vertical_bounds(
    img: RgbView<'_>,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> Option<(usize, usize)> {
    let x1 = x1.min(img.width);
    let y1 = y1.min(img.height);
    let mut top: Option<usize> = None;
    let mut bot: Option<usize> = None;
    for y in y0..y1 {
        if (x0..x1).any(|x| is_local_gold_pixel(img.pixel(x, y))) {
            if top.is_none() {
                top = Some(y);
            }
            bot = Some(y + 1);
        }
    }
    match (top, bot) {
        (Some(t), Some(b)) if b > t => Some((t, b)),
        _ => None,
    }
}

fn has_gold_top_bottom_border(
    img: RgbView<'_>,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
    min_pixels: usize,
) -> bool {
    let x1 = x1.min(img.width);
    let y1 = y1.min(img.height);
    if x1 <= x0 || y1 <= y0 {
        return false;
    }
    let top_end = (y0 + 3).min(y1);
    let bot_start = y1.saturating_sub(3).max(y0);
    let mut count = 0_usize;
    for y in y0..top_end {
        for x in x0..x1 {
            if is_local_gold_pixel(img.pixel(x, y)) {
                count += 1;
            }
        }
    }
    for y in bot_start..y1 {
        for x in x0..x1 {
            if is_local_gold_pixel(img.pixel(x, y)) {
                count += 1;
            }
        }
    }
    count >= min_pixels
}

/// Verify a `LocalKill` row has an ALLY TEAL left killer half (rejects yellow enemy agents like
/// Killjoy/Raze on red-on-red Deathmatch bars!) and an ENEMY RED right victim half, with solid
/// continuous bar fill (rejects Tab Scoreboard + Combat Report bridging across foliage/sky).
fn verify_local_kill_team_colors(
    img: RgbView<'_>,
    gold_x0: usize,
    bar_x1: usize,
    y0: usize,
    y1: usize,
    bh: usize,
) -> bool {
    let kw = bar_x1.saturating_sub(gold_x0);
    // Realistic Valorant killfeed bar width is `~7..16 * bh` (~240..540 px at 1080p); reject
    // giant full-ROI bridges (`> 18 * bh`, e.g. Tab Scoreboard on the left -> Combat Report right).
    if kw < bh * 4 || kw > bh * 18 || y1 <= y0 + 4 {
        return false;
    }
    let inner_h = (y1 - 2).saturating_sub(y0 + 2).max(1);
    let tl_x0 = (gold_x0 + bh).min(bar_x1);
    let tl_x1 = (gold_x0 + (kw * 54) / 100).min(bar_x1);
    let tl_area = tl_x1.saturating_sub(tl_x0) * inner_h;
    if tl_area == 0 {
        return false;
    }
    let mut tl_teal = 0_usize;
    let mut tl_red = 0_usize;
    for y in (y0 + 2)..(y1 - 2) {
        if let Some(row) = img.row_bytes(y) {
            for &px in row[tl_x0 * 3..tl_x1 * 3].as_chunks::<3>().0 {
                if is_ally_teal_pixel(px) {
                    tl_teal += 1;
                } else if is_enemy_red_pixel(px) {
                    tl_red += 1;
                }
            }
        } else {
            for x in tl_x0..tl_x1 {
                let px = img.pixel(x, y);
                if is_ally_teal_pixel(px) {
                    tl_teal += 1;
                } else if is_enemy_red_pixel(px) {
                    tl_red += 1;
                }
            }
        }
    }
    // Require genuine teal killer bar fill (>= 22% of killer half) and clear teal > 2x red.
    if tl_teal < (bh * 2).max(40)
        || tl_teal * 100 < tl_area * 22
        || tl_teal <= tl_red.saturating_mul(2)
    {
        return false;
    }

    let rv_x0 = (gold_x0 + (kw * 56) / 100).min(bar_x1);
    let rv_x1 = bar_x1.saturating_sub(bh).max(rv_x0);
    let rv_area = rv_x1.saturating_sub(rv_x0) * inner_h;
    if rv_area == 0 {
        return false;
    }
    let mut rv_red = 0_usize;
    for y in (y0 + 2)..(y1 - 2) {
        if let Some(row) = img.row_bytes(y) {
            for &px in row[rv_x0 * 3..rv_x1 * 3].as_chunks::<3>().0 {
                if is_enemy_red_pixel(px) {
                    rv_red += 1;
                }
            }
        } else {
            for x in rv_x0..rv_x1 {
                if is_enemy_red_pixel(img.pixel(x, y)) {
                    rv_red += 1;
                }
            }
        }
    }
    rv_red >= bh.max(20) && rv_red * 100 >= rv_area * 18
}

/// Verify a `LocalDeath` row has an ALLY TEAL right victim section and an ENEMY RED left killer half.
fn verify_local_death_team_colors(
    img: RgbView<'_>,
    gold_x1: usize,
    y0: usize,
    y1: usize,
    bh: usize,
) -> bool {
    if y1 <= y0 + 4 {
        return false;
    }
    let rt_x0 = gold_x1.saturating_sub((bh * 38) / 10);
    let rt_x1 = gold_x1.saturating_sub(bh).max(rt_x0);
    let mut rt_teal = 0_usize;
    for y in (y0 + 2)..(y1 - 2) {
        for x in rt_x0..rt_x1 {
            if is_ally_teal_pixel(img.pixel(x, y)) {
                rt_teal += 1;
            }
        }
    }
    if rt_teal < bh.max(20) {
        return false;
    }

    let lt_x0 = gold_x1.saturating_sub((bh * 95) / 10);
    let lt_x1 = gold_x1.saturating_sub(bh * 4).max(lt_x0);
    let mut lt_red = 0_usize;
    for y in (y0 + 2)..(y1 - 2) {
        for x in lt_x0..lt_x1 {
            if is_enemy_red_pixel(img.pixel(x, y)) {
                lt_red += 1;
            }
        }
    }
    lt_red >= (bh * 2).max(40)
}

/// Detect and read Valorant's glowing teal multi-kill Roman numeral badge (`I`..`X`) located
/// immediately to the left of the local-player yellow chevron (`gold_x0`).
///
/// Returns:
/// - `None` when no teal streak badge is present (standard solo / 1st kill)
/// - `Some(n)` (`1..=10`) when Roman numeral glyphs (`I`, `II`, `III`, `IV`, `V`, `VI`, `VII`,
///   `VIII`, `IX`, `X`) are cleanly decoded
/// - `Some(0)` when the teal streak badge is clearly visible but glyphs are too noisy/blurred
#[must_use]
pub fn detect_roman_streak_badge(
    img: RgbView<'_>,
    gold_x0: usize,
    y0: usize,
    y1: usize,
) -> Option<u8> {
    let bh = y1.saturating_sub(y0);
    if bh < 14 || gold_x0 < 10 {
        return None;
    }
    // Tightened horizontally to `1.15 * bh` (~39 px at 1080p) so adjacent sky/foliage never bleeds
    // into the Roman numeral scan region while comfortably containing `I`..`VIII`..`X`.
    let bx0 = gold_x0.saturating_sub((bh * 115) / 100);
    let bx1 = gold_x0.saturating_sub(1);
    let bw = bx1.saturating_sub(bx0);
    if bw < 8 {
        return None;
    }

    let mut teal_px = 0_usize;
    for y in y0..y1 {
        if let Some(row) = img.row_bytes(y) {
            for &px in row[bx0 * 3..bx1 * 3].as_chunks::<3>().0 {
                if is_teal_streak_badge_pixel(px) {
                    teal_px += 1;
                }
            }
        } else {
            for x in bx0..bx1 {
                if is_teal_streak_badge_pixel(img.pixel(x, y)) {
                    teal_px += 1;
                }
            }
        }
    }
    if teal_px < (bh * bh) / 8 {
        return None;
    }

    // White numeral glyphs sit in the lower-middle of the mint-teal flame badge (skipping the top
    // curved flame arc and bottom border glow).
    let wy0 = y0 + (bh * 38) / 100;
    let wy1 = y1.saturating_sub(((bh * 5) / 100).max(1));
    let wh = wy1.saturating_sub(wy0);
    if wh < 6 {
        return Some(0);
    }

    let mut mask = vec![false; bw * wh];
    let mut col_counts = vec![0_usize; bw];
    let mut white_total = 0_usize;
    let mut min_y = wh;
    let mut max_y = 0_usize;

    for ry in 0..wh {
        if let Some(row) = img.row_bytes(wy0 + ry) {
            for (rx, &px) in row[bx0 * 3..bx1 * 3].as_chunks::<3>().0.iter().enumerate() {
                let mn = px[0].min(px[1]).min(px[2]);
                let mx = px[0].max(px[1]).max(px[2]);
                if mn >= 195 && mx.saturating_sub(mn) <= 40 {
                    mask[ry * bw + rx] = true;
                    col_counts[rx] += 1;
                    white_total += 1;
                    min_y = min_y.min(ry);
                    max_y = max_y.max(ry);
                }
            }
        } else {
            for rx in 0..bw {
                let px = img.pixel(bx0 + rx, wy0 + ry);
                let mn = px[0].min(px[1]).min(px[2]);
                let mx = px[0].max(px[1]).max(px[2]);
                if mn >= 195 && mx.saturating_sub(mn) <= 40 {
                    mask[ry * bw + rx] = true;
                    col_counts[rx] += 1;
                    white_total += 1;
                    min_y = min_y.min(ry);
                    max_y = max_y.max(ry);
                }
            }
        }
    }

    let min_white = (bh / 4).max(6);
    if white_total < min_white || max_y <= min_y {
        return Some(0);
    }

    let nh = max_y - min_y + 1;
    let min_nh = (bh / 5).max(5);
    let max_nh = ((bh * 58) / 100).max(min_nh + 2);
    if nh < min_nh || nh > max_nh {
        return Some(0);
    }

    // Any column with >= 1 white pixel keeps thin V/X vertices connected, while separate glyphs
    // (`I I`, `I V`, `V I`) are separated by full 0-pixel columns.
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut start: Option<usize> = None;
    for (x, &cnt) in col_counts.iter().enumerate() {
        if cnt >= 1 {
            if start.is_none() {
                start = Some(x);
            }
        } else if let Some(s) = start.take() {
            // Ignore isolated 1 px noise speckles
            let col_sum: usize = col_counts[s..x].iter().sum();
            if col_sum >= (bh / 16).max(2) {
                runs.push((s, x));
            }
        }
    }
    if let Some(s) = start {
        let col_sum: usize = col_counts[s..bw].iter().sum();
        if col_sum >= (bh / 16).max(2) {
            runs.push((s, bw));
        }
    }
    if runs.is_empty() || runs.len() > 5 {
        return Some(0);
    }

    let narrow_max = ((nh * 42) / 100).max(3);
    let wide_max = ((nh * 125) / 100) + 2;
    let third_h = (nh / 3).max(1);
    let mid_y0 = min_y + third_h;
    let mid_y1 = (max_y + 1).saturating_sub(third_h).max(mid_y0 + 1);
    let mut roman = String::with_capacity(runs.len());

    for (rx0, rx1) in runs {
        let rw = rx1 - rx0;
        if rw > wide_max {
            return Some(0);
        }
        if rw <= narrow_max {
            roman.push('I');
        } else {
            let top_span = horizontal_ink_span(&mask, bw, rx0, rx1, min_y, min_y + third_h);
            let mid_span = horizontal_ink_span(&mask, bw, rx0, rx1, mid_y0, mid_y1);
            let bot_span = horizontal_ink_span(
                &mask,
                bw,
                rx0,
                rx1,
                (max_y + 1).saturating_sub(third_h),
                max_y + 1,
            );
            if top_span * 10 >= bot_span.max(1) * 14 {
                roman.push('V');
            } else if top_span >= (nh * 45) / 100
                && bot_span >= (nh * 45) / 100
                && top_span.abs_diff(bot_span) <= (nh / 3).max(2)
                && mid_span < top_span.min(bot_span)
            {
                roman.push('X');
            } else {
                // Unknown/noisy blob (e.g. partial occlusion or sky edge): never hallucinate 'X'.
                return Some(0);
            }
        }
    }

    let val = match roman.as_str() {
        "I" => 1,
        "II" => 2,
        "III" => 3,
        "IV" => 4,
        "V" => 5,
        "VI" => 6,
        "VII" => 7,
        "VIII" => 8,
        "IX" => 9,
        "X" => 10,
        _ => 0,
    };
    Some(val)
}

fn horizontal_ink_span(
    mask: &[bool],
    stride: usize,
    rx0: usize,
    rx1: usize,
    ry0: usize,
    ry1: usize,
) -> usize {
    let mut lo = rx1;
    let mut hi = rx0;
    let mut any = false;
    for ry in ry0..ry1 {
        for rx in rx0..rx1 {
            if mask[ry * stride + rx] {
                lo = lo.min(rx);
                hi = hi.max(rx);
                any = true;
            }
        }
    }
    if any { hi - lo + 1 } else { 0 }
}

/// Extract a 4×4 box-averaged RGB thumbnail (`48` bytes) for lighting/compression-tolerant row tracking.
fn extract_portrait_thumb_4x4(
    img: RgbView<'_>,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> [u8; 48] {
    let mut thumb = [0_u8; 48];
    let x1 = x1.min(img.width);
    let y1 = y1.min(img.height);
    if x1 <= x0 || y1 <= y0 {
        return thumb;
    }
    let pw = x1 - x0;
    let ph = y1 - y0;
    for gy in 0..4_usize {
        let cy0 = y0 + (gy * ph) / 4;
        let cy1 = (y0 + ((gy + 1) * ph) / 4).max(cy0 + 1).min(y1);
        for gx in 0..4_usize {
            let cx0 = x0 + (gx * pw) / 4;
            let cx1 = (x0 + ((gx + 1) * pw) / 4).max(cx0 + 1).min(x1);
            let mut sr = 0_u32;
            let mut sg = 0_u32;
            let mut sb = 0_u32;
            let mut n = 0_u32;
            for y in cy0..cy1 {
                for x in cx0..cx1 {
                    let [r, g, b] = img.pixel(x, y);
                    sr += u32::from(r);
                    sg += u32::from(g);
                    sb += u32::from(b);
                    n += 1;
                }
            }
            let denom = n.max(1);
            let off = (gy * 4 + gx) * 3;
            thumb[off] = (sr / denom) as u8;
            thumb[off + 1] = (sg / denom) as u8;
            thumb[off + 2] = (sb / denom) as u8;
        }
    }
    thumb
}

fn thumb_mad(a: &[u8; 48], b: &[u8; 48]) -> f32 {
    let sum: u32 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| u32::from(x.abs_diff(y)))
        .sum();
    sum as f32 / 48.0
}

fn scan_assist_rows(
    img: RgbView<'_>,
    local_agent: &str,
    min_h: usize,
    max_h: usize,
    occupied_y: &[(usize, usize)],
    out: &mut Vec<DetectedKillfeedRow>,
) {
    let x_scan0 = (img.width * 52) / 100;
    let x_scan1 = (img.width * 98) / 100;
    let scan_span = x_scan1.saturating_sub(x_scan0).max(1);

    let mut row_active = vec![false; img.height];
    for (y, active) in row_active.iter_mut().enumerate() {
        let mut colored = 0_usize;
        if let Some(row) = img.row_bytes(y) {
            let pixels = row[x_scan0 * 3..x_scan1 * 3].as_chunks::<3>().0;
            let mut idx = 0_usize;
            while idx < pixels.len() {
                let px = pixels[idx];
                if is_ally_teal_pixel(px) || is_enemy_red_pixel(px) {
                    colored += 1;
                }
                idx += 2;
            }
        } else {
            let mut x = x_scan0;
            while x < x_scan1 {
                let px = img.pixel(x, y);
                if is_ally_teal_pixel(px) || is_enemy_red_pixel(px) {
                    colored += 1;
                }
                x += 2;
            }
        }
        *active = colored * 200 >= scan_span * 28;
    }

    let mut bars: Vec<(usize, usize)> = Vec::new();
    let mut run_start: Option<usize> = None;
    for (y, &act) in row_active.iter().enumerate() {
        if act {
            if run_start.is_none() {
                run_start = Some(y);
            }
        } else if let Some(s) = run_start.take() {
            let h = y - s;
            if (min_h..=max_h).contains(&h) {
                bars.push((s, y));
            }
        }
    }
    if let Some(s) = run_start {
        let h = img.height - s;
        if (min_h..=max_h).contains(&h) {
            bars.push((s, img.height));
        }
    }

    for (y0, y1) in bars.into_iter().take(6) {
        let ym = (y0 + y1) / 2;
        if occupied_y.iter().any(|&(oy0, oy1)| ym >= oy0 && ym < oy1) {
            continue;
        }
        let bh = y1 - y0;
        let Some((bar_x0, bar_x1)) = find_row_horizontal_bounds(img, y0, y1) else {
            continue;
        };
        let bw = bar_x1.saturating_sub(bar_x0);
        if bw < bh * 4 {
            continue;
        }
        if row_left_is_ally_teal(img, bar_x0, bar_x1, y0, y1)
            && detect_local_assist_in_row(img, bar_x0, bar_x1, y0, y1, local_agent)
        {
            let vx0 = bar_x1.saturating_sub(bh).max(bar_x0);
            let vx1 = bar_x1.saturating_sub(2).max(vx0 + 1);
            let portrait_thumb =
                extract_portrait_thumb_4x4(img, vx0, vx1, y0 + 2, y1.saturating_sub(2));
            out.push(DetectedKillfeedRow {
                y_center: (y0 + y1) as f32 * 0.5,
                row_height: bh,
                anchor_x: bar_x0,
                kind: KillfeedRowEventKind::LocalAssist,
                streak_badge: None,
                portrait_thumb,
            });
        }
    }
}

fn find_row_horizontal_bounds(img: RgbView<'_>, y0: usize, y1: usize) -> Option<(usize, usize)> {
    let ym0 = y0 + (y1 - y0) / 4;
    let ym1 = y1.saturating_sub((y1 - y0) / 4).max(ym0 + 1);
    let span_y = ym1 - ym0;
    let mut stack_hits = [0_u16; 1600];
    let mut heap_hits: Vec<u16> = Vec::new();
    let col_hits: &mut [u16] = if img.width <= stack_hits.len() {
        &mut stack_hits[..img.width]
    } else {
        heap_hits.resize(img.width, 0);
        &mut heap_hits[..img.width]
    };

    // Row-major accumulation avoids column-major cache misses across the full ROI width.
    for y in ym0..ym1 {
        if let Some(row) = img.row_bytes(y) {
            for (x, &px) in row.as_chunks::<3>().0.iter().enumerate() {
                if is_ally_teal_pixel(px) || is_enemy_red_pixel(px) || is_local_gold_pixel(px) {
                    col_hits[x] = col_hits[x].saturating_add(1);
                }
            }
        } else {
            for (x, hit) in col_hits.iter_mut().enumerate() {
                let px = img.pixel(x, y);
                if is_ally_teal_pixel(px) || is_enemy_red_pixel(px) || is_local_gold_pixel(px) {
                    *hit = hit.saturating_add(1);
                }
            }
        }
    }

    let left = col_hits
        .iter()
        .position(|&h| usize::from(h) * 3 >= span_y)?;
    let right = col_hits
        .iter()
        .rposition(|&h| usize::from(h) * 3 >= span_y)?
        + 1;
    if right > left + 20 {
        Some((left, right))
    } else {
        None
    }
}

fn row_left_is_ally_teal(img: RgbView<'_>, x0: usize, x1: usize, y0: usize, y1: usize) -> bool {
    let bw = x1.saturating_sub(x0);
    let sx0 = x0 + (bw * 15) / 100;
    let sx1 = x0 + (bw * 48) / 100;
    let mut teal = 0_usize;
    let mut red = 0_usize;
    for y in (y0 + 2..y1.saturating_sub(2)).step_by(2) {
        for x in (sx0..sx1).step_by(2) {
            let px = img.pixel(x, y);
            if is_ally_teal_pixel(px) {
                teal += 1;
            } else if is_enemy_red_pixel(px) {
                red += 1;
            }
        }
    }
    teal >= 12 && teal > red.saturating_mul(2)
}

/// Classify the killfeed weapon icon (`Gun` vs `Knife` vs `Utility`), anchored to the teal→red
/// center `seam_x` so short killer names (e.g. 1-character Korean `"나"`) never slice off the left
/// pistol grip, and excluding the headshot/crit reticle column when present.
#[allow(clippy::too_many_arguments)]
fn classify_kill_method(
    img: RgbView<'_>,
    bar_x0: usize,
    bar_x1: usize,
    y0: usize,
    y1: usize,
    seam_x: Option<usize>,
    has_hs_reticle: bool,
    local_agent: Option<&str>,
) -> KillMethod {
    let bw = bar_x1.saturating_sub(bar_x0);
    let bh = y1.saturating_sub(y0);
    if bw < 60 || bh < 12 {
        return KillMethod::Gun;
    }

    // Anchor horizontally to `seam_x` (where weapon + optional headshot reticle are right-aligned
    // inside the teal killer half) so short 1-char killer names never clip a gun's grip.
    let (cx0, cx1) = if let Some(sx) = seam_x {
        let right_margin = if has_hs_reticle {
            (bh * 108) / 100
        } else {
            (bh * 15) / 100
        };
        let rx1 = sx.saturating_sub(right_margin).min(bar_x1);
        let rx0 = (bar_x0 + bh + (bh * 45) / 100)
            .max(sx.saturating_sub((bh * 45) / 10))
            .min(rx1);
        (rx0, rx1)
    } else {
        (bar_x0 + (bw * 26) / 100, bar_x0 + (bw * 64) / 100)
    };
    let cy0 = y0 + (bh * 10) / 100;
    let cy1 = y1.saturating_sub((bh * 10) / 100);
    let cw = cx1.saturating_sub(cx0);
    let ch = cy1.saturating_sub(cy0);
    if cw < 16 || ch < 8 {
        return KillMethod::Gun;
    }

    let mut mask = vec![false; cw * ch];
    let mut row_white = vec![0_usize; ch];
    for ry in 0..ch {
        if let Some(row) = img.row_bytes(cy0 + ry) {
            let pixels = row[cx0 * 3..cx1 * 3].as_chunks::<3>().0;
            let row_mask = &mut mask[ry * cw..(ry + 1) * cw];
            let mut rw = 0_usize;
            for (rx, &px) in pixels.iter().enumerate() {
                if px[0] >= 205
                    && px[1] >= 205
                    && px[2] >= 205
                    && !is_stats_graph_cyan(px)
                    && px[0]
                        .max(px[1])
                        .max(px[2])
                        .saturating_sub(px[0].min(px[1]).min(px[2]))
                        <= 32
                {
                    row_mask[rx] = true;
                    rw += 1;
                }
            }
            row_white[ry] = rw;
        } else {
            for rx in 0..cw {
                let px = img.pixel(cx0 + rx, cy0 + ry);
                if is_stats_graph_cyan(px) {
                    continue;
                }
                let min_c = px[0].min(px[1]).min(px[2]);
                let max_c = px[0].max(px[1]).max(px[2]);
                if min_c >= 205 && max_c.saturating_sub(min_c) <= 32 {
                    mask[ry * cw + rx] = true;
                    row_white[ry] += 1;
                }
            }
        }
    }
    for (ry, &cnt) in row_white.iter().enumerate() {
        if cnt * 100 >= cw * 85 {
            for rx in 0..cw {
                mask[ry * cw + rx] = false;
            }
        }
    }

    let mut min_x = cw;
    let mut max_x = 0_usize;
    let mut min_y = ch;
    let mut max_y = 0_usize;
    let mut on_px = 0_usize;
    for ry in 0..ch {
        for rx in 0..cw {
            if mask[ry * cw + rx] {
                min_x = min_x.min(rx);
                max_x = max_x.max(rx);
                min_y = min_y.min(ry);
                max_y = max_y.max(ry);
                on_px += 1;
            }
        }
    }
    if on_px < 16 || max_x <= min_x || max_y <= min_y {
        return KillMethod::Gun;
    }

    // Isolate the RIGHTMOST icon cluster (immediately before the HS reticle / team seam) by
    // walking right-to-left until hitting a `>= 6 px` blank column gap. This cleanly separates
    // killer name text (e.g. `"나"` on the left) without ever splitting a weapon silhouette.
    let mut left_bound = min_x;
    let mut gap_run = 0_usize;
    for rx in (min_x..=max_x).rev() {
        let col_on = (min_y..=max_y).any(|ry| mask[ry * cw + rx]);
        if !col_on {
            gap_run += 1;
            if gap_run >= 6 && max_x.saturating_sub(rx) >= 10 {
                left_bound = rx + gap_run;
                break;
            }
        } else {
            gap_run = 0;
        }
    }

    let mut ix0 = cw;
    let mut ix1 = 0_usize;
    let mut iy0 = ch;
    let mut iy1 = 0_usize;
    let mut icon_on = 0_usize;
    for ry in min_y..=max_y {
        for rx in left_bound..=max_x {
            if mask[ry * cw + rx] {
                ix0 = ix0.min(rx);
                ix1 = ix1.max(rx);
                iy0 = iy0.min(ry);
                iy1 = iy1.max(ry);
                icon_on += 1;
            }
        }
    }
    if icon_on < 14 || ix1 <= ix0 || iy1 <= iy0 {
        return KillMethod::Gun;
    }
    let iw = ix1 - ix0 + 1;
    let ih = iy1 - iy0 + 1;
    let aspect = iw as f32 / ih as f32;
    let fill = icon_on as f32 / (iw * ih).max(1) as f32;

    if aspect <= 1.65
        && let Some(agent) = local_agent
    {
        let mut best_ab_ncc = 0.0_f32;
        for slot in [
            AbilitySlot::C,
            AbilitySlot::Q,
            AbilitySlot::E,
            AbilitySlot::X,
        ] {
            if let Some(icon) = lookup_ability_icon(agent, slot) {
                let ncc = correlate_binary_mask_with_alpha_icon(
                    &mask, cw, ix0, iy0, iw, ih, icon.size, icon.alpha,
                );
                best_ab_ncc = best_ab_ncc.max(ncc);
            }
        }
        if best_ab_ncc >= 0.48 {
            return KillMethod::Utility;
        }
    }

    // Valorant's killfeed tactical melee knife icon (both front-stab and backstab crit!) is a
    // sleek, solid horizontal blade+handle (`~61x11` at 1080p: `ih <= 40% * bh`, `aspect >= 4.4`,
    // `fill >= 0.52`, `1.35..2.30 * bh` wide) with ZERO hanging grip (`faded_grip_px < 10`).
    // By contrast, every firearm (Ghost `63x18` fill 0.38, Vandal `75x19` fill 0.40, Sheriff
    // `45x22` fill 0.43) has a hanging grip/magazine (`ih >= 45% * bh`, `fill <= 0.44`).
    let horizontal_knife = ih * 100 <= bh * 40
        && aspect >= 4.4
        && fill >= 0.52
        && iw * 100 >= bh * 135
        && iw * 100 <= bh * 230;
    if horizontal_knife {
        let grip_y0 = (iy1 + 1).min(ch);
        let grip_y1 = (iy1 + 1 + (bh * 26) / 100).min(ch);
        let mut faded_grip_px = 0_usize;
        for ry in grip_y0..grip_y1 {
            for rx in ix0..=ix1 {
                let px = img.pixel(cx0 + rx, cy0 + ry);
                if is_stats_graph_cyan(px) {
                    continue;
                }
                let min_c = px[0].min(px[1]).min(px[2]);
                let max_c = px[0].max(px[1]).max(px[2]);
                if min_c >= 165 && max_c.saturating_sub(min_c) <= 45 {
                    faded_grip_px += 1;
                }
            }
        }
        if faded_grip_px < 10 {
            return KillMethod::Knife;
        }
    }

    if (0.85..=1.90).contains(&aspect) {
        let diag_score = knife_diagonal_score(&mask, cw, ix0, iy0, iw, ih);
        if diag_score >= 0.56 {
            return KillMethod::Knife;
        }
    }

    KillMethod::Gun
}

/// Locate the exact horizontal ally-teal → enemy-red center seam in a `LocalKill` killfeed row.
///
/// Uses a single-pass 1D column histogram + parity-separated prefix sums so every candidate `x`
/// evaluates the exact 2 px `step_by(2)` left-teal / right-red window sums in `O(1)` time.
fn find_killfeed_team_seam(
    img: RgbView<'_>,
    gold_x0: usize,
    bar_x1: usize,
    y0: usize,
    y1: usize,
) -> Option<usize> {
    let bh = y1.saturating_sub(y0);
    let bw = bar_x1.saturating_sub(gold_x0);
    if bh < 16 || bw < bh * 4 {
        return None;
    }
    let seam_lo = (gold_x0 + bh).min(bar_x1);
    let seam_hi = bar_x1.saturating_sub(bh).max(seam_lo);
    if seam_hi <= seam_lo + 4 {
        return None;
    }
    let y_in0 = (y0 + 3).min(y1);
    let y_in1 = y1.saturating_sub(3).max(y_in0);
    let probe_w = ((bh * 7) / 10).max(12);

    let col_start = seam_lo.saturating_sub(probe_w).max(gold_x0);
    let col_end = (seam_hi - 1 + probe_w).min(bar_x1).min(img.width);
    let span = col_end.saturating_sub(col_start);
    if span == 0 {
        return None;
    }

    let mut stack_teal = [0_u16; 1600];
    let mut stack_red = [0_u16; 1600];
    let mut heap_teal: Vec<u16> = Vec::new();
    let mut heap_red: Vec<u16> = Vec::new();
    let (teal_col, red_col): (&mut [u16], &mut [u16]) = if span <= stack_teal.len() {
        (&mut stack_teal[..span], &mut stack_red[..span])
    } else {
        heap_teal.resize(span, 0);
        heap_red.resize(span, 0);
        (&mut heap_teal[..span], &mut heap_red[..span])
    };

    let mut y = y_in0;
    while y < y_in1 {
        if let Some(row) = img.row_bytes(y) {
            let pixels = row[col_start * 3..col_end * 3].as_chunks::<3>().0;
            for (i, &px) in pixels.iter().enumerate() {
                if is_ally_teal_pixel(px) {
                    teal_col[i] = teal_col[i].saturating_add(1);
                }
                if is_enemy_red_pixel(px) {
                    red_col[i] = red_col[i].saturating_add(1);
                }
            }
        } else {
            for i in 0..span {
                let px = img.pixel(col_start + i, y);
                if is_ally_teal_pixel(px) {
                    teal_col[i] = teal_col[i].saturating_add(1);
                }
                if is_enemy_red_pixel(px) {
                    red_col[i] = red_col[i].saturating_add(1);
                }
            }
        }
        y += 2;
    }

    // Build parity-separated prefix sums (`[even_col_sum, odd_col_sum]`) so every `lx0..x` and
    // `x..rx1` `step_by(2)` window matches the nested loop's exact starting-column parity.
    let ps_len = span + 1;
    let mut stack_teal_ps = [[0_u32; 2]; 1601];
    let mut stack_red_ps = [[0_u32; 2]; 1601];
    let mut heap_teal_ps: Vec<[u32; 2]> = Vec::new();
    let mut heap_red_ps: Vec<[u32; 2]> = Vec::new();
    let (teal_ps, red_ps): (&mut [[u32; 2]], &mut [[u32; 2]]) = if ps_len <= stack_teal_ps.len() {
        (&mut stack_teal_ps[..ps_len], &mut stack_red_ps[..ps_len])
    } else {
        heap_teal_ps.resize(ps_len, [0, 0]);
        heap_red_ps.resize(ps_len, [0, 0]);
        (&mut heap_teal_ps[..ps_len], &mut heap_red_ps[..ps_len])
    };

    for i in 0..span {
        let p = (col_start + i) & 1;
        teal_ps[i + 1] = teal_ps[i];
        red_ps[i + 1] = red_ps[i];
        teal_ps[i + 1][p] += u32::from(teal_col[i]);
        red_ps[i + 1][p] += u32::from(red_col[i]);
    }

    let mut best_seam: Option<usize> = None;
    let mut best_seam_score = 0_usize;
    let x_hi = seam_hi.min(col_end);
    for x in seam_lo..x_hi {
        let lx0 = x.saturating_sub(probe_w).max(gold_x0);
        let rx1 = (x + probe_w).min(bar_x1).min(col_end);
        let lp = lx0 & 1;
        let tl = (teal_ps[x - col_start][lp] - teal_ps[lx0 - col_start][lp]) as usize;
        let rp = x & 1;
        let rr = (red_ps[rx1 - col_start][rp] - red_ps[x - col_start][rp]) as usize;
        if tl >= 10 && rr >= 10 && tl + rr > best_seam_score {
            best_seam_score = tl + rr;
            best_seam = Some(x);
        }
    }
    best_seam
}

/// Compile-time 21×21 binary headshot reticle template (`[u32; 21]` row bitmasks) + exact pixel
/// counts (`full` and `top 11 rows`), matching the procedural crosshair + hollow-ring geometry
/// without runtime `f32::hypot()` calls.
const HS_TMPL_SIZE: usize = 21;

const fn build_hs_reticle_template() -> ([u32; HS_TMPL_SIZE], u32, u32) {
    let mut rows = [0_u32; HS_TMPL_SIZE];
    let mut total = 0_u32;
    let mut top_total = 0_u32;
    let mut ry = 0_usize;
    while ry < HS_TMPL_SIZE {
        let dy = ry as i32 - 10;
        let ady = dy.unsigned_abs();
        let mut bits = 0_u32;
        let mut rx = 0_usize;
        while rx < HS_TMPL_SIZE {
            let dx = rx as i32 - 10;
            let adx = dx.unsigned_abs();
            // `dist = hypot(dx/10, dy/10) in [0.45, 0.72]` <=> `dx^2 + dy^2 in [20.25, 51.84]`
            // <=> integer `dx^2 + dy^2 in 21..=51` (exact for all integer grid coordinates).
            let dist_sq = adx * adx + ady * ady;
            let cardinal_v = adx <= 1 && ady >= 3;
            let cardinal_h = ady <= 1 && adx >= 3;
            let ring = dist_sq >= 21 && dist_sq <= 51 && adx >= 2 && ady >= 2;
            if cardinal_v || cardinal_h || ring {
                bits |= 1_u32 << rx;
                total += 1;
                if ry < 11 {
                    top_total += 1;
                }
            }
            rx += 1;
        }
        rows[ry] = bits;
        ry += 1;
    }
    (rows, total, top_total)
}

const HS_TMPL_DATA: ([u32; HS_TMPL_SIZE], u32, u32) = build_hs_reticle_template();
const HS_TMPL_ROWS: [u32; HS_TMPL_SIZE] = HS_TMPL_DATA.0;
const HS_TMPL_SB: f32 = HS_TMPL_DATA.1 as f32;
const HS_TMPL_TOP_SB: f32 = HS_TMPL_DATA.2 as f32;

#[inline]
fn is_hs_white_pixel(px: [u8; 3]) -> bool {
    if is_stats_graph_cyan(px) {
        return false;
    }
    let mn = px[0].min(px[1]).min(px[2]);
    let mx = px[0].max(px[1]).max(px[2]);
    mx >= 185 && mx.saturating_sub(mn) <= 55
}

fn detect_headshot_reticle_at_seam(img: RgbView<'_>, y0: usize, y1: usize, seam_x: usize) -> bool {
    const T: usize = HS_TMPL_SIZE;
    const MASK_9_11: u32 = 0b111 << 9;
    const MASK_0_5: u32 = 0b11_1111;
    const MASK_15_20: u32 = 0b11_1111 << 15;
    const DY_ORDER: [isize; 5] = [0, -1, 1, -2, 2];
    const DX_ORDER: [isize; 13] = [0, -1, 1, -2, 2, -3, 3, -4, 4, -5, 5, -6, 6];

    let bh = y1.saturating_sub(y0);
    if bh < 16 {
        return false;
    }

    let side = ((bh * 76) / 100).max(13);
    let half = side / 2;
    let cy_base = (y0 + y1) / 2;
    let cx_base = seam_x.saturating_sub((bh * 62) / 100);

    // Collect valid shift origins center-outward so true headshots early-exit on the first shifts.
    let mut valid_ry0 = [0_usize; 5];
    let mut n_dy = 0_usize;
    let mut min_ry0 = usize::MAX;
    let mut max_ry0 = 0_usize;
    for &dy in &DY_ORDER {
        if let Some(cy) = cy_base.checked_add_signed(dy)
            && cy >= half
            && cy - half + side <= img.height
        {
            let ry0 = cy - half;
            valid_ry0[n_dy] = ry0;
            n_dy += 1;
            min_ry0 = min_ry0.min(ry0);
            max_ry0 = max_ry0.max(ry0);
        }
    }
    let mut valid_rx0 = [0_usize; 13];
    let mut n_dx = 0_usize;
    let mut min_rx0 = usize::MAX;
    let mut max_rx0 = 0_usize;
    for &dx in &DX_ORDER {
        if let Some(cx) = cx_base.checked_add_signed(dx)
            && cx >= half
            && cx - half + side <= img.width
        {
            let rx0 = cx - half;
            valid_rx0[n_dx] = rx0;
            n_dx += 1;
            min_rx0 = min_rx0.min(rx0);
            max_rx0 = max_rx0.max(rx0);
        }
    }
    if n_dy == 0 || n_dx == 0 {
        return false;
    }

    // Identify full-span horizontal white stats-graph border lines inside the row band.
    let wx0 = seam_x.saturating_sub((bh * 15) / 10);
    let wx1 = (seam_x + bh / 2).min(img.width);
    let ww = wx1.saturating_sub(wx0).max(1);
    let strip_thresh = (ww * 70).div_ceil(100);
    let mut stack_strip = [false; 128];
    let mut heap_strip: Vec<bool> = Vec::new();
    let h_strip: &mut [bool] = if bh <= stack_strip.len() {
        &mut stack_strip[..bh]
    } else {
        heap_strip.resize(bh, false);
        &mut heap_strip[..bh]
    };
    for (row_off, strip) in h_strip.iter_mut().enumerate() {
        let y = y0 + row_off;
        if y >= img.height {
            break;
        }
        let cnt = if let Some(row) = img.row_bytes(y) {
            row[wx0 * 3..wx1 * 3]
                .as_chunks::<3>()
                .0
                .iter()
                .filter(|&&px| is_hs_white_pixel(px))
                .count()
        } else {
            (wx0..wx1)
                .filter(|&x| is_hs_white_pixel(img.pixel(x, y)))
                .count()
        };
        *strip = cnt >= strip_thresh;
    }

    let n_full = (T * T) as f32;
    let n_top = (11 * T) as f32;
    let vb_full = (HS_TMPL_SB - (HS_TMPL_SB * HS_TMPL_SB) / n_full).max(0.0);
    let vb_top = (HS_TMPL_TOP_SB - (HS_TMPL_TOP_SB * HS_TMPL_TOP_SB) / n_top).max(0.0);

    let mut sy_off = [0_usize; T];
    let mut sx_off = [0_usize; T];
    for t in 0..T {
        let off = (t * side) / T;
        sy_off[t] = off;
        sx_off[t] = off;
    }

    let box_y0 = min_ry0;
    let box_y1 = max_ry0 + side;
    let box_x0 = min_rx0;
    let box_x1 = max_rx0 + side;
    let box_h = box_y1 - box_y0;
    let box_w = box_x1 - box_x0;

    // Fast path: precompute `is_hs_white_pixel` ONCE into 1-bit-per-pixel `u128` row masks over the
    // tiny `~38×30` (1080p) / `~64×56` (4K) search box, then run exact binary ZNCC via `count_ones`.
    if box_w <= 128 && box_h <= 128 {
        let mut raw_masks = [0_u128; 128];
        for (ry, slot) in raw_masks.iter_mut().enumerate().take(box_h) {
            let y = box_y0 + ry;
            if y >= y0 && y < y1 && h_strip[y - y0] {
                continue;
            }
            let mut m = 0_u128;
            if let Some(row) = img.row_bytes(y) {
                let pixels = row[box_x0 * 3..box_x1 * 3].as_chunks::<3>().0;
                for (rx, &px) in pixels.iter().enumerate() {
                    if is_hs_white_pixel(px) {
                        m |= 1_u128 << rx;
                    }
                }
            } else {
                for rx in 0..box_w {
                    if is_hs_white_pixel(img.pixel(box_x0 + rx, y)) {
                        m |= 1_u128 << rx;
                    }
                }
            }
            *slot = m;
        }

        let mut col_bits = [0_u32; 128];
        for &rx0 in &valid_rx0[..n_dx] {
            let x_shift = rx0 - box_x0;
            // Resample each row in the search band ONCE per `dx`, shared across all 5 `dy` shifts.
            for ry in 0..box_h {
                let shifted = raw_masks[ry] >> x_shift;
                if shifted == 0 {
                    col_bits[ry] = 0;
                    continue;
                }
                let mut bits = 0_u32;
                for (tx, &so) in sx_off.iter().enumerate() {
                    bits |= (((shifted >> so) as u32) & 1) << tx;
                }
                col_bits[ry] = bits;
            }

            for &ry0 in &valid_ry0[..n_dy] {
                let y_base = ry0 - box_y0;
                let mut sa_u = 0_u32;
                let mut sab_u = 0_u32;
                let mut t_sa_u = 0_u32;
                let mut t_sab_u = 0_u32;
                let mut top_tick = 0_u32;
                let mut bot_tick = 0_u32;
                let mut left_tick = 0_u32;
                let mut right_tick = 0_u32;

                for ty in 0..T {
                    let bits = col_bits[y_base + sy_off[ty]];
                    let row_a = bits.count_ones();
                    let row_ab = (bits & HS_TMPL_ROWS[ty]).count_ones();
                    sa_u += row_a;
                    sab_u += row_ab;
                    if ty < 11 {
                        t_sa_u += row_a;
                        t_sab_u += row_ab;
                    }
                    if ty <= 5 {
                        top_tick += (bits & MASK_9_11).count_ones();
                    } else if ty >= 15 {
                        bot_tick += (bits & MASK_9_11).count_ones();
                    } else if (9..=11).contains(&ty) {
                        left_tick += (bits & MASK_0_5).count_ones();
                        right_tick += (bits & MASK_15_20).count_ones();
                    }
                }

                if top_tick >= 3 && bot_tick >= 3 && left_tick >= 3 && right_tick >= 3 {
                    let sa = sa_u as f32;
                    let sab = sab_u as f32;
                    let cov = sab - (sa * HS_TMPL_SB) / n_full;
                    let va = (sa - (sa * sa) / n_full).max(0.0);
                    let denom = (va * vb_full).sqrt();
                    let full_ncc = if denom > 1e-4 { cov / denom } else { 0.0 };
                    if full_ncc >= 0.30 {
                        return true;
                    }
                    if top_tick >= 4 && bot_tick >= 4 && left_tick >= 4 && full_ncc >= 0.22 {
                        let t_sa = t_sa_u as f32;
                        let t_sab = t_sab_u as f32;
                        let t_cov = t_sab - (t_sa * HS_TMPL_TOP_SB) / n_top;
                        let t_va = (t_sa - (t_sa * t_sa) / n_top).max(0.0);
                        let t_denom = (t_va * vb_top).sqrt();
                        let top_ncc = if t_denom > 1e-4 { t_cov / t_denom } else { 0.0 };
                        if top_ncc >= 0.28 {
                            return true;
                        }
                    }
                }
            }
        }
        return false;
    }

    // Fallback for extreme >8K dimensions where `box_w > 128` or `box_h > 128`.
    for &ry0 in &valid_ry0[..n_dy] {
        for &rx0 in &valid_rx0[..n_dx] {
            let mut sa_u = 0_u32;
            let mut sab_u = 0_u32;
            let mut t_sa_u = 0_u32;
            let mut t_sab_u = 0_u32;
            let mut top_tick = 0_u32;
            let mut bot_tick = 0_u32;
            let mut left_tick = 0_u32;
            let mut right_tick = 0_u32;

            for ty in 0..T {
                let sy = ry0 + sy_off[ty];
                if sy >= y0 && sy < y1 && h_strip[sy - y0] {
                    continue;
                }
                let mut bits = 0_u32;
                for (tx, &so) in sx_off.iter().enumerate() {
                    if is_hs_white_pixel(img.pixel(rx0 + so, sy)) {
                        bits |= 1_u32 << tx;
                    }
                }
                let row_a = bits.count_ones();
                let row_ab = (bits & HS_TMPL_ROWS[ty]).count_ones();
                sa_u += row_a;
                sab_u += row_ab;
                if ty < 11 {
                    t_sa_u += row_a;
                    t_sab_u += row_ab;
                }
                if ty <= 5 {
                    top_tick += (bits & MASK_9_11).count_ones();
                } else if ty >= 15 {
                    bot_tick += (bits & MASK_9_11).count_ones();
                } else if (9..=11).contains(&ty) {
                    left_tick += (bits & MASK_0_5).count_ones();
                    right_tick += (bits & MASK_15_20).count_ones();
                }
            }

            if top_tick >= 3 && bot_tick >= 3 && left_tick >= 3 && right_tick >= 3 {
                let sa = sa_u as f32;
                let sab = sab_u as f32;
                let cov = sab - (sa * HS_TMPL_SB) / n_full;
                let va = (sa - (sa * sa) / n_full).max(0.0);
                let denom = (va * vb_full).sqrt();
                let full_ncc = if denom > 1e-4 { cov / denom } else { 0.0 };
                if full_ncc >= 0.30 {
                    return true;
                }
                if top_tick >= 4 && bot_tick >= 4 && left_tick >= 4 && full_ncc >= 0.22 {
                    let t_sa = t_sa_u as f32;
                    let t_sab = t_sab_u as f32;
                    let t_cov = t_sab - (t_sa * HS_TMPL_TOP_SB) / n_top;
                    let t_va = (t_sa - (t_sa * t_sa) / n_top).max(0.0);
                    let t_denom = (t_va * vb_top).sqrt();
                    let top_ncc = if t_denom > 1e-4 { t_cov / t_denom } else { 0.0 };
                    if top_ncc >= 0.28 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn correlate_binary_mask_with_alpha_icon(
    mask: &[bool],
    mask_stride: usize,
    ix0: usize,
    iy0: usize,
    iw: usize,
    ih: usize,
    icon_size: usize,
    icon_alpha: &[u8],
) -> f32 {
    if icon_size == 0 || icon_alpha.len() < icon_size * icon_size {
        return 0.0;
    }
    let mut tx0 = icon_size;
    let mut tx1 = 0_usize;
    let mut ty0 = icon_size;
    let mut ty1 = 0_usize;
    for ty in 0..icon_size {
        for tx in 0..icon_size {
            if icon_alpha[ty * icon_size + tx] >= 80 {
                tx0 = tx0.min(tx);
                tx1 = tx1.max(tx);
                ty0 = ty0.min(ty);
                ty1 = ty1.max(ty);
            }
        }
    }
    if tx1 <= tx0 || ty1 <= ty0 {
        return 0.0;
    }
    let tw = tx1 - tx0 + 1;
    let th = ty1 - ty0 + 1;

    const GRID: usize = 20;
    let n = (GRID * GRID) as f32;
    let mut sum_a = 0.0_f32;
    let mut sum_b = 0.0_f32;
    let mut sum_aa = 0.0_f32;
    let mut sum_bb = 0.0_f32;
    let mut sum_ab = 0.0_f32;

    for gy in 0..GRID {
        let sy = iy0 + ((gy * ih) / GRID).min(ih - 1);
        let ty = ty0 + ((gy * th) / GRID).min(th - 1);
        for gx in 0..GRID {
            let sx = ix0 + ((gx * iw) / GRID).min(iw - 1);
            let tx = tx0 + ((gx * tw) / GRID).min(tw - 1);
            let a = if mask[sy * mask_stride + sx] {
                1.0_f32
            } else {
                0.0_f32
            };
            let b = f32::from(icon_alpha[ty * icon_size + tx]) / 255.0;
            sum_a += a;
            sum_b += b;
            sum_aa += a * a;
            sum_bb += b * b;
            sum_ab += a * b;
        }
    }
    let cov = sum_ab - (sum_a * sum_b) / n;
    let var_a = (sum_aa - (sum_a * sum_a) / n).max(0.0);
    let var_b = (sum_bb - (sum_b * sum_b) / n).max(0.0);
    let denom = (var_a * var_b).sqrt();
    if denom <= 1e-4 { 0.0 } else { cov / denom }
}

fn knife_diagonal_score(
    mask: &[bool],
    stride: usize,
    ix0: usize,
    iy0: usize,
    iw: usize,
    ih: usize,
) -> f32 {
    let mut total_on = 0_usize;
    let mut diag1_on = 0_usize;
    let mut diag2_on = 0_usize;
    let mut off_diag_corners = 0_usize;
    let mut corner_cells = 0_usize;

    for ry in 0..ih {
        let ny = (ry as f32 + 0.5) / ih as f32;
        for rx in 0..iw {
            let nx = (rx as f32 + 0.5) / iw as f32;
            let on = mask[(iy0 + ry) * stride + (ix0 + rx)];
            if on {
                total_on += 1;
                if (nx - ny).abs() <= 0.24 {
                    diag1_on += 1;
                }
                if ((1.0 - nx) - ny).abs() <= 0.24 {
                    diag2_on += 1;
                }
            }
            let in_c1 = (nx < 0.28 && ny > 0.72) || (nx > 0.72 && ny < 0.28);
            let in_c2 = (nx < 0.28 && ny < 0.28) || (nx > 0.72 && ny > 0.72);
            if in_c1 || in_c2 {
                corner_cells += 1;
                if on {
                    off_diag_corners += 1;
                }
            }
        }
    }
    let fill = total_on as f32 / (iw * ih).max(1) as f32;
    if !(0.14..=0.58).contains(&fill) || total_on < 14 {
        return 0.0;
    }
    let best_diag = diag1_on.max(diag2_on) as f32 / total_on as f32;
    let corner_empty = 1.0 - (off_diag_corners as f32 / corner_cells.max(1) as f32);
    best_diag * 0.75 + corner_empty * 0.25
}

fn detect_local_assist_in_row(
    img: RgbView<'_>,
    bar_x0: usize,
    bar_x1: usize,
    y0: usize,
    y1: usize,
    local_agent: &str,
) -> bool {
    let Some(prep) = lookup_prepared_agent_portrait(local_agent) else {
        return false;
    };
    let bh = y1.saturating_sub(y0);
    if bh < 14 || bar_x0 < bh {
        return false;
    }
    let ps = ((bh * 72) / 100).max(10);
    let ay0 = y0 + (bh.saturating_sub(ps)) / 2;
    let ay1 = (ay0 + ps).min(img.height);
    let ph = ay1.saturating_sub(ay0);
    if ps < 8 || ph < 8 || prep.size == 0 {
        return false;
    }

    let search_x0 = bar_x0.saturating_sub(bh * 2);
    let search_x1 = (bar_x0 + bh * 2).min(bar_x1.saturating_sub(ps));
    if search_x0 + ps > search_x1 {
        return false;
    }
    let num_shifts = search_x1 - ps - search_x0 + 1;
    let span = search_x1 - search_x0;
    let p_size = prep.size;

    // Hoist horizontal resampling offsets once outside the shift loop.
    let mut sx_off = [0_usize; 32];
    let sx_off_slice: &[usize] = if p_size <= sx_off.len() {
        for (tx, slot) in sx_off.iter_mut().enumerate().take(p_size) {
            *slot = (((tx * 2 + 1) * ps) / (2 * p_size)).min(ps - 1);
        }
        &sx_off[..p_size]
    } else {
        return detect_local_assist_in_row_fallback(img, prep, search_x0, num_shifts, ay0, ps, ph);
    };

    // Unpack the `p_size` sampled rows over `search_x0..search_x1` into contiguous SoA f32 planes
    // once so the inner correlation evaluates 8 adjacent `sx` shifts in lockstep (contiguous SIMD
    // loads + FMA against the precomputed zero-mean unit-norm portrait vector).
    let plane_len = p_size * span;
    let mut rgb_planes = vec![0.0_f32; plane_len * 3];
    let (r_buf, gb_buf) = rgb_planes.split_at_mut(plane_len);
    let (g_buf, b_buf) = gb_buf.split_at_mut(plane_len);

    for ty in 0..p_size {
        let sy = ay0 + (((ty * 2 + 1) * ph) / (2 * p_size)).min(ph - 1);
        let base = ty * span;
        let r_dst = &mut r_buf[base..base + span];
        let g_dst = &mut g_buf[base..base + span];
        let b_dst = &mut b_buf[base..base + span];
        if let Some(row) = img.row_bytes(sy)
            && search_x1 <= img.width
        {
            let pixels = row[search_x0 * 3..search_x1 * 3].as_chunks::<3>().0;
            for (i, &px) in pixels.iter().enumerate() {
                r_dst[i] = f32::from(px[0]);
                g_dst[i] = f32::from(px[1]);
                b_dst[i] = f32::from(px[2]);
            }
        } else {
            for i in 0..span {
                let px = img.pixel(search_x0 + i, sy);
                r_dst[i] = f32::from(px[0]);
                g_dst[i] = f32::from(px[1]);
                b_dst[i] = f32::from(px[2]);
            }
        }
    }

    const ASSIST_NCC_THRESH: f32 = 0.56;
    let inv_n = prep.inv_n;
    let var_b = prep.var_b;

    let mut shift = 0_usize;
    while shift + 8 <= num_shifts {
        let mut sum_a = [0.0_f32; 8];
        let mut sum_aa = [0.0_f32; 8];
        let mut dot = [0.0_f32; 8];
        for (ty, &(start, end)) in prep.row_ranges.iter().enumerate() {
            let row_base = ty * span + shift;
            let r_row = &r_buf[row_base..];
            let g_row = &g_buf[row_base..];
            let b_row = &b_buf[row_base..];
            for tap in &prep.taps[usize::from(start)..usize::from(end)] {
                let xo = sx_off_slice[usize::from(tap.tx)];
                let rr = &r_row[xo..xo + 8];
                let gg = &g_row[xo..xo + 8];
                let bb = &b_row[xo..xo + 8];
                let wr = tap.wr;
                let wg = tap.wg;
                let wb = tap.wb;
                for k in 0..8 {
                    let r = rr[k];
                    let g = gg[k];
                    let b = bb[k];
                    sum_a[k] += r + g + b;
                    sum_aa[k] += r * r + g * g + b * b;
                    dot[k] += r * wr + g * wg + b * wb;
                }
            }
        }
        for k in 0..8 {
            if dot[k] <= 0.0 {
                continue;
            }
            let va = (sum_aa[k] - sum_a[k] * sum_a[k] * inv_n).max(0.0);
            if va * var_b > 1e-8 {
                let ncc = dot[k] / va.sqrt();
                if ncc >= ASSIST_NCC_THRESH {
                    return true;
                }
            }
        }
        shift += 8;
    }

    while shift < num_shifts {
        let mut sum_a = 0.0_f32;
        let mut sum_aa = 0.0_f32;
        let mut dot = 0.0_f32;
        for (ty, &(start, end)) in prep.row_ranges.iter().enumerate() {
            let row_base = ty * span + shift;
            let r_row = &r_buf[row_base..];
            let g_row = &g_buf[row_base..];
            let b_row = &b_buf[row_base..];
            for tap in &prep.taps[usize::from(start)..usize::from(end)] {
                let xo = sx_off_slice[usize::from(tap.tx)];
                let r = r_row[xo];
                let g = g_row[xo];
                let b = b_row[xo];
                sum_a += r + g + b;
                sum_aa += r * r + g * g + b * b;
                dot += r * tap.wr + g * tap.wg + b * tap.wb;
            }
        }
        if dot > 0.0 {
            let va = (sum_aa - sum_a * sum_a * inv_n).max(0.0);
            if va * var_b > 1e-8 && dot / va.sqrt() >= ASSIST_NCC_THRESH {
                return true;
            }
        }
        shift += 1;
    }

    false
}

fn detect_local_assist_in_row_fallback(
    img: RgbView<'_>,
    prep: &PreparedAgentPortrait,
    search_x0: usize,
    num_shifts: usize,
    ay0: usize,
    pw: usize,
    ph: usize,
) -> bool {
    for shift in 0..num_shifts {
        let ncc = correlate_rgb_patch_with_prepared(img, search_x0 + shift, ay0, pw, ph, prep);
        if ncc >= 0.56 {
            return true;
        }
    }
    false
}

fn correlate_rgb_patch_with_prepared(
    img: RgbView<'_>,
    x0: usize,
    y0: usize,
    pw: usize,
    ph: usize,
    prep: &PreparedAgentPortrait,
) -> f32 {
    if pw < 8 || ph < 8 || prep.size == 0 {
        return 0.0;
    }
    let p_size = prep.size;
    let mut sum_a = 0.0_f32;
    let mut sum_aa = 0.0_f32;
    let mut dot = 0.0_f32;
    for (ty, &(start, end)) in prep.row_ranges.iter().enumerate() {
        let sy = y0 + (((ty * 2 + 1) * ph) / (2 * p_size)).min(ph - 1);
        for tap in &prep.taps[usize::from(start)..usize::from(end)] {
            let tx = usize::from(tap.tx);
            let sx = x0 + (((tx * 2 + 1) * pw) / (2 * p_size)).min(pw - 1);
            let [r, g, b] = img.pixel(sx, sy);
            let rf = f32::from(r);
            let gf = f32::from(g);
            let bf = f32::from(b);
            sum_a += rf + gf + bf;
            sum_aa += rf * rf + gf * gf + bf * bf;
            dot += rf * tap.wr + gf * tap.wg + bf * tap.wb;
        }
    }
    let va = (sum_aa - sum_a * sum_a * prep.inv_n).max(0.0);
    if va * prep.var_b <= 1e-8 {
        0.0
    } else {
        dot / va.sqrt()
    }
}

/// Active killfeed row tracked across consecutive 5 Hz frames using physical upward-only scroll
/// tracking + horizontal `anchor_x` invariance + fuzzy 4×4 portrait similarity.
#[derive(Clone, Debug)]
struct TrackedRow {
    category: u8,
    y_center: f32,
    anchor_x: usize,
    first_seen_secs: f64,
    last_seen_secs: f64,
    streak_badge: Option<u8>,
    portrait_thumb: [u8; 48],
}

/// Stateful, zero-injection Valorant live auto-clipping tracker.
///
/// Tracks per-round (Standard) or per-streak (Deathmatch/TDM) kills, deduplicates scrolling rows
/// across 5 Hz polls using monotonic vertical tracking + `anchor_x` + fuzzy thumbnails, merges
/// chained multi-kills into ONE highlight clip, and honors every toggle in [`ValorantAutoClipConfig`].
#[derive(Debug)]
pub struct ValorantAutoClipTracker {
    active_match_id: Option<String>,
    active_map_name: Option<String>,
    active_game_mode: ValorantGameMode,
    active_mode_label: Option<String>,
    active_round: u32,
    /// Configured Instant Replay ring-buffer lookback length (seconds) so full-round single-clip
    /// auto-clipping safely fits an entire ~1m 40s Valorant round inside the active buffer.
    buffer_lookback_secs: u16,
    streak_seq: u32,
    last_round_ended_seq: u64,
    last_combat_start_seq: u64,
    streak_kills: u8,
    first_kill_qpc_hns: Option<QpcTimestamp>,
    /// Active pending auto-clip merge key so round-based matches capture ONE single clip per round
    /// and respawn modes never queue concurrent overlapping clips while waiting for a tail.
    active_clip_merge_key: Option<String>,
    active_clip_start_qpc_hns: Option<QpcTimestamp>,
    active_clip_flush_secs: f64,
    active_clip_flush_qpc_hns: Option<QpcTimestamp>,
    /// QPC end timestamp of the most recently completed auto-clip (clamps the next clip's
    /// pre-roll so rapid back-to-back clips do not duplicate 12+ seconds of old footage/bookmarks).
    last_auto_clip_end_qpc_hns: Option<QpcTimestamp>,
    active_rows: Vec<TrackedRow>,
    last_kill_emit_secs: f64,
    last_death_emit_secs: f64,
    last_assist_emit_secs: f64,
    /// Active local player agent name (propagated onto emitted `ReplayTrigger`s for `.vrf` POV).
    active_local_agent: Option<String>,
    /// Timestamp when the tracker entered Pre-Round / Buy Phase (`None` when in combat).
    buy_phase_entered_secs: Option<f64>,
}

impl Default for ValorantAutoClipTracker {
    fn default() -> Self {
        Self {
            active_match_id: None,
            active_map_name: None,
            active_game_mode: ValorantGameMode::default(),
            active_mode_label: None,
            active_round: 0,
            buffer_lookback_secs: 120,
            streak_seq: 0,
            last_round_ended_seq: 0,
            last_combat_start_seq: 0,
            streak_kills: 0,
            first_kill_qpc_hns: None,
            active_clip_merge_key: None,
            active_clip_start_qpc_hns: None,
            active_clip_flush_secs: 0.0,
            active_clip_flush_qpc_hns: None,
            last_auto_clip_end_qpc_hns: None,
            active_rows: Vec::new(),
            last_kill_emit_secs: 0.0,
            last_death_emit_secs: 0.0,
            last_assist_emit_secs: 0.0,
            active_local_agent: None,
            buy_phase_entered_secs: None,
        }
    }
}

impl ValorantAutoClipTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Update the live Instant Replay buffer length (seconds) so full-round single-clip spans
    /// always stay safely inside the available GOP ring buffer (`lookback_secs - 4`).
    pub fn set_buffer_lookback_secs(&mut self, lookback_secs: u16) {
        self.buffer_lookback_secs = lookback_secs.max(30);
    }

    /// Maximum single-clip duration for a full round in round-based modes (`~116 s` on a 2-minute
    /// buffer — covers an entire 1m 40s Valorant round + pre-roll + post-round tail in ONE clip!).
    #[inline]
    fn round_max_total_secs(&self) -> u16 {
        self.buffer_lookback_secs.saturating_sub(4).clamp(30, 118)
    }

    /// Flush any currently open auto-clip promptly (e.g., when a match ends or returns to lobby
    /// without firing a trailing `OnRoundEnded` log line).
    pub fn flush_active_clip(&mut self, now_qpc_hns: QpcTimestamp) -> Option<AutoClipDirective> {
        let key = self.active_clip_merge_key.take()?;
        self.active_clip_start_qpc_hns = None;
        self.active_clip_flush_secs = 0.0;
        self.active_clip_flush_qpc_hns = None;
        self.last_auto_clip_end_qpc_hns = Some(QpcTimestamp::from_hns(
            now_qpc_hns.as_hns().saturating_add(HNS_PER_SECOND),
        ));
        self.streak_kills = 0;
        self.first_kill_qpc_hns = None;
        self.active_rows.clear();
        Some(AutoClipDirective::ShortenRoundTail {
            merge_key: key,
            tail_secs: 1,
        })
    }

    pub fn reset_round(&mut self, round_number: u32) {
        self.active_round = round_number;
        self.streak_kills = 0;
        self.first_kill_qpc_hns = None;
        self.active_clip_merge_key = None;
        self.active_clip_start_qpc_hns = None;
        self.active_clip_flush_secs = 0.0;
        self.active_clip_flush_qpc_hns = None;
        self.active_rows.clear();
    }

    fn current_merge_key(&self) -> String {
        if self.active_game_mode.is_respawn_mode() {
            respawn_merge_key(self.active_match_id.as_deref(), self.streak_seq)
        } else {
            round_merge_key(self.active_match_id.as_deref(), self.active_round.max(1))
        }
    }

    fn current_mode_label(&self) -> String {
        self.active_mode_label
            .clone()
            .unwrap_or_else(|| self.active_game_mode.display_label().to_string())
    }

    /// Observe one 5 Hz live-match top-right killfeed crop alongside current `ShooterGame.log`
    /// state and emit zero or more [`AutoClipDirective`]s.
    pub fn observe_frame(
        &mut self,
        cfg: &ValorantAutoClipConfig,
        log_state: &ValorantReplayLogState,
        killfeed: RgbView<'_>,
        now_qpc_hns: QpcTimestamp,
        now_secs: f64,
    ) -> Vec<AutoClipDirective> {
        let mut actions = Vec::new();
        if !cfg.enabled
            || !cfg.any_event_enabled()
            || !log_state.in_live_match
            || log_state.in_replay
            || log_state.live_game_mode == ValorantGameMode::Range
        {
            return actions;
        }

        // Sync match, map, game mode, and round boundaries directly from `ShooterGame.log`.
        if self.active_match_id != log_state.live_match_id {
            self.active_match_id = log_state.live_match_id.clone();
            self.active_map_name = log_state.live_map_name.clone();
            self.active_game_mode = log_state.live_game_mode;
            self.active_mode_label = log_state.live_mode_label.clone();
            self.last_round_ended_seq = log_state.round_ended_seq;
            self.last_combat_start_seq = log_state.live_combat_start_seq;
            self.last_auto_clip_end_qpc_hns = None;
            self.streak_seq = 1;
            self.reset_round(log_state.live_round_number.max(1));
        } else {
            if log_state.live_map_name.is_some() {
                self.active_map_name = log_state.live_map_name.clone();
            }
            if log_state.live_mode_label.is_some() {
                self.active_mode_label = log_state.live_mode_label.clone();
            }
            if self.active_game_mode != log_state.live_game_mode {
                self.active_game_mode = log_state.live_game_mode;
                self.streak_seq = self.streak_seq.saturating_add(1);
                self.streak_kills = 0;
                self.first_kill_qpc_hns = None;
                self.active_clip_merge_key = None;
                self.active_clip_start_qpc_hns = None;
                self.active_clip_flush_secs = 0.0;
                self.active_clip_flush_qpc_hns = None;
            }
        }

        // Record completion of any previously scheduled auto-clip once its flush time has elapsed.
        if self.active_clip_merge_key.is_some() && now_secs >= self.active_clip_flush_secs {
            self.last_auto_clip_end_qpc_hns = self.active_clip_flush_qpc_hns.or(Some(now_qpc_hns));
            self.active_clip_merge_key = None;
            self.active_clip_start_qpc_hns = None;
            self.active_clip_flush_secs = 0.0;
            self.active_clip_flush_qpc_hns = None;
        }

        if log_state.round_ended_seq != self.last_round_ended_seq {
            let prev_key = self
                .active_clip_merge_key
                .clone()
                .unwrap_or_else(|| self.current_merge_key());
            let prev_round = self.active_round.max(1);
            self.last_round_ended_seq = log_state.round_ended_seq;
            self.last_auto_clip_end_qpc_hns = Some(QpcTimestamp::from_hns(
                now_qpc_hns.as_hns().saturating_add(2 * HNS_PER_SECOND),
            ));
            actions.push(AutoClipDirective::ShortenRoundTail {
                merge_key: prev_key,
                tail_secs: 2,
            });
            self.streak_seq = self.streak_seq.saturating_add(1);
            self.reset_round(log_state.live_round_number.max(prev_round + 1));
            return actions;
        }

        if log_state.live_local_agent.is_some() {
            self.active_local_agent = log_state.live_local_agent.clone();
        }

        if log_state.live_combat_start_seq != self.last_combat_start_seq {
            self.last_combat_start_seq = log_state.live_combat_start_seq;
            if self.active_round != log_state.live_round_number && log_state.live_round_number > 0 {
                self.reset_round(log_state.live_round_number);
            }
        }

        // Zero-vision Pre-Round / Buy-Phase suppression: barriers are UP in round-based modes
        // (`Standard`/`Swiftplay`/etc.), so kills are physically impossible. Prevents Tab
        // Scoreboard / Combat Report / sunlit map geometry during buy countdown from firing
        // phantom kills (with a 48 s safety timeout in case a barrier-drop log line is missed).
        let is_respawn = self.active_game_mode.is_respawn_mode();
        if !is_respawn && log_state.live_in_buy_phase {
            let entered = *self.buy_phase_entered_secs.get_or_insert(now_secs);
            if now_secs - entered <= 48.0 {
                self.active_rows.clear();
                return actions;
            }
        } else {
            self.buy_phase_entered_secs = None;
        }

        // Evict tracked rows absent for > 6.0 s (or naturally expired after >= 5.2 s total
        // display lifetime and absent for >= 0.35 s — Valorant killfeed rows live ~5.0–5.5 s, so
        // an expired Row 0 kill must NEVER linger and swallow the next kill spawning into Row 0!).
        self.active_rows.retain(|tr| {
            let absent = now_secs - tr.last_seen_secs;
            let age = now_secs - tr.first_seen_secs;
            if absent >= 0.35 && age >= 5.20 {
                return false;
            }
            absent <= 6.00
        });

        let rows = scan_killfeed_rows(killfeed, log_state.live_local_agent.as_deref(), cfg.assist);
        let mut used_prev = vec![false; self.active_rows.len()];
        let mut new_events: Vec<DetectedKillfeedRow> = Vec::new();

        // Match detected rows top-to-bottom against existing tracked rows (upward-or-stationary only!).
        for row in rows {
            let cat = row.kind.category_id();
            let bh = row.row_height.max(12) as f32;
            let anchor_tol = (row.row_height / 4).max(8);

            let mut best_idx: Option<usize> = None;
            let mut best_cost = f32::INFINITY;

            for (i, prev) in self.active_rows.iter().enumerate() {
                if used_prev[i] || prev.category != cat {
                    continue;
                }
                // Positive `dy` means the row scrolled UP (standard Valorant FIFO scroll).
                let dy = prev.y_center - row.y_center;
                if dy < -0.40 * bh || dy > 4.5 * bh {
                    continue;
                }

                let anchor_diff = row.anchor_x.abs_diff(prev.anchor_x);
                let same_anchor = anchor_diff <= anchor_tol;
                let stationary = dy.abs() <= 0.35 * bh;
                let absent_secs = (now_secs - prev.last_seen_secs).max(0.0);
                let mad = thumb_mad(&row.portrait_thumb, &prev.portrait_thumb);

                // Never merge two rows carrying distinct confirmed Roman numeral badges (`III != IV`)
                // when scrolling OR when the previous row disappeared (`absent >= 0.35s`) and a
                // strictly higher streak badge (`None -> III`, `II -> III`, `III -> IV`) spawned in
                // the same slot! Still allow single-frame stationary badge flicker while continuous.
                if let (Some(a), Some(b)) = (prev.streak_badge, row.streak_badge)
                    && a > 0
                    && b > 0
                    && a != b
                    && (!stationary || (absent_secs >= 0.35 && b > a))
                {
                    continue;
                }
                if absent_secs >= 0.35
                    && prev.streak_badge.is_none()
                    && row.streak_badge.is_some_and(|b| b >= 2)
                {
                    continue;
                }

                // Right-aligned killfeed `anchor_x` is constant to ±1 px across a row's lifetime.
                // When `anchor_x` jumps far (`> 2x anchor_tol`, e.g. different victim name length),
                // require tight portrait similarity so a brand-new kill in Row 0 never merges into
                // an expired kill purely via loose thumbnail MAD.
                let mad_limit_stationary = if anchor_diff > anchor_tol.saturating_mul(2) {
                    22.0
                } else {
                    50.0
                };
                let mad_limit_scroll = if anchor_diff > anchor_tol.saturating_mul(2) {
                    22.0
                } else {
                    38.0
                };

                let matched = (stationary && (same_anchor || mad <= mad_limit_stationary))
                    || (same_anchor && dy >= 0.0)
                    || mad <= mad_limit_scroll;

                if matched {
                    let cost = (if same_anchor { 0.0 } else { 30.0 }) + mad * 0.5 + dy.abs() * 0.2;
                    if cost < best_cost {
                        best_cost = cost;
                        best_idx = Some(i);
                    }
                }
            }

            if let Some(i) = best_idx {
                used_prev[i] = true;
                let prev = &mut self.active_rows[i];
                // Refresh thumbnail when scrolling upward (away from lower stats graphs).
                if row.y_center < prev.y_center - 2.0 {
                    prev.portrait_thumb = row.portrait_thumb;
                }
                prev.y_center = row.y_center;
                prev.anchor_x = row.anchor_x;
                prev.last_seen_secs = now_secs;
                if row.streak_badge.is_some_and(|b| b > 0) && prev.streak_badge.unwrap_or(0) == 0 {
                    prev.streak_badge = row.streak_badge;
                }
            } else {
                self.active_rows.push(TrackedRow {
                    category: cat,
                    y_center: row.y_center,
                    anchor_x: row.anchor_x,
                    first_seen_secs: now_secs,
                    last_seen_secs: now_secs,
                    streak_badge: row.streak_badge,
                    portrait_thumb: row.portrait_thumb,
                });
                used_prev.push(true);
                new_events.push(row);
            }
        }

        // Process brand-new events (stagger QPC by +50 ms when multiple events appear in the
        // same 200 ms poll so collateral/simultaneous kills always keep distinct exact markers!).
        for (ev_idx, row) in new_events.into_iter().enumerate() {
            let ev_qpc_hns = QpcTimestamp::from_hns(
                now_qpc_hns
                    .as_hns()
                    .saturating_add((ev_idx as i64) * 500_000),
            );
            match row.kind {
                KillfeedRowEventKind::LocalKill { method, headshot } => {
                    self.record_local_kill(
                        cfg,
                        method,
                        headshot,
                        row.streak_badge,
                        ev_qpc_hns,
                        now_secs,
                        &mut actions,
                    );
                }
                KillfeedRowEventKind::LocalDeath => {
                    if now_secs - self.last_death_emit_secs >= 3.0 {
                        self.last_death_emit_secs = now_secs;
                        let had_active_clip = self.active_clip_merge_key.is_some();
                        let prev_key = self
                            .active_clip_merge_key
                            .clone()
                            .unwrap_or_else(|| self.current_merge_key());
                        if is_respawn {
                            if self.streak_kills > 0 && had_active_clip {
                                actions.push(AutoClipDirective::ShortenRoundTail {
                                    merge_key: prev_key.clone(),
                                    tail_secs: 2,
                                });
                                let cap_flush_secs = now_secs + 2.0;
                                if self.active_clip_flush_secs > cap_flush_secs {
                                    self.active_clip_flush_secs = cap_flush_secs;
                                    self.active_clip_flush_qpc_hns = Some(QpcTimestamp::from_hns(
                                        ev_qpc_hns.as_hns().saturating_add(2 * HNS_PER_SECOND),
                                    ));
                                }
                            }
                            self.streak_kills = 0;
                            self.first_kill_qpc_hns = None;
                        }

                        if cfg.death {
                            let round = self.active_round.max(1);
                            let bm_prefix = if is_respawn {
                                "DM".to_string()
                            } else {
                                format!("R{round}")
                            };
                            actions.push(AutoClipDirective::AddBookmark {
                                qpc_hns: ev_qpc_hns,
                                label: format!("{bm_prefix} DEATH"),
                            });
                            // In round-based modes, NEVER prematurely split/flush a round clip on
                            // LocalDeath (Clove Ult / Sage Resurrect / post-mortem kills can still
                            // happen in the same round!). Hold ONE single round clip until
                            // `OnRoundEnded`, match end, or the 2-minute buffer cap.
                            let (death_merge_key, death_post, death_max) = if is_respawn {
                                (
                                    format!("{prev_key}-death"),
                                    cfg.post_sec.clamp(3, 5),
                                    cfg.pre_sec.saturating_add(cfg.post_sec).max(20),
                                )
                            } else {
                                self.extend_round_clip_window(
                                    prev_key.clone(),
                                    cfg.pre_sec,
                                    ev_qpc_hns,
                                    now_secs,
                                )
                            };
                            let mut trigger = ReplayTrigger::auto_event(
                                ev_qpc_hns,
                                "valorant-death",
                                cfg.pre_sec,
                                death_post,
                                "Valorant",
                                vec!["DEATH".into()],
                                self.active_match_id.clone(),
                                (!is_respawn).then_some(round),
                                Some(death_merge_key),
                            );
                            trigger.game_mode = Some(self.current_mode_label());
                            trigger.map_name = self.active_map_name.clone();
                            trigger.local_agent = self.active_local_agent.clone();
                            actions.push(AutoClipDirective::UpsertClip {
                                trigger,
                                max_total_secs: death_max,
                            });
                        }
                    }
                }
                KillfeedRowEventKind::LocalAssist => {
                    if now_secs - self.last_assist_emit_secs >= 2.5 {
                        self.last_assist_emit_secs = now_secs;
                        if cfg.assist {
                            let round = self.active_round.max(1);
                            let merge_key = self
                                .active_clip_merge_key
                                .clone()
                                .unwrap_or_else(|| self.current_merge_key());
                            let bm_prefix = if is_respawn {
                                "DM".to_string()
                            } else {
                                format!("R{round}")
                            };
                            actions.push(AutoClipDirective::AddBookmark {
                                qpc_hns: ev_qpc_hns,
                                label: format!("{bm_prefix} ASSIST"),
                            });
                            let (assist_key, assist_post, assist_max) = if is_respawn {
                                (
                                    format!("{merge_key}-assist"),
                                    cfg.post_sec,
                                    cfg.pre_sec.saturating_add(cfg.merge_window_sec).max(25),
                                )
                            } else {
                                // Merge assists into the single full-round clip in round-based modes.
                                self.extend_round_clip_window(
                                    merge_key,
                                    cfg.pre_sec,
                                    ev_qpc_hns,
                                    now_secs,
                                )
                            };
                            let mut trigger = ReplayTrigger::auto_event(
                                ev_qpc_hns,
                                "valorant-assist",
                                cfg.pre_sec,
                                assist_post,
                                "Valorant",
                                vec!["ASSIST".into()],
                                self.active_match_id.clone(),
                                (!is_respawn).then_some(round),
                                Some(assist_key),
                            );
                            trigger.game_mode = Some(self.current_mode_label());
                            trigger.map_name = self.active_map_name.clone();
                            trigger.local_agent = self.active_local_agent.clone();
                            actions.push(AutoClipDirective::UpsertClip {
                                trigger,
                                max_total_secs: assist_max,
                            });
                        }
                    }
                }
            }
        }

        actions
    }

    #[allow(clippy::too_many_arguments)]
    fn record_local_kill(
        &mut self,
        cfg: &ValorantAutoClipConfig,
        method: KillMethod,
        headshot: bool,
        streak_badge: Option<u8>,
        now_qpc_hns: QpcTimestamp,
        now_secs: f64,
        actions: &mut Vec<AutoClipDirective>,
    ) {
        let is_respawn = self.active_game_mode.is_respawn_mode();
        let since_prev_kill = (now_secs - self.last_kill_emit_secs).max(0.0);
        // Physics plausibility guard: one killfeed row cannot jump +3..+8 kills in <= 2 s!
        let max_badge_jump: u8 = if since_prev_kill <= 2.0 { 2 } else { 4 };

        if is_respawn {
            // Re-surfacing occluded multi-kill row guard: without dying, a genuine new kill within
            // the killfeed's 6.5 s display lifetime cannot carry a multi-kill badge `<= streak_kills`.
            if let Some(k) = streak_badge
                && k >= 2
                && k <= self.streak_kills
                && since_prev_kill <= 6.5
            {
                return;
            }
            match streak_badge {
                Some(k) if k >= 2 && k <= self.streak_kills.saturating_add(max_badge_jump) => {
                    if self.streak_kills == 0 || k < self.streak_kills {
                        self.first_kill_qpc_hns = Some(now_qpc_hns);
                    }
                    self.streak_kills = k;
                }
                Some(k) if k >= 2 => {
                    // Implausible single-frame badge jump (e.g. `2 -> 10` in 0.2 s): advance safely.
                    if self.streak_kills > 0 && since_prev_kill <= 12.0 {
                        self.streak_kills = self.streak_kills.saturating_add(1);
                    } else {
                        self.first_kill_qpc_hns = Some(now_qpc_hns);
                        self.streak_kills = 1;
                    }
                }
                Some(0) => {
                    // Mint-teal streak badge visible, numeral blurred -> continue current streak (`>= 2K`).
                    self.streak_kills = self.streak_kills.saturating_add(1).max(2);
                }
                _ => {
                    // No Roman numeral badge (or `I`) -> Valorant Single Kill!
                    // Keep rapid kills <= 4.5 s chained only as a fallback if a badge was occluded.
                    if self.streak_kills > 0 && since_prev_kill <= 4.5 {
                        self.streak_kills = self.streak_kills.saturating_add(1);
                    } else {
                        self.first_kill_qpc_hns = Some(now_qpc_hns);
                        self.streak_kills = 1;
                    }
                }
            }
        } else {
            // Round-based modes (Competitive / Unrated / Swiftplay / Premier):
            // Valorant's killfeed Roman numeral badge (`II`, `III`, `IV`, `V`...) strictly
            // increases within a round. If a "new" row carries a confirmed badge `k <= streak_kills`
            // (e.g. a 4K `IV` row emerging from behind overlapping FPS/RTT stats graphs 3 s later
            // when the top row expires), it is an already-counted earlier kill — NEVER fabricate a
            // phantom 5th kill (`ACE`)!
            if let Some(k) = streak_badge
                && (1..=10).contains(&k)
                && k <= self.streak_kills
            {
                return;
            }
            self.streak_kills = self.streak_kills.saturating_add(1);
            if let Some(k) = streak_badge
                && (2..=7).contains(&k)
                && k <= self.streak_kills.saturating_add(1)
            {
                self.streak_kills = self.streak_kills.max(k);
            }
        }

        self.last_kill_emit_secs = now_secs;
        let first_qpc = *self.first_kill_qpc_hns.get_or_insert(now_qpc_hns);

        let (label, tier_tag): (String, String) = match self.streak_kills {
            1 => ("valorant-kill".into(), "KILL".into()),
            2 => ("valorant-2k".into(), "2K".into()),
            3 => ("valorant-3k".into(), "3K".into()),
            4 => ("valorant-4k".into(), "4K".into()),
            5 if !is_respawn => ("valorant-ace".into(), "ACE".into()),
            k if !is_respawn => (format!("valorant-{k}k-ace"), format!("{k}K")),
            k => (format!("valorant-{k}k"), format!("{k}K")),
        };
        let mut tags = vec![tier_tag.clone()];
        if !is_respawn && self.streak_kills >= 6 {
            tags.push("ACE".into());
        }
        let bm_suffix = match method {
            KillMethod::Knife => {
                tags.push("KNIFE".into());
                " (KNIFE)"
            }
            KillMethod::Utility => {
                tags.push("UTILITY".into());
                " (UTIL)"
            }
            KillMethod::Gun if headshot => " [HS]",
            KillMethod::Gun => "",
        };

        let round = self.active_round.max(1);
        let bm_prefix = if is_respawn {
            "DM".to_string()
        } else {
            format!("R{round}")
        };

        // Always stamp EVERY individual kill on the in-memory QPC bookmark ring (never combine
        // kills into 1 marker!) so even when 1K/2K are disabled and only 3K+ triggers a save,
        // the saved clip still shows all 3 exact kill-by-kill Skull / Crosshair icons on its timeline.
        actions.push(AutoClipDirective::AddBookmark {
            qpc_hns: now_qpc_hns,
            label: format!("{bm_prefix} {tier_tag}{bm_suffix}"),
        });

        let tier_enabled = match self.streak_kills {
            1 => cfg.kill,
            2 => cfg.double_kill,
            3 => cfg.triple_kill,
            4 => cfg.quadra_kill,
            _ => cfg.ace,
        };
        let method_enabled = match method {
            KillMethod::Knife => cfg.knife_kill,
            KillMethod::Utility => cfg.utility_kill,
            KillMethod::Gun => false,
        };
        if !tier_enabled && !method_enabled {
            return;
        }

        let max_total = if is_respawn {
            cfg.pre_sec
                .saturating_add(cfg.merge_window_sec)
                .saturating_add(35)
                .clamp(30, 90)
        } else {
            // Full-round single-clip window sized to the live replay buffer (e.g. ~116 s on a 2-min
            // buffer covers a full 1m 40s Valorant round without splitting into separated clips!).
            self.round_max_total_secs()
        };
        let max_span = if is_respawn {
            45_i64
        } else {
            i64::from(max_total.saturating_sub(4))
        };
        let streak_span_secs = ((now_qpc_hns.as_hns().saturating_sub(first_qpc.as_hns()))
            / HNS_PER_SECOND)
            .clamp(0, max_span) as u16;
        let max_pre = max_total.saturating_sub(4).max(cfg.pre_sec.min(max_total));
        let mut effective_pre = cfg.pre_sec.saturating_add(streak_span_secs).min(max_pre);
        let effective_post = if is_respawn {
            cfg.post_sec.max(cfg.merge_window_sec.min(8))
        } else {
            // Hold the single round clip open for the entire round (shortened cleanly to +2 s on
            // `OnRoundEnded` or +1 s on match end) so Clove Ult / Sage Resurrect / multi-kills
            // spaced 40–90 s apart NEVER split into duplicate clips!
            max_total.saturating_sub(effective_pre).max(4)
        };

        // Never spawn two concurrent overlapping auto-clips in respawn modes while a pending clip
        // is still waiting to flush (unless the pending clip has already spanned > 42 s).
        let reusing_pending_clip = is_respawn
            && self.active_clip_merge_key.is_some()
            && now_secs < self.active_clip_flush_secs
            && self.active_clip_start_qpc_hns.is_none_or(|start_qpc| {
                now_qpc_hns.as_hns().saturating_sub(start_qpc.as_hns()) <= 42 * HNS_PER_SECOND
            });

        let merge_key = if is_respawn {
            if reusing_pending_clip {
                self.active_clip_merge_key
                    .clone()
                    .unwrap_or_else(|| self.current_merge_key())
            } else {
                self.streak_seq = self.streak_seq.saturating_add(1);
                let key = self.current_merge_key();
                self.active_clip_merge_key = Some(key.clone());
                self.active_clip_start_qpc_hns = Some(now_qpc_hns);
                key
            }
        } else {
            let key = self.current_merge_key();
            if self.active_clip_merge_key.as_deref() != Some(key.as_str()) {
                self.active_clip_merge_key = Some(key.clone());
                self.active_clip_start_qpc_hns = Some(first_qpc);
            }
            key
        };

        // Non-overlap pre-roll clamping: if a previous auto-clip JUST finished flushing a few
        // seconds ago, clamp the brand-new clip's pre-roll so it starts at most 2 s before the
        // previous clip ended (keeping at least 4 s of lead-in before the new kill) instead of
        // duplicating 12+ seconds of old footage and old bookmarks.
        if !reusing_pending_clip
            && (is_respawn || self.streak_kills == 1)
            && let Some(prev_end_qpc) = self.last_auto_clip_end_qpc_hns
        {
            let since_prev_flush_secs =
                ((now_qpc_hns.as_hns().saturating_sub(prev_end_qpc.as_hns())) / HNS_PER_SECOND)
                    .max(0) as u16;
            let min_lead = cfg.pre_sec.min(4);
            let non_overlap_pre = since_prev_flush_secs.saturating_add(2).max(min_lead);
            effective_pre = effective_pre.min(non_overlap_pre);
        }

        let scheduled_flush_secs = now_secs + f64::from(effective_post);
        if scheduled_flush_secs > self.active_clip_flush_secs {
            self.active_clip_flush_secs = scheduled_flush_secs;
            self.active_clip_flush_qpc_hns = Some(QpcTimestamp::from_hns(
                now_qpc_hns
                    .as_hns()
                    .saturating_add(i64::from(effective_post) * HNS_PER_SECOND),
            ));
        }

        let mut trigger = ReplayTrigger::auto_event(
            now_qpc_hns,
            label,
            effective_pre,
            effective_post,
            "Valorant",
            tags,
            self.active_match_id.clone(),
            (!is_respawn).then_some(round),
            Some(merge_key),
        );
        trigger.game_mode = Some(self.current_mode_label());
        trigger.map_name = self.active_map_name.clone();
        trigger.local_agent = self.active_local_agent.clone();
        actions.push(AutoClipDirective::UpsertClip {
            trigger,
            max_total_secs: max_total,
        });
    }

    fn extend_round_clip_window(
        &mut self,
        merge_key: String,
        pre_sec: u16,
        ev_qpc_hns: QpcTimestamp,
        now_secs: f64,
    ) -> (String, u16, u16) {
        if self.active_clip_merge_key.is_none() {
            self.active_clip_merge_key = Some(merge_key.clone());
            self.active_clip_start_qpc_hns = Some(ev_qpc_hns);
        }
        let r_max = self.round_max_total_secs();
        let elapsed = self
            .active_clip_start_qpc_hns
            .map(|s| {
                ((ev_qpc_hns.as_hns().saturating_sub(s.as_hns())) / HNS_PER_SECOND).max(0) as u16
            })
            .unwrap_or(0);
        let post = r_max.saturating_sub(pre_sec.saturating_add(elapsed)).max(4);
        let scheduled_flush = now_secs + f64::from(post);
        if scheduled_flush > self.active_clip_flush_secs {
            self.active_clip_flush_secs = scheduled_flush;
            self.active_clip_flush_qpc_hns = Some(QpcTimestamp::from_hns(
                ev_qpc_hns
                    .as_hns()
                    .saturating_add(i64::from(post) * HNS_PER_SECOND),
            ));
        }
        (merge_key, post, r_max)
    }
}

fn round_merge_key(match_id: Option<&str>, round: u32) -> String {
    let prefix = match_id
        .map(|m| m.chars().take(8).collect::<String>())
        .unwrap_or_else(|| "live".into());
    format!("val-{prefix}-r{round}")
}

fn respawn_merge_key(match_id: Option<&str>, streak_seq: u32) -> String {
    let prefix = match_id
        .map(|m| m.chars().take(8).collect::<String>())
        .unwrap_or_else(|| "live".into());
    format!("val-{prefix}-dm-s{streak_seq}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paint_rect(
        buf: &mut [u8],
        w: usize,
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
        rgb: [u8; 3],
    ) {
        for y in y0..y1 {
            for x in x0..x1 {
                let off = (y * w + x) * 3;
                buf[off] = rgb[0];
                buf[off + 1] = rgb[1];
                buf[off + 2] = rgb[2];
            }
        }
    }

    fn paint_roman_badge(
        buf: &mut [u8],
        w: usize,
        gold_x0: usize,
        y0: usize,
        bh: usize,
        numeral: &str,
    ) {
        let bx0 = gold_x0.saturating_sub(bh + 6);
        let bx1 = gold_x0.saturating_sub(1);
        paint_rect(buf, w, bx0, y0 + 2, bx1, y0 + bh - 2, [74, 198, 178]);

        let mut cx = bx0 + 5;
        let gy0 = y0 + (bh * 45) / 100;
        let gh = (bh * 32) / 100;
        for ch in numeral.chars() {
            match ch {
                'I' => {
                    paint_rect(buf, w, cx, gy0, cx + 2, gy0 + gh, [252, 252, 252]);
                    cx += 4;
                }
                'V' => {
                    for row in 0..gh {
                        let inset = (row * 3) / gh.max(1);
                        let lx = cx + inset;
                        let rx = (cx + 6).saturating_sub(inset);
                        paint_rect(
                            buf,
                            w,
                            lx,
                            gy0 + row,
                            lx + 2,
                            gy0 + row + 1,
                            [252, 252, 252],
                        );
                        paint_rect(
                            buf,
                            w,
                            rx,
                            gy0 + row,
                            rx + 2,
                            gy0 + row + 1,
                            [252, 252, 252],
                        );
                    }
                    cx += 10;
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_killfeed_bar_skeleton(
        buf: &mut [u8],
        w: usize,
        x0: usize,
        y0: usize,
        bw: usize,
        bh: usize,
        left_ally: bool,
        right_ally: bool,
        left_gold: bool,
        right_gold: bool,
        victim_portrait_rgb: Option<[u8; 3]>,
        roman_badge: Option<&str>,
    ) {
        let mid = x0 + (bw * 55) / 100;
        let left_col = if left_ally {
            [68, 178, 162]
        } else {
            [215, 86, 86]
        };
        let right_col = if right_ally {
            [68, 178, 162]
        } else {
            [215, 86, 86]
        };
        paint_rect(buf, w, x0, y0, mid, y0 + bh, left_col);
        paint_rect(buf, w, mid, y0, x0 + bw, y0 + bh, right_col);

        if let Some(rgb) = victim_portrait_rgb {
            paint_rect(buf, w, x0 + bw - bh, y0 + 2, x0 + bw - 2, y0 + bh - 2, rgb);
        }
        if left_gold {
            paint_rect(buf, w, x0, y0, x0 + 5, y0 + bh, [231, 236, 119]);
            paint_rect(buf, w, x0, y0, x0 + bh * 2, y0 + 2, [231, 236, 119]);
            paint_rect(
                buf,
                w,
                x0,
                y0 + bh - 2,
                x0 + bh * 2,
                y0 + bh,
                [231, 236, 119],
            );
        }
        if right_gold {
            paint_rect(buf, w, x0 + bw - 5, y0, x0 + bw, y0 + bh, [231, 236, 119]);
            paint_rect(
                buf,
                w,
                x0 + bw - bh * 2,
                y0,
                x0 + bw,
                y0 + 2,
                [231, 236, 119],
            );
            paint_rect(
                buf,
                w,
                x0 + bw - bh * 2,
                y0 + bh - 2,
                x0 + bw,
                y0 + bh,
                [231, 236, 119],
            );
        }
        if let Some(num) = roman_badge {
            paint_roman_badge(buf, w, x0, y0, bh, num);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_synthetic_killfeed_row(
        buf: &mut [u8],
        w: usize,
        x0: usize,
        y0: usize,
        bw: usize,
        bh: usize,
        left_ally: bool,
        right_ally: bool,
        left_gold: bool,
        right_gold: bool,
        victim_seed: u8,
        draw_knife: bool,
        draw_stats_graph: bool,
        roman_badge: Option<&str>,
    ) {
        draw_killfeed_bar_skeleton(
            buf,
            w,
            x0,
            y0,
            bw,
            bh,
            left_ally,
            right_ally,
            left_gold,
            right_gold,
            Some([
                40_u8.wrapping_add(victim_seed),
                70_u8.wrapping_add(victim_seed / 2),
                180_u8.wrapping_sub(victim_seed),
            ]),
            roman_badge,
        );
        if draw_knife {
            let kx0 = x0 + (bw * 44) / 100;
            let ky0 = y0 + (bh * 22) / 100;
            for i in 0..14 {
                paint_rect(
                    buf,
                    w,
                    kx0 + i,
                    ky0 + i,
                    kx0 + i + 3,
                    ky0 + i + 2,
                    [250, 250, 250],
                );
            }
        } else {
            // Realistic rifle silhouette (receiver + barrel + hanging grip & magazine) so unit
            // tests distinguish rifles (`ih ~ 18`, `fill ~ 0.44`) from sleek horizontal knives.
            let rx0 = x0 + (bw * 38) / 100;
            let ry0 = y0 + (bh * 24) / 100;
            paint_rect(buf, w, rx0, ry0, rx0 + 54, ry0 + 7, [250, 250, 250]);
            paint_rect(
                buf,
                w,
                rx0 + 8,
                ry0 + 7,
                rx0 + 15,
                ry0 + 16,
                [250, 250, 250],
            );
            paint_rect(
                buf,
                w,
                rx0 + 26,
                ry0 + 7,
                rx0 + 34,
                ry0 + 18,
                [250, 250, 250],
            );
        }
        if draw_stats_graph {
            paint_rect(
                buf,
                w,
                x0 + 35,
                y0 + 6,
                x0 + bw - 20,
                y0 + 7,
                [255, 255, 255],
            );
            paint_rect(
                buf,
                w,
                x0 + 35,
                y0 + bh - 4,
                x0 + bw - 20,
                y0 + bh - 3,
                [255, 255, 255],
            );
            paint_rect(
                buf,
                w,
                x0 + 40,
                y0 + 12,
                x0 + bw - 30,
                y0 + 14,
                [90, 210, 240],
            );
        }
    }

    #[test]
    fn detects_local_kills_over_stats_graph_and_green_wall_with_zero_scroll_duplicates() {
        let kf_w = 600;
        let kf_h = 310;
        let mut kf = vec![20_u8; kf_w * kf_h * 3];

        let cfg = ValorantAutoClipConfig {
            enabled: true,
            pre_sec: 12,
            post_sec: 6,
            merge_window_sec: 10,
            kill: false,
            double_kill: false,
            triple_kill: true,
            quadra_kill: true,
            ace: true,
            death: true,
            assist: false,
            knife_kill: true,
            utility_kill: true,
        };
        let mut log = ValorantReplayLogState {
            in_live_match: true,
            live_match_id: Some("7f3394f5-4940-413b-87ba-f9231317491f".into()),
            live_local_agent: Some("Hush".into()),
            live_game_mode: ValorantGameMode::Standard,
            live_round_number: 3,
            ..Default::default()
        };
        let mut tracker = ValorantAutoClipTracker::new();

        // Kill 1 (row 2, stats graph overlap) -> silently counted (kill=false)
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 220, 96, 360, 34, true, false, true, false, 10, false, true, None,
        );
        let a1 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(100 * HNS_PER_SECOND),
            100.0,
        );
        assert!(
            !a1.iter()
                .any(|d| matches!(d, AutoClipDirective::UpsertClip { .. })),
            "solo rifle kill stays silent for clipping when kill=false"
        );
        assert!(
            a1.iter().any(
                |d| matches!(d, AutoClipDirective::AddBookmark { label, .. } if label == "R3 KILL")
            ),
            "solo kill still stamps exact kill-by-kill bookmark in memory so later 3K includes Kill #1"
        );

        // Scroll Kill 1 UP to row 1 AND change background to bright green Bind wall -> ZERO duplicate!
        for px in kf.as_chunks_mut::<3>().0 {
            px[0] = 72;
            px[1] = 195;
            px[2] = 158;
        }
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 220, 56, 360, 34, true, false, true, false, 10, false, false, None,
        );
        let a1_scroll = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(100 * HNS_PER_SECOND + 4_000_000),
            100.4,
        );
        assert!(
            a1_scroll.is_empty(),
            "upward scroll + green wall must not duplicate Kill 1"
        );

        // Kill 2 (KNIFE!) enters below Kill 1 at row 2 (within continuous 5 Hz tracking) -> triggers immediately!
        draw_synthetic_killfeed_row(
            &mut kf,
            kf_w,
            220,
            96,
            360,
            34,
            true,
            false,
            true,
            false,
            70,
            true,
            false,
            Some("II"),
        );
        let a2 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(101 * HNS_PER_SECOND),
            101.0,
        );
        assert!(a2.iter().any(|d| matches!(
            d,
            AutoClipDirective::UpsertClip { trigger, .. }
            if trigger.event_tags.contains(&"KNIFE".to_string())
        )));

        // Kill 3 enters below Kill 2 at row 3 with Roman badge `III` -> upgrades to valorant-3k!
        draw_synthetic_killfeed_row(
            &mut kf,
            kf_w,
            220,
            136,
            360,
            34,
            true,
            false,
            true,
            false,
            130,
            false,
            true,
            Some("III"),
        );
        let a3 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(102 * HNS_PER_SECOND),
            102.0,
        );
        let clip3 = a3
            .iter()
            .find_map(|d| match d {
                AutoClipDirective::UpsertClip { trigger, .. } => Some(trigger),
                _ => None,
            })
            .expect("3K must emit merged clip");
        assert_eq!(clip3.label, "valorant-3k");
        assert!(clip3.pre_sec >= 14);

        // Round ends -> ShortenRoundTail
        log.round_ended_seq += 1;
        log.live_round_number = 4;
        let a_end = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(103 * HNS_PER_SECOND),
            103.0,
        );
        assert!(
            a_end
                .iter()
                .any(|d| matches!(d, AutoClipDirective::ShortenRoundTail { tail_secs: 2, .. }))
        );
    }

    #[test]
    fn rejects_enemy_killjoy_yellow_on_red_bar_and_handles_deathmatch_roman_streaks() {
        let kf_w = 600;
        let kf_h = 310;
        let mut kf = vec![24_u8; kf_w * kf_h * 3];

        let cfg = ValorantAutoClipConfig {
            enabled: true,
            kill: true,
            double_kill: true,
            triple_kill: true,
            quadra_kill: true,
            ace: true,
            death: false,
            assist: false,
            knife_kill: true,
            utility_kill: false,
            ..Default::default()
        };
        let log = ValorantReplayLogState {
            in_live_match: true,
            live_match_id: Some("d93600ec-8bde-4b9b-ae59-332a9fbfabfb".into()),
            live_local_agent: Some("Clove".into()),
            live_game_mode: ValorantGameMode::Deathmatch,
            live_round_number: 1,
            ..Default::default()
        };
        let mut tracker = ValorantAutoClipTracker::new();

        // 1. Enemy Killjoy on a RED-on-RED Deathmatch bar with bright yellow portrait pixels -> MUST BE IGNORED!
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 220, 20, 360, 34, false, false, true, false, 44, false, false, None,
        );
        let a_kj = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(10 * HNS_PER_SECOND),
            10.0,
        );
        assert!(
            a_kj.is_empty(),
            "red-on-red enemy Killjoy bar must never trigger a local kill"
        );

        // 2. Real DM single kill (no Roman badge) at t=17s -> `valorant-kill` (1K)
        kf.fill(24);
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 220, 96, 360, 34, true, false, true, false, 15, false, false, None,
        );
        let a_dm1 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(17 * HNS_PER_SECOND),
            17.0,
        );
        assert!(a_dm1.iter().any(|d| matches!(
            d,
            AutoClipDirective::UpsertClip { trigger, .. } if trigger.label == "valorant-kill"
        )));

        // 3. Another separated DM single kill (no badge) 7s later -> stays `valorant-kill`, NOT 2K/ACE!
        kf.fill(24);
        let _ = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(22 * HNS_PER_SECOND),
            22.0,
        );
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 220, 56, 360, 34, true, false, true, false, 95, false, false, None,
        );
        let a_dm2 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(24 * HNS_PER_SECOND),
            24.0,
        );
        assert!(a_dm2.iter().any(|d| matches!(
            d,
            AutoClipDirective::UpsertClip { trigger, .. } if trigger.label == "valorant-kill"
        )));

        // 4. Genuine Deathmatch multi-kill streak advancing II -> III -> IV -> V -> `valorant-5k` (`5K`, NOT `ACE`!)
        for (idx, (sym, ts)) in [("II", 24.4), ("III", 24.8), ("IV", 25.2), ("V", 25.6)]
            .into_iter()
            .enumerate()
        {
            kf.fill(24);
            let y0 = 20 + idx * 38;
            draw_synthetic_killfeed_row(
                &mut kf,
                kf_w,
                220,
                y0,
                360,
                34,
                true,
                false,
                true,
                false,
                140 + (idx as u8) * 20,
                false,
                false,
                Some(sym),
            );
            let acts = tracker.observe_frame(
                &cfg,
                &log,
                RgbView {
                    width: kf_w,
                    height: kf_h,
                    data: &kf,
                },
                QpcTimestamp::from_hns((ts * HNS_PER_SECOND as f64) as i64),
                ts,
            );
            if sym == "V" {
                let clip5 = acts
                    .iter()
                    .find_map(|d| match d {
                        AutoClipDirective::UpsertClip { trigger, .. } => Some(trigger),
                        _ => None,
                    })
                    .expect("DM 5K streak must emit clip");
                assert_eq!(clip5.label, "valorant-5k");
                assert_eq!(clip5.event_tags, vec!["5K"]);
            }
        }

        // 5. Local Death resets DM streak internally even when `cfg.death == false`!
        kf.fill(24);
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 220, 20, 360, 34, false, true, false, true, 30, false, false, None,
        );
        let a_dead = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(28 * HNS_PER_SECOND),
            28.0,
        );
        assert!(
            a_dead
                .iter()
                .any(|d| matches!(d, AutoClipDirective::ShortenRoundTail { .. }))
        );
        assert_eq!(tracker.streak_kills, 0);
    }

    #[test]
    fn decodes_roman_numeral_badges_and_utility_assist_death_and_suppresses_replay_and_range() {
        let kf_w = 600;
        let kf_h = 310;
        let mut kf = vec![20_u8; kf_w * kf_h * 3];

        // Verify Roman badge decoder across II, III, IV, V, VI, VII
        for (sym, expected) in [
            ("II", 2),
            ("III", 3),
            ("IV", 4),
            ("V", 5),
            ("VI", 6),
            ("VII", 7),
        ] {
            kf.fill(20);
            draw_synthetic_killfeed_row(
                &mut kf,
                kf_w,
                220,
                20,
                360,
                34,
                true,
                false,
                true,
                false,
                12,
                false,
                false,
                Some(sym),
            );
            let rows = scan_killfeed_rows(
                RgbView {
                    width: kf_w,
                    height: kf_h,
                    data: &kf,
                },
                None,
                false,
            );
            assert_eq!(rows.len(), 1, "expected 1 row for {sym}");
            assert_eq!(
                rows[0].streak_badge,
                Some(expected),
                "failed decoding Roman badge {sym}"
            );
        }

        // Utility kill (Raze E), Death, Assist, and Range/Replay suppression
        let cfg = ValorantAutoClipConfig {
            enabled: true,
            kill: true,
            death: true,
            assist: true,
            utility_kill: true,
            ..Default::default()
        };
        let mut log = ValorantReplayLogState {
            in_live_match: true,
            live_match_id: Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into()),
            live_local_agent: Some("Raze".into()),
            live_game_mode: ValorantGameMode::Standard,
            live_round_number: 2,
            ..Default::default()
        };
        let mut tracker = ValorantAutoClipTracker::new();

        kf.fill(20);
        let rx0 = 220;
        let ry0 = 20;
        let rbw = 360;
        let rbh = 34;
        draw_killfeed_bar_skeleton(
            &mut kf, kf_w, rx0, ry0, rbw, rbh, true, false, true, false, None, None,
        );
        let raze_nade = lookup_ability_icon("Raze", AbilitySlot::E).expect("Raze E icon packed");
        let icon_x = rx0 + (rbw * 42) / 100;
        let icon_y = ry0 + 5;
        for ty in 0..22 {
            let sy = (ty * raze_nade.size) / 22;
            for tx in 0..22 {
                let sx = (tx * raze_nade.size) / 22;
                if raze_nade.alpha[sy * raze_nade.size + sx] >= 120 {
                    let off = ((icon_y + ty) * kf_w + (icon_x + tx)) * 3;
                    kf[off] = 248;
                    kf[off + 1] = 248;
                    kf[off + 2] = 248;
                }
            }
        }
        let a_util = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(20 * HNS_PER_SECOND),
            20.0,
        );
        assert!(a_util.iter().any(|d| matches!(
            d,
            AutoClipDirective::UpsertClip { trigger, .. }
            if trigger.event_tags.contains(&"UTILITY".to_string())
        )));

        // Death
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 220, 62, 360, 34, false, true, false, true, 90, false, false, None,
        );
        let a_death = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(23 * HNS_PER_SECOND),
            23.0,
        );
        assert!(a_death.iter().any(|d| matches!(
            d,
            AutoClipDirective::UpsertClip { trigger, .. } if trigger.label == "valorant-death"
        )));

        // Assist
        let ax0 = 220;
        let ay0 = 104;
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, ax0, ay0, 360, 34, true, false, false, false, 150, false, false, None,
        );
        let raze_p = lookup_agent_portrait("Raze").expect("Raze portrait packed");
        let ps = 24;
        let px0 = ax0 - ps - 4;
        let py0 = ay0 + (34 - ps) / 2;
        for ty in 0..ps {
            let sy = (((ty * 2 + 1) * raze_p.size) / (2 * ps)).min(raze_p.size - 1);
            for tx in 0..ps {
                let sx = (((tx * 2 + 1) * raze_p.size) / (2 * ps)).min(raze_p.size - 1);
                let po = (sy * raze_p.size + sx) * 4;
                if raze_p.rgba[po + 3] >= 128 {
                    let off = ((py0 + ty) * kf_w + (px0 + tx)) * 3;
                    kf[off] = raze_p.rgba[po];
                    kf[off + 1] = raze_p.rgba[po + 1];
                    kf[off + 2] = raze_p.rgba[po + 2];
                }
            }
        }
        let a_ast = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(26 * HNS_PER_SECOND),
            26.0,
        );
        assert!(a_ast.iter().any(|d| matches!(
            d,
            AutoClipDirective::UpsertClip { trigger, .. } if trigger.label == "valorant-assist"
        )));

        // Range & Replay Mode suppress everything!
        log.live_game_mode = ValorantGameMode::Range;
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 220, 146, 360, 34, true, false, true, false, 200, false, false, None,
        );
        assert!(
            tracker
                .observe_frame(
                    &cfg,
                    &log,
                    RgbView {
                        width: kf_w,
                        height: kf_h,
                        data: &kf
                    },
                    QpcTimestamp::from_hns(30 * HNS_PER_SECOND),
                    30.0,
                )
                .is_empty()
        );
        log.live_game_mode = ValorantGameMode::Standard;
        log.in_replay = true;
        assert!(
            tracker
                .observe_frame(
                    &cfg,
                    &log,
                    RgbView {
                        width: kf_w,
                        height: kf_h,
                        data: &kf
                    },
                    QpcTimestamp::from_hns(31 * HNS_PER_SECOND),
                    31.0,
                )
                .is_empty()
        );
    }

    #[test]
    fn lotus_blue_sky_and_clouds_never_trigger_fake_10k_or_duplicate_overlapping_dm_clips() {
        let kf_w = 614;
        let kf_h = 316;
        let mut kf = vec![90_u8; kf_w * kf_h * 3];

        let cfg = ValorantAutoClipConfig {
            enabled: true,
            pre_sec: 15,
            post_sec: 7,
            merge_window_sec: 12,
            kill: true,
            double_kill: true,
            triple_kill: true,
            quadra_kill: true,
            ace: true,
            ..Default::default()
        };
        let log = ValorantReplayLogState {
            in_live_match: true,
            live_match_id: Some("bbd09923-c9cd-4a14-b650-696e3989c3bb".into()),
            live_map_name: Some("Lotus".into()),
            live_game_mode: ValorantGameMode::Deathmatch,
            live_mode_label: Some("Deathmatch".into()),
            ..Default::default()
        };
        let mut tracker = ValorantAutoClipTracker::new();

        // 1. Real 1st kill over brown Lotus wall (no streak badge).
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 229, 70, 360, 34, true, false, true, false, 60, false, false, None,
        );
        let a1 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(20 * HNS_PER_SECOND),
            20.0,
        );
        let t1 = a1
            .iter()
            .find_map(|d| match d {
                AutoClipDirective::UpsertClip { trigger, .. } => Some(trigger.clone()),
                _ => None,
            })
            .expect("first DM kill should emit clip");
        assert_eq!(t1.label, "valorant-kill");
        assert_eq!(t1.game_mode.as_deref(), Some("Deathmatch"));
        assert_eq!(t1.map_name.as_deref(), Some("Lotus"));

        // 2. Player turns toward bright Lotus cyan-blue sky + white cloud right behind the SAME row
        //    (scrolling up 1 slot from y=70 to y=30). MUST emit ZERO new triggers (no phantom 10K!).
        paint_rect(&mut kf, kf_w, 0, 0, kf_w, kf_h, [155, 222, 255]);
        paint_rect(&mut kf, kf_w, 185, 34, 226, 58, [224, 236, 246]); // cloud blob left of gold_x0
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 229, 30, 360, 34, true, false, true, false, 60, false, false, None,
        );
        let rows_sky = scan_killfeed_rows(
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            None,
            false,
        );
        assert_eq!(rows_sky.len(), 1);
        assert_eq!(
            rows_sky[0].streak_badge, None,
            "blue sky + white cloud must NEVER decode as a Roman numeral badge"
        );
        let a_sky = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(21 * HNS_PER_SECOND),
            21.0,
        );
        assert!(
            a_sky.is_empty(),
            "turning toward Lotus sky must not emit phantom kills"
        );

        // 3. Another single kill 5 s later (while the first clip is STILL pending its 8 s tail):
        //    MUST reuse the SAME merge_key (zero concurrent duplicate clips 2 s apart!).
        kf.fill(60);
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 229, 108, 360, 34, true, false, true, false, 180, false, false, None,
        );
        let a2 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(25 * HNS_PER_SECOND),
            25.0,
        );
        let t2 = a2
            .iter()
            .find_map(|d| match d {
                AutoClipDirective::UpsertClip { trigger, .. } => Some(trigger.clone()),
                _ => None,
            })
            .expect("second kill should extend active pending clip");
        assert_eq!(
            t2.merge_key, t1.merge_key,
            "must extend existing pending DM clip instead of spawning a second overlapping clip"
        );

        // 4. After the clip flushes at t=33 s, a fresh kill arrives at t=36 s (only 3 s later).
        //    It must start a NEW merge_key AND clamp `pre_sec` so it doesn't duplicate 12 s of clip #1!
        kf.fill(60);
        let _ = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(34 * HNS_PER_SECOND),
            34.0,
        );
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, 229, 146, 360, 34, true, false, true, false, 230, false, false, None,
        );
        let a3 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(36 * HNS_PER_SECOND),
            36.0,
        );
        let t3 = a3
            .iter()
            .find_map(|d| match d {
                AutoClipDirective::UpsertClip { trigger, .. } => Some(trigger.clone()),
                _ => None,
            })
            .expect("kill after flush should open fresh clip");
        assert_ne!(t3.merge_key, t1.merge_key);
        assert!(
            t3.pre_sec <= 6,
            "brand-new clip 3 s after previous flush must clamp pre_sec ({}) to avoid overlapping old footage",
            t3.pre_sec
        );
    }

    fn paint_headshot_reticle(buf: &mut [u8], w: usize, seam_x: usize, y0: usize, bh: usize) {
        let side = ((bh * 76) / 100).max(13);
        let half = side / 2;
        let cy = y0 + bh / 2;
        let cx = seam_x.saturating_sub((bh * 62) / 100);
        for sy in cy.saturating_sub(half)..=(cy + half) {
            for sx in cx.saturating_sub(half)..=(cx + half) {
                let nx = (sx as f32 - cx as f32) / (half.max(1) as f32);
                let ny = (sy as f32 - cy as f32) / (half.max(1) as f32);
                let dist = nx.hypot(ny);
                let cardinal_v = nx.abs() <= 0.14 && (0.30..=1.0).contains(&ny.abs());
                let cardinal_h = ny.abs() <= 0.14 && (0.30..=1.0).contains(&nx.abs());
                let ring = (0.46..=0.70).contains(&dist) && nx.abs() >= 0.18 && ny.abs() >= 0.18;
                if cardinal_v || cardinal_h || ring {
                    let off = (sy * w + sx) * 3;
                    buf[off] = 250;
                    buf[off + 1] = 250;
                    buf[off + 2] = 250;
                }
            }
        }
    }

    #[test]
    fn full_round_single_clip_captures_90s_round_with_distinct_hs_and_body_kill_markers() {
        let kf_w = 600;
        let kf_h = 310;
        let mut kf = vec![24_u8; kf_w * kf_h * 3];

        let cfg = ValorantAutoClipConfig {
            enabled: true,
            pre_sec: 15,
            post_sec: 7,
            merge_window_sec: 12,
            kill: true,
            double_kill: true,
            triple_kill: true,
            quadra_kill: true,
            ace: true,
            death: true,
            assist: false,
            knife_kill: true,
            utility_kill: true,
        };
        let mut log = ValorantReplayLogState {
            in_live_match: true,
            live_match_id: Some("11112222-3333-4444-5555-666677778888".into()),
            live_map_name: Some("Ascent".into()),
            live_game_mode: ValorantGameMode::Standard,
            live_mode_label: Some("Swiftplay".into()),
            live_round_number: 4,
            ..Default::default()
        };
        let mut tracker = ValorantAutoClipTracker::new();
        tracker.set_buffer_lookback_secs(120);
        let mut queue = replay_core::PendingTriggerQueue::default();
        let mut bookmarks: Vec<(i64, String)> = Vec::new();

        let apply_directives = |dirs: Vec<AutoClipDirective>,
                                now_qpc: QpcTimestamp,
                                queue: &mut replay_core::PendingTriggerQueue,
                                bookmarks: &mut Vec<(i64, String)>| {
            for d in dirs {
                match d {
                    AutoClipDirective::AddBookmark { qpc_hns, label } => {
                        bookmarks.push((qpc_hns.as_hns(), label));
                    }
                    AutoClipDirective::UpsertClip {
                        trigger,
                        max_total_secs,
                    } => {
                        queue.upsert_or_extend(trigger, max_total_secs);
                    }
                    AutoClipDirective::ShortenRoundTail {
                        merge_key,
                        tail_secs,
                    } => {
                        queue.shorten_tail_for_merge_key(&merge_key, now_qpc, tail_secs);
                    }
                }
            }
        };

        // Kill #1 (HEADSHOT!) at t=15 s into Round 4
        let x0 = 220;
        let bw = 360;
        let bh = 34;
        let seam = x0 + (bw * 55) / 100;
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, x0, 20, bw, bh, true, false, true, false, 15, false, false, None,
        );
        paint_headshot_reticle(&mut kf, kf_w, seam, 20, bh);
        let q1 = QpcTimestamp::from_hns(15 * HNS_PER_SECOND);
        let d1 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            q1,
            15.0,
        );
        apply_directives(d1, q1, &mut queue, &mut bookmarks);
        assert_eq!(queue.len(), 1);
        assert!(
            queue
                .pop_ready(QpcTimestamp::from_hns(54 * HNS_PER_SECOND))
                .is_empty(),
            "round clip must NOT flush mid-round between kills spaced 40 s apart!"
        );

        // Kill #2 (BODY SHOT, 40 s later at t=55 s!)
        kf.fill(24);
        let _ = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(40 * HNS_PER_SECOND),
            40.0,
        );
        draw_synthetic_killfeed_row(
            &mut kf,
            kf_w,
            x0,
            62,
            bw,
            bh,
            true,
            false,
            true,
            false,
            90,
            false,
            false,
            Some("II"),
        );
        let q2 = QpcTimestamp::from_hns(55 * HNS_PER_SECOND);
        let d2 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            q2,
            55.0,
        );
        apply_directives(d2, q2, &mut queue, &mut bookmarks);
        assert_eq!(
            queue.len(),
            1,
            "40 s later kill in same round MUST stay in ONE single clip"
        );

        // Kill #3 (HEADSHOT + stats graph overlap, 30 s later at t=85 s!)
        kf.fill(24);
        let _ = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(70 * HNS_PER_SECOND),
            70.0,
        );
        draw_synthetic_killfeed_row(
            &mut kf,
            kf_w,
            x0,
            104,
            bw,
            bh,
            true,
            false,
            true,
            false,
            175,
            false,
            true,
            Some("III"),
        );
        paint_headshot_reticle(&mut kf, kf_w, seam, 104, bh);
        let q3 = QpcTimestamp::from_hns(85 * HNS_PER_SECOND);
        let d3 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            q3,
            85.0,
        );
        apply_directives(d3, q3, &mut queue, &mut bookmarks);
        assert_eq!(
            queue.len(),
            1,
            "all 3 kills across 70 s span must merge into ONE round clip"
        );

        // Round 4 ends at t=90 s -> flushes 2 s later (at t=92 s) as ONE complete round clip!
        log.round_ended_seq += 1;
        log.live_round_number = 5;
        let q_end = QpcTimestamp::from_hns(90 * HNS_PER_SECOND);
        let d_end = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            q_end,
            90.0,
        );
        apply_directives(d_end, q_end, &mut queue, &mut bookmarks);
        let flushed = queue.pop_ready(QpcTimestamp::from_hns(92 * HNS_PER_SECOND));
        assert_eq!(
            flushed.len(),
            1,
            "entire round must save as ONE single clip"
        );
        assert_eq!(flushed[0].label, "valorant-3k");
        assert_eq!(
            flushed[0].total_clip_secs(),
            92,
            "clip covers full round 0..92 s"
        );
        assert_eq!(
            bookmarks
                .iter()
                .map(|(_, l)| l.as_str())
                .collect::<Vec<_>>(),
            vec!["R4 KILL [HS]", "R4 2K", "R4 3K [HS]"],
            "must preserve all 3 exact kill-by-kill markers with [HS] tags for headshots only"
        );

        // Next round (Round 5): Clove Ult / Sage Resurrect scenario — Kill #1 at t=110 s,
        // LocalDeath at t=122 s, revived Kill #2 (HORIZONTAL KNIFE!) at t=132 s, Kill #3 at
        // t=148 s, OnRoundEnded at t=155 s -> MUST produce ONE SINGLE `valorant-3k` clip with
        // `KNIFE` + `DEATH` tags (ZERO duplicate `-2k` clip!).
        kf.fill(24);
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, x0, 20, bw, bh, true, false, true, false, 45, false, false, None,
        );
        let q5k1 = QpcTimestamp::from_hns(110 * HNS_PER_SECOND);
        let d5k1 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            q5k1,
            110.0,
        );
        apply_directives(d5k1, q5k1, &mut queue, &mut bookmarks);
        assert_eq!(queue.len(), 1);

        // LocalDeath at t=122 s (e.g. Clove dies before popping Not Dead Yet)
        kf.fill(24);
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, x0, 62, bw, bh, false, true, false, true, 120, false, false, None,
        );
        let q5d = QpcTimestamp::from_hns(122 * HNS_PER_SECOND);
        let d5d = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            q5d,
            122.0,
        );
        apply_directives(d5d, q5d, &mut queue, &mut bookmarks);
        assert_eq!(
            queue.len(),
            1,
            "death mid-round must merge into same single round clip"
        );
        assert!(
            queue
                .pop_ready(QpcTimestamp::from_hns(130 * HNS_PER_SECOND))
                .is_empty(),
            "mid-round death must NOT prematurely flush the round clip before OnRoundEnded"
        );

        // Revived Kill #2 with Valorant's real horizontal tactical knife silhouette (`57x9`!) at t=132 s
        kf.fill(24);
        let kx0 = x0 + (bw * 38) / 100;
        let ky0 = 104 + (bh * 34) / 100;
        // Draw bar + horizontal knife blade (no hanging rifle grip/magazine)
        draw_killfeed_bar_skeleton(
            &mut kf,
            kf_w,
            x0,
            104,
            bw,
            bh,
            true,
            false,
            true,
            false,
            Some([210, 80, 120]),
            Some("II"),
        );
        paint_rect(&mut kf, kf_w, kx0, ky0, kx0 + 56, ky0 + 7, [250, 250, 250]);
        paint_rect(
            &mut kf,
            kf_w,
            kx0 + 2,
            ky0 + 7,
            kx0 + 18,
            ky0 + 9,
            [250, 250, 250],
        );
        let q5k2 = QpcTimestamp::from_hns(132 * HNS_PER_SECOND);
        let d5k2 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            q5k2,
            132.0,
        );
        apply_directives(d5k2, q5k2, &mut queue, &mut bookmarks);
        assert_eq!(queue.len(), 1);
        assert!(
            bookmarks.iter().any(|(_, l)| l == "R5 2K (KNIFE)"),
            "real horizontal Valorant melee icon must be detected as (KNIFE), got {:?}",
            bookmarks
        );
        assert!(
            queue
                .pop_ready(QpcTimestamp::from_hns(145 * HNS_PER_SECOND))
                .is_empty(),
            "post-revive 2K must STILL wait for OnRoundEnded instead of flushing a duplicate 2K clip!"
        );

        // Kill #3 at t=148 s then OnRoundEnded at t=155 s -> ONE single `valorant-3k` clip!
        kf.fill(24);
        draw_synthetic_killfeed_row(
            &mut kf,
            kf_w,
            x0,
            146,
            bw,
            bh,
            true,
            false,
            true,
            false,
            205,
            false,
            false,
            Some("III"),
        );
        let q5k3 = QpcTimestamp::from_hns(148 * HNS_PER_SECOND);
        let d5k3 = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            q5k3,
            148.0,
        );
        apply_directives(d5k3, q5k3, &mut queue, &mut bookmarks);
        assert_eq!(queue.len(), 1);

        log.round_ended_seq += 1;
        log.live_round_number = 6;
        let q5_end = QpcTimestamp::from_hns(155 * HNS_PER_SECOND);
        let d5_end = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            q5_end,
            155.0,
        );
        apply_directives(d5_end, q5_end, &mut queue, &mut bookmarks);
        let flushed_r5 = queue.pop_ready(QpcTimestamp::from_hns(157 * HNS_PER_SECOND));
        assert_eq!(
            flushed_r5.len(),
            1,
            "entire Clove-revive round must save as ONE single clip with ZERO duplicate 2K"
        );
        assert_eq!(flushed_r5[0].label, "valorant-3k");
        assert!(flushed_r5[0].event_tags.contains(&"KNIFE".to_string()));
        assert!(flushed_r5[0].event_tags.contains(&"DEATH".to_string()));
    }

    #[test]
    fn buy_phase_and_tab_scoreboard_never_trigger_false_kills() {
        let kf_w = 758_usize;
        let kf_h = 313_usize;
        let bh = 34_usize;
        let cfg = ValorantAutoClipConfig {
            kill: true,
            ..ValorantAutoClipConfig::default()
        };

        let mut tracker = ValorantAutoClipTracker::new();
        let mut log = ValorantReplayLogState {
            in_live_match: true,
            live_match_id: Some("64da5b51-77ec-499f-9726-ce3b0158d20e".into()),
            live_map_name: Some("Breeze".into()),
            live_game_mode: ValorantGameMode::Standard,
            live_mode_label: Some("Swiftplay".into()),
            live_local_agent: Some("Hush".into()),
            live_round_number: 2,
            live_in_buy_phase: true,
            ..ValorantReplayLogState::default()
        };

        // 1. During Pre-Round / Buy Phase, even a full valid killfeed bar MUST be suppressed!
        let mut kf = vec![24_u8; kf_w * kf_h * 3];
        let bw = 360_usize;
        let x0 = kf_w - bw - 12;
        draw_synthetic_killfeed_row(
            &mut kf, kf_w, x0, 12, bw, bh, true, false, true, false, 77, false, false, None,
        );
        let d_buy = tracker.observe_frame(
            &cfg,
            &log,
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &kf,
            },
            QpcTimestamp::from_hns(15 * HNS_PER_SECOND),
            15.0,
        );
        assert!(
            d_buy.is_empty(),
            "Pre-Round / Buy Phase must suppress ALL phantom kills: {d_buy:?}"
        );

        // 2. Barriers drop (combat active): Tab Scoreboard local gold+teal row on left (`x=0..196`)
        //    plus Combat Report coral damage strip on right (`x=360..750`) must STILL produce 0 kills!
        log.live_in_buy_phase = false;
        let mut tab_kf = vec![42_u8; kf_w * kf_h * 3];
        // Left: Tab Scoreboard local-player gold-bordered teal row
        paint_rect(&mut tab_kf, kf_w, 0, 265, 196, 299, [72, 165, 148]);
        paint_rect(&mut tab_kf, kf_w, 0, 265, 196, 267, [242, 224, 112]);
        paint_rect(&mut tab_kf, kf_w, 0, 297, 196, 299, [242, 224, 112]);
        paint_rect(&mut tab_kf, kf_w, 2, 265, 6, 299, [242, 224, 112]);
        paint_rect(&mut tab_kf, kf_w, 192, 265, 196, 299, [242, 224, 112]);
        // Right: Combat Report red numbers across x=390..750
        paint_rect(&mut tab_kf, kf_w, 390, 270, 445, 295, [215, 86, 86]);
        paint_rect(&mut tab_kf, kf_w, 720, 270, 750, 295, [215, 86, 86]);

        let rows = scan_killfeed_rows(
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &tab_kf,
            },
            Some("Hush"),
            false,
        );
        assert!(
            rows.is_empty(),
            "Tab Scoreboard + Combat Report bridge must NEVER trigger a killfeed row: {rows:?}"
        );

        // 3. Death-cam "KILLED BY KILLJOY" player card in lower-right (`y=195..313`) with yellow
        //    portrait + sunflower gold + sky teal + pink-red footer bar (`y=288..313`), PLUS a real
        //    `LocalDeath` killfeed row in upper half (`y=40..74`): MUST emit 0 LocalKills & 1 LocalDeath!
        let mut death_kf = vec![48_u8; kf_w * kf_h * 3];
        // Upper half: real LocalDeath killfeed bar (enemy red left -> ally teal right + gold right border)
        draw_synthetic_killfeed_row(
            &mut death_kf,
            kf_w,
            kf_w - 340 - 12,
            40,
            340,
            bh,
            false,
            true,
            false,
            true,
            120,
            false,
            false,
            None,
        );
        // Lower-right: "KILLED BY KILLJOY" death-cam card (yellow jacket + blue sky + red footer)
        paint_rect(&mut death_kf, kf_w, 358, 195, 445, 287, [242, 224, 112]); // yellow Killjoy portrait
        paint_rect(&mut death_kf, kf_w, 445, 195, 620, 287, [72, 182, 168]); // sky/foliage teal
        paint_rect(&mut death_kf, kf_w, 620, 195, 748, 287, [215, 78, 86]); // red dog bandana/flowers
        paint_rect(&mut death_kf, kf_w, 358, 288, 750, 313, [235, 58, 92]); // pink-red footer strip

        let death_rows = scan_killfeed_rows(
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &death_kf,
            },
            Some("Skye"),
            false,
        );
        assert_eq!(
            death_rows.len(),
            1,
            "death-cam card must produce ONLY the upper LocalDeath and 0 false LocalKills: {death_rows:?}"
        );
        assert_eq!(death_rows[0].kind, KillfeedRowEventKind::LocalDeath);

        // 4a. Backstab Knife Kill (`150 dmg` right-click backstab — Valorant draws BOTH the sleek
        //     horizontal melee knife icon `~62x11` AND the white crit/headshot reticle `⊕`!):
        //     MUST classify as `KillMethod::Knife` with `headshot: false` (tagged KNIFE, never HS!).
        let short_bw = 314_usize;
        let short_bh = 34_usize;
        let short_x0 = kf_w - short_bw - 12;
        let short_seam = short_x0 + 198;
        let draw_short_kf_base = |buf: &mut [u8]| {
            paint_rect(
                buf,
                kf_w,
                short_x0,
                40,
                short_seam,
                40 + short_bh,
                [68, 178, 162],
            );
            paint_rect(
                buf,
                kf_w,
                short_seam,
                40,
                short_x0 + short_bw,
                40 + short_bh,
                [215, 86, 86],
            );
            paint_rect(
                buf,
                kf_w,
                short_x0,
                40,
                short_x0 + 5,
                40 + short_bh,
                [231, 236, 119],
            );
            paint_rect(
                buf,
                kf_w,
                short_x0,
                40,
                short_x0 + short_bh * 2,
                42,
                [231, 236, 119],
            );
            paint_rect(
                buf,
                kf_w,
                short_x0,
                40 + short_bh - 2,
                short_x0 + short_bh * 2,
                40 + short_bh,
                [231, 236, 119],
            );
            // 1-char Korean killer name `"나"` to the left of the weapon (`~16 px` gap before weapon)
            paint_rect(
                buf,
                kf_w,
                short_x0 + 62,
                50,
                short_x0 + 74,
                64,
                [245, 245, 245],
            );
        };
        let mut knife_bs_kf = vec![24_u8; kf_w * kf_h * 3];
        draw_short_kf_base(&mut knife_bs_kf);
        // Sleek horizontal melee knife (`62x11`, fill ~0.65) ending `45 px` before `short_seam`
        paint_rect(
            &mut knife_bs_kf,
            kf_w,
            short_seam - 107,
            51,
            short_seam - 55,
            59,
            [252, 252, 252],
        );
        paint_rect(
            &mut knife_bs_kf,
            kf_w,
            short_seam - 55,
            52,
            short_seam - 45,
            58,
            [252, 252, 252],
        );
        paint_headshot_reticle(&mut knife_bs_kf, kf_w, short_seam, 40, short_bh);

        let knife_bs_rows = scan_killfeed_rows(
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &knife_bs_kf,
            },
            Some("Yoru"),
            false,
        );
        assert_eq!(knife_bs_rows.len(), 1);
        assert_eq!(
            knife_bs_rows[0].kind,
            KillfeedRowEventKind::LocalKill {
                method: KillMethod::Knife,
                headshot: false,
            },
            "backstab knife kill with Valorant crit reticle must classify as KNIFE (not HS)"
        );

        // 4b. Short-name (`"나"`) Ghost Pistol Headshot Kill (`63x18` with left-side hanging grip
        //     starting at `bar_x0 + 29% * bw` + headshot reticle): seam-anchored weapon isolation
        //     must NEVER chop off the left pistol grip, classifying as `Gun` + `headshot: true`!
        let mut ghost_kf = vec![24_u8; kf_w * kf_h * 3];
        draw_short_kf_base(&mut ghost_kf);
        // Ghost slide+silencer (`63x6`) + left-side angled grip (`12x12` descending below slide)
        let gx0 = short_seam - 108;
        paint_rect(&mut ghost_kf, kf_w, gx0, 47, gx0 + 63, 53, [252, 252, 252]);
        paint_rect(
            &mut ghost_kf,
            kf_w,
            gx0 + 2,
            53,
            gx0 + 14,
            65,
            [252, 252, 252],
        );
        paint_headshot_reticle(&mut ghost_kf, kf_w, short_seam, 40, short_bh);

        let ghost_rows = scan_killfeed_rows(
            RgbView {
                width: kf_w,
                height: kf_h,
                data: &ghost_kf,
            },
            Some("Skye"),
            false,
        );
        assert_eq!(ghost_rows.len(), 1);
        assert_eq!(
            ghost_rows[0].kind,
            KillfeedRowEventKind::LocalKill {
                method: KillMethod::Gun,
                headshot: true,
            },
            "short-name Ghost pistol headshot must keep its left grip and classify as Gun + HS"
        );
    }

    fn build_gold_killfeed_frame(
        w: usize,
        h: usize,
        bh: usize,
        rows: &[(usize, usize, Option<&str>, [u8; 3])],
    ) -> Vec<u8> {
        let mut buf = vec![42_u8; w * h * 3];
        for &(gx0, y0, badge, portrait_rgb) in rows {
            paint_rect(
                &mut buf,
                w,
                gx0 + 5,
                y0 + 2,
                gx0 + 185,
                y0 + bh - 2,
                [45, 168, 152],
            );
            paint_rect(
                &mut buf,
                w,
                gx0 + 186,
                y0 + 2,
                w - 12,
                y0 + bh - 2,
                [210, 74, 82],
            );
            paint_rect(&mut buf, w, gx0, y0, gx0 + 5, y0 + bh, [235, 212, 92]);
            paint_rect(&mut buf, w, gx0, y0, gx0 + bh * 2, y0 + 2, [235, 212, 92]);
            paint_rect(
                &mut buf,
                w,
                gx0,
                y0 + bh - 2,
                gx0 + bh * 2,
                y0 + bh,
                [235, 212, 92],
            );
            paint_rect(
                &mut buf,
                w,
                w - 12 - bh,
                y0 + 2,
                w - 14,
                y0 + bh - 2,
                portrait_rgb,
            );
            if let Some(num) = badge {
                paint_roman_badge(&mut buf, w, gx0, y0, bh, num);
            }
        }
        buf
    }

    fn collect_frame_bookmarks(
        tracker: &mut ValorantAutoClipTracker,
        cfg: &ValorantAutoClipConfig,
        log_state: &ValorantReplayLogState,
        w: usize,
        h: usize,
        t: f64,
        frame: &[u8],
    ) -> Vec<String> {
        let qpc = QpcTimestamp::from_hns((t * HNS_PER_SECOND as f64) as i64);
        tracker
            .observe_frame(
                cfg,
                log_state,
                RgbView {
                    width: w,
                    height: h,
                    data: frame,
                },
                qpc,
                t,
            )
            .into_iter()
            .filter_map(|d| match d {
                AutoClipDirective::AddBookmark { label, .. } => Some(label),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn occluded_4k_row_resurfacing_after_scroll_never_fabricates_fake_ace() {
        // Reproduces real Lotus Round 4 bug (`wisp_20261211_145406_valorant-ace.mp4`):
        // Player gets a 4K (`KILL` -> `2K` -> `4K [IV]`), then the `IV` killfeed row sits occluded
        // behind FPS/Network RTT graphs for 3 seconds and pops back into clean view at t=+3.0 s
        // when the oldest row expires. It MUST NOT increment 4K -> fake 5K `ACE`!
        let mut tracker = ValorantAutoClipTracker::new();
        let cfg = ValorantAutoClipConfig {
            enabled: true,
            kill: true,
            double_kill: true,
            triple_kill: true,
            quadra_kill: true,
            ace: true,
            ..Default::default()
        };
        let log_state = ValorantReplayLogState {
            in_live_match: true,
            live_match_id: Some("713e4959-4268-4482-bf6d-4e10a12b61f6".into()),
            live_map_name: Some("Lotus".into()),
            live_game_mode: ValorantGameMode::Standard,
            live_round_number: 4,
            live_local_agent: Some("Yoru".into()),
            ..Default::default()
        };

        let (w, h) = (614_usize, 317_usize);
        let bh = 34_usize;
        let gx0 = 255_usize;
        let make_frame = |rows: &[(usize, Option<&str>, [u8; 3])]| -> Vec<u8> {
            let expanded: Vec<_> = rows
                .iter()
                .map(|&(y0, badge, rgb)| (gx0, y0, badge, rgb))
                .collect();
            build_gold_killfeed_frame(w, h, bh, &expanded)
        };

        let mut all_bookmarks: Vec<String> = Vec::new();
        let mut step = |t: f64, frame: &[u8]| {
            all_bookmarks.extend(collect_frame_bookmarks(
                &mut tracker,
                &cfg,
                &log_state,
                w,
                h,
                t,
                frame,
            ));
        };

        // 19.2 s: Kill #1 (Fade)
        step(19.2, &make_frame(&[(70, None, [90, 90, 160])]));
        // 20.2 s: Kill #2 (Clove)
        step(
            20.2,
            &make_frame(&[
                (70, None, [90, 90, 160]),
                (108, Some("II"), [200, 110, 180]),
            ]),
        );
        // 21.4 s: Kill #4 (Raze IV) appears below stats graph while Kill #3 (Chamber III) is occluded
        step(
            21.4,
            &make_frame(&[
                (70, None, [90, 90, 160]),
                (108, Some("II"), [200, 110, 180]),
                (188, Some("IV"), [220, 150, 70]),
            ]),
        );
        // 21.8 s..24.2 s: Raze IV is occluded behind stats graph while Chamber III is visible in Row 3
        for k in 0..12 {
            let t = 21.8 + f64::from(k) * 0.2;
            step(
                t,
                &make_frame(&[
                    (30, None, [90, 90, 160]),
                    (70, Some("II"), [200, 110, 180]),
                    (108, Some("III"), [180, 180, 190]),
                ]),
            );
        }
        // 24.6 s: Fade expires; Clove (II), Chamber (III), AND Raze (IV) all scroll UP into clean view!
        step(
            24.6,
            &make_frame(&[
                (30, Some("II"), [200, 110, 180]),
                (70, Some("III"), [180, 180, 190]),
                (110, Some("IV"), [220, 150, 70]),
            ]),
        );

        assert!(
            !all_bookmarks.iter().any(|b| b.contains("ACE")),
            "Re-emerging IV killfeed row must NEVER fabricate a fake ACE! bookmarks={all_bookmarks:?}"
        );
        assert_eq!(tracker.streak_kills, 4);
    }

    #[test]
    fn breeze_sunlit_palm_blue_sky_and_rainbow_ability_never_trigger_false_kills() {
        // Reproduces real Breeze Round 8 false-clip (`wisp_20261214_001206_valorant-3k.mp4`):
        // 1) Sunlit yellow palm fronds (`bh=48`, solid yellow fill) + bright blue Breeze sky
        //    (`[178, 224, 250]`, `B > G`) + teammate's red victim bar on the right.
        // 2) Rainbow ability wave (yellow stripe + blue sky + red stripe) sweeping across the ROI.
        let (w, h) = (614_usize, 317_usize);

        // Case 1: Breeze sunlit yellow palm leaf + blue sky + enemy red right side
        let mut palm_frame = vec![0_u8; w * h * 3];
        paint_rect(&mut palm_frame, w, 0, 0, w, h, [178, 224, 250]); // bright blue Breeze sky
        paint_rect(&mut palm_frame, w, 80, 58, 128, 106, [226, 206, 86]); // sunlit yellow palm blob
        paint_rect(&mut palm_frame, w, 128, 58, 260, 106, [110, 178, 118]); // green palm leaves (G-B=60)
        paint_rect(&mut palm_frame, w, 420, 58, w - 12, 106, [215, 76, 84]); // red killfeed right side

        let rows_palm = scan_killfeed_rows(
            RgbView {
                width: w,
                height: h,
                data: &palm_frame,
            },
            Some("Yoru"),
            false,
        );
        assert!(
            rows_palm.is_empty(),
            "Breeze yellow palm + blue sky must NEVER trigger LocalKill! rows={rows_palm:?}"
        );

        // Case 2: Rainbow ability wave (wide yellow stripe + blue sky + red stripe)
        let mut rainbow_frame = vec![0_u8; w * h * 3];
        paint_rect(&mut rainbow_frame, w, 0, 0, w, h, [182, 222, 252]); // bright blue sky
        paint_rect(&mut rainbow_frame, w, 190, 10, 260, 44, [242, 212, 68]); // wide yellow ribbon
        paint_rect(&mut rainbow_frame, w, 410, 10, w - 10, 44, [238, 48, 62]); // bright red ribbon

        let rows_rainbow = scan_killfeed_rows(
            RgbView {
                width: w,
                height: h,
                data: &rainbow_frame,
            },
            Some("Yoru"),
            false,
        );
        assert!(
            rows_rainbow.is_empty(),
            "Rainbow ability wave over blue sky must NEVER trigger LocalKill! rows={rows_rainbow:?}"
        );
    }

    #[test]
    fn sequential_row0_kills_after_natural_expiry_mark_full_4k_without_tp_flash_duplicates() {
        // Reproduces real Lotus Round 5 4K (`wisp_20261214_230237_valorant-2k.mp4`):
        // - Kill #1 (15.4s..19.4s) at Row 0 (`y=47, ax=269`)
        // - Kill #2 (59.2s) at Row 0 (`y=47, ax=255`), briefly occluded by Chamber TP flash
        //   (`59.4..59.8s`), returns `60.0..64.0s`, then expires off screen (`64.2..65.2s`).
        // - Kill #3 (65.4s..70.2s) spawns into Row 0 (`y=47, ax=255`, badge `III`, different victim).
        // - Kill #4 (72.0s..76.8s) spawns into Row 0 (`y=47, ax=289`, badge `IV`, different victim).
        // Must emit ALL 4 kills (`KILL`, `2K`, `3K`, `4K`) and zero duplicates during the TP flash!
        let (w, h) = (614_usize, 316_usize);
        let bh = 34_usize;
        let y0 = 30_usize;
        let cfg = ValorantAutoClipConfig {
            enabled: true,
            kill: true,
            ..ValorantAutoClipConfig::default()
        };
        let log_state = ValorantReplayLogState {
            in_live_match: true,
            live_match_id: Some("cca3acda-8d0d-4c7f-9f3e-e7fcf770c357".into()),
            live_map_name: Some("Lotus".into()),
            live_game_mode: ValorantGameMode::Standard,
            live_round_number: 5,
            live_local_agent: Some("Chamber".into()),
            ..ValorantReplayLogState::default()
        };
        let mut tracker = ValorantAutoClipTracker::new();
        let make_row0 = |gx0: usize, badge: Option<&str>, portrait_rgb: [u8; 3]| -> Vec<u8> {
            build_gold_killfeed_frame(w, h, bh, &[(gx0, y0, badge, portrait_rgb)])
        };
        let empty = vec![42_u8; w * h * 3];
        let mut bookmarks = Vec::new();
        let mut step = |t: f64, frame: &[u8]| {
            for label in collect_frame_bookmarks(&mut tracker, &cfg, &log_state, w, h, t, frame) {
                bookmarks.push((t, label));
            }
        };

        // Kill #1 (Jett) 15.4..19.4s
        let k1 = make_row0(269, None, [215, 222, 229]);
        for i in 0..=20 {
            step(15.4 + f64::from(i) * 0.2, &k1);
        }
        // Kill #2 (Chamber) 59.2s -> TP flash occluded 59.4..59.8s -> back 60.0..64.0s
        let k2 = make_row0(255, None, [123, 95, 86]);
        step(59.2, &k2);
        for t in [59.4, 59.6, 59.8] {
            step(t, &empty);
        }
        for i in 0..=20 {
            step(60.0 + f64::from(i) * 0.2, &k2);
        }
        // Kill #2 expires (64.2..65.2s)
        for i in 1..=6 {
            step(64.0 + f64::from(i) * 0.2, &empty);
        }
        // Kill #3 (Fade, III) spawns at SAME Row 0 + SAME anchor_x=255 (65.4..70.2s)
        let k3 = make_row0(255, Some("III"), [165, 134, 128]);
        for i in 0..=24 {
            step(65.4 + f64::from(i) * 0.2, &k3);
        }
        // Kill #3 expires (70.4..71.8s)
        for i in 1..=8 {
            step(70.2 + f64::from(i) * 0.2, &empty);
        }
        // Kill #4 (Clove, IV) spawns at SAME Row 0 + shifted anchor_x=289 + moderately close RGB (72.0..76.8s)
        let k4 = make_row0(289, Some("IV"), [140, 100, 114]);
        for i in 0..=24 {
            step(72.0 + f64::from(i) * 0.2, &k4);
        }

        assert_eq!(
            bookmarks.len(),
            4,
            "All 4 sequential Row-0 kills must be marked (zero swallowed kills, zero TP-flash dupes): {bookmarks:?}"
        );
        assert_eq!(tracker.streak_kills, 4);
        assert!(bookmarks[0].1.contains("R5 KILL"));
        assert!(bookmarks[1].1.contains("R5 2K"));
        assert!(bookmarks[2].1.contains("R5 3K"));
        assert!(bookmarks[3].1.contains("R5 4K"));
    }

    #[test]
    fn killfeed_fast_paths_match_reference_seam_headshot_and_assist() {
        // 1. Verify SWAR row counters & sliding-window vertical gold strip match scalar predicates
        //    bit-for-bit across mixed gold, red, teal, and dark pixels (non-multiple-of-8 width).
        let w = 613_usize;
        let h = 44_usize;
        let mut row_buf = vec![18_u8; w * h * 3];
        for y in 4..38 {
            for x in 120..124 {
                let off = (y * w + x) * 3;
                row_buf[off..off + 3].copy_from_slice(&[235, 232, 118]); // gold
            }
            for x in 320..410 {
                let off = (y * w + x) * 3;
                row_buf[off..off + 3].copy_from_slice(&[218, 86, 94]); // enemy red
            }
            for x in 140..319 {
                let off = (y * w + x) * 3;
                row_buf[off..off + 3].copy_from_slice(&[88, 178, 166]); // ally teal
            }
        }
        // Sprinkle edge-case high-red non-gold / near-threshold pixels across 24-byte chunk seams.
        for x in [23, 24, 25, 47, 48, 610, 611, 612] {
            let off = (10 * w + x) * 3;
            row_buf[off..off + 3].copy_from_slice(&[196, 170, 140]);
        }
        let view = RgbView::new(&row_buf, w, h);
        for y in 0..h {
            let row = view.row_bytes(y).unwrap();
            let scalar_gold = (0..w)
                .filter(|&x| is_local_gold_pixel(view.pixel(x, y)))
                .count();
            let scalar_red = (0..w)
                .filter(|&x| is_enemy_red_pixel(view.pixel(x, y)))
                .count();
            assert_eq!(count_gold_pixels_in_row(row), scalar_gold, "row {y} gold");
            assert_eq!(
                count_enemy_red_pixels_in_row(row),
                scalar_red,
                "row {y} red"
            );
        }
        assert_eq!(
            find_vertical_gold_strip(view, 0, 250, 4, 38, 60, false),
            Some(117)
        );
        assert_eq!(
            find_vertical_gold_strip(view, 0, 250, 4, 38, 60, true),
            Some(123)
        );

        // 2. Verify prefix-sum `find_killfeed_team_seam` matches nested `step_by(2)` reference
        //    for BOTH even and odd starting offsets (`gold_x0`).
        let ref_seam = |img: RgbView<'_>, gold_x0: usize, bar_x1: usize, y0: usize, y1: usize| {
            let bh = y1.saturating_sub(y0);
            let bw = bar_x1.saturating_sub(gold_x0);
            if bh < 16 || bw < bh * 4 {
                return None;
            }
            let seam_lo = (gold_x0 + bh).min(bar_x1);
            let seam_hi = bar_x1.saturating_sub(bh).max(seam_lo);
            if seam_hi <= seam_lo + 4 {
                return None;
            }
            let y_in0 = (y0 + 3).min(y1);
            let y_in1 = y1.saturating_sub(3).max(y_in0);
            let probe_w = ((bh * 7) / 10).max(12);
            let mut best = None;
            let mut best_score = 0_usize;
            for x in seam_lo..seam_hi {
                let lx0 = x.saturating_sub(probe_w).max(gold_x0);
                let rx1 = (x + probe_w).min(bar_x1);
                let mut tl = 0_usize;
                let mut rr = 0_usize;
                for y in (y_in0..y_in1).step_by(2) {
                    for lx in (lx0..x).step_by(2) {
                        if is_ally_teal_pixel(img.pixel(lx, y)) {
                            tl += 1;
                        }
                    }
                    for rx in (x..rx1).step_by(2) {
                        if is_enemy_red_pixel(img.pixel(rx, y)) {
                            rr += 1;
                        }
                    }
                }
                if tl >= 10 && rr >= 10 && tl + rr > best_score {
                    best_score = tl + rr;
                    best = Some(x);
                }
            }
            best
        };
        for gold_x0 in [118_usize, 119_usize] {
            assert_eq!(
                find_killfeed_team_seam(view, gold_x0, 460, 4, 38),
                ref_seam(view, gold_x0, 460, 4, 38),
                "seam parity mismatch for gold_x0={gold_x0}"
            );
        }

        // 3. Verify compile-time HS reticle template matches `f32::hypot` pixel-for-pixel and
        //    preserves hit, miss, and horizontal stats-graph strip rejection.
        let mut expected_total = 0_u32;
        for (ry, &row_bits) in HS_TMPL_ROWS.iter().enumerate() {
            let dy = (ry as f32 - 10.0) / 10.0;
            for rx in 0..HS_TMPL_SIZE {
                let dx = (rx as f32 - 10.0) / 10.0;
                let dist = dx.hypot(dy);
                let cardinal_v = (rx as isize - 10).abs() <= 1 && (ry as isize - 10).abs() >= 3;
                let cardinal_h = (ry as isize - 10).abs() <= 1 && (rx as isize - 10).abs() >= 3;
                let ring = (0.45..=0.72).contains(&dist)
                    && (rx as isize - 10).abs() >= 2
                    && (ry as isize - 10).abs() >= 2;
                let expected = cardinal_v || cardinal_h || ring;
                let actual = (row_bits & (1_u32 << rx)) != 0;
                assert_eq!(actual, expected, "HS template mismatch at ({rx},{ry})");
                if expected {
                    expected_total += 1;
                }
            }
        }
        assert_eq!(expected_total as f32, HS_TMPL_SB);

        let mut hs_buf = vec![24_u8; 614 * 316 * 3];
        draw_synthetic_killfeed_row(
            &mut hs_buf,
            614,
            234,
            10,
            360,
            34,
            true,
            false,
            true,
            false,
            40,
            false,
            false,
            None,
        );
        let seam = 234 + (360 * 55) / 100;
        assert!(!detect_headshot_reticle_at_seam(
            RgbView::new(&hs_buf, 614, 316),
            10,
            44,
            seam
        ));
        paint_headshot_reticle(&mut hs_buf, 614, seam, 10, 34);
        assert!(detect_headshot_reticle_at_seam(
            RgbView::new(&hs_buf, 614, 316),
            10,
            44,
            seam
        ));

        // 4. Verify `PreparedAgentPortrait` ZNCC matches naive RGBA correlation within `< 1e-4`
        //    and `detect_local_assist_in_row` matches exact agent / rejects wrong agent.
        let mut ast_buf = vec![32_u8; 614 * 316 * 3];
        let ps = (34 * 72) / 100;
        let px0 = 234 - ps - 6;
        let py0 = 10 + (34 - ps) / 2;
        let jett = lookup_agent_portrait("Jett").expect("Jett portrait");
        for ty in 0..ps {
            let sy = (((ty * 2 + 1) * jett.size) / (2 * ps)).min(jett.size - 1);
            for tx in 0..ps {
                let sx = (((tx * 2 + 1) * jett.size) / (2 * ps)).min(jett.size - 1);
                let po = (sy * jett.size + sx) * 4;
                if jett.rgba[po + 3] >= 128 {
                    let off = ((py0 + ty) * 614 + (px0 + tx)) * 3;
                    ast_buf[off] = jett.rgba[po];
                    ast_buf[off + 1] = jett.rgba[po + 1];
                    ast_buf[off + 2] = jett.rgba[po + 2];
                }
            }
        }
        let ast_view = RgbView::new(&ast_buf, 614, 316);
        let prep_jett = lookup_prepared_agent_portrait("Jett").expect("prepared Jett");
        let fast_ncc = correlate_rgb_patch_with_prepared(ast_view, px0, py0, ps, ps, prep_jett);

        // Reference naive RGBA ZNCC
        let (mut sa, mut sb, mut saa, mut sbb, mut sab, mut n) =
            (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
        for ty in 0..jett.size {
            let sy = py0 + (((ty * 2 + 1) * ps) / (2 * jett.size)).min(ps - 1);
            for tx in 0..jett.size {
                let off = (ty * jett.size + tx) * 4;
                if jett.rgba[off + 3] < 128 {
                    continue;
                }
                let sx = px0 + (((tx * 2 + 1) * ps) / (2 * jett.size)).min(ps - 1);
                let px = ast_view.pixel(sx, sy);
                for c in 0..3 {
                    let a = f64::from(px[c]);
                    let b = f64::from(jett.rgba[off + c]);
                    sa += a;
                    sb += b;
                    saa += a * a;
                    sbb += b * b;
                    sab += a * b;
                    n += 1.0;
                }
            }
        }
        let ref_ncc = ((sab - sa * sb / n)
            / (((saa - sa * sa / n).max(0.0) * (sbb - sb * sb / n).max(0.0)).sqrt()))
            as f32;
        assert!(
            (fast_ncc - ref_ncc).abs() < 1e-4,
            "PreparedAgentPortrait ZNCC drift: fast={fast_ncc} ref={ref_ncc}"
        );
        assert!(detect_local_assist_in_row(
            ast_view, 234, 594, 10, 44, "Jett"
        ));
        assert!(!detect_local_assist_in_row(
            ast_view, 234, 594, 10, 44, "Sova"
        ));
    }
}
