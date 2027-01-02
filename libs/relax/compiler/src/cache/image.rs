//! The startup image of a manifest (cache.rs): the code of the slots a program's start installed
//! before its first present, stored once in the manifest entry -- each slot's code as its code
//! entry has it, with its relocations re-expressed against tables of the identities they name
//! (slot keys, symbols, files), each once, and the crates its code is made from with their whole
//! fingerprints. A later run with the same manifest resolves each identity once, places the code
//! of every slot whose crates are unchanged in one block of code memory, links it there in one
//! pass and installs those slots before main (`prelink`), instead of a key, a lookup, a
//! certificate check, a link and an install per slot on its first call. The image is part of
//! the manifest entry, not a store of its own; it is written again with the manifest when it did
//! not prelink whole.
//!
//! The slots the image's keys name are made in one go, in image order, and every key is decoded
//! (`decode_identities`) before any code is linked to its slot: a stored key that does not decode
//! in this run (an edit, a crate's definitions that are not loaded) has no slot, so what names it
//! stays lazy and is built from source, and no code ever reaches a slot without an identity. A
//! lookup by encoded bytes finds an image slot through the image's sorted key index.

use super::*;
use crate::jit::DropPlanId;
use crate::lower::drop_plan::{DropCallee, DropPlan, DropStep, EnumDropKind};

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum FrontRead { Impl, Location, Fingerprint, Ordinals, Generics }

#[cfg(test)]
static FRONT_READS: [std::sync::atomic::AtomicUsize; 5] = [const { std::sync::atomic::AtomicUsize::new(0) }; 5];

#[cfg(test)]
pub(crate) fn front_read(kind: FrontRead) {
    FRONT_READS[kind as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FrontSeal { ident: u128, main: u128, part: u128 }

/// Zero is the identity of an absent part. A published part needs a mapped, nonzero key.
fn part_seal_key(pf: &crate::parser::ParsedFile) -> Option<u128> {
    match pf.part.get() {
        None => Some(0),
        Some(part) => part.image.as_ref().map(|loc| loc.key).filter(|&key| key != 0),
    }
}

impl FrontSeal {
    /// Appended segments have independent contents. The first mapping's key
    /// covers the whole part only while it is the sole segment.
    fn whole_part_key(pf: &crate::parser::ParsedFile) -> Option<u128> {
        let key = part_seal_key(pf)?;
        (key == 0 || pf.part.get()?.next.get().is_none()).then_some(key)
    }
}
type MemoKey = (u16, u32);

struct MemoName {
    key: u32,
    seal_lo: u32,
    seal_n: u16,
    text_lo: u32,
    text_len: u32,
    closed: bool,
}

#[derive(Default)]
pub(super) struct FrontMemo {
    seals: Vec<FrontSeal>,
    // Binding in both directions. File indices are local to the current process.
    sealed: Vec<Option<u16>>,
    files: Vec<Option<u32>>,
    name_of: Vec<u32>,
    names: Vec<MemoName>,
    name_seals: Vec<u16>,
    name_text: String,
    site_of: Vec<u32>,
    sites: Vec<(u32, u16, u32, u32)>,
    fps: FxHashMap<MemoKey, u64>,
    text_only: FxHashMap<MemoKey, u64>,
    ordinals: FxHashMap<MemoKey, std::sync::Arc<[u32]>>,
    counts: FxHashMap<MemoKey, u32>,
    // Sealed file lookups without a recorded answer, by query kind.
    misses: [std::sync::atomic::AtomicU64; 5],
}

/// A stored-only key can supply type arguments for recording, but decoding it
/// must neither replay a loaded memo nor publish closure or coroutine identities.
struct RecordingDecoder<'a>(&'a mut Cache);

impl IdentityDecoder for RecordingDecoder<'_> {
    fn dec_def(&mut self, u: &Unit, d: &mut D) -> Option<DefId> {
        let saved = self.0.closed_body;
        let def = self.0.dec_def(u, d);
        self.0.closed_body = saved;
        def
    }

    fn dec_file(&mut self, u: &Unit, d: &mut D) -> Option<u32> { self.0.dec_file(u, d) }

    fn closure_fp_agrees(&mut self, u: &Unit, f: u32, x: u32, fp: u64) -> bool {
        closure_text_fp(u, f, x) == Some(fp)
    }

    fn item_closures(&mut self, u: &Unit, item: DefId, f: u32) -> Option<std::sync::Arc<[u32]>> {
        let pf = &u.prog.files[f as usize];
        if pf.lazy.is_some() && pf.part.get().is_none() { return None; }
        let item = crate::program::item_in_version(&u.prog, item, f)?;
        Some(read_closure_ords(u, f, item))
    }

    fn scratch(&mut self) -> (&mut TyRead, &mut Vec<Vec<TyId>>) { self.0.scratch() }
    fn ty_args_scratch(&mut self) -> &mut Vec<TyId> { self.0.ty_args_scratch() }
    fn front_memo(&self) -> Option<&FrontMemo> { None }
    fn note_coroutine(&mut self, _: &Unit, _: u32, _: u32) {}
}

/// The part of an identity outside its independent key, outermost first.
/// A closure or twin can name a parent that has no slot of its own.
enum KeyLayer<'a> {
    Closure(Option<u32>, u32, u64),
    Twin,
    Sandbox(&'a str),
    Ctfe,
}

fn stored_key_prefix<'a>(c: &mut impl IdentityDecoder, u: &Unit, d: &mut D<'a>, mut visit: impl FnMut(KeyLayer<'a>)) -> Option<KeyKind> {
    for _ in 0..=32 { // enc_fnkey's nesting limit
        let kind = KeyKind::of(d.u8()?)?;
        visit(match kind {
            KeyKind::Closure | KeyKind::ClosureInFile => {
                let file = if kind == KeyKind::ClosureInFile { Some(c.dec_file(u, d)?) } else { None };
                KeyLayer::Closure(file, d.u32()?, d.u64()?)
            }
            KeyKind::Twin => KeyLayer::Twin,
            KeyKind::Ctfe => KeyLayer::Ctfe,
            KeyKind::Sandbox => KeyLayer::Sandbox(d.str()?),
            _ => return Some(kind),
        });
    }
    None
}

fn stored_key_parts<'a>(c: &mut impl IdentityDecoder, u: &Unit, bytes: &'a [u8]) -> Option<(FnKey, Vec<KeyLayer<'a>>)> {
    let mut d = D { b: bytes, p: 0 };
    let mut layers = Vec::new();
    let kind = stored_key_prefix(c, u, &mut d, |layer| layers.push(layer))?;
    let key = c.dec_independent_key(u, kind, &mut d)?;
    (d.p == bytes.len()).then_some((key, layers))
}

/// A stored identity bound to this run's slots: its independent key, then each layer around it,
/// innermost first, on the slot `slot_of` finds for the key it wraps. None: a wrapped key with no
/// slot, or a layer this run cannot take (a closure whose text changed, another sandbox domain).
pub(super) fn decode_stored_identity(reader: &mut impl IdentityDecoder, u: &Unit, bytes: &[u8], mut slot_of: impl FnMut(FnKey) -> Option<u32>) -> Option<FnKey> {
    let (mut key, layers) = stored_key_parts(&mut *reader, u, bytes)?;
    for layer in layers.into_iter().rev() {
        let base = slot_of(key)?;
        key = match layer {
            KeyLayer::Closure(Some(f), x, fp) if reader.closure_fp_agrees(u, f, x, fp) => FnKey::Closure(f, x, base),
            KeyLayer::Closure(None, ord, fp) => {
                let owner = *key_defs(u, u.fns[base as usize].key()).first()?;
                let (file, expr) = reader.closure_at(u, owner, ord, fp)?;
                FnKey::Closure(file, expr, base)
            }
            KeyLayer::Twin => FnKey::Plain(base),
            KeyLayer::Ctfe => FnKey::Ctfe(base),
            KeyLayer::Sandbox(dom) if crate::sandbox::ready(u) && crate::sandbox::domain(u) == dom => FnKey::Sandbox(base),
            _ => return None,
        }
    }
    Some(key)
}

/// One diagnostic lookup on the owner. Borrow the existing maps and use local
/// scratch so reading a frame never creates slots or updates link state.
struct CalleeDecoder<'a> {
    cache: &'a Cache,
    types: TyRead,
    spare: Vec<Vec<TyId>>,
    args: Vec<TyId>,
}

impl IdentityDecoder for CalleeDecoder<'_> {
    fn dec_def(&mut self, u: &Unit, d: &mut D) -> Option<DefId> {
        let c = self.cache;
        let first = d.u128()?;
        let local = first == BODY_LOCAL_DEF_TAG;
        let ci = if local { d.u128()? } else { first };
        let krate = *c.crate_by_ident.get(&ci)?;
        let key = d.u128()?;
        let found = c.mapped_definitions.as_ref().and_then(|m| m.definition(krate, key));
        let def = match found {
            Some(def) => def,
            None if c.mapped_definitions.as_ref().is_some_and(|m| !m.partial()) => return None,
            None => *c.def_maps.get(&krate)?.get(&key)?,
        };
        if !local { return Some(def); }
        let body = body_local_def(def, d.u32()?)?;
        u.prog.has_def(body).then_some(body)
    }

    fn dec_file(&mut self, _: &Unit, d: &mut D) -> Option<u32> { self.cache.file_ids.get(&d.u128()?).copied() }
    fn closure_fp_agrees(&mut self, u: &Unit, f: u32, x: u32, fp: u64) -> bool {
        self.decoded_text_fp(u, f, x).or_else(|| self.cache.closure_fps.get(&(f, x))) == Some(fp)
    }
    fn item_closures(&mut self, u: &Unit, item: DefId, f: u32) -> Option<std::sync::Arc<[u32]>> {
        self.front_memo().and_then(|m| m.ords(u, item, f))
            .or_else(|| self.cache.closure_ords.get(&(item, f)).cloned())
            .or_else(|| Some(read_closure_ords(u, f, crate::program::item_in_version(&u.prog, item, f)?)))
    }
    fn scratch(&mut self) -> (&mut TyRead, &mut Vec<Vec<TyId>>) { (&mut self.types, &mut self.spare) }
    fn ty_args_scratch(&mut self) -> &mut Vec<TyId> { &mut self.args }
    fn front_memo(&self) -> Option<&FrontMemo> { self.cache.front_memo.as_ref() }
    fn note_coroutine(&mut self, _: &Unit, _: u32, _: u32) {}
}

impl Unit {
    fn callee_decoder(&self) -> Option<CalleeDecoder<'_>> {
        Some(CalleeDecoder { cache: self.cache.as_ref()?, types: Vec::new(), spare: Vec::new(), args: Vec::new() })
    }

    /// An actual key only when each parent already has a slot. The display
    /// path below can still name a closure whose parent was only inlined.
    pub(crate) fn callee_key(&self, c: crate::jit::Callee) -> Option<FnKey> {
        if let Some(id) = self.resolve_callee(c).as_slot() { return Some(self.fns[id as usize].key().clone()); }
        let mut reader = self.callee_decoder()?;
        let key = decode_stored_identity(&mut reader, self, self.callee_bytes(c)?, |key| self.fn_map.get(&self.slot_key_form(key)))?;
        Some(self.slot_key_form(key))
    }

    /// The enclosing fn item and whether this is a closure. Probe matching
    /// and copy verification need neither the generic arguments nor a slot.
    pub(crate) fn callee_item(&self, c: crate::jit::Callee) -> Option<(DefId, bool)> {
        let mut reader = self.callee_decoder()?;
        let mut d = D { b: self.callee_bytes(c)?, p: 0 };
        let mut closure = false;
        let kind = stored_key_prefix(&mut reader, self, &mut d, |layer| closure |= matches!(layer, KeyLayer::Closure(..)))?;
        if kind != KeyKind::Inst { return None; }
        Some((reader.dec_def(self, &mut d)?, closure))
    }

    /// Name and enclosing fn item of an unbound identity, for inspection only.
    pub(crate) fn callee_symbol(&self, c: crate::jit::Callee) -> Option<(String, Option<DefId>)> {
        let mut reader = self.callee_decoder()?;
        let (key, layers) = stored_key_parts(&mut reader, self, self.callee_bytes(c)?)?;
        let mut name = crate::inspect::display_key(self, &key);
        for layer in layers.into_iter().rev() {
            name = match layer {
                KeyLayer::Closure(..) => format!("{{closure}} in {name}"),
                KeyLayer::Twin => format!("{name} [unverified]"),
                KeyLayer::Ctfe => format!("ctfe:{name}"),
                KeyLayer::Sandbox(_) => format!("sandbox:{name}"),
            };
        }
        Some((name, if let FnKey::Inst(d, _) = key { Some(d) } else { None }))
    }
}

impl FrontMemo {
    fn bind(&mut self, u: &Unit, file_ids: &FxHashMap<u128, u32>) {
        self.sealed = vec![None; u.prog.files.len()];
        self.files = vec![None; self.seals.len()];
        for (i, seal) in self.seals.iter().enumerate() {
            let Some(&file) = file_ids.get(&seal.ident) else { continue };
            if !u.prog.is_edit_version(file) && u.prog.files[file as usize].image.as_ref().is_some_and(|im| im.key == seal.main) {
                self.sealed[file as usize] = Some(i as u16);
                self.files[i] = Some(file);
            }
        }
    }

    fn same(&self, u: &Unit, file: u32) -> Option<u16> {
        let s = (*self.sealed.get(file as usize)?)?;
        (FrontSeal::whole_part_key(&u.prog.files[file as usize])? == self.seals[s as usize].part).then_some(s)
    }

    fn counted<T>(&self, kind: usize, hit: Option<T>) -> Option<T> {
        if hit.is_none() { self.misses[kind].fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
        hit
    }

    fn name_row(&self, k: u32) -> Option<&MemoName> {
        self.names.get(*self.name_of.get(k as usize)? as usize)
    }

    fn name(&self, u: &Unit, k: u32) -> Option<&str> {
        let row = self.name_row(k)?;
        let at = row.seal_lo as usize;
        let same = self.name_seals[at..at + row.seal_n as usize].iter().all(|&s|
            self.files[s as usize].is_some_and(|f| self.same(u, f) == Some(s) && !u.prog.current_versions().contains_key(&f)));
        let lo = row.text_lo as usize;
        same.then(|| &self.name_text[lo..lo + row.text_len as usize])
    }

    fn slot_name(&self, u: &Unit, k: u32, key: &FnKey, closed: Option<DefId>) -> Option<&str> {
        let closed_now = match key {
            FnKey::Inst(d, _) => d.is_body_local() && !u.prog.has_def(*d),
            _ => closed.is_some(),
        };
        (self.name_row(k)?.closed == closed_now).then(|| self.name(u, k)).flatten()
    }

    fn site(&self, u: &Unit, k: u32, f: u32) -> Option<(u32, u32)> {
        let seal = self.same(u, f)?;
        if !u.prog.files[f as usize].line_origins.0.is_empty() { return None; }
        let row = self.site_of.get(k as usize).and_then(|&i| self.sites.get(i as usize));
        self.counted(0, row.and_then(|&(_, s, l, c)| (s == seal).then_some((l, c))))
    }

    pub(super) fn text_fp(&self, u: &Unit, f: u32, x: u32) -> Option<u64> {
        self.counted(1, self.fps.get(&(self.same(u, f)?, x)).copied())
    }

    pub(super) fn text_only_fp(&self, u: &Unit, f: u32, x: u32) -> Option<u64> {
        self.counted(2, self.text_only.get(&(self.same(u, f)?, x)).copied())
    }

    pub(super) fn ords(&self, u: &Unit, owner: DefId, file: u32) -> Option<std::sync::Arc<[u32]>> {
        let s = self.same(u, file)?;
        // An older version may have a different item number. Keep its exact fallback.
        let d = u.prog.def(owner);
        if d.file != file { return None; }
        self.counted(3, self.ordinals.get(&(s, d.item.0)).cloned())
    }

    pub(super) fn generics(&self, u: &Unit, def: DefId) -> Option<u32> {
        if def.is_body_local() { return None; }
        let d = u.prog.def(def);
        if !matches!(d.kind, DefKind::Fn | DefKind::AssocFn) { return None; }
        let s = self.same(u, d.file)?;
        if !generics_in_file(u, def) { return None; }
        self.counted(4, self.counts.get(&(s, d.item.0)).copied())
    }

    fn record_seal(&mut self, c: &mut Cache, u: &Unit, file: u32) -> Option<u16> {
        if u.prog.is_edit_version(file) { return None; }
        let pf = u.prog.files.get(file as usize)?;
        let part = FrontSeal::whole_part_key(pf)?;
        let main = pf.image.as_ref()?.key;
        if let Some(s) = self.sealed[file as usize] {
            return (self.seals[s as usize].part == part).then_some(s);
        }
        let mut e = E::default();
        c.enc_file(u, file, &mut e)?;
        let ident = u128::from_le_bytes(e.0.try_into().ok()?);
        if ident == 0 { return None; }
        let index = u16::try_from(self.seals.len()).ok()?;
        self.seals.push(FrontSeal { ident, main, part });
        self.sealed[file as usize] = Some(index);
        Some(index)
    }

    /// Some inlined, kept and thunk identities live only in stored code. Resolve
    /// their independent key and the enclosing closure coordinates without allocating
    /// a JIT slot for an uncalled function.
    fn stored_key(c: &mut Cache, u: &Unit, bytes: &[u8], types: &mut ClosureTypes) -> Option<FnKey> {
        let mut c = RecordingDecoder(c);
        let (key, layers) = stored_key_parts(&mut c, u, bytes)?;
        let owner = if let FnKey::Inst(def, _) = key { Some(def.skeleton()) } else { None };
        for layer in layers {
            let KeyLayer::Closure(file, x, fp) = layer else { continue };
            let at = match file {
                Some(f) => Some((f, x)),
                None => owner.and_then(|def| c.closure_at(u, def, x, fp)),
            };
            if let Some((f, x)) = at { types.closures.push((f, x, owner)); }
        }
        Some(key)
    }

    /// Build facts from the live program. Encoded keys select slots, but none of the
    /// loaded image's answers (including names and pre-resolved sites) are copied.
    fn record(c: &mut Cache, u: &Unit, tab: &ImageTables, by_bytes: &FxHashMap<Vec<u8>, u32>, stop: &dyn Fn() -> bool) -> Result<Self, ()> {
        let mut m = Self { sealed: vec![None; u.prog.files.len()], ..Self::default() };
        if u.prog.files.iter().all(|pf| pf.image.is_none()) { return Ok(m); }
        let mut types = ClosureTypes::default();
        for (k, bytes) in tab.keys.list.iter().enumerate() {
            if k % 64 == 0 && stop() { return Err(()); }
            types.seen.clear();
            types.closures.clear();
            types.const_defs.clear();
            types.unstable_name = false;
            let live = by_bytes.get(bytes).filter(|&&id| !is_unnamed(u, id));
            let stored;
            let key = if let Some(&id) = live {
                u.fns[id as usize].key()
            } else {
                let Some(decoded) = Self::stored_key(c, u, bytes, &mut types) else { continue };
                stored = decoded;
                &stored
            };
            let kind = bytes.first().copied().and_then(KeyKind::of);
            let mut name_files = Vec::new();
            let mut name_def = None;
            let mut callees = Vec::new();
            // A plan contains ordinary function keys. Its own diagnostic hash can
            // contain process-local ids, so only its callees' front facts are saved.
            if let FnKey::Glue(g, _) = key {
                if crate::jit::is_drop_plan_glue(*g) {
                    callees = crate::lower::drop_plan::plan_keys(u, crate::jit::drop_plan_id(*g));
                }
            }
            // Dependent keys embed their parent; it need not have its own table row.
            let mut parent = key;
            for _ in 0..32 { // enc_fnkey's nesting limit
                let (FnKey::Closure(_, _, id) | FnKey::Plain(id) | FnKey::Ctfe(id) | FnKey::Sandbox(id)) = parent else { break };
                if *id as usize >= u.fns.len() { break; }
                parent = u.fns[*id as usize].key();
                callees.push(parent.clone());
            }
            for nested in std::iter::once(key).chain(&callees) {
                use crate::types::fold::TypeFolder;
                let args: &[TyId] = match nested {
                    FnKey::Inst(def, args) => {
                        if !def.is_body_local() {
                            let d = u.prog.def(*def);
                            if let Some(s) = m.record_seal(c, u, d.file) {
                                if generics_in_file(u, *def) && !m.counts.contains_key(&(s, d.item.0)) {
                                    if let Some(n) = read_generic_count(u, *def) { m.counts.insert((s, d.item.0), n); }
                                }
                            }
                        }
                        if kind == Some(KeyKind::Inst) && std::ptr::eq(nested, key) {
                            name_def = Some(*def);
                            impl_files(u, def.skeleton(), &mut name_files);
                            if def.is_body_local() { name_files.push(u.prog.def(def.skeleton()).file); }
                        }
                        args
                    }
                    FnKey::Closure(f, x, parent) => {
                        let owner = key_defs(u, u.fns[*parent as usize].key()).first().copied();
                        types.closures.push((*f, *x, owner));
                        &[]
                    }
                    FnKey::Glue(_, t) => std::slice::from_ref(t),
                    FnKey::Shim(shim) => {
                        use relax_types::instance::ShimKind;
                        if let ShimKind::FnPtr(_, t) | ShimKind::FnPtrAsPtr(_, t) | ShimKind::FnPtrFromPtr(_, t) = shim.kind {
                            types.fold_ty(&u.tcx.tys, t, 0);
                        }
                        &shim.args
                    }
                    _ => &[],
                };
                for &t in args { types.fold_ty(&u.tcx.tys, t, 0); }
            }
            // The type printer spells an anonymous array length or const argument
            // with its source text. It can live outside the closure's file.
            if matches!(kind, Some(KeyKind::Shim | KeyKind::Glue)) {
                for &d in &types.const_defs {
                    if d.is_body_local() && !u.prog.has_def(d) {
                        types.unstable_name = true;
                        break;
                    }
                    if u.prog.def(d).kind == DefKind::AnonConst {
                        name_files.push(u.prog.def(d).file);
                        if let Some((f, _)) = u.prog.def_node(d) { name_files.push(f); }
                    }
                }
            }
            let name_closures = kind == Some(KeyKind::Shim) || (kind == Some(KeyKind::Glue) && !name_files.is_empty());
            for (file, expr, owner) in types.closures.drain(..) {
                if name_closures {
                    name_files.push(file);
                    if let Some(d) = owner { impl_files(u, d.skeleton(), &mut name_files); }
                }
                let Some(s) = m.record_seal(c, u, file) else { continue };
                if !m.fps.contains_key(&(s, expr)) {
                    if let Some(fp) = closure_text_fp(u, file, expr) { m.fps.insert((s, expr), fp); }
                }
                if !m.text_only.contains_key(&(s, expr)) {
                    if let Some(fp) = closure_text_only_fp(u, file, expr) { m.text_only.insert((s, expr), fp); }
                }
                if let Some(owner) = owner.filter(|d| !d.is_body_local() || u.prog.has_def(*d)) {
                    let pf = &u.prog.files[file as usize];
                    // Do not open a body just to record a memo, especially during exit.
                    if pf.lazy.is_some() && pf.part.get().is_none() { continue; }
                    if let Some(item) = crate::program::item_in_version(&u.prog, closure_item(u, owner), file) {
                        m.ordinals.entry((s, item.0)).or_insert_with(|| read_closure_ords(u, file, item));
                    }
                }
            }
            let closed_owner = match kind {
                Some(KeyKind::Glue | KeyKind::Shim) => match unique_body_local(bytes) {
                    Ok(Some((ci, k, ord))) => {
                        let Some(owner) = c.dec_def_key(u, ci, k) else { continue };
                        let Some(d) = body_local_def(owner, ord) else { continue };
                        name_files.clear();
                        impl_files(u, owner, &mut name_files);
                        Some(d)
                    }
                    Ok(None) => None,
                    Err(()) => continue,
                },
                _ => None,
            };
            name_files.sort_unstable();
            name_files.dedup();
            if !name_files.is_empty() {
                let seals: Option<Vec<_>> = name_files.iter().map(|&f| m.record_seal(c, u, f)).collect();
                if let Some(seals) = seals {
                    let name = match name_def {
                        // Only the closed form is reusable. Once the definition exists
                        // its current path wins even if the file part has the same bytes.
                        Some(d) if d.is_body_local() => format!("{}::{{body#{}}}", crate::lower::display_path(&u.prog, d.body_owner()), d.body_ord()),
                        Some(d) => crate::lower::display_path(&u.prog, d),
                        None if closed_owner.is_some() => {
                            let Some(name) = super::closed_body_slot_name(u, key, closed_owner) else { continue };
                            name
                        }
                        None if !types.unstable_name && name_files.iter().all(|&f| u.prog.files[f as usize].lazy.is_none() || u.prog.files[f as usize].part.get().is_some()) => crate::lower::fn_name(u, key),
                        None => continue,
                    };
                    m.names.push(MemoName {
                        key: k as u32, seal_lo: u32::try_from(m.name_seals.len()).map_err(|_| ())?,
                        seal_n: u16::try_from(seals.len()).map_err(|_| ())?,
                        text_lo: u32::try_from(m.name_text.len()).map_err(|_| ())?,
                        text_len: u32::try_from(name.len()).map_err(|_| ())?,
                        closed: closed_owner.is_some() || name_def.is_some_and(|d| d.is_body_local()),
                    });
                    m.name_seals.extend_from_slice(&seals);
                    m.name_text.push_str(&name);
                }
            }
        }
        for (k, b) in tab.syms.list.iter().enumerate() {
            if k % 128 == 0 && stop() { return Err(()); }
            let Some(tag @ (6 | BODY_SITE)) = b.first().copied() else { continue };
            let mut d = D { b, p: 1 };
            let Some((file, pos)) = c.dec_site(u, tag, &mut d) else { continue };
            if !u.prog.files[file as usize].line_origins.0.is_empty() { continue; }
            if let Some(s) = m.record_seal(c, u, file) {
                let (line, col) = u.prog.files[file as usize].location(pos);
                m.sites.push((k as u32, s, line as u32, col as u32));
            }
        }
        // A live query can publish a lazy part while we record. Such a row
        // belongs to neither snapshot with certainty. An unbound seal always misses.
        for (f, s) in m.sealed.iter().enumerate() {
            if let Some(s) = s {
                let seal = &mut m.seals[*s as usize];
                if FrontSeal::whole_part_key(&u.prog.files[f]) != Some(seal.part) { seal.ident = 0; }
            }
        }
        Ok(m)
    }
}

fn generics_in_file(u: &Unit, def: DefId) -> bool {
    let d = u.prog.def(def);
    d.parent == NO_DEF || {
        let parent = u.prog.def(d.parent);
        parent.file == d.file || !matches!(parent.kind, DefKind::Impl | DefKind::Trait)
    }
}

fn impl_files(u: &Unit, mut d: DefId, out: &mut Vec<u32>) {
    while d != NO_DEF {
        let def = u.prog.def(d);
        if def.kind == DefKind::Impl { out.push(def.file); }
        d = def.parent;
    }
}

#[derive(Default)]
struct ClosureTypes {
    seen: FxHashSet<TyId>,
    closures: Vec<(u32, u32, Option<DefId>)>,
    const_defs: Vec<DefId>,
    unstable_name: bool,
}

impl crate::types::fold::TypeFolder for ClosureTypes {
    fn fold_const(&mut self, tys: &crate::types::Types, ct: relax_types::consts::Const, depth: u32) -> relax_types::consts::Const {
        if let relax_types::consts::ConstKind::Alias(_, alias) = tys.const_kind(ct) {
            self.const_defs.push(alias.kind.def_id());
        }
        crate::types::fold::super_fold_const(tys, ct, self, depth)
    }

    fn fold_ty(&mut self, tys: &crate::types::Types, t: TyId, depth: u32) -> TyId {
        if !self.seen.insert(t) { return t; }
        // Bound parameter diagnostics can contain process-local ids, and opaque
        // bounds can be filled during type checking. Recompute those names.
        if matches!(tys.kind(t), TyKind::Bound(..) | TyKind::Alias(_, AliasTy { kind: AliasTyKind::Opaque { .. }, .. })) {
            self.unstable_name = true;
        }
        if let TyKind::Closure(file, expr, a) = tys.kind(t) {
            let def = match tys.kind(a.parent_args) { TyKind::FnDef(d, ..) => Some(*d), _ => None };
            self.closures.push((*file, *expr, def));
        }
        crate::types::fold::super_fold_ty(tys, t, self, depth)
    }
}

impl FrontMemo {
    /// Fixed-size rows followed by the shared ordinal, seal and UTF-8 arenas. All
    /// offsets are relative to their own arena and every count is checked before use.
    fn encode(&self, out: &mut E) -> Option<()> {
        out.0.extend_from_slice(b"FMEM");
        out.u32(self.seals.len() as u32);
        for s in &self.seals { out.u128(s.ident); out.u128(s.main); out.u128(s.part); }
        out.u32(self.names.len() as u32);
        for row in &self.names {
            out.u32(row.key); out.u32(row.seal_lo); out.u32(row.seal_n as u32);
            out.u32(row.text_lo); out.u32(row.text_len);
        }
        out.u32(self.sites.len() as u32);
        for &(k, s, l, c) in &self.sites {
            out.u32(k); out.u32(s as u32); out.u32(l); out.u32(c);
        }
        out.u32(u32::try_from(self.fps.len() + self.text_only.len()).ok()?);
        for (kind, map) in [&self.fps, &self.text_only].into_iter().enumerate() {
            for (&(s, x), &fp) in map {
                out.u32((kind as u32) << 16 | s as u32); out.u32(x); out.u64(fp);
            }
        }
        let mut exprs = Vec::new();
        out.u32(self.ordinals.len() as u32);
        for (&(s, item), ords) in &self.ordinals {
            out.u32(s as u32); out.u32(item); out.u32(u32::try_from(exprs.len()).ok()?);
            out.u32(u32::try_from(ords.len()).ok()?);
            exprs.extend_from_slice(ords);
        }
        out.u32(u32::try_from(exprs.len()).ok()?);
        for x in exprs { out.u32(x); }
        out.u32(self.counts.len() as u32);
        for (&(s, item), &n) in &self.counts { out.u32(s as u32); out.u32(item); out.u32(n); }
        out.u32(u32::try_from(self.name_seals.len()).ok()?);
        for s in &self.name_seals { out.0.extend_from_slice(&s.to_le_bytes()); }
        out.u32(u32::try_from(self.name_text.len()).ok()?);
        out.0.extend_from_slice(self.name_text.as_bytes());
        Some(())
    }

    fn decode(d: &mut D<'_>, keys: &MappedKeys, key_ok: &[bool], syms: &[&[u8]]) -> Option<Self> {
        fn rows<'a>(d: &mut D<'a>, size: usize) -> Option<&'a [u8]> {
            let count = d.u32()? as usize;
            d.take(count.checked_mul(size)?)
        }
        if d.take(4)? != b"FMEM" { return None; }
        let mut m = Self::default();
        let raw = rows(d, 48)?;
        let n = raw.len() / 48;
        if n > 1 + u16::MAX as usize { return None; }
        for b in raw.chunks_exact(48) {
            let mut r = D { b, p: 0 };
            m.seals.push(FrontSeal { ident: r.u128()?, main: r.u128()?, part: r.u128()? });
        }
        let seal = |x: u32| ((x as usize) < n).then_some(x as u16);
        let names = rows(d, 20)?;
        m.name_of.resize(keys.len(), NO_SLOT);
        m.site_of.resize(syms.len(), NO_SLOT);
        for b in rows(d, 16)?.chunks_exact(16) {
            let mut r = D { b, p: 0 };
            let k = r.u32()?;
            if !matches!(syms.get(k as usize)?.first(), Some(&(6 | BODY_SITE))) || m.site_of[k as usize] != NO_SLOT { return None; }
            m.site_of[k as usize] = m.sites.len() as u32;
            m.sites.push((k, seal(r.u32()?)?, r.u32()?, r.u32()?));
        }
        for b in rows(d, 16)?.chunks_exact(16) {
            let mut r = D { b, p: 0 };
            let flags = r.u32()?;
            let s = seal(flags & 0xffff)?;
            let map = match flags >> 16 { 0 => &mut m.fps, 1 => &mut m.text_only, _ => return None };
            if map.insert((s, r.u32()?), r.u64()?).is_some() { return None; }
        }
        let ords = rows(d, 16)?;
        let exprs = rows(d, 4)?;
        let mut used = 0;
        for b in ords.chunks_exact(16) {
            let mut r = D { b, p: 0 };
            let key = (seal(r.u32()?)?, r.u32()?);
            if r.u32()? as usize != used { return None; }
            let end = used.checked_add(r.u32()? as usize)?;
            let values = exprs.get(used.checked_mul(4)?..end.checked_mul(4)?)?.chunks_exact(4)
                .map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect::<Vec<_>>();
            if m.ordinals.insert(key, values.into()).is_some() { return None; }
            used = end;
        }
        if used != exprs.len() / 4 { return None; }
        for b in rows(d, 12)?.chunks_exact(12) {
            let mut r = D { b, p: 0 };
            if m.counts.insert((seal(r.u32()?)?, r.u32()?), r.u32()?).is_some() { return None; }
        }
        let ids = rows(d, 2)?;
        m.name_seals = ids.chunks_exact(2).map(|w| seal(u16::from_le_bytes(w.try_into().unwrap()) as u32)).collect::<Option<_>>()?;
        m.name_text = std::str::from_utf8(d.bytes()?).ok()?.to_owned();
        let (mut used_ids, mut used_text) = (0usize, 0usize);
        for b in names.chunks_exact(20) {
            let mut r = D { b, p: 0 };
            let (key, seal_lo, seal_n, text_lo, text_len) = (r.u32()?, r.u32()?, u16::try_from(r.u32()?).ok()?, r.u32()?, r.u32()?);
            if seal_n == 0 || seal_lo as usize != used_ids || text_lo as usize != used_text { return None; }
            used_ids = used_ids.checked_add(seal_n as usize)?;
            used_text = used_text.checked_add(text_len as usize)?;
            if used_ids > m.name_seals.len() || !m.name_text.is_char_boundary(used_text) { return None; }
            let index = m.name_of.get_mut(key as usize)?;
            if *index != NO_SLOT { return None; }
            *index = m.names.len() as u32;
            let bytes = keys.key(key as usize)?;
            let closed = match KeyKind::of(*bytes.first()?)? {
                KeyKind::Inst => bytes.get(1..17)? == super::BODY_LOCAL_DEF_TAG.to_le_bytes(),
                KeyKind::Shim | KeyKind::Glue => unique_body_local(bytes).ok()?.is_some(),
                _ => return None,
            };
            m.names.push(MemoName { key, seal_lo, seal_n, text_lo, text_len, closed });
        }
        for row in &m.names {
            if !key_ok[row.key as usize] { m.name_of[row.key as usize] = NO_SLOT; }
        }
        (used_ids == m.name_seals.len() && used_text == m.name_text.len()).then_some(m)
    }
}

type BuiltImage = (Vec<u8>, u32, Vec<u64>);

/// Larger static initializers stay in the crate store and hydrate through const_value.
const MAX_IMAGE_STATIC_BYTES: u32 = 64 * 1024;

/// An image build that gave way in record_manifest, kept for the next try of the same build.
#[derive(Default)]
pub(super) struct ImageResume {
    work: Box<ImageWork>,
    /// Phases before this one are done. `at` is the next iteration of the current phase.
    phase: u8,
    at: usize,
    n: u32,
    placed: Vec<u64>,
    /// The four logged milestones and the total active time of earlier tries, in milliseconds.
    ph: [f64; 5],
    /// The requested slots, live-edited crate count and replacement log position at the start.
    ids: Vec<u32>,
    edited: usize,
    replaced_at: usize,
    /// The replacement log position its last try saw, and the slots replaced after it placed them
    /// (their image code is older than their entry: `refresh_resume`)
    replaced_seen: usize,
    stale: Vec<u64>,
    indexed_keys: Option<usize>,
    /// Already scanned callers whose replacement will be placed, plus new callees they reach.
    revisit: Vec<usize>,
    /// Chosen before add_called, for its count of transitively added slots.
    initial_chosen: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ImageTierStatus { Stale, CurrentReplaced, CurrentExact }

impl Cache {
    fn startup_identity(&mut self, u: &Unit, id: u32) -> Result<(), String> {
        // A memoized miss from the code-only unit predates hydration. Retry
        // on the owner, while both the mapped identity and the front are live.
        if self.fnkey_bytes.get(&id) == Some(&None) { self.fnkey_bytes.remove(&id); }
        if self.slot_keys.get(&id) == Some(&None) { self.slot_keys.remove(&id); }
        if self.slot_bytes_ref(id).is_none() && self.slot_bytes(u, id).is_none() {
            return Err(format!("no identity for startup slot {id}"));
        }
        Ok(())
    }

    /// An embedded startup can inherit a live body without a local code store.
    /// Recover its relocatable record before the image takes its pending index.
    pub(crate) fn materialize_startup_slot(u: &mut Unit, id: u32, primary: bool) -> Result<(), String> {
        let cache = u.cache.as_ref().ok_or("no disk cache is attached")?;
        // SAFETY: the owner holds the unit and its cache. Only the linker
        // pointer spans lowering, which can re-enter this same cache.
        let mut linker = unsafe { Linker::new(cache.get()) };
        let c = linker.cache();
        if c.mode != Mode::On || c.keys_moved != 0 || !c.layout_edited.is_empty() { return Ok(()); }
        // The normal manifest tolerates a few extra lazy links. An embedded
        // image must refresh even for a single missing thunk or alias.
        if primary && !c.image_rewrite {
            let placed = c.image_built.as_ref().map_or(&c.prelinked_bits, |(_, _, bits)| bits);
            if !has_bit(placed, id) { c.force_image_rebuild(); }
        }
        let f = &u.fns[id as usize];
        c.startup_identity(u, id)?;
        if f.is_borrowed() {
            c.slot_key(u, id).ok_or_else(|| format!("no code key for borrowed slot {id}"))?;
            // A missing or rejected row may still have a valid twin (image_entry).
            return Ok(());
        }
        let Some(phys) = f.alias_of() else { return Ok(()) };
        if !image_alias_ok(u, id, phys) { return Err(format!("drop alias {id} has no usable exemplar {phys}")); }
        c.startup_identity(u, phys)?;
        let key = c.slot_key(u, phys).ok_or_else(|| format!("no code key for drop alias {id} exemplar {phys}"))?;
        if c.best_tier(key).is_some() { return Ok(()); }
        let p = &u.fns[phys as usize];
        if p.is_building() || p.is_inflight(Ordering::Acquire) || p.meta().build_err.is_some() || !u.verdict_clean(phys) {
            return Err(format!("drop alias {id} cannot rebuild exemplar {phys}"));
        }
        // SAFETY: the owner holds the live unit. Compile from the canonical
        // plan without changing the running slot or copying its patched words.
        let (code, pc, relocs, used_features) = unsafe { crate::jit::compile_fn_with_features(u, phys) }
            .map_err(|why| format!("drop alias {id} could not rebuild exemplar {phys}: {why}"))?;
        let c = linker.cache();
        c.record_entry(u, phys, &code, &relocs, &pc, used_features, None, RecKind::O1Up, None);
        if !c.pending_keys.contains(&key) {
            return Err(format!("drop alias {id} could not record exemplar {phys}"));
        }
        Ok(())
    }

    /// Build `r` (one that gave way) made current for this try of the build of `ids` (`pend`: this
    /// try's pending code entries by key). Of the slots replaced since its last try, one it placed
    /// holds older code now (stale), and one it chose but has not placed takes its entry again, as
    /// a fresh build would choose it (its code is read when it is placed: the latest). Ok(Some(n)):
    /// it goes on, n slots chosen again; Ok(None): `stop` said yes (what it did holds; the next try
    /// does the rest). Err(why): it starts over -- its slots changed, a live edit, or more than 1%
    /// of its chosen slots hold code replaced after it placed them.
    fn refresh_resume(&mut self, u: &Unit, r: &mut ImageResume, ids: &[u32], edited: usize, pend: &FxHashMap<u128, usize>, stop: &dyn Fn() -> bool) -> Result<Option<usize>, String> {
        if r.ids != ids { return Err(format!("its slots changed ({} then, {} now)", r.ids.len(), ids.len())); }
        if r.edited != edited { return Err(format!("crates were edited live since ({} then, {} now)", r.edited, edited)); }
        let new = r.replaced_seen.min(self.replaced.len())..self.replaced.len();
        if new.is_empty() { return Ok(Some(0)); }
        let mut again = Vec::new();
        for rpl in &self.replaced[new] {
            let id = rpl.id;
            if has_bit(&r.placed, id) { set_bit(&mut r.stale, id); } else { set_bit(&mut again, id); }
        }
        let stale = r.stale.iter().map(|w| w.count_ones() as usize).sum::<usize>();
        if stale * 100 > r.work.chosen.len() {
            return Err(format!("{} of its {} chosen slots were replaced after it placed them", stale, r.work.chosen.len()));
        }
        let mut n = 0;
        let mut revisit = Vec::new();
        for j in 0..r.work.chosen.len() {
            let id = r.work.chosen[j].0;
            if !has_bit(&again, id) { continue; }
            n += 1;
            if n % 64 == 0 && stop() { return Ok(None); }
            // (no entry now: key 0 names none, so the slot is left out where it is read, as a
            // fresh build would leave it out)
            r.work.chosen[j].1 = match self.slot_key(u, id) {
                Some(key0) => self.image_entry(u, id, key0, pend).unwrap_or(0),
                None => 0,
            };
            // The entry key can stay the same while an O2/O3 replacement changes its calls.
            // Replay only callers already scanned whose code has yet to be emitted.
            if match r.phase { 1 => j < r.at, 2 | 3 => true, 4 => j >= r.at, _ => false } {
                revisit.push(j);
            }
        }
        if !revisit.is_empty() {
            r.revisit.extend(revisit);
            r.revisit.sort_unstable();
            r.revisit.dedup();
        }
        r.replaced_seen = self.replaced.len();
        Ok(Some(n))
    }

    /// (test) Whether the build that gave way placed slot `id` (None: no build gave way).
    #[cfg(test)]
    pub(super) fn image_resume_placed(&self, id: u32) -> Option<bool> {
        self.image_resume.as_ref().map(|r| has_bit(&r.placed, id))
    }

    pub(super) fn discard_image_resume(&mut self) {
        if let Some(resume) = self.image_resume.take() {
            crate::run::drop_later(Box::new(resume));
        }
    }

    /// The prelinked startup image of slots `ids` (the manifest's slots before the first present):
    /// each slot's code as its code entry has it -- the entry the next run's lookup would link
    /// (`image_payload`) -- with its relocations re-expressed against tables of the identities
    /// they name (slot keys, symbols, files: each once), and the crates its code is made from
    /// (the crates its key names and those of its dependency certificate) with their whole
    /// fingerprints now. A slot whose entry cannot be read here is left out (it links lazily).
    /// With the image, the slots it holds.
    /// Err: `stop` said yes; the caller drops the manifest for now. It is asked often enough that
    /// no step holds the owner for more than a few ms between two asks (a refresh in the session
    /// runs while the UI thread reaches new code: each of its first calls waits for the owner).
    /// The image's bytes, its slots, and its slots as a bit per slot id (what counts as its own
    /// when code is replaced later: image_replaced), with the replacement log position it began at.
    pub(super) fn build_image(&mut self, u: &Unit, ids: &[u32], stop: &dyn Fn() -> bool) -> Result<(Option<BuiltImage>, usize), ()> {
        let edited = crate::reload::edited_crates().len();
        let mut pending = ImagePending::default();
        let start = std::time::Instant::now();
        // A spill between attempts can move all of the pending entries into stores.
        crate::run::yield_section("image chosen");
        if self.index_pending(KIND_CODE, &mut pending.code, stop).is_err() {
            crate::run::drop_later(Box::new(pending));
            return Err(());
        }
        let fresh = ImageResume { ids: ids.to_vec(), edited, replaced_at: self.replaced.len(), replaced_seen: self.replaced.len(), ..Default::default() };
        let mut resume = match self.image_resume.take() {
            None => fresh,
            Some(mut r) => match self.refresh_resume(u, &mut r, ids, edited, &pending.code, stop) {
                Ok(Some(again)) => {
                    if self.verbose {
                        eprintln!("relax cache: startup image build resumed in phase {} at {} ({:.1} ms of earlier tries; {} replaced slots it had not placed chosen again)", r.phase, r.at, r.ph[4], again);
                    }
                    r
                }
                Ok(None) => {
                    r.ph[4] += start.elapsed().as_secs_f64() * 1e3;
                    self.image_resume = Some(r);
                    crate::run::drop_later(Box::new(pending));
                    return Err(());
                }
                Err(why) => {
                    if self.verbose { eprintln!("relax cache: startup image build that gave way starts over: {why}"); }
                    #[cfg(test)]
                    { self.image_starts_over += 1; }
                    crate::run::drop_later(Box::new(r));
                    fresh
                }
            },
        };
        match self.build_image_in(u, &mut resume, &mut pending, stop, start) {
            Ok(img) => {
                let at = resume.replaced_at;
                // A large build has ~600,000 allocations. The writer frees them off the owner.
                crate::run::drop_later(Box::new((resume, pending)));
                Ok((img, at))
            }
            Err(()) => {
                crate::run::drop_later(Box::new(pending));
                resume.ph[4] += start.elapsed().as_secs_f64() * 1e3;
                self.image_resume = Some(resume);
                Err(())
            }
        }
    }

    fn build_image_in(&mut self, u: &Unit, resume: &mut ImageResume, pending: &mut ImagePending, stop: &dyn Fn() -> bool, start: std::time::Instant) -> Result<Option<BuiltImage>, ()> {
        let elapsed_before = resume.ph[4];
        let elapsed = || elapsed_before + start.elapsed().as_secs_f64() * 1e3;
        // (`pending.code` is this try's: build_image)
        let ImagePending { code: pend, data: pend_data, constants: pend_const } = pending;
        let twinlink = !relax_backend::stats::opt_off(&u.prog.session.options, "-twinlink");
        if resume.phase == 0 {
            let not_called = if twinlink { crate::jit::prelinked_not_called(u) } else { Default::default() };
            let w = &mut *resume.work;
            w.chosen.reserve(resume.ids.len() - resume.at);
            for (i, &id) in resume.ids.iter().enumerate().skip(resume.at) {
                if i % 8 == 7 && stop() { resume.at = i; return Err(()); }
                // an SPCS alias has no code of its own: its exemplar's goes in (image_alias)
                if let Some(phys) = u.fns[id as usize].alias_of() {
                    if image_alias_ok(u, id, phys) && w.alias_seen.insert(id) {
                        w.aliases.push((id, phys));
                        if w.chosen_set.insert(phys) {
                            if let Some((k, crates)) = self.image_slot_entry(u, phys, pend) {
                                w.chosen.push((phys, k, crates));
                            }
                        }
                    }
                    continue;
                }
                // interpreted slots link one by one (their code is not machine code to place); so do
                // sandboxed twins (the image prelinks before any sandbox is set up: not_in_image)
                if relax_codegen::interp::is_entry(u.fns[id as usize].code) || not_in_image(u, id) || !w.chosen_set.insert(id) { continue; }
                if twinlink {
                    if let Some(entry) = self.image_clean_base_for_twin(u, id, pend) {
                        if w.chosen_set.insert(entry.0) { w.chosen.push(entry); }
                        // A twin this start called although its base was prelinked (an indirect,
                        // vtable or unverified caller) keeps its own code too: dropped, the next
                        // start links it lazily and the manifest drops it again, every start.
                        if u.observed_startup_len == 0 && u.primary_reached.is_empty() && !self.twin_proven_needed(u, id, &not_called) {
                            continue;
                        }
                    }
                }
                if let Some((k, crates)) = self.image_slot_entry(u, id, pend) {
                    w.chosen.push((id, k, crates));
                }
            }
            resume.initial_chosen = w.chosen.len();
            resume.phase = 1;
            resume.at = 0;
        }
        if resume.phase == 1 || !resume.revisit.is_empty() {
            // the fns the chosen code calls (directly, transitively) that ran this session -- as their
            // own code, or inlined into code -- with a code entry: the image places them too. Startup
            // code a later tier replaced (O2/O3 over the O1 code that inlined them) calls them as fns
            // of their own; without them in the image every such call was a lazy link on the thread
            // that made it, the UI thread's first frames after the present (a large app: ~200 back to back
            // on the first warm start after a cold one, 50-90 ms: the JIT indicator).
            crate::run::yield_section("image add_called");
            self.add_called(u, resume, pend, twinlink, stop)?;
            if resume.phase == 1 {
                resume.phase = 2;
                resume.at = 0;
            }
        }
        let ImageWork { chosen, chosen_set, in_image, by_bytes: live_keys, tab, slots, blob, tail, data, thunk_keys, sym_slot_keys, key_crates, aliases, alias_at, image_aliases, aliases_lazy, .. } = &mut *resume.work;
        if resume.phase == 2 {
            // SPEC-V: the image sends a verified-clean caller's calls to a twin to the twin's base when the
            // base's code is in the image too (a twin's key is its base's key behind tag 4): the code is
            // the caller's earlier (unverified) lowering, sound to call verified code once the caller's
            // own verdict is clean and asks for no run-time disjoint-index checks, and never from a twin
            // (Unit::twin_caller_kept). Later warm launches then never run the cold launch's twins (the race's
            // draw path: draw_view .. set_uniform), at no link cost (twin_link_target for the lazy path).
            crate::run::yield_section("image twins");
            if stop() { return Err(()); }
            if twinlink {
                for (i, (id, k, _)) in chosen.iter().enumerate().skip(resume.at) {
                    if i % 256 == 255 && stop() { resume.at = i; return Err(()); }
                    if let Some(b) = self.image_base_key(u, *id, *k, pend) { in_image.insert(b); }
                }
            }
            resume.phase = 3;
            resume.at = 0;
        }
        if resume.phase == 3 {
            crate::run::yield_section("image twins");
            if stop() { return Err(()); }
            // ... or when the base has a code entry outside the image (stored, or written this run):
            // the next run's first call links it lazily, as it would the twin's. A hot twin's base
            // never ran (nothing called it: the callers are this image's), so it is never among the
            // slots before the first present; twin_base_build gives it the entry in the background.
            // Without this every warm launch ran the race's draw twins and built them at O3 again.
            if twinlink {
                for t in resume.at..u.fns.len() {
                    if t % 16 == 15 && stop() { resume.at = t; return Err(()); }
                    let crate::jit::FnKey::Plain(b) = *u.fns[t].key() else { continue };
                    if b as usize >= u.fns.len() || u.fns[b as usize].meta().build_err.is_some() || matches!(u.verdict_state(b), crate::jit::Verdict::Failed(_)) { continue; }
                    let Some(k) = self.slot_key(u, b) else { continue };
                    let Some(bytes) = self.slot_bytes_known(b) else { continue };
                    if in_image.contains(&bytes) { continue; }
                    if self.cert_rejected.contains(&k) || self.entry_tier_rank(k, pend).is_none() { continue; }
                    if self.base_matches_twin_tier(u, t as u32, k, pend) && self.image_entry_valid(b, k, pend) {
                        in_image.insert(bytes);
                        // Phase 4 sends the startup code's calls to the twin to this base: its
                        // code goes in the image with them, not linked lazily by the next start.
                        let bf = &u.fns[b as usize];
                        if chosen_set.contains(&(t as u32)) && !not_in_image(u, b) && !relax_codegen::interp::is_entry(bf.code)
                            && bf.alias_of().is_none() && chosen_set.insert(b) {
                            chosen.push((b, k, self.slot_crates.get(&b).cloned().unwrap_or_default()));
                        }
                    }
                }
            }
            resume.phase = 4;
            resume.at = 0;
        }
        if resume.phase == 4 {
            crate::run::yield_section("image slots");
            for (i, (id, k, crates)) in chosen.iter().enumerate().skip(resume.at) {
                if i % 16 == 15 && stop() { resume.at = i; return Err(()); }
                let Some(payload) = self.image_payload(*k, pend) else { continue };
                // which payload of the key the image's code is (a stored one's checksum is the
                // index's, which image_payload checked it against)
                let sum = if pend.contains_key(k) { crate::store::sum64(&payload) } else { let Some(s) = self.entry_sum(*k) else { continue }; s };
                let Some(bytes) = self.slot_bytes_known(*id) else { continue };
                let mut cr: Vec<u32> = crates.clone();
                // (a twin call kept counts the first failing clause: crate::jit::twin_kept_summary)
                let caller_kept = if twinlink { u.twin_caller_kept(*id) } else { Some(crate::jit::TwinKept::Off) };
                let retarget = |t: &[u8]| -> bool {
                    if t.first().copied().and_then(KeyKind::of) != Some(KeyKind::Twin) { return false; }
                    let why = caller_kept.or_else(|| (!in_image.contains(&t[1..])).then_some(crate::jit::TwinKept::BaseNoCode));
                    if let Some(why) = why { crate::jit::TWIN_KEPT[1][why as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
                    why.is_none()
                };
                if image_slot(tab, slots, blob, tail, *k, sum, bytes, &payload, self.pc_source(*k, pend.get(k).copied()), &mut cr, &self.crate_by_ident, &retarget).is_some() {
                    resume.n += 1;
                    set_bit(&mut resume.placed, *id);
                }
            }
            // SPCS: the aliases whose exemplar's code is placed: the prelink attaches them to it,
            // when every crate their two code keys and their shape were read from is unchanged
            if *alias_at < aliases.len() {
                let phys_crates: FxHashMap<u32, usize> = chosen.iter().enumerate().map(|(i, c)| (c.0, i)).collect();
                while *alias_at < aliases.len() {
                    if *alias_at % 16 == 15 && stop() { resume.at = chosen.len(); return Err(()); }
                    let (l, p) = aliases[*alias_at];
                    *alias_at += 1;
                    // (the exemplar's code is not in the image: the alias links lazily)
                    let Some(&pi) = phys_crates.get(&p).filter(|_| has_bit(&resume.placed, p)) else {
                        *aliases_lazy += 1;
                        continue;
                    };
                    let (Some(lb), Some(pb)) = (self.slot_bytes(u, l), self.slot_bytes_known(p)) else {
                        eprintln!("relax cache: missing identity for startup alias {l} or exemplar {p}");
                        continue;
                    };
                    let mut val = match (self.slot_crates.get(&l), self.alias_crates.get(&l)) {
                        (Some(current), Some(saved)) => [current.as_slice(), saved.as_ref()].concat(),
                        (Some(current), None) => current.clone(),
                        (None, Some(saved)) => saved.to_vec(),
                        (None, None) => {
                            let Some(crates) = self.key_crates(u, &lb) else {
                                eprintln!("relax cache: missing validation crates for startup alias {l}");
                                continue;
                            };
                            crates
                        }
                    };
                    val.extend_from_slice(&chosen[pi].2);
                    let deps: Vec<u32> = u.shape_pool.alias_deps.get(&l).map_or_else(Vec::new, |d| d.to_vec());
                    val.extend_from_slice(&deps);
                    val.sort_unstable();
                    val.dedup();
                    if val.iter().any(|&c| c as usize >= self.crate_ident.len()) {
                        eprintln!("relax cache: unknown validation crate for startup alias {l}");
                        continue;
                    }
                    let mut at = |c: u32| {
                        let next = tab.crates.len() as u32;
                        let i = *tab.crate_at.entry(c).or_insert(next);
                        if i == next { tab.crates.push(c); }
                        i
                    };
                    let vi: Vec<u32> = val.iter().map(|&c| at(c)).collect();
                    let di: Vec<u32> = deps.iter().map(|&c| at(c)).collect();
                    let (lk, pk) = (tab.keys.id(&lb), tab.keys.id(&pb));
                    image_aliases.push((lk, pk, vi, di));
                    set_bit(&mut resume.placed, l);
                }
                resume.at = chosen.len();
            }
            resume.ph[0] = elapsed();
            if resume.n == 0 {
                return Ok(None);
            }
            resume.phase = 5;
            resume.at = 0;
        }
        // the data objects the symbols name (tag 2), and the ones those name in turn: the
        // prelink places them as one block (place_data) instead of a link_data per object
        crate::run::yield_section("image data pending");
        self.index_pending(KIND_DATA, pend_data, stop)?;
        self.index_pending(KIND_CONST, pend_const, stop)?;
        if resume.phase == 5 {
            // the definition maps the static symbols' decodes need (static_value_obj), built first
            // in steps: a large crate's map, built at its first decode, held the owner 10-35 ms in
            // one step of the loop below
            if self.mapped_definitions.is_none() {
                crate::run::yield_section("image def maps");
                // (a byte and a hash lookup per symbol: no yield check; the maps it finds missing
                // are built in checked steps below)
                let mut crates: Vec<u32> = Vec::new();
                for b in tab.syms.list.iter().skip(resume.at) {
                    // (the definition's crate: after the tag, and a thread-local's shape byte)
                    let at = match b.first() { Some(&3) => 1, Some(&11) => 2, _ => continue };
                    if b.len() < at + 16 { continue; }
                    let ci = u128::from_le_bytes(b[at..at + 16].try_into().unwrap());
                    if let Some(&c) = self.crate_by_ident.get(&ci) {
                        if !self.def_maps.contains_key(&c) && !crates.contains(&c) { crates.push(c); }
                    }
                }
                let t = std::time::Instant::now();
                for &c in &crates {
                    if self.map_crate_defs(u, c, stop) == Ok(false) { return Err(()); }
                }
                if self.verbose && !crates.is_empty() {
                    eprintln!("relax cache: startup image: definition maps of {} crates built ahead of their static symbols in {:.1} ms", crates.len(), t.elapsed().as_secs_f64() * 1e3);
                }
            }
            crate::run::yield_section("image data symbols");
            let mut i = resume.at;
            let mut seen_sections: FxHashSet<String> = FxHashSet::default();
            // Each indexed object has either been processed or is still on the queue.
            let mut steps = i + (data.objs.len() - data.queue.len());
            let mut check = || { steps += 1; steps % 8 == 0 && stop() };
            loop {
                while !data.queue.is_empty() {
                    if check() { resume.at = i; return Err(()); }
                    let o = data.queue.pop().unwrap();
                    self.image_data_obj(tab, data, o as usize, pend_data);
                }
                if i == tab.syms.list.len() { break; }
                if check() { resume.at = i; return Err(()); }
                let b = &tab.syms.list[i];
                if b.first() == Some(&2) && b.len() >= 17 {
                    let k = u128::from_le_bytes(b[1..17].try_into().unwrap());
                    let o = data.index(k);
                    data.sym.push((i as u32, o));
                } else if is_static_sym(b) {
                    // a static or a thread-local's: its cached initial value (const_value's
                    // object) goes with the data; for a laid-out link section bound/member, also
                    // preplace its section's members so warm `sections::lay_out` hits `data_addr`
                    // instead of decoding thousands of member statics and thunks serially
                    let b = b.clone();
                    if let Some(def) = self.dec_def(u, &mut D { b: &b, p: if b.first() == Some(&11) { 2 } else { 1 } }) {
                        if let Some(o) = self.static_def_value_obj(u, def, data, pend_const, pend_data) {
                            data.statics.push((i as u32, o));
                        }
                        if b.first() == Some(&3) {
                            if let Some((group, _)) = u.section_place(def) {
                                if seen_sections.insert(group.clone()) {
                                    if let Some(sec) = u.sections.get(&group) {
                                        for &member in &sec.members {
                                            if let Some(o) = self.static_def_value_obj(u, member, data, pend_const, pend_data) {
                                                data.statics.push((i as u32, o));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                i += 1;
            }
            resume.phase = 6;
            resume.at = 0;
        }
        if resume.phase == 6 {
            crate::run::yield_section("image data settle");
            data.settle(stop).ok_or(())?;
            resume.ph[1] = elapsed();
            resume.phase = 7;
            resume.at = 0;
        }
        if resume.phase == 7 {
            if stop() { return Err(()); }
            // the functions thunk symbols name (fn pointers in data: vtables, callbacks) are keys
            // too: the prelink makes their slots with the others, so linking a thunk is a lookup by
            // bytes instead of a fn key decode per symbol (a large app: ~18k of 22k thunks)
            crate::run::yield_section("image thunks");
            for i in resume.at..tab.syms.list.len() {
                if i % 1024 == 1023 && stop() { resume.at = i; return Err(()); }
                let b = &tab.syms.list[i];
                if matches!(b.first(), Some(7 | 12)) && b.len() > 9 {
                    let mut d = D { b, p: 1 };
                    if skip_fnkey(&mut d, 0, &mut no_atoms).is_some() && d.p == b.len() - 8 {
                        let key = tab.keys.id(&b[1..d.p]);
                        let off = i64::from_le_bytes(b[d.p..].try_into().unwrap());
                        thunk_keys.push(key);
                        sym_slot_keys.push((i as u32, key, b[0], off));
                    }
                }
            }
            thunk_keys.sort_unstable();
            thunk_keys.dedup();
            resume.phase = 8;
            resume.at = 0;
        }
        if resume.phase == 8 {
            // per key, the crates it names: a later run decodes a key that names a crate changed
            // since (or one not known here) before it links any slot to it (`prelink`)
            crate::run::yield_section("image key crates");
            key_crates.reserve(tab.keys.list.len() - resume.at);
            for k in resume.at..tab.keys.list.len() {
                if k % 256 == 255 && stop() { resume.at = k; return Err(()); }
                let b = std::mem::take(&mut tab.keys.list[k]);
                key_crates.push(self.key_crates(u, &b));
                tab.keys.list[k] = b;
            }
            resume.ph[2] = elapsed();
            if stop() { resume.at = tab.keys.list.len(); return Err(()); }
            for c in key_crates.iter().flatten().flatten() {
                let next = tab.crates.len() as u32;
                if *tab.crate_at.entry(*c).or_insert(next) == next {
                    tab.crates.push(*c);
                }
            }
            resume.phase = 9;
            resume.at = 0;
        }
        crate::run::yield_section("image encode");
        let mut e = E::default();
        // its whole size at once, exactly (each part as it is written below): growing it past the
        // tables to the code copied last moved tens of MB in one step between two yield checks
        let kc_len = key_crates.iter().map(|kc| 4 + kc.as_ref().map_or(0, |cs| cs.len() * 4)).sum::<usize>();
        let unknown = key_crates.iter().filter(|kc| kc.is_none()).count();
        let size = [&tab.syms, &tab.files].iter().map(|t| 4 + t.list.iter().map(|b| 4 + b.len()).sum::<usize>()).sum::<usize>()
            + 4 + sym_slot_keys.len() * 17
            + 4 + thunk_keys.len() * 4
            + 8 + unknown * 4 + kc_len
            + data.encoded_len()
            + 12 + slots.0.len() + 4 + blob.len()
            + 4 + image_aliases.iter().map(|a| 16 + 4 * (a.2.len() + a.3.len())).sum::<usize>();
        if size > u32::MAX as usize { return Ok(None); }
        e.0.reserve_exact(size);
        for t in [&tab.syms, &tab.files] {
            e.u32(t.list.len() as u32);
            for (i, b) in t.list.iter().enumerate() {
                if i % 1024 == 1023 && stop() { return Err(()); }
                e.bytes(b);
            }
        }
        if stop() { return Err(()); }
        // the keys' indices in the order of their bytes: a lookup by bytes is a binary search
        // (sorted in runs of 4096 keys, merged pairwise: a yield check between the steps)
        let mut sorted: Vec<u32> = (0..tab.keys.list.len() as u32).collect();
        let by_bytes = |a: &u32, b: &u32| tab.keys.list[*a as usize].cmp(&tab.keys.list[*b as usize]);
        for run in sorted.chunks_mut(4096) {
            run.sort_unstable_by(by_bytes);
            if stop() { return Err(()); }
        }
        let mut width = 4096;
        while width < sorted.len() {
            let mut merged = Vec::with_capacity(sorted.len());
            for pair in sorted.chunks(2 * width) {
                let (a, b) = pair.split_at(width.min(pair.len()));
                let (mut i, mut j) = (0, 0);
                while i < a.len() && j < b.len() {
                    // (the last passes merge one or two pairs of the whole list: asked inside too)
                    if (i + j) % 4096 == 4095 && stop() { return Err(()); }
                    if by_bytes(&b[j], &a[i]) == std::cmp::Ordering::Less { merged.push(b[j]); j += 1; } else { merged.push(a[i]); i += 1; }
                }
                merged.extend_from_slice(&a[i..]);
                merged.extend_from_slice(&b[j..]);
                if stop() { return Err(()); }
            }
            sorted = merged;
            width *= 2;
        }
        e.u32(thunk_keys.len() as u32);
        for &k in thunk_keys.iter() {
            e.u32(k);
        }
        e.u32(sym_slot_keys.len() as u32);
        for &(sym_ix, key_ix, tag, off) in sym_slot_keys.iter() {
            e.u32(sym_ix);
            e.u32(key_ix);
            e.u8(tag);
            e.u64(off as u64);
        }
        e.u32(kc_len as u32);
        e.u32(unknown as u32);
        if unknown != 0 {
            for (k, kc) in key_crates.iter().enumerate() {
                if kc.is_none() { e.u32(k as u32); }
            }
        }
        for (i, kc) in key_crates.iter().enumerate() {
            if i % 1024 == 1023 && stop() { return Err(()); }
            match kc {
                Some(cs) => {
                    e.u32(cs.len() as u32);
                    for c in cs {
                        e.u32(tab.crate_at[c]);
                    }
                }
                None => e.u32(u32::MAX),
            }
        }
        if stop() { return Err(()); }
        crate::run::yield_section("image data encode");
        if data.encode(&mut e, stop).is_none() { return Err(()); }
        resume.ph[3] = elapsed();
        crate::run::yield_section("image copy");
        e.u32(tab.flat_len as u32);
        e.u32(tab.summary_files_len as u32);
        e.u32(resume.n);
        for part in slots.0.chunks(1 << 20) {
            e.0.extend_from_slice(part);
            if stop() { return Err(()); }
        }
        e.u32(blob.len() as u32);
        for part in blob.chunks(1 << 20) {
            e.0.extend_from_slice(part);
            if stop() { return Err(()); }
        }
        // SPCS aliases: key, exemplar's key, the crates it holds by, its dependency crates
        e.u32(image_aliases.len() as u32);
        for (lk, pk, vi, di) in image_aliases.iter() {
            e.u32(*lk);
            e.u32(*pk);
            for list in [vi, di] {
                e.u32(list.len() as u32);
                for &ci in list.iter() { e.u32(ci); }
            }
        }
        let memo = FrontMemo::record(self, u, tab, live_keys, stop)?;
        if memo.encode(&mut e).is_none() { return Ok(None); }
        crate::run::yield_section("image frame");
        let t_frame = std::time::Instant::now();
        if stop() { return Err(()); }
        let (raw_len, raw_capacity) = (e.0.len(), e.0.capacity());
        // On the OS, pay for denser blocks once when saving the image to slow storage.
        let encoder = if cfg!(feature = "makepados") { crate::lz4::compress_block_hc } else { crate::lz4::compress_block };
        let Some(frame) = encode_image_boot(&e.0, encoder) else { return Ok(None) };
        drop(e);
        if stop() { return Err(()); }

        // Assemble in a fresh buffer. If we yield, resume.tail still holds just pc maps and trailers.
        let nk = tab.keys.list.len() as u64;
        let arena_off = (tail.len() as u64).next_multiple_of(4);
        let arena_len: u64 = tab.keys.list.iter().map(|b| b.len() as u64).sum();
        let offs_off = (arena_off + arena_len).next_multiple_of(4);
        let sorted_off = offs_off + (nk + 1) * 4;
        let tail_len = sorted_off + nk * 4;
        if tail_len > u32::MAX as u64 { return Ok(None); }
        let mut out = E::default();
        out.0.reserve_exact(4 + tab.crates.len() * 32 + 32 + tail_len as usize + frame.len());
        out.u32(tab.crates.len() as u32);
        for &c in &tab.crates {
            out.u128(self.crate_ident[c as usize]);
            out.u128(self.fp_now(c as usize).unwrap_or(0));
        }
        for n in [tail_len, frame.len() as u64, nk, arena_off, arena_len, offs_off, sorted_off, 0] {
            out.u32(n as u32);
        }
        let start = out.0.len();
        out.0.extend_from_slice(tail);
        out.0.resize(start + arena_off as usize, 0);
        for (i, key) in tab.keys.list.iter().enumerate() {
            if i % 1024 == 1023 && stop() { return Err(()); }
            out.0.extend_from_slice(key);
        }
        out.0.resize(start + offs_off as usize, 0);
        let mut end = 0;
        out.u32(0);
        for key in &tab.keys.list {
            end += key.len() as u32;
            out.u32(end);
        }
        for k in sorted { out.u32(k); }
        out.0.extend_from_slice(&frame);
        if self.verbose {
            eprintln!("relax cache: startup image of {} slots ({} keys, {} symbols, {} crates, {} KB code, {} aliases, {} lazy for an exemplar not placed); ms: slots to {:.1}, data to {:.1}, key crates to {:.1}, encoded {:.1}; {} boot bytes ({} reserved, capacity {}) framed to {} in {:.1} ms, {} mapped, {} bytes in all", resume.n, tab.keys.list.len(), tab.syms.list.len(), tab.crates.len(), blob.len() / 1024, image_aliases.len(), aliases_lazy, resume.ph[0], resume.ph[1], resume.ph[2], resume.ph[3], raw_len, size, raw_capacity, frame.len(), t_frame.elapsed().as_secs_f64() * 1e3, tail_len, out.0.len());
        }
        Ok(Some((out.0, resume.n, std::mem::take(&mut resume.placed))))
    }

    /// The loaded image's slots, a bit per slot id (the first ask makes it: a replacement's
    /// record, or a mid-run write's refresh check).
    pub(super) fn loaded_bits(&self) -> &[u64] {
        self.loaded_bits.get_or_init(|| {
            let mut bits = Vec::new();
            for &s in self.image_ids.as_ref().map_or(&[][..], |ids| &ids.slot[..]) {
                if s != NO_SLOT { set_bit(&mut bits, s); }
            }
            bits
        })
    }

    /// The crates (of this run) image key `b` names: the crates of the definitions it names and
    /// of the files whose closures it names. None: one of them is not known here.
    pub(super) fn key_crates(&mut self, u: &Unit, b: &[u8]) -> Option<Vec<u32>> {
        let mut atoms = Vec::new();
        skip_fnkey(&mut D { b, p: 0 }, 0, &mut |a| atoms.push(a))?;
        let mut out = Vec::with_capacity(atoms.len());
        for a in atoms {
            out.push(match a {
                Atom::Def(ident, _) | Atom::BodyLocal(ident, ..) => *self.crate_by_ident.get(&ident)?,
                Atom::File(ident) => {
                    let f = self.file_by_ident(u, ident)?;
                    *u.prog.file_crate.get(f as usize)?
                }
            });
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }

    #[cfg(test)]
    pub(super) fn test_static_value_obj(&mut self, u: &Unit, def: DefId) -> Option<u32> {
        let mut sym = E::default();
        sym.u8(3);
        self.enc_def(u, def, &mut sym, &mut Vec::new());
        let mut pending = ImagePending::default();
        self.index_pending(KIND_CONST, &mut pending.constants, &|| false).unwrap();
        self.index_pending(KIND_DATA, &mut pending.data, &|| false).unwrap();
        self.static_value_obj(u, &sym.0, &mut ImageData::default(), &pending.constants, &pending.data)
    }

    /// The data object of the cached initial value of the static image symbol `b` names (tag 3:
    /// its definition; tag 11: the shape byte, then its definition), if the cache has one.
    #[cfg(test)]
    fn static_value_obj(&mut self, u: &Unit, b: &[u8], data: &mut ImageData, pend_const: &FxHashMap<u128, usize>, pend_data: &FxHashMap<u128, usize>) -> Option<u32> {
        let def = self.dec_def(u, &mut D { b, p: if b.first() == Some(&11) { 2 } else { 1 } })?;
        self.static_def_value_obj(u, def, data, pend_const, pend_data)
    }

    fn static_def_value_obj(&mut self, u: &Unit, def: DefId, data: &mut ImageData, pend_const: &FxHashMap<u128, usize>, pend_data: &FxHashMap<u128, usize>) -> Option<u32> {
        let (key, _, _) = self.const_key(u, def, &[])?;
        // (only a value this run certified: a stored one that no longer holds stays out)
        if !self.const_live.contains(&key) { return None; }
        let payload = match pend_const.get(&key) {
            Some(&i) => Payload::Mapped(&self.pending[i].1.payload),
            None => match self.get(key) {
                Some((KIND_CONST, p)) => p,
                _ => return None,
            },
        };
        // (the data key ends the payload, after the certificate)
        let dk = u128::from_le_bytes(payload.get(payload.len().checked_sub(16)?..)?.try_into().ok()?);
        if let Some(&i) = pend_data.get(&dk) {
            if self.pending[i].1.payload.len() > MAX_IMAGE_STATIC_BYTES as usize { return None; }
        } else {
            let (p, e) = self.index_at(dk)?;
            let ix = self.stores[p as usize].index.get(e as usize)?;
            if ix.key != dk || ix.logical_kind() != KIND_DATA || ix.len > MAX_IMAGE_STATIC_BYTES { return None; }
            if ix.kind & crate::store::KIND_LZ4 != 0 {
                match self.get(dk) {
                    Some((KIND_DATA, p)) if p.len() <= MAX_IMAGE_STATIC_BYTES as usize => {}
                    _ => return None,
                }
            }
        }
        Some(data.index(dk))
    }

    /// Data object `o` of `data` (its key known): its record from its data entry (recorded this
    /// run, or in the index); the objects it points to are queued.
    fn image_data_obj(&self, tab: &mut ImageTables, data: &mut ImageData, o: usize, pend: &FxHashMap<u128, usize>) {
        let key = data.objs[o].key;
        let payload = match pend.get(&key) {
            Some(&i) => Some(Payload::Mapped(&self.pending[i].1.payload)),
            // (checksummed: a corrupt stored entry must not enter a fresh image's checksum)
            None => match self.image_get_checked(key) {
                Some((KIND_DATA, p)) => Some(p),
                _ => None,
            },
        };
        let rec = payload.and_then(|p| (|| {
            let mut d = D { b: &p, p: 0 };
            if d.u32()? != ENTRY_VERSION {
                return None;
            }
            let align = d.u64()?;
            let name = match d.u8()? {
                0 => None,
                1 => Some(d.bytes()?.to_vec()),
                _ => return None,
            };
            let bytes = d.bytes()?;
            let n = d.u32()? as usize;
            let mut rel = Vec::with_capacity(n);
            let mut end = 0;
            for _ in 0..n {
                let off = d.u32()?;
                let at = off as usize;
                if at < end || at.checked_add(8)? > bytes.len() {
                    return None;
                }
                end = at + 8;
                if d.b.get(d.p) == Some(&2) {
                    d.u8()?;
                    let k = d.u128()?;
                    let add = d.u64()?;
                    rel.push((off, DATA_OBJ, data.index(k), add));
                } else {
                    rel.push((off, DATA_SYM, tab.sym(&mut d)?, 0));
                }
            }
            (d.p == p.len()).then(|| (align, name, bytes.to_vec(), rel))
        })());
        let r = &mut data.objs[o];
        if let Some((align, name, bytes, rel)) = rec {
            r.ok = true;
            r.align = align;
            r.name = name;
            r.bytes = bytes;
            r.rel = rel;
        }
    }

    /// Slot `id` was one of the slots the loaded manifest's run installed before its first present
    /// (its identity is in the manifest's startup part): an earlier run called it then.
    pub(crate) fn was_startup_slot(&self, id: u32) -> bool {
        let set = self.startup_ids.get_or_init(|| self.manifest.iter_range(0..self.manifest_present.min(self.manifest.len())).map(|b| identity_hash(b)).collect());
        self.slot_bytes_ref(id).is_some_and(|b| set.contains(&identity_hash(b)))
    }

    /// Slot `id`'s encoded key, already computed (memo of `slot_bytes`), or the key the prelink
    /// made it from.
    fn slot_bytes_ref(&self, id: u32) -> Option<&[u8]> {
        self.fnkey_bytes.get(&id).and_then(|b| b.as_deref()).or_else(|| self.image_ids.as_ref()?.bytes_of(id))
    }

    fn slot_bytes_known(&self, id: u32) -> Option<Vec<u8>> {
        self.slot_bytes_ref(id).map(|b| b.to_vec())
    }

    /// Keep a prelinked slot's identity for later manifests when it decoded to a slot
    /// outside the image's own range. Slots in that range already have mapped key bytes.
    fn remember_image_key(&mut self, im: &Img<'_>, key: u32, id: u32) {
        if self.image_ids.as_ref().and_then(|ids| ids.bytes_of(id)).is_none() {
            self.fnkey_bytes.entry(id).or_default().get_or_insert_with(|| im.keys.key(key as usize).unwrap().to_vec());
        }
    }

    /// The code entry a later run's lookup takes for slot `id` (its key `key0`), from what this
    /// run knows to be valid: the entry recorded now, the entry the slot was linked from, or an
    /// indexed entry whose certificate holds on its crates' fingerprints alone. (An entry counts
    /// as valid when this run recorded it, linked it, or its certificate's fast path holds.)
    ///
    /// A slot that has not linked yet whose SPEC-V twin (`Plain(id)`) has a valid entry takes the
    /// twin's: the entry a later run's lookup links it from (cache.rs Linker::lookup, hit:twin) on
    /// its first call, as when a caller rebuilt verified now calls the base directly. A borrowed
    /// base uses the same validated record, never the transient pointer in its slot word.
    fn image_entry(&mut self, u: &Unit, id: u32, key0: u128, pend: &FxHashMap<u128, usize>) -> Option<u128> {
        // A base can have linked its twin earlier and acquired its own entry since.
        // Choose the same payload whether the base or the twin occurs first in the roots.
        let f = &u.fns[id as usize];
        if f.is_borrowed() && (self.verdict_rejected.contains(&key0) || matches!(u.verdict_state(id), crate::jit::Verdict::Failed(_))) {
            return None;
        }
        if self.image_entry_valid(id, key0, pend) { return Some(key0); }
        if let Some(k) = self.linked_key.get(&id).copied().filter(|&k| k != key0 && self.image_entry_valid(id, k, pend)) {
            return Some(k);
        }
        // (SPEC-V hit:twin ahead: the base's twin has a valid stored or pending entry)
        if matches!(*f.key(), FnKey::Inst(..) | FnKey::Closure(..)) && f.meta().build_err.is_none() {
            if let Some(twin) = u.plain_twin_of(id).filter(|&t| (t as usize) < u.fns.len()) {
                if let Some(tk) = self.slot_key(u, twin).or_else(|| self.linked_key.get(&twin).copied()) {
                    if tk != key0 && self.image_entry_valid(twin, tk, pend)
                        && self.entry_tier_rank(tk, pend) != Some(tier_rank(TIER_O3 | TIER_PROVISIONAL))
                    {
                        return Some(tk);
                    }
                }
            }
        }
        None
    }

    fn image_entry_valid(&self, id: u32, key: u128, pend: &FxHashMap<u128, usize>) -> bool {
        let Some(p) = self.image_payload(key, pend) else { return false };
        !self.cert_rejected.contains(&key) && (pend.contains_key(&key) || self.live.made(key) || self.linked_key.get(&id) == Some(&key) || self.cert_fast_path(&p))
    }

    /// The manifest records the physical checksum of the entry it copied. If that entry
    /// is still indexed, its tier is already in the manifest. Only replacements need a
    /// tier probe. The code used here comes from the independently checked manifest.
    #[cfg(test)]
    pub(super) fn image_tier_current(&self, key: u128, sum: u64, tier: u8) -> bool {
        self.image_tier_status(key, sum, tier) != ImageTierStatus::Stale
    }

    /// A pending image is built before ledger acceptance fixes the destination
    /// IDs. Only on a physical mismatch compare its portable bytes, after
    /// checking both the stored frame and its identity table.
    pub(super) fn image_sum_matches(&self, key: u128, sum: u64) -> bool {
        self.entry_sum(key) == Some(sum) || self.pending_sum_matches(key, sum)
    }

    fn pending_sum_matches(&self, key: u128, sum: u64) -> bool {
        matches!(self.get_checked(key), Some((KIND_CODE, p)) if !p.is_empty() && crate::store::sum64(&p) == sum)
    }

    pub(super) fn image_tier_status(&self, key: u128, sum: u64, tier: u8) -> ImageTierStatus {
        use ImageTierStatus::*;
        // (on the pool a key has the builds of several states of the program: the image's counts
        // while it is one of this state, and none of a higher tier is)
        if self.pool_backend == super::PoolBackendMode::PoolV2 {
            return match self.live.build(key) {
                Some((_, now)) if now == sum => CurrentExact,
                Some((now, _)) if super::tier_rank(now) <= super::tier_rank(tier) && self.live.stores_build(key, sum) => CurrentReplaced,
                _ => Stale,
            };
        }
        let Some((p, e)) = self.code_index_at(key) else { return Stale };
        let store = &self.stores[p as usize];
        let Some(ix) = store.index.get(e as usize) else { return Stale };
        if ix.key != key || ix.logical_kind() != KIND_CODE || ix.len == 0 { return Stale; }
        if ix.sum == sum || self.pending_sum_matches(key, sum) { return CurrentExact; }
        if super::stored_tier(store, e as usize, key).is_some_and(|t| super::tier_rank(t) <= super::tier_rank(tier)) {
            CurrentReplaced
        } else {
            Stale
        }
    }

    /// At exit an unkeyed slot may still use the verified entry it was prelinked from, with
    /// all the crate dependencies against which that entry was checked.
    fn image_slot_entry(&mut self, u: &Unit, id: u32, pend: &FxHashMap<u128, usize>) -> Option<(u128, Vec<u32>)> {
        if let Some(key) = self.slot_key(u, id) {
            let Some(entry) = self.image_entry(u, id, key, pend) else {
                if u.fns[id as usize].is_borrowed() {
                    eprintln!("relax cache: borrowed startup slot {id} has no validated base or twin record");
                }
                return None;
            };
            let crates = match self.slot_crates.get(&id).or_else(|| self.linked_crates.get(&id)) {
                Some(crates) => crates.clone(),
                None => self.key_crates(u, &self.slot_bytes_known(id)?)?,
            };
            return Some((entry, crates));
        }
        if crate::preempt::is_stopped() && self.keys_moved == 0 && self.layout_edited.is_empty() {
            let key = *self.linked_key.get(&id)?;
            let crates = self.linked_crates.get(&id)?.clone();
            return self.image_entry(u, id, key, pend).map(|entry| (entry, crates));
        }
        None
    }

    fn entry_tier_rank(&self, key: u128, pend: &FxHashMap<u128, usize>) -> Option<u8> {
        let tier = if let Some(&i) = pend.get(&key) {
            super::payload_tier(&self.pending[i].1.payload)?
        } else if let Some((tier, _)) = self.live.build(key) {
            tier
        } else {
            self.entry_tier(key)?
        };
        Some(super::tier_rank(tier))
    }

    fn base_matches_twin_tier(&mut self, u: &Unit, twin: u32, base_key: u128, pend: &FxHashMap<u128, usize>) -> bool {
        let Some(br) = self.entry_tier_rank(base_key, pend) else { return true };
        let Some(key) = self.slot_key(u, twin).or_else(|| self.linked_key.get(&twin).copied()) else { return true };
        let Some(tr) = self.entry_tier_rank(key, pend) else { return true };
        br >= tr || !self.image_entry_valid(twin, key, pend)
    }

    /// SPEC-V twin `id` (= Plain(base)) proved itself needed at this start although its base
    /// was in the startup image: it has code, not speculative, and it was linked lazily (not
    /// prelinked) or, prelinked, a call reached it (`not_called`: jit::prelinked_not_called).
    /// Something the image's retargeting cannot see calls it (a fn pointer, a vtable, an
    /// unverified caller), so dropping it for its base makes every later start link it again.
    pub(super) fn twin_proven_needed(&self, u: &Unit, id: u32, not_called: &crate::fxhash::HashSet<u32>) -> bool {
        let f = &u.fns[id as usize];
        let FnKey::Plain(base) = *f.key() else { return false };
        f.is_compiled() && f.meta().spec_state != 1 && has_bit(&self.prelinked_bits, base)
            && (!has_bit(&self.prelinked_bits, id) || !not_called.contains(&id))
    }

    /// The base's own entry. A base can have linked its twin's stored code as a fallback.
    pub(super) fn image_clean_base_for_twin(&mut self, u: &Unit, id: u32, pend: &FxHashMap<u128, usize>) -> Option<(u32, u128, Vec<u32>)> {
        let FnKey::Plain(b) = *u.fns[id as usize].key() else { return None };
        if b as usize >= u.fns.len() { return None; }
        let f = &u.fns[b as usize];
        if f.meta().build_err.is_some() || f.alias_of().is_some() || relax_codegen::interp::is_entry(f.code) || matches!(u.verdict_state(b), crate::jit::Verdict::Failed(_)) {
            return None;
        }
        let key = self.slot_key(u, b)?;
        if !self.image_entry_valid(b, key, pend) || !self.base_matches_twin_tier(u, id, key, pend) { return None; }
        Some((b, key, self.slot_crates.get(&b).cloned().unwrap_or_default()))
    }

    fn image_base_key(&mut self, u: &Unit, id: u32, key: u128, pend: &FxHashMap<u128, usize>) -> Option<Vec<u8>> {
        if let Some(t) = u.plain_twin_of(id) {
            if u.fns[id as usize].meta().build_err.is_some() || matches!(u.verdict_state(id), crate::jit::Verdict::Failed(_))
                || !self.base_matches_twin_tier(u, t, key, pend) { return None; }
        }
        self.slot_bytes_known(id)
    }

    /// build_image: appends to `chosen` the slots its code calls (call and slot-word relocations,
    /// transitively) that were called this session and have an image entry. An embedded run's code
    /// snapshot comes from this image, and a call there to a slot without code waits for the whole
    /// front: such an image also takes what its code calls that never ran, but not what that calls.
    fn add_called(&mut self, u: &Unit, resume: &mut ImageResume, pend: &FxHashMap<u128, usize>, twinlink: bool, stop: &dyn Fn() -> bool) -> Result<(), ()> {
        let ImageWork { chosen, chosen_set, leaves, by_bytes, aliases, alias_seen, in_image, .. } = &mut *resume.work;
        // A replacement may name helpers first keyed while the image builder yielded.
        if resume.indexed_keys != Some(self.fnkey_bytes.len()) {
            by_bytes.reserve(self.fnkey_bytes.len().saturating_sub(by_bytes.len()));
            for (n, (&id, b)) in self.fnkey_bytes.iter().enumerate() {
                if n % 1024 == 1023 && stop() { return Err(()); }
                if let Some(b) = b {
                    if resume.indexed_keys.is_none() || !by_bytes.contains_key(b.as_slice()) { by_bytes.insert(b.clone(), id); }
                }
            }
            if let Some(ids) = self.image_ids.as_ref().filter(|_| resume.indexed_keys.is_none()) {
                for id in ids.first..ids.first + ids.pending.len() as u32 {
                    if id % 1024 == 1023 && stop() { return Err(()); }
                    if let Some(b) = ids.bytes_of(id) { by_bytes.entry(b.to_vec()).or_insert(id); }
                }
            }
            resume.indexed_keys = Some(self.fnkey_bytes.len());
        }
        if stop() { return Err(()); }
        let mut have: FxHashSet<u32> = chosen.iter().map(|c| c.0).collect();
        let mut checked_twins = FxHashSet::default();
        if stop() { return Err(()); }
        // A prelinked or speculative slot that never ran is not reach evidence.
        let not_called = crate::jit::prelinked_not_called(u);
        let margin = crate::jit::MARGIN_SLOTS.load(std::sync::atomic::Ordering::Relaxed);
        if stop() { return Err(()); }
        let ran = |c: u32| {
            let f = &u.fns[c as usize];
            (f.is_compiled() || f.is_borrowed()) && f.meta().spec_state != 1 && !not_called.contains(&c)
        };
        let reached_standalone = |c: u32, is_call: bool, chosen_set: &FxHashSet<u32>| {
            let f = &u.fns[c as usize];
            !f.is_compiled() && f.meta().spec_state != 1 && !not_called.contains(&c)
                && (u.has_copies(c)
                    || is_call && matches!(*f.key(), FnKey::Glue(..))
                    || u.plain_twin_of(c).is_some_and(|t| (t as usize) < u.fns.len()
                        && (ran(t) || chosen_set.contains(&t) || u.fns[t as usize].meta().rir.is_some())))
        };
        while !resume.revisit.is_empty() || resume.phase == 1 && resume.at < chosen.len() {
            // (each slot a store read of its code and its callees' keys: asked at every one)
            if stop() { return Err(()); }
            let before = chosen.len();
            let (caller, k, _) = chosen[resume.revisit.last().copied().unwrap_or(resume.at)];
            let payload = if leaves.contains(&caller) { None } else { self.image_payload(k, pend) };
            let callees: Vec<_> = payload.as_deref().and_then(call_targets).unwrap_or_default()
                .into_iter().filter_map(|(b, is_call, is_thunk)| by_bytes.get(b).map(|&id| (id, is_call, is_thunk))).collect();
            let mut caller_retargets = None;
            let mut paused = false;
            for (j, (c, is_call, is_thunk)) in callees.into_iter().enumerate() {
                if j % 16 == 15 && stop() { paused = true; break; }
                if (c as usize) >= u.fns.len() { continue; }
                let twin = twinlink && matches!(*u.fns[c as usize].key(), FnKey::Plain(_));
                // A thunk (a fn pointer, a vtable's entry) is reach evidence only for a slot
                // that ran: its callers may be indirect.
                if is_thunk {
                    if !ran(c) { continue; }
                } else if !ran(c) && !(twin && chosen_set.contains(&c)) && !reached_standalone(c, is_call, chosen_set) {
                    if !self.writes_store() || leaves.len() >= margin { continue; }
                    let base = if let FnKey::Plain(b) = *u.fns[c as usize].key() { Some(b) } else { None };
                    leaves.extend([Some(c), base, u.fns[c as usize].alias_of()].into_iter().flatten().filter(|id| !ran(*id) && !have.contains(id)));
                }
                // Follow the same target phase 4 will encode. A twin caller can still add c
                // even if a clean caller already chose its base, and vice versa.
                if twin && *caller_retargets.get_or_insert_with(|| u.twin_caller_kept(caller).is_none()) {
                    if !checked_twins.insert(c) { continue; }
                    if let Some(entry) = self.image_clean_base_for_twin(u, c, pend) {
                        if have.insert(entry.0) { chosen_set.insert(entry.0); chosen.push(entry); }
                        continue;
                    }
                }
                if have.contains(&c) { continue; }
                // an SPCS alias called: it goes in with its exemplar's code
                if let Some(phys) = u.fns[c as usize].alias_of() {
                    if image_alias_ok(u, c, phys) && alias_seen.insert(c) {
                        aliases.push((c, phys));
                        if have.insert(phys) {
                            chosen_set.insert(phys);
                            if let Some((k, crates)) = self.image_slot_entry(u, phys, pend) {
                                chosen.push((phys, k, crates));
                            }
                        }
                    }
                    continue;
                }
                if relax_codegen::interp::is_entry(u.fns[c as usize].code) || not_in_image(u, c) { continue; }
                have.insert(c);
                chosen_set.insert(c);
                if let Some((k, crates)) = self.image_slot_entry(u, c, pend) {
                    chosen.push((c, k, crates));
                }
            }
            // A yield inside the callee loop retries this caller. `have` includes its additions.
            if !paused && resume.revisit.pop().is_none() { resume.at += 1; }
            if resume.phase > 1 {
                // Leave the interrupted placement cursor intact. Newly chosen bodies need
                // the same transitive walk and twin checks as the original selection.
                resume.revisit.extend((before..chosen.len()).rev());
                if resume.phase > 2 && twinlink {
                    for &(id, key, _) in &chosen[before..] {
                        if let Some(b) = self.image_base_key(u, id, key, pend) { in_image.insert(b); }
                    }
                }
            }
            if paused { return Err(()); }
        }
        let added = chosen.len() - resume.initial_chosen;
        if self.verbose && added > 0 {
            eprintln!("relax cache: startup image: {} slots its code calls added", added);
        }
        Ok(())
    }

    /// The entries of kind `kind` recorded this run (not yet written): key to their position in
    /// `pending` (the last of a key's records).
    pub(super) fn index_pending(&self, kind: u32, index: &mut FxHashMap<u128, usize>, stop: &dyn Fn() -> bool) -> Result<(), ()> {
        for (i, e) in self.pending.iter().enumerate() {
            if i % 4096 == 4095 && stop() { return Err(()); }
            if e.1.kind == kind { index.insert(e.1.key, i); }
        }
        Ok(())
    }

    /// A code entry's payload: recorded this run (not yet written), or in the index.
    fn image_payload<'a>(&'a self, k: u128, pend: &FxHashMap<u128, usize>) -> Option<Payload<'a>> {
        #[cfg(test)]
        self.image_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(&i) = pend.get(&k) {
            return Some(Payload::Mapped(&self.pending[i].1.payload));
        }
        // (checksummed: a corrupt stored entry must not enter a fresh image's checksum)
        match self.image_get_checked(k) {
            // (empty: a rejected body's entry, reject_verdict)
            Some((KIND_CODE, p)) if !p.is_empty() => Some(p),
            _ => None,
        }
    }

    fn image_get_checked(&self, key: u128) -> Option<(u32, Payload<'_>)> {
        #[cfg(test)]
        self.image_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.get_checked(key)
    }

    /// Whether a code entry's dependency certificate holds by its fast path (the crates it names
    /// have the fingerprints it was made with).
    fn cert_fast_path(&self, payload: &[u8]) -> bool {
        (|| {
            let mut d = D { b: payload, p: 0 };
            if d.u32()? != PENDING_VERSION {
                return None;
            }
            read_features(&mut d)?;
            d.str()?;
            let (_, nounwind_end) = skip_build_inputs(&mut d)?;
            let mut d = D { b: payload, p: nounwind_end };
            let nc = d.u32()? as usize;
            let mut idents = Vec::with_capacity(nc.min(64));
            for _ in 0..nc {
                idents.push(d.u128()?);
            }
            let fps = d.u128()?;
            Some(self.cert_fps(&idents) == Some(fps))
        })().unwrap_or(false)
    }
}

/// A split startup manifest ("MFS2" after the entry version): its slot list is an LZ4 frame, and
/// its image section, if any, starts 8-byte aligned after it. A manifest without it (an older
/// one of the same entry version) is not read: the run records a new one.
pub(super) const MANIFEST_SPLIT_MAGIC: u32 = 0x4D46_5332;

/// V3 adds the sealed FMEM section after the boot aliases and maps the unwind trailers, pc maps, key bytes and key indexes directly from the store.
/// After this magic, the section contains the crate count and (identity, fingerprint) pairs,
/// then eight little-endian u32s:
/// ```text
/// tail_len  boot_len  key_count  key_arena_off  key_arena_len  key_offs_off  sorted_off  zero
/// ```
/// The tail starts on an eight-byte boundary. All three key offsets are relative to its start.
/// The (key_count + 1) offsets index concatenated key bytes; sorted holds key_count indices
/// in bytewise order. The boot follows the tail, with an LZ4 block directory before the blocks.
pub(super) const IMAGE_MAGIC_SPLIT_V3: u32 = 0x3349_4c50;

#[derive(Clone, Copy)]
pub(super) struct MappedKeys {
    arena: &'static [u8],
    offs: &'static [u8],
    sorted: &'static [u8],
}

fn index_word(bytes: &[u8], i: usize) -> Option<u32> {
    let at = i.checked_mul(4)?;
    Some(u32::from_le_bytes(bytes.get(at..)?.get(..4)?.try_into().ok()?))
}

impl MappedKeys {
    pub(super) fn len(&self) -> usize { self.sorted.len() / 4 }

    fn key_range(&self, k: usize) -> Option<(usize, usize)> {
        Some((index_word(self.offs, k)? as usize, index_word(self.offs, k.checked_add(1)?)? as usize))
    }

    pub(super) fn key(&self, k: usize) -> Option<&[u8]> {
        let (lo, hi) = self.key_range(k)?;
        self.arena.get(lo..hi)
    }

    pub(crate) fn key_index(&self, b: &[u8]) -> Option<usize> {
        key_index(self.len(), |i| index_word(self.sorted, i).unwrap() as usize, |k| self.key(k), b)
    }
}

struct MappedImageParts {
    tail: &'static [u8],
    boot: &'static [u8],
    key_arena_off: usize,
    keys: MappedKeys,
}

fn mapped_image_parts(img: &'static [u8]) -> Option<MappedImageParts> {
    let mut d = D { b: img, p: 0 };
    let nc = d.u32()? as usize;
    d.take(nc.checked_mul(32)?)?;
    let tail_len = d.u32()? as usize;
    let boot_len = d.u32()? as usize;
    let nk = d.u32()? as usize;
    let key_arena_off = d.u32()? as usize;
    let arena_len = d.u32()? as usize;
    let offs_off = d.u32()? as usize;
    let sorted_off = d.u32()? as usize;
    if d.u32()? != 0 || (key_arena_off | offs_off | sorted_off) % 4 != 0 { return None; }
    let tail = d.take(tail_len)?;
    let boot = d.take(boot_len)?;
    let arena_end = key_arena_off.checked_add(arena_len)?;
    let offs_end = offs_off.checked_add(nk.checked_add(1)?.checked_mul(4)?)?;
    let sorted_end = sorted_off.checked_add(nk.checked_mul(4)?)?;
    if d.p != img.len() || arena_end > offs_off || offs_end > sorted_off || sorted_end != tail_len { return None; }
    let keys = MappedKeys { arena: tail.get(key_arena_off..arena_end)?, offs: tail.get(offs_off..offs_end)?, sorted: tail.get(sorted_off..sorted_end)? };
    Some(MappedImageParts { tail, boot, key_arena_off, keys })
}

pub(super) const BOOT_CHUNK: usize = 4 << 20;

pub(super) fn encode_image_boot(raw: &[u8], encoder: fn(&[u8]) -> Vec<u8>) -> Option<Vec<u8>> {
    let raw_len = u32::try_from(raw.len()).ok()?;
    let mut blocks: Vec<_> = raw.chunks(BOOT_CHUNK).map(|input| (input, Vec::new())).collect();
    let compress = |group: &mut [(&[u8], Vec<u8>)]| {
        for (input, output) in group { *output = encoder(input); }
    };
    let workers = if blocks.len() > 1 { image_workers().min(blocks.len()) } else { 1 };
    if workers > 1 {
        let stride = blocks.len().div_ceil(workers);
        crate::pool::scope(|scope| {
            for group in blocks.chunks_mut(stride) { scope.spawn(move || compress(group)); }
        });
    } else {
        compress(&mut blocks);
    }
    let size = 8 + blocks.len() as u64 * 8 + blocks.iter().map(|(_, b)| b.len() as u64).sum::<u64>();
    if size > u32::MAX as u64 { return None; }
    let mut encoded = E(Vec::with_capacity(size as usize));
    encoded.u32(raw_len);
    encoded.u32(blocks.len() as u32);
    for (input, block) in &blocks {
        encoded.u32(block.len() as u32);
        encoded.u32(input.len() as u32);
    }
    for (_, block) in blocks { encoded.0.extend_from_slice(&block); }
    Some(encoded.0)
}

pub(super) fn decode_boot_blocks(boot: &[u8]) -> Option<Vec<u8>> {
    let mut d = D { b: boot, p: 0 };
    let raw_len = d.u32()? as usize;
    let count = d.u32()? as usize;
    let directory = d.take(count.checked_mul(8)?)?;
    if raw_len == 0 { return (count == 0 && d.p == boot.len()).then(Vec::new); }
    let lengths = directory.chunks_exact(8).map(|b| {
        (u32::from_le_bytes(b[..4].try_into().unwrap()) as usize, u32::from_le_bytes(b[4..].try_into().unwrap()) as usize)
    });
    let (mut compressed, mut raw) = (0usize, 0usize);
    for (c, r) in lengths.clone() {
        if r == 0 || r > c.saturating_mul(255) { return None; }
        compressed = compressed.checked_add(c)?;
        raw = raw.checked_add(r)?;
    }
    if raw != raw_len || d.p.checked_add(compressed)? != boot.len() { return None; }

    let mut dst = Vec::new();
    dst.try_reserve_exact(raw_len).ok()?;
    let mut rest = &mut dst.spare_capacity_mut()[..raw_len];
    let mut blocks = Vec::new();
    blocks.try_reserve_exact(count).ok()?;
    for (c, r) in lengths {
        let (out, next) = rest.split_at_mut(r);
        blocks.push((d.take(c)?, out));
        rest = next;
    }
    let decode = |group: &mut [(&[u8], &mut [std::mem::MaybeUninit<u8>])]| {
        group.iter_mut().all(|(input, out)| {
            let expected = out.len();
            crate::lz4::decompress_block_uninit(input, out).is_some_and(|s| s.len() == expected)
        })
    };
    let workers = if count > 1 && raw_len >= 256 * 1024 { image_workers().min(count) } else { 1 };
    let valid = if workers > 1 {
        let stride = count.div_ceil(workers);
        crate::pool::scope(|scope| {
            let tasks: Vec<_> = blocks.chunks_mut(stride).map(|group| scope.spawn(move || decode(group))).collect();
            tasks.into_iter().all(|task| task.join().unwrap())
        })
    } else {
        decode(&mut blocks)
    };
    if !valid { return None; }
    // SAFETY: every block initialized its entire disjoint range, and their sizes sum to raw_len.
    unsafe { dst.set_len(raw_len); }
    Some(dst)
}

pub(super) fn image_boot(img: &'static [u8]) -> Option<Vec<u8>> {
    decode_boot_blocks(mapped_image_parts(img)?.boot)
}

/// A loaded manifest's image section, read in place: the store it is mapped from stays open.
pub(super) struct ManifestImage {
    pub(super) _store: std::sync::Arc<Store>,
    pub(super) at: usize,
    pub(super) len: usize,
}

impl ManifestImage {
    pub(super) fn pin(store: &std::sync::Arc<Store>, bytes: &[u8]) -> Self {
        Self { _store: store.mapping_owner(bytes), at: bytes.as_ptr() as usize, len: bytes.len() }
    }

    pub(super) fn bytes(&self) -> &'static [u8] {
        // the Arc keeps the store (and so the mapping) alive; callers hold a clone of it
        unsafe { std::slice::from_raw_parts(self.at as *const u8, self.len) }
    }
}

/// Byte strings numbered in first-seen order (an image's identity tables).
#[derive(Default)]
struct Interned {
    list: Vec<Vec<u8>>,
    at: FxHashMap<Vec<u8>, u32>,
}

impl Interned {
    fn id(&mut self, b: &[u8]) -> u32 {
        if let Some(&i) = self.at.get(b) {
            return i;
        }
        let i = self.list.len() as u32;
        self.list.push(b.to_vec());
        self.at.insert(b.to_vec(), i);
        i
    }
}

/// Indices into this attempt's pending entries. A spill invalidates all three.
#[derive(Default)]
struct ImagePending {
    code: FxHashMap<u128, usize>,
    data: FxHashMap<u128, usize>,
    constants: FxHashMap<u128, usize>,
}

/// What an image build makes along the way (build_image): freed off the owner thread.
#[derive(Default)]
struct ImageWork {
    chosen: Vec<(u32, u128, Vec<u32>)>,
    by_bytes: FxHashMap<Vec<u8>, u32>,
    in_image: FxHashSet<Vec<u8>>,
    tab: ImageTables,
    slots: E,
    blob: Vec<u8>,
    /// the slots' pc maps and unwind trailers (the image's mapped tail)
    tail: Vec<u8>,
    data: ImageData,
    thunk_keys: Vec<u32>,
    sym_slot_keys: Vec<(u32, u32, u8, i64)>,
    key_crates: Vec<Option<Vec<u32>>>,
    /// `chosen`'s slots (an alias's exemplar may be a requested slot too: chosen once)
    chosen_set: FxHashSet<u32>,
    /// the slots an embedded run's image has only because code in it calls them (add_called)
    leaves: FxHashSet<u32>,
    /// SPCS aliases among the slots and the slots their code calls: (alias, exemplar), each once
    aliases: Vec<(u32, u32)>,
    alias_seen: FxHashSet<u32>,
    /// how many of `aliases` phase 4 went through
    alias_at: usize,
    /// per alias whose exemplar's code is placed: its key, the exemplar's key (`tab.keys`), the
    /// crates it holds by and its dependency crates among them (`tab.crates` indices)
    image_aliases: Vec<(u32, u32, Vec<u32>, Vec<u32>)>,
    /// aliases left out because their exemplar's code is not placed
    aliases_lazy: usize,
}

/// An image's identity tables: slot keys, symbols and files, each once.
#[derive(Default)]
struct ImageTables {
    keys: Interned,
    syms: Interned,
    files: Interned,
    flat_len: usize,
    summary_files_len: usize,
    crates: Vec<u32>,
    crate_at: FxHashMap<u32, u32>,
}

impl ImageTables {
    /// One encoded symbol (`enc_sym`: tag, identity, offset) as a symbol table entry (its bytes as
    /// they are: `link_sym` reads them).
    fn sym(&mut self, d: &mut D) -> Option<u32> {
        let s = d.p;
        skip_sym(d, false)?;
        Some(self.syms.id(&d.b[s..d.p]))
    }
}

/// Reads past one encoded symbol (`enc_sym`). None: a kind the image does not hold, and the slot
/// naming it stays out of the image (linked from the cache instead). `inner`: the symbol a made
/// cell names (a vtable's, never another made cell).
pub(super) fn skip_sym(d: &mut D, inner: bool) -> Option<()> {
    match d.u8()? {
        1 | 5 | 9 | 19 => {
            d.str()?;
        }
        2 | 10 => {
            d.u128()?;
        }
        3 | 4 | SYM_MISSING_FOREIGN => skip_def(d, &mut no_atoms)?,
        tag @ (6 | BODY_SITE) => {
            if tag == BODY_SITE {
                d.u128()?; d.u128()?; d.u32()?; d.u128()?;
            } else {
                skip_file(d, &mut no_atoms)?;
                d.u32()?;
            }
            d.str()?;
        }
        7 | 12 => skip_fnkey(d, 0, &mut no_atoms)?,
        13 => {
            skip_fnkey(d, 0, &mut no_atoms)?;
            for _ in 0..d.u32()? { skip_fnkey(d, 0, &mut no_atoms)?; }
        }
        8 => {
            d.u64()?;
            d.u64()?;
            d.u32()?;
        }
        // a `#[thread_local]` static's offset: the code's shape and the static. The load places it
        // again (link_symbol) and refuses another shape, as a link from the cache does; it links
        // the symbol with the statics (is_static_sym): the place needs the static's initial value
        11 => {
            d.u8()?;
            skip_def(d, &mut no_atoms)?;
        }
        // a vtable's made cell, by the vtable's own symbol: the load links the vtable and takes
        // its cell (link_symbol), as a link from the cache does. Code that makes a trait object
        // names one, so it was most of the slots an image build left out (11-26: 496-543 of
        // 688-742 per build of a large app, three in four of a warm start's links before the
        // first frame).
        28 if !inner => skip_sym(d, true)?,
        _ => return None,
    }
    d.u64()?;
    Some(())
}

/// A data object's pointer word in an image: another data object of the image (index, addend),
/// or a symbol of its table.
pub(super) const DATA_OBJ: u8 = 0;
pub(super) const DATA_SYM: u8 = 1;
/// An image data relocation record: offset u32, target u8, index u32, addend u64.
pub(super) const DREL_SIZE: usize = 17;

/// The data objects of an image being built: by key, the ones still to read, and the symbols
/// (table index) that name each.
#[derive(Default)]
struct ImageData {
    objs: Vec<DataRec>,
    at: FxHashMap<u128, u32>,
    queue: Vec<u32>,
    sym: Vec<(u32, u32)>,
    /// static symbols and the object of their cached initial value
    statics: Vec<(u32, u32)>,
}

#[derive(Default)]
struct DataRec {
    key: u128,
    /// read, and every object it points to is too
    ok: bool,
    align: u64,
    name: Option<Vec<u8>>,
    bytes: Vec<u8>,
    rel: Vec<(u32, u8, u32, u64)>,
}

impl ImageData {
    /// The object keyed `k` (queued to be read on first sight).
    fn index(&mut self, k: u128) -> u32 {
        if let Some(&o) = self.at.get(&k) {
            return o;
        }
        let o = self.objs.len() as u32;
        self.objs.push(DataRec { key: k, ..Default::default() });
        self.at.insert(k, o);
        self.queue.push(o);
        o
    }

    /// An object pointing to one that could not be read cannot be placed either.
    /// None: `stop` said yes (asked every 256 objects of each round).
    fn settle(&mut self, stop: &dyn Fn() -> bool) -> Option<()> {
        loop {
            let mut changed = false;
            for o in 0..self.objs.len() {
                if o % 256 == 255 && stop() { return None; }
                if self.objs[o].ok && self.objs[o].rel.iter().any(|&(_, t, x, _)| t == DATA_OBJ && !self.objs[x as usize].ok) {
                    self.objs[o].ok = false;
                    changed = true;
                }
            }
            if !changed {
                return Some(());
            }
        }
    }

    /// The bytes `encode` writes.
    fn encoded_len(&self) -> usize {
        let objs = self.objs.iter().map(|r| 17 + if r.ok { 8 + 1 + r.name.as_ref().map_or(0, |n| 4 + n.len()) + 4 + r.bytes.len() + 4 + r.rel.len() * 17 } else { 0 }).sum::<usize>();
        let ok = |list: &[(u32, u32)]| 4 + 8 * list.iter().filter(|&&(_, o)| self.objs[o as usize].ok).count();
        4 + objs + ok(&self.sym) + ok(&self.statics)
    }

    /// None: `stop` said yes (asked every 64 objects)
    fn encode(&self, e: &mut E, stop: &dyn Fn() -> bool) -> Option<()> {
        e.u32(self.objs.len() as u32);
        for (i, r) in self.objs.iter().enumerate() {
            if i % 64 == 63 && stop() { return None; }
            e.u128(r.key);
            e.u8(r.ok as u8);
            if !r.ok {
                continue;
            }
            e.u64(r.align);
            match &r.name {
                Some(n) => {
                    e.u8(1);
                    e.bytes(n);
                }
                None => e.u8(0),
            }
            e.bytes(&r.bytes);
            e.u32(r.rel.len() as u32);
            for &(off, t, x, add) in &r.rel {
                e.u32(off);
                e.u8(t);
                e.u32(x);
                e.u64(add);
            }
        }
        for list in [&self.sym, &self.statics] {
            let ok: Vec<_> = list.iter().filter(|&&(_, o)| self.objs[o as usize].ok).collect();
            e.u32(ok.len() as u32);
            for &&(s, o) in &ok {
                e.u32(s);
                e.u32(o);
            }
        }
        Some(())
    }
}

/// Relocation targets in an image: a slot's table word, its thunk, a symbol, or the fixed values;
/// a call through a slot's thunk or its body word.
pub(super) const IMG_SLOT: u8 = 0;
pub(super) const IMG_THUNK: u8 = 1;
pub(super) const IMG_SYM: u8 = 2;
pub(super) const IMG_TLS_KEY: u8 = 3;
pub(super) const IMG_TLS_SLOW: u8 = 4;
pub(super) const IMG_RESUME: u8 = 5;
pub(super) const IMG_CALL: u8 = 6;
pub(super) const IMG_BODY: u8 = 7;

/// Callee identities, whether the relocation calls the callee (Call or Body), and whether it
/// takes its thunk (a fn pointer's or a vtable's address: Reloc::Thunk).
fn call_targets(payload: &[u8]) -> Option<Vec<(&[u8], bool, bool)>> {
    let mut d = D { b: payload, p: 0 };
    if d.u32()? != PENDING_VERSION {
        return None;
    }
    read_features(&mut d)?;
    d.str()?;
    skip_build_inputs(&mut d)?;
    d.bytes()?;
    let mut sites = LocationPatchTable::read(&mut d)?;
    let nr = d.u32()? as usize;
    let mut out = Vec::new();
    let mut scratch = ImageTables::default();
    let mut keys = Vec::new();
    for _ in 0..nr {
        d.u32()?;
        kind_of(d.u8()?)?;
        match d.b.get(d.p).copied()? {
            tag if is_callee_tag(tag) => {
                d.u8()?;
                let key = read_callee(&mut d, tag, &mut keys, Some)?;
                let target = callee_tag(tag);
                out.push((key, matches!(target, 25 | RELOC_BODY), target == 21));
            }
            22..=24 => { d.u8()?; }
            RELOC_SYM_REF => { d.u8()?; d.u32()?; }
            RELOC_SITE => { scratch.sym(sites.site(&mut d)?)?; }
            _ => { scratch.sym(&mut d)?; }
        }
    }
    sites.finish(&mut d)?;
    Some(out)
}

/// One slot of a startup image, from code entry `entry` (key `entry_key`, slot key encoding
/// `key`): appended to `out` (its record), `blob` (its machine code) and `tail` (its pc map and
/// unwind trailer) unless the payload does not decode, or names a crate this program does not
/// have. `crates`: the crates its key names (the certificate's are added).
#[allow(clippy::too_many_arguments)]
fn image_slot(tab: &mut ImageTables, out: &mut E, blob: &mut Vec<u8>, tail: &mut Vec<u8>, entry_key: u128, sum: u64, key: Vec<u8>, payload: &[u8], source: PcSource<'_>, crates: &mut Vec<u32>, crate_by_ident: &FxHashMap<u128, u32>, retarget: &dyn Fn(&[u8]) -> bool) -> Option<()> {
    let mut d = D { b: payload, p: 0 };
    if d.u32()? != PENDING_VERSION {
        return None;
    }
    let used = read_features(&mut d)?;
    d.str()?;
    let tier = d.u8()?;
    let ni = d.u32()?;
    let mut inl = Vec::with_capacity(ni as usize);
    for _ in 0..ni {
        inl.push(tab.keys.id(d.bytes()?));
    }
    // (provisional code's pending slots: recorded, not used at the link -- the image's list is
    // written empty; O3 code's are the callees it kept as calls, registered at the link)
    let mut kept = Vec::new();
    for _ in 0..d.u32()? {
        let b = d.bytes()?;
        if tier == TIER_O3 {
            kept.push(tab.keys.id(b));
        }
    }
    let n = d.u32()?;
    for _ in 0..n {
        d.bytes()?;
        d.u8()?;
    }
    let nc = d.u32()?;
    for _ in 0..nc {
        crates.push(*crate_by_ident.get(&d.u128()?)?);
    }
    d.u128()?;
    // the answers its code stands on (the certificate's exact rows and the files of the rest):
    // the link puts them back on the slot's record (Unit::restore_linked_summary_deps)
    let (direct, summary_files) = read_cert_tail(&mut d, inl.len(), CertRead::Link)?;
    let direct: Vec<(u32, u8)> = direct.into_iter().map(|(b, flags)| (tab.keys.id(b), flags)).collect();
    let code = d.bytes()?;
    let code_len = cached_code_len(code, tier)?;
    let mut sites = LocationPatchTable::read(&mut d)?;
    let nr = d.u32()? as usize;
    let mut rel: Vec<(u32, u8, u8, u32)> = Vec::with_capacity(nr);
    // per callee key the list wrote, in order: whether it is retargeted, and its key's id
    let mut keys = Vec::new();
    // per symbol the list wrote in full, in order: its index in the image's symbol table
    let mut syms: Vec<u32> = Vec::new();
    for _ in 0..nr {
        let at = d.u32()?;
        let kind = d.u8()?;
        kind_of(kind)?;
        let tag = d.b.get(d.p).copied()?;
        match tag {
            t if is_callee_tag(t) => {
                d.u8()?;
                let (twin, key) = read_callee(&mut d, tag, &mut keys, |t| {
                    let twin = retarget(t);
                    Some((twin, tab.keys.id(if twin { &t[1..] } else { t })))
                })?;
                if twin { crate::jit::TWIN_RETARGETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
                rel.push((at, kind, match callee_tag(tag) { 20 => IMG_SLOT, 25 => IMG_CALL, RELOC_BODY => IMG_BODY, _ => IMG_THUNK }, key));
            }
            22..=24 => {
                d.u8()?;
                rel.push((at, kind, IMG_TLS_KEY + (tag - 22), 0));
            }
            RELOC_SYM_REF => {
                d.u8()?;
                rel.push((at, kind, IMG_SYM, *syms.get(d.u32()? as usize)?));
            }
            _ => {
                let ix = tab.sym(if tag == RELOC_SITE { sites.site(&mut d)? } else { &mut d })?;
                syms.push(ix);
                rel.push((at, kind, IMG_SYM, ix));
            }
        }
    }
    sites.finish(&mut d)?;
    let (record, nf) = PcRecord::read(&mut d)?;
    let raw = source.for_image(record);
    let mut files = Vec::with_capacity(nf);
    for _ in 0..nf {
        let start = d.p;
        d.u128()?;
        files.push(tab.files.id(&payload[start..d.p]));
    }
    // the digest gate's tail (gate.rs), last in the entry: kept as it is (its contexts name the
    // inlined keys by position, which the slot keeps)
    let gate = &payload[d.p..];
    crates.sort_unstable();
    crates.dedup();
    let key = tab.keys.id(&key);
    let mut e = E::default();
    e.u128(entry_key);
    e.u64(sum);
    write_features(&mut e, used);
    e.u32(key);
    e.u8(tier);
    let flat_len = inl.len() + kept.len() + crates.len() + direct.len() * 2;
    let summary_files_len = summary_files.len();
    e.u32(inl.len() as u32);
    for k in inl {
        e.u32(k);
    }
    e.u32(kept.len() as u32);
    for k in kept {
        e.u32(k);
    }
    e.u32(crates.len() as u32);
    for &c in crates.iter() {
        let next = tab.crates.len() as u32;
        let i = *tab.crate_at.entry(c).or_insert(next);
        if i == next {
            tab.crates.push(c);
        }
        e.u32(i);
    }
    e.u32(direct.len() as u32);
    for (k, flags) in direct {
        e.u32(k);
        e.u8(flags);
    }
    e.u32(summary_files.len() as u32);
    for f in summary_files {
        e.u64(f);
    }
    // the pc map as this run's maps hold it (jit.rs PcMap), positions naming image files
    let mut pc = Vec::with_capacity(raw.len() * 3);
    crate::jit::PcMap::encode_to(&mut pc, raw.into_iter().map(|(o, p)| (o, (files.get(relax_backend::rir::pos_file(p) as usize).copied().unwrap_or(u32::MAX) as u64) << 32 | (p & 0xffff_ffff) | (p & !relax_backend::rir::pos_plain(u64::MAX)))));
    let (text, trailer) = code.split_at_checked(code_len)?;
    // (every offset below is a u32: an image past that is not made)
    if blob.len() + text.len() > u32::MAX as usize || tail.len() + trailer.len() + pc.len() > u32::MAX as usize { return None; }
    // the code without its unwind trailer, in the code blob
    e.u32(blob.len() as u32);
    e.u32(text.len() as u32);
    // the trailer and the pc map, in the mapped tail (they stay in the image: Unit::unwind_at)
    e.u32(tail.len() as u32);
    e.u32(trailer.len() as u32);
    e.u32((tail.len() + trailer.len()) as u32);
    e.u32(pc.len() as u32);
    e.u32(rel.len() as u32);
    for (at, kind, t, ix) in rel {
        e.u32(at);
        e.u8(kind);
        e.u8(t);
        e.u32(ix);
    }
    e.bytes(gate);
    blob.extend_from_slice(text);
    tail.extend_from_slice(trailer);
    tail.extend_from_slice(&pc);
    out.0.extend_from_slice(&e.0);
    tab.flat_len += flat_len;
    tab.summary_files_len += summary_files_len;
    Some(())
}

// Skipping encoded identities without resolving them (enc_* / dec_* mirror these); `v` sees
// the crates and files they name (`key_crates`).

/// What an encoded identity names that a later run may not have: a crate (by its identity) or
/// a file version (enc_file's identity: path, text and owner).
#[derive(Clone, Copy)]
pub(crate) enum Atom {
    Def(u128, u128),
    BodyLocal(u128, u128, u32),
    File(u128),
}

/// A visitor that ignores what a skip sees.
pub(super) fn no_atoms(_: Atom) {}

fn skip_def(d: &mut D, v: &mut dyn FnMut(Atom)) -> Option<()> {
    let first = d.u128()?;
    if first == super::BODY_LOCAL_DEF_TAG {
        // (a body-local definition: its owner's crate and key, then its ordinal)
        v(Atom::BodyLocal(d.u128()?, d.u128()?, d.u32()?));
    } else {
        v(Atom::Def(first, d.u128()?));
    }
    Some(())
}

/// A closed shim/glue is named for the first still-closed definition in its key.
/// With multiple candidates that choice can change between runs.
fn unique_body_local(bytes: &[u8]) -> Result<Option<(u128, u128, u32)>, ()> {
    let mut body = Ok(None);
    skip_fnkey(&mut D { b: bytes, p: 0 }, 0, &mut |atom| {
        if let Atom::BodyLocal(ci, key, ord) = atom {
            let found = (ci, key, ord);
            if body == Ok(None) { body = Ok(Some(found)); }
            else if body != Ok(Some(found)) { body = Err(()); }
        }
    }).ok_or(())?;
    body
}

fn skip_file(d: &mut D, v: &mut dyn FnMut(Atom)) -> Option<()> {
    v(Atom::File(d.u128()?));
    Some(())
}

/// The type grammar is shared. Each identity format reads its own leaves.
pub(super) trait TypeVisitor {
    fn definition(&mut self, d: &mut D) -> Option<()>;
    fn file(&mut self, d: &mut D) -> Option<()>;
}

impl TypeVisitor for dyn FnMut(Atom) + '_ {
    fn definition(&mut self, d: &mut D) -> Option<()> { skip_def(d, self) }
    fn file(&mut self, d: &mut D) -> Option<()> { skip_file(d, self) }
}

fn skip_tys<V: TypeVisitor + ?Sized>(d: &mut D, depth: u32, v: &mut V) -> Option<()> {
    let n = d.u32()?;
    for _ in 0..n {
        skip_ty(d, depth + 1, v)?;
    }
    Some(())
}

fn skip_region(d: &mut D) -> Option<()> {
    match d.u8()? {
        0 => {}
        1 => {
            d.u32()?;
            d.u32()?;
        }
        _ => return None,
    }
    Some(())
}

fn skip_regions(d: &mut D) -> Option<()> {
    let n = d.u32()?;
    for _ in 0..n {
        skip_region(d)?;
    }
    Some(())
}

fn skip_const<V: TypeVisitor + ?Sized>(d: &mut D, depth: u32, v: &mut V) -> Option<()> {
    if depth > 64 {
        return None;
    }
    match d.u8()? {
        0 => {
            skip_ty(d, depth + 1, v)?;
            match d.u8()? {
                0 => {
                    d.u8()?;
                    d.u128()?;
                }
                1 => {
                    let n = d.u32()?;
                    for _ in 0..n {
                        skip_const(d, depth + 1, v)?;
                    }
                }
                _ => return None,
            }
        }
        1 => {
            d.u8()?;
            d.u8()?;
            v.definition(d)?;
            let n = d.u32()?;
            for _ in 0..n {
                match d.u8()? {
                    0 => skip_ty(d, depth + 1, v)?,
                    1 => skip_const(d, depth + 1, v)?,
                    2 => skip_region(d)?,
                    _ => return None,
                }
            }
        }
        2 => {
            d.u32()?;
        }
        3 => {
            d.u32()?;
            d.u32()?;
        }
        _ => return None,
    }
    Some(())
}

// Mirrors Cache::enc_ty tag for tag: a skip that stops short or runs long cuts the key bytes of
// every symbol and closure parent after it (the cache::tests::skip_matches_encoding test holds
// the two together).
pub(super) fn skip_ty<V: TypeVisitor + ?Sized>(d: &mut D, depth: u32, v: &mut V) -> Option<()> {
    if depth > 64 {
        return None;
    }
    match d.u8()? {
        1 | 2 | 3 | 6 => {}
        4 | 5 => {
            d.u8()?;
        }
        7 => skip_tys(d, depth, v)?,
        8 => {
            skip_ty(d, depth + 1, v)?;
            skip_const(d, depth + 1, v)?;
        }
        9 => skip_ty(d, depth + 1, v)?,
        10 => {
            d.u8()?;
            skip_region(d)?;
            skip_ty(d, depth + 1, v)?;
        }
        11 => {
            d.u8()?;
            skip_ty(d, depth + 1, v)?;
        }
        12 | 14 => {
            v.definition(d)?;
            skip_regions(d)?;
            skip_tys(d, depth, v)?;
        }
        13 => {
            skip_tys(d, depth, v)?;
            skip_ty(d, depth + 1, v)?;
            d.u8()?;
            d.u8()?;
            d.u8()?;
            d.u32()?;
        }
        17 | 29 => {
            v.file(d)?;
            d.u32()?;
            d.u64()?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
        }
        18 => {
            d.u8()?;
            d.u8()?;
            v.definition(d)?;
            skip_regions(d)?;
            skip_tys(d, depth, v)?;
        }
        19 => {
            v.definition(d)?;
            skip_regions(d)?;
            skip_region(d)?;
            d.u32()?;
            skip_tys(d, depth, v)?;
            let n = d.u32()?;
            for _ in 0..n {
                d.u32()?;
                v.definition(d)?;
                skip_ty(d, depth + 1, v)?;
            }
            let n = d.u32()?;
            for _ in 0..n {
                v.definition(d)?;
            }
        }
        20 => skip_const(d, depth + 1, v)?,
        27 => v.definition(d)?,
        // a type its tree wrote before: its atoms were visited there
        TY_BACKREF => {
            d.u32()?;
        }
        28 | 30 => {
            skip_ty(d, depth + 1, v)?;
            d.u32()?;
            d.u64()?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
            skip_ty(d, depth + 1, v)?;
        }
        _ => return None,
    }
    Some(())
}

pub(crate) fn skip_fnkey(d: &mut D, depth: u32, v: &mut dyn FnMut(Atom)) -> Option<()> {
    if depth > 32 {
        return None;
    }
    match KeyKind::of(d.u8()?)? {
        KeyKind::Inst => {
            skip_def(d, v)?;
            skip_tys(d, 0, v)
        }
        KeyKind::ClosureInFile => {
            skip_file(d, v)?;
            d.u32()?;
            d.u64()?;
            skip_fnkey(d, depth + 1, v)
        }
        // a closure by its owner's ordinal and its text (cache.rs closure_ordinal)
        KeyKind::Closure => {
            d.u32()?;
            d.u64()?;
            skip_fnkey(d, depth + 1, v)
        }
        KeyKind::Glue => {
            // a kind below 0xFF is one byte; 0xFF escapes to a u32 (cache.rs enc_fnkey)
            if d.u8()? == 0xFF {
                d.u32()?;
            }
            skip_ty(d, 0, v)
        }
        KeyKind::Shim => {
            let tag = d.u8()?;
            skip_def(d, v)?;
            match tag {
                0 => {}
                1 => {
                    d.u8()?;
                }
                2 | 4 | 5 => skip_ty(d, 0, v)?,
                3 => {
                    skip_def(d, v)?;
                    d.u8()?;
                }
                _ => return None,
            }
            skip_tys(d, 0, v)
        }
        // an unverified-mode twin: its base's key
        KeyKind::Twin => skip_fnkey(d, depth + 1, v),
        // a sandboxed twin: its domain's name and its base's key
        KeyKind::Sandbox => {
            d.str()?;
            skip_fnkey(d, depth + 1, v)
        }
        // a constant-evaluation twin: its base's key
        KeyKind::Ctfe => skip_fnkey(d, depth + 1, v),
        // a canonical drop plan: its structure (cache.rs enc_drop_plan)
        KeyKind::DropPlan => skip_drop_plan(d, depth + 1, v),
    }
}

/// A drop plan as cache.rs enc_drop_plan writes it: every key it names visited.
fn skip_drop_plan(d: &mut D, depth: u32, v: &mut dyn FnMut(Atom)) -> Option<()> {
    if depth > 32 {
        return None;
    }
    let tag = d.u8()?;
    // its destructor
    match d.u8()? {
        0 => {}
        1 => {
            skip_fnkey(d, depth + 1, v)?;
            if d.u8()? > 1 {
                return None;
            }
        }
        _ => return None,
    }
    let skip_tag = |d: &mut D| -> Option<()> {
        d.u32()?;
        d.u8()?;
        d.u8()?;
        Some(())
    };
    match tag {
        0 => skip_drop_steps(d, depth, v),
        1 => match d.u8()? {
            0 => {
                skip_tag(d)?;
                for _ in 0..d.u32()? {
                    d.u128()?;
                    skip_drop_steps(d, depth, v)?;
                }
                Some(())
            }
            1 => {
                skip_tag(d)?;
                d.u128()?;
                d.u128()?;
                skip_drop_steps(d, depth, v)
            }
            2 => {
                skip_tag(d)?;
                d.u128()?;
                d.u128()?;
                skip_drop_steps(d, depth, v)?;
                for _ in 0..d.u32()? {
                    d.u32()?;
                    skip_drop_steps(d, depth, v)?;
                }
                Some(())
            }
            _ => None,
        },
        _ => None,
    }
}

fn skip_drop_steps(d: &mut D, depth: u32, v: &mut dyn FnMut(Atom)) -> Option<()> {
    for _ in 0..d.u32()? {
        d.u32()?;
        match d.u8()? {
            0 => skip_drop_plan(d, depth + 1, v)?,
            1 => skip_fnkey(d, depth + 1, v)?,
            _ => return None,
        }
        // may_unwind, then the packed-copy flag (with its size and align): 0 or 1, as decoded
        if d.u8()? > 1 {
            return None;
        }
        match d.u8()? {
            0 => {}
            1 => {
                d.u32()?;
                d.u32()?;
            }
            _ => return None,
        }
        d.u32()?;
        d.u32()?;
    }
    Some(())
}


/// The two install passes share flat ranges. Both finish before the batch is dropped.
#[derive(Default)]
pub(crate) struct PrelinkBatch {
    pub slots: Vec<PrelinkedSlot>,
    pub pre_split_trailers: bool,
    /// no slot of the batch is a sandboxed twin (img_place knows from the key kinds), so the
    /// install need not look each slot's key up; false: look
    pub sandbox_free: bool,
    pub refs_pool: Vec<u32>,
    pub inlined_pool: Vec<u32>,
    pub kept_pool: Vec<u32>,
}

impl PrelinkBatch {
    pub(crate) fn refs_of(&self, s: &PrelinkedSlot) -> crate::jit::CodeRefsRef<'_> {
        s.refs_meta.view(&self.refs_pool)
    }
}

/// A slot installed from the startup image: its code (linked, at `at`), unwind trailer, pc map
/// and the slots its body inlined.
pub(crate) struct PrelinkedSlot {
    pub id: u32,
    pub at: u64,
    pub len: u32,
    /// its unwind trailer, read in place from the image's mapped tail (Unit::unwind_at)
    pub trailer: &'static [u8],
    pub part_trailer: Option<(u32, &'static [u8])>,
    pub trailer_crc32: Option<u32>,
    pub part_trailer_crc32: Option<u32>,
    pub pc: crate::jit::PcMap,
    /// the slots its code took in, at every tier: a live patch of one builds this code again
    /// (reload: `inlined_into`), which a copy inlined unguarded relies on (opt::unguard_prefix)
    pub inlined: (u32, u32),
    /// O3 code: the callees its build kept as calls for lack of a body (jit cached_tier1)
    pub kept: (u32, u32),
    /// tier-1 (O3) code (cache.rs TIER_O3)
    pub o3: bool,
    /// a live session: the patch flags and copy versions its code reads (jit note_guard_reads)
    pub guards: Vec<relax_backend::rir::Sym>,
    /// what its code references, as linked here (jit CodeTables::refs: the real-time walk)
    pub refs_meta: crate::jit::RefsMeta,
    /// O2 code (cache.rs TIER_O2): no O2 build for it this run
    pub o2: bool,
    /// baseline code (cache.rs TIER_BASE): built again at O2 after the first present
    pub base: bool,
    /// provisional code (cache.rs TIER_PROVISIONAL): its level (baseline 0, O1 1, O2 2), for the
    /// run summary's count of builds started for such slots (jit note_linked_provisional)
    pub provisional: Option<u8>,
    /// the kind of its key (its encoding's first byte), for what the install decides by it before
    /// the identity is decoded
    pub kind: Option<KeyKind>,
    /// the tier decision an earlier run stored for its code below O3 (Cache::tier_verdict_key; O3
    /// code: None, unused)
    pub verdict: TierVerdict,
    /// what its code was built from (gate.rs: its entry's digests)
    pub digest: Option<std::sync::Arc<crate::gate::CodeDigest>>,
}

impl PrelinkedSlot {
    /// Its calls and loops are counted for O3 (jit arm_counters), as its key's kind says.
    pub fn counted(&self) -> bool {
        self.kind.is_some_and(KeyKind::counted)
    }
}

/// One slot record of a loaded image (ranges into the flat arrays of `Img`).
pub(super) struct ImgSlot {
    pub(super) entry: u128,
    /// the checksum of the entry payload its code is (the store index's sum64): the entry under
    /// `entry` may since have been replaced by another payload (recorded again once a slot its
    /// code inlined changed), whose certificate says nothing about this code
    pub(super) sum: u64,
    pub(super) key: u32,
    pub(super) tier: u8,
    /// A valid stamp includes CoreAbi. A stale body stays out of prelink and resealing.
    pub(super) current_features: Option<std::num::NonZeroU64>,
    pub(super) inl: (usize, usize),
    /// O3 code: the callees it kept as calls for lack of a body
    pub(super) kept: (usize, usize),
    crates: (usize, usize),
    /// the direct answers its code stands on (pairs in `flat`: key, CERT_NOUNWIND / CERT_NOCAPTURE)
    /// and the files of the rest (a range of `Img::summary_files`)
    pub(super) direct: (usize, usize),
    pub(super) summary_files: (usize, usize),
    /// its machine code in the blob (offset, length), without the unwind trailer
    pub(super) code: (usize, usize),
    /// byte ranges of its unwind trailer and its pc map (PcMap's bytes) in the image's mapped
    /// tail (checked when the image is read: `parse_image`)
    pub(super) trailer: (usize, usize),
    pub(super) pc: (usize, usize),
    /// byte range of its relocation records (REL_SIZE each) in the boot part
    pub(super) rel: (usize, usize),
    /// its digest gate tail (gate.rs), in the boot part
    gate: (usize, usize),
}

/// An SPCS alias of a loaded image: its key and its exemplar's (`Img::keys` indices), and ranges
/// of `Img::alias_crates`: its validation crates followed by its shape dependency crates.
pub(super) struct ImgAlias {
    pub(super) key: u32,
    pub(super) phys: u32,
    pub(super) crates: (usize, usize),
    pub(super) deps: (usize, usize),
}

/// An image relocation record: offset u32, kind u8, target u8, index u32.
pub(super) const REL_SIZE: usize = 10;
/// No slot for an image key (not made: no installed slot names it; or its key did not decode).
pub(super) const NO_SLOT: u32 = u32::MAX;

/// Whether slot `id`'s bit is set in `bits`.
pub(super) fn has_bit(bits: &[u64], id: u32) -> bool {
    bits.get((id / 64) as usize).is_some_and(|w| w & (1u64 << (id % 64)) != 0)
}

/// Sets slot `id`'s bit in `bits` (grown to hold it).
pub(super) fn set_bit(bits: &mut Vec<u64>, id: u32) {
    let w = (id / 64) as usize;
    if bits.len() <= w { bits.resize(w + 1, 0); }
    bits[w] |= 1u64 << (id % 64);
}

/// A loaded startup image and what this run resolved of it so far: its boot part decoded for
/// the prelink (`'a`: nothing of it outlives that), its mapped tail read in place.
pub(super) struct Img<'a> {
    memo: FrontMemo,
    /// SPCS aliases whose exemplar's code is in the image (ranges of `alias_crates`: every crate
    /// it holds by, then a separate range for its shape dependencies)
    pub(super) aliases: Vec<ImgAlias>,
    pub(super) alias_crates: Vec<u32>,
    pub(super) crate_ok: Vec<bool>,
    pub(super) crate_ident: Vec<u128>,
    /// per key: every crate it names is unchanged, so it decodes (the others are decoded before
    /// any slot is linked to them: `prelink`)
    pub(super) key_ok: Vec<bool>,
    pub(super) keys: MappedKeys,
    pub(super) syms: Vec<&'a [u8]>,
    sym_direct_slot: Vec<(u32, u8, i64)>,
    pub(super) files: Vec<&'a [u8]>,
    pub(super) slots: Vec<ImgSlot>,
    pub(super) flat: Vec<u32>,
    /// the slots' summary files (ImgSlot::summary_files: `DepGraph::file_path_hash` values)
    pub(super) summary_files: Vec<u64>,
    /// keys of the functions thunk symbols name (their slots are made with the others)
    thunks: Vec<u32>,
    /// the boot part (relocation records and gate tails are read from it), and the slots' code
    pub(super) bytes: &'a [u8],
    pub(super) blob: &'a [u8],
    /// the slots' pc maps and unwind trailers, where the store maps them: what the installed
    /// slots keep of the image (`PrelinkedSlot::trailer`, `PcMap::mapped`)
    pub(super) mapped_tail: &'static [u8],
    /// per key: its slot in this run (NO_SLOT: none)
    slot: Vec<u32>,
    /// per symbol: what it resolved to (img_sym, place_data)
    sym_sym: Vec<Option<Option<relax_backend::rir::Sym>>>,
    /// the data objects (place_data), and the object each symbol names (NO_SLOT: none)
    pub(super) data: Vec<ImgData<'a>>,
    sym_obj: Vec<u32>,
    /// static symbols and the object of their cached initial value (placed with the data, so
    /// the static's initialization links it from there)
    pub(super) static_obj: Vec<(u32, u32)>,
    /// the image's files in this run (img_files), and the store that keeps the image mapped
    pc_files: Option<std::sync::Arc<crate::jit::PcFiles>>,
    store: std::sync::Arc<Store>,
    /// per relocation (its record's position in the image): the writable block made for it (`img_sym`)
    fresh: FxHashMap<usize, relax_backend::rir::Sym>,
    /// slots placed (or found with code) so far
    seen: FxHashSet<u32>,
    changed: u64,
    /// slots naming a changed crate whose code entry is still this run's (prelinked)
    rekeyed: u64,
    /// their check's ns
    t_check: u64,
    failed: u64,
    had_code: u64,
    t_syms: u64,
    /// (trace) per symbol tag: resolve ns and count; place_data ns
    t_tag: [(u64, u32); 10],
    t_place: u64,
    /// the symbols part of the prelink time is measured (verbose: a clock read per symbol
    /// otherwise costs thousands of clock reads at every warm start)
    timed: bool,
}

/// A startup image's crates as it was made from: (identity, fingerprint) each.
pub(super) fn image_crates(img: &[u8]) -> Option<Vec<(u128, u128)>> {
    let mut d = D { b: img, p: 0 };
    let nc = d.u32()? as usize;
    let mut out = Vec::with_capacity(nc.min(1 << 16));
    for _ in 0..nc { out.push((d.u128()?, d.u128()?)); }
    Some(out)
}

/// Whether `ok` holds over every part of `0..n`: past `min` items, parts on the image workers
/// (each part from its first item: a check that needs the item before reads it itself).
fn par_all(n: usize, min: usize, ok: &(dyn Fn(std::ops::Range<usize>) -> bool + Sync)) -> bool {
    let workers = if n >= min { image_workers() } else { 1 };
    if workers <= 1 {
        return ok(0..n);
    }
    let per = n.div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..n).step_by(per).map(|lo| scope.spawn(move || {
            let _thread = crate::zone_alloc::compiler_thread();
            ok(lo..(lo + per).min(n))
        })).collect();
        handles.into_iter().fold(true, |all, h| h.join().unwrap() && all)
    })
}

/// Reads a startup image (`build_image`'s layout): section `img` as the store maps it, with its
/// boot part decoded as `boot` (`image_boot`); `crate_ok(ident, fp)`: whether that crate is in
/// this program with that fingerprint.
pub(super) fn parse_image<'a>(img: &'static [u8], boot: &'a [u8], store: std::sync::Arc<Store>, crate_ok: impl Fn(u128, u128) -> bool) -> Option<Img<'a>> {
    parse_image_with_reason(img, boot, store, crate_ok, &mut None)
}

pub(super) fn parse_image_with_reason<'a>(
    img: &'static [u8], boot: &'a [u8], store: std::sync::Arc<Store>, crate_ok: impl Fn(u128, u128) -> bool,
    why: &mut Option<String>,
) -> Option<Img<'a>> {
    let crates = image_crates(img)?;
    let mut ok = Vec::with_capacity(crates.len());
    let mut crate_ident = Vec::with_capacity(crates.len());
    for (ident, fp) in crates {
        ok.push(crate_ok(ident, fp));
        crate_ident.push(ident);
    }
    let parts = mapped_image_parts(img)?;
    let mapped_tail = parts.tail;
    let keys = parts.keys;
    let nk = keys.len();
    // the key offsets rise from 0 to the arena's end, the sorted order names keys only (a large
    // table is checked in parts on the image workers: each part also against the offset before it)
    let word = |t: &[u8], i: usize| u32::from_le_bytes(t[i * 4..i * 4 + 4].try_into().unwrap());
    let (offs, sorted) = (keys.offs, keys.sorted);
    let n_offs = offs.len() / 4;
    let offs_ok = |r: std::ops::Range<usize>| r.into_iter().all(|i| if i == 0 { word(offs, 0) == 0 } else { word(offs, i) >= word(offs, i - 1) });
    let sorted_ok = |r: std::ops::Range<usize>| r.into_iter().all(|i| (word(sorted, i) as usize) < nk);
    let last = if n_offs == 0 { 0 } else { word(offs, n_offs - 1) };
    if !par_all(n_offs, 4096, &offs_ok) || last as usize != keys.arena.len() || !par_all(sorted.len() / 4, 4096, &sorted_ok) { return None; }
    if boot.len() > u32::MAX as usize { return None; }
    let mut d = D { b: boot, p: 0 };
    let mut tables: [Vec<&'a [u8]>; 2] = Default::default();
    for t in &mut tables {
        let n = d.u32()? as usize;
        t.reserve(n.min(1 << 20));
        for _ in 0..n { t.push(d.bytes()?); }
    }
    let [syms, files] = tables;
    let nthunks = d.u32()? as usize;
    let mut thunks = Vec::with_capacity(nthunks.min(1 << 20));
    for _ in 0..nthunks {
        let k = d.u32()?;
        if k as usize >= nk { return None; }
        thunks.push(k);
    }
    let mut sym_direct_slot = vec![(NO_SLOT, 0, 0); syms.len()];
    let mut direct = Vec::new();
    for _ in 0..d.u32()? {
        let ix = d.u32()? as usize;
        let key = d.u32()?;
        let tag = d.u8()?;
        let off = d.u64()? as i64;
        if ix >= syms.len() { return None; }
        direct.push((ix, key, tag, off));
    }
    // each direct symbol's name is its slot's key, tag and offset, byte for byte (checked in
    // parts on the image workers past 4096 of them)
    let direct_ok = |r: std::ops::Range<usize>| direct[r].iter().all(|&(ix, key, tag, off)| (|| {
        let mut sym = D { b: syms[ix], p: 0 };
        let kb = keys.key(key as usize)?;
        (matches!(tag, 7 | 12) && sym.u8()? == tag && sym.take(kb.len())? == kb
            && sym.u64()? as i64 == off && sym.p == sym.b.len()).then_some(())
    })().is_some());
    if !par_all(direct.len(), 4096, &direct_ok) { return None; }
    for &(ix, key, tag, off) in &direct {
        sym_direct_slot[ix] = (key, tag, off);
    }

    let kc_len = d.u32()? as usize;
    let unknown = d.u32()? as usize;
    let mut key_ok = vec![true; nk];
    for _ in 0..unknown { *key_ok.get_mut(d.u32()? as usize)? = false; }
    let mut kd = D { b: d.take(kc_len)?, p: 0 };
    if !ok.iter().all(|&b| b) {
        for valid in &mut key_ok {
            let n = kd.u32()?;
            if n == u32::MAX {
                *valid = false;
            } else {
                for _ in 0..n { *valid &= *ok.get(kd.u32()? as usize)?; }
            }
        }
        if kd.p != kd.b.len() { return None; }
    }
    let nd = d.u32()? as usize;
    let mut data = Vec::with_capacity(nd.min(1 << 20));
    for _ in 0..nd {
        let key = d.u128()?;
        if d.u8()? == 0 {
            data.push(ImgData { key, ok: false, align: 1, name: None, bytes: &[], rel: (0, 0) });
            continue;
        }
        let align = d.u64()?;
        // an alignment from disk is a power of two no larger than a page (the layout below
        // rounds by it): anything else is a corrupt image, a miss
        if !data_align_ok(align) {
            return None;
        }
        let name = match d.u8()? {
            0 => None,
            _ => Some(d.bytes()?),
        };
        let bytes = d.bytes()?;
        let nr = d.u32()? as usize;
        let rel = (d.p, d.p.checked_add(nr.checked_mul(DREL_SIZE)?)?);
        d.take(rel.1 - rel.0)?;
        data.push(ImgData { key, ok: true, align, name, bytes, rel });
    }
    // Every pointer word a data relocation writes lies inside its object (in parts on the image
    // workers past 512 objects).
    let drel_ok = |r: std::ops::Range<usize>| data[r].iter().all(|o| boot[o.rel.0..o.rel.1].chunks_exact(DREL_SIZE)
        .all(|c| drel_in_object(u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as usize, o.bytes.len())));
    if !par_all(data.len(), 512, &drel_ok) { return None; }
    let mut sym_obj = vec![NO_SLOT; syms.len()];
    for _ in 0..d.u32()? {
        let s = d.u32()? as usize;
        let o = d.u32()?;
        if s >= sym_obj.len() || o as usize >= data.len() {
            return None;
        }
        sym_obj[s] = o;
    }
    let mut static_obj = Vec::new();
    for _ in 0..d.u32()? {
        let s = d.u32()?;
        let o = d.u32()?;
        if s as usize >= sym_obj.len() || o as usize >= data.len() {
            return None;
        }
        static_obj.push((s, o));
    }
    let flat_len = d.u32()? as usize;
    let summary_files_len = d.u32()? as usize;
    let ns = d.u32()? as usize;
    if flat_len > boot.len() || summary_files_len > boot.len() / 8 { return None; }
    let mut slots = Vec::with_capacity(ns.min(1 << 20));
    let mut flat = Vec::with_capacity(flat_len.min(1 << 24));
    let mut summary_files = Vec::with_capacity(summary_files_len.min(1 << 24));
    for _ in 0..ns {
        let entry = d.u128()?;
        let sum = d.u64()?;
        let (used, epochs) = (d.u64()?, d.u64()?);
        let current_features = std::num::NonZeroU64::new(used)
            .filter(|_| features_current(used, epochs, crate::codegen_id::target_arch()));
        let key = d.u32()?;
        if key as usize >= nk { return None; }
        let tier = d.u8()?;
        let a = flat.len();
        for _ in 0..d.u32()? {
            flat.push(d.u32()?);
        }
        let inl = (a, flat.len());
        // (a provisional code's pending slots: not used at the link; O3 code's kept calls are)
        for _ in 0..d.u32()? {
            let k = d.u32()?;
            if tier == TIER_O3 {
                flat.push(k);
            }
        }
        let kept = (inl.1, flat.len());
        for _ in 0..d.u32()? {
            flat.push(d.u32()?);
        }
        let crates = (kept.1, flat.len());
        for _ in 0..d.u32()? {
            let k = d.u32()?;
            let flags = d.u8()?;
            if flags == 0 || flags & !(super::CERT_NOUNWIND | super::CERT_NOCAPTURE) != 0 { return None; }
            flat.push(k);
            flat.push(flags as u32);
        }
        let direct = (crates.1, flat.len());
        let a = summary_files.len();
        for _ in 0..d.u32()? {
            summary_files.push(d.u64()?);
        }
        let files_at = (a, summary_files.len());
        let off = d.u32()? as usize;
        let len = d.u32()? as usize;
        // its trailer and its pc map lie inside the mapped tail (the installed slot reads them
        // there for the rest of the run)
        let mut in_tail = || {
            let at = d.u32()? as usize;
            let end = at.checked_add(d.u32()? as usize)?;
            (end <= parts.key_arena_off).then_some((at, end))
        };
        let trailer = in_tail()?;
        let pc = in_tail()?;
        let nr = d.u32()? as usize;
        let rel = (d.p, d.p.checked_add(nr.checked_mul(REL_SIZE)?)?);
        d.take(rel.1 - rel.0)?;
        let ng = d.u32()? as usize;
        let gate = (d.p, d.p.checked_add(ng)?);
        d.take(ng)?;
        slots.push(ImgSlot { entry, sum, key, tier, current_features, inl, kept, crates, direct, summary_files: files_at, code: (off, len), trailer, pc, rel, gate });
    }
    let blob = d.bytes()?;
    let na = d.u32()? as usize;
    let mut aliases = Vec::with_capacity(na.min(1 << 20));
    let mut alias_crates = Vec::new();
    for _ in 0..na {
        let (lk, pk) = (d.u32()?, d.u32()?);
        if lk as usize >= nk || pk as usize >= nk { return None; }
        let lo = alias_crates.len();
        let mut mid = lo;
        for part in 0..2 {
            for _ in 0..d.u32()? {
                let ci = d.u32()?;
                if ci as usize >= ok.len() {
                    *why = Some(format!("image alias {lk} has unknown crate index {ci} ({} crates)", ok.len()));
                    return None;
                }
                alias_crates.push(ci);
            }
            if part == 0 { mid = alias_crates.len(); }
        }
        aliases.push(ImgAlias { key: lk, phys: pk, crates: (lo, mid), deps: (mid, alias_crates.len()) });
    }
    let memo = FrontMemo::decode(&mut d, &keys, &key_ok, &syms)?;
    if d.p != boot.len() || flat.len() != flat_len || summary_files.len() != summary_files_len { return None; }
    Some(Img {
        memo,
        aliases,
        alias_crates,
        crate_ok: ok,
        crate_ident,
        key_ok,
        slot: vec![NO_SLOT; keys.len()],
        sym_sym: vec![None; syms.len()],
        data,
        sym_obj,
        static_obj,
        pc_files: None,
        store,
        keys,
        sym_direct_slot,
        syms,
        files,
        slots,
        flat,
        summary_files,
        thunks,
        bytes: boot,
        blob,
        mapped_tail,
        fresh: FxHashMap::default(),
        seen: FxHashSet::default(),
        changed: 0,
        rekeyed: 0,
        t_check: 0,
        failed: 0,
        had_code: 0,
        t_syms: 0,
        t_tag: [(0, 0); 10],
        t_place: 0,
        timed: false,
    })
}

/// A data object of a loaded image (bytes and relocation records read from its boot part).
pub(super) struct ImgData<'a> {
    pub(super) key: u128,
    pub(super) ok: bool,
    pub(super) align: u64,
    pub(super) name: Option<&'a [u8]>,
    pub(super) bytes: &'a [u8],
    pub(super) rel: (usize, usize),
}

/// The index of the key encoded as `b` in an image's key table of `n` keys (`sorted(i)`: the
/// i-th key index in the order of the keys' bytes; `key(k)`: key k's bytes).
fn key_index<'k>(n: usize, sorted: impl Fn(usize) -> usize, key: impl Fn(usize) -> Option<&'k [u8]>, b: &[u8]) -> Option<usize> {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let k = sorted(mid);
        match key(k)?.cmp(b) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some(k),
        }
    }
    None
}

/// A data object's alignment as an image may give it: a power of two, at most a page.
fn data_align_ok(align: u64) -> bool {
    align.is_power_of_two() && align <= 4096
}

/// A data relocation's pointer word [off, off + 8) lies inside an object of `len` bytes.
fn drel_in_object(off: usize, len: usize) -> bool {
    off.checked_add(8).is_some_and(|end| end <= len)
}

impl Img<'_> {
    /// The index of the key encoded as `b` in the image's key table.
    pub(crate) fn key_index(&self, b: &[u8]) -> Option<usize> {
        self.keys.key_index(b)
    }

    /// The relocation record at boot position `at` (offset, kind, target, index).
    pub(super) fn rel_at(&self, at: usize) -> Option<(u32, RelocKind, u8, u32)> {
        let b = self.bytes.get(at..at + REL_SIZE)?;
        let u = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Some((u(0), kind_of(b[4])?, b[5], u(6)))
    }

    /// The data relocation record at boot position `at` (offset, target, index, addend).
    pub(super) fn drel_at(&self, at: usize) -> (u32, u8, u32, u64) {
        let b = &self.bytes[at..at + DREL_SIZE];
        let u = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        (u(0), b[4], u(5), u64::from_le_bytes(b[9..17].try_into().unwrap()))
    }

    /// The slot image key `k` names in this run.
    fn slot_of(&self, k: u32) -> Option<u32> {
        self.slot.get(k as usize).copied().filter(|&s| s != NO_SLOT)
    }
}

/// Store images carry a sorted index. Tests build owned keys in slot order and sort them.
#[derive(Clone)]
enum KeyBacking {
    Mapped { store: std::sync::Arc<Store>, keys: MappedKeys },
    #[cfg(test)]
    Indexed { arena: KeyArenaPin, offs: KeyArenaPin, sorted: Box<[u32]> },
}

#[derive(Clone)]
enum KeyArenaPin {
    Mapped { _store: std::sync::Arc<Store>, arena: &'static [u8] },
    #[cfg(test)]
    Owned(std::sync::Arc<[u8]>),
}

impl KeyArenaPin {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Mapped { arena, .. } => arena,
            #[cfg(test)]
            Self::Owned(arena) => arena,
        }
    }
}

/// The prelinked keys and their slots in this run.
#[derive(Clone)]
pub(crate) struct ImageIds {
    keys: KeyBacking,
    /// per key: its slot (NO_SLOT: none, or its key did not decode)
    slot: Vec<u32>,
    /// the keys whose slots the prelink made, in image order (slots `first..`)
    pending: Vec<u32>,
    first: u32,
}

impl ImageIds {
    /// Of image `im` (whose boot part is at most u32::MAX bytes: `parse_image`), with the slots
    /// `first..` the prelink made for keys `pending`.
    fn new(im: &Img, pending: Vec<u32>, first: u32) -> Self {
        ImageIds { keys: KeyBacking::Mapped { store: im.store.clone(), keys: im.keys }, slot: im.slot.clone(), pending, first }
    }

    #[cfg(test)]
    fn from_keys(keys: &[Vec<u8>], first: u32) -> Result<Self, String> {
        let n = u32::try_from(keys.len()).map_err(|_| "too many snapshot keys")?;
        let mut arena = Vec::new();
        let mut offs = Vec::with_capacity((keys.len() + 1) * 4);
        offs.extend_from_slice(&0u32.to_le_bytes());
        for key in keys {
            arena.extend_from_slice(key);
            let end = u32::try_from(arena.len()).map_err(|_| "snapshot key arena exceeds u32")?;
            offs.extend_from_slice(&end.to_le_bytes());
        }
        Self::indexed(KeyArenaPin::Owned(arena.into()), KeyArenaPin::Owned(offs.into()), first, n)
    }

    #[cfg(test)]
    fn indexed(arena: KeyArenaPin, offs: KeyArenaPin, first: u32, n: u32) -> Result<Self, String> {
        let words = offs.as_slice();
        let bytes = arena.as_slice();
        if words.len() as u64 != (u64::from(n) + 1) * 4 || index_word(words, 0) != Some(0)
            || index_word(words, n as usize).map(|i| i as usize) != Some(bytes.len()) {
            return Err("invalid snapshot key offsets".into());
        }
        let pending: Vec<_> = (0..n).collect();
        let slot = (first..first.checked_add(n).ok_or("snapshot slot range overflow")?).collect();
        let mut sorted = Vec::with_capacity(n as usize);
        for &id in &pending {
            let lo = index_word(words, id as usize).unwrap() as usize;
            let hi = index_word(words, id as usize + 1).unwrap() as usize;
            let key = bytes.get(lo..hi).ok_or_else(|| format!("invalid key range for slot {id}"))?;
            sorted.push((key, id));
        }
        sorted.sort_unstable();
        let sorted = sorted.into_iter().map(|(_, id)| id).collect();
        Ok(Self { keys: KeyBacking::Indexed { arena, offs, sorted }, slot, pending, first })
    }

    #[cfg(test)]
    pub(super) fn test_decode(c: &mut Cache, u: &mut Unit, keys: &[Vec<u8>], parallel: bool) -> Vec<u32> {
        Self::test_decode_report(c, u, keys, parallel).0
    }

    #[cfg(test)]
    fn test_decode_report(c: &mut Cache, u: &mut Unit, keys: &[Vec<u8>], parallel: bool) -> (Vec<u32>, Vec<(usize, bool)>, usize) {
        let first = u.new_slots(keys.len());
        c.image_ids = Some(std::sync::Arc::new(Self::from_keys(keys, first).unwrap()));
        let mut linker = unsafe { Linker::new(c) };
        if parallel {
            linker.decode_identities(u);
        } else {
            for id in first..first + keys.len() as u32 { linker.name_unnamed(u, id); }
        }
        (c.image_ids.as_ref().unwrap().slot.clone(), linker.decode_batches, linker.worker_drop_plans)
    }

    /// The byte range of key `k` in the arena.
    fn key_range(&self, k: usize) -> Option<(usize, usize)> {
        match &self.keys {
            KeyBacking::Mapped { keys, .. } => keys.key_range(k),
            #[cfg(test)]
            KeyBacking::Indexed { offs, .. } => Some((index_word(offs.as_slice(), k)? as usize, index_word(offs.as_slice(), k.checked_add(1)?)? as usize)),
        }
    }

    fn pin_arena(&self) -> KeyArenaPin {
        match &self.keys {
            KeyBacking::Mapped { store, keys } => KeyArenaPin::Mapped { _store: store.clone(), arena: keys.arena },
            #[cfg(test)]
            KeyBacking::Indexed { arena, .. } => arena.clone(),
        }
    }

    fn key(&self, k: usize) -> Option<&[u8]> {
        match &self.keys {
            KeyBacking::Mapped { keys, .. } => keys.key(k),
            #[cfg(test)]
            KeyBacking::Indexed { arena, .. } => {
                let (lo, hi) = self.key_range(k)?;
                arena.as_slice().get(lo..hi)
            }
        }
    }

    /// The index of the key encoded as `b`.
    pub(crate) fn key_index(&self, b: &[u8]) -> Option<usize> {
        match &self.keys {
            KeyBacking::Mapped { keys, .. } => keys.key_index(b),
            #[cfg(test)]
            KeyBacking::Indexed { sorted, .. } => key_index(sorted.len(), |i| sorted[i] as usize, |k| self.key(k), b),
        }
    }

    /// The slot of the image key encoded as `b`.
    pub(crate) fn slot_of(&self, b: &[u8]) -> Option<u32> {
        let k = self.key_index(b)?;
        Some(self.slot[k]).filter(|&s| s != NO_SLOT)
    }

    /// The key slot `id` was made from, if the prelink made it and the key decoded.
    pub(super) fn bytes_of(&self, id: u32) -> Option<&[u8]> {
        let k = *self.pending.get(id.checked_sub(self.first)? as usize)? as usize;
        if self.slot[k] != id { return None; }
        self.key(k)
    }

    /// The heap bytes of the keys and their index (memory accounting).
    pub(super) fn heap_bytes(&self) -> usize {
        let owned = match &self.keys {
            KeyBacking::Mapped { .. } => 0,
            #[cfg(test)]
            KeyBacking::Indexed { arena, offs, sorted } => {
                let owned = |pin: &KeyArenaPin| match pin { KeyArenaPin::Owned(b) => b.len(), _ => 0 };
                owned(arena) + owned(offs) + sorted.len() * 4
            }
        };
        owned + (self.slot.capacity() + self.pending.capacity()) * 4
    }
}

type ClosureOrds = crate::fxhash::HashMap<(DefId, u32), std::sync::Arc<[u32]>>;

/// The owner freezes the program and these tables until the scoped workers join.
/// Workers never borrow the cache cell, resolve parent slots, or initiate a lazy parse.
struct DecodeView<'a> {
    unit: &'a Unit,
    link: Option<&'a LinkDefinitions>,
    memo: Option<&'a FrontMemo>,
    crate_by_ident: &'a FxHashMap<u128, u32>,
    mapped: Option<&'a collected::MappedDefinitions>,
    def_maps: &'a DefMaps,
    file_ids: &'a FxHashMap<u128, u32>,
    closure_fps: Option<&'a ClosureFingerprints>,
    closure_ords: Option<&'a ClosureOrds>,
    /// wave 1's cpu over its workers (ns): keys decoded, slots named, slots made
    cpu: [std::sync::atomic::AtomicU64; 3],
    /// the boot trace reads `cpu` (the clock is read per key only then)
    timed: bool,
    /// the interned lists of 1..=8 erased regions (index n: n of them), for every worker
    erased_regions: [crate::types::RegionArgsId; 9],
}

/// A worker decoder's direct-mapped caches (entries; powers of two).
const DEF_CACHE: usize = 16_384;
const TY_CACHE: usize = 4096;
const LIST_CACHE: usize = 4096;
const ADT_CACHE: usize = 4096;

// Unit as a whole is owner-only. decode accesses immutable front-end metadata and
// synchronized type interners/coroutine tables. Publication waits for all workers.
unsafe impl Sync for DecodeView<'_> {}

enum WorkerDecode {
    Ok(crate::jit::PredecodedSlot, std::ops::Range<usize>, std::ops::Range<usize>),
    DropPlan(Vec<DropPlan>, std::ops::Range<usize>, std::ops::Range<usize>),
    /// a closure or twin whose parent the startup image does not name: the parent's key (its
    /// slot is the owner's lookup, staged_fn_id), the closure's (file, expression), and the
    /// parent's slot when it existed before the owner's walk began (probe_detached)
    Detached(FnKey, Option<(u32, u32)>, Option<u32>),
    Invalid,
    DeferSerial,
}

#[derive(Default)]
struct TouchedClosures {
    fps: Vec<(u32, u32, u64)>,
    coros: Vec<(u32, u32)>,
}

impl TouchedClosures {
    fn replay(&self, u: &Unit, c: &mut Cache, fps: std::ops::Range<usize>, coros: std::ops::Range<usize>) -> bool {
        let fps = &self.fps[fps];
        // An earlier serial key can parse a file or record a conflicting identity.
        if !fps.iter().all(|&(f, e, fp)| match c.decoded_text_fp(u, f, e) {
            Some(have) => have == fp,
            None => c.closure_fps.get(&(f, e)).is_none_or(|known| known == fp),
        }) { return false; }
        for &(f, e, fp) in fps {
            if c.decoded_text_fp(u, f, e).is_none() { c.closure_fps.insert_first((f, e), fp); }
        }
        for &(f, e) in &self.coros[coros] { c.note_coroutine(u, f, e); }
        true
    }
}

fn remap_drop_steps(steps: &mut [DropStep], map: &[DropPlanId]) {
    for step in steps {
        if let DropCallee::Plan(id) = &mut step.callee {
            *id = map[id.0 as usize];
        }
    }
}

fn remap_drop_plan(plan: &mut DropPlan, map: &[DropPlanId]) {
    match plan {
        DropPlan::Flat { steps, .. } => remap_drop_steps(steps, map),
        DropPlan::Enum { kind, .. } => match kind {
            EnumDropKind::Direct { variants, .. } => {
                for (_, steps) in variants { remap_drop_steps(steps, map); }
            }
            EnumDropKind::NicheUntaggedOnly { steps, .. } => remap_drop_steps(steps, map),
            EnumDropKind::NicheGeneral { untagged_steps, niche_variants, .. } => {
                remap_drop_steps(untagged_steps, map);
                for (_, steps) in niche_variants { remap_drop_steps(steps, map); }
            }
        },
    }
}

fn intern_plans(u: &Unit, plans: Vec<DropPlan>) -> DropPlanId {
    let mut map = Vec::with_capacity(plans.len());
    for mut plan in plans {
        remap_drop_plan(&mut plan, &map);
        map.push(u.drop_plans.intern(plan));
    }
    *map.last().expect("decoded root drop plan")
}

pub(super) struct VerifiedDomain {
    pub(super) generation: std::sync::Arc<()>,
    pub(super) dom: u32,
    pub(super) crates: Box<[u32]>,
    pub(super) code: Option<CodeRow>,
}

/// A direct link can overlap the owner's next lookup. Pin immutable definition
/// maps, never the cache cell or a borrow of the current front.
pub(super) struct LinkDefinitions {
    pub(super) generation: std::sync::Arc<()>,
    data: std::sync::Arc<LinkData>,
    front: std::sync::Weak<crate::jit::FrontShared>,
    crate_ident: Vec<u128>,
    def_keys: std::sync::Arc<FxHashMap<DefId, u128>>,
    depth: Vec<u32>,
    crate_closure: Vec<Vec<u64>>,
    crate_by_ident: FxHashMap<u128, u32>,
    mapped: Option<collected::MappedDefinitions>,
    def_maps: DefMaps,
    file_ids: FxHashMap<u128, u32>,
    erased_regions: [crate::types::RegionArgsId; 9],
}

impl LinkDefinitions {
    pub(super) fn new(u: &Unit, c: &Cache, data: std::sync::Arc<LinkData>) -> Self {
        Self {
            generation: std::sync::Arc::new(()), data,
            front: std::sync::Arc::downgrade(&u.front), crate_by_ident: c.crate_by_ident.clone(),
            crate_ident: c.crate_ident.clone(), def_keys: c.def_keys.clone(),
            depth: c.depth.clone(), crate_closure: c.crate_closure.clone(),
            mapped: c.mapped_definitions.clone(), def_maps: c.def_maps.clone(), file_ids: c.file_ids.clone(),
            erased_regions: DecodeView::new(u, c).erased_regions,
        }
    }
}

#[derive(Default)]
pub(crate) struct LinkWorker {
    generation: std::sync::Weak<LinkSymbols>,
    tables: Option<WorkerTables>,
}

impl LinkWorker {
    pub(super) fn with_reader<R>(&mut self, u: &Unit, pin: Option<&std::sync::Arc<LinkSymbols>>,
        f: impl FnOnce(Option<&mut WorkerDecoder<'_>>) -> R) -> R {
        let Some(pin) = pin.filter(|m| m.epoch == crate::jit::patch_epoch()
            && m.defs.front.as_ptr() == std::sync::Arc::as_ptr(&u.front)) else { return f(None) };
        if self.generation.as_ptr() != std::sync::Arc::as_ptr(pin) {
            self.generation = std::sync::Arc::downgrade(pin);
            self.tables = None;
        }
        let defs = &pin.defs;
        let view = DecodeView {
            unit: u, link: Some(defs), memo: None, crate_by_ident: &defs.crate_by_ident, mapped: defs.mapped.as_ref(),
            def_maps: &defs.def_maps, file_ids: &defs.file_ids, closure_fps: None, closure_ords: None,
            cpu: Default::default(), timed: false, erased_regions: defs.erased_regions,
        };
        f(Some(&mut view.reader(self.tables.get_or_insert_with(WorkerTables::new))))
    }
}

/// Plan IDs in a worker's tree are local. Intern children before their
/// parents on the owner, in precisely the order of the serial decoder.
#[derive(Clone)]
pub(super) enum LinkKey {
    Plain(FnKey),
    Plans(Vec<DropPlan>),
}

impl LinkKey {
    pub(super) fn resolve(self, u: &Unit) -> FnKey {
        match self {
            Self::Plain(key) => key,
            Self::Plans(plans) => crate::lower::drop_plan::plan_key(u, intern_plans(u, plans)),
        }
    }
}

struct WorkerTables {
    encoded: E,
    ty_written: Vec<TyTree>,
    ty_written_spare: Vec<TyTree>,
    /// definitions decoded, by crate and definition key
    def_cache: crate::fxhash::HashMap<(u32, u128), DefId>,
    /// interned types by kind (TyId(u32::MAX): empty), before the shared interner
    ty_cache: Box<[(TyKind, TyId)]>,
    /// interned lists of up to 4 types (length 0: empty), before the shared interner
    list_cache: Box<[([TyId; 4], u8, crate::types::TyList)]>,
    /// ADT generic counts found (DefId(u32::MAX): empty; only found ones are kept)
    adt_cache: Box<[(DefId, u32)]>,
    fn_gen_cache: crate::fxhash::HashMap<DefId, Option<u32>>,
}

impl WorkerTables {
    fn new() -> Self {
        Self {
            encoded: E::default(), ty_written: Vec::new(), ty_written_spare: Vec::new(),
            def_cache: { let mut m = crate::fxhash::HashMap::default(); m.reserve(DEF_CACHE); m },
            ty_cache: vec![(TyKind::Never, TyId(u32::MAX)); TY_CACHE].into_boxed_slice(),
            list_cache: vec![([TyId(0); 4], 0, crate::types::TyList::default()); LIST_CACHE].into_boxed_slice(),
            adt_cache: vec![(DefId(u32::MAX), 0); ADT_CACHE].into_boxed_slice(), fn_gen_cache: Default::default(),
        }
    }
}

pub(super) struct WorkerDecoder<'a> {
    view: &'a DecodeView<'a>,
    ty_read: TyRead,
    ty_read_spare: Vec<Vec<TyId>>,
    ty_args_scratch: Vec<TyId>,
    /// the last crate identity decoded and its crate (u32::MAX: none yet): a key's definitions
    /// are mostly of one crate
    crate_cache: (u128, u32),
    tables: &'a mut WorkerTables,
    name_buf: String,
    def_names: crate::fxhash::HashMap<DefId, String>,
    local_closure_ords: ClosureOrds,
    touched: TouchedClosures,
    /// One slot's plans in wire traversal order. Each child precedes its parent.
    slot_plans: Vec<DropPlan>,
    slot_fp_lo: usize,
    defer: bool,
    shim: bool,
    /// a body-local definition the key names whose body is still closed (dec_def): the slot is
    /// named by its owner, without opening the body (fn_name reads the definitions it names)
    closed_body: Option<DefId>,
}

impl<'a> DecodeView<'a> {
    fn new(unit: &'a Unit, c: &'a Cache) -> Self {
        Self { unit, link: None, memo: c.front_memo.as_ref(), crate_by_ident: &c.crate_by_ident, mapped: c.mapped_definitions.as_ref(),
            def_maps: &c.def_maps, file_ids: &c.file_ids, closure_fps: Some(&c.closure_fps), closure_ords: Some(&c.closure_ords),
            cpu: Default::default(), timed: c.verbose && std::env::var_os("RELAX_BOOT_TRACE").is_some(),
            erased_regions: std::array::from_fn(|n| unit.tcx.tys.intern_region_args(&[crate::types::RegionId::ERASED; 8][..n])) }
    }

    fn reader<'r>(&'r self, tables: &'r mut WorkerTables) -> WorkerDecoder<'r> {
        WorkerDecoder {
            view: self, tables, ty_read: Vec::new(), ty_read_spare: Vec::new(), ty_args_scratch: Vec::new(),
            crate_cache: (0, u32::MAX), name_buf: String::new(), def_names: Default::default(),
            local_closure_ords: Default::default(), touched: Default::default(), slot_plans: Vec::new(), slot_fp_lo: 0, defer: false, shim: false, closed_body: None,
        }
    }

    /// One contiguous share in image order. The caller supplies the result
    /// range so a decoded key moves straight into its wave-two position.
    fn decode(&self, first: u32, jobs: &[(usize, u32, KeyKind, &[u8])], mut emit: impl FnMut(usize, WorkerDecode))
        -> (ClosureOrds, TouchedClosures) {
        let _thread = crate::zone_alloc::compiler_thread();
        let mut tables = WorkerTables::new();
        let mut reader = self.reader(&mut tables);
        let _slots = crate::zone_alloc::slots();
        let mut cpu = [0u64; 3];
        let clock = || if self.timed { crate::jit::wall_ns() } else { 0 };
        for &(i, k, kind, b) in jobs {
            let t0 = clock();
            reader.slot_plans.clear();
            reader.defer = false;
            reader.closed_body = None;
            reader.shim = matches!(kind, KeyKind::Shim | KeyKind::DropPlan);
            reader.slot_fp_lo = reader.touched.fps.len();
            let coro_lo = reader.touched.coros.len();
            let key = reader.dec_independent_key(self.unit, kind, &mut D { b, p: 1 });
            let t_key = clock();
            cpu[0] += t_key - t0;
            let fps = reader.slot_fp_lo..reader.touched.fps.len();
            let coros = coro_lo..reader.touched.coros.len();
            let result = if reader.defer || kind == KeyKind::DropPlan && reader.closed_body.is_some() || key.is_none() && !(fps.is_empty() && coros.is_empty()) {
                // A failed serial decode may still have recorded facts before the failure.
                reader.touched.fps.truncate(fps.start);
                reader.touched.coros.truncate(coros.start);
                reader.slot_plans.clear();
                WorkerDecode::DeferSerial
            } else if key.is_some() && kind == KeyKind::DropPlan {
                WorkerDecode::DropPlan(std::mem::take(&mut reader.slot_plans), fps, coros)
            } else if let Some(key) = key {
                // (a body-local definition whose body is still closed is named by its owner:
                // fn_name would open its body to name it)
                let closed;
                let memo_name = if self.unit.keeps_live_name(first + i as u32) { Some("") } else { self.memo.and_then(|m| m.slot_name(self.unit, k, &key, reader.closed_body)) };
                let name = if memo_name.is_some() { memo_name } else { match &key {
                    FnKey::Inst(def, _) => Some(reader.def_names.entry(*def)
                        .or_insert_with(|| super::closed_body_slot_name(self.unit, &key, None)
                            .unwrap_or_else(|| crate::lower::display_path(&self.unit.prog, *def))).as_str()),
                    _ => { closed = super::closed_body_slot_name(self.unit, &key, reader.closed_body); closed.as_deref() }
                } };
                let t1 = clock();
                let slot = self.unit.predecode_in_slots_with(first + i as u32, key, name, &mut reader.name_buf);
                let t2 = clock();
                cpu[1] += t1 - t_key;
                cpu[2] += t2 - t1;
                WorkerDecode::Ok(slot, fps, coros)
            } else {
                WorkerDecode::Invalid
            };
            emit(i, result);
        }
        for (acc, ns) in self.cpu.iter().zip(cpu) {
            acc.fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
        }
        (reader.local_closure_ords, reader.touched)
    }

    fn decode_dependent(&self, first: u32, ids: &ImageIds, decoded: &[Option<(usize, WorkerDecode)>],
        part: &[(usize, KeyKind, &[u8])]) -> (Vec<(usize, WorkerDecode)>, ClosureOrds, TouchedClosures)
    {
        let _thread = crate::zone_alloc::compiler_thread();
        let mut tables = WorkerTables::new();
        let mut reader = self.reader(&mut tables);
        let _slots = crate::zone_alloc::slots();
        let mut results = Vec::with_capacity(part.len());
        for &(i, kind, bytes) in part {
            let mut d = D { b: bytes, p: 1 };
            let slot = (|| {
                let file = if kind == KeyKind::ClosureInFile { Some(reader.dec_file(self.unit, &mut d)?) } else { None };
                let (expr, fp) = if kind == KeyKind::Twin { (0, 0) } else { (d.u32()?, d.u64()?) };
                let start = d.p;
                skip_fnkey(&mut d, 0, &mut no_atoms)?;
                if d.p != bytes.len() { return None; }
                let Some(parent) = ids.slot_of(&bytes[start..]) else {
                    // a parent outside the image: its key decoded here, its slot found by the owner
                    let pk = reader.dec_detached_parent(self.unit, &bytes[start..])?;
                    let at = match (kind, file) {
                        (KeyKind::Twin, _) => None,
                        (_, Some(file)) => {
                            if !reader.dependent_fp(self.unit, file, expr, fp) { return None; }
                            Some((file, expr))
                        }
                        _ => {
                            let FnKey::Inst(def, _) = pk else { return None };
                            let owner = def.skeleton();
                            let f = self.unit.prog.def(owner).file;
                            if self.unit.prog.files[f as usize].lazy.is_some() && self.memo.and_then(|m| m.ords(self.unit, owner, f)).is_none() { return None; }
                            Some(reader.closure_at(self.unit, owner, expr, fp)?)
                        }
                    };
                    return Some(Err(WorkerDecode::Detached(pk, at, None)));
                };
                let (_, WorkerDecode::Ok(base, _, _)) = decoded.get(parent.checked_sub(first)? as usize)?.as_ref()? else { return None };
                let id = first + i as u32;
                if kind == KeyKind::Twin {
                    use std::fmt::Write;
                    reader.name_buf.clear();
                    if !self.unit.keeps_live_name(id) { let _ = write!(reader.name_buf, "{} [unverified]", base.name); }
                    let mut slot = self.unit.predecode_in_slots(id, FnKey::Plain(parent), Some(&reader.name_buf));
                    slot.file = base.file;
                    return Some(Ok(slot));
                }
                let (file, expr) = if let Some(file) = file {
                    // A serial predecessor may still open a lazy file or change its fingerprint facts.
                    if !reader.dependent_fp(self.unit, file, expr, fp) { return None; }
                    (file, expr)
                } else {
                    let FnKey::Inst(def, _) = base.front_key else { return None };
                    let owner = def.skeleton();
                    let f = self.unit.prog.def(owner).file;
                    if self.unit.prog.files[f as usize].lazy.is_some() && self.memo.and_then(|m| m.ords(self.unit, owner, f)).is_none() { return None; }
                    reader.closure_at(self.unit, owner, expr, fp)?
                };
                Some(Ok(self.unit.predecode_in_slots_with(id, FnKey::Closure(file, expr, parent), None, &mut reader.name_buf)))
            })();
            let result = match slot {
                Some(Ok(s)) => WorkerDecode::Ok(s, 0..0, 0..0),
                Some(Err(detached)) => detached,
                None => WorkerDecode::DeferSerial,
            };
            results.push((i, result));
        }
        (results, reader.local_closure_ords, reader.touched)
    }

}

#[cfg(test)]
pub(super) fn test_worker_deferred(c: &mut Cache, u: &Unit, keys: &[&[u8]]) -> Vec<bool> {
    c.ensure_decode_tables(u);
    let jobs: Vec<_> = keys.iter().enumerate().map(|(i, &b)| (i, i as u32, KeyKind::of(b[0]).unwrap(), b)).collect();
    let mut results = Vec::with_capacity(jobs.len());
    DecodeView::new(u, c).decode(0, &jobs, |_, r| results.push(r));
    results.into_iter().map(|r| match r {
        WorkerDecode::Ok(..) | WorkerDecode::DropPlan(..) | WorkerDecode::Detached(..) => false, WorkerDecode::DeferSerial => true,
        WorkerDecode::Invalid => panic!("worker discarded a key with closure side effects"),
    }).collect()
}

impl IdentityEncoder for WorkerDecoder<'_> {
    fn type_writes(&mut self) -> (&mut Vec<TyTree>, &mut Vec<TyTree>) {
        (&mut self.tables.ty_written, &mut self.tables.ty_written_spare)
    }

    fn write_def(&mut self, u: &Unit, d: DefId, e: &mut E, crates: &mut Vec<u32>) -> Option<()> {
        if d.is_body_local() { return None; }
        let defs = self.view.link?;
        let c = u.prog.def(d).krate;
        let key = defs.mapped.as_ref().and_then(|m| m.key(d)).or_else(|| defs.def_keys.get(&d).copied())?;
        crates.push(c);
        e.u128(*defs.crate_ident.get(c as usize)?);
        e.u128(key);
        Some(())
    }
}

impl WorkerDecoder<'_> {
    /// Verify the canonical spelling against the pinned forward definition
    /// maps. A decoder accepting a spelling alone cannot establish this.
    pub(super) fn verified_domain(&mut self, key: &LinkKey, bytes: &[u8], hash: u128) -> Option<VerifiedDomain> {
        let LinkKey::Plain(key) = key else { return None };
        let defs = self.view.link?;
        let mut d = D { b: bytes, p: 0 };
        let mut plain = true;
        skip_fnkey(&mut d, 0, &mut |a| plain &= matches!(a, Atom::Def(..)))?;
        if !plain || d.p != bytes.len() { return None; }
        let mut encoded = std::mem::take(&mut self.tables.encoded);
        encoded.0.clear();
        let mut crates = Vec::new();
        let ok = self.enc_fnkey(self.view.unit, key, &mut encoded, &mut crates, 0).is_some() && encoded.0 == bytes;
        self.tables.encoded = encoded;
        if !ok || identity_hash(bytes) != hash { return None; }
        crates.sort_unstable();
        crates.dedup();
        let domains = StoreDomains { depth: &defs.depth, crate_closure: &defs.crate_closure };
        let dom = domains.store_crate(&crates)?;
        let data = &defs.data;
        // A later table's hit would also depend on every earlier miss.
        // Leave those and mapped-index fallbacks to the owner.
        let code = data.code_keys.get(&dom).and_then(|tables|
            tables.first()?.lookup(&data.stores, hash, |k| data.index.get(&k).copied()));
        Some(VerifiedDomain { dom, crates: crates.into_boxed_slice(), generation: defs.generation.clone(), code })
    }

    pub(super) fn plan_name(&self, plans: &[DropPlan]) -> std::sync::Arc<str> {
        crate::lower::drop_plan::wire_plan_name(self.view.unit, plans).into()
    }

    pub(super) fn link_key(&mut self, bytes: &[u8]) -> Option<LinkKey> {
        let kind = KeyKind::of(*bytes.first()?)?;
        self.defer = false;
        self.closed_body = None;
        self.slot_plans.clear();
        self.shim = matches!(kind, KeyKind::Shim | KeyKind::DropPlan);
        let mut d = D { b: bytes, p: 1 };
        let key = self.dec_independent_key(self.view.unit, kind, &mut d)?;
        if self.defer || self.closed_body.is_some() || d.p != bytes.len() { return None; }
        Some(if kind == KeyKind::DropPlan {
            LinkKey::Plans(std::mem::take(&mut self.slot_plans))
        } else {
            LinkKey::Plain(key)
        })
    }

    fn dependent_fp(&self, u: &Unit, file: u32, expr: u32, want: u64) -> bool {
        self.view.memo.and_then(|m| m.text_fp(u, file, expr)).or_else(|| {
            if u.prog.files[file as usize].lazy.is_some() { None } else { closure_text_fp(u, file, expr) }
        }) == Some(want)
    }


    /// The key of a dependent's parent the startup image does not name (`bytes`, a whole key),
    /// when it decodes on a worker without facts for the owner to replay; None: the owner's.
    fn dec_detached_parent(&mut self, u: &Unit, bytes: &[u8]) -> Option<FnKey> {
        let kind = KeyKind::of(*bytes.first()?)?;
        if !matches!(kind, KeyKind::Inst | KeyKind::Glue) { return None; }
        let (fps, coros) = (self.touched.fps.len(), self.touched.coros.len());
        self.defer = false;
        self.closed_body = None;
        self.shim = false;
        self.slot_fp_lo = fps;
        let mut d = D { b: bytes, p: 1 };
        let key = self.dec_independent_key(u, kind, &mut d);
        let clean = !self.defer && self.closed_body.is_none() && d.p == bytes.len()
            && self.touched.fps.len() == fps && self.touched.coros.len() == coros;
        self.touched.fps.truncate(fps);
        self.touched.coros.truncate(coros);
        self.defer = false;
        self.closed_body = None;
        key.filter(|_| clean)
    }

    /// The definition with crate identity `ci` and key `key` (dec_def's skeleton decode).
    fn dec_def_key(&mut self, ci: u128, key: u128) -> Option<DefId> {
        let krate = if self.crate_cache.1 != u32::MAX && self.crate_cache.0 == ci {
            self.crate_cache.1
        } else {
            let k = *self.view.crate_by_ident.get(&ci)?;
            self.crate_cache = (ci, k);
            k
        };
        if let Some(&def) = self.tables.def_cache.get(&(krate, key)) { return Some(def); }
        let mapped = self.view.mapped.and_then(|m| m.definition(krate, key));
        let def = match mapped {
            Some(def) => def,
            None if self.view.mapped.is_some_and(|m| !m.partial()) => return None,
            None => {
                let Some(map) = self.view.def_maps.get(&krate) else { self.defer = true; return None };
                *map.get(&key)?
            }
        };
        self.tables.def_cache.insert((krate, key), def);
        Some(def)
    }
}

impl IdentityDecoder for WorkerDecoder<'_> {
    fn front_memo(&self) -> Option<&FrontMemo> { self.view.memo }
    fn intern_drop_plan(&mut self, _: &Unit, plan: DropPlan) -> DropPlanId {
        let id = DropPlanId(self.slot_plans.len() as u32);
        self.slot_plans.push(plan);
        id
    }

    fn scratch(&mut self) -> (&mut TyRead, &mut Vec<Vec<TyId>>) { (&mut self.ty_read, &mut self.ty_read_spare) }
    fn ty_args_scratch(&mut self) -> &mut Vec<TyId> { &mut self.ty_args_scratch }

    fn fn_generic_count(&mut self, u: &Unit, def: DefId) -> Option<u32> {
        self.view.memo.and_then(|m| m.generics(u, def)).or_else(||
            *self.tables.fn_gen_cache.entry(def).or_insert_with(|| read_generic_count(u, def)))
    }

    fn note_coroutine(&mut self, _: &Unit, file: u32, expr: u32) {
        self.touched.coros.push((file, expr));
    }

    fn intern_ty(&mut self, u: &Unit, k: TyKind) -> TyId {
        let h = fx_hash(&k);
        let e = &mut self.tables.ty_cache[h as usize & (TY_CACHE - 1)];
        if e.1 != TyId(u32::MAX) && e.0 == k { return e.1; }
        let t = u.tcx.tys.intern(k);
        *e = (k, t);
        t
    }

    fn intern_ty_list(&mut self, u: &Unit, args: &[TyId]) -> crate::types::TyList {
        if args.is_empty() || args.len() > 4 { return u.tcx.tys.mk_list(args); }
        let mut key = [TyId(0); 4];
        key[..args.len()].copy_from_slice(args);
        let h = fx_hash(&(key, args.len()));
        let e = &mut self.tables.list_cache[h as usize & (LIST_CACHE - 1)];
        if e.1 as usize == args.len() && e.0 == key { return e.2; }
        let l = u.tcx.tys.mk_list(args);
        *e = (key, args.len() as u8, l);
        l
    }

    fn adt_generics(&mut self, u: &Unit, def: DefId) -> Option<u32> {
        let e = &mut self.tables.adt_cache[(def.0.wrapping_mul(0x9E37_79B1) >> 20) as usize & (ADT_CACHE - 1)];
        if e.0 == def { return Some(e.1); }
        // (only a found count is kept: an entry absent now may be added by another worker)
        let n = u.tcx.adts.get(&def).map(|adt| adt.n_generics as u32)?;
        *e = (def, n);
        Some(n)
    }

    fn erased_region_args(&self, n: usize) -> Option<crate::types::RegionArgsId> {
        self.view.erased_regions.get(n).copied()
    }

    fn dec_def(&mut self, u: &Unit, d: &mut D) -> Option<DefId> {
        let first = d.u128()?;
        if first == super::BODY_LOCAL_DEF_TAG {
            let ci = d.u128()?;
            let key = d.u128()?;
            let ord = d.u32()?;
            let owner = self.dec_def_key(ci, key)?;
            let def = super::body_local_def(owner, ord)?;
            if self.closed_body.is_none() && !u.prog.has_def(def) { self.closed_body = Some(def); }
            return Some(def);
        }
        let key = d.u128()?;
        self.dec_def_key(first, key)
    }

    fn dec_file(&mut self, _: &Unit, d: &mut D) -> Option<u32> {
        let ident = d.u128()?;
        if ident == 0 { return None; }
        self.view.file_ids.get(&ident).copied()
    }

    fn closure_fp_agrees(&mut self, u: &Unit, file: u32, expr: u32, fp: u64) -> bool {
        if self.view.closure_fps.is_none() || self.shim && u.prog.files[file as usize].lazy.is_some() {
            self.defer = true;
            return false;
        }
        let agrees = match self.decoded_text_fp(u, file, expr) {
            Some(have) => have == fp,
            None if self.view.closure_fps.and_then(|m| m.get(&(file, expr))).is_some_and(|known| known != fp) => false,
            None => {
                match self.touched.fps[self.slot_fp_lo..].iter().find(|&&(f, e, _)| (file, expr) == (f, e)) {
                    Some(&(_, _, known)) => known == fp,
                    None => { self.touched.fps.push((file, expr, fp)); true }
                }
            }
        };
        if !agrees { self.defer = true; }
        agrees
    }

    fn item_closures(&mut self, u: &Unit, item: DefId, file: u32) -> Option<std::sync::Arc<[u32]>> {
        if self.shim && u.prog.files[file as usize].lazy.is_some() {
            self.defer = true;
            return None;
        }
        if let Some(v) = self.view.memo.and_then(|m| m.ords(u, item, file)) { return Some(v); }
        let k = (item, file);
        let cached = self.view.closure_ords?.get(&k).or_else(|| self.local_closure_ords.get(&k));
        if u.prog.files[file as usize].lazy.is_some() && cached.is_none() {
            // closure_exprs_at and stable shim names can call Program::body_ranges.
            // Parsing here could change an earlier file-keyed closure's acceptance.
            self.defer = true;
            return None;
        }
        if let Some(ords) = cached { return Some(ords.clone()); }
        let at = crate::program::item_in_version(&u.prog, item, file)?;
        let ords = read_closure_ords(u, file, at);
        self.local_closure_ords.insert(k, ords.clone());
        Some(ords)
    }
}

/// A worker cache's hash of `v`.
fn fx_hash<T: std::hash::Hash>(v: &T) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = crate::fxhash::FxBuild::default().build_hasher();
    v.hash(&mut h);
    let x = h.finish();
    x ^ (x >> 29)
}

/// The store a startup image is mapped from, kept by the pc maps read from it.
struct KeepMapped(#[allow(dead_code)] std::sync::Arc<Store>);
// the store is only kept open (its mapping read-only, never written), not used
unsafe impl Send for KeepMapped {}
unsafe impl Sync for KeepMapped {}

/// How a slot of the image resolved: its slot (all identities resolved, or all but the statics
/// it names), or why it stays lazy.
enum Resolved { Ready(u32), NeedsStatics(u32), Lazy }

type ResolvedFields = Vec<(u32, RelocKind, u64)>;

/// A slot's input text and its range in the resolver's local fields. Each fill worker
/// owns its patch results as well as a disjoint range of the writable code mapping.
pub(super) struct ImagePatch<'a> {
    pub(super) off: usize,
    pub(super) text: &'a [u8],
    part: u32,
    pub(super) relocs: std::ops::Range<usize>,
    pub(super) ok: bool,
    pub(super) refs_meta: crate::jit::RefsMeta,
    pub(super) bypassed: std::ops::Range<usize>,
}

/// Whether image slot `si` can be placed (`crates`: every crate it names unchanged), marking the
/// keys and symbols it names in `need` / `need_sym` (also those of a slot found dead part way, as
/// the serial walk always did); with a live slot, whether its sum is the stored entry's exactly.
/// Read-only on the cache: the image workers run it in parts (`Linker::img_live_all`).
fn img_live_slot(cache: &Cache, im: &Img<'_>, si: usize, need: &mut [bool], need_sym: &mut [bool], crates: bool) -> (bool, bool) {
    let s = &im.slots[si];
    let in_range = s.code.0.checked_add(s.code.1).map_or(false, |e| e <= im.blob.len());
    if s.current_features.is_none() || !in_range || crates && !im.flat[s.crates.0..s.crates.1].iter().all(|&c| im.crate_ok.get(c as usize) == Some(&true)) {
        return (false, false);
    }
    // a build of the slot at a higher tier replaced its entry after this image was made (O3 over
    // the image's O2 code too, a verified O1 rebuild over its baseline): the slot is left lazy,
    // the first call links the entry (O2 code, marked: no build of it again). Prelinking the
    // image's lower-tier code would run it and build the entry's code again on every launch
    // (the image is made again past 2% of such slots: record_manifest).
    let status = cache.image_tier_status(s.entry, s.sum, s.tier);
    if status == ImageTierStatus::Stale {
        return (false, false);
    }
    let nk = need.len();
    let mut mark = |k: u32| (k as usize) < nk && { need[k as usize] = true; true };
    if !mark(s.key) || !im.flat[s.inl.0..s.inl.1].iter().all(|&k| mark(k)) {
        return (false, false);
    }
    for &k in &im.flat[s.kept.0..s.kept.1] {
        mark(k);
    }
    // (the callees its answers were read from: named on its record at the link)
    for pair in im.flat[s.direct.0..s.direct.1].chunks_exact(2) {
        mark(pair[0]);
    }
    for ri in (s.rel.0..s.rel.1).step_by(REL_SIZE) {
        match im.rel_at(ri) {
            Some((_, _, IMG_SLOT | IMG_THUNK | IMG_CALL | IMG_BODY, ix)) => {
                if !mark(ix) {
                    return (false, false);
                }
            }
            Some((_, _, IMG_SYM, ix)) => {
                if let Some(x) = need_sym.get_mut(ix as usize) {
                    *x = true;
                }
            }
            Some(_) => {}
            None => return (false, false),
        }
    }
    (true, crates && status == ImageTierStatus::CurrentExact)
}

pub(crate) fn image_workers() -> usize {
    crate::preload::jobs()
}

/// One part of img_place's relocation pass 1 (`img_resolve_part`): its slots' patches (relocation
/// ranges, bypassed ranges and refs offsets local to the part), and the branches left for pass 2:
/// (patch index, resolved index, branch pc), in slot and relocation order.
struct RelocPart<'a> {
    /// per slot (layout position in the part): what img_place's bookkeeping takes of it, worked
    /// out here (read-only): its pc map, its digest (gate keeping), its inlined and kept slots
    /// (spans of `pool`, part-local), its tier verdict and key kind
    books: Vec<SlotBooks>,
    pool: Vec<u32>,
    resolved: ResolvedFields,
    patches: Vec<ImagePatch<'a>>,
    guards: Vec<Vec<relax_backend::rir::Sym>>,
    makes: Vec<Vec<u64>>,
    refs_pool: Vec<u32>,
    bypassed: Vec<u32>,
    veneers: Vec<(usize, usize, u64)>,
}

/// What img_place's bookkeeping takes of a slot, made in pass 1 (img_resolve_part).
struct SlotBooks {
    pc: Option<crate::jit::PcMap>,
    digest: Option<std::sync::Arc<crate::gate::CodeDigest>>,
    inlined: (u32, u32),
    kept: (u32, u32),
    verdict: TierVerdict,
    kind: Option<KeyKind>,
}

/// A part whose refs no longer fit the batch's pool: its slots stay lazy (no patch is ok).
fn f0_overflow<'a>(patches: &mut Vec<ImagePatch<'a>>, part: Vec<ImagePatch<'a>>, b0: usize) {
    for mut p in part {
        p.ok = false;
        p.relocs = 0..0;
        p.bypassed = b0..b0;
        p.refs_meta = crate::jit::RefsMeta::EMPTY;
        patches.push(p);
    }
}

/// img_place's pass 1 over `layout` (read-only on the unit): each slot's relocations resolved
/// against the symbols resolved once (img_sym), as resolve_image_reloc resolves them, except a
/// branch out of direct reach, whose veneer pass 2 allocates on the owner. A slot stops at its
/// first relocation that does not resolve (as the serial linker), and its refs are dropped.
/// Also each slot's bookkeeping (SlotBooks): its pc map with `files` (a worker's own handle of
/// the image's file table: the maps of tens of thousands of slots share it without one refcount
/// for all workers), its digest when `keeping`, its inlined and kept slots, its tier verdict
/// (`cache`'s, read-only) and its key's kind.
fn img_resolve_part<'a>(u: &Unit, im: &Img<'a>, layout: &[(usize, u32, usize, usize, &'static [u8])], at: u64, live: bool, is_vt: &[bool],
    cache: &Cache, files: &std::sync::Arc<crate::jit::PcFiles>, keeping: bool) -> RelocPart<'a> {
    // parse_image checked these disjoint record ranges against the boot buffer.
    let fields = layout.iter().map(|e| {
        let (lo, hi) = im.slots[e.0].rel;
        (hi - lo) / REL_SIZE
    }).sum();
    let mut part = RelocPart { books: Vec::with_capacity(layout.len()), pool: Vec::new(), resolved: Vec::with_capacity(fields), patches: Vec::with_capacity(layout.len()),
        guards: vec![Vec::new(); if live { layout.len() } else { 0 }], makes: vec![Vec::new(); if is_vt.is_empty() { 0 } else { layout.len() }],
        refs_pool: Vec::new(), bypassed: Vec::new(), veneers: Vec::new() };
    let mut refs = crate::jit::RefList::default();
    let syms = &u.syms;
    for (k, &(si, id, off, n, _)) in layout.iter().enumerate() {
        let s = &im.slots[si];
        part.books.push(slot_books(im, s, id, cache, files, keeping, &mut part.pool));
        let lo = part.resolved.len();
        let bypassed_start = part.bypassed.len();
        let base = at + off as u64;
        let mut ok = true;
        for ri in (s.rel.0..s.rel.1).step_by(REL_SIZE) {
            let Some((r_at, kind, t, ix)) = im.rel_at(ri) else {
                ok = false;
                break;
            };
            let target = match t {
                IMG_SLOT | IMG_THUNK | IMG_CALL | IMG_BODY => im.slot_of(ix).map(|x| {
                    refs.slot(x, t == IMG_THUNK);
                    if t == IMG_BODY && !u.aux { part.bypassed.push(x); }
                    match t { IMG_SLOT => Reloc::Slot(x), IMG_CALL => Reloc::Call(x), IMG_BODY => Reloc::Body(x), _ => Reloc::Thunk(x) }
                }),
                IMG_SYM => im.fresh.get(&ri).copied().or_else(|| im.sym_sym.get(ix as usize).copied().flatten().flatten()).map(|s| {
                    if live && (s.off == crate::jit::PATCH_FLAG_OFF || s.off == crate::jit::COPY_VER_OFF) {
                        part.guards[k].push(s);
                    }
                    refs.sym_ref(s.id, syms);
                    if is_vt.get(ix as usize).copied().unwrap_or(false) && !im.fresh.contains_key(&ri) {
                        part.makes[k].push(syms.value(s));
                    }
                    Reloc::Sym(s)
                }),
                IMG_TLS_KEY => Some(Reloc::TlsKey),
                IMG_TLS_SLOW => Some(Reloc::TlsSlow),
                _ => Some(Reloc::Resume),
            };
            let Some(target) = target.filter(|_| (r_at as usize) < n) else { ok = false; break };
            // resolve_image_reloc, its veneer deferred
            if kind == RelocKind::Note {
                part.resolved.push((r_at, kind, 0));
                continue;
            }
            let value = u.env.reloc_value(target);
            if matches!(kind, RelocKind::X64Branch32 | RelocKind::A64Branch26) {
                let pc = base + r_at as u64 + if kind == RelocKind::X64Branch32 { 4 } else { 0 };
                if !relax_backend::rir::branch_reaches(kind, pc, value) {
                    part.veneers.push((k, part.resolved.len(), pc));
                }
            }
            part.resolved.push((r_at, kind, value));
        }
        let refs_meta = if ok { refs.append_to(&mut part.refs_pool) } else { None };
        if refs_meta.is_none() {
            ok = false;
            refs.clear();
            part.bypassed.truncate(bypassed_start);
        }
        // (a slot that failed in pass 1 still asks pass 2 for the veneers the serial linker made
        // before its failure: the same veneers, in the same order)
        part.patches.push(ImagePatch {
            off, text: &im.blob[s.code.0..s.code.0 + n], part: 0, relocs: lo..part.resolved.len(), ok,
            refs_meta: refs_meta.unwrap_or(crate::jit::RefsMeta::EMPTY), bypassed: bypassed_start..part.bypassed.len(),
        });
    }
    part
}

/// Slot `s`'s (`id`'s) bookkeeping for img_place (SlotBooks), its inlined and kept slots appended
/// to `pool`.
fn slot_books(im: &Img<'_>, s: &ImgSlot, id: u32, cache: &Cache, files: &std::sync::Arc<crate::jit::PcFiles>, keeping: bool, pool: &mut Vec<u32>) -> SlotBooks {
    let (pcs, tier, inl, kept, entry, key, gate) = (s.pc, s.tier, s.inl, s.kept, s.entry, s.key, s.gate);
    let pc = Some(crate::jit::PcMap::mapped(&im.mapped_tail[pcs.0..pcs.1], files.clone()));
    let digest = if keeping {
        crate::gate::decode(&im.bytes[gate.0..gate.1], id, &|i| im.flat[inl.0..inl.1].get(i as usize).and_then(|&k| im.slot_of(k)))
    } else { None };
    let mut append = |(lo, hi): (usize, usize)| {
        let start = pool.len() as u32;
        pool.extend(im.flat[lo..hi].iter().filter_map(|&k| im.slot_of(k)));
        (start, pool.len() as u32)
    };
    let inlined = append(inl);
    let kept = append(kept);
    let is_standin_o3 = tier == (TIER_O3 | super::TIER_PROVISIONAL);
    let verdict = if tier == TIER_O3 {
        TierVerdict::None
    } else if is_standin_o3 {
        // Provisional stand-in O3 keeps its call counter armed unless an earlier run
        // explicitly parked it, so hot calls still promote to full PGO O3.
        match cache.tier_verdict_key(entry) {
            TierVerdict::None => TierVerdict::Queued(0),
            v => v,
        }
    } else {
        cache.tier_verdict_key(entry)
    };
    let kind = im.keys.key(key as usize).unwrap().first().copied().and_then(KeyKind::of);
    SlotBooks { pc, digest, inlined, kept, verdict, kind }
}

/// `o3_bytes`: where img_place's hot (O3) pass ended (0 when it placed in image order): the
/// patches below it are in offset order, as are those at or past it.
fn fill_image_code(buf: &mut [u8], at: u64, patches: &mut [ImagePatch], resolved: &[ResolvedFields], o3_bytes: usize) {
    let workers = if buf.len() < 256 * 1024 { 1 } else { image_workers().min(patches.len()) };
    if workers <= 1 {
        for patch in patches { fill_image_patch(buf, 0, at, resolved, patch); }
        return;
    }
    let mut order = image_fill_order(patches, o3_bytes);
    let chunk = order.len().div_ceil(workers);
    let mut rest = buf;
    std::thread::scope(|scope| {
        let mut chunks = order.chunks_mut(chunk).peekable();
        while let Some(group) = chunks.next() {
            let start = group[0].off;
            let len = chunks.peek().map_or(rest.len(), |next| next[0].off - start);
            let (part, tail) = std::mem::take(&mut rest).split_at_mut(len);
            rest = tail;
            scope.spawn(move || {
                for patch in group { fill_image_patch(part, start, at, resolved, patch); }
            });
        }
    });
}

/// `fill_image_code` straight into the code block at `at` (`total` bytes): each worker writes
/// its own contiguous range through `os::mem::fill_code`, which also makes the instruction cache
/// see that range -- a block of tens of MB is flushed in parallel, not on one core.
pub(super) unsafe fn fill_image_code_at(at: u64, total: usize, patches: &mut [ImagePatch], resolved: &[ResolvedFields], o3_bytes: usize) {
    let workers = if total < 256 * 1024 { 1 } else { image_workers().min(patches.len()) };
    if workers <= 1 {
        crate::os::mem::fill_code(at, total, |buf| fill_image_code(buf, at, patches, resolved, o3_bytes));
        return;
    }
    let mut order = image_fill_order(patches, o3_bytes);
    let chunk = order.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let mut chunks = order.chunks_mut(chunk).peekable();
        let mut first = true;
        while let Some(group) = chunks.next() {
            // (the ranges partition [0, total): the first starts at 0, each ends where the next starts)
            let start = if std::mem::take(&mut first) { 0 } else { group[0].off };
            let end = chunks.peek().map_or(total, |next| next[0].off);
            scope.spawn(move || {
                if end == start {
                    // empty slots alone: nothing to write or flush
                    for patch in group { fill_image_patch(&mut [], start, at, resolved, patch); }
                } else {
                    crate::os::mem::fill_code(at + start as u64, end - start, |part| {
                        for patch in group { fill_image_patch(part, start, at, resolved, patch); }
                    });
                }
            });
        }
    });
}

/// Copies one slot's code into `buf` (which starts at block offset `start`) and patches its
/// relocations; a failed patch clears `ok`.
fn fill_image_patch(buf: &mut [u8], start: usize, at: u64, resolved: &[ResolvedFields], patch: &mut ImagePatch) {
    let off = patch.off - start;
    let code = &mut buf[off..off + patch.text.len()];
    code.copy_from_slice(patch.text);
    patch.ok = patch.ok && relax_backend::rir::patch_resolved(code, at + patch.off as u64, &resolved[patch.part as usize][patch.relocs.clone()]).is_ok();
}

/// The patches in block-offset order, for contiguous parallel chunks. Hot slots were placed
/// first. Empty slots sharing an offset must precede the nonempty one so a chunk boundary cannot
/// bisect that slot. img_place assigns offsets in image order within each pass, so splitting at
/// `o3_bytes` (stable) puts them in order; only an empty hot slot aligned past the hot pass's end
/// can break that: then sort.
fn image_fill_order<'p, 'a>(patches: &'p mut [ImagePatch<'a>], o3_bytes: usize) -> Vec<&'p mut ImagePatch<'a>> {
    let key = |p: &ImagePatch| (p.off, !p.text.is_empty());
    let mut order: Vec<&mut ImagePatch> = Vec::with_capacity(patches.len());
    let mut cold = Vec::with_capacity(patches.len());
    for p in patches.iter_mut() {
        if p.off < o3_bytes { order.push(p) } else { cold.push(p) }
    }
    order.append(&mut cold);
    if !order.is_sorted_by_key(|p| key(p)) {
        order.sort_unstable_by_key(|p| key(p));
    }
    order
}

/// Static symbols (`enc_sym` tag 3): initializing one may run code.
fn is_static_sym(b: &[u8]) -> bool {
    // a static (3) or a thread-local's place (11), made from its static's initial value
    matches!(b.first(), Some(&3) | Some(&11))
}

impl Linker {
    /// The image's files in this run, for the pc maps read in place (made on first use).
    fn img_files(&mut self, u: &mut Unit, im: &mut Img<'_>) -> std::sync::Arc<crate::jit::PcFiles> {
        if let Some(f) = &im.pc_files {
            return f.clone();
        }
        let files = (0..im.files.len()).map(|ix| self.cache().dec_file(u, &mut D { b: im.files[ix], p: 0 }).unwrap_or(u32::MAX)).collect();
        // the pc maps of installed slots hold it: unit-lifetime state in the slot arena
        let files: Vec<u32> = files;
        let f = crate::zone_alloc::slots_with(|| std::sync::Arc::new(crate::jit::PcFiles { files: files.into(), keep: Box::new(KeepMapped(im.store.clone())) }));
        im.pc_files = Some(f.clone());
        f
    }

    /// Resolves image symbol `ix` for relocation `ri` (memo; a promoted temporary's writable block
    /// -- tag 8 -- is made once per ordinal of `rw`, the blocks of the slot (or data object) being
    /// resolved, as link_entry does: never shared between slots).
    fn img_sym(&mut self, u: &mut Unit, im: &mut Img<'_>, ix: u32, ri: usize, rw: &mut Vec<relax_backend::rir::Sym>) -> Option<relax_backend::rir::Sym> {
        let ix = ix as usize;
        let &b = im.syms.get(ix)?;
        if b.first() != Some(&8) {
            if let Some(r) = im.sym_sym[ix] {
                return r;
            }
        }
        let t = if im.timed { crate::jit::wall_ns() } else { 0 };
        let (key, tag, off) = im.sym_direct_slot[ix];
        let r = if let Some(id) = im.slot_of(key) {
            let mut s = if tag == 7 {
                u.syms.intern(SymKind::Thunk(id), u.entry(id))
            } else {
                crate::jit::loop_counter_sym(u, id)
            };
            s.off = off;
            Some(s)
        } else {
            self.link_symbol(u, &mut D { b, p: 0 }, rw)
        };
        if im.timed {
            let e = &mut im.t_tag[(b.first().copied().unwrap_or(0) as usize).min(9)];
            e.0 += crate::jit::wall_ns() - t; e.1 += 1;
        }
        if b.first() == Some(&8) {
            if let Some(s) = r {
                im.fresh.insert(ri, s);
            }
        } else {
            im.sym_sym[ix] = Some(r);
        }
        if im.timed { im.t_syms += crate::jit::wall_ns() - t; }
        r
    }

    /// The panic sites (`enc_sym` tag 6) the placeable slots name, resolved as one batch
    /// (Unit::site_syms_batch: their lines and columns on workers) before the symbols that may
    /// name them; one that does not decode is left to img_sym (link_symbol), as before.
    fn img_sites(&mut self, u: &mut Unit, im: &mut Img<'_>, need_sym: &[bool]) {
        let t = if im.timed { crate::jit::wall_ns() } else { 0 };
        let mut items = Vec::new();
        let mut known = Vec::new();
        let mut known_ix = Vec::new();
        for ix in 0..im.syms.len() {
            if !need_sym[ix] || im.sym_sym[ix].is_some() { continue; }
            let b = im.syms[ix];
            let Some(tag @ (6 | BODY_SITE)) = b.first().copied() else { continue };
            let mut d = D { b, p: 1 };
            let Some((file, pos)) = self.cache().dec_site(u, tag, &mut d) else { continue };
            let Some(msg) = d.str() else { continue };
            let Some(off) = d.u64() else { continue };
            if let Some((line, col)) = self.cache().front_memo.as_ref().and_then(|m| m.site(u, ix as u32, file)) {
                known.push((file, pos, msg, line, col));
                known_ix.push((ix, off as i64));
            } else {
                items.push((ix, file, pos, msg, off as i64));
            }
        }
        if !known.is_empty() {
            for ((ix, off), s) in known_ix.into_iter().zip(u.site_syms_known(&known)) {
                im.sym_sym[ix] = Some(Some(relax_backend::rir::Sym { id: s.id, off }));
            }
        }
        let mut resolved = known.len();
        if items.len() >= 64 {
            let batch: Vec<_> = items.iter().map(|&(_, file, pos, msg, _)| (file, pos, msg)).collect();
            for (&(ix, _, _, _, off), s) in items.iter().zip(u.site_syms_batch(&batch)) {
                im.sym_sym[ix] = Some(Some(relax_backend::rir::Sym { id: s.id, off }));
            }
            resolved += items.len();
        }
        if im.timed && resolved != 0 {
            let e = &mut im.t_tag[6];
            e.0 += crate::jit::wall_ns() - t; e.1 += resolved as u32;
        }
    }

    /// The provided crates' symbols (`enc_sym` tag 9) the placeable slots name, resolved as one
    /// batch: their values on workers (read-only: link_symbol's provided_value, a `drop:` path
    /// through one map of the provided types' paths), interned under one hold of the symbol map
    /// (Syms::intern_provided_batch). One that does not decode or resolve is left to img_sym
    /// (link_symbol), as before.
    fn img_provided_syms(&mut self, u: &Unit, im: &mut Img<'_>, need_sym: &[bool]) {
        let t = if im.timed { crate::jit::wall_ns() } else { 0 };
        let items: Vec<usize> = (0..im.syms.len()).filter(|&ix| need_sym[ix] && im.sym_sym[ix].is_none() && im.syms[ix].first() == Some(&9)).collect();
        if items.len() < 64 { return; }
        let decode = |ix: usize| -> Option<(&str, i64)> {
            let mut d = D { b: im.syms[ix], p: 1 };
            let name = d.str()?;
            Some((name, d.u64()? as i64))
        };
        let resolve = |part: &[usize]| part.iter().filter_map(|&ix| {
            let (name, off) = decode(ix)?;
            Some((ix, name, super::provided_value(u, name)?, off))
        }).collect::<Vec<_>>();
        let workers = image_workers();
        let resolved: Vec<(usize, &str, u64, i64)> = if workers > 1 {
            let per = items.len().div_ceil(workers);
            let me = SyncRef(u);
            std::thread::scope(|scope| {
                let resolve = &resolve;
                let handles: Vec<_> = items.chunks(per).map(|part| scope.spawn(move || { let _me = me; resolve(part) })).collect();
                handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
            })
        } else {
            resolve(&items)
        };
        let pairs: Vec<(&str, u64)> = resolved.iter().map(|&(_, name, v, _)| (name, v)).collect();
        let syms = u.syms.intern_provided_batch(&pairs);
        for (&(ix, _, _, off), s) in resolved.iter().zip(syms) {
            im.sym_sym[ix] = Some(Some(relax_backend::rir::Sym { id: s.id, off }));
        }
        if im.timed {
            let e = &mut im.t_tag[9];
            e.0 += crate::jit::wall_ns() - t; e.1 += resolved.len() as u32;
        }
    }

    /// Places the image's data objects that the placeable slots' symbols reach as one block of
    /// data memory: their bytes copied in, their pointer words linked (to each other, and to
    /// symbols resolved once: img_sym; a static's initializer may run here, as link_data's
    /// would), registered in one go, and remembered as linked (`data_addr`: a later link of the
    /// same entry takes them). An object one of whose words does not resolve stays out, with the
    /// objects that point to it: their symbols link through link_data as before.
    fn place_data(&mut self, u: &mut Unit, im: &mut Img<'_>, need_sym: &[bool]) {
        let n = im.data.len();
        if n == 0 {
            return;
        }
        let pd_t0 = im.timed.then(std::time::Instant::now);
        let mut reach = vec![false; n];
        let mut stack = Vec::new();
        let roots = im.sym_obj.iter().enumerate().filter(|&(_, &o)| o != NO_SLOT).map(|(s, &o)| (s, o)).chain(im.static_obj.iter().map(|&(s, o)| (s as usize, o)));
        for (s, o) in roots {
            if need_sym.get(s) == Some(&true) && !reach[o as usize] {
                reach[o as usize] = true;
                stack.push(o as usize);
            }
        }
        // (a static an object points to: the object(s) of its initial value too; a section bound
        // symbol can map to all member statics of its section)
        let mut static_by_sym = im.static_obj.clone();
        static_by_sym.sort_unstable_by_key(|&(s, _)| s);
        while let Some(o) = stack.pop() {
            if !im.data[o].ok {
                continue;
            }
            for ri in (im.data[o].rel.0..im.data[o].rel.1).step_by(DREL_SIZE) {
                let (_, t, x, _) = im.drel_at(ri);
                if t == DATA_OBJ {
                    if (x as usize) < n && !reach[x as usize] {
                        reach[x as usize] = true;
                        stack.push(x as usize);
                    }
                } else {
                    let start = static_by_sym.partition_point(|&(s, _)| s < x);
                    for &(_, obj) in static_by_sym[start..].iter().take_while(|&&(s, _)| s == x) {
                        if (obj as usize) < n && !reach[obj as usize] {
                            reach[obj as usize] = true;
                            stack.push(obj as usize);
                        }
                    }
                }
            }
        }
        // addresses: an object linked already this run keeps its own; the rest in one block
        let mut addr = vec![0u64; n];
        let mut layout = Vec::new();
        let (mut total, mut max_align) = (0u64, 1u64);
        for o in 0..n {
            if !reach[o] || !im.data[o].ok {
                continue;
            }
            if let Some(&a) = self.cache().data_addr.get(&im.data[o].key) {
                addr[o] = a;
                continue;
            }
            let al = im.data[o].align.max(1);
            // (checked: a layout that overflows places nothing; parse_image bounded the alignment)
            let Some(off) = total.checked_add(al - 1).map(|t| t / al * al) else { return };
            layout.push((o, off));
            // one byte more than the object (Unit::data): no object ends where the next begins
            let Some(t) = off.checked_add(im.data[o].bytes.len() as u64 + 1) else { return };
            total = t;
            max_align = max_align.max(al);
        }
        if layout.is_empty() {
            return;
        }
        let pd_reach = pd_t0.map(|t| t.elapsed());
        let base = u.data_block(total, max_align);
        for &(o, off) in &layout {
            addr[o] = base + off;
        }
        // the bytes, on the image workers for a large image: each object its own range of the block
        let copy = |part: &[(usize, u64)]| for &(o, off) in part {
            let b = im.data[o].bytes;
            unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), (base + off) as *mut u8, b.len()) };
        };
        let workers = if layout.len() >= 512 { image_workers() } else { 1 };
        if workers <= 1 {
            copy(&layout);
        } else {
            let per = layout.len().div_ceil(workers);
            std::thread::scope(|scope| {
                let copy = &copy;
                for part in layout.chunks(per) { scope.spawn(move || copy(part)); }
            });
        }
        let pd_copy = pd_t0.map(|t| t.elapsed());
        // Defer static initializers while `place_data` resolves pointer words so they run
        // right after `data_addr` is populated and hit `const_value_preplaced`, and expose the
        // in-flight layout addresses so non-section statics skip `tcx.const_ty` / `layout_of`.
        struct DeferSectionInits(*mut Unit, *mut Cache, bool);
        impl Drop for DeferSectionInits {
            fn drop(&mut self) {
                unsafe {
                    (*self.0).defer_section_inits = self.2;
                    (*self.1).preplacing_data.clear();
                }
            }
        }
        {
            let c = self.cache();
            c.preplacing_data.clear();
            c.preplacing_data.reserve(im.static_obj.len());
            for &(_, obj) in &im.static_obj {
                let o = obj as usize;
                if o < n && im.data[o].ok && addr[o] != 0 {
                    c.preplacing_data.insert(im.data[o].key, (addr[o], im.data[o].bytes.len() as u64, im.data[o].align.max(1)));
                }
            }
        }
        let prev_defer = u.defer_section_inits;
        u.defer_section_inits = true;
        let defer_guard = DeferSectionInits(u as *mut Unit, self.cache() as *mut Cache, prev_defer);
        // pointer words: other objects by address now, symbols resolved
        let mut ok = vec![false; n];
        let mut word_spans = Vec::with_capacity(layout.len());
        let mut words = Vec::with_capacity(layout.iter().map(|&(o, _)| (im.data[o].rel.1 - im.data[o].rel.0) / DREL_SIZE).sum());
        let mut rw = Vec::new();
        for &(o, _) in &layout {
            let start = words.len();
            let mut good = true;
            rw.clear();
            for ri in (im.data[o].rel.0..im.data[o].rel.1).step_by(DREL_SIZE) {
                let (off, t, x, add) = im.drel_at(ri);
                if !drel_in_object(off as usize, im.data[o].bytes.len()) {
                    good = false;
                    break;
                }
                if t == DATA_OBJ {
                    if (x as usize) >= n || addr[x as usize] == 0 {
                        good = false;
                        break;
                    }
                    words.push((off, t, x, add as i64, None));
                } else {
                    match self.img_sym(u, im, x, ri, &mut rw) {
                        Some(s) => words.push((off, t, x, 0, Some(s))),
                        None => {
                            good = false;
                            break;
                        }
                    }
                }
            }
            ok[o] = good;
            word_spans.push(start..words.len());
        }
        let pd_words = pd_t0.map(|t| t.elapsed());
        // (objects linked earlier this run are as good as placed)
        let mut in_block = vec![false; n];
        for &(o, _) in &layout {
            in_block[o] = true;
        }
        for o in 0..n {
            if reach[o] && im.data[o].ok && addr[o] != 0 && !in_block[o] {
                ok[o] = true;
            }
        }
        // an object pointing to one that stays out stays out
        loop {
            let mut changed = false;
            for (k, &(o, _)) in layout.iter().enumerate() {
                if ok[o] && words[word_spans[k].clone()].iter().any(|w| w.1 == DATA_OBJ && !ok[w.2 as usize]) {
                    ok[o] = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // registered together; a pointer word to another object of the block names its symbol
        let pd_filter = pd_t0.map(|t| t.elapsed());
        let placed: Vec<usize> = (0..layout.len()).filter(|&k| ok[layout[k].0]).collect();
        let mut batch_of = vec![u32::MAX; n];
        for (i, &k) in placed.iter().enumerate() {
            batch_of[layout[k].0] = i as u32;
        }
        let obj = |&k: &usize| {
            let o = layout[k].0;
            let d = &im.data[o];
            (addr[o], d.bytes.len() as u64, d.align.max(1), d.name.map(|b| crate::zone_alloc::kept_with(|| String::from_utf8_lossy(b).into_owned())))
        };
        let objs: Vec<(u64, u64, u64, Option<String>)> = if placed.len() >= 512 && image_workers() > 1 {
            let per = placed.len().div_ceil(image_workers());
            std::thread::scope(|scope| {
                let obj = &obj;
                let handles: Vec<_> = placed.chunks(per).map(|part| scope.spawn(move || part.iter().map(obj).collect::<Vec<_>>())).collect();
                handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
            })
        } else {
            placed.iter().map(obj).collect()
        };
        let outside: FxHashMap<usize, relax_backend::rir::Sym> = placed.iter().flat_map(|&k| words[word_spans[k].clone()].iter()).filter(|w| w.1 == DATA_OBJ && batch_of[w.2 as usize] == u32::MAX)
            .filter_map(|w| Some((w.2 as usize, u.syms.data_at(addr[w.2 as usize])?))).collect();
        let pd_objs = pd_t0.map(|t| t.elapsed());
        let syms = u.syms.add_data_batch_par(objs, |i, syms| {
            let k = placed[i];
            let o = layout[k].0;
            words[word_spans[k].clone()].iter().filter_map(|&(off, t, x, add, s)| {
                let s = if t == DATA_OBJ {
                    let b = batch_of[x as usize];
                    let base = if b != u32::MAX { syms[b as usize] } else { *outside.get(&(x as usize))? };
                    relax_backend::rir::Sym { id: base.id, off: add }
                } else {
                    s?
                };
                let v = u.syms.addr(s);
                unsafe { ((addr[o] + off as u64) as *mut u64).write_unaligned(v) };
                Some((off, s))
            }).collect()
        });
        let pd_batch = pd_t0.map(|t| t.elapsed());
        let c = self.cache();
        c.data_addr.reserve(placed.len());
        for &k in &placed {
            let o = layout[k].0;
            c.data_addr.insert(im.data[o].key, addr[o]);
        }
        let pd_addr = pd_t0.map(|t| t.elapsed());
        drop(defer_guard);
        crate::sections::drain_pending_inits(u);
        let pd_drain = pd_t0.map(|t| t.elapsed());
        // the symbols that name them
        for s in 0..im.sym_obj.len() {
            let o = im.sym_obj[s];
            if o == NO_SLOT || !ok[o as usize] || im.sym_sym[s].is_some() {
                continue;
            }
            let b = im.syms[s];
            let off = b.get(17..25).map_or(0, |x| u64::from_le_bytes(x.try_into().unwrap())) as i64;
            let sym = match batch_of[o as usize] {
                u32::MAX => u.syms.data_at(addr[o as usize]),
                i => Some(syms[i as usize]),
            };
            if let Some(sym) = sym {
                im.sym_sym[s] = Some(Some(relax_backend::rir::Sym { id: sym.id, off }));
            }
        }
        if let Some(t0) = pd_t0 {
            let ms = |d: std::time::Duration| d.as_secs_f64() * 1e3;
            let r = pd_reach.unwrap();
            let cp = pd_copy.unwrap();
            let w = pd_words.unwrap();
            let fl = pd_filter.unwrap();
            let ob = pd_objs.unwrap();
            let ba = pd_batch.unwrap();
            let ad = pd_addr.unwrap();
            let dr = pd_drain.unwrap();
            let tot = t0.elapsed();
            eprintln!("boot-trace: place_data ({} placed of {} data objs): reach {:.1}, copy {:.1}, words {:.1}, filter {:.1}, objs {:.1}, batch {:.1}, data_addr {:.1}, drain_inits {:.1}, syms {:.1} ms",
                placed.len(), n, ms(r), ms(cp - r), ms(w - cp), ms(fl - w), ms(ob - fl), ms(ba - ob), ms(ad - ba), ms(dr - ad), ms(tot - dr));
        }
        self.cache().stats.prelink_data += placed.len() as u64;
    }

    /// Whether image slot `si` can be placed (its crates unchanged, its code entry indexed):
    /// the keys it names are then marked in `need`.
    /// `crates`: also that every crate the slot names is unchanged (else its key is checked:
    /// `prelink`'s candidates).
    fn img_live(&mut self, im: &Img<'_>, si: usize, need: &mut [bool], need_sym: &mut [bool], crates: bool, sum_ok: &mut [bool]) -> bool {
        let (live, ok) = img_live_slot(self.cache(), im, si, need, need_sym, crates);
        if live {
            sum_ok[si] = ok;
        }
        live
    }

    /// `img_live` over every slot of the image (`crates`: all of them checked): the slots'
    /// verdicts, `need` / `need_sym` / `sum_ok` marked as the serial walk marks them. A large
    /// image is checked in parts on the image workers (read-only), each with its own marks,
    /// OR-merged after (a mark is only ever set: the union is the serial walk's).
    fn img_live_all(&mut self, im: &Img<'_>, need: &mut [bool], need_sym: &mut [bool], sum_ok: &mut [bool]) -> Vec<bool> {
        let n = im.slots.len();
        let workers = if n >= 4096 { image_workers() } else { 1 };
        if workers <= 1 {
            return (0..n).map(|si| self.img_live(im, si, need, need_sym, true, sum_ok)).collect();
        }
        let per = n.div_ceil(workers);
        let cache = SyncRef(&*self.cache());
        let (nk, ns) = (need.len(), need_sym.len());
        let parts: Vec<(Vec<(bool, bool)>, Vec<bool>, Vec<bool>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..n).step_by(per).map(|lo| scope.spawn(move || {
                let _thread = crate::zone_alloc::compiler_thread();
                let cache = cache;
                let (mut need, mut need_sym) = (vec![false; nk], vec![false; ns]);
                let verdicts = (lo..(lo + per).min(n)).map(|si| img_live_slot(cache.0, im, si, &mut need, &mut need_sym, true)).collect();
                (verdicts, need, need_sym)
            })).collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut live = Vec::with_capacity(n);
        for (verdicts, part_need, part_sym) in parts {
            for (&(l, ok), x) in verdicts.iter().zip(sum_ok[live.len()..].iter_mut()) {
                if l { *x = ok; }
            }
            live.extend(verdicts.iter().map(|&(l, _)| l));
            for (x, &p) in need.iter_mut().zip(&part_need) { *x |= p; }
            for (x, &p) in need_sym.iter_mut().zip(&part_sym) { *x |= p; }
        }
        live
    }

    /// Resolves the symbols of image slot `si` (its keys have slots by now); `statics`: also the
    /// statics it names (their initializers may run code).
    fn img_resolve(&mut self, u: &mut Unit, im: &mut Img<'_>, si: usize, statics: bool) -> Resolved {
        let (key, inl, rel) = {
            let s = &im.slots[si];
            (s.key, s.inl, s.rel)
        };
        let Some(id) = im.slot_of(key) else {
            im.failed += 1;
            return Resolved::Lazy;
        };
        if u.fns[id as usize].is_compiled() {
            im.had_code += 1;
            return Resolved::Lazy;
        }
        if im.flat[inl.0..inl.1].iter().any(|&k| im.slot_of(k).is_none()) {
            im.failed += 1;
            return Resolved::Lazy;
        }
        let mut needs = false;
        let mut rw = Vec::new();
        for ri in (rel.0..rel.1).step_by(REL_SIZE) {
            let Some((_, _, t, ix)) = im.rel_at(ri) else {
                im.failed += 1;
                return Resolved::Lazy;
            };
            let ok = match t {
                IMG_SLOT | IMG_THUNK | IMG_CALL | IMG_BODY => im.slot_of(ix).is_some(),
                IMG_SYM if !statics && im.syms.get(ix as usize).map_or(false, |b| is_static_sym(b)) => {
                    needs = true;
                    true
                }
                IMG_SYM => self.img_sym(u, im, ix, ri, &mut rw).is_some(),
                IMG_TLS_KEY..=IMG_RESUME => true,
                _ => false,
            };
            if !ok {
                im.failed += 1;
                return Resolved::Lazy;
            }
        }
        self.cache().remember_image_key(im, key, id);
        if needs { Resolved::NeedsStatics(id) } else { Resolved::Ready(id) }
    }

    /// Places the code of resolved slots `keep` (that still have no code) in one block of code
    /// memory, each 16-byte aligned (O3 code on a fetch line: jit::hot_align; its unwind trailer
    /// stays in the image's mapped tail), links it there in one pass and writes the block with one write.
    fn img_place(&mut self, u: &mut Unit, im: &mut Img<'_>, keep: Vec<(usize, u32)>, sum_ok: &[bool]) -> PrelinkBatch {
        let t0 = crate::jit::wall_ns();
        let mut batch = PrelinkBatch { sandbox_free: true, ..PrelinkBatch::default() };
        let mut layout = Vec::with_capacity(keep.len());
        let mut total = 0usize;
        for (si, id) in keep {
            if u.fns[id as usize].is_compiled() || !im.seen.insert(id) {
                im.had_code += 1;
                continue;
            }
            let s = &im.slots[si];
            let n = s.code.1;
            let trailer = &im.mapped_tail[s.trailer.0..s.trailer.1];
            // The image stores the text and its trailer apart. Both frames must fit
            // its trailer region before this native O3 entry can be published.
            if s.tier & !super::TIER_PROVISIONAL == TIER_O3 && relax_backend::rir::split_unwind_region(trailer, n as u32).is_none() {
                im.failed += 1;
                continue;
            }
            layout.push((si, id, 0, n, trailer));
        }
        // the hot code together (GAPX6: x64 front-end stalls): the O3 slots first, in image order
        // (the order they first ran in), then the rest. The slots stay in image order in `batch`
        // (install order feeds the next manifest's start order). RELAX_OPT=-hotimage: image order.
        let hot_first = !relax_backend::stats::opt_env_off("-hotimage");
        let mut o3_bytes = 0;
        for pass in [true, false] {
            for e in layout.iter_mut() {
                let is_o3_tier = im.slots[e.0].tier & !super::TIER_PROVISIONAL == super::TIER_O3;
                if (hot_first && is_o3_tier != pass) || (!hot_first && !pass) {
                    continue;
                }
                // O3 code starts on a fetch line (jit::hot_align), the rest 16-aligned
                let a = if is_o3_tier { crate::jit::hot_align() as usize } else { 16 };
                e.2 = (total + a - 1) & !(a - 1);
                total = e.2 + e.3;
            }
            if pass && hot_first {
                o3_bytes = total;
            }
        }
        if total == 0 {
            return batch;
        }
        let at = u.code_block(total as u64);
        let t_layout = crate::jit::wall_ns();
        let live = u.prog.session.options.live;
        // the image's symbols that are vtables: a slot naming one makes trait objects with it
        // (Unit::vtable_makers, what an impl's removal checks)
        let vt_starts = u.syms.vtable_starts();
        let is_vt: Vec<bool> = if vt_starts.is_empty() { Vec::new() } else {
            im.sym_sym.iter().map(|s| s.flatten().is_some_and(|s| s.off == 0 && matches!(u.syms.kind_ref(s.id), Some(SymKind::Data(_))) && vt_starts.contains(&u.syms.value(s)))).collect()
        };
        // Pass 1 (on workers for a large image, read-only): every slot's relocations resolved,
        // what its code references, its guards and vtable uses; a branch out of direct reach is
        // left for pass 2. Pass 2 (the owner, in layout order, as the serial linker): those
        // branches' veneers, allocated in the order the serial linker allocates them.
        // (the bookkeeping's pc maps share the image's file table: each worker its own handle of it)
        let files = self.img_files(u, im);
        let keeping = crate::gate::keeping();
        let parts = {
            let (imr, lay, isv) = (&*im, &layout[..], &is_vt[..]);
            let me = SyncRef(&*u);
            let cache = SyncRef(&*self.cache());
            let n = layout.len();
            let workers = if n >= 4096 { image_workers() } else { 1 };
            let resolve = |lo: usize, hi: usize, files: &std::sync::Arc<crate::jit::PcFiles>| {
                let (me, cache) = (me, cache);
                img_resolve_part(me.0, imr, &lay[lo..hi], at, live, isv, cache.0, files, keeping)
            };
            if workers > 1 {
                let per = n.div_ceil(workers);
                std::thread::scope(|scope| {
                    let (resolve, files) = (&resolve, &files);
                    let handles: Vec<_> = (0..n).step_by(per).map(|lo| scope.spawn(move || {
                        let _thread = crate::zone_alloc::compiler_thread();
                        // (unit-lifetime state in the slot arena, as img_files's)
                        let mine = crate::zone_alloc::slots_with(|| std::sync::Arc::new(crate::jit::PcFiles { files: files.files.clone(), keep: Box::new(KeepMapped(imr.store.clone())) }));
                        resolve(lo, (lo + per).min(n), &mine)
                    })).collect();
                    handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
                })
            } else {
                vec![resolve(0, n, &files)]
            }
        };
        let mut patches = Vec::with_capacity(layout.len());
        // Keep the worker allocations through fill. The owner only fixes far
        // branches and records each patch's part, avoiding a full relocation copy.
        let mut resolved = Vec::with_capacity(parts.len());
        let mut guards: Vec<Vec<relax_backend::rir::Sym>> = Vec::with_capacity(if live { layout.len() } else { 0 });
        let mut makes: Vec<Vec<u64>> = Vec::with_capacity(if is_vt.is_empty() { 0 } else { layout.len() });
        let mut bypassed = Vec::new();
        let mut books: Vec<SlotBooks> = Vec::with_capacity(layout.len());
        let mut pool: Vec<u32> = Vec::with_capacity(parts.iter().map(|p| p.pool.len()).sum());
        batch.refs_pool.reserve(parts.iter().map(|p| p.refs_pool.len()).sum());
        let mut resolve_far = u.far_branch_resolver();
        for mut part in parts {
            // (indexed by layout position, as the guards: the spans moved to `pool`'s offsets)
            let p0 = pool.len() as u32;
            pool.append(&mut part.pool);
            books.extend(part.books.drain(..).map(|mut b| {
                b.inlined = (b.inlined.0 + p0, b.inlined.1 + p0);
                b.kept = (b.kept.0 + p0, b.kept.1 + p0);
                b
            }));
            // pass 2: this part's branches out of reach, in its slots' order
            let mut failed_at = usize::MAX;
            for &(k, ri, pc) in &part.veneers {
                if k == failed_at { continue; }
                let (_, kind, target) = part.resolved[ri];
                match resolve_far(kind, target, pc) {
                    Some(v) => part.resolved[ri].2 = v,
                    None => { part.patches[k].ok = false; failed_at = k; }
                }
            }
            let b0 = bypassed.len();
            // (indexed by layout position: every part's, whatever becomes of its slots)
            guards.append(&mut part.guards);
            makes.append(&mut part.makes);
            let Ok(f0) = u32::try_from(batch.refs_pool.len()) else {
                f0_overflow(&mut patches, part.patches, b0);
                continue;
            };
            // At most one part per slot, and the slot count on wire is u32.
            let index = resolved.len() as u32;
            resolved.push(part.resolved);
            bypassed.append(&mut part.bypassed);
            batch.refs_pool.append(&mut part.refs_pool);
            for mut p in part.patches {
                p.part = index;
                p.bypassed = p.bypassed.start + b0..p.bypassed.end + b0;
                if p.refs_meta.len != 0 { p.refs_meta.off += f0; }
                patches.push(p);
            }
        }
        drop(resolve_far);
        let t_resolved = crate::jit::wall_ns();
        unsafe {
            fill_image_code_at(at, total, &mut patches, &resolved, o3_bytes);
        }
        drop(resolved);
        let t_filled = crate::jit::wall_ns();
        let record_crates = im.rekeyed > 0 || (im.changed + im.failed) * 20 > im.slots.len() as u64;
        let crate_idx: Vec<Option<u32>> = if record_crates {
            let c = self.cache();
            im.crate_ident.iter().map(|id| c.crate_by_ident.get(id).copied()).collect()
        } else {
            Vec::new()
        };
        {
            let c = self.cache();
            c.slot_links.flags.reserve(layout.len());
            c.linked_key.reserve(layout.len());
        }
        batch.slots.reserve(layout.len());
        // (every slot of the block is set below: one growth of the bits, not one per slot)
        if let Some(max_id) = layout.iter().map(|e| e.1).max() {
            let c = self.cache();
            let words = max_id as usize / 64 + 1;
            if c.prelinked_bits.len() < words { c.prelinked_bits.resize(words, 0); }
        }
        let (mut nounwind, mut nocapture) = (Vec::new(), Vec::new());
        let mut refs_end = 0;
        for (k, (((si, id, off, n, trailer), patch), book)) in layout.into_iter().zip(patches).zip(books).enumerate() {
            if !patch.ok {
                // its bytes stay in the block, unreachable: no table word points there
                im.failed += 1;
                continue;
            }
            let s = &im.slots[si];
            let (tier, entry) = (s.tier, s.entry);
            let SlotBooks { pc, digest, inlined: inl, kept, verdict, kind } = book;
            let pc = pc.expect("pass 1 maps every slot's pcs");
            let append_keys = |(lo, hi): (u32, u32), to: &mut Vec<u32>| -> Option<(u32, u32)> {
                let start = u32::try_from(to.len()).ok()?;
                to.extend_from_slice(&pool[lo as usize..hi as usize]);
                if let Ok(end) = u32::try_from(to.len()) { Some((start, end)) }
                else { to.truncate(start as usize); None }
            };
            let Some(inlined) = append_keys(inl, &mut batch.inlined_pool) else { im.failed += 1; continue };
            let Some(kept) = append_keys(kept, &mut batch.kept_pool) else {
                batch.inlined_pool.truncate(inlined.0 as usize);
                im.failed += 1;
                continue;
            };
            // Compact out refs of any slots rejected after relocation (including during fill).
            let mut refs_meta = patch.refs_meta;
            if refs_meta.len != 0 {
                let start = refs_meta.off as usize;
                if refs_end != start {
                    batch.refs_pool.copy_within(start..start + refs_meta.len as usize, refs_end);
                }
                refs_meta.off = refs_end as u32;
                refs_end += refs_meta.len as usize;
            }
            if !u.aux {
                let copied = &batch.inlined_pool[inlined.0 as usize..inlined.1 as usize];
                crate::harness::reach::note(id, copied.iter().chain(&bypassed[patch.bypassed]).copied());
            }
            // the answers its code stands on, as its build left them: a live edit of one of those
            // callees (or of a file the rest are in) builds this code again (reload hosts_of)
            if s.direct.0 != s.direct.1 || s.summary_files.0 != s.summary_files.1 {
                nounwind.clear();
                nocapture.clear();
                for pair in im.flat[s.direct.0..s.direct.1].chunks_exact(2) {
                    let Some(x) = im.slot_of(pair[0]) else { continue };
                    if pair[1] as u8 & super::CERT_NOUNWIND != 0 { nounwind.push(x); }
                    if pair[1] as u8 & super::CERT_NOCAPTURE != 0 { nocapture.push(x); }
                }
                u.restore_linked_summary_deps(id, &nounwind, &nocapture, &im.summary_files[s.summary_files.0..s.summary_files.1]);
            }
            for &a in makes.get(k).map_or(&[][..], |v| v.as_slice()) {
                u.note_vtable_maker(a, id);
            }
            let is_standin_o3 = tier == (TIER_O3 | super::TIER_PROVISIONAL);
            let c = self.cache();
            c.slot_links.set(id, SlotLinks::LINKED);
            set_bit(&mut c.prelinked_bits, id);
            if is_standin_o3 {
                c.note_standin_o3(id);
                crate::jit::o3_baseline::note_linked(&u.fns[id as usize]);
                u.restore_twin_inputs(id, &batch.inlined_pool[inlined.0 as usize..inlined.1 as usize]);
            }
            // the entry it was linked from only while that entry is still the image's payload: a
            // replaced one (its crates as the image has them, the code here theirs) is not this
            // code -- image_entry must not take it as valid for the next image on this link, nor
            // linked_readers judge this code by its certificate
            if sum_ok[si] {
                c.linked_key.insert(id, entry);
                if record_crates && !c.slot_crates.contains_key(&id) {
                    let crates = im.flat[s.crates.0..s.crates.1].iter()
                        .map(|&ci| crate_idx.get(ci as usize).copied().flatten())
                        .collect::<Option<Vec<u32>>>();
                    if let Some(crates) = crates {
                        c.linked_crates.insert(id, crates);
                    }
                }
            }
            let provisional = (!is_standin_o3 && tier & super::TIER_PROVISIONAL != 0).then(|| super::tier_level(tier));
            let level = tier & !super::TIER_PROVISIONAL;
            if kind.is_none_or(|k| matches!(k, KeyKind::Sandbox)) && matches!(*u.fns[id as usize].key(), crate::jit::FnKey::Sandbox(_)) {
                batch.sandbox_free = false;
            }
            batch.slots.push(PrelinkedSlot { id, at: at + off as u64, len: n as u32, trailer, part_trailer: None, trailer_crc32: None, part_trailer_crc32: None, pc, inlined, kept, o3: tier == TIER_O3, guards: if live { std::mem::take(&mut guards[k]) } else { Vec::new() }, refs_meta, o2: level == TIER_O2 || is_standin_o3, base: level == TIER_BASE, provisional, kind, verdict, digest });
        }
        batch.refs_pool.truncate(refs_end);
        let st = &mut self.cache().stats.img_place_ns;
        for (acc, ns) in st.iter_mut().zip([t_layout - t0, t_resolved - t_layout, t_filled - t_resolved, crate::jit::wall_ns() - t_filled]) {
            *acc += ns;
        }
        batch
    }

    /// Prelinks the startup image of the loaded manifest: makes the slots its keys name in one
    /// go and decodes their identities (`decode_identities`), resolves its symbols in this run (each once), places the code of every slot whose crates
    /// are unchanged, whose identities resolve and that has no code yet, and hands those slots to
    /// `install` (jit.rs) -- in two blocks: the slots that name no static first, then, once the
    /// statics are initialized (their initializers run code: it finds the first block
    /// installed), the rest. Returns the slots installed (on the owner thread).
    fn prelink(&mut self, u: &mut Unit, parsed: Option<Img<'_>>, t0: u64, install: &mut dyn FnMut(&mut Unit, PrelinkBatch)) -> usize {
        let _mark = unsafe { super::PrelinkMark::enter(self.cache) };
        let Some(mut im) = parsed else {
            self.cache().image_rewrite = true;
            return 0;
        };
        let c = self.cache();
        c.ensure_file_ids(u);
        im.memo.bind(u, &c.file_ids);
        c.front_memo = Some(std::mem::take(&mut im.memo));
        im.timed = self.cache().verbose && std::env::var_os("RELAX_BOOT_TRACE").is_some();
        let t_parsed = crate::jit::wall_ns();
        // the slots that can be placed, and the keys they name
        let nk = im.keys.len();
        let mut need = vec![false; nk];
        let mut need_sym = vec![false; im.syms.len()];
        let mut sum_ok = vec![false; im.slots.len()];
        let mut live: Vec<bool> = self.img_live_all(&im, &mut need, &mut need_sym, &mut sum_ok);
        // a slot naming a changed crate whose code entry is still this run's (its key and its
        // certificate as recorded: an edit reaches few of the slots naming its crate), once the
        // identities are decoded below -- and still the payload the image's code is: an entry
        // recorded again since (a slot its code inlined changed: its old entry was refused) has
        // a certificate that holds now, for other code than the image's
        let candidates: Vec<usize> = (0..im.slots.len()).filter(|&si| !live[si] && self.cache().image_sum_matches(im.slots[si].entry, im.slots[si].sum) && self.img_live(&im, si, &mut need, &mut need_sym, false, &mut sum_ok)).collect();
        for &k in &im.thunks {
            need[k as usize] = true;
        }
        // SPCS aliases of exemplars the image places, every crate they hold by unchanged: their
        // slots are made and decoded with the others, and attached after the install below
        let mut live_aliases = Vec::new();
        if !im.aliases.is_empty() && crate::lower::shape::enabled() && !crate::lower::shape::verify_on() && !u.aux && u.reload_rir.is_none() && self.cache().mode != Mode::Verify {
            // Relocations can need a stale exemplar's identity without placing its code.
            let mut phys_live = vec![false; nk];
            for (s, &placed) in im.slots.iter().zip(&live) {
                if placed { phys_live[s.key as usize] = true; }
            }
            for &si in &candidates {
                phys_live[im.slots[si].key as usize] = true;
            }
            for (ai, a) in im.aliases.iter().enumerate() {
                if phys_live[a.phys as usize] && im.alias_crates[a.crates.0..a.crates.1].iter().all(|&ci| im.crate_ok[ci as usize]) {
                    need[a.key as usize] = true;
                    live_aliases.push(ai);
                }
            }
        }
        // keys this run has a slot for already (made before the prelink), found by their encoding
        for id in 0..u.fns.len() as u32 {
            if let Some(b) = self.cache().slot_bytes(u, id) {
                if let Some(k) = im.key_index(&b) {
                    im.slot[k] = id;
                }
            }
        }
        // the slots of the others, made in one go in image order
        let fresh: Vec<u32> = (0..nk as u32).filter(|&k| need[k as usize] && im.slot[k as usize] == NO_SLOT).collect();
        let slots_at = crate::jit::wall_ns();
        let (first, slots_split, slots_par) = u.new_slots_timed(fresh.len());
        let new_slots_ns = crate::jit::wall_ns() - slots_at;
        for (i, &k) in fresh.iter().enumerate() {
            im.slot[k as usize] = first + i as u32;
        }
        self.cache().image_ids = Some(std::sync::Arc::new(ImageIds::new(&im, fresh, first)));
        self.decode_identities(u);
        if let Some(ids) = self.cache().image_ids.as_ref() {
            im.slot.copy_from_slice(&ids.slot);
        }
        if self.cache().verbose {
            let s = &self.cache().stats;
            let unchanged = (0..nk).filter(|&k| need[k] && im.slot[k] == NO_SLOT && im.key_ok[k]).count();
            eprintln!("relax cache: startup identities decoded: {} ({} duplicate, {} did not decode, {} of those naming only unchanged crates) in {:.1} ms",
                s.ids_decoded, s.ids_dup, s.ids_failed, unchanged, s.ids_ns as f64 / 1e6);
        }
        let t_check = crate::jit::wall_ns();
        for &si in &candidates {
            let (key, entry) = (im.slots[si].key, im.slots[si].entry);
            let Some(id) = im.slot_of(key) else { continue };
            if self.cache().slot_key(u, id) == Some(entry) && self.entry_cert_valid(u, entry) == Some(true) {
                live[si] = true;
                sum_ok[si] = true;
                im.rekeyed += 1;
            }
        }
        im.t_check = crate::jit::wall_ns() - t_check;
        im.changed += live.iter().filter(|&&l| !l).count() as u64;
        // every slot the image names ran in the session that made it, and so did the callees its
        // code inlined: not never-run code for O3's walk before their first (lazy) install here
        {
            let (fns, slot, flat) = (SyncRef(&u.fns), &im.slot[..], &im.flat[..]);
            let mark = move |part: &[ImgSlot]| {
                let fns = fns;
                let n = fns.0.len();
                for s in part {
                    for k in std::iter::once(s.key).chain(flat[s.inl.0..s.inl.1].iter().copied()) {
                        if let Some(&id) = slot.get(k as usize) {
                            if id != NO_SLOT && (id as usize) < n {
                                fns.0[id as usize].set_ran_before(true, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                }
            };
            let workers = if im.slots.len() >= 4096 { image_workers() } else { 1 };
            if workers > 1 {
                let per = im.slots.len().div_ceil(workers);
                std::thread::scope(|scope| {
                    for part in im.slots.chunks(per) { scope.spawn(move || mark(part)); }
                });
            } else {
                mark(&im.slots);
            }
        }
        let t_keys = crate::jit::wall_ns();
        let tagged = im.t_tag.iter().map(|e| e.0).sum::<u64>();
        self.img_sites(u, &mut im, &need_sym);
        self.img_provided_syms(u, &mut im, &need_sym);
        self.place_data(u, &mut im, &need_sym);
        if im.timed {
            im.t_place = crate::jit::wall_ns() - t_keys;
            let inner = im.t_tag.iter().map(|e| e.0).sum::<u64>() - tagged;
            im.t_syms += im.t_place.saturating_sub(inner);
        }
        // The symbols the placeable slots name, resolved once on the owner (statics wait for
        // the second pass; a tag-8 symbol is resolved per relocation, by img_resolve), then
        // the slots classified on workers from what is resolved, read-only.
        for ix in 0..im.syms.len() {
            if !need_sym[ix] || im.sym_sym[ix].is_some() { continue; }
            let b = im.syms[ix];
            if is_static_sym(b) || b.first() == Some(&8) { continue; }
            self.img_sym(u, &mut im, ix as u32, 0, &mut Vec::new());
        }
        let pass1 = {
            let (im, fns, live) = (&im, SyncRef(&u.fns), &live[..]);
            let classify = move |range: std::ops::Range<usize>| -> Vec<Pass1> {
                let fns = fns;
                range.map(|si| if live[si] { img_classify(im, fns.0, si) } else { Pass1::Skip }).collect()
            };
            let n = im.slots.len();
            let workers = if n >= 4096 { image_workers() } else { 1 };
            if workers > 1 {
                let per = n.div_ceil(workers);
                std::thread::scope(|scope| {
                    let handles: Vec<_> = (0..n).step_by(per).map(|lo| scope.spawn(move || classify(lo..(lo + per).min(n)))).collect();
                    handles.into_iter().flat_map(|h| h.join().unwrap()).collect::<Vec<_>>()
                })
            } else {
                classify(0..n)
            }
        };
        let (mut ready, mut later) = (Vec::with_capacity(im.slots.len()), Vec::new());
        for (si, r) in pass1.into_iter().enumerate() {
            let r = match r {
                Pass1::Skip => continue,
                Pass1::Failed => { im.failed += 1; continue; }
                Pass1::HadCode => { im.had_code += 1; continue; }
                Pass1::Ready(id) => { self.cache().remember_image_key(&im, im.slots[si].key, id); Resolved::Ready(id) }
                Pass1::Needs(id) => { self.cache().remember_image_key(&im, im.slots[si].key, id); Resolved::NeedsStatics(id) }
                Pass1::Serial => self.img_resolve(u, &mut im, si, false),
            };
            match r {
                Resolved::Ready(id) => ready.push((si, id)),
                Resolved::NeedsStatics(id) => later.push((si, id)),
                Resolved::Lazy => {}
            }
        }
        let placed_at = crate::jit::wall_ns();
        let first = self.img_place(u, &mut im, ready, &sum_ok);
        let mut n = first.slots.len();
        let install_at = crate::jit::wall_ns();
        install(u, first);
        let installed_at = crate::jit::wall_ns();
        let mut ready = Vec::with_capacity(later.len());
        for (si, id) in later {
            match self.img_resolve(u, &mut im, si, true) {
                Resolved::Ready(id2) | Resolved::NeedsStatics(id2) if id2 == id => ready.push((si, id)),
                _ => {}
            }
        }
        let second_at = crate::jit::wall_ns();
        let second = self.img_place(u, &mut im, ready, &sum_ok);
        n += second.slots.len();
        let second_install_at = crate::jit::wall_ns();
        install(u, second);
        self.note_prelinked(u, &im, &live);
        let aliases = self.prelink_aliases(u, &im, &live_aliases);
        let install_ns = (installed_at - install_at) + (crate::jit::wall_ns() - second_install_at);
        if im.timed && std::env::var_os("RELAX_BOOT_TRACE").is_some() {
            let ms = |ns: u64| ns as f64 / 1e6;
            eprintln!("relax cache: prelink new_slots: memory {:.1} ms, stubs and thunks {:.1} ms, entries {:.1} ms (parallel {})",
                ms(slots_split[0]), ms(slots_split[1]), ms(slots_split[2]), slots_par);
            eprintln!("relax cache: prelink stages: image read {:.1} ms, new_slots {:.1} ms, symbols {:.1} ms, img_place {:.1} ms, install {:.1} ms",
                ms(t_parsed - t0), ms(new_slots_ns), ms(im.t_syms),
                ms(install_at - placed_at + second_install_at - second_at),
                ms(install_ns));
            if let Some(m) = &self.cache().front_memo {
                let [sites, fp, text, ords, generics] = m.misses.each_ref().map(|n| n.load(std::sync::atomic::Ordering::Relaxed));
                eprintln!("relax cache: front_memo_miss sites={sites} fp={fp} text_only={text} ords={ords} generics={generics}");
            }
            let p = self.cache().stats.img_place_ns;
            eprintln!("relax cache: prelink img_place: layout {:.1} ms, relocations {:.1} ms, fill {:.1} ms, bookkeeping {:.1} ms",
                ms(p[0]), ms(p[1]), ms(p[2]), ms(p[3]));
        }
        let c = self.cache();
        c.stats.prelink_parse_ns += t_parsed - t0;
        c.stats.prelink_keys_ns += (t_keys - t_parsed).saturating_sub(im.t_check);
        c.stats.prelink_syms_ns += im.t_syms;
        c.stats.prelink_resolve_ns += (placed_at - t_keys) + (second_at - installed_at);
        c.stats.prelink_install_ns += install_ns;
        c.stats.prelinked += n as u64;
        c.stats.prelink_changed += im.changed;
        c.stats.prelink_rekeyed += im.rekeyed;
        c.stats.prelink_check_ns += im.t_check;
        c.stats.prelink_failed += im.failed;
        c.stats.prelink_had_code += im.had_code;
        c.stats.prelink_aliases += aliases as u64;
        if c.verbose && aliases > 0 {
            eprintln!("relax cache: startup image: {} SPCS aliases attached to their exemplars' code", aliases);
        }
        super::warm_count::add(super::warm_count::IMG_PLACED, n as u64);
        super::warm_count::add(super::warm_count::IMG_STALE, im.changed);
        super::warm_count::add(super::warm_count::IMG_FAILED, im.failed);
        super::warm_count::add(super::warm_count::IMG_HAD_CODE, im.had_code);
        c.stats.prelink_ns += crate::jit::wall_ns() - t0;
        if im.timed && std::env::var_os("RELAX_BOOT_TRACE").is_some() {
            let tags: Vec<String> = im.t_tag.iter().enumerate().filter(|(_, e)| e.1 != 0).map(|(k, e)| format!("tag{}={}/{:.1}ms", k, e.1, e.0 as f64 / 1e6)).collect();
            eprintln!("relax cache: prelink symbols: place_data {:.1} ms (incl. its symbols), {} symbols in the image; resolved by tag: {}; thunks decoded (not image keys) {} in {:.1} ms; statics given their stored value {} (lookup {:.1} ms, storage {:.1} ms)",
                im.t_place as f64 / 1e6, im.syms.len(), tags.join(" "), super::THUNK_DECODED.load(std::sync::atomic::Ordering::Relaxed), super::THUNK_DECODE_NS.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6,
                c.stats.static_value_ns[2], c.stats.static_value_ns[0] as f64 / 1e6, c.stats.static_value_ns[1] as f64 / 1e6);
        }
        // what decides whether the next manifest carries a fresh image (record_manifest)
        c.image_slots = im.slots.len().max(1);
        c.image_stale += (im.changed + im.failed) as usize;
        c.image_rekeyed += im.rekeyed as usize;
        n
    }

    /// What became of each slot of the image, now that its code is installed.
    fn note_prelinked(&mut self, u: &Unit, im: &Img<'_>, live: &[bool]) {
        if u.aux { return; }
        let (obs, placed) = (jit_obs(), &self.cache().prelinked_bits);
        obs.reserve_symbols(u.fns.len() as u32);
        for (s, &live) in im.slots.iter().zip(live) {
            let id = im.slot_of(s.key);
            let decision = match id {
                Some(id) if has_bit(placed, id) => ObsDecision::Selected(SelectionReason::Prelinked),
                _ if !live => ObsDecision::Rejected(RejectionReason::SourceChanged),
                Some(id) if u.fns[id as usize].is_compiled() => ObsDecision::Rejected(RejectionReason::HadCode),
                _ => ObsDecision::Rejected(RejectionReason::Unresolved),
            };
            obs.record_decision(id.unwrap_or(NO_SLOT), decision);
        }
    }

    /// SPCS: the image's aliases `live` (indices of `im.aliases`) run their exemplars' code, now
    /// installed: attached (Unit::attach_alias), as the run that wrote the image had them. How
    /// many. An alias whose slot did not decode, or whose exemplar was not installed, stays lazy
    /// (its first call's lookup finds its KIND_ALIAS entry).
    fn prelink_aliases(&mut self, u: &mut Unit, im: &Img<'_>, live: &[usize]) -> usize {
        if live.is_empty() { return 0; }
        let crate_idx: Vec<Option<u32>> = {
            let c = self.cache();
            im.crate_ident.iter().map(|id| c.crate_by_ident.get(id).copied()).collect()
        };
        let mut n = 0;
        for &ai in live {
            let a = &im.aliases[ai];
            let (Some(l), Some(p)) = (im.slot_of(a.key), im.slot_of(a.phys)) else { continue };
            if l == p || (l as usize) >= u.fns.len() || (p as usize) >= u.fns.len() || is_unnamed(u, l) { continue; }
            {
                let f = &u.fns[l as usize];
                if f.is_compiled() || f.alias_of().is_some() || f.patch_gen() != 0 || f.meta().build_err.is_some()
                    || !matches!(*f.key(), crate::jit::FnKey::Inst(..) | crate::jit::FnKey::Glue(..)) { continue; }
            }
            if !crate::jit::lends(u, p, l) { continue; }
            let crates = im.alias_crates[a.crates.0..a.crates.1].iter().map(|&ci| crate_idx.get(ci as usize).copied().flatten()).collect::<Option<Vec<u32>>>();
            let Some(crates) = crates else { continue };
            let mut deps: Vec<u32> = im.alias_crates[a.deps.0..a.deps.1].iter().filter_map(|&ci| crate_idx.get(ci as usize).copied().flatten()).filter(|&c| c != u.core_crate).collect();
            deps.sort_unstable();
            deps.dedup();
            let c = self.cache();
            c.remember_image_key(im, a.key, l);
            c.alias_crates.insert(l, crates.into_boxed_slice());
            if !deps.is_empty() {
                u.shape_pool.alias_deps.insert(l, deps.into_boxed_slice());
            }
            u.fns[l as usize].set_ran_before(true, std::sync::atomic::Ordering::Relaxed);
            u.attach_alias(l, p);
            set_bit(&mut c.prelinked_bits, l);
            super::note_stored(u, l, ObsDecision::Selected(SelectionReason::Alias));
            n += 1;
        }
        n
    }

    /// The slot of the fn key encoded at `d` when it is a key of the startup image (`d` then
    /// moves past it): found by its bytes, decoded or not.
    /// A key still encoded is decoded first (a slot is never handed out undecoded); None when it
    /// does not decode.
    pub(super) fn image_slot_at(&mut self, u: &mut Unit, d: &mut D) -> Option<u32> {
        let ids = self.cache().image_ids.as_ref()?;
        let mut e = D { b: d.b, p: d.p };
        skip_fnkey(&mut e, 0, &mut no_atoms)?;
        let s = ids.slot_of(&d.b[d.p..e.p])?;
        if is_unnamed(u, s) {
            self.name_unnamed(u, s);
            self.cache().image_ids.as_ref()?.slot_of(&d.b[d.p..e.p])?;
        }
        d.p = e.p;
        Some(s)
    }

    /// Decodes the identities of the startup image's slots, in image order, before any code is
    /// linked to them. A key that does not decode leaves its slot unnamed (no lookup finds it,
    /// and the slots and data naming it stay lazy and build from source); a key an earlier slot
    /// has already leaves the image's slot a second slot of that function (it keeps its code;
    /// the map names the first).
    fn decode_identities(&mut self, u: &mut Unit) {
        let c = self.cache();
        let Some(ids) = c.image_ids.clone() else { return };
        let (first, n) = (ids.first, ids.pending.len());
        let t0 = crate::jit::wall_ns();
        let old_ns = c.stats.ids_ns;
        jit_obs().inc_dict_rows_visited(n as u64);
        if n < 256 {
            for id in first..first + n as u32 { self.name_unnamed(u, id); }
            return;
        }
        let arena = ids.pin_arena();
        let mut jobs = Vec::new();
        let mut dependents = Vec::new();
        for (i, &k) in ids.pending.iter().enumerate() {
            if ids.slot[k as usize] != first + i as u32 { continue; }
            let Some((lo, hi)) = ids.key_range(k as usize) else { continue };
            let Some(b) = arena.as_slice().get(lo..hi) else { continue };
            let Some(kind) = b.first().and_then(|&v| KeyKind::of(v)) else { continue };
            match kind {
                KeyKind::Inst | KeyKind::Glue | KeyKind::Shim | KeyKind::DropPlan => jobs.push((i, k, kind, b)),
                KeyKind::Closure | KeyKind::ClosureInFile | KeyKind::Twin => dependents.push((i, kind, b)),
                KeyKind::Sandbox | KeyKind::Ctfe => {}
            }
        }
        if jobs.len() < 256 {
            for id in first..first + n as u32 { self.name_unnamed(u, id); }
            return;
        }

        let t_jobs = crate::jit::wall_ns();
        // the restored interners' delta indexes at their wave-1 size before the workers fill
        // them (each doubling of an empty delta holds its lock while every worker waits)
        u.tcx.tys.reserve_delta(131_072, 131_072);
        let reserve_ns = crate::jit::wall_ns() - t_jobs;
        c.ensure_decode_tables(u);
        let t_tables = crate::jit::wall_ns();
        let worker_hook = u.hydrate.worker_hook();
        let hook = worker_hook.as_deref();
        let view = DecodeView::new(u, c);
        // Keep holes for dependents and serial-only keys. Jobs are strictly
        // increasing by pending index, even when those holes split a share.
        let mut decoded: Vec<_> = (0..n).map(|_| None).collect();
        let batches = std::thread::scope(|scope| {
            // Contiguous jobs share the worker's definition and type caches.
            let chunk = jobs.len().div_ceil(image_workers());
            let view = &view;
            let mut rest = decoded.as_mut_slice();
            let mut handles = Vec::new();
            for (worker, part) in jobs.chunks(chunk).enumerate() {
                let lo = n - rest.len();
                let end = part.last().unwrap().0 + 1;
                let (out, tail) = rest.split_at_mut(end - lo);
                rest = tail;
                handles.push(scope.spawn(move || {
                    if let Some(start) = hook { start(); }
                    view.decode(first, part, |i, result| out[i - lo] = Some((worker, result)))
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
        });
        let t_wave1 = crate::jit::wall_ns();
        let wave1_cpu = view.cpu.each_ref().map(|a| a.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6);
        let mut touched = Vec::with_capacity(batches.len());
        for (ords, facts) in batches {
            c.closure_ords.extend(ords);
            touched.push(facts);
        }
        let t_merge1 = crate::jit::wall_ns();
        let mut detached = Vec::new();
        if !dependents.is_empty() {
            let view = DecodeView::new(u, c);
            let batches = std::thread::scope(|scope| {
                let width = dependents.len().div_ceil(image_workers());
                let (view, ids, wave1) = (&view, &*ids, decoded.as_slice());
                let handles: Vec<_> = dependents.chunks(width).map(|part|
                    scope.spawn(move || {
                        if let Some(start) = hook { start(); }
                        view.decode_dependent(first, ids, wave1, part)
                    })).collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect::<Vec<_>>()
            });
            for (results, ords, facts) in batches {
                c.closure_ords.extend(ords);
                let worker = touched.len();
                touched.push(facts);
                for (i, result) in results {
                    if matches!(result, WorkerDecode::Detached(..)) { detached.push(i); }
                    decoded[i] = Some((worker, result));
                }
            }
        }
        drop(ids);
        let worker_end = crate::jit::wall_ns();
        let prep = [t_jobs - t0, t_tables - t_jobs, t_wave1 - t_tables, t_merge1 - t_wave1, worker_end - t_merge1];
        // the keys a worker decoded with nothing to replay on the owner: named on workers first,
        // in image order; the owner's walk names the rest
        let (slots, named) = stage_plain(u, first, &mut decoded, hook);
        // the parents outside the image that exist already (in the map, or among the slots just
        // staged), found on workers: the walk's lookup of each (staged_fn_id) would find them
        let index = probe_detached(u, &slots, &mut decoded, &detached, hook);
        let indexed = if index.is_empty() { 0 } else { slots.len() };
        let plain = slots.len();
        let plain_ns = crate::jit::wall_ns() - worker_end;
        self.cache().stats.ids_decoded += plain as u64;
        jit_obs().inc_keys_decoded(plain as u64);
        self.staged = Some(Box::new(StagedDecode { first, decoded, touched, slots, commits: (0, 0), fallbacks: 0, drop_plans: 0,
            index, indexed, plan_names: Vec::new(), ext_parents: 0, ext_ns: 0, serial: (0, 0), serial_depth: 0, commit_ns: 0, detached: 0, drop_plan_ns: 0 }));
        let walk_at = crate::jit::wall_ns();
        // Staged entries already have names. Keep the owner check for every
        // other entry, including parents named recursively by an earlier key.
        for i in 0..n {
            if !named.get(i).copied().unwrap_or(false) { self.name_unnamed(u, first + i as u32); }
        }
        let walk_ns = crate::jit::wall_ns() - walk_at;
        self.name_drop_plans(u, hook);
        self.flush_staged(u);
        // (its ~tens of MB freed off the startup path)
        let st = self.staged.take();
        let end = crate::jit::wall_ns();
        if self.cache().verbose && std::env::var_os("RELAX_BOOT_TRACE").is_some() {
            let (commits, fallbacks, drop_plans, ext, serial, commit_ns, detached, dp_ns, ext_ns) = st.as_ref().map_or(((0, 0), 0, 0, 0, (0, 0), 0, 0, 0, 0), |st| (st.commits, st.fallbacks, st.drop_plans, st.ext_parents, st.serial, st.commit_ns, st.detached, st.drop_plan_ns, st.ext_ns));
            eprintln!("relax cache: prelink identities: workers and preparation {:.1} ms (jobs {:.1}, tables {:.1} (interner reserve {:.1}), wave 1 {:.1} (cpu {:.0}: keys {:.0}, names {:.0}, slots {:.0}), its merge {:.1}, wave 2 and merge {:.1}), image-order commit {:.1} ms (parallel={}, serial commits={}, fallbacks={}, drop_plans={} in {:.1} ms, parents outside the image={} ({} decoded on workers, lookups {:.1} ms), named on workers {} in {:.1} ms, owner walk {:.1} ms with owner decodes={} in {:.1} ms, commits {:.1} ms)",
                (worker_end - t0) as f64 / 1e6, prep[0] as f64 / 1e6, prep[1] as f64 / 1e6, reserve_ns as f64 / 1e6, prep[2] as f64 / 1e6, wave1_cpu.iter().sum::<f64>(), wave1_cpu[0], wave1_cpu[1], wave1_cpu[2], prep[3] as f64 / 1e6, prep[4] as f64 / 1e6,
                (end - worker_end) as f64 / 1e6, commits.0, commits.1, fallbacks, drop_plans, dp_ns as f64 / 1e6, ext, detached, ext_ns as f64 / 1e6, plain, plain_ns as f64 / 1e6, walk_ns as f64 / 1e6, serial.0, serial.1 as f64 / 1e6, commit_ns as f64 / 1e6);
        }
        if let Some(st) = st {
            // Hydration already runs off-owner. Its temporary decode index can go here.
            if !u.staging { crate::run::drop_later(st); }
        }
        self.cache().stats.ids_ns = old_ns + end - t0;
    }
}

/// Whether worker result `d` stages as it is: a decoded key with no closure facts to replay,
/// naming no other slot.
fn plain_independent(d: &Option<(usize, WorkerDecode)>) -> bool {
    matches!(d, Some((_, WorkerDecode::Ok(s, fps, coros)))
        if fps.is_empty() && coros.is_empty() && !matches!(s.front_key, FnKey::Closure(..) | FnKey::Plain(_)))
}

type WorkerHook<'a> = Option<&'a (dyn Fn() + Send + Sync)>;

/// Names on workers the image slots whose worker result stages as it is (plain_independent),
/// and the closures and twins with no facts to replay whose parent is one of them (named in the
/// same pass, so named once the pass ends): their entries, in image order, for the commit. What
/// the owner's walk would have done for them (try_staged_worker: replay nothing, stage, push),
/// minus its order among the rest: they come before the owner's, which only decides which of two
/// slots with one key the map names (the first; distinct keys are the rule).
fn stage_plain(u: &Unit, first: u32, decoded: &mut [Option<(usize, WorkerDecode)>], hook: WorkerHook<'_>)
    -> (Vec<crate::jit::PredecodedSlot>, Vec<bool>) {
    let n = decoded.len();
    let workers = image_workers();
    if workers <= 1 || n < 4096 {
        return (Vec::with_capacity(n), Vec::new());
    }
    let width = n.div_ceil(workers);
    // pass 1 (read-only): which results stage on workers, and how many per part
    let mut take = vec![false; n];
    let counts: Vec<usize> = {
        let all = &*decoded;
        std::thread::scope(|scope| {
            let handles: Vec<_> = take.chunks_mut(width).enumerate().map(|(p, out)| scope.spawn(move || {
                if let Some(start) = hook { start(); }
                let mut c = 0;
                for (j, t) in out.iter_mut().enumerate() {
                    let d = &all[p * width + j];
                    *t = plain_independent(d) || match d {
                        Some((_, WorkerDecode::Ok(s, fps, coros))) if fps.is_empty() && coros.is_empty() => match s.front_key {
                            FnKey::Closure(_, _, parent) | FnKey::Plain(parent) => parent.checked_sub(first)
                                .and_then(|i| all.get(i as usize)).is_some_and(plain_independent),
                            _ => false,
                        },
                        _ => false,
                    };
                    c += *t as usize;
                }
                c
            })).collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        })
    };
    // pass 2: each part names its slots and moves their entries to its range of the output
    let total: usize = counts.iter().sum();
    let mut out: Vec<crate::jit::PredecodedSlot> = Vec::with_capacity(n);
    let base = SendPtr(out.as_mut_ptr());
    let unit = SyncRef(u);
    std::thread::scope(|scope| {
        let mut at = 0;
        for ((part, keep), &c) in decoded.chunks_mut(width).zip(take.chunks(width)).zip(&counts) {
            let dst = at;
            at += c;
            scope.spawn(move || {
                if let Some(start) = hook { start(); }
                let (base, unit) = (base, unit);
                let mut k = dst;
                for (d, &t) in part.iter_mut().zip(keep) {
                    if !t { continue; }
                    let Some((_, WorkerDecode::Ok(mut slot, _, _))) = d.take() else { unreachable!() };
                    // SAFETY: the owner holds the unit and waits; each slot is named by one part
                    unsafe { unit.0.stage_predecoded_shared(&mut slot) };
                    // SAFETY: parts write disjoint ranges of the reserved output
                    unsafe { base.0.add(k).write(slot) };
                    k += 1;
                }
            });
        }
    });
    // SAFETY: every part wrote its `counts[p]` entries at its offset
    unsafe { out.set_len(total) };
    (out, take)
}

/// The parents of the detached closures and twins among `decoded` (WorkerDecode::Detached) that
/// exist before the owner's walk begins, found on workers: in the unit's map, or the first of the
/// slots stage_plain staged (`slots`) with the key, as the walk's lookup (staged_fn_id:
/// Unit::fn_id_with with the staged index) finds them. Each found one is set in its result; the
/// rest (a parent made by the walk, a constructor's rewrite) stay the walk's lookups. Returns the
/// staged index it built (empty: too few detached ones to go on workers, none built).
fn probe_detached(u: &Unit, slots: &[crate::jit::PredecodedSlot], decoded: &mut [Option<(usize, WorkerDecode)>],
    at: &[usize], hook: WorkerHook<'_>) -> Vec<crate::fxhash::HashMap<u64, u32>> {
    let workers = image_workers();
    if at.len() < 64 || workers <= 1 { return Vec::new(); }
    let index = index_staged(slots, hook);
    let found: Vec<(usize, u32)> = {
        let (all, index, unit) = (&*decoded, &index, SyncRef(u));
        let width = at.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = at.chunks(width).map(|part| scope.spawn(move || {
                if let Some(start) = hook { start(); }
                let unit = unit;
                let u = unit.0;
                let _thread = crate::zone_alloc::compiler_thread();
                let mut out = Vec::with_capacity(part.len());
                for &j in part {
                    let Some((_, WorkerDecode::Detached(pk, _, _))) = &all[j] else { continue };
                    let key = u.fn_lookup_key(pk.clone());
                    let id = u.fn_map.get(&key).or_else(|| {
                        let h = crate::conc::MemoMap::<FnKey, u32>::hash_key(&key);
                        let &i = index[index_shard(h)].get(&h)?;
                        let (id, _, first) = slots[i as usize].map_entry();
                        if *first == key { return Some(id); }
                        slots.iter().map(|s| s.map_entry()).find(|&(_, sh, sk)| sh == h && *sk == key).map(|(id, _, _)| id)
                    });
                    if let Some(id) = id { out.push((j, id)); }
                }
                out
            })).collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        })
    };
    for (j, id) in found {
        if let Some((_, WorkerDecode::Detached(_, _, resolved))) = &mut decoded[j] { *resolved = Some(id); }
    }
    index
}

/// The shards of StagedDecode's index (by a hash's top bits).
const INDEX_SHARDS: usize = 64;

fn index_shard(h: u64) -> usize { (h >> 58) as usize }

/// StagedDecode's index of `slots`, built on workers: each takes a range of the slots and sorts
/// them by shard (in order), then each shard keeps the first position of each hash.
fn index_staged(slots: &[crate::jit::PredecodedSlot], hook: WorkerHook<'_>) -> Vec<crate::fxhash::HashMap<u64, u32>> {
    let workers = if slots.len() >= 4096 { image_workers() } else { 1 };
    let width = slots.len().div_ceil(workers).max(1);
    let parts: Vec<Vec<Vec<(u64, u32)>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = slots.chunks(width).enumerate().map(|(p, part)| scope.spawn(move || {
            if let Some(start) = hook { start(); }
            let _thread = crate::zone_alloc::compiler_thread();
            let mut by: Vec<Vec<(u64, u32)>> = (0..INDEX_SHARDS).map(|_| Vec::with_capacity(part.len() / INDEX_SHARDS + 16)).collect();
            for (j, s) in part.iter().enumerate() {
                let (_, h, _) = s.map_entry();
                by[index_shard(h)].push((h, (p * width + j) as u32));
            }
            by
        })).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let per = INDEX_SHARDS.div_ceil(workers);
    std::thread::scope(|scope| {
        let parts = &parts;
        let handles: Vec<_> = (0..INDEX_SHARDS).step_by(per).map(|lo| scope.spawn(move || {
            if let Some(start) = hook { start(); }
            let _thread = crate::zone_alloc::compiler_thread();
            (lo..(lo + per).min(INDEX_SHARDS)).map(|shard| {
                let n: usize = parts.iter().map(|p| p[shard].len()).sum();
                let mut m = crate::fxhash::HashMap::with_capacity_and_hasher(n, Default::default());
                for p in parts {
                    for &(h, i) in &p[shard] { m.entry(h).or_insert(i); }
                }
                m
            }).collect::<Vec<_>>()
        })).collect();
        handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

/// An output buffer prelink's helper threads write disjoint ranges of.
struct SendPtr<T>(*mut T);
impl<T> Clone for SendPtr<T> {
    fn clone(&self) -> Self { *self }
}
impl<T> Copy for SendPtr<T> {}
unsafe impl<T> Send for SendPtr<T> {}
unsafe impl<T> Sync for SendPtr<T> {}

/// A shared reference handed to prelink's helper threads, which only read the slots' immutable
/// fields or store to their atomics (`ran_before`) while the owner waits for them.
struct SyncRef<'a, T>(&'a T);
impl<T> Clone for SyncRef<'_, T> {
    fn clone(&self) -> Self { *self }
}
impl<T> Copy for SyncRef<'_, T> {}
unsafe impl<T> Sync for SyncRef<'_, T> {}
unsafe impl<T> Send for SyncRef<'_, T> {}

/// What img_resolve's first pass (no statics) decides for a slot, from symbols already resolved.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Pass1 {
    /// not placeable (`live` false)
    Skip,
    Failed,
    HadCode,
    Ready(u32),
    Needs(u32),
    /// names a symbol not resolved yet (or resolved per relocation): img_resolve on the owner
    Serial,
}

/// img_resolve(.., statics: false) for slot `si`, read-only: the same verdict when every
/// non-static symbol it names is resolved in `im.sym_sym`, else `Serial`.
fn img_classify(im: &Img<'_>, fns: &crate::conc::AppendVec<crate::jit::FnEntry>, si: usize) -> Pass1 {
    let s = &im.slots[si];
    let Some(id) = im.slot_of(s.key) else { return Pass1::Failed };
    if fns[id as usize].is_compiled() {
        return Pass1::HadCode;
    }
    if im.flat[s.inl.0..s.inl.1].iter().any(|&k| im.slot_of(k).is_none()) {
        return Pass1::Failed;
    }
    let mut needs = false;
    for ri in (s.rel.0..s.rel.1).step_by(REL_SIZE) {
        let Some((_, _, t, ix)) = im.rel_at(ri) else { return Pass1::Failed };
        let ok = match t {
            IMG_SLOT | IMG_THUNK | IMG_CALL | IMG_BODY => im.slot_of(ix).is_some(),
            IMG_SYM => match im.syms.get(ix as usize) {
                None => false,
                Some(b) if is_static_sym(b) => {
                    needs = true;
                    true
                }
                Some(b) if b.first() == Some(&8) => return Pass1::Serial,
                Some(_) => match im.sym_sym[ix as usize] {
                    Some(r) => r.is_some(),
                    None => return Pass1::Serial,
                },
            },
            IMG_TLS_KEY..=IMG_RESUME => true,
            _ => false,
        };
        if !ok {
            return Pass1::Failed;
        }
    }
    if needs { Pass1::Needs(id) } else { Pass1::Ready(id) }
}

/// Whether slot `id`'s code stays out of the startup image: a sandboxed twin's identity and
/// symbols resolve only once its unit's sandbox is set up (a run-time module's load, a macro
/// world's confinement), after the image's prelink; it links lazily from its entry.
/// A constant-evaluation twin runs only while a constant is evaluated, never at the program's
/// start: it links from its entry when an initializer runs (jit.rs run_init_code).
pub(super) fn not_in_image(u: &Unit, id: u32) -> bool {
    matches!(*u.fns[id as usize].key(), crate::jit::FnKey::Sandbox(_) | crate::jit::FnKey::Ctfe(_))
}

/// SPCS alias `id` of exemplar `phys` can go in the startup image with its exemplar's code.
fn image_alias_ok(u: &Unit, id: u32, phys: u32) -> bool {
    let p = &u.fns[phys as usize];
    !not_in_image(u, id) && !not_in_image(u, phys) && p.is_compiled() && p.alias_of().is_none() && p.patch_gen() == 0
        && u.fns[id as usize].patch_gen() == 0 && !relax_codegen::interp::is_entry(p.code)
}

/// Whether slot `id` is a startup image slot whose identity is still encoded.
fn is_unnamed(u: &Unit, id: u32) -> bool {
    matches!(*u.fns[id as usize].key(), crate::jit::FnKey::Glue(crate::jit::GLUE_UNNAMED, _))
}

/// Slots are staged in visit order, including parents named recursively by an earlier key.
pub(super) struct StagedDecode {
    first: u32,
    decoded: Vec<Option<(usize, WorkerDecode)>>,
    touched: Vec<TouchedClosures>,
    slots: Vec<crate::jit::PredecodedSlot>,
    /// (parallel, serial) commit_staged calls; keys a worker decoded that the owner decoded
    /// again (DeferSerial, a failed replay, an unnamed parent); worker-decoded drop plans
    commits: (u32, u32),
    fallbacks: u32,
    drop_plans: u32,
    /// the first staged position of each map hash in `slots[..indexed]`, in INDEX_SHARDS shards
    /// by the hash's top bits (built on workers): parents outside the image found among the
    /// staged slots without committing them (staged_fn_id)
    index: Vec<crate::fxhash::HashMap<u64, u32>>,
    indexed: usize,
    /// worker-decoded drop plans staged under a placeholder name: (slot, plan), named on
    /// workers after the walk (a plan's name renders the whole plan)
    plan_names: Vec<(u32, crate::jit::DropPlanId)>,
    /// staged_fn_id lookups; owner-decoded keys (not nested) and their wall time
    ext_parents: u32,
    /// wall time in staged_fn_id (its lookups, and the slots it makes)
    ext_ns: u64,
    serial: (u32, u64),
    /// wall time in commit_staged
    commit_ns: u64,
    /// closures and twins whose parent outside the image a worker decoded
    detached: u32,
    /// the owner's wall time interning worker-decoded drop plans
    drop_plan_ns: u64,
    serial_depth: u32,
}

impl Linker {
    pub(super) fn flush_staged(&mut self, u: &mut Unit) {
        let Some(st) = &mut self.staged else { return };
        if st.slots.is_empty() { return; }
        let t0 = crate::jit::wall_ns();
        let (dup, parallel) = u.commit_staged(&mut st.slots);
        st.commit_ns += crate::jit::wall_ns() - t0;
        if parallel { st.commits.0 += 1 } else { st.commits.1 += 1 }
        #[cfg(test)]
        self.decode_batches.push((st.slots.len(), parallel));
        st.slots.clear();
        st.index = Vec::new();
        st.indexed = 0;
        self.cache().stats.ids_dup += dup as u64;
    }

    /// `u.fn_id(key)` for a parent the startup image does not name, as a lookup after the
    /// staged slots' commit would find it, without committing them: a commit per such parent
    /// would cut the image-order commit into runs too short for its parallel path.
    /// Names the drop plan slots the walk staged under a placeholder (plan_name, on workers).
    fn name_drop_plans(&mut self, u: &mut Unit, hook: WorkerHook<'_>) {
        let Some(st) = self.staged.as_deref_mut() else { return };
        let list = std::mem::take(&mut st.plan_names);
        if list.is_empty() { return; }
        let workers = if list.len() >= 64 { image_workers() } else { 1 };
        let width = list.len().div_ceil(workers);
        let unit = SyncRef(&*u);
        let names: Vec<std::sync::Arc<str>> = std::thread::scope(|scope| {
            let handles: Vec<_> = list.chunks(width).map(|part| scope.spawn(move || {
                if let Some(start) = hook { start(); }
                let unit = unit;
                let _thread = crate::zone_alloc::compiler_thread();
                let _slots = crate::zone_alloc::slots();
                part.iter().map(|&(_, plan)| std::sync::Arc::<str>::from(crate::lower::drop_plan::plan_name(unit.0, plan))).collect::<Vec<_>>()
            })).collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        for (&(id, _), name) in list.iter().zip(names) {
            u.fns[id as usize].name = Some(name);
        }
    }

    pub(super) fn staged_fn_id(&mut self, u: &mut Unit, key: FnKey) -> u32 {
        let t0 = crate::jit::wall_ns();
        let id = self.staged_fn_id_inner(u, key);
        if let Some(st) = self.staged.as_deref_mut() { st.ext_ns += crate::jit::wall_ns() - t0; }
        id
    }

    fn staged_fn_id_inner(&mut self, u: &mut Unit, key: FnKey) -> u32 {
        let Some(st) = self.staged.as_deref_mut() else { return u.fn_id_for_stored_link(key) };
        st.ext_parents += 1;
        if st.index.is_empty() {
            st.index = index_staged(&st.slots, u.hydrate.worker_hook().as_deref());
        } else {
            for i in st.indexed..st.slots.len() {
                let (_, h, _) = st.slots[i].map_entry();
                st.index[index_shard(h)].entry(h).or_insert(i as u32);
            }
        }
        st.indexed = st.slots.len();
        let st = &*st;
        u.fn_id_with(key, crate::jit::SlotSource::Stored(None), &|k: &FnKey| {
            let h = crate::conc::MemoMap::<FnKey, u32>::hash_key(k);
            let &i = st.index[index_shard(h)].get(&h)?;
            let (id, _, first) = st.slots[i as usize].map_entry();
            if first == k { return Some(id); }
            // (another key with this hash first: the first staged slot with this key)
            st.slots.iter().map(|s| s.map_entry()).find(|&(_, sh, sk)| sh == h && sk == k).map(|(id, _, _)| id)
        })
    }

    fn try_staged_worker(&mut self, u: &mut Unit, k: usize, id: u32) -> bool {
        let Some(st) = &self.staged else { return false };
        if st.decoded[(id - st.first) as usize].is_none() { return false; }
        let ok = self.try_staged_worker_inner(u, k, id);
        if let Some(st) = self.staged.as_mut() {
            if !ok { st.fallbacks += 1; }
        }
        ok
    }

    fn try_staged_worker_inner(&mut self, u: &mut Unit, k: usize, id: u32) -> bool {
        let Some(st) = &mut self.staged else { return false };
        let Some((worker, result)) = st.decoded[(id - st.first) as usize].take() else { return false };
        if let WorkerDecode::Ok(slot, _, _) = &result {
            if let FnKey::Closure(_, _, parent) | FnKey::Plain(parent) = slot.front_key {
                if is_unnamed(u, parent) {
                    self.name_unnamed(u, parent);
                    if is_unnamed(u, parent) { return false; }
                }
            }
        }
        let st = self.staged.as_mut().unwrap();
        // The owner holds the cache. Staging borrows only the linker's temporary buffers.
        let c = unsafe { &mut *self.cache };
        match result {
            WorkerDecode::Ok(mut slot, fps, coros) => {
                if !st.touched[worker].replay(u, c, fps, coros) { return false; }
                u.stage_predecoded(&mut slot);
                st.slots.push(slot);
            }
            WorkerDecode::DropPlan(plans, fps, coros) => {
                let t0 = crate::jit::wall_ns();
                if !st.touched[worker].replay(u, c, fps, coros) { return false; }
                let plan = intern_plans(u, plans);
                let key = crate::lower::drop_plan::plan_key(u, plan);
                st.drop_plans += 1;
                #[cfg(test)]
                { self.worker_drop_plans += 1; }
                // (named after the walk, on workers: name_drop_plans)
                let mut slot = u.predecode_slot(id, key, Some(""));
                if !u.keeps_live_name(id) { st.plan_names.push((id, plan)); }
                u.stage_predecoded(&mut slot);
                st.slots.push(slot);
                st.drop_plan_ns += crate::jit::wall_ns() - t0;
            }
            WorkerDecode::Detached(pk, at, resolved) => {
                // (found ahead, read-only, before the walk: probe_detached)
                let parent = match resolved { Some(parent) => parent, None => self.staged_fn_id(u, pk) };
                let key = match at { Some((file, expr)) => FnKey::Closure(file, expr, parent), None => FnKey::Plain(parent) };
                let mut slot = u.predecode_slot(id, key, None);
                u.stage_predecoded(&mut slot);
                let st = self.staged.as_mut().unwrap();
                st.detached += 1;
                st.slots.push(slot);
                self.cache().stats.ids_decoded += 1;
                jit_obs().inc_keys_decoded(1);
                return true;
            }
            WorkerDecode::Invalid => {
                std::sync::Arc::make_mut(c.image_ids.as_mut().unwrap()).slot[k] = NO_SLOT;
                c.stats.ids_failed += 1;
            }
            WorkerDecode::DeferSerial => return false,
        }
        c.stats.ids_decoded += 1;
        jit_obs().inc_keys_decoded(1);
        true
    }

    /// Decodes image key `k` (bytes `b`) and names its slot `id` with it: Some(false) when the
    /// key was another slot's already (name_slot), None when it does not decode (no lookup
    /// finds the slot then).
    fn name_image_slot(&mut self, u: &mut Unit, k: usize, id: u32, b: &[u8]) -> Option<bool> {
        self.cache().closed_body = None;
        match self.dec_fnkey(u, &mut D { b, p: 0 }, 0) {
            Some(key) => {
                // (a key naming a body still closed: named without opening it)
                let c = self.cache();
                let closed = c.closed_body.take();
                let name = if u.keeps_live_name(id) { None } else {
                    c.front_memo.as_ref().and_then(|m| m.slot_name(u, k as u32, &key, closed)).map(str::to_owned)
                        .or_else(|| super::closed_body_slot_name(u, &key, closed))
                };
                if let Some(st) = self.staged.as_mut() {
                    let mut slot = u.predecode_slot(id, key, name.as_deref());
                    u.stage_predecoded(&mut slot);
                    st.slots.push(slot);
                    Some(true)
                } else {
                    Some(u.name_slot_as(id, key, name.as_deref()))
                }
            }
            None => {
                if let Some(ids) = self.cache().image_ids.as_mut() {
                    std::sync::Arc::make_mut(ids).slot[k] = NO_SLOT;
                }
                None
            }
        }
    }

    /// Slot `id`'s identity, if it is a startup image slot whose key is still encoded: decoded
    /// now. On the owner thread.
    fn name_unnamed(&mut self, u: &mut Unit, id: u32) {
        if !is_unnamed(u, id) {
            return;
        }
        let Some(ids) = self.cache().image_ids.as_ref() else { return };
        let Some(k) = id.checked_sub(ids.first).and_then(|i| ids.pending.get(i as usize)).copied() else { return };
        let k = k as usize;
        if ids.slot[k] != id { return; }
        let staged = self.staged.is_some();
        if staged && self.try_staged_worker(u, k, id) { return; }

        let ids = self.cache().image_ids.as_ref().unwrap();
        let Some((lo, hi)) = ids.key_range(k) else { return };
        let arena = ids.pin_arena();
        let Some(b) = arena.as_slice().get(lo..hi) else { return };
        let t0 = (!staged).then(crate::jit::wall_ns);
        let outer = match self.staged.as_deref_mut() {
            Some(st) => { st.serial_depth += 1; (st.serial_depth == 1).then(crate::jit::wall_ns) }
            None => None,
        };
        let r = self.name_image_slot(u, k, id, b);
        if let Some(st) = self.staged.as_deref_mut() {
            st.serial_depth -= 1;
            if let Some(s0) = outer { st.serial.0 += 1; st.serial.1 += crate::jit::wall_ns() - s0; }
        }
        let c = self.cache();
        c.stats.ids_decoded += 1;
        jit_obs().inc_keys_decoded(1);
        c.stats.ids_failed += r.is_none() as u64;
        if let Some(t0) = t0 {
            c.stats.ids_dup += (r == Some(false)) as u64;
            c.stats.ids_ns += crate::jit::wall_ns() - t0;
        }
    }

}

/// Pin the store before leaving the owner. Decompression and validation use
/// only this mapping and the fingerprints, never slots or live code tables.
pub(crate) struct PrelinkSource {
    image: ManifestImage,
    fps: FxHashMap<u128, u128>,
    epoch: (u64, u64),
}

impl Cache {
    pub(crate) fn prelink_source(&self) -> Option<PrelinkSource> {
        let image = self.image.as_ref()?;
        let fps = self.crate_by_ident.iter().filter_map(|(&id, &k)| {
            if self.code_stale.get(k as usize).copied().unwrap_or(false) { return None; }
            Some((id, self.fp_now(k as usize)?))
        }).collect();
        Some(PrelinkSource { image: ManifestImage::pin(&image._store, image.bytes()), fps,
            epoch: (crate::jit::front_epoch(), crate::jit::patch_epoch()) })
    }
}

impl PrelinkSource {
    pub(crate) fn decode(self, boot: &mut Vec<u8>) -> impl FnOnce(&mut Unit, &mut dyn FnMut(&mut Unit, PrelinkBatch)) -> usize + '_ {
        let t0 = crate::jit::wall_ns();
        let img = self.image.bytes();
        let parsed = image_boot(img).and_then(|bytes| {
            *boot = bytes;
            parse_image(img, boot, self.image._store.clone(), |id, fp| self.fps.get(&id) == Some(&fp))
        });
        move |u, install| {
            let Some(cache) = u.cache.as_ref() else { return 0 };
            if self.epoch != (crate::jit::front_epoch(), crate::jit::patch_epoch())
                || !cache.image.as_ref().is_some_and(|im| std::ptr::eq(im.bytes(), self.image.bytes())) { return 0; }
            // SAFETY: this is the owner commit and the same mapping is still attached.
            unsafe { Linker::new(cache.get()).prelink(u, parsed, t0, install) }
        }
    }
}

#[cfg(test)]
pub(crate) unsafe fn prelink_unit(up: *mut Unit, install: &mut dyn FnMut(&mut Unit, PrelinkBatch)) -> usize {
    let Some(source) = (&*up).cache.as_ref().and_then(|c| c.prelink_source()) else { return 0 };
    source.decode(&mut Vec::new())(&mut *up, install)
}

#[cfg(test)]
impl super::Cache {
    pub(crate) fn corrupt_recorded_part(&mut self, u: &Unit, id: u32) {
        let key = self.slot_key(u, id).expect("the split host has a cache key");
        let (pack, _) = self.index_at(key).expect("the split host was recorded on disk");
        let store = &self.stores[pack as usize];
        let (kind, entry) = store.get_payload_checked(key).expect("intact entry before corruption");
        let unpacked = expand_code(&entry, &self.ident_views[pack as usize]).unwrap();
        let mut d = D { b: &unpacked, p: 0 };
        assert_eq!(d.u32(), Some(PENDING_VERSION));
        read_features(&mut d).unwrap();
        d.str().unwrap();
        skip_build_inputs(&mut d).unwrap();
        let code = d.bytes().unwrap();
        assert!(relax_backend::rir::split_unwind_info(code).part.is_some(), "the recorded O3 body has a part");

        let image = self.image.as_ref().expect("the split host has a mapped image");
        let boot = image_boot(image.bytes()).expect("the image's boot part decodes");
        let im = parse_image(image.bytes(), &boot, image._store.clone(), |_, _| true).unwrap();
        let slot = im.slots.iter().find(|s| s.entry == key).expect("the image contains the split host");
        let manifest_key = self.manifest_key(self.manifest_root.unwrap()).unwrap();
        let (manifest_kind, manifest) = image._store.get_mapped_checked(manifest_key).unwrap();
        // the host's text is in the boot part's code blob; its trailer, with the part, is in the
        // mapped tail, as the store maps it: corrupted there
        let text = &im.blob[slot.code.0..slot.code.0 + slot.code.1];
        let at = im.mapped_tail.as_ptr() as usize - manifest.as_ptr() as usize + slot.trailer.0;
        let end = at + (slot.trailer.1 - slot.trailer.0);
        assert_eq!([text, &manifest[at..end]].concat(), code, "the image holds the same recorded host and part");

        // P may not start at the host entry. Keep both store checksums valid so
        // prelink and the subsequent disk lookup each exercise trailer validation.
        for (path, key, kind, bytes, end) in [
            (&store.path, key, kind, unpacked.as_slice(), d.p),
            (&image._store.path, manifest_key, manifest_kind, manifest, end),
        ] {
            let mut payload = bytes.to_vec();
            payload[end - 8..end - 4].fill(0);
            crate::store::append(path, vec![NewEntry { key, kind, payload }], false).unwrap();
        }
    }

    /// The symbols slot `id`'s code names in the startup image, each linked as the prelink
    /// links it (img_sym; None: it did not link). None: the image has no such slot.
    pub(super) fn image_slot_syms(&mut self, u: &mut Unit, id: u32) -> Option<Vec<Option<relax_backend::rir::Sym>>> {
        let (img, store) = self.image.as_ref().map(|i| (i.bytes(), i._store.clone()))?;
        let boot = image_boot(img)?;
        let mut im = {
            let c = &*self;
            parse_image(img, &boot, store, |ident, fp| c.crate_by_ident.get(&ident).map_or(false, |&k| !c.code_stale.get(k as usize).copied().unwrap_or(false) && c.fp_now(k as usize) == Some(fp)))?
        };
        let want = self.slot_bytes(u, id)?;
        let rel = im.slots.iter().find(|s| im.keys.key(s.key as usize) == Some(&want[..]))?.rel;
        let mut linker = unsafe { Linker::new(self) };
        let mut rw = Vec::new();
        let mut out = Vec::new();
        for ri in (rel.0..rel.1).step_by(REL_SIZE) {
            let (_, _, t, ix) = im.rel_at(ri)?;
            if t == IMG_SYM {
                out.push(linker.img_sym(u, &mut im, ix, ri, &mut rw));
            }
        }
        Some(out)
    }

    /// The digests of the image slot, with its context keys mapped to this run's slots.
    pub(super) fn image_digest(&mut self, u: &Unit, id: u32) -> Option<std::sync::Arc<crate::gate::CodeDigest>> {
        let (img, store) = self.image.as_ref().map(|i| (i.bytes(), i._store.clone()))?;
        let boot = image_boot(img)?;
        let im = {
            let c = &*self;
            parse_image(img, &boot, store, |ident, fp| c.crate_by_ident.get(&ident).map_or(false, |&k| !c.code_stale.get(k as usize).copied().unwrap_or(false) && c.fp_now(k as usize) == Some(fp)))?
        };
        let want = self.slot_bytes(u, id)?;
        let s = im.slots.iter().find(|s| im.keys.key(s.key as usize) == Some(&want[..]))?;
        let slots: Vec<Option<u32>> = im.flat[s.inl.0..s.inl.1]
            .iter()
            .map(|&k| (0..u.fns.len() as u32).find(|&x| im.keys.key(k as usize).is_some_and(|b| self.slot_bytes(u, x).as_deref() == Some(b))))
            .collect();
        crate::gate::decode(&im.bytes[s.gate.0..s.gate.1], id, &|i| slots.get(i as usize).copied().flatten())
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::{data_align_ok, drel_in_object};

    #[test]
    fn image_alignment_and_data_relocations_are_bounded() {
        assert!(data_align_ok(1) && data_align_ok(8) && data_align_ok(4096));
        assert!(!data_align_ok(0) && !data_align_ok(3) && !data_align_ok(8192) && !data_align_ok(1 << 63));
        assert!(drel_in_object(0, 8) && drel_in_object(8, 16));
        assert!(!drel_in_object(1, 8) && !drel_in_object(9, 16) && !drel_in_object(usize::MAX - 3, usize::MAX));
    }
}

#[cfg(test)]
mod tests {
    use super::super::data_tests::{image_test_slot, image_test_start, open_test_cache, CACHE_UNIT};
    use super::*;

    const MEMO_SOURCE: &str = "#![no_std]
pub struct Example<T>(T);
impl<T> Example<T> { pub fn method<U>() {} }
pub trait Sample { fn trait_method(); }
impl Sample for Example<u32> { fn trait_method() {} }
pub fn owner() { let _ = || 7; }
pub fn nested_owner() { let _ = || 11; }
pub fn wide<T>() {}
";

    fn memo_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("relax-front-memo-{}-{}", std::process::id(), crate::clock::wall_ns()));
        pack::ensure_private_dir(&dir).unwrap();
        pack::ensure_private_dir(&dir.join("cache")).unwrap();
        std::fs::write(dir.join("app.rs"), MEMO_SOURCE).unwrap();
        std::fs::write(dir.join("dep.rs"), "#![no_std] pub fn untouched() {} pub fn shaped(_: [u8; {3 + 2}]) {}").unwrap();
        dir
    }

    fn memo_unit(dir: &std::path::Path) -> (Box<Unit>, u32) {
        let mut session = crate::Session::default();
        session.options.tier1 = false;
        session.options.tyck_ahead = false;
        let sess = std::sync::Arc::new(session);
        let mut prog = crate::program::Program::new(&sess);
        prog.record_front = true;
        prog.front_sink = Some(FrontSink::for_dir(&dir.join("cache")));
        let cfg = crate::cfg::CfgSet::host(&sess, &[]);
        let dep = prog.load_crate("dep", dir.join("dep.rs").to_str().unwrap(), 2021, cfg.clone(), vec![]).unwrap();
        let deps = vec![(prog.syms.intern("dep"), dep)];
        let app = prog.load_crate("app", dir.join("app.rs").to_str().unwrap(), 2021, cfg, deps).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(prog.files.iter().all(|p| p.image.is_some()), "the fixture needs mapped files");
        (Unit::new(prog, tcx, 0), app)
    }

    fn restore_memo_files(writer: &Unit, reader: &mut Unit, dir: &std::path::Path, include: impl Fn(usize) -> bool) {
        // A fresh parse of the same text can emit a different image. Restore the
        // actual writer mappings, as the collected-graph opener does at warm boot.
        for (_, i, encoded) in &writer.prog.front_files {
            if !include(*i) { continue; }
            let loc = writer.prog.files[*i].image.as_ref().unwrap();
            let (loc, bytes) = front_run::resolve(&dir.join("cache"), &front_run::encode_ref(loc), true).unwrap();
            let mut meta = crate::crate_image::decode(encoded).unwrap();
            let mut pf = crate::front::restore_certified(&mut meta, bytes).unwrap();
            pf.image = Some(loc);
            if let Some(part) = writer.prog.files[*i].part.get() {
                let loc = part.image.as_ref().unwrap();
                let (loc, bytes) = front_run::resolve(&dir.join("cache"), &front_run::encode_ref(loc), true).unwrap();
                assert!(crate::front::apply_part(&meta.path, &mut pf, bytes, &reader.prog.crates[reader.prog.file_crate[*i] as usize].cfg, true));
                pf.part.get_mut().unwrap().image = Some(loc);
            }
            reader.prog.files[*i] = std::sync::Arc::new(pf);
        }
    }

    fn memo_def(u: &Unit, name: &str) -> DefId {
        (0..u.prog.defs.len() as u32).map(DefId).find(|&d| u.prog.name(d) == name &&
            (name != "trait_method" || u.prog.def(u.prog.def(d).parent).kind == DefKind::Impl)).unwrap()
    }

    // Real sites, both forms of closure key and two impl paths. The wide variant
    // feeds the production parallel decoder. The small variant takes its serial path.
    fn write_memo_image(u: &Unit, root: u32, dir: &std::path::Path, wide: bool) -> Vec<u32> {
        let owner = memo_def(u, "owner");
        let file = u.prog.def(owner).file;
        let expr = crate::program::closure_exprs(&u.prog, owner)[0];
        let parent = u.fn_id(FnKey::Inst(owner, vec![]));
        let ty = u.tcx.tys.u32_;
        let method = u.fn_id(FnKey::Inst(memo_def(u, "method"), vec![ty, ty]));
        let tr = u.fn_id(FnKey::Inst(memo_def(u, "trait_method"), vec![]));
        let dep = image_test_slot(u, "untouched");
        let mut order = vec![method, tr, parent, dep, u.fn_id(FnKey::Closure(file, expr, parent))];
        // An anonymous parent has no owner item: its closure is encoded by file and expression.
        let glue = u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, ty));
        order.extend([glue, u.fn_id(FnKey::Closure(file, expr, glue))]);
        // This closure exists only inside a shim's type argument. Its stable name
        // and owner-local identity both consult the file when the memo misses.
        use crate::types::{ClosureArgs, FnHeader, List, RegionArgsId};
        let tys = &u.tcx.tys;
        let nested = memo_def(u, "nested_owner");
        let nested_expr = crate::program::closure_exprs(&u.prog, nested)[0];
        let closure = tys.intern(TyKind::Closure(file, nested_expr, ClosureArgs {
            parent_args: tys.intern(TyKind::FnDef(nested, List::EMPTY, RegionArgsId::EMPTY)),
            closure_kind_ty: tys.prim(crate::program::Prim::I8),
            closure_sig_as_fn_ptr_ty: tys.intern(TyKind::FnPtr(List::EMPTY, tys.u32_, FnHeader::RUST, 0)),
            tupled_upvars_ty: tys.unit,
        }));
        let dep_file = u.prog.def(memo_def(u, "untouched")).file;
        let anon = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| {
            let item = u.prog.def(d);
            item.file == dep_file && item.kind == DefKind::AnonConst
        }).unwrap();
        use crate::consts::{AliasConst, AliasConstKind, ConstKind, IsRigid};
        let len = tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst::new(tys, AliasConstKind::Anon { def_id: anon }, &[])));
        order.push(u.fn_id(FnKey::Shim(crate::jit::ShimInstance {
            kind: relax_types::instance::ShimKind::Reify(owner, None),
            args: vec![tys.intern(TyKind::Array(closure, len))],
        })));
        if wide {
            let def = memo_def(u, "wide");
            for len in 0..256 {
                let t = u.tcx.tys.intern(TyKind::Array(ty, u.tcx.tys.const_usize(len)));
                order.push(u.fn_id(FnKey::Inst(def, vec![t])));
            }
        }
        let mut c = open_test_cache(u, dir);
        let sym = u.site_sym(file, MEMO_SOURCE.find("method").unwrap() as u32, "memo site");
        let reloc = RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Sym(sym) };
        for &id in &order {
            c.record(u, id, &[0; 8], if id == method { std::slice::from_ref(&reloc) } else { &[] }, &[], 1);
        }
        assert!(c.record_manifest(u, root, &order, order.len(), &|| false));
        c.flush().unwrap();
        order
    }

    fn read_memo(u: &Unit, root: u32, dir: &std::path::Path) -> (FrontMemo, Vec<Vec<u8>>) {
        let mut c = Cache::open_in_collected_with_manifest(u, Mode::ReadOnly, dir.to_owned(), None, root).unwrap();
        assert!(c.manifest_prefetch.is_some(), "open issued the root manifest checksum");
        c.load_manifest(root);
        assert!(c.manifest_prefetch.is_none());
        let img = c.image.as_ref().unwrap();
        let boot = image_boot(img.bytes()).unwrap();
        let im = parse_image(img.bytes(), &boot, img._store.clone(), |_, _| true).unwrap();
        let keys = (0..im.keys.len()).map(|i| im.keys.key(i).unwrap().to_vec()).collect();
        c.ensure_file_ids(u);
        let mut memo = im.memo;
        memo.bind(u, &c.file_ids);
        (memo, keys)
    }

    #[test]
    fn front_memo_answers_equal_recomputation() {
        isolated_test!(front_memo_answers_equal_recomputation);
        let dir = memo_dir();
        let (u, root) = memo_unit(&dir);
        let order = write_memo_image(&u, root, &dir, false);
        let (m, keys) = read_memo(&u, root, &dir);
        let mut c = open_test_cache(&u, &dir);
        assert_eq!(m.names.len(), 3, "both impl paths and the shim over a closure");
        for row in &m.names {
            let k = row.key;
            let id = order.iter().find(|&&id| c.slot_bytes(&u, id).as_ref() == Some(&keys[k as usize])).unwrap();
            let key = u.fns[*id as usize].key();
            assert_eq!(m.name(&u, k), Some(crate::lower::fn_name(&u, key).as_str()));
            if matches!(key, FnKey::Shim(_)) {
                assert_eq!(row.seal_n, 2, "closure and anonymous array length come from different files");
            }
        }
        assert_eq!(m.sites.len(), 1);
        for &(k, s, _, _) in &m.sites {
            let f = m.files[s as usize].unwrap();
            let (l, c) = u.prog.files[f as usize].location(MEMO_SOURCE.find("method").unwrap() as u32);
            assert_eq!(m.site(&u, k, f), Some((l as u32, c as u32)));
        }
        assert!(!m.fps.is_empty() && !m.text_only.is_empty() && !m.ordinals.is_empty());
        for &(s, x) in m.fps.keys() {
            let f = m.files[s as usize].unwrap();
            assert_eq!(m.text_fp(&u, f, x), closure_text_fp(&u, f, x));
        }
        for &(s, x) in m.text_only.keys() {
            let f = m.files[s as usize].unwrap();
            assert_eq!(m.text_only_fp(&u, f, x), closure_text_only_fp(&u, f, x));
        }
        for (&(s, item), ords) in &m.ordinals {
            let f = m.files[s as usize].unwrap();
            assert_eq!(&**ords, crate::program::closure_exprs_at(&u.prog, f, crate::ast::ItemId(item)));
        }
        for (&(s, item), &n) in &m.counts {
            let f = m.files[s as usize].unwrap();
            let d = (0..u.prog.defs.len() as u32).map(DefId).find(|&d| {
                let d = u.prog.def(d); d.file == f && d.item.0 == item && matches!(d.kind, DefKind::Fn | DefKind::AssocFn)
            }).unwrap();
            assert_eq!(Some(n), u.tcx.fn_generic_count(&u.prog, d));
        }
        assert_eq!(m.generics(&u, memo_def(&u, "method")), Some(2));
        // A kept/inlined key may have no live slot. Its facts still come from this
        // run's definitions, closure bodies and type arguments.
        let mut tab = ImageTables::default();
        for b in keys { tab.keys.id(&b); }
        let disk = FrontMemo::record(&mut c, &u, &tab, &Default::default(), &|| false).unwrap();
        assert_eq!(disk.counts, m.counts);
        assert_eq!(disk.fps, m.fps);
        assert_eq!(disk.ordinals, m.ordinals);
        assert_eq!(disk.name_text, m.name_text);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn front_memo_refuses_changed_file() {
        isolated_test!(front_memo_refuses_changed_file);
        let dir = memo_dir();
        let (old, root) = memo_unit(&dir);
        write_memo_image(&old, root, &dir, false);
        let (mut m, _) = read_memo(&old, root, &dir);
        std::fs::write(dir.join("app.rs"), MEMO_SOURCE.replace("method<U>", "method<U,V>")).unwrap();
        let (mut new, _) = memo_unit(&dir);
        let dep = new.prog.def(memo_def(&new, "untouched")).file;
        restore_memo_files(&old, &mut new, &dir, |i| i == dep as usize);
        let mut c = open_test_cache(&new, &dir);
        c.ensure_file_ids(&new);
        m.bind(&new, &c.file_ids);
        let method = memo_def(&new, "method");
        assert_eq!(m.generics(&new, method), None);
        assert_eq!(m.generics(&new, memo_def(&new, "untouched")), Some(0));
        c.front_memo = Some(m);
        assert_eq!(c.fn_generic_count(&new, method), Some(3));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn lazy_memo_file(u: &mut Unit, file: u32, dir: &std::path::Path) {
        use crate::parser::ImageSink;
        let path = &u.prog.file_paths[file as usize];
        let cfg = &u.prog.crates[u.prog.file_crate[file as usize] as usize].cfg;
        let ctx = std::rc::Rc::new(crate::builtins::FileCtx::new("app", path, "app", cfg));
        let scope = crate::macros::MacroScope::new(u.prog.macros.clone());
        let (mut pf, _) = crate::parser::parse_owned_ctx(&u.session, std::fs::read(path).unwrap(),
            None, 2021, Some(scope), "app", Some(ctx), true).unwrap();
        let sink = FrontSink::for_dir(&dir.join("cache"));
        sink.file(path, &mut pf).unwrap();
        pf.sink = Some(sink);
        assert!(pf.lazy.is_some() && pf.part.get().is_none());
        u.prog.files[file as usize] = std::sync::Arc::new(pf);
    }

    #[test]
    fn front_memo_refuses_same_text_other_numbering() {
        isolated_test!(front_memo_refuses_same_text_other_numbering);
        let dir = memo_dir();
        let (mut u, root) = memo_unit(&dir);
        write_memo_image(&u, root, &dir, false);
        let (mut m, _) = read_memo(&u, root, &dir);
        let file = u.prog.def(memo_def(&u, "owner")).file;
        let old = &u.prog.files[file as usize];
        let path = u.prog.file_paths[file as usize].clone();
        let (text, numbering) = (old.source_hash(&path), old.numbering());
        lazy_memo_file(&mut u, file, &dir);
        assert_eq!(u.prog.files[file as usize].source_hash(&path), text);
        assert_ne!(u.prog.files[file as usize].numbering(), numbering);
        let mut c = open_test_cache(&u, &dir);
        c.ensure_file_ids(&u);
        assert!(!c.file_ids.contains_key(&m.seals[m.sealed[file as usize].unwrap() as usize].ident));
        m.bind(&u, &c.file_ids);
        assert!(m.same(&u, file).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn front_memo_refuses_part_mismatch() {
        isolated_test!(front_memo_refuses_part_mismatch);
        let dir = memo_dir();
        let (mut u, _) = memo_unit(&dir);
        let owner = memo_def(&u, "owner");
        let file = u.prog.def(owner).file;
        lazy_memo_file(&mut u, file, &dir);
        let mut c = open_test_cache(&u, &dir);
        c.ensure_file_ids(&u);
        let mut before = FrontMemo { sealed: vec![None; u.prog.files.len()], ..Default::default() };
        let empty = before.record_seal(&mut c, &u, file).unwrap();
        assert_eq!(before.seals[empty as usize].part, 0);
        // Exercise an ordinal row on the unopened version; the real fallback opens the body.
        before.ordinals.insert((empty, u.prog.def(owner).item.0), Vec::new().into());
        before.bind(&u, &c.file_ids);
        assert_eq!(before.ords(&u, owner, file).unwrap().len(), 0);
        let exprs = crate::program::closure_exprs(&u.prog, owner);
        assert_eq!(exprs.len(), 1);
        assert!(before.ords(&u, owner, file).is_none());
        c.front_memo = Some(before);
        assert_eq!(c.item_closures(&u, owner, file).unwrap().as_ref(), exprs);
        let mut after = FrontMemo { sealed: vec![None; u.prog.files.len()], ..Default::default() };
        let s = after.record_seal(&mut c, &u, file).unwrap();
        after.bind(&u, &c.file_ids);
        assert_ne!(after.seals[s as usize].part, 0);
        assert_eq!(after.same(&u, file), Some(s));
        for zero_key in [true, false] {
            let pf = std::sync::Arc::get_mut(&mut u.prog.files[file as usize]).unwrap();
            let image = &mut pf.part.get_mut().unwrap().image;
            if zero_key {
                image.as_mut().unwrap().key = 0;
            } else {
                *image = None;
            }
            assert_eq!(part_seal_key(pf), None, "published part without a usable image key");
            let mut fresh = FrontMemo { sealed: vec![None; u.prog.files.len()], ..Default::default() };
            assert_eq!(fresh.record_seal(&mut c, &u, file), None, "recording needs a content proof");
            assert!(fresh.seals.is_empty());
            assert!(after.same(&u, file).is_none(), "the old mapped seal must miss");
            assert!(c.front_memo.as_ref().unwrap().ords(&u, owner, file).is_none(), "the absent-part seal must miss");
            c.closure_ords.clear();
            assert_eq!(c.item_closures(&u, owner, file).unwrap().as_ref(), exprs);
        }
        lazy_memo_file(&mut u, file, &dir);
        assert!(after.same(&u, file).is_none(), "published to absent");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn front_memo_ignores_edit_versions() {
        isolated_test!(front_memo_ignores_edit_versions);
        let dir = memo_dir();
        let (mut u, root) = memo_unit(&dir);
        write_memo_image(&u, root, &dir, false);
        let (mut m, _) = read_memo(&u, root, &dir);
        let (&(s, expr), &fp) = m.fps.iter().next().unwrap();
        let old = m.files[s as usize].unwrap();
        let path = u.prog.file_paths[old as usize].clone();
        let v = u.prog.parse_version(old, &path, MEMO_SOURCE.replace("|| 7", "|| 8").into_bytes()).unwrap();
        let pairs = (0..u.prog.files[old as usize].ast.items.len() as u32).map(|i| (i, i)).collect::<Vec<_>>();
        let edited = u.prog.commit_body_version(v, &pairs).unwrap();
        let mut c = open_test_cache(&u, &dir);
        c.ensure_file_ids(&u);
        m.bind(&u, &c.file_ids);
        assert_eq!(m.text_fp(&u, old, expr), Some(fp));
        assert_eq!(closure_text_fp(&u, old, expr), Some(fp));
        assert!(u.prog.is_edit_version(edited) && m.same(&u, edited).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prelink_sealed_image_asks_front_nothing() {
        isolated_test!(prelink_sealed_image_asks_front_nothing);
        let dir = memo_dir();
        let (writer, root) = memo_unit(&dir);
        let order = write_memo_image(&writer, root, &dir, true);
        for sealed in [false, true] {
            let (mut reader, _) = memo_unit(&dir);
            restore_memo_files(&writer, &mut reader, &dir, |_| true);
            if !sealed {
                // Keep the bytes identical and remove their proofs. The same
                // prelink must now exercise every instrumented fallback.
                for f in &mut reader.prog.files { std::sync::Arc::get_mut(f).unwrap().image = None; }
            }
            let mut c = open_test_cache(&reader, &dir);
            c.load_manifest(root);
            reader.set_cache(c);
            assert!(reader.prog.files.iter().all(|f| f.line_starts.get().is_none()));
            for count in &FRONT_READS { count.store(0, std::sync::atomic::Ordering::Relaxed); }
            let placed = unsafe { prelink_unit(&mut *reader, &mut |_, _| {}) };
            assert_eq!(placed, order.len(), "all slots reach installation");
            let reads = FRONT_READS.each_ref().map(|n| n.load(std::sync::atomic::Ordering::Relaxed));
            let m = reader.cache.as_ref().unwrap().front_memo.as_ref().unwrap();
            for i in 0..reader.prog.files.len() {
                assert_eq!(m.same(&reader, i as u32).is_some(), sealed, "seal for fixture file {i}");
            }
            if sealed {
                assert_eq!(reads, [0; 5], "impl, location, fingerprint, ordinals and generic-count reads");
                assert!(reader.prog.files.iter().all(|f| f.line_starts.get().is_none()));
            } else {
                assert!(reads.iter().all(|&n| n > 0), "unsealed fallback counts: {reads:?}");
                assert!(reader.prog.files.iter().any(|f| f.line_starts.get().is_some()));
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forced_image_captures_startup_tier_upgrades() {
        isolated_test!(forced_image_captures_startup_tier_upgrades);
        let dir = memo_dir();
        let (writer, root) = memo_unit(&dir);
        let order = write_memo_image(&writer, root, &dir, true);
        let (mut reader, _) = memo_unit(&dir);
        restore_memo_files(&writer, &mut reader, &dir, |_| true);
        let mut c = open_test_cache(&reader, &dir);
        c.load_manifest(root);
        reader.set_cache(c);
        assert_eq!(unsafe { prelink_unit(&mut *reader, &mut |_, _| {}) }, order.len());
        let mut c = reader.cache.take().unwrap();
        let ids = c.image_ids.as_ref().unwrap();
        let order: Vec<_> = c.manifest.iter().map(|b| ids.slot_of(b).unwrap()).collect();
        // One real replacement is below the ordinary 2% rebuild threshold.
        let id = order[0];
        let key = c.slot_bytes(&reader, id).unwrap();
        assert_eq!(c.startup_tier_upgrades(), 0);
        c.record_o2(&reader, id, &[0; 8], &[], &[], 1);
        c.record_o2(&reader, id, &[0; 8], &[], &[], 1);
        assert_eq!(c.startup_tier_upgrades(), 1);
        assert!(!c.image_needs_rebuild());
        c.force_image_rebuild();
        assert!(c.record_manifest(&reader, root, &order, order.len(), &|| false));
        c.flush().unwrap();
        assert_eq!(c.startup_tier_upgrades(), 0, "the running host already sealed this promotion");

        let (mut next, _) = memo_unit(&dir);
        restore_memo_files(&writer, &mut next, &dir, |_| true);
        let mut c = open_test_cache(&next, &dir);
        c.load_manifest(root);
        next.set_cache(c);
        let mut promoted = Vec::new();
        let placed = unsafe { prelink_unit(&mut *next, &mut |_, batch| {
            promoted.extend(batch.slots.iter().filter(|s| s.o2).map(|s| s.id));
        }) };
        let c = next.cache.as_ref().unwrap();
        assert_eq!(placed, order.len());
        assert_eq!(promoted, vec![c.image_ids.as_ref().unwrap().slot_of(&key).unwrap()]);
        assert_eq!(c.startup_tier_upgrades(), 0, "the new image converged");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn v2_image_refused_heals_to_v3() {
        isolated_test!(v2_image_refused_heals_to_v3);
        let dir = memo_dir();
        let (u, root) = memo_unit(&dir);
        let order = write_memo_image(&u, root, &dir, false);
        let mut c = open_test_cache(&u, &dir);
        c.load_manifest(root);
        let image = c.image.as_ref().unwrap();
        let key = c.manifest_key(root).unwrap();
        let (_, payload) = image._store.get_mapped_checked(key).unwrap();
        let at = image.bytes().as_ptr() as usize - payload.as_ptr() as usize - 4;
        let mut old = payload.to_vec();
        assert_eq!(old[at..at + 4], IMAGE_MAGIC_SPLIT_V3.to_le_bytes());
        old[at..at + 4].copy_from_slice(&0x3249_4c50u32.to_le_bytes());
        crate::store::append(&image._store.path, vec![NewEntry { key, kind: KIND_MANIFEST, payload: old }], false).unwrap();
        drop(c);
        let mut c = open_test_cache(&u, &dir);
        c.load_manifest(root);
        assert!(c.has_startup_manifest() && c.image.is_none() && c.image_rewrite);
        assert!(c.record_manifest(&u, root, &order, order.len(), &|| false));
        c.flush().unwrap();
        let (m, _) = read_memo(&u, root, &dir);
        assert!(m.generics(&u, memo_def(&u, "method")).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn record_manifest_and_tail_prune_replaced_dead_twins() {
        isolated_test!(record_manifest_and_tail_prune_replaced_dead_twins);
        crate::borrowck::lazy::disable_gandalf();
        let (u, ids) = crate::jit::tests::unit_of("manifest_twins",
            "#![no_std] pub fn base() {} pub fn missing() {} pub fn tail() {} pub fn low() {}",
            &["base", "missing", "tail", "low"], false);
        let [base, missing, tail, low] = ids[..] else { unreachable!() };
        let dir = std::env::temp_dir().join(format!("relax-manifest-twins-{}", std::process::id()));
        crate::owner::call(crate::owner::Class::Program, || {
            let (twin, kept, tail_twin, hot) = (u.plain_twin(base), u.plain_twin(missing), u.plain_twin(tail), u.plain_twin(low));
            let root = dir.join("pruned");
            std::fs::create_dir_all(&root).unwrap();
            let mut c = open_test_cache(&u, &root);
            for id in [base, twin, kept, tail, tail_twin] { c.record(&u, id, &[0; 8], &[], &[], 1); }
            assert!(c.record_manifest(&u, 0, &[twin, kept, base], 2, &|| false));
            assert_eq!(c.image_built.as_ref().unwrap().1, 2);
            let twin_hash = super::super::identity_hash(&c.slot_bytes(&u, twin).unwrap());
            assert!(c.written_ids.as_ref().unwrap().contains(&twin_hash));
            assert!(c.record_tail(&u, 0, &[twin, kept, tail_twin, tail], &|| false));
            c.flush().unwrap();
            let mut loaded = open_test_cache(&u, &root);
            loaded.load_manifest(0);
            let expected: Vec<_> = [base, kept, tail].iter().map(|&id| c.slot_bytes(&u, id).unwrap()).collect();
            assert_eq!(loaded.manifest.iter().collect::<Vec<_>>(), expected, "the base takes the twin's position, each identity once");
            assert_eq!((loaded.manifest_present, loaded.manifest_present_cached, loaded.manifest_main), (2, 2, 2));

            // A lower-tier base can be placed independently, before the O3 twin ever runs.
            for session_tail in [false, true] {
                let root = dir.join(if session_tail { "hot-tail" } else { "hot-manifest" });
                std::fs::create_dir_all(&root).unwrap();
                let mut c = open_test_cache(&u, &root);
                let mut baseline = c.defer_record_as(&u, low, &[0; 8], &[], &[], 1, super::super::RecKind::O1Up, None).unwrap();
                baseline.baseline = true;
                c.record_pending(&u, &baseline);
                let mut code = vec![0; 8];
                for w in relax_backend::rir::unwind_info_words(&[], &[], &[], 16) { code.extend_from_slice(&w.to_le_bytes()); }
                let digest = crate::gate::CodeDigest { own: crate::gate::Dg::Unknown, ctx: Box::default() };
                let record = c.defer_record_o3(&u, hot, &code, &[], &[], 1, &[], &[], std::sync::Arc::new(digest)).unwrap();
                c.record_pending(&u, &record);
                let order = [low, hot];
                let main = if session_tail { 1 } else { 2 };
                assert!(c.record_manifest(&u, 0, &order[..main], 1, &|| false));
                let (_, n, bits) = c.image_built.as_ref().unwrap();
                assert!(*n == 1 && has_bit(bits, low) && !has_bit(bits, hot));
                if session_tail { assert!(c.record_tail(&u, 0, &order, &|| false)); }
                c.flush().unwrap();
                let mut loaded = open_test_cache(&u, &root);
                loaded.load_manifest(0);
                assert_eq!((loaded.manifest_present, loaded.manifest_main), (1, main));
                assert_eq!(loaded.manifest.iter().collect::<Vec<_>>(), [c.slot_bytes(&u, low).unwrap(), c.slot_bytes(&u, hot).unwrap()].to_vec());
                let key = c.slot_key(&u, hot).unwrap();
                assert_ne!(key, 0);
                assert_eq!(loaded.manifest_old_keys[1], key);
                assert_eq!(loaded.entry_tier(key), Some(TIER_O3));
            }
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resumed_image_follows_replacement_call_edges() {
        isolated_test!(resumed_image_follows_replacement_call_edges);
        // Sixteen roots allow a yield during placement, just before the last caller.
        let names: Vec<_> = (0..19).map(|i| format!("f{i}")).collect();
        let source = format!("#![no_std] {}", names.iter().map(|n| format!("pub fn {n}() {{}}")).collect::<String>());
        let (mut u, ids) = crate::jit::tests::unit_of("resume_edges", &source, &names.iter().map(String::as_str).collect::<Vec<_>>(), false);
        let (roots, rest) = ids.split_at(16);
        let [helper, leaf, cold] = *rest else { unreachable!() };
        let dir = memo_dir();
        for phase in 1..=4 {
            let (resumed, fresh, restarts) = crate::owner::call(crate::owner::Class::Program, || {
                let caller = if phase == 1 { roots[0] } else { roots[15] };
                for id in [helper, leaf] {
                    crate::jit::insert_inlined_into(&mut u, id, caller);
                }
                let mut c = open_test_cache(&u, &dir);
                for &id in roots { c.record(&u, id, &[0; 8], &[], &[], 1); }
                // Yield after scanning this caller's edges and before placing its code.
                for check in 1.. {
                    c.discard_image_resume();
                    let n = std::cell::Cell::new(0);
                    assert!(c.build_image(&u, roots, &|| {
                        n.set(n.get() + 1);
                        n.get() == check
                    }).is_err(), "missed yield in phase {phase}");
                    if c.image_resume.as_ref().is_some_and(|r| r.phase == phase && (phase != 1 || r.at > 0)) { break; }
                }
                let edge = |at, target| RelocAt { at, kind: RelocKind::Pool64, target };
                c.record(&u, leaf, &[0; 8], &[], &[], 1);
                c.record(&u, cold, &[0; 8], &[], &[], 1);
                c.record(&u, helper, &[0; 8], &[edge(0, Reloc::Call(leaf))], &[], 1);
                c.record_o2(&u, caller, &[0; 16], &[edge(0, Reloc::Body(helper)), edge(8, Reloc::Call(cold))], &[], 1);
                let resumed = c.build_image(&u, roots, &|| false).unwrap().0.unwrap();
                let fresh = c.build_image(&u, roots, &|| false).unwrap().0.unwrap();
                (resumed, fresh, c.image_starts_over)
            });
            assert!(has_bit(&fresh.2, helper) && has_bit(&fresh.2, leaf) && !has_bit(&fresh.2, cold));
            assert_eq!(resumed.2, fresh.2, "phase {phase}: follow the new edges transitively");
            assert!(resumed.0 == fresh.0, "phase {phase}: image bytes differ");
            assert_eq!(restarts, 0, "phase {phase}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn add_called_includes_reached_standalone_entry_and_reloc_body() {
        isolated_test!(add_called_includes_reached_standalone_entry_and_reloc_body);
        let (mut u, ids) = crate::jit::tests::unit_of("standalone_edges",
            "#![no_std] pub fn caller() {} pub fn helper() {} pub fn cold() {} pub fn colder() {}", &["caller", "helper", "cold", "colder"], false);
        let [caller, helper, cold, colder] = ids[..] else { unreachable!() };
        let root = std::env::temp_dir().join(format!("relax-standalone-edges-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        crate::owner::call(crate::owner::Class::Program, || {
            let glue = u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, u.tcx.tys.unit));
            let cold_glue = u.fn_id(FnKey::Glue(crate::jit::GLUE_CLONE, u.tcx.tys.bool_));
            assert_ne!(glue, cold_glue, "the call and slot reference name distinct glue slots");
            crate::jit::insert_inlined_into(&mut u, helper, caller);
            let mut c = open_test_cache(&u, &root);
            let targets = [Reloc::Body(helper), Reloc::Call(glue), Reloc::Slot(cold_glue), Reloc::Call(cold)];
            let edges: Vec<_> = targets.iter().enumerate().map(|(i, &target)| RelocAt {
                at: i as u32 * 8, kind: RelocKind::Pool64, target,
            }).collect();
            c.record(&u, caller, &[0; 32], &edges, &[], 1);
            let deeper = [RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Call(colder) }];
            for (id, edges) in [(helper, &[][..]), (glue, &[]), (cold_glue, &[]), (cold, &deeper), (colder, &[])] {
                assert!(!u.fns[id as usize].is_compiled());
                c.record(&u, id, &[0; 8], edges, &[], 1);
            }
            let (_, _, placed) = c.build_image(&u, &[caller], &|| false).unwrap().0.unwrap();
            assert!(has_bit(&placed, helper), "a direct body reference reaches the inlined helper");
            assert!(has_bit(&placed, glue), "a call reaches its drop glue");
            assert!(!has_bit(&placed, cold_glue), "a slot reference to glue stays lazy");
            assert!(!has_bit(&placed, cold), "an unreached call stays lazy");

            // An embedded run's snapshot has no front to make a call's code with.
            struct Sink;
            impl crate::cache::pool_live::LiveSink for Sink {
                fn take(self: std::sync::Arc<Self>, _: &mut Cache) -> Option<crate::cache::pool_live::StoreLive> { None }
                fn adopt(&self, _: &mut Cache) {}
            }
            c.live.sink = Some(std::sync::Arc::new(Sink));
            let (_, _, placed) = c.build_image(&u, &[caller], &|| false).unwrap().0.unwrap();
            assert!(has_bit(&placed, cold) && has_bit(&placed, cold_glue), "its image has all its code calls");
            assert!(!has_bit(&placed, colder), "but not what only those call");
            crate::jit::MARGIN_SLOTS.store(0, Ordering::Relaxed);
            let (_, _, placed) = c.build_image(&u, &[caller], &|| false).unwrap().0.unwrap();
            assert!(has_bit(&placed, helper) && !has_bit(&placed, cold), "nor more than there is memory for");
            crate::jit::MARGIN_SLOTS.store(usize::MAX, Ordering::Relaxed);
            crate::jit::note_walked(&u, &[cold]);
            u.fns[cold as usize].set_compiled(true);
            let (_, _, placed) = c.build_image(&u, &[caller], &|| false).unwrap().0.unwrap();
            assert!(has_bit(&placed, cold) && !has_bit(&placed, colder), "a walk of the program that built it called nothing");
            u.fns[cold as usize].set_first_by_call(true, Ordering::Release);
            let (_, _, placed) = c.build_image(&u, &[caller], &|| false).unwrap().0.unwrap();
            assert!(has_bit(&placed, colder), "a call did");
            u.fns[cold as usize].set_compiled(false);
            c.live.sink = None;

            assert!(c.record_manifest(&u, 0, &[caller], 1, &|| false), "record the earlier, wider image");
            c.flush().unwrap();
            let mut c = open_test_cache(&u, &root);
            c.load_manifest(0);
            u.cache = Some(Box::new(CacheCell::new(c)));
            assert_eq!(unsafe { prelink_unit(&mut *u, &mut |_, _| {}) }, 3, "the prior image prelinks caller, helper and glue");
            let mut c = u.cache.take().unwrap();
            // The prelinked glue first ran after present. Cold was first compiled then.
            // Both are now compiled, and the caller has a relocation to each.
            for id in [caller, helper, glue, cold] { u.fns[id as usize].set_compiled(true); }
            u.start_order = vec![caller, glue, helper, cold];
            crate::jit::with_test_present(&u, 3, &[caller, glue, helper], &[glue], |order, present| {
                assert_eq!((&order[..], present), (&[caller, helper, glue, cold][..], 2), "the two late calls enter the tail in order");
                // (the steady-state set stays whole: a slot first called after the present is
                // reach evidence too, so the next start links it ahead instead of lazily on main)
                let (_, _, reached) = c.build_image(&u, &[caller], &|| false).unwrap().0.unwrap();
                assert!(has_bit(&reached, helper), "add_called follows the pre-present helper");
                assert!(has_bit(&reached, cold), "add_called keeps a call first compiled after the present");
                assert!(c.record_manifest(&u, 0, &order, present, &|| false), "record the presenting run");
                let (_, n, bits) = c.image_built.as_ref().expect("the changed startup rebuilds the blocking image");
                assert!(has_bit(bits, caller) && has_bit(bits, helper) && has_bit(bits, cold),
                    "the image keeps the pre-present bodies and the post-present call ({n} slots)");
                c.flush().unwrap();
                let mut loaded = open_test_cache(&u, &root);
                loaded.load_manifest(0);
                let tail: Vec<_> = [glue, cold].map(|id| c.slot_bytes(&u, id).unwrap()).into();
                assert_eq!(loaded.manifest.iter().skip(loaded.manifest_present).collect::<Vec<_>>(), tail, "both late identities survive on disk for post-present seeding");
            });
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn build_image_prunes_dead_twins_without_tier_downgrade() {
        isolated_test!(build_image_prunes_dead_twins_without_tier_downgrade);
        crate::borrowck::lazy::disable_gandalf();
        let (u, ids) = crate::jit::tests::unit_of("prune_twins",
            "#![no_std] pub fn ready() {} pub fn missing() {} pub fn caller() {}", &["ready", "missing", "caller"], false);
        let root = std::env::temp_dir().join(format!("relax-prune-twins-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        crate::owner::call(crate::owner::Class::Program, || {
            let (base, missing) = (ids[0], ids[1]);
            let (twin, kept) = (u.plain_twin(base), u.plain_twin(missing));
            let mut c = open_test_cache(&u, &root);
            for id in [base, twin, kept] { c.record(&u, id, &[0; 8], &[], &[], 1); }
            // A base linked through the disk cache's twin fallback still lacks its own entry.
            let fallback = c.slot_key(&u, kept).unwrap();
            c.linked_key.insert(missing, fallback);
            let old = c.slot_key(&u, twin).unwrap();
            c.linked_key.insert(base, old);
            let own = c.slot_key(&u, base).unwrap();
            let mut pending = FxHashMap::default();
            c.index_pending(KIND_CODE, &mut pending, &|| false).unwrap();
            assert_eq!(c.image_slot_entry(&u, base, &pending).unwrap().0, own, "a base root uses its own newer entry");
            for roots in [[twin, kept, twin], [twin, base, kept], [base, twin, kept]] {
                let (_, n, placed) = c.build_image(&u, &roots, &|| false).unwrap().0.unwrap();
                assert_eq!(n, 2, "one slot per body in either root order");
                assert!(has_bit(&placed, base) && !has_bit(&placed, twin), "base replaces dead twin");
                assert!(has_bit(&placed, kept) && !has_bit(&placed, missing), "fallback keeps its twin");
            }

            // Keep the higher-tier twin in both the root set and the caller's encoded relocation.
            let caller = ids[2];
            let mut c = open_test_cache(&u, &root);
            let reloc = RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Slot(twin) };
            c.record(&u, caller, &[0; 8], &[reloc], &[], 1);
            let mut baseline = c.defer_record_as(&u, base, &[0; 8], &[], &[], 1, super::super::RecKind::O1Up, None).unwrap();
            baseline.baseline = true;
            c.record_pending(&u, &baseline);
            let record_o3 = |c: &mut Cache, id| {
                let digest = crate::gate::CodeDigest { own: crate::gate::Dg::Unknown, ctx: Box::default() };
                let mut code = vec![0; 8];
                for w in relax_backend::rir::unwind_info_words(&[], &[], &[], 16) { code.extend_from_slice(&w.to_le_bytes()); }
                let p = c.defer_record_o3(&u, id, &code, &[], &[], 1, &[], &[], std::sync::Arc::new(digest)).unwrap();
                c.record_pending(&u, &p);
            };
            record_o3(&mut c, twin);
            c.flush().unwrap();
            let mut c = open_test_cache(&u, &root);
            assert_eq!(c.slot_entry_rank(&u, base), Some(Some(super::super::RANK_BASE)));
            assert_eq!(c.slot_entry_rank(&u, twin), Some(Some(super::super::tier_rank(super::super::TIER_O3))));
            let store = c.stores.first().unwrap().clone();
            let check_edge = |c: &mut Cache, roots: &[u32], target| {
                let (bytes, _, placed) = c.build_image(&u, roots, &|| false).unwrap().0.unwrap();
                let img = bytes.leak();
                let boot = image_boot(img).unwrap();
                let im = parse_image(img, &boot, store.clone(), |_, _| true).unwrap();
                let key = c.slot_bytes(&u, caller).unwrap();
                let s = im.slots.iter().find(|s| im.keys.key(s.key as usize) == Some(&key)).unwrap();
                let (_, _, kind, ix) = im.rel_at(s.rel.0).unwrap();
                assert_eq!(kind, IMG_SLOT);
                assert_eq!(im.keys.key(ix as usize), c.slot_bytes(&u, target).as_deref());
                placed
            };
            assert!(has_bit(&check_edge(&mut c, &[caller, twin], twin), twin));
            assert!(has_bit(&check_edge(&mut c, &[caller, base, twin], twin), twin));
            record_o3(&mut c, base);
            let placed = check_edge(&mut c, &[caller, twin], base);
            assert!(has_bit(&placed, base) && !has_bit(&placed, twin));

            c.flush().unwrap();
            let mut fresh = open_test_cache(&u, &root);
            assert!(fresh.slot_bytes_known(base).is_none());
            let placed = check_edge(&mut fresh, &[caller], base);
            assert!(!has_bit(&placed, base) && !has_bit(&placed, twin),
                "the caller retargets to a disk-only base outside the startup image");
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn record_manifest_absorbs_pre_present_misses_and_converges() {
        isolated_test!(record_manifest_absorbs_pre_present_misses_and_converges);
        check_pre_present_absorption(false);
    }

    #[test]
    fn record_manifest_absorbs_unplaced_callee_keys_then_keeps_warm_image() {
        isolated_test!(record_manifest_absorbs_unplaced_callee_keys_then_keeps_warm_image);
        // The fixture owns its Unit only through this test. Publish the slots without
        // queuing post-start borrow-check notes that would use it after teardown.
        crate::borrowck::lazy::disable_gandalf();
        check_pre_present_absorption(true);
    }

    fn check_pre_present_absorption(callee_keys: bool) {
        use super::super::tests::unit_over;
        let root = std::env::temp_dir().join(format!("relax-manifest-union-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source: String = (0..66).map(|i| format!("pub fn f{i}() {{}}\n")).collect();
        std::fs::write(root.join("app.rs"), format!("#![no_std]\n{source}")).unwrap();
        let (mut u, crates) = unit_over(&root, &[("app", &[])]);
        let app = crates["app"];
        let ids: Vec<_> = (0..u.prog.defs.len() as u32).map(DefId)
            .filter(|&d| u.prog.def(d).kind == DefKind::Fn)
            .map(|d| u.fn_id(FnKey::Inst(d, Vec::new()))).collect();
        assert_eq!(ids.len(), 66);
        let dir = root.join("cache");
        let mut c = open_test_cache(&u, &dir);
        // In the callee-key case only eight of the unplaced callees have their own entry.
        // The rewrite needs a ninth, so it must count at least one base placeable via its twin.
        for (i, &id) in ids[1..].iter().enumerate() {
            let stored = if callee_keys && i >= 8 { u.plain_twin(id) } else { id };
            c.record(&u, stored, &[0xc3], &[], &[], 1);
        }
        if callee_keys {
            let edges: Vec<_> = ids[1..].iter().enumerate().map(|(i, &id)| RelocAt {
                at: i as u32 * 8, kind: RelocKind::Pool64, target: Reloc::Call(id),
            }).collect();
            c.record(&u, ids[0], &vec![0; edges.len() * 8], &edges, &[], 1);
        } else {
            c.record(&u, ids[0], &[0xc3], &[], &[], 1);
        }
        // All identities are already in the list (0% new), but 65 are past its image window.
        assert!(c.record_manifest(&u, app, &ids, 1, &|| false));
        c.flush().unwrap();
        for expected in [1, 66] {
            let mut c = open_test_cache(&u, &dir);
            c.load_manifest(app);
            u.cache = Some(Box::new(crate::cache::CacheCell::new(c)));
            let placed = if callee_keys && expected == 66 {
                unsafe { crate::jit::prelink_startup(&mut *u) }
            } else {
                unsafe { prelink_unit(&mut *u, &mut |_, _| {}) }
            };
            assert_eq!(placed, expected, "the next boot places every body the rewrite selected");
            let mut c = u.cache.take().unwrap();
            assert!(c.startup_manifest_valid());
            if callee_keys {
                assert!(has_bit(&c.prelinked_bits, ids[0]), "the caller was placed");
                let base = ids[9];
                let twin = u.plain_twin_of(base).unwrap();
                let own = c.slot_key(&u, base).unwrap();
                let tk = c.slot_key(&u, twin).unwrap();
                let bytes = c.slot_bytes(&u, base).unwrap();
                assert_ne!(own, tk, "base and twin have distinct code keys");
                assert_eq!(c.manifest_old_keys[9], 0, "the on-disk list carries no key for the unstored base");
                assert!(!c.manifest_keys.contains_key(&identity_hash(&bytes)), "the manifest never aliases the base to its twin");
                if expected == 1 {
                    assert!(!c.linked_key.contains_key(&base), "the base has not linked when add_called visits it");
                    u.fns[twin as usize].set_compiled(true);
                    let (_, _, reached) = c.build_image(&u, &[ids[0]], &|| false).unwrap().0.unwrap();
                    assert!(has_bit(&reached, base), "add_called places an unlinked base using its called twin");
                    u.fns[base as usize].set_borrowed(true);
                    let (_, _, reached) = c.build_image(&u, &[ids[0]], &|| false).unwrap().0.unwrap();
                    assert!(has_bit(&reached, base), "a borrowed base can place its validated twin's entry");
                    c.cert_rejected.insert(tk);
                    let (_, _, reached) = c.build_image(&u, &[ids[0]], &|| false).unwrap().0.unwrap();
                    assert!(!has_bit(&reached, base), "a borrowed base cannot place a rejected twin's entry");
                    c.cert_rejected.remove(&tk);
                    u.fns[base as usize].set_borrowed(false);
                    u.fns[twin as usize].set_compiled(false);
                } else {
                    assert_eq!(c.linked_key.get(&base), Some(&tk), "prelink uses the twin's stored payload for the base");
                    assert!(u.fns[base as usize].is_compiled() && crate::jit::slot_word(&u, base) != u.slots.stub(base),
                        "the base can be called without entering its lazy trap");
                }
                assert_eq!(c.slot_keys.get(&base), Some(&Some(own)), "placing the twin leaves the base's own key cached");
                for &id in &ids[1..] {
                    let key = c.slot_bytes(&u, id).unwrap();
                    assert_eq!(c.image_ids.as_ref().unwrap().slot_of(&key), Some(id), "image names its callee");
                    assert_eq!(has_bit(&c.prelinked_bits, id), expected == 66, "callee becomes prelinked on warm 2");
                }
            }
            assert!(c.record_manifest(&u, app, &ids, ids.len(), &|| false));
            assert_eq!(c.pending.iter().any(|(_, e)| e.kind == KIND_MANIFEST), expected == 1, "rewrite only on first warm start");
            c.flush().unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn decode_identities_parallel_wave2_matches_serial_for_closures_and_twins() {
        isolated_test!(decode_identities_parallel_wave2_matches_serial_for_closures_and_twins);
        check_parallel_decode(false, 0, false);
    }

    #[test]
    fn parallel_commit_stages_later_parent_before_its_closure_and_twin() {
        isolated_test!(parallel_commit_stages_later_parent_before_its_closure_and_twin);
        check_parallel_decode(true, 0, false);
    }

    #[test]
    fn prelink_commit_staged_parallel_zero_false_sharing_duplicates() {
        isolated_test!(prelink_commit_staged_parallel_zero_false_sharing_duplicates);
        // Cross the parallel staging threshold with duplicate keys on several
        // workers. The image-order commit still publishes each first slot.
        check_parallel_decode(false, 3072, false);
    }

    #[test]
    fn pre_present_closure_with_parent_outside_image_decodes_on_workers() {
        isolated_test!(pre_present_closure_with_parent_outside_image_decodes_on_workers);
        // a closure (and a twin) the startup ran whose parent fn's code was not in the image:
        // the worker decodes the parent's key (WorkerDecode::Detached), the owner only finds
        // or makes its slot, as the serial decode does
        check_parallel_decode(false, 0, true);
    }

    fn check_parallel_decode(dependents_first: bool, dups: usize, detached: bool) {
        use super::super::tests::unit_over;
        use crate::lower::drop_plan::{DropPlan, UserDrop};
        let root = std::env::temp_dir().join(format!("relax-image-drop-plans-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut source = String::from("#![no_std]\n");
        let outside_image = |i: usize| detached && (1..=128).contains(&i);
        for i in 0..1200 {
            source.push_str(&format!("pub fn f{i}() {{ {} }}\n", if i % 100 == 0 || outside_image(i) { "let _ = || 7;" } else { "" }));
        }
        std::fs::write(root.join("app.rs"), source).unwrap();
        let crates: &[(&str, &[&str])] = &[("app", &[])];
        let (writer, _) = unit_over(&root, crates);
        let mut c = open_test_cache(&writer, &root.join("cache"));
        let mut keys = Vec::new();
        let mut encode = |key| {
            let mut e = E::default();
            c.enc_fnkey(&writer, &key, &mut e, &mut vec![], 0).unwrap();
            keys.push(e.0);
            keys.len() - 1
        };
        let mut preexisting = Vec::new();
        let mut staged = Vec::new();
        let (mut plans, mut outside) = (0, 0);
        for i in 0..writer.prog.defs.len() as u32 {
            let def = DefId(i);
            if writer.prog.def(def).kind != DefKind::Fn { continue; }
            let Some(n) = writer.prog.name(def).strip_prefix('f').and_then(|s| s.parse::<usize>().ok()) else { continue };
            let key = FnKey::Inst(def, Vec::new());
            if outside_image(n) {
                // Every dependent names a parent absent from the image's byte index. One
                // third already have slots, one third stage under an equivalent crate key,
                // and the owner must allocate the rest in the same order as the serial walk.
                match n % 3 {
                    0 => staged.push(encode(key.clone())),
                    1 => preexisting.push(def),
                    _ => {}
                }
                let parent = writer.fn_id(key.clone());
                let expr = crate::program::closure_exprs(&writer.prog, def)[0];
                encode(FnKey::Closure(writer.prog.def(def).file, expr, parent));
                encode(FnKey::Plain(parent));
                outside += 1;
                continue;
            }
            encode(key.clone());
            if n % 200 == 0 {
                let parent = writer.fn_id(key.clone());
                let expr = crate::program::closure_exprs(&writer.prog, def)[0];
                encode(FnKey::Closure(writer.prog.def(def).file, expr, parent));
                encode(FnKey::Plain(parent));
                let plan = writer.drop_plans.intern(DropPlan::Flat {
                    user_drop: Some(UserDrop { key: Box::new(key), may_unwind: false }), steps: Vec::new(),
                });
                encode(FnKey::Glue(crate::jit::drop_plan_glue(plan), writer.tcx.tys.unit));
                plans += 1;
            }
        }
        assert_eq!((keys.len(), plans, outside), (1218 + outside + staged.len(), 6, if detached { 128 } else { 0 }),
            "the detached fixture has 256 dependent keys in addition to the ordinary wave");
        let alternate = c.crate_ident[0] ^ 1;
        let mut canonical = FxHashMap::default();
        for k in staged {
            canonical.insert(k, keys[k].clone());
            keys[k][1..17].copy_from_slice(&alternate.to_le_bytes());
        }
        if dependents_first {
            // A closure and a twin precede their parent in image order. Staging the parent
            // recursively visits the larger slot ID before either dependent.
            keys[..3].rotate_left(1);
            assert!(matches!(KeyKind::of(keys[0][0]), Some(KeyKind::Closure | KeyKind::ClosureInFile)));
            assert_eq!(KeyKind::of(keys[1][0]), Some(KeyKind::Twin));
        }
        let again: Vec<Vec<u8>> = keys.iter().filter(|k| KeyKind::of(k[0]) == Some(KeyKind::Inst)).step_by(37).cycle().take(dups).cloned().collect();
        assert_eq!(again.len(), dups);
        keys.extend(again);
        let decode = |parallel| {
            let (mut u, index) = unit_over(&root, crates);
            let mut c = open_test_cache(&u, &root.join("cache"));
            assert!(c.map_crate_defs(&u, index["app"], &|| false).unwrap());
            c.crate_by_ident.insert(alternate, index["app"]);
            for &def in &preexisting { u.fn_id(FnKey::Inst(def, vec![])); }
            let (ids, batches, workers) = ImageIds::test_decode_report(&mut c, &mut u, &keys, parallel);
            if parallel {
                assert_eq!(workers, plans, "all DropPlans consumed their worker result");
                assert_eq!(batches, [(keys.len(), true)], "interleaved closures preserve the striped batch");
            }
            let winners: Vec<_> = ids.iter().zip(&keys).enumerate().map(|(i, (&id, bytes))| {
                let key = u.fns[id as usize].key();
                assert_eq!(u.published_slot_key(id).as_ref(), Some(key));
                let mut e = E::default();
                c.enc_fnkey(&u, key, &mut e, &mut vec![], 0).unwrap();
                assert_eq!(&e.0, canonical.get(&i).unwrap_or(bytes), "resolved identity including interned plan structure");
                u.fn_map.get(key).unwrap()
            }).collect();
            let entries: Vec<_> = ids.iter().map(|&id| {
                let f = &u.fns[id as usize];
                (id, f.name.clone(), f.file, u.published_slot_key(id))
            }).collect();
            std::mem::forget(u); // dropping a Unit stops the process-wide JIT
            (winners, entries, c.stats.ids_dup, c.stats.ids_decoded)
        };
        let parallel = decode(true);
        assert_eq!(parallel.2, dups as u64, "duplicates counted");
        assert_eq!(parallel, decode(false), "workers preserve map winners, slot identities and decode counts");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fill_image_code_o3_partition_matches_sorted_offsets() {
        // img_place's layout: slots in image order, the hot ones placed first (fetch-line
        // aligned), then the rest (16-aligned); empty slots among both, one of them hot and
        // aligned past the hot pass's end (its offset follows the first cold slot's)
        let hot_align = 64;
        let mut layout: Vec<(bool, usize)> = Vec::new();
        for i in 0..3000 {
            let hot = i % 3 == 0;
            let len = if i % 97 == 0 { 0 } else { 40 + (i * 13) % 300 };
            layout.push((hot, len));
        }
        layout.push((true, 0));
        let mut offs = vec![0; layout.len()];
        let mut total = 0;
        let mut o3_bytes = 0;
        for pass in [true, false] {
            for (k, &(hot, len)) in layout.iter().enumerate() {
                if hot != pass { continue; }
                let a = if hot { hot_align } else { 16 };
                offs[k] = (total + a - 1) & !(a - 1);
                total = offs[k] + len;
            }
            if pass { o3_bytes = total; }
        }
        assert!(total >= 256 * 1024, "large enough for the parallel fill");
        let texts: Vec<Vec<u8>> = layout.iter().enumerate().map(|(k, &(_, len))| (0..len).map(|j| (k * 7 + j) as u8 | 1).collect()).collect();
        let mut want = vec![0u8; total];
        // Resolver groups have independent ranges. The hot/cold layout
        // interleaves them again when the fill workers take contiguous spans.
        let resolved: Vec<ResolvedFields> = texts.chunks(1000).enumerate().map(|(part, group)| {
            group.iter().enumerate().map(|(i, _)| (0, RelocKind::Pool64, (part * 1000 + i) as u64)).collect()
        }).collect();
        for (k, t) in texts.iter().enumerate() {
            let code = &mut want[offs[k]..offs[k] + t.len()];
            code.copy_from_slice(t);
            if !code.is_empty() { code[..8].copy_from_slice(&(k as u64).to_le_bytes()); }
        }
        let patches = || -> Vec<ImagePatch<'_>> { texts.iter().enumerate().map(|(k, t)| ImagePatch {
            off: offs[k], text: t, part: (k / 1000) as u32, relocs: k % 1000..k % 1000 + usize::from(!t.is_empty()),
            ok: true, refs_meta: crate::jit::RefsMeta::EMPTY, bypassed: 0..0,
        }).collect() };
        // the partition at the hot pass's end, a wrong split (falls back to the sort), and
        // the image-order layout (-hotimage: no hot pass)
        for split in [o3_bytes, 0, usize::MAX] {
            let mut ps = patches();
            let mut buf = vec![0u8; total];
            fill_image_code(&mut buf, 0x1000_0000, &mut ps, &resolved, split);
            assert!(buf == want, "split {split}: bytes differ");
            assert!(ps.iter().all(|p| p.ok), "split {split}: a patch failed");
        }
        // straight into code memory, each worker filling and flushing its own range: the same
        // bytes, every range covered (the block starts dirty, so a missed range shows)
        let page = crate::os::mem::page_size() as usize;
        let size = total.div_ceil(page) * page;
        let at = crate::os::mem::reserve(size, 0);
        crate::os::mem::commit(at, size);
        for split in [o3_bytes, 0, usize::MAX] {
            unsafe { crate::os::mem::fill_code(at, size, |b| b.fill(0xa5)) };
            let mut ps = patches();
            unsafe { fill_image_code_at(at, total, &mut ps, &resolved, split) };
            let got = unsafe { std::slice::from_raw_parts(at as *const u8, total) };
            for (k, t) in texts.iter().enumerate() {
                let bytes = offs[k]..offs[k] + t.len();
                assert!(got[bytes.clone()] == want[bytes], "in place, split {split}: slot {k} differs");
            }
            assert!(ps.iter().all(|p| p.ok), "in place, split {split}: a patch failed");
        }
        crate::os::mem::release(at, size, 0);
    }

    #[test]
    fn record_manifest_keeps_proven_needed_twin_and_places_phase3_base() {
        isolated_test!(record_manifest_keeps_proven_needed_twin_and_places_phase3_base);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("proven_twins",
            "#![no_std] pub fn base() {} pub fn other() {} pub fn callee() {} pub fn caller() {}",
            &["base", "other", "callee", "caller"], false);
        let [base, other, callee, caller] = ids[..] else { unreachable!() };
        let dir = std::env::temp_dir().join(format!("relax-proven-twins-{}", std::process::id()));
        crate::owner::call(crate::owner::Class::Program, || {
            let twin = u.plain_twin(base);
            // (a) a start that prelinked the base and still linked its twin (a caller the
            // image does not retarget called it): the twin keeps its code and its place
            let root = dir.join("proven");
            std::fs::create_dir_all(&root).unwrap();
            let mut c = open_test_cache(&u, &root);
            for id in [base, twin, other] { c.record(&u, id, &[0; 8], &[], &[], 1); }
            let (_, _, placed) = c.build_image(&u, &[twin, other], &|| false).unwrap().0.unwrap();
            assert!(has_bit(&placed, base) && !has_bit(&placed, twin), "an unproven twin gives way to its base");
            u.fns[twin as usize].set_compiled(true);
            set_bit(&mut c.prelinked_bits, base);
            let (_, _, placed) = c.build_image(&u, &[twin, other], &|| false).unwrap().0.unwrap();
            assert!(has_bit(&placed, base) && has_bit(&placed, twin), "the called twin is placed beside its prelinked base");
            assert!(c.record_manifest(&u, 0, &[twin, other], 2, &|| false));
            c.flush().unwrap();
            let mut loaded = open_test_cache(&u, &root);
            loaded.load_manifest(0);
            let twin_bytes = c.slot_bytes(&u, twin).unwrap();
            assert!(loaded.manifest.iter().any(|b| b == twin_bytes.as_slice()), "the manifest keeps the proven twin");
            // the next start prelinked both, and a call reached the twin (not among
            // prelinked_not_called): still kept, not pruned back out
            set_bit(&mut c.prelinked_bits, twin);
            let not_called = crate::jit::prelinked_not_called(&u);
            assert!(c.twin_proven_needed(&u, twin, &not_called));
            u.fns[twin as usize].meta_mut().spec_state = 1;
            assert!(!c.twin_proven_needed(&u, twin, &not_called), "speculative code proves nothing");

            // (b) a twin caller keeps its call to the callee's twin; the base phase 3 sends the
            // image's other calls of that twin to goes in the image with them
            let root = dir.join("phase3");
            std::fs::create_dir_all(&root).unwrap();
            let mut c = open_test_cache(&u, &root);
            let (caller_twin, callee_twin) = (u.plain_twin(caller), u.plain_twin(callee));
            u.fns[callee_twin as usize].set_compiled(true);
            let call = [RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Slot(callee_twin) }];
            c.record(&u, caller_twin, &[0; 8], &call, &[], 1);
            for id in [callee, callee_twin] { c.record(&u, id, &[0; 8], &[], &[], 1); }
            let (_, _, placed) = c.build_image(&u, &[caller_twin], &|| false).unwrap().0.unwrap();
            assert!(has_bit(&placed, caller_twin) && has_bit(&placed, callee_twin), "the twin caller and its kept callee");
            assert!(has_bit(&placed, callee), "the retarget target's code is placed");
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn add_called_follows_clean_base_for_retargeted_caller() {
        isolated_test!(add_called_follows_clean_base_for_retargeted_caller);
        crate::borrowck::lazy::disable_gandalf();
        let (mut u, ids) = crate::jit::tests::unit_of("twin_edges",
            "#![no_std] pub fn caller() {} pub fn callee() {} pub fn unverified() {}",
            &["caller", "callee", "unverified"], false);
        let root = std::env::temp_dir().join(format!("relax-twin-edges-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        crate::owner::call(crate::owner::Class::Program, || {
            let (caller, base) = (ids[0], ids[1]);
            let (caller_twin, callee_twin) = (u.plain_twin(ids[2]), u.plain_twin(base));
            u.fns[callee_twin as usize].set_compiled(true);
            let mut c = open_test_cache(&u, &root);
            let call = [RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Slot(callee_twin) }];
            for id in [caller, caller_twin] { c.record(&u, id, &[0; 8], &call, &[], 1); }
            for id in [base, callee_twin] { c.record(&u, id, &[0; 8], &[], &[], 1); }
            let (_, _, placed) = c.build_image(&u, &[caller], &|| false).unwrap().0.unwrap();
            assert!(has_bit(&placed, base) && !has_bit(&placed, callee_twin), "clean edge selects only the base");

            // A different caller without a base entry stays a twin. Its live call must
            // bring the callee twin back, even when the clean edge already chose the base.
            u.fns[callee_twin as usize].meta_mut().spec_state = 1;
            for roots in [[caller, caller_twin, callee_twin], [caller_twin, caller, callee_twin]] {
                let (_, n, placed) = c.build_image(&u, &roots, &|| false).unwrap().0.unwrap();
                assert_eq!(n, 4);
                assert!(has_bit(&placed, caller_twin) && has_bit(&placed, base) && has_bit(&placed, callee_twin),
                    "the twin caller's live edge restores the pruned callee twin");
            }
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mapped_keys_chunked_lz4_and_preindexed_thunks() {
        isolated_test!(mapped_keys_chunked_lz4_and_preindexed_thunks);
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("relax-image-mapped-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.rs"), "#![no_std] pub fn caller() {}").unwrap();
        std::fs::write(dir.join("unchanged.rs"), "#![no_std] pub fn callee() {}").unwrap();
        let mut units = Vec::new();
        let (u, app) = image_test_start(&dir, &mut units);
        let (caller, callee) = (image_test_slot(u, "caller"), image_test_slot(u, "callee"));
        let thunk = u.syms.intern(SymKind::Thunk(callee), u.entry(callee));
        let tier = crate::jit::loop_counter_sym(u, callee);
        let named = [(thunk, 0), (tier, 0), (tier, 16), (tier, 24), (tier, -8)];
        let relocs: Vec<_> = named.iter().enumerate().map(|(i, &(s, off))| RelocAt {
            at: (i * 8) as u32, kind: RelocKind::Pool64, target: Reloc::Sym(Sym { id: s.id, off }),
        }).collect();
        let mut c = open_test_cache(u, &dir.join("cache"));
        // Grow one worker's definition cache past 16K distinct (crate, key) pairs using
        // the two real functions. Equal keys in different crates must resolve differently.
        // Supplying the definition index directly avoids parsing thousands of functions.
        let defs = [caller, callee].map(|id| match *u.fns[id as usize].key() {
            FnKey::Inst(d, _) => (u.prog.def(d).krate, d),
            _ => unreachable!(),
        });
        c.ensure_decode_tables(u);
        for (krate, def) in defs {
            assert!(c.map_crate_defs(u, krate, &|| false).unwrap(), "the serial decoder has a definition index");
            let map = std::sync::Arc::make_mut(c.def_maps.get_mut(&krate).unwrap());
            for key in 0..8193u128 { map.insert(key, def); }
        }
        let mut cases = Vec::new();
        for key in 0..8193u128 {
            for (krate, def) in defs {
                let mut e = E::default();
                e.u128(c.crate_ident[krate as usize]);
                e.u128(key);
                e.u32(0);
                let reference = c.dec_independent_key(u, KeyKind::Inst, &mut D { b: &e.0, p: 0 });
                assert_eq!(reference, Some(FnKey::Inst(def, vec![])), "serial decode resolves the indexed definition");
                cases.push((e.0, reference));
            }
        }
        let view = DecodeView::new(u, &c);
        let mut tables = WorkerTables::new();
        let mut worker = view.reader(&mut tables);
        for (bytes, reference) in cases.iter().chain(cases.iter().rev()) {
            assert_eq!(worker.dec_independent_key(u, KeyKind::Inst, &mut D { b: bytes, p: 0 }), *reference,
                "wave-one definition lookup agrees with serial decode before and after the cache grows");
        }
        c.record(u, caller, &vec![0; BOOT_CHUNK], &relocs, &[], 1);
        // The code entry names only caller's crate. Its symbols name a key whose crate
        // the image writer cannot identify: the unknown-key list must survive the fast path.
        let FnKey::Inst(def, _) = *u.fns[callee as usize].key() else { unreachable!() };
        c.crate_by_ident.remove(&c.crate_ident[u.prog.def(def).krate as usize]);
        assert!(c.record_manifest(u, app, &[caller], 1, &|| false));
        c.flush().unwrap();
        drop(c);

        let (u, app) = image_test_start(&dir, &mut units);
        let mut c = open_test_cache(u, &dir.join("cache"));
        c.load_manifest(app);
        let (img, store) = c.image.as_ref().map(|im| (im.bytes(), im._store.clone())).unwrap();
        let parts = mapped_image_parts(img).unwrap();
        assert_eq!(parts.tail.as_ptr() as usize % 8, 0);
        assert_eq!(index_word(parts.boot, 1), Some(2), "the code crosses the boot chunk boundary");
        let boot = decode_boot_blocks(parts.boot).unwrap();
        let dense = encode_image_boot(&boot, crate::lz4::compress_block_hc).unwrap();
        assert_eq!(decode_boot_blocks(&dense).as_deref(), Some(boot.as_slice()));
        let mut broken = parts.boot.to_vec();
        let second = 8 + 2 * 8 + index_word(parts.boot, 2).unwrap() as usize;
        broken[second..].fill(0);
        assert!(decode_boot_blocks(&broken).is_none(), "a bad second chunk rejects the whole boot");
        let mut broken = parts.boot.to_vec();
        broken[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_boot_blocks(&broken).is_none(), "overstated raw length rejected before allocation");

        let mut im = parse_image(img, &boot, store.clone(), |_, _| true).unwrap();
        let callee = image_test_slot(u, "callee");
        let kb = c.slot_bytes(u, callee).unwrap();
        let k = im.key_index(&kb).unwrap();
        assert!(!im.key_ok[k], "unknown crate is unsafe even when all listed crates match");
        assert!(im.key_ok[im.slots[0].key as usize]);
        assert_eq!(im.blob.len(), BOOT_CHUNK);
        assert!(im.blob.iter().all(|&b| b == 0));
        im.slot[k] = callee;
        let ids = ImageIds::new(&im, vec![k as u32], callee);
        assert_eq!(ids.heap_bytes(), 4 * (ids.slot.capacity() + ids.pending.capacity()));
        assert_eq!(ids.bytes_of(callee).unwrap().as_ptr(), im.keys.key(k).unwrap().as_ptr());
        let pin = ids.pin_arena();
        let (lo, hi) = ids.key_range(k).unwrap();
        drop(ids);
        let before = u.fns[callee as usize].refs;
        let mut linker = unsafe { Linker::new(&mut c) };
        let mut rw = Vec::new();
        for (ix, &(s, off)) in named.iter().enumerate() {
            let tag = if s == thunk { 7 } else { 12 };
            assert_eq!(im.sym_direct_slot[ix], (k as u32, tag, off));
            let linked = linker.img_sym(u, &mut im, ix as u32, ix, &mut rw).unwrap();
            assert_eq!(linked.off, off);
            let kind = if tag == 7 { SymKind::Thunk(callee) } else { SymKind::TierRec(callee) };
            assert_eq!(u.syms.kind_ref(linked.id), Some(&kind));
            assert_eq!(im.sym_sym[ix], Some(Some(linked)));
        }
        // Installing freshly built RIR folds entry()'s escape into the permanent ref count.
        unsafe { crate::jit::build_rir(u, callee).unwrap(); }
        assert_eq!(u.fns[callee as usize].refs, before + 1);
        im.slot[k] = NO_SLOT;
        let direct = im.sym_sym[0].take().unwrap();
        assert_eq!(linker.img_sym(u, &mut im, 0, 0, &mut rw), direct, "full identity decode for an unpredecoded key");
        drop(im);
        drop(c);
        drop(store);
        assert_eq!(&pin.as_slice()[lo..hi], &kb, "the pin owns the mapping through recursive decode");
        drop(pin);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // Reuse two recorded code bodies to reach the worker thresholds without compiling a
    // program with thousands of functions. The ordinary slot, data and image encoders
    // produce the exact records the reader will validate and place.
    fn wide_image(u: &Unit, c: &mut Cache) -> &'static [u8] {
        let templates = ["probe", "hot_probe"].map(|name| {
            let entry = c.slot_key(u, image_test_slot(u, name)).unwrap();
            let payload = c.image_payload(entry, &Default::default()).unwrap().to_vec();
            (entry, c.entry_sum(entry).unwrap(), payload)
        });
        let mut resume = ImageResume { phase: 6, n: 4096, ..Default::default() };
        let w = &mut resume.work;
        for i in 0..resume.n {
            let ty = u.tcx.tys.intern(TyKind::Array(u.tcx.tys.u8_, u.tcx.tys.const_usize(i as u64)));
            let mut key = E::default();
            c.enc_fnkey(u, &FnKey::Glue(crate::jit::GLUE_DROP, ty), &mut key, &mut vec![], 0).unwrap();
            let mut sym = vec![7];
            sym.extend_from_slice(&key.0);
            sym.extend_from_slice(&0u64.to_le_bytes());
            w.tab.syms.id(&sym);
            let (entry, sum, payload) = &templates[i as usize % 2];
            image_slot(&mut w.tab, &mut w.slots, &mut w.blob, &mut w.tail, *entry, *sum, key.0, payload, c.pc_source(*entry, None),
                &mut vec![], &c.crate_by_ident, &|_| false).expect("encode a wide-image slot from its recorded body");
        }
        let mut provided = Vec::new();
        for i in 0..256 {
            let mut sym = E::default();
            sym.u8(9);
            sym.str(["static:shared", "shim:op", "last_panic:app", "drop:app::Handle"][i % 4]);
            sym.u64((i as i64 / 4 - 31) as u64);
            provided.push(w.tab.syms.id(&sym.0));
        }
        let mut missing = E::default();
        missing.u8(9);
        missing.str("static:missing");
        missing.u64(0);
        w.tab.syms.id(&missing.0);
        const OBJECTS: usize = 1024;
        for i in 0..OBJECTS {
            let mut bytes = vec![0; 24];
            bytes[16..].copy_from_slice(&(i as u64).to_le_bytes());
            w.data.objs.push(DataRec { key: i as u128 + 1, ok: true, align: 8,
                name: (i == 0).then(|| b"vtable:fixture".to_vec()), bytes,
                rel: vec![(0, DATA_OBJ, ((i + 1) % OBJECTS) as u32, 0), (8, DATA_SYM, provided[i % provided.len()], 0)] });
        }
        let mut root = E::default();
        root.u8(2);
        root.u128(w.data.objs[0].key);
        root.u64(0);
        w.data.sym.push((w.tab.syms.id(&root.0), 0));
        let (bytes, _, _) = c.build_image_in(u, &mut resume, &mut ImagePending::default(), &|| false, std::time::Instant::now())
            .unwrap().expect("the wide image encodes");
        bytes.leak()
    }

    fn check_wide_validation(c: &mut Cache, img: &'static [u8], boot: &[u8], store: &std::sync::Arc<Store>) {
        let parse = |image, bytes| parse_image(image, bytes, store.clone(), |_, _| true);
        let parts = mapped_image_parts(img).unwrap();
        let index_at = |table: &[u8], i: usize| table.as_ptr() as usize - img.as_ptr() as usize + 4 * i;
        // The descending offset is the first offset in the second worker's range.
        let boundary = (parts.keys.len() + 1).div_ceil(image_workers().max(2));
        let corrupt_index = |at: usize, value: u32| -> &'static [u8] {
            let mut copy = img.to_vec();
            copy[at..at + 4].copy_from_slice(&value.to_le_bytes());
            copy.leak()
        };
        let bad_offsets = corrupt_index(index_at(parts.keys.offs, boundary), index_word(parts.keys.offs, boundary - 1).unwrap() - 1);
        let bad_order = corrupt_index(index_at(parts.keys.sorted, parts.keys.len() - 1), parts.keys.len() as u32);
        let mut im = parse(img, boot).unwrap();
        let sym = im.syms.iter().rfind(|b| b.first() == Some(&7)).unwrap();
        let mut bad_direct = boot.to_vec();
        bad_direct[sym.as_ptr() as usize - boot.as_ptr() as usize + sym.len() - 1] ^= 1;
        let object = im.data.last().unwrap();
        let mut bad_reloc = boot.to_vec();
        bad_reloc[object.rel.0..object.rel.0 + 4].copy_from_slice(&(object.bytes.len() as u32).to_le_bytes());
        for (i, slot) in im.slots.iter_mut().enumerate() {
            if i % 7 == 0 { slot.code.1 = usize::MAX; }
            else if i % 5 == 1 { slot.sum ^= 1; }
        }

        let mut run = |single| {
            let prev = crate::preload::SINGLE.with(|s| s.replace(single));
            let valid = parse(img, boot).expect("both validators accept the encoded image");
            assert!(parse(bad_offsets, boot).is_none(), "a descending key offset across chunks rejects the image");
            assert!(parse(bad_order, boot).is_none(), "a sorted key index past the arena rejects the image");
            assert!(parse(img, &bad_direct).is_none(), "a direct-slot symbol with a different offset rejects the image");
            assert!(parse(img, &bad_reloc).is_none(), "a pointer word beyond its data object rejects the image");
            let mut need = vec![false; im.keys.len()];
            let mut symbols = vec![false; im.syms.len()];
            let mut sums = vec![false; im.slots.len()];
            let mut linker = unsafe { Linker::new(c) };
            let live = linker.img_live_all(&im, &mut need, &mut symbols, &mut sums);
            crate::preload::SINGLE.with(|s| s.set(prev));
            (valid.sym_direct_slot, live, sums, need, symbols)
        };
        let serial = run(true);
        let parallel = run(false);
        for marks in [&serial.1, &serial.2, &serial.3, &serial.4] {
            assert!(marks.contains(&true) && marks.contains(&false), "liveness fixture must exercise both marked and unmarked entries");
        }
        assert_eq!(serial, parallel, "parallel validation and liveness preserve direct slots, live slots, checksums, keys and symbols");
    }

    fn check_wide_placement(u: &mut Unit, c: &mut Cache, img: &'static [u8], boot: &[u8], store: &std::sync::Arc<Store>) {
        let parse = || parse_image(img, boot, store.clone(), |_, _| true).unwrap();
        let first = u.new_slots(parse().keys.len());
        let was_live = crate::layout::LIVE_SESSION.swap(true, std::sync::atomic::Ordering::Relaxed);
        let mut run = |single| {
            let prev = crate::preload::SINGLE.with(|s| s.replace(single));
            let mut im = parse();
            for (i, slot) in im.slot.iter_mut().enumerate() { *slot = first + i as u32; }
            let mut linker = unsafe { Linker::new(c) };
            for ix in 0..im.syms.len() {
                if im.syms[ix].first() == Some(&12) {
                    linker.img_sym(u, &mut im, ix as u32, 0, &mut vec![]).expect("resolve the probe's counter");
                }
            }
            let keep = im.slots.iter().enumerate().map(|(i, s)| (i, im.slot[s.key as usize])).collect();
            let sums: Vec<_> = (0..im.slots.len()).map(|i| i % 3 != 0).collect();
            let batch = linker.img_place(u, &mut im, keep, &sums);
            assert_eq!(batch.slots.len(), 4096, "every encoded slot must contribute its bookkeeping");
            let mut keys = Vec::new();
            for (i, s) in batch.slots.iter().enumerate() {
                let key = c.linked_key.remove(&s.id);
                assert_eq!(key, sums[i].then_some(im.slots[i].entry), "slot {i} must retain only a matching entry's key");
                keys.push(key);
            }
            crate::preload::SINGLE.with(|s| s.set(prev));
            (batch, keys)
        };
        let (serial, serial_keys) = run(true);
        let (parallel, parallel_keys) = run(false);
        crate::layout::LIVE_SESSION.store(was_live, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(serial_keys, parallel_keys, "worker placement must record identical linked keys");
        let body = |s: &PrelinkedSlot| s.digest.as_ref().map(|d| {
            let resolved = |v: &crate::gate::Dg| match v { crate::gate::Dg::Resolved(x) => Some(*x), _ => None };
            (resolved(&d.own), d.ctx.iter().map(|(id, v, waits)| (id.as_slot().unwrap(), resolved(v), *waits)).collect::<Vec<_>>())
        });
        for (i, (a, b)) in serial.slots.iter().zip(&parallel.slots).enumerate() {
            let pcs = |s: &PrelinkedSlot| [s.pc.lookup(0), s.pc.lookup(8)];
            assert!(pcs(a)[0].is_some() && pcs(a)[0] != pcs(a)[1], "slot {i} must have distinct mapped source positions");
            assert_eq!((a.id, pcs(a), a.verdict), (b.id, pcs(b), b.verdict), "slot {i} changed identity, pc map or verdict on a worker");
            let inlined = &serial.inlined_pool[a.inlined.0 as usize..a.inlined.1 as usize];
            let kept = &serial.kept_pool[a.kept.0 as usize..a.kept.1 as usize];
            assert_eq!(inlined, &parallel.inlined_pool[b.inlined.0 as usize..b.inlined.1 as usize], "worker inlined span for slot {i}");
            assert_eq!(kept, &parallel.kept_pool[b.kept.0 as usize..b.kept.1 as usize], "worker kept span for slot {i}");
            let digest = body(a);
            assert_eq!(digest, body(b), "worker digest and ordered context for slot {i}");
            if i % 2 == 0 {
                assert_eq!(a.verdict, TierVerdict::Parked, "probe must recover its stored tier decision");
            } else {
                assert_eq!((inlined.len(), kept.len()), (1, 1), "hot probe must preserve its inlined and kept callees");
                assert_eq!(digest, Some((Some(37), vec![(inlined[0], Some(19), true)])), "hot probe must recover its own and callee digests");
            }
        }
    }

    fn check_wide_data(dir: &std::path::Path, units: &mut Vec<Box<Unit>>, img: &'static [u8], boot: &[u8], store: &std::sync::Arc<Store>) {
        use crate::provided::{ProvidedCrate, Shim};
        unsafe extern "C" fn op(_: *const *mut u8, _: *mut u8) -> u32 { 0 }
        unsafe extern "C" fn last_panic(_: *mut *const u8, _: *mut usize) {}
        unsafe extern "C" fn drop_handle(_: *mut u8) {}
        static SHARED: u64 = 0;
        let mut run = |single| {
            let prev = crate::preload::SINGLE.with(|s| s.replace(single));
            let (u, app) = image_test_start(dir, units);
            let handle = super::super::tests::snapshot_def(u, app, "Handle");
            u.provided_types.insert(handle, drop_handle as *const () as u64);
            u.provided.push((app, ProvidedCrate {
                name: "app".into(), shims: [("op".into(), Shim { sig: "fn()", slots: &[], f: op })].into(),
                shared: [("shared".into(), (&SHARED as *const u64 as usize, 8, 8))].into(), last_panic,
                types: Default::default(), layouts: Default::default(), op_tails: Default::default(), per_side: Default::default(),
                loader: Default::default(), source: 0, binding: 0, manifest: &[], table: vec![],
            }));
            let mut cache = open_test_cache(u, &dir.join("cache"));
            let mut linker = unsafe { Linker::new(&mut cache) };
            let mut im = parse_image(img, boot, store.clone(), |_, _| true).unwrap();
            let needed: Vec<_> = im.syms.iter().map(|s| matches!(s.first(), Some(2 | 9))).collect();
            let indices: Vec<_> = (0..im.syms.len()).filter(|&i| im.syms[i].first() == Some(&9)).collect();
            if single {
                for &i in &indices {
                    let value = linker.link_symbol(u, &mut D { b: im.syms[i], p: 0 }, &mut vec![]);
                    im.sym_sym[i] = value.map(Some);
                }
            } else {
                linker.img_provided_syms(u, &mut im, &needed);
            }
            let (missing, present) = indices.split_last().unwrap();
            assert_eq!(present.len(), 256, "all four provided bindings must be tested at each offset");
            assert!(im.sym_sym[*missing].is_none(), "an unknown provided symbol must remain unresolved");
            let provided: Vec<_> = present.iter().map(|&i| {
                let sym = im.sym_sym[i].flatten().expect("resolve the provided symbol and its signed offset");
                (sym, u.syms.addr(sym))
            }).collect();
            linker.place_data(u, &mut im, &needed);
            let n = im.data.len();
            assert_eq!(n, 1024, "the ring must cross the data registration worker threshold");
            let addr: Vec<_> = im.data.iter().map(|o| cache.data_addr[&o.key]).collect();
            let data: Vec<_> = addr.iter().map(|&a| u.syms.data_at(a).expect("every placed object has a symbol")).collect();
            for i in 0..n {
                let next = (i + 1) % n;
                let (sym, value) = provided[i % provided.len()];
                let actual = unsafe { (addr[i] as *const [u64; 3]).read_unaligned() };
                assert_eq!(actual, [addr[next], value, i as u64], "object {i} must contain both relocated pointers and its original bytes");
                let crate::syms::DataKind::Relocs(words) = u.syms.kind_at(addr[i]) else { panic!("object {i} lost its relocation list") };
                assert_eq!(words, [(0, data[next]), (8, sym)], "object {i} must retain both relocation offsets and symbolic targets");
                assert_eq!(u.syms.is_made(data[i]), i == 0, "only the referenced vtable should be marked made, object {i}");
            }
            crate::preload::SINGLE.with(|s| s.set(prev));
            (provided, data)
        };
        assert_eq!(run(true), run(false), "single and batched resolution must intern the same symbols, offsets and provided addresses");
    }

    /// A startup manifest stores the slot list in an LZ4 frame and the image boot data in
    /// independent LZ4 blocks. The key table, pc maps and unwind trailers are mapped. The next start reads the crates from the section's
    /// head alone, prelinks every slot with the code, trailer and pc map that were recorded --
    /// the trailer and the pc map read where the store maps them -- and names each slot it made by
    /// the image's own key bytes, without a copy per slot. A manifest of the same entry version
    /// from before the split is not read.
    #[test]
    fn manifest_v43_split_lz4_keeps_pc_map_and_unwind_mapped() {
        isolated_test!(manifest_v43_split_lz4_keeps_pc_map_and_unwind_mapped);
        let trace = std::env::var_os("RELAX_GATE_TRACE");
        let jobs = std::env::var_os("RELAX_JOBS");
        unsafe { std::env::set_var("RELAX_GATE_TRACE", "1"); std::env::set_var("RELAX_JOBS", "2"); }
        let _unit = CACHE_UNIT.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("relax-image-split-{}-{}", std::process::id(), crate::clock::wall_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        // 96 functions of the app, and the one of its dependency they call
        const APP_FNS: usize = 96;
        const FNS: usize = APP_FNS + 1;
        let name = |i: usize| if i == APP_FNS { "stable_fn".to_string() } else { format!("startup_function_number_{i}") };
        let source: String = std::iter::once("#![no_std]\nextern crate unchanged;\npub struct Handle; pub fn probe() {} pub fn hot_probe() {}\n".to_string())
            .chain((0..APP_FNS).map(|i| format!("pub fn {}() -> u32 {{ unchanged::stable_fn() + {i} }}\n", name(i)))).collect();
        std::fs::write(dir.join("unchanged.rs"), "#![no_std]\npub fn stable_fn() -> u32 { 1 }\n").unwrap();
        std::fs::write(dir.join("app.rs"), &source).unwrap();
        // each slot's code: 64 words of text (the first one its number) and one unwind trailer
        const TEXT: usize = 64 * 4;
        let code = |i: usize| -> Vec<u8> {
            let text = std::iter::once(i as u32).chain(std::iter::repeat_n(0xd503_201f, TEXT / 4 - 1));
            text.chain(relax_backend::rir::unwind_info_words(&[], &[], &[], 16 + 16 * (i as u32 % 4))).flat_map(u32::to_le_bytes).collect()
        };

        let mut units = Vec::new();
        let (u, app) = image_test_start(&dir, &mut units);
        let file = u.prog.mods[u.prog.crates[app as usize].root_mod as usize].file as u64;
        let pc_map = |i: usize| [(0u32, file << 32 | (40 + i as u64)), (8, file << 32 | (41 + i as u64)), (TEXT as u32 - 4, file << 32 | 7)];
        let order: Vec<u32> = (0..FNS).map(|i| image_test_slot(u, &name(i))).collect();
        let mut cache = open_test_cache(u, &dir.join("cache"));
        for (i, &id) in order.iter().enumerate() {
            cache.record(u, id, &code(i), &[], &pc_map(i), 1);
        }
        let probe = image_test_slot(u, "probe");
        let hot = image_test_slot(u, "hot_probe");
        let symbol = crate::jit::loop_counter_sym(u, order[0]);
        let rel = [RelocAt { at: 0, kind: RelocKind::Pool64, target: Reloc::Sym(symbol) }];
        cache.record(u, probe, &[0; 16], &rel, &pc_map(0)[..2], 1);
        cache.record_tier_parked(u, probe);
        let digest = crate::gate::CodeDigest { own: crate::gate::Dg::Resolved(37),
            ctx: vec![(crate::jit::Callee::from_slot(order[1]), crate::gate::Dg::Resolved(19), true)].into() };
        let hot_record = cache.defer_record_o3(u, hot, &code(1), &[], &pc_map(1), 1, &[order[1]], &[], std::sync::Arc::new(digest))
            .unwrap().with_kept(vec![order[2]]);
        cache.record_pending(u, &hot_record);
        let keys: Vec<Vec<u8>> = order.iter().map(|&id| cache.slot_bytes(u, id).expect("a recorded slot's key")).collect();
        assert!(cache.record_manifest(u, app, &order, order.len(), &|| false));
        assert_eq!(cache.image_built.as_ref().map(|b| b.1), Some(FNS));
        cache.flush().unwrap();
        drop(cache);

        // the next start: the manifest as the store maps it
        let (u, app) = image_test_start(&dir, &mut units);
        let mut cache = open_test_cache(u, &dir.join("cache"));
        cache.load_manifest(app);
        assert!(cache.has_startup_manifest() && cache.has_startup_image());
        let (img, store) = cache.image.as_ref().map(|i| (i.bytes(), i._store.clone())).unwrap();
        let manifest_key = cache.manifest_key(app).unwrap();
        let (kind, payload) = store.get_mapped_checked(manifest_key).expect("the manifest is stored raw: mapped");
        assert_eq!(kind, KIND_MANIFEST);
        let mut d = D { b: payload, p: 0 };
        assert_eq!((d.u32(), d.u32()), (Some(ENTRY_VERSION), Some(MANIFEST_SPLIT_MAGIC)));
        let list_frame = d.u32().unwrap() as usize;
        assert_eq!(d.u32(), Some(0));
        let list = crate::lz4::decompress_framed(d.take(list_frame).unwrap(), u32::MAX as usize).expect("the slot list's frame");
        d.take((8 - (list_frame & 7)) & 7).unwrap();
        assert_eq!(d.u32(), Some(IMAGE_MAGIC_SPLIT_V3));
        assert_eq!(payload[d.p..].as_ptr(), img.as_ptr(), "the image section follows the padded list");
        let parts = mapped_image_parts(img).expect("the section's parts");
        let (tail, boot_frame) = (parts.tail, parts.boot);
        let boot = image_boot(img).expect("the boot part's frame");
        // on disk it is well under the bytes it holds (here: keys alike, code alike)
        let raw = payload.len() - list_frame + list.len() - boot_frame.len() + boot.len();
        assert!(payload.len() * 2 <= raw, "the manifest is {} bytes on disk for {} bytes of content", payload.len(), raw);
        // The mapped tail starts on an eight-byte boundary inside the store.
        let tail_at = tail.as_ptr_range();
        assert!(payload.as_ptr_range().start <= tail_at.start && tail_at.end <= payload.as_ptr_range().end);
        assert_eq!(tail_at.start as usize % 8, 0);
        // the crates: read from the section's head alone, no frame decoded
        let crates = image_crates(img).expect("the image's crates");
        assert_eq!(crates.len(), 2);
        assert_eq!(image_crates(&img[..4 + crates.len() * 32]).as_ref(), Some(&crates), "the head alone gives the crates");
        for (ident, fp) in &crates {
            let c = *cache.crate_by_ident.get(ident).expect("a crate of this program");
            assert_eq!(cache.fp_now(c as usize), Some(*fp));
        }

        // the prelink: every slot made from the image, its code as recorded
        u.cache = Some(Box::new(CacheCell::new(cache)));
        let mut placed = Vec::new();
        let n = unsafe { prelink_unit(u, &mut |u, batch| {
            for s in batch.slots {
                u.fns[s.id as usize].set_compiled(true);
                placed.push(s);
            }
        }) };
        let mut cache = u.cache.take().unwrap();
        assert_eq!((n, placed.len()), (FNS, FNS));
        assert_eq!(cache.stats.prelink_failed, 0);
        let mut tail_bytes = 0;
        for s in &placed {
            let bytes = cache.image_ids.as_ref().unwrap().bytes_of(s.id).expect("a slot the prelink made has its key in the image's").to_vec();
            let i = keys.iter().position(|k| *k == bytes).expect("the key of a recorded slot");
            assert!(!cache.fnkey_bytes.contains_key(&s.id), "{}: no copy of its key bytes", name(i));
            assert_eq!(cache.slot_bytes(u, s.id).as_deref(), Some(&keys[i][..]));
            assert!(!cache.fnkey_bytes.contains_key(&s.id), "{}: read from the image's keys, not memoised", name(i));
            assert_eq!(image_test_slot(u, &name(i)), s.id, "{}: its slot is named", name(i));
            let recorded = code(i);
            let text = unsafe { std::slice::from_raw_parts(s.at as *const u8, s.len as usize) };
            assert!(text == &recorded[..TEXT], "{}: its code as recorded", name(i));
            assert!(s.trailer == &recorded[TEXT..], "{}: its unwind trailer as recorded", name(i));
            let at = s.trailer.as_ptr_range();
            assert!(tail_at.start <= at.start && at.end <= tail_at.end, "{}: its trailer is read in the store's mapping", name(i));
            assert!(s.pc.keep().is_some(), "{}: its pc map is read in place", name(i));
            assert_eq!(s.pc.entries(), pc_map(i), "{}: its pc map as recorded", name(i));
            tail_bytes += s.trailer.len();
        }
        // The remaining bytes before the keys hold the pc maps and up to three padding bytes.
        assert!(tail_bytes < parts.key_arena_off && parts.key_arena_off <= tail_bytes + FNS * 16 + 3, "{} trailer bytes before the keys at {}", tail_bytes, parts.key_arena_off);
        drop(placed);

        let wide = wide_image(u, &mut cache);
        let wide_boot = image_boot(wide).expect("decompress the wide image");
        check_wide_validation(&mut cache, wide, &wide_boot, &store);
        check_wide_placement(u, &mut cache, wide, &wide_boot, &store);
        check_wide_data(&dir, &mut units, wide, &wide_boot, &store);
        unsafe {
            if let Some(value) = trace { std::env::set_var("RELAX_GATE_TRACE", value); }
            else { std::env::remove_var("RELAX_GATE_TRACE"); }
            if let Some(value) = jobs { std::env::set_var("RELAX_JOBS", value); }
            else { std::env::remove_var("RELAX_JOBS"); }
        }

        // a manifest of this entry version from before the split (its slot count where the
        // magic is): not read, so the run records a new one
        let store_path = cache.code_path[app as usize].clone();
        drop(cache);
        let mut old = E::default();
        old.u32(ENTRY_VERSION);
        old.u32(0);
        old.u32(0);
        crate::store::append(&store_path, vec![NewEntry { key: manifest_key, kind: KIND_MANIFEST, payload: old.0 }], false).unwrap();
        let (u, app) = image_test_start(&dir, &mut units);
        let mut cache = open_test_cache(u, &dir.join("cache"));
        cache.load_manifest(app);
        assert!(!cache.has_startup_manifest() && !cache.has_startup_image(), "an unsplit manifest is a miss");
        drop(cache);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
