//! H.264, HEVC (H.265), and AV1 bitstream helpers (pure Rust).

use std::io::{self, Write};

pub const NAL_TYPE_IDR: u8 = 5;
pub const NAL_TYPE_SPS: u8 = 7;
pub const NAL_TYPE_PPS: u8 = 8;
pub const NAL_TYPE_AUD: u8 = 9;

pub const HEVC_NAL_VPS: u8 = 32;
pub const HEVC_NAL_SPS: u8 = 33;
pub const HEVC_NAL_PPS: u8 = 34;
pub const HEVC_NAL_AUD: u8 = 35;

pub const AV1_OBU_SEQUENCE_HEADER: u8 = 1;
pub const AV1_OBU_FRAME_HEADER: u8 = 3;
pub const AV1_OBU_FRAME: u8 = 6;

/// Extract the 5-bit H.264 `nal_unit_type` from the first byte of a raw NAL unit.
#[must_use]
pub fn nal_unit_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| b & 0x1F)
}

const NON_MSB_U64: u64 = 0x7F7F_7F7F_7F7F_7F7F;

#[inline]
fn has_avx2() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        false
    }
}

/// Check if `data[pos..]` starts immediately with a 3-byte (`00 00 01`) or 4-byte (`00 00 00 01`)
/// Annex-B start code, returning `(code_pos, payload_start)`.
#[inline]
fn start_code_at(data: &[u8], pos: usize) -> Option<(usize, usize)> {
    if pos + 2 < data.len() && data[pos] == 0 && data[pos + 1] == 0 {
        if data[pos + 2] == 1 {
            return Some((pos, pos + 3));
        }
        if pos + 3 < data.len() && data[pos + 2] == 0 && data[pos + 3] == 1 {
            return Some((pos, pos + 4));
        }
    }
    None
}

/// Reference scalar Annex-B start code finder: returns the earliest `(code_pos, payload_start)`
/// with `code_pos >= from`.
#[inline]
fn find_next_start_code_scalar(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, i + 3));
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, i + 4));
            }
        }
        i += 1;
    }
    None
}

/// Borrow-free exact zero-byte mask for 8 little-endian bytes:
/// bit `8*k + 7` is `1` iff byte `k == 0x00`; all other bits are `0`.
#[inline(always)]
fn exact_zero_byte_mask_le(w: u64) -> u64 {
    !(((w & NON_MSB_U64) + NON_MSB_U64) | w | NON_MSB_U64)
}

/// Given the index `second_zero >= from + 1` of the second byte in a verified `00 00` pair,
/// check whether `data[second_zero + 1] == 0x01` and resolve the exact 3- or 4-byte start code.
#[inline]
fn match_zero_pair_at(data: &[u8], from: usize, second_zero: usize) -> Option<(usize, usize)> {
    let p = second_zero + 1;
    if p < data.len() && data[p] == 1 {
        let code_pos = if p >= from + 3 && data[p - 3] == 0 {
            p - 3
        } else {
            p - 2
        };
        return Some((code_pos, p + 1));
    }
    None
}

/// Portable safe SWAR `u64` Annex-B start code finder using borrow-free `00 00` pair detection
/// (16 bytes per branch).
fn find_next_start_code_swar(data: &[u8], from: usize) -> Option<(usize, usize)> {
    if from + 2 >= data.len() {
        return None;
    }
    let mut pos = from;
    // `0x80` iff `pos > from && data[pos - 1] == 0`, else `0`.
    let mut prev_zero = 0_u64;

    while pos + 16 <= data.len() {
        let w0 = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        let w1 = u64::from_le_bytes(data[pos + 8..pos + 16].try_into().unwrap());
        let z0 = exact_zero_byte_mask_le(w0);
        let p0 = z0 & ((z0 << 8) | prev_zero);
        let mid_zero = z0 >> 56;
        let z1 = exact_zero_byte_mask_le(w1);
        let p1 = z1 & ((z1 << 8) | mid_zero);
        prev_zero = z1 >> 56;

        if (p0 | p1) != 0 {
            let mut pairs = p0;
            while pairs != 0 {
                let b = (pairs.trailing_zeros() >> 3) as usize;
                pairs &= pairs - 1;
                if let Some(found) = match_zero_pair_at(data, from, pos + b) {
                    return Some(found);
                }
            }
            let mut pairs = p1;
            while pairs != 0 {
                let b = (pairs.trailing_zeros() >> 3) as usize;
                pairs &= pairs - 1;
                if let Some(found) = match_zero_pair_at(data, from, pos + 8 + b) {
                    return Some(found);
                }
            }
        }
        pos += 16;
    }

    if pos + 8 <= data.len() {
        let w = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        let z = exact_zero_byte_mask_le(w);
        let mut pairs = z & ((z << 8) | prev_zero);
        while pairs != 0 {
            let b = (pairs.trailing_zeros() >> 3) as usize;
            pairs &= pairs - 1;
            if let Some(found) = match_zero_pair_at(data, from, pos + b) {
                return Some(found);
            }
        }
        pos += 8;
    }

    let tail_start = pos.saturating_sub(2).max(from);
    find_next_start_code_scalar(data, tail_start)
}

