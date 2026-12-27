//! Shared cryptographic Ed25519 release attestation verification (`B6`, `H21`) used by both
//! `replay-app` and `wisp-maintenance` so maintenance plans NEVER independently authorize
//! untrusted release digests, and missing/malformed production pins ALWAYS fail closed.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;

use crate::identity::{ExitReason, InstallError};
use crate::manifest::{constant_time_eq, is_lower_sha256_hex, validate_release_version};

pub const DEFAULT_RELEASE_ED25519_KID: &str = "wisp-release-2026-v1";
pub const CANONICAL_CHANGELOG_URL: &str = "https://wispreplay.com/changelog";

/// Canonical stable installer download URL shared across signer, verifier, app, and helper (`H11`).
#[must_use]
pub fn canonical_stable_download_url(version: &str) -> String {
    format!(
        "https://github.com/Wisp-Replay/wisp-replay/releases/download/v{version}/Wisp-Setup-v{version}-win64.exe"
    )
}

/// Canonical UTC ISO-8601 validator (`YYYY-MM-DDTHH:MM:SS[.frac]Z`) shared across all consumers (`H11`).
#[must_use]
pub fn is_valid_utc_iso8601(raw: &str) -> bool {
    let s = raw.trim();
    if s != raw {
        return false;
    }
    let Some(body) = s.strip_suffix('Z') else {
        return false;
    };
    let main = match body.split_once('.') {
        Some((m, f)) => {
            if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            m
        }
        None => body,
    };
    let bytes = main.as_bytes();
    if bytes.len() != 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return false;
    }
    let parse_u32 = |slice: &[u8]| -> Option<u32> {
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse::<u32>().ok()
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(min), Some(sec)) = (
        parse_u32(&bytes[0..4]),
        parse_u32(&bytes[5..7]),
        parse_u32(&bytes[8..10]),
        parse_u32(&bytes[11..13]),
        parse_u32(&bytes[14..16]),
        parse_u32(&bytes[17..19]),
    ) else {
        return false;
    };
    if !(2020..=2100).contains(&year) || !(1..=12).contains(&month) {
        return false;
    }
    let is_leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=max_day).contains(&day) && hour <= 23 && min <= 59 && sec <= 59
}

/// Canonical beta wave slug validator (`wave-[a-z0-9][a-z0-9-]*`, <= 32 chars) shared everywhere (`H11`).
#[must_use]
pub fn is_valid_beta_wave_slug(wave: &str) -> bool {
    let b = wave.as_bytes();
    (6..=32).contains(&b.len())
        && wave.starts_with("wave-")
        && (b[5].is_ascii_lowercase() || b[5].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Canonical release metadata checked identically across signer, verifier, desktop app, and
/// maintenance helper (`H11`).
#[derive(Clone, Copy, Debug)]
pub struct ExpectedReleaseMetadata<'a> {
    pub channel: &'a str,
    pub wave: Option<&'a str>,
    pub version: &'a str,
    pub published_at: &'a str,
    pub installer_sha256: Option<&'a str>,
    pub portable_sha256: &'a str,
    pub download_url: Option<&'a str>,
    pub changelog_url: Option<&'a str>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedReleaseKey {
    pub kid: String,
    pub verifying_key: [u8; 32],
}

impl PinnedReleaseKey {
    #[must_use]
    pub fn from_base64url(kid: impl Into<String>, key_b64: &str) -> Option<Self> {
        let raw = URL_SAFE_NO_PAD.decode(key_b64.trim()).ok()?;
        let arr: [u8; 32] = raw.try_into().ok()?;
        VerifyingKey::from_bytes(&arr).ok()?;
        Some(Self {
            kid: kid.into(),
            verifying_key: arr,
        })
    }
}

/// Authoritative fail-closed release attestation pin state (`B6`, `H21`).
///
/// Unlike an empty `Vec`, this explicitly distinguishes:
/// - `Required`: one or more valid pinned keys; EVERY Stable and Beta update MUST verify a valid JWS.
/// - `Misconfigured`: a production build lacked a pin OR a configured key was malformed; MUST fail closed!
/// - `UnpinnedDevPreview`: non-production local/dev build with no pin configured at all.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReleasePinPolicy {
    Required(Vec<PinnedReleaseKey>),
    Misconfigured(String),
    UnpinnedDevPreview,
}

