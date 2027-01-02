//! One build for bodies of the desktop precompile walk that differ only in the functions and
//! data they name and where their source starts.
//!
//! The key is taken before the optimizer. It is the digest of the body and of every body its build
//! may copy in (`BodyDigest`: slots and symbols numbered by first occurrence), one numbering over
//! all of them, and what those digests leave out: source positions, attributes, the build's policy
//! and how each symbol is encoded. The optimizers and both back ends only ask whether two slots or
//! two symbols are the same one, so equal keys give equal code, with each side's own functions and
//! data in the relocations, the certificate and the digests. A symbol a pass knows by its identity
//! (the runtime's, a C library's, a thread-local's) is in the key as itself.
use super::cache_target::TargetBaseline;
use super::{Callee, FnKey, Unit};
use crate::gate::{CodeDigest, Dg};
use crate::syms::SymKind;
use relax_backend::rir::{self, BodyDigest, Compiled, Func, FuncAux, PackedFunc, Param, Reloc, RelocAt, Sym, SymClass, VRegInfo};
use relax_session::sip::Sip128;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

const SHARDS: usize = 64;

/// A body a build may copy in: its slot, attributes, itself, and its `layout_of`.
#[derive(Clone, Copy)]
pub(super) struct Offered<'a> {
    pub slot: u32,
    pub attrs: u8,
    pub body: &'a PackedFunc,
    pub layout: u128,
}

/// The caller and up to sixteen callees fit on the stack. Larger tables grow without a limit.
const LOCAL: usize = 17;

#[derive(Default)]
struct Local<T: Copy + Default> {
    small: [T; LOCAL],
    len: usize,
    large: Vec<T>,
}

impl<T: Copy + Default> Local<T> {
    fn push(&mut self, value: T) {
        if self.len < LOCAL {
            self.small[self.len] = value;
        } else {
            if self.len == LOCAL {
                self.large.reserve(2 * LOCAL);
                self.large.extend_from_slice(&self.small);
            }
            self.large.push(value);
        }
        self.len += 1;
    }

    fn slice(&self) -> &[T] {
        if self.len <= LOCAL { &self.small[..self.len] } else { &self.large }
    }

    fn slice_mut(&mut self) -> &mut [T] {
        if self.len <= LOCAL { &mut self.small[..self.len] } else { &mut self.large }
    }
}

/// Slots or symbols by first occurrence. Build the reverse map only on spill.
#[derive(Default)]
struct Numbers {
    of: crate::fxhash::HashMap<u32, u32>,
    ids: Local<u32>,
}

impl Numbers {
    fn number(&self, id: u32) -> Option<u32> {
        if self.ids.len <= LOCAL { self.ids.slice().iter().position(|&s| s == id).map(|i| i as u32) }
        else { self.of.get(&id).copied() }
    }

    fn id(&self, n: u32) -> Option<u32> {
        self.ids.slice().get(n as usize).copied()
    }

    /// The number of `id`, and whether this is its first occurrence.
    fn add(&mut self, id: u32) -> (u32, bool) {
        let next = self.ids.len as u32;
        if self.ids.len <= LOCAL {
            if let Some(n) = self.number(id) { return (n, false); }
            if self.ids.len < LOCAL {
                self.ids.push(id);
                return (next, true);
            }
            self.of.extend(self.ids.slice().iter().enumerate().map(|(i, &s)| (s, i as u32)));
        }
        let n = *self.of.entry(id).or_insert(next);
        if n == next { self.ids.push(id); }
        (n, n == next)
    }

    fn hash_digest(&mut self, h: &mut Sip128, slot: u32, d: &BodyDigest, sym: &mut impl FnMut(&mut Sip128, u32) -> Option<()>) -> Option<()> {
        (self.add(slot).0, d.raw, d.slots.len(), d.syms.len()).hash(h);
        for &s in &d.slots { self.add(s).0.hash(h); }
        for &s in &d.syms { sym(h, s)?; }
        Some(())
    }
}

/// One per offer followed by its existing inline contexts. A nested copy can refer to a
/// different digest and anchor than a separate offer of the same slot.
#[derive(Clone, Copy, Default)]
struct Source {
    slot: u32,
    anchor: u64,
    nested: Option<u32>,
}

struct Facts {
    source: usize,
    nocapture: Vec<(rir::Callee, u32, bool, rir::Extent)>,
    summaries: Vec<(u32, rir::IpSummary)>,
}

/// A body to build, by what its code depends on, and the functions and data it names.
#[derive(Default)]
pub(super) struct Site {
    key: u128,
    slots: Numbers,
    syms: Numbers,
    file: u32,
    anchor: u64,
    sources: Local<Source>,
    nested: Vec<Arc<BodyDigest>>,
    facts: Vec<Facts>,
}

/// A prepared body may have lost all its own instructions but retained a call position.
fn call_anchor(aux: &FuncAux) -> u64 {
    aux.inl.iter().map(|x| x.0).find(|&p| p != 0 && rir::pos_ctx(p) == 0).unwrap_or(0)
}

/// A position as the key and a binding take it.
#[derive(Hash)]
enum Place {
    Missing,
    /// Signed bytes from the anchor of its body.
    Near(i64),
    /// In another file than the anchor: the same place for every twin.
    Fixed(u64),
}

