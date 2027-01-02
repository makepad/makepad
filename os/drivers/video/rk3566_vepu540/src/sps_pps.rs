//! The stream's parameter sets, which the host writes, and a reader for the slice header, which the
//! encoder writes. Both must agree with the syntax registers in [`crate::regs`].

use crate::encoder::{ColourRange, PicSize};

/// The encoder's pic_init_qp. The QP of a picture goes into its slice header.
pub const INIT_QP: u8 = 26;
const LOG2_MAX_FRAME_NUM: u32 = 8;
const LOG2_MAX_ORDER_COUNT: u32 = 8;
/// The fields of [`crate::regs::SPS_VALUES`]: both widths, and direct 8x8 inference.
pub(crate) const SPS_WORD: u32 = (LOG2_MAX_FRAME_NUM - 4) | 1 << 4 | (LOG2_MAX_ORDER_COUNT - 4) << 5;
/// The fields of [`crate::regs::PPS_VALUES`]: the initial QP, and deblocking fields in the slice header.
pub(crate) const PPS_WORD: u32 = (INIT_QP as u32) << 7 | 1 << 24;

/// More than both parameter sets take at any size.
const SETS_BYTES: usize = 48;

/// Writes NAL units, each with its start code and emulation prevention.
struct NalWriter {
    bytes: [u8; SETS_BYTES],
    len: usize,
    /// The bits of the next byte, and their count.
    partial: u8,
    used: u32,
    /// Zero bytes in a row at the end of the current NAL unit.
    zeros: u32,
}

impl NalWriter {
    fn push(&mut self, byte: u8) {
        self.bytes[self.len] = byte;
        self.len += 1;
    }

    fn start(&mut self, header: u8) {
        for byte in [0, 0, 0, 1, header] {
            self.push(byte);
        }
        self.zeros = 0;
    }

    fn u(&mut self, count: u32, value: u32) {
        for shift in (0..count).rev() {
            self.partial = self.partial << 1 | (value >> shift & 1) as u8;
            self.used += 1;
            if self.used == 8 {
                let byte = core::mem::take(&mut self.partial);
                self.used = 0;
                if self.zeros == 2 && byte <= 3 {
                    self.push(3);
                    self.zeros = 0;
                }
                self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
                self.push(byte);
            }
        }
    }

    fn flag(&mut self, value: bool) {
        self.u(1, value.into());
    }

    fn ue(&mut self, value: u32) {
        let code = value + 1;
        let bits = code.ilog2();
        self.u(bits, 0);
        self.u(bits + 1, code);
    }

    /// The stop bit, then zeros up to a whole byte.
    fn finish(&mut self) {
        self.u(1, 1);
        while self.used != 0 {
            self.u(1, 0);
        }
    }
}

/// An SPS and a PPS with their start codes, to go before an IDR.
#[derive(Clone, Copy, Debug)]
pub struct ParameterSets {
    bytes: [u8; SETS_BYTES],
    len: usize,
}

