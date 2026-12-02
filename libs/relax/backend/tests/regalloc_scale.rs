//! Regression and near-linear scaling tests for register allocation, redundant save hoisting,
//! region windows, spill slot packing, copy reuse, and companion backend passes under `+checkra`.
#![cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]

use relax_backend::asm::PReg;
use relax_backend::exec::Code;
use relax_backend::passes;
use relax_backend::regalloc::{self, Alloc, Loc};
use relax_backend::rir::*;
use std::time::Instant;

#[cfg(target_arch = "aarch64")]
use relax_backend::arm64 as native;
#[cfg(target_arch = "x86_64")]
use relax_backend::x64 as native;

const U64: IntTy = IntTy { bits: 64, signed: false };
const I32: IntTy = IntTy { bits: 32, signed: true };
const U16: IntTy = IntTy { bits: 16, signed: false };

#[cfg(target_arch = "aarch64")]
const NOP: &[u8] = &[0x1f, 0x20, 0x03, 0xd5];
#[cfg(target_arch = "x86_64")]
const NOP: &[u8] = &[0x90];

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks[b as usize].insts.push(i);
    f.blocks[b as usize].pos.push(0);
}

fn nop_call(arg: VReg) -> Inst {
    let a = AsmBlock { code: NOP.to_vec(), ..AsmBlock::opaque(vec![PReg::int(0)]) };
    Inst::Call(Callee::Asm(Box::new(a)), vec![arg], Vec::new())
}

fn options(extra: &[&str]) -> relax_session::Options {
    let mut o = relax_session::Options::default();
    #[cfg(target_arch = "x86_64")]
    {
        o.cpu = native::detect_cpu(&o);
    }
    o.opt.push("+checkra".into());
    for &flag in extra {
        o.opt.push(flag.into());
    }
    o
}

fn allocate_checked(o: &relax_session::Options, f: &Func) -> Alloc {
    #[cfg(target_arch = "aarch64")]
    let cfg = native::reg_config();
    #[cfg(target_arch = "x86_64")]
    let cfg = native::reg_config(o);
    let (split, al, _) = regalloc::allocate_split(o, f, &cfg, true, None);
    let f_ref = split.as_ref().unwrap_or(f);
    regalloc::check_or_fail(o, f_ref, &cfg, &al, true).expect("+checkra failed");
    al
}

fn compile_checked(o: &relax_session::Options, f: &Func) -> Code {
    let body = native::compile(o, f, &native::Env::standalone(true)).expect("compile with +checkra failed");
    Code::new(&body.code).expect("exec code mapping failed")
}

