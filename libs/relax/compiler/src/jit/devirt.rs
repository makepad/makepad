//! Guarded devirtualisation of indirect calls.

use super::*;

// ---- Guarded devirtualisation of indirect calls
//
// A fn pointer or vtable entry holds a slot's permanent callable address (its thunk), which a
// tier-up or a live patch never changes. So `call p` is `if p == thunk(k) { call k } else { call p }`
// for any slot k at any time: no assumption to invalidate and nothing to deoptimise. The counted
// build records which addresses each indirect call goes to; the O3 build puts the frequent ones
// in front of the call as direct calls, which its inliner then takes in (inlined copies are
// invalidated by a patch as any inlined callee is: note_inlined_copy).

/// Targets one site remembers, and the calls one of its counts reaches before the site is full:
/// its code then only reads `full` (a record per call made a hot unverified loop several times
/// slower).
pub(super) const IC_WAYS: usize = 4;

pub(super) const IC_SAMPLES: u32 = 1024;

/// What one indirect call of a counted build was seen to call.
#[repr(C)]
pub struct IndirectSiteIc {
    /// observed callee addresses (0: free)
    pub targets: [AtomicU64; IC_WAYS],
    /// calls of each
    pub counts: [AtomicU32; IC_WAYS],
    /// calls of any further address
    pub other: AtomicU32,
    /// nonzero once enough calls are recorded
    pub full: AtomicU32,
}

impl IndirectSiteIc {
    pub(super) fn new() -> Self {
        IndirectSiteIc { targets: [const { AtomicU64::new(0) }; IC_WAYS], counts: [const { AtomicU32::new(0) }; IC_WAYS], other: AtomicU32::new(0), full: AtomicU32::new(0) }
    }

    /// A call to `target`: counted in its way, taking the first free one; in `other` once all
    /// hold different addresses. Atomics only (any thread, a realtime one too).
    pub(super) fn record(&self, target: u64) {
        for (t, n) in self.targets.iter().zip(&self.counts) {
            let mut seen = t.load(Ordering::Relaxed);
            if seen == 0 {
                seen = match t.compare_exchange(0, target, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => target,
                    Err(now) => now,
                };
            }
            if seen == target {
                self.count(n);
                return;
            }
        }
        self.count(&self.other);
    }

    pub(super) fn count(&self, n: &AtomicU32) {
        if n.fetch_add(1, Ordering::Relaxed) >= IC_SAMPLES - 1 {
            self.full.store(1, Ordering::Relaxed);
        }
    }

    pub(super) fn snapshot(&self) -> ([(u64, u32); IC_WAYS], u32) {
        (std::array::from_fn(|k| (self.targets[k].load(Ordering::Relaxed), self.counts[k].load(Ordering::Relaxed))), self.other.load(Ordering::Relaxed))
    }
}

rt_fn! {
/// The counted build's record of an indirect call (ic_instrument).
pub(crate) leaf fn relax_ic_record(site: *const IndirectSiteIc, target: u64) {
    unsafe { &*site }.record(target);
}
}

/// A site's name in two builds of one body: its source position and which indirect call of that
/// position it is, in block order.
pub(super) type IcKey = (u64, u32);

/// The indirect calls (Relax ABI: not `extern "C"` pointers) of `f`: (block, instruction, key).
pub(super) fn indirect_sites(f: &relax_backend::rir::Func) -> Vec<(usize, usize, IcKey)> {
    let mut out = Vec::new();
    let mut nth: HashMap<u64, u32> = HashMap::new();
    for (b, blk) in f.blocks.iter().enumerate() {
        for (i, inst) in blk.insts.iter().enumerate() {
            if matches!(inst, relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Indirect(_), _, _)) {
                let pos = blk.pos.get(i).copied().unwrap_or(blk.term_pos);
                let n = nth.entry(pos).or_insert(0);
                out.push((b, i, (pos, *n)));
                *n += 1;
            }
        }
    }
    out
}

