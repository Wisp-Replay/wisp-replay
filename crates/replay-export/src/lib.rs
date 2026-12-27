//! Native Windows zero-FFmpeg clip export, Discord size-cap shrinking (`< 10/25/50/100 MB`),
//! Phase 3 (`MIX 7T`) audio remixing seam, and `CF_HDROP` clipboard integration.
//!
//! Runs strictly on-demand inside the short-lived `--app-window` UI process or CLI (`0 B` added to
//! the background Instant Replay daemon).

pub mod audio;
pub mod cache;
pub mod clipboard;
pub mod hdr_tonemap;
pub mod planner;
pub mod transcode;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, TryLockError};
use std::time::{Duration, Instant};

use replay_core::{MAX_DISCORD_SHARE_MAX_MB, MIN_DISCORD_SHARE_MAX_MB, discord_hard_cap_bytes};
use replay_mux::{
    TrimError, estimate_trimmed_mp4_size, probe_mp4_info, remux_mp4_with_audio, trim_mp4_lossless,
};
use tracing::info;

pub use audio::{
    AudioExportPlan, PcmSource, PreparedExportAudio, prepare_export_audio, soft_limit_sample,
};
pub use cache::{
    DISCORD_CACHE_MAX_AGE, DISCORD_CACHE_MAX_BYTES, DISCORD_CACHE_MAX_FILES,
    default_discord_cache_dir, pin_clipboard_cache_path, prune_discord_cache,
};
pub use clipboard::{copy_file_to_clipboard_hdrop, normalize_hdrop_path};
pub use planner::{
    ClipTooLongError, FpsDecimator, MIN_VIDEO_BITRATE_BPS, PlannedAudioAction, TranscodePlan,
    choose_auto_audio_action, max_supported_duration_secs, plan_discord_transcode,
    select_pixel_bppf_rung,
};
pub use transcode::{FrameCompositor, HardwareShrinkSummary, transcode_mp4_to_size_cap};

/// Global mutex serializing hardware transcode jobs so simultaneous exports never exceed the
/// GPU's concurrent NVENC session budget alongside active Instant Replay recording.
static EXPORT_SESSION_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Acquire the global hardware export serialization guard while polling `cancel_flag` so a queued
/// export cancels promptly instead of blocking until the active export finishes.
pub fn lock_hardware_export_session_cancelable(
    cancel_flag: &AtomicBool,
) -> Result<std::sync::MutexGuard<'static, ()>, String> {
    let mtx = EXPORT_SESSION_LOCK.get_or_init(|| Mutex::new(()));
    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err("Export cancelled.".into());
        }
        match mtx.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(poison)) => return Ok(poison.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

/// Edge tolerance (`5 ms`) used solely to absorb `f32 -> f64` rounding when a caller passes the
/// full clip duration `[0.0 .. full_dur]`. Any intentional cut (e.g. `[0.0 .. 9.9]` on a 10 s clip)
/// strictly sets `trimmed = true` so excluded footage is never copied via `DirectSource`.
const FULL_CLIP_EDGE_EPS_SECS: f64 = 0.005;

/// Returns `true` when lossless AAC frame slicing of `[slice_start_secs .. slice_end_secs]` in
/// `replay-mux` (`read_sliced_audio_tracks`) will not retain overlapping excluded source audio
/// beyond `2 ms` of the requested `[cut_start_secs .. cut_end_secs]` cut edges.
///
/// `read_sliced_audio_tracks` retains every 1024-sample AAC packet overlapping
/// `[slice_start_ticks .. slice_end_ticks)`, so only one side of each packet edge is safe (IN
/// shortly *after* an edge; OUT shortly *before* an edge), and `slice_*` must be the exact bounds
/// passed to the trimmer (`est.actual_*` for lossless video paths, or `(cut_start, cut_end)` for
/// hardware transcode).
fn strict_audio_boundaries_aligned(
    probe: &replay_mux::Mp4ProbeInfo,
    cut_start_secs: f64,
    cut_end_secs: f64,
    slice_start_secs: f64,
    slice_end_secs: f64,
) -> bool {
    const AAC_FRAME_SAMPLES: u64 = 1024;
    if probe.has_elst {
        return false;
    }
    let alt_master = planner::alternate_group_master_index(probe);
    for (idx, t) in probe.audio_tracks.iter().enumerate() {
        if let Some(master_idx) = alt_master
            && idx != master_idx
        {
            continue;
        }
        if t.sample_count == 0 || t.sample_rate == 0 {
            continue;
        }
        let sr = f64::from(t.sample_rate);
        let avg_samples_per_pkt = (t.duration_secs * sr) / (t.sample_count as f64);
        if (avg_samples_per_pkt - AAC_FRAME_SAMPLES as f64).abs() > 4.0 {
            return false;
        }
        let max_spill_samples = (sr * 0.002).floor() as u64; // 2 ms max spill (96 samples @ 48 kHz)
        let track_total_samples = (t.duration_secs.max(0.0) * sr).round() as u64;

        let cut_start_samples = (cut_start_secs.max(0.0) * sr).round() as u64;
        let cut_end_samples = (cut_end_secs.max(0.0) * sr).round() as u64;
        let slice_start_ticks = (slice_start_secs.max(0.0) * sr).round() as u64;
        let slice_end_ticks = (slice_end_secs.max(0.0) * sr).round() as u64;

        if track_total_samples <= slice_start_ticks {
            continue;
        }

        let first_kept = (slice_start_ticks / AAC_FRAME_SAMPLES) * AAC_FRAME_SAMPLES;
        if first_kept.abs_diff(cut_start_samples) > max_spill_samples {
            return false;
        }

        let last_kept_end = slice_end_ticks
            .div_ceil(AAC_FRAME_SAMPLES)
            .saturating_mul(AAC_FRAME_SAMPLES)
            .min(track_total_samples);
        if last_kept_end.saturating_sub(cut_end_samples) > max_spill_samples {
            return false;
        }
    }
    true
}

/// Safely sanitize an optional trim range `(start_secs, end_secs)` against `full_dur` without
/// using `f64::clamp` (which panics on NaN or when IEEE-754 rounding pushes `s0 + 0.1 > full_dur`).
pub fn sanitize_export_range(
    range_secs: Option<(f64, f64)>,
    full_dur: f64,
) -> Result<(f64, f64, bool), String> {
    let dur = if full_dur.is_finite() {
        full_dur.max(0.1)
    } else {
        0.1
    };
    match range_secs {
        Some((s, e)) => {
            if !s.is_finite() || !e.is_finite() {
                return Err("Invalid clip trim range: timestamps must be finite numbers.".into());
            }
            if e <= s {
                return Err(format!(
                    "Invalid clip trim range: end ({e:.2}s) must be greater than start ({s:.2}s)."
                ));
            }
            let max_start = (dur - 0.1).max(0.0);
            let s0 = s.max(0.0).min(max_start);
            let e0 = e.max(s0 + 0.1).min(dur);
            let s0 = s0.min((e0 - 0.1).max(0.0));
            let trimmed = s0 > FULL_CLIP_EDGE_EPS_SECS || (dur - e0) > FULL_CLIP_EDGE_EPS_SECS;
            Ok((s0, e0, trimmed))
        }
        None => Ok((0.0, dur, false)),
    }
}

/// Which processing path produced the Discord-ready MP4.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscordSharePathKind {
    /// Original clip already met all Discord requirements -> zero copy, zero re-encode.
    DirectSource,
    /// Warm cache hit for identical clip/range/cap -> instant clipboard copy.
    CacheHit,
    /// Lossless GOP-aligned trim (`replay-mux`) fit under cap -> zero video re-encode.
    LosslessTrim,
    /// Under-cap multi-track (`SeparateTracks`) or custom audio remixed with lossless video copy.
    LosslessVideoAudioRemix,
    /// Full hardware GPU decode + scale (+ optional HDR tone-map) + H.264 encode under cap.
    HardwareShrink,
}

/// Configuration for preparing (and optionally copying to `CF_HDROP`) a Discord-ready MP4.
pub struct DiscordShareOptions {
    pub clip_path: PathBuf,
    /// Optional trim range `(start_secs, end_secs)`. `None` exports the full clip.
    pub range_secs: Option<(f64, f64)>,
    /// Target size cap in MB (e.g. `10`, `25`, `50`, `100`).
    pub max_mb: u32,
    /// When `true`, under-cap HEVC/AV1 SDR clips stay on the 0-reencode fast path instead of
    /// transcoding to H.264 for universal Discord inline playback.
    pub keep_original_codec: bool,
    /// When `false` (strict cut semantics), off-keyframe trimmed cuts whose preceding IDR lies
    /// more than `50 ms` before `start_secs` use exact-range hardware export instead of lossless
    /// GOP snapping so excluded lead-in footage is never copied. When `true`, GOP-aligned fast
    /// trim/remix is permitted.
    pub allow_keyframe_snap: bool,
    /// Audio preparation plan (`Auto` by default; Phase 3 `MIX 7T` passes `Pcm` or `EncodedAac`).
    pub audio_plan: AudioExportPlan,
    /// Copy the resulting MP4 onto the Windows clipboard as `CF_HDROP`.
    pub copy_to_clipboard: bool,
    /// Optional explicit cache root override (defaults to `%LOCALAPPDATA%\Wisp\discord_cache`).
    pub cache_dir: Option<PathBuf>,
    /// Optional extra salt mixed into the cache key (e.g., MALD overlay toggles/offset so exports
    /// with different overlays never overwrite each other's cached path).
    pub cache_key_salt: Option<String>,
}

/// Outcome returned by [`prepare_discord_share`] / [`copy_clip_for_discord`].
#[derive(Clone, Debug)]
pub struct DiscordShareOutcome {
    pub output_path: PathBuf,
    pub original_bytes: u64,
    pub output_bytes: u64,
    pub max_mb: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub path_kind: DiscordSharePathKind,
    pub elapsed_ms: u64,
    pub copied_to_clipboard: bool,
    pub hdr_tonemapped: bool,
    pub audio_remixed: bool,
    /// Count of secondary audio tracks that could not be decoded during multi-track downmix
    /// (`0` on a complete mix; surfaced in [`Self::summary_text`] when non-zero).
    pub dropped_audio_tracks: usize,
}

