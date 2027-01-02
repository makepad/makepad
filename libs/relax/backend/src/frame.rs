//! Frame layout: stack slot offsets, with slots whose lifetimes cannot overlap sharing storage.

use crate::regalloc::{for_defs, for_uses, term_uses};
use crate::rir::*;

/// Minimum size of a candidate and total bytes worth colouring.
pub struct SlotThresholds {
    slot: u32,
    total: u64,
}

impl From<u32> for SlotThresholds {
    fn from(slot: u32) -> Self {
        Self { slot, total: SLOT_SHARE_MIN_BYTES }
    }
}

pub fn slot_colors_used(f: &Func, thresholds: impl Into<SlotThresholds>, addressed: &[bool]) -> Option<Vec<u32>> {
    static TRACE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let SlotThresholds { slot: min, total: min_share_bytes } = thresholds.into();
    let ns = f.slots.len();
    let nb = f.blocks.len();
    if ns < 2 || nb == 0 {
        return None;
    }
    // a slot nothing addresses any more (forwarded into another: forward_slot_dests_x) has no
    // lifetime, so it "fits" next to everything -- and a colour takes its members' largest size:
    // Score's SamplerBackend::new, built in place into its result buffer, kept a 108 KB frame
    // for the 768-byte temporaries that shared a colour with the dead 108 KB slot
    // nothing much to share: not worth the analysis
    let (n, bytes) = (0..ns).filter(|&s| addressed[s] && f.slots[s].size >= min).fold((0, 0u64), |(n, b), s| (n + 1, b + f.slots[s].size as u64));
    if n < 2 || bytes < min_share_bytes {
        return None;
    }
    let colors = color_slots(f, min, addressed, &TRACE);
    if nb == 1 || bytes < 2 * BASELINE_SLOT_SHARE_MIN_BYTES { return colors; }
    share_disjoint_slots(f, min.max(BASELINE_SLOT_SHARE_MIN_BYTES as u32), addressed, colors)
}

/// Even an escaped address cannot alias storage used exclusively on another branch.
/// Check every SlotAddr of every member of an existing colour. Keep forward and
/// backward searches separate so a common successor does not connect two addresses.
fn share_disjoint_slots(f: &Func, min: u32, addressed: &[bool], colors: Option<Vec<u32>>) -> Option<Vec<u32>> {
    let ns = f.slots.len();
    let mut large: Vec<_> = (0..ns).filter(|&s| addressed[s] && f.slots[s].size >= min
        && colors.as_ref().is_none_or(|to| to[s] as usize == s)).collect();
    if large.len() < 2 { return colors; }
    let mut shared = colors.is_some();
    let mut to = colors.unwrap_or_else(|| (0..ns as u32).collect());
    let mut sites = vec![Vec::new(); ns];
    for (b, block) in f.blocks.iter().enumerate() {
        for i in block.insts {
            if let Inst::SlotAddr(_, s) = i {
                let root = to[*s as usize] as usize;
                if f.slots[root].size >= min { sites[root].push(b as u32); }
            }
        }
    }
    // Sites are in block order. The entry reaches every executable block,
    // so a colour with any address there can never share by this proof.
    large.retain(|&s| sites[s].first().is_some_and(|&b| b != 0));
    if large.len() < 2 { return shared.then_some(to); }
    large.sort_unstable_by_key(|&s| (std::cmp::Reverse(f.slots[s].size), s));
    let nb = f.blocks.len();
    let preds = crate::regalloc::preds_of(f, &vec![true; nb]);
    let mut before = vec![usize::MAX; nb];
    let mut after = vec![usize::MAX; nb];
    let mut stack = Vec::new();
    for k in 0..large.len() - 1 {
        let root = large[k];
        if to[root] as usize != root { continue; }
        for &s in &large[k..] {
            if to[s] as usize != s || sites[s].iter().any(|&b| before[b as usize] == root || after[b as usize] == root) { continue; }
            to[s] = root as u32;
            shared |= s != root;
            // Each block is visited at most once in each direction per colour.
            for (marks, reverse) in [(&mut before, true), (&mut after, false)] {
                stack.extend_from_slice(&sites[s]);
                while let Some(b) = stack.pop() {
                    let b = b as usize;
                    if marks[b] == root { continue; }
                    marks[b] = root;
                    if reverse { stack.extend_from_slice(&preds[b]); }
                    else { stack.extend(f.blocks[b].term.succs(&f.ops)); }
                }
            }
        }
    }
    for s in 0..ns { to[s] = to[to[s] as usize]; }
    shared.then_some(to)
}

