//! Translate structural names using the receiving Program's symbol table,
//! path resolver and source snapshot. No live Program IDs are stored on disk.
#![forbid(unsafe_code)]

use super::{terms::{self, Decoder}, CodeDbObs, CodeDbReader, CodeDbStore, CrateMeta, DefPath, Error, FileInstance, ImplHeader,
    ImplKey, Namespace, Projection, Visibility};
use crate::cache::pool_symbols::DefBytes;
use relax_front::codedb_front::{self as front, FileRevision, FrontCodeDbReader, FrontDefinition,
    FrontModule, ReadError, ScopedFileHandle};
use relax_front::program::{BindVis, DefId, DefKind, Interner, Program, Sym, NO_DEF};
use relax_types::codedb_types::{self as types, CandidateQuery, CandidateUniverse, GenericProvenance, ImplCandidate,
    ImplIndex, TypesCodeDbReader};
use relax_types::instance::Instance;
use relax_types::tcx::{FnSigT, ImplRow, Tcx, TyKey};
use relax_types::types::{variance::GenericIndices, RegionArgsId, TyId, TyList, Types};
use std::sync::{Arc, RwLock, atomic::{AtomicU64, Ordering}};
use relax_base::fxhash::{HashMap, HashSet};

/// Supplied by the owner of the pinned Program. Unresolved paths must fail
/// the whole answer. A returned file handle owns its source revision.
pub trait FrontBindings: Send + Sync {
    fn intern(&self, name: &str) -> Result<Sym, ReadError>;
    fn symbol(&self, name: Sym) -> Result<Arc<str>, ReadError>;
    fn resolve(&self, path: &DefBytes) -> Result<DefId, ReadError>;
    fn module_id(&self, path: &DefBytes) -> Result<u32, ReadError>;
    fn file(&self, revision: FileRevision, file: &FileInstance) -> Result<Arc<dyn ScopedFileHandle>, ReadError>;
    /// Bind a path as crate `krate` of the generation writes it.
    fn resolve_from(&self, _krate: u32, path: &DefPath) -> Result<DefId, ReadError> { self.resolve(path) }
    fn module_from(&self, _krate: u32, path: &DefPath) -> Result<u32, ReadError> { self.module_id(path) }
}

/// Opens one file of the pinned generation. Only its owner has the sources and
/// the macro scope that a parse needs.
pub type FileLoader = Arc<dyn Fn(FileRevision, &FileInstance) -> Result<Arc<dyn ScopedFileHandle>, ReadError> + Send + Sync>;

/// Binds to the definition numbers the generation itself records.
pub struct GenerationBindings {
    reader: Arc<CodeDbReader>,
    symbols: Interner,
    files: FileLoader,
}

impl GenerationBindings {
    pub fn new(reader: Arc<CodeDbReader>, prog: &Program, files: FileLoader) -> Self {
        Self { reader, symbols: prog.syms.clone(), files }
    }
}

impl FrontBindings for GenerationBindings {
    fn intern(&self, name: &str) -> Result<Sym, ReadError> {
        Ok(self.symbols.intern_late(name))
    }

    fn symbol(&self, name: Sym) -> Result<Arc<str>, ReadError> {
        self.symbols.try_str(name).map(Arc::from).ok_or(ReadError::InvalidMetadata)
    }

    fn resolve(&self, path: &DefBytes) -> Result<DefId, ReadError> { self.reader.resolve(path).map(DefId).map_err(front_error) }

    fn module_id(&self, path: &DefBytes) -> Result<u32, ReadError> {
        let id = self.reader.resolve(path).map_err(front_error)?;
        module_number(self.reader.definition(id).map_err(front_error)?.as_ref())
    }

    fn file(&self, revision: FileRevision, file: &FileInstance) -> Result<Arc<dyn ScopedFileHandle>, ReadError> { (self.files)(revision, file) }

    fn resolve_from(&self, krate: u32, path: &DefPath) -> Result<DefId, ReadError> {
        self.reader.resolve_from(krate, path).map(DefId).map_err(front_error)
    }

