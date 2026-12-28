//! Strictly opt-in Wisp Account sign-in (RFC 8252 PKCE `S256` in the user's default browser)
//! and verified Closed Beta companion add-on installer (`Wisp-Analytics-Setup-*.exe --addon-only`).
//!
//! # Privacy & Security Invariants
//! - **Zero network traffic when signed out:** Nothing runs on startup or in the background tray
//!   daemon. Network calls occur ONLY inside the on-demand `--app-window` UI when the user
//!   explicitly clicks **Sign In**, **Refresh**, or **Install**.
//! - **Zero plaintext tokens on disk:** Tokens live strictly in `%LOCALAPPDATA%\Wisp\auth.dpapi`
//!   encrypted with user-scoped Windows DPAPI (`CryptProtectData` with `CRYPTPROTECT_UI_FORBIDDEN`)
//!   using the shared entropy `wisp-desktop-auth-tokens-v1`, so any installed companion shares the
//!   session cleanly without asking the user to sign in twice.
//! - **Strict host & SHA-256 verification:** Presigned downloads are restricted to HTTPS on
//!   `*.r2.cloudflarestorage.com` (or explicit loopback test overrides) and verified in constant
//!   time against `addon_installer_sha256` before invoking the standalone `--addon-only` installer.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use replay_core::{
    AccountAddonSnapshot, AccountAddonState, DEFAULT_WISP_API_URL, DEFAULT_WISP_APP_URL,
    constant_time_eq,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, CRYPT_INTEGER_BLOB,
    CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows_core::PCWSTR;
use wisp_ipc::{PROTOCOL_VERSION, discover_extensions};

use crate::companion_ipc::default_extensions_dir;
use crate::tray::open_url_in_browser;
use crate::win32_util::to_wide_z;

const DPAPI_AUTH_ENTROPY: &[u8] = b"wisp-desktop-auth-tokens-v1";
const PKCE_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_JSON_BODY_BYTES: usize = 512 * 1024;
const MAX_ADDON_DOWNLOAD_BYTES: u64 = 160 * 1024 * 1024;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// On-disk storage paths strictly under `%LOCALAPPDATA%\Wisp\`, shared with installed companions.
#[derive(Clone, Debug)]
struct AuthStoragePaths {
    dir: PathBuf,
    device_id_path: PathBuf,
    auth_dpapi_path: PathBuf,
    license_token_path: PathBuf,
}

impl AuthStoragePaths {
    fn default_local() -> Self {
        let dir = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Wisp");
        Self {
            device_id_path: dir.join("device.id"),
            auth_dpapi_path: dir.join("auth.dpapi"),
            license_token_path: dir.join("license.token"),
            dir,
        }
    }
}

/// DPAPI-encrypted desktop session record persisted at `%LOCALAPPDATA%\Wisp\auth.dpapi`.
/// Field names match `wisp-analytics` so both apps seamlessly share one desktop sign-in.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct StoredAuthTokens {
    access_token: String,
    access_expires_at_unix: u64,
    refresh_token: String,
    refresh_expires_at_unix: u64,
    user_id: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default = "default_tier")]
    tier: String,
}

fn default_tier() -> String {
    "free".to_string()
}

#[derive(Clone, Debug, Deserialize)]
struct ApiUserV1 {
    id: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default = "default_tier")]
    tier: String,
}

#[derive(Clone, Debug, Deserialize)]
struct DesktopAuthTokenResponseV1 {
    access_token: String,
    #[serde(default = "default_access_ttl")]
    expires_in: u64,
    refresh_token: String,
    #[serde(default = "default_refresh_ttl")]
    refresh_expires_in: u64,
    user: ApiUserV1,
    #[serde(default)]
    license_token: String,
}

const fn default_access_ttl() -> u64 {
    900
}

const fn default_refresh_ttl() -> u64 {
    2_592_000
}

#[derive(Clone, Debug, Deserialize)]
struct AuthMeResponseV1 {
    user: ApiUserV1,
}

#[derive(Clone, Debug, Deserialize)]
struct LicenseTokenResponseV1 {
    #[serde(default)]
    license_token: String,
}

