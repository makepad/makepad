//! H.264 NAL-unit framing helpers shared by both platform backends
//! (`apple_stream_encoder`/`apple_stream_decoder` produce/consume AVCC —
//! 4-byte big-endian length prefixes — internally via VideoToolbox's
//! `CMSampleBuffer`/`CMBlockBuffer`; the Windows H.264 MFTs speak Annex-B —
//! `00 00 00 01` / `00 00 01` start codes — directly). The wire format
//! (`realtime_wire`'s frame kind 2 in `makepad-asset-ai`) is always
//! Annex-B, so the Apple backend converts at its boundary; the Windows
//! backend does not need to.
//!
//! Plain byte-slicing, no unsafe, no platform dependency — usable and
//! tested on every OS.

/// Splits an Annex-B byte stream into its NAL units (each returned slice
/// EXCLUDES the start code). Accepts a mix of 3-byte (`00 00 01`) and 4-byte
/// (`00 00 00 01`) start codes, as real encoders do (the first start code in
/// a stream is conventionally 4 bytes, subsequent ones are often 3).
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let starts = find_start_codes(data);
    let mut nals = Vec::with_capacity(starts.len());
    for i in 0..starts.len() {
        let (nal_start, _) = starts[i];
        let nal_end = if i + 1 < starts.len() {
            starts[i + 1].0 - starts[i + 1].1
        } else {
            data.len()
        };
        if nal_end > nal_start {
            nals.push(&data[nal_start..nal_end]);
        }
    }
    nals
}

/// Returns `(nal_data_start_offset, start_code_len)` for every start code in
/// `data`, in order.
fn find_start_codes(data: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                out.push((i + 3, 3));
                i += 3;
                continue;
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                out.push((i + 4, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// H.264 NAL unit type (low 5 bits of the first byte after the start code).
pub fn nal_unit_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1F).unwrap_or(0)
}

pub const NAL_TYPE_SPS: u8 = 7;
pub const NAL_TYPE_PPS: u8 = 8;

/// HEVC NAL unit type: bits 1..6 of the first header byte (H.265 uses a
/// two-byte NAL header, unlike H.264's one).
pub fn hevc_nal_unit_type(nal: &[u8]) -> u8 {
    if nal.is_empty() {
        return 0;
    }
    (nal[0] >> 1) & 0x3f
}

pub const HEVC_NAL_TYPE_VPS: u8 = 32;
pub const HEVC_NAL_TYPE_SPS: u8 = 33;
pub const HEVC_NAL_TYPE_PPS: u8 = 34;
pub const NAL_TYPE_IDR: u8 = 5;
/// H.264 end of sequence and end of stream: NAL units that are a header byte and nothing else.
pub const NAL_TYPE_END_OF_SEQUENCE: u8 = 10;
pub const NAL_TYPE_END_OF_STREAM: u8 = 11;

/// Prepends a 4-byte Annex-B start code to `nal` and appends it to `out`.
pub fn push_annex_b_nal(out: &mut Vec<u8>, nal: &[u8]) {
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(nal);
}

/// Converts AVCC (each NAL prefixed by its own 4-byte big-endian length,
/// no start codes — VideoToolbox's native `CMBlockBuffer` layout) into
/// Annex-B (4-byte start codes, no length prefixes).
pub fn avcc_to_annex_b(avcc: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(avcc.len() + 16);
    let mut offset = 0usize;
    while offset + 4 <= avcc.len() {
        let len = u32::from_be_bytes([avcc[offset], avcc[offset + 1], avcc[offset + 2], avcc[offset + 3]]) as usize;
        offset += 4;
        if offset + len > avcc.len() {
            break; // malformed/truncated — stop rather than panic on bad input
        }
        push_annex_b_nal(&mut out, &avcc[offset..offset + len]);
        offset += len;
    }
    out
}

/// Converts Annex-B NAL units into AVCC (4-byte big-endian length prefixes,
/// no start codes) — the format `CMBlockBuffer`/`CMSampleBufferCreateReady`
/// expects for VideoToolbox decode input.
pub fn annex_b_to_avcc(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        append_avc_nal(&mut out, nal);
    }
    out
}

fn append_avc_nal(out: &mut Vec<u8>, nal: &[u8]) {
    let len = u32::try_from(nal.len()).expect("AVC sample NAL length exceeds 32 bits");
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(nal);
}

/// The parameter sets carried in one H.264 access unit, without start codes.
pub struct AvcSets<'a> {
    pub sps: Vec<&'a [u8]>,
    pub pps: Vec<&'a [u8]>,
}