impl DiscordShareOutcome {
    /// Concise human-readable summary for toasts and UI banners.
    #[must_use]
    pub fn summary_text(&self) -> String {
        let out_mb = self.output_bytes as f64 / 1_000_000.0;
        let orig_mb = self.original_bytes as f64 / 1_000_000.0;
        let dropped_tag = if self.dropped_audio_tracks == 1 {
            " · 1 audio track unavailable".to_string()
        } else if self.dropped_audio_tracks > 1 {
            format!(" · {} audio tracks unavailable", self.dropped_audio_tracks)
        } else {
            String::new()
        };
        match self.path_kind {
            DiscordSharePathKind::DirectSource => {
                format!("{out_mb:.1} MB · Instant copy")
            }
            DiscordSharePathKind::CacheHit => {
                format!("{out_mb:.1} MB · Instant copy (cached)")
            }
            DiscordSharePathKind::LosslessTrim => {
                format!("{out_mb:.1} MB · Trimmed ({} ms)", self.elapsed_ms)
            }
            DiscordSharePathKind::LosslessVideoAudioRemix => {
                format!(
                    "{out_mb:.1} MB · Mixed audio ({:.1}s){dropped_tag}",
                    self.elapsed_ms as f64 / 1000.0
                )
            }
            DiscordSharePathKind::HardwareShrink => {
                let hdr_tag = if self.hdr_tonemapped {
                    " HDR→SDR"
                } else {
                    ""
                };
                format!(
                    "{orig_mb:.1} → {out_mb:.1} MB ({}p{}{hdr_tag}) in {:.1}s{dropped_tag}",
                    self.height,
                    self.fps,
                    self.elapsed_ms as f64 / 1000.0
                )
            }
        }
    }
}

