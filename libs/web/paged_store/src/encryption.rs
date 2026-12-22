//! Storage-worker encryption below the tree, WAL, spill and immutable blob layers.
//! The logical file layout stays unchanged. Main and WAL records start on
//! distinct sector boundaries, including the two independently written anchors.
use crate::{
    fs::NativeFile, hash, PageFile, StdFs, StorageFs, PAGE_SIZE,
};
use makepad_network::{
    os_random, p2p::{gcm::Gcm256, seal::hmac_sha256_parts}, tls::constant_time_eq,
};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};

const MAGIC: &[u8; 8] = b"MPAE0001";
const MARKER: &str = ".mp-encryption";
const SCRATCH: &str = ".mp-sealing";
const BLOCK: u64 = PAGE_SIZE as u64;
// Version, random KDF salt, GCM nonce, ciphertext, 128-bit tag.
const PREFIX: usize = 8 + 12 + 12;
const OVERHEAD: u64 = (PREFIX + 16) as u64;

struct Secret([u8; 32]);

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "storage authentication failed")
}

fn locked() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "profile encryption key unavailable")
}

/// Hold this guard while opening profile stores. Open stores retain their own
/// references. The registry cannot extend a key's lifetime.
#[derive(Clone)]
pub struct ProfileEncryption(Arc<Secret>);

