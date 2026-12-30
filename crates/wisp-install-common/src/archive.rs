//! Single consolidated, strictly validated pure-Rust ZIP extractor shared by `wisp-setup` and
//! `replay-app`'s in-place updater.
//!
//! Enforces Wisp's narrow release ZIP contract:
//! - Bounded archive size (`<= 128 MiB`) and entry count (`<= PAYLOAD_INVENTORY_V1.len()`).
//! - Rejects multi-disk archives, ZIP64 sentinels/extra records, encryption, data descriptors,
//!   unknown general-purpose flags, non-regular/symlink/directory attributes, and trailing/gap
//!   bytes between the central directory and EOCD.
//! - Requires central-directory and local-file-header agreement on flags, compression, CRC-32,
//!   compressed/uncompressed sizes, and filename.
//! - Requires strictly disjoint `(lfh_offset..data_end)` byte ranges below `cd_offset`.
//! - Decompresses Deflate via low-level `flate2::Decompress`, requiring `Status::StreamEnd`,
//!   exact `total_in() == compressed_size`, and exact `total_out() == uncompressed_size`.
//! - Requires all mandatory inventory files (`wisp.exe`, `README.txt`, `LICENSE`) and validates
//!   `wisp.exe` as a non-empty Windows x64 PE executable.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use flate2::{Decompress, FlushDecompress, Status};

use crate::identity::{ExitReason, InstallError};
use crate::manifest::{
    InstalledFileRecord, MAX_RELEASE_ARCHIVE_BYTES, MAX_RELEASE_UNCOMPRESSED_BYTES,
    PAYLOAD_INVENTORY_V1, lookup_inventory_entry, sha256_hex_bytes, validate_pe_x64_bytes,
};
use crate::paths::{create_private_dir, reject_reparse_points_in_ancestry};

pub const MAX_ARCHIVE_BYTES: u64 = MAX_RELEASE_ARCHIVE_BYTES;
pub const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = MAX_RELEASE_UNCOMPRESSED_BYTES;
/// Only UTF-8 filename flag (bit 11) is allowed; encryption (bit 0), data descriptor (bit 3),
/// and all other GP flags are rejected.
const ALLOWED_GP_FLAGS_MASK: u16 = 0x0800;

