//! Fuzz targets for the video parameter sets and framing a peer's access units reach before an
//! OS decoder sees them. Seeds are built here (the SPS byte strings are the in-crate tests'
//! own); nothing is read from disk.
//!
//! - `annex_b`: `split_annex_b` and what is built on it:
//!   (a) every NAL is a non-empty sub-slice of the input, in order, without overlap;
//!   (b) `annex_b_to_avcc` then `avcc_to_annex_b` then `split_annex_b` gives the same NALs;
//!   (c) `with_sps_level_idc(input, level)` changes only level_idc: re-framed with 4-byte start
//!       codes, it splits into as many NALs as the input; a NAL that changed is an H.264 SPS
//!       (type 7) that differs only at byte 3, where it holds `level`, whose RBSP (emulation-
//!       prevention bytes removed) differs only there too, and which gains no `00 00 0x`
//!       (x <= 2) or zero last byte. An SPS whose old and new levels are both 4 or more (real
//!       levels are 9 to 62) is always rewritten; it is `None` only when nothing is.
//!   (d) `without_end_nals` is `None` exactly when no NAL is an H.264 end of sequence or end of
//!       stream (types 10, 11); otherwise its output splits into the input's other NALs, in
//!       order, and has none left.
//! - `hevc_config`: `sps_chroma_format_idc` on the input and on each NAL (its value is 0..=3 when
//!   there is one); `hvcc_from_annex_b` is `None` without an HEVC SPS (type 33), a record
//!   starting with version 1 otherwise; `sample_from_annex_b` is the input's non-empty NALs that
//!   are not VPS, SPS or PPS, in order, each behind its 4-byte big-endian length.
//!   `rbsp` and `sps_max_sub_layers_minus1` are reached through those.

use makepad_fuzz::Target;
use makepad_video::annex_b::{
    annex_b_to_avcc, avcc_to_annex_b, hevc_nal_unit_type, nal_unit_type, push_annex_b_nal, split_annex_b, with_sps_level_idc,
    without_end_nals, HEVC_NAL_TYPE_PPS, HEVC_NAL_TYPE_SPS, HEVC_NAL_TYPE_VPS, NAL_TYPE_END_OF_SEQUENCE, NAL_TYPE_END_OF_STREAM,
    NAL_TYPE_SPS,
};
use makepad_video::hevc_config::{hvcc_from_annex_b, sample_from_annex_b, sps_chroma_format_idc};

const MAX_LEN: usize = 2048;

// ---------------------------------------------------------------------------------------------
// annex_b

