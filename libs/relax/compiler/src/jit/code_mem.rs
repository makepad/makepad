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
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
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

    fn append<T, I: Copy + Into<T>>(pool: &mut Vec<T>, ids: &[I]) -> Option<Self> {
        if ids.is_empty() { return Some(Self::EMPTY); }
        if pool.len().checked_add(ids.len())? >= u32::MAX as usize { return None; }
        let span = Self { off: pool.len() as u32, len: ids.len() as u32 };
        pool.extend(ids.iter().copied().map(Into::<T>::into));
        Some(span)
    }

    fn slice<T>(self, pool: &[T]) -> &[T] {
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

/// The immutable part of a symbol needed by the reference walk. A worker
/// can assemble the five sets without borrowing the owner's symbol table.
#[derive(Clone, Copy)]
pub(super) enum SymbolRef { Thunk(u32), Data(u32), Static(u32), Note(u32) }

impl SymbolRef {
    pub(super) fn of(id: u32, syms: &crate::syms::Syms) -> Option<Self> {
        use crate::syms::SymKind;
        Some(match syms.kind_ref(id)? {
            SymKind::Thunk(c) => Self::Thunk(*c),
            SymKind::Data(i) => Self::Data(*i),
            // O3 can remove the trait object but keep its made-cell write.
            // Linking that cell reconstructs the whole table, including its thunks.
            SymKind::Made(v) => match syms.kind_ref(*v)? {
                SymKind::Data(i) => Self::Data(*i),
                _ => return None,
            },
            SymKind::Static(d) | SymKind::StaticAddr(d) | SymKind::ThreadLocal(d) => Self::Static(d.0),
            SymKind::Note(_) => Self::Note(id),
            _ => return None,
        })
    }

    pub(super) fn record(self, refs: &mut RefList) {
        match self {
            Self::Thunk(c) => refs.slot(c, true),
            Self::Data(i) => refs.data.push(i),
            Self::Static(d) => refs.statics.push(d),
            Self::Note(id) => refs.notes.push(id),
        }
    }
}

impl RefList {
    pub(crate) fn reloc(&mut self, target: relax_backend::rir::Reloc, syms: &crate::syms::Syms) {
        use relax_backend::rir::Reloc;
        match target {
            Reloc::Call(c) | Reloc::Body(c) | Reloc::Slot(c) => self.slot(c, false),
            Reloc::Thunk(c) => self.slot(c, true),
            Reloc::Sym(s) => self.sym_ref(s.id, syms),
            _ => {}
        }
    }

    /// A relocation naming slot `c` (`taken`: as a callable address).
    pub(crate) fn slot(&mut self, c: u32, taken: bool) {
        self.slots.push(c);
        if taken {
            self.taken.push(c);
        }
    }

    /// A relocation naming a symbol, including the vtable behind its made cell.
    pub(crate) fn sym_ref(&mut self, id: u32, syms: &crate::syms::Syms) {
        if let Some(target) = SymbolRef::of(id, syms) { target.record(self); }
    }

    /// Append the five sorted sets and keep the scratch buffers for the next
    /// body. Leave every set available for an out-of-line record on overflow.
    pub(crate) fn append_to(&mut self, ids: &mut Vec<u32>) -> Option<RefsMeta> {
        let start = ids.len();
        let mut end = start;
        let mut ends = [0; 4];
        let mut parts = [&mut self.slots, &mut self.taken, &mut self.data, &mut self.statics, &mut self.notes];
        for (k, part) in parts.iter_mut().enumerate() {
            if k > 0 { ends[k - 1] = (end - start) as u32; }
            part.sort_unstable();
            part.dedup();
            end = end.checked_add(part.len()).filter(|&n| n < u32::MAX as usize)?;
        }
        ids.reserve(end - start);
        for part in parts { ids.append(part); }
        let len = (end - start) as u32;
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
        let mut l = RefList::default();
        for r in relocs { l.reloc(r.target, &u.syms); }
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

type BodyDigest = (Option<std::sync::Arc<crate::gate::CodeDigest>>, crate::gate::DigestOrigin);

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
    /// the callees an O3 body inlined (fresh or from the cache), by code start: an inlined frame
    /// names its fn, `versions` its inliners
    inlined_spans: Vec<Span>,
    inlined_pool: Vec<Callee>,
    inlined_unindexed: crate::fxhash::HashMap<u64, Box<[Callee]>>,
    /// One digest and its install path per body. An interpreter redirect
    /// can have a digest without an entry in the native address index.
    digests: Vec<Option<BodyDigest>>,
    digests_unindexed: crate::fxhash::HashMap<u64, BodyDigest>,
    /// what each code body references, by code start, recorded at its install whatever made it
    /// (a build, the disk cache, the startup image, a forwarder): the real-time walk reads these
    refs_meta: Vec<RefsMeta>,
    refs_pool: Vec<u32>,
    refs_unindexed: crate::fxhash::HashMap<u64, CodeRefs>,
    /// unwind info (callee-saved register saves, frame size, landing stubs) by function start
    unwind: Vec<Option<UnwindInfo>>,
    /// A joined body has one index entry but two unwind starts.
    part_unwind: crate::fxhash::HashMap<u64, UnwindInfo>,
    /// (owner start, part offset), sorted by owner. A joined body has one index entry.
    pub(super) parts: Vec<(u64, u32)>,
    /// unwind trailers of code installed from the startup image, read in place there (code
    /// start, trailer address, length and optional checksum; ascending): parsed when a frame
    /// of that code unwinds. `image_keeps` pins every contributing mapping.
    pub(super) image_unwind: Vec<(u64, u64, u32, Option<SnapshotCrc>)>,
    pub(super) image_keeps: Vec<std::sync::Arc<PcFiles>>,
    /// glue that calls out with a frame record (lazy and hot entries, `enter`, the TLS slow path,
    /// register-block trampolines): (start, len, fp - sp at its call, name)
    pub(super) glue: Vec<(u64, u32, u32, &'static str)>,
    /// the code starts of twins' bodies (a sandboxed module's code, `FnKey::Sandbox`): an unwind
    /// cut at a module's edge walks past their landings (unwind_walk)
    pub(super) twins: crate::fxhash::HashSet<u64>,
    /// The slabs the unit was started from. Their bodies are in none of the lists above.
    pub(super) slab: Option<super::slab_load::Hold>,
}

impl CodeTables {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn install_body<T: Copy + Into<Callee>>(
        &mut self, at: u64, len: u32, id: u32, unwind: Option<UnwindInfo>,
        part: Option<(u32, UnwindInfo)>, kind: CodeKind, twin: bool, inlined: Option<&[T]>,
        digest: Option<BodyDigest>, refs: Option<CodeRefs>, installed_ms: u32,
    ) {
        self.add_at(at, len, id, unwind, part, kind, twin, installed_ms);
        if let Some(inlined) = inlined { self.note_inlined(at, inlined); }
        if let Some((digest, origin)) = digest { self.note_digest(at, digest, origin); }
        if let Some(refs) = refs { self.note_refs(at, refs); }
    }

    #[cfg(test)]
    pub(super) fn add(&mut self, at: u64, len: u32, id: u32, unwind: Option<UnwindInfo>, part: Option<(u32, UnwindInfo)>, kind: CodeKind, twin: bool) {
        self.add_at(at, len, id, unwind, part, kind, twin, crate::clock::ms_since_start() as u32);
    }

    fn add_at(&mut self, at: u64, len: u32, id: u32, unwind: Option<UnwindInfo>,
        part: Option<(u32, UnwindInfo)>, kind: CodeKind, twin: bool, installed_ms: u32) {
        // identity state (panics and faults walk it): the tables are the program's
        let _k = crate::zone_alloc::kept();
        if twin {
            self.twins.insert(at);
        }
        if let Some((off, i)) = part {
            self.part_unwind.insert(at + off as u64, i.clone());
            self.note_part(at, off);
        }
        let install = (self.next_install, installed_ms);
        self.next_install += 1;
        let k = self.insertion_point(at);
        self.insert_entry(k, (at, len, id), kind, install, RefsMeta::ABSENT, Span::ABSENT);
        self.unwind[k] = unwind.clone();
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
        // Equal starts insert newest first. Only a unique tail can skip the search.
        let n = self.index.len();
        if n != 0 && self.index[n - 1].0 == at && (n == 1 || self.index[n - 2].0 < at) {
            return Some(n - 1);
        }
        let k = self.index.partition_point(|x| x.0 < at);
        self.index.get(k).filter(|x| x.0 == at).map(|_| k)
    }

    fn insert_entry(&mut self, k: usize, entry: (u64, u32, u32), kind: CodeKind, install: (u32, u32), refs: RefsMeta, inlined: Span) {
        let digest = self.digests_unindexed.remove(&entry.0);
        if k == self.index.len() {
            self.digests.push(digest);
            self.unwind.push(None);
            self.index.push(entry);
            self.kinds.push(kind.pack());
            self.installs.push(install);
            self.refs_meta.push(refs);
            self.inlined_spans.push(inlined);
        } else {
            self.digests.insert(k, digest);
            self.unwind.insert(k, None);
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
        self.slab.as_ref().and_then(|s| s.frame_range_at(pc)).map_or(start, |f| f.start)
    }

    /// The small second install should fit after the first without doubling the kept arrays.
    fn reserve_batch<T>(v: &mut Vec<T>, add: usize, min_spare: usize) {
        if v.capacity() - v.len() < add {
            v.reserve_exact(add + (add / 16).max(min_spare));
        }
    }

    /// If the whole batch cannot use u32 offsets, reserve only as individual spans fit.
    fn reserve_batch_pool<T>(pool: &mut Vec<T>, add: usize) -> bool {
        if !pool.len().checked_add(add).is_some_and(|end| end < u32::MAX as usize) { return false; }
        Self::reserve_batch(pool, add, 4096);
        true
    }

    pub(crate) fn reserve_prelinked(&mut self, n: usize, trailers: usize) {
        let _k = crate::zone_alloc::kept();
        Self::reserve_batch(&mut self.index, n, 1024);
        Self::reserve_batch(&mut self.kinds, n, 1024);
        Self::reserve_batch(&mut self.installs, n, 1024);
        Self::reserve_batch(&mut self.digests, n, 1024);
        Self::reserve_batch(&mut self.unwind, n, 1024);
        Self::reserve_batch(&mut self.refs_meta, n, 1024);
        Self::reserve_batch(&mut self.inlined_spans, n, 1024);
        Self::reserve_batch(&mut self.image_unwind, trailers, 1024);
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
        self.reserve_prelinked(n, trailers);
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
                    None => { self.inlined_unindexed.insert(s.at, ids.iter().copied().map(Callee::from_slot).collect()); Span::ABSENT }
                }
            } else {
                Span::ABSENT
            };
            self.insert_entry(k, (s.at, s.len, s.id), super::startup::image_code_kind(s),
                (base_seq + img_idx as u32, now_ms), m, inlined);
            if !batch.sandbox_free && matches!(*fns[s.id as usize].key(), FnKey::Sandbox(_)) { self.twins.insert(s.at); }
            if batch.pre_split_trailers {
                if !s.trailer.is_empty() {
                    self.add_image_unwind_in_kept(s.at, s.trailer, s.trailer_crc32);
                }
                if let Some((off, bytes)) = s.part_trailer {
                    self.add_image_unwind_in_kept(s.at + u64::from(off), bytes, s.part_trailer_crc32);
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
            _ => self.slab.as_ref().and_then(|s| s.kind_at(start)).unwrap_or_default(),
        }
    }

    /// The callees inlined by the body at `start`: bodies built in this run (from their RIR,
    /// O3 bodies from their own list), or O3 bodies linked from the cache or startup image.
    /// An empty record means the body inlined nothing. Other linked code has no record.
    pub(crate) fn inlined_at(&self, start: u64) -> Option<&[Callee]> {
        if let Some(span) = self.index_of(start).map(|k| self.inlined_spans[k]).filter(|s| s.is_present()) {
            return Some(span.slice(&self.inlined_pool));
        }
        self.inlined_unindexed.get(&start).map(|b| &b[..])
    }

    pub(crate) fn note_inlined<T: Copy + Into<Callee>>(&mut self, start: u64, inlined: &[T]) {
        let _k = crate::zone_alloc::kept();
        if let Some(k) = self.index_of(start) {
            self.set_inlined(k, start, inlined);
        } else {
            self.inlined_unindexed.insert(start, inlined.iter().copied().map(Into::into).collect());
        }
    }

    fn set_inlined<T: Copy + Into<Callee>>(&mut self, k: usize, start: u64, inlined: &[T]) {
        self.inlined_spans[k] = match Span::append(&mut self.inlined_pool, inlined) {
            Some(span) => { self.inlined_unindexed.remove(&start); span }
            None => { self.inlined_unindexed.insert(start, inlined.iter().copied().map(Into::into).collect()); Span::ABSENT }
        };
    }

    pub(super) fn unwind_at(&self, base: u64) -> Option<&UnwindInfo> {
        self.index_of(base).and_then(|i| self.unwind[i].as_ref()).or_else(|| self.part_unwind.get(&base))
    }

    #[cfg(test)]
    pub(crate) fn unwind_starts(&self) -> impl Iterator<Item = u64> + '_ {
        self.index.iter().zip(&self.unwind).filter_map(|(e, u)| u.as_ref().map(|_| e.0))
            .chain(self.part_unwind.keys().copied())
    }

    fn digest_entry(&self, start: u64) -> Option<&BodyDigest> {
        match self.index_of(start) {
            Some(i) => self.digests[i].as_ref(),
            None => self.digests_unindexed.get(&start),
        }
    }

    fn digest_entries(&self) -> impl Iterator<Item = (u64, &BodyDigest)> {
        self.index.iter().zip(&self.digests).filter_map(|(e, d)| Some((e.0, d.as_ref()?)))
            .chain(self.digests_unindexed.iter().map(|(&at, d)| (at, d)))
    }

    pub(crate) fn digest_at(&self, start: u64) -> Option<std::sync::Arc<crate::gate::CodeDigest>> {
        self.digest_entry(start)?.0.clone()
    }

    pub(crate) fn digest_origin_at(&self, start: u64) -> Option<crate::gate::DigestOrigin> {
        Some(self.digest_entry(start)?.1)
    }

    pub(super) fn note_digest(&mut self, start: u64, d: Option<std::sync::Arc<crate::gate::CodeDigest>>, origin: crate::gate::DigestOrigin) {
        if crate::gate::keeping() { self.store_digest(start, (d, origin)); }
    }

    pub(super) fn store_digest(&mut self, start: u64, entry: BodyDigest) {
        if let Some(i) = self.index_of(start) {
            self.digests[i] = Some(entry);
        } else {
            let _k = crate::zone_alloc::kept();
            self.digests_unindexed.insert(start, entry);
        }
    }

    /// Keep code and unwind data for retired frames. Only active and
    /// rollback bodies still need their digest and install path.
    pub(crate) fn retire_superseded(&mut self, active_starts: &crate::fxhash::HashSet<u64>) -> (usize, usize) {
        let (mut n, mut bytes) = (0usize, 0usize);
        let mut retire = |at: &u64, entry: &BodyDigest| {
            if active_starts.contains(at) { return false; }
            n += 1;
            if let Some(d) = &entry.0 {
                n += 1;
                if std::sync::Arc::strong_count(d) == 1 {
                    bytes += std::mem::size_of::<crate::gate::CodeDigest>() + d.heap_bytes();
                }
            }
            true
        };
        for (body, entry) in self.index.iter().zip(&mut self.digests) {
            if entry.as_ref().is_some_and(|d| retire(&body.0, d)) { *entry = None; }
        }
        self.digests_unindexed.retain(|at, d| !retire(at, d));
        (n, bytes)
    }

    pub(crate) fn digest_counts(&self) -> (usize, usize) {
        self.digest_entries().fold((0, 0), |(n, paths), (_, d)| (n + usize::from(d.0.is_some()), paths + 1))
    }

    pub(crate) fn taken_digest_starts(&self) -> Vec<u64> {
        self.digest_entries().filter_map(|(at, d)| d.0.as_ref()?.holds_taken().then_some(at)).collect()
    }

    pub(crate) fn replace_digest(&mut self, start: u64, d: std::sync::Arc<crate::gate::CodeDigest>) {
        let entry = match self.index_of(start) {
            Some(i) => self.digests[i].as_mut(),
            None => self.digests_unindexed.get_mut(&start),
        };
        if let Some((Some(old), _)) = entry { *old = d; }
    }

    #[cfg(test)]
    pub(crate) fn set_digest(&mut self, start: u64, d: std::sync::Arc<crate::gate::CodeDigest>, origin: crate::gate::DigestOrigin) {
        self.store_digest(start, (Some(d), origin));
    }

    /// memory report (RELAX_MEM_REPORT): the side tables by code start
    pub(crate) fn mem_lines(&self) -> Vec<(String, u64)> {
        use std::mem::size_of;
        fn table<V>(m: &crate::fxhash::HashMap<u64, V>) -> usize { m.capacity() * (size_of::<(u64, V)>() + 1) }
        let inlined = self.inlined_spans.capacity() * size_of::<Span>() + self.inlined_pool.capacity() * 4
            + table(&self.inlined_unindexed) + self.inlined_unindexed.values().map(|v| v.len() * 4).sum::<usize>();
        let (count, paths) = self.digest_counts();
        let held = || self.digest_entries().filter_map(|(_, d)| d.0.as_ref());
        let digests = self.digests.capacity() * size_of::<Option<BodyDigest>>() + table(&self.digests_unindexed)
            + held().map(|d| size_of::<crate::gate::CodeDigest>() + 16 + d.heap_bytes()).sum::<usize>();
        let taken = held().filter(|d| d.holds_taken()).count();
        let refs = self.refs_meta.capacity() * size_of::<RefsMeta>() + self.refs_pool.capacity() * 4
            + table(&self.refs_unindexed) + self.refs_unindexed.values().map(|r| r.ids.len() * 4).sum::<usize>();
        let infos = || self.unwind.iter().flatten().chain(self.part_unwind.values());
        let unwind = self.unwind.capacity() * size_of::<Option<UnwindInfo>>() + table(&self.part_unwind)
            + infos().map(|i| i.saved.len() * 4 + (i.pads.len() + i.staged.len()) * 8).sum::<usize>();
        vec![
            (format!("code tables: inlined callees by code start ({})", self.inlined_spans.iter().filter(|s| s.is_present()).count() + self.inlined_unindexed.len()), inlined as u64),
            (format!("code tables: digests ({count} of {paths} install paths, {taken} as taken at lowering)"), digests as u64),
            (format!("code tables: references ({})", self.refs_meta.iter().filter(|m| m.is_present()).count() + self.refs_unindexed.len()), refs as u64),
            (format!("code tables: unwind info ({})", infos().count()), unwind as u64),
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

    /// Record the checked pool edges directly in the resident PC table.
    pub(super) fn note_pool_refs(&mut self, start: u64, refs: &mut RefList) {
        let _k = crate::zone_alloc::kept();
        if let Some(k) = self.index_of(start) {
            if let Some(meta) = refs.append_to(&mut self.refs_pool) {
                self.refs_meta[k] = meta;
                self.refs_unindexed.remove(&start);
                return;
            }
        }
        self.note_refs(start, CodeRefs::new(std::mem::take(refs)));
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
            self.add_image_unwind_in_kept(at, host, None);
            if let Some((off, p)) = part {
                self.add_image_unwind_in_kept(at + off as u64, p, None);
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

    pub(crate) fn attach_snapshot_deps(&mut self, start: u64, refs: RefList, inlined: Option<&[u32]>) {
        self.note_refs(start, CodeRefs::new(refs));
        if let Some(ids) = inlined { self.note_inlined(start, ids); }
    }

    fn add_image_unwind_in_kept(&mut self, at: u64, trailer: &'static [u8], checksum: Option<u32>) {
        let e = (at, trailer.as_ptr() as u64, trailer.len() as u32, checksum.map(SnapshotCrc::new));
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
        k.checked_sub(1).map(|k| self.index[k]).filter(|e| pc < e.0 + e.1 as u64)
            .or_else(|| self.slab.as_ref()?.entry_at(pc))
    }

    pub fn slot_at(&self, pc: u64) -> Option<u32> {
        self.entry_at(pc).map(|e| e.2)
    }

    /// The slot whose entry pad (`EntryPad`) holds `pc`.
    pub fn entry_pad_at(&self, pc: u64) -> Option<u32> { self.padded_at(pc).map(|e| e.2) }

    /// The code body whose entry pad holds `pc`, as `entry_at` gives it.
    pub(crate) fn padded_at(&self, pc: u64) -> Option<(u64, u32, u32)> {
        if let Some(body) = self.slab.as_ref().and_then(|s| { let id = s.entry_pad_at(pc)?; s.body_with_len(id).map(|(at, len)| (at, len, id)) }) { return Some(body); }
        let k = self.index.partition_point(|x| x.0 <= pc);
        let &(body, len, id) = self.index.get(k)?;
        (body - pc <= heads::SIZE && EntryPad::of(body, id).is_some()).then_some((body, len, id))
    }

    /// The bounds [lo, hi) of the function or glue holding `pc` (a joined body's part on its own).
    pub(crate) fn code_bounds(&self, pc: u64) -> Option<(u64, u64)> {
        if let Some(f) = self.slab.as_ref().and_then(|s| s.frame_range_at(pc)) { return Some((f.start, f.end)); }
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
            let info = match self.unwind_at(base) {
                Some(i) => i.fp_from_sp(off, sp),
                None => self.slab_frame_at(pc).or_else(|| self.image_unwind_at(base)).ok_or("its code has no unwind info")?.fp_from_sp(off, sp),
            };
            return Ok(info);
        }
        self.glue_at(pc).map(|(frame, _)| sp + frame as u64).ok_or("its code has no frame size (glue without a frame record)")
    }

    /// How far the frame pointer of the slab frame whose call returns to `ret` is above its stack
    /// pointer there. It allocates nothing: a signal handler asks.
    pub(super) fn slab_frame_distance(&self, ret: u64) -> Option<u64> { self.slab.as_ref()?.frame_distance(ret) }

    pub(super) fn saved_regs_at(&self, pc: u64) -> Option<(u64, Vec<u32>)> {
        let (start, _, _) = self.entry_at(pc)?;
        let base = self.function_base(start, pc);
        match self.unwind_at(base) {
            Some(i) => Some((base, i.saved.to_vec())),
            None => self.slab_frame_at(pc).or_else(|| self.image_unwind_at(base)).map(|i| (base, i.saved.into_vec())),
        }
    }

    /// Where the slab body of slot `id` is, with its entry pad, and the body's length.
    pub(super) fn slab_extent(&self, id: u32) -> Option<(u64, u64, u32)> {
        let slab = self.slab.as_ref()?;
        let (at, len) = slab.body_with_len(id)?;
        Some((slab.pad(id).unwrap_or(at), at, len))
    }

    /// The unwind info of the slab frame whose call `pc` is in.
    pub(super) fn slab_frame_at(&self, pc: u64) -> Option<UnwindInfo> { Some(self.slab.as_ref()?.frame_at(pc)?.1) }

    /// The unwind info of the startup image code at `start` (its trailer, parsed now).
    pub(super) fn image_unwind_at(&self, start: u64) -> Option<relax_backend::rir::UnwindInfo> {
        let k = self.image_unwind.partition_point(|x| x.0 < start);
        let &(at, t, n, ref checksum) = self.image_unwind.get(k)?;
        if at != start {
            return None;
        }
        if let Some(check) = checksum {
            let bytes = unsafe { std::slice::from_raw_parts(t as *const u8, n as usize) };
            if !check.valid(bytes) { return None; }
        }
        unsafe { relax_backend::rir::read_unwind_info(t, n as u64) }
    }

    /// Registers one published pool batch that occupies [span.0, span.1): its bodies' code ranges,
    /// kinds and owned unwind records (a joined body's part too) and its glue frames. Fresh code
    /// memory holds no registered range, so each list takes the batch as one run in address order:
    /// one rotation per list, never an insertion per body. Every allocation comes before the first
    /// change, so an error changes nothing. Earlier versions' entries stay until the unit goes.
    pub(super) fn add_pool_batch(&mut self, span: (u64, u64), bodies: Vec<PoolEntry<'_>>, glue: &[(u64, u32, u32, &'static str)], installed_ms: u32) -> Result<(), &'static str> {
        let (lo, hi) = span;
        let ordered = |a: (u64, u32), b: u64| a.0.checked_add(u64::from(a.1)).is_some_and(|end| end <= b);
        let k = self.index.partition_point(|x| x.0 < lo);
        let g = self.glue.partition_point(|x| x.0 < lo);
        let p = self.parts.partition_point(|x| x.0 < lo);
        let overlaps = k.checked_sub(1).is_some_and(|j| !ordered((self.index[j].0, self.index[j].1), lo))
            || self.index.get(k).is_some_and(|x| x.0 < hi)
            || g.checked_sub(1).is_some_and(|j| !ordered((self.glue[j].0, self.glue[j].1), lo))
            || self.glue.get(g).is_some_and(|x| x.0 < hi)
            || self.parts.get(p).is_some_and(|x| x.0 < hi);
        if overlaps {
            return Err("a registered code range overlaps the batch");
        }
        let m = bodies.len();
        let (mut parts, mut twins, mut refs, mut inlined) = (0, 0, 0, 0);
        for body in &bodies {
            parts += usize::from(body.part.is_some());
            twins += usize::from(body.twin);
            if let Some((r, callees)) = &body.edges {
                refs += r.ids.len();
                inlined += callees.len();
            }
        }
        let seq = self.next_install;
        let next = u32::try_from(m).ok().and_then(|m| seq.checked_add(m)).ok_or("install numbers are exhausted")?;
        // identity state (panics and faults walk it): the tables are the program's
        let _k = crate::zone_alloc::kept();
        let full = |_| "no memory for the batch's entries";
        self.index.try_reserve(m).map_err(full)?;
        self.kinds.try_reserve(m).map_err(full)?;
        self.installs.try_reserve(m).map_err(full)?;
        self.digests.try_reserve(m).map_err(full)?;
        self.unwind.try_reserve(m).map_err(full)?;
        self.refs_meta.try_reserve(m).map_err(full)?;
        self.inlined_spans.try_reserve(m).map_err(full)?;
        self.parts.try_reserve(parts).map_err(full)?;
        self.part_unwind.try_reserve(parts).map_err(full)?;
        self.twins.try_reserve(twins).map_err(full)?;
        self.glue.try_reserve(glue.len()).map_err(full)?;
        Self::reserve_batch_pool(&mut self.refs_pool, refs);
        Self::reserve_batch_pool(&mut self.inlined_pool, inlined);
        self.next_install = next;
        for (j, b) in bodies.into_iter().enumerate() {
            if b.twin {
                self.twins.insert(b.at);
            }
            if let Some((off, part)) = b.part {
                self.part_unwind.insert(b.at + u64::from(off), part);
                self.parts.push((b.at, off));
            }
            let digest = if self.digests_unindexed.is_empty() { None } else { self.digests_unindexed.remove(&b.at) };
            self.digests.push(digest);
            self.index.push((b.at, b.len, b.id));
            self.kinds.push(b.kind.pack());
            self.installs.push((seq + j as u32, installed_ms));
            self.unwind.push(Some(b.unwind));
            self.refs_meta.push(RefsMeta::ABSENT);
            self.inlined_spans.push(Span::ABSENT);
            if let Some((refs, inlined)) = b.edges {
                let k = self.index.len() - 1;
                self.set_refs(k, b.at, refs);
                self.set_inlined(k, b.at, inlined);
            }
        }
        self.glue.extend_from_slice(glue);
        self.index[k..].rotate_right(m);
        self.kinds[k..].rotate_right(m);
        self.installs[k..].rotate_right(m);
        self.digests[k..].rotate_right(m);
        self.unwind[k..].rotate_right(m);
        self.refs_meta[k..].rotate_right(m);
        self.inlined_spans[k..].rotate_right(m);
        self.parts[p..].rotate_right(parts);
        self.glue[g..].rotate_right(glue.len());
        Ok(())
    }
}

/// One body of a published pool batch for the code tables (`publish_pool_batch`): its final
/// range, slot and kind, and owned copies of its unwind records (a joined body's part with its
/// offset), never views of the bytes it was loaded from.
pub(super) struct PoolEntry<'a> {
    pub(super) at: u64,
    pub(super) len: u32,
    pub(super) id: u32,
    pub(super) kind: CodeKind,
    pub(super) twin: bool,
    pub(super) unwind: UnwindInfo,
    pub(super) part: Option<(u32, UnwindInfo)>,
    pub(super) edges: Option<(CodeRefs, &'a [u32])>,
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

/// The instruction set of the code this process runs.
#[cfg(target_arch = "aarch64")]
const HOST_ARCH: relax_backend::asm::TargetArch = relax_backend::asm::TargetArch::Arm64;
#[cfg(not(target_arch = "aarch64"))]
const HOST_ARCH: relax_backend::asm::TargetArch = relax_backend::asm::TargetArch::X64;

/// What one piece of a pool batch is to the code tables.
#[derive(Clone, Copy, Debug)]
pub enum PoolCodeKind {
    /// A slot's body. Its unlinked bytes end in its unwind trailer (a joined body's two), which must
    /// describe its code: the tables index the body and keep owned copies of its records.
    Body { id: u32, kind: CodeKind, twin: bool },
    /// Glue that calls out with a frame record (`frame`: fp - sp at its call): the tables keep it.
    Glue { frame: u32, name: &'static str },
    /// Code no frame stays in (a thunk, a stub, a wrapper that tail-calls): no table entry.
    Jump,
}

/// One unlinked piece of a pool batch: its bytes, relocations and what their locals are bound to.
#[derive(Clone, Copy, Debug)]
pub struct PoolCode<'a> {
    pub kind: PoolCodeKind,
    pub code: &'a [u8],
    pub relocs: &'a [relax_pool_wire::WireReloc],
    pub binds: &'a [pool_layout::Bind],
    pub align: u64,
    pub group: Option<u32>,
}

/// Where `publish_pool_batch` puts a batch's code.
#[derive(Clone, Copy, Debug)]
pub enum PoolTarget<'a> {
    /// A code reservation of its own, held by the result and given back on any error.
    Reserve,
    /// A subrange of a region the caller owns (a unit's code window, `Unit::pool_window`), bumped
    /// from `next` up to `end` and counted in `used`. Every batch shares the region's one OS code
    /// mapping and the bounds the fault handler, watchdog, sampler and unwinder already know. The
    /// region keeps the memory: code only grows, and a refused batch leaves its subrange unnamed.
    /// `seal`: the region is a sealed band (`Unit::sealed_window`): the batch takes whole pages
    /// of it where pages are what seals (`os::mem::Seal::Pages`), and is published by
    /// `os::mem::seal_and_sync_code_pages`, so a slot's thunk head may branch straight to it.
    Window { next: &'a AtomicU64, end: u64, used: &'a AtomicU64, seal: bool },
}

/// A batch for `publish_pool_batch`, with the receiver's singleton targets.
#[derive(Clone, Copy, Debug)]
pub struct PoolBatch<'a> {
    pub code: &'a [PoolCode<'a>],
    pub target: PoolTarget<'a>,
    pub tls_key: Option<crate::cache::pool_reloc::Key>,
    pub tls_slow: Option<u64>,
    pub resume: Option<u64>,
    /// Pages of their own for each revocable group (`pool_layout::LayoutRequest::separate_groups`).
    pub separate_groups: Option<u64>,
    /// The batch relies on W^X (no page writable and executable at once): refused where the host
    /// cannot give it.
    pub strict_wx: bool,
    /// Validation and fill workers: each writes its own disjoint range.
    pub workers: usize,
}

