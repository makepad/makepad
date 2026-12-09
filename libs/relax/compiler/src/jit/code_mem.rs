//! Executable memory: code kinds and tables, the code window, thunks, patching, data and symbol placement, PC maps.

use super::*;

/// Sets the kind of the code this thread installs while the guard lives (an outer setting wins:
/// a path that knows more, e.g. O3-always's first code, wraps the generic install).
pub(crate) struct CodeAs(pub(super) Option<CodeKind>);

pub(crate) fn code_as(k: CodeKind) -> CodeAs {
    let prev = CODE_AS.try_with(|c| c.get()).ok().flatten();
    if prev.is_none() {
        let _ = CODE_AS.try_with(|c| c.set(Some(k)));
    }
    CodeAs(prev)
}

impl Drop for CodeAs {
    fn drop(&mut self) {
        let p = self.0;
        let _ = CODE_AS.try_with(|c| c.set(p));
    }
}

pub(super) fn code_as_now() -> Option<CodeKind> {
    CODE_AS.try_with(|c| c.get()).ok().flatten()
}

/// What one code body references, read off the relocations that linked those exact bytes: the
/// slots it calls or names (a call, a callable address, a table word), of those the ones whose
/// callable address it takes (a fn pointer it makes), the data objects it names (their `syms`
/// index: vtables, fn tables), the statics and thread-locals it names (their DefId), and its
/// call-site notes (symbol ids). Each part is sorted and holds each id once.
pub(crate) struct CodeRefs {
    pub(super) ids: Box<[u32]>,
    /// where `taken`, `data`, `statics` and `notes` start in `ids`
    pub(super) ends: [u32; 4],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Span { pub off: u32, pub len: u32 }

impl Span {
    const ABSENT: Self = Self { off: u32::MAX, len: 0 };
    const EMPTY: Self = Self { off: 0, len: 0 };

    fn is_present(self) -> bool { self.off != u32::MAX }

    fn append(pool: &mut Vec<u32>, ids: &[u32]) -> Option<Self> {
        if ids.is_empty() { return Some(Self::EMPTY); }
        if pool.len().checked_add(ids.len())? >= u32::MAX as usize { return None; }
        let span = Self { off: pool.len() as u32, len: ids.len() as u32 };
        pool.extend_from_slice(ids);
        Some(span)
    }

    fn slice(self, pool: &[u32]) -> &[u32] {
        &pool[self.off as usize..self.off as usize + self.len as usize]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct RefsMeta { pub off: u32, pub len: u32, pub ends: [u32; 4] }

impl RefsMeta {
    const ABSENT: Self = Self { off: u32::MAX, len: 0, ends: [0; 4] };
    pub(crate) const EMPTY: Self = Self { off: 0, len: 0, ends: [0; 4] };

    fn is_present(self) -> bool { self.off != u32::MAX }

    pub(crate) fn view(self, pool: &[u32]) -> CodeRefsRef<'_> {
        CodeRefsRef { ids: Span { off: self.off, len: self.len }.slice(pool), ends: self.ends }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CodeRefsRef<'a> {
    ids: &'a [u32],
    ends: [u32; 4],
}

/// The parts of a CodeRefs as they are collected (CodeRefs::new sorts them).
#[derive(Default)]
pub(crate) struct RefList {
    pub slots: Vec<u32>,
    pub taken: Vec<u32>,
    pub data: Vec<u32>,
    pub statics: Vec<u32>,
    /// Symbol ids of the body's call-site notes.
    pub notes: Vec<u32>,
}

impl RefList {
    /// A relocation naming slot `c` (`taken`: as a callable address).
    pub(crate) fn slot(&mut self, c: u32, taken: bool) {
        self.slots.push(c);
        if taken {
            self.taken.push(c);
        }
    }

    /// A relocation naming a symbol of kind `k`.
    pub(crate) fn sym_ref(&mut self, id: u32, k: Option<&crate::syms::SymKind>) {
        use crate::syms::SymKind;
        match k {
            Some(SymKind::Thunk(c)) => self.slot(*c, true),
            Some(SymKind::Data(i)) => self.data.push(*i),
            Some(SymKind::Static(d) | SymKind::StaticAddr(d) | SymKind::ThreadLocal(d)) => self.statics.push(d.0),
            Some(SymKind::Note(_)) => self.notes.push(id),
            _ => {}
        }
    }

    /// Append the five sorted sets and keep the scratch buffers for the next body.
    pub(crate) fn append_to(&mut self, ids: &mut Vec<u32>) -> Option<RefsMeta> {
        let start = ids.len();
        let mut ends = [0; 4];
        for (k, part) in [&mut self.slots, &mut self.taken, &mut self.data, &mut self.statics, &mut self.notes].into_iter().enumerate() {
            if k > 0 { ends[k - 1] = (ids.len() - start) as u32; }
            part.sort_unstable();
            part.dedup();
            if !ids.len().checked_add(part.len()).is_some_and(|n| n < u32::MAX as usize) {
                ids.truncate(start);
                return None;
            }
            ids.append(part);
        }
        let len = (ids.len() - start) as u32;
        Some(if len == 0 { RefsMeta::EMPTY } else { RefsMeta { off: start as u32, len, ends } })
    }

    pub(crate) fn clear(&mut self) {
        self.slots.clear();
        self.taken.clear();
        self.data.clear();
        self.statics.clear();
        self.notes.clear();
    }
}

impl CodeRefs {
    pub(crate) fn of_relocs(u: &Unit, relocs: &[relax_backend::rir::RelocAt]) -> CodeRefs {
        use relax_backend::rir::Reloc;
        let mut l = RefList::default();
        for r in relocs {
            match r.target {
                Reloc::Call(c) | Reloc::Body(c) | Reloc::Slot(c) => l.slot(c, false),
                Reloc::Thunk(c) => l.slot(c, true),
                Reloc::Sym(s) => l.sym_ref(s.id, u.syms.kind_ref(s.id)),
                _ => {}
            }
        }
        CodeRefs::new(l)
    }

    pub(crate) fn new(l: RefList) -> CodeRefs {
        let mut ids = Vec::with_capacity(l.slots.len() + l.taken.len() + l.data.len() + l.statics.len() + l.notes.len());
        let mut ends = [0u32; 4];
        for (k, mut part) in [l.slots, l.taken, l.data, l.statics, l.notes].into_iter().enumerate() {
            if k > 0 {
                ends[k - 1] = ids.len() as u32;
            }
            part.sort_unstable();
            part.dedup();
            ids.extend(part);
        }
        CodeRefs { ids: ids.into_boxed_slice(), ends }
    }

    pub(super) fn as_ref(&self) -> CodeRefsRef<'_> {
        CodeRefsRef { ids: &self.ids, ends: self.ends }
    }
}

impl<'a> CodeRefsRef<'a> {
    /// The slots the code calls or names.
    pub(crate) fn slots(self) -> &'a [u32] {
        &self.ids[..self.ends[0] as usize]
    }

    /// The slots whose callable address the code takes (fn pointers it makes: also in `slots`).
    pub(crate) fn taken(self) -> &'a [u32] {
        &self.ids[self.ends[0] as usize..self.ends[1] as usize]
    }

    /// The data objects the code names (`syms` data indices).
    pub(crate) fn data(self) -> &'a [u32] {
        &self.ids[self.ends[1] as usize..self.ends[2] as usize]
    }

    /// The statics and thread-locals the code names (DefId).
    pub(crate) fn statics(self) -> &'a [u32] {
        &self.ids[self.ends[2] as usize..self.ends[3] as usize]
    }

    /// The note symbols the code names.
    pub(crate) fn notes(self) -> &'a [u32] {
        &self.ids[self.ends[3] as usize..]
    }
}

#[derive(Default)]
pub struct CodeTables {
    /// (code start, code len, slot) of every code body ever installed, in address order
    /// (emit_code allocates upward; sandbox code spaces lie below later unit code)
    pub index: Vec<(u64, u32, u32)>,
    /// per `index` entry (same position): its CodeKind, packed
    pub(super) kinds: Vec<u16>,
    /// per `index` entry (same position): its install's number among all installs and when it
    /// went in (ms on clock::ms_since_start, the `t=` of the JIT's logs). A panic or fault report
    /// names a frame's code version by them (`version_of`): code windows do not lie in install
    /// order, and nothing else keeps when each body went in. Written per install, never per call.
    pub(super) installs: Vec<(u32, u32)>,
    pub(super) next_install: u32,
    /// the slots an O3 body inlined (fresh or from the cache), by code start: an inlined frame
    /// names its fn, `versions` its inliners
    inlined_spans: Vec<Span>,
    inlined_pool: Vec<u32>,
    inlined_unindexed: crate::fxhash::HashMap<u64, Box<[u32]>>,
    /// the digest gate (gate.rs): what each code body was built from, by code start -- its own
    /// lowering's digest and its inline contexts' (built, linked from the cache or the image)
    pub(super) digests: crate::fxhash::HashMap<u64, std::sync::Arc<crate::gate::CodeDigest>>,
    /// the install path, even when that path had no digest to keep
    pub(super) digest_origin: crate::fxhash::HashMap<u64, crate::gate::DigestOrigin>,
    /// what each code body references, by code start, recorded at its install whatever made it
    /// (a build, the disk cache, the startup image, a forwarder): the real-time walk reads these
    refs_meta: Vec<RefsMeta>,
    refs_pool: Vec<u32>,
    refs_unindexed: crate::fxhash::HashMap<u64, CodeRefs>,
    /// unwind info (callee-saved register saves, frame size, landing stubs) by function start
    pub unwind: crate::fxhash::HashMap<u64, UnwindInfo>,
    /// (owner start, part offset), sorted by owner. A joined body has one index entry.
    pub(super) parts: Vec<(u64, u32)>,
    /// unwind trailers of code installed from the startup image, read in place there (code
    /// start, trailer address and length; ascending): parsed when a frame of that code
    /// unwinds. `image_keeps` pins every contributing mapping.
    pub(super) image_unwind: Vec<(u64, u64, u32)>,
    // CRC and verification state of immutable snapshot trailers (0 unchecked, 1 valid, 2 invalid).
    image_unwind_crc: crate::fxhash::HashMap<u64, (u32, AtomicU8)>,
    pub(super) image_keeps: Vec<std::sync::Arc<PcFiles>>,
    /// glue that calls out with a frame record (lazy and hot entries, `enter`, the TLS slow path,
    /// register-block trampolines): (start, len, fp - sp at its call, name)
    pub(super) glue: Vec<(u64, u32, u32, &'static str)>,
    /// the code starts of twins' bodies (a sandboxed module's code, `FnKey::Sandbox`): an unwind
    /// cut at a module's edge walks past their landings (unwind_walk)
    pub(super) twins: crate::fxhash::HashSet<u64>,
}

impl CodeTables {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn install_body(
        &mut self, at: u64, len: u32, id: u32, unwind: Option<UnwindInfo>,
        part: Option<(u32, UnwindInfo)>, kind: CodeKind, twin: bool, inlined: Option<&[u32]>,
        digest: Option<(Option<std::sync::Arc<crate::gate::CodeDigest>>, crate::gate::DigestOrigin)>,
        refs: Option<CodeRefs>,
    ) {
        self.add(at, len, id, unwind, part, kind, twin);
        if let Some(inlined) = inlined { self.note_inlined(at, inlined); }
        if let Some((digest, origin)) = digest { self.note_digest(at, digest, origin); }
        if let Some(refs) = refs { self.note_refs(at, refs); }
    }

    pub(super) fn add(&mut self, at: u64, len: u32, id: u32, unwind: Option<UnwindInfo>, part: Option<(u32, UnwindInfo)>, kind: CodeKind, twin: bool) {
        // identity state (panics and faults walk it): the tables are the program's
        let _k = crate::zone_alloc::kept();
        if twin {
            self.twins.insert(at);
        }
        if let Some(i) = unwind {
            self.unwind.insert(at, i.clone());
        }
        if let Some((off, i)) = part {
            self.unwind.insert(at + off as u64, i.clone());
            self.note_part(at, off);
        }
        let install = (self.next_install, crate::clock::ms_since_start() as u32);
        self.next_install += 1;
        let k = self.insertion_point(at);
        self.insert_entry(k, (at, len, id), kind, install, RefsMeta::ABSENT, Span::ABSENT);
        if let Some(inlined) = self.inlined_unindexed.remove(&at) {
            self.set_inlined(k, at, &inlined);
        }
        if let Some(refs) = self.refs_unindexed.remove(&at) {
            self.set_refs(k, at, refs);
        }
    }

    fn insertion_point(&self, at: u64) -> usize {
        if self.index.last().is_none_or(|l| l.0 < at) { self.index.len() }
        else { self.index.partition_point(|x| x.0 < at) }
    }

    fn index_of(&self, at: u64) -> Option<usize> {
        let k = self.index.partition_point(|x| x.0 < at);
        self.index.get(k).filter(|x| x.0 == at).map(|_| k)
    }

    fn insert_entry(&mut self, k: usize, entry: (u64, u32, u32), kind: CodeKind, install: (u32, u32), refs: RefsMeta, inlined: Span) {
        if k == self.index.len() {
            self.index.push(entry);
            self.kinds.push(kind.pack());
            self.installs.push(install);
            self.refs_meta.push(refs);
            self.inlined_spans.push(inlined);
        } else {
            self.index.insert(k, entry);
            self.kinds.insert(k, kind.pack());
            self.installs.insert(k, install);
            self.refs_meta.insert(k, refs);
            self.inlined_spans.insert(k, inlined);
        }
    }

    pub(super) fn note_part(&mut self, start: u64, off: u32) {
        let _k = crate::zone_alloc::kept();
        self.note_part_in_kept(start, off);
    }

    fn note_part_in_kept(&mut self, start: u64, off: u32) {
        if self.parts.last().is_none_or(|p| p.0 < start) {
            self.parts.push((start, off));
        } else {
            let k = self.parts.partition_point(|p| p.0 < start);
            self.parts.insert(k, (start, off));
        }
    }

    /// The function whose frame holds `pc` in the body at `start`.
    pub(crate) fn function_base(&self, start: u64, pc: u64) -> u64 {
        if let Ok(k) = self.parts.binary_search_by_key(&start, |p| p.0) {
            let base = start + self.parts[k].1 as u64;
            if pc >= base { return base; }
        }
        start
    }

    /// The small second install should fit after the first without doubling the kept arrays.
    fn reserve_batch<T>(v: &mut Vec<T>, add: usize, min_spare: usize) {
        if v.capacity() - v.len() < add {
            v.reserve_exact(add + (add / 16).max(min_spare));
        }
    }

    /// If the whole batch cannot use u32 offsets, reserve only as individual spans fit.
    fn reserve_batch_pool(pool: &mut Vec<u32>, add: usize) -> bool {
        if !pool.len().checked_add(add).is_some_and(|end| end < u32::MAX as usize) { return false; }
        Self::reserve_batch(pool, add, 4096);
        true
    }