#[derive(Clone, Debug, Deserialize)]
struct BetaStatusResponseV1 {
    #[serde(default)]
    approved: bool,
    #[serde(default)]
    is_admin: bool,
    #[serde(default)]
    application_status: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct BetaFilesResponseV1 {
    #[serde(default)]
    addon_installer_url: Option<String>,
    #[serde(default)]
    addon_installer_sha256: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    wave: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct ApiErrorEnvelope {
    error: ApiErrorDetail,
}

#[derive(Clone, Debug, Deserialize)]
struct ApiErrorDetail {
    code: String,
    message: String,
}

#[derive(Clone, Debug)]
enum TokenRefreshError {
    SessionInvalid(String),
    Transient(String),
}

#[cfg(test)]
impl TokenRefreshError {
    fn into_message(self) -> String {
        match self {
            Self::SessionInvalid(msg) | Self::Transient(msg) => msg,
        }
    }
}

#[derive(Clone, Debug)]
struct AuthEndpoints {
    app_url: String,
    api_url: String,
    allow_loopback_http: bool,
}

impl AuthEndpoints {
    fn from_env() -> Self {
        let app_url = std::env::var("WISP_APP_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_WISP_APP_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        let api_url = std::env::var("WISP_API_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_WISP_API_URL.to_string())
            .trim_end_matches('/')
            .to_string();
        let allow_loopback_http =
            api_url.starts_with("http://127.0.0.1:") || api_url.starts_with("http://localhost:");
        Self {
            app_url,
            api_url,
            allow_loopback_http,
        }
    }

    fn beta_portal_url(&self) -> String {
        format!("{}/beta", self.app_url)
    }
}

/// Manager owning the opt-in Wisp Account sign-in and Closed Beta add-on installer inside
/// `--app-window`. Zero background threads or network calls run until the user clicks an action.
pub struct AccountAddonManager {
    paths: AuthStoragePaths,
    endpoints: AuthEndpoints,
    device_id: String,
    device_name: String,
    snapshot: Mutex<AccountAddonSnapshot>,
    refresh_lock: Mutex<()>,
    sign_in_cancel: Mutex<Option<(Arc<AtomicBool>, SocketAddr)>>,
}

impl AccountAddonManager {
    #[must_use]
    pub fn new() -> Arc<Self> {
        let paths = AuthStoragePaths::default_local();
        let endpoints = AuthEndpoints::from_env();
        let device_id = load_or_create_device_id(&paths.device_id_path);
        let device_name = sanitize_device_name(&std::env::var("COMPUTERNAME").unwrap_or_default());

        let mut initial = AccountAddonSnapshot {
            beta_portal_url: endpoints.beta_portal_url(),
            ..AccountAddonSnapshot::default()
        };
        if let Ok(Some(tokens)) = load_stored_tokens(&paths.auth_dpapi_path) {
            initial.signed_in = true;
            initial.access_checked = false;
            initial.state = AccountAddonState::SignedIn;
            initial.email = tokens.email;
            initial.display_name = tokens.name;
            initial.status_message = None;
        }

        Arc::new(Self {
            paths,
            endpoints,
            device_id,
            device_name,
            snapshot: Mutex::new(initial),
            refresh_lock: Mutex::new(()),
            sign_in_cancel: Mutex::new(None),
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> AccountAddonSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn update_snapshot(&self, f: impl FnOnce(&mut AccountAddonSnapshot)) {
        let mut guard = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard);
    }

    pub fn cancel_sign_in(&self) {
        let active = self
            .sign_in_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some((flag, addr)) = active {
            flag.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(120));
        }
        self.update_snapshot(|s| {
            if matches!(s.state, AccountAddonState::SigningIn) {
                s.state = if s.signed_in {
                    AccountAddonState::SignedIn
                } else {
                    AccountAddonState::SignedOut
                };
                s.status_message = Some("Sign-in cancelled.".into());
            }
        });
    }

    /// Launch RFC 8252 PKCE browser sign-in (`app.wispreplay.com/auth/desktop`) on a worker thread.
    pub fn sign_in_async(self: &Arc<Self>) {
        self.cancel_sign_in();
        let pkce = match generate_pkce_s256() {
            Ok(p) => p,
            Err(err) => {
                self.update_snapshot(|s| {
                    s.state = AccountAddonState::Error {
                        message: format!("Could not initialize sign-in: {err}"),
                    };
                });
                return;
            }
        };

        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(err) => {
                self.update_snapshot(|s| {
                    s.state = AccountAddonState::Error {
                        message: format!("Could not bind local callback port: {err}"),
                    };
                });
                return;
            }
        };
        let Ok(addr) = listener.local_addr() else {
            return;
        };
        let redirect_uri = format!("http://127.0.0.1:{}/auth/callback", addr.port());
        let auth_url = format!(
            "{}/auth/desktop?code_challenge={}&code_challenge_method=S256&state={}&device_id={}&device_name={}&redirect_uri={}",
            self.endpoints.app_url,
            url_encode_component(&pkce.code_challenge),
            url_encode_component(&pkce.state),
            url_encode_component(&self.device_id),
            url_encode_component(&self.device_name),
            url_encode_component(&redirect_uri),
        );

        let cancel = Arc::new(AtomicBool::new(false));
        *self
            .sign_in_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((Arc::clone(&cancel), addr));

        self.update_snapshot(|s| {
            s.state = AccountAddonState::SigningIn;
            s.status_message = Some("Waiting for sign-in in your browser...".into());
        });

        open_url_in_browser(&auth_url);

        let mgr = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("wisp-pkce-signin".into())
            .spawn(move || {
                let res = wait_for_pkce_callback(listener, &pkce.state, &cancel);
                *mgr.sign_in_cancel
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

                match res {
                    Ok(code) => {
                        mgr.exchange_code_and_refresh(&code, &pkce.code_verifier, &redirect_uri);
                    }
                    Err(err) => {
                        if !cancel.load(Ordering::SeqCst) {
                            mgr.update_snapshot(|s| {
                                s.state = AccountAddonState::Error { message: err };
                            });
                        }
                    }
                }
            });
    }

    /// Refresh account profile, Closed Beta approval, and available add-on build metadata.
    pub fn refresh_status_async(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("wisp-beta-refresh".into())
            .spawn(move || {
                mgr.refresh_status_blocking();
            });
    }

    /// Download, SHA-256 verify, and silently install the standalone Closed Beta analytics add-on.
    pub fn install_beta_addon_async(self: &Arc<Self>) -> Result<(), String> {
        if self.snapshot().is_busy() {
            return Err("Another account or install action is already in progress.".into());
        }
        let mgr = Arc::clone(self);
        thread::Builder::new()
            .name("wisp-beta-addon-install".into())
            .spawn(move || {
                if let Err(err) = mgr.install_beta_addon_blocking() {
                    warn!(error = %err, "closed beta add-on install failed");
                    mgr.update_snapshot(|s| {
                        s.state = AccountAddonState::Error {
                            message: err.clone(),
                        };
                        s.status_message = Some(err);
                    });
                }
            })
            .map_err(|e| format!("failed spawning add-on installer thread: {e}"))?;
        Ok(())
    }

    /// Revoke session (best effort) and wipe local DPAPI tokens & license cache.
    pub fn sign_out_async(self: &Arc<Self>) {
        self.cancel_sign_in();
        let mgr = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("wisp-auth-signout".into())
            .spawn(move || {
                mgr.sign_out_blocking();
            });
    }

    fn sign_out_blocking(&self) {
        if let Ok(Some(tokens)) = load_stored_tokens(&self.paths.auth_dpapi_path) {
            let url = format!("{}/auth/revoke", self.endpoints.api_url);
            let body = serde_json::json!({
                "refresh_token": tokens.refresh_token,
                "device_id": self.device_id,
            });
            let _ = http_json_request(
                "POST",
                &url,
                Some(&tokens.access_token),
                Some(body.to_string().as_bytes()),
                self.endpoints.allow_loopback_http,
            );
        }
        self.clear_local_session_files();
        self.update_snapshot(|s| {
            *s = AccountAddonSnapshot {
                beta_portal_url: self.endpoints.beta_portal_url(),
                ..AccountAddonSnapshot::default()
            };
        });
    }

    fn clear_local_session_files(&self) {
        let _ = fs::remove_file(&self.paths.auth_dpapi_path);
        let _ = fs::remove_file(&self.paths.license_token_path);
    }

    fn sync_license_token_file(&self, license_token: &str) {
        let trimmed = license_token.trim();
        if trimmed.is_empty() {
            let _ = fs::remove_file(&self.paths.license_token_path);
        } else {
            let _ = atomic_write_bytes(&self.paths.license_token_path, trimmed.as_bytes());
        }
    }

    fn transition_signed_out(&self, message: String) {
        self.clear_local_session_files();
        self.update_snapshot(|s| {
            s.signed_in = false;
            s.access_checked = false;
            s.email = None;
            s.display_name = None;
            s.beta_approved = false;
            s.is_admin = false;
            s.application_status = None;
            s.addon_available = false;
            s.wave = None;
            s.addon_version = None;
            s.state = AccountAddonState::SignedOut;
            s.status_message = Some(message);
        });
    }

    fn exchange_code_and_refresh(&self, code: &str, code_verifier: &str, redirect_uri: &str) {
        self.update_snapshot(|s| {
            s.state = AccountAddonState::Checking;
            s.status_message = Some("Completing sign-in...".into());
        });

        let url = format!("{}/auth/token", self.endpoints.api_url);
        let payload = serde_json::json!({
            "grant_type": "authorization_code",
            "code": code,
            "code_verifier": code_verifier,
            "redirect_uri": redirect_uri,
            "device_id": self.device_id,
            "device_name": self.device_name,
        });

        let resp = match http_json_request(
            "POST",
            &url,
            None,
            Some(payload.to_string().as_bytes()),
            self.endpoints.allow_loopback_http,
        ) {
            Ok((200..=299, body)) => {
                match serde_json::from_slice::<DesktopAuthTokenResponseV1>(&body) {
                    Ok(parsed) => parsed,
                    Err(e) => {
                        self.set_error(format!("Invalid token response from server: {e}"));
                        return;
                    }
                }
            }
            Ok((status, body)) => {
                self.set_error(format_api_error(status, &body, "Sign-in exchange failed"));
                return;
            }
            Err(err) => {
                self.set_error(format!("Network error completing sign-in: {err}"));
                return;
            }
        };

        let now = unix_now_secs();
        let stored = StoredAuthTokens {
            access_token: resp.access_token,
            access_expires_at_unix: now.saturating_add(resp.expires_in),
            refresh_token: resp.refresh_token,
            refresh_expires_at_unix: now.saturating_add(resp.refresh_expires_in),
            user_id: resp.user.id,
            email: resp.user.email.clone(),
            name: resp.user.name.clone(),
            tier: resp.user.tier,
        };
        if let Err(err) = save_stored_tokens(&self.paths.auth_dpapi_path, &stored) {
            self.set_error(format!("Could not save encrypted session: {err}"));
            return;
        }
        self.sync_license_token_file(&resp.license_token);

        info!("signed into Wisp account via browser PKCE");
        self.refresh_status_blocking();
    }

    fn ensure_valid_access_token(&self) -> Result<StoredAuthTokens, TokenRefreshError> {
        self.ensure_access_token_inner(false)
    }

    fn force_refresh_access_token(&self) -> Result<StoredAuthTokens, TokenRefreshError> {
        self.ensure_access_token_inner(true)
    }

    fn ensure_access_token_inner(
        &self,
        force_refresh: bool,
    ) -> Result<StoredAuthTokens, TokenRefreshError> {
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tokens) = load_stored_tokens(&self.paths.auth_dpapi_path)
            .map_err(TokenRefreshError::Transient)?
        else {
            let _ = fs::remove_file(&self.paths.license_token_path);
            return Err(TokenRefreshError::SessionInvalid("Not signed in.".into()));
        };
        let now = unix_now_secs();
        if !force_refresh && tokens.access_expires_at_unix > now.saturating_add(60) {
            return Ok(tokens);
        }
        if tokens.refresh_expires_at_unix <= now {
            self.clear_local_session_files();
            return Err(TokenRefreshError::SessionInvalid(
                "Session expired. Please sign in again.".into(),
            ));
        }

        let url = format!("{}/auth/token", self.endpoints.api_url);
        let payload = serde_json::json!({
            "grant_type": "refresh_token",
            "refresh_token": tokens.refresh_token,
            "device_id": self.device_id,
        });
        let (status, body) = http_json_request(
            "POST",
            &url,
            None,
            Some(payload.to_string().as_bytes()),
            self.endpoints.allow_loopback_http,
        )
        .map_err(|e| {
            TokenRefreshError::Transient(format!("Network error refreshing session: {e}"))
        })?;
        if !(200..=299).contains(&status) {
            let msg = format_api_error(status, &body, "Session refresh failed");
            if status == 401 {
                self.clear_local_session_files();
                return Err(TokenRefreshError::SessionInvalid(msg));
            }
            return Err(TokenRefreshError::Transient(msg));
        }
        let refreshed: DesktopAuthTokenResponseV1 = serde_json::from_slice(&body)
            .map_err(|e| TokenRefreshError::Transient(format!("Invalid refresh response: {e}")))?;
        let now = unix_now_secs();
        let next = StoredAuthTokens {
            access_token: refreshed.access_token,
            access_expires_at_unix: now.saturating_add(refreshed.expires_in),
            refresh_token: refreshed.refresh_token,
            refresh_expires_at_unix: now.saturating_add(refreshed.refresh_expires_in),
            user_id: refreshed.user.id,
            email: refreshed.user.email,
            name: refreshed.user.name,
            tier: refreshed.user.tier,
        };
        save_stored_tokens(&self.paths.auth_dpapi_path, &next)
            .map_err(TokenRefreshError::Transient)?;
        self.sync_license_token_file(&refreshed.license_token);
        Ok(next)
    }

    fn authed_get(
        &self,
        path: &str,
        tokens: &mut StoredAuthTokens,
    ) -> Result<(u16, Vec<u8>), TokenRefreshError> {
        let url = format!("{}{}", self.endpoints.api_url, path);
        let (status, body) = http_json_request(
            "GET",
            &url,
            Some(&tokens.access_token),
            None,
            self.endpoints.allow_loopback_http,
        )
        .map_err(TokenRefreshError::Transient)?;
        if status != 401 {
            return Ok((status, body));
        }
        // Access token rejected early (e.g. clock skew or server restart): silently refresh once
        // before treating the desktop session as signed out.
        let refreshed = self.force_refresh_access_token()?;
        *tokens = refreshed;
        let (retry_status, retry_body) = http_json_request(
            "GET",
            &url,
            Some(&tokens.access_token),
            None,
            self.endpoints.allow_loopback_http,
        )
        .map_err(TokenRefreshError::Transient)?;
        if retry_status == 401 {
            self.clear_local_session_files();
            return Err(TokenRefreshError::SessionInvalid(format_api_error(
                401,
                &retry_body,
                "Session expired. Please sign in again.",
            )));
        }
        Ok((retry_status, retry_body))
    }

    fn refresh_status_blocking(&self) {
        self.update_snapshot(|s| {
            s.state = AccountAddonState::Checking;
            s.status_message = Some("Checking account & Closed Beta access...".into());
        });

        let mut tokens = match self.ensure_valid_access_token() {
            Ok(t) => t,
            Err(TokenRefreshError::SessionInvalid(err)) => {
                self.transition_signed_out(err);
                return;
            }
            Err(TokenRefreshError::Transient(err)) => {
                self.update_snapshot(|s| {
                    s.access_checked = true;
                    s.state = AccountAddonState::Error {
                        message: err.clone(),
                    };
                    s.status_message = Some(err);
                });
                return;
            }
        };

        let mut email = tokens.email.clone();
        let mut display_name = tokens.name.clone();

        match self.authed_get("/auth/me", &mut tokens) {
            Ok((200..=299, body)) => {
                if let Ok(me) = serde_json::from_slice::<AuthMeResponseV1>(&body) {
                    email = me.user.email.or(email);
                    display_name = me.user.name.or(display_name);
                }
            }
            Err(TokenRefreshError::SessionInvalid(err)) => {
                self.transition_signed_out(err);
                return;
            }
            _ => {}
        }

        // Refresh the signed offline license JWS so shared companions stay in sync with
        // entitlement downgrades/revocations, clearing stale tokens when absent.
        match self.authed_get("/license/token", &mut tokens) {
            Ok((200..=299, body)) => {
                if let Ok(lic) = serde_json::from_slice::<LicenseTokenResponseV1>(&body) {
                    self.sync_license_token_file(&lic.license_token);
                } else {
                    self.sync_license_token_file("");
                }
            }
            Err(TokenRefreshError::SessionInvalid(err)) => {
                self.transition_signed_out(err);
                return;
            }
            Ok((403, _)) => {
                self.sync_license_token_file("");
            }
            _ => {}
        }

        let beta_status = match self.authed_get("/beta/status", &mut tokens) {
            Ok((200..=299, body)) => serde_json::from_slice::<BetaStatusResponseV1>(&body).ok(),
            Err(TokenRefreshError::SessionInvalid(err)) => {
                self.transition_signed_out(err);
                return;
            }
            Err(TokenRefreshError::Transient(err)) => {
                self.update_snapshot(|s| {
                    s.access_checked = true;
                    s.state = AccountAddonState::Error {
                        message: format!("Network error checking Closed Beta status: {err}"),
                    };
                });
                return;
            }
            Ok((status, body)) => {
                self.update_snapshot(|s| {
                    s.access_checked = true;
                    s.state = AccountAddonState::Error {
                        message: format_api_error(
                            status,
                            &body,
                            "Could not read Closed Beta status",
                        ),
                    };
                });
                return;
            }
        };

        let beta_approved = beta_status.as_ref().is_some_and(|b| b.approved);
        let is_admin = beta_status.as_ref().is_some_and(|b| b.is_admin);
        let app_status = beta_status.and_then(|b| b.application_status);

        let mut wave = None;
        let mut addon_version = None;
        let mut addon_available = false;
        let mut note = None;

        if beta_approved {
            match self.authed_get("/beta/download/files", &mut tokens) {
                Ok((200..=299, body)) => {
                    if let Ok(files) = serde_json::from_slice::<BetaFilesResponseV1>(&body) {
                        wave = files.wave;
                        addon_version = files.version;
                        addon_available = files.addon_installer_url.is_some()
                            && files
                                .addon_installer_sha256
                                .as_deref()
                                .is_some_and(is_sha256_hex);
                        note = if addon_available {
                            None
                        } else {
                            files.note.or_else(|| {
                                Some("Closed Beta add-on build is not published yet.".into())
                            })
                        };
                    }
                }
                Err(TokenRefreshError::SessionInvalid(err)) => {
                    self.transition_signed_out(err);
                    return;
                }
                Err(TokenRefreshError::Transient(err)) => {
                    note = Some(format!(
                        "Network error querying Closed Beta downloads: {err}"
                    ));
                }
                Ok((403, _)) => {
                    note =
                        Some("Closed Beta downloads are not enabled for this account yet.".into());
                }
                Ok((status, body)) => {
                    note = Some(format_api_error(
                        status,
                        &body,
                        "Could not query Closed Beta downloads",
                    ));
                }
            }
        }

        self.update_snapshot(|s| {
            s.signed_in = true;
            s.access_checked = true;
            s.email = email;
            s.display_name = display_name;
            s.beta_approved = beta_approved;
            s.is_admin = is_admin;
            s.application_status = app_status;
            s.wave = wave;
            s.addon_version = addon_version;
            s.addon_available = addon_available;
            s.status_message = note;
            s.state = AccountAddonState::SignedIn;
        });
    }

    fn install_beta_addon_blocking(&self) -> Result<(), String> {
        self.update_snapshot(|s| {
            s.state = AccountAddonState::Checking;
            s.status_message = Some("Requesting signed Closed Beta add-on download...".into());
        });

        let mut tokens = match self.ensure_valid_access_token() {
            Ok(t) => t,
            Err(TokenRefreshError::SessionInvalid(err)) => {
                self.transition_signed_out(err.clone());
                return Err(err);
            }
            Err(TokenRefreshError::Transient(err)) => return Err(err),
        };
        let (status, body) = match self.authed_get("/beta/download/files", &mut tokens) {
            Ok(resp) => resp,
            Err(TokenRefreshError::SessionInvalid(err)) => {
                self.transition_signed_out(err.clone());
                return Err(err);
            }
            Err(TokenRefreshError::Transient(err)) => return Err(err),
        };
        if !(200..=299).contains(&status) {
            return Err(format_api_error(
                status,
                &body,
                "Closed Beta access is required to install Wisp Analytics",
            ));
        }

        let files: BetaFilesResponseV1 = serde_json::from_slice(&body)
            .map_err(|e| format!("Invalid beta files response: {e}"))?;
        let url = files.addon_installer_url.ok_or_else(|| {
            files.note.clone().unwrap_or_else(|| {
                "No verified standalone Wisp Analytics add-on build is published for your wave yet."
                    .into()
            })
        })?;
        let expected_sha = files
            .addon_installer_sha256
            .filter(|s| is_sha256_hex(s))
            .ok_or_else(|| "Server response did not include a valid SHA-256 digest.".to_string())?;
        let version = files.version.unwrap_or_else(|| "beta".to_string());
        let wave = files.wave.unwrap_or_else(|| "wave-1".to_string());

        if !is_allowed_addon_download_url(&url, self.endpoints.allow_loopback_http) {
            return Err("Rejected add-on download URL from untrusted host.".into());
        }

        let dl_dir = self.paths.dir.join("downloads");
        fs::create_dir_all(&dl_dir).map_err(|e| format!("create downloads dir failed: {e}"))?;
        let safe_ver: String = version
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            .collect();
        let part_path = dl_dir.join(format!("Wisp-Analytics-Setup-v{safe_ver}-win64.exe.part"));
        let final_path = dl_dir.join(format!("Wisp-Analytics-Setup-v{safe_ver}-win64.exe"));
        let _ = fs::remove_file(&part_path);
        let _ = fs::remove_file(&final_path);

        self.update_snapshot(|s| {
            s.state = AccountAddonState::Downloading {
                bytes_downloaded: 0,
                total_bytes: None,
            };
            s.status_message = Some(format!("Downloading Wisp Analytics v{version}..."));
        });

        let actual_sha = match download_to_file_and_hash(
            &url,
            &part_path,
            self.endpoints.allow_loopback_http,
            |downloaded, total| {
                self.update_snapshot(|s| {
                    s.state = AccountAddonState::Downloading {
                        bytes_downloaded: downloaded,
                        total_bytes: total,
                    };
                });
            },
        ) {
            Ok(sha) => sha,
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                return Err(err);
            }
        };

        self.update_snapshot(|s| {
            s.state = AccountAddonState::Verifying;
            s.status_message = Some("Verifying SHA-256 integrity...".into());
        });

        if !constant_time_eq(actual_sha.as_bytes(), expected_sha.as_bytes()) {
            let _ = fs::remove_file(&part_path);
            return Err("SHA-256 verification failed for downloaded add-on installer.".into());
        }

        fs::rename(&part_path, &final_path)
            .map_err(|e| format!("failed finalizing downloaded installer: {e}"))?;

        self.update_snapshot(|s| {
            s.state = AccountAddonState::Installing;
            s.status_message = Some(format!("Installing Wisp Analytics v{version}..."));
        });

        let addon_dir = addon_install_dir(&self.paths.dir);
        fs::create_dir_all(&addon_dir)
            .map_err(|e| format!("create addon install dir failed: {e}"))?;

        let mut cmd = Command::new(&final_path);
        cmd.args(build_addon_install_args(&addon_dir, &wave));
        cmd.creation_flags(CREATE_NO_WINDOW);
        let output = cmd.output().map_err(|e| {
            let _ = fs::remove_file(&final_path);
            format!("failed running add-on installer: {e}")
        })?;
        let _ = fs::remove_file(&final_path);

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("exit code {:?}", output.status.code())
            } else {
                stderr
            };
            return Err(format!("Add-on installer failed: {detail}"));
        }

        let discovered = discover_extensions(&default_extensions_dir(), PROTOCOL_VERSION);
        if !discovered.iter().any(|e| e.manifest.id == "wisp-analytics") {
            return Err(
                "Installer finished, but Wisp Analytics extension manifest was not registered."
                    .into(),
            );
        }

        info!(version = %version, wave = %wave, "installed Closed Beta Wisp Analytics add-on");
        self.update_snapshot(|s| {
            s.addon_version = Some(version.clone());
            s.addon_available = true;
            s.wave = Some(wave);
            s.state = AccountAddonState::Installed {
                version: version.clone(),
            };
            s.status_message = Some(format!(
                "Wisp Analytics v{version} installed and ready to launch."
            ));
        });
        Ok(())
    }

    fn set_error(&self, message: String) {
        self.update_snapshot(|s| {
            s.state = AccountAddonState::Error {
                message: message.clone(),
            };
            s.status_message = Some(message);
        });
    }
}