    fn module_from(&self, krate: u32, path: &DefPath) -> Result<u32, ReadError> {
        let id = self.reader.resolve_from(krate, path).map_err(front_error)?;
        module_number(self.reader.definition(id).map_err(front_error)?.as_ref())
    }
}

fn module_number(row: Option<&super::Definition>) -> Result<u32, ReadError> {
    row.filter(|d| d.kind == DefKind::Mod).map(|d| d.sub).ok_or(ReadError::InvalidMetadata)
}

fn front_error(_: Error) -> ReadError { ReadError::InvalidMetadata }

fn types_error(e: Error) -> types::ReadError {
    match e {
        Error::Stale => types::ReadError::Stale,
        Error::Storage | Error::Indeterminate => types::ReadError::Unavailable,
        _ => types::ReadError::Corrupt,
    }
}

fn from_front(e: ReadError) -> types::ReadError {
    match e {
        ReadError::Cancelled => types::ReadError::Cancelled,
        ReadError::RevisionUnavailable(_) => types::ReadError::Stale,
        ReadError::InvalidMetadata => types::ReadError::Corrupt,
        ReadError::RecursiveLoad(_) | ReadError::Parse { .. } | ReadError::RecollectScope(_) => types::ReadError::Unavailable,
    }
}

pub struct FrontBridge<B> {
    pub reader: Arc<CodeDbReader>,
    pub bindings: B,
}

impl CodeDbReader {
    /// The Tcx advances its own declaration epoch independently of the root.
    pub fn candidate_universe(&self, declarations: u64) -> CandidateUniverse {
        CandidateUniverse { root: self.id().digest.0, declarations }
    }

    fn revision(&self, instance: u32, file: &FileInstance) -> FileRevision {
        FileRevision { root: self.id().digest.0, instance, source_sha256: file.source.0 }
    }
}

impl<B: FrontBindings> FrontCodeDbReader for FrontBridge<B> {
    fn generation(&self) -> [u8; 32] { self.reader.id().digest.0 }

    fn definition(&self, id: DefId) -> Result<Option<FrontDefinition>, ReadError> {
        let Some(krate) = self.reader.root().definitions.owner(id.0) else { return Ok(None) };
        let meta = self.reader.crate_meta(krate).map_err(|_| ReadError::InvalidMetadata)?;
        let row = meta.definitions.get(&id.0).ok_or(ReadError::InvalidMetadata)?;
        let file = meta.files.get(&row.file).ok_or(ReadError::InvalidMetadata)?;
        Ok(Some(FrontDefinition {
            id, kind: row.kind, name: self.bindings.intern(&row.name)?, parent: row.parent.map(DefId),
            file: self.reader.revision(row.file, file), scope: row.scope, krate, sub: row.sub,
            is_pub: !matches!(row.visibility, Visibility::Restricted { .. }),
        }))
    }

    fn symbol(&self, name: Sym) -> Result<Arc<str>, ReadError> { self.bindings.symbol(name) }

    fn module(&self, id: u32) -> Result<Option<Arc<FrontModule>>, ReadError> {
        let Some(krate) = self.reader.root().modules.owner(id) else { return Ok(None) };
        let meta = self.reader.crate_meta(krate).map_err(front_error)?;
        let row = meta.modules.get(&id).ok_or(ReadError::InvalidMetadata)?;
        if meta.unstated.contains(&row.definition) { return Err(ReadError::RecollectScope(DefId(row.definition))); }
        let resolve = |path: &DefPath| self.bindings.resolve_from(krate, path);
        let visibility = |v: &Visibility| -> Result<BindVis, ReadError> {
            match v {
                Visibility::Public => Ok(None),
                Visibility::Restricted { module } | Visibility::Scoped { module } => self.bindings.module_from(krate, module).map(Some),
            }
        };
        let bindings = row.bindings.iter().map(|b| Ok(front::Binding {
            namespace: match b.namespace {
                Namespace::Type => front::Namespace::Type,
                Namespace::Value => front::Namespace::Value,
                Namespace::Macro => front::Namespace::Macro,
            },
            name: self.bindings.intern(&b.name)?, target: resolve(&b.target)?,
            visibility: visibility(&b.visibility)?, import_flags: b.import_flags,
        })).collect::<Result<_, ReadError>>()?;
        let globs = row.globs.iter().map(|(path, v)| Ok((resolve(path)?, visibility(v)?)))
            .collect::<Result<_, ReadError>>()?;
        let anon_traits = row.anon_traits.iter().map(|(path, flag)| Ok((resolve(path)?, *flag)))
            .collect::<Result<_, ReadError>>()?;
        Ok(Some(Arc::new(FrontModule {
            def: DefId(row.definition), normal: row.normal, lexical_parent: row.lexical_parent,
            parent_mod: row.parent_mod, bindings, globs, anon_traits,
        })))
    }