/// Large CFG stress test: 64 sequential natural loops (~320 blocks, ~2,000+ vregs), each with
/// loop-invariant values crossing a call (exercising local-subgraph `redundant_saves` hoisting),
/// high register pressure (spills, `pack_spill_slots`, `region_windows_alloc`, `dead_spill_stores`,
/// `split_loops`), and redefined values. Must compile quickly, pass `+checkra`, and match Rust.
#[test]
fn large_multi_loop_call_crossing_scale_and_soundness() {
    const N_LOOPS: usize = 64;
    const K_INV: usize = 8;
    const K_SPILL: usize = 24;

    let mut f = Func::new("large_multi_loop_scale".into(), 0);
    let (n, seed) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![n, seed];
    f.rets = vec![Cls::I];

    let entry = f.block();
    let acc = f.vreg(Cls::I);
    push(&mut f, entry, Inst::Mov(acc, seed));

    // Loop-invariant values kept live across every loop and its inner call.
    let inv: Vec<VReg> = (0..K_INV).map(|_| f.vreg(Cls::I)).collect();
    for (k, &v) in inv.iter().enumerate() {
        push(&mut f, entry, Inst::IBinI(IOp::Add, U64, v, seed, (k as i64 + 1) * 13));
    }
    // High-pressure spilled accumulators live across the whole chain of loops.
    let pool: Vec<VReg> = (0..K_SPILL).map(|_| f.vreg(Cls::I)).collect();
    for (k, &v) in pool.iter().enumerate() {
        push(&mut f, entry, Inst::IBinI(IOp::Xor, U64, v, seed, (k as i64 + 1) * 0x9e37));
    }

    let mut prev_exit = entry;
    for l in 0..N_LOOPS {
        let pre = f.block();
        let hdr = f.block();
        let body = f.block();
        let diamond_a = f.block();
        let latch = f.block();
        let exit = f.block();

        f.blocks[prev_exit as usize].term = Term::Jump(pre);

        let i = f.vreg(Cls::I);
        push(&mut f, pre, Inst::Iconst(i, 0));
        // Add a small per-loop local constant to exercise copy coalescing / splitting.
        let step_v = f.vreg(Cls::I);
        push(&mut f, pre, Inst::IBinI(IOp::Add, U64, step_v, inv[l % K_INV], l as i64 + 1));
        f.blocks[pre as usize].term = Term::Jump(hdr);

        let cond = f.vreg(Cls::I);
        push(&mut f, hdr, Inst::ICmp(Cond::Lt, false, cond, i, n));
        f.blocks[hdr as usize].term = Term::Branch(cond, body, exit);

        // Body: call (forces caller-saved saves + loop-invariant hoisting), then mix inv & pool.
        push(&mut f, body, nop_call(acc));
        let t1 = f.vreg(Cls::I);
        let t2 = f.vreg(Cls::I);
        let p_idx = l % K_SPILL;
        push(&mut f, body, Inst::IBin(IOp::Add, U64, t1, acc, inv[l % K_INV]));
        push(&mut f, body, Inst::IBin(IOp::Xor, U64, t2, t1, pool[p_idx]));
        push(&mut f, body, Inst::IBin(IOp::Add, U64, acc, t2, step_v));
        // Branch on low bit of i to create a diamond inside every loop.
        let bit = f.vreg(Cls::I);
        let z = f.vreg(Cls::I);
        push(&mut f, body, Inst::IBinI(IOp::And, U64, bit, i, 1));
        push(&mut f, body, Inst::ICmpI(Cond::Ne, false, z, bit, 0));
        f.blocks[body as usize].term = Term::Branch(z, diamond_a, latch);

        // Diamond arm modifies acc and one pool entry.
        let t3 = f.vreg(Cls::I);
        push(&mut f, diamond_a, Inst::IBin(IOp::Add, U64, t3, pool[(p_idx + 1) % K_SPILL], i));
        push(&mut f, diamond_a, Inst::IBin(IOp::Xor, U64, acc, acc, t3));
        f.blocks[diamond_a as usize].term = Term::Jump(latch);

        // Latch updates i and jumps back to header.
        let i_next = f.vreg(Cls::I);
        push(&mut f, latch, Inst::IBinI(IOp::Add, U64, i_next, i, 1));
        push(&mut f, latch, Inst::Mov(i, i_next));
        f.blocks[latch as usize].term = Term::Jump(hdr);

        // Exit folds one pool entry into acc.
        push(&mut f, exit, Inst::IBin(IOp::Add, U64, pool[p_idx], pool[p_idx], acc));
        prev_exit = exit;
    }

    let fin = f.block();
    f.blocks[prev_exit as usize].term = Term::Jump(fin);
    for &v in inv.iter().chain(pool.iter()) {
        let rot = f.vreg(Cls::I);
        push(&mut f, fin, Inst::IBinI(IOp::Rotl, U64, rot, acc, 5));
        push(&mut f, fin, Inst::IBin(IOp::Xor, U64, acc, rot, v));
    }
    f.blocks[fin as usize].term = Term::Ret(vec![acc]);
    f.verify().unwrap();

    let o = options(&[]);
    let t0 = Instant::now();
    let code = compile_checked(&o, &f);
    let elapsed = t0.elapsed();
    assert!(elapsed.as_secs() < 15, "large multi-loop compile regressed to {elapsed:?}");

    #[cfg(target_arch = "x86_64")]
    type Entry = extern "sysv64" fn(u64, u64) -> u64;
    #[cfg(target_arch = "aarch64")]
    type Entry = extern "C" fn(u64, u64) -> u64;
    // SAFETY: signature matches `(u64, u64) -> u64` RIR function.
    let run: Entry = unsafe { std::mem::transmute(code.ptr()) };

    let reference = |n_val: u64, seed_val: u64| -> u64 {
        let mut acc_v = seed_val;
        let inv_v: Vec<u64> = (0..K_INV).map(|k| seed_val.wrapping_add((k as u64 + 1) * 13)).collect();
        let mut pool_v: Vec<u64> = (0..K_SPILL).map(|k| seed_val ^ ((k as u64 + 1) * 0x9e37)).collect();
        for l in 0..N_LOOPS {
            let step_v = inv_v[l % K_INV].wrapping_add(l as u64 + 1);
            let p_idx = l % K_SPILL;
            for i in 0..n_val {
                let t1 = acc_v.wrapping_add(inv_v[l % K_INV]);
                let t2 = t1 ^ pool_v[p_idx];
                acc_v = t2.wrapping_add(step_v);
                if (i & 1) != 0 {
                    let t3 = pool_v[(p_idx + 1) % K_SPILL].wrapping_add(i);
                    acc_v ^= t3;
                }
            }
            pool_v[p_idx] = pool_v[p_idx].wrapping_add(acc_v);
        }
        for &v in inv_v.iter().chain(pool_v.iter()) {
            acc_v = acc_v.rotate_left(5) ^ v;
        }
        acc_v
    };

    for (n_val, seed_val) in [(0, 42), (1, 17), (4, 0x1234_5678), (9, 0xdead_beef)] {
        assert_eq!(run(n_val, seed_val), reference(n_val, seed_val), "mismatch for n={n_val} seed={seed_val:#x}");
    }
}

