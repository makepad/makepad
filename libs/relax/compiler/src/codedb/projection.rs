//! A private collection has dense local numbers. Only complete structural
//! paths bind these numbers to a generation. In particular a missing binding
//! must never resolve to the unrelated row with the same integer.
#![forbid(unsafe_code)]

use super::{writer::paths_of, CodeDbReader, TypesBridge, Visibility};
use crate::cache::pool_identity::CrateLogicalId;
use relax_base::{dirs::Anchors, fxhash::{HashMap, HashSet}, zone_alloc};
use relax_front::codedb_front::{CrateAttributes, FileRevision, FrontCodeDbReader, FrontDefinition,
    FrontModule, ReadError, ScopedFileHandle};
use relax_front::program::{DefId, DefKind, Interner, Program, Sym, BODY_DEF_MAX_ORD, BODY_DEF_MAX_OWNER, NO_DEF};
use relax_types::tcx::Tcx;
use std::sync::Arc;

#[derive(Clone, Copy)]
struct Location {
    generation: DefId,
    // Indices into the local file, module and kind-specific tables.
    file: u32,
    scope: u32,
    sub: u32,
}

pub struct Projection {
    reader: Arc<CodeDbReader>,
    symbols: Interner,
    crates: Box<[u32]>,
    local_crates: HashMap<u32, u32>,
    locations: Vec<Option<Location>>,
    locals: HashMap<DefId, DefId>,
}

impl Projection {
    /// `crates` and `files` give the generation ordinals of the privately
    /// collected crates and verified file instances, in local order.
    pub fn new(reader: Arc<CodeDbReader>, prog: &Program, crates: &[u32], files: &[u32]) -> Result<Self, String> {
        Self::collect(reader, prog, crates, files, None)
    }

    /// Keep existing bindings and leave gaps for live edits and deferred
    /// modules collected locally between two extensions.
    pub(super) fn extend(&self, prog: &Program, crates: &[u32], files: &[u32], first: usize) -> Result<Self, String> {
        if !crates.starts_with(&self.crates) || first < self.locations.len() || first > prog.defs.len() {
            return Err("CodeDB projection prefix changed".into());
        }
        Self::collect(self.reader.clone(), prog, crates, files, Some((self, first)))
    }

