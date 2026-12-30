//! Privacy-first manual In-App Bug Report & Feedback client (`POST /v1/feedback`).
//!
//! # Privacy & Zero-Background Guarantees
//! - **Zero background network traffic**: HTTP requests happen strictly when the user clicks
//!   **Send bug report** inside the in-app dialog. Nothing is ever auto-sent on crash, encoder
//!   error, or clip save failure.
//! - **Works signed-out**: No Wisp account or bearer token is required.
//! - **Two-tier consent**:
//!   1. Tier 1 (`diagnostics_snapshot`, included by default): reuses the exact `<= 64 KiB`
//!      `wisp-scrub-v1` JSON snapshot from [`crate::diagnostics::build_runtime_telemetry_json`].
//!      Install hash is omitted by default unless the user explicitly toggles it on.
//!   2. Tier 2 (`attachment`, opt-in toggle OFF by default): attaches bounded, overlap-scrubbed
//!      log tail (`wisp.log`), optional `crash.log`, and redacted valid `config.toml`.
//! - **Client-side dedupe & rate limit**: prevents accidental double-submission floods while
//!   never queuing or retrying in the background.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use replay_core::{
    APP_VERSION, AppConfig, DEFAULT_WISP_API_URL, EngineStatus, FEEDBACK_ACTUAL_MAX_CHARS,
    FEEDBACK_CONTACT_MAX_CHARS, FEEDBACK_DEDUPE_WINDOW_SECS, FEEDBACK_EXPECTED_MAX_CHARS,
    FEEDBACK_MAX_CONFIG_TOML_BYTES, FEEDBACK_MAX_CRASH_LOG_BYTES, FEEDBACK_MAX_LOG_TAIL_BYTES,
    FEEDBACK_MAX_REQUEST_BYTES, FEEDBACK_MAX_SNAPSHOT_BYTES, FEEDBACK_MIN_SUBMIT_INTERVAL_SECS,
    FEEDBACK_REDACTION_MARKER, FEEDBACK_SCHEMA_VERSION, FEEDBACK_WORKAROUND_MAX_CHARS,
    FeedbackAppMetadataV1, FeedbackAttachmentBundleV1, FeedbackCategory, FeedbackDraftContext,
    FeedbackDraftInput, FeedbackKind, FeedbackPreviewSummary, FeedbackReportSubmitResponseV1,
    FeedbackReportSubmitV1, FeedbackTriggerSource, UpdateTrack, VideoCodec,
    build_feedback_cluster_key, clamp_trimmed_chars, sanitize_error_code, sanitize_subsystem,
    validate_feedback_draft,
};
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::core::PCWSTR;

use crate::diagnostics::{
    self, build_runtime_telemetry_json, build_scrubbed_config_toml_bounded,
    read_scrubbed_file_tail_bounded,
};
use crate::logging::{default_crash_log_path, default_log_file_path, scrub_sensitive_text};
use crate::win32_util::to_wide_z;

const FEEDBACK_HTTP_TIMEOUT_MS: i32 = 15_000;
const FEEDBACK_MAX_RESPONSE_BYTES: usize = 32 * 1024;
const CRASH_PROMPT_MAX_AGE_SECS: u64 = 24 * 60 * 60;
const DISMISSED_CRASH_MARKER_FILE: &str = "feedback_dismissed_crash.txt";
const TELEMETRY_ID_FILENAME: &str = "telemetry.id";

struct WinHttpGuard(*mut std::ffi::c_void);

impl Drop for WinHttpGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Handle obtained from WinHTTP APIs and exclusively owned by this guard.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

#[derive(Default)]
struct RateLimitState {
    last_submit_at: Option<Instant>,
    recent_fingerprints: HashMap<String, Instant>,
}

/// Thread-safe manual feedback client shared by UI callbacks.
pub struct FeedbackClient {
    rate_limit: Mutex<RateLimitState>,
    endpoint_override: Option<String>,
    allow_loopback_http: bool,
    storage_dir: PathBuf,
    log_path: PathBuf,
    crash_log_path: PathBuf,
}

impl Default for FeedbackClient {
    fn default() -> Self {
        Self::new()
    }
}

impl FeedbackClient {
    #[must_use]
    pub fn new() -> Self {
        let storage_dir = default_wisp_local_dir();
        Self {
            rate_limit: Mutex::new(RateLimitState::default()),
            endpoint_override: None,
            allow_loopback_http: false,
            storage_dir,
            log_path: default_log_file_path(),
            crash_log_path: default_crash_log_path(),
        }
    }

