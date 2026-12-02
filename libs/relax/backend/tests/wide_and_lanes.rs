//! Four back-end shapes against their meaning in Rust, with and without each one's switch and
//! under register pressure: the add of a carry (`adds` / `adc`, `-adc`), a 128-bit product as
//! `mulhi` and `mul` of the same operands (one x64 `mul`, `-mulpair`), float lanes moved between
//! vector and float registers without a general one (arm64, `-lanemov`), and signed casts of
//! values already sign-extended (arm64, `-signabove`).
#![cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
use relax_backend::{exec::Code, rir::*};

#[cfg(target_arch = "x86_64")]
fn compile(o: &mut relax_session::Options, f: &Func) -> Vec<u8> {
    o.cpu = relax_backend::x64::detect_cpu(o);
    let env = relax_backend::x64::Env::standalone(true);
    let c = relax_backend::x64::compile(o, f, &env).unwrap();
    c.code[..c.text_len as usize].to_vec()
}
#[cfg(target_arch = "aarch64")]
fn compile(o: &mut relax_session::Options, f: &Func) -> Vec<u8> {
    let env = relax_backend::arm64::Env::standalone(true);
    let c = relax_backend::arm64::compile(o, f, &env).unwrap();
    c.code[..c.text_len as usize].to_vec()
}

const U: IntTy = IntTy { bits: 64, signed: false };
const S: IntTy = IntTy { bits: 64, signed: true };
const LIVE: usize = 28;

/// Runs f(input, output) with each switch set; `check` sees the output.
fn run_all(build: impl Fn() -> Func, input: &[u64], words: usize, check: impl Fn(&[u64], &str)) {
    for off in [&[][..], &["-adc"], &["-mulpair"], &["-lanemov"], &["-signabove"]] {
        let mut o = relax_session::Options::default();
        o.opt.push("+checkra".into());
        o.opt.extend(off.iter().map(|s| s.to_string()));
        let f = build();
        let code = Code::new(&compile(&mut o, &f)).unwrap();
        // SAFETY: the body reads `input` and writes `words` words at the second pointer.
        let run: extern "C" fn(*const u64, *mut u64) = unsafe { std::mem::transmute(code.ptr()) };
        let mut out = vec![0u64; words];
        run(input.as_ptr(), out.as_mut_ptr());
        check(&out, &format!("{off:?}"));
    }
}

struct B {
    f: Func,
    insts: Vec<Inst>,
    input: VReg,
    output: VReg,
    at: i32,
}
impl B {
    fn new() -> B {
        let mut f = Func::new("wide".into(), 0);
        let (input, output) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![input, output];
        B { f, insts: Vec::new(), input, output, at: 0 }
    }
    fn reg(&mut self) -> VReg {
        self.f.vreg(Cls::I)
    }
    fn load(&mut self, word: usize) -> VReg {
        let d = self.reg();
        self.insts.push(Inst::Load(Mem::Int(8, false), d, self.input, 8 * word as i32));
        d
    }
    fn bin(&mut self, op: IOp, it: IntTy, a: VReg, b: VReg) -> VReg {
        let d = self.reg();
        self.insts.push(Inst::IBin(op, it, d, a, b));
        d
    }
    fn out(&mut self, v: VReg) {
        self.insts.push(Inst::Store(Mem::Int(8, false), self.output, self.at, v));
        self.at += 8;
    }
    /// LIVE values loaded now and written at the end: registers run short in between.
    fn pressure(&mut self) -> Vec<VReg> {
        (0..LIVE).map(|k| self.load(k)).collect()
    }
    fn finish(mut self) -> Func {
        let b = self.f.block() as usize;
        self.f.blocks[b].pos = vec![0; self.insts.len()];
        self.f.blocks[b].insts = self.insts;
        self.f.blocks[b].term = Term::Ret(Vec::new());
        self.f.verify().unwrap();
        self.f
    }
}

const EDGES: [u64; 8] = [0, 1, 2, u64::MAX, u64::MAX - 1, 1 << 63, (1 << 63) - 1, 0x9e37_79b9_7f4a_7c15];

