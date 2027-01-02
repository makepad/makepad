// ported from N:rustc_middle/src/ty/instance.rs @8d1a764
use crate::consts::GenericArg;
use crate::lang_items::LangItem;
use crate::program::{DefId, DefKind, Program};
use crate::tcx::Tcx;
use crate::types::{List, TyId, TyKind, Types};
use crate::upvar::ClosureKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Instance {
    pub def: InstanceKind,
    /// Interned in the `Types` that resolved it (a scratch frame's list lives as long as the frame).
    pub args: List<GenericArg>,
}
const _: () = assert!(std::mem::size_of::<Instance>() <= 24 && !std::mem::needs_drop::<Instance>());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InstanceKind {
    Item(DefId),
    Intrinsic(DefId),
    /// The method and its vtable word. (u32: a usize here makes `Instance` 32 bytes.)
    Virtual(DefId, u32),
    Shim(ShimKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShimKind {
    VTable(DefId),
    Reify(DefId, Option<ReifyReason>),
    FnPtr(DefId, TyId),
    ClosureOnce { call_once: DefId, closure: DefId, track_caller: bool },
    DropGlue(DefId, Option<TyId>),
    Clone(DefId, TyId),
    FnPtrAsPtr(DefId, TyId),
    FnPtrFromPtr(DefId, TyId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReifyReason { FnPtr, Vtable }

impl InstanceKind {
    pub fn def_id(self) -> DefId {
        match self {
            Self::Item(def) | Self::Intrinsic(def) | Self::Virtual(def, _) => def,
            Self::Shim(shim) => shim.def_id(),
        }
    }
}
impl ShimKind {
    pub fn def_id(self) -> DefId {
        match self {
            Self::VTable(def) | Self::Reify(def, _) | Self::FnPtr(def, _) |
            Self::DropGlue(def, _) | Self::Clone(def, _) |
            Self::FnPtrAsPtr(def, _) | Self::FnPtrFromPtr(def, _) => def,
            Self::ClosureOnce { call_once, .. } => call_once,
        }
    }
}
impl Instance {
    #[inline]
    pub fn args_slice<'t>(&self, tys: &'t Types) -> &'t [GenericArg] { tys.list(self.args) }

    pub fn compact_args(&self, tcx: &Tcx) -> Vec<TyId> {
        let full = self.args_slice(&tcx.tys);
        let mut args = Vec::with_capacity(full.len());
        for arg in full { match *arg {
            GenericArg::Type(t) => args.push(t),
            GenericArg::Const(c) => args.push(tcx.tys.intern(TyKind::Const(c))),
            GenericArg::Lifetime(_) => {}
        } }
        args
    }

    /// instance.rs:656-712. KCFI is not a Relax codegen feature.
    pub fn resolve_for_fn_ptr(tcx: &Tcx, prog: &Program, def: DefId, args: &[TyId]) -> Result<Self, crate::next_solver::codegen::CodegenObligationError> {
        let mut instance = tcx.resolve_instance_raw(prog, crate::tcx::TypingEnv::fully_monomorphized(&prog), def, args)?;
        match instance.def {
            InstanceKind::Item(d) if tcx.fn_sig(prog, d).is_some_and(|s| s.track_caller()) => instance.def = InstanceKind::Shim(ShimKind::Reify(d, None)),
            InstanceKind::Virtual(d, _) => instance.def = InstanceKind::Shim(ShimKind::Reify(d, None)),
            _ => {}
        }
        Ok(instance)
    }

    /// instance.rs:715-782: unsized by-value receivers and caller-location ABI.
    pub fn expect_resolve_for_vtable(tcx: &Tcx, prog: &Program, def: DefId, args: &[TyId]) -> Self {
        let original = tcx.fn_sig(prog, def).expect("vtable method signature");
        // instance.rs:715-722: self_kind is nonzero exactly for the
        // vtable-reachable methods whose generics include Self.
        if original.params(&tcx.tys).first().is_some_and(|p| matches!(tcx.tys.kind(*p), TyKind::Param(0))) && original.self_kind() != 0 {
            return Self { def: InstanceKind::Shim(ShimKind::VTable(def)), args: tcx.generic_indices_of(prog, def).intern_args_with_erased_regions(&tcx.tys, args) };
        }
        let mut instance = crate::instance::Instance::expect_resolve(tcx, prog, crate::tcx::TypingEnv::fully_monomorphized(&prog), def, args);
        match instance.def {
            InstanceKind::Item(d) if tcx.fn_sig(prog, d).is_some_and(|s| s.track_caller()) && !original.track_caller() && prog.def(prog.def(d).parent).kind != DefKind::Trait => {
                if prog.def(d).kind == DefKind::Closure {
                    instance = Self { def: InstanceKind::Shim(ShimKind::Reify(def, None)), args: tcx.generic_indices_of(prog, def).intern_args_with_erased_regions(&tcx.tys, args) };
                } else { instance.def = InstanceKind::Shim(ShimKind::Reify(d, None)); }
            }
            InstanceKind::Virtual(d, _) => instance.def = InstanceKind::Shim(ShimKind::Reify(d, None)),
            _ => {}
        }
        instance
    }

    pub fn new_raw(def: DefId, args: List<GenericArg>) -> Self { Self { def: InstanceKind::Item(def), args } }

    /// instance.rs:785-798,833-862. Closure types retain Relax's approved N4
    /// storage identity; the FnOnce adapter arguments are the call trait's args.
    pub fn resolve_closure(tcx: &Tcx, prog: &Program, ty: TyId, requested_kind: ClosureKind) -> Self {
        let TyKind::Closure(file, expr, closure_args) = tcx.tys.kind(ty) else { panic!("expected closure") };
        let TyKind::FnDef(parent, args, regions) = tcx.tys.kind(closure_args.parent_args) else { panic!("closure parent args") };
        // An async body is named by its owner: file and item both from the def, which a live edit
        // moves together (the type's file is the version it was interned in, whose item numbers
        // an edit may have shifted).
        let key = if *expr & crate::tcx::ASYNC_FN_BODY != 0 {
            let owner = prog.def(*parent);
            (owner.file, crate::def_collector::NodeId::AsyncBody(owner.item))
        } else { (*file, crate::def_collector::NodeId::Closure(crate::ast::ExprId(*expr))) };
        let closure = prog.node_def_in_owner_ensure(*parent, key.0, key.1).expect("closure definition");
        let actual_kind = tcx.tys.to_opt_closure_kind(closure_args.kind_ty()).expect("resolved closure kind");
        match needs_fn_once_adapter_shim(actual_kind, requested_kind) {
            Ok(true) => {
                let fn_once = tcx.lang_items.get(LangItem::FnOnce).expect("FnOnce lang item");
                let call_once = prog.traits[prog.def(fn_once).sub as usize].iter().copied()
                    .find(|d| prog.def(*d).kind == DefKind::AssocFn).expect("FnOnce call method");
                // `closure_track_caller` is a cut gated mechanism. In
                // particular, a closure does not inherit its owner's attribute.
                let track_caller = false;
                let TyKind::FnPtr(inputs, _, _, _) = tcx.tys.kind(closure_args.sig_as_fn_ptr_ty()) else { panic!("closure signature") };
                let tupled_inputs = tcx.normalize_erasing_late_bound_regions(prog, crate::tcx::TypingEnv::fully_monomorphized(&prog), tcx.tys.intern(TyKind::Tuple(inputs.clone())));
                Self { def: InstanceKind::Shim(ShimKind::ClosureOnce { call_once, closure, track_caller }), args: tcx.tys.mk_list(&[GenericArg::Type(ty), GenericArg::Type(tupled_inputs)]) }
            }
            _ => {
                // Synthetic closure args are the parent args followed by kind,
                // signature and tupled upvars, as ClosureArgs::split in nightly.
                let mut args = tcx.complete_args(prog, *parent, tcx.tys.list(*args), *regions);
                args.push(GenericArg::Type(closure_args.kind_ty()));
                args.push(GenericArg::Type(closure_args.sig_as_fn_ptr_ty()));
                args.push(GenericArg::Type(closure_args.tupled_upvars_ty));
                Self::new_raw(closure, tcx.tys.mk_list(&args))
            }
        }
    }
}

/// instance.rs:996-1026. Keep the invalid kind pairs distinct from an adapter.
pub fn needs_fn_once_adapter_shim(actual: ClosureKind, requested: ClosureKind) -> Result<bool, ()> {
    match (actual, requested) {
        (ClosureKind::Fn, ClosureKind::Fn) |
        (ClosureKind::FnMut, ClosureKind::FnMut) |
        (ClosureKind::FnOnce, ClosureKind::FnOnce) |
        (ClosureKind::Fn, ClosureKind::FnMut) => Ok(false),
        (ClosureKind::Fn | ClosureKind::FnMut, ClosureKind::FnOnce) => Ok(true),
        (ClosureKind::FnMut | ClosureKind::FnOnce, _) => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round22_fn_once_adapter_kind_table() {
        use ClosureKind::*;
        for (actual, requested, expected) in [
            (Fn, Fn, Ok(false)), (Fn, FnMut, Ok(false)), (Fn, FnOnce, Ok(true)),
            (FnMut, Fn, Err(())), (FnMut, FnMut, Ok(false)), (FnMut, FnOnce, Ok(true)),
            (FnOnce, Fn, Err(())), (FnOnce, FnMut, Err(())), (FnOnce, FnOnce, Ok(false)),
        ] { assert_eq!(needs_fn_once_adapter_shim(actual, requested), expected); }
    }

    use crate::def_collector::NodeId;
    use crate::tcx::resolve_bound_vars::tests::{lazy_source, named};
    // (the array length is the signature's constant: a body's constants are numbered after it)
    const NESTED: &str = "pub fn f(k: u32, _: [u8; 1 + 1]) -> u32 { let _n = [0u8; 4]; let outer = |x: u32| { let _inner = |y: u32| { let _z = y; k }; x }; k }\npub fn g() -> u32 { 2 }\n";

    /// `NESTED`, lazily parsed: the program, its fn `f`, its file, and `f`'s two closures' types
    /// and expressions, the outer first.
    fn nested() -> (Program, Tcx, DefId, u32, Vec<(TyId, u32)>) {
        let (prog, tcx, old) = lazy_source(NESTED);
        let f = named(&prog, "f");
        let body = tcx.typeck(&prog, f);
        assert!(body.errors.is_empty(), "{:?}", body.errors);
        let mut exprs = crate::program::closure_exprs(&prog, f);
        exprs.sort_by_key(|&e| prog.files[old as usize].ast.expr(crate::ast::ExprId(e)).lo);
        let types: Vec<_> = exprs.iter().map(|&e| (body.ty(crate::ast::ExprId(e)), e)).collect();
        assert_eq!(types.len(), 2);
        (prog, tcx, f, old, types)
    }
    fn edit(prog: &mut Program, tcx: &mut Tcx, f: DefId, file: u32, text: &str) -> (u32, Vec<(u32, u32)>) {
        let version = prog.parse_version(file, "lazy.rs", text.as_bytes().to_vec()).unwrap();
        let pairs: Vec<_> = (0..version.pf.ast.items.len() as u32).map(|i| (i, i)).collect();
        let new = prog.commit_body_version(version, &pairs).unwrap();
        prog.lower_body_declarations(&[f], &[new]);
        publish(prog, tcx, f, &[file, new]);
        (new, pairs)
    }
    fn publish(prog: &Program, tcx: &mut Tcx, f: DefId, files: &[u32]) {
        tcx.clear_body_owner_declarations(&[f]);
        tcx.publish_file_bodies(files);
        tcx.grow_to(prog);
    }
    fn resolve(tcx: &Tcx, prog: &Program, ty: TyId) -> DefId { Instance::resolve_closure(tcx, prog, ty, ClosureKind::Fn).def.def_id() }
    /// `f`'s closures of file version `old`, resolved from their types: `outer` in `f`, `inner` in `outer`.
    fn assert_nested(tcx: &Tcx, prog: &Program, f: DefId, old: u32, types: &[(TyId, u32)]) -> Vec<DefId> {
        let defs: Vec<DefId> = types.iter().map(|&(t, _)| resolve(tcx, prog, t)).collect();
        for (&d, &(_, e)) in defs.iter().zip(types) {
            assert!(d.is_body_local());
            assert_eq!((prog.def(d).kind, prog.def(d).file, prog.name(d)), (DefKind::Closure, old, "{closure#0}"));
            assert_eq!(prog.def_node(d), Some((old, NodeId::Closure(crate::ast::ExprId(e)))));
            assert_eq!(crate::type_queries::typeck_root_def_id(prog, d), f);
        }
        assert_eq!((prog.def(defs[0]).parent, prog.def(defs[1]).parent), (f, defs[0]));
        defs
    }
    /// The closures of `f`'s current text are its file's only ones, each with its node there, and
    /// none is of `kept`.
    fn assert_current(tcx: &Tcx, prog: &Program, f: DefId, file: u32, kept: &[DefId]) {
        let current = tcx.typeck(prog, f);
        assert!(current.file == file && current.errors.is_empty(), "{:?}", current.errors);
        let mut now: Vec<DefId> = crate::program::closure_exprs(prog, f).iter().map(|&e| resolve(tcx, prog, current.ty(crate::ast::ExprId(e)))).collect();
        assert!(now.iter().all(|d| !kept.contains(d)));
        let mut held: Vec<DefId> = prog.defs_in_file(file).iter().map(|&d| DefId(d)).filter(|&d| prog.def(d).kind == DefKind::Closure).collect();
        now.sort_unstable(); held.sort_unstable();
        assert_eq!(now, held);
        assert!(held.iter().all(|&d| prog.def_node(d).is_some_and(|(at, _)| at == file)));
    }

    /// A closure type of a replaced file version resolves to that version's closure, whatever the
    /// owner's new body has at its place (a constant, another closure, nothing).
    #[test]
    fn a_closure_type_of_a_replaced_version_resolves_to_its_own_closure() {
        let (mut prog, mut tcx, f, old, types) = nested();
        let kept = assert_nested(&tcx, &prog, f, old, &types);
        let (new, _) = edit(&mut prog, &mut tcx, f, old, &NESTED.replace("let outer", "let _a = [0u8; 3]; let _first = || 7u32; let outer"));
        assert_eq!(assert_nested(&tcx, &prog, f, old, &types), kept);
        assert_current(&tcx, &prog, f, new, &kept);
        edit(&mut prog, &mut tcx, f, new, &NESTED.replace("let outer = |x: u32| { let _inner = |y: u32| { let _z = y; k }; x }; k", "k"));
        assert_eq!(assert_nested(&tcx, &prog, f, old, &types), kept, "a later edit keeps them");
    }

    /// A refused edit gives the owner its lazily parsed body back; the next edit replaces that
    /// body with nothing opened in between.
    #[test]
    fn a_closure_type_resolves_across_a_refused_edit_and_the_next() {
        let (mut prog, mut tcx, f, old, types) = nested();
        let kept = assert_nested(&tcx, &prog, f, old, &types);
        let (refused, pairs) = edit(&mut prog, &mut tcx, f, old, &NESTED.replace("let outer", "let _first = || 7u32; let outer"));
        prog.revert_version(old, refused, &pairs);
        publish(&prog, &mut tcx, f, &[old, refused]);
        assert!(prog.fn_is_lazy(f) && prog.body_defs.get(f).is_none());
        let (new, _) = edit(&mut prog, &mut tcx, f, old, &NESTED.replace("let outer", "let _a = [0u8; 3]; let _other = || 8u32; let outer"));
        assert!(prog.body_defs.get(f).is_none(), "nothing opened the body since the refusal");
        assert_eq!(assert_nested(&tcx, &prog, f, old, &types), kept);
        assert_current(&tcx, &prog, f, new, &kept);
        // and a revert that finds the replaced body open
        let (refused, pairs) = edit(&mut prog, &mut tcx, f, new, NESTED);
        prog.revert_version(new, refused, &pairs);
        publish(&prog, &mut tcx, f, &[new, refused]);
        assert_eq!(assert_nested(&tcx, &prog, f, old, &types), kept);
    }

    /// A closure type decoded from a warm cache names a body nothing opened: it opens after the
    /// edit, to the definitions it would have had before.
    #[test]
    fn a_closure_type_of_a_body_first_opened_after_its_edit_resolves() {
        let (mut prog, mut tcx, f, old, types) = nested();
        let before: Vec<_> = prog.opened_body_defs().map(|(d, x)| (d, prog.def_node(d), x.kind, x.name, x.parent, x.file, x.item, x.sub)).collect();
        prog.body_defs = Default::default();
        let (new, _) = edit(&mut prog, &mut tcx, f, old, &NESTED.replace("let outer", "let _a = [0u8; 3]; let _first = || 7u32; let outer"));
        assert!(prog.body_defs.get(f).is_none());
        let kept = assert_nested(&tcx, &prog, f, old, &types);
        let after: Vec<_> = prog.opened_body_defs().map(|(d, x)| (d, prog.def_node(d), x.kind, x.name, x.parent, x.file, x.item, x.sub)).collect();
        assert_eq!(after, before, "the names and ordinals of the replaced text, not of the new one");
        assert_current(&tcx, &prog, f, new, &kept);
    }
}

/// rustc_middle/src/ty/instance.rs:413-444: count repeated subtrees, caching
/// their size. The concrete folder is a read-only visitor over Relax's type arena.
pub fn type_length(tcx: &Tcx, args: &[TyId]) -> usize {
    use crate::types::fold::{TypeFolder, super_fold_ty, super_fold_const};
    struct Visitor { type_length: usize, cache: crate::fxhash::HashMap<TyId, usize> }
    impl TypeFolder for Visitor {
        fn fold_ty(&mut self, tys: &crate::types::Types, ty: TyId, depth: u32) -> TyId {
            // Compact generic const arguments are not an additional type node.
            if let TyKind::Const(ct) = tys.kind(ty) { self.fold_const(tys, *ct, depth); return ty; }
            if let Some(&length) = self.cache.get(&ty) { self.type_length += length; return ty; }
            let prev = self.type_length;
            self.type_length += 1;
            super_fold_ty(tys, ty, self, depth);
            if self.type_length > 16 { self.cache.insert(ty, self.type_length - prev); }
            ty
        }
        fn fold_const(&mut self, tys: &crate::types::Types, ct: crate::consts::Const, depth: u32) -> crate::consts::Const {
            self.type_length += 1;
            super_fold_const(tys, ct, self, depth);
            ct
        }
    }
    let mut visitor = Visitor { type_length: 0, cache: Default::default() };
    for &ty in args { visitor.fold_ty(&tcx.tys, ty, 0); }
    visitor.type_length
}

impl Instance {
    /// rustc_middle/src/ty/instance.rs:613-652. The -Z eager enforcement
    /// option is cut; failed resolution still diagnoses excessive type length.
    pub fn expect_resolve(tcx: &Tcx, prog: &Program, env: crate::tcx::TypingEnv, def: DefId, args: &[TyId]) -> Self {
        match tcx.resolve_instance_raw(prog, env, def, args) {
            Ok(instance) => instance,
            Err(crate::next_solver::codegen::CodegenObligationError::Ambiguity) => {
                let length = type_length(tcx, args);
                let mut limit = 1usize << 24;
                if let Some(krate) = prog.crates.get(crate::layout::root_crate() as usize) {
                    let file = &prog.files[prog.mods[krate.root_mod as usize].file as usize];
                    for attr in &file.ast.root_attrs {
                        if attr.toks.hi == attr.toks.lo + 3 && file.tok_text(attr.toks.lo) == "type_length_limit" && file.tok_text(attr.toks.lo + 1) == "=" {
                            if let Ok(value) = file.tok_text(attr.toks.lo + 2).trim_matches('"').parse() { limit = value; }
                        }
                    }
                }
                if length > limit {
                    tcx.dcx.fatal(crate::next_solver::fulfill::ObligationCause { body_id: def, span: 0 },
                        format!("reached the type-length limit while instantiating `{}` (type length {length}, limit {limit})", prog.def_path(def)));
                }
                let args: Vec<String> = args.iter().map(|t| crate::typeck::ty_to_string(false, prog, tcx, *t)).collect();
                // the trait's impls whose self type is no nominal type (a parameter, an error, a
                // projection): the usual cause of an ambiguity no concrete type should have
                let tr = prog.def(def).parent;
                let mut blanket = Vec::new();
                if let Some(impls) = Some(tcx.trait_impls_of(prog, tr)) {
                    for imp in impls.iter() {
                        let Some(st) = tcx.impl_self(prog, *imp) else { continue };
                        if matches!(tcx.tys.kind(st), crate::types::TyKind::Param(..) | crate::types::TyKind::Infer(..) | crate::types::TyKind::Alias(..) | crate::types::TyKind::Error) {
                            let d = prog.def(*imp);
                            blanket.push(format!("{} for {}", prog.file_paths.get(d.file as usize).map_or("?", |p| p.as_str()), crate::typeck::ty_to_string(false, prog, tcx, st)));
                        }
                    }
                }
                blanket.truncate(6);
                panic!("failed to resolve instance for {} with [{}] (ambiguous; impls on non-nominal self types: {})", prog.def_path(def), args.join(", "), blanket.join("; "));
            }
            Err(error) => {
                let args: Vec<String> = args.iter().map(|t| crate::typeck::ty_to_string(false, prog, tcx, *t)).collect();
                panic!("failed to resolve instance for {} with [{}]: {error:?}", prog.def_path(def), args.join(", "))
            }
        }
    }
}