// ── PKCE, DPAPI, URL Validation & WinHTTP Helpers ────────────────────────────────────────────

#[derive(Clone, Debug)]
struct PkceChallenge {
    code_verifier: String,
    code_challenge: String,
    state: String,
}

fn csprng_fill(buf: &mut [u8]) -> Result<(), String> {
    // SAFETY: Standard Windows CNG CSPRNG fill over mutable slice.
    let status = unsafe { BCryptGenRandom(None, buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.0 < 0 {
        return Err(format!("BCryptGenRandom failed: {:#010x}", status.0));
    }
    Ok(())
}

fn compute_pkce_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn generate_pkce_s256() -> Result<PkceChallenge, String> {
    let mut verifier_raw = [0_u8; 64];
    let mut state_raw = [0_u8; 32];
    csprng_fill(&mut verifier_raw)?;
    csprng_fill(&mut state_raw)?;
    let code_verifier = URL_SAFE_NO_PAD.encode(verifier_raw);
    let code_challenge = compute_pkce_s256_challenge(&code_verifier);
    let state = URL_SAFE_NO_PAD.encode(state_raw);
    Ok(PkceChallenge {
        code_verifier,
        code_challenge,
        state,
    })
}

fn wait_for_pkce_callback(
    listener: TcpListener,
    expected_state: &str,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let _ = listener.set_nonblocking(true);
    let deadline = Instant::now() + PKCE_CALLBACK_TIMEOUT;

    while Instant::now() < deadline {
        if cancel.load(Ordering::SeqCst) {
            return Err("Sign-in cancelled.".into());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut buf = [0_u8; 8192];
                let Ok(n) = stream.read(&mut buf) else {
                    continue;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("");
                let Some((path, query)) = target.split_once('?') else {
                    send_html_response(&mut stream, 400, "Invalid sign-in callback.");
                    continue;
                };
                if path != "/auth/callback" {
                    send_html_response(&mut stream, 404, "Not found.");
                    continue;
                }
                let mut code = None;
                let mut state = None;
                let mut err = None;
                for pair in query.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        match k {
                            "code" => code = Some(url_decode_component(v)),
                            "state" => state = Some(url_decode_component(v)),
                            "error" => err = Some(url_decode_component(v)),
                            _ => {}
                        }
                    }
                }
                if let Some(st) = state
                    && constant_time_eq(st.as_bytes(), expected_state.as_bytes())
                {
                    if let Some(e) = err {
                        send_html_response(
                            &mut stream,
                            400,
                            "Sign-in was declined or failed. You can close this tab.",
                        );
                        return Err(format!("Sign-in failed: {e}"));
                    }
                    if let Some(c) = code
                        && !c.is_empty()
                    {
                        send_html_response(
                            &mut stream,
                            200,
                            "Signed in to Wisp Replay. You can close this tab and return to Wisp.",
                        );
                        return Ok(c);
                    }
                }
                send_html_response(
                    &mut stream,
                    400,
                    "Sign-in state check failed. Start sign-in again from Wisp.",
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("Callback listener error: {e}")),
        }
    }
    Err("Sign-in timed out after 5 minutes. Click Sign In to try again.".into())
}

fn send_html_response(stream: &mut TcpStream, status: u16, message: &str) {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let body = format!(
        "<!doctype html><html><head><meta charset='utf-8'><title>Wisp Replay Sign-In</title>\
         <style>body{{background:#09090b;color:#f4f4f5;font-family:system-ui,sans-serif;\
         display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;}}\
         .card{{background:#14141c;border:1px solid #262632;padding:24px 28px;border-radius:6px;\
         max-width:420px;text-align:center;}}h1{{font-size:18px;margin:0 0 8px;}}p{{color:#a1a1aa;\
         font-size:14px;margin:0;}}</style></head><body><div class='card'><h1>Wisp Replay</h1>\
         <p>{message}</p></div></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plaintext.len()).map_err(|_| "payload too large".to_string())?,
        pbData: plaintext.as_ptr().cast_mut(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(DPAPI_AUTH_ENTROPY.len()).unwrap_or(0),
        pbData: DPAPI_AUTH_ENTROPY.as_ptr().cast_mut(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    let desc_w = to_wide_z("Wisp Auth Store");
    // SAFETY: Standard Win32 DPAPI protect call; output freed via LocalFree.
    unsafe {
        CryptProtectData(
            &in_blob,
            PCWSTR(desc_w.as_ptr()),
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    }
    .map_err(|e| format!("CryptProtectData failed: {e}"))?;

    let result = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
        Vec::new()
    } else {
        // SAFETY: `cbData` bytes allocated by CryptProtectData until LocalFree.
        let slice =
            unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
        let vec = slice.to_vec();
        unsafe {
            let _ = LocalFree(Some(HLOCAL(out_blob.pbData.cast())));
        }
        vec
    };
    Ok(result)
}

fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    if ciphertext.is_empty() {
        return Err("empty DPAPI payload".into());
    }
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(ciphertext.len()).map_err(|_| "ciphertext too large".to_string())?,
        pbData: ciphertext.as_ptr().cast_mut(),
    };
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(DPAPI_AUTH_ENTROPY.len()).unwrap_or(0),
        pbData: DPAPI_AUTH_ENTROPY.as_ptr().cast_mut(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    // SAFETY: Standard Win32 DPAPI unprotect call; output zeroed then freed via LocalFree.
    unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    }
    .map_err(|e| format!("CryptUnprotectData failed: {e}"))?;

    let result = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
        Vec::new()
    } else {
        // SAFETY: `cbData` bytes valid until LocalFree; zeroize sensitive token buffer before free.
        let slice =
            unsafe { std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize) };
        let vec = slice.to_vec();
        for b in slice.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        unsafe {
            let _ = LocalFree(Some(HLOCAL(out_blob.pbData.cast())));
        }
        vec
    };
    Ok(result)
}

