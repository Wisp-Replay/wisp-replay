//! Pure-Rust deterministic bitrate, VBV, audio-budget, pixel-count BPPF downscale ladder,
//! FPS decimation, and overshoot-retry math for Discord-ready clip shrinking.

use replay_core::{HNS_PER_SECOND, discord_hard_cap_bytes, discord_target_encode_bytes};
use replay_mux::Mp4ProbeInfo;

/// Hard minimum video bitrate (150 kbps). Below this, we reject with an actionable trim prompt
/// instead of clamping up and blowing the Discord upload cap.
pub const MIN_VIDEO_BITRATE_BPS: u32 = 150_000;
/// Audio bitrate threshold (1.5 Mbps total) below which we squeeze audio to 96–128 kbps AAC.
const AUDIO_SQUEEZE_TOTAL_BPS_THRESHOLD: f64 = 1_500_000.0;
/// Maximum share of total target bitrate that lossless-copied audio may occupy (12%).
const AUDIO_MAX_SHARE_RATIO: f64 = 0.12;
/// Audio bitrate (kbps) used when squeezing tight clips (`total_bps < 1.6 Mbps`).
pub const SQUEEZED_AUDIO_KBPS_LOW: u32 = 96;
/// Audio bitrate (kbps) used when mixing multi-track audio or moderately squeezing clips.
pub const SQUEEZED_AUDIO_KBPS_STD: u32 = 128;

/// Planned audio strategy chosen for a clip before encoding video.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlannedAudioAction {
    /// Clip has no audio tracks.
    None,
    /// Losslessly copy the single original AAC track with zero re-encoding.
    LosslessCopy,
    /// Decode all audio tracks, mix to stereo 48 kHz with soft limiter, and encode AAC-LC.
    DownmixOrReencode { bitrate_kbps: u32 },
}

/// Complete planned hardware video encode configuration for a single attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TranscodePlan {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub avg_bitrate_bps: u32,
    pub max_bitrate_bps: u32,
    pub vbv_buffer_bps: u32,
    pub gop_frames: u32,
    pub strict_cbr: bool,
    pub hard_cap_bytes: u64,
    pub target_bytes: u64,
    pub estimated_overhead_bytes: u64,
    pub rung_label: &'static str,
}

/// Error returned when a clip cannot physically fit inside the requested size cap cleanly.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipTooLongError {
    pub duration_secs: f64,
    pub max_supported_secs: f64,
    pub max_mb: u32,
}

/// Estimate MP4 container (`ftyp` + `moov` + sample tables) overhead bytes for `duration_secs`.
#[must_use]
pub fn estimate_container_overhead_bytes(duration_secs: f64, target_bytes: u64) -> u64 {
    let dur = duration_secs.max(0.5);
    20_480 + (dur * 2_800.0).round() as u64 + (target_bytes / 120)
}

/// Return the single pre-mixed default audio track index when an MP4 stores mutually exclusive
/// ISO-BMFF `alternate_group != 0` stems with a pre-mixed `"MasterMix"` track (Phase 3 7-track
/// clips where Track 0 `"MasterMix"` already contains the combined mix and Tracks 1..N are
/// isolated stems).
///
/// Independent 2-track recordings (`"SystemSound"` + `"Microphone"`, even when tagged with
/// `alternate_group = 1` for player default-track hygiene) return `None` so Discord export mixes
/// all independent tracks together.
#[must_use]
pub fn alternate_group_master_index(probe: &Mp4ProbeInfo) -> Option<usize> {
    if probe.audio_tracks.len() <= 1 {
        return None;
    }
    let group = probe.audio_tracks[0].alternate_group;
    if group == 0
        || !probe
            .audio_tracks
            .iter()
            .all(|t| t.alternate_group == group)
    {
        return None;
    }
    probe
        .audio_tracks
        .iter()
        .position(|t| (t.tkhd_flags & 1) != 0 && t.label.eq_ignore_ascii_case("MasterMix"))
}

