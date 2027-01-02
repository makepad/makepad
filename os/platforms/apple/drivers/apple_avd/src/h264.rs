//! Clean-room `no_std` H.264 Annex-B/AVCC parser, raw EPB-preserving slice header stripper,
//! and 16-slot DPB / reference-list manager for Apple Silicon Direct-AP `AVD v4` (`AVP0`, `ch = 4`).
//!
//! Written strictly against ITU-T H.264 syntax and `docs/hw-specs/apple-m4-avd-decode.md` (§5.3–§5.7):
//! - Software parses SPS/PPS/slice headers while stripping `00 00 03` emulation-prevention bytes
//!   only inside [`RawNalBitReader`], leaving the raw VCL RBSP+EPB intact for `AVP0` DMA.
//! - Computes the exact raw byte offset (`payload_offset`) and CAVLC 3-bit offset (`cavlc_bit_offset`)
//!   needed for `SLICE_BS_HI` / `SLICE_BS_LO` / `SLICE_BS_LEN`.
#![forbid(unsafe_code)]

use crate::direct::{
    AvdDpbSlotDvas, AvdH264PicParams, AvdH264RefEntry, AvdH264ScalingLists, AvdH264SliceParams,
    AvdH264SliceType, AvdH264WeightEntry,
};
use crate::regs::AvdError;
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

/// One NAL unit sliced out of an Annex-B or AVCC access unit, retaining original raw RBSP+EPB bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NalSlice<'a> {
    /// Raw NAL bytes starting at the 1-byte NAL header (`0x67`, `0x68`, `0x65`, `0x41`, `0x21`, ...).
    pub raw: &'a [u8],
    pub nal_ref_idc: u8,
    pub nal_unit_type: u8,
    pub offset_in_au: usize,
}

/// Splits an Annex-B byte stream (`00 00 01` / `00 00 00 01`) into raw NAL slices.
pub fn split_annex_b_nals<'a>(au: &'a [u8]) -> Vec<NalSlice<'a>> {
    let mut nals = Vec::new();
    let len = au.len();
    let mut i = 0usize;

    // Locate each start code and record `(nal_start, start_code_pos)`.
    let mut starts: Vec<(usize, usize)> = Vec::new();
    while i + 2 < len {
        if au[i] == 0 && au[i + 1] == 0 {
            if au[i + 2] == 1 {
                let sc_pos = if i > 0 && au[i - 1] == 0 { i - 1 } else { i };
                starts.push((i + 3, sc_pos));
                i += 3;
                continue;
            } else if i + 3 < len && au[i + 2] == 0 && au[i + 3] == 1 {
                starts.push((i + 4, i));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    for idx in 0..starts.len() {
        let nal_start = starts[idx].0;
        let mut nal_end = if idx + 1 < starts.len() {
            starts[idx + 1].1
        } else {
            len
        };
        while nal_end > nal_start && au[nal_end - 1] == 0 {
            nal_end -= 1;
        }
        if nal_start < nal_end {
            let raw = &au[nal_start..nal_end];
            let hdr = raw[0];
            nals.push(NalSlice {
                raw,
                nal_ref_idc: (hdr >> 5) & 0x3,
                nal_unit_type: hdr & 0x1f,
                offset_in_au: nal_start,
            });
        }
    }
    nals
}

/// Splits an AVCC length-prefixed access unit (2 or 4 byte big-endian NAL lengths) into raw NAL slices.
pub fn split_avcc_nals<'a>(au: &'a [u8], len_bytes: usize) -> Result<Vec<NalSlice<'a>>, AvdError> {
    if len_bytes != 2 && len_bytes != 4 {
        return Err(AvdError::BitstreamError);
    }
    let mut nals = Vec::new();
    let mut off = 0usize;
    while off + len_bytes <= au.len() {
        let nal_len = if len_bytes == 4 {
            u32::from_be_bytes([au[off], au[off + 1], au[off + 2], au[off + 3]]) as usize
        } else {
            u16::from_be_bytes([au[off], au[off + 1]]) as usize
        };
        off += len_bytes;
        if nal_len == 0 || off + nal_len > au.len() {
            return Err(AvdError::BitstreamError);
        }
        let raw = &au[off..off + nal_len];
        let hdr = raw[0];
        nals.push(NalSlice {
            raw,
            nal_ref_idc: (hdr >> 5) & 0x3,
            nal_unit_type: hdr & 0x1f,
            offset_in_au: off,
        });
        off += nal_len;
    }
    Ok(nals)
}

/// Bitstream reader operating directly over raw NAL bytes (starting after the 1-byte NAL header),
/// skipping `00 00 03` emulation-prevention bytes on the fly while preserving exact raw byte and
/// bit positions for Direct-AP `AVP0` DMA submission (`§5.3`).
pub struct RawNalBitReader<'a> {
    raw: &'a [u8],
    /// Next raw byte index to fetch when `bit_in_byte == 0`.
    next_byte: usize,
    /// Raw byte index of `cur_byte` when `bit_in_byte > 0`.
    cur_byte_idx: usize,
    cur_byte: u8,
    /// Number of bits consumed from `cur_byte` (`0` = no active byte, `1..=7` = mid-byte).
    bit_in_byte: u8,
    /// Consecutive `0x00` raw bytes seen up through `cur_byte` (for `00 00 03` EPB detection).
    zeros_seen: u8,
    /// Consecutive `0x00` raw bytes immediately BEFORE `cur_byte_idx`.
    zeros_before_cur: u8,
}

impl<'a> RawNalBitReader<'a> {
    /// Creates a reader positioned at byte `1` of a raw NAL (immediately after the 1-byte NAL header).
    pub fn new(raw_nal: &'a [u8]) -> Result<Self, AvdError> {
        if raw_nal.is_empty() {
            return Err(AvdError::BitstreamError);
        }
        Ok(Self {
            raw: raw_nal,
            next_byte: 1,
            cur_byte_idx: 0,
            cur_byte: 0,
            bit_in_byte: 0,
            zeros_seen: 0,
            zeros_before_cur: 0,
        })
    }

    fn fetch_next_byte(&mut self) -> Result<(), AvdError> {
        if self.next_byte >= self.raw.len() {
            return Err(AvdError::BitstreamError);
        }
        if self.zeros_seen >= 2 && self.raw[self.next_byte] == 0x03 {
            self.next_byte += 1;
            self.zeros_seen = 0;
            if self.next_byte >= self.raw.len() {
                return Err(AvdError::BitstreamError);
            }
        }
        let idx = self.next_byte;
        let b = self.raw[idx];
        self.zeros_before_cur = self.zeros_seen;
        self.cur_byte_idx = idx;
        self.cur_byte = b;
        self.next_byte = idx + 1;
        self.bit_in_byte = 0;
        self.zeros_seen = if b == 0 {
            self.zeros_seen.saturating_add(1)
        } else {
            0
        };
        Ok(())
    }

    pub fn read_bit(&mut self) -> Result<u32, AvdError> {
        if self.bit_in_byte == 0 {
            self.fetch_next_byte()?;
        }
        let shift = 7 - self.bit_in_byte;
        let bit = u32::from((self.cur_byte >> shift) & 1);
        self.bit_in_byte = (self.bit_in_byte + 1) & 7;
        Ok(bit)
    }

    pub fn read_flag(&mut self) -> Result<bool, AvdError> {
        Ok(self.read_bit()? != 0)
    }

    pub fn read_bits(&mut self, count: u8) -> Result<u32, AvdError> {
        if count > 32 {
            return Err(AvdError::BitstreamError);
        }
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | self.read_bit()?;
        }
        Ok(val)
    }

    pub fn read_ue(&mut self) -> Result<u32, AvdError> {
        let mut zeros = 0u8;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return Err(AvdError::BitstreamError);
            }
        }
        if zeros == 0 {
            return Ok(0);
        }
        let suffix = self.read_bits(zeros)?;
        ((1u32 << zeros) - 1)
            .checked_add(suffix)
            .ok_or(AvdError::BitstreamError)
    }

    pub fn read_se(&mut self) -> Result<i32, AvdError> {
        let code = self.read_ue()?;
        let mag = ((code + 1) >> 1) as i32;
        if (code & 1) != 0 {
            Ok(mag)
        } else {
            Ok(-mag)
        }
    }

    /// True if more RBSP bits remain before the trailing `rbsp_stop_one_bit` (`1` followed by `0*`).
    pub fn more_rbsp_data(&self) -> bool {
        // Reconstruct remaining RBSP bytes (stripping EPBs) from current position to find stop bit.
        let mut rem_bytes: Vec<u8> = Vec::new();
        let mut pos = self.next_byte;
        let mut z = self.zeros_seen;
        while pos < self.raw.len() {
            if z >= 2 && self.raw[pos] == 0x03 {
                pos += 1;
                z = 0;
                continue;
            }
            let b = self.raw[pos];
            rem_bytes.push(b);
            z = if b == 0 { z.saturating_add(1) } else { 0 };
            pos += 1;
        }
        // Trim trailing zero bytes in RBSP.
        while rem_bytes.last() == Some(&0) {
            rem_bytes.pop();
        }
        if !rem_bytes.is_empty() {
            // If we have more than one non-zero-terminated byte remaining, definitely more data.
            if self.bit_in_byte != 0 || rem_bytes.len() > 1 {
                return true;
            }
            // Single remaining byte: stop bit is the lowest set bit. More data iff bits exist above it.
            let last = rem_bytes[0];
            return last != 0x80;
        }
        if self.bit_in_byte == 0 {
            return false;
        }
        let rem_bits = 8 - self.bit_in_byte;
        let mask = (1u8 << rem_bits) - 1;
        let tail = self.cur_byte & mask;
        // Stop bit alone is `1 << (rem_bits - 1)` followed by zeros.
        tail != 0 && tail != (1u8 << (rem_bits - 1))
    }

    /// Computes `(payload_offset, cavlc_bit_offset, skip_boundary_epb_at_next_byte)` for `AVP0`
    /// right after finishing the slice header (`§5.3`).
    pub fn slice_payload_location(&mut self, cabac: bool) -> Result<(usize, u8, bool), AvdError> {
        if cabac {
            // CABAC aligns to the next byte boundary via `cabac_alignment_one_bit` (all 1s).
            let mut start = self.next_byte;
            if self.bit_in_byte == 0
                && self.zeros_seen >= 2
                && start < self.raw.len()
                && self.raw[start] == 0x03
            {
                start += 1;
            }
            if start >= self.raw.len() {
                return Err(AvdError::BitstreamError);
            }
            // A header ending in `00` followed by payload `00 03`: that `03` is an EPB `AVP0`
            // cannot recognize, as it starts fresh at the payload's first byte.
            let skip_boundary_epb = start == self.next_byte
                && self.zeros_seen == 1
                && self.raw[start] == 0
                && self.raw.get(start + 1) == Some(&0x03);
            Ok((start, 0, skip_boundary_epb))
        } else {
            // CAVLC starts immediately at the current raw bit with no byte alignment.
            if self.bit_in_byte == 0 {
                let mut start = self.next_byte;
                if self.zeros_seen >= 2 && start < self.raw.len() && self.raw[start] == 0x03 {
                    start += 1;
                }
                if start >= self.raw.len() {
                    return Err(AvdError::BitstreamError);
                }
                Ok((start, 0, false))
            } else {
                // Mid-byte: if the header had `0x00` immediately before `cur_byte_idx`, `cur_byte == 0x00`,
                // and `raw[cur_byte_idx + 1] == 0x03`, that `0x03` is a boundary EPB that AVP0 won't
                // recognize because AVP0 starts fresh at `cur_byte_idx` seeing only one `0x00`.
                let skip_boundary_epb = self.zeros_before_cur >= 1
                    && self.cur_byte == 0
                    && self.raw.get(self.cur_byte_idx + 1) == Some(&0x03);
                Ok((self.cur_byte_idx, self.bit_in_byte, skip_boundary_epb))
            }
        }
    }
}

/// Copies the raw VCL slice payload (`raw_nal[payload_offset..]`) into `dst`, handling the rare
/// boundary-EPB case cleanly while preserving all internal `00 00 03` EPBs for hardware.
pub fn append_slice_payload_for_hw(
    raw_nal: &[u8],
    payload_offset: usize,
    skip_boundary_epb: bool,
    dst: &mut Vec<u8>,
) -> Result<(usize, usize), AvdError> {
    if payload_offset >= raw_nal.len() {
        return Err(AvdError::BitstreamError);
    }
    if !dst.is_empty() {
        let pad = dst.len().next_multiple_of(16) - dst.len();
        dst.resize(dst.len() + pad, 0);
    }
    let start = dst.len();
    if skip_boundary_epb && payload_offset + 1 < raw_nal.len() && raw_nal[payload_offset + 1] == 0x03 {
        dst.push(raw_nal[payload_offset]);
        dst.extend_from_slice(&raw_nal[payload_offset + 2..]);
    } else {
        dst.extend_from_slice(&raw_nal[payload_offset..]);
    }
    let len = dst.len() - start;
    Ok((start, len))
}

const ZIGZAG_4X4: [usize; 16] = [
    0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15,
];

const ZIGZAG_8X8: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5,
    12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const DEFAULT_4X4_INTRA: [u8; 16] = [
    6, 13, 20, 28, 13, 20, 28, 32, 20, 28, 32, 37, 28, 32, 37, 42,
];

const DEFAULT_4X4_INTER: [u8; 16] = [
    10, 14, 20, 24, 14, 20, 24, 27, 20, 24, 27, 30, 24, 27, 30, 34,
];

const DEFAULT_8X8_INTRA: [u8; 64] = [
    6, 10, 13, 16, 18, 23, 25, 27, 10, 11, 16, 18, 23, 25, 27, 29,
    13, 16, 18, 23, 25, 27, 29, 31, 16, 18, 23, 25, 27, 29, 31, 33,
    18, 23, 25, 27, 29, 31, 33, 36, 23, 25, 27, 29, 31, 33, 36, 38,
    25, 27, 29, 31, 33, 36, 38, 40, 27, 29, 31, 33, 36, 38, 40, 42,
];

const DEFAULT_8X8_INTER: [u8; 64] = [
    9, 13, 15, 17, 19, 21, 22, 24, 13, 13, 17, 19, 21, 22, 24, 25,
    15, 17, 19, 21, 22, 24, 25, 27, 17, 19, 21, 22, 24, 25, 27, 28,
    19, 21, 22, 24, 25, 27, 28, 30, 21, 22, 24, 25, 27, 28, 30, 32,
    22, 24, 25, 27, 28, 30, 32, 33, 24, 25, 27, 28, 30, 32, 33, 35,
];

fn parse_scaling_list<const N: usize>(
    br: &mut RawNalBitReader<'_>,
    scan: &[usize; N],
    default: &[u8; N],
) -> Result<[u8; N], AvdError> {
    let mut out = [0u8; N];
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for (j, &raster_idx) in scan.iter().enumerate() {
        if next_scale != 0 {
            let delta = br.read_se()?;
            next_scale = (last_scale + delta + 256) & 0xff;
            if j == 0 && next_scale == 0 {
                return Ok(*default);
            }
        }
        let val = if next_scale == 0 { last_scale } else { next_scale };
        out[raster_idx] = val as u8;
        last_scale = val;
    }
    Ok(out)
}

fn parse_scaling_matrix(
    br: &mut RawNalBitReader<'_>,
    count: usize,
    base: Option<&AvdH264ScalingLists>,
) -> Result<AvdH264ScalingLists, AvdError> {
    let mut sl = base.cloned().unwrap_or_else(|| AvdH264ScalingLists {
        mask_4x4: 0x3f,
        mask_8x8: if count > 6 { (1u8 << (count - 6)) - 1 } else { 0 },
        lists_4x4: [
            DEFAULT_4X4_INTRA,
            DEFAULT_4X4_INTRA,
            DEFAULT_4X4_INTRA,
            DEFAULT_4X4_INTER,
            DEFAULT_4X4_INTER,
            DEFAULT_4X4_INTER,
        ],
        lists_8x8: [
            DEFAULT_8X8_INTRA,
            DEFAULT_8X8_INTER,
            DEFAULT_8X8_INTRA,
            DEFAULT_8X8_INTER,
            DEFAULT_8X8_INTRA,
            DEFAULT_8X8_INTER,
        ],
    });
    sl.mask_4x4 = 0x3f;
    if count > 6 {
        sl.mask_8x8 = (1u8 << (count - 6).min(6)) - 1;
    }
    for i in 0..count.min(12) {
        let present = br.read_flag()?;
        if i < 6 {
            if present {
                let def = if i < 3 { &DEFAULT_4X4_INTRA } else { &DEFAULT_4X4_INTER };
                sl.lists_4x4[i] = parse_scaling_list(br, &ZIGZAG_4X4, def)?;
            } else if base.is_none() {
                sl.lists_4x4[i] = match i {
                    0 => DEFAULT_4X4_INTRA,
                    3 => DEFAULT_4X4_INTER,
                    _ => sl.lists_4x4[i - 1],
                };
            } else if i != 0 && i != 3 {
                sl.lists_4x4[i] = sl.lists_4x4[i - 1];
            }
        } else {
            let k = i - 6;
            if present {
                let def = if (k & 1) == 0 { &DEFAULT_8X8_INTRA } else { &DEFAULT_8X8_INTER };
                sl.lists_8x8[k] = parse_scaling_list(br, &ZIGZAG_8X8, def)?;
            } else if base.is_none() {
                sl.lists_8x8[k] = match k {
                    0 => DEFAULT_8X8_INTRA,
                    1 => DEFAULT_8X8_INTER,
                    _ => sl.lists_8x8[k - 2],
                };
            } else if k >= 2 {
                sl.lists_8x8[k] = sl.lists_8x8[k - 2];
            }
        }
    }
    Ok(sl)
}

