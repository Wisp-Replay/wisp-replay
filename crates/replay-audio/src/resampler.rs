//! Stateful continuous stereo audio resampler and QPC-grid 10 ms stem aligner (`P3-01`).
//!
//! Pure Rust (zero `unsafe`, zero COM). Fixes per-packet linear phase resets on non-48 kHz
//! endpoints and guarantees drift-free QPC alignment across sparse silence intervals and
//! silent `audiodg.exe` process-loopback reconfiguration gaps.

use std::borrow::Cow;
use std::collections::VecDeque;

use replay_core::{
    AudioTrackCategory, HNS_PER_SECOND, SILENCE_STEM_FRAME, StemFrame, StemFrameFlags,
};

/// Canonical internal stem sample rate (48 kHz).
pub const STEM_SAMPLE_RATE: u32 = 48_000;
/// Exact 10 ms frame count at 48 kHz.
pub const STEM_FRAME_SAMPLES: usize = replay_core::audio_routing::STEM_FRAME_SAMPLES;
/// Exact 10 ms duration in 100-nanosecond QPC units.
pub const STEM_FRAME_HNS: i64 = HNS_PER_SECOND / 100; // 100_000

/// Smallest QPC deviation treated as a genuine gap rather than OS scheduling / quantization jitter
/// (`240` frames = `5.0 ms` @ 48 kHz; real `audiodg.exe` attach pauses are `33-71 ms`).
const JITTER_SNAP_FRAMES: i64 = 240;
/// Hard cap on staged future ticks (`200` ticks = 2.0 s) so memory stays strictly O(1) bounded.
const DEFAULT_MAX_STAGED_TICKS: usize = 200;

/// Stateful 4-point Catmull-Rom cubic stereo resampler preserving continuous sub-sample phase
/// across packet boundaries.
#[derive(Clone, Debug)]
pub struct ContinuousResampler {
    src_rate: u32,
    dst_rate: u32,
    /// Continuous fractional read position in input frames relative to `history[0]`.
    phase: f64,
    /// Rolling buffer of unprocessed input frames plus up to 3 lookback/lookahead frames.
    history: Vec<[f32; 2]>,
    primed: bool,
}

impl ContinuousResampler {
    /// Create a continuous resampler from `src_rate` Hz to `dst_rate` Hz (typically 48 kHz).
    #[must_use]
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate: src_rate.max(1),
            dst_rate: dst_rate.max(1),
            phase: 1.0,
            history: Vec::with_capacity(1024),
            primed: false,
        }
    }

    /// True when input and output rates match (bit-exact pass-through).
    #[must_use]
    pub fn is_passthrough(&self) -> bool {
        self.src_rate == self.dst_rate
    }

    /// Reset internal phase and lookback history (e.g. after an endpoint format change).
    pub fn reset(&mut self, new_src_rate: u32) {
        self.src_rate = new_src_rate.max(1);
        self.phase = 1.0;
        self.history.clear();
        self.primed = false;
    }

    /// Resample `input` stereo `f32` frames and append output frames to `out`.
    pub fn process(&mut self, input: &[[f32; 2]], out: &mut Vec<[f32; 2]>) {
        if input.is_empty() {
            return;
        }
        if self.is_passthrough() && !self.primed {
            out.extend_from_slice(input);
            return;
        }

        if !self.primed {
            // Seed 1 leading zero frame so index `idx - 1` exists at `phase = 1.0`.
            self.history.push([0.0, 0.0]);
            self.phase = 1.0;
            self.primed = true;
        }
        self.history.extend_from_slice(input);

        let step = f64::from(self.src_rate) / f64::from(self.dst_rate);
        let len = self.history.len();
        // Need `idx + 2 < len` for 4-point cubic interpolation (`idx - 1, idx, idx + 1, idx + 2`).
        while (self.phase.floor() as usize) + 2 < len {
            let idx = self.phase.floor() as usize;
            let t = (self.phase - idx as f64) as f32;
            let p0 = self.history[idx - 1];
            let p1 = self.history[idx];
            let p2 = self.history[idx + 1];
            let p3 = self.history[idx + 2];
            out.push([
                catmull_rom(p0[0], p1[0], p2[0], p3[0], t).clamp(-1.0, 1.0),
                catmull_rom(p0[1], p1[1], p2[1], p3[1], t).clamp(-1.0, 1.0),
            ]);
            self.phase += step;
        }

        // Discard fully consumed frames while retaining `idx - 1` as the new index `0`.
        let consumed = (self.phase.floor() as usize).saturating_sub(1);
        if consumed > 0 && consumed < self.history.len() {
            self.history.drain(0..consumed);
            self.phase -= consumed as f64;
        }
    }
}

