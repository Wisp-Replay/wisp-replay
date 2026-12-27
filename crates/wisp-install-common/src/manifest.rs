//! Versioned payload inventory, compile-time trusted release policy, strict SemVer 2.0.0
//! validation, SHA-256 digests, and deep PE32+ x64 structural checks.

use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::identity::{ExitReason, InstallError};

/// Single authoritative release archive size bound shared by downloaders, setup, and packaging (`M25`).
pub const MAX_RELEASE_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_RELEASE_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;

/// Canonical SHA-256 hex digest of an empty (0-byte) file (`B3`).
pub const EMPTY_SHA256_HEX: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Compile-time pinned Authenticode verification policy (`R6`, `H19`, `H8`).
/// NEVER overridable via mutable `plan.json` files on disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrustedReleasePolicy {
    pub require_authenticode: bool,
    pub expected_publisher: Option<&'static str>,
}

/// Canonical boolean flag parser shared between `build.rs` and runtime policy checks (`H8`).
#[must_use]
pub fn parse_env_bool_flag(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Return the compile-time pinned Authenticode policy compiled into Wisp executables.
#[must_use]
pub fn trusted_release_policy() -> TrustedReleasePolicy {
    let require_authenticode = parse_env_bool_flag(option_env!("WISP_REQUIRE_AUTHENTICODE"));
    let expected_publisher = option_env!("WISP_EXPECTED_PUBLISHER")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    TrustedReleasePolicy {
        require_authenticode,
        expected_publisher,
    }
}

/// Functional role of an owned release file inside the installation directory.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PayloadFileRole {
    PrimaryExecutable,
    MaintenanceHelper,
    Documentation,
    License,
    DiagnosticScript,
    ThirdPartyNotices,
}

/// Declarative entry in Wisp's release payload manifest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PayloadInventoryEntry {
    pub name: &'static str,
    pub required: bool,
    pub role: PayloadFileRole,
    pub max_uncompressed_bytes: u64,
}

/// Authoritative v1 release payload inventory shared by setup, updater, maintenance helper, and uninstaller.
pub const PAYLOAD_INVENTORY_V1: &[PayloadInventoryEntry] = &[
    PayloadInventoryEntry {
        name: "wisp.exe",
        required: true,
        role: PayloadFileRole::PrimaryExecutable,
        max_uncompressed_bytes: 192 * 1024 * 1024,
    },
    PayloadInventoryEntry {
        name: "wisp-maintenance.exe",
        required: true,
        role: PayloadFileRole::MaintenanceHelper,
        max_uncompressed_bytes: 32 * 1024 * 1024,
    },
    PayloadInventoryEntry {
        name: "README.txt",
        required: true,
        role: PayloadFileRole::Documentation,
        max_uncompressed_bytes: 4 * 1024 * 1024,
    },
    PayloadInventoryEntry {
        name: "LICENSE",
        required: true,
        role: PayloadFileRole::License,
        max_uncompressed_bytes: 4 * 1024 * 1024,
    },
    PayloadInventoryEntry {
        name: "run-encoder-check.bat",
        required: false,
        role: PayloadFileRole::DiagnosticScript,
        max_uncompressed_bytes: 256 * 1024,
    },
    PayloadInventoryEntry {
        name: "THIRD_PARTY_NOTICES.txt",
        required: false,
        role: PayloadFileRole::ThirdPartyNotices,
        max_uncompressed_bytes: 8 * 1024 * 1024,
    },
];

/// Canonical allowlisted filenames derived from `PAYLOAD_INVENTORY_V1`.
pub const ALLOWED_PAYLOAD_FILES: &[&str] = &[
    "wisp.exe",
    "wisp-maintenance.exe",
    "README.txt",
    "LICENSE",
    "run-encoder-check.bat",
    "THIRD_PARTY_NOTICES.txt",
];

/// Per-file cryptographic inventory recorded in `.wisp-install.json` and journals.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InstalledFileRecord {
    pub name: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[must_use]
pub fn lookup_inventory_entry(raw_name: &str) -> Option<&'static PayloadInventoryEntry> {
    PAYLOAD_INVENTORY_V1
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(raw_name))
}

