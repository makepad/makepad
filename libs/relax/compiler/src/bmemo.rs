//! The back-end memo (lane POLYMORPH): a split compile's back end (inlining, optimisation, code
//! generation; `BackWork::run`) is a pure function of the front's preparation. It reads no unit
//! state: the root body, the inline candidates' bodies, the deferred candidates' preparations,
//! the nounwind facts, the pass configuration and the read-only data reader (`Prep`), plus the
//! code generator's settings. Function slots are opaque names in it: it compares them, never
//! looks them up. So two preparations equal up to a renaming of their slots make the same code
//! with the same renaming of its relocations, and the same optimised RIR.
//!
//! Instances of one generic fn mostly differ only in the slots they call (`Vec<A>::reserve`
//! calls `Vec<A>::try_grow_to`, `Vec<B>::reserve` calls `Vec<B>::try_grow_to`): their bodies
//! depend on the type arguments through layout constants, which stay in the key as they are.
//! A cold level load builds ~24k bodies of ~4k generic fns; a body that matches an earlier one
//! up to slot names takes that one's back end result, renamed, instead of running it again.
//!
//! Exact by construction: the key is the whole preparation with every slot id replaced by its
//! index of first occurrence (the slot being built is index 0), compared in full (the hash only
//! picks the bucket); every other field -- constants, symbols (data, vtables, thunks named by
//! symbol), positions, layout facts, flags -- stays as it is. A result naming a slot the input
//! does not name (none is known to exist) is not stored. Each slot keeps its own code copy, its
//! own thunk and its own RIR: function pointers stay distinct, tier-ups, patches and the disk
//! cache see an ordinary build.
//!
//! Lifetime: the process (dropped by value as the generations below rotate), keyed
//! by the live-patch epoch the front ran under (a patch can change read-only data a body folds),
//! split into 64 shards, each with two generations sharing its part of MAX_BYTES. When a
//! generation fills, its predecessor is dropped. Only slots whose body can have siblings take part (instances of generic fns,
//! their closures, glue, shims and SPEC-V twins; `worthy`). Off whenever a
//! name-selected code generator option is set (the root body's name is not part of the key).

use super::*;
use relax_backend::rir::{Func, Reloc, RelocAt};
use relax_base::CachePadded;
use relax_session::sync::{Mutex, MutexGuard};
use std::sync::Arc;

/// Estimated bytes of entries before the memo is dropped and starts again (instances of one
/// generic fn mostly come in one burst: a page's first visit, a level load).
const MAX_BYTES: usize = 64 << 20;
const SHARDS: usize = 64;
const GENERATION_BYTES: usize = MAX_BYTES / (2 * SHARDS);

/// What an entry owns, roughly: its copies of bodies (the root, the optimised result, deferred
/// results; candidates' bodies are shared Arcs, counted by the unit), its code and tables.
fn entry_bytes(e: &Entry) -> usize {
    fn body(f: &Func) -> usize {
        f.blocks.iter().map(|b| b.insts.len() * (std::mem::size_of::<relax_backend::rir::Inst>() + 8) + std::mem::size_of::<relax_backend::rir::Block>()).sum::<usize>() + f.vregs.len() + 128
    }
    fn prep(p: &SPrep) -> usize {
        body(&p.func) + p.callees.len() * 24 + p.deferred.iter().map(|d| prep(&d.2)).sum::<usize>()
    }
    prep(&e.prep)
        + match &e.opt { Some(Output::Rewritten(f, ..)) => body(f), _ => 0 }
        + e.done.iter().map(|d| d.1.as_ref().map_or(0, |x| body(&x.0))).sum::<usize>()
        + e.code.len()
        + e.relocs.len() * std::mem::size_of::<RelocAt>()
        + e.map.len() * 16
        + e.canon.order.len() * 12
}

/// slot -> index of first occurrence (the slot being built is 0)
pub(crate) struct Canon {
    ix: crate::fxhash::HashMap<u32, u32>,
    order: Vec<u32>,
}

impl Canon {
    fn new(id: u32) -> Canon {
        Canon { ix: Default::default(), order: vec![id] }
    }
    fn add(&mut self, s: u32) -> u32 {
        // A leaf referencing only itself needs no index allocation.
        if self.order[0] == s { return 0; }
        let n = self.order.len() as u32;
        *self.ix.entry(s).or_insert_with(|| {
            self.order.push(s);
            n
        })
    }
    /// the index of a slot the input named (None: it named none such)
    fn get(&self, s: u32) -> Option<u32> {
        if self.order[0] == s { Some(0) } else { self.ix.get(&s).copied() }
    }
    fn map(&self) -> impl FnMut(u32) -> u32 + '_ {
        |s| self.get(s).unwrap_or(u32::MAX)
    }
}