fn color_slots(f: &Func, min: u32, addressed: &[bool], trace: &'static std::sync::OnceLock<String>) -> Option<Vec<u32>> {
    let ns = f.slots.len();
    let nb = f.blocks.len();
    let (der, esc, arg_ok, kept) = slot_sets(f)?;
    // candidate slots: big, not escaping; the largest COLOR_MAX of them (colouring is
    // candidates x colours x block words: a big inlined function has thousands of slots)
    const COLOR_MAX: usize = 1024;
    let mut cand: Vec<usize> = (0..ns).filter(|&s| f.slots[s].size >= min && !esc[s] && addressed[s]).collect();
    if cand.len() > COLOR_MAX {
        cand.sort_by(|&x, &y| f.slots[y].size.cmp(&f.slots[x].size).then(x.cmp(&y)));
        cand.truncate(COLOR_MAX);
        cand.sort_unstable();
    }
    if cand.len() < 2 {
        return None;
    }
    let mut ci = vec![usize::MAX; ns];
    for (k, &s) in cand.iter().enumerate() {
        ci[s] = k;
    }
    let nc = cand.len();
    // Positions: instruction i reads at 2i and writes at 2i + 1 (the terminator is instruction
    // insts.len()). An access takes both, except a whole-slot copy between two slots' own
    // addresses: its source is read at 2i, its destination written at 2i + 1, so a slot copied
    // into another and dead after can share its storage (the copy then copies a slot onto
    // itself, which changes nothing) -- the chains of temporaries a value is moved through.
    let exact = slot_addr_vregs(f);
    // one walk for two facts. Which slot an exact address is the address of. And how often a
    // result buffer is passed: a result buffer (`Slot::ret`) passed as one to one call only,
    // by its own address, is that of the call lowering made it for, which writes the whole value
    // (its type is the slot's), so the slot's earlier contents are dead before it
    let mut exact_slot = vec![u32::MAX; f.vregs.len()];
    let mut sret_uses = vec![0u32; ns];
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::SlotAddr(d, sl) = i {
                if exact[d.0 as usize] {
                    exact_slot[d.0 as usize] = *sl;
                }
            }
            if let Some(c @ CallRef { callee: Callee::Fn(_), args, .. }) = f.ops.as_call(i) {
                if c.sret() {
                    if let Some(a) = args.first() {
                        for &sl in &der[a.0 as usize] {
                            sret_uses[sl as usize] += 1;
                        }
                    }
                }
            }
        }
    }
    // accesses per candidate: (block, first, last position) per block with any, in block order,
    // and per such block the access kinds that decide liveness at its ends: the first read or
    // whole write (`ent`: Some(true) read, Some(false) whole write, None neither) and whether the
    // last access is the consuming call of an argument copy (`ext`)
    const READ: u8 = 0;
    const WRITE: u8 = 1;
    const KILL: u8 = 2;
    const CONSUME: u8 = 3;
    let mut acc: Vec<Vec<(u32, u32, u32)>> = vec![Vec::new(); nc];
    let mut ent: Vec<Vec<Option<bool>>> = vec![Vec::new(); nc];
    let mut ext: Vec<Vec<bool>> = vec![Vec::new(); nc];
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let note = |k: usize, lo: u32, hi: u32, kind: u8, acc: &mut Vec<Vec<(u32, u32, u32)>>, ent: &mut Vec<Vec<Option<bool>>>, ext: &mut Vec<Vec<bool>>| {
            let a = &mut acc[k];
            match a.last_mut() {
                Some(x) if x.0 == bi as u32 => x.2 = x.2.max(hi),
                _ => {
                    a.push((bi as u32, lo, hi));
                    ent[k].push(None);
                    ext[k].push(false);
                }
            }
            let e = ent[k].last_mut().unwrap();
            if e.is_none() {
                *e = match kind {
                    READ | CONSUME => Some(true),
                    KILL => Some(false),
                    _ => None,
                };
            }
            *ext[k].last_mut().unwrap() = kind == CONSUME;
        };
        let each = |v: VReg, g: &mut dyn FnMut(usize)| {
            for &d in &der[v.0 as usize] {
                let k = ci[d as usize];
                if k != usize::MAX {
                    g(k);
                }
            }
        };
        for (ii, i) in b.insts.iter().enumerate() {
            let p = 2 * ii as u32;
            // address arithmetic is no access to the slot's memory (slot addresses may sit at the
            // function entry, computed once): only what reads or writes through the address, or
            // hands it on (calls, compares, terminators), keeps the slot live
            match i {
                Inst::SlotAddr(..) | Inst::Mov(..) | Inst::IBin(IOp::Add, ..) | Inst::IBinI(IOp::Add, ..) | Inst::IBinI(IOp::Sub, ..) => {}
                Inst::Copy(d, sv, n) => {
                    let split = exact[d.0 as usize] && exact[sv.0 as usize];
                    each(*sv, &mut |k| note(k, p, if split { p } else { p + 1 }, READ, &mut acc, &mut ent, &mut ext));
                    let whole = |k: usize| exact[d.0 as usize] && exact_slot[d.0 as usize] as usize == cand[k] && *n >= f.slots[cand[k]].size;
                    each(*d, &mut |k| {
                        let kind = if whole(k) { KILL } else { WRITE };
                        note(k, if split { p + 1 } else { p }, p + 1, kind, &mut acc, &mut ent, &mut ext)
                    });
                }
                // (a masked store may write any of its bytes: a WRITE, never a KILL; its mask is read)
                Inst::Store(_, a, _, v) | Inst::StoreX(_, a, _, _, _, v) | Inst::VStore(a, _, v) | Inst::VStoreX(a, _, _, _, v) | Inst::VMaskStore(a, _, v, _, _) | Inst::AtomicStore(_, _, a, v) => {
                    each(*a, &mut |k| note(k, p, p + 1, WRITE, &mut acc, &mut ent, &mut ext));
                    each(*v, &mut |k| note(k, p, p + 1, READ, &mut acc, &mut ent, &mut ext));
                    if let Inst::StoreX(_, _, x, ..) | Inst::VStoreX(_, x, ..) | Inst::VMaskStore(.., x) = i {
                        each(*x, &mut |k| note(k, p, p + 1, READ, &mut acc, &mut ent, &mut ext));
                    }
                }
                _ if let Some(call @ CallRef { callee: c, args, .. }) = f.ops.as_call(i) => {
                    let sret = matches!(c, Callee::Fn(_)) && call.sret();
                    if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
                        each(v, &mut |k| note(k, p, p + 1, READ, &mut acc, &mut ent, &mut ext));
                    }
                    for (j, a) in args.iter().enumerate() {
                        each(*a, &mut |k| {
                            let s = cand[k];
                            let only = der[a.0 as usize].len() == 1;
                            let kind = if sret && j == 0 && only && f.slots[s].ret() && sret_uses[s] == 1 && exact_slot[a.0 as usize] as usize == s && !args[1..].iter().any(|x| der[x.0 as usize].contains(&(s as u32))) {
                                KILL
                            } else if arg_ok[s] && only {
                                CONSUME
                            } else {
                                READ
                            };
                            note(k, p, p + 1, kind, &mut acc, &mut ent, &mut ext)
                        });
                    }
                }
                _ => for_uses(&f.ops, i, |v| each(v, &mut |k| note(k, p, p + 1, READ, &mut acc, &mut ent, &mut ext))),
            }
        }
        term_uses(&f.ops, &b.term, &mut tu);
        let p = 2 * b.insts.len() as u32;
        for v in &tu {
            each(*v, &mut |k| note(k, p, p + 1, READ, &mut acc, &mut ent, &mut ext));
        }
    }
    let (live, through) = if let Some(positions) = f.baseline().then(|| slot_linear_positions(f)).flatten() {
        // No back edges or joins: the access pass above already gives each slot's
        // lifetime. Combine the blocks' intervals in execution order, without CFG
        // fixed points or a second vreg-liveness analysis for born slots.
        let live = acc.iter().zip(&cand).map(|(accesses, &s)| {
            let mut lo = u32::MAX;
            let mut hi = 0;
            for &(b, a, z) in accesses {
                lo = lo.min(positions[b as usize] + a);
                hi = hi.max(positions[b as usize] + z);
            }
            if lo == u32::MAX { Vec::new() } else { vec![(0, lo, if kept[s] { u32::MAX } else { hi })] }
        }).collect();
        (live, vec![0; nc * nb.div_ceil(64)])
    } else {
        slot_live_intervals(f, &cand, &der, &acc, &ent, &ext, &kept)
    };
    // RELAX_COLOR_TRACE=<name substring>: each slot of the matching fns, escaping or not
    if let Some(w) = relax_session::phase::env_once(trace, "RELAX_COLOR_TRACE") {
        if f.name().contains(w) {
            for s in 0..ns {
                if f.slots[s].size >= min && addressed[s] {
                    let k = ci[s];
                    let iv: &[(u32, u32, u32)] = if k != usize::MAX { &live[k] } else { &[] };
                    let whole: Vec<usize> = (0..nb).filter(|b| k != usize::MAX && through[k * nb.div_ceil(64) + b / 64] >> (b % 64) & 1 != 0).collect();
                    eprintln!("color {}: slot {} size {} escapes {} candidate {} live {:?} through {:?}", f.name(), s, f.slots[s].size, esc[s], k != usize::MAX, iv, whole);
                }
            }
        }
    }
    // greedy colouring, biggest first; a colour's storage is its first (largest) member's. A
    // candidate takes the first colour none of whose members' intervals meets one of its own:
    // per block, the intervals placed there with their colours (merging each colour's interval
    // list per placement and walking it per test was quadratic in a big function). The blocks a
    // slot is live all through meet every interval there: one bit each, and per colour those of its
    // members (`thru`) and the blocks any member is live in at all (`touch`).
    let bw = nb.div_ceil(64);
    let mut order: Vec<usize> = (0..nc).collect();
    order.sort_by(|&x, &y| f.slots[cand[y]].size.cmp(&f.slots[cand[x]].size).then(x.cmp(&y)));
    let mut occ: Vec<Vec<(u32, u32, u32)>> = vec![Vec::new(); nb];
    let mut reps: Vec<usize> = Vec::new();
    let mut thru: Vec<u64> = Vec::new();
    let mut touch: Vec<u64> = Vec::new();
    let mut mine = vec![0u64; bw];
    let mut hit: Vec<u32> = Vec::new();
    let mut to: Vec<u32> = (0..ns as u32).collect();
    let mut shared = false;
    for (n, k) in order.into_iter().enumerate() {
        let s = cand[k];
        let stamp = n as u32 + 1;
        let whole = &through[k * bw..(k + 1) * bw];
        mine.copy_from_slice(whole);
        for &(b, lo, hi) in &live[k] {
            mine[b as usize / 64] |= 1 << (b % 64);
            for &(c, x, y) in &occ[b as usize] {
                if !(y < lo || hi < x) {
                    hit[c as usize] = stamp;
                }
            }
        }
        let meets = |c: usize| {
            let at = c * bw..(c + 1) * bw;
            whole.iter().zip(&touch[at.clone()]).any(|(x, y)| x & y != 0) || mine.iter().zip(&thru[at]).any(|(x, y)| x & y != 0)
        };
        let c = match (0..reps.len()).find(|&c| hit[c] != stamp && !meets(c)) {
            Some(c) => {
                to[s] = reps[c] as u32;
                shared = true;
                c
            }
            None => {
                reps.push(s);
                hit.push(0);
                thru.resize(reps.len() * bw, 0);
                touch.resize(reps.len() * bw, 0);
                reps.len() - 1
            }
        };
        for j in 0..bw {
            thru[c * bw + j] |= whole[j];
            touch[c * bw + j] |= mine[j];
        }
        for &(b, lo, hi) in &live[k] {
            occ[b as usize].push((c as u32, lo, hi));
        }
    }
    if shared { Some(to) } else { None }
}