#[test]
fn carries_add_as_u128_does() {
    for round in 0..EDGES.len() {
        let input: Vec<u64> = (0..LIVE).map(|k| EDGES[(k * 3 + round) % EDGES.len()]).collect();
        // per case: x = (w0, w1) + (w2, w3), the carry compare in each of its forms; then the sum
        // written over its own first operand, and a three-word chain
        let build = || {
            let mut b = B::new();
            let kept = b.pressure();
            for form in 0..3 {
                let [lo0, hi0, lo1, hi1] = [0, 1, 2, 3].map(|k| b.load((k + form) % LIVE));
                let low = b.bin(IOp::Add, U, lo0, lo1);
                let c = b.reg();
                b.insts.push(match form {
                    0 => Inst::ICmp(Cond::Lt, false, c, low, lo0),
                    1 => Inst::ICmp(Cond::Lt, false, c, low, lo1),
                    _ => Inst::ICmp(Cond::Gt, false, c, lo1, low),
                });
                let t = b.bin(IOp::Add, U, hi0, c);
                let high = b.bin(IOp::Add, U, t, hi1);
                b.out(low);
                b.out(high);
            }
            let [x, y, z] = [4, 5, 6].map(|k| b.load(k));
            // x += y (the first operand written), carry into z
            b.insts.push(Inst::IBin(IOp::Add, U, x, x, y));
            let c = b.reg();
            b.insts.push(Inst::ICmp(Cond::Lt, false, c, x, y));
            let r = b.bin(IOp::Add, U, c, z);
            b.out(x);
            b.out(r);
            let mut carry = b.load(7);
            for k in 8..14 {
                let (v, w) = (b.load(k), b.load(k + 6));
                let sum = b.bin(IOp::Add, U, v, w);
                let c = b.reg();
                b.insts.push(Inst::ICmp(Cond::Lt, false, c, sum, w));
                let next = b.bin(IOp::Add, U, carry, c);
                b.out(sum);
                carry = next;
            }
            b.out(carry);
            for v in kept {
                b.out(v);
            }
            b.finish()
        };
        let mut want = Vec::new();
        for form in 0..3 {
            let w = |k: usize| input[(k + form) % LIVE];
            let (low, c) = w(0).overflowing_add(w(2));
            want.extend([low, w(1).wrapping_add(c as u64).wrapping_add(w(3))]);
        }
        let (x, c) = input[4].overflowing_add(input[5]);
        want.extend([x, (c as u64).wrapping_add(input[6])]);
        let mut carry = input[7];
        for k in 8..14 {
            let (sum, c) = input[k].overflowing_add(input[k + 6]);
            want.push(sum);
            carry = carry.wrapping_add(c as u64);
        }
        want.push(carry);
        want.extend_from_slice(&input);
        run_all(build, &input, want.len(), |got, off| assert_eq!(got, want, "carries, round {round} {off}"));
    }
}

#[test]
fn both_halves_of_a_product() {
    for round in 0..EDGES.len() {
        let input: Vec<u64> = (0..LIVE).map(|k| EDGES[(k * 5 + round) % EDGES.len()]).collect();
        let build = || {
            let mut b = B::new();
            let kept = b.pressure();
            for k in 0..8 {
                let it = if k % 2 == 0 { U } else { S };
                let (x, y) = (b.load(k), b.load(if k == 6 { k } else { k + 8 }));
                let high = b.bin(IOp::MulHi, it, x, y);
                let low = if k % 4 < 2 { b.bin(IOp::Mul, U, x, y) } else { b.bin(IOp::Mul, S, y, x) };
                b.out(high);
                b.out(low);
            }
            // the high half written over an operand: the low half is of the new value
            let (x, y) = (b.load(7), b.load(15));
            b.insts.push(Inst::IBin(IOp::MulHi, S, x, x, y));
            let low = b.bin(IOp::Mul, U, x, y);
            b.out(low);
            for v in kept {
                b.out(v);
            }
            b.finish()
        };
        let high = |signed: bool, x: u64, y: u64| if signed { ((x as i64 as i128 * y as i64 as i128) >> 64) as u64 } else { ((x as u128 * y as u128) >> 64) as u64 };
        let mut want = Vec::new();
        for k in 0..8usize {
            let (x, y) = (input[k], input[if k == 6 { k } else { k + 8 }]);
            want.extend([high(k % 2 == 1, x, y), x.wrapping_mul(y)]);
        }
        want.push(high(true, input[7], input[15]).wrapping_mul(input[15]));
        want.extend_from_slice(&input);
        run_all(build, &input, want.len(), |got, off| assert_eq!(got, want, "products, round {round} {off}"));
    }
}