/// Nested loops with call-crossing vectors:
/// - `outer_inv`: invariant across outer + inner loops -> hoisted out of inner (and outer) loop.
/// - `inner_inv`: redefined in outer loop, invariant across inner loop -> hoisted to inner preheader,
///   NOT skipped across outer redef.
/// - `cond_mod`: conditionally redefined on one arm of a diamond inside the inner loop -> NOT
///   considered clean after the join.
#[test]
fn nested_loops_save_hoist_redefined_and_diamond() {
    let mut f = Func::new("nested_save_hoist".into(), 0);
    let (out, from, outer_n, inner_n) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![out, from, outer_n, inner_n];

    let outer_inv = f.vreg(Cls::V128);
    let inner_inv = f.vreg(Cls::V128);
    let cond_mod = f.vreg(Cls::V128);
    let acc = f.vreg(Cls::V128);
    let (oi, ii) = (f.vreg(Cls::I), f.vreg(Cls::I));

    let b0 = f.block();
    let ohdr = f.block();
    let obody = f.block();
    let ihdr = f.block();
    let ibody = f.block();
    let ithen = f.block();
    let ijoin = f.block();
    let olatch = f.block();
    let fin = f.block();

    push(&mut f, b0, Inst::VLoad(outer_inv, from, 0));
    push(&mut f, b0, Inst::VLoad(inner_inv, from, 16));
    push(&mut f, b0, Inst::VLoad(cond_mod, from, 32));
    push(&mut f, b0, Inst::VLoad(acc, from, 48));
    push(&mut f, b0, Inst::Iconst(oi, 0));
    f.blocks[b0 as usize].term = Term::Jump(ohdr);

    let oc = f.vreg(Cls::I);
    push(&mut f, ohdr, Inst::ICmp(Cond::Lt, false, oc, oi, outer_n));
    f.blocks[ohdr as usize].term = Term::Branch(oc, obody, fin);

    // Outer body redefines `inner_inv` before entering the inner loop.
    push(&mut f, obody, Inst::VX(VX::Add(VW::S), inner_inv, inner_inv, outer_inv));
    push(&mut f, obody, Inst::Iconst(ii, 0));
    f.blocks[obody as usize].term = Term::Jump(ihdr);

    let ic = f.vreg(Cls::I);
    push(&mut f, ihdr, Inst::ICmp(Cond::Lt, false, ic, ii, inner_n));
    f.blocks[ihdr as usize].term = Term::Branch(ic, ibody, olatch);

    // Inner body: call #1, then diamond conditionally modifying `cond_mod`, then call #2 in join.
    push(&mut f, ibody, nop_call(from));
    push(&mut f, ibody, Inst::VX(VX::Add(VW::S), acc, acc, outer_inv));
    push(&mut f, ibody, Inst::VX(VX::Add(VW::S), acc, acc, inner_inv));
    let bit = f.vreg(Cls::I);
    let z = f.vreg(Cls::I);
    push(&mut f, ibody, Inst::IBinI(IOp::And, U64, bit, ii, 1));
    push(&mut f, ibody, Inst::ICmpI(Cond::Ne, false, z, bit, 0));
    f.blocks[ibody as usize].term = Term::Branch(z, ithen, ijoin);

    push(&mut f, ithen, Inst::VX(VX::Add(VW::S), cond_mod, cond_mod, outer_inv));
    f.blocks[ithen as usize].term = Term::Jump(ijoin);

    push(&mut f, ijoin, nop_call(from));
    push(&mut f, ijoin, Inst::VX(VX::Add(VW::S), acc, acc, cond_mod));
    push(&mut f, ijoin, Inst::IBinI(IOp::Add, U64, ii, ii, 1));
    f.blocks[ijoin as usize].term = Term::Jump(ihdr);

    push(&mut f, olatch, Inst::IBinI(IOp::Add, U64, oi, oi, 1));
    f.blocks[olatch as usize].term = Term::Jump(ohdr);

    push(&mut f, fin, Inst::VStore(out, 0, acc));
    f.blocks[fin as usize].term = Term::Ret(Vec::new());
    f.verify().unwrap();

    for extra in [&[][..], &["-savehoist"][..]] {
        let o = options(extra);
        let al = allocate_checked(&o, &f);
        let call1 = al.inst_pos(ibody as usize, 0);
        let call2 = al.inst_pos(ijoin as usize, 0);
        if extra.is_empty() {
            // `outer_inv` is invariant everywhere, so if it stays in a caller-saved register across
            // the calls, its inner loop saves must be skipped via hoisting.
            if al.saves.get(&call1).is_some_and(|l| l.iter().any(|s| s.0 == outer_inv)) {
                assert!(al.save_skip.contains(&(call1, outer_inv.0)), "outer_inv should hoist out of inner call1");
            }
            if al.saves.get(&call2).is_some_and(|l| l.iter().any(|s| s.0 == cond_mod)) {
                assert!(!al.save_skip.contains(&(call2, cond_mod.0)), "cond_mod modified on diamond arm must NOT skip save at call2");
            }
        }
        let code = compile_checked(&o, &f);
        #[cfg(target_arch = "x86_64")]
        type Entry = extern "sysv64" fn(*mut u32, *const u32, u64, u64);
        #[cfg(target_arch = "aarch64")]
        type Entry = extern "C" fn(*mut u32, *const u32, u64, u64);
        let run: Entry = unsafe { std::mem::transmute(code.ptr()) };

        let input: [u32; 16] = [
            1, 2, 3, 4,       // outer_inv
            10, 20, 30, 40,   // inner_inv
            5, 7, 11, 13,     // cond_mod
            100, 200, 300, 400, // acc
        ];
        for (on, in_n) in [(0, 0), (1, 0), (1, 1), (2, 3), (4, 5)] {
            let mut got = [0u32; 4];
            run(got.as_mut_ptr(), input.as_ptr(), on, in_n);
            let mut o_inv = [input[0], input[1], input[2], input[3]];
            let mut i_inv = [input[4], input[5], input[6], input[7]];
            let mut c_mod = [input[8], input[9], input[10], input[11]];
            let mut a_ref = [input[12], input[13], input[14], input[15]];
            let _ = &mut o_inv;
            for _ in 0..on {
                for k in 0..4 {
                    i_inv[k] = i_inv[k].wrapping_add(o_inv[k]);
                }
                for j in 0..in_n {
                    for k in 0..4 {
                        a_ref[k] = a_ref[k].wrapping_add(o_inv[k]).wrapping_add(i_inv[k]);
                    }
                    if (j & 1) != 0 {
                        for k in 0..4 {
                            c_mod[k] = c_mod[k].wrapping_add(o_inv[k]);
                        }
                    }
                    for k in 0..4 {
                        a_ref[k] = a_ref[k].wrapping_add(c_mod[k]);
                    }
                }
            }
            assert_eq!(got, a_ref, "nested_save_hoist mismatch on=({on},{in_n}) extra={extra:?}");
        }
    }
}