impl ReleasePinPolicy {
    /// Evaluate pin policy from explicit compile-time/test inputs so both production builds and
    /// unit tests exercise every failure mode (absent in prod, malformed key, valid key).
    #[must_use]
    pub fn from_config(
        is_production_build: bool,
        raw_key_b64: Option<&str>,
        raw_kid: Option<&str>,
    ) -> Self {
        let trimmed_key = raw_key_b64.map(str::trim).filter(|s| !s.is_empty());
        let kid = raw_kid
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_RELEASE_ED25519_KID);

        match trimmed_key {
            Some(b64) => match PinnedReleaseKey::from_base64url(kid, b64) {
                Some(key) => Self::Required(vec![key]),
                None => Self::Misconfigured(
                    "Configured WISP_RELEASE_ED25519_PUBLIC_KEY_B64 is malformed; refusing unverified release.".into(),
                ),
            },
            None if is_production_build => Self::Misconfigured(
                "Production release build is missing required WISP_RELEASE_ED25519_PUBLIC_KEY_B64 pin.".into(),
            ),
            None => Self::UnpinnedDevPreview,
        }
    }

    #[must_use]
    pub fn is_production_build() -> bool {
        option_env!("WISP_PRODUCTION_RELEASE")
            .is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
    }
}

/// Compile-time release attestation pin policy (`B6`, `H21`).
#[must_use]
pub fn pinned_release_attestation_policy() -> ReleasePinPolicy {
    ReleasePinPolicy::from_config(
        ReleasePinPolicy::is_production_build(),
        option_env!("WISP_RELEASE_ED25519_PUBLIC_KEY_B64"),
        option_env!("WISP_RELEASE_ED25519_KID"),
    )
}

/// Convenience helper returning pinned keys when `ReleasePinPolicy::Required` is active.
#[must_use]
pub fn pinned_release_attestation_keys() -> Vec<PinnedReleaseKey> {
    match pinned_release_attestation_policy() {
        ReleasePinPolicy::Required(keys) => keys,
        ReleasePinPolicy::Misconfigured(_) | ReleasePinPolicy::UnpinnedDevPreview => Vec::new(),
    }
}

#[derive(Debug, Deserialize)]
struct JwsHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct VerifiedReleaseAttestation {
    pub schema_version: u32,
    pub channel: String,
    #[serde(default)]
    pub wave: Option<String>,
    pub version: String,
    pub published_at: String,
    pub installer_sha256: String,
    pub portable_sha256: String,
    #[serde(default)]
    pub download_url: String,
    #[serde(default)]
    pub changelog_url: String,
}

