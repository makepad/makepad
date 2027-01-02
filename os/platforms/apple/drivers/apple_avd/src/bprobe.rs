//! Synthetic `128x96` I/P/B clips the `avd-selftest` B-picture gate decodes on hardware, written from
//! ITU-T H.264 alone (§7.3 syntax, §8.4.1 motion, §8.4.2 prediction, §9.3 CABAC).
//!
//! Every macroblock is I_PCM or predicted as one `16x16` block with whole-sample motion and no
//! residual, and QP stays below the deblocking threshold, so each picture's exact NV12 follows from
//! two gradients and the motion rules below.
#![forbid(unsafe_code)]

use crate::direct::{build_h264_cmdbuf, AvdCmdStream, AvdH264PicParams};
use crate::regs::AvdError;
use alloc::vec;
use alloc::vec::Vec;

pub const PROBE_W: usize = 128;
pub const PROBE_H: usize = 96;
const MB_W: usize = PROBE_W / 16;
const MB_H: usize = PROBE_H / 16;
const MBS: usize = MB_W * MB_H;
/// Below 16, where the deblocking filter's alpha and beta are zero (§8.7.2.2).
const SLICE_QP: i32 = 12;

/// MSB-first RBSP bit writer.
#[derive(Default)]
pub(crate) struct BitWriter {
    pub(crate) bytes: Vec<u8>,
    cur: u8,
    pub(crate) bits: u8,
}

impl BitWriter {
    pub(crate) fn new() -> Self {
        Self::default()
    }
    pub(crate) fn put_bit(&mut self, b: bool) {
        self.cur = (self.cur << 1) | u8::from(b);
        self.bits += 1;
        if self.bits == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits = 0;
        }
    }
    pub(crate) fn put_bits(&mut self, v: u32, n: u8) {
        for i in (0..n).rev() {
            self.put_bit(((v >> i) & 1) != 0);
        }
    }
    pub(crate) fn put_ue(&mut self, v: u32) {
        let code = v + 1;
        let len = 32 - code.leading_zeros();
        for _ in 0..(len - 1) {
            self.put_bit(false);
        }
        self.put_bits(code, len as u8);
    }
    pub(crate) fn put_se(&mut self, v: i32) {
        let code = if v <= 0 { (-v * 2) as u32 } else { (v * 2 - 1) as u32 };
        self.put_ue(code);
    }
    pub(crate) fn align(&mut self, b: bool) {
        while self.bits != 0 {
            self.put_bit(b);
        }
    }
    pub(crate) fn finish_rbsp(&mut self) -> Vec<u8> {
        self.put_bit(true);
        self.align(false);
        self.bytes.clone()
    }
}

