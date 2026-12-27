//! Pure-Rust Phase 3 (`P3-06`) domain types for the opt-in sandboxed VST3 plugin rack and
//! localhost (`127.0.0.1`) Stream Deck / Touch Portal / MIDI remote control API.
//!
//! Strictly zero `unsafe`, zero Windows/COM dependencies, and off-by-default (`enabled: false`)
//! so inactive VST3 slots and remote control sockets consume `0%` CPU, `0` handles, and `0 B` RAM.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::{AppConfig, MicDspPreset, MicInputMode, SettingsError};
use crate::routing_matrix::{AudioProfilePreset, MixerChannelId, SubmixBus};

/// Maximum concurrent VST3 plugin insert slots in the sandboxed rack.
pub const MAX_VST3_SLOTS: usize = 4;
/// Default loopback port for Wisp's opt-in HTTP JSON + WebSocket control API (`127.0.0.1`).
pub const DEFAULT_CONTROL_API_PORT: u16 = 47_921;
/// Lowest non-privileged port allowed for the localhost control API.
pub const MIN_CONTROL_API_PORT: u16 = 1_024;
/// Maximum custom VST3 parameter overrides persisted per slot.
pub const MAX_VST3_PARAMS_PER_SLOT: usize = 64;
/// Integer basis-point scale for normalized VST3 parameter values (`0..=10_000` = `0.0..=1.0`).
pub const VST3_PARAM_BP_MAX: u16 = 10_000;

/// Metadata for one Audio Module Class discovered inside a Windows `.vst3` bundle.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Vst3PluginInfo {
    /// Human-readable plugin name reported by `IPluginFactory::getClassInfo`.
    pub name: String,
    /// Vendor string reported by `IPluginFactory2` (empty if unavailable).
    pub vendor: String,
    /// Version string reported by `IPluginFactory2` (empty if unavailable).
    pub version: String,
    /// Subcategories (e.g., `"Fx|Dynamics"`).
    pub subcategories: String,
    /// Exact 32-hex-character Steinberg `TUID` (`FUID`) uniquely identifying the class.
    pub class_id_hex: String,
    /// Top-level `.vst3` bundle directory or single-file DLL path.
    pub bundle_path: PathBuf,
    /// Resolved `x86_64-win` DLL binary loaded inside the out-of-process worker.
    pub binary_path: PathBuf,
}

/// Normalized `[0.0, 1.0]` parameter descriptor reported by a loaded VST3 `IEditController`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Vst3ParamDescriptor {
    pub id: u32,
    pub title: String,
    pub units: String,
    pub default_normalized: f64,
    pub current_normalized: f64,
    pub step_count: i32,
}

/// Persisted normalized parameter override for one VST3 slot (`0..=10_000` = `0.0..=1.0`).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Vst3ParamOverride {
    pub id: u32,
    pub value_bp: u16,
}

impl Vst3ParamOverride {
    #[must_use]
    pub fn from_normalized(id: u32, value: f64) -> Self {
        let clamped = if value.is_finite() {
            value.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            id,
            value_bp: (clamped * f64::from(VST3_PARAM_BP_MAX)).round() as u16,
        }
    }

    #[must_use]
    pub fn normalized(&self) -> f64 {
        f64::from(self.value_bp.min(VST3_PARAM_BP_MAX)) / f64::from(VST3_PARAM_BP_MAX)
    }
}

/// Persisted configuration for one sandboxed VST3 insert slot.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Vst3SlotConfig {
    /// Whether this slot is active inside the sandboxed worker.
    pub enabled: bool,
    /// Instant dry passthrough toggle without unloading the plugin state.
    pub bypassed: bool,
    /// Target audio mixer channel (`Microphone` by default).
    pub channel: MixerChannelId,
    /// Resolved `.vst3` bundle or DLL path on disk.
    pub binary_path: PathBuf,
    /// 32-char hex Steinberg class ID (`TUID`); empty loads the first audio effect class in the DLL.
    pub class_id_hex: String,
    /// Display name shown in the UI and control API.
    pub display_name: String,
    /// Wet/dry mix percentage (`0..=100`, default `100` = 100% wet).
    pub wet_pct: u8,
    /// User-tweaked normalized `[0.0, 1.0]` VST3 parameter overrides.
    pub params: Vec<Vst3ParamOverride>,
}