    #[cfg(test)]
    fn new_for_test(
        endpoint_override: Option<String>,
        allow_loopback_http: bool,
        storage_dir: PathBuf,
        log_path: PathBuf,
        crash_log_path: PathBuf,
    ) -> Self {
        Self {
            rate_limit: Mutex::new(RateLimitState::default()),
            endpoint_override,
            allow_loopback_http,
            storage_dir,
            log_path,
            crash_log_path,
        }
    }

    /// Build the exact scrubbed payload & human-readable preview JSON displayed in the UI before
    /// the user clicks **Send bug report**. Performs zero network I/O.
    #[must_use]
    pub fn build_preview(
        &self,
        status: &EngineStatus,
        cfg: &AppConfig,
        scenario_id: Option<&str>,
        input: &FeedbackDraftInput,
    ) -> FeedbackPreviewSummary {
        let built = self.assemble_payload(status, cfg, scenario_id, input, true);
        let payload_json =
            serde_json::to_string_pretty(&built.payload).unwrap_or_else(|_| "{}".to_string());
        let total_bytes = serde_json::to_vec(&built.payload)
            .map(|v| v.len())
            .unwrap_or(payload_json.len());
        FeedbackPreviewSummary {
            payload_json,
            snapshot_bytes: built.snapshot_bytes,
            attachment_bytes: built.attachment_bytes,
            total_bytes,
            cluster_key_preview: built.cluster_key,
            redaction_marker: FEEDBACK_REDACTION_MARKER.to_string(),
            install_hash_included: built.payload.install_hash.is_some(),
            has_log_tail: built
                .payload
                .attachment
                .as_ref()
                .and_then(|a| a.log_tail.as_ref())
                .is_some(),
            has_crash_log: built
                .payload
                .attachment
                .as_ref()
                .and_then(|a| a.crash_log.as_ref())
                .is_some(),
            has_config_toml: built
                .payload
                .attachment
                .as_ref()
                .and_then(|a| a.config_toml.as_ref())
                .is_some(),
        }
    }

    /// Validate, enforce client-side cooldown & dedupe, assemble the exact scrubbed payload, and
    /// send one HTTPS `POST /v1/feedback` request synchronously (intended to run on a UI worker).
    pub fn submit_report(
        &self,
        status: &EngineStatus,
        cfg: &AppConfig,
        scenario_id: Option<&str>,
        input: &FeedbackDraftInput,
    ) -> Result<FeedbackReportSubmitResponseV1, String> {
        validate_feedback_draft(input)?;
        let dedupe_key = compute_client_dedupe_key(input);
        self.check_client_rate_limit(&dedupe_key, Instant::now())?;

        let built = self.assemble_payload(status, cfg, scenario_id, input, false);
        let compact_json = serde_json::to_vec(&built.payload)
            .map_err(|e| format!("Failed serializing feedback payload: {e}"))?;
        if compact_json.len() > FEEDBACK_MAX_REQUEST_BYTES {
            return Err(format!(
                "Report payload ({} KiB) exceeds the {} KiB limit. Try disabling log attachment.",
                compact_json.len() / 1024,
                FEEDBACK_MAX_REQUEST_BYTES / 1024
            ));
        }

        let (endpoint, allow_loopback) = self.resolve_endpoint(cfg);
        let response = post_feedback_report(
            &endpoint,
            &compact_json,
            allow_loopback,
            FEEDBACK_HTTP_TIMEOUT_MS,
        )?;
        self.record_successful_submit(dedupe_key, Instant::now());
        info!(
            reference_code = %response.reference_code,
            fingerprint = %response.error_fingerprint,
            log_bundle_stored = response.log_bundle_stored,
            "manual bug report submitted"
        );
        Ok(response)
    }

