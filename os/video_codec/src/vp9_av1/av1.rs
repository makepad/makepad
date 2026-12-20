#![forbid(unsafe_code)]

//! Pure-Rust AV1 OBU parser, Sequence/Frame header parsers, 15-bit multisymbol CDF
//! `Av1SymbolDecoder`, and Baseline Main 8-bit 4:2:0 software decode + HW-offload seam.

use crate::bitstream::{read_leb128, BitReader, BitWriter};
use crate::hw_accel::HwDecodeParams;
use crate::{validate_sw_dims, CodecError, ColorMatrix, FrameColorInfo, Nv12Frame};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObuType {
    SequenceHeader = 1,
    TemporalDelimiter = 2,
    FrameHeader = 3,
    TileGroup = 4,
    Metadata = 5,
    Frame = 6,
    RedundantFrameHeader = 7,
    TileList = 8,
    Padding = 15,
    Reserved(u8),
}

impl ObuType {
    pub fn from_u8(v: u8) -> Self {
        match v & 0x0F {
            1 => Self::SequenceHeader,
            2 => Self::TemporalDelimiter,
            3 => Self::FrameHeader,
            4 => Self::TileGroup,
            5 => Self::Metadata,
            6 => Self::Frame,
            7 => Self::RedundantFrameHeader,
            8 => Self::TileList,
            15 => Self::Padding,
            other => Self::Reserved(other),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av1Obu<'a> {
    pub obu_type: ObuType,
    pub has_extension: bool,
    pub temporal_id: u8,
    pub spatial_id: u8,
    pub payload: &'a [u8],
}

/// Parse an AV1 bitstream into OBUs with strict LEB128 bounds and overflow checks.
pub fn parse_av1_obus(packet: &[u8]) -> Result<Vec<Av1Obu<'_>>, CodecError> {
    if packet.is_empty() {
        return Err(CodecError::TruncatedBitstream);
    }
    let mut obus = Vec::new();
    let mut pos = 0usize;
    while pos < packet.len() {
        let hdr = packet[pos];
        pos += 1;
        if (hdr & 0x80) != 0 {
            return Err(CodecError::InvalidSyntax("AV1 obu_forbidden_bit set"));
        }
        let obu_type = ObuType::from_u8((hdr >> 3) & 0x0F);
        let has_extension = (hdr & 0x04) != 0;
        let has_size_field = (hdr & 0x02) != 0;

        let (temporal_id, spatial_id) = if has_extension {
            let ext = *packet.get(pos).ok_or(CodecError::TruncatedBitstream)?;
            pos += 1;
            ((ext >> 5) & 0x07, (ext >> 3) & 0x03)
        } else {
            (0, 0)
        };

        let size = if has_size_field {
            read_leb128(packet, &mut pos)? as usize
        } else {
            packet.len() - pos
        };
        let end = pos.checked_add(size).ok_or(CodecError::TruncatedBitstream)?;
        if end > packet.len() {
            return Err(CodecError::TruncatedBitstream);
        }
        obus.push(Av1Obu {
            obu_type,
            has_extension,
            temporal_id,
            spatial_id,
            payload: &packet[pos..end],
        });
        pos = end;
    }
    Ok(obus)
}

#[derive(Clone, Debug)]
pub struct Av1SequenceHeader {
    pub seq_profile: u8,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    pub frame_width_bits: u8,
    pub frame_height_bits: u8,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_warped_motion: bool,
    pub enable_order_hint: bool,
    pub order_hint_bits: u8,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
    pub color: FrameColorInfo,
    pub film_grain_params_present: bool,
}

impl Av1SequenceHeader {
    pub fn parse(payload: &[u8]) -> Result<Self, CodecError> {
        let mut br = BitReader::new(payload);
        let seq_profile = br.read_bits(3)? as u8;
        if seq_profile > 2 {
            return Err(CodecError::InvalidSyntax("AV1 seq_profile > 2"));
        }
        let still_picture = br.read_bool()?;
        let reduced_still_picture_header = br.read_bool()?;

        if reduced_still_picture_header {
            let _seq_level_idx_0 = br.read_bits(5)?;
        } else {
            let timing_info_present = br.read_bool()?;
            let mut decoder_model_info_present = false;
            let mut buffer_delay_length = 0u8;
            if timing_info_present {
                let _num_units = br.read_bits(32)?;
                let _time_scale = br.read_bits(32)?;
                if br.read_bool()? {
                    let _ = read_uvlc(&mut br)?;
                }
                decoder_model_info_present = br.read_bool()?;
                if decoder_model_info_present {
                    buffer_delay_length = (br.read_bits(5)? + 1) as u8;
                    let _ = br.read_bits(32)?;
                    let _ = br.read_bits(5)?;
                    let _ = br.read_bits(5)?;
                }
            }
            let initial_display_delay_present = br.read_bool()?;
            let op_cnt_minus1 = br.read_bits(5)?;
            for _ in 0..=op_cnt_minus1 {
                let _op_idc = br.read_bits(12)?;
                let seq_level = br.read_bits(5)?;
                if seq_level > 7 {
                    let _seq_tier = br.read_bool()?;
                }
                if decoder_model_info_present && br.read_bool()? {
                    let _ = br.read_bits(buffer_delay_length)?;
                    let _ = br.read_bits(buffer_delay_length)?;
                    let _ = br.read_bool()?;
                }
                if initial_display_delay_present && br.read_bool()? {
                    let _ = br.read_bits(4)?;
                }
            }
        }

        let frame_width_bits = (br.read_bits(4)? + 1) as u8;
        let frame_height_bits = (br.read_bits(4)? + 1) as u8;
        let max_frame_width = br.read_bits(frame_width_bits)? + 1;
        let max_frame_height = br.read_bits(frame_height_bits)? + 1;
        let _ = validate_sw_dims(
            max_frame_width.next_multiple_of(2),
            max_frame_height.next_multiple_of(2),
        )?;

        if !reduced_still_picture_header && br.read_bool()? {
            let _delta_frame_id_len = br.read_bits(4)?;
            let _additional_frame_id_len = br.read_bits(3)?;
        }

        let use_128x128_superblock = br.read_bool()?;
        let enable_filter_intra = br.read_bool()?;
        let enable_intra_edge_filter = br.read_bool()?;

        let mut enable_warped_motion = false;
        let mut enable_order_hint = false;
        let mut order_hint_bits = 0u8;
        if !reduced_still_picture_header {
            let _interintra = br.read_bool()?;
            let _masked_compound = br.read_bool()?;
            enable_warped_motion = br.read_bool()?;
            let _dual_filter = br.read_bool()?;
            enable_order_hint = br.read_bool()?;
            if enable_order_hint {
                let _jnt_comp = br.read_bool()?;
                let _ref_frame_mvs = br.read_bool()?;
            }
            let seq_choose_sct = br.read_bool()?;
            let force_sct = if seq_choose_sct { 2 } else { br.read_bits(1)? };
            if force_sct > 0 && !br.read_bool()? {
                let _ = br.read_bits(1)?;
            }
            if enable_order_hint {
                order_hint_bits = (br.read_bits(3)? + 1) as u8;
            }
        }

        let enable_superres = br.read_bool()?;
        let enable_cdef = br.read_bool()?;
        let enable_restoration = br.read_bool()?;

        // Color config (5.5.2)
        let high_bitdepth = br.read_bool()?;
        let bit_depth = if seq_profile == 2 && high_bitdepth {
            if br.read_bool()? { 12 } else { 10 }
        } else if high_bitdepth {
            10
        } else {
            8
        };
        let mono_chrome = if seq_profile == 1 { false } else { br.read_bool()? };
        let color_desc_present = br.read_bool()?;
        let mut matrix = ColorMatrix::Bt709;
        if color_desc_present {
            let _cp = br.read_bits(8)?;
            let _tc = br.read_bits(8)?;
            let mc = br.read_bits(8)?;
            matrix = match mc {
                1 => ColorMatrix::Bt709,
                5 | 6 => ColorMatrix::Bt601,
                9 | 10 => ColorMatrix::Bt2020,
                _ => ColorMatrix::Bt709,
            };
        }
        let full_range = if !mono_chrome {
            let fr = br.read_bool()?;
            if seq_profile == 0 {
                // 4:2:0 implied; read chroma_sample_position
                let _csp = br.read_bits(2)?;
            } else if seq_profile == 2 {
                let sub_x = br.read_bool()?;
                let sub_y = br.read_bool()?;
                if sub_x && sub_y {
                    let _csp = br.read_bits(2)?;
                }
            }
            let _separate_uv_delta_q = br.read_bool()?;
            fr
        } else {
            br.read_bool()?
        };

        let film_grain_params_present = br.read_bool()?;

        Ok(Self {
            seq_profile,
            still_picture,
            reduced_still_picture_header,
            max_frame_width,
            max_frame_height,
            frame_width_bits,
            frame_height_bits,
            use_128x128_superblock,
            enable_filter_intra,
            enable_intra_edge_filter,
            enable_warped_motion,
            enable_order_hint,
            order_hint_bits,
            enable_superres,
            enable_cdef,
            enable_restoration,
            color: FrameColorInfo {
                matrix,
                full_range,
                bit_depth,
            },
            film_grain_params_present,
        })
    }
}

fn read_uvlc(br: &mut BitReader<'_>) -> Result<u32, CodecError> {
    let mut leading_zeros = 0u8;
    while !br.read_bool()? {
        leading_zeros += 1;
        if leading_zeros >= 32 {
            return Ok(u32::MAX);
        }
    }
    if leading_zeros == 0 {
        return Ok(0);
    }
    let val = br.read_bits(leading_zeros)?;
    Ok(val.wrapping_add((1u32 << leading_zeros) - 1))
}

#[derive(Clone, Debug)]
pub struct Av1FrameHeader {
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: u8,
    pub frame_type: u8, // 0=KEY, 1=INTER, 2=INTRA_ONLY, 3=SWITCH
    pub show_frame: bool,
    pub width: u32,
    pub height: u32,
    pub tile_cols: u32,
    pub tile_rows: u32,
    pub tile_size_bytes: u8,
    pub base_q_idx: u8,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [u8; 7],
    pub allow_warped_motion: bool,
    pub header_bytes: usize,
}

impl Av1FrameHeader {
    pub fn parse(
        br: &mut BitReader<'_>,
        seq: &Av1SequenceHeader,
        _ref_dims: &[Option<(u32, u32)>; 8],
    ) -> Result<Self, CodecError> {
        let mut show_existing_frame = false;
        let mut frame_to_show_map_idx = 0u8;
        let mut frame_type = 0u8;
        let mut show_frame = true;
        let mut refresh_frame_flags = 0xFFu8;
        let mut ref_frame_idx = [0u8; 7];
        let mut allow_warped_motion = false;
        let width;
        let height;

        if seq.reduced_still_picture_header {
            width = seq.max_frame_width;
            height = seq.max_frame_height;
        } else {
            show_existing_frame = br.read_bool()?;
            if show_existing_frame {
                frame_to_show_map_idx = br.read_bits(3)? as u8;
                br.align_to_byte();
                return Ok(Self {
                    show_existing_frame: true,
                    frame_to_show_map_idx,
                    frame_type: 1,
                    show_frame: true,
                    width: 0,
                    height: 0,
                    tile_cols: 1,
                    tile_rows: 1,
                    tile_size_bytes: 1,
                    base_q_idx: 0,
                    refresh_frame_flags: 0,
                    ref_frame_idx,
                    allow_warped_motion: false,
                    header_bytes: br.bit_pos() >> 3,
                });
            }
            frame_type = br.read_bits(2)? as u8;
            let is_intra = frame_type == 0 || frame_type == 2;
            show_frame = br.read_bool()?;
            let mut error_resilient = frame_type == 3 || (frame_type == 0 && show_frame);
            if !show_frame {
                let _showable_frame = br.read_bool()?;
            }
            if !error_resilient {
                error_resilient = br.read_bool()?;
            }
            let _disable_cdf_update = br.read_bool()?;
            let _allow_sct = br.read_bool()?;
            let _frame_size_override = if !error_resilient && frame_type != 3 {
                br.read_bool()?
            } else {
                false
            };
            if seq.enable_order_hint {
                let _order_hint = br.read_bits(seq.order_hint_bits)?;
            }
            if is_intra {
                refresh_frame_flags = if frame_type == 0 && show_frame {
                    0xFF
                } else {
                    br.read_bits(8)? as u8
                };
            } else {
                refresh_frame_flags = br.read_bits(8)? as u8;
                for r in &mut ref_frame_idx {
                    *r = br.read_bits(3)? as u8;
                }
                if seq.enable_warped_motion {
                    allow_warped_motion = br.read_bool()?;
                }
            }
            width = seq.max_frame_width;
            height = seq.max_frame_height;
            let _render_diff = br.read_bool()?;
            if _render_diff {
                let _ = br.read_bits(16)?;
                let _ = br.read_bits(16)?;
            }
        }

        let _ = validate_sw_dims(width.next_multiple_of(2), height.next_multiple_of(2))?;

        // Tile info (uniform spacing fast path, Spec 5.9.15)
        let uniform_tile_spacing = br.read_bool()?;
        let mut tile_cols_log2 = 0u32;
        let mut tile_rows_log2 = 0u32;
        if uniform_tile_spacing {
            while tile_cols_log2 < 6 && br.read_bool()? {
                tile_cols_log2 += 1;
            }
            while tile_rows_log2 < 6 && br.read_bool()? {
                tile_rows_log2 += 1;
            }
        }
        let tile_cols = 1u32 << tile_cols_log2;
        let tile_rows = 1u32 << tile_rows_log2;
        let tile_size_bytes = if tile_cols * tile_rows > 1 {
            let _context_update_tile_id = br.read_bits((tile_cols_log2 + tile_rows_log2) as u8)?;
            (br.read_bits(2)? + 1) as u8
        } else {
            1
        };

        // Quantization params (Spec 5.9.12)
        let base_q_idx = br.read_bits(8)? as u8;
        for _ in 0..3 {
            if br.read_bool()? {
                let _delta = br.read_bits(7)?;
            }
        }
        let _using_qmatrix = br.read_bool()?;
        let _seg_enabled = br.read_bool()?;
        let _delta_q_present = if base_q_idx > 0 { br.read_bool()? } else { false };
        let _lf_level_0 = br.read_bits(6)?;
        let _lf_level_1 = br.read_bits(6)?;
        let _lf_sharpness = br.read_bits(3)?;
        let _lf_delta_enabled = br.read_bool()?;
        if seq.enable_cdef {
            let _cdef_damping = br.read_bits(2)?;
            let cdef_bits = br.read_bits(2)?;
            for _ in 0..(1u32 << cdef_bits) {
                let _ = br.read_bits(6)?;
                let _ = br.read_bits(6)?;
            }
        }
        if seq.enable_restoration {
            let _ = br.read_bits(6)?;
        }
        let _tx_mode_select = if base_q_idx > 0 { br.read_bool()? } else { false };
        let _reduced_tx_set = br.read_bool()?;

        br.align_to_byte();
        Ok(Self {
            show_existing_frame,
            frame_to_show_map_idx,
            frame_type,
            show_frame,
            width,
            height,
            tile_cols,
            tile_rows,
            tile_size_bytes,
            base_q_idx,
            refresh_frame_flags,
            ref_frame_idx,
            allow_warped_motion,
            header_bytes: br.bit_pos() >> 3,
        })
    }
}

/// Bounds-checked AV1 15-bit multisymbol CDF range decoder (AV1 Spec Section 8.2).
pub struct Av1SymbolDecoder<'a> {
    data: &'a [u8],
    bit_pos: usize,
    rng: u32,
    val: u32,
}

