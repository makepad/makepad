#![forbid(unsafe_code)]
//! Compiled code an image or an update ships, on its way into a store.
//!
//! - A pool archive (`MKPPOOL3`, [`crate::pool_wire::v3`]): one file of ready code. [`install`]
//!   checks it as it streams into the store and selects it only when all of it checked out. The
//!   JIT maps the stored file and links from it. Its bytes are never rewritten.
//! - A [`CodeDb`]: the sealed front of the same sources, as an `MKPBDL01` bundle.
//! - A [`SlabsBundle`]: the archive's apps as prelinked slabs, as an `MKPBDL01` bundle. A launch maps
//!   them instead of linking. They are derived from one archive, named by its root, and disposable:
//!   beside another archive no launch takes them.
//!
//! Relax stays the developer JIT it is. It checks both against its own sources, its own build and
//! the host ABI before any of it is used, so live editing works as after any warm boot. What a
//! device compiles itself goes to a pool of its own ([`POOL_DIR`]), which nothing here writes.
//!
//! ```text
//! /cache/release/selector.bin   MKPJIT02: the installed archive, and the one it replaced
//! /cache/release/<id>.v3        an archive; the id is a digest of its root and generation
//! ```
//!
//! A selector tuple holds an archive's length and root hash. The root covers every byte, so the
//! selector is what a launch trusts: it was written after the archive came in under a signature,
//! an authenticated session or the image builder's own hands. The replaced archive stays for the
//! JIT of an earlier image, which a boot after a rollback runs again.

use alloc::{format, string::{String, ToString}, vec, vec::Vec};
use crate::hal::HalError;
use crate::jit_manifest::{parse_pool_key, warm_pairing_digest, PoolTarget, POOL_SELECTOR_KEY};
use crate::ota::Sha256;
use crate::pool_wire::recipe::{AppKey, AppSeal};
use crate::pool_wire::slab::{slab_file_digest, SlabKind, SlabLaunchHead, SlabView};
use crate::pool_wire::v3::{App, Header, Intake, Received, HEAD_LEN};
use crate::pool_wire::{to_usize, Cancel, Digest32, FileId16, GenTuple, SelectorV2, WireError, SELECTOR_LEN};
use crate::store::{bundle_encode, bundle_len, BlockDevice, Bundle, CommitOutcome, KvChunk, Store, KV_FLAG_TOMBSTONE, STORE_BLOCK_SIZE,
    STORE_MAX_KEY_LEN};

/// What a pool archive starts with.
pub const ARCHIVE_MAGIC: [u8; 8] = crate::pool_wire::v3::MAGIC;
/// Every key lives under this store prefix.
pub const PREFIX: &str = "/cache/";
/// The pool of what the device compiled itself.
pub const POOL_DIR: &str = "/cache/code/";
/// The sealed CodeDB generations: `<seal hex>/root` and its `<hex>.meta` segments.
pub const CODEDB_DIR: &str = "/cache/codedb/";
/// The prelinked slabs: `base-<key>.slab`, `app-<key>.slab` and each app's `launch-<app id digest>`.
pub const SLABS_DIR: &str = "/cache/slabs/";
/// The installed pool archives.
pub const RELEASE_DIR: &str = "/cache/release/";
pub const RELEASE_SELECTOR_KEY: &str = "/cache/release/selector.bin";
const ARCHIVE_SUFFIX: &str = ".v3";

/// A store key the cache may carry: at most `STORE_MAX_KEY_LEN` bytes of printable ASCII under
/// `/cache/`, with no `..` anywhere, no backslash and no empty path segment.
pub fn check_key(key: &str) -> Result<(), String> {
    let ok = key.len() > PREFIX.len()
        && key.len() <= STORE_MAX_KEY_LEN
        && key.starts_with(PREFIX)
        && !key.contains("..")
        && key.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
        && key[1..].split('/').all(|seg| !seg.is_empty() && seg != ".");
    if ok {
        Ok(())
    } else {
        Err(format!(
            "unsafe cache key {key:?}: use up to {STORE_MAX_KEY_LEN} printable ASCII bytes under {PREFIX} (no .., no \\, no empty segment)"
        ))
    }
}

fn lower_hex(s: &str, len: usize) -> bool { s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }

/// `<seal>/root` or `<seal>/<digest>.meta`.
fn is_codedb_file(path: &str) -> bool {
    let Some((seal, file)) = path.split_once('/') else { return false };
    lower_hex(seal, 64) && (file == "root" || file.strip_suffix(".meta").is_some_and(|digest| lower_hex(digest, 64)))
}

/// `base-<hex>.slab`, `app-<hex>.slab` or `launch-<hex>`.
fn is_slab_name(file: &str) -> bool {
    file.strip_prefix("launch-").is_some_and(|id| lower_hex(id, 64)) || file.strip_suffix(".slab").and_then(|f| f.split_once('-'))
        .is_some_and(|(kind, key)| matches!(kind, "base" | "app") && lower_hex(key, 64))
}