impl Default for Vst3SlotConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bypassed: false,
            channel: MixerChannelId::Microphone,
            binary_path: PathBuf::new(),
            class_id_hex: String::new(),
            display_name: String::new(),
            wet_pct: 100,
            params: Vec::new(),
        }
    }
}

impl Vst3SlotConfig {
    /// True when this slot should actively load and process audio in the sandboxed worker.
    #[must_use]
    pub fn is_runnable(&self) -> bool {
        self.enabled && !self.binary_path.as_os_str().is_empty()
    }

    /// Upsert one normalized parameter override clamped cleanly to `0.0..=1.0`.
    pub fn set_param(&mut self, param_id: u32, value: f64) {
        let next = Vst3ParamOverride::from_normalized(param_id, value);
        if let Some(existing) = self.params.iter_mut().find(|p| p.id == param_id) {
            existing.value_bp = next.value_bp;
        } else if self.params.len() < MAX_VST3_PARAMS_PER_SLOT {
            self.params.push(next);
        }
    }
}

/// Top-level opt-in sandboxed VST3 plugin rack configuration (`P3-06`).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Vst3RackConfig {
    /// Master enable toggle (`false` by default = zero worker processes, zero loaded DLLs).
    pub enabled: bool,
    /// Optional additional folders searched alongside `%COMMONPROGRAMFILES%\VST3`.
    pub extra_search_dirs: Vec<PathBuf>,
    /// Up to [`MAX_VST3_SLOTS`] per-channel plugin inserts.
    pub slots: Vec<Vst3SlotConfig>,
}

impl Vst3RackConfig {
    /// True only when the rack is enabled and at least one slot has a valid enabled binary path.
    #[must_use]
    pub fn has_runnable_slots(&self) -> bool {
        self.enabled && self.slots.iter().any(Vst3SlotConfig::is_runnable)
    }