/// AVX2 Annex-B start code finder using 64-byte (`2 x _mm256_cmpeq_epi8`) `00 00` pair detection.
///
/// # Safety
/// Caller must verify `std::arch::is_x86_feature_detected!("avx2")`.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn find_next_start_code_avx2(data: &[u8], from: usize) -> Option<(usize, usize)> {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{
        __m256i, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_setzero_si256,
    };
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{
        __m256i, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_setzero_si256,
    };

    let len = data.len();
    if from + 2 >= len {
        return None;
    }

    let ptr = data.as_ptr();
    let zero = _mm256_setzero_si256();
    let mut pos = from;
    // Bit 0 is `1` iff `pos > from && data[pos - 1] == 0`.
    let mut prev_zero: u64 = 0;

    while pos + 64 <= len {
        // SAFETY: `pos + 64 <= len` guarantees 64 readable bytes starting at `ptr.add(pos)`.
        let (v0, v1) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()),
                _mm256_loadu_si256(ptr.add(pos + 32).cast::<__m256i>()),
            )
        };
        let m0 = u64::from(_mm256_movemask_epi8(_mm256_cmpeq_epi8(v0, zero)) as u32);
        let m1 = u64::from(_mm256_movemask_epi8(_mm256_cmpeq_epi8(v1, zero)) as u32);
        let mask64 = m0 | (m1 << 32);
        let mut pairs = mask64 & ((mask64 << 1) | prev_zero);
        prev_zero = mask64 >> 63;

        while pairs != 0 {
            let b = pairs.trailing_zeros() as usize;
            pairs &= pairs - 1;
            if let Some(found) = match_zero_pair_at(data, from, pos + b) {
                return Some(found);
            }
        }
        pos += 64;
    }

    if pos + 32 <= len {
        // SAFETY: `pos + 32 <= len` guarantees 32 readable bytes starting at `ptr.add(pos)`.
        let v = unsafe { _mm256_loadu_si256(ptr.add(pos).cast::<__m256i>()) };
        let mask32 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, zero)) as u32;
        let mut pairs = mask32 & ((mask32 << 1) | (prev_zero as u32));
        while pairs != 0 {
            let b = pairs.trailing_zeros() as usize;
            pairs &= pairs - 1;
            if let Some(found) = match_zero_pair_at(data, from, pos + b) {
                return Some(found);
            }
        }
        pos += 32;
    }

    let tail_start = pos.saturating_sub(2).max(from);
    find_next_start_code_swar(data, tail_start)
}

#[inline]
fn find_next_start_code_fast(data: &[u8], from: usize, use_avx2: bool) -> Option<(usize, usize)> {
    if let Some(found) = start_code_at(data, from) {
        return Some(found);
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if use_avx2 && data.len().saturating_sub(from) >= 32 {
        // SAFETY: Caller verified `is_x86_feature_detected!("avx2")`.
        return unsafe { find_next_start_code_avx2(data, from) };
    }
    let _ = use_avx2;
    find_next_start_code_swar(data, from)
}

/// Fallibly visit each raw NAL unit slice inside an Annex-B bitstream (3-byte `00 00 01` and
/// 4-byte `00 00 00 01` start codes) with zero heap allocations.
pub fn try_for_each_annex_b_nal<'a, E>(
    data: &'a [u8],
    mut f: impl FnMut(&'a [u8]) -> Result<(), E>,
) -> Result<(), E> {
    let use_avx2 = has_avx2();
    let mut prev_payload_start: Option<usize> = None;
    let mut i = 0;
    while let Some((code_pos, payload_start)) = find_next_start_code_fast(data, i, use_avx2) {
        if let Some(prev_start) = prev_payload_start
            && prev_start < code_pos
        {
            f(&data[prev_start..code_pos])?;
        }
        prev_payload_start = Some(payload_start);
        i = payload_start;
    }
    if let Some(prev_start) = prev_payload_start
        && prev_start < data.len()
    {
        f(&data[prev_start..])?;
    }
    Ok(())
}

/// Visit each raw NAL unit slice inside an Annex-B bitstream (3-byte `00 00 01` and 4-byte
/// `00 00 00 01` start codes) with zero heap allocations.
pub fn for_each_annex_b_nal<'a>(data: &'a [u8], mut f: impl FnMut(&'a [u8])) {
    let _ = try_for_each_annex_b_nal(data, |nal| {
        f(nal);
        Ok::<(), std::convert::Infallible>(())
    });
}

/// Iterate over raw NAL unit slices inside an Annex-B bitstream (supports 3-byte `00 00 01`
/// and 4-byte `00 00 00 01` start codes).
#[must_use]
pub fn parse_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    for_each_annex_b_nal(data, |nal| nals.push(nal));
    nals
}