#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * y1)
        + (-y0 + y2) * t
        + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
        + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3)
}

/// Convert a QPC offset in 100-nanosecond ticks into a 48 kHz sample frame offset (rounded).
#[must_use]
pub fn qpc_offset_hns_to_frames(offset_hns: i64) -> i64 {
    let num = i128::from(offset_hns) * i128::from(STEM_SAMPLE_RATE);
    let den = i128::from(HNS_PER_SECOND);
    if num >= 0 {
        ((num + den / 2) / den) as i64
    } else {
        ((num - den / 2) / den) as i64
    }
}

/// Telemetry counters exposed by [`QpcStemAligner`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AlignerStats {
    pub packets_ingested: u64,
    pub discontinuity_count: u64,
    pub timestamp_error_count: u64,
    pub qpc_gap_bridged_count: u64,
    pub max_qpc_gap_ms: f64,
    pub frames_dropped_late: u64,
    pub frames_dropped_overflow: u64,
}

#[derive(Clone, Debug, Default)]
struct TickSlot {
    samples: Option<Vec<[f32; 2]>>,
    flags: StemFrameFlags,
    written_frames: u16,
    has_non_silent_audio: bool,
}

/// Places variable-size, sparse or continuous QPC-timestamped 48 kHz stereo packets onto a
/// deterministic 10 ms (`480`-frame) timeline shared across all seven Phase 3 audio categories.
#[derive(Clone, Debug)]
pub struct QpcStemAligner {
    category: AudioTrackCategory,
    origin_qpc_hns: i64,
    next_emit_tick: i64,
    write_cursor_frames: i64,
    has_received_packet: bool,
    max_staged_ticks: usize,
    /// Bounded O(1) ring buffer indexed by `(tick - next_emit_tick) as usize`.
    staged: VecDeque<TickSlot>,
    stats: AlignerStats,
}

impl QpcStemAligner {
    /// Construct an aligner anchored to a shared session `origin_qpc_hns`.
    #[must_use]
    pub fn new(category: AudioTrackCategory, origin_qpc_hns: i64) -> Self {
        Self {
            category,
            origin_qpc_hns,
            next_emit_tick: 0,
            write_cursor_frames: 0,
            has_received_packet: false,
            max_staged_ticks: DEFAULT_MAX_STAGED_TICKS,
            staged: VecDeque::new(),
            stats: AlignerStats::default(),
        }
    }

    #[must_use]
    pub const fn stats(&self) -> AlignerStats {
        self.stats
    }