    fn collect(reader: Arc<CodeDbReader>, prog: &Program, crates: &[u32], files: &[u32],
        previous: Option<(&Self, usize)>) -> Result<Self, String> {
        let _scratch = zone_alloc::burst_job("CodeDB paths", prog.session.runtime.burst_arena);
        let root = reader.root();
        let base = prog.files.len().checked_sub(files.len()).ok_or("CodeDB projection file count")?;
        if crates.is_empty() || crates.len() != prog.crates.len() || previous.is_none() && base != 0 {
            return Err("invalid CodeDB projection dimensions".into());
        }
        let anchors = Anchors::current(&crate::std_dir());
        let same_path = |local: &str, path: &str| anchors.unanchored(path)
            .is_some_and(|p| crate::vfs::normalize_path(&p) == crate::vfs::normalize_path(local));
        let mut logical = Vec::with_capacity(crates.len());
        let mut metas = Vec::with_capacity(crates.len());
        let mut local_crates = zone_alloc::compiler_with(|| HashMap::with_capacity_and_hasher(crates.len(), Default::default()));
        for (k, &original) in crates.iter().enumerate() {
            let c = &prog.crates[k];
            let saved = root.recipe.crates.get(original as usize).ok_or("missing CodeDB crate")?;
            if local_crates.insert(original, k as u32).is_some() || prog.syms.str(c.name) != saved.name
                || c.edition != saved.edition || !same_path(c.root_path(), &saved.root) {
                return Err("CodeDB crate identity mismatch".into());
            }
            logical.push(CrateLogicalId(saved.id.logical));
            metas.push(reader.crate_meta(original).map_err(|e| format!("CodeDB crate: {e:?}"))?);
        }
        let mut seen = HashSet::default();
        for (offset, &original) in files.iter().enumerate() {
            let f = base + offset;
            let k = prog.file_crate[f] as usize;
            let file = metas[k].files.get(&original).ok_or("missing CodeDB file")?;
            if !seen.insert(original) || root.files.owner(original) != Some(crates[k]) || !same_path(&prog.file_paths[f], &file.path) {
                return Err("CodeDB file identity mismatch".into());
            }
        }

        // Each earlier file was projected as a whole. Its definitions
        // already have generation identities, even when a new module
        // contributes children to a parent declared in that file.
        let first = previous.map_or(0, |(_, n)| n);
        let defs = (first..prog.defs.len()).map(|i| DefId(i as u32)).collect();
        let paths = paths_of(prog, &logical, &anchors, defs).map_err(|e| format!("CodeDB paths: {e:?}"))?;
        // Readers may still hold the previous projection. Clone its bucket
        // layout while the appended definitions fit, rehashing only on growth.
        let mut locals = zone_alloc::compiler_with(|| {
            let old = previous.map(|(p, _)| &p.locals);
            let count = prog.defs.len() - first + old.map_or(0, HashMap::len);
            if let Some(map) = old.filter(|map| map.capacity() >= count) { return map.clone(); }
            let mut map = HashMap::with_capacity_and_hasher(count, Default::default());
            if let Some(old) = old { map.extend(old); }
            map
        });
        let mut locations = zone_alloc::compiler_with(|| Vec::with_capacity(prog.defs.len()));
        if let Some((old, first)) = previous {
            locations.extend_from_slice(&old.locations);
            locations.resize(first, None);
        }
        for (i, def) in prog.defs.iter().enumerate().skip(locations.len()) {
            let id = DefId(i as u32);
            let generation = if matches!(def.kind, DefKind::Prim(_)) {
                // Program::new installs the same primitive prefix in every collection.
                if root.definitions.owner(id.0).is_some() { return Err("CodeDB primitive collision".into()); }
                id
            } else {
                let k = crates[def.krate as usize];
                let path = &paths[&id];
                let d = reader.resolve_from(k, path).map_err(|e| format!("CodeDB {}: {e:?}", prog.def_path(id)))?;
                let meta = &metas[def.krate as usize];
                let row = meta.definitions.get(&d).ok_or("unbound CodeDB definition")?;
                let is_pub = !matches!(row.visibility, Visibility::Restricted { .. });
                let file = (def.file as usize).checked_sub(base).and_then(|i| files.get(i)).ok_or("unprojected file")?;
                if root.definitions.owner(d) != Some(k) || &row.path != path || row.kind != def.kind
                    || row.file != *file || DefId(d).is_body_local()
                    || def.is_pub != is_pub
                    || row.parent.is_none() != (def.parent == NO_DEF)
                    || row.parent.is_some_and(|p| {
                        if (def.parent.0 as usize) < first {
                            locals.get(&DefId(p)) != Some(&def.parent)
                        } else {
                            !meta.definitions.get(&p).is_some_and(|d| Some(&d.path) == paths.get(&def.parent))
                        }
                    }) {
                    return Err(format!("CodeDB identity mismatch for {}", prog.def_path(id)));
                }
                DefId(d)
            };
            if locals.insert(generation, id).is_some() { return Err("ambiguous CodeDB definition".into()); }
            locations.push(Some(Location { generation, file: def.file, scope: def.scope, sub: def.sub }));
        }
        let crates = zone_alloc::compiler_with(|| crates.into());
        Ok(Self { reader, symbols: prog.syms.clone(), crates, local_crates, locations, locals })
    }

    pub(super) fn has_unprojected(&self, prog: &Program) -> bool {
        // Each populated location has exactly one reverse binding.
        prog.defs.len() > self.locations.len() || self.locals.len() < self.locations.len()
    }

    pub fn local(&self, generation: DefId) -> Option<DefId> {
        let owner = *self.locals.get(&generation.skeleton())?;
        if !generation.is_body_local() { return Some(owner); }
        let local = body_id(owner, generation.body_ord())?;
        (self.generation_id(local)? == generation).then_some(local)
    }

    pub(super) fn generation_id(&self, local: DefId) -> Option<DefId> {
        let owner = self.locations.get(local.skeleton().0 as usize)?.as_ref()?.generation;
        if !local.is_body_local() { return Some(owner); }
        // A body may be opened after attachment. Keep its lexical ordinal only
        // when the pinned generation explicitly recorded the same owner.
        let id = body_id(owner, local.body_ord())?;
        let place = self.reader.definition(id.0).ok()??.body?;
        (place.skeleton == owner.0 && place.ordinal as usize == local.body_ord()).then_some(id)
    }

