//! A shareable body is certified against the crates it can observe. The
//! launch still certifies the entire application. Never project a proof
//! from another image without rebuilding its inputs in the receiving graph.
use super::{D, FxHashMap, FxHashSet, image, pool_identity::DefPathId};
use super::pool_cert::{CertRead, OwnInputProof, OwnPart, ReadKind, Subject, key_of};
use super::pool_data::ImportPolicy;
use super::pool_symbols::{Arg, Node, SymArena, SymRef, TyBytes};
use crate::cache_epoch::IrFeature;
use relax_pool_wire::{Digest32 as Id, recipe::AppSeal};
use std::collections::BTreeSet;

pub(super) struct Graph {
    /// Each revision includes all extern bindings and their transitive revisions.
    revisions: FxHashMap<Id, Scope>,
    /// Only a whole-program precompile can select a new allocator binding.
    allocator: Option<Id>,
    pub global: Id,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Scope {
    dag: Id,
    pub env: Id,
}

impl Scope {
    pub fn own(self, sym: Id, abi: Id) -> Option<OwnInputProof> {
        OwnInputProof::new([
            (OwnPart::CompileInputs, self.env),
            (OwnPart::Resolution, self.env),
            (OwnPart::Layout, abi),
            (OwnPart::Body, key_of(b"relax-target-body-v2", &[&sym.0, &self.dag.0])),
        ]).ok()
    }
}

/// Capture, family construction and adoption must resolve the same policy.
pub(super) fn import_policy(exports: &BTreeSet<String>, optional: &BTreeSet<String>, name: &str, function: bool) -> Option<ImportPolicy> {
    if exports.contains(name) || crate::jit::cache_target::runtime_symbol(name, function) {
        Some(ImportPolicy::Required)
    } else {
        (function && optional.contains(name)).then_some(ImportPolicy::Optional)
    }
}

/// All other importable symbols are required. The same optional list
/// can have a different meaning under a different host export table.
pub(super) fn imports(exports: &BTreeSet<String>, optional: &BTreeSet<String>) -> Id {
    let mut resolved = vec![ImportPolicy::Required as u8];
    for name in optional {
        if import_policy(exports, optional, name, true) != Some(ImportPolicy::Optional) { continue; }
        resolved.push(ImportPolicy::Optional as u8);
        resolved.extend_from_slice(&(name.len() as u64).to_le_bytes());
        resolved.extend_from_slice(name.as_bytes());
    }
    key_of(b"relax-target-imports-v1", &[&resolved])
}

impl Graph {
    pub fn measure(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, recipe: &crate::codedb::AppRecipe,
        seal: &AppSeal, policy: Id) -> Result<Self, String> {
        let revisions = recipe.pool_revisions().map_err(|e| format!("pool crate revisions: {e:?}"))?;
        let (allocator, lang) = recipe.pool_providers(prog, tcx, &revisions).map_err(|e| format!("pool providers: {e:?}"))?;
        let options = prog.session.options.fingerprint();
        let routes = seal.profile_flags & super::pool_runtime::desktop::LOWERING_FLAGS;
        let global = key_of(b"relax-global-compile-v2", &[&seal.abi.0, &seal.feature_flags.to_le_bytes(), &seal.std_digest.0,
            &seal.codegen_id.0, &options.to_le_bytes(), &seal.host_provided_abi.0, &routes.to_le_bytes(), &lang.0, &policy.0,
            &[super::pool_data::TlsForm::Block as u8]]);
        let verbose = prog.session.options.verbose;
        if verbose {
            eprintln!("pool DAG global={global:?} allocator={allocator:?} lang={lang:?} host={:?} options={options:x}", seal.host_provided_abi);
        }
        Self::from_revisions(recipe, global, revisions, Some(allocator), verbose)
    }

