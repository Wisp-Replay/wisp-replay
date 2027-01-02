#![cfg_attr(not(test), windows_subsystem = "windows")]

mod account_addon;
mod audio_isolation_cli;
mod clip_remix;
mod companion_ipc;
mod config_io;
mod continuous_rec;
mod control_api;
mod dcomp_presenter;
mod diagnostics;
mod engine;
mod feedback;
mod hud;
mod instance;
mod ipc;
mod logging;
mod player;
mod safe_mode;
mod startup;
mod telemetry;
mod toast;
mod tray;
mod tray_menu;
mod uninstall;
mod updater;
mod valorant_autoclip_tap;
mod win32_util;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand, ValueEnum};
use replay_capture::{
    D3d11Context, GpuColorConverter, LatestFrameSlot, NoopFrameTap, ProcessTelemetry, WgcCapturer,
    WinRtGuard, YuvOutputFormat, extract_video_thumbnail, is_monitor_hdr,
    list_capture_sources_with_previews, list_dxgi_adapters, list_monitors_info,
    list_visible_app_processes, resolve_target,
};
use replay_core::{
    AppConfig, AudioTrackMode, BufferStorageMode, CaptureTarget, DIAG_SCENARIO_ID_MAX_LEN,
    EncodedAudioPacket, EncodedVideoPacket, EngineCommand, EngineState, EngineStatus,
    HNS_PER_SECOND, MaintenanceShutdownResponse, MicInputMode, NoiseSuppressionMode,
    NotificationPosition, QpcTimestamp, RateControlMode, ReplaySettings, RunningAudioApp,
    ToastMessage, ToastTone, VideoCodec, normalize_exe_name, resolve_diag_scenario_id,
    sanitize_scenario_id,
};
use replay_encode::{
    DirectNvencEncoder, HardwareVideoEncoder, MfHardwareVideoEncoder, NativeAacEncoder,
    VideoEncoder, detect_hardware_vendor, list_hardware_video_mfts, probe_direct_nvenc_codecs,
    probe_hardware_video_codecs_for_adapter,
};
use replay_mux::{probe_mp4_duration_secs, trim_mp4_lossless, write_h264_mp4_file};
use replay_ui::{InitialTab, UiCallbacks, run_control_ui};
use tracing::{error, info, warn};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
};

use crate::audio_isolation_cli::{
    AudioIsolationMode, run_audio_emit_fixture, run_audio_isolation_test, run_audio_probe,
};
use crate::clip_remix::{
    RemixClipCliArgs, RemixPcmSource, copy_audio_manifest_sidecar, export_remixed_clip,
    export_remixed_wav, probe_clip_audio, run_remix_clip_cli, scan_clip_audio_waveforms,
};
use crate::config_io::{default_config_path, load_or_default};
use crate::engine::{
    ReplayEngine, dispatch_bookmark, dispatch_manual_save, dispatch_screenshot, dispatch_short_save,
};
use crate::hud::HudGuard;
use crate::instance::SingleInstanceGuard;
use crate::ipc::{IpcClient, IpcClientBridge, IpcRequest, IpcServerCallbacks, IpcServerGuard};
use crate::logging::{default_log_file_path, init_logging, install_panic_hook};
use crate::safe_mode::{HEALTHY_UPTIME, StartupSentinel, sentinel_path_for_config};
use crate::startup::sync_windows_startup;
use crate::toast::ToastGuard;
use crate::tray::{
    TrayCallbacks, TrayGuard, close_existing_app_window, focus_existing_app_window,
    open_in_windows_shell, open_url_in_browser, reveal_in_explorer,
};

#[derive(Debug, Parser)]
#[command(
    name = "wisp",
    version = replay_core::APP_VERSION,
    about = "Wisp — Zero-bloat Windows 10/11 Instant Replay recorder in Rust"
)]
struct Cli {
    /// Start minimized to the system tray (when running the background recorder daemon).
    #[arg(long, global = true)]
    minimized: bool,

    /// Internal mode: launch the standalone Settings & Clips desktop app window attached to the
    /// running background daemon (exits cleanly on close to reclaim 100% of UI/OpenGL RAM).
    #[arg(long, hide = true)]
    app_window: bool,

    /// Initial tab for `--app-window` (`home`, `library`, `quality`, `audio`, `keybinds`, `hotkeys`, `storage`, `app`, `diagnostics`).
    #[arg(long, hide = true, default_value = "home")]
    tab: String,

    /// Uninstall Wisp from this PC (removes shortcuts, HKCU registration, and app binaries; preserves clips & replays).
    #[arg(long)]
    uninstall: bool,

