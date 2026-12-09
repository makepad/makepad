//! Slice 2: SROA whole-cell sub-write packing (`SubPackStep`) and generalized `combine_loads`
//! (loop-carried base pointers `ndef > 1`, two-round `1B -> 4B -> 8B`, and memory/clobber guards).
#![cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]

use relax_backend::{exec::Code, passes, regalloc, rir::*};

const U64: IntTy = IntTy { bits: 64, signed: false };
const U32: IntTy = IntTy { bits: 32, signed: false };
const U16: IntTy = IntTy { bits: 16, signed: false };

#[cfg(target_arch = "x86_64")]
fn compile(f: &Func) -> Vec<u8> {
    let env = relax_backend::x64::Env::standalone(true);
    let c = relax_backend::x64::compile(&relax_session::Options::default(), f, &env).unwrap();
    c.code[..c.text_len as usize].to_vec()
}

#[cfg(target_arch = "aarch64")]
fn compile(f: &Func) -> Vec<u8> {
    let env = relax_backend::arm64::Env::standalone(true);
    let c = relax_backend::arm64::compile(&relax_session::Options::default(), f, &env).unwrap();
    c.code[..c.text_len as usize].to_vec()
}

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks[b as usize].insts.push(i);
    f.blocks[b as usize].pos.push(0);
}

fn ndefs(f: &Func) -> Vec<u32> {
    let mut nd = vec![0u32; f.vregs.len()];
    for p in &f.params {
        nd[p.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in &b.insts {
            regalloc::for_defs(i, |d| nd[d.0 as usize] += 1);
        }
    }
    nd
}

/// Loop with a 4-byte `sub` slot written by 4 `Store(Int(1))` from a loop-carried pointer `p`
/// (`ndef[p] == 2`) and read via `Load(Int(4))`.
fn build_sroa_loop_le32() -> Func {
    let mut f = Func::new("sroa_loop_le32".into(), 0);
    let (ptr0, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![ptr0, n];
    f.rets = vec![Cls::I];
    let sl = f.slot(4, 4);
    let (b0, b1, b2, b3) = (f.block(), f.block(), f.block(), f.block());
    let (p, i, acc, saddr, cond) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (x0, x1, x2, x3, w) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));

    push(&mut f, b0, Inst::SlotAddr(saddr, sl));
    push(&mut f, b0, Inst::Mov(p, ptr0));
    push(&mut f, b0, Inst::Iconst(i, 0));
    push(&mut f, b0, Inst::Iconst(acc, 0));
    f.blocks[b0 as usize].term = Term::Jump(b1);

    push(&mut f, b1, Inst::ICmp(Cond::Lt, false, cond, i, n));
    f.blocks[b1 as usize].term = Term::Branch(cond, b2, b3);

    push(&mut f, b2, Inst::Load(Mem::Int(1, false), x0, p, 0));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), x1, p, 1));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), x2, p, 2));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), x3, p, 3));
    push(&mut f, b2, Inst::Store(Mem::Int(1, false), saddr, 0, x0));
    push(&mut f, b2, Inst::Store(Mem::Int(1, false), saddr, 1, x1));
    push(&mut f, b2, Inst::Store(Mem::Int(1, false), saddr, 2, x2));
    push(&mut f, b2, Inst::Store(Mem::Int(1, false), saddr, 3, x3));
    push(&mut f, b2, Inst::Load(Mem::Int(4, false), w, saddr, 0));
    push(&mut f, b2, Inst::IBin(IOp::Xor, U64, acc, acc, w));
    push(&mut f, b2, Inst::IBinI(IOp::Add, U64, p, p, 4));
    push(&mut f, b2, Inst::IBinI(IOp::Add, U64, i, i, 1));
    f.blocks[b2 as usize].term = Term::Jump(b1);

    f.blocks[b3 as usize].term = Term::Ret(vec![acc]);
    f.verify().unwrap();
    f
}