#[must_use]
pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub fn sha256_hex_file(path: &Path) -> Result<(String, u64), InstallError> {
    let mut file = File::open(path).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Failed opening '{}' for SHA-256 verification: {e}",
                path.display()
            ),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!(
                    "Failed reading '{}' for SHA-256 verification: {e}",
                    path.display()
                ),
            )
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok((hex, total))
}

#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[must_use]
pub fn is_lower_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn verify_bytes_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), InstallError> {
    if bytes.is_empty() || !is_lower_sha256_hex(expected_hex) {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            "Payload bytes or expected SHA-256 digest is missing or malformed.",
        ));
    }
    let actual = sha256_hex_bytes(bytes);
    if !constant_time_eq(actual.as_bytes(), expected_hex.as_bytes()) {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            format!("SHA-256 integrity mismatch (expected {expected_hex}, got {actual})."),
        ));
    }
    Ok(())
}

/// Strictly validate a bare Wisp SemVer 2.0.0 release version (`0.1.0`, `0.1.0-beta.1`) using the
/// single shared SemVer parser (`L7`) with numeric components bounded to `0..=65535` and no leading
/// zeroes on numeric prerelease identifiers.
pub fn validate_release_version(raw: &str) -> Result<String, InstallError> {
    let trimmed = raw.trim();
    if trimmed != raw {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            format!("Release version contains leading or trailing whitespace: '{raw}'"),
        ));
    }
    crate::winres_build::parse_strict_semver(trimmed)
        .map_err(|msg| InstallError::new(ExitReason::PayloadIntegrity, msg))?;
    Ok(trimmed.to_string())
}

/// Canonical allowed update transition verdict shared between `replay-app` and `wisp-maintenance` (`H1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateTransitionKind {
    Upgrade,
    BetaToStableSwitch,
}