fn load_stored_tokens(path: &Path) -> Result<Option<StoredAuthTokens>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    let enc = fs::read(path).map_err(|e| format!("read auth store failed: {e}"))?;
    let mut raw = dpapi_unprotect(&enc)?;
    let parsed = serde_json::from_slice::<StoredAuthTokens>(&raw)
        .map_err(|e| format!("parse auth store failed: {e}"));
    for b in &mut raw {
        // SAFETY: Volatile zeroization prevents dead-store elimination of decrypted token JSON.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    parsed.map(Some)
}

fn save_stored_tokens(path: &Path, tokens: &StoredAuthTokens) -> Result<(), String> {
    let mut raw =
        serde_json::to_vec(tokens).map_err(|e| format!("serialize auth tokens failed: {e}"))?;
    let enc = dpapi_protect(&raw);
    for b in &mut raw {
        // SAFETY: Volatile zeroization prevents dead-store elimination of plaintext token JSON.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    atomic_write_bytes(path, &enc?)
}

fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
    }
    let tmp = path.with_file_name(format!(
        "{}.tmp.{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("wisp"),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    {
        let mut f = File::create(&tmp).map_err(|e| format!("create tmp failed: {e}"))?;
        f.write_all(data)
            .map_err(|e| format!("write tmp failed: {e}"))?;
        f.sync_all().map_err(|e| format!("sync tmp failed: {e}"))?;
    }
    let src_w = to_wide_z(&tmp.to_string_lossy());
    let dst_w = to_wide_z(&path.to_string_lossy());
    // SAFETY: Atomic Windows file replacement with write-through semantics.
    let res = unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("atomic replace failed: {err}"));
    }
    Ok(())
}