/// Whether a store key is a file of the prelinked slabs.
pub fn is_slab_file(key: &str) -> bool { key.strip_prefix(SLABS_DIR).is_some_and(is_slab_name) }

/// The persistent caches: the installed archives, the device's own pool, the prelinked slabs and the sealed
/// CodeDB generations. Everything else under `/cache/` (the time zone, retired boot files, Relax
/// stores) belongs to the device it is on, and so do half-written `.tmp` files.
pub fn is_warm_key(key: &str) -> bool {
    if let Some(file) = key.strip_prefix(RELEASE_DIR) {
        return key == RELEASE_SELECTOR_KEY || file.strip_suffix(ARCHIVE_SUFFIX).is_some_and(|id| lower_hex(id, 32));
    }
    key == POOL_SELECTOR_KEY || is_slab_file(key) || parse_pool_key(key).is_some() || key.strip_prefix(CODEDB_DIR).is_some_and(is_codedb_file)
}

/// The sealed CodeDB generations a release carries, as a bundle of `<seal>/<file>`.
pub struct CodeDb {
    bytes: Vec<u8>,
}

impl core::fmt::Debug for CodeDb {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "CodeDb({} files, {} bytes)", self.len(), self.value_bytes())
    }
}

impl CodeDb {
    /// Checks a bundle: CodeDB files only, and the root of every generation it holds a part of.
    pub fn open(bytes: Vec<u8>) -> Result<Self, String> {
        let bundle = Bundle::parse(&bytes).map_err(|e| format!("not a CodeDB bundle (MKPBDL01): {e:?}"))?;
        if Bundle::total_len(&bytes) != Ok(bytes.len()) { return Err("bytes after the CodeDB bundle".into()); }
        if bundle.len() == 0 { return Err("the CodeDB bundle holds no generation".into()); }
        let mut sealed = "";
        for i in (0..bundle.len()).rev() {
            let path = core::str::from_utf8(bundle.path(i)).unwrap_or_default();
            if !is_codedb_file(path) { return Err(format!("{path:?} is not a CodeDB file (<seal>/root or <seal>/<digest>.meta)")); }
            // Paths ascend, and `root` sorts after every digest.
            let (seal, file) = path.split_at(64);
            if file == "/root" { sealed = seal; }
            if sealed != seal { return Err(format!("CodeDB generation {seal} has no root")); }
        }
        Ok(Self { bytes })
    }

    /// The bundle of `files`: store keys under [`CODEDB_DIR`] and their values, in any order.
    pub fn encode(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>, String> {
        let mut rows = files.iter().map(|(key, value)| {
            let path = key.strip_prefix(CODEDB_DIR).ok_or_else(|| format!("{key} is not under {CODEDB_DIR}"))?;
            Ok((path.as_bytes(), value.as_slice()))
        }).collect::<Result<Vec<_>, String>>()?;
        rows.sort_unstable();
        let mut out = vec![0; bundle_len(rows.iter().map(|(p, d)| (p.len(), d.len())))];
        bundle_encode(&rows, &mut out).map_err(|e| format!("CodeDB bundle: {e:?}"))?;
        Self::open(out).map(|db| db.bytes)
    }

    pub fn bytes(&self) -> &[u8] { &self.bytes }

    fn bundle(&self) -> Bundle<'_> { Bundle::parse(&self.bytes).expect("a checked bundle") }

    pub fn len(&self) -> usize { self.bundle().len() }

    pub fn is_empty(&self) -> bool { self.len() == 0 }

    /// What the files hold.
    pub fn value_bytes(&self) -> u64 { self.files().iter().map(|(_, value)| value.len() as u64).sum() }

    /// Store keys and values in the order to write them: a generation's root after the segments
    /// it names, so that a write cut short leaves no root without them.
    pub fn files(&self) -> Vec<(String, &[u8])> {
        let bundle = self.bundle();
        (0..bundle.len()).map(|i| (format!("{CODEDB_DIR}{}", core::str::from_utf8(bundle.path(i)).unwrap_or_default()), bundle.data(i))).collect()
    }

    /// The value of a store key.
    pub fn get(&self, key: &str) -> Option<&[u8]> { self.files().into_iter().find(|(k, _)| k == key).map(|(_, value)| value) }
}

fn hex(id: &Digest32) -> String { id.0.iter().map(|b| format!("{b:02x}")).collect() }

/// The head of the launch record in `bytes`, a whole file.
fn slab_launch(bytes: &[u8]) -> Result<SlabLaunchHead, WireError> { SlabLaunchHead::parse(bytes, &wire_sha).map(|(head, _)| head) }

/// The files of the slabs that `launch` names, and the digests it states of them.
fn slab_files(launch: &SlabLaunchHead) -> [(String, Digest32); 2] {
    [(format!("base-{}.slab", hex(&launch.keys[0])), launch.files[0]), (format!("app-{}.slab", hex(&launch.keys[1])), launch.files[1])]
}

/// The prelinked slabs of an archive's apps, as a bundle of the files of [`SLABS_DIR`] and the
/// SHA-256 of each.
pub struct SlabsBundle {
    bytes: Vec<u8>,
}

impl core::fmt::Debug for SlabsBundle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SlabsBundle({} files, {} bytes)", self.len(), self.value_bytes())
    }
}

