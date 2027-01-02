//! Writes MakepadOS's system into its Store partition (`MKPSTORE`) on the PC's own disk, so the
//! EFI System Partition holds only the loader and the kernel. The kernel takes its resident from
//! the Store when the loader brings none.
//!
//! `--makepados-store-seed …` is the elevated child the install script starts. It opens the whole
//! disk, reads its GPT with the kernel's own rules (`gpt::examine_namespace_windows`: exactly one
//! Store, both tables sound, no overlap) and refuses unless that window is the partition the plan
//! named; every write is bounded by the window. A new Store is formatted and takes the whole
//! payload. An existing one takes a release's system keys and packs only, as a system update
//! does: files, virtual machine disks and settings in it stay. Either way it is one generation,
//! so a power cut leaves the old or the new system, never half of one. Everything that can be
//! checked is checked before that one commit; a failure after it has an exit code of its own.

#![forbid(unsafe_code)]

use crate::usb_stick::HostOs;
use crate::x86_esp_image::{mib, sha256_file, PayloadKind, StagedFiles};
use dho900_pkg::hex;
use fs_common::{cache::BlockCache, BlockReader, BlockWriter, FsError, DEFAULT_CACHE_BYTES};
use fs_exfat::{image::MpfsDevice, ExFatFs};
use fs_mpfs::{Mpfs, ROOT};
use makepad_os_core::gpt::{self, LbaRead, NsGeometry, NSID_NONE};
use makepad_os_core::hal::HalError;
use makepad_os_core::lz4_boot::{self, BlockEntry, MKPLZ4_HEADER_LEN};
use makepad_os_core::ota::Sha256;
use makepad_os_core::store::{
    decode_overlay_manifest_count, workspace_len, BlockDevice, CommitOutcome, ExtentEntry, KvChunk, KvRecord, Store, EXTENT_KIND_GIT_PACK, EXTENT_KIND_KERNEL_SLOT,
    EXTENT_KIND_STD_BUNDLE, OVERLAY_MANIFEST_HEADER_LEN, OVERLAY_SOURCE_PREFIXES, STORE_BLOCK_SIZE as B, STORE_EXTENT_ID_GIT_PACK, STORE_EXTENT_ID_GIT_PACK_APPS,
    STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, STORE_EXTENT_ID_STD_BUNDLE,
};
use makepad_os_core::store_update::{is_system_key, vm, OTA_ROOT};
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub const HELPER_ARG: &str = "--makepados-store-seed";
/// The writer's exit code when it failed with the new system in an adopted Store already, or
/// perhaps in it: the ESP's old kernel no longer fits it, and there is nothing to take back.
pub const COMMITTED_EXIT: i32 = 3;
/// Where system updates keep the resident, packed or not; the kernel unpacks `MKPLZ401`.
const RESIDENT_KEY: &[u8] = b"/sys/makepad-jit.elf";
/// Names the kernel looks up before `RESIDENT_KEY`, in its order: one left behind would hide it.
const OTHER_RESIDENT_KEYS: [&[u8]; 2] = [b"/sys/makepad-relax.elf", b"/sys/makepad-jit.elf.lz4"];
/// The packs of a release, and what each is.
const RELEASE_PACKS: [(u64, u8); 4] = [
    (STORE_EXTENT_ID_GIT_PACK, EXTENT_KIND_GIT_PACK),
    (STORE_EXTENT_ID_GIT_PACK_APPS, EXTENT_KIND_GIT_PACK),
    (STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, EXTENT_KIND_GIT_PACK),
    (STORE_EXTENT_ID_STD_BUNDLE, EXTENT_KIND_STD_BUNDLE),
];
/// What an earlier self-update left: kernel slots with their residents, the active slot, trials
/// and staged updates. The kernel puts each before the shared resident, so an install clears it.
const BOOT_STATE: [&[u8]; 9] = [
    b"/sys/boot/self_update.", b"/sys/boot/handoff.bin", b"/boot/slot_", b"/boot/active_slot", b"/boot/pending_", b"/boot/previous/", b"/boot/passed_over", b"/boot/ota_result",
    OTA_ROOT,
];
/// Marks a RAM image for the kernel's own import; it means nothing in a Store.
const SEED_MARK: &[u8] = b"/sys/seed_nvme";
const DELTA_MANIFEST: &[u8] = b"/git/packs/manifest.bin";
const CHUNK: usize = 1 << 20;

/// The OS's own words for the first failed transfer: `HalError` only says that one failed.
#[derive(Clone, Default)]
struct IoLog(Rc<RefCell<Option<String>>>);

impl IoLog {
    fn note<T>(&self, what: &str, at: u64, r: std::io::Result<T>) -> Result<T, HalError> {
        r.map_err(|e| {
            self.0.borrow_mut().get_or_insert_with(|| format!("{what} at byte {at}: {e}"));
            HalError::Io
        })
    }

    /// The first transfer that failed, even one the caller made up for from another copy.
    fn failed(&self) -> Option<String> {
        self.0.borrow().clone()
    }

    /// `e`, and what the OS said about it.
    fn why(&self, e: impl std::fmt::Debug) -> String {
        self.0.borrow().as_ref().map_or_else(|| format!("{e:?}"), |os| format!("{e:?}: {os}"))
    }
}

/// Reads in pieces a raw Windows disk takes in one transfer.
fn read_at(log: &IoLog, file: &mut File, at: u64, buf: &mut [u8]) -> Result<(), HalError> {
    log.note("seek", at, file.seek(SeekFrom::Start(at)))?;
    let mut at = at;
    for piece in buf.chunks_mut(CHUNK) {
        log.note("read", at, file.read_exact(piece))?;
        at += piece.len() as u64;
    }
    Ok(())
}

fn write_at(log: &IoLog, file: &mut File, at: u64, buf: &[u8]) -> Result<(), HalError> {
    log.note("seek", at, file.seek(SeekFrom::Start(at)))?;
    let mut at = at;
    for piece in buf.chunks(CHUNK) {
        log.note("write", at, file.write_all(piece))?;
        at += piece.len() as u64;
    }
    Ok(())
}

/// One partition's blocks on an open disk.
struct PartitionBlocks {
    file: File,
    first: u64,
    blocks: u64,
    log: IoLog,
}

impl PartitionBlocks {
    fn at(&self, block: u64, len: usize) -> Result<u64, HalError> {
        if len % B != 0 || block.checked_add((len / B) as u64).is_none_or(|end| end > self.blocks) {
            return Err(HalError::InvalidArg);
        }
        Ok(self.first + block * B as u64)
    }
}