fn load_or_create_device_id(path: &Path) -> String {
    if let Ok(raw) = fs::read_to_string(path) {
        let t = raw.trim();
        if (16..=128).contains(&t.len())
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
        {
            return t.to_string();
        }
    }
    let mut bytes = [0_u8; 16];
    let _ = csprng_fill(&mut bytes);
    let mut id = String::with_capacity(41);
    id.push_str("wisp_dev_");
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut id, "{b:02x}");
    }
    let _ = atomic_write_bytes(path, id.as_bytes());
    id
}

fn sanitize_device_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
        .collect::<String>()
        .trim()
        .chars()
        .take(80)
        .collect();
    if cleaned.is_empty() {
        "Windows-PC".to_string()
    } else {
        cleaned
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn url_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn url_decode_component(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_url(url: &str, allow_loopback_http: bool) -> Option<ParsedUrl> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if allow_loopback_http && let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return None;
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_ascii_lowercase(), p.parse::<u16>().ok()?),
        None => (authority.to_ascii_lowercase(), if https { 443 } else { 80 }),
    };
    if host.is_empty() || (!https && host != "127.0.0.1" && host != "localhost") {
        return None;
    }
    Some(ParsedUrl {
        https,
        host,
        port,
        path_and_query: path_and_query.to_string(),
    })
}

/// Allowlist strictly Cloudflare R2 presigned hosts over HTTPS (or loopback in dev/tests).
fn addon_install_dir(base_dir: &Path) -> PathBuf {
    base_dir.join("addons").join("wisp-analytics")
}

fn build_addon_install_args(install_dir: &Path, wave: &str) -> Vec<std::ffi::OsString> {
    vec![
        std::ffi::OsString::from("--addon-only"),
        std::ffi::OsString::from("--silent"),
        std::ffi::OsString::from("--dir"),
        install_dir.as_os_str().to_os_string(),
        std::ffi::OsString::from("--channel"),
        std::ffi::OsString::from(wave),
        std::ffi::OsString::from("--no-launch"),
    ]
}

fn is_allowed_addon_download_url(url: &str, allow_loopback_http: bool) -> bool {
    let Some(parsed) = parse_url(url, allow_loopback_http) else {
        return false;
    };
    if parsed.path_and_query.contains("..") {
        return false;
    }
    if parsed.https {
        return parsed.host.ends_with(".r2.cloudflarestorage.com")
            && parsed.host.len() > ".r2.cloudflarestorage.com".len();
    }
    allow_loopback_http && (parsed.host == "127.0.0.1" || parsed.host == "localhost")
}