#[derive(Clone, Debug)]
pub struct ExtractedPayloadFile {
    pub name: &'static str,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

#[must_use]
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn err_integrity(msg: impl Into<String>) -> InstallError {
    InstallError::new(ExitReason::PayloadIntegrity, msg)
}

fn read_u16_le(slice: &[u8], off: usize) -> Result<u16, InstallError> {
    let bytes: [u8; 2] = slice
        .get(off..off + 2)
        .ok_or_else(|| err_integrity("Unexpected EOF in release ZIP archive."))?
        .try_into()
        .map_err(|_| err_integrity("Invalid ZIP u16 field."))?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32_le(slice: &[u8], off: usize) -> Result<u32, InstallError> {
    let bytes: [u8; 4] = slice
        .get(off..off + 4)
        .ok_or_else(|| err_integrity("Unexpected EOF in release ZIP archive."))?
        .try_into()
        .map_err(|_| err_integrity("Invalid ZIP u32 field."))?;
    Ok(u32::from_le_bytes(bytes))
}

fn validate_extra_fields(extra: &[u8], context: &str) -> Result<(), InstallError> {
    let mut off = 0usize;
    while off < extra.len() {
        if off + 4 > extra.len() {
            return Err(err_integrity(format!(
                "Truncated ZIP extra field header in {context}."
            )));
        }
        let header_id = read_u16_le(extra, off)?;
        let data_size = usize::from(read_u16_le(extra, off + 2)?);
        let next = off
            .checked_add(4)
            .and_then(|v| v.checked_add(data_size))
            .ok_or_else(|| err_integrity(format!("ZIP extra field overflow in {context}.")))?;
        if next > extra.len() {
            return Err(err_integrity(format!(
                "ZIP extra field exceeds declared length in {context}."
            )));
        }
        // Reject ZIP64 extended info (0x0001), strong encryption / NTFS / Unix symlink extensions.
        // Only benign timestamp extras (0x5455 UT, 0x000A NTFS timestamps, 0x7875 Info-ZIP UID/GID)
        // are tolerated if emitted by standard ZIP producers; everything else is rejected.
        if !matches!(header_id, 0x5455 | 0x000A | 0x7875) {
            return Err(err_integrity(format!(
                "Unsupported ZIP extra field 0x{header_id:04X} in {context}."
            )));
        }
        off = next;
    }
    Ok(())
}

fn validate_entry_name(
    raw_name: &str,
) -> Result<&'static crate::manifest::PayloadInventoryEntry, InstallError> {
    if raw_name.is_empty()
        || raw_name.contains('\0')
        || raw_name.contains('\\')
        || raw_name.starts_with('/')
        || raw_name.contains(':')
        || raw_name.contains('/')
        || raw_name == "."
        || raw_name == ".."
    {
        return Err(err_integrity(format!(
            "Unsafe path entry in release ZIP: '{raw_name}'"
        )));
    }
    lookup_inventory_entry(raw_name).ok_or_else(|| {
        err_integrity(format!(
            "Unexpected file outside release ZIP allowlist: '{raw_name}'"
        ))
    })
}

fn decompress_deflate_exact(
    compressed: &[u8],
    expected_uncompressed: u64,
    entry_name: &str,
) -> Result<Vec<u8>, InstallError> {
    let expected_len = usize::try_from(expected_uncompressed)
        .map_err(|_| err_integrity(format!("Uncompressed size overflow for '{entry_name}'.")))?;
    let mut decomp = Decompress::new(false);
    let mut out = Vec::with_capacity(expected_len.min(64 * 1024 * 1024));
    let mut in_off = 0usize;
    let mut scratch = [0_u8; 64 * 1024];

    loop {
        let before_in = decomp.total_in();
        let before_out = decomp.total_out();
        // Use `FlushDecompress::None` for multi-chunk streaming into a fixed-size scratch buffer
        // (`FlushDecompress::Finish` tells miniz_oxide the single scratch buffer must fit the
        // entire uncompressed stream, which fails on payloads larger than `scratch.len()`).
        let status = decomp
            .decompress(&compressed[in_off..], &mut scratch, FlushDecompress::None)
            .map_err(|e| err_integrity(format!("Deflate decode failed for '{entry_name}': {e}")))?;
        let consumed = (decomp.total_in() - before_in) as usize;
        let produced = (decomp.total_out() - before_out) as usize;
        in_off += consumed;
        if out.len().saturating_add(produced) > expected_len {
            return Err(err_integrity(format!(
                "Decompressed output exceeded declared size for '{entry_name}'."
            )));
        }
        out.extend_from_slice(&scratch[..produced]);

        match status {
            Status::StreamEnd => break,
            Status::Ok | Status::BufError => {
                if consumed == 0 && produced == 0 {
                    return Err(err_integrity(format!(
                        "Truncated or stalled Deflate stream for '{entry_name}'."
                    )));
                }
            }
        }
    }

    if decomp.total_in() != compressed.len() as u64 {
        return Err(err_integrity(format!(
            "Deflate stream for '{entry_name}' left trailing unconsumed compressed bytes ({} != {}).",
            decomp.total_in(),
            compressed.len()
        )));
    }
    if decomp.total_out() != expected_uncompressed || out.len() != expected_len {
        return Err(err_integrity(format!(
            "Decompressed size mismatch for '{entry_name}' ({} != {expected_uncompressed}).",
            out.len()
        )));
    }
    Ok(out)
}

/// Strictly validate and extract every allowlisted file from an in-memory release ZIP slice.
pub fn extract_verified_zip_bytes(
    zip_bytes: &[u8],
) -> Result<Vec<ExtractedPayloadFile>, InstallError> {
    if (zip_bytes.len() as u64) > MAX_ARCHIVE_BYTES {
        return Err(err_integrity(
            "Release ZIP archive exceeds 128 MiB maximum size.",
        ));
    }
    if zip_bytes.len() < 22 {
        return Err(err_integrity("Release ZIP archive is empty or truncated."));
    }

    let search_start = zip_bytes.len().saturating_sub(65_535 + 22);
    let mut eocd_pos = None;
    for i in (search_start..=zip_bytes.len() - 22).rev() {
        if &zip_bytes[i..i + 4] == b"PK\x05\x06" {
            let comment_len = usize::from(read_u16_le(zip_bytes, i + 20)?);
            if i + 22 + comment_len == zip_bytes.len() {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos.ok_or_else(|| err_integrity("Release ZIP is missing EOCD record."))?;

    let disk_no = read_u16_le(zip_bytes, eocd_pos + 4)?;
    let cd_disk = read_u16_le(zip_bytes, eocd_pos + 6)?;
    let disk_entries = read_u16_le(zip_bytes, eocd_pos + 8)?;
    let total_entries = read_u16_le(zip_bytes, eocd_pos + 10)?;
    let cd_size_u32 = read_u32_le(zip_bytes, eocd_pos + 12)?;
    let cd_offset_u32 = read_u32_le(zip_bytes, eocd_pos + 16)?;

    if disk_no != 0
        || cd_disk != 0
        || disk_entries != total_entries
        || total_entries == u16::MAX
        || cd_size_u32 == u32::MAX
        || cd_offset_u32 == u32::MAX
    {
        return Err(err_integrity(
            "Unsupported multi-disk or ZIP64 release archive.",
        ));
    }
    if usize::from(total_entries) == 0 || usize::from(total_entries) > PAYLOAD_INVENTORY_V1.len() {
        return Err(err_integrity(format!(
            "Release ZIP entry count ({total_entries}) is outside allowed bounds (1..={}).",
            PAYLOAD_INVENTORY_V1.len()
        )));
    }

    let cd_size = cd_size_u32 as usize;
    let cd_offset = cd_offset_u32 as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| err_integrity("Central directory offset overflow."))?;
    if cd_end != eocd_pos {
        return Err(err_integrity(
            "Noncanonical ZIP layout: central directory does not end immediately before EOCD.",
        ));
    }
    let cd = zip_bytes
        .get(cd_offset..cd_end)
        .ok_or_else(|| err_integrity("Central directory exceeds ZIP bounds."))?;

    let mut out = Vec::with_capacity(usize::from(total_entries));
    let mut seen = HashSet::new();
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(usize::from(total_entries));
    let mut total_uncompressed = 0_u64;
    let mut pos = 0_usize;

    for _ in 0..total_entries {
        if pos + 46 > cd.len() || &cd[pos..pos + 4] != b"PK\x01\x02" {
            return Err(err_integrity(
                "Corrupt central directory entry in release ZIP.",
            ));
        }
        let version_made_by = read_u16_le(cd, pos + 4)?;
        let flags = read_u16_le(cd, pos + 8)?;
        let compression = read_u16_le(cd, pos + 10)?;
        let crc32 = read_u32_le(cd, pos + 16)?;
        let compressed_size_u32 = read_u32_le(cd, pos + 20)?;
        let uncompressed_size_u32 = read_u32_le(cd, pos + 24)?;
        let name_len = usize::from(read_u16_le(cd, pos + 28)?);
        let extra_len = usize::from(read_u16_le(cd, pos + 30)?);
        let comment_len = usize::from(read_u16_le(cd, pos + 32)?);
        let disk_start = read_u16_le(cd, pos + 34)?;
        let external_attrs = read_u32_le(cd, pos + 38)?;
        let lfh_offset_u32 = read_u32_le(cd, pos + 42)?;

        if disk_start != 0
            || compressed_size_u32 == u32::MAX
            || uncompressed_size_u32 == u32::MAX
            || lfh_offset_u32 == u32::MAX
        {
            return Err(err_integrity(
                "Unsupported multi-disk or ZIP64 entry in release ZIP.",
            ));
        }
        if (flags & !ALLOWED_GP_FLAGS_MASK) != 0 {
            return Err(err_integrity(format!(
                "Unsupported ZIP general-purpose flags 0x{flags:04X}."
            )));
        }

        // Reject Unix symlinks/directories/devices/FIFOs and DOS directory/volume/reparse bits.
        if (version_made_by >> 8) == 3 {
            let mode = (external_attrs >> 16) & 0o170000;
            if mode != 0 && mode != 0o100000 {
                return Err(err_integrity(format!(
                    "Non-regular Unix file mode 0o{mode:o} is not allowed in release ZIP."
                )));
            }
        }
        let dos_attrs = external_attrs & 0xFFFF;
        if (dos_attrs & (0x0010 | 0x0008 | 0x0400)) != 0 {
            return Err(err_integrity(format!(
                "Directory, volume, or reparse attributes (0x{dos_attrs:04X}) are not allowed in release ZIP."
            )));
        }

        let name_start = pos + 46;
        let name_end = name_start + name_len;
        let extra_end = name_end + extra_len;
        let entry_end = extra_end + comment_len;
        if entry_end > cd.len() {
            return Err(err_integrity("Central directory entry exceeds bounds."));
        }
        let raw_name = std::str::from_utf8(&cd[name_start..name_end])
            .map_err(|_| err_integrity("Non-UTF-8 filename in release ZIP."))?;
        let spec = validate_entry_name(raw_name)?;
        validate_extra_fields(&cd[name_end..extra_end], raw_name)?;

        if !seen.insert(spec.name.to_ascii_lowercase()) {
            return Err(err_integrity(format!(
                "Duplicate entry in release ZIP: '{raw_name}'"
            )));
        }

        let compressed_size = compressed_size_u32 as usize;
        let uncompressed_size = u64::from(uncompressed_size_u32);
        if uncompressed_size == 0 {
            return Err(err_integrity(format!(
                "Entry '{raw_name}' is empty (0 bytes); zero-length release payload files are disallowed."
            )));
        }
        if uncompressed_size > spec.max_uncompressed_bytes {
            return Err(err_integrity(format!(
                "Entry '{raw_name}' exceeds per-file size limit ({uncompressed_size} > {}).",
                spec.max_uncompressed_bytes
            )));
        }
        total_uncompressed = total_uncompressed.saturating_add(uncompressed_size);
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
            return Err(err_integrity(
                "Release ZIP exceeds 256 MiB total uncompressed safety limit.",
            ));
        }

        let lfh_offset = lfh_offset_u32 as usize;
        let lfh_end = lfh_offset
            .checked_add(30)
            .ok_or_else(|| err_integrity("Local file header offset overflow."))?;
        let lfh = zip_bytes
            .get(lfh_offset..lfh_end)
            .ok_or_else(|| err_integrity("Local file header out of bounds."))?;
        if &lfh[0..4] != b"PK\x03\x04" {
            return Err(err_integrity("Corrupt local file header in release ZIP."));
        }

        let lfh_flags = read_u16_le(lfh, 6)?;
        let lfh_compression = read_u16_le(lfh, 8)?;
        let lfh_crc32 = read_u32_le(lfh, 14)?;
        let lfh_comp_size = read_u32_le(lfh, 18)?;
        let lfh_uncomp_size = read_u32_le(lfh, 22)?;
        let lfh_name_len = usize::from(read_u16_le(lfh, 26)?);
        let lfh_extra_len = usize::from(read_u16_le(lfh, 28)?);

        if lfh_flags != flags
            || lfh_compression != compression
            || lfh_crc32 != crc32
            || lfh_comp_size != compressed_size_u32
            || lfh_uncomp_size != uncompressed_size_u32
        {
            return Err(err_integrity(format!(
                "Local file header metadata disagrees with central directory for '{raw_name}'."
            )));
        }

        let lfh_name_start = lfh_end;
        let lfh_name_end = lfh_name_start
            .checked_add(lfh_name_len)
            .ok_or_else(|| err_integrity("Local filename overflow."))?;
        let lfh_extra_end = lfh_name_end
            .checked_add(lfh_extra_len)
            .ok_or_else(|| err_integrity("Local extra field overflow."))?;
        let data_end = lfh_extra_end
            .checked_add(compressed_size)
            .ok_or_else(|| err_integrity("Compressed payload range overflow."))?;

        if data_end > cd_offset {
            return Err(err_integrity(format!(
                "Entry '{raw_name}' data overlaps or extends into central directory."
            )));
        }
        let lfh_name = zip_bytes
            .get(lfh_name_start..lfh_name_end)
            .ok_or_else(|| err_integrity("Local filename out of bounds."))?;
        if lfh_name != raw_name.as_bytes() {
            return Err(err_integrity(format!(
                "Local filename mismatch for '{raw_name}'."
            )));
        }
        let lfh_extra = zip_bytes
            .get(lfh_name_end..lfh_extra_end)
            .ok_or_else(|| err_integrity("Local extra field out of bounds."))?;
        validate_extra_fields(lfh_extra, raw_name)?;

        ranges.push((lfh_offset, data_end));

        let compressed = zip_bytes.get(lfh_extra_end..data_end).ok_or_else(|| {
            err_integrity(format!(
                "Compressed payload out of bounds for '{raw_name}'."
            ))
        })?;

        let plain = match compression {
            0 => {
                if compressed_size as u64 != uncompressed_size {
                    return Err(err_integrity(format!(
                        "Stored size mismatch for '{raw_name}'."
                    )));
                }
                compressed.to_vec()
            }
            8 => decompress_deflate_exact(compressed, uncompressed_size, raw_name)?,
            other => {
                return Err(err_integrity(format!(
                    "Unsupported ZIP compression method {other} for '{raw_name}'."
                )));
            }
        };

        if crc32_ieee(&plain) != crc32 {
            return Err(err_integrity(format!("CRC-32 mismatch for '{raw_name}'.")));
        }

        if matches!(spec.name, "wisp.exe" | "wisp-maintenance.exe") {
            validate_pe_x64_bytes(&plain, spec.name)?;
        }

        let sha256 = sha256_hex_bytes(&plain);
        out.push(ExtractedPayloadFile {
            name: spec.name,
            bytes: plain,
            sha256,
        });
        pos = entry_end;
    }

    if pos != cd.len() {
        return Err(err_integrity(
            "Central directory contains trailing unparsed bytes.",
        ));
    }

    // Require strictly disjoint local entry ranges covering 0..=cd_offset cleanly.
    ranges.sort_unstable_by_key(|&(start, _)| start);
    for pair in ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(err_integrity(
                "Overlapping local file entries detected in release ZIP.",
            ));
        }
    }