impl ProfileEncryption {
    /// A missing keystore entry for an existing profile must never trigger
    /// fresh key creation, even when an upgrade is only partly complete.
    pub fn required(root: &Path) -> io::Result<bool> {
        match root.join(MARKER).symlink_metadata() {
            Ok(meta) if meta.is_file() && meta.len() == 32 => Ok(true),
            Ok(_) => Err(invalid()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }
}

static KEYS: LazyLock<Mutex<HashMap<PathBuf, Weak<Secret>>>> =
    LazyLock::new(Mutex::default);

pub(crate) struct Binding {
    key: ProfileEncryption,
    idb: bool,
}

impl Binding {
    pub(crate) fn lookup(root: &Path) -> io::Result<Option<Self>> {
        if root.file_name().is_some_and(|s| s == "idb") && root.symlink_metadata()?.is_symlink()
            && ProfileEncryption::required(root.parent().ok_or_else(locked)?)? {
            return Err(invalid());
        }
        let root = root.canonicalize()?;
        let mut path = root.as_path();
        let mut idb = false;
        if path.file_name().is_some_and(|s| s == "idb") && !ProfileEncryption::required(path)? {
            path = path.parent().ok_or_else(locked)?;
            idb = true;
        }
        let key = KEYS.lock().unwrap().get(path).and_then(Weak::upgrade);
        match key {
            Some(key) => Ok(Some(Self { key: ProfileEncryption(key), idb })),
            None if ProfileEncryption::required(path)? => Err(locked()),
            None => Ok(None),
        }
    }

    pub(crate) fn bind(&self, file: NativeFile, identity: &str) -> impl PageFile {
        // IndexedDB installs a whole staged origin and its marker by rename.
        let installed;
        let identity = if let Some(tag) = identity.strip_prefix("p/mig_") {
            installed = format!("o/{tag}");
            &installed
        } else { identity };
        let identity = if identity.ends_with("/.v3.tmp") {
            identity.strip_suffix(".tmp").unwrap()
        } else { identity };
        let name = identity.rsplit('/').next().unwrap();
        let stride = if name == "m" || name.starts_with("w.") {
            2 * BLOCK
        } else {
            BLOCK + OVERHEAD
        };
        // The canonical path commits to origin, database, file kind and
        // WAL generation. A different key scope separates the two roots.
        let context = hash(&[MAGIC, &[self.idb as u8], identity.as_bytes()]);
        SealedFile { file, key: self.key.clone(), context, stride }
    }
}

struct SealedFile {
    file: NativeFile,
    key: ProfileEncryption,
    context: [u8; 32],
    stride: u64,
}

#[cfg(test)]
thread_local! {
    static BLOCK_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl SealedFile {
    fn position(&self, block: u64) -> io::Result<u64> {
        block.checked_mul(self.stride).ok_or_else(|| io::ErrorKind::InvalidInput.into())
    }

    fn aad(&self, block: u64) -> [u8; 40] {
        let mut aad = [0; 40];
        aad[..32].copy_from_slice(&self.context);
        aad[32..].copy_from_slice(&block.to_le_bytes());
        aad
    }

    fn cipher(&self, header: &[u8]) -> io::Result<Gcm256> {
        // Rewriting the same page (including after a crash or restore) uses
        // fresh independent randomness for both subkey and nonce.
        let subkey = Secret(hmac_sha256_parts(&self.key.0.0, &[&header[..20]]));
        Gcm256::new(&subkey.0)
    }

    fn write_block(&self, block: u64, plain: &[u8]) -> io::Result<()> {
        let mut record = Vec::with_capacity(plain.len() + OVERHEAD as usize);
        record.extend_from_slice(MAGIC);
        record.resize(PREFIX, 0);
        os_random(&mut record[8..])?;
        let sealed = self.cipher(&record)?.seal(
            record[20..PREFIX].try_into().unwrap(), &self.aad(block), plain,
        )?;
        record.extend_from_slice(&sealed);
        self.file.write_all_at(&record, self.position(block)?)
    }

    fn open_block(&self, block: u64, len: u64) -> io::Result<Option<Vec<u8>>> {
        let count = (len - block * BLOCK).min(BLOCK);
        let mut record = [0; PAGE_SIZE + OVERHEAD as usize];
        let record = &mut record[..(count + OVERHEAD) as usize];
        self.file.read_exact_at(record, self.position(block)?)?;
        if &record[..8] != MAGIC { return Ok(None) }
        Ok(self.cipher(record)?.open(
            record[20..PREFIX].try_into().unwrap(), &self.aad(block), &record[PREFIX..],
        ))
    }

    fn read_block(&self, block: u64, len: u64) -> io::Result<Vec<u8>> {
        #[cfg(test)]
        BLOCK_READS.set(BLOCK_READS.get() + 1);
        self.open_block(block, len)?.ok_or_else(invalid)
    }

    fn extend(&self, mut len: u64, end: u64) -> io::Result<()> {
        while len < end {
            let at = (len % BLOCK) as usize;
            let block = len / BLOCK;
            let n = (end - block * BLOCK).min(BLOCK) as usize;
            let mut plain = [0; PAGE_SIZE];
            if at != 0 { plain[..at].copy_from_slice(&self.read_block(block, len)?); }
            self.write_block(block, &plain[..n])?;
            len += (n - at) as u64;
        }
        Ok(())
    }
}

impl PageFile for SealedFile {
    fn prefers_full_blocks(&self) -> bool { true }
    fn block_stride(&self) -> u64 { self.stride }

    fn read_anchor(&self, slot: u8, buf: &mut crate::Page) -> io::Result<bool> {
        if slot > 1 { return Err(io::ErrorKind::InvalidInput.into()) }
        let Some(plain) = self.open_block(u64::from(slot), 2 * BLOCK)? else { return Ok(false) };
        buf.copy_from_slice(&plain);
        Ok(true)
    }

    fn read_exact_at(&self, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
        if buf.is_empty() { return Ok(()) }
        let len = self.len()?;
        if len.saturating_sub(offset) < buf.len() as u64 {
            return Err(io::ErrorKind::UnexpectedEof.into())
        }
        while !buf.is_empty() {
            let plain = self.read_block(offset / BLOCK, len)?;
            let at = (offset % BLOCK) as usize;
            let n = buf.len().min(plain.len() - at);
            buf[..n].copy_from_slice(&plain[at..at + n]);
            buf = &mut buf[n..];
            offset += n as u64;
        }
        Ok(())
    }

    fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        if buf.is_empty() { return Ok(()) }
        let end = offset.checked_add(buf.len() as u64).ok_or(io::ErrorKind::InvalidInput)?;
        self.position((end - 1) / BLOCK)?.checked_add(BLOCK + OVERHEAD).ok_or(io::ErrorKind::InvalidInput)?;
        let len = self.len()?;
        self.extend(len, offset)?;
        while !buf.is_empty() {
            let at = (offset % BLOCK) as usize;
            let block = offset / BLOCK;
            let n = buf.len().min(PAGE_SIZE - at);
            if n == PAGE_SIZE {
                self.write_block(block, &buf[..n])?;
            } else {
                let mut plain = if block * BLOCK < len.max(offset) {
                    self.read_block(block, len.max(offset))?
                } else { Vec::new() };
                plain.resize(plain.len().max(at + n), 0);
                plain[at..at + n].copy_from_slice(&buf[..n]);
                self.write_block(block, &plain)?;
            }
            buf = &buf[n..];
            offset += n as u64;
        }
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        let physical = self.file.len()?;
        if physical == 0 { return Ok(0) }
        let last = (physical - 1) / self.stride;
        let tail = physical - last * self.stride;
        if tail > BLOCK + OVERHEAD { return Err(invalid()) }
        // A crash may strand only part of the final header. Represent
        // that as an incomplete sector so WAL recovery can truncate it.
        // A read of the tail itself will always require a complete tag.
        Ok(last * BLOCK + tail.saturating_sub(OVERHEAD).max(1))
    }

    fn set_len(&self, end: u64) -> io::Result<()> {
        if end == 0 { return self.file.set_len(0) }
        let block = (end - 1) / BLOCK;
        let n = end - block * BLOCK;
        let physical = self.position(block)?.checked_add(n + OVERHEAD).ok_or(io::ErrorKind::InvalidInput)?;
        let len = self.len()?;
        if end >= len { return self.extend(len, end) }
        if n < BLOCK {
            let plain = self.read_block(block, len)?;
            self.write_block(block, &plain[..n as usize])?;
        }
        self.file.set_len(physical)
    }

    fn reserve_main(&self, len: u64) -> io::Result<()> {
        if len < 2 * BLOCK || len % BLOCK != 0 {
            return Err(io::ErrorKind::InvalidInput.into())
        }
        let last = self.position(len / BLOCK - 1)?;
        self.file.set_len(last.checked_add(BLOCK + OVERHEAD).ok_or(io::ErrorKind::InvalidInput)?)?;
        self.write_block(1, &[0; PAGE_SIZE])
    }

    fn sync_data(&self) -> io::Result<()> { self.file.sync_data() }
    fn sync_all(&self) -> io::Result<()> { self.file.sync_all() }
}

fn create_private(root: &Path) -> io::Result<File> {
    let path = root.join(SCRATCH);
    match fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => (),
    }
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.read(true).write(true).create_new(true).open(path)
}

fn marker(key: &Secret, ready: bool) -> [u8; 32] {
    hmac_sha256_parts(&key.0, &[b"paged-store profile state", MAGIC, &[ready as u8]])
}

fn write_marker(root: &Path, store: &StdFs, key: &Secret, ready: bool) -> io::Result<()> {
    let mut output = create_private(root)?;
    output.write_all(&marker(key, ready))?;
    output.sync_all()?;
    drop(output);
    store.rename_file(SCRATCH, MARKER)?;
    store.sync_dir("")
}

fn seal_existing(root: &Path, rel: &str, store: &StdFs, binding: &Binding) -> io::Result<()> {
    let mut input = File::open(root.join(rel))?;
    let len = input.metadata()?.len();
    if len == 0 { return Ok(()) }
    let mut buf = [0; PAGE_SIZE];
    let mut n = len.min(BLOCK) as usize;
    input.read_exact(&mut buf[..n])?;
    if n >= 8 && &buf[..8] == MAGIC {
        // A restart can encounter a completed rename before the final
        // marker. Authenticate all records before counting it as converted.
        let installed = binding.bind(NativeFile::new(input), rel);
        let end = installed.len()?;
        let mut offset = 0;
        while offset < end {
            let count = (end - offset).min(BLOCK) as usize;
            installed.read_exact_at(&mut buf[..count], offset)?;
            offset += count as u64;
        }
        return Ok(())
    }
    let output = binding.bind(NativeFile::new(create_private(root)?), rel);
    let mut offset = 0;
    loop {
        output.write_all_at(&buf[..n], offset)?;
        offset += n as u64;
        if offset == len { break }
        n = (len - offset).min(BLOCK) as usize;
        input.read_exact(&mut buf[..n])?;
    }
    output.sync_all()?;
    drop((input, output));
    store.rename_file(SCRATCH, rel)?;
    store.sync_dir(rel.rsplit_once('/').unwrap().0)?;
    store.sync_dir("")
}

fn migrate(root: &Path, store: &StdFs, binding: &Binding) -> io::Result<()> {
    let mut dirs = Vec::new();
    for dir in ["o", "p"] {
        let path = root.join(dir);
        if path.try_exists()? {
            if !path.symlink_metadata()?.is_dir() { return Err(invalid()) }
            dirs.push(dir.to_owned());
        }
    }
    while let Some(dir) = dirs.pop() {
        for name in store.list_dir(&dir)? {
            let rel = format!("{dir}/{name}");
            crate::fs::validate_path(&rel, false)?;
            let meta = root.join(&rel).symlink_metadata()?;
            if meta.is_dir() {
                // Raw OPFS files have their own owner. Only their directory
                // database uses the paged format.
                if name != "opfs" { dirs.push(rel); }
            } else if meta.is_file() {
                seal_existing(root, &rel, store, binding)?;
            } else {
                return Err(invalid());
            }
        }
        // A previous attempt may have returned between rename and sync.
        store.sync_dir(&dir)?;
    }
    // A restart may find the last scratch copy orphaned after a rename.
    match store.remove_file(SCRATCH) {
        Ok(()) => store.sync_dir("")?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Call before opening any member of a disk profile. A pending upgrade
/// prevents unkeyed opens, survives interruption, and only replaces an old
/// file after its complete encrypted successor is durable. No plaintext
/// scratch or rollback copy is made. Pre-existing plaintext is necessarily
/// still present until its file has been replaced.
pub fn enable_encryption(root: &Path, key: [u8; 32]) -> io::Result<ProfileEncryption> {
    let key = Secret(key);
    if let Ok(path) = root.canonicalize() {
        if let Some(active) = KEYS.lock().unwrap().get(&path).and_then(Weak::upgrade) {
            if !constant_time_eq(&key.0, &active.0) { return Err(locked()) }
            return Ok(ProfileEncryption(active))
        }
    }
    Gcm256::new(&key.0)?;
    let (store, _guard) = StdFs::for_migration(root)?;
    let root = root.canonicalize()?;
    let ready = if ProfileEncryption::required(&root)? {
        let mut bytes = [0; 32];
        File::open(root.join(MARKER))?.read_exact(&mut bytes)?;
        let ready = constant_time_eq(&bytes, &marker(&key, true));
        if !ready && !constant_time_eq(&bytes, &marker(&key, false)) { return Err(locked()) }
        ready
    } else { false };
    let encryption = ProfileEncryption(Arc::new(key));
    if !ready {
        let idb_path = root.join("idb");
        let idb = if idb_path.try_exists()? {
            if !idb_path.symlink_metadata()?.is_dir() { return Err(invalid()) }
            Some(StdFs::for_migration(&idb_path)?)
        } else { None };
        write_marker(&root, &store, &encryption.0, false)?;
        migrate(&root, &store, &Binding { key: encryption.clone(), idb: false })?;
        if let Some((idb, _guard)) = idb {
            migrate(&idb_path, &idb, &Binding { key: encryption.clone(), idb: true })?;
        }
        write_marker(&root, &store, &encryption.0, true)?;
    }
    let mut keys = KEYS.lock().unwrap();
    keys.retain(|_, key| key.strong_count() > 0);
    keys.insert(root, Arc::downgrade(&encryption.0));
    Ok(encryption)
}

#[cfg(all(test, any(unix, windows), not(any(makepad_os, target_os = "android"))))]
mod tests {
    use super::*;
    use crate::{Config, Durability::Relaxed, Profile, Result};

    const KEY: [u8; 32] = [91; 32];
    const SECRET: &[u8] = b"session=0123456789-unique-http-cookie";

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> io::Result<Self> {
            let mut random = [0; 16];
            os_random(&mut random)?;
            let dir = std::env::temp_dir().join(format!("sealed-store-{}", crate::base32(&random)));
            fs::create_dir(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); }
    }

    fn scan(root: &Path) -> io::Result<Vec<String>> {
        let mut files = Vec::new();
        let mut dirs = vec![root.to_path_buf()];
        let mut plaintext_cookie_hits = 0;
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    dirs.push(entry.path());
                } else {
                    let bytes = fs::read(entry.path())?;
                    plaintext_cookie_hits += bytes.windows(SECRET.len()).filter(|v| *v == SECRET).count();
                    if !bytes.is_empty() {
                        files.push(entry.file_name().to_string_lossy().into_owned());
                    }
                }
            }
        }
        assert_eq!(plaintext_cookie_hits, 0);
        Ok(files)
    }

    #[test]
    fn encrypted_wal_replay_reads_each_sector_once() -> Result<()> {
        let root = Temp::new()?;
        let _key = enable_encryption(&root.0, KEY)?;
        let owner = Profile::open(Arc::new(StdFs::new(&root.0)?))?;
        let config = Config::default();
        // A full inline tag and 16 page records split the digest across sectors.
        let tag = vec![3; crate::format::TAG_CAP];
        let values = [vec![17; 15 * crate::format::OVERFLOW_CAP], vec![83; 32 << 10]];
        let lag = {
            let db = owner.create(b"s", b"d", config, |_| Ok(()))?;
            for (i, value) in values.iter().enumerate() {
                let mut tx = db.write()?;
                if i == 0 { tx.set_app_header(crate::AppMetaHeader { app_version: 1, app_tag: tag.clone() })?; }
                tx.put(&[i as u8], value)?;
                tx.commit(Relaxed)?;
            }
            db.wal_pressure().checkpoint_lag_bytes
        };
        BLOCK_READS.set(0);
        let db = owner.open_db(b"s", b"d", config, None)?;
        assert_eq!(BLOCK_READS.get(), 1 + lag / BLOCK); // Segment header plus frame sectors.
        assert_eq!(db.wal_pressure().checkpoint_lag_bytes, lag);
        assert_eq!(db.wal_footprint(), 2 * lag);
        let snap = db.snapshot()?;
        assert_eq!(snap.tx_id(), 3);
        assert_eq!(snap.app_header().app_tag, tag);
        for (i, value) in values.iter().enumerate() {
            assert_eq!(snap.get(&[i as u8])?.as_ref(), Some(value));
        }
        Ok(())
    }

    #[test]
    fn malformed_frame_still_authenticates_later_sectors() -> Result<()> {
        let root = Temp::new()?;
        let _key = enable_encryption(&root.0, KEY)?;
        let store = Arc::new(StdFs::new(&root.0)?);
        let owner = Profile::open(store.clone())?;
        let config = Config::default();
        let wal = {
            let db = owner.create(b"s", b"d", config, |_| Ok(()))?;
            let mut tx = db.write()?;
            tx.put(b"k", SECRET)?;
            tx.commit(Relaxed)?;
            format!("{}/w.2", db.dir)
        };
        // A sealed but malformed flags field stops decoding before the final
        // sector. A bad tag there must prevent any tail repair.
        let file = store.open_page_file(&wal, false)?;
        file.write_all_at(&[2], BLOCK + 8)?;
        let path = root.0.join(&wal);
        let mut bytes = fs::read(&path)?;
        let at = 2 * file.block_stride() as usize + PREFIX;
        bytes[at] ^= 1;
        fs::write(&path, &bytes)?;
        let reopen = || owner.open_db(b"s", b"d", config, None);
        assert!(matches!(reopen(), Err(crate::StoreError::Io(_))));
        assert_eq!(fs::read(&path)?, bytes);
        bytes[at] ^= 1;
        fs::write(&path, &bytes)?;
        assert_eq!(reopen()?.snapshot()?.tx_id(), 1);
        assert_eq!(file.len()?, BLOCK);
        Ok(())
    }

    #[test]
    fn encrypted_bootstrap_wal_spill_blob_backup_and_checkpoint() -> Result<()> {
        let root = Temp::new()?;
        let config = Config { tx_dirty_budget: 0, ..Default::default() };
        let large = SECRET.repeat(520);
        let id = {
            let _key = enable_encryption(&root.0, KEY)?;
            let owner = Profile::open(Arc::new(StdFs::new(&root.0)?))?;
            let db = owner.create(b"security", b"cookies", config, |tx| tx.put(b"one", SECRET))?;
            let mut tx = db.write()?;
            tx.put(b"two", &large)?;
            // Observe the real sidecar between writes, before its rename.
            struct Source<'a> {
                bytes: &'a [u8],
                root: &'a Path,
                reads: usize,
            }
            impl Read for Source<'_> {
                fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                    if self.reads > 0 {
                        assert!(scan(self.root)?.iter().any(|name| name.starts_with("t.")));
                    }
                    self.reads += 1;
                    self.bytes.read(buf)
                }
            }
            let id = hash(&[&large]);
            let mut source = Source { bytes: &large, root: &root.0, reads: 0 };
            tx.stage_blob_from(id, large.len() as u64, &mut source)?;
            assert!(source.reads > 1);
            assert!(tx.spill_bytes() >= BLOCK);
            assert!(scan(&root.0)?.iter().any(|name| name.starts_with("s.")));
            tx.commit(Relaxed)?;
            fs::copy(root.0.join(&db.dir).join("m"), root.0.join("backup"))?;
            id
        };
        let files = scan(&root.0)?;
        assert!(files.iter().any(|s| s == "m"));
        assert!(files.iter().any(|s| s.starts_with("w.")));
        assert!(files.iter().any(|s| s.contains('_')));
        assert!(files.iter().any(|s| s == "backup"));
        assert!(StdFs::new(&root.0).is_err());
        assert!(enable_encryption(&root.0, [90; 32]).is_err());
        let _key = enable_encryption(&root.0, KEY)?;
        for _ in 0..2 {
            let owner = Profile::open(Arc::new(StdFs::new(&root.0)?))?;
            let db = owner.open_db(b"security", b"cookies", config, None)?;
            let snap = db.snapshot()?;
            assert_eq!(snap.get(b"one")?.as_deref(), Some(SECRET));
            assert_eq!(snap.get(b"two")?.as_ref(), Some(&large));
            let mut bytes = vec![0; large.len()];
            snap.pin_blob(id)?.read_exact_at(&mut bytes, 0)?;
            assert_eq!(bytes, large);
            drop(snap);
            db.verify()?;
            db.checkpoint()?;
            assert_eq!(db.wal_footprint(), 0);
        }
        scan(&root.0)?;
        Ok(())
    }

    #[test]
    fn interrupted_upgrade_resumes_and_preserves_previous_data() -> Result<()> {
        let root = Temp::new()?;
        let config = Config::default();
        for path in [&root.0, &root.0.join("idb")] {
            let owner = Profile::open(Arc::new(StdFs::new(path)?))?;
            let db = owner.create(b"security", b"cookies", config, |tx| tx.put(b"one", SECRET))?;
            let mut tx = db.write()?;
            tx.put(b"two", SECRET)?;
            tx.commit(Relaxed)?;
        }
        // Lose the process after the file installations and before the
        // final state flip. The restart must authenticate installed files.
        {
            let key = ProfileEncryption(Arc::new(Secret(KEY)));
            let (store, _lock) = StdFs::for_migration(&root.0)?;
            write_marker(&root.0, &store, &key.0, false)?;
            migrate(&root.0, &store, &Binding { key: key.clone(), idb: false })?;
            let idb = root.0.join("idb");
            let (store, _lock) = StdFs::for_migration(&idb)?;
            let binding = Binding { key, idb: true };
            migrate(&idb, &store, &binding)?;
            let temp = binding.bind(NativeFile::new(create_private(&root.0)?), "pending");
            temp.write_all_at(SECRET, 0)?;
            temp.sync_all()?;
        }
        assert!(scan(&root.0)?.iter().any(|s| s == SCRATCH));
        assert!(StdFs::new(&root.0).is_err());
        assert!(StdFs::new(root.0.join("idb")).is_err());
        assert!(enable_encryption(&root.0, [0; 32]).is_err());
        let _key = enable_encryption(&root.0, KEY)?;
        let mut verified = 0;
        for path in [&root.0, &root.0.join("idb")] {
            let owner = Profile::open(Arc::new(StdFs::new(path)?))?;
            let db = owner.open_db(b"security", b"cookies", config, None)?;
            let snap = db.snapshot()?;
            for k in [b"one", b"two"] {
                assert_eq!(snap.get(k)?.as_deref(), Some(SECRET));
                verified += 1;
            }
        }
        assert_eq!(verified, 4);
        scan(&root.0)?;
        Ok(())
    }

    #[test]
    fn rejects_tampering_and_cross_database_or_sector_substitution() -> Result<()> {
        let root = Temp::new()?;
        let _key = enable_encryption(&root.0, KEY)?;
        let store = StdFs::new(&root.0)?;
        let file = store.open_page_file("a", true)?;
        file.write_all_at(&[5; PAGE_SIZE * 2], 0)?;
        let first = fs::read(root.0.join("a"))?;
        file.write_all_at(&[5; PAGE_SIZE * 2], 0)?;
        let mut raw = fs::read(root.0.join("a"))?;
        assert_ne!(raw, first);
        fs::write(root.0.join("b"), &raw)?;
        let mut dst = [0; 1];
        assert!(store.open_read_only("b")?.read_exact_at(&mut dst, 0).is_err());
        for pos in [0, 9, 21, PREFIX, PAGE_SIZE + PREFIX] {
            raw[pos] ^= 1;
            fs::write(root.0.join("a"), &raw)?;
            assert!(file.read_exact_at(&mut dst, 0).is_err());
            raw[pos] ^= 1;
        }
        raw.rotate_left((BLOCK + OVERHEAD) as usize);
        fs::write(root.0.join("a"), &raw)?;
        assert!(file.read_exact_at(&mut dst, BLOCK).is_err());
        Ok(())
    }

    #[test]
    fn partial_writes_truncation_and_staged_origin_promotion() -> Result<()> {
        let root = Temp::new()?;
        let _key = enable_encryption(&root.0, KEY)?;
        let store = StdFs::new(root.0.join("idb"))?;
        store.ensure_durable_dir_chain("p/mig_site")?;
        store.ensure_durable_dir_chain("o")?;
        let file = store.open_page_file("p/mig_site/.v3.tmp", true)?;
        file.write_all_at(SECRET, BLOCK - 3)?;
        file.set_len(BLOCK + 10)?;
        file.set_len(BLOCK + 11)?;
        drop(file);
        store.rename_file("p/mig_site/.v3.tmp", "p/mig_site/.v3")?;
        store.rename_dir("p/mig_site", "o/site")?;
        let file = store.open_read_only("o/site/.v3")?;
        let mut bytes = [0; 16];
        file.read_exact_at(&mut bytes, BLOCK - 5)?;
        assert_eq!(&bytes[..2], &[0; 2]);
        assert_eq!(&bytes[2..15], &SECRET[..13]);
        assert_eq!(bytes[15], 0);
        Ok(())
    }

    #[test]
    fn stale_plain_open_is_rejected_and_torn_wal_header_is_repaired() -> Result<()> {
        let root = Temp::new()?;
        let stale = StdFs::new(&root.0)?;
        assert!(!ProfileEncryption::required(&root.0)?);
        let _key = enable_encryption(&root.0, KEY)?;
        assert!(ProfileEncryption::required(&root.0)?);
        assert!(Profile::open(Arc::new(stale)).is_err());
        let config = Config::default();
        let path = {
            let owner = Profile::open(Arc::new(StdFs::new(&root.0)?))?;
            let db = owner.create(b"s", b"d", config, |_| Ok(()))?;
            let mut tx = db.write()?;
            tx.put(b"k", SECRET)?;
            tx.commit(Relaxed)?;
            root.0.join(&db.dir).join("w.2")
        };
        let len = path.metadata()?.len();
        let mut file = OpenOptions::new().write(true).open(&path)?;
        use io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(len.next_multiple_of(2 * BLOCK)))?;
        file.write_all(&MAGIC[..4])?;
        drop(file);
        let owner = Profile::open(Arc::new(StdFs::new(&root.0)?))?;
        let db = owner.open_db(b"s", b"d", config, None)?;
        assert_eq!(db.snapshot()?.get(b"k")?.as_deref(), Some(SECRET));
        assert_eq!(path.metadata()?.len(), len);
        Ok(())
    }

    #[test]
    fn interrupted_anchor_flip_requires_an_authenticated_predecessor_and_wal() -> Result<()> {
        let root = Temp::new()?;
        let _key = enable_encryption(&root.0, KEY)?;
        let config = Config::default();
        let owner = Profile::open(Arc::new(StdFs::new(&root.0)?))?;
        let db = owner.create(b"s", b"d", config, |tx| tx.put(b"k", b"before"))?;
        let mut tx = db.write()?;
        tx.put(b"k", SECRET)?;
        tx.commit(Relaxed)?;
        let main = root.0.join(&db.dir).join("m");
        let wal = root.0.join(&db.dir).join("w.2");
        let old = fs::read(&main)?;
        let pinned = db.snapshot()?;
        db.checkpoint()?;
        let mut torn = fs::read(&main)?;
        let mut segment = fs::read(&wal)?;
        // Keep the checkpoint payload and only half the new second slot,
        // as if the process died before the flip and WAL retirement.
        let split = (2 * BLOCK + BLOCK / 2) as usize;
        torn[split..split + PAGE_SIZE / 2].copy_from_slice(&old[split..split + PAGE_SIZE / 2]);
        drop((pinned, db, owner));
        fs::write(&main, &torn)?;
        fs::write(&wal, &segment)?;
        let owner = Profile::open(Arc::new(StdFs::new(&root.0)?))?;
        let reopen = || owner.open_db(b"s", b"d", config, None);
        torn[PREFIX] ^= 1;
        fs::write(&main, &torn)?;
        assert!(reopen().is_err());
        torn[PREFIX] ^= 1;
        fs::write(&main, &torn)?;
        segment[2 * PAGE_SIZE + PREFIX] ^= 1;
        fs::write(&wal, &segment)?;
        assert!(reopen().is_err());
        segment[2 * PAGE_SIZE + PREFIX] ^= 1;
        fs::write(&wal, &segment)?;
        let db = reopen()?;
        let f = db.frontiers()?;
        assert!(f.published_tx_id > f.anchor_tx_id);
        assert_eq!(db.snapshot()?.get(b"k")?.as_deref(), Some(SECRET));
        db.verify()?;
        db.checkpoint()?;
        db.verify()?;
        Ok(())
    }
}
