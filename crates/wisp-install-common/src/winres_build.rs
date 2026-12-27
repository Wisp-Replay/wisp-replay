//! Shared build-time Win32 `.res` resource compiler, strict SemVer 2.0.0 validator, and ICO
//! parser included directly by `wisp-setup/build.rs` and `wisp-maintenance/build.rs` (`L6`, `L7`).

use std::fs;
use std::path::Path;

pub const MAX_ICO_IMAGES: usize = 32;
pub const MAX_SINGLE_ICO_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TOTAL_RES_BYTES: usize = 16 * 1024 * 1024;

pub struct VersionInfoMeta<'a> {
    pub pkg_version: &'a str,
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
    pub file_description: &'a str,
    pub internal_name: &'a str,
    pub original_filename: &'a str,
}

/// Strictly validate SemVer 2.0.0 bare version strings (`MAJOR.MINOR.PATCH[-prerelease]`) with
/// Win32 `WORD` numeric bounds (`0..=65535`) and no leading zeroes on numeric identifiers (`L7`).
pub fn parse_strict_semver(raw: &str) -> Result<(u16, u16, u16), String> {
    if raw.is_empty() || raw.len() > 64 {
        return Err(format!("Invalid release version length: '{raw}'"));
    }
    if raw.starts_with(['v', 'V']) {
        return Err(format!(
            "Release version must be bare SemVer without leading 'v': '{raw}'"
        ));
    }
    if raw.contains('+') {
        return Err(format!(
            "Build metadata ('+') is not permitted in Windows release version '{raw}'"
        ));
    }
    let (core, pre) = match raw.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (raw, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return Err(format!(
            "Release version must have MAJOR.MINOR.PATCH: '{raw}'"
        ));
    }
    let mut nums = [0_u16; 3];
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty()
            || !part.bytes().all(|b| b.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return Err(format!("Invalid numeric SemVer part '{part}' in '{raw}'"));
        }
        nums[idx] = part
            .parse::<u16>()
            .map_err(|_| format!("SemVer component '{part}' exceeds 0..=65535 in '{raw}'"))?;
    }
    if let Some(prerelease) = pre {
        if prerelease.is_empty() {
            return Err(format!("Empty prerelease suffix in '{raw}'"));
        }
        for ident in prerelease.split('.') {
            if ident.is_empty()
                || !ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(format!(
                    "Invalid prerelease identifier '{ident}' in '{raw}'"
                ));
            }
            // SemVer 2.0.0 §9: numeric prerelease identifiers MUST NOT include leading zeroes.
            if ident.bytes().all(|b| b.is_ascii_digit())
                && ident.len() > 1
                && ident.starts_with('0')
            {
                return Err(format!(
                    "Numeric prerelease identifier '{ident}' has forbidden leading zero in '{raw}'"
                ));
            }
        }
    }
    Ok((nums[0], nums[1], nums[2]))
}

pub fn build_windows_res_file(
    out_path: &Path,
    ico_path: &Path,
    meta: &VersionInfoMeta<'_>,
    manifest_xml: &str,
) -> Result<(), String> {
    let mut res = Vec::new();
    write_res_header(&mut res, 0, 32, 0, 0);

    let ico_bytes = fs::read(ico_path).map_err(|e| {
        format!(
            "Required icon '{}' could not be read: {e}",
            ico_path.display()
        )
    })?;
    let (icons, group_dir) = parse_ico_for_res_strict(&ico_bytes)
        .map_err(|e| format!("Required icon '{}' is invalid: {e}", ico_path.display()))?;
    for (idx, icon_data) in icons.iter().enumerate() {
        let id = u16::try_from(idx + 1).map_err(|_| "Icon resource ID overflow".to_string())?;
        write_res_entry(&mut res, 3, id, icon_data)?;
    }
    write_res_entry(&mut res, 14, 1, &group_dir)?;

    let version_info = build_version_info(meta)?;
    write_res_entry(&mut res, 16, 1, &version_info)?;
    write_res_entry(&mut res, 24, 1, manifest_xml.as_bytes())?;

    if res.len() > MAX_TOTAL_RES_BYTES {
        return Err(format!(
            "Generated Win32 .res exceeds {MAX_TOTAL_RES_BYTES} bytes ({})",
            res.len()
        ));
    }
    fs::write(out_path, &res)
        .map_err(|e| format!("Failed writing Win32 .res '{}': {e}", out_path.display()))?;
    Ok(())
}

