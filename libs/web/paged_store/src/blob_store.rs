//! Immutable sidecars live outside the database directory. The tree owns the
//! durable reference count. Pins, staging reservations and in-flight unlinks
//! are process-local and scoped to one database incarnation.

use crate::{
    base32, btree::{self, Pages}, format::{check, get64, put64}, fs::{PageFile, StorageFs}, hash,
    PagedDb, Profile, ReadSnapshot, Result, StoreError, WriteTx,
};
use makepad_core_util::sha256::Sha256;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io::{self, Read},
    sync::{Arc, Condvar, Mutex},
};

pub type BlobId = [u8; 32];

const LIVE: u8 = 0xfe;
const DEAD: u8 = 0xff;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlobInfo {
    pub refcount: u64,
    pub byte_len: u64,
}

impl BlobInfo {
    fn decode(value: &[u8]) -> Result<Self> {
        check(value.len() == 16, "blob record size")?;
        let refcount = get64(value, 0);
        check(refcount != 0, "zero live blob count")?;
        Ok(Self { refcount, byte_len: get64(value, 8) })
    }

    fn put(self, tx: &mut WriteTx<'_>, id: BlobId) -> Result<()> {
        let mut value = [0; 16];
        put64(&mut value, 0, self.refcount);
        put64(&mut value, 8, self.byte_len);
        btree::put(tx, &key(LIVE, id), &value)
    }
}

fn key(prefix: u8, id: BlobId) -> [u8; 33] {
    let mut key = [prefix; 33];
    key[1..].copy_from_slice(&id);
    key
}

pub(super) fn info(tree: &impl Pages, id: BlobId) -> Result<Option<BlobInfo>> {
    btree::get(tree, &key(LIVE, id))?.as_deref().map(BlobInfo::decode).transpose()
}

fn freed_in(value: &[u8], tx_id: u64) -> Result<u64> {
    let bytes = value.try_into().map_err(|_| StoreError::Corrupt("blob tombstone size"))?;
    let freed = u64::from_le_bytes(bytes);
    check((1..=tx_id).contains(&freed), "blob tombstone transaction")?;
    Ok(freed)
}

fn name(tag: &str, id: &BlobId) -> String {
    format!("{tag}_{}", base32(&id[..16]))
}

fn path(db: &PagedDb, id: &BlobId) -> String {
    format!("{}/b/{}", db.origin, name(&db.tag, id))
}

fn payload_chunks(len: u64, mut visit: impl FnMut(&mut [u8], u64) -> io::Result<()>) -> io::Result<()> {
    let mut buf = [0; 16384];
    let mut offset = 0;
    while offset < len {
        let n = (len - offset).min(buf.len() as u64) as usize;
        visit(&mut buf[..n], offset)?;
        offset += n as u64;
    }
    Ok(())
}

fn check_file(file: &dyn PageFile, id: BlobId, len: u64) -> Result<()> {
    check(file.len()? == len, "blob length")?;
    let mut sha = Sha256::new();
    payload_chunks(len, |buf, offset| {
        file.read_exact_at(buf, offset)?;
        sha.update(buf);
        Ok(())
    })?;
    check(sha.finish() == id, "blob digest")
}

fn write_payload(file: Arc<dyn PageFile>, id: BlobId, len: u64, mut src: impl Read) -> Result<()> {
    file.set_len(0)?;
    payload_chunks(len, |buf, offset| {
        src.read_exact(buf)?;
        file.write_all_at(buf, offset)
    })?;
    check_file(file.as_ref(), id, len)?;
    file.durable_sync()?;
    Ok(())
}

#[derive(Default)]
struct Lifecycle {
    staged: HashMap<BlobId, usize>,
    pins: HashMap<BlobId, usize>,
    verified: HashMap<BlobId, u64>,
    unlinking: HashSet<BlobId>,
    pending: BTreeSet<BlobId>,
}