    /// Ingest one captured 48 kHz stereo packet into the shared QPC grid.
    ///
    /// When `is_silent` is true, `frame_count` frames of digital silence are accounted for
    /// without requiring non-empty `frames` slice data.
    pub fn push_packet(
        &mut self,
        pts_qpc_hns: i64,
        frames: &[[f32; 2]],
        silent_frame_count: usize,
        is_silent: bool,
        is_discontinuity: bool,
        is_timestamp_error: bool,
    ) {
        let count = if is_silent {
            silent_frame_count.max(frames.len())
        } else {
            frames.len()
        };
        if count == 0 {
            return;
        }
        self.stats.packets_ingested += 1;
        if is_discontinuity {
            self.stats.discontinuity_count += 1;
        }

        let mut extra_flags = StemFrameFlags::NONE;
        if is_discontinuity {
            extra_flags.insert(StemFrameFlags::DISCONTINUITY);
        }

        let start_frame = if is_timestamp_error || pts_qpc_hns <= 0 {
            self.stats.timestamp_error_count += 1;
            extra_flags.insert(StemFrameFlags::TIMESTAMP_ESTIMATED);
            if self.has_received_packet {
                self.write_cursor_frames
            } else {
                self.next_emit_tick * (STEM_FRAME_SAMPLES as i64)
            }
        } else {
            let raw_frame = qpc_offset_hns_to_frames(pts_qpc_hns - self.origin_qpc_hns);
            if !self.has_received_packet {
                raw_frame
            } else {
                let delta = raw_frame - self.write_cursor_frames;
                if delta.abs() <= JITTER_SNAP_FRAMES {
                    self.write_cursor_frames
                } else if delta > JITTER_SNAP_FRAMES {
                    // Genuine gap (e.g. 33–71 ms `audiodg.exe` attach pause or sparse silence).
                    let gap_ms = (delta as f64) * 1000.0 / f64::from(STEM_SAMPLE_RATE);
                    self.stats.qpc_gap_bridged_count += 1;
                    if gap_ms > self.stats.max_qpc_gap_ms {
                        self.stats.max_qpc_gap_ms = gap_ms;
                    }
                    raw_frame
                } else {
                    raw_frame
                }
            }
        };

        self.has_received_packet = true;
        self.write_cursor_frames = start_frame + (count as i64);

        let min_frame = self.next_emit_tick * (STEM_FRAME_SAMPLES as i64);
        let max_frame =
            (self.next_emit_tick + (self.max_staged_ticks as i64)) * (STEM_FRAME_SAMPLES as i64);
        let end_frame = start_frame + (count as i64);

        if start_frame < min_frame {
            self.stats.frames_dropped_late += (end_frame.min(min_frame) - start_frame) as u64;
        }
        if end_frame > max_frame {
            self.stats.frames_dropped_overflow += (end_frame - start_frame.max(max_frame)) as u64;
        }

        let valid_start = start_frame.max(min_frame);
        let valid_end = end_frame.min(max_frame);
        if valid_start >= valid_end {
            return;
        }

        let rel_start = (valid_start - min_frame) as usize;
        let mut src_idx = (valid_start - start_frame) as usize;
        let mut rem = (valid_end - valid_start) as usize;
        let last_tick_idx = (rel_start + rem - 1) / STEM_FRAME_SAMPLES;
        if self.staged.len() <= last_tick_idx {
            self.staged
                .resize_with(last_tick_idx + 1, TickSlot::default);
        }

        let mut tick_idx = rel_start / STEM_FRAME_SAMPLES;
        let mut offset = rel_start % STEM_FRAME_SAMPLES;
        while rem > 0 {
            let n = rem.min(STEM_FRAME_SAMPLES - offset);
            let slot = &mut self.staged[tick_idx];
            slot.flags.insert(extra_flags);
            if !is_silent {
                let chunk = &frames[src_idx..src_idx + n];
                let chunk_has_audio = chunk.iter().any(|&[l, r]| l != 0.0 || r != 0.0);
                if chunk_has_audio {
                    if slot.samples.is_none() && offset == 0 && n == STEM_FRAME_SAMPLES {
                        slot.samples = Some(chunk.to_vec());
                    } else {
                        let buf = slot
                            .samples
                            .get_or_insert_with(|| vec![[0.0, 0.0]; STEM_FRAME_SAMPLES]);
                        buf[offset..offset + n].copy_from_slice(chunk);
                    }
                    slot.has_non_silent_audio = true;
                } else if let Some(buf) = slot.samples.as_mut() {
                    buf[offset..offset + n].fill([0.0, 0.0]);
                }
            } else if let Some(buf) = slot.samples.as_mut() {
                buf[offset..offset + n].fill([0.0, 0.0]);
            }
            slot.written_frames = slot.written_frames.saturating_add(n as u16);

            src_idx += n;
            rem -= n;
            tick_idx += 1;
            offset = 0;
        }
    }

    /// Advance the emission cursor directly to `emit_until_qpc_hns` in O(1) time and zero
    /// allocations (used when opening late or restarted streams hours into a session).
    pub fn advance_to_qpc(&mut self, emit_until_qpc_hns: i64) {
        if emit_until_qpc_hns <= self.origin_qpc_hns {
            return;
        }
        let target_tick = (emit_until_qpc_hns - self.origin_qpc_hns).div_euclid(STEM_FRAME_HNS);
        if target_tick <= self.next_emit_tick {
            return;
        }
        let advance = target_tick - self.next_emit_tick;
        if advance >= self.staged.len() as i64 {
            self.staged.clear();
        } else {
            self.staged.drain(..advance as usize);
        }
        self.next_emit_tick = target_tick;
    }

