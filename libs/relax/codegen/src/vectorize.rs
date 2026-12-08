//! Vectorise stream maps and reductions and pack independent floating-point expressions and recurrences.

use relax_base::fxhash::{HashMap as FxHashMap, HashSet as FxHashSet};
use crate::loops::{head_pos, U64_TY};
use relax_backend::regalloc::{for_defs, for_uses};
use relax_backend::rir::*;

/// One operation per lane, in the scalar operand order. In particular MinLt and
/// MinNum are different on unordered inputs. No reassociation or contraction.
fn packed_float_op(op: FOp, width: VW) -> VX {
    match op {
        FOp::Add => VX::FAdd(width, NanBits::Host),
        FOp::Sub => VX::FSub(width, NanBits::Host),
        FOp::Mul => VX::FMul(width, NanBits::Host),
        FOp::Div => VX::FDiv(width, NanBits::Host),
        FOp::Min => VX::FMinNum(width),
        FOp::Max => VX::FMaxNum(width),
        FOp::MinLt => VX::FMinLt(width),
        FOp::MaxGt => VX::FMaxGt(width),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum FloatPackOp {
    Lane(VX),
    Select,
}

impl FloatPackOp {
    fn arity(self) -> usize {
        match self { Self::Lane(op) => op.arity(), Self::Select => 3 }
    }

    fn emit(self, dst: VReg, [a, b, c]: [VReg; 3]) -> Inst {
        match self { Self::Lane(op) => Inst::VX(op, dst, a, b), Self::Select => Inst::VSel(dst, a, b, c) }
    }
}

fn float_pack_op(i: &Inst, w: VW, classes: &[Cls]) -> Option<(FloatPackOp, VReg, [VReg; 3])> {
    let double = w == VW::D;
    let (op, dst, a, b) = match *i {
        Inst::FBin(op, wide, d, a, b) if wide == double => (packed_float_op(op, w), d, a, b),
        Inst::FCmp(c, wide, d, a, b) if wide == double => (VX::FCmp(c, w), d, a, b),
        Inst::FUnary(op, wide, d, a) if wide == double => (match op {
            FUn::Abs => VX::FAbs(w),
            FUn::Sqrt => VX::FSqrt(w, NanBits::Host),
            FUn::Neg => VX::FNeg(w),
            _ => return None,
        }, d, a, a),
        Inst::Sel(d, mask, t, e) if classes[d.0 as usize] == if double { Cls::F64 } else { Cls::F32 } =>
            return Some((FloatPackOp::Select, d, [mask, t, e])),
        _ => return None,
    };
    Some((FloatPackOp::Lane(op), dst, [a, b, b]))
}

fn double_constant(v: VReg, insts: &[Inst], defs: &FxHashMap<VReg, usize>) -> Option<u64> {
    match *insts.get(*defs.get(&v)?)? {
        Inst::Fconst(_, bits, true) => Some(bits),
        _ => None,
    }
}

/// Broadcasts one block's packed trees can share (RELAX_OPT=-vecsplat: only `const64`).
#[derive(Default)]
struct SplatCache {
    /// A repeated 32-bit pattern (`VConst`) -> its vector, for the rest of the block.
    vconsts: FxHashMap<u32, VReg>,
    /// A 64-bit constant -> its broadcast, for the rest of the block.
    const64: FxHashMap<u64, VReg>,
    /// A scalar register -> its broadcast, until the scalar is defined again.
    scalars: FxHashMap<VReg, VReg>,
    /// One entry per tree reading a constant vector made in this block (64-bit pattern, vector,
    /// whether a `VConst`): how much a loop with registers to spare gains by computing that
    /// vector once in front of it.
    hoist_candidates: Vec<(u64, VReg, bool)>,
}

type Lanes = (VReg, VReg);
struct DoubleTree {
    // Children precede their parent. Leaves read the original scalar registers.
    nodes: Vec<(Lanes, Option<(FloatPackOp, [usize; 3])>)>,
    cached: FxHashMap<Lanes, usize>,
}

impl DoubleTree {
    fn collect(&mut self, pair: Lanes, insts: &[Inst], defs: &FxHashMap<VReg, usize>, loads: &FxHashMap<VReg, VReg>, classes: &[Cls]) -> Option<usize> {
        let pair = (*loads.get(&pair.0).unwrap_or(&pair.0), *loads.get(&pair.1).unwrap_or(&pair.1));
        if let Some(&idx) = self.cached.get(&pair) {
            return Some(idx);
        }
        // Bound speculative work per seed, including the depth before the first leaf.
        if self.cached.len() == 96 {
            return None;
        }
        self.cached.insert(pair, usize::MAX);
        let op = |v| defs.get(&v).and_then(|&i| float_pack_op(&insts[i], VW::D, classes));
        let node = match (op(pair.0), op(pair.1)) {
            (Some((x, _, a)), Some((y, _, b))) if x == y && pair.0 != pair.1 => {
                let mut children = [0; 3];
                for k in 0..x.arity() {
                    let child = self.collect((a[k], b[k]), insts, defs, loads, classes)?;
                    if x == FloatPackOp::Select && k == 0 &&
                        !matches!(self.nodes[child].1, Some((FloatPackOp::Lane(VX::FCmp(..)), _))) {
                        return None;
                    }
                    children[k] = child;
                }
                if x.arity() == 1 { children[1] = children[0]; }
                Some((x, children))
            }
            _ => None,
        };
        let idx = self.nodes.len();
        self.nodes.push((pair, node));
        self.cached.insert(pair, idx);
        Some(idx)
    }

    /// Every scalar instruction removed belongs exclusively to this pair of trees.
    /// Shared subexpressions within the same pair are computed once; an outside
    /// consumer or a dependence through a scalar leaf keeps the original trees.
    fn profitable(&self, uses: &[u32], defs: &FxHashMap<VReg, usize>, insts: &[Inst]) -> bool {
        let mut removed = FxHashSet::default();
        let mut reads = FxHashMap::<VReg, u32>::default();
        let mut inputs = FxHashSet::default();
        let mut overhead = 4; // two 64-bit extracts and bit casts
        for &((lo, hi), node) in &self.nodes {
            if node.is_some() {
                for v in [lo, hi] {
                    if !removed.insert(v) {
                        return false;
                    }
                    for_uses(&insts[defs[&v]], |r| *reads.entry(r).or_default() += 1);
                }
            } else {
                inputs.extend([lo, hi]);
                let constant = double_constant(lo, insts, defs);
                overhead += if lo == hi || constant.is_some() && constant == double_constant(hi, insts, defs) { 2 } else { 4 };
            }
        }
        let &(roots, _) = self.nodes.last().unwrap();
        let ops = removed.len() / 2;
        ops >= 6
            && ops > overhead
            && removed.is_disjoint(&inputs)
            && removed.iter().all(|&v| v == roots.0 || v == roots.1 || uses[v.0 as usize] == *reads.get(&v).unwrap_or(&0))
    }

    fn emit(&self, f: &mut Func, insts: &[Inst], defs: &FxHashMap<VReg, usize>, constants: &FxHashMap<VReg, u64>, cache: &mut SplatCache, share: bool) -> Vec<Inst> {
        let mut out = Vec::new();
        let mut vectors = Vec::new();
        for &((lo, hi), node) in &self.nodes {
            let v = f.vreg(Cls::V128);
            if let Some((op, children)) = node {
                out.push(op.emit(v, children.map(|i| vectors[i])));
            } else {
                let constant = |v| double_constant(v, insts, defs).or_else(|| constants.get(&v).copied());
                let bits = |f: &mut Func, s, out: &mut Vec<Inst>| {
                    let r = f.vreg(Cls::I);
                    out.push(match constant(s) {
                        Some(n) => Inst::Iconst(r, n as i64),
                        None => Inst::Conv(Conv::FToBits(true), r, s),
                    });
                    r
                };
                let k = constant(lo);
                if lo == hi || (k.is_some() && k == constant(hi)) {
                    if let Some(n) = k.filter(|&n| n as u32 == (n >> 32) as u32) {
                        if share {
                            if let Some(&prior) = cache.vconsts.get(&(n as u32)) {
                                cache.hoist_candidates.push((n, prior, true));
                                vectors.push(prior);
                                continue;
                            }
                            cache.vconsts.insert(n as u32, v);
                            cache.hoist_candidates.push((n, v, true));
                        }
                        out.push(Inst::VConst(v, n as u32));
                    } else {
                        // These broadcasts otherwise materialise a 64-bit literal in an
                        // integer register for every independent tree in the same block.
                        if let Some(n) = k {
                            if let Some(&prior) = cache.const64.get(&n) {
                                if share {
                                    cache.hoist_candidates.push((n, prior, false));
                                }
                                vectors.push(prior);
                                continue;
                            }
                            cache.const64.insert(n, v);
                            if share {
                                cache.hoist_candidates.push((n, v, false));
                            }
                        } else if share {
                            // The same scalar feeds both lanes of several trees (a point's
                            // coordinate in each gradient): one broadcast while it is unchanged.
                            if let Some(&prior) = cache.scalars.get(&lo) {
                                vectors.push(prior);
                                continue;
                            }
                            cache.scalars.insert(lo, v);
                        }
                        let a = bits(f, lo, &mut out);
                        out.push(Inst::VX(VX::Splat(VW::D), v, a, a));
                    }
                } else {
                    let (a, b) = (bits(f, lo, &mut out), bits(f, hi, &mut out));
                    let t = f.vreg(Cls::V128);
                    out.push(Inst::VX(VX::FromLo64, t, a, a));
                    out.push(Inst::VX(VX::Insert(VW::D, 1), v, t, b));
                }
            }
            vectors.push(v);
        }
        let ((lo, hi), _) = *self.nodes.last().unwrap();
        let v = *vectors.last().unwrap();
        for (lane, dst) in [lo, hi].into_iter().enumerate() {
            let bits = f.vreg(Cls::I);
            out.push(Inst::VX(VX::Extract(VW::D, lane as u8), bits, v, v));
            out.push(Inst::Conv(Conv::BitsToF(true), dst, bits));
        }
        out
    }
}

/// Schedule complete tree pairs at the later root, before either scalar result is observed.
fn plan_double_region(
    f: &mut Func,
    region: &[Inst],
    slots: &[Option<(u32, u32)>],
    uses: &[u32],
    start: usize,
    removed_at: &mut [bool],
    insert: &mut FxHashMap<usize, Vec<Inst>>,
    constants: &FxHashMap<VReg, u64>,
    cache: &mut SplatCache,
    // (slot, offset) -> the block's first load of that field still current, when sharing
    block: Option<(&mut FxHashMap<(u32, i32), VReg>, &FxHashMap<VReg, u32>)>,
) {
    let mut defs = FxHashMap::default();
    let mut first_use = FxHashMap::default();
    let mut seeds = Vec::new();
    let mut local_uses = FxHashMap::<VReg, u32>::default();
    // RIR registers are mutable. Within a region we require a single version:
    // no repeated definition and no read of the incoming version before a definition.
    let mut unique = true;
    for (i, inst) in region.iter().enumerate() {
        for_uses(inst, |v| {
            first_use.entry(v).or_insert(i);
            *local_uses.entry(v).or_default() += 1;
        });
        for_defs(inst, |v| unique &= defs.insert(v, i).is_none() && !first_use.contains_key(&v));
        if let Inst::FBin(_, true, _, a, b) = *inst {
            if a != b {
                seeds.push((a, b));
            }
        }
    }
    if !unique {
        return;
    }
    // A common scalar consumer provides a pair; independent live-outs with
    // the same operation (e.g. two returned coordinates) also provide one.
    let mut live_out = FxHashMap::default();
    for inst in region {
        if let Some((op, d, _)) = float_pack_op(inst, VW::D, &f.vregs) {
            if f.vregs[d.0 as usize] != Cls::F64 { continue; }
            if uses[d.0 as usize] > *local_uses.get(&d).unwrap_or(&0) {
                if let Some(prev) = live_out.insert(op, d) {
                    seeds.push((prev, d));
                }
            }
        }
    }
    // Only nontrapping reads of fixed stack fields can enter this store-free region.
    // Two reads of the same field provide one scalar input to every packed tree.
    // A field read in an earlier region of the block is still that value when no store to its
    // slot came between (the caller drops those) and its register has no other definition.
    let share = block.is_some();
    let mut block = block;
    let mut fields = FxHashMap::default();
    let mut loads = FxHashMap::default();
    for inst in region {
        if let Inst::Load(Mem::F64, d, base, off) = *inst {
            if let Some((slot, _)) = slots[base.0 as usize] {
                if let Some((known, _)) = &block {
                    if let Some(&prior) = known.get(&(slot, off)) {
                        if prior != d {
                            loads.insert(d, prior);
                        }
                        continue;
                    }
                }
                let first = *fields.entry((slot, off)).or_insert(d);
                if first != d {
                    loads.insert(d, first);
                } else if let Some((known, block_defs)) = &mut block {
                    if block_defs.get(&d) == Some(&1) {
                        known.insert((slot, off), d);
                    }
                }
            }
        }
    }
    let mut accepted = Vec::new();
    for (lo, hi) in seeds.into_iter().rev() {
        let (Some(&a), Some(&b)) = (defs.get(&lo), defs.get(&hi)) else { continue };
        let at = a.max(b);
        if removed_at[a]
            || removed_at[b]
            || first_use.get(&lo).is_some_and(|&u| u <= at)
            || first_use.get(&hi).is_some_and(|&u| u <= at)
        {
            continue;
        }
        let (Some((x, ..)), Some((y, ..))) = (float_pack_op(&region[a], VW::D, &f.vregs), float_pack_op(&region[b], VW::D, &f.vregs)) else { continue };
        if x != y {
            continue;
        }
        let mut tree = DoubleTree { nodes: Vec::new(), cached: FxHashMap::default() };
        if tree.collect((lo, hi), region, &defs, &loads, &f.vregs).is_none() || !tree.profitable(uses, &defs, region) {
            continue;
        }
        let removed: Vec<_> = tree.nodes.iter().filter(|n| n.1.is_some()).flat_map(|&((l, h), _)| [defs[&l], defs[&h]]).collect();
        if removed.iter().any(|&i| removed_at[i]) {
            continue;
        }
        accepted.push((at, tree));
        for i in removed {
            removed_at[i] = true;
        }
    }
    // Seed priority is independent of emission order. Only an earlier
    // broadcast in program order can supply a later tree.
    accepted.sort_unstable_by_key(|(at, _)| *at);
    for (at, tree) in accepted {
        insert.insert(start + at, tree.emit(f, region, &defs, constants, cache, share));
    }
}

fn pack_double_trees(options: &relax_session::Options, f: &mut Func) -> bool {
    let share = !relax_backend::stats::opt_off(options, "-vecsplat");
    // Avoid allocating any per-register tables for ordinary integer or short FP blocks.
    let candidates: Vec<_> = f
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| b.insts.iter().filter(|i| float_pack_op(i, VW::D, &f.vregs).is_some()).take(12).count() == 12)
        .map(|(i, _)| i)
        .collect();
    if candidates.is_empty() {
        return false;
    }
    let mut uses = vec![0u32; f.vregs.len()];
    let mut slots = vec![None; f.vregs.len()];
    let mut constants = FxHashMap::default();
    let mut seen = vec![false; f.vregs.len()];
    for &v in &f.params {
        seen[v.0 as usize] = true;
    }
    for b in &f.blocks {
        for i in &b.insts {
            for_uses(i, |v| uses[v.0 as usize] += 1);
            for_defs(i, |v| {
                let vi = v.0 as usize;
                if seen[vi] {
                    constants.remove(&v);
                } else if let Inst::Fconst(_, bits, true) = *i {
                    constants.insert(v, bits);
                }
                slots[vi] = match *i {
                    Inst::SlotAddr(_, s) if !seen[vi] => Some((s, f.slots[s as usize].size)),
                    _ => None,
                };
                seen[vi] = true;
            });
        }
        let mut regs = Vec::new();
        relax_backend::regalloc::term_uses(&b.term, &mut regs);
        for v in regs {
            uses[v.0 as usize] += 1;
        }
    }
    let mut changed = false;
    // per constant vector made, the trees reading it
    let mut readers: FxHashMap<VReg, u32> = FxHashMap::default();
    for bi in candidates {
        let old = std::mem::take(&mut f.blocks[bi].insts);
        let mut removed_at = vec![false; old.len()];
        let mut insert = FxHashMap::default();
        // Nothing here outlives the block: registers are mutable across edges.
        let mut cache = SplatCache::default();
        let mut block_fields: FxHashMap<(u32, i32), VReg> = FxHashMap::default();
        let mut block_defs: FxHashMap<VReg, u32> = FxHashMap::default();
        if share {
            for i in &old {
                for_defs(i, |d| *block_defs.entry(d).or_default() += 1);
            }
        }
        // Only fixed, in-bounds reads of known stack slots can occur between trees.
        // No stores (including atomics), FP environment operations, calls or traps.
        let barrier = |i: &Inst, classes: &[Cls]| match *i {
            Inst::Load(Mem::F64, _, base, off) => !slots[base.0 as usize].is_some_and(|(_, size)| off >= 0 && off as u64 + 8 <= size as u64),
            Inst::SlotAddr(..) | Inst::Fconst(_, _, true) => false,
            _ => float_pack_op(i, VW::D, classes).is_none(),
        };
        let mut start = 0;
        while start < old.len() {
            let end = start + old[start..].iter().position(|i| barrier(i, &f.vregs)).unwrap_or(old.len() - start);
            let region = &old[start..end];
            // A scalar defined in this region is read by its trees only after that definition
            // (plan_double_region requires it): a broadcast of its earlier value ends here.
            for i in region {
                for_defs(i, |d| { cache.scalars.remove(&d); });
            }
            if region.len() >= 12 {
                let block = share.then_some((&mut block_fields, &block_defs));
                plan_double_region(f, region, &slots, &uses, start, &mut removed_at[start..end], &mut insert, &constants, &mut cache, block);
            }
            if let Some(stop) = old.get(end) {
                if matches!(*stop, Inst::Call(..)) {
                    cache.vconsts.clear();
                    cache.const64.clear();
                    cache.scalars.clear();
                }
                for_defs(stop, |d| { cache.scalars.remove(&d); });
                // Regions never join across it, but a field read before it is the same value
                // after it unless it may have written that field: an in-bounds store to a
                // stack slot writes that slot only, other effects may write any.
                let slot_of = |base: VReg, off: i32, bytes: u64| slots[base.0 as usize]
                    .filter(|&(_, size)| off >= 0 && off as u64 + bytes <= size as u64).map(|(s, _)| s);
                let written = match *stop {
                    Inst::Store(m, base, off, _) => Some(slot_of(base, off, relax_backend::passes::mem_size(m) as u64)),
                    Inst::VStore(base, off, v) => Some(slot_of(base, off, if f.vregs[v.0 as usize] == Cls::V256 { 32 } else { 16 })),
                    ref other if relax_backend::passes::is_pure(other) => None,
                    _ => Some(None),
                };
                match written {
                    Some(Some(slot)) => block_fields.retain(|&(s, _), _| s != slot),
                    Some(None) => block_fields.clear(),
                    None => {}
                }
            }
            start = end + 1;
        }
        for &(_, v, _) in &cache.hoist_candidates {
            *readers.entry(v).or_default() += 1;
        }
        if insert.is_empty() {
            f.blocks[bi].insts = old;
            continue;
        }
        changed = true;
        let b = &mut f.blocks[bi];
        let mut pos = std::mem::take(&mut b.pos);
        if !pos.is_empty() {
            pos.resize(old.len(), 0);
        }
        for (i, inst) in old.into_iter().enumerate() {
            if let Some(ops) = insert.remove(&i) {
                if !pos.is_empty() {
                    b.pos.resize(b.pos.len() + ops.len(), pos[i]);
                }
                b.insts.extend(ops);
            }
            if !removed_at[i] {
                b.insts.push(inst);
                if !pos.is_empty() {
                    b.pos.push(pos[i]);
                }
            }
        }
    }
    if changed && share {
        hoist_constant_splats(options, f, &readers);
    }
    changed
}

/// Constant vectors made inside an innermost loop (a `VConst`, or a 64-bit literal and its
/// broadcast) are computed once in front of it instead of every iteration, but only while the
/// loop leaves float registers free: each one holds a register across the whole loop, and in a
/// loop that already fills them it costs a spill per iteration (measured: more than the
/// broadcast it saves). The loop needs a single block entering it that ends in a plain jump;
/// the patterns with the most readers go first (`readers`: the packed trees per vector made
/// here; other vectors count once), at most four. A constant has no inputs and its register no
/// other definition, so its place in front of the loop reaches every reader.
fn hoist_constant_splats(options: &relax_session::Options, f: &mut Func, readers: &FxHashMap<VReg, u32>) {
    let recipe = |i: &Inst| matches!(i, Inst::VConst(..) | Inst::VX(VX::Splat(VW::D), ..));
    if !f.blocks.iter().any(|b| b.insts.iter().any(recipe)) {
        return;
    }
    // float registers a loop may name before one more is likely a spill, and the most to add
    let (room, most) = if options.target.starts_with("aarch64-") {
        (16usize, 4usize)
    } else if options.cpu.avx512 {
        (14, 4)
    } else {
        (8, 4)
    };
    let (preds, loops) = relax_backend::passes::natural_loops(f);
    let has_positions = f.blocks.iter().any(|b| !b.pos.is_empty());
    // definitions and reads per register, on the first loop that can take a vector
    let mut counts: Option<(Vec<u32>, Vec<u32>)> = None;
    for (h, body) in &loops {
        let inside = |b: usize| body.get(b).copied().unwrap_or(false);
        if *h == 0 || loops.iter().any(|(other, _)| other != h && inside(*other as usize)) {
            continue;
        }
        let members: Vec<usize> = (0..f.blocks.len()).filter(|&b| inside(b)).collect();
        if !members.iter().any(|&b| f.blocks[b].insts.iter().any(recipe))
            || members.iter().any(|&b| f.blocks[b].insts.iter().any(|i| matches!(i, Inst::Call(..)))) {
            continue;
        }
        let mut entries = preds[*h as usize].iter().copied().filter(|&p| !inside(p as usize));
        let (Some(pre), None) = (entries.next(), entries.next()) else { continue };
        if !matches!(f.blocks[pre as usize].term, Term::Jump(t) if t == *h) {
            continue;
        }
        let mut floats = FxHashSet::default();
        for &b in &members {
            for i in &f.blocks[b].insts {
                let mut note = |v: VReg| if matches!(f.vregs[v.0 as usize], Cls::F32 | Cls::F64 | Cls::V128 | Cls::V256) { floats.insert(v); };
                for_defs(i, &mut note);
                for_uses(i, &mut note);
            }
        }
        let budget = room.saturating_sub(floats.len()).min(most);
        if budget == 0 {
            continue;
        }
        let (ndef, nuse) = counts.get_or_insert_with(|| {
            let (mut ndef, mut nuse) = (vec![0u32; f.vregs.len()], vec![0u32; f.vregs.len()]);
            for p in &f.params {
                ndef[p.0 as usize] += 1;
            }
            let mut regs = Vec::new();
            for b in &f.blocks {
                for i in &b.insts {
                    for_defs(i, |d| ndef[d.0 as usize] += 1);
                    for_uses(i, |u| nuse[u.0 as usize] += 1);
                }
                // (a register a terminator reads stays where it is)
                regs.clear();
                relax_backend::regalloc::term_uses(&b.term, &mut regs);
                for v in &regs {
                    ndef[v.0 as usize] += 1;
                }
            }
            (ndef, nuse)
        });
        // per 64-bit pattern: its vectors in program order (block, vector), and their readers
        let mut groups: Vec<(u64, Vec<(usize, VReg)>, u32)> = Vec::new();
        for &b in &members {
            let insts = &f.blocks[b].insts;
            for (k, i) in insts.iter().enumerate() {
                let (bits, v) = match *i {
                    Inst::VConst(v, n) => (u64::from(n) << 32 | u64::from(n), v),
                    Inst::VX(VX::Splat(VW::D), v, r, r2) if r == r2 && k > 0 && ndef[r.0 as usize] == 1 && nuse[r.0 as usize] == 1 => match insts[k - 1] {
                        Inst::Iconst(d, n) if d == r => (n as u64, v),
                        _ => continue,
                    },
                    _ => continue,
                };
                if ndef[v.0 as usize] != 1 {
                    continue;
                }
                let weight = readers.get(&v).copied().unwrap_or(1);
                match groups.iter_mut().find(|g| g.0 == bits) {
                    Some(g) => { g.1.push((b, v)); g.2 += weight; }
                    None => groups.push((bits, vec![(b, v)], weight)),
                }
            }
        }
        // most readers first; then a 64-bit literal (two instructions) before a `VConst`
        let mut order: Vec<usize> = (0..groups.len()).collect();
        order.sort_by_key(|&g| (std::cmp::Reverse(groups[g].2), groups[g].0 as u32 == (groups[g].0 >> 32) as u32, g));
        for &g in order.iter().take(budget) {
            let keep = groups[g].1[0].1;
            for (n, &(b, v)) in groups[g].1.iter().enumerate() {
                let block = &mut f.blocks[b];
                let Some(at) = block.insts.iter().position(|i| matches!(*i, Inst::VConst(d, _) | Inst::VX(VX::Splat(VW::D), d, ..) if d == v)) else { continue };
                let from = if matches!(block.insts[at], Inst::VConst(..)) { at } else { at - 1 };
                let made: Vec<Inst> = block.insts.drain(from..=at).collect();
                let positions = (block.pos.len() > at).then(|| block.pos.drain(from..=at).collect::<Vec<_>>());
                if n == 0 {
                    let front = &mut f.blocks[pre as usize];
                    if has_positions && front.pos.len() == front.insts.len() {
                        if let Some(positions) = positions { front.pos.extend(positions); }
                        else { front.pos.resize(front.insts.len() + made.len(), front.term_pos); }
                    }
                    front.insts.extend(made);
                } else {
                    for block in &mut f.blocks {
                        for i in &mut block.insts {
                            i.vregs_mut(|x| if *x == v { *x = keep; });
                        }
                    }
                }
            }
        }
    }
}

/// A pack ends at adjacent field stores. Keep every input read at its original
/// memory position; a later load can therefore observe an earlier packed store.
enum FieldNode {
    Input,
    Previous(VReg),
    Load(usize, VReg, i32),
    Op(FloatPackOp, [usize; 3]),
}

struct FieldTree<'a> {
    insts: &'a [Inst],
    classes: &'a [Cls],
    defs: &'a FxHashMap<VReg, usize>,
    previous: &'a FxHashMap<VReg, (VReg, usize, usize)>,
    nodes: Vec<(Vec<VReg>, FieldNode)>,
    indices: FxHashMap<Vec<VReg>, usize>,
    width: VW,
}

