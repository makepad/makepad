//! One store per application partition. The selected root is the only mutable
//! name. Old segments remain addressable even when a reader first faults them
//! after a newer publication.
#![forbid(unsafe_code)]

use super::{codec, schema::{check_seal, ROOT_MAGIC}, writer::par_map, AppRecipe, CodeDbRoot, CrateIdentity, CrateMeta, Error,
    Publisher, RootId, Segment};
use crate::cache::pool_io::sync_dir;
use makepad_core_util::sha256::sha256;
use relax_pool_wire::{recipe::AppSeal, Digest32, SourceFence};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

/// A read must return a single immutable snapshot or fail. Only the reader
/// decides whether its contents are valid for the pinned generation.
pub trait SegmentStore: Send + Sync {
    fn read_root(&self) -> Result<Arc<Vec<u8>>, Error>;
    fn read_segment(&self, segment: Segment) -> Result<Arc<Vec<u8>>, Error>;
}

/// One backend bound to the sealed build it records. The pool validates the same
/// seal, so both caches accept or reject a source generation together.
pub trait CodeDbStore: SegmentStore {
    fn identity(&self) -> (AppSeal, SourceFence);
    fn selected(&self) -> Result<Option<RootId>, Error>;
    fn stage(&self, segment: Segment, bytes: &[u8]) -> Result<(), Error>;
    fn stage_batch(&self, segments: &[(Segment, Vec<u8>)]) -> Result<(), Error> {
        for (segment, bytes) in segments { self.stage(*segment, bytes)?; }
        Ok(())
    }
    fn select(&self, previous: Option<RootId>, root: &[u8]) -> Result<(), Error>;
    /// See `Publisher::select_encoded`.
    fn select_encoded(&self, previous: Option<RootId>, _root: &CodeDbRoot, bytes: &[u8]) -> Result<(), Error> {
        self.select(previous, bytes)
    }
}

/// Take the fence before loading the Program. An edit during the load then
/// fails the final compare instead of labelling old rows with the new source.
pub struct SealedStore<S> {
    store: S,
    seal: AppSeal,
    fence: SourceFence,
    receiver: Option<OnceLock<super::recipe::EmbeddedOutputs>>,
}

impl<S> SealedStore<S> {
    pub fn new(store: S, seal: AppSeal, fence: SourceFence) -> Self { Self { store, seal, fence, receiver: None } }

    /// Only after verifying the full app seal on the target. An installer
    /// has no device clock, so its root carries sequence zero. The receiver
    /// pins these exact contents against its local PAL sequence.
    pub fn receiver(store: S, seal: AppSeal, fence: SourceFence) -> Self { Self { store, seal, fence, receiver: Some(OnceLock::new()) } }

    /// Keep verified RAM-disk inputs exactly as long as this generation.
    pub fn hold_embedded_outputs(&self, root: &CodeDbRoot, build_root: &str) -> Result<(), Error> {
        let held = self.receiver.as_ref().ok_or(Error::Incompatible)?;
        if root.seal != self.seal || root.source_sequence != self.fence.sequence { return Err(Error::Stale); }
        held.set(root.embedded_outputs(build_root)?).map_err(|_| Error::DuplicateKey)
    }
}

impl<S: SegmentStore> SegmentStore for SealedStore<S> {
    fn read_root(&self) -> Result<Arc<Vec<u8>>, Error> {
        let bytes = self.store.read_root()?;
        if self.receiver.is_some() && self.fence.sequence != 0 && bytes.get(codec::HEADER + 8..codec::HEADER + 16) == Some(&[0; 8]) {
            let mut root = CodeDbRoot::decode(&bytes, &self.seal, SourceFence { sequence: 0, ..self.fence })?;
            root.source_sequence = self.fence.sequence;
            return root.encode().map(Arc::new);
        }
        Ok(bytes)
    }
    fn read_segment(&self, segment: Segment) -> Result<Arc<Vec<u8>>, Error> { self.store.read_segment(segment) }
}