fn is_numeric_pre_ident(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Compare two validated bare SemVer 2.0.0 release versions according to SemVer precedence (`H1`).
pub fn compare_release_versions_strict(
    left_raw: &str,
    right_raw: &str,
) -> Result<std::cmp::Ordering, InstallError> {
    let left_core = crate::winres_build::parse_strict_semver(left_raw)
        .map_err(|m| InstallError::new(ExitReason::InvalidArgs, m))?;
    let right_core = crate::winres_build::parse_strict_semver(right_raw)
        .map_err(|m| InstallError::new(ExitReason::InvalidArgs, m))?;
    match left_core.cmp(&right_core) {
        std::cmp::Ordering::Equal => {
            let l_pre = left_raw.split_once('-').map(|(_, p)| p);
            let r_pre = right_raw.split_once('-').map(|(_, p)| p);
            match (l_pre, r_pre) {
                (None, None) => Ok(std::cmp::Ordering::Equal),
                (None, Some(_)) => Ok(std::cmp::Ordering::Greater),
                (Some(_), None) => Ok(std::cmp::Ordering::Less),
                (Some(lp), Some(rp)) => {
                    let l_ids: Vec<&str> = lp.split('.').collect();
                    let r_ids: Vec<&str> = rp.split('.').collect();
                    for (a, b) in l_ids.iter().zip(r_ids.iter()) {
                        let ord = match (is_numeric_pre_ident(a), is_numeric_pre_ident(b)) {
                            (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
                            (true, false) => std::cmp::Ordering::Less,
                            (false, true) => std::cmp::Ordering::Greater,
                            (false, false) => a.cmp(b),
                        };
                        if ord != std::cmp::Ordering::Equal {
                            return Ok(ord);
                        }
                    }
                    Ok(l_ids.len().cmp(&r_ids.len()))
                }
            }
        }
        ord => Ok(ord),
    }
}

/// Validate whether transitioning `current_version -> target_version` on `channel` (`"stable"`,
/// `"nightly"`, or `"beta"`) is permitted by Wisp's shared transition policy (`H1`):
/// - Strict upgrades (`current < target`) are allowed on all channels (stable targets must not be prerelease).
/// - Explicit prerelease -> Stable switches (`channel == "stable"`, `current` is `-beta.*`,
///   `-nightly.*`, or `-preview.*`, `target` is non-prerelease stable, `current > target`) are allowed.
/// - Equal versions and silent downgrades (e.g., `0.2.0 -> 0.1.0` or `0.2.0-nightly.2 -> 0.2.0-nightly.1`)
///   are strictly rejected!
pub fn validate_update_transition(
    channel: &str,
    current_version: &str,
    target_version: &str,
) -> Result<UpdateTransitionKind, InstallError> {
    if !matches!(channel, "stable" | "beta" | "nightly") {
        return Err(InstallError::new(
            ExitReason::InvalidArgs,
            format!("Unsupported update channel '{channel}'."),
        ));
    }
    let cur = validate_release_version(current_version)?;
    let tgt = validate_release_version(target_version)?;
    let tgt_is_pre = tgt.contains('-');
    if channel == "stable" && tgt_is_pre {
        return Err(InstallError::new(
            ExitReason::InvalidArgs,
            format!("Stable channel update cannot target prerelease version '{tgt}'."),
        ));
    }
    let ord = compare_release_versions_strict(&cur, &tgt)?;
    if ord == std::cmp::Ordering::Less {
        return Ok(UpdateTransitionKind::Upgrade);
    }
    let cur_is_prerelease = cur
        .split_once('-')
        .and_then(|(_, pre)| pre.split('.').next())
        .is_some_and(|first| matches!(first, "beta" | "nightly" | "preview"));
    if channel == "stable" && cur_is_prerelease && !tgt_is_pre && ord == std::cmp::Ordering::Greater
    {
        return Ok(UpdateTransitionKind::BetaToStableSwitch);
    }
    Err(InstallError::new(
        ExitReason::InvalidArgs,
        format!("Disallowed update version transition '{cur}' -> '{tgt}' on '{channel}' channel."),
    ))
}

/// Validate that a byte slice is a structurally sound Windows x64 PE32+ executable (`M20`):
/// - DOS header (`MZ`) and valid `e_lfanew`
/// - `PE\0\0` signature + COFF header (`Machine == 0x8664`, `NumberOfSections >= 1`,
///   `SizeOfOptionalHeader >= 112`, executable image characteristic `0x0002`, non-DLL)
/// - Optional Header PE32+ magic `0x020B`, `Subsystem` in `{2 (GUI), 3 (CUI)}`, `SizeOfHeaders <= len`
/// - Every section table entry fits inside the image and has in-bounds raw data range.
pub fn validate_pe_x64_bytes(bytes: &[u8], label: &str) -> Result<(), InstallError> {
    const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
    const IMAGE_FILE_EXECUTABLE_IMAGE: u16 = 0x0002;
    const IMAGE_FILE_DLL: u16 = 0x2000;
    const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x020B;
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
    const IMAGE_SUBSYSTEM_WINDOWS_CUI: u16 = 3;

    let fail = |msg: String| InstallError::new(ExitReason::PayloadIntegrity, msg);

    if bytes.len() < 0x100 {
        return Err(fail(format!(
            "'{label}' is too small ({} bytes) to be a valid Windows x64 PE32+ executable.",
            bytes.len()
        )));
    }
    if &bytes[0..2] != b"MZ" {
        return Err(fail(format!("'{label}' is missing MZ DOS header.")));
    }
    let pe_off = u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
    let coff_start = pe_off
        .checked_add(4)
        .ok_or_else(|| fail(format!("'{label}' has overflowing PE header offset.")))?;
    let opt_start = coff_start
        .checked_add(20)
        .ok_or_else(|| fail(format!("'{label}' has overflowing COFF header offset.")))?;
    if pe_off < 0x40 || opt_start > bytes.len() {
        return Err(fail(format!("'{label}' has out-of-bounds PE/COFF header.")));
    }
    if &bytes[pe_off..coff_start] != b"PE\0\0" {
        return Err(fail(format!("'{label}' is missing PE\\0\\0 signature.")));
    }

    let machine = u16::from_le_bytes([bytes[coff_start], bytes[coff_start + 1]]);
    if machine != IMAGE_FILE_MACHINE_AMD64 {
        return Err(fail(format!(
            "'{label}' is not an x64 Windows executable (machine 0x{machine:04X})."
        )));
    }
    let num_sections = u16::from_le_bytes([bytes[coff_start + 2], bytes[coff_start + 3]]) as usize;
    let opt_size = u16::from_le_bytes([bytes[coff_start + 16], bytes[coff_start + 17]]) as usize;
    let characteristics = u16::from_le_bytes([bytes[coff_start + 18], bytes[coff_start + 19]]);
    if num_sections == 0 || num_sections > 96 {
        return Err(fail(format!(
            "'{label}' has invalid PE section count ({num_sections})."
        )));
    }
    if (characteristics & IMAGE_FILE_EXECUTABLE_IMAGE) == 0
        || (characteristics & IMAGE_FILE_DLL) != 0
    {
        return Err(fail(format!(
            "'{label}' COFF characteristics (0x{characteristics:04X}) do not match an EXE image."
        )));
    }
    if opt_size < 112 {
        return Err(fail(format!(
            "'{label}' optional header is too small for PE32+ ({opt_size} bytes)."
        )));
    }

    let sec_table_start = opt_start
        .checked_add(opt_size)
        .ok_or_else(|| fail(format!("'{label}' optional header size overflow.")))?;
    let sec_table_end = sec_table_start
        .checked_add(num_sections.saturating_mul(40))
        .ok_or_else(|| fail(format!("'{label}' section table overflow.")))?;
    if sec_table_end > bytes.len() {
        return Err(fail(format!(
            "'{label}' optional header or section table exceeds file bounds."
        )));
    }

    let opt_magic = u16::from_le_bytes([bytes[opt_start], bytes[opt_start + 1]]);
    if opt_magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC {
        return Err(fail(format!(
            "'{label}' optional header magic 0x{opt_magic:04X} is not PE32+ (0x020B)."
        )));
    }
    let entry_point = u32::from_le_bytes([
        bytes[opt_start + 16],
        bytes[opt_start + 17],
        bytes[opt_start + 18],
        bytes[opt_start + 19],
    ]);
    let section_align = u32::from_le_bytes([
        bytes[opt_start + 32],
        bytes[opt_start + 33],
        bytes[opt_start + 34],
        bytes[opt_start + 35],
    ]);
    let file_align = u32::from_le_bytes([
        bytes[opt_start + 36],
        bytes[opt_start + 37],
        bytes[opt_start + 38],
        bytes[opt_start + 39],
    ]);
    let size_of_image = u32::from_le_bytes([
        bytes[opt_start + 56],
        bytes[opt_start + 57],
        bytes[opt_start + 58],
        bytes[opt_start + 59],
    ]);
    let size_of_headers = u32::from_le_bytes([
        bytes[opt_start + 60],
        bytes[opt_start + 61],
        bytes[opt_start + 62],
        bytes[opt_start + 63],
    ]) as usize;
    let subsystem = u16::from_le_bytes([bytes[opt_start + 68], bytes[opt_start + 69]]);

    // M31: Validate PE32+ alignment fields, header boundaries, entry point, and image sizing.
    if !file_align.is_power_of_two()
        || !(512..=65_536).contains(&file_align)
        || !section_align.is_power_of_two()
        || section_align < file_align
    {
        return Err(fail(format!(
            "'{label}' has invalid PE alignment (SectionAlignment=0x{section_align:X}, FileAlignment=0x{file_align:X})."
        )));
    }
    if size_of_image == 0
        || !size_of_image.is_multiple_of(section_align)
        || size_of_headers < sec_table_end
        || size_of_headers > bytes.len()
        || (size_of_headers as u32) > size_of_image
        || !(size_of_headers as u32).is_multiple_of(file_align)
        || (entry_point != 0
            && (entry_point < size_of_headers as u32 || entry_point >= size_of_image))
    {
        return Err(fail(format!(
            "'{label}' has invalid PE SizeOfImage/SizeOfHeaders/EntryPoint."
        )));
    }
    if !matches!(
        subsystem,
        IMAGE_SUBSYSTEM_WINDOWS_GUI | IMAGE_SUBSYSTEM_WINDOWS_CUI
    ) {
        return Err(fail(format!(
            "'{label}' has unexpected Windows PE subsystem ({subsystem})."
        )));
    }

    const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
    let mut raw_ranges: Vec<(usize, usize)> = Vec::with_capacity(num_sections);
    let mut virt_ranges: Vec<(u32, u32)> = Vec::with_capacity(num_sections);
    let mut entry_point_in_exec_section = false;

    for idx in 0..num_sections {
        let s = sec_table_start + idx * 40;
        let virtual_size =
            u32::from_le_bytes([bytes[s + 8], bytes[s + 9], bytes[s + 10], bytes[s + 11]]);
        let virtual_addr =
            u32::from_le_bytes([bytes[s + 12], bytes[s + 13], bytes[s + 14], bytes[s + 15]]);
        let raw_size =
            u32::from_le_bytes([bytes[s + 16], bytes[s + 17], bytes[s + 18], bytes[s + 19]])
                as usize;
        let raw_ptr =
            u32::from_le_bytes([bytes[s + 20], bytes[s + 21], bytes[s + 22], bytes[s + 23]])
                as usize;
        let sec_chars =
            u32::from_le_bytes([bytes[s + 36], bytes[s + 37], bytes[s + 38], bytes[s + 39]]);

        if virtual_addr < size_of_headers as u32 || !virtual_addr.is_multiple_of(section_align) {
            return Err(fail(format!(
                "'{label}' section {idx} has misaligned or overlapping VirtualAddress (0x{virtual_addr:X})."
            )));
        }
        let span = virtual_size.max(u32::try_from(raw_size).unwrap_or(u32::MAX));
        if span == 0 {
            return Err(fail(format!(
                "'{label}' section {idx} has zero virtual and raw size."
            )));
        }
        let aligned_span = span
            .checked_add(section_align - 1)
            .map(|v| (v / section_align) * section_align)
            .ok_or_else(|| fail(format!("'{label}' section {idx} virtual span overflow.")))?;
        let virt_end = virtual_addr
            .checked_add(aligned_span)
            .ok_or_else(|| fail(format!("'{label}' section {idx} virtual range overflow.")))?;
        if virt_end > size_of_image {
            return Err(fail(format!(
                "'{label}' section {idx} virtual range (0x{virtual_addr:X}..0x{virt_end:X}) exceeds SizeOfImage (0x{size_of_image:X})."
            )));
        }
        virt_ranges.push((virtual_addr, virt_end));

        if raw_size > 0 {
            let end = raw_ptr
                .checked_add(raw_size)
                .ok_or_else(|| fail(format!("'{label}' section {idx} raw range overflow.")))?;
            if raw_ptr < size_of_headers
                || !(raw_ptr as u32).is_multiple_of(file_align)
                || !(raw_size as u32).is_multiple_of(file_align)
                || end > bytes.len()
            {
                return Err(fail(format!(
                    "'{label}' section {idx} raw data ({raw_ptr}..{end}) violates PE header/alignment/EOF bounds ({}).",
                    bytes.len()
                )));
            }
            raw_ranges.push((raw_ptr, end));

            if entry_point >= virtual_addr && entry_point < virtual_addr.saturating_add(span) {
                let offset_in_sec = (entry_point - virtual_addr) as usize;
                if (sec_chars & IMAGE_SCN_MEM_EXECUTE) != 0 && offset_in_sec < raw_size {
                    entry_point_in_exec_section = true;
                }
            }
        }
    }
    virt_ranges.sort_unstable_by_key(|&(start, _)| start);
    for pair in virt_ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(fail(format!(
                "'{label}' contains overlapping PE section virtual ranges."
            )));
        }
    }
    raw_ranges.sort_unstable_by_key(|&(start, _)| start);
    for pair in raw_ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(fail(format!(
                "'{label}' contains overlapping PE section raw ranges."
            )));
        }
    }
    if entry_point == 0 || !entry_point_in_exec_section {
        return Err(fail(format!(
            "'{label}' AddressOfEntryPoint (0x{entry_point:X}) does not resolve into initialized executable section content."
        )));
    }
    Ok(())
}

