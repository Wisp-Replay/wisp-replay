//! Pure-Rust build script that synthesizes a crisp obsidian+indigo+emerald `"W."` Win32 `.res`
//! icon resource (`RT_ICON` + `RT_GROUP_ICON` ID 1), `RT_VERSION` (`VS_VERSION_INFO`) file
//! metadata, and a Windows 10/11 `PerMonitorV2` application manifest (`RT_MANIFEST` ID 1) and
//! links them into `wisp.exe` with zero external tool dependencies.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const APP_MANIFEST_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="amd64" name="Wisp.Replay" type="win32"/>
  <description>Wisp — Zero-Bloat Windows Instant Replay Recorder</description>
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

/// Resolve the active Git directory and shared common directory for both normal checkouts
/// (`../../.git/` directory) and Git worktrees (`../../.git` file with `gitdir: <path>`).
fn resolve_git_dirs(repo_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return Some((dot_git.clone(), dot_git));
    }
    if dot_git.is_file() {
        println!("cargo:rerun-if-changed={}", dot_git.display());
        let raw = fs::read_to_string(&dot_git).ok()?;
        let gitdir_str = raw.trim().strip_prefix("gitdir:")?.trim();
        let git_dir = {
            let p = PathBuf::from(gitdir_str);
            if p.is_absolute() {
                p
            } else {
                repo_root.join(p)
            }
        };
        let common_file = git_dir.join("commondir");
        if common_file.is_file() {
            println!("cargo:rerun-if-changed={}", common_file.display());
        }
        let common_dir = fs::read_to_string(common_file)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|rel| {
                let p = PathBuf::from(rel);
                if p.is_absolute() { p } else { git_dir.join(p) }
            })
            .unwrap_or_else(|| git_dir.clone());
        return Some((git_dir, common_dir));
    }
    None
}

fn emit_build_metadata() {
    let git_sha = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let profile = env::var("PROFILE").unwrap_or_else(|_| "unknown".to_string());
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "unknown".to_string());

    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let build_ts = resolve_build_timestamp_utc(&profile);

    println!("cargo:rustc-env=WISP_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=WISP_BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=WISP_BUILD_TIMESTAMP_UTC={build_ts}");
    println!("cargo:rustc-env=WISP_TARGET_ARCH={target_arch}");

    if let Some((git_dir, common_dir)) = resolve_git_dirs(Path::new("../..")) {
        let head_path = git_dir.join("HEAD");
        if head_path.exists() {
            println!("cargo:rerun-if-changed={}", head_path.display());
            if let Ok(head) = fs::read_to_string(&head_path)
                && let Some(ref_path) = head.trim().strip_prefix("ref:")
            {
                let ref_rel = ref_path.trim();
                let local_ref = git_dir.join(ref_rel);
                let common_ref = common_dir.join(ref_rel);
                if local_ref.exists() {
                    println!("cargo:rerun-if-changed={}", local_ref.display());
                } else if common_ref.exists() {
                    println!("cargo:rerun-if-changed={}", common_ref.display());
                } else {
                    // A commit on a packed (or unborn) branch creates a loose ref
                    // without touching HEAD or packed-refs. Watch its nearest existing
                    // directory until the loose file can be tracked directly.
                    if let Some(parent) = common_ref.ancestors().skip(1).find(|p| p.is_dir()) {
                        println!("cargo:rerun-if-changed={}", parent.display());
                    }
                    let packed = common_dir.join("packed-refs");
                    if packed.exists() {
                        println!("cargo:rerun-if-changed={}", packed.display());
                    }
                }
            }
        }
    }
}