impl SlabsBundle {
    /// The digests of the files, 32 bytes each in their order. It sorts after them all.
    const SUMS: &'static str = "sha256";

    /// Checks a bundle: every file against its digest, whole slabs under the names of their keys,
    /// and launch records of one image that name just these slabs.
    pub fn open(bytes: Vec<u8>) -> Result<Self, String> {
        let bundle = Bundle::parse(&bytes).map_err(|e| format!("not a slabs bundle (MKPBDL01): {e:?}"))?;
        if Bundle::total_len(&bytes) != Ok(bytes.len()) { return Err("bytes after the slabs bundle".into()); }
        let name = |i: usize| core::str::from_utf8(bundle.path(i)).unwrap_or_default();
        let n = bundle.len().checked_sub(1).filter(|&n| n != 0 && name(n) == Self::SUMS).ok_or("not a slabs bundle: no digests")?;
        let sums = bundle.data(n);
        if sums.len() != n * 32 { return Err("a slabs bundle with the digests of other files".into()); }
        let (mut slabs, mut used, mut image) = (Vec::new(), Vec::new(), None);
        for i in 0..n {
            let (name, data) = (name(i), bundle.data(i));
            if !is_slab_name(name) { return Err(format!("{name:?} is not a slab file (base-<key>.slab, app-<key>.slab or launch-<app>)")); }
            if Sha256::digest(data) != sums[i * 32..][..32] { return Err(format!("{name} is damaged")); }
            if name.starts_with("launch-") {
                let launch = slab_launch(data).map_err(|e| format!("{name} is no launch record of this release: {e}"))?;
                if *image.get_or_insert(launch.image) != launch.image { return Err(format!("{name} is of another image than the others")); }
                used.extend(slab_files(&launch));
            } else {
                let view = SlabView::parse(data).map_err(|e| format!("{name}: {e}"))?;
                let kind = if view.kind == SlabKind::Base { "base" } else { "app" };
                if name != format!("{kind}-{}.slab", hex(&view.slab_key)) { return Err(format!("{name} is another slab")); }
                slabs.push((name.to_string(), slab_file_digest(data, &wire_sha)));
            }
        }
        // (names ascend in the bundle)
        used.sort_unstable();
        used.dedup();
        if !used.iter().map(|u| &u.0).eq(slabs.iter().map(|s| &s.0)) { return Err("the launch records name other slabs than the bundle holds".into()); }
        if used != slabs { return Err("a launch record states another digest of its slab".into()); }
        Ok(Self { bytes })
    }

