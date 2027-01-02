//! A shareable body is certified against the interfaces of the crates it can
//! observe and the text of each item whose body it read. The launch still
//! certifies the entire application. Never project a proof from another image
//! without rebuilding its inputs in the receiving graph.
//!
//! An item's text enters the scope of every symbol that names it, so a read of
//! a symbol in a certificate is also a read of its body. A crate whose bodies
//! can be observed without such a read is keyed by its whole source instead.
use super::{D, FxHashMap, FxHashSet, image, items::{BodyTexts, ItemText}, pool_identity::DefPathId};
use super::pool_cert::{CertRead, OwnInputProof, OwnPart, ReadKind, Subject, key_of, key_of_each};
use super::pool_data::ImportPolicy;
use super::pool_symbols::{Arg, Node, SymArena, SymRef, TyBytes};
use crate::cache_epoch::IrFeature;
use crate::codedb::{AppRecipe, PoolRevision};
use crate::program::{DefId, DefKind, Program};
use relax_pool_wire::{Digest32 as Id, recipe::AppSeal};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};

pub(super) struct Graph {
    /// Each revision includes all extern bindings and their transitive revisions.
    crates: FxHashMap<Id, Crate>,
    /// Only a whole-program precompile can select a new allocator binding.
    allocator: Option<Id>,
    /// The optional imports each crate declares. They are inputs of its revision.
    optional: OptionalImports,
    pub global: Id,
}

/// The functions a crate declares that its app can lack, by the crate's index.
pub(crate) type OptionalImports = BTreeMap<u32, BTreeSet<String>>;

#[derive(Clone, Copy)]
struct Crate {
    scope: Scope,
    /// The whole source, when the scope's revision leaves out the crate's bodies.
    source: Option<Id>,
}

/// The inputs a symbol can observe: crates by their interface, then the texts of
/// the items it names. Zero: it names none beyond what the interfaces state.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Scope {
    dag: Id,
    bodies: Id,
    pub env: Id,
}

impl Scope {
    fn new(global: Id, dag: Id, bodies: Id) -> Self {
        Self { dag, bodies, env: key_of(b"relax-crate-dag-env-v2", &[&global.0, &dag.0, &bodies.0]) }
    }