impl<S: SegmentStore> CodeDbStore for SealedStore<S>
where for<'a> &'a S: Publisher {
    fn identity(&self) -> (AppSeal, SourceFence) { (self.seal, self.fence) }
    fn selected(&self) -> Result<Option<RootId>, Error> { (&self.store).selected() }
    fn stage(&self, segment: Segment, bytes: &[u8]) -> Result<(), Error> { (&mut &self.store).stage(segment, bytes) }
    fn stage_batch(&self, segments: &[(Segment, Vec<u8>)]) -> Result<(), Error> { (&mut &self.store).stage_batch(segments) }
    fn select(&self, previous: Option<RootId>, root: &[u8]) -> Result<(), Error> { (&mut &self.store).select(previous, self.fence, root) }
    fn select_encoded(&self, previous: Option<RootId>, root: &CodeDbRoot, bytes: &[u8]) -> Result<(), Error> {
        (&mut &self.store).select_encoded(previous, self.fence, root, bytes)
    }
}

/// The source owner updates this same fence under its write guard. Staging
/// never holds the guard. Only the final compare and switch excludes an edit.
pub fn publish_generation<S: SegmentStore>(
    mut store: &S, previous: Option<RootId>, fence: SourceFence, seal: AppSeal, recipe: AppRecipe,
    metadata: impl FnMut(&CrateIdentity) -> Result<CrateMeta, Error>,
) -> Result<RootId, Error>
where for<'a> &'a S: Publisher {
    CodeDbRoot::publish(&mut store, previous, fence, seal, recipe, metadata)
}

// A stage has already verified the content. Refuse selection if a name
// disappeared or a write was cut short between staging and the switch.
fn check_candidate(
    bytes: &[u8], previous: Option<RootId>, fence: SourceFence,
    length: impl FnMut(Segment) -> Result<u64, Error>,
) -> Result<u64, Error> {
    let root = CodeDbRoot::decode_at_fence(bytes, fence)?;
    check_staged(&root, previous, length)
}

// The root and its bytes come from one `CodeDbRoot::encode` in this process,
// which validated the root. The frame must still say so.
fn check_encoded(
    root: &CodeDbRoot, bytes: &[u8], previous: Option<RootId>, fence: SourceFence,
    length: impl FnMut(Segment) -> Result<u64, Error>,
) -> Result<u64, Error> {
    let word = |at: usize| bytes.get(at..at + 8).and_then(|w| w.try_into().ok()).map(u64::from_le_bytes);
    let payload = bytes.len().checked_sub(codec::HEADER + Digest32::LEN).map(|n| n as u64);
    if bytes.get(..ROOT_MAGIC.len()) != Some(&ROOT_MAGIC[..]) || word(codec::HEADER - 8) != payload
        || word(codec::HEADER) != Some(root.generation) || word(codec::HEADER + 8) != Some(root.source_sequence) {
        return Err(Error::Corrupt("encoded root"));
    }
    check_seal(&root.seal, fence)?;
    if root.source_sequence != fence.sequence { return Err(Error::Incompatible); }
    debug_assert_eq!(CodeDbRoot::decode_at_fence(bytes, fence).as_ref(), Ok(root));
    check_staged(root, previous, length)
}

fn check_staged(root: &CodeDbRoot, previous: Option<RootId>, mut length: impl FnMut(Segment) -> Result<u64, Error>) -> Result<u64, Error> {
    if root.generation.checked_sub(1) != Some(previous.map_or(0, |p| p.generation)) {
        return Err(Error::Stale);
    }
    for &segment in &root.directory {
        if length(segment)? != segment.len { return Err(Error::Corrupt("staged segment length")); }
    }
    Ok(root.generation)
}

pub struct MemoryStore {
    source: Arc<RwLock<SourceFence>>,
    root: RwLock<Option<(RootId, Arc<Vec<u8>>)>>,
    segments: RwLock<BTreeMap<Digest32, Arc<Vec<u8>>>>,
}

impl MemoryStore {
    pub fn new(source: Arc<RwLock<SourceFence>>) -> Self {
        Self { source, root: RwLock::default(), segments: RwLock::default() }
    }
}

impl SegmentStore for MemoryStore {
    fn read_root(&self) -> Result<Arc<Vec<u8>>, Error> {
        let root = self.root.read().map_err(|_| Error::Storage)?;
        root.as_ref().map(|(_, bytes)| bytes.clone()).ok_or(Error::Storage)
    }

    fn read_segment(&self, segment: Segment) -> Result<Arc<Vec<u8>>, Error> {
        self.segments.read().map_err(|_| Error::Storage)?.get(&segment.digest).cloned().ok_or(Error::Storage)
    }
}