    /// Suppress interactive confirmation dialogs when used with `--uninstall`.
    #[arg(long)]
    silent: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliRateControl {
    QualityVbr,
    Cbr,
    Vbr,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliAudioIsolationMode {
    Live,
    Synthetic,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Launch the full Instant Replay desktop app (system tray, global hotkey, Settings & Control UI).
    Gui,
    /// Slice 01 PoC: run zero-copy WGC + D3D11 frame capture and emit telemetry.
    CapturePoc {
        #[arg(long, default_value = "primary")]
        target: String,
        #[arg(long, default_value_t = 60)]
        duration_secs: u64,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 60)]
        lookback_secs: u16,
        #[arg(long, default_value_t = 20)]
        bitrate_mbps: u32,
    },
    /// Slice 02: capture via WGC, GPU-convert BGRA->NV12, HW-encode H.264 MFT, and mux to MP4.
    RecordClip {
        #[arg(long, default_value = "primary")]
        target: String,
        #[arg(long, default_value_t = 10)]
        duration_secs: u64,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 20)]
        bitrate_mbps: u32,
        #[arg(long, value_enum, default_value_t = CliRateControl::QualityVbr)]
        rate_control: CliRateControl,
        #[arg(long, default_value_t = 75)]
        quality: u8,
        #[arg(long, default_value_t = 2)]
        gop_secs: u8,
        #[arg(long, default_value = "slice02-test.mp4")]
        output: PathBuf,
    },
    /// Headless Instant Replay verification: buffers live A/V in RAM (verifies 0 B/s idle disk writes),
    /// triggers a replay save via `ReplayTrigger`, and prints full telemetry + saved MP4 path.
    ReplayTest {
        #[arg(long, default_value = "primary")]
        target: String,
        /// Seconds to buffer before firing the save trigger.
        #[arg(long, default_value_t = 12)]
        buffer_secs: u64,
        /// Configured replay buffer lookback window in seconds (15..=1200, default 60).
        #[arg(long, default_value_t = 60)]
        lookback_secs: u16,
        /// Optional explicit RAM ceiling for the compressed video ring in MiB (`0` = Auto).
        #[arg(long, default_value_t = 0)]
        max_ram_mb: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 20)]
        bitrate_mbps: u32,
        /// Disable desktop WASAPI loopback audio if desired.
        #[arg(long, default_value_t = false)]
        no_audio: bool,
        /// Enable microphone capture in Always On mode during the test.
        #[arg(long, default_value_t = false)]
        mic: bool,
        /// Optional substring to select a specific microphone/capture device (e.g. "Stream Mix").
        #[arg(long)]
        mic_device: Option<String>,
        /// Record System Sounds (Track 1) and Microphone (Track 2) as separate MP4 AAC tracks.
        #[arg(long, default_value_t = false)]
        separate_tracks: bool,
        /// Phase 3 (`P3-02`): record 7 addressable per-app AAC-LC tracks + `.audio.json` manifest.
        #[arg(long, default_value_t = false)]
        seven_tracks: bool,
        /// Enable pure-Rust RNNoise neural microphone noise suppression during the test.
        #[arg(long, default_value_t = false)]
        rnnoise: bool,
        /// Suppress per-second telemetry log lines so `GetProcessIoCounters` measures pure idle disk I/O.
        #[arg(long, default_value_t = false)]
        quiet: bool,
        /// Use disk-spooled low-RAM ring cache instead of the default zero-disk-write RAM buffer
        /// (recommended for 3–20 min buffers or low-RAM PCs).
        #[arg(long, default_value_t = false)]
        disk_cache: bool,
        /// Output directory for the flushed MP4 clip.
        #[arg(long, default_value = "clips")]
        clips_dir: PathBuf,
    },
    /// Losslessly trim an MP4 clip on a keyframe boundary (zero re-encoding, preserves all audio tracks).
    TrimClip {
        /// Source MP4 clip path.
        #[arg(long)]
        input: PathBuf,
        /// Destination trimmed MP4 clip path.
        #[arg(long)]
        output: PathBuf,
        /// Desired start time in seconds (snaps to nearest preceding IDR keyframe).
        #[arg(long)]
        start_secs: f64,
        /// Desired end time in seconds.
        #[arg(long)]
        end_secs: f64,
    },
    /// Prepare a Discord-ready MP4 under `--max-mb` and place it onto the Windows clipboard.
    DiscordShare {
        /// Source MP4 clip path.
        input: PathBuf,
        /// Maximum target file size in MB (default 10 for free Discord; e.g. 10, 25, 50, 100).
        #[arg(long, default_value_t = 10)]
        max_mb: u32,
        /// Optional trim start in seconds.
        #[arg(long)]
        start_secs: Option<f64>,
        /// Optional trim end in seconds.
        #[arg(long)]
        end_secs: Option<f64>,
        /// Keep original HEVC/AV1 codec when already under cap instead of transcoding to H.264.
        #[arg(long, default_value_t = false)]
        keep_original_codec: bool,
        /// Skip writing `CF_HDROP` to the Windows clipboard (useful for headless benchmarks/CI).
        #[arg(long, default_value_t = false)]
        no_clipboard: bool,
    },
    /// Probe hardware GPUs, HDR displays, Direct NVENC, AMD AMF / Intel QSV Media Foundation MFTs,
    /// 10-bit P010 HDR support, and Pure-Rust AAC-LC encoder parity.
    EncoderProbe,
    /// Emit a structured, read-only platform and hardware capability report for support and porting.
    CapabilityProbe {
        /// Output machine-readable JSON instead of a human-readable summary.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Phase 3 P3-01: read-only live discovery of active Windows audio endpoints, sessions,
    /// resolved per-app categories, depth-bounded disjoint roots, and SourceConfidence.
    AudioProbe {
        /// Output machine-readable JSON instead of a formatted table.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Phase 3 P3-01: run real-device WASAPI Process Loopback verification & soak telemetry
    /// (`--mode live` monitors real open apps; `--mode synthetic` runs self-contained multi-app tones).
    AudioIsolationTest {
        /// Verification mode (`live` for real desktop apps; `synthetic` for self-contained multi-app fixture).
        #[arg(long, value_enum, default_value_t = CliAudioIsolationMode::Live)]
        mode: CliAudioIsolationMode,
        /// Run duration in seconds (default 15; use 300 for full 5-minute soak).
        #[arg(long, default_value_t = 15)]
        duration_secs: u64,
        /// Suppress periodic progress lines so `GetProcessIoCounters` measures pure `0 B/s` idle disk I/O.
        #[arg(long, default_value_t = false)]
        quiet: bool,
        /// Optional path to write the full JSON telemetry + `CaptureManifest` report.
        #[arg(long)]
        manifest_out: Option<PathBuf>,
    },
    /// Phase 3 P3-03: probe or non-destructively remix a multi-track MP4 clip (`rusty_aac` +
    /// bit-for-bit lossless video copy, writing `<stem>_remix.mp4`).
    RemixClip {
        /// Source multi-track MP4 clip path.
        #[arg(long)]
        input: PathBuf,
        /// Destination remixed MP4 clip path (defaults to `<stem>_remix.mp4` beside input).
        #[arg(long)]
        output: Option<PathBuf>,
        /// Probe tracks and `.audio.json` manifest only without exporting.
        #[arg(long, default_value_t = false)]
        probe_only: bool,
        /// Track label(s) to mute (repeatable, e.g. `--mute VoiceChat --mute Music`).
        #[arg(long)]
        mute: Vec<String>,
        /// Track label(s) to solo (repeatable, e.g. `--solo Game`).
        #[arg(long)]
        solo: Vec<String>,
        /// Per-track linear gain override `Label=Pct` (`0..=200`, repeatable, e.g. `--gain Music=50`).
        #[arg(long)]
        gain: Vec<String>,
        /// Explicitly acknowledge exclusion of uncategorized desktop audio when present in manifest.
        #[arg(long, default_value_t = false)]
        ack_uncategorized_loss: bool,
        /// Output AAC-LC bitrate in kbps (`96..=320`, default `192`).
        #[arg(long, default_value_t = 192)]
        bitrate_kbps: u32,
        /// Output machine-readable JSON instead of a compact summary line.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Phase 3 P3-06: scan installed Windows `.vst3` plugins inside an isolated worker process.
    Vst3Scan {
        /// Additional custom directories to scan alongside `%COMMONPROGRAMFILES%\VST3`.
        #[arg(long)]
        dir: Vec<PathBuf>,
        /// Output machine-readable JSON instead of a human-readable list.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Export a privacy-filtered `.zip` diagnostics bundle (`system_report.txt`, versioned
    /// `runtime-telemetry.json`, sanitized config, and capped logs) for issue reports or test-lab runs.
    ExportDiagnostics {
        /// Optional scenario/run identifier (`1..=64` ASCII `[A-Za-z0-9._-]`; overrides `WISP_DIAG_SCENARIO`).
        #[arg(long)]
        scenario: Option<String>,
        /// Optional output directory for the `.zip` archive (defaults to `%APPDATA%\Wisp\diagnostics`).
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// Output machine-readable JSON summary instead of plain text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Reorganize legacy root metadata & sidecar files inside a clips folder into hidden `.wisp/`.
    OrganizeClips {
        /// Clips directory to organize (defaults to `clips_dir` from `config.toml`).
        #[arg(long)]
        clips_dir: Option<PathBuf>,
        /// Preview planned moves and orphan cleanups without modifying files on disk.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Output machine-readable JSON summary instead of plain text.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Internal synthetic tone child worker for `audio-isolation-test --mode synthetic`.
    #[command(hide = true)]
    AudioEmitFixture {
        #[arg(long, default_value_t = false)]
        browser_parent: bool,
        #[arg(long, default_value_t = 430.0)]
        hz: f64,
        #[arg(long, default_value_t = 0)]
        t0_hns: i64,
        #[arg(long, default_value = "1.5:7.5")]
        windows: String,
        #[arg(long, default_value_t = 12.0)]
        exit_at: f64,
    },
}

fn attach_parent_console_if_cli() {
    let has_cli_args = std::env::args_os().skip(1).any(|a| {
        let s = a.to_str();
        if s.is_some_and(|v| v.starts_with("wisp://")) {
            return false;
        }
        !matches!(
            s,
            Some(
                "--minimized"
                    | "--app-window"
                    | "--tab"
                    | "home"
                    | "library"
                    | "clips"
                    | "account"
                    | "plan"
                    | "quality"
                    | "video"
                    | "audio"
                    | "keybinds"
                    | "hotkeys"
                    | "storage"
                    | "general"
                    | "app"
                    | "diagnostics"
            )
        )
    });
    if has_cli_args {
        // SAFETY: Only attach to the parent console if stdout is not already redirected to a
        // pipe/file (`GetStdHandle(STD_OUTPUT_HANDLE)` is null/invalid for GUI-subsystem apps
        // unless stdout was explicitly redirected by a parent shell or CI script).
        unsafe {
            let stdout_already_redirected =
                GetStdHandle(STD_OUTPUT_HANDLE).is_ok_and(|h| !h.is_invalid() && !h.0.is_null());
            if !stdout_already_redirected {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }
}

fn main() -> ExitCode {
    // Hardened DLL search policy: fail closed if System32-only restriction cannot be applied (`H16`).
    if let Err(err) = wisp_install_common::paths::enable_strict_dll_search_policy() {
        eprintln!("Wisp startup refused: {err}");
        return ExitCode::from(err.reason.u8_code());
    }
    // Opt out of Windows 11 background timer-resolution throttling so tray capture and playback
    // keep sub-millisecond timing accuracy when a fullscreen game is active.
    win32_util::disable_background_timer_throttling();
    // Ensure Per-Monitor DPI v2 awareness even when launched without the embedded manifest
    // (e.g., dev/test binaries), keeping DirectComposition overlays MPO-eligible over games.
    win32_util::enable_per_monitor_dpi_awareness();

    // Ultra-fast isolated child worker modes (pure binary/JSON stdio; zero console/logging noise).
    {
        let raw_args: Vec<String> = std::env::args().skip(1).collect();
        if raw_args.iter().any(|a| a == "--vst3-worker") {
            let mode = raw_args
                .windows(2)
                .find(|w| w[0] == "--vst3-selftest")
                .map_or(replay_audio::Vst3WorkerSelfTestMode::Production, |w| {
                    replay_audio::Vst3WorkerSelfTestMode::parse_arg(&w[1])
                });
            let code = replay_audio::run_vst3_worker_stdio(mode);
            return ExitCode::from(code as u8);
        }
        if raw_args.iter().any(|a| a == "--vst3-scan-worker") {
            let extra_dirs: Vec<PathBuf> = raw_args
                .windows(2)
                .filter(|w| w[0] == "--vst3-dir")
                .map(|w| PathBuf::from(&w[1]))
                .collect();
            let code = replay_audio::run_vst3_scan_worker_stdio(&extra_dirs);
            return ExitCode::from(code as u8);
        }
    }

    attach_parent_console_if_cli();
    let cli = Cli::parse();

    if cli.uninstall {
        return match uninstall::run_uninstall(cli.silent) {
            Ok(reason) => ExitCode::from(reason.u8_code()),
            Err(err) => {
                eprintln!("Wisp uninstall failed: {err}");
                ExitCode::from(err.reason.u8_code())
            }
        };
    }

    if cli.app_window {
        let cfg = load_or_default(&default_config_path());
        init_logging(cfg.debug_logging, true, false);
        install_panic_hook("app-window");
        diagnostics::log_startup_environment("app-window");
        return match run_app_window(&cli.tab) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                error!(error = %err, "settings app window failed");
                ExitCode::FAILURE
            }
        };
    }

    let command = cli.command.unwrap_or(Command::Gui);

    match &command {
        Command::Gui => {
            let cfg = load_or_default(&default_config_path());
            init_logging(cfg.debug_logging, true, false);
            install_panic_hook("daemon");
        }
        _ => {
            init_logging(false, false, true);
        }
    }

    let result = match command {
        Command::Gui => run_desktop_app(cli.minimized),
        Command::CapturePoc {
            target,
            duration_secs,
            fps,
            lookback_secs,
            bitrate_mbps,
        } => run_capture_poc(&target, duration_secs, fps, lookback_secs, bitrate_mbps),
        Command::RecordClip {
            target,
            duration_secs,
            fps,
            bitrate_mbps,
            rate_control,
            quality,
            gop_secs,
            output,
        } => run_record_clip(RecordClipArgs {
            raw_target: &target,
            duration_secs,
            fps,
            bitrate_mbps,
            rate_control,
            quality,
            gop_secs,
            output,
        }),
        Command::ReplayTest {
            target,
            buffer_secs,
            lookback_secs,
            max_ram_mb,
            fps,
            bitrate_mbps,
            no_audio,
            mic,
            mic_device,
            separate_tracks,
            seven_tracks,
            rnnoise,
            quiet,
            disk_cache,
            clips_dir,
        } => run_replay_test(ReplayTestArgs {
            raw_target: &target,
            buffer_secs,
            lookback_secs,
            max_ram_mb,
            fps,
            bitrate_mbps,
            capture_audio: !no_audio,
            enable_mic: mic,
            mic_device_match: mic_device.as_deref(),
            separate_tracks,
            seven_tracks,
            rnnoise,
            quiet,
            disk_cache,
            clips_dir,
        }),
        Command::TrimClip {
            input,
            output,
            start_secs,
            end_secs,
        } => trim_mp4_lossless(&input, &output, start_secs, end_secs)
            .map(|summary| {
                copy_audio_manifest_sidecar(&input, &output);
                println!(
                    "trimmed={} actual_start={:.3}s actual_end={:.3}s duration={:.3}s video_samples={} audio_tracks={} bytes={}",
                    output.display(),
                    summary.actual_start_secs,
                    summary.actual_end_secs,
                    summary.duration_secs,
                    summary.video_samples,
                    summary.audio_tracks,
                    summary.bytes_written,
                );
            })
            .map_err(Into::into),
        Command::DiscordShare {
            input,
            max_mb,
            start_secs,
            end_secs,
            keep_original_codec,
            no_clipboard,
        } => (|| -> Result<(), Box<dyn std::error::Error>> {
            if !(replay_core::MIN_DISCORD_SHARE_MAX_MB..=replay_core::MAX_DISCORD_SHARE_MAX_MB)
                .contains(&max_mb)
            {
                return Err(format!(
                    "--max-mb must be between {} and {} (got {max_mb})",
                    replay_core::MIN_DISCORD_SHARE_MAX_MB,
                    replay_core::MAX_DISCORD_SHARE_MAX_MB
                )
                .into());
            }
            if let Some(s) = start_secs
                && (!s.is_finite() || s < 0.0)
            {
                return Err(format!("--start-secs must be finite and >= 0 (got {s})").into());
            }
            if let Some(e) = end_secs
                && (!e.is_finite() || e <= 0.0)
            {
                return Err(format!("--end-secs must be finite and > 0 (got {e})").into());
            }
            if let (Some(s), Some(e)) = (start_secs, end_secs)
                && e <= s
            {
                return Err(
                    format!("--end-secs ({e}) must be greater than --start-secs ({s})").into(),
                );
            }
            let range_secs = match (start_secs, end_secs) {
                (Some(s), Some(e)) => Some((s, e)),
                (Some(s), None) => {
                    let dur = probe_mp4_duration_secs(&input).unwrap_or(s + 1.0);
                    Some((s, dur))
                }
                (None, Some(e)) => Some((0.0, e)),
                (None, None) => None,
            };
            let pct = std::sync::atomic::AtomicU32::new(0);
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let out = replay_export::copy_clip_for_discord(
                replay_export::DiscordShareOptions {
                    clip_path: input,
                    range_secs,
                    max_mb,
                    keep_original_codec,
                    allow_keyframe_snap: false,
                    audio_plan: replay_export::AudioExportPlan::Auto,
                    copy_to_clipboard: !no_clipboard,
                    cache_dir: None,
                    cache_key_salt: None,
                },
                &pct,
                &cancel,
            )?;
            println!(
                "discord_ready={} path_kind={:?} orig_bytes={} out_bytes={} res={}x{}@{}fps elapsed_ms={} clipboard={} summary=\"{}\"",
                out.output_path.display(),
                out.path_kind,
                out.original_bytes,
                out.output_bytes,
                out.width,
                out.height,
                out.fps,
                out.elapsed_ms,
                out.copied_to_clipboard,
                out.summary_text(),
            );
            Ok(())
        })(),
        Command::EncoderProbe => run_encoder_probe(),
        Command::CapabilityProbe { json } => run_capability_probe(json),
        Command::AudioProbe { json } => run_audio_probe(json),
        Command::AudioIsolationTest {
            mode,
            duration_secs,
            quiet,
            manifest_out,
        } => {
            let mode = match mode {
                CliAudioIsolationMode::Live => AudioIsolationMode::Live,
                CliAudioIsolationMode::Synthetic => AudioIsolationMode::Synthetic,
            };
            run_audio_isolation_test(mode, duration_secs, quiet, manifest_out)
        }
        Command::RemixClip {
            input,
            output,
            probe_only,
            mute,
            solo,
            gain,
            ack_uncategorized_loss,
            bitrate_kbps,
            json,
        } => run_remix_clip_cli(RemixClipCliArgs {
            input,
            output,
            probe_only,
            mute,
            solo,
            gain,
            ack_uncategorized_loss,
            bitrate_kbps,
            json,
        }),
        Command::Vst3Scan { dir, json } => run_vst3_scan_cli(&dir, json),
        Command::ExportDiagnostics {
            scenario,
            out_dir,
            json,
        } => run_export_diagnostics_cli(scenario.as_deref(), out_dir.as_deref(), json),
        Command::OrganizeClips {
            clips_dir,
            dry_run,
            json,
        } => run_organize_clips_cli(clips_dir.as_deref(), dry_run, json),
        Command::AudioEmitFixture {
            browser_parent,
            hz,
            t0_hns,
            windows,
            exit_at,
        } => run_audio_emit_fixture(browser_parent, hz, t0_hns, &windows, exit_at),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(error = %err, "command failed");
            ExitCode::FAILURE
        }
    }
}

fn run_desktop_app(cli_minimized: bool) -> Result<(), Box<dyn std::error::Error>> {
    // H10 + H11: Coordinate cleanly with any active maintenance lock (brief grace poll in case
    // post-commit launch overlaps lock handle teardown), fail closed on probe errors, and NEVER
    // overwrite the running executable in-process on an uncommitted journal!
    let mut maint_busy = false;
    for attempt in 0..30 {
        match wisp_install_common::maintenance::MaintenanceLock::probe_is_busy() {
            Ok(true) => {
                maint_busy = true;
                if attempt + 1 < 30 {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Ok(false) => {
                maint_busy = false;
                break;
            }
            Err(err) => {
                return Err(format!(
                    "Unable to verify Wisp maintenance lock state at startup (fail-closed): {err}"
                )
                .into());
            }
        }
    }
    if maint_busy {
        return Err(
            "Wisp maintenance operation is currently in progress; refusing deferred startup with non-zero exit."
                .into(),
        );
    }

    let is_elevated = wisp_install_common::maintenance::is_process_elevated().unwrap_or(true);
    let spawn_background_staging_cleanup = move || {
        if is_elevated {
            // Never mutate per-user maintenance/update caches when running elevated (`Finding 10`).
            return;
        }
        let _ = std::thread::Builder::new()
            .name("wisp-startup-cleanup".into())
            .spawn(|| {
                wisp_install_common::recovery::cleanup_staging_lifecycle_startup(None);
            });
    };

    if let Ok(cur_exe) = std::env::current_exe()
        && let Some(exe_dir) = cur_exe.parent()
    {
        // Lightweight locator probe FIRST (`H24`): healthy portable copies (even in Downloads or
        // Desktop) have no journal and skip strict install-directory validation completely!
        match wisp_install_common::recovery::probe_has_tx_journal(exe_dir) {
            Ok(false) => {
                spawn_background_staging_cleanup();
            }
            Ok(true) => {
                // Acquire cross-session maintenance lock BEFORE inspecting or cleaning up any
                // journal so startup never races an active installer or maintenance helper (`H24`).
                let mut acquired_lock = None;
                let mut still_busy = false;
                for _ in 0..15 {
                    match wisp_install_common::maintenance::MaintenanceLock::try_acquire(
                        "0000000000000000",
                        "startup_post_commit_cleanup",
                    ) {
                        Ok(lock) => {
                            acquired_lock = Some(lock);
                            still_busy = false;
                            break;
                        }
                        Err(err)
                            if err.reason
                                == wisp_install_common::identity::ExitReason::MaintenanceBusy =>
                        {
                            still_busy = true;
                            std::thread::sleep(Duration::from_millis(200));
                        }
                        Err(err) => {
                            return Err(
                                format!("Startup post-commit cleanup lock failed: {err}").into()
                            );
                        }
                    }
                }
                if still_busy || acquired_lock.is_none() {
                    return Err(
                        "Wisp maintenance operation is currently in progress; refusing startup."
                            .into(),
                    );
                }
                let _lock = acquired_lock;
                let outcome = wisp_install_common::recovery::cleanup_committed_journal_only_in_env(
                    exe_dir,
                    &wisp_install_common::env::RealWindowsEnv,
                )
                .map_err(|e| {
                    format!(
                        "Interrupted or unverifiable Wisp installation journal detected ({e}). \
                             Refusing ordinary startup; please re-run Wisp Setup with --repair."
                    )
                })?;
                info!(?outcome, "startup committed journal cleanup completed");
                spawn_background_staging_cleanup();
            }
            Err(err) => {
                return Err(format!(
                    "Unable to inspect installation directory state ({err}). Refusing startup."
                )
                .into());
            }
        }
    }

    let Some(_single_instance) = SingleInstanceGuard::acquire_or_wake_existing() else {
        info!("another Wisp instance is already running; focused existing HUD");
        return Ok(());
    };

    diagnostics::log_startup_environment("daemon");

    let config_path = default_config_path();
    let mut config = load_or_default(&config_path);
    let mut sentinel = StartupSentinel::begin(sentinel_path_for_config(&config_path));
    sentinel.apply_safe_mode_overrides(&mut config);
    let safe_mode_active = sentinel.is_safe_mode();
    sync_windows_startup(config.launch_on_startup);
    let start_hidden = if safe_mode_active {
        false
    } else {
        cli_minimized || config.start_minimized
    };

    info!(
        config = %config_path.display(),
        log_file = %default_log_file_path().display(),
        clips_dir = %config.clips_dir.display(),
        long_hotkey = %config.save_hotkey,
        short_hotkey = %config.short_clip_hotkey,
        record_hotkey = %config.record_hotkey,
        overlay_hotkey = %config.overlay_hotkey,
        screenshot_hotkey = %config.screenshot_hotkey,
        bookmark_hotkey = %config.bookmark_hotkey,
        lookback_secs = config.replay.lookback_secs,
        long_clip_secs = config.effective_long_clip_secs(),
        "launching lightweight zero-OpenGL Wisp daemon + native HUD + system tray"
    );

    // Bridge late-bound tray/toast/hud/cope_overlay/ipc/auth updates cleanly without cyclic ownership.
    let tray_slot: Arc<Mutex<Option<TrayGuard>>> = Arc::new(Mutex::new(None));
    let toast_slot: Arc<Mutex<Option<ToastGuard>>> = Arc::new(Mutex::new(None));
    let hud_slot: Arc<Mutex<Option<HudGuard>>> = Arc::new(Mutex::new(None));
    let ipc_slot: Arc<Mutex<Option<IpcServerGuard>>> = Arc::new(Mutex::new(None));
    let updater_slot: Arc<Mutex<Option<Arc<updater::UpdateManager>>>> = Arc::new(Mutex::new(None));
    let telemetry_slot: Arc<Mutex<Option<Arc<telemetry::TelemetryManager>>>> =
        Arc::new(Mutex::new(None));

    let tray_for_cb = Arc::clone(&tray_slot);
    let toast_for_cfg = Arc::clone(&toast_slot);
    let hud_for_cfg = Arc::clone(&hud_slot);
    let updater_for_cfg = Arc::clone(&updater_slot);
    let telemetry_for_cfg = Arc::clone(&telemetry_slot);
    let tray_cfg_cb = Arc::new(move |new_cfg: &AppConfig| {
        if let Some(ref tray) = *tray_for_cb
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            tray.sync_config(new_cfg);
        }
        if let Some(ref toast) = *toast_for_cfg
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            toast.sync_from_config(new_cfg);
        }
        if let Some(ref hud) = *hud_for_cfg
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            hud.set_capture_excluded(new_cfg.exclude_overlay_from_capture);
        }
        if let Some(ref updater_mgr) = *updater_for_cfg
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            updater_mgr.sync_config(new_cfg);
        }
        if let Some(ref telemetry_mgr) = *telemetry_for_cfg
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            telemetry_mgr.sync_config(new_cfg);
        }
    });

    let toast_for_emit = Arc::clone(&toast_slot);
    let toast_emit_cb: crate::engine::ToastEmitFn = Arc::new(move |msg: ToastMessage| {
        if let Some(ref toast) = *toast_for_emit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            toast.show(msg);
        }
    });

    let tray_for_rec = Arc::clone(&tray_slot);
    let rec_state_cb: crate::engine::RecordingStateUpdateFn = Arc::new(move |is_rec: bool| {
        if let Some(ref tray) = *tray_for_rec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            tray.sync_recording_state(is_rec);
        }
    });

    let companion_bus = companion_ipc::CompanionEventBus::new();
    let companion_shutdown_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let companion_bus_for_shutdown = companion_bus.clone();
    let engine = ReplayEngine::spawn(
        config_path,
        config.clone(),
        Some(tray_cfg_cb),
        Some(Arc::clone(&toast_emit_cb)),
        Some(rec_state_cb),
        Some(companion_bus.clone()),
    );
    let handle = engine.handle();

    // Block main thread with 0% CPU until Quit is selected from the system tray or an in-app update launches.
    let quit_pair = Arc::new((Mutex::new(false), Condvar::new()));
    let daemon_shutting_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let request_daemon_quit: Arc<dyn Fn() + Send + Sync> = {
        let quit_signal = Arc::clone(&quit_pair);
        let quit_shutdown = Arc::clone(&daemon_shutting_down);
        let handle_for_quit = handle.clone();
        Arc::new(move || {
            quit_shutdown.store(true, std::sync::atomic::Ordering::Release);
            handle_for_quit.request_quit();
            close_existing_app_window();
            let (lock, cvar) = &*quit_signal;
            let mut done = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *done = true;
            cvar.notify_all();
        })
    };

    // Serialize `--app-window` admission, creation, and PID tracking against maintenance shutdown
    // (`M11`) and share the gate with `UpdateManager` + IPC maintenance shutdown handlers.
    let child_window_gate: Arc<Mutex<updater::ChildWindowGate>> =
        Arc::new(Mutex::new(updater::ChildWindowGate::default()));

    // Background-scheduled in-app updater (GitHub Releases: Stable + Nightly) with atomic
    // in-place updates via `wisp-maintenance.exe`.
    let tray_for_upd = Arc::clone(&tray_slot);
    let updater_mgr = updater::UpdateManager::start(
        handle.clone(),
        &config,
        Arc::clone(&child_window_gate),
        Arc::clone(&request_daemon_quit),
        Arc::new(open_in_windows_shell),
        Arc::new(move |_snap| {
            if let Some(ref tray) = *tray_for_upd
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                tray.sync_updater_state();
            }
        }),
    );
    *updater_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&updater_mgr));

    let telemetry_mgr = telemetry::TelemetryManager::spawn(handle.clone(), &config);
    if let Some((outcome, from_ver, to_ver)) = updater_mgr.take_last_update_telemetry_outcome() {
        telemetry_mgr.record_update_result(outcome, from_ver, to_ver);
    }
    *telemetry_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&telemetry_mgr));

    let handle_for_drag = handle.clone();
    let toast = ToastGuard::spawn(
        &config,
        Arc::new(move |x, y| {
            let mut next = handle_for_drag.config();
            next.notification_position = NotificationPosition::Custom;
            next.notification_custom_x = Some(x);
            next.notification_custom_y = Some(y);
            let _ = handle_for_drag.send(EngineCommand::ApplyConfig(Box::new(next)));
        }),
    );
    *toast_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(toast);

    if safe_mode_active {
        telemetry_mgr.record_error_report(
            "SAFE_MODE_CRASH_RECOVERY",
            Some("replay-app/src/main.rs:954"),
        );
        toast_emit_cb(ToastMessage::simple(
            ToastTone::Warning,
            "SAFE MODE ACTIVE",
            format!(
                "Paused in H.264 8-bit SDR after {} early crashes",
                sentinel.prior_early_crashes()
            ),
            "Open Settings to review encoder or click LIVE to resume",
        ));
    }

    // Launches (or focuses and switches tab on) the standalone on-demand Settings & Clips App Window.
    let ipc_for_open = Arc::clone(&ipc_slot);
    let handle_for_open = handle.clone();
    let child_gate_for_open = Arc::clone(&child_window_gate);
    let open_app_window: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |tab: &str| {
        if handle_for_open.is_maintenance_locked() || handle_for_open.is_quit_requested() {
            info!(tab, "suppressing app window launch during maintenance/quit");
            return;
        }
        if let Some(ref ipc) = *ipc_for_open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            ipc.request_app_window_tab(tab);
        }
        if focus_existing_app_window() {
            info!(tab, "focused existing Settings & Clips desktop app window");
            return;
        }
        match std::env::current_exe() {
            Ok(exe) => {
                let mut gate = child_gate_for_open
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if handle_for_open.is_maintenance_locked() || handle_for_open.is_quit_requested() {
                    info!(tab, "suppressing app window launch during maintenance/quit");
                    return;
                }
                match gate.try_spawn_app_window(&exe, tab) {
                    Ok(Some(pid)) => {
                        info!(tab, pid, "launched on-demand Settings & Clips app window");
                    }
                    Ok(None) => {
                        info!(tab, "app window gate locked during maintenance");
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to launch Settings & Clips app window");
                    }
                }
            }
            Err(err) => warn!(error = %err, "current_exe unavailable for app window launch"),
        }
    });

    let hud = HudGuard::spawn(
        handle.clone(),
        config.exclude_overlay_from_capture,
        !start_hidden,
        Arc::clone(&open_app_window),
    );
    *hud_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hud);

    // Lazy-spawn `win32-cope-overlay` on first `Alt+C` or `OpenCopeOverlay` IPC (`0` threads / HWNDs at startup).
    let toast_for_sync = Arc::clone(&toast_slot);
    let hud_for_ipc = Arc::clone(&hud_slot);
    let hud_for_excl = Arc::clone(&hud_slot);
    let ipc = IpcServerGuard::start(
        handle.clone(),
        IpcServerCallbacks {
            on_show_toast: Arc::clone(&toast_emit_cb),
            on_sync_toast_settings: Arc::new(move |enabled, pos, cx, cy, exclude| {
                if let Some(ref toast) = *toast_for_sync
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    toast.sync_settings(enabled, pos, cx, cy, exclude);
                }
            }),
            on_show_minimal_hud: Arc::new(move || {
                if let Some(ref hud) = *hud_for_ipc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    hud.show();
                }
            }),
            on_set_capture_excluded: Arc::new(move |excluded| {
                if let Some(ref hud) = *hud_for_excl
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    hud.set_capture_excluded(excluded);
                }
            }),
            on_launch_companion: {
                let cbus = companion_bus.clone();
                Arc::new(move |ext_id, action, clip_path, time_ms| {
                    let _ = companion_ipc::dispatch_or_spawn_companion(
                        &cbus,
                        &companion_ipc::default_extensions_dir(),
                        &ext_id,
                        action,
                        clip_path,
                        None,
                        time_ms,
                    );
                })
            },
            on_check_updates: {
                let u = Arc::clone(&updater_mgr);
                Arc::new(move |track| u.check_now_async(track))
            },
            on_start_update_download: {
                let u = Arc::clone(&updater_mgr);
                Arc::new(move || u.start_download_and_install_async())
            },
            on_cancel_update_download: {
                let u = Arc::clone(&updater_mgr);
                Arc::new(move || u.cancel_download())
            },
            on_telemetry_action: {
                let t = Arc::clone(&telemetry_mgr);
                Arc::new(move |kind| match kind {
                    "clip_trimmed" => t.record_clip_trimmed(),
                    "discord_copy" => t.record_discord_copy(),
                    "clip_saved" => t.record_clip_saved(),
                    _ => {}
                })
            },
            on_prepare_maintenance_shutdown: {
                let h = handle.clone();
                let u = Arc::clone(&updater_mgr);
                let gate = Arc::clone(&child_window_gate);
                let cbus = companion_bus.clone();
                Arc::new(move |caller_hint, req_target_dir, reason| {
                    let Ok(cur_exe) = std::env::current_exe() else {
                        return (MaintenanceShutdownResponse::Refused, 0, Vec::new());
                    };
                    let Some(own_dir) = cur_exe.parent() else {
                        return (MaintenanceShutdownResponse::Refused, 0, Vec::new());
                    };
                    if !wisp_install_common::paths::paths_equal_case_insensitive(
                        own_dir,
                        req_target_dir,
                    ) {
                        warn!(
                            own = %own_dir.display(),
                            requested = %req_target_dir.display(),
                            reason,
                            "refused maintenance shutdown for different installation directory"
                        );
                        return (MaintenanceShutdownResponse::Refused, 0, Vec::new());
                    }
                    if u.is_download_active() {
                        return (MaintenanceShutdownResponse::Busy, 0, Vec::new());
                    }
                    let (resp, lease_id) =
                        h.prepare_maintenance_shutdown_lease(caller_hint, Duration::from_secs(5));
                    if resp == MaintenanceShutdownResponse::Accepted && lease_id != 0 {
                        cbus.broadcast_prepare_update(lease_id, reason);
                        let mut live_children = gate
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .lock_and_collect_live(&cur_exe);
                        live_children.extend(cbus.tracked_companion_pids());
                        live_children.sort_unstable();
                        live_children.dedup();
                        info!(
                            lease_id,
                            reason,
                            child_count = live_children.len(),
                            "maintenance shutdown phase-1 daemon lease prepared via authenticated IPC"
                        );
                        (resp, lease_id, live_children)
                    } else {
                        info!(reason, ?resp, "maintenance shutdown deferred by engine");
                        (resp, 0, Vec::new())
                    }
                })
            },
            on_begin_commit_maintenance_shutdown: {
                let h = handle.clone();
                let gate = Arc::clone(&child_window_gate);
                Arc::new(move |lease_id| {
                    if h.begin_commit_maintenance_shutdown(lease_id) {
                        gate.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .refresh_commit_grace();
                        true
                    } else {
                        false
                    }
                })
            },
            on_finalize_commit_maintenance_shutdown: {
                let h = handle.clone();
                let gate = Arc::clone(&child_window_gate);
                let cbus = companion_bus.clone();
                let shutdown_sent = Arc::clone(&companion_shutdown_sent);
                Arc::new(move |lease_id| {
                    if h.finalize_commit_maintenance_shutdown(lease_id) {
                        shutdown_sent.store(true, std::sync::atomic::Ordering::Release);
                        cbus.broadcast_shutdown("maintenance-commit");
                        gate.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .commit();
                        true
                    } else {
                        gate.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .unlock();
                        false
                    }
                })
            },
            on_cancel_maintenance_shutdown: {
                let h = handle.clone();
                let gate = Arc::clone(&child_window_gate);
                Arc::new(move |lease_id| {
                    if h.cancel_maintenance_shutdown(lease_id) {
                        gate.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .unlock();
                    }
                })
            },
            on_query_maintenance_status: {
                let h = handle.clone();
                Arc::new(move |lease_id| h.query_maintenance_status(lease_id))
            },
            on_quit: Arc::clone(&request_daemon_quit),
        },
        companion_bus.clone(),
    )?;
    *ipc_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ipc);

    let hud_for_toggle = Arc::clone(&hud_slot);
    let hud_for_show = Arc::clone(&hud_slot);
    let hud_for_tray_excl = Arc::clone(&hud_slot);
    let companion_bus_for_overlay = companion_bus;
    let handle_for_diag = handle.clone();
    let toast_for_diag = Arc::clone(&toast_emit_cb);
    let toast_for_hk = Arc::clone(&toast_emit_cb);
    let tray = TrayGuard::spawn(
        handle,
        &config,
        TrayCallbacks {
            on_toggle_hud: Arc::new(move || {
                if let Some(ref hud) = *hud_for_toggle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    hud.toggle();
                }
            }),
            on_show_hud: Arc::new(move || {
                if let Some(ref hud) = *hud_for_show
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    hud.show();
                }
            }),
            on_open_extension_review: {
                let cbus = companion_bus_for_overlay.clone();
                Arc::new(move || {
                    let ext_dir = companion_ipc::default_extensions_dir();
                    let extensions =
                        wisp_ipc::discover_extensions(&ext_dir, wisp_ipc::PROTOCOL_VERSION);
                    let runnable = |e: &&wisp_ipc::DiscoveredExtension| {
                        e.protocol_compatible
                            && (cbus.is_companion_registered(&e.manifest.id)
                                || e.manifest.executable_path.is_file())
                    };
                    let target = extensions
                        .iter()
                        .find(|e| runnable(e) && e.manifest.has_capability("analytics"))
                        .or_else(|| {
                            extensions
                                .iter()
                                .find(|e| runnable(e) && e.manifest.has_capability("clip-review"))
                        });
                    if let Some(ext) = target {
                        let _ = companion_ipc::dispatch_or_spawn_companion(
                            &cbus,
                            &ext_dir,
                            &ext.manifest.id,
                            wisp_ipc::CompanionAction::OpenReview,
                            None,
                            None,
                            None,
                        );
                    }
                })
            },
            on_toggle_cope_overlay: {
                let cbus = companion_bus_for_overlay.clone();
                Arc::new(move || {
                    companion_ipc::dispatch_companion_by_capability(
                        &cbus,
                        "overlay",
                        wisp_ipc::CompanionAction::ToggleOverlay,
                        None,
                        None,
                        None,
                    );
                })
            },
            on_toggle_cope_lock: {
                let cbus = companion_bus_for_overlay.clone();
                Arc::new(move || {
                    companion_ipc::dispatch_companion_by_capability(
                        &cbus,
                        "overlay",
                        wisp_ipc::CompanionAction::Custom("toggle-overlay-lock".into()),
                        None,
                        None,
                        None,
                    );
                })
            },
            on_query_extensions: {
                let cbus = companion_bus_for_overlay;
                Arc::new(move || {
                    let ext_dir = companion_ipc::default_extensions_dir();
                    let extensions =
                        wisp_ipc::discover_extensions(&ext_dir, wisp_ipc::PROTOCOL_VERSION);
                    let runnable = |e: &&wisp_ipc::DiscoveredExtension| {
                        e.protocol_compatible
                            && (cbus.is_companion_registered(&e.manifest.id)
                                || e.manifest.executable_path.is_file())
                    };
                    let review_ext = extensions
                        .iter()
                        .find(|e| runnable(e) && e.manifest.has_capability("analytics"))
                        .or_else(|| {
                            extensions
                                .iter()
                                .find(|e| runnable(e) && e.manifest.has_capability("clip-review"))
                        })
                        .map(|e| (e.manifest.id.clone(), e.manifest.display_name.clone()));
                    let overlay_ext = extensions
                        .iter()
                        .find(|e| runnable(e) && e.manifest.has_capability("overlay"))
                        .map(|e| e.manifest.display_name.clone());
                    let any_connected = extensions
                        .iter()
                        .any(|e| runnable(&e) && cbus.is_companion_registered(&e.manifest.id));
                    crate::tray_menu::TrayExtensionInfo {
                        review_extension: review_ext,
                        overlay_extension_name: overlay_ext,
                        any_connected,
                    }
                })
            },
            on_open_app_window: open_app_window,
            on_start_update_download: {
                let u = Arc::clone(&updater_mgr);
                Arc::new(move || u.start_download_and_install_async())
            },
            on_set_capture_excluded: Arc::new(move |excluded| {
                if let Some(ref hud) = *hud_for_tray_excl
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                {
                    hud.set_capture_excluded(excluded);
                }
            }),
            on_export_diagnostics: {
                let tray_diag_busy = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let diag_shutdown = Arc::clone(&daemon_shutting_down);
                Arc::new(move || {
                    if diag_shutdown.load(std::sync::atomic::Ordering::Acquire) {
                        return;
                    }
                    let st = handle_for_diag.status();
                    let cfg_now = handle_for_diag.config();
                    let scenario = handle_for_diag.diag_scenario_id();
                    let toast_cb = Arc::clone(&toast_for_diag);
                    let cb_shutdown = Arc::clone(&diag_shutdown);
                    let started = diagnostics::spawn_diagnostics_export_single_flight_cancellable(
                        &tray_diag_busy,
                        &diag_shutdown,
                        move || {
                            diagnostics::export_diagnostics_zip_with_options(
                                &st,
                                &cfg_now,
                                scenario.as_deref(),
                                None,
                            )
                        },
                        move |res| {
                            if cb_shutdown.load(std::sync::atomic::Ordering::Acquire) {
                                return;
                            }
                            match res {
                                Ok(zip_path) => {
                                    info!(path = %zip_path.display(), "exported tester diagnostics bundle");
                                    reveal_in_explorer(&zip_path);
                                    let name = zip_path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("diagnostics.zip")
                                        .to_string();
                                    toast_cb(ToastMessage::simple(
                                        ToastTone::Success,
                                        "DIAGNOSTICS",
                                        "Exported privacy-filtered .zip bundle",
                                        name,
                                    ));
                                }
                                Err(err) => {
                                    warn!(error = %err, "failed to export diagnostics zip");
                                    toast_cb(ToastMessage::simple(
                                        ToastTone::Error,
                                        "DIAGNOSTICS",
                                        "Export failed",
                                        err,
                                    ));
                                }
                            }
                        },
                    );
                    if !started && !diag_shutdown.load(std::sync::atomic::Ordering::Acquire) {
                        toast_for_diag(ToastMessage::simple(
                            ToastTone::Info,
                            "DIAGNOSTICS",
                            "Export already in progress",
                            "Please wait for the current .zip bundle to finish.",
                        ));
                    }
                })
            },
            on_hotkey_conflicts: Arc::new(move |conflicts| {
                let headline = if conflicts.len() == 1 {
                    format!("{} ({}) already in use", conflicts[0].0, conflicts[0].1)
                } else {
                    let keys = conflicts
                        .iter()
                        .map(|(_, k)| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{} hotkeys in use: {keys}", conflicts.len())
                };
                toast_for_hk(ToastMessage::simple(
                    ToastTone::Warning,
                    "HOTKEY CONFLICT",
                    headline,
                    "Rebind or disable in Settings -> Keybinds",
                ));
            }),
            on_quit: Arc::clone(&request_daemon_quit),
        },
    );
    *tray_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tray);

    // Block main thread with 0% CPU until Quit; clear crash-loop sentinel once 10s healthy uptime
    // passes (zero extra threads or polling timers).
    let healthy_deadline = Instant::now() + HEALTHY_UPTIME;
    {
        let (lock, cvar) = &*quit_pair;
        let mut done = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*done {
            let remaining = healthy_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                sentinel.mark_healthy();
                break;
            }
            let (guard, timeout) = cvar
                .wait_timeout(done, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            done = guard;
            if timeout.timed_out() && !*done {
                sentinel.mark_healthy();
                break;
            }
        }
        while !*done {
            done = cvar
                .wait(done)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
    sentinel.mark_clean_exit();
    daemon_shutting_down.store(true, std::sync::atomic::Ordering::Release);

    // Notify connected companion extensions (such as Wisp Analytics) before stopping IPC so they
    // receive `ShutdownRequested` and tear down overlays cleanly instead of lingering orphaned.
    if !companion_shutdown_sent.swap(true, std::sync::atomic::Ordering::AcqRel) {
        companion_bus_for_shutdown.broadcast_shutdown("daemon-quit");
    }

    // Tear down any open Settings/Library window, updater, IPC, HUD, toast, tray & engine cleanly.
    close_existing_app_window();
    if let Some(upd) = updater_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        upd.stop();
    }
    if let Some(tel) = telemetry_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        tel.stop();
    }
    if let Some(ipc) = ipc_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        ipc.stop();
    }
    if let Some(hud) = hud_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        hud.stop();
    }
    if let Some(toast) = toast_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        toast.stop();
    }
    if let Some(tray) = tray_slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        tray.stop();
    }
    engine.shutdown();
    Ok(())
}