impl PoolBatch<'_> {
    /// Bytes of the entry pad before each piece (`EntryPad`): sealed batches have them.
    fn entry_pads(&self) -> u64 {
        if matches!(self.target, PoolTarget::Window { seal: true, .. }) { heads::PAD_LEAD } else { 0 }
    }
}

/// The code words the runtime turns while cores run them: thunk heads and entry pads. Each is one
/// aligned word that one store replaces, so a core runs the old or the new instruction.
#[cfg(target_arch = "aarch64")]
pub(super) mod heads {
    use super::*;

    pub(crate) type Word = u32;
    /// The field of a direct call or tail call.
    pub(crate) const CALL: relax_pool_wire::RelocField = relax_pool_wire::RelocField::A64Branch26;
    /// Bytes of an entry pad's instruction, right before the body.
    pub(crate) const SIZE: u64 = 4;
    /// ... and with the slot that owns it, in the word before it.
    pub(crate) const PAD_LEAD: u64 = x64::ENTRY_PAD_SIZE;
    pub(crate) const OPEN: Word = x64::ENTRY_PAD_OPEN;

    pub(crate) fn entry_pad(owner: u32) -> [u8; PAD_LEAD as usize] { x64::entry_pad(owner) }

    /// # Safety
    /// `at` is an aligned word of published code.
    pub(crate) unsafe fn read(at: u64) -> Word { std::ptr::read_volatile(at as *const Word) }

    /// # Safety
    /// `at` is a thunk's head or an entry pad of live code memory, and `w` one of its words.
    pub(crate) unsafe fn patch(at: u64, w: Word) { os::mem::patch_code_u32(at, w) }

    /// `patch`, the instruction cache not told.
    ///
    /// # Safety
    /// As for `patch`.
    pub(crate) unsafe fn store(at: u64, w: Word) {
        (*(os::mem::code_alias(at, 4) as *const std::sync::atomic::AtomicU32)).store(w, Ordering::Release)
    }

    pub(crate) fn may_be_direct(_head: Word) -> bool { true }

    /// The table-word head of slot `id`'s thunk. None: the thunk has no head to turn (an entry
    /// wrapper, `immutable_thunk`).
    pub(crate) fn table(slots: &relax_backend::rir::SlotTable, id: u32) -> Option<Word> {
        // SAFETY: a published thunk is readable code for the Unit's lifetime.
        x64::is_thunk_head(unsafe { read(slots.thunk(id)) }).then_some(x64::THUNK_HEAD_TABLE)
    }

    /// A branch at `at` to `target`, if in reach.
    pub(crate) fn jump(at: u64, target: u64) -> Option<Word> {
        Some(x64::thunk_head(at, target)).filter(|&w| w != x64::THUNK_HEAD_TABLE)
    }

    /// The head of the thunk at `at` straight to `target`, if in reach.
    pub(crate) fn direct(at: u64, target: u64, _table: Word) -> Option<Word> { jump(at, target) }

    pub(crate) fn is_jump(w: Word) -> bool { x64::is_thunk_head(w) }
}

/// The code words the runtime turns while cores run them: thunk heads and entry pads. Each is one
/// aligned quadword that one store replaces, so a core fetches the old or the new one.
///
/// A pool thunk is `x64::immutable_thunk`: a load of the body word's address into r11, then a jump
/// through it. Its head is its first quadword. `direct` replaces the first five bytes with `jmp
/// rel32` and keeps the other three: the load is longer than five bytes, so no instruction starts in
/// them, and a core that ran the load finds the same jump behind it whichever head is there now.
#[cfg(not(target_arch = "aarch64"))]
pub(super) mod heads {
    use super::*;

    pub(crate) type Word = u64;
    /// The field of a direct call or tail call.
    pub(crate) const CALL: relax_pool_wire::RelocField = relax_pool_wire::RelocField::X64Branch32;
    /// Bytes of an entry pad's instruction, right before the body.
    pub(crate) const SIZE: u64 = 8;
    /// ... and with the slot that owns it, in the 4 bytes before it.
    pub(crate) const PAD_LEAD: u64 = 12;
    /// `nop dword [rax + rax + 0]`
    pub(crate) const OPEN: Word = u64::from_le_bytes([0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0]);
    /// What a `jmp rel32` takes of a word.
    const JUMP: Word = (1 << 40) - 1;

    /// The `PAD_LEAD` bytes before a body of slot `owner`, its pad open.
    pub(crate) fn entry_pad(owner: u32) -> [u8; PAD_LEAD as usize] {
        let mut b = [0; PAD_LEAD as usize];
        b[..4].copy_from_slice(&owner.to_le_bytes());
        b[4..].copy_from_slice(&OPEN.to_le_bytes());
        b
    }

    /// # Safety
    /// `at` is an aligned word of published code.
    pub(crate) unsafe fn read(at: u64) -> Word { std::ptr::read_volatile(at as *const Word) }

    /// # Safety
    /// `at` is a thunk's head or an entry pad of live code memory, and `w` one of its words.
    pub(crate) unsafe fn patch(at: u64, w: Word) { os::mem::patch_code_u64(at, w) }

    /// `patch`: x86-64 has no instruction cache to tell.
    ///
    /// # Safety
    /// As for `patch`.
    pub(crate) unsafe fn store(at: u64, w: Word) { patch(at, w) }

    pub(crate) fn may_be_direct(head: Word) -> bool { is_jump(head) }

    /// The table-word head of slot `id`'s thunk. None: the thunk is not one that loads the slot's
    /// body word (it goes to an entry wrapper that marks the slot), or loads it with an
    /// instruction this does not know to be longer than a jump, and is never turned.
    pub(crate) fn table(slots: &relax_backend::rir::SlotTable, id: u32) -> Option<Word> {
        const WORDS: usize = THUNK_SIZE / 8;
        static BUILT: std::sync::OnceLock<Option<([u8; THUNK_SIZE], usize)>> = std::sync::OnceLock::new();
        let (mut built, word) = (*BUILT.get_or_init(|| {
            use relax_backend::rir::{Reloc, RelocKind};
            let (code, field) = x64::immutable_thunk(Reloc::Body(0), x64::DispatchForm::Pool);
            // mov r11, [rip + disp32] (7 bytes) or movabs r11, imm64 (10)
            let known = code.starts_with(&[0x4c, 0x8b, 0x1d]) || code.starts_with(&[0x49, 0xbb]);
            (known && field.kind == RelocKind::Pool64).then_some((code, field.at as usize))
        }))?;
        built[word..word + 8].copy_from_slice(&slots.body(id).to_le_bytes());
        let built: [Word; WORDS] = std::array::from_fn(|i| Word::from_le_bytes(built[i * 8..i * 8 + 8].try_into().unwrap()));
        let at = slots.thunk(id);
        // SAFETY: a published thunk is `THUNK_SIZE` aligned, readable bytes for the Unit's lifetime.
        let now: [Word; WORDS] = std::array::from_fn(|i| unsafe { read(at + i as u64 * 8) });
        let head = now[0] == built[0] || is_jump(now[0]) && now[0] & !JUMP == built[0] & !JUMP;
        (head && now[1..] == built[1..]).then_some(built[0])
    }

    /// `jmp rel32` at `at` to `target` and three `int3`, if in reach.
    pub(crate) fn jump(at: u64, target: u64) -> Option<Word> {
        let d = target.wrapping_sub(at.wrapping_add(5)) as i64;
        (target != 0 && i32::try_from(d).is_ok()).then(|| x64::thunk_head(at, target))
    }

    /// The head of the thunk at `at` straight to `target`, if in reach.
    pub(crate) fn direct(at: u64, target: u64, table: Word) -> Option<Word> {
        jump(at, target).map(|w| w & JUMP | table & !JUMP)
    }

    pub(crate) fn is_jump(w: Word) -> bool { w as u8 == 0xe9 }
}