/// A record before each indirect call of `f` that is one of `keys` (a copy of one the optimiser
/// made too: by position): `if !site.full { helper(site, target) }` into that site's `sites`
/// entry. The call moves to the block after, still its last instruction.
pub(super) fn ic_instrument(f: &mut relax_backend::rir::Func, keys: &[IcKey], sites: &'static [IndirectSiteIc], helper: relax_backend::rir::Sym) {
    use relax_backend::rir::{Block, Callee, Cls, Inst, Mem, Term};
    // (backwards: splitting a block leaves the earlier sites where they are)
    for &(b, i, key) in indirect_sites(f).iter().rev() {
        let Some(k) = keys.iter().position(|x| *x == key).or_else(|| keys.iter().position(|x| x.0 == key.0)) else { continue };
        let Some(site) = sites.get(k) else { continue };
        let Inst::Call(Callee::Indirect(target), _, _) = f.blocks[b].insts[i] else { continue };
        f.used_features |= relax_backend::rir::IrFeature::DevirtIc.bit();
        let (at, full, a) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let (pos, count, term_pos) = (key.0, f.blocks[b].count, f.blocks[b].term_pos);
        let (call, record) = (f.blocks.len() as u32, f.blocks.len() as u32 + 1);
        let blk = &mut f.blocks[b];
        let insts = blk.insts.split_off(i);
        let rest_pos = blk.pos.split_off(blk.pos.len().min(i));
        let term = std::mem::replace(&mut blk.term, Term::Branch(full, call, record));
        if blk.pos.len() == blk.insts.len() {
            blk.pos.extend([pos; 2]);
        }
        blk.insts.extend([Inst::Iconst(at, &site.full as *const AtomicU32 as i64), Inst::Load(Mem::Int(4, false), full, at, 0)]);
        f.blocks.push(Block { insts, pos: rest_pos, term, term_pos, count });
        f.blocks.push(Block { insts: vec![Inst::Iconst(a, site as *const IndirectSiteIc as i64), Inst::Call(Callee::Host(helper), vec![a, target], vec![])], pos: vec![pos; 2], term: Term::Jump(call), term_pos, count: count.min(0.0) });
    }
}

/// Calls a site must have made before its record is trusted (fewer under `#[relax_api::devirt]`),
/// the share of them (percent) the guarded targets must cover, and the largest callee body put
/// behind a guard (larger under the hint).
pub(super) const DEVIRT_MIN_CALLS: u64 = 32;

pub(super) const DEVIRT_HINT_MIN_CALLS: u64 = 8;

pub(super) const DEVIRT_SHARE: u64 = 85;

pub(super) const DEVIRT_MAX_INSTS: usize = 200;

pub(super) const DEVIRT_HINT_MAX_INSTS: usize = 600;

/// The fewest targets, most frequent first, that cover DEVIRT_SHARE of a site's calls, and the
/// site's calls. None: too few calls, or all it remembers cover less (a megamorphic site).
pub(super) fn devirt_choose((ways, other): ([(u64, u32); IC_WAYS], u32), min_calls: u64) -> Option<(Vec<(u64, u32)>, u64)> {
    let total = ways.iter().map(|w| w.1 as u64).sum::<u64>() + other as u64;
    if total < min_calls {
        return None;
    }
    let mut seen: Vec<(u64, u32)> = ways.iter().copied().filter(|w| w.0 != 0 && w.1 != 0).collect();
    seen.sort_by(|a, b| b.1.cmp(&a.1));
    let mut covered = 0u64;
    for k in 0..seen.len() {
        covered += seen[k].1 as u64;
        if covered * 100 >= total * DEVIRT_SHARE {
            seen.truncate(k + 1);
            return Some((seen, total));
        }
    }
    None
}

/// An indirect call a counted build recorded: (slot, calls) of its frequent targets, of `total`
/// calls; no arm when its calls are too few (or `spread` over too many targets). `unnamed`: frequent
/// addresses that are no slot's thunk.
#[derive(Debug)]
pub(super) struct DevirtSite {
    pub(super) key: IcKey,
    pub(super) arms: Vec<(u32, u32)>,
    pub(super) total: u64,
    pub(super) spread: bool,
    pub(super) unnamed: u32,
}

impl Unit {
    /// A slot that turns hot before its verdict gets O3 code of its unverified lowering and no
    /// counted build; that build is made again once verified, so it records its calls' targets
    /// for the rebuild. The sites of `rir`, their records and the helper, when `id` is such a
    /// slot (not a SPEC-V twin, whose code stays: nothing would read them).
    pub(super) fn devirt_record_unverified(&mut self, id: u32, rir: &relax_backend::rir::Func) -> Option<(Vec<IcKey>, &'static [IndirectSiteIc], relax_backend::rir::Sym)> {
        let f = &self.fns[id as usize];
        if relax_backend::stats::opt_off(&self.prog.session.options, "-o3devirt") || !f.is_unverified(Ordering::Relaxed)
            || matches!(*f.key(), FnKey::Plain(_) | FnKey::Sandbox(_) | FnKey::Ctfe(_)) || rir.naked || relax_codegen::web32::cfg().is_some() || export_o3_mode() {
            return None;
        }
        let keys: Vec<IcKey> = indirect_sites(rir).into_iter().map(|x| x.2).collect();
        if keys.is_empty() {
            return None;
        }
        let ics: &'static [IndirectSiteIc] = crate::zone_alloc::kept_with(|| Box::leak((0..keys.len()).map(|_| IndirectSiteIc::new()).collect::<Vec<_>>().into_boxed_slice()));
        crate::zone_alloc::kept_with(|| self.devirt_unverified.insert(id, (keys.clone(), ics)));
        Some((keys, ics, self.rs.ic_record))
    }

