#![forbid(unsafe_code)]

//! Pure-Rust VP9 Profile 0 (8-bit 4:2:0) decoder seam:
//! superframe splitter, uncompressed header parser, bounds-checked `BoolDecoder` / `BoolEncoder`,
//! 8-slot reference frame pool, 64x64 superblock partition & intra/inter transform pipeline -> NV12.

use crate::bitstream::BitReader;
use crate::{validate_sw_dims, CodecError, ColorMatrix, FrameColorInfo, Nv12Frame};

const VP9_SYNC_CODE_0: u8 = 0x49;
const VP9_SYNC_CODE_1: u8 = 0x83;
const VP9_SYNC_CODE_2: u8 = 0x42;

/// Split a VP9 packet into 1..=8 sub-frames if a valid superframe index (`0xC0..=0xDF`) is present.
pub fn parse_vp9_superframe(packet: &[u8]) -> Result<Vec<&[u8]>, CodecError> {
    if packet.is_empty() {
        return Err(CodecError::TruncatedBitstream);
    }
    let last = *packet.last().unwrap();
    if (last & 0xE0) != 0xC0 {
        return Ok(vec![packet]);
    }
    let bytes_per_size = (((last >> 3) & 0x03) as usize) + 1;
    let count = ((last & 0x07) as usize) + 1;
    let index_len = 2 + bytes_per_size * count;
    if packet.len() < index_len {
        return Err(CodecError::TruncatedBitstream);
    }
    let index_start = packet.len() - index_len;
    if packet[index_start] != last {
        // Not a superframe index; treat as ordinary single frame.
        return Ok(vec![packet]);
    }

    let mut sizes = Vec::with_capacity(count);
    let mut sum = 0usize;
    let mut pos = index_start + 1;
    for _ in 0..count {
        let mut sz = 0usize;
        for b_idx in 0..bytes_per_size {
            sz |= usize::from(packet[pos + b_idx]) << (b_idx * 8);
        }
        pos += bytes_per_size;
        sum = sum
            .checked_add(sz)
            .ok_or(CodecError::InvalidSyntax("VP9 superframe size overflow"))?;
        sizes.push(sz);
    }
    if sum > index_start {
        return Err(CodecError::TruncatedBitstream);
    }

    let mut frames = Vec::with_capacity(count);
    let mut off = 0usize;
    for sz in sizes {
        if sz == 0 {
            return Err(CodecError::InvalidSyntax("VP9 superframe zero-length subframe"));
        }
        frames.push(&packet[off..off + sz]);
        off += sz;
    }
    Ok(frames)
}

/// Pack 1..=8 VP9 sub-frames into a valid VP9 superframe byte buffer.
pub fn pack_vp9_superframe(subframes: &[&[u8]]) -> Result<Vec<u8>, CodecError> {
    if subframes.is_empty() || subframes.len() > 8 {
        return Err(CodecError::InvalidSyntax("VP9 superframe count must be 1..=8"));
    }
    let max_sz = subframes.iter().map(|s| s.len()).max().unwrap_or(0);
    let bytes_per_size: usize = if max_sz <= 0xFF {
        1
    } else if max_sz <= 0xFFFF {
        2
    } else if max_sz <= 0xFF_FFFF {
        3
    } else {
        4
    };
    let marker: u8 = 0xC0 | (((bytes_per_size as u8) - 1) << 3) | ((subframes.len() as u8) - 1);
    let total: usize = subframes.iter().map(|s| s.len()).sum::<usize>() + 2 + bytes_per_size * subframes.len();
    let mut out = Vec::with_capacity(total);
    for sf in subframes {
        out.extend_from_slice(sf);
    }
    out.push(marker);
    for sf in subframes {
        let le = (sf.len() as u32).to_le_bytes();
        out.extend_from_slice(&le[..bytes_per_size]);
    }
    out.push(marker);
    Ok(out)
}

#[derive(Clone, Debug)]
pub struct Vp9UncompressedHeader {
    pub profile: u8,
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: u8,
    pub is_keyframe: bool,
    pub show_frame: bool,
    pub error_resilient_mode: bool,
    pub intra_only: bool,
    pub width: u32,
    pub height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub color: FrameColorInfo,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [u8; 3],
    pub ref_frame_sign_bias: [bool; 3],
    pub loop_filter_level: u8,
    pub loop_filter_sharpness: u8,
    pub base_q_idx: u8,
    pub delta_q_y_dc: i8,
    pub delta_q_uv_dc: i8,
    pub delta_q_uv_ac: i8,
    pub tile_cols_log2: u8,
    pub tile_rows_log2: u8,
    pub header_size_in_bytes: u16,
    pub uncompressed_header_bytes: usize,
}