impl FieldTree<'_> {
    fn collect(&mut self, regs: Vec<VReg>, before: usize) -> Option<usize> {
        // A read of an incoming value followed by a definition, or multiple
        // definitions in this region, cannot be delayed to the store.
        if regs.iter().any(|r| self.defs.get(r).is_some_and(|&i| i >= before)) {
            return None;
        }
        if let Some(&id) = self.indices.get(&regs) { return Some(id); }
        // As for DoubleTree, bound speculative descent per seed. The scalar
        // code remains available for expressions beyond the search budget.
        if self.indices.len() >= 96 { return None; }
        self.indices.insert(regs.clone(), usize::MAX);
        let at = |r: &VReg| self.defs.get(r).copied();
        let def = |r: &VReg| at(r).and_then(|i| self.insts.get(i));
        let mem = if self.width == VW::D { Mem::F64 } else { Mem::F32 };
        let n = regs.len();
        let old = self.previous.get(&regs[0]).map(|x| x.0);
        let node = if old.is_some_and(|v| regs.iter().enumerate().all(|(lane, r)|
            self.previous.get(r) == Some(&(v, lane, n)))) {
            FieldNode::Previous(old.unwrap())
        } else if let Some(&Inst::Load(m, _, base, off)) = def(&regs[0]) {
            let first = at(&regs[0])?;
            if m == mem && regs.iter().enumerate().all(|(lane, r)| at(r) == Some(first + lane) &&
                matches!(self.insts[first + lane], Inst::Load(kind, _, b, o) if kind == m && b == base &&
                    i64::from(o) == i64::from(off) + lane as i64 * i64::from(self.width.bits()/8))) {
                FieldNode::Load(first, base, off)
            } else { FieldNode::Input }
        } else if regs.iter().all(|r| *r == regs[0]) {
            FieldNode::Input
        } else {
            let ops: Option<Vec<_>> = regs.iter().map(|r| float_pack_op(def(r)?, self.width, self.classes)).collect();
            if let Some(ops) = ops.filter(|ops| ops.iter().all(|o| o.0 == ops[0].0)) {
                let op = ops[0].0;
                let mut children = [0; 3];
                for (j, child) in children[..op.arity()].iter_mut().enumerate() {
                    let args: Vec<_> = ops.iter().map(|o| o.2[j]).collect();
                    // Each lane reads its own operand version at its own definition.
                    if args.iter().zip(&regs).any(|(a, r)| at(a).is_some_and(|i| i >= at(r).unwrap())) { return None; }
                    *child = self.collect(args, before)?;
                    if op == FloatPackOp::Select && j == 0 &&
                        !matches!(self.nodes[*child].1, FieldNode::Op(FloatPackOp::Lane(VX::FCmp(..)), _)) { return None; }
                }
                if op.arity() == 1 { children[1] = children[0]; }
                FieldNode::Op(op, children)
            } else { FieldNode::Input }
        };
        let id = self.nodes.len();
        self.indices.insert(regs.clone(), id);
        self.nodes.push((regs, node));
        Some(id)
    }

    fn profitable(&self) -> bool {
        let Some((roots, FieldNode::Op(..))) = self.nodes.last() else { return false };
        let half = self.width == VW::S && roots.len() == 2;
        let mut savings = 0;
        // A half-width store crosses from SIMD to integer registers. Each
        // eight-byte load crosses back. Count both, plus the construction of
        // nonuniform inputs, before replacing paired scalar loads and stores.
        let mut cost = usize::from(half);
        let mut memory_input = false;
        for (regs, node) in &self.nodes {
            match node {
                FieldNode::Op(..) => savings += regs.len() - 1,
                FieldNode::Load(..) => { memory_input = true; cost += usize::from(half); }
                FieldNode::Previous(_) => memory_input = true,
                FieldNode::Input if regs.iter().any(|r| r != &regs[0]) => cost += regs.len() + usize::from(half),
                FieldNode::Input => cost += 1,
            }
        }
        memory_input && savings >= cost
    }

}

fn emit_field_tree(nodes: &[(Vec<VReg>, FieldNode)], width: VW, f: &mut Func, edits: &mut [Option<Vec<Inst>>], at: usize, base: VReg, off: i32) -> VReg {
    let mut tail = Vec::new();
    let mut values = Vec::new();
    for (regs, node) in nodes {
        if let FieldNode::Previous(v) = node {
            values.push(*v);
            continue;
        }
        let v = f.vreg(Cls::V128);
        let half = regs.len() == 2 && width == VW::S;
        match *node {
            FieldNode::Load(first, b, o) => {
                let mut read = Vec::new();
                if half {
                    let bits = f.vreg(Cls::I);
                    read.push(Inst::Load(Mem::Int(8, false), bits, b, o));
                    read.push(Inst::VX(VX::Splat(VW::D), v, bits, bits));
                } else { read.push(Inst::VLoad(v, b, o)); }
                // Restore scalar values for any use outside the pack. DCE
                // removes the extracts whose only uses belonged to the tree.
                extract_fields(f, width, regs, v, &mut read);
                edits[first] = Some(read);
                for i in 1..regs.len() { edits[first + i] = Some(Vec::new()); }
            }
            FieldNode::Op(op, args) => tail.push(op.emit(v, args.map(|i| values[i]))),
            FieldNode::Input => {
                if regs.iter().all(|r| *r == regs[0]) {
                    pack_scalars(f, v, &regs[..1], width == VW::D, &mut tail);
                } else {
                    pack_scalars(f, v, regs, width == VW::D, &mut tail);
                    // Repeat the active lanes, including for divides and comparisons.
                    if half { tail.push(Inst::VX(VX::ShufS(0x44), v, v, v)); }
                }
            }
            FieldNode::Previous(_) => unreachable!(),
        }
        values.push(v);
    }
    let (roots, _) = nodes.last().unwrap();
    let v = *values.last().unwrap();
    extract_fields(f, width, roots, v, &mut tail);
    if roots.len() == 2 && width == VW::S {
        let bits = f.vreg(Cls::I);
        tail.push(Inst::VX(VX::Extract(VW::D, 0), bits, v, v));
        tail.push(Inst::Store(Mem::Int(8, false), base, off, bits));
    } else { tail.push(Inst::VStore(base, off, v)); }
    edits[at] = Some(tail);
    v
}

fn extract_fields(f: &mut Func, width: VW, regs: &[VReg], vector: VReg, out: &mut Vec<Inst>) {
    for (i, &r) in regs.iter().enumerate() {
        if width == VW::D {
            let bits = f.vreg(Cls::I);
            out.push(Inst::VX(VX::Extract(width, i as u8), bits, vector, vector));
            out.push(Inst::Conv(Conv::BitsToF(true), r, bits));
        } else { out.push(Inst::VExtract(r, vector, i as u8)); }
    }
}

fn pack_field_stores(f: &mut Func) -> bool {
    let mut changed = false;
    for bi in 0..f.blocks.len() {
        let block = &f.blocks[bi];
        if !block.insts.iter().any(|i| matches!(i, Inst::FBin(..) | Inst::Sel(..) | Inst::FUnary(..))) ||
            block.insts.iter().filter(|i| matches!(i, Inst::Store(Mem::F32 | Mem::F64, ..))).take(2).count() < 2 { continue; }
        let old = std::mem::take(&mut f.blocks[bi].insts);
        let mut edits = vec![None; old.len()];
        let mut previous = FxHashMap::default();
        let mut defs = FxHashMap::default();
        let mut at = 0;
        while at < old.len() {
            if let Inst::Store(m @ (Mem::F32 | Mem::F64), base, off, r) = old[at] {
                let width = if m == Mem::F32 { VW::S } else { VW::D };
                let bytes = (width.bits() / 8) as i64;
                let mut stores = vec![at];
                let mut regs = vec![r];
                let mut end = at + 1;
                // Store forwarding can place a copy of the value between fields.
                // Only cross copies that leave the base and every field value intact.
                let mut copied = Vec::new();
                while end < old.len() && regs.len() < 16 / bytes as usize {
                    match old[end] {
                        Inst::Mov(d, _) if d != base && !regs.contains(&d) => copied.push(d),
                        Inst::Store(kind, b, o, s) if m == kind && b == base && !copied.contains(&s) &&
                            i64::from(o) == i64::from(off) + regs.len() as i64 * bytes => {
                            stores.push(end);
                            regs.push(s);
                        }
                        _ => break,
                    }
                    end += 1;
                }
                if regs.len() == 3 { regs.pop(); stores.pop(); }
                let last = *stores.last().unwrap();
                if regs.len() > 1 {
                    let mut tree = FieldTree { insts: &old, classes: &f.vregs, defs: &defs, previous: &previous,
                        nodes: Vec::new(), indices: FxHashMap::default(), width };
                    if tree.collect(regs.clone(), at).is_some() && tree.profitable() {
                        // Different nodes may share a scalar load but must not replace the
                        // same memory instruction twice with overlapping packed reads.
                        let mut reads = FxHashSet::default();
                        if tree.nodes.iter().all(|(lanes, n)| match n {
                            FieldNode::Load(i, ..) => (*i..*i + lanes.len()).all(|j| reads.insert(j)),
                            _ => true,
                        }) {
                            let nodes = tree.nodes;
                            let v = emit_field_tree(&nodes, width, f, &mut edits, at, base, off);
                            for (lane, &s) in regs.iter().enumerate() { previous.insert(s, (v, lane, regs.len())); }
                            for &i in &stores[1..] { edits[i] = Some(Vec::new()); }
                        }
                    }
                }
                for i in &old[at + 1..=last] {
                    if let Inst::Mov(d, s) = *i {
                        previous.remove(&d);
                        if let Some(&v) = previous.get(&s) { previous.insert(d, v); }
                    }
                }
                defs.clear();
                at = last + 1;
                continue;
            }
            let inst = &old[at];
            if !matches!(inst, Inst::Load(..) | Inst::SlotAddr(..) | Inst::Iconst(..) | Inst::Fconst(..) |
                Inst::IBin(..) | Inst::IBinI(..) | Inst::Mov(..) | Inst::FBin(..) | Inst::FUnary(..) |
                Inst::FCmp(..) | Inst::Sel(..) | Inst::Conv(..)) {
                defs.clear();
                previous.clear();
            }
            for_defs(inst, |v| {
                previous.remove(&v);
                defs.entry(v).and_modify(|i| *i = usize::MAX).or_insert(at);
            });
            if let Inst::Mov(d, s) = *inst {
                if let Some(&v) = previous.get(&s) { previous.insert(d, v); }
            }
            at += 1;
        }
        if edits.iter().all(Option::is_none) { f.blocks[bi].insts = old; continue; }
        changed = true;
        let block = &mut f.blocks[bi];
        let pos = std::mem::take(&mut block.pos);
        for (i, (inst, edit)) in old.into_iter().zip(edits).enumerate() {
            if let Some(replacement) = edit { block.insts.extend(replacement); }
            else { block.insts.push(inst); }
            if !pos.is_empty() { block.pos.resize(block.insts.len(), pos[i]); }
        }
    }
    if changed {
        relax_backend::passes::live_dce(f);
        relax_backend::passes::dce(f);
    }
    changed
}

/// Record the failed check without changing the planner's result.
macro_rules! refuse {
    ($reason:expr) => {{
        relax_backend::remark::loop_refuse($reason);
        return None;
    }};
}

/// Static names for unsupported memory element kinds (signed bytes need extension).
fn element_reason(m: Mem) -> &'static str {
    match m {
        Mem::F64 => "elem-f64",
        Mem::Int(8, _) => "elem-i64",
        Mem::Int(2, _) => "elem-i16",
        Mem::Int(1, true) => "elem-i8",
        Mem::Int(_, _) => "elem-int-width",
        Mem::F32 => "elem-f32",
    }
}

fn float_op_reason(op: FOp) -> &'static str {
    match op {
        FOp::Add => "op-fadd",
        FOp::Sub => "op-fsub",
        FOp::Mul => "op-fmul",
        FOp::Div => "op-fdiv",
        FOp::Min => "op-fminnum",
        FOp::Max => "op-fmaxnum",
        FOp::MinLt => "op-fminlt",
        FOp::MaxGt => "op-fmaxgt",
    }
}

fn float_unary_reason(op: FUn) -> &'static str {
    match op {
        FUn::Neg => "op-fneg",
        FUn::Abs => "op-fabs",
        FUn::Sqrt => "op-fsqrt",
        FUn::Floor => "op-ffloor",
        FUn::Ceil => "op-fceil",
        FUn::Trunc => "op-ftrunc",
        FUn::RoundEven => "op-fround-even",
        FUn::RoundAway => "op-fround-away",
    }
}

/// Only called after the symbolic reader has rejected an instruction; it accepts nothing new.
fn instruction_reason(i: &Inst, stored: bool) -> &'static str {
    match i {
        Inst::Load(..) if stored => "load-after-store",
        Inst::Store(..) if stored => "second-store",
        _ if stored => "store-not-last",
        Inst::FBin(op, ..) => float_op_reason(*op),
        Inst::FUnary(op, ..) => float_unary_reason(*op),
        Inst::IBin(op, ..) | Inst::IBinI(op, ..) => match op {
            IOp::Add => "op-iadd",
            IOp::Sub => "op-isub",
            IOp::Mul => "op-imul",
            IOp::And => "op-iand",
            IOp::Or => "op-ior",
            IOp::Xor => "op-ixor",
            IOp::Shl => "op-ishl",
            IOp::Shr => "op-ishr",
            IOp::Div => "op-idiv",
            IOp::Rem => "op-irem",
            IOp::MulHi => "op-imulhi",
            IOp::Rotl => "op-irotl",
            IOp::Bzhi => "op-ibzhi",
            IOp::Crc32B => "op-icrc32b",
            IOp::Crc32H => "op-icrc32h",
            IOp::Crc32W => "op-icrc32w",
            IOp::Crc32X => "op-icrc32x",
            IOp::Crc32CB => "op-icrc32cb",
            IOp::Crc32CH => "op-icrc32ch",
            IOp::Crc32CW => "op-icrc32cw",
            IOp::Crc32CX => "op-icrc32cx",
        },
        Inst::IBit(op, ..) => match op {
            BitOp::Popcnt => "op-popcnt",
            BitOp::Clz => "op-clz",
            BitOp::Ctz => "op-ctz",
            BitOp::Bswap => "op-bswap",
            BitOp::Rev => "op-bitrev",
        },
        Inst::Coverage { .. } => "op-coverage",
        Inst::StorageDead(..) => "op-storage-dead",
        Inst::Iconst(..) => "op-iconst",
        Inst::Fconst(..) => "op-fconst",
        Inst::Mov(..) => "op-mov",
        Inst::INeg(..) => "op-ineg",
        Inst::INot(..) => "op-inot",
        Inst::ICmp(..) => "op-icmp",
        Inst::ICmpI(..) => "op-icmp",
        Inst::FCmp(..) => "op-fcmp",
        Inst::Conv(..) => "op-conv",
        Inst::Load(..) => "op-load",
        Inst::Store(..) => "op-store",
        Inst::LoadX(..) => "op-load-indexed",
        Inst::StoreX(..) => "op-store-indexed",
        Inst::SlotAddr(..) => "op-slot-addr",
        Inst::Addr(..) => "op-addr",
        Inst::FnAddr(..) => "op-fn-addr",
        Inst::Call(..) => "op-call",
        Inst::Copy(..) => "op-copy",
        Inst::Sel(..) => "op-select",
        Inst::SelCmp(..) => "op-select-cmp",
        Inst::FMulAdd(..) => "op-fmuladd",
        Inst::AtomicLoad(..) => "op-atomic-load",
        Inst::AtomicStore(..) => "op-atomic-store",
        Inst::AtomicRmw(..) => "op-atomic-rmw",
        Inst::AtomicCas(..) => "op-atomic-cas",
        Inst::Fence(..) => "op-fence",
        Inst::FpEnv(..) => "op-fp-env",
        Inst::Cpuid(..) => "op-cpuid",
        Inst::Xgetbv(..) => "op-xgetbv",
        Inst::TlsAddr(..) => "op-tls-addr",
        Inst::TlsStatic(..) => "op-tls-static",
        Inst::VSel(..) => "op-vselect",
        Inst::VFma(..) => "op-vfma",
        Inst::VSplat(..) => "op-vsplat",
        Inst::VConst(..) => "op-vconst",
        Inst::VExtract(..) => "op-vextract",
        Inst::VInsert(..) => "op-vinsert",
        Inst::VLoad(..) => "op-vload",
        Inst::VStore(..) => "op-vstore",
        Inst::VLoadX(..) => "op-vload-indexed",
        Inst::VStoreX(..) => "op-vstore-indexed",
        Inst::VAny(..) => "op-vany",
        Inst::VGather(..) => "op-vgather",
        Inst::VTbl(..) => "op-vtbl",
        Inst::VShuffle(..) => "op-vshuffle",
        Inst::VX(..) => "op-vx",
        Inst::VX3(..) => "op-vx3",
    }
}

/// What a value of a stream loop is, per vreg, while the body is read symbolically.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Sv {
    /// not a stream-loop value
    No,
    /// `root + off`: the entry value of a loop input plus a constant (pointers and counters)
    Addr(VReg, i64),
    /// Integer or single-precision constant bits. The element width selects the low lanes.
    K(u64),
    Double(u64),
    /// The active counter plus an invariant row index, before byte scaling.
    Row(VReg, VReg, i64),
    RowScaled(VReg, VReg, i64, u8),
    /// `(root + off) << shift`: a counter scaled to bytes
    Scaled(VReg, i64, u8),
    /// the address `base + ((counter + off) << shift)` of an indexed stream: (base, counter, off bytes, shift)
    Ptr(VReg, VReg, i64, u8),
    /// the vector value computed by operation `k` of the widened body
    Lane(usize),
}

