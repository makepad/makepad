//! if_convert of a branch around one cheap integer operation (`if a > level { code += 1 }`, a
//! marching-squares cell): a select, for integer and float compares alike. The operation runs on
//! both ways then, so nothing that can trap, read memory or cost more than the branch qualifies.
//! A float compare keeps its meaning for NaN, whichever way the operation is on.
use relax_backend::{passes, rir::*};

const I64: IntTy = IntTy { bits: 64, signed: true };

/// f(a, b, n): d = n; if `cmp` == `taken` { `arm` }; return d
fn triangle(cmp: impl Fn(&mut Func, VReg, VReg, VReg) -> Vec<Inst>, arm: impl Fn(&mut Func, VReg, VReg, VReg) -> Vec<Inst>, taken: bool) -> Func {
    let mut f = Func::new("triangle".into(), 0);
    let [a, b, n, d, c] = [(); 5].map(|_| f.vreg(Cls::I));
    f.set_params([a, b, n]);
    f.set_rets([Cls::I]);
    let mut entry = vec![Inst::Mov(d, n)];
    entry.extend(cmp(&mut f, c, a, b));
    let arm = arm(&mut f, d, a, b);
    for _ in 0..3 { f.block(); }
    for (k, insts, term) in [(0, entry, if taken { Term::Branch(c, 1, 2) } else { Term::Branch(c, 2, 1) }), (1, arm, Term::Jump(2)), (2, vec![], Term::Ret1(d))] {
        f.blocks.at_mut(k).set_insts(insts, 0);
        f.blocks[k].term = term;
    }
    f.verify().unwrap();
    f
}

fn int_lt(_: &mut Func, c: VReg, a: VReg, b: VReg) -> Vec<Inst> {
    vec![Inst::ICmp(Cond::Lt, true, c, a, b)]
}

fn converted(f: &mut Func) -> bool {
    let changed = passes::if_convert(f, true, true);
    f.verify().unwrap();
    assert_eq!(changed, matches!(f.blocks[0].term, Term::Jump(2)));
    assert_eq!(changed, f.blocks.insts(0).iter().any(|i| matches!(i, Inst::Sel(..))));
    changed
}

#[test]
fn one_cheap_operation_becomes_a_select() {
    for op in [IOp::Add, IOp::Sub, IOp::Or, IOp::And, IOp::Xor] {
        for taken in [true, false] {
            // in place, and through a temporary; with a constant and with a register
            assert!(converted(&mut triangle(int_lt, |_, d, _, _| vec![Inst::IBinI(op, I64, d, d, 8)], taken)), "{op:?}");
            assert!(converted(&mut triangle(int_lt, |_, d, a, _| vec![Inst::IBin(op, I64, d, d, a)], taken)), "{op:?}");
            assert!(converted(&mut triangle(int_lt, |f, d, _, _| { let t = f.vreg(Cls::I); vec![Inst::IBinI(op, I64, t, d, 8), Inst::Mov(d, t)] }, taken)), "{op:?}");
        }
    }
}

#[test]
fn a_speculated_offset_is_not_known_in_bounds() {
    let mut f = triangle(int_lt, |f, d, _, _| { let t = f.vreg(Cls::I); vec![Inst::IBinI(IOp::Add, I64, t, d, 8), Inst::Mov(d, t)] }, true);
    let Inst::IBinI(_, _, t, ..) = f.blocks.insts(1)[0] else { panic!("the arm's sum") };
    f.mark(t, NONNULL);
    assert!(converted(&mut f));
    assert!(!f.has(t, NONNULL), "the sum also runs where the arm did not");
}

