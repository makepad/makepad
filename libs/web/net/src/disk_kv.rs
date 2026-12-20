#![forbid(unsafe_code)]
use crate::{KvOp, KvStore, NetError};
use makepad_network::digest::{sha256_hash, Sha256};
use makepad_web_paged_store as paged;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
};

type Records = BTreeMap<String, Arc<[u8]>>;
const MAGIC: &[u8; 8] = b"MKPIDB01";
const VERSION: u32 = 1;

fn legacy_path(dir: &Path, origin: &str) -> PathBuf {
    let digest: String = sha256_hash(origin.as_bytes()).iter().map(|v| format!("{v:02x}")).collect();
    dir.join(format!("{digest}.kv"))
}

/// Stream one legacy record at a time into a private transaction. The caller
/// must not publish the transaction until the final digest check succeeds.
pub fn read_legacy_kv(dir: &Path, origin: &str,
    mut visit: impl FnMut(String, Vec<u8>) -> paged::Result<()>) -> paged::Result<Option<PathBuf>> {
    let path = legacy_path(dir, origin);
    let file = match fs::File::open(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    let length = file.metadata()?.len();
    let mut input = io::BufReader::new(file);
    let mut hash = Sha256::new();
    let mut header = [0; 16];
    input.read_exact(&mut header)?;
    if &header[..8] != MAGIC || header[8..12] != VERSION.to_be_bytes() {
        return Err(paged::StoreError::Corrupt("legacy snapshot header"));
    }
    hash.update(&header);
    let mut remaining = length.checked_sub(48).ok_or(paged::StoreError::Corrupt("legacy snapshot size"))?;
    let mut previous = None;
    for _ in 0..u32::from_be_bytes(header[12..].try_into().unwrap()) {
        let mut field = || -> paged::Result<Vec<u8>> {
            let mut size = [0; 4];
            input.read_exact(&mut size)?;
            hash.update(&size);
            let len = u32::from_be_bytes(size);
            remaining = remaining.checked_sub(4 + u64::from(len)).ok_or(paged::StoreError::Corrupt("legacy field size"))?;
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(len as usize).map_err(|_| io::Error::from(io::ErrorKind::StorageFull))?;
            bytes.resize(len as usize, 0);
            input.read_exact(&mut bytes)?;
            hash.update(&bytes);
            Ok(bytes)
        };
        let key = String::from_utf8(field()?).map_err(|_| paged::StoreError::Corrupt("legacy snapshot key"))?;
        if previous.as_ref().is_some_and(|last| last >= &key) { return Err(paged::StoreError::Corrupt("legacy key order")); }
        previous = Some(key.clone());
        visit(key, field()?)?;
    }
    let mut tag = [0; 32];
    input.read_exact(&mut tag)?;
    if remaining != 0 || hash.finalise() != tag { return Err(paged::StoreError::Corrupt("legacy snapshot checksum")); }
    Ok(Some(path))
}

/// Legacy writer retained only to build migration fixtures.
#[doc(hidden)]
pub struct DiskKvStore {
    path: PathBuf,
    writer: Mutex<()>,
    records: RwLock<Arc<Records>>,
}

impl DiskKvStore {
    pub fn open(profile_dir: &Path, origin: &str) -> Result<Self, NetError> {
        Self::open_in(&profile_dir.join("indexeddb"), origin)
    }

    /// Opens the origin's store in `dir` itself (e.g. a profile's `cache_storage/`).
    pub fn open_in(dir: &Path, origin: &str) -> Result<Self, NetError> {
        fs::create_dir_all(dir)?;
        let path = legacy_path(dir, origin);
        let mut records = Records::new();
        read_legacy_kv(dir, origin, |key, value| {
            records.insert(key, Arc::from(value));
            Ok(())
        }).map_err(io::Error::other)?;
        Ok(Self { path, writer: Mutex::new(()), records: RwLock::new(Arc::new(records)) })
    }

    fn snapshot(&self) -> Arc<Records> {
        self.records.read().unwrap().clone()
    }

    fn replace(&self, records: &Records) -> io::Result<()> {
        static REVISION: AtomicU64 = AtomicU64::new(0);
        let bytes = encode(records)?;
        let (tmp, mut file) = loop {
            let rev = REVISION.fetch_add(1, Ordering::Relaxed);
            let tmp = self.path.with_extension(format!("kv.tmp.{}.{rev}", std::process::id()));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&tmp) {
                Ok(f) => break (tmp, f),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        let result = (|| {
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result?;
        // rename has published the commit. Sync its directory entry on systems
        // supporting directory fsync. A post-rename failure cannot roll it back.
        #[cfg(unix)]
        if let Err(e) = fs::File::open(self.path.parent().unwrap()).and_then(|d| d.sync_all()) {
            eprintln!("IndexedDB: failed to sync snapshot directory: {e}");
        }
        Ok(())
    }
}

impl KvStore for DiskKvStore {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.snapshot().get(key).map(|v| v.to_vec())
    }
    fn list_prefix(&self, prefix: &str) -> Vec<String> {
        self.snapshot()
            .range(prefix.to_owned()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| k.clone())
            .collect()
    }
    fn approx_bytes(&self) -> usize {
        self.snapshot().iter().map(|(k, v)| k.len() + v.len()).sum()
    }
    fn apply_batch(&self, ops: &[KvOp]) -> Result<(), NetError> {
        if ops.is_empty() {
            return Ok(());
        }
        let _writer = self.writer.lock().unwrap();
        let mut next = (*self.snapshot()).clone();
        for op in ops {
            match op {
                KvOp::Put(k, v) => {
                    next.insert(k.clone(), Arc::from(v.as_slice()));
                }
                KvOp::Delete(k) => {
                    next.remove(k);
                }
            }
        }
        self.replace(&next)?;
        *self.records.write().unwrap() = Arc::new(next);
        Ok(())
    }
}

fn encode(map: &Records) -> io::Result<Vec<u8>> {
    fn len(out: &mut Vec<u8>, n: usize) -> io::Result<()> {
        let n = u32::try_from(n).map_err(|_| io::Error::other("snapshot field too large"))?;
        out.extend(n.to_be_bytes());
        Ok(())
    }
    let mut bytes = Vec::from(MAGIC.as_slice());
    bytes.extend(VERSION.to_be_bytes());
    len(&mut bytes, map.len())?;
    for (key, value) in map {
        len(&mut bytes, key.len())?;
        bytes.extend(key.as_bytes());
        len(&mut bytes, value.len())?;
        bytes.extend(value.as_ref());
    }
    bytes.extend(sha256_hash(&bytes));
    Ok(bytes)
}