    /// The bundle of `files`: store keys under [`SLABS_DIR`] and their values, in any order.
    pub fn encode(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>, String> {
        let mut rows = files.iter().map(|(key, value)| {
            let name = key.strip_prefix(SLABS_DIR).ok_or_else(|| format!("{key} is not under {SLABS_DIR}"))?;
            Ok((name.as_bytes(), value.as_slice()))
        }).collect::<Result<Vec<_>, String>>()?;
        rows.sort_unstable();
        let sums: Vec<u8> = rows.iter().flat_map(|(_, value)| Sha256::digest(value)).collect();
        rows.push((Self::SUMS.as_bytes(), &sums));
        let mut out = vec![0; bundle_len(rows.iter().map(|(p, d)| (p.len(), d.len())))];
        bundle_encode(&rows, &mut out).map_err(|e| format!("slabs bundle: {e:?}"))?;
        Self::open(out).map(|slabs| slabs.bytes)
    }

    /// Whether launches from the archive `info` take these slabs: they are of its bytes and its apps.
    pub fn check_archive(&self, info: &ArchiveInfo) -> Result<(), String> {
        for (key, value) in self.files() {
            let Some(id) = key.strip_prefix(SLABS_DIR).and_then(|name| name.strip_prefix("launch-")) else { continue };
            let launch = slab_launch(value).map_err(|e| format!("damaged launch record: {e}"))?;
            if launch.image != info.root() { return Err("the slabs are of another archive".into()); }
            let app = info.apps.iter().find(|a| hex(&a.seal.key.app_id_digest) == id).ok_or("the slabs are of an app that the archive lacks")?;
            let seal = crate::pool_wire::page::seal_digest(&app.seal, &wire_sha).map_err(|e| e.to_string())?;
            if launch.seal != seal { return Err("the slabs are of another build of the archive's app".into()); }
        }
        Ok(())
    }

    /// Makes these the store's slabs, in one transaction: those of the archive they replace go.
    pub fn install<D: BlockDevice>(&self, store: &mut Store<'_, D>) -> Result<(), HalError> {
        let files = self.files();
        let mut stale: Vec<Vec<u8>> = Vec::new();
        store.for_each_kv(SLABS_DIR.as_bytes(), |rec| {
            if rec.flags & KV_FLAG_TOMBSTONE == 0 && !files.iter().any(|(key, _)| key.as_bytes() == rec.key()) { stale.push(rec.key().to_vec()); }
        })?;
        for key in &stale { store.stage_delete_kv(key)?; }
        for (key, value) in &files { store.stage_put_kv(key.as_bytes(), value)?; }
        store.commit()
    }

    pub fn bytes(&self) -> &[u8] { &self.bytes }

    fn bundle(&self) -> Bundle<'_> { Bundle::parse(&self.bytes).expect("a checked bundle") }

    pub fn len(&self) -> usize { self.bundle().len() - 1 }

    pub fn is_empty(&self) -> bool { self.len() == 0 }

    /// What the files hold.
    pub fn value_bytes(&self) -> u64 { self.files().iter().map(|(_, value)| value.len() as u64).sum() }

    /// Store keys and values in the order to write them: the launch records after the slabs they
    /// name, which their names sort them to.
    pub fn files(&self) -> Vec<(String, &[u8])> {
        let bundle = self.bundle();
        (0..bundle.len() - 1).map(|i| (format!("{SLABS_DIR}{}", core::str::from_utf8(bundle.path(i)).unwrap_or_default()), bundle.data(i))).collect()
    }
}

/// Why an archive was refused. A refusal never changes what the store selects: an install is one
/// store transaction and commits after the whole archive checked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveError {
    /// Malformed bytes, or bytes the root does not cover.
    Wire(WireError),
    /// The stream ended before the archive did.
    Truncated,
    /// Bytes after the archive.
    Trailing,
    /// A digest or a length differs from what was declared.
    Digest(&'static str),
    /// An app the receiver's target does not boot from stored code (another target or app).
    AppRefused(AppKey),
    /// Another CPU partition's code.
    WrongTarget,
    /// The receiver holds another selector than the one expected.
    Stale,
    Store(HalError),
    /// The source failed.
    Io,
    Cancelled,
}

impl From<WireError> for ArchiveError {
    fn from(e: WireError) -> Self {
        match e {
            WireError::Truncated { .. } => ArchiveError::Truncated,
            WireError::Trailing { .. } => ArchiveError::Trailing,
            e => ArchiveError::Wire(e),
        }
    }
}

impl From<HalError> for ArchiveError {
    fn from(e: HalError) -> Self { ArchiveError::Store(e) }
}

impl core::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ArchiveError::Wire(WireError::CorruptBlock) => write!(f, "the pool archive is damaged or not the one that was signed"),
            ArchiveError::Wire(e) => write!(f, "malformed pool archive: {e}"),
            ArchiveError::Truncated => write!(f, "the pool archive ends early"),
            ArchiveError::Trailing => write!(f, "bytes after the pool archive"),
            ArchiveError::Digest(what) => write!(f, "{what} mismatch"),
            ArchiveError::AppRefused(key) => write!(f, "this receiver does not boot app {:?} from stored code", key.app_id_digest),
            ArchiveError::WrongTarget => write!(f, "the pool archive holds another CPU's code"),
            ArchiveError::Stale => write!(f, "the receiver holds another archive than expected"),
            ArchiveError::Store(e) => write!(f, "store: {e:?}"),
            ArchiveError::Io => write!(f, "pool archive i/o failed"),
            ArchiveError::Cancelled => write!(f, "cancelled"),
        }
    }
}

