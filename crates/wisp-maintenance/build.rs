//! Pure-Rust build script for `wisp-maintenance.exe`:
//! - Delegates SemVer 2.0.0 validation, ICO validation, and `.res` generation to the shared
//!   `wisp-install-common/src/winres_build.rs` module (`L6`, `L7`).
//! - Embeds `wisp_icon.ico`, `VS_VERSION_INFO`, `asInvoker` manifest, and enforces
//!   `/DEPENDENTLOADFLAG:0x800` (`LOAD_LIBRARY_SEARCH_SYSTEM32`) on MSVC targets.

use std::env;
use std::path::PathBuf;

#[path = "../wisp-install-common/src/winres_build.rs"]
mod winres_build;

const APP_MANIFEST_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="amd64" name="Wisp.Maintenance" type="win32"/>
  <description>Wisp Native Maintenance Helper</description>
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
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../wisp-install-common/src/winres_build.rs");
    println!("cargo:rerun-if-changed=../replay-app/assets/wisp_icon.ico");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    println!("cargo:rerun-if-env-changed=WISP_SETUP_VERSION");
    println!("cargo:rerun-if-env-changed=WISP_EXPECTED_PUBLISHER");
    println!("cargo:rerun-if-env-changed=WISP_REQUIRE_AUTHENTICODE");
    println!("cargo:rerun-if-env-changed=WISP_RELEASE_ED25519_PUBLIC_KEY_B64");
    println!("cargo:rerun-if-env-changed=WISP_RELEASE_ED25519_KID");

    let raw_version = env::var("WISP_SETUP_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION set"));
    let (major, minor, patch) = winres_build::parse_strict_semver(&raw_version)
        .unwrap_or_else(|e| panic!("Invalid Wisp maintenance version '{raw_version}': {e}"));
    println!("cargo:rustc-env=WISP_MAINT_VERSION={raw_version}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Restrict static DLL import resolution strictly to %SystemRoot%\System32.
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR set"));
    let res_path = out_dir.join("maintenance_resources.res");
    let ico_path = PathBuf::from("../replay-app/assets/wisp_icon.ico");
    let meta = winres_build::VersionInfoMeta {
        pkg_version: &raw_version,
        major,
        minor,
        patch,
        file_description: "Wisp Native Maintenance Helper",
        internal_name: "wisp-maintenance",
        original_filename: "wisp-maintenance.exe",
    };

    winres_build::build_windows_res_file(&res_path, &ico_path, &meta, APP_MANIFEST_XML)
        .unwrap_or_else(|e| panic!("Failed building maintenance_resources.res: {e}"));
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}