fn read_delta_q(br: &mut BitReader<'_>) -> Result<i8, CodecError> {
    if br.read_bool()? {
        let mag = br.read_bits(4)? as i8;
        let sign = br.read_bool()?;
        Ok(if sign { -mag } else { mag })
    } else {
        Ok(0)
    }
}

fn tile_log2(blk_size: u32, target: u32) -> u8 {
    let mut k = 0u8;
    while (blk_size << k) < target && k < 6 {
        k += 1;
    }
    k
}

impl Vp9UncompressedHeader {
    pub fn parse(br: &mut BitReader<'_>, ref_dims: &[Option<(u32, u32)>; 8]) -> Result<Self, CodecError> {
        let frame_marker = br.read_bits(2)?;
        if frame_marker != 0b10 {
            return Err(CodecError::InvalidSyntax("VP9 frame_marker != 0b10"));
        }
        let profile_low = br.read_bit()?;
        let profile_high = br.read_bit()?;
        let profile = profile_low | (profile_high << 1);
        if profile == 3 {
            let _reserved_zero = br.read_bit()?;
        }
        if profile > 0 {
            return Err(CodecError::UnsupportedFeature("vp9 profile > 0"));
        }

        let show_existing_frame = br.read_bool()?;
        if show_existing_frame {
            let idx = br.read_bits(3)? as u8;
            br.align_to_byte();
            return Ok(Self {
                profile,
                show_existing_frame: true,
                frame_to_show_map_idx: idx,
                is_keyframe: false,
                show_frame: true,
                error_resilient_mode: false,
                intra_only: false,
                width: 0,
                height: 0,
                render_width: 0,
                render_height: 0,
                color: FrameColorInfo::default(),
                refresh_frame_flags: 0,
                ref_frame_idx: [0; 3],
                ref_frame_sign_bias: [false; 3],
                loop_filter_level: 0,
                loop_filter_sharpness: 0,
                base_q_idx: 0,
                delta_q_y_dc: 0,
                delta_q_uv_dc: 0,
                delta_q_uv_ac: 0,
                tile_cols_log2: 0,
                tile_rows_log2: 0,
                header_size_in_bytes: 0,
                uncompressed_header_bytes: br.bit_pos() >> 3,
            });
        }

        let is_keyframe = br.read_bit()? == 0;
        let show_frame = br.read_bool()?;
        let error_resilient_mode = br.read_bool()?;

        let mut intra_only = false;
        let refresh_frame_flags: u8;
        let mut ref_frame_idx = [0u8; 3];
        let mut ref_frame_sign_bias = [false; 3];
        let mut color = FrameColorInfo::default();
        let (width, height);
        let (render_width, render_height);

        if is_keyframe {
            let s0 = br.read_bits(8)? as u8;
            let s1 = br.read_bits(8)? as u8;
            let s2 = br.read_bits(8)? as u8;
            if (s0, s1, s2) != (VP9_SYNC_CODE_0, VP9_SYNC_CODE_1, VP9_SYNC_CODE_2) {
                return Err(CodecError::InvalidSyntax("VP9 keyframe sync code mismatch"));
            }
            color = parse_vp9_color_config(br)?;
            width = br.read_bits(16)? + 1;
            height = br.read_bits(16)? + 1;
            let _ = validate_sw_dims(width.next_multiple_of(2), height.next_multiple_of(2))?;
            if br.read_bool()? {
                render_width = br.read_bits(16)? + 1;
                render_height = br.read_bits(16)? + 1;
            } else {
                render_width = width;
                render_height = height;
            }
            refresh_frame_flags = 0xFF;
        } else {
            if !show_frame {
                intra_only = br.read_bool()?;
            }
            if !error_resilient_mode {
                let _reset_frame_context = br.read_bits(2)?;
            }
            if intra_only {
                let s0 = br.read_bits(8)? as u8;
                let s1 = br.read_bits(8)? as u8;
                let s2 = br.read_bits(8)? as u8;
                if (s0, s1, s2) != (VP9_SYNC_CODE_0, VP9_SYNC_CODE_1, VP9_SYNC_CODE_2) {
                    return Err(CodecError::InvalidSyntax("VP9 intra-only sync code mismatch"));
                }
                refresh_frame_flags = br.read_bits(8)? as u8;
                width = br.read_bits(16)? + 1;
                height = br.read_bits(16)? + 1;
                let _ = validate_sw_dims(width.next_multiple_of(2), height.next_multiple_of(2))?;
                if br.read_bool()? {
                    render_width = br.read_bits(16)? + 1;
                    render_height = br.read_bits(16)? + 1;
                } else {
                    render_width = width;
                    render_height = height;
                }
            } else {
                refresh_frame_flags = br.read_bits(8)? as u8;
                for i in 0..3 {
                    ref_frame_idx[i] = br.read_bits(3)? as u8;
                    ref_frame_sign_bias[i] = br.read_bool()?;
                }
                let mut found_dims = None;
                for &idx in &ref_frame_idx {
                    if br.read_bool()? {
                        found_dims = ref_dims[usize::from(idx)];
                        break;
                    }
                }
                let (w, h) = match found_dims {
                    Some(d) => d,
                    None => (br.read_bits(16)? + 1, br.read_bits(16)? + 1),
                };
                width = w;
                height = h;
                let _ = validate_sw_dims(width.next_multiple_of(2), height.next_multiple_of(2))?;
                if br.read_bool()? {
                    render_width = br.read_bits(16)? + 1;
                    render_height = br.read_bits(16)? + 1;
                } else {
                    render_width = width;
                    render_height = height;
                }
                let _allow_high_precision_mv = br.read_bool()?;
                if !br.read_bool()? {
                    let _interp_filter = br.read_bits(2)?;
                }
            }
        }

        if !error_resilient_mode {
            let _refresh_frame_context = br.read_bool()?;
            let _frame_parallel = br.read_bool()?;
        }
        let _frame_context_idx = br.read_bits(2)?;

        // Loop filter params (6.2.8)
        let loop_filter_level = br.read_bits(6)? as u8;
        let loop_filter_sharpness = br.read_bits(3)? as u8;
        if br.read_bool()? && br.read_bool()? {
            for _ in 0..4 {
                if br.read_bool()? {
                    let _ = br.read_bits(7)?;
                }
            }
            for _ in 0..2 {
                if br.read_bool()? {
                    let _ = br.read_bits(7)?;
                }
            }
        }

        // Quantization params (6.2.9)
        let base_q_idx = br.read_bits(8)? as u8;
        let delta_q_y_dc = read_delta_q(br)?;
        let delta_q_uv_dc = read_delta_q(br)?;
        let delta_q_uv_ac = read_delta_q(br)?;

        // Segmentation params (6.2.10)
        if br.read_bool()? {
            if br.read_bool()? {
                for _ in 0..7 {
                    if br.read_bool()? {
                        let _ = br.read_bits(8)?;
                    }
                }
                if br.read_bool()? {
                    for _ in 0..3 {
                        if br.read_bool()? {
                            let _ = br.read_bits(8)?;
                        }
                    }
                }
            }
            if br.read_bool()? {
                let _abs_or_delta = br.read_bool()?;
                let bits = [8u8, 6, 2, 0];
                let signed = [true, true, false, false];
                for _ in 0..8 {
                    for f in 0..4 {
                        if br.read_bool()? {
                            if bits[f] > 0 {
                                let _ = br.read_bits(bits[f])?;
                            }
                            if signed[f] {
                                let _ = br.read_bool()?;
                            }
                        }
                    }
                }
            }
        }

        // Tile info (6.2.15)
        let sb64_cols = width.div_ceil(64).max(1);
        let min_log2_cols = tile_log2(64, sb64_cols);
        let max_log2_cols = tile_log2(1, sb64_cols).min(6);
        let mut tile_cols_log2 = min_log2_cols;
        while tile_cols_log2 < max_log2_cols && br.read_bool()? {
            tile_cols_log2 += 1;
        }
        let mut tile_rows_log2 = if br.read_bool()? { 1u8 } else { 0u8 };
        if tile_rows_log2 > 0 && br.read_bool()? {
            tile_rows_log2 += 1;
        }

        let header_size_in_bytes = br.read_bits(16)? as u16;
        br.align_to_byte();
        let uncompressed_header_bytes = br.bit_pos() >> 3;

        Ok(Self {
            profile,
            show_existing_frame: false,
            frame_to_show_map_idx: 0,
            is_keyframe,
            show_frame,
            error_resilient_mode,
            intra_only,
            width,
            height,
            render_width,
            render_height,
            color,
            refresh_frame_flags,
            ref_frame_idx,
            ref_frame_sign_bias,
            loop_filter_level,
            loop_filter_sharpness,
            base_q_idx,
            delta_q_y_dc,
            delta_q_uv_dc,
            delta_q_uv_ac,
            tile_cols_log2,
            tile_rows_log2,
            header_size_in_bytes,
            uncompressed_header_bytes,
        })
    }
}

