//! Branches decided on the way in. `len == K && bytes == ..` lowers to `r = 0`, the length test, a
//! byte compare and one shared test of r: where the lengths differ r is known, and testing it
//! again costs a compare per arm of a string match. An edge into a block that only tests a value
//! goes straight to the successor the test picks when that value is known on the edge. The middle
//! end threads blocks that end in a jump (`passes::thread_known`); these edges leave a branch.
//! With the constants nobody reads any more gone, what is left of a string match is a chain of
//! length tests, which `switch::lower_switches` turns into one jump on the length. Edges only
//! move: no block is made or copied, so block frequencies keep their meaning.
//! RELAX_OPT=-a64edges: off.

use super::*;
use crate::passes::cmp_i;

/// Blocks and instructions looked back over for what an edge knows
const BACK_BLOCKS: usize = 8;
const BACK_INSTS: usize = 64;
/// Tests one edge passes at most
const HOPS: usize = 64;
const NONE: u32 = u32::MAX;
const MANY: u32 = u32::MAX - 1;

/// A block that only branches on `x <cond> k`
#[derive(Clone, Copy)]
struct Test {
    x: VReg,
    cond: Cond,
    signed: bool,
    k: i64,
    t: u32,
    e: u32,
}

#[derive(Clone, Copy)]
enum Fact {
    Is(i64),
    Not(i64),
}

impl Test {
    /// The successor taken, when the fact decides it
    fn pick(&self, fact: Fact) -> Option<u32> {
        let holds = match fact {
            Fact::Is(v) => cmp_i(self.cond, self.signed, v, self.k),
            Fact::Not(v) if v == self.k && matches!(self.cond, Cond::Eq | Cond::Ne) => self.cond == Cond::Ne,
            Fact::Not(_) => return None,
        };
        Some(if holds { self.t } else { self.e })
    }
}

/// What the branch ending `b` says about x on its edge to `to`
fn branch_fact(ops: &OpPool, b: BlockRef<'_>, to: u32, x: VReg) -> Option<Fact> {
    let Term::Branch(c, t, e) = b.term else { return None };
    if t == e {
        return None;
    }
    if c == x {
        return Some(if to == t { Fact::Not(0) } else { Fact::Is(0) });
    }
    // the compare, when nothing after it writes what it read or made
    for i in b.insts.iter().rev() {
        let mut hit = false;
        regalloc::for_defs(ops, i, |d| hit |= d == c || d == x);
        if hit {
            return match *i {
                Inst::ICmpI(cond @ (Cond::Eq | Cond::Ne), _, d, y, k) if d == c && y == x && d != x => {
                    Some(if (cond == Cond::Eq) == (to == t) { Fact::Is(k) } else { Fact::Not(k) })
                }
                _ => None,
            };
        }
    }
    None
}

/// The successor of `test` that the edge `from -> to` always takes: x is looked up backwards
/// through the blocks that control must have come through.
fn decided(f: &Func, pred: &[u32], mut from: u32, mut to: u32, test: &Test) -> Option<u32> {
    let mut budget = BACK_INSTS;
    for _ in 0..BACK_BLOCKS {
        let b = f.blocks.at(from as usize);
        if let Some(s) = branch_fact(&f.ops, b, to, test.x).and_then(|fact| test.pick(fact)) {
            return Some(s);
        }
        for i in b.insts.iter().rev() {
            budget = budget.checked_sub(1)?;
            let mut def = false;
            regalloc::for_defs(&f.ops, i, |d| def |= d == test.x);
            if def {
                let Inst::Iconst(_, v) = *i else { return None };
                return test.pick(Fact::Is(v));
            }
        }
        if from == 0 || pred[from as usize] >= MANY {
            return None;
        }
        (to, from) = (from, pred[from as usize]);
    }
    None
}

/// Blocks an edge of the depth-first search goes back to: an edge into the middle of a loop past
/// its header would give the loop a second entry.
fn loop_heads(f: &Func) -> Vec<bool> {
    let mut head = vec![false; f.blocks.len()];
    let mut state = vec![0u8; f.blocks.len()];
    let mut stack = vec![(0u32, f.blocks[0].term.succs(&f.ops))];
    state[0] = 1;
    while let Some((b, succs)) = stack.last_mut() {
        match succs.next() {
            Some(t) => match state[t as usize] {
                0 => {
                    state[t as usize] = 1;
                    stack.push((t, f.blocks[t as usize].term.succs(&f.ops)));
                }
                1 => head[t as usize] = true,
                _ => {}
            },
            None => {
                state[*b as usize] = 2;
                stack.pop();
            }
        }
    }
    head
}

