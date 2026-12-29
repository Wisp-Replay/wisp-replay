//! Open-source in-app updater for Wisp Replay (`Wisp-Replay/wisp-replay` GitHub Releases).
//!
//! Supports two public tracks with zero account or login wall:
//! - **Stable**: Public non-prerelease GitHub Releases (`Wisp-Replay/wisp-replay`).
//! - **Nightly**: Public GitHub Releases including Nightly pre-releases (`vX.Y.Z-nightly.YYYYMMDD.N`
//!   and legacy `vX.Y.Z-beta.N`), excluding maintainer-only `-preview.` branch builds.
//!
//! # In-Place Atomic Updates (Zero Setup `.exe` Required)
//! Both Installed (`.wisp-install.json` / legacy Inno) and Portable installations update directly
//! in place from the verified `Wisp-v<version>-win64.zip` package via `wisp-maintenance.exe
//! --handoff-pipe` with atomic staging, rollback protection, and clean daemon relaunch.
//!
//! # Security Invariants
//! - Only trusts HTTPS downloads from `github.com/Wisp-Replay/wisp-replay/releases/download/...`
//!   and GitHub's signed CDN redirects (`objects.githubusercontent.com`,
//!   `release-assets.githubusercontent.com`), validating every redirect hop explicitly.
//! - Verifies downloaded update packages in constant time against `SHA256SUMS.txt` (deleting
//!   `.part` immediately on any mismatch), then re-verifies the pinned ZIP bytes, CRC-32,
//!   allowlisted filenames, and PE32+ x64 headers of both `wisp.exe` and `wisp-maintenance.exe`.
//! - Coordinates cleanly with `wisp-maintenance` and [`ChildWindowGate`] so updates never
//!   interrupt active recordings (holding safely in `ReadyToRestart` instead) or race
//!   `--app-window` spawns.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use replay_core::{
    APP_VERSION, AppConfig, AvailableUpdateInfo, DEFAULT_WISP_RELEASES_URL, DEFAULT_WISP_WEB_URL,
    EngineHandle, InstallKind, MaintenanceShutdownResponse, ReleaseSummaryEntry, UpdateTrack,
    UpdaterPhase, UpdaterStatusSnapshot, constant_time_eq,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION,
    WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::core::PCWSTR;
use wisp_install_common::archive::extract_verified_zip_bytes;
use wisp_install_common::attestation::{
    ReleasePinPolicy, is_valid_utc_iso8601, pinned_release_attestation_policy,
};
use wisp_install_common::identity::{
    INSTALL_RECEIPT_FILENAME, LAST_UPDATE_RESULT_FILENAME, MAINTENANCE_EXE_NAME, PRIMARY_EXE_NAME,
};
use wisp_install_common::maintenance::{
    GoDeliveryError, MaintenancePipeSession, current_process_identity,
    enforce_per_user_elevation_policy, process_matches_exe, verify_authenticode_signature,
};
use wisp_install_common::manifest::{
    MAX_RELEASE_ARCHIVE_BYTES, is_lower_sha256_hex, sha256_hex_file, trusted_release_policy,
    validate_pe_x64_bytes, validate_release_version, verify_bytes_sha256,
};
use wisp_install_common::paths::{
    NtfsObjectId, PinnedReadFileGuard, TxDirLease, TxRegistryLock, create_private_dir,
    generate_random_u64, generate_tx_id, maintenance_root_dir, query_ntfs_object_id,
    read_private_file_verified, updates_root_dir, validate_install_dir_path,
    write_file_atomic_same_volume,
};
use wisp_install_common::receipt::{InstallClassification, classify_install_dir};
use wisp_install_common::recovery::cleanup_staging_lifecycle;
use wisp_install_common::transaction::{
    MaintenanceOp, MaintenancePlan, MaintenanceResult, remove_file_if_exists_with_retry,
};

const GITHUB_RELEASES_API_HOST: &str = "api.github.com";
const GITHUB_RELEASES_API_PATH: &str = "/repos/Wisp-Replay/wisp-replay/releases?per_page=20";
const CHECK_STARTUP_DELAY: Duration = Duration::from_secs(15);
const CHECK_PERIOD: Duration = Duration::from_secs(6 * 3600);
const UPDATER_STOP_JOIN_DEADLINE: Duration = Duration::from_secs(4);
const MAX_REDIRECTS: usize = 4;
const MAX_CHECKSUMS_BYTES: usize = 256 * 1024;
const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;

/// Serializes `--app-window` spawning and PID tracking against 2-phase maintenance shutdown.
#[derive(Default)]
pub struct ChildWindowGate {
    locked: bool,
    committed: bool,
    locked_until: Option<Instant>,
    pids: Vec<u32>,
}

impl ChildWindowGate {
    pub fn try_spawn_app_window(
        &mut self,
        exe: &Path,
        tab: &str,
    ) -> Result<Option<u32>, std::io::Error> {
        if self.locked
            && !self.committed
            && self.locked_until.is_some_and(|exp| Instant::now() >= exp)
        {
            self.locked = false;
            self.locked_until = None;
        }
        if self.locked {
            return Ok(None);
        }
        let child = Command::new(exe)
            .args(["--app-window", "--tab", tab])
            .spawn()?;
        let pid = child.id();
        self.pids.retain(|&p| process_matches_exe(p, exe));
        self.pids.push(pid);
        Ok(Some(pid))
    }

    pub fn lock_and_collect_live(&mut self, exe: &Path) -> Vec<u32> {
        self.locked = true;
        self.committed = false;
        self.locked_until = Some(Instant::now() + replay_core::MAINTENANCE_PREPARE_LEASE_TTL);
        self.pids.retain(|&p| process_matches_exe(p, exe));
        self.pids.clone()
    }

    pub fn commit(&mut self) {
        self.locked = true;
        self.committed = true;
        self.locked_until = None;
    }

    pub fn refresh_commit_grace(&mut self) {
        self.locked = true;
        self.committed = false;
        self.locked_until = Some(Instant::now() + replay_core::MAINTENANCE_PREPARE_LEASE_TTL);
    }

    pub fn unlock(&mut self) {
        self.locked = false;
        self.committed = false;
        self.locked_until = None;
    }
}

struct WinHttpHandle(*mut std::ffi::c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Handle returned by WinHttpOpen / WinHttpConnect / WinHttpOpenRequest.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn replace_file_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    let src_w = to_wide_null(&src.to_string_lossy());
    let dst_w = to_wide_null(&dst.to_string_lossy());
    // SAFETY: NUL-terminated UTF-16 paths on same volume inside private transaction directory.
    unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| format!("Failed atomically publishing update archive: {e}"))
}

fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".wisp-write-probe-{}.tmp", generate_tx_id()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn update_package_filename(version: &str) -> String {
    format!("Wisp-v{version}-win64.zip")
}

/// Detect whether the running `wisp.exe` was installed via `Wisp-Setup` or extracted portable.
#[must_use]
pub fn detect_install_kind() -> InstallKind {
    let Ok(exe) = std::env::current_exe() else {
        return InstallKind::Portable;
    };
    let Some(dir) = exe.parent() else {
        return InstallKind::Portable;
    };
    if dir.join(INSTALL_RECEIPT_FILENAME).is_file() || dir.join("unins000.exe").is_file() {
        InstallKind::Installed
    } else {
        InstallKind::Portable
    }
}

#[cfg_attr(not(test), allow(dead_code))]
#[must_use]
pub(crate) fn expected_installer_url(version: &str) -> String {
    format!(
        "https://github.com/Wisp-Replay/wisp-replay/releases/download/v{version}/Wisp-Setup-v{version}-win64.exe"
    )
}

#[must_use]
pub(crate) fn expected_portable_url(version: &str) -> String {
    format!(
        "https://github.com/Wisp-Replay/wisp-replay/releases/download/v{version}/Wisp-v{version}-win64.zip"
    )
}

#[must_use]
pub(crate) fn expected_checksums_url(version: &str) -> String {
    format!(
        "https://github.com/Wisp-Replay/wisp-replay/releases/download/v{version}/SHA256SUMS.txt"
    )
}

/// Verify an initial or redirected release asset URL points strictly to `Wisp-Replay/wisp-replay`
/// or GitHub's official release asset CDN hosts.
#[must_use]
pub(crate) fn is_trusted_release_asset_url(url: &str) -> bool {
    let Some((host, path)) = parse_https_url(url) else {
        return false;
    };
    match host.as_str() {
        "github.com" => {
            path.starts_with("/Wisp-Replay/wisp-replay/releases/download/") && !path.contains('?')
        }
        "objects.githubusercontent.com" | "release-assets.githubusercontent.com" => {
            !path.is_empty()
        }
        _ => false,
    }
}

fn parse_https_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("https://")?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if host_port.is_empty() || host_port.contains('@') || host_port.contains(':') {
        return None;
    }
    Some((host_port.to_ascii_lowercase(), path.to_string()))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SemVer {
    major: u32,
    minor: u32,
    patch: u32,
    pre: Option<String>,
}

fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    if trimmed.is_empty() || trimmed.contains('+') {
        return None;
    }
    let (core, pre) = match trimmed.split_once('-') {
        Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
        Some(_) => return None,
        None => (trimmed, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let mut a_parts = a.split('.');
    let mut b_parts = b.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ap), Some(bp)) => {
                if ap == bp {
                    continue;
                }
                let ord = match (ap.parse::<u64>(), bp.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => an.cmp(&bn),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => ap.cmp(bp),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn compare_semver(a: &SemVer, b: &SemVer) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let core = (a.major, a.minor, a.patch).cmp(&(b.major, b.minor, b.patch));
    if core != Ordering::Equal {
        return core;
    }
    match (&a.pre, &b.pre) {
        (None, None) => Ordering::Equal,
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(ap), Some(bp)) => compare_prerelease(ap, bp),
    }
}

fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    compare_semver(&cur, &cand) == std::cmp::Ordering::Less
}

fn is_prerelease_version(version: &str) -> bool {
    parse_semver(version).is_some_and(|v| v.pre.is_some())
}

/// Maintainer branch preview builds (`-preview.`) are excluded from in-app updater tracks.
fn is_preview_tag(tag_name: &str) -> bool {
    tag_name
        .trim()
        .strip_prefix('v')
        .unwrap_or(tag_name.trim())
        .split_once('-')
        .is_some_and(|(_, pre)| pre == "preview" || pre.starts_with("preview."))
}

#[derive(Clone, Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Clone, Debug, Deserialize)]
struct GhAsset {
    name: String,
    #[serde(default)]
    size: u64,
}

#[derive(Debug)]
struct EvaluatedReleaseCheck {
    phase: UpdaterPhase,
    release: Option<AvailableUpdateInfo>,
    release_history: Vec<ReleaseSummaryEntry>,
}

fn evaluate_github_releases(
    current_version: &str,
    track: UpdateTrack,
    releases: &[GhRelease],
) -> EvaluatedReleaseCheck {
    let allow_prerelease = track == UpdateTrack::Nightly;
    let mut eligible: Vec<&GhRelease> = releases
        .iter()
        .filter(|r| {
            !r.draft
                && !is_preview_tag(&r.tag_name)
                && (allow_prerelease || !r.prerelease)
                && parse_semver(&r.tag_name).is_some()
        })
        .collect();
    eligible.sort_by(
        |a, b| match (parse_semver(&a.tag_name), parse_semver(&b.tag_name)) {
            (Some(sa), Some(sb)) => compare_semver(&sb, &sa),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b.published_at.cmp(&a.published_at),
        },
    );

    let release_history: Vec<ReleaseSummaryEntry> = eligible
        .iter()
        .take(8)
        .map(|r| ReleaseSummaryEntry {
            version: r.tag_name.trim_start_matches('v').to_string(),
            tag_name: r.tag_name.clone(),
            track: if r.prerelease {
                UpdateTrack::Nightly
            } else {
                UpdateTrack::Stable
            },
            wave: None,
            published_at: r.published_at.clone(),
            changelog_url: r.html_url.clone(),
            summary: None,
            items: Vec::new(),
            release_notes: r.body.clone(),
        })
        .collect();

    // Find the newest complete release carrying both the verified update ZIP and SHA256SUMS.txt.
    let complete_latest = eligible.iter().copied().find(|r| {
        let ver = r.tag_name.trim().trim_start_matches('v');
        if validate_release_version(ver).is_err() || !is_valid_utc_iso8601(&r.published_at) {
            return false;
        }
        let zip_name = update_package_filename(ver);
        let has_zip = r.assets.iter().any(|a| a.name == zip_name && a.size > 0);
        let has_sums = r
            .assets
            .iter()
            .any(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt") && a.size > 0);
        has_zip && has_sums
    });

    let Some(latest) = complete_latest else {
        let phase = if track == UpdateTrack::Stable {
            UpdaterPhase::NoReleasePublished {
                message:
                    "No stable release is published yet. Switch to Nightly for preview builds."
                        .into(),
            }
        } else {
            UpdaterPhase::UpToDate
        };
        return EvaluatedReleaseCheck {
            phase,
            release: None,
            release_history,
        };
    };

    let latest_ver = latest.tag_name.trim().trim_start_matches('v').to_string();
    let release_info = || AvailableUpdateInfo {
        version: latest_ver.clone(),
        tag_name: latest.tag_name.clone(),
        track,
        wave: None,
        published_at: latest.published_at.clone(),
        changelog_url: latest.html_url.clone(),
        installer_sha256: String::new(),
        portable_sha256: String::new(),
        summary: None,
        items: Vec::new(),
        release_notes: latest.body.clone(),
        attestation_verified: false,
        attestation_jws: None,
    };

    if is_newer_version(current_version, &latest_ver) {
        return EvaluatedReleaseCheck {
            phase: UpdaterPhase::UpdateAvailable,
            release: Some(release_info()),
            release_history,
        };
    }

    if track == UpdateTrack::Stable
        && is_prerelease_version(current_version)
        && !is_prerelease_version(&latest_ver)
        && is_newer_version(&latest_ver, current_version)
    {
        return EvaluatedReleaseCheck {
            phase: UpdaterPhase::SwitchToStable,
            release: Some(release_info()),
            release_history,
        };
    }

    EvaluatedReleaseCheck {
        phase: UpdaterPhase::UpToDate,
        release: None,
        release_history,
    }
}

fn query_winhttp_content_length(req_raw: *mut std::ffi::c_void) -> Option<u64> {
    let mut buf = [0_u16; 64];
    let mut byte_len = (buf.len() * 2) as u32;
    // SAFETY: Querying Content-Length string header into bounded UTF-16 buffer.
    if unsafe {
        WinHttpQueryHeaders(
            req_raw,
            WINHTTP_QUERY_CONTENT_LENGTH,
            PCWSTR::null(),
            Some(buf.as_mut_ptr().cast()),
            &raw mut byte_len,
            std::ptr::null_mut(),
        )
    }
    .is_err()
    {
        return None;
    }
    let wchar_len = ((byte_len as usize) / 2).min(buf.len());
    String::from_utf16_lossy(&buf[..wchar_len])
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace())
        .parse::<u64>()
        .ok()
        .filter(|&v| v > 0)
}

fn query_winhttp_status_code(req_raw: *mut std::ffi::c_void) -> u32 {
    let mut status: u32 = 0;
    let mut slen = std::mem::size_of::<u32>() as u32;
    // SAFETY: Querying numeric HTTP status code into stack u32.
    let _ = unsafe {
        WinHttpQueryHeaders(
            req_raw,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &raw mut slen,
            std::ptr::null_mut(),
        )
    };
    status
}

fn query_winhttp_location(req_raw: *mut std::ffi::c_void) -> Option<String> {
    let mut loc_buf = vec![0_u16; 2048];
    let mut byte_len = (loc_buf.len() * 2) as u32;
    // SAFETY: Querying Location header into bounded wide buffer.
    unsafe {
        WinHttpQueryHeaders(
            req_raw,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            Some(loc_buf.as_mut_ptr().cast()),
            &raw mut byte_len,
            std::ptr::null_mut(),
        )
    }
    .ok()?;
    let wchar_len = ((byte_len as usize) / 2).min(loc_buf.len());
    Some(
        String::from_utf16_lossy(&loc_buf[..wchar_len])
            .trim_matches('\0')
            .to_string(),
    )
}

fn http_get_text(
    host: &str,
    path: &str,
    accept: &str,
    stop: &AtomicBool,
) -> Result<String, String> {
    if stop.load(Ordering::SeqCst) {
        return Err("update check cancelled".into());
    }
    let ua = to_wide_null(&format!("Wisp-Replay/{APP_VERSION}"));
    // SAFETY: Standard WinHTTP session initialization with null-terminated wide string.
    let session = WinHttpHandle(unsafe {
        WinHttpOpen(
            PCWSTR(ua.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err("WinHttpOpen failed".into());
    }
    // SAFETY: Setting bounded timeouts on valid session handle.
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, 5_000, 10_000, 10_000, 15_000);
    }
    let host_w = to_wide_null(host);
    // SAFETY: Valid session handle and wide hostname.
    let conn = WinHttpHandle(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0) });
    if conn.0.is_null() {
        return Err(format!("WinHttpConnect failed for {host}"));
    }
    let verb_w = to_wide_null("GET");
    let path_w = to_wide_null(path);
    // SAFETY: Valid connection handle and wide verb/path.
    let req = WinHttpHandle(unsafe {
        WinHttpOpenRequest(
            conn.0,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    });
    if req.0.is_null() {
        return Err("WinHttpOpenRequest failed".into());
    }
    let headers = to_wide_null(&format!("Accept: {accept}\r\n"));
    // SAFETY: Valid request handle and headers buffer.
    let sent = unsafe {
        WinHttpSendRequest(
            req.0,
            Some(&headers[..headers.len().saturating_sub(1)]),
            None,
            0,
            0,
            0,
        )
    };
    if sent.is_err() {
        return Err("WinHttpSendRequest failed".into());
    }
    // SAFETY: Valid request handle after send.
    if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err() {
        return Err("WinHttpReceiveResponse failed".into());
    }
    let status = query_winhttp_status_code(req.0);
    if status == 403 || status == 429 {
        return Err(format!(
            "GitHub API rate limit reached (HTTP {status}). Try again later."
        ));
    }
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status} from {host}"));
    }

    let mut out = Vec::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err("update check cancelled".into());
        }
        let mut avail: u32 = 0;
        // SAFETY: Valid request handle.
        if unsafe { WinHttpQueryDataAvailable(req.0, &raw mut avail) }.is_err() || avail == 0 {
            break;
        }
        let chunk_len = (avail as usize).min(DOWNLOAD_CHUNK_BYTES);
        if out.len().saturating_add(chunk_len) > 2 * 1024 * 1024 {
            return Err("release response exceeded 2 MiB safety limit".into());
        }
        let mut buf = vec![0_u8; chunk_len];
        let mut read: u32 = 0;
        // SAFETY: Valid buffer slice for chunk_len bytes.
        if unsafe {
            WinHttpReadData(
                req.0,
                buf.as_mut_ptr().cast(),
                chunk_len as u32,
                &raw mut read,
            )
        }
        .is_err()
            || read == 0
        {
            break;
        }
        out.extend_from_slice(&buf[..read as usize]);
    }
    String::from_utf8(out).map_err(|e| format!("UTF-8 decode failed: {e}"))
}

