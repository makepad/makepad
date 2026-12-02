//! Unsigned division by a constant when the dividend is known to be narrow (`udiv_magic_bounded`):
//! the multiply-high sequence needs no 65-bit add fix-up below 2^63, and is exact for every value
//! up to the bound.
use relax_backend::{passes, rir::*};

const U64: IntTy = IntTy { bits: 64, signed: false };

fn quotient(x: u64, (m, sh, add): (u64, u32, bool)) -> u64 {
    let hi = ((x as u128 * m as u128) >> 64) as u64;
    if add { ((x.wrapping_sub(hi) >> 1) + hi) >> sh } else { hi >> sh }
}

#[test]
fn bounded_magic_is_exact_up_to_the_bound() {
    let mut ds: Vec<u64> = vec![3, 5, 6, 7, 9, 10, 11, 13, 25, 400, 641, 1000, 65521, 7_000_000_007, u32::MAX as u64, (1 << 32) + 1, (1 << 62) + 1, u64::MAX - 1, u64::MAX];
    ds.extend((3..200).filter(|d: &u64| !d.is_power_of_two()));
    for k in [8u32, 16, 31, 32, 63] {
        ds.extend([(1u64 << k) - 1, (1u64 << k) + 1].into_iter().filter(|d| !d.is_power_of_two() && *d > 1));
    }
    for d in ds {
        for bits in 1..=64u8 {
            let magic = passes::udiv_magic_bounded(d, bits);
            assert!(bits == 64 || !magic.2, "d {d} bits {bits}: add fix-up");
            let max = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
            let top = max / d * d;
            let powers = (0..64).flat_map(|k| [(1u64 << k) - 1, 1u64 << k, (1u64 << k) + 1]);
            let edges = [0, 1, d - 1, d, d.saturating_add(1), max - 1, max, top, top.saturating_sub(1), top.saturating_sub(d)];
            for x in edges.into_iter().chain(powers) {
                if x <= max {
                    assert_eq!(quotient(x, magic), x / d, "d {d} bits {bits} x {x}");
                }
            }
        }
    }
    // every value of a small width
    for d in [3u64, 7, 400, 641, 1000] {
        let magic = passes::udiv_magic_bounded(d, 16);
        for x in 0..=u16::MAX as u64 {
            assert_eq!(quotient(x, magic), x / d, "d {d} x {x}");
        }
    }
}

/// `(x >> k) / d` and `% d` through simplify: no fix-up for a shifted dividend, the full-width one
/// keeps it, and both compute the quotient and remainder.
#[test]
fn simplify_uses_the_dividends_known_width() {
    for (k, d, fixup) in [(0i64, 7u64, true), (1, 7, false), (8, 400, false), (32, 3, false), (63, 3, false)] {
        // the shift count as an immediate, and as lowering leaves it: a register masked by 63
        for (op, imm) in [(IOp::Div, true), (IOp::Rem, true), (IOp::Div, false), (IOp::Rem, false)] {
            let mut f = Func::new("narrow".into(), 0);
            let x = f.vreg(Cls::I);
            f.params = vec![x];
            f.rets = vec![Cls::I];
            f.block();
            let [n, c, q, count, mask, masked] = [(); 6].map(|_| f.vreg(Cls::I));
            let shift = if imm { Inst::IBinI(IOp::Shr, U64, n, x, k) } else { Inst::IBin(IOp::Shr, U64, n, x, masked) };
            let insts = [Inst::Iconst(count, k), Inst::Iconst(mask, 63), Inst::IBin(IOp::And, U64, masked, count, mask), shift, Inst::Iconst(c, d as i64), Inst::IBin(op, U64, q, n, c)];
            for i in insts {
                f.blocks[0].insts.push(i);
                f.blocks[0].pos.push(0);
            }
            f.blocks[0].term = Term::Ret(vec![q]);
            passes::simplify(&relax_session::Options::default(), &mut f, None, true, true);
            f.verify().unwrap();
            // the fix-up subtracts the high half from the dividend before the last shift
            let subs = f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::IBin(IOp::Sub, ..))).count();
            assert_eq!(subs, fixup as usize + (op == IOp::Rem) as usize, "k {k} d {d} {op:?} imm {imm}\n{}", f.dump());
            #[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
            {
                #[cfg(target_arch = "x86_64")]
                let code = relax_backend::x64::compile(&relax_session::Options::default(), &f, &relax_backend::x64::Env::standalone(true)).unwrap().code;
                #[cfg(target_arch = "aarch64")]
                let code = relax_backend::arm64::compile(&relax_session::Options::default(), &f, &relax_backend::arm64::Env::standalone(true)).unwrap().code;
                let code = relax_backend::exec::Code::new(&code).unwrap();
                let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for x in [0u64, 1, d - 1, d, d + 1, d << k.min(50), 1 << 63, u64::MAX - 1, u64::MAX, 0x9e37_79b9_7f4a_7c15] {
                    let n = x >> k;
                    assert_eq!(run(x), if op == IOp::Div { n / d } else { n % d }, "k {k} d {d} {op:?} x {x}");
                }
            }
        }
    }
}