    /// Emit every complete 10 ms [`StemFrame`] whose end timestamp is `<= emit_until_qpc_hns`.
    ///
    /// Missing ticks (from sparse silence or `audiodg.exe` gaps) are emitted as zeroed
    /// 480-frame silence marked with `StemFrameFlags::SILENT | StemFrameFlags::GAP_FILLED`
    /// with no artificial 30-second cap.
    pub fn drain_ready(&mut self, emit_until_qpc_hns: i64, out: &mut Vec<StemFrame>) {
        if emit_until_qpc_hns <= self.origin_qpc_hns {
            return;
        }
        let target_tick = (emit_until_qpc_hns - self.origin_qpc_hns).div_euclid(STEM_FRAME_HNS);
        if target_tick <= self.next_emit_tick {
            return;
        }

        let emit_count = (target_tick - self.next_emit_tick) as usize;
        out.reserve(emit_count);
        for tick in self.next_emit_tick..target_tick {
            let pts_qpc_hns = self.origin_qpc_hns + tick * STEM_FRAME_HNS;
            let frame = if let Some(slot) = self.staged.pop_front() {
                let mut flags = slot.flags;
                if (slot.written_frames as usize) < STEM_FRAME_SAMPLES {
                    flags.insert(StemFrameFlags::GAP_FILLED);
                }
                if !slot.has_non_silent_audio {
                    flags.insert(StemFrameFlags::SILENT);
                    StemFrame::silent(self.category, pts_qpc_hns, STEM_FRAME_HNS, flags)
                } else {
                    StemFrame {
                        category: self.category,
                        pts_qpc_hns,
                        duration_hns: STEM_FRAME_HNS,
                        pcm_48k_stereo_f32: match slot.samples {
                            Some(samples) => Cow::Owned(samples),
                            None => Cow::Borrowed(&SILENCE_STEM_FRAME),
                        },
                        flags,
                    }
                }
            } else {
                StemFrame::silent(
                    self.category,
                    pts_qpc_hns,
                    STEM_FRAME_HNS,
                    StemFrameFlags::SILENT.union(StemFrameFlags::GAP_FILLED),
                )
            };
            out.push(frame);
        }
        self.next_emit_tick = target_tick;
    }
}