#[derive(Debug)]
enum DownloadError {
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Update download cancelled."),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

/// Fetch a small release metadata text asset (such as `SHA256SUMS.txt`), manually following
/// redirects while enforcing [`is_trusted_release_asset_url`] on every single hop.
fn http_get_release_text_verified(
    initial_url: &str,
    cancel: &AtomicBool,
) -> Result<String, DownloadError> {
    let mut current_url = initial_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        if cancel.load(Ordering::SeqCst) {
            return Err(DownloadError::Cancelled);
        }
        if !is_trusted_release_asset_url(&current_url) {
            return Err(DownloadError::Failed(format!(
                "Blocked untrusted release checksum URL: {current_url}"
            )));
        }
        let (host, path) = parse_https_url(&current_url)
            .ok_or_else(|| DownloadError::Failed("Invalid HTTPS checksum URL.".into()))?;
        let ua = to_wide_null(&format!("Wisp-Replay/{APP_VERSION}"));
        // SAFETY: Standard WinHTTP session open.
        let session = WinHttpHandle(unsafe {
            WinHttpOpen(
                PCWSTR(ua.as_ptr()),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        });
        if session.0.is_null() {
            return Err(DownloadError::Failed("WinHttpOpen failed.".into()));
        }
        // SAFETY: Bounded WinHTTP timeouts on valid session handle.
        unsafe {
            let _ = WinHttpSetTimeouts(session.0, 5_000, 10_000, 10_000, 15_000);
        }
        let host_w = to_wide_null(&host);
        // SAFETY: Valid session handle and wide hostname.
        let conn =
            WinHttpHandle(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0) });
        if conn.0.is_null() {
            return Err(DownloadError::Failed(format!(
                "WinHttpConnect failed for {host}"
            )));
        }
        let verb_w = to_wide_null("GET");
        let path_w = to_wide_null(&path);
        // SAFETY: Valid connection handle.
        let req = WinHttpHandle(unsafe {
            WinHttpOpenRequest(
                conn.0,
                PCWSTR(verb_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_OPEN_REQUEST_FLAGS(WINHTTP_FLAG_SECURE.0),
            )
        });
        if req.0.is_null() {
            return Err(DownloadError::Failed("WinHttpOpenRequest failed.".into()));
        }
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        // SAFETY: Disable automatic redirects so every hop is checked against the allowlist.
        unsafe {
            let _ = WinHttpSetOption(
                Some(req.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy.to_ne_bytes()),
            );
        }
        // SAFETY: Valid request handle.
        if unsafe { WinHttpSendRequest(req.0, None, None, 0, 0, 0) }.is_err()
            || unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err()
        {
            if cancel.load(Ordering::SeqCst) {
                return Err(DownloadError::Cancelled);
            }
            return Err(DownloadError::Failed(
                "Could not fetch release SHA256SUMS.txt.".into(),
            ));
        }

        let status = query_winhttp_status_code(req.0);
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            current_url = query_winhttp_location(req.0).ok_or_else(|| {
                DownloadError::Failed("Missing redirect Location for SHA256SUMS.txt.".into())
            })?;
            continue;
        }
        if status != 200 {
            return Err(DownloadError::Failed(format!(
                "Fetching SHA256SUMS.txt failed with HTTP {status}."
            )));
        }

        let mut out = Vec::new();
        let mut buf = [0_u8; 8192];
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(DownloadError::Cancelled);
            }
            let mut read: u32 = 0;
            // SAFETY: Valid request handle and stack buffer.
            if unsafe {
                WinHttpReadData(
                    req.0,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &raw mut read,
                )
            }
            .is_err()
            {
                if cancel.load(Ordering::SeqCst) {
                    return Err(DownloadError::Cancelled);
                }
                return Err(DownloadError::Failed(
                    "Network interrupted while reading SHA256SUMS.txt.".into(),
                ));
            }
            if read == 0 {
                break;
            }
            let n = read as usize;
            if out.len().saturating_add(n) > MAX_CHECKSUMS_BYTES {
                return Err(DownloadError::Failed(
                    "SHA256SUMS.txt exceeded 256 KiB safety limit.".into(),
                ));
            }
            out.extend_from_slice(&buf[..n]);
        }
        return String::from_utf8(out)
            .map_err(|e| DownloadError::Failed(format!("Invalid UTF-8 in SHA256SUMS.txt: {e}")));
    }
    Err(DownloadError::Failed(
        "Too many HTTP redirects while fetching SHA256SUMS.txt.".into(),
    ))
}

fn download_verified_file(
    initial_url: &str,
    expected_sha256: &str,
    dest_path: &Path,
    cancel: &AtomicBool,
    on_progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf, DownloadError> {
    if !is_lower_sha256_hex(expected_sha256) {
        return Err(DownloadError::Failed(
            "Invalid expected SHA-256 digest.".into(),
        ));
    }
    let part_path = dest_path.with_extension("part");
    let mut current_url = initial_url.to_string();

    for _ in 0..=MAX_REDIRECTS {
        if cancel.load(Ordering::SeqCst) {
            return Err(DownloadError::Cancelled);
        }
        if !is_trusted_release_asset_url(&current_url) {
            return Err(DownloadError::Failed(format!(
                "Blocked untrusted download URL: {current_url}"
            )));
        }
        let (host, path) = parse_https_url(&current_url)
            .ok_or_else(|| DownloadError::Failed("Invalid HTTPS download URL.".into()))?;
        let ua = to_wide_null(&format!("Wisp-Replay/{APP_VERSION}"));
        // SAFETY: Standard WinHTTP open.
        let session = WinHttpHandle(unsafe {
            WinHttpOpen(
                PCWSTR(ua.as_ptr()),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        });
        if session.0.is_null() {
            return Err(DownloadError::Failed("WinHttpOpen failed.".into()));
        }
        // SAFETY: Bounded timeouts on valid session handle.
        unsafe {
            let _ = WinHttpSetTimeouts(session.0, 5_000, 10_000, 10_000, 20_000);
        }
        let host_w = to_wide_null(&host);
        // SAFETY: Valid session handle.
        let conn =
            WinHttpHandle(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0) });
        if conn.0.is_null() {
            return Err(DownloadError::Failed(format!(
                "WinHttpConnect failed for {host}"
            )));
        }
        let verb_w = to_wide_null("GET");
        let path_w = to_wide_null(&path);
        // SAFETY: Valid connection handle.
        let req = WinHttpHandle(unsafe {
            WinHttpOpenRequest(
                conn.0,
                PCWSTR(verb_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_OPEN_REQUEST_FLAGS(WINHTTP_FLAG_SECURE.0),
            )
        });
        if req.0.is_null() {
            return Err(DownloadError::Failed("WinHttpOpenRequest failed.".into()));
        }
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        // SAFETY: Disable automatic redirects so every hop is re-validated against allowlist.
        unsafe {
            let _ = WinHttpSetOption(
                Some(req.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(&policy.to_ne_bytes()),
            );
        }
        // SAFETY: Valid request handle.
        if unsafe { WinHttpSendRequest(req.0, None, None, 0, 0, 0) }.is_err()
            || unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err()
        {
            if cancel.load(Ordering::SeqCst) {
                return Err(DownloadError::Cancelled);
            }
            return Err(DownloadError::Failed(
                "HTTP download request failed.".into(),
            ));
        }

        let status = query_winhttp_status_code(req.0);
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            current_url = query_winhttp_location(req.0)
                .ok_or_else(|| DownloadError::Failed("Missing redirect Location header.".into()))?;
            continue;
        }
        if status != 200 {
            return Err(DownloadError::Failed(format!(
                "Download failed with HTTP {status}."
            )));
        }

        let total_opt = query_winhttp_content_length(req.0);
        if let Some(total) = total_opt
            && total > MAX_RELEASE_ARCHIVE_BYTES
        {
            return Err(DownloadError::Failed(format!(
                "Update archive exceeded {} MiB safety cap.",
                MAX_RELEASE_ARCHIVE_BYTES / (1024 * 1024)
            )));
        }

        // Exclusive file creation inside private transaction directory.
        let mut out_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)
            .map_err(|e| DownloadError::Failed(format!("Could not create .part file: {e}")))?;

        let mut hasher = Sha256::new();
        let mut downloaded = 0_u64;
        let mut buf = vec![0_u8; DOWNLOAD_CHUNK_BYTES];
        let mut last_emit = Instant::now();
        on_progress(0, total_opt);

        let stream_res: Result<(), DownloadError> = (|| {
            loop {
                if cancel.load(Ordering::SeqCst) {
                    return Err(DownloadError::Cancelled);
                }
                let mut read: u32 = 0;
                // SAFETY: Valid request handle and mutable buffer.
                if unsafe {
                    WinHttpReadData(
                        req.0,
                        buf.as_mut_ptr().cast(),
                        buf.len() as u32,
                        &raw mut read,
                    )
                }
                .is_err()
                {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(DownloadError::Cancelled);
                    }
                    return Err(DownloadError::Failed(
                        "Network interrupted during update download.".into(),
                    ));
                }
                if read == 0 {
                    break;
                }
                let slice = &buf[..read as usize];
                downloaded = downloaded.saturating_add(slice.len() as u64);
                if downloaded > MAX_RELEASE_ARCHIVE_BYTES {
                    return Err(DownloadError::Failed(format!(
                        "Update download exceeded {} MiB safety cap.",
                        MAX_RELEASE_ARCHIVE_BYTES / (1024 * 1024)
                    )));
                }
                out_file.write_all(slice).map_err(|e| {
                    DownloadError::Failed(format!("Failed writing update archive: {e}"))
                })?;
                hasher.update(slice);
                if last_emit.elapsed() >= Duration::from_millis(90) {
                    on_progress(downloaded, total_opt);
                    last_emit = Instant::now();
                }
            }
            if let Some(expected_len) = total_opt
                && downloaded != expected_len
            {
                return Err(DownloadError::Failed(format!(
                    "Update download was truncated ({downloaded} of {expected_len} bytes)."
                )));
            }
            if downloaded == 0 {
                return Err(DownloadError::Failed(
                    "Update download returned an empty file.".into(),
                ));
            }
            out_file
                .flush()
                .and_then(|()| out_file.sync_all())
                .map_err(|e| DownloadError::Failed(format!("Failed flushing update file: {e}")))?;
            Ok(())
        })();

        drop(out_file);
        if let Err(err) = stream_res {
            let _ = fs::remove_file(&part_path);
            return Err(err);
        }
        on_progress(downloaded, total_opt.or(Some(downloaded)));

        let mut actual_hex = String::with_capacity(64);
        for b in hasher.finalize() {
            use std::fmt::Write as _;
            let _ = write!(&mut actual_hex, "{b:02x}");
        }
        if !constant_time_eq(actual_hex.as_bytes(), expected_sha256.as_bytes()) {
            let _ = fs::remove_file(&part_path);
            warn!(
                expected = expected_sha256,
                actual = %actual_hex,
                "update SHA-256 mismatch; deleted .part file immediately"
            );
            return Err(DownloadError::Failed(
                "SHA-256 checksum mismatch; downloaded file was deleted.".into(),
            ));
        }
        if let Err(err) = replace_file_atomically(&part_path, dest_path) {
            let _ = fs::remove_file(&part_path);
            return Err(DownloadError::Failed(err));
        }
        return Ok(dest_path.to_path_buf());
    }

    Err(DownloadError::Failed("Too many HTTP redirects.".into()))
}

