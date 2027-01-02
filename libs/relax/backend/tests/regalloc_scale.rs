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
    f.blocks.at_mut(b as usize).push(i, 0);
}

fn nop_call(f: &mut Func, arg: VReg) -> Inst {
    let a = AsmBlock { code: NOP.to_vec(), ..AsmBlock::opaque(vec![PReg::int(0)]) };
    let asm = f.ops.new_asm(a);
    f.ops.call(Callee::Asm(asm), [arg], [])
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
    f.set_params([n, seed]);
    f.set_rets([Cls::I]);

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
        let call = nop_call(&mut f, acc);
        push(&mut f, body, call);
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
    f.blocks[fin as usize].term = Term::Ret1(acc);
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
    f.set_params([out, from, outer_n, inner_n]);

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
    let call = nop_call(&mut f, from);
    push(&mut f, ibody, call);
    push(&mut f, ibody, Inst::VX(VX::Add(VW::S), acc, acc, outer_inv));
    push(&mut f, ibody, Inst::VX(VX::Add(VW::S), acc, acc, inner_inv));
    let bit = f.vreg(Cls::I);
    let z = f.vreg(Cls::I);
    push(&mut f, ibody, Inst::IBinI(IOp::And, U64, bit, ii, 1));
    push(&mut f, ibody, Inst::ICmpI(Cond::Ne, false, z, bit, 0));
    f.blocks[ibody as usize].term = Term::Branch(z, ithen, ijoin);

    push(&mut f, ithen, Inst::VX(VX::Add(VW::S), cond_mod, cond_mod, outer_inv));
    f.blocks[ithen as usize].term = Term::Jump(ijoin);

    let call = nop_call(&mut f, from);
    push(&mut f, ijoin, call);
    push(&mut f, ijoin, Inst::VX(VX::Add(VW::S), acc, acc, cond_mod));
    push(&mut f, ijoin, Inst::IBinI(IOp::Add, U64, ii, ii, 1));
    f.blocks[ijoin as usize].term = Term::Jump(ihdr);

    push(&mut f, olatch, Inst::IBinI(IOp::Add, U64, oi, oi, 1));
    f.blocks[olatch as usize].term = Term::Jump(ohdr);

    push(&mut f, fin, Inst::VStore(out, 0, acc));
    f.blocks[fin as usize].term = Term::Ret0;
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
    f.set_params([x]);
    f.set_rets([Cls::I]);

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
    f.blocks[b0 as usize].term = Term::Ret1(acc);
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
    f.set_params([a, b, n]);
    f.set_rets([Cls::I]);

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
    f.blocks[fin as usize].term = Term::Ret1(global_v);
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
            regalloc::for_defs(&opt_f.ops, inst, |d| is_dead_def |= d == dead_loc);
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
    f.set_params([seed]);
    f.set_rets([Cls::I]);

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
    f.blocks[b0 as usize].term = Term::Ret1(acc);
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

fn host_config(o: &relax_session::Options) -> regalloc::RegConfig {
    #[cfg(target_arch = "aarch64")]
    { let _ = o; native::reg_config() }
    #[cfg(target_arch = "x86_64")]
    { native::reg_config(o) }
}

// Each counter is used and redefined on the hot path and carried around the cold
// calls. The optional load uses a two-level derived address after the cold path.
fn cold_loop(nvals: usize, calls: usize, offset: bool) -> (Func, Vec<f32>) {
    let mut f = Func::new("e1_cold_loop".into(), 0);
    let (base, n, take_cold) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.set_params([base, n, take_cold]);
    f.set_rets([Cls::I]);
    let (entry, header, hot, latch, done) = (f.block(), f.block(), f.block(), f.block(), f.block());
    let mut fr = vec![1.0; 5];
    let (w, ptr) = (f.vreg(Cls::I), f.vreg(Cls::I));
    if offset {
        push(&mut f, entry, Inst::IBinI(IOp::Add, U64, w, base, 1000));
        push(&mut f, entry, Inst::IBinI(IOp::Add, U64, ptr, w, 8));
    }
    let mut vals = Vec::new();
    for k in 0..nvals {
        let v = f.vreg(Cls::I);
        push(&mut f, entry, Inst::IBinI(IOp::Xor, U64, v, base, 17 * k as i64));
        vals.push(v);
    }
    f.blocks[entry as usize].term = Term::Jump(header);
    f.blocks[header as usize].term = Term::Branch(n, hot, done);
    let step = if offset {
        let loaded = f.vreg(Cls::I);
        push(&mut f, hot, Inst::Load(Mem::Int(8, false), loaded, ptr, 0));
        loaded
    } else {
        n
    };
    for &v in &vals {
        push(&mut f, hot, Inst::IBin(IOp::Add, U64, v, v, step));
    }
    let mut next = latch;
    for _ in 0..calls {
        let b = f.block();
        let call = nop_call(&mut f, vals[0]);
        push(&mut f, b, call);
        f.blocks[b as usize].term = Term::Jump(next);
        fr.push(0.0);
        next = b;
    }
    f.blocks[hot as usize].term = Term::Branch(take_cold, next, latch);
    push(&mut f, latch, Inst::IBinI(IOp::Sub, U64, n, n, 1));
    f.blocks[latch as usize].term = Term::Jump(header);
    let sum = f.vreg(Cls::I);
    push(&mut f, done, Inst::Mov(sum, base));
    for v in vals {
        push(&mut f, done, Inst::IBin(IOp::Add, U64, sum, sum, v));
    }
    f.blocks[done as usize].term = Term::Ret1(sum);
    f.verify().unwrap();
    (f, fr)
}

fn check_cold_execution(f: &Func, fr: &[f32], o: &relax_session::Options, nvals: usize, offset: bool) {
    let blob = native::compile_freq(o, f, &native::Env::standalone(true), Some(fr)).unwrap();
    let code = Code::new(&blob.code).unwrap();
    // The three RIR integer parameters and single integer result match this native ABI.
    let run: extern "C" fn(u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
    let cell = 23u64;
    let base = if offset { (&cell as *const u64 as u64).wrapping_sub(1008) } else { 41 };
    for n in [0u64, 3] {
        let inc = if offset { cell * n } else { n * (n + 1) / 2 };
        let expected = (0..nvals).fold(base, |s, k| s.wrapping_add((base ^ (17 * k as u64)).wrapping_add(inc)));
        for take_cold in [0, 1] {
            assert_eq!(run(base, n, take_cold), expected, "n={n}, cold={take_cold}");
        }
    }
}

fn saved_cold_calls(g: &Func) -> usize {
    g.blocks.iter().filter(|b| b.insts.iter().enumerate().any(|(i, inst)| {
        matches!(inst, any_call!()) && i > 0 && matches!(b.insts[i - 1], Inst::Mov(..))
            && matches!(b.insts.get(i + 1), Some(Inst::Mov(..)))
    })).count()
}

#[test]
fn proactive_cold_split_high_pressure_loop_passes_checkra_and_matches_rust() {
    let (f, fr) = cold_loop(14, 1, false);
    let o = options(&[]);
    let cfg = host_config(&o);
    let (g, al, _) = regalloc::allocate_split(&o, &f, &cfg, true, Some(&fr));
    let g = g.expect("high-pressure cold call should split");
    assert_eq!(saved_cold_calls(&g), 1);
    regalloc::check_or_fail(&o, &g, &cfg, &al, true).unwrap();
    check_cold_execution(&f, &fr, &o, 14, false);
}

#[test]
fn proactive_cold_split_remat_offset_chain_and_cap_soundness() {
    let (f, fr) = cold_loop(20, 80, true);
    for legacy in [false, true] {
        let o = if legacy { options(&["-proactivecold"]) } else { options(&[]) };
        let cfg = host_config(&o);
        let (g, al, _) = regalloc::allocate_split(&o, &f, &cfg, true, Some(&fr));
        let g = g.as_ref().unwrap_or(&f);
        if !legacy {
            let count = saved_cold_calls(g);
            assert!(0 < count && count < 80, "expected a split prefix at the growth cap, got {count}");
        }
        regalloc::check_or_fail(&o, g, &cfg, &al, true).unwrap();
        check_cold_execution(&f, &fr, &o, 20, true);
    }
}

// An opaque asm with an explicit register mask forces values that cross it
// into memory on either target. Its empty instruction stream leaves the
// numerical reference independent of register counts and instruction selection.
fn force_spills(f: &mut Func) -> Inst {
    let asm = AsmBlock { regs: u32::MAX as u64, ..AsmBlock::opaque(Vec::new()) };
    let asm = f.ops.new_asm(asm);
    f.ops.call(Callee::Asm(asm), [], [])
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Payload {
    CopyMerge,
    Remat,
    Conditional,
    PreviousIteration,
}

// The winner crosses a clobber outside the loop and dies before the clobber
// inside. Its root spills while its loop piece fits a register. The payload
// and its copy each have a separate lifetime across an in-loop clobber.
fn split_payload(mode: Payload) -> (Func, VReg, VReg, VReg) {
    let mut f = Func::new("e1_stack_payload".into(), 0);
    let (n, flag, seed) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (root, third, winner, u) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (i, acc, take) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.set_params([n, flag, seed]);
    f.push_ret(Cls::I);
    for v in [root, third, winner, u] {
        f.aux_mut().dbg.push(DbgVar { ctx: 0, local: v.0, loc: DbgLoc::Regs(vec![v]), k: Vec::new() });
    }
    let (entry, init, pre, head, read, latch, fin) = (f.block(), f.block(), f.block(), f.block(), f.block(), f.block(), f.block());
    push(&mut f, entry, Inst::IBinI(IOp::Xor, U64, third, seed, 99));
    push(&mut f, entry, Inst::IBinI(IOp::Xor, U64, winner, seed, 13));
    push(&mut f, entry, Inst::IBin(IOp::Xor, U64, i, seed, seed));
    if mode == Payload::Conditional {
        f.blocks[entry as usize].term = Term::Branch(flag, init, pre);
        push(&mut f, init, Inst::IBinI(IOp::Xor, U64, root, seed, 7));
    } else {
        f.blocks[entry as usize].term = Term::Jump(pre);
    }
    f.blocks[init as usize].term = Term::Jump(pre);
    if mode == Payload::Remat {
        push(&mut f, pre, Inst::Iconst(root, 7));
    }
    let spill = force_spills(&mut f);
    push(&mut f, pre, spill);
    push(&mut f, pre, Inst::Mov(acc, winner));
    let spill = force_spills(&mut f);
    push(&mut f, pre, spill);
    f.blocks[pre as usize].term = Term::Jump(head);

    if mode == Payload::CopyMerge {
        push(&mut f, head, Inst::IBin(IOp::Add, U64, root, seed, i));
    }
    let spill = force_spills(&mut f);
    push(&mut f, head, spill);
    f.blocks[head as usize].term = match mode {
        Payload::CopyMerge | Payload::Remat => Term::Jump(read),
        Payload::Conditional => Term::Branch(flag, read, latch),
        Payload::PreviousIteration => Term::Branch(i, read, latch),
    };
    push(&mut f, read, Inst::Mov(u, root));
    let spill = force_spills(&mut f);
    push(&mut f, read, spill);
    push(&mut f, read, Inst::IBin(IOp::Add, U64, acc, acc, u));
    f.blocks[read as usize].term = Term::Jump(latch);
    if mode == Payload::Remat {
        // The root has only identical constant definitions. After splitting,
        // the piece has a copy-in as well as a definition; it genuinely spills.
        push(&mut f, latch, Inst::Iconst(root, 7));
    }
    if mode == Payload::PreviousIteration {
        push(&mut f, latch, Inst::IBin(IOp::Add, U64, root, seed, i));
    }
    push(&mut f, latch, Inst::IBinI(IOp::Xor, U64, winner, i, 11));
    push(&mut f, latch, Inst::IBin(IOp::Xor, U64, acc, acc, winner));
    push(&mut f, latch, Inst::IBinI(IOp::Add, U64, i, i, 1));
    push(&mut f, latch, Inst::ICmp(Cond::Lt, false, take, i, n));
    f.blocks[latch as usize].term = Term::Branch(take, head, fin);
    if mode == Payload::CopyMerge {
        // Third dies at this move. It is disjoint from the root after loop
        // splitting, but held through the failed piece's in-loop lifetime.
        push(&mut f, fin, Inst::Mov(root, third));
        let spill = force_spills(&mut f);
        push(&mut f, fin, spill);
        push(&mut f, fin, Inst::IBin(IOp::Add, U64, acc, acc, root));
    }
    f.blocks[fin as usize].term = Term::Ret1(acc);
    f.verify().unwrap();
    (f, root, third, winner)
}

fn debug_pieces(f: &Func, v: VReg) -> Vec<VReg> {
    f.aux().dbg.iter().filter(|d| d.local == v.0).filter_map(|d| match &d.loc {
        DbgLoc::Regs(r) if r[0] != v => Some(r[0]),
        _ => None,
    }).collect()
}

fn check_split_payload(mode: Payload) {
    let (f, root, third, winner) = split_payload(mode);
    for skip in [true, false] {
        let mut o = if skip { options(&[]) } else { options(&["-skipbackra"]) };
        o.no_through = true;
        let cfg = host_config(&o);
        let (g, al, _) = regalloc::allocate_split(&o, &f, &cfg, true, None);
        let g = g.expect("the mixed-success loop must keep its winning piece");
        let winners = debug_pieces(&g, winner);
        assert!(winners.iter().any(|v| matches!(al.loc[v.0 as usize], Loc::Reg(_))), "winning piece missing in {mode:?}");
        let kept = debug_pieces(&g, root);
        if mode == Payload::Remat {
            assert!(kept.is_empty(), "a spilled piece of a recomputed constant must go back");
            assert_eq!(al.remat[root.0 as usize], regalloc::Remat::Const(7));
            assert_eq!(al.loc[root.0 as usize], Loc::None);
        } else if skip {
            assert_eq!(kept.len(), 1, "failed piece must remain in RIR under skip for {mode:?}");
            assert!(matches!(al.loc[root.0 as usize], Loc::Stack(_)), "{mode:?} root must spill");
            assert_eq!(al.loc[root.0 as usize], al.loc[kept[0].0 as usize]);
            if mode == Payload::CopyMerge {
                assert!(matches!(al.loc[third.0 as usize], Loc::Stack(_)));
                assert_ne!(al.loc[root.0 as usize], al.loc[third.0 as usize]);
            }
        } else {
            assert!(kept.is_empty(), "Pass 3 must erase the failed piece for {mode:?}");
        }
        regalloc::check_or_fail(&o, &g, &cfg, &al, true).unwrap();
        let code = compile_checked(&o, &f);
        let run: extern "C" fn(u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        let seed = 41u64;
        for n in [1, 4] {
            for flag in [0, 1] {
                let mut want = seed ^ 13;
                for i in 0..n {
                    match mode {
                        Payload::CopyMerge => want += seed + i,
                        Payload::Remat => want += 7,
                        Payload::Conditional if flag != 0 => want += seed ^ 7,
                        Payload::PreviousIteration if i != 0 => want += seed + i - 1,
                        _ => {}
                    }
                    want ^= i ^ 11;
                }
                if mode == Payload::CopyMerge { want += seed ^ 99; }
                assert_eq!(run(n, flag, seed), want, "{mode:?} n={n}, flag={flag}, skip={skip}");
            }
        }
    }
}

#[test]
fn loop_split_skip_p3_soundness_and_remat_fallback() {
    check_split_payload(Payload::CopyMerge);
    check_split_payload(Payload::Conditional);
    check_split_payload(Payload::Remat);
    check_nested_fallback();
}

#[test]
fn loop_initialized_option_keeps_failed_piece_in_root_slot() {
    check_split_payload(Payload::PreviousIteration);
}

fn check_nested_fallback() {
    let mut f = Func::new("e1_nested_fallback".into(), 0);
    let (n, seed) = (f.vreg(Cls::I), f.vreg(Cls::I));
    let (root, i, j, acc) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.set_params([n, seed]);
    f.push_ret(Cls::I);
    f.aux_mut().dbg.push(DbgVar { ctx: 0, local: root.0, loc: DbgLoc::Regs(vec![root]), k: Vec::new() });
    let (pre, outer, inner, leave, fin) = (f.block(), f.block(), f.block(), f.block(), f.block());
    push(&mut f, pre, Inst::IBinI(IOp::Xor, U64, root, seed, 7));
    let spill = force_spills(&mut f);
    push(&mut f, pre, spill);
    push(&mut f, pre, Inst::Mov(i, n));
    push(&mut f, pre, Inst::Iconst(acc, 0));
    f.blocks[pre as usize].term = Term::Jump(outer);
    push(&mut f, outer, Inst::IBin(IOp::Add, U64, root, root, seed));
    push(&mut f, outer, Inst::Iconst(j, 2));
    f.blocks[outer as usize].term = Term::Jump(inner);
    let spill = force_spills(&mut f);
    push(&mut f, inner, spill);
    push(&mut f, inner, Inst::IBin(IOp::Xor, U64, root, root, j));
    push(&mut f, inner, Inst::IBinI(IOp::Sub, U64, j, j, 1));
    f.blocks[inner as usize].term = Term::Branch(j, inner, leave);
    push(&mut f, leave, Inst::IBin(IOp::Add, U64, acc, acc, root));
    push(&mut f, leave, Inst::IBinI(IOp::Sub, U64, i, i, 1));
    f.blocks[leave as usize].term = Term::Branch(i, outer, fin);
    f.blocks[fin as usize].term = Term::Ret1(acc);
    f.verify().unwrap();
    let mut reference = None;
    for skip in [false, true] {
        let mut o = if skip { options(&[]) } else { options(&["-skipbackra"]) };
        o.no_through = true;
        let cfg = host_config(&o);
        let (g, al, _) = regalloc::allocate_split(&o, &f, &cfg, true, None);
        let g = g.expect("nested loop should retain its outer piece");
        let kept = debug_pieces(&g, root);
        assert_eq!(kept.len(), 1, "failed inner piece must be renamed back to its root");
        assert!(matches!(al.loc[kept[0].0 as usize], Loc::Reg(_)));
        regalloc::check_or_fail(&o, &g, &cfg, &al, true).unwrap();
        let body: Vec<_> = g.blocks.iter().map(|b| (b.insts.to_vec(), b.term)).collect();
        if let Some((blocks, loc)) = &reference {
            assert_eq!(&body, blocks, "nested fallback must perform the Pass 3 rename");
            assert_eq!(&al.loc, loc);
        }
        reference = Some((body, al.loc));
        let code = compile_checked(&o, &f);
        let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        for n in [1, 4] {
            let (mut value, mut sum) = (41 ^ 7, 0);
            for _ in 0..n {
                value = (value + 41) ^ 2 ^ 1;
                sum += value;
            }
            assert_eq!(run(n, 41), sum);
        }
    }
}