impl BlockDevice for PartitionBlocks {
    fn block_count(&self) -> u64 {
        self.blocks
    }
    fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        let at = self.at(block, buf.len())?;
        read_at(&self.log, &mut self.file, at, buf)
    }
    fn write_blocks(&mut self, block: u64, buf: &[u8]) -> Result<(), HalError> {
        let at = self.at(block, buf.len())?;
        write_at(&self.log, &mut self.file, at, buf)
    }
    fn flush(&mut self) -> Result<(), HalError> {
        self.log.note("flush", self.first, self.file.sync_all())
    }
}

/// A Home partition as the kernel's exFAT driver sees it, in 4 KiB blocks, except that nothing
/// is ever written.
struct HomeBlocks<D>(D);

impl<D: BlockDevice> BlockReader for HomeBlocks<D> {
    fn sector_size(&self) -> u32 {
        B as u32
    }
    fn sector_count(&self) -> u64 {
        self.0.block_count()
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        self.0.read_blocks(lba, buf).map_err(|_| FsError::Io)
    }
}

impl<D: BlockDevice> BlockWriter for HomeBlocks<D> {
    fn write_sectors(&mut self, _: u64, _: &[u8]) -> Result<(), FsError> {
        Err(FsError::ReadOnly)
    }
    fn flush(&mut self) -> Result<(), FsError> {
        Ok(())
    }
}

/// Opens a Home partition with the kernel's own drivers, the way its `mount_home` picks one, and
/// reads the root folder. `log` is the Home's own: a transfer that failed counts even where the
/// driver went on with another copy, which may be the older one.
fn check_home<D: BlockDevice>(mut home: D, log: &IoLog) -> Result<(), String> {
    let mut head = vec![0; B];
    home.read_blocks(0, &mut head).map_err(|e| log.why(e))?;
    if head[3..11] == *b"EXFAT   " {
        BlockCache::new(HomeBlocks(home), DEFAULT_CACHE_BYTES).and_then(ExFatFs::mount_rw).map_err(|e| format!("exFAT: {}", log.why(e)))?;
    } else {
        let mut fs = Mpfs::mount(MpfsDevice(home)).map_err(|e| format!("neither exFAT nor MPFS: {}", log.why(e)))?;
        read_root(&mut fs).map_err(|e| format!("MPFS, but its root folder does not read: {}", log.why(e)))?;
    }
    log.failed().map_or(Ok(()), |os| Err(format!("the disk failed while it was opened: {os}")))
}

/// `Mpfs::mount` reads the superblocks only; the tree they point to is what the kernel needs next.
fn read_root<D: BlockDevice>(fs: &mut Mpfs<MpfsDevice<D>>) -> fs_mpfs::Result<()> {
    let mut after = None;
    loop {
        let page = fs.readdir(ROOT, after.as_deref(), 256)?;
        let Some(last) = page.last() else { return Ok(()) };
        after = Some(last.name.clone());
    }
}

/// A payload's `store.img`, plain or packed: read-only, one unpacked block at a time.
struct SeedImage {
    file: File,
    len: u64,
    packed: Vec<BlockEntry>,
    open: Option<(usize, Vec<u8>)>,
    log: IoLog,
}

impl SeedImage {
    fn open(path: &Path, log: &IoLog) -> Result<Self, String> {
        let why = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
        let mut file = File::open(path).map_err(|e| why(&e))?;
        let stored = file.metadata().map_err(|e| why(&e))?.len();
        let mut head = vec![0; MKPLZ4_HEADER_LEN.min(stored as usize)];
        file.read_exact(&mut head).map_err(|e| why(&e))?;
        if !lz4_boot::is_mkplz4(&head) {
            return Ok(Self { file, len: stored, packed: vec![], open: None, log: log.clone() });
        }
        let bad = |e| format!("{}: not a valid MKPLZ401 container ({e:?})", path.display());
        let mut prefix = vec![0; lz4_boot::prefix_len(&head, u64::MAX).map_err(bad)?.min(stored as usize)];
        read_at(log, &mut file, 0, &mut prefix).map_err(|e| why(&log.why(e)))?;
        let hdr = lz4_boot::parse_header_prefix(&prefix, stored as usize, u64::MAX).map_err(bad)?;
        Ok(Self { file, len: hdr.uncompressed_len, packed: lz4_boot::blocks(&prefix, &hdr).collect(), open: None, log: log.clone() })
    }

    /// Fills `out` with the unpacked bytes from `at` on.
    fn read(&mut self, mut at: usize, mut out: &mut [u8]) -> Result<(), HalError> {
        while !out.is_empty() {
            let i = self.packed.partition_point(|e| e.raw_off + e.raw_len <= at);
            let e = *self.packed.get(i).ok_or(HalError::InvalidArg)?;
            if self.open.as_ref().is_none_or(|(n, _)| *n != i) {
                let (mut stored, mut raw) = (vec![0; e.comp_len], vec![0; e.raw_len]);
                read_at(&self.log, &mut self.file, e.comp_off as u64, &mut stored)?;
                lz4_boot::decode_stored_block(&e, &stored, &mut raw).map_err(|_| HalError::Corrupt)?;
                self.open = Some((i, raw));
            }
            let raw = &self.open.as_ref().ok_or(HalError::Io)?.1[at - e.raw_off..];
            let n = raw.len().min(out.len());
            out[..n].copy_from_slice(&raw[..n]);
            out = &mut out[n..];
            at += n;
        }
        Ok(())
    }
}

impl BlockDevice for SeedImage {
    fn block_count(&self) -> u64 {
        self.len / B as u64
    }
    fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
        if self.packed.is_empty() { read_at(&self.log, &mut self.file, block * B as u64, buf) } else { self.read(block as usize * B, buf) }
    }
    fn write_blocks(&mut self, _: u64, _: &[u8]) -> Result<(), HalError> {
        Err(HalError::Unsupported)
    }
    fn flush(&mut self) -> Result<(), HalError> {
        Ok(())
    }
}

/// One payload file and the SHA-256 it was checked with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedFile {
    pub path: PathBuf,
    pub sha256: String,
}

/// What goes into the Store instead of onto the ESP.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Seed {
    pub store: Option<SeedFile>,
    pub resident: Option<SeedFile>,
}

impl Seed {
    pub fn of(staged: &StagedFiles) -> Result<Self, String> {
        let file = |kind: PayloadKind| {
            let name = staged.payload.files.iter().find(|f| f.kind == kind)?.name;
            staged.files.iter().find(|f| f.name == name).map(|f| SeedFile { path: staged.dir.join(f.name), sha256: f.sha256.clone() })
        };
        let seed = Self { store: file(PayloadKind::Store), resident: file(PayloadKind::Jit) };
        if seed == Self::default() {
            return Err(EMPTY.into());
        }
        Ok(seed)
    }