/// Positions for a straight-line body, including chains of unconditional jumps.
/// Require every block in the chain; all other CFGs keep the full lifetime analysis.
pub fn slot_linear_positions(f: &Func) -> Option<Vec<u32>> {
    if f.blocks.is_empty() || f.blocks.iter().any(|b| matches!(b.term, Term::Branch(..) | Term::BranchCmp(..) | Term::Invoke(..))) {
        return None;
    }
    let mut positions = vec![u32::MAX; f.blocks.len()];
    let (mut b, mut pos, mut seen) = (0usize, 0u32, 0usize);
    loop {
        if positions[b] != u32::MAX {
            return None;
        }
        positions[b] = pos;
        seen += 1;
        pos += 2 * f.blocks.insts(b).len() as u32 + 2;
        match f.blocks[b].term {
            Term::Jump(next) => b = next as usize,
            any_ret!() | Term::Unreachable | Term::Resume => return (seen == f.blocks.len()).then_some(positions),
            Term::Branch(..) | Term::BranchCmp(..) | Term::Switch(..) | Term::Invoke(..) => return None,
        }
    }
}

/// Where each candidate is live: its intervals in the blocks it is live in part of, and as a bit
/// per block (`nb.div_ceil(64)` words per candidate) the blocks it is live all through. A slot
/// live across a big function, as each one a call may keep the address of, has one interval at
/// most per block that accesses it.
pub fn slot_live_intervals(f: &Func, cand: &[usize], der: &[Vec<u32>], acc: &[Vec<(u32, u32, u32)>], ent: &[Vec<Option<bool>>], ext: &[Vec<bool>], kept: &[bool]) -> (Vec<Vec<(u32, u32, u32)>>, Vec<u64>) {
    let nb = f.blocks.len();
    let nc = cand.len();
    // Live intervals per candidate, (block, first, last position) in block order: where the
    // slot may hold a value (W: forward from its accesses, ended by an argument copy's
    // consuming call -- the callee owns the copy, the caller never reads it) that may still be
    // read (R: backward from its reads, ended by a whole write -- a copy over all of it, or the
    // call it is the result buffer of; from everywhere when a call may keep its address: whatever
    // runs later may read it through that copy). Within a block from its entry when live there, else
    // from its first access, to its end when live there, else to its last access.
    // All candidates at once, one bit each (per-candidate walks over the CFG were most of the
    // analysis' cost at cold start: a slot live across a big function walked all of it).
    let w = (nc + 63) / 64;
    // per block: candidates with an access (acc), whose last access is no consuming call (W
    // gen), whose first is a read (R gen), whose accesses neither read first nor kill (R passes)
    let mut has = vec![0u64; nb * w];
    let mut w_gen = vec![0u64; nb * w];
    let mut r_gen = vec![0u64; nb * w];
    let mut r_pass = vec![0u64; nb * w];
    for k in 0..nc {
        let bit = 1u64 << (k % 64);
        for (j, &(b, _, _)) in acc[k].iter().enumerate() {
            let o = b as usize * w + k / 64;
            has[o] |= bit;
            if !ext[k][j] {
                w_gen[o] |= bit;
            }
            match ent[k][j] {
                Some(true) => r_gen[o] |= bit,
                Some(false) => {}
                None => r_pass[o] |= bit,
            }
        }
    }
    // W (forward): w_out = gen | (w_in & !has), w_in = union of the predecessors' w_out
    // R (backward): r_in = gen | (r_out & (!has | pass)), r_out = union of the successors' r_in
    let mut w_in = vec![0u64; nb * w];
    let mut w_out = w_gen.clone();
    let mut r_in = r_gen.clone();
    let mut r_out = vec![0u64; nb * w];
    let mut keep = vec![0u64; w];
    for (k, _) in cand.iter().enumerate().filter(|x| kept[*x.1]) {
        keep[k / 64] |= 1 << (k % 64);
    }
    for (o, x) in r_in.iter_mut().zip(&mut r_out).enumerate() {
        *x.0 |= keep[o % w];
        *x.1 |= keep[o % w];
    }
    let order = block_rpo(f);
    // without a loop (every edge goes later in the order) one sweep per direction is the fixed
    // point; with one, sweeps run until nothing changes
    let loops = has_back_edge(f, &order);
    // predecessors: block b's are preds[preds_at[b]..preds_at[b + 1]]
    let mut preds_at = vec![0u32; nb + 1];
    for b in &f.blocks {
        for s in b.term.succs(&f.ops) {
            preds_at[s as usize + 1] += 1;
        }
    }
    for b in 0..nb {
        preds_at[b + 1] += preds_at[b];
    }
    let mut preds = vec![0u32; preds_at[nb] as usize];
    let mut fill = preds_at.clone();
    for (bi, b) in f.blocks.iter().enumerate() {
        for s in b.term.succs(&f.ops) {
            preds[fill[s as usize] as usize] = bi as u32;
            fill[s as usize] += 1;
        }
    }
    let mut changed = true;
    while changed {
        changed = false;
        for &b in &order {
            let b = b as usize;
            let into = &preds[preds_at[b] as usize..preds_at[b + 1] as usize];
            for j in 0..w {
                let mut x = 0u64;
                for &pb in into {
                    x |= w_out[pb as usize * w + j];
                }
                let o = b * w + j;
                let y = w_gen[o] | (x & !has[o]);
                if x != w_in[o] || y != w_out[o] {
                    w_in[o] = x;
                    w_out[o] = y;
                    changed = true;
                }
            }
        }
        changed &= loops;
    }
    changed = true;
    while changed {
        changed = false;
        for &b in order.iter().rev() {
            let b = b as usize;
            let at = b * w;
            for s in f.blocks[b].term.succs(&f.ops) {
                for j in 0..w {
                    // (r_out only grows: successors' sets only do)
                    let x = r_out[at + j] | r_in[s as usize * w + j];
                    changed |= x != r_out[at + j];
                    r_out[at + j] = x;
                }
            }
            for j in 0..w {
                let o = at + j;
                // (r_in only grows: it starts full for a kept slot)
                let y = r_in[o] | r_gen[o] | (r_out[o] & (!has[o] | r_pass[o]));
                changed |= y != r_in[o];
                r_in[o] = y;
            }
        }
        changed &= loops;
    }
    // intervals, in block order: within a block from its entry when live there, else from the
    // first access, to its end when live there, else to the last access
    let bw = nb.div_ceil(64);
    let mut live: Vec<Vec<(u32, u32, u32)>> = vec![Vec::new(); nc];
    let mut through = vec![0u64; nc * bw];
    let mut ai = vec![0usize; nc];
    for b in 0..nb {
        let end = 2 * f.blocks.insts(b).len() as u32 + 1;
        for j in 0..w {
            let o = b * w + j;
            let lin = w_in[o] & r_in[o];
            let lout = w_out[o] & r_out[o];
            let mut m = lin | lout | has[o];
            while m != 0 {
                let t = m.trailing_zeros();
                m &= m - 1;
                let k = j * 64 + t as usize;
                let (li, lo) = (lin >> t & 1 != 0, lout >> t & 1 != 0);
                let (mut x, mut y) = (0, end);
                if has[o] >> t & 1 != 0 {
                    let a = acc[k][ai[k]];
                    ai[k] += 1;
                    if !li { x = a.1; }
                    if !lo { y = a.2; }
                }
                if x == 0 && y == end {
                    through[k * bw + b / 64] |= 1 << (b % 64);
                } else {
                    live[k].push((b as u32, x, y));
                }
            }
        }
    }
    // Lowered code (a baseline body: no pass has moved anything): lowering emits one SlotAddr
    // per slot, where the slot's value begins (the temporary, the `let`, the call's result
    // buffer or argument copy), so a slot's earlier contents are dead whenever its SlotAddr runs
    // -- a temporary inside a loop body is a new one per iteration (rustc: StorageLive). And
    // memory a slot that does not escape can be reached only through values derived from its
    // address. So such a slot is live only where one of those values is: in a loop that frees
    // what the reachability above cannot (it makes every slot a loop body touches live around
    // the whole loop). Passes move, sink and duplicate SlotAddrs (and inlined bodies come
    // optimised), so this holds only for `Slot::born` slots of a baseline body.
    let born: Vec<bool> = f.slots.iter().zip(kept).map(|(s, &kept)| s.born() && !kept).collect();
    if f.baseline() && cand.iter().any(|&s| born[s]) {
        born_liveness(f, cand, der, &born, &mut live, &mut through, &order, loops);
    }
    (live, through)
}