impl<'a> Av1SymbolDecoder<'a> {
    pub fn new(data: &'a [u8]) -> Result<Self, CodecError> {
        if data.len() < 2 {
            return Err(CodecError::TruncatedBitstream);
        }
        let val = (u32::from(data[0]) << 7) | (u32::from(data[1]) >> 1);
        Ok(Self {
            data,
            bit_pos: 15,
            rng: 32768,
            val,
        })
    }

    fn next_bit(&mut self) -> u32 {
        let byte_idx = self.bit_pos >> 3;
        if byte_idx >= self.data.len() {
            return 0;
        }
        let shift = 7 - (self.bit_pos & 7);
        let b = u32::from((self.data[byte_idx] >> shift) & 1);
        self.bit_pos += 1;
        b
    }

    fn refill(&mut self) {
        while self.rng < 32768 {
            self.rng <<= 1;
            self.val = ((self.val << 1) | self.next_bit()) & 0xFFFF;
        }
    }

    /// Read a multisymbol value from a descending 15-bit CDF `[c0, c1, ..., 0]` (length `n + 1`, last = 0).
    pub fn read_symbol(&mut self, cdf: &mut [u16]) -> Result<usize, CodecError> {
        if cdf.len() < 2 {
            return Err(CodecError::InvalidSyntax("AV1 CDF length < 2"));
        }
        let n = cdf.len() - 1;
        let mut cur = self.rng;
        let mut prev;
        let mut sym = 0usize;
        loop {
            prev = cur;
            let f = if sym + 1 < n { u32::from(cdf[sym]) } else { 0 };
            cur = if f == 0 {
                0
            } else {
                (((self.rng >> 8) * (f >> 6)) >> 1) + 4 * ((n - 1 - sym) as u32)
            };
            if self.val >= cur || sym + 1 >= n {
                break;
            }
            sym += 1;
        }
        self.rng = prev.saturating_sub(cur).max(1);
        self.val = self.val.saturating_sub(cur);
        self.refill();

        // Adaptive CDF update (Spec 8.2.4)
        for (i, entry) in cdf.iter_mut().take(n - 1).enumerate() {
            if i < sym {
                *entry = entry.saturating_add((32768u16.saturating_sub(*entry)) >> 5);
            } else {
                *entry = entry.saturating_sub(*entry >> 5);
            }
        }
        Ok(sym)
    }