/// Extract the first SPS (type 7) and PPS (type 8) NAL units found in an Annex-B bitstream
/// (such as `MF_MT_MPEG_SEQUENCE_HEADER` or an IDR access unit).
#[must_use]
pub fn extract_sps_pps(annex_b: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut sps = None;
    let mut pps = None;
    let _ = try_for_each_annex_b_nal(annex_b, |nal| {
        match nal_unit_type(nal) {
            Some(NAL_TYPE_SPS) if sps.is_none() => sps = Some(nal.to_vec()),
            Some(NAL_TYPE_PPS) if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
        if sps.is_some() && pps.is_some() {
            Err(())
        } else {
            Ok(())
        }
    });
    (sps, pps)
}

/// Returns true if the Annex-B access unit contains an IDR slice (NAL type 5).
///
/// Zero-allocation and exits immediately on the first VCL slice NAL (`1..=5`: `5` is IDR,
/// `1..=4` are non-IDR slices) without scanning the remaining compressed slice payload.
#[must_use]
pub fn contains_idr_nal(annex_b: &[u8]) -> bool {
    let use_avx2 = has_avx2();
    let mut pos = 0;
    while let Some((_, payload_start)) = find_next_start_code_fast(annex_b, pos, use_avx2) {
        if payload_start >= annex_b.len() {
            break;
        }
        if start_code_at(annex_b, payload_start).is_some() {
            pos = payload_start;
            continue;
        }
        match annex_b[payload_start] & 0x1F {
            NAL_TYPE_IDR => return true,
            1..=4 => return false,
            _ => pos = payload_start + 1,
        }
    }
    false
}

fn annex_b_to_length_prefixed_len(annex_b: &[u8], should_strip: impl Fn(&[u8]) -> bool) -> usize {
    let mut total = 0_usize;
    for_each_annex_b_nal(annex_b, |nal| {
        if should_strip(nal) {
            return;
        }
        if u32::try_from(nal.len()).is_ok() {
            total += 4 + nal.len();
        }
    });
    total
}

fn annex_b_to_length_prefixed_into(
    annex_b: &[u8],
    out: &mut Vec<u8>,
    should_strip: impl Fn(&[u8]) -> bool,
) {
    out.clear();
    for_each_annex_b_nal(annex_b, |nal| {
        if should_strip(nal) {
            return;
        }
        let Ok(len) = u32::try_from(nal.len()) else {
            return;
        };
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nal);
    });
}

fn write_annex_b_as_length_prefixed<W: Write>(
    annex_b: &[u8],
    writer: &mut W,
    should_strip: impl Fn(&[u8]) -> bool,
) -> io::Result<()> {
    try_for_each_annex_b_nal(annex_b, |nal| {
        if should_strip(nal) {
            return Ok(());
        }
        let Ok(len) = u32::try_from(nal.len()) else {
            return Ok(());
        };
        writer.write_all(&len.to_be_bytes())?;
        writer.write_all(nal)
    })
}

fn is_avcc_stripped_nal(nal: &[u8]) -> bool {
    matches!(
        nal_unit_type(nal),
        Some(NAL_TYPE_SPS | NAL_TYPE_PPS | NAL_TYPE_AUD)
    )
}

/// Compute the exact byte length of [`annex_b_to_avcc`] without allocating.
#[must_use]
pub fn annex_b_to_avcc_len(annex_b: &[u8]) -> usize {
    annex_b_to_length_prefixed_len(annex_b, is_avcc_stripped_nal)
}

/// Stream an Annex-B H.264 access unit directly into `writer` as MP4 `avc1` AVCC
/// (4-byte big-endian length-prefixed NAL units, stripping SPS/PPS/AUD) with zero intermediate copy.
pub fn write_annex_b_as_avcc<W: Write>(annex_b: &[u8], writer: &mut W) -> io::Result<()> {
    write_annex_b_as_length_prefixed(annex_b, writer, is_avcc_stripped_nal)
}

/// Convert an Annex-B H.264 access unit into MP4 `avc1` AVCC format into a reusable `out` buffer
/// (clears `out` first so repeated calls across frames allocate zero times in steady state).
pub fn annex_b_to_avcc_into(annex_b: &[u8], out: &mut Vec<u8>) {
    annex_b_to_length_prefixed_into(annex_b, out, is_avcc_stripped_nal);
}

/// Convert an Annex-B H.264 access unit into MP4 `avc1` AVCC format (4-byte big-endian
/// length-prefixed NAL units), stripping parameter sets (SPS/PPS) and AUDs that live in `avcC`.
#[must_use]
pub fn annex_b_to_avcc(annex_b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(annex_b.len());
    annex_b_to_avcc_into(annex_b, &mut out);
    out
}

// ── HEVC (H.265) Helpers ─────────────────────────────────────────────────────────────────────

/// Extract the 6-bit HEVC `nal_unit_type` from the first byte of a raw NAL unit.
#[must_use]
pub fn hevc_nal_unit_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| (b >> 1) & 0x3F)
}

/// Extracted HEVC `(VPS, SPS, PPS)` parameter-set NAL units.
pub type HevcParamSets = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);