fn invalid(field: &'static str) -> ArchiveError { ArchiveError::Wire(WireError::Invalid { field }) }

fn check_cancel(cancel: &dyn Cancel) -> Result<(), ArchiveError> {
    cancel.progress();
    if cancel.cancelled() { Err(ArchiveError::Cancelled) } else { Ok(()) }
}

/// SHA-256 for [`crate::pool_wire`]'s readers.
pub fn wire_sha(bytes: &[u8]) -> Digest32 { Digest32(Sha256::digest(bytes)) }

/// A stream of archive bytes. A read of 0 bytes is the end.
pub trait ArchiveSource {
    fn read(&mut self, out: &mut [u8]) -> Result<usize, ArchiveError>;
}

impl ArchiveSource for &[u8] {
    fn read(&mut self, out: &mut [u8]) -> Result<usize, ArchiveError> {
        let n = out.len().min(self.len());
        out[..n].copy_from_slice(&self[..n]);
        *self = &self[n..];
        Ok(n)
    }
}

impl<S: ArchiveSource> ArchiveSource for &mut S {
    fn read(&mut self, out: &mut [u8]) -> Result<usize, ArchiveError> { (**self).read(out) }
}

fn fill(src: &mut impl ArchiveSource, mut out: &mut [u8]) -> Result<(), ArchiveError> {
    while !out.is_empty() {
        let n = src.read(out)?;
        if n == 0 { return Err(ArchiveError::Truncated); }
        out = out.get_mut(n..).ok_or(ArchiveError::Io)?;
    }
    Ok(())
}

/// An app of an archive that passed [`admit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveApp {
    pub seal: AppSeal,
    /// Whether nothing is left to build at O3.
    pub complete_o3: bool,
}

/// An archive that checked out for a target: every byte, and that the receiver can run its code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveInfo {
    pub header: Header,
    /// Ascending by the digest of the app's id.
    pub apps: Vec<ArchiveApp>,
}

impl ArchiveInfo {
    pub fn root(&self) -> Digest32 { self.header.root }

    /// The blocks an install of it writes besides the store's own tables: the file and the
    /// selector.
    pub fn store_blocks(&self) -> Result<u64, ArchiveError> { Ok(self.header.file_len()?.div_ceil(STORE_BLOCK_SIZE as u64) + 1) }

    /// The app whose id has this digest.
    pub fn app(&self, id: &Digest32) -> Option<&ArchiveApp> { self.apps.iter().find(|a| a.seal.key.app_id_digest == *id) }
}

/// The seal an archive's app states, which every archive a release carries does.
fn stated_seal(app: &App) -> Result<AppSeal, ArchiveError> { app.stated_seal(&wire_sha)?.ok_or(invalid("app without a stated seal")) }

/// Whether a `target` receiver may run what a checked archive holds: its instructions, the CPU
/// features its bodies use, and its apps. An LSE body faults on an ARMv8.0 board.
fn admit(received: Received, target: PoolTarget) -> Result<ArchiveInfo, ArchiveError> {
    let Received { header, stamps, apps } = received;
    if header.arch != target.arch() { return Err(ArchiveError::WrongTarget); }
    if apps.is_empty() { return Err(invalid("archive without apps")); }
    // A body that uses no atomics carries no LSE bit in an LSE partition either: the app's seal
    // names the partition, and a stamp may not go beyond it.
    let mut allowed = u64::MAX;
    let apps = apps.iter().map(|app| {
        let seal = stated_seal(app)?;
        if !warm_pairing_digest(target, &seal.key) { return Err(ArchiveError::AppRefused(seal.key)); }
        let cpu = u32::try_from(seal.feature_flags).map_err(|_| ArchiveError::WrongTarget)?;
        target.check_cpu_features(cpu).map_err(|_| ArchiveError::WrongTarget)?;
        allowed &= seal.feature_flags;
        Ok(ArchiveApp { seal, complete_o3: app.complete_o3() })
    }).collect::<Result<Vec<_>, _>>()?;
    if stamps.iter().any(|s| u64::from(s.abi_flags) & !allowed != 0) { return Err(ArchiveError::WrongTarget); }
    Ok(ArchiveInfo { header, apps })
}

/// Checks a whole archive for a `target` receiver without storing it. `trusted` is the root the
/// caller holds from elsewhere; without one the archive only proves that it is intact.
pub fn inspect_archive(mut src: impl ArchiveSource, target: PoolTarget, trusted: Option<Digest32>, buf: &mut [u8], cancel: &dyn Cancel)
    -> Result<ArchiveInfo, ArchiveError> {
    if buf.is_empty() { return Err(invalid("bounce buffer")); }
    let mut intake = Intake::new(trusted);
    loop {
        check_cancel(cancel)?;
        match src.read(buf)? {
            0 => return admit(intake.finish(&wire_sha)?, target),
            n => intake.feed(buf.get(..n).ok_or(ArchiveError::Io)?, &wire_sha)?,
        }
    }
}

/// The store key of the archive a selector tuple names.
pub fn archive_key(tuple: &GenTuple) -> String {
    let hex: String = tuple.index_id.0.iter().map(|b| format!("{b:02x}")).collect();
    format!("{RELEASE_DIR}{hex}{ARCHIVE_SUFFIX}")
}

