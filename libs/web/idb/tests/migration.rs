#![forbid(unsafe_code)]
use makepad_network::digest::sha256_hash;
use makepad_web_idb::*;
use makepad_web_net::Origin;
use makepad_web_paged_store::{
    Fault, FaultInjectingFs, FsCaps, NamespaceDurability, Op, Profile, ProfileConfig, ProfilePageBudget, StorageFs,
};
use std::sync::Arc;

type Fs = Arc<FaultInjectingFs>;

fn site() -> Origin {
    Origin::Tuple { scheme: "https".into(), host: "import.example".into(), port: 443 }
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn path(ext: &str) -> String {
    format!("{}.{ext}", hex(&sha256_hash(site().to_string().as_bytes())))
}

fn save(fs: &Fs, ext: &str, data: &[u8]) {
    let file = fs.open_page_file(&path(ext), true).unwrap();
    file.set_len(0).unwrap();
    file.write_all_at(data, 0).unwrap();
    file.sync_all().unwrap();
    fs.sync_dir("").unwrap();
}

fn snapshot(fs: &Fs, version: u32, rows: Vec<(String, Vec<u8>)>) {
    let mut image = b"MKPIDB01".to_vec();
    image.extend(version.to_be_bytes());
    if version == 2 {
        image.extend(6u64.to_be_bytes());
        image.extend(3u64.to_be_bytes());
    }
    image.extend((rows.len() as u32).to_be_bytes());
    for (key, value) in rows {
        for field in [key.into_bytes(), value] {
            image.extend((field.len() as u32).to_be_bytes());
            image.extend_from_slice(&field);
        }
    }
    image.extend(sha256_hash(&image));
    save(fs, "kv", &image);
}

fn log(fs: &Fs, generation: u64, base: u64, edits: &[(&str, Option<&[u8]>)]) {
    let mut data = b"MKPIDBL1".to_vec();
    data.extend(generation.to_be_bytes());
    data.extend(base.to_be_bytes());
    data.extend(sha256_hash(&data));
    let mut body = (edits.len() as u32).to_le_bytes().to_vec();
    for &(key, value) in edits {
        body.push(value.is_some() as u8);
        for bytes in std::iter::once(key.as_bytes()).chain(value) {
            body.extend((bytes.len() as u32).to_le_bytes());
            body.extend_from_slice(bytes);
        }
    }
    let mut check = generation.to_be_bytes().to_vec();
    check.extend((base + 1).to_be_bytes());
    check.extend(sha256_hash(&body));
    data.extend((body.len() as u64).to_be_bytes());
    data.extend((base + 1).to_be_bytes());
    data.extend(sha256_hash(&check));
    data.extend(body);
    save(fs, &format!("{generation}.log"), &data);
}

fn old_metadata() -> Vec<u8> {
    let mut old = b"IDBM01\x01\0\0\0A".to_vec();
    old.extend(1u64.to_le_bytes());
    old.extend(1u64.to_le_bytes());
    old.extend(0u32.to_le_bytes());
    old
}

const BLOB_SIZE: usize = (16 << 10) + 1;

fn legacy() -> Fs {
    let fs = Arc::new(FaultInjectingFs::new());
    let mut meta = DbMetadata::new(IdbName(vec![0xd800]));
    meta.version = 2;
    meta.next_store_id = 2;
    let mut store = StoreMeta::new(1, None, false);
    store.next_index_id = 2;
    store.indexes.insert("i".into(), IndexMeta {
        id: 1, key_path: KeyPath::Single("size".into()), unique: true, multi_entry: false,
    });
    meta.stores.insert("s".into(), store);
    snapshot(&fs, 2, vec![
        ("m/41".into(), old_metadata()),
        ("m/ff00d8".into(), encode_metadata(&meta).unwrap()),
        ("m/42".into(), old_metadata()),
    ]);
    let pk = hex(&encode_key(&IdbKey::Number(1.0)));
    let ik = hex(&encode_key(&IdbKey::Number(BLOB_SIZE as f64)));
    let mut blob = b"IDBV01\x07\0\0\0\0\x01\0\0\0\x0a\0\0\0\0".to_vec();
    blob.extend((BLOB_SIZE as u32).to_le_bytes());
    blob.extend(vec![0xa7; BLOB_SIZE]);
    blob.extend([0; 9]);
    log(&fs, 8, 3, &[("m/42", None), (&format!("d/ff00d8/1/{pk}"), Some(&blob))]);
    log(&fs, 11, 4, &[(&format!("i/ff00d8/1/1/{ik}/{pk}"), Some(&[]))]);
    fs
}

fn open(fs: &Fs, legacy: &Fs) -> IdbEngine {
    IdbEngine::with_filesystem(fs.clone(), Some(legacy.clone()), IdbLimits::default(), Default::default()).unwrap()
}

fn verify(fs: &Fs, source: &Fs) {
    let engine = open(fs, source);
    let name = IdbName(vec![0xd800]);
    assert_eq!(engine.databases(&site()).unwrap(), [("A".into(), 1), (name.clone(), 2)]);
    let ticket = engine.open(&site(), name, None).unwrap();
    let OpenResult::Opened { connection, .. } = engine.poll_open(ticket).unwrap() else { panic!("missing DB") };
    let ticket = engine.queue_transaction(connection, vec!["s".into()], TxMode::ReadOnly).unwrap();
    let tx = engine.poll_transaction(ticket).unwrap().unwrap();
    let store = engine.store(&site()).unwrap();
    let kv = store.as_ref();
    let index = IdbKeyRange::only(IdbKey::Number(BLOB_SIZE as f64));
    assert_eq!(tx.count(kv, "s", Some("i"), Some(&index)), Ok(1));
    let value = tx.get(kv, "s", &IdbKeyRange::only(IdbKey::Number(1.0))).unwrap().unwrap();
    assert!(matches!(&value.nodes[..], [IdbNode::Blob { bytes, .. }] if bytes == &vec![0xa7; BLOB_SIZE]));
    let root = Profile::origin_path(site().to_string().as_bytes());
    assert_eq!(fs.open_read_only(&format!("{root}/.v3")).unwrap().len().unwrap(), 32);
    assert_eq!(fs.list_dir(&format!("{root}/b")).unwrap().len(), 1);
    assert_eq!(source.list_dir("").unwrap(), [path("lock")]);
    assert!(fs.events().iter().all(|e| e.path.len() <= 80 && e.target.as_ref().is_none_or(|s| s.len() <= 80)));
}

#[test]
fn series11_crashes_across_database_promotion_and_origin_marker() {
    let fixture = legacy();
    for caps in [FsCaps::default(), FsCaps::windows(), FsCaps::makepad_store()] {
        let fresh = || (Arc::new(FaultInjectingFs::with_caps(caps, 111)), Arc::new(fixture.power_cut()));
        let (fs, source) = fresh();
        verify(&fs, &source);
        let trace = fs.events();
        let posix = caps.namespace_durability == NamespaceDurability::PosixDirSync;
        let published = trace.iter().position(|event| {
            if posix {
                event.op == Op::RenameDir && event.target.as_ref().is_some_and(|s| s.starts_with("o/"))
            } else {
                event.op == Op::RenameFile && event.path.ends_with("/.v3.tmp")
            }
        }).unwrap();
        let durable = trace.iter().enumerate().skip(published + 1).find(|(_, event)| {
            if posix { event.op == Op::SyncDir && event.path == "o" }
            else { event.op == Op::Sync && event.path.ends_with("/.v3") }
        }).unwrap().0;
        let mut interrupted = 0;
        for (i, event) in trace[..=durable].iter().enumerate() {
            if event.path.starts_with("p/r_") { continue; }
            if !matches!(event.op, Op::RenameDir | Op::RenameFile | Op::Sync | Op::Write)
                && !(event.op == Op::SyncDir && (i > published || event.path.ends_with("/d"))) {
                continue;
            }
            let skip = trace[..i].iter().filter(|e| e.op == event.op).count();
            let (fs, source) = fresh();
            fs.inject(event.op, "", skip, Fault::Eio);
            assert!(open(&fs, &source).databases(&site()).is_err(), "missed {event:?}");
            for ext in ["kv", "8.log", "11.log"] {
                assert!(source.open_read_only(&path(ext)).is_ok());
            }
            // Windows guarantees process-crash recovery only. Its safe file
            // barriers do not imply power-loss ordering of directory names.
            if caps.namespace_durability == NamespaceDurability::WindowsWriteThrough {
                verify(&fs, &source);
            } else {
                verify(&Arc::new(fs.power_cut()), &Arc::new(source.power_cut()));
            }
            interrupted += 1;
        }
        assert!(interrupted >= 8);

        // The marker is durable, and the first log is gone. Replaying what
        // remains would leave a hole in the sequence.
        let (fs, source) = fresh();
        source.inject(Op::RemoveFile, "", 1, Fault::Eio);
        assert!(open(&fs, &source).databases(&site()).is_err());
        assert!(source.open_read_only(&path("8.log")).is_err());
        assert!(source.open_read_only(&path("11.log")).is_ok());
        source.sync_dir("").unwrap();
        if caps.namespace_durability == NamespaceDurability::WindowsWriteThrough {
            verify(&fs, &source);
        } else {
            verify(&Arc::new(fs.power_cut()), &Arc::new(source.power_cut()));
        }
    }
}

#[test]
fn series11_empty_listing_ambiguous_live_origin_and_interrupted_import_without_source() {
    let fs = Arc::new(FaultInjectingFs::new());
    let empty = Arc::new(FaultInjectingFs::new());
    assert!(open(&fs, &empty).databases(&site()).unwrap().is_empty());
    verify(&fs, &legacy());

    let fs = Arc::new(FaultInjectingFs::new());
    {
        let engine = open(&fs, &empty);
        let ticket = engine.open(&site(), "live", None).unwrap();
        let OpenResult::Upgrade { tx, .. } = engine.poll_open(ticket).unwrap() else { panic!("new DB") };
        tx.commit(engine.store(&site()).unwrap().as_ref(), engine.limits.quota_bytes).unwrap();
    }
    let source = legacy();
    assert!(open(&fs, &source).databases(&site()).is_err());
    assert!(source.open_read_only(&path("kv")).is_ok());
    assert_eq!(open(&fs, &empty).databases(&site()).unwrap(), [("live".into(), 1)]);

    let fs = Arc::new(FaultInjectingFs::with_caps(FsCaps::makepad_store(), 111));
    fs.inject(Op::RenameFile, ".v3.tmp", 0, Fault::Eio);
    assert!(open(&fs, &source).databases(&site()).is_err());
    let engine = IdbEngine::with_filesystem(fs.clone(), None, IdbLimits::default(), Default::default()).unwrap();
    assert!(engine.databases(&site()).is_err());
    drop(engine);
    verify(&fs, &source);
}

#[test]
fn series11_log_only_nonzero_generation_lock_and_invalid_sources() {
    let fs = Arc::new(FaultInjectingFs::new());
    let source = Arc::new(FaultInjectingFs::new());
    log(&source, 42, 0, &[("m/41", Some(&old_metadata()))]);
    let lock = source.try_lock_exclusive(&path("lock")).unwrap();
    assert!(open(&fs, &source).databases(&site()).is_err());
    drop(lock);
    assert_eq!(open(&fs, &source).databases(&site()).unwrap(), [("A".into(), 1)]);

    for ext in ["kv", "8.log", "11.log"] {
        let source = legacy();
        let fs = Arc::new(FaultInjectingFs::new());
        let file = source.open_page_file(&path(ext), false).unwrap();
        let end = file.len().unwrap() - 1;
        let mut last = [0];
        file.read_exact_at(&mut last, end).unwrap();
        file.write_all_at(&[last[0] ^ 1], end).unwrap();
        assert!(open(&fs, &source).databases(&site()).is_err());
        assert!(fs.list_dir("o").unwrap().is_empty());
        for original in ["kv", "8.log", "11.log"] {
            assert!(source.open_read_only(&path(original)).is_ok());
        }
    }
}

#[test]
fn series11_v1_snapshot_with_escaped_binary_key_larger_than_sixteen_mib() {
    let fs = Arc::new(FaultInjectingFs::new());
    fs.trace(false);
    let source = Arc::new(FaultInjectingFs::new());
    let mut meta = DbMetadata::new("A".into());
    meta.version = 1;
    meta.next_store_id = 2;
    meta.stores.insert("s".into(), StoreMeta::new(1, None, false));
    const SIZE: usize = 9 << 20;
    let key = format!("d/41/1/40{}0000", "00ff".repeat(SIZE));
    snapshot(&source, 1, vec![
        (key, b"IDBV01\x01\0\0\0\0".to_vec()),
        ("m/41".into(), encode_metadata(&meta).unwrap()),
    ]);
    let budget = Arc::new(ProfilePageBudget::new(1 << 20, 1 << 20));
    let config = ProfileConfig { page_budget: budget.clone() };
    let engine = IdbEngine::with_filesystem(fs.clone(), Some(source), IdbLimits::default(), config).unwrap();
    let ticket = engine.open(&site(), "A", None).unwrap();
    let OpenResult::Opened { connection, .. } = engine.poll_open(ticket).unwrap() else { panic!("missing DB") };
    let ticket = engine.queue_transaction(connection, vec!["s".into()], TxMode::ReadOnly).unwrap();
    let tx = engine.poll_transaction(ticket).unwrap().unwrap();
    let store = engine.store(&site()).unwrap();
    let pk = IdbKeyRange::only(IdbKey::Binary(vec![0; SIZE]));
    assert_eq!(tx.get(store.as_ref(), "s", &pk), Ok(Some(IdbAtom::Null.into())));
    assert!(budget.evictions() > 0 && budget.peak_cache_bytes() <= 1 << 20);
    assert!(budget.peak_dirty_bytes() > 0 && budget.peak_dirty_bytes() <= 1 << 20);
    assert_eq!(budget.dirty_bytes(), 0);
    assert!(fs.list_dir("p").unwrap().is_empty());
}
