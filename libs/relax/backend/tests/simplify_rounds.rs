//! `simplify_core` ends a round once no later stage can change the body it already saw. The same
//! rounds run to their end (RELAX_OPT=-roundcut) must leave the same registers, instructions,
//! positions and report, and either way the function computes what it did.
use relax_backend::passes::simplify_core_mut;
use relax_backend::rir::*;
use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};

const U64: IntTy = IntTy { bits: 64, signed: false };
const WORD: Mem = Mem::Int(8, false);

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 8) as usize % n
    }
}

/// Mutable registers, constants, copies, compares, selects, divisions and slot accesses over a
/// small graph with loops, empty and unreachable blocks, and edges back to the entry.
fn random_func(seed: u64) -> Func {
    let mut rng = Rng(seed.wrapping_mul(0x9e3779b97f4a7c15) | 1);
    let mut f = Func::new("rounds".into(), 0);
    let params: Vec<VReg> = (0..3).map(|_| f.vreg(Cls::I)).collect();
    f.set_params(&params);
    f.set_rets([Cls::I]);
    let nb = 2 + rng.below(9);
    for _ in 0..nb {
        f.block();
    }
    let mut vals = params;
    for _ in 0..4 {
        vals.push(f.vreg(Cls::I));
    }
    for k in 3..7 {
        f.blocks.at_mut(0).push(Inst::Iconst(vals[k], k as i64 % 3), 1);
    }
    let slot = f.slot(16, 8);
    for bi in 0..nb {
        for n in 0..rng.below(7) {
            let [a, b, c] = [(); 3].map(|_| vals[rng.below(vals.len())]);
            // (a fresh result half of the time: what the single-definition folds look at)
            let d = if rng.below(2) == 0 { f.vreg(Cls::I) } else { vals[rng.below(vals.len())] };
            let k = [0, 1, 2, 3, 8, 255, -1][rng.below(7)];
            let cc = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Ge][rng.below(4)];
            let op = [IOp::Add, IOp::Sub, IOp::And, IOp::Or, IOp::Xor, IOp::Mul][rng.below(6)];
            let pos = (100 * bi + n + 2) as u64;
            let mut block = f.blocks.at_mut(bi);
            match rng.below(11) {
                0 | 1 => block.push(Inst::Iconst(d, k), pos),
                2 | 3 => block.push(Inst::Mov(d, a), pos),
                4 => block.push(Inst::IBin(op, U64, d, a, b), pos),
                5 => block.push(Inst::IBinI(op, U64, d, a, k), pos),
                6 => block.push(Inst::ICmpI(cc, false, d, a, k), pos),
                7 => block.push(Inst::ICmp(cc, true, d, a, b), pos),
                8 => block.push(Inst::Sel(d, a, b, c), pos),
                9 => block.push(Inst::IBinI(if k & 1 == 0 { IOp::Div } else { IOp::Rem }, U64, d, a, 6), pos),
                _ => {
                    let p = f.vreg(Cls::I);
                    let off = 8 * rng.below(2) as i32;
                    let mut block = f.blocks.at_mut(bi);
                    block.push(Inst::SlotAddr(p, slot), pos);
                    block.push(Inst::Store(WORD, p, off, a), pos);
                    block.push(Inst::Load(WORD, d, p, off), pos);
                }
            }
            if !vals.contains(&d) && rng.below(3) != 0 {
                vals.push(d);
            }
        }
        let c = vals[rng.below(vals.len())];
        let [t, e] = [(); 2].map(|_| rng.below(nb) as u32);
        let next = ((bi + 1) % nb) as u32;
        f.blocks[bi].term = match rng.below(8) {
            0 => Term::Ret1(c),
            1 | 2 => Term::Jump(t),
            3 => Term::Jump(next),
            _ => Term::Branch(c, t, if rng.below(3) == 0 { e } else { next }),
        };
        f.blocks.set_term_pos(bi, (100 * bi + 99) as u64);
    }
    f.blocks[nb - 1].term = Term::Ret1(vals[3]);
    f.verify().unwrap();
    f
}

#[test]
fn a_round_cut_short_leaves_what_whole_rounds_leave() {
    let cut = relax_session::Options::default();
    let mut whole = relax_session::Options::default();
    whole.opt.push("-roundcut".into());
    let (mut unchanged, mut returned) = (0, 0);
    for seed in 1800..=2500 {
        let f = random_func(seed);
        let (mut a, mut b) = (f.clone(), f.clone());
        // twice: the second call starts from an already simplified body
        for _ in 0..2 {
            let reports = [(&mut a, &cut), (&mut b, &whole)].map(|(g, o)| simplify_core_mut(o, g, None, seed % 2 == 0, true, 3));
            assert_eq!(reports[0], reports[1], "seed {seed}\n{}", f.dump());
            assert_eq!(a.dump(), b.dump(), "seed {seed}\n{}", f.dump());
            for k in 0..a.blocks.len() {
                let positions = |g: &Func| (g.blocks.pos(k).iter().collect::<Vec<_>>(), g.blocks.term_pos(k));
                assert_eq!(positions(&a), positions(&b), "seed {seed} b{k}");
            }
            unchanged += usize::from(reports[0] == relax_backend::analysis::PassMut::Unchanged);
        }
        for args in [[0, 1, 2], [1, 0, 7], [255, 1 << 40, 0]] {
            let input = EvalInput { args: args.map(Arg::I).to_vec(), ..EvalInput::default() };
            let before = eval(&f, &input);
            if matches!(before, EvalOutcome::Return(..)) {
                returned += 1;
                assert_eq!(eval(&a, &input), before, "seed {seed} {args:?}\n{}\n{}", f.dump(), a.dump());
            }
        }
    }
    assert!(unchanged > 70 && returned > 70, "unchanged {unchanged} returned {returned}");
}