/// Prepare a Discord-ready MP4 clip (fast path when already under cap, lossless video remux when
/// only multi-track audio needs mixing, or hardware GPU shrink with strict-cap verification) and
/// optionally place it onto the Windows clipboard as `CF_HDROP`.
pub fn prepare_discord_share(
    opts: DiscordShareOptions,
    compositor: Option<&mut dyn FrameCompositor>,
    progress_pct: &AtomicU32,
    cancel_flag: &AtomicBool,
) -> Result<DiscordShareOutcome, String> {
    let started = Instant::now();
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("Export cancelled.".into());
    }
    if !opts.clip_path.is_file() {
        return Err(format!("Clip not found: {}", opts.clip_path.display()));
    }
    progress_pct.fetch_max(2, Ordering::Relaxed);

    // 1. Fast pure-Rust MP4 probe (< 2 ms, zero Media Foundation DLL load).
    let probe = match probe_mp4_info(&opts.clip_path) {
        Ok(p) => p,
        Err(TrimError::IncompleteRecording) => {
            return Err("Clip is still recording — wait until recording finishes.".into());
        }
        Err(err) => return Err(format!("Cannot inspect MP4 clip: {err}")),
    };

    let effective_max_mb = opts
        .max_mb
        .clamp(MIN_DISCORD_SHARE_MAX_MB, MAX_DISCORD_SHARE_MAX_MB);
    let hard_cap = discord_hard_cap_bytes(effective_max_mb);
    let (start_secs, end_secs, is_trimmed) =
        sanitize_export_range(opts.range_secs, probe.duration_secs)?;

    let has_compositor = compositor.is_some();
    let codec_ok_for_fast_path = !probe.is_hdr() && (probe.is_h264() || opts.keep_original_codec);
    let audio_ok_for_fast_path = !opts.audio_plan.is_custom() && probe.audio_tracks.len() <= 1;

    // 2. INSTANT FAST PATH: full clip already fits, SDR compatible codec, <= 1 audio track, no overlay.
    if !is_trimmed
        && !has_compositor
        && codec_ok_for_fast_path
        && audio_ok_for_fast_path
        && probe.file_size_bytes <= hard_cap
    {
        if opts.copy_to_clipboard {
            copy_file_to_clipboard_hdrop(&opts.clip_path)?;
        }
        progress_pct.store(100, Ordering::Relaxed);
        return Ok(DiscordShareOutcome {
            output_path: opts.clip_path,
            original_bytes: probe.file_size_bytes,
            output_bytes: probe.file_size_bytes,
            max_mb: effective_max_mb,
            width: probe.width,
            height: probe.height,
            fps: probe.fps.round().clamp(1.0, 240.0) as u32,
            path_kind: DiscordSharePathKind::DirectSource,
            elapsed_ms: started.elapsed().as_millis() as u64,
            copied_to_clipboard: opts.copy_to_clipboard,
            hdr_tonemapped: false,
            audio_remixed: false,
            dropped_audio_tracks: 0,
        });
    }

    // Pre-compute lossless trim span & video size once (< 2 ms pure-Rust `moov` scan) BEFORE
    // cache-key hashing so boundary-straddling timestamps (e.g. `1.9999` vs `2.0001` across a
    // 2.0s IDR) always map to distinct cache entries and obey strict vs GOP-snapped cut rules.
    let lossless_est = if !has_compositor && codec_ok_for_fast_path && probe.supports_lossless_mux()
    {
        estimate_trimmed_mp4_size(&opts.clip_path, start_secs, end_secs).ok()
    } else {
        None
    };
    let lossless_bounds_honored = lossless_est.as_ref().is_some_and(|est| {
        !is_trimmed
            || opts.allow_keyframe_snap
            || ((start_secs - est.actual_start_secs) <= 0.005
                && (est.actual_end_secs - end_secs) <= 0.005)
    });

    // 3. Deterministic cache lookup (hits in ~5 ms on repeated clicks!).
    let cache_root = opts.cache_dir.unwrap_or_else(default_discord_cache_dir);
    let (src_size, src_mtime_ns) = cache::file_fingerprint(&opts.clip_path);
    let salt = opts.cache_key_salt.as_deref().unwrap_or("");
    let span_tag = lossless_est.as_ref().map_or_else(
        || "nospan".to_string(),
        |est| {
            format!(
                "{:016x}_{:016x}_{}",
                est.actual_start_secs.to_bits(),
                est.actual_end_secs.to_bits(),
                est.video_samples
            )
        },
    );
    let extra_tag = format!(
        "{}|keep={}|snap={}|comp={}|bits={:016x}:{:016x}|span={span_tag}|salt={salt}",
        opts.audio_plan.cache_tag(),
        u8::from(opts.keep_original_codec),
        u8::from(opts.allow_keyframe_snap),
        u8::from(has_compositor),
        start_secs.to_bits(),
        end_secs.to_bits(),
    );
    let start_hns = (start_secs * 10_000_000.0).round().max(0.0) as u64;
    let end_hns = (end_secs * 10_000_000.0).round().max(0.0) as u64;
    let cached_path = cache::discord_cache_entry_path(
        &cache_root,
        &opts.clip_path,
        src_size,
        src_mtime_ns,
        start_hns,
        end_hns,
        effective_max_mb,
        &extra_tag,
    );

    if !has_compositor
        && !opts.audio_plan.is_custom()
        && cached_path.is_file()
        && let Ok(meta) = std::fs::metadata(&cached_path)
        && meta.len() > 0
        && meta.len() <= hard_cap
        && let Ok(cached_probe) = probe_mp4_info(&cached_path)
    {
        cache::touch_cache_file(&cached_path);
        finalize_discord_output(
            &cached_path,
            &cache_root,
            opts.copy_to_clipboard,
            progress_pct,
        )?;
        return Ok(DiscordShareOutcome {
            output_path: cached_path,
            original_bytes: probe.file_size_bytes,
            output_bytes: meta.len(),
            max_mb: effective_max_mb,
            width: cached_probe.width,
            height: cached_probe.height,
            fps: cached_probe.fps.round().clamp(1.0, 240.0) as u32,
            path_kind: DiscordSharePathKind::CacheHit,
            elapsed_ms: started.elapsed().as_millis() as u64,
            copied_to_clipboard: opts.copy_to_clipboard,
            hdr_tonemapped: false,
            audio_remixed: false,
            dropped_audio_tracks: 0,
        });
    }

    let (slice_start_secs, slice_end_secs) =
        if lossless_bounds_honored && let Some(ref est) = lossless_est {
            (est.actual_start_secs, est.actual_end_secs)
        } else {
            (start_secs, end_secs)
        };
    let strict_audio_aligned = !is_trimmed
        || opts.allow_keyframe_snap
        || strict_audio_boundaries_aligned(
            &probe,
            start_secs,
            end_secs,
            slice_start_secs,
            slice_end_secs,
        );

    // 4. FAST LOSSLESS TRIM PATH: predict size from `moov` BEFORE writing cache!
    if is_trimmed
        && audio_ok_for_fast_path
        && lossless_bounds_honored
        && strict_audio_aligned
        && let Some(ref est) = lossless_est
        && est.estimated_total_bytes <= hard_cap
    {
        progress_pct.fetch_max(20, Ordering::Relaxed);
        let partial = cache::partial_cache_path(&cached_path);
        if let Some(parent) = partial.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let trim_res = trim_mp4_lossless(&opts.clip_path, &partial, start_secs, end_secs);
        match trim_res {
            Ok(summary) => {
                let disk_bytes = std::fs::metadata(&partial)
                    .map(|m| m.len())
                    .unwrap_or(summary.bytes_written);
                if disk_bytes <= hard_cap {
                    let published = publish_and_finalize_discord_output(
                        &partial,
                        &cached_path,
                        &cache_root,
                        false,
                        opts.copy_to_clipboard,
                        progress_pct,
                    )?;
                    return Ok(DiscordShareOutcome {
                        output_path: published,
                        original_bytes: probe.file_size_bytes,
                        output_bytes: disk_bytes,
                        max_mb: effective_max_mb,
                        width: probe.width,
                        height: probe.height,
                        fps: probe.fps.round().clamp(1.0, 240.0) as u32,
                        path_kind: DiscordSharePathKind::LosslessTrim,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        copied_to_clipboard: opts.copy_to_clipboard,
                        hdr_tonemapped: false,
                        audio_remixed: false,
                        dropped_audio_tracks: 0,
                    });
                }
                let _ = std::fs::remove_file(&partial);
            }
            Err(_) => {
                let _ = std::fs::remove_file(&partial);
            }
        }
    }

    // 5. FAST LOSSLESS-VIDEO + REMIXED-AUDIO PATH vs HARDWARE SHRINK:
    //    If lossless video + new audio can fit under `hard_cap` (and honors strict cut bounds),
    //    prepare audio for the EXACT keyframe-snapped `[est.actual_start_secs .. est.actual_end_secs]`
    //    span so audio and keyframe-snapped video stay in 0-ms sync! (For custom `Pcm`/`EncodedAac`
    //    plans whose caller rendered PCM from exact `start_secs`, require snap offset <= 5 ms.)
    let custom_audio = opts.audio_plan.is_custom();
    let can_try_lossless_remix = lossless_bounds_honored
        && lossless_est.as_ref().is_some_and(|est| {
            let est_overhead = 16_384 + (est.video_samples as u64) * 16;
            let video_fits_with_margin = est.video_bytes.saturating_add(est_overhead) < hard_cap;
            let snap_ok = !custom_audio || (est.actual_start_secs - start_secs).abs() <= 0.005;
            video_fits_with_margin && snap_ok
        });

    // On strict cuts whose audio boundaries cut mid-AAC-packet (`!strict_audio_aligned`),
    // upgrade `AudioExportPlan::Auto` to sample-accurate PCM slicing + AAC re-encode so zero
    // excluded audio samples before IN or after OUT leak from overlapping 1024-sample AAC units!
    let effective_audio_plan = if !strict_audio_aligned
        && !probe.audio_tracks.is_empty()
        && matches!(opts.audio_plan, AudioExportPlan::Auto)
    {
        auto_downmix_aac_plan(&probe, start_secs, end_secs, effective_max_mb)
    } else {
        opts.audio_plan
    };

    // Save a lightweight cloneable descriptor of non-custom audio plans so if a keyframe-snapped
    // lossless remux overshoots and falls through to hardware shrink, we can align audio to exact
    // `start_secs..end_secs`.
    #[derive(Clone, Copy)]
    enum NonCustomAudioPlan {
        Auto,
        LosslessCopy,
        DownmixAac(u32),
    }
    let non_custom_plan = match &effective_audio_plan {
        AudioExportPlan::Auto => Some(NonCustomAudioPlan::Auto),
        AudioExportPlan::LosslessCopy => Some(NonCustomAudioPlan::LosslessCopy),
        AudioExportPlan::DownmixAac { bitrate_kbps } => {
            Some(NonCustomAudioPlan::DownmixAac(*bitrate_kbps))
        }
        AudioExportPlan::Pcm { .. } | AudioExportPlan::EncodedAac(_) => None,
    };

    let (audio_start, audio_end) = if can_try_lossless_remix
        && !custom_audio
        && let Some(ref est) = lossless_est
    {
        let end_bound = if is_trimmed && !opts.allow_keyframe_snap {
            end_secs.min(est.actual_end_secs)
        } else {
            est.actual_end_secs
        };
        (est.actual_start_secs, end_bound)
    } else {
        (start_secs, end_secs)
    };

    progress_pct.fetch_max(6, Ordering::Relaxed);
    let mut prepared_audio = prepare_export_audio(
        &opts.clip_path,
        &probe,
        audio_start,
        audio_end,
        effective_max_mb,
        effective_audio_plan,
        cancel_flag,
    )?;
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("Export cancelled.".into());
    }
    progress_pct.fetch_max(10, Ordering::Relaxed);

    // 6. FAST LOSSLESS-VIDEO + REMIXED-AUDIO PATH: for under-cap `SeparateTracks` (`SystemSound` +
    //    `Microphone`) or Phase 3 `MIX 7T` remixes whose lossless video + new audio already fit!
    if can_try_lossless_remix && let Some(ref est) = lossless_est {
        let est_remux_bytes = est
            .video_bytes
            .saturating_add(prepared_audio.payload_bytes)
            .saturating_add(16_384 + (est.video_samples as u64) * 16);
        if est_remux_bytes <= hard_cap {
            let partial = cache::partial_cache_path(&cached_path);
            if let Some(parent) = partial.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(summary) = remux_mp4_with_audio(
                &opts.clip_path,
                &partial,
                start_secs,
                end_secs,
                &prepared_audio.tracks,
            ) {
                let disk_bytes = std::fs::metadata(&partial)
                    .map(|m| m.len())
                    .unwrap_or(summary.bytes_written);
                if disk_bytes <= hard_cap {
                    // Never store a degraded partial-audio mix in the canonical cache slot so
                    // future clicks never get a `CacheHit` that hides the dropped-track warning.
                    let published = publish_and_finalize_discord_output(
                        &partial,
                        &cached_path,
                        &cache_root,
                        prepared_audio.dropped_audio_tracks > 0,
                        opts.copy_to_clipboard,
                        progress_pct,
                    )?;
                    return Ok(DiscordShareOutcome {
                        output_path: published,
                        original_bytes: probe.file_size_bytes,
                        output_bytes: disk_bytes,
                        max_mb: effective_max_mb,
                        width: probe.width,
                        height: probe.height,
                        fps: probe.fps.round().clamp(1.0, 240.0) as u32,
                        path_kind: DiscordSharePathKind::LosslessVideoAudioRemix,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        copied_to_clipboard: opts.copy_to_clipboard,
                        hdr_tonemapped: false,
                        audio_remixed: prepared_audio.was_reencoded,
                        dropped_audio_tracks: prepared_audio.dropped_audio_tracks,
                    });
                }
                let _ = std::fs::remove_file(&partial);
            } else {
                let _ = std::fs::remove_file(&partial);
            }
        }
    }

    // If audio was prepared for a keyframe-snapped span that differs from exact `[start_secs ..
    // end_secs]` (or if a strict cut kept lossless audio whose exact bounds aren't packet-aligned),
    // re-prepare audio for exact `[start_secs .. end_secs]` before hardware transcoding!
    let strict_exact_needs_reencode = is_trimmed
        && !opts.allow_keyframe_snap
        && !prepared_audio.was_reencoded
        && !probe.audio_tracks.is_empty()
        && !strict_audio_boundaries_aligned(&probe, start_secs, end_secs, start_secs, end_secs);
    if ((audio_start - start_secs).abs() > 0.002
        || (audio_end - end_secs).abs() > 0.002
        || strict_exact_needs_reencode)
        && let Some(saved_plan) = non_custom_plan
    {
        let exact_plan = match saved_plan {
            NonCustomAudioPlan::Auto if strict_exact_needs_reencode => {
                auto_downmix_aac_plan(&probe, start_secs, end_secs, effective_max_mb)
            }
            NonCustomAudioPlan::Auto => AudioExportPlan::Auto,
            NonCustomAudioPlan::LosslessCopy => AudioExportPlan::LosslessCopy,
            NonCustomAudioPlan::DownmixAac(bitrate_kbps) => {
                AudioExportPlan::DownmixAac { bitrate_kbps }
            }
        };
        prepared_audio = prepare_export_audio(
            &opts.clip_path,
            &probe,
            start_secs,
            end_secs,
            effective_max_mb,
            exact_plan,
            cancel_flag,
        )?;
        if cancel_flag.load(Ordering::Relaxed) {
            return Err("Export cancelled.".into());
        }
    }

    // 7. HARDWARE SHRINK PATH (serialized against other export jobs, cancelable while queued).
    let _hw_guard = lock_hardware_export_session_cancelable(cancel_flag)?;
    let partial = cache::partial_cache_path(&cached_path);
    if let Some(parent) = partial.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create discord cache dir {}: {e}", parent.display()))?;
    }

    let shrink_res = transcode_mp4_to_size_cap(
        &opts.clip_path,
        &partial,
        &probe,
        start_secs,
        end_secs,
        &prepared_audio.tracks,
        prepared_audio.payload_bytes,
        effective_max_mb,
        compositor,
        progress_pct,
        cancel_flag,
    );

    let shrink = match shrink_res {
        Ok(s) => s,
        Err(err) => {
            let _ = std::fs::remove_file(&partial);
            return Err(err);
        }
    };

    // Never poison canonical cache when a secondary audio track failed to decode.
    let published = publish_and_finalize_discord_output(
        &partial,
        &cached_path,
        &cache_root,
        prepared_audio.dropped_audio_tracks > 0,
        opts.copy_to_clipboard,
        progress_pct,
    )?;

    info!(
        src = %opts.clip_path.display(),
        out = %published.display(),
        orig_bytes = probe.file_size_bytes,
        out_bytes = shrink.bytes_written,
        attempts = shrink.attempts,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "prepared Discord-ready clip"
    );

    Ok(DiscordShareOutcome {
        output_path: published,
        original_bytes: probe.file_size_bytes,
        output_bytes: shrink.bytes_written,
        max_mb: effective_max_mb,
        width: shrink.width,
        height: shrink.height,
        fps: shrink.fps,
        path_kind: DiscordSharePathKind::HardwareShrink,
        elapsed_ms: started.elapsed().as_millis() as u64,
        copied_to_clipboard: opts.copy_to_clipboard,
        hdr_tonemapped: shrink.hdr_tonemapped,
        audio_remixed: prepared_audio.was_reencoded,
        dropped_audio_tracks: prepared_audio.dropped_audio_tracks,
    })
}

/// Convenience wrapper for 1-click "Copy for Discord" without a custom video compositor.
pub fn copy_clip_for_discord(
    opts: DiscordShareOptions,
    progress_pct: &AtomicU32,
    cancel_flag: &AtomicBool,
) -> Result<DiscordShareOutcome, String> {
    prepare_discord_share(opts, None, progress_pct, cancel_flag)
}

fn auto_downmix_aac_plan(
    probe: &replay_mux::Mp4ProbeInfo,
    start_secs: f64,
    end_secs: f64,
    max_mb: u32,
) -> AudioExportPlan {
    let span_secs = (end_secs - start_secs).max(0.5);
    let kbps = match choose_auto_audio_action(probe, span_secs, max_mb) {
        PlannedAudioAction::DownmixOrReencode { bitrate_kbps } => bitrate_kbps,
        _ => probe
            .audio_tracks
            .first()
            .map_or(128, |t| (t.bitrate_bps / 1_000).clamp(96, 192)),
    };
    AudioExportPlan::DownmixAac { bitrate_kbps: kbps }
}