    pub(crate) fn install_prelinked_batch(&mut self, batch: &crate::cache::PrelinkBatch, all_survived: bool, fns: &crate::conc::AppendVec<FnEntry>) {
        if batch.slots.is_empty() { return; }
        let now_ms = crate::clock::ms_since_start() as u32;
        let base_seq = self.next_install;
        self.next_install += batch.slots.len() as u32;
        let n = batch.slots.len();
        let already_sorted = batch.slots.windows(2).all(|w| w[0].at < w[1].at);
        let mut order = Vec::new();
        let can_push = if already_sorted {
            self.index.last().is_none_or(|l| l.0 < batch.slots[0].at)
        } else {
            order.reserve(n);
            order.extend((0..n).filter(|&i| batch.slots[i].o3));
            order.extend((0..n).filter(|&i| !batch.slots[i].o3));
            if !order.windows(2).all(|w| batch.slots[w[0]].at < batch.slots[w[1]].at) {
                order.sort_unstable_by_key(|&i| batch.slots[i].at);
            }
            self.index.last().is_none_or(|l| l.0 < batch.slots[order[0]].at)
                && order.windows(2).all(|w| batch.slots[w[0]].at < batch.slots[w[1]].at)
        };
        let _k = crate::zone_alloc::kept();
        Self::reserve_batch(&mut self.index, n, 1024);
        Self::reserve_batch(&mut self.kinds, n, 1024);
        Self::reserve_batch(&mut self.installs, n, 1024);
        Self::reserve_batch(&mut self.refs_meta, n, 1024);
        Self::reserve_batch(&mut self.inlined_spans, n, 1024);
        let mut refs = if all_survived { batch.refs_pool.len() } else { 0 };
        let mut inlined = 0;
        let mut trailers = 0;
        for s in &batch.slots {
            if !all_survived { refs += s.refs_meta.len as usize; }
            if s.o3 { inlined += (s.inlined.1 - s.inlined.0) as usize; }
            // Ordinary trailers have one entry. A joined trailer ends in the part header.
            if batch.pre_split_trailers {
                trailers += usize::from(!s.trailer.is_empty()) + usize::from(s.part_trailer.is_some());
            } else if let Some(&magic) = s.trailer.last() {
                trailers += 1 + usize::from(magic == relax_backend::rir::UNWIND_MAGIC_PART as u8);
            }
        }
        Self::reserve_batch(&mut self.image_unwind, trailers, 1024);
        let refs_fit = Self::reserve_batch_pool(&mut self.refs_pool, refs);
        let inlined_fit = Self::reserve_batch_pool(&mut self.inlined_pool, inlined);
        let refs_base = if all_survived && refs_fit {
            Span::append(&mut self.refs_pool, &batch.refs_pool).map(|s| s.off)
        } else {
            None
        };
        let keeping = crate::gate::keeping();
        let mut last_keep = std::ptr::null();
        for i in 0..n {
            // Duplicate starts have add's insertion precedence, in image order.
            let img_idx = if can_push && !already_sorted { order[i] } else { i };
            let s = &batch.slots[img_idx];
            let k = if can_push { self.index.len() } else { self.insertion_point(s.at) };
            let mut m = s.refs_meta;
            if m.len != 0 {
                if let Some(base) = refs_base {
                    m.off += base;
                } else {
                    let r = batch.refs_of(s);
                    if !refs_fit { Self::reserve_batch_pool(&mut self.refs_pool, r.ids.len()); }
                    if let Some(span) = Span::append(&mut self.refs_pool, r.ids) {
                        m.off = span.off;
                    } else {
                        self.refs_unindexed.insert(s.at, CodeRefs { ids: r.ids.into(), ends: r.ends });
                        m = RefsMeta::ABSENT;
                    }
                }
            }
            if m.is_present() && !self.refs_unindexed.is_empty() { self.refs_unindexed.remove(&s.at); }
            let inlined = if s.o3 {
                let ids = &batch.inlined_pool[s.inlined.0 as usize..s.inlined.1 as usize];
                if !inlined_fit { Self::reserve_batch_pool(&mut self.inlined_pool, ids.len()); }
                match Span::append(&mut self.inlined_pool, ids) {
                    Some(span) => {
                        if !self.inlined_unindexed.is_empty() { self.inlined_unindexed.remove(&s.at); }
                        span
                    }
                    None => { self.inlined_unindexed.insert(s.at, ids.into()); Span::ABSENT }
                }
            } else {
                Span::ABSENT
            };
            self.insert_entry(k, (s.at, s.len, s.id), super::startup::image_code_kind(s),
                (base_seq + img_idx as u32, now_ms), m, inlined);
            if !batch.sandbox_free && matches!(fns[s.id as usize].key, FnKey::Sandbox(_)) { self.twins.insert(s.at); }
            if batch.pre_split_trailers {
                if !s.trailer.is_empty() {
                    self.add_snapshot_trailer(s.at, s.trailer, s.trailer_crc32);
                }
                if let Some((off, bytes)) = s.part_trailer {
                    self.add_snapshot_trailer(s.at + u64::from(off), bytes, s.part_trailer_crc32);
                    self.note_part_in_kept(s.at, off);
                }
                self.keep_mapping(&s.pc, &mut last_keep);
            } else {
                self.add_image_trailers_in_kept(s.at, s.len, s.trailer, &s.pc, &mut last_keep);
            }
            if keeping { self.note_digest(s.at, s.digest.clone(), crate::gate::DigestOrigin::StartupImage); }
        }
    }

    /// Which code version of its slot the body at `start` is: (its number, counted from 1 in
    /// install order; how many bodies the slot has had; when it went in, ms on
    /// clock::ms_since_start). The index never drops a body, so the count is every install. A
    /// report's lookup, one pass over the index.
    pub fn version_of(&self, start: u64) -> Option<(u32, u32, u32)> {
        let k = self.index.partition_point(|x| x.0 < start);
        let e = self.index.get(k).filter(|e| e.0 == start)?;
        let (seq, ms) = *self.installs.get(k)?;
        let (mut before, mut all) = (0, 0);
        for (x, i) in self.index.iter().zip(&self.installs) {
            if x.2 == e.2 {
                all += 1;
                before += (i.0 < seq) as u32;
            }
        }
        Some((before + 1, all, ms))
    }

    /// The code a frame's pc is in, for a person: "O3 fresh, v3 of 3, tiered at t=12.345 s" (its
    /// tier, origin and version; "no code body" where the tables hold none).
    pub fn code_label(&self, pc: u64) -> String {
        let Some((start, _, _)) = self.entry_at(pc) else { return "no code body".to_string() };
        let k = self.kind_of(start);
        match self.version_of(start) {
            Some((v, of, ms)) => format!("{} {}, v{} of {}, tiered at t={:.3} s", k.tier_name(), k.origin_name(), v, of, ms as f64 / 1000.0),
            None => format!("{} {}", k.tier_name(), k.origin_name()),
        }
    }

    /// Whether the code body that starts at `start` is a twin's (a sandboxed module's code).
    pub fn is_twin(&self, start: u64) -> bool {
        self.twins.contains(&start)
    }

    /// The kind of the code body that starts at `start`.
    pub fn kind_of(&self, start: u64) -> CodeKind {
        let k = self.index.partition_point(|x| x.0 < start);
        match self.index.get(k) {
            Some(e) if e.0 == start => self.kinds.get(k).map_or(CodeKind::default(), |v| CodeKind::unpack(*v)),
            _ => CodeKind::default(),
        }
    }

    /// The slots inlined by the body at `start`: bodies built in this run (from their RIR,
    /// O3 bodies from their own list), or O3 bodies linked from the cache or startup image.
    /// An empty record means the body inlined nothing. Other linked code has no record.
    pub fn inlined_at(&self, start: u64) -> Option<&[u32]> {
        if let Some(span) = self.index_of(start).map(|k| self.inlined_spans[k]).filter(|s| s.is_present()) {
            return Some(span.slice(&self.inlined_pool));
        }
        self.inlined_unindexed.get(&start).map(|b| &b[..])
    }

    pub(super) fn note_inlined(&mut self, start: u64, inlined: &[u32]) {
        let _k = crate::zone_alloc::kept();
        if let Some(k) = self.index_of(start) {
            self.set_inlined(k, start, inlined);
        } else {
            self.inlined_unindexed.insert(start, inlined.into());
        }
    }

    fn set_inlined(&mut self, k: usize, start: u64, inlined: &[u32]) {
        self.inlined_spans[k] = match Span::append(&mut self.inlined_pool, inlined) {
            Some(span) => { self.inlined_unindexed.remove(&start); span }
            None => { self.inlined_unindexed.insert(start, inlined.into()); Span::ABSENT }
        };
    }

    /// The digests the code body at `start` was built from (gate.rs).
    pub(crate) fn digest_at(&self, start: u64) -> Option<std::sync::Arc<crate::gate::CodeDigest>> {
        self.digests.get(&start).cloned()
    }

    pub(crate) fn digest_origin_at(&self, start: u64) -> Option<crate::gate::DigestOrigin> {
        self.digest_origin.get(&start).copied()
    }

    pub(super) fn note_digest(&mut self, start: u64, d: Option<std::sync::Arc<crate::gate::CodeDigest>>, origin: crate::gate::DigestOrigin) {
        if !crate::gate::keeping() {
            return;
        }
        let _k = crate::zone_alloc::kept();
        self.digest_origin.insert(start, origin);
        match d {
            Some(d) => self.digests.insert(start, d),
            None => self.digests.remove(&start),
        };
    }

    /// The digest gate lets go of the bodies no slot runs and no rollback restores: the digests
    /// and install paths of every code start outside `active_starts` go. A patch compares only
    /// the digest of the code a slot runs now (gate::running) or comes back to. Everything a
    /// frame still in an old body needs stays: its index entry, kind and install, its references
    /// (the real-time walk reads a replaced body's), its unwind info, parts and inlined slots.
    /// Returns (entries dropped, their approximate bytes).
    pub(crate) fn retire_superseded(&mut self, active_starts: &crate::fxhash::HashSet<u64>) -> (usize, usize) {
        let (mut n, mut bytes) = (0usize, 0usize);
        self.digests.retain(|at, d| {
            let keep = active_starts.contains(at);
            if !keep {
                n += 1;
                bytes += std::mem::size_of::<(u64, std::sync::Arc<crate::gate::CodeDigest>)>();
                if std::sync::Arc::strong_count(d) == 1 { bytes += d.heap_bytes(); }
            }
            keep
        });
        self.digest_origin.retain(|at, _| {
            let keep = active_starts.contains(at);
            if !keep {
                n += 1;
                bytes += std::mem::size_of::<(u64, crate::gate::DigestOrigin)>();
            }
            keep
        });
        let _k = crate::zone_alloc::kept();
        if self.digests.capacity() > 2 * self.digests.len() + 1024 { self.digests.shrink_to_fit(); }
        if self.digest_origin.capacity() > 2 * self.digest_origin.len() + 1024 { self.digest_origin.shrink_to_fit(); }
        (n, bytes)
    }

    /// (code starts with digests, with install paths): the settle sweep's measure of what
    /// `retire_superseded` could let go.
    pub(crate) fn digest_counts(&self) -> (usize, usize) {
        (self.digests.len(), self.digest_origin.len())
    }

    /// The code starts whose digests still hold one as taken at lowering (gate::Dg::Taken): the
    /// work of `gate::compact_taken_digests`.
    pub(crate) fn taken_digest_starts(&self) -> Vec<u64> {
        self.digests.iter().filter(|(_, d)| d.holds_taken()).map(|(&at, _)| at).collect()
    }

    /// The body at `start` keeps `d` in place of its digests (their resolved form); a body whose
    /// digests went meanwhile takes none.
    pub(crate) fn replace_digest(&mut self, start: u64, d: std::sync::Arc<crate::gate::CodeDigest>) {
        if let Some(e) = self.digests.get_mut(&start) {
            *e = d;
        }
    }

    /// The body at `start` holds digests `d` whether or not this run keeps them (gate::keeping).
    #[cfg(test)]
    pub(crate) fn set_digest(&mut self, start: u64, d: std::sync::Arc<crate::gate::CodeDigest>, origin: crate::gate::DigestOrigin) {
        self.digests.insert(start, d);
        self.digest_origin.insert(start, origin);
    }

    /// memory report (RELAX_MEM_REPORT): the side tables by code start
    pub(crate) fn mem_lines(&self) -> Vec<(String, u64)> {
        use std::mem::size_of;
        fn table<V>(m: &crate::fxhash::HashMap<u64, V>) -> usize { m.capacity() * (size_of::<(u64, V)>() + 1) }
        let inlined = self.inlined_spans.capacity() * size_of::<Span>() + self.inlined_pool.capacity() * 4
            + table(&self.inlined_unindexed) + self.inlined_unindexed.values().map(|v| v.len() * 4).sum::<usize>();
        let digests = table(&self.digests) + self.digests.values().map(|d| size_of::<crate::gate::CodeDigest>() + 16 + d.heap_bytes()).sum::<usize>();
        let taken = self.digests.values().filter(|d| d.holds_taken()).count();
        let refs = self.refs_meta.capacity() * size_of::<RefsMeta>() + self.refs_pool.capacity() * 4
            + table(&self.refs_unindexed) + self.refs_unindexed.values().map(|r| r.ids.len() * 4).sum::<usize>();
        let unwind = table(&self.unwind) + self.unwind.values().map(|i| i.saved.len() * 4 + (i.pads.len() + i.staged.len()) * 8).sum::<usize>();
        vec![
            (format!("code tables: inlined slots by code start ({})", self.inlined_spans.iter().filter(|s| s.is_present()).count() + self.inlined_unindexed.len()), inlined as u64),
            (format!("code tables: digests ({}; {} still as taken at lowering)", self.digests.len(), taken), digests as u64),
            (format!("code tables: digest install paths ({})", self.digest_origin.len()), table(&self.digest_origin) as u64),
            (format!("code tables: references ({})", self.refs_meta.iter().filter(|m| m.is_present()).count() + self.refs_unindexed.len()), refs as u64),
            (format!("code tables: unwind info ({})", self.unwind.len()), unwind as u64),
        ]
    }

    /// The slots whose callable address any code body installed so far takes (CodeRefs::taken).
    pub(crate) fn taken_slots(&self) -> Vec<u32> {
        let indexed = self.refs_meta.iter().filter(|m| m.is_present()).map(|m| m.view(&self.refs_pool));
        let mut v: Vec<u32> = indexed.chain(self.refs_unindexed.values().map(CodeRefs::as_ref))
            .flat_map(|r| r.taken().iter().copied()).collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// What the code body at `start` references (None: no body installed there).
    pub(crate) fn refs_at(&self, start: u64) -> Option<CodeRefsRef<'_>> {
        if let Some(m) = self.index_of(start).map(|k| self.refs_meta[k]).filter(|m| m.is_present()) {
            return Some(m.view(&self.refs_pool));
        }
        self.refs_unindexed.get(&start).map(CodeRefs::as_ref)
    }

    pub(super) fn note_refs(&mut self, start: u64, refs: CodeRefs) {
        let _k = crate::zone_alloc::kept();
        if let Some(k) = self.index_of(start) {
            self.set_refs(k, start, refs);
        } else {
            self.refs_unindexed.insert(start, refs);
        }
    }

