//! Production Ed25519 release attestation signer and verifier for `release-manifest.v1.json` (`B6`, `H21`, Finding 3).
//!
//! Uses the exact same cryptographic verifier (`wisp_install_common::attestation`) shipped inside
//! `wisp.exe` and `wisp-maintenance.exe`, ensuring 100% schema/key/signature parity across both
//! `stable` and `beta` release channels with ZERO bytes added to shipped binaries.
//!
//! Usage:
//!   release_attestation sign --manifest <path> [--kid <kid>] [--in-place]
//!       (reads 32-byte base64url no-pad Ed25519 seed strictly from env `WISP_RELEASE_ED25519_PRIVATE_KEY_B64`)
//!   release_attestation verify --manifest <path> [--public-key-b64 <b64>] [--kid <kid>]
//!       [--expected-channel <stable|beta>] [--expected-wave <wave>] [--expected-version <ver>]
//!       [--expected-installer-sha256 <hex>] [--expected-portable-sha256 <hex>] [--allow-non-published]
//!   release_attestation keygen

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::Value;
use wisp_install_common::attestation::{
    CANONICAL_CHANGELOG_URL, DEFAULT_RELEASE_ED25519_KID, ExpectedReleaseMetadata,
    ReleasePinPolicy, canonical_stable_download_url, verify_release_attestation_canonical,
};
use wisp_install_common::manifest::{constant_time_eq, is_lower_sha256_hex};

fn fail(msg: impl AsRef<str>) -> ExitCode {
    eprintln!("release_attestation error: {}", msg.as_ref());
    ExitCode::FAILURE
}

fn require_str<'a>(obj: &'a Value, key: &str) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("manifest missing non-empty string '{key}'"))
}

fn require_nested_str<'a>(obj: &'a Value, parent: &str, key: &str) -> Result<&'a str, String> {
    obj.get(parent)
        .and_then(|p| p.get(key))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("manifest missing non-empty string '{parent}.{key}'"))
}

fn parse_flag_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn run_sign(args: &[String]) -> Result<(), String> {
    let mut manifest_path: Option<PathBuf> = None;
    let mut kid = env::var("WISP_RELEASE_ED25519_KID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_ED25519_KID.to_string());
    let mut in_place = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" => {
                manifest_path = Some(PathBuf::from(parse_flag_value(args, &mut i, "--manifest")?))
            }
            "--kid" => kid = parse_flag_value(args, &mut i, "--kid")?,
            "--in-place" => in_place = true,
            other => return Err(format!("unrecognized sign option '{other}'")),
        }
        i += 1;
    }

    let manifest_path =
        manifest_path.ok_or_else(|| "sign requires --manifest <path>".to_string())?;
    let raw_seed_b64 = env::var("WISP_RELEASE_ED25519_PRIVATE_KEY_B64").map_err(|_| {
        "WISP_RELEASE_ED25519_PRIVATE_KEY_B64 environment variable is required to sign".to_string()
    })?;
    let seed_bytes = URL_SAFE_NO_PAD
        .decode(raw_seed_b64.trim())
        .map_err(|e| format!("WISP_RELEASE_ED25519_PRIVATE_KEY_B64 invalid base64url: {e}"))?;
    let seed_arr: [u8; 32] = seed_bytes.try_into().map_err(|_| {
        "WISP_RELEASE_ED25519_PRIVATE_KEY_B64 must decode to exactly 32 bytes".to_string()
    })?;
    let signing_key = SigningKey::from_bytes(&seed_arr);
    let derived_pub_b64 = URL_SAFE_NO_PAD.encode(signing_key.verifying_key().to_bytes());

    if let Ok(env_pub) = env::var("WISP_RELEASE_ED25519_PUBLIC_KEY_B64") {
        let trimmed = env_pub.trim();
        if !trimmed.is_empty() && trimmed != derived_pub_b64 {
            return Err(
                "WISP_RELEASE_ED25519_PUBLIC_KEY_B64 does not match WISP_RELEASE_ED25519_PRIVATE_KEY_B64"
                    .into(),
            );
        }
    }

    let raw_manifest = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("failed reading manifest '{}': {e}", manifest_path.display()))?;
    let mut doc: Value = serde_json::from_str(&raw_manifest)
        .map_err(|e| format!("failed parsing manifest JSON: {e}"))?;

    if doc.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err("manifest schema_version must be 1".into());
    }
    let channel = require_str(&doc, "channel")?.to_string();
    if channel != "stable" && channel != "beta" {
        return Err(format!("unsupported channel '{channel}'"));
    }
    let wave = match doc.get("wave") {
        Some(Value::Null) if channel == "stable" => None,
        Some(Value::String(w)) if channel == "beta" && !w.trim().is_empty() => {
            Some(w.trim().to_string())
        }
        _ => return Err(format!("invalid wave value for channel '{channel}'")),
    };
    let version = require_str(&doc, "version")?.to_string();
    let published_at = require_str(&doc, "published_at")?.to_string();
    let installer_sha256 = require_nested_str(&doc, "installer", "sha256")?.to_string();
    let portable_sha256 = require_nested_str(&doc, "portable_zip", "sha256")?.to_string();
    if !is_lower_sha256_hex(&installer_sha256) || !is_lower_sha256_hex(&portable_sha256) {
        return Err("manifest installer/portable_zip sha256 must be 64 lowercase hex".into());
    }

    let download_url = if channel == "stable" {
        canonical_stable_download_url(&version)
    } else {
        String::new()
    };

    let header = serde_json::json!({
        "alg": "EdDSA",
        "typ": "JWT",
        "kid": kid,
    });
    let payload = serde_json::json!({
        "schema_version": 1,
        "channel": channel,
        "wave": wave,
        "version": version,
        "published_at": published_at,
        "installer_sha256": installer_sha256,
        "portable_sha256": portable_sha256,
        "download_url": download_url,
        "changelog_url": CANONICAL_CHANGELOG_URL,
    });

    let b64_h = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&header).map_err(|e| format!("failed encoding JWS header: {e}"))?,
    );
    let b64_p = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&payload).map_err(|e| format!("failed encoding JWS payload: {e}"))?,
    );
    let signing_input = format!("{b64_h}.{b64_p}");
    let sig = signing_key.sign(signing_input.as_bytes());
    let jws = format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()));

    // Self-verify immediately through the exact canonical client/helper verifier before publishing (`H11`)!
    let policy = ReleasePinPolicy::from_config(true, Some(&derived_pub_b64), Some(&kid));
    let expected_meta = ExpectedReleaseMetadata {
        channel: &channel,
        wave: wave.as_deref(),
        version: &version,
        published_at: &published_at,
        installer_sha256: Some(&installer_sha256),
        portable_sha256: &portable_sha256,
        download_url: if download_url.is_empty() {
            None
        } else {
            Some(&download_url)
        },
        changelog_url: Some(CANONICAL_CHANGELOG_URL),
    };
    let _ = verify_release_attestation_canonical(&policy, Some(&jws), &expected_meta)
        .map_err(|e| format!("self-verification failed: {e}"))?
        .ok_or_else(|| "self-verification returned empty claims".to_string())?;

    if in_place {
        let obj = doc
            .as_object_mut()
            .ok_or_else(|| "manifest root must be a JSON object".to_string())?;
        obj.insert("attestation_jws".to_string(), Value::String(jws.clone()));
        let mut pretty = serde_json::to_string_pretty(&doc)
            .map_err(|e| format!("failed serializing updated manifest: {e}"))?
            .replace("\r\n", "\n");
        pretty.push('\n');
        write_atomic(&manifest_path, pretty.as_bytes())?;
    }

    println!("{jws}");
    Ok(())
}

