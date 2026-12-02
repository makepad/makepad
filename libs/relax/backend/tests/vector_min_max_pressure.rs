//! Vector minimumNumber / maximumNumber (`VX::FMinNum` / `FMaxNum`) and 64-bit lane inserts
//! with nearly every vector register live across them: the same bits with and without arm64
//! keeping v0-v7 over them (`-lowvregs`), the numbers Rust's `min` / `max` give, and on arm64
//! no spill where they keep those registers.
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

/// vectors held across the loop: more than arm64 has outside v0-v7 (21), fewer than it has (29)
const LIVE: usize = 24;
const ROUNDS: u64 = 3;

/// f(input, output, n): LIVE vectors loaded before the loop; n times: acc = min_or_max(acc, v_k)
/// for each k, alternating; then acc and every v_k stored.
fn build(width: VW) -> Func {
    let mut f = Func::new("min_max".into(), 0);
    let (input, output, n) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![input, output, n];
    let (entry, head, body, exit) = (f.block() as usize, f.block() as usize, f.block() as usize, f.block() as usize);
    let mut insts = Vec::new();
    let held: Vec<VReg> = (0..LIVE).map(|k| {
        let v = f.vreg(Cls::V128);
        insts.push(Inst::VLoad(v, input, 16 * k as i32));
        v
    }).collect();
    let (acc, i, more) = (f.vreg(Cls::V128), f.vreg(Cls::I), f.vreg(Cls::I));
    insts.push(Inst::VLoad(acc, input, 16 * LIVE as i32));
    insts.push(Inst::Iconst(i, 0));
    let set = |f: &mut Func, b: usize, insts: Vec<Inst>, term: Term| {
        f.blocks[b].pos = vec![0; insts.len()];
        f.blocks[b].insts = insts;
        f.blocks[b].term = term;
    };
    set(&mut f, entry, insts, Term::Jump(head as u32));
    set(&mut f, head, vec![Inst::ICmp(Cond::Lt, false, more, i, n)], Term::Branch(more, body as u32, exit as u32));
    let mut insts = Vec::new();
    for (k, &v) in held.iter().enumerate() {
        let t = f.vreg(Cls::V128);
        let op = if k % 2 == 0 { VX::FMinNum(width) } else { VX::FMaxNum(width) };
        insts.push(Inst::VX(op, t, acc, v));
        // each lane rebuilt through a general register: lane 0 copied out and inserted back
        let (low, back) = (f.vreg(Cls::I), f.vreg(Cls::V128));
        insts.push(Inst::VX(VX::Extract(VW::D, 0), low, t, t));
        insts.push(Inst::VX(VX::Insert(VW::D, 0), back, t, low));
        insts.push(Inst::Mov(acc, back));
    }
    let next = f.vreg(Cls::I);
    insts.push(Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, next, i, 1));
    insts.push(Inst::Mov(i, next));
    set(&mut f, body, insts, Term::Jump(head as u32));
    let mut insts = vec![Inst::VStore(output, 0, acc)];
    for (k, &v) in held.iter().enumerate() {
        insts.push(Inst::VStore(output, 16 * (k as i32 + 1), v));
    }
    set(&mut f, exit, insts, Term::Ret(Vec::new()));
    f.verify().unwrap();
    f
}

#[test]
fn min_max_keep_their_numbers_with_the_registers_full() {
    // quiet and signalling NaNs, both zeros, infinities and ordinary numbers
    let f64s = [1.5f64, -0.0, 0.0, f64::INFINITY, -7.25, f64::from_bits(0x7ff8_0000_0000_0001), f64::from_bits(0x7ff0_0000_0000_0001), f64::NEG_INFINITY, 3.0];
    let f32s = [1.5f32, -0.0, 0.0, f32::INFINITY, -7.25, f32::from_bits(0x7fc0_0001), f32::from_bits(0x7f80_0001), f32::NEG_INFINITY, 3.0];
    for width in [VW::D, VW::S] {
        for round in 0..f64s.len() {
            let mut input = vec![0u8; 16 * (LIVE + 1)];
            for (k, chunk) in input.chunks_mut(if width == VW::D { 8 } else { 4 }).enumerate() {
                // (no lane all NaN: the accumulator starts as a number)
                let at = if k >= (if width == VW::D { 2 } else { 4 }) * LIVE { 0 } else { (k * 5 + round) % f64s.len() };
                if width == VW::D {
                    chunk.copy_from_slice(&f64s[at].to_le_bytes());
                } else {
                    chunk.copy_from_slice(&f32s[at].to_le_bytes());
                }
            }
            let mut got = Vec::new();
            for off in [false, true] {
                let mut o = relax_session::Options::default();
                o.opt.push("+checkra".into());
                if off {
                    o.opt.push("-lowvregs".into());
                }
                let code = Code::new(&compile(&mut o, &build(width))).unwrap();
                // SAFETY: the body reads LIVE + 1 vectors and writes as many.
                let run: extern "C" fn(*const u8, *mut u8, u64) = unsafe { std::mem::transmute(code.ptr()) };
                let mut out = vec![0u8; 16 * (LIVE + 1)];
                run(input.as_ptr(), out.as_mut_ptr(), ROUNDS);
                assert_eq!(out[16..], input[..16 * LIVE], "the held vectors, off {off}");
                got.push(out);
            }
            assert_eq!(got[0], got[1], "{width:?} round {round}");
            let bytes = if width == VW::D { 8 } else { 4 };
            let number = |b: &[u8]| if bytes == 8 { f64::from_le_bytes(b.try_into().unwrap()) } else { f32::from_le_bytes(b.try_into().unwrap()) as f64 };
            for lane in 0..16 / bytes {
                let at = |k: usize| number(&input[16 * k + lane * bytes..][..bytes]);
                let mut acc = at(LIVE);
                for _ in 0..ROUNDS {
                    for k in 0..LIVE {
                        let v = at(k);
                        // minimumNumber / maximumNumber: a NaN gives the other, -0 below +0
                        acc = if v.is_nan() {
                            acc
                        } else if acc == v {
                            if (k % 2 == 0) == v.is_sign_negative() { v } else { acc }
                        } else if (k % 2 == 0) == (v < acc) {
                            v
                        } else {
                            acc
                        };
                    }
                }
                let have = number(&got[0][lane * bytes..][..bytes]);
                assert_eq!((have, have.is_sign_negative()), (acc, acc.is_sign_negative()), "{width:?} round {round} lane {lane}");
            }
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[test]
fn min_max_leave_the_low_registers_to_values() {
    use relax_backend::regalloc::{self, Loc};
    for (off, spills) in [(false, false), (true, true)] {
        let mut o = relax_session::Options::default();
        if off {
            o.opt.push("-lowvregs".into());
        }
        let f = build(VW::D);
        let al = regalloc::allocate(&o, &f, &relax_backend::arm64::reg_config());
        let spilled = (0..f.vregs.len()).filter(|&v| f.vregs[v] == Cls::V128 && matches!(al.loc[v], Loc::Stack(_))).count();
        assert_eq!(spilled > 0, spills, "off {off}: {spilled} vectors spilled");
    }
}