/// None: no position of the format.
fn place(p: u64, base: u64) -> Option<Place> {
    if p == 0 { return Some(Place::Missing); }
    let plain = rir::pos_plain(p);
    if p >> 62 != 0 || plain == 0 { return None; }
    Some(if base == 0 || rir::pos_file(p) != rir::pos_file(base) { Place::Fixed(plain) } else { Place::Near(i64::from(p as u32) - i64::from(base as u32)) })
}

/// What a digest leaves out of a body that its code or its line table shows.
fn layout(h: &mut Sip128, file: u32, params: &[Param], vregs: &[VRegInfo], aux: &FuncAux, counts: impl Iterator<Item = f32>, positions: impl Iterator<Item = u64>) -> Option<u64> {
    if file > u16::MAX as u32 || !aux.pending.is_empty() || aux.inl.len() >= rir::POS_CTX_LOST as usize
        || aux.inl.len() != aux.inl_slots.len() || aux.inl.len() != aux.inl_digest.len() { return None; }
    (params, vregs, aux.guard_size, &aux.dbg, aux.inl.len()).hash(h);
    for n in counts { n.to_bits().hash(h); }
    let mut anchor = 0;
    let position = |p, anchor| {
        let ctx = rir::pos_ctx(p) as usize;
        let base = if ctx == 0 { anchor } else { aux.inl.get(ctx - 1)?.1 };
        Some((ctx as u16, place(p, base)?))
    };
    // Neighbours mostly share a position. Keep run lengths, including runs of missing positions.
    let (mut prev, mut len) = (0, 0u64);
    for p in positions {
        if p != prev {
            if len != 0 { (position(prev, anchor)?, len).hash(h); }
            if anchor == 0 && rir::pos_ctx(p) == 0 { anchor = p; }
            prev = p;
            len = 0;
        }
        len += 1;
    }
    if anchor == 0 { anchor = call_anchor(aux); }
    (position(prev, anchor)?, len, anchor != 0 && rir::pos_file(anchor) == file).hash(h);
    for (i, &(call, inner)) in aux.inl.iter().enumerate() {
        if rir::pos_ctx(call) as usize > i || inner != rir::pos_plain(inner) { return None; }
        (position(call, anchor)?, inner != 0).hash(h);
    }
    Some(anchor)
}

/// The inline cache computes this once per body. Zero marks an unrepresentable layout.
pub(super) fn layout_of(f: &PackedFunc) -> u128 {
    let mut h = Sip128::new();
    let v = f.view();
    let a = f.aux();
    // A prepared offer still has its lowering digest. Include the current ABI and pass facts.
    (f.used_features, f.flags(), v.blocks().len(), v.all_insts().len(), v.slots, f.rets(), f.sret(),
        &a.cabi, &a.ranged, a.hints, &a.halves).hash(&mut h);
    (a.notes.len(), a.sret_callees.len(), a.nounwind_inputs.len(), a.nocapture.len(), a.call_summaries.len()).hash(&mut h);
    if layout(&mut h, f.file, v.params, v.vregs, a, (0..v.blocks().len()).map(|b| v.count(b)), v.positions()).is_none() { return 0; }
    h.finish128()
}

/// A non-generic function can share code too. Keep special compilation modes out of the store.
fn repeats(u: &Unit, slot: u32) -> bool {
    if slot as usize >= u.fns.len() || crate::sandbox::is_sandboxed_slot(u, slot) { return false; }
    match u.fns[slot as usize].key() {
        FnKey::Inst(..) | FnKey::Shim(_) | FnKey::Glue(..) => true,
        FnKey::Closure(_, _, parent) => *parent != slot && repeats(u, *parent),
        FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => false,
    }
}

/// Whether an option picks bodies by name or slot. No renaming keeps to such a choice.
fn picks_bodies(o: &relax_session::Options) -> bool {
    o.unroll_only.is_some() || o.opt.iter().any(|t| t.starts_with("+inl@") || t.starts_with("-inl@"))
}

/// How the key takes a symbol: its kind, and the symbol itself where a pass could know it.
fn symbol(kind: &SymKind, id: u32) -> (u8, u32) {
    match kind {
        SymKind::Data(_) => (1, 0),
        SymKind::Static(_) => (2, 0),
        SymKind::Rw(_) => (3, 0),
        SymKind::Site(_) => (4, 0),
        SymKind::Thunk(_) => (5, 0),
        SymKind::Made(_) => (6, 0),
        SymKind::Note(_) => (7, 0),
        _ => (0, id),
    }
}