/// The entry pad of a sealed body: the word before it, which direct calls linked by `DirectCalls`
/// target. Open (`nop`), it falls into the body; else it branches to its slot's thunk, so those
/// calls go wherever the slot does. The 4 bytes before the pad name that slot, the only one that
/// may turn it: a body several slots share has one pad, and calls of the others keep their
/// thunks. Thunks name the body, never the pad, so the two never form a loop.
/// Pads lie outside their body's range: the code tables and a trap fill leave them alone, and a
/// retired body's pad goes on forwarding.
#[derive(Clone, Copy)]
pub(super) struct EntryPad(u64);

/// Pads turned away from their body so far. While 0, every pad is open as it was written.
static PADS_TURNED: AtomicU64 = AtomicU64::new(0);

impl EntryPad {
    /// The pad of the sealed body at `body`, if it is slot `owner`'s.
    fn of(body: u64, owner: u32) -> Option<Self> {
        let at = body.wrapping_sub(heads::PAD_LEAD);
        if body % heads::SIZE != 0 || !os::mem::sealed_code(body) || !os::mem::sealed_code(at) || super::slab_load::holds(body) { return None; }
        // SAFETY: a slot names only published sealed code, whose batch wrote the owner and the pad before it.
        let named = unsafe { std::ptr::read_volatile(at as *const u32) };
        let pad = Self(body - heads::SIZE);
        (named == owner && (pad.word() == heads::OPEN || heads::is_jump(pad.word()))).then_some(pad)
    }

    fn word(self) -> heads::Word {
        // SAFETY: published, readable code for the Unit's lifetime.
        unsafe { heads::read(self.0) }
    }

    fn set(self, w: heads::Word) {
        if self.word() != w {
            // SAFETY: one aligned word of the Unit's code memory, one instruction in both states.
            // The `nop` and the branch may replace each other while cores execute them.
            unsafe { heads::patch(self.0, w) };
        }
    }

    /// Keeps slot `owner`'s pads in step with its target. The caller holds the slot's claim and
    /// has already turned `thunk` to `to`.
    pub(super) fn follow(owner: u32, thunk: u64, from: u64, to: u64) {
        if from == to { return; }
        super::slab_load::follow(owner, thunk, to);
        if let Some(pad) = Self::of(from, owner) {
            // Out of the thunk's reach no call was linked to it (`DirectCalls::link`).
            if let Some(w) = heads::jump(pad.0, thunk) {
                PADS_TURNED.fetch_add(1, Ordering::Relaxed);
                pad.set(w);
            }
        }
        if PADS_TURNED.load(Ordering::Relaxed) != 0 {
            if let Some(pad) = Self::of(to, owner) { pad.set(heads::OPEN); }
        }
    }
}

/// The direct calls of a prelink and the sealed bodies it installed. Once both are known, each
/// call of an installed body's slot is turned from the slot's thunk to the body's entry pad.
/// Any thread may run a call meanwhile: it goes through the thunk or the pad, both live.
#[derive(Default)]
pub(super) struct DirectCalls {
    /// Per batch: its first address and the offsets of its calls.
    calls: std::sync::Mutex<Vec<(u64, Box<[u32]>)>>,
    /// (slot, body)
    bodies: std::sync::Mutex<Vec<(u32, u64)>>,
}

impl DirectCalls {
    /// The calls in `code`, published as `batch`.
    pub(super) fn note_calls(&self, code: &[PoolCode<'_>], batch: &PublishedPoolBatch) {
        use crate::cache::pool_reloc::Local;
        if !batch.sealed { return; }
        let calls: Box<[u32]> = code.iter().zip(&batch.at).flat_map(|(c, at)| {
            let start = at - batch.base;
            c.relocs.iter().filter(|r| r.role == relax_pool_wire::RelocRole::Call && r.field == heads::CALL
                && matches!(c.binds.get(r.local as usize), Some(pool_layout::Bind::Fixed(Local::Function { .. }))))
                .filter_map(move |r| u32::try_from(start + u64::from(r.off)).ok())
        }).collect();
        if !calls.is_empty() { self.calls.lock().unwrap_or_else(|e| e.into_inner()).push((batch.base, calls)); }
    }

    /// Slot `id` was committed to `body`, code of its own.
    pub(super) fn note_body(&self, id: u32, body: u64) {
        if os::mem::sealed_code(body) {
            self.bodies.lock().unwrap_or_else(|e| e.into_inner()).push((id, body));
        }
    }

    /// Links the calls on up to `workers` threads: (to pads, left on their thunks).
    pub(super) fn link(self, slots: &relax_backend::rir::SlotTable, workers: usize) -> (usize, usize) {
        let calls = self.calls.into_inner().unwrap_or_else(|e| e.into_inner());
        let bodies = self.bodies.into_inner().unwrap_or_else(|e| e.into_inner());
        let share = |n: usize| n.div_ceil(workers.max(1) * 4).max(1);
        let pads: Vec<AtomicU64> = (0..bodies.iter().map(|b| b.0 as usize + 1).max().unwrap_or(0)).map(|_| AtomicU64::new(0)).collect();
        crate::pool::scope(|scope| for part in bodies.chunks(share(bodies.len())) {
            let pads = &pads;
            scope.spawn(move || for &(id, body) in part {
                let pad = body - heads::SIZE;
                // A thunk without a head marks its slot's entries or jumps through the table word
                // alone: every call must pass through it.
                if heads::table(slots, id).is_some() && heads::jump(pad, slots.thunk(id)).is_some() && EntryPad::of(body, id).is_some() {
                    pads[id as usize].store(pad, Ordering::Relaxed);
                }
            });
        });
        // (a call that goes through an island names no thunk)
        let pad_of = |to: u64| slots.find(0, to).filter(|&(_, off)| off == 0)
            .and_then(|(id, _)| Some(pads.get(id as usize)?.load(Ordering::Relaxed))).filter(|&pad| pad != 0);
        let run = |part: &[(u64, Box<[u32]>)]| {
            let (mut linked, mut kept, mut split) = (0, 0, Vec::<SplitCall>::new());
            for (base, calls) in part {
                let Some((lo, len)) = Self::span(*base, calls) else { continue };
                let rw = os::mem::code_alias(lo, len);
                let before = (linked, split.len());
                for &off in calls {
                    let at = base + u64::from(off);
                    // SAFETY: a checked call field of a published batch, and its place in the
                    // code's writable view.
                    match unsafe { Self::turn(at, rw.wrapping_add(at.wrapping_sub(lo)), &pad_of) } {
                        Ok(true) => linked += 1,
                        Ok(false) => kept += 1,
                        Err(call) => split.push(call),
                    }
                }
                if (linked, split.len()) != before {
                    // SAFETY: published code of one batch, readable.
                    unsafe { os::mem::flush_code(lo, len) };
                    if cfg!(target_arch = "aarch64") { os::mem::release_rw_alias(lo, len); }
                }
            }
            (linked, kept, split)
        };
        let (linked, kept, split) = crate::pool::scope(|scope| {
            let run = &run;
            let jobs: Vec<_> = calls.chunks(share(calls.len())).map(|part| scope.spawn(move || run(part))).collect();
            jobs.into_iter().map(|j| j.join().expect("a call linker panicked")).fold((0, 0, Vec::new()), |mut a, b| {
                a.2.extend(b.2);
                (a.0 + b.0, a.1 + b.1, a.2)
            })
        });
        #[cfg(target_arch = "aarch64")]
        let _ = split;
        #[cfg(not(target_arch = "aarch64"))]
        let (linked, kept) = {
            // SAFETY: every worker has joined, and each call is one `turn` left to do.
            let done = unsafe { SplitCall::link(&split) };
            // The batches lie side by side in the code window: one call for their whole span.
            let spans = || calls.iter().filter_map(|(base, calls)| Self::span(*base, calls));
            if let (Some(lo), Some(hi)) = (spans().map(|s| s.0).min(), spans().map(|s| s.0 + s.1 as u64).max()) {
                os::mem::release_rw_alias(lo, (hi - lo) as usize);
            }
            if done { (linked + split.len(), kept) } else { (linked, kept + split.len()) }
        };
        (linked, kept)
    }

    /// From the first call field of a batch to the end of the last: (address, length).
    fn span(base: u64, calls: &[u32]) -> Option<(u64, usize)> {
        let (&lo, &hi) = (calls.iter().min()?, calls.iter().max()?);
        Some((base + u64::from(lo), (hi - lo) as usize + 4))
    }

    /// Turns the call at `at`, written at `rw`, to `pad_of` the thunk it names: whether it did.
    ///
    /// # Safety
    /// `at` is a direct branch of published code and `rw` its place in the code's writable view.
    #[cfg(target_arch = "aarch64")]
    unsafe fn turn(at: u64, rw: u64, pad_of: &impl Fn(u64) -> Option<u64>) -> Result<bool, SplitCall> {
        let w = std::ptr::read_volatile(at as *const u32);
        let to = at.wrapping_add_signed(((w << 6) as i32 >> 4) as i64);
        let Some(head) = pad_of(to).and_then(|pad| heads::jump(at, pad)) else { return Ok(false) };
        // A direct branch may replace another while cores execute it.
        (*(rw as *const std::sync::atomic::AtomicU32)).store(w & 0xFC00_0000 | head & 0x03FF_FFFF, Ordering::Release);
        Ok(true)
    }

    /// Turns the `call` / `jmp rel32` whose displacement is at `at`, written at `rw`, to `pad_of` the
    /// thunk it names. A displacement inside one aligned quadword changes with one store of it: a
    /// core runs the old or the new call. One across two quadwords could be fetched half changed:
    /// `SplitCall`.
    ///
    /// # Safety
    /// `at` is a direct branch's displacement in published code and `rw` its place in the code's
    /// writable view. No one else writes the quadwords it is in.
    #[cfg(not(target_arch = "aarch64"))]
    unsafe fn turn(at: u64, rw: u64, pad_of: &impl Fn(u64) -> Option<u64>) -> Result<bool, SplitCall> {
        let end = at + 4;
        let to = end.wrapping_add_signed(std::ptr::read_unaligned(at as *const i32).into());
        let Some(disp) = pad_of(to).and_then(|pad| i32::try_from(pad.wrapping_sub(end) as i64).ok()) else { return Ok(false) };
        if at % 8 > 4 { return Err(SplitCall { rw, disp }); }
        store_in_quad(rw, &disp.to_le_bytes());
        Ok(true)
    }
}

/// Every arm64 branch is one aligned word: none is left to `SplitCall`.
#[cfg(target_arch = "aarch64")]
type SplitCall = ();

/// Replaces `b` at `rw` with one store of the aligned quadword that holds all of it.
///
/// # Safety
/// [rw, rw + len) lies in one aligned quadword of the code's writable view that no one else writes.
#[cfg(not(target_arch = "aarch64"))]
unsafe fn store_in_quad(rw: u64, b: &[u8]) {
    let k = (rw % 8) as usize;
    debug_assert!(k + b.len() <= 8, "a store across quadwords at {rw:#x}");
    let quad = &*((rw - k as u64) as *const AtomicU64);
    let mut w = quad.load(Ordering::Relaxed).to_le_bytes();
    w[k..k + b.len()].copy_from_slice(b);
    quad.store(u64::from_le_bytes(w), Ordering::Release);
}

/// A call whose displacement (written at `rw`) lies in two aligned quadwords, to become `disp`.
/// Its opcode is then in the first one, with at least the displacement's first byte.
#[cfg(not(target_arch = "aarch64"))]
#[derive(Clone, Copy)]
struct SplitCall { rw: u64, disp: i32 }

#[cfg(not(target_arch = "aarch64"))]
impl SplitCall {
    /// `jmp $`: a core that reaches the call meanwhile waits on it.
    const WAIT: [u8; 2] = [0xeb, 0xfe];

    /// Links `calls`, all at once, in the steps the Intel SDM asks of cross-modifying code:
    /// 1. one store makes each call's first two bytes a jump to itself, and every core
    ///    context-synchronises: none runs, or has fetched, the old call;
    /// 2. the rest of each displacement is written, and every core context-synchronises: none
    ///    keeps the old bytes;
    /// 3. one store puts the opcode and the displacement's first byte back.
    /// The waiting holds up no step: this thread runs none of the calls, takes no lock and waits
    /// for no other (one of the pool's could be at such a call). False: the cores could not be synchronised, and every call is as it was.
    ///
    /// # Safety
    /// As for `DirectCalls::turn`, for every call.
    unsafe fn link(calls: &[Self]) -> bool {
        if calls.is_empty() { return true; }
        let old: Vec<[u8; 2]> = calls.iter().map(|c| std::ptr::read_volatile((c.rw - 1) as *const [u8; 2])).collect();
        for c in calls { store_in_quad(c.rw - 1, &Self::WAIT); }
        if os::mem::sync_cores().is_err() {
            for (c, first) in calls.iter().zip(&old) { store_in_quad(c.rw - 1, first); }
            return false;
        }
        for c in calls {
            for (i, &b) in c.disp.to_le_bytes().iter().enumerate().skip(1) {
                (*((c.rw + i as u64) as *const AtomicU8)).store(b, Ordering::Relaxed);
            }
        }
        if let Err(e) = os::mem::sync_cores() {
            // The old displacements are gone: neither call may run.
            eprintln!("relax run: {} direct calls could not be linked: {e}", calls.len());
            std::process::abort();
        }
        for (c, first) in calls.iter().zip(&old) { store_in_quad(c.rw - 1, &[first[0], c.disp.to_le_bytes()[0]]); }
        true
    }
}

/// A published batch. The code tables name its memory, and frames may still run it after a newer
/// version replaces it: its owner holds `memory` as long as the unit.
#[must_use = "dropping the memory frees code the code tables still name"]
#[derive(Debug)]
pub struct PublishedPoolBatch {
    /// The batch's own reservation (`PoolTarget::Reserve`); None in a window, whose owner holds it.
    pub memory: Option<os::mem::CodeReservation>,
    /// The first address of the batch's range; `len` bytes from here hold its code and islands.
    pub base: u64,
    /// The final address of each piece, in batch order.
    pub at: Vec<u64>,
    pub len: u64,
    pub islands: usize,
    pub passes: u32,
    /// Published sealed (`PoolTarget::Window::seal`): a thunk head may branch straight to it.
    pub sealed: bool,
}

/// The step of a publication that executable memory refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolPublishStage {
    Reserve,
    Write,
    Sync,
}

/// Why a pool batch was not published. Whatever the step, nothing of it stays: no reservation, no
/// code tables entry, no address handed out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolPublishError {
    Cancelled,
    /// The host cannot give what the batch relies on.
    Unsupported(&'static str),
    /// Piece `item`'s unwind records are missing or do not fit its code.
    Unwind { item: u32, what: &'static str },
    /// A relocation of piece `item` was refused: checked before reserving, patched at its final pc.
    Reloc { item: u32, err: crate::cache::pool_reloc::RelocError },
    Layout(pool_layout::LayoutError),
    /// Executable memory refused a step. `at`: the dropped reservation's base (0: none yet).
    Mem { stage: PoolPublishStage, err: os::mem::CodeMemError, at: u64 },
    /// A link worker panicked.
    Worker,
    /// The code tables refused the entries (no memory, or a registered range overlaps the batch).
    Tables(&'static str),
}

impl std::fmt::Display for PoolPublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PoolPublishError::Cancelled => f.write_str("cancelled"),
            PoolPublishError::Unsupported(what) => write!(f, "this host cannot give {what}"),
            PoolPublishError::Unwind { item, what } => write!(f, "piece {item}: {what}"),
            PoolPublishError::Reloc { item, err } => write!(f, "piece {item}: relocation refused ({err:?})"),
            PoolPublishError::Layout(e) => write!(f, "placement: {e}"),
            PoolPublishError::Mem { stage, err, at } => write!(f, "{stage:?} of code memory at {at:#x}: {err}"),
            PoolPublishError::Worker => f.write_str("a link worker panicked"),
            PoolPublishError::Tables(what) => write!(f, "code tables: {what}"),
        }
    }
}

impl std::error::Error for PoolPublishError {}

fn layout_err(e: pool_layout::LayoutError) -> PoolPublishError {
    match e {
        pool_layout::LayoutError::Cancelled => PoolPublishError::Cancelled,
        e => PoolPublishError::Layout(e),
    }
}

/// A body's unwind records: its own and a joined body's part with its offset.
type PoolUnwind = (UnwindInfo, Option<(u32, UnwindInfo)>);

/// A piece's code length and, for a body, its unwind records, checked against the code they
/// describe before anything may run it.
fn pool_unwind(item: u32, c: &PoolCode<'_>) -> Result<(usize, Option<PoolUnwind>), PoolPublishError> {
    let bad = |what| PoolPublishError::Unwind { item, what };
    let (text, unwind) = match c.kind {
        PoolCodeKind::Body { .. } => {
            let s = relax_backend::rir::split_unwind_info(c.code);
            let host = s.host.ok_or(bad("a body without its unwind record"))?;
            let host_len = s.part.as_ref().map_or(s.code_len, |p| p.0 as usize);
            check_frame(&host, host_len).map_err(bad)?;
            if let Some((off, part)) = &s.part {
                check_frame(part, s.code_len - *off as usize).map_err(bad)?;
            }
            (s.code_len, Some((host, s.part)))
        }
        PoolCodeKind::Glue { .. } | PoolCodeKind::Jump => (c.code.len(), None),
    };
    if text == 0 || u32::try_from(text).is_err() {
        return Err(bad("code of no or too many bytes"));
    }
    Ok((text, unwind))
}

/// Whether a function's unwind record fits the `len` bytes of its code: every return and landing
/// offset inside it and every saved register a real one.
fn check_frame(info: &UnwindInfo, len: usize) -> Result<(), &'static str> {
    let len = len as u64;
    if info.pads.iter().any(|&(ret, pad)| u64::from(ret) > len || u64::from(pad) >= len) {
        return Err("a landing pad outside its function");
    }
    if info.staged.iter().any(|&(ret, _)| u64::from(ret) > len) {
        return Err("a staged call outside its function");
    }
    if info.saved.iter().any(|&r| r & 0x7f >= 32) {
        return Err("a saved register that does not exist");
    }
    Ok(())
}

fn check_pool_host(batch: &PoolBatch<'_>) -> Result<(), PoolPublishError> {
    let caps = os::mem::code_mem_caps();
    if batch.strict_wx && !caps.strict_wx {
        return Err(PoolPublishError::Unsupported("strict W^X"));
    }
    if !caps.checked_sync {
        return Err(PoolPublishError::Unsupported("a checked instruction-cache sync"));
    }
    Ok(())
}

struct CheckedPoolCode {
    texts: Vec<usize>,
    sites: Vec<Vec<pool_layout::Site>>,
    unwinds: Option<Vec<Option<PoolUnwind>>>,
}

impl CheckedPoolCode {
    fn check(batch: &PoolBatch<'_>, first: usize, register: bool, cancel: &dyn relax_pool_wire::Cancel) -> Result<Self, PoolPublishError> {
        let n = batch.code.len();
        let (mut texts, mut sites) = (Vec::with_capacity(n), Vec::with_capacity(n));
        let mut unwinds = register.then(|| Vec::with_capacity(n));
        for (k, c) in batch.code.iter().enumerate() {
            if cancel.cancelled() { return Err(PoolPublishError::Cancelled); }
            let item = u32::try_from(first + k).map_err(|_| layout_err(pool_layout::LayoutError::Overflow))?;
            let (text, unwind) = pool_unwind(item, c)?;
            crate::cache::pool_reloc::validate_relocs(HOST_ARCH, &c.code[..text], c.relocs, c.binds.len() as u64)
                .map_err(|err| PoolPublishError::Reloc { item, err })?;
            sites.push(pool_layout::sites_of(HOST_ARCH, item, c.relocs, c.binds, batch.tls_slow, batch.resume).map_err(layout_err)?);
            texts.push(text);
            if let Some(unwinds) = &mut unwinds { unwinds.push(unwind); }
        }
        Ok(Self { texts, sites, unwinds })
    }