/// Single canonical attestation-to-metadata verification shared across signer, package verifier,
/// `replay-app`, and `wisp-maintenance` (`B6`, `H21`, `H11`):
/// - Enforces fail-closed `ReleasePinPolicy` (`Required` vs `Misconfigured` vs `UnpinnedDevPreview`).
/// - Enforces exact `channel`, exact beta `wave` (and forbids wave on `stable`), exact bare
///   SemVer `version`, exact UTC ISO-8601 `published_at`, `portable_sha256`, optional
///   `installer_sha256`, and canonical `download_url` / `changelog_url` rules!
pub fn verify_release_attestation_canonical(
    policy: &ReleasePinPolicy,
    attestation_jws: Option<&str>,
    expected: &ExpectedReleaseMetadata<'_>,
) -> Result<Option<VerifiedReleaseAttestation>, InstallError> {
    let fail = |msg: String| InstallError::new(ExitReason::PayloadIntegrity, msg);

    if !matches!(expected.channel, "stable" | "beta" | "nightly") {
        return Err(fail(format!(
            "Unsupported release channel '{}'.",
            expected.channel
        )));
    }
    validate_release_version(expected.version)?;
    if expected.channel == "stable" {
        if expected.version.contains('-') {
            return Err(fail(format!(
                "Stable release version must not be a prerelease: '{}'.",
                expected.version
            )));
        }
        if expected.wave.is_some_and(|w| !w.trim().is_empty()) {
            return Err(fail(
                "Stable release metadata must not carry a beta wave.".into(),
            ));
        }
    } else if expected.channel == "nightly" {
        if expected.wave.is_some_and(|w| !w.trim().is_empty()) {
            return Err(fail(
                "Nightly release metadata must not carry a beta wave.".into(),
            ));
        }
    } else {
        let want_wave = expected
            .wave
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .ok_or_else(|| fail("Beta release metadata is missing required wave.".into()))?;
        if !is_valid_beta_wave_slug(want_wave) {
            return Err(fail(format!(
                "Beta release metadata contains invalid wave slug '{want_wave}'."
            )));
        }
    }
    if !is_valid_utc_iso8601(expected.published_at) {
        return Err(fail(format!(
            "Release metadata contains invalid UTC ISO-8601 published_at '{}'.",
            expected.published_at
        )));
    }
    if !is_lower_sha256_hex(expected.portable_sha256) {
        return Err(fail(
            "Expected portable_sha256 is missing or malformed.".into(),
        ));
    }
    if let Some(inst) = expected.installer_sha256
        && !is_lower_sha256_hex(inst)
    {
        return Err(fail("Expected installer_sha256 is malformed.".into()));
    }

    match policy {
        ReleasePinPolicy::Misconfigured(reason) => Err(fail(reason.clone())),
        ReleasePinPolicy::UnpinnedDevPreview => Ok(None),
        ReleasePinPolicy::Required(keys) => {
            let jws = attestation_jws
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    fail(
                        "Release update is missing a required signed Ed25519 release attestation."
                            .into(),
                    )
                })?;
            let claims = verify_release_attestation_for_update_with_wave(
                jws,
                keys,
                expected.channel,
                expected.wave,
                expected.version,
                expected.portable_sha256,
            )?;

            // Canonical timestamp parity (`H11`): signed `published_at` MUST be valid UTC ISO-8601
            // AND match the manifest/API `published_at` exactly!
            if !is_valid_utc_iso8601(&claims.published_at)
                || claims.published_at != expected.published_at
            {
                return Err(fail(format!(
                    "Release attestation published_at '{}' does not match release metadata '{}'.",
                    claims.published_at, expected.published_at
                )));
            }

            // Canonical installer SHA-256 parity when provided.
            if let Some(inst) = expected.installer_sha256
                && !constant_time_eq(claims.installer_sha256.as_bytes(), inst.as_bytes())
            {
                return Err(fail(
                    "Release attestation installer_sha256 does not match release metadata.".into(),
                ));
            }

            // Canonical URL consistency (`H11`):
            // - Stable: if `claims.download_url` is non-empty, it MUST equal the canonical GitHub
            //   stable installer URL (and match `expected.download_url` if supplied).
            // - Beta: `claims.download_url` MUST be empty (R2 URLs are ephemeral presigned links).
            // - `changelog_url`: if non-empty, MUST equal canonical `https://wispreplay.com/changelog`
            //   (or `https://wispreplay.com/changelog#v{version}`), matching `expected.changelog_url` if supplied.
            if expected.channel == "stable" || expected.channel == "nightly" {
                let canon_dl = canonical_stable_download_url(expected.version);
                if !claims.download_url.is_empty() && claims.download_url != canon_dl {
                    return Err(fail(
                        "Public release attestation download_url does not match canonical release asset URL."
                            .into(),
                    ));
                }
                if let Some(exp_dl) = expected.download_url
                    && !claims.download_url.is_empty()
                    && claims.download_url != exp_dl
                {
                    return Err(fail(
                        "Public release attestation download_url disagrees with release metadata."
                            .into(),
                    ));
                }
            } else if !claims.download_url.is_empty() {
                return Err(fail(
                    "Beta release attestation must not embed a static download_url.".into(),
                ));
            }

            if !claims.changelog_url.is_empty() {
                let versioned_changelog =
                    format!("{CANONICAL_CHANGELOG_URL}#v{}", expected.version);
                if claims.changelog_url != CANONICAL_CHANGELOG_URL
                    && claims.changelog_url != versioned_changelog
                {
                    return Err(fail(format!(
                        "Release attestation changelog_url '{}' is not canonical.",
                        claims.changelog_url
                    )));
                }
                if let Some(exp_cl) = expected.changelog_url
                    && claims.changelog_url != exp_cl
                {
                    return Err(fail(
                        "Release attestation changelog_url disagrees with release metadata.".into(),
                    ));
                }
            }

            Ok(Some(claims))
        }
    }
}