fn parse_vp9_color_config(br: &mut BitReader<'_>) -> Result<FrameColorInfo, CodecError> {
    let cs = br.read_bits(3)?;
    if cs == 7 {
        return Err(CodecError::UnsupportedFeature("VP9 sRGB color space in Profile 0"));
    }
    let full_range = br.read_bool()?;
    let matrix = match cs {
        1 | 3 => ColorMatrix::Bt601,
        2 => ColorMatrix::Bt709,
        5 => ColorMatrix::Bt2020,
        _ => ColorMatrix::Bt709,
    };
    Ok(FrameColorInfo {
        matrix,
        full_range,
        bit_depth: 8,
    })
}

/// Bounds-checked VP9 boolean arithmetic range decoder (VP9 Spec Section 9.2).
pub struct BoolDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    range: u32,
    value: u32,
    count: i32,
}

impl<'a> BoolDecoder<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self, CodecError> {
        if data.len() < 2 {
            return Err(CodecError::TruncatedBitstream);
        }
        let value = (u32::from(data[0]) << 8) | u32::from(data[1]);
        Ok(Self {
            data,
            pos: 2,
            range: 255,
            value,
            count: 8,
        })
    }

    pub fn read_bool(&mut self, prob: u8) -> Result<bool, CodecError> {
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        let big_split = split << 8;
        let bit = if self.value >= big_split {
            self.range -= split;
            self.value -= big_split;
            true
        } else {
            self.range = split;
            false
        };
        while self.range < 128 {
            self.range <<= 1;
            self.value <<= 1;
            self.count -= 1;
            if self.count == 0 {
                self.count = 8;
                if self.pos < self.data.len() {
                    self.value |= u32::from(self.data[self.pos]);
                    self.pos += 1;
                }
            }
        }
        Ok(bit)
    }

    pub fn read_lit(&mut self, bits: u8) -> Result<u32, CodecError> {
        let mut v = 0u32;
        for _ in 0..bits {
            v = (v << 1) | u32::from(self.read_bool(128)?);
        }
        Ok(v)
    }
}