/// The element type of a stream loop: what its loads and stores move and its operations compute.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Lane {
    /// u8, wrapping integer operations
    Byte,
    /// f32
    F32,
    /// 32-bit integers (wrapping operations)
    I32,
    F64,
    I64,
}

impl Lane {
    fn of(m: Mem) -> Option<Self> {
        Some(match m {
            Mem::Int(1, false) => Lane::Byte, Mem::Int(4, _) => Lane::I32, Mem::F32 => Lane::F32,
            Mem::Int(8, _) => Lane::I64, Mem::F64 => Lane::F64, _ => return None,
        })
    }

    fn bytes(self) -> i64 {
        match self { Lane::Byte => 1, Lane::I32 | Lane::F32 => 4, Lane::I64 | Lane::F64 => 8 }
    }
}

/// Where a stream loop's memory access goes: the current element of a pointer that walks one element
/// per iteration (`iv` None), or an element of the array at `root` indexed by the counter `iv`;
/// `disp` bytes further on.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Stream {
    root: VReg,
    iv: Option<VReg>,
    sh: u8,
    disp: i64,
}

/// A loop bound: a loop-invariant register or a constant.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Bound {
    Reg(VReg),
    Imm(i64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reduction { Add, Sub, Min, Max, Integer(IOp, IntTy) }

impl Reduction {
    fn vector(self, width: VW, arm: bool) -> VX {
        match self {
            Self::Add => VX::FAdd(width, NanBits::Host),
            Self::Sub => VX::FSub(width, NanBits::Host),
            Self::Min if arm => VX::FMinNum(width),
            Self::Max if arm => VX::FMaxNum(width),
            Self::Min => VX::FMinLt(width),
            Self::Max => VX::FMaxGt(width),
            Self::Integer(IOp::Add, _) => VX::Add(width),
            Self::Integer(IOp::Sub, _) => VX::Sub(width),
            Self::Integer(IOp::Xor, _) => VX::Xor,
            Self::Integer(IOp::Or, _) => VX::Or,
            Self::Integer(IOp::And, _) => VX::And,
            Self::Integer(..) => unreachable!(),
        }
    }

    fn horizontal(self) -> FOp {
        match self { Self::Add | Self::Sub => FOp::Add, Self::Min => FOp::MinLt, Self::Max => FOp::MaxGt, Self::Integer(..) => unreachable!() }
    }

    fn identity_bits(self) -> u32 {
        if matches!(self, Self::Integer(IOp::And, _)) { u32::MAX } else { 0 }
    }

    fn combine(self) -> Self {
        match self {
            Self::Sub => Self::Add,
            Self::Integer(IOp::Sub, ty) => Self::Integer(IOp::Add, ty),
            other => other,
        }
    }

    fn scalar_combine(self, double: bool, dst: VReg, a: VReg, b: VReg) -> Inst {
        match self.combine() {
            Self::Integer(op, ty) => Inst::IBin(op, ty, dst, a, b),
            op => Inst::FBin(op.horizontal(), double, dst, a, b),
        }
    }

    fn extremum(self) -> bool { matches!(self, Self::Min | Self::Max) }
}

/// One operation of a widened body.
#[derive(Clone, Copy)]
enum WOp {
    /// a vector load of a stream
    Load(Stream),
    SumInput,
    SumUpdate(usize, usize), // accumulator, expression
    Fma(bool, bool, usize, usize, usize),
    SumFma(usize, bool, usize, usize),
    Bin(VX, usize, usize),
    Int(VX, usize, usize),
    Un(VX, usize),
    /// a loop-invariant scalar (the root vreg) in every lane
    Splat(VReg),
    /// a 32-bit constant in every lane
    Const(u32),
    Double(u64),
    /// Per-lane conversion of the integer counter, including its scalar offset.
    Index(VReg, i64, IntTy),
    /// lanes of the mask (first) picking the second's lane, else the third's
    Sel(usize, usize, usize),
    /// the lanes of a computed vector read as another kind (a float's bits)
    Same(usize, Wt),
}

/// What the lanes of a widened value hold.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Wt {
    /// floats
    F,
    /// 32-bit integers (also a float's bits)
    I,
    /// compare results: all ones (true) or zero per lane
    M,
    /// a constant, as either number kind
    Any,
}

/// The lane kind of widened value `k` of a loop of `kind` elements.
fn wtype(wops: &[WOp], vregs: &[Cls], kind: Lane, k: usize) -> Wt {
    match wops[k] {
        WOp::Index(..) | WOp::Fma(..) | WOp::SumFma(..) | WOp::Double(_) | WOp::SumInput | WOp::SumUpdate(..) => Wt::F,
        WOp::Load(_) => if matches!(kind, Lane::F32 | Lane::F64) { Wt::F } else { Wt::I },
        WOp::Bin(VX::FCmp(..), ..) => Wt::M,
        WOp::Bin(..) => Wt::F,
        WOp::Int(VX::ICmp(..), ..) => Wt::M,
        WOp::Int(VX::And | VX::Or | VX::Xor, a, b) => match wtype(wops, vregs, kind, a) {
            Wt::Any => wtype(wops, vregs, kind, b),
            t => t,
        },
        WOp::Int(..) => Wt::I,
        WOp::Un(VX::FNeg(_) | VX::FAbs(_) | VX::FSqrt(..), _) => Wt::F,
        WOp::Un(..) => Wt::I,
        WOp::Splat(r) => if matches!(vregs[r.0 as usize], Cls::F32 | Cls::F64) { Wt::F } else { Wt::I },
        WOp::Const(_) => Wt::Any,
        WOp::Sel(_, a, b) => match wtype(wops, vregs, kind, a) {
            Wt::Any => wtype(wops, vregs, kind, b),
            t => t,
        },
        WOp::Same(_, t) => t,
    }
}

/// Widen straight-line element maps over pointer/count/index streams: a loop whose iteration loads
/// elements (u8, f32 or 32-bit integers) at the current position of one or more streams (a pointer
/// stepping one element per iteration, or `base[i + c]` of a counter `i` stepping by one),
/// computes on them with lane-wise operations and loop-invariant scalars, and stores one result
/// element at the current position of a stream. Streams advance by one element per iteration; the
/// loop's exits are guards on a down-counting length (`n != 0`), a pointer or counter reaching an end
/// (`p == end`), a counter below a bound (`i < n`) or a pointer being null (an iterator's niche test). The scalar loop remains the tail
/// and fallback, including its exact short-circuit exhaustion behavior. A vector iteration (one
/// 16-byte vector per stream; with AVX2 two side by side, which pair256 makes one 256-bit
/// vector, then one more when a vector's elements are left) is admitted only when every scalar
/// guard succeeds for all of its elements (the back edge's own test of its last element
/// excepted: made after the vector loop, on into the scalar loop or out of the loop); runtime
/// distance checks exclude dependencies within an iteration (equal pointers are OK), but for a
/// stack slot whose address goes nowhere else, which no other pointer reaches. A float loop's
/// lanes also compare, blend, and read a float's bits; a body that branches only to pick values
/// is widened as a copy with those branches folded into selects.
pub(crate) fn vectorize_stream_maps(options: &relax_session::Options, f: &mut Func) -> bool {
    let mut changed = stream_maps(options, f, None);
    if options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-") {
        changed |= pack_field_stores(f);
        if !relax_backend::stats::opt_off(options, "-f64slp") {
            changed |= pack_double_trees(options, f);
        }
    }
    changed
}

/// The stream-map vectoriser over every loop of `f`, or (`only`) over the loop at that head alone:
/// a copy whose value branches were folded, tried without a remark of its own (its checks and
/// verdict go to the remark of the loop it came from).
fn stream_maps(options: &relax_session::Options, f: &mut Func, only: Option<u32>) -> bool {
    let fast_sums = crate::opt::simd_fast(f) && (options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-"));
    let native = options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-");
    if !fast_sums && !f.blocks.iter().any(|b| b.insts.iter().any(|i|
        matches!(i, Inst::Store(Mem::Int(1, false) | Mem::Int(4, _) | Mem::F32 | Mem::F64, ..))
        || native && matches!(i, Inst::Load(Mem::Int(4 | 8, _), ..)))) {
        return false;
    }
    let reach = relax_backend::regalloc::reachable(f);
    let mut preds = vec![Vec::new(); f.blocks.len()];
    for (bi, b) in f.blocks.iter().enumerate() {
        if reach[bi] {
            for s in b.term.succs() {
                preds[s as usize].push(bi as u32);
            }
        }
    }
    let loops = relax_backend::regalloc::natural_loops(f, &reach, &preds, false);
    let mut changed = false;
    let mut transformed = vec![false; f.blocks.len()];
    let mut reads = None;
    for (head, members) in loops {
        if only.is_some_and(|h| h != head) { continue; }
        if members.iter().zip(&transformed).any(|(a, b)| *a && *b) { continue; }
        // makepad inspect remarks: the last check passed (stages 1..4) or vectorised
        if only.is_none() {
            relax_backend::remark::loop_try("stream-map", head_pos(f, head as usize));
        }
        let mut nonlinear = false;
        let Some(mut p) = plan(options, f, fast_sums, head, &members, &preds, &mut nonlinear) else {
            // a body that branches only to pick values (`if c { a } else { b }` of arithmetic):
            // every lane computes both arms anyway, so fold the member blocks in place and
            // restore them if the folded loop cannot be widened
            if nonlinear && only.is_none() && value_branch_loop(f, head, &members, fast_sums) {
                let nv = f.vregs.len();
                let nb = f.blocks.len();
                let saved: Vec<_> = members.iter().enumerate().filter(|(_, m)| **m).map(|(b, _)| (b, f.blocks[b].clone())).collect();
                if fold_value_branches(f, head, &members) && stream_maps(options, f, Some(head)) {
                    transformed.resize(f.blocks.len(), false);
                    for (done, member) in transformed.iter_mut().zip(&members) { *done |= *member; }
                    reads = None;
                    changed = true;
                } else {
                    // Folding only appends vregs and edits member blocks; a failed recursive
                    // attempt emits nothing and changes no other Func fields (including halves).
                    f.vregs.truncate(nv);
                    f.blocks.truncate(nb);
                    for (b, block) in saved { f.blocks[b] = block; }
                }
            }
            // plan (including a folded retry) recorded the failed check with loop_refuse.
            continue;
        };
        let shape = cost(options, &p);
        let Some(checks) = legal(f, &mut p, shape.span, &reach, &preds, &mut reads) else {
            // legal recorded its failed check with loop_refuse.
            continue;
        };
        emit(options, f, p, checks, shape);
        for (done, member) in transformed.iter_mut().zip(&members) { *done |= *member; }
        reads = None;
        changed = true;
    }
    changed
}

/// The symbolic body and recurrences of one candidate, shared by all four phases.
struct Plan<'a> {
    head: u32,
    nv: usize,
    chain: Vec<u32>,
    members: &'a [bool],
    roots: Vec<VReg>,
    slots: Vec<(VReg, u32)>,
    defined: Vec<bool>,
    inputs: Vec<bool>,
    definitions: Vec<u32>,
    sv: Vec<Sv>,
    kind: Lane,
    loads: Vec<(Stream, usize)>,
    store: Option<(Stream, usize)>,
    sums: Vec<(VReg, Reduction)>,
    ordered_bounds: Vec<(VReg, VReg)>,
    invariant_guards: Vec<(VReg, bool)>,
    indexed_nonnull: Vec<Stream>,
    row: Option<VReg>,
    wops: Vec<WOp>,
    zero_guards: Vec<(VReg, i64)>,
    end_guards: Vec<(VReg, i64, VReg, i64)>,
    lt_guards: Vec<(VReg, i64, Bound, bool)>,
    before_last: (usize, usize, usize),
    last: u32,
    sz: i64,
    counts: Vec<VReg>,
    walkers: Vec<VReg>,
    ivs: Vec<VReg>,
}

/// The tail permitted by the static dependence and live-out checks.
struct Checks {
    tail: bool,
}

/// Vector width, elements per vector and element-to-byte shift for emission.
struct Shape {
    chunks: usize,
    use_cursors: bool,
    span: i64,
    lanes: i64,
    shift: i64,
}

/// Per block, the distinct registers read before that block defines them. Block stamps
/// reuse the definition and deduplication scratch across the function's instruction walk.
fn reads_before_defs(f: &Func) -> Vec<Vec<VReg>> {
    let nv = f.vregs.len();
    let mut defined_at = vec![usize::MAX; nv];
    let mut read_at = vec![usize::MAX; nv];
    let mut reads = Vec::with_capacity(f.blocks.len());
    let mut uses = Vec::new();
    for (bi, block) in f.blocks.iter().enumerate() {
        let mut before = Vec::new();
        for i in &block.insts {
            for_uses(i, |v| {
                let k = v.0 as usize;
                if k < nv && defined_at[k] != bi && read_at[k] != bi {
                    before.push(v);
                    read_at[k] = bi;
                }
            });
            for_defs(i, |v| if (v.0 as usize) < nv { defined_at[v.0 as usize] = bi });
        }
        uses.clear();
        relax_backend::regalloc::term_uses(&block.term, &mut uses);
        for &v in &uses {
            let k = v.0 as usize;
            if k < nv && defined_at[k] != bi && read_at[k] != bi {
                before.push(v);
                read_at[k] = bi;
            }
        }
        reads.push(before);
    }
    reads
}