/// High-fanout copy & narrow-cast chain (`M = 800`): guards against quadratic `zero_above` and
/// `sign_above` worklist blowups (the `html_parse` regression). Verifies exact analyses + JIT.
#[test]
fn high_fanout_zero_and_sign_above_linear() {
    const M: usize = 800;
    let mut f = Func::new("high_fanout_zero_sign".into(), 0);
    let x = f.vreg(Cls::I);
    f.params = vec![x];
    f.rets = vec![Cls::I];

    let b0 = f.block();
    // Narrow to u16 (zero-extended) and i32 (sign-extended), then fan out through M copies.
    let zu = f.vreg(Cls::I);
    let si = f.vreg(Cls::I);
    push(&mut f, b0, Inst::Conv(Conv::IntToInt(U16), zu, x));
    push(&mut f, b0, Inst::Conv(Conv::IntToInt(I32), si, x));

    let mut cur_z = zu;
    let mut cur_s = si;
    let acc = f.vreg(Cls::I);
    push(&mut f, b0, Inst::Iconst(acc, 0));
    for _ in 0..M {
        let nz = f.vreg(Cls::I);
        let ns = f.vreg(Cls::I);
        push(&mut f, b0, Inst::Mov(nz, cur_z));
        push(&mut f, b0, Inst::Mov(ns, cur_s));
        // Also copy from the root so fan-out degree is high.
        let rz = f.vreg(Cls::I);
        let rs = f.vreg(Cls::I);
        push(&mut f, b0, Inst::Mov(rz, zu));
        push(&mut f, b0, Inst::Mov(rs, si));
        let sum1 = f.vreg(Cls::I);
        let sum2 = f.vreg(Cls::I);
        push(&mut f, b0, Inst::IBin(IOp::Add, U64, sum1, nz, rz));
        push(&mut f, b0, Inst::IBin(IOp::Add, U64, sum2, ns, rs));
        push(&mut f, b0, Inst::IBin(IOp::Add, U64, acc, acc, sum1));
        push(&mut f, b0, Inst::IBin(IOp::Add, U64, acc, acc, sum2));
        cur_z = nz;
        cur_s = ns;
    }
    f.blocks[b0 as usize].term = Term::Ret(vec![acc]);
    f.verify().unwrap();

    let o = options(&[]);
    let t0 = Instant::now();
    let low = passes::low_bits_only(&o, &f);
    let za = passes::zero_above(&o, &f, &low);
    let sa = regalloc::sign_above(&o, &f, &low);
    assert_eq!(za[cur_z.0 as usize], 16, "zero_above must propagate u16 width through chain");
    assert_eq!(sa[cur_s.0 as usize], 32, "sign_above must propagate i32 width through chain");
    let code = compile_checked(&o, &f);
    let elapsed = t0.elapsed();
    assert!(elapsed.as_secs() < 10, "high-fanout zero/sign analysis regressed to {elapsed:?}");

    #[cfg(target_arch = "x86_64")]
    type Entry = extern "sysv64" fn(u64) -> u64;
    #[cfg(target_arch = "aarch64")]
    type Entry = extern "C" fn(u64) -> u64;
    let run: Entry = unsafe { std::mem::transmute(code.ptr()) };

    for input in [0u64, 1, 0xffff, 0x8000_0000, u64::MAX, 0x1234_5678_9abc_def0] {
        let zu_v = (input as u16) as u64;
        let si_v = (input as i32 as i64) as u64;
        let want = (M as u64).wrapping_mul(zu_v.wrapping_mul(2).wrapping_add(si_v.wrapping_mul(2)));
        assert_eq!(run(input), want, "high_fanout mismatch for input={input:#x}");
    }
}