/// Decide whether to copy single-track AAC losslessly or downmix/re-encode to 96–128 kbps AAC.
#[must_use]
pub fn choose_auto_audio_action(
    probe: &Mp4ProbeInfo,
    duration_secs: f64,
    max_mb: u32,
) -> PlannedAudioAction {
    if probe.audio_tracks.is_empty() {
        return PlannedAudioAction::None;
    }
    let dur = duration_secs.max(0.5);
    let target_bytes = discord_target_encode_bytes(max_mb);
    let total_bps = (target_bytes as f64 * 8.0) / dur;
    let reencode_kbps = if total_bps < 1_600_000.0 {
        SQUEEZED_AUDIO_KBPS_LOW
    } else {
        SQUEEZED_AUDIO_KBPS_STD
    };

    // Independent multi-track clips (`SystemSound` + `Microphone`, `alternate_group == 0`) MUST
    // be mixed into a single stereo track so Discord plays all voices instead of dropping Track 2+.
    // Phase 3 7-track clips (`alternate_group != 0`) already carry a pre-mixed `MasterMix` default
    // track; select ONLY that single track instead of summing redundant stems.
    let single_track_idx = if probe.audio_tracks.len() == 1 {
        0
    } else if let Some(master_idx) = alternate_group_master_index(probe) {
        master_idx
    } else {
        return PlannedAudioAction::DownmixOrReencode {
            bitrate_kbps: reencode_kbps,
        };
    };

    let audio_bps = f64::from(probe.audio_tracks[single_track_idx].bitrate_bps);
    if total_bps < AUDIO_SQUEEZE_TOTAL_BPS_THRESHOLD
        || (audio_bps / total_bps) > AUDIO_MAX_SHARE_RATIO
    {
        // Only re-encode if the source audio is meaningfully larger than the squeezed target.
        if audio_bps > f64::from(reencode_kbps) * 1_080.0 {
            return PlannedAudioAction::DownmixOrReencode {
                bitrate_kbps: reencode_kbps,
            };
        }
    }

    PlannedAudioAction::LosslessCopy
}

/// Estimate maximum clip duration (seconds) that can still fit under `max_mb` at `MIN_VIDEO_BITRATE_BPS`
/// plus minimum audio (`96 kbps` when the clip has audio), matching [`plan_discord_transcode`]'s
/// container overhead and VBV initial-fill budget so trimming to the advertised duration succeeds.
#[must_use]
pub fn max_supported_duration_secs(max_mb: u32, has_audio: bool) -> f64 {
    let target_bytes = discord_target_encode_bytes(max_mb);
    // Subtract fixed header (20 KiB) + proportional moov overhead (target / 120).
    let fixed_overhead = 20_480_u64 + (target_bytes / 120);
    let usable_bytes = target_bytes.saturating_sub(fixed_overhead);
    let min_audio_bps = if has_audio {
        f64::from(SQUEEZED_AUDIO_KBPS_LOW) * 1_000.0
    } else {
        0.0
    };
    // Per-second container overhead is 2,800 B/s = 22,400 bps; video reserves up to 10% VBV initial.
    let min_video_with_vbv_bps = f64::from(MIN_VIDEO_BITRATE_BPS) / 0.90;
    let min_total_bps = min_video_with_vbv_bps + min_audio_bps + 22_400.0;
    ((usable_bytes as f64 * 8.0) / min_total_bps).max(1.0)
}

/// Source-codec headroom multiplier when transcoding to H.264 so compatibility re-encodes of
/// already-small HEVC/AV1 clips don't needlessly inflate beyond what the source needs.
#[must_use]
pub fn source_codec_bitrate_factor(video_fourcc: &[u8; 4]) -> f64 {
    match video_fourcc {
        b"hvc1" | b"hev1" => 1.35,
        b"av01" => 1.55,
        _ => 1.05,
    }
}