    pub fn validate(&self) -> Result<(), SettingsError> {
        if self.slots.len() > MAX_VST3_SLOTS {
            return Err(SettingsError::OutOfRange {
                field: "vst3_rack.slots",
                min: 0,
                max: MAX_VST3_SLOTS as u32,
                actual: self.slots.len() as u32,
            });
        }
        for slot in &self.slots {
            if slot.wet_pct > 100 {
                return Err(SettingsError::OutOfRange {
                    field: "vst3_rack.slots.wet_pct",
                    min: 0,
                    max: 100,
                    actual: u32::from(slot.wet_pct),
                });
            }
            if !slot.class_id_hex.is_empty()
                && (slot.class_id_hex.len() != 32
                    || !slot.class_id_hex.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Err(SettingsError::OutOfRange {
                    field: "vst3_rack.slots.class_id_hex_len",
                    min: 32,
                    max: 32,
                    actual: slot.class_id_hex.len() as u32,
                });
            }
            for p in &slot.params {
                if p.value_bp > VST3_PARAM_BP_MAX {
                    return Err(SettingsError::OutOfRange {
                        field: "vst3_rack.slots.param_value_bp",
                        min: 0,
                        max: u32::from(VST3_PARAM_BP_MAX),
                        actual: u32::from(p.value_bp),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Live runtime state of a single sandboxed VST3 slot reported to UI and control API.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Vst3SlotState {
    #[default]
    Disabled,
    Loading,
    Active {
        latency_samples: u32,
        avg_proc_us: u32,
    },
    Bypassed,
    Crashed {
        reason: String,
        crash_count: u32,
    },
    LoadError {
        reason: String,
    },
}

impl Vst3SlotState {
    #[must_use]
    pub fn short_label(&self) -> String {
        match self {
            Self::Disabled => "OFF".into(),
            Self::Loading => "LOADING".into(),
            Self::Active { avg_proc_us, .. } => {
                format!("ACTIVE · {:.1}ms", f64::from(*avg_proc_us) / 1000.0)
            }
            Self::Bypassed => "BYPASSED".into(),
            Self::Crashed { crash_count, .. } => format!("ISOLATED ({crash_count}x)"),
            Self::LoadError { .. } => "LOAD ERROR".into(),
        }
    }
}

/// Per-slot runtime telemetry published in [`crate::EngineStatus`].
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Vst3SlotRuntimeStatus {
    pub slot_index: usize,
    pub display_name: String,
    pub channel: MixerChannelId,
    pub state: Vst3SlotState,
    pub params: Vec<Vst3ParamDescriptor>,
}

impl Default for Vst3SlotRuntimeStatus {
    fn default() -> Self {
        Self {
            slot_index: 0,
            display_name: String::new(),
            channel: MixerChannelId::Microphone,
            state: Vst3SlotState::Disabled,
            params: Vec::new(),
        }
    }
}

/// Opt-in `127.0.0.1` localhost HTTP JSON + WebSocket control API configuration (`P3-06`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RemoteControlConfig {
    /// Master enable toggle (`false` by default = zero sockets, zero listener threads).
    pub enabled: bool,
    /// Loopback TCP port strictly bound on `127.0.0.1` (`1024..=65535`, default `47921`).
    pub port: u16,
    /// Optional shared bearer/query secret; auto-generated on first enable when blank.
    pub auth_token: String,
    /// Allow external controllers (Stream Deck / Touch Portal / MIDI) to trigger clip saves,
    /// screenshots, and bookmarks.
    pub allow_clip_save: bool,
}

impl Default for RemoteControlConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_CONTROL_API_PORT,
            auth_token: String::new(),
            allow_clip_save: true,
        }
    }
}

impl RemoteControlConfig {
    pub fn validate(&self) -> Result<(), SettingsError> {
        if self.port < MIN_CONTROL_API_PORT {
            return Err(SettingsError::OutOfRange {
                field: "remote_control.port",
                min: u32::from(MIN_CONTROL_API_PORT),
                max: u32::from(u16::MAX),
                actual: u32::from(self.port),
            });
        }
        Ok(())
    }
}

/// Live lifecycle status of the opt-in localhost control API listener.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RemoteControlStatus {
    #[default]
    Disabled,
    Listening {
        port: u16,
        ws_clients: usize,
    },
    PortInUse {
        port: u16,
    },
    Error {
        detail: String,
    },
}

impl RemoteControlStatus {
    #[must_use]
    pub fn short_label(&self) -> String {
        match self {
            Self::Disabled => "OFF".into(),
            Self::Listening { port, ws_clients } => {
                if *ws_clients > 0 {
                    format!("LISTENING :{port} · {ws_clients} WS")
                } else {
                    format!("LISTENING · 127.0.0.1:{port}")
                }
            }
            Self::PortInUse { port } => format!("PORT {port} BUSY"),
            Self::Error { .. } => "ERROR".into(),
        }
    }
}

/// Maximum length (in Unicode scalar values) accepted for a remote-control bookmark label.
pub const MAX_REMOTE_BOOKMARK_LABEL_CHARS: usize = 80;

/// Strictly parse one JSON [`RemoteControlAction`], rejecting unknown fields on both struct
/// variants and unit variants (where `serde`'s internal tagging alone ignores extra keys).
pub fn parse_remote_control_action_json(raw: &[u8]) -> Result<RemoteControlAction, String> {
    let val: serde_json::Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid action JSON: {e}"))?;
    let obj_len = val
        .as_object()
        .ok_or_else(|| "action payload must be a JSON object".to_string())?
        .len();
    let action: RemoteControlAction =
        serde_json::from_value(val).map_err(|e| format!("invalid action payload: {e}"))?;
    let is_unit_variant = matches!(
        action,
        RemoteControlAction::GetStatus
            | RemoteControlAction::SaveShort
            | RemoteControlAction::SaveLong
            | RemoteControlAction::CaptureScreenshot
            | RemoteControlAction::ToggleMicMute
            | RemoteControlAction::ReloadVst3
    );
    if is_unit_variant && obj_len != 1 {
        return Err("unexpected extra field(s) in unit action payload".into());
    }
    Ok(action)
}

/// Structured command accepted by `POST /api/v1/action` and `GET /api/v1/ws`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteControlAction {
    /// Request the current live JSON status snapshot (primarily for WebSocket clients).
    GetStatus,
    /// Trigger instant short clip save (`short_clip_secs`).
    SaveShort,
    /// Trigger full replay buffer save (`lookback_secs`).
    SaveLong,
    /// Capture an instant PNG screenshot.
    CaptureScreenshot,
    /// Stamp a replay timeline bookmark.
    AddBookmark {
        #[serde(default)]
        label: Option<String>,
    },
    /// Explicitly mute (`muted = true`) or unmute (`muted = false`) the microphone.
    SetMicMute { muted: bool },
    /// Toggle microphone mute (`Off` <-> `AlwaysOn`).
    ToggleMicMute,
    /// Set microphone gain percentage (`0..=100`).
    SetMicVolume { pct: u8 },
    /// Set desktop/system audio gain percentage (`0..=100`).
    SetSystemVolume { pct: u8 },
    /// Toggle built-in 6-stage pure-Rust Mic DSP rack.
    SetMicDspEnabled { enabled: bool },
    /// Apply a built-in Mic DSP preset (`Flat`, `Broadcast`, `Presence`, `Warmth`, `Custom`).
    SetMicDspPreset { preset: MicDspPreset },
    /// Toggle sidechain Auto-Ducking.
    SetAutoDuckEnabled { enabled: bool },
    /// Apply a 1-click Wave Link-style routing matrix profile (`Gaming`, `Streaming`, `CleanVod`, `Meeting`).
    SetRoutingProfile { profile: AudioProfilePreset },
    /// Update one channel -> submix cell toggle and optional send percentage (`0..=200`).
    SetRoutingCell {
        channel: MixerChannelId,
        bus: SubmixBus,
        enabled: bool,
        #[serde(default)]
        gain_pct: Option<u8>,
    },
    /// Mute or unmute one output submix bus.
    SetBusMute { bus: SubmixBus, muted: bool },
    /// Set master volume (`0..=200`) on one output submix bus.
    SetBusVolume { bus: SubmixBus, volume_pct: u8 },
    /// Toggle bypass on one sandboxed VST3 slot.
    SetVst3Bypass { slot: usize, bypassed: bool },
    /// Update a normalized `[0.0, 1.0]` parameter on one sandboxed VST3 slot.
    SetVst3Param {
        slot: usize,
        param_id: u32,
        value: f64,
    },
    /// Reload the sandboxed VST3 worker and clear crashed slot isolation flags.
    ReloadVst3,
}

/// Effect produced by applying a [`RemoteControlAction`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RemoteControlEffect {
    NoOp,
    ConfigUpdated,
    TriggerSaveShort,
    TriggerSaveLong,
    TriggerScreenshot,
    TriggerBookmark(String),
    ReloadVst3,
}