    /// Passively inspect `crash.log` once on window open to offer a non-intrusive report banner
    /// if a recent crash log exists and has not been dismissed. Never auto-sends anything.
    #[must_use]
    pub fn detect_recent_crash_prompt(&self) -> Option<FeedbackDraftContext> {
        let meta = fs::metadata(&self.crash_log_path).ok()?;
        if meta.len() == 0 {
            return None;
        }
        let modified = meta.modified().ok()?;
        let age = SystemTime::now().duration_since(modified).ok()?;
        if age.as_secs() > CRASH_PROMPT_MAX_AGE_SECS {
            return None;
        }
        let mtime_secs = modified.duration_since(UNIX_EPOCH).ok()?.as_secs();
        if self.last_dismissed_crash_mtime() == Some(mtime_secs) {
            return None;
        }
        Some(FeedbackDraftContext {
            kind: FeedbackKind::Bug,
            category: FeedbackCategory::Other,
            trigger_source: FeedbackTriggerSource::PostCrashBanner,
            error_code: Some("UNHANDLED_CRASH_LOG".to_string()),
            subsystem: Some("daemon".to_string()),
            banner_headline: Some(
                "Wisp recovered from a recent crash. Share a scrubbed bug report if you want help investigating."
                    .to_string(),
            ),
            actual_hint: Some("Wisp crashed unexpectedly during my previous session.".to_string()),
        })
    }

    /// Persist dismissal of the current `crash.log` timestamp so the passive banner stays silent.
    pub fn dismiss_recent_crash_prompt(&self) {
        let Ok(meta) = fs::metadata(&self.crash_log_path) else {
            return;
        };
        let Ok(modified) = meta.modified() else {
            return;
        };
        let Ok(secs) = modified.duration_since(UNIX_EPOCH).map(|d| d.as_secs()) else {
            return;
        };
        let marker = self.storage_dir.join(DISMISSED_CRASH_MARKER_FILE);
        if fs::create_dir_all(&self.storage_dir).is_ok() {
            let _ = fs::write(marker, secs.to_string());
        }
    }

    fn last_dismissed_crash_mtime(&self) -> Option<u64> {
        let marker = self.storage_dir.join(DISMISSED_CRASH_MARKER_FILE);
        fs::read_to_string(marker).ok()?.trim().parse::<u64>().ok()
    }

    fn check_client_rate_limit(&self, dedupe_key: &str, now: Instant) -> Result<(), String> {
        let mut guard = self
            .rate_limit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.recent_fingerprints.retain(|_, ts| {
            now.saturating_duration_since(*ts) < Duration::from_secs(FEEDBACK_DEDUPE_WINDOW_SECS)
        });
        if let Some(last) = guard.last_submit_at {
            let elapsed = now.saturating_duration_since(last).as_secs();
            if elapsed < FEEDBACK_MIN_SUBMIT_INTERVAL_SECS {
                let wait = FEEDBACK_MIN_SUBMIT_INTERVAL_SECS - elapsed;
                return Err(format!(
                    "Please wait {wait}s before sending another bug report."
                ));
            }
        }
        if guard.recent_fingerprints.contains_key(dedupe_key) {
            return Err(
                "An identical report was already sent in the last 5 minutes. Edit your description if you have new details."
                    .to_string(),
            );
        }
        Ok(())
    }

    fn record_successful_submit(&self, dedupe_key: String, now: Instant) {
        let mut guard = self
            .rate_limit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.last_submit_at = Some(now);
        guard.recent_fingerprints.insert(dedupe_key, now);
    }

    fn resolve_endpoint(&self, cfg: &AppConfig) -> (String, bool) {
        if let Some(ref custom) = self.endpoint_override {
            return (custom.clone(), self.allow_loopback_http);
        }
        if let Ok(explicit) = std::env::var("WISP_FEEDBACK_ENDPOINT") {
            let trimmed = explicit.trim();
            if !trimmed.is_empty() {
                let allow_loop = is_loopback_http_url(trimmed);
                return (trimmed.to_string(), allow_loop);
            }
        }
        let base = std::env::var("WISP_API_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                cfg.auth_api_url
                    .as_deref()
                    .map(|s| s.trim().trim_end_matches('/').to_string())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| DEFAULT_WISP_API_URL.trim_end_matches('/').to_string());
        let endpoint = if base.ends_with("/feedback") {
            base
        } else {
            format!("{base}/feedback")
        };
        let allow_loop = is_loopback_http_url(&endpoint);
        (endpoint, allow_loop)
    }