/// Compute an exact, VBV-aware [`TranscodePlan`] from the actual prepared audio size and source video
/// geometry, selecting the sharpest pixel-count × FPS rung that stays above the H.264 BPPF floor.
///
/// Pass `safety_scale` (`1.0` on Pass 1, `< 1.0` on MF fallback without BufferSize or on retry).
#[allow(clippy::too_many_arguments)]
pub fn plan_discord_transcode(
    src_w: u32,
    src_h: u32,
    src_fps: f64,
    src_fourcc: &[u8; 4],
    src_video_bitrate_bps: u32,
    duration_secs: f64,
    actual_audio_bytes: u64,
    has_audio: bool,
    max_mb: u32,
    safety_scale: f64,
    strict_cbr: bool,
) -> Result<TranscodePlan, ClipTooLongError> {
    let dur = duration_secs.max(0.5);
    let hard_cap_bytes = discord_hard_cap_bytes(max_mb);
    let base_target = discord_target_encode_bytes(max_mb);
    let target_bytes = ((base_target as f64) * safety_scale.clamp(0.45, 1.0)).floor() as u64;
    let overhead_bytes = estimate_container_overhead_bytes(dur, target_bytes);

    let budget_bytes =
        target_bytes.saturating_sub(actual_audio_bytes.saturating_add(overhead_bytes));
    if budget_bytes == 0 {
        return Err(ClipTooLongError {
            duration_secs: dur,
            max_supported_secs: max_supported_duration_secs(max_mb, has_audio),
            max_mb,
        });
    }

    // Account for initial VBV/CPB buffer fill (critical on short 3–10 s clips so a 1 s VBV
    // buffer cannot cause an +18% overshoot past the hard cap).
    let budget_bits = budget_bytes as f64 * 8.0;
    let raw_avg_bps = budget_bits / dur;
    let vbv_initial_bits = raw_avg_bps.min(budget_bits * 0.10);
    let mut target_video_bps = ((budget_bits - vbv_initial_bits) / dur).floor() as u32;

    if target_video_bps < MIN_VIDEO_BITRATE_BPS {
        return Err(ClipTooLongError {
            duration_secs: dur,
            max_supported_secs: max_supported_duration_secs(max_mb, has_audio),
            max_mb,
        });
    }

    // Never bloat above the source's own bitrate × codec factor (prevents wasting MB when
    // transcoding a small HEVC/AV1 clip to H.264 for Discord inline playback compatibility).
    if src_video_bitrate_bps > 0 {
        let cap_from_source = (f64::from(src_video_bitrate_bps)
            * source_codec_bitrate_factor(src_fourcc))
        .round() as u32;
        if cap_from_source >= MIN_VIDEO_BITRATE_BPS {
            target_video_bps = target_video_bps.min(cap_from_source);
        }
    }

    let (out_w, out_h, out_fps, rung_label) =
        select_pixel_bppf_rung(src_w, src_h, src_fps, target_video_bps);

    let vbv_cap_bits = (budget_bits * 0.10).round().max(150_000.0) as u32;
    let vbv_buffer_bps = if strict_cbr {
        (target_video_bps / 2).min(vbv_cap_bits).max(120_000)
    } else {
        target_video_bps.min(vbv_cap_bits).max(150_000)
    };
    let max_bitrate_bps = if strict_cbr {
        target_video_bps
    } else {
        ((f64::from(target_video_bps) * 1.15).round() as u32).max(target_video_bps)
    };
    // 2-second GOP (capped at 120 frames) keeps scrubbing snappy without excessive IDR bit cost.
    let gop_frames = out_fps.saturating_mul(2).clamp(24, 120);

    Ok(TranscodePlan {
        width: out_w,
        height: out_h,
        fps: out_fps,
        avg_bitrate_bps: target_video_bps,
        max_bitrate_bps,
        vbv_buffer_bps,
        gop_frames,
        strict_cbr,
        hard_cap_bytes,
        target_bytes,
        estimated_overhead_bytes: overhead_bytes,
        rung_label,
    })
}

