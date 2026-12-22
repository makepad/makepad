//! Loop optimization for the closed-world, aborting wasm32 pipeline.
//! Run after inlining and freeze the result in the closure cache. Argument
//! promotion and decisions based on the full caller set follow the snapshot.
#![forbid(unsafe_code)]

use super::Unit;
use relax_backend::{passes, regalloc, rir::*, wasm};
use relax_codegen::{loops, opt, ranges, vectorize};
use std::collections::{BTreeMap, HashMap, HashSet};

mod memory;
mod scalar;
mod simd;

pub(super) struct Config {
    simd: bool,
}

fn eligible(f: &Func) -> bool {
    !f.naked && f.guard_calls.is_empty() && !f.blocks.iter().any(|b| matches!(b.term, Term::Invoke(..)))
}

fn compact(f: &mut Func) {
    passes::live_dce(f);
    passes::dce(f);
    passes::relayout(f);
    passes::compact_vregs(f);
    opt::compact_slots(f);
}

impl Config {
    pub(super) fn new(u: &Unit) -> Self {
        let simd = !u.prog.session.options.no_vectorize && u.aot_root_crate
            .is_some_and(|id| u.prog.crates[id as usize].cfg.holds("target_feature=simd128"));
        Self { simd }
    }

    pub(super) fn apply(&self, options: &crate::options::Options, f: &mut Func, ro: passes::RoReader) {
        if !eligible(f) { return; }
        let simplify = |f: &mut Func| passes::simplify(options, f, Some(ro), true, true);
        // Inline-expanded aggregates expose private slots and new aliases.
        // Recover those before deriving ranges and invariant expressions.
        scalar::min_max(f);
        simplify(f);
        passes::sroa_with(f, true);
        memory::slot_casts(f);
        simplify(f);
        ranges::fold_ranges(options, f);
        passes::licm(options, f);
        passes::gvn_pure(f);
        passes::fold_iv_copies(f);
        loops::forward_loop_store(f);
        simplify(f);
        opt::promote_wasm_loop_memory(f);
        scalar::count_matches(f);
        memory::group_bounds(f);
        memory::fold_bytes(f);
        simplify(f);

        // Plan counted maps before loop rotation. Straight-line expressions
        // and record exchanges appear after unrolling and specialization.
        if self.simd { vectorize::wasm_maps(options, f); }
        loops::unroll_const_loops(options, f);
        simplify(f);
        passes::rotate_loops(f);
        passes::specialize_state_self_loops(f);
        simplify(f);
        scalar::boolean_joins(f);
        if self.simd {
            simd::pack_transfers(f);
            vectorize::wasm_triples(options, f);
            simd::byte_sums(f);
        }
        scalar::strength_reduce(f);
        simplify(f);
        passes::licm(options, f);
        compact(f);
    }
}

pub(super) fn finish(funcs: &mut BTreeMap<u32, Box<Func>>) {
    let affected = memory::borrowed_slots(funcs);
    let mut bodies: Vec<_> = funcs.iter_mut().collect();
    wasm::parallel_mut(&mut bodies, wasm::jobs(), |_, (id, f)| {
        if !eligible(f) { return; }
        scalar::min_max(f);
        if affected.contains(*id) && opt::promote_wasm_loop_memory(f) { compact(f); }
        scalar::tail_calls(f, **id);
    });
}

fn reg_counts(f: &Func) -> Vec<(u32, u32)> {
    let mut counts = vec![(0u32, 0u32); f.vregs.len()];
    let mut uses = Vec::new();
    for p in &f.params { counts[p.0 as usize].0 += 1; }
    for b in &f.blocks {
        for i in &b.insts {
            i.for_uses(|v| counts[v.0 as usize].1 += 1);
            i.defs(|v| counts[v.0 as usize].0 += 1);
        }
        uses.clear();
        regalloc::term_uses(&b.term, &mut uses);
        for v in &uses { counts[v.0 as usize].1 += 1; }
    }
    counts
}

