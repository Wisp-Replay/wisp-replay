use std::collections::VecDeque;

use crate::time::QpcTimestamp;

/// Maximum number of recent frame intervals retained in memory for P99 statistics.
/// Keeps `CaptureStats` strictly O(1) (~32 KiB max) over arbitrarily long 24/7 sessions.
pub const MAX_RETAINED_INTERVALS: usize = 4096;

/// Compute `(p95, p99)` in `O(N)` via two-step `select_nth_unstable_by(..., f64::total_cmp)`.
/// Bit-for-bit identical to sorting the entire slice with `sort_by(f64::total_cmp)`.
fn select_p95_p99_f64(samples: &mut [f64]) -> (f64, f64) {
    let n = samples.len();
    if n == 0 {
        return (0.0, 0.0);
    }
    let p95_idx = ((n as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let p99_idx = ((n as f64 * 0.99).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let (_, p95_ref, right) = samples.select_nth_unstable_by(p95_idx, f64::total_cmp);
    let p95 = *p95_ref;
    let p99 = if p99_idx == p95_idx {
        p95
    } else {
        let (_, p99_ref, _) = right.select_nth_unstable_by(p99_idx - p95_idx - 1, f64::total_cmp);
        *p99_ref
    };
    (p95, p99)
}

/// Scalar counter snapshot copied out of [`CaptureStats`] under a short lock so percentile
/// selection can run outside the mutex against a caller-owned scratch buffer.
#[derive(Clone, Copy, Debug, Default)]
pub struct CaptureStatsCounters {
    arrived_frames: u64,
    accepted_frames: u64,
    paced_skipped_frames: u64,
    dropped_frames: u64,
    non_monotonic_frames: u64,
    recreate_count: u64,
    interval_count: u64,
    interval_sum_ms: f64,
    interval_min_ms: f64,
    interval_max_ms: f64,
}

impl CaptureStatsCounters {
    /// Compute [`CaptureSummary`] from the copied scalar counters and `intervals_scratch`
    /// without holding any capture lock. Mutates `intervals_scratch` in place via `O(N)` selection.
    #[must_use]
    pub fn summarize(self, elapsed_secs: f64, intervals_scratch: &mut [f64]) -> CaptureSummary {
        let elapsed = elapsed_secs.max(0.001);
        let avg_fps = self.accepted_frames as f64 / elapsed;
        let denom = self.accepted_frames + self.dropped_frames;
        let dropped_frame_pct = if denom == 0 {
            0.0
        } else {
            (self.dropped_frames as f64 / denom as f64) * 100.0
        };

        let (interval_min_ms, interval_avg_ms, interval_p95_ms, interval_p99_ms, interval_max_ms) =
            if self.interval_count == 0 || intervals_scratch.is_empty() {
                (0.0, 0.0, 0.0, 0.0, 0.0)
            } else {
                let avg = self.interval_sum_ms / self.interval_count as f64;
                let (p95, p99) = select_p95_p99_f64(intervals_scratch);
                (self.interval_min_ms, avg, p95, p99, self.interval_max_ms)
            };

        CaptureSummary {
            elapsed_secs,
            arrived_frames: self.arrived_frames,
            accepted_frames: self.accepted_frames,
            paced_skipped_frames: self.paced_skipped_frames,
            dropped_frames: self.dropped_frames,
            non_monotonic_frames: self.non_monotonic_frames,
            recreate_count: self.recreate_count,
            avg_fps,
            dropped_frame_pct,
            interval_min_ms,
            interval_avg_ms,
            interval_p95_ms,
            interval_p99_ms,
            interval_max_ms,
        }
    }
}

/// Metadata attached to every accepted captured GPU texture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameMeta {
    pub qpc_hns: QpcTimestamp,
    pub width: u32,
    pub height: u32,
    pub frame_index: u64,
}

/// Final aggregated statistics emitted at the end of a capture run.
#[derive(Clone, Debug, PartialEq)]
pub struct CaptureSummary {
    pub elapsed_secs: f64,
    pub arrived_frames: u64,
    pub accepted_frames: u64,
    pub paced_skipped_frames: u64,
    pub dropped_frames: u64,
    pub non_monotonic_frames: u64,
    pub recreate_count: u64,
    pub avg_fps: f64,
    pub dropped_frame_pct: f64,
    pub interval_min_ms: f64,
    pub interval_avg_ms: f64,
    pub interval_p95_ms: f64,
    pub interval_p99_ms: f64,
    pub interval_max_ms: f64,
}

/// Bounded O(1)-memory telemetry accumulator for capture pacing and drop rates.
#[derive(Debug, Default)]
pub struct CaptureStats {
    arrived_frames: u64,
    accepted_frames: u64,
    paced_skipped_frames: u64,
    dropped_frames: u64,
    non_monotonic_frames: u64,
    recreate_count: u64,
    last_accepted_ts: Option<QpcTimestamp>,
    interval_count: u64,
    interval_sum_ms: f64,
    interval_min_ms: f64,
    interval_max_ms: f64,
    recent_intervals_ms: VecDeque<f64>,
}

impl CaptureStats {
    /// Pre-allocate bounded interval storage (capped at [`MAX_RETAINED_INTERVALS`]).
    #[must_use]
    pub fn with_capacity(expected_frames: usize) -> Self {
        Self {
            recent_intervals_ms: VecDeque::with_capacity(
                expected_frames.min(MAX_RETAINED_INTERVALS),
            ),
            ..Self::default()
        }
    }

    pub fn record_accepted(&mut self, ts: QpcTimestamp) {
        self.arrived_frames += 1;
        self.accepted_frames += 1;
        if let Some(prev) = self.last_accepted_ts
            && let Some(delta_ms) = ts.delta_ms(prev)
        {
            if self.interval_count == 0 {
                self.interval_min_ms = delta_ms;
                self.interval_max_ms = delta_ms;
            } else {
                self.interval_min_ms = self.interval_min_ms.min(delta_ms);
                self.interval_max_ms = self.interval_max_ms.max(delta_ms);
            }
            self.interval_sum_ms += delta_ms;
            self.interval_count += 1;
            if self.recent_intervals_ms.len() >= MAX_RETAINED_INTERVALS {
                self.recent_intervals_ms.pop_front();
            }
            self.recent_intervals_ms.push_back(delta_ms);
        }
        self.last_accepted_ts = Some(ts);
    }

    pub fn record_paced_skip(&mut self) {
        self.arrived_frames += 1;
        self.paced_skipped_frames += 1;
    }

    pub fn record_dropped(&mut self) {
        self.dropped_frames += 1;
    }

    pub fn record_non_monotonic(&mut self) {
        self.arrived_frames += 1;
        self.non_monotonic_frames += 1;
    }

    pub fn record_recreate(&mut self) {
        self.recreate_count += 1;
    }

    #[must_use]
    pub const fn arrived_frames(&self) -> u64 {
        self.arrived_frames
    }

    #[must_use]
    pub const fn accepted_frames(&self) -> u64 {
        self.accepted_frames
    }

    #[must_use]
    pub const fn paced_skipped_frames(&self) -> u64 {
        self.paced_skipped_frames
    }

    #[must_use]
    pub const fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// Copy scalar counters and the bounded interval ring slices into `scratch` so callers can
    /// release a capture mutex before running `O(N)` percentile selection.
    #[must_use]
    pub fn snapshot_into(&self, scratch: &mut Vec<f64>) -> CaptureStatsCounters {
        scratch.clear();
        let (front, back) = self.recent_intervals_ms.as_slices();
        scratch.reserve(front.len() + back.len());
        scratch.extend_from_slice(front);
        scratch.extend_from_slice(back);
        CaptureStatsCounters {
            arrived_frames: self.arrived_frames,
            accepted_frames: self.accepted_frames,
            paced_skipped_frames: self.paced_skipped_frames,
            dropped_frames: self.dropped_frames,
            non_monotonic_frames: self.non_monotonic_frames,
            recreate_count: self.recreate_count,
            interval_count: self.interval_count,
            interval_sum_ms: self.interval_sum_ms,
            interval_min_ms: self.interval_min_ms,
            interval_max_ms: self.interval_max_ms,
        }
    }

    #[must_use]
    pub fn summarize_with_scratch(
        &self,
        elapsed_secs: f64,
        scratch: &mut Vec<f64>,
    ) -> CaptureSummary {
        let counters = self.snapshot_into(scratch);
        counters.summarize(elapsed_secs, scratch)
    }

    #[must_use]
    pub fn summarize(&self, elapsed_secs: f64) -> CaptureSummary {
        let mut scratch = Vec::with_capacity(self.recent_intervals_ms.len());
        self.summarize_with_scratch(elapsed_secs, &mut scratch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::HNS_PER_MILLISECOND;

    fn full_sort_p95_p99_f64(input: &[f64]) -> (f64, f64) {
        if input.is_empty() {
            return (0.0, 0.0);
        }
        let mut sorted = input.to_vec();
        sorted.sort_by(f64::total_cmp);
        let p95_idx = ((sorted.len() as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        let p99_idx = ((sorted.len() as f64 * 0.99).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        (sorted[p95_idx], sorted[p99_idx])
    }

    #[test]
    fn summary_computes_drop_pct_and_percentiles() {
        let mut stats = CaptureStats::with_capacity(100);
        for i in 0..100_i64 {
            stats.record_accepted(QpcTimestamp::from_hns(i * 16 * HNS_PER_MILLISECOND));
        }
        stats.record_paced_skip();
        stats.record_dropped();

        let summary = stats.summarize(1.6);
        assert_eq!(summary.accepted_frames, 100);
        assert_eq!(summary.paced_skipped_frames, 1);
        assert_eq!(summary.dropped_frames, 1);
        assert!((summary.dropped_frame_pct - (100.0 / 101.0)).abs() < 0.01);
        assert!((summary.interval_min_ms - 16.0).abs() < 0.01);
        assert!((summary.interval_p95_ms - 16.0).abs() < 0.01);
        assert!((summary.interval_p99_ms - 16.0).abs() < 0.01);
    }

    #[test]
    fn select_p95_p99_f64_matches_full_sort_bit_for_bit() {
        let mut cases: Vec<Vec<f64>> = vec![
            vec![],
            vec![16.25],
            vec![10.0, 2.0],
            vec![2.0, 10.0],
            vec![16.666_666; 500],
            vec![
                -0.0,
                0.0,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::NAN,
                -f64::NAN,
                f64::MIN_POSITIVE,
                1.0,
                1.0,
                2.5,
                2.5,
                99.9,
            ],
        ];
        // Small boundary sizes spanning p95_idx == p99_idx and p95_idx < p99_idx.
        for n in 3..=30_usize {
            let v: Vec<f64> = (0..n).map(|i| ((i * 17) % n) as f64 + 0.125).collect();
            cases.push(v);
        }
        // Full 4,096-sample deterministic pseudo-random window with duplicates and edge floats.
        let mut rng: u64 = 0xDEAD_BEEF_CAFE_BABE;
        let mut big = Vec::with_capacity(MAX_RETAINED_INTERVALS);
        for i in 0..MAX_RETAINED_INTERVALS {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let sample = match i % 257 {
                0 => f64::NAN,
                1 => f64::INFINITY,
                2 => f64::NEG_INFINITY,
                3 => -0.0,
                4 => 0.0,
                5..=15 => 6.25, // intentional duplicates
                _ => (rng % 50_000) as f64 / 1000.0,
            };
            big.push(sample);
        }
        cases.push(big);

        for case in &cases {
            let (exp_p95, exp_p99) = full_sort_p95_p99_f64(case);
            let mut work = case.clone();
            let (got_p95, got_p99) = select_p95_p99_f64(&mut work);
            assert_eq!(
                got_p95.to_bits(),
                exp_p95.to_bits(),
                "p95 mismatch for len={}",
                case.len()
            );
            assert_eq!(
                got_p99.to_bits(),
                exp_p99.to_bits(),
                "p99 mismatch for len={}",
                case.len()
            );
        }
    }

    #[test]
    fn snapshot_into_reuses_scratch_and_handles_wrapped_ring() {
        let mut stats = CaptureStats::with_capacity(MAX_RETAINED_INTERVALS);
        let mut ts = 0_i64;
        // Push more than MAX_RETAINED_INTERVALS so the internal VecDeque wraps around.
        for i in 0..(MAX_RETAINED_INTERVALS as i64 + 777) {
            stats.record_accepted(QpcTimestamp::from_hns(ts));
            let delta_ms = 5 + ((i * 13) % 20);
            ts += delta_ms * HNS_PER_MILLISECOND;
        }
        let mut scratch = Vec::with_capacity(MAX_RETAINED_INTERVALS);
        let cap_before = scratch.capacity();
        let counters = stats.snapshot_into(&mut scratch);
        let via_snapshot = counters.summarize(30.0, &mut scratch);
        let via_direct = stats.summarize(30.0);
        assert_eq!(scratch.capacity(), cap_before);
        assert_eq!(via_snapshot, via_direct);
    }
}