    fn assemble_payload(
        &self,
        status: &EngineStatus,
        cfg: &AppConfig,
        scenario_id: Option<&str>,
        input: &FeedbackDraftInput,
        is_preview: bool,
    ) -> AssembledFeedback {
        // Tier 1: reuse exact `wisp-scrub-v1` <= 64 KiB runtime diagnostics snapshot.
        let snapshot_str = build_runtime_telemetry_json(status, cfg, scenario_id);
        let snapshot_bytes = snapshot_str.len().min(FEEDBACK_MAX_SNAPSHOT_BYTES);
        let snapshot_value: serde_json::Value =
            serde_json::from_str(&snapshot_str).unwrap_or_else(|_| {
                serde_json::json!({
                    "schema_version": diagnostics::RUNTIME_TELEMETRY_SCHEMA_VERSION,
                    "redaction_marker": FEEDBACK_REDACTION_MARKER,
                    "truncated": true
                })
            });

        let app_meta = extract_app_metadata(&snapshot_value, status, cfg);

        // Tier 2 (opt-in): scrubbed log tail + optional crash.log + redacted valid config.toml.
        let attachment = if input.attach_logs_and_config {
            let log_tail =
                read_scrubbed_file_tail_bounded(&self.log_path, FEEDBACK_MAX_LOG_TAIL_BYTES);
            let crash_log =
                read_scrubbed_file_tail_bounded(&self.crash_log_path, FEEDBACK_MAX_CRASH_LOG_BYTES);
            let config_toml = {
                let text = build_scrubbed_config_toml_bounded(cfg, FEEDBACK_MAX_CONFIG_TOML_BYTES);
                if text.trim().is_empty() {
                    None
                } else {
                    Some(text)
                }
            };
            Some(FeedbackAttachmentBundleV1 {
                redaction_marker: FEEDBACK_REDACTION_MARKER.to_string(),
                log_tail,
                crash_log,
                config_toml,
            })
        } else {
            None
        };

        let attachment_bytes = attachment
            .as_ref()
            .map(|a| {
                a.log_tail.as_ref().map_or(0, String::len)
                    + a.crash_log.as_ref().map_or(0, String::len)
                    + a.config_toml.as_ref().map_or(0, String::len)
            })
            .unwrap_or(0);

        // Install hash is strictly omitted by default; included only when explicitly opted in.
        let install_hash = if input.include_install_hash {
            read_existing_install_hash(&self.storage_dir)
        } else {
            None
        };

        let actual = clamp_trimmed_chars(
            &scrub_sensitive_text(&input.actual),
            FEEDBACK_ACTUAL_MAX_CHARS,
        );
        let expected = non_empty_clamped(
            &scrub_sensitive_text(&input.expected),
            FEEDBACK_EXPECTED_MAX_CHARS,
        );
        let workaround = non_empty_clamped(
            &scrub_sensitive_text(&input.workaround),
            FEEDBACK_WORKAROUND_MAX_CHARS,
        );
        let contact = non_empty_clamped(&input.contact, FEEDBACK_CONTACT_MAX_CHARS);

        let error_code = sanitize_error_code(input.error_code.as_deref());
        let subsystem = sanitize_subsystem(input.subsystem.as_deref());
        let cluster_key = build_feedback_cluster_key(
            input.category,
            input.kind,
            error_code.as_deref(),
            subsystem.as_deref(),
            app_meta.encoder_backend.as_deref(),
        );

        let client_report_id = if is_preview {
            "00000000-0000-4000-8000-000000000000".to_string()
        } else {
            random_uuid_v4()
        };

        let payload = FeedbackReportSubmitV1 {
            schema_version: FEEDBACK_SCHEMA_VERSION,
            client_report_id,
            kind: input.kind,
            category: input.category,
            trigger_source: input.trigger_source,
            actual,
            expected,
            workaround,
            contact,
            error_code,
            subsystem,
            app: app_meta,
            include_install_hash: install_hash.is_some(),
            install_hash,
            diagnostics_snapshot: snapshot_value,
            attachment,
        };

        AssembledFeedback {
            payload,
            snapshot_bytes,
            attachment_bytes,
            cluster_key,
        }
    }
}

struct AssembledFeedback {
    payload: FeedbackReportSubmitV1,
    snapshot_bytes: usize,
    attachment_bytes: usize,
    cluster_key: String,
}