/// Read a linear cycle symbolically and classify its streams, guards and recurrences.
/// `nonlinear` distinguishes the first rejection, which alone may try value-branch folding.
fn plan<'a>(options: &relax_session::Options, f: &Func, fast_sums: bool, head: u32, members: &'a [bool], preds: &[Vec<u32>], nonlinear: &mut bool) -> Option<Plan<'a>> {
    // Only a linear cycle: guards exit the loop, and the sole back edge follows
    // the store. No interior entries or nested control flow can be bypassed.
    let Some(chain) = linear_cycle(f, head, members, preds) else {
        *nonlinear = true;
        refuse!("not-linear");
    };
    let nv = f.vregs.len();
    let mut defined = vec![false; nv];
    let mut inputs = vec![false; nv];
    let mut definitions = vec![0u32; nv];
    for &b in &chain {
        for i in &f.blocks[b as usize].insts {
            for_uses(i, |v| { if !defined[v.0 as usize] { inputs[v.0 as usize] = true; } });
            for_defs(i, |v| { defined[v.0 as usize] = true; definitions[v.0 as usize] += 1; });
        }
    }
    if definitions.iter().any(|n| *n > 1) { refuse!("multiple-definitions"); }
    relax_backend::remark::loop_stage(1);
    // a slot's address the body makes (Alloc remat leaves it there) is invariant: a root
    // too, which the vector code makes for itself
    let slots: Vec<(VReg, u32)> = chain.iter().flat_map(|&b| &f.blocks[b as usize].insts).filter_map(|i| match *i {
        Inst::SlotAddr(d, sl) if !inputs[d.0 as usize] => Some((d, sl)),
        _ => None,
    }).collect();
    let roots: Vec<_> = (0..nv).filter(|v| inputs[*v]).map(|v| VReg(v as u32)).chain(slots.iter().map(|s| s.0)).collect();
    // Symbolically execute the body. Every address must be the current element of a
    // one-element-per-iteration recurrence; every length guard a -1 recurrence.
    let mut sv = vec![Sv::No; nv];
    for &v in &roots {
        sv[v.0 as usize] = Sv::Addr(v, 0);
    }
    // A pure grid fill first uses the counter as data, before any load could set
    // the lane width. Its destination supplies that type. Mixed widths still fail.
    let grid_kind = chain.iter().flat_map(|&b| &f.blocks[b as usize].insts).find_map(|i| match i {
        Inst::Store(m @ (Mem::F32 | Mem::F64), ..) => Lane::of(*m),
        _ => None,
    });
    let mut kind: Option<Lane> = None;
    let mut row = None;
    let mut row_addr = None;
    // zero tests (a counter reaching zero, a pointer being null): (root, offset from its entry value)
    let mut zero_guards: Vec<(VReg, i64)> = Vec::new();
    // equality tests of two inputs: (a, offset, b, offset)
    let mut end_guards: Vec<(VReg, i64, VReg, i64)> = Vec::new();
    // order tests `a + off < bound` that keep the loop going: (a, off, bound, signed)
    let mut lt_guards: Vec<(VReg, i64, Bound, bool)> = Vec::new();
    let mut ordered_bounds = Vec::new();
    let mut invariant_guards = Vec::new();
    let mut indexed_nonnull = Vec::new();
    let mut loads: Vec<(Stream, usize)> = Vec::new(); // (stream, op index)
    let mut wops: Vec<WOp> = Vec::new();
    let mut store: Option<(Stream, usize)> = None;
    // the operand of a lane operation: a computed vector or a loop-invariant scalar
    macro_rules! operand {
        ($v:expr, $k:expr) => {{
            match sv[$v.0 as usize] {
                Sv::Lane(k) => k,
                Sv::Addr(r, 0) if roots.contains(&r) && matches!(($k, f.vregs[r.0 as usize]), (Lane::I32 | Lane::I64, Cls::I) | (Lane::F32, Cls::F32)) => {
                    wops.push(WOp::Splat(r));
                    wops.len() - 1
                }
                Sv::K(c) if $k != Lane::Byte => {
                    wops.push(if $k == Lane::I64 { WOp::Double(c) } else { WOp::Const(c as u32) });
                    wops.len() - 1
                }
                _ => refuse!("operand-shape"),
            }
        }};
    }
    // the operand of a lane operation on a float loop's lanes of kind `$t` (F, I or M): a
    // computed vector of that kind, a loop-invariant scalar or a constant (numbers only)
    macro_rules! lane_of {
        ($v:expr, $t:expr) => {{
            let cls = if $t != Wt::F { Cls::I } else if kind == Some(Lane::F64) { Cls::F64 } else { Cls::F32 };
            let k = match sv[$v.0 as usize] {
                Sv::Lane(k) => k,
                Sv::Addr(r, 0) if $t != Wt::M && roots.contains(&r) && f.vregs[r.0 as usize] == cls => {
                    wops.push(WOp::Splat(r));
                    wops.len() - 1
                }
                Sv::Double(c) if cls == Cls::F64 => {
                    wops.push(WOp::Double(c));
                    wops.len() - 1
                }
                Sv::K(c) if $t != Wt::M && cls != Cls::F64 => {
                    wops.push(WOp::Const(c as u32));
                    wops.len() - 1
                }
                _ => refuse!("operand-shape"),
            };
            let t = wtype(&wops, &f.vregs, kind.unwrap(), k);
            if t != $t && !(t == Wt::Any && $t != Wt::M) { refuse!("operand-lane-type"); }
            k
        }};
    }
    // the stream an access `[p + off]` goes to
    macro_rules! stream_at {
        ($p:expr, $off:expr) => {{
            let (root, iv, o, sh) = match sv[$p.0 as usize] {
                Sv::Addr(r, o) if roots.contains(&r) => (r, None, o, 0),
                Sv::Ptr(base, iv, o, sh) => (base, Some(iv), o, sh),
                _ => refuse!("stream-address"),
            };
            let Some(disp) = o.checked_add($off as i64) else { refuse!("addr-overflow") };
            if !(disp.abs() < 1 << 20) { refuse!("stream-displacement"); }
            Stream { root, iv, sh, disp }
        }};
    }
    let last = *chain.last().unwrap();
    let mut before_last = (0, 0, 0);
    for &b in &chain {
        if b == last { before_last = (zero_guards.len(), end_guards.len(), lt_guards.len()); }
        let block = &f.blocks[b as usize];
        if let Term::Branch(c, t, _) = block.term {
            if fast_sums && b != last && !defined[c.0 as usize] {
                invariant_guards.push((c, members[t as usize]));
            } else if !matches!(block.insts.last(), Some(Inst::ICmpI(Cond::Eq | Cond::Ne, false, d, _, 0) | Inst::ICmpI(Cond::Lt | Cond::Ge, _, d, _, _) | Inst::ICmp(Cond::Eq | Cond::Ne | Cond::Lt | Cond::Ge, _, d, _, _)) if *d == c) {
                refuse!("guard-terminator");
            }
        }
        for i in &block.insts {
            match *i {
                // a float loop's lane test of a 32-bit value against zero (a float's sign bit)
                Inst::ICmpI(c @ (Cond::Eq | Cond::Ne), _, d, s, 0) if store.is_none() && kind == Some(Lane::F32) && matches!(sv[s.0 as usize], Sv::Lane(_)) && !matches!(block.term, Term::Branch(cv, ..) if cv == d) => {
                    let x = lane_of!(s, Wt::I);
                    wops.push(WOp::Const(0));
                    wops.push(WOp::Int(VX::ICmp(c, VW::S), x, wops.len() - 1));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::Mov(d, s) => match sv[s.0 as usize] {
                    Sv::No => refuse!("mov-unknown"),
                    x => {
                        if f.vregs[d.0 as usize] != f.vregs[s.0 as usize] { refuse!("mov-class"); }
                        sv[d.0 as usize] = x;
                    }
                },
                Inst::IBinI(op @ (IOp::Add | IOp::Sub), it, d, s, k) if it == U64_TY => {
                    let Sv::Addr(r, off) = sv[s.0 as usize] else { refuse!("addr-not-affine") };
                    let Some(off) = (if op == IOp::Add { off.checked_add(k) } else { off.checked_sub(k) }) else { refuse!("addr-overflow") };
                    sv[d.0 as usize] = Sv::Addr(r, off);
                }
                Inst::IBinI(IOp::Shl, it, d, s, k @ 1..=3) if it == U64_TY => {
                    if let Sv::Row(iv, bias, off) = sv[s.0 as usize] {
                        sv[d.0 as usize] = Sv::RowScaled(iv, bias, off, k as u8);
                        continue;
                    }
                    let Sv::Addr(r, off) = sv[s.0 as usize] else { refuse!("addr-not-affine") };
                    if !roots.contains(&r) { refuse!("addr-not-root"); }
                    sv[d.0 as usize] = Sv::Scaled(r, off, k as u8);
                }
                Inst::IBin(IOp::Add, it, d, a, b2) if it == U64_TY && (matches!(sv[a.0 as usize], Sv::Scaled(..)) || matches!(sv[b2.0 as usize], Sv::Scaled(..))) => {
                    let (Sv::Addr(base, 0), Sv::Scaled(iv, off, sh)) = (match (sv[a.0 as usize], sv[b2.0 as usize]) {
                        (x @ Sv::Addr(..), y @ Sv::Scaled(..)) => (x, y),
                        (y @ Sv::Scaled(..), x @ Sv::Addr(..)) => (x, y),
                        _ => refuse!("addr-index-shape"),
                    }) else { refuse!("addr-index-base") };
                    let Some(disp) = off.checked_mul(1 << sh) else { refuse!("addr-overflow") };
                    if !roots.contains(&base) || base == iv { refuse!(if !roots.contains(&base) { "addr-not-root" } else { "addr-index-alias" }); }
                    sv[d.0 as usize] = Sv::Ptr(base, iv, disp, sh);
                }
                Inst::IBin(IOp::Add, it, d, a, b) if it == U64_TY && grid_kind.is_some() => {
                    match (sv[a.0 as usize], sv[b.0 as usize]) {
                        (Sv::Addr(iv, off), Sv::Addr(bias, 0)) if defined[iv.0 as usize] && !defined[bias.0 as usize] =>
                            sv[d.0 as usize] = Sv::Row(iv, bias, off),
                        (Sv::Addr(bias, 0), Sv::Addr(iv, off)) if defined[iv.0 as usize] && !defined[bias.0 as usize] =>
                            sv[d.0 as usize] = Sv::Row(iv, bias, off),
                        (Sv::Addr(base, 0), Sv::RowScaled(iv, bias, off, sh)) |
                        (Sv::RowScaled(iv, bias, off, sh), Sv::Addr(base, 0)) if row_addr.is_none() => {
                            let Some(disp) = off.checked_mul(1 << sh) else { refuse!("addr-overflow") };
                            row_addr = Some((d, bias));
                            sv[d.0 as usize] = Sv::Ptr(base, iv, disp, sh);
                        }
                        _ => refuse!("addr-index-shape"),
                    }
                }
                Inst::ICmp(c @ (Cond::Lt | Cond::Ge), sg, d, a, b2) => {
                    let Term::Branch(cv, t, e) = block.term else { refuse!("guard-not-branch") };
                    if cv != d || (if c == Cond::Lt { !members[t as usize] || members[e as usize] } else { members[t as usize] || !members[e as usize] }) {
                        refuse!(if cv != d { "guard-condition" } else { "guard-lt-edge" });
                    }
                    let (Sv::Addr(ra, oa), Sv::Addr(rb, 0)) = (sv[a.0 as usize], sv[b2.0 as usize]) else { refuse!("guard-lt-operands") };
                    if !roots.contains(&ra) || !roots.contains(&rb) { refuse!("guard-not-root"); }
                    lt_guards.push((ra, oa, Bound::Reg(rb), sg));
                }
                Inst::ICmpI(c @ (Cond::Lt | Cond::Ge), sg, d, a, k) => {
                    let Term::Branch(cv, t, e) = block.term else { refuse!("guard-not-branch") };
                    if cv != d || (if c == Cond::Lt { !members[t as usize] || members[e as usize] } else { members[t as usize] || !members[e as usize] }) {
                        refuse!(if cv != d { "guard-condition" } else { "guard-lt-edge" });
                    }
                    let Sv::Addr(ra, oa) = sv[a.0 as usize] else { refuse!("guard-lt-operands") };
                    if !roots.contains(&ra) { refuse!("guard-not-root"); }
                    lt_guards.push((ra, oa, Bound::Imm(k), sg));
                }
                Inst::ICmpI(c @ (Cond::Eq | Cond::Ne), false, d, s, 0) => {
                    let Term::Branch(cv, t, e) = block.term else { refuse!("guard-not-branch") };
                    if cv != d || (if c == Cond::Ne { !members[t as usize] || members[e as usize] } else { members[t as usize] || !members[e as usize] }) {
                        refuse!(if cv != d { "guard-condition" } else { "guard-zero-edge" });
                    }
                    if let Sv::Ptr(root, iv, disp, sh) = sv[s.0 as usize] {
                        // A zip iterator tests the computed element pointer on the way to
                        // its body. The scalar tail must still execute that test at exhaustion.
                        if b == last || row_addr.is_some() { refuse!("guard-zero-operand"); }
                        indexed_nonnull.push(Stream { root, iv: Some(iv), sh, disp });
                        continue;
                    }
                    let Sv::Addr(r, o) = sv[s.0 as usize] else { refuse!("guard-zero-operand") };
                    if !roots.contains(&r) { refuse!("guard-not-root"); }
                    zero_guards.push((r, o));
                }
                Inst::ICmp(c @ (Cond::Eq | Cond::Ne), false, d, a, b2) => {
                    let Term::Branch(cv, t, e) = block.term else { refuse!("guard-not-branch") };
                    if cv != d || (if c == Cond::Ne { !members[t as usize] || members[e as usize] } else { members[t as usize] || !members[e as usize] }) {
                        refuse!(if cv != d { "guard-condition" } else { "guard-end-edge" });
                    }
                    let (Sv::Addr(ra, oa), Sv::Addr(rb, ob)) = (sv[a.0 as usize], sv[b2.0 as usize]) else { refuse!("guard-end-operands") };
                    if !roots.contains(&ra) || !roots.contains(&rb) { refuse!("guard-not-root"); }
                    end_guards.push((ra, oa, rb, ob));
                }
                Inst::Iconst(d, k) if store.is_none() => sv[d.0 as usize] = Sv::K(k as u64),
                Inst::Fconst(d, bits, false) if store.is_none() => sv[d.0 as usize] = Sv::K(bits),
                Inst::Fconst(d, bits, true) if store.is_none() => sv[d.0 as usize] = Sv::Double(bits),
                Inst::Conv(Conv::IntToF(it, double), d, a) if store.is_none() => {
                    let lane = if double { Lane::F64 } else { Lane::F32 };
                    if grid_kind != Some(lane) || kind.is_some_and(|k| k != lane) { refuse!("elem-mixed"); }
                    let Sv::Addr(iv, off) = sv[a.0 as usize] else { refuse!("index-conversion") };
                    if off < 0 || !matches!(it.bits, 8 | 16 | 32 | 64) { refuse!("index-domain"); }
                    kind = Some(lane);
                    wops.push(WOp::Index(iv, off, it));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // a re-extension of a 32-bit value keeps its low 32 bits
                Inst::Conv(Conv::IntToInt(it), d, s) if store.is_none() && it.bits == 32 && matches!(sv[s.0 as usize], Sv::Lane(_)) && kind == Some(Lane::I32) => sv[d.0 as usize] = sv[s.0 as usize],
                // A pointer iterator may re-extend the scalar seed before its update.
                // Reading its low 32 bits is precisely a splat; the reduction proof
                // below still requires this input to feed only its own recurrence.
                Inst::Conv(Conv::IntToInt(it), d, s) if store.is_none() && it.bits == 32 && kind == Some(Lane::I32)
                    && matches!(sv[s.0 as usize], Sv::Addr(_, 0)) => {
                    let x = operand!(s, Lane::I32);
                    sv[d.0 as usize] = Sv::Lane(x);
                }
                Inst::Load(m, d, p, off) if store.is_none() => {
                    let Some(k) = Lane::of(m) else { refuse!(element_reason(m)) };
                    if kind.is_some_and(|o| o != k) { refuse!("elem-mixed"); }
                    kind = Some(k);
                    let st = stream_at!(p, off);
                    if row_addr.is_some() { refuse!("row-address-use"); }
                    wops.push(WOp::Load(st));
                    loads.push((st, wops.len() - 1));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBin(op @ (IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor | IOp::Mul), it, d, a, b2) if store.is_none() && matches!(kind, Some(Lane::Byte | Lane::I32 | Lane::I64)) && it.bits as i64 == 8 * kind.unwrap().bytes() => {
                    let k = kind.unwrap();
                    if k == Lane::Byte && op == IOp::Mul { refuse!("op-imul-byte"); }
                    if k == Lane::I64 && op == IOp::Mul { refuse!("op-imul-i64"); }
                    let (x, y) = (operand!(a, k), operand!(b2, k));
                    let w = match k { Lane::Byte => VW::B, Lane::I64 => VW::D, _ => VW::S };
                    let o = match op { IOp::Add => VX::Add(w), IOp::Sub => VX::Sub(w), IOp::Mul => VX::MulLo(w), IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor };
                    wops.push(WOp::Int(o, x, y));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBinI(op @ (IOp::Add | IOp::Sub | IOp::And | IOp::Or | IOp::Xor | IOp::Mul), it, d, a, k) if store.is_none() && kind == Some(Lane::I32) && it.bits == 32 => {
                    let x = operand!(a, Lane::I32);
                    wops.push(WOp::Const(k as u32));
                    let c = wops.len() - 1;
                    let o = match op { IOp::Add => VX::Add(VW::S), IOp::Sub => VX::Sub(VW::S), IOp::Mul => VX::MulLo(VW::S), IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor };
                    wops.push(WOp::Int(o, x, c));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // 32-bit shifts by a constant below 32: the lane shift (immediate forms)
                Inst::IBinI(op @ (IOp::Shl | IOp::Shr), it, d, a, k) if store.is_none() && kind == Some(Lane::I32) && it.bits == 32 && (1..32).contains(&k) => {
                    let x = operand!(a, Lane::I32);
                    let o = match (op, it.signed) {
                        (IOp::Shl, _) => VX::ShlI(VW::S, k as u8),
                        (_, false) => VX::ShrUI(VW::S, k as u8),
                        _ => VX::ShrSI(VW::S, k as u8),
                    };
                    wops.push(WOp::Un(o, x));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::FMulAdd(np, na, double, d, a, b, c) if store.is_none() &&
                    kind == Some(if double { Lane::F64 } else { Lane::F32 }) => {
                    if !crate::opt::hardware_fma(options) { refuse!("no-hardware-fma"); }
                    let operands = (lane_of!(a, Wt::F), lane_of!(b, Wt::F), lane_of!(c, Wt::F));
                    wops.push(WOp::Fma(np, na, operands.0, operands.1, operands.2));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::FBin(_, true, ..) | Inst::FUnary(_, true, ..) if store.is_none() && kind == Some(Lane::F64) => {
                    let Some((FloatPackOp::Lane(op), d, [a, b, _])) = float_pack_op(i, VW::D, &f.vregs) else { refuse!("op-f64"); };
                    let x = lane_of!(a, Wt::F);
                    let w = if matches!(i, Inst::FUnary(..)) { WOp::Un(op, x) } else {
                        let y = lane_of!(b, Wt::F);
                        WOp::Bin(op, x, y)
                    };
                    wops.push(w);
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::FBin(op, false, d, a, b2) if store.is_none() && kind == Some(Lane::F32) => {
                    let o = packed_float_op(op, VW::S);
                    let (x, y) = (lane_of!(a, Wt::F), lane_of!(b2, Wt::F));
                    wops.push(WOp::Bin(o, x, y));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::FUnary(op, false, d, a) if store.is_none() && kind == Some(Lane::F32) => {
                    let o = match op { FUn::Neg => VX::FNeg(VW::S), FUn::Abs => VX::FAbs(VW::S), FUn::Sqrt => VX::FSqrt(VW::S, NanBits::Host), _ => refuse!(float_unary_reason(op)) };
                    let x = lane_of!(a, Wt::F);
                    wops.push(WOp::Un(o, x));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                // a float loop's compares, their and / or / not, selects by them, and a float's
                // bits as an integer (`is_sign_negative`): masks and blends per lane
                Inst::FCmp(c, false, d, a, b2) if store.is_none() && kind == Some(Lane::F32) => {
                    let (x, y) = (lane_of!(a, Wt::F), lane_of!(b2, Wt::F));
                    wops.push(WOp::Bin(VX::FCmp(c, VW::S), x, y));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::Conv(c @ (Conv::FToBits(false) | Conv::BitsToF(false)), d, s) if store.is_none() && kind == Some(Lane::F32) => {
                    let (from, to) = if matches!(c, Conv::FToBits(_)) { (Wt::F, Wt::I) } else { (Wt::I, Wt::F) };
                    let Sv::Lane(_) = sv[s.0 as usize] else { refuse!("bitcast-not-lane") };
                    let x = lane_of!(s, from);
                    wops.push(WOp::Same(x, to));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBin(op @ (IOp::And | IOp::Or | IOp::Xor), it, d, a, b2) if store.is_none() && kind == Some(Lane::F32) && matches!(it.bits, 8 | 32) => {
                    let t = if it.bits == 32 { Wt::I } else { Wt::M };
                    let (x, y) = (lane_of!(a, t), lane_of!(b2, t));
                    wops.push(WOp::Int(match op { IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor }, x, y));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::IBinI(op @ (IOp::And | IOp::Or | IOp::Xor), it, d, a, k) if store.is_none() && kind == Some(Lane::F32) && (it.bits == 32 || it.bits == 8 && op == IOp::Xor && k == 1) => {
                    let (t, c) = if it.bits == 32 { (Wt::I, k as u32) } else { (Wt::M, u32::MAX) };
                    let x = lane_of!(a, t);
                    wops.push(WOp::Const(c));
                    wops.push(WOp::Int(match op { IOp::And => VX::And, IOp::Or => VX::Or, _ => VX::Xor }, x, wops.len() - 1));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::Sel(d, c, a, b2) if store.is_none() && kind == Some(Lane::F32) => {
                    let m = lane_of!(c, Wt::M);
                    let t = if f.vregs[d.0 as usize] == Cls::F32 { Wt::F } else { Wt::I };
                    let (x, y) = (lane_of!(a, t), lane_of!(b2, t));
                    // x < lo ? lo : min(hi, x). For inverted bounds the
                    // original branches have priority, so check lo <= hi before widening.
                    let clamp = match (wops[m], wops[x], wops[y]) {
                        (WOp::Bin(VX::FCmp(Cond::Lt, _), v, l), WOp::Splat(lo), WOp::Bin(VX::FMinLt(w), h, v2))
                            if fast_sums && v == v2 && matches!(wops[l], WOp::Splat(r) if r == lo) => {
                                if let WOp::Splat(hi) = wops[h] {
                                    ordered_bounds.push((lo, hi));
                                    Some(WOp::Bin(VX::FMaxGt(w), x, y))
                                } else { None }
                            }
                        _ => None,
                    };
                    wops.push(clamp.unwrap_or(WOp::Sel(m, x, y)));
                    sv[d.0 as usize] = Sv::Lane(wops.len() - 1);
                }
                Inst::Store(m, p, off, s) if store.is_none() => {
                    let Some(k) = Lane::of(m) else { refuse!(element_reason(m)) };
                    if kind != Some(k) { refuse!(if kind.is_none() { "no-load" } else { "elem-mixed" }); }
                    let st = stream_at!(p, off);
                    let Sv::Lane(w) = sv[s.0 as usize] else { refuse!("store-not-lane") };
                    if k == Lane::F32 && !matches!(wtype(&wops, &f.vregs, k, w), Wt::F | Wt::Any) { refuse!("store-lane-type"); }
                    if let Some((addr, bias)) = row_addr {
                        if addr != p || !matches!(sv[p.0 as usize], Sv::Ptr(..)) || !loads.is_empty() { refuse!("row-address-use"); }
                        row = Some(bias);
                    }
                    store = Some((st, w));
                }
                Inst::SlotAddr(d, _) if slots.iter().any(|s| s.0 == d) => {}
                _ => refuse!(instruction_reason(i, store.is_some())),
            }
        }
        // the store ends the body: only its block's own exit test follows (`p == end` of the
        // next element), and the sole back edge leaves that block
        if store.is_some() && b != *chain.last().unwrap() { refuse!("store-not-last"); }
    }
    let Some(kind) = kind else { refuse!("no-stream") };
    let mut sums = Vec::new();
    if store.is_none() {
        if !match kind {
            Lane::F32 | Lane::F64 => fast_sums,
            Lane::I32 | Lane::I64 => options.target.starts_with("aarch64-") || options.target.starts_with("x86_64-"),
            Lane::Byte => false,
        } { refuse!("no-store"); }
        // An accumulator may only feed its own final update. In particular a
        // second reduction cannot observe its old or updated per-element value.
        let mut uses = vec![0; wops.len()];
        for w in &wops {
            match *w {
                WOp::Bin(_, a, b) | WOp::Int(_, a, b) => { uses[a] += 1; uses[b] += 1; }
                WOp::Un(_, a) | WOp::Same(a, _) => uses[a] += 1,
                WOp::Sel(a,b,c) | WOp::Fma(_, _, a,b,c) => { uses[a] += 1; uses[b] += 1; uses[c] += 1; }
                _ => {}
            }
        }
        for &v in &roots {
            let Sv::Lane(out) = sv[v.0 as usize] else { continue };
            let (op, a, b) = match wops[out] {
                WOp::Fma(np, false, a, b, old) if fast_sums => {
                    if uses[out] != 0 || uses[old] != 1 || !matches!(wops[old], WOp::Splat(r) if r == v) { refuse!("sum-dependent"); }
                    wops[old] = WOp::SumInput;
                    wops[out] = WOp::SumFma(sums.len(), np, a, b);
                    sums.push((v, Reduction::Add));
                    continue;
                }
                WOp::Bin(op, a, b) | WOp::Int(op, a, b) => (op, a, b),
                _ => refuse!("sum-update"),
            };
            if uses[out] != 0 { refuse!("sum-dependent"); }
            let reduction = match op {
                VX::FAdd(_, NanBits::Host) => Reduction::Add,
                VX::FSub(_, NanBits::Host) => Reduction::Sub,
                VX::FMinNum(_) | VX::FMinLt(_) => Reduction::Min,
                VX::FMaxNum(_) | VX::FMaxGt(_) => Reduction::Max,
                op @ (VX::Add(_) | VX::Sub(_) | VX::And | VX::Or | VX::Xor) if matches!(kind, Lane::I32 | Lane::I64) => {
                    // The scalar live-out has the signedness of its last cast or arithmetic
                    // definition. Widening preserves the low lanes but must restore that extension.
                    let mut src = v;
                    let mut ty = None;
                    for i in chain.iter().rev().flat_map(|&b| f.blocks[b as usize].insts.iter().rev()) {
                        match *i {
                            Inst::Mov(d, s) if d == src => src = s,
                            Inst::IBin(_, t, d, ..) | Inst::IBinI(_, t, d, ..) | Inst::Conv(Conv::IntToInt(t), d, _) if d == src => {
                                ty = Some(t);
                                break;
                            }
                            _ => {}
                        }
                    }
                    let Some(ty) = ty.filter(|t| i64::from(t.bits) == kind.bytes() * 8) else { refuse!("sum-width"); };
                    Reduction::Integer(match op {
                        VX::Add(_) => IOp::Add, VX::Sub(_) => IOp::Sub, VX::And => IOp::And,
                        VX::Or => IOp::Or, _ => IOp::Xor,
                    }, ty)
                }
                _ => refuse!("sum-update"),
            };
            let input = |k: usize| matches!(wops[k], WOp::Splat(r) if r == v);
            let (old, expr) = if input(a) && !matches!(op, VX::FMinLt(_) | VX::FMaxGt(_)) { (a,b) } else if !matches!(reduction, Reduction::Sub | Reduction::Integer(IOp::Sub, _)) && input(b) { (b,a) } else { refuse!("sum-input"); };
            if uses[old] != 1 || definitions[v.0 as usize] != 1 { refuse!("sum-dependent"); }
            wops[old] = WOp::SumInput;
            wops[out] = WOp::SumUpdate(sums.len(), expr);
            sums.push((v, reduction));
        }
        if sums.is_empty() { refuse!("no-sum"); }
    }
    if loads.is_empty() && !wops.iter().any(|w| matches!(w, WOp::Index(..))) { refuse!("no-load"); }
    relax_backend::remark::loop_stage(2);
    let sz = kind.bytes();
    let mut p = Plan {
        head, nv, chain, members, roots, slots, defined, inputs, definitions, sv, kind,
        loads, store, sums, row, wops, ordered_bounds, invariant_guards, indexed_nonnull, zero_guards, end_guards, lt_guards,
        before_last, last, sz, counts: Vec::new(), walkers: Vec::new(), ivs: Vec::new(),
    };
    let streams: Vec<Stream> = p.loads.iter().map(|x| x.0).chain(store.map(|s| s.0)).collect();
    // indexed streams scale by the element size
    if p.indexed_nonnull.iter().any(|s| p.row.is_some() || !streams.contains(s)) { refuse!("guard-zero-stream"); }
    if streams.iter().any(|s| s.iv.is_some() && 1i64 << s.sh != p.sz) { refuse!("stream-scale"); }
    relax_backend::remark::loop_stage(3);
    let ptr_roots: Vec<VReg> = streams.iter().filter(|s| s.iv.is_none()).map(|s| s.root).collect();
    let base_roots: Vec<VReg> = streams.iter().filter(|s| s.iv.is_some()).map(|s| s.root).collect();
    let mut iv_roots: Vec<VReg> = streams.iter().filter_map(|s| s.iv).collect();
    iv_roots.extend(p.lt_guards.iter().map(|g| g.0));
    // an order test of a pointer or an equality test with the wrong roles: leave the loop
    if p.lt_guards.iter().any(|g| ptr_roots.contains(&g.0)) { refuse!("guard-lt-pointer"); }
    let walks = |v: VReg| matches!(p.sv[v.0 as usize], Sv::Addr(r, s) if r == v && (s == p.sz || s == 1));
    for g in p.end_guards.iter_mut() {
        if walks(g.2) && !walks(g.0) {
            *g = (g.2, g.3, g.0, g.1);
        }
    }
    // The loop inputs: pointers that step one element per iteration, counters that step +1
    // (indices) or -1 (lengths), loop-invariant values (bases, bounds, end pointers, scalars
    // the body computes with).
    for &v in &p.roots {
        let fin = p.sv[v.0 as usize];
        let is_i = f.vregs[v.0 as usize] == Cls::I;
        let guarded_end = p.end_guards.iter().any(|g| g.0 == v);
        let guarded_zero = p.zero_guards.iter().any(|g| g.0 == v);
        match fin {
            Sv::Lane(_) if p.sums.iter().any(|&(r, _)| r == v) && !ptr_roots.contains(&v)
                && !base_roots.contains(&v) && !iv_roots.contains(&v) && !guarded_end && !guarded_zero
                && !p.end_guards.iter().any(|g| g.2 == v) && !p.lt_guards.iter().any(|g| g.2 == Bound::Reg(v)) => {}
            Sv::Addr(r, -1) if r == v && is_i && guarded_zero && !ptr_roots.contains(&v) && !iv_roots.contains(&v) && !base_roots.contains(&v) => p.counts.push(v),
            Sv::Addr(r, step) if r == v && is_i && ptr_roots.contains(&v) && !iv_roots.contains(&v) && !base_roots.contains(&v) && step == p.sz => p.walkers.push(v),
            Sv::Addr(r, 1) if r == v && is_i && iv_roots.contains(&v) && !ptr_roots.contains(&v) && !base_roots.contains(&v) => p.ivs.push(v),
            // a pointer or index only the guards look at
            Sv::Addr(r, step) if r == v && is_i && step == p.sz && (guarded_end || guarded_zero) && !iv_roots.contains(&v) && !base_roots.contains(&v) => p.walkers.push(v),
            Sv::Addr(r, 1) if r == v && is_i && guarded_end && !base_roots.contains(&v) => p.ivs.push(v),
            // invariant: never defined in the loop (or a slot's address)
            Sv::Addr(r, 0) if r == v && (p.definitions[v.0 as usize] == 0 || p.slots.iter().any(|s| s.0 == v)) && !ptr_roots.contains(&v) && !iv_roots.contains(&v) => {}
            _ => refuse!(match fin {
                Sv::Addr(r, 0) if r == v && (p.definitions[v.0 as usize] == 0 || p.slots.iter().any(|s| s.0 == v)) && p.loads.iter().any(|(s, _)| s.iv.is_none() && s.root == v) => "load-invariant",
                Sv::Addr(r, _) if r != v => "recurrence-root",
                Sv::Addr(..) if !is_i => "recurrence-class",
                Sv::Addr(..) if base_roots.contains(&v) => "recurrence-base",
                Sv::Addr(..) if ptr_roots.contains(&v) && iv_roots.contains(&v) => "recurrence-role",
                Sv::Addr(..) if ptr_roots.contains(&v) => "recurrence-pointer-step",
                Sv::Addr(..) if iv_roots.contains(&v) => "recurrence-index-step",
                Sv::Addr(_, -1) if !guarded_zero => "recurrence-count-guard",
                Sv::Addr(_, 0) => "recurrence-invariant-defined",
                Sv::Addr(..) => "recurrence-step",
                _ => "recurrence-value",
            }),
        }
    }
    if p.wops.iter().any(|w| match *w {
        WOp::Index(v, ..) => !p.ivs.contains(&v),
        WOp::Splat(v) => p.defined[v.0 as usize],
        _ => false,
    }) { refuse!("recurrence-value"); }
    // a zero test of a counter or a pointer: fine; of an invariant it is a loop that never ends
    // or exits at once. Offsets: a counter is tested after its steps (<= 0), a pointer ahead
    for &(r, o) in &p.zero_guards {
        if !(p.counts.contains(&r) && o <= 0 || p.walkers.contains(&r) && o >= 0) { refuse!(match () {
                _ if !p.counts.contains(&r) && !p.walkers.contains(&r) => "guard-zero-recurrence",
                _ => "guard-zero-offset",
            }); }
    }
    // every end guard compares a walking pointer or index (ahead of its entry value, whole
    // elements) with an invariant
    for &(a, oa, b2, ob) in &p.end_guards {
        let step = if p.walkers.contains(&a) { p.sz } else { 1 };
        if !((p.walkers.contains(&a) || p.ivs.contains(&a)) && !p.walkers.contains(&b2) && !p.ivs.contains(&b2) && !p.counts.contains(&b2) && ob == 0 && oa >= 0 && oa % step == 0) { refuse!(match () {
                _ if !p.walkers.contains(&a) && !p.ivs.contains(&a) => "guard-end-recurrence",
                _ if p.walkers.contains(&b2) || p.ivs.contains(&b2) || p.counts.contains(&b2) => "guard-end-bound",
                _ if ob != 0 => "guard-end-bound-offset",
                _ if oa < 0 => "guard-end-offset",
                _ => "guard-end-alignment",
            }); }
    }
    for &(a, oa, b2, _) in &p.lt_guards {
        if !(p.ivs.contains(&a) && oa >= 0 && match b2 { Bound::Reg(r) => !p.walkers.contains(&r) && !p.ivs.contains(&r) && !p.counts.contains(&r), Bound::Imm(_) => true }) { refuse!(match () {
                _ if !p.ivs.contains(&a) => "guard-lt-recurrence",
                _ if oa < 0 => "guard-lt-offset",
                _ => "guard-lt-bound",
            }); }
    }
    // A very short load-fed double map cannot amortize a runtime alias guard
    // and a scalar broadcast. In particular a four-element upper bound gives
    // at most one pair of vectors, even with an initial counter of zero.
    if kind == Lane::F64 && store.is_some_and(|(dst, _)| p.loads.iter().any(|(s, _)| *s != dst))
        && p.wops.iter().any(|w| matches!(w, WOp::Splat(_)))
        && p.lt_guards.iter().any(|&(_, _, bound, _)| matches!(bound, Bound::Imm(0..=4))) {
        refuse!("short-broadcast-map");
    }
    if p.counts.is_empty() && p.end_guards.is_empty() && p.lt_guards.is_empty() { refuse!("guard-unbounded"); }
    relax_backend::remark::loop_stage(4);
    Some(p)
}

/// Check static dependence and live-out temporaries, then decide the scalar tail.
fn legal(f: &Func, p: &mut Plan<'_>, span: i64, reach: &[bool], preds: &[Vec<u32>], reads: &mut Option<Vec<Vec<VReg>>>) -> Option<Checks> {
    let Plan { nv, chain, members, defined, inputs, loads, store, last, before_last,
        zero_guards, end_guards, lt_guards, counts, walkers, sz, .. } = p;
    let (nv, last, before_last, sz) = (*nv, *last, *before_last, *sz);
    // dependencies between the store and the loads that a vector would reorder, when their
    // distance is known
    for l in loads.iter().map(|x| x.0) {
        let Some((dst, _)) = store else { break };
        if l.root == dst.root && l.iv == dst.iv && l.sh == dst.sh && dst.disp - l.disp > 0 && dst.disp - l.disp < span { refuse!("static-distance"); }
    }
    // The scalar temporaries are not produced by the widened body. All observable
    // loop-carried values must be precisely the pointer and length recurrences -- except
    // where the loop is left by a guard: the vector loop goes on only into the scalar one,
    // so a guard's exit always follows the scalar body up to that guard in the same
    // iteration, and what the body defined before it is current (a bounds check's panic
    // reading the index).
    let mut def_at = vec![u32::MAX; nv];
    for (k, &b) in chain.iter().enumerate() {
        for i in &f.blocks[b as usize].insts {
            for_defs(i, |v| def_at[v.0 as usize] = k as u32);
        }
    }
    let at_of = |b: u32| chain.iter().position(|&c| c == b).map(|k| k as u32);
    let reads = reads.get_or_insert_with(|| reads_before_defs(f));
    // a loop temporary read in `block` before it defines it again (but for those `current`)
    let reads_temporary = |block: usize, current: &dyn Fn(VReg) -> bool| {
        reads[block].iter().any(|v| (v.0 as usize) < nv && defined[v.0 as usize] && !inputs[v.0 as usize] && !current(*v))
    };
    for b in 0..f.blocks.len() {
        // (a block nothing reaches never runs: a bounds check's panic once the check folded)
        if b < members.len() && members[b] || b < reach.len() && !reach[b] { continue; }
        // left only from the chain: the earliest exit's position
        let from = preds.get(b).and_then(|ps| ps.iter().map(|&p| at_of(p)).try_fold(u32::MAX, |m, k| k.map(|k| m.min(k))));
        if reads_temporary(b, &|v| from.is_some_and(|k| k != u32::MAX && def_at[v.0 as usize] <= k)) { refuse!("temporary-live-out"); }
    }
    // The back edge's own test (the last block's guard, after all of the iteration's work)
    // for the vector's last element is made after the vector loop, by `tail`: on into the
    // scalar loop, or out of it to where that test leaves -- when what the loop leaves to
    // reads none of its temporaries. Otherwise the vector loop always leaves at least one
    // element (that test's) to the scalar loop, which a rotated loop's head runs untested.
    let latch_exit = match f.blocks[last as usize].term {
        Term::Branch(_, t, e) => Some(if members[t as usize] { e } else { t }),
        _ => None,
    };
    let latch_exit = latch_exit.filter(|&x| !reads_temporary(x as usize, &|_| false));
    // That test (the last guard made) then counts one element more, the vector's last,
    // when it tests a recurrence a step ahead of the iteration's entry value.
    let mut tail = false;
    if latch_exit.is_some() {
        if zero_guards.len() > before_last.0 {
            let g = zero_guards.last_mut().unwrap();
            if counts.contains(&g.0) && g.1 <= -1 {
                g.1 += 1;
                tail = true;
            }
        } else if end_guards.len() > before_last.1 {
            let g = end_guards.last_mut().unwrap();
            let step = if walkers.contains(&g.0) { sz } else { 1 };
            if g.1 >= step {
                g.1 -= step;
                tail = true;
            }
        } else if lt_guards.len() > before_last.2 {
            let g = lt_guards.last_mut().unwrap();
            if g.1 >= 1 {
                g.1 -= 1;
                tail = true;
            }
        }
    }
    Some(Checks { tail })
}

/// Choose today's vector width and entry threshold; every legal plan has a shape.
fn cost(options: &relax_session::Options, p: &Plan<'_>) -> Shape {
    let lanes = 16 / p.sz;
    let shift = p.sz.trailing_zeros() as i64;
    // AVX2 (x64): an iteration takes two vectors per stream, side by side, which pair256
    // makes one 256-bit vector; one vector more when that many elements are left
    let use_cursors = options.target.starts_with("aarch64-") && p.kind != Lane::Byte;
    let pair = !p.loads.is_empty() && (use_cursors || (options.target.starts_with("x86_64-") && options.cpu.avx2 && p.kind != Lane::Byte));
    // Four independent chains hide reduction latency. Keep the live-vector budget
    // for dual reductions and for maps carrying a separate float index per chunk.
    let chunks = if !pair { 1 } else if p.sums.len() == 1 && p.wops.len() <= 12
        && !p.wops.iter().any(|w| matches!(w, WOp::Index(..))) { 4 } else { 2 };
    Shape { chunks, use_cursors, span: 16 * chunks as i64, lanes, shift }
}

/// Build the guards and vector blocks, preserving scalar allocation and block order.
fn emit(options: &relax_session::Options, f: &mut Func, p: Plan<'_>, checks: Checks, shape: Shape) {
    let Plan { head, members, slots, sv, loads, mut store, sums, row, wops, ordered_bounds, invariant_guards, indexed_nonnull,
        zero_guards, end_guards, lt_guards, last, sz, counts, walkers, ivs, .. } = p;
    let Checks { tail } = checks;
    let Shape { chunks, use_cursors, span, lanes, shift } = shape;
    // entry: one guard's run length against a vector's elements, so a short run (the common
    // entry of a loop over a few elements) goes to the scalar loop after two instructions;
    // guard: every check (any one failing also leaves for the scalar loop); then the vector loop
    let entry = f.blocks.len() as u32;
    let guard = entry + 1;
    let pos = f.blocks[head as usize].term_pos;
    let mut pre = Vec::new();
    let long = f.vreg(Cls::I);
    if let Some(&(p, oa, e, _)) = end_guards.first() {
        // bytes (an index: elements) left to `e`, `oa` of them ahead of the entry value
        let step = if walkers.contains(&p) { sz } else { 1 };
        let left = f.vreg(Cls::I);
        pre.push(Inst::IBin(IOp::Sub, U64_TY, left, e, p));
        pre.push(Inst::ICmpI(Cond::Ge, false, long, left, (lanes + oa / step) * step));
    } else if let Some(&(c, o)) = zero_guards.iter().find(|g| counts.contains(&g.0)) {
        pre.push(Inst::ICmpI(Cond::Ge, false, long, c, lanes + (-o).max(0)));
    } else if let Some(&(iv, o, nb, _)) = lt_guards.first() {
        let n = match nb {
            Bound::Reg(r) => r,
            Bound::Imm(k) => {
                let n = f.vreg(Cls::I);
                pre.push(Inst::Iconst(n, k));
                n
            }
        };
        let left = f.vreg(Cls::I);
        pre.push(Inst::IBin(IOp::Sub, U64_TY, left, n, iv));
        pre.push(Inst::ICmpI(Cond::Ge, false, long, left, lanes + o.max(0)));
    } else {
        pre.push(Inst::Iconst(long, 1));
    }
    let trip = f.vreg(Cls::I);
    let mut init = vec![Inst::Iconst(trip, -1)];
    let min_into = |f: &mut Func, init: &mut Vec<Inst>, trip: VReg, c: VReg| {
        let less = f.vreg(Cls::I);
        init.push(Inst::ICmp(Cond::Lt, false, less, c, trip));
        init.push(Inst::Sel(trip, less, c, trip));
    };
    let ok = f.vreg(Cls::I);
    init.push(Inst::Iconst(ok, 1));
    // `ok &= cond` for a compare of `a` with a constant / register
    let and_ok = |f: &mut Func, init: &mut Vec<Inst>, ok: VReg, i: Inst| {
        let _ = f;
        let (Inst::ICmp(_, _, c, ..) | Inst::ICmpI(_, _, c, ..)) = i else { unreachable!() };
        init.push(i);
        init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, c));
    };
    for (lo, hi) in ordered_bounds {
        let ordered = f.vreg(Cls::I);
        init.push(Inst::FCmp(Cond::Le, sz == 8, ordered, lo, hi));
        init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, ordered));
    }
    for (c, on_true) in invariant_guards {
        let pass = f.vreg(Cls::I);
        init.push(Inst::ICmpI(if on_true { Cond::Ne } else { Cond::Eq }, false, pass, c, 0));
        init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, pass));
    }
    // a counter tested after `-o` steps must have them to give
    for &(c, o) in &zero_guards {
        if !counts.contains(&c) { continue; }
        if o < 0 {
            let (enough, left) = (f.vreg(Cls::I), f.vreg(Cls::I));
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, c, -o));
            init.push(Inst::IBinI(IOp::Add, U64_TY, left, c, o));
            min_into(f, &mut init, trip, left);
        } else {
            min_into(f, &mut init, trip, c);
        }
    }
    // a pointer or index that reaches its end in whole elements (the scalar guard is `==`),
    // `oa` bytes (elements for an index) ahead of its entry value
    for &(p, oa, e, _) in &end_guards {
        let (step, sh) = if walkers.contains(&p) { (sz, shift) } else { (1, 0) };
        let (diff, cnt, rem, left) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let (ord, aligned, enough) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        init.push(Inst::IBin(IOp::Sub, U64_TY, diff, e, p));
        and_ok(f, &mut init, ok, Inst::ICmp(Cond::Le, false, ord, p, e));
        if step > 1 {
            init.push(Inst::IBinI(IOp::And, U64_TY, rem, diff, step - 1));
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Eq, false, aligned, rem, 0));
            init.push(Inst::IBinI(IOp::Shr, U64_TY, cnt, diff, sh));
        } else {
            init.push(Inst::Mov(cnt, diff));
        }
        let ahead = oa / step;
        if ahead > 0 {
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, cnt, ahead));
            init.push(Inst::IBinI(IOp::Sub, U64_TY, left, cnt, ahead));
            min_into(f, &mut init, trip, left);
        } else {
            min_into(f, &mut init, trip, cnt);
        }
    }
    // an index below its bound: the loop goes on for `bound - index - o` more elements
    for &(iv, o, nb, signed) in &lt_guards {
        let n = match nb {
            Bound::Reg(r) => r,
            Bound::Imm(k) => {
                let n = f.vreg(Cls::I);
                init.push(Inst::Iconst(n, k));
                n
            }
        };
        let (ord, avail, enough, left) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        if signed {
            // both non-negative: the signed order is the unsigned one
            let (any, hi, pos0) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            init.push(Inst::IBin(IOp::Or, U64_TY, any, iv, n));
            init.push(Inst::IBinI(IOp::Shr, U64_TY, hi, any, 63));
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Eq, false, pos0, hi, 0));
        }
        and_ok(f, &mut init, ok, Inst::ICmp(Cond::Le, false, ord, iv, n));
        init.push(Inst::IBin(IOp::Sub, U64_TY, avail, n, iv));
        if o > 0 {
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, avail, o));
            init.push(Inst::IBinI(IOp::Sub, U64_TY, left, avail, o));
            min_into(f, &mut init, trip, left);
        } else {
            min_into(f, &mut init, trip, avail);
        }
    }
    // A pointer guard may stop at zero. Cap the fast run before any pointer
    // wraps, even for RIR not originating from Rust's in-bounds pointer add (also a pointer
    // tested `o` bytes ahead of its entry value).
    for &p in &walkers {
        let ahead = zero_guards.iter().filter(|g| g.0 == p).map(|g| g.1).max().unwrap_or(0);
        let (until_zero, elems) = (f.vreg(Cls::I), f.vreg(Cls::I));
        init.push(Inst::INeg(U64_TY, until_zero, p));
        let from = if ahead > 0 {
            let (enough, left) = (f.vreg(Cls::I), f.vreg(Cls::I));
            and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, until_zero, ahead));
            init.push(Inst::IBinI(IOp::Sub, U64_TY, left, until_zero, ahead));
            left
        } else {
            until_zero
        };
        if sz > 1 {
            init.push(Inst::IBinI(IOp::Shr, U64_TY, elems, from, shift));
        } else {
            init.push(Inst::Mov(elems, from));
        }
        min_into(f, &mut init, trip, elems);
    }
    // Factor an invariant row index into the destination base once, in modular
    // byte arithmetic. Only the original scalar loop observes the unadjusted base.
    if let (Some(bias), Some((dst, _))) = (row, &mut store) {
        let (bytes, base) = (f.vreg(Cls::I), f.vreg(Cls::I));
        init.push(Inst::IBinI(IOp::Shl, U64_TY, bytes, bias, i64::from(dst.sh)));
        init.push(Inst::IBin(IOp::Add, U64_TY, base, dst.root, bytes));
        dst.root = base;
    }
    // the address of each stream's first element
    let mut eff: Vec<(Stream, VReg)> = Vec::new();
    let mut eff_scaled: Vec<(VReg, u8, VReg)> = Vec::new();
    let mut eff_of = |f: &mut Func, init: &mut Vec<Inst>, st: Stream| -> VReg {
        if let Some(e) = eff.iter().find(|e| e.0 == st) {
            return e.1;
        }
        let mut a = st.root;
        if let Some(iv) = st.iv {
            let t = match eff_scaled.iter().find(|x| x.0 == iv && x.1 == st.sh) {
                Some(x) => x.2,
                None => {
                    let t = f.vreg(Cls::I);
                    init.push(Inst::IBinI(IOp::Shl, U64_TY, t, iv, st.sh as i64));
                    eff_scaled.push((iv, st.sh, t));
                    t
                }
            };
            let u = f.vreg(Cls::I);
            init.push(Inst::IBin(IOp::Add, U64_TY, u, st.root, t));
            a = u;
        }
        if st.disp != 0 {
            let u = f.vreg(Cls::I);
            init.push(Inst::IBinI(IOp::Add, U64_TY, u, a, st.disp));
            a = u;
        }
        eff.push((st, a));
        a
    };
    // The stream increments by precisely one element on every scalar iteration.
    // Run at most the full elements before unsigned address wrap. At zero the
    // cap is zero, so the original iterator can leave without loading or storing.
    for &stream in &indexed_nonnull {
        let start = eff_of(f, &mut init, stream);
        let remaining = f.vreg(Cls::I);
        init.push(Inst::INeg(U64_TY, remaining, start));
        init.push(Inst::IBinI(IOp::Shr, U64_TY, remaining, remaining, shift));
        min_into(f, &mut init, trip, remaining);
    }
    let enough = f.vreg(Cls::I);
    and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Ge, false, enough, trip, lanes));
    // A store into a private stack slot and a load from any other pointer (or a load from
    // one and a store elsewhere) never overlap: no check between them
    let private = (store.is_some() && !loads.is_empty()).then(|| private_slots(f)).flatten();
    let apart = |a: VReg, b: VReg| private.as_ref().is_some_and(|(der, private)| {
        let of = |v: VReg| der.get(v.0 as usize).copied().unwrap_or(u32::MAX);
        let (x, y) = (of(a), of(b));
        x != y && [x, y].iter().any(|&s| s < u32::MAX - 1 && private[s as usize])
    });
    for l in loads.iter().map(|x| x.0) {
        let Some((dst, _)) = store else { break };
        if l == dst || apart(l.root, dst.root) { continue; }
        let d_eff = eff_of(f, &mut init, dst);
        let s_eff = eff_of(f, &mut init, l);
        let (distance, far, same, safe) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        // Only forward dependencies matter: loads precede the store and a
        // destination behind the source cannot overwrite a later input.
        init.push(Inst::IBin(IOp::Sub, U64_TY, distance, d_eff, s_eff));
        init.push(Inst::ICmpI(Cond::Ge, false, far, distance, span));
        init.push(Inst::ICmp(Cond::Eq, false, same, d_eff, s_eff));
        init.push(Inst::IBin(IOp::Or, U64_TY, safe, far, same));
        init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, safe));
    }
    // AArch64 paired Q loads/stores need one base with two immediate offsets.
    // Each indexed stream advances one element per scalar iteration (checked by plan).
    let mut cursors = Vec::new();
    if use_cursors {
        for st in loads.iter().map(|x| x.0).chain(store.map(|s| s.0)) {
            let base = Stream { disp: 0, ..st };
            if st.iv.is_some() && !cursors.iter().any(|&(s, _)| s == base) {
                let start = eff_of(f, &mut init, base);
                let cursor = f.vreg(Cls::I);
                init.push(Inst::Mov(cursor, start));
                cursors.push((base, cursor));
            }
        }
    }
    // the invariant scalars and constants in every lane, made in `at`: each goes into a vector
    // once, however many operations read it (each copy would hold a register across the loop)
    let invariants = |f: &mut Func, at: &mut Vec<Inst>| -> Vec<Option<VReg>> {
        let mut inv: Vec<Option<VReg>> = vec![None; wops.len()];
        for (k, w) in wops.iter().enumerate() {
            let made = match *w {
                WOp::Splat(r) => wops[..k].iter().position(|x| matches!(*x, WOp::Splat(q) if q == r)),
                WOp::Double(c) => wops[..k].iter().position(|x| matches!(*x, WOp::Double(d) if d == c)),
                WOp::Const(c) => wops[..k].iter().position(|x| matches!(*x, WOp::Const(d) if d == c)),
                _ => continue,
            };
            inv[k] = Some(match made {
                Some(j) => inv[j].expect("made before"),
                None => {
                    let v = f.vreg(Cls::V128);
                    let splat = match *w {
                        WOp::Double(_) | WOp::Splat(_) if sz == 8 => {
                            let bits = f.vreg(Cls::I);
                            let src = match *w {
                                WOp::Double(c) => Inst::Iconst(bits, c as i64),
                                WOp::Splat(r) if f.vregs[r.0 as usize] == Cls::I => Inst::Mov(bits, r),
                                WOp::Splat(r) => Inst::Conv(Conv::FToBits(true), bits, r),
                                _ => unreachable!(),
                            };
                            at.push(src);
                            Inst::VX(VX::Splat(VW::D), v, bits, bits)
                        }
                        WOp::Splat(r) => Inst::VSplat(v, r),
                        WOp::Const(c) => Inst::VConst(v, c),
                        _ => unreachable!(),
                    };
                    at.push(splat);
                    v
                }
            });
        }
        inv
    };
    // An exact integer progression can also be stepped in floating point. Check the
    // converted type and mantissa before making any floats. Leave headroom for the
    // unused high lanes of the last update (also for a pair with only one vector left).
    let arm = options.target.starts_with("aarch64-");
    let partials: Vec<Vec<VReg>> = sums.iter().map(|&(seed, reduction)| {
        let first = f.vreg(Cls::V128);
        if reduction.extremum() {
            // A numeric seed in every lane ignores an unordered sample with
            // x86 MIN/MAX(sample, accumulator). A NaN seed takes the original loop.
            let ordered = f.vreg(Cls::I);
            init.push(Inst::FCmp(Cond::Eq, sz == 8, ordered, seed, seed));
            init.push(Inst::IBin(IOp::And, U64_TY, ok, ok, ordered));
            if sz == 8 {
                let bits = f.vreg(Cls::I);
                init.push(Inst::Conv(Conv::FToBits(true), bits, seed));
                init.push(Inst::VX(VX::Splat(VW::D), first, bits, bits));
            } else { init.push(Inst::VSplat(first, seed)); }
        } else { init.push(Inst::VConst(first, reduction.identity_bits())); }
        let mut parts = vec![first];
        for _ in 1..chunks {
            let other = f.vreg(Cls::V128);
            init.push(if reduction.extremum() { Inst::Mov(other, first) } else { Inst::VConst(other, reduction.identity_bits()) });
            parts.push(other);
        }
        parts
    }).collect();
    let step = chunks as i64 * lanes;
    let mut index_init = Vec::new();
    let mut indices = Vec::new();
    let mut increment = None;
    for (k, w) in wops.iter().enumerate() {
        let WOp::Index(iv, off, it) = *w else { continue };
        let double = sz == 8;
        let exact = if double { 1u64 << 52 } else { 1u64 << 24 };
        let int_max = u64::MAX >> (64 - it.bits + u8::from(it.signed));
        let limit = exact.min(int_max) as i64 - (step - 1);
        // Avoid overflow even for an offset near i64::MAX. Both comparisons
        // are unsigned: negative starts and wrapped endpoints take the scalar loop.
        if off > limit {
            init.push(Inst::Iconst(ok, 0));
        } else {
            let last = limit - off;
            if !lt_guards.iter().any(|&(r, _, bound, _)| r == iv && matches!(bound, Bound::Imm(n) if (0..=last).contains(&n))) {
                let (in_range, upper, left, fits) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
                and_ok(f, &mut init, ok, Inst::ICmpI(Cond::Le, false, in_range, iv, last));
                init.push(Inst::Iconst(upper, last));
                init.push(Inst::IBin(IOp::Sub, U64_TY, left, upper, iv));
                and_ok(f, &mut init, ok, Inst::ICmp(Cond::Le, false, fits, trip, left));
            }
        }
        let mut values = Vec::new();
        for h in 0..chunks {
            let mut v = f.vreg(Cls::V128);
            for lane in 0..lanes {
                let delta = off.wrapping_add(h as i64 * lanes + lane);
                let idx = if delta == 0 { iv } else {
                    let idx = f.vreg(Cls::I);
                    index_init.push(Inst::IBinI(IOp::Add, U64_TY, idx, iv, delta));
                    idx
                };
                let x = f.vreg(if double { Cls::F64 } else { Cls::F32 });
                // The guarded integers fit in a signed word even for an unsigned source.
                index_init.push(Inst::Conv(Conv::IntToF(I64, double), x, idx));
                let out = if lane == 0 { v } else { f.vreg(Cls::V128) };
                if double {
                    let bits = f.vreg(Cls::I);
                    index_init.push(Inst::Conv(Conv::FToBits(true), bits, x));
                    index_init.push(if lane == 0 { Inst::VX(VX::FromLo64, out, bits, bits) }
                        else { Inst::VX(VX::Insert(VW::D, 1), out, v, bits) });
                } else {
                    index_init.push(if lane == 0 { Inst::VSplat(out, x) }
                        else { Inst::VInsert(out, v, lane as u8, x) });
                }
                v = out;
            }
            values.push(v);
        }
        if indices.is_empty() { indices.resize(wops.len(), None); }
        indices[k] = Some(values);
        increment.get_or_insert_with(|| {
            let inc = f.vreg(Cls::V128);
            if double {
                let bits = f.vreg(Cls::I);
                index_init.push(Inst::Iconst(bits, (step as f64).to_bits() as i64));
                index_init.push(Inst::VX(VX::Splat(VW::D), inc, bits, bits));
            } else {
                index_init.push(Inst::VConst(inc, (step as f32).to_bits()));
            }
            inc
        });
    }
    // a vector iteration of `n` vectors per stream (the n vectors of a value made one after
    // another, each operation's in a row) over the invariants `inv` (None: its own, made
    // first), stepping the streams by as many elements; per iteration the addresses of the
    // indexed streams
    let iteration = |f: &mut Func, n: usize, inv: Option<&[Option<VReg>]>| -> Vec<Inst> {
        let mut wide = Vec::new();
        let own;
        let inv = match inv {
            Some(inv) => inv,
            None => {
                own = invariants(f, &mut wide);
                &own
            }
        };
        let mut scaled: Vec<(VReg, u8, VReg)> = Vec::new();
        let mut bases: Vec<(VReg, VReg, u8, VReg)> = Vec::new();
        let mut addr_of = |f: &mut Func, wide: &mut Vec<Inst>, st: Stream| -> VReg {
            let Some(iv) = st.iv else { return st.root };
            if let Some(&(_, cursor)) = cursors.iter().find(|(base, _)| *base == Stream { disp: 0, ..st }) {
                return cursor;
            }
            if let Some(b) = bases.iter().find(|b| b.0 == st.root && b.1 == iv && b.2 == st.sh) {
                return b.3;
            }
            let t = match scaled.iter().find(|x| x.0 == iv && x.1 == st.sh) {
                Some(x) => x.2,
                None => {
                    let t = f.vreg(Cls::I);
                    wide.push(Inst::IBinI(IOp::Shl, U64_TY, t, iv, st.sh as i64));
                    scaled.push((iv, st.sh, t));
                    t
                }
            };
            let u = f.vreg(Cls::I);
            wide.push(Inst::IBin(IOp::Add, U64_TY, u, st.root, t));
            bases.push((st.root, iv, st.sh, u));
            u
        };
        let mut vectors: Vec<Vec<VReg>> = Vec::new();
        for (k, w) in wops.iter().enumerate() {
            if let Some(v) = inv[k] {
                vectors.push(vec![v; n]);
                continue;
            }
            if let Some(Some(values)) = indices.get(k) {
                vectors.push(values[..n].to_vec());
                continue;
            }
            if let WOp::SumFma(id, np, a, b) = *w {
                for (h, &acc) in partials[id][..n].iter().enumerate() {
                    wide.push(Inst::VFma(np, false, false, sz == 8, acc, vectors[a][h], vectors[b][h], acc));
                }
                vectors.push(Vec::new());
                continue;
            }
            if let WOp::SumUpdate(id, expr) = *w {
                let width = if sz == 8 { VW::D } else { VW::S };
                let reduction = sums[id].1;
                let op = reduction.vector(width, arm);
                for (h, &acc) in partials[id][..n].iter().enumerate() {
                    let x = vectors[expr][h];
                    let (a, b) = if reduction.extremum() { (x, acc) } else { (acc, x) };
                    wide.push(Inst::VX(op, acc, a, b));
                }
                vectors.push(Vec::new());
                continue;
            }
            if matches!(w, WOp::SumInput) { vectors.push(Vec::new()); continue; }
            let vs: Vec<VReg> = (0..n).map(|_| f.vreg(Cls::V128)).collect();
            for (h, &v) in vs.iter().enumerate() {
                match *w {
                    WOp::Load(st) => {
                        let a = addr_of(f, &mut wide, st);
                        wide.push(Inst::VLoad(v, a, (st.disp + 16 * h as i64) as i32));
                    }
                    WOp::Fma(np, na, a, b, c) => wide.push(Inst::VFma(np, na, false, sz == 8, v, vectors[a][h], vectors[b][h], vectors[c][h])),
                    WOp::Bin(o, a, b2) | WOp::Int(o, a, b2) => wide.push(Inst::VX(o, v, vectors[a][h], vectors[b2][h])),
                    WOp::Un(o, a) => wide.push(Inst::VX(o, v, vectors[a][h], vectors[a][h])),
                    WOp::Sel(m, a, b2) => wide.push(Inst::VSel(v, vectors[m][h], vectors[a][h], vectors[b2][h])),
                    WOp::Same(a, _) => wide.push(Inst::Mov(v, vectors[a][h])),
                    WOp::Splat(_) | WOp::Const(_) | WOp::Double(_) | WOp::Index(..) | WOp::SumInput | WOp::SumUpdate(..) | WOp::SumFma(..) => unreachable!("handled above"),
                }
            }
            vectors.push(vs);
        }
        if let Some((dst, value)) = store {
            let a = addr_of(f, &mut wide, dst);
            for h in 0..n {
                wide.push(Inst::VStore(a, (dst.disp + 16 * h as i64) as i32, vectors[value][h]));
            }
        }
        let n = n as i64;
        if let Some(inc) = increment.filter(|_| n == chunks as i64) {
            let add = VX::FAdd(if sz == 8 { VW::D } else { VW::S }, NanBits::Host);
            for &v in indices.iter().flatten().flatten() {
                wide.push(Inst::VX(add, v, v, inc));
            }
        }
        for &(_, cursor) in &cursors { wide.push(Inst::IBinI(IOp::Add, U64_TY, cursor, cursor, 16 * n)); }
        for &p in &walkers { wide.push(Inst::IBinI(IOp::Add, U64_TY, p, p, 16 * n)); }
        for &c in &counts { wide.push(Inst::IBinI(IOp::Sub, U64_TY, c, c, lanes * n)); }
        for &i in &ivs { wide.push(Inst::IBinI(IOp::Add, U64_TY, i, i, lanes * n)); }
        wide.push(Inst::IBinI(IOp::Sub, U64_TY, trip, trip, lanes * n));
        wide
    };
    // Keep invariants in the main loop's preferred width. The cleanup materializes its own.
    let inv = invariants(f, &mut init);
    let (mut one, unrolled) = if chunks > 1 {
        (iteration(f, 1, None), Some(iteration(f, chunks, Some(&inv))))
    } else {
        (iteration(f, 1, Some(&inv)), None)
    };
    // tail: the back edge's test of the vector's last element, its operands as they were
    // then (each root now, less the step it took since)
    let mut tested = Vec::new();
    let mut tail_term = None;
    let latch_targets = match f.blocks[last as usize].term {
        Term::Branch(_, t, e) => Some((t, e)),
        _ => None,
    };
    if let (true, Some((t, e))) = (tail, latch_targets) {
        let mut test = f.blocks[last as usize].insts.last().cloned().expect("a guard's test ends its block");
        let mut operands = Vec::new();
        for_uses(&test, |u| operands.push(u));
        let mut then: Vec<(VReg, VReg)> = Vec::new();
        for u in operands {
            let Sv::Addr(r, o) = sv[u.0 as usize] else { unreachable!("a guard tests recurrences and invariants") };
            let step = if walkers.contains(&r) { sz } else if ivs.contains(&r) { 1 } else if counts.contains(&r) { -1 } else { 0 };
            let w = if o == step {
                r
            } else {
                let w = f.vreg(Cls::I);
                tested.push(Inst::IBinI(IOp::Add, U64_TY, w, r, o - step));
                w
            };
            then.push((u, w));
        }
        let cond = f.vreg(Cls::I);
        let mut first = true;
        test.vregs_mut(|v| {
            if first {
                first = false;
                *v = cond;
            } else if let Some(&(_, w)) = then.iter().find(|x| x.0 == *v) {
                *v = w;
            }
        });
        tested.push(test);
        tail_term = Some(Term::Branch(cond, t, e));
    }
    // Only the vector path reaches this epilogue. Add the original scalar
    // seed exactly once, then resume the unchanged scalar loop or its exit.
    if !sums.is_empty() {
        for (&(scalar, reduction), parts) in sums.iter().zip(&partials) {
            let vector = parts[0];
            let double = sz == 8;
            if chunks > 1 {
                let width = if double { VW::D } else { VW::S };
                let op = reduction.combine().vector(width, arm);
                if chunks == 4 {
                    tested.push(Inst::VX(op, parts[0], parts[0], parts[2]));
                    tested.push(Inst::VX(op, parts[1], parts[1], parts[3]));
                }
                tested.push(Inst::VX(op, vector, vector, parts[1]));
            }
            let integer = matches!(reduction, Reduction::Integer(..));
            let cls = if integer { Cls::I } else if double { Cls::F64 } else { Cls::F32 };
            let total = f.vreg(cls);
            for lane in 0..lanes {
                let x = if lane == 0 { total } else { f.vreg(cls) };
                if double && integer {
                    tested.push(Inst::VX(VX::Extract(VW::D, lane as u8), x, vector, vector));
                } else if double {
                    let bits = f.vreg(Cls::I);
                    tested.push(Inst::VX(VX::Extract(VW::D, lane as u8), bits, vector, vector));
                    tested.push(Inst::Conv(Conv::BitsToF(true), x, bits));
                } else {
                    tested.push(Inst::VExtract(x, vector, lane as u8));
                }
                if lane != 0 { tested.push(reduction.scalar_combine(double, total, total, x)); }
            }
            tested.push(if reduction.extremum() { Inst::Mov(scalar, total) } else { reduction.scalar_combine(double, scalar, scalar, total) });
        }
        tail_term.get_or_insert(Term::Jump(head));
    }
    // The unrolled body consumes whole groups, then the cleanup consumes whole vectors.
    let mut made: Vec<(Vec<Inst>, Term)> = Vec::new();
    let at = entry + 2;
    match unrolled {
        None => {
            let after = if tail_term.is_some() { at + 1 } else { head };
            let again = f.vreg(Cls::I);
            one.push(Inst::ICmpI(Cond::Ge, false, again, trip, lanes));
            made.push((one, Term::Branch(again, at, after)));
        }
        Some(mut wide) => {
            // The vector entry guard guarantees at least one vector. After the
            // four-way body the cleanup can still have up to three vectors.
            let after = if tail_term.is_some() { at + 4 } else { head };
            let (first, again, rest) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            made.push((vec![Inst::ICmpI(Cond::Ge, false, first, trip, step)], Term::Branch(first, at + 1, at + 3)));
            wide.push(Inst::ICmpI(Cond::Ge, false, again, trip, step));
            made.push((wide, Term::Branch(again, at + 1, at + 2)));
            made.push((vec![Inst::ICmpI(Cond::Ge, false, rest, trip, lanes)], Term::Branch(rest, at + 3, after)));
            let done = if chunks == 4 {
                let more = f.vreg(Cls::I);
                one.push(Inst::ICmpI(Cond::Ge, false, more, trip, lanes));
                Term::Branch(more, at + 3, after)
            } else { Term::Jump(after) };
            made.push((one, done));
        }
    }
    if let Some(term) = tail_term {
        made.push((tested, term));
    }
    let ready = if index_init.is_empty() { at } else {
        let ready = at + made.len() as u32;
        made.push((index_init, Term::Jump(at)));
        ready
    };
    // the slots' addresses, made again ahead of the vector code
    for &(d, sl) in &slots {
        let a = f.vreg(Cls::I);
        for i in pre.iter_mut().chain(&mut init).chain(made.iter_mut().flat_map(|m| &mut m.0)) {
            i.vregs_mut(|v| if *v == d { *v = a });
        }
        pre.insert(0, Inst::SlotAddr(a, sl));
    }
    for (bi, block) in f.blocks.iter_mut().enumerate() {
        if bi >= members.len() || !members[bi] {
            block.term.map_succs(|s| if s == head { entry } else { s });
        }
    }
    f.blocks.push(Block { pos: vec![pos; pre.len()], insts: pre, term: Term::Branch(long, guard, head), term_pos: pos, count: -1.0 });
    f.blocks.push(Block { pos: vec![pos; init.len()], insts: init, term: Term::Branch(ok, ready, head), term_pos: pos, count: -1.0 });
    for (insts, term) in made {
        f.blocks.push(Block { pos: vec![pos; insts.len()], insts, term, term_pos: pos, count: -1.0 });
    }
    relax_backend::remark::loop_done();
}