/// Per vreg: defined once, by a SlotAddr (the slot's own address, offset 0).
pub fn slot_addr_vregs(f: &Func) -> Vec<bool> {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    let mut sa = vec![false; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
            if let Inst::SlotAddr(d, _) = i {
                sa[d.0 as usize] = true;
            }
        }
    }
    (0..nv).map(|v| sa[v] && ndef[v] == 1).collect()
}

/// Per value: its frame position (`at[slot] + offset`, slot_layout's numbering) when its one
/// definition is a slot address, or a single-definition Mov / constant Add of one; i64::MIN
/// otherwise. Slot colouring gives a slot copied whole into another, and dead after, the
/// destination's storage (slot_colors_used): that Copy has the same position on both sides
/// and moves nothing, so the backends emit no code for it (its loads would also wait on the
/// narrow stores that just built the value: a failed store forward per copy).
pub fn slot_addr_positions(f: &Func, at: &[i64]) -> Vec<i64> {
    let nv = f.vregs.len();
    let mut ndef = vec![0u32; nv];
    for p in &f.params {
        ndef[p.vreg.0 as usize] += 1;
    }
    for b in &f.blocks {
        for i in b.insts {
            for_defs(&f.ops, i, |d| ndef[d.0 as usize] += 1);
        }
    }
    let mut pos = vec![i64::MIN; nv];
    for b in &f.blocks {
        for i in b.insts {
            if let Inst::SlotAddr(d, s) = i {
                if ndef[d.0 as usize] == 1 {
                    if let Some(&a) = at.get(*s as usize) {
                        pos[d.0 as usize] = a;
                    }
                }
            }
        }
    }
    let mut grew = true;
    while grew {
        grew = false;
        for b in &f.blocks {
            for i in b.insts {
                let (d, s, k) = match i {
                    Inst::Mov(d, s) => (*d, *s, 0),
                    Inst::IBinI(IOp::Add, IntTy { bits: 64, .. }, d, s, k) => (*d, *s, *k),
                    _ => continue,
                };
                // a frame position grows downwards: slot bytes at `at - offset`
                if ndef[d.0 as usize] == 1 && pos[d.0 as usize] == i64::MIN && pos[s.0 as usize] != i64::MIN {
                    pos[d.0 as usize] = pos[s.0 as usize] - k;
                    grew = true;
                }
            }
        }
    }
    pos
}

/// `Copy(dst, src, n)` with both addresses at known frame positions (`slot_addr_positions`) whose
/// byte ranges overlap but are not the same bytes: `dst - src` in bytes, else 0. Copy is memcpy
/// (no pass may make such a copy: rir `overlapping_copy`), but the frame layout shares storage
/// too, so the backends check the final layout: under RELAX_VERIFY_PASSES such a copy fails
/// the build, elsewhere it is emitted in memmove order -- a correct copy, never a wrong one.
pub fn copy_overlap(pos: &[i64], dst: VReg, src: VReg, n: u32) -> i64 {
    let (Some(&pd), Some(&ps)) = (pos.get(dst.0 as usize), pos.get(src.0 as usize)) else { return 0 };
    if pd == i64::MIN || ps == i64::MIN {
        return 0;
    }
    // positions grow downwards: an address is the frame base minus its position
    let delta = ps - pd;
    if delta != 0 && delta.unsigned_abs() < n as u64 { delta } else { 0 }
}

/// The first copy of `f` that `copy_overlap` finds in the final layout, described (the backends'
/// verify-mode build error).
pub fn overlapping_copy_at(f: &Func, pos: &[i64]) -> Option<String> {
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in b.insts {
            if let Inst::Copy(d, s, n) = i {
                let delta = copy_overlap(pos, *d, *s, *n);
                if delta != 0 {
                    return Some(format!("{}: b{} copy between overlapping frame bytes (dst - src = {} of {} bytes): {:?}", f.name(), bi, delta, n, i));
                }
            }
        }
    }
    None
}

/// The pieces (offset, width) a backend copies `n` bytes in: 16-byte pieces, then 8/4/2/1 --
/// in this order when the destination is below the source (or apart from it), reversed when it
/// is above: each piece is loaded whole before it is stored, so no piece reads a byte an
/// earlier piece wrote (memmove order).
pub fn copy_pieces(n: u32, wide: u32, dst_above: bool) -> Vec<(i32, u8)> {
    let mut v = Vec::new();
    let mut o = 0u32;
    for w in [wide, 8, 4, 2, 1] {
        if w == 0 {
            continue;
        }
        while o + w <= n {
            v.push((o as i32, w as u8));
            o += w;
        }
    }
    if dst_above {
        v.reverse();
    }
    v
}

/// Every block once: reverse postorder of those reachable from the entry, then the others in
/// index order (dataflow sweeps in this order settle in about loop depth + 2 passes; lowering's
/// block numbers are not in flow order -- a join is made before the blocks that reach it).
pub fn block_rpo(f: &Func) -> Vec<u32> {
    let (mut order, seen) = reachable_rpo(f);
    order.extend((0..f.blocks.len() as u32).filter(|&b| !seen[b as usize]));
    order
}

/// Reverse postorder and the reachable set from the same traversal.
pub fn reachable_rpo(f: &Func) -> (Vec<u32>, Vec<bool>) {
    let nb = f.blocks.len();
    let mut seen = vec![false; nb];
    let mut post: Vec<u32> = Vec::with_capacity(nb);
    let mut stack: Vec<(u32, crate::rir::Succs)> = Vec::new();
    if nb > 0 {
        seen[0] = true;
        stack.push((0, f.blocks[0].term.succs(&f.ops)));
    }
    while let Some((b, it)) = stack.last_mut() {
        match it.next() {
            Some(s) if !seen[s as usize] => {
                seen[s as usize] = true;
                stack.push((s, f.blocks[s as usize].term.succs(&f.ops)));
            }
            Some(_) => {}
            None => {
                post.push(*b);
                stack.pop();
            }
        }
    }
    post.reverse();
    (post, seen)
}

/// Whether some edge goes to a block no later in `order` (`block_rpo`'s): without one every
/// block's predecessors come before it, and one sweep settles a dataflow in that order.
fn has_back_edge(f: &Func, order: &[u32]) -> bool {
    let mut at = vec![0u32; f.blocks.len()];
    for (k, &b) in order.iter().enumerate() {
        at[b as usize] = k as u32;
    }
    f.blocks.iter().enumerate().any(|(b, blk)| blk.term.succs(&f.ops).any(|s| at[s as usize] <= at[b]))
}