const FLOATS: [u64; 8] = [0x8000_0000_0000_0000, 0x7ff8_0000_dead_beef, 0xfff0_0000_0000_0001, 0x7ff0_0000_0000_0000, 0x3ff0_0000_0000_0000, 0x7fc0_1234_ffc5_4321, 0, 0x0000_0000_0000_0001];

#[test]
fn float_lanes_keep_their_bits() {
    for round in 0..FLOATS.len() {
        let input: Vec<u64> = (0..LIVE).map(|k| FLOATS[(k + round) % FLOATS.len()]).collect();
        let build = || {
            let mut b = B::new();
            let v = b.f.vreg(Cls::V128);
            b.insts.push(Inst::VLoad(v, b.input, 0));
            // each f64 lane and each f32 lane as a float, stored from its float register
            for (w, lanes) in [(VW::D, 2u8), (VW::S, 4)] {
                for k in 0..lanes {
                    let t = b.reg();
                    let x = b.f.vreg(if w == VW::D { Cls::F64 } else { Cls::F32 });
                    b.insts.push(Inst::VX(VX::Extract(w, k), t, v, v));
                    b.insts.push(Inst::Conv(Conv::BitsToF(w == VW::D), x, t));
                    b.insts.push(Inst::Store(if w == VW::D { Mem::F64 } else { Mem::F32 }, b.output, b.at, x));
                    b.at += 8;
                }
            }
            // vectors built from two floats' bits, both taken before either is used
            let (p, q) = (b.f.vreg(Cls::F64), b.f.vreg(Cls::F64));
            b.insts.push(Inst::Load(Mem::F64, p, b.input, 16));
            b.insts.push(Inst::Load(Mem::F64, q, b.input, 24));
            for build in 0..4 {
                let (tp, tq) = (b.reg(), b.reg());
                let (made, full) = (b.f.vreg(Cls::V128), b.f.vreg(Cls::V128));
                b.insts.push(Inst::Conv(Conv::FToBits(true), tp, p));
                b.insts.push(Inst::Conv(Conv::FToBits(true), tq, q));
                match build {
                    0 => {
                        b.insts.push(Inst::VX(VX::FromLo64, made, tp, tp));
                        b.insts.push(Inst::VX(VX::Insert(VW::D, 1), full, made, tq));
                    }
                    1 => {
                        b.insts.push(Inst::VX(VX::Splat(VW::D), made, tp, tp));
                        b.insts.push(Inst::VX(VX::Insert(VW::D, 0), full, made, tq));
                    }
                    2 => {
                        b.insts.push(Inst::VX(VX::FromLo64, made, tq, tq));
                        b.insts.push(Inst::VX(VX::Insert(VW::D, 0), full, made, tp));
                    }
                    // the vector written in place
                    _ => {
                        b.insts.push(Inst::VX(VX::Splat(VW::D), full, tq, tq));
                        b.insts.push(Inst::VX(VX::Insert(VW::D, 1), full, full, tp));
                    }
                }
                b.insts.push(Inst::VStore(b.output, b.at, full));
                b.at += 16;
            }
            b.finish()
        };
        let mut want = vec![input[0], input[1]];
        for k in 0..4 {
            want.push((input[k / 2] >> (32 * (k % 2))) & 0xffff_ffff);
        }
        let (p, q) = (input[2], input[3]);
        want.extend([p, q, q, p, p, 0, q, p]);
        run_all(build, &input, want.len(), |got, off| assert_eq!(got, want, "lanes, round {round} {off}"));
    }
}