/// Hashes a preparation (minus its name) with its slots numbered by first occurrence into `c`.
fn hash_prep<H: std::hash::Hasher>(p: &Prep, c: &mut Canon, h: &mut H) {
    use std::hash::Hash;
    p.func.hash_body_mapped(h, &mut |s| c.add(s));
    p.callees.len().hash(h);
    for (s, f, a) in &p.callees {
        (c.add(*s), a).hash(h);
        f.hash_body_mapped(h, &mut |s| c.add(s));
    }
    p.facts.len().hash(h);
    for (s, v) in &p.facts {
        (c.add(*s), v).hash(h);
    }
    (p.cfg, p.ro.as_ref().map(|r| (r.read as usize, r.ctx)), p.relayout).hash(h);
    p.deferred.len().hash(h);
    for (s, a, q) in &p.deferred {
        (c.add(*s), a).hash(h);
        hash_prep(q, c, h);
    }
}

/// The digest gate's digests (gate.rs) of the bodies preparation `p` of slot `root` gives its back
/// end -- its own lowering's, its candidates' and theirs' contexts' -- by slot: a hit's code was
/// built from these, up to the renaming (the stored instance's name the stored instance's slots).
fn digests_of<'a>(p: &'a Prep, root: u32, out: &mut crate::fxhash::HashMap<u32, Option<&'a Arc<relax_backend::rir::BodyDigest>>>) {
    out.entry(root).or_insert(p.func.digest.as_ref());
    for (s, f, _) in &p.callees {
        out.entry(*s).or_insert(f.digest.as_ref());
        for (k, x) in f.aux().inl_slots.iter().enumerate() {
            out.entry(*x).or_insert_with(|| f.aux().inl_digest.get(k).and_then(Option::as_ref));
        }
    }
    for (s, _, q) in &p.deferred {
        digests_of(q, *s, out);
    }
}

/// A baseline slot often already retains this body for its upgrade. Share that copy only after
/// checking *all* the preparation's inputs, including whether the borrow verdict withheld noalias.
#[derive(Clone, Copy)]
enum Input {
    Prepared,
    Lowering { withheld: bool },
}

impl Input {
    fn same(self, f: &mut Func, a: &mut dyn FnMut(u32) -> u32, saved: &Func, b: &mut dyn FnMut(u32) -> u32) -> bool {
        let Self::Lowering { withheld } = self else { return f.same_body_mapped(a, saved, b) };
        if !f.baseline() { return false; }
        // Compare in the lowering's representation. This is the requesting back end's private
        // preparation, restored before trying another candidate or running the optimiser.
        f.set_baseline(saved.baseline());
        if withheld { f.swap_withheld(); }
        let same = f.same_body_mapped(a, saved, b);
        if withheld { f.swap_withheld(); }
        f.set_baseline(true);
        same
    }

    fn same_instance(self, f: &mut Func, saved: &Func) -> bool {
        self.same(f, &mut |s| s, saved, &mut |s| s)
    }

    fn save(f: &mut Func) -> (Self, Arc<Func>) {
        if let Some(raw) = f.aux().lowering.clone() {
            let repr = Self::Lowering { withheld: f.has_withheld() };
            if repr.same_instance(f, &raw) {
                return (repr, raw);
            }
        }
        (Self::Prepared, Arc::new(without_lowering(f)))
    }
}

/// A copy of `f` that shares no kept lowering.
fn without_lowering(f: &Func) -> Func {
    let mut f = f.clone();
    if f.aux().lowering.is_some() { f.aux_mut().lowering = None; }
    f
}

/// What a stored back end got: the preparation (minus its name), slots as the build named them.
pub(crate) struct SPrep {
    input: Input,
    func: Arc<Func>,
    callees: Vec<(u32, Arc<Func>, u8)>,
    facts: Vec<(u32, bool)>,
    cfg: relax_codegen::opt::OptCfg,
    ro: Option<(usize, usize)>,
    relayout: bool,
    deferred: Vec<(u32, Option<u8>, SPrep)>,
}