/// Compute an empirical retry plan when a previous pass overshot `hard_cap_bytes` (or triggered
/// early-abort projection). Clamps the correction multiplier to `0.60..=0.97` and switches to
/// strict CBR, re-evaluating the pixel-count BPPF ladder at the tightened bitrate.
#[allow(clippy::too_many_arguments)]
pub fn plan_retry_after_overshoot(
    prev: &TranscodePlan,
    src_w: u32,
    src_h: u32,
    src_fps: f64,
    actual_total_bytes: u64,
    actual_audio_bytes: u64,
    duration_secs: f64,
    has_audio: bool,
    max_mb: u32,
) -> Result<TranscodePlan, ClipTooLongError> {
    let dur = duration_secs.max(0.5);
    let overhead = prev.estimated_overhead_bytes;
    let actual_video_bytes = actual_total_bytes
        .saturating_sub(actual_audio_bytes.saturating_add(overhead))
        .max(1);
    let desired_video_bytes = prev
        .target_bytes
        .saturating_sub(actual_audio_bytes.saturating_add(overhead))
        .max(1);

    let ratio = (desired_video_bytes as f64 / actual_video_bytes as f64) * 0.94;
    let factor = ratio.clamp(0.60, 0.97);
    let retry_bps = (f64::from(prev.avg_bitrate_bps) * factor).floor() as u32;
    if retry_bps < MIN_VIDEO_BITRATE_BPS {
        return Err(ClipTooLongError {
            duration_secs: dur,
            max_supported_secs: max_supported_duration_secs(max_mb, has_audio),
            max_mb,
        });
    }

    let (mut out_w, mut out_h, mut out_fps, mut rung_label) =
        select_pixel_bppf_rung(src_w, src_h, src_fps, retry_bps);
    // If the encoder already overshot under strict CBR (e.g. max-QP saturation on ultra-high-
    // entropy scenes), force stepping down at least one pixel×fps rung so minimum bits/frame drop.
    if prev.strict_cbr && out_w >= prev.width && out_h >= prev.height && out_fps >= prev.fps {
        (out_w, out_h, out_fps, rung_label) =
            step_down_one_rung(src_w, src_h, src_fps, prev.width, prev.height, prev.fps);
    }
    let budget_bits = (prev
        .target_bytes
        .saturating_sub(actual_audio_bytes.saturating_add(overhead)) as f64)
        * 8.0;
    let vbv_cap_bits = (budget_bits * 0.08).round().max(120_000.0) as u32;
    let vbv_buffer_bps = (retry_bps / 2).min(vbv_cap_bits).max(120_000);
    let gop_frames = out_fps.saturating_mul(2).clamp(24, 120);

    Ok(TranscodePlan {
        width: out_w,
        height: out_h,
        fps: out_fps,
        avg_bitrate_bps: retry_bps,
        max_bitrate_bps: retry_bps,
        vbv_buffer_bps,
        gop_frames,
        strict_cbr: true,
        hard_cap_bytes: prev.hard_cap_bytes,
        target_bytes: prev.target_bytes,
        estimated_overhead_bytes: overhead,
        rung_label,
    })
}

/// Pixel-count tiers (16:9 reference equivalents, scales cleanly to ultrawide 3440×1440 & portrait).
const RESOLUTION_FPS_RUNGS: &[(&str, u64, u32, f64)] = &[
    ("native60", 8_294_400, 60, 0.036), // up to 4K
    ("1440p60", 3_686_400, 60, 0.036),  // 2560×1440
    ("1080p60", 2_073_600, 60, 0.035),  // 1920×1080 (~4.35 Mbps)
    ("900p60", 1_440_000, 60, 0.034),   // 1600×900  (~2.94 Mbps)
    ("720p60", 921_600, 60, 0.034),     // 1280×720  (~1.88 Mbps)
    ("720p30", 921_600, 30, 0.024),     // 1280×720  (~665 kbps)
    ("540p30", 518_400, 30, 0.022),     // 960×540   (~342 kbps)
    ("480p30", 409_920, 30, 0.020),     // 854×480   (~246 kbps)
    ("360p30", 230_400, 30, 0.0),       // 640×360   (floor down to 150 kbps)
];

/// Select the sharpest `(width, height, fps, label)` rung based on total pixel budget and
/// bits-per-pixel-per-frame (`BPPF`), preserving aspect ratio (16:9, 21:9 ultrawide, 16:10, 4:3,
/// portrait) with even dimensions and never upscaling above source geometry or FPS.
#[must_use]
pub fn select_pixel_bppf_rung(
    src_w: u32,
    src_h: u32,
    src_fps: f64,
    video_bps: u32,
) -> (u32, u32, u32, &'static str) {
    let base_w = (src_w & !1).max(2);
    let base_h = (src_h & !1).max(2);
    let native_fps = src_fps.round().clamp(15.0, 60.0) as u32;
    let low_fps = native_fps.min(30);

    for &(label, max_pixels, max_fps, min_bppf) in RESOLUTION_FPS_RUNGS {
        let (w, h) = scale_to_max_pixels(base_w, base_h, max_pixels);
        let fps = if max_fps <= 30 { low_fps } else { native_fps };
        let bppf = f64::from(video_bps) / (f64::from(w) * f64::from(h) * f64::from(fps.max(1)));
        if bppf >= min_bppf {
            return (w, h, fps, label);
        }
    }

    let (w, h) = scale_to_max_pixels(base_w, base_h, 230_400);
    (w, h, low_fps, "360p30")
}

