//! Hardened pure-Rust build script for `wisp-setup.exe`:
//! - Delegates strict SemVer 2.0.0 validation, ICO validation, and Win32 `.res` generation to the
//!   shared `wisp-install-common/src/winres_build.rs` module (`L6`, `L7`).
//! - Emits `/DEPENDENTLOADFLAG:0x800` (`LOAD_LIBRARY_SEARCH_SYSTEM32`) on MSVC targets.
//! - Embeds verified portable ZIP payload (`WISP_SETUP_PAYLOAD_ZIP`) into `.rdata` alongside its
//!   exact byte length and compile-time SHA-256 so Authenticode signing covers 100% of the payload.

use std::env;
use std::fs;
use std::path::PathBuf;

use sha2::{Digest, Sha256};

#[path = "../wisp-install-common/src/winres_build.rs"]
mod winres_build;

const MAX_PAYLOAD_ZIP_BYTES: usize = 128 * 1024 * 1024;

const APP_MANIFEST_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="amd64" name="Wisp.Setup" type="win32"/>
  <description>Wisp Instant Replay Recorder Installer</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../wisp-install-common/src/winres_build.rs");
    println!("cargo:rerun-if-changed=../replay-app/assets/wisp_icon.ico");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    println!("cargo:rerun-if-env-changed=WISP_SETUP_VERSION");
    println!("cargo:rerun-if-env-changed=WISP_SETUP_PAYLOAD_ZIP");
    println!("cargo:rerun-if-env-changed=WISP_EXPECTED_PUBLISHER");
    println!("cargo:rerun-if-env-changed=WISP_REQUIRE_AUTHENTICODE");
    println!("cargo:rerun-if-env-changed=WISP_RELEASE_ED25519_PUBLIC_KEY_B64");
    println!("cargo:rerun-if-env-changed=WISP_RELEASE_ED25519_KID");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR set"));
    let version = env::var("WISP_SETUP_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION set"));
    let (major, minor, patch) = winres_build::parse_strict_semver(&version)
        .unwrap_or_else(|e| panic!("Invalid WISP_SETUP_VERSION '{version}': {e}"));
    println!("cargo:rustc-env=WISP_SETUP_VERSION={version}");

    let payload_out = out_dir.join("payload.zip");
    if let Ok(src_zip) = env::var("WISP_SETUP_PAYLOAD_ZIP")
        && !src_zip.trim().is_empty()
    {
        let src_path = PathBuf::from(src_zip.trim());
        println!("cargo:rerun-if-changed={}", src_path.display());
        let bytes = fs::read(&src_path).unwrap_or_else(|e| {
            panic!(
                "WISP_SETUP_PAYLOAD_ZIP ('{}') could not be read: {e}",
                src_path.display()
            )
        });
        assert!(
            !bytes.is_empty() && bytes.len() <= MAX_PAYLOAD_ZIP_BYTES,
            "WISP_SETUP_PAYLOAD_ZIP ('{}') size {} is outside 1..={MAX_PAYLOAD_ZIP_BYTES}",
            src_path.display(),
            bytes.len()
        );
        let digest = Sha256::digest(&bytes);
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        fs::write(&payload_out, &bytes).expect("failed to stage embedded payload.zip");
        println!("cargo:rustc-env=WISP_SETUP_HAS_PAYLOAD=1");
        println!("cargo:rustc-env=WISP_SETUP_PAYLOAD_SHA256={hex}");
        println!("cargo:rustc-env=WISP_SETUP_PAYLOAD_BYTES={}", bytes.len());
    } else {
        fs::write(&payload_out, []).expect("failed to write empty placeholder payload.zip");
        println!("cargo:rustc-env=WISP_SETUP_HAS_PAYLOAD=0");
        println!("cargo:rustc-env=WISP_SETUP_PAYLOAD_SHA256=");
        println!("cargo:rustc-env=WISP_SETUP_PAYLOAD_BYTES=0");
    }
    println!(
        "cargo:rustc-env=WISP_SETUP_PAYLOAD_PATH={}",
        payload_out.display()
    );

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Restrict static DLL import resolution strictly to %SystemRoot%\System32.
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }

    let res_path = out_dir.join("setup_resources.res");
    let ico_path = PathBuf::from("../replay-app/assets/wisp_icon.ico");
    let original_filename = format!("Wisp-Setup-v{version}-win64.exe");
    let meta = winres_build::VersionInfoMeta {
        pkg_version: &version,
        major,
        minor,
        patch,
        file_description: "Wisp Instant Replay Recorder Installer",
        internal_name: "wisp-setup",
        original_filename: &original_filename,
    };

    winres_build::build_windows_res_file(&res_path, &ico_path, &meta, APP_MANIFEST_XML)
        .unwrap_or_else(|e| panic!("Failed building setup_resources.res: {e}"));
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}