impl SPrep {
    /// Optimisation can return the baseline input untouched. Compare the
    /// actual output, including the metadata excluded from structural equality.
    fn unchanged(&self, f: &mut Func) -> bool {
        f.baseline() && f.aux().inl_slots.is_empty() && f.aux().inl_digest.is_empty()
            && self.input.same_instance(f, &self.func)
    }

    pub(crate) fn of(p: &mut Prep) -> SPrep {
        let (input, func) = Input::save(&mut p.func);
        SPrep {
            input, func,
            callees: p.callees.clone(),
            facts: p.facts.clone(),
            cfg: p.cfg,
            ro: p.ro.as_ref().map(|r| (r.read as usize, r.ctx)),
            relayout: p.relayout,
            deferred: p.deferred.iter_mut().map(|(s, a, q)| (*s, *a, SPrep::of(q))).collect(),
        }
    }
}

/// `p` (slots numbered by `cp`) equals `s` (numbered by `cs`) up to slot names.
fn same(p: &mut Prep, cp: &Canon, s: &SPrep, cs: &Canon) -> bool {
    let (mut mp, mut ms) = (cp.map(), cs.map());
    s.input.same(&mut p.func, &mut mp, &s.func, &mut ms)
        && p.callees.len() == s.callees.len()
        && p.callees.iter().zip(&s.callees).all(|(a, b)| mp(a.0) == ms(b.0) && a.2 == b.2 && a.1.same_body_mapped(&mut mp, &b.1, &mut ms))
        && p.facts.len() == s.facts.len()
        && p.facts.iter().zip(&s.facts).all(|(a, b)| mp(a.0) == ms(b.0) && a.1 == b.1)
        && p.cfg == s.cfg
        && p.ro.as_ref().map(|r| (r.read as usize, r.ctx)) == s.ro
        && p.relayout == s.relayout
        && p.deferred.len() == s.deferred.len()
        && p.deferred.iter_mut().zip(&s.deferred).all(|(a, b)| mp(a.0) == ms(b.0) && a.1 == b.1 && same(&mut a.2, cp, &b.2, cs))
}

/// What the back end got: the preparation's hash and slot numbering, and the code generator's
/// settings (fold, rotate, opt_regs, patch epoch).
pub(crate) struct Key {
    hash: u64,
    settings: (bool, bool, bool, u64),
    canon: Canon,
}

/// The instance's own name and upgrade lowering, including nested deferred candidates.
fn deferred_input(p: &Prep, slot: u32) -> Option<&Func> {
    for (s, _, q) in &p.deferred {
        if *s == slot { return Some(&q.func); }
        if let Some(f) = deferred_input(q, slot) { return Some(f); }
    }
    None
}

/// A hit on an unchanged baseline body can install the request's own
/// preparation. It already names its slots, upgrade lowering and digest.
pub(crate) enum Output<T> {
    Input(u64),
    Rewritten(T, Vec<(u32, usize)>, u64),
}

impl Output<Arc<Func>> {
    pub(crate) fn resolve(self, input: Func) -> (Arc<Func>, Vec<(u32, usize)>, u64) {
        match self {
            Self::Input(ns) => (Arc::new(input), Vec::new(), ns),
            Self::Rewritten(f, inl, ns) => (f, inl, ns),
        }
    }
}

/// One stored back end result, slots renamed to indices.
struct Entry {
    prep: SPrep,
    canon: Canon,
    settings: (bool, bool, bool, u64),
    opt: Option<Output<Box<Func>>>,
    code: Vec<u8>,
    map: Vec<(u32, u64)>,
    relocs: Vec<RelocAt>,
    used_features: u64,
    cg_ns: u64,
    done: Vec<(u32, Result<(Func, Vec<(u32, usize)>), String>)>,
    frame: (u32, u32),
    /// thread cpu the back end took (what a hit saves)
    cpu_ns: u64,
}

pub(super) static MEMO: std::sync::LazyLock<Memo> = std::sync::LazyLock::new(Memo::new);

pub(super) struct Memo {
    shards: [CachePadded<Mutex<Shard>>; SHARDS],
    retired: Mutex<Vec<Shard>>,
}

impl Memo {
    fn new() -> Self {
        Self { shards: std::array::from_fn(|_| CachePadded::new(Mutex::default())), retired: Mutex::default() }
    }

    fn shard(&self, hash: u64) -> &Mutex<Shard> {
        &self.shards[(hash >> (u64::BITS - SHARDS.ilog2())) as usize]
    }

