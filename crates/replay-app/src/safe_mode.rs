//! Lightweight startup crash-loop safe-mode sentinel.
//!
//! Tracks consecutive early crashes before the daemon reaches [`HEALTHY_UPTIME_SECS`] (10 seconds)
//! of healthy uptime. After [`SAFE_MODE_CRASH_THRESHOLD`] (2) consecutive early crashes, the next
//! launch automatically activates Safe Mode:
//! - Forces universal `H.264` 8-bit SDR (`hdr_10bit = false`)
//! - Pauses Instant Replay capture (`auto_start_replay = false`) so the user can open Settings,
//!   switch encoders/capture targets, or export diagnostics without getting trapped in a crash loop.
//!
//! Uses a tiny plain-text sentinel file next to `config.toml` (`startup-sentinel.txt`) with zero
//! background threads and zero idle disk I/O (deleted immediately once 10s healthy uptime or clean
//! shutdown is reached).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use replay_core::{AppConfig, VideoCodec};
use tracing::{info, warn};

/// Number of consecutive early crashes before Safe Mode activates on the next launch.
pub const SAFE_MODE_CRASH_THRESHOLD: u32 = 2;
/// Healthy uptime threshold before the startup sentinel is cleared.
pub const HEALTHY_UPTIME_SECS: u64 = 10;
/// Duration helper for [`HEALTHY_UPTIME_SECS`].
pub const HEALTHY_UPTIME: Duration = Duration::from_secs(HEALTHY_UPTIME_SECS);

/// Resolve the startup crash-loop sentinel file alongside `config.toml`.
#[must_use]
pub fn sentinel_path_for_config(config_path: &Path) -> PathBuf {
    config_path.with_file_name("startup-sentinel.txt")
}

/// Active startup sentinel tracking early-crash count for the current daemon process.
#[derive(Debug)]
pub struct StartupSentinel {
    path: PathBuf,
    prior_early_crashes: u32,
    safe_mode_triggered: bool,
    cleared: bool,
}

impl StartupSentinel {
    /// Record startup attempt on disk and determine whether Safe Mode should activate.
    #[must_use]
    pub fn begin(path: PathBuf) -> Self {
        let prior_early_crashes = read_crash_count(&path);
        let safe_mode_triggered = prior_early_crashes >= SAFE_MODE_CRASH_THRESHOLD;
        let next_count = prior_early_crashes.saturating_add(1);
        write_crash_count(&path, next_count);
        if safe_mode_triggered {
            warn!(
                prior_early_crashes,
                sentinel = %path.display(),
                "detected consecutive early crashes before 10s healthy uptime; activating Safe Mode (H.264 8-bit SDR + paused capture)"
            );
        }
        Self {
            path,
            prior_early_crashes,
            safe_mode_triggered,
            cleared: false,
        }
    }

    /// True if 2+ consecutive prior launches terminated abnormally before 10s healthy uptime.
    #[must_use]
    pub const fn is_safe_mode(&self) -> bool {
        self.safe_mode_triggered
    }

    /// Count of consecutive incomplete/crashed launches observed at startup.
    #[must_use]
    pub const fn prior_early_crashes(&self) -> u32 {
        self.prior_early_crashes
    }

    /// Apply Safe Mode runtime fallback overrides (H.264 8-bit SDR + paused capture) without
    /// mutating the user's `clips_dir`, hotkeys, or persisted `config.toml` on disk.
    pub fn apply_safe_mode_overrides(&self, config: &mut AppConfig) {
        if !self.safe_mode_triggered {
            return;
        }
        config.replay.codec = VideoCodec::H264;
        config.replay.hdr_10bit = false;
        config.auto_start_replay = false;
    }

    /// Mark the daemon as having survived [`HEALTHY_UPTIME_SECS`] cleanly, deleting the sentinel.
    pub fn mark_healthy(&mut self) {
        if self.cleared {
            return;
        }
        self.cleared = true;
        clear_sentinel_file(&self.path);
        info!(
            uptime_secs = HEALTHY_UPTIME_SECS,
            "reached healthy uptime threshold; cleared startup crash-loop sentinel"
        );
    }

    /// Mark a clean user/OS shutdown (even before 10s uptime), deleting the sentinel so normal
    /// quick exits never accumulate toward Safe Mode.
    pub fn mark_clean_exit(&mut self) {
        if self.cleared {
            return;
        }
        self.cleared = true;
        clear_sentinel_file(&self.path);
    }
}

fn read_crash_count(path: &Path) -> u32 {
    let Ok(raw) = fs::read_to_string(path) else {
        return 0;
    };
    raw.trim().parse::<u32>().unwrap_or(0)
}

fn write_crash_count(path: &Path, count: u32) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, format!("{count}\n"));
}

fn clear_sentinel_file(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_sentinel(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wisp-sentinel-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create sentinel test dir");
        dir.join("startup-sentinel.txt")
    }

    #[test]
    fn clean_exit_and_healthy_uptime_clear_sentinel() {
        let path = temp_sentinel("clean");

        let mut s1 = StartupSentinel::begin(path.clone());
        assert!(!s1.is_safe_mode());
        assert!(path.exists());
        s1.mark_healthy();
        assert!(!path.exists());

        let mut s2 = StartupSentinel::begin(path.clone());
        assert!(!s2.is_safe_mode());
        s2.mark_clean_exit();
        assert!(!path.exists());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn two_consecutive_early_crashes_activate_safe_mode_overrides() {
        let path = temp_sentinel("loop");

        // Crash #1 (sentinel dropped without mark_healthy / mark_clean_exit)
        let s1 = StartupSentinel::begin(path.clone());
        assert!(!s1.is_safe_mode());
        assert_eq!(s1.prior_early_crashes(), 0);
        drop(s1);

        // Crash #2 (still below threshold 2)
        let s2 = StartupSentinel::begin(path.clone());
        assert!(!s2.is_safe_mode());
        assert_eq!(s2.prior_early_crashes(), 1);
        drop(s2);

        // Launch #3: 2 consecutive early crashes -> Safe Mode activates!
        let mut s3 = StartupSentinel::begin(path.clone());
        assert!(s3.is_safe_mode());
        assert_eq!(s3.prior_early_crashes(), 2);

        let mut cfg = AppConfig::default();
        cfg.replay.codec = VideoCodec::Av1;
        cfg.replay.hdr_10bit = true;
        cfg.auto_start_replay = true;
        cfg.save_hotkey = "Ctrl+Shift+F7".into();

        s3.apply_safe_mode_overrides(&mut cfg);
        assert_eq!(cfg.replay.codec, VideoCodec::H264);
        assert!(!cfg.replay.hdr_10bit);
        assert!(!cfg.auto_start_replay);
        assert_eq!(cfg.save_hotkey, "Ctrl+Shift+F7");

        // Surviving 10s healthy uptime resets the sentinel so next launch is normal.
        s3.mark_healthy();
        let mut s4 = StartupSentinel::begin(path.clone());
        assert!(!s4.is_safe_mode());
        assert_eq!(s4.prior_early_crashes(), 0);
        s4.mark_clean_exit();

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupt_sentinel_file_degrades_gracefully() {
        let path = temp_sentinel("corrupt");
        fs::write(&path, "not-a-number\n").expect("write corrupt sentinel");
        let mut s = StartupSentinel::begin(path.clone());
        assert!(!s.is_safe_mode());
        assert_eq!(s.prior_early_crashes(), 0);
        s.mark_clean_exit();
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