    /// The store writer's own arguments, after the plan's (`PartPlan::seed_target`).
    pub fn args(&self) -> Result<Vec<String>, String> {
        let mut args = vec![];
        for (flag, file) in [("--store", &self.store), ("--resident", &self.resident)] {
            let Some(f) = file else { continue };
            let path = f.path.to_str().filter(|p| !p.chars().any(char::is_control)).ok_or_else(|| format!("{}: not a plain path", f.path.display()))?;
            args.extend([flag.into(), path.into(), format!("{flag}-sha256"), f.sha256.clone()]);
        }
        Ok(args)
    }

    /// Opens everything as the store writer will, read-only.
    pub fn inspect(&self) -> Result<String, String> {
        let mut found = vec![];
        if let Some(f) = &self.store {
            let log = IoLog::default();
            let image = SeedImage::open(&f.path, &log)?;
            let mut ws = vec![0; workspace_len(image.block_count())];
            let mut store = Store::mount(image, &mut ws).map_err(|e| format!("{}: not a MakepadOS store ({})", f.path.display(), log.why(e)))?;
            if self.resident.is_none() && shared_resident(&mut store).map_err(|e| format!("store.img: {}", log.why(e)))?.is_none() {
                return Err("The payload's store.img holds no resident, and there is no makepad-jit beside it.".into());
            }
            found.push(format!("{} files and {} packs", store.kv_count(), store.extent_count()));
        }
        if let Some(f) = &self.resident {
            if std::fs::metadata(&f.path).map_err(|e| format!("{}: {e}", f.path.display()))?.len() == 0 {
                return Err(format!("{} is empty", f.path.display()));
            }
            found.push("the resident".into());
        }
        if found.is_empty() {
            return Err(EMPTY.into());
        }
        Ok(found.join(" and "))
    }
}

const EMPTY: &str = "The payload has neither store.img nor makepad-jit: a Store made from it could not start MakepadOS.";

/// The shared resident the kernel starts: the first of its names with something in it.
fn shared_resident<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<Option<KvRecord>, HalError> {
    for key in OTHER_RESIDENT_KEYS.into_iter().chain([RESIDENT_KEY]) {
        if let Some(rec) = store.stat_kv(key)?.filter(|r| r.byte_len != 0) {
            return Ok(Some(rec));
        }
    }
    Ok(None)
}

/// Copies one value, checking the source's own checksum on the way.
fn copy_kv<D: BlockDevice, S: BlockDevice>(target: &mut Store<'_, D>, seed: &mut Store<'_, S>, rec: &KvRecord, bounce: &mut [u8]) -> Result<(), HalError> {
    let (mut cursor, mut chunk, mut have) = (seed.open_kv_read(rec.key())?, vec![0; CHUNK], 0..0);
    target.stage_put_kv_stream(rec.key(), rec.byte_len as usize, bounce, |_, mut out| {
        while !out.is_empty() {
            if have.is_empty() {
                have = match seed.read_kv_chunk(&mut cursor, &mut chunk)? {
                    KvChunk::Data { n, .. } => 0..n,
                    KvChunk::Done | KvChunk::Changed => return Err(HalError::Corrupt),
                };
            }
            let n = have.len().min(out.len());
            out[..n].copy_from_slice(&chunk[have.start..have.start + n]);
            have.start += n;
            out = &mut out[n..];
        }
        Ok(())
    })
}

/// A new system under local source edits or fetched Git packs needs a merge, which only
/// MakepadOS itself does.
fn has_source_edits<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<bool, HalError> {
    let mut found = false;
    for prefix in OVERLAY_SOURCE_PREFIXES {
        store.for_each_kv(prefix, |_| found = true)?;
    }
    if let Some(rec) = store.stat_kv(DELTA_MANIFEST)? {
        let mut head = [0; B];
        found |= rec.byte_len as usize > OVERLAY_MANIFEST_HEADER_LEN || decode_overlay_manifest_count({
            let n = store.get_kv(DELTA_MANIFEST, &mut head)?;
            &head[..n]
        })? != 0;
    }
    Ok(found)
}

/// Copies one pack whole and compares it before anything is committed.
fn copy_pack<D: BlockDevice, S: BlockDevice>(target: &mut Store<'_, D>, from: &mut Store<'_, S>, pack: &ExtentEntry, bounce: &mut [u8]) -> Result<(), HalError> {
    let blocks = pack.byte_len.div_ceil(B as u64);
    if pack.byte_len == 0 || blocks > pack.block_count {
        return Err(HalError::Corrupt);
    }
    if target.find_extent(pack.id)?.is_some() {
        target.stage_free_extent(pack.id)?;
    }
    let next = target.stage_alloc_extent(pack.id, pack.byte_len, pack.align_2m != 0, pack.kind)?;
    if next.byte_len != pack.byte_len || next.block_count < blocks {
        return Err(HalError::NoSpace);
    }
    let (data, check) = bounce.split_at_mut(CHUNK);
    let mut block = 0;
    while block < blocks {
        let n = (CHUNK / B).min((blocks - block) as usize) * B;
        from.read_extent(pack, block, &mut data[..n])?;
        // What lies behind the pack's last byte is not part of it.
        let used = (pack.byte_len - block * B as u64).min(n as u64) as usize;
        data[used..n].fill(0);
        target.write_extent(&next, block, &data[..n])?;
        target.read_extent(&next, block, &mut check[..n])?;
        if data[..n] != check[..n] {
            return Err(HalError::Corrupt);
        }
        block += (n / B) as u64;
    }
    Ok(())
}

