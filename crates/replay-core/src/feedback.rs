//! Pure-Rust contracts for Wisp Replay's privacy-first In-App Bug Report & Feedback pipeline.
//!
//! Mirrors `wisp-web/packages/shared/src/feedback-contracts.ts` 1:1 so manually submitted reports
//! pass strict server-side Zod validation on `POST https://api.wispreplay.com/v1/feedback`.
//!
//! # Privacy Guarantees
//! - Strictly manual: never transmitted in the background and never auto-sent after crashes.
//! - Works signed-out with zero account requirement.
//! - Tier 1 (`diagnostics_snapshot`) attaches only the scrubbed `<= 64 KiB` `wisp-scrub-v1`
//!   runtime report; install hash is omitted by default unless explicitly opted in.
//! - Tier 2 (`attachment`) is opt-in and attaches only bounded, redacted logs and scrubbed
//!   `config.toml` — never clips, screenshots, audio stems, usernames, or raw device serials.

use serde::{Deserialize, Serialize};

pub const FEEDBACK_SCHEMA_VERSION: u8 = 1;
pub const FEEDBACK_REDACTION_MARKER: &str = "wisp-scrub-v1";

pub const FEEDBACK_ACTUAL_MIN_CHARS: usize = 8;
pub const FEEDBACK_ACTUAL_MAX_CHARS: usize = 2_000;
pub const FEEDBACK_EXPECTED_MAX_CHARS: usize = 1_500;
pub const FEEDBACK_WORKAROUND_MAX_CHARS: usize = 1_000;
pub const FEEDBACK_CONTACT_MAX_CHARS: usize = 160;
pub const FEEDBACK_ERROR_CODE_MAX_CHARS: usize = 96;
pub const FEEDBACK_SUBSYSTEM_MAX_CHARS: usize = 64;

pub const FEEDBACK_MAX_SNAPSHOT_BYTES: usize = 64 * 1024;
pub const FEEDBACK_MAX_LOG_TAIL_BYTES: usize = 192 * 1024;
pub const FEEDBACK_MAX_CRASH_LOG_BYTES: usize = 64 * 1024;
pub const FEEDBACK_MAX_CONFIG_TOML_BYTES: usize = 64 * 1024;
pub const FEEDBACK_MAX_REQUEST_BYTES: usize = 512 * 1024;

pub const FEEDBACK_MIN_SUBMIT_INTERVAL_SECS: u64 = 15;
pub const FEEDBACK_DEDUPE_WINDOW_SECS: u64 = 300;

/// Structured report kind (T3-style compact schema).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackKind {
    #[default]
    Bug,
    Performance,
    Audio,
    Capture,
    Feature,
    Other,
}

impl FeedbackKind {
    pub const ALL: [Self; 6] = [
        Self::Bug,
        Self::Performance,
        Self::Audio,
        Self::Capture,
        Self::Feature,
        Self::Other,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Performance => "performance",
            Self::Audio => "audio",
            Self::Capture => "capture",
            Self::Feature => "feature",
            Self::Other => "other",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bug => "Bug",
            Self::Performance => "Performance",
            Self::Audio => "Audio",
            Self::Capture => "Capture",
            Self::Feature => "Feature",
            Self::Other => "Other",
        }
    }
}

/// Affected Wisp subsystem category.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackCategory {
    #[default]
    Capture,
    Encoder,
    AudioMixer,
    Triggers,
    ClipExport,
    Updater,
    Ui,
    Other,
}

impl FeedbackCategory {
    pub const ALL: [Self; 8] = [
        Self::Capture,
        Self::Encoder,
        Self::AudioMixer,
        Self::Triggers,
        Self::ClipExport,
        Self::Updater,
        Self::Ui,
        Self::Other,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Capture => "capture",
            Self::Encoder => "encoder",
            Self::AudioMixer => "audio_mixer",
            Self::Triggers => "triggers",
            Self::ClipExport => "clip_export",
            Self::Updater => "updater",
            Self::Ui => "ui",
            Self::Other => "other",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Capture => "Capture",
            Self::Encoder => "Encoder",
            Self::AudioMixer => "Audio mixer",
            Self::Triggers => "Triggers",
            Self::ClipExport => "Clip export",
            Self::Updater => "Updater",
            Self::Ui => "UI",
            Self::Other => "Other",
        }
    }
}

