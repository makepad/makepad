//! Exercise the registered compiler module through both storage backends.
#![forbid(unsafe_code)]

use super::{def, empty, hash, id, metadata, recipe, seal};
use crate::codedb::*;
use relax_front::program::DefKind;
use relax_pool_wire::SourceFence;
use std::sync::{Arc, Barrier, RwLock};

fn fence() -> SourceFence { SourceFence { sequence: 8, seal: seal().source_seal } }

fn memory() -> Arc<MemoryStore> { Arc::new(MemoryStore::new(Arc::new(RwLock::new(fence())))) }

fn open(store: Arc<dyn SegmentStore>) -> CodeDbReader {
    CodeDbReader::open_generation(store, &seal(), fence(), Arc::default()).unwrap()
}

fn numbered(i: u32) -> CrateMeta {
    let mut meta = empty(id(i));
    meta.files.insert(i, FileInstance {
        path: format!("pkg{i}/lib.rs"), source: hash(2), module: def(&format!("pkg{i}")), occurrence: 0,
    });
    meta.modules.insert(i, Module {
        definition: i, normal: i, lexical_parent: None, parent_mod: None,
        bindings: vec![], globs: vec![], anon_traits: vec![],
    });
    for (number, name, kind) in [(i, "lib", DefKind::Mod), (i + 1000, "work", DefKind::Fn)] {
        meta.definitions.insert(number, Definition {
            path: def(&format!("pkg{i}::{name}")), name: format!("{name}{i}"), kind, file: i, scope: i,
            sub: 0, visibility: Visibility::Public, parent: (number != i).then_some(i),
            body: None, ty: None, signature: None,
        });
    }
    meta
}

fn publish_numbered(count: u32) -> Arc<MemoryStore> {
    let store = memory();
    let mut indices = 0..count;
    publish_generation(&*store, None, fence(), seal(), recipe(count), |_| Ok(numbered(indices.next().unwrap()))).unwrap();
    store
}

#[test]
fn one_definition_faults_only_its_crate_among_two_hundred() {
    let store = publish_numbered(200);
    let bytes = store.read_root().unwrap();
    let db = open(store);
    assert_eq!(db.stats(), CodeDbStats { root_bytes_read: bytes.len() as u64, ..CodeDbStats::default() });
    assert_eq!(db.root().directory.len(), 200);
    assert_eq!(db.definition(1137).unwrap().unwrap().name, "work137");
    let stats = db.stats();
    assert_eq!(stats.segments_read, 1);
    assert_eq!(stats.segment_bytes_read, db.root().directory[137].len);
    assert_eq!(stats.queries_served, 1);
    assert_eq!(db.definition(137).unwrap().unwrap().name, "lib137");
    assert_eq!(db.stats(), CodeDbStats { queries_served: 2, segment_cache_hits: 1, ..stats });
    assert_eq!(db.definition(900).unwrap(), None);
    assert_eq!(db.stats().segments_read, 1);
}

#[test]
fn concurrent_loads_publish_one_arc_and_leave_other_crates_cold() {
    let db = Arc::new(open(publish_numbered(12)));
    let barrier = Barrier::new(8);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8).map(|i| {
            let reader = db.clone();
            let start = &barrier;
            scope.spawn(move || {
                start.wait();
                let shared = reader.crate_meta(10).unwrap();
                for _ in 0..8 {
                    assert_eq!(reader.definition(1010).unwrap().unwrap().name, "work10");
                    assert_eq!(reader.definition(i).unwrap().unwrap().name, format!("lib{i}"));
                }
                shared
            })
        }).collect();
        let metas: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        for meta in &metas { assert!(Arc::ptr_eq(meta, &metas[0])); }
    });
    let stats = db.stats();
    assert!((9..=16).contains(&stats.segments_read));
    assert_eq!(stats.queries_served, 8 * 17);
    assert_eq!(stats.segment_cache_hits + stats.segments_read, stats.queries_served);
    assert_eq!(stats.verification_failures, 0);
}

#[test]
fn memory_generations_pin_unopened_segments() {
    let store = memory();
    let first = publish_generation(&*store, None, fence(), seal(), recipe(1), |_| Ok(metadata())).unwrap();
    let old = open(store.clone());
    let next = publish_generation(&*store, Some(first), fence(), seal(), recipe(1), |key| Ok(empty(*key))).unwrap();
    assert_eq!(old.id(), first);
    assert_eq!(old.definition(300).unwrap().unwrap().name, "work");
    let new = open(store);
    assert_eq!(new.id(), next);
    assert_eq!(new.definition(300).unwrap(), None);
}

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("relax-codedb-{}-{}", std::process::id(), crate::pack::nonce())))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