    /// Only the idle and settle sweeps take the whole memo by value. Hand them the retired
    /// shards, releasing each lock before taking the next. Compiles never take this lock.
    pub(super) fn lock(&self) -> std::sync::LockResult<MutexGuard<'_, Vec<Shard>>> {
        let mut retired = self.retired.lock()?;
        retired.extend(self.shards.iter().map(|s| std::mem::take(&mut *s.lock().unwrap_or_else(|e| e.into_inner()))));
        Ok(retired)
    }
}

type Generation = crate::fxhash::HashMap<u64, Vec<Arc<Entry>>>;

#[derive(Default)]
pub(super) struct Shard {
    map: Generation,
    /// the generation before `map` (looked up too; dropped when `map` fills)
    old: Generation,
    bytes: usize,
    old_bytes: usize,
    epoch: u64,
}

/// hits, misses, results not stored, cpu ns the hits saved, cpu ns spent on keys and lookups,
/// back ends of a slot whose RIR existed (code generation only: not memoized), times the memo
/// was dropped full, hits that reuse raw pc rows only, hits needing a file-local section
pub(crate) static STATS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

/// The memo is used: no code generator option selects functions by
/// name (the key leaves the name out), no interpreter selection, no web export or back-end bench
/// capture (they record what the back ends that run see).
pub(crate) fn on(options: &crate::options::Options) -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| std::env::var_os("RELAX_INTERP").is_none())
        && options.no_layout_fn.is_none()
        && options.layout_only.is_none()
        && options.unroll_only.is_none()
        && !options.no_codegen
        && !crate::wasm_export::enabled()
        && !backend_bench_on()
}

/// Whether slot `id`'s back end may share with another slot's (unit call): an instance with type
/// arguments, a closure inside one, glue, a shim, an unverified-mode twin. A plain fn's body is
/// its own (another body equal to it up to slot names is rare): not worth a key or an entry.
pub(crate) fn worthy(u: &Unit, id: u32) -> bool {
    match u.fns[id as usize].key() {
        FnKey::Inst(_, args) => !args.is_empty(),
        FnKey::Closure(_, _, parent) => (*parent as usize) < u.fns.len() && *parent != id && worthy(u, *parent),
        FnKey::Glue(..) | FnKey::Shim(_) | FnKey::Plain(_) => true,
        FnKey::Sandbox(_) | FnKey::Ctfe(_) => false,
    }
}

/// The key of a back end over `p` for slot `id`.
pub(crate) fn key(id: u32, p: &Prep, settings: (bool, bool, bool, u64)) -> Key {
    let mut canon = Canon::new(id);
    let mut h = crate::fxhash::FxHasher::default();
    hash_prep(p, &mut canon, &mut h);
    std::hash::Hash::hash(&settings, &mut h);
    let hash = std::hash::Hasher::finish(&h);
    Key { hash, settings, canon }
}

/// What a hit hands the back end's caller (BackDone's parts), slots renamed to the instance's.
pub(crate) type Hit = (Option<Output<Arc<Func>>>, Vec<u8>, Vec<(u32, u64)>, Vec<RelocAt>, u64, u64, Vec<Deferred>, (u32, u32));