impl Site {
    /// None: the body has no twin, or names something a renaming cannot follow.
    pub(super) fn new<'a>(u: &Unit, slot: u32, raw: &Func, policy: impl Hash, sym_class: u64, offered: impl Iterator<Item = Offered<'a>> + Clone) -> Option<Self> {
        let count = u.fns.len();
        if picks_bodies(&u.prog.session.options) || !repeats(u, slot) || raw.digest.as_ref()?.slots.iter().any(|&s| s as usize >= count) { return None; }
        Self::of(slot, raw, policy, sym_class, offered, |id| u.syms.kind_ref(id).map(|k| symbol(k, id)))
    }

    /// `symbol`: how the key takes a symbol (`symbol`), None for an unknown one.
    pub(super) fn of<'a>(slot: u32, raw: &Func, policy: impl Hash, sym_class: u64, offered: impl Iterator<Item = Offered<'a>> + Clone,
        symbol: impl Fn(u32) -> Option<(u8, u32)>) -> Option<Self> {
        let a = raw.aux();
        if raw.naked() || raw.plain_calls() || !a.nocapture.is_empty() || !a.call_summaries.is_empty() || !a.inl.is_empty()
            || relax_codegen::native::outline_whole(raw.name()) || relax_codegen::interp::selected(raw.name()) { return None; }
        let own = raw.digest.as_deref()?;
        let mut h = Sip128::new();
        policy.hash(&mut h);
        (raw.used_features, raw.baseline(), raw.full(), raw.keep_frames(), raw.blocks.len(), raw.blocks.n_insts()).hash(&mut h);
        let anchor = layout(&mut h, raw.file, &raw.params, &raw.vregs, a, raw.blocks.iter().map(|b| b.count()),
            raw.blocks.iter().flat_map(|b| b.pos().iter().chain(std::iter::once(b.term_pos()))))?;
        let mut site = Self { file: raw.file, anchor, ..Self::default() };
        let mut offered = offered.peekable();
        let leaf = offered.peek().is_none();
        leaf.hash(&mut h);
        if leaf && own.slots.is_empty() && own.syms.is_empty() {
            // No renaming to hash. Number zero is always the caller.
            site.slots.ids.push(slot);
            own.raw.hash(&mut h);
            site.key = h.finish128();
            return Some(site);
        }
        let slots = &mut site.slots;
        let mut sym = |h: &mut Sip128, s: u32| {
            let (n, first) = site.syms.add(s);
            n.hash(h);
            if first { (symbol(s)?, SymClass::of(sym_class, s) as u8).hash(h); }
            Some(())
        };
        slots.hash_digest(&mut h, slot, own, &mut sym)?;
        if leaf {
            site.key = h.finish128();
            return Some(site);
        }
        // One rule of the inliner names functions, for bodies with a numeric hint (compatible_float_policy).
        let named = !a.hints.is_empty() || offered.clone().any(|o| !o.body.aux().hints.is_empty());
        named.hash(&mut h);
        for o in offered {
            if o.layout == 0 || o.slot >= OWN { return None; }
            (o.attrs, o.layout).hash(&mut h);
            slots.hash_digest(&mut h, o.slot, o.body.digest.as_deref()?, &mut sym)?;
            if named { o.body.name.hash(&mut h); }
            let a = o.body.aux();
            let anchor = o.body.view().positions().find(|&p| p != 0 && rir::pos_ctx(p) == 0).unwrap_or_else(|| call_anchor(a));
            let source = site.sources.len;
            site.sources.push(Source { slot: o.slot, anchor, nested: None });
            // `lowering` is never read by these passes. Extra returns are in rets(), extended
            // dereference sizes in the lowering digest. All references share one numbering.
            for ((&s, d), &(_, anchor)) in a.inl_slots.iter().zip(&a.inl_digest).zip(&a.inl) {
                if s >= OWN { return None; }
                let d = d.as_ref()?;
                slots.hash_digest(&mut h, s, d, &mut sym)?;
                let nested = Some(u32::try_from(site.nested.len()).ok()?);
                site.nested.push(d.clone());
                site.sources.push(Source { slot: s, anchor, nested });
            }
            for note in &a.notes {
                sym(&mut h, note.id)?;
                note.off.hash(&mut h);
            }
            for &s in &a.sret_callees { slots.add(s).0.hash(&mut h); }
            for &(callee, arg, returns, extent) in &a.nocapture {
                // tail_nocapture_facts only issues direct facts. A pool-local operand cannot
                // be copied into a different function's certificate.
                match callee {
                    rir::Callee::Fn(s) => (0u8, slots.add(s).0).hash(&mut h),
                    rir::Callee::Host(s) => {
                        1u8.hash(&mut h);
                        sym(&mut h, s.id)?;
                        s.off.hash(&mut h);
                    }
                    _ => return None,
                }
                (arg, returns, extent).hash(&mut h);
            }
            // These sets arrive sorted by session slot. Order them by local number only
            // after the digest and its copies have named their slots.
            if !a.nounwind_inputs.is_empty() {
                let mut answers = Local::default();
                for &(s, v) in &a.nounwind_inputs { answers.push((slots.add(s).0, v)); }
                answers.slice_mut().sort_unstable();
                answers.slice().hash(&mut h);
            }
            if !a.nocapture.is_empty() || !a.call_summaries.is_empty() {
                if !a.call_summaries.windows(2).all(|p| p[0].0 < p[1].0) { return None; }
                let mut summaries = a.call_summaries.clone();
                for (s, _) in &mut summaries { *s = slots.add(*s).0; }
                summaries.sort_unstable_by_key(|x| x.0);
                summaries.hash(&mut h);
                site.facts.push(Facts { source, nocapture: a.nocapture.clone(), summaries });
            }
        }
        site.key = h.finish128();
        Some(site)
    }

    #[cfg(test)]
    pub(super) fn key(&self) -> u128 { self.key }
}

/// A finished build with its slots and symbols by number (`Site`).
struct Template {
    cold: bool,
    bare: bool,
    file: u32,
    anchor: u64,
    compiled: Compiled,
    inlined: Vec<u32>,
    nounwind: Vec<(u32, bool)>,
    /// Index in Site::sources and the original anchor for each inline context.
    ctx: Vec<(usize, u64)>,
}