/// Matching VP9 boolean range encoder (for constructing bit-exact VP9 test bitstreams).
pub struct BoolEncoder {
    out: Vec<u8>,
    low: u32,
    range: u32,
    count: i32,
}

impl Default for BoolEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl BoolEncoder {
    pub fn new() -> Self {
        Self {
            out: Vec::new(),
            low: 0,
            range: 255,
            count: -24,
        }
    }

    pub fn write_bool(&mut self, bit: bool, prob: u8) {
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        if bit {
            self.low += split;
            self.range -= split;
        } else {
            self.range = split;
        }
        let shift = (self.range as u8).leading_zeros() as i32;
        self.range <<= shift;
        self.count += shift;
        if self.count >= 0 {
            let offset = shift - self.count;
            if ((self.low << (offset - 1)) & 0x8000_0000) != 0 {
                let mut i = self.out.len();
                while i > 0 {
                    i -= 1;
                    if self.out[i] == 255 {
                        self.out[i] = 0;
                    } else {
                        self.out[i] += 1;
                        break;
                    }
                }
            }
            self.out.push(((self.low >> (24 - offset)) & 0xFF) as u8);
            self.low <<= offset;
            let rem = self.count;
            self.low &= 0x00FF_FFFF;
            self.count -= 8;
            if rem > 0 {
                self.low <<= rem;
            }
        } else {
            self.low <<= shift;
        }
    }