/// Runs in an isolated on-demand child process (`--app-window`) displaying the full Settings,
/// Capture Source Picker, Clips/Screenshots Gallery, and Lossless Trimmer. Exiting this window
/// immediately frees 100% of `eframe` / OpenGL / thumbnail RAM back to Windows.
fn run_app_window(initial_tab: &str) -> Result<(), Box<dyn std::error::Error>> {
    if focus_existing_app_window() {
        return Ok(());
    }

    let client = IpcClient::connect_default()?;
    let requested_tab_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let ipc_poll_interval_ms = Arc::new(std::sync::atomic::AtomicU32::new(1000));
    let (handle, bridge) = IpcClientBridge::spawn(
        client.clone(),
        Arc::clone(&requested_tab_slot),
        Arc::clone(&ipc_poll_interval_ms),
    )?;

    let ipc_fire = bridge.sender();
    let ipc_toast = ipc_fire.clone();
    let ipc_sync = ipc_fire.clone();
    let ipc_overlay = ipc_fire.clone();
    let ipc_companion = ipc_fire.clone();
    let ipc_upd_check = ipc_fire.clone();
    let ipc_upd_dl = client;
    let ipc_upd_cancel = ipc_fire.clone();
    let ipc_tel_trim = ipc_fire.clone();
    let ipc_tel_discord = ipc_fire.clone();
    let ipc_excl = ipc_fire;
    let handle_for_diag = handle.clone();
    let handle_for_sum = handle.clone();
    let account_mgr = account_addon::AccountAddonManager::new();
    let acct_snap = Arc::clone(&account_mgr);
    let acct_signin = Arc::clone(&account_mgr);
    let acct_cancel = Arc::clone(&account_mgr);
    let acct_refresh = Arc::clone(&account_mgr);
    let acct_signout = Arc::clone(&account_mgr);
    let acct_install = Arc::clone(&account_mgr);
    let feedback_client = Arc::new(feedback::FeedbackClient::new());
    let fb_preview_client = Arc::clone(&feedback_client);
    let fb_preview_handle = handle.clone();
    let fb_submit_client = Arc::clone(&feedback_client);
    let fb_submit_handle = handle.clone();
    let fb_crash_check_client = Arc::clone(&feedback_client);
    let fb_crash_dismiss_client = Arc::clone(&feedback_client);

    let ui_res = run_control_ui(
        handle,
        UiCallbacks {
            on_manual_save: Arc::new(dispatch_manual_save),
            on_short_save: Arc::new(dispatch_short_save),
            on_screenshot: Arc::new(dispatch_screenshot),
            on_bookmark: Arc::new(dispatch_bookmark),
            on_shell_open: Arc::new(open_in_windows_shell),
            on_reveal_in_explorer: Arc::new(reveal_in_explorer),
            on_open_url: Arc::new(open_url_in_browser),
            on_list_audio_devices: Arc::new(|| {
                (
                    replay_audio::list_playback_devices(),
                    replay_audio::list_microphone_devices(),
                )
            }),
            on_list_running_audio_apps: Arc::new(list_running_audio_apps_for_picker),
            on_list_capture_sources: Arc::new(list_capture_sources_with_previews),
            on_list_monitors: Arc::new(|| {
                list_monitors_info()
                    .into_iter()
                    .map(|m| (m.index, m.device_name, m.width, m.height, m.is_primary))
                    .collect()
            }),
            on_load_video_thumb: Arc::new(|path| extract_video_thumbnail(path, 320, 180)),
            on_open_clip_player: Arc::new(player::open_native_clip_player),
            on_probe_duration: Arc::new(|path| {
                probe_mp4_duration_secs(path).map_err(|e| e.to_string())
            }),
            on_trim_clip: Arc::new(move |src, dst, start_s, end_s| {
                trim_mp4_lossless(src, dst, start_s, end_s)
                    .map(|s| {
                        copy_audio_manifest_sidecar(src, dst);
                        ipc_tel_trim.send(IpcRequest::RecordTelemetryAction {
                            kind: "clip_trimmed".into(),
                        });
                        (s.actual_start_secs, s.duration_secs, s.bytes_written)
                    })
                    .map_err(|e| e.to_string())
            }),
            on_probe_clip_audio: Arc::new(probe_clip_audio),
            on_scan_clip_waveforms: Arc::new(scan_clip_audio_waveforms),
            on_export_clip_remix: Arc::new(|req| export_remixed_clip(&req)),
            on_export_clip_wav: Arc::new(|req| export_remixed_wav(&req)),
            on_copy_for_discord: Arc::new(move |req, progress_pct, cancel_flag| {
                let (audio_plan, cache_key_salt) = if let Some(mix_cfg) = req.remix_config {
                    let salt = format!("remix_{:016x}", mix_cfg.cache_fingerprint());
                    let pcm = RemixPcmSource::open(
                        &req.clip_path,
                        mix_cfg,
                        req.remix_uncategorized_ack,
                        req.range_secs,
                    )?;
                    (
                        replay_export::AudioExportPlan::Pcm {
                            source: Box::new(pcm),
                            bitrate_kbps: 128,
                        },
                        Some(salt),
                    )
                } else {
                    (replay_export::AudioExportPlan::Auto, None)
                };
                let outcome = replay_export::copy_clip_for_discord(
                    replay_export::DiscordShareOptions {
                        clip_path: req.clip_path,
                        range_secs: req.range_secs,
                        max_mb: req.max_mb,
                        keep_original_codec: req.keep_original_codec,
                        allow_keyframe_snap: false,
                        audio_plan,
                        copy_to_clipboard: true,
                        cache_dir: None,
                        cache_key_salt,
                    },
                    &progress_pct,
                    &cancel_flag,
                )?;
                ipc_tel_discord.send(IpcRequest::RecordTelemetryAction {
                    kind: "discord_copy".into(),
                });
                let fast_path = !matches!(
                    outcome.path_kind,
                    replay_export::DiscordSharePathKind::HardwareShrink
                );
                let summary = outcome.summary_text();
                Ok(replay_ui::DiscordShareResult {
                    output_path: outcome.output_path,
                    output_bytes: outcome.output_bytes,
                    max_mb: outcome.max_mb,
                    summary,
                    fast_path,
                })
            }),
            on_set_capture_excluded: Arc::new(move |excluded| {
                ipc_excl.send(IpcRequest::SetCaptureExcluded { excluded });
            }),
            on_show_overlay: Arc::new(move || {
                ipc_overlay.send(IpcRequest::ShowMinimalHud);
            }),
            on_show_toast: Arc::new(move |toast| {
                ipc_toast.send(IpcRequest::ShowToast { toast });
            }),
            on_sync_toast_settings: Arc::new(
                move |enabled, position, custom_x, custom_y, exclude_from_capture| {
                    ipc_sync.send(IpcRequest::SyncToastSettings {
                        enabled,
                        position,
                        custom_x,
                        custom_y,
                        exclude_from_capture,
                    });
                },
            ),
            on_export_diagnostics: Arc::new(move || {
                let st = handle_for_diag.status();
                let cfg = handle_for_diag.config();
                let scenario = handle_for_diag.diag_scenario_id();
                diagnostics::export_diagnostics_zip_with_options(
                    &st,
                    &cfg,
                    scenario.as_deref(),
                    None,
                )
            }),
            on_build_diagnostics_summary: Arc::new(move || {
                let st = handle_for_sum.status();
                let cfg = handle_for_sum.config();
                let scenario = handle_for_sum.diag_scenario_id();
                diagnostics::build_compact_summary_with_scenario(&st, &cfg, scenario.as_deref())
            }),
            on_read_log_tail: Arc::new(|| diagnostics::read_recent_log_tail(120)),
            on_launch_companion: Arc::new(move |extension_id, action, clip_path, time_ms| {
                ipc_companion.send(IpcRequest::LaunchCompanion {
                    extension_id,
                    action: action.as_str().to_string(),
                    clip_path,
                    time_ms,
                });
            }),
            on_check_updates: Arc::new(move |track| {
                ipc_upd_check.send(IpcRequest::CheckForUpdates { track });
            }),
            on_start_update_download: Arc::new(move || {
                match ipc_upd_dl.call(IpcRequest::StartUpdateDownload) {
                    Ok(crate::ipc::IpcResponse::Error { message }) => Err(message),
                    Ok(_) => Ok(()),
                    Err(e) => Err(e),
                }
            }),
            on_cancel_update_download: Arc::new(move || {
                ipc_upd_cancel.send(IpcRequest::CancelUpdateDownload);
            }),
            on_scan_vst3_plugins: Arc::new(|extra_dirs| {
                let exe = std::env::current_exe()
                    .map_err(|e| format!("failed to locate wisp executable: {e}"))?;
                replay_audio::scan_vst3_plugins_sandboxed(&exe, extra_dirs)
            }),
            on_generate_control_token: Arc::new(control_api::generate_control_api_token),
            on_account_snapshot: Arc::new(move || acct_snap.snapshot()),
            on_account_sign_in: Arc::new(move || acct_signin.sign_in_async()),
            on_account_cancel_sign_in: Arc::new(move || acct_cancel.cancel_sign_in()),
            on_account_refresh: Arc::new(move || acct_refresh.refresh_status_async()),
            on_account_sign_out: Arc::new(move || acct_signout.sign_out_async()),
            on_install_beta_addon: Arc::new(move || acct_install.install_beta_addon_async()),
            on_build_feedback_preview: Arc::new(move |draft| {
                let st = fb_preview_handle.status();
                let cfg = fb_preview_handle.config();
                let scenario = fb_preview_handle.diag_scenario_id();
                fb_preview_client.build_preview(&st, &cfg, scenario.as_deref(), &draft)
            }),
            on_submit_feedback: Arc::new(move |draft| {
                let st = fb_submit_handle.status();
                let cfg = fb_submit_handle.config();
                let scenario = fb_submit_handle.diag_scenario_id();
                fb_submit_client.submit_report(&st, &cfg, scenario.as_deref(), &draft)
            }),
            on_check_crash_prompt: Arc::new(move || {
                fb_crash_check_client.detect_recent_crash_prompt()
            }),
            on_dismiss_crash_prompt: Arc::new(move || {
                fb_crash_dismiss_client.dismiss_recent_crash_prompt();
            }),
            log_file_path: default_log_file_path(),
            ipc_poll_interval_ms: Some(ipc_poll_interval_ms),
        },
        InitialTab::parse(initial_tab),
        requested_tab_slot,
    );

    bridge.stop();
    ui_res.map_err(|e| format!("egui error: {e}").into())
}