// Wasm has no multiply-high instruction. For a known 32-bit dividend,
// the reciprocal product fits entirely in i64. Leave full-width dividends
// as native div_u/rem_u, with a literal divisor visible to the engine.
pub(super) fn divide(options: &crate::options::Options, f: &mut Func) {
    let candidate = |i: &Inst| matches!(i,
        Inst::IBin(IOp::Div | IOp::Rem, U32, ..) | Inst::IBin(IOp::Rem, U64, ..));
    if !f.blocks.iter().flat_map(|b| &b.insts).any(candidate) { return; }
    let mut constants = vec![(false, None); f.vregs.len()];
    for p in &f.params { constants[p.0 as usize].0 = true; }
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        i.defs(|v| {
            let d = &mut constants[v.0 as usize];
            *d = (true, match *i {
                Inst::Iconst(_, k) if !d.0 && k > 1 && !(k as u64).is_power_of_two() => Some(k),
                _ => None,
            });
        });
    }
    let mut known = None;
    for bi in 0..f.blocks.len() {
        for j in (0..f.blocks[bi].insts.len()).rev() {
            let i = &f.blocks[bi].insts[j];
            if !candidate(i) { continue; }
            let Inst::IBin(op, ty, dst, x, divisor) = *i else { unreachable!() };
            let Some(k) = constants[divisor.0 as usize].1 else { continue };
            if ty == U64 {
                f.blocks[bi].insts[j] = Inst::IBinI(op, ty, dst, x, k);
                continue;
            }
            let Ok(d) = u32::try_from(k) else { continue };
            let widths = known.get_or_insert_with(|| passes::zero_above(options, f, &vec![false; f.vregs.len()]));
            if !(1..=32).contains(&widths[x.0 as usize]) {
                f.blocks[bi].insts[j] = Inst::IBinI(op, ty, dst, x, k);
                continue;
            }
            // With P=2^(32+floor(log2 d)), one of the two reciprocal
            // errors r and d-r is at most P/2^32. With the lower
            // reciprocal, add one to x before multiplying to compensate.
            let shift = 63 - d.leading_zeros();
            let p = 1u64 << shift;
            let round_down = p % u64::from(d) <= p >> 32;
            let multiplier = p / u64::from(d) + u64::from(!round_down);
            let mut code = Vec::new();
            let input = if round_down {
                let t = f.vreg(Cls::I);
                code.push(Inst::IBinI(IOp::Add, U64, t, x, 1));
                t
            } else { x };
            let product = f.vreg(Cls::I);
            let q = if op == IOp::Div { dst } else { f.vreg(Cls::I) };
            code.push(Inst::IBinI(IOp::Mul, U64, product, input, multiplier as i64));
            code.push(Inst::IBinI(IOp::Shr, U64, q, product, i64::from(shift)));
            if op == IOp::Rem {
                let t = f.vreg(Cls::I);
                code.push(Inst::IBinI(IOp::Mul, U32, t, q, k));
                code.push(Inst::IBin(IOp::Sub, U32, dst, x, t));
            }
            let b = &mut f.blocks[bi];
            let pos = b.pos[j];
            b.pos.splice(j..=j, std::iter::repeat(pos).take(code.len()));
            b.insts.splice(j..=j, code);
        }
    }
}

