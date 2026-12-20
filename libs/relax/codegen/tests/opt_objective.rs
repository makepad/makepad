//! Execute the same RIR before and after each size decision. On AArch64,
//! RELAX_INTERP=all also runs pre-switch RIR through the threaded interpreter.
#![cfg(all(unix, any(target_arch = "aarch64", target_arch = "x86_64")))]

#[cfg(target_arch = "aarch64")]
use relax_backend::arm64 as native;
#[cfg(target_arch = "x86_64")]
use relax_backend::x64 as native;
use relax_backend::{exec::Code, regalloc::reachable, rir::*, switch};
use relax_codegen::{interp, loops, opt, OptObjective};
use relax_session::Options;

const OBJECTIVES: [OptObjective; 3] = [OptObjective::Speed, OptObjective::SizeRaw, OptObjective::SizeCompressed];

/// The fixtures store their result in word zero and return it. Measure the
/// complete native body, including in-text jump tables, before page rounding.
fn check(f: &Func, inputs: &[u64], expected: impl Fn(&[u64], u64) -> u64) -> usize {
    f.verify().unwrap();
    let exercise = |entry: *const u8| {
        // SAFETY: the two integer arguments and one integer result use the host ABI.
        // The entry stays live throughout, and every sum length fits the buffer.
        let run: extern "C" fn(*mut u64, u64) -> u64 = unsafe { std::mem::transmute(entry) };
        for &x in inputs {
            let mut words: [u64; 65] = std::array::from_fn(|i| ((i + 1) as u64 ^ x).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut want = words;
            want[0] = expected(&words, x);
            assert_eq!(run(words.as_mut_ptr(), x), want[0], "{} input {x}", f.name);
            assert_eq!(words, want, "{} input {x}", f.name);
        }
    };
    // Keep an explicitly chosen compare chain from being lowered again for speed.
    let options = Options { no_jump_tables: true, ..Options::default() };
    let native = native::compile(&options, f, &native::Env::standalone(true)).unwrap();
    assert!(native.relocs.is_empty());
    let code = Code::new(&native.code).unwrap();
    exercise(code.ptr());
    if interp::selected(&f.name) && !f.blocks.iter().any(|b| matches!(b.term, Term::Switch(..))) {
        let (blob, relocs) = interp::maybe_compile(&options, f, SlotsPtr::NONE, 0, 0, 0, 0).unwrap();
        assert!(relocs.is_empty());
        let thunk = interp::install_linked(&blob, 0, 0, 0).unwrap();
        assert!(interp::is_entry(thunk));
        exercise(thunk as *const u8);
        eprintln!("{} interpreted {} inputs", f.name, inputs.len());
    }
    code.len()
}

#[test]
fn shared_tail_stays_shared() {
    let mut f = Func::new("shared_tail".into(), 0);
    let [base, x, bit, flag, y] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.params = vec![base, x];
    f.rets.push(Cls::I);
    for _ in 0..7 { f.block(); }
    f.blocks[0].insts.push(Inst::IBinI(IOp::And, U64, bit, x, 1));
    f.blocks[0].term = Term::Branch(bit, 1, 2);
    for i in [1, 2] {
        f.blocks[i].insts.push(Inst::Iconst(flag, (i == 1) as i64));
        f.blocks[i].term = Term::Jump(3);
    }
    // Both predecessors know the branch outcome. Threading them duplicates
    // the common calculation even after the dead condition is removed.
    f.blocks[3].insts = vec![
        Inst::IBinI(IOp::Mul, U64, y, x, 31),
        Inst::IBinI(IOp::Xor, U64, y, y, 170),
        Inst::IBinI(IOp::Mul, U64, y, y, 19),
        Inst::IBinI(IOp::Xor, U64, y, y, 73),
        Inst::IBinI(IOp::Mul, U64, y, y, 13),
        Inst::IBinI(IOp::Xor, U64, y, y, 139),
    ];
    f.blocks[3].term = Term::Branch(flag, 4, 5);
    for i in [4, 5] {
        f.blocks[i].insts.push(Inst::IBinI(IOp::Add, U64, y, y, i as i64));
        f.blocks[i].term = Term::Jump(6);
    }
    f.blocks[6].insts.push(Inst::Store(Mem::Int(8, false), base, 0, y));
    f.blocks[6].term = Term::Ret(vec![y]);
    for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
    let inputs: Vec<_> = (0..256u64).map(|k| k.wrapping_mul(0x9e37_79b9_7f4a_7c15)).collect();
    let expected = |_: &[u64], x: u64| {
        let y = (x.wrapping_mul(31) ^ 170).wrapping_mul(19) ^ 73;
        (y.wrapping_mul(13) ^ 139).wrapping_add(if x & 1 == 1 { 4 } else { 5 })
    };
    check(&f, &inputs, expected);
    let o = Options::default();
    let mut legacy = f.clone();
    use relax_backend::standalone::{optimise, Passes};
    optimise(&o, &mut legacy, Passes::Kernel);
    let mut speed = 0;
    for objective in OBJECTIVES {
        let mut body = f.clone();
        opt::opt_with_objective(&o, &mut body, objective);
        let bytes = check(&body, &inputs, expected);
        let insts = opt::inst_count(&body) - body.blocks.len();
        eprintln!("tail {objective:?} insts={insts} blocks={} bytes={bytes}", body.blocks.len());
        if objective == OptObjective::Speed {
            assert!(body.same_body_mapped(&mut |x| x, &legacy, &mut |x| x));
            speed = insts;
        } else {
            assert!(insts < speed, "{}", body.dump());
        }
    }
}

fn sum_loop() -> Func {
    let mut f = Func::new("sum".into(), 0);
    let [base, n, i, acc, x, enter, more] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.params = vec![base, n];
    f.rets = vec![Cls::I];
    for _ in 0..3 {
        f.block();
    }
    f.blocks[0].insts = vec![Inst::Iconst(i, 0), Inst::Iconst(acc, 0), Inst::ICmp(Cond::Lt, false, enter, i, n)];
    f.blocks[0].term = Term::Branch(enter, 1, 2);
    f.blocks[1].insts = vec![
        Inst::LoadX(Mem::Int(8, false), x, base, i, 3, 0),
        Inst::IBin(IOp::Add, U64, acc, acc, x),
        Inst::IBinI(IOp::Add, U64, i, i, 1),
        Inst::ICmp(Cond::Lt, false, more, i, n),
    ];
    f.blocks[1].term = Term::Branch(more, 1, 2);
    f.blocks[2].insts.push(Inst::Store(Mem::Int(8, false), base, 0, acc));
    f.blocks[2].term = Term::Ret(vec![acc]);
    for b in &mut f.blocks {
        b.pos.resize(b.insts.len(), 0);
    }
    f
}

#[test]
fn sum_unrolling_and_vectorization() {
    let o = Options::default();
    let lengths: Vec<u64> = (0..=65).collect();
    let expected = |words: &[u64], n: u64| words[..n as usize].iter().copied().fold(0u64, u64::wrapping_add);
    let f = sum_loop();
    check(&f, &lengths, expected);
    for unroll in [true, false] {
        let mut legacy = f.clone();
        let pass: fn(&Options, &mut Func, OptObjective) -> bool = if unroll {
            assert!(loops::unroll_loops(&o, &mut legacy));
            loops::unroll_loops_with_objective
        } else {
            assert!(loops::vectorize_reductions(&o, &mut legacy));
            loops::vectorize_reductions_with_objective
        };
        let mut speed = (0, 0);
        for objective in OBJECTIVES {
            let mut body = f.clone();
            assert_eq!(pass(&o, &mut body, objective), objective == OptObjective::Speed);
            let bytes = check(&body, &lengths, expected);
            let live = reachable(&body);
            let blocks = live.iter().filter(|&&b| b).count();
            let insts: usize = body.blocks.iter().zip(live).filter(|(_, b)| *b).map(|(b, _)| b.insts.len()).sum();
            let name = if unroll { "unroll" } else { "vectorize" };
            eprintln!("{name} {objective:?} insts={insts} blocks={blocks} bytes={bytes}");
            if objective == OptObjective::Speed {
                assert!(body.same_body_mapped(&mut |x| x, &legacy, &mut |x| x));
                speed = (insts, blocks);
            } else {
                assert!(insts < speed.0 && blocks < speed.1);
            }
        }
    }
}

#[test]
fn eliminate_only_zero_or_one_trip_without_copying() {
    let o = Options::default();
    let inputs = [0, 1, 2, 17, u64::MAX];
    for (pretest, trips) in [(true, 0), (true, 1), (true, 3), (false, 1), (false, 3)] {
        let mut f = Func::new("counted".into(), 0);
        let [base, x, i, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params = vec![base, x];
        f.rets.push(Cls::I);
        for _ in 0..4 { f.block(); }
        f.blocks[0].insts.push(Inst::Iconst(i, 0));
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].term = Term::Jump(2);
        f.blocks[2].insts = vec![Inst::IBinI(IOp::Mul, U64, x, x, 3), Inst::IBinI(IOp::Add, U64, i, i, 1)];
        f.blocks[2].term = Term::Jump(1);
        let test = if pretest { 1 } else { 2 };
        f.blocks[test].insts.push(Inst::ICmpI(Cond::Lt, false, c, i, trips));
        f.blocks[test].term = Term::Branch(c, if pretest { 2 } else { 1 }, 3);
        f.blocks[3].insts.push(Inst::Store(Mem::Int(8, false), base, 0, x));
        f.blocks[3].term = Term::Ret(vec![x]);
        for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
        let expected = |_: &[u64], x: u64| x.wrapping_mul(3u64.pow(trips as u32));
        check(&f, &inputs, expected);
        let mut legacy = f.clone();
        assert!(loops::unroll_const_loops(&o, &mut legacy));
        for objective in OBJECTIVES {
            let mut g = f.clone();
            let changed = loops::unroll_const_loops_with_objective(&o, &mut g, objective);
            if objective == OptObjective::Speed {
                assert!(g.same_body_mapped(&mut |v| v, &legacy, &mut |v| v));
            } else {
                assert_eq!(changed, trips <= 1);
                assert_eq!(g.blocks.len(), f.blocks.len());
                assert_eq!(relax_backend::passes::natural_loops(&g).1.is_empty(), trips <= 1);
            }
            opt::simplify_with_objective(&o, &mut g, None, true, true, objective);
            check(&g, &inputs, expected);
        }
        if pretest && trips == 1 {
            // The final header's comparison can itself be live on exit.
            f.blocks[3].term = Term::Ret(vec![c]);
            assert!(!loops::unroll_const_loops_with_objective(&o, &mut f, OptObjective::SizeRaw));
        }
    }
}

/// Return the one-based index of the first matching arm, or zero on a miss.
fn chain(keys: &[i64], cond: Cond) -> Func {
    let mut f = Func::new("dispatch".into(), 0);
    let [base, x, result] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.params = vec![base, x];
    f.rets = vec![Cls::I];
    for _ in 0..=keys.len() {
        f.block();
    }
    let exit = f.block();
    for (i, &k) in keys.iter().enumerate() {
        let c = f.vreg(Cls::I);
        let arm = f.block();
        let test = if k as i32 as i64 == k {
            Inst::ICmpI(cond, true, c, x, k)
        } else {
            let reg = f.vreg(Cls::I);
            f.blocks[i].insts.push(Inst::Iconst(reg, k));
            Inst::ICmp(cond, true, c, x, reg)
        };
        f.blocks[i].insts.push(test);
        f.blocks[i].term = Term::Branch(c, arm, i as u32 + 1);
        f.blocks[arm as usize].insts.push(Inst::Iconst(result, i as i64 + 1));
        f.blocks[arm as usize].term = Term::Jump(exit);
    }
    f.blocks[keys.len()].insts.push(Inst::Iconst(result, 0));
    f.blocks[keys.len()].term = Term::Jump(exit);
    f.blocks[exit as usize].insts.push(Inst::Store(Mem::Int(8, false), base, 0, result));
    f.blocks[exit as usize].term = Term::Ret(vec![result]);
    for b in &mut f.blocks {
        b.pos.resize(b.insts.len(), 0);
    }
    f
}

#[test]
fn native_switches_preserve_dispatch() {
    let o = Options::default();
    for (name, keys, cond) in [
        ("dense", (0..16).collect(), Cond::Eq),
        ("sparse", (0..16).map(|i| i * 4).collect(), Cond::Eq),
        ("unsigned_max", (-16..0).collect(), Cond::Eq),
        ("signed", vec![i64::MIN, i64::MIN + 1, -3, 0, 1, i64::MAX - 1], Cond::Le),
    ] {
        let f = chain(&keys, cond);
        let expected = |_: &[u64], x: u64| {
            keys.iter().position(|&k| if cond == Cond::Eq { x == k as u64 } else { (x as i64) <= k }).map_or(0, |i| i as u64 + 1)
        };
        let mut inputs: Vec<_> = (-64i64..128).map(|i| i as u64).collect();
        for &k in &keys {
            inputs.extend([k.wrapping_sub(1) as u64, k as u64, k.wrapping_add(1) as u64]);
        }
        check(&f, &inputs, expected);
        let min = switch::MIN_TABLE_CLUSTERS;
        let (legacy, origin) = switch::lower_switches(&o, &f, min).unwrap();
        let mut speed = 0;
        for objective in OBJECTIVES {
            let lowered = switch::lower_switches_with_objective(&o, &f, min, objective);
            let body = lowered.as_ref().map_or(&f, |(g, _)| g);
            let bytes = check(body, &inputs, expected);
            eprintln!("switch {name} {objective:?} bytes={bytes}");
            if objective == OptObjective::Speed {
                assert!(body.same_body_mapped(&mut |x| x, &legacy, &mut |x| x));
                assert_eq!(lowered.unwrap().1, origin);
                speed = bytes;
            } else if name == "sparse" {
                assert!(bytes < speed, "{objective:?} {bytes} vs {speed}");
            }
        }
    }
}