    /// The caller authenticated both the CodeDB recipe and dictionary
    /// against one launch. Sibling adoption always measures its own graph.
    pub fn restore(recipe: &crate::codedb::AppRecipe, global: Id) -> Result<Self, String> {
        let revisions = recipe.pool_revisions().map_err(|e| format!("pool crate revisions: {e:?}"))?;
        Self::from_revisions(recipe, global, revisions, None, false)
    }

    fn from_revisions(recipe: &crate::codedb::AppRecipe, global: Id, revisions: Vec<Id>, allocator: Option<Id>, verbose: bool) -> Result<Self, String> {
        if global.is_zero() || revisions.len() != recipe.crates.len() { return Err("unmeasured pool crates".into()); }
        let mut graph = Self { revisions: FxHashMap::default(), allocator, global };
        for (c, rev) in recipe.crates.iter().zip(revisions) {
            let scope = graph.scope(rev);
            if rev.is_zero() || graph.revisions.insert(c.id.logical, scope).is_some() { return Err("ambiguous pool revision".into()); }
            if verbose {
                let features: Vec<_> = c.cfg.iter().filter(|s| s.starts_with("feature=")).collect();
                eprintln!("pool crate {} logical={:?} revision={rev:?} features={features:?}", c.name, c.id.logical);
            }
        }
        Ok(graph)
    }

    fn scope(&self, dag: Id) -> Scope {
        Scope { dag, env: key_of(b"relax-crate-dag-env-v1", &[&self.global.0, &dag.0]) }
    }

    pub fn definition(&self, logical: Id) -> Option<Scope> {
        self.revisions.get(&logical).copied()
    }

    /// The namespace alone is insufficient for a downstream substitution
    /// into an upstream generic, including a closure hidden in a type.
    pub fn symbol(&self, arena: &SymArena, key: SymRef) -> Option<Scope> {
        let mut roots = Roots { graph: self, own: self.definition(arena.krate(key))?, revisions: Vec::new() };
        visit_symbol(arena, key, &mut roots, |roots, k| {
            if k != key { roots.add(arena.krate(k))?; }
            if let Node::ClosureOnceShim { closure, .. } = arena.node(k) {
                roots.add(DefPathId::namespace(&closure.0)?)?;
            }
            Some(())
        })?;
        Some(roots.finish())
    }

    /// A family is known before lowering. Its actual body can also retain
    /// copies, summaries and guards for other instances. Use the same named
    /// reads for both capture and adoption, including transitive InlineCopy.
    pub fn body(&self, owner: Id, reads: &[CertRead], features: u64, get: impl FnMut(Id) -> Option<Scope>) -> Option<Id> {
        self.body_inputs(owner, reads.iter().map(|r| (r.kind, r.subject)), features, get)
    }

    pub(super) fn body_inputs(&self, owner: Id, inputs: impl Iterator<Item = (ReadKind, Subject)>,
        features: u64, mut get: impl FnMut(Id) -> Option<Scope>) -> Option<Id> {
        let own = get(owner)?;
        let mut roots = Vec::new();
        // Callers name a stable slot. Only lowering the intrinsic inside
        // that slot selects the default heap or the program's static.
        if features & IrFeature::AllocatorShim.bit() != 0 { roots.push(self.allocator?); }
        for (kind, subject) in inputs {
            // Address-only fixups are named during encoding, after the
            // compiler has already finished taking its optimization inputs.
            if matches!(kind, ReadKind::AddressTaken | ReadKind::PatchOffset | ReadKind::GuardProducer) { continue; }
            if let Subject::InlineOnly(sym) | Subject::Code(sym) = subject {
                if sym == owner { continue; }
                let dep = get(sym)?.dag;
                if dep != own.dag { roots.push(dep); }
            }
        }
        if roots.is_empty() { return Some(own.env); }
        roots.push(own.dag);
        Some(self.scope(union(roots)).env)
    }
}

fn union(mut revisions: Vec<Id>) -> Id {
    revisions.sort_unstable();
    revisions.dedup();
    if revisions.len() == 1 { return revisions[0]; }
    let parts: Vec<_> = revisions.iter().map(|d| d.0.as_slice()).collect();
    key_of(b"relax-crate-dag-v1", &parts)
}

struct Roots<'a> {
    graph: &'a Graph,
    own: Scope,
    revisions: Vec<Id>,
}