    for req in PAYLOAD_INVENTORY_V1.iter().filter(|e| e.required) {
        if !seen.contains(&req.name.to_ascii_lowercase()) {
            return Err(err_integrity(format!(
                "Release ZIP is missing required file '{}'.",
                req.name
            )));
        }
    }

    Ok(out)
}

/// Read a release ZIP file from disk (bounded by `MAX_ARCHIVE_BYTES`), strictly validate every
/// entry, and write files exclusively (`create_new(true)`) into a fresh private `stage_dir`.
pub fn extract_verified_zip_file_to_dir(
    zip_path: &Path,
    stage_dir: &Path,
) -> Result<Vec<InstalledFileRecord>, InstallError> {
    let meta = fs::metadata(zip_path).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Cannot read ZIP metadata '{}': {e}", zip_path.display()),
        )
    })?;
    if meta.len() > MAX_ARCHIVE_BYTES {
        return Err(err_integrity(
            "Release ZIP file exceeds 128 MiB safety limit.",
        ));
    }
    let bytes = fs::read(zip_path).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Cannot read release ZIP '{}': {e}", zip_path.display()),
        )
    })?;
    extract_verified_zip_bytes_to_dir(&bytes, stage_dir)
}

/// Strictly validate an in-memory release ZIP and write files exclusively into `stage_dir`.
pub fn extract_verified_zip_bytes_to_dir(
    zip_bytes: &[u8],
    stage_dir: &Path,
) -> Result<Vec<InstalledFileRecord>, InstallError> {
    let files = extract_verified_zip_bytes(zip_bytes)?;
    write_extracted_files_exclusively(&files, stage_dir)
}