#[test]
fn dearer_or_trapping_arms_keep_their_branch() {
    let load = |f: &mut Func, d: VReg, a: VReg, _: VReg| { let t = f.vreg(Cls::I); vec![Inst::Load(Mem::Int(8, false), t, a, 0), Inst::IBin(IOp::Add, I64, d, d, t)] };
    let two = |_: &mut Func, d: VReg, a: VReg, b: VReg| vec![Inst::IBin(IOp::Add, I64, d, d, a), Inst::IBin(IOp::Xor, I64, d, d, b)];
    let store = |_: &mut Func, d: VReg, a: VReg, _: VReg| vec![Inst::Store(Mem::Int(8, false), a, 0, d), Inst::IBinI(IOp::Add, I64, d, d, 1)];
    assert!(!converted(&mut triangle(int_lt, load, true)));
    assert!(!converted(&mut triangle(int_lt, two, true)));
    assert!(!converted(&mut triangle(int_lt, store, true)));
    for op in [IOp::Div, IOp::Rem, IOp::Mul, IOp::Shl] {
        assert!(!converted(&mut triangle(int_lt, |_, d, a, _| vec![Inst::IBin(op, I64, d, d, a)], true)), "{op:?}");
    }
}

#[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
#[test]
fn float_compares_keep_their_nan_order() {
    use relax_backend::exec::Code;
    const CONDS: [Cond; 6] = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge];
    let o = relax_session::Options::default();
    let vals = [f64::NAN, -f64::NAN, 0.0, -0.0, 1.0, -1.5, f64::INFINITY, f64::NEG_INFINITY, f64::MIN_POSITIVE / 4.0];
    for (k, cc) in CONDS.into_iter().enumerate() {
        for taken in [true, false] {
            for wide in [true, false] {
                let mut f = triangle(|f, c, a, b| {
                    let cls = if wide { Cls::F64 } else { Cls::F32 };
                    let (x, y) = (f.vreg(cls), f.vreg(cls));
                    vec![Inst::Conv(Conv::BitsToF(wide), x, a), Inst::Conv(Conv::BitsToF(wide), y, b), Inst::FCmp(cc, wide, c, x, y)]
                }, |_, d, _, _| vec![match k % 3 { 0 => Inst::IBinI(IOp::Add, I64, d, d, 8), 1 => Inst::IBinI(IOp::Or, I64, d, d, 8), _ => Inst::IBinI(IOp::Xor, I64, d, d, 8) }], taken);
                assert!(converted(&mut f));
                #[cfg(target_arch = "x86_64")]
                let c = relax_backend::x64::compile_freq(&o, &f, &relax_backend::x64::Env::standalone(true), None).unwrap();
                #[cfg(target_arch = "aarch64")]
                let c = relax_backend::arm64::compile_freq(&o, &f, &relax_backend::arm64::Env::standalone(true), None).unwrap();
                let code = Code::new(&c.code[..c.text_len as usize]).unwrap();
                // SAFETY: `code` is a whole function compiled for this host, of three integer parameters and
                // one integer result; it touches no memory and `code` outlives every call of `run`.
                let run: extern "C" fn(u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for a in vals {
                    for b in vals {
                        let holds = match cc { Cond::Eq => a == b, Cond::Ne => a != b, Cond::Lt => a < b, Cond::Le => a <= b, Cond::Gt => a > b, Cond::Ge => a >= b };
                        // (the f32 values keep the order: the smallest one is zero there)
                        let holds = if wide { holds } else { let (a, b) = (a as f32, b as f32); match cc { Cond::Eq => a == b, Cond::Ne => a != b, Cond::Lt => a < b, Cond::Le => a <= b, Cond::Gt => a > b, Cond::Ge => a >= b } };
                        let bits = |x: f64| if wide { x.to_bits() } else { (x as f32).to_bits() as u64 };
                        for n in [3u64, 11] {
                            let sum = match k % 3 { 0 => n + 8, 1 => n | 8, _ => n ^ 8 };
                            assert_eq!(run(bits(a), bits(b), n), if holds == taken { sum } else { n }, "{a} {cc:?} {b} taken {taken} wide {wide}");
                        }
                    }
                }
            }
        }
    }
}