/// Step down to the next strictly smaller `(pixels * fps)` rung below `(cur_w, cur_h, cur_fps)`.
fn step_down_one_rung(
    src_w: u32,
    src_h: u32,
    src_fps: f64,
    cur_w: u32,
    cur_h: u32,
    cur_fps: u32,
) -> (u32, u32, u32, &'static str) {
    let base_w = (src_w & !1).max(2);
    let base_h = (src_h & !1).max(2);
    let native_fps = src_fps.round().clamp(15.0, 60.0) as u32;
    let low_fps = native_fps.min(30);
    let cur_budget = u64::from(cur_w) * u64::from(cur_h) * u64::from(cur_fps.max(1));

    for &(label, max_pixels, max_fps, _) in &RESOLUTION_FPS_RUNGS[1..] {
        let (w, h) = scale_to_max_pixels(base_w, base_h, max_pixels);
        let fps = if max_fps <= 30 { low_fps } else { native_fps };
        let cand_budget = u64::from(w) * u64::from(h) * u64::from(fps.max(1));
        if cand_budget < cur_budget {
            return (w, h, fps, label);
        }
    }
    let (w, h) = scale_to_max_pixels(base_w, base_h, 230_400);
    (w, h, low_fps, "360p30")
}

/// Proportionally scale `(src_w, src_h)` down to at most `max_pixels` total pixels (never upscaling),
/// returning even dimensions `<= 4096` (H.264 hardware encoder limit).
#[must_use]
pub fn scale_to_max_pixels(src_w: u32, src_h: u32, max_pixels: u64) -> (u32, u32) {
    let mut w = (src_w & !1).max(2);
    let mut h = (src_h & !1).max(2);

    // Clamp to H.264 4096 max dimension first.
    let max_dim = w.max(h);
    if max_dim > 4096 {
        let s = 4096.0 / f64::from(max_dim);
        w = round_even_f64(f64::from(w) * s).min(4096);
        h = round_even_f64(f64::from(h) * s).min(4096);
    }

    let cur_pixels = u64::from(w) * u64::from(h);
    if cur_pixels <= max_pixels {
        return (w, h);
    }

    let scale = (max_pixels as f64 / cur_pixels as f64).sqrt();
    let out_w = round_even_f64(f64::from(w) * scale).clamp(2, w);
    let out_h = round_even_f64(f64::from(h) * scale).clamp(2, h);
    (out_w, out_h)
}

fn round_even_f64(v: f64) -> u32 {
    ((v / 2.0).round().max(1.0) as u32) * 2
}

/// Timestamp-bucket frame decimator supporting arbitrary non-integer ratios (144 → 60, 120 → 60,
/// 60 → 30, 59.94 → 30, and variable-frame-rate clips) without cumulative A/V drift.
#[derive(Clone, Debug)]
pub struct FpsDecimator {
    enabled: bool,
    step_hns: i64,
    half_tol_hns: i64,
    next_emit_hns: Option<i64>,
}

impl FpsDecimator {
    #[must_use]
    pub fn new(src_fps: f64, target_fps: u32) -> Self {
        let target = target_fps.max(1);
        let enabled = src_fps > f64::from(target) + 1.5;
        let step_hns = (HNS_PER_SECOND / i64::from(target)).max(1);
        Self {
            enabled,
            step_hns,
            half_tol_hns: step_hns / 4,
            next_emit_hns: None,
        }
    }

    /// Returns `true` when the decoded frame at `rel_pts_hns` should be encoded.
    pub fn should_emit(&mut self, rel_pts_hns: i64) -> bool {
        if !self.enabled {
            return true;
        }
        match self.next_emit_hns {
            None => {
                self.next_emit_hns = Some(rel_pts_hns + self.step_hns);
                true
            }
            Some(next) => {
                if rel_pts_hns + self.half_tol_hns >= next {
                    // Advance monotonically past `rel_pts_hns` even across long frame gaps.
                    let mut advanced = next + self.step_hns;
                    if advanced <= rel_pts_hns {
                        advanced = rel_pts_hns + self.step_hns;
                    }
                    self.next_emit_hns = Some(advanced);
                    true
                } else {
                    false
                }
            }
        }
    }
}

