use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use replay_core::{AppConfig, MAX_LONG_CLIP_SECS, MIN_LONG_CLIP_SECS};

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve the default per-user `config.toml` path (`%APPDATA%\Wisp\config.toml`).
#[must_use]
pub fn default_config_path() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("Wisp").join("config.toml"))
        .unwrap_or_else(|| PathBuf::from("config.toml"))
}

fn legacy_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("Clipping-Vid-App").join("config.toml"))
}

/// Resolve the default clips output directory (`%USERPROFILE%\Videos\Wisp`).
#[must_use]
pub fn default_clips_dir() -> PathBuf {
    dirs::video_dir()
        .map(|d| d.join("Wisp"))
        .unwrap_or_else(|| PathBuf::from("clips"))
}

/// Load `config.toml` from `path`, transparently migrating from legacy
/// `%APPDATA%\Clipping-Vid-App\config.toml` on first launch when `path` does not yet exist.
///
/// If an existing `config.toml` contains an unknown future enum variant or sub-table, salvages
/// all valid fields (including `clips_dir`, hotkeys, and encoder settings) without clobbering
/// the file with blank defaults.
pub fn load_or_default(path: &Path) -> AppConfig {
    let fallback = AppConfig {
        clips_dir: default_clips_dir(),
        ..AppConfig::default()
    };
    if let Ok(raw) = fs::read_to_string(path) {
        if let Some(parsed) = parse_and_migrate_config(&raw) {
            return parsed;
        }
        if let Some(salvaged) = salvage_forward_compat_config(&raw) {
            return salvaged;
        }
        // Existing config was unreadable/corrupt: back up rather than silently overwriting.
        let backup = path.with_extension("toml.bak");
        let _ = fs::copy(path, backup);
        return fallback;
    }
    if !path.exists()
        && path == default_config_path()
        && let Some(legacy) = legacy_config_path()
        && let Ok(raw) = fs::read_to_string(&legacy)
        && let Some(parsed) =
            parse_and_migrate_config(&raw).or_else(|| salvage_forward_compat_config(&raw))
    {
        let _ = save_config(path, &parsed);
        return parsed;
    }
    let _ = save_config(path, &fallback);
    fallback
}

/// Parse `raw` TOML into [`AppConfig`] and apply forward-compatible field migrations:
/// - Legacy configs written before `long_clip_secs` existed inherit `replay.lookback_secs`
///   (preserving existing users' previous long-clip duration, including buffers `< 60s`).
/// - Configs where `long_clip_secs` exceeds `replay.lookback_secs` are clamped safely.
fn parse_and_migrate_config(raw: &str) -> Option<AppConfig> {
    let val: toml::Value = toml::from_str(raw).ok()?;
    let has_long_clip = val
        .as_table()
        .is_some_and(|tbl| tbl.contains_key("long_clip_secs"));
    let mut parsed: AppConfig = val.try_into().ok()?;
    apply_long_clip_migration(&mut parsed, has_long_clip);
    parsed.validate().ok()?;
    Some(parsed)
}

fn apply_long_clip_migration(cfg: &mut AppConfig, has_explicit_long_clip: bool) {
    if !has_explicit_long_clip {
        cfg.long_clip_secs = cfg
            .replay
            .lookback_secs
            .clamp(MIN_LONG_CLIP_SECS, MAX_LONG_CLIP_SECS);
    } else if cfg.long_clip_secs > cfg.replay.lookback_secs {
        cfg.clamp_long_clip_to_buffer();
    }
}

/// Salvage a `config.toml` written by a newer release (e.g. containing unknown future enum
/// variants or incompatible fields) by retaining every valid top-level key while preserving
/// `clips_dir`, hotkeys, replay settings, and auto-clip config.
fn salvage_forward_compat_config(raw: &str) -> Option<AppConfig> {
    let val: toml::Value = toml::from_str(raw).ok()?;
    let tbl = val.as_table()?;

    // Keep every top-level key that does not break deserialization/validation.
    // Insert `[replay]` first so dependent fields like `long_clip_secs` validate against the
    // saved `lookback_secs` instead of the default 60s window.
    let mut kept = toml::map::Map::new();
    if let Some(replay_val) = tbl.get("replay") {
        let mut candidate = kept.clone();
        candidate.insert("replay".to_string(), replay_val.clone());
        if let Ok(mut parsed) = toml::Value::Table(candidate.clone()).try_into::<AppConfig>() {
            apply_long_clip_migration(&mut parsed, false);
            if parsed.validate().is_ok() {
                kept = candidate;
            }
        }
    }
    for (k, v) in tbl.iter() {
        if k == "replay" {
            continue;
        }
        let mut candidate = kept.clone();
        candidate.insert(k.clone(), v.clone());
        if let Ok(mut parsed) = toml::Value::Table(candidate.clone()).try_into::<AppConfig>() {
            apply_long_clip_migration(&mut parsed, candidate.contains_key("long_clip_secs"));
            if parsed.validate().is_ok() {
                kept = candidate;
            }
        }
    }
    if kept.is_empty() {
        return None;
    }
    let kept_has_long_clip = kept.contains_key("long_clip_secs");
    toml::Value::Table(kept)
        .try_into::<AppConfig>()
        .ok()
        .map(|mut cfg| {
            apply_long_clip_migration(&mut cfg, kept_has_long_clip);
            cfg
        })
        .filter(|cfg| cfg.validate().is_ok())
}