    fn set_refs(&mut self, k: usize, start: u64, refs: CodeRefs) {
        self.refs_meta[k] = match Span::append(&mut self.refs_pool, &refs.ids) {
            Some(span) => {
                self.refs_unindexed.remove(&start);
                RefsMeta { off: span.off, len: span.len, ends: refs.ends }
            }
            None => { self.refs_unindexed.insert(start, refs); RefsMeta::ABSENT }
        };
    }

    /// The starts of every slot's code bodies in the index, in one pass (for a walk that visits
    /// many slots: `bodies_of` scans the whole index per slot).
    pub(crate) fn starts_by_slot(&self) -> crate::fxhash::HashMap<u32, Vec<u64>> {
        let mut m: crate::fxhash::HashMap<u32, Vec<u64>> = Default::default();
        for e in &self.index {
            m.entry(e.2).or_default().push(e.0);
        }
        m
    }

    /// Every code body of slot `id` in the index: (start, len, kind), in address order.
    pub fn bodies_of(&self, id: u32) -> Vec<(u64, u32, CodeKind)> {
        self.index.iter().zip(&self.kinds).filter(|(e, _)| e.2 == id).map(|(e, k)| (e.0, e.1, CodeKind::unpack(*k))).collect()
    }

    #[cfg(test)]
    pub(super) fn add_image_trailers(&mut self, at: u64, len: u32, trailer: &'static [u8], pc_map: &PcMap) {
        let _k = crate::zone_alloc::kept();
        self.add_image_trailers_in_kept(at, len, trailer, pc_map, &mut std::ptr::null());
    }

    fn add_image_trailers_in_kept(&mut self, at: u64, len: u32, trailer: &'static [u8], pc_map: &PcMap, last_keep: &mut *const PcFiles) {
        if let Some((host, part)) = relax_backend::rir::split_unwind_region(trailer, len) {
            self.add_image_unwind_in_kept(at, host);
            if let Some((off, p)) = part {
                self.add_image_unwind_in_kept(at + off as u64, p);
                self.note_part_in_kept(at, off);
            }
            self.keep_mapping(pc_map, last_keep);
        }
    }

    fn keep_mapping(&mut self, map: &PcMap, last: &mut *const PcFiles) {
        if let Some(keep) = map.files() {
            let ptr = std::sync::Arc::as_ptr(keep);
            if ptr != *last {
                if !self.image_keeps.iter().any(|old| std::sync::Arc::ptr_eq(old, keep)) {
                    self.image_keeps.push(keep.clone());
                }
                *last = ptr;
            }
        }
    }

    fn add_snapshot_trailer(&mut self, at: u64, bytes: &'static [u8], checksum: Option<u32>) {
        self.add_image_unwind_in_kept(at, bytes);
        if let Some(crc) = checksum {
            self.image_unwind_crc.insert(at, (crc, AtomicU8::new(0)));
        }
    }

    pub(crate) fn attach_snapshot_deps(&mut self, start: u64, refs: RefList, inlined: Option<&[u32]>) {
        self.note_refs(start, CodeRefs::new(refs));
        if let Some(ids) = inlined { self.note_inlined(start, ids); }
    }

    fn add_image_unwind_in_kept(&mut self, at: u64, trailer: &'static [u8]) {
        let e = (at, trailer.as_ptr() as u64, trailer.len() as u32);
        if self.image_unwind.last().map_or(true, |l| l.0 < at) {
            self.image_unwind.push(e);
        } else {
            let k = self.image_unwind.partition_point(|x| x.0 < at);
            self.image_unwind.insert(k, e);
        }
    }

    /// The code body holding `pc`: (start, len, slot).
    pub fn entry_at(&self, pc: u64) -> Option<(u64, u32, u32)> {
        let k = self.index.partition_point(|x| x.0 <= pc);
        let e = *self.index.get(k.checked_sub(1)?)?;
        (pc < e.0 + e.1 as u64).then_some(e)
    }

    pub fn slot_at(&self, pc: u64) -> Option<u32> {
        self.entry_at(pc).map(|e| e.2)
    }

    /// The bounds [lo, hi) of the function or glue holding `pc` (a joined body's part on its own).
    pub(crate) fn code_bounds(&self, pc: u64) -> Option<(u64, u64)> {
        if let Some((start, len, _)) = self.entry_at(pc) {
            let (lo, end) = (self.function_base(start, pc), start + len as u64);
            let part = self.parts.binary_search_by_key(&start, |p| p.0).ok().map(|k| start + self.parts[k].1 as u64);
            return Some((lo, if lo == start { part.unwrap_or(end) } else { end }));
        }
        let k = self.glue.partition_point(|g| g.0 <= pc);
        self.glue.get(k.wrapping_sub(1)).filter(|g| pc < g.0 + g.1 as u64).map(|g| (g.0, g.0 + g.1 as u64))
    }

    /// Frame size and name of the runtime entry or trampoline holding `pc`.
    pub(crate) fn glue_at(&self, pc: u64) -> Option<(u32, &'static str)> {
        let k = self.glue.partition_point(|g| g.0 <= pc);
        self.glue.get(k.wrapping_sub(1)).filter(|g| pc < g.0 + g.1 as u64).map(|g| (g.2, g.3))
    }

    /// The frame pointer of the JIT frame whose call returns to `ret`, from the stack pointer
    /// it will have there (`sp`: the walk of a thread blocked in a syscall knows its sp and pc
    /// only): the function's frame size and the call's staged arguments, or the glue's frame.
    pub fn frame_pointer_at(&self, ret: u64, sp: u64) -> Result<u64, &'static str> {
        let pc = ret.wrapping_sub(1);
        if let Some((start, _, _)) = self.entry_at(pc) {
            let base = self.function_base(start, pc);
            let off = (ret - base) as u32;
            let info = match self.unwind.get(&base) {
                Some(i) => i.fp_from_sp(off, sp),
                None => self.image_unwind_at(base).ok_or("its code has no unwind info")?.fp_from_sp(off, sp),
            };
            return Ok(info);
        }
        self.glue_at(pc).map(|(frame, _)| sp + frame as u64).ok_or("its code has no frame size (glue without a frame record)")
    }

    pub(super) fn saved_regs_at(&self, pc: u64) -> Option<(u64, Vec<u32>)> {
        let (start, _, _) = self.entry_at(pc)?;
        let base = self.function_base(start, pc);
        match self.unwind.get(&base) {
            Some(i) => Some((base, i.saved.to_vec())),
            None => self.image_unwind_at(base).map(|i| (base, i.saved.into_vec())),
        }
    }

    /// The unwind info of the startup image code at `start` (its trailer, parsed now).
    pub(super) fn image_unwind_at(&self, start: u64) -> Option<relax_backend::rir::UnwindInfo> {
        let k = self.image_unwind.partition_point(|x| x.0 < start);
        let &(at, t, n) = self.image_unwind.get(k)?;
        if at != start {
            return None;
        }
        if let Some((crc, state)) = self.image_unwind_crc.get(&at) {
            let bytes = unsafe { std::slice::from_raw_parts(t as *const u8, n as usize) };
            if !valid_snapshot_crc(bytes, *crc, state) { return None; }
        }
        unsafe { relax_backend::rir::read_unwind_info(t, n as u64) }
    }
}

/// Lowering runs on `&Unit` (phase B2): every Unit state it changes is behind interior
/// mutability, so the unit is Sync.
#[allow(dead_code)]
pub(super) fn _assert_unit_sync() {
    fn s<T: Sync>() {}
    s::<Unit>();
}

pub(super) unsafe fn write_bytes(addr: u64, b: &[u8]) {
    std::ptr::copy_nonoverlapping(b.as_ptr(), addr as *mut u8, b.len());
}

impl Unit {
    /// Whether `code` would link anywhere in the code area (O3 checks before installing).
    pub fn link_check(&self, code: &[u8], relocs: &[relax_backend::rir::RelocAt]) -> bool {
        let mut c = code.to_vec();
        let lo = self.code_next.load(Ordering::Relaxed);
        // a branch out of reach gets a veneer next to the code when it is placed
        let near = |_: relax_backend::rir::RelocKind, _: u64, pc: u64| Some(pc);
        relax_backend::rir::link_with(&mut c, lo, relocs, &|r| self.env.reloc_value(r), &near).is_ok() && relax_backend::rir::link_with(&mut c, self.exec_base + self.exec_size - 16, relocs, &|r| self.env.reloc_value(r), &near).is_ok()
    }

    /// Links `code` to run at `at`, branches out of reach through veneers (`veneer`).
    pub(crate) fn link_code(&self, code: &mut [u8], at: u64, relocs: &[relax_backend::rir::RelocAt]) -> Result<(), String> {
        relax_backend::rir::link_with(code, at, relocs, &|r| self.env.reloc_value(r), &|k, t, pc| self.veneer(k, t, pc))
    }