impl Publisher for &MemoryStore {
    fn selected(&self) -> Result<Option<RootId>, Error> {
        Ok(self.root.read().map_err(|_| Error::Storage)?.as_ref().map(|(id, _)| *id))
    }

    fn stage(&mut self, segment: Segment, bytes: &[u8]) -> Result<(), Error> {
        let resident = {
            let mut segments = self.segments.write().map_err(|_| Error::Storage)?;
            segments.entry(segment.digest).or_insert_with(|| Arc::new(bytes.to_vec())).clone()
        };
        if resident.as_slice() != bytes { return Err(Error::BadChecksum); }
        Ok(())
    }

    fn select(&mut self, previous: Option<RootId>, fence: SourceFence, bytes: &[u8]) -> Result<(), Error> {
        let generation = check_candidate(bytes, previous, fence, |segment| Ok(self.read_segment(segment)?.len() as u64))?;
        let next = (RootId { generation, digest: Digest32(sha256(bytes)) }, Arc::new(bytes.to_vec()));
        let mut root = self.root.write().map_err(|_| Error::Storage)?;
        let current = self.source.read().map_err(|_| Error::Storage)?;
        if *current != fence || root.as_ref().map(|(id, _)| *id) != previous { return Err(Error::Stale); }
        *root = Some(next);
        Ok(())
    }
}

pub(super) fn hex(digest: Digest32) -> String {
    use std::fmt::Write;
    let mut name = String::with_capacity(69);
    for b in digest.0 { write!(name, "{b:02x}").unwrap(); }
    name
}

fn segment_path(dir: &Path, segment: Segment) -> PathBuf { dir.join(hex(segment.digest) + ".meta") }

fn read_segment(dir: &Path, segment: Segment) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(segment_path(dir, segment))?.take(segment.len.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Whether a segment is stored whole. A damaged one is removed, since it serves
/// no root and its name would refuse the bytes a cold write stages again.
pub(super) fn verified(dir: &Path, segment: Segment) -> bool {
    // Neither read, lock nor remove anything through a redirected folder.
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) { return false; }
    let damaged = || read_segment(dir, segment).is_ok_and(|bytes| Segment::of(&bytes) != segment);
    match read_segment(dir, segment) {
        Ok(bytes) if Segment::of(&bytes) == segment => return true,
        Ok(_) => {}
        Err(_) => return false,
    }
    // Another writer can have replaced it by now.
    if let Ok(_lock) = DirectoryStore::writer_lock(dir) {
        if damaged() { let _ = fs::remove_file(segment_path(dir, segment)); }
    }
    false
}

/// Each root selects immutable `<sha256>.meta` segments. Exclusive temporary
/// names tolerate concurrent writers and leftovers from interrupted writes.
pub struct DirectoryStore {
    dir: PathBuf,
    segments: PathBuf,
    source: Arc<RwLock<SourceFence>>,
}

impl DirectoryStore {
    pub fn new(dir: impl Into<PathBuf>, source: Arc<RwLock<SourceFence>>) -> Self {
        let dir = dir.into();
        Self { segments: dir.clone(), dir, source }
    }

    /// The desktop pool pins each root by app seal. A segment's full byte
    /// digest already covers its crate identity, ordinals and references.
    pub(crate) fn desktop(dir: &Path, source: Arc<RwLock<SourceFence>>) -> Result<Self, String> {
        let segments = dir.parent().ok_or("missing CodeDB directory")?.join("segments");
        crate::pack::ensure_private_dir(&segments)?;
        if !fs::symlink_metadata(&segments).is_ok_and(|m| m.is_dir()) { return Err("redirected CodeDB segments".into()); }
        Ok(Self { dir: dir.to_owned(), segments, source })
    }

    /// Partition shared by the cross-prewarmer and the resident. Include the
    /// whole app seal so two apps from the same source tree cannot collide.
    pub fn partition(cache: &Path, seal: &AppSeal) -> Result<PathBuf, Error> {
        Ok(cache.join("codedb").join(hex(crate::cache::pool_index::seal_id(seal)?)))
    }

    pub fn segment_path(&self, segment: Segment) -> PathBuf { segment_path(&self.segments, segment) }