    fn crate_attributes(&self, krate: u32) -> Result<front::CrateAttributes, ReadError> {
        let c = self.reader.crate_meta(krate).map_err(|_| ReadError::InvalidMetadata)?;
        let recursion_limit = usize::try_from(c.recursion_limit).map_err(|_| ReadError::InvalidMetadata)?;
        Ok(front::CrateAttributes { name: c.crate_name.as_str().into(), recursion_limit })
    }

    fn crate_sees(&self, view: u32, krate: u32) -> Result<bool, ReadError> {
        self.reader.sees(view, krate).ok_or(ReadError::InvalidMetadata)
    }

    fn variant(&self, owner: DefId, name: Sym, namespace: front::Namespace) -> Result<Option<DefId>, ReadError> {
        let krate = self.reader.root().definitions.owner(owner.0).ok_or(ReadError::InvalidMetadata)?;
        let meta = self.reader.crate_meta(krate).map_err(front_error)?;
        let variants = meta.variants.get(&owner.0).ok_or(ReadError::RecollectScope(owner))?;
        if namespace == front::Namespace::Macro { return Ok(None); }
        let name = self.bindings.symbol(name)?;
        for &(id, named_fields) in variants {
            if meta.definitions.get(&id).ok_or(ReadError::InvalidMetadata)?.name != *name { continue; }
            return Ok((namespace == front::Namespace::Type || !named_fields).then_some(DefId(id)));
        }
        Ok(None)
    }

    fn file(&self, instance: u32) -> Result<Arc<dyn ScopedFileHandle>, ReadError> {
        let file = self.reader.file(instance).map_err(|_| ReadError::InvalidMetadata)?.ok_or(ReadError::InvalidMetadata)?;
        let revision = self.reader.revision(instance, &file);
        let handle = self.bindings.file(revision, &file)?;
        if handle.revision() != revision { return Err(ReadError::RevisionUnavailable(revision)); }
        Ok(handle)
    }
}

/// Declarations collected locally, retired or replaced by live edits. Untouched
/// candidates keep their order and visibility in the pinned impl index.
#[derive(Default)]
struct ImplEdits {
    retired: HashSet<DefId>,
    changed: HashMap<ImplIndex, Vec<ImplCandidate>>,
    local: HashSet<DefId>,
}

/// Type answers over the same reader and bindings. Terms are interned in the
/// asking Tcx, so one bridge serves one Program and its Tcx.
pub struct TypesBridge<B> {
    front: Arc<FrontBridge<B>>,
    declarations: AtomicU64,
    projection: Option<Arc<Projection>>,
    edits: RwLock<ImplEdits>,
}

impl<B: FrontBindings> TypesBridge<B> {
    pub fn new(front: Arc<FrontBridge<B>>, declarations: u64) -> Self {
        Self { front, declarations: AtomicU64::new(declarations), projection: None, edits: RwLock::default() }
    }

    /// A header, item, order or visibility of this Program changed.
    pub fn advance(&self) { self.declarations.fetch_add(1, Ordering::AcqRel); }

    pub(super) fn projection(&self) -> Option<&Projection> { self.projection.as_deref() }

    pub(super) fn extend_epoch(&self, previous: &Self, prog: &Program, tcx: &Tcx) {
        self.declarations.store(previous.declarations.load(Ordering::Acquire), Ordering::Release);
        self.refresh(prog, tcx);
    }

