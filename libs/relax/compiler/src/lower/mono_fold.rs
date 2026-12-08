//! Layout-canonical slot keys: instances whose code depends only on a type's size and alignment
//! share one slot. Drop glue of a type that needs no drop is `()`'s; drop glue of a plain struct
//! or tuple whose one droppable field sits at offset 0 is that field's; `Box<T>::drop` and
//! `Vec<T>::drop` of a `T` that needs no drop, and `Layout::new::<T>()`, are those of a built-in
//! type with `T`'s size and alignment. `Unit::fn_id` rewrites a key here before it looks the
//! slot up, so every caller of the same shape reaches the same code.
//!
//! A key is rewritten only when the answer cannot change under it: never for a type a live
//! session can edit, a provided crate's type, an open or erroneous type, or a coroutine.

use crate::jit::{FnKey, Unit, GLUE_DROP};
use crate::lang_items::LangItem;
use crate::program::{DefId, DefKind, Prim};
use crate::tcx::Tcx;
use crate::types::{TyId, TyKind, TypeFlags};

/// Whether keys are folded (RELAX_NO_MONO_FOLD turns it off, for a comparison run).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_NO_MONO_FOLD").is_none())
}

/// The built-in type with exactly this size and alignment, for an alignment of 1, 2, 4, 8 or 16
/// and a size that is a multiple of it; None for any other pair (the caller keeps its key).
/// A zero size folds only at alignment 1: `align_of` of the instance stays the type's own.
/// The answer depends on the pair alone, so a key made from it is the same in every session.
pub(crate) fn canonical_pod_ty(tcx: &Tcx, size: u32, align: u32) -> Option<TyId> {
    if size == 0 {
        return (align == 1).then_some(tcx.tys.unit);
    }
    let elem = match align {
        1 => tcx.tys.u8_,
        2 if size % 2 == 0 => tcx.tys.prim(Prim::U16),
        4 if size % 4 == 0 => tcx.tys.u32_,
        8 if size % 8 == 0 => tcx.tys.u64_,
        16 if size % 16 == 0 => tcx.tys.prim(Prim::U128),
        _ => return None,
    };
    let count = (size / align) as u64;
    if count == 1 { Some(elem) } else { Some(tcx.tys.mk_array(elem, tcx.tys.const_usize(count))) }
}

/// Whether a key naming `t` may be folded: `t` is closed and free of errors, holds no coroutine
/// and no provided crate's type, and (in a live session) nothing in it is defined in a source
/// file the session watches. An edit to a watched type (its fields, a new `Drop` impl) then
/// never meets a slot that was folded from the type's earlier shape.
pub(crate) fn is_fold_safe_ty(u: &Unit, t: TyId) -> bool {
    if u.tcx.tys.flags(t).intersects(TypeFlags::HAS_TY_PARAM | TypeFlags::HAS_INFER | TypeFlags::HAS_ERROR) {
        return false;
    }
    // (a live session is one whose options say so, or one a reload driver marked live)
    let live = u.prog.session.options.live
        || crate::layout::LIVE_SESSION.load(std::sync::atomic::Ordering::Relaxed);
    fold_safe_walk(u, t, live)
}

fn fold_safe_walk(u: &Unit, t: TyId, live: bool) -> bool {
    let tys = &u.tcx.tys;
    let watched_file = |file: u32| live && crate::reload::own_source_file(&u.prog, file);
    let watched = |d: DefId| watched_file(u.prog.def(d).file);
    let all = |v: &[TyId]| v.iter().all(|x| fold_safe_walk(u, *x, live));
    match tys.kind(t) {
        TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::Const(_) => true,
        TyKind::Tuple(v) => all(tys.list(*v)),
        TyKind::Array(e, _) | TyKind::Slice(e) | TyKind::Ref(_, e, _) | TyKind::Ptr(_, e) => fold_safe_walk(u, *e, live),
        TyKind::Adt(d, v, _) => !u.provided_types.contains_key(d) && !watched(*d) && all(tys.list(*v)),
        TyKind::Foreign(d) => !watched(*d),
        TyKind::FnPtr(ps, r, _, _) => all(tys.list(*ps)) && fold_safe_walk(u, *r, live),
        TyKind::FnDef(d, v, _) => !watched(*d) && all(tys.list(*v)),
        TyKind::Closure(file, _, args) => {
            !u.tcx.is_coroutine(t) && !watched_file(*file) && fold_safe_walk(u, args.parent_args, live) && fold_safe_walk(u, args.tupled_upvars_ty, live)
        }
        TyKind::Dyn(d, v, bs, ..) => !watched(*d) && all(tys.list(*v)) && tys.list(*bs).iter().all(|b| fold_safe_walk(u, b.1, live)),
        // an alias, a parameter, an inference variable, an error, a bound or placeholder type
        _ => false,
    }
}