#[derive(Default)]
pub(crate) struct BlobState {
    lifecycle: Mutex<Lifecycle>,
    unlinked: Condvar,
    wake: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl BlobState {
    pub(crate) fn notify(&self) {
        let callback = self.wake.lock().unwrap().clone();
        if let Some(wake) = callback { wake(); }
    }
}

fn decrement(counts: &mut HashMap<BlobId, usize>, id: &BlobId) -> bool {
    let refs = counts.get_mut(id).expect("unbalanced blob reservation");
    *refs -= 1;
    if *refs == 0 {
        counts.remove(id);
        true
    } else {
        false
    }
}

pub(crate) fn release(db: &PagedDb, ids: &[BlobId]) {
    if ids.is_empty() {
        return;
    }
    let mut state = db.blobs.lifecycle.lock().unwrap();
    for id in ids {
        if decrement(&mut state.staged, id) {
            state.pending.insert(*id);
        }
    }
}

struct Backing {
    file: Arc<dyn PageFile>,
    state: Arc<BlobState>,
    _profile: Arc<Profile>,
    uuid: [u8; 16],
    id: BlobId,
    len: u64,
}

impl Drop for Backing {
    fn drop(&mut self) {
        let mut state = self.state.lifecycle.lock().unwrap();
        if decrement(&mut state.pins, &self.id) {
            let deferred = !state.pending.insert(self.id);
            drop(state);
            if deferred { self.state.notify(); }
        }
    }
}

/// A verified immutable file handle. Acquisition on the storage worker checks
/// the length and SHA-256 digest in bounded space. Clones share the file and a
/// single registration, even across transaction abort and database deletion.
/// Subsequent reads are positional and perform I/O only for the requested bytes.
#[derive(Clone)]
pub struct BlobPin(Arc<Backing>);

impl BlobPin {
    pub(super) fn open(db: &PagedDb, id: BlobId, info: Option<BlobInfo>) -> Result<Self> {
        let len = info.ok_or(StoreError::Invalid("blob is not live"))?.byte_len;
        // A registered snapshot or active writer protects the file until the
        // new pin takes over, so digest verification needs no lifecycle lock.
        let file = db.fs.open_read_only(&path(db, &id))?;
        check_file(file.as_ref(), id, len)?;
        let mut state = db.blobs.lifecycle.lock().unwrap();
        if state.unlinking.contains(&id) {
            return Err(StoreError::Busy);
        }
        *state.pins.entry(id).or_default() += 1;
        Ok(Self(Arc::new(Backing {
            file,
            state: db.blobs.clone(),
            _profile: db.profile.clone(),
            uuid: db.uuid,
            id,
            len,
        })))
    }

    pub fn id(&self) -> BlobId {
        self.0.id
    }

    pub fn db_uuid(&self) -> [u8; 16] {
        self.0.uuid
    }

    pub fn byte_len(&self) -> u64 {
        self.0.len
    }

    pub fn len(&self) -> u64 {
        self.byte_len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read up to the end of the pinned payload, leaving any unused suffix of
    /// `dst` untouched. At or beyond EOF this returns zero without doing I/O.
    /// A short physical read within the recorded length is an error.
    pub fn read_at(&self, offset: u64, dst: &mut [u8]) -> Result<usize> {
        let n = self.len().saturating_sub(offset).min(dst.len() as u64) as usize;
        if n != 0 {
            self.0.file.read_exact_at(&mut dst[..n], offset)?;
        }
        Ok(n)
    }

    /// An independent cursor for a storage worker. The reader owns its pin
    /// and can outlive both this handle and the originating transaction.
    pub fn open_reader(&self) -> impl Read + Send + 'static {
        BlobReader { pin: self.clone(), offset: 0 }
    }

    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        if offset.checked_add(buf.len() as u64).is_none_or(|end| end > self.0.len) {
            return Err(StoreError::Invalid("blob read past end"));
        }
        self.0.file.read_exact_at(buf, offset)?;
        Ok(())
    }
}

struct BlobReader {
    pin: BlobPin,
    offset: u64,
}

impl Read for BlobReader {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let n = self.pin.read_at(self.offset, dst).map_err(|error| match error {
            StoreError::Io(e) => e,
            other => io::Error::other(other),
        })?;
        self.offset += n as u64;
        Ok(n)
    }
}

/// Broker leases participate in exactly the same lifetime accounting as pins.
/// A broker drops its copy on peer disconnect.
pub type BlobLease = BlobPin;

impl ReadSnapshot {
    /// Number of distinct live digests, including zero-length payloads.
    pub fn live_blob_count(&self) -> Result<u64> {
        let mut count = 0;
        entries(self, LIVE, |_, _| { count += 1; Ok(()) })?;
        Ok(count)
    }
}

