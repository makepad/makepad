//! Owned declaration queries. The eager `Def` contains an AST item index, so a
//! metadata-only definition must never be installed as a synthetic `Def`.
#![forbid(unsafe_code)]

use super::{BindVis, DefId, DefKind, GlobQuery, Program, Sym, LATE_SYM, NO_DEF};
use crate::codedb_front::{Binding, CrateAttributes, FileRevision, FrontCodeDbReader, FrontDefinition,
    FrontModule, LoadScope, Namespace, ReadError, ScopedFileHandle};
use crate::parser::ParsedFile;
use std::sync::Arc;

impl Program {
    /// The reader shares the eager prefix's numbering, including primitive names.
    pub fn attach_codedb(&mut self, reader: Arc<dyn FrontCodeDbReader>) {
        self.codedb = Some(reader);
    }

    pub fn codedb_generation(&self) -> Option<[u8; 32]> {
        self.codedb.as_ref().map(|r| r.generation())
    }

    /// The all-zero root denotes a standalone eager collection.
    fn local_revision(&self, instance: u32, file: &ParsedFile) -> FileRevision {
        FileRevision { root: self.codedb_generation().unwrap_or_default(), instance,
            source_sha256: file.src.authored_sha256(file.src_len, crate::sha256::sha256) }
    }

    pub fn definition(&self, id: DefId) -> Result<Option<FrontDefinition>, ReadError> {
        if id == NO_DEF { return Ok(None); }
        if !self.has_def(id) {
            if let Some(reader) = &self.codedb {
                let Some(row) = reader.definition(id)? else { return Ok(None) };
                if row.id != id || row.file.root != reader.generation()
                    || id.is_body_local() && !row.parent.is_some_and(|p| p.skeleton() == id.body_owner() && (!p.is_body_local() || p.body_ord() < id.body_ord())) {
                    return Err(ReadError::InvalidMetadata);
                }
                return Ok(Some(row));
            }
            // (also an owner an edit moved on: the id names its replaced body's definition)
            if !id.is_body_local() || self.defs.get(id.body_owner().0 as usize).is_none_or(|o| self.lazy_body_item(id.body_owner(), self.first_version(o.file)).is_none()) { return Ok(None); }
            crate::def_collector::ensure_body_defs(self, id.body_owner())
                .map_err(|_| ReadError::RecollectScope(id.body_owner()))?;
            if !self.has_def(id) { return Ok(None); }
        }
        let d = self.def(id);
        let file = if matches!(d.kind, DefKind::Prim(_)) {
            FileRevision { root: self.codedb_generation().unwrap_or_default(), instance: u32::MAX, source_sha256: [0; 32] }
        } else {
            self.local_revision(d.file, self.files.get(d.file as usize).ok_or(ReadError::InvalidMetadata)?)
        };
        Ok(Some(FrontDefinition { id, kind: d.kind, name: d.name, parent: (d.parent != NO_DEF).then_some(d.parent),
            file, scope: d.scope, krate: d.krate, sub: d.sub, is_pub: d.is_pub }))
    }

    pub fn symbol(&self, name: Sym) -> Result<Arc<str>, ReadError> {
        if (name as usize) < self.syms.len() || name >= LATE_SYM && ((name - LATE_SYM) as usize) < self.syms.late_len() {
            return Ok(self.syms.str(name).into());
        }
        self.codedb.as_ref().ok_or(ReadError::InvalidMetadata)?.symbol(name)
    }

    pub fn crate_attributes(&self, krate: u32) -> Result<CrateAttributes, ReadError> {
        if let Some(info) = self.crates.get(krate as usize) {
            return Ok(CrateAttributes { name: info.crate_name(self).into_owned().into(), recursion_limit: info.recursion_limit });
        }
        self.codedb.as_ref().ok_or(ReadError::InvalidMetadata)?.crate_attributes(krate)
    }

    pub fn try_crate_sees(&self, view: u32, krate: u32) -> Result<bool, ReadError> {
        if view != krate && self.crates.get(view as usize).is_none() {
            if let Some(reader) = &self.codedb { return reader.crate_sees(view, krate); }
        }
        Ok(self.local_crate_sees(view, krate))
    }

    pub fn module(&self, id: u32) -> Result<Option<Arc<FrontModule>>, ReadError> {
        let Some(m) = self.mods.get(id as usize) else {
            return match &self.codedb { Some(reader) => reader.module(id), None => Ok(None) };
        };
        let mut bindings = Vec::new();
        for (namespace, table) in [(Namespace::Type, &m.types), (Namespace::Value, &m.values), (Namespace::Macro, m.macros())] {
            let is_type = namespace == Namespace::Type;
            for (&name, &target) in table {
                let (visibility, import_flags) = if namespace == Namespace::Macro {
                    ((!self.def(target).is_pub).then_some(m.normal), 0)
                } else {
                    (self.binding_vis(id, name, is_type, target), m.import_pub_get(&(name, is_type)).unwrap_or_default())
                };
                bindings.push(Binding { namespace, name, target, visibility, import_flags });
            }
        }
        Ok(Some(Arc::new(FrontModule { def: m.def, normal: m.normal, lexical_parent: m.lexical_parent,
            parent_mod: m.parent_mod, bindings: bindings.into(), globs: m.globs().into(), anon_traits: m.anon_traits().into() })))
    }