fn is_unsized(u: &Unit, t: TyId) -> bool {
    u.lay.is_unsized(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t)
}

/// How many wrappers one drop-glue key is unwrapped through.
const UNWRAP_MAX: usize = 16;

/// The type whose drop glue is `ty`'s: `()` when `ty` needs no drop, the one droppable field of
/// a plain wrapper at offset 0 (followed inwards), else `ty`. Unsized types keep their own glue:
/// it takes the pointer's metadata too.
fn drop_glue_ty(u: &Unit, ty: TyId) -> TyId {
    let mut t = ty;
    for _ in 0..UNWRAP_MAX {
        if !is_fold_safe_ty(u, t) || is_unsized(u, t) {
            return t;
        }
        if !u.needs_drop_glue(t) {
            return u.tcx.tys.unit;
        }
        match wrapped_drop_field(u, t) {
            Some(ft) => t = ft,
            None => return t,
        }
    }
    // (deeper than the bound: its own key, so that folding a folded key changes nothing)
    ty
}

/// `t` is a sized, non-packed struct without a `Drop` impl of its own (no enum, union, Box or
/// ManuallyDrop), or a tuple, with exactly one field that needs drop, at offset 0: that field's
/// type. Dropping a `t` is then dropping that field at the same address.
fn wrapped_drop_field(u: &Unit, t: TyId) -> Option<TyId> {
    let tys = &u.tcx.tys;
    let fields: Vec<TyId> = match tys.kind(t) {
        TyKind::Adt(d, args, _) => {
            let adt = u.tcx.adts.get(d)?;
            if adt.is_enum || adt.is_union || adt.repr_packed != 0 || adt.is_manually_drop() || adt.is_box() || adt.variants.len() != 1 || u.tcx.adt_destructor(*d).is_some() {
                return None;
            }
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            (0..adt.variants[0].fields.len()).map(|fi| u.tcx.field_ty(&u.prog, env, *d, 0, fi as u32, tys.list(*args))).collect()
        }
        TyKind::Tuple(v) => tys.list(*v).to_vec(),
        _ => return None,
    };
    let mut one = None;
    for (fi, ft) in fields.iter().enumerate() {
        if u.needs_drop_glue(*ft) {
            if one.is_some() {
                return None;
            }
            one = Some((fi, *ft));
        }
    }
    let (fi, ft) = one?;
    if u.layout_of(t).fields.get(fi) != Some(&0) {
        return None;
    }
    let ft = tys.erase_regions(ft);
    (!is_unsized(u, ft)).then_some(ft)
}

/// The built-in type with `t`'s size (as `size_of` gives it) and alignment, when a key naming
/// `t` may be folded and `t` is sized and has a layout that fits.
fn pod_of(u: &Unit, t: TyId) -> Option<TyId> {
    if !is_fold_safe_ty(u, t) || is_unsized(u, t) || u.size_overflows(t) || u.is_too_big(t) {
        return None;
    }
    let l = u.layout_of(t);
    if l.align == 0 || l.size > u32::MAX - (l.align - 1) {
        return None;
    }
    canonical_pod_ty(&u.tcx, crate::layout::round_up(l.size, l.align), l.align)
}