fn parse_sha256sums_for(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let mut parts = trimmed.split_whitespace();
        let Some(hash_raw) = parts.next() else {
            continue;
        };
        let Some(name_raw) = parts.next() else {
            continue;
        };
        let hash = hash_raw.to_ascii_lowercase();
        let name = name_raw.trim_start_matches('*').trim_start_matches("./");
        if name.eq_ignore_ascii_case(filename) && is_lower_sha256_hex(&hash) {
            return Some(hash);
        }
    }
    None
}

// ── Native Maintenance Helper Handoff ────────────────────────────────────────────────────────

#[derive(Clone)]
struct StagedUpdate {
    tx_id: String,
    channel: String,
    wave: Option<String>,
    version: String,
    published_at: String,
    tx_dir: PathBuf,
    expected_zip_sha256: String,
    attestation_jws: Option<String>,
    expected_install_id: Option<String>,
    previous_exe_sha256: String,
    target_dir: PathBuf,
    target_dir_ntfs_id: NtfsObjectId,
    maint_bytes: Vec<u8>,
    expected_maint_sha256: String,
    /// Launcher lease held continuously across `ReadyToRestart` retries until helper confirms
    /// `READY` + `GO`.
    launcher_lease: Arc<Mutex<Option<TxDirLease>>>,
}

fn spawn_and_preflight_native_update_helper(
    staged: &StagedUpdate,
) -> Result<MaintenancePipeSession, String> {
    validate_pe_x64_bytes(&staged.maint_bytes, MAINTENANCE_EXE_NAME).map_err(|e| e.to_string())?;

    let helper_dir = staged.tx_dir.join("helper");
    create_private_dir(&helper_dir, false).map_err(|e| e.to_string())?;
    let helper_exe = helper_dir.join(MAINTENANCE_EXE_NAME);
    write_file_atomic_same_volume(&helper_exe, &staged.maint_bytes).map_err(|e| e.to_string())?;

    let pin = PinnedReadFileGuard::open_verified(&helper_exe).map_err(|e| e.to_string())?;
    let (copied_sha, _) = sha256_hex_file(&helper_exe).map_err(|e| e.to_string())?;
    if !constant_time_eq(
        copied_sha.as_bytes(),
        staged.expected_maint_sha256.as_bytes(),
    ) {
        return Err("Copied wisp-maintenance.exe failed readback SHA-256 verification.".into());
    }

    let policy = trusted_release_policy();
    if policy.require_authenticode {
        verify_authenticode_signature(&helper_exe, policy.expected_publisher)
            .map_err(|e| e.to_string())?;
    }
    pin.verify_path_unchanged(&helper_exe)
        .map_err(|e| e.to_string())?;

    let result_path = staged.tx_dir.join("result.json");
    let parent_ident = current_process_identity();

    let plan = MaintenancePlan {
        schema_version: 2,
        tx_id: staged.tx_id.clone(),
        target_dir: staged.target_dir.clone(),
        target_dir_ntfs_id: staged.target_dir_ntfs_id,
        parent_pid: parent_ident.pid,
        parent_identity: parent_ident,
        parent_exe_sha256: staged.previous_exe_sha256.clone(),
        child_pids: Vec::new(),
        result_path,
        op: MaintenanceOp::ApplyUpdate {
            channel: staged.channel.clone(),
            wave: staged.wave.clone(),
            current_version: APP_VERSION.to_string(),
            target_version: staged.version.clone(),
            published_at: staged.published_at.clone(),
            expected_zip_sha256: staged.expected_zip_sha256.clone(),
            attestation_jws: staged.attestation_jws.clone(),
            expected_install_id: staged.expected_install_id.clone(),
            previous_exe_sha256: staged.previous_exe_sha256.clone(),
            relaunch: true,
        },
    };

    let session = MaintenancePipeSession::spawn_and_await_ready(
        &helper_exe,
        &helper_dir,
        &plan,
        Duration::from_secs(12),
    )
    .map_err(|e| e.to_string())?;
    drop(pin);
    Ok(session)
}

struct ConsumedUpdateResult {
    failure_message: Option<String>,
    telemetry_outcome: Option<(replay_core::TelemetryUpdateOutcome, String, String)>,
}

