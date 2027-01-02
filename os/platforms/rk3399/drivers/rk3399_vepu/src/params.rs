//! The parameter sets of the stream (§3.8). The slice-header fields the hardware has no register
//! for are fixed, so the SPS and PPS must agree with them.

use crate::regs::{PicSize, INIT_QP};
use alloc::vec::Vec;

/// Appends bits to an RBSP, most significant first.
#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: u32,
}

impl Bits {
    fn u(&mut self, count: u32, value: u32) {
        for i in (0..count).rev() {
            if self.used % 8 == 0 {
                self.bytes.push(0);
            }
            let bit = (value >> i & 1) as u8;
            *self.bytes.last_mut().expect("a byte was pushed") |= bit << (7 - self.used % 8);
            self.used += 1;
        }
    }
    fn ue(&mut self, value: u32) {
        let v = value + 1;
        let len = 32 - v.leading_zeros();
        self.u(len - 1, 0);
        self.u(len, v);
    }
    fn se(&mut self, value: i32) {
        self.ue(if value > 0 { value as u32 * 2 - 1 } else { value.unsigned_abs() * 2 });
    }
    /// The stop bit, then the NAL with its start code and emulation prevention.
    fn finish(mut self, header: u8, out: &mut Vec<u8>) {
        self.u(1, 1);
        out.extend_from_slice(&[0, 0, 0, 1, header]);
        let mut zeros = 0;
        for b in self.bytes {
            if zeros == 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            out.push(b);
        }
    }
}

/// Appends the SPS and PPS that go before every IDR of a `size` stream.
pub fn write_parameter_sets(size: PicSize, out: &mut Vec<u8>) {
    let mut s = Bits::default();
    s.u(8, 66); // Baseline
    s.u(8, 0xc0); // constraint sets 0 and 1: Constrained Baseline
    s.u(8, 40); // level 4.0
    s.ue(0); // sps id
    s.ue(12); // frame_num is a 16-bit register field
    s.ue(2); // picture order count type 2: output order is decode order
    s.ue(1); // one reference picture
    s.u(1, 0); // no gaps in frame_num
    s.ue(size.mb_w() - 1);
    s.ue(size.mb_h() - 1);
    s.u(1, 1); // frames only
    s.u(1, 1); // direct 8x8 inference
    let (right, bottom) = size.spare();
    s.u(1, 1); // cropping, in units of two pixels
    s.ue(0);
    s.ue(right / 2);
    s.ue(0);
    s.ue(bottom / 2);
    s.u(1, 1); // VUI
    s.u(1, 0); // aspect ratio
    s.u(1, 0); // overscan
    s.u(1, 1); // video signal type:
    s.u(3, 5); // unspecified format
    s.u(1, 1); // full range: the conversion has no offset term
    s.u(1, 1); // BT.709 primaries, transfer and matrix
    s.u(8, 1);
    s.u(8, 1);
    s.u(8, 1);
    s.u(1, 0); // chroma location
    s.u(1, 0); // timing
    s.u(1, 0); // NAL HRD
    s.u(1, 0); // VCL HRD
    s.u(1, 0); // pic_struct
    s.u(1, 1); // bitstream restriction:
    s.u(1, 1); // vectors over picture boundaries
    s.ue(0); // no bytes-per-picture bound
    s.ue(0); // no bits-per-macroblock bound
    s.ue(10);
    s.ue(10);
    s.ue(0); // nothing is reordered
    s.ue(1); // one picture buffered
    s.finish(0x67, out);

    let mut p = Bits::default();
    p.ue(0); // pps id
    p.ue(0); // sps id
    p.u(1, 0); // CAVLC
    p.u(1, 0); // no bottom-field order
    p.ue(0); // one slice group
    p.ue(0); // one L0 reference
    p.ue(0);
    p.u(1, 0); // no weighted prediction
    p.u(2, 0);
    p.se(i32::from(INIT_QP) - 26);
    p.se(0); // QS
    p.se(0); // chroma QP offset
    p.u(1, 1); // slice headers carry the deblocking fields
    p.u(1, 0); // unconstrained intra prediction
    p.u(1, 0); // no redundant pictures
    p.finish(0x68, out);
}

/// Bytes of the start code `stream` begins with: 4, 3 or none.
pub fn start_code(stream: &[u8]) -> Option<usize> {
    match stream {
        [0, 0, 0, 1, ..] => Some(4),
        [0, 0, 1, ..] => Some(3),
        _ => None,
    }
}

/// The first fields of a slice NAL, read with the widths [`write_parameter_sets`] declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliceStart {
    pub nal_type: u8,
    pub slice_type: u32,
    pub frame_num: u16,
    pub idr_pic_id: Option<u32>,
}