/// `slot_colors` for the candidates in `born_slots` of a baseline body: their intervals narrowed
/// to where a value derived from their address is live (backward liveness of those values;
/// within a block from the entry when one is live in, else from its first reference, to the
/// end when one is live out, else to its last reference).
/// `order`: the blocks (`block_rpo`); `loops`: whether `f` has a loop.
fn born_liveness(f: &Func, cand: &[usize], der: &[Vec<u32>], born_slots: &[bool], live: &mut [Vec<(u32, u32, u32)>], through: &mut [u64], order: &[u32], loops: bool) {
    let nb = f.blocks.len();
    let ns = f.slots.len();
    let nc = cand.len();
    let mut ci = vec![usize::MAX; ns];
    for (k, &s) in cand.iter().enumerate() {
        if born_slots[s] {
            ci[s] = k;
        }
    }
    // the values that may point into a born candidate, numbered
    let mut idx = vec![u32::MAX; der.len()];
    let mut vals: Vec<u32> = Vec::new();
    for (v, d) in der.iter().enumerate() {
        if d.iter().any(|&s| ci[s as usize] != usize::MAX) {
            idx[v] = vals.len() as u32;
            vals.push(v as u32);
        }
    }
    if vals.is_empty() {
        return;
    }
    let nx = vals.len();
    // their references in code order, (value << 1 | defines, position): block b's are
    // refs[refs_at[b]..refs_at[b + 1]]. A value is live between blocks only if some block
    // reads it before defining it there; the others (`across` u32::MAX) take no part in the
    // dataflow, the rest are numbered for it
    let mut refs: Vec<(u32, u32)> = Vec::new();
    let mut refs_at: Vec<u32> = Vec::with_capacity(nb + 1);
    let mut defined_in = vec![u32::MAX; nx];
    let mut across = vec![u32::MAX; nx];
    let mut na = 0u32;
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        refs_at.push(refs.len() as u32);
        let mut read = |v: VReg, p: u32, refs: &mut Vec<(u32, u32)>, defined_in: &[u32]| {
            let x = idx[v.0 as usize];
            if x != u32::MAX {
                if defined_in[x as usize] != bi as u32 && across[x as usize] == u32::MAX {
                    across[x as usize] = na;
                    na += 1;
                }
                refs.push((x << 1, p));
            }
        };
        for (ii, i) in b.insts.iter().enumerate() {
            // positions as slot_colors' (a reference takes both of its instruction's)
            let p = 2 * ii as u32;
            for_uses(&f.ops, i, |v| read(v, p, &mut refs, &defined_in));
            for_defs(&f.ops, i, |v| {
                let x = idx[v.0 as usize];
                if x != u32::MAX {
                    defined_in[x as usize] = bi as u32;
                    refs.push((x << 1 | 1, p));
                }
            });
        }
        term_uses(&f.ops, &b.term, &mut tu);
        for v in &tu {
            read(*v, 2 * b.insts.len() as u32, &mut refs, &defined_in);
        }
    }
    refs_at.push(refs.len() as u32);
    let w = (na as usize + 63) / 64;
    // live_in = gen | (live_out & !kill), live_out = union of the successors' live_in
    let mut lin = vec![0u64; nb * w];
    let mut lout = vec![0u64; nb * w];
    let mut value_of = vec![0u32; na as usize];
    if w > 0 {
        for (x, &a) in across.iter().enumerate() {
            if a != u32::MAX {
                value_of[a as usize] = x as u32;
            }
        }
        // per block: values used before any def (gen), defined (kill)
        let mut gen = vec![0u64; nb * w];
        let mut kill = vec![0u64; nb * w];
        for bi in 0..nb {
            for &(r, _) in &refs[refs_at[bi] as usize..refs_at[bi + 1] as usize] {
                let a = across[(r >> 1) as usize];
                if a == u32::MAX {
                    continue;
                }
                let (o, bit) = (bi * w + a as usize / 64, 1u64 << (a % 64));
                if r & 1 != 0 {
                    kill[o] |= bit;
                } else if kill[o] & bit == 0 {
                    gen[o] |= bit;
                }
            }
        }
        let mut changed = true;
        while changed {
            changed = false;
            for &bi in order.iter().rev() {
                let bi = bi as usize;
                let at = bi * w;
                for s in f.blocks[bi].term.succs(&f.ops) {
                    for j in 0..w {
                        let o = lout[at + j] | lin[s as usize * w + j];
                        changed |= o != lout[at + j];
                        lout[at + j] = o;
                    }
                }
                for j in 0..w {
                    let i = gen[at + j] | (lout[at + j] & !kill[at + j]);
                    changed |= i != lin[at + j];
                    lin[at + j] = i;
                }
            }
            changed &= loops;
        }
    }
    // per block: each present value's interval, then each born candidate's (their hull)
    let mut born: Vec<Vec<(u32, u32, u32)>> = vec![Vec::new(); nc];
    let mut first = vec![u32::MAX; nx];
    let mut last = vec![0u32; nx];
    let mut touched: Vec<usize> = Vec::new();
    let mut present: Vec<usize> = Vec::new();
    let has = |set: &[u64], a: u32| a != u32::MAX && set[a as usize / 64] & (1 << (a % 64)) != 0;
    for (bi, b) in f.blocks.iter().enumerate() {
        touched.clear();
        for &(r, p) in &refs[refs_at[bi] as usize..refs_at[bi + 1] as usize] {
            let x = (r >> 1) as usize;
            if first[x] == u32::MAX {
                first[x] = p;
                touched.push(x);
            }
            last[x] = p + 1;
        }
        let end = 2 * b.insts.len() as u32 + 1;
        let (li, lo) = (&lin[bi * w..(bi + 1) * w], &lout[bi * w..(bi + 1) * w]);
        present.clear();
        present.extend_from_slice(&touched);
        for j in 0..w {
            let mut m = li[j] | lo[j];
            while m != 0 {
                let x = value_of[j * 64 + m.trailing_zeros() as usize] as usize;
                m &= m - 1;
                if first[x] == u32::MAX {
                    present.push(x);
                }
            }
        }
        for &x in &present {
            let a = if has(li, across[x]) || first[x] == u32::MAX { 0 } else { first[x] };
            let z = if has(lo, across[x]) || first[x] == u32::MAX { end } else { last[x] };
            for &s in &der[vals[x] as usize] {
                let k = ci[s as usize];
                if k == usize::MAX {
                    continue;
                }
                match born[k].last_mut() {
                    Some(e) if e.0 == bi as u32 => {
                        e.1 = e.1.min(a);
                        e.2 = e.2.max(z);
                    }
                    _ => born[k].push((bi as u32, a, z)),
                }
            }
        }
        for &x in &touched {
            first[x] = u32::MAX;
        }
    }
    // narrowed: the intersection of both (each covers every position the slot is live at)
    let bw = nb.div_ceil(64);
    for (k, &s) in cand.iter().enumerate() {
        if !born_slots[s] {
            continue;
        }
        let whole = &mut through[k * bw..(k + 1) * bw];
        let mut out = Vec::new();
        let mut part = live[k].iter().peekable();
        let mut still = vec![0u64; bw];
        for &(blk, x, y) in &born[k] {
            let (j, bit) = (blk as usize / 64, 1u64 << (blk % 64));
            while part.next_if(|p| p.0 < blk).is_some() {}
            let (lo, hi) = if whole[j] & bit != 0 {
                (x, y)
            } else if let Some(p) = part.next_if(|p| p.0 == blk) {
                (x.max(p.1), y.min(p.2))
            } else {
                continue;
            };
            if lo == 0 && hi == 2 * f.blocks.insts(blk as usize).len() as u32 + 1 {
                still[j] |= bit;
            } else if lo <= hi {
                out.push((blk, lo, hi));
            }
        }
        whole.copy_from_slice(&still);
        live[k] = out;
    }
}

/// The alignment of the base a frame's slots are laid out below (x64's rbp, arm64's fp, wasm's
/// frame pointer): a slot aligned beyond it is not aligned by its offset alone.
pub const FRAME_BASE_ALIGN: u32 = 16;

/// The frame offsets of a function's stack slots: `off` is where the slot area starts (bytes
/// below the frame's base); each slot something addresses gets the end of its storage
/// (offset of its lowest byte below the base, its alignment respected), slots sharing storage
/// (`slot_colors`) the same; unaddressed slots take no space. Returns the offsets, the new end
/// of the area, and per slot its storage's alignment when that is above FRAME_BASE_ALIGN (else
/// 0). `share` false (RELAX_OPT=-slotcolor): every slot keeps its own storage. `pad_over`: such
/// a storage gets room to be aligned at run time (its offset 16-aligned, align - 16 bytes more:
/// the native backends keep its aligned address in a frame cell); without it its offset is
/// aligned, and the frame's base must be (wasm aligns its frame pointer).
pub fn slot_layout(f: &Func, off: i64, share: bool, pad_over: bool) -> (Vec<i64>, i64, Vec<u32>) {
    slot_layout_min(f, off, share, pad_over, SLOT_SHARE_MIN_BYTES)
}

pub fn slot_layout_min(f: &Func, off: i64, share: bool, pad_over: bool, min_share_bytes: u64) -> (Vec<i64>, i64, Vec<u32>) {
    layout(f, off, share, |_| 1, pad_over, min_share_bytes)
}

/// One storage of `size` bytes aligned to `al` below `off` (slot_layout): its offset, and its
/// alignment when that is above the base's
fn place_storage(off: &mut i64, size: u32, al: u32, pad_over: bool) -> (i64, u32) {
    let (al, base) = (al.max(1) as i64, FRAME_BASE_ALIGN as i64);
    let (need, to) = if al <= base { (size as i64, al) } else if pad_over { (size as i64 + al - base, base) } else { (size as i64, al) };
    *off = (*off + need + to - 1) / to * to;
    (*off, if al > base { al as u32 } else { 0 })
}

/// `slot_layout` with each storage aligned to at least `min_align(size)` (arm64: 8-byte and
/// 16-byte aggregates on 8 / 16, so their 8-byte fields and q pairs take scaled immediate
/// offsets instead of an offset register)
pub fn slot_layout_aligned(f: &Func, off: i64, share: bool, min_align: fn(u32) -> u32, pad_over: bool) -> (Vec<i64>, i64, Vec<u32>) {
    layout(f, off, share, min_align, pad_over, SLOT_SHARE_MIN_BYTES)
}