fn write_atomic(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = dst
        .parent()
        .ok_or_else(|| format!("path '{}' has no parent directory", dst.display()))?;
    let tmp = parent.join(format!(
        ".wisp-att-{}.tmp",
        wisp_install_common::paths::generate_tx_id()
    ));
    fs::write(&tmp, bytes).map_err(|e| format!("failed writing temp manifest: {e}"))?;
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "failed replacing manifest '{}': {e}",
            dst.display()
        ));
    }
    Ok(())
}

fn run_verify(args: &[String]) -> Result<(), String> {
    let mut manifest_path: Option<PathBuf> = None;
    let mut public_key_b64: Option<String> = None;
    let mut kid: Option<String> = env::var("WISP_RELEASE_ED25519_KID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut expected_channel: Option<String> = None;
    let mut expected_wave: Option<String> = None;
    let mut expected_version: Option<String> = None;
    let mut expected_installer_sha: Option<String> = None;
    let mut expected_portable_sha: Option<String> = None;
    let mut allow_non_published = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" => {
                manifest_path = Some(PathBuf::from(parse_flag_value(args, &mut i, "--manifest")?))
            }
            "--public-key-b64" => {
                public_key_b64 = Some(parse_flag_value(args, &mut i, "--public-key-b64")?)
            }
            "--kid" => kid = Some(parse_flag_value(args, &mut i, "--kid")?),
            "--expected-channel" => {
                expected_channel = Some(parse_flag_value(args, &mut i, "--expected-channel")?)
            }
            "--expected-wave" => {
                expected_wave = Some(parse_flag_value(args, &mut i, "--expected-wave")?)
            }
            "--expected-version" => {
                expected_version = Some(parse_flag_value(args, &mut i, "--expected-version")?)
            }
            "--expected-installer-sha256" => {
                expected_installer_sha = Some(parse_flag_value(
                    args,
                    &mut i,
                    "--expected-installer-sha256",
                )?)
            }
            "--expected-portable-sha256" => {
                expected_portable_sha = Some(parse_flag_value(
                    args,
                    &mut i,
                    "--expected-portable-sha256",
                )?)
            }
            "--allow-non-published" => allow_non_published = true,
            other => return Err(format!("unrecognized verify option '{other}'")),
        }
        i += 1;
    }

    let manifest_path =
        manifest_path.ok_or_else(|| "verify requires --manifest <path>".to_string())?;
    let pub_key = public_key_b64
        .or_else(|| env::var("WISP_RELEASE_ED25519_PUBLIC_KEY_B64").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // Production fail-closed policy: rejects BOTH absent AND malformed keys!
    let policy = ReleasePinPolicy::from_config(true, pub_key.as_deref(), kid.as_deref());

    let raw_manifest = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("failed reading manifest '{}': {e}", manifest_path.display()))?;
    let doc: Value = serde_json::from_str(&raw_manifest)
        .map_err(|e| format!("failed parsing manifest JSON: {e}"))?;

    let state = require_str(&doc, "state")?;
    if !allow_non_published && state != "published" {
        return Err(format!(
            "manifest state is '{state}' (only 'published' manifests are promotable)"
        ));
    }

    let channel = require_str(&doc, "channel")?;
    if let Some(ref want) = expected_channel
        && channel != want
    {
        return Err(format!(
            "manifest channel '{channel}' disagrees with expected '{want}'"
        ));
    }
    let wave = match doc.get("wave") {
        Some(Value::Null) => None,
        Some(Value::String(w)) if !w.trim().is_empty() => Some(w.trim().to_string()),
        _ => return Err("manifest wave must be null (stable) or non-empty string (beta)".into()),
    };
    if let Some(ref want_wave) = expected_wave
        && wave.as_deref() != Some(want_wave.as_str())
    {
        return Err(format!(
            "manifest wave {:?} disagrees with expected '{want_wave}'",
            wave
        ));
    }
    let version = require_str(&doc, "version")?;
    if let Some(ref want_ver) = expected_version
        && version != want_ver
    {
        return Err(format!(
            "manifest version '{version}' disagrees with expected '{want_ver}'"
        ));
    }
    let published_at = require_str(&doc, "published_at")?;

    let installer_sha = require_nested_str(&doc, "installer", "sha256")?;
    let portable_sha = require_nested_str(&doc, "portable_zip", "sha256")?;
    if let Some(ref want_inst) = expected_installer_sha
        && !constant_time_eq(installer_sha.as_bytes(), want_inst.trim().as_bytes())
    {
        return Err("manifest installer.sha256 disagrees with verified installer artifact".into());
    }
    if let Some(ref want_port) = expected_portable_sha
        && !constant_time_eq(portable_sha.as_bytes(), want_port.trim().as_bytes())
    {
        return Err(
            "manifest portable_zip.sha256 disagrees with verified portable ZIP artifact".into(),
        );
    }

    let jws = doc
        .get("attestation_jws")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let expected_dl = if channel == "stable" {
        Some(canonical_stable_download_url(version))
    } else {
        None
    };
    let expected_meta = ExpectedReleaseMetadata {
        channel,
        wave: wave.as_deref(),
        version,
        published_at,
        installer_sha256: Some(installer_sha),
        portable_sha256: portable_sha,
        download_url: expected_dl.as_deref(),
        changelog_url: Some(CANONICAL_CHANGELOG_URL),
    };

    // Canonical verification (`H11`): enforces exact signature, channel, wave, version, UTC
    // `published_at` parity with manifest, installer/portable SHA-256 parity, and canonical URLs!
    let verified = verify_release_attestation_canonical(&policy, jws, &expected_meta)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "attestation verification unexpectedly skipped".to_string())?;

    if let Some(ref want_inst) = expected_installer_sha
        && !constant_time_eq(
            verified.installer_sha256.as_bytes(),
            want_inst.trim().as_bytes(),
        )
    {
        return Err(
            "attestation_jws installer_sha256 disagrees with verified installer file".into(),
        );
    }
    if let Some(ref want_port) = expected_portable_sha
        && !constant_time_eq(
            verified.portable_sha256.as_bytes(),
            want_port.trim().as_bytes(),
        )
    {
        return Err(
            "attestation_jws portable_sha256 disagrees with verified portable ZIP file".into(),
        );
    }

    println!(
        "verified_attestation=ok channel={channel} wave={} version={version} published_at={published_at}",
        wave.as_deref().unwrap_or("none")
    );
    Ok(())
}

fn run_keygen() -> Result<(), String> {
    let mut seed = [0_u8; 32];
    // Strict fallible OS CSPRNG (`H9`): abort with explicit error and emit NO key on failure!
    wisp_install_common::paths::fill_os_csprng(&mut seed)
        .map_err(|e| format!("OS CSPRNG key generation failed (refusing fallback): {e}"))?;
    let sk = SigningKey::from_bytes(&seed);
    println!("private_key_b64={}", URL_SAFE_NO_PAD.encode(sk.to_bytes()));
    println!(
        "public_key_b64={}",
        URL_SAFE_NO_PAD.encode(sk.verifying_key().to_bytes())
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        return fail("usage: release_attestation <sign|verify|keygen> [options]");
    };
    let res = match cmd {
        "sign" => run_sign(&args[1..]),
        "verify" => run_verify(&args[1..]),
        "keygen" => run_keygen(),
        other => Err(format!("unknown subcommand '{other}'")),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => fail(msg),
    }
}