/// One round: the edges that move, as (block, its successor before, after).
fn moves(f: &Func) -> Vec<(u32, u32, u32)> {
    let nb = f.blocks.len();
    let pure = |b: BlockRef| matches!(b.term, Term::Branch(_, t, e) if t != e) && matches!(b.insts, [] | [Inst::ICmpI(..)]);
    if !f.blocks.iter().any(pure) {
        return Vec::new();
    }
    let mut uses = vec![0u32; f.vregs.len()];
    let mut pred = vec![NONE; nb];
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in b.insts {
            regalloc::for_uses(&f.ops, i, |u| uses[u.0 as usize] += 1);
        }
        regalloc::term_uses(&f.ops, &b.term, &mut tu);
        for u in &tu {
            uses[u.0 as usize] += 1;
        }
        for s in b.term.succs(&f.ops) {
            let p = &mut pred[s as usize];
            *p = if *p == NONE { bi as u32 } else { MANY };
        }
    }
    let tests: Vec<Option<Test>> = f.blocks.iter().map(|b| {
        let Term::Branch(c, t, e) = b.term else { return None };
        if !pure(b) {
            return None;
        }
        match b.insts {
            [] => Some(Test { x: c, cond: Cond::Ne, signed: false, k: 0, t, e }),
            // (only this block reads the compare: passing the block by loses nothing)
            [Inst::ICmpI(cond, signed, d, x, k)] if *d == c && d != x && uses[c.0 as usize] == 1 => Some(Test { x: *x, cond: *cond, signed: *signed, k: *k, t, e }),
            _ => None,
        }
    }).collect();
    let mut heads = None;
    let mut out = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        if !matches!(b.term, Term::Jump(_) | Term::Branch(..)) {
            continue;
        }
        for s in b.term.succs(&f.ops) {
            let mut at = s;
            for _ in 0..HOPS {
                let Some(test) = &tests[at as usize] else { break };
                let Some(next) = decided(f, &pred, bi as u32, s, test) else { break };
                if next == at || heads.get_or_insert_with(|| loop_heads(f))[at as usize] {
                    break;
                }
                at = next;
            }
            if at != s {
                out.push((bi as u32, s, at));
            }
        }
    }
    out
}

/// Constants no path reads any more, in the blocks of the edges that moved and those passed by.
fn drop_dead_consts(f: &mut Func) {
    let reach = regalloc::reachable(f);
    let live = regalloc::live_in_sets(f, &reach);
    let mut read = Vec::new();
    for bi in 0..f.blocks.len() {
        if !reach[bi] || !f.blocks.insts(bi).iter().any(|i| matches!(i, Inst::Iconst(..))) {
            continue;
        }
        let b = f.blocks.at(bi);
        let mut dead = Vec::new();
        for (k, i) in b.insts.iter().enumerate() {
            let Inst::Iconst(d, _) = *i else { continue };
            // read later in the block, or overwritten there, or live on the way out
            let mut fate = None;
            for j in &b.insts[k + 1..] {
                regalloc::for_uses(&f.ops, j, |u| if u == d { fate = Some(true) });
                if fate.is_some() { break; }
                regalloc::for_defs(&f.ops, j, |u| if u == d { fate = Some(false) });
                if fate.is_some() { break; }
            }
            let kept = fate.unwrap_or_else(|| {
                regalloc::term_uses(&f.ops, &b.term, &mut read);
                read.contains(&d) || b.term.succs(&f.ops).any(|s| live.has(s as usize, d.0))
            });
            if !kept {
                dead.push(k);
            }
        }
        let mut b = f.blocks.at_mut(bi);
        for k in dead.into_iter().rev() {
            b.remove(k);
        }
    }
}

pub(super) fn thread_edges_cow(options: &relax_session::Options, cur: &mut std::borrow::Cow<'_, Func>) {
    if cur.baseline() || crate::stats::opt_off(options, "-a64edges") {
        return;
    }
    // a pass by one test can leave the next block a pure test: a few rounds settle it
    for _ in 0..4 {
        let moved = moves(cur);
        if moved.is_empty() {
            return;
        }
        let f = cur.to_mut();
        for (b, from, to) in moved {
            match &mut f.blocks[b as usize].term {
                Term::Jump(t) => *t = to,
                Term::Branch(_, t, e) => *(if *t == from { t } else { e }) = to,
                _ => unreachable!("only jumps and branches move"),
            }
        }
        drop_dead_consts(f);
    }
}

#[cfg(test)]
mod tests {
    use super::super::cross_tests::block;
    use super::*;
    use crate::rir_eval::{eval_in, Arg, Env as EvalEnv, EvalInput, EvalOutcome};

    fn threaded(f: &Func) -> Func {
        let mut cur = std::borrow::Cow::Borrowed(f);
        thread_edges_cow(&Default::default(), &mut cur);
        cur.verify().unwrap();
        cur.into_owned()
    }

    fn run(f: &Func, args: &[u64]) -> EvalOutcome {
        let input = EvalInput { args: args.iter().map(|&a| Arg::I(a)).collect(), ..Default::default() };
        eval_in(&EvalEnv { funcs: &[], max_steps: 400 }, f, &input)
    }