fn layout(f: &Func, mut off: i64, share: bool, min_align: fn(u32) -> u32, pad_over: bool, min_share_bytes: u64) -> (Vec<i64>, i64, Vec<u32>) {
    let ns = f.slots.len();
    if ns == 0 {
        return (Vec::new(), off, Vec::new());
    }
    let used = crate::rir::used_slots(f);
    // Small baseline frames do not repay the address/lifetime analysis. Colour every sizeable
    // one, however few its slots: recursive parsers and kernel stacks rely on the savings.
    let share = share && (!f.baseline() || baseline_worth_sharing(f, &used));
    let thresholds = SlotThresholds { slot: SLOT_SHARE_MIN, total: min_share_bytes };
    let to = if share { slot_colors_used(f, thresholds, &used) } else { None };
    let mut at = vec![off; ns];
    let mut over = vec![0u32; ns];
    let Some(to) = to else {
        for (s, slot) in f.slots.iter().enumerate() {
            if used[s] {
                (at[s], over[s]) = place_storage(&mut off, slot.size, slot.align().max(min_align(slot.size)), pad_over);
            }
        }
        return (at, off, over);
    };
    // a shared storage's size and alignment: its members' largest
    let mut size: Vec<u32> = f.slots.iter().map(|s| s.size).collect();
    let mut align: Vec<u32> = f.slots.iter().map(|s| s.align().max(1)).collect();
    for s in 0..ns {
        let r = to[s] as usize;
        if r != s && used[s] {
            size[r] = size[r].max(f.slots[s].size);
            align[r] = align[r].max(f.slots[s].align().max(1));
        }
    }
    for s in 0..ns {
        if !used[s] || to[s] as usize != s {
            continue;
        }
        (at[s], over[s]) = place_storage(&mut off, size[s], align[s].max(min_align(size[s])), pad_over);
    }
    for s in 0..ns {
        if to[s] as usize != s {
            at[s] = at[to[s] as usize];
            over[s] = over[to[s] as usize];
        }
    }
    (at, off, over)
}

/// Whether a baseline frame is worth `slot_colors_used`: two addressed slots or more, and either
/// a large one or a large sum.
fn baseline_worth_sharing(f: &Func, used: &[bool]) -> bool {
    let (mut n, mut largest, mut total) = (0, 0, 0u64);
    for (s, _) in f.slots.iter().zip(used).filter(|x| *x.1) {
        n += 1;
        largest = largest.max(s.size);
        total += u64::from(s.size);
    }
    n >= 2 && (largest >= BASELINE_SLOT_SHARE_LARGE || total >= BASELINE_SLOT_SHARE_MIN_BYTES)
}

/// slots from this size up share storage when their lifetimes cannot overlap (slot_layout)
pub const SLOT_SHARE_MIN: u32 = 8;

/// functions whose slots of that size take less than this keep them apart (slot_colors)
pub const SLOT_SHARE_MIN_BYTES: u64 = 256;
const BASELINE_SLOT_SHARE_MIN_BYTES: u64 = 4096;
const BASELINE_SLOT_SHARE_LARGE: u32 = 512;

/// color_slots' address analysis: the SET of slots (up to SLOT_SET_MAX) each value may point
/// into -- through moves, address arithmetic, selects and calls (a call's results may point
/// into any slot its arguments point into: `slice::get(&a, &b) -> &T`); a value that may point
/// into several slots keeps all of them live where it is used, instead of making them escape.
/// Returns the sets, then per slot: `esc`, an address into it is stored to memory, returned, or in a
/// set too big; whether it is an argument copy its one call consumes; and `kept`, a call may keep
/// an address into it: every later read of memory may be one of the slot.
pub fn slot_sets(f: &Func) -> Option<(Vec<Vec<u32>>, Vec<bool>, Vec<bool>, Vec<bool>)> {
    const SLOT_SET_MAX: usize = 4;
    let ns = f.slots.len();
    let nv = f.vregs.len();
    let mut der: Vec<Vec<u32>> = vec![Vec::new(); nv];
    let mut esc = vec![false; ns];
    let mut changed = true;
    let mut rounds = 0;
    let mut src: Vec<u32> = Vec::new();
    // per value: the last round that read its set. A round in which no set grew after it was
    // read is the fixed point: the next one would change nothing
    let mut read_in = vec![0u8; nv];
    while changed && rounds < 16 {
        changed = false;
        rounds += 1;
        let mut stale = false;
        for b in &f.blocks {
            for i in b.insts {
                src.clear();
                match i {
                    Inst::SlotAddr(_, s) => src.push(*s),
                    Inst::Load(..) | Inst::LoadX(..) | Inst::VLoad(..) | Inst::VLoadX(..) | Inst::VMaskLoad(..) | Inst::AtomicLoad(..) | Inst::Iconst(..) | Inst::Fconst(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::TlsAddr(..) | Inst::TlsStatic(..) | Inst::VConst(..) => continue,
                    // a call's results do not point into its own memory (a result buffer, an
                    // argument copy: see below; a copy that turns out not to be one escapes)
                    _ if let Some(call @ CallRef { callee: c, args, rets, .. }) = f.ops.as_call(i) => {
                        if rets.is_empty() {
                            continue;
                        }
                        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
                            read_in[v.0 as usize] = rounds;
                            src.extend(der[v.0 as usize].iter().copied());
                        }
                        let sret = matches!(c, Callee::Fn(_)) && call.sret();
                        for (k, a) in args.iter().enumerate() {
                            read_in[a.0 as usize] = rounds;
                            let d = &der[a.0 as usize];
                            if (sret && k == 0) || matches!(d.as_slice(), [x] if f.slots[*x as usize].arg()) {
                                continue;
                            }
                            for &x in d {
                                if !src.contains(&x) {
                                    src.push(x);
                                }
                            }
                        }
                    }
                    _ => {
                        let mut has_def = false;
                        for_defs(&f.ops, i, |_| has_def = true);
                        if !has_def {
                            continue;
                        }
                        for_uses(&f.ops, i, |v| {
                            read_in[v.0 as usize] = rounds;
                            for &d in &der[v.0 as usize] {
                                if !src.contains(&d) {
                                    src.push(d);
                                }
                            }
                        });
                    }
                }
                if src.is_empty() {
                    continue;
                }
                for_defs(&f.ops, i, |d| {
                    let cur = &mut der[d.0 as usize];
                    for &s in &src {
                        if cur.contains(&s) {
                            continue;
                        }
                        if cur.len() == SLOT_SET_MAX {
                            // Every possible slot escapes, including later additions. Keep the
                            // mixed set stable so discarded members cannot restart the scan.
                            for &slot in cur.iter() {
                                esc[slot as usize] = true;
                            }
                            esc[s as usize] = true;
                            continue;
                        }
                        cur.push(s);
                        changed = true;
                        stale |= read_in[d.0 as usize] == rounds;
                    }
                });
            }
        }
        // (the last round allowed still counts as unsettled when it changed a set)
        if !stale && rounds < 16 {
            changed = false;
        }
    }
    if changed {
        return None;
    }
    let mark = |v: VReg, esc: &mut Vec<bool>| {
        for &s in &der[v.0 as usize] {
            esc[s as usize] = true;
        }
    };
    // one walk: addresses stored or returned escape; the calls; and what disqualifies an
    // argument copy
    // A discarded member could be read through the mixed pointer after the call.
    let mut arg_ok: Vec<bool> = f.slots.iter().zip(&esc).map(|(s, &escaped)| s.arg() && !escaped).collect();
    let any_arg = arg_ok.iter().any(|x| *x);
    let mut calls: Vec<&Inst> = Vec::new();
    for b in &f.blocks {
        for i in b.insts {
            match i {
                Inst::Store(_, _, _, v) | Inst::StoreX(_, _, _, _, _, v) | Inst::VStore(_, _, v) | Inst::VStoreX(_, _, _, _, v) | Inst::AtomicStore(_, _, _, v) | Inst::AtomicRmw(_, _, _, _, _, v) => mark(*v, &mut esc),
                Inst::AtomicCas(_, _, _, _, _, e, n) => {
                    mark(*e, &mut esc);
                    mark(*n, &mut esc);
                }
                // (the mask as well as the stored lanes: conservatively)
                Inst::VMaskStore(_, _, v, _, m) => {
                    mark(*v, &mut esc);
                    mark(*m, &mut esc);
                }
                any_call!() => calls.push(i),
                _ => {}
            }
            if any_arg {
                if let Inst::Load(_, _, a, _) | Inst::LoadX(_, _, a, ..) | Inst::VLoad(_, a, _) | Inst::VLoadX(_, a, ..) | Inst::VMaskLoad(_, a, ..) | Inst::VGather(_, a, _) | Inst::VTbl(_, a, _, _) | Inst::AtomicLoad(_, _, _, a) | Inst::AtomicRmw(_, _, _, _, a, _) | Inst::AtomicCas(_, _, _, _, a, _, _) | Inst::Copy(_, a, _) = i {
                    for &d in &der[a.0 as usize] {
                        arg_ok[d as usize] = false;
                    }
                }
            }
        }
        if let Some(vs) = f.ops.as_ret(&b.term) {
            for v in vs {
                mark(*v, &mut esc);
            }
        }
    }
    // a slot address handed to a call: the callee may store it, in memory another argument points
    // to (an iterator adapter built into its result buffer keeps `&hist`:
    // `hist.iter().enumerate().take(n)` not inlined), in the slot itself or in a static or
    // thread-local, and later reads of that memory are loads, invisible to `der` -- the slot is
    // `kept`, unless the callee is known to keep no copy (`keeps_no_copy`). (deflate's
    // radix_sort_symbols: `offsets` was coloured onto `hist`, dead by `der` after the adapter call
    // while the loop still read it through the adapter.)
    // The call's own memory is not kept: a result buffer (the first argument of a call returning
    // in memory: `CALL_SRET`) and a by-value argument copy (`Slot::arg`) -- the callee writes the
    // result / owns the copy and keeps no pointer to either past the call (rustc: indirect
    // arguments and the indirect return place are `noalias captures(address)`: no access through
    // a kept pointer after the return). A copy counts as one only while it is what lowering made:
    // handed to one call, as one argument, never read, nor mixed with other slots' addresses
    // (passes such as destination forwarding may give it other uses).
    if any_arg {
        let mut handed = vec![0u32; ns];
        let one = |v: VReg| -> Option<usize> {
            match der[v.0 as usize].as_slice() {
                [s] => Some(*s as usize),
                _ => None,
            }
        };
        for i in &calls {
            let Some(CallRef { callee: c, args, .. }) = f.ops.as_call(i) else { continue };
            if let Callee::Indirect(v) | Callee::CIndirect(v, _) = c {
                for &d in &der[v.0 as usize] {
                    arg_ok[d as usize] = false;
                }
            }
            for a in args {
                match one(*a) {
                    Some(d) => handed[d] += 1,
                    None => {
                        for &d in &der[a.0 as usize] {
                            arg_ok[d as usize] = false;
                        }
                    }
                }
            }
        }
        for d in 0..ns {
            if handed[d] != 1 {
                arg_ok[d] = false;
            }
            // the derivation above left its call results out
            if f.slots[d].arg() && !arg_ok[d] {
                esc[d] = true;
            }
        }
    }
    let mut kept = vec![false; ns];
    for i in &calls {
        let Some(call @ CallRef { callee: c, args, .. }) = f.ops.as_call(i) else { continue };
        let sret = matches!(c, Callee::Fn(_)) && call.sret();
        for (k, a) in args.iter().enumerate() {
            let into = &der[a.0 as usize];
            if into.is_empty() || (sret && k == 0) || matches!(into.as_slice(), [d] if arg_ok[*d as usize]) || crate::passes::keeps_no_copy(f, call, k) {
                continue;
            }
            for &s in into {
                kept[s as usize] = true;
            }
        }
    }
    Some((der, esc, arg_ok, kept))
}