#[test]
fn interrupted_disk_publication_keeps_the_previous_root_and_pins() {
    use std::fs;

    let dir = Scratch::new();
    let source = Arc::new(RwLock::new(fence()));
    let disk = Arc::new(DirectoryStore::new(&dir.0, source.clone()));
    let first = publish_generation(&*disk, None, fence(), seal(), recipe(1), |_| Ok(metadata())).unwrap();
    let pinned = open(disk.clone());
    let saved = disk.read_root().unwrap();
    let next = SourceFence { sequence: 9, seal: hash(42) };
    let next_seal = relax_pool_wire::recipe::AppSeal { source_seal: next.seal, ..seal() };
    *source.write().unwrap() = next;
    let publish = |fail| publish_generation(&*disk, Some(first), next, next_seal, recipe(2), |key| {
        if fail && *key == id(1) { return Err(Error::Storage); }
        Ok(empty(*key))
    });
    assert_eq!(publish(true), Err(Error::Storage));
    assert_eq!(disk.read_root().unwrap(), saved);
    assert_eq!(open(disk.clone()).id(), first);
    assert!(matches!(CodeDbReader::open_generation(disk.clone(), &next_seal, next, Arc::default()),
        Err(Error::Incompatible)));

    // Construct the exact G2 root in another store and leave a torn copy
    // beside G1. Only the first of its two new segments made it to disk.
    let other = MemoryStore::new(source.clone());
    publish_generation(&other, None, next, next_seal, recipe(2), |key| Ok(empty(*key))).unwrap();
    let mut candidate = CodeDbRoot::decode(&other.read_root().unwrap(), &next_seal, next).unwrap();
    candidate.generation = first.generation + 1;
    let bytes = candidate.encode().unwrap();
    let torn = &bytes[..bytes.len() / 2];
    let stray = dir.0.join(format!(".{}-0.tmp", std::process::id()));
    fs::write(&stray, torn).unwrap();
    assert_eq!(CodeDbRoot::decode(torn, &next_seal, next), Err(Error::Truncated));
    assert!(disk.read_segment(candidate.directory[0]).is_ok());
    assert_eq!(disk.read_segment(candidate.directory[1]), Err(Error::Storage));
    assert_eq!((&*disk).select(Some(first), next, torn), Err(Error::Truncated));
    assert_eq!((&*disk).select(Some(first), next, &bytes), Err(Error::Storage));
    assert_eq!(disk.read_root().unwrap(), saved);
    assert_eq!(open(disk.clone()).definition(300).unwrap().unwrap().name, "work");

    let second = publish(false).unwrap();
    assert_eq!(fs::read(&stray).unwrap(), torn);
    assert_eq!(disk.read_root().unwrap().as_slice(), bytes);
    assert_eq!(publish(false), Err(Error::Stale));
    let reopened = Arc::new(DirectoryStore::new(&dir.0, source.clone()));
    let reader = CodeDbReader::open_generation(reopened, &next_seal, next, Arc::default()).unwrap();
    assert_eq!(reader.id(), second);
    assert_eq!(*reader.crate_meta(1).unwrap(), empty(id(1)));
    assert_eq!(pinned.stats().segments_read, 0);
    assert_eq!(pinned.definition(300).unwrap().unwrap().name, "work");
    assert_eq!(publish_generation(&*disk, Some(second), next, next_seal, recipe(1), |key| {
        source.write().unwrap().sequence += 1;
        Ok(empty(*key))
    }), Err(Error::Stale));
    assert_eq!(disk.read_root().unwrap().as_slice(), bytes);
}

#[test]
fn only_one_disk_writer_can_replace_a_given_root() {
    let dir = Scratch::new();
    let source = Arc::new(RwLock::new(fence()));
    let store = Arc::new(DirectoryStore::new(&dir.0, source.clone()));
    let first = publish_generation(&*store, None, fence(), seal(), recipe(1), |_| Ok(metadata())).unwrap();
    let start = Barrier::new(2);
    let race = || {
        let writer = DirectoryStore::new(&dir.0, source.clone());
        publish_generation(&writer, Some(first), fence(), seal(), recipe(1), |key| {
            start.wait();
            Ok(empty(*key))
        })
    };
    let (a, b) = std::thread::scope(|s| {
        let worker = s.spawn(race);
        (race(), worker.join().unwrap())
    });
    let selected = open(store).id();
    assert_eq!(selected.generation, 2);
    assert!(matches!((a, b), (Ok(id), Err(Error::Stale)) | (Err(Error::Stale), Ok(id)) if id == selected));
}