fn finalize_discord_output(
    path: &std::path::Path,
    cache_root: &std::path::Path,
    copy_to_clipboard: bool,
    progress_pct: &AtomicU32,
) -> Result<(), String> {
    if copy_to_clipboard {
        copy_file_to_clipboard_hdrop(path)?;
        pin_clipboard_cache_path(path);
    }
    prune_discord_cache(
        cache_root,
        Some(path),
        DISCORD_CACHE_MAX_BYTES,
        DISCORD_CACHE_MAX_FILES,
        DISCORD_CACHE_MAX_AGE,
    );
    progress_pct.store(100, Ordering::Relaxed);
    Ok(())
}

fn publish_and_finalize_discord_output(
    partial: &std::path::Path,
    cached_path: &std::path::Path,
    cache_root: &std::path::Path,
    degraded: bool,
    copy_to_clipboard: bool,
    progress_pct: &AtomicU32,
) -> Result<PathBuf, String> {
    let published = if degraded {
        cache::publish_unique_non_cached_file(partial, cached_path)?
    } else {
        cache::publish_partial_cache_file(partial, cached_path)?
    };
    finalize_discord_output(&published, cache_root, copy_to_clipboard, progress_pct)?;
    Ok(published)
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_capture::{D3d11Context, GpuColorConverter, WinRtGuard};
    use replay_core::{HNS_PER_SECOND, QpcTimestamp, ReplaySettings, VideoCodec};
    use replay_encode::{HardwareVideoEncoder, NativeAacEncoder, VideoEncoder};
    use replay_mux::{NamedAudioTrackInput, write_av_mp4_tracks_file};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    fn open_test_h264_encoder_and_converter(
        d3d11: &D3d11Context,
        w: u32,
        h: u32,
        fps: u32,
    ) -> Option<(HardwareVideoEncoder, Option<GpuColorConverter>)> {
        let settings = ReplaySettings {
            codec: VideoCodec::H264,
            fps,
            bitrate_mbps: 4,
            smart_bitrate: false,
            ..Default::default()
        };
        let enc = HardwareVideoEncoder::new(d3d11, w, h, true, &settings).ok()?;
        let conv = if enc.accepts_bgra_directly() {
            None
        } else {
            Some(GpuColorConverter::new(d3d11, w, h, fps).expect("GpuColorConverter"))
        };
        Some((enc, conv))
    }

    fn create_bgra_texture(
        d3d11: &D3d11Context,
        w: u32,
        h: u32,
        pixels: &[u8],
        label: &str,
    ) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&desc, Some(&init), Some(&mut opt))
                .unwrap_or_else(|e| panic!("CreateTexture2D({label}): {e}"));
        }
        opt.unwrap_or_else(|| panic!("{label} tex"))
    }

    fn make_noisy_bgra_frame(d3d11: &D3d11Context, w: u32, h: u32, seed: u32) -> ID3D11Texture2D {
        let mut pixels = vec![0_u8; (w * h * 4) as usize];
        let mut s = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        for px in pixels.as_chunks_mut::<4>().0 {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            px[0] = (s >> 24) as u8;
            px[1] = (s >> 16) as u8;
            px[2] = (s >> 8) as u8;
            px[3] = 255;
        }
        create_bgra_texture(d3d11, w, h, &pixels, "noisy")
    }

    #[test]
    fn gpu_end_to_end_fast_path_audio_remix_shrink_cache_and_hdr_shader() {
        let _com = WinRtGuard::init_mta();
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };

        // 1. Verify HDR P010 -> SDR BGRA HLSL tone-map shader compiles & executes cleanly on GPU.
        let tm = hdr_tonemap::HdrP010ToneMapper::new(&d3d11, 1280, 720, 640, 360)
            .expect("HdrP010ToneMapper HLSL compile & create");
        let _sdr_bgra = tm.tonemap_to_bgra(&d3d11);

        // 2. Synthesize a high-bitrate (~25 Mbps, 2.5s ≈ 6.5 MB) 1080p60 H.264 clip with 2 audio tracks.
        let dir = std::env::temp_dir().join(format!("wisp-export-e2e-{}", std::process::id()));
        let cache_dir = dir.join("cache");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_single = dir.join("single_track_big.mp4");
        let src_dual = dir.join("dual_track_under.mp4");

        let w = 1920_u32;
        let h = 1080_u32;
        let fps = 60_u32;
        let settings = ReplaySettings {
            codec: VideoCodec::H264,
            fps,
            bitrate_mbps: 30,
            smart_bitrate: false,
            rate_control: replay_core::RateControlMode::Cbr,
            ..Default::default()
        };
        let Ok(mut enc) = HardwareVideoEncoder::new(&d3d11, w, h, true, &settings) else {
            return;
        };
        let mut conv = if enc.accepts_bgra_directly() {
            None
        } else {
            Some(GpuColorConverter::new(&d3d11, w, h, fps).expect("GpuColorConverter"))
        };
        let frame_hns = HNS_PER_SECOND / i64::from(fps);
        let mut v_pkts = Vec::new();
        // 150 noisy frames @ 30 Mbps CBR -> ~9.3 MB (over 5 MB cap, under 10 MB cap!).
        for i in 0..150_u32 {
            let tex = make_noisy_bgra_frame(&d3d11, w, h, i + 1);
            let sub = if let Some(ref mut c) = conv {
                c.convert_bgra_to_nv12(&tex).expect("nv12")
            } else {
                tex
            };
            enc.submit_texture(
                &sub,
                QpcTimestamp::from_hns(i64::from(i) * frame_hns),
                frame_hns,
            )
            .expect("submit");
            enc.drain_packets(&mut v_pkts).expect("drain");
        }
        let avc = enc.finish(&mut v_pkts).expect("finish");

        // Encode 2.5 seconds of 48 kHz stereo PCM audio into AAC.
        let mut a_enc = NativeAacEncoder::new(48_000, 2, 192).expect("NativeAacEncoder");
        let pcm_2s5 = vec![0_u8; 48_000 * 5 / 2 * 4];
        let mut a_pkts = Vec::new();
        a_enc
            .encode_pcm(&pcm_2s5, QpcTimestamp::from_hns(0), 25_000_000, &mut a_pkts)
            .expect("encode_pcm");
        a_enc.finish(&mut a_pkts).expect("aac finish");
        let acfg = a_enc.codec_config();

        write_av_mp4_tracks_file(
            &src_single,
            &avc,
            &v_pkts,
            &[NamedAudioTrackInput {
                label: "SoundHandler",
                config: &acfg,
                packets: &a_pkts,
            }],
        )
        .expect("write single track");

        write_av_mp4_tracks_file(
            &src_dual,
            &avc,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "SystemSound",
                    config: &acfg,
                    packets: &a_pkts,
                },
                NamedAudioTrackInput {
                    label: "Microphone",
                    config: &acfg,
                    packets: &a_pkts,
                },
            ],
        )
        .expect("write dual track");

        let pct = AtomicU32::new(0);
        let cancel = AtomicBool::new(false);

        // A. Single-track under 25 MB -> Instant DirectSource fast path!
        let fast = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_single.clone(),
                range_secs: None,
                max_mb: 25,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("fast path");
        assert_eq!(fast.path_kind, DiscordSharePathKind::DirectSource);
        assert_eq!(fast.output_path, src_single);

        // A2 (H5). Trimming just 100 ms off the end (`[0.0, 2.4]` on 2.5 s) MUST NOT hit DirectSource
        //          and MUST exclude the final 100 ms!
        let tail_cut = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_single.clone(),
                range_secs: Some((0.0, 2.4)),
                max_mb: 25,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("100ms tail trim");
        assert_ne!(
            tail_cut.path_kind,
            DiscordSharePathKind::DirectSource,
            "selecting [0.0, 2.4] on 2.5s clip must never return full DirectSource"
        );
        let tail_cut_info = probe_mp4_info(&tail_cut.output_path).expect("probe tail cut");
        assert!(
            tail_cut_info.duration_secs <= 2.402,
            "excluded ending must not be included (got {:.4}s)",
            tail_cut_info.duration_secs
        );

        // A3 (H5). Off-keyframe strict COPY CUT (`[0.75, 2.35]` with IDR at 0.0s, `allow_keyframe_snap=false`)
        //          MUST use exact-range hardware export rather than leaking earlier 0.0..0.75s footage!
        let exact_cut = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_single.clone(),
                range_secs: Some((0.75, 2.35)),
                max_mb: 25,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("strict off-keyframe cut");
        assert_eq!(exact_cut.path_kind, DiscordSharePathKind::HardwareShrink);
        let exact_cut_info = probe_mp4_info(&exact_cut.output_path).expect("probe exact cut");
        assert!(
            exact_cut_info.duration_secs >= 1.45 && exact_cut_info.duration_secs <= 1.75,
            "strict COPY CUT must produce ~1.60s without earlier GOP footage (got {:.3}s)",
            exact_cut_info.duration_secs
        );

        // B. Dual-track under 25 MB -> LosslessVideoAudioRemix (1 mixed stereo track, 0 video re-encode!).
        let remixed = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_dual.clone(),
                range_secs: None,
                max_mb: 25,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("dual-track remix");
        assert_eq!(
            remixed.path_kind,
            DiscordSharePathKind::LosslessVideoAudioRemix
        );
        let remixed_info = probe_mp4_info(&remixed.output_path).expect("probe remixed");
        assert_eq!(remixed_info.audio_tracks.len(), 1);

        // B2. Off-keyframe dual-track trim (`allow_keyframe_snap: true`, start = 0.75s, preceding IDR at 0.0s)
        //     must align remixed audio duration to the keyframe-snapped video span (0-ms A/V sync!).
        let remixed_trim = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_dual.clone(),
                range_secs: Some((0.75, 2.35)),
                max_mb: 25,
                keep_original_codec: false,
                allow_keyframe_snap: true,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("off-keyframe dual-track trim remix");
        assert_eq!(
            remixed_trim.path_kind,
            DiscordSharePathKind::LosslessVideoAudioRemix
        );
        let rt_info = probe_mp4_info(&remixed_trim.output_path).expect("probe remixed trim");
        assert_eq!(rt_info.audio_tracks.len(), 1);
        let av_dur_diff = (rt_info.duration_secs - rt_info.audio_tracks[0].duration_secs).abs();
        assert!(
            av_dur_diff < 0.08,
            "off-keyframe dual-track remix audio/video desync: video={:.3}s audio={:.3}s",
            rt_info.duration_secs,
            rt_info.audio_tracks[0].duration_secs
        );

        // C. Over-cap clip (> 5 MB) with max_mb = 5 -> HardwareShrink strictly <= hard_cap_bytes(5)!
        let shrunk = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_single.clone(),
                range_secs: None,
                max_mb: 5,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("hardware shrink under 5 MB");
        assert_eq!(shrunk.path_kind, DiscordSharePathKind::HardwareShrink);
        assert!(
            shrunk.output_bytes <= discord_hard_cap_bytes(5),
            "shrunk {} > hard cap {}",
            shrunk.output_bytes,
            discord_hard_cap_bytes(5)
        );
        let shrunk_info = probe_mp4_info(&shrunk.output_path).expect("probe shrunk");
        assert!(shrunk_info.is_h264());
        assert_eq!(shrunk_info.audio_tracks.len(), 1);

        // D. Re-running identical shrink hits warm cache instantly!
        let cached = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_single.clone(),
                range_secs: None,
                max_mb: 5,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("cache hit");
        assert_eq!(cached.path_kind, DiscordSharePathKind::CacheHit);
        assert_eq!(cached.output_path, shrunk.output_path);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_export_range_never_panics_on_ulp_rounding_or_nan() {
        // Test IEEE-754 ULP edge cases where `(d - 0.1) + 0.1 > d` (which panicked `f64::clamp`).
        for i in 1..=20_000_u32 {
            let d = f64::from(i) * 0.031_337 + 0.1;
            let (s0, e0, _) = sanitize_export_range(Some((d - 0.1, d)), d).expect("valid near-end");
            assert!(s0.is_finite() && e0.is_finite());
            assert!(s0 >= 0.0 && e0 <= d + 1e-12 && e0 >= s0);
        }
        // H5: `[0.0, 9.9]` on a 10 s clip MUST be treated as trimmed (never untrimmed DirectSource).
        let (_, _, trimmed_100ms) =
            sanitize_export_range(Some((0.0, 9.9)), 10.0).expect("valid 9.9s cut");
        assert!(trimmed_100ms, "0.1s exclusion must be treated as trimmed");
        let (_, _, full_untrimmed) =
            sanitize_export_range(Some((0.0, 10.0)), 10.0).expect("valid full range");
        assert!(!full_untrimmed);

        assert!(sanitize_export_range(Some((f64::NAN, 5.0)), 10.0).is_err());
        assert!(sanitize_export_range(Some((0.0, f64::INFINITY)), 10.0).is_err());
        assert!(sanitize_export_range(Some((8.0, 4.0)), 10.0).is_err());
    }

    #[test]
    fn strict_audio_boundaries_aligned_uses_one_sided_packet_spill_and_slice_bounds() {
        let probe = replay_mux::Mp4ProbeInfo {
            file_size_bytes: 1_000_000,
            duration_secs: 10.0,
            video_fourcc: *b"avc1",
            width: 1920,
            height: 1080,
            fps: 60.0,
            bit_depth: 8,
            color_transfer: Some(1),
            is_hdr_transfer: false,
            video_payload_bytes: 900_000,
            video_bitrate_bps: 720_000,
            video_sample_count: 600,
            has_ctts: false,
            has_elst: false,
            is_fragmented: false,
            audio_tracks: vec![replay_mux::Mp4AudioTrackInfo {
                index: 0,
                label: "SystemSound".into(),
                sample_rate: 48_000,
                channels: 2,
                bitrate_bps: 192_000,
                payload_bytes: 240_000,
                sample_count: 469,
                duration_secs: 469.0 * 1024.0 / 48_000.0,
                tkhd_flags: 0x03,
                alternate_group: 0,
            }],
        };

        // `[0.0, 1.9]` (91,200 = 89*1024 + 64, 1.33 ms past packet edge) keeps packet 89 and
        // leaks 960 samples (20.0 ms) -> MUST reject!
        assert!(!strict_audio_boundaries_aligned(&probe, 0.0, 1.9, 0.0, 1.9));
        // `[0.0, 9.9]` (464*1024 + 64) leaks 20.0 ms -> MUST reject!
        assert!(!strict_audio_boundaries_aligned(&probe, 0.0, 9.9, 0.0, 9.9));
        // `[0.0, 1.898167]` where lossless video trimmer slices at `est.actual_end_secs = 1.900`:
        // OUT is on the safe side of packet 89, yet `slice_end = 1.900` crosses packet 89 and
        // leaks 1,048 samples (21.8 ms) -> MUST reject!
        assert!(!strict_audio_boundaries_aligned(
            &probe, 0.0, 1.898167, 0.0, 1.900
        ));
        // Safe side of OUT: 0.5 ms before packet 89 edge (`91,112 <= 91,136`) with matching slice.
        assert!(strict_audio_boundaries_aligned(
            &probe, 0.0, 1.898167, 0.0, 1.898167
        ));
        // Unsafe side of IN: 0.767s (`36,816 = 35*1024 + 976`, 1.0 ms BEFORE packet 36 edge) keeps
        // packet 35 and leaks 976 samples (20.3 ms) before IN -> MUST reject!
        assert!(!strict_audio_boundaries_aligned(
            &probe, 0.767, 1.898667, 0.767, 1.898667
        ));
        // Safe side of IN: 0.769s (`36,912 = 36*1024 + 48`, 1.0 ms AFTER packet 36 edge) leaks
        // only 1.0 ms <= 2.0 ms -> allowed!
        assert!(strict_audio_boundaries_aligned(
            &probe, 0.769, 1.898667, 0.769, 1.898667
        ));
        // Exact packet edges at both IN (36*1024) and OUT (89*1024) -> allowed!
        assert!(strict_audio_boundaries_aligned(
            &probe,
            36.0 * 1024.0 / 48_000.0,
            89.0 * 1024.0 / 48_000.0,
            36.0 * 1024.0 / 48_000.0,
            89.0 * 1024.0 / 48_000.0,
        ));
    }

    #[test]
    fn cancelable_export_lock_returns_immediately_when_cancelled() {
        let _held = lock_hardware_export_session_cancelable(&AtomicBool::new(false))
            .expect("acquire export lock");
        let cancel = AtomicBool::new(true);
        let err = lock_hardware_export_session_cancelable(&cancel).unwrap_err();
        assert_eq!(err, "Export cancelled.");
    }

    fn make_solid_bgra_frame(
        d3d11: &D3d11Context,
        w: u32,
        h: u32,
        bgra: [u8; 4],
    ) -> ID3D11Texture2D {
        let mut pixels = vec![0_u8; (w * h * 4) as usize];
        for px in pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&bgra);
        }
        create_bgra_texture(d3d11, w, h, &pixels, "solid")
    }

    /// Decode every video frame of `mp4_path` via Media Foundation (`RGB32`/`ARGB32`) and return
    /// `(timestamp_secs, center_pixel_bgr)` for each frame.
    fn decode_video_center_bgr_frames(mp4_path: &std::path::Path) -> Vec<(f64, [u8; 3])> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Media::MediaFoundation::{
            IMFAttributes, IMFSourceReader, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
            MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ALL_STREAMS,
            MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
            MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION, MFCreateAttributes, MFCreateMediaType,
            MFCreateSourceReaderFromURL, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown,
            MFStartup, MFVideoFormat_ARGB32, MFVideoFormat_RGB32,
        };
        use windows_core::PCWSTR;

        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.expect("MFStartup(decode_video)");
        let wide: Vec<u16> = OsStr::new(mp4_path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut attrs_opt: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attrs_opt, 1) }.expect("MFCreateAttributes");
        let attrs = attrs_opt.unwrap();
        unsafe {
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        }
        let reader: IMFSourceReader =
            unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs) }
                .expect("MFCreateSourceReaderFromURL(decode_video)");
        let vid_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        unsafe {
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
            let mt = MFCreateMediaType().unwrap();
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            if mt
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_ARGB32)
                .and_then(|()| reader.SetCurrentMediaType(vid_idx, None, &mt))
                .is_err()
            {
                mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).unwrap();
                reader.SetCurrentMediaType(vid_idx, None, &mt).unwrap();
            }
            reader.SetStreamSelection(vid_idx, true).unwrap();
        }
        let cur_mt = unsafe { reader.GetCurrentMediaType(vid_idx) }.unwrap();
        let packed = unsafe { cur_mt.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap();
        let w = (packed >> 32) as usize;
        let h = (packed & 0xFFFF_FFFF) as usize;
        let stride = unsafe { cur_mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|u| (u as i32).unsigned_abs() as usize)
            .unwrap_or(w * 4)
            .max(w * 4);

        let mut out = Vec::new();
        loop {
            let mut flags = 0_u32;
            let mut ts_hns = 0_i64;
            let mut sample_opt = None;
            unsafe {
                reader
                    .ReadSample(
                        vid_idx,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut ts_hns),
                        Some(&mut sample_opt),
                    )
                    .expect("ReadSample(decode_video)");
            }
            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
            let Some(sample) = sample_opt else {
                continue;
            };
            let buf = unsafe { sample.ConvertToContiguousBuffer() }.unwrap();
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0_u32;
            unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }.unwrap();
            let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            let cy = h / 2;
            let cx = w / 2;
            let off = cy * stride + cx * 4;
            if off + 3 <= bytes.len() {
                out.push((
                    ts_hns as f64 / HNS_PER_SECOND as f64,
                    [bytes[off], bytes[off + 1], bytes[off + 2]],
                ));
            }
            unsafe {
                let _ = buf.Unlock();
            }
        }
        drop(reader);
        unsafe {
            let _ = MFShutdown();
        }
        out
    }

    /// Decode the first audio track of `mp4_path` to 48 kHz stereo PCM and return the timestamp
    /// (in seconds) of the first 10 ms window whose RMS amplitude exceeds `rms_threshold`.
    fn find_first_audio_impulse_secs(
        mp4_path: &std::path::Path,
        rms_threshold: f32,
    ) -> Option<f64> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Media::MediaFoundation::{
            IMFSourceReader, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
            MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
            MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ALL_STREAMS,
            MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
            MFAudioFormat_PCM, MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Audio,
            MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
        };
        use windows_core::PCWSTR;

        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.expect("MFStartup(decode_audio)");
        let wide: Vec<u16> = OsStr::new(mp4_path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let reader: IMFSourceReader =
            unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None) }
                .expect("MFCreateSourceReaderFromURL(decode_audio)");
        let aud_idx = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        unsafe {
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
            let mt = MFCreateMediaType().unwrap();
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
            mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).unwrap();
            mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).unwrap();
            mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)
                .unwrap();
            mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
            mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4).unwrap();
            mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48_000 * 4)
                .unwrap();
            reader.SetCurrentMediaType(aud_idx, None, &mt).unwrap();
            reader.SetStreamSelection(aud_idx, true).unwrap();
        }

        let mut samples_l: Vec<f32> = Vec::new();
        loop {
            let mut flags = 0_u32;
            let mut ts_hns = 0_i64;
            let mut sample_opt = None;
            unsafe {
                reader
                    .ReadSample(
                        aud_idx,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut ts_hns),
                        Some(&mut sample_opt),
                    )
                    .expect("ReadSample(decode_audio)");
            }
            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
            let Some(sample) = sample_opt else {
                continue;
            };
            let buf = unsafe { sample.ConvertToContiguousBuffer() }.unwrap();
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0_u32;
            unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }.unwrap();
            let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            for frame in bytes.as_chunks::<4>().0 {
                let l = i16::from_le_bytes([frame[0], frame[1]]) as f32 / 32768.0;
                samples_l.push(l);
            }
            unsafe {
                let _ = buf.Unlock();
            }
        }
        drop(reader);
        unsafe {
            let _ = MFShutdown();
        }

        let win = 480_usize; // 10 ms @ 48 kHz
        for (chunk_idx, chunk) in samples_l.chunks_exact(win).enumerate() {
            let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / win as f32).sqrt();
            if rms >= rms_threshold {
                return Some((chunk_idx * win) as f64 / 48_000.0);
            }
        }
        None
    }

    #[test]
    #[ignore = "requires GPU and hardware Media Foundation H.264 MFT"]
    fn mf_same_resolution_tracked_pool_preserves_decoded_frame_ids_and_order() {
        use replay_encode::{EncodeRateControlOverride, MfHardwareVideoEncoder};
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

        let _com = WinRtGuard::init_mta();
        let d3d11 = D3d11Context::new_for_monitor(None).expect("D3d11Context");
        let w = 640_u32;
        let h = 360_u32;
        let fps = 30_u32;
        let settings = ReplaySettings {
            codec: VideoCodec::H264,
            fps,
            bitrate_mbps: 4,
            hdr_10bit: false,
            smart_bitrate: false,
            ..Default::default()
        };
        let rc = EncodeRateControlOverride {
            avg_bitrate_bps: 3_000_000,
            max_bitrate_bps: 3_000_000,
            vbv_buffer_bps: 1_500_000,
            gop_frames: 30,
            strict_cbr: true,
            offline_quality: true,
        };
        let mut mf_enc =
            MfHardwareVideoEncoder::new_with_rate_control(&d3d11, w, h, &settings, Some(rc))
                .expect("MfHardwareVideoEncoder");

        // Intentionally reuse a SINGLE caller NV12 texture across all 16 frames to prove that
        // `MfHardwareVideoEncoder`'s internal `IMFTrackedSample` pool prevents any overwrite race!
        let mut conv = GpuColorConverter::new(&d3d11, w, h, fps).expect("GpuColorConverter");
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut single_slot_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&desc, None, Some(&mut single_slot_opt))
                .expect("CreateTexture2D(single NV12)");
        }
        let single_nv12 = single_slot_opt.expect("single nv12");

        // Assign each frame `0..16` a distinct, high-separation solid BGR color identifier.
        let expected_bgr: Vec<[u8; 3]> = (0..16_u32)
            .map(|i| {
                [
                    (20 + i * 14) as u8,
                    (235 - i * 13) as u8,
                    if i % 2 == 0 { 40 } else { 215 },
                ]
            })
            .collect();

        let frame_hns = HNS_PER_SECOND / i64::from(fps);
        let mut pkts = Vec::new();
        for (i, &bgr) in expected_bgr.iter().enumerate() {
            let bgra = make_solid_bgra_frame(&d3d11, w, h, [bgr[0], bgr[1], bgr[2], 255]);
            let nv12_src = conv.convert_bgra_to_nv12(&bgra).expect("convert");
            unsafe {
                d3d11
                    .immediate_context()
                    .CopyResource(&single_nv12, &nv12_src);
            }
            mf_enc
                .submit_texture(
                    &single_nv12,
                    QpcTimestamp::from_hns(i as i64 * frame_hns),
                    frame_hns,
                )
                .expect("mf submit");
            mf_enc.drain_packets(&mut pkts).expect("mf drain");
        }
        let avc = mf_enc.finish(&mut pkts).expect("mf finish");
        assert_eq!(pkts.len(), expected_bgr.len());

        // Verify zero B-frame reordering: every output packet PTS is monotonically non-decreasing.
        let mut prev_pts = i64::MIN;
        for pkt in &pkts {
            let p = pkt.pts_hns.as_hns();
            assert!(
                p >= prev_pts,
                "MF encoder emitted out-of-order PTS ({p} < {prev_pts})"
            );
            prev_pts = p;
        }

        // Mux & decode EVERY frame back to pixels and verify exact decoded frame identity/order!
        let dir = std::env::temp_dir().join(format!("wisp-mf-frameid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mp4_path = dir.join("frame_ids.mp4");
        replay_mux::write_encoded_video_with_prepared_audio_mp4_file(
            &mp4_path,
            &replay_core::VideoCodecConfig::Avc(avc),
            &pkts,
            &[],
        )
        .expect("mux frame_ids");

        let decoded = decode_video_center_bgr_frames(&mp4_path);
        assert_eq!(
            decoded.len(),
            expected_bgr.len(),
            "decoded frame count must match submitted frames"
        );
        for (i, ((_, got), &want)) in decoded.iter().zip(expected_bgr.iter()).enumerate() {
            let err_b = (i32::from(got[0]) - i32::from(want[0])).abs();
            let err_g = (i32::from(got[1]) - i32::from(want[1])).abs();
            let err_r = (i32::from(got[2]) - i32::from(want[2])).abs();
            assert!(
                err_b <= 32 && err_g <= 32 && err_r <= 32,
                "decoded frame {i} color mismatch (possible async MFT surface overwrite!): got={got:?} want={want:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vfr_flash_and_impulse_av_sync_preserved_on_hardware_trim_and_lossless_remix() {
        let _com = WinRtGuard::init_mta();
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("wisp-avsync-vfr-{}", std::process::id()));
        let cache_dir = dir.join("cache");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_vfr = dir.join("vfr_flash_impulse.mp4");

        let w = 640_u32;
        let h = 360_u32;
        let fps = 30_u32;
        let Some((mut enc, mut conv)) = open_test_h264_encoder_and_converter(&d3d11, w, h, fps)
        else {
            return;
        };

        // Irregular VFR timestamps with a 350 ms VFR gap from 0.70 s -> 1.05 s, and a bright
        // WHITE FLASH starting at EXACTLY t = 1.50 s while all prior frames are dark.
        let mut pts_list_secs: Vec<f64> = Vec::new();
        for i in 0..=14_u32 {
            pts_list_secs.push(f64::from(i) * 0.05); // 0.00 .. 0.70 s
        }
        // Intentional 350 ms VFR gap (`0.70 s` -> `1.05 s`)!
        let mut t = 1.05_f64;
        while t <= 2.501 {
            pts_list_secs.push(t);
            t += 1.0 / 30.0;
        }

        let dark_tex = make_solid_bgra_frame(&d3d11, w, h, [16, 16, 16, 255]);
        let flash_tex = make_solid_bgra_frame(&d3d11, w, h, [240, 240, 240, 255]);
        let dark_sub = if let Some(ref mut c) = conv {
            c.convert_bgra_to_nv12(&dark_tex).expect("dark nv12")
        } else {
            dark_tex
        };
        let flash_sub = if let Some(ref mut c) = conv {
            c.convert_bgra_to_nv12(&flash_tex).expect("flash nv12")
        } else {
            flash_tex
        };

        let mut v_pkts = Vec::new();
        for (idx, &pts_s) in pts_list_secs.iter().enumerate() {
            let pts_hns = (pts_s * HNS_PER_SECOND as f64).round() as i64;
            let dur_s = pts_list_secs
                .get(idx + 1)
                .map_or(1.0 / 30.0, |&next| (next - pts_s).max(1.0 / 60.0));
            let dur_hns = (dur_s * HNS_PER_SECOND as f64).round() as i64;
            let tex = if pts_s >= 1.495 {
                &flash_sub
            } else {
                &dark_sub
            };
            enc.submit_texture(tex, QpcTimestamp::from_hns(pts_hns), dur_hns)
                .expect("submit vfr");
            enc.drain_packets(&mut v_pkts).expect("drain vfr");
        }
        let avc = enc.finish(&mut v_pkts).expect("finish vfr");

        // Build dual audio tracks: Track 1 silent SystemSound, Track 2 Microphone with a loud
        // 1 kHz tone burst starting at EXACTLY t = 1.50 s (matching the white flash!).
        let total_audio_frames = 48_000 * 5 / 2; // 2.50 s
        let impulse_start_frame = (1.50 * 48_000.0) as usize;
        let silent_pcm = vec![0_u8; total_audio_frames * 4];
        let mut impulse_pcm = vec![0_u8; total_audio_frames * 4];
        for f in impulse_start_frame..total_audio_frames {
            let phase = (f as f32) * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0;
            let sample = (phase.sin() * 0.70 * 32767.0).round() as i16;
            let bytes = sample.to_le_bytes();
            let off = f * 4;
            impulse_pcm[off] = bytes[0];
            impulse_pcm[off + 1] = bytes[1];
            impulse_pcm[off + 2] = bytes[0];
            impulse_pcm[off + 3] = bytes[1];
        }

        let mut a_enc_silent = NativeAacEncoder::new(48_000, 2, 128).expect("aac silent");
        let mut a_pkts_silent = Vec::new();
        a_enc_silent
            .encode_pcm(
                &silent_pcm,
                QpcTimestamp::from_hns(0),
                25_000_000,
                &mut a_pkts_silent,
            )
            .unwrap();
        a_enc_silent.finish(&mut a_pkts_silent).unwrap();
        let acfg_s = a_enc_silent.codec_config();

        let mut a_enc_imp = NativeAacEncoder::new(48_000, 2, 128).expect("aac imp");
        let mut a_pkts_imp = Vec::new();
        a_enc_imp
            .encode_pcm(
                &impulse_pcm,
                QpcTimestamp::from_hns(0),
                25_000_000,
                &mut a_pkts_imp,
            )
            .unwrap();
        a_enc_imp.finish(&mut a_pkts_imp).unwrap();
        let acfg_i = a_enc_imp.codec_config();

        write_av_mp4_tracks_file(
            &src_vfr,
            &avc,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "SystemSound",
                    config: &acfg_s,
                    packets: &a_pkts_silent,
                },
                NamedAudioTrackInput {
                    label: "Microphone",
                    config: &acfg_i,
                    packets: &a_pkts_imp,
                },
            ],
        )
        .expect("write vfr flash/impulse clip");

        let pct = AtomicU32::new(0);
        let cancel = AtomicBool::new(false);

        // Case 1: Hardware exact trim starting INSIDE the 350 ms VFR gap (`start = 0.85 s`).
        // Both the white flash and 1 kHz audio tone burst MUST align at `1.50 - 0.85 = 0.65 s`!
        let hw_trim = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_vfr.clone(),
                range_secs: Some((0.85, 2.20)),
                max_mb: 10,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("hardware VFR gap trim");
        assert_eq!(hw_trim.path_kind, DiscordSharePathKind::HardwareShrink);
        let hw_frames = decode_video_center_bgr_frames(&hw_trim.output_path);
        let hw_flash_secs = hw_frames
            .iter()
            .find(|(_, bgr)| bgr[0] > 160 && bgr[1] > 160 && bgr[2] > 160)
            .map(|(t, _)| *t)
            .expect("white flash frame present in hardware VFR trim");
        let hw_impulse_secs = find_first_audio_impulse_secs(&hw_trim.output_path, 0.15)
            .expect("audio 1kHz impulse present in hardware VFR trim");
        assert!(
            (hw_flash_secs - 0.65).abs() < 0.08,
            "hardware VFR trim flash landed at {hw_flash_secs:.3}s (expected ~0.65s)"
        );
        assert!(
            (hw_flash_secs - hw_impulse_secs).abs() < 0.06,
            "hardware VFR trim A/V desync: flash={hw_flash_secs:.3}s impulse={hw_impulse_secs:.3}s"
        );

        // Case 2: Off-keyframe dual-track lossless remix (`start = 0.75 s`, `allow_keyframe_snap = true`,
        // snaps to IDR at `0.0 s`). Both flash & impulse MUST align at `1.50 s`!
        let remix = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_vfr.clone(),
                range_secs: Some((0.75, 2.35)),
                max_mb: 10,
                keep_original_codec: false,
                allow_keyframe_snap: true,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("off-keyframe dual-track lossless remix");
        assert_eq!(
            remix.path_kind,
            DiscordSharePathKind::LosslessVideoAudioRemix
        );
        let rx_frames = decode_video_center_bgr_frames(&remix.output_path);
        let rx_flash_secs = rx_frames
            .iter()
            .find(|(_, bgr)| bgr[0] > 160 && bgr[1] > 160 && bgr[2] > 160)
            .map(|(t, _)| *t)
            .expect("white flash present in lossless remix");
        let rx_impulse_secs = find_first_audio_impulse_secs(&remix.output_path, 0.15)
            .expect("audio 1kHz impulse present in lossless remix");
        assert!(
            (rx_flash_secs - 1.50).abs() < 0.08,
            "lossless remix flash landed at {rx_flash_secs:.3}s (expected ~1.50s)"
        );
        assert!(
            (rx_flash_secs - rx_impulse_secs).abs() < 0.06,
            "lossless remix A/V desync: flash={rx_flash_secs:.3}s impulse={rx_impulse_secs:.3}s"
        );

        // Case 3 (M1 VFR tail): Selection falling ENTIRELY inside the 350 ms VFR gap (`0.75..1.00s`)
        // must emit the held pre-roll frame cleanly instead of failing with "No video frames decoded"!
        let gap_only = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_vfr.clone(),
                range_secs: Some((0.75, 1.00)),
                max_mb: 10,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("VFR gap-only selection must succeed with held pre-roll frame");
        let gap_frames = decode_video_center_bgr_frames(&gap_only.output_path);
        assert!(
            !gap_frames.is_empty(),
            "VFR gap-only export must decode at least 1 held frame"
        );
        let gap_probe = probe_mp4_info(&gap_only.output_path).unwrap();
        assert!(
            gap_probe.duration_secs >= 0.23 && gap_probe.duration_secs <= 0.27,
            "VFR gap-only duration must cover ~0.25s (got {:.3}s)",
            gap_probe.duration_secs
        );

        // Case 4 (Multi-frame VFR cut ending inside gap): Selecting `[0.50, 1.00)` has frames at
        // 0.50..0.70 s followed by the 300 ms VFR gap until 1.05 s; the final frame MUST extend
        // through the full 500 ms selection (not truncate at ~243 ms!).
        let gap_tail = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_vfr.clone(),
                range_secs: Some((0.50, 1.00)),
                max_mb: 10,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("multi-frame VFR gap-ending cut must succeed");
        let gap_tail_probe = probe_mp4_info(&gap_tail.output_path).unwrap();
        assert!(
            gap_tail_probe.duration_secs >= 0.48 && gap_tail_probe.duration_secs <= 0.52,
            "multi-frame VFR cut ending inside gap lost trailing video coverage: {:.3}s (expected ~0.50s)",
            gap_tail_probe.duration_secs
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_copy_cut_excludes_out_boundary_and_excluded_edge_frames() {
        let _com = WinRtGuard::init_mta();
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };

        let dir = std::env::temp_dir().join(format!("wisp-boundary-cut-h5-{}", std::process::id()));
        let cache_dir = dir.join("cache");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("color_coded_boundaries.mp4");

        // 2.5 s @ 60 fps = 150 frames + 48 kHz stereo AAC audio:
        // - `[0.00 .. 0.75 s)` (frames 0..44): GREEN video + LOUD 1 kHz audio tone (`[0.00..0.742s]`)
        // - `[0.75 .. 2.40 s)` (frames 45..143): BLUE video + SILENCE (`[0.75..2.40s)`)
        // - `[2.40 .. 2.50 s)` (frames 144..149): RED video (starting at exact 2.400s!) + LOUD 1 kHz audio tone (`[2.402..2.50s]`)
        let w = 640_u32;
        let h = 360_u32;
        let fps = 60_u32;
        let Some((mut enc, mut conv)) = open_test_h264_encoder_and_converter(&d3d11, w, h, fps)
        else {
            return;
        };
        let green = make_solid_bgra_frame(&d3d11, w, h, [20, 220, 20, 255]);
        let blue = make_solid_bgra_frame(&d3d11, w, h, [220, 40, 20, 255]);
        let red = make_solid_bgra_frame(&d3d11, w, h, [20, 20, 230, 255]);
        let green_sub = if let Some(ref mut c) = conv {
            c.convert_bgra_to_nv12(&green).unwrap()
        } else {
            green
        };
        let blue_sub = if let Some(ref mut c) = conv {
            c.convert_bgra_to_nv12(&blue).unwrap()
        } else {
            blue
        };
        let red_sub = if let Some(ref mut c) = conv {
            c.convert_bgra_to_nv12(&red).unwrap()
        } else {
            red
        };

        let frame_hns = HNS_PER_SECOND / i64::from(fps);
        let mut v_pkts = Vec::new();
        for i in 0..150_u32 {
            let sub = if i < 45 {
                &green_sub
            } else if i < 144 {
                &blue_sub
            } else {
                &red_sub
            };
            enc.submit_texture(
                sub,
                QpcTimestamp::from_hns(i64::from(i) * frame_hns),
                frame_hns,
            )
            .unwrap();
            enc.drain_packets(&mut v_pkts).unwrap();
        }
        let avc = enc.finish(&mut v_pkts).unwrap();

        // Synthesize priming-aligned 48 kHz stereo AAC audio with loud 1 kHz tones ONLY inside
        // the excluded lead-in (`[0.00..0.735s]`) and excluded tail (`[2.404..2.50s]`), leaving
        // `[0.75..2.40s)` completely silent. (`rusty_aac` adds 1024 internal priming samples, so
        // `drop_priming_frames = 1` aligns `src_path`'s decoded waveform accurately to clip PTS.)
        let total_af = 48_000 * 5 / 2;
        let encode_edge_tone = |tone_ranges: &[(usize, usize)], label: &str| {
            let mut buf = vec![0.0_f32; total_af * 2];
            for &(start, end) in tone_ranges {
                for f in start..end {
                    let phase = (f as f32) * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0;
                    let s = phase.sin() * 0.70;
                    let off = f * 2;
                    buf[off] = s;
                    buf[off + 1] = s;
                }
            }
            crate::audio::encode_interleaved_f32_to_aac(&buf, 48_000, 2, 128, 1)
                .unwrap_or_else(|e| panic!("encode {label}: {e}"))
        };
        let lead_end = (0.735 * 48_000.0) as usize;
        let tail_start = (2.404 * 48_000.0) as usize;
        let prepared_edge_audio = encode_edge_tone(
            &[(0, lead_end), (tail_start, total_af)],
            "priming-aligned edge audio",
        );

        replay_mux::write_encoded_video_with_prepared_audio_mp4_file(
            &src_path,
            &replay_core::VideoCodecConfig::Avc(avc),
            &v_pkts,
            &[prepared_edge_audio],
        )
        .unwrap();

        let pct = AtomicU32::new(0);
        let cancel = AtomicBool::new(false);

        // 1. Strict tail cut `[0.0, 2.4]`: Frame 144 starting at 2.400 s (RED) AND the excluded
        //    tail audio starting at 2.402 s MUST BOTH be excluded (zero video re-encode!).
        let cut_tail = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_path.clone(),
                range_secs: Some((0.0, 2.4)),
                max_mb: 10,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("strict [0.0, 2.4] cut");
        assert_eq!(
            cut_tail.path_kind,
            DiscordSharePathKind::LosslessVideoAudioRemix
        );
        let tail_probe = probe_mp4_info(&cut_tail.output_path).unwrap();
        assert!(
            tail_probe.duration_secs <= 2.402,
            "[0.0, 2.4] cut video leaked past OUT boundary: {:.4}s",
            tail_probe.duration_secs
        );
        let tail_frames = decode_video_center_bgr_frames(&cut_tail.output_path);
        assert!(!tail_frames.is_empty());
        for (idx, (t, bgr)) in tail_frames.iter().enumerate() {
            assert!(
                !(bgr[2] > 150 && bgr[0] < 80 && bgr[1] < 80),
                "excluded RED tail frame leaked into [0.0, 2.4] cut at frame {idx} (t={t:.3}s, bgr={bgr:?})"
            );
        }

        // 2. Strict off-keyframe hardware cut `[0.75, 2.40]`: BOTH GREEN lead-in & RED tail video
        //    AND BOTH excluded lead-in & excluded tail audio tones MUST be completely absent!
        let cut_mid = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_path.clone(),
                range_secs: Some((0.75, 2.40)),
                max_mb: 10,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("strict [0.75, 2.40] cut");
        assert_eq!(cut_mid.path_kind, DiscordSharePathKind::HardwareShrink);
        let mid_probe = probe_mp4_info(&cut_mid.output_path).unwrap();
        assert!(
            mid_probe.duration_secs <= 1.66,
            "[0.75, 2.40] hardware cut exceeded 1.65s: {:.4}s",
            mid_probe.duration_secs
        );
        let mid_frames = decode_video_center_bgr_frames(&cut_mid.output_path);
        assert!(!mid_frames.is_empty());
        for (idx, (t, bgr)) in mid_frames.iter().enumerate() {
            assert!(
                !(bgr[1] > 150 && bgr[0] < 80 && bgr[2] < 80),
                "excluded GREEN lead-in frame leaked into [0.75, 2.40] cut at frame {idx} (t={t:.3}s, bgr={bgr:?})"
            );
            assert!(
                !(bgr[2] > 150 && bgr[0] < 80 && bgr[1] < 80),
                "excluded RED tail frame leaked into [0.75, 2.40] cut at frame {idx} (t={t:.3}s, bgr={bgr:?})"
            );
        }
        let leaked_audio = find_first_audio_impulse_secs(&cut_mid.output_path, 0.08);
        assert!(
            leaked_audio.is_none(),
            "excluded edge audio tone leaked into strict [0.75, 2.40] cut at t={leaked_audio:?}s"
        );

        // 3. One-sided AAC packet-boundary regression cases:
        //    Build a second 2.5 s 60 fps clip whose audio is SILENT inside `[0.767 .. 1.898167)`
        //    and carries LOUD 1 kHz tones inside `[0.000 .. 0.766]` (right up to 1 ms before
        //    0.767 s!) and `[1.901 .. 2.500]` (right past 1.900 s!).
        //    - `[0.0, 1.9]`: 1.9 * 48,000 = 91,200 = 89*1024 + 64 (1.33 ms past packet 89 edge).
        //      Lossless trim would keep all of packet 89 up to 1.920 s, leaking 20.0 ms of tail!
        //    - `[0.0, 1.898167]`: OUT is 0.5 ms BEFORE packet 89 edge (91,112 <= 91,136), but the
        //      lossless video trimmer slices at frame 113's end (`est.actual_end_secs = 1.900`),
        //      which crosses packet 89 and would leak 21.8 ms!
        //    - `[0.767, 1.898667]`: Hardware cut with IN = 0.767 (36,816 = 35*1024 + 976, 1.0 ms
        //      BEFORE packet 36 edge); lossless audio copy would keep packet 35 and leak 20.3 ms
        //      of excluded lead-in tone at IN!
        let src_edge2 = dir.join("one_sided_aac_edges.mp4");
        let lead2_end = (0.766 * 48_000.0) as usize;
        let tail2_start = (1.901 * 48_000.0) as usize;
        let prepared_edge2 = encode_edge_tone(
            &[(0, lead2_end), (tail2_start, total_af)],
            "one-sided edge audio",
        );
        // Re-mux reusing the exact same 2.5 s 60 fps H.264 video packets from `src_path`.
        replay_mux::remux_mp4_with_audio(&src_path, &src_edge2, 0.0, 2.5, &[prepared_edge2])
            .expect("write one_sided_aac_edges.mp4");

        // 3a. `[0.0, 1.9]`: must sample-accurately slice audio so zero tone leaks at tail.
        let cut_190 = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_edge2.clone(),
                range_secs: Some((0.0, 1.9)),
                max_mb: 10,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("strict [0.0, 1.9] cut");
        assert_eq!(
            cut_190.path_kind,
            DiscordSharePathKind::LosslessVideoAudioRemix
        );
        // Check tail [1.80..end] for any leaked tone (lead-in [0.0..0.766] is inside this cut!).
        let tail_190_probe = probe_mp4_info(&cut_190.output_path).unwrap();
        assert!(
            tail_190_probe.duration_secs <= 1.905,
            "[0.0, 1.9] cut leaked past 1.900s: {:.4}s",
            tail_190_probe.duration_secs
        );

        // 3b. `[0.0, 1.898167]`: `est.actual_end_secs = 1.900` crosses packet 89, so must NOT use
        //     lossless trim and must keep tail strictly <= 1.902s (not 1.920s!).
        let cut_1898 = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_edge2.clone(),
                range_secs: Some((0.0, 1.898167)),
                max_mb: 10,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("strict [0.0, 1.898167] cut");
        assert_eq!(
            cut_1898.path_kind,
            DiscordSharePathKind::LosslessVideoAudioRemix
        );
        let tail_1898_probe = probe_mp4_info(&cut_1898.output_path).unwrap();
        assert!(
            tail_1898_probe.duration_secs <= 1.902,
            "[0.0, 1.898167] cut leaked past OUT via video-snapped AAC packet: {:.4}s",
            tail_1898_probe.duration_secs
        );

        // 3c. `[0.767, 1.898667]`: Hardware cut with IN 1 ms before packet 36 edge -> ZERO
        //     lead-in or tail tone may leak anywhere in the output!
        let cut_in_edge = copy_clip_for_discord(
            DiscordShareOptions {
                clip_path: src_edge2.clone(),
                range_secs: Some((0.767, 1.898667)),
                max_mb: 10,
                keep_original_codec: false,
                allow_keyframe_snap: false,
                audio_plan: AudioExportPlan::Auto,
                copy_to_clipboard: false,
                cache_dir: Some(cache_dir.clone()),
                cache_key_salt: None,
            },
            &pct,
            &cancel,
        )
        .expect("strict [0.767, 1.898667] hardware cut");
        assert_eq!(cut_in_edge.path_kind, DiscordSharePathKind::HardwareShrink);
        let leaked_in_edge = find_first_audio_impulse_secs(&cut_in_edge.output_path, 0.08);
        assert!(
            leaked_in_edge.is_none(),
            "excluded tone leaked into strict [0.767, 1.898667] cut at t={leaked_in_edge:?}s"
        );

        // 3d. `[0.768, 1.9]` and `[0.768, 1.898167]`: Both IN (exact packet 36 edge) and OUT
        //     inside silent `[0.767..1.901)` -> verify ZERO tail tone leaks in decoded PCM!
        for (label, end_s) in [
            ("[0.768, 1.9]", 1.9_f64),
            ("[0.768, 1.898167]", 1.898167_f64),
        ] {
            let cut_tail_check = copy_clip_for_discord(
                DiscordShareOptions {
                    clip_path: src_edge2.clone(),
                    range_secs: Some((0.768, end_s)),
                    max_mb: 10,
                    keep_original_codec: false,
                    allow_keyframe_snap: false,
                    audio_plan: AudioExportPlan::Auto,
                    copy_to_clipboard: false,
                    cache_dir: Some(cache_dir.clone()),
                    cache_key_salt: None,
                },
                &pct,
                &cancel,
            )
            .unwrap_or_else(|e| panic!("strict {label} cut failed: {e}"));
            let leaked_tail = find_first_audio_impulse_secs(&cut_tail_check.output_path, 0.08);
            assert!(
                leaked_tail.is_none(),
                "excluded tail tone leaked into strict {label} cut at t={leaked_tail:?}s"
            );
        }

        // Also test `[0.0, 1.9]` and `[0.0, 1.898167]` with silence before 1.901 s and tone ONLY
        // at `[1.901 .. 2.500]` so lossless-video + remixed-audio path is directly verified for
        // zero decoded tail tone!
        let src_tail_only = dir.join("tail_only_190.mp4");
        let prepared_tail_only = encode_edge_tone(&[(tail2_start, total_af)], "tail-only audio");
        replay_mux::remux_mp4_with_audio(
            &src_path,
            &src_tail_only,
            0.0,
            2.5,
            &[prepared_tail_only],
        )
        .expect("write tail_only_190.mp4");
        for (label, end_s) in [("[0.0, 1.9]", 1.9_f64), ("[0.0, 1.898167]", 1.898167_f64)] {
            let cut = copy_clip_for_discord(
                DiscordShareOptions {
                    clip_path: src_tail_only.clone(),
                    range_secs: Some((0.0, end_s)),
                    max_mb: 10,
                    keep_original_codec: false,
                    allow_keyframe_snap: false,
                    audio_plan: AudioExportPlan::Auto,
                    copy_to_clipboard: false,
                    cache_dir: Some(cache_dir.clone()),
                    cache_key_salt: None,
                },
                &pct,
                &cancel,
            )
            .unwrap_or_else(|e| panic!("strict {label} tail-only cut failed: {e}"));
            assert_eq!(
                cut.path_kind,
                DiscordSharePathKind::LosslessVideoAudioRemix,
                "{label} must keep lossless video while sample-accurately slicing audio"
            );
            let leaked = find_first_audio_impulse_secs(&cut.output_path, 0.08);
            assert!(
                leaked.is_none(),
                "excluded tail tone leaked into strict {label} cut at t={leaked:?}s"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