pub(crate) fn lookup(k: &Key, p: &mut Prep) -> Option<Hit> {
    let (first, rest) = {
        let g = MEMO.shard(k.hash).lock().unwrap_or_else(|e| e.into_inner());
        if g.epoch != k.settings.3 {
            return None;
        }
        let mut matches = g.map.get(&k.hash).into_iter().chain(g.old.get(&k.hash)).flatten();
        // Usually one candidate. Allocate a list only for a collision or a concurrent build.
        (matches.next().cloned(), matches.cloned().collect::<Vec<_>>())
    };
    let e = first.into_iter().chain(rest).find(|e| e.settings == k.settings && same(p, &k.canon, &e.prep, &e.canon));
    let e = e?;
    let back = |s: &mut u32| *s = k.canon.order[*s as usize];
    let mut digests = crate::fxhash::HashMap::default();
    if !e.done.is_empty() || matches!(&e.opt, Some(Output::Rewritten(f, ..)) if !f.aux().inl_slots.is_empty()) {
        digests_of(p, k.canon.order[0], &mut digests);
    }
    let func = |f: &Func, ix: u32| {
        let mut f = f.clone();
        f.fn_slots_mut(&mut |s| back(s));
        if let Some(a) = f.aux_if() { a.nounwind_inputs.sort_unstable(); }
        let input = if ix == 0 { Some(&p.func) } else { deferred_input(p, k.canon.order[ix as usize]) };
        if let Some(input) = input {
            f.name = input.name.clone();
            if let Some(a) = f.aux_for(input.aux().lowering.is_some()) { a.lowering = input.aux().lowering.clone(); }
        }
        f.digest = if ix == 0 { p.func.digest.clone() } else { digests.get(&k.canon.order[ix as usize]).copied().flatten().cloned() };
        if let Some(a) = f.aux_if() { a.inl_digest = a.inl_slots.iter().map(|s| digests.get(s).copied().flatten().cloned()).collect(); }
        f
    };
    let inl = |v: &[(u32, usize)]| v.iter().map(|&(s, r)| (k.canon.order[s as usize], r)).collect::<Vec<_>>();
    let opt = match &e.opt {
        Some(Output::Input(ns)) => {
            if !p.func.aux().inl_digest.is_empty() { return None; }
            Some(Output::Input(*ns))
        }
        Some(Output::Rewritten(f, i, ns)) => Some(Output::Rewritten(Arc::new(func(f, 0)), inl(i), *ns)),
        None => None,
    };
    let relocs = e.relocs.iter().map(|r| {
        let mut r = *r;
        if let Reloc::Slot(s) | Reloc::Thunk(s) | Reloc::Call(s) | Reloc::Body(s) = &mut r.target {
            back(s);
        }
        r
    }).collect();
    let done = e.done.iter().map(|(c, r)| (k.canon.order[*c as usize], match r {
        Ok((f, i)) => Ok((func(f, *c), inl(i))),
        Err(s) => Err(s.clone()),
    })).collect();
    STATS[0].fetch_add(1, Ordering::Relaxed);
    STATS[3].fetch_add(e.cpu_ns, Ordering::Relaxed);
    Some((opt, e.code.clone(), e.map.clone(), relocs, e.used_features, e.cg_ns, done, e.frame))
}

/// Stores a back end's result under its key (not when it names a slot the input does not).
pub(crate) fn store(k: Key, prep: SPrep, opt: &mut Option<(Arc<Func>, Vec<(u32, usize)>, u64)>, code: &[u8], map: &[(u32, u64)], relocs: &[RelocAt], used_features: u64, cg_ns: u64, done: &[Deferred], frame: (u32, u32), cpu: u64) {
    STATS[1].fetch_add(1, Ordering::Relaxed);
    let c = &k.canon;
    let ok = std::cell::Cell::new(true);
    let to = |s: &mut u32| match c.get(*s) {
        Some(i) => *s = i,
        None => ok.set(false),
    };
    let func = |f: &Func| {
        let mut f = without_lowering(f);
        f.fn_slots_mut(&mut |s| to(s));
        f.name = None;
        // (digests name slots by this instance's ids, some outside the key: a hit takes its own
        // instance's from its preparation, `digests_of`)
        f.digest = None;
        if let Some(a) = f.aux_if() { a.inl_digest.iter_mut().for_each(|d| *d = None); }
        f
    };
    let inl = |v: &[(u32, usize)]| v.iter().map(|&(s, r)| {
        let mut s = s;
        to(&mut s);
        (s, r)
    }).collect::<Vec<_>>();
    let opt = opt.as_mut().map(|(f, i, ns)| {
        if i.is_empty() && Arc::get_mut(f).is_some_and(|f| prep.unchanged(f)) {
            Output::Input(*ns)
        } else {
            Output::Rewritten(Box::new(func(f)), inl(i), *ns)
        }
    });
    let done: Vec<_> = done.iter().map(|(s, r)| {
        let mut s = *s;
        to(&mut s);
        (s, match r {
            Ok((f, i)) => Ok((func(f), inl(i))),
            Err(e) => Err(e.clone()),
        })
    }).collect();
    let relocs: Vec<RelocAt> = relocs.iter().map(|r| {
        let mut r = *r;
        if let Reloc::Slot(s) | Reloc::Thunk(s) | Reloc::Call(s) | Reloc::Body(s) = &mut r.target {
            to(s);
        }
        r
    }).collect();
    if !ok.get() {
        STATS[2].fetch_add(1, Ordering::Relaxed);
        return;
    }
    let e = Arc::new(Entry { prep, canon: k.canon, settings: k.settings, opt, code: code.to_vec(), map: map.to_vec(), relocs, used_features, cg_ns, done, frame, cpu_ns: cpu });
    let n = entry_bytes(&e);
    if n > GENERATION_BYTES {
        STATS[2].fetch_add(1, Ordering::Relaxed);
        return;
    }
    // Drop old bodies after releasing the shard. A patch or rotation can retire an entire
    // generation while another thread is still renaming one of its entries.
    let retired;
    let mut g = MEMO.shard(k.hash).lock().unwrap_or_else(|e| e.into_inner());
    if g.epoch != k.settings.3 {
        retired = std::mem::take(&mut *g);
        g.epoch = k.settings.3;
    } else if g.bytes + n > GENERATION_BYTES {
        STATS[6].fetch_add(1, Ordering::Relaxed);
        retired = Shard { old: std::mem::take(&mut g.old), ..Default::default() };
        g.old = std::mem::take(&mut g.map);
        g.old_bytes = std::mem::take(&mut g.bytes);
    } else {
        retired = Shard::default();
    }
    g.bytes += n;
    g.map.entry(k.hash).or_default().push(e);
    drop(g);
    drop(retired);
}