/// The folded type arguments of instance `def<args>`, when it is one of the instances that read
/// only their type argument's layout: `<Box<T, Global> as Drop>::drop` and
/// `<Vec<T, Global> as Drop>::drop` of a `T` that needs no drop, and `Layout::new::<T>`.
pub(super) fn fold_inst_args(u: &Unit, def: DefId, args: &[TyId]) -> Option<Vec<TyId>> {
    let d = u.prog.def(def);
    if d.krate != u.core_crate || d.kind != DefKind::AssocFn {
        return None;
    }
    match (u.prog.name(def), args) {
        ("drop", &[t, alloc]) => {
            let dtor_of = |adt: Option<DefId>| adt.and_then(|a| u.tcx.adt_destructor(a)).map(|x| x.did);
            if dtor_of(u.tcx.lang_items.get(LangItem::OwnedBox)) != Some(def) && dtor_of(u.core_path(&["vec", "Vec"])) != Some(def) {
                return None;
            }
            if !crate::provided::is_global_alloc(&u.tcx, alloc) || u.needs_drop_glue(t) {
                return None;
            }
            Some(vec![pod_of(u, t)?, alloc])
        }
        ("new", &[t]) => {
            if u.prog.def(d.parent).kind != DefKind::Impl || u.tcx.impl_trait(&u.prog, d.parent).is_some() {
                return None;
            }
            let self_ty = u.tcx.impl_self(&u.prog, d.parent)?;
            let layout = u.tcx.lang_items.get(LangItem::AllocLayout)?;
            if !matches!(u.tcx.tys.kind(self_ty), TyKind::Adt(ad, ..) if *ad == layout) {
                return None;
            }
            Some(vec![pod_of(u, t)?])
        }
        _ => None,
    }
}

