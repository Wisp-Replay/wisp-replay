use std::env;

/// Validate bare SemVer 2.0.0 (`MAJOR.MINOR.PATCH[-prerelease]`) with `u16` core components and
/// no leading zeroes on numeric identifiers, matching `wisp-install-common::winres_build`.
fn validate_semver(raw: &str) -> Result<(), String> {
    if raw.is_empty() || raw.len() > 64 {
        return Err(format!("invalid release version length: '{raw}'"));
    }
    if raw.contains('+') {
        return Err(format!(
            "build metadata ('+') is not permitted in Wisp release version '{raw}'"
        ));
    }
    let (core, pre) = match raw.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (raw, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return Err(format!(
            "release version must have MAJOR.MINOR.PATCH: '{raw}'"
        ));
    }
    for part in parts {
        if part.is_empty()
            || !part.bytes().all(|b| b.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return Err(format!("invalid numeric SemVer part '{part}' in '{raw}'"));
        }
        part.parse::<u16>()
            .map_err(|_| format!("SemVer component '{part}' exceeds 0..=65535 in '{raw}'"))?;
    }
    if let Some(prerelease) = pre {
        if prerelease.is_empty() {
            return Err(format!("empty prerelease suffix in '{raw}'"));
        }
        for ident in prerelease.split('.') {
            if ident.is_empty()
                || !ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(format!(
                    "invalid prerelease identifier '{ident}' in '{raw}'"
                ));
            }
            if ident.bytes().all(|b| b.is_ascii_digit())
                && ident.len() > 1
                && ident.starts_with('0')
            {
                return Err(format!(
                    "numeric prerelease identifier '{ident}' has forbidden leading zero in '{raw}'"
                ));
            }
        }
    }
    Ok(())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    println!("cargo:rerun-if-env-changed=WISP_SETUP_VERSION");

    let version = env::var("WISP_SETUP_VERSION")
        .ok()
        .map(|s| s.trim().trim_start_matches(['v', 'V']).to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION set"));

    if let Err(err) = validate_semver(&version) {
        panic!("Invalid WISP_SETUP_VERSION '{version}': {err}");
    }

    println!("cargo:rustc-env=WISP_APP_VERSION={version}");
}
