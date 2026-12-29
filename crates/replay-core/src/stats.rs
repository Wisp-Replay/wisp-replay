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

    #[must_use]
    pub fn summarize(&self, elapsed_secs: f64) -> CaptureSummary {
        let elapsed = elapsed_secs.max(0.001);
        let avg_fps = self.accepted_frames as f64 / elapsed;
        let denom = self.accepted_frames + self.dropped_frames;
        let dropped_frame_pct = if denom == 0 {
            0.0
        } else {
            (self.dropped_frames as f64 / denom as f64) * 100.0
        };

        let (interval_min_ms, interval_avg_ms, interval_p95_ms, interval_p99_ms, interval_max_ms) =
            if self.interval_count == 0 {
                (0.0, 0.0, 0.0, 0.0, 0.0)
            } else {
                let mut sorted: Vec<f64> = self.recent_intervals_ms.iter().copied().collect();
                sorted.sort_by(f64::total_cmp);
                let avg = self.interval_sum_ms / self.interval_count as f64;
                let p95_idx = ((sorted.len() as f64 * 0.95).ceil() as usize)
                    .saturating_sub(1)
                    .min(sorted.len() - 1);
                let p99_idx = ((sorted.len() as f64 * 0.99).ceil() as usize)
                    .saturating_sub(1)
                    .min(sorted.len() - 1);
                let p95 = sorted[p95_idx];
                let p99 = sorted[p99_idx];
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::HNS_PER_MILLISECOND;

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
}