fn consume_last_update_result() -> ConsumedUpdateResult {
    let path = maintenance_root_dir().join(LAST_UPDATE_RESULT_FILENAME);
    if !path.is_file() {
        return ConsumedUpdateResult {
            failure_message: None,
            telemetry_outcome: None,
        };
    }
    let bytes = match read_private_file_verified(&path, 64 * 1024) {
        Ok(b) => b,
        Err(err) => {
            warn!(error = %err, "unable to verify/read persisted last-update-result.json; preserving file");
            return ConsumedUpdateResult {
                failure_message: None,
                telemetry_outcome: None,
            };
        }
    };
    let res: MaintenanceResult = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(err) => {
            warn!(error = %err, "persisted last-update-result.json failed JSON decode; preserving file");
            return ConsumedUpdateResult {
                failure_message: None,
                telemetry_outcome: None,
            };
        }
    };
    let failure_message = if res.exit_code != 0 {
        Some(format!(
            "Previous update did not complete ({}): {}",
            res.reason, res.message
        ))
    } else {
        None
    };
    let outcome = if res.exit_code == 0 {
        replay_core::TelemetryUpdateOutcome::Succeeded
    } else if matches!(
        res.rollback,
        wisp_install_common::identity::RollbackDisposition::RolledBack
            | wisp_install_common::identity::RollbackDisposition::IncompleteRollback
    ) {
        replay_core::TelemetryUpdateOutcome::RolledBack
    } else {
        replay_core::TelemetryUpdateOutcome::Failed
    };
    let version = APP_VERSION.to_string();
    let _ = remove_file_if_exists_with_retry(&path);
    ConsumedUpdateResult {
        failure_message,
        telemetry_outcome: Some((outcome, version.clone(), version)),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum HandoffFailure {
    Recovered(String),
    AmbiguousNeedsExit(String),
}

trait HelperHandoffSession: Sized {
    type Output;
    fn is_child_alive(&mut self) -> bool;
    fn arm(&mut self, child_pids: &[u32], timeout: Duration) -> Result<(), String>;
    fn authorize_armed_go(self) -> Result<Self::Output, GoDeliveryError>;
    fn abort(self);
}

impl HelperHandoffSession for MaintenancePipeSession {
    type Output = std::process::Child;

    fn is_child_alive(&mut self) -> bool {
        MaintenancePipeSession::is_child_alive(self)
    }

    fn arm(&mut self, child_pids: &[u32], timeout: Duration) -> Result<(), String> {
        MaintenancePipeSession::arm(self, child_pids, timeout).map_err(|e| e.to_string())
    }

    fn authorize_armed_go(self) -> Result<Self::Output, GoDeliveryError> {
        MaintenancePipeSession::authorize_armed_go(self)
    }

    fn abort(self) {
        let _ = MaintenancePipeSession::abort(self);
    }
}

fn execute_checked_helper_reservation_handoff<S, F>(
    handle: &EngineHandle,
    child_gate: &Mutex<ChildWindowGate>,
    cur_exe: Option<&Path>,
    lease_id: u64,
    is_cancelled: F,
    mut session: S,
) -> Result<S::Output, HandoffFailure>
where
    S: HelperHandoffSession,
    F: Fn() -> bool,
{
    if is_cancelled() {
        let _ = handle.cancel_maintenance_shutdown(lease_id);
        session.abort();
        return Err(HandoffFailure::Recovered(
            "Update cancelled during shutdown preparation.".into(),
        ));
    }
    if !session.is_child_alive() {
        let _ = handle.cancel_maintenance_shutdown(lease_id);
        session.abort();
        return Err(HandoffFailure::Recovered(
            "Maintenance helper exited unexpectedly before update authorization.".into(),
        ));
    }

    let child_pids = match cur_exe {
        Some(exe) => child_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lock_and_collect_live(exe),
        None => Vec::new(),
    };

    if !handle.begin_commit_maintenance_shutdown(lease_id) {
        session.abort();
        child_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unlock();
        return Err(HandoffFailure::Recovered(
            "Maintenance shutdown lease expired before update handoff; capture remains active."
                .into(),
        ));
    }

    if let Err(err) = session.arm(&child_pids, Duration::from_secs(3)) {
        let _ = handle.abort_commit_maintenance_shutdown(lease_id);
        session.abort();
        child_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unlock();
        return Err(HandoffFailure::Recovered(err));
    }

    if is_cancelled() {
        let _ = handle.abort_commit_maintenance_shutdown(lease_id);
        session.abort();
        child_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unlock();
        return Err(HandoffFailure::Recovered(
            "Update cancelled before final shutdown commit.".into(),
        ));
    }

    if !handle.finalize_commit_maintenance_shutdown(lease_id) {
        session.abort();
        child_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unlock();
        return Err(HandoffFailure::Recovered(
            "Maintenance shutdown reservation expired before final commit; update aborted and capture remains active."
                .into(),
        ));
    }

    match session.authorize_armed_go() {
        Ok(out) => {
            child_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .commit();
            Ok(out)
        }
        Err(GoDeliveryError::HelperExitedInert(msg)) => {
            let _ = handle.recover_failed_terminal_commit(lease_id);
            child_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .unlock();
            Err(HandoffFailure::Recovered(msg))
        }
        Err(GoDeliveryError::Ambiguous(msg)) => {
            child_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .commit();
            Err(HandoffFailure::AmbiguousNeedsExit(msg))
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn wait_worker_done_bounded(pair: &(Mutex<bool>, Condvar), deadline: Instant) -> bool {
    let (lock, cvar) = pair;
    let mut done = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !*done {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let (guard, _) = cvar
            .wait_timeout(done, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        done = guard;
    }
    true
}

struct SchedulerState {
    stop: bool,
    immediate_check_requested: bool,
    defer_initial_auto_check: bool,
    auto_check_updates: bool,
    track: UpdateTrack,
}

/// Callback invoked whenever the daemon's [`UpdaterStatusSnapshot`] changes (e.g., to refresh
/// the system tray hover tooltip).
pub type UpdaterStatusCallback = Arc<dyn Fn(&UpdaterStatusSnapshot) + Send + Sync>;

/// Background updater service owned by the resident `wisp.exe` daemon.
pub struct UpdateManager {
    handle: EngineHandle,
    child_gate: Arc<Mutex<ChildWindowGate>>,
    install_kind: InstallKind,
    updates_dir: PathBuf,
    on_quit: Arc<dyn Fn() + Send + Sync>,
    on_open_folder: Arc<dyn Fn(&Path) + Send + Sync>,
    on_status_changed: UpdaterStatusCallback,
    state_lock: Mutex<()>,
    staged_update: Mutex<Option<StagedUpdate>>,
    last_update_telemetry: Mutex<Option<(replay_core::TelemetryUpdateOutcome, String, String)>>,
    accepting_jobs: AtomicBool,
    stop_flag: Arc<AtomicBool>,
    cancel_download: Arc<AtomicBool>,
    download_active: AtomicBool,
    scheduler: Arc<(Mutex<SchedulerState>, Condvar)>,
    bg_done: Arc<(Mutex<bool>, Condvar)>,
    dl_done: Arc<(Mutex<bool>, Condvar)>,
    bg_join: Mutex<Option<JoinHandle<()>>>,
    dl_join: Mutex<Option<JoinHandle<()>>>,
}

impl UpdateManager {
    pub fn start(
        handle: EngineHandle,
        initial_cfg: &AppConfig,
        child_gate: Arc<Mutex<ChildWindowGate>>,
        on_quit: Arc<dyn Fn() + Send + Sync>,
        on_open_folder: Arc<dyn Fn(&Path) + Send + Sync>,
        on_status_changed: UpdaterStatusCallback,
    ) -> Arc<Self> {
        let install_kind = detect_install_kind();
        let consumed = consume_last_update_result();
        let prior_failure = consumed.failure_message;
        let defer_initial_auto_check = prior_failure.is_some();
        if let Some(ref msg) = prior_failure {
            warn!(error = %msg, "loaded persisted failure from previous update attempt");
        }
        let initial_snap = UpdaterStatusSnapshot {
            current_version: APP_VERSION.to_string(),
            track: initial_cfg.update_track,
            install_kind,
            phase: prior_failure.map_or(UpdaterPhase::Idle, |message| UpdaterPhase::Error {
                message,
            }),
            release: None,
            assigned_wave: None,
            beta_dashboard_url: DEFAULT_WISP_RELEASES_URL.to_string(),
            changelog_url: format!("{DEFAULT_WISP_WEB_URL}/changelog"),
            last_checked_unix: None,
            release_history: Vec::new(),
        };
        handle.set_updater(initial_snap.clone());
        on_status_changed(&initial_snap);

        let mgr = Arc::new(Self {
            handle,
            child_gate,
            install_kind,
            updates_dir: updates_root_dir(),
            on_quit,
            on_open_folder,
            on_status_changed,
            state_lock: Mutex::new(()),
            staged_update: Mutex::new(None),
            last_update_telemetry: Mutex::new(consumed.telemetry_outcome),
            accepting_jobs: AtomicBool::new(true),
            stop_flag: Arc::new(AtomicBool::new(false)),
            cancel_download: Arc::new(AtomicBool::new(false)),
            download_active: AtomicBool::new(false),
            scheduler: Arc::new((
                Mutex::new(SchedulerState {
                    stop: false,
                    immediate_check_requested: false,
                    defer_initial_auto_check,
                    auto_check_updates: initial_cfg.auto_check_updates,
                    track: initial_cfg.update_track,
                }),
                Condvar::new(),
            )),
            bg_done: Arc::new((Mutex::new(false), Condvar::new())),
            dl_done: Arc::new((Mutex::new(true), Condvar::new())),
            bg_join: Mutex::new(None),
            dl_join: Mutex::new(None),
        });

        let bg = Arc::clone(&mgr);
        match thread::Builder::new()
            .name("wisp-oss-updater".into())
            .spawn(move || {
                bg.scheduler_loop();
                let (l, c) = &*bg.bg_done;
                *l.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                c.notify_all();
            }) {
            Ok(jh) => {
                *mgr.bg_join
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(jh);
            }
            Err(err) => {
                let (l, c) = &*mgr.bg_done;
                *l.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                c.notify_all();
                warn!(error = %err, "failed spawning background updater scheduler");
            }
        }
        mgr
    }

    /// Consume the startup in-place update outcome (if any) once for telemetry reporting.
    pub fn take_last_update_telemetry_outcome(
        &self,
    ) -> Option<(replay_core::TelemetryUpdateOutcome, String, String)> {
        self.last_update_telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Synchronize track and auto-check config changes; immediately triggers a check when `update_track` changes.
    pub fn sync_config(&self, cfg: &AppConfig) {
        let (lock, cvar) = &*self.scheduler;
        let (track_changed, auto_changed) = {
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = st.track != cfg.update_track;
            let auto_delta = st.auto_check_updates != cfg.auto_check_updates;
            st.track = cfg.update_track;
            st.auto_check_updates = cfg.auto_check_updates;
            if changed {
                st.immediate_check_requested = true;
            }
            (changed, auto_delta)
        };
        if track_changed && !self.download_active.load(Ordering::SeqCst) {
            self.clear_staged_update();
            let mut snap = self.handle.updater();
            snap.track = cfg.update_track;
            snap.phase = UpdaterPhase::Checking;
            self.publish_snapshot(snap);
            cvar.notify_all();
        } else if auto_changed {
            cvar.notify_all();
        }
    }

    pub fn check_now_async(&self, track_override: Option<UpdateTrack>) {
        if self.download_active.load(Ordering::SeqCst) {
            return;
        }
        let (lock, cvar) = &*self.scheduler;
        {
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(t) = track_override {
                st.track = t;
            }
            st.immediate_check_requested = true;
        }
        let mut snap = self.handle.updater();
        if let Some(t) = track_override {
            if snap.track != t {
                self.clear_staged_update();
            }
            snap.track = t;
        }
        snap.phase = UpdaterPhase::Checking;
        self.publish_snapshot(snap);
        cvar.notify_all();
    }

    /// Start downloading, SHA-256 verifying, and applying the available update — or immediately
    /// apply an already-staged update (`ReadyToRestart`) without re-downloading.
    pub fn start_download_and_install_async(self: &Arc<Self>) -> Result<(), String> {
        if !self.accepting_jobs.load(Ordering::SeqCst) {
            return Err("Wisp updater is shutting down.".into());
        }
        enforce_per_user_elevation_policy(false).map_err(|e| e.to_string())?;

        let snap = self.handle.updater();
        let retry_staged = if matches!(snap.phase, UpdaterPhase::ReadyToRestart { .. }) {
            self.staged_update
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        } else {
            None
        };
        if retry_staged.is_none() && !snap.is_actionable_update() {
            return Err("No installable update is currently available.".into());
        }
        let release = if retry_staged.is_none() {
            Some(
                snap.release
                    .clone()
                    .ok_or_else(|| "Update release metadata is not loaded.".to_string())?,
            )
        } else {
            None
        };

        if self
            .download_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok(());
        }
        self.cancel_download.store(false, Ordering::SeqCst);

        if let Some(prev_join) = self
            .dl_join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = prev_join.join();
        }
        {
            let (l, _) = &*self.dl_done;
            *l.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        }

        let previous_phase = snap.phase.clone();
        let mgr = Arc::clone(self);
        let join = thread::Builder::new()
            .name("wisp-update-download".into())
            .spawn(move || {
                if let Some(staged) = retry_staged {
                    if let Err(err) = mgr.apply_staged_update_safely(&staged) {
                        warn!(error = %err, "failed applying staged update on retry");
                        mgr.clear_staged_update();
                        mgr.set_phase(UpdaterPhase::Error { message: err });
                    }
                } else if let Some(rel) = release {
                    mgr.run_download_verify_apply(rel, previous_phase);
                }
                mgr.download_active.store(false, Ordering::SeqCst);
                let (l, c) = &*mgr.dl_done;
                *l.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                c.notify_all();
            })
            .map_err(|e| {
                self.download_active.store(false, Ordering::SeqCst);
                let (l, c) = &*self.dl_done;
                *l.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                c.notify_all();
                format!("Failed to start update download thread: {e}")
            })?;
        *self
            .dl_join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(join);
        Ok(())
    }

    pub fn cancel_download(&self) {
        self.cancel_download.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_download_active(&self) -> bool {
        self.download_active.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.accepting_jobs.store(false, Ordering::SeqCst);
        self.stop_flag.store(true, Ordering::SeqCst);
        self.cancel_download.store(true, Ordering::SeqCst);
        let (lock, cvar) = &*self.scheduler;
        {
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.stop = true;
        }
        cvar.notify_all();

        let deadline = Instant::now() + UPDATER_STOP_JOIN_DEADLINE;
        if let Some(join) = self
            .bg_join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            if wait_worker_done_bounded(&self.bg_done, deadline) {
                let _ = join.join();
            } else {
                warn!("updater background thread exceeded shutdown join deadline; detaching");
            }
        }
        if let Some(join) = self
            .dl_join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            if wait_worker_done_bounded(&self.dl_done, deadline) {
                let _ = join.join();
            } else {
                warn!("updater download thread exceeded shutdown join deadline; detaching");
            }
        }
        self.clear_staged_update();
    }

    fn clear_staged_update(&self) {
        if let Some(staged) = self
            .staged_update
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = staged
                .launcher_lease
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
        }
    }

    fn publish_snapshot(&self, snap: UpdaterStatusSnapshot) {
        self.handle.set_updater(snap.clone());
        (self.on_status_changed)(&snap);
    }

    fn set_phase(&self, phase: UpdaterPhase) {
        let mut snap = self.handle.updater();
        snap.phase = phase;
        self.publish_snapshot(snap);
    }

    fn scheduler_loop(&self) {
        let (lock, cvar) = &*self.scheduler;
        let mut wait_duration = {
            let st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.defer_initial_auto_check {
                CHECK_PERIOD
            } else {
                CHECK_STARTUP_DELAY
            }
        };

        loop {
            let track_to_check = {
                let mut st = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.stop {
                    return;
                }
                if !st.immediate_check_requested {
                    if !st.auto_check_updates {
                        while !st.stop && !st.immediate_check_requested && !st.auto_check_updates {
                            st = cvar
                                .wait(st)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if st.stop {
                            return;
                        }
                        if !st.immediate_check_requested {
                            continue;
                        }
                    } else {
                        let (guard, _) = cvar
                            .wait_timeout(st, wait_duration)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st = guard;
                        if st.stop {
                            return;
                        }
                        if !st.auto_check_updates && !st.immediate_check_requested {
                            continue;
                        }
                    }
                }
                st.immediate_check_requested = false;
                st.track
            };

            wait_duration = CHECK_PERIOD;

            if self.download_active.load(Ordering::SeqCst) {
                continue;
            }
            self.run_check(track_to_check);
        }
    }

    fn run_check(&self, track: UpdateTrack) {
        let _guard = self
            .state_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.download_active.load(Ordering::SeqCst) || self.stop_flag.load(Ordering::SeqCst) {
            return;
        }

        let staged_version = self
            .staged_update
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|s| s.version.clone());

        let mut snap = self.handle.updater();
        snap.current_version = APP_VERSION.to_string();
        snap.track = track;
        snap.install_kind = self.install_kind;
        snap.phase = UpdaterPhase::Checking;
        self.publish_snapshot(snap.clone());

        let now_unix = unix_now_secs();
        match http_get_text(
            GITHUB_RELEASES_API_HOST,
            GITHUB_RELEASES_API_PATH,
            "application/vnd.github+json",
            &self.stop_flag,
        )
        .and_then(|body| {
            serde_json::from_str::<Vec<GhRelease>>(&body)
                .map_err(|e| format!("Invalid GitHub releases JSON: {e}"))
        }) {
            Ok(releases) => {
                let eval = evaluate_github_releases(&snap.current_version, track, &releases);
                snap.last_checked_unix = Some(now_unix);
                snap.release_history = eval.release_history;

                let matching_staged = eval.release.as_ref().and_then(|rel| {
                    staged_version
                        .as_deref()
                        .filter(|sv| *sv == rel.version)
                        .map(|_| rel.version.clone())
                });
                if let Some(staged_ver) = matching_staged {
                    snap.release = eval.release;
                    snap.phase = UpdaterPhase::ReadyToRestart {
                        version: staged_ver,
                    };
                } else {
                    if staged_version.is_some() {
                        self.clear_staged_update();
                    }
                    snap.release = eval.release;
                    snap.phase = eval.phase;
                }
                if let Some(ref rel) = snap.release {
                    info!(
                        track = track.label(),
                        current = %snap.current_version,
                        latest = %rel.version,
                        phase = ?snap.phase,
                        install_kind = self.install_kind.label(),
                        "open-source update check completed"
                    );
                }
            }
            Err(err) => {
                if self.stop_flag.load(Ordering::SeqCst) {
                    return;
                }
                warn!(track = track.label(), error = %err, "GitHub release check failed");
                snap.last_checked_unix = Some(now_unix);
                snap.phase = UpdaterPhase::Error { message: err };
            }
        }
        self.publish_snapshot(snap);
    }

    fn apply_staged_update_safely(&self, staged: &StagedUpdate) -> Result<bool, String> {
        if !self.accepting_jobs.load(Ordering::SeqCst)
            || self.cancel_download.load(Ordering::SeqCst)
        {
            return Err("Update cancelled before applying.".into());
        }
        enforce_per_user_elevation_policy(false).map_err(|e| e.to_string())?;

        // Step 1: Perform ALL helper staging, Authenticode, and ZIP verification BEFORE acquiring
        // the short engine prepare lease.
        let session = spawn_and_preflight_native_update_helper(staged)?;

        if !self.accepting_jobs.load(Ordering::SeqCst)
            || self.cancel_download.load(Ordering::SeqCst)
        {
            let _ = session.abort();
            return Err("Update cancelled before shutdown handoff.".into());
        }

        // Step 2: Negotiate daemon-generated lease ID. Hold cleanly in ReadyToRestart if recording.
        let (resp, lease_id) = self
            .handle
            .prepare_maintenance_shutdown_lease(generate_random_u64(), Duration::from_secs(5));
        match resp {
            MaintenanceShutdownResponse::Accepted if lease_id != 0 => {}
            MaintenanceShutdownResponse::RecordingActive
            | MaintenanceShutdownResponse::FinalizingRecording => {
                let _ = session.abort();
                info!(
                    version = %staged.version,
                    "recording/finalization active; holding staged update in ReadyToRestart"
                );
                self.set_phase(UpdaterPhase::ReadyToRestart {
                    version: staged.version.clone(),
                });
                return Ok(false);
            }
            _ => {
                let _ = session.abort();
                return Err(
                    "Wisp is currently busy and cannot restart for an update right now. Try again in a moment."
                        .into(),
                );
            }
        }

        self.set_phase(UpdaterPhase::Installing {
            version: staged.version.clone(),
        });

        let cur_exe_opt = std::env::current_exe().ok();
        let _child = match execute_checked_helper_reservation_handoff(
            &self.handle,
            &self.child_gate,
            cur_exe_opt.as_deref(),
            lease_id,
            || {
                !self.accepting_jobs.load(Ordering::SeqCst)
                    || self.cancel_download.load(Ordering::SeqCst)
            },
            session,
        ) {
            Ok(child) => child,
            Err(HandoffFailure::Recovered(msg)) => {
                warn!(error = %msg, "terminal GO failed with proven-inert helper; restored daemon and replay state");
                return Err(msg);
            }
            Err(HandoffFailure::AmbiguousNeedsExit(msg)) => {
                warn!(error = %msg, "ambiguous terminal GO delivery; keeping gates locked and performing controlled exit");
                (self.on_quit)();
                return Err(msg);
            }
        };

        let _ = staged
            .launcher_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();

        info!(
            tx_id = %staged.tx_id,
            version = %staged.version,
            target = %staged.target_dir.display(),
            install_kind = self.install_kind.label(),
            "authorized native wisp-maintenance.exe over authenticated pipe; shutting down cleanly for in-place update"
        );
        (self.on_quit)();
        Ok(true)
    }

    fn run_download_verify_apply(
        &self,
        expected: AvailableUpdateInfo,
        previous_phase: UpdaterPhase,
    ) {
        let pin_policy = pinned_release_attestation_policy();
        match pin_policy {
            ReleasePinPolicy::Misconfigured(reason) => {
                self.set_phase(UpdaterPhase::Error { message: reason });
                return;
            }
            ReleasePinPolicy::Required(_) if expected.attestation_jws.is_none() => {
                self.set_phase(UpdaterPhase::Error {
                    message: "Pinned release attestation is required by this build, but release metadata has no signature."
                        .into(),
                });
                return;
            }
            _ => {}
        }

        let version = expected.version.clone();
        if let Err(err) = validate_release_version(&version) {
            self.set_phase(UpdaterPhase::Error {
                message: err.to_string(),
            });
            return;
        }
        if !is_valid_utc_iso8601(&expected.published_at) {
            self.set_phase(UpdaterPhase::Error {
                message: "Release metadata is missing a valid UTC published_at timestamp.".into(),
            });
            return;
        }

        self.set_phase(UpdaterPhase::Downloading {
            version: version.clone(),
            bytes_downloaded: 0,
            total_bytes: None,
        });

        let package_name = update_package_filename(&version);
        let checksums_url = expected_checksums_url(&version);
        let sums_txt = match http_get_release_text_verified(&checksums_url, &self.cancel_download) {
            Ok(txt) => txt,
            Err(DownloadError::Cancelled) => {
                self.set_phase(previous_phase);
                return;
            }
            Err(err) => {
                self.set_phase(UpdaterPhase::Error {
                    message: err.to_string(),
                });
                return;
            }
        };
        let Some(expected_sha) = parse_sha256sums_for(&sums_txt, &package_name) else {
            self.set_phase(UpdaterPhase::Error {
                message: format!("SHA256SUMS.txt is missing a valid digest for {package_name}."),
            });
            return;
        };

        let tx_id = generate_tx_id();
        cleanup_staging_lifecycle(Some(&tx_id));
        let tx_dir = self.updates_dir.join(format!("tx-{tx_id}"));
        let tx_lease = match (|| -> Result<TxDirLease, String> {
            let _reg =
                TxRegistryLock::acquire_with_timeout(&self.updates_dir, Duration::from_secs(2))
                    .map_err(|e| e.to_string())?;
            create_private_dir(&tx_dir, true).map_err(|e| e.to_string())?;
            let lease = TxDirLease::try_acquire_launcher(&tx_dir).map_err(|e| e.to_string())?;
            let owner_bytes = serde_json::to_vec(&current_process_identity())
                .map_err(|e| format!("Failed serializing owner marker: {e}"))?;
            write_file_atomic_same_volume(&tx_dir.join("owner.json"), &owner_bytes)
                .map_err(|e| e.to_string())?;
            Ok(lease)
        })() {
            Ok(lease) => lease,
            Err(err) => {
                self.set_phase(UpdaterPhase::Error { message: err });
                return;
            }
        };
        let _ = fs::write(tx_dir.join("state.txt"), "downloading");
        let dest_path = tx_dir.join(&package_name);
        let download_url = expected_portable_url(&version);

        info!(
            tx_id = %tx_id,
            version = %version,
            track = expected.track.label(),
            install_kind = self.install_kind.label(),
            "starting verified in-app update download"
        );

        let verified_path = match download_verified_file(
            &download_url,
            &expected_sha,
            &dest_path,
            &self.cancel_download,
            |bytes_downloaded, total_bytes| {
                self.set_phase(UpdaterPhase::Downloading {
                    version: version.clone(),
                    bytes_downloaded,
                    total_bytes,
                });
            },
        ) {
            Ok(p) => p,
            Err(DownloadError::Cancelled) => {
                info!(tx_id = %tx_id, version = %version, "in-app update download cancelled by user");
                drop(tx_lease);
                let _ = fs::remove_dir_all(&tx_dir);
                self.set_phase(previous_phase);
                return;
            }
            Err(err) => {
                warn!(tx_id = %tx_id, version = %version, error = %err, "in-app update download/verify failed");
                let _ = fs::write(tx_dir.join("state.txt"), "failed");
                self.set_phase(UpdaterPhase::Error {
                    message: err.to_string(),
                });
                return;
            }
        };

        self.set_phase(UpdaterPhase::Verifying {
            version: version.clone(),
        });

        let extracted = match PinnedReadFileGuard::open_verified(&verified_path)
            .and_then(|pin| pin.read_all_capped(MAX_RELEASE_ARCHIVE_BYTES))
            .map_err(|e| format!("Could not read downloaded update archive: {e}"))
            .and_then(|zip_bytes| {
                verify_bytes_sha256(&zip_bytes, &expected_sha).map_err(|e| e.to_string())?;
                extract_verified_zip_bytes(&zip_bytes).map_err(|e| e.to_string())
            }) {
            Ok(files) => files,
            Err(err) => {
                warn!(tx_id = %tx_id, error = %err, "verified update archive validation/extraction failed");
                let _ = fs::write(tx_dir.join("state.txt"), "failed");
                self.set_phase(UpdaterPhase::Error {
                    message: format!("Update archive failed verification: {err}"),
                });
                return;
            }
        };

        let Some(maint_file) = extracted
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(MAINTENANCE_EXE_NAME))
        else {
            let _ = fs::write(tx_dir.join("state.txt"), "failed");
            self.set_phase(UpdaterPhase::Error {
                message: "Verified update archive is missing wisp-maintenance.exe.".into(),
            });
            return;
        };
        let _ = fs::write(tx_dir.join("state.txt"), "verified");

        let Some(target_dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        else {
            let _ = fs::write(tx_dir.join("state.txt"), "failed");
            self.set_phase(UpdaterPhase::Error {
                message: "Could not determine Wisp installation directory.".into(),
            });
            return;
        };
        let target_dir = match validate_install_dir_path(&target_dir) {
            Ok(valid) => valid,
            Err(err) => {
                let _ = fs::write(tx_dir.join("state.txt"), "failed");
                self.set_phase(UpdaterPhase::Error {
                    message: err.to_string(),
                });
                return;
            }
        };
        let Some(target_dir_ntfs_id) = query_ntfs_object_id(&target_dir) else {
            let _ = fs::write(tx_dir.join("state.txt"), "failed");
            self.set_phase(UpdaterPhase::Error {
                message: "Could not verify installation directory NTFS identity.".into(),
            });
            return;
        };

        if !is_dir_writable(&target_dir) {
            let stage_dir = tx_dir.join("stage");
            if let Err(err) = create_private_dir(&stage_dir, true).and_then(|()| {
                for f in &extracted {
                    write_file_atomic_same_volume(&stage_dir.join(f.name), &f.bytes)?;
                }
                Ok(())
            }) {
                let _ = fs::write(tx_dir.join("state.txt"), "failed");
                self.set_phase(UpdaterPhase::Error {
                    message: format!("Could not stage verified update files: {err}"),
                });
                return;
            }
            info!(
                dir = %target_dir.display(),
                stage = %stage_dir.display(),
                "install folder is not writable; opening verified update folder"
            );
            (self.on_open_folder)(&stage_dir);
            self.set_phase(UpdaterPhase::ReadyInFolder {
                version,
                folder_path: stage_dir,
                message: "Install folder is read-only. Copy the verified files from the opened folder after closing Wisp."
                    .into(),
            });
            return;
        }

        let target_classification = match classify_install_dir(&target_dir) {
            Ok(c) => c,
            Err(err) => {
                let _ = fs::write(tx_dir.join("state.txt"), "failed");
                self.set_phase(UpdaterPhase::Error {
                    message: err.to_string(),
                });
                return;
            }
        };
        let expected_install_id = match target_classification {
            InstallClassification::NativeInstalled(r) => Some(r.install_id),
            InstallClassification::LegacyInno { .. } | InstallClassification::PortableOnly => None,
            InstallClassification::Inconsistent { reason } => {
                let _ = fs::write(tx_dir.join("state.txt"), "failed");
                self.set_phase(UpdaterPhase::Error {
                    message: format!(
                        "Installation in '{}' is inconsistent ({reason}). Re-run Wisp Setup with --repair before updating.",
                        target_dir.display()
                    ),
                });
                return;
            }
            InstallClassification::ForeignNonEmpty { sample_entry } => {
                let _ = fs::write(tx_dir.join("state.txt"), "failed");
                self.set_phase(UpdaterPhase::Error {
                    message: format!(
                        "Refusing in-place update because unrelated entry '{sample_entry}' is present in '{}'.",
                        target_dir.display()
                    ),
                });
                return;
            }
            InstallClassification::FreshEmpty => {
                let _ = fs::write(tx_dir.join("state.txt"), "failed");
                self.set_phase(UpdaterPhase::Error {
                    message: "Cannot run in-place update on an empty folder.".into(),
                });
                return;
            }
        };
        let Ok((previous_exe_sha256, _)) = sha256_hex_file(&target_dir.join(PRIMARY_EXE_NAME))
        else {
            let _ = fs::write(tx_dir.join("state.txt"), "failed");
            self.set_phase(UpdaterPhase::Error {
                message: "Could not verify current wisp.exe SHA-256 before update handoff.".into(),
            });
            return;
        };
        let channel = match expected.track {
            UpdateTrack::Stable => "stable".to_string(),
            UpdateTrack::Nightly => "nightly".to_string(),
        };

        let staged = StagedUpdate {
            tx_id,
            channel,
            wave: None,
            version,
            published_at: expected.published_at.clone(),
            tx_dir: tx_dir.clone(),
            expected_zip_sha256: expected_sha,
            attestation_jws: expected.attestation_jws.clone(),
            expected_install_id,
            previous_exe_sha256,
            target_dir,
            target_dir_ntfs_id,
            maint_bytes: maint_file.bytes.clone(),
            expected_maint_sha256: maint_file.sha256.clone(),
            launcher_lease: Arc::new(Mutex::new(Some(tx_lease))),
        };
        *self
            .staged_update
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(staged.clone());

        if let Err(err) = self.apply_staged_update_safely(&staged) {
            let _ = fs::write(tx_dir.join("state.txt"), "failed");
            warn!(error = %err, "failed applying staged update safely");
            self.clear_staged_update();
            self.set_phase(UpdaterPhase::Error { message: err });
        }
    }
}

impl Drop for UpdateManager {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_release(tag: &str, prerelease: bool, with_assets: bool) -> GhRelease {
        let ver = tag.trim_start_matches('v');
        let assets = if with_assets {
            vec![
                GhAsset {
                    name: format!("Wisp-v{ver}-win64.zip"),
                    size: 10_000_000,
                },
                GhAsset {
                    name: "SHA256SUMS.txt".into(),
                    size: 256,
                },
            ]
        } else {
            vec![]
        };
        GhRelease {
            tag_name: tag.into(),
            draft: false,
            prerelease,
            published_at: "2026-12-28T06:00:00Z".into(),
            html_url: format!("https://github.com/Wisp-Replay/wisp-replay/releases/tag/{tag}"),
            body: format!("Notes for {tag}"),
            assets,
        }
    }

    #[test]
    fn trusted_urls_accept_only_wisp_replay_and_github_cdn() {
        assert!(is_trusted_release_asset_url(&expected_installer_url(
            "0.2.0"
        )));
        assert!(is_trusted_release_asset_url(&expected_portable_url(
            "0.2.0"
        )));
        assert!(is_trusted_release_asset_url(&expected_checksums_url(
            "0.1.0-nightly.20261228.5"
        )));
        assert!(is_trusted_release_asset_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123"
        ));
        assert!(is_trusted_release_asset_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/456"
        ));
        assert!(!is_trusted_release_asset_url(
            "https://github.com/untrusted-org/other-repo/releases/download/v0.2.0/Wisp-Setup-v0.2.0-win64.exe"
        ));
        assert!(!is_trusted_release_asset_url(
            "https://evil.example/Wisp-Setup-v0.2.0-win64.exe"
        ));
    }

    #[test]
    fn semver_ordering_handles_stable_and_prerelease() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
        assert!(is_newer_version("0.2.0-beta.2", "0.2.0-beta.10"));
        assert!(is_newer_version(
            "0.1.0-nightly.20261227.2",
            "0.1.0-nightly.20261227.10"
        ));
        assert!(is_newer_version("0.1.0-beta.2", "0.1.0-nightly.20261227.1"));
        assert!(is_newer_version("0.1.0-nightly.20261227.10", "0.1.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0-nightly.20261227.1"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(is_preview_tag("v0.1.0-preview.20261227.5"));
        assert!(!is_preview_tag("v0.1.0-nightly.20261227.5"));
        assert!(!is_preview_tag("v0.1.0-beta.2"));
    }

    #[test]
    fn evaluate_releases_handles_nightly_upgrades_stable_switch_and_missing_stable() {
        let releases = vec![
            mk_release("v0.1.0-preview.20261228.99", true, true),
            mk_release("v0.1.0-nightly.20261228.6", true, false), // incomplete assets -> skipped
            mk_release("v0.1.0-nightly.20261228.5", true, true),
            mk_release("v0.1.0-nightly.20261227.4", true, true),
        ];

        // Nightly 20261227.4 -> 20261228.5 offers UpdateAvailable (skips preview and incomplete .6)
        let res =
            evaluate_github_releases("0.1.0-nightly.20261227.4", UpdateTrack::Nightly, &releases);
        assert_eq!(res.phase, UpdaterPhase::UpdateAvailable);
        assert_eq!(
            res.release.as_ref().map(|r| r.version.as_str()),
            Some("0.1.0-nightly.20261228.5")
        );

        // Already on 20261228.5 -> UpToDate
        let same =
            evaluate_github_releases("0.1.0-nightly.20261228.5", UpdateTrack::Nightly, &releases);
        assert_eq!(same.phase, UpdaterPhase::UpToDate);
        assert!(same.release.is_none());

        // Switching to Stable when no stable release exists yet -> NoReleasePublished
        let no_stable =
            evaluate_github_releases("0.1.0-nightly.20261228.5", UpdateTrack::Stable, &releases);
        assert!(matches!(
            no_stable.phase,
            UpdaterPhase::NoReleasePublished { .. }
        ));

        // Once Stable 0.1.0 exists, 0.2.0-nightly.1 on Stable track offers SwitchToStable
        let with_stable = vec![
            mk_release("v0.2.0-nightly.20261229.1", true, true),
            mk_release("v0.1.0", false, true),
        ];
        let switch = evaluate_github_releases(
            "0.2.0-nightly.20261229.1",
            UpdateTrack::Stable,
            &with_stable,
        );
        assert_eq!(switch.phase, UpdaterPhase::SwitchToStable);
        assert_eq!(
            switch.release.as_ref().map(|r| r.version.as_str()),
            Some("0.1.0")
        );
    }

    #[test]
    fn parse_sha256sums_handles_binary_marker_and_ignores_malformed_lines() {
        let valid_sha = "a".repeat(64);
        let sums = format!(
            "\nnot-a-hash  Wisp-v0.1.0-win64.zip\n{valid_sha}  *Wisp-v0.1.0-nightly.20261228.5-win64.zip\n"
        );
        assert_eq!(
            parse_sha256sums_for(&sums, "Wisp-v0.1.0-nightly.20261228.5-win64.zip"),
            Some(valid_sha)
        );
        assert_eq!(parse_sha256sums_for(&sums, "Wisp-v0.1.0-win64.zip"), None);
    }

    struct FakeHelperSession {
        alive: bool,
        arm_err: Option<String>,
        go_res: Option<Result<(), GoDeliveryError>>,
    }

    impl HelperHandoffSession for FakeHelperSession {
        type Output = ();
        fn is_child_alive(&mut self) -> bool {
            self.alive
        }
        fn arm(&mut self, _child_pids: &[u32], _timeout: Duration) -> Result<(), String> {
            match self.arm_err.take() {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
        fn authorize_armed_go(mut self) -> Result<Self::Output, GoDeliveryError> {
            self.go_res.take().unwrap_or(Ok(()))
        }
        fn abort(self) {}
    }

    #[test]
    fn handoff_recovers_on_inert_exit_and_locks_on_ambiguous_go() {
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(replay_core::EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        let handle_bg = handle.clone();
        let responder = thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    replay_core::EngineCommand::PrepareMaintenanceShutdown { seq, request_id } => {
                        handle_bg.set_maintenance_locked(true);
                        let _ = handle_bg.complete_maintenance_prepare(
                            seq,
                            request_id,
                            MaintenanceShutdownResponse::Accepted,
                        );
                    }
                    replay_core::EngineCommand::CancelMaintenanceShutdown { .. } => {
                        handle_bg.set_maintenance_locked(false);
                    }
                    replay_core::EngineCommand::CommitMaintenanceShutdown { .. } => {}
                    replay_core::EngineCommand::Shutdown => break,
                    _ => {}
                }
            }
        });
        let gate = Mutex::new(ChildWindowGate::default());

        let (resp, lease_id) =
            handle.prepare_maintenance_shutdown_lease(101, Duration::from_secs(2));
        assert_eq!(resp, MaintenanceShutdownResponse::Accepted);
        let res = execute_checked_helper_reservation_handoff(
            &handle,
            &gate,
            None,
            lease_id,
            || false,
            FakeHelperSession {
                alive: true,
                arm_err: None,
                go_res: Some(Err(GoDeliveryError::HelperExitedInert("exited".into()))),
            },
        );
        assert_eq!(res, Err(HandoffFailure::Recovered("exited".into())));
        assert!(!handle.is_maintenance_locked());
        assert!(!gate.lock().unwrap().locked);

        let (resp2, lease_id2) =
            handle.prepare_maintenance_shutdown_lease(202, Duration::from_secs(2));
        assert_eq!(resp2, MaintenanceShutdownResponse::Accepted);
        let res2 = execute_checked_helper_reservation_handoff(
            &handle,
            &gate,
            None,
            lease_id2,
            || false,
            FakeHelperSession {
                alive: true,
                arm_err: None,
                go_res: Some(Err(GoDeliveryError::Ambiguous("broken pipe".into()))),
            },
        );
        assert_eq!(
            res2,
            Err(HandoffFailure::AmbiguousNeedsExit("broken pipe".into()))
        );
        assert!(handle.is_maintenance_locked());
        assert!(gate.lock().unwrap().committed);
        let _ = handle.send(replay_core::EngineCommand::Shutdown);
        let _ = responder.join();
    }
}
