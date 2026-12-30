use std::collections::VecDeque;

use crate::time::QpcTimestamp;

/// Maximum number of recent frame intervals retained in memory for P99 statistics.
/// Keeps `CaptureStats` strictly O(1) (~32 KiB max) over arbitrarily long 24/7 sessions.
const MAX_RETAINED_INTERVALS: usize = 4096;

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

/// Compute exact `(p95, p99)` in `O(N)` time using two-step `select_nth_unstable_by`
/// under `f64::total_cmp`, producing bit-for-bit identical results to a full sort.
fn percentiles_p95_p99_f64(scratch: &mut [f64]) -> (f64, f64) {
    let n = scratch.len();
    if n == 0 {
        return (0.0, 0.0);
    }
    let p95_idx = ((n as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let p99_idx = ((n as f64 * 0.99).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let (_, p95_ref, right) = scratch.select_nth_unstable_by(p95_idx, f64::total_cmp);
    let p95 = *p95_ref;
    let p99 = if p99_idx == p95_idx {
        p95
    } else {
        let (_, p99_ref, _) = right.select_nth_unstable_by(p99_idx - p95_idx - 1, f64::total_cmp);
        *p99_ref
    };
    (p95, p99)
}

/// Lock-free scalar snapshot of [`CaptureStats`] counters paired with an external scratch
/// buffer holding the copied recent interval samples.
#[derive(Clone, Copy, Debug)]
pub struct CaptureStatsSnapshot {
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

impl CaptureStatsSnapshot {
    /// Compute the full [`CaptureSummary`] using `O(N)` selection on `scratch`.
    #[must_use]
    pub fn summarize(self, elapsed_secs: f64, scratch: &mut [f64]) -> CaptureSummary {
        let elapsed = elapsed_secs.max(0.001);
        let avg_fps = self.accepted_frames as f64 / elapsed;
        let denom = self.accepted_frames + self.dropped_frames;
        let dropped_frame_pct = if denom == 0 {
            0.0
        } else {
            (self.dropped_frames as f64 / denom as f64) * 100.0
        };

        let (interval_min_ms, interval_avg_ms, interval_p95_ms, interval_p99_ms, interval_max_ms) =
            if self.interval_count == 0 || scratch.is_empty() {
                (0.0, 0.0, 0.0, 0.0, 0.0)
            } else {
                let avg = self.interval_sum_ms / self.interval_count as f64;
                let (p95, p99) = percentiles_p95_p99_f64(scratch);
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
    /// Maximum number of recent frame intervals retained in memory for percentile computation.
    pub const MAX_RETAINED_INTERVALS: usize = MAX_RETAINED_INTERVALS;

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

    /// Copy scalar counters and the bounded interval ring into a reusable `scratch` buffer.
    ///
    /// Call this under a short mutex hold, drop the lock immediately, and then call
    /// [`CaptureStatsSnapshot::summarize`] outside the lock so percentile selection never
    /// stalls the WGC `FrameArrived` callback.
    #[must_use]
    pub fn snapshot_into(&self, scratch: &mut Vec<f64>) -> CaptureStatsSnapshot {
        scratch.clear();
        let (front, back) = self.recent_intervals_ms.as_slices();
        scratch.reserve(front.len() + back.len());
        scratch.extend_from_slice(front);
        scratch.extend_from_slice(back);
        CaptureStatsSnapshot {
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
        let snapshot = self.snapshot_into(scratch);
        snapshot.summarize(elapsed_secs, scratch)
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

    fn reference_p95_p99_f64(samples: &[f64]) -> (f64, f64) {
        if samples.is_empty() {
            return (0.0, 0.0);
        }
        let mut sorted = samples.to_vec();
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
    fn select_nth_percentiles_match_full_sort_bit_for_bit_across_edge_cases() {
        let mut full_4096 = Vec::with_capacity(MAX_RETAINED_INTERVALS);
        let mut state: u64 = 0x5EED_CAFE_1234_5678;
        for i in 0..MAX_RETAINED_INTERVALS {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let val = 5.0 + (state % 2000) as f64 * 0.01 + if i % 101 == 0 { 25.0 } else { 0.0 };
            full_4096.push(val);
        }

        let cases: Vec<Vec<f64>> = vec![
            vec![],
            vec![6.25],
            vec![16.0, 4.0],
            vec![4.0, 16.0],
            vec![7.5; 25],
            vec![9.0, 1.0, 5.0, 5.0, 2.0, 8.0, 3.0, 12.0, 4.0, 6.0],
            vec![
                -0.0,
                0.0,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::NAN,
                3.5,
                1.25,
            ],
            vec![
                f64::NAN,
                f64::INFINITY,
                100.0,
                1.0,
                2.0,
                3.0,
                4.0,
                5.0,
                6.0,
                7.0,
                8.0,
                9.0,
                10.0,
                11.0,
                12.0,
                13.0,
                14.0,
                15.0,
                16.0,
                17.0,
                18.0,
                19.0,
                20.0,
                f64::NEG_INFINITY,
            ],
            full_4096,
        ];

        for case in cases {
            let expected = reference_p95_p99_f64(&case);
            let mut scratch = case.clone();
            let actual = percentiles_p95_p99_f64(&mut scratch);
            assert_eq!(
                actual.0.to_bits(),
                expected.0.to_bits(),
                "p95 mismatch for len={}",
                case.len()
            );
            assert_eq!(
                actual.1.to_bits(),
                expected.1.to_bits(),
                "p99 mismatch for len={}",
                case.len()
            );
        }
    }

    #[test]
    fn snapshot_into_handles_wrapped_ring_and_reuses_scratch_capacity() {
        let mut stats = CaptureStats::with_capacity(MAX_RETAINED_INTERVALS);
        let mut ts = 0_i64;
        // Exceed MAX_RETAINED_INTERVALS so the VecDeque wraps around internally.
        for i in 0..(MAX_RETAINED_INTERVALS + 777) {
            stats.record_accepted(QpcTimestamp::from_hns(ts));
            let step_ms = 6 + (i % 19) as i64;
            ts += step_ms * HNS_PER_MILLISECOND;
        }

        let mut scratch = Vec::with_capacity(MAX_RETAINED_INTERVALS);
        let ptr_before = scratch.as_ptr();
        let snap = stats.snapshot_into(&mut scratch);
        assert_eq!(scratch.len(), MAX_RETAINED_INTERVALS);
        assert_eq!(
            scratch.as_ptr(),
            ptr_before,
            "scratch should not reallocate"
        );

        let from_snap = snap.summarize(42.0, &mut scratch);
        let direct = stats.summarize(42.0);
        assert_eq!(from_snap, direct);
    }
}
