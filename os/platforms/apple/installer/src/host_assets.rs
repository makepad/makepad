//! Host companion asset staging for Apple Silicon MakepadOS installations and updates:
//!
//! 1. **Broadcom Bluetooth firmware** (`/firmware/brcm/*.{bin,ptb}` + `SHA256SUMS`): auto-detects
//!    the host Mac's Broadcom chip/stepping/board and copies all matching module vendor blobs from
//!    `/usr/share/firmware/bluetooth` (read-only) so runtime BAR0 OTP selects the exact image.
//! 2. **Dual-boot macOS Bluetooth pairings** (`/etc/bt/paired.bin` + `/etc/bt/bd_addr`, mode
//!    `0600`): exports Classic BR/EDR link keys (`MobileBluetooth` / `BluetoothLinkKeys`) and BLE
//!    LTKs (`BluetoothLE`) from macOS `System.keychain` (with `system_profiler` metadata and local
//!    controller `BD_ADDR`) into a pre-unlock `MKPBT001` blob. Secret key bytes and MAC addresses
//!    are NEVER printed or logged.
//! 3. **DeskLink fleet identity & hostname** (`/etc/fleet/{root.pub,id.key,id.cred[,revoked]}` +
//!    `/etc/hostname`): copies the supplied fleet identity and takes the hostname from its credential
//!    so MakepadOS and macOS share the exact same DeskLink identity and tab.
//! 4. **Incremental `MKPSTORE` / `MKPLZ401` patching** (`put_kv_into_store_file`): injects any of
//!    the above into a staged `store.img` or `store.img.lz4` while preserving unchanged LZ4 blocks.
#![forbid(unsafe_code)]

use crate::plist::{parse_plist, Plist};
use crate::{hex, InstallerError, Result};
use makepad_os_core::abi::ota::APPLE_STORE_UNPACKED_MAX;
use makepad_os_core::hal::HalError;
use makepad_os_core::jit_cache_pack::{
    import_v2, is_warm_key, ArchiveError, ArchiveSource, ImportMode, ImportOutcome, JitCache, CODEDB_DIR, POOL_DIR,
    V2_MAGIC,
};
use makepad_os_core::jit_manifest::{fits_store_put, PoolApp, PoolTarget};
use makepad_os_core::lz4_boot::{
    self, crc32_ieee, encode_block_entry, Lz4BootHeader, MKPLZ4_BLOCK_ENTRY_LEN,
    MKPLZ4_COMP_RAW_BIT, MKPLZ4_HEADER_LEN,
};
use makepad_os_core::mkpos_img::{inspect_pool_store, PoolState};
use makepad_os_core::ota::Sha256;
use makepad_os_core::pool_wire::NeverCancel;
use makepad_os_core::store::{workspace_len, BlockDevice, Store, KV_FLAG_TOMBSTONE, STORE_BLOCK_SIZE};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use wireless::bt::pairing::{
    decode_paired_db, encode_paired_db, BondTransport, DeviceIdentity, PairedDevice,
    MAX_PAIRED_DEVICES, PAIRED_DB_PATH,
};

pub const DEFAULT_BRCM_SOURCE: &str = "/usr/share/firmware/bluetooth";
pub const BRCM_TARGET_SUBDIR: &str = "firmware/brcm";
pub const BRCM_MANIFEST: &str = "SHA256SUMS";
pub const BT_PAIRED_REL_PATH: &str = "etc/bt/paired.bin";
pub const BT_BD_ADDR_REL_PATH: &str = "etc/bt/bd_addr";
pub const BT_BD_ADDR_STORE_PATH: &str = "/etc/bt/bd_addr";
pub const FLEET_REL_DIR: &str = "etc/fleet";
pub const HOSTNAME_REL_PATH: &str = "etc/hostname";
pub const FLEET_HOSTNAME_REL_PATH: &str = "etc/fleet/hostname";

/// Broadcom driver size bounds (`bcm_pcie_regs::FW_MAX_BYTES`, `PTB_MAX_BYTES`).
const MAX_BIN: u64 = 4 << 20;
const MAX_PTB: u64 = 64 << 10;
const APPLE_TARGET: PoolTarget = PoolTarget::Aarch64LinuxLse;
const MAX_FLEET_KEY_BYTES: u64 = 64 << 10;

/// Known Apple Broadcom module vendor tokens in macOS `/usr/share/firmware/bluetooth/` filenames.
const KNOWN_VENDORS: [&str; 4] = ["amkor", "usi", "mur", "murata"];

/// macOS locations that are never valid MakepadOS staging targets.
const PROTECTED: [&str; 12] = [
    "/System",
    "/usr",
    "/bin",
    "/sbin",
    "/Library",
    "/Applications",
    "/etc",
    "/private/etc",
    "/private/var/db",
    "/opt",
    "/cores",
    "/Volumes/Macintosh HD",
];

fn err_str(msg: impl Into<String>) -> InstallerError {
    InstallerError::InvalidPayload(msg.into())
}

fn check_not_protected(path: &Path) -> Result<()> {
    let lower = path.to_string_lossy().to_lowercase();
    if path == Path::new("/")
        || PROTECTED.iter().any(|p| path.starts_with(p) || lower.starts_with(&p.to_lowercase()))
    {
        return Err(InstallerError::ProtectedTarget {
            target: path.display().to_string(),
            reason: "macOS system location is never a MakepadOS target",
        });
    }
    Ok(())
}

/// Validates a target staging directory. Accepts Darwin pinned `/.vol/<dev>/<ino>` directories
/// opened by `PinnedDir`, as well as ordinary non-protected directories.
pub fn check_target_root(target: &Path) -> Result<PathBuf> {
    if cfg!(target_os = "macos") && target.starts_with("/.vol") {
        if !fs::metadata(target)?.is_dir() {
            return Err(InstallerError::InvalidTargetPath(target.display().to_string()));
        }
        return Ok(target.to_path_buf());
    }
    let canon = target.canonicalize()?;
    check_not_protected(&canon)?;
    if !canon.is_dir() {
        return Err(InstallerError::InvalidTargetPath(format!(
            "target {} is not a folder",
            canon.display()
        )));
    }
    Ok(canon)
}

// Keep each directory on the pinned Data filesystem through publication. Companion
// directories can survive an earlier installation and must not redirect a root write.
struct AssetDir {
    path: PathBuf,
    #[cfg(target_os = "macos")]
    _pin: Option<crate::staging::PinnedDir>,
}