/// Stages the release into `target`: all of it into a `fresh` one, else what a system update
/// replaces (`store_update::refresh_system`); boot state from neither side. Reads the system
/// files back and returns the resident the kernel will start, and how much was read. Commits
/// nothing.
fn stage<D: BlockDevice>(target: &mut Store<'_, D>, seed: &Seed, fresh: bool, log: &IoLog) -> Result<(KvRecord, u64), String> {
    let mut bounce = vec![0; 2 * CHUNK];
    let fail = |what: &str, e: HalError| format!("{what}: {}", log.why(e));
    let mut own_resident = None;
    clear_boot_state(target).map_err(|e| fail("the old boot state", e))?;
    if let Some(f) = &seed.store {
        let image = SeedImage::open(&f.path, log)?;
        let mut ws = vec![0; workspace_len(image.block_count())];
        let mut from = Store::mount(image, &mut ws).map_err(|e| format!("{}: not a MakepadOS store ({})", f.path.display(), log.why(e)))?;
        let mut packs: Vec<ExtentEntry> = vec![];
        let mut keys: Vec<KvRecord> = vec![];
        from.for_each_extent(|e| packs.push(*e)).map_err(|e| fail("store.img", e))?;
        from.for_each_kv(b"", |r| keys.push(*r)).map_err(|e| fail("store.img", e))?;
        packs.retain(|p| p.kind != EXTENT_KIND_KERNEL_SLOT);
        keys.retain(|r| r.key() != SEED_MARK && !is_boot_state(r.key()));
        if !fresh {
            packs.retain(|p| RELEASE_PACKS.iter().any(|(id, _)| *id == p.id));
            for pack in &packs {
                let had = target.find_extent(pack.id).map_err(|e| fail("the existing packs", e))?;
                if RELEASE_PACKS.contains(&(pack.id, pack.kind)) && had.is_none_or(|h| h.kind == pack.kind) {
                    continue;
                }
                return Err(format!("pack {:#x} is not what a release keeps under that number", pack.id));
            }
        }
        // The longest runs first, while the free space is in one piece.
        packs.sort_by_key(|p| std::cmp::Reverse(p.byte_len));
        for pack in &packs {
            copy_pack(target, &mut from, pack, &mut bounce).map_err(|e| fail(&format!("pack {:#x}", pack.id), e))?;
        }
        if seed.resident.is_none() {
            own_resident = shared_resident(&mut from).map_err(|e| fail("store.img", e))?.map(|r| r.key().to_vec());
        }
        // Guest boot files belong to the disks they were installed with.
        let mut guest = false;
        for id in vm::DISKS {
            guest |= !fresh && target.find_extent(id).map_err(|e| fail("the virtual machine disks", e))?.is_some();
        }
        for rec in &keys {
            let key = rec.key();
            let resident = key == RESIDENT_KEY || OTHER_RESIDENT_KEYS.contains(&key);
            let wanted = if resident {
                own_resident.as_deref() == Some(key)
            } else {
                let boot_file = vm::BOOT_FILES.iter().any(|name| key.get(1..) == Some(name.as_bytes()));
                fresh || is_system_key(key) && !(guest && boot_file)
            };
            if wanted {
                copy_kv(target, &mut from, rec, &mut bounce[..CHUNK]).map_err(|e| fail(&String::from_utf8_lossy(key), e))?;
            }
        }
    }
    if let Some(f) = &seed.resident {
        let mut file = File::open(&f.path).map_err(|e| format!("{}: {e}", f.path.display()))?;
        let len = file.metadata().map_err(|e| format!("{}: {e}", f.path.display()))?.len();
        if len == 0 {
            return Err(format!("{} is empty", f.path.display()));
        }
        // Hashed as it is staged, so what is committed is what was checked.
        let mut hash = Sha256::new();
        target
            .stage_put_kv_stream(RESIDENT_KEY, usize::try_from(len).map_err(|_| "the resident is too long")?, &mut bounce[..CHUNK], |at, out| {
                read_at(log, &mut file, at as u64, out)?;
                hash.update(out);
                Ok(())
            })
            .map_err(|e| fail("the resident", e))?;
        if hex(&hash.finalize()) != f.sha256 {
            return Err(format!("{} changed while it was written: nothing committed", f.path.display()));
        }
        own_resident = Some(RESIDENT_KEY.to_vec());
    }
    let own = own_resident.ok_or("the payload brings no resident: nothing committed")?;
    for key in OTHER_RESIDENT_KEYS.into_iter().chain([RESIDENT_KEY]).filter(|k| *k != own) {
        if target.stat_kv(key).map_err(|e| fail("the old resident", e))?.is_some() {
            target.stage_delete_kv(key).map_err(|e| fail("the old resident", e))?;
        }
    }
    let chosen = target.stat_kv(&own).and_then(|r| r.ok_or(HalError::NotFound)).map_err(|e| fail("the new resident", e))?;
    // Each value has its own checksum, compared as it is read from the disk.
    let (mut keys, mut bytes) = (vec![], 0u64);
    target.for_each_kv(b"/sys/", |r| keys.push(*r)).map_err(|e| fail("read back", e))?;
    for rec in &keys {
        let mut cursor = target.open_kv_read(rec.key()).map_err(|e| fail("read back", e))?;
        while !matches!(target.read_kv_chunk(&mut cursor, &mut bounce).map_err(|e| fail(&format!("read back {}", String::from_utf8_lossy(rec.key())), e))?, KvChunk::Done) {}
        bytes += u64::from(rec.byte_len);
    }
    Ok((chosen, bytes))
}

fn is_boot_state(key: &[u8]) -> bool {
    BOOT_STATE.iter().any(|prefix| key.starts_with(prefix))
}

fn clear_boot_state<D: BlockDevice>(target: &mut Store<'_, D>) -> Result<(), HalError> {
    let (mut keys, mut slots) = (vec![], vec![]);
    for prefix in BOOT_STATE {
        target.for_each_kv(prefix, |r| keys.push(*r))?;
    }
    target.for_each_extent(|e| slots.extend((e.kind == EXTENT_KIND_KERNEL_SLOT).then_some(e.id)))?;
    for rec in &keys {
        target.stage_delete_kv(rec.key())?;
    }
    for id in slots {
        target.stage_free_extent(id)?;
    }
    Ok(())
}

/// The partition the plan named, on the disk it was made from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    disk: PathBuf,
    disk_bytes: u64,
    sector: u64,
    offset: u64,
    bytes: u64,
    fresh: bool,
}

struct DiskLbas<'a>(&'a mut File, u64, &'a IoLog);

impl LbaRead for DiskLbas<'_> {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), HalError> {
        read_at(self.2, self.0, lba * self.1, buf)
    }
}

/// Why nothing useful was written, and whether the disk has changed all the same.
#[derive(Debug, PartialEq, Eq)]
enum WriteError {
    /// The Store is as it was; a new one is unfinished and goes with its partition.
    Before(String),
    /// An adopted Store holds the new system, or may hold it.
    Committed(String),
}

impl From<String> for WriteError {
    fn from(why: String) -> Self {
        Self::Before(why)
    }
}

/// Opens a Store to install into. Its superblocks are two generations; when one could not be
/// read, the other may be the older, and a commit on top of that would lose the newer.
fn mount_existing<'a, D: BlockDevice>(device: D, ws: &'a mut [u8], log: &IoLog) -> Result<Store<'a, D>, String> {
    let store = Store::mount(device, ws).map_err(|e| format!("the existing Store does not open ({}): uninstall it, then install again", log.why(e)))?;
    match log.failed() {
        Some(os) => Err(format!("the disk failed while the existing Store was opened ({os}), so its newest state is not known: check the disk, then try again. Nothing written.")),
        None => Ok(store),
    }
}