/// Structurally valid minimal PE32+ x64 image fixture (DOS + COFF + aligned PE32+ Optional Header
/// with valid `SectionAlignment=0x1000`, `FileAlignment=0x200`, `SizeOfHeaders=0x200`, and 1
/// `.text` section) for unit tests exercising the real `validate_pe_x64_bytes` validator (`L12`).
#[cfg(any(test, feature = "test-helpers"))]
#[must_use]
pub fn minimal_pe_x64_test_stub() -> Vec<u8> {
    let mut buf = vec![0_u8; 1024];
    // DOS header
    buf[0] = b'M';
    buf[1] = b'Z';
    buf[0x3C..0x40].copy_from_slice(&0x40_u32.to_le_bytes());
    // PE signature at 0x40
    buf[0x40..0x44].copy_from_slice(b"PE\0\0");
    // COFF header at 0x44 (20 bytes)
    let coff = 0x44;
    buf[coff..coff + 2].copy_from_slice(&0x8664_u16.to_le_bytes()); // Machine = AMD64
    buf[coff + 2..coff + 4].copy_from_slice(&1_u16.to_le_bytes()); // NumberOfSections = 1
    buf[coff + 16..coff + 18].copy_from_slice(&112_u16.to_le_bytes()); // SizeOfOptionalHeader = 112
    buf[coff + 18..coff + 20].copy_from_slice(&0x0022_u16.to_le_bytes()); // EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE
    // Optional header (PE32+) at 0x58 (112 bytes -> ends at 0xC8)
    let opt = coff + 20;
    buf[opt..opt + 2].copy_from_slice(&0x020B_u16.to_le_bytes()); // Magic = PE32+
    buf[opt + 16..opt + 20].copy_from_slice(&0x1000_u32.to_le_bytes()); // AddressOfEntryPoint
    buf[opt + 32..opt + 36].copy_from_slice(&0x1000_u32.to_le_bytes()); // SectionAlignment = 4096
    buf[opt + 36..opt + 40].copy_from_slice(&0x0200_u32.to_le_bytes()); // FileAlignment = 512
    buf[opt + 56..opt + 60].copy_from_slice(&0x2000_u32.to_le_bytes()); // SizeOfImage = 8192
    buf[opt + 60..opt + 64].copy_from_slice(&0x0200_u32.to_le_bytes()); // SizeOfHeaders = 512
    buf[opt + 68..opt + 70].copy_from_slice(&2_u16.to_le_bytes()); // Subsystem = WINDOWS_GUI
    // Section header `.text` at 0xC8 (40 bytes -> ends at 0xF0 <= 0x200)
    let sec = opt + 112;
    buf[sec..sec + 5].copy_from_slice(b".text");
    buf[sec + 8..sec + 12].copy_from_slice(&0x200_u32.to_le_bytes()); // VirtualSize
    buf[sec + 12..sec + 16].copy_from_slice(&0x1000_u32.to_le_bytes()); // VirtualAddress
    buf[sec + 16..sec + 20].copy_from_slice(&0x200_u32.to_le_bytes()); // SizeOfRawData = 512
    buf[sec + 20..sec + 24].copy_from_slice(&0x200_u32.to_le_bytes()); // PointerToRawData = 512
    buf[sec + 36..sec + 40].copy_from_slice(&0x6000_0020_u32.to_le_bytes()); // CODE | EXECUTE | READ
    buf[0x200] = 0xC3; // ret
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_and_pe_validators_reject_malformed_inputs_and_accept_real_compiler_pe() {
        assert!(validate_release_version("0.1.0").is_ok());
        assert!(validate_release_version("0.1.0-beta.1").is_ok());
        assert!(validate_release_version("0.1.0-nightly.20261228.5").is_ok());
        assert!(validate_release_version("0.1.0-0a").is_ok());
        assert_eq!(
            validate_update_transition(
                "nightly",
                "0.1.0-nightly.20261227.4",
                "0.1.0-nightly.20261228.5"
            )
            .unwrap(),
            UpdateTransitionKind::Upgrade
        );
        assert_eq!(
            validate_update_transition("stable", "0.1.0-nightly.20261228.5", "0.1.0").unwrap(),
            UpdateTransitionKind::Upgrade
        );
        assert_eq!(
            validate_update_transition("stable", "0.2.0-nightly.20261228.1", "0.1.0").unwrap(),
            UpdateTransitionKind::BetaToStableSwitch
        );
        assert!(
            validate_update_transition(
                "nightly",
                "0.1.0-nightly.20261228.5",
                "0.1.0-nightly.20261227.4"
            )
            .is_err()
        );
        // Leading zero in numeric prerelease identifier must be rejected (`L7`)
        assert!(validate_release_version("0.1.0-beta.01").is_err());
        assert!(validate_release_version("0.1.0-01").is_err());
        assert!(validate_release_version("v0.1.0").is_err());
        assert!(validate_release_version(" 0.1.0 ").is_err());

        let valid_pe = minimal_pe_x64_test_stub();
        validate_pe_x64_bytes(&valid_pe, "wisp.exe").expect("valid PE32+ stub passes");

        // Independent real MSVC compiler-produced x64 PE (`M31`)!
        let real_exe_bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        validate_pe_x64_bytes(&real_exe_bytes, "current_exe.exe")
            .expect("real compiler-produced PE32+ executable must pass");

        // Zero SectionAlignment/FileAlignment must fail (`M31`, `L12`)
        let mut zero_align = valid_pe.clone();
        zero_align[0x58 + 32..0x58 + 40].fill(0);
        assert!(validate_pe_x64_bytes(&zero_align, "wisp.exe").is_err());

        // Truncated minimal header (only MZ + PE + 0x8664, no optional header/sections) must fail (`M20`)!
        let mut tiny = vec![0_u8; 128];
        tiny[0] = b'M';
        tiny[1] = b'Z';
        tiny[0x3C..0x40].copy_from_slice(&0x40_u32.to_le_bytes());
        tiny[0x40..0x44].copy_from_slice(b"PE\0\0");
        tiny[0x44..0x46].copy_from_slice(&0x8664_u16.to_le_bytes());
        assert!(validate_pe_x64_bytes(&tiny, "wisp.exe").is_err());

        // DLL characteristic must fail
        let mut dll_pe = valid_pe.clone();
        dll_pe[0x44 + 18..0x44 + 20].copy_from_slice(&0x2002_u16.to_le_bytes());
        assert!(validate_pe_x64_bytes(&dll_pe, "wisp.exe").is_err());

        // Section raw data exceeding EOF must fail
        let mut bad_sec = valid_pe.clone();
        let sec = 0x44 + 20 + 112;
        bad_sec[sec + 16..sec + 20].copy_from_slice(&0x2000_u32.to_le_bytes());
        assert!(validate_pe_x64_bytes(&bad_sec, "wisp.exe").is_err());

        // Unaligned SizeOfRawData (not a multiple of FileAlignment 0x200) must fail (`M31`)
        let mut unaligned_raw = valid_pe.clone();
        unaligned_raw[sec + 16..sec + 20].copy_from_slice(&0x123_u32.to_le_bytes());
        assert!(validate_pe_x64_bytes(&unaligned_raw, "wisp.exe").is_err());

        // EntryPoint pointing into a non-executable section must fail (`M31`)
        let mut non_exec_ep = valid_pe.clone();
        non_exec_ep[sec + 36..sec + 40].copy_from_slice(&0x4000_0040_u32.to_le_bytes()); // READ | INITIALIZED_DATA (no EXECUTE)
        assert!(validate_pe_x64_bytes(&non_exec_ep, "wisp.exe").is_err());

        // Zero EntryPoint must fail for Wisp EXE binaries (`M31`)
        let mut zero_ep = valid_pe.clone();
        zero_ep[0x58 + 16..0x58 + 20].copy_from_slice(&0_u32.to_le_bytes());
        assert!(validate_pe_x64_bytes(&zero_ep, "wisp.exe").is_err());

        // Overlapping virtual ranges across two sections must fail (`M31`)
        let mut overlap_virt = vec![0_u8; 0x600];
        overlap_virt[..valid_pe.len()].copy_from_slice(&valid_pe);
        overlap_virt[0x44 + 2..0x44 + 4].copy_from_slice(&2_u16.to_le_bytes()); // NumberOfSections = 2
        overlap_virt[0x58 + 56..0x58 + 60].copy_from_slice(&0x3000_u32.to_le_bytes()); // SizeOfImage = 0x3000
        let sec2 = sec + 40;
        overlap_virt[sec2..sec2 + 6].copy_from_slice(b".rdata");
        overlap_virt[sec2 + 8..sec2 + 12].copy_from_slice(&0x200_u32.to_le_bytes()); // VirtualSize
        overlap_virt[sec2 + 12..sec2 + 16].copy_from_slice(&0x1000_u32.to_le_bytes()); // OVERLAPS sec1 VirtualAddress 0x1000!
        overlap_virt[sec2 + 16..sec2 + 20].copy_from_slice(&0x200_u32.to_le_bytes());
        overlap_virt[sec2 + 20..sec2 + 24].copy_from_slice(&0x400_u32.to_le_bytes());
        overlap_virt[sec2 + 36..sec2 + 40].copy_from_slice(&0x4000_0040_u32.to_le_bytes());
        assert!(validate_pe_x64_bytes(&overlap_virt, "wisp.exe").is_err());
    }
}