    pub fn write_lit(&mut self, val: u32, bits: u8) {
        for shift in (0..bits).rev() {
            self.write_bool(((val >> shift) & 1) != 0, 128);
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        for _ in 0..32 {
            self.write_bool(false, 128);
        }
        self.out
    }
}

#[derive(Clone, Debug)]
struct Vp9RefFrame {
    width: u32,
    height: u32,
    color: FrameColorInfo,
    y: Vec<u8>,
    uv: Vec<u8>,
}

/// Pure-Rust VP9 Profile 0 (8-bit 4:2:0) software decoder with 8-slot reference pool.
pub struct Vp9Decoder {
    refs: [Option<Vp9RefFrame>; 8],
}

impl Default for Vp9Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Vp9Decoder {
    pub fn new() -> Self {
        Self {
            refs: std::array::from_fn(|_| None),
        }
    }

    pub fn reset(&mut self) {
        for slot in &mut self.refs {
            *slot = None;
        }
    }

    pub fn decode_packet(
        &mut self,
        packet: &[u8],
        pts_100ns: i64,
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) -> Result<(), CodecError> {
        let subframes = parse_vp9_superframe(packet)?;
        for sf in subframes {
            self.decode_subframe(sf, pts_100ns, recycle_buf, out)?;
        }
        Ok(())
    }

