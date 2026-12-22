//! Leaf functions proven from their RIR to the machine code this back end emits for them, at the
//! optimised tier's settings (simplify, address modes, thorough register allocation): one proof
//! covers the passes, instruction selection, register allocation and encoding. A broken fold and
//! a wrong encoding are both refuted with inputs. Each host checks its own emitter; with the
//! `cross-backends` feature every host checks both.
use relax_backend::bv::{verify_native_against_rir, NativeAbi, NativeArch, NativeClass, NativeParam, NativeVerifyResult, ProofBudget};
use relax_backend::passes;
use relax_backend::rir::*;
use relax_session::Options;

const U8: IntTy = IntTy { bits: 8, signed: false };
const I8: IntTy = IntTy { bits: 8, signed: true };
const U16: IntTy = IntTy { bits: 16, signed: false };
const I16: IntTy = IntTy { bits: 16, signed: true };

const ARCHS: &[NativeArch] = &[
    #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
    NativeArch::X86_64,
    #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
    NativeArch::Aarch64,
];

/// The CPUs compiled for: none of the optional extensions, then (x86-64) AVX2 with the bit
/// instructions, whose encodings differ
fn cpus(arch: NativeArch) -> Vec<Options> {
    let mut base = Options::default();
    base.cpu = Default::default();
    // (never the host's own: a test's code is the same everywhere)
    base.cpu.arm_lse = Some(false);
    let mut out = vec![base.clone()];
    if arch == NativeArch::X86_64 {
        let c = &mut base.cpu;
        (c.avx, c.avx2, c.bmi1, c.bmi2, c.popcnt, c.lzcnt) = (true, true, true, true, true, true);
        out.push(base);
    }
    out
}

fn optimize(o: &Options, f: &Func) -> Func {
    let mut g = f.clone();
    passes::simplify(o, &mut g, None, true, true);
    passes::addr_modes(&mut g);
    passes::rotate_loops(&mut g);
    g.verify().unwrap();
    g
}

fn compile(arch: NativeArch, o: &Options, f: &Func) -> Compiled {
    let c = match arch {
        #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
        NativeArch::X86_64 => relax_backend::x64::compile(o, f, &relax_backend::x64::Env::standalone(true)),
        #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
        NativeArch::Aarch64 => relax_backend::arm64::compile(o, f, &relax_backend::arm64::Env::standalone(true)),
        #[allow(unreachable_patterns)]
        _ => unreachable!("not an emitter of this build"),
    }
    .unwrap();
    assert!(c.relocs.is_empty() && c.part_calls.is_empty(), "{}: a leaf names no symbol", f.name);
    c
}

fn emit(arch: NativeArch, o: &Options, f: &Func) -> Vec<u8> {
    compile(arch, o, f).code
}

fn check(arch: NativeArch, f: &Func, code: &[u8], abi: &NativeAbi) -> NativeVerifyResult {
    verify_native_against_rir(arch, f, code, abi, ProofBudget::deterministic())
}

fn show(f: &Func, code: &[u8]) -> String {
    format!("{}code: {}", f.dump(), code.iter().map(|b| format!("{:02x}", b)).collect::<String>())
}

/// `f`'s optimised code proven against `f` as written, on every emitter and CPU
#[track_caller]
fn proved(f: &Func, abi: &NativeAbi) {
    for &arch in ARCHS {
        for o in cpus(arch) {
            let g = optimize(&o, f);
            let code = emit(arch, &o, &g);
            let r = check(arch, f, &code, abi);
            assert_eq!(r, NativeVerifyResult::ProvedFull, "{} on {:?}, avx2 {}\n{}", f.name, arch, o.cpu.avx2, show(&g, &code));
        }
    }
}

/// The same for a function of a slice: every length up to `min` at least
#[track_caller]
fn proved_to(f: &Func, abi: &NativeAbi, min: u16) {
    for &arch in ARCHS {
        for o in cpus(arch) {
            let g = optimize(&o, f);
            let code = emit(arch, &o, &g);
            let r = check(arch, f, &code, abi);
            let ok = matches!(r, NativeVerifyResult::ProvedFull) || matches!(r, NativeVerifyResult::ProvedBounded { max_len } if max_len >= min);
            assert!(ok, "{} on {:?}, avx2 {}: {:?}\n{}", f.name, arch, o.cpu.avx2, r, show(&g, &code));
        }
    }
}

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks[b as usize].insts.push(i);
    f.blocks[b as usize].pos.push(0);
}