#[test]
fn independent_publications_ignore_insertion_order() {
    let build = |order: [u32; 4]| {
        let mut rows = metadata();
        let mut inputs = recipe(1);
        for n in order {
            let name = format!("feature{n}");
            inputs.crates[0].cfg.insert(name.clone());
            rows.impls.insert(n as u64, super::header(&name, Receiver::Tuple, true));
        }
        let store = memory();
        let root = publish_generation(&*store, None, fence(), seal(), inputs, |_| Ok(rows.clone())).unwrap();
        let header = store.read_root().unwrap();
        let segment = open(store.clone()).root().directory[0];
        (root, header, segment, store.read_segment(segment).unwrap())
    };
    assert_eq!(build([0, 1, 2, 3]), build([3, 0, 2, 1]));
}

/// Supply bad bytes without weakening either real store's immutability.
struct Faults {
    root: Vec<u8>,
    segment: RwLock<Option<Vec<u8>>>,
}

impl SegmentStore for Faults {
    fn read_root(&self) -> Result<Arc<Vec<u8>>, Error> { Ok(Arc::new(self.root.clone())) }

    fn read_segment(&self, _: Segment) -> Result<Arc<Vec<u8>>, Error> {
        self.segment.read().unwrap().clone().map(Arc::new).ok_or(Error::Storage)
    }
}

#[test]
fn rejected_roots_are_observable_without_segment_reads() {
    let store = publish_numbered(1);
    let valid = store.read_root().unwrap();
    let mut invalid_owner = open(store).root().clone();
    invalid_owner.definitions.runs.insert(1, (1, 2));
    let bad_owner = codec::encode(schema::ROOT_MAGIC, &invalid_owner).unwrap();
    let mut magic = (*valid).clone();
    magic[0] ^= 1;
    let mut checksum = (*valid).clone();
    *checksum.last_mut().unwrap() ^= 1;
    let mut version = (*valid).clone();
    version[8] ^= 1;
    for (root, expected, pin) in [
        (magic, Error::BadMagic, fence()),
        (version, Error::UnknownVersion(3), fence()),
        (checksum, Error::BadChecksum, fence()),
        (bad_owner, Error::Corrupt("owner run"), fence()),
        (valid[..valid.len() - 1].to_vec(), Error::Truncated, fence()),
        ((*valid).clone(), Error::Incompatible, SourceFence { sequence: 12, ..fence() }),
    ] {
        let bytes = root.len() as u64;
        let obs = Arc::new(CodeDbObs::default());
        let faults = Arc::new(Faults { root, segment: RwLock::new(None) });
        assert_eq!(CodeDbReader::open_generation(faults, &seal(), pin, obs.clone()).err(), Some(expected));
        assert_eq!(obs.snapshot(), CodeDbStats { root_bytes_read: bytes, verification_failures: 1, ..CodeDbStats::default() });
    }
}

#[test]
fn missing_truncated_oversized_and_wrong_digest_loads_are_retryable() {
    let store = publish_numbered(1);
    let faults = Arc::new(Faults { root: (*store.read_root().unwrap()).clone(), segment: RwLock::new(None) });
    let db = open(faults.clone());
    let good = numbered(0).encode().unwrap();
    let mut corrupt = good.clone();
    corrupt[codec::HEADER] ^= 1;
    let mut oversized = good.clone();
    oversized.push(0);
    for (i, (bad, expected)) in [
        (None, Error::Storage),
        (Some(corrupt), Error::BadChecksum),
        (Some(oversized), Error::BadChecksum),
        (Some(good[..good.len() - 1].to_vec()), Error::Truncated),
    ].into_iter().enumerate() {
        *faults.segment.write().unwrap() = bad;
        assert_eq!(db.definition(1000), Err(expected));
        let stats = db.stats();
        assert_eq!(stats.verification_failures, i as u64 + 1);
        assert_eq!(stats.segments_read, 0);
        assert_eq!(stats.segment_cache_hits, 0);
        assert_eq!(stats.queries_served, 0);
    }
    *faults.segment.write().unwrap() = Some(good);
    assert_eq!(db.definition(1000).unwrap().unwrap().name, "work0");
    assert_eq!(db.stats().segments_read, 1);
    assert_eq!(db.stats().verification_failures, 4);
}