fn prettify_exe_display_name(exe_name: &str) -> String {
    let stem = exe_name
        .strip_suffix(".exe")
        .or_else(|| exe_name.strip_suffix(".EXE"))
        .unwrap_or(exe_name);
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => exe_name.to_string(),
    }
}

fn is_ignored_shell_exe(exe_low: &str) -> bool {
    matches!(
        exe_low,
        "" | "application"
            | "wisp.exe"
            | "audiodg.exe"
            | "explorer.exe"
            | "applicationframehost.exe"
            | "searchhost.exe"
            | "shellexperiencehost.exe"
            | "startmenuexperiencehost.exe"
            | "textinputhost.exe"
            | "lockapp.exe"
            | "systemsettings.exe"
            | "nvcontainer.exe"
    )
}

/// Merge active Windows audio sessions and visible open desktop windows into a clean,
/// deduplicated list for the Audio Settings Custom App Assignment picker.
fn list_running_audio_apps_for_picker() -> Vec<RunningAudioApp> {
    let mut by_exe: std::collections::HashMap<String, RunningAudioApp> =
        std::collections::HashMap::new();

    for (raw_exe, is_active) in replay_audio::list_running_audio_session_apps() {
        let exe = normalize_exe_name(&raw_exe);
        if is_ignored_shell_exe(&exe) {
            continue;
        }
        by_exe
            .entry(exe.clone())
            .and_modify(|e| {
                e.playing_audio |= is_active;
                e.has_audio_session = true;
            })
            .or_insert_with(|| RunningAudioApp {
                display_name: prettify_exe_display_name(&exe),
                exe_name: exe,
                playing_audio: is_active,
                has_audio_session: true,
            });
    }

    for (raw_exe, title) in list_visible_app_processes() {
        let exe = normalize_exe_name(&raw_exe);
        if is_ignored_shell_exe(&exe) {
            continue;
        }
        let nice_title = title.trim();
        let entry = by_exe
            .entry(exe.clone())
            .or_insert_with(|| RunningAudioApp {
                display_name: prettify_exe_display_name(&exe),
                exe_name: exe,
                playing_audio: false,
                has_audio_session: false,
            });
        // Prefer a concise visible window title stem when it is short and informative.
        if !nice_title.is_empty() && nice_title.chars().count() <= 28 {
            entry.display_name = nice_title.to_string();
        }
    }

    let mut out: Vec<RunningAudioApp> = by_exe.into_values().collect();
    out.sort_by(|a, b| {
        b.playing_audio
            .cmp(&a.playing_audio)
            .then_with(|| b.has_audio_session.cmp(&a.has_audio_session))
            .then_with(|| {
                a.display_name
                    .to_ascii_lowercase()
                    .cmp(&b.display_name.to_ascii_lowercase())
            })
    });
    out
}