// A bulk copy has call overhead in the VM even for one element. Where
// the size is a runtime product (count * stride), give whole-word cases
// a single load/store path. The original handles zero and all other sizes.
pub(super) fn lower_copies(funcs: &mut BTreeMap<u32, Box<Func>>, link: &super::super::Linked) -> Result<(), String> {
    use wasm::{Builtin, HostBind};
    #[derive(Copy, Clone)]
    enum Length { Constant(u32), Product }
    let copies: HashSet<_> = link.host.iter().filter_map(|(&id, bind)| {
        matches!(bind, HostBind::Builtin(Builtin::Memcpy | Builtin::Memmove)).then_some(id)
    }).collect();
    if copies.is_empty() { return Ok(()); }
    let mut tasks: Vec<_> = funcs.values_mut().map(|f| (f, Ok(()))).collect();
    wasm::parallel_mut(&mut tasks, wasm::jobs(), |_, (f, result)| {
        if !eligible(f) { return; }
        let mut sites = Vec::new();
        for (bi, b) in f.blocks.iter().enumerate() {
            for (p, i) in b.insts.iter().enumerate() {
                let Inst::Call(Callee::Host(sym), args, out) = i else { continue };
                if !out.is_empty() || sym.off != 0 || !copies.contains(&sym.id) { continue; }
                let &[d, s, n] = args.as_slice() else { continue };
                if d != s { sites.push((bi, p, d, s, n)); }
            }
        }
        if sites.is_empty() { return; }
        let mut sizes = vec![(false, None); f.vregs.len()];
        for p in &f.params { sizes[p.0 as usize].0 = true; }
        for i in f.blocks.iter().flat_map(|b| &b.insts) {
            i.defs(|v| {
                let state = &mut sizes[v.0 as usize];
                *state = (true, match *i {
                    Inst::Iconst(_, k @ (1 | 2 | 4 | 8)) if !state.0 => Some(Length::Constant(k as u32)),
                    Inst::IBin(IOp::Mul, ..) if !state.0 => Some(Length::Product),
                    _ => None,
                });
            });
        }
        let mut changed = false;
        for (bi, p, d, s, n) in sites.into_iter().rev() {
            let Some(size) = sizes[n.0 as usize].1 else { continue };
            changed = true;
            if let Length::Constant(size) = size {
                f.blocks[bi].insts[p] = Inst::Copy(d, s, size);
                continue;
            }
            let b = &mut f.blocks[bi];
            let pos = b.pos[p];
            let tail = Block {
                insts: b.insts.split_off(p + 1), pos: b.pos.split_off(p + 1),
                term: std::mem::replace(&mut b.term, Term::Unreachable), term_pos: b.term_pos, count: b.count,
            };
            let call = b.insts.pop().unwrap();
            b.pos.pop();
            let join = f.blocks.len() as u32;
            f.blocks.push(tail);
            let block = |i, term| Block { insts: vec![i], pos: vec![pos], term, term_pos: pos, count: -1. };
            let mut other = join + 1;
            f.blocks.push(block(call, Term::Jump(join)));
            for bytes in [8, 4, 2, 1] {
                let copy = f.blocks.len() as u32;
                f.blocks.push(block(Inst::Copy(d, s, bytes), Term::Jump(join)));
                let c = f.vreg(Cls::I);
                let cmp = Inst::ICmpI(Cond::Eq, false, c, n, i64::from(bytes));
                let term = Term::Branch(c, copy, other);
                if bytes == 1 {
                    let b = &mut f.blocks[bi];
                    b.insts.push(cmp);
                    b.pos.push(pos);
                    b.term = term;
                    b.term_pos = pos;
                } else {
                    other = f.blocks.len() as u32;
                    f.blocks.push(block(cmp, term));
                }
            }
        }
        if changed { passes::relayout(f); *result = f.verify(); }
    });
    tasks.into_iter().map(|(_, r)| r).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finish(f: &mut Func) {
        for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
        f.verify().unwrap();
    }

    #[test]
    fn reassembly_requires_one_source_and_all_bits() {
        for (same, shift, fold) in [(true, 16, true), (true, 24, false), (false, 16, false)] {
            let mut f = Func::new("bytes".into(), 0);
            let [p, x, y, lo, a, hi, word] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params = vec![p];
            f.rets = vec![Cls::I];
            f.block();
            f.blocks[0].insts = vec![
                Inst::Load(Mem::Int(4, false), x, p, 0),
                Inst::Load(Mem::Int(4, false), y, p, 4),
                Inst::IBinI(IOp::And, U64, lo, x, 65535),
                Inst::IBinI(IOp::Shr, U64, a, if same { x } else { y }, shift),
                Inst::IBinI(IOp::Shl, U64, hi, a, 16),
                Inst::IBin(IOp::Or, U64, word, lo, hi),
            ];
            f.blocks[0].term = Term::Ret(vec![word]);
            finish(&mut f);
            memory::fold_bytes(&mut f);
            f.verify().unwrap();
            assert_eq!(f.blocks[0].insts.iter().any(|i| matches!(i, Inst::IBin(IOp::Or, ..))), !fold);
        }
    }

    #[test]
    fn consecutive_checks_preserve_the_first_bad_index() {
        for (same, store, load) in [(true, false, false), (true, true, false), (true, false, true), (false, false, false)] {
            let mut f = Func::new("bounds".into(), 0);
            let [x, n] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params = vec![x, n];
            for _ in 0..7 { f.block(); }
            for b in 0..3 {
                let idx = if b == 0 { x } else { f.vreg(Cls::I) };
                let test = f.vreg(Cls::I);
                if b == 1 && load {
                    let value = f.vreg(Cls::I);
                    f.blocks[b].insts.push(Inst::Load(Mem::Int(1, false), value, x, 0));
                    f.blocks[3].insts.push(Inst::Store(Mem::Int(1, false), x, 1, value));
                }
                let code = &mut f.blocks[b].insts;
                if b == 2 && store { code.push(Inst::Store(Mem::Int(1, false), x, 0, n)); }
                if b != 0 { code.push(Inst::IBinI(IOp::Add, U32, idx, x, b as i64)); }
                code.push(Inst::ICmp(Cond::Lt, false, test, idx, n));
                f.blocks[b].term = Term::Branch(test, b as u32 + 1, b as u32 + 4);
                let callee = if !same && b == 2 { 2 } else { 1 };
                f.blocks[b + 4].insts.push(Inst::Call(Callee::Fn(callee), vec![idx, n], vec![]));
                f.blocks[b + 4].term = Term::Unreachable;
            }
            f.blocks[3].term = Term::Ret(vec![]);
            finish(&mut f);
            memory::group_bounds(&mut f);
            f.verify().unwrap();
            let errors: Vec<_> = f.blocks.iter().flat_map(|b| &b.insts).filter_map(|i| {
                if let Inst::Call(_, args, _) = i { Some(args.as_slice()) } else { None }
            }).collect();
            if same && !store && !load {
                assert_eq!(errors.len(), 2);
                assert!(errors.iter().any(|a| *a == [n, n]));
                assert!(errors.iter().any(|a| *a == [x, n]));
            } else {
                assert_eq!(errors.len(), 3);
            }
        }
    }

    #[test]
    fn exchange_requires_readable_destinations_and_an_address_guard() {
        for swap in [false, true] {
            let mut f = Func::new("exchange".into(), 0);
            let [x, y, z, a, b, c, d] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params = vec![x, y, z];
            f.block();
            let dst = if swap { y } else { z };
            let word = Mem::Int(8, false);
            f.blocks[0].insts = vec![
                Inst::Load(word, a, x, 0), Inst::Load(word, b, x, 8),
                Inst::Load(word, c, y, 0), Inst::Load(word, d, y, 8),
                Inst::Store(word, x, 0, c), Inst::Store(word, x, 8, d),
                Inst::Store(word, dst, 0, a), Inst::Store(word, dst, 8, b),
            ];
            f.blocks[0].term = Term::Ret(vec![]);
            finish(&mut f);
            simd::pack_transfers(&mut f);
            f.verify().unwrap();
            let all = || f.blocks.iter().flat_map(|b| &b.insts);
            assert_eq!(all().filter(|i| matches!(i, Inst::VLoad(..))).count(), if swap { 2 } else { 0 });
            assert_eq!(all().filter(|i| matches!(i, Inst::Store(..))).count(), 4);
            assert_eq!(all().any(|i| matches!(i, Inst::ICmpI(Cond::Le, false, _, _, 0xffff_fff0))), swap);
        }
    }
}
