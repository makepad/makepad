//! Register allocation: block liveness by fixed-point dataflow, one live interval per virtual
//! register (the hull of its uses, definitions and the blocks it is live into or out of, so a
//! loop-carried value spans its whole loop), then a linear scan over R0..R(max_regs-1) that
//! places 64-bit pairs on even and 128-bit quads on 4-aligned registers. Predicates live
//! inside one block and take P0..P6 by a scan of their own. No spilling: a kernel that needs
//! more than `max_regs` registers is an error.

use crate::isa::*;
use crate::mir::*;

/// Removes instructions whose results nothing reads (repeated until none is left).
pub fn dce(f: FlatFunc<MInst>) -> FlatFunc<MInst> {
    dce_pinned(f, &[])
}

/// `dce` for a function whose `pins` registers the hardware reads when it exits (a fragment
/// program's outputs): writes to them are kept.
pub fn dce_pinned(mut f: FlatFunc<MInst>, pins: &[(u32, u8)]) -> FlatFunc<MInst> {
    loop {
        let mut used_v = vec![false; f.vsize.len()];
        let mut used_p = vec![false; f.npred as usize];
        for &(v, _) in pins {
            used_v[v as usize] = true;
        }
        for b in &f.blocks {
            for i in &b.insts {
                for (r, _) in i.reg_uses() {
                    used_v[r.v as usize] = true;
                }
                for p in i.pred_uses() {
                    used_p[p as usize] = true;
                }
            }
        }
        let mut changed = false;
        for b in &mut f.blocks {
            b.insts.retain_mut(|i| {
                if matches!(i.opc, Opc::Atomg { .. } | Opc::Atoms { .. }) && i.d.is_some_and(|d| !used_v[d.v as usize]) {
                    i.d = None;
                }
                let effect = i.opc.is_store()
                    || i.opc.is_branch()
                    || matches!(
                        i.opc,
                        Opc::Warpsync { .. }
                            | Opc::Depbar { .. }
                            | Opc::Ldgdepbar
                            | Opc::BarSync
                            | Opc::Bssy { .. }
                            | Opc::Bsync { .. }
                            | Opc::LdcuDesc { .. }
                            | Opc::Nop
                            | Opc::Kill
                    );
                let live = effect || i.d.is_some_and(|d| used_v[d.v as usize]) || i.pd.is_some_and(|p| used_p[p as usize]);
                changed |= !live;
                live
            });
        }
        if !changed {
            return f;
        }
    }
}

struct Bits(Vec<u64>);
impl Bits {
    fn new(n: usize) -> Bits {
        Bits(vec![0; n.div_ceil(64)])
    }
    fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }
    fn get(&self, i: usize) -> bool {
        self.0[i / 64] >> (i % 64) & 1 == 1
    }
}