/// How the user opened the bug report dialog (never auto-submitted).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackTriggerSource {
    #[default]
    ManualSettings,
    ManualTray,
    PostCrashBanner,
    EncoderErrorBanner,
    ClipSaveErrorBanner,
}

impl FeedbackTriggerSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManualSettings => "manual_settings",
            Self::ManualTray => "manual_tray",
            Self::PostCrashBanner => "post_crash_banner",
            Self::EncoderErrorBanner => "encoder_error_banner",
            Self::ClipSaveErrorBanner => "clip_save_error_banner",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ManualSettings => "Settings",
            Self::ManualTray => "System tray",
            Self::PostCrashBanner => "Crash recovery prompt",
            Self::EncoderErrorBanner => "Encoder failure prompt",
            Self::ClipSaveErrorBanner => "Clip save error prompt",
        }
    }
}

/// Prefill context attached when launching the dialog from a passive error prompt or tray.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FeedbackDraftContext {
    pub kind: FeedbackKind,
    pub category: FeedbackCategory,
    pub trigger_source: FeedbackTriggerSource,
    pub error_code: Option<String>,
    pub subsystem: Option<String>,
    pub banner_headline: Option<String>,
    pub actual_hint: Option<String>,
}

/// User-edited form state passed from `replay-ui` into `replay-app` to render the live scrubbed
/// JSON preview or execute an explicit one-shot submission.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct FeedbackDraftInput {
    pub kind: FeedbackKind,
    pub category: FeedbackCategory,
    pub trigger_source: FeedbackTriggerSource,
    pub actual: String,
    pub expected: String,
    pub workaround: String,
    pub contact: String,
    pub error_code: Option<String>,
    pub subsystem: Option<String>,
    pub attach_logs_and_config: bool,
    pub include_install_hash: bool,
}

/// Scrubbed system & build metadata summary paired with the full `diagnostics_snapshot`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FeedbackAppMetadataV1 {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    pub track: String,
    pub os_display: String,
    pub os_build: u32,
    pub arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_driver: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_environment: Option<String>,
}

/// Tier-2 opt-in scrubbed attachment bundle (logs + redacted `config.toml`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FeedbackAttachmentBundleV1 {
    pub redaction_marker: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crash_log: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_toml: Option<String>,
}

/// Canonical wire payload for `POST https://api.wispreplay.com/v1/feedback`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FeedbackReportSubmitV1 {
    pub schema_version: u8,
    pub client_report_id: String,
    pub kind: FeedbackKind,
    pub category: FeedbackCategory,
    pub trigger_source: FeedbackTriggerSource,
    pub actual: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workaround: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subsystem: Option<String>,
    pub app: FeedbackAppMetadataV1,
    pub include_install_hash: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_hash: Option<String>,
    pub diagnostics_snapshot: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<FeedbackAttachmentBundleV1>,
}

/// Response returned by `POST /v1/feedback`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FeedbackReportSubmitResponseV1 {
    pub ok: bool,
    pub report_id: String,
    pub reference_code: String,
    pub error_fingerprint: String,
    pub cluster_key: String,
    pub log_bundle_stored: bool,
    #[serde(default)]
    pub log_bundle_expires_at: Option<String>,
    pub received_at: String,
}

/// Exact scrubbed payload preview displayed to the user before clicking "Send bug report".
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FeedbackPreviewSummary {
    pub payload_json: String,
    pub snapshot_bytes: usize,
    pub attachment_bytes: usize,
    pub total_bytes: usize,
    pub cluster_key_preview: String,
    pub redaction_marker: String,
    pub install_hash_included: bool,
    pub has_log_tail: bool,
    pub has_crash_log: bool,
    pub has_config_toml: bool,
}

/// Sanitize a bounded cluster segment (`[a-z0-9._-]`) matching the backend clustering rule.
#[must_use]
pub fn normalize_cluster_segment(raw: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '_' | '-' | '.') {
            out.push(lower);
            prev_sep = false;
        } else if !prev_sep && !out.is_empty() {
            out.push('_');
            prev_sep = true;
        }
        if out.len() >= max_len {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "general".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Sanitize optional `error_code` into `[A-Za-z0-9_.:/-]` up to [`FEEDBACK_ERROR_CODE_MAX_CHARS`].
#[must_use]
pub fn sanitize_error_code(raw: Option<&str>) -> Option<String> {
    let cleaned: String = raw?
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '-'))
        .take(FEEDBACK_ERROR_CODE_MAX_CHARS)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Sanitize optional `subsystem` into lowercase `[a-z0-9_.-]` up to [`FEEDBACK_SUBSYSTEM_MAX_CHARS`].