/// Prefixes the NAL header and inserts `00 00 03` emulation-prevention bytes (§7.4.1).
pub(crate) fn add_epb(nal_hdr: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![nal_hdr];
    let mut zeros = 0u8;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// `rangeTabLPS` (§9.3.3.2.1.1, Table 9-44).
const RANGE_LPS: [[u16; 4]; 64] = [
    [128, 176, 208, 240], [128, 167, 197, 227], [128, 158, 187, 216], [123, 150, 178, 205],
    [116, 142, 169, 195], [111, 135, 160, 185], [105, 128, 152, 175], [100, 122, 144, 166],
    [95, 116, 137, 158], [90, 110, 130, 150], [85, 104, 123, 142], [81, 99, 117, 135],
    [77, 94, 111, 128], [73, 89, 105, 122], [69, 85, 100, 116], [66, 80, 95, 110],
    [62, 76, 90, 104], [59, 72, 86, 99], [56, 69, 81, 94], [53, 65, 77, 89],
    [51, 62, 73, 85], [48, 59, 69, 80], [46, 56, 66, 76], [43, 53, 63, 72],
    [41, 50, 59, 69], [39, 48, 56, 65], [37, 45, 54, 62], [35, 43, 51, 59],
    [33, 41, 48, 56], [32, 39, 46, 53], [30, 37, 43, 50], [29, 35, 41, 48],
    [27, 33, 39, 45], [26, 31, 37, 43], [24, 30, 35, 41], [23, 28, 33, 39],
    [22, 27, 32, 37], [21, 26, 30, 35], [20, 24, 29, 33], [19, 23, 27, 31],
    [18, 22, 26, 30], [17, 21, 25, 28], [16, 20, 23, 27], [15, 19, 22, 25],
    [14, 18, 21, 24], [14, 17, 20, 23], [13, 16, 19, 22], [12, 15, 18, 21],
    [12, 14, 17, 20], [11, 14, 16, 19], [11, 13, 15, 18], [10, 12, 15, 17],
    [10, 12, 14, 16], [9, 11, 13, 15], [9, 11, 12, 14], [8, 10, 12, 14],
    [8, 9, 11, 13], [7, 9, 11, 12], [7, 9, 10, 12], [7, 8, 10, 11],
    [6, 8, 9, 11], [6, 7, 9, 10], [6, 7, 8, 9], [2, 2, 2, 2],
];

/// `transIdxLPS` (§9.3.3.2.1.1, Table 9-45).
const TRANS_LPS: [u8; 64] = [
    0, 0, 1, 2, 2, 4, 4, 5, 6, 7, 8, 9, 9, 11, 11, 12, 13, 13, 15, 15, 16, 16, 18, 18, 19, 19, 21, 21,
    22, 22, 23, 24, 24, 25, 26, 26, 27, 27, 28, 29, 29, 30, 30, 30, 31, 32, 32, 33, 33, 33, 34, 34, 35,
    35, 35, 36, 36, 36, 37, 37, 37, 38, 38, 63,
];

/// One adaptive context, initialized per §9.3.1.1.
#[derive(Clone, Copy)]
struct Ctx {
    state: u8,
    mps: bool,
}

impl Ctx {
    fn init(m: i32, n: i32) -> Self {
        let pre = (((m * SLICE_QP) >> 4) + n).clamp(1, 126);
        if pre <= 63 {
            Self { state: (63 - pre) as u8, mps: false }
        } else {
            Self { state: (pre - 64) as u8, mps: true }
        }
    }
}

/// CABAC arithmetic encoder (§9.3.4.2).
struct Cabac {
    low: u32,
    range: u32,
    outstanding: u32,
    first: bool,
}

impl Cabac {
    fn new() -> Self {
        Self { low: 0, range: 510, outstanding: 0, first: true }
    }

    fn put(&mut self, bw: &mut BitWriter, b: bool) {
        if self.first {
            self.first = false;
        } else {
            bw.put_bit(b);
        }
        for _ in 0..core::mem::take(&mut self.outstanding) {
            bw.put_bit(!b);
        }
    }

    fn renorm(&mut self, bw: &mut BitWriter) {
        while self.range < 256 {
            if self.low < 256 {
                self.put(bw, false);
            } else if self.low >= 512 {
                self.low -= 512;
                self.put(bw, true);
            } else {
                self.low -= 256;
                self.outstanding += 1;
            }
            self.range <<= 1;
            self.low <<= 1;
        }
    }

    fn encode(&mut self, bw: &mut BitWriter, ctx: &mut Ctx, bin: bool) {
        let lps = u32::from(RANGE_LPS[usize::from(ctx.state)][((self.range >> 6) & 3) as usize]);
        self.range -= lps;
        if bin != ctx.mps {
            self.low += self.range;
            self.range = lps;
            if ctx.state == 0 {
                ctx.mps = !ctx.mps;
            }
            ctx.state = TRANS_LPS[usize::from(ctx.state)];
        } else {
            ctx.state = (ctx.state + 1).min(62);
        }
        self.renorm(bw);
    }

    /// `end_of_slice_flag` or the I_PCM bin. A `1` flushes; its last bit is the slice's stop bit.
    fn terminate(&mut self, bw: &mut BitWriter, bin: bool) {
        self.range -= 2;
        if bin {
            self.low += self.range;
            self.range = 2;
            self.renorm(bw);
            self.put(bw, (self.low >> 9) & 1 != 0);
            bw.put_bits(((self.low >> 7) & 3) | 1, 2);
        } else {
            self.renorm(bw);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mb {
    Pcm,
    /// `P_Skip`, or `B_Skip` with its direct motion.
    Skip,
    /// `P_L0_16x16` or `B_L0_16x16`, `B_L1_16x16` and `B_Bi_16x16` with coded motion.
    L0,
    L1,
    Bi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ty {
    P = 0,
    B = 1,
    I = 2,
}

struct Pic {
    ty: Ty,
    poc: i32,
    is_ref: bool,
}

const fn pic(ty: Ty, poc: i32) -> Pic {
    Pic { ty, poc, is_ref: !matches!(ty, Ty::B) }
}

/// Pictures of a clip in decode order, named by type and POC. A lower-case `b` is no reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gop {
    /// `I0 P8`: no B picture.
    Control,
    /// `I0 P8 b2`.
    Between,
    /// `I0 P8 b12`: both references are past and the colocated one is the IDR, which stored no motion.
    Past,
    /// `I0 P8 b2 b6`: both read P8's motion.
    TwoB,
    /// `I0 P8 B4 b2 b6`: b2 reads the motion B4 stored, b6 that of P8 with I0 second in its L0.
    Pyramid,
    /// `I0 P8 P16 b12` with two references: I0 leaves after P16, so P8's place in the reference
    /// table is another one when b12 reads P16's motion than when P16 stored it.
    Evict,
    /// `I0 P96 b24`: a driver or engine that halves or doubles POC distances clips them elsewhere.
    Far,
}

impl Gop {
    fn pics(self) -> &'static [Pic] {
        const I0: Pic = pic(Ty::I, 0);
        const P8: Pic = pic(Ty::P, 8);
        const B2: Pic = pic(Ty::B, 2);
        const B6: Pic = pic(Ty::B, 6);
        match self {
            Gop::Control => const { &[I0, P8] },
            Gop::Between => const { &[I0, P8, B2] },
            Gop::Past => const { &[I0, P8, pic(Ty::B, 12)] },
            Gop::TwoB => const { &[I0, P8, B2, B6] },
            Gop::Pyramid => const { &[I0, P8, Pic { ty: Ty::B, poc: 4, is_ref: true }, B2, B6] },
            Gop::Evict => const { &[I0, P8, pic(Ty::P, 16), pic(Ty::B, 12)] },
            Gop::Far => const { &[I0, pic(Ty::P, 96), pic(Ty::B, 24)] },
        }
    }

    fn max_refs(self) -> usize {
        if self == Gop::Pyramid { 3 } else { 2 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeShape {
    pub gop: Gop,
    pub cabac: bool,
    pub temporal: bool,
    /// `weighted_bipred_idc`: `0` or `2`.
    pub wp: u8,
    /// P pictures mix intra, still and moving macroblocks, and spatial B pictures code motion for
    /// every fifth macroblock that the direct ones between predict from. CAVLC only.
    pub moving: bool,
    /// Kind of the B pictures' macroblocks. CABAC clips carry only [`Mb::Skip`].
    pub b_mb: Mb,
    /// Slices per P, B and I picture.
    pub slices: [usize; 3],
}

pub struct ProbeClip {
    /// Annex-B access units in decode order.
    pub aus: Vec<Vec<u8>>,
    /// Exact NV12 of each access unit.
    pub nv12: Vec<Vec<u8>>,
    /// Slice data of each access unit as `AVP0` must receive it when CABAC-coded.
    #[cfg(test)]
    payloads: Vec<Vec<u8>>,
}

/// Quarter-sample motion; always a multiple of 8, so luma and chroma land on whole samples.
type Mv = [i32; 2];

/// Decoded motion of one macroblock: per list, the vector and the POC it points to. Intra has none.
type Motion = [Option<(Mv, i32)>; 2];

/// One macroblock to code: its kind and, per list, the coded vector difference.
type Coded = (Mb, [Mv; 2]);

struct DecodedPic {
    poc: i32,
    motion: Vec<Motion>,
    nv12: Vec<u8>,
}

/// Neighbours A, B and C (or D) of macroblock `i` for one list (§8.4.1.3.2): `None` is unavailable,
/// `Some(None)` does not use the list. Every neighbour that does uses `refIdx` 0.
fn neighbours(motion: &[Motion], start: usize, i: usize, list: usize) -> [Option<Option<Mv>>; 3] {
    let (x, y) = (i % MB_W, i / MB_W);
    let at = |ok: bool, back: usize| (ok && i >= start + back).then(|| motion[i - back][list].map(|m| m.0));
    let c = at(y > 0 && x + 1 < MB_W, MB_W - 1);
    [at(x > 0, 1), at(y > 0, MB_W), c.or_else(|| at(x > 0 && y > 0, MB_W + 1))]
}

/// Median vector prediction of a `16x16` block with `refIdx` 0 (§8.4.1.3).
fn predict_mv([a, b, c]: [Option<Option<Mv>>; 3]) -> Mv {
    let mvs = if b.is_none() && c.is_none() { [a.flatten(); 3] } else { [a.flatten(), b.flatten(), c.flatten()] };
    if let [Some(mv), None, None] | [None, Some(mv), None] | [None, None, Some(mv)] = mvs {
        return mv;
    }
    let v = mvs.map(Option::unwrap_or_default);
    core::array::from_fn(|k| v[0][k].max(v[1][k]).min(v[0][k].min(v[1][k]).max(v[2][k])))
}

/// `DistScaleFactor` (§8.4.1.2.3).
fn dist_scale(cur: i32, poc0: i32, poc1: i32) -> i32 {
    let (tb, td) = ((cur - poc0).clamp(-128, 127), (poc1 - poc0).clamp(-128, 127));
    let tx = (16384 + (td / 2).abs()) / td;
    ((tb * tx + 32) >> 6).clamp(-1024, 1023)
}

/// Direct motion of B macroblock `i` between `l0[0]` and the colocated picture `col` (§8.4.1.2).
fn direct_motion(temporal: bool, poc: i32, l0: i32, col: &DecodedPic, motion: &[Motion], start: usize, i: usize) -> Motion {
    let stored = col.motion[i][0].or(col.motion[i][1]);
    if temporal {
        let (mv, to) = stored.unwrap_or(([0, 0], l0));
        let scale = dist_scale(poc, to, col.poc);
        let mv0 = mv.map(|v| (scale * v + 128) >> 8);
        return [Some((mv0, to)), Some(([mv0[0] - mv[0], mv0[1] - mv[1]], col.poc))];
    }
    let near = [0, 1].map(|list| neighbours(motion, start, i, list));
    let used = near.map(|n| n.iter().any(|m| m.flatten().is_some()));
    // `colZeroFlag`: the colocated block stands still, which an intra one never does.
    let still = stored.is_some_and(|(mv, _)| mv.iter().all(|v| v.abs() <= 1));
    let to = [l0, col.poc];
    core::array::from_fn(|list| match used {
        [false, false] => Some(([0, 0], to[list])),
        _ if !used[list] => None,
        _ => Some((if still { [0, 0] } else { predict_mv(near[list]) }, to[list])),
    })
}

/// Gradient `which` (`0` I, `1` P) as `PROBE_W x PROBE_H` NV12. No byte is zero.
fn gradient(which: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(PROBE_W * PROBE_H * 3 / 2);
    for y in 0..PROBE_H {
        for x in 0..PROBE_W {
            out.push(if which == 0 { 40 + ((x * 3 + y * 5) & 63) } else { 140 + ((x * 5 + y * 3) & 63) } as u8);
        }
    }
    for y in 0..PROBE_H / 2 {
        for x in 0..PROBE_W / 2 {
            let (u, v) = if which == 0 { (70 + ((x + y) & 31), 110 + (x & 31)) } else { (150 + (y & 31), 190 + ((x + 2 * y) & 31)) };
            out.extend_from_slice(&[u as u8, v as u8]);
        }
    }
    out
}

/// Copies the `16x16` macroblock `i` that `mv` points at in `from`, edges extended (§8.4.2.2).
fn fetch(from: &[u8], i: usize, mv: Mv) -> impl Fn(usize) -> u8 + '_ {
    debug_assert!(mv.iter().all(|v| v % 8 == 0));
    let (x0, y0) = ((i % MB_W * 16) as i32, (i / MB_W * 16) as i32);
    let clamp = |v: i32, len: usize| v.clamp(0, len as i32 - 1) as usize;
    move |at| {
        let (dx, row) = ((at % 16) as i32, (at / 16) as i32);
        if row < 16 {
            return from[clamp(y0 + row + mv[1] / 4, PROBE_H) * PROBE_W + clamp(x0 + dx + mv[0] / 4, PROBE_W)];
        }
        let y = clamp(y0 / 2 + row - 16 + mv[1] / 8, PROBE_H / 2);
        let x = clamp((x0 + dx) / 2 + mv[0] / 8, PROBE_W / 2);
        from[(PROBE_H + y) * PROBE_W + x * 2 + at % 2]
    }
}

/// Where byte `at` of a macroblock (16 luma rows, then 8 of interleaved chroma) lies in the picture.
fn mb_byte(i: usize, at: usize) -> usize {
    let (x, y, row) = (i % MB_W * 16 + at % 16, i / MB_W, at / 16);
    (if row < 16 { y * 16 + row } else { PROBE_H + y * 8 + row - 16 }) * PROBE_W + x
}

/// I_PCM samples of one macroblock: 256 Y, 64 Cb, 64 Cr.
fn put_pcm(bw: &mut BitWriter, nv12: &[u8], i: usize) {
    bw.align(false);
    bw.bytes.extend((0..256).map(|at| nv12[mb_byte(i, at)]));
    for c in 0..2 {
        bw.bytes.extend((0..64).map(|at| nv12[mb_byte(i, 256 + at * 2 + c)]));
    }
}

/// `slice_data()` (§7.3.4) of the macroblocks from `start` on.
fn put_slice_data(bw: &mut BitWriter, cabac: bool, ty: Ty, start: usize, mbs: &[Coded], nv12: &[u8]) {
    if !cabac {
        let mut run = 0;
        for (i, &(mb, mvd)) in mbs.iter().enumerate() {
            if mb == Mb::Skip {
                run += 1;
                continue;
            }
            if ty != Ty::I {
                bw.put_ue(core::mem::take(&mut run));
            }
            // `mb_type` (Tables 7-11, 7-13, 7-14): I_PCM is 25 after the 5 P or 23 B types.
            bw.put_ue(match (mb, ty) {
                (Mb::L0, Ty::P) => 0,
                (Mb::L0, _) => 1,
                (Mb::L1, _) => 2,
                (Mb::Bi, _) => 3,
                (_, Ty::P) => 30,
                (_, Ty::B) => 48,
                (_, Ty::I) => 25,
            });
            if mb == Mb::Pcm {
                put_pcm(bw, nv12, start + i);
                continue;
            }
            // One active reference per list, so no `ref_idx`; then `coded_block_pattern` 0.
            for (list, other) in [(0, Mb::L1), (1, Mb::L0)] {
                if mb != other {
                    mvd[list].iter().for_each(|&v| bw.put_se(v));
                }
            }
            bw.put_ue(0);
        }
        if run != 0 {
            bw.put_ue(run);
        }
        bw.put_bit(true); // rbsp_stop_one_bit
        bw.align(false);
        return;
    }
    bw.align(true); // cabac_alignment_one_bit
    // `cabac_init_idc = 0`: mb_type I (3..5), mb_skip_flag P (11..13) and B (24..26), mb_type P
    // prefix (14) and intra suffix (17), Tables 9-12 to 9-14.
    let mut type_i = [Ctx::init(20, -15), Ctx::init(2, 54), Ctx::init(3, 74)];
    let mut skip = if ty == Ty::B {
        [Ctx::init(18, 64), Ctx::init(9, 43), Ctx::init(29, 0)]
    } else {
        [Ctx::init(23, 33), Ctx::init(23, 2), Ctx::init(21, 0)]
    };
    let (mut prefix, mut suffix) = (Ctx::init(1, 9), Ctx::init(5, 57));
    let mut enc = Cabac::new();
    for (i, &(mb, _)) in mbs.iter().enumerate() {
        // A slice starts a row. Both `ctxIdxInc` here count the available left and upper neighbours that are not skipped.
        let inc = usize::from(i % MB_W != 0 && mbs[i - 1].0 == Mb::Pcm)
            + usize::from(i >= MB_W && mbs[i - MB_W].0 == Mb::Pcm);
        if ty != Ty::I {
            enc.encode(bw, &mut skip[inc], mb == Mb::Skip);
        }
        if mb == Mb::Pcm {
            if ty == Ty::I {
                enc.encode(bw, &mut type_i[inc], true);
            } else {
                enc.encode(bw, &mut prefix, true);
                enc.encode(bw, &mut suffix, true);
            }
            enc.terminate(bw, true);
            put_pcm(bw, nv12, start + i);
            enc = Cabac::new();
        }
        enc.terminate(bw, i + 1 == mbs.len());
    }
    bw.align(false);
}

impl ProbeShape {
    /// Kind and, for coded motion, vectors of macroblock `i`.
    fn plan(&self, ty: Ty, i: usize) -> (Mb, [Mv; 2]) {
        // Temporal scaling by 1/4, 1/2 and 3/4 keeps the P vectors on multiples of 8.
        const P_MV: [Mv; 5] = [[32, 0], [0, 0], [-64, 32], [32, -32], [0, 64]];
        const B_MV: [Mv; 3] = [[16, -8], [-24, 16], [8, 32]];
        const STILL: [Mv; 2] = [[0, 0]; 2];
        match ty {
            Ty::I => (Mb::Pcm, STILL),
            Ty::P if self.moving => match i % 6 {
                0 => (Mb::Pcm, STILL),
                3 => (Mb::Skip, STILL),
                _ => (Mb::L0, [P_MV[i % 5]; 2]),
            },
            Ty::P => (if (i % MB_W + i / MB_W) % 2 == 0 { Mb::Pcm } else { Mb::Skip }, STILL),
            Ty::B if self.moving && !self.temporal && i % 5 == 0 => (Mb::Bi, [B_MV[i % 3], B_MV[(i + 1) % 3]]),
            Ty::B => (self.b_mb, STILL),
        }
    }

    pub fn clip(&self) -> ProbeClip {
        let mut refs: Vec<DecodedPic> = Vec::new(); // in decode order
        let mut clip = ProbeClip {
            aus: Vec::new(),
            nv12: Vec::new(),
            #[cfg(test)]
            payloads: Vec::new(),
        };
        let mut frame_num = 0;
        for (k, pic) in self.gop.pics().iter().enumerate() {
            // Initial lists (§8.2.4.2): P by decode order, B by POC distance on either side.
            let mut l0: Vec<&DecodedPic> = refs.iter().rev().collect();
            let mut l1 = l0.clone();
            if pic.ty == Ty::B {
                l0.sort_by_key(|r| (r.poc > pic.poc, (r.poc - pic.poc).abs()));
                l1.sort_by_key(|r| (r.poc < pic.poc, (r.poc - pic.poc).abs()));
                if l0.iter().map(|r| r.poc).eq(l1.iter().map(|r| r.poc)) {
                    l1.swap(0, 1);
                }
            }

            // PCM samples; B pictures use the P gradient.
            let mut nv12 = gradient(if pic.ty == Ty::B { 1 } else { k % 2 });
            let per_slice = MBS / self.slices[pic.ty as usize];
            let mut motion: Vec<Motion> = Vec::with_capacity(MBS);
            let mut coded: Vec<Coded> = Vec::with_capacity(MBS);
            for i in 0..MBS {
                let start = i / per_slice * per_slice;
                let (mb, mv) = self.plan(pic.ty, i);
                let near = [0, 1].map(|list| neighbours(&motion, start, i, list));
                let pred = near.map(predict_mv);
                let m: Motion = match (mb, pic.ty) {
                    (Mb::Pcm, _) => [None; 2],
                    (Mb::Skip, Ty::B) => direct_motion(self.temporal, pic.poc, l0[0].poc, l1[0], &motion, start, i),
                    (Mb::Skip, _) => {
                        // §8.4.1.1: still at a picture edge or beside a still neighbour.
                        let still = near[0][..2].iter().any(|n| matches!(n, None | Some(Some([0, 0]))));
                        [Some((if still { [0, 0] } else { pred[0] }, l0[0].poc)), None]
                    }
                    _ => [
                        (mb != Mb::L1).then(|| (mv[0], l0[0].poc)),
                        (matches!(mb, Mb::L1 | Mb::Bi)).then(|| (mv[1], l1[0].poc)),
                    ],
                };
                coded.push((mb, core::array::from_fn(|l| [mv[l][0] - pred[l][0], mv[l][1] - pred[l][1]])));
                motion.push(m);
                let from = |list: usize| {
                    m[list].and_then(|(mv, poc)| refs.iter().find(|r| r.poc == poc).map(|r| (fetch(&r.nv12, i, mv), poc)))
                };
                match (from(0), from(1)) {
                    (Some((a, poc0)), Some((b, poc1))) => {
                        // Implicit weights (§8.4.2.3.1). Weights of 32 round like the plain average.
                        let w1 = if self.wp == 2 { dist_scale(pic.poc, poc0, poc1) >> 2 } else { 32 };
                        let w1 = if (-64..=128).contains(&w1) { w1 } else { 32 };
                        for at in 0..384 {
                            let sum = i32::from(a(at)) * (64 - w1) + i32::from(b(at)) * w1;
                            nv12[mb_byte(i, at)] = ((sum + 32) >> 6).clamp(0, 255) as u8;
                        }
                    }
                    (Some((one, _)), None) | (None, Some((one, _))) => {
                        (0..384).for_each(|at| nv12[mb_byte(i, at)] = one(at));
                    }
                    (None, None) => {}
                }
            }

            let mut au = Vec::new();
            let mut payload = Vec::new();
            let mut push = |nal: &[u8]| {
                au.extend_from_slice(&[0, 0, 0, 1]);
                au.extend_from_slice(nal);
            };
            if pic.ty == Ty::I {
                push(&self.sps());
                push(&self.pps());
            }
            for (s, mbs) in coded.chunks(per_slice).enumerate() {
                let (nal, data) = self.slice(pic, frame_num, l0.len(), s * per_slice, mbs, &nv12);
                push(&nal);
                payload.extend(data);
            }
            clip.aus.push(au);
            #[cfg(test)]
            clip.payloads.push(payload);
            clip.nv12.push(nv12.clone());
            if pic.is_ref {
                frame_num += 1;
                if refs.len() == self.gop.max_refs() {
                    refs.remove(0);
                }
                refs.push(DecodedPic { poc: pic.poc, motion, nv12 });
            }
        }
        clip
    }

    fn pps(&self) -> Vec<u8> {
        let mut bw = BitWriter::new();
        bw.put_ue(0); // pps_id
        bw.put_ue(0); // sps_id
        bw.put_bit(self.cabac);
        bw.put_bit(false); // bottom_field_pic_order_in_frame_present
        bw.put_ue(0); // num_slice_groups_minus1
        bw.put_ue(0); // num_ref_idx_l0_default_active_minus1
        bw.put_ue(0); // num_ref_idx_l1_default_active_minus1
        bw.put_bit(false); // weighted_pred_flag
        bw.put_bits(u32::from(self.wp), 2);
        bw.put_se(SLICE_QP - 26);
        bw.put_se(0); // pic_init_qs_minus26
        bw.put_se(0); // chroma_qp_index_offset
        bw.put_bits(0, 3); // deblocking control, constrained intra, redundant_pic_cnt
        add_epb(0x68, &bw.finish_rbsp())
    }

    /// One slice NAL and its raw slice data (valid as the `AVP0` payload for CABAC only).
    fn slice(&self, pic: &Pic, frame_num: u32, refs: usize, start: usize, mbs: &[Coded], nv12: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let nal_hdr = match (pic.ty, pic.is_ref) {
            (Ty::I, _) => 0x65,
            (_, true) => 0x41,
            (_, false) => 0x01,
        };
        let mut bw = BitWriter::new();
        bw.put_ue(start as u32); // first_mb_in_slice
        bw.put_ue(pic.ty as u32);
        bw.put_ue(0); // pps_id
        bw.put_bits(frame_num, 4);
        if pic.ty == Ty::I {
            bw.put_ue(0); // idr_pic_id
        }
        bw.put_bits(pic.poc as u32, 8);
        if pic.ty == Ty::B {
            bw.put_bit(!self.temporal); // direct_spatial_mv_pred_flag
        }
        if pic.ty != Ty::I {
            // Three references only occur in the pyramid, whose last temporal B needs the second L0
            // entry. Coded macroblocks would carry a `ref_idx` then, but only spatial clips have any.
            let two_l0 = self.temporal && refs == 3;
            bw.put_bit(two_l0); // num_ref_idx_active_override_flag
            if two_l0 {
                bw.put_ue(1);
                bw.put_ue(0);
            }
            // `ref_pic_list_modification` flags: default order.
            bw.put_bits(0, if pic.ty == Ty::B { 2 } else { 1 });
        }
        if pic.is_ref {
            bw.put_bits(0, if pic.ty == Ty::I { 2 } else { 1 }); // dec_ref_pic_marking
        }
        if self.cabac && pic.ty != Ty::I {
            bw.put_ue(0); // cabac_init_idc
        }
        bw.put_se(0); // slice_qp_delta
        let data_at = bw.bytes.len() + usize::from(bw.bits != 0);
        put_slice_data(&mut bw, self.cabac, pic.ty, start, mbs, nv12);
        (add_epb(nal_hdr, &bw.bytes), bw.bytes[data_at..].to_vec())
    }

    fn sps(&self) -> Vec<u8> {
        let mut bw = BitWriter::new();
        bw.put_bits(77, 8); // Main
        bw.put_bits(0, 8);
        bw.put_bits(30, 8); // level 3.0
        bw.put_ue(0); // sps_id
        bw.put_ue(0); // log2_max_frame_num_minus4
        bw.put_ue(0); // pic_order_cnt_type
        bw.put_ue(4); // log2_max_pic_order_cnt_lsb_minus4
        bw.put_ue(self.gop.max_refs() as u32); // max_num_ref_frames
        bw.put_bit(false); // gaps_in_frame_num_value_allowed
        bw.put_ue(MB_W as u32 - 1);
        bw.put_ue(MB_H as u32 - 1);
        bw.put_bit(true); // frame_mbs_only
        bw.put_bit(true); // direct_8x8_inference
        bw.put_bits(0, 2); // cropping, VUI
        add_epb(0x67, &bw.finish_rbsp())
    }
}

/// Macroblocks of `got` equal to `want`, and macroblocks holding any byte other than `mark`.
pub fn count_mbs(got: &[u8], want: &[u8], mark: u8) -> (usize, usize) {
    let (mut exact, mut touched) = (0, 0);
    for mb in 0..MB_W * MB_H {
        let (x, y) = (mb % MB_W * 16, mb / MB_W);
        let rows = || {
            (0..16).map(move |r| (y * 16 + r) * PROBE_W + x).chain((0..8).map(move |r| (PROBE_H + y * 8 + r) * PROBE_W + x))
        };
        exact += usize::from(rows().all(|at| got[at..at + 16] == want[at..at + 16]));
        touched += usize::from(rows().any(|at| got[at..at + 16].iter().any(|&b| b != mark)));
    }
    (exact, touched)
}

/// How a comparison case departs from what the driver ships.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbePatch {
    /// `REF_DPB_META` carries half the POC distance.
    pub meta_half: bool,
    /// An intra colocated picture's motion store repeats what the hardware wrote for an intra
    /// macroblock of a P picture ([`HW_INTRA_SLOT`], macroblock 0) instead of zeros.
    pub hw_intra: bool,
}

/// DPB slot of the P picture in [`Gop::Past`]; its macroblock 0 is intra.
pub const HW_INTRA_SLOT: usize = 1;
/// Bytes per macroblock of a colocated-MV store.
pub const COLOC_MB_BYTES: usize = 64;

impl ProbePatch {
    const SHIPPING: Self = Self { meta_half: false, hw_intra: false };

    /// [`build_h264_cmdbuf`] with this patch applied.
    pub fn build(&self, pic: &AvdH264PicParams, out: &mut AvdCmdStream) -> Result<(), AvdError> {
        if !self.meta_half {
            return build_h264_cmdbuf(pic, out);
        }
        let mut pic = pic.clone();
        pic.refs.iter_mut().for_each(|r| r.poc_diff /= 2);
        build_h264_cmdbuf(&pic, out)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProbeCase {
    pub name: &'static str,
    pub shape: ProbeShape,
    pub patch: ProbePatch,
}

impl ProbeCase {
    /// Whether the gate needs this case; the others only explain a failure.
    pub fn ships(&self) -> bool {
        self.patch == ProbePatch::SHIPPING
    }
}

/// CABAC, no motion, every B macroblock skipped.
const fn cabac(gop: Gop, temporal: bool, wp: u8) -> ProbeShape {
    ProbeShape { gop, cabac: true, temporal, wp, moving: false, b_mb: Mb::Skip, slices: [1; 3] }
}

/// CAVLC, spatial direct, no motion, no weights, every B macroblock of kind `b_mb`.
const fn cavlc(b_mb: Mb) -> ProbeShape {
    ProbeShape { cabac: false, b_mb, ..cabac(Gop::Between, false, 0) }
}

/// CAVLC with motion in every inter picture.
const fn moving(gop: Gop, temporal: bool, wp: u8) -> ProbeShape {
    ProbeShape { cabac: false, moving: true, ..cabac(gop, temporal, wp) }
}

const fn ship(name: &'static str, shape: ProbeShape) -> ProbeCase {
    ProbeCase { name, shape, patch: ProbePatch::SHIPPING }
}

const HALF: ProbePatch = ProbePatch { meta_half: true, ..ProbePatch::SHIPPING };
const HW_INTRA: ProbePatch = ProbePatch { hw_intra: true, ..ProbePatch::SHIPPING };

/// Every kind of B picture with the shipping words, then the comparisons.
pub const PROBE_CASES: [ProbeCase; 27] = [
    ship("ctl-p", moving(Gop::Control, false, 0)),
    ship("b-spatial-wp0", cabac(Gop::Between, false, 0)),
    ship("b-spatial-wp2", cabac(Gop::Between, false, 2)),
    ship("b-spatial-mv", moving(Gop::Between, false, 0)),
    ship("b-temporal-still", cabac(Gop::Between, true, 2)),
    ship("b-temporal-wp0", moving(Gop::Between, true, 0)),
    ship("b-temporal-wp2", moving(Gop::Between, true, 2)),
    ship("b-past", cabac(Gop::Past, false, 0)),
    ship("b-past-spatial-mv", moving(Gop::Past, false, 0)),
    ship("b-past-temporal", moving(Gop::Past, true, 0)),
    ship("b-cavlc-skip", cavlc(Mb::Skip)),
    ship("b-cavlc-pcm", cavlc(Mb::Pcm)),
    ship("b-cavlc-l0", cavlc(Mb::L0)),
    ship("b-cavlc-l1", cavlc(Mb::L1)),
    ship("b-cavlc-bi", cavlc(Mb::Bi)),
    ship("b-slices-cabac", ProbeShape { slices: [1, 2, 1], ..cabac(Gop::Between, false, 2) }),
    ship("b-slices-spatial", ProbeShape { slices: [1, 3, 1], ..moving(Gop::Between, false, 0) }),
    ship("b-slices-temporal", ProbeShape { slices: [1, 2, 1], ..moving(Gop::Between, true, 0) }),
    ship("ip-slices", ProbeShape { slices: [2, 1, 3], ..moving(Gop::Control, false, 0) }),
    ship("gop-two-b-spatial", moving(Gop::TwoB, false, 0)),
    ship("gop-two-b-temporal", moving(Gop::TwoB, true, 2)),
    ship("gop-pyramid-spatial", moving(Gop::Pyramid, false, 2)),
    ship("gop-pyramid-temporal", moving(Gop::Pyramid, true, 2)),
    ship("gop-evict-temporal", moving(Gop::Evict, true, 0)),
    ship("b-far-temporal", moving(Gop::Far, true, 2)),
    ProbeCase { name: "b-far-meta-half", shape: moving(Gop::Far, true, 2), patch: HALF },
    ProbeCase { name: "b-past-hw-intra", shape: moving(Gop::Past, false, 0), patch: HW_INTRA },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::{AvdDpbSlotDvas, AvdH264BufferLayout, AvdH264SliceType};
    use crate::h264::{AvdH264Parser, AvdSessionAddresses, PreparedH264Picture};

    struct Run {
        bs: Vec<u8>,
        cmd: AvdCmdStream,
        pic: PreparedH264Picture,
    }

    /// Runs a case through the shipping parser and builder, picture by picture.
    fn run(case: &ProbeCase) -> (Vec<AvdDpbSlotDvas>, Vec<Run>) {
        let count = case.shape.gop.max_refs() + 1;
        let layout = AvdH264BufferLayout::compute(PROBE_W as u32, PROBE_H as u32, count).unwrap();
        let slots: Vec<AvdDpbSlotDvas> = (0..count as u64)
            .map(|i| AvdDpbSlotDvas::from_contiguous(0x100_0200_0000 + i * 0x10_0000, &layout))
            .collect();
        let addrs = AvdSessionAddresses {
            fifo_slot: 0,
            scratch_pipe0: 0x100_0100_0000,
            scratch_a: 0x100_0101_0000,
            scratch_b: 0x100_0102_0000,
            scratch_c: 0x100_0103_0000,
            scratch_d: 0x100_0104_0000,
            coloc_a: 0x100_0105_0000,
            dpb_slots: &slots,
            out_y: 0x100_0110_0000,
            out_y_stride: 128,
            out_uv: 0x100_0111_0000,
            out_uv_stride: 128,
            bitstream_dva: 0x100_0112_0000,
        };
        let mut parser = AvdH264Parser::new(count);
        let clip = case.shape.clip();
        let mut out = Vec::new();
        for (au, want) in clip.aus.iter().zip(case.shape.gop.pics()) {
            let (mut bs, mut cmd) = (Vec::new(), AvdCmdStream::default());
            let pic = parser.prepare_access_unit(au, &addrs, &mut bs).unwrap().unwrap();
            let ty = [AvdH264SliceType::P, AvdH264SliceType::B, AvdH264SliceType::I][want.ty as usize];
            assert!(pic.pic_params.slices.iter().all(|s| (s.slice_type, s.slice_qp) == (ty, SLICE_QP)));
            assert_eq!((pic.poc, pic.is_ref), (want.poc, want.is_ref));
            case.patch.build(&pic.pic_params, &mut cmd).unwrap();
            parser.commit_picture(&pic);
            out.push(Run { bs, cmd, pic });
        }
        (slots, out)
    }

    fn case(name: &str) -> &'static ProbeCase {
        PROBE_CASES.iter().find(|c| c.name == name).unwrap()
    }

    #[test]
    fn slice_headers_strip_to_exactly_the_cabac_slice_data() {
        for c in PROBE_CASES.iter().filter(|c| c.shape.cabac && c.shape.slices == [1; 3]) {
            for (r, want) in run(c).1.iter().zip(&c.shape.clip().payloads) {
                assert_eq!(&r.bs, want, "{}", c.name);
            }
        }
    }

    /// The motion stores each picture names: its own in the header, and after each B `SLICE_CMD` that
    /// of the colocated picture. No picture may name a reference's store as its own.
    #[test]
    fn every_picture_writes_its_own_motion_store_and_b_slices_read_the_colocated_one() {
        for c in &PROBE_CASES {
            let (slots, pics) = run(c);
            let mut decoded: Vec<(i32, usize)> = Vec::new();
            for (r, want) in pics.iter().zip(c.shape.gop.pics()) {
                let (w, own) = (&r.cmd.words, slots[r.pic.cur_dpb_slot].coloc as u32);
                assert!(r.pic.pic_params.refs.iter().all(|e| e.dvas.coloc as u32 != own), "{}", c.name);
                let inter = want.ty != Ty::I;
                assert_eq!(inter && w[44] == own, inter, "{}", c.name);
                let cmds: Vec<usize> = (0..w.len()).filter(|&i| w[i] >> 20 == 0x2d0).collect();
                assert_eq!(cmds.len(), c.shape.slices[want.ty as usize]);
                // `RefPicList1[0]`: the nearest future picture, else the older of the two past ones.
                let col = decoded.iter().filter(|d| d.0 > want.poc).min().or(decoded.first());
                for i in cmds {
                    assert_eq!(w[i] >> 18 & 1, u32::from(want.ty == Ty::B), "{}", c.name);
                    if want.ty == Ty::B {
                        assert_eq!(w[i + 1..i + 3], [slots[col.unwrap().1].coloc as u32, 0x100], "{}", c.name);
                        assert_eq!(w[i] >> 15 & 1, u32::from(c.shape.temporal));
                    }
                    assert!([0x2b00_0000, 0x2b00_0400].contains(&w[i + if want.ty == Ty::B { 3 } else { 1 }]));
                }
                let clear: &[usize] = if c.shape.gop == Gop::Past && want.ty == Ty::B { &[0] } else { &[] };
                assert_eq!(r.pic.clear_coloc_slots, clear, "{}", c.name);
                if want.is_ref {
                    decoded.push((want.poc, r.pic.cur_dpb_slot));
                }
            }
        }
    }

    #[test]
    fn b_picture_words_match_the_stream_that_decoded_on_hardware() {
        let (slots, pics) = run(case("b-spatial-wp0"));
        let w = &pics[2].cmd.words;
        assert_eq!((w.len(), w[1], w[50], w[59]), (84, 0x2db8_12e0, 0x1100_0002, 0x1101_fffa));
        assert_eq!(w[75..81], [0x2dc0_0000, 0x2dc0_0101, 0x2dd0_0000, 0x2a00_0000, 0x0000_5007, 0x2d04_0000]);
        assert_eq!(w[81..], [slots[1].coloc as u32, 0x100, 0x2b00_0400]);

        let words = |name: &str| run(case(name)).1.pop().unwrap().cmd.words;
        let (full, half) = (words("b-far-temporal"), words("b-far-meta-half"));
        let diff: Vec<(usize, u32, u32)> = (0..full.len()).filter(|&i| full[i] != half[i]).map(|i| (i, full[i], half[i])).collect();
        assert_eq!(diff, [(50, 0x1100_0018, 0x1100_000c), (59, 0x1101_ffb8, 0x1101_ffdc)]);
        // P8 is entry 1 of the reference table when P16 stores its motion and entry 0 when b12 reads it.
        let evict = run(case("gop-evict-temporal")).1;
        assert_eq!([2, 3].map(|k| evict[k].pic.pic_params.slices[0].ref_list_l0.clone()), [[1], [0]]);
    }

    #[test]
    fn mb_counts_tell_exact_partial_and_untouched_pictures_apart() {
        let want = PROBE_CASES[1].shape.clip().nv12[2].clone();
        assert_eq!(count_mbs(&want, &want, 0xa5), (48, 48));
        let mut got = vec![0xa5; want.len()];
        assert_eq!(count_mbs(&got, &want, 0xa5), (0, 0));
        // Macroblock 9 is column 1 of row 1: right luma and chroma, then a luma-only macroblock 0.
        for row in (16..32).chain(PROBE_H + 8..PROBE_H + 16) {
            let at = row * PROBE_W + 16;
            got[at..at + 16].copy_from_slice(&want[at..at + 16]);
        }
        got[3] = 1;
        assert_eq!(count_mbs(&got, &want, 0xa5), (1, 2));
    }

    /// These exact streams decoded to these exact pictures on two independent decoders (a hardware
    /// and a software one), so a gate failure is the command words' and never the clip's.
    #[test]
    fn clips_are_the_ones_checked_against_independent_decoders() {
        let crcs: Vec<(&str, u32)> = PROBE_CASES
            .iter()
            .filter(|c| c.ships())
            .map(|c| {
                let clip = c.shape.clip();
                (c.name, makepad_os_core::crc32::crc32_ieee(&[clip.aus.concat(), clip.nv12.concat()].concat()))
            })
            .collect();
        assert_eq!(crcs, CLIP_CRCS);
    }

    const CLIP_CRCS: [(&str, u32); 25] = [
        ("ctl-p", 0x874b_0794),
        ("b-spatial-wp0", 0x5fd4_384d),
        ("b-spatial-wp2", 0x784f_37a8),
        ("b-spatial-mv", 0x2466_4983),
        ("b-temporal-still", 0x29b4_a1da),
        ("b-temporal-wp0", 0xa512_c483),
        ("b-temporal-wp2", 0x31f0_5189),
        ("b-past", 0x2b3d_e3a5),
        ("b-past-spatial-mv", 0xc2d0_f9bb),
        ("b-past-temporal", 0xc1c5_7216),
        ("b-cavlc-skip", 0x97cd_fe47),
        ("b-cavlc-pcm", 0x55f5_ffe0),
        ("b-cavlc-l0", 0xce57_d81d),
        ("b-cavlc-l1", 0xafd5_64df),
        ("b-cavlc-bi", 0x8b0d_ec97),
        ("b-slices-cabac", 0x3286_b651),
        ("b-slices-spatial", 0x3bcb_2a49),
        ("b-slices-temporal", 0xeb43_fc71),
        ("ip-slices", 0x49c6_2305),
        ("gop-two-b-spatial", 0x55d1_96a7),
        ("gop-two-b-temporal", 0xfcf0_abe2),
        ("gop-pyramid-spatial", 0xc770_dcb5),
        ("gop-pyramid-temporal", 0x8ffc_9aca),
        ("gop-evict-temporal", 0x1bff_1f7d),
        ("b-far-temporal", 0x3bfc_db28),
    ];
}