fn format_api_error(status: u16, body: &[u8], fallback: &str) -> String {
    if let Ok(env) = serde_json::from_slice::<ApiErrorEnvelope>(body) {
        return format!("{} ({})", env.error.message, env.error.code);
    }
    format!("{fallback} (HTTP {status})")
}

fn http_json_request(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    body: Option<&[u8]>,
    allow_loopback_http: bool,
) -> Result<(u16, Vec<u8>), String> {
    let parsed = parse_url(url, allow_loopback_http)
        .ok_or_else(|| format!("Invalid or disallowed URL: {url}"))?;
    let ua_w = to_wide_z(&format!("WispReplay/{}", replay_core::APP_VERSION));
    let host_w = to_wide_z(&parsed.host);
    let method_w = to_wide_z(method);
    let path_w = to_wide_z(&parsed.path_and_query);

    // SAFETY: WinHTTP handles opened and deterministically closed before returning.
    unsafe {
        let session = WinHttpOpen(
            PCWSTR(ua_w.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        let _ = WinHttpSetTimeouts(session, 10_000, 10_000, 15_000, 20_000);

        let connect = WinHttpConnect(session, PCWSTR(host_w.as_ptr()), parsed.port, 0);
        if connect.is_null() {
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpConnect failed".into());
        }

        let flags = if parsed.https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let req = WinHttpOpenRequest(
            connect,
            PCWSTR(method_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if req.is_null() {
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpOpenRequest failed".into());
        }

        let never_redirect = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = WinHttpSetOption(
            Some(req),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(std::slice::from_raw_parts(
                (&raw const never_redirect).cast::<u8>(),
                std::mem::size_of::<u32>(),
            )),
        );

        let mut headers = String::from("Accept: application/json\r\n");
        if body.is_some() {
            headers.push_str("Content-Type: application/json\r\n");
        }
        if let Some(tok) = bearer {
            headers.push_str("Authorization: Bearer ");
            headers.push_str(tok);
            headers.push_str("\r\n");
        }
        let headers_w: Vec<u16> = headers.encode_utf16().collect();
        let body_bytes = body.unwrap_or(&[]);
        let body_len = u32::try_from(body_bytes.len()).unwrap_or(0);
        let body_ptr = if body_bytes.is_empty() {
            None
        } else {
            Some(body_bytes.as_ptr().cast())
        };

        let send_res = WinHttpSendRequest(req, Some(&headers_w), body_ptr, body_len, body_len, 0)
            .and_then(|()| WinHttpReceiveResponse(req, std::ptr::null_mut()));

        if let Err(err) = send_res {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err(format!("HTTP request failed: {err}"));
        }

        let mut status_code: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let _ = WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status_code).cast()),
            &mut status_len,
            std::ptr::null_mut(),
        );

        let mut out = Vec::new();
        loop {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(req, &mut avail).is_err() || avail == 0 {
                break;
            }
            if out.len().saturating_add(avail as usize) > MAX_JSON_BODY_BYTES {
                let _ = WinHttpCloseHandle(req);
                let _ = WinHttpCloseHandle(connect);
                let _ = WinHttpCloseHandle(session);
                return Err("API response exceeded maximum allowed size.".into());
            }
            let start = out.len();
            out.resize(start + avail as usize, 0);
            let mut read: u32 = 0;
            if WinHttpReadData(req, out[start..].as_mut_ptr().cast(), avail, &mut read).is_err() {
                break;
            }
            out.truncate(start + read as usize);
            if read == 0 {
                break;
            }
        }

        let _ = WinHttpCloseHandle(req);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);
        Ok((status_code as u16, out))
    }
}

