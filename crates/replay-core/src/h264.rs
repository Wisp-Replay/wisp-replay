//! H.264, HEVC (H.265), and AV1 bitstream helpers (pure Rust).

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

/// Visit each raw NAL unit slice inside an Annex-B bitstream (3-byte `00 00 01` and 4-byte
/// `00 00 00 01` start codes) with zero heap allocations.
pub fn for_each_annex_b_nal<'a>(data: &'a [u8], mut f: impl FnMut(&'a [u8])) {
    let mut prev_payload_start: Option<usize> = None;
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            let next_start = if data[i + 2] == 1 {
                Some((i, i + 3))
            } else if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                Some((i, i + 4))
            } else {
                None
            };
            if let Some((code_pos, payload_start)) = next_start {
                if let Some(prev_start) = prev_payload_start
                    && prev_start < code_pos
                {
                    f(&data[prev_start..code_pos]);
                }
                prev_payload_start = Some(payload_start);
                i = payload_start;
                continue;
            }
        }
        i += 1;
    }
    if let Some(prev_start) = prev_payload_start
        && prev_start < data.len()
    {
        f(&data[prev_start..]);
    }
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
    for nal in parse_annex_b_nals(annex_b) {
        match nal_unit_type(nal) {
            Some(NAL_TYPE_SPS) if sps.is_none() => sps = Some(nal.to_vec()),
            Some(NAL_TYPE_PPS) if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    (sps, pps)
}

/// Returns true if the Annex-B access unit contains an IDR slice (NAL type 5).
#[must_use]
pub fn contains_idr_nal(annex_b: &[u8]) -> bool {
    parse_annex_b_nals(annex_b)
        .into_iter()
        .any(|nal| nal_unit_type(nal) == Some(NAL_TYPE_IDR))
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
    for nal in parse_annex_b_nals(annex_b) {
        match hevc_nal_unit_type(nal) {
            Some(HEVC_NAL_VPS) if vps.is_none() => vps = Some(nal.to_vec()),
            Some(HEVC_NAL_SPS) if sps.is_none() => sps = Some(nal.to_vec()),
            Some(HEVC_NAL_PPS) if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    (vps, sps, pps)
}

/// Returns true if the Annex-B HEVC access unit contains an IRAP random-access keyframe
/// (BLA / IDR / CRA: NAL types `16..=21`).
#[must_use]
pub fn contains_hevc_keyframe(annex_b: &[u8]) -> bool {
    parse_annex_b_nals(annex_b)
        .into_iter()
        .any(|nal| matches!(hevc_nal_unit_type(nal), Some(16..=21)))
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
}
