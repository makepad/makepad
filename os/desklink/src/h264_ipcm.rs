//! An Annex-B Constrained Baseline screen encoder. Each changed macroblock carries its
//! pixels verbatim in 4:2:0. A skipped P macroblock predicts the same place in the last frame
//! (all motion vectors in this stream are zero).
pub struct H264IpcmEncoder {
    width: u32,
    height: u32,
    mb_w: usize,
    mb_h: usize,
    prev_rgbx: Vec<u32>,
    frame_num: u32,
    idr_pic_id: u32,
    has_ref: bool,
}

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: u8,
}

impl Bits {
    fn bit(&mut self, one: bool) {
        if self.used == 0 {
            self.bytes.push(0);
        }
        if one {
            *self.bytes.last_mut().unwrap() |= 0x80 >> self.used;
        }
        self.used = (self.used + 1) & 7;
    }

    fn uint(&mut self, width: u32, value: u32) {
        for shift in (0..width).rev() {
            self.bit(value & (1 << shift) != 0);
        }
    }

    fn ue(&mut self, value: u32) {
        let width = 32 - (value + 1).leading_zeros();
        self.uint(width - 1, 0);
        self.uint(width, value + 1);
    }

    fn end_nal(mut self, header: u8, out: &mut Vec<u8>) {
        self.bit(true); // rbsp_stop_one_bit. Unused low bits are already zero.
        out.extend_from_slice(&[0, 0, 0, 1, header]);
        let mut zeros = 0;
        for b in self.bytes {
            if zeros == 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            out.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
    }
}

impl H264IpcmEncoder {
    pub fn new(width: u32, height: u32) -> Result<Self, &'static str> {
        if width == 0 || height == 0 || width % 4 != 0 || height % 2 != 0 {
            return Err("the picture needs a positive width divisible by four and an even positive height");
        }
        let mb_w = width.div_ceil(16) as usize;
        let mb_h = height.div_ceil(16) as usize;
        if mb_w.checked_mul(mb_h).filter(|n| *n <= 36864).is_none() {
            return Err("the picture exceeds H.264 level 5.1");
        }
        Ok(Self { width, height, mb_w, mb_h, prev_rgbx: Vec::new(), frame_num: 0, idr_pic_id: 0, has_ref: false })
    }

    pub fn is_dirty(&self, rgbx: &[u32]) -> bool {
        !self.has_ref || self.prev_rgbx != rgbx
    }

    /// The decoder no longer holds this encoder's last picture (another encoder sent since):
    /// every picture is dirty, and the next one is a key frame.
    pub fn forget_reference(&mut self) {
        self.has_ref = false;
    }

    fn parameters(&self, out: &mut Vec<u8>) {
        let mut s = Bits::default();
        let mbs = self.mb_w * self.mb_h;
        s.uint(8, 66);
        s.uint(8, 0xc0);
        s.uint(
            8,
            if mbs <= 3600 {
                31
            } else if mbs <= 8192 {
                40
            } else {
                51
            },
        );
        s.ue(0); // SPS id
        s.ue(0); // four frame_num bits
        s.ue(2); // pic_order_cnt_type
        s.ue(1); // one reference
        s.bit(false); // no gaps
        s.ue(self.mb_w as u32 - 1);
        s.ue(self.mb_h as u32 - 1);
        s.bit(true); // progressive
        s.bit(true); // direct_8x8_inference
        let crop = self.width % 16 != 0 || self.height % 16 != 0;
        s.bit(crop);
        if crop {
            s.ue(0);
            s.ue((self.mb_w as u32 * 16 - self.width) / 2);
            s.ue(0);
            s.ue((self.mb_h as u32 * 16 - self.height) / 2);
        }
        s.bit(true); // VUI
        s.bit(false); // aspect ratio
        s.bit(false); // overscan
        s.bit(true); // video signal
        s.uint(3, 5);
        s.bit(false); // limited range
        s.bit(true); // explicit color description
        s.uint(24, 0x010101);
        s.uint(5, 0); // no chroma location, timing info, either HRD, or pic_struct
        s.bit(true); // bitstream restriction
        s.bit(true); // motion vectors over picture boundaries
        for field in [0, 0, 0, 0, 0, 1] {
            s.ue(field);
        }
        s.end_nal(0x67, out);

        let mut p = Bits::default();
        p.ue(0); // PPS id
        p.ue(0); // SPS id
        p.uint(2, 0); // CAVLC, no bottom-field POC
        for _ in 0..3 {
            p.ue(0); // one slice group, one active reference in each list
        }
        p.uint(3, 0); // no weighted predictions
        for _ in 0..3 {
            p.ue(0); // signed zero for initial QP, QS and chroma QP offset
        }
        p.uint(3, 4); // deblocking control present, ordinary intra prediction, no redundant pictures
        p.end_nal(0x68, out);
    }