/// `relocs` with every slot and symbol mapped. None: one has no counterpart.
fn renamed(relocs: &[RelocAt], slot: impl Fn(u32) -> Option<u32>, sym: impl Fn(u32) -> Option<u32>) -> Option<Vec<RelocAt>> {
    let mut to = Vec::with_capacity(relocs.len());
    for r in relocs {
        let target = match r.target {
            Reloc::Sym(s) => Reloc::Sym(Sym { id: sym(s.id)?, off: s.off }),
            Reloc::Slot(s) => Reloc::Slot(slot(s)?),
            Reloc::Thunk(s) => Reloc::Thunk(slot(s)?),
            Reloc::Call(s) => Reloc::Call(slot(s)?),
            Reloc::Body(s) => Reloc::Body(slot(s)?),
            t @ (Reloc::TlsKey | Reloc::TlsSlow | Reloc::Resume) => t,
            // An address of this process names what no number stands for.
            Reloc::Value(_) => return None,
        };
        to.push(RelocAt { target, ..*r });
    }
    Some(to)
}

/// A symbol a pass brought in (the runtime's memset) has no number: it stands for itself.
const OWN: u32 = 1 << 31;

impl Template {
    fn new(site: &Site, body: &TargetBaseline) -> Option<Self> {
        let c = &body.compiled;
        if !c.part_calls.is_empty() || !c.rir_map.is_empty() || !c.rir_emitted.is_empty() || body.digest.ctx.len() >= rir::POS_CTX_LOST as usize { return None; }
        let slot = |s: u32| site.slots.number(s);
        let sym = |s: u32| site.syms.number(s).or((s < OWN).then_some(s | OWN));
        // The inliner appends each offer's existing contexts immediately after its own.
        let sources = site.sources.slice();
        let mut ctx = Vec::with_capacity(body.digest.ctx.len());
        let mut next = 0;
        for (callee, d) in &body.digest.ctx {
            let s = callee.as_slot()?;
            let Dg::Taken(d) = d else { return None };
            if let Some(n) = sources.get(next).and_then(|x| x.nested) {
                if sources[next].slot != s || site.nested.get(n as usize)? != d { return None; }
            } else {
                next = sources.iter().position(|x| x.slot == s && x.nested.is_none())?;
            }
            ctx.push((next, sources[next].anchor));
            next += 1;
        }
        if sources.get(next).is_some_and(|x| x.nested.is_some()) { return None; }
        if !body.bare && site.facts.is_empty() { return None; }
        let t = Self {
            cold: body.cold, bare: body.bare, file: site.file, anchor: site.anchor, ctx,
            compiled: Compiled {
                used_features: c.used_features, code: c.code.clone(), pc_map: c.pc_map.clone(), frame_size: c.frame_size, text_len: c.text_len,
                alloc_sig: c.alloc_sig, relocs: renamed(&c.relocs, slot, sym)?, part_calls: Vec::new(), rir_map: Vec::new(), rir_emitted: String::new(),
            },
            inlined: body.inlined.iter().map(|&s| slot(s)).collect::<Option<_>>()?,
            nounwind: body.nounwind.iter().map(|&(s, x)| Some((slot(s)?, x))).collect::<Option<_>>()?,
        };
        // Facts that do not replay here do so for no twin.
        if !site.facts.is_empty() { t.copied_facts(site)?; }
        Some(t)
    }

    fn bytes(&self) -> usize {
        let c = &self.compiled;
        size_of::<(u128, Arc<Self>, Self)>() + c.code.len() + size_of_val(&c.pc_map[..]) + size_of_val(&c.relocs[..])
            + size_of_val(&self.inlined[..]) + size_of_val(&self.nounwind[..]) + size_of_val(&self.ctx[..])
    }

    /// A call belongs to its parent context. Its untagged anchor belongs to the new context.
    /// PC_VARS carries opaque bytes in the low word, even when that word is zero.
    fn pc_map(&self, site: &Site) -> Option<Vec<(u32, u64)>> {
        let mut inline = 0;
        let mut map = Vec::with_capacity(self.compiled.pc_map.len());
        for &(pc, p) in &self.compiled.pc_map {
            let mut context = rir::pos_ctx(p) as usize;
            if pc == u32::MAX {
                inline += 1;
                if inline % 2 == 0 {
                    if context != 0 { return None; }
                    context = inline / 2;
                } else if context > inline / 2 { return None; }
            }
            let pos = if pc == relax_backend::dbgloc::PC_VARS {
                if p >> 32 != u64::from(self.file) { return None; }
                u64::from(site.file) << 32 | u64::from(p as u32)
            } else {
                let (from, to) = if context == 0 { (self.anchor, site.anchor) } else {
                    let &(i, from) = self.ctx.get(context - 1)?;
                    (from, site.sources.slice().get(i)?.anchor)
                };
                match place(p, from)? {
                    Place::Missing | Place::Fixed(_) => p,
                    Place::Near(by) => {
                        let off = u32::try_from(i64::from(to as u32) + by).ok()?;
                        let plain = to & !u64::from(u32::MAX) | u64::from(off);
                        if to == 0 || plain == 0 { return None; }
                        rir::pos_with_ctx(plain, rir::pos_ctx(p))
                    }
                }
            };
            map.push((pc, pos));
        }
        if !map.is_empty() && inline != self.ctx.len() * 2 { return None; }
        Some(map)
    }