/// Live intervals `[first, last]` (instruction positions in layout order; `None` = unused).
pub fn intervals(f: &FlatFunc<MInst>) -> Vec<Option<(u32, u32)>> {
    let nv = f.vsize.len();
    let nb = f.blocks.len();
    let mut start = Vec::with_capacity(nb);
    let mut pos = 0u32;
    for b in &f.blocks {
        start.push(pos);
        pos += b.insts.len() as u32;
    }
    let end: Vec<u32> = (0..nb).map(|b| start[b] + f.blocks[b].insts.len() as u32).collect();
    // Dataflow tracks words so a sequence of component writes can initialize a
    // whole fragment without making its previous value live at block entry.
    let mut word_base = Vec::with_capacity(nv);
    let mut num_words = 0;
    for &size in &f.vsize {
        word_base.push(num_words);
        num_words += size as usize;
    }
    let mut gen = Vec::new();
    let mut kill = Vec::new();
    for b in &f.blocks {
        let mut g = Bits::new(num_words);
        let mut k = Bits::new(num_words);
        for i in &b.insts {
            for (r, w) in i.reg_uses() {
                let base = word_base[r.v as usize] + r.c as usize;
                for lane in base..base + w as usize {
                    if !k.get(lane) {
                        g.set(lane);
                    }
                }
            }
            if i.guard.is_none() {
                if let Some((r, w)) = i.reg_def() {
                    let base = word_base[r.v as usize] + r.c as usize;
                    for lane in base..base + w as usize {
                        k.set(lane);
                    }
                }
            }
        }
        gen.push(g);
        kill.push(k);
    }
    let succ: Vec<Vec<usize>> = (0..nb).map(|b| successors(&f.blocks, b)).collect();
    let words = num_words.div_ceil(64);
    let mut live_in = vec![vec![0u64; words]; nb];
    let mut live_out = vec![vec![0u64; words]; nb];
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..nb).rev() {
            let mut out = vec![0u64; words];
            for &s in &succ[b] {
                for w in 0..words {
                    out[w] |= live_in[s][w];
                }
            }
            let inn: Vec<u64> = (0..words).map(|w| gen[b].0[w] | (out[w] & !kill[b].0[w])).collect();
            if inn != live_in[b] || out != live_out[b] {
                changed = true;
                live_in[b] = inn;
                live_out[b] = out;
            }
        }
    }
    let mut iv: Vec<Option<(u32, u32)>> = vec![None; nv];
    let mut touch = |v: usize, p: u32| {
        iv[v] = Some(match iv[v] {
            Some((a, b)) => (a.min(p), b.max(p)),
            None => (p, p),
        });
    };
    for b in 0..nb {
        for v in 0..nv {
            let lanes = word_base[v]..word_base[v] + f.vsize[v] as usize;
            if lanes.clone().any(|k| live_in[b][k / 64] >> (k % 64) & 1 != 0) {
                touch(v, start[b]);
            }
            if lanes.clone().any(|k| live_out[b][k / 64] >> (k % 64) & 1 != 0) {
                touch(v, end[b]);
            }
        }
        for (k, i) in f.blocks[b].insts.iter().enumerate() {
            let p = start[b] + k as u32;
            for (r, _) in i.reg_uses() {
                touch(r.v as usize, p);
            }
            if let Some(d) = i.d {
                touch(d.v as usize, p);
            }
        }
    }
    iv
}

/// The allocation: each virtual register's first physical register.
pub struct Allocation {
    pub base: Vec<Option<u8>>,
    pub intervals: Vec<Option<(u32, u32)>>,
    /// The declared register count: highest used + 1 + the reserved top registers, rounded up
    /// to the allocation granularity (at most 255). It already includes the reserved registers.
    pub reg_count: u8,
}

// A closed interval may share its last position only with the destination of this copy.
// A source whose range also starts here can be live-in on a CFG edge.
fn copy_sources(f: &FlatFunc<MInst>, iv: &[Option<(u32, u32)>]) -> Vec<Option<usize>> {
    let mut sources = vec![None; iv.len()];
    for (pos, i) in f.blocks.iter().flat_map(|b| &b.insts).enumerate() {
        if i.opc != Opc::Mov || i.guard.is_some() {
            continue;
        }
        if let (Some(d), Src::Reg(s)) = (i.d, i.b) {
            let (src, dst, pos) = (s.v as usize, d.v as usize, pos as u32);
            if [src, dst].iter().all(|&v| f.vsize[v] == 1)
                && s.c == 0
                && d.c == 0
                && iv[src].is_some_and(|(lo, hi)| lo < pos && hi == pos)
                && iv[dst].is_some_and(|(lo, _)| lo == pos)
            {
                sources[dst] = Some(src);
            }
        }
    }
    sources
}

/// Peak closed-interval pressure, allowing a last-use scalar move to reuse its source.
pub(crate) fn peak_live_words(f: &FlatFunc<MInst>, iv: &[Option<(u32, u32)>]) -> (usize, u32, [i32; 5]) {
    peak_with_copies(f, iv, &copy_sources(f, iv))
}