#[must_use]
pub fn sanitize_subsystem(raw: Option<&str>) -> Option<String> {
    let cleaned: String = raw?
        .trim()
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .take(FEEDBACK_SUBSYSTEM_MAX_CHARS)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Deterministic human-readable cluster key matching `wisp-web/packages/shared/src/feedback-contracts.ts`.
#[must_use]
pub fn build_feedback_cluster_key(
    category: FeedbackCategory,
    kind: FeedbackKind,
    error_code: Option<&str>,
    subsystem: Option<&str>,
    encoder_backend: Option<&str>,
) -> String {
    let cat = category.as_str();
    let code_seg = error_code
        .and_then(|s| sanitize_error_code(Some(s)))
        .map(|s| normalize_cluster_segment(&s, 64))
        .unwrap_or_else(|| kind.as_str().to_string());
    let sub_seg = subsystem
        .and_then(|s| sanitize_subsystem(Some(s)))
        .or_else(|| encoder_backend.and_then(|s| sanitize_subsystem(Some(s))))
        .map(|s| normalize_cluster_segment(&s, 48))
        .unwrap_or_else(|| "general".to_string());
    format!("{cat}::{code_seg}::{sub_seg}")
}

/// Trim and clamp a UTF-8 string to at most `max_chars` Unicode scalar values.
#[must_use]
pub fn clamp_trimmed_chars(raw: &str, max_chars: usize) -> String {
    raw.trim().chars().take(max_chars).collect()
}

/// Validate user-entered bug report fields before submission.
pub fn validate_feedback_draft(input: &FeedbackDraftInput) -> Result<(), String> {
    let actual_len = input.actual.trim().chars().count();
    if actual_len < FEEDBACK_ACTUAL_MIN_CHARS {
        return Err(format!(
            "Describe what happened in at least {FEEDBACK_ACTUAL_MIN_CHARS} characters."
        ));
    }
    if actual_len > FEEDBACK_ACTUAL_MAX_CHARS {
        return Err(format!(
            "Description exceeds {FEEDBACK_ACTUAL_MAX_CHARS} characters."
        ));
    }
    if input.expected.trim().chars().count() > FEEDBACK_EXPECTED_MAX_CHARS {
        return Err(format!(
            "Expected behavior exceeds {FEEDBACK_EXPECTED_MAX_CHARS} characters."
        ));
    }
    if input.workaround.trim().chars().count() > FEEDBACK_WORKAROUND_MAX_CHARS {
        return Err(format!(
            "Workaround exceeds {FEEDBACK_WORKAROUND_MAX_CHARS} characters."
        ));
    }
    if input.contact.trim().chars().count() > FEEDBACK_CONTACT_MAX_CHARS {
        return Err(format!(
            "Contact info exceeds {FEEDBACK_CONTACT_MAX_CHARS} characters."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_key_matches_deterministic_normalization() {
        assert_eq!(
            build_feedback_cluster_key(
                FeedbackCategory::Encoder,
                FeedbackKind::Bug,
                Some("ENCODER_INIT_FAILED"),
                Some("NVENC"),
                Some("nvenc"),
            ),
            "encoder::encoder_init_failed::nvenc"
        );
        assert_eq!(
            build_feedback_cluster_key(
                FeedbackCategory::ClipExport,
                FeedbackKind::Performance,
                None,
                None,
                Some("amf"),
            ),
            "clip_export::performance::amf"
        );
        assert_eq!(
            build_feedback_cluster_key(
                FeedbackCategory::Ui,
                FeedbackKind::Feature,
                None,
                None,
                None,
            ),
            "ui::feature::general"
        );
    }

    #[test]
    fn draft_validation_enforces_bounds() {
        let mut draft = FeedbackDraftInput {
            actual: "short".into(),
            ..Default::default()
        };
        assert!(validate_feedback_draft(&draft).is_err());

        draft.actual = "Encoder initialization failed on RTX 4080 after driver update.".into();
        assert!(validate_feedback_draft(&draft).is_ok());

        draft.contact = "a".repeat(FEEDBACK_CONTACT_MAX_CHARS + 1);
        assert!(validate_feedback_draft(&draft).is_err());
    }
}