/// One line for the burst summaries: hits / builds, the cpu ms the hits saved, key cpu ms.
pub(crate) fn line() -> String {
    let s = |i: usize| STATS[i].load(Ordering::Relaxed);
    let bytes = MEMO.shards.iter().map(|shard| {
        let g = shard.lock().unwrap_or_else(|e| e.into_inner());
        g.bytes + g.old_bytes
    }).sum::<usize>();
    format!("back-end memo: {} hits of {} builds ({} not stored), saved {:.0} ms cpu, keys {:.0} ms; {} codegen-only builds; dropped full {} times, {:.1} MB now", s(0), s(0) + s(1), s(2), s(3) as f64 / 1e6, s(4) as f64 / 1e6, s(5), s(6), bytes as f64 / 1e6)
}

#[cfg(test)]
mod tests {
    use super::*;
    use relax_backend::rir::{Callee, Cls, Inst, NOALIAS, RelocKind, Sym, Term, VReg};

    /// the tests share MEMO (an epoch change empties it)
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A body calling `a` then `b`, taking the address of `a`, plus `k`: the layout constant.
    fn body(name: &str, a: u32, b: u32, k: i64) -> Func {
        let mut f = Func::new(name.to_string(), 1);
        let bl = f.block();
        let v = f.vreg(Cls::I);
        let w = f.vreg(Cls::I);
        f.blocks.at_mut(bl as usize).push(Inst::Iconst(v, k), 0);
        let call = f.ops.call(Callee::Fn(a), [v], []);
        f.blocks.at_mut(bl as usize).push(call, 0);
        let call1 = f.ops.call(Callee::Fn(b), [v], []);
        f.blocks.at_mut(bl as usize).push(call1, 0);
        f.blocks.at_mut(bl as usize).push(Inst::FnAddr(w, a), 0);
        f.blocks.at_mut(bl as usize).push(Inst::Addr(w, Sym::new(7)), 0);
        f.blocks[bl as usize].term = Term::Ret0;
        f.aux_mut().nounwind_inputs = vec![(a, false), (b, true)];
        f.aux_mut().nounwind_inputs.sort_unstable();
        f
    }

    fn prep(f: Func, callee: Option<(u32, Func)>) -> Prep {
        let cfg = relax_codegen::opt::OptCfg { inline: true, inline_all: true, fold: true, cse: true, sroa: true, licm: true, imm: true, layout: true };
        Prep { func: f, cfg, callees: callee.into_iter().map(|(s, f)| (s, Arc::new(f), 0u8)).collect(), ro: None, relayout: false, name: String::new(), deferred: Vec::new(), facts: Vec::new() }
    }

