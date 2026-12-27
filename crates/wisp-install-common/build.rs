//! Compile-time fail-closed verification for production release security pins (`B6`, `H21`).
//!
//! Guarantees that:
//! 1. A malformed `WISP_RELEASE_ED25519_PUBLIC_KEY_B64` can NEVER silently compile into an
//!    unverified build.
//! 2. Any production release build (`WISP_PRODUCTION_RELEASE=1`) MUST pin a valid 32-byte
//!    Ed25519 verifying key AND `WISP_REQUIRE_AUTHENTICODE=1` + non-empty `WISP_EXPECTED_PUBLISHER`.

fn decode_base64url_no_pad(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.trim().as_bytes();
    if bytes.is_empty() {
        return Err("empty base64url string".into());
    }
    let mut vals = Vec::with_capacity(bytes.len());
    for &b in bytes {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return Err(format!("invalid base64url character 0x{b:02x}")),
        };
        vals.push(v);
    }
    if vals.len() % 4 == 1 {
        return Err("invalid base64url length".into());
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0;
    while i < vals.len() {
        let rem = vals.len() - i;
        let a = vals[i];
        let b = vals[i + 1];
        out.push((a << 2) | (b >> 4));
        if rem >= 3 {
            let c = vals[i + 2];
            out.push((b << 4) | (c >> 2));
            if rem >= 4 {
                let d = vals[i + 3];
                out.push((c << 6) | d);
            }
        }
        i += 4;
    }
    Ok(out)
}

fn main() {
    for var in [
        "WISP_PRODUCTION_RELEASE",
        "WISP_RELEASE_ED25519_PUBLIC_KEY_B64",
        "WISP_RELEASE_ED25519_KID",
        "WISP_REQUIRE_AUTHENTICODE",
        "WISP_EXPECTED_PUBLISHER",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    let is_prod = std::env::var("WISP_PRODUCTION_RELEASE")
        .ok()
        .is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"));

    let raw_key = std::env::var("WISP_RELEASE_ED25519_PUBLIC_KEY_B64").ok();
    if let Some(ref key_val) = raw_key {
        let trimmed = key_val.trim();
        if !trimmed.is_empty() {
            match decode_base64url_no_pad(trimmed) {
                Ok(decoded) if decoded.len() == 32 => {}
                Ok(decoded) => {
                    panic!(
                        "WISP_RELEASE_ED25519_PUBLIC_KEY_B64 decoded to {} bytes (expected exact 32-byte Ed25519 public key).",
                        decoded.len()
                    );
                }
                Err(e) => {
                    panic!("WISP_RELEASE_ED25519_PUBLIC_KEY_B64 is malformed base64url: {e}");
                }
            }
        }
    }

    if is_prod {
        let key_present = raw_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        assert!(
            key_present,
            "WISP_PRODUCTION_RELEASE=1 requires a valid WISP_RELEASE_ED25519_PUBLIC_KEY_B64."
        );
        let req_auth = std::env::var("WISP_REQUIRE_AUTHENTICODE")
            .ok()
            .is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"));
        assert!(
            req_auth,
            "WISP_PRODUCTION_RELEASE=1 requires WISP_REQUIRE_AUTHENTICODE=1."
        );
        let pub_present = std::env::var("WISP_EXPECTED_PUBLISHER")
            .ok()
            .map(|v| v.trim().to_string())
            .is_some_and(|s| !s.is_empty());
        assert!(
            pub_present,
            "WISP_PRODUCTION_RELEASE=1 requires a non-empty WISP_EXPECTED_PUBLISHER."
        );
    }
}