/// Companion backend passes regression:
/// - `local_copy_prop` chain invalidation when source is redefined
/// - `live_dce` block-local multi-def dead writes vs global multi-def live writes
/// - `local_cse` across diamonds & joins
/// - `thread_known` known-constant branch threading
/// - `rotate_loops` with multiple latches
#[test]
fn companion_passes_copy_prop_live_dce_cse_thread_rotate() {
    let mut f = Func::new("companion_passes".into(), 0);
    let (a, b, n) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![a, b, n];
    f.rets = vec![Cls::I];

    let entry = f.block();
    let left = f.block();
    let right = f.block();
    let join = f.block();
    let hdr = f.block();
    let body = f.block();
    let latch1 = f.block();
    let latch2 = f.block();
    let fin = f.block();

    // Entry: copy chain where `src` is later redefined (must NOT mis-propagate `c2` to new `src`!)
    // plus block-local multi-def dead writes (`dead_loc` written twice, never read).
    let src = f.vreg(Cls::I);
    let c1 = f.vreg(Cls::I);
    let c2 = f.vreg(Cls::I);
    let dead_loc = f.vreg(Cls::I);
    let global_v = f.vreg(Cls::I);
    let common1 = f.vreg(Cls::I);
    let flag = f.vreg(Cls::I);
    push(&mut f, entry, Inst::Mov(src, a));
    push(&mut f, entry, Inst::Mov(c1, src));
    push(&mut f, entry, Inst::Mov(c2, c1));
    push(&mut f, entry, Inst::IBin(IOp::Add, U64, dead_loc, a, b));
    push(&mut f, entry, Inst::IBinI(IOp::Add, U64, dead_loc, dead_loc, 7)); // dead local multi-def
    push(&mut f, entry, Inst::IBinI(IOp::Add, U64, src, src, 100)); // redefines src!
    push(&mut f, entry, Inst::IBin(IOp::Add, U64, common1, a, b));
    push(&mut f, entry, Inst::Mov(global_v, c2)); // reads OLD value via c2, NOT new src!
    push(&mut f, entry, Inst::IBinI(IOp::And, U64, flag, a, 1));
    let cmp_e = f.vreg(Cls::I);
    push(&mut f, entry, Inst::ICmpI(Cond::Ne, false, cmp_e, flag, 0));
    f.blocks[entry as usize].term = Term::Branch(cmp_e, left, right);

    let known = f.vreg(Cls::I);
    push(&mut f, left, Inst::Iconst(known, 1));
    push(&mut f, left, Inst::IBin(IOp::Add, U64, global_v, global_v, src));
    f.blocks[left as usize].term = Term::Jump(join);

    push(&mut f, right, Inst::Iconst(known, 0));
    push(&mut f, right, Inst::IBin(IOp::Xor, U64, global_v, global_v, b));
    f.blocks[right as usize].term = Term::Jump(join);

    // Join recomputes `a + b` (CSE candidate) and branches on `known` (thread_known candidate).
    let common2 = f.vreg(Cls::I);
    push(&mut f, join, Inst::IBin(IOp::Add, U64, common2, a, b));
    push(&mut f, join, Inst::IBin(IOp::Add, U64, global_v, global_v, common2));
    push(&mut f, join, Inst::IBin(IOp::Add, U64, global_v, global_v, common1));
    let i = f.vreg(Cls::I);
    push(&mut f, join, Inst::Iconst(i, 0));
    f.blocks[join as usize].term = Term::Jump(hdr);

    // Loop with 2 latches (exercises rotate_loops).
    let hc = f.vreg(Cls::I);
    push(&mut f, hdr, Inst::ICmp(Cond::Lt, false, hc, i, n));
    f.blocks[hdr as usize].term = Term::Branch(hc, body, fin);

    let bit = f.vreg(Cls::I);
    let bc = f.vreg(Cls::I);
    push(&mut f, body, Inst::IBin(IOp::Add, U64, global_v, global_v, i));
    push(&mut f, body, Inst::IBinI(IOp::And, U64, bit, i, 1));
    push(&mut f, body, Inst::ICmpI(Cond::Eq, false, bc, bit, 0));
    f.blocks[body as usize].term = Term::Branch(bc, latch1, latch2);

    push(&mut f, latch1, Inst::IBinI(IOp::Add, U64, global_v, global_v, 3));
    push(&mut f, latch1, Inst::IBinI(IOp::Add, U64, i, i, 1));
    f.blocks[latch1 as usize].term = Term::Jump(hdr);

    push(&mut f, latch2, Inst::IBinI(IOp::Add, U64, global_v, global_v, 5));
    push(&mut f, latch2, Inst::IBinI(IOp::Add, U64, i, i, 1));
    f.blocks[latch2 as usize].term = Term::Jump(hdr);

    push(&mut f, fin, Inst::IBin(IOp::Add, U64, global_v, global_v, known));
    f.blocks[fin as usize].term = Term::Ret(vec![global_v]);
    f.verify().unwrap();

    let o = options(&[]);
    let mut opt_f = f.clone();
    passes::local_copy_prop(&mut opt_f);
    passes::live_dce(&mut opt_f);
    passes::local_cse(&o, &mut opt_f);
    passes::thread_known(&mut opt_f);
    passes::rotate_loops(&mut opt_f);
    passes::live_dce(&mut opt_f);
    opt_f.verify().unwrap();

    // Dead local multi-def should be removed by live_dce.
    assert!(
        !opt_f.blocks.iter().any(|blk| blk.insts.iter().any(|inst| {
            let mut is_dead_def = false;
            regalloc::for_defs(inst, |d| is_dead_def |= d == dead_loc);
            is_dead_def
        })),
        "live_dce should eliminate block-local multi-def dead writes"
    );

    let code_orig = compile_checked(&o, &f);
    let code_opt = compile_checked(&o, &opt_f);
    #[cfg(target_arch = "x86_64")]
    type Entry = extern "sysv64" fn(u64, u64, u64) -> u64;
    #[cfg(target_arch = "aarch64")]
    type Entry = extern "C" fn(u64, u64, u64) -> u64;
    let run_orig: Entry = unsafe { std::mem::transmute(code_orig.ptr()) };
    let run_opt: Entry = unsafe { std::mem::transmute(code_opt.ptr()) };

    for &(av, bv, nv) in &[(0u64, 5u64, 0u64), (1, 10, 1), (2, 7, 5), (13, 99, 12), (42, 0x100, 7)] {
        let mut g = av; // c2 holds original a
        let src_v = av.wrapping_add(100);
        let known_v = if (av & 1) != 0 {
            g = g.wrapping_add(src_v);
            1u64
        } else {
            g ^= bv;
            0u64
        };
        g = g.wrapping_add(av.wrapping_add(bv)).wrapping_add(av.wrapping_add(bv));
        for iv in 0..nv {
            g = g.wrapping_add(iv);
            g = g.wrapping_add(if (iv & 1) == 0 { 3 } else { 5 });
        }
        g = g.wrapping_add(known_v);
        assert_eq!(run_orig(av, bv, nv), g, "orig mismatch ({av},{bv},{nv})");
        assert_eq!(run_opt(av, bv, nv), g, "opt mismatch ({av},{bv},{nv})");
    }
}