/// Persist `config` as readable TOML to `path` using an atomic temp-file write +
/// `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)` on Windows so a crash or
/// power loss mid-save can never truncate or corrupt `config.toml`.
pub fn save_config(path: &Path, config: &AppConfig) -> Result<(), String> {
    config.validate().map_err(|e| e.to_string())?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("create config dir failed: {e}"))?;
    let body = toml::to_string_pretty(config).map_err(|e| format!("serialize config: {e}"))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("create temp config {}: {e}", tmp_path.display()))?;
        file.write_all(body.as_bytes())
            .map_err(|e| format!("write temp config {}: {e}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|e| format!("sync temp config {}: {e}", tmp_path.display()))?;
        drop(file);
        replace_file_atomically(&tmp_path, path)
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

#[cfg(windows)]
fn replace_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use std::thread;
    use std::time::Duration;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows_core::PCWSTR;

    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;

    let mut last_err = None;
    for attempt in 0..3 {
        // SAFETY: Both `src_w` and `dst_w` are valid NUL-terminated UTF-16 paths on the same volume.
        match unsafe { MoveFileExW(PCWSTR(src_w.as_ptr()), PCWSTR(dst_w.as_ptr()), flags) } {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    Err(format!(
        "atomic replace {} -> {}: {}",
        src.display(),
        dst.display(),
        last_err.map_or_else(|| "unknown Win32 error".to_string(), |e| e.to_string())
    ))
}

#[cfg(not(windows))]
fn replace_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    fs::rename(src, dst).map_err(|e| format!("rename {} -> {}: {e}", src.display(), dst.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_core::{CaptureTarget, MicChannelMode, MicInputMode, RateControlMode};

    #[test]
    fn config_toml_roundtrip_preserves_custom_preset() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.mic_channel_mode, MicChannelMode::Mono);
        cfg.replay.lookback_secs = 90;
        cfg.replay.bitrate_mbps = 35;
        cfg.replay.fps = 60;
        cfg.replay.rate_control = RateControlMode::Cbr;
        cfg.target = CaptureTarget::WindowTitleContains("VALORANT".into());
        cfg.save_hotkey = "Ctrl+Shift+F9".into();
        cfg.system_volume_pct = 85;
        cfg.mic_mode = MicInputMode::PushToTalk;
        cfg.mic_ptt_key = "Mouse4".into();
        cfg.mic_volume_pct = 90;
        cfg.mic_boost_pct = 25;
        cfg.mic_channel_mode = MicChannelMode::Left;

        let text = toml::to_string_pretty(&cfg).expect("serialize");
        let parsed: AppConfig = toml::from_str(&text).expect("deserialize");
        assert_eq!(parsed, cfg);
        assert!(parsed.validate().is_ok());

        // Existing configs without `mic_channel_mode` default cleanly to `Mono`.
        let legacy_toml: AppConfig = toml::from_str("mic_volume_pct = 80\n").expect("legacy toml");
        assert_eq!(legacy_toml.mic_channel_mode, MicChannelMode::Mono);

        // Resilient `WindowApp` target roundtrips cleanly through TOML persistence.
        let app_cfg = AppConfig {
            target: CaptureTarget::WindowApp {
                exe_name: "chrome.exe".into(),
                title_hint: "YouTube - Google Chrome".into(),
            },
            ..AppConfig::default()
        };
        let app_text = toml::to_string_pretty(&app_cfg).expect("serialize window-app");
        let app_parsed: AppConfig = toml::from_str(&app_text).expect("deserialize window-app");
        assert_eq!(app_parsed, app_cfg);
        assert!(app_parsed.validate().is_ok());
    }

    #[test]
    fn salvages_clips_dir_and_settings_from_config_with_unknown_enum_variant() {
        let dir = std::env::temp_dir().join(format!("wisp-cfg-salvage-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.toml");
        let raw = r#"
clips_dir = 'G:\Clipping-Vid-App'
audio_track_mode = "future-spatial-99"
save_hotkey = "Ctrl+Shift+F10"

[replay]
lookback_secs = 120
fps = 160
"#;
        // Prove the normal parser rejects the unknown variant so `load_or_default` truly
        // exercises `salvage_forward_compat_config`.
        assert!(parse_and_migrate_config(raw).is_none());
        fs::write(&cfg_path, raw).expect("write test config");

        let loaded = load_or_default(&cfg_path);
        assert_eq!(loaded.clips_dir, PathBuf::from(r"G:\Clipping-Vid-App"));
        assert_eq!(loaded.save_hotkey, "Ctrl+Shift+F10");
        assert_eq!(
            loaded.audio_track_mode,
            AppConfig::default().audio_track_mode
        );
        assert_eq!(loaded.replay.fps, 160);
        assert_eq!(loaded.replay.lookback_secs, 120);
        // Config without `long_clip_secs` inherits `lookback_secs` seamlessly.
        assert_eq!(loaded.long_clip_secs, 120);
        // Must not overwrite the newer-release config file on load!
        let still_on_disk = fs::read_to_string(&cfg_path).expect("read config back");
        assert!(still_on_disk.contains("future-spatial-99"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_config_replaces_atomically_without_leaving_temp_files() {
        let dir = std::env::temp_dir().join(format!("wisp-cfg-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        let cfg_path = dir.join("config.toml");

        let mut cfg1 = AppConfig::default();
        cfg1.replay.lookback_secs = 45;
        cfg1.long_clip_secs = 45;
        save_config(&cfg_path, &cfg1).expect("initial atomic save");
        assert_eq!(load_or_default(&cfg_path).replay.lookback_secs, 45);

        let mut cfg2 = cfg1.clone();
        cfg2.replay.lookback_secs = 90;
        cfg2.save_hotkey = "Ctrl+Shift+F8".into();
        save_config(&cfg_path, &cfg2).expect("overwrite atomic save");
        let reloaded = load_or_default(&cfg_path);
        assert_eq!(reloaded.replay.lookback_secs, 90);
        assert_eq!(reloaded.save_hotkey, "Ctrl+Shift+F8");

        // Invalid config must fail validation before touching the existing config.toml.
        let mut bad = cfg2.clone();
        bad.replay.fps = 0;
        assert!(save_config(&cfg_path, &bad).is_err());
        assert_eq!(load_or_default(&cfg_path).replay.lookback_secs, 90);

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("read test dir")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "atomic save left temp files behind: {leftovers:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_config_and_preserves_independent_long_clip_length() {
        let dir = std::env::temp_dir().join(format!("wisp-cfg-longclip-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        // 1. Legacy config with short buffer (30s) and no `long_clip_secs` must migrate to 30s cleanly.
        let legacy_30 = dir.join("legacy_30.toml");
        fs::write(&legacy_30, "[replay]\nlookback_secs = 30\n").expect("write legacy 30s");
        let loaded_30 = load_or_default(&legacy_30);
        assert_eq!(loaded_30.replay.lookback_secs, 30);
        assert_eq!(loaded_30.long_clip_secs, 30);

        // 2. Modern config with 20-min buffer (1200s) and independent 2-min long clip (120s).
        let decoupled = dir.join("decoupled.toml");
        fs::write(
            &decoupled,
            "long_clip_secs = 120\n\n[replay]\nlookback_secs = 1200\n",
        )
        .expect("write decoupled");
        let loaded_dec = load_or_default(&decoupled);
        assert_eq!(loaded_dec.replay.lookback_secs, 1200);
        assert_eq!(loaded_dec.long_clip_secs, 120);
        assert_eq!(loaded_dec.effective_long_clip_secs(), 120);

        // 3. Hand-edited config where `long_clip_secs > lookback_secs` clamps safely without data loss.
        let clamped = dir.join("clamped.toml");
        fs::write(
            &clamped,
            "clips_dir = 'G:\\MyClips'\nlong_clip_secs = 300\n\n[replay]\nlookback_secs = 60\n",
        )
        .expect("write clamped");
        let loaded_clamped = load_or_default(&clamped);
        assert_eq!(loaded_clamped.clips_dir, PathBuf::from(r"G:\MyClips"));
        assert_eq!(loaded_clamped.replay.lookback_secs, 60);
        assert_eq!(loaded_clamped.long_clip_secs, 60);

        let _ = fs::remove_dir_all(&dir);
    }
}