impl WriteTx<'_> {
    // Worker-only. A GC operation that has passed the eligibility check owns
    // this name until the filesystem call returns, including on failure.
    fn reserve_blob(&mut self, id: BlobId) -> Option<u64> {
        let blobs = &self.db.blobs;
        let guard = blobs.lifecycle.lock().unwrap();
        let mut state = blobs.unlinked.wait_while(guard, |s| s.unlinking.contains(&id)).unwrap();
        *state.staged.entry(id).or_default() += 1;
        self.staged_blobs.push(id);
        state.verified.get(&id).copied()
    }

    fn install_blob(&mut self, id: BlobId, len: u64, source: Option<impl Read>) -> Result<()> {
        let fs = &self.db.fs;
        let dir = format!("{}/b", self.db.origin);
        let target = path(&self.db, &id);
        match fs.open_page_file(&target, false) {
            Ok(existing) => {
                // A previous rename may have succeeded before sync_dir failed.
                check_file(existing.as_ref(), id, len)?;
                existing.durable_sync()?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let src = source.ok_or(StoreError::Corrupt("missing live blob"))?;
                let seq = self.blob_seq;
                self.blob_seq = seq.checked_add(1).ok_or(StoreError::Overflow)?;
                let tmp = format!("{dir}/t.{}.{:x}.{seq:x}", self.db.tag, self.meta.tx_id);
                let file = fs.create_staged(&tmp, &target)?;
                let install = write_payload(file, id, len, src)
                    .and_then(|()| fs.rename_file(&tmp, &target).map_err(Into::into));
                if let Err(e) = install {
                    if let Err(cleanup) = fs.remove_file(&tmp) {
                        if cleanup.kind() != io::ErrorKind::NotFound {
                            eprintln!("blob temp cleanup deferred: {cleanup}");
                        }
                    }
                    return Err(e);
                }
            }
            Err(e) => return Err(e.into()),
        }
        if let Err(e) = fs.sync_dir(&dir) {
            self.db.blobs.lifecycle.lock().unwrap().pending.insert(id);
            return Err(e.into());
        }
        self.db.blobs.lifecycle.lock().unwrap().verified.insert(id, len);
        Ok(())
    }

    /// Durably install the payload and add one logical reference. Additional
    /// aliases encoded as separate references can use `inc_blob_ref`.
    pub fn stage_blob(&mut self, payload: &[u8]) -> Result<BlobId> {
        let id = hash(&[payload]);
        self.stage_blob_from(id, payload.len() as u64, payload)?;
        Ok(id)
    }

    /// Install a known digest from a stream. Reads exactly `byte_len` bytes
    /// when a new file is needed. A deduplicated hit leaves the stream alone.
    pub fn stage_blob_from(&mut self, id: BlobId, byte_len: u64, source: impl Read) -> Result<()> {
        self.add_ref(id, Some((byte_len, source)))
    }

    /// Add a reference to a blob already present in this transaction's tree.
    pub fn inc_blob_ref(&mut self, id: BlobId) -> Result<()> {
        self.add_ref(id, None::<(u64, io::Empty)>)
    }

    fn add_ref(&mut self, id: BlobId, payload: Option<(u64, impl Read)>) -> Result<()> {
        self.statement(|tx| {
            let existing = tx.blob_info(id)?;
            let (byte_len, source) = match payload {
                Some((len, src)) => (len, Some(src)),
                None => (existing.ok_or(StoreError::Invalid("blob is not live"))?.byte_len, None),
            };
            let result = match tx.reserve_blob(id) {
                Some(len) if len == byte_len => Ok(()),
                Some(_) => Err(StoreError::Invalid("inconsistent blob length")),
                None => tx.install_blob(id, byte_len, source),
            };
            if let Err(e) = result {
                // A failed adoption does not prove ownership of the truncated
                // filename. Only a verified digest may enter the unlink queue.
                tx.staged_blobs.pop();
                decrement(&mut tx.db.blobs.lifecycle.lock().unwrap().staged, &id);
                return Err(e);
            }
            let mut record = existing.unwrap_or(BlobInfo { refcount: 0, byte_len });
            check(record.byte_len == byte_len, "inconsistent live blob length")?;
            if record.refcount == 0 {
                btree::delete(tx, &key(DEAD, id))?;
                tx.meta.live_blob_bytes = tx.meta.live_blob_bytes.checked_add(byte_len)
                    .ok_or(StoreError::Overflow)?;
            }
            record.refcount = record.refcount.checked_add(1).ok_or(StoreError::Overflow)?;
            record.put(tx, id)
        })
    }

    pub fn dec_blob_ref(&mut self, id: BlobId) -> Result<()> {
        self.statement(|tx| {
            let mut record = tx.blob_info(id)?.ok_or(StoreError::Invalid("blob is not live"))?;
            record.refcount -= 1;
            if record.refcount != 0 {
                return record.put(tx, id);
            }
            // Enqueue on publication or rollback, never halfway through a
            // statement where the committed tree can still be the old one.
            tx.reserve_blob(id);
            let freed = tx.meta.tx_id.to_le_bytes();
            btree::delete(tx, &key(LIVE, id))?;
            btree::put(tx, &key(DEAD, id), &freed)?;
            tx.meta.live_blob_bytes = tx.meta.live_blob_bytes.checked_sub(record.byte_len)
                .ok_or(StoreError::Corrupt("live blob byte count"))?;
            Ok(())
        })
    }
}