    /// Called under front_write after collecting added items or reverting a
    /// failed transaction. Build from the live tables, never from a cached
    /// candidate of the previous declaration epoch.
    pub(crate) fn refresh(&self, prog: &Program, tcx: &Tcx) {
        use relax_types::next_solver::ClausePolarity;
        let Some(projection) = &self.projection else { return };
        let mut edits = ImplEdits { retired: tcx.refused_impls.clone(), ..Default::default() };
        // Deferred loads can add local declarations before the first edit.
        if prog.has_edit_versions() || projection.has_unprojected(prog) {
            for (def, row) in tcx.impls.iter() {
                if edits.retired.contains(&def) { continue; }
                let d = prog.def(def);
                // A new module's file is its first version. Its impls still
                // belong to the edit and have no row in the pinned generation.
                if !prog.is_edit_version(d.file) && projection.generation_id(def).is_some() { continue; }
                let ast = &prog.files[d.file as usize].ast;
                let Some(imp) = ast.as_impl(&ast.item(d.item).kind) else { continue };
                let index = row.trait_def().map_or_else(|| ImplIndex::Inherent(relax_types::tcx::ty_key(&tcx.tys, row.self_ty)), ImplIndex::Trait);
                edits.changed.entry(index).or_default().push(ImplCandidate {
                    def, row, krate: d.krate,
                    polarity: if imp.negative { ClausePolarity::Negative } else { ClausePolarity::Positive },
                    generics: tcx.generic_indices_of(prog, def).clone(), predicates: tcx.clauses_of(prog, def).into(),
                    items: prog.impls[d.sub as usize].items.as_slice().into(),
                });
            }
            for i in 0..prog.defs.len() {
                let id = DefId(i as u32);
                if projection.generation_id(id).is_none() && prog.is_live_def(id) { edits.local.insert(id); }
            }
        }
        let mut state = self.edits.write().unwrap_or_else(|e| e.into_inner());
        *state = edits;
        self.advance();
    }

    fn generation_id(&self, id: DefId) -> Option<DefId> {
        self.projection.as_ref().map_or(Some(id), |p| p.generation_id(id))
    }

    fn owner(&self, id: DefId) -> Result<Option<(u32, u32, Arc<CrateMeta>)>, types::ReadError> {
        let Some(DefId(id)) = self.generation_id(id) else {
            // Opening a lazy owner can introduce body locals the writer never saw.
            if id.is_body_local() && self.generation_id(id.body_owner()).is_some() { return Ok(None); }
            // Only a known live declaration may fall through to local type_of.
            if self.edits.read().unwrap_or_else(|e| e.into_inner()).local.contains(&id.skeleton()) { return Ok(None); }
            return Err(types::ReadError::Unavailable);
        };
        let Some(krate) = self.front.reader.root().definitions.owner(id) else { return Ok(None) };
        Ok(Some((id, krate, self.front.reader.crate_meta(krate).map_err(types_error)?)))
    }

    fn decode<T>(&self, tys: &Types, krate: u32, f: impl FnOnce(&Decoder<'_>) -> Result<T, Error>) -> Result<T, types::ReadError> {
        let failed = std::cell::Cell::new(None);
        let resolve = |path: &DefPath| self.front.bindings.resolve_from(krate, path)
            .and_then(|id| self.projection.as_ref().map_or(Ok(id), |p| p.local(id).ok_or(ReadError::RecollectScope(id))))
            .map_err(|e| { failed.set(Some(from_front(e))); Error::Corrupt("unbound definition") });
        f(&Decoder { tys, resolve: &resolve }).map_err(|e| failed.take().unwrap_or_else(|| types_error(e)))
    }

    fn candidate(&self, tys: &Types, krate: u32, h: &ImplHeader) -> Result<ImplCandidate, types::ReadError> {
        let local = self.projection.as_ref().map_or(Some(krate), |p| p.local_crate(krate)).ok_or(types::ReadError::Unavailable)?;
        self.decode(tys, krate, |d| {
            let (trait_def, (trait_regions, trait_args)) = match &h.trait_ref {
                Some(tr) => ((d.resolve)(&tr.definition)?, d.split_args(&tr.arguments)?),
                None => (NO_DEF, (RegionArgsId::EMPTY, TyList::EMPTY)),
            };
            Ok(ImplCandidate {
                def: (d.resolve)(&h.definition)?, krate: local,
                row: ImplRow { self_ty: d.ty(&h.self_ty)?, trait_def, trait_args, trait_regions },
                polarity: d.polarity(&h.polarity), generics: terms::generic_indices(&h.parameters),
                predicates: h.predicates.iter().map(|p| d.predicate(p)).collect::<Result<_, _>>()?,
                items: h.items.iter().map(|i| (d.resolve)(&i.definition)).collect::<Result<_, _>>()?,
            })
        })
    }
}

impl<B: FrontBindings> TypesCodeDbReader for TypesBridge<B> {
    type Definition = FrontDefinition;