    pub(super) fn generation_crate(&self, local: u32) -> Option<u32> { self.crates.get(local as usize).copied() }
    pub(super) fn local_crate(&self, generation: u32) -> Option<u32> { self.local_crates.get(&generation).copied() }

    /// For an unqualified solver query use the union of the selected views.
    /// An absent impl in a visible crate must fail binding, never be filtered out.
    pub(super) fn visible(&self, generation: u32) -> bool {
        self.crates.iter().any(|&v| self.reader.sees(v, generation) == Some(true))
    }

    pub fn attach(self, prog: &mut Program, tcx: &mut Tcx) {
        self.install(prog, tcx);
    }

    pub(super) fn install(self, prog: &mut Program, tcx: &mut Tcx) -> Arc<TypesBridge<super::GenerationBindings>> {
        assert!(self.symbols.shares_symbols_with(&prog.syms), "CodeDB projection belongs to another Program");
        let front = Arc::new(self);
        let types = Arc::new(TypesBridge::projected(front.reader.clone(), prog, front.clone()));
        tcx.attach_codedb(types.clone());
        prog.attach_codedb(front);
        types
    }
}

fn body_id(owner: DefId, ordinal: usize) -> Option<DefId> {
    (owner.0 <= BODY_DEF_MAX_OWNER && ordinal as u32 <= BODY_DEF_MAX_ORD)
        .then(|| DefId::body_local(owner, ordinal as u16))
}

impl FrontCodeDbReader for Projection {
    fn generation(&self) -> [u8; 32] { self.reader.id().digest.0 }

    fn definition(&self, id: DefId) -> Result<Option<FrontDefinition>, ReadError> {
        let Some(Some(loc)) = self.locations.get(id.0 as usize) else { return Ok(None) };
        let Some(k) = self.reader.root().definitions.owner(loc.generation.0) else { return Ok(None) };
        let meta = self.reader.crate_meta(k).map_err(|_| ReadError::InvalidMetadata)?;
        let row = meta.definitions.get(&loc.generation.0).ok_or(ReadError::InvalidMetadata)?;
        let source = meta.files.get(&row.file).ok_or(ReadError::InvalidMetadata)?.source;
        Ok(Some(FrontDefinition {
            id, kind: row.kind, name: self.symbols.intern_late(&row.name),
            parent: row.parent.map(|p| self.local(DefId(p)).ok_or(ReadError::InvalidMetadata)).transpose()?,
            file: FileRevision { root: self.generation(), instance: loc.file, source_sha256: source.0 },
            scope: loc.scope, krate: self.local_crate(k).ok_or(ReadError::InvalidMetadata)?, sub: loc.sub,
            is_pub: !matches!(row.visibility, Visibility::Restricted { .. }),
        }))
    }

    fn symbol(&self, name: Sym) -> Result<Arc<str>, ReadError> {
        self.symbols.try_str(name).map(Arc::from).ok_or(ReadError::InvalidMetadata)
    }

    fn crate_attributes(&self, krate: u32) -> Result<CrateAttributes, ReadError> {
        let k = self.generation_crate(krate).ok_or(ReadError::InvalidMetadata)?;
        let meta = self.reader.crate_meta(k).map_err(|_| ReadError::InvalidMetadata)?;
        let recursion_limit = usize::try_from(meta.recursion_limit).map_err(|_| ReadError::InvalidMetadata)?;
        Ok(CrateAttributes { name: meta.crate_name.as_str().into(), recursion_limit })
    }

    fn crate_sees(&self, view: u32, krate: u32) -> Result<bool, ReadError> {
        self.projected_crate_sees(view, krate).ok_or(ReadError::InvalidMetadata)
    }

    fn projected_crate_sees(&self, view: u32, krate: u32) -> Option<bool> {
        self.reader.sees(self.generation_crate(view)?, self.generation_crate(krate)?)
    }

    fn root_sees(&self, root: u32, krate: u32) -> Result<bool, ReadError> {
        let k = self.generation_crate(krate).ok_or(ReadError::InvalidMetadata)?;
        self.reader.sees(root, k).ok_or(ReadError::InvalidMetadata)
    }

    // Local modules and syntax live in the private Program. A miss here is
    // outside that collection, so its number cannot index the source reader.
    fn module(&self, _: u32) -> Result<Option<Arc<FrontModule>>, ReadError> { Ok(None) }
    fn file(&self, _: u32) -> Result<Arc<dyn ScopedFileHandle>, ReadError> { Err(ReadError::InvalidMetadata) }
}
