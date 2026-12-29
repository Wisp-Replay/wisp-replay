//! Pure-Rust tiered desktop telemetry & diagnostics contract (`Off` / `Minimal` / `Full`).
//!
//! Mirrors `wisp-web/packages/shared/src/telemetry-contracts.ts` verbatim so payloads pass strict
//! `.strict()` Zod validation on `POST https://api.wispreplay.com/v1/telemetry/events`.
//!
//! # Privacy Invariants
//! - Never serializes clips, screenshots, audio, raw device/display names, host file paths,
//!   window titles, running processes, Riot PUUIDs/IDs, Steam/Discord IDs, user IDs, emails,
//!   or third-party auth files.
//! - When effective level is [`TelemetryLevel::Off`], no batch can be built.
//! - When effective level is [`TelemetryLevel::Minimal`], `full` diagnostic fields and
//!   `runtime_perf` / `error_report` events are stripped/forbidden at construction time.

use serde::{Deserialize, Serialize};

use crate::{InstallKind, UpdateTrack, VideoCodec};

pub const TELEMETRY_SCHEMA_VERSION: u8 = 1;
pub const TELEMETRY_MAX_EVENTS_PER_BATCH: usize = 64;
pub const TELEMETRY_MIN_UNIX_MS: u64 = 1_700_000_000_000;
pub const TELEMETRY_MAX_UNIX_MS: u64 = 4_102_444_800_000;
pub const TELEMETRY_MAX_SESSION_COUNT: u32 = 10_000;
pub const TELEMETRY_MIN_DISPLAY_HZ: u32 = 30;
pub const TELEMETRY_MAX_DISPLAY_HZ: u32 = 1_000;
pub const TELEMETRY_MAX_ENCODE_P95_TENTHS: u32 = 100_000;
pub const TELEMETRY_MAX_DROPPED_BPS: u32 = 10_000;
pub const TELEMETRY_MAX_AUDIO_UNDERRUNS: u32 = 100_000;

/// User-configurable telemetry level (`Settings -> App -> Privacy & Telemetry`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryLevel {
    /// Zero telemetry traffic. Queued events are dropped immediately and `telemetry.id` is deleted.
    Off,
    /// Default level: hashed random install ID, version/track/OS/GPU vendor/encoder/codec,
    /// signed-in boolean, updater outcome, and coarse per-session feature counts.
    #[default]
    Minimal,
    /// Opt-in diagnostics: adds coarse GPU model bucket, display resolution/Hz bucket, scrubbed
    /// encode/audio performance summaries, and stripped error codes with crate-relative source lines.
    Full,
}

impl TelemetryLevel {
    pub const ALL: [Self; 3] = [Self::Off, Self::Minimal, Self::Full];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Minimal => "Minimal",
            Self::Full => "Full",
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Full => "full",
        }
    }

    #[must_use]
    pub fn parse_env_value(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "none" | "disabled" => Some(Self::Off),
            "minimal" | "min" | "basic" => Some(Self::Minimal),
            "full" | "all" | "diagnostics" => Some(Self::Full),
            _ => None,
        }
    }
}

/// Environment lock reason when an env variable overrides the saved config level.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ResolvedTelemetryLevel {
    pub saved: TelemetryLevel,
    pub effective: TelemetryLevel,
    pub lock_reason: Option<String>,
}