fn skip_hrd_params(br: &mut RawNalBitReader<'_>) -> Result<(), AvdError> {
    let cpb_cnt_m1 = br.read_ue()? as usize;
    if cpb_cnt_m1 > 31 {
        return Err(AvdError::BitstreamError);
    }
    let _ = br.read_bits(4)?; // bit_rate_scale
    let _ = br.read_bits(4)?; // cpb_size_scale
    for _ in 0..=cpb_cnt_m1 {
        let _ = br.read_ue()?; // bit_rate_value_minus1
        let _ = br.read_ue()?; // cpb_size_value_minus1
        let _ = br.read_bit()?; // cbr_flag
    }
    let _ = br.read_bits(5)?; // initial_cpb_removal_delay_length_minus1
    let _ = br.read_bits(5)?; // cpb_removal_delay_length_minus1
    let _ = br.read_bits(5)?; // dpb_output_delay_length_minus1
    let _ = br.read_bits(5)?; // time_offset_length
    Ok(())
}

/// Parsed H.264 Sequence Parameter Set (SPS).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvdH264Sps {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub sps_id: u8,
    pub chroma_format_idc: u8,
    pub separate_colour_plane_flag: bool,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub qpprime_y_zero_transform_bypass_flag: bool,
    pub scaling: Option<Box<AvdH264ScalingLists>>,
    pub log2_max_frame_num_minus4: u8,
    pub pic_order_cnt_type: u8,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub delta_pic_order_always_zero_flag: bool,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: Vec<i32>,
    pub max_num_ref_frames: u8,
    pub pic_width_in_mbs: u32,
    pub pic_height_in_mbs: u32,
    pub frame_mbs_only_flag: bool,
    pub direct_8x8_inference_flag: bool,
    pub crop_left_px: u32,
    pub crop_right_px: u32,
    pub crop_top_px: u32,
    pub crop_bottom_px: u32,
    pub display_width: u32,
    pub display_height: u32,
    /// VUI `video_full_range_flag` (default `false` = limited range).
    pub full_range: bool,
    /// VUI `matrix_coefficients` (`1`=BT.709, `5/6`=BT.601, `9`=BT.2020, `2`=unspecified).
    pub matrix_coefficients: u8,
    /// How many pictures can come before one in decode order and after it in output order: the VUI's
    /// `max_num_reorder_frames`, or what §E.2.1 infers without it.
    pub reorder_depth: u8,
}

/// `MaxDpbFrames` (§A.3.1, table A-1) of a level for frames of `frame_mbs` macroblocks.
fn max_dpb_frames(level_idc: u8, frame_mbs: u32) -> u8 {
    let max_dpb_mbs: u32 = match level_idc {
        9 | 10 => 396,
        11 => 900,
        12 | 13 | 20 => 2_376,
        21 => 4_752,
        22 | 30 => 8_100,
        31 => 18_000,
        32 => 20_480,
        40 | 41 => 32_768,
        42 => 34_816,
        50 => 110_400,
        51 | 52 => 184_320,
        _ => 696_320,
    };
    (max_dpb_mbs / frame_mbs).min(16) as u8
}

impl AvdH264Sps {
    pub fn parse(raw_nal: &[u8]) -> Result<Self, AvdError> {
        let mut br = RawNalBitReader::new(raw_nal)?;
        let profile_idc = br.read_bits(8)? as u8;
        let constraints = br.read_bits(8)?;
        let level_idc = br.read_bits(8)? as u8;
        let sps_id = br.read_ue()?;
        if sps_id >= 32 {
            return Err(AvdError::BitstreamError);
        }

        let mut chroma_format_idc = 1u8;
        let mut separate_colour_plane_flag = false;
        let mut bit_depth_luma_minus8 = 0u8;
        let mut bit_depth_chroma_minus8 = 0u8;
        let mut qpprime_y_zero_transform_bypass_flag = false;
        let mut scaling = None;

        if matches!(
            profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            chroma_format_idc = br.read_ue()? as u8;
            if chroma_format_idc > 3 {
                return Err(AvdError::BitstreamError);
            }
            if chroma_format_idc == 3 {
                separate_colour_plane_flag = br.read_flag()?;
            }
            bit_depth_luma_minus8 = br.read_ue()? as u8;
            bit_depth_chroma_minus8 = br.read_ue()? as u8;
            if bit_depth_luma_minus8 > 6 || bit_depth_chroma_minus8 > 6 {
                return Err(AvdError::BitstreamError);
            }
            qpprime_y_zero_transform_bypass_flag = br.read_flag()?;
            if br.read_flag()? {
                let count = if chroma_format_idc != 3 { 8 } else { 12 };
                scaling = Some(Box::new(parse_scaling_matrix(&mut br, count, None)?));
            }
        }

        let log2_max_frame_num_minus4 = br.read_ue()? as u8;
        if log2_max_frame_num_minus4 > 12 {
            return Err(AvdError::BitstreamError);
        }
        let pic_order_cnt_type = br.read_ue()? as u8;
        let mut log2_max_pic_order_cnt_lsb_minus4 = 0u8;
        let mut delta_pic_order_always_zero_flag = false;
        let mut offset_for_non_ref_pic = 0i32;
        let mut offset_for_top_to_bottom_field = 0i32;
        let mut offset_for_ref_frame = Vec::new();
        match pic_order_cnt_type {
            0 => {
                log2_max_pic_order_cnt_lsb_minus4 = br.read_ue()? as u8;
                if log2_max_pic_order_cnt_lsb_minus4 > 12 {
                    return Err(AvdError::BitstreamError);
                }
            }
            1 => {
                delta_pic_order_always_zero_flag = br.read_flag()?;
                offset_for_non_ref_pic = br.read_se()?;
                offset_for_top_to_bottom_field = br.read_se()?;
                let n = br.read_ue()? as usize;
                if n > 255 {
                    return Err(AvdError::BitstreamError);
                }
                offset_for_ref_frame.reserve(n);
                for _ in 0..n {
                    offset_for_ref_frame.push(br.read_se()?);
                }
            }
            2 => {}
            _ => return Err(AvdError::BitstreamError),
        }

        let max_num_ref_frames = br.read_ue()?.min(16) as u8;
        let _gaps_allowed = br.read_flag()?;
        let pic_width_in_mbs = br.read_ue()?.checked_add(1).ok_or(AvdError::BitstreamError)?;
        let pic_height_in_map_units =
            br.read_ue()?.checked_add(1).ok_or(AvdError::BitstreamError)?;
        let frame_mbs_only_flag = br.read_flag()?;
        if !frame_mbs_only_flag {
            let _mb_adaptive_frame_field = br.read_flag()?;
        }
        let direct_8x8_inference_flag = br.read_flag()?;

        let pic_height_in_mbs = pic_height_in_map_units * if frame_mbs_only_flag { 1 } else { 2 };
        let coded_w = pic_width_in_mbs.saturating_mul(16);
        let coded_h = pic_height_in_mbs.saturating_mul(16);
        if coded_w == 0 || coded_h == 0 || coded_w > 4096 || coded_h > 4096 {
            return Err(AvdError::InvalidSurface);
        }

        let (mut crop_left_px, mut crop_right_px, mut crop_top_px, mut crop_bottom_px) =
            (0u32, 0u32, 0u32, 0u32);
        if br.read_flag()? {
            let l = br.read_ue()?;
            let r = br.read_ue()?;
            let t = br.read_ue()?;
            let b = br.read_ue()?;
            let (crop_unit_x, crop_unit_y) = if chroma_format_idc == 0 || separate_colour_plane_flag
            {
                (1u32, if frame_mbs_only_flag { 1u32 } else { 2u32 })
            } else {
                let sub_w = if chroma_format_idc == 3 { 1u32 } else { 2u32 };
                let sub_h = if chroma_format_idc == 1 { 2u32 } else { 1u32 };
                (sub_w, sub_h * if frame_mbs_only_flag { 1 } else { 2 })
            };
            crop_left_px = l.saturating_mul(crop_unit_x);
            crop_right_px = r.saturating_mul(crop_unit_x);
            crop_top_px = t.saturating_mul(crop_unit_y);
            crop_bottom_px = b.saturating_mul(crop_unit_y);
        }

        let display_width = coded_w
            .checked_sub(crop_left_px.saturating_add(crop_right_px))
            .filter(|&w| w > 0)
            .ok_or(AvdError::InvalidSurface)?;
        let display_height = coded_h
            .checked_sub(crop_top_px.saturating_add(crop_bottom_px))
            .filter(|&h| h > 0)
            .ok_or(AvdError::InvalidSurface)?;

        let mut full_range = false;
        let mut matrix_coefficients = 2u8;
        let mut max_num_reorder_frames = None;
        if br.read_flag().unwrap_or(false) {
            // VUI parameters (best-effort parse; never fail an otherwise valid SPS on truncated VUI).
            let _ = (|| -> Result<(), AvdError> {
                if br.read_flag()? {
                    let idc = br.read_bits(8)?;
                    if idc == 255 {
                        let _ = br.read_bits(16)?;
                        let _ = br.read_bits(16)?;
                    }
                }
                if br.read_flag()? {
                    let _ = br.read_flag()?;
                }
                if br.read_flag()? {
                    let _ = br.read_bits(3)?; // video_format
                    full_range = br.read_flag()?;
                    if br.read_flag()? {
                        let _ = br.read_bits(8)?; // colour_primaries
                        let _ = br.read_bits(8)?; // transfer_characteristics
                        matrix_coefficients = br.read_bits(8)? as u8;
                    }
                }
                if br.read_flag()? {
                    let _ = br.read_ue()?;
                    let _ = br.read_ue()?;
                }
                if br.read_flag()? {
                    let _ = br.read_bits(32)?;
                    let _ = br.read_bits(32)?;
                    let _ = br.read_flag()?;
                }
                let nal_hrd = br.read_flag()?;
                if nal_hrd {
                    skip_hrd_params(&mut br)?;
                }
                let vcl_hrd = br.read_flag()?;
                if vcl_hrd {
                    skip_hrd_params(&mut br)?;
                }
                if nal_hrd || vcl_hrd {
                    let _ = br.read_flag()?;
                }
                let _ = br.read_flag()?; // pic_struct_present_flag
                if br.read_flag()? {
                    let _ = br.read_flag()?;
                    let _ = br.read_ue()?;
                    let _ = br.read_ue()?;
                    let _ = br.read_ue()?;
                    let _ = br.read_ue()?;
                    max_num_reorder_frames = Some(br.read_ue()?.min(16) as u8);
                    let _ = br.read_ue()?;
                }
                Ok(())
            })();
        }

        // §E.2.1: a stream that does not say may use all of its DPB, but not in the intra profiles. Order
        // type 2 is decode order. Constrained baseline promises nothing: its P slices can reorder too.
        let set3 = constraints & 0x10 != 0;
        let intra_only = matches!(profile_idc, 44 | 86 | 100 | 110 | 122 | 244) && set3;
        let reorder_depth = max_num_reorder_frames.unwrap_or(if intra_only || pic_order_cnt_type == 2 {
            0
        } else {
            // The older profiles say level 1b, which the others call 9, with 11 and a constraint flag.
            let level = if level_idc == 11 && set3 && matches!(profile_idc, 66 | 77 | 88) { 9 } else { level_idc };
            // A level too low for the picture still leaves room for the references.
            max_dpb_frames(level, pic_width_in_mbs * pic_height_in_mbs).max(max_num_ref_frames)
        });

        Ok(Self {
            profile_idc,
            level_idc,
            sps_id: sps_id as u8,
            chroma_format_idc,
            separate_colour_plane_flag,
            bit_depth_luma_minus8,
            bit_depth_chroma_minus8,
            qpprime_y_zero_transform_bypass_flag,
            scaling,
            log2_max_frame_num_minus4,
            pic_order_cnt_type,
            log2_max_pic_order_cnt_lsb_minus4,
            delta_pic_order_always_zero_flag,
            offset_for_non_ref_pic,
            offset_for_top_to_bottom_field,
            offset_for_ref_frame,
            max_num_ref_frames,
            pic_width_in_mbs,
            pic_height_in_mbs,
            frame_mbs_only_flag,
            direct_8x8_inference_flag,
            crop_left_px,
            crop_right_px,
            crop_top_px,
            crop_bottom_px,
            display_width,
            display_height,
            full_range,
            matrix_coefficients,
            reorder_depth,
        })
    }

    /// True if `AVD v4` Direct-AP 8-bit 4:2:0 NV12 pipeline supports this SPS.
    pub fn is_supported_direct_8bit_420(&self) -> bool {
        self.chroma_format_idc == 1
            && !self.separate_colour_plane_flag
            && self.bit_depth_luma_minus8 == 0
            && self.bit_depth_chroma_minus8 == 0
    }
}

/// Parsed H.264 Picture Parameter Set (PPS).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvdH264Pps {
    pub pps_id: u8,
    pub sps_id: u8,
    pub entropy_coding_mode_flag: bool,
    pub bottom_field_pic_order_in_frame_present_flag: bool,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub weighted_pred_flag: bool,
    pub weighted_bipred_idc: u8,
    pub pic_init_qp_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub deblocking_filter_control_present_flag: bool,
    pub constrained_intra_pred_flag: bool,
    pub redundant_pic_cnt_present_flag: bool,
    pub transform_8x8_mode_flag: bool,
    pub scaling: Option<Box<AvdH264ScalingLists>>,
    pub second_chroma_qp_index_offset: i8,
}

impl AvdH264Pps {
    pub fn parse(raw_nal: &[u8], sps_table: &[Option<AvdH264Sps>]) -> Result<Self, AvdError> {
        let mut br = RawNalBitReader::new(raw_nal)?;
        let pps_id = br.read_ue()?;
        let sps_id = br.read_ue()?;
        if pps_id >= 256 || sps_id >= 32 {
            return Err(AvdError::BitstreamError);
        }
        let entropy_coding_mode_flag = br.read_flag()?;
        let bottom_field_pic_order_in_frame_present_flag = br.read_flag()?;
        let num_slice_groups_minus1 = br.read_ue()?;
        if num_slice_groups_minus1 != 0 {
            return Err(AvdError::UnsupportedCodec);
        }
        let num_ref_idx_l0_default_active_minus1 = (br.read_ue()? as u8).min(31);
        let num_ref_idx_l1_default_active_minus1 = (br.read_ue()? as u8).min(31);
        let weighted_pred_flag = br.read_flag()?;
        let weighted_bipred_idc = br.read_bits(2)? as u8;
        let pic_init_qp_minus26 = br.read_se()?.clamp(-26, 25) as i8;
        let _pic_init_qs_minus26 = br.read_se()?;
        let chroma_qp_index_offset = br.read_se()?.clamp(-12, 12) as i8;
        let deblocking_filter_control_present_flag = br.read_flag()?;
        let constrained_intra_pred_flag = br.read_flag()?;
        let redundant_pic_cnt_present_flag = br.read_flag()?;

        let mut transform_8x8_mode_flag = false;
        let mut scaling = None;
        let mut second_chroma_qp_index_offset = chroma_qp_index_offset;
        if br.more_rbsp_data() {
            transform_8x8_mode_flag = br.read_flag()?;
            if br.read_flag()? {
                let sps = sps_table[sps_id as usize].as_ref();
                let chroma = sps.map_or(1, |s| s.chroma_format_idc);
                let count = 6 + if transform_8x8_mode_flag {
                    if chroma != 3 { 2 } else { 6 }
                } else {
                    0
                };
                scaling = Some(Box::new(parse_scaling_matrix(
                    &mut br,
                    count,
                    sps.and_then(|s| s.scaling.as_deref()),
                )?));
            }
            second_chroma_qp_index_offset = br.read_se()?.clamp(-12, 12) as i8;
        }

        Ok(Self {
            pps_id: pps_id as u8,
            sps_id: sps_id as u8,
            entropy_coding_mode_flag,
            bottom_field_pic_order_in_frame_present_flag,
            num_ref_idx_l0_default_active_minus1,
            num_ref_idx_l1_default_active_minus1,
            weighted_pred_flag,
            weighted_bipred_idc,
            pic_init_qp_minus26,
            chroma_qp_index_offset,
            deblocking_filter_control_present_flag,
            constrained_intra_pred_flag,
            redundant_pic_cnt_present_flag,
            transform_8x8_mode_flag,
            scaling,
            second_chroma_qp_index_offset,
        })
    }
}