#[test]
fn sroa_full_sub_write_pack_eliminates_rmw_masks() {
    let orig = build_sroa_loop_le32();
    let mut g = orig.clone();
    assert!(passes::sroa(&mut g), "sroa should promote the 4-byte sub cell");
    g.verify().unwrap();
    let has_and = g.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::IBin(IOp::And, ..)));
    assert!(!has_and, "sroa sub-write pack must emit zero IBin(And) masks:\n{}", g.dump());

    let nd = ndefs(&g);
    // `p` is loop-carried (`ndef == 2`).
    let p_reg = g.blocks[2].insts.iter().find_map(|i| match *i {
        Inst::Load(Mem::Int(1, false), _, base, 0) => Some(base),
        _ => None,
    }).expect("loop byte load");
    assert!(nd[p_reg.0 as usize] >= 2, "expected loop-carried base pointer");

    assert!(passes::combine_loads(&mut g, &nd), "combine_loads should collapse packed sub-writes:\n{}", g.dump());
    passes::dce(&mut g);
    g.verify().unwrap();
    let has_wide4 = g.blocks[2].insts.iter().any(|i| matches!(*i, Inst::Load(Mem::Int(4, false), _, base, 0) if base == p_reg));
    assert!(has_wide4, "expected single Load(Mem::Int(4, false), _, p, 0):\n{}", g.dump());
    let byte_loads = g.blocks[2].insts.iter().filter(|i| matches!(i, Inst::Load(Mem::Int(1, false), ..))).count();
    assert_eq!(byte_loads, 0, "all 4 byte loads should be dead:\n{}", g.dump());

    let data: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37) ^ 0x5a).collect();
    let c_orig = Code::new(&compile(&orig)).unwrap();
    let c_opt = Code::new(&compile(&g)).unwrap();
    let run_orig: extern "C" fn(*const u8, u64) -> u64 = unsafe { std::mem::transmute(c_orig.ptr()) };
    let run_opt: extern "C" fn(*const u8, u64) -> u64 = unsafe { std::mem::transmute(c_opt.ptr()) };
    for n in [0u64, 1, 4, 16] {
        let want: u64 = (0..n as usize).fold(0u64, |acc, j| {
            let w = u32::from_le_bytes(data[j * 4..j * 4 + 4].try_into().unwrap()) as u64;
            acc ^ w
        });
        assert_eq!(run_orig(data.as_ptr(), n), want);
        assert_eq!(run_opt(data.as_ptr(), n), want);
    }
}

/// Loop with loop-carried `p` (`ndef == 2`) computing:
/// - u16 LE at p+0..2
/// - u32 LE at p+0..4
/// - u32 BE at p+4..8
/// - two-stage u64 LE: (le32(p+0..4)) | (le32(p+4..8) << 32)
fn build_loop_multi_width() -> Func {
    let mut f = Func::new("loop_multi_width".into(), 0);
    let (ptr0, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![ptr0, n];
    f.rets = vec![Cls::I];
    let (b0, b1, b2, b3) = (f.block(), f.block(), f.block(), f.block());
    let (p, i, acc, cond) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));

    push(&mut f, b0, Inst::Mov(p, ptr0));
    push(&mut f, b0, Inst::Iconst(i, 0));
    push(&mut f, b0, Inst::Iconst(acc, 0));
    f.blocks[b0 as usize].term = Term::Jump(b1);

    push(&mut f, b1, Inst::ICmp(Cond::Lt, false, cond, i, n));
    f.blocks[b1 as usize].term = Term::Branch(cond, b2, b3);

    // 1) u16 LE at [p + 0..2)
    let (a0, a1, a1s, u16_v) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), a0, p, 0));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), a1, p, 1));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U16, a1s, a1, 8));
    push(&mut f, b2, Inst::IBin(IOp::Or, U16, u16_v, a0, a1s));

    // 2) u32 LE at [p + 0..4)
    let (l0, l1, l2, l3) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (l1s, l2s, l3s, l01, l012, le32_lo) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), l0, p, 0));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), l1, p, 1));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), l2, p, 2));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), l3, p, 3));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, l1s, l1, 8));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, l01, l0, l1s));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, l2s, l2, 16));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, l012, l01, l2s));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, l3s, l3, 24));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, le32_lo, l012, l3s));

    // 3) u32 LE at [p + 4..8) then combine with le32_lo into u64 LE (two-stage: round 0 -> 4B, round 1 -> 8B)
    let (h0, h1, h2, h3) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (h1s, h2s, h3s, h01, h012, le32_hi) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (hi_sh, le64_v) = (f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), h0, p, 4));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), h1, p, 5));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), h2, p, 6));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), h3, p, 7));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, h1s, h1, 8));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, h01, h0, h1s));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, h2s, h2, 16));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, h012, h01, h2s));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, h3s, h3, 24));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, le32_hi, h012, h3s));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U64, hi_sh, le32_hi, 32));
    push(&mut f, b2, Inst::IBin(IOp::Or, U64, le64_v, le32_lo, hi_sh));

    // 4) u32 BE at [p + 4..8)
    let (e0, e1, e2, e3) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (e0s, e1s, e2s, e01, e012, be32_v) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), e0, p, 4));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), e1, p, 5));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), e2, p, 6));
    push(&mut f, b2, Inst::Load(Mem::Int(1, false), e3, p, 7));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, e0s, e0, 24));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, e1s, e1, 16));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, e01, e0s, e1s));
    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, e2s, e2, 8));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, e012, e01, e2s));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, be32_v, e012, e3));

    // Fold all results into acc
    let (t1, t2) = (f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b2, Inst::IBin(IOp::Xor, U64, t1, u16_v, le64_v));
    push(&mut f, b2, Inst::IBin(IOp::Xor, U64, t2, t1, be32_v));
    push(&mut f, b2, Inst::IBin(IOp::Add, U64, acc, acc, t2));
    push(&mut f, b2, Inst::IBinI(IOp::Add, U64, p, p, 8));
    push(&mut f, b2, Inst::IBinI(IOp::Add, U64, i, i, 1));
    f.blocks[b2 as usize].term = Term::Jump(b1);

    f.blocks[b3 as usize].term = Term::Ret(vec![acc]);
    f.verify().unwrap();
    f
}