    /// Code in reach of the branch at `pc` that jumps to `target` (a host function, a runtime
    /// entry, a thunk past an arm64 `bl`'s 128 MB): the last veneer placed for `target` while it is
    /// in reach, else a new one from the code area, which is next to the code being linked.
    pub(crate) fn veneer(&self, kind: relax_backend::rir::RelocKind, target: u64, pc: u64) -> Option<u64> {
        let mut m = self.veneers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&v) = m.get(&target) {
            if relax_backend::rir::branch_reaches(kind, pc, v) {
                return Some(v);
            }
        }
        let v = self.emit_code(&x64::veneer(target), "relax::veneer");
        crate::zone_alloc::kept_with(|| m.insert(target, v));
        Some(v)
    }

    /// Installs an index entry through the production table writer for the contention test.
    #[cfg(test)]
    pub(crate) fn index_code(&mut self, at: u64, len: u32, id: u32, unwind: Option<UnwindInfo>, part: Option<(u32, UnwindInfo)>) {
        let kind = code_as_now().unwrap_or_else(|| self.default_code_kind(id));
        let twin = matches!(self.fns[id as usize].key, FnKey::Sandbox(_));
        {
            let mut tables = self.code.write().unwrap_or_else(|e| e.into_inner());
            tables.install_body(at, len, id, unwind, part, kind, twin, None, None, None);
        }
        self.notify_code_indexed(id, len, kind);
    }

    /// Notifies the flight recorder and any viewing profiler after releasing the code tables.
    pub(super) fn notify_code_indexed(&self, id: u32, len: u32, kind: CodeKind) {
        crate::inspect::flightrec::jit_install(id, len, kind.tier, kind.origin);
        if crate::inspect::pstream::viewing() {
            let src = crate::inspect::codever::fn_lines(self, id).and_then(|(f, lo, _)| self.prog.file_paths.get(f as usize).map(|p| format!("{}:{}", p, lo))).unwrap_or_default();
            crate::inspect::pstream::jit_install(&self.fns[id as usize].name, src, id, len, kind.tier, kind.origin);
        }
    }

    /// The kind of new code for slot `id` when its install path did not say (`code_as`): what
    /// the slot's state tells (its O3 mark, its RIR's tier).
    pub(super) fn default_code_kind(&self, id: u32) -> CodeKind {
        // (not the O3 mark: it stays set over later installs; O3 installs say what they are)
        let f = &self.fns[id as usize];
        let t = if f.rir.as_ref().is_some_and(|r| r.baseline) { tier::BASELINE } else { tier::O1 };
        CodeKind::new(t, origin::FRESH)
    }

    /// Code at a fresh address with its relocated fields linked for that address.
    /// no-codegen mode: the address a slot takes for `code` (which must be a plain jump with no
    /// code fixups: an interpreter entry or a foreign function); other machine code is an error.
    pub(super) fn no_codegen_target(&self, code: &[u8], relocs: &[relax_backend::rir::RelocAt], what: &str) -> Result<u64, String> {
        if relax_codegen::interp::blob::is_blob(code) {
            let mut c = code.to_vec();
            relax_backend::rir::link(&mut c, 0, relocs, &|r| self.env.reloc_value(r))?;
            return relax_codegen::interp::install_linked(&c, self.env.tls_slow, self.env.resume, self.slots.table_stride() - 8);
        }
        match relax_codegen::interp::redirect_target(code) {
            Some(t) if relocs.iter().all(|r| r.kind == relax_backend::rir::RelocKind::Note) => Ok(t),
            _ => Err(format!("relax run: no-codegen mode: `{}` would need machine code ({} bytes)", what, code.len())),
        }
    }

    /// Code for an address that is not a slot (error stubs): written to code memory, or in
    /// no-codegen mode the target of its jump.
    pub(super) fn emit_or_redirect(&self, code: &[u8], relocs: &[relax_backend::rir::RelocAt], what: &str) -> Result<u64, String> {
        if self.prog.session.options.no_codegen || relax_codegen::interp::blob::is_blob(code) {
            self.no_codegen_target(code, relocs, what)
        } else {
            self.emit_linked(code, relocs)
        }
    }

    pub(crate) fn emit_linked(&self, code: &[u8], relocs: &[relax_backend::rir::RelocAt]) -> Result<u64, String> {
        let at = self.code_bump(WIN_CODE, code.len() as u64, code_start_align());
        let mut c = code.to_vec();
        self.link_code(&mut c, at, relocs)?;
        unsafe { os::mem::write_code(at, &c) };
        crate::coverage::installed(self, at, relocs);
        Ok(at)
    }

    /// O3 code (GAPX6, x64 front-end stalls): fresh O3 installs bump in their own chunks of the
    /// code area (HOT_CHUNK each, taken from the shared bump), so the hot code lies together, not
    /// between lazy first compiles, glue, count stubs and lower tiers. RELAX_OPT=-hotcode:
    /// shared bump.
    pub(crate) fn emit_hot(&self, code: &[u8], relocs: &[relax_backend::rir::RelocAt]) -> Result<u64, String> {
        if relax_backend::stats::opt_env_off("-hotcode") {
            return self.emit_linked(code, relocs);
        }
        let need = (code.len() as u64 + 15) & !15;
        let align = hot_align();
        let at = {
            let mut h = self.hot_code.lock().unwrap_or_else(|e| e.into_inner());
            let mut at = (h.0 + align - 1) & !(align - 1);
            if at + need > h.1 {
                let size = need.max(HOT_CHUNK);
                let c = self.code_bump(WIN_HOT, size, align.max(64));
                *h = (c, c + size);
                at = c;
            }
            HOT_PAD.fetch_add(at - h.0, Ordering::Relaxed);
            h.0 = at + need;
            at
        };
        let mut c = code.to_vec();
        self.link_code(&mut c, at, relocs)?;
        unsafe { os::mem::write_code(at, &c) };
        crate::coverage::installed(self, at, relocs);
        Ok(at)
    }

    /// `emit_linked` into group `g`'s own pages (invalid.rs), or bump-shared code for None.
    pub(crate) fn emit_grouped(&self, g: Option<crate::invalid::Group>, code: &[u8], relocs: &[relax_backend::rir::RelocAt]) -> Result<u64, String> {
        let Some(g) = g else { return self.emit_linked(code, relocs) };
        // a chunk is page-aligned and page-sized: no other code shares its pages
        let at = crate::invalid::alloc(self, g, code.len() as u64, code_start_align(), |size, page| self.code_bump(WIN_GROUPS, size, page))?;
        let mut c = code.to_vec();
        self.link_code(&mut c, at, relocs)?;
        unsafe { os::mem::write_code(at, &c) };
        crate::coverage::installed(self, at, relocs);
        Ok(at)
    }

    /// Slot `id` has code: the first time is kept (first_code_ns); later code keeps it.
    pub(super) fn note_first_code(&self, id: u32) {
        let first = &self.fns[id as usize].first_code_ns;
        if first.load(Ordering::Acquire) == 0 {
            self.note_first_code_at(id, Self::first_code_timestamp());
        }
    }

    pub(crate) fn first_code_timestamp() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos().min(u64::MAX as u128) as u64).max(1)
    }

    pub(super) fn note_first_code_at(&self, id: u32, now_unix_ns: u64) {
        let _ = self.fns[id as usize].first_code_ns.compare_exchange(0, now_unix_ns, Ordering::AcqRel, Ordering::Acquire);
    }

    /// `note_first_code_at` for the startup image's install: the owner publishes the batch
    /// before the program starts, so no other thread stamps these slots meanwhile.
    #[inline]
    pub(super) fn note_first_code_prelink(&self, id: u32, now_unix_ns: u64) {
        let a = &self.fns[id as usize].first_code_ns;
        if a.load(Ordering::Relaxed) == 0 {
            a.store(now_unix_ns, Ordering::Relaxed);
        }
    }

    /// Slot `id`'s code is in invalidated memory (invalid.rs): it goes back to its lazy stub and
    /// builds again from the source it runs now (a rollback restoring a version a layout patch
    /// invalidated, a lazily built twin of a rolled-back generation).
    /// SPEC-V: slot `id`, a body with no code of its own whose unverified-mode twin has code,
    /// runs the twin's code (its slot word holds it) until its own build is installed; that build
    /// is queued in the background (borrow_build_enqueue). The twin is the same body built for
    /// unverified callers (no noalias, aliasing-prone calls to twins): sound for every caller. So
    /// a verified rebuild of a caller that ran calling the twin (sweep_verdicts) never sends the
    /// hot path to lazy first compiles of the base slots under it on the program's threads (a
    /// large app's 70-560 ms frames: ~550 lazy installs in one frame). Returns the code the slot
    /// runs now. Owner thread.
    pub(crate) fn borrow_twin(&mut self, id: u32) -> Option<u64> {
        let f = &self.fns[id as usize];
        if f.compiled || f.build_err.is_some() || !f.twin_ran.load(Ordering::Relaxed) || !matches!(f.key, FnKey::Inst(..) | FnKey::Closure(..)) {
            return None;
        }
        if f.borrowed {
            return Some(SlotWord::of(&self.slots, id).load(Ordering::SeqCst));
        }
        let t = self.plain_twin_of(id)?;
        let tw = &self.fns[t as usize];
        if !tw.compiled || tw.build_err.is_some() || crate::stale::lookup(tw.code).is_some() {
            return None;
        }
        // A borrowed body must still enter its twin's mark and inline tree.
        let at = if crate::harness::live::enabled() && !self.aux { self.slots.thunk(t) } else { tw.code };
        self.fns[id as usize].borrowed = true;
        self.note_first_code(id);
        SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst);
        self.propagate_aliases(id, at);
        let n = SPECV_BORROWS.fetch_add(1, Ordering::Relaxed);
        if n < 4096 && crate::inspect::flightrec::on() {
            crate::inspect::flightrec::event("specv.borrow", &format!("#{} {} runs its twin's code until its own build", id, short_name(&self.fns[id as usize].name)), id as u64, at);
        }
        if specv_trace() {
            eprintln!("specv @{:.3} #{} {} borrows its twin's code (#{})", wall_ns() as f64 / 1e9, id, short_name(&self.fns[id as usize].name), t);
        }
        unsafe { borrow_build_enqueue(self as *mut Unit, id) };
        Some(at)
    }

    pub(super) fn twin_linked_from_cache(&self, id: u32) -> bool {
        self.plain_twin_of(id).is_some_and(|t| self.cache.as_ref().is_some_and(|cache| cache.is_linked(t)))
    }

    /// SPEC-V: the uncompiled callees `callees` of code just installed borrow their twins' code
    /// (borrow_twin): the code's first calls run code, not lazy compiles. Owner thread.
    pub(crate) fn borrow_callees(&mut self, callees: impl Iterator<Item = u32>) {
        for c in callees {
            if (c as usize) < self.fns.len() && !self.fns[c as usize].compiled && self.fns[c as usize].twin_ran.load(Ordering::Relaxed)
                && !self.twin_linked_from_cache(c) {
                self.borrow_twin(c);
            }
        }
    }

    /// SPEC-V: twin `t`'s code changed (installed, invalidated, rolled back): a base slot borrowing
    /// it runs the twin's current code, or its own lazy stub when the twin has none. Owner thread.
    pub(super) fn follow_twin(&mut self, t: u32) {
        let FnKey::Plain(b) = self.fns[t as usize].key else { return };
        if (b as usize) >= self.fns.len() {
            return;
        }
        let tw = &self.fns[t as usize];
        let live = tw.compiled && tw.build_err.is_none() && code_as_now().is_none_or(|k| k.tier != tier::STUB) && crate::stale::lookup(tw.code).is_none();
        if live && !self.fns[b as usize].twin_ran.swap(true, Ordering::Relaxed) {
            TWINS_RAN.fetch_add(1, Ordering::Relaxed);
        }
        let bf = &self.fns[b as usize];
        if !bf.borrowed || bf.compiled {
            return;
        }
        let at = if live {
            if crate::harness::live::enabled() && !self.aux { self.slots.thunk(t) } else { tw.code }
        } else { self.slots.stub(b) };
        self.fns[b as usize].borrowed = live;
        if live { self.note_first_code(b); }
        SlotWord::of(&self.slots, b).store(at, Ordering::SeqCst);
        self.propagate_aliases(b, at);
    }

    pub(crate) fn stub_if_invalidated(&mut self, id: u32) {
        let f = &self.fns[id as usize];
        if !f.compiled || f.code_len == 0 || crate::stale::lookup(f.code).is_none() {
            return;
        }
        let stub = self.slots.stub(id);
        let f = &mut self.fns[id as usize];
        let old_map = std::mem::take(&mut f.pc_map);
        crate::zone_alloc::slots_with(|| f.history.get_or_insert_with(Default::default).retired.push((f.code, f.code_len, old_map, f.patch_gen)));
        f.code = stub;
        f.code_len = 0;
        f.compiled = false;
        f.rir = None;
        f.o3.store(false, Ordering::Relaxed);
        f.o3_baseline.store(false, Ordering::Relaxed);
        f.version += 1;
        SlotWord::of(&self.slots, id).store(stub, Ordering::SeqCst);
        self.detach_all_aliases_of(id);
        if matches!(self.fns[id as usize].key, FnKey::Plain(_)) {
            self.follow_twin(id);
        }
    }

    /// A fixture changed allocator routing. Re-lower the heap entries and any callers
    /// that inlined their old bodies before running the fixture again.
    #[cfg(test)]
    pub(crate) fn reset_allocator_shims(&mut self) {
        let mut work = std::collections::VecDeque::new();
        let mut seed = |name, args| {
            if let Some(def) = self.core_path(&["heap", name]) {
                if let Some(id) = self.fn_map.get(&FnKey::Inst(def, args)) {
                    work.push_back(id);
                }
            }
        };
        for name in ["alloc", "alloc_zeroed", "dealloc", "realloc"] {
            seed(name, Vec::new());
        }
        if let Some((_, alloc_ty)) = self.global_allocator() {
            for name in ["__rg_checked_alloc", "__rg_checked_alloc_zeroed", "__rg_checked_dealloc", "__rg_checked_realloc",
                         "__rg_alloc", "__rg_alloc_zeroed", "__rg_dealloc", "__rg_realloc"] {
                seed(name, vec![alloc_ty]);
            }
        }

        let mut seen = crate::fxhash::HashSet::default();
        while let Some(id) = work.pop_front() {
            if !seen.insert(id) { continue; }
            let f = &mut self.fns[id as usize];
            work.extend(f.history().inlined_into.iter().copied());
            if !f.compiled && f.rir.is_none() { continue; }
            if f.compiled && f.code_len != 0 {
                let old_map = std::mem::take(&mut f.pc_map);
                crate::zone_alloc::slots_with(|| f.history.get_or_insert_with(Default::default).retired.push((f.code, f.code_len, old_map, f.patch_gen)));
            }
            let stub = self.slots.stub(id);
            f.code = stub;
            f.code_len = 0;
            f.compiled = false;
            f.rir = None;
            f.normal_rir = None;
            f.lowering = None;
            f.o3.store(false, Ordering::Relaxed);
            f.o3_baseline.store(false, Ordering::Relaxed);
            f.version += 1;
            SlotWord::of(&self.slots, id).store(stub, Ordering::SeqCst);
            if matches!(f.key, FnKey::Plain(_)) {
                self.follow_twin(id);
            }
            self.detach_all_aliases_of(id);
        }
    }

    /// `size` bytes of the code window at `align`, counted as what they are for (`kind`, WIN_NAMES).
    pub(super) fn code_bump(&self, kind: usize, size: u64, align: u64) -> u64 {
        let at = bump(&self.code_next, size, align, self.code_end, "out of code memory");
        self.window_use[kind].fetch_add(size, Ordering::Relaxed);
        at
    }

    /// A block of `len` bytes of code memory, aligned for O3 code (hot_align), not written (the
    /// startup image: cache.rs prelink links its code for this address and writes it whole).
    pub(crate) fn code_block(&self, len: u64) -> u64 {
        let at = self.code_bump(WIN_GLUE, len, hot_align());
        // filled whole right away (the startup image's code)
        os::mem::prefault(at, len as usize);
        at
    }

    /// `len` bytes of code memory (global_asm.rs places a block whose fields need its address
    /// before it is written: write_reserved_code).
    pub(crate) fn reserve_asm_code(&self, len: u64, align: u64) -> u64 {
        self.code_bump(WIN_GLUE, len.max(1), align.max(16))
    }

    pub(crate) fn write_reserved_code(&self, at: u64, b: &[u8]) {
        unsafe { os::mem::write_code(at, b) };
    }

    /// Glue code (`what` names it in the perf map: veneers, trampolines, entries, stubs).
    pub(super) fn emit_code(&self, b: &[u8], what: &str) -> u64 {
        let at = self.code_bump(WIN_GLUE, b.len() as u64, 16);
        unsafe { os::mem::write_code(at, b) };
        if perf_map_on() {
            perf_map(at, b.len(), what);
        }
        at
    }

    /// Glue that calls out with a frame record `frame` bytes above its sp at the call: emitted
    /// and registered for walks from sp alone (CodeTables::frame_pointer_at).
    pub(super) fn emit_glue(&self, b: &[u8], what: &'static str, frame: u32) -> u64 {
        let at = self.emit_code(b, what);
        let mut t = self.code.write().unwrap_or_else(|e| e.into_inner());
        let _k = crate::zone_alloc::kept();
        let e = (at, b.len() as u32, frame, what);
        let k = t.glue.partition_point(|g| g.0 < at);
        t.glue.insert(k, e);
        at
    }

    /// Copies bytes into the data area; returns their address. `kind` says what the bytes
    /// hold (syms.rs: whether constant loads from them may fold, and to what).
    pub fn data(&self, b: &[u8], align: u64, kind: crate::syms::DataKind) -> u64 {
        // one byte more than the object: no object ends where the next begins, so a pointer one
        // past an object's end is never the next object's start (syms.rs provenance)
        let at = bump(&self.data_next, b.len() as u64 + 1, align, self.data_end, "out of data memory");
        unsafe { write_bytes(at, b) };
        self.syms.add_data(at, b.len() as u64, align.max(1), kind, false);
        at
    }

    /// `size` bytes of data memory aligned to `align`, for objects the caller places and
    /// registers itself (the startup image's data, cache/image.rs place_data).
    pub(crate) fn data_block(&self, size: u64, align: u64) -> u64 {
        let at = bump(&self.data_next, size, align, self.data_end, "out of data memory");
        os::mem::prefault(at, size as usize);
        at
    }

    /// A writable data object (a value promoted inside a static's initializer): its address;
    /// registered so pointers to it in constant data have a symbol (it never folds).
    pub fn rw_data_obj(&self, size: u64, align: u64, kind: crate::syms::DataKind) -> u64 {
        let at = bump(&self.rw_next, size + 1, align, self.rw_end, "out of static memory");
        self.syms.add_data(at, size, align.max(1), kind, true);
        at
    }

    /// The symbol of the data object at `addr` (an address `data` / `lit_data` returned).
    pub fn data_sym(&self, addr: u64) -> relax_backend::rir::Sym {
        match self.syms.data_at(addr).or_else(|| self.syms.rw_syms.lock().unwrap_or_else(|e| e.into_inner()).get(&addr).copied()) {
            Some(s) => s,
            None => panic!("relax: {:#x} is not the start of a data object (unsymbolised address)", addr),
        }
    }

    /// A string literal's bytes as a symbol.
    pub fn lit_sym(&self, b: &[u8]) -> relax_backend::rir::Sym {
        let a = self.lit_data(b);
        self.data_sym(a)
    }

    /// A panic site as a symbol (its value is the site's index).
    pub fn site_sym(&self, file: u32, pos: u32, msg: &str) -> relax_backend::rir::Sym {
        let i = self.site(file, pos, msg);
        self.syms.intern(crate::syms::SymKind::Site(i as u32), i)
    }

    /// A shared provided static is already initialized by the loader.
    pub(crate) fn static_is_shared(&mut self, d: DefId) -> bool {
        if self.provided.iter().any(|(k, _)| *k == self.prog.def(d).krate) {
            if let Some(t) = self.tcx.const_ty(&self.prog, d) {
                return matches!(crate::provided::static_use(self, d, t), crate::provided::StaticUse::Shared(_));
            }
        }
        false
    }

    /// A static's memory as a symbol.
    pub fn static_sym(&mut self, d: DefId) -> relax_backend::rir::Sym {
        if self.provided.iter().any(|(k, _)| *k == self.prog.def(d).krate) {
            if let Some(t) = self.tcx.const_ty(&self.prog, d) {
                match crate::provided::static_use(self, d, t) {
                    crate::provided::StaticUse::Shared(addr) => return self.shared_static_sym(d, addr),
                    crate::provided::StaticUse::Refused(msg) => {
                        self.static_error(d, msg);
                        return self.syms.intern(crate::syms::SymKind::Static(d), 0);
                    }
                    _ => {}
                }
            }
        }
        let a = self.static_addr(d);
        self.syms.intern(crate::syms::SymKind::Static(d), a)
    }

    /// A shared static's loader address, named identically by lowering and constant evaluation.
    pub fn shared_static_sym(&self, d: DefId, addr: usize) -> relax_backend::rir::Sym {
        let key = crate::provided::norm(&self.prog.def_path(d));
        self.syms.intern(crate::syms::SymKind::Provided(format!("static:{key}")), addr as u64)
    }

    /// The static containing `addr` (pointers to statics stored in constants), with the
    /// offset into it. Statics' storage has no gap between them (unlike data objects), so one
    /// past a static's end may be the next block's start (another static, a writable block a
    /// fn's code owns): such a pointer is not attributed.
    pub fn static_sym_at(&self, addr: u64) -> Option<relax_backend::rir::Sym> {
        // Even a zero-sized static reserves a byte in the writable region. Addresses outside
        // the allocated range skip the span lock.
        if !self.in_rw(addr, 1) {
            return None;
        }
        let (start, d, _) = self.syms.static_span_containing(addr)?;
        let mut s = self.syms.intern(crate::syms::SymKind::Static(d), start);
        s.off = (addr - start) as i64;
        Some(s)
    }

    /// A target-only symbolic foreign reference in AOT kernel mode (never calls host dlsym).
    pub(crate) fn aot_foreign_sym(&self, d: DefId) -> relax_backend::rir::Sym {
        let name = crate::global_asm::foreign_link_name(&self.prog, d);
        self.syms.intern(crate::syms::SymKind::Foreign(name), 0)
    }

    /// Unique sentinel address representing a foreign symbol inside AOT CTFE data values.
    pub(crate) fn aot_foreign_addr(&self, d: DefId) -> u64 {
        let name = crate::global_asm::foreign_link_name(&self.prog, d);
        let sym = self.syms.intern(crate::syms::SymKind::Foreign(name.clone()), 0);
        let addr = 0xEE00_0000_0000_0000u64 | u64::from(sym.id);
        self.aot_foreign_addrs.lock().unwrap_or_else(|e| e.into_inner()).insert(addr, name);
        addr
    }

    /// Resolves a sentinel address emitted by `aot_foreign_addr` back to its `SymKind::Foreign`.
    pub(crate) fn aot_foreign_sym_at(&self, addr: u64) -> Option<relax_backend::rir::Sym> {
        if (addr & 0xFF00_0000_0000_0000) != 0xEE00_0000_0000_0000 {
            return None;
        }
        let name = self.aot_foreign_addrs.lock().unwrap_or_else(|e| e.into_inner()).get(&addr)?.clone();
        Some(self.syms.intern(crate::syms::SymKind::Foreign(name), 0))
    }

    /// True if `addr` falls within any host-side memory owned by this unit (so an unresolved
    /// pointer there in AOT data capture is a missing relocation, not a literal target address).
    pub(crate) fn is_host_unit_addr(&self, addr: u64) -> bool {
        (addr >= self.ro_base && addr < self.data_end)
            || self.in_rw(addr, 1)
            || (self.exec_size != 0 && addr >= self.exec_base && addr < self.exec_base + self.exec_size)
            || (addr & 0xFF00_0000_0000_0000) == 0xEE00_0000_0000_0000
    }

    /// A C symbol (function or foreign static) as a symbol; a fn this host lacks is its
    /// panicking stand-in.
    pub fn foreign_sym(&self, d: DefId) -> Option<relax_backend::rir::Sym> {
        if self.aot_target {
            return Some(self.aot_foreign_sym(d));
        }
        let a = self.foreign_addr(d)?;
        let name = self.link_name(d);
        let missing = self.missing_stubs.lock().unwrap_or_else(|e| e.into_inner()).get(&name) == Some(&a);
        let k = if missing { crate::syms::SymKind::Missing(name) } else { crate::syms::SymKind::Foreign(name) };
        let s = self.syms.intern(k, a);
        crate::zone_alloc::kept_with(|| { self.syms.foreign_defs.lock().unwrap_or_else(|e| e.into_inner()).entry(s.id).or_insert(d); });
        if !missing {
            self.note_sincos(&self.link_name(d));
        }
        Some(s)
    }

    /// On a target whose libm has a combined `sincos` routine, registers it with the optimiser once
    /// the program names both `sinf` and `cosf` (or `sin` and `cos`): rustc's LLVM calls it for a
    /// sin and a cos of the same value in one block (passes::fuse_sincos). Darwin arm64:
    /// `__sincos_stret` / `__sincosf_stret` (two floats in d0/s0, d1/s1). x86-64 glibc: `sincos` /
    /// `sincosf` (results through pointers), called through `sincos_pair` / `sincosf_pair`, which
    /// return the two results in xmm0 and xmm1 as the combined call expects.
    pub(super) fn note_sincos(&self, name: &str) {
        if !SINCOS_TARGET {
            return;
        }
        let (sin, cos, both, wide) = match name {
            "sinf" | "cosf" => ("sinf", "cosf", if cfg!(target_vendor = "apple") { "__sincosf_stret" } else { "relax_sincosf_pair" }, false),
            "sin" | "cos" => ("sin", "cos", if cfg!(target_vendor = "apple") { "__sincos_stret" } else { "relax_sincos_pair" }, true),
            _ => return,
        };
        let (Some(sn), Some(cs)) = (self.syms.find_foreign(sin), self.syms.find_foreign(cos)) else { return };
        let Some(p) = sincos_addr(both) else { return };
        // a runtime symbol, named in the disk cache by its name (a foreign one is named by its
        // declaration, which this routine has none of: code calling it was never stored)
        relax_codegen::opt::set_sincos(wide, sn, cs, self.syms.intern(crate::syms::SymKind::Rt(both), p));
    }

    /// Whether `func` calls std's `sin` and `cos` methods (before inlining): such a function is
    /// optimised from its first compile, because only the optimiser pairs the calls like rustc's
    /// LLVM, and a baseline version would compute other bits than the optimised one.
    pub(super) fn pairs_sincos(&self, func: &relax_backend::rir::Func) -> bool {
        if !SINCOS_TARGET {
            return false;
        }
        let (mut sin, mut cos) = (false, false);
        for b in &func.blocks {
            for i in &b.insts {
                let relax_backend::rir::Inst::Call(relax_backend::rir::Callee::Fn(c), a, r) = i else { continue };
                if a.len() != 1 || r.len() != 1 {
                    continue;
                }
                let FnKey::Inst(d, _) = &self.fns[*c as usize].key else { continue };
                if self.prog.def(*d).krate != self.core_crate {
                    continue;
                }
                match self.prog.name(*d) {
                    "sin" => sin = true,
                    "cos" => cos = true,
                    _ => {}
                }
            }
        }
        sin && cos
    }

    /// The slot whose thunk is at `addr`.
    pub fn thunk_slot(&self, addr: u64) -> Option<u32> {
        let id = match self.slots.find(0, addr) {
            Some((id, 0)) => id,
            _ => return None,
        };
        if (id as usize) < self.fns.len() {
            // A thunk observed as a pointer (e.g. in constant data) escaped even
            // when no current RIR contains the FnAddr that originally made it.
            self.fns[id as usize].entry_ref.store(true, Ordering::Relaxed);
            Some(id)
        } else {
            None
        }
    }

    /// Constant-load folding for the optimiser (syms.rs ro_read).
    pub fn ro_reader(&self) -> Option<relax_backend::passes::RoReader> {
        Some(relax_backend::passes::RoReader::new(crate::syms::ro_read, self as *const Unit as usize))
    }

    /// The bytes of a string literal: one copy per content (rustc allocate_bytes_dedup for
    /// str, byte-string and C-string literals: `b"foo"` in two fns is one address).
    pub fn lit_data(&self, b: &[u8]) -> u64 {
        self.data_dedup(b, 1)
    }

    /// Read-only bytes at `align`, one copy per content and alignment (literals and promoted
    /// constants: rustc interns allocations by bytes + align). Keyed by both, so which copy a
    /// use gets never depends on what was compiled first (reusing a copy that happened to be
    /// aligned enough gave one constant two symbols in one build order and one in another).
    pub fn data_dedup(&self, b: &[u8], align: u64) -> u64 {
        let align = align.max(1);
        let mut m = self.lit_data.lock().unwrap_or_else(|e| e.into_inner());
        let key = (b.to_vec(), align);
        if let Some(&a) = m.get(&key) {
            return a;
        }
        let _k = crate::zone_alloc::kept();
        let key = key.clone();
        let a = self.data(b, align, crate::syms::DataKind::Bytes);
        m.insert(key, a);
        a
    }

    /// A fresh anonymous mutable block (promoted temporaries) as a symbol. `ty`: the value it
    /// holds, when lowering made it (a block linked from the disk cache is untyped): a constant
    /// value pointing into it can then store the block's bytes (syms.rs promoted_copy).
    pub fn rw_sym(&self, size: u64, align: u64, ty: Option<TyId>) -> relax_backend::rir::Sym {
        let a = self.rw_data(size, align);
        let _k = crate::zone_alloc::kept();
        let k = {
            let mut b = self.syms.rw_blocks.lock().unwrap_or_else(|e| e.into_inner());
            b.push((size, align));
            b.len() as u32 - 1
        };
        if let Some(t) = ty {
            self.syms.rw_starts.lock().unwrap_or_else(|e| e.into_inner()).insert(a, (size, t));
        }
        let s = self.syms.intern(crate::syms::SymKind::Rw(k), a);
        self.syms.rw_syms.lock().unwrap_or_else(|e| e.into_inner()).insert(a, s);
        s
    }

    /// Mutable data (statics).
    pub fn rw_data(&self, size: u64, align: u64) -> u64 {
        bump(&self.rw_next, size, align, self.rw_end, "out of static memory")
    }

    /// Whether `[a, a + len)` is allocated writable static memory (statics, the writable
    /// blocks code owns).
    pub fn in_rw(&self, a: u64, len: u64) -> bool {
        a >= self.rw_end - UNIT_RW_SIZE && a.checked_add(len).is_some_and(|e| e <= self.rw_next.load(Ordering::Acquire))
    }

    pub fn ro_range(&self) -> (u64, u64) {
        (self.ro_base, self.data_next.load(Ordering::Acquire))
    }

    /// The code window's use by kind (`window_use`): what is left over is alignment.
    pub(crate) fn window_line(&self) -> String {
        let mb = |b: u64| b as f64 / 1048576.0;
        let used = self.code_next.load(Ordering::Relaxed).saturating_sub(self.exec_base);
        let mut counted = 0;
        let mut by = Vec::new();
        for k in 0..WIN_NAMES.len() {
            let b = self.window_use[k].load(Ordering::Relaxed);
            counted += b;
            by.push(format!("{} {:.1} MB", WIN_NAMES[k], mb(b)));
        }
        let lean = if self.lean.load(Ordering::Relaxed) {
            format!("; LEAN: only slots without code get code ({} installs refused)", self.lean_refused.load(Ordering::Relaxed))
        } else {
            String::new()
        };
        format!("code window {:.1} of {:.0} MB used: {}, alignment {:.1} MB (O3 chunks: {:.1} KB to start O3 code at {} bytes){}", mb(used), mb(self.exec_size), by.join(", "), mb(used.saturating_sub(counted)), HOT_PAD.load(Ordering::Relaxed) as f64 / 1024.0, hot_align(), lean)
    }

    /// What the slots' first code has taken of the code window: their code (`first_code`), their
    /// thunks, and the glue with the startup image. The lean point keeps as much again.
    pub(super) fn first_room(&self) -> u64 {
        self.first_code.load(Ordering::Relaxed) + self.window_use[WIN_THUNKS].load(Ordering::Relaxed) + self.window_use[WIN_GLUE].load(Ordering::Relaxed)
    }

    /// The code window is lean: less of it is left than the slots' first code has taken so far
    /// (`first_room`), so from now on only slots that have no code get code (a lazy compile, a
    /// module's twins, a slot an edit or an invalidation left without code): no O2 or O3 build, no
    /// rebuild of a slot that has code, and a live edit waits for a restart. Code is never freed:
    /// a loop that builds slots again and again stops here instead of filling the window, and the
    /// program runs on with the code it has. Said once, loudly: the window by kind, and on the
    /// owner the slots with the most versions; the flight recorder writes its recording.
    pub(crate) fn code_lean(&self) -> bool {
        if self.lean.load(Ordering::Relaxed) {
            return true;
        }
        let left = self.code_end.saturating_sub(self.code_next.load(Ordering::Relaxed));
        let first = self.first_room();
        if left >= first {
            return false;
        }
        if self.lean.swap(true, Ordering::Relaxed) {
            return true;
        }
        let mb = |b: u64| b as f64 / 1048576.0;
        let head = format!("the JIT code window is lean: {:.1} MB of it is left, less than the {:.1} MB the slots' first code has taken (with their thunks, the glue and the startup image). From now on only slots without code get code: no O2 or O3 builds, no rebuilds of slots that have code, and live edits wait for a restart. Code is never freed: slots built again and again filled it.", mb(left), mb(first));
        let mut report = format!("{}\n{}\n{}", head, self.window_line(), crate::invalid::stats_line());
        if crate::owner::is_owner() {
            report += &format!("\n{}", self.versions_line(8));
        }
        for line in report.lines() {
            eprintln!("relax run: {}", line);
        }
        crate::inspect::flightrec::code_lean(&head);
        let _ = self.lean_report.set(report);
        true
    }

    /// (tests) The code window ends `left` bytes past what it has used so far.
    #[cfg(test)]
    pub(crate) fn shrink_code_window(&mut self, left: u64) {
        self.code_end = self.code_next.load(Ordering::Relaxed) + left;
    }

    /// The lean flag alone (`code_lean`, no measuring): the build queues' check.
    pub(crate) fn lean_now(&self) -> bool {
        self.lean.load(Ordering::Relaxed)
    }

    /// What the lean point said (`code_lean`), once it was reached.
    pub(crate) fn lean_report(&self) -> Option<&str> {
        self.lean_report.get().map(|s| s.as_str())
    }

    /// The slots' versions (`FnEntry::version` counts every install and rollback) in all, and the
    /// `n` slots with the most (versions, code bytes now, name). Owner thread (or on its behalf).
    pub(crate) fn version_stats(&self, n: usize) -> (u64, Vec<(u32, u32, &str)>) {
        let total: u64 = self.fns.iter().map(|f| f.version as u64).sum();
        let mut v: Vec<(u32, u32, &str)> = self.fns.iter().filter(|f| f.version > 1).map(|f| (f.version, f.code_len, &*f.name)).collect();
        v.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        v.truncate(n);
        (total, v)
    }

    /// `version_stats` in one line (the window-full report).
    pub(super) fn versions_line(&self, n: usize) -> String {
        let (total, top) = self.version_stats(n);
        let top = top.iter().map(|(ver, len, name)| format!("{} x{} ({} B now)", name, ver, len)).collect::<Vec<_>>().join(", ");
        format!("{} slots, {} versions in all; the most: {}", self.fns.len(), total, if top.is_empty() { "none has more than one" } else { &top })
    }

    /// Bytes used of the unit's code, read-only data and static memory reservations (relax
    /// inspect's `memory`; atomics only, no owner): (code, data, statics).
    pub fn reserved_use(&self) -> (u64, u64, u64) {
        let code = self.code_next.load(Ordering::Relaxed).saturating_sub(self.exec_base);
        let data = self.data_next.load(Ordering::Relaxed).saturating_sub(self.ro_base);
        let rw = self.rw_next.load(Ordering::Relaxed).saturating_sub(self.rw_end - UNIT_RW_SIZE);
        (code, data, rw)
    }
}