fn resolve_build_timestamp_utc(profile: &str) -> String {
    if let Ok(raw) = env::var("SOURCE_DATE_EPOCH")
        && let Ok(secs) = raw.trim().parse::<u64>()
    {
        return format_utc_epoch(secs);
    }
    // Use the deterministic HEAD commit timestamp in non-release profiles so Cargo/sccache
    // fingerprints remain stable across repeated dev/test builds and worktrees.
    if profile != "release"
        && let Some(secs) = Command::new("git")
            .args(["show", "-s", "--format=%ct", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
    {
        return format_utc_epoch(secs);
    }
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format_utc_epoch(now_secs)
}

fn format_utc_epoch(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Howard Hinnant civil_from_days algorithm (exact proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02} UTC")
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/wisp_icon.ico");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    println!("cargo:rerun-if-env-changed=WISP_SETUP_VERSION");
    emit_build_metadata();
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR set"));
    let res_path = out_dir.join("app_resources.res");

    let pkg_version = env::var("WISP_SETUP_VERSION")
        .ok()
        .map(|s| s.trim().trim_start_matches(['v', 'V']).to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string()));
    let version_info = build_version_info(&pkg_version);

    let mut res = Vec::new();
    // 1. Standard 32-byte empty Win32 `.res` file header.
    write_res_header(&mut res, 0, 32, 0, 0);

    // 2. Pack multi-size official Wisp logo (`assets/wisp_icon.ico`: 16, 32, 48, 256) into
    //    `RT_ICON` (IDs 1..=N) + `RT_GROUP_ICON` (ID 1), falling back to synthesized 32x32 DIB.
    let ico_path = PathBuf::from("assets/wisp_icon.ico");
    if let Ok(ico_bytes) = fs::read(&ico_path)
        && let Some((icons, group_dir)) = parse_ico_for_res(&ico_bytes)
    {
        for (idx, icon_data) in icons.iter().enumerate() {
            write_res_entry(&mut res, 3, (idx + 1) as u16, icon_data);
        }
        write_res_entry(&mut res, 14, 1, &group_dir);
    } else {
        let icon_dib = build_32x32_icon_dib();
        let group_dir = build_group_icon_dir(32, 32, icon_dib.len() as u32, 1);
        write_res_entry(&mut res, 3, 1, &icon_dib);
        write_res_entry(&mut res, 14, 1, &group_dir);
    }

    // 3. RT_VERSION (type = 16, name = 1)
    write_res_entry(&mut res, 16, 1, &version_info);

    // 4. RT_MANIFEST (type = 24, name = 1): Windows 10/11 compatibility + PerMonitorV2 DPI
    //    awareness so the resident daemon's DirectComposition overlays (`hud.rs`, `toast.rs`,
    //    `tray_menu.rs`) render at native physical pixels and stay MPO-eligible over games.
    write_res_entry(&mut res, 24, 1, APP_MANIFEST_XML.as_bytes());

    fs::write(&res_path, &res).expect("failed to write app_resources.res");
    println!("cargo:rustc-link-arg-bins={}", res_path.display());

    // Delay-load Media Foundation & D3DCompiler on MSVC so the background NVIDIA recorder daemon
    // (Direct NVENC + pure-Rust AAC + zero-OpenGL native Win32 HUD) never maps `mfplat.dll`,
    // `mfreadwrite.dll`, or `d3dcompiler_47.dll` into memory unless MF fallback or `--app-window` runs!
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-lib=delayimp");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:mfplat.dll");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:mfreadwrite.dll");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3dcompiler_47.dll");
        println!("cargo:rustc-link-arg-bins=/IGNORE:4199");
    }
}