    fn items<'a>(&'a self, batch: &PoolBatch<'_>) -> Vec<pool_layout::Item<'a>> {
        let lead = batch.entry_pads();
        batch.code.iter().zip(&self.texts).zip(&self.sites)
            .map(|((c, &text), sites)| pool_layout::Item { lead, len: text as u64, align: c.align, group: c.group, sites }).collect()
    }
}

/// Keep each job's input and output in batch order. The public cancellation
/// token need not be Sync, so its owner handles the first share and the joins.
fn pool_sections<T: Send>(batch: &PoolBatch<'_>, cancel: &dyn relax_pool_wire::Cancel,
    run: impl Fn(usize, &[PoolCode<'_>], &dyn relax_pool_wire::Cancel) -> Result<T, PoolPublishError> + Sync,
) -> Result<Vec<T>, PoolPublishError> {
    if cancel.cancelled() { return Err(PoolPublishError::Cancelled); }
    let per = batch.code.len().div_ceil(batch.workers.max(1)).max(1);
    if per >= batch.code.len() { return Ok(vec![run(0, batch.code, cancel)?]); }
    crate::pool::scope(|scope| {
        let run = &run;
        let mut parts = batch.code.chunks(per);
        let first = parts.next().unwrap();
        let jobs: Vec<_> = parts.enumerate().map(|(i, part)| scope.spawn(move || {
            let _kept = crate::zone_alloc::kept();
            run((i + 1) * per, part, &relax_pool_wire::NeverCancel)
        })).collect();
        let mut results = Vec::with_capacity(jobs.len() + 1);
        results.push(run(0, first, cancel));
        for job in jobs { results.push(job.join().unwrap_or(Err(PoolPublishError::Worker))); }
        if cancel.cancelled() { return Err(PoolPublishError::Cancelled); }
        results.into_iter().collect()
    })
}

fn place_and_fill(batch: &PoolBatch<'_>, checked: &CheckedPoolCode, items: &[pool_layout::Item<'_>],
    base: u64, end: u64, pad_to_end: bool, cancel: &dyn relax_pool_wire::Cancel,
) -> Result<(pool_layout::LinkPlan, Vec<(u64, usize)>), PoolPublishError> {
    let (texts, sites) = (&checked.texts, &checked.sites);
    let arch = HOST_ARCH;
    let overflow = layout_err(pool_layout::LayoutError::Overflow);
    let req = pool_layout::LayoutRequest { arch, base, end, separate_groups: batch.separate_groups, items };
    let plan = pool_layout::plan_link(&req, cancel).map_err(layout_err)?;
    // Both staged and immediately registered batches need ordered,
    // disjoint ranges, including glue and jump pieces.
    let hi = base.checked_add(plan.len).ok_or(overflow)?;
    let mut previous = base;
    for (&at, &text) in plan.at.iter().zip(texts) {
        let end = at.checked_add(text as u64).ok_or(overflow)?;
        if at < base || end > hi { return Err(PoolPublishError::Tables("an entry outside its batch")); }
        if at < previous { return Err(PoolPublishError::Tables("the batch's entries are out of address order")); }
        previous = end;
    }
    let mut ranges = plan.fill_ranges(batch.workers);
    // A callback may touch every page through the last body of the
    // combined batch. Trap-fill the gaps between independently placed runs.
    if pad_to_end {
        let last = ranges.last_mut().unwrap();
        last.len = end - last.rx;
    }
    let fill = |r: &pool_layout::FillRange| {
        let mut linked = Ok(());
        // SAFETY: the range lies in this batch's fresh reservation, which no thread runs before it is published.
        let wrote = unsafe { os::mem::try_fill_code(r.rx, r.len as usize, |rw| linked = fill_pool_range(&plan, batch, texts, sites, r, rw)) };
        wrote.map_err(|err| PoolPublishError::Mem { stage: PoolPublishStage::Write, err, at: base })?;
        linked
    };
    let filled = if ranges.len() == 1 {
        fill(&ranges[0])
    } else {
        let fill = &fill;
        crate::pool::scope(|scope| {
            let workers: Vec<_> = ranges[1..].iter().map(|r| scope.spawn(move || fill(r))).collect();
            let mut result = fill(&ranges[0]);
            for w in workers {
                let r = w.join().unwrap_or(Err(PoolPublishError::Worker));
                result = result.and(r);
            }
            result
        })
    };
    filled?;
    let spans = ranges.iter().map(|r| (r.rx, r.len as usize)).collect();
    Ok((plan, spans))
}

/// The filled `spans` with those that touch as one: each span synced ends in an invalidation of
/// every core's instruction cache, however short it is.
pub(super) fn joined_spans(spans: &[(u64, usize)]) -> Vec<(u64, usize)> {
    let mut sorted = spans.to_vec();
    sorted.sort_unstable();
    sorted.dedup_by(|next, last| {
        let touch = last.0.checked_add(last.1 as u64) == Some(next.0);
        if touch { last.1 += next.1; }
        touch
    });
    sorted
}

fn sync_pool_code(base: u64, size: u64, sealed: bool, spans: &[(u64, usize)], cancel: &dyn relax_pool_wire::Cancel)
    -> Result<(), PoolPublishError> {
    let synced = if sealed {
        if cancel.cancelled() {
            return Err(PoolPublishError::Cancelled);
        }
        // SAFETY: [base, base + size) is this unpublished batch's own: its filled code, the
        // rest never written.
        unsafe { os::mem::seal_and_sync_code_pages(base, size as usize) }
    } else {
        // SAFETY: every span is filled code of this unpublished batch.
        unsafe { os::mem::try_sync_icache_all(&joined_spans(spans), cancel) }
    };
    synced.map_err(|err| match err {
        os::mem::CodeMemError::Cancelled => PoolPublishError::Cancelled,
        err => PoolPublishError::Mem { stage: PoolPublishStage::Sync, err, at: base },
    })?;
    if cancel.cancelled() {
        return Err(PoolPublishError::Cancelled);
    }
    Ok(())
}

/// Publishes one pool batch (the v3 linker contract, steps 4 to 7). It checks every piece's unwind
/// records and relocations, takes code memory from the batch's target (a fresh `try_reserve_code`
/// or a subrange of the caller's window), places the batch at its final addresses
/// (`pool_layout::plan_link`), fills disjoint ranges through the private writable view with every
/// field linked for its final pc, makes the instruction cache see every changed span
/// (`try_sync_icache_all`), and only then registers the bodies' code ranges, owned unwind records
/// and glue frames in one sorted batch. Nothing may point at the code before it returns Ok. On any
/// error no entry and no address is left behind: a reservation drops, a window subrange stays
/// unnamed.
pub fn publish_pool_batch(
    tables: &std::sync::RwLock<CodeTables>, batch: &PoolBatch<'_>, cancel: &dyn relax_pool_wire::Cancel,
) -> Result<PublishedPoolBatch, PoolPublishError> {
    link_pool_batch(Some(tables), batch, cancel)
}

/// Demand holds its own checked unwind records until the owner wins the
/// slot. Leave the synchronized range unnamed until that transaction.
pub(super) fn link_pool_batch(
    tables: Option<&std::sync::RwLock<CodeTables>>, batch: &PoolBatch<'_>, cancel: &dyn relax_pool_wire::Cancel,
) -> Result<PublishedPoolBatch, PoolPublishError> {
    use pool_layout::LayoutError;
    let arch = HOST_ARCH;
    check_pool_host(batch)?;
    let register = tables.is_some();
    let checked = if batch.workers <= 1 || batch.code.len() <= 1 {
        CheckedPoolCode::check(batch, 0, register, cancel)?
    } else {
        let parts = pool_sections(batch, cancel, |first, code, stop| {
            CheckedPoolCode::check(&PoolBatch { code, ..*batch }, first, register, stop)
        })?;
        let mut parts = parts.into_iter();
        let mut all = parts.next().unwrap();
        for part in parts {
            all.texts.extend(part.texts);
            all.sites.extend(part.sites);
            if let (Some(all), Some(part)) = (&mut all.unwinds, part.unwinds) { all.extend(part); }
        }
        all
    };
    let items = checked.items(batch);
    // The bound holds an island for every branch; the plan takes what it needs of it.
    let need = pool_layout::bound(arch, &items, batch.separate_groups, cancel).map_err(layout_err)?;
    let overflow = PoolPublishError::Layout(LayoutError::Overflow);
    let window = pool_layout::addressing_window(arch);
    if cancel.cancelled() {
        return Err(PoolPublishError::Cancelled);
    }
    let refused = |err| PoolPublishError::Mem { stage: PoolPublishStage::Reserve, err, at: 0 };
    let (memory, base, size) = match batch.target {
        PoolTarget::Reserve => {
            let size = need.checked_next_multiple_of(os::mem::page_size()).ok_or(overflow)?.min(window);
            let memory = os::mem::try_reserve_code(usize::try_from(size).map_err(|_| overflow)?, 0).map_err(refused)?;
            let base = memory.base();
            (Some(memory), base, size)
        }
        PoolTarget::Window { next, end, used, seal } => {
            // Each item's padding is in the bound, so any start the islands accept will do. A
            // batch that seals pages has its pages to itself.
            let page = if seal && os::mem::seal_kind() == os::mem::Seal::Pages { os::mem::page_size() } else { 1 };
            let align = batch.code.iter().map(|c| c.align).max().unwrap_or(1).max(pool_layout::ISLAND_ALIGN).max(page);
            let size = need.min(window).checked_next_multiple_of(page).ok_or(overflow)?;
            let base = try_bump(next, size, align, end).ok_or(refused(os::mem::CodeMemError::OutOfMemory))?;
            used.fetch_add(size, Ordering::Relaxed);
            jit_obs().note_exec_range(base, base + size);
            (None, base, size)
        }
    };
    let sealed = matches!(batch.target, PoolTarget::Window { seal: true, .. });
    let end = base.checked_add(size).ok_or(overflow)?;
    let (plan, spans) = place_and_fill(batch, &checked, &items, base, end, false, cancel)?;
    sync_pool_code(base, size, sealed, &spans, cancel)?;
    if let Some((tables, unwinds)) = tables.zip(checked.unwinds) {
        let hi = base + plan.len;
        let texts = &checked.texts;
        let (mut bodies, mut glue) = (Vec::new(), Vec::new());
        for (k, (c, unwind)) in batch.code.iter().zip(unwinds).enumerate() {
            let (at, len) = (plan.at[k], texts[k] as u32);
            match (c.kind, unwind) {
                (PoolCodeKind::Body { id, kind, twin }, Some((unwind, part))) => bodies.push(PoolEntry { at, len, id, kind, twin, unwind, part, edges: None }),
                (PoolCodeKind::Glue { frame, name }, _) => glue.push((at, len, frame, name)),
                _ => {}
            }
        }
        tables.write().unwrap_or_else(|e| e.into_inner())
            .add_pool_batch((base, hi), bodies, &glue, crate::clock::ms_since_start() as u32)
            .map_err(PoolPublishError::Tables)?;
    }
    Ok(PublishedPoolBatch { memory, base, at: plan.at, len: plan.len, islands: plan.islands.len(), passes: plan.passes, sealed })
}

/// Pack 0 reserves one window with worst-case room for each body and its
/// islands. Cut at verified exec offsets so workers can place independent
/// runs without another bound pass. Each plan still checks all final PCs,
/// including branch reach and islands. Only the joined window may seal.
pub(super) fn link_startup_batch(batch: &PoolBatch<'_>, offsets: &[u64], cancel: &(dyn relax_pool_wire::Cancel + Sync))
    -> Result<PublishedPoolBatch, PoolPublishError> {
    use pool_layout::{Bind, LayoutError};
    check_pool_host(batch)?;
    if cancel.cancelled() { return Err(PoolPublishError::Cancelled); }
    let invalid = layout_err(LayoutError::Window);
    let PoolTarget::Window { next, end, used, seal } = batch.target else { return Err(invalid) };
    let base = next.load(Ordering::Relaxed);
    let size = end.checked_sub(base).ok_or(invalid)?;
    let page = if seal && os::mem::seal_kind() == os::mem::Seal::Pages { os::mem::page_size() } else { 1 };
    if batch.separate_groups.is_some() || offsets.len() != batch.code.len() || offsets.first() != Some(&0)
        || offsets.windows(2).any(|w| w[0] >= w[1]) || offsets.last().is_some_and(|&o| o >= size)
        || size > pool_layout::addressing_window(HOST_ARCH) || (base | size) % page != 0 {
        return Err(invalid);
    }
    u32::try_from(offsets.len()).map_err(|_| layout_err(LayoutError::Overflow))?;
    if try_bump(next, size, page, end) != Some(base) { return Err(invalid); }
    used.fetch_add(size, Ordering::Relaxed);
    jit_obs().note_exec_range(base, end);
    let parts = pool_sections(batch, cancel, |first, code, _| {
        let start = base + offsets[first];
        let stop = base + offsets.get(first + code.len()).copied().unwrap_or(size);
        // Pack 0 binds inter-body calls through fixed slot addresses. Only
        // self references name a batch item, now relative to this run.
        let mut shifted = Vec::new();
        for (i, c) in code.iter().enumerate() {
            if !c.binds.iter().any(|b| matches!(b, Bind::Item(_))) { continue; }
            let mut binds = c.binds.to_vec();
            for bind in &mut binds {
                if let Bind::Item(target) = bind {
                    if *target as usize != first + i {
                        return Err(layout_err(LayoutError::Item { item: (first + i) as u32, what: "nonlocal startup binding" }));
                    }
                    *target = i as u32;
                }
            }
            shifted.push((i, binds));
        }
        let mut local = std::borrow::Cow::Borrowed(code);
        for (i, binds) in &shifted { local.to_mut()[*i].binds = binds; }
        let part = PoolBatch { code: &local, workers: 1, ..*batch };
        let checked = CheckedPoolCode::check(&part, first, false, cancel)?;
        let items = checked.items(&part);
        let (plan, spans) = place_and_fill(&part, &checked, &items, start, stop, stop < end, cancel).map_err(|mut e| {
            // The planner and patcher number items from this run's start.
            match &mut e {
                PoolPublishError::Reloc { item, .. } | PoolPublishError::Layout(
                    LayoutError::Align { item, .. } | LayoutError::Item { item, .. } |
                    LayoutError::DataOutOfRange { item, .. } | LayoutError::IslandUnreachable { item, .. }
                ) => *item += first as u32,
                _ => {}
            }
            e
        })?;
        Ok((plan.at, plan.islands.len(), plan.passes, spans))
    })?;
    let mut at = Vec::with_capacity(batch.code.len());
    let mut spans = Vec::with_capacity(parts.len());
    let (mut islands, mut passes) = (0, 0);
    for (starts, count, rounds, written) in parts {
        at.extend(starts);
        islands += count;
        passes = passes.max(rounds);
        spans.extend(written);
    }
    sync_pool_code(base, size, seal, &spans, cancel)?;
    let &(last, len) = spans.last().ok_or(invalid)?;
    Ok(PublishedPoolBatch { memory: None, base, at, len: last + len as u64 - base, islands, passes, sealed: seal })
}

/// `link_pool_batch` into `sealed` (a unit's sealed band, `Unit::sealed_window`) when there is one
/// with room for the batch, else (or when the OS refused the seal's protection change) into
/// `batch.target`.
pub(super) fn link_sealed_first(
    tables: Option<&std::sync::RwLock<CodeTables>>, sealed: Option<PoolTarget<'_>>, batch: &PoolBatch<'_>, cancel: &dyn relax_pool_wire::Cancel,
) -> Result<PublishedPoolBatch, PoolPublishError> {
    use os::mem::CodeMemError::{OutOfMemory, ProtectFailed};
    if let Some(target) = sealed {
        match link_pool_batch(tables, &PoolBatch { target, ..*batch }, cancel) {
            Err(PoolPublishError::Mem { stage: PoolPublishStage::Reserve, err: OutOfMemory, .. })
            | Err(PoolPublishError::Mem { stage: PoolPublishStage::Sync, err: ProtectFailed, .. }) => {}
            published => return published,
        }
    }
    link_pool_batch(tables, batch, cancel)
}

/// Writes one fill range: each piece's code linked at its final address, each island, and trap
/// bytes in every gap, so no byte of the reservation is left as it was.
fn fill_pool_range(
    plan: &pool_layout::LinkPlan, batch: &PoolBatch<'_>, texts: &[usize], sites: &[Vec<pool_layout::Site>],
    r: &pool_layout::FillRange, rw: &mut [u8],
) -> Result<(), PoolPublishError> {
    use crate::cache::pool_reloc::{patch_reloc_with_scratch, Receiver};
    const ISLAND: usize = pool_layout::ISLAND_SIZE as usize;
    // int3 / udf #0
    let trap = if plan.arch == relax_backend::asm::TargetArch::X64 { 0xcc } else { 0 };
    let island = |rw: &mut [u8], cur: &mut usize, i: u32| {
        let island = plan.islands[i as usize];
        let off = (island.at - r.rx) as usize;
        rw[*cur..off].fill(trap);
        rw[off..off + ISLAND].copy_from_slice(&pool_layout::island_code(plan.arch, island.target));
        *cur = off + ISLAND;
    };
    let mut cur = 0;
    let mut islands = r.islands.clone().peekable();
    let (mut relocs, mut locals, mut patches) = (Vec::new(), Vec::new(), Vec::new());
    for k in r.items.clone() {
        let (c, at, text) = (&batch.code[k as usize], plan.at[k as usize], texts[k as usize]);
        while let Some(i) = islands.next_if(|&i| plan.islands[i as usize].at < at) {
            island(rw, &mut cur, i);
        }
        let off = (at - r.rx) as usize;
        rw[cur..off].fill(trap);
        if batch.entry_pads() != 0 {
            // Only a body has a slot: no slot turns the pad of another piece.
            let owner = if let PoolCodeKind::Body { id, .. } = c.kind { id } else { u32::MAX };
            let pad = heads::entry_pad(owner);
            rw[off - pad.len()..off].copy_from_slice(&pad);
        }
        let dest = &mut rw[off..off + text];
        dest.copy_from_slice(&c.code[..text]);
        plan.link_inputs_into(k, c.relocs, c.binds, &sites[k as usize], &mut relocs, &mut locals).map_err(layout_err)?;
        let receiver = Receiver { locals: &locals, tls_key: batch.tls_key, tls_slow: batch.tls_slow, resume: batch.resume };
        patch_reloc_with_scratch(plan.arch, dest, at, &relocs, &receiver, &mut patches)
            .map_err(|err| PoolPublishError::Reloc { item: k, err })?;
        cur = off + text;
    }
    for i in islands {
        island(rw, &mut cur, i);
    }
    rw[cur..].fill(trap);
    Ok(())
}

#[derive(Default)]
pub(super) struct FarBranches(std::cell::RefCell<crate::fxhash::HashMap<u64, u64>>);

impl FarBranches {
    fn resolve(&self, u: &Unit, kind: relax_backend::rir::RelocKind, target: u64, pc: u64) -> Option<u64> {
        if let Some(&v) = self.0.borrow().get(&target) {
            if relax_backend::rir::branch_reaches(kind, pc, v) { return Some(v); }
        }
        let v = u.veneer(kind, target, pc)?;
        self.0.borrow_mut().insert(target, v);
        Some(v)
    }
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
    /// in reach, else a new one from the code area. A large snapshot can put
    /// its earliest branches out of range even of a freshly allocated veneer.
    pub(crate) fn veneer(&self, kind: relax_backend::rir::RelocKind, target: u64, pc: u64) -> Option<u64> {
        let mut m = self.veneers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&v) = m.get(&target) {
            if relax_backend::rir::branch_reaches(kind, pc, v) {
                return Some(v);
            }
        }
        let v = self.emit_code(&x64::veneer(target), "relax::veneer");
        if !relax_backend::rir::branch_reaches(kind, pc, v) { return None; }
        crate::zone_alloc::kept_with(|| m.insert(target, v));
        Some(v)
    }

    /// One ordered link pass can reference the same external target thousands
    /// of times. Reuse its placement without taking the unit lock at each site.
    /// Keep checking reach from the actual instruction, including mixed widths.
    pub(crate) fn far_branch_resolver(&self) -> impl FnMut(relax_backend::rir::RelocKind, u64, u64) -> Option<u64> + '_ {
        let placed = FarBranches::default();
        move |kind, target, pc| placed.resolve(self, kind, target, pc)
    }

    /// Installs an index entry through the production table writer for the contention test.
    #[cfg(test)]
    pub(crate) fn index_code(&mut self, at: u64, len: u32, id: u32, unwind: Option<UnwindInfo>, part: Option<(u32, UnwindInfo)>) {
        let kind = code_as_now().unwrap_or_else(|| self.default_code_kind(id));
        let twin = matches!(*self.fns[id as usize].key(), FnKey::Sandbox(_));
        {
            let mut tables = self.code.write().unwrap_or_else(|e| e.into_inner());
            tables.install_body::<Callee>(at, len, id, unwind, part, kind, twin, None, None, None, crate::clock::ms_since_start() as u32);
        }
        self.notify_code_indexed(id, len, kind);
    }

    /// Notifies the flight recorder and any viewing profiler after releasing the code tables.
    pub(super) fn notify_code_indexed(&self, id: u32, len: u32, kind: CodeKind) {
        crate::inspect::flightrec::jit_install(id, len, kind.tier, kind.origin);
        if crate::inspect::pstream::viewing() { self.notify_viewer(id, len, kind); }
    }

    pub(super) fn notify_linked_code(&self, rows: &[(u32, u32, CodeKind)]) {
        crate::inspect::flightrec::jit_install_batch(rows);
        if crate::inspect::pstream::viewing() {
            for &(id, len, kind) in rows { self.notify_viewer(id, len, kind); }
        }
    }

    fn notify_viewer(&self, id: u32, len: u32, kind: CodeKind) {
        let src = crate::inspect::codever::fn_lines(self, id).and_then(|(f, lo, _)| self.prog.file_paths.get(f as usize).map(|p| format!("{}:{}", p, lo))).unwrap_or_default();
        crate::inspect::pstream::jit_install(&self.fns[id as usize].name(), src, id, len, kind.tier, kind.origin);
    }

    /// The kind of new code for slot `id` when its install path did not say (`code_as`): what
    /// the slot's state tells (its O3 mark, its RIR's tier).
    pub(super) fn default_code_kind(&self, id: u32) -> CodeKind {
        // (not the O3 mark: it stays set over later installs; O3 installs say what they are)
        let f = &self.fns[id as usize];
        let t = if f.meta().rir.as_ref().is_some_and(|r| r.baseline()) { tier::BASELINE } else { tier::O1 };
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
        self.emit_linked_mut(&mut code.to_vec(), relocs)
    }

    /// The caller can discard this text on a failed relocation. Write executable
    /// memory only after every field has been patched for its final address.
    pub(super) fn emit_linked_mut(&self, code: &mut [u8], relocs: &[relax_backend::rir::RelocAt]) -> Result<u64, String> {
        let at = self.code_bump(WIN_CODE, code.len() as u64, code_start_align());
        self.link_code(code, at, relocs)?;
        unsafe { os::mem::write_code(at, code) };
        crate::coverage::installed(self, at, relocs);
        Ok(at)
    }

    /// Only the executable prefix enters the code window. A failed link
    /// abandons the reservation without registering or publishing it.
    pub(super) fn emit_stored(&self, code: &[u8], relocs: &[relax_backend::rir::RelocAt], turn: &LinkTurn, defer: bool) -> Result<u64, String> {
        let align = code_start_align();
        let at = self.code_bump(WIN_CODE, code.len() as u64, align);
        let rw = os::mem::code_alias(at, code.len());
        // SAFETY: this is a fresh, committed and unpublished bump interval.
        // Its writable view is exclusive until relocation has completed.
        let dest = unsafe { std::slice::from_raw_parts_mut(rw as *mut u8, code.len()) };
        dest.copy_from_slice(code);
        relax_backend::rir::link_with(dest, at, relocs, &|r| self.env.reloc_value(r), &|k, t, pc| turn.far.resolve(self, k, t, pc))?;
        if defer {
            // SAFETY: this exact code_bump reservation is now complete.
            unsafe { turn.wrote_body(self, at, code.len(), align) };
        } else {
            // SAFETY: the RX interval aliases the complete, relocated body.
            unsafe { os::mem::flush_code(at, code.len()) };
            crate::coverage::installed(self, at, relocs);
        }
        Ok(at)
    }

    /// O3 code (GAPX6, x64 front-end stalls): fresh O3 installs bump in their own chunks of the
    /// code area (HOT_CHUNK each, taken from the shared bump), so the hot code lies together, not
    /// between lazy first compiles, glue and lower tiers. RELAX_OPT=-hotcode:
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

    /// SPEC-V: slot `id`, a body with no code of its own whose unverified-mode twin has code,
    /// runs the twin's code (its slot word holds it) until its own build is installed; that build
    /// is queued in the background (run_spec). The twin is the same body built for
    /// unverified callers (no noalias, aliasing-prone calls to twins): sound for every caller. So
    /// a verified rebuild of a caller that ran calling the twin (sweep_verdicts) never sends the
    /// hot path to lazy first compiles of the base slots under it on the program's threads (a
    /// large app's 70-560 ms frames: ~550 lazy installs in one frame). Returns the code the slot
    /// runs now. Owner thread.
    pub(crate) fn borrow_twin(&mut self, id: u32) -> Option<u64> {
        let f = &self.fns[id as usize];
        if f.is_compiled() || f.meta().build_err.is_some() || !f.is_twin_ran(Ordering::Relaxed) || !matches!(*f.key(), FnKey::Inst(..) | FnKey::Closure(..)) {
            return None;
        }
        if f.is_borrowed() {
            return Some(SlotWord::of(&self.slots, id).load(Ordering::SeqCst));
        }
        let t = self.plain_twin_of(id)?;
        let tw = &self.fns[t as usize];
        if !tw.is_compiled() || tw.meta().build_err.is_some() || crate::stale::lookup(tw.code).is_some() {
            return None;
        }
        // A borrowed body must still enter its twin's mark and inline tree.
        let at = if crate::harness::live::enabled() && !self.aux { self.slots.thunk(t) } else { tw.code };
        self.fns[id as usize].set_borrowed(true);
        self.note_first_code(id);
        SlotWord::of(&self.slots, id).store(at, Ordering::SeqCst);
        self.propagate_aliases(id, at);
        let n = SPECV_BORROWS.fetch_add(1, Ordering::Relaxed);
        if n < 4096 && crate::inspect::flightrec::on() {
            crate::inspect::flightrec::event("specv.borrow", &format!("#{} {} runs its twin's code until its own build", id, short_name(&self.fns[id as usize].name())), id as u64, at);
        }
        if specv_trace() {
            eprintln!("specv @{:.3} #{} {} borrows its twin's code (#{})", wall_ns() as f64 / 1e9, id, short_name(&self.fns[id as usize].name()), t);
        }
        let up = self as *mut Unit;
        SPEC_UNIT.store(up, Ordering::Release);
        queue::spec(up as usize, id);
        Some(at)
    }

    pub(super) fn twin_linked_from_cache(&self, id: u32) -> bool {
        self.plain_twin_of(id).is_some_and(|t| self.cache.as_ref().is_some_and(|cache| cache.is_linked(t)))
    }

    /// SPEC-V: the uncompiled callees `callees` of code just installed borrow their twins' code
    /// (borrow_twin): the code's first calls run code, not lazy compiles. Owner thread.
    pub(crate) fn borrow_callees(&mut self, callees: impl Iterator<Item = u32>) {
        for c in callees {
            if (c as usize) < self.fns.len() && !self.fns[c as usize].is_compiled() && self.fns[c as usize].is_twin_ran(Ordering::Relaxed)
                && !self.twin_linked_from_cache(c) {
                self.borrow_twin(c);
            }
        }
    }

    /// SPEC-V: twin `t`'s code changed (installed, invalidated, rolled back): a base slot borrowing
    /// it runs the twin's current code, or its own lazy stub when the twin has none. Owner thread.
    pub(super) fn follow_twin(&mut self, t: u32) {
        let FnKey::Plain(b) = *self.fns[t as usize].key() else { return };
        if (b as usize) >= self.fns.len() {
            return;
        }
        let tw = &self.fns[t as usize];
        let live = tw.is_compiled() && tw.meta().build_err.is_none() && code_as_now().is_none_or(|k| k.tier != tier::STUB) && crate::stale::lookup(tw.code).is_none();
        if live && !self.fns[b as usize].swap_twin_ran(true, Ordering::Relaxed) {
            TWINS_RAN.fetch_add(1, Ordering::Relaxed);
        }
        let bf = &self.fns[b as usize];
        if !bf.is_borrowed() || bf.is_compiled() {
            return;
        }
        let at = if live {
            if crate::harness::live::enabled() && !self.aux { self.slots.thunk(t) } else { tw.code }
        } else { self.slots.stub(b) };
        self.fns[b as usize].set_borrowed(live);
        if live { self.note_first_code(b); }
        SlotWord::of(&self.slots, b).store(at, Ordering::SeqCst);
        self.propagate_aliases(b, at);
    }

    /// Slot `id`'s code is in invalidated memory (invalid.rs): it goes back to its lazy stub and
    /// builds again from the source it runs now (a rollback restoring a version a layout patch
    /// invalidated, a lazily built twin of a rolled-back generation).
    pub(crate) fn stub_if_invalidated(&mut self, id: u32) {
        let f = &self.fns[id as usize];
        if !f.is_compiled() || f.code_len == 0 || crate::stale::lookup(f.code).is_none() {
            return;
        }
        self.back_to_stub(id);
    }

    /// The compiled slot `id` runs its lazy stub again: its next call builds it from the text of
    /// then. Its code stays where it is, for the frames in it. Owner thread.
    pub(crate) fn back_to_stub(&mut self, id: u32) {
        let stub = self.slots.stub(id);
        let f = &mut self.fns[id as usize];
        let old_map = std::mem::take(&mut f.meta_mut().pc_map);
        let row = (f.code, f.code_len, old_map, f.patch_gen());
        crate::zone_alloc::slots_with(|| f.meta_mut().history.get_or_insert_with(Default::default).retired.push(row));
        f.code = stub;
        f.code_len = 0;
        f.set_compiled(false);
        f.meta_mut().rir = None;
        f.set_o3(false, Ordering::Relaxed);
        f.set_o3_baseline(false, Ordering::Relaxed);
        f.version += 1;
        SlotWord::of(&self.slots, id).store(stub, Ordering::SeqCst);
        self.detach_all_aliases_of(id);
        if matches!(*self.fns[id as usize].key(), FnKey::Plain(_)) {
            self.follow_twin(id);
        }
    }

    /// A fixture changed allocator routing. Re-lower the heap entries and any callers
    /// that inlined their old bodies before running the fixture again.
    #[cfg(test)]
    pub(crate) fn reset_allocator_shims(&mut self) {
        self.fold_linked_copies();
        let mut work = std::collections::VecDeque::new();
        let mut defs = Vec::new();
        let mut seed = |name, args| {
            if let Some(def) = self.core_path(&["heap", name]) {
                defs.push(def);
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

        for c in self.ident_callees_for(&defs, &[]) {
            work.extend(self.ident_copies_of(c).iter().copied());
        }
        let mut seen = crate::fxhash::HashSet::default();
        while let Some(id) = work.pop_front() {
            if !seen.insert(id) { continue; }
            work.extend(self.copies_of(id).iter().copied());
            let f = &mut self.fns[id as usize];
            if !f.is_compiled() && f.meta().rir.is_none() { continue; }
            if f.is_compiled() && f.code_len != 0 {
                let old_map = std::mem::take(&mut f.meta_mut().pc_map);
                let row = (f.code, f.code_len, old_map, f.patch_gen());
                crate::zone_alloc::slots_with(|| f.meta_mut().history.get_or_insert_with(Default::default).retired.push(row));
            }
            let stub = self.slots.stub(id);
            f.code = stub;
            f.code_len = 0;
            f.set_compiled(false);
            f.meta_mut().rir = None;
            f.meta_mut().normal_rir = None;
            f.meta_mut().lowering = None;
            f.set_o3(false, Ordering::Relaxed);
            f.set_o3_baseline(false, Ordering::Relaxed);
            f.version += 1;
            SlotWord::of(&self.slots, id).store(stub, Ordering::SeqCst);
            if matches!(*f.key(), FnKey::Plain(_)) {
                self.follow_twin(id);
            }
            self.detach_all_aliases_of(id);
        }
    }

    /// Record addresses only. Residency sampling must never borrow a Unit across teardown.
    pub(super) fn watch_code_window(&self) {
        jit_obs().watch_exec(self.exec_base, self.code_next.load(Ordering::Acquire), self.code_end);
    }

    /// Where this unit's pool batches go: subranges of its own code window.
    pub(super) fn pool_window(&self) -> PoolTarget<'_> {
        PoolTarget::Window { next: &self.code_next, end: self.code_end, used: &self.window_use[WIN_CODE], seal: false }
    }

    /// Where pool batches go that a slot's thunk head may branch straight to: the sealed band
    /// (`os::mem::seal_and_sync_code_pages`). None: no band here, or the run's code ended.
    pub(super) fn sealed_window(&self) -> Option<PoolTarget<'_>> {
        (self.sealed_end != 0 && !self.code_ended.load(Ordering::Acquire))
            .then(|| PoolTarget::Window { next: &self.sealed_next, end: self.sealed_end, used: &self.window_use[WIN_SEALED], seal: true })
    }

    /// The first band uses the negative half of the thunk's branch range.
    /// Once the thunks exist, a large prelink can use the positive half too.
    /// Reserve whole, as yet unused pages through the ordinary window cursor.
    /// The normal slot-word path remains available if a seal or a branch fails.
    /// The band starts at a multiple of `align`, so `size` bytes there fit.
    pub(super) fn upper_window(&self, size: u64, align: u64) -> Option<PoolTarget<'_>> { self.upper_band(size, align, false) }

    /// `upper_window` with room for `size` even where that ends past the reach of a branch to the
    /// thunks. The caller's code gets there in another way.
    pub(super) fn upper_window_past_reach(&self, size: u64, align: u64) -> Option<PoolTarget<'_>> { self.upper_band(size, align, true) }

    fn upper_band(&self, size: u64, align: u64, past_reach: bool) -> Option<PoolTarget<'_>> {
        if self.sealed_end == 0 || !self.slots.has_seg(0) || self.code_ended.load(Ordering::Acquire) { return None; }
        let page = os::mem::page_size();
        let align = align.max(page);
        let start = self.code_next.load(Ordering::Acquire).checked_next_multiple_of(align)?;
        let (forward, _) = pool_layout::branch_reach(heads::CALL);
        let mut top = self.slots.thunk(0).checked_add(forward + 4)?;
        if past_reach { top = top.max(start.checked_add(size)?.checked_next_multiple_of(page)?); }
        // As for a plain prelink reservation, keep the first-code margin
        // plus at least as much space as this new band takes.
        let left = self.code_end.saturating_sub(self.first_room()).saturating_sub(start);
        let end = top.min(start + left / 2) & !(page - 1);
        if self.sealed_upper.get().is_none() && size > end.saturating_sub(start) { return None; }
        let (next, end) = self.sealed_upper.get_or_init(|| {
            let at = self.code_next.try_update(Ordering::AcqRel, Ordering::Relaxed, |cur| {
                (cur.checked_next_multiple_of(align)?.checked_add(size)? <= end).then_some(end)
            }).ok()?;
            let base = at.next_multiple_of(align);
            if !os::mem::reserve_sealed_band(base, (end - base) as usize) {
                let _ = self.code_next.compare_exchange(end, at, Ordering::AcqRel, Ordering::Relaxed);
                return None;
            }
            Some((AtomicU64::new(base), end))
        }).as_ref()?;
        Some(PoolTarget::Window { next, end: *end, used: &self.window_use[WIN_SEALED], seal: true })
    }

    /// What a sealed batch takes of the band at the least: a page where pages seal
    /// (`os::mem::Seal::Pages`), else a byte.
    pub(super) fn seal_granule(&self) -> u64 {
        if os::mem::seal_kind() == os::mem::Seal::Pages { os::mem::page_size() } else { 1 }
    }

    /// Takes the sealed band (`os::mem::reserve_sealed_band`) from the code window right after the
    /// entry glue, before anything is written past it: the thunks reserved after it reach all of
    /// it with a direct branch (arm64: +-128 MiB; an x86-64 `rel32` reaches the whole window).
    pub(super) fn reserve_sealed_band(&mut self) {
        let at = self.code_next.load(Ordering::Relaxed);
        let len = SEALED_BAND.min(self.code_end.saturating_sub(at) / 4) & !(os::mem::page_size() - 1);
        if self.prog.ptr_bytes != 8 || len == 0 || !os::mem::reserve_sealed_band(at, len as usize) {
            return;
        }
        self.sealed_next = AtomicU64::new(at);
        self.sealed_end = at + len;
        self.code_next.store(at + len, Ordering::Relaxed);
    }

    /// `size` bytes of the code window at `align`, counted as what they are for (`kind`, WIN_NAMES).
    pub(super) fn code_bump(&self, kind: usize, size: u64, align: u64) -> u64 {
        self.try_code_bump(kind, size, align).unwrap_or_else(|| code_full(size))
    }

    pub(super) fn try_code_bump(&self, kind: usize, size: u64, align: u64) -> Option<u64> {
        let at = try_bump(&self.code_next, size, align, self.code_end)?;
        self.window_use[kind].fetch_add(size, Ordering::Relaxed);
        jit_obs().note_exec_range(at, at + size);
        Some(at)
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
    pub(crate) fn static_is_shared(&self, d: DefId) -> bool {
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
        // Preserve the relocation identity, but CTFE cannot read the host loader's storage.
        let value = if self.cache_target_only { 0 } else { addr as u64 };
        self.syms.intern(crate::syms::SymKind::Provided(format!("static:{key}")), value)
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
    #[cfg(feature = "cross-backends")]
    pub(crate) fn aot_foreign_sym_at(&self, addr: u64) -> Option<relax_backend::rir::Sym> {
        if (addr & 0xFF00_0000_0000_0000) != 0xEE00_0000_0000_0000 {
            return None;
        }
        let name = self.aot_foreign_addrs.lock().unwrap_or_else(|e| e.into_inner()).get(&addr)?.clone();
        Some(self.syms.intern(crate::syms::SymKind::Foreign(name), 0))
    }

    /// True if `addr` falls within any host-side memory owned by this unit (so an unresolved
    /// pointer there in AOT data capture is a missing relocation, not a literal target address).
    #[cfg(feature = "cross-backends")]
    pub(crate) fn is_host_unit_addr(&self, addr: u64) -> bool {
        (addr >= self.ro_base && addr < self.data_end)
            || self.in_rw(addr, 1)
            || (self.exec_size != 0 && addr >= self.exec_base && addr < self.exec_base + self.exec_size)
            || (addr & 0xFF00_0000_0000_0000) == 0xEE00_0000_0000_0000
    }

    /// Code references in a target cache need the declaration for their relocation,
    /// never a build-host address. Initializers still use foreign_sym and reject
    /// unresolved target pointers.
    pub(crate) fn foreign_code_sym(&self, d: DefId) -> Option<relax_backend::rir::Sym> {
        if !self.cache_target_only { return self.foreign_sym(d); }
        let name = self.link_name(d);
        let s = self.syms.target_import(d, name.clone());
        // Only a desktop cache runs with this host's libm, and only core's own declarations are
        // the float methods' (CSig::math).
        if self.prog.session.options.check_target == relax_session::options::CheckTarget::Host && self.prog.def(d).krate == self.core_crate {
            self.note_sincos(&name, |name| self.core_import(name));
        }
        Some(s)
    }

    /// The symbol bound to core's own declaration of the C function `name` (a target cache's or
    /// a pool's import).
    fn core_import(&self, name: &str) -> Option<relax_backend::rir::Sym> {
        let g = self.syms.foreign_defs.lock().unwrap_or_else(|e| e.into_inner());
        g.by_declaration.iter().find(|&(&d, _)| self.prog.def(d).krate == self.core_crate && self.link_name(d) == name).map(|(_, &id)| relax_backend::rir::Sym::new(id))
    }

    /// A C symbol (function or foreign static) as a symbol; a fn this host lacks is its
    /// panicking stand-in.
    pub fn foreign_sym(&self, d: DefId) -> Option<relax_backend::rir::Sym> {
        // one of the two may be the pool's and the other new in a live edit
        let find = |name: &str| self.core_import(name).or_else(|| self.syms.find_foreign(name));
        if let Some(sym) = self.bind_pool_foreign_if_known(d) {
            if self.prog.def(d).krate == self.core_crate {
                self.note_sincos(&self.link_name(d), find);
            }
            return Some(sym);
        }
        if self.aot_target {
            return Some(self.aot_foreign_sym(d));
        }
        let a = self.foreign_addr(d)?;
        let name = self.link_name(d);
        let missing = self.missing_stubs.lock().unwrap_or_else(|e| e.into_inner()).get(&name) == Some(&a);
        let k = if missing { crate::syms::SymKind::Missing(name) } else { crate::syms::SymKind::Foreign(name) };
        let s = self.syms.intern(k, a);
        crate::zone_alloc::kept_with(|| {
            self.syms.foreign_defs.lock().unwrap_or_else(|e| e.into_inner()).by_symbol.entry(s.id).or_insert(d);
        });
        if !missing {
            self.note_sincos(&self.link_name(d), find);
        }
        Some(s)
    }

    /// On a target whose libm has a combined `sincos` routine, registers it with the optimiser once
    /// the program names both `sinf` and `cosf` (or `sin` and `cos`): rustc's LLVM calls it for a
    /// sin and a cos of the same value in one block (passes::fuse_sincos). Darwin arm64:
    /// `__sincos_stret` / `__sincosf_stret` (two floats in d0/s0, d1/s1). x86-64 glibc: `sincos` /
    /// `sincosf` (results through pointers), called through `sincos_pair` / `sincosf_pair`, which
    /// return the two results in xmm0 and xmm1 as the combined call expects. `find`: the symbol of a
    /// C function the program named so far (a process symbol, or a target cache's import).
    pub(super) fn note_sincos(&self, name: &str, find: impl Fn(&str) -> Option<relax_backend::rir::Sym>) {
        if !SINCOS_TARGET {
            return;
        }
        let (sin, cos, wide) = match name {
            "sinf" | "cosf" => ("sinf", "cosf", false),
            "sin" | "cos" => ("sin", "cos", true),
            _ => return,
        };
        let both = sincos_name(wide);
        let (Some(sn), Some(cs)) = (find(sin), find(cos)) else { return };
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
            for i in b.insts {
                let Some(relax_backend::rir::CallRef { callee: relax_backend::rir::Callee::Fn(c), args: a, rets: r, .. }) = func.ops.as_call(i) else { continue };
                if a.len() != 1 || r.len() != 1 {
                    continue;
                }
                let FnKey::Inst(d, _) = self.fns[c as usize].key() else { continue };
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
            self.fns[id as usize].set_entry_ref(true, Ordering::Relaxed);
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
        self.rw_sym_in(self.rw_data(size, align), size, align, ty)
    }

    /// [`Unit::rw_sym`] for storage at `a` that the caller has reserved.
    pub(super) fn rw_sym_in(&self, a: u64, size: u64, align: u64, ty: Option<TyId>) -> relax_backend::rir::Sym {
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
        // (the sealed band's untaken rest is no one's)
        let band_left = self.sealed_end.saturating_sub(self.sealed_next.load(Ordering::Relaxed));
        let upper_left = self.sealed_upper.get().and_then(Option::as_ref)
            .map_or(0, |(next, end)| end.saturating_sub(next.load(Ordering::Relaxed)));
        let used = self.code_next.load(Ordering::Relaxed).saturating_sub(self.exec_base).saturating_sub(band_left + upper_left);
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
    /// module's twins, a slot an edit or an invalidation left without code): no O3 build, no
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
        let head = format!("the JIT code window is lean: {:.1} MB of it is left, less than the {:.1} MB the slots' first code has taken (with their thunks, the glue and the startup image). From now on only slots without code get code: no O3 builds, no rebuilds of slots that have code, and live edits wait for a restart. Code is never freed: slots built again and again filled it.", mb(left), mb(first));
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
        let mut v: Vec<(u32, u32, &str)> = self.fns.iter().filter(|f| f.version > 1).map(|f| (f.version, f.code_len, &*f.name())).collect();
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
/// (invalid.rs), the slots' thunks (a segment at a time), and glue (veneers,
/// trampolines, entries), global_asm blocks and the startup image.
pub(super) const WIN_CODE: usize = 0;

pub(super) const WIN_HOT: usize = 1;

pub(super) const WIN_GROUPS: usize = 2;

pub(super) const WIN_THUNKS: usize = 3;

pub(super) const WIN_GLUE: usize = 4;

/// pool code published sealed, in the sealed band (`Unit::sealed_window`)
pub(super) const WIN_SEALED: usize = 5;

pub(super) const WIN_KINDS: usize = 6;

pub(super) const WIN_NAMES: [&str; WIN_KINDS] = ["slot code", "O3 chunks", "group pages", "thunks", "glue and the startup image", "sealed pool code"];

/// The sealed band's size (`Unit::reserve_sealed_band`): with the thunks after it, within a
/// direct branch's reach.
const SEALED_BAND: u64 = 96 << 20;

/// the size of one O3 code chunk (`Unit::emit_hot`)
pub(super) const HOT_CHUNK: u64 = 1 << 20;

/// The start alignment of the code this thread installs now: O3 code's (`hot_align`), 16 for the
/// rest (most bodies are lower-tier code that runs cold: a line each would only grow the code window).
pub(super) fn code_start_align() -> u64 {
    if code_as_now().is_some_and(|k| matches!(k.tier, tier::O3 | tier::INSTRUMENTED_O3)) { hot_align() } else { 16 }
}

pub(super) fn bump(next: &AtomicU64, size: u64, align: u64, end: u64, full: &str) -> u64 {
    if let Some(at) = try_bump(next, size, align, end) {
        return at;
    }
    // (a constant that asks for more memory than the compiler has is a constant-evaluation
    // error, not a compiler bug: rustc's `MemoryExhausted`)
    std::panic::resume_unwind(Box::new(crate::infer::diagnostics::FatalError(format!("E0080: tried to allocate more memory than available to compiler ({full})"))));
}

/// `size` bytes at `align` from the bump `next` below `end`, lock-free; None when they do not fit.
pub(super) fn try_bump(next: &AtomicU64, size: u64, align: u64, end: u64) -> Option<u64> {
    let a = align.max(1);
    let mut cur = next.load(Ordering::Relaxed);
    loop {
        let at = cur.checked_next_multiple_of(a)?;
        let stop = at.checked_add(size).filter(|&stop| stop <= end)?;
        match next.compare_exchange_weak(cur, stop, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => {
                // where pages are committed on demand (Windows), the range becomes usable here
                os::mem::commit(at, size as usize);
                return Some(at);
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
    // The printed path omits the impl header and block owner of local constants.
    let mut h = crate::sip::Sip128::new();
    crate::stable::def_ident(&u.prog, d, &mut h);
    let mut s = format!("const:{}#{:032x}", u.prog.def_path(d), h.finish128());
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
    cache_lookup_checked(up, id, None).map(|(text, pc, relocs)| (text.bytes.into_owned(), pc.entries(), relocs))
}

pub(super) unsafe fn cache_lookup_checked<'src>(up: *mut Unit, id: u32, checked: Option<crate::cache::CheckedLink<'src, '_>>) -> Option<crate::cache::LinkedRow<'src>> {
    let _mem = crate::memstat::tag(crate::memstat::Tag::CacheLoad);
    let u = &mut *up;
    if matches!(*u.fns[id as usize].key(), FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn) {
        relax_codegen::warm::reason(id, "foreign veneer");
        return None;
    }
    if u.cache.is_none() { relax_codegen::warm::reason(id, "cache absent during nested lookup"); }
    // --check-first: cached code is no way around the check (a refused body is built, and its
    // build installs the error stub: install_built)
    if CHECK_FIRST.load(Ordering::Relaxed) && u.fns[id as usize].patch_gen() == 0 && !u.fns[id as usize].is_compiled() && !u.check_first_events(id).is_empty() {
        relax_codegen::warm::reason(id, "check-first refused");
        return None;
    }
    crate::cache::lookup_unit(up, id, checked)
}

/// Before replacing a file, restore any evicted closure owners while the old definition
/// still names its source. Compiled closures may later need RIR too (retier / inlining).
/// put_body moves these to old_bodies when a new version is checked.
pub(crate) unsafe fn preserve_closure_bodies(up: *mut Unit, files: &[u32]) -> Result<(), String> {
    let mut owners: Vec<(u32, u32)> = (&*up).closures_of_files(files).into_iter().filter_map(|id| match *(&*up).fns[id as usize].key() {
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
            if let FnKey::Inst(d, _) = u.fns[id as usize].key() {
                let file = u.prog.def(*d).file;
                if files.contains(&file) && done.insert((id, file)) { owners.push((id, file)); }
            }
        }
    }
    let mut seen_tys: std::collections::HashSet<TyId> = Default::default();
    // A mapped launch names few of its slots: a closure type's owner need not have one yet.
    if (&*up).hydrate.pool_bridge().is_some() {
        let u = &*up;
        let mut found = Vec::new();
        for &t in files.iter().filter_map(|f| u.closure_owners.types.get(f)).flatten() {
            if !concrete(&u.tcx, t) { continue; }
            let t = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), t);
            closures_named(&u.tcx, t, files, &mut seen_tys, &mut found);
        }
        for (file, d, args) in found {
            let owner = u.fn_id(FnKey::Inst(d, args));
            if done.insert((owner, file)) { owners.push((owner, file)); }
        }
    }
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
            if !concrete(&u.tcx, t) { continue; }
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
    let (now, at) = match f.key() {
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
        f.name(), code.tier_name(), code.origin_name(), f.is_compiled(), f.is_patched(Ordering::Relaxed), f.patch_gen(), u.copies_of(id).len(), if f.meta().rir.is_some() { "held" } else { "none" })
}

/// `t` names no parameter, variable or error: a type running code can have. A lifetime its own
/// signatures bind (a closure that takes a reference) is part of such a type.
fn concrete(tcx: &Tcx, t: TyId) -> bool {
    use crate::types::TypeFlags as F;
    !tcx.tys.flags(t).intersects(F::HAS_PARAM | F::HAS_INFER | F::HAS_ERROR) && !tcx.tys.has_escaping_bound_vars(t)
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
    if let Some((epoch, b)) = (&*up).front.desktop_parents.get().and_then(|parents| parents.get(&id)) {
        if epoch == (&*up).tcx.collect_epoch.load(Ordering::SeqCst) && (file == u32::MAX || b.file == file) {
            (&mut *up).put_body(id, b);
            return Ok(());
        }
    }
    let key = (&*up).fns[id as usize].key().clone();
    let body = match key {
        FnKey::Inst(d, args) => {
            let u = &mut *up;
            if file != u32::MAX && u.prog.def(d).file != file {
                return Err(format!("internal compiler error: closure parent body missing (its file version was replaced): {}", missing_owner_facts(up, id, file)));
            }
            let _o = crate::clock::origin("closure-owner");
            match take_ahead(u, d, &args) {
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
        if !matches!(*u.fns[id as usize].key(), FnKey::Inst(d, _) if u.prog.def(d).kind == DefKind::ForeignFn) && c.has(u, id) {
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
    /// Function record, with its local file ordinals resolved to this unit.
    Linked(Box<[u8]>, std::sync::Arc<[u32]>),
    Mapped(&'static [u8], std::sync::Arc<PcFiles>, Option<SnapshotCrc>),
}

/// Keep the checksum beside the immutable range it guards. Clones and reentrant
/// frame walks can repeat a check without waiting on an interrupted reader.
pub(super) struct SnapshotCrc {
    expected: u32,
    state: AtomicU8, // 0 unchecked, 1 valid, 2 invalid
}

impl Clone for SnapshotCrc {
    fn clone(&self) -> Self {
        Self { expected: self.expected, state: AtomicU8::new(self.state.load(Ordering::Relaxed)) }
    }
}

impl SnapshotCrc {
    fn new(expected: u32) -> Self {
        Self { expected, state: AtomicU8::new(0) }
    }

    fn valid(&self, bytes: &[u8]) -> bool {
        match self.state.load(Ordering::Relaxed) {
            0 => {
                let valid = relax_base::inflate::crc32(bytes) == self.expected;
                self.state.store(if valid { 1 } else { 2 }, Ordering::Relaxed);
                valid
            }
            n => n == 1,
        }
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
    pub files: std::sync::Arc<[u32]>,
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
            PcBytes::Own(b) | PcBytes::Linked(b, _) if !b.is_empty() && !crate::zone_alloc::slots_owns(b.as_ptr()) => {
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

    // Inline positions use offset u32::MAX. An overlong zero cannot be a
    // canonical offset delta. Leave the first position in plain form so
    // instruction lookups stop before they encounter the packed suffix.
    const INLINE_TAIL: [u8; 2] = [0x80, 0];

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
        let mut inline_tail = None;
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
            } else if o == u32::MAX && inline_tail.is_none() {
                inline_tail = Some(b.len());
            }
        }
        if let Some(start) = inline_tail {
            relax_base::lz4::pack_tail(b, start, &Self::INLINE_TAIL);
        }
    }

    /// The entries of the map whose bytes (`encode_to`'s) are `b`.
    pub fn decode(b: &[u8]) -> Vec<(u32, u64)> {
        Self::decode_bytes(b, None)
    }

    /// Retain the compact stream exactly once. Worker scratch is reused after
    /// installation, so neither the bytes nor the file table can borrow it.
    pub(crate) fn linked(b: &[u8], files: std::sync::Arc<[u32]>) -> Self {
        if b.is_empty() { return Self::default(); }
        crate::zone_alloc::slots_with(|| Self(PcBytes::Linked(b.into(), files)))
    }

    fn decode_bytes(b: &[u8], files: Option<&[u32]>) -> Vec<(u32, u64)> {
        let mut v = Vec::new();
        Self::for_each_byte_entry(b, files, |o, p| {
            v.push((o, p));
            true
        });
        v
    }

    /// What keeps the image a mapped map is read from mapped.
    pub fn keep(&self) -> Option<std::sync::Arc<PcFiles>> {
        self.files().cloned()
    }

    fn files(&self) -> Option<&std::sync::Arc<PcFiles>> {
        match &self.0 {
            PcBytes::Mapped(_, f, _) => Some(f),
            PcBytes::Own(_) | PcBytes::Linked(..) => None,
        }
    }

    /// The map whose bytes (`encode_to`'s) are `b`, read in place, its files indices into `files`.
    pub fn mapped(b: &'static [u8], files: std::sync::Arc<PcFiles>) -> PcMap {
        PcMap(PcBytes::Mapped(b, files, None))
    }

    pub(crate) fn mapped_checked(b: &'static [u8], files: std::sync::Arc<PcFiles>, crc: u32) -> Self {
        Self(PcBytes::Mapped(b, files, Some(SnapshotCrc::new(crc))))
    }

    /// Every (code offset, position) entry in order, until `f` answers false.
    pub fn each(&self, f: impl FnMut(u32, u64) -> bool) {
        self.for_each(f)
    }

    fn view(&self) -> (&[u8], Option<&[u32]>) {
        match &self.0 {
            PcBytes::Own(b) => (b, None),
            PcBytes::Linked(b, files) => (b, Some(files)),
            PcBytes::Mapped(b, files, None) => (b, Some(&files.files)),
            PcBytes::Mapped(b, files, Some(check)) => {
                if !check.valid(b) { return (&[], None); }
                (b, Some(&files.files))
            }
        }
    }

    pub(super) fn for_each(&self, f: impl FnMut(u32, u64) -> bool) {
        let (b, files) = self.view();
        Self::for_each_byte_entry(b, files, f)
    }

    fn for_each_byte_entry(b: &[u8], files: Option<&[u32]>, mut f: impl FnMut(u32, u64) -> bool) {
        let unpacked = std::cell::OnceCell::new();
        let mut b = b;
        let mut i = 0;
        let get = |b: &[u8], i: &mut usize| -> u64 {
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
            o = o.wrapping_add(get(b, &mut i) as u32);
            let z = get(b, &mut i);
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
            } else if o == u32::MAX && b[i..].starts_with(&Self::INLINE_TAIL) {
                if unpacked.get().is_some() { return; }
                let frame = &b[i + Self::INLINE_TAIL.len()..];
                let Some(tail) = relax_base::lz4::decompress_framed(frame, u32::MAX as usize) else { return };
                b = unpacked.get_or_init(|| tail);
                i = 0;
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
        let (b, files) = self.view();
        Self::decode_bytes(b, files)
    }

    pub fn bytes(&self) -> usize {
        match &self.0 {
            PcBytes::Own(b) => b.len(),
            PcBytes::Linked(b, files) => b.len() + std::mem::size_of_val(&**files),
            PcBytes::Mapped(..) => 0,
        }
    }

    /// The map's own bytes, if it has any (memory placement reports).
    pub fn own_ptr(&self) -> Option<*const u8> {
        match &self.0 {
            PcBytes::Own(b) | PcBytes::Linked(b, _) if !b.is_empty() => Some(b.as_ptr()),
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

/// The combined routine for f64 (`wide`) or f32, by its runtime symbol's name (`sincos_addr`).
fn sincos_name(wide: bool) -> &'static str {
    match (cfg!(target_vendor = "apple"), wide) {
        (true, false) => "__sincosf_stret",
        (true, true) => "__sincos_stret",
        (false, false) => "relax_sincosf_pair",
        (false, true) => "relax_sincos_pair",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::{CodeDigest, Dg, DigestOrigin};

    #[test]
    fn spans_that_touch_sync_as_one() {
        assert_eq!(joined_spans(&[(64, 8), (0, 16), (16, 16), (80, 4), (72, 8)]), [(0, 32), (64, 20)]);
        assert_eq!(joined_spans(&[(u64::MAX - 3, 4), (0, 4)]), [(0, 4), (u64::MAX - 3, 4)]);
        assert_eq!(joined_spans(&[]), []);
    }

    /// A span that the first band has no room for goes past the thunks: within a branch of them if it
    /// fits there, else only where its code can do without. One larger than half the window is refused.
    #[test]
    fn a_large_sealed_span_gets_a_band_past_the_thunks() {
        isolated_test!(a_large_sealed_span_gets_a_band_past_the_thunks);
        let (forward, _) = pool_layout::branch_reach(heads::CALL);
        for (mb, near) in [(100u64, true), (260, forward > 260 << 20), (3 << 10, false)] {
            let (u, _) = crate::jit::tests::unit_of("core", "#![no_std]\npub fn f() -> u64 { 1 }", &["f"], false);
            if u.sealed_end == 0 || !u.slots.has_seg(0) { return; }
            // Slabs may have larger pages than the system.
            let (len, align) = (mb << 20, 4 * os::mem::page_size());
            u.code_next.store(u.code_next.load(Ordering::Acquire).next_multiple_of(align) + os::mem::page_size(), Ordering::Release);
            let take = |to: PoolTarget<'_>| {
                let PoolTarget::Window { next, end, seal, .. } = to else { panic!() };
                assert!(seal);
                try_bump(next, len, align, end)
            };
            assert!(u.sealed_window().and_then(take).is_none(), "{mb} MB in the first band");
            let before = u.code_next.load(Ordering::Acquire);
            let at = u.upper_window(len, align).and_then(take);
            assert_eq!(at.is_some(), near, "{mb} MB");
            let at = at.or_else(|| {
                assert_eq!(u.code_next.load(Ordering::Acquire), before, "a refusal takes nothing");
                u.upper_window_past_reach(len, align).and_then(take)
            });
            assert_eq!(at.is_some(), mb < 1024, "{mb} MB");
            let Some(at) = at else { continue };
            let thunk = u.slots.thunk(0);
            assert!(at > thunk && at + len <= u.code_next.load(Ordering::Acquire));
            assert!([at, at + len - 1].into_iter().all(os::mem::sealed_code));
            assert_eq!(heads::jump((at + len - 8) & !7, thunk).is_some(), near);
        }
    }

    /// A target cache's sin and cos have no address, but the optimiser pairs them as a run's do.
    #[test]
    fn target_cache_pairs_sin_and_cos() {
        isolated_test!(target_cache_pairs_sin_and_cos);
        use relax_backend::{passes, rir::{CallRef, Callee}};
        if !SINCOS_TARGET { return; }
        crate::borrowck::lazy::disable_gandalf();
        let source = r#"#![no_std]
            pub mod libm { extern "C" { pub fn sinf(x: f32) -> f32; pub fn cosf(x: f32) -> f32; pub fn sin(x: f64) -> f64; pub fn cos(x: f64) -> f64; } }
            pub unsafe fn single(p: *mut [f32; 3]) { let x = (*p)[0]; let c = libm::cosf(x); let s = libm::sinf(x); *p = [x, s, c]; }
            pub unsafe fn double(p: *mut [f64; 3]) { let x = (*p)[0]; let s = libm::sin(x); let c = libm::cos(x); *p = [x, s, c]; }
        "#;
        let (mut u, ids) = crate::jit::tests::unit_of("core", source, &["single", "double"], false);
        u.cache_target_only = true;
        // SAFETY: the isolated process has this one unit, which outlives its use.
        unsafe { UNIT = &mut *u; }
        let bodies = ids.iter().zip([sincos_name(false), sincos_name(true)]).map(|(&id, both)| {
            assert!(prefront_slot(&u.front, id));
            let read = front_read("test sincos");
            let mut f = take_desktop_lowered(read.unit_of(&u.front), id, false, None).unwrap();
            passes::simplify(&u.session.options, &mut f, None, true, true);
            let calls: Vec<_> = f.blocks.iter().flat_map(|b| b.insts).filter_map(|i| f.ops.as_call(i)).map(|c: CallRef| c.callee).collect();
            let paired = calls.iter().filter(|c| matches!(c, Callee::Host(s) if u.syms.kind_ref(s.id) == Some(&crate::syms::SymKind::Rt(both)))).count();
            assert!(paired == 1 && !calls.iter().any(|c| matches!(c, Callee::CHost(..))), "{both}: {calls:?}");
            f
        }).collect::<Vec<_>>();
        u.cache_target_only = false;
        owner::call(owner::Class::Program, || {
            let entries: Vec<u64> = ids.iter().zip(&bodies).map(|(&id, f)| {
                let env = x64::Env { syms: u.syms.vals, sym_class: u.syms.classes, ..x64::Env::standalone(true) };
                let c = relax_codegen::native::compile(&u.session.options, f, &env).unwrap();
                u.install(id, &c.code, &c.relocs, vec![], 0).unwrap()
            }).collect();
            for i in -40..40 {
                let x = i as f64 * 0.37;
                let (mut single, mut double) = ([x as f32, 0.0, 0.0], [x, 0.0, 0.0]);
                // SAFETY: each body takes the address of its three floats.
                unsafe {
                    call_jit(&mut *u, entries[0], &mut single as *mut _ as u64).map_err(|p| p.message).unwrap();
                    call_jit(&mut *u, entries[1], &mut double as *mut _ as u64).map_err(|p| p.message).unwrap();
                }
                let near = |got: f64, want: f64, e: f64| assert!((got - want).abs() <= e, "{x}: {got} for {want}");
                near(single[1] as f64, (x as f32 as f64).sin(), f32::EPSILON as f64);
                near(single[2] as f64, (x as f32 as f64).cos(), f32::EPSILON as f64);
                near(double[1], x.sin(), f64::EPSILON);
                near(double[2], x.cos(), f64::EPSILON);
            }
        });
    }

    #[test]
    fn owned_cache_text_matches_borrowed_install() {
        isolated_test!(owned_cache_text_matches_borrowed_install);
        use relax_backend::rir::{part_trailer_words, unwind_info_words, Reloc, RelocAt, RelocKind};
        use std::borrow::Cow;
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("cache_text",
            "#![no_std] pub fn a() {} pub fn b() {} pub fn c() {}", &["a", "b", "c"], false);
        owner::call(owner::Class::Program, || {
            let mut bytes = vec![0; 32];
            let host = unwind_info_words(&[3], &[], &[], 32);
            let part = unwind_info_words(&[4], &[], &[], 64);
            let footer = part_trailer_words(16, part.len());
            bytes.extend(host.into_iter().chain(part).chain(footer).flat_map(u32::to_le_bytes));
            let field = RelocAt { at: 8, kind: RelocKind::Pool64, target: Reloc::Slot(ids[0]) };
            let a = u.install(ids[0], &bytes, &[field], vec![], 0).unwrap();
            assert_eq!(bytes[..32], [0; 32]);
            let b = u.install_unchecked(ids[1], Cow::Owned(bytes.clone()), &[field], &[], 0).unwrap();
            let mut expected = [0; 32];
            expected[8..16].copy_from_slice(&u.slots.table(ids[0]).to_le_bytes());
            for (id, at) in [(ids[0], a), (ids[1], b)] {
                assert_eq!(u.fns[id as usize].code_len, 32);
                // SAFETY: both installs own 32 immutable text bytes in the live unit.
                assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, 32) }, &expected);
                let tables = u.code.read().unwrap();
                assert_eq!(tables.unwind_at(at).unwrap().sp_off, 32);
                assert_eq!(tables.unwind_at(at + 16).unwrap().sp_off, 64);
            }
            // A second field inside the trailer fails after patching the first.
            let bad = [field, RelocAt { at: 32, ..field }];
            assert!(u.install_unchecked(ids[2], Cow::Owned(bytes), &bad, &[], 0).is_err());
            assert!(!u.fns[ids[2] as usize].is_compiled());
        });
    }

    #[test]
    fn pc_map_decode_with_files_matches_positions_and_variables() {
        use relax_backend::{dbgloc::pc_entries, rir::pos_with_ctx};
        let vars = [0x80, 0xff, 0, 9, 0x81, 3];
        let mut raw = vec![(3, pos_with_ctx(7, 5)), (321, 1 << 32 | 13), (322, 6 << 32 | 17)];
        raw.extend(pc_entries(&vars, 0));
        let mut b = Vec::new();
        PcMap::encode_to(&mut b, raw.iter().copied());
        assert_eq!(PcMap::decode(&b), raw);
        let unknown = (u32::MAX as u64) << 32;
        let mut mapped = vec![(3, pos_with_ctx(41 << 32 | 7, 5)), (321, unknown | 13), (322, unknown | 17)];
        mapped.extend(pc_entries(&vars, 41));
        let pc = PcMap::linked(&b, [41, u32::MAX].into());
        assert_eq!(pc.bytes(), b.len() + 8);
        b.fill(0);
        assert_eq!(pc.entries(), mapped);
        assert_eq!(pc.clone().into_slots().lookup(3), Some(mapped[0].1));
        assert_eq!(pc.lookup(321), Some(unknown | 13));
        assert!(PcMap::linked(&[], [].into()).entries().is_empty());
    }

    #[test]
    fn inline_tail_preserves_positions_and_stops_before_unpacking() {
        use relax_backend::rir::pos_with_ctx;
        let mut rows = vec![(3, 5), (11, pos_with_ctx(7, 3))];
        rows.extend(relax_backend::dbgloc::pc_entries(&[0x80, 0, 3, 4, 5], 0));
        let first = rows.len() + 1;
        for i in 0..512 {
            rows.push((u32::MAX, pos_with_ctx(9, i % 4)));
            rows.push((u32::MAX, 1 << 32 | 13));
        }
        let mut b = vec![99];
        PcMap::encode_to(&mut b, rows.iter().copied());
        assert_eq!(b[0], 99);
        let b = &b[1..];
        let mut prefix = Vec::new();
        PcMap::encode_to(&mut prefix, rows[..first].iter().copied());
        assert_eq!(&b[..prefix.len()], &prefix);
        assert!(b[prefix.len()..].starts_with(&PcMap::INLINE_TAIL));
        assert_eq!(PcMap::decode(b), rows);
        let pc = PcMap::linked(b, [6, 8].into());
        assert_eq!(pc.lookup(11), Some(pos_with_ctx(6 << 32 | 7, 3)));
        assert_eq!(pc.entries().last(), Some(&(u32::MAX, 8 << 32 | 13)));
        let cut = PcMap::linked(&b[..prefix.len() + 2], [6, 8].into());
        assert_eq!(cut.lookup(11), pc.lookup(11));
        assert_eq!(cut.entries(), pc.entries()[..first]);
    }

    #[test]
    fn snapshot_checks_follow_clones_and_interleaved_trailers() {
        use relax_base::inflate::crc32;
        use std::sync::{Arc, OnceLock};

        let files = Arc::new(PcFiles { files: [3].into(), keep: Box::new(()) });
        let bytes = &[1, 2];
        let good = PcMap::mapped_checked(bytes, files.clone(), crc32(bytes));
        let bad = PcMap::mapped_checked(bytes, files, crc32(bytes) ^ 1);
        for map in [good.clone(), good] { assert_eq!(map.lookup(1), Some(3 << 32 | 1)); }
        assert!(bad.entries().is_empty());
        assert!(bad.clone().entries().is_empty());

        static WORDS: OnceLock<Vec<u8>> = OnceLock::new();
        let trailer = WORDS.get_or_init(|| relax_backend::rir::unwind_info_words(&[3], &[], &[], 32)
            .into_iter().flat_map(u32::to_le_bytes).collect());
        let crc = crc32(trailer);
        let mut tables = CodeTables::default();
        tables.add_image_unwind_in_kept(0x2000, trailer, Some(crc ^ 1));
        tables.add_image_unwind_in_kept(0x1000, trailer, Some(crc));
        tables.add_image_unwind_in_kept(0x1800, trailer, None);
        assert!(tables.image_unwind_at(0x1000).is_some());
        assert!(tables.image_unwind_at(0x1800).is_some());
        assert!(tables.image_unwind_at(0x2000).is_none());
        tables.add_image_unwind_in_kept(0x2000, trailer, None);
        assert!(tables.image_unwind_at(0x2000).is_some(), "the latest trailer owns its own check");
    }

    #[test]
    fn install_prelinked_batch_o3_hot_first_partition_matches_sorted() {
        use crate::cache::{PrelinkBatch, PrelinkedSlot};
        use relax_backend::rir::{part_trailer_words, unwind_info_words};
        use std::sync::{Arc, OnceLock};

        fn slot(id: u32, at: u64, o3: bool) -> PrelinkedSlot {
            PrelinkedSlot {
                id, at, len: 48, trailer: &[], part_trailer: None, trailer_crc32: None, part_trailer_crc32: None, pc: PcMap::default(), refs_meta: RefsMeta::EMPTY,
                inlined: (0, 0), kept: (0, 0), o3, o2: false, base: false,
                kind: None, digest: None,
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
        let file_set = || Arc::new(PcFiles { files: Default::default(), keep: Box::new(()) });
        for i in [1, 2] {
            batch.slots[i].trailer = trailer;
            batch.slots[i].pc = PcMap::mapped(&[], file_set());
        }
        tables.install_prelinked_batch(&batch, true, &fns);
        assert_eq!(tables.index.iter().map(|e| e.0).collect::<Vec<_>>(), [0x100, 0x1000, 0x2000, 0x3000]);
        assert_eq!(tables.installs.iter().map(|i| i.0).collect::<Vec<_>>(), [0, 2, 3, 1]);
        assert_eq!(tables.inlined_at(0x1000), Some(&[][..]), "O3 recorded no inlines");
        assert_eq!(tables.inlined_at(0x2000), Some(&[Callee::from_slot(6)][..]));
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
        fns[4].set_compiled(true);
        later.slots.retain(|s| !fns[s.id as usize].is_compiled());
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
        let mixed = [Callee::from_slot(3), Callee::try_from_ident(126, 0x00ff_ffff).unwrap()];
        tables.note_inlined(0x4000, &mixed);
        assert_eq!(tables.refs_at(0x4000).unwrap().taken(), &[20]);
        tables.add(0x4000, 16, 6, None, None, CodeKind::default(), false);
        assert!(tables.refs_unindexed.is_empty() && tables.inlined_unindexed.is_empty());
        assert_eq!(tables.refs_at(0x4000).unwrap().taken(), &[20]);
        assert_eq!(tables.inlined_at(0x4000), Some(&mixed[..]));
        tables.note_refs(0x4000, taken(21));
        tables.note_inlined::<Callee>(0x4000, &[]);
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
            t.note_inlined(at, &[3u32, 4]);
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
        assert!(t.unwind_at(retired_at).is_some_and(|i| i.sp_off == 32), "and its unwind info");
        assert_eq!(t.inlined_at(retired_at), Some(&[Callee::from_slot(3), Callee::from_slot(4)][..]), "and the slots it inlined");
        assert_eq!(t.version_of(active_at).map(|v| (v.0, v.1)), Some((3, 3)), "every install is still counted");
        assert_eq!(t.retire_superseded(&active), (0, 0), "nothing more to let go");
    }

    use crate::cache::pool_reloc::Local;
    use pool_layout::Bind;
    use relax_pool_wire::{NeverCancel, RelocField, RelocRole, WireReloc};

    /// Where a test body's direct call field starts, and its field: an arm64 `bl` at 4, an x64
    /// `call rel32` whose opcode is at 1.
    const CALL: u32 = if cfg!(target_arch = "aarch64") { 4 } else { 2 };
    const BRANCH: RelocField = if cfg!(target_arch = "aarch64") { RelocField::A64Branch26 } else { RelocField::X64Branch32 };

    /// 32 bytes of host code with a direct call at CALL and a zero pool word at 8, followed by a
    /// joined body's unwind records: the host's (frame `sp`) for its first 16 bytes and the part's
    /// (frame `part_sp`) for the rest. `pad` is the host's landing pad.
    fn pool_body(sp: u32, part_sp: u32, pad: u32) -> Vec<u8> {
        use relax_backend::rir::{part_trailer_words, unwind_info_words};
        let mut b: Vec<u8> = if cfg!(target_arch = "aarch64") {
            [0xd503_201f_u32, 0x9400_0000, 0, 0, 0xd503_201f, 0xd503_201f, 0xd503_201f, 0xd503_201f].iter().flat_map(|w| w.to_le_bytes()).collect()
        } else {
            let mut b = vec![0x90; 32];
            b[1..6].copy_from_slice(&[0xe8, 0, 0, 0, 0]);
            b[8..16].fill(0);
            b
        };
        let host = unwind_info_words(&[3], &[(8, pad)], &[], sp);
        let part = unwind_info_words(&[4], &[(4, 8)], &[], part_sp);
        let footer = part_trailer_words(16, part.len());
        b.extend(host.into_iter().chain(part).chain(footer).flat_map(u32::to_le_bytes));
        b
    }

    fn pool_relocs() -> [WireReloc; 2] {
        [WireReloc { off: CALL, field: BRANCH, role: RelocRole::Sym, local: 0, addend: 0 },
            WireReloc { off: 8, field: RelocField::Pool64, role: RelocRole::Sym, local: 1, addend: 0 }]
    }

    fn pool_batch<'a>(code: &'a [PoolCode<'a>], workers: usize) -> PoolBatch<'a> {
        PoolBatch { code, target: PoolTarget::Reserve, tls_key: None, tls_slow: None, resume: None, separate_groups: None, strict_wx: false, workers }
    }

    fn body_kind(id: u32, tier: u8, twin: bool) -> PoolCodeKind {
        PoolCodeKind::Body { id, kind: CodeKind::new(tier, origin::FRESH), twin }
    }

    /// Where the direct call of the linked body at `at` lands.
    fn call_dest(at: u64) -> u64 {
        let pc = at + CALL as u64;
        // SAFETY: the published batch maps the body's bytes readable.
        let word = |a: u64| unsafe { std::ptr::read_unaligned(a as *const u32) };
        if cfg!(target_arch = "aarch64") {
            pc.wrapping_add_signed(((word(pc) as i32) << 6 >> 6) as i64 * 4)
        } else {
            (pc + 4).wrapping_add_signed(word(pc) as i32 as i64)
        }
    }

    /// Code that is not sealed (MakepadOS, a demand's own batch) has no pads. A pad keeps the room
    /// `prelink_size` leaves an entry for alignment.
    #[test]
    fn only_sealed_batches_have_entry_pads() {
        let (next, used) = (AtomicU64::new(0), AtomicU64::new(0));
        let pads = |target| PoolBatch { target, ..pool_batch(&[], 1) }.entry_pads();
        let window = |seal| PoolTarget::Window { next: &next, end: 0, used: &used, seal };
        assert_eq!(pads(PoolTarget::Reserve), 0);
        assert_eq!(pads(window(false)), 0);
        assert_eq!(pads(window(true)), if cfg!(target_arch = "aarch64") { 8 } else { 12 });
        assert!(heads::PAD_LEAD < pool_layout::ISLAND_ALIGN);
        assert_eq!(heads::entry_pad(7).len() as u64, heads::PAD_LEAD);
    }

    #[test]
    fn startup_workers_keep_self_references_and_reachable_islands() {
        let region = os::mem::try_reserve_code(1 << 20, 0).unwrap();
        let base = region.base();
        let (next, used) = (AtomicU64::new(base), AtomicU64::new(0));
        let target = PoolTarget::Window { next: &next, end: base + 1024, used: &used, seal: false };
        let code = pool_body(32, 64, 12);
        let relocs = pool_relocs();
        let far = if base > 1 << 32 { 0x1000 } else { 1 << 40 };
        let binds = [Bind::Fixed(Local::Symbol(far)), Bind::Item(0)];
        let other = [Bind::Fixed(Local::Symbol(far)), Bind::Item(1)];
        let first = PoolCode { kind: body_kind(0, tier::O1, false), code: &code, relocs: &relocs, binds: &binds, align: 16, group: None };
        let pieces = [first, PoolCode { kind: body_kind(1, tier::O1, false), binds: &other, ..first }];
        let batch = PoolBatch { target, ..pool_batch(&pieces, 2) };
        for offsets in [&[0, 0], &[0, 1024], &[16, 512]] {
            assert_eq!(link_startup_batch(&batch, offsets, &NeverCancel).unwrap_err(), layout_err(pool_layout::LayoutError::Window));
            assert_eq!(next.load(Ordering::Relaxed), base);
        }
        let result = link_startup_batch(&batch, &[0, 512], &NeverCancel).unwrap();
        assert_eq!(result.at, [base, base + 512]);
        assert_eq!(result.islands, 2);
        for &at in &result.at {
            let dest = call_dest(at);
            assert!(at + 32 <= dest && dest + 16 <= at + 512);
            // SAFETY: the published body and its own island lie in this live reservation.
            unsafe {
                assert_eq!(std::ptr::read_unaligned((at + 8) as *const u64), at);
                assert_eq!(std::slice::from_raw_parts(dest as *const u8, 16), pool_layout::island_code(HOST_ARCH, far));
            }
        }
        // SAFETY: the joined batch initializes the entire gap too.
        let gap = unsafe { std::slice::from_raw_parts((base + 48) as *const u8, 512 - 48) };
        let trap = if cfg!(target_arch = "aarch64") { 0 } else { 0xcc };
        assert!(gap.iter().all(|&b| b == trap));

        let invalid = [pieces[0], PoolCode { align: 24, ..pieces[1] }];
        let target = PoolTarget::Window { next: &next, end: base + 2048, used: &used, seal: false };
        let batch = PoolBatch { code: &invalid, target, ..batch };
        let fault = os::mem::inject::fail(os::mem::inject::Op::Sync, None, os::mem::CodeMemError::SyncFailed);
        assert_eq!(link_startup_batch(&batch, &[0, 512], &NeverCancel).unwrap_err(),
            layout_err(pool_layout::LayoutError::Align { item: 1, align: 24 }));
        assert_eq!(fault.hits(), 0, "a refused run leaves every range unpublished");
    }

    #[test]
    fn parallel_pool_validation_preserves_the_failing_item() {
        let code = pool_body(32, 64, 12);
        let first = PoolCode { kind: body_kind(0, tier::O1, false), code: &code, relocs: &[], binds: &[], align: 16, group: None };
        let pieces = [first, first, PoolCode { code: &code[..32], ..first }, first];
        let err = link_pool_batch(None, &pool_batch(&pieces, 2), &NeverCancel).unwrap_err();
        assert_eq!(err, PoolPublishError::Unwind { item: 2, what: "a body without its unwind record" });
    }

    #[test]
    fn startup_edges_follow_their_bodies_when_inserted_before_old_code() {
        let mut t = CodeTables::default();
        t.add(0x400, 8, 4, None, None, CodeKind::default(), false);
        t.note_inlined(0x400, &[40u32]);
        let mut list = RefList::default();
        list.slots.push(4);
        t.note_pool_refs(0x400, &mut list);
        let bytes = pool_body(32, 64, 12);
        let entries = [1u32, 2].into_iter().map(|id| {
            let mut list = RefList::default();
            list.slots.extend([id + 1, id, id]);
            let split = relax_backend::rir::split_unwind_info(&bytes);
            PoolEntry {
                at: u64::from(id) << 8, len: 32, id, kind: CodeKind::default(), twin: false,
                unwind: split.host.unwrap(), part: split.part,
                edges: Some((CodeRefs::new(list), if id == 1 { &[10] } else { &[20] })),
            }
        }).collect();
        t.add_pool_batch((0x100, 0x300), entries, &[], 0).unwrap();
        for (at, slots, inline) in [(0x100, &[1, 2][..], 10u32), (0x200, &[2, 3], 20), (0x400, &[4], 40)] {
            assert_eq!(t.refs_at(at).unwrap().slots(), slots);
            assert_eq!(t.inlined_at(at).unwrap(), &[Callee::from(inline)]);
        }
    }

    #[test]
    fn pool_batch_reuses_reference_sets_without_changing_their_contents() {
        let mut tables = CodeTables::default();
        let mut refs = RefList::default();
        let fill = |refs: &mut RefList| {
            refs.slots.extend([11, 3, 11]);
            refs.slot(7, true);
            refs.slot(7, true);
            refs.data.extend([9, 3, 9]);
            refs.statics.extend([5, 6, 5]);
            refs.notes.extend([4, 4, 3]);
        };
        let expected = {
            let mut list = RefList::default();
            fill(&mut list);
            CodeRefs::new(list)
        };
        fill(&mut refs);
        let allocation = refs.slots.as_ptr();
        for at in [0x100, 0x200, 0x300] {
            tables.add(at, 8, 0, None, None, CodeKind::default(), false);
            tables.note_pool_refs(at, &mut refs);
            assert_eq!(refs.slots.as_ptr(), allocation);
            if at == 0x100 { refs.taken.extend([8, 8]); }
        }
        let all = tables.refs_at(0x100).unwrap();
        assert_eq!(all.ids, &*expected.ids);
        assert_eq!(all.ends, expected.ends);
        let taken = tables.refs_at(0x200).unwrap();
        assert_eq!(taken.ids, &[8]);
        assert_eq!(taken.taken(), &[8]);
        assert!(taken.slots().is_empty());
        assert!(tables.refs_at(0x300).unwrap().ids.is_empty());

        fill(&mut refs);
        tables.note_pool_refs(0x400, &mut refs);
        assert_eq!(tables.refs_at(0x400).unwrap().ids, &*expected.ids);
        tables.add(0x400, 8, 0, None, None, CodeKind::default(), false);
        assert_eq!(tables.refs_at(0x400).unwrap().ends, expected.ends);
    }

    /// Two batches, the second superseding a slot of the first, between entries already in the
    /// tables: every list stays sorted, both versions keep their code ranges, versions and both
    /// unwind records (the joined part's too), glue keeps its frame, a jump piece takes no entry,
    /// and the published bytes are linked for their final address, a far call through its island.
    #[test]
    fn pool_batches_publish_sorted_unwind_and_keep_old_versions() {
        let tables = std::sync::RwLock::new(CodeTables::default());
        {
            let mut t = tables.write().unwrap();
            t.add(0x1000, 16, 9, None, None, CodeKind::default(), false);
            t.add(u64::MAX - 0x1000, 16, 9, None, None, CodeKind::default(), false);
        }
        let (far, value) = (0x1000u64, 0x1234_5678_9abc_u64);
        let binds = [Bind::Fixed(Local::Symbol(far)), Bind::Fixed(Local::Symbol(value))];
        let relocs = pool_relocs();
        let (v1, other, v2) = (pool_body(32, 64, 12), pool_body(16, 16, 0), pool_body(48, 80, 12));
        let (glue, jump) = (vec![0u8; 16], vec![0u8; 32]);
        fn piece<'a>(kind: PoolCodeKind, code: &'a [u8], relocs: &'a [WireReloc], binds: &'a [Bind], align: u64) -> PoolCode<'a> {
            PoolCode { kind, code, relocs, binds, align, group: None }
        }
        let first = [
            piece(body_kind(1, tier::O1, false), &v1, &relocs, &binds, 16),
            piece(body_kind(2, tier::O1, true), &other, &[], &[], 16),
            piece(PoolCodeKind::Glue { frame: 16, name: "relax::pool test glue" }, &glue, &[], &[], 16),
            piece(PoolCodeKind::Jump, &jump, &[], &[], 32),
        ];
        let b1 = publish_pool_batch(&tables, &pool_batch(&first, 2), &NeverCancel).unwrap();
        let second = [piece(body_kind(1, tier::O3, false), &v2, &relocs, &binds, 64)];
        let b2 = publish_pool_batch(&tables, &pool_batch(&second, 1), &NeverCancel).unwrap();
        let t = tables.read().unwrap();
        let starts: Vec<u64> = t.index.iter().map(|e| e.0).collect();
        assert_eq!(starts.len(), 5);
        assert!(starts.windows(2).all(|w| w[0] < w[1]), "one sorted index: {starts:x?}");
        assert_eq!((starts[0], starts[4]), (0x1000, u64::MAX - 0x1000), "both batches went between the older entries");
        assert_eq!((t.kinds.len(), t.installs.len(), t.unwind.len(), t.digests.len(), t.refs_meta.len(), t.inlined_spans.len()), (5, 5, 5, 5, 5, 5));
        assert!(t.parts.windows(2).all(|w| w[0].0 < w[1].0), "parts sorted");
        let mut published = 0;
        for (at, sp, part_sp, version, batch) in [(b1.at[0], 32, 64, 1, &b1), (b2.at[0], 48, 80, 2, &b2)] {
            assert_eq!(t.entry_at(at + 4), Some((at, 32, 1)), "each version keeps its code range");
            assert_eq!(t.version_of(at).map(|v| (v.0, v.1)), Some((version, 2)));
            assert_eq!(t.unwind_at(at).map(|i| (i.sp_off, i.pads.to_vec())), Some((sp, vec![(8, 12)])), "and its own unwind record");
            assert_eq!(t.unwind_at(at + 16).map(|i| i.sp_off), Some(part_sp), "and its part's");
            assert_eq!(t.saved_regs_at(at + 4), Some((at, vec![3])));
            assert_eq!(t.saved_regs_at(at + 20), Some((at + 16, vec![4])), "a pc in the part unwinds by the part");
            assert_eq!(t.code_bounds(at + 4), Some((at, at + 16)));
            assert!(t.parts.contains(&(at, 16)));
            // SAFETY: the batch maps its bodies readable while it lives.
            let pool = unsafe { std::ptr::read_unaligned((at + 8) as *const u64) };
            assert_eq!(pool, value, "the pool word is linked");
            let dest = call_dest(at);
            let kind = if cfg!(target_arch = "aarch64") { relax_backend::rir::RelocKind::A64Branch26 } else { relax_backend::rir::RelocKind::X64Branch32 };
            let pc = at + CALL as u64 + if cfg!(target_arch = "aarch64") { 0 } else { 4 };
            if relax_backend::rir::branch_reaches(kind, pc, far) {
                assert_eq!((dest, batch.islands), (far, 0));
            } else {
                assert!(dest >= batch.base && dest + 16 <= batch.base + batch.len, "the island is in the batch");
                // SAFETY: as above, for the island.
                let island = unsafe { std::slice::from_raw_parts(dest as *const u8, 16) };
                assert_eq!(island, pool_layout::island_code(HOST_ARCH, far), "the far call lands on an island that jumps to it");
                assert_eq!(batch.islands, 1);
            }
            published += 1;
        }
        assert_eq!(published, 2);
        assert!(t.is_twin(b1.at[1]) && !t.is_twin(b1.at[0]));
        assert_eq!(t.glue_at(b1.at[2] + 4), Some((16, "relax::pool test glue")));
        assert_eq!(t.entry_at(b1.at[3]), None, "a jump piece has no entry");
        assert_eq!(b1.at[3] % 32, 0);
        assert_eq!(t.kind_of(b2.at[0]).tier, tier::O3);
    }

    /// A refused reservation, write or sync, a relocation that fails at the final address, and
    /// every check made before reserving all leave nothing: no code tables entry, no unwind record,
    /// the reservation given back. Checks before reserving never reach the reservation. The next
    /// clean batch publishes.
    #[test]
    fn pool_batch_failures_leave_nothing() {
        use os::mem::inject::{self, Op};
        use os::mem::CodeMemError;
        let tables = std::sync::RwLock::new(CodeTables::default());
        let empty = |tables: &std::sync::RwLock<CodeTables>| {
            let t = tables.read().unwrap();
            t.index.is_empty() && t.unwind_starts().next().is_none() && t.parts.is_empty() && t.glue.is_empty()
                && t.twins.is_empty() && t.next_install == 0
        };
        let binds = [Bind::Fixed(Local::Symbol(0x1000)), Bind::Fixed(Local::Symbol(7))];
        let relocs = pool_relocs();
        let code = pool_body(32, 64, 12);
        let glue = vec![0u8; 16];
        let pieces = [
            PoolCode { kind: body_kind(1, tier::O1, true), code: &code, relocs: &relocs, binds: &binds, align: 16, group: None },
            PoolCode { kind: PoolCodeKind::Glue { frame: 16, name: "relax::pool test glue" }, code: &glue, relocs: &[], binds: &[], align: 16, group: None },
        ];
        let caps = os::mem::code_mem_caps();
        for (op, err, stage) in [(Op::Reserve, CodeMemError::OutOfMemory, PoolPublishStage::Reserve), (Op::Write, CodeMemError::ProtectFailed, PoolPublishStage::Write),
            (Op::Sync, CodeMemError::SyncFailed, PoolPublishStage::Sync)]
        {
            let fault = inject::fail(op, None, err);
            let failed = publish_pool_batch(&tables, &pool_batch(&pieces, 2), &NeverCancel).unwrap_err();
            // The first range is written on this thread; the second may be too if no worker takes it.
            let hits = fault.hits();
            assert!(hits == 1 || (op == Op::Write && hits == 2), "{op:?}: {hits} hits");
            drop(fault);
            let PoolPublishError::Mem { stage: s, err: e, at } = failed else { panic!("{op:?}: {failed}") };
            assert_eq!((s, e, at == 0), (stage, err, op == Op::Reserve));
            if at != 0 && caps.strict_wx {
                // SAFETY: a sync reads nothing and writes nothing of the range.
                assert_eq!(unsafe { os::mem::try_sync_icache(at, 1) }, Err(CodeMemError::InvalidRange), "{op:?}: the failed batch's code memory is given back");
            }
            assert!(empty(&tables), "{op:?}: nothing registered");
        }

        // A field the final address cannot encode fails while filling, after the reservation.
        let imm = [WireReloc { off: 12, field: RelocField::Imm32, role: RelocRole::Sym, local: 0, addend: 0 }];
        let wide = [Bind::Fixed(Local::Symbol(1 << 40))];
        let unencodable = [PoolCode { relocs: &imm, binds: &wide, ..pieces[0] }];
        assert_eq!(publish_pool_batch(&tables, &pool_batch(&unencodable, 1), &NeverCancel).err(),
            Some(PoolPublishError::Reloc { item: 0, err: crate::cache::pool_reloc::RelocError::Range(12) }));
        assert!(empty(&tables));

        // Refused before any reservation: the tripwire never fires.
        let tripwire = inject::fail(Op::Reserve, None, CodeMemError::OutOfMemory);
        let no_trailer = code[..32].to_vec();
        let far_pad = pool_body(32, 64, 40);
        let in_trailer = [WireReloc { off: 32, field: RelocField::Pool64, role: RelocRole::Sym, local: 0, addend: 0 }];
        let item_slot = [WireReloc { off: 8, field: RelocField::Pool64, role: RelocRole::Slot, local: 0, addend: 0 }];
        let to_item = [Bind::Item(0)];
        let cases: [(PoolCode<'_>, PoolPublishError); 5] = [
            (PoolCode { code: &no_trailer, relocs: &[], binds: &[], ..pieces[0] }, PoolPublishError::Unwind { item: 0, what: "a body without its unwind record" }),
            (PoolCode { code: &far_pad, ..pieces[0] }, PoolPublishError::Unwind { item: 0, what: "a landing pad outside its function" }),
            (PoolCode { relocs: &in_trailer, ..pieces[0] }, PoolPublishError::Reloc { item: 0, err: crate::cache::pool_reloc::RelocError::Bounds(32) }),
            (PoolCode { relocs: &item_slot, binds: &to_item, ..pieces[0] },
                PoolPublishError::Layout(pool_layout::LayoutError::Item { item: 0, what: "a batch item bound to a role that names no code" })),
            (PoolCode { align: 24, ..pieces[0] }, PoolPublishError::Layout(pool_layout::LayoutError::Align { item: 0, align: 24 })),
        ];
        for (piece, expected) in cases {
            assert_eq!(publish_pool_batch(&tables, &pool_batch(&[piece], 1), &NeverCancel).err(), Some(expected));
            assert_eq!(link_pool_batch(None, &pool_batch(&[piece], 1), &NeverCancel).err(), Some(expected));
        }
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert_eq!(publish_pool_batch(&tables, &pool_batch(&pieces, 1), &cancelled).err(), Some(PoolPublishError::Cancelled));
        assert_eq!(link_pool_batch(None, &pool_batch(&pieces, 1), &cancelled).err(), Some(PoolPublishError::Cancelled));
        let strict = publish_pool_batch(&tables, &PoolBatch { strict_wx: true, ..pool_batch(&pieces, 1) }, &NeverCancel);
        if caps.strict_wx {
            assert_eq!(strict.err(), Some(PoolPublishError::Mem { stage: PoolPublishStage::Reserve, err: CodeMemError::OutOfMemory, at: 0 }), "a strict W^X claim stands here");
        } else {
            assert_eq!(strict.err(), Some(PoolPublishError::Unsupported("strict W^X")), "a strict W^X claim is refused on a writable executable view");
        }
        assert_eq!(tripwire.hits(), u32::from(caps.strict_wx), "only the batch that passed every check reached the reservation");
        drop(tripwire);
        assert!(empty(&tables));

        let clean = publish_pool_batch(&tables, &pool_batch(&pieces, 2), &NeverCancel).unwrap();
        let t = tables.read().unwrap();
        assert_eq!((t.index.len(), t.glue.len(), t.parts.len(), t.next_install), (1, 1, 1, 1), "the next clean batch publishes");
        assert!(t.unwind_at(clean.at[0]).is_some() && t.unwind_at(clean.at[0] + 16).is_some() && t.is_twin(clean.at[0]));
    }

    /// More single-body batches than macOS has code regions (64) all live in one window of one
    /// reservation: each is linked, registered and synced in its own subrange, none is a
    /// reservation, and a batch the window cannot hold is refused before anything is written.
    #[test]
    fn window_batches_share_one_code_region() {
        const BATCHES: usize = 160;
        let tables = std::sync::RwLock::new(CodeTables::default());
        let region = os::mem::try_reserve_code(1 << 20, 0).unwrap();
        let (next, used) = (AtomicU64::new(region.base()), AtomicU64::new(0));
        let end = region.base() + region.code_len() as u64;
        let target = PoolTarget::Window { next: &next, end, used: &used, seal: false };
        let value = 0x5eed_0000_u64;
        let binds = [Bind::Fixed(Local::Symbol(region.base())), Bind::Fixed(Local::Symbol(value))];
        let relocs = pool_relocs();
        let code = pool_body(32, 64, 12);
        let mut starts = Vec::with_capacity(BATCHES);
        for id in 0..BATCHES as u32 {
            let piece = [PoolCode { kind: body_kind(id, tier::O1, false), code: &code, relocs: &relocs, binds: &binds, align: 16, group: None }];
            let b = publish_pool_batch(&tables, &PoolBatch { target, ..pool_batch(&piece, 1) }, &NeverCancel).unwrap();
            assert!(b.memory.is_none() && b.base >= region.base() && b.base + b.len <= end, "batch {id} is a subrange of the window");
            // SAFETY: the window's region maps the published body readable while it lives.
            assert_eq!(unsafe { std::ptr::read_unaligned((b.at[0] + 8) as *const u64) }, value, "batch {id} is linked");
            // SAFETY: a sync reads nothing and writes nothing of the range.
            assert_eq!(unsafe { os::mem::try_sync_icache(b.at[0], 32) }, Ok(()), "batch {id} is in a registered code region");
            starts.push(b.at[0]);
        }
        assert!(starts.windows(2).all(|w| w[0] < w[1]), "subranges follow each other");
        let taken = used.load(Ordering::Relaxed);
        assert!(taken > 0 && taken <= next.load(Ordering::Relaxed) - region.base(), "the window counts what it handed out");
        let t = tables.read().unwrap();
        assert_eq!(t.index.len(), BATCHES);
        assert!(starts.iter().enumerate().all(|(id, &at)| t.entry_at(at + 4) == Some((at, 32, id as u32)) && t.unwind_at(at + 16).is_some()));
        drop(t);
        let full = PoolTarget::Window { next: &next, end: next.load(Ordering::Relaxed) + 8, used: &used, seal: false };
        let piece = [PoolCode { kind: body_kind(0, tier::O1, false), code: &code, relocs: &relocs, binds: &binds, align: 16, group: None }];
        assert_eq!(publish_pool_batch(&tables, &PoolBatch { target: full, ..pool_batch(&piece, 1) }, &NeverCancel).err(),
            Some(PoolPublishError::Mem { stage: PoolPublishStage::Reserve, err: os::mem::CodeMemError::OutOfMemory, at: 0 }));
        assert_eq!(tables.read().unwrap().index.len(), BATCHES, "a refused batch registers nothing");
    }
}