/// Generation `generation` of an archive. Its file is its own even if the same archive was here
/// before, so a reinstall never writes under a mapped file.
fn archive_tuple(generation: u64, header: &Header) -> Result<GenTuple, ArchiveError> {
    let mut sha = Sha256::new();
    sha.update(b"mkp-release-file\0");
    sha.update(&generation.to_le_bytes());
    sha.update(&header.root.0);
    let id = sha.finalize();
    Ok(GenTuple { generation, index_id: FileId16(core::array::from_fn(|i| id[i])), root_len: header.file_len()?, root_sha256: header.root })
}

/// The installed archives: the current one and the one it replaced. None: nothing is installed. A
/// selector that does not decode is an error, never an empty store.
pub fn installed<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<Option<SelectorV2>, ArchiveError> {
    let key = RELEASE_SELECTOR_KEY.as_bytes();
    let Some(record) = store.stat_kv(key)? else { return Ok(None) };
    let mut bytes = [0; SELECTOR_LEN];
    if record.byte_len as usize != bytes.len() { return Err(ArchiveError::Digest("selector length")); }
    store.get_kv(key, &mut bytes)?;
    Ok(Some(SelectorV2::decode(&bytes)?))
}

/// What an install takes from its caller.
#[derive(Clone, Copy, Debug)]
pub struct Install {
    pub target: PoolTarget,
    /// The root the caller holds from elsewhere: a signed manifest names it. Without one the
    /// caller vouches for the bytes themselves.
    pub trusted: Option<Digest32>,
    /// The length the sender announced.
    pub len: Option<u64>,
}

impl Install {
    /// An archive whose bytes the caller vouches for.
    pub fn new(target: PoolTarget) -> Self { Self { target, trusted: None, len: None } }
}

/// What an install did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallOutcome {
    Committed { selector: SelectorV2, info: ArchiveInfo },
    /// The store already selects this archive. All of it was checked and nothing was written.
    AlreadySelected { selector: SelectorV2, info: ArchiveInfo },
    /// A flush failed while the commit was being written, so either archive may be the selected
    /// one. Remount before writing again.
    Unknown,
}