    pub fn own(self, sym: Id, abi: Id) -> Option<OwnInputProof> {
        OwnInputProof::new([
            (OwnPart::CompileInputs, self.env),
            (OwnPart::Resolution, self.env),
            (OwnPart::Layout, abi),
            (OwnPart::Body, key_of(b"relax-target-body-v3", &[&sym.0, &self.dag.0, &self.bodies.0])),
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

/// The recipe with each `OUT_DIR` by its anchored path, so that a script's output has one revision
/// in every run dir. Its files keep their digests, and a crate whose code can hold the path itself
/// (OUT_DIR_VALUE, or a module compiled from the folder) keeps the path.
fn portable(recipe: &AppRecipe) -> Cow<'_, AppRecipe> {
    use crate::codedb::{Input, InputKind};
    let digest = |bytes: &[u8]| Id(makepad_core_util::sha256::sha256(bytes));
    let mut recipe = Cow::Borrowed(recipe);
    for i in 0..recipe.crates.len() {
        let c = &recipe.crates[i];
        let Some((at, dir)) = c.script.env.iter().enumerate().find_map(|(i, (k, v))| Some((i, v.as_ref().filter(|_| k == "OUT_DIR")?))) else { continue };
        let anchored = crate::dirs::anchored(dir).into_owned();
        // (an anchor's own folder ends in its marker)
        let below = if anchored.ends_with('\0') { anchored.clone() } else { format!("{}/", anchored.trim_end_matches('/')) };
        if anchored == *dir || c.late.keys().any(|k| k.input.name == crate::crates::OUT_DIR_VALUE
                || (k.input.kind == InputKind::LateSource && k.input.name.starts_with(&below)))
            || c.probes.iter().any(|(p, hash)| matches!(p.kind, InputKind::Source | InputKind::Module) && hash.is_some() && p.name.starts_with(&below)) { continue; }
        let raw = digest(dir.as_bytes());
        let c = &mut recipe.to_mut().crates[i];
        let (content, ledger_hash) = (digest(anchored.as_bytes()), crate::sip::late_hash(Some(anchored.as_bytes())));
        c.script.env[at].1 = Some(anchored);
        if let Some(value) = c.probes.get_mut(&Input { kind: InputKind::Environment, name: "OUT_DIR".into() }) {
            if *value == Some(raw) { *value = Some(content); }
        }
        for (_, proof) in c.late.iter_mut().filter(|(k, p)| k.input.kind == InputKind::Environment && k.input.name == "OUT_DIR" && p.content == Some(raw)) {
            proof.content = Some(content);
            proof.ledger_hash = ledger_hash;
        }
    }
    recipe
}

impl Graph {
    pub fn measure(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, recipe: &AppRecipe,
        seal: &AppSeal, exports: &BTreeSet<String>, list: &BTreeSet<String>) -> Result<Self, String> {
        // A body names an import its own crate or a dependency declares, so the
        // policy reaches every body that can observe it through the revisions.
        let mut optional = OptionalImports::new();
        for (i, def) in prog.defs.iter().enumerate() {
            if list.is_empty() { break; }
            if def.kind != crate::program::DefKind::ForeignFn { continue; }
            let name = crate::global_asm::foreign_link_name(prog, crate::program::DefId(i as u32));
            if import_policy(exports, list, &name, true) == Some(ImportPolicy::Optional) {
                optional.entry(def.krate).or_default().insert(name);
            }
        }
        let revisions = portable(recipe).pool_revisions_with(&optional).map_err(|e| format!("pool crate revisions: {e:?}"))?;
        let (allocator, lang) = recipe.pool_providers(prog, tcx, &revisions).map_err(|e| format!("pool providers: {e:?}"))?;
        let options = prog.session.options.fingerprint();
        let routes = seal.profile_flags & super::pool_runtime::desktop::LOWERING_FLAGS;
        let global = key_of(b"relax-global-compile-v3", &[&seal.abi.0, &seal.feature_flags.to_le_bytes(), &seal.std_digest.0,
            &seal.codegen_id.0, &options.to_le_bytes(), &seal.host_provided_abi.0, &routes.to_le_bytes(), &lang.0,
            &[super::pool_data::TlsForm::Block as u8]]);
        let verbose = prog.session.options.verbose;
        if verbose {
            eprintln!("pool DAG global={global:?} allocator={allocator:?} lang={lang:?} host={:?} options={options:x}", seal.host_provided_abi);
        }
        let mut graph = Self::from_revisions(recipe, global, revisions, Some(allocator), verbose)?;
        graph.optional = optional;
        Ok(graph)
    }

    /// Whether the revision of crate `krate` holds this optional import.
    pub fn holds_optional(&self, krate: u32, name: &str) -> bool {
        self.optional.get(&krate).is_some_and(|names| names.contains(name))
    }

    /// The caller authenticated both the CodeDB recipe and dictionary
    /// against one launch. Sibling adoption always measures its own graph.
    pub fn restore(recipe: &AppRecipe, global: Id) -> Result<Self, String> {
        let revisions = portable(recipe).pool_revisions().map_err(|e| format!("pool crate revisions: {e:?}"))?;
        Self::from_revisions(recipe, global, revisions, None, false)
    }

    fn from_revisions(recipe: &AppRecipe, global: Id, revisions: Vec<PoolRevision>, allocator: Option<Id>, verbose: bool) -> Result<Self, String> {
        if global.is_zero() || revisions.len() != recipe.crates.len() { return Err("unmeasured pool crates".into()); }
        let mut graph = Self { crates: FxHashMap::default(), allocator, optional: OptionalImports::new(), global };
        for (c, rev) in recipe.crates.iter().zip(revisions) {
            let scope = graph.scope(rev.interface, Id::ZERO);
            let krate = Crate { scope, source: rev.bodies.then_some(rev.source) };
            if rev.interface.is_zero() || rev.source.is_zero() || graph.crates.insert(c.id.logical, krate).is_some() {
                return Err("ambiguous pool revision".into());
            }
            if verbose {
                let features: Vec<_> = c.cfg.iter().filter(|s| s.starts_with("feature=")).collect();
                eprintln!("pool crate {} logical={:?} revision={rev:?} features={features:?}", c.name, c.id.logical);
            }
        }
        Ok(graph)
    }

    fn scope(&self, dag: Id, bodies: Id) -> Scope {
        Scope::new(self.global, dag, bodies)
    }

    fn definition(&self, logical: Id) -> Option<Scope> {
        Some(self.crates.get(&logical)?.scope)
    }

    /// What a static's storage stands on. The interface states a static with its
    /// initializer, except one that a body defines.
    pub fn storage(&self, logical: Id, text: ItemText) -> Option<Scope> {
        let c = self.crates.get(&logical)?;
        let Some(source) = c.source else { return Some(c.scope) };
        Some(match text {
            ItemText::Interface | ItemText::Body { nested: false, .. } => c.scope,
            ItemText::Body { digest, nested: true } => self.scope(c.scope.dag, digest),
            ItemText::Unknown => self.scope(c.scope.dag, source),
        })
    }

    /// The namespace alone is insufficient for a downstream substitution
    /// into an upstream generic, including a closure hidden in a type. Only
    /// `texts` resolves a definition in the receiving program.
    pub fn symbol(&self, arena: &SymArena, key: SymRef, texts: &dyn Fn(&[u8]) -> ItemText) -> Option<Scope> {
        let mut roots = Roots { graph: self, own: self.definition(arena.krate(key))?, revisions: Vec::new(), bodies: Vec::new(), texts };
        visit_symbol(arena, key, &mut roots, |roots, k| {
            if k != key { roots.add(arena.krate(k))?; }
            match arena.node(k) {
                Node::Instance { def, .. } | Node::VTableShim { def, .. } | Node::ReifyShim { def, .. } | Node::FnPtrShim { def, .. }
                | Node::FnPtrAsPtrShim { def, .. } | Node::FnPtrFromPtrShim { def, .. } | Node::Detached { def, .. }
                | Node::Alias { def, .. } => roots.named(&def.0),
                Node::ClosureOnceShim { call_once, closure, .. } => { roots.named(&call_once.0)?; roots.named(&closure.0) }
                Node::DropGlue { .. } | Node::CloneGlue { .. } | Node::CtorGlue { .. } | Node::DropPlan(_) | Node::Closure { .. }
                | Node::Coroutine(_) | Node::Plain { .. } | Node::Sandbox { .. } | Node::Ctfe { .. } => Some(()),
                Node::Symbolic { .. } => None,
            }
        })?;
        Some(roots.finish())
    }

    /// A family is known before lowering. Its actual body can also retain
    /// copies, summaries and guards for other instances. Use the same named
    /// reads for both capture and adoption, including transitive InlineCopy.
    pub fn body(&self, owner: Id, reads: &[CertRead], features: u64, get: impl FnMut(Id) -> Option<Scope>) -> Option<Id> {
        self.body_inputs(owner, reads.iter().map(|r| (r.kind, r.subject)), features, get).map(BodyInputs::environment)
    }

    pub(super) fn body_inputs(&self, owner: Id, inputs: impl Iterator<Item = (ReadKind, Subject)>,
        features: u64, mut get: impl FnMut(Id) -> Option<Scope>) -> Option<BodyInputs> {
        let own = get(owner)?;
        let mut roots = Vec::new();
        let mut bodies = Vec::new();
        // Callers name a stable slot. Only lowering the intrinsic inside
        // that slot selects the default heap or the program's static.
        if features & IrFeature::AllocatorShim.bit() != 0 { roots.push(self.allocator?); }
        for (kind, subject) in inputs {
            // Address-only fixups are named during encoding, after the
            // compiler has already finished taking its optimization inputs.
            if kind == ReadKind::AddressTaken { continue; }
            if let Subject::InlineOnly(sym) | Subject::Code(sym) = subject {
                if sym == owner { continue; }
                let dep = get(sym)?;
                if dep.dag != own.dag { roots.push(dep.dag); }
                if dep.bodies != own.bodies && !dep.bodies.is_zero() { bodies.push(dep.bodies); }
            }
        }
        if roots.is_empty() && bodies.is_empty() { return Some(BodyInputs::Known(own.env)); }
        roots.push(own.dag);
        if !own.bodies.is_zero() { bodies.push(own.bodies); }
        Some(BodyInputs::Union { global: self.global, roots, bodies })
    }
}

/// What a body's environment stands on, looked up under the dictionary's lock. Nothing of the
/// dictionary is needed to sort and hash it.
pub(super) enum BodyInputs {
    Known(Id),
    Union { global: Id, roots: Vec<Id>, bodies: Vec<Id> },
}

impl BodyInputs {
    pub fn environment(self) -> Id {
        match self {
            Self::Known(env) => env,
            Self::Union { global, roots, bodies } => Scope::new(global, union(roots), union(bodies)).env,
        }
    }
}

fn union(mut revisions: Vec<Id>) -> Id {
    revisions.sort_unstable();
    revisions.dedup();
    if revisions.is_empty() { return Id::ZERO; }
    if revisions.len() == 1 { return revisions[0]; }
    key_of_each(b"relax-crate-dag-v1", revisions.iter().map(|d| d.0.as_slice()))
}

/// The item texts of one program, by definition. Capture and the adoption
/// workers share them.
pub(super) struct Texts {
    files: Vec<OnceLock<BodyTexts>>,
    /// Files the program loaded after this was made.
    late: Mutex<FxHashMap<u32, Arc<BodyTexts>>>,
}

impl Texts {
    pub fn new(prog: &Program) -> Self {
        Self { files: (0..prog.files.len()).map(|_| OnceLock::new()).collect(), late: Mutex::default() }
    }

    pub fn of(&self, prog: &Program, d: DefId) -> ItemText {
        let d = if d.is_body_local() { d.body_owner() } else { d };
        if !prog.has_def(d) { return ItemText::Unknown; }
        let def = prog.def(d);
        if matches!(def.kind, DefKind::Mod | DefKind::Prim(_)) { return ItemText::Interface; }
        // The recipe's sources are the boot's. A live edit is keyed by neither.
        let file = prog.first_version(def.file);
        let Some(item) = crate::program::item_in_version(prog, d, file) else { return ItemText::Unknown };
        let Some(source) = prog.files.get(file as usize) else { return ItemText::Unknown };
        if let Some(slot) = self.files.get(file as usize) {
            let texts = slot.get_or_init(|| BodyTexts::new(source));
            if texts.is_of(source) { return texts.of(item); }
        }
        let texts = {
            let mut late = self.late.lock().unwrap_or_else(|e| e.into_inner());
            match late.get(&file).filter(|t| t.is_of(source)) {
                Some(texts) => texts.clone(),
                None => {
                    let texts = Arc::new(BodyTexts::new(source));
                    late.insert(file, texts.clone());
                    texts
                }
            }
        };
        texts.of(item)
    }
}

struct Roots<'a> {
    graph: &'a Graph,
    own: Scope,
    revisions: Vec<Id>,
    bodies: Vec<Id>,
    texts: &'a dyn Fn(&[u8]) -> ItemText,
}

impl Roots<'_> {
    fn add(&mut self, logical: Id) -> Option<()> {
        let dag = self.graph.definition(logical)?.dag;
        if dag != self.own.dag { self.revisions.push(dag); }
        Some(())
    }

    /// Code made for this symbol can come from the definition's body.
    fn named(&mut self, path: &[u8]) -> Option<()> {
        let logical = DefPathId::namespace(path)?;
        self.add(logical)?;
        if let Some(source) = self.graph.crates.get(&logical)?.source {
            match (self.texts)(path) {
                ItemText::Interface => {}
                ItemText::Body { digest, .. } => self.bodies.push(digest),
                ItemText::Unknown => self.bodies.push(source),
            }
        }
        Some(())
    }

    fn finish(mut self) -> Scope {
        if self.revisions.is_empty() && self.bodies.is_empty() { return self.own; }
        self.revisions.push(self.own.dag);
        self.graph.scope(union(self.revisions), union(self.bodies))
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
            Node::Closure { .. } | Node::Coroutine(_) =>
                for ty in node.closure()?.2 { visit_ty(v, ty)?; },
            Node::DropPlan(_) | Node::Plain { .. } | Node::Sandbox { .. } | Node::Ctfe { .. } => {}
            Node::Symbolic { .. } => return None,
        }
    }
    Some(())
}

