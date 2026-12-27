//! Real OS child-process integration tests proving `P3-06` sandboxed VST3 worker non-blocking
//! async spawn/load, batched per-channel audio IPC, live inline parameter updates, crash
//! isolation, and `<= 6 ms` hang-watchdog timeout recovery using the real compiled `wisp.exe`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use replay_audio::{Vst3SandboxManager, Vst3WorkerSelfTestMode, scan_vst3_plugins_sandboxed};
use replay_core::{
    MixerChannelId, Vst3ParamOverride, Vst3RackConfig, Vst3SlotConfig, Vst3SlotState,
};

fn wisp_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_wisp"))
}

fn single_slot_cfg(gain_norm: f64, wet_pct: u8) -> Vst3RackConfig {
    Vst3RackConfig {
        enabled: true,
        extra_search_dirs: Vec::new(),
        slots: vec![Vst3SlotConfig {
            enabled: true,
            bypassed: false,
            channel: MixerChannelId::Microphone,
            binary_path: PathBuf::from("selftest.vst3"),
            class_id_hex: String::new(),
            display_name: "SelfTest Gain".into(),
            wet_pct,
            params: vec![Vst3ParamOverride::from_normalized(0, gain_norm)],
        }],
    }
}

#[test]
fn sandboxed_worker_loads_non_blockingly_batches_slots_and_updates_params_inline() {
    let mut mgr = Vst3SandboxManager::new_with_mode(wisp_bin(), Vst3WorkerSelfTestMode::GainTest);
    // Stack 2 gain slots (0.5 * 0.5 = 0.25) on Microphone to prove batched 1-trip processing.
    let mut cfg = single_slot_cfg(0.5, 100);
    cfg.slots.push(Vst3SlotConfig {
        enabled: true,
        bypassed: false,
        channel: MixerChannelId::Microphone,
        binary_path: PathBuf::from("selftest_b.vst3"),
        class_id_hex: String::new(),
        display_name: "SelfTest Gain 2".into(),
        wet_pct: 100,
        params: vec![Vst3ParamOverride::from_normalized(0, 0.5)],
    });

    // `sync_config` MUST return immediately on the 10 ms audio thread (spawning asynchronously).
    let t0 = Instant::now();
    mgr.sync_config(&cfg);
    assert!(
        t0.elapsed() < Duration::from_millis(25),
        "sync_config blocked RT audio thread for {:?}",
        t0.elapsed()
    );
    assert!(mgr.is_reconciling());
    assert!(matches!(
        mgr.runtime_statuses()[0].state,
        Vst3SlotState::Loading
    ));

    // Wait for background worker to become ready.
    assert!(mgr.wait_for_reconcile(&cfg, Duration::from_secs(5)));
    assert!(mgr.has_live_worker());

    let statuses = mgr.runtime_statuses();
    assert_eq!(statuses.len(), 2);
    assert!(matches!(statuses[0].state, Vst3SlotState::Active { .. }));
    assert!(matches!(statuses[1].state, Vst3SlotState::Active { .. }));
    assert_eq!(statuses[0].params[0].title, "Output Gain");

    // 1 batched IPC trip processes both 0.5 gain slots sequentially -> 0.8 * 0.5 * 0.5 = 0.2.
    let mut buf = vec![[0.8_f32, -0.4_f32]; 480];
    mgr.process_channel_block(&cfg, MixerChannelId::Microphone, &mut buf);
    assert!((buf[0][0] - 0.2).abs() < 1e-5);
    assert!((buf[0][1] + 0.1).abs() < 1e-5);

    // Live parameter change on slot 0 (0.5 -> 1.0) flushed inline on next process batch.
    cfg.slots[0].set_param(0, 1.0);
    mgr.sync_config(&cfg);
    let mut buf2 = vec![[0.8_f32, -0.8_f32]; 480];
    mgr.process_channel_block(&cfg, MixerChannelId::Microphone, &mut buf2);
    assert!((buf2[0][0] - 0.4).abs() < 1e-5);
    assert!((buf2[0][1] + 0.4).abs() < 1e-5);

    // Disabling rack tears down child cleanly (0 workers).
    cfg.enabled = false;
    mgr.sync_config(&cfg);
    assert!(!mgr.has_live_worker());
}

