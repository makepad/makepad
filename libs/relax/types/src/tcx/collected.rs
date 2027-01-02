//! Persistent declaration state. Query/body caches and inference contexts are deliberately
//! absent. An empty signature OnceLock remains empty; checkpointing never asks for a body.
use super::*;
use crate::crate_image::{Codec, Decode};
use crate::collected::ImageMap;

/// The version word of a Tcx image (section 0); an image of another version is not read.
const TCX_IMAGE_VERSION: u32 = 11;

crate::collected_id!(FnSigFlags);
crate::collected_fields!(FnSigCold, region_contract, generic_indices, target_features);
crate::collected_fields!(FnSigT, cold, params, ret, bound_regions, n_generics, n_parent_generics,
    header, flags);
crate::collected_fields!(FieldT, name, ty, vis_mod, is_pub);
crate::collected_fields!(VariantT, def, name, discr, fields, shape);
crate::collected_fields!(AdtCold, region_contract, generic_indices, valid_start, valid_end,
    tag_pin, param_maybe_unsized_hi);
crate::collected_fields!(AdtT, variants, cold, param_maybe_unsized_bits, n_generics,
    region_params, repr_align, repr_packed, flags, repr_int, is_enum, is_union, repr_c, repr_transparent, no_niche);
crate::collected_fields!(TagPin, bytes, signed, tags);
crate::collected_id!(AdtFlags);
crate::collected_fields!(Destructor, did);
crate::collected_fields!(ImplRow, self_ty, trait_def, trait_args, trait_regions);
crate::collected_fields!(OpaqueDecl, region_contract, bounds);
crate::collected_fields!(ConstDecl, ty, region_contract, errors, misses);
// Derived variance is rebuilt after declaration publication.
impl Codec for SigParts {
    fn put(&self, w: &mut Vec<u8>) {
        self.sig.put(w); self.self_sized.put(w); self.trait_bounds.put(w);
        self.ty_bounds.put(w); self.errors.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(Self { variances: Default::default(), sig: Codec::get(r)?, self_sized: Codec::get(r)?,
            trait_bounds: Codec::get(r)?, ty_bounds: Codec::get(r)?, errors: Codec::get(r)? })
    }
}
crate::collected_fields!(callable::CallableSignature, param, trait_def, signature);
crate::collected_fields!(outlives::RegionContract, callable_signatures, regions, predicates,
    caller_predicates, assumed_wf, type_names, own_types, trait_types, trait_regions);

crate::collected_fields!(crate::types::variance::GenericIndices, lifetimes, types_consts, consts);
crate::collected_enum!(crate::types::variance::V; 0 => Bi, 1 => Co, 2 => Contra, 3 => Inv);
crate::collected_enum!(outlives::OutlivesPredicate; 0 => Region(a,b), 1 => Type(t,r));
crate::collected_enum!(TyKey; 0 => Prim(p), 1 => Adt(d), 2 => Slice, 3 => Array,
    4 => Str, 5 => Ref, 6 => Ptr, 7 => Tuple, 8 => FnPtr, 9 => Dyn(d), 10 => Other, 11 => Error);
impl crate::collected::ImageKey for TyKey {
    fn image_key(&self) -> u128 {
        let (tag, payload) = match *self {
            TyKey::Prim(p) => (0u128, p as u128), TyKey::Adt(d) => (1, d.0 as u128),
            TyKey::Slice => (2, 0), TyKey::Array => (3, 0), TyKey::Str => (4, 0), TyKey::Ref => (5, 0),
            TyKey::Ptr => (6, 0), TyKey::Tuple => (7, 0), TyKey::FnPtr => (8, 0),
            TyKey::Dyn(d) => (9, d.0 as u128), TyKey::Other => (10, 0), TyKey::Error => (11, 0),
        };
        tag << 32 | payload
    }
}
crate::collected_enum!(VariantDiscr; 0 => Explicit(d), 1 => Relative(n));
/// Keep the schema next to the collector. Every field here is declaration state, as opposed
/// to a derived query memo. Adding collection state requires updating these lists.
macro_rules! fields {
    ($op:ident) => { $op!(lang_items, async_fns, future_defs,
        opaques, copy_trait, errors); };
}
/// Declaration tables decoded only when demanded from the collected image.
macro_rules! tables {
    ($op:ident) => { $op!(sigs, ctor_sigs, adts, adt_destructors, destructor_impls,
        nominal_region_contracts, impls, inherent, trait_impls, traits, impls_by_key,
        impl_trait_bounds); };
}