    /// The sites of `rir` (slot `id`'s O3 input) its counted build's records give targets for,
    /// else its unverified O3 build's (a publish: addresses are named by the slot table).
    pub(super) fn devirt_plan(&self, id: u32, rir: &relax_backend::rir::Func) -> Vec<DevirtSite> {
        let counted = self.profile_of(id).filter(|p| !p.ics.is_empty()).map(|p| (p.ic_keys.as_slice(), p.ics));
        let Some((keys, ics)) = counted.or_else(|| self.devirt_unverified.get(&id).map(|r| (r.0.as_slice(), r.1))) else { return Vec::new() };
        // (unverified code calls through relax_alias_entry: left as it is)
        if rir.plain_calls || rir.naked {
            return Vec::new();
        }
        let min = if rir.hints.contains(relax_base::hints::RelaxHints::DEVIRT) { DEVIRT_HINT_MIN_CALLS } else { DEVIRT_MIN_CALLS };
        let mut plan = Vec::new();
        for (_, _, key) in indirect_sites(rir) {
            let Some(k) = keys.iter().position(|x| *x == key) else { continue };
            let seen = ics[k].snapshot();
            let total = seen.0.iter().map(|w| w.1 as u64).sum::<u64>() + seen.1 as u64;
            if total == 0 {
                continue;
            }
            let mut site = DevirtSite { key, arms: Vec::new(), total, spread: false, unnamed: 0 };
            match devirt_choose(seen, min) {
                Some((targets, _)) => {
                    for (addr, n) in targets {
                        // (unverified code calls a target's twin, relax_alias_entry; verified
                        // code holds the target itself)
                        let slot = self.thunk_slot(addr).map(|c| match *self.fns[c as usize].key() { FnKey::Plain(base) => base, _ => c });
                        match slot.filter(|&c| c != id) {
                            Some(c) => site.arms.push((c, n)),
                            None => site.unnamed += 1,
                        }
                    }
                }
                None => site.spread = total >= min,
            }
            plan.push(site);
        }
        plan
    }
}

/// Whether `callee` takes and returns what the call `args` -> `rets` of `f` passes (Relax ABI).
pub(super) fn devirt_signature(f: &relax_backend::rir::Func, args: &[relax_backend::rir::VReg], rets: &[relax_backend::rir::VReg], callee: &relax_backend::rir::Func) -> bool {
    let class = |g: &relax_backend::rir::Func, v: relax_backend::rir::VReg| g.vregs.get(v.0 as usize).copied();
    callee.cabi.is_none() && !callee.naked
        && callee.params.len() == args.len() && callee.rets.len() == rets.len()
        && callee.params.iter().zip(args).all(|(&p, &a)| class(callee, p) == class(f, a))
        && callee.rets.iter().zip(rets).all(|(&c, &r)| Some(c) == class(f, r))
}

/// Whether a guard arm may call `callee` at the call `args` -> `rets` of `f`: its body is at most
/// `cap` instructions and it takes and returns what the call passes.
fn arm_fits(f: &relax_backend::rir::Func, args: &[relax_backend::rir::VReg], rets: &[relax_backend::rir::VReg], callee: &relax_backend::rir::Func, cap: usize) -> bool {
    relax_codegen::opt::inst_count(callee) <= cap && devirt_signature(f, args, rets, callee)
}

/// A guarded target's signature, all `devirt_signature` reads of it: its convention (C ABI, naked)
/// and its parameter and result classes, in order.
fn devirt_signature_digest(callee: &relax_backend::rir::Func) -> u128 {
    let mut h = relax_session::sip::Sip128::new();
    h.str("relax devirt signature");
    h.u8(callee.cabi.is_some() as u8 | (callee.naked as u8) << 1);
    h.u32(callee.params.len() as u32);
    for p in &callee.params {
        h.u8(callee.vregs.get(p.0 as usize).map_or(u8::MAX, |&c| c as u8));
    }
    h.u32(callee.rets.len() as u32);
    for &c in &callee.rets {
        h.u8(c as u8);
    }
    h.finish128()
}

/// The targets `devirt_rewrite` guarded (its result), as a pool certificate reads them
/// (cache/pool_cert.rs): each target slot once, ascending, with its signature digest (None when
/// `body` no longer gives its body). Every guard keeps the original indirect call as its fallback.
/// Profile addresses never reach here: a target is the slot `devirt_plan` named by its thunk, and
/// an address no slot's thunk names was dropped there.
pub(crate) fn devirt_guard_reads<'a>(guarded: &[u32], body: &dyn Fn(u32) -> Option<&'a relax_backend::rir::Func>) -> Vec<(u32, Option<u128>)> {
    let mut slots = guarded.to_vec();
    slots.sort_unstable();
    slots.dedup();
    slots.into_iter().map(|c| (c, body(c).map(devirt_signature_digest))).collect()
}