impl Roots<'_> {
    fn add(&mut self, logical: Id) -> Option<()> {
        let dag = self.graph.definition(logical)?.dag;
        if dag != self.own.dag { self.revisions.push(dag); }
        Some(())
    }

    fn finish(mut self) -> Scope {
        if self.revisions.is_empty() { return self.own; }
        self.revisions.push(self.own.dag);
        self.graph.scope(union(self.revisions))
    }
}

fn visit_ty(v: &mut impl image::TypeVisitor, ty: &TyBytes) -> Option<()> {
    let mut d = D { b: &ty.0, p: 0 };
    image::skip_ty(&mut d, 0, v)?;
    (d.p == d.b.len()).then_some(())
}

pub(super) fn visit_args(v: &mut impl image::TypeVisitor, args: &[Arg]) -> Option<()> {
    for arg in args {
        let (Arg::Ty(ty) | Arg::Const { ty, .. }) = arg;
        visit_ty(v, ty)?;
    }
    Some(())
}

/// Re-certification and first-edit indexing follow the same structural
/// inputs, including the owner's substitutions and embedded drop plans.
pub(super) fn visit_symbol<V: image::TypeVisitor>(arena: &SymArena, key: SymRef, v: &mut V,
    mut member: impl FnMut(&mut V, SymRef) -> Option<()>) -> Option<()> {
    // Ordinary instances have no children and need no worklist.
    if let Node::Instance { args, .. } = arena.node(key) {
        member(v, key)?;
        return visit_args(v, args);
    }
    let mut todo = vec![key];
    let mut seen = FxHashSet::default();
    while let Some(k) = todo.pop() {
        if !seen.insert(k) { continue; }
        member(v, k)?;
        let node = arena.node(k);
        todo.extend(node.children());
        match node {
            Node::Instance { args, .. } | Node::VTableShim { args, .. } | Node::ReifyShim { args, .. }
            | Node::ClosureOnceShim { args, .. } | Node::Detached { args, .. } | Node::Alias { args, .. } => visit_args(v, args)?,
            Node::FnPtrShim { fn_ptr, args, .. } | Node::FnPtrAsPtrShim { fn_ptr, args, .. }
            | Node::FnPtrFromPtrShim { fn_ptr, args, .. } => { visit_ty(v, fn_ptr)?; visit_args(v, args)?; }
            Node::DropGlue { ty } | Node::CloneGlue { ty } | Node::CtorGlue { fn_ptr: ty, .. } => visit_ty(v, ty)?,
            Node::Closure { captures, .. } | Node::Coroutine { captures, .. } =>
                for ty in captures { visit_ty(v, ty)?; },
            Node::DropPlan { .. } | Node::Plain { .. } | Node::Sandbox { .. } | Node::Ctfe { .. } => {}
            Node::Symbolic { .. } => return None,
        }
    }
    Some(())
}

