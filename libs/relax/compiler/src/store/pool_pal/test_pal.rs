//! Host-side stand-in for the store shim. Files, mapping, generation
//! staging, lease lifetimes and the writer are the resident implementations.
use super::*;
use relax_pool_wire::{Digest32, FileId16, GenTuple, NeverCancel};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

const CLOCK: u64 = 7;
/// PAL v23's `PAL_STAGE_STREAMS`.
const STREAMS: usize = 8;
const BLOCK: u64 = 4096;

struct Kernel {
    selected: Option<[u8; SELECTOR_LEN]>,
    holds: BTreeMap<u64, (u32, Vec<u8>)>,
    next: u64,
    streams: BTreeMap<u64, Stream>,
    /// The length of every stream write, in order.
    writes: Vec<usize>,
}

/// An open `store_stage_*` stream: its bytes reach a file of their own, which becomes the key
/// at commit unless the key appeared meanwhile.
struct Stream {
    key: Vec<u8>,
    len: u64,
    written: u64,
    part: PathBuf,
    file: fs::File,
}

static KERNEL: std::sync::Mutex<Kernel> = std::sync::Mutex::new(Kernel {
    selected: None, holds: BTreeMap::new(), next: 1, streams: BTreeMap::new(), writes: Vec::new(),
});

pub(crate) fn test_publisher(root: &Path) -> (Arc<PoolPublisher<PoolStore>>, u64) {
    let store = open(root);
    (Arc::new(PoolPublisher::new(store)), CLOCK)
}

fn open(root: &Path) -> PoolStore {
    let layout = PoolLayout::new(root);
    for kind in [PoolFileKind::Pack, PoolFileKind::Index] { fs::create_dir_all(layout.kind_dir(kind)).unwrap(); }
    PoolStore { layout, open: Mutex::default() }
}

pub(super) unsafe fn __mkp_store_hold(kind: u32, _: *const u8, _: usize, key: *const u8, len: usize, out: *mut HoldResult) -> i32 {
    let mut k = KERNEL.lock().unwrap();
    // SAFETY: hold supplies a live key slice and writable result for this call.
    let (key, out) = unsafe { (std::slice::from_raw_parts(key, len), &mut *out) };
    if kind == LEASE && k.selected.is_none() { return -2; }
    if let Some(selected) = k.selected {
        out.selector = selected;
        out.len = SELECTOR_LEN as u32;
    }
    out.handle = k.next;
    k.next += 1;
    k.holds.insert(out.handle, (kind, if kind == LEASE { out.selector.to_vec() } else { key.to_vec() }));
    0
}

pub(super) unsafe fn __mkp_store_release(handle: u64) -> i32 {
    assert!(KERNEL.lock().unwrap().holds.remove(&handle).is_some());
    0
}

pub(super) unsafe fn __mkp_store_list_holds(_: *const u8, _: usize, out: *mut u8, cap: usize) -> i64 {
    let mut bytes = Vec::new();
    for (kind, data) in KERNEL.lock().unwrap().holds.values() {
        if *kind == COLLECT { continue; }
        bytes.extend([*kind as u8, data.len().try_into().unwrap()]);
        bytes.extend(data);
    }
    if bytes.len() <= cap {
        // SAFETY: the caller provided cap writable bytes, separate from the local buffer.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len()); }
    }
    bytes.len() as i64
}

pub(super) unsafe fn __mkp_store_stage_open(key: *const u8, key_len: usize, total_len: u64, out: *mut u64) -> i32 {
    let mut k = KERNEL.lock().unwrap();
    // SAFETY: the stream supplies a live path and handle slot for this call.
    let (key, out) = unsafe { (std::slice::from_raw_parts(key, key_len), &mut *out) };
    assert!(k.holds.values().any(|(kind, path)| *kind == CLAIM && path == key));
    if Path::new(std::str::from_utf8(key).unwrap()).exists() { return -17; }
    if k.streams.len() == STREAMS { return -11; }
    let handle = k.next;
    k.next += 1;
    let part = std::env::temp_dir().join(format!("relax-pal-stream-{}-{handle}", crate::pack::nonce()));
    let file = fs::File::create_new(&part).unwrap();
    k.streams.insert(handle, Stream { key: key.to_vec(), len: total_len, written: 0, part, file });
    *out = handle;
    0
}