/// `key` as its slot is keyed (see the module comment). Folding a folded key gives it back.
pub(crate) fn canonicalize_fn_key(u: &Unit, key: FnKey) -> FnKey {
    match key {
        // a canonical drop plan when the type has one (drop_plan.rs), else the wrapper unwrap
        FnKey::Glue(GLUE_DROP, ty) if super::drop_plan::enabled() => super::drop_plan::canonicalize_drop_glue(u, ty),
        FnKey::Glue(GLUE_DROP, ty) => FnKey::Glue(GLUE_DROP, drop_glue_ty(u, ty)),
        FnKey::Inst(def, args) => match fold_inst_args(u, def, &args) {
            Some(folded) => FnKey::Inst(def, folded),
            None => FnKey::Inst(def, args),
        },
        key => key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SRC: &str = r#"
use std::sync::atomic::{AtomicUsize, Ordering};
use std::alloc::Layout;
pub static DROPS: AtomicUsize = AtomicUsize::new(0);
pub struct PodA { pub a: u64, pub b: u64 }
pub struct PodB { pub a: [u32; 2], pub b: f64 }
pub struct HasDrop { pub a: u64, pub b: u64 }
impl Drop for HasDrop { fn drop(&mut self) { DROPS.fetch_add(1, Ordering::SeqCst); } }
pub struct Wrap(pub String);
pub struct LiveWrap(pub String);
pub struct Two(pub String, pub String);
#[repr(C)] pub struct Late(pub u64, pub String);
#[repr(packed)] pub struct Packed(pub String);
pub union Un { pub a: u64, pub b: f64 }
pub fn go(out: &mut [usize; 4]) {
    {
        let _va: Vec<PodA> = vec![PodA { a: 1, b: 2 }, PodA { a: 3, b: 4 }];
        let _vb: Vec<PodB> = vec![PodB { a: [1, 2], b: 3.0 }];
        let _vd: Vec<HasDrop> = vec![HasDrop { a: 1, b: 2 }, HasDrop { a: 3, b: 4 }, HasDrop { a: 5, b: 6 }];
        out[0] = DROPS.load(Ordering::SeqCst);
    }
    out[1] = DROPS.load(Ordering::SeqCst);
    {
        let _ba = Box::new(PodA { a: 1, b: 2 });
        let _bb = Box::new(PodB { a: [1, 2], b: 3.0 });
        let _bd = Box::new(HasDrop { a: 7, b: 8 });
    }
    out[2] = DROPS.load(Ordering::SeqCst);
    let (la, lb) = (Layout::new::<PodA>(), Layout::new::<PodB>());
    out[3] = la.size() * 1000 + la.align() * 100 + lb.size() + lb.align();
    let _w = (Wrap(String::from("w")), LiveWrap(String::from("l")), Two(String::new(), String::new()), Late(1, String::new()), Packed(String::new()), Un { a: 1 });
}
"#;

    struct Fixture {
        u: Box<Unit>,
        krate: u32,
    }

    impl Fixture {
        fn new(name: &str, live: bool) -> Fixture {
            crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
            let dir = std::env::temp_dir().join(format!("relax-mono-fold-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("lib.rs");
            std::fs::write(&path, SRC).unwrap();
            let mut session = crate::Session::default();
            session.options.live = live;
            let (prog, core, krate) = crate::load_with_std(&Arc::new(session), path.to_str().unwrap(), "mono_fold", false).unwrap();
            std::fs::remove_file(path).unwrap();
            std::fs::remove_dir(dir).unwrap();
            let mut tcx = Tcx::new();
            tcx.collect(&prog);
            Fixture { u: Unit::new(prog, tcx, core), krate }
        }

        fn def(&self, name: &str) -> DefId {
            let u = &self.u;
            (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| u.prog.def(d).krate == self.krate && u.prog.name(d) == name).unwrap_or_else(|| panic!("no {name}"))
        }

        fn adt(&self, d: DefId, args: &[TyId]) -> TyId {
            let tys = &self.u.tcx.tys;
            tys.intern(TyKind::Adt(d, tys.mk_list(args), crate::types::RegionArgsId::EMPTY))
        }

        fn ty(&self, name: &str) -> TyId {
            self.adt(self.def(name), &[])
        }

        fn global(&self) -> TyId {
            self.adt(self.u.tcx.lang_items.get(LangItem::GlobalAlloc).unwrap(), &[])
        }

        fn string(&self) -> TyId {
            self.adt(self.u.core_path(&["string", "String"]).unwrap(), &[])
        }

        fn id(&self, key: FnKey) -> u32 {
            crate::owner::call(crate::owner::Class::Program, || self.u.fn_id(key))
        }

        fn glue(&self, t: TyId) -> u32 {
            self.id(FnKey::Glue(GLUE_DROP, t))
        }

        fn box_drop(&self, t: TyId) -> u32 {
            let d = self.u.tcx.adt_destructor(self.u.tcx.lang_items.get(LangItem::OwnedBox).unwrap()).unwrap().did;
            self.id(FnKey::Inst(d, vec![t, self.global()]))
        }

        fn vec_drop(&self, t: TyId) -> u32 {
            let d = self.u.tcx.adt_destructor(self.u.core_path(&["vec", "Vec"]).unwrap()).unwrap().did;
            self.id(FnKey::Inst(d, vec![t, self.global()]))
        }

        fn layout_new(&self, t: TyId) -> u32 {
            let u = &self.u;
            let layout = u.tcx.lang_items.get(LangItem::AllocLayout).unwrap();
            let d = (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| {
                let def = u.prog.def(d);
                def.krate == u.core_crate && def.kind == DefKind::AssocFn && u.prog.name(d) == "new" && u.tcx.impl_trait(&u.prog, def.parent).is_none()
                    && u.tcx.impl_self(&u.prog, def.parent).is_some_and(|s| matches!(u.tcx.tys.kind(s), TyKind::Adt(ad, ..) if *ad == layout))
            }).expect("Layout::new");
            self.id(FnKey::Inst(d, vec![t]))
        }
    }

    #[test]
    fn canonical_pod_ty_exact_layout_preservation() {
        isolated_test!(canonical_pod_ty_exact_layout_preservation);
        let x = Fixture::new("pod", false);
        let u = &x.u;
        for align in [1u32, 2, 4, 8, 16] {
            for size in 0..=128u32 {
                let got = canonical_pod_ty(&u.tcx, size, align);
                let valid = size % align == 0 && (size != 0 || align == 1);
                assert_eq!(got.is_some(), valid, "({size}, {align}): folded exactly when the size is a multiple and no aligned zero size");
                if let Some(t) = got {
                    let l = u.layout_of(t);
                    assert_eq!((l.size, l.align), (size, align), "({size}, {align}): the built-in type's layout");
                    assert!(!u.needs_drop_glue(t), "({size}, {align}): the built-in type needs no drop");
                    assert_eq!(canonical_pod_ty(&u.tcx, size, align), Some(t), "({size}, {align}): the same type each time");
                }
            }
        }
        assert_eq!(canonical_pod_ty(&u.tcx, 0, 1), Some(u.tcx.tys.unit), "a zero size at alignment 1 is ()");
        assert_eq!(canonical_pod_ty(&u.tcx, 64, 32), None, "an alignment of 32 stays unfolded");
        assert_eq!(canonical_pod_ty(&u.tcx, 3, 4), None, "a size that is no multiple of the alignment stays unfolded");
        assert_eq!(canonical_pod_ty(&u.tcx, 0, 8), None, "an aligned zero size keeps its alignment");
        std::mem::forget(x.u);
    }

    #[test]
    fn vec_and_box_drop_fold_same_layout_pod_types() {
        isolated_test!(vec_and_box_drop_fold_same_layout_pod_types);
        let mut x = Fixture::new("drops", false);
        let (a, b, hd) = (x.ty("PodA"), x.ty("PodB"), x.ty("HasDrop"));
        for t in [a, b, hd] {
            let l = x.u.layout_of(t);
            assert_eq!((l.size, l.align), (16, 8), "the three types share a layout");
        }
        assert_eq!(x.vec_drop(a), x.vec_drop(b), "Vec<PodA>::drop and Vec<PodB>::drop share a slot");
        assert_ne!(x.vec_drop(hd), x.vec_drop(a), "Vec<HasDrop>::drop runs HasDrop::drop: its own slot");
        assert_eq!(x.box_drop(a), x.box_drop(b), "Box<PodA>::drop and Box<PodB>::drop share a slot");
        assert_ne!(x.box_drop(hd), x.box_drop(a), "Box<HasDrop>::drop runs HasDrop::drop: its own slot");
        assert_ne!(x.vec_drop(a), x.box_drop(a), "a Vec's drop is not a Box's");
        assert_eq!(x.layout_new(a), x.layout_new(b), "Layout::new::<PodA> and Layout::new::<PodB> share a slot");
        assert_eq!(x.layout_new(a), x.layout_new(hd), "Layout::new reads the layout only");
        assert_ne!(x.layout_new(a), x.layout_new(x.u.tcx.tys.u8_), "another layout, another slot");
        // the folded key is the slot's key, and folding it again changes nothing
        let pod = canonical_pod_ty(&x.u.tcx, 16, 8).unwrap();
        assert_eq!(x.vec_drop(pod), x.vec_drop(a), "the folded key names the built-in type");
        let key = x.u.fns[x.box_drop(a) as usize].key.clone();
        assert!(matches!(&key, FnKey::Inst(_, args) if args[0] == pod), "Box<PodA>::drop's slot is keyed by the built-in type");
        assert_eq!(canonicalize_fn_key(&x.u, key.clone()), key, "a folded key folds to itself");
        // and the program runs: every allocation freed, HasDrop::drop once per value
        let go = x.def("go");
        let entry = crate::owner::call(crate::owner::Class::Program, || { let f = x.u.fn_id(FnKey::Inst(go, vec![])); x.u.entry(f) });
        let up = &mut *x.u as *mut Unit;
        let mut out = [usize::MAX; 4];
        unsafe { crate::jit::call_jit(up, entry, &mut out as *mut [usize; 4] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(out[0], 0, "nothing dropped while the Vecs live");
        assert_eq!(out[1], 3, "Vec<HasDrop> drops its three elements, the POD Vecs none");
        assert_eq!(out[2], 4, "Box<HasDrop> drops its value once");
        assert_eq!(out[3], 16 * 1000 + 8 * 100 + 16 + 8, "Layout::new of both POD types");
        std::mem::forget(x.u);
    }

    #[test]
    fn noop_and_offset0_wrapper_drop_glue_fold() {
        isolated_test!(noop_and_offset0_wrapper_drop_glue_fold);
        let x = Fixture::new("glue", false);
        let tys = &x.u.tcx.tys;
        let unit = x.glue(tys.unit);
        assert_eq!(x.glue(tys.prim(Prim::I32)), unit, "drop glue of i32 is ()'s");
        assert_eq!(x.glue(tys.u64_), unit, "drop glue of u64 is ()'s");
        assert_eq!(x.glue(x.ty("PodA")), unit, "drop glue of a struct that needs no drop is ()'s");
        assert_eq!(x.glue(x.ty("Un")), unit, "a union needs no drop");
        let string = x.glue(x.string());
        assert_ne!(string, unit, "String needs drop");
        assert_eq!(x.glue(x.ty("Wrap")), string, "Wrap(String) drops as its String");
        assert_eq!(x.glue(x.ty("LiveWrap")), string, "outside a live session every such wrapper folds");
        assert_eq!(x.glue(tys.intern(TyKind::Tuple(tys.mk_list(&[x.ty("Wrap"), tys.u64_])))), string, "a tuple around a wrapper, unwrapped twice");
        for name in ["Two", "Late", "Packed", "HasDrop"] {
            let id = x.glue(x.ty(name));
            assert!(id != string && id != unit, "{name} is no wrapper: not String's or ()'s drop glue");
            // two fields, a field past offset 0, a packed field: a canonical drop plan
            // (drop_plan.rs); a destructor alone under its own key: the type's own glue
            let planned = name != "HasDrop" && super::super::drop_plan::enabled();
            assert_eq!(matches!(&x.u.fns[id as usize].key, FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(*g)), planned, "{name}'s slot is a drop plan's: {planned}");
            assert_eq!(matches!(&x.u.fns[id as usize].key, FnKey::Glue(GLUE_DROP, t) if *t == x.ty(name)), !planned, "{name}'s slot is keyed by {name}: {}", !planned);
        }
        // unsized types take the pointer's metadata: their own glue, also when nothing is dropped
        let slice = tys.intern(TyKind::Slice(tys.u8_));
        assert!(matches!(canonicalize_fn_key(&x.u, FnKey::Glue(GLUE_DROP, slice)), FnKey::Glue(GLUE_DROP, t) if t == slice), "[u8] keeps its own drop glue");
        assert!(matches!(canonicalize_fn_key(&x.u, FnKey::Glue(GLUE_DROP, tys.str_)), FnKey::Glue(GLUE_DROP, t) if t == tys.str_), "str keeps its own drop glue");
        std::mem::forget(x.u);
        // a live session: a type in a watched file keeps its own slots, std's types still fold
        let x = Fixture::new("glue-live", true);
        let tys = &x.u.tcx.tys;
        assert!(x.u.prog.session.options.live);
        let unit = x.glue(tys.unit);
        let string = x.glue(x.string());
        assert_eq!(x.glue(tys.u64_), unit, "live: built-in types still fold");
        let live_wrap = x.glue(x.ty("LiveWrap"));
        assert!(live_wrap != string && live_wrap != unit, "live: a watched wrapper keeps its own drop glue");
        assert_ne!(x.glue(x.ty("PodA")), unit, "live: a watched struct that needs no drop keeps its own drop glue");
        assert_ne!(x.vec_drop(x.ty("PodA")), x.vec_drop(x.ty("PodB")), "live: Vec::drop of watched types is not folded");
        assert_ne!(x.box_drop(x.ty("PodA")), x.box_drop(x.ty("PodB")), "live: Box::drop of watched types is not folded");
        assert_ne!(x.layout_new(x.ty("PodA")), x.layout_new(x.ty("PodB")), "live: Layout::new of watched types is not folded");
        assert_eq!(x.vec_drop(tys.u64_), x.vec_drop(tys.prim(Prim::I64)), "live: Vec::drop of built-in types still folds");
        assert_eq!(x.glue(tys.intern(TyKind::Tuple(tys.mk_list(&[x.string(), tys.u64_])))), string, "live: a tuple of std types still unwraps");
        std::mem::forget(x.u);
        // a session marked live by the process flag alone (its options say not live) is live too
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::layout::LIVE_SESSION.store(self.0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let x = Fixture::new("glue-flag", false);
        let tys = &x.u.tcx.tys;
        assert!(!x.u.prog.session.options.live);
        let restore = Restore(crate::layout::LIVE_SESSION.swap(true, std::sync::atomic::Ordering::Relaxed));
        let unit = x.glue(tys.unit);
        let string = x.glue(x.string());
        let live_wrap = x.glue(x.ty("LiveWrap"));
        assert!(live_wrap != string && live_wrap != unit, "live flag: a watched wrapper keeps its own drop glue");
        assert_ne!(x.glue(x.ty("PodA")), unit, "live flag: a watched struct that needs no drop keeps its own drop glue");
        assert_eq!(x.glue(tys.u64_), unit, "live flag: built-in types still fold");
        let was = restore.0;
        drop(restore);
        assert_eq!(crate::layout::LIVE_SESSION.load(std::sync::atomic::Ordering::Relaxed), was, "the live flag is back at its earlier value");
        assert_eq!(x.glue(x.ty("LiveWrap")), string, "live flag cleared: the wrapper folds again");
        std::mem::forget(x.u);
    }
}