impl image::TypeVisitor for Roots<'_> {
    fn definition(&mut self, d: &mut D) -> Option<()> { self.add(DefPathId::namespace(d.bytes()?)?) }
    fn file(&mut self, d: &mut D) -> Option<()> { d.take(32).map(|_| ()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::pool_cert::{CertBuilder, CertRecord, Fact, ReadKind, inline_context};
    use super::super::pool_runtime::AppFactEnv;

    fn d(v: u8) -> Id { Id([v; 32]) }

    #[test]
    fn downstream_substitutions_and_upstream_impls_change_exactly_the_affected_families() {
        isolated_test!(downstream_substitutions_and_upstream_impls_change_exactly_the_affected_families);
        use super::super::{E, pool_cert::fn_code_key, pool_identity::CrateLogicalId, pool_symbols::DefBytes};
        use crate::codedb::{AppRecipe, GraphFacts};
        use crate::program::{DefId, Program};
        use std::sync::Arc;
        let families = |upstream: &str, downstream: &str, feature: bool, allocator: &str| {
            let mut prog = Program::new(&Arc::new(crate::Session::default()));
            let app = format!("pub struct Bar; impl Bar {{ pub fn value() -> u8 {{ {downstream} }} }} {allocator} fn main() {{}}");
            let base = format!("pub trait T {{ fn value() -> u8; }} impl T for u8 {{ fn value() -> u8 {{ {upstream} }} }}");
            for (name, src) in [("base", base.as_str()), ("widgets", "pub fn foo<A>() {} pub fn shared() {}"), ("app", &app)] {
                let path = format!("{name}/lib.rs");
                prog.sources = Arc::new(prog.sources.overlay(&path, src.as_bytes().into()));
                let deps = prog.crates.last().map(|k| (k.name, prog.crates.len() as u32 - 1)).into_iter().collect();
                prog.load_crate(name, &path, 2021, crate::cfg::CfgSet::host(&prog.session, &[]), deps).unwrap();
            }
            prog.resolve_imports();
            assert!(prog.errors.is_empty(), "{:?}", prog.errors);
            let mut recipe = AppRecipe::of_program(&prog, &GraphFacts { root: 2, ..Default::default() }).unwrap();
            if feature { recipe.crates[1].cfg.insert("feature=extra".into()); }
            let seal = super::super::pool_pack::tests::seal(1);
            let graph = Graph::measure(&prog, &crate::tcx::Tcx::new(), &recipe, &seal, d(5)).unwrap();
            let anchors = crate::dirs::Anchors::current("");
            let path = |name: &str| {
                let i = prog.defs.iter().position(|v| prog.syms.str(v.name) == name).unwrap();
                let krate = recipe.crates[prog.defs[i].krate as usize].id.logical;
                DefBytes(DefPathId::of(&prog, CrateLogicalId(krate), DefId(i as u32), &anchors).unwrap().shared_bytes())
            };
            let mut ty = E::default();
            ty.u8(12); // ADT with no regions or type arguments.
            ty.bytes(&path("Bar").0);
            ty.u32(0);
            ty.u32(0);
            let bar = TyBytes(ty.0.into());
            let mut arena = SymArena::default();
            let mut family = |k: usize, node| {
                let r = arena.intern(recipe.crates[k].id.logical, node).unwrap();
                let sym = arena.sym(r);
                let scope = graph.symbol(&arena, r).unwrap();
                fn_code_key(&sym, &scope.own(sym, seal.abi).unwrap(), &seal.abi, arena.mode(r)).unwrap()
            };
            let shared = family(1, Node::Instance { def: path("shared"), args: vec![] });
            let shim = graph.body(shared, &[], IrFeature::AllocatorShim.bit(), |_| graph.definition(recipe.crates[1].id.logical)).unwrap();
            [
                shared,
                family(1, Node::Instance { def: path("foo"), args: vec![Arg::Ty(bar.clone())] }),
                family(1, Node::VTableShim { def: path("foo"), args: vec![Arg::Ty(bar.clone())] }),
                family(0, Node::DropGlue { ty: bar }),
                shim,
            ]
        };
        let original = families("1", "2", false, "");
        assert_eq!(original, families("1", "2", false, ""));
        let affected = |new: [Id; 5]| std::array::from_fn::<_, 5, _>(|i| original[i] != new[i]);
        assert_eq!(affected(families("1", "3", false, "")), [false, true, true, true, false]);
        assert_eq!(affected(families("3", "2", false, "")), [true; 5]);
        assert_eq!(affected(families("1", "2", true, "")), [true; 5]);
        let heap = families("1", "2", false, "#[global_allocator] static HEAP: u8 = 0;");
        let replacement = families("1", "2", false, "#[global_allocator] static OTHER: u8 = 0;");
        assert_eq!(affected(heap), [false, true, true, true, true]);
        assert_eq!(heap[0], replacement[0]);
        assert!(heap[1..].iter().zip(&replacement[1..]).all(|(old, new)| old != new));
    }

    #[test]
    fn copied_crates_are_measured_again_before_projection() {
        let graph = Graph { global: d(1), revisions: FxHashMap::default(), allocator: None };
        let mut b = CertBuilder::new();
        b.read(ReadKind::OwnLowering, Subject::SelfRef, Id::ZERO, Fact::legacy(8));
        b.read(ReadKind::InlineCopy, Subject::InlineOnly(d(3)), inline_context(true), Fact::legacy(9));
        let input = |rev| graph.body(d(2), b.reads(), 0, |sym| Some(graph.scope(if sym == d(2) { d(4) } else { rev }))).unwrap();
        let scope = input(d(5));
        let changed = input(d(6));
        assert_ne!(scope, changed);
        let mut cert = b.seal_body(d(2), Some(scope)).unwrap();
        let saved = cert.digest();
        let app = |environment| AppFactEnv { abi: d(7), environment };
        cert.project(d(2), scope, d(8)).unwrap();
        let mut adopted = CertRecord::open(&cert.encode(), &saved).unwrap();
        assert!(!adopted.validate(&d(2), &app(d(9))).is_hit());
        assert!(adopted.unproject(d(2), changed, d(8)).is_err());
        adopted.unproject(d(2), scope, d(8)).unwrap();
        assert!(adopted.validate(&d(2), &app(scope)).is_hit());
        assert!(!adopted.validate(&d(2), &app(changed)).is_hit());
        adopted.project(d(2), scope, d(9)).unwrap();
        assert!(adopted.validate(&d(2), &app(d(9))).is_hit());
        assert_eq!(adopted.digest(), saved);
        assert!(adopted.reads().iter().any(|r| r.kind == ReadKind::InlineCopy && r.subject == Subject::InlineOnly(d(3))));
    }

    #[test]
    fn import_projection_checks_the_app_and_the_declaration() {
        use super::super::{pool_data::{Import, ImportKind}, pool_runtime::pool_import_abi};
        let abi = d(1);
        let app = d(2);
        let old = Import { kind: ImportKind::Function, abi: pool_import_abi(abi, d(3), "abs", true),
            def: d(3), name: "abs".into(), policy: ImportPolicy::Required };
        let mut row = old.clone();
        row.rebind(abi, app).unwrap();
        assert_ne!(row.abi, old.abi);
        assert!(row.rebind(d(4), abi).is_err());
        row.kind = ImportKind::Static;
        assert!(row.rebind(app, abi).is_err());
        row.kind = ImportKind::Function;
        row.rebind(app, abi).unwrap();
        assert_eq!(row, old);
    }

    #[test]
    fn resolved_import_policy_distinguishes_families() {
        let declared = BTreeSet::from(["optional_external".to_string()]);
        let empty = BTreeSet::new();
        let name = "optional_external";
        assert_eq!(import_policy(&empty, &declared, name, true), Some(ImportPolicy::Optional));
        assert_eq!(import_policy(&declared, &declared, name, true), Some(ImportPolicy::Required));
        assert_eq!(import_policy(&empty, &declared, name, false), None);
        let family = |exports, optional| {
            let inputs = Graph { global: imports(exports, optional), revisions: FxHashMap::default(), allocator: None }
                .scope(d(1)).own(d(2), d(3)).unwrap();
            super::super::pool_cert::fn_code_key(&d(2), &inputs, &d(3), relax_pool_wire::LoweringMode::Normal).unwrap()
        };
        assert_ne!(family(&empty, &declared), family(&declared, &declared));
        assert_eq!(family(&empty, &empty), family(&declared, &declared));
    }
}
