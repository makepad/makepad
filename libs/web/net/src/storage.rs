use crate::NetError;
use std::{collections::BTreeMap, sync::RwLock};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

pub use makepad_web_paged_store as paged;
pub use makepad_lock_free::{triple_buffer, Reader, Writer};
#[doc(hidden)]
pub use crate::disk_kv::read_legacy_kv;

/// One lock and one admission controller per canonical browser root. History
/// and the network backend can be constructed independently in either order.
pub fn profile(root: &Path) -> paged::Result<Arc<paged::Profile>> {
    static OPEN: LazyLock<Mutex<BTreeMap<PathBuf, Weak<paged::Profile>>>> = LazyLock::new(Mutex::default);
    let root = std::path::absolute(root)?;
    let canonical = match root.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            paged::StdFs::new(&root)?;
            root.canonicalize()?
        }
        Err(e) => return Err(e.into()),
    };
    let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(owner) = open.get(&canonical).and_then(Weak::upgrade) { return Ok(owner); }
    open.retain(|_, entry| entry.strong_count() > 0);
    let owner = paged::Profile::open(Arc::new(paged::StdFs::new(&canonical)?))?;
    open.insert(canonical, Arc::downgrade(&owner));
    Ok(owner)
}

/// Cold open on the owning worker. Only absence can bootstrap a new store.
pub fn database(profile: &Arc<paged::Profile>, origin: &[u8], name: &[u8]) -> paged::Result<paged::PagedDb> {
    let config = paged::Config::default();
    let db = match profile.open_db(origin, name, config, None) {
        Err(paged::StoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound =>
            profile.create(origin, name, config, |_| Ok(())),
        result => result,
    }?;
    // A read-only session may never reach a post-commit maintenance pass.
    maintain(&db);
    Ok(db)
}

#[derive(Clone, Debug)]
pub enum KvOp {
    Put(String, Vec<u8>),
    Delete(String),
}

pub trait KvStore: Send + Sync {
    fn get(&self, key: &str) -> Option<Vec<u8>>;
    fn put(&self, key: &str, val: &[u8]) -> Result<(), NetError> {
        self.apply_batch(&[KvOp::Put(key.into(), val.into())])
    }
    fn delete(&self, key: &str) -> Result<(), NetError> {
        self.apply_batch(&[KvOp::Delete(key.into())])
    }
    fn list_prefix(&self, prefix: &str) -> Vec<String>;
    /// Publish all operations together. On error the prior contents remain visible.
    fn apply_batch(&self, ops: &[KvOp]) -> Result<(), NetError>;
    fn flush(&self) -> Result<(), NetError> { Ok(()) }
    fn approx_bytes(&self) -> usize;
}

#[derive(Default)]
pub struct MemoryKvStore(RwLock<BTreeMap<String, Vec<u8>>>);
impl KvStore for MemoryKvStore {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.0.read().unwrap().get(key).cloned()
    }
    fn apply_batch(&self, ops: &[KvOp]) -> Result<(), NetError> {
        let ops = ops.to_vec();
        let mut replaced = Vec::with_capacity(ops.len());
        let mut map = self.0.write().unwrap();
        for op in ops {
            replaced.push(match op {
                KvOp::Put(k, v) => map.insert(k, v),
                KvOp::Delete(k) => map.remove(&k),
            });
        }
        drop(map);
        Ok(())
    }
    fn list_prefix(&self, prefix: &str) -> Vec<String> {
        self.0.read().unwrap().range(prefix.to_owned()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| k.clone()).collect()
    }
    fn approx_bytes(&self) -> usize {
        self.0.read().unwrap().iter().map(|(k, v)| k.len() + v.len()).sum()
    }
}

/// Charge the physical cost of replay, including encrypted sector spacing,
/// against the writer's page budget. A failure never undoes a published commit.
pub fn maintain(db: &paged::PagedDb) {
    if db.wal_footprint() >= paged::Config::default().tx_dirty_budget as u64 {
        if let Err(e) = db.try_checkpoint() { eprintln!("profile checkpoint deferred: {e}"); }
    }
}