/// Write validated payload files into a newly-created private `stage_dir` using `create_new(true)`.
pub fn write_extracted_files_exclusively(
    files: &[ExtractedPayloadFile],
    stage_dir: &Path,
) -> Result<Vec<InstalledFileRecord>, InstallError> {
    reject_reparse_points_in_ancestry(stage_dir)?;
    if stage_dir.exists() {
        fs::remove_dir_all(stage_dir).map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!(
                    "Failed clearing stale staging dir '{}': {e}",
                    stage_dir.display()
                ),
            )
        })?;
    }
    create_private_dir(stage_dir, true)?;

    let mut records = Vec::with_capacity(files.len());
    for file in files {
        let dst = stage_dir.join(file.name);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst)
            .map_err(|e| {
                InstallError::new(
                    ExitReason::FilesystemFailed,
                    format!("Failed creating staged file '{}': {e}", dst.display()),
                )
            })?;
        f.write_all(&file.bytes)
            .and_then(|()| f.sync_all())
            .map_err(|e| {
                InstallError::new(
                    ExitReason::FilesystemFailed,
                    format!("Failed writing staged file '{}': {e}", dst.display()),
                )
            })?;
        records.push(InstalledFileRecord {
            name: file.name.to_string(),
            sha256: file.sha256.clone(),
            size_bytes: file.bytes.len() as u64,
        });
    }
    Ok(records)
}

