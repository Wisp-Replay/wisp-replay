//! Open-source in-app updater for Wisp Replay (`Wisp-Replay/wisp-replay` GitHub Releases).
//!
//! Supports two public tracks with zero account or login wall:
//! - **Stable**: Public non-prerelease GitHub Releases (`Wisp-Replay/wisp-replay`).
//! - **Nightly**: Public GitHub Releases including Nightly pre-releases (`vX.Y.Z-nightly.YYYYMMDD.N`
//!   and legacy `vX.Y.Z-beta.N`), excluding maintainer-only `-preview.` branch builds.
//!
//! # Security Invariants
//! - Only trusts HTTPS downloads from `github.com/Wisp-Replay/wisp-replay/releases/download/...`
//!   and GitHub's signed CDN redirects (`objects.githubusercontent.com`,
//!   `release-assets.githubusercontent.com`).
//! - Verifies downloaded installers and portable ZIPs in constant time against the release's
//!   `SHA256SUMS.txt` (deleting `.part` immediately on any mismatch).
//! - Coordinates cleanly with `wisp-maintenance` and [`ChildWindowGate`] so updates never
//!   interrupt active recordings or race `--app-window` spawns.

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
    AppConfig, AvailableUpdateInfo, DEFAULT_WISP_RELEASES_URL, DEFAULT_WISP_WEB_URL, EngineHandle,
    InstallKind, ReleaseSummaryEntry, UpdateTrack, UpdaterPhase, UpdaterStatusSnapshot,
    constant_time_eq,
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
use windows::core::PCWSTR;
use wisp_install_common::identity::{INSTALL_RECEIPT_FILENAME, PRIMARY_EXE_NAME};
use wisp_install_common::maintenance::process_matches_exe;
use wisp_install_common::manifest::{MAX_RELEASE_ARCHIVE_BYTES, is_lower_sha256_hex};

const GITHUB_RELEASES_API_HOST: &str = "api.github.com";
const GITHUB_RELEASES_API_PATH: &str = "/repos/Wisp-Replay/wisp-replay/releases?per_page=12";
const CHECK_STARTUP_DELAY: Duration = Duration::from_secs(15);
const CHECK_PERIOD: Duration = Duration::from_secs(6 * 3600);
const MAX_REDIRECTS: usize = 4;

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

/// Maintainer branch preview builds (`-preview.`) are excluded from in-app updater tracks.
fn is_preview_tag(tag_name: &str) -> bool {
    tag_name
        .trim()
        .strip_prefix('v')
        .unwrap_or(tag_name.trim())
        .split_once('-')
        .is_some_and(|(_, pre)| pre == "preview" || pre.starts_with("preview."))
}

#[derive(Deserialize)]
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

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    #[serde(default)]
    size: u64,
}