    pub(super) fn temporary(dir: &Path, bytes: &[u8]) -> Result<Temporary, Error> {
        loop {
            let path = dir.join(format!(".{}-{}.tmp", std::process::id(), crate::pack::nonce()));
            let mut file = match crate::os::proc::create_private(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(Error::Storage),
            };
            let tmp = Temporary { path, renamed: false };
            file.write_all(bytes).and_then(|_| file.sync_all()).map_err(|_| Error::Storage)?;
            return Ok(tmp);
        }
    }

    fn writer_lock(dir: &Path) -> Result<File, Error> {
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(dir.join("root.lock")).map_err(|_| Error::Storage)?;
        lock.lock().map_err(|_| Error::Storage)?;
        Ok(lock)
    }

    /// An object already under its name must hold exactly these bytes.
    fn same(&self, segment: Segment, bytes: &[u8]) -> Result<(), Error> {
        if self.read_segment(segment)?.as_slice() != bytes { return Err(Error::BadChecksum); }
        Ok(())
    }

    /// Replace the root with checked candidate bytes.
    fn switch(&self, previous: Option<RootId>, fence: SourceFence, bytes: &[u8]) -> Result<(), Error> {
        let tmp = Self::temporary(&self.dir, bytes)?;
        let _lock = Self::writer_lock(&self.dir)?;
        if self.segments != self.dir { sync_dir(&self.segments).map_err(|_| Error::Storage)?; }
        // Order every staged name before the root. Also reconcile a prior
        // indeterminate switch before permitting another compare.
        sync_dir(&self.dir).map_err(|_| Error::Storage)?;
        let selected = Publisher::selected(&self)?;
        {
            let current = self.source.read().map_err(|_| Error::Storage)?;
            if *current != fence || selected != previous { return Err(Error::Stale); }
            tmp.publish(&self.dir.join("root"))?;
        }
        sync_dir(&self.dir).map_err(|_| Error::Indeterminate)
    }

    fn length(&self, segment: Segment) -> Result<u64, Error> {
        fs::metadata(self.segment_path(segment)).map(|m| m.len()).map_err(|_| Error::Storage)
    }
}

pub(super) struct Temporary {
    path: PathBuf,
    renamed: bool,
}

impl Temporary {
    pub(super) fn publish(mut self, path: &Path) -> Result<(), Error> {
        fs::rename(&self.path, path).map_err(|_| Error::Storage)?;
        self.renamed = true;
        Ok(())
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.renamed { let _ = fs::remove_file(&self.path); }
    }
}

impl SegmentStore for DirectoryStore {
    fn read_root(&self) -> Result<Arc<Vec<u8>>, Error> {
        fs::read(self.dir.join("root")).map(Arc::new).map_err(|_| Error::Storage)
    }

    fn read_segment(&self, segment: Segment) -> Result<Arc<Vec<u8>>, Error> {
        read_segment(&self.segments, segment).map(Arc::new).map_err(|_| Error::Storage)
    }
}

impl Publisher for &DirectoryStore {
    fn selected(&self) -> Result<Option<RootId>, Error> {
        match fs::read(self.dir.join("root")) {
            Ok(raw) => {
                // Older roots can supply a compare token for a cold rebuild.
                // Their generation is the first payload word.
                let generation = if raw.starts_with(b"MKPCDBRT") {
                    let mut r = relax_pool_wire::WireReader::new(&raw);
                    r.take(8)?;
                    if r.u32()? != 2 { return Err(Error::Incompatible); }
                    let generation = relax_pool_wire::WireReader::new(codec::bytes(&mut r)?).u64()?;
                    let sum = sha256(&raw[..r.position()]);
                    if r.take(sum.len())? != sum { return Err(Error::BadChecksum); }
                    r.finish()?;
                    generation
                } else if let Some(magic) = [b"MKPCDBR3", b"MKPCDBR4", b"MKPCDBR5", b"MKPCDBR6"].into_iter().find(|m| raw.starts_with(*m)) {
                    codec::read_frame(magic, &raw, |mut r, _| Ok(r.u64()?))?
                } else {
                    codec::decode::<CodeDbRoot>(ROOT_MAGIC, &raw)?.generation
                };
                Ok(Some(RootId { generation, digest: Digest32(sha256(&raw)) }))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Error::Storage),
        }
    }