/// Reads the start of the slice in `stream` (§6, P4). `None` when it is not one.
pub fn read_slice_start(stream: &[u8]) -> Option<SliceStart> {
    let nal = &stream[start_code(stream)?..];
    let (&header, coded) = nal.split_first()?;
    let nal_type = header & 0x1f;
    if header & 0x80 != 0 || !matches!(nal_type, 1 | 5) {
        return None;
    }
    // Enough for the fields below, without the emulation prevention bytes.
    let mut rbsp = [0u8; 16];
    let (mut n, mut zeros) = (0, 0);
    for &b in coded {
        if n == rbsp.len() {
            break;
        }
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        rbsp[n] = b;
        n += 1;
    }
    let mut at = 0;
    let mut bits = |count: u32| {
        (0..count).try_fold(0u32, |v, _| {
            let bit = rbsp[..n].get(at / 8)? >> (7 - at % 8) & 1;
            at += 1;
            Some(v << 1 | u32::from(bit))
        })
    };
    let ue = |bits: &mut dyn FnMut(u32) -> Option<u32>| {
        let mut zeros = 0;
        while bits(1)? == 0 {
            zeros += 1;
            if zeros > 16 {
                return None;
            }
        }
        Some((1 << zeros | bits(zeros)?) - 1)
    };
    let first_mb = ue(&mut bits)?;
    let slice_type = ue(&mut bits)?;
    let pps_id = ue(&mut bits)?;
    if first_mb != 0 || pps_id != 0 {
        return None;
    }
    let frame_num = bits(16)? as u16;
    let idr_pic_id = if nal_type == 5 { Some(ue(&mut bits)?) } else { None };
    Some(SliceStart { nal_type, slice_type, frame_num, idr_pic_id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_video_codec::h264::sps_pps::{Pps, Sps};

    fn sets(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        write_parameter_sets(PicSize::new(w, h).unwrap(), &mut out);
        out
    }

    #[test]
    fn parameter_sets_match_the_cards_worked_bytes() {
        const TAIL: [u8; 15] = [0x22, 0x7e, 0x59, 0xb8, 8, 8, 8, 0x3c, 0x58, 0xba, 0x80, 0, 0, 0, 1];
        for (w, dims) in [(1696, [0x06, 0xa0]), (1920, [0x07, 0x80])] {
            let mut expected = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x28, 0x8d, 0x68];
            expected.extend(dims);
            expected.extend(TAIL);
            expected.extend([0x68, 0xce, 0x3c, 0x80]);
            assert_eq!(sets(w, 1080), expected);
        }
    }

    #[test]
    fn slice_starts_read_back() {
        // first_mb ue 0, slice_type ue 5, pps ue 0, frame_num 16 bits, idr_pic_id ue.
        let mut b = Bits::default();
        b.ue(0);
        b.ue(7);
        b.ue(0);
        b.u(16, 0);
        b.ue(9);
        let mut nal = Vec::new();
        b.finish(0x65, &mut nal);
        assert_eq!(read_slice_start(&nal), Some(SliceStart { nal_type: 5, slice_type: 7, frame_num: 0, idr_pic_id: Some(9) }));
        let mut b = Bits::default();
        b.ue(0);
        b.ue(5);
        b.ue(0);
        b.u(16, 0x5a5a);
        let mut nal = Vec::new();
        b.finish(0x41, &mut nal);
        assert_eq!(read_slice_start(&nal[1..]), Some(SliceStart { nal_type: 1, slice_type: 5, frame_num: 0x5a5a, idr_pic_id: None }));
        assert_eq!(read_slice_start(&nal[2..]), None);
        assert_eq!(read_slice_start(&[0, 0, 1, 0x41]), None);
    }

    #[test]
    fn decoders_read_the_picture_size() {
        for (w, h) in [(192, 128), (1708, 1080), (1364, 766), (1920, 1088)] {
            let all = sets(w, h);
            let pps_at = all.windows(5).position(|s| s == [0, 0, 0, 1, 0x68]).unwrap();
            let rbsp = |nal: &[u8]| {
                let mut out: Vec<u8> = Vec::new();
                for &b in nal {
                    if !(b == 3 && out.ends_with(&[0, 0])) {
                        out.push(b);
                    }
                }
                out
            };
            let sps = Sps::parse(&rbsp(&all[5..pps_at])).unwrap();
            assert_eq!(sps.coded_dims(), (w.next_multiple_of(16), h.next_multiple_of(16)));
            Pps::parse(&rbsp(&all[pps_at + 5..])).unwrap();
        }
    }
}