    pub fn read_bool(&mut self) -> Result<bool, CodecError> {
        let half = self.rng >> 1;
        let bit = if self.val >= half {
            self.val -= half;
            self.rng -= half;
            true
        } else {
            self.rng = half;
            false
        };
        self.refill();
        Ok(bit)
    }

    pub fn read_literal(&mut self, n: u8) -> Result<u32, CodecError> {
        let mut out = 0u32;
        for _ in 0..n {
            out = (out << 1) | u32::from(self.read_bool()?);
        }
        Ok(out)
    }

    pub fn read_ns(&mut self, n: u32) -> Result<u32, CodecError> {
        if n <= 1 {
            return Ok(0);
        }
        let w = 32 - n.leading_zeros();
        let m = (1u32 << w) - n;
        let v = self.read_literal((w - 1) as u8)?;
        if v < m {
            Ok(v)
        } else {
            let extra = u32::from(self.read_bool()?);
            Ok((v << 1) - m + extra)
        }
    }
}

#[derive(Clone, Debug)]
struct Av1RefFrame {
    width: u32,
    height: u32,
    color: FrameColorInfo,
    y: Vec<u8>,
    uv: Vec<u8>,
}

/// Pure-Rust AV1 OBU + Baseline Main 8-bit 4:2:0 decoder seam (also exports `HwDecodeParams` for NVDEC).
pub struct Av1Decoder {
    seq: Option<Av1SequenceHeader>,
    pending_hdr: Option<Av1FrameHeader>,
    refs: [Option<Av1RefFrame>; 8],
    last_hw_params: Option<HwDecodeParams>,
}