    fn stage(&mut self, segment: Segment, bytes: &[u8]) -> Result<(), Error> {
        let path = self.segment_path(segment);
        if !path.try_exists().map_err(|_| Error::Storage)? {
            crate::pack::ensure_private_dir(&self.segments).map_err(|_| Error::Storage)?;
            let tmp = DirectoryStore::temporary(&self.segments, bytes)?;
            // A concurrent writer may already have published this digest.
            let _lock = DirectoryStore::writer_lock(&self.segments)?;
            if !path.try_exists().map_err(|_| Error::Storage)? {
                return tmp.publish(&path);
            }
        }
        self.same(segment, bytes)
    }

    /// New objects are written and flushed at once, so their flushes overlap
    /// instead of queueing one behind another. Then one lock names them all.
    /// The root's directory sync orders every name before the root.
    fn stage_batch(&mut self, segments: &[(Segment, Vec<u8>)]) -> Result<(), Error> {
        let store: &DirectoryStore = *self;
        crate::pack::ensure_private_dir(&store.segments).map_err(|_| Error::Storage)?;
        let written = par_map(segments.len(), 1, |k| {
            let (segment, bytes) = &segments[k];
            let path = store.segment_path(*segment);
            if path.try_exists().map_err(|_| Error::Storage)? { return store.same(*segment, bytes).map(|()| None); }
            Ok(Some((path, DirectoryStore::temporary(&store.segments, bytes)?)))
        }).into_iter().collect::<Result<Vec<_>, Error>>()?;
        let mut raced = Vec::new();
        if written.iter().any(Option::is_some) {
            // A concurrent writer may already have published some of these digests.
            let _lock = DirectoryStore::writer_lock(&store.segments)?;
            for (k, staged) in written.into_iter().enumerate() {
                let Some((path, tmp)) = staged else { continue };
                if path.try_exists().map_err(|_| Error::Storage)? { raced.push(k); } else { tmp.publish(&path)?; }
            }
        }
        for k in raced { store.same(segments[k].0, &segments[k].1)?; }
        Ok(())
    }

    fn select(&mut self, previous: Option<RootId>, fence: SourceFence, bytes: &[u8]) -> Result<(), Error> {
        check_candidate(bytes, previous, fence, |segment| self.length(segment))?;
        self.switch(previous, fence, bytes)
    }