fn write_store(t: &Target, seed: &Seed) -> Result<String, WriteError> {
    if seed.store.is_none() && seed.resident.is_none() {
        return Err(WriteError::Before(format!("{EMPTY} Nothing written.")));
    }
    for f in [&seed.store, &seed.resident].into_iter().flatten() {
        if sha256_file(&f.path, &mut |_, _| {})? != f.sha256 {
            return Err(WriteError::Before(format!("{} changed after it was checked: nothing written", f.path.display())));
        }
    }
    if !matches!(t.sector, 512 | 4096) {
        return Err(WriteError::Before(format!("{}-byte sectors", t.sector)));
    }
    let shown = t.disk.display();
    let mut file = OpenOptions::new().read(true).write(true).open(&t.disk).map_err(|e| format!("{shown}: {e}"))?;
    let ns = NsGeometry { lba_count: t.disk_bytes / t.sector, lba_shift: t.sector.trailing_zeros() as u8 };
    let log = IoLog::default();
    let windows = gpt::examine_namespace_windows(&mut DiskLbas(&mut file, t.sector, &log), NSID_NONE, &ns, &mut vec![0; 64 * 1024])
        .map_err(|e| format!("MakepadOS would not write to {shown} ({e:?}{}): nothing written", log.failed().map_or(String::new(), |os| format!(", {os}"))))?;
    let (first, blocks) = (windows.store.first_lba() * t.sector, windows.store.blocks_4k());
    if first != t.offset || blocks * B as u64 != t.bytes {
        return Err(WriteError::Before(format!("the Store on {shown} is not the partition that was planned: nothing written")));
    }
    if let Some(home) = &windows.home {
        let file = file.try_clone().map_err(|e| format!("{shown}: {e}"))?;
        let log = IoLog::default();
        let home = PartitionBlocks { file, first: home.first_lba() * t.sector, blocks: home.blocks_4k(), log: log.clone() };
        check_home(home, &log).map_err(|e| format!("MakepadOS would not mount the MKPHOMEF partition on {shown} ({e}): repair it, or delete that partition if nothing in it is needed, then install again. Nothing written."))?;
    }
    let fail = |what: &str, e: HalError| format!("{what}: {}", log.why(e));
    let mut ws = vec![0; workspace_len(blocks)];
    let device = PartitionBlocks { file, first, blocks, log: log.clone() };
    let mut store = if t.fresh { Store::format(device, &mut ws).map_err(|e| fail("format", e))? } else { mount_existing(device, &mut ws, &log)? };
    if !t.fresh && has_source_edits(&mut store).map_err(|e| fail("the existing Store", e))? {
        return Err(WriteError::Before("the existing Store holds local source edits, which a new system would strand: update it from MakepadOS, or uninstall first. Nothing written.".into()));
    }
    let (chosen, bytes) = stage(&mut store, seed, t.fresh, &log)?;
    // A new Store goes with its partition, committed or not.
    let committed = |why: String| if t.fresh { WriteError::Before(why) } else { WriteError::Committed(why) };
    match store.commit_outcome() {
        CommitOutcome::Committed { .. } => {}
        CommitOutcome::RolledBack { error } => return Err(WriteError::Before(format!("{}. The Store is as it was.", fail("commit", error)))),
        CommitOutcome::Unknown { error, .. } => return Err(committed(format!("{}. The Store holds the old system or the new one, whole either way.", fail("commit", error)))),
    }
    let (generation, counts) = (store.superblock().generation, (store.kv_count(), store.extent_count()));
    check_committed(store.into_device(), &mut ws, generation, &chosen).map_err(|e| committed(format!("the new system is in the Store, but reading it back failed: {e}")))?;
    Ok(format!("{} files and {} packs in MKPSTORE, generation {generation}; {} of system files read back", counts.0, counts.1, mib(bytes)))
}

/// Mounts the Store again: it must open at the generation just committed and start its resident.
fn check_committed(device: PartitionBlocks, ws: &mut [u8], generation: u64, chosen: &KvRecord) -> Result<(), String> {
    let log = device.log.clone();
    let mut store = Store::mount(device, ws).map_err(|e| log.why(e))?;
    if store.superblock().generation != generation {
        return Err(format!("it opens at generation {}, not at {generation}", store.superblock().generation));
    }
    let resident = shared_resident(&mut store).map_err(|e| log.why(e))?;
    if !resident.is_some_and(|r| (r.key(), r.byte_len, r.payload_crc32) == (chosen.key(), chosen.byte_len, chosen.payload_crc32)) {
        return Err("it does not start the resident just written".into());
    }
    Ok(())
}

/// Accepts whole disks only, by the names the plan writes.
fn disk_path(s: &str, os: Option<HostOs>) -> Result<PathBuf, String> {
    let digits = |n: &str| !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit());
    let ok = match os {
        Some(HostOs::Windows) => s.strip_prefix(r"\\.\PhysicalDrive").is_some_and(digits),
        Some(HostOs::Linux) => s.strip_prefix("/dev/").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())),
        _ => false,
    };
    if ok { Ok(s.into()) } else { Err(format!("{s:?} is not a disk of this PC")) }
}

fn parse(args: &[String]) -> Result<(Target, Seed), String> {
    let get = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
    let num = |flag: &str| get(flag).and_then(|v| v.parse::<u64>().ok()).ok_or(format!("{HELPER_ARG}: {flag} needs a number"));
    let file = |flag: &str| match (get(flag), get(&format!("{flag}-sha256"))) {
        (None, None) => Ok(None),
        (Some(path), Some(sha256)) => Ok(Some(SeedFile { path: path.into(), sha256 })),
        _ => Err(format!("{HELPER_ARG}: {flag} and {flag}-sha256 go together")),
    };
    let target = Target {
        disk: disk_path(&get("--disk").unwrap_or_default(), HostOs::this())?,
        disk_bytes: num("--disk-bytes")?,
        sector: num("--sector")?,
        offset: num("--offset")?,
        bytes: num("--bytes")?,
        fresh: args.iter().any(|a| a == "--fresh"),
    };
    Ok((target, Seed { store: file("--store")?, resident: file("--resident")? }))
}

/// The helper mode, run elevated before any window opens: `None` when the command line does not
/// ask for it.
pub fn helper_main(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some(HELPER_ARG) {
        return None;
    }
    // Opened before anything is written: a report that is not ours stops the run while nothing has changed.
    let mut report = match args.iter().position(|a| a == "--report").and_then(|i| args.get(i + 1)) {
        None => None,
        Some(path) => match open_report(path) {
            Ok(file) => Some(file),
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "error: {path}: {e}. Nothing written.");
                return Some(1);
            }
        },
    };
    let result = parse(args).map_err(WriteError::Before).and_then(|(target, seed)| write_store(&target, &seed));
    Some(conclude(result, report.as_mut().map(|f| f as &mut dyn Write)))
}