/// Render a 32×32 obsidian (`#09090B`) badge with crisp indigo border (`#6366F1`), bold white
/// `"W"` glyph, and glowing emerald (`#22C55E`) live dot as a Win32 `RT_ICON` BITMAPINFOHEADER +
/// bottom-up 32-bit BGRA XOR mask + 1-bit AND mask.
fn build_32x32_icon_dib() -> Vec<u8> {
    const W: usize = 32;
    const H: usize = 32;

    let mut rgba = vec![[9_u8, 9, 11, 255]; W * H];

    // 2px crisp indigo architectural border (`#6366F1`)
    for y in 0..H {
        for x in 0..W {
            if !(2..W - 2).contains(&x) || !(2..H - 2).contains(&y) {
                rgba[y * W + x] = [99, 102, 241, 255];
            } else if x == 2 || x == W - 3 || y == 2 || y == H - 3 {
                rgba[y * W + x] = [24, 24, 48, 255];
            }
        }
    }

    // Crisp geometric white "W" (4 connected strokes, x=5..21, y=9..23)
    let mut set_px = |x: usize, y: usize, col: [u8; 4]| {
        if x < W && y < H {
            rgba[y * W + x] = col;
        }
    };
    let seg_dist = |px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32| -> f32 {
        let vx = bx - ax;
        let vy = by - ay;
        let len2 = vx * vx + vy * vy;
        let t = if len2 > 0.0 {
            (((px - ax) * vx + (py - ay) * vy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let cx = ax + t * vx;
        let cy = ay + t * vy;
        ((px - cx) * (px - cx) + (py - cy) * (py - cy)).sqrt()
    };
    let white = [248, 248, 252, 255];
    let strokes = [
        (6.0_f32, 9.5_f32, 9.0_f32, 22.0_f32),
        (9.0, 22.0, 13.0, 14.0),
        (13.0, 14.0, 17.0, 22.0),
        (17.0, 22.0, 20.0, 9.5),
    ];
    for y in 7..=25 {
        for x in 4..=22 {
            let fx = x as f32;
            let fy = y as f32;
            let d = strokes
                .iter()
                .map(|&(ax, ay, bx, by)| seg_dist(fx, fy, ax, ay, bx, by))
                .fold(f32::INFINITY, f32::min);
            if d <= 1.45 {
                set_px(x, y, white);
            }
        }
    }

    // Emerald live recording dot in bottom-right (`#22C55E`, center 24.5, 21.5, r=3.0)
    let emerald = [34, 197, 94, 255];
    for y in 18..=26 {
        for x in 21..=28 {
            let dx = x as f32 - 24.5;
            let dy = y as f32 - 21.5;
            if dx * dx + dy * dy <= 9.0 {
                set_px(x, y, emerald);
            }
        }
    }

    let and_mask_len = (W / 8) * H; // 128 bytes
    let xor_len = W * H * 4;
    let mut out = Vec::with_capacity(40 + xor_len + and_mask_len);

    // BITMAPINFOHEADER (biHeight = 2 * H for XOR + AND masks)
    out.extend_from_slice(&40_u32.to_le_bytes());
    out.extend_from_slice(&(W as i32).to_le_bytes());
    out.extend_from_slice(&((H * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32_u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0_u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&((xor_len + and_mask_len) as u32).to_le_bytes());
    out.extend_from_slice(&0_i32.to_le_bytes());
    out.extend_from_slice(&0_i32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());

    // Bottom-up BGRA XOR bitmap
    for y in (0..H).rev() {
        for x in 0..W {
            let [r, g, b, a] = rgba[y * W + x];
            out.extend_from_slice(&[b, g, r, a]);
        }
    }
    // All-zero AND mask (alpha channel controls opacity)
    out.resize(out.len() + and_mask_len, 0);
    out
}

/// Parse a standard multi-size Windows `.ico` file into individual `RT_ICON` payloads and a
/// matching `RT_GROUP_ICON` (`GRPICONDIR`) resource directory.
fn parse_ico_for_res(ico: &[u8]) -> Option<(Vec<Vec<u8>>, Vec<u8>)> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }

    let mut icons = Vec::with_capacity(count);
    let mut group_dir = Vec::with_capacity(6 + count * 14);
    group_dir.extend_from_slice(&0_u16.to_le_bytes()); // idReserved
    group_dir.extend_from_slice(&1_u16.to_le_bytes()); // idType = 1
    group_dir.extend_from_slice(&(count as u16).to_le_bytes());

    for i in 0..count {
        let base = 6 + i * 16;
        let w = ico[base];
        let h = ico[base + 1];
        let color_count = ico[base + 2];
        let planes = u16::from_le_bytes([ico[base + 4], ico[base + 5]]).max(1);
        let bpp = u16::from_le_bytes([ico[base + 6], ico[base + 7]]).max(32);
        let size = u32::from_le_bytes(ico[base + 8..base + 12].try_into().ok()?) as usize;
        let off = u32::from_le_bytes(ico[base + 12..base + 16].try_into().ok()?) as usize;
        if size == 0 || off.checked_add(size)? > ico.len() {
            return None;
        }
        icons.push(ico[off..off + size].to_vec());
        // GRPICONDIRENTRY (14 bytes)
        group_dir.push(w);
        group_dir.push(h);
        group_dir.push(color_count);
        group_dir.push(0); // bReserved
        group_dir.extend_from_slice(&planes.to_le_bytes());
        group_dir.extend_from_slice(&bpp.to_le_bytes());
        group_dir.extend_from_slice(&(size as u32).to_le_bytes());
        group_dir.extend_from_slice(&((i + 1) as u16).to_le_bytes());
    }
    Some((icons, group_dir))
}

fn build_group_icon_dir(w: u8, h: u8, bytes_in_res: u32, icon_id: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(20);
    out.extend_from_slice(&0_u16.to_le_bytes()); // idReserved
    out.extend_from_slice(&1_u16.to_le_bytes()); // idType = 1 (icon)
    out.extend_from_slice(&1_u16.to_le_bytes()); // idCount = 1
    // GRPICONDIRENTRY (14 bytes)
    out.push(w);
    out.push(h);
    out.push(0); // bColorCount
    out.push(0); // bReserved
    out.extend_from_slice(&1_u16.to_le_bytes()); // wPlanes
    out.extend_from_slice(&32_u16.to_le_bytes()); // wBitCount
    out.extend_from_slice(&bytes_in_res.to_le_bytes());
    out.extend_from_slice(&icon_id.to_le_bytes());
    out
}

fn write_res_header(buf: &mut Vec<u8>, data_size: u32, header_size: u32, rtype: u16, rname: u16) {
    buf.extend_from_slice(&data_size.to_le_bytes());
    buf.extend_from_slice(&header_size.to_le_bytes());
    // Ordinal type (0xFFFF, id)
    buf.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    buf.extend_from_slice(&rtype.to_le_bytes());
    // Ordinal name (0xFFFF, id)
    buf.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    buf.extend_from_slice(&rname.to_le_bytes());
    buf.extend_from_slice(&0_u32.to_le_bytes()); // DataVersion
    buf.extend_from_slice(&0x1030_u16.to_le_bytes()); // MemoryFlags (MOVEABLE | PURE)
    buf.extend_from_slice(&0x0409_u16.to_le_bytes()); // LanguageId (en-US)
    buf.extend_from_slice(&0_u32.to_le_bytes()); // Version
    buf.extend_from_slice(&0_u32.to_le_bytes()); // Characteristics
}

fn write_res_entry(buf: &mut Vec<u8>, rtype: u16, rname: u16, data: &[u8]) {
    write_res_header(buf, data.len() as u32, 32, rtype, rname);
    buf.extend_from_slice(data);
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn push_utf16_z(buf: &mut Vec<u8>, s: &str) {
    for unit in s.encode_utf16().chain(std::iter::once(0)) {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn write_ver_block(
    key: &str,
    value_type: u16,
    value_len_field: u16,
    value_bytes: &[u8],
    children: &[Vec<u8>],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0_u16.to_le_bytes()); // wLength placeholder
    out.extend_from_slice(&value_len_field.to_le_bytes());
    out.extend_from_slice(&value_type.to_le_bytes());
    push_utf16_z(&mut out, key);
    pad4(&mut out);
    if !value_bytes.is_empty() {
        out.extend_from_slice(value_bytes);
    }
    for child in children {
        pad4(&mut out);
        out.extend_from_slice(child);
    }
    let total_len = u16::try_from(out.len()).expect("VS_VERSIONINFO block fits in u16");
    out[0..2].copy_from_slice(&total_len.to_le_bytes());
    out
}

fn write_ver_string(key: &str, value: &str) -> Vec<u8> {
    let units: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let mut value_bytes = Vec::with_capacity(units.len() * 2);
    for unit in &units {
        value_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    write_ver_block(key, 1, units.len() as u16, &value_bytes, &[])
}

fn parse_semver_quad(version: &str) -> (u16, u16, u16, u16, bool) {
    let is_prerelease = version.contains('-');
    let core = version.split(['-', '+']).next().unwrap_or("0.1.0");
    let mut parts = core.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    let build = parts.next().unwrap_or(0);
    (major, minor, patch, build, is_prerelease)
}

fn build_version_info(pkg_version: &str) -> Vec<u8> {
    let (major, minor, patch, build, is_prerelease) = parse_semver_quad(pkg_version);
    let file_ver_ms = (u32::from(major) << 16) | u32::from(minor);
    let file_ver_ls = (u32::from(patch) << 16) | u32::from(build);
    let file_flags: u32 = if is_prerelease { 0x0000_0002 } else { 0 }; // VS_FF_PRERELEASE

    let mut fixed = Vec::with_capacity(52);
    for word in [
        0xFEEF_04BD_u32, // dwSignature
        0x0001_0000,     // dwStrucVersion
        file_ver_ms,     // dwFileVersionMS
        file_ver_ls,     // dwFileVersionLS
        file_ver_ms,     // dwProductVersionMS
        file_ver_ls,     // dwProductVersionLS
        0x0000_003F,     // dwFileFlagsMask (VS_FFI_FILEFLAGSMASK)
        file_flags,      // dwFileFlags
        0x0004_0004,     // dwFileOS (VOS_NT_WINDOWS32)
        0x0000_0001,     // dwFileType (VFT_APP)
        0,               // dwFileSubtype
        0,               // dwFileDateMS
        0,               // dwFileDateLS
    ] {
        fixed.extend_from_slice(&word.to_le_bytes());
    }

    let dotted_quad = format!("{major}.{minor}.{patch}.{build}");
    let strings = vec![
        write_ver_string("CompanyName", "Wisp"),
        write_ver_string(
            "FileDescription",
            "Wisp — Zero-Bloat Windows Instant Replay Recorder",
        ),
        write_ver_string("FileVersion", &dotted_quad),
        write_ver_string("InternalName", "wisp"),
        write_ver_string(
            "LegalCopyright",
            "Copyright (c) 2026 Wisp. All rights reserved.",
        ),
        write_ver_string("OriginalFilename", "wisp.exe"),
        write_ver_string("ProductName", "Wisp Replay"),
        write_ver_string("ProductVersion", pkg_version),
    ];
    let string_table = write_ver_block("040904b0", 1, 0, &[], &strings);
    let string_file_info = write_ver_block("StringFileInfo", 1, 0, &[], &[string_table]);

    let translation_bytes = [0x09_u8, 0x04, 0xB0, 0x04]; // 0x0409 (en-US), 0x04B0 (Unicode)
    let translation = write_ver_block("Translation", 0, 4, &translation_bytes, &[]);
    let var_file_info = write_ver_block("VarFileInfo", 1, 0, &[], &[translation]);

    write_ver_block(
        "VS_VERSION_INFO",
        0,
        fixed.len() as u16,
        &fixed,
        &[string_file_info, var_file_info],
    )
}