/// Enforce `policy` fail-closed against `attestation_jws`, binding `channel`, optional `wave`
/// (required when `channel == "beta"`!), `version`, and `expected_portable_sha256` (`B6`, `H21`, `H11`).
pub fn enforce_release_attestation_policy(
    policy: &ReleasePinPolicy,
    attestation_jws: Option<&str>,
    expected_channel: &str,
    expected_wave: Option<&str>,
    expected_version: &str,
    expected_portable_sha256: &str,
) -> Result<Option<VerifiedReleaseAttestation>, InstallError> {
    match policy {
        ReleasePinPolicy::Misconfigured(reason) => Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            reason.clone(),
        )),
        ReleasePinPolicy::Required(keys) => {
            let jws = attestation_jws
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    InstallError::new(
                        ExitReason::PayloadIntegrity,
                        "Release update is missing a required signed Ed25519 release attestation.",
                    )
                })?;
            verify_release_attestation_for_update_with_wave(
                jws,
                keys,
                expected_channel,
                expected_wave,
                expected_version,
                expected_portable_sha256,
            )
            .map(Some)
        }
        ReleasePinPolicy::UnpinnedDevPreview => Ok(None),
    }
}

/// Verify a compact Ed25519 JWS release attestation strictly against `trusted_keys`, enforcing
/// `channel`, `version`, and `expected_portable_sha256` (`B6`, `H21`).
pub fn verify_release_attestation_for_update(
    jws: &str,
    trusted_keys: &[PinnedReleaseKey],
    expected_channel: &str,
    expected_version: &str,
    expected_portable_sha256: &str,
) -> Result<VerifiedReleaseAttestation, InstallError> {
    verify_release_attestation_for_update_with_wave(
        jws,
        trusted_keys,
        expected_channel,
        None,
        expected_version,
        expected_portable_sha256,
    )
}