/// Extract the first VPS (32), SPS (33), and PPS (34) NAL units from an Annex-B HEVC bitstream.
#[must_use]
pub fn extract_hevc_vps_sps_pps(annex_b: &[u8]) -> HevcParamSets {
    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    let _ = try_for_each_annex_b_nal(annex_b, |nal| {
        match hevc_nal_unit_type(nal) {
            Some(HEVC_NAL_VPS) if vps.is_none() => vps = Some(nal.to_vec()),
            Some(HEVC_NAL_SPS) if sps.is_none() => sps = Some(nal.to_vec()),
            Some(HEVC_NAL_PPS) if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
        if vps.is_some() && sps.is_some() && pps.is_some() {
            Err(())
        } else {
            Ok(())
        }
    });
    (vps, sps, pps)
}

/// Returns true if the Annex-B HEVC access unit contains an IRAP random-access keyframe
/// (BLA / IDR / CRA: NAL types `16..=21`).
///
/// Zero-allocation and exits immediately on the first VCL slice NAL (`0..=31`: `16..=21` are
/// IRAP keyframes, all other VCL types return `false`) without scanning the remaining compressed
/// slice payload.
#[must_use]
pub fn contains_hevc_keyframe(annex_b: &[u8]) -> bool {
    let use_avx2 = has_avx2();
    let mut pos = 0;
    while let Some((_, payload_start)) = find_next_start_code_fast(annex_b, pos, use_avx2) {
        if payload_start >= annex_b.len() {
            break;
        }
        if start_code_at(annex_b, payload_start).is_some() {
            pos = payload_start;
            continue;
        }
        match (annex_b[payload_start] >> 1) & 0x3F {
            16..=21 => return true,
            // Zero padding (`00 00 ...` before a start code) has `nal_type == 0` and second byte
            // `0x00`; a valid HEVC `TRAIL_N` (type 0) NAL header always has `nuh_temporal_id_plus1 >= 1`.
            0 if annex_b.get(payload_start + 1).copied().unwrap_or(0) == 0 => {
                pos = payload_start + 1;
            }
            0..=31 => return false,
            _ => pos = payload_start + 1,
        }
    }
    false
}

fn is_hvcc_stripped_nal(nal: &[u8]) -> bool {
    matches!(
        hevc_nal_unit_type(nal),
        Some(HEVC_NAL_VPS | HEVC_NAL_SPS | HEVC_NAL_PPS | HEVC_NAL_AUD)
    )
}

/// Compute the exact byte length of [`annex_b_to_hvcc`] without allocating.
#[must_use]
pub fn annex_b_to_hvcc_len(annex_b: &[u8]) -> usize {
    annex_b_to_length_prefixed_len(annex_b, is_hvcc_stripped_nal)
}

/// Stream an Annex-B HEVC access unit directly into `writer` as MP4 `hvc1` HVCC
/// (4-byte big-endian length-prefixed NAL units, stripping VPS/SPS/PPS/AUD) with zero intermediate copy.
pub fn write_annex_b_as_hvcc<W: Write>(annex_b: &[u8], writer: &mut W) -> io::Result<()> {
    write_annex_b_as_length_prefixed(annex_b, writer, is_hvcc_stripped_nal)
}

/// Convert an Annex-B HEVC access unit into MP4 `hvc1` HVCC format into a reusable `out` buffer
/// (clears `out` first so repeated calls across frames allocate zero times in steady state).
pub fn annex_b_to_hvcc_into(annex_b: &[u8], out: &mut Vec<u8>) {
    annex_b_to_length_prefixed_into(annex_b, out, is_hvcc_stripped_nal);
}

/// Convert an Annex-B HEVC access unit into MP4 `hvc1` HVCC format (4-byte big-endian
/// length-prefixed NAL units), stripping VPS/SPS/PPS/AUD that live in `hvcC`.
#[must_use]
pub fn annex_b_to_hvcc(annex_b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(annex_b.len());
    annex_b_to_hvcc_into(annex_b, &mut out);
    out
}

// ── AV1 OBU Helpers ──────────────────────────────────────────────────────────────────────────

fn read_leb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut val = 0_usize;
    for (i, &b) in data.iter().take(8).enumerate() {
        val |= usize::from(b & 0x7F) << (i * 7);
        if (b & 0x80) == 0 {
            return Some((val, i + 1));
        }
    }
    None
}