/// One `ref_pic_list_modification` operation (`idc = 0, 1, 2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefListModOp {
    pub idc: u8,
    pub value: u32,
}

/// One H.264 MMCO (`memory_management_control_operation`, `1..=6`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmcoOp {
    UnmarkShortTerm { diff_pic_num_minus1: u32 },
    UnmarkLongTerm { long_term_pic_num: u32 },
    AssignShortToLong { diff_pic_num_minus1: u32, long_term_frame_idx: u32 },
    SetMaxLongTermIdx { max_long_term_frame_idx_plus1: u32 },
    ResetAllRefs,
    MarkCurrentAsLongTerm { long_term_frame_idx: u32 },
}

/// Parsed H.264 slice header plus exact raw DMA payload start offset and CAVLC bit offset (`§5.3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSlice {
    pub nal_ref_idc: u8,
    pub is_idr: bool,
    pub first_mb_in_slice: u32,
    pub slice_type: AvdH264SliceType,
    pub pps_id: u8,
    pub frame_num: u32,
    pub idr_pic_id: u32,
    pub pic_order_cnt_lsb: u32,
    pub delta_pic_order_cnt_bottom: i32,
    pub delta_pic_order_cnt: [i32; 2],
    pub redundant_pic_cnt: u32,
    pub direct_spatial_mv_pred_flag: bool,
    pub num_ref_idx_l0_active: u8,
    pub num_ref_idx_l1_active: u8,
    pub ref_mod_l0: Vec<RefListModOp>,
    pub ref_mod_l1: Vec<RefListModOp>,
    pub wp_mode: u8,
    pub luma_log2_weight_denom: u8,
    pub chroma_log2_weight_denom: u8,
    pub weights: Vec<AvdH264WeightEntry>,
    pub no_output_of_prior_pics_flag: bool,
    pub long_term_reference_flag: bool,
    pub adaptive_ref_pic_marking_mode_flag: bool,
    pub mmco: Vec<MmcoOp>,
    pub cabac_init_idc: u8,
    pub slice_qp: i32,
    pub dbf_idc: u8,
    pub alpha_c0_div2: i8,
    pub beta_div2: i8,
    /// Byte offset inside the raw NAL where VCL slice data starts (`§5.3`).
    pub payload_offset: usize,
    /// Remaining bytes in `raw_nal` from `payload_offset`.
    pub payload_len: usize,
    /// 3-bit CAVLC bit offset (`0` for CABAC).
    pub cavlc_bit_offset: u8,
    /// True only in the rare case where `raw_nal[payload_offset + 1] == 0x03` is a boundary EPB.
    pub skip_boundary_epb: bool,
}

/// Peeks the `pic_parameter_set_id` from a raw VCL slice NAL (`first_mb_in_slice`, `slice_type`, `pps_id`).
pub fn peek_raw_slice_pps_id(raw_nal: &[u8]) -> Result<u8, AvdError> {
    let mut br = RawNalBitReader::new(raw_nal)?;
    let _first_mb = br.read_ue()?;
    let _slice_type = br.read_ue()?;
    let pps_id = br.read_ue()?;
    if pps_id >= 256 {
        return Err(AvdError::BitstreamError);
    }
    Ok(pps_id as u8)
}

fn parse_ref_list_mod(br: &mut RawNalBitReader<'_>, out: &mut Vec<RefListModOp>) -> Result<(), AvdError> {
    if !br.read_flag()? {
        return Ok(());
    }
    for _ in 0..32 {
        let idc = br.read_ue()? as u8;
        match idc {
            0 | 1 | 2 => {
                let value = br.read_ue()?;
                out.push(RefListModOp { idc, value });
            }
            3 => break,
            _ => return Err(AvdError::BitstreamError),
        }
    }
    Ok(())
}

fn parse_pred_weight_table(
    br: &mut RawNalBitReader<'_>,
    slice_type: AvdH264SliceType,
    chroma_array_type: u8,
    num_l0: u8,
    num_l1: u8,
) -> Result<(u8, u8, Vec<AvdH264WeightEntry>), AvdError> {
    let luma_denom = (br.read_ue()? as u8).min(7);
    let chroma_denom = if chroma_array_type != 0 {
        (br.read_ue()? as u8).min(7)
    } else {
        0
    };
    let mut weights = Vec::new();
    let lists: &[(u8, u8)] = if slice_type == AvdH264SliceType::B {
        &[(0, num_l0), (1, num_l1)]
    } else {
        &[(0, num_l0)]
    };
    for &(list, count) in lists {
        for idx in 0..count {
            if br.read_flag()? {
                let w = br.read_se()?.clamp(-128, 127) as i16;
                let o = br.read_se()?.clamp(-128, 127) as i16;
                weights.push(AvdH264WeightEntry { list, comp: 0, ref_idx: idx, weight: w, offset: o });
            }
            if chroma_array_type != 0 && br.read_flag()? {
                for comp in 1u8..=2u8 {
                    let w = br.read_se()?.clamp(-128, 127) as i16;
                    let o = br.read_se()?.clamp(-128, 127) as i16;
                    weights.push(AvdH264WeightEntry { list, comp, ref_idx: idx, weight: w, offset: o });
                }
            }
        }
    }
    Ok((luma_denom, chroma_denom, weights))
}