fn non_empty_clamped(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned = clamp_trimmed_chars(raw, max_chars);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn extract_app_metadata(
    snapshot: &serde_json::Value,
    status: &EngineStatus,
    cfg: &AppConfig,
) -> FeedbackAppMetadataV1 {
    let version = snapshot
        .pointer("/build/version")
        .and_then(|v| v.as_str())
        .unwrap_or(APP_VERSION)
        .to_string();
    let git_sha = snapshot
        .pointer("/build/git_sha")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let track = match cfg.update_track {
        UpdateTrack::Stable => "stable",
        UpdateTrack::Nightly => "nightly",
    }
    .to_string();

    let os_product = snapshot
        .pointer("/os/product_name")
        .and_then(|v| v.as_str())
        .unwrap_or("Windows");
    let os_display_ver = snapshot
        .pointer("/os/display_version")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let os_build = snapshot
        .pointer("/os/build")
        .and_then(|v| v.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    let os_ubr = snapshot
        .pointer("/os/ubr")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let os_display = if os_display_ver.is_empty() {
        format!("{os_product} ({os_build}.{os_ubr})")
    } else {
        format!("{os_product} {os_display_ver} ({os_build}.{os_ubr})")
    };
    let arch = snapshot
        .pointer("/build/arch")
        .and_then(|v| v.as_str())
        .unwrap_or(std::env::consts::ARCH)
        .to_string();

    let primary_gpu = snapshot
        .pointer("/hardware/gpus/0")
        .and_then(|v| v.as_object());
    let gpu_name = primary_gpu
        .and_then(|g| g.get("name"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let gpu_driver = primary_gpu
        .and_then(|g| g.get("driver_version"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let encoder_backend = classify_feedback_encoder_backend(
        &status.runtime_telemetry.backend.encoder_backend,
        &status.encoder_name,
        gpu_name.as_deref(),
    );

    let video_codec = Some(
        match cfg.replay.codec {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
        }
        .to_string(),
    );

    let host_environment = snapshot
        .pointer("/host_environment")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    FeedbackAppMetadataV1 {
        version,
        git_sha,
        track,
        os_display,
        os_build,
        arch,
        gpu_name,
        gpu_driver,
        encoder_backend,
        video_codec,
        host_environment,
    }
}

fn classify_feedback_encoder_backend(
    backend_label: &str,
    encoder_name: &str,
    gpu_name: Option<&str>,
) -> Option<String> {
    if backend_label.trim().is_empty() && encoder_name.trim().is_empty() {
        return None;
    }
    let backend = backend_label.to_ascii_lowercase();
    let enc = encoder_name.to_ascii_lowercase();
    let gpu = gpu_name.unwrap_or("").to_ascii_lowercase();
    let matched = if backend.contains("nvenc")
        || backend.contains("nvidia")
        || enc.contains("nvenc")
        || enc.contains("nvidia")
    {
        "nvenc"
    } else if backend.contains("amf")
        || backend.contains("amd")
        || enc.contains("amf")
        || enc.contains("amd")
        || enc.contains("radeon")
    {
        "amf"
    } else if backend.contains("qsv")
        || backend.contains("intel")
        || enc.contains("qsv")
        || enc.contains("intel")
        || enc.contains("quick sync")
    {
        "qsv"
    } else if backend.contains("software")
        || backend.contains("openh264")
        || enc.contains("software")
        || enc.contains("openh264")
    {
        "software"
    } else if backend.contains("media_foundation") {
        if gpu.contains("amd") || gpu.contains("radeon") {
            "amf"
        } else if gpu.contains("intel") {
            "qsv"
        } else if gpu.contains("nvidia") || gpu.contains("geforce") {
            "nvenc"
        } else {
            "unknown"
        }
    } else {
        "unknown"
    };
    Some(matched.to_string())
}

fn default_wisp_local_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Wisp")
}

/// Reads an existing local `telemetry.id` hash ONLY if the user explicitly checks
/// "Include anonymized install hash". Never creates a new ID file when telemetry is Off.
fn read_existing_install_hash(storage_dir: &Path) -> Option<String> {
    let path = storage_dir.join(TELEMETRY_ID_FILENAME);
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.len() < 16 || trimmed.len() > 64 {
        return None;
    }
    Some(sha256_hex(trimmed))
}

fn compute_client_dedupe_key(input: &FeedbackDraftInput) -> String {
    let raw = format!(
        "{}|{}|{}|{}",
        input.kind.as_str(),
        input.category.as_str(),
        input.error_code.as_deref().unwrap_or(""),
        input.actual.trim().to_ascii_lowercase()
    );
    sha256_hex(&raw)
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn random_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    // SAFETY: Standard Win32 CSPRNG fill into stack buffer.
    let status = unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.is_err() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for (idx, b) in bytes.iter_mut().enumerate() {
            *b = ((now >> ((idx % 16) * 4)) & 0xFF) as u8;
        }
    }
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn is_loopback_http_url(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:")
}

fn parse_endpoint_url(
    url: &str,
    allow_loopback_http: bool,
) -> Result<(bool, String, u16, String), String> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if allow_loopback_http && let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("Feedback endpoint must use HTTPS.".into());
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| "Invalid feedback endpoint port.".to_string())?,
        ),
        None => (authority.to_string(), if https { 443 } else { 80 }),
    };

    if !https && host != "127.0.0.1" && host != "localhost" {
        return Err("Plain HTTP feedback is only allowed for loopback tests.".into());
    }
    Ok((https, host, port, path.to_string()))
}

fn gzip_bytes(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
    encoder
        .write_all(raw)
        .map_err(|e| format!("Failed compressing feedback payload: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("Failed finalizing compressed payload: {e}"))
}

fn post_feedback_report(
    url: &str,
    compact_json: &[u8],
    allow_loopback_http: bool,
    timeout_ms: i32,
) -> Result<FeedbackReportSubmitResponseV1, String> {
    let (https, host, port, path) = parse_endpoint_url(url, allow_loopback_http)?;
    let body = gzip_bytes(compact_json)?;

    let is_loopback = host == "127.0.0.1" || host == "localhost";
    let access_type = if is_loopback {
        WINHTTP_ACCESS_TYPE_NO_PROXY
    } else {
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
    };

    let ua = to_wide_z(&format!("Wisp-Replay/{APP_VERSION}"));
    // SAFETY: Standard WinHTTP session initialization.
    let session = WinHttpGuard(unsafe {
        WinHttpOpen(
            PCWSTR(ua.as_ptr()),
            access_type,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err("Could not initialize Windows HTTPS client.".into());
    }
    // SAFETY: Valid WinHTTP session handle.
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
    }

    let host_w = to_wide_z(&host);
    // SAFETY: Valid session handle and NUL-terminated host.
    let conn = WinHttpGuard(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0) });
    if conn.0.is_null() {
        return Err("Could not connect to api.wispreplay.com.".into());
    }

    let verb_w = to_wide_z("POST");
    let path_w = to_wide_z(&path);
    let flags = if https {
        WINHTTP_FLAG_SECURE
    } else {
        WINHTTP_OPEN_REQUEST_FLAGS(0)
    };
    // SAFETY: Valid connection handle and NUL-terminated verb/path.
    let req = WinHttpGuard(unsafe {
        WinHttpOpenRequest(
            conn.0,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    });
    if req.0.is_null() {
        return Err("Could not create HTTPS bug report request.".into());
    }

    let no_redirects: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
    // SAFETY: Disabling redirects on valid request handle.
    unsafe {
        let _ = WinHttpSetOption(
            Some(req.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&no_redirects.to_ne_bytes()),
        );
    }

    let headers = to_wide_z(
        "Content-Type: application/json\r\nContent-Encoding: gzip\r\nAccept: application/json\r\n",
    );
    let body_len =
        u32::try_from(body.len()).map_err(|_| "Feedback payload is too large.".to_string())?;
    // SAFETY: Valid request handle, UTF-16 headers without trailing NUL, and valid body slice.
    let sent = unsafe {
        WinHttpSendRequest(
            req.0,
            Some(&headers[..headers.len().saturating_sub(1)]),
            Some(body.as_ptr().cast()),
            body_len,
            body_len,
            0,
        )
    };
    if sent.is_err() {
        return Err(
            "Could not reach api.wispreplay.com. Check your internet connection and retry.".into(),
        );
    }

    // SAFETY: Valid request handle after send.
    if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err() {
        return Err("Timed out waiting for api.wispreplay.com response.".into());
    }

    let mut status_code: u32 = 0;
    let mut status_len = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    // SAFETY: Querying numeric HTTP status code into u32.
    if unsafe {
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast()),
            &mut status_len,
            std::ptr::null_mut(),
        )
    }
    .is_err()
    {
        return Err("Failed reading server HTTP status code.".into());
    }

    // Read bounded JSON response body.
    let mut resp_bytes = Vec::new();
    loop {
        let mut avail: u32 = 0;
        // SAFETY: Valid response handle.
        if unsafe { WinHttpQueryDataAvailable(req.0, &mut avail) }.is_err() || avail == 0 {
            break;
        }
        let remaining = FEEDBACK_MAX_RESPONSE_BYTES.saturating_sub(resp_bytes.len());
        if remaining == 0 {
            break;
        }
        let to_read = (avail as usize).min(remaining).min(8192);
        let mut chunk = vec![0u8; to_read];
        let mut read_len: u32 = 0;
        // SAFETY: Valid response handle and mutable buffer of length `to_read`.
        if unsafe {
            WinHttpReadData(
                req.0,
                chunk.as_mut_ptr().cast(),
                u32::try_from(to_read).unwrap_or(8192),
                &mut read_len,
            )
        }
        .is_err()
            || read_len == 0
        {
            break;
        }
        resp_bytes.extend_from_slice(&chunk[..read_len as usize]);
    }

    if (200..300).contains(&status_code) {
        serde_json::from_slice::<FeedbackReportSubmitResponseV1>(&resp_bytes).map_err(|e| {
            warn!(error = %e, "failed parsing feedback response body");
            "Bug report was received, but the server response format was unexpected.".to_string()
        })
    } else {
        let server_msg = serde_json::from_slice::<serde_json::Value>(&resp_bytes)
            .ok()
            .and_then(|v| {
                v.pointer("/error/message")
                    .or_else(|| v.get("message"))
                    .and_then(|m| m.as_str())
                    .map(ToString::to_string)
            });
        match (status_code, server_msg) {
            (429, Some(msg)) => Err(format!("Rate limited: {msg}")),
            (429, None) => {
                Err("Too many reports sent recently. Please retry in a few minutes.".into())
            }
            (_, Some(msg)) => Err(format!("Server error ({status_code}): {msg}")),
            (_, None) => Err(format!("Server returned HTTP {status_code}.")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read;
    use std::net::TcpListener;
    use std::thread;

    fn make_temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wisp-feedback-test-{name}-{}", random_uuid_v4()));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn preview_omits_install_hash_and_logs_by_default_and_scrubs_secrets() {
        let dir = make_temp_dir("preview");
        let log_path = dir.join("wisp.log");
        let crash_path = dir.join("crash.log");
        fs::write(
            &log_path,
            "2026-12-30 INFO user=C:\\Users\\Alice\\Videos\\secret.mp4 Authorization: Bearer tok_secret_123456\n",
        )
        .unwrap();
        fs::write(
            dir.join(TELEMETRY_ID_FILENAME),
            "01234567-89ab-4cde-8f01-23456789abcd",
        )
        .unwrap();

        let client = FeedbackClient::new_for_test(None, false, dir.clone(), log_path, crash_path);
        let status = EngineStatus::default();
        let cfg = AppConfig::default();

        // Tier 1 only (defaults)
        let draft = FeedbackDraftInput {
            kind: FeedbackKind::Bug,
            category: FeedbackCategory::Encoder,
            trigger_source: FeedbackTriggerSource::ManualSettings,
            actual: "NVENC failed after opening C:\\Users\\Alice\\clips\\test.mp4".into(),
            expected: "Replay starts normally".into(),
            attach_logs_and_config: false,
            include_install_hash: false,
            error_code: Some("ENCODER_INIT_FAILED".into()),
            subsystem: Some("nvenc".into()),
            ..Default::default()
        };

        let preview = client.build_preview(&status, &cfg, None, &draft);
        assert!(preview.snapshot_bytes <= FEEDBACK_MAX_SNAPSHOT_BYTES);
        assert_eq!(preview.attachment_bytes, 0);
        assert!(!preview.install_hash_included);
        assert!(!preview.has_log_tail);
        assert!(!preview.has_config_toml);
        assert_eq!(preview.redaction_marker, FEEDBACK_REDACTION_MARKER);
        assert!(!preview.payload_json.contains("Alice"));
        assert!(!preview.payload_json.contains("tok_secret_123456"));

        // Tier 2 opt-in
        let mut opt_in = draft.clone();
        opt_in.attach_logs_and_config = true;
        opt_in.include_install_hash = true;
        let preview2 = client.build_preview(&status, &cfg, None, &opt_in);
        assert!(preview2.install_hash_included);
        assert!(preview2.has_log_tail);
        assert!(preview2.has_config_toml);
        assert!(preview2.attachment_bytes > 0);
        assert!(!preview2.payload_json.contains("Alice"));
        assert!(!preview2.payload_json.contains("tok_secret_123456"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn client_side_rate_limit_and_dedupe_block_duplicate_bursts() {
        let dir = make_temp_dir("ratelimit");
        let client = FeedbackClient::new_for_test(
            None,
            false,
            dir.clone(),
            dir.join("wisp.log"),
            dir.join("crash.log"),
        );
        let draft = FeedbackDraftInput {
            actual: "Clip export hung at 99 percent on HEVC.".into(),
            ..Default::default()
        };
        let key = compute_client_dedupe_key(&draft);
        let t0 = Instant::now();
        assert!(client.check_client_rate_limit(&key, t0).is_ok());
        client.record_successful_submit(key.clone(), t0);

        // Cooldown within 15s blocks any report
        assert!(
            client
                .check_client_rate_limit("different-key", t0 + Duration::from_secs(5))
                .is_err()
        );
        // After 20s, a different report is allowed, but identical key stays blocked for 5 min
        assert!(
            client
                .check_client_rate_limit("different-key", t0 + Duration::from_secs(20))
                .is_ok()
        );
        assert!(
            client
                .check_client_rate_limit(&key, t0 + Duration::from_secs(20))
                .is_err()
        );
        // After 5m+, identical key is allowed again
        assert!(
            client
                .check_client_rate_limit(
                    &key,
                    t0 + Duration::from_secs(FEEDBACK_DEDUPE_WINDOW_SECS + 1)
                )
                .is_ok()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn submit_posts_gzipped_json_and_parses_response_over_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end;
            let content_len;
            loop {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos + 4;
                    let header_str = String::from_utf8_lossy(&raw[..header_end]);
                    content_len = header_str
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("content-length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    break;
                }
            }
            while raw.len() < header_end + content_len {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let gz_body = &raw[header_end..header_end + content_len];
            let mut decoded = String::new();
            GzDecoder::new(gz_body)
                .read_to_string(&mut decoded)
                .unwrap();
            let parsed: FeedbackReportSubmitV1 = serde_json::from_str(&decoded).unwrap();
            assert_eq!(parsed.schema_version, FEEDBACK_SCHEMA_VERSION);
            assert_eq!(parsed.category, FeedbackCategory::Encoder);
            assert!(!parsed.include_install_hash);
            assert!(parsed.install_hash.is_none());

            let resp_body = serde_json::json!({
                "ok": true,
                "report_id": "11111111-2222-4333-8444-555555555555",
                "reference_code": "WISP-9A4C2E",
                "error_fingerprint": "fp_deadbeef1234",
                "cluster_key": "encoder::encoder_init_failed::nvenc",
                "log_bundle_stored": false,
                "log_bundle_expires_at": null,
                "received_at": "2026-12-30T11:30:00.000Z"
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let dir = make_temp_dir("loopback");
        let client = FeedbackClient::new_for_test(
            Some(format!("http://127.0.0.1:{}/v1/feedback", addr.port())),
            true,
            dir.clone(),
            dir.join("wisp.log"),
            dir.join("crash.log"),
        );
        let status = EngineStatus::default();
        let cfg = AppConfig::default();
        let draft = FeedbackDraftInput {
            kind: FeedbackKind::Bug,
            category: FeedbackCategory::Encoder,
            trigger_source: FeedbackTriggerSource::EncoderErrorBanner,
            actual: "NVENC initialization returned invalid parameter after driver install.".into(),
            expected: "Instant replay initializes smoothly.".into(),
            error_code: Some("ENCODER_INIT_FAILED".into()),
            subsystem: Some("nvenc".into()),
            ..Default::default()
        };

        let result = client.submit_report(&status, &cfg, None, &draft).unwrap();
        assert!(result.ok);
        assert_eq!(result.reference_code, "WISP-9A4C2E");
        assert_eq!(result.error_fingerprint, "fp_deadbeef1234");
        assert!(!result.log_bundle_stored);

        server.join().unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn classifies_amd_and_intel_mft_encoder_backends_accurately() {
        assert_eq!(
            classify_feedback_encoder_backend(
                "media_foundation_mft",
                "AMDh264Encoder",
                Some("AMD Radeon(TM) Graphics"),
            )
            .as_deref(),
            Some("amf")
        );
        assert_eq!(
            classify_feedback_encoder_backend(
                "media_foundation_mft",
                "Intel Quick Sync Video H.264 Encoder MFT",
                Some("Intel(R) Iris(R) Xe Graphics"),
            )
            .as_deref(),
            Some("qsv")
        );
        assert_eq!(
            classify_feedback_encoder_backend(
                "media_foundation_mft",
                "NVIDIA H.264 Encoder MFT",
                Some("NVIDIA GeForce RTX 3090"),
            )
            .as_deref(),
            Some("nvenc")
        );
        assert_eq!(
            classify_feedback_encoder_backend(
                "direct_nvenc",
                "Direct NVENC H.264 (Zero-Copy BGRA)",
                Some("NVIDIA GeForce RTX 3090"),
            )
            .as_deref(),
            Some("nvenc")
        );
        assert_eq!(classify_feedback_encoder_backend("", "", None), None);
    }
}