    fn unchanged_mb(&self, rgbx: &[u32], x: usize, y: usize) -> bool {
        let w = self.width as usize;
        let n = (w - x).min(16);
        (y..(y + 16).min(self.height as usize)).all(|row| {
            let at = row * w + x;
            rgbx[at..at + n] == self.prev_rgbx[at..at + n]
        })
    }

    /// Align PCM samples to a byte and replicate the edge into any cropped padding.
    fn pcm(&self, rgbx: &[u32], x: usize, y: usize, bits: &mut Bits) {
        let mut block = [0u8; 384];
        let w = self.width as usize;
        let h = self.height as usize;
        for by in (0..16).step_by(2) {
            for bx in (0..16).step_by(2) {
                let (mut u, mut v) = (0, 0);
                for dy in 0..2 {
                    let row = (y + by + dy).min(h - 1) * w;
                    for dx in 0..2 {
                        let p = rgbx[row + (x + bx + dx).min(w - 1)];
                        let r = ((p >> 16) & 255) as i32;
                        let g = ((p >> 8) & 255) as i32;
                        let b = (p & 255) as i32;
                        block[(by + dy) * 16 + bx + dx] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8;
                        u += -26 * r - 87 * g + 112 * b;
                        v += 112 * r - 102 * g - 10 * b;
                    }
                }
                let i = (by / 2) * 8 + bx / 2;
                block[256 + i] = (((u + 512) >> 10) + 128).clamp(16, 240) as u8;
                block[320 + i] = (((v + 512) >> 10) + 128).clamp(16, 240) as u8;
            }
        }
        bits.used = 0;
        bits.bytes.extend_from_slice(&block);
    }

    pub fn encode_frame(&mut self, rgbx: &[u32], force_key: bool, out: &mut Vec<u8>) -> (bool, usize) {
        assert_eq!(rgbx.len(), self.width as usize * self.height as usize);
        out.clear();
        let key = force_key || !self.has_ref;
        let mut slice = Bits::default();
        slice.ue(0);
        slice.ue(if key { 7 } else { 5 });
        slice.ue(0);
        if key {
            self.parameters(out);
            self.frame_num = 0;
            slice.uint(4, 0);
            slice.ue(self.idr_pic_id);
            self.idr_pic_id ^= 1;
            slice.uint(2, 0); // keep prior pictures for output, short-term reference
        } else {
            self.frame_num = (self.frame_num + 1) & 15;
            slice.uint(4, self.frame_num);
            slice.uint(3, 0); // default L0 ref count, order and sliding window marking
        }
        slice.ue(0); // slice_qp_delta = se(0)
        slice.ue(1); // no deblocking
        let mut skip = 0;
        let mut changed = 0;
        for row in 0..self.mb_h {
            for col in 0..self.mb_w {
                let (x, y) = (col * 16, row * 16);
                if !key && self.unchanged_mb(rgbx, x, y) {
                    skip += 1;
                    continue;
                }
                if !key {
                    slice.ue(skip);
                    skip = 0;
                }
                slice.ue(if key { 25 } else { 30 });
                self.pcm(rgbx, x, y, &mut slice);
                changed += 1;
            }
        }
        if skip != 0 {
            slice.ue(skip);
        }
        slice.end_nal(if key { 0x65 } else { 0x61 }, out);
        if changed != 0 {
            self.prev_rgbx.clear();
            self.prev_rgbx.extend_from_slice(rgbx);
        }
        self.has_ref = true;
        (key, changed)
    }
}