/// Whether block b's return may branch to another's epilogue: that is one more taken branch, for
/// returns that run on less than a fifth of the calls. Without frequencies none is known to.
pub(crate) fn cold_return(freq: Option<&[f32]>, b: usize) -> bool {
    freq.is_some_and(|fr| fr[b] < fr[0] * 0.2)
}

#[cfg(all(test, unix, any(target_arch = "aarch64", target_arch = "x86_64")))]
mod tests {
    use super::*;
    #[cfg(target_arch = "aarch64")]
    use crate::arm64::{compile_freq, Env};
    #[cfg(target_arch = "x86_64")]
    use crate::x64::{compile_freq, Env};
    use std::cell::{Cell, RefCell};

    const HELD: usize = 10;

    thread_local! {
        /// the body under test: its code's start and length, and its unwind trailer
        static BODY: RefCell<Option<(u64, u64, UnwindInfo)>> = const { RefCell::new(None) };
        static WALKS: Cell<usize> = const { Cell::new(0) };
    }

    /// The probe, called by the body under test (through `probe_entry`) with its frame pointer, the
    /// return address and its stack pointer: what an unwinder finds there.
    extern "C" fn walk(fp: u64, ret: u64, sp: u64, arg: u64) -> u64 {
        BODY.with_borrow(|b| {
            let (code, len, info) = b.as_ref().unwrap();
            assert!((code + 1..code + len).contains(&ret), "the return address is the body's");
            assert_eq!(sp % 16, 0, "sp is aligned at a call");
            assert_eq!(info.fp_from_sp((ret - code) as u32, sp), fp, "the frame is as big as its trailer has it");
            // SAFETY: fp is a live frame record with the saved registers below it.
            let word = |at: u64| unsafe { *(at as *const u64) };
            assert!(word(fp) > fp && !(*code..code + len).contains(&word(fp + 8)), "the record is the caller's");
            // the caller kept 1000, 1001.. in its callee-saved registers
            let mut held: Vec<u64> = (1..=info.saved.len() as u64).filter(|k| info.saved[*k as usize - 1] & 0x100 == 0).map(|k| word(fp - 8 * k)).collect();
            assert!(held.iter().all(|v| (1000..1000 + HELD as u64).contains(v)), "{held:?}");
            let n = held.len();
            held.sort_unstable();
            held.dedup();
            assert_eq!(held.len(), n, "each register in its own cell");
        });
        WALKS.set(WALKS.get() + 1);
        arg * 3 + 1
    }

    /// `walk(fp, return address, sp, argument)` in the place of the called function
    fn probe_entry() -> crate::exec::Code {
        let to = (walk as extern "C" fn(u64, u64, u64, u64) -> u64 as usize as u64).to_le_bytes();
        #[cfg(target_arch = "aarch64")]
        // mov x3, x0; mov x0, x29; mov x1, x30; mov x2, sp; ldr x16, 8; br x16
        let mut code: Vec<u8> = [0xAA00_03E3u32, 0xAA1D_03E0, 0xAA1E_03E1, 0x9100_03E2, 0x5800_0050, 0xD61F_0200].iter().flat_map(|w| w.to_le_bytes()).collect();
        #[cfg(target_arch = "x86_64")]
        // mov rcx, rdi; mov rdi, rbp; mov rsi, [rsp]; lea rdx, [rsp + 8]; jmp [rip]
        let mut code = vec![0x48, 0x89, 0xf9, 0x48, 0x89, 0xef, 0x48, 0x8b, 0x34, 0x24, 0x48, 0x8d, 0x54, 0x24, 0x08, 0xff, 0x25, 0, 0, 0, 0];
        code.extend(to);
        crate::exec::Code::new(&code).unwrap()
    }

    fn put(f: &mut Func, insts: Vec<Inst>, term: Term) {
        let b = f.block() as usize;
        f.blocks.at_mut(b).set_insts(insts, 0);
        f.blocks[b].term = term;
    }