#[test]
fn matching_outer_digest_does_not_authorize_invalid_metadata() {
    use crate::codedb::codec::Wire;
    use relax_pool_wire::Digest32;

    let store = memory();
    publish_generation(&*store, None, fence(), seal(), recipe(1), |_| Ok(metadata())).unwrap();
    let mut root = open(store).root().clone();
    let mut meta = metadata();
    let mut magic = meta.encode().unwrap();
    magic[0] ^= 1;
    let mut duplicate = codec::payload(&meta).unwrap();
    let mut first_file = Vec::new();
    meta.files[&12].write(&mut first_file, &mut codec::Pack::framed()).unwrap();
    let offset = CrateIdentity::MIN + 8 + 4 + first_file.len();
    duplicate[offset..offset + 4].copy_from_slice(&12u32.to_le_bytes());
    let duplicate = codec::frame(schema::CRATE_MAGIC, &duplicate);
    let mut checksum = meta.encode().unwrap();
    *checksum.last_mut().unwrap() ^= 1;
    meta.id = id(4);
    for (bad, expected) in [(magic, Error::BadMagic), (duplicate, Error::DuplicateKey),
        (checksum, Error::BadChecksum), (meta.encode().unwrap(), Error::Incompatible)] {
        root.directory[0] = Segment { len: bad.len() as u64, digest: Digest32(super::sha256(&bad)) };
        let db = open(Arc::new(Faults { root: root.encode().unwrap(), segment: RwLock::new(Some(bad)) }));
        for n in 1..=2 {
            assert_eq!(db.definition(300), Err(expected));
            assert_eq!(db.stats().verification_failures, n);
            assert_eq!(db.stats().segment_cache_hits, 0);
            assert_eq!(db.stats().segments_read, 0);
        }
    }
}

#[test]
fn candidate_queries_fault_only_visible_crates_and_never_return_partial_answers() {
    let dir = Scratch::new();
    let disk = Arc::new(DirectoryStore::new(&dir.0, Arc::new(RwLock::new(fence()))));
    let first = super::header("blanket", Receiver::Parameter { index: 0 }, true);
    let mut second = super::header("excluded", Receiver::Reference, true);
    second.polarity = Polarity::Negative;
    publish_generation(&*disk, None, fence(), seal(), recipe(4), |key| {
        let mut rows = empty(*key);
        if *key == id(1) { rows.impls.insert(72, second.clone()); }
        if *key == id(3) { rows.impls.insert(21, first.clone()); }
        Ok(rows)
    }).unwrap();
    let db = open(disk.clone());
    assert!(db.impl_candidates(&ImplKey::Inherent { head: Receiver::Tuple }).unwrap().is_empty());
    assert_eq!(db.stats().segments_read, 0);
    let key = first.key();
    assert_eq!(db.visible_candidates(&key, |i| i == 1).unwrap(), [(1, second.clone())]);
    assert_eq!(db.stats().impl_segments_fetched, 1);
    let path = disk.segment_path(db.root().directory[3]);
    let hidden = path.with_extension("tmp");
    std::fs::rename(&path, &hidden).unwrap();
    assert_eq!(db.impl_candidates(&key), Err(Error::Storage));
    assert_eq!(db.stats().verification_failures, 1);
    std::fs::rename(hidden, path).unwrap();
    assert_eq!(db.impl_candidates(&key).unwrap(), [(3, first), (1, second)]);
    assert_eq!(db.stats().impl_segments_fetched, 2);
    assert_eq!(db.stats().segments_read, 2);
    assert_eq!(db.stats().segment_cache_hits, 2);
}