    fn universe(&self) -> CandidateUniverse { self.front.reader.candidate_universe(self.declarations.load(Ordering::Acquire)) }

    fn trait_header(&self, id: DefId) -> Result<(bool, GenericIndices), types::ReadError> {
        let (id, _, meta) = self.owner(id)?.ok_or(types::ReadError::Unavailable)?;
        let header = meta.headers.get(&id).filter(|_| !meta.unstated.contains(&id)).ok_or(types::ReadError::Unavailable)?;
        Ok((header.auto, terms::generic_indices(&header.parameters)))
    }

    fn definition(&self, id: DefId) -> Result<Option<FrontDefinition>, types::ReadError> {
        match &self.projection {
            Some(p) => p.definition(id),
            None => self.front.definition(id),
        }.map_err(from_front)
    }

    fn type_of(&self, tys: &Types, id: DefId) -> Result<Option<TyId>, types::ReadError> {
        let Some((id, krate, meta)) = self.owner(id)? else { return Ok(None) };
        if meta.unstated.contains(&id) {
            // In a projection the declaration was recollected. Returning no
            // cached type lets Tcx compute it from the resident declaration.
            return if self.projection.is_some() { Ok(None) } else { Err(types::ReadError::Unavailable) };
        }
        let row = meta.definitions.get(&id).ok_or(types::ReadError::Corrupt)?;
        let Some(t) = &row.ty else { return Ok(None) };
        match self.decode(tys, krate, |d| d.ty(t)) {
            // A referenced file may still be skipped. Local lowering records
            // the missing name so demand can load it and retry.
            Err(types::ReadError::Unavailable) if self.projection.is_some() => Ok(None),
            result => result.map(Some),
        }
    }

    fn fn_sig(&self, tys: &Types, id: DefId) -> Result<Option<Arc<FnSigT>>, types::ReadError> {
        let Some((id, krate, meta)) = self.owner(id)? else { return Ok(None) };
        if meta.unstated.contains(&id) { return Err(types::ReadError::Unavailable); }
        let row = meta.definitions.get(&id).ok_or(types::ReadError::Corrupt)?;
        row.signature.as_ref().map(|s| self.decode(tys, krate, |d| d.signature(s)).map(Arc::new)).transpose()
    }

    // A generation written before code generation has no instances to answer for.
    fn generic_provenance(&self, _: &Types, _: &Instance) -> Result<Option<Arc<GenericProvenance>>, types::ReadError> { Err(types::ReadError::Unavailable) }
    fn dependent_instances(&self, _: &Types, _: DefId) -> Result<Arc<[Instance]>, types::ReadError> { Err(types::ReadError::Unavailable) }