#[cfg(test)]
#[test]
fn sps_pps_idr_and_pskip_syntax_valid() {
    struct Reader(Vec<u8>, usize);
    impl Reader {
        fn uint(&mut self, n: usize) -> u32 {
            let mut value = 0;
            for _ in 0..n {
                value = (value << 1) | u32::from((self.0[self.1 / 8] >> (7 - self.1 % 8)) & 1);
                self.1 += 1;
            }
            value
        }
        fn ue(&mut self) -> u32 {
            let mut n = 0;
            while self.uint(1) == 0 {
                n += 1;
            }
            (1 << n) - 1 + self.uint(n)
        }
    }
    fn nals(frame: &[u8]) -> Vec<(u8, Reader)> {
        let mut starts: Vec<_> = frame.windows(4).enumerate().filter(|(_, s)| *s == [0, 0, 0, 1]).map(|(i, _)| i).collect();
        starts.push(frame.len());
        starts
            .windows(2)
            .map(|w| {
                let ebsp = &frame[w[0] + 5..w[1]];
                let mut rbsp = Vec::new();
                let mut zeros = 0;
                for (i, &b) in ebsp.iter().enumerate() {
                    if zeros == 2 {
                        assert!(b >= 3, "unescaped start-code prefix");
                        if b == 3 {
                            assert!(ebsp[i + 1] <= 3);
                            zeros = 0;
                            continue;
                        }
                    }
                    zeros = if b == 0 { zeros + 1 } else { 0 };
                    rbsp.push(b);
                }
                (frame[w[0] + 4], Reader(rbsp, 0))
            })
            .collect()
    }
    let mut enc = H264IpcmEncoder::new(36, 34).unwrap();
    let mut pixels = vec![0x0022cc88; 36 * 34];
    let mut bytes = vec![];
    assert_eq!(enc.encode_frame(&pixels, false, &mut bytes), (true, 9));
    let mut units = nals(&bytes);
    assert_eq!(units.iter().map(|u| u.0).collect::<Vec<_>>(), [0x67, 0x68, 0x65]);
    let s = &mut units[0].1;
    assert_eq!(s.uint(24), 0x42c01f);
    assert_eq!([s.ue(), s.ue(), s.ue(), s.ue()], [0, 0, 2, 1]);
    assert_eq!((s.uint(1), s.ue(), s.ue(), s.uint(3)), (0, 2, 2, 7));
    assert_eq!([s.ue(), s.ue(), s.ue(), s.ue()], [0, 6, 0, 7]);
    assert_eq!((s.uint(4), s.uint(3), s.uint(2), s.uint(24)), (9, 5, 1, 0x010101));
    assert_eq!((s.uint(5), s.uint(2)), (0, 3));
    assert_eq!([s.ue(), s.ue(), s.ue(), s.ue(), s.ue(), s.ue()], [0, 0, 0, 0, 0, 1]);
    let i = &mut units[2].1;
    assert_eq!((i.ue(), i.ue(), i.ue(), i.uint(4), i.ue(), i.uint(2), i.ue(), i.ue(), i.ue()), (0, 7, 0, 0, 0, 0, 0, 1, 25));
    assert!(!enc.is_dirty(&pixels));
    for n in 1..=16 {
        assert_eq!(enc.encode_frame(&pixels, false, &mut bytes), (false, 0));
        assert!(bytes.len() < 32);
        let (header, mut p) = nals(&bytes).pop().unwrap();
        assert_eq!((header, p.ue(), p.ue(), p.ue(), p.uint(4), p.uint(3), p.ue(), p.ue(), p.ue()), (0x61, 0, 5, 0, n & 15, 0, 0, 1, 9));
    }
    for row in pixels.chunks_exact_mut(36).take(32) {
        row[..32].fill(0x00e05522);
    }
    assert!(enc.is_dirty(&pixels));
    assert_eq!(enc.encode_frame(&pixels, false, &mut bytes), (false, 4));
    let (_, mut p) = nals(&bytes).pop().unwrap();
    assert_eq!((p.ue(), p.ue(), p.ue(), p.uint(4), p.uint(3), p.ue(), p.ue(), p.ue(), p.ue()), (0, 5, 0, 1, 0, 0, 1, 0, 30));
}