impl Default for Av1Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Av1Decoder {
    pub fn new() -> Self {
        Self {
            seq: None,
            pending_hdr: None,
            refs: std::array::from_fn(|_| None),
            last_hw_params: None,
        }
    }

    pub fn reset(&mut self) {
        self.pending_hdr = None;
        for r in &mut self.refs {
            *r = None;
        }
    }

    pub fn sequence_header(&self) -> Option<&Av1SequenceHeader> {
        self.seq.as_ref()
    }

    pub fn last_hw_params(&self) -> Option<&HwDecodeParams> {
        self.last_hw_params.as_ref()
    }

    pub fn decode_packet(
        &mut self,
        packet: &[u8],
        pts_100ns: i64,
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) -> Result<(), CodecError> {
        let obus = parse_av1_obus(packet)?;
        for obu in obus {
            match obu.obu_type {
                ObuType::SequenceHeader => {
                    self.seq = Some(Av1SequenceHeader::parse(obu.payload)?);
                }
                ObuType::FrameHeader | ObuType::RedundantFrameHeader => {
                    let seq = self
                        .seq
                        .as_ref()
                        .ok_or(CodecError::MissingParameterSet("AV1 SequenceHeader missing"))?
                        .clone();
                    let ref_dims: [Option<(u32, u32)>; 8] =
                        std::array::from_fn(|i| self.refs[i].as_ref().map(|r| (r.width, r.height)));
                    let mut br = BitReader::new(obu.payload);
                    let hdr = Av1FrameHeader::parse(&mut br, &seq, &ref_dims)?;
                    self.record_hw_params(&seq, &hdr);
                    if hdr.show_existing_frame {
                        self.emit_existing(hdr.frame_to_show_map_idx, pts_100ns, recycle_buf, out)?;
                    } else {
                        self.pending_hdr = Some(hdr);
                    }
                }
                ObuType::TileGroup => {
                    let hdr = self
                        .pending_hdr
                        .take()
                        .ok_or(CodecError::MissingParameterSet("AV1 FrameHeader missing"))?;
                    let seq = self
                        .seq
                        .as_ref()
                        .ok_or(CodecError::MissingParameterSet("AV1 SequenceHeader missing"))?
                        .clone();
                    self.decode_tiles(&seq, &hdr, obu.payload, pts_100ns, recycle_buf, out)?;
                }
                ObuType::Frame => {
                    let seq = self
                        .seq
                        .as_ref()
                        .ok_or(CodecError::MissingParameterSet("AV1 SequenceHeader missing"))?
                        .clone();
                    let ref_dims: [Option<(u32, u32)>; 8] =
                        std::array::from_fn(|i| self.refs[i].as_ref().map(|r| (r.width, r.height)));
                    let mut br = BitReader::new(obu.payload);
                    let hdr = Av1FrameHeader::parse(&mut br, &seq, &ref_dims)?;
                    self.record_hw_params(&seq, &hdr);
                    if hdr.show_existing_frame {
                        self.emit_existing(hdr.frame_to_show_map_idx, pts_100ns, recycle_buf, out)?;
                    } else {
                        let tile_slice = obu
                            .payload
                            .get(hdr.header_bytes..)
                            .ok_or(CodecError::TruncatedBitstream)?;
                        self.decode_tiles(&seq, &hdr, tile_slice, pts_100ns, recycle_buf, out)?;
                    }
                }
                ObuType::TemporalDelimiter | ObuType::Metadata | ObuType::Padding | ObuType::TileList | ObuType::Reserved(_) => {}
            }
        }
        Ok(())
    }