impl image::TypeVisitor for Roots<'_> {
    fn definition(&mut self, d: &mut D) -> Option<()> { self.named(d.bytes()?) }
    fn file(&mut self, d: &mut D) -> Option<()> { d.take(32).map(|_| ()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::pool_cert::{CertBuilder, CertRecord, Fact, ReadKind, inline_context};
    use super::super::pool_runtime::AppFactEnv;

    fn d(v: u8) -> Id { Id([v; 32]) }

    #[test]
    fn a_union_names_its_revisions_once_in_order() {
        assert_eq!((union(vec![]), union(vec![d(3), d(3)])), (Id::ZERO, d(3)));
        assert_eq!(union(vec![d(9), d(2), d(9), d(4)]), key_of(b"relax-crate-dag-v1", &[&d(2).0, &d(4).0, &d(9).0]));
    }

    #[test]
    fn downstream_substitutions_and_upstream_impls_change_exactly_the_affected_families() {
        isolated_test!(downstream_substitutions_and_upstream_impls_change_exactly_the_affected_families);
        use super::super::{E, pool_cert::fn_code_key, pool_identity::CrateLogicalId, pool_symbols::DefBytes};
        use crate::codedb::GraphFacts;
        use crate::program::{DefId, Program};
        use std::sync::Arc;
        let measure = |upstream: &str, downstream: &str, feature: bool, allocator: &str, body: &str| {
            let mut prog = Program::new(&Arc::new(crate::Session::default()));
            let app = format!("pub struct Bar; impl Bar {{ pub const N: u8 = {downstream}; pub fn value() -> u8 {{ {body} }} }} {allocator} fn main() {{}}");
            let base = format!("pub trait T {{ const N: u8; fn value() -> u8; }} impl T for u8 {{ const N: u8 = {upstream}; fn value() -> u8 {{ {body} }} }}");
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
            let graph = Graph::measure(&prog, &crate::tcx::Tcx::new(), &recipe, &seal, &BTreeSet::new(), &BTreeSet::new()).unwrap();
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
            let texts = Texts::new(&prog);
            let resolve = |bytes: &[u8]| (0..prog.defs.len() as u32).map(DefId).find(|&d| {
                let krate = recipe.crates[prog.def(d).krate as usize].id.logical;
                DefPathId::of(&prog, CrateLogicalId(krate), d, &anchors).is_ok_and(|p| p.bytes() == bytes)
            }).map_or(ItemText::Unknown, |d| texts.of(&prog, d));
            let mut arena = SymArena::default();
            let mut family = |k: usize, node| {
                let r = arena.intern(recipe.crates[k].id.logical, node).unwrap();
                let sym = arena.sym(r);
                let scope = graph.symbol(&arena, r, &resolve).unwrap();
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
        let families = |upstream: &str, downstream: &str, feature: bool, allocator: &str| measure(upstream, downstream, feature, allocator, "0");
        let original = families("1", "2", false, "");
        assert_eq!(original, families("1", "2", false, ""));
        let affected = |new: [Id; 5]| std::array::from_fn::<_, 5, _>(|i| original[i] != new[i]);
        assert_eq!(affected(families("1", "3", false, "")), [false, true, true, true, false]);
        assert_eq!(affected(families("3", "2", false, "")), [true; 5]);
        assert_eq!(affected(families("1", "2", true, "")), [true; 5]);
        assert_eq!(original, measure("1", "2", false, "", "9"), "a body enters only through a read of it");
        let heap = families("1", "2", false, "#[global_allocator] static HEAP: u8 = 0;");
        let replacement = families("1", "2", false, "#[global_allocator] static OTHER: u8 = 0;");
        assert_eq!(affected(heap), [false, true, true, true, true]);
        assert_eq!(heap[0], replacement[0]);
        assert!(heap[1..].iter().zip(&replacement[1..]).all(|(old, new)| old != new));
    }

    /// One script's output in two run dirs: the crate that includes it and its dependent keep their
    /// identity and revision. A changed file, or code that can hold the path, does not.
    #[test]
    fn a_build_script_output_has_one_identity_in_every_run_dir() {
        isolated_test!(a_build_script_output_has_one_identity_in_every_run_dir);
        use crate::codedb::{GraphFacts, ScriptDelta};
        use crate::crates::{CrateNode, crate_envs};
        let base = std::env::temp_dir().join(format!("relax-pool-out-dir-{}", std::process::id()));
        let measure = |run: &str, generated: &str, extra: &str| {
            crate::sip::reset_late(); // each run dir's precompile is its own process
            let run = base.join(run);
            let out = run.join("build/gen-1/out");
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(out.join("gen.rs"), generated).unwrap();
            std::fs::write(out.join("sub.rs"), "pub const S: u8 = 1;").unwrap();
            let out = out.to_str().unwrap().to_string();
            crate::dirs::set_target_anchors_override(Some(crate::dirs::Anchors::of(&[("run", run.to_str().unwrap())], "")));
            let env = vec![("OUT_DIR".to_string(), out)];
            let mut prog = Program::new(&Arc::new(crate::Session::default()));
            let cfg = crate::cfg::CfgSet::host(&prog.session, &[]);
            let deps = [(0, "gen".to_string())];
            let node = |name, root, env, deps| CrateNode { name, version: "1.0.0", registry: false, root, edition: 2021, proc_macro: false,
                bin: false, harness: false, host: false, features: &[], cfg: &[], env, deps };
            let envs = crate_envs(&[node("gen", "gen/lib.rs", &env, &[]), node("app", "app/lib.rs", &[], &deps)], &[]).unwrap();
            let include = format!("include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\")); {extra}");
            for (i, (name, src)) in [("gen", include.as_str()), ("app", "pub fn main() {}")].into_iter().enumerate() {
                let path = format!("{name}/lib.rs");
                prog.sources = Arc::new(prog.sources.overlay(&path, src.as_bytes().into()));
                prog.set_crate_env(crate::preload::crate_key(name, &path, &cfg), envs[i].clone());
                let deps = prog.crates.last().map(|k| (k.name, 0)).into_iter().collect();
                prog.load_crate(name, &path, 2021, cfg.clone(), deps).unwrap();
            }
            prog.resolve_imports();
            assert!(prog.errors.is_empty(), "{:?}", prog.errors);
            let mut facts = GraphFacts { root: 1, ..Default::default() };
            facts.scripts.insert(0, ScriptDelta { env: env.into_iter().map(|(k, v)| (k, Some(v))).collect(), ..Default::default() });
            let recipe = AppRecipe::of_program(&prog, &facts).unwrap();
            assert_eq!(recipe.crates[0].script.out_dir.len(), 2);
            let seal = super::super::pool_pack::tests::seal(1);
            let graph = Graph::measure(&prog, &crate::tcx::Tcx::new(), &recipe, &seal, &BTreeSet::new(), &BTreeSet::new()).unwrap();
            assert_eq!(Graph::restore(&recipe, graph.global).unwrap().crates.len(), 2);
            [0, 1].map(|i| {
                let logical = recipe.crates[i].id.logical;
                let c = graph.crates[&logical];
                (logical, c.scope, c.source)
            })
        };
        let data = "pub const N: u8 = 1;";
        let a = measure("dir_a", data, "");
        let b = measure("dir_b", data, "");
        assert_eq!(a.map(|c| c.0), b.map(|c| c.0), "crate identities");
        assert!(a == b, "crate revisions");
        let differ = |run: &str, other: [(Id, Scope, Option<Id>); 2], generated: &str, extra: &str| {
            let new = measure(run, generated, extra);
            assert!(new.iter().zip(&other).all(|(new, old)| new.0 == old.0 && new.1 != old.1), "{run}: {generated} {extra}");
        };
        differ("dir_b", a, "pub const N: u8 = 2;", "");
        let literal = "pub const DIR: &str = env!(\"OUT_DIR\");";
        differ("dir_b", measure("dir_a", data, literal), data, literal);
        let code = "pub const PLACE: &str = file!();";
        differ("dir_b", measure("dir_a", code, ""), code, "");
        let module = "pub mod sub;";
        differ("dir_b", measure("dir_a", module, ""), module, "");
        crate::dirs::set_target_anchors_override(None);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A module read late from the folder keeps the path, also where the folder is an anchor itself.
    #[test]
    fn a_late_module_of_a_build_script_keeps_its_out_dir() {
        isolated_test!(a_late_module_of_a_build_script_keeps_its_out_dir);
        use crate::codedb::*;
        crate::dirs::set_target_anchors_override(Some(crate::dirs::Anchors::of(&[("run", "/run")], "")));
        for dir in ["/run/build/gen-1/out", "/run"] {
            let kept = |late: &str| {
                let input = Input { kind: InputKind::LateSource, name: crate::dirs::anchored(late).into_owned() };
                let krate = PreCrate {
                    id: CrateIdentity { logical: d(1), revision: d(2) }, name: "gen".into(), root: "gen/lib.rs".into(), edition: 2021, cfg: BTreeSet::new(),
                    deps: vec![], proc_macro: false, is_bin: false, harness: false, image_deps: vec![], image_dep_names: vec![],
                    script: ScriptDelta { env: vec![("OUT_DIR".into(), Some(dir.into()))], ..Default::default() }, probes: BTreeMap::new(),
                    late: BTreeMap::from([(LateInput { input, in_hole: false, in_items: false }, LateProof { content: Some(d(3)), ledger_hash: 1, include_sites: BTreeSet::new() })]),
                };
                let recipe = AppRecipe { root: 0, crates: vec![krate], order: FrontOrder { set: 1, identity: 1, common: 1 }, provided_host: None, interfaces: Default::default() };
                portable(&recipe).crates[0].script.env[0].1.as_deref() == Some(dir)
            };
            assert!(!kept("/elsewhere/sub.rs"), "{dir}");
            assert!(kept(&format!("{dir}/sub.rs")), "{dir}");
        }
        crate::dirs::set_target_anchors_override(None);
    }

    #[test]
    fn copied_crates_are_measured_again_before_projection() {
        let graph = Graph { global: d(1), crates: FxHashMap::default(), allocator: None, optional: OptionalImports::new() };
        let mut b = CertBuilder::new();
        b.read(ReadKind::OwnLowering, Subject::SelfRef, Id::ZERO, Fact::legacy(8));
        b.read(ReadKind::InlineCopy, Subject::InlineOnly(d(3)), inline_context(), Fact::legacy(9));
        let input = |rev| graph.body(d(2), b.reads(), 0, |sym| Some(if sym == d(2) { graph.scope(d(4), Id::ZERO) } else { rev })).unwrap();
        let scope = input(graph.scope(d(5), d(10)));
        let changed = input(graph.scope(d(6), d(10)));
        assert_ne!(scope, changed);
        assert_ne!(scope, input(graph.scope(d(5), d(11))), "the copied body's own text");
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
    fn resolved_import_policy_distinguishes_families_of_the_declaring_crate_and_its_dependents() {
        isolated_test!(resolved_import_policy_distinguishes_families_of_the_declaring_crate_and_its_dependents);
        use crate::codedb::GraphFacts;
        use crate::program::Program;
        use std::sync::Arc;
        let declared = BTreeSet::from(["optional_external".to_string()]);
        let empty = BTreeSet::new();
        let name = "optional_external";
        assert_eq!(import_policy(&empty, &declared, name, true), Some(ImportPolicy::Optional));
        assert_eq!(import_policy(&declared, &declared, name, true), Some(ImportPolicy::Required));
        assert_eq!(import_policy(&empty, &declared, name, false), None);
        let mut prog = Program::new(&Arc::new(crate::Session::default()));
        for (name, src) in [("base", "pub fn f() {}"), ("mixer", "extern \"C\" { pub fn optional_external(); }"), ("app", "fn main() {}")] {
            let path = format!("{name}/lib.rs");
            prog.sources = Arc::new(prog.sources.overlay(&path, src.as_bytes().into()));
            let deps = prog.crates.last().map(|k| (k.name, prog.crates.len() as u32 - 1)).into_iter().collect();
            prog.load_crate(name, &path, 2021, crate::cfg::CfgSet::host(&prog.session, &[]), deps).unwrap();
        }
        prog.resolve_imports();
        assert!(prog.errors.is_empty(), "{:?}", prog.errors);
        let recipe = AppRecipe::of_program(&prog, &GraphFacts { root: 2, ..Default::default() }).unwrap();
        let seal = super::super::pool_pack::tests::seal(1);
        let families = |exports, optional| {
            let graph = Graph::measure(&prog, &crate::tcx::Tcx::new(), &recipe, &seal, exports, optional).unwrap();
            assert_eq!(graph.holds_optional(1, name), import_policy(exports, optional, name, true) == Some(ImportPolicy::Optional));
            assert!(!graph.holds_optional(0, name));
            [0, 1, 2].map(|k| {
                let inputs = graph.definition(recipe.crates[k].id.logical).unwrap().own(d(2), d(3)).unwrap();
                super::super::pool_cert::fn_code_key(&d(2), &inputs, &d(3), relax_pool_wire::LoweringMode::Normal).unwrap()
            })
        };
        let required = families(&declared, &declared);
        assert_eq!(families(&empty, &empty), required);
        let optional = families(&empty, &declared);
        assert_eq!(std::array::from_fn::<_, 3, _>(|k| optional[k] != required[k]), [false, true, true]);
        // A name on the list that no crate declares changes nothing.
        let more = BTreeSet::from([name.to_string(), "undeclared".to_string()]);
        assert_eq!(families(&empty, &more), optional);
    }
}