    /// Replay the facts of actual copies in inline order. A pre-inlined offer already
    /// includes its nested facts. The final summaries must be in destination slot order.
    fn copied_facts(&self, site: &Site) -> Option<Func> {
        let mut f = Func::new(String::new(), site.file);
        let ops = rir::OpPool::default();
        for &(i, _) in &self.ctx {
            let Some(input) = site.facts.iter().find(|x| x.source == i) else { continue };
            for fact in &input.nocapture { f.add_nocapture(&ops, fact); }
            let sums = &mut f.aux_mut().call_summaries;
            for &(n, sum) in &input.summaries {
                let s = site.slots.id(n)?;
                match sums.binary_search_by_key(&s, |x| x.0) {
                    Ok(k) => {
                        let both = sums[k].1.meet(sum);
                        if both.has_facts() { sums[k].1 = both; } else {
                            // Dropping the entry and later reinserting it depends on how
                            // bottom-up preparation grouped the copies.
                            if self.ctx.len() > 2 { return None; }
                            sums.remove(k);
                        }
                    }
                    Err(k) => sums.insert(k, (s, sum)),
                }
            }
        }
        if self.bare != (f.aux().nocapture.is_empty() && f.aux().call_summaries.is_empty()) { return None; }
        Some(f)
    }

    /// The build of `site`, whose own body has digest `own`; `digest`: that of an offered body.
    fn bind<'a>(&self, site: &Site, own: &Arc<BodyDigest>, digest: impl Fn(u32) -> Option<&'a Arc<BodyDigest>>) -> Option<TargetBaseline> {
        let slot = |n: u32| site.slots.id(n);
        let sym = |n: u32| if n & OWN != 0 { Some(n & !OWN) } else { site.syms.id(n) };
        let c = &self.compiled;
        // Both lists are in slot order.
        let mut inlined = self.inlined.iter().map(|&n| slot(n)).collect::<Option<Vec<_>>>()?;
        inlined.sort_unstable();
        let mut nounwind = self.nounwind.iter().map(|&(n, x)| Some((slot(n)?, x))).collect::<Option<Vec<_>>>()?;
        nounwind.sort_unstable();
        let ctx = self.ctx.iter().map(|&(i, _)| {
            let src = site.sources.slice().get(i)?;
            let d = match src.nested {
                Some(n) => site.nested.get(n as usize)?,
                None => digest(src.slot)?,
            };
            Some((Callee::from_slot(src.slot), Dg::Taken(d.clone())))
        }).collect::<Option<_>>()?;
        let facts = if site.facts.is_empty() { Default::default() } else {
            crate::cache::pool_capture::BuildFacts::lowered(&self.copied_facts(site)?)
        };
        Some(TargetBaseline {
            slot: slot(0)?, cold: self.cold, bare: self.bare, inlined, nounwind, facts,
            digest: Arc::new(CodeDigest { own: Dg::Taken(own.clone()), ctx }),
            compiled: Compiled {
                used_features: c.used_features, code: c.code.clone(), pc_map: self.pc_map(site)?, frame_size: c.frame_size, text_len: c.text_len,
                alloc_sig: c.alloc_sig, relocs: renamed(&c.relocs, slot, sym)?, part_calls: Vec::new(), rir_map: Vec::new(), rir_emitted: String::new(),
            },
        })
    }
}

/// The builds used lately, and those of the time before: a full `new` takes the place of `old`.
#[derive(Default)]
struct Shard {
    new: crate::fxhash::HashMap<u128, Arc<Template>>,
    old: crate::fxhash::HashMap<u128, Arc<Template>>,
    bytes: usize,
}

impl Shard {
    fn put(&mut self, key: u128, t: Arc<Template>, room: usize) {
        self.bytes += t.bytes();
        self.new.insert(key, t);
        if self.bytes > room {
            self.old = std::mem::take(&mut self.new);
            self.bytes = 0;
        }
    }
}

/// The templates of one walk. No lock is held while a body is keyed, built or bound.
pub(super) struct Templates {
    shards: [relax_base::CachePadded<Mutex<Shard>>; SHARDS],
    /// what `Shard::new` may hold
    room: usize,
}

impl Templates {
    pub(super) fn new(bytes: usize) -> Self {
        Self { shards: std::array::from_fn(|_| relax_base::CachePadded::new(Mutex::default())), room: bytes / SHARDS / 2 }
    }