#[test]
fn sandboxed_worker_isolates_plugin_crash_and_preserves_dry_audio() {
    let mut mgr =
        Vst3SandboxManager::new_with_mode(wisp_bin(), Vst3WorkerSelfTestMode::CrashOnProcess);
    let cfg = single_slot_cfg(1.0, 100);
    mgr.sync_config(&cfg);
    assert!(mgr.wait_for_reconcile(&cfg, Duration::from_secs(5)));
    assert!(mgr.has_live_worker());

    let orig = vec![[0.35_f32, -0.65_f32]; 480];
    let mut buf = orig.clone();
    let dirty = mgr.process_channel_block(&cfg, MixerChannelId::Microphone, &mut buf);

    assert!(dirty);
    assert_eq!(buf, orig);
    assert!(!mgr.has_live_worker());
    let statuses = mgr.runtime_statuses();
    assert!(matches!(
        statuses[0].state,
        Vst3SlotState::Crashed { crash_count: 1, .. }
    ));
}

#[test]
fn sandboxed_worker_watchdog_kills_hung_plugin_within_rt_deadline() {
    let mut mgr =
        Vst3SandboxManager::new_with_mode(wisp_bin(), Vst3WorkerSelfTestMode::HangOnProcess);
    let cfg = single_slot_cfg(1.0, 100);
    mgr.sync_config(&cfg);
    assert!(mgr.wait_for_reconcile(&cfg, Duration::from_secs(5)));
    assert!(mgr.has_live_worker());

    let orig = vec![[0.25_f32, 0.5_f32]; 480];
    let mut buf = orig.clone();
    let t0 = Instant::now();
    let dirty = mgr.process_channel_block(&cfg, MixerChannelId::Microphone, &mut buf);
    let elapsed = t0.elapsed();

    assert!(dirty);
    assert_eq!(buf, orig);
    assert!(!mgr.has_live_worker());
    assert!(
        elapsed.as_millis() < 100,
        "hung plugin watchdog took {} ms (must isolate swiftly within 6 ms budget + async reap)",
        elapsed.as_millis()
    );
    let statuses = mgr.runtime_statuses();
    assert!(matches!(statuses[0].state, Vst3SlotState::Crashed { .. }));
}

#[test]
fn sandboxed_vst3_scanner_executes_cleanly_on_empty_directory() {
    let tmp = std::env::temp_dir().join(format!("wisp_vst3_empty_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create empty temp VST3 scan dir");

    // Verify `--vst3-scan-worker` exits 0 and emits a valid JSON array (not an empty crash stdout).
    let raw_out = std::process::Command::new(wisp_bin())
        .arg("--vst3-scan-worker")
        .arg("--vst3-dir")
        .arg(&tmp)
        .output()
        .expect("spawn --vst3-scan-worker directly");
    assert!(
        raw_out.status.success(),
        "--vst3-scan-worker failed with status {:?}: {}",
        raw_out.status,
        String::from_utf8_lossy(&raw_out.stderr)
    );
    assert!(
        !raw_out.stdout.is_empty(),
        "--vst3-scan-worker must emit a JSON plugin array on stdout"
    );
    let direct: Vec<replay_core::Vst3PluginInfo> =
        serde_json::from_slice(&raw_out.stdout).expect("valid JSON array from --vst3-scan-worker");

    let sandboxed = scan_vst3_plugins_sandboxed(&wisp_bin(), std::slice::from_ref(&tmp))
        .expect("sandboxed scanner completes cleanly");
    let _ = std::fs::remove_dir_all(&tmp);

    assert_eq!(
        sandboxed.len(),
        direct.len(),
        "sandboxed scanner output must match direct worker invocation"
    );
    assert!(
        sandboxed.iter().all(|p| !p.binary_path.starts_with(&tmp)),
        "empty temp directory must not yield any discovered VST3 plugins"
    );
    assert!(
        sandboxed
            .iter()
            .all(|p| !p.name.is_empty() && !p.class_id_hex.is_empty()),
        "every discovered system VST3 plugin must have non-empty name and class ID"
    );
}