fn is_truthy_env(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn is_falsy_env(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Resolve effective telemetry level applying environment overrides in strict precedence order:
/// 1. `DO_NOT_TRACK=1` -> locked `Off`
/// 2. `WISP_TELEMETRY_ENABLED=false|0` -> locked `Off`
/// 3. `WISP_TELEMETRY` / `WISP_TELEMETRY_TIER` (`off|minimal|full`; unknown -> `Off`)
/// 4. `WISP_TELEMETRY_ENABLED=true|1` -> promotes saved `Off` to `Minimal`
/// 5. CI environments (`CI`, `GITHUB_ACTIONS`, `GITLAB_CI`, `JENKINS_URL`) -> locked `Off`
/// 6. Saved user preference from `config.toml`
#[must_use]
pub fn resolve_effective_telemetry_level<F>(
    saved: TelemetryLevel,
    mut get_env: F,
) -> ResolvedTelemetryLevel
where
    F: FnMut(&str) -> Option<String>,
{
    if let Some(dnt) = get_env("DO_NOT_TRACK")
        && is_truthy_env(&dnt)
    {
        return ResolvedTelemetryLevel {
            saved,
            effective: TelemetryLevel::Off,
            lock_reason: Some("Locked off by DO_NOT_TRACK=1".to_string()),
        };
    }

    if let Some(enabled) = get_env("WISP_TELEMETRY_ENABLED")
        && is_falsy_env(&enabled)
    {
        return ResolvedTelemetryLevel {
            saved,
            effective: TelemetryLevel::Off,
            lock_reason: Some("Locked off by WISP_TELEMETRY_ENABLED=false".to_string()),
        };
    }

    for var_name in ["WISP_TELEMETRY", "WISP_TELEMETRY_TIER"] {
        if let Some(raw) = get_env(var_name)
            && !raw.trim().is_empty()
        {
            let effective = TelemetryLevel::parse_env_value(&raw).unwrap_or(TelemetryLevel::Off);
            return ResolvedTelemetryLevel {
                saved,
                effective,
                lock_reason: Some(format!("Locked to {} by {var_name}", effective.label())),
            };
        }
    }

    if let Some(enabled) = get_env("WISP_TELEMETRY_ENABLED")
        && is_truthy_env(&enabled)
    {
        let effective = if saved == TelemetryLevel::Off {
            TelemetryLevel::Minimal
        } else {
            saved
        };
        return ResolvedTelemetryLevel {
            saved,
            effective,
            lock_reason: Some("Enabled by WISP_TELEMETRY_ENABLED=true".to_string()),
        };
    }

    for ci_var in ["CI", "GITHUB_ACTIONS", "GITLAB_CI", "JENKINS_URL"] {
        if let Some(raw) = get_env(ci_var)
            && !raw.trim().is_empty()
            && !is_falsy_env(&raw)
        {
            return ResolvedTelemetryLevel {
                saved,
                effective: TelemetryLevel::Off,
                lock_reason: Some(format!("Disabled automatically in CI ({ci_var})")),
            };
        }
    }

    ResolvedTelemetryLevel {
        saved,
        effective: saved,
        lock_reason: None,
    }
}

/// Live telemetry status mirrored from the resident daemon to the Settings UI over IPC.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct TelemetryStatusSnapshot {
    pub saved_level: TelemetryLevel,
    pub effective_level: TelemetryLevel,
    pub lock_reason: Option<String>,
    /// Short non-reversible display prefix of the hashed install ID (None when Off).
    pub install_hash_prefix: Option<String>,
    pub events_sent: u64,
    pub last_sent_at_unix: Option<u64>,
    /// Exact JSON of the latest sent batch (or live preview of what would be sent).
    pub last_payload_json: Option<String>,
    pub last_error: Option<String>,
}

impl Default for TelemetryStatusSnapshot {
    fn default() -> Self {
        Self {
            saved_level: TelemetryLevel::Minimal,
            effective_level: TelemetryLevel::Minimal,
            lock_reason: None,
            install_hash_prefix: None,
            events_sent: 0,
            last_sent_at_unix: None,
            last_payload_json: None,
            last_error: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryTrack {
    Stable,
    Nightly,
}

impl From<UpdateTrack> for TelemetryTrack {
    fn from(value: UpdateTrack) -> Self {
        match value {
            UpdateTrack::Stable => Self::Stable,
            UpdateTrack::Nightly => Self::Nightly,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryInstallKind {
    Installed,
    Portable,
}

impl From<InstallKind> for TelemetryInstallKind {
    fn from(value: InstallKind) -> Self {
        match value {
            InstallKind::Installed => Self::Installed,
            InstallKind::Portable => Self::Portable,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryOsBucket {
    #[serde(rename = "win11_24h2")]
    Win1124h2,
    #[serde(rename = "win11_23h2")]
    Win1123h2,
    #[serde(rename = "win11_22h2")]
    Win1122h2,
    Win11,
    Win10,
    WindowsOther,
}

#[must_use]
pub fn classify_os_bucket(major: u32, build: u32, display_version: &str) -> TelemetryOsBucket {
    let dv = display_version.trim().to_ascii_uppercase();
    if major >= 10 && build >= 22000 {
        if build >= 26100 || dv.starts_with("24H2") || dv.starts_with("25H2") {
            TelemetryOsBucket::Win1124h2
        } else if build >= 22631 || dv == "23H2" {
            TelemetryOsBucket::Win1123h2
        } else if build >= 22621 || dv == "22H2" {
            TelemetryOsBucket::Win1122h2
        } else {
            TelemetryOsBucket::Win11
        }
    } else if major == 10 && build >= 10240 {
        TelemetryOsBucket::Win10
    } else {
        TelemetryOsBucket::WindowsOther
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryCpuArch {
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "aarch64")]
    Aarch64,
}

#[must_use]
pub const fn current_cpu_arch() -> TelemetryCpuArch {
    #[cfg(target_arch = "aarch64")]
    {
        TelemetryCpuArch::Aarch64
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        TelemetryCpuArch::X86_64
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryGpuVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
    Unknown,
}

#[must_use]
pub fn classify_gpu_vendor(gpu_name: &str) -> TelemetryGpuVendor {
    let lower = gpu_name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return TelemetryGpuVendor::Unknown;
    }
    if lower.contains("nvidia")
        || lower.contains("geforce")
        || lower.contains("rtx")
        || lower.contains("gtx")
        || lower.contains("quadro")
    {
        TelemetryGpuVendor::Nvidia
    } else if lower.contains("amd") || lower.contains("radeon") {
        TelemetryGpuVendor::Amd
    } else if lower.contains("intel") || lower.contains("arc") || lower.contains("uhd") {
        TelemetryGpuVendor::Intel
    } else {
        TelemetryGpuVendor::Other
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryEncoderBackend {
    Nvenc,
    Amf,
    Qsv,
    Software,
    Unknown,
}

#[must_use]
pub fn classify_encoder_backend(encoder_name: &str) -> TelemetryEncoderBackend {
    let lower = encoder_name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return TelemetryEncoderBackend::Unknown;
    }
    if lower.contains("nvenc") || lower.contains("nvidia") {
        TelemetryEncoderBackend::Nvenc
    } else if lower.contains("amf") || lower.contains("amd") || lower.contains("radeon") {
        TelemetryEncoderBackend::Amf
    } else if lower.contains("qsv") || lower.contains("quick sync") || lower.contains("intel") {
        TelemetryEncoderBackend::Qsv
    } else if lower.contains("software") || lower.contains("x264") || lower.contains("cpu") {
        TelemetryEncoderBackend::Software
    } else {
        TelemetryEncoderBackend::Unknown
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryCodec {
    H264,
    Hevc,
    Av1,
    Unknown,
}

impl From<VideoCodec> for TelemetryCodec {
    fn from(value: VideoCodec) -> Self {
        match value {
            VideoCodec::H264 => Self::H264,
            VideoCodec::Hevc => Self::Hevc,
            VideoCodec::Av1 => Self::Av1,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryEventKind {
    AppStart,
    SessionSummary,
    UpdateResult,
    RuntimePerf,
    ErrorReport,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryUptimeBucket {
    #[serde(rename = "under_5m")]
    Under5m,
    #[serde(rename = "5m_30m")]
    M5To30m,
    #[serde(rename = "30m_2h")]
    M30To2h,
    #[serde(rename = "2h_6h")]
    H2To6h,
    #[serde(rename = "over_6h")]
    Over6h,
}

#[must_use]
pub const fn bucket_uptime_secs(secs: u64) -> TelemetryUptimeBucket {
    if secs < 5 * 60 {
        TelemetryUptimeBucket::Under5m
    } else if secs < 30 * 60 {
        TelemetryUptimeBucket::M5To30m
    } else if secs < 2 * 3600 {
        TelemetryUptimeBucket::M30To2h
    } else if secs < 6 * 3600 {
        TelemetryUptimeBucket::H2To6h
    } else {
        TelemetryUptimeBucket::Over6h
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryRecordingBucket {
    None,
    #[serde(rename = "under_15m")]
    Under15m,
    #[serde(rename = "15m_1h")]
    M15To1h,
    #[serde(rename = "1h_4h")]
    H1To4h,
    #[serde(rename = "over_4h")]
    Over4h,
}

#[must_use]
pub const fn bucket_recording_secs(secs: u64) -> TelemetryRecordingBucket {
    if secs == 0 {
        TelemetryRecordingBucket::None
    } else if secs < 15 * 60 {
        TelemetryRecordingBucket::Under15m
    } else if secs < 3600 {
        TelemetryRecordingBucket::M15To1h
    } else if secs < 4 * 3600 {
        TelemetryRecordingBucket::H1To4h
    } else {
        TelemetryRecordingBucket::Over4h
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryUpdateOutcome {
    Succeeded,
    RolledBack,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum TelemetryDisplayResBucket {
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "1440p")]
    P1440,
    #[serde(rename = "2160p")]
    P2160,
    #[serde(rename = "ultrawide")]
    Ultrawide,
    #[serde(rename = "other")]
    Other,
}

#[must_use]
pub fn classify_display_res_bucket(w: u32, h: u32) -> TelemetryDisplayResBucket {
    if w == 0 || h == 0 {
        return TelemetryDisplayResBucket::Other;
    }
    // Ultrawide aspect ratio >= 2.1 (e.g. 2560x1080, 3440x1440, 5120x1440)
    if u64::from(w) * 10 >= u64::from(h) * 21 {
        return TelemetryDisplayResBucket::Ultrawide;
    }
    match h {
        720 => TelemetryDisplayResBucket::P720,
        1080 => TelemetryDisplayResBucket::P1080,
        1440 => TelemetryDisplayResBucket::P1440,
        2160 => TelemetryDisplayResBucket::P2160,
        _ => TelemetryDisplayResBucket::Other,
    }
}

/// Sanitize a DXGI GPU adapter string into a bounded safe model bucket (`^[A-Za-z0-9 ._+/-]{2,48}$`).
#[must_use]
pub fn sanitize_gpu_model_bucket(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '+' | '/' | '-'))
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(48).collect();
    let final_str = truncated.trim().to_string();
    if final_str.len() >= 2 {
        Some(final_str)
    } else {
        None
    }
}

/// Validate a stripped error code token (`^[A-Z][A-Z0-9_]{1,63}$`).
#[must_use]
pub fn is_valid_error_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return false;
    }
    bytes[0].is_ascii_uppercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

/// Validate a telemetry semver string (`^[0-9]+\.[0-9]+\.[0-9]+(?:-[a-zA-Z0-9.-]{1,40})?$`).
#[must_use]
pub fn is_valid_semver(version: &str) -> bool {
    let (core, pre) = match version.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (version, None),
    };
    let mut parts = core.split('.');
    let valid_core = matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None)
            if !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
                && c.bytes().all(|x| x.is_ascii_digit())
    );
    if !valid_core {
        return false;
    }
    match pre {
        None => true,
        Some(p) => {
            !p.is_empty()
                && p.len() <= 40
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        }
    }
}

/// Validate a 64-char lowercase SHA-256 hex digest (`^[a-f0-9]{64}$`).
#[must_use]
pub fn is_valid_install_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validate a bounded lowercase hex/UUID event ID (`^[a-f0-9-]{16,64}$`).
#[must_use]
pub fn is_valid_event_id(id: &str) -> bool {
    (16..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

/// Validate a telemetry unix timestamp in milliseconds.
#[must_use]
pub const fn is_valid_unix_ms(ts_ms: u64) -> bool {
    ts_ms >= TELEMETRY_MIN_UNIX_MS && ts_ms <= TELEMETRY_MAX_UNIX_MS
}

/// Validate a GPU model bucket string (`^[A-Za-z0-9 ._+/-]{2,48}$`).
#[must_use]
pub fn is_valid_gpu_model_bucket(model: &str) -> bool {
    (2..=48).contains(&model.len())
        && model.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'+' | b'/' | b'-')
        })
}

/// Validate a crate-relative source site (`^[a-z0-9_-]+(?:/[a-z0-9_.-]+)*:\d{1,6}$`).
#[must_use]
pub fn is_valid_source_site(site: &str) -> bool {
    let Some((path, line)) = site.rsplit_once(':') else {
        return false;
    };
    if line.is_empty() || line.len() > 6 || !line.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if path.is_empty() || path.contains("..") || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    path.split('/').enumerate().all(|(idx, seg)| {
        !seg.is_empty()
            && seg.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'_'
                    || b == b'-'
                    || (idx > 0 && b == b'.')
            })
    })
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TelemetryAppContextV1 {
    pub version: String,
    pub track: TelemetryTrack,
    pub install_kind: TelemetryInstallKind,
    pub os_family: String,
    pub os_bucket: TelemetryOsBucket,
    pub cpu_arch: TelemetryCpuArch,
    pub gpu_vendor: TelemetryGpuVendor,
    pub encoder_backend: TelemetryEncoderBackend,
    pub codec: TelemetryCodec,
    pub signed_in: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TelemetrySessionPayloadV1 {
    pub uptime_bucket: TelemetryUptimeBucket,
    pub recording_active_bucket: TelemetryRecordingBucket,
    pub clips_saved: u32,
    pub clips_trimmed: u32,
    pub discord_copies: u32,
    pub multitrack_audio_enabled: bool,
    pub vst3_enabled: bool,
    pub valorant_autoclip_enabled: bool,
    pub cs2_gsi_enabled: bool,
    pub companion_installed: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TelemetryUpdatePayloadV1 {
    pub outcome: TelemetryUpdateOutcome,
    pub from_version: String,
    pub to_version: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct TelemetryFullDiagnosticsV1 {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_model_bucket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_hz_bucket: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_res_bucket: Option<TelemetryDisplayResBucket>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encode_p95_ms_tenths: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_frame_bps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_underruns: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_site: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TelemetryEventV1 {
    pub event_id: String,
    pub kind: TelemetryEventKind,
    pub occurred_at_unix_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<TelemetrySessionPayloadV1>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<TelemetryUpdatePayloadV1>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full: Option<TelemetryFullDiagnosticsV1>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TelemetryBatchV1 {
    pub schema_version: u8,
    pub level: TelemetryLevel,
    pub install_hash: String,
    pub sent_at_unix_ms: u64,
    pub app: TelemetryAppContextV1,
    pub events: Vec<TelemetryEventV1>,
}

impl TelemetryBatchV1 {
    /// Build a strictly validated, level-filtered batch matching the server Zod contract
    /// (`TelemetryBatchV1Schema`). Returns `None` if `level == Off`, batch envelope fields fail
    /// validation, or no eligible valid events remain.
    #[must_use]
    pub fn build(
        level: TelemetryLevel,
        install_hash: String,
        sent_at_unix_ms: u64,
        app: TelemetryAppContextV1,
        raw_events: Vec<TelemetryEventV1>,
    ) -> Option<Self> {
        if level == TelemetryLevel::Off {
            return None;
        }
        if !is_valid_install_hash(&install_hash)
            || !is_valid_unix_ms(sent_at_unix_ms)
            || !is_valid_semver(&app.version)
            || app.os_family != "windows"
        {
            return None;
        }
        let mut events = Vec::with_capacity(raw_events.len().min(TELEMETRY_MAX_EVENTS_PER_BATCH));
        for mut ev in raw_events {
            if events.len() >= TELEMETRY_MAX_EVENTS_PER_BATCH {
                break;
            }
            if !is_valid_event_id(&ev.event_id) || !is_valid_unix_ms(ev.occurred_at_unix_ms) {
                continue;
            }
            if level == TelemetryLevel::Minimal {
                if matches!(
                    ev.kind,
                    TelemetryEventKind::RuntimePerf | TelemetryEventKind::ErrorReport
                ) {
                    continue;
                }
                ev.full = None;
            } else if let Some(ref mut full) = ev.full {
                sanitize_full_diagnostics(full);
            }

            if !validate_event_payload(&ev, level) {
                continue;
            }
            events.push(ev);
        }
        if events.is_empty() {
            return None;
        }
        let batch = Self {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            level,
            install_hash,
            sent_at_unix_ms,
            app,
            events,
        };
        batch.validate().ok()?;
        Some(batch)
    }

    /// Validate an already-constructed batch against every server Zod contract constraint.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != TELEMETRY_SCHEMA_VERSION {
            return Err("invalid schema_version");
        }
        if self.level == TelemetryLevel::Off {
            return Err("level cannot be off");
        }
        if !is_valid_install_hash(&self.install_hash) {
            return Err("invalid install_hash");
        }
        if !is_valid_unix_ms(self.sent_at_unix_ms) {
            return Err("invalid sent_at_unix_ms");
        }
        if !is_valid_semver(&self.app.version) {
            return Err("invalid app.version");
        }
        if self.app.os_family != "windows" {
            return Err("invalid app.os_family");
        }
        if self.events.is_empty() || self.events.len() > TELEMETRY_MAX_EVENTS_PER_BATCH {
            return Err("invalid events count");
        }
        for ev in &self.events {
            if !is_valid_event_id(&ev.event_id) {
                return Err("invalid event_id");
            }
            if !is_valid_unix_ms(ev.occurred_at_unix_ms) {
                return Err("invalid occurred_at_unix_ms");
            }
            if !validate_event_payload(ev, self.level) {
                return Err("invalid event payload for kind/level");
            }
        }
        Ok(())
    }
}

fn sanitize_full_diagnostics(full: &mut TelemetryFullDiagnosticsV1) {
    if let Some(ref model) = full.gpu_model_bucket
        && !is_valid_gpu_model_bucket(model)
    {
        full.gpu_model_bucket = sanitize_gpu_model_bucket(model);
    }
    if let Some(hz) = full.display_hz_bucket
        && !(TELEMETRY_MIN_DISPLAY_HZ..=TELEMETRY_MAX_DISPLAY_HZ).contains(&hz)
    {
        full.display_hz_bucket = None;
    }
    if let Some(enc) = full.encode_p95_ms_tenths {
        full.encode_p95_ms_tenths = Some(enc.min(TELEMETRY_MAX_ENCODE_P95_TENTHS));
    }
    if let Some(bps) = full.dropped_frame_bps {
        full.dropped_frame_bps = Some(bps.min(TELEMETRY_MAX_DROPPED_BPS));
    }
    if let Some(underruns) = full.audio_underruns {
        full.audio_underruns = Some(underruns.min(TELEMETRY_MAX_AUDIO_UNDERRUNS));
    }
    if let Some(ref code) = full.error_code
        && !is_valid_error_code(code)
    {
        full.error_code = None;
    }
    if let Some(ref site) = full.source_site
        && !is_valid_source_site(site)
    {
        full.source_site = None;
    }
}

fn is_valid_full_diagnostics(full: &TelemetryFullDiagnosticsV1) -> bool {
    if let Some(ref model) = full.gpu_model_bucket
        && !is_valid_gpu_model_bucket(model)
    {
        return false;
    }
    if let Some(hz) = full.display_hz_bucket
        && !(TELEMETRY_MIN_DISPLAY_HZ..=TELEMETRY_MAX_DISPLAY_HZ).contains(&hz)
    {
        return false;
    }
    if let Some(enc) = full.encode_p95_ms_tenths
        && enc > TELEMETRY_MAX_ENCODE_P95_TENTHS
    {
        return false;
    }
    if let Some(bps) = full.dropped_frame_bps
        && bps > TELEMETRY_MAX_DROPPED_BPS
    {
        return false;
    }
    if let Some(underruns) = full.audio_underruns
        && underruns > TELEMETRY_MAX_AUDIO_UNDERRUNS
    {
        return false;
    }
    if let Some(ref code) = full.error_code
        && !is_valid_error_code(code)
    {
        return false;
    }
    if let Some(ref site) = full.source_site
        && !is_valid_source_site(site)
    {
        return false;
    }
    true
}

fn validate_event_payload(ev: &TelemetryEventV1, level: TelemetryLevel) -> bool {
    if level == TelemetryLevel::Minimal {
        if ev.full.is_some()
            || matches!(
                ev.kind,
                TelemetryEventKind::RuntimePerf | TelemetryEventKind::ErrorReport
            )
        {
            return false;
        }
    } else if let Some(ref full) = ev.full
        && !is_valid_full_diagnostics(full)
    {
        return false;
    }

    if let Some(ref s) = ev.session
        && (s.clips_saved > TELEMETRY_MAX_SESSION_COUNT
            || s.clips_trimmed > TELEMETRY_MAX_SESSION_COUNT
            || s.discord_copies > TELEMETRY_MAX_SESSION_COUNT)
    {
        return false;
    }
    if let Some(ref u) = ev.update
        && (!is_valid_semver(&u.from_version) || !is_valid_semver(&u.to_version))
    {
        return false;
    }

    match ev.kind {
        TelemetryEventKind::AppStart => ev.session.is_none() && ev.update.is_none(),
        TelemetryEventKind::SessionSummary => ev.session.is_some() && ev.update.is_none(),
        TelemetryEventKind::UpdateResult => ev.update.is_some() && ev.session.is_none(),
        TelemetryEventKind::RuntimePerf => {
            level == TelemetryLevel::Full
                && ev.full.is_some()
                && ev.session.is_none()
                && ev.update.is_none()
        }
        TelemetryEventKind::ErrorReport => {
            level == TelemetryLevel::Full
                && ev.session.is_none()
                && ev.update.is_none()
                && ev
                    .full
                    .as_ref()
                    .and_then(|f| f.error_code.as_deref())
                    .is_some_and(is_valid_error_code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_from<'a>(pairs: &[(&'a str, &'a str)]) -> impl FnMut(&str) -> Option<String> + 'a {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        move |k: &str| map.get(k).map(|v| (*v).to_string())
    }

    #[test]
    fn env_precedence_respects_do_not_track_and_ci() {
        let r = resolve_effective_telemetry_level(
            TelemetryLevel::Full,
            env_from(&[("DO_NOT_TRACK", "1"), ("WISP_TELEMETRY", "full")]),
        );
        assert_eq!(r.effective, TelemetryLevel::Off);
        assert!(r.lock_reason.is_some());

        let r2 = resolve_effective_telemetry_level(
            TelemetryLevel::Minimal,
            env_from(&[
                ("WISP_TELEMETRY_ENABLED", "false"),
                ("WISP_TELEMETRY", "full"),
            ]),
        );
        assert_eq!(r2.effective, TelemetryLevel::Off);

        let r3 = resolve_effective_telemetry_level(
            TelemetryLevel::Off,
            env_from(&[("WISP_TELEMETRY", "full")]),
        );
        assert_eq!(r3.effective, TelemetryLevel::Full);

        let r4 = resolve_effective_telemetry_level(
            TelemetryLevel::Minimal,
            env_from(&[("GITHUB_ACTIONS", "true")]),
        );
        assert_eq!(r4.effective, TelemetryLevel::Off);

        let r5 = resolve_effective_telemetry_level(TelemetryLevel::Minimal, env_from(&[]));
        assert_eq!(r5.effective, TelemetryLevel::Minimal);
        assert!(r5.lock_reason.is_none());
    }

    #[test]
    fn minimal_batch_strips_full_events_and_off_returns_none() {
        let app = TelemetryAppContextV1 {
            version: "0.1.0".into(),
            track: TelemetryTrack::Nightly,
            install_kind: TelemetryInstallKind::Installed,
            os_family: "windows".into(),
            os_bucket: TelemetryOsBucket::Win1124h2,
            cpu_arch: TelemetryCpuArch::X86_64,
            gpu_vendor: TelemetryGpuVendor::Nvidia,
            encoder_backend: TelemetryEncoderBackend::Nvenc,
            codec: TelemetryCodec::Hevc,
            signed_in: false,
        };
        let events = vec![
            TelemetryEventV1 {
                event_id: "11111111-2222-4333-8444-555555555551".into(),
                kind: TelemetryEventKind::AppStart,
                occurred_at_unix_ms: 1_798_560_000_000,
                session: None,
                update: None,
                full: Some(TelemetryFullDiagnosticsV1 {
                    gpu_model_bucket: Some("RTX 4070".into()),
                    ..Default::default()
                }),
            },
            TelemetryEventV1 {
                event_id: "11111111-2222-4333-8444-555555555552".into(),
                kind: TelemetryEventKind::ErrorReport,
                occurred_at_unix_ms: 1_798_560_000_000,
                session: None,
                update: None,
                full: Some(TelemetryFullDiagnosticsV1 {
                    error_code: Some("NVENC_INIT_FAILED".into()),
                    source_site: Some("replay-encode/src/nvenc.rs:412".into()),
                    ..Default::default()
                }),
            },
        ];

        assert!(
            TelemetryBatchV1::build(
                TelemetryLevel::Off,
                "a".repeat(64),
                1_798_560_000_000,
                app.clone(),
                events.clone()
            )
            .is_none()
        );

        let minimal = TelemetryBatchV1::build(
            TelemetryLevel::Minimal,
            "a".repeat(64),
            1_798_560_000_000,
            app.clone(),
            events.clone(),
        )
        .expect("minimal batch should keep app_start");
        assert_eq!(minimal.events.len(), 1);
        assert_eq!(minimal.events[0].kind, TelemetryEventKind::AppStart);
        assert!(minimal.events[0].full.is_none());

        let full = TelemetryBatchV1::build(
            TelemetryLevel::Full,
            "a".repeat(64),
            1_798_560_000_000,
            app,
            events,
        )
        .expect("full batch should keep both events");
        assert_eq!(full.events.len(), 2);
    }

    #[test]
    fn validators_reject_host_paths_and_invalid_error_codes() {
        assert!(is_valid_error_code("NVENC_INIT_FAILED"));
        assert!(!is_valid_error_code("nvenc_init_failed"));
        assert!(!is_valid_error_code("Failed: C:\\Users\\Alice"));

        assert!(is_valid_source_site("replay-encode/src/nvenc.rs:412"));
        assert!(!is_valid_source_site("C:\\Users\\Alice\\nvenc.rs:412"));
        assert!(!is_valid_source_site("../secret.rs:12"));
    }

    #[test]
    fn build_enforces_zod_contract_parity_on_envelope_and_events() {
        let valid_app = TelemetryAppContextV1 {
            version: "0.1.0-nightly.20261229.13".into(),
            track: TelemetryTrack::Nightly,
            install_kind: TelemetryInstallKind::Installed,
            os_family: "windows".into(),
            os_bucket: TelemetryOsBucket::Win1124h2,
            cpu_arch: TelemetryCpuArch::X86_64,
            gpu_vendor: TelemetryGpuVendor::Nvidia,
            encoder_backend: TelemetryEncoderBackend::Nvenc,
            codec: TelemetryCodec::Hevc,
            signed_in: false,
        };
        let valid_ev = TelemetryEventV1 {
            event_id: "11111111-2222-4333-8444-555555555551".into(),
            kind: TelemetryEventKind::AppStart,
            occurred_at_unix_ms: 1_798_560_000_000,
            session: None,
            update: None,
            full: None,
        };

        // Invalid install hash, timestamp, semver, or os_family rejected
        assert!(
            TelemetryBatchV1::build(
                TelemetryLevel::Minimal,
                "not-a-sha256".into(),
                1_798_560_000_000,
                valid_app.clone(),
                vec![valid_ev.clone()],
            )
            .is_none()
        );
        assert!(
            TelemetryBatchV1::build(
                TelemetryLevel::Minimal,
                "a".repeat(64),
                1234,
                valid_app.clone(),
                vec![valid_ev.clone()],
            )
            .is_none()
        );
        let mut bad_ver_app = valid_app.clone();
        bad_ver_app.version = "v0.1.0".into();
        assert!(
            TelemetryBatchV1::build(
                TelemetryLevel::Minimal,
                "a".repeat(64),
                1_798_560_000_000,
                bad_ver_app,
                vec![valid_ev.clone()],
            )
            .is_none()
        );

        // Missing required payloads for session_summary / update_result / runtime_perf dropped
        let malformed_events = vec![
            TelemetryEventV1 {
                event_id: "11111111-2222-4333-8444-555555555552".into(),
                kind: TelemetryEventKind::SessionSummary,
                occurred_at_unix_ms: 1_798_560_000_000,
                session: None,
                update: None,
                full: None,
            },
            TelemetryEventV1 {
                event_id: "11111111-2222-4333-8444-555555555553".into(),
                kind: TelemetryEventKind::UpdateResult,
                occurred_at_unix_ms: 1_798_560_000_000,
                session: None,
                update: Some(TelemetryUpdatePayloadV1 {
                    outcome: TelemetryUpdateOutcome::Succeeded,
                    from_version: "bad".into(),
                    to_version: "0.1.1".into(),
                }),
                full: None,
            },
            TelemetryEventV1 {
                event_id: "11111111-2222-4333-8444-555555555554".into(),
                kind: TelemetryEventKind::RuntimePerf,
                occurred_at_unix_ms: 1_798_560_000_000,
                session: None,
                update: None,
                full: None,
            },
            TelemetryEventV1 {
                event_id: "short".into(),
                kind: TelemetryEventKind::AppStart,
                occurred_at_unix_ms: 1_798_560_000_000,
                session: None,
                update: None,
                full: None,
            },
        ];
        assert!(
            TelemetryBatchV1::build(
                TelemetryLevel::Full,
                "a".repeat(64),
                1_798_560_000_000,
                valid_app,
                malformed_events,
            )
            .is_none()
        );
    }
}
