//! A cache root belongs to the calling application. Entries contain a canonical
//! key and a digest over relative names, types, lengths and file contents.
#![forbid(unsafe_code)]

use crate::digest::{sha256, Digest};
use makepad_ai_accel::{AccelError, AccelResult, BackendId, CacheKey, CacheTarget, NeuralGraph, Weights};
use std::{fs, io::{self, Read}, path::{Path, PathBuf}, sync::atomic::{AtomicUsize, Ordering}};

const MAGIC: &[u8] = b"MPCOREML\x01";
const MODEL: &str = "model.mlmodelc";

/// Compute units are a load-time option. The bytes compiled by Core ML are
/// shared between policies. Also bind actual weights if the supplied digest
/// was stale or reused by the caller.
pub fn key(graph: &NeuralGraph, weights: &Weights, runtime: &[u8]) -> AccelResult<CacheKey> {
    key_with_outputs(graph, weights, runtime, &[])
}

pub(crate) fn key_with_outputs(graph: &NeuralGraph, weights: &Weights, runtime: &[u8],
    outputs: &[crate::mil::OutputOp]) -> AccelResult<CacheKey> {
    let mut digest = Digest::new();
    digest.update(std::env::consts::ARCH.as_bytes());
    digest.update(&(outputs.len() as u64).to_le_bytes());
    for op in outputs {
        for field in op.parameters()? { digest.update(&field.to_le_bytes()); }
    }
    for blob in weights.blobs() {
        digest.update(&(blob.len() as u64).to_le_bytes());
        digest.update(blob);
    }
    let target = CacheTarget {
        backend: BackendId::CoreMlAne, compiler_abi: 1,
        driver_abi: u64::from_le_bytes(sha256(runtime)[..8].try_into().unwrap()),
        device_revision: 0, firmware_compat: 0, lowering_options: digest.finish(),
    };
    CacheKey::new(graph, weights, target, sha256)
}

fn tree_digest(path: &Path) -> io::Result<[u8; 32]> {
    let mut digest = Digest::new();
    let mut pending = vec![path.to_owned()];
    let mut buf = [0; 16384];
    while let Some(file) = pending.pop() {
        let meta = fs::symlink_metadata(&file)?;
        let name = file.strip_prefix(path).unwrap().as_os_str().as_encoded_bytes();
        digest.update(&(name.len() as u64).to_le_bytes());
        digest.update(name);
        if meta.is_dir() {
            digest.update(b"d");
            let mut children = fs::read_dir(file)?.map(|e| e.map(|e| e.path())).collect::<io::Result<Vec<_>>>()?;
            children.sort_unstable();
            pending.extend(children);
        } else if meta.is_file() {
            digest.update(b"f");
            digest.update(&meta.len().to_le_bytes());
            let mut reader = fs::File::open(file)?;
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 { break }
                digest.update(&buf[..n]);
            }
        } else {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(digest.finish())
}

fn record(dir: &Path, key: &[u8]) -> io::Result<Vec<u8>> {
    let model = dir.join(MODEL);
    if !fs::symlink_metadata(&model)?.is_dir() { return Err(io::ErrorKind::InvalidData.into()) }
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(key);
    bytes.extend(tree_digest(&model)?);
    Ok(bytes)
}

fn valid(dir: &Path, key: &[u8]) -> io::Result<bool> {
    let header = dir.join("identity");
    let meta = fs::symlink_metadata(&header)?;
    if !meta.is_file() || meta.len() != (MAGIC.len() + key.len() + 32) as u64 { return Ok(false) }
    Ok(fs::read(header)? == record(dir, key)?)
}

pub(crate) struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(parent: &Path) -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".coreml-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn rename(&mut self, dst: &Path) -> io::Result<()> {
        fs::rename(&self.0, dst)?;
        // A concurrent compiler may immediately reuse the old directory name.
        self.0.clear();
        Ok(())
    }

    /// Core ML chooses the temporary volume. A cache on another volume
    /// still publishes atomically from a staging directory beside the entry.
    pub fn install(mut self, dst: &Path) -> io::Result<()> {
        match self.rename(dst) {
            Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {}
            other => return other,
        }
        let mut pending = vec![(self.0.clone(), dst.to_owned())];
        while let Some((src, dst)) = pending.pop() {
            fs::create_dir(&dst)?;
            for entry in fs::read_dir(src)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                let target = dst.join(entry.file_name());
                if kind.is_dir() {
                    pending.push((entry.path(), target));
                } else if kind.is_file() {
                    fs::copy(entry.path(), target)?;
                } else {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
        }
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() { let _ = fs::remove_dir_all(&self.0); }
    }
}

#[derive(Debug)]
pub struct Artifact {
    pub path: PathBuf,
    pub hit: bool,
}

/// Publish a complete directory in one rename. A concurrent winner must pass
/// the same checks as a warm hit. Corrupt entries fail closed before loading.
pub fn load_or_build(root: &Path, key: &CacheKey, build: impl FnOnce(&Path) -> AccelResult<()>)
    -> AccelResult<Artifact> {
    let key = key.canonical_bytes();
    let name: String = sha256(&key).iter().map(|b| format!("{b:02x}")).collect();
    let dir = root.join(name);
    let path = dir.join(MODEL);
    let invalid = |_| AccelError::InvalidResource;
    fs::create_dir_all(root).map_err(invalid)?;
    if !dir.try_exists().map_err(invalid)? {
        let mut stage = Scratch::new(root).map_err(invalid)?;
        build(&stage.0.join(MODEL))?;
        let identity = record(&stage.0, &key).map_err(invalid)?;
        fs::write(stage.0.join("identity"), identity).map_err(invalid)?;
        if stage.rename(&dir).is_ok() { return Ok(Artifact { path, hit: false }) }
    }
    if !fs::symlink_metadata(&dir).map_err(invalid)?.is_dir() || !valid(&dir, &key).map_err(invalid)? {
        return Err(AccelError::InvalidResource);
    }
    Ok(Artifact { path, hit: true })
}
