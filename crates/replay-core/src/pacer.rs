use crate::time::{HNS_PER_SECOND, QpcTimestamp};

/// Decision returned by [`FramePacer`] for each arriving capture frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaceDecision {
    /// Forward this frame to the downstream GPU pipeline / `GpuFrameTap`.
    Accept,
    /// Monitor refresh exceeded target FPS; intentionally skip without counting a drop.
    SkipExcess,
    /// Arriving timestamp was equal to or earlier than the last accepted timestamp.
    NonMonotonic,
}

/// Drift-free timestamp-gated pacer that down-samples high-refresh displays
/// (e.g., 164 Hz / 240 Hz) to the configured capture FPS (e.g., 60 fps) with zero spin-waiting.
#[derive(Clone, Debug)]
pub struct FramePacer {
    interval_hns: i64,
    next_deadline_hns: Option<i64>,
    last_accepted: Option<QpcTimestamp>,
}

impl FramePacer {
    /// Create a pacer for the requested target frame rate (`>= 1`).
    #[must_use]
    pub fn new(target_fps: u32) -> Self {
        let fps = i64::from(target_fps.max(1));
        let interval_hns = HNS_PER_SECOND / fps;
        Self {
            interval_hns,
            next_deadline_hns: None,
            last_accepted: None,
        }
    }

    /// Evaluate whether a frame arriving at `ts` should be accepted or skipped.
    pub fn evaluate(&mut self, ts: QpcTimestamp) -> PaceDecision {
        if let Some(last) = self.last_accepted
            && ts <= last
        {
            return PaceDecision::NonMonotonic;
        }

        // Allow a small 15% jitter tolerance before the nominal deadline so
        // 164 Hz / 144 Hz refresh cadence locks cleanly onto ~60 fps without stutter.
        let jitter_tolerance = self.interval_hns / 7;

        match self.next_deadline_hns {
            None => {
                self.last_accepted = Some(ts);
                self.next_deadline_hns = Some(ts.as_hns() + self.interval_hns);
                PaceDecision::Accept
            }
            Some(deadline) => {
                if ts.as_hns() + jitter_tolerance < deadline {
                    return PaceDecision::SkipExcess;
                }
                self.last_accepted = Some(ts);
                // Advance deadline cleanly without accumulating drift; if the desktop
                // was idle for > 2 frames, re-anchor to the fresh arrival timestamp.
                let advanced = deadline + self.interval_hns;
                self.next_deadline_hns = if ts.as_hns() > advanced {
                    Some(ts.as_hns() + self.interval_hns)
                } else {
                    Some(advanced)
                };
                PaceDecision::Accept
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsamples_164hz_stream_close_to_60fps() {
        let mut pacer = FramePacer::new(60);
        let step_hns = HNS_PER_SECOND / 164;
        let mut accepted = 0_u32;
        let mut skipped = 0_u32;

        // Simulate 10 seconds at 164 Hz (1,640 frames).
        for i in 0..1640_i64 {
            let ts = QpcTimestamp::from_hns(i * step_hns);
            match pacer.evaluate(ts) {
                PaceDecision::Accept => accepted += 1,
                PaceDecision::SkipExcess => skipped += 1,
                PaceDecision::NonMonotonic => panic!("unexpected non-monotonic frame"),
            }
        }

        let avg_fps = f64::from(accepted) / 10.0;
        assert!(
            (58.0..=62.0).contains(&avg_fps),
            "expected ~60 fps from 164 Hz input, got {avg_fps:.2} fps (accepted={accepted}, skipped={skipped})"
        );
        assert!(skipped > 900);
    }

    #[test]
    fn rejects_non_monotonic_timestamps() {
        let mut pacer = FramePacer::new(60);
        assert_eq!(
            pacer.evaluate(QpcTimestamp::from_hns(1_000_000)),
            PaceDecision::Accept
        );
        assert_eq!(
            pacer.evaluate(QpcTimestamp::from_hns(1_000_000)),
            PaceDecision::NonMonotonic
        );
        assert_eq!(
            pacer.evaluate(QpcTimestamp::from_hns(999_999)),
            PaceDecision::NonMonotonic
        );
    }

    #[test]
    fn reanchors_cleanly_after_idle_gap() {
        let mut pacer = FramePacer::new(60);
        assert_eq!(
            pacer.evaluate(QpcTimestamp::from_hns(0)),
            PaceDecision::Accept
        );
        // 5-second idle gap (static desktop).
        let after_idle = 5 * HNS_PER_SECOND;
        assert_eq!(
            pacer.evaluate(QpcTimestamp::from_hns(after_idle)),
            PaceDecision::Accept
        );
        // Immediate duplicate 1ms later should be skipped rather than burst-accepted.
        assert_eq!(
            pacer.evaluate(QpcTimestamp::from_hns(after_idle + 10_000)),
            PaceDecision::SkipExcess
        );
    }

    #[test]
    fn paces_240hz_and_165hz_streams_cleanly_at_160fps() {
        let mut pacer = FramePacer::new(160);
        let step_240 = HNS_PER_SECOND / 240;
        let mut accepted = 0_u32;
        for i in 0..2400_i64 {
            if pacer.evaluate(QpcTimestamp::from_hns(i * step_240)) == PaceDecision::Accept {
                accepted += 1;
            }
        }
        let avg = f64::from(accepted) / 10.0;
        assert!(
            (156.0..=164.0).contains(&avg),
            "expected ~160 fps from 240 Hz input, got {avg:.2} fps"
        );

        let mut pacer165 = FramePacer::new(160);
        let step_165 = HNS_PER_SECOND / 165;
        let mut acc165 = 0_u32;
        for i in 0..1650_i64 {
            if pacer165.evaluate(QpcTimestamp::from_hns(i * step_165)) == PaceDecision::Accept {
                acc165 += 1;
            }
        }
        let avg165 = f64::from(acc165) / 10.0;
        assert!(
            (156.0..=165.0).contains(&avg165),
            "expected ~160 fps from 165 Hz input, got {avg165:.2} fps"
        );
    }
}