impl ParameterSets {
    /// Constrained Baseline, level 3.1.
    pub fn new(size: PicSize, range: ColourRange) -> Self {
        let mut w = NalWriter { bytes: [0; SETS_BYTES], len: 0, partial: 0, used: 0, zeros: 0 };
        w.start(0x67);
        w.u(8, 66); // profile
        w.u(8, 0xc0); // constraint sets 0 and 1
        w.u(8, 31); // level
        w.ue(0); // SPS ID
        w.ue(LOG2_MAX_FRAME_NUM - 4);
        w.ue(0); // pic_order_cnt_type
        w.ue(LOG2_MAX_ORDER_COUNT - 4);
        w.ue(1); // one reference picture
        w.flag(false); // no gaps in frame_num
        w.ue(size.width() / 16 - 1);
        w.ue(size.coded_height() / 16 - 1);
        w.flag(true); // frames only
        w.flag(true); // direct 8x8 inference
        let bottom = size.fill();
        w.flag(bottom != 0);
        if bottom != 0 {
            // The crop at the left, right, top and bottom, in units of two pixels.
            for edge in [0, 0, 0, bottom / 2] {
                w.ue(edge);
            }
        }
        w.flag(true); // VUI
        w.flag(false); // aspect ratio
        w.flag(false); // overscan
        w.flag(true); // video signal:
        w.u(3, 5); // unspecified format
        w.flag(range == ColourRange::Full);
        w.flag(false); // colour description
        w.flag(false); // chroma location
        w.flag(false); // timing
        w.flag(false); // NAL HRD
        w.flag(false); // VCL HRD
        w.flag(false); // pic_struct
        w.flag(true); // bitstream restriction:
        w.flag(true); // vectors over picture boundaries
        w.ue(0); // no bound on bytes per picture
        w.ue(0); // no bound on bits per macroblock
        w.ue(13); // log2 of the longest vector, across and down
        w.ue(11);
        w.ue(0); // nothing is reordered, so each picture can be shown at once
        w.ue(1); // one picture buffered
        w.finish();

        w.start(0x68);
        w.ue(0); // PPS ID
        w.ue(0); // SPS ID
        w.flag(false); // CAVLC
        w.flag(false); // no bottom field order
        w.ue(0); // one slice group
        w.ue(0); // one reference in list 0
        w.ue(0); // and in list 1
        w.flag(false); // no weighted prediction
        w.u(2, 0);
        w.ue(0); // INIT_QP - 26
        w.ue(0); // QS
        w.ue(0); // chroma QP offset
        w.flag(true); // deblocking fields in the slice header
        w.flag(false); // unconstrained intra prediction
        w.flag(false); // no redundant pictures
        w.finish();
        Self { bytes: w.bytes, len: w.len }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

const _: () = assert!(INIT_QP == 26);

/// Bytes of the start code that `stream` begins with: 4, 3 or none.
pub fn start_code(stream: &[u8]) -> Option<usize> {
    match stream {
        [0, 0, 0, 1, ..] => Some(4),
        [0, 0, 1, ..] => Some(3),
        _ => None,
    }
}

/// The header of an IDR's slice, read with the widths of [`ParameterSets`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdrSliceHeader {
    pub first_macroblock: u32,
    /// 2, or 7 if all slices of the picture are of this type.
    pub slice_type: u32,
    pub pps_id: u32,
    pub frame_num: u32,
    pub idr_pic_id: u32,
    pub order_count: u32,
    /// The flags no_output_of_prior_pics and long_term_reference.
    pub marking: u32,
    pub qp: i32,
    pub deblocking_off: u32,
    pub alpha_offset: i32,
    pub beta_offset: i32,
}

/// Reads bits and skips the emulation prevention bytes.
struct BitReader<'a> {
    bytes: &'a [u8],
    at: usize,
    bit: u32,
    zeros: u32,
}

impl BitReader<'_> {
    fn u(&mut self, count: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            if self.bit == 0 && self.zeros == 2 && self.bytes.get(self.at) == Some(&3) {
                self.at += 1;
                self.zeros = 0;
            }
            let byte = *self.bytes.get(self.at)?;
            value = value << 1 | u32::from(byte >> (7 - self.bit) & 1);
            self.bit += 1;
            if self.bit == 8 {
                self.bit = 0;
                self.at += 1;
                self.zeros = if byte == 0 { self.zeros + 1 } else { 0 };
            }
        }
        Some(value)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut bits = 0;
        while self.u(1)? == 0 {
            bits += 1;
            if bits > 16 {
                return None;
            }
        }
        Some((1 << bits | self.u(bits)?) - 1)
    }

    fn se(&mut self) -> Option<i32> {
        let code = self.ue()? as i32;
        Some(if code & 1 == 1 { (code + 1) / 2 } else { -(code / 2) })
    }
}

impl IdrSliceHeader {
    /// Reads the start of `stream`. `None` if that is no IDR slice of the highest reference priority.
    pub fn read(stream: &[u8]) -> Option<Self> {
        let (&0x65, slice) = stream[start_code(stream)?..].split_first()? else { return None };
        let mut r = BitReader { bytes: slice, at: 0, bit: 0, zeros: 0 };
        // Evaluated in this order, which is the order in the stream.
        Some(Self {
            first_macroblock: r.ue()?,
            slice_type: r.ue()?,
            pps_id: r.ue()?,
            frame_num: r.u(LOG2_MAX_FRAME_NUM)?,
            idr_pic_id: r.ue()?,
            order_count: r.u(LOG2_MAX_ORDER_COUNT)?,
            marking: r.u(2)?,
            qp: i32::from(INIT_QP) + r.se()?,
            deblocking_off: r.ue()?,
            alpha_offset: r.se()?,
            beta_offset: r.se()?,
        })
    }

    /// Whether this is the header that the registers ask for in a picture's first slice. With another pic_order_cnt_type in the
    /// hardware's header the order count is missing, and the fields from there on do not fit.
    pub fn matches(&self, idr_pic_id: u32, qp: u8) -> bool {
        let slice_type = if self.slice_type == 7 { 7 } else { 2 };
        *self
            == Self {
                first_macroblock: 0,
                slice_type,
                pps_id: 0,
                frame_num: 0,
                idr_pic_id,
                order_count: 0,
                marking: 0,
                qp: qp.into(),
                deblocking_off: 0,
                alpha_offset: 0,
                beta_offset: 0,
            }
    }
}