/// Bump allocation in [*next, end): `size` bytes at `align` (lock-free: lowering threads and
/// the lock holder allocate concurrently).
/// The unit's code window is full: there is nowhere left to put code (it is append-only). A clear
/// report, then a real crash (never an unwind a fault containment could swallow). The report says
/// where the window went: installed code by source, the window by kind, the invalidatable groups'
/// pages, and on the owner (whose thread alone changes the slots) the slots with the most versions;
/// the flight recorder's recording keeps the recent compiles and installs.
#[cold]
pub(super) fn code_full(size: u64) -> ! {
    let mut msg = format!("relax run: the JIT code window is full ({} bytes asked); code is never freed. Installed code by source:", size);
    for k in 0..GROW_NAMES.len() {
        msg += &format!(" {} {:.1} MB ({} installs);", GROW_NAMES[k], CODE_GROWTH[k].load(Ordering::Relaxed) as f64 / 1048576.0, CODE_INSTALLS[k].load(Ordering::Relaxed));
    }
    eprintln!("{}", msg);
    let up = cur_unit();
    if !up.is_null() {
        eprintln!("relax run: {}", unsafe { &*up }.window_line());
    }
    eprintln!("relax run: {}", crate::invalid::stats_line());
    if !up.is_null() && crate::owner::is_owner() {
        eprintln!("relax run: {}", unsafe { &*up }.versions_line(8));
    }
    // the recent compiles and installs, for what filled it
    crate::inspect::flightrec::fault_dump(&format!("code window full ({} bytes asked)", size));
    std::process::abort();
}