fn peak_with_copies(f: &FlatFunc<MInst>, iv: &[Option<(u32, u32)>], hints: &[Option<usize>]) -> (usize, u32, [i32; 5]) {
    let mut events = std::collections::BTreeMap::<u32, [i32; 5]>::new();
    for (v, &range) in iv.iter().enumerate() {
        let Some((lo, hi)) = range else { continue };
        events.entry(lo).or_default()[usize::from(f.vsize[v])] += 1;
        events.entry(hi + 1).or_default()[usize::from(f.vsize[v])] -= 1;
        if hints[v].is_some() {
            events.entry(lo).or_default()[1] -= 1;
            events.entry(lo + 1).or_default()[1] += 1;
        }
    }
    let mut counts = [0; 5];
    let mut peak = (0, 0, [0; 5]);
    for (at, delta) in events {
        for n in [1, 2, 4] {
            counts[n] += delta[n];
        }
        let words = counts[1] + 2 * counts[2] + 4 * counts[4];
        if words as usize > peak.0 {
            peak = (words as usize, at, counts);
        }
    }
    peak
}

pub fn strip_self_movs(f: &mut FlatFunc<PhysInst>) {
    for b in &mut f.blocks {
        b.insts.retain(|i| !(i.opc == Opc::Mov && i.guard.is_none() && i.d.is_some() && i.b.reg() == i.d.as_ref()));
    }
}

// Reserve naturally aligned tuples first. A preference is only used by the
// linear scan if every word is still free when its interval starts.
fn tuple_preferences(
    f: &FlatFunc<MInst>,
    iv: &[Option<(u32, u32)>],
    order: &[usize],
    copies: &[Option<usize>],
    span: usize,
) -> Vec<Option<usize>> {
    let mut group: Vec<_> = (0..iv.len()).collect();
    let mut ranges = iv.to_vec();
    for &v in order {
        if let Some(s) = copies[v] {
            let g = group[s];
            group[v] = g;
            ranges[g].as_mut().unwrap().1 = iv[v].unwrap().1;
        }
    }
    let mut roots: Vec<_> = order.iter().copied().filter(|&v| group[v] == v).collect();
    roots.sort_by_key(|&v| (std::cmp::Reverse(f.vsize[v]), ranges[v].unwrap().0, v));
    let mut occupied = vec![std::collections::BTreeMap::<u32, u32>::new(); span];
    let mut preferred = vec![None; iv.len()];
    for v in roots {
        let w = usize::from(f.vsize[v]);
        let (lo, hi) = ranges[v].unwrap();
        if w > span {
            continue;
        }
        let free = (0..=span - w)
            .step_by(w)
            .find(|&r| occupied[r..r + w].iter().all(|history| history.range(..=hi).next_back().is_none_or(|(_, end)| *end < lo)));
        if let Some(r) = free {
            preferred[v] = Some(r);
            for history in &mut occupied[r..r + w] {
                history.insert(lo, hi);
            }
        }
    }
    for &v in order {
        preferred[v] = preferred[group[v]];
    }
    preferred
}

/// Assigns registers and predicates; returns the physical blocks.
pub fn allocate(f: &FlatFunc<MInst>, max_regs: u8, granularity: u8, reserved: u8) -> Result<(FlatFunc<PhysInst>, Allocation), String> {
    allocate_pinned(f, max_regs, granularity, reserved, &[])
}

