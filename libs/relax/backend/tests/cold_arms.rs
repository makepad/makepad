//! regalloc::sink_cold_blocks (the blocks the counting tier never saw run go behind the hot
//! ones): what moves, what stays (loop headers, latches and exits, uncounted code), and that the
//! host backend's code takes a moved arm correctly when it does run, through a jump table too.
#![cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
use relax_backend::{exec::Code, regalloc, rir::*};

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

fn block(f: &mut Func, count: f32, insts: Vec<Inst>, term: Term) {
    let b = f.block() as usize;
    f.blocks[b].pos = vec![0; insts.len()];
    f.blocks[b].insts = insts;
    f.blocks[b].term = term;
    f.blocks[b].count = count;
}

const ARMS: u64 = 8;

/// f(n, k): for i in 0..n, s = arm(i == k ? i % 8 + 8 : 0) applied to s. The hot arm adds i; the
/// eight never-run arms (compares of one value in a row: a jump table once lowered) each scale s
/// and add their number, and stand before the hot arm in the block order.
fn build(entry: f32) -> Func {
    let mut f = Func::new("cold_arms".into(), 0);
    let (n, k) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![n, k];
    f.rets = vec![Cls::I];
    let (i, s, more, hit, zero, low, which) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let count = |c: f32| if entry < 0.0 { -1.0 } else { c };
    let u = IntTy { bits: 64, signed: false };
    // 0 entry, 1 header, 2 pick, 3 pick the rare number, 4..12 tests, 12..20 arms, 20 hot,
    // 21 latch, 22 return
    let (test0, arm0, hot, latch, ret) = (4u32, 4 + ARMS as u32, 4 + 2 * ARMS as u32, 5 + 2 * ARMS as u32, 6 + 2 * ARMS as u32);
    block(&mut f, count(entry), vec![Inst::Iconst(i, 0), Inst::Iconst(s, 1), Inst::Iconst(zero, 0)], Term::Jump(1));
    block(&mut f, count(101.0), vec![Inst::ICmp(Cond::Lt, false, more, i, n)], Term::Branch(more, 2, ret));
    block(&mut f, count(100.0), vec![Inst::ICmp(Cond::Eq, false, hit, i, k)], Term::Branch(hit, 3, hot));
    block(&mut f, count(0.0), vec![Inst::IBinI(IOp::And, u, low, i, ARMS as i64 - 1), Inst::IBinI(IOp::Add, u, which, low, ARMS as i64)], Term::Jump(test0));
    for a in 0..ARMS as u32 {
        let c = f.vreg(Cls::I);
        let next = if a + 1 == ARMS as u32 { hot } else { test0 + a + 1 };
        block(&mut f, count(0.0), vec![Inst::ICmpI(Cond::Eq, false, c, which, (ARMS + a as u64) as i64)], Term::Branch(c, arm0 + a, next));
    }
    for a in 0..ARMS as u32 {
        let (m, t) = (f.vreg(Cls::I), f.vreg(Cls::I));
        block(&mut f, count(0.0), vec![Inst::IBinI(IOp::Mul, u, m, s, 31 + a as i64), Inst::IBinI(IOp::Add, u, t, m, a as i64), Inst::Mov(s, t)], Term::Jump(latch));
    }
    let t = f.vreg(Cls::I);
    block(&mut f, count(100.0), vec![Inst::IBin(IOp::Add, u, t, s, i), Inst::Mov(s, t)], Term::Jump(latch));
    let j = f.vreg(Cls::I);
    block(&mut f, count(100.0), vec![Inst::IBinI(IOp::Add, u, j, i, 1), Inst::Mov(i, j)], Term::Jump(1));
    block(&mut f, count(1.0), vec![], Term::Ret(vec![s]));
    f.verify().unwrap();
    f
}

fn model(n: u64, k: u64) -> u64 {
    (0..n).fold(1u64, |s, i| if i == k { s.wrapping_mul(31 + i % ARMS).wrapping_add(i % ARMS) } else { s.wrapping_add(i) })
}

#[test]
fn never_run_blocks_go_behind_the_hot_ones() {
    let o = relax_session::Options::default();
    let f = build(1.0);
    let freq: Vec<f32> = f.blocks.iter().map(|b| b.count / 101.0).collect();
    let (g, moved) = regalloc::sink_cold_blocks(&o, &f, Some(&freq)).expect("the arms move");
    g.verify().unwrap();
    let counts: Vec<f32> = g.blocks.iter().map(|b| b.count).collect();
    let cold = counts.iter().filter(|c| **c == 0.0).count();
    assert_eq!(cold, 1 + 2 * ARMS as usize);
    assert!(counts[counts.len() - cold..].iter().all(|c| *c == 0.0), "every never-run block is at the end: {counts:?}");
    assert_eq!(moved.unwrap(), counts.iter().map(|c| c / 101.0).collect::<Vec<_>>(), "the frequencies follow their blocks");
    // the pick's hot successor is the next block: it falls through
    assert!(matches!(g.blocks[2].term, Term::Branch(_, _, e) if e == 3), "{:?}", g.blocks[2].term);

    let mut off = o.clone();
    off.opt.push("-coldout".into());
    assert!(regalloc::sink_cold_blocks(&off, &f, None).is_none(), "-coldout");
    assert!(regalloc::sink_cold_blocks(&o, &build(-1.0), None).is_none(), "no counts");
    assert!(regalloc::sink_cold_blocks(&o, &build(0.0), None).is_none(), "an entry that never ran");

    // a never-run loop exit and latch stay where they are
    let mut f = build(1.0);
    let ret = f.blocks.len() - 1;
    f.blocks[ret].count = 0.0;
    f.blocks[ret - 1].count = 0.0;
    let (g, _) = regalloc::sink_cold_blocks(&o, &f, None).unwrap();
    let kept = g.blocks.len() - 1 - 2 * ARMS as usize;
    assert!(matches!(g.blocks[kept - 1].term, Term::Ret(_)) && matches!(g.blocks[kept - 2].term, Term::Jump(1)), "the exit and the latch stay among the hot blocks");
}

#[test]
fn a_sunk_arm_computes_the_same_when_it_runs() {
    type Entry = extern "C" fn(u64, u64) -> u64;
    for coldout in [true, false] {
        for entry in [1.0, -1.0] {
            let mut o = relax_session::Options::default();
            o.opt.push("+checkra".into());
            if !coldout {
                o.opt.push("-coldout".into());
            }
            let code = Code::new(&compile(&mut o, &build(entry))).unwrap();
            // SAFETY: the body takes two integers and returns one.
            let run: Entry = unsafe { std::mem::transmute(code.ptr()) };
            for n in [0, 1, 40] {
                // (never, and each of the eight arms)
                for k in (0..ARMS).map(|a| 16 + a).chain([u64::MAX]) {
                    assert_eq!(run(n, k), model(n, k), "coldout {coldout} counted {entry}: f({n}, {k})");
                }
            }
        }
    }
}