impl AssetDir {
    fn open(root: &Path, relative: &str) -> Result<Self> {
        #[cfg(target_os = "macos")]
        if root.starts_with("/.vol") {
            use std::os::unix::fs::MetadataExt;
            use crate::staging::{PinError, PinnedDir};
            let mut dir = PinnedDir::open(root, fs::metadata(root)?.dev()).map_err(PinError::installer)?;
            for component in relative.split('/') {
                dir = dir.child(component).map_err(PinError::installer)?;
            }
            return Ok(Self { path: dir.path.clone(), _pin: Some(dir) });
        }
        let mut path = root.to_path_buf();
        for component in relative.split('/') {
            path.push(component);
            match fs::create_dir(&path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && fs::symlink_metadata(&path)?.is_dir() => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Self { path, #[cfg(target_os = "macos")] _pin: None })
    }
}

fn atomic_write_mode(dest: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    if fs::symlink_metadata(dest).is_ok_and(|m| !m.is_file()) {
        return Err(InstallerError::InvalidTargetPath(dest.display().to_string()));
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp_path = loop {
        let candidate = parent.join(format!(
            ".makepad-asset-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(mut f) => {
                if let Err(e) = (|| -> std::io::Result<()> {
                    f.write_all(bytes)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        f.set_permissions(fs::Permissions::from_mode(mode))?;
                    }
                    f.sync_all()
                })() {
                    let _ = fs::remove_file(&candidate);
                    return Err(e.into());
                }
                break candidate;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    if let Err(e) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(unix)]
fn set_dir_mode(dir: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_dir_mode(_dir: &Path, _mode: u32) {}

fn read_contained_regular_file(root: &Path, candidate: &Path, max_bytes: u64) -> Result<(PathBuf, Vec<u8>)> {
    let real = candidate.canonicalize()?;
    if !real.starts_with(root) || !real.is_file() {
        return Err(err_str(format!(
            "refusing {}: it leads outside {} or is not a regular file",
            candidate.display(),
            root.display()
        )));
    }
    let meta = fs::metadata(&real)?;
    if meta.len() == 0 || meta.len() > max_bytes {
        return Err(err_str(format!(
            "{}: {} bytes is outside the allowed size limit (1..={max_bytes})",
            real.display(),
            meta.len()
        )));
    }
    let bytes = fs::read(&real)?;
    Ok((real, bytes))
}

// =================================================================================================
// 1. Incremental MKPSTORE / MKPLZ401 store patching
// =================================================================================================

struct MemDisk(Vec<u8>);

impl MemDisk {
    fn range(&self, start: u64, len: usize) -> core::result::Result<core::ops::Range<usize>, HalError> {
        let at = usize::try_from(start)
            .ok()
            .and_then(|s| s.checked_mul(STORE_BLOCK_SIZE))
            .ok_or(HalError::InvalidArg)?;
        let end = at.checked_add(len).ok_or(HalError::InvalidArg)?;
        if len % STORE_BLOCK_SIZE != 0 || end > self.0.len() {
            return Err(HalError::InvalidArg);
        }
        Ok(at..end)
    }
}

impl BlockDevice for MemDisk {
    fn block_count(&self) -> u64 {
        (self.0.len() / STORE_BLOCK_SIZE) as u64
    }
    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> core::result::Result<(), HalError> {
        let r = self.range(start, buf.len())?;
        buf.copy_from_slice(&self.0[r]);
        Ok(())
    }
    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> core::result::Result<(), HalError> {
        let r = self.range(start, buf.len())?;
        self.0[r].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&mut self) -> core::result::Result<(), HalError> {
        Ok(())
    }
}

/// Decode a boot store under the same limit as the Apple USB receiver.
pub fn unpack_lz4_store(bytes: &[u8]) -> Result<(Lz4BootHeader, Vec<u8>)> {
    let limit = APPLE_STORE_UNPACKED_MAX as u64;
    let invalid = |e| err_str(format!("invalid MKPLZ401 store: {e:?}"));
    let hdr = lz4_boot::parse_header(bytes, limit).map_err(invalid)?;
    let len = hdr.uncompressed_len as usize;
    if len < 2 * STORE_BLOCK_SIZE || len % STORE_BLOCK_SIZE != 0 {
        return Err(err_str("invalid MKPLZ401 store size"));
    }
    let mut raw = Vec::new();
    raw.try_reserve_exact(len).map_err(|_| err_str("out of memory for unpacked store"))?;
    raw.resize(len, 0);
    lz4_boot::decompress_image(bytes, &mut raw, limit).map_err(invalid)?;
    Ok((hdr, raw))
}

fn repack_lz4_incremental(
    orig_lz4: &[u8],
    hdr: &Lz4BootHeader,
    orig_raw: &[u8],
    updated: &[u8],
) -> Result<Vec<u8>> {
    if orig_raw.len() != updated.len() {
        return Err(err_str("store size changed during patch"));
    }
    let block_count = hdr.block_count as usize;
    let table_end = MKPLZ4_HEADER_LEN + block_count * MKPLZ4_BLOCK_ENTRY_LEN;
    let mut out = Vec::new();
    out.try_reserve_exact(orig_lz4.len()).map_err(|_| err_str("out of memory for packed store"))?;
    out.extend_from_slice(&orig_lz4[..table_end]);
    // Unchanged compressed blocks still need the original ARM64 branch filter.
    let new_hdr = Lz4BootHeader { payload_sha256: Sha256::digest(updated), ..*hdr };
    new_hdr.write_to((&mut out[..MKPLZ4_HEADER_LEN]).try_into().unwrap());
    for b in lz4_boot::blocks(orig_lz4, hdr) {
        let before = &orig_raw[b.raw_off..b.raw_off + b.raw_len];
        let after = &updated[b.raw_off..b.raw_off + b.raw_len];
        let stored = if before == after {
            &orig_lz4[b.comp_off..b.comp_off + b.comp_len]
        } else {
            let at = MKPLZ4_HEADER_LEN + b.index as usize * MKPLZ4_BLOCK_ENTRY_LEN;
            let len = after.len() as u32;
            out[at..at + MKPLZ4_BLOCK_ENTRY_LEN].copy_from_slice(
                &encode_block_entry(len | MKPLZ4_COMP_RAW_BIT, len, crc32_ieee(after)));
            after
        };
        out.try_reserve(stored.len()).map_err(|_| err_str("out of memory for packed store"))?;
        out.extend_from_slice(stored);
    }
    Ok(out)
}

struct StoreFile {
    file: fs::File,
    blocks: u64,
}

impl StoreFile {
    fn seek(&mut self, start: u64, len: usize) -> core::result::Result<(), HalError> {
        if len % STORE_BLOCK_SIZE != 0 || start.checked_add((len / STORE_BLOCK_SIZE) as u64).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        self.file.seek(SeekFrom::Start(start * STORE_BLOCK_SIZE as u64)).map(|_| ()).map_err(|_| HalError::Io)
    }
}

impl BlockDevice for StoreFile {
    fn block_count(&self) -> u64 { self.blocks }

    fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> core::result::Result<(), HalError> {
        self.seek(start, buf.len())?;
        self.file.read_exact(buf).map_err(|_| HalError::Io)
    }

    fn write_blocks(&mut self, start: u64, buf: &[u8]) -> core::result::Result<(), HalError> {
        self.seek(start, buf.len())?;
        self.file.write_all(buf).map_err(|_| HalError::Io)
    }

    fn flush(&mut self) -> core::result::Result<(), HalError> {
        if let Err(e) = self.file.sync_data() {
            #[cfg(target_os = "macos")]
            {
                use std::os::unix::fs::FileTypeExt;
                // Unbuffered Darwin raw slices can reject fsync. Regular files must sync.
                if matches!(e.raw_os_error(), Some(22 | 25 | 45))
                    && self.file.metadata().is_ok_and(|m| m.file_type().is_char_device()) {
                    return Ok(());
                }
            }
            let _ = e;
            return Err(HalError::Io);
        }
        Ok(())
    }
}

fn cached_bonds(root: &Path) -> Option<BtKeyExtractReport> {
    let dir = AssetDir::open(root, "etc/bt").ok()?;
    let read = |name: &str, max: u64| -> Option<Vec<u8>> {
        let path = dir.path.join(name);
        if !fs::symlink_metadata(&path).ok()?.is_file() { return None; }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(0x100 | 4); // O_NOFOLLOW | O_NONBLOCK
        }
        let file = opts.open(&path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > max { return None; }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 || meta.dev() != fs::metadata(root).ok()?.dev() { return None; }
        }
        let mut bytes = vec![];
        file.take(max + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 == meta.len()).then_some(bytes)
    };
    let max = 16 + wireless::bt::pairing::RECORD_LEN * MAX_PAIRED_DEVICES;
    let devices = decode_paired_db(&read("paired.bin", max as u64)?).ok()?;
    if devices.is_empty() { return None; }
    let local_mac = match fs::symlink_metadata(dir.path.join("bd_addr")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Ok(_) => Some(read("bd_addr", 6)?.try_into().ok()?),
        Err(_) => return None,
    };
    Some(BtKeyExtractReport { devices, local_mac, ..Default::default() })
}

#[cfg(any(test, target_os = "macos"))]
fn sync_bonds(mut disk: impl BlockDevice, report: &BtKeyExtractReport) -> Result<Vec<PairedDevice>> {
    use wireless::bt::pairing::{BT_BD_ADDR_PATH, LEGACY_BT_BD_ADDR_PATH, LEGACY_VAULT_PAIRED_DB_PATH, RECORD_LEN};
    if report.devices.is_empty() { return Err(err_str("no Bluetooth pairings to sync")); }
    let failure = |e| err_str(format!("MakepadOS-Store Bluetooth sync: {e:?}"));
    let mut ws = vec![0u8; workspace_len(disk.block_count())];
    let mut store = Store::mount(&mut disk, &mut ws).map_err(failure)?;
    let mut peers = report.devices.clone();
    let mut buf = [0; 16 + RECORD_LEN * MAX_PAIRED_DEVICES];
    for key in [PAIRED_DB_PATH, LEGACY_VAULT_PAIRED_DB_PATH] {
        match store.get_kv(key.as_bytes(), &mut buf) {
            Ok(n) => {
                let prior = decode_paired_db(&buf[..n]).map_err(|_| err_str("invalid existing pairing database"))?;
                peers.extend(prior);
                break;
            }
            Err(HalError::NotFound) => (),
            Err(e) => return Err(failure(e)),
        }
    }
    let peers = dedup_devices(peers);
    if peers.len() > MAX_PAIRED_DEVICES {
        return Err(err_str("Bluetooth pairing database full. No pairings changed."));
    }
    if let Some(mac) = report.local_mac {
        if mac == [0; 6] || mac == [255; 6] { return Err(err_str("invalid Bluetooth controller")); }
        for key in [BT_BD_ADDR_PATH, LEGACY_BT_BD_ADDR_PATH] {
            match store.get_kv(key, &mut buf) {
                Ok(n) if buf[..n] == mac => break,
                Ok(_) => return Err(err_str("Bluetooth controller does not match the stored pairings")),
                Err(HalError::NotFound) => (),
                Err(e) => return Err(failure(e)),
            }
        }
        store.stage_put_kv(BT_BD_ADDR_PATH, &mac).map_err(failure)?;
    }
    let blob = encode_paired_db(&peers);
    store.stage_put_kv(PAIRED_DB_PATH.as_bytes(), &blob).map_err(failure)?;
    store.commit().map_err(failure)?;
    store.flush().map_err(failure)?;
    drop(store);
    let mut check = Store::mount(disk, &mut ws).map_err(failure)?;
    let n = check.get_kv(PAIRED_DB_PATH.as_bytes(), &mut buf).map_err(failure)?;
    if buf[..n] != blob { return Err(err_str("Bluetooth pairing readback mismatch")); }
    if let Some(mac) = report.local_mac {
        let n = check.get_kv(BT_BD_ADDR_PATH, &mut buf).map_err(failure)?;
        if buf[..n] != mac { return Err(err_str("Bluetooth controller readback mismatch")); }
    }
    Ok(peers)
}

#[cfg(target_os = "macos")]
pub(crate) fn sync_installer_bluetooth(
    file: fs::File, bytes: u64, report: &BtKeyExtractReport,
) -> Result<Vec<PairedDevice>> {
    sync_bonds(StoreFile { file, blocks: bytes / STORE_BLOCK_SIZE as u64 }, report)
}

struct PoolArchive(std::io::BufReader<fs::File>);

impl ArchiveSource for PoolArchive {
    fn read(&mut self, buf: &mut [u8]) -> std::result::Result<usize, ArchiveError> {
        self.0.read(buf).map_err(|_| ArchiveError::Io)
    }
}

#[derive(Debug)]
pub enum JitCacheInstall {
    Legacy { keys: usize },
    Pool,
}

/// Resolve the prewarmer's raw MKPJCP02 stream or the MKPLZ401-wrapped MKPJCP01 table of CodeDB
/// files by magic. Neither decoder retries a failed import as the other.
pub fn put_jit_cache_into_store_file(store: &Path, path: &Path, entries: &[(&str, &[u8])]) -> Result<JitCacheInstall> {
    if entries.iter().any(|(key, _)| key.starts_with("/cache/")) {
        return Err(err_str("cannot combine --jit-cache with manual /cache/ entries"));
    }
    let mut file = crate::host::open_regular(path)?;
    let mut magic = [0; 8];
    file.read_exact(&mut magic)?;
    file.rewind()?;
    if magic == V2_MAGIC {
        let archive = PoolArchive(std::io::BufReader::new(file));
        patch_store_file(store, entries, Some(archive))?;
        return Ok(JitCacheInstall::Pool);
    }
    if !lz4_boot::is_mkplz4(&magic) {
        return Err(err_str("expected an MKPJCP02 archive or an MKPLZ401 legacy cache"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let cache = JitCache::unpack(&bytes).map_err(err_str)?;
    drop(bytes);
    // The pool travels as MKPJCP02, so a table carries sealed CodeDB generations only.
    for (key, _) in cache.iter() {
        if key.starts_with(POOL_DIR) { return Err(err_str("pool files require an MKPJCP02 archive")); }
        if !is_warm_key(key) { return Err(err_str(format!("{key} is not a JIT cache key: only {CODEDB_DIR} is"))); }
    }
    if cache.is_empty() { return Err(err_str(format!("the cache holds no {CODEDB_DIR} generation"))); }
    let mut all = entries.to_vec();
    all.extend(cache.iter());
    put_kv_into_store_file(store, &all)?;
    Ok(JitCacheInstall::Legacy { keys: cache.len() })
}

/// Read back the selected generation and its fallback, including all cold packs.
fn check_pool(store: &mut Store<'_, impl BlockDevice>) -> Result<PoolState> {
    let mut fits = true;
    store.for_each_kv(b"/cache/code/", |rec| {
        fits &= fits_store_put(rec.key(), u64::from(rec.byte_len));
    }).map_err(|e| err_str(format!("scan pool: {e:?}")))?;
    if !fits { return Err(err_str("pool entry exceeds the store put limit")); }
    inspect_pool_store(store, APPLE_TARGET.tag(), PoolApp::Wm.id())
        .map_err(|e| err_str(format!("invalid Apple WM pool: {e}")))
}

/// Check the exact raw image to be uploaded, without modifying its bytes.
pub fn validate_apple_store(raw: &[u8]) -> Result<()> {
    if raw.len() % STORE_BLOCK_SIZE != 0 || raw.len() > APPLE_STORE_UNPACKED_MAX {
        return Err(err_str("invalid Apple store size"));
    }
    let mut ws = vec![0; workspace_len(raw.block_count())];
    let mut store = Store::mount(raw, &mut ws).map_err(|e| err_str(format!("mount store: {e:?}")))?;
    for prefix in ["/cache/relax/", "/cache/jit_"] {
        let mut retired = None;
        store.for_each_kv(prefix.as_bytes(), |rec| {
            if rec.flags & KV_FLAG_TOMBSTONE == 0 && retired.is_none() {
                retired = Some(String::from_utf8_lossy(rec.key()).into_owned());
            }
        }).map_err(|e| err_str(format!("scan {prefix}: {e:?}")))?;
        if let Some(key) = retired { return Err(err_str(format!("{key} is a retired JIT cache file"))); }
    }
    check_pool(&mut store)?;
    Ok(())
}

fn patch_store(mut disk: impl BlockDevice, entries: &[(&str, &[u8])], pool: Option<PoolArchive>) -> Result<()> {
    let mut ws = vec![0u8; workspace_len(disk.block_count())];
    let mount = |e| err_str(format!("mount store: {e:?}"));
    let mut store = Store::mount(&mut disk, &mut ws).map_err(mount)?;
    let selected = if let Some(archive) = pool {
        let outcome = import_v2(&mut store, archive, APPLE_TARGET, ImportMode::Merge,
            &mut vec![0; 16 * STORE_BLOCK_SIZE], &NeverCancel)
            .map_err(|e| err_str(format!("{} WM pool: {e}", APPLE_TARGET.tag())))?;
        match outcome {
            ImportOutcome::Committed { selector, .. } | ImportOutcome::AlreadySelected { selector } => Some(selector),
            ImportOutcome::Unchanged { .. } => return Err(err_str("store changed during pool import")),
            ImportOutcome::Unknown => return Err(err_str("pool selector commit could not be verified")),
        }
    } else { None };
    for (key, val) in entries {
        store.put_kv(key.as_bytes(), val).map_err(|e| err_str(format!("put_kv({key}): {e:?}")))?;
    }
    store.commit().map_err(|e| err_str(format!("commit store: {e:?}")))?;
    store.flush().map_err(|e| err_str(format!("flush store: {e:?}")))?;
    drop(store);
    if let Some(selector) = selected {
        let mut check = Store::mount(disk, &mut ws).map_err(mount)?;
        match check_pool(&mut check)? {
            PoolState::Warm { current, previous }
                if current.tuple == selector.current && previous.map(|p| p.tuple) == selector.previous => (),
            _ => return Err(err_str("pool selector readback mismatch")),
        }
    }
    Ok(())
}

pub(crate) fn patch_sim_store(bytes: &mut Vec<u8>, entries: &[(&str, &[u8])]) -> Result<()> {
    let mut staged = bytes.clone();
    patch_store(staged.as_mut_slice(), entries, None)?;
    *bytes = staged;
    Ok(())
}

/// Inserts or updates every `(key, bytes)` pair in `store_path` (raw `MKPSTORE` or `MKPLZ401`),
/// writing back atomically. Keys must begin with `/`.
pub fn put_kv_into_store_file(store_path: &Path, entries: &[(&str, &[u8])]) -> Result<()> {
    patch_store_file(store_path, entries, None)
}

fn patch_store_file(store_path: &Path, entries: &[(&str, &[u8])], pool: Option<PoolArchive>) -> Result<()> {
    let canon = store_path.canonicalize()?;
    check_not_protected(&canon)?;
    for (k, value) in entries {
        if k.starts_with("/cache/code/") { return Err(err_str("use a pool archive for /cache/code/")); }
        if pool.is_some() && !fits_store_put(k.as_bytes(), value.len() as u64) {
            return Err(err_str(format!("store entry {k} exceeds the store put limit")));
        }
        if !k.starts_with('/') || k.contains("..") {
            return Err(err_str(format!("invalid store key {k:?}")));
        }
    }
    let mut input = crate::host::open_regular(&canon)?;
    let len = input.metadata()?.len();
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
    input.rewind()?;
    if lz4_boot::is_mkplz4(&magic) {
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes)?;
        let (hdr, raw) = unpack_lz4_store(&bytes)?;
        let mut staged = Vec::new();
        staged.try_reserve_exact(raw.len()).map_err(|_| err_str("out of memory for private store"))?;
        staged.extend_from_slice(&raw);
        patch_store(staged.as_mut_slice(), entries, pool)?;
        let out = repack_lz4_incremental(&bytes, &hdr, &raw, &staged)?;
        return atomic_write_mode(&canon, &out, 0o600);
    }
    crate::store_image::check_raw_header(&mut input, len)?;
    let mut tmp = crate::staging::TempFile::sibling(&canon)?;
    input.rewind()?;
    if std::io::copy(&mut input, &mut tmp.file)? != len {
        return Err(err_str("store length changed during staging"));
    }
    patch_store(StoreFile { file: tmp.file.try_clone()?, blocks: len / STORE_BLOCK_SIZE as u64 }, entries, pool)?;
    tmp.publish_mode(&canon, 0o600)
}

/// Formats an empty raw `MKPSTORE` image in memory (for unit tests).
pub fn format_empty_store_image(blocks: u64) -> Vec<u8> {
    let mut disk = MemDisk(vec![0u8; blocks as usize * STORE_BLOCK_SIZE]);
    let mut ws = vec![0u8; workspace_len(blocks)];
    {
        let mut s = Store::format(&mut disk, &mut ws).unwrap();
        s.commit().unwrap();
        s.flush().unwrap();
    }
    disk.0
}

/// Reads a KV value from a raw `MKPSTORE` image in memory (for unit tests).
pub fn read_kv_from_raw_store_image(raw: Vec<u8>, key: &str) -> Option<Vec<u8>> {
    let blocks = (raw.len() / STORE_BLOCK_SIZE) as u64;
    let mut disk = MemDisk(raw);
    let mut ws = vec![0u8; workspace_len(blocks)];
    let mut store = Store::mount(&mut disk, &mut ws).ok()?;
    let rec = store.stat_kv(key.as_bytes()).ok()??;
    let mut buf = vec![0u8; rec.byte_len as usize];
    let n = store.get_kv(key.as_bytes(), &mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

// =================================================================================================
// 2. Broadcom Bluetooth firmware auto-detection & staging
// =================================================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrcmSelection<'a> {
    pub chip: &'a str,
    pub rev: &'a str,
    pub board: &'a str,
    pub vendor: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrcmSelectionOwned {
    pub chip: String,
    pub rev: String,
    pub board: String,
    pub vendor: Option<String>,
}

impl BrcmSelectionOwned {
    pub fn as_ref(&self) -> BrcmSelection<'_> {
        BrcmSelection {
            chip: &self.chip,
            rev: &self.rev,
            board: &self.board,
            vendor: self.vendor.as_deref(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedBrcmFile {
    pub source: PathBuf,
    pub name: String,
    pub len: usize,
    pub sha256: [u8; 32],
}

impl BrcmSelection<'_> {
    pub fn check(&self) -> Result<()> {
        let word = |s: &str, max: usize| {
            !s.is_empty()
                && s.len() <= max
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        if !["4377", "4378", "4387", "4388"].contains(&self.chip) {
            return Err(err_str(format!(
                "unknown Broadcom Bluetooth chip {:?} (4377, 4378, 4387 or 4388)",
                self.chip
            )));
        }
        let r = self.rev.as_bytes();
        if r.len() != 2 || !r[0].is_ascii_alphabetic() || !r[1].is_ascii_digit() {
            return Err(err_str(format!("stepping {:?}: a letter and a digit, as c2", self.rev)));
        }
        if !word(self.board, 32) || !self.vendor.is_none_or(|v| word(v, 16)) {
            return Err(err_str("board and vendor: letters, digits and '-' only"));
        }
        Ok(())
    }

    pub fn target_name(&self, ext: &str, vendor_tag: Option<&str>) -> String {
        match vendor_tag {
            Some(v) => format!(
                "brcmbt{}{}-{}-{}.{ext}",
                self.chip,
                self.rev.to_ascii_lowercase(),
                self.board.to_ascii_lowercase(),
                v.to_ascii_lowercase()
            ),
            None => format!(
                "brcmbt{}{}-{}.{ext}",
                self.chip,
                self.rev.to_ascii_lowercase(),
                self.board.to_ascii_lowercase()
            ),
        }
    }

    /// Date token of a matching macOS firmware filename, or `None` if it does not match.
    pub fn date_of(&self, name: &str, ext: &str) -> Option<u64> {
        let stem = name.strip_suffix(ext)?.strip_suffix('.')?;
        let mut tokens = stem.split('_');
        if !tokens.next()?.eq_ignore_ascii_case(&format!("BCM{}{}", self.chip, self.rev)) {
            return None;
        }
        let tokens: Vec<&str> = tokens.collect();
        let has = |want: &str| tokens.iter().any(|t| t.eq_ignore_ascii_case(want));
        if !has("PCIE") || !has(self.board) || !self.vendor.is_none_or(has) {
            return None;
        }
        tokens.last().and_then(|t| t.parse().ok()).or(Some(0))
    }
}

fn pick_brcm_file(source: &Path, sel: &BrcmSelection<'_>, ext: &str) -> Result<Option<PathBuf>> {
    let mut best: Vec<(u64, PathBuf)> = Vec::new();
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        let Some(date) = sel.date_of(&name, ext) else { continue };
        if name.contains("..") || name.contains('/') {
            return Err(err_str(format!("refusing source name {name:?}")));
        }
        let path = source.join(&name);
        let real = path.canonicalize()?;
        if !real.starts_with(source) || !real.is_file() {
            return Err(err_str(format!(
                "refusing {}: it leads outside the source folder or is not a file",
                path.display()
            )));
        }
        match best.first().map(|b| b.0) {
            Some(d) if d > date => {}
            Some(d) if d == date => best.push((date, real)),
            _ => best = vec![(date, real)],
        }
    }
    match best.len() {
        0 => Ok(None),
        1 => Ok(best.pop().map(|b| b.1)),
        n => Err(err_str(format!(
            "{n} .{ext} files match {}{} {} equally; pass --vendor to choose a module vendor",
            sel.chip, sel.rev, sel.board
        ))),
    }
}

pub fn collect_brcm_files(source: &Path, sel: &BrcmSelection<'_>) -> Result<Vec<(StagedBrcmFile, Vec<u8>)>> {
    sel.check()?;
    let source = source.canonicalize()?;
    if !source.is_dir() {
        return Err(err_str(format!("source {} is not a folder", source.display())));
    }
    if sel.vendor.is_some_and(|v| v.eq_ignore_ascii_case("all")) {
        let mut staged = Vec::new();
        let mut ptbs: Vec<(&str, PathBuf, Vec<u8>)> = Vec::new();
        for &vendor in &KNOWN_VENDORS {
            let sub = BrcmSelection { vendor: Some(vendor), ..*sel };
            let Some(bin_path) = pick_brcm_file(&source, &sub, "bin")? else { continue };
            let (bin_path, bin_bytes) = read_contained_regular_file(&source, &bin_path, MAX_BIN)?;
            staged.push((
                StagedBrcmFile {
                    source: bin_path,
                    name: sel.target_name("bin", Some(vendor)),
                    len: bin_bytes.len(),
                    sha256: Sha256::digest(&bin_bytes),
                },
                bin_bytes,
            ));
            if let Some(ptb_path) = pick_brcm_file(&source, &sub, "ptb")? {
                let (ptb_path, ptb_bytes) = read_contained_regular_file(&source, &ptb_path, MAX_PTB)?;
                ptbs.push((vendor, ptb_path, ptb_bytes));
            }
        }
        if staged.is_empty() {
            return Err(err_str(format!(
                "no vendor .bin for BCM{}{} board {} in {}",
                sel.chip,
                sel.rev.to_uppercase(),
                sel.board,
                source.display()
            )));
        }
        if sel.chip != "4377" && ptbs.is_empty() {
            return Err(err_str(format!(
                "no .ptb for BCM{}{} board {} in {}",
                sel.chip,
                sel.rev.to_uppercase(),
                sel.board,
                source.display()
            )));
        }
        let all_ptb_equal = ptbs.windows(2).all(|w| w[0].2 == w[1].2);
        if all_ptb_equal {
            if let Some((_, path, bytes)) = ptbs.into_iter().next() {
                staged.push((
                    StagedBrcmFile {
                        source: path,
                        name: sel.target_name("ptb", None),
                        len: bytes.len(),
                        sha256: Sha256::digest(&bytes),
                    },
                    bytes,
                ));
            }
        } else {
            for (vendor, path, bytes) in ptbs {
                staged.push((
                    StagedBrcmFile {
                        source: path,
                        name: sel.target_name("ptb", Some(vendor)),
                        len: bytes.len(),
                        sha256: Sha256::digest(&bytes),
                    },
                    bytes,
                ));
            }
        }
        return Ok(staged);
    }

    let mut staged = Vec::new();
    for (ext, max, required) in [("bin", MAX_BIN, true), ("ptb", MAX_PTB, sel.chip != "4377")] {
        let Some(path) = pick_brcm_file(&source, sel, ext)? else {
            if required {
                return Err(err_str(format!(
                    "no .{ext} for BCM{}{} board {} in {}",
                    sel.chip,
                    sel.rev.to_uppercase(),
                    sel.board,
                    source.display()
                )));
            }
            continue;
        };
        let (path, bytes) = read_contained_regular_file(&source, &path, max)?;
        staged.push((
            StagedBrcmFile {
                source: path,
                name: sel.target_name(ext, None),
                len: bytes.len(),
                sha256: Sha256::digest(&bytes),
            },
            bytes,
        ));
    }
    Ok(staged)
}

fn extract_ioreg_string_prop(text: &str, prop: &str) -> Option<String> {
    let needle = format!("\"{prop}\" =");
    for line in text.lines() {
        let Some(pos) = line.find(&needle) else { continue };
        let rhs = line[pos + needle.len()..].trim();
        // `<"sakhalin">` or `"sakhalin"`
        let inner = rhs.trim_start_matches('<').trim_end_matches('>').trim();
        if let Some(rest) = inner.strip_prefix('"') {
            if let Some(end) = rest.find('"') {
                let v = rest[..end].trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

fn json_string_field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start().strip_prefix('"')?;
    let end = after.find('"')?;
    Some(&after[..end])
}

/// Known Apple Silicon `hw.target` board mappings when `ioreg` does not expose `module-instance`.
fn known_hw_target_brcm(hw_target: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match hw_target.trim().to_ascii_uppercase().as_str() {
        "J773GAP" | "J773SAP" => Some(("4388", "c2", "sakhalin")),
        _ => None,
    }
}

/// Pure auto-detection of the host Mac's Broadcom Bluetooth chip, stepping, and board from
/// read-only `ioreg`, `system_profiler`, `hw.target`, and the available files in `source_dir`.
/// Returns `None` on Macs without a supported Broadcom PCIe controller (e.g. Apple N1).
pub fn detect_brcm_from_inputs(
    source_dir: &Path,
    ioreg_wlan: Option<&str>,
    ioreg_bt: Option<&str>,
    sp_json: Option<&str>,
    hw_target: Option<&str>,
) -> Option<BrcmSelectionOwned> {
    if let Some(sp) = sp_json {
        if let Some(chipset) = json_string_field(sp, "controller_chipset") {
            let lower = chipset.to_ascii_lowercase();
            if lower.contains("apple") && !lower.contains("43") && !lower.contains("bcm") {
                return None;
            }
        }
    }
    let combined_ioreg = format!("{}\n{}", ioreg_bt.unwrap_or(""), ioreg_wlan.unwrap_or(""));
    let lower_ioreg = combined_ioreg.to_ascii_lowercase();

    let mut chip: Option<&str> = None;
    if lower_ioreg.contains("5f72") || lower_ioreg.contains("4388") {
        chip = Some("4388");
    } else if lower_ioreg.contains("5f71") || lower_ioreg.contains("4387") {
        chip = Some("4387");
    } else if lower_ioreg.contains("5f69") || lower_ioreg.contains("4378") {
        chip = Some("4378");
    } else if lower_ioreg.contains("5fa0") || lower_ioreg.contains("4377") {
        chip = Some("4377");
    }
    if chip.is_none() {
        if let Some(sp) = sp_json {
            if let Some(cs) = json_string_field(sp, "controller_chipset") {
                for cand in ["4388", "4387", "4378", "4377"] {
                    if cs.contains(cand) {
                        chip = Some(cand);
                        break;
                    }
                }
            }
        }
    }

    let mut board = ioreg_wlan
        .and_then(|s| extract_ioreg_string_prop(s, "module-instance"))
        .or_else(|| ioreg_bt.and_then(|s| extract_ioreg_string_prop(s, "module-instance")))
        .or_else(|| {
            ioreg_bt
                .and_then(|s| extract_ioreg_string_prop(s, "board-type"))
                .and_then(|bt| bt.rsplit(',').next().map(str::to_string))
        });

    let mut hinted_rev: Option<&str> = None;
    if let Some((k_chip, k_rev, k_board)) = hw_target.and_then(known_hw_target_brcm) {
        // Apple's IODeviceTree often puts a fallback compatible string (e.g. `wlan-pcie,bcm4387`)
        // on newer silicon such as BCM4388C2; prefer the verified target chip or matching files.
        chip = Some(k_chip);
        if board.is_none() {
            board = Some(k_board.to_string());
        }
        hinted_rev = Some(k_rev);
    }

    let board = board?.to_ascii_lowercase();
    let fw_ver = sp_json
        .and_then(|sp| json_string_field(sp, "controller_firmwareVersion"))
        .map(str::to_string);

    let scan_chip = |cand_chip: &str| -> Vec<(String, bool)> {
        let prefix = format!("BCM{cand_chip}");
        let mut found: Vec<(String, bool)> = Vec::new();
        if let Ok(entries) = fs::read_dir(source_dir) {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
                let Some(stem) = name.strip_suffix(".bin") else { continue };
                let mut toks = stem.split('_');
                let Some(head) = toks.next() else { continue };
                if head.len() != prefix.len() + 2 || !head[..prefix.len()].eq_ignore_ascii_case(&prefix) {
                    continue;
                }
                let rev = head[prefix.len()..].to_ascii_lowercase();
                let rb = rev.as_bytes();
                if !rb[0].is_ascii_alphabetic() || !rb[1].is_ascii_digit() {
                    continue;
                }
                let rest: Vec<&str> = toks.collect();
                let has = |w: &str| rest.iter().any(|t| t.eq_ignore_ascii_case(w));
                if !has("PCIE") || !has(&board) {
                    continue;
                }
                let ver_match = fw_ver.as_deref().is_some_and(|fv| {
                    rest.first().is_some_and(|v| !v.is_empty() && fv.contains(v))
                });
                found.push((rev, ver_match));
            }
        }
        found
    };

    // Inspect available `BCM<chip><rev>_*_PCIE_*_<board>_*.bin` files to pick the exact chip/stepping.
    let mut chip = chip;
    let mut candidates = chip.map(scan_chip).unwrap_or_default();
    if candidates.is_empty() {
        for cand in ["4388", "4387", "4378", "4377"] {
            let found = scan_chip(cand);
            if !found.is_empty() {
                chip = Some(cand);
                candidates = found;
                break;
            }
        }
    }
    let chip = chip?;

    let rev = if let Some((r, _)) = candidates.iter().find(|(_, m)| *m) {
        r.clone()
    } else if let Some(h) = hinted_rev.filter(|h| candidates.is_empty() || candidates.iter().any(|(r, _)| r == h)) {
        h.to_string()
    } else {
        candidates.sort_by(|a, b| a.0.cmp(&b.0));
        candidates.last().map(|(r, _)| r.clone())?
    };

    Some(BrcmSelectionOwned {
        chip: chip.to_string(),
        rev,
        board,
        vendor: Some("all".to_string()),
    })
}

/// Auto-detects the running Mac's Broadcom Bluetooth firmware selection (read-only).
pub fn detect_host_brcm_selection(source_dir: &Path, hw_target: Option<&str>) -> Option<BrcmSelectionOwned> {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        let run = |prog: &str, args: &[&str]| -> Option<String> {
            let out = Command::new(prog).args(args).output().ok()?;
            out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let ioreg_wlan = run("/usr/sbin/ioreg", &["-p", "IODeviceTree", "-r", "-n", "wlan", "-d", "1"]);
        let ioreg_bt = run("/usr/sbin/ioreg", &["-p", "IODeviceTree", "-r", "-n", "bluetooth", "-d", "1"]);
        let sp_json = run("/usr/sbin/system_profiler", &["SPBluetoothDataType", "-json"]);
        let target = hw_target
            .map(str::to_string)
            .or_else(|| run("/usr/sbin/sysctl", &["-n", "hw.target"]).map(|s| s.trim().to_string()));
        detect_brcm_from_inputs(
            source_dir,
            ioreg_wlan.as_deref(),
            ioreg_bt.as_deref(),
            sp_json.as_deref(),
            target.as_deref(),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (source_dir, hw_target);
        None
    }
}

/// Copies the selected Broadcom `.bin`/`.ptb` files and `SHA256SUMS` into `<target>/firmware/brcm/`.
pub fn stage_brcm_firmware(
    source: &Path,
    target_root: &Path,
    sel: &BrcmSelection<'_>,
) -> Result<Vec<StagedBrcmFile>> {
    sel.check()?;
    let source = source.canonicalize()?;
    if !source.is_dir() {
        return Err(err_str(format!("source {} is not a folder", source.display())));
    }
    let target = check_target_root(target_root)?;
    if target.starts_with(&source) || source.starts_with(&target) {
        return Err(InstallerError::InvalidTargetPath(format!(
            "refusing {}: the target and firmware source overlap",
            target.display()
        )));
    }
    let staged = collect_brcm_files(&source, sel)?;
    let dir = AssetDir::open(&target, BRCM_TARGET_SUBDIR)?;
    let mut sums = String::new();
    for (f, bytes) in &staged {
        atomic_write_mode(&dir.path.join(&f.name), bytes, 0o644)?;
        sums.push_str(&format!("{}  {}\n", hex(&f.sha256), f.name));
    }
    atomic_write_mode(&dir.path.join(BRCM_MANIFEST), sums.as_bytes(), 0o644)?;
    Ok(staged.into_iter().map(|(f, _)| f).collect())
}

/// Injects the selected Broadcom `.bin`/`.ptb` files and `SHA256SUMS` into a store image.
pub fn stage_brcm_firmware_into_store(
    source: &Path,
    store_path: &Path,
    sel: &BrcmSelection<'_>,
) -> Result<Vec<StagedBrcmFile>> {
    let staged = collect_brcm_files(source, sel)?;
    let mut sums = String::new();
    let mut keys: Vec<(String, Vec<u8>)> = Vec::with_capacity(staged.len() + 1);
    for (f, bytes) in &staged {
        sums.push_str(&format!("{}  {}\n", hex(&f.sha256), f.name));
        keys.push((format!("/{BRCM_TARGET_SUBDIR}/{}", f.name), bytes.clone()));
    }
    keys.push((format!("/{BRCM_TARGET_SUBDIR}/{BRCM_MANIFEST}"), sums.into_bytes()));
    let refs: Vec<(&str, &[u8])> = keys.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
    put_kv_into_store_file(store_path, &refs)?;
    Ok(staged.into_iter().map(|(f, _)| f).collect())
}

// =================================================================================================
// 3. macOS 26/27 Bluetooth paired key extraction & staging (/etc/bt/paired.bin + /etc/bt/bd_addr)
// =================================================================================================

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceMeta {
    /// Peer address in display order (MSB-first).
    pub addr_be: [u8; 6],
    pub name: String,
    pub identity: DeviceIdentity,
    pub cod: u32,
}

#[derive(Clone, Debug, Default)]
pub struct BtKeyExtractReport {
    pub devices: Vec<PairedDevice>,
    pub local_mac: Option<[u8; 6]>,
    pub keychain_items_seen: usize,
    pub keychain_access_denied: usize,
    pub keychain_parse_skipped: usize,
    pub connected_inputs: usize,
    pub matched_inputs: usize,
}

#[cfg(any(test, target_os = "macos"))]
fn connected_inputs(json: &str, meta: &[DeviceMeta]) -> Vec<[u8; 6]> {
    use makepad_strict_json::Value;
    let Ok(data) = makepad_strict_json::parse(json.as_bytes()) else { return Vec::new() };
    let Some(Value::Arr(controllers)) = data.get("SPBluetoothDataType") else { return Vec::new() };
    let mut peers = Vec::new();
    for controller in controllers {
        let Some(Value::Arr(devices)) = controller.get("device_connected") else { continue };
        for device in devices {
            let Value::Obj(fields) = device else { continue };
            for (_, entry) in fields {
                let Some(addr) = entry.get("device_address").and_then(Value::as_str).and_then(parse_mac_be) else { continue };
                if meta.iter().any(|d| d.addr_be == addr && d.cod != 0) && !peers.contains(&addr) {
                    peers.push(addr);
                }
            }
        }
    }
    peers
}

// Each secret read can trigger a separate approval. Match only the peer, never
// the local address in a BluetoothLE account, before requesting a key.
#[cfg(any(test, target_os = "macos"))]
fn input_accounts(accounts: Vec<(String, String)>, inputs: &[[u8; 6]]) -> Vec<(String, String)> {
    let mut selected = Vec::new();
    for (service, account) in accounts {
        let peer = if service == "BluetoothLE" {
            parse_ble_account(&account).map(|(peer, _)| peer)
        } else {
            parse_mac_be(&account)
        };
        let row = (service, account);
        if peer.is_some_and(|p| inputs.contains(&p)) && !selected.contains(&row) {
            selected.push(row);
        }
    }
    selected
}

fn require_fresh_inputs(report: &BtKeyExtractReport) -> Result<()> {
    if report.connected_inputs == 0 || report.matched_inputs != report.connected_inputs || report.devices.is_empty() {
        return Err(err_str(format!(
            "Bluetooth sync stopped. Read {}/{} connected input devices. {} Keychain items, {} denied or unavailable, {} unrecognized. Saved pairings unchanged.",
            report.matched_inputs, report.connected_inputs, report.keychain_items_seen,
            report.keychain_access_denied, report.keychain_parse_skipped,
        )));
    }
    Ok(())
}

/// Parses `"AA:BB:CC:DD:EE:FF"` or `"AA-BB-CC-DD-EE-FF"` into MSB-first bytes.
pub fn parse_mac_be(s: &str) -> Option<[u8; 6]> {
    let s = s.trim();
    let sep = if s.contains(':') { ':' } else if s.contains('-') { '-' } else { return None };
    let mut out = [0u8; 6];
    let mut parts = s.split(sep);
    for slot in &mut out {
        let hex_byte = parts.next()?;
        if hex_byte.len() != 2 {
            return None;
        }
        *slot = u8::from_str_radix(hex_byte, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(out)
}

/// Converts display/MSB-first MAC bytes into Bluetooth HCI LSB-first wire order.
pub fn mac_be_to_hci_le(mut mac: [u8; 6]) -> [u8; 6] {
    mac.reverse();
    mac
}

/// Parses a hex byte sequence with optional `-`, `:`, `0x`, or whitespace separators.
pub fn parse_hex_bytes(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    let s = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    let hex_bytes: Vec<u8> = s
        .bytes()
        .filter(|b| !matches!(b, b'-' | b':' | b' ' | b'\t' | b'\r' | b'\n'))
        .collect();
    if hex_bytes.is_empty() || hex_bytes.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex_bytes.len() / 2);
    for pair in hex_bytes.chunks_exact(2) {
        let pair_str = std::str::from_utf8(pair).ok()?;
        out.push(u8::from_str_radix(pair_str, 16).ok()?);
    }
    Some(out)
}

/// Standard RFC 4648 Base64 decoder ignoring ASCII whitespace (for XML plist `<data>`).
pub fn decode_base64(s: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for q in clean.chunks_exact(4) {
        let a = val(q[0])?;
        let b = val(q[1])?;
        out.push((a << 2) | (b >> 4));
        if q[2] != b'=' {
            let c = val(q[2])?;
            out.push((b << 4) | (c >> 2));
            if q[3] != b'=' {
                let d = val(q[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

fn plist_dict_get_ci<'a>(plist: &'a Plist, keys: &[&str]) -> Option<&'a Plist> {
    let Plist::Dict(entries) = plist else { return None };
    for want in keys {
        if let Some((_, val)) = entries.iter().find(|(k, _)| k.eq_ignore_ascii_case(want)) {
            return Some(val);
        }
    }
    None
}

fn plist_val_16_bytes(val: &Plist) -> Option<[u8; 16]> {
    let raw = match val {
        Plist::Other(b64) => decode_base64(b64)?,
        Plist::Str(s) => parse_hex_bytes(s).or_else(|| decode_base64(s))?,
        _ => return None,
    };
    if raw.len() == 16 {
        raw.try_into().ok()
    } else {
        None
    }
}

fn plist_val_u64(val: &Plist, width: usize) -> Option<u64> {
    match val {
        Plist::Int(n) => Some(*n as u64),
        Plist::Other(b64) => {
            let b = decode_base64(b64)?;
            if b.len() == width {
                let mut buf = [0u8; 8];
                buf[..width].copy_from_slice(&b);
                return Some(u64::from_le_bytes(buf));
            }
            None
        }
        Plist::Str(s) => {
            let t = s.trim();
            let is_hex_blob = t.len() == width * 2
                || t.starts_with("0x")
                || t.starts_with("0X")
                || t.contains(':')
                || t.contains('-')
                || t.contains(' ');
            if is_hex_blob {
                if let Some(b) = parse_hex_bytes(t).filter(|b| b.len() == width) {
                    let mut buf = [0u8; 8];
                    buf[..width].copy_from_slice(&b);
                    return Some(u64::from_le_bytes(buf));
                }
            }
            if let Ok(n) = t.parse::<u64>() {
                return Some(n);
            }
            parse_hex_bytes(t).filter(|b| b.len() == width).map(|b| {
                let mut buf = [0u8; 8];
                buf[..width].copy_from_slice(&b);
                u64::from_le_bytes(buf)
            })
        }
        _ => None,
    }
}

/// Parses a macOS System Keychain `MobileBluetooth` / `BluetoothLinkKeys` XML plist into a Classic
/// BR/EDR [`PairedDevice`].
pub fn parse_mobile_bluetooth_entry(
    acct: &str,
    plist_xml: &str,
    reverse_link_key: bool,
) -> Option<PairedDevice> {
    let mac_be = parse_mac_be(acct)?;
    let root = parse_plist(plist_xml).ok()?;
    let mut key = plist_dict_get_ci(&root, &["LinkKey", "Key"]).and_then(plist_val_16_bytes)?;
    if reverse_link_key {
        key.reverse();
    }
    let key_type = plist_dict_get_ci(&root, &["LinkKeyType", "KeyType"])
        .and_then(|v| plist_val_u64(v, 1))
        .unwrap_or(4) as u8;
    Some(PairedDevice::new(mac_be_to_hci_le(mac_be), BondTransport::BrEdr { link_key: key, key_type }))
}

/// Parses a raw 16-byte or 32-hex-char `MobileBluetooth` keychain payload directly as a BR/EDR link key.
pub fn parse_raw_br_edr_link_key(
    acct: &str,
    raw: &[u8],
    reverse_link_key: bool,
) -> Option<PairedDevice> {
    let mac_be = parse_mac_be(acct)?;
    let bytes = if raw.len() == 16 {
        raw.to_vec()
    } else if let Ok(text) = std::str::from_utf8(raw) {
        let trimmed = text.trim();
        let decoded = parse_hex_bytes(trimmed)?;
        if decoded.len() != 16 {
            return None;
        }
        decoded
    } else {
        return None;
    };
    let mut key: [u8; 16] = bytes.try_into().ok()?;
    if reverse_link_key {
        key.reverse();
    }
    Some(PairedDevice::new(mac_be_to_hci_le(mac_be), BondTransport::BrEdr { link_key: key, key_type: 4 }))
}

/// Parses legacy `/Library/Preferences/com.apple.Bluetooth.plist` XML containing a top-level
/// `LinkKeys` dict (`{ "<controller-mac>": { "<peer-mac>": <16-byte data> } }`).
pub fn parse_legacy_bluetooth_plist_link_keys(
    plist_xml: &str,
    reverse_link_key: bool,
) -> Vec<PairedDevice> {
    let Ok(root) = parse_plist(plist_xml) else { return Vec::new() };
    let Some(Plist::Dict(controllers)) = plist_dict_get_ci(&root, &["LinkKeys"]) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (_ctrl_mac, peers) in controllers {
        let Plist::Dict(peer_map) = peers else { continue };
        for (peer_mac_str, val) in peer_map {
            let Some(mac_be) = parse_mac_be(peer_mac_str) else { continue };
            let Some(mut key) = plist_val_16_bytes(val) else { continue };
            if reverse_link_key {
                key.reverse();
            }
            out.push(PairedDevice::new(
                mac_be_to_hci_le(mac_be),
                BondTransport::BrEdr { link_key: key, key_type: 4 },
            ));
        }
    }
    out
}

/// Parses a macOS System Keychain `BluetoothLE` account (`"Public <local> Random <peer>"`,
/// `"Random <local> Random <peer>"`, `"Public <local> Public <peer>"`, `"<kind> <peer>"`, or `"<peer>"`).
pub fn parse_ble_account(acct: &str) -> Option<([u8; 6], u8)> {
    let tokens: Vec<&str> = acct.split_whitespace().collect();
    match tokens.as_slice() {
        [_, _, kind, peer] => {
            let addr_type = if kind.eq_ignore_ascii_case("random") { 1 } else { 0 };
            Some((parse_mac_be(peer)?, addr_type))
        }
        [kind, peer] => {
            let addr_type = if kind.eq_ignore_ascii_case("random") { 1 } else { 0 };
            Some((parse_mac_be(peer)?, addr_type))
        }
        [peer] => Some((parse_mac_be(peer)?, 1)),
        _ => None,
    }
}

/// Parses a macOS System Keychain `BluetoothLE` XML plist into a BLE [`PairedDevice`].
/// Supports flat keys (`RemoteLTK`/`LTK`/`PeerLTK`/`LocalLTK`) as well as nested
/// `LongTermKey` / `RemoteLongTermKey` / `LocalLongTermKey` dicts (`Key`/`EDIV`/`RAND`).
pub fn parse_bluetooth_le_entry(acct: &str, plist_xml: &str) -> Option<PairedDevice> {
    let (mac_be, addr_type) = parse_ble_account(acct)?;
    let root = parse_plist(plist_xml).ok()?;

    let mut ltk = plist_dict_get_ci(&root, &["RemoteLTK", "LTK", "PeerLTK", "LocalLTK"])
        .and_then(plist_val_16_bytes);
    let mut ediv = plist_dict_get_ci(&root, &["RemoteEDIV", "EDIV", "LocalEDIV"])
        .and_then(|v| plist_val_u64(v, 2));
    let mut rand = plist_dict_get_ci(&root, &["RemoteRAND", "RemoteRand", "RAND", "Rand", "ERand", "LocalRAND"])
        .and_then(|v| plist_val_u64(v, 8));

    if ltk.is_none() {
        for container_key in ["RemoteLongTermKey", "LongTermKey", "LocalLongTermKey"] {
            if let Some(sub) = plist_dict_get_ci(&root, &[container_key]) {
                if let Some(k) = plist_val_16_bytes(sub) {
                    ltk = Some(k);
                    break;
                }
                if let Some(k) = plist_dict_get_ci(sub, &["Key", "LTK"]).and_then(plist_val_16_bytes) {
                    ltk = Some(k);
                    if ediv.is_none() {
                        ediv = plist_dict_get_ci(sub, &["EDIV"]).and_then(|v| plist_val_u64(v, 2));
                    }
                    if rand.is_none() {
                        rand = plist_dict_get_ci(sub, &["RAND", "Rand", "ERand"])
                            .and_then(|v| plist_val_u64(v, 8));
                    }
                    break;
                }
            }
        }
    }

    let ltk = ltk?;
    Some(PairedDevice::new(
        mac_be_to_hci_le(mac_be),
        BondTransport::Ble {
            addr_type,
            ltk,
            ediv: ediv.unwrap_or(0) as u16,
            rand: rand.unwrap_or(0),
        },
    ))
}

fn parse_hex_u16(s: &str) -> Option<u16> {
    let s = s.trim();
    let hex_str = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    let tok = hex_str.split_whitespace().next()?;
    u16::from_str_radix(tok, 16).ok()
}

/// Extracts the local controller Bluetooth MAC (`controller_address`, MSB-first network order)
/// from `system_profiler SPBluetoothDataType -json`.
pub fn parse_controller_address_json(json: &str) -> Option<[u8; 6]> {
    json_string_field(json, "controller_address").and_then(parse_mac_be)
}

/// Extracts paired device names and VID/PID/CoD from `system_profiler SPBluetoothDataType -json`.
pub fn parse_system_profiler_json(json: &str) -> Vec<DeviceMeta> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = json[cursor..].find("\"device_address\"") {
        let at = cursor + rel;
        let block_start = json[..at].rfind('{').unwrap_or(0);
        let block_end = json[at..].find('}').map(|e| at + e).unwrap_or(json.len());
        let block = &json[block_start..block_end];
        cursor = block_end.min(json.len());

        let Some(addr_str) = json_string_field(block, "device_address") else { continue };
        let Some(addr_be) = parse_mac_be(addr_str) else { continue };
        let name = json[..block_start]
            .trim_end()
            .strip_suffix(':')
            .map(str::trim_end)
            .and_then(|s| s.strip_suffix('"'))
            .and_then(|s| s.rfind('"').map(|q| s[q + 1..].to_string()))
            .unwrap_or_default();
        let vid = json_string_field(block, "device_vendorID").and_then(parse_hex_u16).unwrap_or(0);
        let pid = json_string_field(block, "device_productID").and_then(parse_hex_u16).unwrap_or(0);
        let minor = json_string_field(block, "device_minorType").unwrap_or_default().to_ascii_lowercase();
        let name_lower = name.to_ascii_lowercase();
        let cod = if minor.contains("keyboard") || (minor.is_empty() && name_lower.contains("keyboard")) {
            0x002540
        } else if minor.contains("trackpad")
            || minor.contains("mouse")
            || minor.contains("pointing")
            || (minor.is_empty() && (name_lower.contains("trackpad") || name_lower.contains("mouse")))
        {
            0x002580
        } else {
            0
        };
        let vendor_source = if vid == 0x004C { 1 } else if vid != 0 { 2 } else { 0 };
        out.push(DeviceMeta {
            addr_be,
            name,
            identity: DeviceIdentity { vendor_source, vendor_id: vid, product_id: pid, version: 0 },
            cod,
        });
    }
    out
}

/// Merges `system_profiler` metadata into parsed [`PairedDevice`] records.
pub fn apply_metadata(devices: &mut [PairedDevice], meta: &[DeviceMeta]) {
    for d in devices {
        let mut be = d.addr;
        be.reverse();
        if let Some(m) = meta.iter().find(|m| m.addr_be == be) {
            if !m.name.is_empty() {
                d.set_name(&m.name);
            }
            if m.identity.vendor_id != 0 || m.identity.product_id != 0 {
                d.identity = m.identity;
            }
            if m.cod != 0 {
                d.cod = m.cod;
            }
        }
    }
}

fn dedup_devices(devices: Vec<PairedDevice>) -> Vec<PairedDevice> {
    let mut out: Vec<PairedDevice> = Vec::with_capacity(devices.len());
    for d in devices {
        if let Some(existing) = out.iter_mut().find(|e| e.addr == d.addr && e.is_ble() == d.is_ble()) {
            if existing.name().is_empty() && !d.name().is_empty() {
                existing.set_name(d.name());
            }
            if existing.identity.vendor_id == 0 && d.identity.vendor_id != 0 {
                existing.identity = d.identity;
            }
            if existing.cod == 0 && d.cod != 0 {
                existing.cod = d.cod;
            }
        } else {
            out.push(d);
        }
    }
    out
}

fn parse_keychain_blob_value(line: &str, key: &str) -> Option<String> {
    let prefix = format!("\"{key}\"<blob>=");
    let rest = line.strip_prefix(&prefix)?;
    if let Some(quoted) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return Some(quoted.to_string());
    }
    // `security dump-keychain` sometimes emits `0x4142...  "AB..."`
    if let Some(hex_part) = rest.strip_prefix("0x") {
        let hex_tok = hex_part.split_whitespace().next()?;
        let bytes = parse_hex_bytes(hex_tok)?;
        return String::from_utf8(bytes).ok();
    }
    None
}

/// Parses `security dump-keychain` text to list `(service, account)` pairs for Bluetooth key items
/// without touching any secret payload.
pub fn parse_keychain_dump_accounts(dump: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for block in dump.split("keychain: ") {
        let mut svce = None;
        let mut acct = None;
        for line in block.lines() {
            let s = line.trim();
            if let Some(v) = parse_keychain_blob_value(s, "svce") {
                svce = Some(v);
            } else if let Some(v) = parse_keychain_blob_value(s, "acct") {
                acct = Some(v);
            }
        }
        if let (Some(s), Some(a)) = (svce, acct) {
            if matches!(s.as_str(), "MobileBluetooth" | "BluetoothLE" | "BluetoothLinkKeys") {
                out.push((s, a));
            }
        }
    }
    out
}

/// Reads pre-exported XML plist files from `dir` (filenames `<mac>.plist` for Classic or
/// `le-<type>-<mac>.plist` for BLE) — used for offline staging and tests.
pub fn load_bt_keys_from_xml_dir(dir: &Path, reverse_link_key: bool) -> Result<Vec<PairedDevice>> {
    let mut devices = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(stem) = name.strip_suffix(".plist") else { continue };
        let xml = fs::read_to_string(&path)?;
        if let Some(rest) = stem.strip_prefix("le-") {
            let acct = rest.replace('_', " ");
            if let Some(d) = parse_bluetooth_le_entry(&acct, &xml) {
                devices.push(d);
            }
        } else if let Some(d) = parse_mobile_bluetooth_entry(stem, &xml, reverse_link_key) {
            devices.push(d);
        }
    }
    Ok(dedup_devices(devices))
}

#[cfg(target_os = "macos")]
fn convert_keychain_payload_to_xml(raw: &[u8]) -> Option<String> {
    if raw.starts_with(b"<?xml") || raw.starts_with(b"<plist") {
        return String::from_utf8(raw.to_vec()).ok();
    }
    let binary = if raw.starts_with(b"bplist") {
        raw.to_vec()
    } else if let Ok(hex_str) = std::str::from_utf8(raw) {
        let decoded = parse_hex_bytes(hex_str)?;
        if decoded.starts_with(b"bplist") {
            decoded
        } else if decoded.starts_with(b"<?xml") || decoded.starts_with(b"<plist") {
            return String::from_utf8(decoded).ok();
        } else {
            return None;
        }
    } else {
        return None;
    };
    let mut child = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "-o", "-", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&binary).ok()?;
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

/// Reads macOS Bluetooth paired Classic BR/EDR and BLE bonds from `System.keychain` (with legacy
/// `com.apple.Bluetooth.plist` fallback) and merges `system_profiler` metadata & local `BD_ADDR`.
/// Secret key material and MAC addresses are never printed or returned in error strings.
pub fn load_bt_keys_from_macos(reverse_link_key: bool) -> Result<BtKeyExtractReport> {
    read_macos_bonds(reverse_link_key, false)
}

#[cfg(target_os = "macos")]
fn read_macos_bonds(reverse_link_key: bool, connected_only: bool) -> Result<BtKeyExtractReport> {
    use std::process::Command;
    let mut local_mac = None;
    let mut meta = Vec::new();
    let mut inputs = Vec::new();
    if let Ok(sp) = Command::new("/usr/sbin/system_profiler")
        .args(["SPBluetoothDataType", "-json"])
        .output()
    {
        if sp.status.success() {
            let text = String::from_utf8_lossy(&sp.stdout);
            local_mac = parse_controller_address_json(&text);
            meta = parse_system_profiler_json(&text);
            inputs = connected_inputs(&text, &meta);
        }
    }

    if connected_only && inputs.is_empty() {
        return Ok(BtKeyExtractReport::default());
    }
    let dump = Command::new("/usr/bin/security")
        .args(["dump-keychain", "/Library/Keychains/System.keychain"])
        .output()?;
    if !dump.status.success() {
        return Err(InstallerError::ToolFailed {
            tool: "security",
            detail: "dump-keychain on System.keychain failed".into(),
        });
    }
    let mut accounts = parse_keychain_dump_accounts(&String::from_utf8_lossy(&dump.stdout));
    if connected_only {
        accounts = input_accounts(accounts, &inputs);
    } else if !meta.is_empty() {
        let filtered: Vec<_> = accounts
            .iter()
            .filter(|(_, acct)| {
                acct.split_whitespace()
                    .filter_map(parse_mac_be)
                    .any(|mac| meta.iter().any(|m| m.addr_be == mac))
            })
            .cloned()
            .collect();
        if !filtered.is_empty() {
            accounts = filtered;
        }
    }
    accounts.sort_by_key(|(_, acct)| !acct.split_whitespace().filter_map(parse_mac_be).any(|mac| inputs.contains(&mac)));
    let total = accounts.len();
    let mut report = BtKeyExtractReport {
        keychain_items_seen: total,
        local_mac,
        ..Default::default()
    };

    for (idx, (svce, acct)) in accounts.into_iter().enumerate() {
        if connected_only && svce != "BluetoothLE" && parse_mac_be(&acct).is_some_and(|peer| {
            report.devices.iter().any(|d| !d.is_ble() && d.addr == mac_be_to_hci_le(peer))
        }) {
            continue;
        }
        let out = Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                &svce,
                "-a",
                &acct,
                "-w",
                "/Library/Keychains/System.keychain",
            ])
            .output()?;
        if !out.status.success() {
            // Stop immediately on denial or cancellation rather than looping through repeated prompts.
            report.keychain_access_denied += total.saturating_sub(idx);
            break;
        }
        let parsed = if svce == "BluetoothLE" {
            convert_keychain_payload_to_xml(&out.stdout)
                .and_then(|xml| parse_bluetooth_le_entry(&acct, &xml))
        } else {
            convert_keychain_payload_to_xml(&out.stdout)
                .and_then(|xml| parse_mobile_bluetooth_entry(&acct, &xml, reverse_link_key))
                .or_else(|| parse_raw_br_edr_link_key(&acct, &out.stdout, reverse_link_key))
        };
        match parsed {
            Some(d) => report.devices.push(d),
            None => report.keychain_parse_skipped += 1,
        }
    }

    // Count only current Keychain matches. Legacy and cached records may precede a re-pair.
    report.connected_inputs = inputs.len();
    report.matched_inputs = inputs.iter().filter(|&&peer|
        report.devices.iter().any(|d| d.addr == mac_be_to_hci_le(peer))
    ).count();

    // Legacy macOS fallback: if no BR/EDR keys were found in System.keychain, check com.apple.Bluetooth.plist.
    if !connected_only && !report.devices.iter().any(|d| !d.is_ble()) {
        let legacy = Path::new("/Library/Preferences/com.apple.Bluetooth.plist");
        if legacy.is_file() {
            if let Ok(out) = Command::new("/usr/bin/plutil")
                .args(["-convert", "xml1", "-o", "-", "/Library/Preferences/com.apple.Bluetooth.plist"])
                .output()
            {
                if out.status.success() {
                    if let Ok(xml) = String::from_utf8(out.stdout) {
                        report.devices.extend(parse_legacy_bluetooth_plist_link_keys(&xml, reverse_link_key));
                    }
                }
            }
        }
    }

    report.devices = dedup_devices(report.devices);
    apply_metadata(&mut report.devices, &meta);

    Ok(report)
}

#[cfg(not(target_os = "macos"))]
fn read_macos_bonds(_reverse_link_key: bool, _connected_only: bool) -> Result<BtKeyExtractReport> {
    Err(err_str(
        "--from-macos is only supported on macOS (use --from-xml-dir on other hosts)",
    ))
}

/// Writes `MKPBT001` paired-device blob to `<target>/etc/bt/paired.bin` (and optional local
/// `BD_ADDR` to `<target>/etc/bt/bd_addr`) with `0700`/`0600` permissions.
pub fn write_bt_keys_to_target(
    target_root: &Path,
    blob: &[u8],
    local_mac: Option<[u8; 6]>,
) -> Result<PathBuf> {
    let root = check_target_root(target_root)?;
    let dir = AssetDir::open(&root, "etc/bt")?;
    set_dir_mode(&dir.path, 0o700);
    let dest = dir.path.join("paired.bin");
    atomic_write_mode(&dest, blob, 0o600)?;
    if let Some(mac) = local_mac {
        atomic_write_mode(&dir.path.join("bd_addr"), &mac, 0o600)?;
    }
    Ok(root.join(BT_PAIRED_REL_PATH))
}

/// Injects `/etc/bt/paired.bin` (and optional `/etc/bt/bd_addr`) into a store image.
pub fn write_bt_keys_into_store(
    store_path: &Path,
    blob: &[u8],
    local_mac: Option<[u8; 6]>,
) -> Result<()> {
    let mut entries: Vec<(&str, &[u8])> = vec![(PAIRED_DB_PATH, blob)];
    if let Some(ref mac) = local_mac {
        entries.push((BT_BD_ADDR_STORE_PATH, mac.as_slice()));
    }
    put_kv_into_store_file(store_path, &entries)
}

// =================================================================================================
// 4. DeskLink fleet identity & hostname staging (/etc/fleet/* + /etc/hostname)
// =================================================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedFleetIdentity {
    pub files: Vec<String>,
    pub hostname: Option<String>,
}

#[cfg(target_os = "macos")]
fn sanitize_hostname(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches(".local").trim();
    if trimmed.is_empty() || trimmed.len() > 63 {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Extracts the node name field from an `mkid1.<name>.<...>` DeskLink fleet credential, if present.
pub fn parse_fleet_cred_node_name(cred_text: &str) -> Option<String> {
    let line = cred_text.lines().next()?.trim();
    let rest = line.strip_prefix("mkid1.")?;
    let (name, _) = rest.split_once('.')?;
    (!name.is_empty() && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')))
        .then(|| name.to_owned())
}

/// Detects the Mac's short local hostname (`scutil --get LocalHostName`, fallback `hostname -s`).
pub fn detect_host_hostname() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        for (prog, args) in [
            ("/usr/sbin/scutil", &["--get", "LocalHostName"][..]),
            ("/bin/hostname", &["-s"][..]),
        ] {
            if let Ok(out) = Command::new(prog).args(args).output() {
                if out.status.success() {
                    if let Some(name) = sanitize_hostname(&String::from_utf8_lossy(&out.stdout)) {
                        return Some(name);
                    }
                }
            }
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Resolves the console/invoking user's home directory even when running under `sudo` or as the
/// elevated root helper (`owner_uid = Some(uid)`).
pub fn resolve_user_home(owner_uid: Option<u32>) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        use std::process::Command;
        let lookup_user_home = |user: &str| -> Option<PathBuf> {
            if user.is_empty() || user == "root" || user.contains(['/', ':', ' ']) {
                return None;
            }
            if let Ok(out) = Command::new("/usr/bin/dscl")
                .args(["/Local/Default", "-read", &format!("/Users/{user}"), "NFSHomeDirectory"])
                .output()
            {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    if let Some(dir) = text.trim().strip_prefix("NFSHomeDirectory:").map(str::trim) {
                        let p = PathBuf::from(dir);
                        if p.is_dir() {
                            return Some(p);
                        }
                    }
                }
            }
            let fallback = PathBuf::from("/Users").join(user);
            fallback.is_dir().then_some(fallback)
        };

        if let Some(uid) = owner_uid {
            if let Ok(user) = crate::elevated::console_admin(uid) {
                if let Some(home) = lookup_user_home(&user) {
                    if fs::metadata(&home).is_ok_and(|m| m.uid() == uid) {
                        return Some(home);
                    }
                }
            }
        }
        if let Ok(sudo_user) = std::env::var("SUDO_USER") {
            if let Some(home) = lookup_user_home(&sudo_user) {
                return Some(home);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = owner_uid;

    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p != Path::new("/var/root") && p.is_dir())
}

/// Default DeskLink fleet directory for the given home (`<home>/.makepad/fleet`).
pub fn default_fleet_dir(owner_uid: Option<u32>) -> Option<PathBuf> {
    resolve_user_home(owner_uid).map(|h| h.join(".makepad/fleet"))
}

fn collect_fleet_entries(
    fleet_dir: &Path,
    hostname_override: Option<&str>,
) -> Result<Option<(Vec<(String, Vec<u8>, u32)>, Option<String>)>> {
    if !fleet_dir.exists() {
        return Ok(None);
    }
    let canon = fleet_dir.canonicalize()?;
    if !canon.is_dir() {
        return Ok(None);
    }
    let required = [("root.pub", 0o644u32), ("id.key", 0o600u32), ("id.cred", 0o644u32)];
    if !required.iter().all(|(name, _)| canon.join(name).is_file()) {
        return Ok(None);
    }
    let mut out: Vec<(String, Vec<u8>, u32)> = Vec::new();
    let mut cred_text = String::new();
    for (name, mode) in required {
        let (_, bytes) = read_contained_regular_file(&canon, &canon.join(name), MAX_FLEET_KEY_BYTES)?;
        if name == "id.cred" {
            cred_text = String::from_utf8_lossy(&bytes).into_owned();
        }
        out.push((name.to_string(), bytes, mode));
    }
    let revoked_path = canon.join("revoked");
    if revoked_path.is_file() {
        if let Ok((_, bytes)) = read_contained_regular_file(&canon, &revoked_path, MAX_FLEET_KEY_BYTES) {
            out.push(("revoked".to_string(), bytes, 0o644));
        }
    }
    let name = parse_fleet_cred_node_name(&cred_text)
        .ok_or_else(|| err_str("invalid fleet identity name in id.cred"))?;
    if hostname_override.is_some_and(|target| target != name) {
        return Err(err_str(format!(
            "fleet identity is {name}, not the requested hostname; supply the target's fleet directory or issue a node identity with fleet-id issue <name> node --out <new-directory>"
        )));
    }
    Ok(Some((out, Some(name))))
}

/// Copies DeskLink fleet identity (`root.pub`, `id.key`, `id.cred`, optional `revoked`) and
/// hostname into `<target>/etc/fleet/` and `<target>/etc/hostname`.
pub fn stage_fleet_identity(
    fleet_dir: &Path,
    target_root: &Path,
    hostname_override: Option<&str>,
) -> Result<Option<StagedFleetIdentity>> {
    let Some((files, hostname)) = collect_fleet_entries(fleet_dir, hostname_override)? else {
        return Ok(None);
    };
    let root = check_target_root(target_root)?;
    let etc = AssetDir::open(&root, "etc")?;
    let dest_dir = AssetDir::open(&etc.path, "fleet")?;
    set_dir_mode(&dest_dir.path, 0o700);
    let mut names = Vec::with_capacity(files.len() + 1);
    for (name, bytes, mode) in files {
        atomic_write_mode(&dest_dir.path.join(&name), &bytes, mode)?;
        names.push(name);
    }
    if let Some(ref host) = hostname {
        let line = format!("{host}\n");
        atomic_write_mode(&etc.path.join("hostname"), line.as_bytes(), 0o644)?;
        atomic_write_mode(&dest_dir.path.join("hostname"), line.as_bytes(), 0o644)?;
        names.push("hostname".to_string());
    }
    Ok(Some(StagedFleetIdentity { files: names, hostname }))
}

/// Injects DeskLink fleet identity and hostname into a `MKPSTORE` / `MKPLZ401` image.
pub fn stage_fleet_identity_into_store(
    fleet_dir: &Path,
    store_path: &Path,
    hostname_override: Option<&str>,
) -> Result<Option<StagedFleetIdentity>> {
    let Some((files, hostname)) = collect_fleet_entries(fleet_dir, hostname_override)? else {
        return Ok(None);
    };
    let mut kv: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len() + 2);
    let mut names = Vec::with_capacity(files.len() + 1);
    for (name, bytes, _mode) in files {
        kv.push((format!("/{FLEET_REL_DIR}/{name}"), bytes));
        names.push(name);
    }
    if let Some(ref host) = hostname {
        let line = format!("{host}\n").into_bytes();
        kv.push((format!("/{HOSTNAME_REL_PATH}"), line.clone()));
        kv.push((format!("/{FLEET_HOSTNAME_REL_PATH}"), line));
        names.push("hostname".to_string());
    }
    let refs: Vec<(&str, &[u8])> = kv.iter().map(|(k, v)| (k.as_str(), v.as_slice())).collect();
    put_kv_into_store_file(store_path, &refs)?;
    Ok(Some(StagedFleetIdentity { files: names, hostname }))
}

// =================================================================================================
// 5. Unified companion orchestrator for installer & updater
// =================================================================================================

#[derive(Clone, Debug)]
pub struct HostCompanionOptions {
    pub stage_brcm_fw: bool,
    pub stage_bt_keys: bool,
    pub stage_fleet_keys: bool,
    pub reuse_cached_bt_keys: bool,
    pub connected_inputs_only: bool,
    pub reverse_link_key: bool,
    pub hw_target: Option<String>,
    pub owner_uid: Option<u32>,
    pub brcm_source_dir: Option<PathBuf>,
    pub fleet_dir: Option<PathBuf>,
    pub hostname_override: Option<String>,
    pub bt_xml_dir: Option<PathBuf>,
    pub into_store: Option<PathBuf>,
}

impl Default for HostCompanionOptions {
    fn default() -> Self {
        Self {
            stage_brcm_fw: true,
            stage_bt_keys: true,
            stage_fleet_keys: true,
            reuse_cached_bt_keys: false,
            connected_inputs_only: false,
            reverse_link_key: false,
            hw_target: None,
            owner_uid: None,
            brcm_source_dir: None,
            fleet_dir: None,
            hostname_override: None,
            bt_xml_dir: None,
            into_store: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostCompanionSummary {
    pub brcm_fw_files: usize,
    pub brcm_note: String,
    pub bt_devices_staged: usize,
    pub bt_classic: usize,
    pub bt_ble: usize,
    pub bt_bd_addr_staged: bool,
    pub bt_note: String,
    pub fleet_files_staged: usize,
    pub fleet_note: String,
    pub warnings: Vec<String>,
}

impl HostCompanionSummary {
    /// Non-secret single-line summary for installer progress and logs.
    pub fn summary_line(&self) -> String {
        let mut parts = Vec::new();
        if self.brcm_fw_files > 0 {
            parts.push(format!("{} BT firmware file(s)", self.brcm_fw_files));
        }
        if self.bt_devices_staged > 0 {
            parts.push(format!(
                "{} BT pairing(s) ({} classic, {} BLE)",
                self.bt_devices_staged, self.bt_classic, self.bt_ble
            ));
        } else if self.bt_bd_addr_staged {
            parts.push("controller BD_ADDR".to_string());
        }
        if self.fleet_files_staged > 0 {
            parts.push("DeskLink fleet identity".to_string());
        }
        let head = if parts.is_empty() {
            "No host companion assets staged".to_string()
        } else {
            format!("Staged {}", parts.join(", "))
        };
        if self.warnings.is_empty() {
            head
        } else {
            format!("{head} ({} note(s))", self.warnings.len())
        }
    }
}

/// Stages Broadcom Bluetooth firmware, macOS Bluetooth pairings, and DeskLink fleet identity into
/// `target_root` (optional) and/or `opts.into_store` (optional).
///
/// Non-fatal host conditions (non-Broadcom Mac, Keychain access denied without sudo/approval, or
/// missing `~/.makepad/fleet`) are recorded in `summary.warnings` instead of aborting an install.
pub fn stage_host_companion_assets(
    target_root: Option<&Path>,
    opts: &HostCompanionOptions,
) -> Result<HostCompanionSummary> {
    stage_companion_assets(target_root, opts, None)
}

pub(crate) fn stage_companion_assets(
    target_root: Option<&Path>,
    opts: &HostCompanionOptions,
    sync: Option<&mut dyn FnMut(&BtKeyExtractReport) -> Result<Vec<PairedDevice>>>,
) -> Result<HostCompanionSummary> {
    if target_root.is_none() && opts.into_store.is_none() {
        return Err(err_str("stage_host_companion_assets requires a target volume or store image"));
    }
    if let Some(t) = target_root {
        check_target_root(t)?;
    }

    let mut summary = HostCompanionSummary::default();

    // 1. Broadcom Bluetooth firmware
    if opts.stage_brcm_fw {
        let src = opts
            .brcm_source_dir
            .as_deref()
            .unwrap_or_else(|| Path::new(DEFAULT_BRCM_SOURCE));
        if let Some(sel) = detect_host_brcm_selection(src, opts.hw_target.as_deref()) {
            let sel_ref = sel.as_ref();
            let mut staged_count = 0usize;
            if let Some(root) = target_root {
                match stage_brcm_firmware(src, root, &sel_ref) {
                    Ok(files) => staged_count = files.len(),
                    Err(e) => summary.warnings.push(format!("Broadcom BT firmware skipped: {e}")),
                }
            }
            if let Some(store) = opts.into_store.as_deref() {
                match stage_brcm_firmware_into_store(src, store, &sel_ref) {
                    Ok(files) => staged_count = staged_count.max(files.len()),
                    Err(e) => summary.warnings.push(format!("Broadcom BT firmware store patch skipped: {e}")),
                }
            }
            summary.brcm_fw_files = staged_count;
            if staged_count > 0 {
                summary.brcm_note = format!(
                    "BCM{}{} ({}) — {} file(s) staged into /{BRCM_TARGET_SUBDIR}",
                    sel.chip,
                    sel.rev.to_uppercase(),
                    sel.board,
                    staged_count
                );
            }
        } else {
            summary.brcm_note = "No Broadcom PCIe Bluetooth controller detected on this Mac".into();
        }
    }

    // 2. macOS Bluetooth paired keys (+ controller BD_ADDR)
    if opts.stage_bt_keys {
        let connected_only = opts.connected_inputs_only || sync.is_some();
        let cached = if opts.reuse_cached_bt_keys && sync.is_none() && opts.bt_xml_dir.is_none() {
            target_root.and_then(cached_bonds)
        } else {
            None
        };
        let extract = if let Some(cached) = cached {
            Ok(cached)
        } else if let Some(xml_dir) = opts.bt_xml_dir.as_deref() {
            load_bt_keys_from_xml_dir(xml_dir, opts.reverse_link_key).map(|devices| BtKeyExtractReport {
                devices,
                ..Default::default()
            })
        } else {
            read_macos_bonds(opts.reverse_link_key, connected_only)
        };
        let syncing = sync.is_some();
        match extract {
            Ok(rep) if connected_only && rep.connected_inputs == 0 && rep.devices.is_empty() => {
                let msg = "No connected Bluetooth input devices found. Connect a keyboard, mouse or trackpad in macOS and sync again. Saved pairings unchanged.";
                summary.bt_note = msg.to_owned();
                summary.warnings.push(msg.to_owned());
            }
            Ok(mut rep) => {
                if let Some(write) = sync {
                    require_fresh_inputs(&rep)?;
                    // Keep the Data backup identical to the verified Store, including offline peers.
                    rep.devices = write(&rep)?;
                } else if connected_only && !opts.reuse_cached_bt_keys && rep.local_mac.is_some() && !rep.devices.is_empty() {
                    if let Some(prior) = target_root.and_then(cached_bonds).filter(|c| c.local_mac == rep.local_mac) {
                        rep.devices.extend(prior.devices);
                        rep.devices = dedup_devices(rep.devices);
                    }
                }
                rep.devices.truncate(MAX_PAIRED_DEVICES);
                let classic = rep.devices.iter().filter(|d| !d.is_ble()).count();
                let ble = rep.devices.len().saturating_sub(classic);
                if !rep.devices.is_empty() {
                    let blob = encode_paired_db(&rep.devices);
                    let mut wrote = syncing;
                    if let Some(root) = target_root {
                        match write_bt_keys_to_target(root, &blob, rep.local_mac) {
                            Ok(_) => wrote = true,
                            Err(e) => summary.warnings.push(format!("Bluetooth keys write skipped: {e}")),
                        }
                    }
                    if let Some(store) = opts.into_store.as_deref() {
                        match write_bt_keys_into_store(store, &blob, rep.local_mac) {
                            Ok(()) => wrote = true,
                            Err(e) => summary.warnings.push(format!("Bluetooth keys store patch skipped: {e}")),
                        }
                    }
                    if wrote {
                        summary.bt_devices_staged = rep.devices.len();
                        summary.bt_classic = classic;
                        summary.bt_ble = ble;
                        summary.bt_bd_addr_staged = rep.local_mac.is_some();
                        summary.bt_note = format!(
                            "Staged {} paired BT device(s) ({classic} classic, {ble} BLE) -> {PAIRED_DB_PATH}",
                            rep.devices.len()
                        );
                    }
                    if rep.keychain_access_denied > 0 {
                        summary.warnings.push(format!(
                            "Skipped {} Bluetooth item(s). To retry, connect the devices and approve the Keychain request for each pairing.",
                            rep.keychain_access_denied
                        ));
                    }
                } else {
                    if let Some(mac) = rep.local_mac {
                        if let Some(root) = target_root {
                            if let Ok(bt_dir) = AssetDir::open(root, "etc/bt") {
                                set_dir_mode(&bt_dir.path, 0o700);
                                if atomic_write_mode(&bt_dir.path.join("bd_addr"), &mac, 0o600).is_ok() {
                                    summary.bt_bd_addr_staged = true;
                                }
                            }
                        }
                        if let Some(store) = opts.into_store.as_deref() {
                            if put_kv_into_store_file(store, &[(BT_BD_ADDR_STORE_PATH, mac.as_slice())]).is_ok() {
                                summary.bt_bd_addr_staged = true;
                            }
                        }
                    }
                    if rep.keychain_access_denied > 0 {
                        let msg = format!(
                            "Found {} Bluetooth item(s) in macOS Keychain. Skipped {}. To retry, connect the devices and approve the Keychain request for each pairing.",
                            rep.keychain_items_seen, rep.keychain_access_denied
                        );
                        summary.bt_note = msg.clone();
                        summary.warnings.push(msg);
                    } else {
                        summary.bt_note = "No paired Bluetooth link keys found in macOS System.keychain".into();
                    }
                }
            }
            Err(e) => {
                if sync.is_some() { return Err(e); }
                let msg = format!("Bluetooth key copy skipped: {e}");
                summary.bt_note = msg.clone();
                summary.warnings.push(msg);
            }
        }
    }

    // 3. DeskLink fleet identity + hostname
    if opts.stage_fleet_keys {
        let fleet_dir = opts
            .fleet_dir
            .clone()
            .or_else(|| default_fleet_dir(opts.owner_uid));
        if let Some(dir) = fleet_dir {
            let mut staged: Option<StagedFleetIdentity> = None;
            if let Some(root) = target_root {
                match stage_fleet_identity(&dir, root, opts.hostname_override.as_deref()) {
                    Ok(res) => staged = res,
                    Err(e) if opts.hostname_override.is_some() => return Err(e),
                    Err(e) => summary.warnings.push(format!("DeskLink fleet keys skipped: {e}")),
                }
            }
            if let Some(store) = opts.into_store.as_deref() {
                match stage_fleet_identity_into_store(&dir, store, opts.hostname_override.as_deref()) {
                    Ok(res) => {
                        if staged.is_none() {
                            staged = res;
                        }
                    }
                    Err(e) if opts.hostname_override.is_some() => return Err(e),
                    Err(e) => summary.warnings.push(format!("DeskLink fleet store patch skipped: {e}")),
                }
            }
            if let Some(info) = staged {
                summary.fleet_files_staged = info.files.len();
                summary.fleet_note = format!(
                    "Staged DeskLink fleet identity ({}) -> /{FLEET_REL_DIR}",
                    info.files.join(", ")
                );
            } else if opts.hostname_override.is_some() {
                return Err(err_str("missing target fleet identity; supply the target's fleet directory"));
            } else {
                summary.fleet_note = "No DeskLink fleet identity found in ~/.makepad/fleet".into();
            }
        } else {
            summary.fleet_note = "No user home directory found for ~/.makepad/fleet".into();
        }
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TestDir;
    use wireless::bt::pairing::decode_paired_db;

    #[test]
    fn pool_asset_checks_store_put_bounds_before_reading_bodies() {
        use makepad_os_core::{
            jit_cache_pack::{V2Entry, V2Head, V2Kind, V2Reader, V2_MIN_CHUNK},
            ota::STORE_PUT_MAX_BYTES, pool_wire::{Digest32, FileId16, GenTuple},
        };
        let dir = TestDir::new();
        let image = dir.0.join("store.img");
        let archive = dir.0.join("cache");
        let before = format_empty_store_image(32);
        fs::write(&image, &before).unwrap();
        let root = GenTuple { generation: 1, index_id: FileId16([1; 16]), root_len: 1, root_sha256: Digest32([2; 32]) };
        let index = V2Entry { kind: V2Kind::Index, id: root.index_id, len: 1, sha256: root.root_sha256 };
        let mut pack = V2Entry { kind: V2Kind::Pack, id: FileId16([3; 16]), len: 0, sha256: Digest32([4; 32]) };
        let max = (STORE_PUT_MAX_BYTES - 4 - pack.key().unwrap().as_bytes().len()) as u64;
        for len in [max, max + 1] {
            pack.len = len;
            let head = V2Head { entries: 2, total_len: len + 1, chunk_len: V2_MIN_CHUNK, root };
            let table = [index.encode(), pack.encode()].concat();
            let bytes = [head.encode().as_slice(), &table, &crc32_ieee(&table).to_le_bytes()].concat();
            assert_eq!(V2Reader::open(bytes.as_slice()).is_ok(), len == max);
            fs::write(&archive, bytes).unwrap();
            let error = put_jit_cache_into_store_file(&image, &archive, &[("/extra", b"new")]).unwrap_err().to_string();
            assert!(error.contains(if len == max { "ends early" } else { "does not fit one store put" }), "{error}");
            assert_eq!(fs::read(&image).unwrap(), before);
        }
    }

    #[test]
    fn pool_selector_cannot_be_injected_as_a_manual_asset_or_a_cache() {
        use makepad_os_core::jit_manifest::POOL_SELECTOR_KEY;
        let dir = TestDir::new();
        let image = dir.0.join("store.img");
        let asset = dir.0.join("jit-cache.pack");
        let mut raw = format_empty_store_image(32);
        fs::write(&image, &raw).unwrap();
        fs::write(&asset, b"MKPJIT02").unwrap();
        assert!(put_jit_cache_into_store_file(&image, &asset, &[]).is_err());
        assert!(put_kv_into_store_file(&image, &[(POOL_SELECTOR_KEY, b"MKPJIT02")]).is_err());
        assert_eq!(fs::read(&image).unwrap(), raw);
        validate_apple_store(&raw).unwrap();
        let mut ws = vec![0; workspace_len(raw.block_count())];
        Store::mount(raw.as_mut_slice(), &mut ws).unwrap().put_kv(POOL_SELECTOR_KEY.as_bytes(), b"MKPJIT02").unwrap();
        assert!(validate_apple_store(&raw).is_err());
    }

    #[test]
    fn an_uploaded_store_may_not_carry_retired_jit_files() {
        let seal = "ab".repeat(32);
        let mut ws = vec![0; workspace_len(32)];
        let mut put = |key: &str| {
            let mut raw = format_empty_store_image(32);
            Store::mount(raw.as_mut_slice(), &mut ws).unwrap().put_kv(key.as_bytes(), b"x").unwrap();
            raw
        };
        validate_apple_store(&put(&format!("/cache/codedb/{seal}/root"))).unwrap();
        for key in ["/cache/relax/app.rcs", "/cache/jit_boot_manifest.bin", "/cache/jit_code_snap.bin", "/cache/jit_baseline.seed"] {
            assert!(validate_apple_store(&put(key)).unwrap_err().to_string().contains("retired"), "{key}");
        }
    }

    #[test]
    fn auto_detects_bcm4388c2_sakhalin_and_skips_apple_n1() {
        let dir = TestDir::new();
        let fw = dir.0.join("bluetooth");
        fs::create_dir(&fw).unwrap();
        for name in [
            "BCM4388C2_24.2.241.1929_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_AMKOR_20260722.bin",
            "BCM4388C2_24.2.241.1930_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_USI_20260722.bin",
            "BCM4388C2_EVTv1_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_AMKOR_K_R_20240625.ptb",
            "BCM4388C2_EVTv1_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_USI_K_R_20240625.ptb",
        ] {
            fs::write(fw.join(name), b"fixture-fw").unwrap();
        }

        let ioreg_wlan = r#"  "module-instance" = <"sakhalin">"#;
        let ioreg_bt = r#"  "compatible" = <"pci14e4,5f72","bluetooth,bcm4388">"#;
        let sp_bcm = r#"{ "SPBluetoothDataType": [{ "controller_properties": { "controller_chipset": "BCM_4388", "controller_firmwareVersion": "v24.2.241.1930" } }] }"#;
        let sel = detect_brcm_from_inputs(&fw, Some(ioreg_wlan), Some(ioreg_bt), Some(sp_bcm), Some("J773gAP")).unwrap();
        assert_eq!(sel.chip, "4388");
        assert_eq!(sel.rev, "c2");
        assert_eq!(sel.board, "sakhalin");
        assert_eq!(sel.vendor.as_deref(), Some("all"));

        // Real M4 IODeviceTree exposes a fallback `wlan-pcie,bcm4387` compatible string on BCM4388C2 Sakhalin.
        let ioreg_wlan_m4 = "\"module-instance\" = <\"sakhalin\">\n\"compatible\" = <\"wlan-pcie,bcm4387\",\"wlan-pcie,bcm\">";
        let ioreg_bt_m4 = "\"compatible\" = <\"bluetooth,n88\">";
        for target in [Some("J773gAP"), None] {
            let sel_m4 = detect_brcm_from_inputs(&fw, Some(ioreg_wlan_m4), Some(ioreg_bt_m4), None, target).unwrap();
            assert_eq!((sel_m4.chip.as_str(), sel_m4.rev.as_str(), sel_m4.board.as_str()), ("4388", "c2", "sakhalin"));
        }

        // Fallback via hw.target alone (e.g. if ioreg omits module-instance).
        let sel2 = detect_brcm_from_inputs(&fw, None, None, None, Some("J773gAP")).unwrap();
        assert_eq!(sel2, sel);

        // Non-Broadcom Apple N1 controller must cleanly return None.
        let sp_n1 = r#"{ "SPBluetoothDataType": [{ "controller_properties": { "controller_chipset": "Apple N1" } }] }"#;
        assert_eq!(detect_brcm_from_inputs(&fw, None, None, Some(sp_n1), Some("J775dAP")), None);
    }

    #[test]
    fn parses_macos26_classic_raw_nested_ble_and_legacy_plist_formats() {
        // 1. XML plist MobileBluetooth
        let br_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>LinkKey</key><string>01-02-03-04-05-06-07-08-09-0A-0B-0C-0D-0E-0F-10</string>
  <key>KeyType</key><integer>5</integer>
</dict></plist>"#;
        let br = parse_mobile_bluetooth_entry("AA:BB:CC:DD:EE:FF", br_xml, false).unwrap();
        assert_eq!(br.addr, [0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA]);
        assert_eq!(
            br.bond,
            BondTransport::BrEdr {
                link_key: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
                key_type: 5,
            }
        );

        // 2. Raw 32-hex MobileBluetooth payload (when keychain stores raw 16 bytes)
        let raw_br = parse_raw_br_edr_link_key(
            "11:22:33:44:55:66",
            b"100f0e0d0c0b0a090807060504030201\n",
            false,
        )
        .unwrap();
        assert_eq!(raw_br.addr, [0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
        assert_eq!(
            raw_br.bond,
            BondTransport::BrEdr {
                link_key: [16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1],
                key_type: 4,
            }
        );

        // 3. Nested LongTermKey BluetoothLE dict + Random/Random macOS 26 account shape
        let ble_nested_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>LongTermKey</key>
  <dict>
    <key>Key</key><data>qrvM3e7/ESIzRFVmd4iZqQ==</data>
    <key>EDIV</key><integer>4660</integer>
    <key>RAND</key><string>0807060504030201</string>
  </dict>
</dict></plist>"#;
        let ble = parse_bluetooth_le_entry(
            "Random 11:22:33:44:55:66 Random 10:20:30:40:50:C0",
            ble_nested_xml,
        )
        .unwrap();
        assert_eq!(ble.addr, [0xC0, 0x50, 0x40, 0x30, 0x20, 0x10]);
        assert_eq!(
            ble.bond,
            BondTransport::Ble {
                addr_type: 1,
                ltk: [
                    0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77,
                    0x88, 0x99, 0xA9,
                ],
                ediv: 0x1234,
                rand: 0x0102_0304_0506_0708,
            }
        );

        // 4. LocalLTK LE Secure Connections (EDIV=0, RAND=0)
        let ble_sc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>LocalLTK</key><data>qrvM3e7/ESIzRFVmd4iZqQ==</data>
</dict></plist>"#;
        let ble_sc = parse_bluetooth_le_entry("Public 00:11:22:33:44:55 Public 66:77:88:99:AA:BB", ble_sc_xml).unwrap();
        assert_eq!(ble_sc.addr, [0xBB, 0xAA, 0x99, 0x88, 0x77, 0x66]);
        assert!(matches!(ble_sc.bond, BondTransport::Ble { addr_type: 0, ediv: 0, rand: 0, .. }));

        // 5. Legacy com.apple.Bluetooth.plist LinkKeys dict
        let legacy_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>LinkKeys</key><dict>
    <key>00-11-22-33-44-55</key><dict>
      <key>aa-bb-cc-dd-ee-01</key><data>qrvM3e7/ESIzRFVmd4iZqQ==</data>
    </dict>
  </dict>
</dict></plist>"#;
        let legacy = parse_legacy_bluetooth_plist_link_keys(legacy_xml, false);
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].addr, [0x01, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA]);

        // 6. Keychain dump with both quoted and hex-blob accounts
        let dump = r#"keychain: "/Library/Keychains/System.keychain"
    "acct"<blob>="AA:BB:CC:DD:EE:FF"
    "svce"<blob>="MobileBluetooth"
keychain: "/Library/Keychains/System.keychain"
    "acct"<blob>=0x31313a32323a33333a34343a35353a3636  "11:22:33:44:55:66"
    "svce"<blob>="BluetoothLinkKeys"
keychain: "/Library/Keychains/System.keychain"
    "acct"<blob>="Random 11:22:33:44:55:66 Random 10:20:30:40:50:C0"
    "svce"<blob>="BluetoothLE"
"#;
        assert_eq!(
            parse_keychain_dump_accounts(dump),
            vec![
                ("MobileBluetooth".into(), "AA:BB:CC:DD:EE:FF".into()),
                ("BluetoothLinkKeys".into(), "11:22:33:44:55:66".into()),
                ("BluetoothLE".into(), "Random 11:22:33:44:55:66 Random 10:20:30:40:50:C0".into()),
            ]
        );
    }

    #[test]
    fn stages_brcm_fw_bt_keys_and_fleet_identity_into_volume_and_store() {
        let dir = TestDir::new();
        let fw_src = dir.0.join("bluetooth");
        let xml_dir = dir.0.join("bt-xml");
        let fleet_src = dir.0.join("fleet");
        let target_vol = dir.0.join("MakepadOS-Data");
        let store_img = dir.0.join("store.img");
        for d in [&fw_src, &xml_dir, &fleet_src, &target_vol] {
            fs::create_dir(d).unwrap();
        }

        // Synthetic Broadcom BCM4388C2 Sakhalin firmware
        fs::write(
            fw_src.join("BCM4388C2_24.2.241.1929_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_AMKOR_20260722.bin"),
            b"amkor-fw-fixture",
        )
        .unwrap();
        fs::write(
            fw_src.join("BCM4388C2_24.2.241.1930_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_USI_20260722.bin"),
            b"usi-fw-fixture",
        )
        .unwrap();
        fs::write(
            fw_src.join("BCM4388C2_EVTv1_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_AMKOR_K_R_20240625.ptb"),
            b"shared-ptb-fixture",
        )
        .unwrap();
        fs::write(
            fw_src.join("BCM4388C2_EVTv1_PCIE_macOS_Willamette_Sakhalin_CLPC_3ANT_OS_USI_K_R_20240625.ptb"),
            b"shared-ptb-fixture",
        )
        .unwrap();

        // Synthetic Bluetooth XML keys
        fs::write(
            xml_dir.join("AA:BB:CC:DD:EE:FF.plist"),
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>LinkKey</key><string>0102030405060708090a0b0c0d0e0f10</string></dict></plist>"#,
        )
        .unwrap();
        fs::write(
            xml_dir.join("le-Public_11:22:33:44:55:66_Random_10:20:30:40:50:C0.plist"),
            r#"<?xml version="1.0"?><plist version="1.0"><dict><key>RemoteLTK</key><data>qrvM3e7/ESIzRFVmd4iZqQ==</data></dict></plist>"#,
        )
        .unwrap();

        // Synthetic DeskLink fleet identity
        fs::write(fleet_src.join("root.pub"), "fixture-root-pub\n").unwrap();
        fs::write(fleet_src.join("id.key"), "fixture-id-key\n").unwrap();
        fs::write(fleet_src.join("id.cred"), "mkid1.test-mac.fixture\n").unwrap();
        fs::write(fleet_src.join("revoked"), "none\n").unwrap();

        // A target name can never relabel the signing machine's identity.
        let empty = format_empty_store_image(64);
        fs::write(&store_img, &empty).unwrap();
        for other in ["other", "", "invalid/name"] {
            assert!(stage_fleet_identity_into_store(&fleet_src, &store_img, Some(other)).is_err());
            assert!(stage_fleet_identity(&fleet_src, &target_vol, Some(other)).is_err());
        }
        assert!(!target_vol.join("etc/fleet/id.key").exists());
        assert_eq!(fs::read(&store_img).unwrap(), empty);
        assert_eq!(collect_fleet_entries(&fleet_src, None).unwrap().unwrap().1.as_deref(), Some("test-mac"));

        // Stage firmware + BT keys + fleet identity into both volume and store
        let sel = BrcmSelection { chip: "4388", rev: "c2", board: "sakhalin", vendor: Some("all") };
        assert_eq!(stage_brcm_firmware(&fw_src, &target_vol, &sel).unwrap().len(), 3);
        assert_eq!(stage_brcm_firmware_into_store(&fw_src, &store_img, &sel).unwrap().len(), 3);

        let opts = HostCompanionOptions {
            stage_brcm_fw: false,
            stage_bt_keys: true,
            stage_fleet_keys: true,
            bt_xml_dir: Some(xml_dir),
            fleet_dir: Some(fleet_src),
            hostname_override: Some("test-mac".into()),
            into_store: Some(store_img.clone()),
            ..Default::default()
        };
        let summary = stage_host_companion_assets(Some(&target_vol), &opts).unwrap();
        assert_eq!(summary.bt_devices_staged, 2);
        assert_eq!((summary.bt_classic, summary.bt_ble), (1, 1));
        assert_eq!(summary.fleet_files_staged, 5);
        assert!(summary.warnings.is_empty(), "{:?}", summary.warnings);

        // Verify volume layout & permissions
        let paired_bytes = fs::read(target_vol.join(BT_PAIRED_REL_PATH)).unwrap();
        assert_eq!(decode_paired_db(&paired_bytes).unwrap().len(), 2);
        assert_eq!(fs::read_to_string(target_vol.join("etc/fleet/root.pub")).unwrap(), "fixture-root-pub\n");
        assert_eq!(fs::read_to_string(target_vol.join("etc/fleet/id.key")).unwrap(), "fixture-id-key\n");
        assert_eq!(fs::read_to_string(target_vol.join("etc/fleet/id.cred")).unwrap(), "mkid1.test-mac.fixture\n");
        assert_eq!(fs::read_to_string(target_vol.join("etc/fleet/revoked")).unwrap(), "none\n");
        assert_eq!(fs::read_to_string(target_vol.join("etc/hostname")).unwrap(), "test-mac\n");
        assert_eq!(fs::read_to_string(target_vol.join("etc/fleet/hostname")).unwrap(), "test-mac\n");
        assert_eq!(
            fs::read(target_vol.join("firmware/brcm/brcmbt4388c2-sakhalin-usi.bin")).unwrap(),
            b"usi-fw-fixture"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&store_img).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(target_vol.join(BT_PAIRED_REL_PATH)).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(target_vol.join("etc/fleet/id.key")).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // Verify MKPSTORE image received every key at /etc/bt/*, /etc/fleet/*, /etc/hostname, /firmware/brcm/*
        let raw_store = fs::read(&store_img).unwrap();
        assert_eq!(
            read_kv_from_raw_store_image(raw_store.clone(), PAIRED_DB_PATH).unwrap(),
            paired_bytes
        );
        assert_eq!(
            read_kv_from_raw_store_image(raw_store.clone(), "/etc/fleet/id.cred").unwrap(),
            b"mkid1.test-mac.fixture\n"
        );
        assert_eq!(
            read_kv_from_raw_store_image(raw_store.clone(), "/etc/hostname").unwrap(),
            b"test-mac\n"
        );
        assert_eq!(
            read_kv_from_raw_store_image(raw_store, "/firmware/brcm/brcmbt4388c2-sakhalin-amkor.bin").unwrap(),
            b"amkor-fw-fixture"
        );
    }

    #[test]
    fn keychain_requests_only_connected_peers_once_per_item() {
        let keyboard = ("MobileBluetooth".to_string(), "02:00:00:00:00:01".to_string());
        let trackpad = ("BluetoothLE".to_string(), "Public 02:00:00:00:00:04 Random 02:00:00:00:00:02".to_string());
        let accounts = vec![
            ("MobileBluetooth".into(), "02:00:00:00:00:03".into()),
            keyboard.clone(), trackpad.clone(), keyboard.clone(),
            ("BluetoothLE".into(), "Public 02:00:00:00:00:01 Random 02:00:00:00:00:03".into()),
        ];
        assert!(input_accounts(accounts.clone(), &[]).is_empty());
        assert_eq!(input_accounts(accounts, &[[2,0,0,0,0,1], [2,0,0,0,0,2]]), [keyboard, trackpad]);
    }

    #[test]
    fn sync_needs_current_keys_for_connected_inputs() {
        let json = r#"{"SPBluetoothDataType":[{"device_connected":[
            {"Keys":{"device_address":"02:00:00:00:00:01","device_minorType":"Keyboard"}},
            {"Pad":{"device_address":"02:00:00:00:00:02","device_minorType":"Magic Trackpad"}}],
            "device_not_connected":[{"Mouse":{"device_address":"02:00:00:00:00:03","device_minorType":"Mouse"}}]}]}"#;
        let inputs = connected_inputs(json, &parse_system_profiler_json(json));
        assert_eq!(inputs, [[2,0,0,0,0,1], [2,0,0,0,0,2]]);
        let mut rep = BtKeyExtractReport { connected_inputs: 2, ..Default::default() };
        assert!(require_fresh_inputs(&rep).is_err());
        for addr in inputs {
            rep.devices.push(PairedDevice::new(mac_be_to_hci_le(addr),
                BondTransport::BrEdr { link_key: [1; 16], key_type: 4 }));
            rep.matched_inputs += 1;
            assert_eq!(require_fresh_inputs(&rep).is_ok(), rep.matched_inputs == 2);
        }
    }

    #[test]
    fn sync_updates_the_runtime_database_without_replacing_the_store() {
        let mut raw = format_empty_store_image(64);
        patch_sim_store(&mut raw, &[("/keep", b"existing")]).unwrap();
        let peer = |address, key| PairedDevice::new([address; 6],
            BondTransport::BrEdr { link_key: [key; 16], key_type: 4 });
        let mut rep = BtKeyExtractReport {
            devices: vec![peer(1, 1), peer(2, 2)], local_mac: Some([9; 6]), ..Default::default()
        };
        assert_eq!(sync_bonds(&mut raw[..], &rep).unwrap().len(), 2);
        rep.devices = vec![peer(1, 3)];
        let backup = sync_bonds(&mut raw[..], &rep).unwrap();
        assert_eq!(backup.len(), 2);
        let db = read_kv_from_raw_store_image(raw.clone(), PAIRED_DB_PATH).unwrap();
        assert_eq!(db, encode_paired_db(&backup));
        assert_eq!(db, encode_paired_db(&[peer(1, 3), peer(2, 2)]));
        let before = raw.clone();
        rep.local_mac = Some([8; 6]);
        assert!(sync_bonds(&mut raw[..], &rep).is_err());
        assert_eq!(raw, before);
        assert_eq!(read_kv_from_raw_store_image(raw, "/keep").unwrap(), b"existing");
    }

    #[test]
    fn reuses_cached_bt_keys_into_store_without_keychain_lookup() {
        let dir = TestDir::new();
        let target = dir.0.join("stub-data");
        fs::create_dir(&target).unwrap();
        let dev = PairedDevice::new(
            [0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
            BondTransport::BrEdr { link_key: [0xaa; 16], key_type: 4 },
        );
        let blob = encode_paired_db(&[dev]);
        let mac = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06];
        write_bt_keys_to_target(&target, &blob, Some(mac)).unwrap();

        let store_img = dir.0.join("store.img");
        fs::write(&store_img, format_empty_store_image(64)).unwrap();

        let opts = HostCompanionOptions {
            stage_brcm_fw: false,
            stage_bt_keys: true,
            stage_fleet_keys: false,
            reuse_cached_bt_keys: true,
            into_store: Some(store_img.clone()),
            ..Default::default()
        };
        let summary = stage_host_companion_assets(Some(&target), &opts).unwrap();
        assert_eq!(summary.bt_devices_staged, 1);
        assert!(summary.bt_bd_addr_staged);
        let raw_store = fs::read(&store_img).unwrap();
        assert_eq!(read_kv_from_raw_store_image(raw_store.clone(), PAIRED_DB_PATH).unwrap(), blob);
        assert_eq!(read_kv_from_raw_store_image(raw_store, BT_BD_ADDR_STORE_PATH).unwrap(), mac);
    }

    #[test]
    fn refuses_protected_macos_paths_for_companion_staging() {
        let dir = TestDir::new();
        let fleet = dir.0.join("fleet");
        fs::create_dir(&fleet).unwrap();
        for f in ["root.pub", "id.key", "id.cred"] {
            fs::write(fleet.join(f), "fixture").unwrap();
        }
        fs::write(fleet.join("id.cred"), "mkid1.host.fixture").unwrap();
        for bad in ["/", "/System", "/Library", "/etc"] {
            assert!(stage_fleet_identity(&fleet, Path::new(bad), Some("host")).is_err(), "{bad}");
            assert!(write_bt_keys_to_target(Path::new(bad), b"MKPBT001", None).is_err(), "{bad}");
        }
    }
}