/// `allocate` with `pins`: each `(vreg, phys)` puts that virtual register at exactly `phys`
/// and keeps it there, live, until the function ends (a fragment program's colour outputs,
/// which the hardware reads from fixed registers at `EXIT`). No other register may share a
/// pinned one while the two overlap. With no pins this is `allocate`, step for step.
pub fn allocate_pinned(f: &FlatFunc<MInst>, max_regs: u8, granularity: u8, reserved: u8, pins: &[(u32, u8)]) -> Result<(FlatFunc<PhysInst>, Allocation), String> {
    let g = granularity.max(1) as usize;
    let res = reserved as usize;
    let budget = max_regs.min(RZ) as usize;
    // Hardware reg_count is a multiple of `g`, except 255 (`RZ`, EIATTR_MAXREG_COUNT = 0xff)
    // which is the architectural ceiling (253 usable GPRs R0..=R252 + 2 reserved R253..=R254).
    let effective_budget = if budget == RZ as usize { RZ as usize } else { (budget / g) * g };
    let usable_max = effective_budget.saturating_sub(res);
    let mut iv = intervals(f);
    // A pinned register holds its value to the end of the function.
    let end = f.blocks.iter().map(|b| b.insts.len() as u32).sum::<u32>();
    let mut pin_of: Vec<Option<usize>> = vec![None; iv.len()];
    // Per physical register: the intervals pinned registers hold it for.
    let mut pinned_spans: Vec<(usize, usize, u32, u32)> = Vec::new();
    for &(v, phys) in pins {
        let (v, phys) = (v as usize, usize::from(phys));
        let size = usize::from(*f.vsize.get(v).ok_or_else(|| format!("pin of unknown v{v}"))?);
        if phys % size != 0 || phys + size > usable_max || pin_of[v].is_some() {
            return Err(format!("v{v} cannot be pinned at R{phys} ({size} registers, {usable_max} usable)"));
        }
        if pinned_spans.iter().any(|&(lo, hi, _, _)| phys < hi && lo < phys + size) {
            return Err(format!("two pins share R{phys}"));
        }
        pin_of[v] = Some(phys);
        let Some(range) = iv[v].as_mut() else { continue };
        range.1 = end;
        pinned_spans.push((phys, phys + size, range.0, range.1));
    }
    // `r..r + size` is free of every pinned register over `[lo, hi]`.
    let unpinned = |r: usize, size: usize, lo: u32, hi: u32| !pinned_spans.iter().any(|&(plo, phi, s, e)| r < phi && plo < r + size && lo <= e && s <= hi);
    let hints = copy_sources(f, &iv);
    // Values copied to (or from) the same tuple may occupy the same registers on
    // disjoint intervals. These preferences never expire an active interval.
    let mut families = vec![Vec::new(); iv.len()];
    for i in f.blocks.iter().flat_map(|b| &b.insts) {
        if i.opc != Opc::Mov || i.guard.is_some() {
            continue;
        }
        if let (Some(d), Src::Reg(s)) = (i.d, i.b) {
            let (d_id, s_id) = (d.v as usize, s.v as usize);
            if d_id != s_id && d.c == s.c && f.vsize[d_id] == f.vsize[s_id] {
                families[d_id].push(s_id);
                families[s_id].push(d_id);
            }
        }
    }
    let mut order: Vec<usize> = (0..iv.len()).filter(|&v| iv[v].is_some()).collect();
    order.sort_by_key(|&v| (iv[v].unwrap().0, v));
    let peak = peak_with_copies(f, &iv, &hints);
    let span = ((peak.0 + res).div_ceil(g) * g).saturating_sub(res);
    let place = |prefs: Option<&[Option<usize>]>, limit: usize, rotate: bool| -> Result<(Vec<Option<u8>>, usize), String> {
        let mut base: Vec<Option<u8>> = vec![None; iv.len()];
        let mut owner: Vec<Option<usize>> = vec![None; limit];
        let mut freed_at = vec![0u32; limit];
        let mut active: Vec<usize> = Vec::new();
        let mut high = 0usize;
        for &v in &order {
            let (s, _) = iv[v].unwrap();
            active.retain(|&a| {
                let keep = iv[a].unwrap().1 >= s && Some(a) != hints[v];
                if !keep {
                    let b = base[a].unwrap() as usize;
                    for r in b..b + f.vsize[a] as usize {
                        owner[r] = None;
                        freed_at[r] = iv[a].unwrap().1 + 1;
                    }
                }
                keep
            });
            let size = f.vsize[v] as usize;
            let last = iv[v].unwrap().1;
            let mut at = hints[v].and_then(|src| base[src]).map(usize::from).filter(|&r| unpinned(r, size, s, last));
            if let Some(prefs) = prefs {
                if at.is_none() {
                    at = prefs[v].filter(|&r| owner[r..r + size].iter().all(Option::is_none) && unpinned(r, size, s, last));
                }
            }
            if at.is_none() {
                at = families[v].iter().flat_map(|&parent| families[parent].iter().copied()).find_map(|other| {
                    let r = usize::from(base[other]?);
                    // Keep the high-water mark, alignment, and every live owner intact.
                    let end = iv[other]?.1;
                    let distant = !rotate || size >= 2 || end.saturating_add(8) < s;
                    (end < s && distant && r + size <= high && owner[r..r + size].iter().all(Option::is_none) && unpinned(r, size, s, last)).then_some(r)
                });
            }
            if let Some(phys) = pin_of[v] {
                if phys + size > limit || owner[phys..phys + size].iter().any(Option::is_some) {
                    return Err(format!("pinned v{v}: R{phys} is taken or past the {limit} usable registers"));
                }
                at = Some(phys);
            }
            if at.is_none() && size <= limit {
                let mut free = (0..=limit - size).step_by(size).filter(|&r| owner[r..r + size].iter().all(Option::is_none) && unpinned(r, size, s, last));
                at = if !rotate {
                    free.next()
                } else if size == 1 {
                    free.min_by_key(|&r| {
                        let partner_busy = owner.get(r ^ 1).is_some_and(Option::is_some);
                        (freed_at[r].saturating_add(8) > s, !partner_busy, freed_at[r], r)
                    })
                } else {
                    free.min_by_key(|&r| (freed_at[r..r + size].iter().copied().max().unwrap(), r))
                };
            }
            let r = at.ok_or_else(|| {
            let mut widths = [0; 5];
            for &live in &active { widths[f.vsize[live] as usize] += 1; }
            format!("register pressure at instruction {s}: {} singles, {} pairs, {} quads live, requesting v{v} width {size}, {usable_max} usable of {max_regs}; peak {} words at instruction {} ({} singles, {} pairs, {} quads)", widths[1], widths[2], widths[4],peak.0,peak.1,peak.2[1],peak.2[2],peak.2[4])
        })?;
            for o in &mut owner[r..r + size] {
                *o = Some(v);
            }
            base[v] = Some(r as u8);
            high = high.max(r + size);
            active.push(v);
        }
        Ok((base, high))
    };
    let mut allocation = place(None, usable_max, false);
    if allocation.as_ref().map_or(true, |(_, high)| *high > span) {
        let preferred = tuple_preferences(f, &iv, &order, &hints, span.min(usable_max));
        if let Ok(packed) = place(Some(&preferred), usable_max, false) {
            if allocation.as_ref().map_or(true, |(_, high)| packed.1 < *high) {
                allocation = Ok(packed);
            }
        }
    }
    let (base, high) = allocation?;
    // Rotate within the baseline hardware allocation. Fragmentation can make
    // this placement impossible even when the baseline already fits.
    let high = pinned_spans.iter().fold(high, |h, &(_, top, _, _)| h.max(top));
    let bucket_usable = (((high + res).max(1).div_ceil(g) * g).saturating_sub(res)).min(usable_max);
    let (base, high) = place(None, bucket_usable, true).unwrap_or((base, high));
    // predicates: per block, P0..P6
    let mut pmap: Vec<Option<u8>> = vec![None; f.npred as usize];
    for (bi, b) in f.blocks.iter().enumerate() {
        let mut first = vec![u32::MAX; f.npred as usize];
        let mut last = vec![0u32; f.npred as usize];
        let mut seen = Vec::new();
        for (k, i) in b.insts.iter().enumerate() {
            let k = k as u32;
            for p in i.pred_uses().into_iter().chain(i.pd) {
                let p = p as usize;
                if pmap[p].is_some() && first[p] == u32::MAX {
                    return Err(format!("predicate {p} is used in more than one block (block {bi})"));
                }
                if first[p] == u32::MAX {
                    seen.push(p);
                }
                first[p] = first[p].min(k);
                last[p] = last[p].max(k);
            }
        }
        seen.sort_by_key(|&p| (first[p], p));
        let mut busy: [Option<usize>; 7] = [None; 7];
        let mut freed_at = [0u32; 7];
        for p in seen {
            for (idx, slot) in busy.iter_mut().enumerate() {
                if let Some(q) = slot.filter(|&q| last[q] < first[p]) {
                    freed_at[idx] = last[q] + 1;
                    *slot = None;
                }
            }
            let free = (0..7)
                .filter(|&idx| busy[idx].is_none())
                .min_by_key(|&idx| (freed_at[idx], idx))
                .ok_or_else(|| format!("more than 7 predicates live at once in block {bi}"))?;
            busy[free] = Some(p);
            pmap[p] = Some(free as u8);
        }
    }
    let reg = |r: VRef| -> u8 { base[r.v as usize].expect("allocated") + r.c };
    let mut blocks = Vec::new();
    for b in &f.blocks {
        let mut out = Vec::new();
        for i in &b.insts {
            out.push(i.map(reg, |p| pmap[p as usize].expect("predicate allocated")));
        }
        blocks.push(Block { insts: out });
    }
    let reg_count = ((high + res).max(1).div_ceil(g) * g).min(RZ as usize);
    if reg_count > budget || high + res > reg_count {
        return Err(format!(
            "kernel needs {reg_count} registers ({high} used + {res} reserved, granularity {g}) which exceeds max_regs {max_regs}"
        ));
    }
    let phys = FlatFunc { blocks, vsize: f.vsize.clone(), npred: 7, shared_bytes: f.shared_bytes, uses_bar: f.uses_bar, conv_barriers: f.conv_barriers };
    Ok((phys, Allocation { base, intervals: iv, reg_count: reg_count as u8 }))
}