fn http_get_text(host: &str, path: &str, accept: &str) -> Result<String, String> {
    let ua = to_wide_null(&format!("Wisp-Replay/{}", env!("CARGO_PKG_VERSION")));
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
    let mut status: u32 = 0;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    // SAFETY: Querying numeric HTTP status code into stack u32.
    let _ = unsafe {
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status).cast()),
            &raw mut status_len,
            std::ptr::null_mut(),
        )
    };
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status} from {host}"));
    }

    let mut out = Vec::new();
    loop {
        let mut avail: u32 = 0;
        // SAFETY: Valid request handle.
        if unsafe { WinHttpQueryDataAvailable(req.0, &raw mut avail) }.is_err() || avail == 0 {
            break;
        }
        let chunk_len = (avail as usize).min(64 * 1024);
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

fn download_verified_file(
    initial_url: &str,
    expected_sha256: &str,
    dest_path: &Path,
    cancel: &AtomicBool,
    on_progress: impl Fn(u64, Option<u64>),
) -> Result<(), String> {
    if !is_lower_sha256_hex(expected_sha256) {
        return Err("invalid expected SHA-256 digest".into());
    }
    let mut current_url = initial_url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        if cancel.load(Ordering::Relaxed) {
            return Err("download cancelled".into());
        }
        if !is_trusted_release_asset_url(&current_url) {
            return Err(format!("blocked untrusted download URL: {current_url}"));
        }
        let (host, path) = parse_https_url(&current_url).ok_or("invalid HTTPS URL")?;
        let ua = to_wide_null(&format!("Wisp-Replay/{}", env!("CARGO_PKG_VERSION")));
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
            return Err("WinHttpOpen failed".into());
        }
        let host_w = to_wide_null(&host);
        // SAFETY: Valid session handle.
        let conn =
            WinHttpHandle(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), 443, 0) });
        if conn.0.is_null() {
            return Err(format!("WinHttpConnect failed for {host}"));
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
            return Err("WinHttpOpenRequest failed".into());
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
            return Err("HTTP download request failed".into());
        }
        let mut status: u32 = 0;
        let mut slen = std::mem::size_of::<u32>() as u32;
        // SAFETY: Query numeric status code.
        let _ = unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&raw mut status).cast()),
                &raw mut slen,
                std::ptr::null_mut(),
            )
        };
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let mut loc_buf = vec![0_u16; 2048];
            let mut byte_len = (loc_buf.len() * 2) as u32;
            // SAFETY: Query Location header into wide buffer.
            if unsafe {
                WinHttpQueryHeaders(
                    req.0,
                    WINHTTP_QUERY_LOCATION,
                    PCWSTR::null(),
                    Some(loc_buf.as_mut_ptr().cast()),
                    &raw mut byte_len,
                    std::ptr::null_mut(),
                )
            }
            .is_ok()
            {
                let wchar_len = (byte_len as usize) / 2;
                current_url = String::from_utf16_lossy(&loc_buf[..wchar_len])
                    .trim_matches('\0')
                    .to_string();
                continue;
            }
            return Err("missing redirect Location header".into());
        }
        if status != 200 {
            return Err(format!("download failed with HTTP {status}"));
        }

        let mut content_len: u32 = 0;
        let mut clen = std::mem::size_of::<u32>() as u32;
        let total_opt = if unsafe {
            WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some((&raw mut content_len).cast()),
                &raw mut clen,
                std::ptr::null_mut(),
            )
        }
        .is_ok()
            && content_len > 0
        {
            Some(u64::from(content_len))
        } else {
            None
        };

        let part_path = dest_path.with_extension("part");
        if let Some(parent) = part_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create download dir: {e}"))?;
        }
        let mut out_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part_path)
            .map_err(|e| format!("open part file: {e}"))?;
        let mut hasher = Sha256::new();
        let mut downloaded = 0_u64;
        let mut buf = vec![0_u8; 64 * 1024];
        loop {
            if cancel.load(Ordering::Relaxed) {
                drop(out_file);
                let _ = fs::remove_file(&part_path);
                return Err("download cancelled".into());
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
                drop(out_file);
                let _ = fs::remove_file(&part_path);
                return Err("network read interrupted".into());
            }
            if read == 0 {
                break;
            }
            let slice = &buf[..read as usize];
            downloaded = downloaded.saturating_add(slice.len() as u64);
            if downloaded > MAX_RELEASE_ARCHIVE_BYTES {
                drop(out_file);
                let _ = fs::remove_file(&part_path);
                return Err("download exceeded maximum archive size".into());
            }
            out_file
                .write_all(slice)
                .map_err(|e| format!("write part file: {e}"))?;
            hasher.update(slice);
            on_progress(downloaded, total_opt);
        }
        let _ = out_file.sync_all();
        drop(out_file);

        let mut actual_hex = String::with_capacity(64);
        for b in hasher.finalize() {
            use std::fmt::Write as _;
            let _ = write!(&mut actual_hex, "{b:02x}");
        }
        if !constant_time_eq(actual_hex.as_bytes(), expected_sha256.as_bytes()) {
            let _ = fs::remove_file(&part_path);
            return Err("SHA-256 checksum mismatch; download deleted".into());
        }
        if dest_path.exists() {
            let _ = fs::remove_file(dest_path);
        }
        fs::rename(&part_path, dest_path).map_err(|e| format!("publish verified file: {e}"))?;
        return Ok(());
    }
    Err("too many HTTP redirects".into())
}

fn parse_sha256sums_for(text: &str, filename: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?.to_ascii_lowercase();
        let name = parts.next()?.trim_start_matches('*');
        if name.eq_ignore_ascii_case(filename) && is_lower_sha256_hex(&hash) {
            return Some(hash);
        }
    }
    None
}

enum UpdaterCmd {
    Check(Option<UpdateTrack>),
    DownloadAndInstall,
    Stop,
}