/// One lane of a straight-line vector group: the expression a floating-point lane computes, with its loads
/// at addresses `root + disp`.
#[derive(Clone, PartialEq, Debug)]
enum LNode {
    Load { root: VReg, disp: i64 },
    Bin(FOp, Box<LNode>, Box<LNode>),
    Un(FUn, Box<LNode>),
    /// a value the same in every lane (read as it is at the group)
    Inv(VReg),
    /// a scalar constant (bits)
    K(u64),
}

struct LaneBlock<'a> {
    b: &'a Block,
    double: bool,
    constants: &'a FxHashMap<VReg, u64>,
    ndef: &'a [u32],
    nuse: &'a [u32],
}

impl LaneBlock<'_> {
    /// the last instruction before `before` that defines `v`
    fn def_before(&self, v: VReg, before: usize) -> Option<usize> {
        (0..before).rev().find(|k| {
            let mut d = false;
            for_defs(&self.b.insts[*k], |x| d |= x == v);
            d
        })
    }
    fn defined_in(&self, v: VReg, from: usize, to: usize) -> bool {
        (from..to.min(self.b.insts.len())).any(|k| {
            let mut d = false;
            for_defs(&self.b.insts[k], |x| d |= x == v);
            d
        })
    }
    /// the address `p + off` read at `at` as (root, offset): moves and constant steps of
    /// single-definition values are followed to the vreg the group's other addresses share
    fn address(&self, mut p: VReg, mut off: i64, at: usize) -> (VReg, i64) {
        let use_at = at;
        let mut at = at;
        for _ in 0..8 {
            let Some(k) = self.def_before(p, at) else { break };
            if self.ndef[p.0 as usize] != 1 {
                break;
            }
            let (x, step) = match self.b.insts[k] {
                Inst::IBinI(IOp::Add, it, _, x, c) if it.bits == 64 => (x, c),
                Inst::IBinI(IOp::Sub, it, _, x, c) if it.bits == 64 => match c.checked_neg() { Some(k) => (x, k), None => break },
                Inst::Mov(_, x) => (x, 0),
                _ => break,
            };
            // x must hold the same value at `at` as it did at the step
            if self.defined_in(x, k + 1, use_at) {
                break;
            }
            let Some(o) = off.checked_add(step) else { break };
            p = x;
            off = o;
            at = k;
        }
        (p, off)
    }
    /// The expression computing `v` as read at position `at`, and the positions of the
    /// instructions only it uses (they go when the group is vectorised).
    fn tree(&self, v: VReg, at: usize, used: &mut Vec<usize>, depth: u32) -> Option<LNode> {
        if depth > 6 {
            return None;
        }
        let leaf = |v: VReg| Some(if self.ndef[v.0 as usize] == 1 && self.constants.contains_key(&v) {
            LNode::K(self.constants[&v])
        } else { LNode::Inv(v) });
        let Some(k) = self.def_before(v, at) else { return leaf(v) };
        if self.ndef[v.0 as usize] != 1 || self.nuse[v.0 as usize] != 1 {
            return leaf(v);
        }
        let node = match self.b.insts[k] {
            Inst::Load(m, _, p, off) if m == if self.double { Mem::F64 } else { Mem::F32 } => {
                let (root, disp) = self.address(p, off as i64, k);
                i32::try_from(disp).ok()?;
                LNode::Load { root, disp }
            }
            Inst::Fconst(_, bits, w) if w == self.double => LNode::K(bits),
            Inst::FBin(op, w, _, a, b2) if w == self.double => {
                let x = self.tree(a, k, used, depth + 1)?;
                let y = self.tree(b2, k, used, depth + 1)?;
                LNode::Bin(op, Box::new(x), Box::new(y))
            }
            Inst::FUnary(op, w, _, a) if w == self.double => {
                if !matches!(op, FUn::Neg | FUn::Abs | FUn::Sqrt) {
                    return leaf(v);
                }
                let x = self.tree(a, k, used, depth + 1)?;
                LNode::Un(op, Box::new(x))
            }
            _ => return leaf(v),
        };
        used.push(k);
        Some(node)
    }
}