/// Early-abort projector called during hardware encoding: after `>= 30%` of the clip's timeline
/// has elapsed, returns `Some(projected_total_bytes)` if the file is on pace to exceed
/// `hard_cap_bytes * 1.02`.
#[must_use]
pub fn check_early_overshoot_projection(
    elapsed_secs: f64,
    total_span_secs: f64,
    encoded_video_bytes: u64,
    audio_bytes: u64,
    overhead_bytes: u64,
    hard_cap_bytes: u64,
) -> Option<u64> {
    if total_span_secs < 4.0 || elapsed_secs < total_span_secs * 0.30 || elapsed_secs <= 0.5 {
        return None;
    }
    let progress = (elapsed_secs / total_span_secs).clamp(0.30, 1.0);
    let projected_video = (encoded_video_bytes as f64 / progress).round() as u64;
    let projected_total = projected_video
        .saturating_add(audio_bytes)
        .saturating_add(overhead_bytes);
    let trigger_threshold = ((hard_cap_bytes as f64) * 1.02).round() as u64;
    (projected_total > trigger_threshold).then_some(projected_total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_mux::Mp4AudioTrackInfo;

    fn sample_probe(
        width: u32,
        height: u32,
        fps: f64,
        tracks: usize,
        audio_bps: u32,
    ) -> Mp4ProbeInfo {
        let audio_tracks = (0..tracks)
            .map(|i| Mp4AudioTrackInfo {
                index: i,
                label: if i == 0 {
                    "SystemSound".into()
                } else {
                    "Microphone".into()
                },
                sample_rate: 48_000,
                channels: 2,
                bitrate_bps: audio_bps,
                payload_bytes: (u64::from(audio_bps) / 8) * 30,
                sample_count: 1400,
                duration_secs: 30.0,
                tkhd_flags: if i == 0 { 0x03 } else { 0x02 },
                alternate_group: 0,
            })
            .collect();
        Mp4ProbeInfo {
            file_size_bytes: 50_000_000,
            duration_secs: 30.0,
            video_fourcc: *b"avc1",
            width,
            height,
            fps,
            bit_depth: 8,
            color_transfer: Some(1),
            is_hdr_transfer: false,
            video_payload_bytes: 48_000_000,
            video_bitrate_bps: 12_800_000,
            video_sample_count: 1800,
            has_ctts: false,
            has_elst: false,
            is_fragmented: false,
            audio_tracks,
        }
    }

    #[test]
    fn ladder_selects_expected_rungs_for_10mb_clips() {
        // 12s 1080p60 -> ~5.6 Mbps -> stays 1080p60
        let p12 = plan_discord_transcode(
            1920, 1080, 60.0, b"avc1", 20_000_000, 12.0, 288_000, true, 10, 1.0, false,
        )
        .unwrap();
        assert_eq!((p12.width, p12.height, p12.fps), (1920, 1080, 60));

        // 25s 1080p60 -> ~2.6 Mbps -> 720p60 (or 900p60 if >= 2.94 Mbps)
        let p25 = plan_discord_transcode(
            1920, 1080, 60.0, b"avc1", 20_000_000, 25.0, 400_000, true, 10, 1.0, false,
        )
        .unwrap();
        assert_eq!(p25.fps, 60);
        assert!(p25.height <= 900 && p25.height >= 720);

        // 60s 1080p60 -> ~1.1 Mbps -> 720p30
        let p60 = plan_discord_transcode(
            1920, 1080, 60.0, b"avc1", 20_000_000, 60.0, 720_000, true, 10, 1.0, false,
        )
        .unwrap();
        assert_eq!((p60.width, p60.height, p60.fps), (1280, 720, 30));

        // 180s 1080p60 -> ~280 kbps -> 480p30 or 360p30
        let p180 = plan_discord_transcode(
            1920, 1080, 60.0, b"avc1", 20_000_000, 180.0, 2_160_000, true, 10, 1.0, false,
        )
        .unwrap();
        assert_eq!(p180.fps, 30);
        assert!(p180.height <= 540);
    }

    #[test]
    fn ultrawide_uses_pixel_count_not_short_edge() {
        let (w, h, fps, _) = select_pixel_bppf_rung(3440, 1440, 60.0, 2_200_000);
        assert_eq!(fps, 60);
        assert!(u64::from(w) * u64::from(h) <= 921_600 + 4096);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        // Preserves ~2.38:1 aspect ratio.
        let src_ar = 3440.0 / 1440.0;
        let out_ar = f64::from(w) / f64::from(h);
        assert!((src_ar - out_ar).abs() < 0.05);
    }

    #[test]
    fn rejects_impossible_duration_instead_of_clamping_above_cap() {
        let err = plan_discord_transcode(
            1920, 1080, 60.0, b"avc1", 20_000_000, 600.0, 7_200_000, true, 10, 1.0, false,
        )
        .unwrap_err();
        assert_eq!(err.max_mb, 10);
        assert!(err.max_supported_secs > 100.0 && err.max_supported_secs < 400.0);
    }

    #[test]
    fn short_clip_caps_vbv_so_buffer_fill_cannot_overshoot() {
        let p5 = plan_discord_transcode(
            1920, 1080, 60.0, b"avc1", 25_000_000, 5.0, 120_000, true, 10, 1.0, false,
        )
        .unwrap();
        let worst_case_video_bytes =
            ((f64::from(p5.avg_bitrate_bps) * 5.0 + f64::from(p5.vbv_buffer_bps)) / 8.0) as u64;
        assert!(
            worst_case_video_bytes + 120_000 + p5.estimated_overhead_bytes <= p5.hard_cap_bytes
        );
    }

    #[test]
    fn hevc_compat_reencode_caps_at_source_bitrate_times_factor() {
        // Small 2 Mbps HEVC 10s clip under 10 MB cap shouldn't bloat to 7 Mbps H.264!
        let p = plan_discord_transcode(
            1920, 1080, 60.0, b"hvc1", 2_000_000, 10.0, 160_000, true, 10, 1.0, false,
        )
        .unwrap();
        assert!(p.avg_bitrate_bps <= 2_750_000);
    }

    #[test]
    fn audio_rule_downmixes_multi_track_and_squeezes_long_clips() {
        let multi = sample_probe(1920, 1080, 60.0, 2, 192_000);
        assert!(matches!(
            choose_auto_audio_action(&multi, 20.0, 10),
            PlannedAudioAction::DownmixOrReencode { bitrate_kbps: 128 }
        ));

        let single_60s = sample_probe(1920, 1080, 60.0, 1, 192_000);
        assert_eq!(
            choose_auto_audio_action(&single_60s, 60.0, 10),
            PlannedAudioAction::DownmixOrReencode { bitrate_kbps: 96 }
        );

        let single_15s = sample_probe(1920, 1080, 60.0, 1, 192_000);
        assert_eq!(
            choose_auto_audio_action(&single_15s, 15.0, 10),
            PlannedAudioAction::LosslessCopy
        );
    }

    #[test]
    fn fps_decimator_handles_non_integer_144_to_60_cleanly() {
        let mut dec = FpsDecimator::new(144.0, 60);
        let step_144 = HNS_PER_SECOND / 144;
        let emitted = (0..144_i64)
            .filter(|&i| dec.should_emit(i * step_144))
            .count();
        assert!((58..=62).contains(&emitted), "emitted={emitted}");
    }

    #[test]
    fn retry_planner_clamps_correction_and_switches_to_cbr() {
        let p1 = plan_discord_transcode(
            1920, 1080, 60.0, b"avc1", 20_000_000, 30.0, 480_000, true, 10, 1.0, false,
        )
        .unwrap();
        let p2 =
            plan_retry_after_overshoot(&p1, 1920, 1080, 60.0, 10_800_000, 480_000, 30.0, true, 10)
                .unwrap();
        assert!(p2.strict_cbr);
        assert!(p2.avg_bitrate_bps < p1.avg_bitrate_bps);
        assert_eq!(p2.max_bitrate_bps, p2.avg_bitrate_bps);
    }
}
