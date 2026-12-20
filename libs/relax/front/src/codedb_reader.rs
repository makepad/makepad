//! One reader pins one immutable CodeDB root and its symbol and definition numbering.
//! Queries that can fault or parse run on a worker. Only the scoped visitor sees syntax.

#![forbid(unsafe_code)]

use crate::parser::ParsedFile;
use crate::program::{BindVis, DefId, DefKind, Sym};
use crate::sha256::sha256;
use relax_session::sync::Mutex;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct FileRevision {
    /// SHA-256 of the selected root, including its source and build seal.
    pub root: [u8; 32],
    /// File number within that root. Two modules can load the same path.
    pub instance: u32,
    pub source_sha256: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontDefinition {
    pub id: DefId,
    pub kind: DefKind,
    pub name: Sym,
    /// Includes enclosing body-local definitions.
    pub parent: Option<DefId>,
    pub file: FileRevision,
    pub scope: u32,
    pub krate: u32,
    pub sub: u32,
    pub is_pub: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Namespace { Type, Value, Macro }

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Binding {
    pub namespace: Namespace,
    pub name: Sym,
    pub target: DefId,
    pub visibility: BindVis,
    pub import_flags: u8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontModule {
    pub def: DefId,
    pub normal: u32,
    pub lexical_parent: Option<u32>,
    pub parent_mod: Option<u32>,
    pub bindings: Box<[Binding]>,
    pub globs: Box<[(DefId, BindVis)]>,
    pub anon_traits: Box<[(DefId, bool)]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CrateAttributes {
    pub name: Arc<str>,
    pub recursion_limit: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReadError {
    Cancelled,
    RecursiveLoad(u32),
    /// The caller must keep the running generation intact and request a restart.
    RevisionUnavailable(FileRevision),
    Parse { offset: u32, message: String },
    RecollectScope(DefId),
    InvalidMetadata,
}

/// All returned metadata owns its storage. The reader retains the generation lease
/// and each issued handle must retain its own pin for as long as it can reload.
pub trait FrontCodeDbReader: Send + Sync {
    fn generation(&self) -> [u8; 32];
    fn definition(&self, id: DefId) -> Result<Option<FrontDefinition>, ReadError>;
    fn symbol(&self, name: Sym) -> Result<Arc<str>, ReadError>;
    fn module(&self, id: u32) -> Result<Option<Arc<FrontModule>>, ReadError>;
    /// Root facts and the dependency view must be available without syntax. Older
    /// readers that lack them cannot prove visibility or supply a default limit.
    fn crate_attributes(&self, _krate: u32) -> Result<CrateAttributes, ReadError> {
        Err(ReadError::InvalidMetadata)
    }
    fn crate_sees(&self, _view: u32, _krate: u32) -> Result<bool, ReadError> {
        Err(ReadError::InvalidMetadata)
    }
    /// Two resident crates can be connected through an uncollected dependency.
    /// None means these local numbers are outside the projection.
    fn projected_crate_sees(&self, _view: u32, _krate: u32) -> Option<bool> { None }
    /// The launch root is in the generation's crate space. The target is local.
    fn root_sees(&self, root: u32, krate: u32) -> Result<bool, ReadError> {
        self.crate_sees(root, krate)
    }
    fn variant(&self, owner: DefId, _name: Sym, _namespace: Namespace) -> Result<Option<DefId>, ReadError> {
        Err(ReadError::RecollectScope(owner))
    }
    fn file(&self, instance: u32) -> Result<Arc<dyn ScopedFileHandle>, ReadError>;
}

/// Pass the child scope to nested macro queries. The stack belongs to the query,
/// so independent workers can load the same instance without waiting on each other.
pub struct LoadScope<'a> {
    root: [u8; 32],
    cancel: &'a AtomicBool,
    loading: Option<(u32, &'a LoadScope<'a>)>,
}

impl<'a> LoadScope<'a> {
    pub fn new(root: [u8; 32], cancel: &'a AtomicBool) -> Self {
        Self { root, cancel, loading: None }
    }

    pub fn check(&self) -> Result<(), ReadError> {
        if self.cancel.load(Ordering::Acquire) { Err(ReadError::Cancelled) } else { Ok(()) }
    }

    pub(crate) fn check_revision(&self, revision: FileRevision) -> Result<(), ReadError> {
        self.check()?;
        if self.root != revision.root { return Err(ReadError::RevisionUnavailable(revision)); }
        Ok(())
    }

    fn enter(&self, instance: u32) -> Result<LoadScope<'_>, ReadError> {
        let mut current = self;
        while let Some((id, parent)) = current.loading {
            if id == instance { return Err(ReadError::RecursiveLoad(id)); }
            current = parent;
        }
        Ok(LoadScope { root: self.root, cancel: self.cancel, loading: Some((instance, self)) })
    }
}

pub trait SourceFileView {
    fn revision(&self) -> FileRevision;
    fn parsed(&self) -> &ParsedFile;
}

pub trait ScopedFileHandle: Send + Sync {
    fn revision(&self) -> FileRevision;
    /// Visit once on success. A borrowed tree cannot escape the callback.
    fn with_view(&self, scope: &LoadScope<'_>, visit: &mut dyn FnMut(&dyn SourceFileView) -> Result<(), ReadError>)
        -> Result<(), ReadError>;
    /// Detach the resident parse, including any pending publication. Active visits keep their pin.
    fn evict(&self);
}

struct View {
    revision: FileRevision,
    parsed: Arc<ParsedFile>,
}

impl SourceFileView for View {
    fn revision(&self) -> FileRevision { self.revision }
    fn parsed(&self) -> &ParsedFile { &self.parsed }
}

#[derive(Default)]
struct Resident {
    ticket: Arc<()>,
    parsed: Option<Arc<ParsedFile>>,
}

struct FileHandle<R, P> {
    revision: FileRevision,
    read: R,
    parse: P,
    resident: Mutex<Resident>,
}

/// Bind the source snapshot and macro context in the closures. An edit constructs
/// a new handle. The parser sees bytes only after verification against this revision.
pub fn scoped_file(
    revision: FileRevision,
    read: impl Fn(&LoadScope<'_>) -> Result<Vec<u8>, ReadError> + Send + Sync + 'static,
    parse: impl Fn(&LoadScope<'_>, Vec<u8>) -> Result<ParsedFile, ReadError> + Send + Sync + 'static,
) -> Arc<dyn ScopedFileHandle> {
    Arc::new(FileHandle { revision, read, parse, resident: Mutex::new(Resident::default()) })
}

impl<R, P> ScopedFileHandle for FileHandle<R, P>
where
    R: Fn(&LoadScope<'_>) -> Result<Vec<u8>, ReadError> + Send + Sync,
    P: Fn(&LoadScope<'_>, Vec<u8>) -> Result<ParsedFile, ReadError> + Send + Sync,
{
    fn revision(&self) -> FileRevision { self.revision }

    fn with_view(&self, scope: &LoadScope<'_>, visit: &mut dyn FnMut(&dyn SourceFileView) -> Result<(), ReadError>)
        -> Result<(), ReadError>
    {
        scope.check_revision(self.revision)?;
        let (ticket, cached) = {
            let resident = self.resident.lock().unwrap();
            (resident.ticket.clone(), resident.parsed.clone())
        };
        let parsed = if let Some(parsed) = cached {
            parsed
        } else {
            let child = scope.enter(self.revision.instance)?;
            let bytes = (self.read)(&child)?;
            scope.check()?;
            if sha256(&bytes) != self.revision.source_sha256 { return Err(ReadError::RevisionUnavailable(self.revision)); }
            let built = Arc::new((self.parse)(&child, bytes)?);
            // Concurrent misses can race. Publish only the first successful result
            // under this ticket, never holding the lock across reads, macros or visits.
            let mut resident = self.resident.lock().unwrap();
            scope.check()?;
            if Arc::ptr_eq(&ticket, &resident.ticket) {
                resident.parsed.get_or_insert_with(|| built.clone()).clone()
            } else {
                built
            }
        };
        scope.check()?;
        visit(&View { revision: self.revision, parsed })
    }

    fn evict(&self) {
        let fresh = Resident::default();
        let old = std::mem::replace(&mut *self.resident.lock().unwrap(), fresh);
        drop(old);
    }
}