impl ParsedSlice {
    pub fn parse(
        nal: NalSlice<'_>,
        sps: &AvdH264Sps,
        pps: &AvdH264Pps,
    ) -> Result<Self, AvdError> {
        let is_idr = nal.nal_unit_type == 5;
        let mut br = RawNalBitReader::new(nal.raw)?;
        let first_mb_in_slice = br.read_ue()?;
        let raw_slice_type = br.read_ue()? % 5;
        let slice_type = match raw_slice_type {
            0 => AvdH264SliceType::P,
            1 => AvdH264SliceType::B,
            2 => AvdH264SliceType::I,
            _ => return Err(AvdError::UnsupportedCodec), // SP/SI unsupported
        };
        let pps_id = br.read_ue()?;
        if pps_id != u32::from(pps.pps_id) {
            return Err(AvdError::BitstreamError);
        }
        if sps.separate_colour_plane_flag {
            let _colour_plane_id = br.read_bits(2)?;
        }
        let frame_num = br.read_bits(sps.log2_max_frame_num_minus4 + 4)?;
        let mut field_pic_flag = false;
        if !sps.frame_mbs_only_flag {
            field_pic_flag = br.read_flag()?;
            if field_pic_flag {
                let _bottom_field_flag = br.read_flag()?;
                return Err(AvdError::UnsupportedCodec); // Interlaced field pictures unsupported
            }
        }
        let idr_pic_id = if is_idr { br.read_ue()? } else { 0 };
        let mut pic_order_cnt_lsb = 0u32;
        let mut delta_pic_order_cnt_bottom = 0i32;
        let mut delta_pic_order_cnt = [0i32; 2];
        if sps.pic_order_cnt_type == 0 {
            pic_order_cnt_lsb = br.read_bits(sps.log2_max_pic_order_cnt_lsb_minus4 + 4)?;
            if pps.bottom_field_pic_order_in_frame_present_flag && !field_pic_flag {
                delta_pic_order_cnt_bottom = br.read_se()?;
            }
        } else if sps.pic_order_cnt_type == 1 && !sps.delta_pic_order_always_zero_flag {
            delta_pic_order_cnt[0] = br.read_se()?;
            if pps.bottom_field_pic_order_in_frame_present_flag && !field_pic_flag {
                delta_pic_order_cnt[1] = br.read_se()?;
            }
        }
        let redundant_pic_cnt = if pps.redundant_pic_cnt_present_flag {
            br.read_ue()?
        } else {
            0
        };

        let direct_spatial_mv_pred_flag = if slice_type == AvdH264SliceType::B {
            br.read_flag()?
        } else {
            true
        };

        let mut num_ref_idx_l0_active = pps.num_ref_idx_l0_default_active_minus1 + 1;
        let mut num_ref_idx_l1_active = pps.num_ref_idx_l1_default_active_minus1 + 1;
        if matches!(slice_type, AvdH264SliceType::P | AvdH264SliceType::B)
            && br.read_flag()?
        {
            num_ref_idx_l0_active = (br.read_ue()? as u8).saturating_add(1).min(16);
            if slice_type == AvdH264SliceType::B {
                num_ref_idx_l1_active = (br.read_ue()? as u8).saturating_add(1).min(16);
            }
        }

        let mut ref_mod_l0 = Vec::new();
        let mut ref_mod_l1 = Vec::new();
        if matches!(slice_type, AvdH264SliceType::P | AvdH264SliceType::B) {
            parse_ref_list_mod(&mut br, &mut ref_mod_l0)?;
            if slice_type == AvdH264SliceType::B {
                parse_ref_list_mod(&mut br, &mut ref_mod_l1)?;
            }
        }

        let wp_mode = match slice_type {
            AvdH264SliceType::P => u8::from(pps.weighted_pred_flag),
            AvdH264SliceType::B => pps.weighted_bipred_idc,
            AvdH264SliceType::I => 0,
        };
        let mut luma_log2_weight_denom = 0u8;
        let mut chroma_log2_weight_denom = 0u8;
        let mut weights = Vec::new();
        if (slice_type == AvdH264SliceType::P && pps.weighted_pred_flag)
            || (slice_type == AvdH264SliceType::B && pps.weighted_bipred_idc == 1)
        {
            let chroma_arr = if sps.separate_colour_plane_flag { 0 } else { sps.chroma_format_idc };
            let (ld, cd, w) = parse_pred_weight_table(
                &mut br,
                slice_type,
                chroma_arr,
                num_ref_idx_l0_active,
                num_ref_idx_l1_active,
            )?;
            luma_log2_weight_denom = ld;
            chroma_log2_weight_denom = cd;
            weights = w;
        }

        let mut no_output_of_prior_pics_flag = false;
        let mut long_term_reference_flag = false;
        let mut adaptive_ref_pic_marking_mode_flag = false;
        let mut mmco = Vec::new();
        if nal.nal_ref_idc != 0 {
            if is_idr {
                no_output_of_prior_pics_flag = br.read_flag()?;
                long_term_reference_flag = br.read_flag()?;
            } else {
                adaptive_ref_pic_marking_mode_flag = br.read_flag()?;
                if adaptive_ref_pic_marking_mode_flag {
                    for _ in 0..32 {
                        let op = br.read_ue()?;
                        match op {
                            0 => break,
                            1 => mmco.push(MmcoOp::UnmarkShortTerm {
                                diff_pic_num_minus1: br.read_ue()?,
                            }),
                            2 => mmco.push(MmcoOp::UnmarkLongTerm {
                                long_term_pic_num: br.read_ue()?,
                            }),
                            3 => {
                                let diff_pic_num_minus1 = br.read_ue()?;
                                let long_term_frame_idx = br.read_ue()?;
                                mmco.push(MmcoOp::AssignShortToLong {
                                    diff_pic_num_minus1,
                                    long_term_frame_idx,
                                });
                            }
                            4 => mmco.push(MmcoOp::SetMaxLongTermIdx {
                                max_long_term_frame_idx_plus1: br.read_ue()?,
                            }),
                            5 => mmco.push(MmcoOp::ResetAllRefs),
                            6 => mmco.push(MmcoOp::MarkCurrentAsLongTerm {
                                long_term_frame_idx: br.read_ue()?,
                            }),
                            _ => return Err(AvdError::BitstreamError),
                        }
                    }
                }
            }
        }

        let cabac_init_idc =
            if pps.entropy_coding_mode_flag && slice_type != AvdH264SliceType::I {
                (br.read_ue()? as u8).min(2)
            } else {
                0
            };
        let slice_qp_delta = br.read_se()?;
        let slice_qp = 26 + i32::from(pps.pic_init_qp_minus26) + slice_qp_delta;

        let mut dbf_idc = 0u8;
        let mut alpha_c0_div2 = 0i8;
        let mut beta_div2 = 0i8;
        if pps.deblocking_filter_control_present_flag {
            dbf_idc = (br.read_ue()? as u8).min(2);
            if dbf_idc != 1 {
                alpha_c0_div2 = br.read_se()?.clamp(-6, 6) as i8;
                beta_div2 = br.read_se()?.clamp(-6, 6) as i8;
            }
        }

        let (payload_offset, cavlc_bit_offset, skip_boundary_epb) =
            br.slice_payload_location(pps.entropy_coding_mode_flag)?;
        let payload_len = nal.raw.len() - payload_offset - usize::from(skip_boundary_epb);

        Ok(Self {
            nal_ref_idc: nal.nal_ref_idc,
            is_idr,
            first_mb_in_slice,
            slice_type,
            pps_id: pps.pps_id,
            frame_num,
            idr_pic_id,
            pic_order_cnt_lsb,
            delta_pic_order_cnt_bottom,
            delta_pic_order_cnt,
            redundant_pic_cnt,
            direct_spatial_mv_pred_flag,
            num_ref_idx_l0_active,
            num_ref_idx_l1_active,
            ref_mod_l0,
            ref_mod_l1,
            wp_mode,
            luma_log2_weight_denom,
            chroma_log2_weight_denom,
            weights,
            no_output_of_prior_pics_flag,
            long_term_reference_flag,
            adaptive_ref_pic_marking_mode_flag,
            mmco,
            cabac_init_idc,
            slice_qp,
            dbf_idc,
            alpha_c0_div2,
            beta_div2,
            payload_offset,
            payload_len,
            cavlc_bit_offset,
            skip_boundary_epb,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct DpbEntry {
    in_use: bool,
    is_long_term: bool,
    frame_num: u32,
    long_term_frame_idx: u32,
    poc: i32,
    decode_seq: u64,
    /// The slot's colocated-MV store holds this picture's own motion (P, B) or was cleared for it.
    motion_ready: bool,
}

impl DpbEntry {
    const EMPTY: Self = Self {
        in_use: false,
        is_long_term: false,
        frame_num: 0,
        long_term_frame_idx: 0,
        poc: 0,
        decode_seq: 0,
        motion_ready: false,
    };
}

/// Complete session-scoped H.264 parser & 16-slot DPB manager that converts Annex-B access units
/// into ready-to-submit [`AvdH264PicParams`] + flat slice VCL payload buffer (`SID 0`).
pub struct AvdH264Parser {
    sps: Vec<Option<AvdH264Sps>>,
    /// The PPSs as they came last, for the next IDR.
    pps: Vec<Option<AvdH264Pps>>,
    /// The PPSs of the running coded video sequence. One for an SPS that waits for its IDR leaves the one
    /// of its ID here.
    active_pps: Vec<Option<AvdH264Pps>>,
    /// The SPS the running coded video sequence was started with. Another of its ID that comes before
    /// the next IDR is for that one (§7.4.1.2.1).
    active_sps: Option<Box<AvdH264Sps>>,
    dpb_slot_count: usize,
    dpb: [DpbEntry; 17],
    max_long_term_frame_idx: Option<u32>,
    // POC tracking state (ITU-T H.264 §8.2.1).
    prev_poc_msb: i32,
    prev_poc_lsb: u32,
    prev_frame_num: u32,
    prev_frame_num_offset: i32,
    prev_has_mmco5: bool,
    decode_seq: u64,
    /// The DPB holds no decoded references, so only an IDR can start decoding.
    awaiting_idr: bool,
    /// Bumped by every [`AvdH264Parser::reset_dpb`] so a picture prepared before it never commits.
    generation: u64,
}

/// Reference marking that [`AvdH264Parser::commit_picture`] applies once the picture has decoded.
#[derive(Clone, Debug)]
struct PendingDpbMarking {
    generation: u64,
    first_slice: ParsedSlice,
    max_num_ref_frames: u8,
    max_frame_num: u32,
    /// The picture's own motion goes to its slot's colocated-MV store (P and B pictures).
    writes_motion: bool,
}

/// Prepared hardware picture ready to copy `bitstream_buf` to `SID 0` and call `build_h264_cmdbuf`.
#[derive(Clone, Debug)]
pub struct PreparedH264Picture {
    pub cur_dpb_slot: usize,
    pub poc: i32,
    pub is_idr: bool,
    pub is_ref: bool,
    /// Every picture before this one also comes out before it: an IDR, or a picture that resets the
    /// references (C.4.4).
    pub starts_order: bool,
    /// Its place among the pictures since the last that started the order: `poc`, or 0 for that one.
    pub output_poc: i32,
    /// Pictures before this one that have not come out by now never do: an IDR with
    /// `no_output_of_prior_pics_flag`.
    pub drops_waiting: bool,
    /// [`AvdH264Sps::reorder_depth`] of the picture's SPS.
    pub reorder_depth: usize,
    pub display_width: u32,
    pub display_height: u32,
    pub crop_left_px: u32,
    pub crop_top_px: u32,
    pub full_range: bool,
    pub matrix_coefficients: u8,
    pub pic_params: AvdH264PicParams,
    /// DPB slots of colocated pictures (`RefPicList1[0]` of a B slice) that are intra and so stored no
    /// motion: their stores still hold an older picture's. The caller zeroes them before submitting.
    pub clear_coloc_slots: Vec<usize>,
    marking: PendingDpbMarking,
}

/// `SID 0` buffer addresses handed to [`AvdH264Parser::prepare_access_unit`].
#[derive(Clone, Copy, Debug)]
pub struct AvdSessionAddresses<'a> {
    pub fifo_slot: u8,
    pub scratch_pipe0: u64,
    pub scratch_a: u64,
    pub scratch_b: u64,
    pub scratch_c: u64,
    pub scratch_d: u64,
    pub coloc_a: u64,
    pub dpb_slots: &'a [AvdDpbSlotDvas],
    pub out_y: u64,
    pub out_y_stride: u32,
    pub out_uv: u64,
    pub out_uv_stride: u32,
    pub bitstream_dva: u64,
}

impl AvdH264Parser {
    pub fn new(dpb_slot_count: usize) -> Self {
        Self {
            sps: vec![None; 32],
            pps: vec![None; 256],
            active_pps: vec![None; 256],
            active_sps: None,
            dpb_slot_count: dpb_slot_count.clamp(2, 17),
            dpb: [DpbEntry::EMPTY; 17],
            max_long_term_frame_idx: None,
            prev_poc_msb: 0,
            prev_poc_lsb: 0,
            prev_frame_num: 0,
            prev_frame_num_offset: 0,
            prev_has_mmco5: false,
            decode_seq: 0,
            awaiting_idr: true,
            generation: 0,
        }
    }

    /// Resizes the DPB for freshly allocated slot memory, which holds no references yet.
    pub fn set_dpb_slot_count(&mut self, count: usize) {
        self.dpb_slot_count = count.clamp(2, 17);
        self.reset_dpb();
    }

    /// Forgets every reference picture (fault recovery, new DPB memory, or a lost reference) and
    /// skips non-IDR pictures until the next IDR restarts the reference chain.
    pub fn reset_dpb(&mut self) {
        self.dpb = [DpbEntry::EMPTY; 17];
        self.max_long_term_frame_idx = None;
        self.prev_poc_msb = 0;
        self.prev_poc_lsb = 0;
        self.prev_frame_num = 0;
        self.prev_frame_num_offset = 0;
        self.prev_has_mmco5 = false;
        self.awaiting_idr = true;
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// Enters a decoded picture into the DPB (H.264 §8.2.5 reference marking). Call it only once
    /// the hardware has decoded `pic`; a picture prepared before the last `reset_dpb` is ignored.
    pub fn commit_picture(&mut self, pic: &PreparedH264Picture) {
        let m = &pic.marking;
        if m.generation != self.generation {
            return;
        }
        // The decode overwrote the recon slot, which may have been an occupied victim
        // (`alloc_dpb_slot`); an IDR's marking then empties the whole DPB.
        self.dpb[pic.cur_dpb_slot] = DpbEntry::EMPTY;
        self.commit_dpb_marking(m.max_num_ref_frames, m.max_frame_num, &m.first_slice, pic.cur_dpb_slot, pic.poc);
        self.dpb[pic.cur_dpb_slot].motion_ready = m.writes_motion;
        if m.first_slice.is_idr {
            self.awaiting_idr = false;
        }
    }

    pub fn active_sps(&self) -> Option<&AvdH264Sps> {
        self.active_sps.as_deref()
    }

    /// Keeps a PPS for the next IDR, and for the running sequence if it is of its SPS.
    fn store_pps(&mut self, pps: AvdH264Pps) {
        let id = usize::from(pps.pps_id);
        if self.active_sps.is_some() && self.sps[usize::from(pps.sps_id)].as_ref() == self.active_sps.as_deref() {
            self.active_pps[id] = Some(pps.clone());
        }
        self.pps[id] = Some(pps);
    }

    /// The parameter sets of a coded slice. An IDR's become the active ones; until there has been an
    /// IDR, any slice's do. Another slice that names an SPS other than the active one is an error.
    fn slice_parameter_sets(&mut self, nal: &NalSlice<'_>) -> Result<(&AvdH264Sps, &AvdH264Pps), AvdError> {
        let id = usize::from(peek_raw_slice_pps_id(nal.raw)?);
        if nal.nal_unit_type == 5 || self.awaiting_idr {
            let pps = self.pps[id].as_ref().ok_or(AvdError::BitstreamError)?;
            let sps = self.sps[usize::from(pps.sps_id)].as_ref().ok_or(AvdError::BitstreamError)?;
            if self.active_sps.as_deref() != Some(sps) {
                self.active_sps = Some(Box::new(sps.clone()));
            }
            self.active_pps.clone_from(&self.pps);
        }
        let sps = self.active_sps.as_deref().ok_or(AvdError::BitstreamError)?;
        let pps = self.active_pps[id].as_ref().filter(|pps| pps.sps_id == sps.sps_id).ok_or(AvdError::BitstreamError)?;
        Ok((sps, pps))
    }

    /// Parses SPS/PPS NALs in an Annex-B access unit without requiring DMA addresses yet.
    /// Returns the SPS of the unit's picture, so callers can lazily allocate resolution-matched `SID 0`
    /// buffers. Parameter sets without a picture change nothing that is in use, and give `None`.
    pub fn ingest_parameter_sets(&mut self, annex_b_au: &[u8]) -> Result<Option<&AvdH264Sps>, AvdError> {
        for nal in split_annex_b_nals(annex_b_au) {
            match nal.nal_unit_type {
                7 => {
                    let s = AvdH264Sps::parse(nal.raw)?;
                    if !s.is_supported_direct_8bit_420() {
                        return Err(AvdError::UnsupportedCodec);
                    }
                    let id = s.sps_id;
                    self.sps[usize::from(id)] = Some(s);
                }
                8 => {
                    let p = AvdH264Pps::parse(nal.raw, &self.sps)?;
                    self.store_pps(p);
                }
                // A unit can carry the parameter sets of other renditions, or switch to one whose sets
                // came before.
                1 | 5 => return Ok(Some(self.slice_parameter_sets(&nal)?.0)),
                _ => {}
            }
        }
        Ok(None)
    }

    fn compute_poc(&mut self, sps: &AvdH264Sps, s: &ParsedSlice) -> i32 {
        let max_frame_num = 1u32 << (sps.log2_max_frame_num_minus4 + 4);
        match sps.pic_order_cnt_type {
            0 => {
                let max_lsb = 1i32 << (sps.log2_max_pic_order_cnt_lsb_minus4 + 4);
                let lsb = s.pic_order_cnt_lsb as i32;
                let (prev_msb, prev_lsb) = if s.is_idr {
                    (0, 0)
                } else if self.prev_has_mmco5 {
                    (0, 0)
                } else {
                    (self.prev_poc_msb, self.prev_poc_lsb as i32)
                };
                let msb = if lsb < prev_lsb && (prev_lsb - lsb) >= (max_lsb / 2) {
                    prev_msb + max_lsb
                } else if lsb > prev_lsb && (lsb - prev_lsb) > (max_lsb / 2) {
                    prev_msb - max_lsb
                } else {
                    prev_msb
                };
                let poc = msb + lsb;
                if s.nal_ref_idc != 0 {
                    self.prev_poc_msb = msb;
                    self.prev_poc_lsb = s.pic_order_cnt_lsb;
                }
                poc
            }
            1 => {
                let prev_offset = if s.is_idr || self.prev_has_mmco5 {
                    0
                } else {
                    self.prev_frame_num_offset
                };
                let frame_num_offset = if s.is_idr {
                    0
                } else if self.prev_frame_num > s.frame_num {
                    prev_offset + max_frame_num as i32
                } else {
                    prev_offset
                };
                let cycle_len = sps.offset_for_ref_frame.len() as i32;
                let mut abs_frame_num = if cycle_len != 0 {
                    frame_num_offset + s.frame_num as i32
                } else {
                    0
                };
                if s.nal_ref_idc == 0 && abs_frame_num > 0 {
                    abs_frame_num -= 1;
                }
                let expected = if abs_frame_num > 0 && cycle_len > 0 {
                    let per_cycle: i32 = sps.offset_for_ref_frame.iter().copied().sum();
                    let cycles = (abs_frame_num - 1) / cycle_len;
                    let rem = ((abs_frame_num - 1) % cycle_len) as usize;
                    let rem_sum: i32 = sps.offset_for_ref_frame[..=rem].iter().copied().sum();
                    cycles * per_cycle + rem_sum
                } else {
                    0
                };
                let expected = if s.nal_ref_idc == 0 {
                    expected + sps.offset_for_non_ref_pic
                } else {
                    expected
                };
                self.prev_frame_num = s.frame_num;
                self.prev_frame_num_offset = frame_num_offset;
                expected + s.delta_pic_order_cnt[0]
            }
            _ => {
                let prev_offset = if s.is_idr || self.prev_has_mmco5 {
                    0
                } else {
                    self.prev_frame_num_offset
                };
                let frame_num_offset = if s.is_idr {
                    0
                } else if self.prev_frame_num > s.frame_num {
                    prev_offset + max_frame_num as i32
                } else {
                    prev_offset
                };
                let poc = if s.is_idr {
                    0
                } else if s.nal_ref_idc == 0 {
                    2 * (frame_num_offset + s.frame_num as i32) - 1
                } else {
                    2 * (frame_num_offset + s.frame_num as i32)
                };
                self.prev_frame_num = s.frame_num;
                self.prev_frame_num_offset = frame_num_offset;
                poc
            }
        }
    }

    fn pic_num_of(&self, slot: usize, cur_frame_num: u32, max_frame_num: u32) -> i32 {
        let fn_ref = self.dpb[slot].frame_num;
        if fn_ref > cur_frame_num {
            fn_ref as i32 - max_frame_num as i32
        } else {
            fn_ref as i32
        }
    }

    fn build_ref_lists(
        &self,
        sps: &AvdH264Sps,
        s: &ParsedSlice,
        cur_poc: i32,
        slot_to_ref_idx: &[Option<u8>; 17],
    ) -> (Vec<u8>, Vec<u8>, bool) {
        let max_frame_num = 1u32 << (sps.log2_max_frame_num_minus4 + 4);
        let mut short_slots: Vec<usize> = Vec::new();
        let mut long_slots: Vec<usize> = Vec::new();
        for slot in 0..self.dpb_slot_count {
            if self.dpb[slot].in_use && slot_to_ref_idx[slot].is_some() {
                if self.dpb[slot].is_long_term {
                    long_slots.push(slot);
                } else {
                    short_slots.push(slot);
                }
            }
        }
        long_slots.sort_unstable_by_key(|&sl| self.dpb[sl].long_term_frame_idx);

        let mut list0_slots: Vec<usize> = Vec::new();
        let mut list1_slots: Vec<usize> = Vec::new();

        match s.slice_type {
            AvdH264SliceType::P => {
                short_slots.sort_unstable_by(|&a, &b| {
                    let pa = self.pic_num_of(a, s.frame_num, max_frame_num);
                    let pb = self.pic_num_of(b, s.frame_num, max_frame_num);
                    pb.cmp(&pa)
                });
                list0_slots.extend_from_slice(&short_slots);
                list0_slots.extend_from_slice(&long_slots);
            }
            AvdH264SliceType::B => {
                let mut past: Vec<usize> = short_slots
                    .iter()
                    .copied()
                    .filter(|&sl| self.dpb[sl].poc < cur_poc)
                    .collect();
                let mut future: Vec<usize> = short_slots
                    .iter()
                    .copied()
                    .filter(|&sl| self.dpb[sl].poc >= cur_poc)
                    .collect();
                past.sort_unstable_by(|&a, &b| self.dpb[b].poc.cmp(&self.dpb[a].poc));
                future.sort_unstable_by(|&a, &b| self.dpb[a].poc.cmp(&self.dpb[b].poc));

                list0_slots.extend_from_slice(&past);
                list0_slots.extend_from_slice(&future);
                list0_slots.extend_from_slice(&long_slots);

                list1_slots.extend_from_slice(&future);
                list1_slots.extend_from_slice(&past);
                list1_slots.extend_from_slice(&long_slots);

                if list1_slots.len() > 1 && list1_slots == list0_slots {
                    list1_slots.swap(0, 1);
                }
            }
            AvdH264SliceType::I => return (Vec::new(), Vec::new(), false),
        }

        // §8.2.4.3: each operation inserts its picture at `ref_idx_l` and drops the picture's later
        // entry only, so a picture named twice (weighted prediction does) keeps both entries.
        let apply_mod = |list: &mut Vec<usize>, ops: &[RefListModOp], active: usize| {
            let mut pic_num_pred = s.frame_num as i32;
            let mut ref_idx_l = 0usize;
            for &op in ops {
                let target_slot = match op.idc {
                    0 | 1 => {
                        let diff = (op.value as i32) + 1;
                        let mut pn = if op.idc == 0 {
                            pic_num_pred - diff
                        } else {
                            pic_num_pred + diff
                        };
                        let mfn = max_frame_num as i32;
                        if pn < 0 {
                            pn += mfn;
                        } else if pn >= mfn {
                            pn -= mfn;
                        }
                        pic_num_pred = pn;
                        let target_fn = (pn.rem_euclid(mfn)) as u32;
                        (0..self.dpb_slot_count).find(|&sl| {
                            self.dpb[sl].in_use
                                && !self.dpb[sl].is_long_term
                                && self.dpb[sl].frame_num == target_fn
                        })
                    }
                    2 => (0..self.dpb_slot_count).find(|&sl| {
                        self.dpb[sl].in_use
                            && self.dpb[sl].is_long_term
                            && self.dpb[sl].long_term_frame_idx == op.value
                    }),
                    _ => None,
                };
                if let Some(sl) = target_slot {
                    let ins = ref_idx_l.min(list.len());
                    if let Some(pos) = list[ins..].iter().position(|&x| x == sl) {
                        list.remove(ins + pos);
                    }
                    list.insert(ins, sl);
                    ref_idx_l += 1;
                }
            }
            if active > 0 {
                if list.len() > active {
                    list.truncate(active);
                } else if !list.is_empty() {
                    while list.len() < active {
                        list.push(list[0]);
                    }
                }
            }
        };

        apply_mod(&mut list0_slots, &s.ref_mod_l0, usize::from(s.num_ref_idx_l0_active));
        if s.slice_type == AvdH264SliceType::B {
            apply_mod(&mut list1_slots, &s.ref_mod_l1, usize::from(s.num_ref_idx_l1_active));
        }

        let b_l1_0_lt = list1_slots
            .first()
            .is_some_and(|&sl| self.dpb[sl].is_long_term);
        let l0 = list0_slots
            .iter()
            .filter_map(|&sl| slot_to_ref_idx[sl])
            .collect();
        let l1 = list1_slots
            .iter()
            .filter_map(|&sl| slot_to_ref_idx[sl])
            .collect();
        (l0, l1, b_l1_0_lt)
    }

    /// Picks the recon slot for the next picture without changing the DPB: slot `0` for an IDR
    /// (which empties the DPB on commit), else a free slot, else the oldest short-term (or oldest
    /// overall) victim, which the picture's references then exclude.
    fn alloc_dpb_slot(&self, is_idr: bool) -> usize {
        if is_idr {
            return 0;
        }
        if let Some(slot) = (0..self.dpb_slot_count).find(|&i| !self.dpb[i].in_use) {
            return slot;
        }
        let oldest_st = (0..self.dpb_slot_count)
            .filter(|&i| !self.dpb[i].is_long_term)
            .min_by_key(|&i| self.dpb[i].decode_seq);
        oldest_st
            .or_else(|| (0..self.dpb_slot_count).min_by_key(|&i| self.dpb[i].decode_seq))
            .unwrap_or(0)
    }

    fn commit_dpb_marking(
        &mut self,
        max_num_ref_frames: u8,
        max_frame_num: u32,
        first_slice: &ParsedSlice,
        cur_slot: usize,
        cur_poc: i32,
    ) {
        self.decode_seq = self.decode_seq.wrapping_add(1);
        let mut has_mmco5 = false;

        if first_slice.nal_ref_idc == 0 {
            self.prev_has_mmco5 = false;
            return;
        }

        if first_slice.is_idr {
            self.dpb = [DpbEntry::EMPTY; 17];
            self.max_long_term_frame_idx = if first_slice.long_term_reference_flag {
                Some(0)
            } else {
                None
            };
            self.dpb[cur_slot] = DpbEntry {
                in_use: true,
                is_long_term: first_slice.long_term_reference_flag,
                frame_num: first_slice.frame_num,
                long_term_frame_idx: 0,
                poc: cur_poc,
                decode_seq: self.decode_seq,
                motion_ready: false,
            };
            self.prev_has_mmco5 = false;
            return;
        }

        let mut marked_cur_long = false;
        if first_slice.adaptive_ref_pic_marking_mode_flag {
            for &op in &first_slice.mmco {
                match op {
                    MmcoOp::UnmarkShortTerm { diff_pic_num_minus1 } => {
                        let pn = (first_slice.frame_num as i32) - (diff_pic_num_minus1 as i32) - 1;
                        let target_fn = pn.rem_euclid(max_frame_num as i32) as u32;
                        for sl in 0..self.dpb_slot_count {
                            if self.dpb[sl].in_use
                                && !self.dpb[sl].is_long_term
                                && self.dpb[sl].frame_num == target_fn
                            {
                                self.dpb[sl] = DpbEntry::EMPTY;
                            }
                        }
                    }
                    MmcoOp::UnmarkLongTerm { long_term_pic_num } => {
                        for sl in 0..self.dpb_slot_count {
                            if self.dpb[sl].in_use
                                && self.dpb[sl].is_long_term
                                && self.dpb[sl].long_term_frame_idx == long_term_pic_num
                            {
                                self.dpb[sl] = DpbEntry::EMPTY;
                            }
                        }
                    }
                    MmcoOp::AssignShortToLong {
                        diff_pic_num_minus1,
                        long_term_frame_idx,
                    } => {
                        let pn = (first_slice.frame_num as i32) - (diff_pic_num_minus1 as i32) - 1;
                        let target_fn = pn.rem_euclid(max_frame_num as i32) as u32;
                        for sl in 0..self.dpb_slot_count {
                            if self.dpb[sl].in_use
                                && self.dpb[sl].is_long_term
                                && self.dpb[sl].long_term_frame_idx == long_term_frame_idx
                            {
                                self.dpb[sl] = DpbEntry::EMPTY;
                            }
                        }
                        for sl in 0..self.dpb_slot_count {
                            if self.dpb[sl].in_use
                                && !self.dpb[sl].is_long_term
                                && self.dpb[sl].frame_num == target_fn
                            {
                                self.dpb[sl].is_long_term = true;
                                self.dpb[sl].long_term_frame_idx = long_term_frame_idx;
                            }
                        }
                    }
                    MmcoOp::SetMaxLongTermIdx {
                        max_long_term_frame_idx_plus1,
                    } => {
                        if max_long_term_frame_idx_plus1 == 0 {
                            self.max_long_term_frame_idx = None;
                            for sl in 0..self.dpb_slot_count {
                                if self.dpb[sl].in_use && self.dpb[sl].is_long_term {
                                    self.dpb[sl] = DpbEntry::EMPTY;
                                }
                            }
                        } else {
                            let max_lt = max_long_term_frame_idx_plus1 - 1;
                            self.max_long_term_frame_idx = Some(max_lt);
                            for sl in 0..self.dpb_slot_count {
                                if self.dpb[sl].in_use
                                    && self.dpb[sl].is_long_term
                                    && self.dpb[sl].long_term_frame_idx > max_lt
                                {
                                    self.dpb[sl] = DpbEntry::EMPTY;
                                }
                            }
                        }
                    }
                    MmcoOp::ResetAllRefs => {
                        has_mmco5 = true;
                        self.dpb = [DpbEntry::EMPTY; 17];
                        self.max_long_term_frame_idx = None;
                    }
                    MmcoOp::MarkCurrentAsLongTerm {
                        long_term_frame_idx,
                    } => {
                        for sl in 0..self.dpb_slot_count {
                            if self.dpb[sl].in_use
                                && self.dpb[sl].is_long_term
                                && self.dpb[sl].long_term_frame_idx == long_term_frame_idx
                            {
                                self.dpb[sl] = DpbEntry::EMPTY;
                            }
                        }
                        self.dpb[cur_slot] = DpbEntry {
                            in_use: true,
                            is_long_term: true,
                            frame_num: if has_mmco5 { 0 } else { first_slice.frame_num },
                            long_term_frame_idx,
                            poc: if has_mmco5 { 0 } else { cur_poc },
                            decode_seq: self.decode_seq,
                            motion_ready: false,
                        };
                        marked_cur_long = true;
                    }
                }
            }
        } else {
            // Sliding-window DPB eviction: keep total active refs < max_num_ref_frames.
            let max_refs = usize::from(max_num_ref_frames.max(1)).min(self.dpb_slot_count - 1);
            loop {
                let active = (0..self.dpb_slot_count).filter(|&i| self.dpb[i].in_use).count();
                if active < max_refs {
                    break;
                }
                let oldest = (0..self.dpb_slot_count)
                    .filter(|&i| self.dpb[i].in_use && !self.dpb[i].is_long_term)
                    .min_by_key(|&i| self.dpb[i].decode_seq);
                if let Some(victim) = oldest {
                    self.dpb[victim] = DpbEntry::EMPTY;
                } else {
                    break;
                }
            }
        }

        if !marked_cur_long {
            self.dpb[cur_slot] = DpbEntry {
                in_use: true,
                is_long_term: false,
                frame_num: if has_mmco5 { 0 } else { first_slice.frame_num },
                long_term_frame_idx: 0,
                poc: if has_mmco5 { 0 } else { cur_poc },
                decode_seq: self.decode_seq,
                motion_ready: false,
            };
        }
        self.prev_has_mmco5 = has_mmco5;
        if has_mmco5 {
            // §8.2.1.1: the next pictures count from this one's POC 0, also past a non-reference one.
            (self.prev_poc_msb, self.prev_poc_lsb) = (0, 0);
            self.prev_frame_num = 0;
        }
    }

    /// Parses one Annex-B access unit, packs raw VCL slice payloads into `bitstream_out` (to be
    /// written to `addrs.bitstream_dva`), and builds [`AvdH264PicParams`]. The DPB changes only
    /// when the caller commits the decoded picture ([`Self::commit_picture`]).
    ///
    /// Returns `Ok(None)` if the access unit contains only non-VCL NALs (e.g. standalone SPS/PPS/SEI)
    /// or is a non-IDR picture while the parser awaits an IDR.
    pub fn prepare_access_unit(
        &mut self,
        annex_b_au: &[u8],
        addrs: &AvdSessionAddresses<'_>,
        bitstream_out: &mut Vec<u8>,
    ) -> Result<Option<PreparedH264Picture>, AvdError> {
        bitstream_out.clear();
        let nals = split_annex_b_nals(annex_b_au);
        let mut parsed_slices: Vec<(NalSlice<'_>, ParsedSlice)> = Vec::new();
        let mut pic_pps_id = None;

        for nal in nals {
            match nal.nal_unit_type {
                7 => {
                    let s = AvdH264Sps::parse(nal.raw)?;
                    if !s.is_supported_direct_8bit_420() {
                        return Err(AvdError::UnsupportedCodec);
                    }
                    let id = s.sps_id;
                    self.sps[usize::from(id)] = Some(s);
                }
                8 => {
                    let p = AvdH264Pps::parse(nal.raw, &self.sps)?;
                    self.store_pps(p);
                }
                1 | 5 => {
                    let (sps, pps) = self.slice_parameter_sets(&nal)?;
                    let s = ParsedSlice::parse(nal, sps, pps)?;
                    if s.redundant_pic_cnt != 0 {
                        continue;
                    }
                    pic_pps_id = Some(pps.pps_id);
                    parsed_slices.push((nal, s));
                }
                _ => {}
            }
        }

        let Some(pps_id) = pic_pps_id else {
            return Ok(None);
        };
        if self.awaiting_idr && !parsed_slices[0].1.is_idr {
            return Ok(None);
        }
        if addrs.dpb_slots.len() < self.dpb_slot_count {
            return Err(AvdError::InvalidDpbSlot);
        }

        let sps = self.active_sps.as_deref().cloned().ok_or(AvdError::BitstreamError)?;
        let pps = self.active_pps[usize::from(pps_id)].clone().ok_or(AvdError::BitstreamError)?;
        let first_slice = parsed_slices[0].1.clone();
        let cur_poc = self.compute_poc(&sps, &first_slice);
        let cur_slot = self.alloc_dpb_slot(first_slice.is_idr);

        // Gather active reference DPB entries for non-IDR pictures that have non-I slices.
        let needs_refs = !first_slice.is_idr
            && parsed_slices
                .iter()
                .any(|(_, s)| s.slice_type != AvdH264SliceType::I);
        let mut refs: Vec<AvdH264RefEntry> = Vec::new();
        let mut slot_to_ref_idx: [Option<u8>; 17] = [None; 17];
        if needs_refs {
            for sl in 0..self.dpb_slot_count {
                if sl != cur_slot && self.dpb[sl].in_use && refs.len() < 16 {
                    let ref_idx = refs.len() as u8;
                    slot_to_ref_idx[sl] = Some(ref_idx);
                    refs.push(AvdH264RefEntry {
                        dvas: addrs.dpb_slots[sl],
                        poc_diff: cur_poc.saturating_sub(self.dpb[sl].poc),
                        is_long_term: self.dpb[sl].is_long_term,
                    });
                }
            }
            if refs.is_empty() {
                return Err(AvdError::InvalidDpbSlot);
            }
        }

        // Pack VCL slice payloads into contiguous `bitstream_out` and assemble `AvdH264SliceParams`.
        let mut hw_slices: Vec<AvdH264SliceParams> = Vec::with_capacity(parsed_slices.len());
        for (nal, s) in &parsed_slices {
            let (off_in_buf, len_in_buf) = append_slice_payload_for_hw(
                nal.raw,
                s.payload_offset,
                s.skip_boundary_epb,
                bitstream_out,
            )?;
            let (ref_list_l0, ref_list_l1, b_l1_0_lt) = if needs_refs && s.slice_type != AvdH264SliceType::I {
                self.build_ref_lists(&sps, s, cur_poc, &slot_to_ref_idx)
            } else {
                (Vec::new(), Vec::new(), false)
            };
            let temporal_direct =
                s.slice_type == AvdH264SliceType::B && !s.direct_spatial_mv_pred_flag;
            hw_slices.push(AvdH264SliceParams {
                slice_type: s.slice_type,
                bs_dva: addrs.bitstream_dva + off_in_buf as u64,
                bs_len: len_in_buf as u32,
                cavlc_bit_offset: s.cavlc_bit_offset,
                first_mb_in_slice: s.first_mb_in_slice,
                slice_qp: s.slice_qp,
                dbf_idc: s.dbf_idc,
                alpha_c0_div2: s.alpha_c0_div2,
                beta_div2: s.beta_div2,
                cabac_init_idc: s.cabac_init_idc,
                temporal_direct,
                b_l1_0_lt,
                ref_list_l0,
                ref_list_l1,
                wp_mode: s.wp_mode,
                luma_log2_weight_denom: s.luma_log2_weight_denom,
                chroma_log2_weight_denom: s.chroma_log2_weight_denom,
                weights: s.weights.clone(),
            });
        }

        // Every inter picture leaves its motion in its own slot's store; the direct modes of a B slice
        // read the store of its `RefPicList1[0]` (H.264 §8.4.1.2.1).
        let mut clear_coloc_slots = Vec::new();
        for s in hw_slices.iter().filter(|s| s.slice_type == AvdH264SliceType::B) {
            let Some(&idx) = s.ref_list_l1.first() else { continue };
            let Some(sl) = slot_to_ref_idx.iter().position(|&r| r == Some(idx)) else { continue };
            if !core::mem::replace(&mut self.dpb[sl].motion_ready, true) {
                clear_coloc_slots.push(sl);
            }
        }

        let scaling = pps
            .scaling
            .as_deref()
            .or(sps.scaling.as_deref())
            .cloned()
            .unwrap_or_default();

        let pic_params = AvdH264PicParams {
            fifo_slot: addrs.fifo_slot,
            mb_w: sps.pic_width_in_mbs,
            mb_h: sps.pic_height_in_mbs,
            is_idr: first_slice.is_idr,
            is_reference: first_slice.nal_ref_idc != 0,
            chroma_format_idc: sps.chroma_format_idc,
            separate_colour_plane: sps.separate_colour_plane_flag,
            bit_depth_luma_m8: sps.bit_depth_luma_minus8,
            bit_depth_chroma_m8: sps.bit_depth_chroma_minus8,
            transform_8x8_mode_flag: pps.transform_8x8_mode_flag,
            direct_8x8_inference_flag: sps.direct_8x8_inference_flag,
            entropy_coding_mode_flag: pps.entropy_coding_mode_flag,
            constrained_intra_pred_flag: pps.constrained_intra_pred_flag,
            qpprime_y_zero_transform_bypass: sps.qpprime_y_zero_transform_bypass_flag,
            chroma_qp_index_offset: pps.chroma_qp_index_offset,
            second_chroma_qp_index_offset: pps.second_chroma_qp_index_offset,
            scratch_pipe0: addrs.scratch_pipe0,
            scratch_a: addrs.scratch_a,
            scratch_b: addrs.scratch_b,
            scratch_c: addrs.scratch_c,
            scratch_d: addrs.scratch_d,
            coloc_a: addrs.coloc_a,
            cur_dpb: addrs.dpb_slots[cur_slot],
            out_y: addrs.out_y,
            out_y_stride: addrs.out_y_stride,
            out_uv: addrs.out_uv,
            out_uv_stride: addrs.out_uv_stride,
            refs,
            scaling,
            slices: hw_slices,
        };

        let starts_order = first_slice.is_idr || first_slice.mmco.iter().any(|op| matches!(op, MmcoOp::ResetAllRefs));
        Ok(Some(PreparedH264Picture {
            cur_dpb_slot: cur_slot,
            poc: cur_poc,
            is_idr: first_slice.is_idr,
            is_ref: first_slice.nal_ref_idc != 0,
            starts_order,
            output_poc: if starts_order { 0 } else { cur_poc },
            drops_waiting: first_slice.is_idr && first_slice.no_output_of_prior_pics_flag,
            reorder_depth: usize::from(sps.reorder_depth),
            display_width: sps.display_width,
            display_height: sps.display_height,
            crop_left_px: sps.crop_left_px,
            crop_top_px: sps.crop_top_px,
            full_range: sps.full_range,
            matrix_coefficients: sps.matrix_coefficients,
            pic_params,
            clear_coloc_slots,
            marking: PendingDpbMarking {
                writes_motion: needs_refs,
                generation: self.generation,
                max_num_ref_frames: sps.max_num_ref_frames,
                max_frame_num: 1u32 << (sps.log2_max_frame_num_minus4 + 4),
                first_slice,
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bprobe::{add_epb, BitWriter};
    use crate::direct::{build_h264_cmdbuf, AvdCmdStream, AvdH264BufferLayout};

    impl BitWriter {
        fn finish_cabac_align(&mut self, tail: &[u8]) -> Vec<u8> {
            self.align(true);
            let mut out = self.bytes.clone();
            out.extend_from_slice(tail);
            out
        }
    }

    fn make_test_sps(width: u32, height: u32, high_profile: bool, log2_poc_m4: u8) -> Vec<u8> {
        make_test_sps_refs(width, height, high_profile, log2_poc_m4, 2)
    }

    fn make_test_sps_refs(width: u32, height: u32, high_profile: bool, log2_poc_m4: u8, max_refs: u32) -> Vec<u8> {
        make_test_sps_with(0, width, height, if high_profile { (100, 0x00) } else { (66, 0xc0) }, (0, log2_poc_m4), max_refs, None)
    }

    /// `profile` with its constraint flags, `order` the POC type and the POC LSB bits past 4, `reorder`
    /// the VUI's `max_num_reorder_frames`.
    fn make_test_sps_with(
        id: u32, width: u32, height: u32, (profile, constraints): (u32, u32), (order_type, log2_poc_m4): (u32, u8), max_refs: u32, reorder: Option<u32>,
    ) -> Vec<u8> {
        let mb_w = width.div_ceil(16);
        let mb_h = height.div_ceil(16);
        let crop_r = (mb_w * 16 - width) / 2;
        let crop_b = (mb_h * 16 - height) / 2;
        let mut bw = BitWriter::new();
        bw.put_bits(profile, 8);
        bw.put_bits(constraints, 8);
        bw.put_bits(31, 8); // level 3.1
        bw.put_ue(id); // sps_id
        if matches!(profile, 86 | 100) {
            bw.put_ue(1); // chroma 4:2:0
            bw.put_ue(0); // bit_depth_luma_minus8
            bw.put_ue(0); // bit_depth_chroma_minus8
            bw.put_bit(false); // qpprime_y_zero_transform_bypass
            bw.put_bit(false); // seq_scaling_matrix_present_flag
        }
        bw.put_ue(0); // log2_max_frame_num_minus4 (4 bits)
        bw.put_ue(order_type); // pic_order_cnt_type
        if order_type == 0 {
            bw.put_ue(u32::from(log2_poc_m4));
        }
        bw.put_ue(max_refs); // max_num_ref_frames
        bw.put_bit(false); // gaps
        bw.put_ue(mb_w - 1);
        bw.put_ue(mb_h - 1);
        bw.put_bit(true); // frame_mbs_only_flag
        bw.put_bit(true); // direct_8x8_inference_flag
        if crop_r != 0 || crop_b != 0 {
            bw.put_bit(true);
            bw.put_ue(0);
            bw.put_ue(crop_r);
            bw.put_ue(0);
            bw.put_ue(crop_b);
        } else {
            bw.put_bit(false);
        }
        bw.put_bit(reorder.is_some()); // vui_parameters_present_flag
        if let Some(reorder) = reorder {
            bw.put_bits(0, 8); // nothing up to pic_struct_present_flag
            bw.put_bits(0b11, 2); // bitstream_restriction_flag, motion vectors over the edges
            for value in [0, 0, 10, 10, reorder, max_refs.max(reorder)] {
                bw.put_ue(value);
            }
        }
        add_epb(0x67, &bw.finish_rbsp())
    }

    fn make_test_pps(cabac: bool, t8x8: bool) -> Vec<u8> {
        make_test_pps_of(0, cabac, t8x8)
    }

    /// The PPS `id` of the SPS `id`.
    fn make_test_pps_of(id: u32, cabac: bool, t8x8: bool) -> Vec<u8> {
        make_test_pps_with(id, id, cabac, t8x8)
    }

    fn make_test_pps_with(id: u32, sps: u32, cabac: bool, t8x8: bool) -> Vec<u8> {
        let mut bw = BitWriter::new();
        bw.put_ue(id); // pps_id
        bw.put_ue(sps); // sps_id
        bw.put_bit(cabac);
        bw.put_bit(false); // bottom_field_pic_order
        bw.put_ue(0); // num_slice_groups_minus1
        bw.put_ue(0); // l0_default_active_minus1
        bw.put_ue(0); // l1_default_active_minus1
        bw.put_bit(false); // weighted_pred_flag
        bw.put_bits(0, 2); // weighted_bipred_idc
        bw.put_se(0); // pic_init_qp_minus26
        bw.put_se(0); // pic_init_qs_minus26
        bw.put_se(0); // chroma_qp_index_offset
        bw.put_bit(true); // deblocking_filter_control_present_flag
        bw.put_bit(false); // constrained_intra_pred
        bw.put_bit(false); // redundant_pic_cnt_present
        if t8x8 {
            bw.put_bit(true); // transform_8x8_mode_flag
            bw.put_bit(false); // pic_scaling_matrix_present_flag
            bw.put_se(0); // second_chroma_qp_index_offset
        }
        add_epb(0x68, &bw.finish_rbsp())
    }

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        let mut au = Vec::new();
        for nal in nals {
            au.extend_from_slice(&[0, 0, 0, 1]);
            au.extend_from_slice(nal);
        }
        au
    }

    /// One-slice picture for `make_test_sps(640, 360, true, 3)` + `make_test_pps(true, true)`:
    /// 4-bit `frame_num`, 7-bit POC LSB, CABAC, default reference lists, sliding-window marking.
    /// `slice_type` is the raw code (`0` P, `1` B, `2` I).
    fn cabac_slice(nal_hdr: u8, slice_type: u32, frame_num: u32, poc_lsb: u32) -> Vec<u8> {
        cabac_slice_of(0, nal_hdr, slice_type, frame_num, poc_lsb, false)
    }

    /// The same for the PPS `pps`, and with `reset` marking that forgets all references.
    fn cabac_slice_of(pps: u32, nal_hdr: u8, slice_type: u32, frame_num: u32, poc_lsb: u32, reset: bool) -> Vec<u8> {
        let is_idr = nal_hdr & 0x1f == 5;
        let mut bw = BitWriter::new();
        bw.put_ue(0); // first_mb
        bw.put_ue(slice_type);
        bw.put_ue(pps);
        bw.put_bits(frame_num, 4);
        if is_idr {
            bw.put_ue(0); // idr_pic_id
        }
        bw.put_bits(poc_lsb, 7);
        if slice_type == 1 {
            bw.put_bit(true); // direct_spatial_mv_pred
        }
        if slice_type != 2 {
            bw.put_bit(false); // num_ref_idx_active_override
            bw.put_bit(false); // ref_pic_list_modification_flag_l0
            if slice_type == 1 {
                bw.put_bit(false); // ref_pic_list_modification_flag_l1
            }
        }
        if nal_hdr & 0x60 != 0 {
            bw.put_bit(reset); // no_output_of_prior_pics (IDR) / adaptive_ref_pic_marking_mode
            if is_idr {
                bw.put_bit(false); // long_term_reference
            } else if reset {
                bw.put_ue(5);
                bw.put_ue(0);
            }
        }
        if slice_type != 2 {
            bw.put_ue(0); // cabac_init_idc
        }
        bw.put_se(0); // qp_delta
        bw.put_ue(0); // dbf
        bw.put_se(0);
        bw.put_se(0);
        add_epb(nal_hdr, &bw.finish_cabac_align(&[0xaa; 20]))
    }

    fn dpb_slots_640x360() -> Vec<AvdDpbSlotDvas> {
        let layout = AvdH264BufferLayout::compute(640, 360, 4).unwrap();
        (0..4)
            .map(|i| {
                AvdDpbSlotDvas::from_contiguous(
                    0x100_0200_0000 + (i as u64) * (layout.dpb_slot_span_bytes() as u64),
                    &layout,
                )
            })
            .collect()
    }

    fn addrs_640x360(dpb_slots: &[AvdDpbSlotDvas]) -> AvdSessionAddresses<'_> {
        AvdSessionAddresses {
            fifo_slot: 0,
            scratch_pipe0: 0x100_0129_0000,
            scratch_a: 0x100_012a_0000,
            scratch_b: 0x100_012b_0000,
            scratch_c: 0x100_012c_0000,
            scratch_d: 0x100_012d_0000,
            coloc_a: 0x100_012e_0000,
            dpb_slots,
            out_y: 0x100_0108_c200,
            out_y_stride: 640,
            out_uv: 0x100_010c_5a00,
            out_uv_stride: 640,
            bitstream_dva: 0x100_010e_8000,
        }
    }

    #[test]
    fn live_640x360_cabac_p_slice_header_strip_matches_spec_exact_bytes() {
        // Exact live bytes from `docs/hw-specs/apple-m4-avd-decode.md` §5.3:
        // `00 00 00 1f | 21 | e2 08 7f | cd 95 ...` -> hdr_bits=22, start_byte=4 inside raw NAL (+4 AVCC = 8), bs_len=27 (0x1b).
        let sps_nal = make_test_sps(640, 360, true, 3); // log2_max_poc_lsb = 7 bits
        let pps_nal = make_test_pps(true, true);
        let sps = AvdH264Sps::parse(&sps_nal).unwrap();
        let mut sps_tbl: [Option<AvdH264Sps>; 32] = core::array::from_fn(|_| None);
        sps_tbl[0] = Some(sps.clone());
        let pps = AvdH264Pps::parse(&pps_nal, &sps_tbl).unwrap();

        let mut raw_p = vec![0x21, 0xe2, 0x08, 0x7f, 0xcd, 0x95];
        raw_p.resize(31, 0xaa);
        let nal = NalSlice {
            raw: &raw_p,
            nal_ref_idc: 1,
            nal_unit_type: 1,
            offset_in_au: 4,
        };
        let parsed = ParsedSlice::parse(nal, &sps, &pps).unwrap();
        assert_eq!(parsed.slice_type, AvdH264SliceType::P);
        assert_eq!(parsed.frame_num, 1);
        assert_eq!(parsed.pic_order_cnt_lsb, 2);
        assert_eq!(parsed.slice_qp, 26);
        assert_eq!(parsed.dbf_idc, 0);
        assert_eq!(parsed.payload_offset, 4); // +4 AVCC len prefix => 0x08!
        assert_eq!(parsed.payload_len, 0x1b); // 27 bytes!
        assert_eq!(parsed.cavlc_bit_offset, 0);
    }

    #[test]
    fn cavlc_slice_tracks_exact_bit_offset_and_preserves_internal_epbs() {
        let sps_nal = make_test_sps(128, 96, false, 0);
        let pps_nal = make_test_pps(false, false);
        let sps = AvdH264Sps::parse(&sps_nal).unwrap();
        let mut sps_tbl: [Option<AvdH264Sps>; 32] = core::array::from_fn(|_| None);
        sps_tbl[0] = Some(sps.clone());
        let pps = AvdH264Pps::parse(&pps_nal, &sps_tbl).unwrap();

        // Build an IDR CAVLC slice whose header ends mid-byte (`bit_offset != 0`), followed by a payload
        // containing `00 00 00` (which becomes `00 00 03 00` in raw NAL and must stay intact for AVP0).
        let mut bw = BitWriter::new();
        bw.put_ue(0); // first_mb_in_slice
        bw.put_ue(7); // slice_type = I (7 % 5 == 2)
        bw.put_ue(0); // pps_id
        bw.put_bits(0, 4); // frame_num = 0
        bw.put_ue(0); // idr_pic_id = 0
        bw.put_bits(0, 4); // pic_order_cnt_lsb = 0
        bw.put_bit(false); // no_output_of_prior_pics
        bw.put_bit(false); // long_term_reference
        bw.put_se(2); // slice_qp_delta = +2 -> QP = 28
        bw.put_ue(0); // dbf_idc = 0
        bw.put_se(0); // alpha
        bw.put_se(0); // beta
        let expected_bit_off = bw.bits;
        assert_ne!(expected_bit_off, 0);
        // Append payload bits + bytes containing `00 00 00` -> EPB `00 00 03 00`.
        while bw.bits != 0 {
            bw.put_bit(true);
        }
        bw.bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x80]);
        let raw_idr = add_epb(0x65, &bw.bytes);

        let nal = NalSlice { raw: &raw_idr, nal_ref_idc: 3, nal_unit_type: 5, offset_in_au: 4 };
        let parsed = ParsedSlice::parse(nal, &sps, &pps).unwrap();
        assert_eq!(parsed.slice_type, AvdH264SliceType::I);
        assert_eq!(parsed.slice_qp, 28);
        assert_eq!(parsed.cavlc_bit_offset, expected_bit_off);

        let mut dma_buf = Vec::new();
        let (_, len) = append_slice_payload_for_hw(
            &raw_idr,
            parsed.payload_offset,
            parsed.skip_boundary_epb,
            &mut dma_buf,
        )
        .unwrap();
        assert_eq!(len, parsed.payload_len);
        // Internal `00 00 03 00` MUST stay intact in the DMA buffer for hardware!
        assert!(dma_buf.windows(4).any(|w| w == [0x00, 0x00, 0x03, 0x00]));

        // CABAC: the EPB of a zero pair split between header and payload goes, later ones stay.
        for (raw, want) in [
            (&[0x41u8, 0x00, 0x00, 0x03, 0x01, 0x00, 0x00, 0x03][..], &[0x00u8, 0x01, 0x00, 0x00, 0x03][..]),
            (&[0x41, 0x80, 0x00, 0x00, 0x03, 0x01], &[0x00, 0x00, 0x03, 0x01]),
        ] {
            let mut br = RawNalBitReader::new(raw).unwrap();
            br.read_bits(8).unwrap();
            let (off, bit, skip) = br.slice_payload_location(true).unwrap();
            assert_eq!((off, bit), (2, 0));
            let mut out = Vec::new();
            append_slice_payload_for_hw(raw, off, skip, &mut out).unwrap();
            assert_eq!(out, want);
        }
    }

    #[test]
    fn parser_dpb_generates_52_word_idr_and_72_word_p_frame_cmdbufs() {
        let sps = make_test_sps(640, 360, true, 3);
        let pps = make_test_pps(true, true);
        let au_idr = annex_b(&[&sps, &pps, &cabac_slice(0x65, 2, 0, 0)]);
        let mut au_p = vec![0, 0, 0, 1, 0x21, 0xe2, 0x08, 0x7f];
        au_p.extend_from_slice(&[0xcd; 27]);
        let dpb_slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&dpb_slots);

        let mut parser = AvdH264Parser::new(4);
        assert!(core::mem::size_of::<AvdH264Parser>() <= 1024);
        let mut bs = Vec::new();
        let mut cmd = AvdCmdStream::default();

        // Frame 0: IDR -> 52-word CMDBUF[4] stream.
        let pic0 = parser.prepare_access_unit(&au_idr, &addrs, &mut bs).unwrap().unwrap();
        assert!(pic0.is_idr);
        assert_eq!((pic0.display_width, pic0.display_height), (640, 360));
        assert_eq!(pic0.cur_dpb_slot, 0);
        assert_eq!(bs.len(), 20);
        build_h264_cmdbuf(&pic0.pic_params, &mut cmd).unwrap();
        assert_eq!(cmd.words.len(), 52);
        assert_eq!(cmd.words[1], 0x2db8_32e0);
        assert_eq!(cmd.words[50], 0x2d02_0000);
        assert_eq!(cmd.words[51], 0x2b00_0400);
        parser.commit_picture(&pic0);

        // Frame 1: P-frame referencing slot 0 -> 72-word CMDBUF[4] stream.
        let pic1 = parser.prepare_access_unit(&au_p, &addrs, &mut bs).unwrap().unwrap();
        assert!(!pic1.is_idr);
        assert_eq!(pic1.cur_dpb_slot, 1);
        assert_eq!(pic1.poc, 2);
        assert_eq!(pic1.pic_params.refs.len(), 1);
        assert_eq!(pic1.pic_params.refs[0].dvas, dpb_slots[0]);
        assert_eq!(pic1.pic_params.refs[0].poc_diff, 2);
        assert_eq!(bs.len(), 27);
        build_h264_cmdbuf(&pic1.pic_params, &mut cmd).unwrap();
        assert_eq!(cmd.words.len(), 72);
        assert_eq!(cmd.words[1], 0x2db8_12e0);
        assert_eq!(cmd.words[50], 0x0100_0002); // 1 ref, valid=1, short-term, poc_diff=2
        assert_eq!(cmd.words[62], 27);
        assert_eq!(cmd.words[70], 0x2d01_0000);
        assert_eq!(cmd.words[71], 0x2b00_0400);
    }

    #[test]
    fn real_h264_baseline_encoder_idr_p1_p2_parse_and_build_valid_cavlc_cmdbufs() {
        let au0: &[u8] = &[
            0x00,0x00,0x00,0x01,0x67,0x42,0xc0,0x1e,0xda,0x08,0x36,0x9a,0x80,0x80,0x80,0x83,
            0xc5,0x8b,0xa8,0x00,0x00,0x00,0x01,0x68,0xce,0x3c,0x80,0x00,0x00,0x00,0x01,0x65,
            0x88,0x84,0x2f,0x11,0x8a,0x00,0x02,0x22,0x31,0xc0,0x00,0x40,0x46,0x38,0x00,0x08,
        ];
        let au1: &[u8] = &[
            0x00,0x00,0x00,0x01,0x61,0x9a,0x20,0xff,0x02,0x07,0xff,0xff,0xff,0xff,0x82,0x78,
        ];
        let au2: &[u8] = &[
            0x00,0x00,0x00,0x01,0x61,0x9a,0x40,0x4f,0xc0,0x81,0xff,0xff,0xff,0xff,0xeb,0xc7,
        ];
        let layout = AvdH264BufferLayout::compute(128, 96, 4).unwrap();
        let dpb_slots: Vec<AvdDpbSlotDvas> = (0..4)
            .map(|i| AvdDpbSlotDvas::from_contiguous(0x100_0200_0000 + (i as u64) * (layout.dpb_slot_span_bytes() as u64), &layout))
            .collect();
        let addrs = AvdSessionAddresses {
            fifo_slot: 0,
            scratch_pipe0: 0x100_0100_0000,
            scratch_a: 0x100_0101_0000,
            scratch_b: 0x100_0102_0000,
            scratch_c: 0x100_0103_0000,
            scratch_d: 0x100_0104_0000,
            coloc_a: 0x100_0105_0000,
            dpb_slots: &dpb_slots,
            out_y: 0x100_0110_0000,
            out_y_stride: 128,
            out_uv: 0x100_0111_0000,
            out_uv_stride: 128,
            bitstream_dva: 0x100_0112_0000,
        };
        let mut parser = AvdH264Parser::new(4);
        assert!(core::mem::size_of::<AvdH264Parser>() <= 1024);
        let mut bs = Vec::new();
        let mut cmd = AvdCmdStream::default();

        let p0 = parser.prepare_access_unit(au0, &addrs, &mut bs).unwrap().unwrap();
        assert!(p0.is_idr);
        assert_eq!((p0.display_width, p0.display_height), (128, 96));
        assert!(!p0.pic_params.entropy_coding_mode_flag); // CAVLC
        assert_eq!(p0.pic_params.slices[0].slice_type, AvdH264SliceType::I);
        build_h264_cmdbuf(&p0.pic_params, &mut cmd).unwrap();
        assert_eq!(cmd.words.len(), 52);
        parser.commit_picture(&p0);

        let p1 = parser.prepare_access_unit(au1, &addrs, &mut bs).unwrap().unwrap();
        assert!(!p1.is_idr);
        assert_eq!(p1.pic_params.refs.len(), 1);
        assert_eq!(p1.pic_params.refs[0].poc_diff, 2);
        assert_eq!(p1.pic_params.slices[0].slice_type, AvdH264SliceType::P);
        build_h264_cmdbuf(&p1.pic_params, &mut cmd).unwrap();
        assert_eq!(cmd.words.len(), 72);
        parser.commit_picture(&p1);

        let p2 = parser.prepare_access_unit(au2, &addrs, &mut bs).unwrap().unwrap();
        assert!(!p2.is_idr);
        assert_eq!(p2.pic_params.refs.len(), 1); // max_num_ref_frames = 1 -> sliding window evicted IDR!
        assert_eq!(p2.pic_params.refs[0].dvas, dpb_slots[p1.cur_dpb_slot]);
        assert_eq!(p2.pic_params.refs[0].poc_diff, 2);
        build_h264_cmdbuf(&p2.pic_params, &mut cmd).unwrap();
        assert_eq!(cmd.words.len(), 72);
    }

    #[test]
    fn parser_skips_non_idr_pictures_until_a_committed_idr_after_start_or_reset() {
        let sps = make_test_sps(640, 360, true, 3);
        let pps = make_test_pps(true, true);
        let idr = annex_b(&[&sps, &pps, &cabac_slice(0x65, 2, 0, 0)]);
        let p1 = annex_b(&[&sps, &pps, &cabac_slice(0x21, 0, 1, 2)]);
        let p2 = annex_b(&[&cabac_slice(0x21, 0, 2, 4)]);
        let dpb_slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&dpb_slots);
        let mut parser = AvdH264Parser::new(4);
        let mut bs = vec![0xee; 8];

        // Joining mid-stream: a P picture before any IDR has nothing to reference.
        assert!(parser.awaiting_idr());
        assert!(parser.prepare_access_unit(&p1, &addrs, &mut bs).unwrap().is_none());
        assert!(bs.is_empty());

        // Preparing changes no DPB state; a picture prepared before `reset_dpb` commits nothing.
        let stale_idr = parser.prepare_access_unit(&idr, &addrs, &mut bs).unwrap().unwrap();
        assert!(parser.prepare_access_unit(&p1, &addrs, &mut bs).unwrap().is_none());
        parser.reset_dpb();
        parser.commit_picture(&stale_idr);
        assert!(parser.awaiting_idr());
        assert!(parser.prepare_access_unit(&p1, &addrs, &mut bs).unwrap().is_none());

        let pic = parser.prepare_access_unit(&idr, &addrs, &mut bs).unwrap().unwrap();
        parser.commit_picture(&pic);
        assert!(!parser.awaiting_idr());
        let pic = parser.prepare_access_unit(&p1, &addrs, &mut bs).unwrap().unwrap();
        assert_eq!(pic.pic_params.refs.len(), 1);
        parser.commit_picture(&pic);

        // Fault recovery drops every reference: P pictures skip until the next IDR.
        parser.reset_dpb();
        assert!(parser.prepare_access_unit(&p2, &addrs, &mut bs).unwrap().is_none());
        assert!(bs.is_empty());
        let pic = parser.prepare_access_unit(&idr, &addrs, &mut bs).unwrap().unwrap();
        parser.commit_picture(&pic);
        let pic = parser.prepare_access_unit(&p1, &addrs, &mut bs).unwrap().unwrap();
        assert_eq!(pic.pic_params.refs.len(), 1);
        assert_eq!(pic.pic_params.refs[0].dvas, dpb_slots[0]);
    }

    #[test]
    fn parser_b_picture_references_both_directions_with_signed_poc_diffs_and_stays_out_of_the_dpb() {
        let sps = make_test_sps(640, 360, true, 3);
        let pps = make_test_pps(true, true);
        let dpb_slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&dpb_slots);
        let mut parser = AvdH264Parser::new(4);
        let mut bs = Vec::new();
        let mut cmd = AvdCmdStream::default();

        // Decode order I(POC 0), P(POC 8), non-reference b(POC 4), P(POC 12).
        let au = annex_b(&[&sps, &pps, &cabac_slice(0x65, 2, 0, 0)]);
        let idr = parser.prepare_access_unit(&au, &addrs, &mut bs).unwrap().unwrap();
        parser.commit_picture(&idr);
        let au = annex_b(&[&cabac_slice(0x21, 0, 1, 8)]);
        let p = parser.prepare_access_unit(&au, &addrs, &mut bs).unwrap().unwrap();
        assert_eq!((p.cur_dpb_slot, p.poc), (1, 8));
        parser.commit_picture(&p);

        let au = annex_b(&[&cabac_slice(0x01, 1, 2, 4)]);
        let b = parser.prepare_access_unit(&au, &addrs, &mut bs).unwrap().unwrap();
        assert!(!b.is_ref && !b.pic_params.is_reference);
        assert_eq!((b.cur_dpb_slot, b.poc), (2, 4));
        let refs: Vec<(AvdDpbSlotDvas, i32)> =
            b.pic_params.refs.iter().map(|r| (r.dvas, r.poc_diff)).collect();
        assert_eq!(refs, [(dpb_slots[0], 4), (dpb_slots[1], -4)]);
        let s = &b.pic_params.slices[0];
        assert_eq!((s.ref_list_l0.as_slice(), s.ref_list_l1.as_slice()), (&[0u8][..], &[1u8][..]));
        build_h264_cmdbuf(&b.pic_params, &mut cmd).unwrap();
        assert_eq!(cmd.words[1], 0x2db8_12e0);
        assert_eq!((cmd.words[50], cmd.words[59]), (0x1100_0004, 0x1101_fffc));
        parser.commit_picture(&b);

        // The non-reference picture left the DPB alone: its recon slot is free again.
        let au = annex_b(&[&cabac_slice(0x21, 0, 2, 12)]);
        let p2 = parser.prepare_access_unit(&au, &addrs, &mut bs).unwrap().unwrap();
        assert_eq!(p2.cur_dpb_slot, b.cur_dpb_slot);
        let poc_diffs: Vec<i32> = p2.pic_params.refs.iter().map(|r| r.poc_diff).collect();
        assert_eq!(poc_diffs, [12, 4]);
    }

    /// The 144p shape that hung live `AVD v4`: a non-reference B at POC 11 with three references.
    #[test]
    fn b_pictures_of_a_16x9_mb_pyramid_take_the_motion_of_their_own_l1_0() {
        let sps = make_test_sps_refs(256, 144, true, 3, 3);
        let pps = make_test_pps(true, true);
        let layout = AvdH264BufferLayout::compute(256, 144, 4).unwrap();
        assert_eq!((layout.mb_w, layout.mb_h), (16, 9));
        assert_eq!(layout.dpb_slot_span_bytes(), layout.dpb_slot_total_bytes + 0x4000);
        let span = layout.dpb_slot_span_bytes() as u64;
        let slots: Vec<AvdDpbSlotDvas> =
            (0..4).map(|i| AvdDpbSlotDvas::from_contiguous(0x100_0200_0000 + i * span, &layout)).collect();
        for w in slots.windows(2) {
            assert_eq!(w[0].coloc + layout.coloc_b_bytes as u64, w[1].y_hdr);
        }
        let addrs = AvdSessionAddresses { out_y_stride: 256, out_uv_stride: 256, ..addrs_640x360(&slots) };
        let mut parser = AvdH264Parser::new(4);
        let mut bs = Vec::new();
        let mut decode = |nals: &[&[u8]]| {
            let pic = parser.prepare_access_unit(&annex_b(nals), &addrs, &mut bs).unwrap().unwrap();
            parser.commit_picture(&pic);
            pic
        };

        // Decode order I0, P12, reference B8, then the non-reference b11, b4, b6.
        decode(&[&sps, &pps, &cabac_slice(0x65, 2, 0, 0)]);
        let p12 = decode(&[&cabac_slice(0x21, 0, 1, 12)]);
        assert_eq!((p12.cur_dpb_slot, p12.pic_params.cur_dpb.coloc), (1, slots[1].coloc));
        let b8 = decode(&[&cabac_slice(0x21, 1, 2, 8)]);
        assert_eq!((b8.cur_dpb_slot, b8.clear_coloc_slots.len()), (2, 0));

        // `b11`'s colocated picture is P12, although B8 decoded after it.
        let b11 = decode(&[&cabac_slice(0x01, 1, 3, 11)]);
        assert_eq!((b11.poc, b11.is_ref, b11.pic_params.refs.len()), (11, false, 3));
        assert!(b11.clear_coloc_slots.is_empty());
        let mut cmd = AvdCmdStream::default();
        build_h264_cmdbuf(&b11.pic_params, &mut cmd).unwrap();
        let w = &cmd.words;
        assert_eq!(w.len(), 93);
        assert_eq!((w[1], w[3], w[5]), (0x2db8_12e0, 0x008f_00ff, 0x0011_001f));
        assert_eq!((b11.cur_dpb_slot, w[44], w[45]), (3, slots[3].coloc as u32, 0x100));
        assert_eq!((w[50], w[59], w[68]), (0x2100_000b, 0x2101_ffff, 0x2100_0003));
        assert_eq!(w[84..], [0x2dc0_0002, 0x2dc0_0101, 0x2dd0_0000, 0x2a00_0000, 0x0000_800f, 0x2d04_0000, slots[1].coloc as u32, 0x100, 0x2b00_0400]);

        // B8 is the colocated picture of b4 and b6 and stored its own motion: nothing to clear, and
        // neither picture may write it or P12's.
        for poc in [4, 6] {
            let b = decode(&[&cabac_slice(0x01, 1, 3, poc)]);
            build_h264_cmdbuf(&b.pic_params, &mut cmd).unwrap();
            assert_eq!((cmd.words[44], cmd.words[cmd.words.len() - 3]), (slots[3].coloc as u32, slots[2].coloc as u32));
            assert!(b.clear_coloc_slots.is_empty());
        }

        // An intra colocated picture stored none: its store is cleared once, for its first reader.
        decode(&[&cabac_slice(0x65, 2, 0, 0)]);
        decode(&[&cabac_slice(0x21, 0, 1, 4)]);
        for clear in [&[0usize][..], &[]] {
            assert_eq!(decode(&[&cabac_slice(0x01, 1, 2, 6)]).clear_coloc_slots, clear);
        }
    }

    #[test]
    fn poc_after_a_reference_reset_counts_from_zero_past_a_non_reference_picture() {
        let slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&slots);
        let mut parser = AvdH264Parser::new(4);
        let mut bs = Vec::new();
        let (sps, pps) = (make_test_sps(640, 360, true, 3), make_test_pps(true, true));
        let mut decode = |au: Vec<u8>, reset: bool| {
            let mut pic = parser.prepare_access_unit(&au, &addrs, &mut bs).unwrap().unwrap();
            if reset {
                pic.marking.first_slice.adaptive_ref_pic_marking_mode_flag = true;
                pic.marking.first_slice.mmco = vec![MmcoOp::ResetAllRefs];
            }
            parser.commit_picture(&pic);
            pic.poc
        };
        decode(annex_b(&[&sps, &pps, &cabac_slice(0x65, 2, 0, 0)]), false);
        assert_eq!(decode(annex_b(&[&cabac_slice(0x21, 0, 1, 60)]), false), 60);
        assert_eq!(decode(annex_b(&[&cabac_slice(0x21, 0, 2, 120)]), true), 120);
        assert_eq!(decode(annex_b(&[&cabac_slice(0x01, 0, 1, 2)]), false), 2);
        assert_eq!(decode(annex_b(&[&cabac_slice(0x21, 0, 1, 4)]), false), 4);
    }

    #[test]
    fn the_reorder_depth_follows_from_the_sps() {
        const CONSTRAINED_BASELINE: (u32, u32) = (66, 0xc0);
        const BASELINE: (u32, u32) = (66, 0);
        const MAIN: (u32, u32) = (77, 0);
        const HIGH: (u32, u32) = (100, 0);
        for (profile, order, max_refs, reorder, depth) in [
            (HIGH, 0, 4, Some(2), 2),
            (HIGH, 0, 4, Some(0), 0),
            // 256 + 2, which is no 2.
            (HIGH, 0, 4, Some(258), 16),
            // Level 3.1 has room for 19 frames of this size, whatever the number of references.
            (MAIN, 0, 1, None, 16),
            (HIGH, 0, 16, None, 16),
            (HIGH, 2, 4, None, 0),
            (CONSTRAINED_BASELINE, 0, 4, None, 16),
            (CONSTRAINED_BASELINE, 2, 4, None, 0),
            (CONSTRAINED_BASELINE, 0, 4, Some(1), 1),
            (BASELINE, 0, 4, None, 16),
            (BASELINE, 2, 4, None, 0),
            ((66, 0x80), 0, 4, None, 16),
            ((100, 0x10), 0, 4, None, 0),
            ((86, 0x10), 0, 4, None, 0),
        ] {
            let sps = AvdH264Sps::parse(&make_test_sps_with(0, 640, 360, profile, (order, 3), max_refs, reorder)).unwrap();
            assert_eq!(sps.reorder_depth, depth, "{profile:?} order {order} refs {max_refs} vui {reorder:?}");
        }
        // Level 11 is 1b with the third constraint flag, but only in the older profiles.
        for (profile, level, depth) in [
            ((66, 0x10), 11, 4), ((77, 0x10), 11, 4), ((88, 0x10), 11, 4), ((66, 0), 11, 9), ((77, 0), 11, 9), ((77, 0x10), 12, 16),
            ((100, 0), 9, 4), ((100, 0), 11, 9),
        ] {
            let mut nal = make_test_sps_with(0, 176, 144, profile, (0, 3), 1, None);
            nal[3] = level;
            assert_eq!(AvdH264Sps::parse(&nal).unwrap().reorder_depth, depth, "{profile:?} level {level}");
        }
    }

    #[test]
    fn the_dpb_of_a_level_shrinks_with_the_picture() {
        for (level, width, height, frames) in [
            (9, 176, 144, 4), (10, 176, 144, 4), (11, 176, 144, 9), (31, 1280, 720, 5), (40, 1920, 1088, 4), (42, 1920, 1088, 4), (51, 3840, 2160, 5), (51, 1920, 1088, 16),
            (30, 1920, 1088, 0),
        ] {
            assert_eq!(max_dpb_frames(level, width / 16 * (height / 16)), frames, "level {level} at {width}x{height}");
        }
    }

    /// One reference and no VUI, in decode order 0, 6, 4, 2: the depth is the DPB's, not the references'.
    #[test]
    fn a_stream_that_reorders_deeper_than_it_references_comes_out_in_order() {
        let dpb_slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&dpb_slots);
        let mut parser = AvdH264Parser::new(4);
        let sets = [make_test_sps_refs(640, 360, true, 3, 1), make_test_pps(true, true)];
        let mut queue = crate::AvdOutputQueue::default();
        let mut shown = Vec::new();
        for (au, poc) in [
            (annex_b(&[&sets[0], &sets[1], &cabac_slice(0x65, 2, 0, 0)]), 0),
            (annex_b(&[&cabac_slice(0x21, 0, 1, 6)]), 6),
            (annex_b(&[&cabac_slice(0x21, 0, 2, 4)]), 4),
            (annex_b(&[&cabac_slice(0x21, 0, 3, 2)]), 2),
        ] {
            let pic = parser.prepare_access_unit(&au, &addrs, &mut Vec::new()).unwrap().unwrap();
            assert_eq!(pic.output_poc, poc);
            parser.commit_picture(&pic);
            queue.start_picture(pic.starts_order, pic.drops_waiting, 1);
            assert!(!queue.is_next(poc, pic.reorder_depth), "picture {poc} may have others before it");
            let nv12 = queue.buffer();
            queue.push(poc, poc, nv12, pic.reorder_depth);
        }
        queue.release_all();
        let (mut out, mut poc) = ([0; 1], 0);
        while queue.pop_into(&mut out, &mut poc) == Ok(1) { shown.push(poc); }
        assert_eq!(shown, [0, 2, 4, 6]);
    }

    /// Parameter sets of a rendition to come, by themselves or before its IDR, leave the running one's
    /// size, references and slices alone, also when they take its IDs.
    #[test]
    fn parameter_sets_wait_for_the_idr_that_uses_them() {
        for id in [0, 1] {
            let dpb_slots = dpb_slots_640x360();
            let addrs = addrs_640x360(&dpb_slots);
            let mut parser = AvdH264Parser::new(4);
            let running = [make_test_sps(640, 360, true, 3), make_test_pps(true, true)];
            let coming = annex_b(&[&make_test_sps_with(id, 320, 180, (100, 0), (0, 3), 2, None), &make_test_pps_of(id, true, true)]);
            let mut decode = |au: Vec<u8>, mbs| {
                let sps = parser.ingest_parameter_sets(&au).unwrap().unwrap();
                assert_eq!((sps.pic_width_in_mbs, sps.pic_height_in_mbs), mbs);
                let pic = parser.prepare_access_unit(&au, &addrs, &mut Vec::new()).unwrap().unwrap();
                assert_eq!((pic.pic_params.mb_w, pic.pic_params.mb_h), mbs);
                parser.commit_picture(&pic);
                // The sets alone are no picture, and no reason to replace buffers.
                assert_eq!(parser.ingest_parameter_sets(&coming).unwrap(), None);
                assert!(parser.prepare_access_unit(&coming, &addrs, &mut Vec::new()).unwrap().is_none());
                assert!(!parser.awaiting_idr());
                (pic.poc, pic.pic_params.refs.len())
            };
            assert_eq!(decode(annex_b(&[&running[0], &running[1], &cabac_slice(0x65, 2, 0, 0)]), (40, 23)), (0, 0));
            assert_eq!(decode(annex_b(&[&cabac_slice(0x21, 0, 1, 6)]), (40, 23)), (6, 1));
            assert_eq!(decode(annex_b(&[&cabac_slice(0x21, 0, 2, 12)]), (40, 23)), (12, 2));
            assert_eq!(decode(annex_b(&[&cabac_slice_of(id, 0x65, 2, 0, 0, false)]), (20, 12)), (0, 0));
        }
    }

    /// A PPS for a sequence to come that takes the running one's ID: the slices before the IDR go on with
    /// theirs, while a PPS of the running sequence takes effect at once.
    #[test]
    fn a_pps_of_another_sps_waits_for_the_idr_that_uses_it() {
        for id in [0, 1] {
            let dpb_slots = dpb_slots_640x360();
            let addrs = addrs_640x360(&dpb_slots);
            let mut parser = AvdH264Parser::new(4);
            let sets = annex_b(&[&make_test_sps(640, 360, true, 3), &make_test_pps(true, true)]);
            let coming = annex_b(&[&make_test_sps_with(id, 320, 180, (100, 0), (0, 3), 2, None), &make_test_pps_with(0, id, true, false)]);
            let mut decode = |au: Vec<u8>| {
                let sps = parser.ingest_parameter_sets(&au).unwrap().unwrap();
                let size = (sps.pic_width_in_mbs, sps.pic_height_in_mbs);
                let pic = parser.prepare_access_unit(&au, &addrs, &mut Vec::new()).unwrap().unwrap();
                assert_eq!((pic.pic_params.mb_w, pic.pic_params.mb_h), size);
                parser.commit_picture(&pic);
                (size, pic.pic_params.transform_8x8_mode_flag, pic.pic_params.refs.len())
            };
            assert_eq!(decode([sets, annex_b(&[&cabac_slice(0x65, 2, 0, 0)])].concat()), ((40, 23), true, 0));
            assert_eq!(decode(annex_b(&[&make_test_pps(true, false), &cabac_slice(0x21, 0, 1, 6)])), ((40, 23), false, 1));
            assert_eq!(decode(annex_b(&[&make_test_pps(true, true), &cabac_slice(0x21, 0, 2, 12)])), ((40, 23), true, 2));
            // With a picture of the running sequence, which goes on, and then its own IDR.
            assert_eq!(decode([coming, annex_b(&[&cabac_slice(0x21, 0, 3, 18)])].concat()), ((40, 23), true, 2));
            assert_eq!(decode(annex_b(&[&cabac_slice(0x21, 0, 4, 24)])), ((40, 23), true, 2));
            assert_eq!(decode(annex_b(&[&cabac_slice(0x65, 2, 0, 0)])), ((20, 12), false, 0));
            assert_eq!(decode(annex_b(&[&cabac_slice(0x21, 0, 1, 6)])), ((20, 12), false, 1));
        }
    }

    /// Only an IDR starts a sequence: another slice of a PPS that never belonged to the running one is
    /// refused, and costs neither its size nor its references.
    #[test]
    fn a_slice_of_another_sps_without_an_idr_is_refused() {
        let dpb_slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&dpb_slots);
        let mut parser = AvdH264Parser::new(4);
        let first = annex_b(&[&make_test_sps(640, 360, true, 3), &make_test_pps(true, true), &cabac_slice(0x65, 2, 0, 0)]);
        let pic = parser.prepare_access_unit(&first, &addrs, &mut Vec::new()).unwrap().unwrap();
        parser.commit_picture(&pic);
        let stray = annex_b(&[
            &make_test_sps_with(1, 320, 180, (100, 0), (0, 3), 2, None), &make_test_pps_of(1, true, true), &cabac_slice_of(1, 0x21, 0, 1, 6, false),
        ]);
        assert_eq!(parser.ingest_parameter_sets(&stray), Err(AvdError::BitstreamError));
        assert!(parser.prepare_access_unit(&stray, &addrs, &mut Vec::new()).is_err());
        assert_eq!(parser.active_sps().map(|sps| sps.pic_width_in_mbs), Some(40));
        let next = parser.prepare_access_unit(&annex_b(&[&cabac_slice(0x21, 0, 1, 6)]), &addrs, &mut Vec::new()).unwrap().unwrap();
        assert_eq!(next.pic_params.refs.len(), 1);
    }