    #[test]
    fn same_body_up_to_slot_names_shares_the_result_renamed() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let settings = (true, true, false, 0xbeef);
        // instance A: slot 3 calls 10 and 11; instance B: slot 4 calls 20 and 21 (same constants)
        let mut pa = prep(body("f<A>", 10, 11, 8), Some((11, body("g<A>", 30, 3, 1))));
        let mut pb = prep(body("f<B>", 20, 21, 8), Some((21, body("g<B>", 40, 4, 1))));
        let (ka, kb) = (key(3, &pa, settings), key(4, &pb, settings));
        assert_eq!(ka.hash, kb.hash);
        let sa = SPrep::of(&mut pa);
        assert!(same(&mut pb, &kb.canon, &sa, &ka.canon));
        // a different layout constant, or a non-bijective naming (both calls to one slot): no match
        let mut pc = prep(body("f<C>", 50, 51, 16), Some((51, body("g<C>", 60, 5, 1))));
        let mut pd = prep(body("f<D>", 70, 70, 8), Some((70, body("g<D>", 80, 6, 1))));
        let (mut kc, kd) = (key(5, &pc, settings), key(6, &pd, settings));
        assert!(!same(&mut pc, &kc.canon, &sa, &ka.canon));
        assert!(!same(&mut pd, &kd.canon, &sa, &ka.canon));
        // A's result: optimised body + code calling 10, 11 and itself
        let mut opt = Some((Arc::new(body("f<A>", 10, 11, 8)), vec![(11u32, 2usize)], 5u64));
        let relocs = vec![
            RelocAt { at: 0, kind: RelocKind::X64Branch32, target: Reloc::Call(10) },
            RelocAt { at: 8, kind: RelocKind::Pool64, target: Reloc::Thunk(3) },
            RelocAt { at: 16, kind: RelocKind::Pool64, target: Reloc::Sym(Sym::new(7)) },
        ];
        store(ka, sa, &mut opt, &[1, 2, 3], &[(0, 9)], &relocs, 5, 1, &[], (32, 8), 100);
        let (o, code, map, r, features, _, done, frame) = lookup(&kb, &mut pb).expect("hit");
        assert_eq!(features, 5);
        assert_eq!(code, vec![1, 2, 3]);
        assert_eq!(map, vec![(0, 9)]);
        assert_eq!(frame, (32, 8));
        assert!(done.is_empty());
        assert_eq!(r[0].target, Reloc::Call(20));
        assert_eq!(r[1].target, Reloc::Thunk(4));
        assert_eq!(r[2].target, Reloc::Sym(Sym::new(7)));
        let (f, inl, _) = o.unwrap().resolve(pb.func.clone());
        assert_eq!(f.name(), "f<B>");
        let mut id = |s: u32| s;
        let mut id2 = |s: u32| s;
        assert!(f.same_body_mapped(&mut id, &body("f<B>", 20, 21, 8), &mut id2));
        assert_eq!(inl, vec![(21, 2)]);
        // the other constant does not hit; another patch epoch does not hit
        assert!(lookup(&kc, &mut pc).is_none());
        kc.hash = kb.hash;
        assert!(lookup(&kc, &mut pc).is_none(), "full equality checks a hash collision");
        let ke = key(4, &pb, (true, true, false, 0xbef0));
        assert!(lookup(&ke, &mut pb).is_none());
    }

    #[test]
    fn a_result_naming_a_slot_the_input_does_not_is_not_stored() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let settings = (false, true, false, 0x1234);
        let mut pa = prep(body("h<A>", 10, 11, 4), None);
        let mut pb = prep(body("h<B>", 20, 21, 4), None);
        let ka = key(3, &pa, settings);
        let relocs = vec![RelocAt { at: 0, kind: RelocKind::X64Branch32, target: Reloc::Call(99) }];
        store(ka, SPrep::of(&mut pa), &mut None, &[1], &[], &relocs, 1, 1, &[], (0, 0), 1);
        assert!(lookup(&key(4, &pb, settings), &mut pb).is_none());
    }

    #[test]
    fn shares_only_exact_lowerings_and_keeps_the_instances_own_upgrade() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let settings = (true, true, false, 0x517);
        let baseline = |name, a, b| {
            let mut f = body(name, a, b, 8);
            f.set_params([VReg(0)]);
            f.mark(VReg(0), NOALIAS);
            f.aux_mut().lowering = Some(Arc::new(f.clone()));
            f.set_baseline(true);
            f.swap_withheld();
            prep(f, None)
        };
        let mut a = baseline("h<A>", 10, 11);
        let mut b = baseline("h<B>", 20, 21);
        let saved = SPrep::of(&mut a);
        assert!(Arc::ptr_eq(&saved.func, a.func.aux().lowering.as_ref().unwrap()));
        let mut opt = Some((Arc::new(a.func.clone()), Vec::new(), 0));
        store(key(3, &a, settings), saved, &mut opt, &[1], &[(0, 32)], &[], 1, 1, &[], (0, 0), 1);
        let k = key(4, &b, settings);
        let hit = lookup(&k, &mut b).unwrap();
        let output = hit.0.unwrap();
        assert!(matches!(output, Output::Input(_)));
        let f = output.resolve(b.func.clone()).0;
        assert!(Arc::ptr_eq(f.aux().lowering.as_ref().unwrap(), b.func.aux().lowering.as_ref().unwrap()));
        assert!(b.func.baseline() && !b.func.any_marked(NOALIAS));
        assert!(b.func.withheld_noalias().eq([VReg(0)]));
        b.func.aux_mut().pending.push(20);
        assert!(lookup(&k, &mut b).is_none());
        assert!(!Arc::ptr_eq(&SPrep::of(&mut b).func, b.func.aux().lowering.as_ref().unwrap()));
        assert!(b.func.baseline() && !b.func.any_marked(NOALIAS));
        assert!(b.func.withheld_noalias().eq([VReg(0)]));
    }

    #[test]
    fn baseline_output_reuses_only_an_unchanged_input() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let make = |a, b| {
            let mut f = body("root", a, b, 5);
            f.set_baseline(true);
            prep(f, None)
        };
        let settings = (false, true, false, 0x581);
        let mut a = make(10, 11);
        let mut b = make(20, 21);
        let k = key(3, &a, settings);
        let mut opt = Some((Arc::new(a.func.clone()), Vec::new(), 5));
        store(k, SPrep::of(&mut a), &mut opt, &[1], &[], &[], 1, 1, &[], (0, 0), 1);
        let k = key(4, &b, settings);
        let output = lookup(&k, &mut b).unwrap().0;
        let original = b.func.blocks.buffers();
        let (f, _, _) = output.unwrap().resolve(b.func);
        assert_eq!(f.blocks.buffers(), original);

        // No inline sites, but the result differs from the baseline input.
        let settings = (false, true, false, 0x582);
        let mut rewritten = a.func.clone();
        rewritten.aux_mut().pending.push(10);
        let mut opt = Some((Arc::new(rewritten), Vec::new(), 3));
        store(key(3, &a, settings), SPrep::of(&mut a), &mut opt, &[1], &[], &[], 1, 1, &[], (0, 0), 1);
        let mut b = make(20, 21);
        let output = lookup(&key(4, &b, settings), &mut b).unwrap().0.unwrap();
        assert!(matches!(output, Output::Rewritten(..)));
        assert_eq!(output.resolve(b.func).0.aux().pending, [20]);
    }

    #[test]
    fn collision_search_spans_rotations_and_keeps_a_reader_alive() {
        isolated_test!(collision_search_spans_rotations_and_keeps_a_reader_alive);
        let settings = (false, true, false, 0x327);
        let make = |n| prep(body("root", 10, 11, n), None);
        let mut first = make(1);
        let k = key(3, &first, settings);
        let insert = |n: u8| {
            let mut p = make(n.into());
            let mut next = key(3, &p, settings);
            next.hash = k.hash;
            store(next, SPrep::of(&mut p), &mut None, &[n], &[(4, n.into())], &[], 1, 1, &[], (0, 0), 1);
        };
        let full = || {
            let mut shard = MEMO.shard(k.hash).lock().unwrap();
            shard.bytes = GENERATION_BYTES;
            shard.map[&k.hash][0].clone()
        };
        insert(1);
        let held = full();
        insert(2);
        let (_, code, rows, ..) = lookup(&k, &mut first).unwrap();
        assert_eq!((code, rows), (vec![1], vec![(4, 1)]));
        assert_eq!(lookup(&k, &mut make(2)).unwrap().1, [2]);
        drop(full());
        insert(3);
        assert!(lookup(&k, &mut first).is_none());
        assert_eq!(lookup(&k, &mut make(2)).unwrap().1, [2]);
        assert_eq!(held.code, [1]);
        assert_eq!(held.map, [(4, 1)]);
    }

    #[test]
    fn shards_lock_independently_and_the_sweep_takes_all_generations() {
        let memo = Memo::new();
        let mut guards = Vec::new();
        for i in 0..64 {
            let mut g = memo.shard(i << 58).try_lock().unwrap();
            g.bytes = 3;
            g.old_bytes = 4;
            guards.push(g);
        }
        drop(guards);
        let evicted = std::mem::take(&mut *memo.lock().unwrap());
        assert_eq!(evicted.len(), 64);
        assert!(evicted.iter().all(|s| s.bytes == 3 && s.old_bytes == 4));
        assert!(memo.shards.iter().all(|s| {
            let g = s.try_lock().unwrap();
            g.bytes == 0 && g.old_bytes == 0
        }));
    }
}

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    reset(&MEMO, std::sync::LazyLock::new(Memo::new));
    reset(&STATS, [const { AtomicU64::new(0) }; 9]);
}