/// Holds the kernel's rules: at most `STAGE_CHUNK` a write, whole blocks until the last one,
/// nothing past the length. A refused write ends the stream.
pub(super) unsafe fn __mkp_store_stage_write(handle: u64, data: *const u8, len: usize) -> i32 {
    let mut k = KERNEL.lock().unwrap();
    // SAFETY: the stream supplies a live chunk for this call.
    let data = unsafe { std::slice::from_raw_parts(data, len) };
    k.writes.push(len);
    let Some(stream) = k.streams.get_mut(&handle) else { return -9 };
    let end = stream.written + len as u64;
    if len > STAGE_CHUNK || end > stream.len || stream.written % BLOCK != 0 || (len as u64 % BLOCK != 0 && end != stream.len) {
        let stream = k.streams.remove(&handle).unwrap();
        fs::remove_file(stream.part).unwrap();
        return -22;
    }
    stream.file.write_all(data).unwrap();
    stream.written = end;
    0
}

pub(super) unsafe fn __mkp_store_stage_close(handle: u64, commit: u32, out: *mut u64) -> i32 {
    let Some(stream) = KERNEL.lock().unwrap().streams.remove(&handle) else { return -9 };
    let status = if commit == 0 {
        0
    } else if stream.written != stream.len {
        -22
    } else {
        stream.file.sync_all().unwrap();
        match fs::hard_link(&stream.part, std::str::from_utf8(&stream.key).unwrap()) {
            Ok(()) => {
                // SAFETY: the identity slot is null or writable for this call.
                if let Some(out) = unsafe { out.as_mut() } { *out = handle; }
                0
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => -17,
            Err(e) => panic!("stream commit: {e}"),
        }
    };
    fs::remove_file(&stream.part).unwrap();
    status
}

pub(super) unsafe fn __mkp_store_collect_delete(handle: u64, key: *const u8, len: usize) -> i32 {
    let k = KERNEL.lock().unwrap();
    assert_eq!(k.holds[&handle].0, COLLECT);
    // SAFETY: the collector passes its complete file path for this call.
    let bytes = unsafe { std::slice::from_raw_parts(key, len) };
    if k.holds.values().any(|(kind, path)| *kind == CLAIM && path == bytes) { return -16; }
    fs::remove_file(std::str::from_utf8(bytes).unwrap()).unwrap();
    0
}

pub(super) unsafe fn __mkp_store_compare_publish(_: *const u8, _: usize, expected: *const u8, candidate: *const u8,
    source: u64, overlay: u64, out: *mut PublishResult) -> i32 {
    let mut k = KERNEL.lock().unwrap();
    // SAFETY: compare passes complete selectors (or a null expectation) and an exclusive output.
    let (expected, candidate, out) = unsafe {
        (expected.cast::<[u8; SELECTOR_LEN]>().as_ref(), *candidate.cast::<[u8; SELECTOR_LEN]>(), &mut *out)
    };
    if let Some(selected) = k.selected {
        out.observed = selected;
        out.len = SELECTOR_LEN as u32;
    }
    if expected != k.selected.as_ref() || source != CLOCK || overlay != 0 { return 1; }
    out.generation = SelectorV2::decode(&candidate).unwrap().current.generation;
    k.selected = Some(candidate);
    0
}

#[test]
fn pool_store_pins_mapped_files_across_fenced_publications() {
    isolated_test!(pool_store_pins_mapped_files_across_fenced_publications);
    let root = std::env::temp_dir().join(format!("relax-pal-store-{}", crate::pack::nonce()));
    let store = open(&root);
    assert!(store.paged_index());
    assert!(store.pin_generation().unwrap().is_none());
    let mut stage = store.begin_stage().unwrap();
    let file = PoolFile { kind: PoolFileKind::Index, id: FileId16([1; 16]) };
    let bytes = vec![3; 32769];
    let tuple = GenTuple { generation: 1, index_id: file.id, root_len: bytes.len() as u64,
        root_sha256: crate::cache::pool_pack::digest(&bytes) };
    let first = SelectorV2::new(tuple, None).unwrap();
    let next = first.advance(GenTuple { generation: 2, index_id: FileId16([2; 16]), ..tuple }).unwrap();
    let source = SourceFence { sequence: CLOCK, seal: Digest32([3; 32]) };
    let stop = std::sync::atomic::AtomicBool::new(true);
    assert_eq!(store.stage_immutable(&mut stage, file, &bytes, &stop), Err(PoolError::Cancelled));
    assert!(!store.layout.file(file).exists());
    assert_eq!(store.stage_immutable(&mut stage, file, &bytes, &NeverCancel), Ok(StageOutcome::Written));
    assert_eq!(store.stage_immutable(&mut stage, file, &bytes, &NeverCancel), Ok(StageOutcome::Present));
    assert_eq!(store.stage_immutable(&mut stage, file, b"different", &NeverCancel), Err(PoolError::Exists));
    assert_eq!(store.stage_immutable(&mut stage, file, &vec![9; bytes.len()], &NeverCancel), Err(PoolError::Exists));
    assert_eq!(store.compare(None, &source, 0, &first), Ok(PublishOutcome::Committed { generation: 1 }));
    let pinned = store.pin_generation().unwrap().unwrap();
    let map = store.map_file(&pinned, file).unwrap().unwrap();
    let read = store.detach(&pinned, &[file]).unwrap();
    let unchanged = Ok(PublishOutcome::Unchanged { observed: Some(first) });
    assert_eq!(store.compare(None, &source, 0, &first), unchanged);
    assert_eq!(store.compare(Some(&first), &SourceFence { sequence: CLOCK + 1, ..source }, 0, &next), unchanged);
    assert_eq!(store.compare(Some(&first), &source, 1, &next), unchanged);
    assert_eq!(store.compare(Some(&first), &source, 0, &next), Ok(PublishOutcome::Committed { generation: 2 }));
    let now = store.pin_generation().unwrap().unwrap();
    assert_eq!(now.selector(), &next);
    assert_eq!(pinned.selector(), &first);
    assert!(Arc::ptr_eq(&map, &store.map_file(&now, file).unwrap().unwrap()));
    // A concurrently staged pack is protected even when no generation
    // names it. Once its claim expires, removal invalidates the handle
    // cache while the immutable view still owns the original bytes.
    let orphan = PoolFile { kind: PoolFileKind::Pack, id: FileId16([3; 16]) };
    assert_eq!(store.stage_immutable(&mut stage, orphan, b"pack", &NeverCancel), Ok(StageOutcome::Written));
    let old = store.map_file(&pinned, orphan).unwrap().unwrap();
    let mut collector = store.begin_collect().unwrap();
    assert!(collector.scan().unwrap().claims.contains(&orphan));
    assert_eq!(collector.remove(file), Err(PoolError::Exists));
    assert_eq!(collector.remove(orphan), Err(PoolError::Exists));
    let ended = leases_ended();
    drop((stage, now, pinned));
    assert_eq!(leases_ended(), ended + 1, "a claim is no lease, and a reader still has the first one");
    let scan = collector.scan().unwrap();
    assert_eq!(scan.leases, [first]);
    assert!(scan.claims.is_empty());
    assert_eq!(collector.remove(orphan), Ok(()));
    assert_eq!(collector.read_at(orphan, 0, &mut [0]), Err(PoolError::NotFound));
    assert_eq!(old.as_ref().as_ref(), b"pack");
    drop(old);
    let mut sample = [0; 7];
    read(file, 16381, &mut sample).unwrap();
    assert_eq!(sample, [3; 7]);
    drop(read);
    assert!(collector.scan().unwrap().leases.is_empty());
    drop(collector);
    assert_eq!(leases_ended(), ended + 2);
    assert!(KERNEL.lock().unwrap().holds.is_empty());
    assert_eq!(map.as_ref().as_ref(), bytes);
    drop(map);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn pool_store_streams_a_large_page_in_bounded_chunks() {
    isolated_test!(pool_store_streams_a_large_page_in_bounded_chunks);
    use std::sync::atomic::{AtomicBool, Ordering};
    const MIB: u64 = 1 << 20;
    let root = std::env::temp_dir().join(format!("relax-pal-stream-{}", crate::pack::nonce()));
    let store = open(&root);
    let mut stage = store.begin_stage().unwrap();
    let file = PoolFile { kind: PoolFileKind::Index, id: FileId16([7; 16]) };
    let len = 64 * MIB;
    // The page is never whole anywhere: each odd-sized piece is made as it is written.
    let page = |seed: u8| move |w: &mut dyn StageWriter| -> Result<(), PoolError> {
        let mut piece = vec![0; MIB as usize + 3];
        let mut at = 0;
        while at < len {
            let n = (len - at).min(piece.len() as u64) as usize;
            piece[..n].fill(seed.wrapping_add((at / MIB) as u8));
            w.write(&piece[..n])?;
            at += n as u64;
        }
        Ok(())
    };
    assert_eq!(store.stage_page_stream(&mut stage, file, len, &mut page(1), &NeverCancel), Ok(StageOutcome::Written));
    let writes = std::mem::take(&mut KERNEL.lock().unwrap().writes);
    assert_eq!(writes, vec![STAGE_CHUNK; (len / STAGE_CHUNK as u64) as usize], "whole chunks, none larger");
    assert_eq!(fs::metadata(store.layout.file(file)).unwrap().len(), len);
    // A file already there is compared a chunk at a time, never streamed again.
    assert_eq!(store.stage_page_stream(&mut stage, file, len, &mut page(1), &NeverCancel), Ok(StageOutcome::Present));
    assert_eq!(store.stage_page_stream(&mut stage, file, len, &mut page(2), &NeverCancel), Err(PoolError::Exists));
    assert!(KERNEL.lock().unwrap().writes.is_empty());
    // A cancelled stream leaves nothing behind.
    let pack = PoolFile { kind: PoolFileKind::Pack, id: FileId16([8; 16]) };
    let stop = AtomicBool::new(false);
    let mut cancelled = |w: &mut dyn StageWriter| -> Result<(), PoolError> {
        w.write(&vec![5; STAGE_CHUNK])?;
        stop.store(true, Ordering::Relaxed);
        w.write(&vec![5; STAGE_CHUNK])
    };
    let staged = store.stage_page_stream(&mut stage, pack, 2 * STAGE_CHUNK as u64, &mut cancelled, &stop);
    assert_eq!(staged, Err(PoolError::Cancelled));
    assert!(!store.layout.file(pack).exists());
    assert!(KERNEL.lock().unwrap().streams.is_empty());
    // With every kernel stream in use, staging waits for one to end.
    let busy: Vec<_> = (0..STREAMS).map(|i| {
        let key = root.join(format!("busy{i}")).into_os_string().into_encoded_bytes();
        let (claim, _) = hold(CLAIM, &key).unwrap();
        let mut handle = 0;
        // SAFETY: the key and the handle slot live through the call.
        assert_eq!(unsafe { __mkp_store_stage_open(key.as_ptr(), key.len(), 1, &mut handle) }, 0);
        (claim, handle)
    }).collect();
    let freed = busy[0].1;
    let closer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        // SAFETY: this thread alone ends the stream; no identity is asked for.
        assert_eq!(unsafe { __mkp_store_stage_close(freed, 0, std::ptr::null_mut()) }, 0);
    });
    assert_eq!(store.stage_immutable(&mut stage, pack, b"pack", &NeverCancel), Ok(StageOutcome::Written));
    closer.join().unwrap();
    for (claim, handle) in busy.into_iter().skip(1) {
        // SAFETY: the test owns each remaining stream.
        assert_eq!(unsafe { __mkp_store_stage_close(handle, 0, std::ptr::null_mut()) }, 0);
        drop(claim);
    }
    drop(stage);
    let k = KERNEL.lock().unwrap();
    assert!(k.streams.is_empty() && k.holds.is_empty());
    drop(k);
    fs::remove_dir_all(root).unwrap();
}