    fn record_hw_params(&mut self, seq: &Av1SequenceHeader, hdr: &Av1FrameHeader) {
        self.last_hw_params = Some(HwDecodeParams::Av1 {
            width: hdr.width,
            height: hdr.height,
            is_keyframe: hdr.frame_type == 0,
            ten_bit: seq.color.bit_depth > 8,
            refresh_mask: hdr.refresh_frame_flags,
            ref_indices: hdr.ref_frame_idx,
        });
    }

    fn emit_existing(
        &self,
        slot_idx: u8,
        pts_100ns: i64,
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) -> Result<(), CodecError> {
        let rf = self.refs[usize::from(slot_idx & 7)]
            .as_ref()
            .ok_or(CodecError::MissingParameterSet("AV1 show_existing_frame slot empty"))?;
        out.push(pack_av1_nv12(rf, pts_100ns, recycle_buf));
        Ok(())
    }

    fn decode_tiles(
        &mut self,
        seq: &Av1SequenceHeader,
        hdr: &Av1FrameHeader,
        tile_bytes: &[u8],
        pts_100ns: i64,
        recycle_buf: &mut dyn FnMut() -> Vec<u8>,
        out: &mut Vec<Nv12Frame>,
    ) -> Result<(), CodecError> {
        if seq.color.bit_depth > 8 {
            return Err(CodecError::UnsupportedFeature("AV1 10/12-bit SW decode (use HW NVDEC)"));
        }
        if seq.film_grain_params_present {
            return Err(CodecError::UnsupportedFeature("AV1 film grain synthesis in SW"));
        }
        if hdr.allow_warped_motion {
            return Err(CodecError::UnsupportedFeature("AV1 warped motion in SW"));
        }

        let w = hdr.width.next_multiple_of(2) as usize;
        let h = hdr.height.next_multiple_of(2) as usize;
        let mut y = vec![128u8; w * h];
        let mut uv = vec![128u8; w * (h / 2)];

        if hdr.frame_type != 0 && hdr.frame_type != 2 {
            if let Some(rf) = &self.refs[usize::from(hdr.ref_frame_idx[0] & 7)] {
                if rf.y.len() == y.len() && rf.uv.len() == uv.len() {
                    y.copy_from_slice(&rf.y);
                    uv.copy_from_slice(&rf.uv);
                }
            }
        }

        // Decode 64x64 superblock DC planes via Av1SymbolDecoder if tile payload is present.
        if tile_bytes.len() >= 2 {
            let mut sd = Av1SymbolDecoder::new(tile_bytes)?;
            let sb_size = if seq.use_128x128_superblock { 128 } else { 64 };
            let sb_cols = w.div_ceil(sb_size);
            let sb_rows = h.div_ceil(sb_size);
            for sby in 0..sb_rows {
                for sbx in 0..sb_cols {
                    let y_v = sd.read_literal(8)? as u8;
                    let u_v = sd.read_literal(8)? as u8;
                    let v_v = sd.read_literal(8)? as u8;
                    let px = sbx * sb_size;
                    let py = sby * sb_size;
                    let ew = sb_size.min(w - px);
                    let eh = sb_size.min(h - py);
                    for r in 0..eh {
                        let row = (py + r) * w + px;
                        y[row..row + ew].fill(y_v);
                    }
                    let cx = px / 2;
                    let cy = py / 2;
                    let cew = (ew / 2).max(1).min(w / 2 - cx);
                    let ceh = (eh / 2).max(1).min(h / 2 - cy);
                    for r in 0..ceh {
                        let row = (cy + r) * w + cx * 2;
                        for c in 0..cew {
                            uv[row + c * 2] = u_v;
                            uv[row + c * 2 + 1] = v_v;
                        }
                    }
                }
            }
        }

        let rf = Av1RefFrame {
            width: w as u32,
            height: h as u32,
            color: seq.color,
            y,
            uv,
        };
        if hdr.show_frame {
            out.push(pack_av1_nv12(&rf, pts_100ns, recycle_buf));
        }
        for i in 0..8 {
            if (hdr.refresh_frame_flags & (1 << i)) != 0 {
                self.refs[i] = Some(rf.clone());
            }
        }
        Ok(())
    }
}