fn validate_runnable_vst3_slot<'a, 'b>(
    cfg: &'a mut AppConfig,
    vst3_runtime: Option<&'b [Vst3SlotRuntimeStatus]>,
    slot: usize,
) -> Result<(&'a mut Vst3SlotConfig, Option<&'b Vst3SlotRuntimeStatus>), String> {
    if !cfg.vst3_rack.enabled {
        return Err("VST3 plugin rack is disabled".into());
    }
    let entry = cfg
        .vst3_rack
        .slots
        .get_mut(slot)
        .ok_or_else(|| format!("VST3 slot index {slot} out of range"))?;
    if !entry.is_runnable() {
        return Err(format!(
            "VST3 slot {slot} is disabled or has no plugin configured"
        ));
    }
    let rt = if let Some(rt_slots) = vst3_runtime {
        let rt = rt_slots
            .get(slot)
            .ok_or_else(|| format!("VST3 slot {slot} is not loaded in worker"))?;
        if !matches!(
            rt.state,
            Vst3SlotState::Active { .. } | Vst3SlotState::Bypassed
        ) {
            return Err(format!(
                "VST3 slot {slot} is not runnable (state: {})",
                rt.state.short_label()
            ));
        }
        Some(rt)
    } else {
        None
    };
    Ok((entry, rt))
}