struct ReplayTestArgs<'a> {
    raw_target: &'a str,
    buffer_secs: u64,
    lookback_secs: u16,
    max_ram_mb: u32,
    fps: u32,
    bitrate_mbps: u32,
    capture_audio: bool,
    enable_mic: bool,
    mic_device_match: Option<&'a str>,
    separate_tracks: bool,
    seven_tracks: bool,
    rnnoise: bool,
    quiet: bool,
    disk_cache: bool,
    clips_dir: PathBuf,
}

fn run_replay_test(args: ReplayTestArgs<'_>) -> Result<(), Box<dyn std::error::Error>> {
    let resolved_mic_id = args.mic_device_match.and_then(|needle| {
        let low = needle.to_ascii_lowercase();
        replay_audio::list_microphone_devices()
            .into_iter()
            .find(|d| d.name.to_ascii_lowercase().contains(&low))
            .map(|d| d.id)
    });
    let buffer_storage = if args.disk_cache {
        BufferStorageMode::DiskLowRam
    } else {
        BufferStorageMode::RamOnly
    };
    let cfg = AppConfig {
        replay: ReplaySettings {
            lookback_secs: args.lookback_secs,
            fps: args.fps,
            bitrate_mbps: args.bitrate_mbps,
            buffer_storage,
            buffer_max_ram_mb: args.max_ram_mb,
            ..ReplaySettings::default()
        },
        target: CaptureTarget::parse(args.raw_target)?,
        clips_dir: args.clips_dir,
        long_clip_secs: args.lookback_secs,
        capture_desktop_audio: args.capture_audio,
        mic_mode: if args.enable_mic || args.mic_device_match.is_some() {
            MicInputMode::AlwaysOn
        } else {
            MicInputMode::Off
        },
        audio_mic_device: resolved_mic_id,
        mic_noise_suppression: if args.rnnoise {
            NoiseSuppressionMode::RnNoise
        } else {
            NoiseSuppressionMode::Off
        },
        audio_track_mode: if args.seven_tracks {
            AudioTrackMode::SevenTrackPerApp
        } else if args.separate_tracks {
            AudioTrackMode::SeparateTracks
        } else {
            AudioTrackMode::SingleTrack
        },
        auto_start_replay: true,
        ..AppConfig::default()
    };
    cfg.validate()?;

    let tmp_cfg_path = std::env::temp_dir().join("wisp-replay-test.toml");
    let engine = ReplayEngine::spawn(tmp_cfg_path, cfg, None, None, None, None);
    let handle = engine.handle();

    // Wait up to 5s for Running state.
    let start_wait = Instant::now();
    loop {
        let st = handle.status();
        if matches!(st.state, EngineState::Running) {
            break;
        }
        if let EngineState::Error(msg) = st.state {
            return Err(format!("replay engine failed to start: {msg}").into());
        }
        if start_wait.elapsed() > Duration::from_secs(5) {
            if let EngineState::WaitingForTarget(target) = st.state {
                return Err(format!(
                    "timed out waiting for target window `{target}` to become available"
                )
                .into());
            }
            return Err("timed out waiting for replay engine to start".into());
        }
        thread::sleep(Duration::from_millis(50));
    }

    let buf_start = Instant::now();
    let target_dur = Duration::from_secs(args.buffer_secs.max(4));
    let mut steady_start_ram: Option<f64> = None;
    let mut steady_start_vram: Option<f64> = None;
    let mut max_cpu_pct = 0.0_f64;
    let mut cpu_sum = 0.0_f64;
    let mut cpu_samples = 0_u64;
    let mut max_ram_mb = 0.0_f64;
    let mut max_vram_mb = 0.0_f64;

    while buf_start.elapsed() < target_dur {
        thread::sleep(Duration::from_secs(1));
        let elapsed = buf_start.elapsed().as_secs();
        let st = handle.status();
        max_cpu_pct = max_cpu_pct.max(st.cpu_pct);
        cpu_sum += st.cpu_pct;
        cpu_samples += 1;
        max_ram_mb = max_ram_mb.max(st.ram_mb);
        max_vram_mb = max_vram_mb.max(st.vram_mb);
        if steady_start_ram.is_none() && elapsed >= u64::from(args.lookback_secs) + 5 {
            steady_start_ram = Some(st.ram_mb);
            steady_start_vram = Some(st.vram_mb);
        }
        if !args.quiet {
            info!(
                elapsed_s = elapsed,
                buffered_s = format_args!("{:.1}", st.buffered_secs),
                ring_mb = format_args!("{:.1}", st.buffer_mb),
                audio = st.audio_active,
                sys_db = format_args!("{:.1}", st.system_audio_db),
                mic_db = format_args!("{:.1}", st.mic_audio_db),
                cpu_pct = format_args!("{:.2}", st.cpu_pct),
                ram_mb = format_args!("{:.1}", st.ram_mb),
                vram_mb = format_args!("{:.1}", st.vram_mb),
                idle_disk_bps = format_args!("{:.0}", st.idle_disk_write_bps),
                "instant replay buffer telemetry"
            );
        }
    }

    let soak_secs = buf_start.elapsed().as_secs_f64();
    let pre_flush_status = handle.status();
    let total_expected_frames = (soak_secs * f64::from(args.fps)).max(1.0);
    let dropped_frame_pct =
        (pre_flush_status.dropped_frames as f64 / total_expected_frames) * 100.0;
    let avg_cpu_pct = if cpu_samples > 0 {
        cpu_sum / cpu_samples as f64
    } else {
        pre_flush_status.cpu_pct
    };
    let ram_slope_mb = steady_start_ram.map_or(0.0, |r0| pre_flush_status.ram_mb - r0);
    let vram_slope_mb = steady_start_vram.map_or(0.0, |v0| pre_flush_status.vram_mb - v0);

    if !args.quiet {
        info!("firing manual ReplayTrigger to flush A/V clip asynchronously");
    }
    dispatch_manual_save(&handle);

    let flush_wait = Instant::now();
    let saved = loop {
        let st = handle.status();
        if let Some(clip) = st.last_saved_clip {
            break clip;
        }
        if let Some(err) = st.last_error {
            return Err(err.into());
        }
        if flush_wait.elapsed() > Duration::from_secs(10) {
            return Err("timed out waiting for background clip flush".into());
        }
        thread::sleep(Duration::from_millis(50));
    };

    engine.shutdown();

    println!();
    println!("=== Wisp Full-Stack Verification Summary ===");
    println!("saved_clip:         {}", saved.path.display());
    println!("buffer_storage:     {}", buffer_storage.label());
    println!("gpu_model:          {}", pre_flush_status.gpu_name);
    println!("encoder_mft:        {}", pre_flush_status.encoder_name);
    println!(
        "resolution_fps:     {}x{}@{}",
        pre_flush_status.resolution.0, pre_flush_status.resolution.1, pre_flush_status.target_fps
    );
    println!("audio_active:       {}", saved.has_audio);
    println!("soak_minutes:       {:.2}", soak_secs / 60.0);
    println!("buffered_secs:      {:.2}", pre_flush_status.buffered_secs);
    println!("clip_duration_secs: {:.3}", saved.duration_secs);
    println!(
        "clip_size_mb:       {:.2}",
        saved.size_bytes as f64 / (1024.0 * 1024.0)
    );
    println!("save_flush_ms:      {:.1}", saved.flush_ms);
    println!(
        "idle_disk_bps:      {:.0}",
        pre_flush_status.idle_disk_write_bps
    );
    println!("avg_cpu_pct:        {avg_cpu_pct:.2}");
    println!("peak_cpu_pct:       {max_cpu_pct:.2}");
    println!("ram_mb:             {:.1}", pre_flush_status.ram_mb);
    println!("peak_ram_mb:        {max_ram_mb:.1}");
    println!("ram_slope_mb:       {ram_slope_mb:+.1}");
    println!("vram_mb:            {:.1}", pre_flush_status.vram_mb);
    println!("peak_vram_mb:       {max_vram_mb:.1}");
    println!("vram_slope_mb:      {vram_slope_mb:+.1}");
    println!("dropped_frames:     {}", pre_flush_status.dropped_frames);
    println!("dropped_frame_pct:  {dropped_frame_pct:.4}");
    let perf = &pre_flush_status.runtime_telemetry.performance;
    println!("direct_bgra:        {}", perf.direct_bgra_active);
    println!("capture_arrived:    {}", perf.capture_arrived_frames);
    println!("capture_accepted:   {}", perf.capture_accepted_frames);
    println!("capture_skipped:    {}", perf.capture_paced_skipped_frames);
    println!("capture_non_mono:   {}", perf.capture_non_monotonic_frames);
    println!("capture_avg_fps:    {:.2}", perf.capture_avg_fps);
    println!("conv_avg_us:        {}", perf.conversion_avg_us);
    println!("conv_p95_us:        {}", perf.conversion_p95_us);
    println!("conv_p99_us:        {}", perf.conversion_p99_us);
    println!("conv_max_us:        {}", perf.conversion_max_us);
    println!("enc_avg_us:         {}", perf.encoder_avg_us);
    println!("enc_p95_us:         {}", perf.encoder_p95_us);
    println!("enc_p99_us:         {}", perf.encoder_p99_us);
    println!("enc_max_us:         {}", perf.encoder_max_us);
    println!("step_avg_us:        {}", perf.frame_step_avg_us);
    println!("step_p95_us:        {}", perf.frame_step_p95_us);
    println!("step_p99_us:        {}", perf.frame_step_p99_us);
    println!("step_max_us:        {}", perf.frame_step_max_us);

    Ok(())
}