/// `b` is lane `k` of the lane-0 expression `a`: the same operations and invariants, loads
/// `delta` bytes further on.
fn lane_of(a: &LNode, b: &LNode, delta: i64) -> bool {
    match (a, b) {
        (LNode::Load { root: r0, disp: d0 }, LNode::Load { root: r1, disp: d1 }) => r0 == r1 && d0.checked_add(delta) == Some(*d1),
        (LNode::Bin(o0, x0, y0), LNode::Bin(o1, x1, y1)) => o0 == o1 && lane_of(x0, x1, delta) && lane_of(y0, y1, delta),
        (LNode::Un(o0, x0), LNode::Un(o1, x1)) => o0 == o1 && lane_of(x0, x1, delta),
        (LNode::Inv(v0), LNode::Inv(v1)) => v0 == v1,
        (LNode::K(_), LNode::K(_)) => true,
        _ => false,
    }
}

fn node_vregs(n: &LNode, out: &mut Vec<VReg>) {
    match n {
        LNode::Load { root, .. } => out.push(*root),
        LNode::Inv(v) => out.push(*v),
        LNode::Bin(_, x, y) => {
            node_vregs(x, out);
            node_vregs(y, out);
        }
        LNode::Un(_, x) => node_vregs(x, out),
        LNode::K(_) => {}
    }
}