impl PagedDb {
    /// Wake the embedding maintenance queue when a deferred deletion loses
    /// its last pin or reader. The callback must not perform filesystem I/O.
    pub fn on_reclaim(&self, wake: impl Fn(Option<PagedDb>) + Send + Sync + 'static) {
        let db = Arc::downgrade(&self.0);
        *self.blobs.wake.lock().unwrap() = Some(Arc::new(move || {
            wake(db.upgrade().filter(|db| !db.coord.lock().unwrap().deleted).map(PagedDb));
        }));
    }

    /// A maintenance worker can drain this incarnation's candidate queue after
    /// checkpoint, reader release, pin release or transaction completion.
    pub fn blob_gc_pending(&self) -> bool {
        !self.blobs.lifecycle.lock().unwrap().pending.is_empty()
    }

    /// Recheck each candidate against a registered view. A concurrent publish
    /// invalidates the view and leaves remaining candidates for the next pass.
    pub fn collect_blobs(&self) -> Result<usize> {
        use std::ops::Bound::{Excluded, Unbounded};
        let _maintenance = self.maintenance.lock().unwrap();
        let snapshot = self.snapshot()?;
        let mut removed = 0;
        let mut lower = Unbounded;
        loop {
            let Some(id) = self.blobs.lifecycle.lock().unwrap().pending
                .range((lower, Unbounded)).next().copied() else { break };
            lower = Excluded(id);
            let live = snapshot.blob_info(id)?.is_some();
            let freed = btree::get(&snapshot, &key(DEAD, id))?.as_deref()
                .map(|v| freed_in(v, snapshot.tx_id())).transpose()?;
            check(!live || freed.is_none(), "live blob tombstoned")?;
            {
                let coord = self.coord.lock().unwrap();
                coord.available()?;
                if coord.published.meta.tx_id != snapshot.tx_id() {
                    break;
                }
                let mut state = self.blobs.lifecycle.lock().unwrap();
                if state.staged.contains_key(&id) || state.pins.contains_key(&id) {
                    continue;
                }
                if live {
                    state.pending.remove(&id);
                    continue;
                }
                // A missing tombstone is an aborted installation. A committed
                // deletion must outlive both its readers and the old anchor.
                if freed.is_some_and(|tx| tx > coord.anchor_tx_id || tx > coord.min_reader()) {
                    continue;
                }
                state.verified.remove(&id);
                state.unlinking.insert(id);
            }
            let result = self.fs.remove_file(&path(self, &id));
            let mut state = self.blobs.lifecycle.lock().unwrap();
            state.unlinking.remove(&id);
            self.blobs.unlinked.notify_all();
            match result {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            state.pending.remove(&id);
        }
        Ok(removed)
    }
}

fn entries(
    snapshot: &ReadSnapshot, prefix: u8, mut visit: impl FnMut(BlobId, &[u8]) -> Result<()>,
) -> Result<()> {
    let mut lower = vec![prefix];
    while let Some((k, v)) = btree::seek(snapshot, &lower, true, lower.len() == 1)? {
        if k.first() != Some(&prefix) {
            break;
        }
        let id = k[1..].try_into().map_err(|_| StoreError::Corrupt("blob key size"))?;
        visit(id, &v)?;
        lower = k;
    }
    Ok(())
}

pub(crate) fn verify(snapshot: &ReadSnapshot) -> Result<u64> {
    let db = &snapshot.db;
    let mut bytes = 0u64;
    entries(snapshot, LIVE, |id, value| {
        let record = BlobInfo::decode(value)?;
        let file = db.fs.open_read_only(&path(db, &id))?;
        check_file(file.as_ref(), id, record.byte_len)?;
        bytes = bytes.checked_add(record.byte_len).ok_or(StoreError::Overflow)?;
        Ok(())
    })?;
    entries(snapshot, DEAD, |id, value| {
        freed_in(value, snapshot.tx_id())?;
        check(snapshot.blob_info(id)?.is_none(), "live blob tombstoned")
    })?;
    Ok(bytes)
}

// Called only at exclusive open or after all readers of a deleted database
// have gone. Existing pins may drain while we work, but none can be added.
fn candidates(
    fs: &dyn StorageFs, dir: &str, tag: &str, blobs: Option<&BlobState>,
) -> Result<(BTreeSet<String>, bool)> {
    let prefix = format!("{tag}_");
    let tmp = format!("t.{tag}.");
    let mut files: BTreeSet<_> = fs.list_dir(dir)?.into_iter()
        .filter(|s| s.starts_with(&prefix) || s.starts_with(&tmp)).collect();
    let mut pinned = false;
    if let Some(blobs) = blobs {
        let mut state = blobs.lifecycle.lock().unwrap();
        if !state.staged.is_empty() || !state.unlinking.is_empty() {
            return Err(StoreError::Busy);
        }
        state.verified.clear();
        pinned = !state.pins.is_empty();
        let Lifecycle { pins, pending, .. } = &mut *state;
        for id in pins.keys() {
            pending.insert(*id);
            files.remove(&name(tag, id));
        }
    }
    Ok((files, pinned))
}

fn remove_and_sync(fs: &dyn StorageFs, dir: &str, files: impl IntoIterator<Item = String>) -> Result<()> {
    for entry in files {
        fs.remove_file(&format!("{dir}/{entry}"))?;
    }
    fs.sync_dir(dir)?;
    Ok(())
}

/// Exclusive open only. Syncing the recovered frontier first prevents a
/// power loss from rolling back a deletion after the bytes were discarded.
pub(crate) fn sweep(db: &PagedDb) -> Result<()> {
    let snapshot = db.snapshot()?;
    if db.coord.lock().unwrap().durable_tx_id < snapshot.tx_id() {
        return Err(StoreError::Busy);
    }
    let dir = format!("{}/b", db.origin);
    let (mut files, _) = candidates(db.fs.as_ref(), &dir, &db.tag, Some(&db.blobs))?;
    if files.is_empty() {
        return Ok(());
    }
    entries(&snapshot, LIVE, |id, value| {
        BlobInfo::decode(value)?;
        files.remove(&name(&db.tag, &id));
        Ok(())
    })?;
    if !files.is_empty() {
        remove_and_sync(db.fs.as_ref(), &dir, files)?;
    }
    Ok(())
}

/// The directory itself is the durable deletion marker. Preserve it until
/// every file in this incarnation is gone, including abort-only sidecars.
pub(crate) fn reap(
    fs: &dyn StorageFs, origin: &str, tag: &str, state: Option<&BlobState>,
) -> Result<bool> {
    let trash = format!("{origin}/x");
    let marker = format!("{trash}/{tag}");
    let dir = format!("{origin}/b");
    let (files, pinned) = candidates(fs, &dir, tag, state)?;
    match fs.list_dir(&marker) {
        Ok(entries) => remove_and_sync(fs, &marker, entries)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A retry after remove_dir succeeded and syncing its parent failed.
            fs.sync_dir(&trash)?;
            return Ok(true);
        }
        Err(e) => return Err(e.into()),
    }
    remove_and_sync(fs, &dir, files)?;
    if pinned {
        return Ok(false);
    }
    fs.remove_dir(&marker)?;
    fs.sync_dir(&trash)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Durability::Strict, FaultInjectingFs, Op};

    #[test]
    fn series8_unlink_invalidates_verified_entry_before_releasing_lifecycle_lock() -> Result<()> {
        let fs = Arc::new(FaultInjectingFs::new());
        let owner = Profile::open(fs.clone())?;
        let db = owner.create(b"site", b"store", Config::default(), |_| Ok(()))?;
        let mut tx = db.write()?;
        let id = tx.stage_blob(&[0x5d; 32779])?;
        tx.abort();
        let blobs = db.blobs.clone();
        assert!(blobs.lifecycle.lock().unwrap().verified.contains_key(&id));
        fs.on_nth(Op::RemoveFile, "/b/", 0, move || {
            let guard = blobs.lifecycle.try_lock().unwrap();
            assert!(guard.unlinking.contains(&id));
            assert!(!guard.verified.contains_key(&id));
            assert!(!guard.staged.contains_key(&id));
        });
        assert_eq!(db.collect_blobs()?, 1);
        assert!(db.blobs.lifecycle.lock().unwrap().unlinking.is_empty());
        let mut tx = db.write()?;
        assert_eq!(tx.stage_blob(&[0x5d; 32779])?, id);
        tx.commit(Strict)?;
        db.verify()?;
        Ok(())
    }
}