#[test]
fn signed_casts_of_extended_values() {
    let narrow: [u64; 8] = [0, 0x7f, 0x80, 0xffff_ffff, 0x8000_0000, 0x7fff_ffff, 0xffff_8000_0000_7fff, u64::MAX];
    for round in 0..narrow.len() {
        let input: Vec<u64> = (0..LIVE).map(|k| narrow[(k + round) % narrow.len()]).collect();
        let build = || {
            let mut b = B::new();
            for bytes in [1u8, 2, 4] {
                for signed in [false, true] {
                    let v = b.reg();
                    b.insts.push(Inst::Load(Mem::Int(bytes, signed), v, b.input, 0));
                    for bits in [8u8, 16, 32] {
                        let d = b.reg();
                        b.insts.push(Inst::Conv(Conv::IntToInt(IntTy { bits, signed: true }), d, v));
                        b.out(d);
                    }
                }
            }
            // narrow arithmetic, signed (kept extended) and unsigned (not), then a signed cast
            for bits in [8u8, 16, 32] {
                for signed in [false, true] {
                    for op in [IOp::Add, IOp::Sub, IOp::Mul] {
                        let it = IntTy { bits, signed };
                        let load = |b: &mut B, word: usize| {
                            let v = b.reg();
                            b.insts.push(Inst::Load(Mem::Int(bits / 8, signed), v, b.input, 8 * word as i32));
                            v
                        };
                        let (x, y) = (load(&mut b, 1), load(&mut b, 2));
                        let r = b.bin(op, it, x, y);
                        let (copy, d, wide) = (b.reg(), b.reg(), b.reg());
                        b.insts.push(Inst::Mov(copy, r));
                        b.insts.push(Inst::Conv(Conv::IntToInt(IntTy { bits, signed: true }), d, copy));
                        b.insts.push(Inst::Conv(Conv::IntToInt(IntTy { bits: 32, signed: true }), wide, d));
                        b.out(d);
                        b.out(wide);
                    }
                }
            }
            b.finish()
        };
        let sext = |v: u64, bits: u32| ((v << (64 - bits)) as i64 >> (64 - bits)) as u64;
        let mut want = Vec::new();
        for bytes in [1u32, 2, 4] {
            for signed in [false, true] {
                let v = if signed { sext(input[0], 8 * bytes) } else { input[0] & (u64::MAX >> (64 - 8 * bytes)) };
                for bits in [8, 16, 32] {
                    want.push(sext(v, bits));
                }
            }
        }
        for bits in [8u32, 16, 32] {
            for _ in [false, true] {
                for op in 0..3 {
                    let (x, y) = (input[1], input[2]);
                    let r = match op {
                        0 => x.wrapping_add(y),
                        1 => x.wrapping_sub(y),
                        _ => x.wrapping_mul(y),
                    };
                    let d = sext(r, bits);
                    want.extend([d, sext(d, 32)]);
                }
            }
        }
        run_all(build, &input, want.len(), |got, off| assert_eq!(got, want, "casts, round {round} {off}"));
    }
}

/// On x64 a product's two halves are one `mul`.
#[cfg(target_arch = "x86_64")]
#[test]
fn a_product_pair_is_one_mul() {
    for (off, imuls) in [(false, 0), (true, 1)] {
        let mut b = B::new();
        let (x, y) = (b.load(0), b.load(1));
        let high = b.bin(IOp::MulHi, U, x, y);
        let low = b.bin(IOp::Mul, U, x, y);
        b.out(high);
        b.out(low);
        let mut o = relax_session::Options::default();
        if off {
            o.opt.push("-mulpair".into());
        }
        let code = compile(&mut o, &b.finish());
        let m: Vec<String> = relax_backend::asm::dis_x64::decode(&code, 0).into_iter().map(|i| i.mnem).collect();
        assert_eq!((m.iter().filter(|x| *x == "mul").count(), m.iter().filter(|x| *x == "imul").count()), (1, imuls), "{m:?}");
    }
}