/// What the code window's bytes went to (`Unit::code_bump`, `Unit::window_use`), beside the installs by source: a
/// slot's code, the O3 code chunks (HOT_CHUNK each), the invalidatable groups' own pages
/// (invalid.rs), the slots' thunks (a segment at a time), the tier-up count stubs, and glue (veneers,
/// trampolines, entries), global_asm blocks and the startup image.
pub(super) const WIN_CODE: usize = 0;

pub(super) const WIN_HOT: usize = 1;

pub(super) const WIN_GROUPS: usize = 2;

pub(super) const WIN_THUNKS: usize = 3;

pub(super) const WIN_COUNTERS: usize = 4;

pub(super) const WIN_GLUE: usize = 5;

pub(super) const WIN_KINDS: usize = 6;

pub(super) const WIN_NAMES: [&str; WIN_KINDS] = ["slot code", "O3 chunks", "group pages", "thunks", "count stubs", "glue and the startup image"];

/// the size of one O3 code chunk (`Unit::emit_hot`)
pub(super) const HOT_CHUNK: u64 = 1 << 20;

/// The start alignment of the code this thread installs now: O3 code's (`hot_align`), 16 for the
/// rest (most bodies are lower-tier code that runs cold: a line each would only grow the code window).
pub(super) fn code_start_align() -> u64 {
    if code_as_now().is_some_and(|k| matches!(k.tier, tier::O3 | tier::INSTRUMENTED_O3)) { hot_align() } else { 16 }
}

pub(super) fn bump(next: &AtomicU64, size: u64, align: u64, end: u64, full: &str) -> u64 {
    let a = align.max(1);
    let mut cur = next.load(Ordering::Relaxed);
    loop {
        let at = (cur + a - 1) / a * a;
        if at + size > end {
            if full == "out of code memory" {
                // code is append-only (every version stays mapped): nowhere is left to put code
                code_full(size);
            }
            // (a constant that asks for more memory than the compiler has is a constant-evaluation
            // error, not a compiler bug: rustc's `MemoryExhausted`)
            std::panic::resume_unwind(Box::new(crate::infer::diagnostics::FatalError(format!("E0080: tried to allocate more memory than available to compiler ({full})"))));
        }
        match next.compare_exchange_weak(cur, at + size, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => {
                // where pages are committed on demand (Windows), the range becomes usable here
                os::mem::commit(at, size as usize);
                return at;
            }
            Err(x) => cur = x,
        }
    }
}

/// Code bytes installed by source (append-only code: makepad inspect `code`): a slot's first
/// code, an O3 tier-up, an O3 rebuild (re-optimize), a hot patch, a run-time module's twins.
pub(crate) const GROW_FIRST: usize = 0;

pub(crate) const GROW_TIERUP: usize = 1;

pub(crate) const GROW_REOPT: usize = 2;

pub(crate) const GROW_PATCH: usize = 3;

pub(crate) const GROW_MODULE: usize = 4;

pub(crate) const GROW_NAMES: [&str; 5] = ["first", "tier-up", "re-optimize", "patch", "module"];

pub(super) fn code_growth(source: usize, bytes: usize) {
    CODE_GROWTH[source].fetch_add(bytes as u64, Ordering::Relaxed);
    CODE_INSTALLS[source].fetch_add(1, Ordering::Relaxed);
}

/// A unit's own address (see Unit::self_ptr).
pub(super) struct UnitPtr(pub(super) *mut Unit);

unsafe impl Send for UnitPtr {}

unsafe impl Sync for UnitPtr {}

/// A constant's stable name (its data object's identity, syms.rs).
pub fn const_name(u: &Unit, d: DefId, args: &[TyId]) -> String {
    let mut s = format!("const:{}", u.prog.def_path(d));
    for t in args {
        s.push(',');
        s.push_str(&crate::syms::stable_ty(u, *t));
    }
    s
}

pub fn count_cache_ahead() {
    CACHE_AHEAD.fetch_add(1, Ordering::Relaxed);
}

/// The disk cache's code for slot `id`, linked (unit lock held); None: compile it.
pub(crate) unsafe fn cache_lookup(up: *mut Unit, id: u32) -> Option<(Vec<u8>, Vec<(u32, u64)>, Vec<relax_backend::rir::RelocAt>)> {
    let _mem = crate::memstat::tag(crate::memstat::Tag::CacheLoad);
    let u = &mut *up;
    if matches!(u.fns[id as usize].key, FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn) {
        relax_codegen::warm::reason(id, "foreign veneer");
        return None;
    }
    if u.cache.is_none() { relax_codegen::warm::reason(id, "cache absent during nested lookup"); }
    // --check-first: cached code is no way around the check (a refused body is built, and its
    // build installs the error stub: install_built)
    if CHECK_FIRST.load(Ordering::Relaxed) && u.fns[id as usize].patch_gen == 0 && !u.fns[id as usize].compiled && !u.check_first_events(id).is_empty() {
        relax_codegen::warm::reason(id, "check-first refused");
        return None;
    }
    crate::cache::lookup_unit(up, id)
}

/// Before replacing a file, restore any evicted closure owners while the old definition
/// still names its source. Compiled closures may later need RIR too (retier / inlining).
/// put_body moves these to old_bodies when a new version is checked.
pub(crate) unsafe fn preserve_closure_bodies(up: *mut Unit, files: &[u32]) -> Result<(), String> {
    let mut owners: Vec<(u32, u32)> = (&*up).closures_of_files(files).into_iter().filter_map(|id| match (&*up).fns[id as usize].key {
        FnKey::Closure(file, _, parent) if files.contains(&file) => Some((parent, file)),
        _ => None,
    }).collect();
    owners.sort_unstable();
    owners.dedup();
    let n_slotted = owners.len();
    let mut done: std::collections::HashSet<(u32, u32)> = owners.iter().copied().collect();
    // Fns of these files whose closures have a type, with no closure slot yet: code from the disk
    // cache names their closures in callees not built yet (`spawn<closure, ()>`), which may be built
    // first after the edit. A version's closure (or async fn coroutine) is named only once its type
    // exists: a check of its owner's body made it, or linked code that names it. The other fns of
    // the file have nothing of this version to keep.
    {
        let u = &mut *up;
        crate::reload::trace_count("preserve_types", u.tcx.tys.len().saturating_sub(u.closure_owners.seen));
        let holders = u.closure_owners.of_files(&u.tcx, &u.prog, files);
        crate::reload::trace_count("preserve_holders", holders.len());
        for id in u.slots_of_defs(holders.iter().copied()) {
            if let FnKey::Inst(d, _) = &u.fns[id as usize].key {
                let file = u.prog.def(*d).file;
                if files.contains(&file) && done.insert((id, file)) { owners.push((id, file)); }
            }
        }
    }
    let mut seen_tys: std::collections::HashSet<TyId> = Default::default();
    let mut log: Vec<(u32, PreserveLog)> = files.iter().map(|&f| (f, PreserveLog::default())).collect();
    crate::reload::trace_sub("preserve_scan");
    crate::reload::trace_count("preserve_slotted", n_slotted);
    let mut i = 0;
    while i < owners.len() {
        let (parent, file) = owners[i];
        i += 1;
        crate::reload::trace_count("preserve_owners", 1);
        // owners found through a type (below) are preserved as well as they can be: one that cannot
        // be checked again leaves only its closures unbuildable, never the edit refused
        if !(&*up).has_body(parent, file) {
            crate::reload::trace_count("preserve_checked", 1);
        }
        let entry = log.iter_mut().find(|x| x.0 == file).map(|x| &mut x.1);
        match ensure_parent_body(up, parent, file, 0) {
            Ok(()) => {}
            Err(e) if i <= n_slotted => return Err(e),
            Err(e) => {
                if let Some(l) = entry { l.failed.push((parent, e.lines().next().unwrap_or("").chars().take(200).collect::<String>().into())); }
                continue;
            }
        }
        crate::reload::trace_sub("preserve_check");
        let u = &mut *up;
        let Some(body) = u.body_of(parent, file).cloned() else {
            if let Some(l) = entry { l.failed.push((parent, "no body after its check".into())); }
            continue;
        };
        if let Some(l) = entry { l.kept.push(parent); }
        // Freeze shared identity tables before their definitions are replaced.
        // Old closures must never normalize an old alias against the new source.
        let body = if std::sync::Arc::ptr_eq(&body, &u.tcx.typeck(&u.prog, body.def)) {
            let state = crate::tcx::EvalState::new();
            let cx = crate::tcx::EvalCx::new(&u.prog, &u.tcx, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), &state);
            let frozen = std::sync::Arc::new(crate::typeck::instantiate_body(&cx, &u.prog, &u.tcx, body.def, &body.args));
            u.put_body(parent, frozen.clone());
            crate::reload::trace_count("preserve_frozen", 1);
            frozen
        } else {
            body
        };
        crate::reload::trace_sub("preserve_freeze");
        // The environments this version gives its closures, recorded now while it is current: a
        // closure of it may be laid out first after the edit, also when no body of this version
        // was lowered in this run (code from the disk cache, or an owner that never ran). An async
        // fn's body (its coroutine) is one of them.
        let storages: Vec<(u32, crate::layout::ClosureStorage)> = body.min_captures.keys()
            .map(|&ce| (ce, crate::layout::ClosureStorage::for_codegen(&u.prog, &u.tcx, &body, ce)))
            .collect();
        u.lay.note_closure_storages(&u.prog, &u.tcx, &body, storages.iter().map(|(ce, s)| (*ce, s)));
        // Closures of OTHER owners of the replaced version this body names (an `impl Fn` a callee
        // returns, a closure in a generic argument): their owners are preserved the same way, so an
        // old closure that first runs after the edit lays them out and builds them from that version.
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        let mut found = Vec::new();
        let tys = body.expr_ty.iter().chain(body.pat_ty.iter()).copied().chain(body.locals.iter().map(|l| l.ty));
        for t in tys {
            if u.tcx.tys.flags(t).intersects(crate::types::TypeFlags::HAS_PARAM | crate::types::TypeFlags::HAS_INFER | crate::types::TypeFlags::HAS_ERROR | crate::types::TypeFlags::HAS_BOUND_VARS) {
                continue;
            }
            let t = u.tcx.normalize_erasing_regions(&u.prog, env, t);
            closures_named(&u.tcx, t, files, &mut seen_tys, &mut found);
        }
        for (file, d, args) in found {
            let owner = u.fn_id(FnKey::Inst(d, args));
            if done.insert((owner, file)) {
                owners.push((owner, file));
            }
        }
        crate::reload::trace_sub("preserve_named");
    }
    let u = &mut *up;
    for entry in log {
        if u.preserve_log.len() >= PRESERVE_LOG_VERSIONS { u.preserve_log.pop_front(); }
        u.preserve_log.push_back(entry);
    }
    Ok(())
}

/// What an edit that replaced a file version did with the closure owners of that version: the
/// slots whose checked body it kept, and those it could not check again (the error's first line).
#[derive(Default)]
pub(crate) struct PreserveLog {
    pub(super) kept: Vec<u32>,
    pub(super) failed: Vec<(u32, Box<str>)>,
}

/// The replaced file versions whose PreserveLog is kept (the oldest goes).
pub(super) const PRESERVE_LOG_VERSIONS: usize = 64;

/// The facts of a missing closure-owner body, for the report of the internal error (built only
/// then): the owner, the version its closures belong to and the one that replaced it, which
/// bodies of the owner are held, what the edit that replaced the version did with this owner,
/// and the owner's code (tier, origin, inlining).
pub(super) unsafe fn missing_owner_facts(up: *mut Unit, id: u32, file: u32) -> String {
    let u = &*up;
    let f = &u.fns[id as usize];
    let path = |v: u32| u.prog.file_paths.get(v as usize).map_or("?", |p| p.as_str());
    let (now, at) = match &f.key {
        FnKey::Inst(d, _) => {
            let def = u.prog.def(*d);
            (def.file, u.pos_str(def.file, u.prog.files[def.file as usize].ast.item(def.item).lo))
        }
        _ => (u32::MAX, "not a fn".to_string()),
    };
    let mut held: Vec<u32> = u.old_bodies.keys().filter(|k| k.0 == id).map(|k| k.1).collect();
    held.extend(u.bodies.get(&id).map(|b| b.file));
    held.sort_unstable();
    let held = if held.is_empty() { "none".to_string() } else { held.iter().map(|v| format!("v{v}")).collect::<Vec<_>>().join(" ") };
    let edit = match u.preserve_log.iter().rev().find(|(v, _)| *v == file) {
        None => "no edit that replaced it is on record".to_string(),
        Some((_, log)) => match (log.kept.contains(&id), log.failed.iter().find(|x| x.0 == id)) {
            (true, _) => format!("the edit that replaced it kept this body (one of {}): it went after", log.kept.len()),
            (_, Some((_, e))) => format!("the edit that replaced it could not check it again: {e}"),
            _ => format!("the edit that replaced it did not see this owner (no closure slot or closure type named it; it kept {}, failed {})", log.kept.len(), log.failed.len()),
        },
    };
    let code = u.code.try_read().ok().map(|t| t.kind_of(f.code)).unwrap_or_default();
    // (the owner's position names its file: another one's path only when the closure's is not it)
    let version = if path(file) == path(now) { format!("v{file}, replaced by v{now}") } else { format!("{} v{file}, replaced by {} v{now}", path(file), path(now)) };
    format!("owner `{}` (slot {id}, {at}); the closure's version {version}; owner bodies held: {held}; {edit}; owner code {} {}, compiled {}, patched {}, patch gen {}, inlined into {} slot(s), RIR {}",
        f.name, code.tier_name(), code.origin_name(), f.compiled, f.patched.load(Ordering::Relaxed), f.patch_gen, f.history().inlined_into.len(), if f.rir.is_some() { "held" } else { "none" })
}