    fn shard(&self, key: u128) -> std::sync::MutexGuard<'_, Shard> {
        self.shards[(key >> 64) as usize % SHARDS].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A build of an equal body, as `site`'s own.
    pub(super) fn take<'a>(&self, site: &Site, own: &Arc<BodyDigest>, digest: impl Fn(u32) -> Option<&'a Arc<BodyDigest>>) -> Option<TargetBaseline> {
        let found = {
            let mut s = self.shard(site.key);
            if let Some(t) = s.new.get(&site.key) { t.clone() } else {
                let t = s.old.remove(&site.key)?;
                s.put(site.key, t.clone(), self.room);
                t
            }
        };
        found.bind(site, own, digest)
    }

    /// Keeps `body`, the build of `site`, for the equal ones to come.
    pub(super) fn keep(&self, site: &Site, body: &TargetBaseline) {
        let Some(t) = Template::new(site, body).map(Arc::new).filter(|t| t.bytes() <= self.room) else { return };
        let mut s = self.shard(site.key);
        if !s.new.contains_key(&site.key) { s.put(site.key, t, self.room); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit::{aot_opt, x64};
    use rir::{Callee as Call, Cls, Inst, Term};

    fn pos(file: u32, byte: u32) -> u64 {
        u64::from(file) << 32 | u64::from(byte)
    }

    fn body(file: u32, byte: u32, call: Option<u32>) -> Func {
        let mut f = Func::new(format!("f{file}"), file);
        let (p, r) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params.push(p.into());
        f.push_ret(Cls::I);
        f.block();
        let i = match call {
            Some(s) => f.ops.call(Call::Fn(s), [p], [r]),
            None => Inst::IBinI(rir::IOp::Add, rir::U64, r, p, 5),
        };
        f.blocks.at_mut(0).push(i, pos(file, byte));
        f.blocks[0].term = Term::Ret1(r);
        f.blocks.set_term_pos(0, pos(file, byte - 3));
        f.digest = Some(crate::gate::take(&f));
        f
    }

    fn site(slot: u32, f: &Func, offers: &[(u32, &PackedFunc)]) -> Option<Site> {
        let offered = offers.iter().map(|&(slot, body)| Offered { slot, attrs: relax_codegen::opt::ATTR_ALWAYS, body, layout: layout_of(body) });
        Site::of(slot, f, (), 0, offered, |_| Some((1, 0)))
    }

    /// A fresh build and the body the back end had.
    fn build(slot: u32, f: &Func, offers: &[(u32, &PackedFunc)]) -> (TargetBaseline, Func) {
        let opts = relax_session::Options::default();
        let snap: Vec<_> = offers.iter().map(|&(s, b)| (s, Arc::new(b.thaw()), relax_codegen::opt::ATTR_ALWAYS)).collect();
        let (cg, inlined) = aot_opt::optimize_cache_target(&opts, slot, f.name(), f.clone(), None, false, None, &snap).unwrap();
        let mut compiled = relax_codegen::native::compile_freq(&opts, &cg, &x64::Env::standalone(true), None).unwrap();
        compiled.pc_map.dedup_by(|a, b| a.0 < relax_backend::dbgloc::PC_VARS && a.1 == b.1);
        let body = TargetBaseline {
            slot, cold: false, compiled, digest: crate::gate::of_func(&cg), inlined, nounwind: cg.aux().nounwind_inputs.clone(),
            bare: cg.aux().nocapture.is_empty() && cg.aux().call_summaries.is_empty(),
            facts: crate::cache::pool_capture::BuildFacts::lowered(&cg),
        };
        (body, cg)
    }

    /// `next` takes the build of `first`, equal to its own fresh one in all a record holds.
    fn shared(first: &Site, original: &TargetBaseline, next: &Site, own: &Func, offers: &[(u32, &PackedFunc)], (b, cg): &(TargetBaseline, Func)) -> TargetBaseline {
        assert_eq!(first.key(), next.key());
        let templates = Templates::new(1 << 20);
        templates.keep(first, original);
        let digest = |s| offers.iter().find(|x| x.0 == s).and_then(|x| x.1.digest.as_ref());
        let a = templates.take(next, own.digest.as_ref().unwrap(), digest).unwrap();
        // what BuildFacts::lowered takes, of the replay and of the fresh build
        let facts = Template::new(first, original).unwrap().copied_facts(next).unwrap();
        assert_eq!(facts.aux().call_summaries, cg.aux().call_summaries);
        assert_eq!(format!("{:?}", facts.aux().nocapture), format!("{:?}", cg.aux().nocapture));
        let (x, y) = (&a.compiled, &b.compiled);
        assert_eq!(x.code, y.code, "instructions, pools and unwind trailers");
        assert_eq!(x.pc_map, y.pc_map);
        assert_eq!(x.relocs, y.relocs);
        assert_eq!((x.used_features, x.frame_size, x.text_len, x.alloc_sig), (y.used_features, y.frame_size, y.text_len, y.alloc_sig));
        assert_eq!((a.slot, a.cold, a.bare, &a.inlined, &a.nounwind), (b.slot, b.cold, b.bare, &b.inlined, &b.nounwind));
        assert_eq!(format!("{:?}", a.digest), format!("{:?}", b.digest));
        a
    }

    #[test]
    fn non_generic_functions_in_different_files_share_a_build() {
        isolated_test!(non_generic_functions_in_different_files_share_a_build);
        let (u, ids) = crate::jit::tests::unit_of("cross_file_template", "#![no_std] pub fn a(x:u64)->u64{x+5} pub fn b(x:u64)->u64{x+5}", &["a", "b"], false);
        crate::owner::call(crate::owner::Class::Program, || {
            let (a, b) = (body(1, 42, None), body(27, 8200, None));
            let key = |slot, f: &Func| Site::new(&u, slot, f, (), 0, std::iter::empty()).unwrap();
            let (first, next) = (key(ids[0], &a), key(ids[1], &b));
            let hit = shared(&first, &build(ids[0], &a, &[]).0, &next, &b, &[], &build(ids[1], &b, &[]));
            assert!(hit.compiled.pc_map.iter().any(|&(_, p)| rir::pos_file(p) == b.file));
            assert!(hit.compiled.pc_map.iter().all(|&(_, p)| p == 0 || rir::pos_file(p) == b.file));
        });
    }

    #[test]
    fn options_that_pick_bodies_by_name_or_slot_turn_reuse_off() {
        isolated_test!(options_that_pick_bodies_by_name_or_slot_turn_reuse_off);
        let keyed = |opt: &[&str], unroll: Option<&str>| {
            let mut session = crate::Session::default();
            session.options.ctfe = crate::options::Ctfe::Off;
            session.options.opt.extend(opt.iter().map(|o| o.to_string()));
            session.options.unroll_only = unroll.map(Into::into);
            let (u, ids) = crate::jit::tests::unit_of_session("picked_template", "#![no_std] pub fn a(x:u64)->u64{x+5}", &["a"], session);
            crate::owner::call(crate::owner::Class::Program, || Site::new(&u, ids[0], &body(1, 42, None), (), 0, std::iter::empty()).is_some())
        };
        assert!(keyed(&["-pairbits"], None));
        assert!(!keyed(&["-pairbits", "+inl@7"], None) && !keyed(&["-inl@7"], None) && !keyed(&[], Some("a")));
    }

    /// The digest predates preparation. A copy of this offer also takes an existing inline
    /// context with a third file and a digest that is absent from the caller's snapshot.
    fn prepared(file: u32, byte: u32, calls: u32, nested: u32) -> Func {
        let mut f = body(file, byte, Some(calls));
        let inner = pos(file + 1, byte * 2);
        f.blocks.set_term_pos(0, rir::pos_with_ctx(inner + 2, 1));
        let a = f.aux_mut();
        a.inl.push((pos(file, byte - 3), inner));
        a.inl_slots.push(nested);
        a.inl_digest.push(Some(Arc::new(BodyDigest { raw: 13, slots: vec![calls], syms: vec![] })));
        a.nocapture.push((Call::Fn(calls), 0, false, Some(rir::Access { read: (0, 4), write: (0, 0) })));
        a.call_summaries.push((calls, rir::IpSummary { flags: rir::IP_VALID | rir::IP_READONLY, ..rir::IpSummary::UNKNOWN }));
        a.call_summaries.push((nested, rir::IpSummary { flags: rir::IP_VALID | rir::IP_NOUNWIND, ..rir::IpSummary::UNKNOWN }));
        a.call_summaries.sort_unstable_by_key(|x| x.0);
        a.nounwind_inputs = vec![(calls, false), (nested, true)];
        a.nounwind_inputs.sort_unstable();
        f
    }

    #[test]
    fn offered_and_nested_copies_rebind_their_own_positions_digests_and_facts() {
        // The original caller and callee even share an anchor. Their twin separates them.
        let (a, b) = (body(2, 30, Some(11)), body(6, 40, Some(24)));
        let x = prepared(2, 30, 12, 13).into_packed();
        let y = prepared(9, 600, 23, 22).into_packed();
        let (first, next) = (site(10, &a, &[(11, &x)]).unwrap(), site(25, &b, &[(24, &y)]).unwrap());
        let (original, _) = build(10, &a, &[(11, &x)]);
        assert!(!original.bare);
        let hit = shared(&first, &original, &next, &b, &[(24, &y)], &build(25, &b, &[(24, &y)]));
        assert_eq!(hit.inlined, [22, 24]);
        assert!(hit.nounwind.contains(&(23, false)));
        assert!(hit.compiled.pc_map.ends_with(&[
            (u32::MAX, pos(6, 40)), (u32::MAX, pos(9, 600)),
            (u32::MAX, rir::pos_with_ctx(pos(9, 597), 1)), (u32::MAX, pos(10, 1200)),
        ]));
        let template = Template::new(&first, &original).unwrap();
        let facts = template.copied_facts(&next).unwrap();
        assert_eq!(facts.aux().call_summaries, y.aux().call_summaries);
        assert!(matches!(facts.aux().nocapture[..], [(Call::Fn(23), 0, false, Some(rir::Access { read: (0, 4), write: (0, 0) }))]));
        assert!(template.bind(&next, b.digest.as_ref().unwrap(), |_| None).is_none());
    }

    /// Two copies answer for one callee. Answers with nothing in common leave no template behind.
    #[test]
    fn overlapping_summaries_meet_and_an_ambiguous_loss_is_not_kept() {
        let caller = |file, byte, calls: [u32; 2]| {
            let mut f = body(file, byte, Some(calls[0]));
            let r = f.vreg(Cls::I);
            let Term::Ret1(mid) = f.blocks[0].term else { unreachable!() };
            let i = f.ops.call(Call::Fn(calls[1]), [mid], [r]);
            f.blocks.at_mut(0).push(i, pos(file, byte + 9));
            f.blocks[0].term = Term::Ret1(r);
            f.digest = Some(crate::gate::take(&f));
            f
        };
        let offer = |file, byte, callee, nested, flags| {
            let mut f = prepared(file, byte, callee, nested);
            let s = f.aux_mut().call_summaries.iter_mut().find(|x| x.0 == callee).unwrap();
            s.1.flags = rir::IP_VALID | flags;
            f.into_packed()
        };
        let both = rir::IP_READONLY | rir::IP_NOUNWIND;
        let (a, b) = (caller(1, 40, [11, 12]), caller(7, 900, [24, 23]));
        let (x, y) = ([offer(2, 30, 13, 14, rir::IP_READONLY), offer(4, 50, 13, 15, both)], [offer(9, 600, 21, 22, rir::IP_READONLY), offer(3, 80, 21, 20, both)]);
        let (from, to) = ([(11, &x[0]), (12, &x[1])], [(24, &y[0]), (23, &y[1])]);
        let (first, next) = (site(10, &a, &from).unwrap(), site(25, &b, &to).unwrap());
        let fresh = build(25, &b, &to);
        assert_eq!(fresh.1.aux().call_summaries.iter().find(|x| x.0 == 21).unwrap().1.flags, rir::IP_VALID | rir::IP_READONLY);
        shared(&first, &build(10, &a, &from).0, &next, &b, &to, &fresh);

        let apart = offer(4, 50, 13, 15, rir::IP_NOUNWIND);
        let from = [(11, &x[0]), (12, &apart)];
        let (lost, templates) = (site(10, &a, &from).unwrap(), Templates::new(1 << 20));
        templates.keep(&lost, &build(10, &a, &from).0);
        assert!(templates.shard(lost.key()).new.is_empty());
    }

    #[test]
    fn different_offered_facts_signatures_or_relative_positions_miss() {
        let f = body(1, 90, Some(11));
        let base = prepared(2, 30, 12, 13);
        let key = |g: &Func| site(10, &f, &[(11, &g.freeze())]).map(|s| s.key());
        let original = key(&base).unwrap();
        let miss = |edit: &dyn Fn(&mut Func)| {
            let mut other = base.clone();
            edit(&mut other);
            assert_ne!(key(&other), Some(original));
        };
        miss(&|g| g.aux_mut().nocapture[0].2 = true);
        miss(&|g| g.aux_mut().nocapture[0].0 = Call::Fn(13));
        miss(&|g| g.aux_mut().call_summaries[0].1.flags |= rir::IP_NOUNWIND);
        miss(&|g| g.aux_mut().nounwind_inputs[0].1 = true);
        miss(&|g| g.aux_mut().sret_callees.push(12));
        miss(&|g| g.aux_mut().inl_slots[0] = 12);
        miss(&|g| Arc::make_mut(g.aux_mut().inl_digest[0].as_mut().unwrap()).raw += 1);
        miss(&|g| g.aux_mut().inl_digest[0] = None);
        miss(&|g| g.aux_mut().inl[0].0 += 1);
        miss(&|g| g.aux_mut().inl.clear());
        miss(&|g| g.aux_mut().pending.push(12));
        miss(&|g| g.set_rets([Cls::F64]));
        miss(&|g| g.aux_mut().cabi = Some(Box::new(rir::CSig {
            conv: rir::CConv::Host, args: vec![], ret: None, n_fixed: 0, ret_narrow: None, unwinds: true, math: false,
        })));
        miss(&|g| g.blocks.set_term_pos(0, rir::pos_with_ctx(pos(3, 63), 1)));
        miss(&|g| g.blocks.set_term_pos(0, rir::pos_with_ctx(pos(3, 62), rir::POS_CTX_LOST)));
    }

    #[test]
    fn unmappable_relocations_and_positions_miss_and_debug_bytes_survive() {
        let (a, b) = (body(1, 10, None), body(7, u32::MAX, None));
        let (first, next) = (site(10, &a, &[]).unwrap(), site(20, &b, &[]).unwrap());
        assert_eq!(first.key(), next.key());
        let (mut built, _) = build(10, &a, &[]);
        for target in [Reloc::Value(7), Reloc::Call(99)] {
            built.compiled.relocs.push(RelocAt { at: 0, kind: rir::RelocKind::Pool64, target });
            assert!(Template::new(&first, &built).is_none());
            built.compiled.relocs.pop();
        }
        let bind = |t: &Template| t.bind(&next, b.digest.as_ref().unwrap(), |_| None);
        for p in [pos(1, 11), rir::pos_with_ctx(pos(1, 10), 1), 1 << 63] {
            built.compiled.pc_map = vec![(0, p)];
            assert!(Template::new(&first, &built).and_then(|t| bind(&t)).is_none());
        }
        let vars = relax_backend::dbgloc::PC_VARS;
        built.compiled.pc_map = vec![(0, 0), (1, pos(1, 7)), (2, pos(3, 5)), (vars, pos(1, 4)), (vars, pos(1, 0))];
        let hit = bind(&Template::new(&first, &built).unwrap()).unwrap();
        assert_eq!(hit.compiled.pc_map, [(0, 0), (1, pos(7, u32::MAX - 3)), (2, pos(3, 5)), (vars, pos(7, 4)), (vars, pos(7, 0))]);
    }

    /// Twins move together only within the file of their anchor.
    #[test]
    fn a_position_in_another_file_stays_where_it_is() {
        let with = |file, byte, other| { let mut f = body(file, byte, None); f.blocks.set_term_pos(0, other); f };
        let (a, b) = (with(1, 40, pos(5, 90)), with(2, 700, pos(5, 90)));
        let key = |f: &Func| site(10, f, &[]).unwrap().key();
        assert_eq!(key(&a), key(&b));
        // the same bytes in a third file, elsewhere in this one, or in the twin's own file
        for other in [with(2, 700, pos(6, 90)), with(2, 700, pos(5, 91)), with(5, 700, pos(5, 90))] { assert_ne!(key(&a), key(&other)); }
        let (first, next) = (site(10, &a, &[]).unwrap(), site(20, &b, &[]).unwrap());
        shared(&first, &build(10, &a, &[]).0, &next, &b, &[], &build(20, &b, &[]));
    }

    #[test]
    fn numbers_stay_inline_then_spill_in_first_use_order() {
        let mut ns = Numbers::default();
        for n in 0..64 {
            let id = 100 - n;
            assert_eq!(ns.add(id), (n, true));
            assert_eq!(ns.add(id), (n, false));
            if n < LOCAL as u32 { assert_eq!((ns.of.capacity(), ns.ids.large.capacity()), (0, 0)); }
        }
        for n in 0..64 {
            assert_eq!(ns.id(n), Some(100 - n));
            assert_eq!(ns.number(100 - n), Some(n));
        }
    }
}