struct RecordClipArgs<'a> {
    raw_target: &'a str,
    duration_secs: u64,
    fps: u32,
    bitrate_mbps: u32,
    rate_control: CliRateControl,
    quality: u8,
    gop_secs: u8,
    output: PathBuf,
}

fn run_capture_poc(
    raw_target: &str,
    duration_secs: u64,
    fps: u32,
    lookback_secs: u16,
    bitrate_mbps: u32,
) -> Result<(), Box<dyn std::error::Error>> {
    let settings = ReplaySettings {
        lookback_secs,
        fps,
        bitrate_mbps,
        ..ReplaySettings::default()
    };
    settings.validate()?;

    let capture_target = CaptureTarget::parse(raw_target)?;
    let _winrt = WinRtGuard::init_mta()?;
    let resolved = resolve_target(&capture_target)?;
    let d3d11 = D3d11Context::new_for_monitor(Some(resolved.monitor()))?;

    let adapter = d3d11.adapter_info();
    let nv12 = d3d11.nv12_support();
    info!(
        target = resolved.label(),
        gpu = %adapter.name,
        gpu_vram_mb = adapter.dedicated_vram_mb,
        owns_target_output = adapter.owns_target_output,
        nv12_ready = nv12.is_ready(),
        target_fps = settings.fps,
        "initialized D3D11 hardware capture context"
    );

    let mut telemetry = ProcessTelemetry::start()?;
    let session = WgcCapturer::start(&d3d11, &resolved, settings.fps, duration_secs, NoopFrameTap)?;
    let (width, height) = session.initial_size();

    let start = Instant::now();
    let total = Duration::from_secs(duration_secs.max(1));
    let mut last_log = Instant::now();

    while start.elapsed() < total {
        let remaining = total.saturating_sub(start.elapsed());
        thread::sleep(remaining.min(Duration::from_millis(250)));

        if last_log.elapsed() >= Duration::from_secs(1) {
            last_log = Instant::now();
            let (arrived, accepted, skipped, dropped) = session.live_counts();
            let snap = telemetry.sample(d3d11.adapter3())?;
            info!(
                elapsed_s = start.elapsed().as_secs(),
                arrived,
                accepted,
                skipped,
                dropped,
                cpu_pct = format_args!("{:.2}", snap.cpu_pct),
                ram_mb = format_args!("{:.1}", snap.ram_mb),
                vram_mb = format_args!("{:.1}", snap.vram_mb),
                "capture telemetry"
            );
        }
    }

    let final_resources = telemetry.finalize(d3d11.adapter3())?;
    let summary = session.stop();

    println!();
    println!("=== Slice 01 Capture PoC Summary ===");
    println!("target:               {}", resolved.label());
    println!("gpu_model:            {}", adapter.name);
    println!(
        "resolution_fps:       {}x{}@{}",
        width, height, settings.fps
    );
    println!("nv12_vp_ready:        {}", nv12.is_ready());
    println!("elapsed_secs:         {:.2}", summary.elapsed_secs);
    println!("accepted_frames:      {}", summary.accepted_frames);
    println!("dropped_frame_pct:    {:.4}", summary.dropped_frame_pct);
    println!("cpu_pct:              {:.2}", final_resources.cpu_pct);
    println!("ram_mb:               {:.1}", final_resources.ram_mb);
    println!("vram_mb:              {:.1}", final_resources.vram_mb);

    Ok(())
}

