#![forbid(unsafe_code)]
use crate::{KvOp, KvStore, NetError};
use makepad_network::digest::sha256_hash;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
};

type Records = BTreeMap<String, Arc<[u8]>>;
const MAGIC: &[u8; 8] = b"MKPIDB01";
const VERSION: u32 = 1;

/// A single origin's persistent KV store. The profile provider shares one instance
/// across its connections. Readers take a snapshot without waiting for disk I/O.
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
        let digest: String = sha256_hash(origin.as_bytes()).iter().map(|v| format!("{v:02x}")).collect();
        let path = dir.join(format!("{digest}.kv"));
        let records = match fs::read(&path) {
            Ok(data) => decode(&data).unwrap_or_else(|| {
                eprintln!("IndexedDB: ignoring a corrupt origin snapshot");
                Records::new()
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Records::new(),
            Err(e) => return Err(e.into()),
        };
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

fn decode(data: &[u8]) -> Option<Records> {
    fn word(input: &mut &[u8]) -> Option<u32> {
        Some(u32::from_be_bytes(input.split_off(..4)?.try_into().ok()?))
    }
    fn field<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
        let size = word(input)? as usize;
        input.split_off(..size)
    }
    let (body, tag) = data.split_at_checked(data.len().checked_sub(32)?)?;
    if sha256_hash(body) != tag {
        return None;
    }
    let mut input = body.strip_prefix(MAGIC)?;
    if word(&mut input)? != VERSION {
        return None;
    }
    let mut records = Records::new();
    for _ in 0..word(&mut input)? {
        let key = std::str::from_utf8(field(&mut input)?).ok()?.to_owned();
        if records.insert(key, Arc::from(field(&mut input)?)).is_some() {
            return None;
        }
    }
    input.is_empty().then_some(records)
}