/// Verify a compact Ed25519 JWS release attestation strictly against `trusted_keys`, enforcing
/// `channel`, optional beta `wave`, `version`, and `expected_portable_sha256` (`B6`, `H21`).
pub fn verify_release_attestation_for_update_with_wave(
    jws: &str,
    trusted_keys: &[PinnedReleaseKey],
    expected_channel: &str,
    expected_wave: Option<&str>,
    expected_version: &str,
    expected_portable_sha256: &str,
) -> Result<VerifiedReleaseAttestation, InstallError> {
    let fail = |msg: String| InstallError::new(ExitReason::PayloadIntegrity, msg);

    if trusted_keys.is_empty() {
        return Err(fail(
            "No trusted Ed25519 release verifying keys are configured.".into(),
        ));
    }
    let trimmed = jws.trim();
    let mut parts = trimmed.split('.');
    let b64_header = parts
        .next()
        .ok_or_else(|| fail("Malformed release attestation JWS.".into()))?;
    let b64_payload = parts
        .next()
        .ok_or_else(|| fail("Malformed release attestation JWS.".into()))?;
    let b64_sig = parts
        .next()
        .ok_or_else(|| fail("Malformed release attestation JWS.".into()))?;
    if parts.next().is_some()
        || b64_header.is_empty()
        || b64_payload.is_empty()
        || b64_sig.is_empty()
    {
        return Err(fail(
            "Malformed compact release attestation JWS (expected 3 segments).".into(),
        ));
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(b64_header)
        .map_err(|_| fail("Invalid base64url JWS header.".into()))?;
    let header: JwsHeader = serde_json::from_slice(&header_bytes)
        .map_err(|_| fail("Invalid release attestation JWS header JSON.".into()))?;
    if header.alg != "EdDSA" {
        return Err(fail(format!(
            "Unsupported release attestation JWS alg '{}'.",
            header.alg
        )));
    }
    let kid = header
        .kid
        .filter(|k| !k.is_empty())
        .ok_or_else(|| fail("Release attestation JWS header missing 'kid'.".into()))?;
    let trusted = trusted_keys
        .iter()
        .find(|k| k.kid == kid)
        .ok_or_else(|| fail(format!("Untrusted release attestation key id '{kid}'.")))?;

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(b64_sig)
        .map_err(|_| fail("Invalid base64url JWS signature.".into()))?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| fail("Invalid Ed25519 signature length in release attestation.".into()))?;
    let signature = Signature::from_bytes(&sig_arr);
    let verifying_key = VerifyingKey::from_bytes(&trusted.verifying_key)
        .map_err(|_| fail("Invalid Ed25519 verifying key.".into()))?;

    let signing_input = format!("{b64_header}.{b64_payload}");
    verifying_key
        .verify_strict(signing_input.as_bytes(), &signature)
        .map_err(|_| fail("Invalid Ed25519 signature on release attestation.".into()))?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(b64_payload)
        .map_err(|_| fail("Invalid base64url JWS payload.".into()))?;
    let claims: VerifiedReleaseAttestation = serde_json::from_slice(&payload_bytes)
        .map_err(|_| fail("Invalid release attestation claims JSON.".into()))?;

    if claims.schema_version != 1 {
        return Err(fail(format!(
            "Unsupported release attestation schema_version {}.",
            claims.schema_version
        )));
    }
    if claims.channel != expected_channel {
        return Err(fail(format!(
            "Release attestation channel mismatch: expected '{expected_channel}', got '{}'.",
            claims.channel
        )));
    }
    if expected_channel == "beta" {
        // Beta attestations MUST always carry an explicit valid wave AND match `expected_wave` (`H11`).
        let claim_wave = claims
            .wave
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                fail("Beta release attestation is missing required wave claim.".into())
            })?;
        if !is_valid_beta_wave_slug(claim_wave) {
            return Err(fail(format!(
                "Beta release attestation contains invalid wave claim '{claim_wave}'."
            )));
        }
        if let Some(want_wave) = expected_wave.map(str::trim).filter(|s| !s.is_empty()) {
            if claim_wave != want_wave {
                return Err(fail(format!(
                    "Beta release attestation wave mismatch: expected '{want_wave}', got '{claim_wave}'."
                )));
            }
        } else {
            return Err(fail(
                "Beta release attestation verification requires expected_wave.".into(),
            ));
        }
    } else if claims.wave.as_deref().is_some_and(|w| !w.is_empty()) {
        return Err(fail(format!(
            "{} release attestation must not carry a beta wave claim.",
            expected_channel
        )));
    }
    if claims.version != expected_version {
        return Err(fail(format!(
            "Release attestation version mismatch: expected '{expected_version}', got '{}'.",
            claims.version
        )));
    }
    if !is_lower_sha256_hex(&claims.installer_sha256)
        || !is_lower_sha256_hex(&claims.portable_sha256)
    {
        return Err(fail(
            "Release attestation contains malformed SHA-256 digest.".into(),
        ));
    }
    if !constant_time_eq(
        claims.portable_sha256.as_bytes(),
        expected_portable_sha256.as_bytes(),
    ) {
        return Err(fail(
            "Release attestation portable_sha256 does not match requested update archive.".into(),
        ));
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer as _, SigningKey};

    use super::*;

    fn sign_test_jws(
        sk: &SigningKey,
        channel: &str,
        wave: Option<&str>,
        version: &str,
        installer_sha: &str,
        portable_sha: &str,
    ) -> String {
        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"EdDSA","kid":"wisp-release-2026-v1"}"#);
        let payload = serde_json::json!({
            "schema_version": 1,
            "channel": channel,
            "wave": wave,
            "version": version,
            "published_at": "2026-12-22T12:00:00Z",
            "installer_sha256": installer_sha,
            "portable_sha256": portable_sha,
        });
        let b64_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let sig = sk.sign(format!("{hdr}.{b64_payload}").as_bytes());
        format!(
            "{hdr}.{b64_payload}.{}",
            URL_SAFE_NO_PAD.encode(sig.to_bytes())
        )
    }

    #[test]
    fn release_attestation_enforces_pin_policy_channel_wave_and_digest_strictly() {
        let sk = SigningKey::from_bytes(&[7_u8; 32]);
        let wrong_sk = SigningKey::from_bytes(&[9_u8; 32]);
        let pk_b64 = URL_SAFE_NO_PAD.encode(sk.verifying_key().to_bytes());
        let policy = ReleasePinPolicy::from_config(true, Some(&pk_b64), None);
        assert!(matches!(policy, ReleasePinPolicy::Required(_)));

        let portable_sha = "a".repeat(64);
        let installer_sha = "b".repeat(64);
        let jws = sign_test_jws(
            &sk,
            "beta",
            Some("wave-1"),
            "0.2.0-beta.1",
            &installer_sha,
            &portable_sha,
        );

        let ok = enforce_release_attestation_policy(
            &policy,
            Some(&jws),
            "beta",
            Some("wave-1"),
            "0.2.0-beta.1",
            &portable_sha,
        )
        .expect("valid beta attestation with matching wave passes")
        .expect("claims returned");
        assert_eq!(ok.version, "0.2.0-beta.1");
        assert_eq!(ok.wave.as_deref(), Some("wave-1"));

        // Wrong wave fails closed
        assert!(
            enforce_release_attestation_policy(
                &policy,
                Some(&jws),
                "beta",
                Some("wave-2"),
                "0.2.0-beta.1",
                &portable_sha,
            )
            .is_err()
        );

        // Wrong signing key fails closed
        let wrong_jws = sign_test_jws(
            &wrong_sk,
            "beta",
            Some("wave-1"),
            "0.2.0-beta.1",
            &installer_sha,
            &portable_sha,
        );
        assert!(
            enforce_release_attestation_policy(
                &policy,
                Some(&wrong_jws),
                "beta",
                Some("wave-1"),
                "0.2.0-beta.1",
                &portable_sha,
            )
            .is_err()
        );

        // Missing JWS under Required policy fails closed
        assert!(
            enforce_release_attestation_policy(
                &policy,
                None,
                "beta",
                Some("wave-1"),
                "0.2.0-beta.1",
                &portable_sha,
            )
            .is_err()
        );

        // Missing key in production mode -> Misconfigured -> fails closed!
        let missing_prod = ReleasePinPolicy::from_config(true, None, None);
        assert!(matches!(missing_prod, ReleasePinPolicy::Misconfigured(_)));
        assert!(
            enforce_release_attestation_policy(
                &missing_prod,
                Some(&jws),
                "beta",
                Some("wave-1"),
                "0.2.0-beta.1",
                &portable_sha,
            )
            .is_err()
        );

        // Malformed key even in non-production mode -> Misconfigured -> NEVER silently skips!
        let malformed = ReleasePinPolicy::from_config(false, Some("not-valid-base64!!!"), None);
        assert!(matches!(malformed, ReleasePinPolicy::Misconfigured(_)));
        assert!(
            enforce_release_attestation_policy(
                &malformed,
                Some(&jws),
                "beta",
                Some("wave-1"),
                "0.2.0-beta.1",
                &portable_sha,
            )
            .is_err()
        );

        // Wrong channel or modified digest fails closed
        assert!(
            enforce_release_attestation_policy(
                &policy,
                Some(&jws),
                "stable",
                None,
                "0.2.0-beta.1",
                &portable_sha,
            )
            .is_err()
        );
        assert!(
            enforce_release_attestation_policy(
                &policy,
                Some(&jws),
                "beta",
                Some("wave-1"),
                "0.2.0-beta.1",
                &"c".repeat(64),
            )
            .is_err()
        );
    }

    #[test]
    fn round6_h11_rejects_impossible_gregorian_dates() {
        assert!(!is_valid_utc_iso8601("2026-02-31T00:00:00Z"));
        assert!(!is_valid_utc_iso8601("2026-02-29T00:00:00Z"));
        assert!(is_valid_utc_iso8601("2024-02-29T00:00:00Z"));
        assert!(!is_valid_utc_iso8601("2026-04-31T00:00:00Z"));
        assert!(!is_valid_utc_iso8601("2026-12-22T23:59:60Z"));
        assert!(is_valid_utc_iso8601("2026-12-22T23:59:59.123456789Z"));
    }

    #[test]
    fn round7_low1_rejects_signed_numeric_timestamp_components() {
        assert!(!is_valid_utc_iso8601("+2026-01-01T00:00:00Z"));
        assert!(!is_valid_utc_iso8601("-2026-01-01T00:00:00Z"));
        assert!(!is_valid_utc_iso8601("2026-+1-01T00:00:00Z"));
        assert!(!is_valid_utc_iso8601("2026-01-+1T00:00:00Z"));
        assert!(!is_valid_utc_iso8601("2026-01-01T+0:00:00Z"));
        assert!(!is_valid_utc_iso8601("2026-01-01T00:+0:00Z"));
        assert!(!is_valid_utc_iso8601("2026-01-01T00:00:+0Z"));
    }
}