fn run_record_clip(args: RecordClipArgs<'_>) -> Result<(), Box<dyn std::error::Error>> {
    let rate_control = match args.rate_control {
        CliRateControl::QualityVbr => RateControlMode::QualityVbr {
            quality: args.quality,
        },
        CliRateControl::Cbr => RateControlMode::Cbr,
        CliRateControl::Vbr => RateControlMode::Vbr,
    };
    let settings = ReplaySettings {
        fps: args.fps,
        bitrate_mbps: args.bitrate_mbps,
        rate_control,
        gop_secs: args.gop_secs,
        ..ReplaySettings::default()
    };
    settings.validate()?;

    let capture_target = CaptureTarget::parse(args.raw_target)?;
    let _winrt = WinRtGuard::init_mta()?;
    let resolved = resolve_target(&capture_target)?;
    let d3d11 = D3d11Context::new_for_monitor(Some(resolved.monitor()))?;
    let (latest_slot, latest_tap) = LatestFrameSlot::create(&d3d11)?;

    let mut telemetry = ProcessTelemetry::start()?;
    let session = WgcCapturer::start(
        &d3d11,
        &resolved,
        settings.fps,
        args.duration_secs,
        latest_tap,
    )?;
    let (cap_w, cap_h) = session.initial_size();

    let wait_start = Instant::now();
    while latest_slot.latest()?.is_none() {
        if wait_start.elapsed() > Duration::from_secs(3) {
            return Err("timed out waiting for initial WGC frame".into());
        }
        thread::sleep(Duration::from_millis(5));
    }

    let enc_w = (cap_w & !1).max(2);
    let enc_h = (cap_h & !1).max(2);
    let mut encoder = HardwareVideoEncoder::new(&d3d11, enc_w, enc_h, false, &settings)?;
    let nv12_ring = if encoder.prefers_single_nv12_slot() {
        1
    } else if settings.fps > 60 {
        6
    } else {
        4
    };
    let mut converter = GpuColorConverter::new_scaled_with_ring_size(
        &d3d11,
        cap_w,
        cap_h,
        enc_w,
        enc_h,
        settings.fps,
        nv12_ring,
    )?;
    let encoder_name = encoder.encoder_name().to_string();

    let total_frames = args
        .duration_secs
        .max(1)
        .saturating_mul(u64::from(settings.fps));
    let frame_duration_hns = HNS_PER_SECOND / i64::from(settings.fps);
    let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(settings.fps));

    let mut packets: Vec<EncodedVideoPacket> = Vec::with_capacity(total_frames as usize + 16);
    let mut encoded_frames = 0_u64;
    let mut encode_drops = 0_u64;

    let loop_start = Instant::now();
    for frame_idx in 0..total_frames {
        let target_time = loop_start + frame_period.saturating_mul(frame_idx as u32);
        let now = Instant::now();
        if target_time > now {
            thread::sleep(target_time - now);
        }
        if let Some((bgra_tex, _meta)) = latest_slot.latest()? {
            let nv12_tex = converter.convert_bgra_to_nv12(&bgra_tex)?;
            let pts_hns = QpcTimestamp::from_hns((frame_idx as i64) * frame_duration_hns);
            encoder.submit_texture(&nv12_tex, pts_hns, frame_duration_hns)?;
            encoder.drain_packets(&mut packets)?;
            encoded_frames += 1;
        } else {
            encode_drops += 1;
        }
    }

    let avc_config = encoder.finish(&mut packets)?;
    let mux_start = Instant::now();
    let mux_summary = write_h264_mp4_file(&args.output, &avc_config, &packets)?;
    let save_flush_ms = mux_start.elapsed().as_secs_f64() * 1000.0;

    let final_resources = telemetry.finalize(d3d11.adapter3())?;
    let cap_summary = session.stop();

    let total_drops = cap_summary.dropped_frames + encode_drops;
    let drop_denom = encoded_frames + total_drops;
    let dropped_frame_pct = if drop_denom == 0 {
        0.0
    } else {
        (total_drops as f64 / drop_denom as f64) * 100.0
    };

    println!();
    println!("=== Slice 02 Hardware Encode to MP4 Summary ===");
    println!("output_path:        {}", args.output.display());
    println!("gpu_model:          {}", d3d11.adapter_info().name);
    println!("encoder_mft:        {encoder_name}");
    println!("resolution_fps:     {}x{}@{}", enc_w, enc_h, settings.fps);
    println!("muxed_samples:      {}", mux_summary.video_samples);
    println!("keyframes:          {}", mux_summary.keyframes);
    println!("clip_duration_secs: {:.3}", mux_summary.duration_secs());
    println!("dropped_frame_pct:  {dropped_frame_pct:.4}");
    println!("save_flush_ms:      {save_flush_ms:.1}");
    println!("cpu_pct:            {:.2}", final_resources.cpu_pct);
    println!("ram_mb:             {:.1}", final_resources.ram_mb);
    println!("vram_mb:            {:.1}", final_resources.vram_mb);

    Ok(())
}

fn create_synthetic_bgra_texture(
    d3d11: &D3d11Context,
    width: u32,
    height: u32,
) -> Result<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, Box<dyn std::error::Error>> {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    let mut pixels = vec![0_u8; (width * height * 4) as usize];
    for y in 0..height {
        for x in 0..width {
            let idx = ((y * width + x) * 4) as usize;
            pixels[idx] = ((x * 255) / width.max(1)) as u8;
            pixels[idx + 1] = ((y * 255) / height.max(1)) as u8;
            pixels[idx + 2] = 160;
            pixels[idx + 3] = 255;
        }
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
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
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };
    let mut tex_opt: Option<ID3D11Texture2D> = None;
    // SAFETY: `desc` and `init` describe a valid contiguous `width * height * 4` BGRA buffer.
    unsafe {
        d3d11
            .device()
            .CreateTexture2D(&desc, Some(&init), Some(&mut tex_opt))?;
    }
    Ok(tex_opt.ok_or("CreateTexture2D returned null texture")?)
}

fn run_encoder_probe() -> Result<(), Box<dyn std::error::Error>> {
    let _winrt = WinRtGuard::init_mta()?;
    println!("=== Wisp Hardware Encoder & Parity Probe ===");
    println!("Version: v{}", replay_core::APP_VERSION);
    println!();

    println!("[1/5] DXGI GPU Adapters:");
    for a in list_dxgi_adapters() {
        let vendor = detect_hardware_vendor(&a.name);
        println!(
            "  [{}] {} ({}) · VRAM {} MB · LUID {:#018x}",
            a.index,
            a.name,
            vendor.label(),
            a.dedicated_vram_mb,
            a.luid
        );
    }

    println!("\n[2/5] Connected Displays & HDR Capability:");
    let primary_hdr = is_monitor_hdr(None);
    for m in list_monitors_info() {
        println!(
            "  [{}] {} · {}x{}{}",
            m.index,
            m.device_name,
            m.width,
            m.height,
            if m.is_primary {
                if primary_hdr {
                    " (Primary · HDR Active)"
                } else {
                    " (Primary · SDR)"
                }
            } else {
                ""
            }
        );
    }

    let d3d11 = D3d11Context::new_for_monitor(None)?;
    let adapter = d3d11.adapter_info();
    let vp = d3d11.nv12_support();
    println!(
        "\nActive D3D11 Adapter: {} ({}) · LUID {:#018x}",
        adapter.name,
        detect_hardware_vendor(&adapter.name).label(),
        adapter.luid
    );
    println!(
        "D3D11 VideoProcessor: 8-bit NV12 ready={} · 10-bit HDR P010 ready={} (FP16_in={}, P010_out={})",
        vp.is_ready(),
        vp.is_hdr_p010_ready(),
        vp.fp16_input_supported,
        vp.p010_output_supported
    );

    println!("\n[3/5] Direct NVENC Probe:");
    let nvenc_codecs = probe_direct_nvenc_codecs(&d3d11);
    if let Some(c) = nvenc_codecs {
        println!(
            "  Direct NVENC available: H.264={} · HEVC={} (10-bit={}) · AV1={} (10-bit={})",
            c.h264, c.hevc, c.hevc_10bit, c.av1, c.av1_10bit
        );
    } else {
        println!(
            "  Direct NVENC not present (AMD / Intel / non-NVENC GPU -> uses Hardware MFT path)"
        );
    }

    println!(
        "\n[4/5] Windows Media Foundation Hardware Video MFTs (AMD AMF / Intel QSV / NVIDIA):"
    );
    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        let mfts = list_hardware_video_mfts(codec);
        if mfts.is_empty() {
            println!("  {}: (none)", codec.label());
        } else {
            for (name, vendor, luid) in mfts {
                println!(
                    "  {}: {} [{}] · LUID {:#018x}",
                    codec.label(),
                    name,
                    vendor.label(),
                    luid
                );
            }
        }
    }
    let mf_codecs = probe_hardware_video_codecs_for_adapter(adapter);
    println!(
        "  MF HW Codec Summary (active LUID): H.264={} · HEVC={} (10-bit={}) · AV1={} (10-bit={})",
        mf_codecs.h264, mf_codecs.hevc, mf_codecs.hevc_10bit, mf_codecs.av1, mf_codecs.av1_10bit
    );

    println!("\n[5/5] Live Smoke Encode Checks (1280x720@60, 4 frames):");
    let width = 1280_u32;
    let height = 720_u32;
    let dur_hns = HNS_PER_SECOND / 60;
    let bgra = create_synthetic_bgra_texture(&d3d11, width, height)?;

    // 5a. Direct NVENC smoke (if present)
    if let Some(c) = nvenc_codecs {
        if c.h264 {
            let s = ReplaySettings {
                codec: VideoCodec::H264,
                fps: 60,
                bitrate_mbps: 12,
                ..Default::default()
            };
            smoke_test_video_encoder(
                DirectNvencEncoder::new(&d3d11, width, height, false, &s),
                GpuColorConverter::new_scaled_with_ring_size(
                    &d3d11, width, height, width, height, 60, 1,
                ),
                &bgra,
                dur_hns,
                SmokeProbeLabels {
                    init: "Direct NVENC H.264",
                    submit: "Direct NVENC H.264",
                    pass: "Direct NVENC H.264 8-bit",
                    yuv: "NV12",
                    show_codec_cfg: false,
                },
            );
        }
        if c.hevc_10bit && vp.is_hdr_p010_ready() {
            let s = ReplaySettings {
                codec: VideoCodec::Hevc,
                hdr_10bit: true,
                fps: 60,
                bitrate_mbps: 18,
                ..Default::default()
            };
            smoke_test_video_encoder(
                DirectNvencEncoder::new(&d3d11, width, height, false, &s),
                GpuColorConverter::new_scaled_with_format(
                    &d3d11,
                    width,
                    height,
                    width,
                    height,
                    60,
                    1,
                    YuvOutputFormat::P010,
                ),
                &bgra,
                dur_hns,
                SmokeProbeLabels {
                    init: "Direct NVENC HEVC 10-bit",
                    submit: "Direct NVENC HEVC 10-bit P010",
                    pass: "Direct NVENC HEVC 10-bit HDR P010",
                    yuv: "P010",
                    show_codec_cfg: true,
                },
            );
        }
    }

    // 5b. Media Foundation Hardware MFT smoke (exercises exact AMD AMF / Intel QSV codepath)
    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        let supported = match codec {
            VideoCodec::H264 => mf_codecs.h264,
            VideoCodec::Hevc => mf_codecs.hevc,
            VideoCodec::Av1 => mf_codecs.av1,
        };
        if !supported {
            continue;
        }
        let s = ReplaySettings {
            codec,
            fps: 60,
            bitrate_mbps: 12,
            ..Default::default()
        };
        let mf_full_label = format!("MF Hardware MFT {}", codec.label());
        let mf_submit_label = format!("MF HW {}", codec.label());
        smoke_test_video_encoder(
            MfHardwareVideoEncoder::new(&d3d11, width, height, &s),
            GpuColorConverter::new(&d3d11, width, height, 60),
            &bgra,
            dur_hns,
            SmokeProbeLabels {
                init: &mf_full_label,
                submit: &mf_submit_label,
                pass: &mf_full_label,
                yuv: "NV12",
                show_codec_cfg: true,
            },
        );
    }

    // 5c. Pure-Rust Native AAC-LC smoke (48 kHz stereo @ 256 kbps)
    let mut aac = NativeAacEncoder::new(48_000, 2, 256)?;
    let mut pcm = Vec::with_capacity(48_000 / 10 * 4);
    for i in 0..(48_000 / 10) {
        let sample =
            ((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 12_000.0) as i16;
        pcm.extend_from_slice(&sample.to_le_bytes());
        pcm.extend_from_slice(&sample.to_le_bytes());
    }
    let mut aac_pkts: Vec<EncodedAudioPacket> = Vec::new();
    aac.encode_pcm(
        &pcm,
        QpcTimestamp::from_hns(0),
        HNS_PER_SECOND / 10,
        &mut aac_pkts,
    )?;
    aac.finish(&mut aac_pkts)?;
    println!(
        "  [PASS] Pure-Rust Native AAC-LC (48 kHz stereo @ 256 kbps) -> {} frames, ASC={:02X?}",
        aac_pkts.len(),
        aac.codec_config().audio_specific_config
    );

    println!("\nEncoder parity probe completed.");
    Ok(())
}