#[test]
fn combine_loads_loop_carried_base_le32_be32_le64() {
    let orig = build_loop_multi_width();
    let mut g = orig.clone();
    let nd = ndefs(&g);
    assert!(passes::combine_loads(&mut g, &nd), "combine_loads made no changes:\n{}", g.dump());
    passes::dce(&mut g);
    g.verify().unwrap();

    let insts = &g.blocks[2].insts;
    assert!(insts.iter().any(|i| matches!(i, Inst::Load(Mem::Int(2, false), _, _, 0))), "missing u16 LE load:\n{}", g.dump());
    assert!(insts.iter().any(|i| matches!(i, Inst::Load(Mem::Int(8, false), _, _, 0))), "missing two-stage u64 LE load:\n{}", g.dump());
    let has_be32 = insts.windows(3).any(|w| {
        matches!(w[0], Inst::Load(Mem::Int(4, false), t, _, 4) if matches!(w[1], Inst::IBit(BitOp::Bswap, s, x) if x == t && matches!(w[2], Inst::IBinI(IOp::Shr, _, _, y, 32) if y == s)))
    });
    assert!(has_be32, "missing u32 BE Load(4)+Bswap+Shr 32:\n{}", g.dump());

    let data: Vec<u8> = (0..128u8).map(|i| i.wrapping_mul(73).wrapping_add(19)).collect();
    let c_orig = Code::new(&compile(&orig)).unwrap();
    let c_opt = Code::new(&compile(&g)).unwrap();
    let run_orig: extern "C" fn(*const u8, u64) -> u64 = unsafe { std::mem::transmute(c_orig.ptr()) };
    let run_opt: extern "C" fn(*const u8, u64) -> u64 = unsafe { std::mem::transmute(c_opt.ptr()) };
    for n in [0u64, 1, 5, 16] {
        let mut want = 0u64;
        for j in 0..n as usize {
            let chunk = &data[j * 8..j * 8 + 8];
            let v16 = u16::from_le_bytes(chunk[0..2].try_into().unwrap()) as u64;
            let v64 = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
            let vbe = u32::from_be_bytes(chunk[4..8].try_into().unwrap()) as u64;
            want = want.wrapping_add(v16 ^ v64 ^ vbe);
        }
        assert_eq!(run_orig(data.as_ptr(), n), want);
        assert_eq!(run_opt(data.as_ptr(), n), want);
    }
}

