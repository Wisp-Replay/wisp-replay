//! CLI inspection and Stage 03 real-device verification harness for Phase 3 (`P3-01`)
//! WASAPI Application Process Loopback (`wisp audio-probe`, `wisp audio-isolation-test`).

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::f64::consts::TAU;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use replay_audio::{
    DesktopAllMode, ProcessIsolationCoordinator, STEM_FRAME_HNS, STEM_SAMPLE_RATE,
    SessionDirectory, WasapiProcessLoopbackBackend, WasapiSessionDirectory, WasapiTopologyWatcher,
};
use replay_capture::{ProcessTelemetry, query_qpc_timestamp};
use replay_core::{
    AudioSessionState, AudioTrackCategory, CaptureManifest, CategoryPolicy, HNS_PER_SECOND,
    StemFrame, StemFrameFlags, resolve_category_plan,
};
use serde::Serialize;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEXTENSIBLE, eConsole,
    eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
use windows_core::GUID;

/// Quiet render amplitude (`-42 dBFS`) for synthetic fixture tones so speakers/headphones are not blasted.
const SYNTH_RENDER_AMP: f64 = 0.007_812_5;
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioIsolationMode {
    Live,
    Synthetic,
}

#[derive(Debug, Serialize)]
struct ProbeOutput {
    os: replay_core::OsEvidence,
    endpoints: Vec<replay_core::EndpointMetadata>,
    active_session_count: usize,
    categories: BTreeMap<AudioTrackCategory, ProbeCategorySummary>,
    uncategorized_in_desktop: bool,
    uncategorized_processes: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ProbeCategorySummary {
    root_pids: Vec<u32>,
    processes: Vec<replay_core::ProcessIdentity>,
    confidence: replay_core::SourceConfidence,
}

fn read_handle_count() -> u32 {
    let mut count = 0_u32;
    // SAFETY: Queries handle count for current process into valid stack `u32`.
    unsafe {
        let _ = GetProcessHandleCount(GetCurrentProcess(), &mut count);
    }
    count
}

/// `wisp audio-probe [--json]`: read-only live discovery of active `eRender` endpoints,
/// `IAudioSessionManager2` sessions, depth-bounded disjoint roots, and `SourceConfidence`.
pub fn run_audio_probe(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let dir = WasapiSessionDirectory::new();
    let os = dir.snapshot_os();
    let endpoints = dir.snapshot_endpoints()?;
    let processes = dir.snapshot_processes()?;
    let sessions = dir.snapshot_active_sessions_with_processes(&processes)?;

    let policy = CategoryPolicy {
        self_pid: Some(WasapiSessionDirectory::current_pid()),
        ..CategoryPolicy::default()
    };
    let enabled: BTreeSet<AudioTrackCategory> = AudioTrackCategory::ISOLATED_APP_CATEGORIES
        .into_iter()
        .collect();
    let plan = resolve_category_plan(&processes, &sessions, &policy, &enabled);

    let active_sessions: Vec<_> = sessions
        .iter()
        .filter(|s| s.state == AudioSessionState::Active && !s.is_system_sounds)
        .collect();

    if json {
        let mut categories = BTreeMap::new();
        for (cat, target) in plan.targets {
            categories.insert(
                cat,
                ProbeCategorySummary {
                    root_pids: target.root_pids,
                    processes: target.matched_processes,
                    confidence: target.confidence,
                },
            );
        }
        let out = ProbeOutput {
            os,
            endpoints,
            active_session_count: active_sessions.len(),
            categories,
            uncategorized_in_desktop: plan.uncategorized_in_desktop,
            uncategorized_processes: plan.uncategorized_processes,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!(
        "Wisp P3-01 Audio Probe — OS: {} {} (build {}.{}, {})",
        os.product_name, os.display_version, os.build_number, os.ubr, os.arch
    );
    println!("\nActive eRender Endpoints ({}):", endpoints.len());
    for ep in &endpoints {
        let mut roles = Vec::new();
        if ep.is_default_console {
            roles.push("DEFAULT-CONSOLE");
        }
        if ep.is_default_comms {
            roles.push("DEFAULT-COMMS");
        }
        let role_str = if roles.is_empty() {
            String::new()
        } else {
            format!(" [{}]", roles.join(", "))
        };
        println!(
            "  - {} ({} Hz, {} ch, {}-bit {}){role_str}",
            ep.name,
            ep.sample_rate,
            ep.channels,
            ep.bits_per_sample,
            if ep.is_float { "float" } else { "pcm" }
        );
    }

    println!("\nActive Render Sessions ({}):", active_sessions.len());
    for s in &active_sessions {
        println!(
            "  - PID {:>6} (PPID {:>6}) {:<32} on {}",
            s.process.pid,
            s.process
                .parent_pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string()),
            s.process.exe_name,
            s.endpoint_name
        );
    }

    println!("\nResolved P3-01 Category Targets:");
    if plan.targets.is_empty() {
        println!("  (none active — 0 process-loopback streams would be allocated)");
    } else {
        for (cat, target) in &plan.targets {
            let names: Vec<_> = target
                .matched_processes
                .iter()
                .map(|p| format!("{}({})", p.exe_name, p.pid))
                .collect();
            println!(
                "  - {:<10} roots={:?} processes=[{}] confidence={:?}",
                cat.handler_name(),
                target.root_pids,
                names.join(", "),
                target.confidence
            );
        }
    }
    if plan.uncategorized_in_desktop {
        println!(
            "  - Uncategorized (DesktopAll only): {:?}",
            plan.uncategorized_processes
        );
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct IsolationTestReport {
    mode: &'static str,
    duration_secs: u64,
    cpu_pct: f64,
    ram_start_mb: f64,
    ram_peak_mb: f64,
    ram_end_mb: f64,
    handles_start: u32,
    handles_peak: u32,
    handles_end: u32,
    idle_disk_write_bps: f64,
    max_active_streams: usize,
    topology_events_observed: usize,
    per_category_frames: BTreeMap<AudioTrackCategory, CategoryRunMetrics>,
    synthetic_verification: Option<SyntheticMetrics>,
    manifest: CaptureManifest,
}

#[derive(Debug, Default, Serialize)]
struct CategoryRunMetrics {
    frames_emitted: u64,
    non_silent_frames: u64,
    peak_dbfs: f64,
}

#[derive(Debug, Serialize)]
struct SyntheticMetrics {
    max_gain_error_db: f64,
    worst_crosstalk_db: f64,
    closing_window_checked: bool,
    closing_max_gain_error_db: Option<f64>,
    closing_worst_crosstalk_db: Option<f64>,
    restarts_recovered: u64,
    max_recovery_ms: f64,
    all_thresholds_passed: bool,
    failures: Vec<String>,
}

fn measure_tone(samples: &[[f32; 2]], hz: f64, expected_amp: f64) -> f64 {
    if samples.is_empty() || expected_amp <= 0.0 {
        return 0.0;
    }
    let mut re = 0.0_f64;
    let mut im = 0.0_f64;
    for (i, &[l, _]) in samples.iter().enumerate() {
        let ang = TAU * hz * (i as f64) / f64::from(STEM_SAMPLE_RATE);
        re += f64::from(l) * ang.cos();
        im += f64::from(l) * ang.sin();
    }
    (2.0 * re.hypot(im) / (samples.len() as f64)) / expected_amp
}

struct ChildGuard(Vec<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `wisp audio-isolation-test`: exercises production `ProcessIsolationCoordinator`,
/// `WasapiProcessLoopbackBackend`, `WasapiSessionDirectory`, and `WasapiTopologyWatcher`,
/// measuring isolation crosstalk, gain accuracy, restart recovery, QPC gaps, CPU, RAM,
/// handle slope, and idle disk writes.
pub fn run_audio_isolation_test(
    mode: AudioIsolationMode,
    duration_secs: u64,
    quiet: bool,
    manifest_out: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let duration_secs = duration_secs.clamp(8, 3600);
    let origin_qpc_hns = query_qpc_timestamp()?.as_hns();
    let watcher = WasapiTopologyWatcher::start()?;

    let mut policy = CategoryPolicy::default();
    let mut enabled: BTreeSet<AudioTrackCategory> = AudioTrackCategory::ISOLATED_APP_CATEGORIES
        .into_iter()
        .collect();

    let mut children = ChildGuard(Vec::new());
    let exe = env::current_exe()?;
    let has_closing_window = mode == AudioIsolationMode::Synthetic && duration_secs >= 18;
    let open_start_s = 1.5_f64;
    let open_end_s = 7.5_f64;
    let close_start_s = (duration_secs as f64) - 6.5;
    let close_end_s = (duration_secs as f64) - 1.5;

    let mut chat_v1_child: Option<Child> = None;
    let mut chat_v2_spawned = false;
    let desktop_mode = match mode {
        AudioIsolationMode::Live => {
            let self_pid = WasapiSessionDirectory::current_pid();
            policy.self_pid = Some(self_pid);
            enabled.insert(AudioTrackCategory::DesktopAll);
            DesktopAllMode::ExcludeSelfProcessTree { self_pid }
        }
        AudioIsolationMode::Synthetic => {
            // Keep synthetic verification isolated from any real user desktop apps (e.g. live
            // Discord/Spotify) by clearing exe allowlists and routing only the spawned fixture PIDs.
            policy.voice_chat_exes.clear();
            policy.browser_exes.clear();
            policy.music_exes.clear();
            policy.known_game_exes.clear();
            policy.self_pid = None;
            let exit_at = format!("{:.1}", (duration_secs as f64) + 0.5);
            let game_win = if has_closing_window {
                format!("{open_start_s:.1}:{open_end_s:.1},{close_start_s:.1}:{close_end_s:.1}")
            } else {
                format!("{open_start_s:.1}:{:.1}", (duration_secs as f64) - 1.0)
            };
            let music_win = if has_closing_window {
                format!("2.5:{open_end_s:.1},{close_start_s:.1}:{close_end_s:.1}")
            } else {
                format!("2.5:{:.1}", (duration_secs as f64) - 1.0)
            };

            let spawn_emit = |hz: &str, windows: &str, exit_s: &str| -> Result<Child, String> {
                Command::new(&exe)
                    .args([
                        "audio-emit-fixture",
                        "--hz",
                        hz,
                        "--t0-hns",
                        &origin_qpc_hns.to_string(),
                        "--windows",
                        windows,
                        "--exit-at",
                        exit_s,
                    ])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| format!("spawn emitter {hz}: {e}"))
            };

            let game = spawn_emit("430", &game_win, &exit_at)?;
            policy.set_pid_override(game.id(), AudioTrackCategory::Game);
            children.0.push(game);

            // VoiceChat V1 exits at 3.6s so V2 restarts live at 4.1s.
            let chat_v1 = spawn_emit("710", "1.5:3.5", "3.6")?;
            policy.set_pid_override(chat_v1.id(), AudioTrackCategory::VoiceChat);
            chat_v1_child = Some(chat_v1);

            // Browser silent parent -> rendering child (tests depth-1 parent->child deduplication).
            let mut browser_parent = Command::new(&exe)
                .args([
                    "audio-emit-fixture",
                    "--browser-parent",
                    "--hz",
                    "1010",
                    "--t0-hns",
                    &origin_qpc_hns.to_string(),
                    "--windows",
                    &game_win,
                    "--exit-at",
                    &exit_at,
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let bp_pid = browser_parent.id();
            let mut bc_pid = 0_u32;
            if let Some(stdout) = browser_parent.stdout.take() {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok()
                    && let Some(val) = line.trim().strip_prefix("CHILD_PID=")
                {
                    bc_pid = val.parse().unwrap_or(0);
                }
            }
            policy.set_pid_override(bp_pid, AudioTrackCategory::Browsers);
            if bc_pid != 0 {
                policy.set_pid_override(bc_pid, AudioTrackCategory::Browsers);
            }
            children.0.push(browser_parent);

            let music = spawn_emit("1490", &music_win, &exit_at)?;
            policy.set_pid_override(music.id(), AudioTrackCategory::Music);
            children.0.push(music);

            // Uncategorized `Other` (2690 Hz): deliberately omitted from `pid_overrides`.
            let other = spawn_emit("2690", &game_win, &exit_at)?;
            children.0.push(other);

            DesktopAllMode::Disabled
        }
    };

    let mut coord = ProcessIsolationCoordinator::new(
        WasapiProcessLoopbackBackend,
        WasapiSessionDirectory::new(),
        policy,
        enabled,
        desktop_mode,
        origin_qpc_hns,
    );

    // Anchor resource telemetry right before the steady-state run (after initial setup).
    let mut telemetry = ProcessTelemetry::start()?;
    let snap0 = telemetry.sample(None)?;
    let ram_start_mb = snap0.ram_mb;
    let mut ram_peak_mb = ram_start_mb;
    let handles_start = read_handle_count();
    let mut handles_peak = handles_start;
    let mut max_active_streams = 0_usize;
    let mut topology_events_observed = 0_usize;

    let mut per_cat_metrics: BTreeMap<AudioTrackCategory, CategoryRunMetrics> = BTreeMap::new();
    let mut open_pcm: BTreeMap<AudioTrackCategory, Vec<[f32; 2]>> = BTreeMap::new();
    let mut close_pcm: BTreeMap<AudioTrackCategory, Vec<[f32; 2]>> = BTreeMap::new();
    let mut frames_scratch: Vec<StemFrame> = Vec::with_capacity(64);
    let mut topo_scratch = Vec::with_capacity(16);

    let run_start = Instant::now();
    let mut last_reconcile = Instant::now() - Duration::from_secs(1);
    let mut last_telemetry = Instant::now();
    let mut last_log = Instant::now();

    let end_qpc_hns = origin_qpc_hns + (duration_secs as i64) * HNS_PER_SECOND;
    let open_meas_start = origin_qpc_hns + 5_500_000_i64 * 10; // 5.5s
    let open_meas_end = origin_qpc_hns + 7_000_000_i64 * 10; // 7.0s
    let close_meas_start = origin_qpc_hns + ((close_start_s + 1.0) * HNS_PER_SECOND as f64) as i64;
    let close_meas_end = origin_qpc_hns + ((close_end_s - 0.5) * HNS_PER_SECOND as f64) as i64;

    loop {
        let now_qpc = query_qpc_timestamp()?.as_hns();
        if now_qpc >= end_qpc_hns {
            break;
        }
        let elapsed_s = (now_qpc - origin_qpc_hns) as f64 / HNS_PER_SECOND as f64;

        // Live PID restart inside synthetic mode: wait for Chat V1 exit at 3.6s, spawn V2 at 4.1s.
        if mode == AudioIsolationMode::Synthetic && !chat_v2_spawned && elapsed_s >= 4.1 {
            if let Some(mut v1) = chat_v1_child.take() {
                let _ = v1.wait();
            }
            let exit_at = format!("{:.1}", (duration_secs as f64) + 0.5);
            let chat_v2_win = if has_closing_window {
                format!("4.8:{open_end_s:.1},{close_start_s:.1}:{close_end_s:.1}")
            } else {
                format!("4.8:{:.1}", (duration_secs as f64) - 1.0)
            };
            let chat_v2 = Command::new(&exe)
                .args([
                    "audio-emit-fixture",
                    "--hz",
                    "710",
                    "--t0-hns",
                    &origin_qpc_hns.to_string(),
                    "--windows",
                    &chat_v2_win,
                    "--exit-at",
                    &exit_at,
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            coord
                .policy_mut()
                .set_pid_override(chat_v2.id(), AudioTrackCategory::VoiceChat);
            children.0.push(chat_v2);
            chat_v2_spawned = true;
            // Force immediate reconciliation after restart.
            let _ = coord.reconcile(now_qpc);
            last_reconcile = Instant::now();
        }

        topo_scratch.clear();
        watcher.drain_events(&mut topo_scratch);
        topology_events_observed += topo_scratch.len();
        if !topo_scratch.is_empty() || last_reconcile.elapsed() >= Duration::from_millis(1000) {
            let _ = coord.reconcile(now_qpc);
            max_active_streams = max_active_streams.max(coord.active_stream_count());
            last_reconcile = Instant::now();
        }

        // Emit ready ticks trailing wall QPC by 60 ms so all concurrent threads arrive cleanly.
        frames_scratch.clear();
        let emit_until = now_qpc.saturating_sub(6 * STEM_FRAME_HNS);
        coord.poll_and_emit(emit_until, &mut frames_scratch);

        for frame in &frames_scratch {
            let entry =
                per_cat_metrics
                    .entry(frame.category)
                    .or_insert_with(|| CategoryRunMetrics {
                        frames_emitted: 0,
                        non_silent_frames: 0,
                        peak_dbfs: -96.0,
                    });
            entry.frames_emitted += 1;
            if !frame.flags.contains(StemFrameFlags::SILENT) {
                entry.non_silent_frames += 1;
                let peak = frame
                    .pcm_48k_stereo_f32
                    .iter()
                    .fold(0.0_f32, |acc, &[l, r]| acc.max(l.abs()).max(r.abs()));
                if peak > 0.0 {
                    let db = 20.0 * f64::from(peak).log10();
                    if db > entry.peak_dbfs {
                        entry.peak_dbfs = db;
                    }
                }
            }

            if mode == AudioIsolationMode::Synthetic && frame.category.is_isolated_app() {
                if frame.pts_qpc_hns >= open_meas_start && frame.pts_qpc_hns < open_meas_end {
                    open_pcm
                        .entry(frame.category)
                        .or_default()
                        .extend_from_slice(&frame.pcm_48k_stereo_f32);
                } else if has_closing_window
                    && frame.pts_qpc_hns >= close_meas_start
                    && frame.pts_qpc_hns < close_meas_end
                {
                    close_pcm
                        .entry(frame.category)
                        .or_default()
                        .extend_from_slice(&frame.pcm_48k_stereo_f32);
                }
            }
        }

        if last_telemetry.elapsed() >= Duration::from_secs(1) {
            if let Ok(s) = telemetry.sample(None) {
                ram_peak_mb = ram_peak_mb.max(s.ram_mb);
            }
            handles_peak = handles_peak.max(read_handle_count());
            last_telemetry = Instant::now();
        }

        if !quiet && last_log.elapsed() >= Duration::from_secs(5) {
            println!(
                "  t={:>3.0}s active_streams={} ram_peak={:.1}MB handles={}",
                run_start.elapsed().as_secs_f64(),
                coord.active_stream_count(),
                ram_peak_mb,
                read_handle_count()
            );
            last_log = Instant::now();
        }

        thread::sleep(Duration::from_millis(15));
    }

    // Snapshot final resource telemetry BEFORE printing anything to stdout so `--quiet`
    // measures pure steady-state `0 B/s` I/O write bytes.
    let end_sample = telemetry.sample(None)?;
    let ram_end_mb = end_sample.ram_mb;
    let final_snap = telemetry.finalize(None)?;
    let total_cpu_pct = final_snap.cpu_pct;
    ram_peak_mb = ram_peak_mb.max(final_snap.ram_mb);
    let handles_end = read_handle_count();
    handles_peak = handles_peak.max(handles_end);
    let idle_disk_write_bps = final_snap.disk_write_bps;

    coord.stop_all();
    drop(watcher);
    if let Some(mut v1) = chat_v1_child.take() {
        let _ = v1.kill();
        let _ = v1.wait();
    }
    drop(children);

    let manifest = coord.manifest().clone();

    let synthetic_verification = if mode == AudioIsolationMode::Synthetic {
        let markers = [
            (AudioTrackCategory::Game, 430.0),
            (AudioTrackCategory::VoiceChat, 710.0),
            (AudioTrackCategory::Browsers, 1010.0),
            (AudioTrackCategory::Music, 1490.0),
        ];
        let eval_window = |pcm_map: &BTreeMap<AudioTrackCategory, Vec<[f32; 2]>>,
                           label: &str|
         -> (f64, f64, Vec<String>) {
            let mut worst_gain = 0.0_f64;
            let mut worst_leak_lin = 0.0_f64;
            let mut errs = Vec::new();
            for &(cat, own_hz) in &markers {
                let Some(samples) = pcm_map.get(&cat) else {
                    errs.push(format!("{label}: missing PCM for {}", cat.handler_name()));
                    continue;
                };
                if samples.len() < 4800 {
                    errs.push(format!(
                        "{label}: insufficient PCM ({} frames) for {}",
                        samples.len(),
                        cat.handler_name()
                    ));
                    continue;
                }
                let own = measure_tone(samples, own_hz, SYNTH_RENDER_AMP);
                let err_db = (20.0 * own.max(1e-9).log10()).abs();
                worst_gain = worst_gain.max(err_db);
                if err_db > 1.5 {
                    errs.push(format!(
                        "{label}: {} gain error {:.2} dB > 1.5 dB (level={:.4})",
                        cat.handler_name(),
                        err_db,
                        own
                    ));
                }
                for &other_hz in &[430.0, 710.0, 1010.0, 1490.0, 2690.0] {
                    if (other_hz - own_hz).abs() < 1.0 {
                        continue;
                    }
                    let leak = measure_tone(samples, other_hz, SYNTH_RENDER_AMP);
                    worst_leak_lin = worst_leak_lin.max(leak);
                    if leak >= 0.01 {
                        errs.push(format!(
                            "{label}: {} crosstalk at {other_hz} Hz = {:.4} (>= -40 dB)",
                            cat.handler_name(),
                            leak
                        ));
                    }
                }
            }
            let worst_leak_db = 20.0 * worst_leak_lin.max(1e-6).log10();
            (worst_gain, worst_leak_db, errs)
        };

        let (open_gain, open_leak_db, mut failures) = eval_window(&open_pcm, "opening");
        let (close_gain, close_leak_db) = if has_closing_window {
            let (cg, cl, mut cerrs) = eval_window(&close_pcm, "closing");
            failures.append(&mut cerrs);
            (Some(cg), Some(cl))
        } else {
            (None, None)
        };
        if manifest.telemetry.restarts_recovered < 1 {
            failures.push("VoiceChat live PID restart was not recovered".to_string());
        }
        if manifest.telemetry.max_recovery_ms > 2000.0 {
            failures.push(format!(
                "recovery {:.1} ms exceeded 2000 ms budget",
                manifest.telemetry.max_recovery_ms
            ));
        }
        if !manifest.uncategorized_in_desktop {
            failures.push("uncategorized Other process was not flagged in manifest".to_string());
        }

        Some(SyntheticMetrics {
            max_gain_error_db: open_gain,
            worst_crosstalk_db: open_leak_db,
            closing_window_checked: has_closing_window,
            closing_max_gain_error_db: close_gain,
            closing_worst_crosstalk_db: close_leak_db,
            restarts_recovered: manifest.telemetry.restarts_recovered,
            max_recovery_ms: manifest.telemetry.max_recovery_ms,
            all_thresholds_passed: failures.is_empty(),
            failures,
        })
    } else {
        None
    };

    let report = IsolationTestReport {
        mode: match mode {
            AudioIsolationMode::Live => "live",
            AudioIsolationMode::Synthetic => "synthetic",
        },
        duration_secs,
        cpu_pct: total_cpu_pct,
        ram_start_mb,
        ram_peak_mb,
        ram_end_mb,
        handles_start,
        handles_peak,
        handles_end,
        idle_disk_write_bps,
        max_active_streams,
        topology_events_observed,
        per_category_frames: per_cat_metrics,
        synthetic_verification,
        manifest,
    };

    if let Some(path) = manifest_out {
        fs::write(&path, serde_json::to_string_pretty(&report)?)?;
    }

    println!(
        "=== Wisp P3-01 Audio Isolation Test ({}, {}s) ===",
        report.mode, report.duration_secs
    );
    println!(
        "OS: {} {} build {}.{} ({})",
        report.manifest.os.product_name,
        report.manifest.os.display_version,
        report.manifest.os.build_number,
        report.manifest.os.ubr,
        report.manifest.os.arch
    );
    println!(
        "Resources: cpu={:.2}% ram={:.1}->{:.1}MB (peak {:.1}MB) handles={}->{} (peak {}) idle_disk={:.1} B/s active_streams_max={}",
        report.cpu_pct,
        report.ram_start_mb,
        report.ram_end_mb,
        report.ram_peak_mb,
        report.handles_start,
        report.handles_end,
        report.handles_peak,
        report.idle_disk_write_bps,
        report.max_active_streams
    );
    println!(
        "Telemetry: restarts_recovered={} device_swaps_recovered={} max_recovery_ms={:.1} qpc_gaps_bridged={} max_qpc_gap_ms={:.1} discontinuities={} ts_errors={}",
        report.manifest.telemetry.restarts_recovered,
        report.manifest.telemetry.device_swaps_recovered,
        report.manifest.telemetry.max_recovery_ms,
        report.manifest.telemetry.qpc_gap_bridged_count,
        report.manifest.telemetry.max_qpc_gap_ms,
        report.manifest.telemetry.discontinuity_count,
        report.manifest.telemetry.timestamp_error_count
    );
    for (cat, m) in &report.per_category_frames {
        let conf = report
            .manifest
            .categories
            .get(cat)
            .map(|e| format!("{:?}", e.confidence))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "  {:<10} frames={} non_silent={} peak={:.1}dBFS confidence={}",
            cat.handler_name(),
            m.frames_emitted,
            m.non_silent_frames,
            m.peak_dbfs,
            conf
        );
    }
    if let Some(ref synth) = report.synthetic_verification {
        println!(
            "Synthetic Check: open_gain_err={:.3}dB open_crosstalk={:.1}dB close_gain_err={:?} close_crosstalk={:?} passed={}",
            synth.max_gain_error_db,
            synth.worst_crosstalk_db,
            synth.closing_max_gain_error_db,
            synth.closing_worst_crosstalk_db,
            synth.all_thresholds_passed
        );
        if !synth.all_thresholds_passed {
            for f in &synth.failures {
                eprintln!("  FAIL: {f}");
            }
            return Err("synthetic audio isolation verification failed".into());
        }
    }
    Ok(())
}

/// Hidden helper subcommand (`wisp audio-emit-fixture`) used by `audio-isolation-test --mode synthetic`
/// to emit quiet (`-42 dBFS`) phase-locked sine tones from isolated child OS processes.
pub fn run_audio_emit_fixture(
    browser_parent: bool,
    hz: f64,
    t0_hns: i64,
    windows_spec: &str,
    exit_at_s: f64,
) -> Result<(), Box<dyn std::error::Error>> {
    if browser_parent {
        let exe = env::current_exe()?;
        let mut child = Command::new(exe)
            .args([
                "audio-emit-fixture",
                "--hz",
                &hz.to_string(),
                "--t0-hns",
                &t0_hns.to_string(),
                "--windows",
                windows_spec,
                "--exit-at",
                &exit_at_s.to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        println!("CHILD_PID={}", child.id());
        let _ = std::io::stdout().flush();
        let _ = child.wait();
        return Ok(());
    }

    let mut windows: Vec<(f64, f64)> = Vec::new();
    for part in windows_spec.split(',') {
        if let Some((a, b)) = part.split_once(':') {
            windows.push((a.parse()?, b.parse()?));
        }
    }

    // SAFETY: Initializes COM MTA on this short-lived fixture process.
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_err() {
        return Err(format!("CoInitializeEx failed: 0x{:08X}", hr.0 as u32).into());
    }

    let res = emit_tone_loop(hz, t0_hns, &windows, exit_at_s);
    // SAFETY: Balanced with `CoInitializeEx`.
    unsafe { CoUninitialize() };
    res
}

fn emit_tone_loop(
    hz: f64,
    t0_hns: i64,
    windows: &[(f64, f64)],
    exit_at_s: f64,
) -> Result<(), Box<dyn std::error::Error>> {
    // Wait shortly before first active window so late-starting apps genuinely open late.
    let first_start = windows.iter().map(|w| w.0).fold(f64::INFINITY, f64::min);
    if first_start.is_finite() && first_start > 0.3 {
        let open_hns = t0_hns + ((first_start - 0.15) * HNS_PER_SECOND as f64) as i64;
        while query_qpc_timestamp()?.as_hns() < open_hns {
            thread::sleep(Duration::from_millis(10));
        }
    }

    // SAFETY: Activates default console render endpoint for quiet synthetic tone rendering.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?;
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }?;
    let mix_ptr = unsafe { client.GetMixFormat() }?;
    // SAFETY: Reads valid `WAVEFORMATEX` returned by `GetMixFormat`.
    let wf = unsafe { *mix_ptr };
    let sample_rate = wf.nSamplesPerSec;
    let channels = usize::from(wf.nChannels);
    let bits = wf.wBitsPerSample;
    let block_align = usize::from(wf.nBlockAlign);
    let tag = wf.wFormatTag;
    let is_float = if u32::from(tag) == WAVE_FORMAT_IEEE_FLOAT {
        true
    } else if u32::from(tag) == WAVE_FORMAT_PCM {
        false
    } else if u32::from(tag) == WAVE_FORMAT_EXTENSIBLE {
        // SAFETY: `WAVE_FORMAT_EXTENSIBLE` header precedes `WAVEFORMATEXTENSIBLE`.
        let ext = unsafe { *mix_ptr.cast::<WAVEFORMATEXTENSIBLE>() };
        let sub = { ext.SubFormat };
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            true
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            false
        } else {
            unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
            return Err("unsupported render endpoint SubFormat".into());
        }
    } else {
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        return Err(format!("unsupported render endpoint format tag {tag}").into());
    };

    let init_res =
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, mix_ptr, None) };
    unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
    init_res?;

    let buffer_frames = unsafe { client.GetBufferSize() }.unwrap_or(0);
    let target_fill = ((u64::from(sample_rate) * 40) / 1000).min(u64::from(buffer_frames)) as u32;
    let render: IAudioRenderClient = unsafe { client.GetService() }?;
    unsafe { client.Start() }?;

    let exit_hns = t0_hns + (exit_at_s * HNS_PER_SECOND as f64) as i64;
    let mut sample_cursor = 0_u64;

    while query_qpc_timestamp()?.as_hns() < exit_hns {
        let padding = unsafe { client.GetCurrentPadding() }.unwrap_or(buffer_frames);
        let avail = target_fill.saturating_sub(padding);
        if avail > 0 {
            let now_hns = query_qpc_timestamp()?.as_hns();
            let write_start_s = (now_hns - t0_hns) as f64 / HNS_PER_SECOND as f64
                + (padding as f64) / f64::from(sample_rate);
            if let Ok(ptr) = unsafe { render.GetBuffer(avail) } {
                // SAFETY: Valid render buffer of `avail * block_align` bytes until `ReleaseBuffer`.
                let raw =
                    unsafe { std::slice::from_raw_parts_mut(ptr, (avail as usize) * block_align) };
                let mut any_active = false;
                for f in 0..(avail as usize) {
                    let frame_s = write_start_s + (f as f64) / f64::from(sample_rate);
                    const FADE_S: f64 = 0.005;
                    let mut env = 0.0_f64;
                    for &(s, e) in windows {
                        if frame_s >= s && frame_s < e {
                            let mut w = 1.0_f64;
                            if frame_s - s < FADE_S {
                                w = 0.5
                                    * (1.0 - (std::f64::consts::PI * (frame_s - s) / FADE_S).cos());
                            } else if e - frame_s < FADE_S {
                                w = 0.5
                                    * (1.0 - (std::f64::consts::PI * (e - frame_s) / FADE_S).cos());
                            }
                            env = env.max(w);
                        }
                    }
                    let val = if env > 0.0 {
                        any_active = true;
                        let t_s = (sample_cursor as f64) / f64::from(sample_rate);
                        (SYNTH_RENDER_AMP * env * (TAU * hz * t_s).sin()) as f32
                    } else {
                        0.0_f32
                    };
                    sample_cursor += 1;
                    let frame_off = f * block_align;
                    if is_float && bits == 32 {
                        let bytes = val.to_le_bytes();
                        for c in 0..channels {
                            let off = frame_off + c * 4;
                            if off + 4 <= raw.len() {
                                let b = if c < 2 { bytes } else { 0.0_f32.to_le_bytes() };
                                raw[off..off + 4].copy_from_slice(&b);
                            }
                        }
                    } else if !is_float && bits == 16 {
                        let iv = (f64::from(val) * 32_767.0)
                            .round()
                            .clamp(-32_768.0, 32_767.0) as i16;
                        let bytes = iv.to_le_bytes();
                        for c in 0..channels {
                            let off = frame_off + c * 2;
                            if off + 2 <= raw.len() {
                                let b = if c < 2 { bytes } else { 0_i16.to_le_bytes() };
                                raw[off..off + 2].copy_from_slice(&b);
                            }
                        }
                    }
                }
                let flag = if any_active {
                    0
                } else {
                    AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
                };
                unsafe {
                    let _ = render.ReleaseBuffer(avail, flag);
                }
            }
        }
        thread::sleep(Duration::from_millis(8));
    }

    unsafe {
        let _ = client.Stop();
    }
    Ok(())
}