fn download_to_file_and_hash(
    url: &str,
    dest_path: &Path,
    allow_loopback_http: bool,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<String, String> {
    let parsed = parse_url(url, allow_loopback_http)
        .ok_or_else(|| "Invalid add-on download URL".to_string())?;
    let ua_w = to_wide_z(&format!("WispReplay/{}", replay_core::APP_VERSION));
    let host_w = to_wide_z(&parsed.host);
    let method_w = to_wide_z("GET");
    let path_w = to_wide_z(&parsed.path_and_query);

    // SAFETY: WinHTTP handles opened and deterministically closed on every path.
    unsafe {
        let session = WinHttpOpen(
            PCWSTR(ua_w.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        let _ = WinHttpSetTimeouts(session, 15_000, 15_000, 30_000, 60_000);

        let connect = WinHttpConnect(session, PCWSTR(host_w.as_ptr()), parsed.port, 0);
        if connect.is_null() {
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpConnect failed".into());
        }

        let flags = if parsed.https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let req = WinHttpOpenRequest(
            connect,
            PCWSTR(method_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if req.is_null() {
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpOpenRequest failed".into());
        }

        let never_redirect = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = WinHttpSetOption(
            Some(req),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(std::slice::from_raw_parts(
                (&raw const never_redirect).cast::<u8>(),
                std::mem::size_of::<u32>(),
            )),
        );

        let send_res = WinHttpSendRequest(req, None, None, 0, 0, 0)
            .and_then(|()| WinHttpReceiveResponse(req, std::ptr::null_mut()));
        if let Err(err) = send_res {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err(format!("Download request failed: {err}"));
        }

        let mut status_code: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        let _ = WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut status_code).cast()),
            &mut status_len,
            std::ptr::null_mut(),
        );
        if status_code != 200 {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            return Err(format!("Download server returned HTTP {status_code}"));
        }

        let mut content_len_raw: u32 = 0;
        let mut cl_size = std::mem::size_of::<u32>() as u32;
        let total_bytes = if WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&raw mut content_len_raw).cast()),
            &mut cl_size,
            std::ptr::null_mut(),
        )
        .is_ok()
            && content_len_raw > 0
        {
            Some(u64::from(content_len_raw))
        } else {
            None
        };

        let mut file = File::create(dest_path).map_err(|e| {
            let _ = WinHttpCloseHandle(req);
            let _ = WinHttpCloseHandle(connect);
            let _ = WinHttpCloseHandle(session);
            format!("create download file failed: {e}")
        })?;
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut chunk = vec![0_u8; 64 * 1024];

        loop {
            let mut avail: u32 = 0;
            if WinHttpQueryDataAvailable(req, &mut avail).is_err() || avail == 0 {
                break;
            }
            let want = (avail as usize).min(chunk.len()) as u32;
            let mut read: u32 = 0;
            if let Err(err) = WinHttpReadData(req, chunk.as_mut_ptr().cast(), want, &mut read) {
                let _ = WinHttpCloseHandle(req);
                let _ = WinHttpCloseHandle(connect);
                let _ = WinHttpCloseHandle(session);
                return Err(format!("Download read failed: {err}"));
            }
            if read == 0 {
                break;
            }
            let slice = &chunk[..read as usize];
            downloaded = downloaded.saturating_add(read as u64);
            if downloaded > MAX_ADDON_DOWNLOAD_BYTES {
                let _ = WinHttpCloseHandle(req);
                let _ = WinHttpCloseHandle(connect);
                let _ = WinHttpCloseHandle(session);
                return Err("Downloaded file exceeded 160 MB safety limit.".into());
            }
            if let Err(err) = file.write_all(slice) {
                let _ = WinHttpCloseHandle(req);
                let _ = WinHttpCloseHandle(connect);
                let _ = WinHttpCloseHandle(session);
                return Err(format!("Write download file failed: {err}"));
            }
            hasher.update(slice);
            on_progress(downloaded, total_bytes);
        }

        let _ = file.sync_all();
        let _ = WinHttpCloseHandle(req);
        let _ = WinHttpCloseHandle(connect);
        let _ = WinHttpCloseHandle(session);

        if downloaded == 0 {
            return Err("Downloaded add-on file was empty.".into());
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        Ok(hex)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            compute_pkce_s256_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn dpapi_roundtrip_protects_and_restores_tokens() {
        let sample = StoredAuthTokens {
            access_token: "at_secret".into(),
            access_expires_at_unix: 1_900_000_000,
            refresh_token: "rt_secret".into(),
            refresh_expires_at_unix: 1_902_000_000,
            user_id: "usr_1".into(),
            email: Some("tester@wispreplay.com".into()),
            name: Some("Tester".into()),
            tier: "free".into(),
        };
        let raw = serde_json::to_vec(&sample).unwrap();
        let enc = dpapi_protect(&raw).expect("dpapi protect");
        assert_ne!(enc, raw);
        let dec = dpapi_unprotect(&enc).expect("dpapi unprotect");
        let parsed: StoredAuthTokens = serde_json::from_slice(&dec).unwrap();
        assert_eq!(parsed, sample);
    }

    #[test]
    fn addon_download_allowlist_enforces_https_r2_hosts() {
        assert!(is_allowed_addon_download_url(
            "https://acct123.r2.cloudflarestorage.com/wisp-beta/waves/wave-1/v0.1.0-beta.1/Wisp-Analytics-Setup-v0.1.0-beta.1-win64.exe?X-Amz-Signature=abc",
            false
        ));
        assert!(!is_allowed_addon_download_url(
            "http://acct123.r2.cloudflarestorage.com/file.exe",
            false
        ));
        assert!(!is_allowed_addon_download_url(
            "https://evil.example.com/Wisp-Analytics-Setup.exe",
            false
        ));
        assert!(!is_allowed_addon_download_url(
            "https://acct123.r2.cloudflarestorage.com/waves/../evil.exe",
            false
        ));
        assert!(!is_allowed_addon_download_url(
            "http://127.0.0.1:8080/setup.exe",
            false
        ));
        assert!(is_allowed_addon_download_url(
            "http://127.0.0.1:8080/setup.exe",
            true
        ));
    }

    fn make_test_manager(base: &Path, api_url: String) -> AccountAddonManager {
        let paths = AuthStoragePaths {
            dir: base.to_path_buf(),
            auth_dpapi_path: base.join("auth.dpapi"),
            device_id_path: base.join("device.id"),
            license_token_path: base.join("license.token"),
        };
        let endpoints = AuthEndpoints {
            app_url: "https://app.wispreplay.com".into(),
            api_url,
            allow_loopback_http: true,
        };
        AccountAddonManager {
            paths,
            endpoints,
            device_id: "test-device-id-123456".into(),
            device_name: "TestPC".into(),
            snapshot: Mutex::new(AccountAddonSnapshot::default()),
            refresh_lock: Mutex::new(()),
            sign_in_cancel: Mutex::new(None),
        }
    }

    fn temp_auth_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "wisp_account_addon_test_{label}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spawn_mock_api(routes: Vec<(String, u16, String)>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for (expected_path, status, body) in routes {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0_u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("");
                assert_eq!(
                    target, expected_path,
                    "unexpected request path: {first_line}"
                );
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{}/v1", addr.port()), handle)
    }

    #[test]
    fn pkce_callback_accepts_auth_callback_and_rejects_legacy_callback_path() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);

        let server = thread::spawn(move || {
            wait_for_pkce_callback(listener, "expected_state_123", &cancel_bg)
        });

        // Legacy `/callback` MUST be rejected with 404.
        let mut s1 = TcpStream::connect(addr).unwrap();
        s1.write_all(
            b"GET /callback?code=bad&state=expected_state_123 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .unwrap();
        let mut r1 = String::new();
        let _ = s1.read_to_string(&mut r1);
        assert!(
            r1.starts_with("HTTP/1.1 404"),
            "expected 404 for /callback, got: {r1}"
        );

        // Canonical `/auth/callback` MUST succeed and return authorization code.
        let mut s2 = TcpStream::connect(addr).unwrap();
        s2.write_all(b"GET /auth/callback?code=good_code_999&state=expected_state_123 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut r2 = String::new();
        let _ = s2.read_to_string(&mut r2);
        assert!(
            r2.starts_with("HTTP/1.1 200"),
            "expected 200 for /auth/callback, got: {r2}"
        );

        assert_eq!(server.join().unwrap().unwrap(), "good_code_999");
    }

    #[test]
    fn expired_refresh_token_clears_auth_and_license_token() {
        let dir = temp_auth_dir("expired_refresh");
        let mgr = make_test_manager(&dir, "http://127.0.0.1:9/v1".into());
        let now = unix_now_secs();
        let expired = StoredAuthTokens {
            access_token: "at_old".into(),
            access_expires_at_unix: now.saturating_sub(120),
            refresh_token: "rt_old".into(),
            refresh_expires_at_unix: now.saturating_sub(10),
            user_id: "usr_1".into(),
            email: Some("tester@wispreplay.com".into()),
            name: None,
            tier: "pro".into(),
        };
        save_stored_tokens(&mgr.paths.auth_dpapi_path, &expired).unwrap();
        fs::write(&mgr.paths.license_token_path, b"stale.jws.token").unwrap();

        let err = mgr.ensure_valid_access_token().unwrap_err().into_message();
        assert!(err.contains("expired"), "unexpected err: {err}");
        assert!(!mgr.paths.auth_dpapi_path.exists());
        assert!(
            !mgr.paths.license_token_path.exists(),
            "stale license.token MUST be removed when refresh token expires"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_401_clears_auth_and_license_token() {
        let dir = temp_auth_dir("refresh_401");
        let (api_url, srv) = spawn_mock_api(vec![(
            "/v1/auth/token".into(),
            401,
            r#"{"error":{"code":"UNAUTHORIZED","message":"Refresh revoked"}}"#.into(),
        )]);
        let mgr = make_test_manager(&dir, api_url);
        let now = unix_now_secs();
        let tokens = StoredAuthTokens {
            access_token: "at_old".into(),
            access_expires_at_unix: now.saturating_sub(10),
            refresh_token: "rt_revoked".into(),
            refresh_expires_at_unix: now.saturating_add(3600),
            user_id: "usr_1".into(),
            email: Some("tester@wispreplay.com".into()),
            name: None,
            tier: "pro".into(),
        };
        save_stored_tokens(&mgr.paths.auth_dpapi_path, &tokens).unwrap();
        fs::write(&mgr.paths.license_token_path, b"stale.jws.token").unwrap();

        assert!(mgr.ensure_valid_access_token().is_err());
        srv.join().unwrap();
        assert!(!mgr.paths.auth_dpapi_path.exists());
        assert!(
            !mgr.paths.license_token_path.exists(),
            "stale license.token MUST be removed after 401 refresh failure"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_license_token_on_refresh_and_status_clears_stale_license_file() {
        let dir = temp_auth_dir("missing_license");
        let (api_url, srv) = spawn_mock_api(vec![
            (
                "/v1/auth/token".into(),
                200,
                r#"{"access_token":"at_new","expires_in":900,"refresh_token":"rt_new","refresh_expires_in":86400,"user":{"id":"usr_1","email":"tester@wispreplay.com","name":"Tester","tier":"free"}}"#.into(),
            ),
            (
                "/v1/auth/me".into(),
                200,
                r#"{"user":{"id":"usr_1","email":"tester@wispreplay.com","name":"Tester","tier":"free"}}"#.into(),
            ),
            (
                "/v1/license/token".into(),
                200,
                r#"{"license_token":"fresh.jws.token"}"#.into(),
            ),
            (
                "/v1/beta/status".into(),
                200,
                r#"{"approved":false,"application_status":"none"}"#.into(),
            ),
            (
                "/v1/auth/me".into(),
                200,
                r#"{"user":{"id":"usr_1","email":"tester@wispreplay.com","name":"Tester","tier":"free"}}"#.into(),
            ),
            (
                "/v1/license/token".into(),
                200,
                r#"{}"#.into(),
            ),
            (
                "/v1/beta/status".into(),
                200,
                r#"{"approved":false,"application_status":"none"}"#.into(),
            ),
        ]);
        let mgr = make_test_manager(&dir, api_url);
        let now = unix_now_secs();
        let tokens = StoredAuthTokens {
            access_token: "at_old".into(),
            access_expires_at_unix: now.saturating_sub(10),
            refresh_token: "rt_old".into(),
            refresh_expires_at_unix: now.saturating_add(3600),
            user_id: "usr_1".into(),
            email: Some("tester@wispreplay.com".into()),
            name: None,
            tier: "pro".into(),
        };
        save_stored_tokens(&mgr.paths.auth_dpapi_path, &tokens).unwrap();
        fs::write(&mgr.paths.license_token_path, b"stale.jws.token").unwrap();

        // 1. Refresh without license_token MUST clear stale license.token immediately.
        let refreshed = mgr.ensure_valid_access_token().unwrap();
        assert_eq!(refreshed.access_token, "at_new");
        assert!(
            !mgr.paths.license_token_path.exists(),
            "stale license.token MUST be deleted when refresh response omits license_token"
        );

        // 2. Status refresh MUST populate license.token from GET /v1/license/token.
        mgr.refresh_status_blocking();
        assert_eq!(
            fs::read_to_string(&mgr.paths.license_token_path).unwrap(),
            "fresh.jws.token"
        );

        // 3. Subsequent status refresh with missing license_token MUST delete license.token.
        mgr.refresh_status_blocking();
        assert!(
            !mgr.paths.license_token_path.exists(),
            "stale license.token MUST be deleted when /v1/license/token lacks a token"
        );

        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sign_out_clears_auth_and_license_token() {
        let dir = temp_auth_dir("sign_out");
        let (api_url, srv) = spawn_mock_api(vec![(
            "/v1/auth/revoke".into(),
            200,
            r#"{"revoked":true}"#.into(),
        )]);
        let mgr = make_test_manager(&dir, api_url);
        let now = unix_now_secs();
        let tokens = StoredAuthTokens {
            access_token: "at_live".into(),
            access_expires_at_unix: now.saturating_add(900),
            refresh_token: "rt_live".into(),
            refresh_expires_at_unix: now.saturating_add(3600),
            user_id: "usr_1".into(),
            email: Some("tester@wispreplay.com".into()),
            name: Some("Tester".into()),
            tier: "pro".into(),
        };
        save_stored_tokens(&mgr.paths.auth_dpapi_path, &tokens).unwrap();
        fs::write(&mgr.paths.license_token_path, b"live.jws.token").unwrap();

        mgr.sign_out_blocking();
        srv.join().unwrap();
        assert!(!mgr.paths.auth_dpapi_path.exists());
        assert!(!mgr.paths.license_token_path.exists());
        assert!(!mgr.snapshot().signed_in);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_token_omits_device_name_and_transient_errors_do_not_sign_out() {
        let dir = temp_auth_dir("refresh_transient");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_body = Arc::new(Mutex::new(String::new()));
        let captured_bg = Arc::clone(&captured_body);

        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut raw = Vec::new();
            let mut chunk = [0_u8; 4096];
            let mut expected_total: Option<usize> = None;
            loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    expected_total = Some(pos + 4 + content_len);
                }
                if let Some(total) = expected_total
                    && raw.len() >= total
                {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&raw).to_string();
            if let Some((_, body)) = req.split_once("\r\n\r\n") {
                *captured_bg.lock().unwrap() = body.to_string();
            }
            let body = r#"{"error":{"code":"INTERNAL","message":"Temporary outage"}}"#;
            let resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let mgr = make_test_manager(&dir, format!("http://127.0.0.1:{}/v1", addr.port()));
        let now = unix_now_secs();
        let tokens = StoredAuthTokens {
            access_token: "at_old".into(),
            access_expires_at_unix: now.saturating_sub(10),
            refresh_token: "rt_valid_012345678901234567890123456789".into(),
            refresh_expires_at_unix: now.saturating_add(3600),
            user_id: "usr_1".into(),
            email: Some("owner@wispreplay.com".into()),
            name: None,
            tier: "free".into(),
        };
        save_stored_tokens(&mgr.paths.auth_dpapi_path, &tokens).unwrap();
        mgr.update_snapshot(|s| {
            s.signed_in = true;
            s.email = Some("owner@wispreplay.com".into());
            s.state = AccountAddonState::SignedIn;
        });

        mgr.refresh_status_blocking();
        srv.join().unwrap();

        let body_json: serde_json::Value =
            serde_json::from_str(&captured_body.lock().unwrap()).unwrap();
        assert_eq!(body_json["grant_type"], "refresh_token");
        assert!(
            body_json.get("device_name").is_none(),
            "refresh_token request MUST NOT send unexpected device_name: {body_json}"
        );
        assert!(
            mgr.snapshot().signed_in,
            "transient 503 refresh failure MUST keep user signed in"
        );
        assert!(
            mgr.paths.auth_dpapi_path.exists(),
            "auth.dpapi MUST NOT be deleted on transient 503 error"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unauthorized_me_triggers_silent_refresh_and_stays_signed_in() {
        let dir = temp_auth_dir("silent_refresh_on_401");
        let (api_url, srv) = spawn_mock_api(vec![
            (
                "/v1/auth/me".into(),
                401,
                r#"{"error":{"code":"UNAUTHORIZED","message":"Expired early"}}"#.into(),
            ),
            (
                "/v1/auth/token".into(),
                200,
                r#"{"access_token":"at_fresh","expires_in":900,"refresh_token":"rt_fresh","refresh_expires_in":86400,"user":{"id":"usr_1","email":"owner@wispreplay.com","name":"Owner","tier":"free"}}"#.into(),
            ),
            (
                "/v1/auth/me".into(),
                200,
                r#"{"user":{"id":"usr_1","email":"owner@wispreplay.com","name":"Owner","tier":"free"}}"#.into(),
            ),
            ("/v1/license/token".into(), 200, r#"{}"#.into()),
            (
                "/v1/beta/status".into(),
                200,
                r#"{"approved":true,"is_admin":true,"application_status":"approved"}"#.into(),
            ),
            (
                "/v1/beta/download/files".into(),
                200,
                format!(
                    r#"{{"version":"0.1.0-beta.2","wave":"wave-1","addon_installer_url":"https://example.r2.cloudflarestorage.com/addon.exe","addon_installer_sha256":"{}"}}"#,
                    "a".repeat(64)
                ),
            ),
        ]);
        let mgr = make_test_manager(&dir, api_url);
        let now = unix_now_secs();
        let tokens = StoredAuthTokens {
            access_token: "at_stale_but_not_expired_locally".into(),
            access_expires_at_unix: now.saturating_add(600),
            refresh_token: "rt_valid_012345678901234567890123456789".into(),
            refresh_expires_at_unix: now.saturating_add(3600),
            user_id: "usr_1".into(),
            email: Some("owner@wispreplay.com".into()),
            name: None,
            tier: "free".into(),
        };
        save_stored_tokens(&mgr.paths.auth_dpapi_path, &tokens).unwrap();

        mgr.refresh_status_blocking();
        srv.join().unwrap();

        let snap = mgr.snapshot();
        assert!(snap.signed_in);
        assert!(snap.access_checked);
        assert!(snap.beta_approved);
        assert!(snap.is_admin);
        assert!(snap.addon_available);
        assert_eq!(snap.addon_version.as_deref(), Some("0.1.0-beta.2"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn addon_install_args_target_isolated_addons_dir_for_all_channels() {
        let base = PathBuf::from(r"C:\Users\Player\AppData\Local\Wisp");
        let dir = addon_install_dir(&base);
        assert_eq!(
            dir,
            PathBuf::from(r"C:\Users\Player\AppData\Local\Wisp\addons\wisp-analytics")
        );
        let args = build_addon_install_args(&dir, "wave-1");
        let rendered: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                "--addon-only",
                "--silent",
                "--dir",
                r"C:\Users\Player\AppData\Local\Wisp\addons\wisp-analytics",
                "--channel",
                "wave-1",
                "--no-launch",
            ]
        );
    }
}
