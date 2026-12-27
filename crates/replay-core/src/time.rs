use serde::{Deserialize, Serialize};

/// Number of 100-nanosecond (HNS) ticks per second (Windows Media Foundation / WinRT TimeSpan unit).
pub const HNS_PER_SECOND: i64 = 10_000_000;
/// Number of 100-nanosecond (HNS) ticks per millisecond.
pub const HNS_PER_MILLISECOND: i64 = 10_000;

/// Monotonic timestamp in 100-nanosecond (HNS) units on the shared QPC clock.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct QpcTimestamp(pub i64);

impl QpcTimestamp {
    /// Construct directly from 100-nanosecond ticks.
    #[must_use]
    pub const fn from_hns(hns: i64) -> Self {
        Self(hns)
    }

    /// Raw 100-nanosecond value.
    #[must_use]
    pub const fn as_hns(self) -> i64 {
        self.0
    }

    /// Signed difference (`self - earlier`) in 100-nanosecond ticks.
    #[must_use]
    pub const fn checked_delta_hns(self, earlier: Self) -> Option<i64> {
        self.0.checked_sub(earlier.0)
    }

    /// Positive interval (`self - earlier`) in milliseconds, or `None` if `self < earlier`.
    #[must_use]
    pub fn delta_ms(self, earlier: Self) -> Option<f64> {
        let delta = self.checked_delta_hns(earlier)?;
        if delta < 0 {
            return None;
        }
        Some(delta as f64 / HNS_PER_MILLISECOND as f64)
    }
}

/// Convert raw `QueryPerformanceCounter` ticks and `QueryPerformanceFrequency`
/// into 100-nanosecond (HNS) units without intermediate `i64` overflow.
#[must_use]
pub fn qpc_ticks_to_hns(ticks: i64, frequency: i64) -> Option<QpcTimestamp> {
    if ticks < 0 || frequency <= 0 {
        return None;
    }
    let hns = (ticks as u128)
        .checked_mul(HNS_PER_SECOND as u128)?
        .checked_div(frequency as u128)?;
    i64::try_from(hns).ok().map(QpcTimestamp::from_hns)
}

/// Format an integer number of seconds as `"MM:SS"`.
#[must_use]
pub fn format_mm_ss(total_secs: impl Into<u32>) -> String {
    let total_secs = total_secs.into();
    format!("{:02}:{:02}", total_secs / 60, total_secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qpc_conversion_avoids_overflow_at_high_uptime() {
        // Standard Windows 10 MHz QPC frequency after ~30 days uptime.
        let freq = 10_000_000_i64;
        let thirty_days_ticks = freq * 60 * 60 * 24 * 30;
        let ts = qpc_ticks_to_hns(thirty_days_ticks, freq).expect("valid conversion");
        assert_eq!(ts.as_hns(), thirty_days_ticks);
    }

    #[test]
    fn qpc_conversion_handles_non_10mhz_frequency() {
        // 3.579545 MHz crystal frequency.
        let freq = 3_579_545_i64;
        let one_sec = qpc_ticks_to_hns(freq, freq).expect("valid");
        assert_eq!(one_sec.as_hns(), HNS_PER_SECOND);
    }

    #[test]
    fn delta_ms_rejects_backwards_timestamps() {
        let t1 = QpcTimestamp::from_hns(20_000_000);
        let t0 = QpcTimestamp::from_hns(10_000_000);
        assert_eq!(t1.delta_ms(t0), Some(1000.0));
        assert_eq!(t0.delta_ms(t1), None);
    }
}