#[test]
fn combine_loads_rejects_intervening_store_or_base_redef() {
    // (a) Store between byte 1 and byte 2 must reject merging.
    {
        let mut f = Func::new("reject_store".into(), 0);
        let (p, dst, val) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![p, dst, val];
        f.rets = vec![Cls::I];
        let b0 = f.block();
        let (x0, x1, x2, x3) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let (s1, s2, s3, o1, o2, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        push(&mut f, b0, Inst::Load(Mem::Int(1, false), x0, p, 0));
        push(&mut f, b0, Inst::Load(Mem::Int(1, false), x1, p, 1));
        push(&mut f, b0, Inst::Store(Mem::Int(1, false), dst, 0, val));
        push(&mut f, b0, Inst::Load(Mem::Int(1, false), x2, p, 2));
        push(&mut f, b0, Inst::Load(Mem::Int(1, false), x3, p, 3));
        push(&mut f, b0, Inst::IBinI(IOp::Shl, U32, s1, x1, 8));
        push(&mut f, b0, Inst::IBin(IOp::Or, U32, o1, x0, s1));
        push(&mut f, b0, Inst::IBinI(IOp::Shl, U32, s2, x2, 16));
        push(&mut f, b0, Inst::IBin(IOp::Or, U32, o2, o1, s2));
        push(&mut f, b0, Inst::IBinI(IOp::Shl, U32, s3, x3, 24));
        push(&mut f, b0, Inst::IBin(IOp::Or, U32, d, o2, s3));
        f.blocks[b0 as usize].term = Term::Ret(vec![d]);
        f.verify().unwrap();
        let nd = ndefs(&f);
        assert!(!passes::combine_loads(&mut f, &nd), "must reject store between loads:\n{}", f.dump());
    }

    // (b) `base` incremented between byte 1 and byte 2 must reject merging.
    {
        let mut f = Func::new("reject_base_redef".into(), 0);
        let p0 = f.vreg(Cls::I);
        f.params = vec![p0];
        f.rets = vec![Cls::I];
        let b0 = f.block();
        let p = f.vreg(Cls::I);
        let (x0, x1, x2, x3) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let (s1, s2, s3, o1, o2, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        push(&mut f, b0, Inst::Mov(p, p0));
        push(&mut f, b0, Inst::Load(Mem::Int(1, false), x0, p, 0));
        push(&mut f, b0, Inst::Load(Mem::Int(1, false), x1, p, 1));
        push(&mut f, b0, Inst::IBinI(IOp::Add, U64, p, p, 2));
        push(&mut f, b0, Inst::Load(Mem::Int(1, false), x2, p, 0));
        push(&mut f, b0, Inst::Load(Mem::Int(1, false), x3, p, 1));
        push(&mut f, b0, Inst::IBinI(IOp::Shl, U32, s1, x1, 8));
        push(&mut f, b0, Inst::IBin(IOp::Or, U32, o1, x0, s1));
        push(&mut f, b0, Inst::IBinI(IOp::Shl, U32, s2, x2, 16));
        push(&mut f, b0, Inst::IBin(IOp::Or, U32, o2, o1, s2));
        push(&mut f, b0, Inst::IBinI(IOp::Shl, U32, s3, x3, 24));
        push(&mut f, b0, Inst::IBin(IOp::Or, U32, d, o2, s3));
        f.blocks[b0 as usize].term = Term::Ret(vec![d]);
        f.verify().unwrap();
        let nd = ndefs(&f);
        assert!(!passes::combine_loads(&mut f, &nd), "must reject base redef between loads:\n{}", f.dump());
    }

    // (c) SROA sub-write with an intervening read of the cell must NOT pack across the read.
    {
        let mut f = Func::new("reject_sroa_pack_on_read".into(), 0);
        let (a, b, c, d) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![a, b, c, d];
        f.rets = vec![Cls::I];
        let sl = f.slot(4, 4);
        let b0 = f.block();
        let (sa, mid, full, out) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        push(&mut f, b0, Inst::SlotAddr(sa, sl));
        push(&mut f, b0, Inst::Store(Mem::Int(1, false), sa, 0, a));
        push(&mut f, b0, Inst::Store(Mem::Int(1, false), sa, 1, b));
        push(&mut f, b0, Inst::Load(Mem::Int(2, false), mid, sa, 0));
        push(&mut f, b0, Inst::Store(Mem::Int(1, false), sa, 2, c));
        push(&mut f, b0, Inst::Store(Mem::Int(1, false), sa, 3, d));
        push(&mut f, b0, Inst::Load(Mem::Int(4, false), full, sa, 0));
        push(&mut f, b0, Inst::IBin(IOp::Add, U64, out, mid, full));
        f.blocks[b0 as usize].term = Term::Ret(vec![out]);
        f.verify().unwrap();
        let orig = f.clone();
        assert!(passes::sroa(&mut f));
        f.verify().unwrap();
        // Because of the intervening Load(2, sa, 0), sub-packing must fall back to masked RMW.
        let has_and = f.blocks[0].insts.iter().any(|i| matches!(i, Inst::IBin(IOp::And, ..)));
        assert!(has_and, "intervening read must prevent whole-cell sub-pack:\n{}", f.dump());
        let c_orig = Code::new(&compile(&orig)).unwrap();
        let c_opt = Code::new(&compile(&f)).unwrap();
        let run_orig: extern "C" fn(u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(c_orig.ptr()) };
        let run_opt: extern "C" fn(u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(c_opt.ptr()) };
        assert_eq!(run_orig(0x11, 0x22, 0x33, 0x44), run_opt(0x11, 0x22, 0x33, 0x44));
    }
}