/// Apply one [`RemoteControlAction`] against `cfg` with optional live `vst3_runtime` slot metadata
/// so VST3 bypass/parameter updates validate both runnable state and known parameter IDs.
pub fn apply_remote_control_action_with_runtime(
    cfg: &mut AppConfig,
    vst3_runtime: Option<&[Vst3SlotRuntimeStatus]>,
    action: &RemoteControlAction,
) -> Result<RemoteControlEffect, String> {
    match action {
        RemoteControlAction::GetStatus => Ok(RemoteControlEffect::NoOp),
        RemoteControlAction::SaveShort => {
            if !cfg.remote_control.allow_clip_save {
                return Err("clip save triggers are disabled in remote_control settings".into());
            }
            Ok(RemoteControlEffect::TriggerSaveShort)
        }
        RemoteControlAction::SaveLong => {
            if !cfg.remote_control.allow_clip_save {
                return Err("clip save triggers are disabled in remote_control settings".into());
            }
            Ok(RemoteControlEffect::TriggerSaveLong)
        }
        RemoteControlAction::CaptureScreenshot => {
            if !cfg.remote_control.allow_clip_save {
                return Err("screenshot triggers are disabled in remote_control settings".into());
            }
            Ok(RemoteControlEffect::TriggerScreenshot)
        }
        RemoteControlAction::AddBookmark { label } => {
            if !cfg.remote_control.allow_clip_save {
                return Err("bookmark triggers are disabled in remote_control settings".into());
            }
            let text = match label.as_deref() {
                Some(raw) => {
                    if raw.chars().any(char::is_control) {
                        return Err("bookmark label must not contain control characters".into());
                    }
                    let trimmed = raw.trim();
                    if trimmed.chars().count() > MAX_REMOTE_BOOKMARK_LABEL_CHARS {
                        return Err(format!(
                            "bookmark label exceeds maximum length of {MAX_REMOTE_BOOKMARK_LABEL_CHARS} characters"
                        ));
                    }
                    if trimmed.is_empty() {
                        "Remote Bookmark".to_string()
                    } else {
                        trimmed.to_string()
                    }
                }
                None => "Remote Bookmark".to_string(),
            };
            Ok(RemoteControlEffect::TriggerBookmark(text))
        }
        RemoteControlAction::SetMicMute { muted } => {
            cfg.mic_mode = if *muted {
                MicInputMode::Off
            } else {
                MicInputMode::AlwaysOn
            };
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::ToggleMicMute => {
            cfg.mic_mode = if cfg.mic_mode.is_enabled() {
                MicInputMode::Off
            } else {
                MicInputMode::AlwaysOn
            };
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetMicVolume { pct } => {
            if *pct > 100 {
                return Err(format!(
                    "mic volume pct {pct} out of range (expected 0..=100)"
                ));
            }
            cfg.mic_volume_pct = *pct;
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetSystemVolume { pct } => {
            if *pct > 100 {
                return Err(format!(
                    "system volume pct {pct} out of range (expected 0..=100)"
                ));
            }
            cfg.system_volume_pct = *pct;
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetMicDspEnabled { enabled } => {
            cfg.mic_dsp.enabled = *enabled;
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetMicDspPreset { preset } => {
            cfg.mic_dsp.apply_preset(*preset);
            cfg.mic_dsp.enabled = true;
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetAutoDuckEnabled { enabled } => {
            cfg.auto_duck.enabled = *enabled;
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetRoutingProfile { profile } => {
            cfg.routing_matrix.enabled = true;
            cfg.routing_matrix.apply_profile(*profile);
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetRoutingCell {
            channel,
            bus,
            enabled,
            gain_pct,
        } => {
            if let Some(g) = gain_pct
                && *g > 200
            {
                return Err(format!(
                    "routing cell gain_pct {g} out of range (expected 0..=200)"
                ));
            }
            cfg.routing_matrix.enabled = true;
            let cell = &mut cfg.routing_matrix.cells[channel.index()][bus.index()];
            cell.routed = *enabled;
            if let Some(g) = gain_pct {
                cell.gain_pct = *g;
            }
            cfg.routing_matrix.active_profile = AudioProfilePreset::Custom;
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetBusMute { bus, muted } => {
            cfg.routing_matrix.enabled = true;
            cfg.routing_matrix.buses[bus.index()].muted = *muted;
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetBusVolume { bus, volume_pct } => {
            if *volume_pct > 200 {
                return Err(format!(
                    "bus volume_pct {volume_pct} out of range (expected 0..=200)"
                ));
            }
            cfg.routing_matrix.enabled = true;
            cfg.routing_matrix.buses[bus.index()].master_volume_pct = *volume_pct;
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetVst3Bypass { slot, bypassed } => {
            let (entry, _) = validate_runnable_vst3_slot(cfg, vst3_runtime, *slot)?;
            entry.bypassed = *bypassed;
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::SetVst3Param {
            slot,
            param_id,
            value,
        } => {
            let (entry, rt) = validate_runnable_vst3_slot(cfg, vst3_runtime, *slot)?;
            if !value.is_finite() || !(0.0..=1.0).contains(value) {
                return Err("parameter value must be finite and within 0.0..=1.0".into());
            }
            if let Some(rt) = rt {
                if !rt.params.iter().any(|p| p.id == *param_id) {
                    return Err(format!(
                        "unknown VST3 parameter id {param_id} for slot {slot}"
                    ));
                }
            } else if !entry.params.iter().any(|p| p.id == *param_id) {
                return Err(format!(
                    "unknown VST3 parameter id {param_id} for slot {slot} (no discovered parameter metadata)"
                ));
            }
            entry.set_param(*param_id, *value);
            Ok(RemoteControlEffect::ConfigUpdated)
        }
        RemoteControlAction::ReloadVst3 => {
            if !cfg.vst3_rack.enabled {
                return Err("VST3 plugin rack is disabled".into());
            }
            Ok(RemoteControlEffect::ReloadVst3)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_opt_in_and_validate_cleanly() {
        let vst3 = Vst3RackConfig::default();
        assert!(!vst3.enabled);
        assert!(!vst3.has_runnable_slots());
        vst3.validate().expect("default vst3 config valid");

        let rc = RemoteControlConfig::default();
        assert!(!rc.enabled);
        assert_eq!(rc.port, DEFAULT_CONTROL_API_PORT);
        assert!(rc.allow_clip_save);
        rc.validate().expect("default remote control config valid");
    }

    #[test]
    fn vst3_validation_rejects_bad_slot_count_wet_and_cid() {
        let mut bad = Vst3RackConfig {
            enabled: true,
            extra_search_dirs: Vec::new(),
            slots: vec![Vst3SlotConfig::default(); MAX_VST3_SLOTS + 1],
        };
        assert!(bad.validate().is_err());

        bad.slots.truncate(1);
        bad.slots[0].wet_pct = 150;
        assert!(bad.validate().is_err());

        bad.slots[0].wet_pct = 100;
        bad.slots[0].class_id_hex = "not-a-valid-32-hex-cid".into();
        assert!(bad.validate().is_err());

        bad.slots[0].class_id_hex = "0123456789ABCDEF0123456789abcdef".into();
        bad.validate().expect("valid 32-hex cid passes");
    }

    #[test]
    fn remote_control_actions_update_audio_matrix_vst3_and_respect_clip_guard() {
        let mut cfg = AppConfig::default();
        cfg.remote_control.allow_clip_save = false;
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::SaveShort
            )
            .is_err()
        );

        cfg.remote_control.allow_clip_save = true;
        assert_eq!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::SaveShort
            )
            .unwrap(),
            RemoteControlEffect::TriggerSaveShort
        );
        assert_eq!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::AddBookmark {
                    label: Some("1v3 Clutch".into()),
                }
            )
            .unwrap(),
            RemoteControlEffect::TriggerBookmark("1v3 Clutch".into())
        );

        // Mic mute toggle & strict volume range validation
        apply_remote_control_action_with_runtime(
            &mut cfg,
            None,
            &RemoteControlAction::SetMicMute { muted: true },
        )
        .unwrap();
        assert_eq!(cfg.mic_mode, MicInputMode::Off);
        apply_remote_control_action_with_runtime(
            &mut cfg,
            None,
            &RemoteControlAction::ToggleMicMute,
        )
        .unwrap();
        assert_eq!(cfg.mic_mode, MicInputMode::AlwaysOn);
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::SetMicVolume { pct: 250 }
            )
            .is_err()
        );
        apply_remote_control_action_with_runtime(
            &mut cfg,
            None,
            &RemoteControlAction::SetMicVolume { pct: 85 },
        )
        .unwrap();
        assert_eq!(cfg.mic_volume_pct, 85);

        // Bookmark label length and control-character bounds
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::AddBookmark {
                    label: Some("x".repeat(MAX_REMOTE_BOOKMARK_LABEL_CHARS + 1)),
                }
            )
            .is_err()
        );
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::AddBookmark {
                    label: Some("bad\nlabel".into()),
                }
            )
            .is_err()
        );

        // Routing profile & bus mute
        apply_remote_control_action_with_runtime(
            &mut cfg,
            None,
            &RemoteControlAction::SetRoutingProfile {
                profile: AudioProfilePreset::CleanVod,
            },
        )
        .unwrap();
        assert!(cfg.routing_matrix.enabled);
        assert_eq!(
            cfg.routing_matrix.active_profile,
            AudioProfilePreset::CleanVod
        );
        apply_remote_control_action_with_runtime(
            &mut cfg,
            None,
            &RemoteControlAction::SetBusMute {
                bus: SubmixBus::MonitorMix,
                muted: true,
            },
        )
        .unwrap();
        assert!(cfg.routing_matrix.buses[SubmixBus::MonitorMix.index()].muted);
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::SetBusVolume {
                    bus: SubmixBus::MonitorMix,
                    volume_pct: 201,
                }
            )
            .is_err()
        );

        // VST3 rack disabled -> bypass, param, and reload MUST fail closed.
        cfg.vst3_rack.slots.push(Vst3SlotConfig {
            enabled: false,
            display_name: "ReaComp".into(),
            binary_path: PathBuf::from("C:\\Program Files\\Common Files\\VST3\\reacomp.vst3"),
            ..Default::default()
        });
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::SetVst3Bypass {
                    slot: 0,
                    bypassed: true,
                }
            )
            .is_err()
        );
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::ReloadVst3
            )
            .is_err()
        );

        // Rack enabled, slot still disabled -> rejected.
        cfg.vst3_rack.enabled = true;
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                None,
                &RemoteControlAction::SetVst3Bypass {
                    slot: 0,
                    bypassed: true,
                }
            )
            .is_err()
        );

        // Slot runnable + live runtime metadata: unknown param & out-of-range value rejected,
        // known param ID succeeds.
        cfg.vst3_rack.slots[0].enabled = true;
        let runtime_slots = vec![Vst3SlotRuntimeStatus {
            slot_index: 0,
            display_name: "ReaComp".into(),
            channel: MixerChannelId::Microphone,
            state: Vst3SlotState::Active {
                latency_samples: 0,
                avg_proc_us: 120,
            },
            params: vec![Vst3ParamDescriptor {
                id: 7,
                title: "Threshold".into(),
                units: "dB".into(),
                default_normalized: 0.5,
                current_normalized: 0.5,
                step_count: 0,
            }],
        }];
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                Some(&runtime_slots),
                &RemoteControlAction::SetVst3Param {
                    slot: 0,
                    param_id: 999,
                    value: 0.5,
                }
            )
            .is_err()
        );
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                Some(&runtime_slots),
                &RemoteControlAction::SetVst3Param {
                    slot: 0,
                    param_id: 7,
                    value: 1.5,
                }
            )
            .is_err()
        );
        apply_remote_control_action_with_runtime(
            &mut cfg,
            Some(&runtime_slots),
            &RemoteControlAction::SetVst3Bypass {
                slot: 0,
                bypassed: true,
            },
        )
        .unwrap();
        assert!(cfg.vst3_rack.slots[0].bypassed);
        apply_remote_control_action_with_runtime(
            &mut cfg,
            Some(&runtime_slots),
            &RemoteControlAction::SetVst3Param {
                slot: 0,
                param_id: 7,
                value: 0.75,
            },
        )
        .unwrap();
        assert!((cfg.vst3_rack.slots[0].params[0].normalized() - 0.75).abs() < 1e-4);

        // Crashed runtime slot cannot accept bypass or parameter mutations.
        let crashed_slots = vec![Vst3SlotRuntimeStatus {
            state: Vst3SlotState::Crashed {
                reason: "timeout".into(),
                crash_count: 1,
            },
            ..runtime_slots[0].clone()
        }];
        assert!(
            apply_remote_control_action_with_runtime(
                &mut cfg,
                Some(&crashed_slots),
                &RemoteControlAction::SetVst3Bypass {
                    slot: 0,
                    bypassed: false,
                }
            )
            .is_err()
        );

        // Unknown fields in JSON action body rejected on both unit and struct variants.
        assert!(
            parse_remote_control_action_json(br#"{"cmd":"toggle_mic_mute","unexpected":123}"#)
                .is_err()
        );
        assert!(
            parse_remote_control_action_json(
                br#"{"cmd":"set_mic_mute","muted":true,"unexpected":123}"#
            )
            .is_err()
        );
        assert_eq!(
            parse_remote_control_action_json(br#"{"cmd":"toggle_mic_mute"}"#).unwrap(),
            RemoteControlAction::ToggleMicMute
        );
    }

    #[test]
    fn remote_control_action_json_roundtrips_for_stream_deck_payloads() {
        let raw = r#"{"cmd":"set_routing_profile","profile":"clean-vod"}"#;
        let parsed: RemoteControlAction = serde_json::from_str(raw).expect("parse profile action");
        assert_eq!(
            parsed,
            RemoteControlAction::SetRoutingProfile {
                profile: AudioProfilePreset::CleanVod
            }
        );

        let raw_cell = r#"{"cmd":"set_routing_cell","channel":"music","bus":"stream-mix","enabled":false,"gain_pct":0}"#;
        let parsed_cell: RemoteControlAction =
            serde_json::from_str(raw_cell).expect("parse cell action");
        assert_eq!(
            parsed_cell,
            RemoteControlAction::SetRoutingCell {
                channel: MixerChannelId::Music,
                bus: SubmixBus::StreamMix,
                enabled: false,
                gain_pct: Some(0),
            }
        );
    }
}