/// Append an MP4 sample with 4-byte NAL lengths. Return parameter sets and skip AUDs.
pub fn avc_sample_into<'a>(access_unit: &'a [u8], out: &mut Vec<u8>) -> AvcSets<'a> {
    let mut sets = AvcSets { sps: Vec::new(), pps: Vec::new() };
    for nal in split_annex_b(access_unit) {
        match nal_unit_type(nal) {
            NAL_TYPE_SPS => sets.sps.push(nal),
            NAL_TYPE_PPS => sets.pps.push(nal),
            9 => {}
            _ => append_avc_nal(out, nal),
        }
    }
    sets
}

/// An AVCDecoderConfigurationRecord for 4-byte NAL lengths and the supplied parameter sets.
pub fn avc_decoder_config(sps: &[&[u8]], pps: &[&[u8]]) -> Result<Vec<u8>, crate::VideoFileError> {
    use crate::VideoFileError;
    if sps.is_empty() || sps.len() > 31 || pps.is_empty() || pps.len() > 255 {
        return Err(VideoFileError::new("invalid avcC parameter set count"));
    }
    let mut out = Vec::new();
    let mut extension = None;
    for (i, &nal) in sps.iter().enumerate() {
        let len = u16::try_from(nal.len()).map_err(|_| VideoFileError::new("SPS exceeds avcC length field"))?;
        let format = crate::sps::avc_format(nal).ok_or_else(|| VideoFileError::new("malformed H.264 SPS"))?;
        if i == 0 {
            let profile = nal[1];
            out.extend_from_slice(&[1, profile, nal[2], nal[3], 0xff, 0xe0 | sps.len() as u8]);
            // ISO/IEC 14496-15 omits these fields for Baseline, Main and Extended.
            if !matches!(profile, 66 | 77 | 88) {
                extension = Some([0xfc | format.chroma_format_idc, 0xf8 | format.bit_depth_luma_minus8,
                    0xf8 | format.bit_depth_chroma_minus8, 0]);
            }
        }
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nal);
    }
    out.push(pps.len() as u8);
    for &nal in pps {
        if nal.len() < 2 || nal[0] & 0x80 != 0 || nal_unit_type(nal) != NAL_TYPE_PPS {
            return Err(VideoFileError::new("malformed H.264 PPS"));
        }
        let len = u16::try_from(nal.len()).map_err(|_| VideoFileError::new("PPS exceeds avcC length field"))?;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(nal);
    }
    if let Some(bytes) = extension {
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

/// The access unit with every SPS's `level_idc` (the third payload byte:
/// profile_idc, constraint flags, level_idc) replaced, re-framed with
/// 4-byte start codes; `None` when it carries no SPS whose level can be
/// replaced, so callers can pass the original bytes through untouched. A
/// decoder that sizes its picture reorder buffer from the level (the
/// Microsoft H.264 MFT) is told a lower level to make it emit pictures one
/// access unit later. An SPS whose level byte is not a plain byte (see
/// [`sps_with_level`]) passes through unchanged.
pub fn with_sps_level_idc(access_unit: &[u8], level_idc: u8) -> Option<Vec<u8>> {
    let nals = split_annex_b(access_unit);
    if !nals.iter().any(|nal| sps_with_level(nal, level_idc).is_some()) {
        return None;
    }
    let mut out = Vec::with_capacity(access_unit.len() + 4);
    for nal in nals {
        match sps_with_level(nal, level_idc) {
            Some(sps) => push_annex_b_nal(&mut out, &sps),
            None => push_annex_b_nal(&mut out, nal),
        }
    }
    Some(out)
}

/// `nal` with its level_idc (byte 3) replaced, when it is an SPS whose byte 3 is a plain byte
/// before and after: in no `00 00 0x` (x <= 3) sequence, and not a new zero last byte. Through
/// such a sequence the byte is an emulation-prevention byte, or the new level would form a start
/// code inside the NAL or turn an emulation-prevention byte into data: the rewrite would change
/// more than the level, and a peer can send any of these (profile 0 or level 0 to 3 are not real
/// H.264, real levels are 9 to 62).
fn sps_with_level(nal: &[u8], level_idc: u8) -> Option<Vec<u8>> {
    if nal_unit_type(nal) != NAL_TYPE_SPS || nal.len() <= 3 {
        return None;
    }
    let mut sps = nal.to_vec();
    sps[3] = level_idc;
    let escaped = |b: &[u8]| (1..=3).any(|i| b.get(i..i + 3).is_some_and(|w| w[0] == 0 && w[1] == 0 && w[2] <= 3));
    if escaped(nal) || escaped(&sps) || (sps.last() == Some(&0) && nal.last() != Some(&0)) {
        return None;
    }
    Some(sps)
}

/// The H.264 access unit without its end-of-sequence and end-of-stream NAL units (each with the
/// bytes after its header, up to the next start code), the other NALs re-framed with 4-byte start
/// codes; `None` when it has none, so callers pass the original bytes through untouched. These
/// units carry no picture, and a live stream needs neither. GStreamer's `h264parse` takes such a
/// unit as its header byte alone; four or more bytes after it in the same buffer, once it has
/// seen an SPS, end in a NULL read that kills the process (1.28.7), and any peer can send that:
/// trailing zero bytes after the end of a stream are even valid H.264.
pub fn without_end_nals(access_unit: &[u8]) -> Option<Vec<u8>> {
    let is_end = |header: u8| matches!(header & 0x1f, NAL_TYPE_END_OF_SEQUENCE | NAL_TYPE_END_OF_STREAM);
    // Every NAL starts right after a `00 00 01`, as `split_annex_b` finds them.
    if !access_unit.windows(4).any(|w| w[..3] == [0, 0, 1] && is_end(w[3])) {
        return None;
    }
    let mut out = Vec::with_capacity(access_unit.len());
    for nal in split_annex_b(access_unit) {
        if !is_end(nal[0]) {
            push_annex_b_nal(&mut out, nal);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_access_unit_becomes_a_sample_and_its_sets() {
        use makepad_mp4_index::VideoCodec;
        use makepad_mp4_write::{FragmentWriter, TrackKind, TrackSpec};

        let sps = &[0x67, 0x64, 0, 0x33, 0xac, 0x1a, 0xd0, 0x05, 0, 0x16, 0xb2][..];
        let pps = &[0x68, 0xce, 0x3c, 0x80][..];
        let mut au = Vec::new();
        for nal in [&[9, 0xf0][..], sps, pps, &[0x65, 0x88, 0x84]] {
            push_annex_b_nal(&mut au, nal);
        }
        let mut out = vec![0xaa];
        let sets = avc_sample_into(&au, &mut out);
        assert_eq!(out, [0xaa, 0, 0, 0, 3, 0x65, 0x88, 0x84], "only the length-prefixed IDR is appended");
        assert_eq!(sets.sps, [sps]);
        assert_eq!(sets.pps, [pps]);
        let avcc = avc_decoder_config(&sets.sps, &sets.pps).unwrap();
        assert_eq!(&avcc[6 + 2 + sps.len() + 1 + 2 + pps.len()..], [0xfd, 0xf8, 0xf8, 0],
            "High profile carries 4:2:0, 8-bit luma and chroma, and zero SPS extensions");
        let high10 = avc_decoder_config(&[crate::sps::tests::HIGH10_SPS], &[pps]).unwrap();
        assert!(high10.ends_with(&[0xfd, 0xfa, 0xfa, 0]), "the extension carries the SPS's 10-bit depths");
        let baseline = &[0x67, 66, 0, 30, 0xda, 0x79][..];
        assert!(avc_decoder_config(&[baseline], &[pps]).unwrap().ends_with(pps));
        assert!(avc_decoder_config(&[&sps[..4]], &[pps]).is_err(), "truncated SPS format");

        let track = TrackSpec { kind: TrackKind::Avc { width: 2560, height: 1440, avcc },
            timescale: 10_000_000, enabled: true, alternate_group: 0 };
        let mut init = Vec::new();
        FragmentWriter::new(vec![track]).unwrap().init(&mut init);
        let index = makepad_mp4_index::parse_file(&init).unwrap();
        assert_eq!(index.codec, VideoCodec::H264 { sps: vec![sps.to_vec()], pps: vec![pps.to_vec()], nal_length_size: 4 });
    }

    #[test]
    fn sps_level_rewrite_touches_only_level_idc() {
        let mut au = Vec::new();
        push_annex_b_nal(&mut au, &[0x67, 0x4d, 0x00, 0x16, 0xab, 0x40]); // SPS, level 2.2
        push_annex_b_nal(&mut au, &[0x68, 0xee, 0x3c, 0x80]); // PPS
        push_annex_b_nal(&mut au, &[0x65, 0x88, 0x84]); // IDR
        let rewritten = with_sps_level_idc(&au, 10).expect("an SPS is present");
        assert_eq!(rewritten.len(), au.len());
        let changed: Vec<usize> = (0..au.len()).filter(|&i| au[i] != rewritten[i]).collect();
        assert_eq!(changed, vec![7], "only level_idc may change");
        assert_eq!(rewritten[7], 10);
        assert!(with_sps_level_idc(&rewritten[4 + 6..], 10).is_none(), "no SPS -> None");
    }

    #[test]
    fn end_nals_go_with_the_bytes_after_them() {
        // The smallest unit that crashed GStreamer's h264parse: an SPS, then end of stream with
        // four bytes after it.
        let sps = [0x67, 0x00, 0x00, 0x00, 0xac, 0x00, 0x8d, 0x78, 0xcc];
        let crashed = [&[0, 0, 1][..], &sps, &[0, 0, 1, 0x0b, 0, 0, 0, 0]].concat();
        let mut sps_only = Vec::new();
        push_annex_b_nal(&mut sps_only, &sps);
        assert_eq!(without_end_nals(&crashed), Some(sps_only.clone()), "end of stream and the bytes after it go");
        assert_eq!(without_end_nals(&sps_only), None, "a unit without end NALs passes through");

        // End of sequence between two NALs, its forbidden bit and nal_ref_idc set: only it goes.
        let idr = [0x65, 0x88, 0x84];
        let mut au = sps_only.clone();
        au.extend_from_slice(&[0, 0, 1, 0xea, 0xa0, 0xf9]);
        push_annex_b_nal(&mut au, &idr);
        let mut kept = sps_only;
        push_annex_b_nal(&mut kept, &idr);
        assert_eq!(without_end_nals(&au), Some(kept), "the NALs around an end of sequence stay, in order");
        assert_eq!(without_end_nals(&[0, 0, 1, 0x0a]), Some(Vec::new()), "a unit of an end NAL alone is empty");
    }

    #[test]
    fn split_annex_b_mixed_start_codes() {
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 0, 1]); // 4-byte start code
        data.extend_from_slice(&[0x67, 0xAA, 0xBB]); // SPS-ish
        data.extend_from_slice(&[0, 0, 1]); // 3-byte start code
        data.extend_from_slice(&[0x68, 0xCC]); // PPS-ish
        data.extend_from_slice(&[0, 0, 0, 1]);
        data.extend_from_slice(&[0x65, 0x01, 0x02, 0x03]); // IDR-ish

        let nals = split_annex_b(&data);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0xAA, 0xBB]);
        assert_eq!(nals[1], &[0x68, 0xCC]);
        assert_eq!(nals[2], &[0x65, 0x01, 0x02, 0x03]);
        assert_eq!(nal_unit_type(nals[0]), NAL_TYPE_SPS);
        assert_eq!(nal_unit_type(nals[1]), NAL_TYPE_PPS);
        assert_eq!(nal_unit_type(nals[2]), NAL_TYPE_IDR);
    }

    #[test]
    fn split_annex_b_empty_and_no_start_code() {
        assert!(split_annex_b(&[]).is_empty());
        assert!(split_annex_b(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn avcc_annex_b_round_trip() {
        let nals: [&[u8]; 2] = [&[0x67, 1, 2, 3, 4], &[0x65, 9, 9]];
        let avcc = annex_b_to_avcc(&nals);
        // 4-byte length + 5 bytes, then 4-byte length + 3 bytes.
        assert_eq!(avcc.len(), 4 + 5 + 4 + 3);
        let annex_b = avcc_to_annex_b(&avcc);
        let round_tripped = split_annex_b(&annex_b);
        assert_eq!(round_tripped.len(), 2);
        assert_eq!(round_tripped[0], nals[0]);
        assert_eq!(round_tripped[1], nals[1]);
    }

    #[test]
    fn avcc_to_annex_b_stops_on_truncated_length() {
        // Claims a 100-byte NAL but only 2 bytes follow — must not panic.
        let mut avcc = (100u32).to_be_bytes().to_vec();
        avcc.extend_from_slice(&[1, 2]);
        let out = avcc_to_annex_b(&avcc);
        assert!(out.is_empty());
    }

    #[test]
    fn push_annex_b_nal_uses_four_byte_start_code() {
        let mut out = Vec::new();
        push_annex_b_nal(&mut out, &[0x65, 1, 2]);
        assert_eq!(&out[..4], &[0, 0, 0, 1]);
        assert_eq!(&out[4..], &[0x65, 1, 2]);
    }
}