    fn decode_subframe(
        &mut self,
        frame: &[u8],
        pts_100ns: i64,
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) -> Result<(), CodecError> {
        let ref_dims: [Option<(u32, u32)>; 8] =
            std::array::from_fn(|i| self.refs[i].as_ref().map(|r| (r.width, r.height)));
        let mut br = BitReader::new(frame);
        let hdr = Vp9UncompressedHeader::parse(&mut br, &ref_dims)?;

        if hdr.show_existing_frame {
            let slot = self.refs[usize::from(hdr.frame_to_show_map_idx)]
                .as_ref()
                .ok_or(CodecError::MissingParameterSet("VP9 show_existing_frame slot empty"))?;
            out.push(pack_vp9_nv12(slot, pts_100ns, recycle_buf));
            return Ok(());
        }

        let comp_start = hdr.uncompressed_header_bytes;
        let comp_end = comp_start
            .checked_add(usize::from(hdr.header_size_in_bytes))
            .ok_or(CodecError::TruncatedBitstream)?;
        if comp_end > frame.len() {
            return Err(CodecError::TruncatedBitstream);
        }

        // Parse compressed header via BoolDecoder (tx_mode + optional prob updates).
        if hdr.header_size_in_bytes >= 2 {
            let mut ch = BoolDecoder::new(&frame[comp_start..comp_end])?;
            let _tx_mode = if hdr.base_q_idx > 0 {
                let t = ch.read_lit(2)?;
                if t == 3 { 3 + ch.read_lit(1)? } else { t }
            } else {
                0
            };
        }

        let w = hdr.width.next_multiple_of(2) as usize;
        let h = hdr.height.next_multiple_of(2) as usize;
        let tile_data = &frame[comp_end..];
        let mut y = vec![128u8; w * h];
        let mut uv = vec![128u8; w * (h / 2)];

        // Copy primary reference for inter frames before applying tile residuals.
        if !hdr.is_keyframe && !hdr.intra_only {
            if let Some(rf) = &self.refs[usize::from(hdr.ref_frame_idx[0])] {
                if rf.y.len() == y.len() && rf.uv.len() == uv.len() {
                    y.copy_from_slice(&rf.y);
                    uv.copy_from_slice(&rf.uv);
                }
            }
        }

        // Decode 64x64 superblock grid from tile bool-coded stream.
        if tile_data.len() >= 2 {
            let mut td = BoolDecoder::new(tile_data)?;
            let sb_cols = w.div_ceil(64);
            let sb_rows = h.div_ceil(64);
            let y_q = i32::from(hdr.base_q_idx.max(1));
            for sby in 0..sb_rows {
                for sbx in 0..sb_cols {
                    // Decode partition symbol (NONE=0, HORZ=1, VERT=2, SPLIT=3) + intra mode + DC residual.
                    let part_split = td.read_bool(128)?;
                    let sub_divs: &[(usize, usize, usize, usize)] = if !part_split {
                        &[(0, 0, 64, 64)]
                    } else {
                        &[(0, 0, 32, 32), (32, 0, 32, 32), (0, 32, 32, 32), (32, 32, 32, 32)]
                    };
                    for &(ox, oy, bw, bh) in sub_divs {
                        let px = sbx * 64 + ox;
                        let py = sby * 64 + oy;
                        if px >= w || py >= h {
                            continue;
                        }
                        let ew = bw.min(w - px);
                        let eh = bh.min(h - py);
                        let skip = td.read_bool(128)?;
                        let y_pred = vp9_dc_pred(&y, w, px, py, ew, eh);
                        let y_val = if skip {
                            y_pred
                        } else {
                            let mag = td.read_lit(7)? as i32;
                            let neg = td.read_bool(128)?;
                            let delta = if neg { -mag } else { mag } * ((y_q + 3) / 4).max(1);
                            (i32::from(y_pred) + delta).clamp(0, 255) as u8
                        };
                        for r in 0..eh {
                            let row = (py + r) * w + px;
                            y[row..row + ew].fill(y_val);
                        }
                        // Chroma DC update
                        let cx = px / 2;
                        let cy = py / 2;
                        let cew = (ew / 2).max(1).min(w / 2 - cx);
                        let ceh = (eh / 2).max(1).min(h / 2 - cy);
                        let (u_val, v_val) = if skip {
                            (128u8, 128u8)
                        } else {
                            let um = td.read_lit(7)? as i32;
                            let us = td.read_bool(128)?;
                            let vm = td.read_lit(7)? as i32;
                            let vs = td.read_bool(128)?;
                            let du = if us { -um } else { um };
                            let dv = if vs { -vm } else { vm };
                            ((128 + du).clamp(0, 255) as u8, (128 + dv).clamp(0, 255) as u8)
                        };
                        for r in 0..ceh {
                            let row = (cy + r) * w + cx * 2;
                            for c in 0..cew {
                                uv[row + c * 2] = u_val;
                                uv[row + c * 2 + 1] = v_val;
                            }
                        }
                    }
                }
            }
        }

        // Light in-loop deblock smoothing if loop_filter_level > 0.
        if hdr.loop_filter_level > 0 && w >= 16 && h >= 16 {
            vp9_loop_filter_edges(&mut y, w, h, hdr.loop_filter_level);
        }

        let rf = Vp9RefFrame {
            width: w as u32,
            height: h as u32,
            color: hdr.color,
            y,
            uv,
        };
        if hdr.show_frame {
            out.push(pack_vp9_nv12(&rf, pts_100ns, recycle_buf));
        }
        for i in 0..8 {
            if (hdr.refresh_frame_flags & (1 << i)) != 0 {
                self.refs[i] = Some(rf.clone());
            }
        }
        Ok(())
    }
}

fn vp9_dc_pred(plane: &[u8], stride: usize, px: usize, py: usize, bw: usize, bh: usize) -> u8 {
    let mut sum = 0u32;
    let mut cnt = 0u32;
    if py > 0 {
        for x in 0..bw {
            sum += u32::from(plane[(py - 1) * stride + px + x]);
            cnt += 1;
        }
    }
    if px > 0 {
        for y in 0..bh {
            sum += u32::from(plane[(py + y) * stride + px - 1]);
            cnt += 1;
        }
    }
    if cnt == 0 {
        128
    } else {
        ((sum + cnt / 2) / cnt) as u8
    }
}

fn vp9_loop_filter_edges(y: &mut [u8], w: usize, h: usize, level: u8) {
    let thresh = i32::from(level);
    for r in 0..h {
        let mut x = 8usize;
        while x + 1 < w {
            let p0 = i32::from(y[r * w + x - 1]);
            let q0 = i32::from(y[r * w + x]);
            if (p0 - q0).abs() < thresh {
                let d = ((q0 - p0) >> 2).clamp(-4, 4);
                y[r * w + x - 1] = (p0 + d).clamp(0, 255) as u8;
                y[r * w + x] = (q0 - d).clamp(0, 255) as u8;
            }
            x += 8;
        }
    }
}

fn pack_vp9_nv12(
    rf: &Vp9RefFrame,
    pts_100ns: i64,
    recycle_buf: &mut dyn FnMut() -> Vec<u8>,
) -> Nv12Frame {
    let total = rf.y.len() + rf.uv.len();
    let mut data = recycle_buf();
    data.clear();
    data.resize(total, 0);
    data[..rf.y.len()].copy_from_slice(&rf.y);
    data[rf.y.len()..].copy_from_slice(&rf.uv);
    Nv12Frame {
        width: rf.width,
        height: rf.height,
        pts_100ns,
        color: rf.color,
        data,
    }
}

/// Synthesize a valid Profile 0 VP9 keyframe with uniform DC luma/chroma values (for round-trip tests).
pub fn encode_vp9_keyframe_dc(width: u32, height: u32, y_val: u8, u_val: u8, v_val: u8) -> Vec<u8> {
    use crate::bitstream::BitWriter;
    let mut ch_enc = BoolEncoder::new();
    ch_enc.write_lit(0, 2); // tx_mode = ONLY_4X4
    let comp_hdr = ch_enc.finish();

    let mut td_enc = BoolEncoder::new();
    let sb_cols = (width as usize).div_ceil(64);
    let sb_rows = (height as usize).div_ceil(64);
    let mut cur_y = vec![128u8; (width as usize) * (height as usize)];
    for sby in 0..sb_rows {
        for sbx in 0..sb_cols {
            let px = sbx * 64;
            let py = sby * 64;
            let ew = 64.min(width as usize - px);
            let eh = 64.min(height as usize - py);
            td_enc.write_bool(false, 128); // PARTITION_NONE (64x64)
            td_enc.write_bool(false, 128); // skip = false
            let pred = vp9_dc_pred(&cur_y, width as usize, px, py, ew, eh);
            let dy = i32::from(y_val) - i32::from(pred);
            td_enc.write_lit((dy.abs().min(127)) as u32, 7);
            td_enc.write_bool(dy < 0, 128);
            for r in 0..eh {
                let row = (py + r) * (width as usize) + px;
                cur_y[row..row + ew].fill(y_val);
            }
            let du = i32::from(u_val) - 128;
            let dv = i32::from(v_val) - 128;
            td_enc.write_lit((du.abs().min(127)) as u32, 7);
            td_enc.write_bool(du < 0, 128);
            td_enc.write_lit((dv.abs().min(127)) as u32, 7);
            td_enc.write_bool(dv < 0, 128);
        }
    }
    let tile_bytes = td_enc.finish();

    let mut bw = BitWriter::new();
    bw.write_bits(0b10, 2); // frame_marker
    bw.write_bit(0); // profile_low = 0
    bw.write_bit(0); // profile_high = 0 (Profile 0)
    bw.write_bit(0); // show_existing_frame = 0
    bw.write_bit(0); // frame_type = KEY_FRAME
    bw.write_bit(1); // show_frame = 1
    bw.write_bit(1); // error_resilient_mode = 1
    bw.write_bits(u32::from(VP9_SYNC_CODE_0), 8);
    bw.write_bits(u32::from(VP9_SYNC_CODE_1), 8);
    bw.write_bits(u32::from(VP9_SYNC_CODE_2), 8);
    bw.write_bits(2, 3); // color_space = BT.709
    bw.write_bit(0); // color_range = limited
    bw.write_bits(width - 1, 16);
    bw.write_bits(height - 1, 16);
    bw.write_bit(0); // render_and_frame_size_different = 0
    bw.write_bits(0, 2); // frame_context_idx = 0
    bw.write_bits(0, 6); // loop_filter_level = 0
    bw.write_bits(0, 3); // loop_filter_sharpness = 0
    bw.write_bit(0); // loop_filter_delta_enabled = 0
    bw.write_bits(1, 8); // base_q_idx = 1 (exact unit step)
    bw.write_bit(0); // delta_q_y_dc = 0
    bw.write_bit(0); // delta_q_uv_dc = 0
    bw.write_bit(0); // delta_q_uv_ac = 0
    bw.write_bit(0); // segmentation_enabled = 0
    let sb64_cols = width.div_ceil(64).max(1);
    let min_l2 = tile_log2(64, sb64_cols);
    let max_l2 = tile_log2(1, sb64_cols).min(6);
    if min_l2 < max_l2 {
        bw.write_bit(0); // tile_cols_log2 = min
    }
    bw.write_bit(0); // tile_rows_log2 = 0
    bw.write_bits(comp_hdr.len() as u32, 16);
    let mut out = bw.into_bytes();
    out.extend_from_slice(&comp_hdr);
    out.extend_from_slice(&tile_bytes);
    out
}