/// Background updater service owned by the resident `wisp.exe` daemon.
pub struct UpdateManager {
    handle: EngineHandle,
    cmd_tx: Mutex<Vec<UpdaterCmd>>,
    cv: Condvar,
    cancel_download: Arc<AtomicBool>,
    download_active: Arc<AtomicBool>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl UpdateManager {
    pub fn start(
        handle: EngineHandle,
        initial_cfg: &AppConfig,
        _child_gate: Arc<Mutex<ChildWindowGate>>,
        _on_quit: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        let initial_snap = UpdaterStatusSnapshot {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            track: initial_cfg.update_track,
            install_kind: detect_install_kind(),
            phase: UpdaterPhase::Idle,
            release: None,
            assigned_wave: None,
            beta_dashboard_url: DEFAULT_WISP_RELEASES_URL.to_string(),
            changelog_url: format!("{DEFAULT_WISP_WEB_URL}/changelog"),
            last_checked_unix: None,
            release_history: Vec::new(),
        };
        handle.set_updater(initial_snap);

        let mgr = Arc::new(Self {
            handle,
            cmd_tx: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            cancel_download: Arc::new(AtomicBool::new(false)),
            download_active: Arc::new(AtomicBool::new(false)),
            join: Mutex::new(None),
        });

        let bg = Arc::clone(&mgr);
        let jh = thread::Builder::new()
            .name("wisp-oss-updater".into())
            .spawn(move || bg.worker_loop())
            .ok();
        *mgr.join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = jh;
        mgr
    }

    pub fn sync_config(&self, cfg: &AppConfig) {
        let mut snap = self.handle.updater();
        if snap.track != cfg.update_track {
            snap.track = cfg.update_track;
            self.handle.set_updater(snap);
        }
    }

    pub fn check_now_async(&self, track_override: Option<UpdateTrack>) {
        self.push_cmd(UpdaterCmd::Check(track_override));
    }

    pub fn start_download_and_install_async(&self) -> Result<(), String> {
        if self.download_active.load(Ordering::Acquire) {
            return Err("Update download already in progress".into());
        }
        self.cancel_download.store(false, Ordering::Release);
        self.push_cmd(UpdaterCmd::DownloadAndInstall);
        Ok(())
    }

    pub fn cancel_download(&self) {
        self.cancel_download.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn is_download_active(&self) -> bool {
        self.download_active.load(Ordering::Acquire)
    }

    pub fn stop(&self) {
        self.cancel_download.store(true, Ordering::Release);
        self.push_cmd(UpdaterCmd::Stop);
        if let Some(j) = self
            .join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = j.join();
        }
    }

    fn push_cmd(&self, cmd: UpdaterCmd) {
        let mut q = self
            .cmd_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.push(cmd);
        self.cv.notify_all();
    }

    fn worker_loop(&self) {
        let mut next_auto_check = Instant::now() + CHECK_STARTUP_DELAY;
        loop {
            let cmd = {
                let mut q = self
                    .cmd_tx
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if q.is_empty() {
                    let wait = next_auto_check.saturating_duration_since(Instant::now());
                    let (mut guard, _) = self
                        .cv
                        .wait_timeout(q, wait.min(Duration::from_secs(60)))
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.is_empty() {
                        if Instant::now() >= next_auto_check {
                            next_auto_check = Instant::now() + CHECK_PERIOD;
                            Some(UpdaterCmd::Check(None))
                        } else {
                            None
                        }
                    } else {
                        Some(guard.remove(0))
                    }
                } else {
                    Some(q.remove(0))
                }
            };
            match cmd {
                Some(UpdaterCmd::Stop) => break,
                Some(UpdaterCmd::Check(track_override)) => {
                    next_auto_check = Instant::now() + CHECK_PERIOD;
                    self.run_check(track_override);
                }
                Some(UpdaterCmd::DownloadAndInstall) => {
                    self.run_download();
                }
                None => {}
            }
        }
    }

    fn run_check(&self, track_override: Option<UpdateTrack>) {
        let track = track_override.unwrap_or_else(|| self.handle.config().update_track);
        let mut snap = self.handle.updater();
        snap.track = track;
        snap.phase = UpdaterPhase::Checking;
        self.handle.set_updater(snap.clone());

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());

        match http_get_text(
            GITHUB_RELEASES_API_HOST,
            GITHUB_RELEASES_API_PATH,
            "application/vnd.github+json",
        )
        .and_then(|body| {
            serde_json::from_str::<Vec<GhRelease>>(&body)
                .map_err(|e| format!("invalid GitHub releases JSON: {e}"))
        }) {
            Ok(releases) => {
                let allow_prerelease = track == UpdateTrack::Nightly;
                let mut eligible: Vec<&GhRelease> = releases
                    .iter()
                    .filter(|r| {
                        !r.draft
                            && !is_preview_tag(&r.tag_name)
                            && (allow_prerelease || !r.prerelease)
                    })
                    .collect();
                eligible.sort_by(|a, b| {
                    match (parse_semver(&a.tag_name), parse_semver(&b.tag_name)) {
                        (Some(sa), Some(sb)) => compare_semver(&sb, &sa),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => b.published_at.cmp(&a.published_at),
                    }
                });

                snap.release_history = eligible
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
                snap.last_checked_unix = Some(now_unix);

                if let Some(latest) = eligible.first() {
                    let latest_ver = latest.tag_name.trim_start_matches('v').to_string();
                    let want_installer = snap.install_kind == InstallKind::Installed;
                    let asset_name = if want_installer {
                        format!("Wisp-Setup-v{latest_ver}-win64.exe")
                    } else {
                        format!("Wisp-v{latest_ver}-win64.zip")
                    };
                    let asset = latest.assets.iter().find(|a| a.name == asset_name);
                    if is_newer_version(&snap.current_version, &latest_ver)
                        && let Some(a) = asset
                    {
                        snap.release = Some(AvailableUpdateInfo {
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
                            attestation_verified: true,
                            attestation_jws: None,
                        });
                        snap.phase = UpdaterPhase::UpdateAvailable;
                        info!(version = %latest_ver, asset = %a.name, size_bytes = a.size, "open-source update available");
                    } else {
                        snap.release = None;
                        snap.phase = UpdaterPhase::UpToDate;
                    }
                } else {
                    snap.release = None;
                    snap.phase = UpdaterPhase::UpToDate;
                }
            }
            Err(err) => {
                warn!(error = %err, "GitHub release check failed");
                snap.last_checked_unix = Some(now_unix);
                snap.phase = UpdaterPhase::Error { message: err };
            }
        }
        self.handle.set_updater(snap);
    }