/// Build a canonical Deflate ZIP archive in memory (for unit tests across workspace crates).
#[cfg(any(test, feature = "test-helpers"))]
pub fn build_test_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::DeflateEncoder;

    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data) in entries {
        let local_off = out.len() as u32;
        let crc = crc32_ieee(data);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).unwrap();
        let comp = enc.finish().unwrap();

        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&8_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&comp);

        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&20_u16.to_le_bytes());
        cd.extend_from_slice(&20_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&8_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u32.to_le_bytes());
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::minimal_pe_x64_test_stub;

    #[test]
    fn crc32_ieee_matches_standard_and_large_vectors() {
        assert_eq!(crc32_ieee(b""), 0x0000_0000);
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(
            crc32_ieee(b"The quick brown fox jumps over the lazy dog"),
            0x414F_A339
        );
        // Verify SIMD chunk boundaries and unaligned tail lengths match bit-by-bit reference.
        let mut buf = Vec::with_capacity(4099);
        for i in 0..4099_usize {
            buf.push(((i.wrapping_mul(131) ^ (i >> 3)) & 0xFF) as u8);
        }
        for &len in &[1_usize, 7, 8, 15, 16, 63, 64, 65, 255, 1024, 4099] {
            let slice = &buf[..len];
            let mut expected = 0xFFFF_FFFF_u32;
            for &b in slice {
                expected ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (expected & 1).wrapping_neg();
                    expected = (expected >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            assert_eq!(crc32_ieee(slice), !expected, "mismatch at len={len}");
        }
    }

    #[test]
    fn strict_zip_validator_accepts_valid_bundle_and_rejects_malformed_variants() {
        let pe = minimal_pe_x64_test_stub();
        let valid = build_test_zip(&[
            ("wisp.exe", &pe),
            ("wisp-maintenance.exe", &pe),
            ("README.txt", b"Wisp README"),
            ("LICENSE", b"All rights reserved"),
        ]);
        let extracted = extract_verified_zip_bytes(&valid).expect("valid release ZIP passes");
        assert_eq!(extracted.len(), 4);

        // Missing required LICENSE -> rejected
        let missing_lic = build_test_zip(&[
            ("wisp.exe", &pe),
            ("wisp-maintenance.exe", &pe),
            ("README.txt", b"readme"),
        ]);
        assert!(extract_verified_zip_bytes(&missing_lic).is_err());

        // Missing required wisp-maintenance.exe -> rejected
        let missing_maint = build_test_zip(&[
            ("wisp.exe", &pe),
            ("README.txt", b"readme"),
            ("LICENSE", b"lic"),
        ]);
        assert!(extract_verified_zip_bytes(&missing_maint).is_err());

        // Non-PE wisp.exe -> rejected
        let bad_exe = build_test_zip(&[
            ("wisp.exe", b"not-a-pe"),
            ("wisp-maintenance.exe", &pe),
            ("README.txt", b"r"),
            ("LICENSE", b"l"),
        ]);
        assert!(extract_verified_zip_bytes(&bad_exe).is_err());

        // Traversal entry -> rejected
        let traversal = build_test_zip(&[
            ("wisp.exe", &pe),
            ("wisp-maintenance.exe", &pe),
            ("README.txt", b"r"),
            ("LICENSE", b"l"),
            ("../evil.exe", b"nope"),
        ]);
        assert!(extract_verified_zip_bytes(&traversal).is_err());

        // Tampered LFH compression flag disagreement -> rejected
        let mut lfh_mismatch = valid.clone();
        lfh_mismatch[8] = 0; // LFH says Stored while CD says Deflate
        assert!(extract_verified_zip_bytes(&lfh_mismatch).is_err());

        // Tampered EOCD disk entry count disagreement -> rejected
        let mut disk_mismatch = valid.clone();
        let eocd = disk_mismatch.len() - 22;
        disk_mismatch[eocd + 8] = 1; // disk_entries != total_entries
        assert!(extract_verified_zip_bytes(&disk_mismatch).is_err());

        // Gap between CD and EOCD -> rejected
        let mut gap_zip = valid.clone();
        let eocd = gap_zip.len() - 22;
        let cd_off = u32::from_le_bytes(gap_zip[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        gap_zip.insert(eocd, 0x90);
        // Shift nothing else so cd_end != eocd_pos
        // Multi-chunk (> 256 KiB) Deflate stream regression test (verifies streaming past 64 KiB scratch!)
        let mut big_pe = minimal_pe_x64_test_stub();
        for i in 0..300_000_usize {
            big_pe.push(((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8);
        }
        let big_zip = build_test_zip(&[
            ("wisp.exe", &big_pe),
            ("wisp-maintenance.exe", &big_pe),
            ("README.txt", b"Wisp README"),
            ("LICENSE", b"All rights reserved"),
        ]);
        let big_extracted =
            extract_verified_zip_bytes(&big_zip).expect("multi-chunk Deflate payload must succeed");
        assert_eq!(
            big_extracted
                .iter()
                .find(|f| f.name == "wisp.exe")
                .unwrap()
                .bytes,
            big_pe
        );

        let _ = cd_off;
        assert!(extract_verified_zip_bytes(&gap_zip).is_err());
    }
}