fn run_annex_b(bytes: &[u8]) {
    let nals = split_annex_b(bytes);
    let (start, end) = (bytes.as_ptr() as usize, bytes.as_ptr() as usize + bytes.len());
    let mut previous_end = start;
    for nal in &nals {
        let at = nal.as_ptr() as usize;
        assert!(!nal.is_empty(), "a split NAL is never empty");
        assert!(at >= previous_end && at + nal.len() <= end, "NALs are sub-slices of the input, in order, without overlap");
        previous_end = at + nal.len();
        let _ = (nal_unit_type(nal), hevc_nal_unit_type(nal));
    }
    let _ = (nal_unit_type(&[]), hevc_nal_unit_type(&[]));

    let round = avcc_to_annex_b(&annex_b_to_avcc(&nals));
    let again = split_annex_b(&round);
    assert_eq!(again, nals, "annex_b -> avcc -> annex_b splits back to the same NALs");

    let level = bytes.last().copied().unwrap_or(0);
    let is_sps = |nal: &[u8]| nal_unit_type(nal) == NAL_TYPE_SPS && nal.len() > 3;
    let real = |nal: &[u8]| is_sps(nal) && nal[3] >= 4 && level >= 4;
    match with_sps_level_idc(bytes, level) {
        None => assert!(!nals.iter().any(|nal| real(nal)), "with_sps_level_idc rewrites an SPS whose old and new levels are both 4 or more"),
        Some(out) => {
            assert!(nals.iter().any(|nal| is_sps(nal)), "with_sps_level_idc is Some only when there is an SPS");
            let rewritten = split_annex_b(&out);
            assert_eq!(rewritten.len(), nals.len(), "the rewrite keeps the number of NALs");
            for (i, (new, old)) in rewritten.iter().zip(&nals).enumerate() {
                if new == old {
                    assert!(!real(old) || old[3] == level, "NAL {i}: an SPS whose old and new levels are both 4 or more is rewritten");
                    continue;
                }
                assert!(is_sps(old), "NAL {i}: only an SPS changes");
                assert!(new.len() == old.len() && new[3] == level, "NAL {i}: the SPS keeps its length and holds the new level_idc");
                assert!(new.iter().zip(old.iter()).enumerate().all(|(k, (a, b))| k == 3 || a == b), "NAL {i}: an SPS changes only at byte 3");
                let (was, is) = (rbsp(old), rbsp(new));
                assert!(was.len() == is.len() && is[3] == level && was.iter().zip(&is).enumerate().all(|(k, (a, b))| k == 3 || a == b),
                    "NAL {i}: the SPS's RBSP changes only at level_idc");
                let bad = |n: &[u8]| -> Vec<usize> { n.windows(3).enumerate().filter(|(_, w)| w[0] == 0 && w[1] == 0 && w[2] <= 2).map(|(k, _)| k).collect() };
                assert!(bad(new).iter().all(|k| bad(old).contains(k)) && (new.last() != Some(&0) || old.last() == Some(&0)),
                    "NAL {i}: the rewrite forms no 00 00 0x (x <= 2) inside the SPS and no zero last byte");
            }
        }
    }

    let is_end = |nal: &&[u8]| matches!(nal_unit_type(nal), NAL_TYPE_END_OF_SEQUENCE | NAL_TYPE_END_OF_STREAM);
    match without_end_nals(bytes) {
        None => assert!(!nals.iter().any(is_end), "without_end_nals passes through a unit with an end NAL"),
        Some(out) => {
            let kept: Vec<&[u8]> = nals.iter().copied().filter(|nal| !is_end(nal)).collect();
            assert!(kept.len() < nals.len(), "without_end_nals rewrites a unit without end NALs");
            assert_eq!(split_annex_b(&out), kept, "without_end_nals keeps the other NALs, in order");
            assert!(without_end_nals(&out).is_none(), "without_end_nals leaves an end NAL");
        }
    }
}

