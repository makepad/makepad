use crate::expr_use::{BorrowKind, Projection};
use crate::tcx::Tcx;
use crate::typeck::Body;
use crate::types::{TyId, TyKind};

impl super::Layouts {
    /// An offline collection never replaces a file. The current storage
    /// remains available to later lowerings and layout probes.
    pub fn retire_precompile_closure_history(&mut self, prog: &crate::program::Program) {
        if !prog.has_edit_versions() && self.environments.is_none() {
            self.version_storage = Default::default();
            self.environments = Some(Default::default());
        }
    }
}

#[test]
fn precompile_keeps_the_current_closure_environment() {
    let prog = crate::program::Program::new(&std::sync::Arc::new(crate::Session::default()));
    let mut layouts = super::Layouts::new();
    let ty = TyId(1);
    let storage = ClosureStorage { roots: vec![7], ..Default::default() };
    layouts.closure_storage.insert(ty, storage.clone().into());
    layouts.version_storage.insert(ty, storage.clone().into());
    layouts.retire_precompile_closure_history(&prog);
    assert!(layouts.version_storage.get(&ty).is_none());
    assert!(layouts.closure_storage.get(&ty).as_deref() == Some(&storage));
    let shared = layouts.environment(&storage);
    assert!(std::sync::Arc::ptr_eq(&shared, &layouts.environment(&storage)));
    let owned = ClosureStorage { drop_flags: true, ..storage };
    assert!(!std::sync::Arc::ptr_eq(&shared, &layouts.environment(&owned)));
}

// EXCEPTION(N4): root-slot closure storage until per-place capture codegen
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct ClosureStorage {
    pub fields: Vec<TyId>,
    pub roots: Vec<u32>,
    pub by_value: Vec<bool>,
    pub owned_paths: Vec<Option<Vec<Vec<u32>>>>,
    /// Per root: its field is a `&mut T` the closure only reads through (every capture is a
    /// shared borrow of a place behind it). rustc's capture there is a `&` of that place, which
    /// is Copy: a clone of the closure copies the pointer (the field keeps the `&mut T` value
    /// for the root-slot ABI above, and a `&mut` is never Clone itself).
    pub shared_reborrow: Vec<bool>,
    pub drop_flags: bool,
}

impl ClosureStorage {
    pub fn new(tcx: &Tcx, body: &Body, ce: u32) -> Self {
        Self::with_types(tcx, body, ce, |ty| ty)
    }

    /// The parent may be the shared typeck result. Normalize capture reads without
    /// copying its tables (rustc_codegen_ssa::mir::FunctionCx::monomorphize).
    pub fn for_codegen(prog: &crate::program::Program, tcx: &Tcx, body: &Body, ce: u32) -> Self {
        Self::with_types(tcx, body, ce, |ty| tcx.normalize_erasing_regions(
            prog, crate::tcx::TypingEnv::fully_monomorphized(prog), ty))
    }

    fn with_types(tcx: &Tcx, body: &Body, ce: u32, ty: impl Fn(TyId) -> TyId) -> Self {
        let captures = &body.min_captures[&ce].captures;
        let roots: Vec<_> = body
            .closure_locals
            .get(&ce)
            .into_iter()
            .flatten()
            .copied()
            .filter(|root| captures.iter().any(|c| c.place.root == *root))
            .collect();
        let mut by_value = Vec::new();
        let mut shared_reborrow = Vec::new();
        let mut fields = Vec::new();
        let mut upvars = Vec::new();
        for &root in &roots {
            let cs: Vec<_> = captures.iter().filter(|c| c.place.root == root).collect();
            let ty = ty(body.locals[root as usize].ty);
            // A captured *ref is already a pointer to its referent. The old
            // ABI accesses the root, so store that reference value, not &ref.
            let deref_shared = matches!(tcx.tys.kind(ty), TyKind::Ref(..))
                && cs.iter().all(|c| {
                    c.place
                        .projections
                        .first()
                        .is_some_and(|p| p.0 == Projection::Deref)
                });
            let value = deref_shared || cs.iter().any(|c| c.info.kind == crate::upvar::CaptureKind::ByValue);
            let mutable = cs.iter().any(|c| {
                matches!(
                    c.info.kind,
                    crate::upvar::CaptureKind::ByRef(BorrowKind::Mut | BorrowKind::UniqueImm)
                )
            });
            by_value.push(value);
            shared_reborrow.push(deref_shared && matches!(tcx.tys.kind(ty), TyKind::Ref(true, ..))
                && cs.iter().all(|c| c.info.kind == crate::upvar::CaptureKind::ByRef(BorrowKind::Imm)));
            upvars.push(if value {
                ty
            } else {
                tcx.tys.intern(TyKind::Ref(mutable, ty, crate::types::RegionId::ERASED))
            });
            let mut fs = Vec::new();
            let precise = value
                && !deref_shared
                && cs.iter().filter(|c| c.info.kind == crate::upvar::CaptureKind::ByValue).all(|c| {
                    let path: Vec<_> = c.place.projections.iter().map_while(|(p, _)| {
                        if let Projection::Field(0, field) = p { Some(*field) } else { None }
                    }).collect();
                    if path.is_empty() { false } else { fs.push(path); true }
                });
            fs.sort_unstable();
            fs.dedup();
            // Truncation at a dereference may leave a parent and its child.
            // The parent already owns the whole subtree.
            let mut minimal: Vec<Vec<u32>> = Vec::new();
            for path in fs {
                if !minimal.iter().any(|parent| path.starts_with(parent)) { minimal.push(path); }
            }
            fields.push(precise.then_some(minimal));
        }
        let result = &body.min_captures[&ce];
        let drop_flags = if result.suspension_points.is_some() {
            by_value.iter().any(|v| *v)
        } else { result.kind == crate::upvar::ClosureKind::FnOnce };
        if drop_flags { for _ in &roots { upvars.push(tcx.tys.u8_); } }
        if let Some(points) = result.suspension_points {
            let states = points as u64 + 3;
            upvars.push(tcx.tys.prim(if states <= 1 << 8 { crate::program::Prim::U8 }
                else if states <= 1 << 16 { crate::program::Prim::U16 } else { crate::program::Prim::U32 }));
        }
        Self { fields: upvars, roots, by_value, owned_paths: fields, shared_reborrow, drop_flags }
    }
}