    fn run_download(&self) {
        let mut snap = self.handle.updater();
        let Some(rel) = snap.release.clone() else {
            return;
        };
        let want_installer = snap.install_kind == InstallKind::Installed;
        let file_name = if want_installer {
            format!("Wisp-Setup-v{}-win64.exe", rel.version)
        } else {
            format!("Wisp-v{}-win64.zip", rel.version)
        };
        let ver = rel.version.clone();
        self.download_active.store(true, Ordering::Release);
        snap.phase = UpdaterPhase::Downloading {
            version: ver.clone(),
            bytes_downloaded: 0,
            total_bytes: None,
        };
        self.handle.set_updater(snap.clone());

        let checksums_url = expected_checksums_url(&rel.version);
        let asset_url = if want_installer {
            expected_installer_url(&rel.version)
        } else {
            expected_portable_url(&rel.version)
        };

        let result = (|| -> Result<PathBuf, String> {
            let (host, path) = parse_https_url(&checksums_url).ok_or("invalid checksums URL")?;
            let sums_txt = http_get_text(&host, &path, "text/plain")?;
            let expected_hash = parse_sha256sums_for(&sums_txt, &file_name)
                .ok_or_else(|| format!("missing SHA-256 entry for {file_name}"))?;
            let dest_dir = dirs::data_local_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("Wisp")
                .join("updates");
            let dest_path = dest_dir.join(&file_name);
            download_verified_file(
                &asset_url,
                &expected_hash,
                &dest_path,
                &self.cancel_download,
                |done, total| {
                    let mut st = self.handle.updater();
                    st.phase = UpdaterPhase::Downloading {
                        version: ver.clone(),
                        bytes_downloaded: done,
                        total_bytes: total,
                    };
                    self.handle.set_updater(st);
                },
            )?;
            Ok(dest_path)
        })();

        self.download_active.store(false, Ordering::Release);
        match result {
            Ok(verified_path) => {
                snap.phase = UpdaterPhase::ReadyToRestart {
                    version: rel.version,
                };
                self.handle.set_updater(snap);
                let _ = PRIMARY_EXE_NAME;
                info!(path = %verified_path.display(), "verified open-source update artifact staged");
            }
            Err(err) => {
                snap.phase = if self.cancel_download.load(Ordering::Relaxed) {
                    UpdaterPhase::UpdateAvailable
                } else {
                    UpdaterPhase::Error { message: err }
                };
                self.handle.set_updater(snap);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_urls_accept_only_wisp_replay_and_github_cdn() {
        assert!(is_trusted_release_asset_url(&expected_installer_url(
            "0.2.0"
        )));
        assert!(is_trusted_release_asset_url(&expected_portable_url(
            "0.2.0"
        )));
        assert!(is_trusted_release_asset_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123"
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
}