    fn select_encoded(&mut self, previous: Option<RootId>, fence: SourceFence, root: &CodeDbRoot, bytes: &[u8]) -> Result<(), Error> {
        check_encoded(root, bytes, previous, fence, |segment| self.length(segment))?;
        self.switch(previous, fence, bytes)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// A scratch folder, removed with everything in it.
    pub(in super::super) struct Scratch(pub PathBuf);

    impl Scratch {
        pub fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("relax-codedb-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for Scratch { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    fn names(dir: &Path) -> BTreeSet<String> {
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }

    fn object(bytes: &[u8]) -> (Segment, Vec<u8>) {
        (Segment { digest: Digest32(sha256(bytes)), len: bytes.len() as u64 }, bytes.to_vec())
    }

    #[test]
    fn a_previous_root_is_only_a_checked_compare_token() {
        let scratch = Scratch::new("root-version");
        fs::create_dir_all(&scratch.0).unwrap();
        let root = super::super::schema::test_root("app/main.rs", b"fn main() {}");
        let fence = SourceFence { sequence: root.source_sequence, seal: root.seal.source_seal };
        let store = DirectoryStore::new(&scratch.0, Arc::new(RwLock::new(fence)));
        // Only the generation of an older payload is read. The v3 payload
        // ends before the empty macro host vector.
        let mut payload = codec::payload(&root).unwrap();
        let v6 = codec::frame(b"MKPCDBR6", &payload);
        let v5 = codec::frame(b"MKPCDBR5", &payload);
        let v4 = codec::frame(b"MKPCDBR4", &payload);
        let atoms = u64::from_le_bytes(*payload.last_chunk::<8>().unwrap()) as usize;
        let end = payload.len() - 8 - atoms;
        payload.drain(end - 8..end);
        let v3 = codec::frame(b"MKPCDBR3", &payload);
        let path = scratch.0.join("root");
        for mut old in [v3, v4, v5, v6] {
            fs::write(&path, &old).unwrap();
            assert_eq!((&store).selected().unwrap(), Some(RootId { generation: root.generation, digest: Digest32(sha256(&old)) }));
            assert_eq!(CodeDbRoot::decode(&old, &root.seal, fence), Err(Error::BadMagic));
            old[codec::HEADER] ^= 1;
            fs::write(&path, old).unwrap();
            assert_eq!((&store).selected(), Err(Error::BadChecksum));
        }
    }

    #[test]
    fn desktop_roots_share_only_identical_segments() {
        let scratch = Scratch::new("shared");
        let root = super::super::schema::test_root("app/main.rs", b"fn main() {}");
        let fence = SourceFence { sequence: root.source_sequence, seal: root.seal.source_seal };
        let open = |name| {
            let path = scratch.0.join(name);
            crate::pack::ensure_private_dir(&path).unwrap();
            DirectoryStore::desktop(&path, Arc::new(RwLock::new(fence))).unwrap()
        };
        let a = open("first");
        let b = open("second");
        let (shared, bytes) = object(b"unchanged crate");
        (&a).stage(shared, &bytes).unwrap();
        (&b).stage_batch(&[(shared, bytes.clone()), object(b"edited crate")]).unwrap();
        assert_eq!(a.segment_path(shared), b.segment_path(shared));
        assert_eq!(names(&a.segments).len(), 3); // two segments and the writer lock
        assert_eq!((&b).stage(shared, b"different bytes"), Err(Error::BadChecksum));
        assert_eq!(*a.read_segment(shared).unwrap(), bytes);
        assert!(names(&a.dir).is_empty() && names(&b.dir).is_empty());
    }

    #[test]
    fn a_batch_names_whole_objects_once_and_leaves_no_temporaries() {
        let scratch = Scratch::new("batch");
        let mut root = super::super::schema::test_root("app/main.rs", b"fn main() {}");
        let fence = SourceFence { sequence: root.source_sequence, seal: root.seal.source_seal };
        let store = DirectoryStore::new(&scratch.0, Arc::new(RwLock::new(fence)));
        let mut publisher = &store;
        let objects: Vec<_> = (0..40u8).map(|i| object(&vec![i; 64 + usize::from(i)])).collect();
        publisher.stage_batch(&objects).unwrap();
        let first = names(&scratch.0);
        assert_eq!(first.len(), objects.len() + 1, "{first:?}");
        assert!(first.contains("root.lock") && !first.iter().any(|name| name.ends_with(".tmp")));
        for (segment, bytes) in &objects { assert_eq!(*store.read_segment(*segment).unwrap(), *bytes); }
        // Staged again with one new object, only that one is written.
        let mut more = objects.clone();
        more.push(object(b"one more object of its own"));
        publisher.stage_batch(&more).unwrap();
        assert_eq!(names(&scratch.0).len(), first.len() + 1);
        // A torn object under its name fails the batch. No other name or temporary appears.
        let (torn, fresh) = (object(b"an object cut short by a crash"), object(b"a fresh object"));
        fs::write(store.segment_path(torn.0), &torn.1[..torn.1.len() / 2]).unwrap();
        let before = names(&scratch.0);
        assert_eq!(publisher.stage_batch(&[fresh.clone(), torn.clone()]), Err(Error::BadChecksum));
        assert_eq!(names(&scratch.0), before);
        // The root this process encoded names its staged objects only while they are whole.
        root.directory = vec![objects[7].0];
        let bytes = root.encode().unwrap();
        let other = CodeDbRoot { generation: 2, ..root.clone() };
        assert_eq!(publisher.select_encoded(None, fence, &other, &bytes), Err(Error::Corrupt("encoded root")));
        fs::write(store.segment_path(objects[7].0), &objects[7].1[..9]).unwrap();
        assert_eq!(publisher.select_encoded(None, fence, &root, &bytes), Err(Error::Corrupt("staged segment length")));
        assert!(store.read_root().is_err());
        fs::write(store.segment_path(objects[7].0), &objects[7].1).unwrap();
        publisher.select_encoded(None, fence, &root, &bytes).unwrap();
        assert_eq!(*store.read_root().unwrap(), bytes);
        assert_eq!(publisher.selected().unwrap().map(|id| id.generation), Some(1));
        assert_eq!(publisher.select_encoded(None, fence, &root, &bytes), Err(Error::Stale));
    }
}