    /// `body(p[HELD], p[HELD + 1], probe)` with p[0..HELD] in registers over the call: their
    /// weighted sum + the result
    fn holder() -> Func {
        let mut f = Func::new("holder".into(), 0);
        let [p, body, probe, n, m, r, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
        let held: [VReg; HELD] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, body, probe]);
        f.push_ret(Cls::I);
        let word = Mem::Int(8, false);
        let mut insts: Vec<Inst> = held.iter().chain([&n, &m]).enumerate().map(|(k, v)| Inst::Load(word, *v, p, 8 * k as i32)).collect();
        insts.push(f.ops.call(Callee::Indirect(body), [n, m, probe], [r]));
        insts.push(Inst::Mov(sum, r));
        for v in held {
            insts.extend([Inst::IBinI(IOp::Mul, U64, sum, sum, 3), Inst::IBin(IOp::Add, U64, sum, sum, v)]);
        }
        put(&mut f, insts, Term::Ret1(sum));
        f.verify().unwrap();
        f
    }

    /// Runs `f(n, m, probe)` under each option: `want`'s results, `walks` calls of the probe.
    fn check(f: &Func, want: impl Fn(u64, u64) -> (u64, usize)) {
        f.verify().unwrap();
        let entry = probe_entry();
        for opt in ["", "-lateframe", "-frameless", "-oneexit", "-trapfree", "-singlepass", "-shortjmp"] {
            let mut options = relax_session::Options::default();
            options.opt.extend(["+checkra".into(), opt.into()]);
            // (every return after the first is a cold one)
            let build = |f: &Func| {
                let freq: Vec<f32> = (0..f.blocks.len()).map(|b| if b == 0 { 1.0 } else { 0.0 }).collect();
                compile_freq(&options, f, &Env::standalone(true), Some(&freq)).unwrap().code
            };
            let (outer, inner) = (build(&holder()), build(f));
            let (outer, body) = (crate::exec::Code::new(&outer).unwrap(), crate::exec::Code::new(&inner).unwrap());
            BODY.set(Some((body.ptr() as u64, inner.len() as u64, split_unwind_info(&inner).host.unwrap())));
            // SAFETY: the code has this signature (integer registers only) and stays mapped.
            let run: extern "C" fn(*const u64, u64, u64) -> u64 = unsafe { std::mem::transmute(outer.ptr()) };
            for n in 0..9 {
                for m in [0, 7, 1 << 33] {
                    let mut p: [u64; HELD + 2] = std::array::from_fn(|k| 1000 + k as u64);
                    (p[HELD], p[HELD + 1]) = (n, m);
                    let (r, walks) = want(n, m);
                    WALKS.set(0);
                    let sum = p[..HELD].iter().fold(r, |s, v| s.wrapping_mul(3).wrapping_add(*v));
                    assert_eq!(run(p.as_ptr(), body.ptr() as u64, entry.ptr() as u64), sum, "{}({n}, {m}) {opt:?}", f.name());
                    assert_eq!(WALKS.get(), walks);
                }
            }
        }
    }

    /// Frames made late, frames of saved registers only, frames with slots and returns that share
    /// an epilogue all look the same to an unwinder at each call, and give the caller back its
    /// registers.
    #[test]
    fn every_frame_shape_unwinds_and_restores_its_callers_registers() {
        let probe = |n: u64| n * 3 + 1;
        let call = |p, a, r| crate::rir::OpPool::default().call(Callee::Indirect(p), [a], [r]);
        let add = |d, a, b| Inst::IBin(IOp::Add, U64, d, a, b);
        let func = |name: &str| {
            let mut f = Func::new(name.into(), 0);
            let [n, m, p] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([n, m, p]);
            f.push_ret(Cls::I);
            (f, n, m, p)
        };

        // the early exit first, two calls behind it (with and without a slot, a float over them)
        for extra in ["late", "late_slot", "late_float"] {
            let (mut f, n, m, p) = func(extra);
            let [a, r, s, t, u, v] = std::array::from_fn(|_| f.vreg(Cls::I));
            let mut code = vec![call(p, a, r), add(t, r, m), call(p, t, s), add(u, s, n), add(u, u, a)];
            match extra {
                "late_slot" => {
                    let slot = f.slot(24, 8);
                    let at = f.vreg(Cls::I);
                    code.splice(0..0, [Inst::SlotAddr(at, slot), Inst::Store(Mem::Int(8, false), at, 8, n)]);
                    code.extend([Inst::Load(Mem::Int(8, false), v, at, 8), add(u, u, v)]);
                }
                "late_float" => {
                    let x = f.vreg(Cls::F64);
                    code.insert(0, Inst::Conv(Conv::IntToF(U64, true), x, n));
                    code.extend([Inst::Conv(Conv::FToInt(true, U64), v, x), add(u, u, v)]);
                }
                _ => code.push(add(u, u, n)),
            }
            let cmp = f.ops.new_cmp(Cmp::K(Cond::Lt, false, n, 2));
            put(&mut f, vec![Inst::IBinI(IOp::Add, U64, a, n, 5)], Term::BranchCmp(cmp, 1, 2));
            put(&mut f, vec![add(v, a, m)], Term::Ret1(v));
            put(&mut f, code, Term::Ret1(u));
            check(&f, |n, m| if n < 2 { (n + 5 + m, 0) } else { (probe(probe(n + 5) + m) + 3 * n + 5, 2) });
        }

        // bare code's value reaches the loop behind the frame as another one, by a copy in a block of
        // its own that is no code
        for float in [false, true] {
            let (mut f, n, m, p) = func(if float { "copied_float" } else { "copied" });
            let cls = if float { Cls::F64 } else { Cls::I };
            let [x, y, y2] = std::array::from_fn(|_| f.vreg(cls));
            let [i, i2, r, out, early] = std::array::from_fn(|_| f.vreg(Cls::I));
            let made = if float { Inst::Conv(Conv::IntToF(U64, true), x, n) } else { Inst::IBinI(IOp::Mul, U64, x, n, 5) };
            let cmp = f.ops.new_cmp(Cmp::K(Cond::Lt, false, n, 2));
            put(&mut f, vec![made, Inst::Iconst(i, 0)], Term::BranchCmp(cmp, 1, 2));
            put(&mut f, vec![Inst::Mov(early, m)], Term::Ret1(early));
            put(&mut f, vec![Inst::Mov(y, x)], Term::Jump(3));
            let mut code = vec![call(p, i, r)];
            if float {
                let z = f.vreg(Cls::F64);
                code.extend([Inst::Conv(Conv::IntToF(U64, true), z, r), Inst::FBin(FOp::Add, true, y2, y, z)]);
            } else {
                code.push(add(y2, y, r));
            }
            code.extend([Inst::Mov(y, y2), Inst::IBinI(IOp::Add, U64, i2, i, 1), Inst::Mov(i, i2)]);
            let cmp = f.ops.new_cmp(Cmp::R(Cond::Lt, false, i, n));
            put(&mut f, code, Term::BranchCmp(cmp, 3, 4));
            put(&mut f, vec![if float { Inst::Conv(Conv::FToInt(true, U64), out, y) } else { Inst::Mov(out, y) }], Term::Ret1(out));
            check(&f, |n, m| if n < 2 { (m, 0) } else { (if float { n } else { 5 * n } + (0..n).map(probe).sum::<u64>(), n as usize) });
        }

        // a call, then one way out per n, with an odd and an even count of saved registers
        for live in 2..7usize {
            let (mut f, n, m, p) = func("exits");
            let keep: Vec<VReg> = (0..live).map(|_| f.vreg(Cls::I)).collect();
            let r = f.vreg(Cls::I);
            let mut code: Vec<Inst> = keep.iter().enumerate().map(|(k, v)| Inst::IBinI(IOp::Mul, U64, *v, m, k as i64 + 2)).collect();
            code.push(call(p, n, r));
            put(&mut f, code, Term::Jump(1));
            for k in 0..4u32 {
                let cmp = f.ops.new_cmp(Cmp::K(Cond::Eq, false, n, k as i64));
                put(&mut f, vec![], Term::BranchCmp(cmp, 2 * k + 2, if k == 3 { 9 } else { 2 * k + 3 }));
                let s = f.vreg(Cls::I);
                let mut code = vec![Inst::IBinI(IOp::Add, U64, s, r, k as i64)];
                code.extend(keep.iter().map(|v| Inst::IBin(if k % 2 == 0 { IOp::Add } else { IOp::Xor }, U64, s, s, *v)));
                put(&mut f, code, Term::Ret1(s));
            }
            put(&mut f, vec![], Term::Ret1(r));
            check(&f, |n, m| {
                let keep = (0..live as u64).map(|k| m * (k + 2));
                (match n {
                    0 | 2 => keep.fold(probe(n) + n, |s, v| s + v),
                    1 | 3 => keep.fold(probe(n) + n, |s, v| s ^ v),
                    _ => probe(n),
                }, 1)
            });
        }
    }
}