/// Puts `plan`'s guards into `f` (slot `id`'s O3 input, before inlining): each planned call becomes
/// `if p == thunk(k0) { call k0 } else if p == thunk(k1) { .. } else { call p }`, every call with
/// the original's results and unwind edge. `body` gives the snapshot's inline candidate of a slot;
/// a target without one, too large, or of another signature gets no arm. Returns the targets guarded.
pub(super) fn devirt_rewrite<'a>(f: &mut relax_backend::rir::Func, plan: &[DevirtSite], body: &dyn Fn(u32) -> Option<&'a relax_backend::rir::Func>) -> Vec<u32> {
    use relax_backend::rir::{Block, Callee, Cls, Cond, Inst, Term};
    let cap = if f.hints.contains(relax_base::hints::RelaxHints::DEVIRT) { DEVIRT_HINT_MAX_INSTS } else { DEVIRT_MAX_INSTS };
    let mut guarded = Vec::new();
    let stat = |k: usize, n: u64| {
        DEVIRT_STATS[k].fetch_add(n, Ordering::Relaxed);
    };
    // (backwards: splitting a block leaves the earlier sites where they are)
    for &(b, i, key) in indirect_sites(f).iter().rev() {
        let Some(site) = plan.iter().find(|s| s.key == key) else { continue };
        stat(0, 1);
        stat(3, site.unnamed as u64);
        stat(4, site.spread as u64);
        let Inst::Call(Callee::Indirect(target), args, rets) = f.blocks[b].insts[i].clone() else { continue };
        let arms: Vec<(u32, u32)> = site.arms.iter().copied().filter(|&(c, _)| {
            let ok = body(c).is_some_and(|g| arm_fits(f, &args, &rets, g, cap));
            if !ok {
                stat(3, 1);
            }
            ok
        }).collect();
        if arms.is_empty() {
            continue;
        }
        f.used_features |= relax_backend::rir::IrFeature::DevirtIc.bit();
        let count = f.blocks[b].count;
        // the block's count split as the site's calls were
        let share = |n: u64| if count < 0.0 { -1.0 } else { count * (n as f32 / site.total.max(1) as f32) };
        let pos = f.blocks[b].pos.get(i).copied().unwrap_or(f.blocks[b].term_pos);
        let term_pos = f.blocks[b].term_pos;
        let invokes = matches!(f.blocks[b].term, Term::Invoke(..)) && i + 1 == f.blocks[b].insts.len();
        // where each call goes on: the invoke's own edges, else the rest of the block
        let next = if invokes {
            f.blocks[b].term.clone()
        } else {
            let blk = &mut f.blocks[b];
            let insts = blk.insts.split_off(i + 1);
            let at = blk.pos.len().min(i + 1);
            let rest_pos = blk.pos.split_off(at);
            let term = blk.term.clone();
            let join = f.blocks.len() as u32;
            f.blocks.push(Block { insts, pos: rest_pos, term, term_pos, count });
            Term::Jump(join)
        };
        let blk = &mut f.blocks[b];
        blk.insts.truncate(i);
        blk.pos.truncate(i);
        let push = |f: &mut relax_backend::rir::Func, insts: Vec<Inst>, term: Term, count: f32| {
            let n = f.blocks.len() as u32;
            f.blocks.push(Block { pos: vec![pos; insts.len()], insts, term, term_pos, count });
            n
        };
        let mut left = site.total;
        let mut check = b;
        for (k, &(slot, n)) in arms.iter().enumerate() {
            let (thunk, same) = (f.vreg(Cls::I), f.vreg(Cls::I));
            let hit = push(f, vec![Inst::Call(Callee::Fn(slot), args.clone(), rets.clone())], next.clone(), share(n as u64));
            left = left.saturating_sub(n as u64);
            let miss = if k + 1 < arms.len() {
                push(f, Vec::new(), Term::Unreachable, share(left))
            } else {
                // every other address, as before
                push(f, vec![Inst::Call(Callee::Indirect(target), args.clone(), rets.clone())], next.clone(), share(left))
            };
            let blk = &mut f.blocks[check];
            if blk.pos.len() == blk.insts.len() {
                blk.pos.extend([pos; 2]);
            }
            blk.insts.extend([Inst::FnAddr(thunk, slot), Inst::ICmp(Cond::Eq, false, same, target, thunk)]);
            blk.term = Term::Branch(same, hit, miss);
            check = miss as usize;
            guarded.push(slot);
        }
        stat(1, 1);
        stat(2, arms.len() as u64);
    }
    guarded
}