/// A NAL's RBSP: the emulation-prevention byte of every `00 00 03` removed.
fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn access_unit(nals: &[&[u8]], long_codes: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        if long_codes {
            push_annex_b_nal(&mut out, nal);
        } else {
            out.extend_from_slice(&[0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    out
}

fn annex_b_seeds(out: &mut Vec<Vec<u8>>) {
    let (sps, pps, idr) = (&[0x67u8, 0x4d, 0x00, 0x16, 0xab, 0x40][..], &[0x68u8, 0xee, 0x3c, 0x80][..], &[0x65u8, 0x88, 0x84, 0x00, 0x00][..]);
    out.push(access_unit(&[sps, pps, idr], true));
    out.push(access_unit(&[sps, pps, idr], false));
    // Mixed start codes, the first long and the rest short.
    let mut mixed = access_unit(&[sps], true);
    mixed.extend(access_unit(&[pps, idr], false));
    out.push(mixed);
    // A short SPS (no level byte), an empty NAL between two start codes, and a start code at the end.
    let mut odd = access_unit(&[&[0x67, 0x4d, 0x00]], true);
    odd.extend_from_slice(&[0, 0, 1]);
    odd.extend(access_unit(&[idr], true));
    odd.extend_from_slice(&[0, 0, 0, 1]);
    out.push(odd);
    out.push(vec![0, 0, 0, 1]);
    out.push(Vec::new());
    out.extend(hevc_seeds());
}

const ANNEX_B_DICT: &[&[u8]] = &[&[0, 0, 1], &[0, 0, 0, 1], &[0, 0, 3], &[0x67], &[0x68], &[0x65], &[0x41], &[0x42, 0x01], &[0x40, 0x01], &[0x44, 0x01]];

static ANNEX_B: Target = Target { name: "annex_b", run: run_annex_b, seeds: annex_b_seeds, dict: ANNEX_B_DICT, max_len: MAX_LEN, smoke_execs: ANNEX_B_EXECS, ..Target::BASE };
const ANNEX_B_REGRESS: &[(&str, &[u8])] = &[
    ("an SPS of profile 0 whose new level 1 forms a start code inside it (the rewrite split one NAL in two)",
     b"\x00\x00\x01\x67\x00\x00\x30\x01"),
];
/// A run is a few linear scans over at most 2 KiB: the default count.
const ANNEX_B_EXECS: u32 = 1000;

#[test]
fn fuzz_annex_b() {
    makepad_fuzz::run(&ANNEX_B, ANNEX_B_REGRESS)
}

// ---------------------------------------------------------------------------------------------
// hevc_config

fn run_hevc_config(bytes: &[u8]) {
    let chroma_ok = |value: Option<u32>| assert!(value.is_none_or(|c| c <= 3), "a chroma_format_idc is 0..=3: {value:?}");
    chroma_ok(sps_chroma_format_idc(bytes));
    let nals = split_annex_b(bytes);
    for nal in &nals {
        chroma_ok(sps_chroma_format_idc(nal));
    }
    let has_sps = nals.iter().any(|nal| hevc_nal_unit_type(nal) == HEVC_NAL_TYPE_SPS);
    match hvcc_from_annex_b(bytes) {
        None => {}
        Some(record) => {
            assert!(has_sps, "an hvcC record needs an HEVC SPS in the input");
            assert!(record.len() >= 23 && record[0] == 1, "a record starts with configurationVersion 1 and its fixed fields");
        }
    }
    let sample = sample_from_annex_b(bytes);
    let mut rest = &sample[..];
    let wanted = nals.iter().filter(|nal| !matches!(hevc_nal_unit_type(nal), HEVC_NAL_TYPE_VPS | HEVC_NAL_TYPE_SPS | HEVC_NAL_TYPE_PPS));
    for nal in wanted {
        assert!(rest.len() >= 4, "the sample lacks the length of a NAL");
        let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        assert_eq!(len, nal.len(), "a sample record's length is its NAL's");
        assert_eq!(&rest[4..4 + len], *nal, "a sample record holds its NAL");
        rest = &rest[4 + len..];
    }
    assert!(rest.is_empty(), "the sample holds no NAL beyond the input's non-parameter-set NALs");
}

// The in-crate tests' real x265 parameter sets (64x48 Main profile).
const VPS_NAL: &[u8] = &[0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x95, 0x98, 0x09];
const SPS_NAL: &[u8] = &[0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x3c, 0xa0, 0x08, 0x08, 0x06, 0x01, 0xe5, 0x96, 0x56, 0x69, 0x24, 0xca, 0xe0, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x80];
const PPS_NAL: &[u8] = &[0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40];
/// An SPS of the RExt profile whose compatibility flags make an emulation-prevention byte, with
/// chroma_format_idc 3 (the in-crate test's).
const SPS_444: &[u8] = &[0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0xba, 0x90];
/// An SPS of two sub-layers: layer 0 with a profile and level, layer 1 with a profile only.
const SPS_LAYERS: &[u8] = &[0x42, 0x01, 0x05, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 60, 0xe0, 0x00, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 60, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x9a];

fn hevc_seeds() -> Vec<Vec<u8>> {
    let slice: &[u8] = &[0x26, 0x01, 0xaf, 0x00, 0x00, 0x03, 0x01];
    let mut out = Vec::new();
    for sps in [SPS_NAL, SPS_444, SPS_LAYERS] {
        out.push(access_unit(&[sps], true));
        out.push(access_unit(&[VPS_NAL, sps, PPS_NAL, slice], true));
        out.push(access_unit(&[PPS_NAL, slice, sps], false));
    }
    out
}

fn hevc_config_seeds(out: &mut Vec<Vec<u8>>) {
    out.extend(hevc_seeds());
    // An SPS cut inside its exp-Golomb codes, and one of zeros (a long run).
    out.push(access_unit(&[&SPS_NAL[..20]], true));
    out.push(access_unit(&[&[0x42, 0x01, 0x01, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]], true));
}

const HEVC_DICT: &[&[u8]] = &[&[0, 0, 0, 1], &[0, 0, 1], &[0, 0, 3], &[0x40, 0x01], &[0x42, 0x01], &[0x44, 0x01], &[0x26, 0x01], &[0x02, 0x01], &[0x0e], &[0xff, 0xff]];

static HEVC_CONFIG: Target = Target { name: "hevc_config", run: run_hevc_config, seeds: hevc_config_seeds, dict: HEVC_DICT, max_len: MAX_LEN, smoke_execs: HEVC_CONFIG_EXECS, ..Target::BASE };
const HEVC_CONFIG_REGRESS: &[(&str, &[u8])] = &[];
/// A run reads a few SPS bit fields and copies the NALs once: the default count.
const HEVC_CONFIG_EXECS: u32 = 1000;

#[test]
fn fuzz_hevc_config() {
    makepad_fuzz::run(&HEVC_CONFIG, HEVC_CONFIG_REGRESS)
}