#[cfg(test)]
pub(crate) fn measure_tone(frames: &[[f32; 2]], hz: f64) -> f64 {
    use std::f64::consts::TAU;
    let mut re = 0.0_f64;
    let mut im = 0.0_f64;
    for (i, &[l, _]) in frames.iter().enumerate() {
        let ang = TAU * hz * (i as f64) / f64::from(STEM_SAMPLE_RATE);
        re += f64::from(l) * ang.cos();
        im += f64::from(l) * ang.sin();
    }
    2.0 * re.hypot(im) / (frames.len() as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    #[test]
    fn resampler_44100_and_96000_preserve_phase_across_packet_boundaries() {
        for &src_rate in &[44_100_u32, 96_000_u32] {
            let mut r = ContinuousResampler::new(src_rate, STEM_SAMPLE_RATE);
            let hz = 1000.0;
            let amp = 0.5;
            let total_in = src_rate as usize; // 1.0 second
            let chunk = (src_rate / 100) as usize; // ~10 ms packets
            let mut out = Vec::with_capacity(STEM_SAMPLE_RATE as usize + 64);

            let mut idx = 0_usize;
            while idx < total_in {
                let end = (idx + chunk).min(total_in);
                let mut pkt = Vec::with_capacity(end - idx);
                for n in idx..end {
                    let s = (amp * (TAU * hz * (n as f64) / f64::from(src_rate)).sin()) as f32;
                    pkt.push([s, s]);
                }
                r.process(&pkt, &mut out);
                idx = end;
            }

            assert!(
                (out.len() as isize - STEM_SAMPLE_RATE as isize).abs() <= 8,
                "unexpected resampled length {} for {src_rate} Hz",
                out.len()
            );
            // Measure steady-state middle 0.8s; phase discontinuity at packet edges would drop DFT level.
            let mid = &out[4800..43_200];
            let measured = measure_tone(mid, hz);
            let err_db = (20.0 * (measured / amp).log10()).abs();
            assert!(
                err_db < 0.05,
                "src_rate={src_rate} gain error {err_db:.4} dB too high (measured={measured:.5})"
            );
        }
    }

    #[test]
    fn resampler_48k_unity_is_bit_exact_passthrough() {
        let mut r = ContinuousResampler::new(48_000, 48_000);
        assert!(r.is_passthrough());
        let pkt = vec![[0.123_456_f32, -0.654_321_f32]; 480];
        let mut out = Vec::new();
        r.process(&pkt, &mut out);
        assert_eq!(out, pkt);
    }

    #[test]
    fn qpc_offset_conversion_rounds_symmetrically() {
        assert_eq!(qpc_offset_hns_to_frames(0), 0);
        assert_eq!(qpc_offset_hns_to_frames(STEM_FRAME_HNS), 480);
        assert_eq!(qpc_offset_hns_to_frames(-STEM_FRAME_HNS), -480);
        assert_eq!(qpc_offset_hns_to_frames(HNS_PER_SECOND), 48_000);
    }

    #[test]
    fn aligner_bridges_silent_audiodg_attach_gap_without_losing_qpc_sync() {
        let origin = 1_000_000_000_i64;
        let mut aligner = QpcStemAligner::new(AudioTrackCategory::Game, origin);

        // First 10 ms packet at t = 0 ms with marker amplitude +0.5.
        aligner.push_packet(origin, &vec![[0.5, 0.5]; 480], 480, false, false, false);
        // Simulate a 60 ms `audiodg.exe` session-attach pause with `discontinuity = false`!
        // Next packet arrives at t = 70 ms (tick 7) with marker amplitude -0.5.
        let t_70ms = origin + 7 * STEM_FRAME_HNS;
        aligner.push_packet(t_70ms, &vec![[-0.5, -0.5]; 480], 480, false, false, false);

        let mut frames = Vec::new();
        aligner.drain_ready(origin + 8 * STEM_FRAME_HNS, &mut frames);
        assert_eq!(frames.len(), 8);
        assert_eq!(frames[0].pcm_48k_stereo_f32[0], [0.5, 0.5]);
        assert!(!frames[0].flags.contains(StemFrameFlags::SILENT));

        // Ticks 1..=6 (60 ms gap) must be zero-filled silence, NOT pulling tick 7 early.
        for frame in &frames[1..=6] {
            assert!(frame.flags.contains(StemFrameFlags::SILENT));
            assert!(frame.flags.contains(StemFrameFlags::GAP_FILLED));
            assert_eq!(frame.pcm_48k_stereo_f32[0], [0.0, 0.0]);
        }
        assert_eq!(frames[7].pts_qpc_hns, t_70ms);
        assert_eq!(frames[7].pcm_48k_stereo_f32[0], [-0.5, -0.5]);
        assert_eq!(aligner.stats().qpc_gap_bridged_count, 1);
        assert!((aligner.stats().max_qpc_gap_ms - 60.0).abs() < 0.1);
    }

    #[test]
    fn aligner_handles_over_30_second_sparse_silence_without_drift_or_overflow() {
        let origin = 5_000_000_000_i64;
        let mut aligner = QpcStemAligner::new(AudioTrackCategory::VoiceChat, origin);
        aligner.push_packet(origin, &vec![[0.25, 0.25]; 480], 480, false, false, false);

        // Drain 45 seconds (4500 ticks) of complete voice silence — exceeds legacy 30s cap!
        let t_45s = origin + 45 * HNS_PER_SECOND;
        let mut drained = Vec::new();
        aligner.drain_ready(t_45s, &mut drained);
        assert_eq!(drained.len(), 4500);
        assert!(aligner.staged.is_empty());

        // Voice resumes cleanly at exact t = 45.000s.
        aligner.push_packet(t_45s, &vec![[0.75, 0.75]; 480], 480, false, false, false);
        let mut resume = Vec::new();
        aligner.drain_ready(t_45s + STEM_FRAME_HNS, &mut resume);
        assert_eq!(resume.len(), 1);
        assert_eq!(resume[0].pts_qpc_hns, t_45s);
        assert_eq!(resume[0].pcm_48k_stereo_f32[0], [0.75, 0.75]);
    }

    #[test]
    fn aligner_extrapolates_timestamp_error_and_tags_flag() {
        let origin = 2_000_000_000_i64;
        let mut aligner = QpcStemAligner::new(AudioTrackCategory::Music, origin);
        aligner.push_packet(origin, &vec![[0.1, 0.1]; 480], 480, false, false, false);
        // Second packet has TIMESTAMP_ERROR + bogus pts=0 -> must extrapolate to tick 1.
        aligner.push_packet(0, &vec![[0.2, 0.2]; 480], 480, false, false, true);

        let mut out = Vec::new();
        aligner.drain_ready(origin + 2 * STEM_FRAME_HNS, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].pts_qpc_hns, origin + STEM_FRAME_HNS);
        assert_eq!(out[1].pcm_48k_stereo_f32[0], [0.2, 0.2]);
        assert!(out[1].flags.contains(StemFrameFlags::TIMESTAMP_ESTIMATED));
        assert_eq!(aligner.stats().timestamp_error_count, 1);
    }

    #[test]
    fn jitter_cushion_prevents_half_empty_chopping_on_late_audiodg_packets() {
        let origin = 10_000_000_000_i64;
        let mut aligner = QpcStemAligner::new(AudioTrackCategory::Game, origin);
        let cushion = 6 * STEM_FRAME_HNS; // 60 ms cushion matching `SevenTrackPerAppGuard`

        // Simulate `audiodg.exe` delivering 10 ms packets starting on a +5 ms half-tick phase
        // with 20 ms arrival lag relative to wall clock `now_qpc`.
        let mut emitted = Vec::new();
        for step in 0..30_i64 {
            let now_qpc = origin + (step + 1) * STEM_FRAME_HNS;
            // Packet whose PTS is `now_qpc - 25 ms` (start at +5 ms phase, 20 ms late) arrives now.
            if step >= 2 {
                let pkt_idx = step - 2;
                let pkt_pts = origin + pkt_idx * STEM_FRAME_HNS + STEM_FRAME_HNS / 2;
                aligner.push_packet(pkt_pts, &vec![[0.4, -0.4]; 480], 480, false, false, false);
            }
            aligner.drain_ready(now_qpc.saturating_sub(cushion), &mut emitted);
        }

        // Zero frames should ever be dropped late, and every tick after the initial +5 ms
        // lead-in must be 100% populated (zero 5 ms chopping dropouts).
        assert_eq!(aligner.stats().frames_dropped_late, 0);
        assert!(emitted.len() >= 15);
        for frame in &emitted[1..] {
            assert!(
                frame
                    .pcm_48k_stereo_f32
                    .iter()
                    .all(|&[l, r]| (l - 0.4).abs() < 1e-6 && (r + 0.4).abs() < 1e-6),
                "detected half-empty dropout inside emitted 10 ms stem tick at pts={}",
                frame.pts_qpc_hns
            );
        }
    }

    #[test]
    fn aligner_straddling_packets_and_partial_gap_ticks() {
        let origin = 4_000_000_000_i64;
        let mut aligner = QpcStemAligner::new(AudioTrackCategory::Game, origin);

        // Push 700 frames starting at +200 frames into tick 0:
        // - tick 0: frames 200..480 (280 frames -> partial, GAP_FILLED)
        // - tick 1: frames 0..420 (420 frames -> partial, GAP_FILLED)
        let pkt: Vec<[f32; 2]> = (0..700)
            .map(|i| [(i as f32) * 0.001 + 0.01, -(i as f32) * 0.001])
            .collect();
        let pts_200 = origin + (i128::from(200_i64) * i128::from(HNS_PER_SECOND) / 48_000) as i64;
        aligner.push_packet(pts_200, &pkt, pkt.len(), false, true, false);

        // Fill the remaining 60 frames of tick 1 plus 480 frames of tick 2 (540 frames total).
        let pkt2 = vec![[0.75, -0.25]; 540];
        let pts_900 = origin + (i128::from(900_i64) * i128::from(HNS_PER_SECOND) / 48_000) as i64;
        aligner.push_packet(pts_900, &pkt2, pkt2.len(), false, false, false);

        let mut out = Vec::new();
        aligner.drain_ready(origin + 4 * STEM_FRAME_HNS, &mut out);
        assert_eq!(out.len(), 4);

        // Tick 0: leading 200 zeros, then pkt[0..280], GAP_FILLED | DISCONTINUITY.
        assert!(out[0].flags.contains(StemFrameFlags::GAP_FILLED));
        assert!(out[0].flags.contains(StemFrameFlags::DISCONTINUITY));
        assert!(!out[0].flags.contains(StemFrameFlags::SILENT));
        assert!(
            out[0].pcm_48k_stereo_f32[..200]
                .iter()
                .all(|&s| s == [0.0, 0.0])
        );
        assert_eq!(&out[0].pcm_48k_stereo_f32[200..480], &pkt[..280]);

        // Tick 1: pkt[280..700] + pkt2[0..60] -> full 480 frames (no GAP_FILLED), DISCONTINUITY.
        assert!(!out[1].flags.contains(StemFrameFlags::GAP_FILLED));
        assert!(out[1].flags.contains(StemFrameFlags::DISCONTINUITY));
        assert_eq!(&out[1].pcm_48k_stereo_f32[..420], &pkt[280..700]);
        assert_eq!(&out[1].pcm_48k_stereo_f32[420..480], &pkt2[..60]);

        // Tick 2: pkt2[60..540] -> full 480 frames, clean flags.
        assert_eq!(out[2].flags, StemFrameFlags::NONE);
        assert_eq!(&out[2].pcm_48k_stereo_f32[..], &pkt2[60..540]);

        // Tick 3: untouched gap -> SILENT | GAP_FILLED.
        assert_eq!(
            out[3].flags,
            StemFrameFlags::SILENT.union(StemFrameFlags::GAP_FILLED)
        );
        assert!(out[3].pcm_48k_stereo_f32.iter().all(|&s| s == [0.0, 0.0]));
    }

    #[test]
    fn aligner_silent_fast_path_skips_alloc_and_zeroes_overlapping_audio() {
        let origin = 6_000_000_000_i64;
        let mut aligner = QpcStemAligner::new(AudioTrackCategory::VoiceChat, origin);

        // Full silent tick 0 + partial silent tick 1 (120 frames): zero sample buffers allocated.
        aligner.push_packet(origin, &[], 600, true, false, false);
        assert_eq!(aligner.staged.len(), 2);
        assert!(aligner.staged[0].samples.is_none());
        assert!(aligner.staged[1].samples.is_none());
        assert_eq!(aligner.staged[0].written_frames, 480);
        assert_eq!(aligner.staged[1].written_frames, 120);

        // Tick 2 receives active audio, then an overlapping silent packet zeroes [100..260].
        let t2 = origin + 2 * STEM_FRAME_HNS;
        aligner.push_packet(t2, &vec![[0.5, -0.5]; 480], 480, false, false, false);
        assert!(aligner.staged[2].samples.is_some());
        let t2_plus_100 = t2 + (i128::from(100_i64) * i128::from(HNS_PER_SECOND) / 48_000) as i64;
        aligner.push_packet(t2_plus_100, &[], 160, true, false, false);

        let mut out = Vec::new();
        aligner.drain_ready(origin + 3 * STEM_FRAME_HNS, &mut out);
        assert_eq!(out.len(), 3);

        // Tick 0: full 480 silent frames -> SILENT only (not GAP_FILLED).
        assert_eq!(out[0].flags, StemFrameFlags::SILENT);
        assert!(out[0].pcm_48k_stereo_f32.iter().all(|&s| s == [0.0, 0.0]));

        // Tick 1: 120 silent frames -> SILENT | GAP_FILLED.
        assert_eq!(
            out[1].flags,
            StemFrameFlags::SILENT.union(StemFrameFlags::GAP_FILLED)
        );

        // Tick 2: active with [100..260] overwritten to silence.
        assert!(!out[2].flags.contains(StemFrameFlags::SILENT));
        assert!(
            out[2].pcm_48k_stereo_f32[..100]
                .iter()
                .all(|&s| s == [0.5, -0.5])
        );
        assert!(
            out[2].pcm_48k_stereo_f32[100..260]
                .iter()
                .all(|&s| s == [0.0, 0.0])
        );
        assert!(
            out[2].pcm_48k_stereo_f32[260..480]
                .iter()
                .all(|&s| s == [0.5, -0.5])
        );
    }

    #[test]
    fn aligner_clamps_late_future_out_of_order_and_evicts_on_advance() {
        let origin = 8_000_000_000_i64;
        let mut aligner = QpcStemAligner::new(AudioTrackCategory::Music, origin);

        // Advance cursor to tick 10.
        aligner.advance_to_qpc(origin + 10 * STEM_FRAME_HNS);
        assert_eq!(aligner.next_emit_tick, 10);

        // Partially late packet: starts at tick 9 + 240 frames (240 late, 240 valid into tick 10).
        let t_late = origin + 9 * STEM_FRAME_HNS + STEM_FRAME_HNS / 2;
        aligner.push_packet(t_late, &vec![[0.2, 0.2]; 480], 480, false, false, false);
        assert_eq!(aligner.stats().frames_dropped_late, 240);

        // Out-of-order earlier/later ticks within window: write tick 12 first, then tick 11.
        aligner.push_packet(
            origin + 12 * STEM_FRAME_HNS,
            &vec![[0.6, 0.6]; 480],
            480,
            false,
            false,
            false,
        );
        aligner.push_packet(
            origin + 11 * STEM_FRAME_HNS,
            &vec![[0.4, 0.4]; 480],
            480,
            false,
            false,
            false,
        );

        // Future overflow packet straddling `next_emit_tick + max_staged_ticks`:
        // starts at tick `10 + 199` + 240 frames -> 240 valid, 240 dropped overflow.
        let t_edge = origin
            + (10 + DEFAULT_MAX_STAGED_TICKS as i64 - 1) * STEM_FRAME_HNS
            + STEM_FRAME_HNS / 2;
        aligner.push_packet(t_edge, &vec![[0.9, 0.9]; 480], 480, false, false, false);
        assert_eq!(aligner.stats().frames_dropped_overflow, 240);
        assert_eq!(aligner.staged.len(), DEFAULT_MAX_STAGED_TICKS);

        // Completely future packet beyond window -> all 480 dropped overflow.
        let t_far = origin + (10 + DEFAULT_MAX_STAGED_TICKS as i64 + 5) * STEM_FRAME_HNS;
        aligner.push_packet(t_far, &vec![[0.8, 0.8]; 480], 480, false, false, false);
        assert_eq!(aligner.stats().frames_dropped_overflow, 720);
        assert_eq!(aligner.staged.len(), DEFAULT_MAX_STAGED_TICKS);

        // Partial eviction via `advance_to_qpc` to tick 11 drops tick 10 while keeping tick 11 & 12.
        aligner.advance_to_qpc(origin + 11 * STEM_FRAME_HNS);
        let mut out = Vec::new();
        aligner.drain_ready(origin + 13 * STEM_FRAME_HNS, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].pts_qpc_hns, origin + 11 * STEM_FRAME_HNS);
        assert_eq!(out[0].pcm_48k_stereo_f32[0], [0.4, 0.4]);
        assert_eq!(out[1].pts_qpc_hns, origin + 12 * STEM_FRAME_HNS);
        assert_eq!(out[1].pcm_48k_stereo_f32[0], [0.6, 0.6]);

        // Full eviction via `advance_to_qpc` past staged window clears ring in O(1).
        aligner.advance_to_qpc(origin + 1_000 * STEM_FRAME_HNS);
        assert!(aligner.staged.is_empty());
        assert_eq!(aligner.next_emit_tick, 1_000);
    }

    #[test]
    fn aligner_silent_and_gap_frames_borrow_static_silence_zero_alloc() {
        let origin = 9_000_000_000_i64;
        let mut aligner = QpcStemAligner::new(AudioTrackCategory::VoiceChat, origin);

        // Tick 0: explicit WASAPI silent packet.
        aligner.push_packet(origin, &[], STEM_FRAME_SAMPLES, true, false, false);
        // Tick 1: untouched gap -> GAP_FILLED | SILENT.
        // Tick 2: non-flagged all-zero PCM packet -> still borrows static silence without alloc.
        aligner.push_packet(
            origin + 2 * STEM_FRAME_HNS,
            &[[0.0, 0.0]; STEM_FRAME_SAMPLES],
            STEM_FRAME_SAMPLES,
            false,
            true,
            false,
        );
        // Tick 3: active audio -> Owned buffer.
        aligner.push_packet(
            origin + 3 * STEM_FRAME_HNS,
            &[[0.35, -0.35]; STEM_FRAME_SAMPLES],
            STEM_FRAME_SAMPLES,
            false,
            false,
            false,
        );

        let mut out = Vec::new();
        aligner.drain_ready(origin + 4 * STEM_FRAME_HNS, &mut out);
        assert_eq!(out.len(), 4);

        for (idx, frame) in out[..3].iter().enumerate() {
            assert!(
                frame.flags.contains(StemFrameFlags::SILENT),
                "tick {idx} must be SILENT"
            );
            assert!(
                matches!(frame.pcm_48k_stereo_f32, Cow::Borrowed(slice) if std::ptr::eq(slice, &SILENCE_STEM_FRAME[..])),
                "tick {idx} must borrow static SILENCE_STEM_FRAME without heap allocation"
            );
        }
        assert!(out[1].flags.contains(StemFrameFlags::GAP_FILLED));
        assert!(out[2].flags.contains(StemFrameFlags::DISCONTINUITY));
        assert!(!out[3].flags.contains(StemFrameFlags::SILENT));
        assert!(matches!(out[3].pcm_48k_stereo_f32, Cow::Owned(_)));
        assert_eq!(out[3].pcm_48k_stereo_f32[0], [0.35, -0.35]);
    }
}