fn parse_ico_for_res_strict(ico: &[u8]) -> Result<(Vec<Vec<u8>>, Vec<u8>), String> {
    if ico.len() < 6 {
        return Err("ICO file truncated".into());
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = usize::from(u16::from_le_bytes([ico[4], ico[5]]));
    if reserved != 0 || ico_type != 1 || count == 0 || count > MAX_ICO_IMAGES {
        return Err(format!(
            "Unsupported ICO header (type={ico_type}, count={count})"
        ));
    }
    let dir_end = 6usize
        .checked_add(count * 16)
        .ok_or_else(|| "ICO directory overflow".to_string())?;
    if ico.len() < dir_end {
        return Err("ICO directory extends past EOF".into());
    }

    let mut icons = Vec::with_capacity(count);
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(count);
    let mut group_dir = Vec::with_capacity(6 + count * 14);
    group_dir.extend_from_slice(&0_u16.to_le_bytes());
    group_dir.extend_from_slice(&1_u16.to_le_bytes());
    group_dir.extend_from_slice(
        &u16::try_from(count)
            .map_err(|_| "ICO count overflow".to_string())?
            .to_le_bytes(),
    );

    for i in 0..count {
        let off = 6 + i * 16;
        let bytes_in_res =
            u32::from_le_bytes([ico[off + 8], ico[off + 9], ico[off + 10], ico[off + 11]]) as usize;
        let img_offset =
            u32::from_le_bytes([ico[off + 12], ico[off + 13], ico[off + 14], ico[off + 15]])
                as usize;
        if bytes_in_res == 0 || bytes_in_res > MAX_SINGLE_ICO_BYTES || img_offset < dir_end {
            return Err(format!("ICO entry {i} has invalid offset/size"));
        }
        let img_end = img_offset
            .checked_add(bytes_in_res)
            .ok_or_else(|| "ICO image offset overflow".to_string())?;
        if img_end > ico.len() {
            return Err(format!("ICO entry {i} extends past EOF"));
        }
        ranges.push((img_offset, img_end));
        icons.push(ico[img_offset..img_end].to_vec());

        group_dir.extend_from_slice(&ico[off..off + 8]);
        group_dir.extend_from_slice(
            &u32::try_from(bytes_in_res)
                .map_err(|_| "ICO entry size overflow".to_string())?
                .to_le_bytes(),
        );
        group_dir.extend_from_slice(
            &u16::try_from(i + 1)
                .map_err(|_| "ICO entry ID overflow".to_string())?
                .to_le_bytes(),
        );
    }

    ranges.sort_unstable_by_key(|&(s, _)| s);
    for pair in ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err("ICO contains overlapping image payloads".into());
        }
    }
    Ok((icons, group_dir))
}

fn write_res_header(
    out: &mut Vec<u8>,
    data_size: u32,
    header_size: u32,
    res_type: u16,
    res_id: u16,
) {
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0x0030_u16.to_le_bytes());
    out.extend_from_slice(&0x0409_u16.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
}

fn write_res_entry(
    out: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    data: &[u8],
) -> Result<(), String> {
    let data_len =
        u32::try_from(data.len()).map_err(|_| "Resource entry exceeds u32::MAX".to_string())?;
    write_res_header(out, data_len, 32, res_type, res_id);
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    Ok(())
}

fn encode_utf16_z(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((s.len() + 1) * 2);
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

fn align4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn write_ver_block(
    key: &str,
    val_type: u16,
    val_len: u16,
    value: &[u8],
    children: &[Vec<u8>],
) -> Result<Vec<u8>, String> {
    let mut blk = Vec::new();
    blk.extend_from_slice(&0_u16.to_le_bytes());
    blk.extend_from_slice(&val_len.to_le_bytes());
    blk.extend_from_slice(&val_type.to_le_bytes());
    blk.extend_from_slice(&encode_utf16_z(key));
    align4(&mut blk);
    blk.extend_from_slice(value);
    for child in children {
        align4(&mut blk);
        blk.extend_from_slice(child);
    }
    let total_len = u16::try_from(blk.len())
        .map_err(|_| "VS_VERSION_INFO block exceeds 65535 bytes".to_string())?;
    blk[0..2].copy_from_slice(&total_len.to_le_bytes());
    Ok(blk)
}

fn write_ver_string(name: &str, value: &str) -> Result<Vec<u8>, String> {
    let val_bytes = encode_utf16_z(value);
    let val_words = u16::try_from(val_bytes.len() / 2)
        .map_err(|_| "VS_VERSION_INFO string exceeds u16".to_string())?;
    write_ver_block(name, 1, val_words, &val_bytes, &[])
}

fn build_version_info(meta: &VersionInfoMeta<'_>) -> Result<Vec<u8>, String> {
    let build = 0_u16;
    let ver_ms = (u32::from(meta.major) << 16) | u32::from(meta.minor);
    let ver_ls = (u32::from(meta.patch) << 16) | u32::from(build);

    let mut fixed = Vec::with_capacity(52);
    for word in [
        0xFEEF_04BD_u32,
        0x0001_0000_u32,
        ver_ms,
        ver_ls,
        ver_ms,
        ver_ls,
        0x0000_003F_u32,
        0x0000_0000_u32,
        0x0004_0004_u32,
        0x0000_0001_u32,
        0x0000_0000_u32,
        0x0000_0000_u32,
        0x0000_0000_u32,
    ] {
        fixed.extend_from_slice(&word.to_le_bytes());
    }

    let dotted_quad = format!("{}.{}.{}.{}", meta.major, meta.minor, meta.patch, build);
    let strings = vec![
        write_ver_string("CompanyName", "Wisp")?,
        write_ver_string("FileDescription", meta.file_description)?,
        write_ver_string("FileVersion", &dotted_quad)?,
        write_ver_string("InternalName", meta.internal_name)?,
        write_ver_string(
            "LegalCopyright",
            "Copyright (c) 2026 Wisp. All rights reserved.",
        )?,
        write_ver_string("OriginalFilename", meta.original_filename)?,
        write_ver_string("ProductName", "Wisp Replay")?,
        write_ver_string("ProductVersion", meta.pkg_version)?,
    ];
    let string_table = write_ver_block("040904b0", 1, 0, &[], &strings)?;
    let string_file_info = write_ver_block("StringFileInfo", 1, 0, &[], &[string_table])?;

    let translation_bytes = [0x09_u8, 0x04, 0xB0, 0x04];
    let translation = write_ver_block("Translation", 0, 4, &translation_bytes, &[])?;
    let var_file_info = write_ver_block("VarFileInfo", 1, 0, &[], &[translation])?;

    let fixed_len =
        u16::try_from(fixed.len()).map_err(|_| "VS_FIXEDFILEINFO overflow".to_string())?;
    write_ver_block(
        "VS_VERSION_INFO",
        0,
        fixed_len,
        &fixed,
        &[string_file_info, var_file_info],
    )
}