/// Checks an allocation: the physical code is the virtual code under it, no write to RZ or PT,
/// pairs and quads aligned, no operand (read or write) in the `reserved` top registers of
/// `reg_count`, and no two virtual registers whose live intervals overlap share a register.
pub fn verify_regalloc(vf: &FlatFunc<MInst>, pf: &FlatFunc<PhysInst>, a: &Allocation, reserved: u8) -> Result<(), String> {
    verify_regalloc_pinned(vf, pf, a, reserved, &[])
}

/// `verify_regalloc`, and every pin `(vreg, phys)` sits at `phys` with its interval running
/// to the end of the function.
pub fn verify_regalloc_pinned(vf: &FlatFunc<MInst>, pf: &FlatFunc<PhysInst>, a: &Allocation, reserved: u8, pins: &[(u32, u8)]) -> Result<(), String> {
    let end = vf.blocks.iter().map(|b| b.insts.len() as u32).sum::<u32>();
    for &(v, phys) in pins {
        let at = a.base.get(v as usize).copied().flatten();
        let live = a.intervals.get(v as usize).copied().flatten();
        if live.is_some() && (at != Some(phys) || live.map(|r| r.1) != Some(end)) {
            return Err(format!("pinned v{v}: at {at:?} over {live:?}, wanted R{phys} to position {end}"));
        }
    }
    if (a.reg_count as usize) < (reserved as usize).max(1) {
        return Err(format!("reg_count {} below the {reserved} reserved top registers", a.reg_count));
    }
    // the physical code is the virtual code with every register replaced by its allocation
    if vf.blocks.len() != pf.blocks.len() {
        return Err(format!("{} virtual blocks, {} physical", vf.blocks.len(), pf.blocks.len()));
    }
    let phys = |r: Option<VRef>| -> Result<Option<u8>, String> {
        match r {
            None => Ok(None),
            Some(r) => {
                let b = a.base.get(r.v as usize).copied().flatten().ok_or_else(|| format!("v{} unallocated", r.v))?;
                Ok(Some(b + r.c))
            }
        }
    };
    for (bi, (vb, pb)) in vf.blocks.iter().zip(&pf.blocks).enumerate() {
        if vb.insts.len() != pb.insts.len() {
            return Err(format!("block {bi}: {} virtual instructions, {} physical", vb.insts.len(), pb.insts.len()));
        }
        for (k, (v, p)) in vb.insts.iter().zip(&pb.insts).enumerate() {
            for (r, width) in v.reg_uses().into_iter().chain(v.reg_def()) {
                let size = vf.vsize.get(r.v as usize).ok_or_else(|| format!("block {bi} inst {k}: unknown v{}", r.v))?;
                if u16::from(r.c) + u16::from(width) > u16::from(*size) {
                    return Err(format!("block {bi} inst {k}: v{}.{} width {width} exceeds tuple vsize {size}", r.v, r.c));
                }
            }
            let vb_reg = match v.b {
                Src::Reg(r) => Src::Reg(phys(Some(r))?.unwrap()),
                Src::Zero => Src::Zero,
                Src::Imm(x) => Src::Imm(x),
            };
            let want = (v.opc, phys(v.d)?, phys(v.a)?, vb_reg, phys(v.c)?, v.guard.map(|g| g.1), v.ps.map(|g| g.1), v.pd.is_some());
            let got = (p.opc, p.d, p.a, p.b, p.c, p.guard.map(|g| g.1), p.ps.map(|g| g.1), p.pd.is_some());
            if want != got {
                return Err(format!("block {bi} inst {k}: {p:?} is not {v:?} under the allocation"));
            }
        }
    }
    for (bi, b) in pf.blocks.iter().enumerate() {
        for (k, i) in b.insts.iter().enumerate() {
            let w = i.opc.widths();
            if let Some(d) = i.d {
                if d == RZ {
                    return Err(format!("block {bi} inst {k}: writes RZ"));
                }
                if d as usize + w.d as usize > RZ as usize {
                    return Err(format!("block {bi} inst {k}: destination R{d} runs into RZ"));
                }
            }
            if i.pd == Some(PT) {
                return Err(format!("block {bi} inst {k}: writes PT"));
            }
            for (r, n) in [(i.d, w.d), (i.a, w.a), (i.b.reg().copied(), w.b), (i.c, w.c)] {
                if let Some(r) = r {
                    if r != RZ && r as usize + n as usize + reserved as usize > a.reg_count as usize {
                        return Err(format!(
                            "block {bi} inst {k}: R{r}..R{} infringes on {reserved} reserved top registers of reg_count {}",
                            r as usize + n as usize - 1,
                            a.reg_count
                        ));
                    }
                    if r != RZ && n > 1 && r % n != 0 {
                        return Err(format!("block {bi} inst {k}: R{r} is not {n}-aligned for a {}-register operand", n));
                    }
                }
            }
        }
    }
    let hints = copy_sources(vf, &a.intervals);
    let live: Vec<usize> = (0..a.intervals.len()).filter(|&v| a.intervals[v].is_some()).collect();
    for (x, &u) in live.iter().enumerate() {
        let (us, ue) = a.intervals[u].unwrap();
        let ub = a.base[u].ok_or("unallocated register")? as usize;
        let un = vf.vsize[u] as usize;
        if ub % un != 0 {
            return Err(format!("v{u} at R{ub} is not {un}-aligned"));
        }
        if ub + un + reserved as usize > a.reg_count as usize {
            return Err(format!("v{u} at R{ub}..R{} infringes on {reserved} reserved top registers of reg_count {}", ub + un - 1, a.reg_count));
        }
        for &v in &live[x + 1..] {
            let (vs, ve) = a.intervals[v].unwrap();
            if us > ve || vs > ue || hints[u] == Some(v) || hints[v] == Some(u) {
                continue;
            }
            let vb = a.base[v].unwrap() as usize;
            let vn = vf.vsize[v] as usize;
            if ub < vb + vn && vb < ub + un {
                return Err(format!("v{u} [{us},{ue}] and v{v} [{vs},{ve}] overlap and share R{}", ub.max(vb)));
            }
        }
    }
    Ok(())
}