/// Disjoint spill-slot packing (`pack_spill_slots`) + `copy_reuse` + `region_windows_alloc`:
/// creates two sequential high-pressure phases whose spilled lifetimes do not overlap (allowing
/// spill slots to pack) and spilled values copied into registers and reread in the same block.
#[test]
fn spill_pack_and_copy_reuse_soundness() {
    const P: usize = 36;
    let mut f = Func::new("spill_pack_copy_reuse".into(), 0);
    let seed = f.vreg(Cls::I);
    f.params = vec![seed];
    f.rets = vec![Cls::I];

    let b0 = f.block();
    // Phase 1: P values all live simultaneously -> forces spills.
    let p1: Vec<VReg> = (0..P).map(|_| f.vreg(Cls::I)).collect();
    for (k, &v) in p1.iter().enumerate() {
        push(&mut f, b0, Inst::IBinI(IOp::Add, U64, v, seed, (k as i64 + 1) * 3));
    }
    // Copy first spilled candidate into a temp and reread original right after (`copy_reuse`).
    let acc = f.vreg(Cls::I);
    push(&mut f, b0, Inst::Iconst(acc, 0));
    for &v in &p1 {
        let cp = f.vreg(Cls::I);
        push(&mut f, b0, Inst::Mov(cp, v));
        push(&mut f, b0, Inst::IBin(IOp::Add, U64, acc, acc, cp));
        push(&mut f, b0, Inst::IBin(IOp::Xor, U64, acc, acc, v));
        push(&mut f, b0, Inst::IBin(IOp::Add, U64, acc, acc, cp));
    }
    // Phase 2: another P values disjoint in lifetime from Phase 1 -> pack_spill_slots reuses slots!
    let p2: Vec<VReg> = (0..P).map(|_| f.vreg(Cls::I)).collect();
    for (k, &v) in p2.iter().enumerate() {
        push(&mut f, b0, Inst::IBinI(IOp::Mul, U64, v, acc, (k as i64 + 1) * 5 + 1));
    }
    for &v in &p2 {
        let rot = f.vreg(Cls::I);
        push(&mut f, b0, Inst::IBinI(IOp::Rotl, U64, rot, acc, 3));
        push(&mut f, b0, Inst::IBin(IOp::Xor, U64, acc, rot, v));
    }
    f.blocks[b0 as usize].term = Term::Ret(vec![acc]);
    f.verify().unwrap();

    for extra in [&[][..], &["-copyreuse"][..], &["-split"][..]] {
        let o = options(extra);
        let al = allocate_checked(&o, &f);
        let spilled = al.loc.iter().filter(|l| matches!(l, Loc::Stack(_))).count();
        assert!(spilled > 0, "test expects spills under P={P}");
        let code = compile_checked(&o, &f);
        #[cfg(target_arch = "x86_64")]
        type Entry = extern "sysv64" fn(u64) -> u64;
        #[cfg(target_arch = "aarch64")]
        type Entry = extern "C" fn(u64) -> u64;
        let run: Entry = unsafe { std::mem::transmute(code.ptr()) };

        for seed_val in [0u64, 1, 77, 0xfeed_face_cafe_babe] {
            let p1_v: Vec<u64> = (0..P).map(|k| seed_val.wrapping_add((k as u64 + 1) * 3)).collect();
            let mut a = 0u64;
            for &v in &p1_v {
                a = a.wrapping_add(v);
                a ^= v;
                a = a.wrapping_add(v);
            }
            let p2_v: Vec<u64> = (0..P).map(|k| a.wrapping_mul((k as u64 + 1) * 5 + 1)).collect();
            for &v in &p2_v {
                a = a.rotate_left(3) ^ v;
            }
            assert_eq!(run(seed_val), a, "spill_pack_copy_reuse mismatch seed={seed_val:#x} extra={extra:?}");
        }
    }
}