/// An instruction into a new integer register
fn op(f: &mut Func, b: u32, i: impl FnOnce(VReg) -> Inst) -> VReg {
    let d = f.vreg(Cls::I);
    push(f, b, i(d));
    d
}

/// fn(one parameter per type) -> an integer: `body` fills the blocks it makes
fn leaf(name: &str, tys: &[IntTy], ret: IntTy, body: impl FnOnce(&mut Func, &[VReg])) -> (Func, NativeAbi) {
    let mut f = Func::new(name.into(), 0);
    let p: Vec<VReg> = tys.iter().map(|_| f.vreg(Cls::I)).collect();
    f.params = p.clone();
    f.rets = vec![Cls::I];
    f.block();
    body(&mut f, &p);
    f.verify().unwrap();
    let int = |t: IntTy| NativeClass::Int { bits: t.bits, signed: t.signed };
    let params = tys.iter().enumerate().map(|(k, &t)| NativeParam { name: format!("p{}", k), class: int(t), range: None }).collect();
    (f, NativeAbi { params, ret: Some(int(ret)) })
}

/// A straight-line [`leaf`]: `body` returns the result
fn line(name: &str, tys: &[IntTy], ret: IntTy, body: impl FnOnce(&mut Func, &[VReg]) -> VReg) -> (Func, NativeAbi) {
    leaf(name, tys, ret, |f, p| {
        let r = body(f, p);
        f.blocks[0].term = Term::Ret(vec![r]);
    })
}

#[test]
fn arithmetic() {
    for t in [U64, I64, U32, I32, U16, I16, U8, I8] {
        for o in [IOp::Add, IOp::Sub, IOp::Mul] {
            let (f, abi) = line(&format!("{:?}_{:?}", o, t), &[t, t], t, |f, p| op(f, 0, |d| Inst::IBin(o, t, d, p[0], p[1])));
            proved(&f, &abi);
        }
        for k in [1, -1, 10, 100] {
            let (f, abi) = line(&format!("add_mul_{}_{:?}", k, t), &[t], t, |f, p| {
                let x = op(f, 0, |d| Inst::IBinI(IOp::Add, t, d, p[0], k));
                op(f, 0, |d| Inst::IBinI(IOp::Mul, t, d, x, k))
            });
            proved(&f, &abi);
        }
        let (f, abi) = line(&format!("neg_{:?}", t), &[t], t, |f, p| op(f, 0, |d| Inst::INeg(t, d, p[0])));
        proved(&f, &abi);
    }
}

#[test]
fn bitwise_and_shifts() {
    for t in [U64, I64, U32, I32, U8] {
        for o in [IOp::And, IOp::Or, IOp::Xor] {
            let (f, abi) = line(&format!("{:?}_{:?}", o, t), &[t, t], t, |f, p| op(f, 0, |d| Inst::IBin(o, t, d, p[0], p[1])));
            proved(&f, &abi);
        }
        for o in [IOp::Shl, IOp::Shr] {
            let (f, abi) = line(&format!("{:?}_{:?}", o, t), &[t, U32], t, |f, p| {
                let k = op(f, 0, |d| Inst::IBinI(IOp::And, U32, d, p[1], t.bits as i64 - 1));
                op(f, 0, |d| Inst::IBin(o, t, d, p[0], k))
            });
            proved(&f, &abi);
            let (f, abi) = line(&format!("{:?}_3_{:?}", o, t), &[t], t, |f, p| op(f, 0, |d| Inst::IBinI(o, t, d, p[0], 3)));
            proved(&f, &abi);
        }
    }
    // a xorshift step, a field moved and merged: chains the selection may fuse
    let (f, abi) = line("xorshift", &[U64], U64, |f, p| {
        let mut x = p[0];
        for (o, k) in [(IOp::Shl, 13), (IOp::Shr, 7), (IOp::Shl, 17)] {
            let s = op(f, 0, |d| Inst::IBinI(o, U64, d, x, k));
            x = op(f, 0, |d| Inst::IBin(IOp::Xor, U64, d, x, s));
        }
        x
    });
    proved(&f, &abi);
    let (f, abi) = line("field", &[U32, U32], U32, |f, p| {
        let a = op(f, 0, |d| Inst::IBinI(IOp::Shr, U32, d, p[0], 8));
        let a = op(f, 0, |d| Inst::IBinI(IOp::And, U32, d, a, 0xff));
        let b = op(f, 0, |d| Inst::IBinI(IOp::Shl, U32, d, p[1], 16));
        op(f, 0, |d| Inst::IBin(IOp::Or, U32, d, a, b))
    });
    proved(&f, &abi);
}