/// The report that the run which started this one made for it, still empty. Anything else of that name,
/// a link too, is somebody else's.
fn open_report(path: &str) -> std::io::Result<File> {
    let empty = |m: std::fs::Metadata| match m.is_file() && m.len() == 0 {
        true => Ok(()),
        false => Err(std::io::Error::other("not the empty report made for this run")),
    };
    empty(std::fs::symlink_metadata(path)?)?;
    let mut options = File::options();
    options.write(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    let file = options.open(path)?;
    empty(file.metadata()?)?;
    Ok(file)
}

/// Says how it went and returns the exit code. Once the new system is in the Store, a report that
/// cannot be written does not make that untrue: the code is `COMMITTED_EXIT` then.
fn conclude(result: Result<String, WriteError>, report: Option<&mut dyn Write>) -> i32 {
    let (code, line) = match result {
        Ok(ok) => (0, format!("ok: {ok}")),
        Err(WriteError::Before(e)) => (1, format!("error: {e}")),
        Err(WriteError::Committed(e)) => (COMMITTED_EXIT, format!("error: {e}")),
    };
    // Not `println!`, which panics where nobody listens any more.
    let _ = if code == 0 { writeln!(std::io::stdout(), "{line}") } else { writeln!(std::io::stderr(), "{line}") };
    let Some(Err(e)) = report.map(|f| writeln!(f, "{line}").and_then(|()| f.flush())) else { return code };
    let _ = writeln!(std::io::stderr(), "error: the report cannot be written ({e}){}", if code == 1 { "" } else { ": the new system is in the Store all the same" });
    if code == 0 { COMMITTED_EXIT } else { code }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::x86_esp_image::scratch_dir;
    use dho900_pkg::entries::test_mkplz4;
    use makepad_os_core::gpt::{GptEntry, LbaWrite, MAKEPADOS_HOME_TYPE_GUID, MAKEPADOS_STORE_TYPE_GUID};
    use makepad_os_core::store::EXTENT_KIND_VM_DISK;

    /// A payload's `store.img` with these keys and one pack.
    pub(crate) fn test_store(keys: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut image = vec![0u8; 2 << 20];
        let mut ws = vec![0; workspace_len((image.len() / B) as u64)];
        let mut s = Store::format(&mut image[..], &mut ws).unwrap();
        for (key, value) in keys {
            s.stage_put_kv(key, value).unwrap();
        }
        s.stage_put_extent(STORE_EXTENT_ID_STD_BUNDLE, &[7; 9000], EXTENT_KIND_STD_BUNDLE).unwrap();
        if keys.iter().any(|(key, _)| is_boot_state(key)) {
            s.stage_put_extent(9, &[8; 5000], EXTENT_KIND_KERNEL_SLOT).unwrap();
        }
        s.commit().unwrap();
        drop(s);
        image
    }

    fn file(dir: &Path, name: &str, bytes: &[u8]) -> Option<SeedFile> {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        Some(SeedFile { sha256: sha256_file(&path, &mut |_, _| {}).unwrap(), path })
    }

    struct Lbas(File);
    impl LbaWrite for Lbas {
        fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), HalError> {
            write_at(&IoLog::default(), &mut self.0, lba * 512, buf)
        }
    }

    const DISK: u64 = 20 << 20;
    const OFFSET: u64 = 2 << 20;
    const BYTES: u64 = 12 << 20;

    /// A Store, and a Home partition right behind it.
    fn test_disk(dir: &Path) -> Target {
        let path = dir.join("disk.img");
        let f = File::create(&path).unwrap();
        f.set_len(DISK).unwrap();
        let entry = |type_guid, id, at: u64, bytes: u64| GptEntry { type_guid, unique_guid: [id; 16], first_lba: at / 512, last_lba: (at + bytes) / 512 - 1, attrs: 0 };
        let entries = [entry(MAKEPADOS_STORE_TYPE_GUID, 3, OFFSET, BYTES), entry(MAKEPADOS_HOME_TYPE_GUID, 4, OFFSET + BYTES, 4 << 20)];
        gpt::write_named_table(&mut Lbas(f), &NsGeometry { lba_count: DISK / 512, lba_shift: 9 }, [2; 16], &entries, &["MKPSTORE", "MKPHOMEF"]).unwrap();
        write_home(&path, 0, &exfat());
        Target { disk: path, disk_bytes: DISK, sector: 512, offset: OFFSET, bytes: BYTES, fresh: true }
    }

    /// A small exFAT volume, as a larger Home partition may hold one.
    fn exfat() -> Vec<u8> {
        let mut image = vec![0; fs_exfat::format::volume_size(&[]).unwrap() as usize];
        fs_exfat::format::format(&[], 0, |at, data| {
            image[at as usize..][..data.len()].copy_from_slice(data);
            Ok(())
        })
        .unwrap();
        image
    }

    fn write_home(disk: &Path, at: u64, bytes: &[u8]) {
        let mut f = OpenOptions::new().write(true).open(disk).unwrap();
        write_at(&IoLog::default(), &mut f, OFFSET + BYTES + at, bytes).unwrap();
    }

    fn partition(disk: &Path, first: u64, bytes: u64) -> PartitionBlocks {
        let file = OpenOptions::new().read(true).write(true).open(disk).unwrap();
        PartitionBlocks { file, first, blocks: bytes / B as u64, log: IoLog::default() }
    }

    fn with_store<T>(t: &Target, f: impl FnOnce(&mut Store<'_, PartitionBlocks>) -> T) -> T {
        let mut ws = vec![0; workspace_len(BYTES / B as u64)];
        f(&mut Store::mount(partition(&t.disk, OFFSET, BYTES), &mut ws).unwrap())
    }

    fn value(s: &mut Store<'_, PartitionBlocks>, key: &[u8]) -> Option<Vec<u8>> {
        let mut out = vec![0; s.stat_kv(key).unwrap()?.byte_len as usize];
        s.get_kv(key, &mut out).unwrap();
        Some(out)
    }

    #[test]
    fn a_new_store_gets_the_payload_and_an_update_keeps_what_is_the_owners() {
        let dir = scratch_dir("seed").unwrap();
        let mut t = test_disk(&dir);
        let long = vec![4u8; 150_000];
        // An image taken from a running machine brings its slots and staged updates along.
        let stale: Vec<(&[u8], &[u8])> = BOOT_STATE.iter().map(|key| (*key, &b"another machine's"[..])).collect();
        let release = test_store(&[&[(SEED_MARK, &b"1"[..]), (b"/sys/makepad-jit.elf.lz4", b"in the image"), (b"/apps/a", &long), (b"/etc/hostname", b"shipped")], &stale[..]].concat());
        let seed = Seed { store: file(&dir, "store.img.lz4", &test_mkplz4(&release)), resident: file(&dir, "makepad-jit.lz4", b"resident 1") };
        assert_eq!(seed.inspect().unwrap(), "13 files and 2 packs and the resident");
        let before = std::fs::read(&t.disk).unwrap();
        let done = write_store(&t, &seed).unwrap();
        assert!(done.starts_with("3 files and 1 packs in MKPSTORE"), "{done}");
        let after = std::fs::read(&t.disk).unwrap();
        let outside = |d: &[u8]| [&d[..OFFSET as usize], &d[(OFFSET + BYTES) as usize..]].concat();
        assert!(outside(&before) == outside(&after), "nothing outside the partition is written");
        let no_boot_state = |s: &mut Store<'_, PartitionBlocks>| {
            assert_eq!(s.find_extent(9).unwrap(), None);
            for prefix in BOOT_STATE {
                s.for_each_kv(prefix, |r| panic!("{} would start an older system", String::from_utf8_lossy(r.key()))).unwrap();
            }
        };
        with_store(&t, |s| {
            no_boot_state(s);
            assert_eq!(value(s, RESIDENT_KEY).unwrap(), b"resident 1");
            assert_eq!(value(s, b"/apps/a").unwrap(), long);
            assert!(value(s, SEED_MARK).is_none() && value(s, OTHER_RESIDENT_KEYS[1]).is_none(), "no other name hides the resident from an update");
            let pack = s.find_extent(STORE_EXTENT_ID_STD_BUNDLE).unwrap().unwrap();
            let mut data = vec![0; 3 * B];
            s.read_extent(&pack, 0, &mut data).unwrap();
            assert_eq!(data[..9000], [7; 9000]);
            s.put_kv(b"/etc/hostname", b"mine").unwrap();
            s.put_kv(b"/data/note", b"kept").unwrap();
            s.put_kv(OTHER_RESIDENT_KEYS[0], b"old").unwrap();
            s.put_kv(b"/vm/initrd", b"the guest's").unwrap();
            s.stage_put_extent(vm::DISKS[0], &[8; 5000], EXTENT_KIND_VM_DISK).unwrap();
            s.stage_put_extent(9, &[8; 5000], EXTENT_KIND_KERNEL_SLOT).unwrap();
            for key in [&b"/sys/boot/self_update.bin"[..], b"/boot/slot_b/makepad-jit.elf", b"/boot/active_slot", b"/boot/previous/trial", b"/cache/ota/apply"] {
                s.stage_put_kv(key, b"an older system").unwrap();
            }
            s.commit().unwrap();
        });
        // An adopted store, and a release that carries its resident itself.
        t.fresh = false;
        let release = test_store(&[
            (OTHER_RESIDENT_KEYS[0], b""), (RESIDENT_KEY, b"resident 2"), (b"/etc/hostname", b"shipped"), (b"/apps/a", b"new"), (b"/data/note", b"shipped"), (b"/data/more", b"shipped"),
            (b"/vm/initrd", b"shipped"),
        ]);
        let next = Seed { store: file(&dir, "store.img", &release), resident: None };
        write_store(&t, &next).unwrap();
        with_store(&t, |s| {
            assert_eq!(value(s, b"/etc/hostname").unwrap(), b"mine");
            assert_eq!(value(s, b"/data/note").unwrap(), b"kept");
            assert_eq!((value(s, b"/apps/a").unwrap(), value(s, RESIDENT_KEY).unwrap()), (b"new".to_vec(), b"resident 2".to_vec()));
            assert!(value(s, OTHER_RESIDENT_KEYS[0]).is_none(), "neither the old one nor the empty one of the release");
            assert!(value(s, b"/data/more").is_none() && value(s, b"/vm/initrd").unwrap() == b"the guest's", "a release brings system keys only");
            let disk = s.find_extent(vm::DISKS[0]).unwrap().unwrap();
            assert_eq!((disk.byte_len, disk.kind), (5000, EXTENT_KIND_VM_DISK));
            no_boot_state(s);
            s.put_kv(b"/overlay/src/x.rs", b"edit").unwrap();
        });
        assert!(matches!(write_store(&t, &next), Err(WriteError::Before(e)) if e.contains("local source edits")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_run_leaves_the_store_as_it_was() {
        let dir = scratch_dir("seed-atomic").unwrap();
        let mut t = test_disk(&dir);
        write_store(&t, &Seed { store: None, resident: file(&dir, "one", b"resident 1") }).unwrap();
        t.fresh = false;
        with_store(&t, |s| {
            let generation = s.superblock().generation;
            let changed = Seed { store: None, resident: file(&dir, "two", b"resident 2").map(|f| SeedFile { sha256: "0".repeat(64), ..f }) };
            assert!(stage(s, &changed, false, &IoLog::default()).unwrap_err().contains("changed while it was written"));
            s.abort();
            let none = Seed { store: file(&dir, "none.img", &test_store(&[(b"/apps/a", b"a"), (RESIDENT_KEY, b"")])), resident: None };
            assert!(stage(s, &none, false, &IoLog::default()).unwrap_err().contains("no resident"));
            s.abort();
            assert_eq!((s.superblock().generation, value(s, RESIDENT_KEY).unwrap()), (generation, b"resident 1".to_vec()));
            // A pack shorter than its own length is refused, not copied short.
            let mut ws = vec![0; workspace_len(512)];
            let mut image = test_store(&[]);
            let mut from = Store::mount(&mut image[..], &mut ws).unwrap();
            let mut pack = from.find_extent(STORE_EXTENT_ID_STD_BUNDLE).unwrap().unwrap();
            pack.block_count = 1;
            assert_eq!(copy_pack(s, &mut from, &pack, &mut vec![0; 2 * CHUNK]), Err(HalError::Corrupt));
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A disk with one block that no longer reads.
    struct BadBlock(PartitionBlocks, u64);
    impl BlockDevice for BadBlock {
        fn block_count(&self) -> u64 {
            self.0.block_count()
        }
        fn read_blocks(&mut self, block: u64, buf: &mut [u8]) -> Result<(), HalError> {
            if (block..block + (buf.len() / B) as u64).contains(&self.1) {
                return self.0.log.note("read", self.1 * B as u64, Err(std::io::Error::other("unrecovered read error")));
            }
            self.0.read_blocks(block, buf)
        }
        fn write_blocks(&mut self, block: u64, buf: &[u8]) -> Result<(), HalError> {
            self.0.write_blocks(block, buf)
        }
        fn flush(&mut self) -> Result<(), HalError> {
            self.0.flush()
        }
    }

    #[test]
    fn a_store_whose_newer_superblock_does_not_read_is_not_adopted() {
        let dir = scratch_dir("seed-bad-block").unwrap();
        let t = test_disk(&dir);
        write_store(&t, &Seed { store: None, resident: file(&dir, "one", b"resident 1") }).unwrap();
        let newest = with_store(&t, |s| {
            s.put_kv(b"/data/note", b"newest").unwrap();
            s.superblock().generation
        });
        // A generation lies in the slot of its parity.
        let bad = || BadBlock(partition(&t.disk, OFFSET, BYTES), newest % 2);
        let mut ws = vec![0; workspace_len(BYTES / B as u64)];
        assert_eq!(Store::mount(bad(), &mut ws).unwrap().superblock().generation, newest - 1, "an older generation opens in its place");
        let device = bad();
        let log = device.0.log.clone();
        let err = mount_existing(device, &mut ws, &log).err().unwrap();
        assert!(err.contains("unrecovered read error") && err.contains("Nothing written"), "{err}");
        assert!(mount_existing(partition(&t.disk, OFFSET, BYTES), &mut ws, &IoLog::default()).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_report_that_fails_never_hides_a_committed_store() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let code = |result, full: bool| {
            let (mut text, mut broken) = (vec![], Full);
            let code = conclude(result, Some(if full { &mut broken } else { &mut text }));
            (code, String::from_utf8(text).unwrap())
        };
        let before = || Err(WriteError::Before("no".into()));
        let committed = || Err(WriteError::Committed("half".into()));
        assert_eq!(code(Ok("done".into()), false), (0, "ok: done\n".into()));
        assert_eq!((code(before(), false).0, code(committed(), false).0), (1, COMMITTED_EXIT));
        assert_eq!((code(Ok("done".into()), true).0, code(before(), true).0, code(committed(), true).0), (COMMITTED_EXIT, 1, COMMITTED_EXIT));
        // A report that says something already, or is not there, is not the one made for this run.
        let dir = scratch_dir("seed-report").unwrap();
        let report = dir.join("r.store");
        let run = || helper_main(&["installer", HELPER_ARG, "--report", report.to_str().unwrap()].map(String::from));
        assert_eq!((run(), report.exists()), (Some(1), false));
        std::fs::write(&report, b"mine").unwrap();
        assert_eq!(run(), Some(1));
        assert_eq!(std::fs::read(&report).unwrap(), b"mine");
        // The empty one is, and takes what the writer says, good or bad.
        std::fs::write(&report, b"").unwrap();
        assert_eq!(conclude(Ok("done".into()), Some(&mut open_report(report.to_str().unwrap()).unwrap())), 0);
        assert_eq!(std::fs::read(&report).unwrap(), b"ok: done\n");
        std::fs::write(&report, b"").unwrap();
        assert_eq!(run(), Some(1));
        assert!(std::fs::read_to_string(&report).unwrap().starts_with("error: "));
        #[cfg(unix)]
        {
            let empty = dir.join("empty");
            std::fs::write(&empty, b"").unwrap();
            std::fs::remove_file(&report).unwrap();
            std::os::unix::fs::symlink(&empty, &report).unwrap();
            assert_eq!(run(), Some(1));
            assert_eq!(std::fs::read(&empty).unwrap(), b"", "a link is not followed");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_writer_refuses_another_partition_disk_or_payload() {
        let dir = scratch_dir("seed-refuse").unwrap();
        let t = test_disk(&dir);
        let seed = Seed { store: None, resident: file(&dir, "makepad-jit", b"resident") };
        let before = std::fs::read(&t.disk).unwrap();
        let refuse = |t: Target, seed: &Seed, want: &str| {
            let WriteError::Before(err) = write_store(&t, seed).unwrap_err() else { panic!("{want}: committed") };
            assert!(err.contains(want), "{want}: {err}");
        };
        refuse(Target { offset: OFFSET + 4096, ..t.clone() }, &seed, "not the partition that was planned");
        refuse(Target { bytes: BYTES / 2, ..t.clone() }, &seed, "not the partition that was planned");
        refuse(Target { disk_bytes: DISK / 2, ..t.clone() }, &seed, "would not write");
        refuse(Target { fresh: false, ..t.clone() }, &seed, "does not open");
        refuse(t.clone(), &Seed::default(), "neither store.img nor makepad-jit");
        std::fs::write(dir.join("makepad-jit"), b"swapped!").unwrap();
        refuse(t.clone(), &seed, "changed after it was checked");
        assert!(before == std::fs::read(&t.disk).unwrap(), "a refusal writes nothing");
        std::fs::write(dir.join("makepad-jit"), b"resident").unwrap();
        // The signature alone is no exFAT volume, nor is one with a damaged boot region. (The
        // driver could still read it from its backup, but not write: no Home either.)
        write_home(&t.disk, 64, &[1]);
        refuse(t.clone(), &seed, "exFAT: ReadOnly");
        write_home(&t.disk, 0, &vec![0; exfat().len()]);
        refuse(t.clone(), &seed, "neither exFAT nor MPFS");
        write_home(&t.disk, 3, b"EXFAT   ");
        refuse(t.clone(), &seed, "exFAT: Corrupt");
        write_home(&t.disk, 0, &[0; B]);
        Mpfs::format(MpfsDevice(partition(&t.disk, OFFSET + BYTES, 4 << 20)), [1; 16], "Home").unwrap();
        let home = || partition(&t.disk, OFFSET + BYTES, 4 << 20);
        check_home(home(), &IoLog::default()).unwrap();
        // A superblock that does not read may be the newest one, though another one opens.
        let device = BadBlock(home(), 3);
        let log = device.0.log.clone();
        let err = check_home(device, &log).unwrap_err();
        assert!(err.contains("the disk failed") && err.contains("unrecovered read error"), "{err}");
        // Sound superblocks over a damaged tree mount, and then the kernel finds no root in it.
        let root = Mpfs::mount(MpfsDevice(home())).unwrap().superblock().fs_tree_root;
        write_home(&t.disk, root * B as u64, &[0x5A; B]);
        assert!(Mpfs::mount(MpfsDevice(home())).is_ok());
        refuse(t.clone(), &seed, "its root folder does not read: Corrupt");
        // What the OS says about a failed transfer reaches the person.
        let empty = Seed { store: None, resident: file(&dir, "none", b"") };
        assert!(empty.inspect().unwrap_err().contains("is empty"));
        let log = IoLog::default();
        let mut short = File::open(dir.join("makepad-jit")).unwrap();
        let e = read_at(&log, &mut short, 0, &mut [0; 512]).unwrap_err();
        assert!(log.why(e).starts_with("Io: read at byte 0: "), "{}", log.why(e));
        let junk = Seed { store: file(&dir, "store.img", &[5; 100_000]), resident: None };
        assert!(junk.inspect().unwrap_err().contains("not a MakepadOS store"));
        let bare = Seed { store: file(&dir, "bare.img", &test_store(&[(b"/a", b"b")])), resident: None };
        assert!(bare.inspect().unwrap_err().contains("no resident"));
        for (os, good) in [(HostOs::Windows, r"\\.\PhysicalDrive0"), (HostOs::Linux, "/dev/nvme0n1")] {
            assert!(disk_path(good, Some(os)).is_ok());
            for bad in ["", r"\\.\C:", r"\\.\PhysicalDrive0\x", "/dev/../sda", "/etc/passwd", "disk.img"] {
                assert!(disk_path(bad, Some(os)).is_err(), "{bad}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