/// Pack scalars without converting their values. The untyped insert/extract
/// instructions have 32-bit lanes, so doubles go through integer bit casts.
fn pack_scalars(f: &mut Func, dst: VReg, scalars: &[VReg], double: bool, out: &mut Vec<Inst>) {
    for (k, &s) in scalars.iter().enumerate() {
        if double {
            let bits = f.vreg(Cls::I);
            out.push(Inst::Conv(Conv::FToBits(true), bits, s));
            out.push(if k == 0 { Inst::VX(VX::Splat(VW::D), dst, bits, bits) }
                else { Inst::VX(VX::Insert(VW::D, k as u8), dst, dst, bits) });
        } else if k == 0 {
            out.push(Inst::VSplat(dst, s));
        } else {
            out.push(Inst::VInsert(dst, dst, k as u8, s));
        }
    }
}

fn emit_lanes(f: &mut Func, lanes: &[&LNode], width: VW, enter: &mut Vec<Inst>, body: &mut Vec<Inst>) -> VReg {
    let v = f.vreg(Cls::V128);
    let double = width == VW::D;
    match *lanes[0] {
        LNode::Load { root, disp } => body.push(Inst::VLoad(v, root, disp as i32)),
        LNode::Inv(s) => pack_scalars(f, v, &[s], double, enter),
        LNode::K(bits) => {
            if (!double || bits >> 32 == bits as u32 as u64) && lanes.iter().all(|n| matches!(n, LNode::K(b) if *b == bits)) {
                enter.push(Inst::VConst(v, bits as u32));
            } else {
                let scalars: Vec<_> = lanes.iter().map(|n| {
                    let LNode::K(bits) = n else { unreachable!() };
                    let s = f.vreg(if double { Cls::F64 } else { Cls::F32 });
                    enter.push(Inst::Fconst(s, *bits, double));
                    s
                }).collect();
                pack_scalars(f, v, &scalars, double, enter);
            }
        }
        LNode::Bin(op, ..) => {
            let children = |right: bool| lanes.iter().map(|n| {
                let LNode::Bin(_, a, b) = n else { unreachable!() };
                if right { b.as_ref() } else { a.as_ref() }
            }).collect::<Vec<_>>();
            let a = emit_lanes(f, &children(false), width, enter, body);
            let b = emit_lanes(f, &children(true), width, enter, body);
            body.push(Inst::VX(packed_float_op(op, width), v, a, b));
        }
        LNode::Un(op, _) => {
            let children: Vec<_> = lanes.iter().map(|n| {
                let LNode::Un(_, a) = n else { unreachable!() };
                a.as_ref()
            }).collect();
            let a = emit_lanes(f, &children, width, enter, body);
            let o = match op { FUn::Abs => VX::FAbs(width), FUn::Neg => VX::FNeg(width), _ => VX::FSqrt(width, NanBits::Host) };
            body.push(Inst::VX(o, v, a, a));
        }
    }
    v
}

/// Pack independent accumulator recurrences across lanes. Each lane keeps the
/// operand order and all the intermediate roundings of its original expression.
pub fn vectorize_lane_accumulators(options: &relax_session::Options, f: &mut Func) -> bool {
    if options.no_vectorize || relax_backend::stats::opt_off(options, "-slpacc") {
        return false;
    }
    let mut changed = false;
    // Each successful rewrite removes at least two scalar recurrences.
    while lane_accumulators_once(f) { changed = true; }
    changed
}

fn lane_accumulators_once(f: &mut Func) -> bool {
    let nv = f.vregs.len();
    let reach = relax_backend::regalloc::reachable(f);
    let mut ndef = vec![0u32; nv];
    let mut nuse = vec![0u32; nv];
    let mut constants = FxHashMap::default();
    let mut any_recurrence = false;
    for p in &f.params {
        ndef[p.0 as usize] += 1;
    }
    for (bi, b) in f.blocks.iter().enumerate() {
        if !reach[bi] {
            continue;
        }
        for i in &b.insts {
            for_defs(i, |d| ndef[d.0 as usize] += 1);
            for_uses(i, |u| nuse[u.0 as usize] += 1);
            if let Inst::Fconst(v, bits, _) = *i { constants.insert(v, bits); }
            any_recurrence |= matches!(i, Inst::FBin(FOp::Add | FOp::Sub | FOp::Mul | FOp::Min | FOp::Max | FOp::MinLt | FOp::MaxGt, ..));
        }
        let mut tu = Vec::new();
        relax_backend::regalloc::term_uses(&b.term, &mut tu);
        for u in tu {
            nuse[u.0 as usize] += 1;
        }
    }
    if !any_recurrence {
        return false;
    }
    let preds = relax_backend::regalloc::preds_of(f, &reach);
    let loops = relax_backend::regalloc::natural_loops(f, &reach, &preds, false);
    for (head, members) in &loops {
        let Some(chain) = linear_cycle(f, *head, members, &preds) else { continue };
        if *head == 0 || chain.iter().any(|&b| f.blocks[b as usize].insts.iter().any(crate::opt::is_mem_effect_pub)) { continue; }
        if preds[*head as usize].iter().any(|&p| !members[p as usize]
            && matches!(f.blocks[p as usize].term, Term::Invoke(_, unwind) if unwind == *head)) { continue; }
        let mut loop_defs = FxHashSet::default();
        for &bi in &chain {
            for i in &f.blocks[bi as usize].insts { for_defs(i, |x| { loop_defs.insert(x); }); }
        }
        for &bi in &chain {
            let bi = bi as usize;
            if let Some(plan) = lane_group(f, bi, &ndef, &nuse, members, &loop_defs, &constants) {
                apply_lane_group(f, *head, members, &preds, bi, plan);
                return true;
            }
        }
    }
    false
}

struct LaneGroup {
    /// The accumulators in load-address order.
    accs: Vec<VReg>,
    double: bool,
    op: FOp,
    acc_left: bool,
    trees: Vec<LNode>,
    /// instructions to remove from the block, ascending
    gone: Vec<usize>,
}

fn lane_group(f: &Func, bi: usize, ndef: &[u32], nuse: &[u32], members: &[bool], loop_defs: &FxHashSet<VReg>, constants: &FxHashMap<VReg, u64>) -> Option<LaneGroup> {
    let b = &f.blocks[bi];
    // candidates: acc = acc op expr (through a temporary and a move, or directly)
    struct Cand {
        acc: VReg,
        double: bool,
        op: FOp,
        acc_left: bool,
        tree: LNode,
        gone: Vec<usize>,
    }
    let mut cands: Vec<Cand> = Vec::new();
    for (i, ins) in b.insts.iter().enumerate() {
        let Inst::FBin(op, double, t, x, y) = *ins else { continue };
        if op == FOp::Div { continue; }
        let lb = LaneBlock { b, ndef, nuse, double, constants };
        // the accumulator: an operand defined more than once whose update this is
        for (acc, other, acc_left) in [(x, y, true), (y, x, false)] {
            if ndef[acc.0 as usize] < 2 || acc == other {
                continue;
            }
            let mut gone = vec![i];
            if t == acc {
                // direct
            } else {
                if ndef[t.0 as usize] != 1 || nuse[t.0 as usize] != 1 {
                    continue;
                }
                let Some(mk) = (i + 1..b.insts.len()).find(|k| matches!(b.insts[*k], Inst::Mov(d, s) if d == acc && s == t)) else { continue };
                gone.push(mk);
            }
            let mut used = Vec::new();
            let Some(tree) = lb.tree(other, i, &mut used, 0) else { continue };
            // Invariant leaves are splatted on entry, including a value with
            // multiple definitions outside the loop. A loop-defined leaf is a
            // dependency on another lane, or an expression we could not pack.
            fn invariant_leaves(n: &LNode, defs: &FxHashSet<VReg>) -> bool {
                match n {
                    LNode::Inv(v) => !defs.contains(v),
                    LNode::Bin(_, a, b) => invariant_leaves(a, defs) && invariant_leaves(b, defs),
                    LNode::Un(_, a) => invariant_leaves(a, defs),
                    _ => true,
                }
            }
            if !invariant_leaves(&tree, loop_defs) { continue; }
            let mut vs = Vec::new();
            node_vregs(&tree, &mut vs);
            if vs.contains(&acc) {
                continue;
            }
            gone.extend(used);
            gone.sort_unstable();
            gone.dedup();
            cands.push(Cand { acc, double, op, acc_left, tree, gone });
            break;
        }
    }
    'lead: for c0 in &cands {
        let double = c0.double;
        let width = if double { 2 } else { 4 };
        let lb = LaneBlock { b, ndef, nuse, double, constants };
        let mut lanes = vec![c0];
        for k in 1..width {
            let delta = k * if double { 8 } else { 4 };
            let next = cands.iter().find(|c| c.double == double && c.op == c0.op && c.acc_left == c0.acc_left
                && lanes.iter().all(|l| l.acc != c.acc) && lane_of(&c0.tree, &c.tree, delta));
            match next {
                Some(c) => lanes.push(c),
                None => continue 'lead,
            }
        }
        let accs: Vec<_> = lanes.iter().map(|c| c.acc).collect();
        let mut gone: Vec<usize> = lanes.iter().flat_map(|l| l.gone.iter().copied()).collect();
        gone.sort_unstable();
        gone.dedup();
        if gone.len() != lanes.iter().map(|l| l.gone.len()).sum::<usize>() {
            continue;
        }
        let first = gone[0];
        let last = *gone.last().unwrap();
        // the vector goes where the last lane finishes: nothing between may write memory or
        // redefine a value the group reads
        let mut vs = Vec::new();
        node_vregs(&c0.tree, &mut vs);
        if vs.iter().any(|v| lb.defined_in(*v, first, last + 1)) {
            continue;
        }
        // the accumulators are touched in the loop only by their updates
        let mut touched = false;
        for (mi, m) in members.iter().enumerate() {
            if !*m {
                continue;
            }
            for (k, ins) in f.blocks[mi].insts.iter().enumerate() {
                let in_group = mi == bi && gone.binary_search(&k).is_ok();
                let mut u = 0;
                let mut d = 0;
                for_uses(ins, |x| u += accs.contains(&x) as u32);
                for_defs(ins, |x| d += accs.contains(&x) as u32);
                if !in_group && (u > 0 || d > 0) {
                    touched = true;
                }
            }
            let mut tu = Vec::new();
            relax_backend::regalloc::term_uses(&f.blocks[mi].term, &mut tu);
            touched |= tu.iter().any(|x| accs.contains(x));
        }
        if touched {
            continue;
        }
        return Some(LaneGroup { accs, double, op: c0.op, acc_left: c0.acc_left, trees: lanes.iter().map(|c| c.tree.clone()).collect(), gone });
    }
    None
}

/// Follow the incoming scalar values back along their common entry path.
fn uniform_lane_bits(f: &Func, preds: &[Vec<u32>], mut block: u32, accs: &[VReg], double: bool) -> Option<u32> {
    let mut lanes: Vec<_> = accs.iter().copied().map(Some).collect();
    let mut bits = None;
    for _ in 0..f.blocks.len() {
        for i in f.blocks[block as usize].insts.iter().rev() {
            for lane in &mut lanes {
                let Some(v) = *lane else { continue };
                let mut defines = false;
                for_defs(i, |d| defines |= d == v);
                if defines {
                    match *i {
                        Inst::Mov(_, x) => *lane = Some(x),
                        Inst::Fconst(_, b, w) if w == double && (!w || b >> 32 == b as u32 as u64) && bits.is_none_or(|k| k == b as u32) => {
                            bits = Some(b as u32);
                            *lane = None;
                        }
                        _ => return None,
                    }
                }
            }
            if lanes.iter().all(Option::is_none) { return bits; }
        }
        let [prev] = preds[block as usize].as_slice() else { break };
        block = *prev;
    }
    None
}

/// One bit per scalar. Propagate reads-before-def backwards to find which
/// lanes each exit needs, including through joins and through the next loop.
fn live_accumulators(f: &Func, preds: &[Vec<u32>], accs: &[VReg]) -> Vec<u8> {
    let bit = |v| accs.iter().position(|&a| a == v).map_or(0, |k| 1u8 << k);
    let mut live = vec![0u8; f.blocks.len()];
    let mut kill = vec![0u8; f.blocks.len()];
    let mut work = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in &b.insts {
            for_uses(i, |x| live[bi] |= bit(x) & !kill[bi]);
            for_defs(i, |x| kill[bi] |= bit(x));
        }
        let mut uses = Vec::new();
        relax_backend::regalloc::term_uses(&b.term, &mut uses);
        for x in uses { live[bi] |= bit(x) & !kill[bi]; }
        if live[bi] != 0 { work.push(bi); }
    }
    while let Some(bi) = work.pop() {
        for &p in &preds[bi] {
            let p = p as usize;
            let incoming = live[bi] & !kill[p] & !live[p];
            if incoming != 0 { live[p] |= incoming; work.push(p); }
        }
    }
    live
}

fn apply_lane_group(f: &mut Func, head: u32, members: &[bool], preds: &[Vec<u32>], bi: usize, g: LaneGroup) {
    let pos = f.blocks[bi].pos[*g.gone.last().unwrap()];
    // the vector accumulator and the vector the group adds
    let va = f.vreg(Cls::V128);
    let mut ins: Vec<Inst> = Vec::new();
    let mut invariants = Vec::new();
    let width = if g.double { VW::D } else { VW::S };
    let x = emit_lanes(f, &g.trees.iter().collect::<Vec<_>>(), width, &mut invariants, &mut ins);
    let o = packed_float_op(g.op, width);
    let live = live_accumulators(f, preds, &g.accs);
    ins.push(if g.acc_left { Inst::VX(o, va, va, x) } else { Inst::VX(o, va, x, va) });
    // remove the scalar lanes, add the vector at the last one's place
    let at = *g.gone.last().unwrap();
    let b = &mut f.blocks[bi];
    let mut keep_insts = Vec::with_capacity(b.insts.len());
    let mut keep_pos = Vec::with_capacity(b.insts.len());
    for (k, (i, p)) in b.insts.iter().zip(b.pos.iter()).enumerate() {
        if k == at {
            for v in ins.drain(..) {
                keep_insts.push(v);
                keep_pos.push(pos);
            }
        }
        if g.gone.binary_search(&k).is_err() {
            keep_insts.push(i.clone());
            keep_pos.push(*p);
        }
    }
    b.insts = keep_insts;
    b.pos = keep_pos;
    // entering the loop: the accumulators into the vector
    for &p in &preds[head as usize] {
        if members[p as usize] { continue; }
        let mut enter = if let Some(bits) = uniform_lane_bits(f, preds, p, &g.accs, g.double) {
            vec![Inst::VConst(va, bits)]
        } else {
            let mut pack = Vec::new();
            pack_scalars(f, va, &g.accs, g.double, &mut pack);
            pack
        };
        enter.extend_from_slice(&invariants);
        let tp = f.blocks[head as usize].term_pos;
        if matches!(f.blocks[p as usize].term, Term::Jump(_)) {
            let preheader = &mut f.blocks[p as usize];
            preheader.pos.extend(std::iter::repeat(tp).take(enter.len()));
            preheader.insts.extend(enter);
        } else {
            let nb = f.blocks.len() as u32;
            f.blocks.push(Block { pos: vec![tp; enter.len()], insts: enter, term: Term::Jump(head), term_pos: tp, count: -1.0 });
            f.blocks[p as usize].term.map_succs(|s| if s == head { nb } else { s });
        }
    }
    // leaving it: back out of the vector on every exit edge
    let nbl = members.len();
    for u in 0..nbl {
        if !members[u] {
            continue;
        }
        let exits: Vec<u32> = f.blocks[u].term.succs().filter(|s| !members.get(*s as usize).copied().unwrap_or(false)).collect();
        for x in exits {
            let mut leave = Vec::new();
            for (l, &dst) in g.accs.iter().enumerate() {
                if live[x as usize] & (1 << l) == 0 { continue; }
                if g.double {
                    let bits = f.vreg(Cls::I);
                    leave.push(Inst::VX(VX::Extract(VW::D, l as u8), bits, va, va));
                    leave.push(Inst::Conv(Conv::BitsToF(true), dst, bits));
                } else { leave.push(Inst::VExtract(dst, va, l as u8)); }
            }
            if leave.is_empty() { continue; }
            let nb = f.blocks.len() as u32;
            let tp = f.blocks[u].term_pos;
            f.blocks.push(Block { pos: vec![tp; leave.len()], insts: leave, term: Term::Jump(x), term_pos: tp, count: -1.0 });
            f.blocks[u].term.map_succs(|s| if s == x { nb } else { s });
        }
    }
}

/// The stack slots no pointer reaches but those made from their own address: per value the slot
/// it points into (`slot_derivation`: u32::MAX none, u32::MAX - 1 several), and per slot whether
/// its address (and what is computed from it) goes only into loads', stores' and copies'
/// addresses and pure arithmetic -- never stored, returned, mixed with another slot's, a call's
/// argument or an effect's operand. None when the derivation does not settle.
pub(crate) fn private_slots(f: &Func) -> Option<(Vec<u32>, Vec<bool>)> {
    let (der, esc) = crate::opt::slot_derivation(f)?;
    let mut private: Vec<bool> = esc.iter().map(|e| !e).collect();
    for b in &f.blocks {
        for i in &b.insts {
            if let Inst::VStore(_, _, v) | Inst::VStoreX(_, _, _, _, v) = i {
                // A vector can publish packed address bits just like a scalar store.
                if let Some(p) = private.get_mut(der[v.0 as usize] as usize) { *p = false; }
            }
            let access = matches!(i, Inst::Store(..) | Inst::StoreX(..) | Inst::VStore(..) | Inst::VStoreX(..) | Inst::Copy(..));
            if access || !relax_backend::passes::is_mem_effect(i) {
                continue;
            }
            for_uses(i, |v| {
                if let Some(&s) = der.get(v.0 as usize).filter(|s| **s < u32::MAX - 1) {
                    private[s as usize] = false;
                }
            });
        }
    }
    Some((der, private))
}

/// The blocks of the loop at `head` as one cycle from it, each entered only from the one before
/// (the head also from outside) and leaving the loop at most by its guard; None when the body
/// has other control flow.
fn linear_cycle(f: &Func, head: u32, members: &[bool], preds: &[Vec<u32>]) -> Option<Vec<u32>> {
    let mut chain = Vec::new();
    let mut bi = head;
    loop {
        if chain.contains(&bi) {
            if bi != head { return None; }
            break;
        }
        if bi != head && preds[bi as usize].iter().any(|p| !members[*p as usize]) {
            return None;
        }
        chain.push(bi);
        let inside: Vec<_> = f.blocks[bi as usize].term.succs().filter(|s| members.get(*s as usize).copied().unwrap_or(false)).collect();
        if inside.len() != 1 || !matches!(f.blocks[bi as usize].term, Term::Jump(_) | Term::Branch(..)) {
            return None;
        }
        bi = inside[0];
    }
    (chain.len() == members.iter().filter(|x| **x).count()).then_some(chain)
}