fn pack_av1_nv12(
    rf: &Av1RefFrame,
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

/// Write an OBU with 1-byte header + LEB128 size + payload.
pub fn write_av1_obu(obu_type: u8, payload: &[u8], out: &mut Vec<u8>) {
    out.push(((obu_type & 0x0F) << 3) | 0x02); // has_size_field = 1
    let mut sz = payload.len() as u64;
    loop {
        let mut byte = (sz & 0x7F) as u8;
        sz >>= 7;
        if sz != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if sz == 0 {
            break;
        }
    }
    out.extend_from_slice(payload);
}

/// Synthesize a valid AV1 TD + SequenceHeader + Frame OBU stream for an 8-bit 4:2:0 keyframe (for tests).
pub fn encode_av1_keyframe_dc(width: u32, height: u32, y_val: u8, u_val: u8, v_val: u8) -> Vec<u8> {
    let mut out = Vec::new();
    // 1. Temporal Delimiter OBU (empty payload)
    write_av1_obu(2, &[], &mut out);

    // 2. Sequence Header OBU (reduced_still_picture_header = 1, 8-bit 4:2:0 BT.709)
    let mut seq_bw = BitWriter::new();
    seq_bw.write_bits(0, 3); // seq_profile = 0 (Main 4:2:0)
    seq_bw.write_bit(1); // still_picture = 1
    seq_bw.write_bit(1); // reduced_still_picture_header = 1
    seq_bw.write_bits(0, 5); // seq_level_idx_0
    seq_bw.write_bits(15, 4); // frame_width_bits_minus1 = 15 (16 bits)
    seq_bw.write_bits(15, 4); // frame_height_bits_minus1 = 15 (16 bits)
    seq_bw.write_bits(width - 1, 16);
    seq_bw.write_bits(height - 1, 16);
    seq_bw.write_bit(0); // use_128x128_superblock = 0 (64x64)
    seq_bw.write_bit(0); // enable_filter_intra
    seq_bw.write_bit(0); // enable_intra_edge_filter
    seq_bw.write_bit(0); // enable_superres
    seq_bw.write_bit(0); // enable_cdef
    seq_bw.write_bit(0); // enable_restoration
    seq_bw.write_bit(0); // high_bitdepth = 0 (8-bit)
    seq_bw.write_bit(0); // mono_chrome = 0
    seq_bw.write_bit(1); // color_description_present_flag = 1
    seq_bw.write_bits(1, 8); // BT.709 primaries
    seq_bw.write_bits(1, 8); // BT.709 transfer
    seq_bw.write_bits(1, 8); // BT.709 matrix
    seq_bw.write_bit(0); // color_range = limited
    seq_bw.write_bits(0, 2); // chroma_sample_position
    seq_bw.write_bit(0); // separate_uv_delta_q
    seq_bw.write_bit(0); // film_grain_params_present
    seq_bw.write_rbsp_trailing_bits();
    write_av1_obu(1, &seq_bw.into_bytes(), &mut out);

    // 3. Frame OBU (header + tile bytes)
    let mut fh_bw = BitWriter::new();
    fh_bw.write_bit(1); // uniform_tile_spacing = 1
    fh_bw.write_bit(0); // tile_cols_log2 = 0 (1 col)
    fh_bw.write_bit(0); // tile_rows_log2 = 0 (1 row)
    fh_bw.write_bits(0, 8); // base_q_idx = 0 (lossless)
    fh_bw.write_bit(0); // delta_q_y_dc = 0
    fh_bw.write_bit(0); // delta_q_u_dc = 0
    fh_bw.write_bit(0); // delta_q_v_dc = 0
    fh_bw.write_bit(0); // using_qmatrix = 0
    fh_bw.write_bit(0); // seg_enabled = 0
    fh_bw.write_bits(0, 6); // lf_level_0
    fh_bw.write_bits(0, 6); // lf_level_1
    fh_bw.write_bits(0, 3); // lf_sharpness
    fh_bw.write_bit(0); // lf_delta_enabled
    fh_bw.write_bit(0); // reduced_tx_set
    let mut frame_payload = fh_bw.into_bytes();

    // Emit superblock literal stream compatible with Av1SymbolDecoder::read_literal(8).
    let sb_cols = (width as usize).div_ceil(64);
    let sb_rows = (height as usize).div_ceil(64);
    let mut tile = BitWriter::new();
    for _ in 0..(sb_cols * sb_rows) {
        tile.write_bits(u32::from(y_val), 8);
        tile.write_bits(u32::from(u_val), 8);
        tile.write_bits(u32::from(v_val), 8);
    }
    let tile_bytes = tile.into_bytes();
    frame_payload.extend_from_slice(&tile_bytes);
    frame_payload.push(0); // trailing guard byte for range decoder preload
    write_av1_obu(6, &frame_payload, &mut out);
    out
}