/// A declaration table's collected-image sections (each table type's own write_image_with,
/// read_image and adopt).
trait Table: Sized {
    fn write(&self, image: &mut crate::image::Writer<'_>, id: &mut u32, stop: &dyn Fn() -> bool) -> Option<()>;
    fn read(image: &crate::image::Reader, k: &mut usize, id: &mut u32) -> Option<Self>;
    fn adopt_image(&mut self, image: Self, retired: &mut Vec<Box<dyn Send>>) -> crate::collected::Adopt;
}
macro_rules! table_impl {
    ($([$($g:tt)*] $t:ty),+ $(,)?) => { $(
        impl<$($g)*> Table for $t {
            fn write(&self, image: &mut crate::image::Writer<'_>, id: &mut u32, stop: &dyn Fn() -> bool) -> Option<()> { self.write_image_with(image, id, stop) }
            fn read(image: &crate::image::Reader, k: &mut usize, id: &mut u32) -> Option<Self> { Self::read_image(image, k, id) }
            fn adopt_image(&mut self, image: Self, retired: &mut Vec<Box<dyn Send>>) -> crate::collected::Adopt { self.adopt(image, retired) }
        }
    )+ };
}
table_impl!(
    [K: Codec + crate::collected::ImageKey + std::hash::Hash + Eq + Send + 'static, V: Codec + Send + 'static] ImageMap<K, V>,
    [V: Codec + Send + 'static] crate::collected::DenseImageMap<V>,
    [V: crate::collected::DensePodVal + Send] crate::collected::DensePodMap<V>,
    [] ImplTable,
    [] TraitTable,
);

impl Tcx {
    /// Invalidate declaration owners in the changed suffix, preserving the independent
    /// dependency graph and its type IDs. Derived query caches were never in the image.
    pub fn retain_collected_prefix(&mut self, first: usize) {
        self.declarations.retain_prefix(first);
        let keep = |d: &DefId| (d.0 as usize) < first;
        // the definitions from `first` on: a table keyed by DefId drops them without decoding the
        // retained rows of its image (ImageMap::keys_from / remove_from)
        let lo = first as u128;
        let impls = self.impls.keys_from(first);
        self.uncollect_impls(&impls);
        // (a list only the dropped impls had goes, as a build without them never made it)
        self.inherent.retain(|_, v| !v.is_empty()); self.trait_impls.retain(|_, v| !v.is_empty());
        self.impls_by_key.retain(|_, v| !v.is_empty());
        let mut gone: Vec<DefId> = self.sigs.keys_from(lo).into_iter().chain(self.adts.keys_from(lo)).copied().collect();
        gone.extend(impls);
        gone.extend(self.traits.keys_from(first));
        gone.extend(self.const_tys.keys_from(lo));
        // the dense tables cut their suffix first: a mapped one keeps a shorter view of its image
        // and decodes none of its rows (a removal per key would move each into the overlay)
        self.sigs.remove_from(lo); self.adts.remove_from(lo); self.adt_destructors.remove_from(lo);
        self.impls.remove_from(first); self.traits.remove_from(first);
        self.invalidate_check(&gone);
        self.impl_trait_bounds.remove_from(lo);
        self.nominal_region_contracts.remove_from(lo); self.contracts_waiting.remove_from(lo);
        self.ctor_sigs.remove_from(lo); self.opaques.retain(|d, _| keep(d));
        self.adt_destructors.retain(|_, v| keep(&v.did));
        self.destructor_impls.retain(|d, v| keep(d) && keep(v));
        self.async_fns = self.async_fns.snapshot().into_iter().filter(|(d, _)| keep(d))
            .fold(Default::default(), |out, (d, v)| { out.insert(d, v); out });
        for d in &mut self.lang_items.items { if d.as_ref().is_some_and(|d| !keep(d)) { *d = None; } }
        self.lang_items.by_def.retain(|d, _| keep(d));
    }

    pub fn collect_collected_suffix(&mut self, prog: &Program, first: usize) {
        assert_eq!(self.tys.ptr_bytes, prog.ptr_bytes,
            "collected Tcx pointer width ({}) differs from program ({})", self.tys.ptr_bytes, prog.ptr_bytes);
        // The retained methods and traits that lost a dropped item come first: their signature
        // cells are empty again and their region contracts follow the recreated items.
        let mut defs: Vec<_> = prog.collected_recollect.iter().copied()
            .filter(|d| matches!(prog.def(*d).kind, DefKind::AssocFn | DefKind::Trait)).collect();
        defs.extend((first..prog.defs.len()).map(|d| DefId(d as u32)));
        self.collect_added(prog, &defs, true);
        self.flush_errs();
        self.seal_collected_diagnostics();
        self.publish_collected();
    }

    pub fn verify_collected(&self, saved_prog: &Program, prog: &Program, rebuilt: &Self) {
        assert_eq!(self.tys.ptr_bytes, rebuilt.tys.ptr_bytes, "collected Tcx pointer width differs");
        let mut a_keys: Vec<_> = self.sigs.keys().copied().collect(); a_keys.sort_unstable();
        let mut b_keys: Vec<_> = rebuilt.sigs.keys().copied().collect(); b_keys.sort_unstable();
        assert_eq!(a_keys, b_keys, "collected signature definitions differ");
        for d in a_keys {
            // Demand the same declarations on both sides, never their bodies.
            if self.sigs[&d].get().is_some() || rebuilt.sigs[&d].get().is_some() {
                let a = self.signature_parts(saved_prog, d);
                let b = rebuilt.signature_parts(prog, d);
                let encode = |p: Option<&SigParts>| {
                    let mut w = Vec::new();
                    p.is_some().put(&mut w);
                    if let Some(p) = p {
                        // Variance is a derived memo; collection leaves it lazy.
                        p.sig.put(&mut w); p.self_sized.put(&mut w);
                        p.trait_bounds.put(&mut w);
                        p.ty_bounds.put(&mut w); p.errors.put(&mut w);
                    }
                    w
                };
                assert_eq!(self.tys.with_semantic_ids(|| encode(a)), rebuilt.tys.with_semantic_ids(|| encode(b)),
                    "collected signature differs: {}", prog.def_path(d));
            }
        }
        macro_rules! compare { ($($f:ident),+) => { $(
            assert!(self.tys.with_semantic_ids(|| crate::crate_image::encode(&self.$f)) ==
                rebuilt.tys.with_semantic_ids(|| crate::crate_image::encode(&rebuilt.$f)),
                "collected Tcx {} differs", stringify!($f));
        )+ }; }
        let mut a_keys: Vec<_> = self.const_tys.declaration_keys().collect(); a_keys.sort_unstable();
        let mut b_keys: Vec<_> = rebuilt.const_tys.declaration_keys().collect(); b_keys.sort_unstable();
        assert_eq!(a_keys, b_keys, "collected constant definitions differ");
        for d in a_keys {
            // as for signatures: the same declarations on both sides, only those demanded
            if self.const_tys.declaration(&d).unwrap().get().is_some() || rebuilt.const_tys.declaration(&d).unwrap().get().is_some() {
                // Lower before entering semantic encoding: lowering may intern new types.
                let a = self.const_decl(saved_prog, d, self.const_tys.declaration(&d).unwrap());
                let b = rebuilt.const_decl(prog, d, rebuilt.const_tys.declaration(&d).unwrap());
                let encode = |decl: &ConstDecl| {
                    let mut w = Vec::new();
                    decl.ty.put(&mut w); decl.region_contract.put(&mut w); decl.errors.put(&mut w);
                    w
                };
                assert_eq!(self.tys.with_semantic_ids(|| encode(a)), rebuilt.tys.with_semantic_ids(|| encode(b)),
                    "collected constant differs: {}", prog.def_path(d));
            }
        }
        {
            // A fed type is a query side effect (lowering an anonymous constant's expected type
            // feeds it on demand), so the set depends on what was demanded before the image was
            // recorded: the rebuild at boot has the entries its boot demanded, the image any the
            // recording run demanded later (also without any edit: the complete restore of an
            // unchanged program has them). What must hold: every entry of the rebuild is in the
            // image with the same type, and every other entry of the image names the same
            // definition on both sides (a prefix restore keeps no entry of a dropped definition).
            let (fa, fb) = (self.const_tys.fed_types(), rebuilt.const_tys.fed_types());
            let mut extra: Vec<DefId> = fa.keys().filter(|d| !fb.contains_key(d)).copied().collect();
            extra.sort_unstable();
            let identity = |p: &Program, d: DefId| (p.def(d).kind, p.def(d).sub, p.def_path(d));
            let moved: Vec<_> = extra.iter().filter(|d| {
                (d.0 as usize) >= prog.defs.len() || identity(saved_prog, **d) != identity(prog, **d)
            }).take(8).map(|d| format!("{}={}", d.0, saved_prog.def_path(*d))).collect();
            let missing: Vec<_> = fb.keys().filter(|d| !fa.contains_key(d)).take(8).map(|d| format!("{}={}", d.0, prog.def_path(*d))).collect();
            assert!(moved.is_empty() && missing.is_empty(),
                "collected anonymous constant types differ: image has {} entries, rebuild {}; not the same definition in the rebuild {:?}; missing from the image {:?}",
                fa.len(), fb.len(), moved, missing);
            let common = |m: &crate::fxhash::HashMap<DefId, TyId>| {
                let mut v: Vec<_> = m.iter().filter(|(d, _)| fb.contains_key(d)).map(|(d, t)| (*d, *t)).collect();
                v.sort_unstable_by_key(|(d, _)| *d); v
            };
            let (ca, cb) = (common(&fa), common(&fb));
            assert_eq!(self.tys.with_semantic_ids(|| crate::crate_image::encode(&ca)),
                rebuilt.tys.with_semantic_ids(|| crate::crate_image::encode(&cb)),
                "collected anonymous constant types differ");
        }
        compare!(ctor_sigs, adts, lang_items, adt_destructors, destructor_impls,
            nominal_region_contracts, contracts_waiting, inherent, trait_impls, impls_by_key,
            impl_trait_bounds, copy_trait);
        // the impl and trait tables by DefId (their slots follow each program's numbering)
        assert!(self.tys.with_semantic_ids(|| crate::crate_image::encode(&self.impls.sorted())) ==
            rebuilt.tys.with_semantic_ids(|| crate::crate_image::encode(&rebuilt.impls.sorted())), "collected Tcx impls differs");
        assert!(crate::crate_image::encode(&self.traits.sorted()) == crate::crate_image::encode(&rebuilt.traits.sorted()), "collected Tcx traits differs");
        assert_eq!(self.collected_errors, rebuilt.collected_errors, "collected declaration diagnostics differ");
    }

    /// Only declaration diagnostics decide whether collection completed cleanly. Later
    /// lazy/speculative queries can report errors for unused items; these are not a failure
    /// of the collected graph. SigParts keeps its own diagnostics for subsequent readers.
    pub(super) fn seal_collected_diagnostics(&mut self) {
        let mut errors = self.errors.clone();
        errors.extend(self.err_sink.get_mut().unwrap_or_else(|e| e.into_inner()).iter().cloned());
        self.collected_errors = Some(errors);
    }

    pub fn collected_image(&self) -> Option<Vec<u8>> {
        self.collected_image_with(&|| false)
    }

    /// `stop`: asked between the tables; yes drops the image (None) -- the recorder yields the
    /// unit lock to a waiting main thread (relax-compiler cache/collected.rs).
    pub fn collected_image_with(&self, stop: &dyn Fn() -> bool) -> Option<Vec<u8>> {
        Some(self.collected_writer_with(stop)?.finish())
    }

    pub fn collected_writer_with(&self, stop: &dyn Fn() -> bool) -> Option<crate::image::Writer<'_>> {
        let errors = self.collected_errors.as_ref()?;
        if !errors.is_empty() { return None; }
        let mut w = Vec::new();
        TCX_IMAGE_VERSION.put(&mut w);
        macro_rules! put_one {
            (errors) => { errors.put(&mut w) };
            ($f:ident) => { self.$f.put(&mut w) };
        }
        macro_rules! put { ($($f:ident),+) => { $(put_one!($f);)+ }; }
        fields!(put);
        let mut image = crate::image::Writer::default();
        image.add_bytes(0, w);
        if stop() { return None; }
        let mut id = 2;
        let tr = std::env::var_os("RELAX_COLLECTED_TRACE").is_some();
        let mut t = std::time::Instant::now();
        let mut lap = |what: &str| if tr { eprintln!("tcx-writer: {what} {:.1} ms", t.elapsed().as_secs_f64() * 1e3); t = std::time::Instant::now(); };
        macro_rules! table { ($($f:ident),+) => { $(Table::write(&self.$f, &mut image, &mut id, stop)?; lap(stringify!($f));)+ }; }
        tables!(table);
        self.const_tys.write_image(&mut image, &mut id);
        self.contracts_waiting.write_image(&mut image, &mut id);
        lap("const_tys+contracts");
        // The interner last (its section stays the second): other threads may intern while this
        // runs (a mid-run encode), and every type, region, list and constant the tables
        // above name was interned before its count is read, so the image is consistent.
        if stop() { return None; }
        image.insert_image(1, 1, std::sync::Arc::new(self.tys.collected_writer_with(stop)?));
        lap("interner");
        Some(image)
    }

    /// As Program::adopt_collected, for the declaration tables and type interner of the Tcx image
    /// `bytes` (`collected_writer_with`).
    pub fn adopt_collected(&mut self, bytes: &'static [u8], retired: &mut Vec<Box<dyn Send>>, mut note: impl FnMut(&'static str, crate::collected::Adopt)) -> Option<()> {
        let image = crate::image::Reader::new(bytes)?;
        if u32::get(&mut Decode::new(image.bytes(0, 0)?))? != TCX_IMAGE_VERSION { return None; }
        // (the interner's mapped rows are the image's section 1; its arena chunks below them are freed)
        note("types", self.tys.adopt_collected(image.bytes(1, 1)?));
        let (mut k, mut id) = (2, 2);
        macro_rules! table { ($($f:ident),+) => { $({
            let t = Table::read(&image, &mut k, &mut id)?;
            note(stringify!($f), Table::adopt_image(&mut self.$f, t, retired));
        })+ }; }
        tables!(table);
        let t = ConstTypes::read_image(&image, &mut k, &mut id)?;
        note("const_tys", self.const_tys.adopt(t, retired));
        let t = crate::collected::ImageSet::read_image(&image, &mut k, &mut id)?;
        note("contracts_waiting", self.contracts_waiting.adopt(t, retired));
        (k == image.len()).then_some(())
    }

    pub fn restore_collected(bytes: &'static [u8], files: usize, crates: usize, ptr_bytes: u32) -> Option<Self> {
        let image = crate::image::Reader::new(bytes)?;
        let mut r = Decode::new(image.bytes(0, 0)?);
        if u32::get(&mut r)? != TCX_IMAGE_VERSION { return None; }
        let tys = Types::restore_collected(image.bytes(1, 1)?)?;
        if tys.ptr_bytes != ptr_bytes { return None; }
        let mut t = Self::with_types(tys);
        macro_rules! get { ($($f:ident),+) => { $(t.$f = Codec::get(&mut r)?;)+ }; }
        fields!(get);
        if !r.bytes.is_empty() { return None; }
        let (mut k, mut id) = (2, 2);
        macro_rules! table { ($($f:ident),+) => { $(t.$f = Table::read(&image, &mut k, &mut id)?;)+ }; }
        tables!(table);
        t.const_tys = ConstTypes::read_image(&image, &mut k, &mut id)?;
        t.contracts_waiting = crate::collected::ImageSet::read_image(&image, &mut k, &mut id)?;
        if k != image.len() { return None; }
        // Epochs and derived variance/query memos belong to this process. Re-publish the
        // declaration input once, just as collect does, rather than persisting boot counts.
        t.queries.register_files(files);
        t.queries.register_crates(crates);
        t.collected_errors = Some(t.errors.clone());
        t.publish_collected();
        Some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crate collected as a suffix over its dependencies' declarations, its impl headers,
    /// impl bounds, ADTs, region contracts and destructors lowered on the pool, holds what a
    /// collection of the whole program holds, on the pool or on one thread: headers that
    /// read an earlier impl of the crate (an associated type or constant in a header or a field)
    /// are lowered again in impl order.
    #[test]
    fn a_suffix_collected_on_the_pool_is_the_whole_collection() {
        let mut source = String::from("#![no_std]
            pub trait Name { type Is; const LEN: usize; }
            pub struct Of<T>(pub T);
            pub trait Mark<T> {}");
        for i in 0..24 {
            // (`S{i}`'s header and field name items of the impl before it)
            let before = if i == 0 { "u8".to_string() } else { format!("<S{} as Name>::Is", i - 1) };
            let len = if i == 0 { "2".to_string() } else { format!("{{ <S{} as Name>::LEN }}", i - 1) };
            source.push_str(&format!("
                pub struct S{i} {{ pub a: {before}, pub b: [u8; {len}] }}
                impl Name for S{i} {{ type Is = u16; const LEN: usize = {i} + 1; }}
                impl Mark<{before}> for Of<S{i}> {{}}
                impl S{i} {{ pub fn get(&self) -> u8 {{ self.b[0] }} }}
                pub trait Sub{i}: Name + 'static {{}}
                pub type Ref{i}<'a> = &'a S{i};
                impl<T: Sub{i} + Mark<S{i}>> Mark<(T, S{i})> for S{i} {{}}
                impl Drop for S{i} {{ fn drop(&mut self) {{}} }}"));
        }
        let (prog, mut tcx, user) = crate::borrowck::mir_source_tests::load_source(&source, 2021, "suffix");
        let mut whole = Tcx::new();
        whole.collect(&prog);
        let pool = crate::preload::SINGLE.with(|s| s.replace(true));
        let mut one_thread = Tcx::new();
        one_thread.collect(&prog);
        crate::preload::SINGLE.with(|s| s.set(pool));
        whole.verify_collected(&prog, &prog, &one_thread);
        let s7 = DefId(prog.defs.iter().position(|d| d.krate == user && prog.syms.str(d.name) == "S7").unwrap() as u32);
        let dropper = whole.destructor_impls[&s7];
        assert_eq!(whole.impl_trait(&prog, dropper), whole.lang_items.get(LangItem::Drop), "S7's Drop impl");
        assert_eq!(prog.def(whole.adt_destructor(s7).unwrap().did).parent, dropper, "and its drop method");
        let bounded = prog.impls.iter().find(|im| prog.def(im.def).krate == user && whole.impl_trait_bounds.get(&im.def).is_some()).unwrap().def;
        assert_eq!(whole.impl_trait_bounds[&bounded].iter().map(|(p, t, a)| (*p, prog.name(*t), a.len())).collect::<Vec<_>>(),
            [(0, "Sub0", 0), (0, "Mark", 1)], "an impl's written bounds, in their order");
        let first = prog.defs.iter().position(|d| d.krate == user).unwrap();
        assert!(prog.defs.iter().skip(first).all(|d| d.krate == user), "the crate is the program's suffix");
        tcx.retain_collected_prefix(first);
        assert!(!tcx.impls.keys().any(|d| d.0 as usize >= first), "the suffix is dropped");
        tcx.collect_collected_suffix(&prog, first);
        assert!(tcx.errors.is_empty() && whole.errors.is_empty(), "{:?} {:?}", tcx.errors, whole.errors);
        tcx.verify_collected(&prog, &prog, &whole);
    }

    /// The orphan rules over a check's crates, in slices on the pool, give each impl's error once
    /// and in impl order, as one thread does.
    #[test]
    fn orphan_errors_on_the_pool_are_in_impl_order() {
        let session = std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-orphan-pool-{}-{}", std::process::id(), crate::unique_test_suffix()));
        std::fs::create_dir(&root).unwrap();
        let source = root.join("lib.rs");
        // (every third impl is local and fine; the others are on a primitive)
        let mut text = String::from("#![no_std]\n");
        for i in 0..60 { text.push_str(&if i % 3 == 0 { format!("pub struct S{i}; impl S{i} {{}}\n") } else { "impl u16 {}\n".to_string() }); }
        std::fs::write(&source, text).unwrap();
        let mut prog = Program::new(&session);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        prog.resolve_imports();
        std::fs::remove_dir_all(root).unwrap();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = Tcx::new();
        tcx.collect_declarations(&prog);
        let pooled = tcx.orphan_errors_pooled(&prog, Some(&[0]));
        assert_eq!(pooled, tcx.orphan_errors_of(&prog, Some(&[0])), "the pool's errors");
        let lines: Vec<u32> = pooled.iter().map(|(d, ..)| prog.def(*d).item.0).collect();
        assert_eq!(pooled.len(), 40, "one error per impl on a primitive: {pooled:?}");
        assert!(lines.windows(2).all(|w| w[0] < w[1]), "in impl order: {lines:?}");
        assert!(tcx.orphan_errors_pooled(&prog, Some(&[])).is_empty(), "no crate asked");
    }

    #[test]
    fn collected_tcx_preserves_32bit_ptr_bytes_and_rejects_width_mismatch() {
        let session = std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-collected-width-{}-{}", std::process::id(), crate::unique_test_suffix()));
        std::fs::create_dir(&root).unwrap();
        let source = root.join("lib.rs");
        std::fs::write(&source, "#![no_std]\npub struct Buf { pub bytes: [u8; 16] }").unwrap();
        let mut prog = Program::new(&session);
        prog.ptr_bytes = 4;
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        std::fs::remove_dir_all(root).unwrap();
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let buf = DefId(prog.defs.iter().position(|d| prog.syms.str(d.name) == "Buf").unwrap() as u32);
        let field_len = |tcx: &Tcx| {
            let field = &tcx.adts[&buf].variants[0].fields[0];
            let TyKind::Array(_, len) = tcx.tys.kind(field.ty) else { panic!("expected an array field") };
            len.try_to_target_usize(&tcx.tys)
        };
        assert_eq!(field_len(&tcx), Some(16), "collected array length");
        let bytes = Box::leak(tcx.collected_image().unwrap().into_boxed_slice());
        let restore = |width| Tcx::restore_collected(bytes, prog.files.len(), prog.crates.len(), width);
        assert!(restore(8).is_none(), "64-bit program accepted a 32-bit image");
        let restored = restore(4).expect("matching 32-bit image");
        assert_eq!(restored.tys.ptr_bytes, 4);
        assert_eq!(field_len(&restored), Some(16), "restored array length");
    }

    /// Constants lowered on another thread while images are taken: every declaration an image
    /// holds lowered has its anonymous constant's type in it (a declaration's lowering feeds it
    /// before its cell is set; an image that read the fed types first held declarations lowered
    /// in between without it, and a restore typing such a constant panicked).
    #[test]
    fn images_taken_while_constants_lower_hold_their_constants_types() {
        let session = std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("n01-collected-fed-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("lib.rs");
        // one anonymous constant each: its type's length (the initializer has none)
        let consts: String = (0..2000).map(|i| format!("pub const C{i}: [u8; {}] = [{}];\n", 1, i % 200)).collect();
        std::fs::write(&source, format!("#![no_std]\n#[lang = \"sized\"] pub trait Sized {{}}\n{consts}")).unwrap();
        let mut prog = Program::new(&session);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let defs = |kind: DefKind| -> Vec<DefId> { (0..prog.defs.len()).map(|i| DefId(i as u32)).filter(|d| prog.def(*d).kind == kind).collect() };
        let decls = defs(DefKind::Const);
        let anon_of: crate::fxhash::HashMap<DefId, DefId> = defs(DefKind::AnonConst).into_iter()
            .map(|a| (crate::borrowck::body::root_owner(&prog, a), a)).collect();
        assert_eq!((decls.len(), anon_of.len()), (2000, 2000));
        // the declarations an image holds lowered, each with its constant's type
        let check = |k: usize, bytes: Vec<u8>| -> usize {
            let restored = Tcx::restore_collected(Box::leak(bytes.into_boxed_slice()), prog.files.len(), prog.crates.len(), prog.ptr_bytes)
                .unwrap_or_else(|| panic!("image {k} did not restore"));
            decls.iter().filter(|d| restored.const_tys.declaration(d).unwrap().get().is_some()).inspect(|d| {
                assert!(restored.const_tys.fed_type(&anon_of[d]).is_some(), "image {k} holds `{}` without the type of its length", prog.def_path(**d));
            }).count()
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (done, started) = (AtomicBool::new(false), AtomicUsize::new(0));
        let mut images = 0;
        // each side waits on the other: a panic on either lets the other run out (the lowering
        // free, the images to its end) before the scope joins and raises it, never a hang
        struct OnDrop<F: FnMut()>(F);
        impl<F: FnMut()> Drop for OnDrop<F> { fn drop(&mut self) { (self.0)() } }
        std::thread::scope(|s| {
            // 40 constants at a time, each batch once the next image has begun: every image is
            // taken while constants lower (50 of them)
            s.spawn(|| {
                let _done = OnDrop(|| done.store(true, Ordering::Release));
                for (i, &d) in decls.iter().enumerate() {
                    while started.load(Ordering::Acquire) <= i / 40 { std::thread::yield_now(); }
                    tcx.const_ty(&prog, d).unwrap();
                }
            });
            let _free = OnDrop(|| started.store(usize::MAX, Ordering::Release));
            while !done.load(Ordering::Acquire) {
                started.fetch_add(1, Ordering::Release);
                images += 1;
                check(images, tcx.collected_image().unwrap_or_else(|| panic!("image {images} was not taken")));
            }
        });
        assert_eq!(check(images + 1, tcx.collected_image().expect("the image taken after the lowering")), 2000);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A Tcx image of another version is neither restored nor adopted; one of this version holds
    /// the compact ADTs and signatures (interned parameter lists, cold parts) as collected.
    #[test]
    fn tcx_collected_rejects_the_version_before_and_roundtrips_compact_adt_and_sig() {
        use crate::tcx::compact_tests::{collect_fixture, named};
        let (prog, mut tcx) = collect_fixture(r#"#![no_std]
            #[lang = "sized"] pub trait Sized {}
            pub struct S { pub x: u32, pub y: u8 }
            pub fn plain(x: u32, y: S) -> u32 { x }
            pub fn generic<'a, T>(x: &'a T, n: u32) -> &'a T { x }
            #[rustc_layout_scalar_valid_range_start(1)]
            #[repr(transparent)]
            pub struct NZ(u32);
            pub enum E { A(u8), B }
        "#);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let (plain, generic) = (named(&prog, "plain"), named(&prog, "generic"));
        for d in [plain, generic] { let _ = tcx.fn_item_sig(&prog, d).unwrap(); }
        let bytes: &'static [u8] = Box::leak(tcx.collected_image().unwrap().into_boxed_slice());
        let version_at = crate::image::Reader::new(bytes).unwrap().bytes(0, 0).unwrap().as_ptr() as usize - bytes.as_ptr() as usize;
        assert_eq!(bytes[version_at..version_at + 4], TCX_IMAGE_VERSION.to_le_bytes(), "the image starts with its version");
        let mut old = bytes.to_vec();
        old[version_at..version_at + 4].copy_from_slice(&(TCX_IMAGE_VERSION - 1).to_le_bytes());
        let old: &'static [u8] = Box::leak(old.into_boxed_slice());
        assert!(Tcx::restore_collected(old, prog.files.len(), prog.crates.len(), prog.ptr_bytes).is_none(), "an older image is not restored");
        let mut retired: Vec<Box<dyn Send>> = Vec::new();
        assert!(tcx.adopt_collected(old, &mut retired, |_, _| {}).is_none(), "an older image is not adopted");

        let restored = Tcx::restore_collected(bytes, prog.files.len(), prog.crates.len(), prog.ptr_bytes).expect("this version restores");
        tcx.verify_collected(&prog, &prog, &restored);
        for d in [plain, generic] {
            let (a, b) = (tcx.fn_item_sig(&prog, d).unwrap(), restored.fn_item_sig(&prog, d).unwrap());
            assert_eq!(a.params(&tcx.tys).len(), 2, "two params");
            assert_eq!(a.params, b.params, "the interned parameter list keeps its id");
            assert_eq!((a.cold.is_some(), a.flags, a.bound_regions), (b.cold.is_some(), b.flags, b.bound_regions), "the signature round-trips");
        }
        assert!(restored.fn_item_sig(&prog, plain).unwrap().cold.is_none() && restored.fn_item_sig(&prog, generic).unwrap().cold.is_some(), "cold parts as collected");
        let adt = |t: &Tcx, n: &str| t.adts.get(&named(&prog, n)).cloned().unwrap();
        assert_eq!(adt(&restored, "NZ").valid_start(), Some(1), "the valid range round-trips");
        let repr = |n: &str| { let a = adt(&restored, n); (a.repr_c, a.repr_transparent) };
        assert_eq!((repr("NZ"), repr("S")), ((false, true), (false, false)), "transparent is a repr of its own");
        assert!(adt(&restored, "S").cold.is_none(), "a plain struct stays without a cold part");
        assert_eq!(adt(&restored, "E").variants.iter().map(|v| v.fields.len()).collect::<Vec<_>>(), [1, 0], "E's variants");
        let types: &'static [u8] = Box::leak(tcx.collected_image().unwrap().into_boxed_slice());
        tcx.adopt_collected(types, &mut retired, |_, _| {}).expect("this version is adopted");
        tcx.verify_collected(&prog, &prog, &restored);
        assert_eq!(tcx.fn_item_sig(&prog, generic).unwrap().params, restored.fn_item_sig(&prog, generic).unwrap().params, "the adopted signature");
    }

    /// The impl table is indexed by `Def::sub`, never by DefId order: an impl in a method body is
    /// numbered after the impls that follow its owner. Each impl's row answers by its slot, the
    /// trait table by the trait's; a suffix dropped from a collected image (a mapped table: its
    /// view cut) and collected again holds what a whole collection holds, and the tables adopt
    /// the image written from them.
    #[test]
    fn impl_table_dense_sub_index_parity_and_nested_body_impls() {
        use crate::tcx::compact_tests::named;
        let session = std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("relax-impl-table-{}", crate::unique_test_suffix()));
        std::fs::create_dir_all(&root).unwrap();
        let (dep_path, user_path) = (root.join("dep.rs"), root.join("user.rs"));
        std::fs::write(&dep_path, r#"#![no_std]
            #[lang = "sized"] pub trait Sized {}
            pub trait Name { fn name(&self) -> u32; }
            pub trait Loud: Name {}
            pub struct A;
            impl A {
                pub fn make(&self) -> u32 {
                    struct Inner;
                    impl Name for Inner { fn name(&self) -> u32 { 7 } }
                    0
                }
            }
            impl Name for A { fn name(&self) -> u32 { 1 } }
            impl Loud for A {}
        "#).unwrap();
        std::fs::write(&user_path, r#"#![no_std]
            pub struct B<T>(pub T);
            impl<T> dep::Name for B<T> { fn name(&self) -> u32 { 2 } }
            impl B<u8> { pub fn run(&self) -> u32 { struct Deep; impl dep::Name for Deep { fn name(&self) -> u32 { 9 } } 0 } }
            pub trait Own: dep::Loud {}
            impl Own for dep::A {}
        "#).unwrap();
        let mut prog = Program::new(&session);
        let cfg = || crate::cfg::CfgSet::host(&session, &[]);
        let dep = prog.load_crate("dep", dep_path.to_str().unwrap(), 2021, cfg(), vec![]).unwrap();
        let dep_name = prog.syms.intern("dep");
        let user = prog.load_crate("user", user_path.to_str().unwrap(), 2021, cfg(), vec![(dep_name, dep)]).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let mut whole = Tcx::new();
        whole.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let first = prog.defs.iter().position(|d| d.krate == user).unwrap();

        // the nested impls are numbered out of DefId order
        let order: Vec<(usize, u32)> = prog.impls.iter().enumerate().map(|(s, im)| (s, im.def.0)).collect();
        assert!(order.windows(2).any(|w| w[0].1 > w[1].1), "an impl in a body breaks DefId order: {order:?}");
        let (name, loud, own) = (named(&prog, "Name"), named(&prog, "Loud"), named(&prog, "Own"));
        let impl_for = |ty: &str, td: Option<DefId>| prog.impls.iter().map(|im| im.def)
            .find(|&d| tcx.impl_trait(&prog, d) == td && matches!(tcx.tys.kind(tcx.impl_self(&prog, d).unwrap()), TyKind::Adt(a, ..) if *a == named(&prog, ty))).unwrap();
        for (s, im) in prog.impls.iter().enumerate() {
            let row = tcx.impl_row(&prog, im.def).expect("every impl has a header");
            assert_eq!((prog.def(im.def).sub as usize, tcx.impls.row(s)), (s, Some(row)), "impl {s}: its row by its slot");
        }
        let (inner, deep, inherent) = (impl_for("Inner", Some(name)), impl_for("Deep", Some(name)), impl_for("A", None));
        assert_eq!((tcx.impl_trait(&prog, inherent), tcx.impl_trait_args(&prog, inherent)), (None, &[][..]), "an inherent impl has no trait");
        assert_eq!(tcx.impl_trait_regions(&prog, inherent), Some(RegionArgsId::EMPTY));
        let mut name_impls = tcx.trait_impls_of(&prog, name).to_vec();
        name_impls.sort_unstable();
        assert_eq!(name_impls.len(), 4, "Inner, A, B<T>, Deep: {name_impls:?}");
        assert!(name_impls.contains(&inner) && name_impls.contains(&deep));
        assert_eq!(tcx.trait_closure(&prog, own), Some(&[own, loud, name][..]), "a trait's supertraits, transitively");
        assert!(tcx.trait_impls_of(&prog, named(&prog, "A")).is_empty() && tcx.impl_row(&prog, named(&prog, "A")).is_none(), "no trait, no impl");

        // a mapped image's suffix: dropped without a copy, collected again
        let bytes: &'static [u8] = Box::leak(tcx.collected_image().unwrap().into_boxed_slice());
        let mut restored = Tcx::restore_collected(bytes, prog.files.len(), prog.crates.len(), prog.ptr_bytes).expect("restores");
        restored.verify_collected(&prog, &prog, &whole);
        for t in [&mut tcx, &mut restored] {
            t.retain_collected_prefix(first);
            assert!(t.impls.keys().all(|d| (d.0 as usize) < first) && t.impl_row(&prog, deep).is_none() && t.impl_row(&prog, inner).is_some(), "the suffix's impls are dropped");
            assert!(t.trait_closure(&prog, own).is_none() && !t.trait_impls_of(&prog, name).contains(&deep), "and its traits and impls of the prefix's traits");
            assert!(t.impls.iter().all(|(d, _)| t.impl_row(&prog, d).is_some()));
            t.collect_collected_suffix(&prog, first);
            assert!(t.errors.is_empty(), "{:?}", t.errors);
            t.verify_collected(&prog, &prog, &whole);
        }
        assert!(restored.trait_impls_of(&prog, name).contains(&deep) && restored.impl_trait(&prog, deep) == Some(name));

        // the tables adopt the image written from them: the same rows, read in place
        let types: &'static [u8] = Box::leak(tcx.collected_image().unwrap().into_boxed_slice());
        let (mut retired, mut outcomes): (Vec<Box<dyn Send>>, Vec<_>) = (Vec::new(), Vec::new());
        tcx.adopt_collected(types, &mut retired, |n, how| outcomes.push((n, how))).expect("adopted");
        for table in ["impls", "traits", "sigs", "adts"] {
            assert!(outcomes.iter().any(|(n, how)| *n == table && matches!(how, crate::collected::Adopt::Adopted(_))), "{table}: {outcomes:?}");
        }
        assert!(outcomes.iter().all(|(_, how)| !matches!(how, crate::collected::Adopt::Dirty | crate::collected::Adopt::Mismatch)), "{outcomes:?}");
        assert_eq!(tcx.impls.heap_bytes(), 0, "the adopted rows are the image's");
        tcx.verify_collected(&prog, &prog, &whole);
        assert_eq!((tcx.impl_trait(&prog, deep), tcx.trait_closure(&prog, own)), (Some(name), Some(&[own, loud, name][..])));
        // a gone impl leaves only its own row (and its trait's list)
        tcx.invalidate_check(&[inner]);
        assert!(tcx.impl_row(&prog, inner).is_none() && tcx.impl_row(&prog, deep).is_some() && !tcx.trait_impls_of(&prog, name).contains(&inner));
        assert_eq!(tcx.impls.len(), prog.impls.len() - 1);
    }

    #[test]
    fn round38_collected_native_declarations_restore() {
        let session = std::sync::Arc::new(crate::Session::default());
        let root = std::env::temp_dir().join(format!("n01-collected-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("lib.rs");
        std::fs::write(&source, r#"#![no_std]
            #[lang = "sized"] pub trait Sized {}
            pub struct Array<'a, const N: usize> { pub value: &'a [u8; N] }
            pub trait View { fn view<'a>(&'a self) -> impl Sized; }
            pub fn borrow<'a, const N: usize>(x: &'a Array<'a, N>) -> &'a [u8; N] { x.value }
            pub fn closure() { let _f = |x: u8| x; }
        "#).unwrap();
        let mut prog = Program::new(&session);
        prog.load_crate("fixture", source.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let mut tcx = Tcx::new();
        tcx.collect(&prog);
        let def = DefId(prog.defs.iter().position(|d| prog.syms.str(d.name) == "borrow").unwrap() as u32);
        let _ = tcx.fn_item_sig(&prog, def).unwrap();
        let program_image = prog.collected_image().unwrap();
        let types_image = tcx.collected_image().unwrap();
        let pre = [crate::preload::PreCrate { is_bin: false, harness: false, name: "fixture".into(),
            root: source.to_str().unwrap().into(), edition: 2021, cfg: crate::cfg::CfgSet::host(&session, &[]),
            deps: vec![], proc_macro: false, image_deps: vec![], image_dep_names: vec![] }];
        let restored_prog = Program::restore_collected(&session, Box::leak(program_image.into_boxed_slice()), &pre,
            |_, _, _, meta| prog.file_paths.iter().position(|path| *path == meta.path).and_then(|i| crate::parser::parse_owned(&session, prog.files[i].src.to_vec(), 2021).ok())).unwrap();
        let restored_tcx = Tcx::restore_collected(Box::leak(types_image.into_boxed_slice()), restored_prog.files.len(), restored_prog.crates.len(), restored_prog.ptr_bytes).unwrap();
        prog.verify_collected(&restored_prog);
        tcx.verify_collected(&prog, &restored_prog, &restored_tcx);
        // the running tables adopt the images written from them: same declarations, read in place
        {
            let mut retired: Vec<Box<dyn Send>> = Vec::new();
            let mut outcomes = Vec::new();
            let (program_bytes, types_bytes): (&'static [u8], &'static [u8]) = (
                Box::leak(prog.collected_image().unwrap().into_boxed_slice()), Box::leak(tcx.collected_image().unwrap().into_boxed_slice()));
            let before = tcx.fn_item_sig(&prog, def).unwrap().bound_regions.clone();
            prog.adopt_collected(program_bytes, &mut retired, |n, how| outcomes.push((n, how))).unwrap();
            tcx.adopt_collected(types_bytes, &mut retired, |n, how| outcomes.push((n, how))).unwrap();
            assert!(outcomes.iter().any(|(n, how)| *n == "sigs" && matches!(how, crate::collected::Adopt::Adopted(_))), "{outcomes:?}");
            assert!(outcomes.iter().any(|(n, how)| *n == "item_defs" && matches!(how, crate::collected::Adopt::Adopted(_))), "{outcomes:?}");
            assert!(outcomes.iter().all(|(_, how)| !matches!(how, crate::collected::Adopt::Dirty | crate::collected::Adopt::Mismatch)), "{outcomes:?}");
            prog.verify_collected(&restored_prog);
            tcx.verify_collected(&prog, &restored_prog, &restored_tcx);
            assert_eq!(tcx.fn_item_sig(&prog, def).unwrap().bound_regions, before);
        }
        let (child, (file, node)) = prog.def_nodes().find(|(_, (_, node))| matches!(node, crate::def_collector::NodeId::Closure(_))).unwrap();
        assert_eq!(restored_prog.node_def_in_owner(Some(prog.def(child).parent), file, node), Some(child));
        assert!(!restored_prog.impl_trait_in_trait_data.is_empty());
        assert_eq!(restored_tcx.fn_item_sig(&restored_prog, def).unwrap().bound_regions,
            tcx.fn_item_sig(&prog, def).unwrap().bound_regions);
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// Const/static declarations and anonymous types share one mapped definition table.
/// The overlay contains only anonymous types fed by shared lowering; checkpointing folds
/// it into that table. Undemanded declaration cells stay empty across an image round trip.
#[derive(Default)]
pub(super) struct ConstTypes {
    image: ImageMap<DefId, ConstType>,
    added: crate::conc::ShardMap<DefId, TyId>,
}

#[derive(Clone)]
enum ConstType {
    Declaration(std::sync::OnceLock<Box<ConstDecl>>),
    Fed(TyId),
}
crate::collected_enum!(ConstType; 0 => Declaration(cell), 1 => Fed(ty));

impl ConstTypes {
    pub(super) fn declaration(&self, d: &DefId) -> Option<&std::sync::OnceLock<Box<ConstDecl>>> {
        match self.image.get(d)? { ConstType::Declaration(cell) => Some(cell), ConstType::Fed(_) => None }
    }
    pub(super) fn insert_declaration(&mut self, d: DefId) {
        self.image.insert(d, ConstType::Declaration(Default::default()));
    }
    pub(super) fn fed_type(&self, d: &DefId) -> Option<TyId> {
        self.added.get(d).or_else(|| match self.image.get(d)? {
            ConstType::Fed(ty) => Some(*ty), ConstType::Declaration(_) => None,
        })
    }
    pub(super) fn feed(&self, d: DefId, ty: TyId) { self.added.insert(d, ty); }
    fn declaration_keys(&self) -> impl Iterator<Item = DefId> + '_ {
        self.image.iter().filter_map(|(d, v)| matches!(v, ConstType::Declaration(_)).then_some(*d))
    }
    fn fed_types(&self) -> crate::fxhash::HashMap<DefId, TyId> {
        let mut out: crate::fxhash::HashMap<_, _> = self.image.iter().filter_map(|(d, v)| match v {
            ConstType::Fed(ty) => Some((*d, *ty)), ConstType::Declaration(_) => None,
        }).collect();
        out.extend(self.added.snapshot()); out
    }
    /// The keys from definition `lo` on (ImageMap::keys_from).
    fn keys_from(&self, lo: u128) -> Vec<DefId> {
        let mut out: Vec<DefId> = self.image.keys_from(lo).into_iter().copied().collect();
        out.extend(self.added.snapshot().into_keys().filter(|d| d.0 as u128 >= lo));
        out
    }
    /// Drops `gone`'s entries (a removal per key: the image's other rows stay undecoded).
    pub(super) fn remove_all(&mut self, gone: &crate::fxhash::HashSet<DefId>) {
        for d in gone { self.image.remove(d); }
        self.added.retain(|d, _| !gone.contains(d));
    }
    pub(super) fn reset_declarations_with_misses(&mut self) {
        // Include persisted misses in entries not yet decoded in this process.
        for value in self.image.values_mut() {
            if let ConstType::Declaration(cell) = value {
                if cell.get().is_some_and(|decl| !decl.misses.is_empty()) { *cell = Default::default(); }
            }
        }
    }
    /// The declarations are read before the fed types: a declaration's lowering feeds its
    /// anonymous constants before its cell is set, so the fed types taken after hold every one
    /// a declaration taken names. (Taken the other way, a mid-run record while a background
    /// check lowered constants held a declaration without its constants' types: the restore's
    /// holder is lowered already and feeds nothing, and typing such a constant panicked, its
    /// holder never fed it.) Always a copy: a write in place reads the declarations after.
    fn write_image(&self, image: &mut crate::image::Writer<'_>, id: &mut u32) {
        let mut table = self.image.clone();
        let added = self.added.snapshot();
        table.extend(added.into_iter().map(|(d, ty)| (d, ConstType::Fed(ty))));
        table.write_image(image, id);
    }
    fn read_image(image: &crate::image::Reader, k: &mut usize, id: &mut u32) -> Option<Self> {
        Some(Self { image: ImageMap::read_image(image, k, id)?, added: Default::default() })
    }
    /// As ImageMap::adopt; fed types the image folded in make the written table a copy, so
    /// a table with any stays as it is.
    fn adopt(&mut self, image: Self, retired: &mut Vec<Box<dyn Send>>) -> crate::collected::Adopt {
        if !self.added.snapshot().is_empty() { return crate::collected::Adopt::Dirty; }
        self.image.adopt(image.image, retired)
    }
}