#[test]
fn extensions() {
    for from in [U64, U32, I32] {
        for to in [U8, I8, U16, I16, U32, I32] {
            let (f, abi) = line(&format!("{:?}_to_{:?}", from, to), &[from], I64, |f, p| {
                let x = op(f, 0, |d| Inst::Conv(Conv::IntToInt(to), d, p[0]));
                op(f, 0, |d| Inst::Conv(Conv::IntToInt(I64), d, x))
            });
            proved(&f, &abi);
        }
    }
}

const CONDS: [Cond; 6] = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge];

#[test]
fn branches_and_selects() {
    for t in [U64, I64] {
        for c in CONDS {
            let (f, abi) = line(&format!("sel_{:?}_{:?}", c, t), &[t, t, t, t], t, |f, p| {
                let b = op(f, 0, |d| Inst::ICmp(c, t.signed, d, p[0], p[1]));
                op(f, 0, |d| Inst::Sel(d, b, p[2], p[3]))
            });
            proved(&f, &abi);
            // two returns of different work, the condition against a constant
            let (f, abi) = leaf(&format!("branch_{:?}_{:?}", c, t), &[t, t], t, |f, p| {
                let (b1, b2) = (f.block(), f.block());
                let b = op(f, 0, |d| Inst::ICmpI(c, t.signed, d, p[0], 7));
                f.blocks[0].term = Term::Branch(b, b1, b2);
                let x = op(f, b1, |d| Inst::IBin(IOp::Mul, t, d, p[0], p[1]));
                f.blocks[b1 as usize].term = Term::Ret(vec![x]);
                let y = op(f, b2, |d| Inst::IBin(IOp::Xor, t, d, p[0], p[1]));
                f.blocks[b2 as usize].term = Term::Ret(vec![y]);
            });
            proved(&f, &abi);
        }
    }
}

/// More values live at once than either machine has registers, so some are spilled and reloaded
#[test]
fn spills() {
    let (f, abi) = line("spills", &[U64, U64, U64, U64], U64, |f, p| {
        let vals: Vec<VReg> = (0..36).map(|k| {
            let x = op(f, 0, |d| Inst::IBinI(IOp::Add, U64, d, p[k % 4], 3 * k as i64 + 1));
            op(f, 0, |d| Inst::IBin(IOp::Xor, U64, d, x, p[(k / 4) % 4]))
        }).collect();
        // summed in the order defined, then mixed in again: every value lives across the first pass
        let mut acc = p[0];
        for o in [IOp::Add, IOp::Xor] {
            for &v in &vals {
                acc = op(f, 0, |d| Inst::IBin(o, U64, d, acc, v));
            }
        }
        acc
    });
    for &arch in ARCHS {
        let o = &cpus(arch)[0];
        assert!(compile(arch, o, &optimize(o, &f)).frame_size > 0, "{:?}: nothing was spilled", arch);
    }
    proved(&f, &abi);
}

fn slice_abi(elem_size: u8, mutable: bool, more: &[IntTy], ret: Option<IntTy>) -> NativeAbi {
    let int = |t: IntTy| NativeClass::Int { bits: t.bits, signed: t.signed };
    let mut params = vec![NativeParam { name: "xs".into(), class: NativeClass::Buf { elem_size, mutable }, range: None }, NativeParam { name: "n".into(), class: NativeClass::Len { buf: 0 }, range: None }];
    params.extend(more.iter().map(|&t| NativeParam { name: "k".into(), class: int(t), range: None }));
    NativeAbi { params, ret: ret.map(int) }
}