/// Installs the archive `src` streams. In one store transaction it writes the file, selects it,
/// keeps the archive selected until now as the previous one, and drops all older ones and the
/// slabs that no launch from these two can take. It commits
/// after the source ended and every byte checked out: a refusal, a cancel or a power cut leaves
/// the store as it was. `bounce` is a whole number of store blocks.
pub fn install<D: BlockDevice>(store: &mut Store<'_, D>, mut src: impl ArchiveSource, how: Install, bounce: &mut [u8], cancel: &dyn Cancel)
    -> Result<InstallOutcome, ArchiveError> {
    if store.in_transaction() { return Err(ArchiveError::Store(HalError::InvalidArg)); }
    if bounce.is_empty() || bounce.len() % STORE_BLOCK_SIZE != 0 { return Err(invalid("bounce buffer")); }
    let held = installed(store)?;
    let mut head = [0; HEAD_LEN];
    fill(&mut src, &mut head)?;
    let mut intake = Intake::new(how.trusted);
    intake.feed(&head, &wire_sha)?;
    let header = *intake.header().ok_or(ArchiveError::Truncated)?;
    let len = header.file_len()?;
    if how.len.is_some_and(|n| n != len) { return Err(ArchiveError::Digest("announced length")); }

    if let Some(selector) = held.filter(|s| s.current.root_sha256 == header.root) {
        inspect_stored(store, &selector.current, how.target, bounce, cancel)?;
        let mut left = len - HEAD_LEN as u64;
        while left != 0 {
            check_cancel(cancel)?;
            let n = left.min(bounce.len() as u64) as usize;
            fill(&mut src, &mut bounce[..n])?;
            intake.feed(&bounce[..n], &wire_sha)?;
            left -= n as u64;
        }
        let info = admit(intake.finish(&wire_sha)?, how.target)?;
        end(&mut src)?;
        return Ok(InstallOutcome::AlreadySelected { selector, info });
    }

    let generation = held.map_or(Some(1), |s| s.current.generation.checked_add(1)).ok_or(invalid("generation"))?;
    let tuple = archive_tuple(generation, &header)?;
    let selector = match &held { Some(s) => s.advance(tuple)?, None => SelectorV2::new(tuple, None)? };
    let staged = stage(store, &mut src, &head, intake, &selector, how.target, bounce, cancel);
    let info = match staged {
        Ok(info) => info,
        Err(e) => {
            if store.in_transaction() { store.abort(); }
            return Err(e);
        }
    };
    match store.commit_outcome() {
        CommitOutcome::Committed { .. } => Ok(InstallOutcome::Committed { selector, info }),
        CommitOutcome::RolledBack { error } => Err(error.into()),
        CommitOutcome::Unknown { .. } => Ok(InstallOutcome::Unknown),
    }
}

fn end(src: &mut impl ArchiveSource) -> Result<(), ArchiveError> {
    if src.read(&mut [0])? != 0 { return Err(ArchiveError::Trailing); }
    Ok(())
}

fn stage<D: BlockDevice>(store: &mut Store<'_, D>, src: &mut impl ArchiveSource, head: &[u8; HEAD_LEN], mut intake: Intake, selector: &SelectorV2,
    target: PoolTarget, bounce: &mut [u8], cancel: &dyn Cancel) -> Result<ArchiveInfo, ArchiveError> {
    let key = archive_key(&selector.current);
    let stale = stale(store, selector)?;
    let mut failure = None;
    store.stage_put_kv_stream_with(key.as_bytes(), to_usize(selector.current.root_len, "archive length")?, bounce, |at, out| {
        let mut next = || -> Result<(), ArchiveError> {
            check_cancel(cancel)?;
            // The first bounce starts with the header, which was read to learn the length.
            let n = HEAD_LEN.saturating_sub(at).min(out.len());
            out[..n].copy_from_slice(&head[at.min(HEAD_LEN)..][..n]);
            fill(src, &mut out[n..])?;
            Ok(intake.feed(&out[n..], &wire_sha)?)
        };
        next().map_err(|e| {
            failure = Some(e);
            HalError::Corrupt
        })
    }, || cancel.progress()).map_err(|e| failure.unwrap_or(ArchiveError::Store(e)))?;
    let info = admit(intake.finish(&wire_sha)?, target)?;
    end(src)?;
    for old in &stale { store.stage_delete_kv(old)?; }
    store.stage_put_kv(RELEASE_SELECTOR_KEY.as_bytes(), &selector.encode()?)?;
    // (the archive's own slabs are there by now, if it has any: a sender puts them first)
    for key in stale_slabs(store, || cancel.progress())? { store.stage_delete_kv(&key)?; }
    Ok(info)
}

/// Selects, in the store's open transaction, the archive a staged update moved into place under
/// `staged`, a selector written without knowing this store. `held` is what the store selected
/// before. As after [`install`], the archive selected until now stays as the previous one and all
/// older ones go.
pub(crate) fn stage_selected<D: BlockDevice>(store: &mut Store<'_, D>, held: Option<SelectorV2>, staged: &[u8]) -> Result<(), HalError> {
    let new = SelectorV2::decode(staged).map_err(|_| HalError::Corrupt)?.current;
    let mut stored = |tuple: &GenTuple| Ok::<_, HalError>(store.stat_kv(archive_key(tuple).as_bytes())?.is_some_and(|rec| u64::from(rec.byte_len) == tuple.root_len));
    if !stored(&new)? { return Err(HalError::NotFound); }
    let generation = held.map_or(Some(1), |s| s.current.generation.checked_add(1)).ok_or(HalError::Corrupt)?;
    // The same archive again replaces its own file, or leaves the previous one what it was.
    let mut previous = held.and_then(|s| if s.current.root_sha256 == new.root_sha256 { s.previous } else { Some(s.current) })
        .filter(|p| p.index_id != new.index_id);
    if let Some(tuple) = &previous { if !stored(tuple)? { previous = None; } }
    let selector = SelectorV2::new(GenTuple { generation, ..new }, previous).map_err(|_| HalError::Corrupt)?;
    for old in stale(store, &selector)? { store.stage_delete_kv(&old)?; }
    store.stage_put_kv(RELEASE_SELECTOR_KEY.as_bytes(), &selector.encode().map_err(|_| HalError::Corrupt)?)
}

/// What `open` makes of the installed archives for one launch: the current one, or after a
/// rollback to an earlier image the one it replaced, with why the current one did not serve. The
/// error is the current one's.
pub fn open_installed<T, E>(selector: &SelectorV2, mut open: impl FnMut(&GenTuple) -> Result<T, E>) -> Result<(T, GenTuple, Option<E>), E> {
    let refusal = match open(&selector.current) {
        Ok(opened) => return Ok((opened, selector.current, None)),
        Err(e) => e,
    };
    if let Some(tuple) = selector.previous {
        if let Ok(opened) = open(&tuple) { return Ok((opened, tuple, Some(refusal))); }
    }
    Err(refusal)
}

/// The installed files `selector` does not name.
fn stale<D: BlockDevice>(store: &mut Store<'_, D>, selector: &SelectorV2) -> Result<Vec<Vec<u8>>, HalError> {
    let keep = [Some(archive_key(&selector.current)), selector.previous.as_ref().map(archive_key), Some(RELEASE_SELECTOR_KEY.to_string())];
    let mut stale = Vec::new();
    store.for_each_kv(RELEASE_DIR.as_bytes(), |rec| {
        if rec.flags & KV_FLAG_TOMBSTONE == 0 && !keep.iter().flatten().any(|k| k.as_bytes() == rec.key()) { stale.push(rec.key().to_vec()); }
    })?;
    Ok(stale)
}

/// The stored slabs no launch can take: launch records of an archive the store does not select, and
/// slabs that none of the others names. Reads in the open transaction, if there is one.
pub(crate) fn stale_slabs<D: BlockDevice>(store: &mut Store<'_, D>, mut keepalive: impl FnMut()) -> Result<Vec<Vec<u8>>, HalError> {
    let selector = installed(store).ok().flatten();
    let images = [selector.map(|s| s.current.root_sha256), selector.and_then(|s| s.previous).map(|p| p.root_sha256)];
    let mut files: Vec<(Vec<u8>, usize)> = Vec::new();
    store.for_each_kv(SLABS_DIR.as_bytes(), |rec| {
        if rec.flags & KV_FLAG_TOMBSTONE == 0 { files.push((rec.key().to_vec(), rec.byte_len as usize)); }
    })?;
    let launch = [SLABS_DIR.as_bytes(), b"launch-"].concat();
    let (mut keep, mut bytes) = (Vec::new(), Vec::new());
    for (key, len) in files.iter().filter(|(key, _)| key.starts_with(&launch)) {
        keepalive();
        bytes.clear();
        bytes.try_reserve_exact(*len).map_err(|_| HalError::OutOfMemory)?;
        bytes.resize(*len, 0);
        match store.get_kv(key, &mut bytes) {
            Ok(_) => {}
            Err(HalError::Corrupt) => continue,
            Err(e) => return Err(e),
        }
        // (one of an earlier release's format names nothing either)
        let Ok(head) = slab_launch(&bytes) else { continue };
        if !images.contains(&Some(head.image)) { continue; }
        keep.push(key.clone());
        keep.extend(slab_files(&head).map(|(name, _)| format!("{SLABS_DIR}{name}").into_bytes()));
    }
    Ok(files.into_iter().map(|(key, _)| key).filter(|key| !keep.contains(key)).collect())
}

/// Drops the slabs no launch can take, in one transaction. For slabs put in for an archive the
/// store already selects, whose [`install`] then writes nothing.
pub fn prune_slabs<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<(), HalError> {
    if store.in_transaction() { return Err(HalError::InvalidArg); }
    for key in stale_slabs(store, || ())? { store.stage_delete_kv(&key)?; }
    store.commit()
}

/// Streams the stored archive `tuple` names through `each`.
fn read_stored<D: BlockDevice>(store: &mut Store<'_, D>, tuple: &GenTuple, bounce: &mut [u8], cancel: &dyn Cancel,
    mut each: impl FnMut(&[u8]) -> Result<(), ArchiveError>) -> Result<(), ArchiveError> {
    let mut cursor = store.open_kv_read(archive_key(tuple).as_bytes())?;
    if cursor.len() as u64 != tuple.root_len { return Err(ArchiveError::Digest("stored length")); }
    loop {
        check_cancel(cancel)?;
        match store.read_kv_chunk(&mut cursor, bounce)? {
            KvChunk::Data { n, .. } => each(&bounce[..n])?,
            KvChunk::Done => return Ok(()),
            KvChunk::Changed => return Err(ArchiveError::Stale),
        }
    }
}

/// Reads every byte of the stored archive `tuple` names and checks it against the tuple's root.
pub fn inspect_stored<D: BlockDevice>(store: &mut Store<'_, D>, tuple: &GenTuple, target: PoolTarget, bounce: &mut [u8], cancel: &dyn Cancel)
    -> Result<ArchiveInfo, ArchiveError> {
    let mut intake = Intake::new(Some(tuple.root_sha256));
    read_stored(store, tuple, bounce, cancel, |bytes| Ok(intake.feed(bytes, &wire_sha)?))?;
    admit(intake.finish(&wire_sha)?, target)
}

/// The bytes of the archive a store selects, checked. None: nothing is installed.
pub fn export_archive<D: BlockDevice>(store: &mut Store<'_, D>, target: PoolTarget, bounce: &mut [u8], cancel: &dyn Cancel)
    -> Result<Option<(ArchiveInfo, Vec<u8>)>, ArchiveError> {
    let Some(selector) = installed(store)? else { return Ok(None) };
    let tuple = selector.current;
    let (mut intake, mut out) = (Intake::new(Some(tuple.root_sha256)), Vec::new());
    out.try_reserve_exact(to_usize(tuple.root_len, "archive length")?).map_err(|_| HalError::OutOfMemory)?;
    read_stored(store, &tuple, bounce, cancel, |bytes| {
        intake.feed(bytes, &wire_sha)?;
        out.extend_from_slice(bytes);
        Ok(())
    })?;
    Ok(Some((admit(intake.finish(&wire_sha)?, target)?, out)))
}

#[doc(hidden)]
pub mod fixture;
#[cfg(test)]
mod tests;