/// The owners (file, def, args) of the closure types of `files` that type `t` names (closure
/// environments, generic arguments, pointees: whatever a layout of `t` may need).
pub(super) fn closures_named(tcx: &Tcx, t: TyId, files: &[u32], seen: &mut std::collections::HashSet<TyId>, out: &mut Vec<(u32, DefId, Vec<TyId>)>) {
    if !seen.insert(t) {
        return;
    }
    let all = |v: crate::types::TyList, seen: &mut std::collections::HashSet<TyId>, out: &mut Vec<_>| {
        for x in tcx.tys.list(v).iter().copied() {
            closures_named(tcx, x, files, seen, out);
        }
    };
    match tcx.tys.kind(t).clone() {
        TyKind::Closure(file, _, crate::types::ClosureArgs { parent_args, tupled_upvars_ty, .. }) => {
            if files.contains(&file) {
                if let TyKind::FnDef(d, args, _) = tcx.tys.kind(parent_args).clone() {
                    out.push((file, d, tcx.tys.list(args).to_vec()));
                }
            }
            closures_named(tcx, tupled_upvars_ty, files, seen, out);
            closures_named(tcx, parent_args, files, seen, out);
        }
        TyKind::Tuple(v) | TyKind::Adt(_, v, _) | TyKind::FnDef(_, v, _) => all(v, seen, out),
        TyKind::Array(e, _) | TyKind::Slice(e) | TyKind::Ref(_, e, _) | TyKind::Ptr(_, e) => closures_named(tcx, e, files, seen, out),
        TyKind::FnPtr(ps, r, _, _) => {
            all(ps, seen, out);
            closures_named(tcx, r, files, seen, out);
        }
        TyKind::Dyn(_, v, bs, ..) => {
            all(v, seen, out);
            for b in tcx.tys.list(bs).iter() {
                closures_named(tcx, b.1, files, seen, out);
            }
        }
        _ => {}
    }
}

/// The type-checked body closures of slot `id` are lowered from (a fn whose code came from the
/// disk cache had no front end in this run).
/// `file`: the file version the body is needed for (hot reload; u32::MAX: the current one). A
/// version that is no longer current cannot be checked again: reload preserves its closure
/// owners' bodies before replacing it (preserve_closure_bodies), and its closures are lowered
/// from those on their first call.
pub(crate) unsafe fn ensure_parent_body(up: *mut Unit, id: u32, file: u32, depth: u32) -> Result<(), String> {
    if depth > 32 || (&*up).has_body(id, file) {
        return Ok(());
    }
    let key = (&*up).fns[id as usize].key.clone();
    let body = match key {
        FnKey::Inst(d, args) => {
            let u = &mut *up;
            if file != u32::MAX && u.prog.def(d).file != file {
                return Err(format!("internal compiler error: closure parent body missing (its file version was replaced): {}", missing_owner_facts(up, id, file)));
            }
            let _o = crate::clock::origin("closure-owner");
            match take_ahead(&u.prog, &u.front, &u.tcx, d, &args) {
                Ok(b) => b,
                Err(_) => {
                    // the type check on the owner: inside a take its thread checks the parent
                    // ahead (prefront_slot) and the take takes that body (take_ahead marked it
                    // built: unmarked, so the check ahead publishes it)
                    if owner::bailing() {
                        u.front.unbuild(&(d, args.clone()));
                    }
                    owner::forbid_in_publish("front", id);
                    ctfe_checked_body(u, d, &args).unwrap_or_else(|| crate::typeck::codegen_body(&u.prog, &u.tcx, d, &args))
                }
            }
        }
        FnKey::Sandbox(_) | FnKey::Plain(_) | FnKey::Ctfe(_) => return Err("internal compiler error: closure parent is a twin".to_string()),
        FnKey::Closure(_, _, grand) => {
            ensure_parent_body(up, grand, file, depth + 1)?;
            match (&*up).body_of(grand, file) {
                Some(b) => b.clone(),
                None => return Err(format!("internal compiler error: closure parent body missing: {}", missing_owner_facts(up, grand, file))),
            }
        }
        FnKey::Shim(_) | FnKey::Glue(..) => return Err("internal compiler error: closure parent is glue".to_string()),
    };
    if !body.errors.is_empty() {
        return Err(body.errors[0].clone());
    }
    (&mut *up).put_body(id, body);
    Ok(())
}

/// Queues the cached callees of code linked from the disk cache for speculative linking at
/// depth + 1 (linking is cheap: callees without an entry are left to their first call).
pub(super) unsafe fn spec_enqueue_cached(up: *mut Unit, ids: &[u32], depth: u8) {
    if startup_phase() && pipelined() {
        let mut q = STARTUP_CACHED.lock().unwrap();
        if startup_phase() {
            crate::zone_alloc::kept_with(|| q.push((up as usize, ids.to_vec(), depth)));
            return;
        }
    }
    let session = unsafe { crate::jit::unit_session(up) };
    let options = &session.options;
    if !pipelined() || ids.is_empty() || depth >= spec_depth_max(options) || !ahead_policy().spec_cached {
        return;
    }
    let u = &mut *up;
    let mut c = match u.cache.take() {
        Some(c) => c,
        None => return,
    };
    let mut add = Vec::new();
    for &id in ids {
        let f = &u.fns[id as usize];
        if f.compiled || f.spec.is_some() || f.inflight.load(Ordering::Acquire) || f.building || f.build_err.is_some() || f.spec_depth <= depth + 1 {
            continue;
        }
        if matches!(f.key, FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn) || add.contains(&id) || !c.has(u, id) {
            continue;
        }
        u.fns[id as usize].spec_depth = depth + 1;
        u.spec_cached.insert(id, ());
        add.push(id);
    }
    u.cache = Some(c);
    if add.is_empty() {
        return;
    }
    SPEC_UNIT.store(up, Ordering::Release);
    for id in add { queue::spec(up as usize, id); }
}

/// Zeroed read-write memory (`n` bytes, page granular).
pub fn alloc_rw(n: usize) -> u64 {
    os::mem::alloc_rw(n)
}

/// RELAX_MEM_REPORT's size line of a function: instructions, vregs, blocks, slots.
pub(super) fn cg_shape(f: &relax_backend::rir::Func) -> String {
    format!("{} insts, {} vregs, {} blocks, {} slots", relax_codegen::opt::inst_count(f), f.vregs.len(), f.blocks.len(), f.slots.len())
}

/// Notes which of `ids` (about to be queued for speculation; unit lock held) the disk cache
/// holds: their workers skip the type check ahead (the cache key is memoized for the lookup).
pub(super) fn mark_spec_cached(u: &mut Unit, ids: &[u32]) {
    let mut c = match u.cache.take() {
        Some(c) => c,
        None => return,
    };
    for &id in ids {
        if !matches!(u.fns[id as usize].key, FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn) && c.has(u, id) {
            u.spec_cached.insert(id, ());
        }
    }
    u.cache = Some(c);
}

/// A function's pc -> source position map ((code offset, (file << 32) | position) entries,
/// ascending), kept compact: per entry a varint offset delta and a zigzag varint position delta
/// (2-4 bytes instead of 16; read only for reports, backtraces and the O3 sampler).
#[derive(Default, Clone)]
pub struct PcMap(pub(super) PcBytes);