/// for x in xs { acc = acc <o> x } with a pointer stepped to the end; `store`: x <o> k written
/// back instead of accumulated
fn slice_loop(name: &str, o: IOp, elem: IntTy, store: bool) -> Func {
    let size = elem.bits / 8;
    let mem = Mem::Int(size, elem.signed);
    let mut f = Func::new(name.into(), 0);
    let (p, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![p, n];
    let k = f.vreg(Cls::I);
    if store {
        f.params.push(k);
        f.noalias = vec![p];
    } else {
        f.rets = vec![Cls::I];
    }
    let (b0, b1, b2, b3) = (f.block(), f.block(), f.block(), f.block());
    let acc = f.vreg(Cls::I);
    push(&mut f, b0, Inst::Iconst(acc, 0));
    let bytes = op(&mut f, b0, |d| Inst::IBinI(IOp::Shl, U64, d, n, size.trailing_zeros() as i64));
    let end = op(&mut f, b0, |d| Inst::IBin(IOp::Add, U64, d, p, bytes));
    f.blocks[b0 as usize].term = Term::Jump(b1);
    f.blocks[b1 as usize].term = Term::BranchCmp(Cmp::R(Cond::Eq, false, p, end), b3, b2);
    let x = op(&mut f, b2, |d| Inst::Load(mem, d, p, 0));
    if store {
        let y = op(&mut f, b2, |d| Inst::IBin(o, elem, d, x, k));
        push(&mut f, b2, Inst::Store(mem, p, 0, y));
    } else {
        push(&mut f, b2, Inst::IBin(o, I64, acc, acc, x));
    }
    push(&mut f, b2, Inst::IBinI(IOp::Add, U64, p, p, size as i64));
    f.blocks[b2 as usize].term = Term::Jump(b1);
    f.blocks[b3 as usize].term = Term::Ret(if store { vec![] } else { vec![acc] });
    f.verify().unwrap();
    f
}

#[test]
fn loops_and_reductions() {
    for (o, elem) in [(IOp::Add, U32), (IOp::Add, I32), (IOp::Xor, U64), (IOp::Add, U8), (IOp::Add, I16)] {
        let f = slice_loop(&format!("fold_{:?}_{:?}", o, elem), o, elem, false);
        proved_to(&f, &slice_abi(elem.bits / 8, false, &[], Some(I64)), 16);
    }
}

#[test]
fn stores() {
    for elem in [U32, U8] {
        let f = slice_loop(&format!("add_to_each_{:?}", elem), IOp::Add, elem, true);
        proved_to(&f, &slice_abi(elem.bits / 8, true, &[elem], None), 8);
    }
}

/// fn(xs, n) -> if n > 3 { xs[1] - xs[3] } else { 0 }: fixed-offset and indexed loads of each
/// width and signedness
#[test]
fn guarded_loads() {
    for elem in [U8, I8, U16, I16, U32, I32, U64] {
        let size = elem.bits / 8;
        let mut f = Func::new(format!("loads_{:?}", elem), 0);
        let (p, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![p, n];
        f.rets = vec![Cls::I];
        let (b0, b1, b2) = (f.block(), f.block(), f.block());
        f.blocks[b0 as usize].term = Term::BranchCmp(Cmp::K(Cond::Gt, false, n, 3), b1, b2);
        let mem = Mem::Int(size, elem.signed);
        let x = op(&mut f, b1, |d| Inst::Load(mem, d, p, size as i32));
        let i = op(&mut f, b1, |d| Inst::Iconst(d, 3));
        let y = op(&mut f, b1, |d| Inst::LoadX(mem, d, p, i, size.trailing_zeros() as u8, 0));
        let r = op(&mut f, b1, |d| Inst::IBin(IOp::Sub, I64, d, x, y));
        f.blocks[b1 as usize].term = Term::Ret(vec![r]);
        let z = op(&mut f, b2, |d| Inst::Iconst(d, 0));
        f.blocks[b2 as usize].term = Term::Ret(vec![z]);
        f.verify().unwrap();
        proved_to(&f, &slice_abi(size, false, &[], Some(I64)), 16);
    }
}

fn sub() -> (Func, NativeAbi) {
    line("sub", &[U64, U64], U64, |f, p| op(f, 0, |d| Inst::IBin(IOp::Sub, U64, d, p[0], p[1])))
}

#[track_caller]
fn refuted(arch: NativeArch, f: &Func, code: &[u8], abi: &NativeAbi) {
    match check(arch, f, code, abi) {
        NativeVerifyResult::Counterexample(ce) => {
            assert!(ce.input_desc.contains("p0 = ") && ce.expected_hex != ce.actual_hex, "{:?}", ce);
        }
        other => panic!("{} on {:?}: expected a counterexample, got {:?}\n{}", f.name, arch, other, show(f, code)),
    }
}

/// Folds wrong only for some inputs: `x / 8` of a signed x as an arithmetic shift (it rounds down,
/// not to zero), `x < x + 1` as true (it wraps), and x rounded up to a multiple of 8 as
/// `(x / 8 + 1) * 8` (one too many when it is one already) -- next to the right form, which is
/// proven
#[test]
fn a_broken_fold_is_refuted() {
    let (div, abi) = line("div8", &[I64], I64, |f, p| op(f, 0, |d| Inst::IBinI(IOp::Div, I64, d, p[0], 8)));
    let (shift, _) = line("div8", &[I64], I64, |f, p| op(f, 0, |d| Inst::IBinI(IOp::Shr, I64, d, p[0], 3)));
    let (less, _) = line("less", &[I64], I64, |f, p| {
        let y = op(f, 0, |d| Inst::IBinI(IOp::Add, I64, d, p[0], 1));
        op(f, 0, |d| Inst::ICmp(Cond::Lt, true, d, p[0], y))
    });
    let (yes, _) = line("less", &[I64], I64, |f, _| op(f, 0, |d| Inst::Iconst(d, 1)));
    // ((x + a) >> 3 + b) << 3
    let round = |a: i64, b: i64| line("round_up", &[I64], I64, |f, p| {
        let x = op(f, 0, |d| Inst::IBinI(IOp::Add, U64, d, p[0], a));
        let x = op(f, 0, |d| Inst::IBinI(IOp::Shr, U64, d, x, 3));
        let x = op(f, 0, |d| Inst::IBinI(IOp::Add, U64, d, x, b));
        op(f, 0, |d| Inst::IBinI(IOp::Shl, U64, d, x, 3))
    }).0;
    let (up, _) = line("round_up", &[I64], I64, |f, p| {
        let x = op(f, 0, |d| Inst::IBinI(IOp::Add, U64, d, p[0], 7));
        op(f, 0, |d| Inst::IBinI(IOp::And, U64, d, x, -8))
    });
    for &arch in ARCHS {
        for o in cpus(arch) {
            for (good, bad) in [(&div, &shift), (&less, &yes), (&up, &round(0, 1))] {
                refuted(arch, good, &emit(arch, &o, &optimize(&o, bad)), &abi);
            }
            let code = emit(arch, &o, &optimize(&o, &round(7, 0)));
            assert_eq!(check(arch, &up, &code, &abi), NativeVerifyResult::ProvedFull, "{:?}", arch);
        }
    }
}

/// One wrong bit in an instruction the emitter wrote: the subtraction's opcode (an addition
/// then), and one of its registers
#[test]
fn a_wrong_encoding_is_refuted() {
    let (f, abi) = sub();
    for &arch in ARCHS {
        let o = &cpus(arch)[0];
        let code = emit(arch, o, &optimize(o, &f));
        assert_eq!(check(arch, &f, &code, &abi), NativeVerifyResult::ProvedFull, "{}", show(&f, &code));
        // where the subtraction is, and the bits of an add and of another operand register
        let (at, flips): (usize, [(usize, u8); 2]) = match arch {
            // REX.W 29 /r or 2b /r: sub r/m64, r64 or its reverse; 01 and 03 add
            NativeArch::X86_64 => (code.windows(2).position(|w| w[0] & 0xf8 == 0x48 && matches!(w[1], 0x29 | 0x2b)).unwrap(), [(1, 0x28), (2, 0x08)]),
            // sub xd, xn, xm: bit 30 clear adds, bit 16 is xm's lowest
            NativeArch::Aarch64 => (4 * code.chunks(4).position(|w| w[3] == 0xcb && w[2] & 0xe0 == 0).unwrap(), [(3, 0x40), (2, 0x01)]),
        };
        for (byte, bits) in flips {
            let mut bad = code.clone();
            bad[at + byte] ^= bits;
            refuted(arch, &f, &bad, &abi);
        }
    }
}

/// Code the lifters do not model is never taken as proven
#[test]
fn unmodelled_code_is_unknown() {
    let (f, abi) = sub();
    for &arch in ARCHS {
        // x86-64 cpuid; AArch64 mrs x0, cntvct_el0
        let mut code: Vec<u8> = match arch {
            NativeArch::X86_64 => vec![0x0f, 0xa2],
            NativeArch::Aarch64 => vec![0x40, 0xe0, 0x3b, 0xd5],
        };
        let o = &cpus(arch)[0];
        code.extend(emit(arch, o, &f));
        assert!(matches!(check(arch, &f, &code, &abi), NativeVerifyResult::Unknown(_)), "{:?}", arch);
    }
}