    /// `match s { arm => i, .. }` over lengths, the bytes stood in for by one register: per arm
    /// `r = 0; if len == L { r = bytes == B }; if r != 0 { return i }`.
    fn string_match(arms: &[(i64, i64)]) -> Func {
        let mut f = Func::new("string_match".into(), 0);
        let [len, bytes] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([len, bytes]);
        f.push_ret(Cls::I);
        for (i, &(l, b)) in arms.iter().enumerate() {
            let at = 4 * i as u32;
            let [r, c, out] = std::array::from_fn(|_| f.vreg(Cls::I));
            block(&mut f, vec![Inst::Iconst(r, 0), Inst::ICmpI(Cond::Eq, false, c, len, l)], Term::Branch(c, at + 1, at + 2));
            block(&mut f, vec![Inst::ICmpI(Cond::Eq, false, r, bytes, b)], Term::Jump(at + 2));
            block(&mut f, vec![], Term::Branch(r, at + 3, at + 4));
            block(&mut f, vec![Inst::Iconst(out, i as i64)], Term::Ret1(out));
        }
        let none = f.vreg(Cls::I);
        block(&mut f, vec![Inst::Iconst(none, -1)], Term::Ret1(none));
        f
    }

    #[test]
    fn a_string_match_tests_its_length_once() {
        let arms: Vec<(i64, i64)> = (0..35).map(|i| (2 + i * 7 % 9, 100 + i)).collect();
        let f = string_match(&arms);
        let g = threaded(&f);
        for len in 0..13 {
            for bytes in 98..138 {
                let want = run(&f, &[len, bytes]);
                assert!(matches!(want, EvalOutcome::Return(..)));
                assert_eq!(run(&g, &[len, bytes]), want, "len {len} bytes {bytes}");
            }
        }
        // the lengths are one chain now: a switch, after which only equal lengths' arms are tried
        let (h, _) = crate::switch::lower_switches(&Default::default(), &g, 4).expect("a chain of length tests");
        assert!(matches!(h.blocks[0].term, Term::Switch(..)), "{}", h.dump());
        for &(len, bytes) in &arms {
            assert_eq!(run(&h, &[len as u64, bytes as u64]), run(&f, &[len as u64, bytes as u64]));
        }
    }

    /// Random graphs, loops included, of constants, copies, compares and branches on both.
    #[test]
    fn edges_move_only_where_the_test_is_decided() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let (mut moved, mut returned) = (0, 0);
        for _ in 0..6000 {
            let mut f = Func::new("edges".into(), 0);
            let v: Vec<VReg> = (0..5).map(|_| f.vreg(Cls::I)).collect();
            f.set_params(v[..3].to_vec());
            f.push_ret(Cls::I);
            let nb = 4 + below(9) as u32;
            for b in 0..nb {
                let mut insts = Vec::new();
                if b == 0 {
                    insts.extend([Inst::Iconst(v[3], below(3) as i64), Inst::Iconst(v[4], below(3) as i64)]);
                }
                for _ in 0..below(4) {
                    let (d, x) = (v[below(5) as usize], v[below(5) as usize]);
                    insts.push(match below(3) {
                        0 => Inst::Iconst(d, below(3) as i64),
                        1 => Inst::Mov(d, x),
                        _ => Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, d, x, 1),
                    });
                }
                if b + 1 == nb {
                    block(&mut f, insts, Term::Ret1(v[below(5) as usize]));
                    continue;
                }
                let (t, e) = (1 + below(u64::from(nb) - 1) as u32, 1 + below(u64::from(nb) - 1) as u32);
                let term = match below(8) {
                    0 => Term::Jump(t),
                    1..=3 => Term::Branch(v[below(5) as usize], t, e),
                    _ => {
                        let c = f.vreg(Cls::I);
                        let cond = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Ge][below(4) as usize];
                        insts.push(Inst::ICmpI(cond, below(2) == 0, c, v[below(5) as usize], below(3) as i64));
                        if below(4) == 0 {
                            insts.push(Inst::Iconst(v[below(5) as usize], below(3) as i64));
                        }
                        Term::Branch(c, t, e)
                    }
                };
                block(&mut f, insts, term);
            }
            f.verify().unwrap();
            moved += usize::from(!moves(&f).is_empty());
            let g = threaded(&f);
            for k in 0..27 {
                let args = [k % 3, k / 3 % 3, k / 9];
                let want = run(&f, &args);
                if matches!(want, EvalOutcome::Return(..)) {
                    returned += 1;
                    assert_eq!(run(&g, &args), want, "{args:?}\n{}\n{}", f.dump(), g.dump());
                }
            }
        }
        assert!(moved > 500 && returned > 20_000, "moved {moved} returned {returned}");
    }
}