    fn candidates(&self, tys: &Types, query: CandidateQuery) -> Result<Arc<[ImplCandidate]>, types::ReadError> {
        let reader = &self.front.reader;
        let unknown = std::cell::Cell::new(false);
        let path = |d: DefId| {
            let missing = || { unknown.set(true); Error::Corrupt("unknown definition") };
            reader.path_of(self.generation_id(d).ok_or_else(missing)?.0)?.ok_or_else(missing)
        };
        let view = query.view.map(|v| self.projection.as_ref().map_or(Some(v), |p| p.generation_crate(v))
            .ok_or(types::ReadError::Unavailable)).transpose()?;
        if view.is_some_and(|v| reader.sees(v, 0).is_none()) { return Err(types::ReadError::Unavailable); }
        let (local_subject, mut added) = {
            let e = self.edits.read().unwrap_or_else(|e| e.into_inner());
            let local = matches!(query.index,
                ImplIndex::Trait(d) | ImplIndex::Inherent(TyKey::Adt(d) | TyKey::Dyn(d)) if e.local.contains(&d));
            let mut rows = e.changed.get(&query.index).cloned().unwrap_or_default();
            if let Some(v) = view {
                rows.retain(|h| self.projection.as_ref().and_then(|p| p.generation_crate(h.krate))
                    .is_some_and(|k| reader.sees(v, k) == Some(true)));
            }
            (local, rows)
        };
        if local_subject { return Ok(added.into()); }
        let key = match query.index {
            ImplIndex::Trait(td) => path(td).map(|definition| ImplKey::Trait { definition }),
            ImplIndex::Inherent(k) => terms::receiver(k, &path).map(|head| ImplKey::Inherent { head }),
        }.map_err(|e| if unknown.get() { types::ReadError::Unavailable } else { types_error(e) })?;
        let rows = reader.visible_candidates(&key, |k| match view {
            Some(v) => reader.sees(v, k) == Some(true),
            None => self.projection.as_ref().is_none_or(|p| p.visible(k)),
        }).map_err(types_error)?;
        let mut rows = rows.iter().map(|(krate, h)| self.candidate(tys, *krate, h)).collect::<Result<Vec<_>, _>>()?;
        if self.projection.is_some() {
            let edits = self.edits.read().unwrap_or_else(|e| e.into_inner());
            rows.retain(|h| !edits.retired.contains(&h.def));
            for h in &mut rows {
                if let Some(i) = added.iter().position(|a| a.def == h.def) { *h = added.remove(i); }
            }
            rows.extend(added);
        }
        Ok(rows.into())
    }
}

impl TypesBridge<GenerationBindings> {
    pub(super) fn projected(reader: Arc<CodeDbReader>, prog: &Program, projection: Arc<Projection>) -> Self {
        let bindings = GenerationBindings::new(reader.clone(), prog, Arc::new(|r, _| Err(ReadError::RevisionUnavailable(r))));
        Self { front: Arc::new(FrontBridge { reader, bindings }), declarations: AtomicU64::new(0), projection: Some(projection), edits: RwLock::default() }
    }
}

/// Both readers of one generation. Attaching them together keeps the Program
/// and its Tcx on the same root.
pub struct CodeDbBridges {
    pub front: Arc<FrontBridge<GenerationBindings>>,
    pub types: Arc<TypesBridge<GenerationBindings>>,
}

impl CodeDbReader {
    pub fn bridges(self: &Arc<Self>, prog: &Program, files: FileLoader) -> CodeDbBridges {
        let bindings = GenerationBindings::new(self.clone(), prog, files);
        let front = Arc::new(FrontBridge { reader: self.clone(), bindings });
        CodeDbBridges { types: Arc::new(TypesBridge::new(front.clone(), 0)), front }
    }
}

impl CodeDbBridges {
    /// Open the selected generation for the sealed build `store` names. This
    /// reads the root alone.
    pub fn open<S: CodeDbStore + 'static>(store: Arc<S>, prog: &Program, files: FileLoader, obs: Arc<CodeDbObs>) -> Result<Self, Error> {
        let (seal, fence) = store.identity();
        Ok(Arc::new(CodeDbReader::open_generation(store, &seal, fence, obs)?).bridges(prog, files))
    }

    pub fn reader(&self) -> &Arc<CodeDbReader> { &self.front.reader }

    pub fn attach(&self, prog: &mut Program, tcx: &mut Tcx) {
        assert!(self.front.bindings.symbols.shares_symbols_with(&prog.syms), "CodeDB opened for a different Program");
        prog.attach_codedb(self.front.clone());
        tcx.attach_codedb(self.types.clone());
    }
}