/// An instruction that may run where the code did not ask for it: one result, no memory access,
/// no trap (float arithmetic does not trap; integer division does).
fn speculatable(i: &Inst) -> bool {
    match i {
        Inst::Mov(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::SlotAddr(..) | Inst::FBin(..) | Inst::FUnary(..) | Inst::FCmp(..) | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::Sel(..) => true,
        Inst::IBin(op, ..) | Inst::IBinI(op, ..) => matches!(op, IOp::Add | IOp::Sub | IOp::Mul | IOp::And | IOp::Or | IOp::Xor | IOp::Shl | IOp::Shr),
        Inst::Conv(c, ..) => matches!(c, Conv::FToBits(_) | Conv::BitsToF(_) | Conv::IntToInt(_)),
        _ => false,
    }
}

/// Whether the loop at `head` could be a stream map but for branches that pick values: one store,
/// no calls or other writes, and some branch inside it whose two ways both stay in the loop.
fn value_branch_loop(f: &Func, head: u32, members: &[bool], fast_sums: bool) -> bool {
    let mut stores = 0;
    let mut inner = false;
    for (bi, b) in f.blocks.iter().enumerate() {
        if !members.get(bi).copied().unwrap_or(false) { continue; }
        for i in &b.insts {
            match i {
                Inst::Store(Mem::Int(1, false) | Mem::Int(4, _) | Mem::F32, ..) => stores += 1,
                Inst::Load(..) => {}
                i if speculatable(i) => {}
                _ => return false,
            }
        }
        if let Term::Branch(_, t, e) = b.term {
            inner |= t != e && t != head && e != head && members.get(t as usize).copied().unwrap_or(false) && members.get(e as usize).copied().unwrap_or(false);
        }
    }
    inner && (stores == 1 || fast_sums && stores == 0)
}

/// Folds each value branch of the loop at `head` into its block: a block ending in `branch c`
/// to one or two arms (blocks of `speculatable` instructions entered from it alone, both going
/// on to one join) runs both arms and picks the values they leave with `Sel(c, ..)`, then
/// jumps to the join, which joins it when it has no other way in. Repeated until no branch of
/// that shape is left. The arms' copies of a value one or both define (or that has definitions
/// elsewhere) are fresh registers, so each such value gets one definition, the select. Returns
/// whether anything folded.
fn fold_value_branches(f: &mut Func, head: u32, members: &[bool]) -> bool {
    let mut members = members.to_vec();
    let mut folded = false;
    loop {
        let n = f.blocks.len();
        let mut npred = vec![0u32; n];
        for b in &f.blocks {
            for t in b.term.succs() {
                npred[t as usize] += 1;
            }
        }
        let mut ndef = vec![0u32; f.vregs.len()];
        for p in &f.params {
            ndef[p.0 as usize] += 1;
        }
        for b in &f.blocks {
            for i in &b.insts {
                for_defs(i, |d| ndef[d.0 as usize] += 1);
            }
        }
        let inside = |b: u32| members.get(b as usize).copied().unwrap_or(false);
        // an arm: entered from its branch alone, speculatable, going on to one block
        let arm = |x: u32| -> Option<u32> {
            let b = &f.blocks[x as usize];
            match b.term {
                Term::Jump(j) if inside(x) && x != head && npred[x as usize] == 1 && b.insts.iter().all(speculatable) => Some(j),
                _ => None,
            }
        };
        let mut step: Option<(u32, VReg, Option<u32>, Option<u32>, u32)> = None; // (block, c, arm when c, arm when !c, join)
        for bi in 0..n as u32 {
            if !inside(bi) { continue; }
            let Term::Branch(c, t, e) = f.blocks[bi as usize].term else { continue };
            if t == e || !inside(t) || !inside(e) { continue; }
            step = match (arm(t), arm(e)) {
                (Some(j), Some(k)) if j == k && t != e => Some((bi, c, Some(t), Some(e), j)),
                (Some(j), _) if j == e => Some((bi, c, Some(t), None, e)),
                (_, Some(k)) if k == t => Some((bi, c, None, Some(e), t)),
                _ => None,
            };
            if step.is_some() { break; }
        }
        let Some((bi, c, when_c, when_not, join)) = step else { break };
        folded = true;
        let arms: Vec<u32> = when_c.iter().chain(when_not.iter()).copied().collect();
        // the values the arms define that get fresh copies in them and a select after
        let mut picked: Vec<VReg> = Vec::new();
        let mut in_arm: Vec<(u32, VReg)> = Vec::new();
        for &a in &arms {
            for i in &f.blocks[a as usize].insts {
                for_defs(i, |d| {
                    if !in_arm.contains(&(a, d)) { in_arm.push((a, d)); }
                });
            }
        }
        for &(a, d) in &in_arm {
            let both = in_arm.iter().any(|&(b, e)| b != a && e == d);
            if (both || ndef[d.0 as usize] > 1) && !picked.contains(&d) { picked.push(d); }
        }
        let mut insts = std::mem::take(&mut f.blocks[bi as usize].insts);
        let mut pos = std::mem::take(&mut f.blocks[bi as usize].pos);
        let term_pos = f.blocks[bi as usize].term_pos;
        // the branch's condition, kept when an arm redefines it
        let cond = if picked.contains(&c) {
            let k = f.vreg(f.vregs[c.0 as usize]);
            insts.push(Inst::Mov(k, c));
            pos.push(term_pos);
            k
        } else {
            c
        };
        // each arm's last copy of each picked value
        let mut last: Vec<(u32, VReg, VReg)> = Vec::new();
        for &a in &arms {
            let body = std::mem::take(&mut f.blocks[a as usize].insts);
            let at = std::mem::take(&mut f.blocks[a as usize].pos);
            let mut cur: Vec<(VReg, VReg)> = Vec::new();
            for (i, p) in body.into_iter().zip(at) {
                let mut d = None;
                for_defs(&i, |x| d = Some(x));
                let d = d.expect("a speculatable instruction has one result");
                let nd = if picked.contains(&d) { f.vreg(f.vregs[d.0 as usize]) } else { d };
                let mut j = i;
                let mut first = true;
                j.vregs_mut(|v| {
                    if first {
                        first = false;
                        *v = nd;
                    } else if let Some(&(_, w)) = cur.iter().find(|x| x.0 == *v) {
                        *v = w;
                    }
                });
                if nd != d {
                    cur.retain(|x| x.0 != d);
                    cur.push((d, nd));
                }
                insts.push(j);
                pos.push(p);
            }
            for (d, w) in cur {
                last.push((a, d, w));
            }
            f.blocks[a as usize].term = Term::Unreachable;
            members[a as usize] = false;
        }
        let value = |a: Option<u32>, d: VReg| a.and_then(|a| last.iter().find(|x| x.0 == a && x.1 == d)).map_or(d, |x| x.2);
        for &d in &picked {
            insts.push(Inst::Sel(d, cond, value(when_c, d), value(when_not, d)));
            pos.push(term_pos);
        }
        let b = &mut f.blocks[bi as usize];
        b.insts = insts;
        b.pos = pos;
        b.term = Term::Jump(join);
        // the join, entered from this block alone now, joins it
        let mut to = join;
        while to != head && members.get(to as usize).copied().unwrap_or(false) && to != bi && f.blocks.iter().map(|b| b.term.succs().filter(|s| *s == to).count()).sum::<usize>() == 1 {
            let tail = std::mem::replace(&mut f.blocks[to as usize], Block { insts: Vec::new(), pos: Vec::new(), term: Term::Unreachable, term_pos: 0, count: -1.0 });
            let b = &mut f.blocks[bi as usize];
            b.insts.extend(tail.insts);
            b.pos.extend(tail.pos);
            b.term = tail.term;
            b.term_pos = tail.term_pos;
            members[to as usize] = false;
            match b.term {
                Term::Jump(j) => to = j,
                _ => break,
            }
        }
    }
    folded
}


#[cfg(test)]
mod double_tree_tests {
    use super::*;

    #[test]
    fn repeated_stack_field_is_one_packed_input() {
        for (off, write) in [(0, false), (8, false), (0, true)] {
            let mut f = Func::new("stack_input".into(), 0);
            let slot = f.slot(16, 8);
            let [p, q] = std::array::from_fn(|_| f.vreg(Cls::I));
            let x = f.vreg(Cls::F64);
            f.params.push(x);
            f.block();
            f.blocks[0].insts.extend([Inst::SlotAddr(p, slot), Inst::Store(Mem::F64, p, 0, x), Inst::Store(Mem::F64, p, 8, x)]);
            let mut roots = vec![];
            for (base, off) in [(p, 0), (q, off)] {
                let mut v = f.vreg(Cls::F64);
                if base == q {
                    if write {
                        f.blocks[0].insts.push(Inst::Store(Mem::F64, p, 0, roots[0]));
                    }
                    f.blocks[0].insts.push(Inst::SlotAddr(q, slot));
                }
                f.blocks[0].insts.push(Inst::Load(Mem::F64, v, base, off));
                for _ in 0..12 {
                    let d = f.vreg(Cls::F64);
                    f.blocks[0].insts.push(Inst::FUnary(FUn::Sqrt, true, d, v));
                    v = d;
                }
                roots.push(v);
            }
            let d = f.vreg(Cls::F64);
            f.blocks[0].insts.push(Inst::FBin(FOp::Sub, true, d, roots[0], roots[1]));
            f.blocks[0].term = Term::Ret(vec![d]);
            f.rets.push(Cls::F64);
            f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
            f.verify().unwrap();
            assert_eq!(pack_double_trees(&relax_session::Options::default(), &mut f), !write);
            f.verify().unwrap();
            assert_eq!(f.blocks[0].insts.iter().any(|i| matches!(i, Inst::VX(VX::Splat(VW::D), ..))), off == 0 && !write);
        }
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    fn run_packed_fields(f: &Func, width: VW, lanes: usize) {
        use relax_backend::standalone::{emit, Alloc};
        let code = emit(&relax_session::Options::default(), f, Alloc::Thorough, &|_| None).unwrap();
        macro_rules! compare {
            ($float:ty, $bits:ty, $nan:expr, $snan:expr) => {{
                let raw: &[$bits] = &[0, (-0.0 as $float).to_bits(), 1, <$float>::INFINITY.to_bits(),
                    <$float>::NEG_INFINITY.to_bits(), $nan, $snan];
                // The verified function takes a record pointer and one scalar, returns
                // the last selected lane, and reads/writes only fields 1 through lanes.
                let run: relax_backend::host_fn_ptr!(fn(*mut $float, $float) -> $float) =
                    unsafe { std::mem::transmute(code.code.ptr()) };
                for i in 0..raw.len() {
                    for &p in raw {
                        let pivot = <$float>::from_bits(p);
                        let mut record: [$float; 6] = std::array::from_fn(|j| <$float>::from_bits(raw[(i+j) % raw.len()]));
                        let mut expected = record;
                        for x in &mut expected[1..=lanes] {
                            let a = std::hint::black_box(*x);
                            *x = if a != pivot { a.min(std::hint::black_box(pivot)) } else { a };
                        }
                        let ret = unsafe { run(record.as_mut_ptr(), pivot) };
                        assert_eq!(record.map(<$float>::to_bits), expected.map(<$float>::to_bits));
                        assert_eq!(ret.to_bits(), expected[lanes].to_bits());
                    }
                }
            }};
        }
        if width == VW::D { compare!(f64, u64, 0x7ff8_0000_0000_1234, 0xfff0_0000_0000_0117); }
        else { compare!(f32, u32, 0x7fc0_1234, 0xff80_0117); }
    }

    #[test]
    fn contiguous_fields_keep_masks_and_access_width() {
        for (width, n) in [(VW::S, 2), (VW::S, 4), (VW::D, 2)] {
            let double = width == VW::D;
            let cls = if double { Cls::F64 } else { Cls::F32 };
            let mem = if double { Mem::F64 } else { Mem::F32 };
            let mut f = Func::new("fields".into(), 0);
            let base = f.vreg(Cls::I);
            let pivot = f.vreg(cls);
            f.params.extend([base, pivot]);
            f.block();
            let offset = |i: usize| (i as i32 + 1) * (width.bits() as i32 / 8);
            let mut values = Vec::new();
            for i in 0..n {
                let v = f.vreg(cls);
                f.blocks[0].insts.push(Inst::Load(mem, v, base, offset(i)));
                values.push(v);
            }
            let mut outputs = Vec::new();
            for &v in &values {
                let m = f.vreg(Cls::I);
                let d = f.vreg(cls);
                let t = f.vreg(cls);
                f.blocks[0].insts.extend([
                    Inst::FCmp(Cond::Ne, double, m, v, pivot),
                    Inst::FBin(FOp::Min, double, t, v, pivot),
                    Inst::Sel(d, m, t, v),
                ]);
                outputs.push(d);
            }
            let start = f.blocks[0].insts.len();
            for (i, &v) in outputs.iter().enumerate() {
                f.blocks[0].insts.push(Inst::Store(mem, base, offset(i), v));
            }
            f.blocks[0].term = Term::Ret(vec![outputs[n - 1]]);
            f.rets.push(cls);
            f.blocks[0].pos = vec![0; f.blocks[0].insts.len()];
            let mut interrupted = f.clone();
            interrupted.blocks[0].insts.insert(start, Inst::FpEnv(false, base));
            interrupted.blocks[0].pos.push(0);
            assert!(!pack_field_stores(&mut interrupted), "environment barrier");
            let mut overwritten = f.clone();
            overwritten.blocks[0].insts.insert(start, Inst::Mov(pivot, values[0]));
            overwritten.blocks[0].pos.push(0);
            assert!(!pack_field_stores(&mut overwritten), "old comparison operand");
            assert!(pack_field_stores(&mut f));
            f.verify().unwrap();
            let insts = &f.blocks[0].insts;
            assert!(insts.iter().any(|i| matches!(i, Inst::VX(VX::FCmp(Cond::Ne, w), ..) if *w == width)));
            assert!(insts.iter().any(|i| matches!(i, Inst::VX(VX::FMinNum(w), ..) if *w == width)));
            assert!(insts.iter().any(|i| matches!(i, Inst::VSel(..))));
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            run_packed_fields(&f, width, n);
            let full = n as u32 * width.bits() == 128;
            assert_eq!(insts.iter().filter(|i| matches!(i, Inst::VLoad(..) | Inst::VStore(..))).count(), if full { 2 } else { 0 });
            assert_eq!(insts.iter().filter(|i| matches!(i, Inst::Load(Mem::Int(8, false), ..) | Inst::Store(Mem::Int(8, false), ..))).count(), if full { 0 } else { 2 });
        }
    }

    #[test]
    fn pack_independent_arithmetic_only() {
        for (dependent, store) in [(false, false), (true, false), (false, true)] {
            let mut f = Func::new("double_tree".into(), 0);
            let (x, y, p) = (f.vreg(Cls::F64), f.vreg(Cls::F64), f.vreg(Cls::I));
            f.params.extend([x, y, p]);
            f.block();
            let mut result = Vec::new();
            for input in [x, y] {
                let mut v = if dependent && input == y { result[0] } else { input };
                for _ in 0..6 {
                    for op in [FUn::Sqrt, FUn::Abs] {
                        let d = f.vreg(Cls::F64);
                        f.blocks[0].insts.push(Inst::FUnary(op, true, d, v));
                        v = d;
                    }
                }
                let c = f.vreg(Cls::I);
                let selected = f.vreg(Cls::F64);
                f.blocks[0].insts.extend([Inst::FCmp(Cond::Le, true, c, v, input), Inst::Sel(selected, c, input, v)]);
                result.push(selected);
                if store && input == x {
                    f.blocks[0].insts.push(Inst::Store(Mem::F64, p, 0, v));
                }
            }
            let d = f.vreg(Cls::F64);
            f.blocks[0].insts.push(Inst::FBin(FOp::Sub, true, d, result[0], result[1]));
            f.blocks[0].term = Term::Ret(vec![d]);
            f.rets.push(Cls::F64);
            assert_eq!(pack_double_trees(&relax_session::Options::default(), &mut f), !dependent && !store);
            let packed = f.blocks[0].insts.iter().filter(|i| matches!(i, Inst::VX(VX::FSqrt(VW::D, NanBits::Host), ..))).count();
            assert_eq!(packed, if dependent || store { 0 } else { 6 });
            assert_eq!(f.blocks[0].insts.iter().any(|i| matches!(i, Inst::VSel(..))), !dependent && !store);
        }
    }
}

#[cfg(test)]
mod accumulator_tests {
    use super::*;
    use relax_base::hints::RelaxHints;

    #[test]
    fn independent_lanes_pack_and_only_live_lanes_leave() {
        for double in [false, true] {
            let cls = if double { Cls::F64 } else { Cls::F32 };
            let mem = if double { Mem::F64 } else { Mem::F32 };
            let lanes = if double { 2 } else { 4 };
            let mut f = Func::new("lanes".into(), 0);
            let [ptr, end, again] = std::array::from_fn(|_| f.vreg(Cls::I));
            let scale = f.vreg(cls);
            f.params = vec![ptr, end, scale];
            let acc: Vec<_> = (0..2 * lanes).map(|_| f.vreg(cls)).collect();
            for _ in 0..3 { f.block(); }
            let mut body = Vec::new();
            for (k, &a) in acc.iter().enumerate() {
                f.blocks[0].insts.push(Inst::Fconst(a, 0, double));
                let (x, y) = (f.vreg(cls), f.vreg(cls));
                body.push(Inst::Load(mem, x, ptr, k as i32 * (16 / lanes as i32)));
                body.push(Inst::FBin(FOp::Mul, double, y, x, scale));
                body.push(Inst::FBin(FOp::Add, double, a, a, y));
            }
            body.push(Inst::IBinI(IOp::Add, U64, ptr, ptr, 32));
            body.push(Inst::ICmp(Cond::Ne, false, again, ptr, end));
            f.blocks[0].term = Term::Jump(1);
            f.blocks[1].insts = body;
            f.blocks[1].term = Term::Branch(again, 1, 2);
            f.rets = vec![cls, cls];
            f.blocks[2].term = Term::Ret(vec![acc[0], acc[lanes]]);
            for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
            let options = relax_session::Options::default();
            for variant in ["dependent", "store", "stride", "disabled", "packed"] {
                let mut g = f.clone();
                let mut options = options.clone();
                match variant {
                    "dependent" => {
                        for i in &mut g.blocks[1].insts {
                            if let Inst::FBin(FOp::Mul, _, _, _, scale) = i { *scale = acc[0]; }
                        }
                    }
                    "store" => {
                        g.blocks[1].insts.insert(0, Inst::Store(mem, ptr, 0, scale));
                        g.blocks[1].pos.push(0);
                    }
                    "stride" => {
                        for i in &mut g.blocks[1].insts {
                            if let Inst::Load(_, _, _, off) = i { *off *= 2; }
                        }
                    }
                    "disabled" => options.opt.push("-slpacc".into()),
                    _ => {}
                }
                assert_eq!(vectorize_lane_accumulators(&options, &mut g), variant == "packed", "{variant}");
                g.verify().unwrap();
                if variant == "packed" {
                    assert_eq!(g.blocks[1].insts.iter().filter(|i| matches!(i, Inst::VX(VX::FAdd(..), ..))).count(), 2);
                    assert!(!g.blocks[1].insts.iter().any(|i| matches!(i, Inst::VSplat(..) | Inst::VX(VX::Splat(_), ..))));
                    assert_eq!(g.blocks.iter().flat_map(|b| &b.insts).filter(|i| matches!(i,
                        Inst::VExtract(..) | Inst::VX(VX::Extract(..), ..))).count(), 2);
                }
            }
        }
    }

    #[test]
    fn integer_reductions_preserve_seed_and_width() {
        let mut options = relax_session::Options::default();
        options.target = "aarch64-apple-darwin".into();
        for ty in [I32, U32, I64, U64] {
            for op in [IOp::Add, IOp::Sub, IOp::And, IOp::Or, IOp::Xor] {
                let mut f = Func::new("integer_fold".into(), 0);
                let [p, n, sum, x, again] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.params = vec![p, n, sum];
                f.rets = vec![Cls::I];
                for _ in 0..3 { f.block(); }
                f.blocks[0].term = Term::Jump(1);
                f.blocks[1].insts = vec![
                    Inst::Load(Mem::Int(ty.bits / 8, ty.signed), x, p, 0),
                    Inst::IBin(op, ty, sum, sum, x),
                    Inst::IBinI(IOp::Add, U64, p, p, i64::from(ty.bits / 8)),
                    Inst::IBinI(IOp::Sub, U64, n, n, 1),
                    Inst::ICmpI(Cond::Ne, false, again, n, 0),
                ];
                f.blocks[1].term = Term::Branch(again, 1, 2);
                f.blocks[2].term = Term::Ret(vec![sum]);
                f.blocks[1].pos.resize(5, 0);
                let scalar = f.clone();
                assert!(vectorize_stream_maps(&options, &mut f), "{ty:?} {op:?}");
                f.verify().unwrap();
                let combine = if op == IOp::Sub { IOp::Add } else { op };
                assert!(f.blocks[3..].iter().flat_map(|b| &b.insts).any(|i| matches!(i,
                    Inst::IBin(o, t, d, a, _) if *o == combine && *t == ty && *d == sum && *a == sum)));
                if op == IOp::Sub {
                    let mut reversed = scalar;
                    reversed.blocks[1].insts[1] = Inst::IBin(op, ty, sum, x, sum);
                    assert!(!vectorize_stream_maps(&options, &mut reversed));
                }
            }
        }
    }

    #[test]
    fn explicit_fma_map_and_fast_addend_reduction() {
        for (map, fast, avx, fma, neg_add, expected) in [
            (true, false, true, true, true, true),
            (true, false, false, true, false, false),
            (true, false, true, false, false, false),
            (false, false, true, true, false, false),
            (false, true, true, true, false, true),
            (false, true, true, true, true, false),
        ] {
            let mut options = relax_session::Options::default();
            options.target = "x86_64-unknown-linux-gnu".into();
            options.cpu.avx = avx;
            options.cpu.avx2 = avx;
            options.cpu.fma = fma;
            let mut f = Func::new("fused".into(), 0);
            if fast { f.hints = RelaxHints::SIMD_FAST; }
            let [p, n, again] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [v, k, sum, result] = std::array::from_fn(|_| f.vreg(Cls::F32));
            f.params = vec![p, n, k, sum];
            f.rets = vec![Cls::F32];
            for _ in 0..3 { f.block(); }
            f.blocks[0].term = Term::Jump(1);
            let body = &mut f.blocks[1];
            body.insts.push(Inst::Load(Mem::F32, v, p, 0));
            body.insts.push(Inst::FMulAdd(true, neg_add, false, if map { result } else { sum }, v, k, sum));
            if map { body.insts.push(Inst::Store(Mem::F32, p, 0, result)); }
            body.insts.extend([Inst::IBinI(IOp::Add, U64, p, p, 4), Inst::IBinI(IOp::Sub, U64, n, n, 1), Inst::ICmpI(Cond::Ne, false, again, n, 0)]);
            body.term = Term::Branch(again, 1, 2);
            f.blocks[2].term = Term::Ret(vec![sum]);
            for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
            assert_eq!(vectorize_stream_maps(&options, &mut f), expected);
            f.verify().unwrap();
            if expected {
                let count = f.blocks.iter().map(|b| b.insts.iter().filter(|i|
                    matches!(i, Inst::VFma(true, na, false, false, d, _, _, c) if *na == neg_add && (map || d == c))).count()).max();
                assert_eq!(count, Some(if map { 2 } else { 4 }));
            }
        }
    }
}