fn write_leb128(mut val: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

/// Iterate over `(obu_type, full_obu_slice, payload_slice)` inside an AV1 OBU Temporal Unit.
fn iter_av1_obus(data: &[u8]) -> Vec<(u8, &[u8], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0_usize;
    while pos < data.len() {
        let header = data[pos];
        if (header & 0x80) != 0 {
            // Forbidden bit must be 0 in valid AV1 OBU headers.
            break;
        }
        let obu_type = (header >> 3) & 0x0F;
        let has_ext = (header & 0x04) != 0;
        let has_size = (header & 0x02) != 0;
        let hdr_end = pos + 1 + usize::from(has_ext);
        if hdr_end > data.len() {
            break;
        }
        if has_size {
            let Some((size, leb_len)) = read_leb128(&data[hdr_end..]) else {
                break;
            };
            let payload_start = hdr_end + leb_len;
            let obu_end = payload_start.saturating_add(size);
            if obu_end > data.len() {
                break;
            }
            out.push((obu_type, &data[pos..obu_end], &data[payload_start..obu_end]));
            pos = obu_end;
        } else {
            out.push((obu_type, &data[pos..], &data[hdr_end..]));
            break;
        }
    }
    out
}

/// Extract the first `OBU_SEQUENCE_HEADER` (type 1) formatted with `obu_has_size_field = 1`
/// as required by ISO BMFF `av1C` `configOBUs`.
#[must_use]
pub fn extract_av1_sequence_header(data: &[u8]) -> Option<Vec<u8>> {
    for (obu_type, full, payload) in iter_av1_obus(data) {
        if obu_type == AV1_OBU_SEQUENCE_HEADER && !payload.is_empty() {
            let has_size = (full[0] & 0x02) != 0;
            if has_size {
                return Some(full.to_vec());
            }
            let mut rebuilt = Vec::with_capacity(payload.len() + 4);
            rebuilt.push(full[0] | 0x02);
            if (full[0] & 0x04) != 0 && full.len() > 1 {
                rebuilt.push(full[1]);
            }
            write_leb128(payload.len(), &mut rebuilt);
            rebuilt.extend_from_slice(payload);
            return Some(rebuilt);
        }
    }
    None
}

/// Parse `(seq_profile, seq_level_idx_0, seq_tier_0)` from an `OBU_SEQUENCE_HEADER` (with or
/// without its OBU header), falling back to safe 8-bit 4:2:0 Main defaults if truncated.
#[must_use]
pub fn parse_av1_seq_profile_level(seq_obu: &[u8]) -> (u8, u8, u8) {
    let payload = iter_av1_obus(seq_obu)
        .into_iter()
        .find(|(t, _, _)| *t == AV1_OBU_SEQUENCE_HEADER)
        .map(|(_, _, p)| p)
        .unwrap_or(seq_obu);
    if payload.len() < 2 {
        return (0, 13, 0);
    }
    let seq_profile = (payload[0] >> 5) & 0x07;
    let reduced_still_picture = ((payload[0] >> 3) & 0x01) != 0;
    if reduced_still_picture {
        // Immediately followed by 5-bit `seq_level_idx[0]` across bytes 0..1.
        let level = ((payload[0] & 0x07) << 2) | ((payload[1] >> 6) & 0x03);
        return (seq_profile, level, 0);
    }
    // General case: default to level 5.1 (13) / tier 0 if timing/operating_points are complex.
    (seq_profile, 13, 0)
}

/// Returns true if the AV1 OBU Temporal Unit starts a keyframe (contains `OBU_SEQUENCE_HEADER`
/// or a `FRAME`/`FRAME_HEADER` OBU with `show_existing_frame == 0 && frame_type == KEY_FRAME`).
#[must_use]
pub fn contains_av1_keyframe(data: &[u8]) -> bool {
    for (obu_type, _, payload) in iter_av1_obus(data) {
        if obu_type == AV1_OBU_SEQUENCE_HEADER {
            return true;
        }
        if matches!(obu_type, AV1_OBU_FRAME_HEADER | AV1_OBU_FRAME)
            && let Some(&first) = payload.first()
        {
            // Bit 7 = show_existing_frame (0), bits 6..5 = frame_type (0 = KEY_FRAME)
            if (first & 0xE0) == 0 {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_3_and_4_byte_start_codes_and_extracts_sps_pps() {
        let mut stream = Vec::new();
        // 4-byte start code + SPS
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A]);
        // 3-byte start code + PPS
        stream.extend_from_slice(&[0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80]);
        // 4-byte start code + AUD (should be stripped in AVCC)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x09, 0x10]);
        // 4-byte start code + IDR slice
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0]);

        let nals = parse_annex_b_nals(&stream);
        assert_eq!(nals.len(), 4);
        assert!(contains_idr_nal(&stream));

        let (sps, pps) = extract_sps_pps(&stream);
        assert_eq!(sps.as_deref(), Some(&[0x67, 0x64, 0x00, 0x2A][..]));
        assert_eq!(pps.as_deref(), Some(&[0x68, 0xEE, 0x3C, 0x80][..]));

        let avcc = annex_b_to_avcc(&stream);
        assert_eq!(
            avcc,
            vec![0x00, 0x00, 0x00, 0x05, 0x65, 0x88, 0x84, 0x21, 0xA0]
        );
    }

    #[test]
    fn non_idr_frame_detected_accurately() {
        let frame = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x22];
        assert!(!contains_idr_nal(&frame));
        let avcc = annex_b_to_avcc(&frame);
        assert_eq!(avcc, vec![0x00, 0x00, 0x00, 0x03, 0x41, 0x9A, 0x22]);
    }

    #[test]
    fn parses_hevc_vps_sps_pps_and_idr_to_hvcc() {
        let mut stream = Vec::new();
        // VPS (type 32 -> byte0 = 32<<1 = 0x40)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01]);
        // SPS (type 33 -> byte0 = 33<<1 = 0x42)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01]);
        // PPS (type 34 -> byte0 = 34<<1 = 0x44)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1, 0x72]);
        // IDR_W_RADL (type 19 -> byte0 = 19<<1 = 0x26)
        stream.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAA, 0xBB]);

        let (vps, sps, pps) = extract_hevc_vps_sps_pps(&stream);
        assert_eq!(vps.as_deref(), Some(&[0x40, 0x01, 0x0C, 0x01][..]));
        assert_eq!(sps.as_deref(), Some(&[0x42, 0x01, 0x01, 0x01][..]));
        assert_eq!(pps.as_deref(), Some(&[0x44, 0x01, 0xC1, 0x72][..]));
        assert!(contains_hevc_keyframe(&stream));
        assert_eq!(
            annex_b_to_hvcc(&stream),
            vec![0x00, 0x00, 0x00, 0x04, 0x26, 0x01, 0xAA, 0xBB]
        );
    }

    #[test]
    fn parses_av1_sequence_header_and_keyframe_obus() {
        // OBU_SEQUENCE_HEADER (type=1 -> (1<<3)|0x02 = 0x0A), size=4, payload=[0x00, 0x00, 0x00, 0x00]
        // followed by OBU_FRAME (type=6 -> (6<<3)|0x02 = 0x32), size=3, keyframe byte=0x10
        let tu = vec![
            0x0A, 0x04, 0x00, 0x00, 0x00, 0x00, 0x32, 0x03, 0x10, 0x22, 0x33,
        ];
        let seq = extract_av1_sequence_header(&tu).expect("should find AV1 seq header");
        assert_eq!(seq, vec![0x0A, 0x04, 0x00, 0x00, 0x00, 0x00]);
        assert!(contains_av1_keyframe(&tu));

        // Inter frame only: frame_type = 1 (bits 6..5 = 01 -> 0x20)
        let inter = vec![0x32, 0x02, 0x20, 0x55];
        assert!(!contains_av1_keyframe(&inter));
    }

    #[test]
    fn zero_alloc_len_and_into_match_allocating_avcc_and_hvcc_converters() {
        let avc = [
            0x00, 0x00, 0x01, 0x09, 0x10, // AUD (3-byte start code)
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1F, // SPS
            0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, // PPS
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, // IDR
            0x00, 0x00, 0x01, 0x06, 0x05, 0xAA, // SEI
        ];
        let expected_avcc = annex_b_to_avcc(&avc);
        assert_eq!(annex_b_to_avcc_len(&avc), expected_avcc.len());
        let mut scratch = vec![0xFF; 99];
        annex_b_to_avcc_into(&avc, &mut scratch);
        assert_eq!(scratch, expected_avcc);
        assert_eq!(annex_b_to_avcc_len(&[]), 0);

        let hevc = [
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, // VPS
            0x00, 0x00, 0x01, 0x42, 0x01, 0x01, // SPS
            0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1, // PPS
            0x00, 0x00, 0x01, 0x26, 0x01, 0xAA, 0xBB, 0xCC, // IDR_W_RADL
        ];
        let expected_hvcc = annex_b_to_hvcc(&hevc);
        assert_eq!(annex_b_to_hvcc_len(&hevc), expected_hvcc.len());
        annex_b_to_hvcc_into(&hevc, &mut scratch);
        assert_eq!(scratch, expected_hvcc);
        assert_eq!(annex_b_to_hvcc_len(&[]), 0);
    }

    fn collect_nals_with(
        data: &[u8],
        finder: impl Fn(&[u8], usize) -> Option<(usize, usize)>,
    ) -> (Vec<(usize, usize)>, Vec<&[u8]>) {
        let mut codes = Vec::new();
        let mut nals = Vec::new();
        let mut prev_payload_start: Option<usize> = None;
        let mut i = 0;
        while let Some((code_pos, payload_start)) = finder(data, i) {
            codes.push((code_pos, payload_start));
            if let Some(prev_start) = prev_payload_start
                && prev_start < code_pos
            {
                nals.push(&data[prev_start..code_pos]);
            }
            prev_payload_start = Some(payload_start);
            i = payload_start;
        }
        if let Some(prev_start) = prev_payload_start
            && prev_start < data.len()
        {
            nals.push(&data[prev_start..]);
        }
        (codes, nals)
    }

    fn assert_all_scanners_equivalent(data: &[u8], ctx: &str) {
        let (scalar_codes, scalar_nals) = collect_nals_with(data, find_next_start_code_scalar);
        let (swar_codes, swar_nals) = collect_nals_with(data, find_next_start_code_swar);
        assert_eq!(swar_codes, scalar_codes, "SWAR codes mismatch ({ctx})");
        assert_eq!(swar_nals, scalar_nals, "SWAR nals mismatch ({ctx})");

        let public_nals = parse_annex_b_nals(data);
        assert_eq!(public_nals, scalar_nals, "public nals mismatch ({ctx})");

        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") {
            let (avx2_codes, avx2_nals) = collect_nals_with(data, |d, from| {
                // SAFETY: `is_x86_feature_detected!("avx2")` checked above.
                unsafe { find_next_start_code_avx2(d, from) }
            });
            assert_eq!(avx2_codes, scalar_codes, "AVX2 codes mismatch ({ctx})");
            assert_eq!(avx2_nals, scalar_nals, "AVX2 nals mismatch ({ctx})");
        }
    }

    #[test]
    fn annex_b_avx2_swar_and_scalar_match_across_boundary_straddles_and_edge_cases() {
        // Empty and all-zero buffers up to 80 bytes (covers 8/16/32/64-byte boundaries).
        for len in 0..=80 {
            let zeros = vec![0u8; len];
            assert_all_scanners_equivalent(&zeros, &format!("zeros len={len}"));
        }

        // Single start code + emulation prevention + trailing zeros placed at every offset 0..=72
        // to straddle every 8/16/32/64-byte boundary.
        let patterns: &[(&str, &[u8])] = &[
            ("3-byte", &[0x00, 0x00, 0x01, 0x65, 0xAA]),
            ("4-byte", &[0x00, 0x00, 0x00, 0x01, 0x65, 0xAA]),
            ("5-zero", &[0x00, 0x00, 0x00, 0x00, 0x01, 0x41, 0xBB]),
            (
                "epb-00-00-03",
                &[
                    0x00, 0x00, 0x00, 0x01, 0x41, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x03, 0x01,
                    0x00, 0x00, 0x03, 0x02, 0x00, 0x00, 0x03, 0x03, 0x00, 0x00, 0x01, 0x68, 0xEE,
                ],
            ),
            (
                "back-to-back-empty-nals",
                &[
                    0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x65, 0x00, 0x00,
                    0x00, 0x01,
                ],
            ),
            ("eof-3-byte", &[0x00, 0x00, 0x01]),
            ("eof-4-byte", &[0x00, 0x00, 0x00, 0x01]),
            (
                "trailing-zeros",
                &[0x00, 0x00, 0x01, 0x41, 0x00, 0x00, 0x00],
            ),
        ];

        for &(name, pat) in patterns {
            for prefix_len in 0..=72 {
                for &fill in &[0x5A_u8, 0x00_u8] {
                    let mut buf = vec![fill; prefix_len];
                    buf.extend_from_slice(pat);
                    assert_all_scanners_equivalent(
                        &buf,
                        &format!("{name} prefix={prefix_len} fill={fill:#04x}"),
                    );
                    // Also test with a trailing tail of varying sizes so the SIMD tail path is hit.
                    for suffix_len in [1, 2, 3, 7, 15, 31, 32, 33, 64] {
                        let mut with_suffix = buf.clone();
                        with_suffix.resize(buf.len() + suffix_len, 0x77);
                        assert_all_scanners_equivalent(
                            &with_suffix,
                            &format!(
                                "{name} prefix={prefix_len} fill={fill:#04x} suffix={suffix_len}"
                            ),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn annex_b_randomized_stress_equivalence_scalar_swar_avx2() {
        let mut seed = 0x1234_5678_9ABC_DEF1_u64;
        let mut next = || {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            seed.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        let alphabet = [0x00, 0x00, 0x00, 0x01, 0x03, 0x41, 0x65, 0xFF];
        for case in 0..200 {
            let len = (next() as usize) % 512;
            let mut buf = Vec::with_capacity(len);
            for _ in 0..len {
                buf.push(alphabet[(next() as usize) % alphabet.len()]);
            }
            assert_all_scanners_equivalent(&buf, &format!("random case={case} len={len}"));
        }
    }

    #[test]
    fn keyframe_early_exit_h264_and_hevc_multi_slice_and_edge_cases() {
        // H.264 multi-slice IDR preceded by AUD + SEI + SPS + PPS
        let mut h264_idr = Vec::new();
        h264_idr.extend_from_slice(&[0, 0, 0, 1, 0x09, 0x10]); // AUD
        h264_idr.extend_from_slice(&[0, 0, 1, 0x06, 0x05, 0xAA, 0xBB]); // SEI
        h264_idr.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A]); // SPS
        h264_idr.extend_from_slice(&[0, 0, 1, 0x68, 0xEE, 0x3C]); // PPS
        h264_idr.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x01]); // IDR slice 1
        h264_idr.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x02]); // IDR slice 2
        assert!(contains_idr_nal(&h264_idr));

        // H.264 non-IDR VCL slices (types 1..=4) exit immediately with false
        for vcl_type in 1..=4_u8 {
            let mut frame = Vec::new();
            frame.extend_from_slice(&[0, 0, 0, 1, 0x09, 0x30]); // AUD
            frame.extend_from_slice(&[0, 0, 1, 0x06, 0x05, 0x01]); // SEI
            frame.extend_from_slice(&[0, 0, 0, 1, 0x40 | vcl_type, 0x9A, 0x22]);
            frame.extend_from_slice(&[0xAB; 256]);
            assert!(
                !contains_idr_nal(&frame),
                "H.264 VCL type {vcl_type} must not be keyframe"
            );
        }

        // H.264 non-VCL only, empty, back-to-back start codes, and 5-zero prefix before IDR
        assert!(!contains_idr_nal(&[]));
        assert!(!contains_idr_nal(&[
            0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x67, 0x64
        ]));
        assert!(contains_idr_nal(&[0, 0, 0, 1, 0, 0, 0, 1, 0x65, 0x88]));
        assert!(contains_idr_nal(&[0, 0, 1, 0, 0, 0, 0, 1, 0x65, 0x88]));
        assert!(!contains_idr_nal(&[0, 0, 0, 1]));

        // HEVC: every IRAP type 16..=21 preceded by AUD + VPS + SPS + PPS (multi-slice)
        for irap_type in 16..=21_u8 {
            let mut frame = Vec::new();
            frame.extend_from_slice(&[0, 0, 0, 1, 0x46, 0x01, 0x10]); // AUD (35)
            frame.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]); // VPS (32)
            frame.extend_from_slice(&[0, 0, 1, 0x42, 0x01, 0x01]); // SPS (33)
            frame.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1]); // PPS (34)
            frame.extend_from_slice(&[0, 0, 0, 1, irap_type << 1, 0x01, 0xAA]); // IRAP slice 1
            frame.extend_from_slice(&[0, 0, 1, irap_type << 1, 0x01, 0xBB]); // IRAP slice 2
            assert!(
                contains_hevc_keyframe(&frame),
                "HEVC IRAP type {irap_type} must be keyframe"
            );
        }

        // HEVC: non-IRAP VCL slices (0..=15, 22..=31) exit immediately with false
        for vcl_type in (0..=15_u8).chain(22..=31_u8) {
            let mut frame = Vec::new();
            frame.extend_from_slice(&[0, 0, 0, 1, 0x46, 0x01, 0x50]); // AUD
            // Valid HEVC NAL header always has `nuh_temporal_id_plus1 >= 1` (byte1 = 0x01).
            frame.extend_from_slice(&[0, 0, 0, 1, vcl_type << 1, 0x01, 0xD0, 0x21]);
            frame.extend_from_slice(&[0xCD; 256]);
            assert!(
                !contains_hevc_keyframe(&frame),
                "HEVC non-IRAP VCL type {vcl_type} must not be keyframe"
            );
        }

        // HEVC edge cases: empty, non-VCL only, back-to-back start codes, zero padding before IDR
        assert!(!contains_hevc_keyframe(&[]));
        assert!(!contains_hevc_keyframe(&[0, 0, 0, 1, 0x46, 0x01, 0x10]));
        assert!(contains_hevc_keyframe(&[
            0, 0, 0, 1, 0, 0, 0, 1, 0x26, 0x01, 0xAA
        ]));
        assert!(contains_hevc_keyframe(&[
            0, 0, 1, 0, 0, 0, 0, 1, 0x26, 0x01, 0xAA
        ]));
        assert!(!contains_hevc_keyframe(&[0, 0, 0, 1]));
    }

    #[test]
    fn write_annex_b_as_avcc_and_hvcc_match_allocating_converters() {
        let mut avc = Vec::new();
        avc.extend_from_slice(&[0, 0, 1, 0x09, 0x10]); // AUD (stripped)
        avc.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1F]); // SPS (stripped)
        avc.extend_from_slice(&[0, 0, 1, 0x68, 0xEE, 0x3C]); // PPS (stripped)
        avc.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x00, 0x00, 0x03, 0x01]);
        avc.extend_from_slice(&[0x55; 190]);
        avc.extend_from_slice(&[0, 0, 1, 0x06, 0x05, 0xAA, 0x00, 0x00]); // SEI + trailing zeros

        let mut streamed_avcc = Vec::new();
        write_annex_b_as_avcc(&avc, &mut streamed_avcc).unwrap();
        assert_eq!(streamed_avcc, annex_b_to_avcc(&avc));
        assert_eq!(streamed_avcc.len(), annex_b_to_avcc_len(&avc));

        let mut hevc = Vec::new();
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x46, 0x01, 0x10]); // AUD (stripped)
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C]); // VPS (stripped)
        hevc.extend_from_slice(&[0, 0, 1, 0x42, 0x01, 0x01]); // SPS (stripped)
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1]); // PPS (stripped)
        hevc.extend_from_slice(&[0, 0, 1, 0x26, 0x01, 0x00, 0x00, 0x03, 0x00]);
        hevc.extend_from_slice(&[0x77; 190]);

        let mut streamed_hvcc = Vec::new();
        write_annex_b_as_hvcc(&hevc, &mut streamed_hvcc).unwrap();
        assert_eq!(streamed_hvcc, annex_b_to_hvcc(&hevc));
        assert_eq!(streamed_hvcc.len(), annex_b_to_hvcc_len(&hevc));

        let mut empty = Vec::new();
        write_annex_b_as_avcc(&[], &mut empty).unwrap();
        write_annex_b_as_hvcc(&[], &mut empty).unwrap();
        assert!(empty.is_empty());
    }
}