    #[test]
    fn an_idr_says_whether_waiting_pictures_still_come_out() {
        let dpb_slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&dpb_slots);
        let mut parser = AvdH264Parser::new(4);
        let sets = annex_b(&[&make_test_sps(640, 360, true, 3), &make_test_pps(true, true)]);
        for (nal_hdr, frame_num, flag, wanted) in [(0x65, 0, false, (true, false)), (0x65, 0, true, (true, true)), (0x21, 1, true, (true, false))] {
            let slice_type = if nal_hdr == 0x65 { 2 } else { 0 };
            let au = [sets.clone(), annex_b(&[&cabac_slice_of(0, nal_hdr, slice_type, frame_num, 0, flag)])].concat();
            let pic = parser.prepare_access_unit(&au, &addrs, &mut Vec::new()).unwrap().unwrap();
            assert_eq!((pic.starts_order, pic.drops_waiting), wanted);
            parser.commit_picture(&pic);
        }
    }

    /// Renditions of other sizes and depths, whose parameter sets come with the picture, all at once
    /// up front, or not again: the buffers and the output order go by the picture's own SPS.
    #[test]
    fn a_switch_takes_the_size_and_order_of_the_pictures_own_sps() {
        let sps = [
            make_test_sps_with(0, 640, 360, (100, 0), (0, 3), 2, Some(2)),
            make_test_sps_with(1, 320, 180, (100, 0), (0, 3), 3, None),
        ];
        let pps = [0, 1].map(|id| make_test_pps_of(id, true, true));
        let idr = |id| cabac_slice_of(id, 0x65, 2, 0, 0, false);
        let dpb_slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&dpb_slots);
        let mut parser = AvdH264Parser::new(4);
        for (au, mbs, depth) in [
            (annex_b(&[&sps[0], &sps[1], &pps[0], &pps[1], &idr(0)]), (40, 23), 2),
            (annex_b(&[&idr(1)]), (20, 12), 16),
            (annex_b(&[&sps[1], &pps[1], &idr(0)]), (40, 23), 2),
            (annex_b(&[&sps[1], &pps[1], &idr(1)]), (20, 12), 16),
        ] {
            let sps = parser.ingest_parameter_sets(&au).unwrap().unwrap();
            assert_eq!((sps.pic_width_in_mbs, sps.pic_height_in_mbs), mbs);
            let pic = parser.prepare_access_unit(&au, &addrs, &mut Vec::new()).unwrap().unwrap();
            assert_eq!((pic.pic_params.mb_w, pic.pic_params.mb_h), mbs);
            assert_eq!((pic.reorder_depth, pic.starts_order, pic.output_poc), (depth, true, 0));
            parser.commit_picture(&pic);
        }
    }

    #[test]
    fn a_reference_reset_starts_the_output_order_over() {
        let dpb_slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&dpb_slots);
        let mut parser = AvdH264Parser::new(4);
        let sets = [make_test_sps(640, 360, true, 3), make_test_pps(true, true)];
        let mut order = Vec::new();
        for au in [
            annex_b(&[&sets[0], &sets[1], &cabac_slice(0x65, 2, 0, 0)]),
            annex_b(&[&cabac_slice(0x21, 0, 1, 60)]),
            annex_b(&[&cabac_slice_of(0, 0x21, 0, 2, 100, true)]),
            annex_b(&[&cabac_slice(0x21, 0, 1, 2)]),
        ] {
            let pic = parser.prepare_access_unit(&au, &addrs, &mut Vec::new()).unwrap().unwrap();
            parser.commit_picture(&pic);
            order.push((pic.starts_order, pic.output_poc));
        }
        assert_eq!(order, [(true, 0), (false, 60), (true, 0), (false, 2)]);
    }

    /// §7.3.3 B-slice header with every optional field a stream may carry: both list sizes, both
    /// list modifications, `weighted_bipred_idc` 1 (table present) and 2 (no table, §7.4.2.2).
    #[test]
    fn b_slice_header_with_all_optional_fields_ends_at_the_exact_payload_byte() {
        let sps = AvdH264Sps::parse(&make_test_sps_refs(256, 144, true, 3, 3)).unwrap();
        let mut sps_tbl: [Option<AvdH264Sps>; 32] = core::array::from_fn(|_| None);
        sps_tbl[0] = Some(sps.clone());
        let base = AvdH264Pps::parse(&make_test_pps(true, false), &sps_tbl).unwrap();
        for (wp, spatial, is_ref) in [(0, true, false), (1, false, true), (2, true, true), (2, false, false)] {
            let pps = AvdH264Pps { weighted_bipred_idc: wp, ..base.clone() };
            let mut bw = BitWriter::new();
            bw.put_ue(0); // first_mb
            bw.put_ue(6); // B, all slices of the picture
            bw.put_ue(0); // pps
            bw.put_bits(5, 4); // frame_num
            bw.put_bits(22, 7); // poc lsb
            bw.put_bit(spatial);
            bw.put_bit(true); // num_ref_idx_active_override
            bw.put_ue(1); // two L0 entries
            bw.put_ue(0); // one L1 entry
            bw.put_bit(true); // L0 modification
            bw.put_ue(0);
            bw.put_ue(2);
            bw.put_ue(3);
            bw.put_bit(true); // L1 modification
            bw.put_ue(1);
            bw.put_ue(0);
            bw.put_ue(3);
            if wp == 1 {
                bw.put_ue(5);
                bw.put_ue(4);
                for _ in 0..3 {
                    bw.put_bit(true);
                    bw.put_se(-7);
                    bw.put_se(3);
                    bw.put_bit(false);
                }
            }
            if is_ref {
                bw.put_bit(true); // adaptive marking: drop one short-term picture
                bw.put_ue(1);
                bw.put_ue(0);
                bw.put_ue(0);
            }
            bw.put_ue(1); // cabac_init_idc
            bw.put_se(-5); // slice_qp_delta
            bw.put_ue(0); // dbf
            bw.put_se(1);
            bw.put_se(-2);
            let payload = [0x5a, 0x01, 0x02];
            let raw = add_epb(if is_ref { 0x41 } else { 0x01 }, &bw.finish_cabac_align(&payload));
            let nal = NalSlice { raw: &raw, nal_ref_idc: raw[0] >> 5, nal_unit_type: 1, offset_in_au: 0 };
            let s = ParsedSlice::parse(nal, &sps, &pps).unwrap();
            assert_eq!((s.slice_type, s.direct_spatial_mv_pred_flag, s.wp_mode), (AvdH264SliceType::B, spatial, wp));
            assert_eq!((s.num_ref_idx_l0_active, s.num_ref_idx_l1_active), (2, 1));
            assert_eq!(s.ref_mod_l0, [RefListModOp { idc: 0, value: 2 }]);
            assert_eq!(s.ref_mod_l1, [RefListModOp { idc: 1, value: 0 }]);
            assert_eq!((s.weights.len(), s.mmco.len()), (if wp == 1 { 3 } else { 0 }, usize::from(is_ref)));
            assert_eq!((s.cabac_init_idc, s.slice_qp, s.alpha_c0_div2, s.beta_div2), (1, 21, 1, -2));
            assert_eq!(&raw[s.payload_offset..], payload);
        }
    }

    #[test]
    fn ref_list_modification_keeps_both_entries_of_a_picture_named_twice() {
        let sps_nal = make_test_sps(640, 360, true, 3);
        let pps_nal = make_test_pps(true, true);
        let dpb_slots = dpb_slots_640x360();
        let addrs = addrs_640x360(&dpb_slots);
        let mut parser = AvdH264Parser::new(4);
        let mut bs = Vec::new();
        for au in [
            annex_b(&[&sps_nal, &pps_nal, &cabac_slice(0x65, 2, 0, 0)]),
            annex_b(&[&cabac_slice(0x21, 0, 1, 2)]),
        ] {
            let pic = parser.prepare_access_unit(&au, &addrs, &mut bs).unwrap().unwrap();
            parser.commit_picture(&pic);
        }
        let pic = parser.prepare_access_unit(&annex_b(&[&cabac_slice(0x21, 0, 2, 4)]), &addrs, &mut bs).unwrap().unwrap();
        let mut s = pic.marking.first_slice.clone();
        // `frame_num` 1 twice: 2 - 1, then a full `MaxFrameNum` (16) back to itself.
        s.ref_mod_l0 = vec![RefListModOp { idc: 0, value: 0 }, RefListModOp { idc: 0, value: 15 }];
        s.num_ref_idx_l0_active = 3;
        let mut idx = [None; 17];
        (idx[0], idx[1]) = (Some(0), Some(1));
        let sps = parser.active_sps().unwrap().clone();
        assert_eq!(parser.build_ref_lists(&sps, &s, pic.poc, &idx).0, [1, 1, 0]);
    }
}