/// A pc map's bytes: its own, or a startup image's read in place (cache/image.rs), whose
/// positions name the image's file indices (`PcFiles` translates them).
#[derive(Clone)]
pub(super) enum PcBytes {
    Own(Box<[u8]>),
    Mapped(&'static [u8], std::sync::Arc<PcFiles>),
    Checked(&'static [u8], std::sync::Arc<PcFiles>, std::sync::Arc<(u32, AtomicU8)>),
}

// A reentrant frame walk may repeat a checksum on immutable mapped bytes.
// No reader waits on an interrupted reader to publish its result.
fn valid_snapshot_crc(bytes: &[u8], crc: u32, state: &AtomicU8) -> bool {
    match state.load(Ordering::Relaxed) {
        0 => {
            let valid = relax_base::inflate::crc32(bytes) == crc;
            state.store(if valid { 1 } else { 2 }, Ordering::Relaxed);
            valid
        }
        n => n == 1,
    }
}

impl Default for PcBytes {
    fn default() -> Self {
        PcBytes::Own(Box::default())
    }
}

/// A startup image's files in this run (u32::MAX: a file version this run has not loaded: its
/// positions are unknown), and what keeps the image mapped.
pub struct PcFiles {
    pub files: Vec<u32>,
    pub keep: Box<dyn std::any::Any + Send + Sync>,
}

impl PcMap {
    /// An installed code body's map: unit-lifetime state in the slot arena.
    pub fn new(v: &[(u32, u64)]) -> PcMap {
        let _s = crate::zone_alloc::slots();
        PcMap::encode(v.len(), v.iter().copied())
    }

    /// Own maps handed in from another phase are copied at installation. Mapped bytes
    /// belong to the startup image; their shared keeper is allocated in the slot arena.
    pub(super) fn into_slots(self) -> Self {
        match &self.0 {
            PcBytes::Own(b) if !b.is_empty() && !crate::zone_alloc::slots_owns(b.as_ptr()) => {
                crate::zone_alloc::slots_with(|| self.clone())
            }
            _ => self,
        }
    }

    /// The map of `n` entries (a capacity hint) from `v`, encoded as they come.
    pub fn encode(n: usize, v: impl Iterator<Item = (u32, u64)>) -> PcMap {
        let mut b = Vec::with_capacity(n * 3);
        PcMap::encode_to(&mut b, v);
        PcMap(PcBytes::Own(b.into_boxed_slice()))
    }

    /// Appends the bytes of the map of `v` to `b`.
    pub fn encode_to(b: &mut Vec<u8>, v: impl Iterator<Item = (u32, u64)>) {
        let (mut po, mut pp) = (0u32, 0u64);
        let put = |b: &mut Vec<u8>, mut x: u64| loop {
            if x < 0x80 {
                b.push(x as u8);
                break;
            }
            b.push((x as u8 & 0x7f) | 0x80);
            x >>= 7;
        };
        // the variable table (relax_backend::dbgloc): its length entry as any other, then its
        // bytes as they are (the four of each chunk entry, the last one's remainder)
        let mut raw = 0usize;
        for (o, p) in v {
            if raw > 0 && o == relax_backend::dbgloc::PC_VARS {
                let n = raw.min(4);
                b.extend_from_slice(&(p as u32).to_le_bytes()[..n]);
                raw -= n;
                continue;
            }
            raw = 0;
            put(b, o.wrapping_sub(po) as u64);
            let d = p.wrapping_sub(pp) as i64;
            put(b, ((d << 1) ^ (d >> 63)) as u64);
            po = o;
            pp = p;
            if o == relax_backend::dbgloc::PC_VARS {
                raw = p as u32 as usize;
            }
        }
    }

    /// The entries of the map whose bytes (`encode_to`'s) are `b`.
    pub fn decode(b: &[u8]) -> Vec<(u32, u64)> {
        PcMap(PcBytes::Own(b.into())).entries()
    }

    /// What keeps the image a mapped map is read from mapped.
    pub fn keep(&self) -> Option<std::sync::Arc<PcFiles>> {
        self.files().cloned()
    }

    fn files(&self) -> Option<&std::sync::Arc<PcFiles>> {
        match &self.0 {
            PcBytes::Mapped(_, f) | PcBytes::Checked(_, f, _) => Some(f),
            PcBytes::Own(_) => None,
        }
    }

    /// The map whose bytes (`encode_to`'s) are `b`, read in place, its files indices into `files`.
    pub fn mapped(b: &'static [u8], files: std::sync::Arc<PcFiles>) -> PcMap {
        PcMap(PcBytes::Mapped(b, files))
    }

    pub(crate) fn mapped_checked(b: &'static [u8], files: std::sync::Arc<PcFiles>, crc: u32) -> Self {
        Self(PcBytes::Checked(b, files, crate::zone_alloc::slots_with(|| std::sync::Arc::new((crc, Default::default())))))
    }

    /// Every (code offset, position) entry in order, until `f` answers false.
    pub fn each(&self, f: impl FnMut(u32, u64) -> bool) {
        self.for_each(f)
    }

    pub(super) fn for_each(&self, mut f: impl FnMut(u32, u64) -> bool) {
        let (b, files): (&[u8], Option<&[u32]>) = match &self.0 {
            PcBytes::Own(b) => (b, None),
            PcBytes::Mapped(b, files) => (b, Some(&files.files)),
            PcBytes::Checked(b, files, check) => {
                if !valid_snapshot_crc(b, check.0, &check.1) { return; }
                let map = files.keep.downcast_ref::<crate::cache::code_snap::SnapshotFiles>()
                    .and_then(|f| f.translated.get()).unwrap_or(&files.files);
                (b, Some(map))
            }
        };
        let mut i = 0;
        let get = |i: &mut usize| -> u64 {
            let mut x = 0u64;
            let mut sh = 0;
            while *i < b.len() {
                let c = b[*i];
                *i += 1;
                x |= ((c & 0x7f) as u64) << sh;
                if c < 0x80 {
                    break;
                }
                sh += 7;
            }
            x
        };
        let (mut o, mut p) = (0u32, 0u64);
        while i < b.len() {
            o = o.wrapping_add(get(&mut i) as u32);
            let z = get(&mut i);
            p = p.wrapping_add((((z >> 1) as i64) ^ -((z & 1) as i64)) as u64);
            let q = match files {
                // (the inline context in the top bits stays)
                Some(t) => (t.get(relax_backend::rir::pos_file(p) as usize).copied().unwrap_or(u32::MAX) as u64) << 32 | (p & 0xffff_ffff) | (p & !relax_backend::rir::pos_plain(u64::MAX)),
                None => p,
            };
            if !f(o, q) {
                break;
            }
            // the variable table's bytes follow its length entry as they are (encode_to)
            if o == relax_backend::dbgloc::PC_VARS {
                let mut left = (p as u32 as usize).min(b.len() - i);
                while left > 0 {
                    let n = left.min(4);
                    let mut w = [0u8; 4];
                    w[..n].copy_from_slice(&b[i..i + n]);
                    i += n;
                    left -= n;
                    if !f(o, (q & !0xffff_ffff) | u32::from_le_bytes(w) as u64) {
                        return;
                    }
                }
            }
        }
    }

    /// The position of the last entry at or before code offset `off`.
    pub fn lookup(&self, off: u32) -> Option<u64> {
        let mut r = None;
        self.for_each(|o, p| {
            if o <= off {
                r = Some(p);
                true
            } else {
                false
            }
        });
        r
    }

    pub fn entries(&self) -> Vec<(u32, u64)> {
        let mut v = Vec::new();
        self.for_each(|o, p| {
            v.push((o, p));
            true
        });
        v
    }

    pub fn bytes(&self) -> usize {
        match &self.0 {
            PcBytes::Own(b) => b.len(),
            PcBytes::Mapped(..) | PcBytes::Checked(..) => 0,
        }
    }

    /// The map's own bytes, if it has any (memory placement reports).
    pub fn own_ptr(&self) -> Option<*const u8> {
        match &self.0 {
            PcBytes::Own(b) if !b.is_empty() => Some(b.as_ptr()),
            _ => None,
        }
    }
}

pub(super) fn exec_check_now(when: &str) {
    #[cfg(target_vendor = "apple")]
    {
        let r = os::mem::anonymous_exec_regions();
        if r.is_empty() {
            eprintln!("relax exec check ({}): no generated executable memory in the process", when);
        } else {
            eprintln!("relax exec check ({}): {} executable regions no image backs: {}", when, r.len(), r.iter().map(|(a, n, p)| format!("{:#x}+{:#x} prot {}", a, n, p)).collect::<Vec<_>>().join(", "));
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    let _ = when;
}

/// An auxiliary unit's window (the proc-macro world's slots; a large app's whole program had 46,000)
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
pub(super) const NC_AUX_SLOTS: u32 = 1 << 16;

/// A free window: NC_AUX_SLOTS for an auxiliary unit (the first free range that holds it), the
/// largest free range less one auxiliary window for a program's unit.
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
pub(super) fn nc_window_take(aux: bool) -> Option<(u32, u32)> {
    let mut w = NC_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    let mut free = Vec::new();
    let mut at = 0u32;
    for &(off, len, _) in w.iter() {
        if off > at {
            free.push((at, off - at));
        }
        at = off + len;
    }
    if (at as usize) < static_glue::SLOTS {
        free.push((at, static_glue::SLOTS as u32 - at));
    }
    // a program leaves room for one macro world beside it (a rebuild under the running program)
    let pick = if aux {
        free.into_iter().find(|f| f.1 >= NC_AUX_SLOTS).map(|f| (f.0, NC_AUX_SLOTS))
    } else {
        free.into_iter().max_by_key(|f| f.1).map(|(off, len)| (off, if len >= 2 * NC_AUX_SLOTS { len - NC_AUX_SLOTS } else { len }))
    };
    let (off, len) = pick?;
    w.push((off, len, 0));
    w.sort_unstable();
    Some((off, len))
}

/// Names the unit of window `off`.
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
pub(super) fn nc_window_owner(off: u32, unit: usize) {
    let mut w = NC_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = w.iter_mut().find(|e| e.0 == off) {
        e.2 = unit;
    }
}

/// Window `off` is free again (its unit is dropped).
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
pub(super) fn nc_window_free(off: u32) {
    NC_WINDOWS.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.0 != off);
}

#[cfg(not(all(target_arch = "aarch64", target_vendor = "apple")))]
pub(super) fn nc_window_free(_off: u32) {}

/// The unit's own slot of global slot `g` (forkexec.rs: the parent of a forked child that
/// reached it unbuilt). None: no live unit's window holds it.
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
pub(crate) fn nc_unit_slot(g: u32) -> Option<u32> {
    let w = NC_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    w.iter().find(|e| g >= e.0 && g < e.0 + e.1 && e.2 != 0).map(|e| g - e.0)
}

/// The unit and the first global slot of the window global slot `g` is in.
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
pub(super) fn nc_window_of(g: u32) -> (usize, u32) {
    let w = NC_WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    match w.iter().find(|e| g >= e.0 && g < e.0 + e.1 && e.2 != 0) {
        Some(e) => (e.2, e.0),
        None => panic!("relax run: no-codegen mode: slot {} of the precompiled pool belongs to no live unit", g),
    }
}

/// bytes per precompiled slot thunk / stub (no-codegen mode)
pub(super) const NC_STRIDE: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::{CodeDigest, Dg, DigestOrigin};

    #[test]
    fn install_prelinked_batch_o3_hot_first_partition_matches_sorted() {
        use crate::cache::{PrelinkBatch, PrelinkedSlot, TierVerdict};
        use relax_backend::rir::{part_trailer_words, unwind_info_words};
        use std::sync::{Arc, OnceLock};

        fn slot(id: u32, at: u64, o3: bool) -> PrelinkedSlot {
            PrelinkedSlot {
                id, at, len: 48, trailer: &[], part_trailer: None, trailer_crc32: None, part_trailer_crc32: None, pc: PcMap::default(), refs_meta: RefsMeta::EMPTY,
                inlined: (0, 0), kept: (0, 0), guards: Vec::new(), o3, o2: false, base: false,
                provisional: None, kind: None, verdict: TierVerdict::None, digest: None,
            }
        }
        let mut fns = crate::conc::AppendVec::with_capacity(8);
        for id in 0..8 {
            let key = if id == 1 { FnKey::Sandbox(0) } else { FnKey::Plain(0) };
            fns.push(Unit::new_entry(&key, "", 0, 0, 0));
        }
        let mut tables = CodeTables::default();
        tables.add(0x100, 8, 7, None, None, CodeKind::default(), false);
        assert!(tables.refs_at(0x100).is_none());
        assert!(tables.inlined_at(0x100).is_none());

        // O3 is physically first. Sequence numbers and publication still follow image order.
        let mut batch = PrelinkBatch { slots: vec![slot(0, 0x3000, false), slot(1, 0x1000, true), slot(2, 0x2000, true)], ..Default::default() };
        batch.slots[2].refs_meta = RefList { taken: vec![5, 5], ..Default::default() }.append_to(&mut batch.refs_pool).unwrap();
        batch.inlined_pool.push(6);
        batch.slots[2].inlined = (0, 1);
        static SPLIT: OnceLock<Vec<u8>> = OnceLock::new();
        let trailer = SPLIT.get_or_init(|| {
            let mut words = unwind_info_words(&[3], &[], &[], 32);
            let part = unwind_info_words(&[4], &[], &[], 64);
            let footer = part_trailer_words(24, part.len());
            words.extend(part);
            words.extend(footer);
            words.into_iter().flat_map(u32::to_le_bytes).collect()
        });
        let file_set = || Arc::new(PcFiles { files: Vec::new(), keep: Box::new(()) });
        for i in [1, 2] {
            batch.slots[i].trailer = trailer;
            batch.slots[i].pc = PcMap::mapped(&[], file_set());
        }
        tables.install_prelinked_batch(&batch, true, &fns);
        assert_eq!(tables.index.iter().map(|e| e.0).collect::<Vec<_>>(), [0x100, 0x1000, 0x2000, 0x3000]);
        assert_eq!(tables.installs.iter().map(|i| i.0).collect::<Vec<_>>(), [0, 2, 3, 1]);
        assert_eq!(tables.inlined_at(0x1000), Some(&[][..]), "O3 recorded no inlines");
        assert_eq!(tables.inlined_at(0x2000), Some(&[6][..]));
        assert_eq!(tables.inlined_at(0x3000), None, "non-O3 image body uses reload fallback");
        assert!(tables.refs_at(0x3000).unwrap().ids.is_empty(), "reachable with no outgoing references");
        assert_eq!(tables.refs_at(0x2000).unwrap().taken(), &[5]);
        assert!(tables.is_twin(0x1000));
        assert_eq!(tables.parts, [(0x1000, 24), (0x2000, 24)]);
        assert_eq!(tables.image_unwind.iter().map(|e| e.0).collect::<Vec<_>>(), [0x1000, 0x1018, 0x2000, 0x2018]);
        assert_eq!(tables.image_keeps.len(), 2, "each mapping pinned once for both trailers");

        let interleaved = PrelinkBatch { slots: vec![slot(6, 0x1800, false), slot(3, 0x2800, false)], ..Default::default() };
        tables.install_prelinked_batch(&interleaved, true, &fns);
        assert_eq!(tables.index.iter().map(|e| e.0).collect::<Vec<_>>(), [0x100, 0x1000, 0x1800, 0x2000, 0x2800, 0x3000]);

        // Even above all prior addresses, sharing an offset requires add's equal-start precedence.
        let mut later = PrelinkBatch { slots: vec![slot(3, 0x3800, false), slot(4, 0x3900, false), slot(5, 0x3800, true)], ..Default::default() };
        later.slots[2].len = 0;
        for (i, s) in later.slots.iter_mut().enumerate() {
            s.refs_meta = RefList { taken: vec![10 + i as u32], ..Default::default() }.append_to(&mut later.refs_pool).unwrap();
        }
        fns[4].compiled = true;
        later.slots.retain(|s| !fns[s.id as usize].compiled);
        let before = tables.refs_pool.len();
        tables.install_prelinked_batch(&later, false, &fns);
        assert_eq!(&tables.refs_pool[before..], &[10, 12], "only surviving refs copied");
        assert_eq!(tables.index[6..8], [(0x3800, 0, 5), (0x3800, 48, 3)]);
        assert_eq!(tables.installs[6..8].iter().map(|i| i.0).collect::<Vec<_>>(), [7, 6]);
        assert!(tables.refs_at(0x3900).is_none());
        assert_eq!(tables.refs_at(0x3800).unwrap().taken(), &[12], "latest install wins equal-start lookup");
        assert_eq!(tables.inlined_at(0x3800), Some(&[][..]));

        let taken = |id| CodeRefs::new(RefList { taken: vec![id], ..Default::default() });
        tables.note_refs(0x4000, taken(20));
        tables.note_inlined(0x4000, &[3]);
        assert_eq!(tables.refs_at(0x4000).unwrap().taken(), &[20]);
        tables.add(0x4000, 16, 6, None, None, CodeKind::default(), false);
        assert!(tables.refs_unindexed.is_empty() && tables.inlined_unindexed.is_empty());
        assert_eq!(tables.refs_at(0x4000).unwrap().taken(), &[20]);
        assert_eq!(tables.inlined_at(0x4000), Some(&[3][..]));
        tables.note_refs(0x4000, taken(21));
        tables.note_inlined(0x4000, &[]);
        tables.note_refs(0x5000, taken(22));
        tables.retire_superseded(&Default::default());
        assert_eq!(tables.refs_at(0x4000).unwrap().taken(), &[21]);
        assert_eq!(tables.inlined_at(0x4000), Some(&[][..]));
        assert_eq!(tables.taken_slots(), [5, 10, 12, 21, 22], "indexed and unindexed, including superseded bodies");
        assert_eq!((tables.image_unwind.len(), tables.image_keeps.len(), tables.parts.len()), (4, 2, 2));

        // A small second batch of static users fits in the headroom of the main install.
        let mut large = CodeTables::default();
        for (start, count) in [(0u32, 10_000u32), (10_000, 300)] {
            let mut batch = PrelinkBatch::default();
            for i in 0..count {
                let mut s = slot(0, 0x1000 + (start + i) as u64 * 64, true);
                s.refs_meta = RefsMeta { off: i, len: 1, ends: [1; 4] };
                s.inlined = (i, i + 1);
                batch.refs_pool.push(i);
                batch.inlined_pool.push(i);
                batch.slots.push(s);
            }
            // On the filtered path the backing arrays can be much larger than the survivors.
            let all_survived = start == 0;
            if !all_survived {
                batch.refs_pool.resize(15_000, 0);
                batch.inlined_pool.resize(15_000, 0);
            }
            let before = (large.refs_meta.capacity(), large.refs_pool.capacity(), large.inlined_pool.capacity());
            large.install_prelinked_batch(&batch, all_survived, &fns);
            if !all_survived {
                assert_eq!((large.refs_meta.len(), large.refs_pool.len(), large.inlined_pool.len()), (10_300, 10_300, 10_300));
                assert_eq!((large.refs_meta.capacity(), large.refs_pool.capacity(), large.inlined_pool.capacity()), before,
                    "the surviving static users fit without growing the first batch's tables");
            }
        }
        assert_eq!(large.image_unwind.capacity(), 0, "bodies without trailers reserve no unwind entries");
    }

    /// The settle sweep lets go of the digests of code no slot runs or comes back to, and of
    /// nothing else: a frame still in a replaced body finds its index entry, its unwind info and
    /// its references (the real-time walk reads a replaced body's), and a fn pointer it took
    /// still counts as taken. The body a rollback restores keeps its digests, as the running one.
    #[test]
    fn retire_superseded_preserves_unwind_and_rollback_digests() {
        let (retired_at, prev_at, active_at) = (0x1000u64, 0x2000u64, 0x3000u64);
        let (slot, taken) = (7u32, 42u32);
        let mut t = CodeTables::default();
        for (k, at) in [retired_at, prev_at, active_at].into_iter().enumerate() {
            let unwind = UnwindInfo { saved: vec![19, 20].into(), pads: vec![(4, 8)].into(), sp_off: 32, staged: Vec::new().into() };
            t.add(at, 64, slot, Some(unwind), None, CodeKind::new(if k == 2 { tier::O3 } else { tier::O1 }, origin::FRESH), false);
            t.note_refs(at, CodeRefs::new(RefList { taken: if k == 0 { vec![taken] } else { Vec::new() }, ..Default::default() }));
            t.note_inlined(at, &[3, 4]);
            t.set_digest(at, std::sync::Arc::new(CodeDigest { own: Dg::Resolved(k as u128 + 1), ctx: Vec::new().into() }), DigestOrigin::Built);
        }
        let active: crate::fxhash::HashSet<u64> = [active_at, prev_at].into_iter().collect();
        let (n, bytes) = t.retire_superseded(&active);
        assert_eq!(n, 2, "the replaced body's digests and its install path");
        assert!(bytes > 0);
        assert!(t.digest_at(retired_at).is_none() && t.digest_origin_at(retired_at).is_none(), "the replaced body's digests went");
        assert!(t.digest_at(active_at).is_some() && t.digest_origin_at(active_at).is_some(), "the running body's stay");
        assert!(t.digest_at(prev_at).is_some() && t.digest_origin_at(prev_at).is_some(), "and those of the body a rollback restores");
        assert!(t.refs_at(retired_at).is_some(), "a replaced body's references stay (a frame may still run it)");
        assert!(t.taken_slots().contains(&taken), "a fn pointer the replaced body took is still taken");
        assert_eq!(t.entry_at(retired_at + 8), Some((retired_at, 64, slot)), "its index entry stays");
        assert!(t.unwind.get(&retired_at).is_some_and(|i| i.sp_off == 32), "and its unwind info");
        assert_eq!(t.inlined_at(retired_at), Some(&[3u32, 4][..]), "and the slots it inlined");
        assert_eq!(t.version_of(active_at).map(|v| (v.0, v.1)), Some((3, 3)), "every install is still counted");
        assert_eq!(t.retire_superseded(&active), (0, 0), "nothing more to let go");
    }
}