    pub fn binding_visible(&self, visibility: BindVis, mut to: u32) -> Result<bool, ReadError> {
        let Some(restriction) = visibility else { return Ok(true) };
        if (to as usize) < self.mods.len() { return Ok(self.in_module(to, restriction)); }
        let mut seen = crate::fxhash::HashSet::default();
        while to != restriction {
            if !seen.insert(to) { return Err(ReadError::InvalidMetadata); }
            let m = self.module(to)?.ok_or(ReadError::InvalidMetadata)?;
            let Some(parent) = m.lexical_parent.or(m.parent_mod) else { return Ok(false) };
            to = parent;
        }
        Ok(true)
    }

    /// Resolve a name in a completed scope. A visibility restriction belongs to
    /// the binding, so a private import cannot escape through a public glob.
    pub fn lookup_binding(&self, module: u32, name: Sym, ns: Namespace) -> Result<Option<(DefId, BindVis)>, ReadError> {
        if self.mods.get(module as usize).is_none() && self.codedb.is_none() { return Ok(None); }
        if self.codedb.is_none() && ns != Namespace::Macro {
            return Ok(self.lookup_in_module_vis(module, name, ns == Namespace::Type, &mut GlobQuery::default()));
        }
        GlobQuery::default().resolve(|q| {
            let r = self.metadata_binding(module, name, ns, q);
            if r.is_err() { q.hits.clear(); }
            r
        })
    }

    fn metadata_binding(&self, id: u32, name: Sym, ns: Namespace, q: &mut GlobQuery) -> Result<Option<(DefId, BindVis)>, ReadError> {
        if let Some(&(answer, _)) = q.memo.get(&id) { return Ok(answer); }
        if q.open.contains(&id) {
            let previous = q.prev.get(&id).and_then(|r| r.0);
            q.hits.push((id, previous));
            return Ok(previous);
        }
        let m = self.module(id)?.ok_or(ReadError::InvalidMetadata)?;
        if let Some(b) = m.bindings.iter().find(|b| b.name == name && b.namespace == ns) {
            return Ok(Some((b.target, b.visibility)));
        }
        q.open.push(id);
        let mut best = None;
        for &(owner, limit) in &m.globs {
            let d = self.definition(owner)?.ok_or(ReadError::InvalidMetadata)?;
            let answer = match d.kind {
                DefKind::Mod => self.metadata_binding(d.sub, name, ns, q)?,
                DefKind::Enum if ns != Namespace::Macro => {
                    let variant = if self.has_def(owner) {
                        self.lookup_in_container(owner, name, ns == Namespace::Type)
                    } else {
                        self.codedb.as_ref().ok_or(ReadError::InvalidMetadata)?.variant(owner, name, ns)?
                    };
                    variant.map(|v| (v, None))
                }
                _ => continue,
            };
            let Some((def, vis)) = answer else { continue };
            if !self.binding_visible(vis, id)? { continue; }
            let restricted = match limit {
                Some(x) if self.binding_visible(vis, x)? => limit,
                _ => vis,
            };
            let replace = match best {
                None => true,
                Some((old, Some(scope))) => old == def && self.binding_visible(restricted, scope)?,
                Some((_, None)) => false,
            };
            if replace { best = Some((def, restricted)); }
            if matches!(best, Some((_, None))) { break; }
        }
        q.open.pop();
        q.memo.insert(id, (best, false));
        Ok(best)
    }

    pub fn file_handle(&self, revision: FileRevision) -> Result<Arc<dyn ScopedFileHandle>, ReadError> {
        let reader = self.codedb.as_ref().ok_or(ReadError::RevisionUnavailable(revision))?;
        if reader.generation() != revision.root { return Err(ReadError::RevisionUnavailable(revision)); }
        let handle = reader.file(revision.instance)?;
        if handle.revision() != revision { return Err(ReadError::RevisionUnavailable(revision)); }
        Ok(handle)
    }

    /// Only an owned lowering result can leave the visitor. A reader may
    /// discard its resident parse while this call still holds the view.
    pub fn with_file<T>(&self, scope: &LoadScope<'_>, revision: FileRevision,
        visit: impl FnOnce(&ParsedFile) -> Result<T, ReadError>) -> Result<T, ReadError> {
        scope.check_revision(revision)?;
        if let Some(file) = self.files.get(revision.instance as usize) {
            if self.local_revision(revision.instance, file) != revision { return Err(ReadError::RevisionUnavailable(revision)); }
            return visit(file);
        }
        let handle = self.file_handle(revision)?;
        let mut visit = Some(visit);
        let mut result = None;
        handle.with_view(scope, &mut |view| {
            if view.revision() != revision { return Err(ReadError::RevisionUnavailable(revision)); }
            result = Some(visit.take().ok_or(ReadError::InvalidMetadata)?(view.parsed())?);
            Ok(())
        })?;
        result.ok_or(ReadError::InvalidMetadata)
    }
}