fn run_capability_probe(json_output: bool) -> Result<(), Box<dyn std::error::Error>> {
    let os = diagnostics::query_windows_os_info();
    let cpu = diagnostics::query_cpu_memory_info();
    let adapters = list_dxgi_adapters();
    let adapter_rows: Vec<serde_json::Value> = adapters
        .iter()
        .map(|a| {
            serde_json::json!({
                "index": a.index,
                "name": a.name,
                "vendor_id": format!("0x{:04X}", a.vendor_id),
                "device_id": format!("0x{:04X}", a.device_id),
                "driver_version": a.driver_version,
                "dedicated_vram_mb": a.dedicated_vram_mb,
                "shared_system_mem_mb": a.shared_system_mem_mb,
                "is_software": a.is_software,
                "owns_target_output": a.owns_target_output,
            })
        })
        .collect();

    let mut report = serde_json::json!({
        "schema_version": 1,
        "platform": {
            "os": os.product_name,
            "display_version": os.display_version,
            "build": os.build,
            "arch": os.arch,
            "cpu": cpu.cpu_brand,
            "physical_cores": cpu.physical_cores,
            "logical_cores": cpu.logical_cores,
            "total_ram_gib": cpu.total_ram_gib,
        },
        "capture_backends": [
            {"id": "windows_graphics_capture", "graphics_api": "d3d11", "status": "available"}
        ],
        "adapters": adapter_rows,
        "initialization_error": serde_json::Value::Null,
    });

    let _winrt = WinRtGuard::init_mta()?;
    let target_monitor = resolve_target(&CaptureTarget::PrimaryMonitor)
        .ok()
        .map(|target| target.monitor());
    let d3d11 = match D3d11Context::new_for_monitor(target_monitor) {
        Ok(ctx) => ctx,
        Err(err) => {
            report["capture_backends"][0]["status"] = serde_json::json!("unavailable");
            report["initialization_error"] = serde_json::json!(err.to_string());
            if json_output {
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            return Err(err.into());
        }
    };

    let adapter = d3d11.adapter_info();
    let nv12 = d3d11.nv12_support();
    let direct_nvenc = probe_direct_nvenc_codecs(&d3d11);
    let mf_codecs = probe_hardware_video_codecs_for_adapter(adapter);
    let mfts: Vec<serde_json::Value> = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1]
        .into_iter()
        .flat_map(|codec| {
            list_hardware_video_mfts(codec)
                .into_iter()
                .map(move |(name, vendor, luid)| {
                    serde_json::json!({
                        "codec": codec.label(),
                        "name": name,
                        "vendor": vendor.label(),
                        "adapter_luid": format!("0x{luid:016X}"),
                    })
                })
        })
        .collect();
    report["selected_adapter"] = serde_json::json!({
        "name": adapter.name,
        "vendor_id": format!("0x{:04X}", adapter.vendor_id),
        "device_id": format!("0x{:04X}", adapter.device_id),
        "driver_version": adapter.driver_version,
        "target_output_match": adapter.owns_target_output,
        "target_monitor_resolved": target_monitor.is_some(),
    });
    report["video_processor"] = serde_json::json!({
        "nv12_ready": nv12.is_ready(),
        "p010_ready": nv12.is_hdr_p010_ready(),
        "bgra_input_supported": nv12.bgra_input_supported,
        "fp16_input_supported": nv12.fp16_input_supported,
        "nv12_output_supported": nv12.nv12_output_supported,
        "p010_output_supported": nv12.p010_output_supported,
    });
    report["encoders"] = serde_json::json!({
        "direct_nvenc": direct_nvenc.map(|c| serde_json::json!({
            "h264": c.h264,
            "hevc": c.hevc,
            "hevc_10bit": c.hevc_10bit,
            "av1": c.av1,
            "av1_10bit": c.av1_10bit,
        })),
        "media_foundation_active_adapter": {
            "h264": mf_codecs.h264,
            "hevc": mf_codecs.hevc,
            "hevc_10bit": mf_codecs.hevc_10bit,
            "av1": mf_codecs.av1,
            "av1_10bit": mf_codecs.av1_10bit,
        },
        "media_foundation_mfts": mfts,
    });

    if json_output {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("=== Wisp Capability Probe ===");
        println!(
            "platform:             {} {} build {}",
            os.product_name, os.display_version, os.build
        );
        println!(
            "cpu:                  {} ({}P/{}L)",
            cpu.cpu_brand, cpu.physical_cores, cpu.logical_cores
        );
        println!("adapters:             {}", adapters.len());
        println!("selected_adapter:      {}", adapter.name);
        println!(
            "driver_version:        {}",
            adapter.driver_version.as_deref().unwrap_or("unknown")
        );
        println!("target_output_match:   {}", adapter.owns_target_output);
        println!("capture_backend:       windows_graphics_capture / d3d11");
        println!("nv12_video_processor:  {}", nv12.is_ready());
        println!("p010_video_processor:  {}", nv12.is_hdr_p010_ready());
        println!("direct_nvenc:          {}", direct_nvenc.is_some());
        println!("mf_hardware_mfts:      {}", mfts.len());
    }
    Ok(())
}

struct SmokeProbeLabels<'a> {
    init: &'a str,
    submit: &'a str,
    pass: &'a str,
    yuv: &'a str,
    show_codec_cfg: bool,
}

fn smoke_test_video_encoder<E, EE, CE>(
    enc_res: Result<E, EE>,
    conv_res: Result<GpuColorConverter, CE>,
    bgra: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    dur_hns: i64,
    labels: SmokeProbeLabels<'_>,
) where
    E: VideoEncoder,
    EE: std::fmt::Display,
    CE: std::fmt::Display,
{
    match (enc_res, conv_res) {
        (Ok(mut enc), Ok(mut conv)) => {
            let mut pkts = Vec::new();
            let mut ok = true;
            for i in 0..4_i64 {
                match conv.convert_bgra_to_nv12_for_frame(bgra, i as u64) {
                    Ok(yuv_tex) => {
                        if let Err(e) = enc.submit_texture(
                            &yuv_tex,
                            QpcTimestamp::from_hns(i * dur_hns),
                            dur_hns,
                        ) {
                            println!("  [FAIL] {} submit: {e}", labels.submit);
                            ok = false;
                            break;
                        }
                        let _ = enc.drain_packets(&mut pkts);
                    }
                    Err(e) => {
                        println!("  [FAIL] {} convert: {e}", labels.yuv);
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                let _ = enc.finish(&mut pkts);
                let keys = pkts.iter().filter(|p| p.is_keyframe).count();
                if labels.show_codec_cfg {
                    let has_cfg = enc.video_codec_config().is_some();
                    println!(
                        "  [PASS] {} ({}) -> {} pkts, {} keyframes, codec_cfg={}",
                        labels.pass,
                        enc.encoder_name(),
                        pkts.len(),
                        keys,
                        has_cfg
                    );
                } else {
                    println!(
                        "  [PASS] {} ({}) -> {} pkts, {} keyframes",
                        labels.pass,
                        enc.encoder_name(),
                        pkts.len(),
                        keys
                    );
                }
            }
        }
        (Err(e), _) => println!("  [FAIL] {} init: {e}", labels.init),
        (_, Err(e)) => println!("  [FAIL] {} converter init: {e}", labels.yuv),
    }
}

fn run_vst3_scan_cli(extra_dirs: &[PathBuf], json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let plugins = replay_audio::scan_vst3_plugins_sandboxed(&exe, extra_dirs)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&plugins)?);
        return Ok(());
    }
    println!(
        "=== Wisp Sandboxed VST3 Plugin Scan ({} audio effect(s)) ===",
        plugins.len()
    );
    for d in replay_audio::default_vst3_search_dirs() {
        println!("  Search dir: {}", d.display());
    }
    for d in extra_dirs {
        println!("  Extra dir:  {}", d.display());
    }
    if plugins.is_empty() {
        println!("  No VST3 audio plugins found.");
    } else {
        for p in &plugins {
            println!(
                "  - {} [{}] ({}) | CID={} | {}",
                p.name,
                if p.vendor.is_empty() {
                    "Unknown"
                } else {
                    p.vendor.as_str()
                },
                if p.version.is_empty() {
                    "v?"
                } else {
                    p.version.as_str()
                },
                p.class_id_hex,
                p.binary_path.display()
            );
        }
    }
    Ok(())
}

fn run_export_diagnostics_cli(
    explicit_scenario: Option<&str>,
    out_dir: Option<&std::path::Path>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let scenario_id = match explicit_scenario {
        Some(raw) if !raw.trim().is_empty() => Some(sanitize_scenario_id(raw).ok_or_else(|| {
            format!(
                "invalid --scenario value: use 1..={DIAG_SCENARIO_ID_MAX_LEN} ASCII chars [A-Za-z0-9._-] with no paths, emails, UUIDs, or tokens"
            )
        })?),
        _ => resolve_diag_scenario_id(None),
    };

    let (status, cfg, daemon_live) = match IpcClient::connect_default()
        .ok()
        .and_then(|c| c.call(IpcRequest::GetSnapshot).ok())
    {
        Some(crate::ipc::IpcResponse::Snapshot { status, config, .. }) => (*status, *config, true),
        _ => (
            EngineStatus::default(),
            load_or_default(&default_config_path()),
            false,
        ),
    };

    let zip_path = diagnostics::export_diagnostics_zip_with_options(
        &status,
        &cfg,
        scenario_id.as_deref(),
        out_dir,
    )
    .map_err(std::io::Error::other)?;

    if json {
        let payload = serde_json::json!({
            "path": zip_path.to_string_lossy(),
            "scenario_id": scenario_id,
            "daemon_live": daemon_live,
            "schema_version": diagnostics::RUNTIME_TELEMETRY_SCHEMA_VERSION,
            "redaction_marker": diagnostics::RUNTIME_TELEMETRY_REDACTION_MARKER,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "exported={} scenario={} daemon_live={}",
            zip_path.display(),
            scenario_id.as_deref().unwrap_or("none"),
            daemon_live,
        );
    }
    Ok(())
}

fn run_organize_clips_cli(
    explicit_clips_dir: Option<&std::path::Path>,
    dry_run: bool,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let clips_dir = match explicit_clips_dir {
        Some(dir) => dir.to_path_buf(),
        None => load_or_default(&default_config_path()).clips_dir,
    };
    let report = if dry_run {
        replay_core::preview_clips_directory_migration(&clips_dir)?
    } else {
        replay_core::migrate_clips_directory(&clips_dir)?
    };
    if json {
        let payload = serde_json::json!({
            "clips_dir": clips_dir.to_string_lossy(),
            "dry_run": dry_run,
            "migrated_library_meta": report.migrated_library_meta,
            "moved_bookmarks": report.moved_bookmarks,
            "moved_sidecars": report.moved_sidecars,
            "moved_audio_manifests": report.moved_audio_manifests,
            "removed_duplicate_legacy": report.removed_duplicate_legacy,
            "removed_orphan_sidecars": report.removed_orphan_sidecars,
            "skipped_conflicts": report.skipped_conflicts,
            "failed_ops": report.failed_ops,
            "total_changes": report.total_changes(),
            "is_clean": report.is_clean(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        let mode = if dry_run { "dry-run" } else { "organized" };
        println!(
            "{mode}={} library_meta={} bookmarks={} sidecars={} audio_manifests={} duplicates_removed={} orphans_removed={} conflicts_skipped={} failed_ops={}",
            clips_dir.display(),
            report.migrated_library_meta,
            report.moved_bookmarks,
            report.moved_sidecars,
            report.moved_audio_manifests,
            report.removed_duplicate_legacy,
            report.removed_orphan_sidecars,
            report.skipped_conflicts,
            report.failed_ops,
        );
    }
    Ok(())
}