#[test]
fn structural_queries_share_the_owner_and_compare_the_entire_key() {
    use crate::cache::pool_symbols::{Node, SymArena};

    let mut pool = SymArena::new();
    let mut function = |name| {
        let symbol = pool.intern(id(2).logical, Node::Instance { def: super::pool_def(name), args: vec![] }).unwrap();
        Function::from_pool(&pool.expanded(symbol)).unwrap()
    };
    let generic = function("work");
    let other = function("other");
    let mut rows = metadata();
    rows.id = id(2);
    rows.slots.insert(2009, Slot { function: generic.clone(), forward: None });
    rows.provenance.insert(generic.clone(), GenericProvenance {
        layout: TargetLayout { target: hash(2), data_layout: hash(7), pointer_bits: 64, little_endian: true, types: vec![] },
        selections: vec![], normalizations: vec![],
    });
    let edge = Dependent { instance: other.clone(), via: DependencyKind::Summary };
    rows.dependents.entry(def("work")).or_default().insert(edge.clone());
    rows.expansions.insert(def("work"), super::expansions());
    let store = memory();
    publish_generation(&*store, None, fence(), seal(), recipe(4), |key| {
        Ok(if *key == rows.id { rows.clone() } else { empty(*key) })
    }).unwrap();
    let db = open(store);
    assert_eq!(db.provenance(&generic).unwrap().as_ref(), rows.provenance.get(&generic));
    assert_eq!(db.provenance(&other).unwrap(), None);
    assert_eq!(db.dependents(300).unwrap().unwrap(), [edge].into());
    assert_eq!(db.expansion(300).unwrap(), Some(super::expansions()));
    assert_eq!(db.slot(2009).unwrap().unwrap().function, generic);
    assert_eq!(db.file(314).unwrap().as_ref(), rows.files.get(&314));
    assert_eq!(db.module(8).unwrap().as_ref(), rows.modules.get(&8));
    assert_eq!(db.stats().segments_read, 1);
    assert_eq!(db.stats().segment_cache_hits, 6);
}

#[test]
fn registered_front_and_types_share_the_root_identity() {
    use crate::cache::pool_symbols::DefBytes;
    use crate::codedb_front::{scoped_file, FileRevision, FrontCodeDbReader, ReadError, ScopedFileHandle};
    use crate::codedb_types::CandidateUniverse;
    use relax_front::program::{DefId, Sym};

    struct Bindings;
    impl FrontBindings for Bindings {
        fn intern(&self, name: &str) -> Result<Sym, ReadError> {
            if name == "work" { Ok(7) } else { Err(ReadError::InvalidMetadata) }
        }

        fn symbol(&self, name: Sym) -> Result<Arc<str>, ReadError> {
            if name == 7 { Ok("work".into()) } else { Err(ReadError::InvalidMetadata) }
        }

        fn resolve(&self, path: &DefBytes) -> Result<DefId, ReadError> {
            match &*path.0 {
                b"work" => Ok(DefId(300)),
                b"lib" => Ok(DefId(11)),
                b"lib::Trait" => Ok(DefId(44)),
                _ => Err(ReadError::InvalidMetadata),
            }
        }

        fn module_id(&self, path: &DefBytes) -> Result<u32, ReadError> {
            if *path == super::pool_def("one") { Ok(8) } else { Err(ReadError::InvalidMetadata) }
        }

        fn file(&self, rev: FileRevision, _: &FileInstance) -> Result<Arc<dyn ScopedFileHandle>, ReadError> {
            Ok(scoped_file(rev, |_| unreachable!(), |_, _| unreachable!()))
        }
    }

    let store = memory();
    let root = publish_generation(&*store, None, fence(), seal(), recipe(1), |_| Ok(metadata())).unwrap();
    let reader = Arc::new(open(store));
    let bridge = FrontBridge { reader: reader.clone(), bindings: Bindings };
    let front: &dyn FrontCodeDbReader = &bridge;
    let definition = front.definition(DefId(300)).unwrap().unwrap();
    assert_eq!(definition.krate, 0);
    assert_eq!(definition.parent, Some(DefId(11)));
    assert_eq!(&*front.symbol(definition.name).unwrap(), "work");
    let module = front.module(definition.scope).unwrap().unwrap();
    assert_eq!(module.bindings[0].target, definition.id);
    assert_eq!(module.globs.as_ref(), &[(DefId(11), None)]);
    assert_eq!(module.anon_traits.as_ref(), &[(DefId(44), true)]);
    assert_eq!(front.file(12).unwrap().revision(), definition.file);
    assert_eq!(definition.file, FileRevision { root: root.digest.0, instance: 12, source_sha256: hash(3).0 });
    assert_eq!(reader.candidate_universe(4), CandidateUniverse { root: front.generation(), declarations: 4 });
    assert_ne!(reader.candidate_universe(4), reader.candidate_universe(5));
    assert_eq!(reader.stats().segments_read, 1);
}
