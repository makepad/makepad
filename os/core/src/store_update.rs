//! Whole-store updates: refresh the system files of a mounted store in a single committed
//! generation, and carry a machine's own state into a full replacement image of its store.
#![forbid(unsafe_code)]

pub mod vm;

use crate::hal::HalError;
use crate::jit_cache_pack::{installed, stage_selected, stale_slabs, CODEDB_DIR, POOL_DIR, RELEASE_DIR, RELEASE_SELECTOR_KEY, SLABS_DIR};
use crate::ota::Sha256;
use crate::pool_wire::SELECTOR_LEN;
pub use crate::self_update::{slot_resident_key, slot_resident_record_key, AB_RESIDENT_A_KEY, AB_RESIDENT_B_KEY, AB_RESIDENT_RECORD_A_KEY, AB_RESIDENT_RECORD_B_KEY};
use crate::self_update::{installed_resident_key, shared_resident_key, SelfUpdateRecord, SlotResident, SHARED_RESIDENT_KEYS};
use crate::store::{
    decode_overlay_manifest_count, workspace_len, BlockDevice, Bundle, ExtentEntry, GitPackExtentHeader,
    KvChunk, KvRecord, Store, StoreSuperblock, EXTENT_KIND_VM_DISK, EXTENT_KIND_GIT_PACK, EXTENT_KIND_STD_BUNDLE, GIT_EXTENT_FLAG_THIN_OVERLAY,
    OVERLAY_MANIFEST_HEADER_LEN, STORE_BLOCK_SIZE as B, STORE_EXTENT_2M_BLOCKS, STORE_EXTENT_ID_GIT_PACK as BASE,
    STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, STORE_EXTENT_ID_GIT_PACK_APPS, STORE_EXTENT_ID_STD_BUNDLE, STORE_FIRST_DATA_BLOCK, STORE_KV_PER_BLOCK, STORE_MAX_KEY_LEN,
};
use crate::abi::{time_zone::TIME_ZONE_PATH, STORE_MAGIC};
use alloc::{format, string::String, vec::Vec};

// Keep bulk copies and readback out of the default metadata cache.
const CHUNK: usize = 2 * crate::block_cache::CACHE_INSERT_MAX_BYTES;
const MANIFEST: &[u8] = b"/git/packs/manifest.bin";
const HEAD_KEY: &[u8] = b"/git/HEAD";
/// The trees a release replaces key by key. Device and user state (`/etc/`, `/firmware/`,
/// `/home/`, `/secrets/`) lies outside them.
const SYSTEM_TREES: [&[u8]; 4] = [b"/git/", b"/apps/", b"/std/", b"/vm/"];
/// Optional source packs and the standard library.
const OPTIONAL_PACKS: [(u64, u8); 3] = [
    (STORE_EXTENT_ID_GIT_PACK_APPS, EXTENT_KIND_GIT_PACK),
    (STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, EXTENT_KIND_GIT_PACK), (STORE_EXTENT_ID_STD_BUNDLE, EXTENT_KIND_STD_BUNDLE),
];
/// This machine's own trees: its Bluetooth bonds and controller address, saved Wi-Fi networks and
/// fleet identity, the firmware an owner installed, its secrets and its user files.
const PRESERVED_TREES: [&[u8]; 6] = [b"/etc/bt/", b"/etc/wifi/", b"/etc/fleet/", b"/firmware/", b"/secrets/", b"/home/"];
/// Its host settings, and the two under `/cache/` that are choices rather than copies.
const PRESERVED_KEYS: [&[u8]; 6] = [
    b"/etc/hostname", b"/etc/desk-link.conf", b"/etc/ota.key", b"/etc/devhub.conf", b"/cache/devhub/lease.conf",
    TIME_ZONE_PATH.as_bytes(),
];
/// What the pairing codec carries itself: bonds and the address they belong to never mix.
const BOND_KEYS: [&[u8]; 4] = [b"/etc/bt/paired.bin", b"/etc/bt/bd_addr", b"/secrets/bt/paired.bin", b"/secrets/bt/bd_addr"];

/// Device identity, credentials and user data. A system update never writes or deletes such a
/// key, a full store replacement carries it over, and a seed imports it only where the store has
/// none. Everything else is a release's to replace. That includes `/cache/`: a replacement drops
/// it, because whatever lies there can be made again.
pub fn is_preserved_device_or_user_key(key: &[u8]) -> bool {
    PRESERVED_KEYS.contains(&key) || PRESERVED_TREES.iter().any(|tree| key.starts_with(tree))
}

/// The OTA service's staging area. Payloads land under [`OTA_STAGE_PREFIX`] a chunk at a time,
/// [`OTA_STAGED_KEY`] lists the verified ones, and [`OTA_APPLY_KEY`] asks [`commit_staged`] to
/// move them into place.
pub const OTA_ROOT: &[u8] = b"/cache/ota/";
pub const OTA_STAGE_PREFIX: &[u8] = b"/cache/ota/stage/";
/// The shared resident's item name. Every device takes this one, and puts the resident where its
/// store keeps it ([`installed_resident_key`]).
pub const RESIDENT_ITEM: &str = "sys/makepad-jit.elf";
/// The [`OtaRecord`] of the items staged and verified so far.
pub const OTA_STAGED_KEY: &[u8] = b"/cache/ota/staged";
/// The [`OtaRecord`] that [`commit_staged`] replays until it has committed.
pub const OTA_APPLY_KEY: &[u8] = b"/cache/ota/apply";
/// Where a staged cache file may land: the installed archives, the device's own pool and the
/// sealed CodeDB generations, never another cache.
const OTA_CACHE_TREES: [&str; 4] = [RELEASE_DIR, POOL_DIR, CODEDB_DIR, SLABS_DIR];
const OTA_RECORD_MAGIC: &str = "MKPOTA1";
/// Why the last staged update did not stay in place, for the OTA status. Gone after one that does.
pub const OTA_RESULT_KEY: &[u8] = b"/boot/ota_result";
/// The [`RunningKernel`] that mounted this store last, for an update that brings no kernel.
pub const RUNNING_KERNEL_KEY: &[u8] = b"/boot/running_kernel";
/// The resident an update replaced, kept until the new one has proven itself.
pub const PREVIOUS_RESIDENT_KEY: &[u8] = b"/boot/previous/makepad-jit.elf";
/// The [`ResidentTrial`] of the resident that replaced it.
pub const RESIDENT_TRIAL_KEY: &[u8] = b"/boot/previous/trial";
/// Boots an unproven resident gets. One fewer than an Apple board allows before it holds in
/// recovery, so the old resident is back by then.
const RESIDENT_STARTS: u32 = 2;
/// An apply record lists a release's files, not its file contents.
pub const OTA_RECORD_MAX: usize = 1 << 20;

/// What a system update does with the source edits under `/overlay/` when it replaces the
/// base pack they sit on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayEdits {
    /// Refuse the update (`AlreadyMapped`) while any edit exists.
    Refuse,
    /// Keep every edit as it is, now over the new base.
    Keep,
    /// Delete every edit in the update's own generation.
    Discard,
}

impl OverlayEdits {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Refuse => "refuse",
            Self::Keep => "keep",
            Self::Discard => "discard",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "refuse" => Some(Self::Refuse),
            "keep" => Some(Self::Keep),
            "discard" => Some(Self::Discard),
            _ => None,
        }
    }
}

/// Where a staged item lands when its update commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedTarget {
    /// The store key `/` + item.
    Key,
    /// An OTA-only receipt for a complete guest upload.
    VmManifest,
    /// One of the release packs `refresh_system` replaces.
    Pack { id: u64, kind: u8 },
}

/// OTA may install named release packs, build disks and system keys
/// including the code pool and CodeDB. Items have plain relative path
/// segments, so a record line or a stage key cannot be forged from one.
pub fn staged_target(item: &str) -> Option<StagedTarget> {
    if let Some((id, _)) = vm::part(item) { return Some(StagedTarget::Pack { id, kind: EXTENT_KIND_VM_DISK }); }
    match item {
        vm::MANIFEST => return Some(StagedTarget::VmManifest),
        "pack/apps" => return Some(StagedTarget::Pack { id: STORE_EXTENT_ID_GIT_PACK_APPS, kind: EXTENT_KIND_GIT_PACK }),
        "pack/base" => return Some(StagedTarget::Pack { id: BASE, kind: EXTENT_KIND_GIT_PACK }),
        "pack/commercial" => return Some(StagedTarget::Pack { id: STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, kind: EXTENT_KIND_GIT_PACK }),
        "pack/std" => return Some(StagedTarget::Pack { id: STORE_EXTENT_ID_STD_BUNDLE, kind: EXTENT_KIND_STD_BUNDLE }),
        // One name per payload: a record never brings two residents.
        _ if item != RESIDENT_ITEM && SHARED_RESIDENT_KEYS.contains(&target_key(item).as_slice()) => return None,
        _ => {}
    }
    let plain = |s: &str| !s.is_empty() && s != "." && s != ".."
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
    if OTA_STAGE_PREFIX.len() + item.len() > STORE_MAX_KEY_LEN || !item.split('/').all(plain) {
        return None;
    }
    let key = target_key(item);
    let cache = OTA_CACHE_TREES.iter().any(|tree| key.starts_with(tree.as_bytes()) && key.len() > tree.len());
    ((is_system_key(&key) || cache) && !is_preserved_device_or_user_key(&key)).then_some(StagedTarget::Key)
}

/// The store key an item of [`StagedTarget::Key`] lands at; for [`RESIDENT_ITEM`] see there.
pub fn target_key(item: &str) -> Vec<u8> {
    [&b"/"[..], item.as_bytes()].concat()
}

/// The key the item's payload is staged at.
pub fn stage_key(item: &str) -> Vec<u8> {
    [OTA_STAGE_PREFIX, item.as_bytes()].concat()
}

/// One verified payload: its item name, length and SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtaItem {
    pub item: String,
    pub len: u64,
    pub sha256: [u8; 32],
}

/// The staged or applied update: one `MKPOTA1 overlay=<edits>` line, then one
/// `<sha256 hex> <len> <item>` line per item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtaRecord {
    /// SHA-256 of the kernel the update is for: the image staged with it, else the one that ran
    /// ([`RUNNING_KERNEL_KEY`]). No other kernel may commit it. `None` from a sender that could
    /// not tell.
    pub kernel: Option<[u8; 32]>,
    pub overlay: OverlayEdits,
    pub items: Vec<OtaItem>,
}

struct UpdateLayout {
    packs: Vec<(u64, u8, u64)>,
    moved: u64,
}

impl UpdateLayout {
    /// Each pack needs a contiguous run while its old version stays
    /// pinned. The transaction also copies the bitmap and directory.
    fn blocks(&self, keys: u64, bitmap: u64) -> u64 {
        let payload = self.packs.iter().map(|(_, _, len)| len.div_ceil(B as u64)).sum::<u64>();
        let directory = (keys + self.moved).div_ceil(STORE_KV_PER_BLOCK as u64);
        payload + bitmap + directory + 2 * self.packs.len() as u64 + 2
    }
}

impl OtaRecord {
    fn layout(&self) -> Result<UpdateLayout, HalError> {
        let mut layout = UpdateLayout { packs: Vec::new(), moved: 0 };
        for item in &self.items {
            match staged_target(&item.item).ok_or(HalError::InvalidArg)? {
                StagedTarget::Key => layout.moved += 1,
                StagedTarget::VmManifest => {}
                StagedTarget::Pack { id, kind } => {
                    // One extent per disk even when the image spans many KVs.
                    if let Some((_, _, len)) = layout.packs.iter_mut().find(|p| p.0 == id) {
                        *len = len.checked_add(item.len).ok_or(HalError::Corrupt)?;
                    } else {
                        layout.packs.push((id, kind, item.len));
                    }
                }
            }
        }
        Ok(layout)
    }

    /// Lower bound before draining leases. The boot transaction checks
    /// the actual directory size and allocates each contiguous run.
    pub fn activation_bytes(&self, store_bytes: u64) -> Result<u64, HalError> {
        let bitmap = store_bytes.div_ceil(8 * B as u64 * B as u64);
        let blocks = self.layout()?.blocks(self.items.len() as u64, bitmap);
        blocks.checked_mul(B as u64).ok_or(HalError::NoSpace)
    }

    pub fn new(overlay: OverlayEdits) -> Self {
        Self { kernel: None, overlay, items: Vec::new() }
    }

    /// Adds `item`, replacing an earlier payload of the same name.
    pub fn upsert(&mut self, item: OtaItem) {
        self.items.retain(|i| i.item != item.item);
        self.items.push(item);
    }

    pub fn encode(&self) -> Vec<u8> {
        use core::fmt::Write;
        let mut text = String::new();
        let _ = write!(text, "{OTA_RECORD_MAGIC} overlay={}", self.overlay.as_str());
        if let Some(kernel) = &self.kernel { let _ = write!(text, " kernel={}", hex(kernel)); }
        text.push('\n');
        for i in &self.items {
            let _ = writeln!(text, "{} {} {}", hex(&i.sha256), i.len, i.item);
        }
        text.into_bytes()
    }

    /// `Corrupt` for a malformed record; `InvalidArg` for an item no update may write or one
    /// listed twice.
    pub fn parse(raw: &[u8]) -> Result<Self, HalError> {
        if raw.len() > OTA_RECORD_MAX { return Err(HalError::Corrupt); }
        let text = core::str::from_utf8(raw).map_err(|_| HalError::Corrupt)?;
        let mut lines = text.lines();
        let head = lines.next().and_then(|l| l.strip_prefix(OTA_RECORD_MAGIC)).and_then(|l| l.strip_prefix(" overlay=")).ok_or(HalError::Corrupt)?;
        let (overlay, kernel) = match head.split_once(" kernel=") {
            Some((overlay, kernel)) => (overlay, Some(parse_hex(kernel).ok_or(HalError::Corrupt)?)),
            None => (head, None),
        };
        let mut record = Self { kernel, ..Self::new(OverlayEdits::parse(overlay).ok_or(HalError::Corrupt)?) };
        for line in lines {
            let mut words = line.split(' ');
            let (Some(digest), Some(len), Some(item), None) = (words.next(), words.next(), words.next(), words.next()) else {
                return Err(HalError::Corrupt);
            };
            let sha256 = parse_hex(digest).ok_or(HalError::Corrupt)?;
            // Digits only: the number parser also takes a sign.
            if len.is_empty() || !len.bytes().all(|b| b.is_ascii_digit()) { return Err(HalError::Corrupt); }
            let len = len.parse().map_err(|_| HalError::Corrupt)?;
            if staged_target(item).is_none() || record.items.iter().any(|i| i.item == item) {
                return Err(HalError::InvalidArg);
            }
            record.items.push(OtaItem { item: item.into(), len, sha256 });
        }
        Ok(record)
    }
}

fn hex(bytes: &[u8; 32]) -> String {
    use core::fmt::Write;
    bytes.iter().fold(String::with_capacity(64), |mut text, b| {
        let _ = write!(text, "{b:02x}");
        text
    })
}

fn parse_hex(text: &str) -> Option<[u8; 32]> {
    // Digits only: the number parser also takes a sign.
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    let mut out = [0; 32];
    for (i, b) in out.iter_mut().enumerate() { *b = u8::from_str_radix(&text[2 * i..][..2], 16).ok()?; }
    Some(out)
}

/// The kernel that mounts the store.
pub struct RunningKernel<'k> {
    /// SHA-256 of the part of its image it can still read: all of it, or the text that leads a
    /// flat Image, `len` bytes.
    pub sha256: [u8; 32],
    pub len: u64,
    /// Where the store may hold its whole image, when `len` is less.
    pub images: &'k [&'k [u8]],
    /// Whether this board starts a kernel that mounts the store and then hands over to a stored one.
    pub hands_over: bool,
}

/// Whose turn a mount is for something that waits for one kernel.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    Now,
    /// Another kernel runs, but may still hand over to the one awaited.
    Later,
    Never,
}

/// Present: the last mount was a [`Turn::Later`]. A second one in a row is a [`Turn::Never`].
const PASSED_OVER_KEY: &[u8] = b"/boot/passed_over";

impl RunningKernel<'_> {
    /// Whether this kernel is `target`: its own digest, or that of a stored image that starts
    /// with the bytes that run.
    fn is<D: BlockDevice>(&self, store: &mut Store<'_, D>, target: &[u8; 32]) -> Result<bool, HalError> {
        if *target == self.sha256 { return Ok(true); }
        let mut buf = Vec::new();
        for key in self.images {
            let image = match store.snapshot_kv(key) {
                Ok(image) if u64::from(image.byte_len) >= self.len => image,
                Ok(_) | Err(HalError::NotFound) => continue,
                Err(e) => return Err(e),
            };
            if buf.is_empty() {
                buf.try_reserve_exact(CHUNK).map_err(|_| HalError::OutOfMemory)?;
                buf.resize(CHUNK, 0);
            }
            let (mut whole, mut head) = (Sha256::new(), Sha256::new());
            let mut off = 0;
            while off < u64::from(image.byte_len) {
                let n = store.read_snapshot(&image, off, &mut buf)?;
                if n == 0 { return Err(HalError::Io); }
                whole.update(&buf[..n]);
                head.update(&buf[..self.len.saturating_sub(off).min(n as u64) as usize]);
                off += n as u64;
            }
            if whole.finalize() == *target { return Ok(head.finalize() == self.sha256); }
        }
        Ok(false)
    }

    fn turn<D: BlockDevice>(&self, store: &mut Store<'_, D>, target: &[u8; 32]) -> Result<Turn, HalError> {
        if self.is(store, target)? { return Ok(Turn::Now); }
        Ok(if self.hands_over && store.stat_kv(PASSED_OVER_KEY)?.is_none() { Turn::Later } else { Turn::Never })
    }
}

/// A resident that has not proven itself on the kernel it came for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResidentTrial {
    kernel: [u8; 32],
    starts: u32,
    /// Which resident: another one stored since then is none of this trial's business.
    len: u32,
    crc32: u32,
}

impl ResidentTrial {
    fn encode(&self) -> [u8; 44] {
        let mut out = [0; 44];
        out[..32].copy_from_slice(&self.kernel);
        for (at, word) in [(32, self.starts), (36, self.len), (40, self.crc32)] { out[at..at + 4].copy_from_slice(&word.to_le_bytes()); }
        out
    }

    fn load<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<Option<Self>, HalError> {
        let mut raw = [0; 44];
        match store.get_kv(RESIDENT_TRIAL_KEY, &mut raw) {
            Ok(44) => {}
            Ok(_) | Err(HalError::NotFound | HalError::InvalidArg) => return Ok(None),
            Err(e) => return Err(e),
        }
        let word = |at: usize| u32::from_le_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]);
        let trial = Self { kernel: *raw.first_chunk().unwrap(), starts: word(32), len: word(36), crc32: word(40) };
        let key = installed_resident_key(store)?;
        Ok(store.stat_kv(key)?.filter(|rec| (rec.byte_len, rec.payload_crc32) == (trial.len, trial.crc32)).map(|_| trial))
    }
}

/// Stages the move of the resident an update replaces to [`PREVIOUS_RESIDENT_KEY`]: `booted`, a
/// slot's own, or else the shared one. Of two unproven residents in a row, the proven one before
/// them is the one to keep. Returns whether there is one to put back.
fn stage_keep_replaced<D: BlockDevice>(store: &mut Store<'_, D>, booted: Option<&[u8]>, on_key: impl FnMut()) -> Result<bool, HalError> {
    let unproven = ResidentTrial::load(store)?.is_some() && store.stat_kv(PREVIOUS_RESIDENT_KEY)?.is_some();
    let replaced = match booted {
        None if !unproven => shared_resident_key(store)?,
        own => own,
    };
    if let Some(replaced) = replaced { store.stage_move_kvs(&[(replaced, PREVIOUS_RESIDENT_KEY)], on_key)?; }
    Ok(unproven || replaced.is_some())
}

/// Counts a start of an unproven resident, or puts the one before it back: once it has had its
/// starts, or when another kernel runs than it came for, as after a kernel rollback. Returns
/// whether the kernel it came for may still take over.
fn settle_resident<D: BlockDevice>(
    store: &mut Store<'_, D>, running: &RunningKernel<'_>, log: &mut impl FnMut(core::fmt::Arguments<'_>),
) -> Result<bool, HalError> {
    let trial = ResidentTrial::load(store)?;
    let kept = store.stat_kv(PREVIOUS_RESIDENT_KEY)?.is_some();
    let Some(trial) = trial.filter(|_| kept) else {
        for key in [RESIDENT_TRIAL_KEY, PREVIOUS_RESIDENT_KEY] {
            if store.stat_kv(key)?.is_some() { store.stage_delete_kv(key)?; }
        }
        return store.commit().map(|()| false);
    };
    let why = match running.turn(store, &trial.kernel)? {
        Turn::Later => return Ok(true),
        Turn::Never => "the kernel it came with does not run",
        Turn::Now if trial.starts >= RESIDENT_STARTS => "it never stayed up",
        Turn::Now => return store.put_kv(RESIDENT_TRIAL_KEY, &ResidentTrial { starts: trial.starts + 1, ..trial }.encode()).map(|()| false),
    };
    // Under the name the one on trial has.
    let key = installed_resident_key(store)?;
    store.stage_move_kvs(&[(PREVIOUS_RESIDENT_KEY, key)], || {})?;
    store.stage_delete_kv(RESIDENT_TRIAL_KEY)?;
    store.commit()?;
    log(format_args!("[ota] put the previous resident back: {why}"));
    let _ = store.put_kv(OTA_RESULT_KEY, format!("the updated resident was rolled back: {why}").as_bytes());
    Ok(false)
}

pub const AB_ACTIVE_KEY: &[u8] = b"/boot/active_slot";
pub const AB_PENDING_KEY: &[u8] = b"/boot/pending_slot";
pub const AB_TRIES_KEY: &[u8] = b"/boot/pending_tries";
pub const AB_SEEN_KEY: &[u8] = b"/boot/pending_seen";
pub const AB_SLOT_A_KEY: &[u8] = b"/boot/slot_a/Image";
pub const AB_SLOT_B_KEY: &[u8] = b"/boot/slot_b/Image";

pub fn parse_slot_byte(raw: &[u8]) -> Option<u8> {
    match core::str::from_utf8(raw).ok()?.trim().as_bytes() {
        b"A" | b"a" => Some(b'A'),
        b"B" | b"b" => Some(b'B'),
        _ => None,
    }
}

pub fn other_slot(slot: u8) -> u8 {
    if slot == b'A' { b'B' } else { b'A' }
}

pub fn slot_image_key(slot: u8) -> &'static [u8] {
    if slot == b'A' { AB_SLOT_A_KEY } else { AB_SLOT_B_KEY }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialDecision {
    Attempt { remaining: u32 },
    Rollback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrialOutcome { Confirm, Rollback }

fn trial_counters<D: BlockDevice>(store: &mut Store<'_, D>, pending: u8) -> Result<(u32, Option<u32>), HalError> {
    if store.in_transaction() || !matches!(pending, b'A' | b'B') { return Err(HalError::InvalidArg); }
    let mut buf = [0; 16];
    for (key, slot) in [(AB_PENDING_KEY, pending), (AB_ACTIVE_KEY, other_slot(pending))] {
        let n = store.get_kv(key, &mut buf)?;
        if parse_slot_byte(&buf[..n]) != Some(slot) { return Err(HalError::Corrupt); }
    }
    let mut count = |key: &[u8]| {
        let n = store.get_kv(key, &mut buf)?;
        core::str::from_utf8(&buf[..n]).ok().and_then(|s| s.trim().parse::<u32>().ok()).ok_or(HalError::Corrupt)
    };
    let tries = count(AB_TRIES_KEY)?;
    let seen = match count(AB_SEEN_KEY) {
        Ok(n) if n >= tries => Some(n),
        Ok(_) => return Err(HalError::Corrupt),
        Err(HalError::NotFound) => None,
        Err(e) => return Err(e),
    };
    Ok((tries, seen))
}

fn stage_count<D: BlockDevice>(store: &mut Store<'_, D>, key: &[u8], mut n: u32) -> Result<(), HalError> {
    let mut buf = [0; 10];
    let mut start = buf.len();
    loop {
        start -= 1;
        buf[start] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 { return store.stage_put_kv(key, &buf[start..]); }
    }
}

/// Call once per kernel entry. Initialize both counters to the trial budget
/// when staging the pending slot. A loader spends a try before handoff, even
/// if handoff then fails. Only the matching kernel updates `pending_seen`.
/// A lower `pending_tries` therefore records a debit by a loader, including a
/// legacy loader that knows only that key. A direct boot must pay its own try.
pub fn begin_trial<D: BlockDevice>(
    store: &mut Store<'_, D>, pending: u8, running: bool,
) -> Result<TrialDecision, HalError> {
    let (tries, seen) = trial_counters(store, pending)?;
    let remaining = if running && seen.is_some_and(|n| tries < n) {
        tries
    } else {
        let Some(next) = tries.checked_sub(1) else { return Ok(TrialDecision::Rollback) };
        stage_count(store, AB_TRIES_KEY, next)?;
        next
    };
    if running {
        stage_count(store, AB_SEEN_KEY, remaining)?;
    } else if seen.is_none() {
        // Establish a marker before handing off an older, unmarked trial.
        stage_count(store, AB_SEEN_KEY, tries)?;
    }
    store.commit()?;
    Ok(TrialDecision::Attempt { remaining })
}

/// Atomically promote the verified running slot or retain the prior active
/// slot. A slot's resident and its record lie under the slot's own keys, so
/// this one commit moves kernel and resident together, both ways. Recheck the
/// pending slot under the same exclusive borrow as commit.
pub fn finish_trial<D: BlockDevice>(
    store: &mut Store<'_, D>, pending: u8, outcome: TrialOutcome,
) -> Result<(), HalError> {
    finish_trial_with(store, pending, outcome, |_| Ok(()))
}

/// [`finish_trial`], with what `also` stages in the same commit.
pub fn finish_trial_with<D: BlockDevice>(
    store: &mut Store<'_, D>, pending: u8, outcome: TrialOutcome, also: impl FnOnce(&mut Store<'_, D>) -> Result<(), HalError>,
) -> Result<(), HalError> {
    let (tries, seen) = trial_counters(store, pending)?;
    if outcome == TrialOutcome::Confirm {
        if seen != Some(tries) { return Err(HalError::Corrupt); }
        store.stage_put_kv(AB_ACTIVE_KEY, &[pending])?;
    }
    store.stage_delete_kv(AB_PENDING_KEY)?;
    store.stage_delete_kv(AB_TRIES_KEY)?;
    if seen.is_some() { store.stage_delete_kv(AB_SEEN_KEY)?; }
    if let Err(e) = also(store) {
        store.abort();
        return Err(e);
    }
    store.commit()
}

fn has_build_disks<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<bool, HalError> {
    for id in vm::DISKS {
        if store.find_extent(id)?.is_some() { return Ok(true); }
    }
    Ok(false)
}

/// A key `refresh_system` takes from the release whenever the release has it: the resident
/// JIT and everything under the system trees except the Git delta manifest. Never a
/// preserved key ([`is_preserved_device_or_user_key`]).
pub fn is_system_key(key: &[u8]) -> bool {
    (SHARED_RESIDENT_KEYS.contains(&key) || (key != MANIFEST && SYSTEM_TREES.iter().any(|tree| key.starts_with(tree))))
        && !is_preserved_device_or_user_key(key)
}

/// A key `refresh_system` stages only when the caller names it: a kernel slot image, its
/// resident, the resident's record or a pending-trial counter. Never the active slot.
fn is_trial_key(key: &[u8]) -> bool {
    is_slot_resident(key) || [AB_RESIDENT_RECORD_A_KEY, AB_RESIDENT_RECORD_B_KEY, AB_SLOT_A_KEY, AB_SLOT_B_KEY, AB_PENDING_KEY, AB_TRIES_KEY, AB_SEEN_KEY].contains(&key)
}

fn is_slot_resident(key: &[u8]) -> bool {
    [AB_RESIDENT_A_KEY, AB_RESIDENT_B_KEY].contains(&key)
}

/// Replace the system with a release in one generation: the resident JIT, every release key
/// under `/git/`, `/apps/`, `/std/` and `/vm/`, the base source pack, any commercial or
/// standard-library pack the release carries, and the listed `trial` keys (kernel slot
/// images with their residents, and pending-trial counters). A trial that brings its slot's
/// own resident leaves the shared one alone: the active slot may still boot from it, and a
/// rollback must find it unchanged. A kernel on trial without one takes the release's shared
/// resident, and the one this replaces is kept until the new one has proven itself on that
/// kernel, as [`commit_staged_with`] does. Nothing else changes: not `/etc/`, `/firmware/`,
/// `/home/` or any other device or user state, not the active slot, and no target key or
/// pack that the release lacks. The release must carry the `/git/HEAD` of its base pack.
/// The caller verifies the release image digest before mounting it on a separate device.
/// Both stores must be idle. Local edits or Git delta packs need a merge first
/// (`AlreadyMapped`); [`refresh_system_with`] can keep or discard the edits instead.
///
/// Before publication, any error leaves the old generation intact. As with
/// [`Store::commit`], a failed superblock write or final flush requires remount
/// to tell which complete generation reached the device.
pub fn refresh_system<D: BlockDevice, S: BlockDevice>(
    target: &mut Store<'_, D>, release: &mut Store<'_, S>, trial: &[&[u8]],
) -> Result<(), HalError> {
    refresh_system_with(target, release, trial, OverlayEdits::Refuse)
}

/// [`refresh_system`], with the target's source edits under `/overlay/` kept over the new base
/// or deleted in the same generation as `edits` says. A Git delta manifest with entries still
/// needs a merge first, and the release itself never carries edits.
pub fn refresh_system_with<D: BlockDevice, S: BlockDevice>(
    target: &mut Store<'_, D>, release: &mut Store<'_, S>, trial: &[&[u8]], edits: OverlayEdits,
) -> Result<(), HalError> {
    if target.in_transaction() || release.in_transaction() {
        return Err(HalError::InvalidArg);
    }
    for (i, &key) in trial.iter().enumerate() {
        if !is_trial_key(key) || trial[..i].contains(&key) { return Err(HalError::InvalidArg); }
    }
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(2 * CHUNK).map_err(|_| HalError::OutOfMemory)?;
    buffer.resize(2 * CHUNK, 0);
    let (data, check) = buffer.split_at_mut(CHUNK);
    let discard = overlay_edits(target, edits, &mut data[..B])?;
    checked_pack(target, BASE, EXTENT_KIND_GIT_PACK, &mut data[..B])?.ok_or(HalError::NotFound)?;
    let mut packs = alloc::vec![base_pack(release, &mut data[..B])?];
    for (id, kind) in OPTIONAL_PACKS {
        if let Some(pack) = checked_pack(release, id, kind, &mut data[..B])? { packs.push(pack); }
    }
    // Store keeps every block of a committed pack pinned until commit. Reserve the
    // largest contiguous runs before staging smaller files.
    packs.sort_by(|a, b| b.byte_len.cmp(&a.byte_len));
    let mut keys: Vec<KvRecord> = Vec::new();
    let keep_guest = has_build_disks(target)?;
    let paired = trial.iter().any(|key| is_slot_resident(key));
    let resident = if paired { None } else { shared_resident_key(release)? };
    let resident_target = installed_resident_key(target)?;
    let target_of = |key: &'_ [u8]| -> Option<&'static [u8]> { SHARED_RESIDENT_KEYS.contains(&key).then_some(resident_target) };
    release.for_each_kv(b"", |rec| {
        let boot_file = keep_guest && vm::BOOT_FILES.iter().any(|name| rec.key().get(1..) == Some(name.as_bytes()));
        if !boot_file && is_system_key(rec.key()) && (!SHARED_RESIDENT_KEYS.contains(&rec.key()) || resident == Some(rec.key())) { keys.push(*rec); }
    })?;
    if !keys.iter().any(|rec| rec.key() == HEAD_KEY) { return Err(HalError::NotFound); }
    for &key in trial {
        keys.push(release.stat_kv(key)?.ok_or(HalError::NotFound)?);
    }
    for rec in &keys {
        let key = rec.key();
        release.open_kv_read(key)?;
        // Check the old run's bounds before staging a replacement. A release
        // can also introduce a new system key.
        match target.open_kv_read(target_of(key).unwrap_or(key)) {
            Ok(_) | Err(HalError::NotFound) => {}
            Err(e) => return Err(e),
        }
    }
    let slot_image = trial.iter().find(|&&key| [AB_SLOT_A_KEY, AB_SLOT_B_KEY].contains(&key));
    let trial_kernel = match slot_image.filter(|_| resident.is_some()) {
        Some(key) => {
            let image = release.snapshot_kv(key)?;
            let mut sha = Sha256::new();
            let mut off = 0;
            while off < u64::from(image.byte_len) {
                let n = release.read_snapshot(&image, off, data)?;
                if n == 0 { return Err(HalError::Io); }
                sha.update(&data[..n]);
                off += n as u64;
            }
            Some(sha.finalize())
        }
        None => None,
    };
    let staged = (|| {
        let mut copies = Vec::new();
        copies.try_reserve_exact(packs.len()).map_err(|_| HalError::OutOfMemory)?;
        for pack in &packs {
            if target.find_extent(pack.id)?.is_some() { target.stage_free_extent(pack.id)?; }
            copies.push(target.stage_alloc_extent(pack.id, pack.byte_len, false, pack.kind)?);
        }
        let kept = trial_kernel.is_some() && stage_keep_replaced(target, None, || {})?;
        for rec in &keys {
            let key = rec.key();
            let source = release.snapshot_kv(key)?;
            let key = target_of(key).unwrap_or(key);
            target.stage_put_kv_stream(key, source.byte_len as usize, data, |off, out| {
                if release.read_snapshot(&source, off as u64, out)? != out.len() {
                    return Err(HalError::Io);
                }
                Ok(())
            })?;
            // The streaming writer calculated the CRC of all chunks together.
            let written = target.snapshot_kv(key)?;
            if written.byte_len != source.byte_len || written.payload_crc32 != source.payload_crc32 {
                return Err(HalError::Corrupt);
            }
            let mut cursor = target.open_kv_read(key)?;
            loop {
                match target.read_kv_chunk(&mut cursor, check)? {
                    KvChunk::Data { .. } => {}
                    KvChunk::Done => break,
                    KvChunk::Changed => return Err(HalError::Corrupt),
                }
            }
        }
        if let Some(kernel) = trial_kernel.filter(|_| kept) {
            let new = target.snapshot_kv(resident_target)?;
            // Its first start is yet to come, and so is the first stage's turn before it.
            let trial = ResidentTrial { kernel, starts: 0, len: new.byte_len, crc32: new.payload_crc32 };
            target.stage_put_kv(RESIDENT_TRIAL_KEY, &trial.encode())?;
            if target.stat_kv(PASSED_OVER_KEY)?.is_some() { target.stage_delete_kv(PASSED_OVER_KEY)?; }
        }
        for (pack, next) in packs.iter().zip(&copies) {
            let mut block = 0;
            while block < next.block_count {
                let count = (next.block_count - block).min((CHUNK / B) as u64);
                let n = count as usize * B;
                release.read_extent(pack, block, &mut data[..n])?;
                let used = (pack.byte_len - block * B as u64).min(n as u64) as usize;
                data[used..n].fill(0);
                target.write_extent(next, block, &data[..n])?;
                target.read_extent(next, block, &mut check[..n])?;
                if check[..n] != data[..n] { return Err(HalError::Corrupt); }
                block += count;
            }
        }
        for rec in &discard { target.stage_delete_kv(rec.key())?; }
        Ok(())
    })();
    if let Err(e) = staged {
        target.abort();
        return Err(e);
    }
    target.commit()
}

/// The base pack of a store that holds no source edits or Git delta packs.
fn base_pack<D: BlockDevice>(store: &mut Store<'_, D>, block: &mut [u8]) -> Result<ExtentEntry, HalError> {
    overlay_edits(store, OverlayEdits::Refuse, block)?;
    checked_pack(store, BASE, EXTENT_KIND_GIT_PACK, block)?.ok_or(HalError::NotFound)
}

/// Whether a new base pack may replace the store's under `edits`, and the source edits it
/// then deletes (only for `Discard`). `AlreadyMapped` for edits under `Refuse`, and under any
/// policy for a Git delta manifest with entries.
fn overlay_edits<D: BlockDevice>(
    store: &mut Store<'_, D>, edits: OverlayEdits, block: &mut [u8],
) -> Result<Vec<KvRecord>, HalError> {
    let mut found = false;
    let mut discard = Vec::new();
    store.for_each_kv(b"/overlay/", |rec| {
        found = true;
        if edits == OverlayEdits::Discard { discard.push(*rec); }
    })?;
    if found && edits == OverlayEdits::Refuse { return Err(HalError::AlreadyMapped); }
    if let Some(record) = store.stat_kv(MANIFEST)? {
        // Only a valid zero-entry manifest can coexist with a new base.
        if record.byte_len as usize > OVERLAY_MANIFEST_HEADER_LEN {
            return Err(HalError::AlreadyMapped);
        }
        let n = store.get_kv(MANIFEST, block)?;
        decode_overlay_manifest_count(&block[..n])?;
    }
    Ok(discard)
}

/// The pack `id`, if the store has one: inside the data area, sized to its header, and a
/// whole Git pack (no thin overlay) or a standard-library bundle as `kind` says.
fn checked_pack<D: BlockDevice>(
    store: &mut Store<'_, D>, id: u64, kind: u8, block: &mut [u8],
) -> Result<Option<ExtentEntry>, HalError> {
    let Some(ext) = store.find_extent(id)? else { return Ok(None) };
    let align = match ext.align_2m {
        0 => 1,
        1 => STORE_EXTENT_2M_BLOCKS,
        _ => return Err(HalError::Corrupt),
    };
    if ext.kind != kind || ext.start_block < STORE_FIRST_DATA_BLOCK
        || ext.start_block % align != 0 || ext.byte_len == 0
        || ext.block_count != ext.byte_len.div_ceil(B as u64).next_multiple_of(align)
        || ext.start_block.checked_add(ext.block_count).is_none_or(|end| end > store.superblock().total_blocks)
    {
        return Err(HalError::Corrupt);
    }
    store.read_extent(&ext, 0, block)?;
    if !whole_pack(id, kind, block, ext.byte_len)? { return Err(HalError::Corrupt); }
    Ok(Some(ext))
}

/// Whether `block`, the first block of a pack of `len` bytes, heads a whole Git pack (no thin
/// overlay) or a standard-library bundle as `kind` says.
fn whole_pack(id: u64, kind: u8, block: &[u8], len: u64) -> Result<bool, HalError> {
    Ok(match kind {
        EXTENT_KIND_VM_DISK => vm::whole(id, block, len),
        EXTENT_KIND_GIT_PACK => {
            let header = GitPackExtentHeader::decode(block, len)?;
            header.flags & GIT_EXTENT_FLAG_THIN_OVERLAY == 0 && header.total_len()? == len
        }
        // The JIT parses the bundle's index when it loads it; it may end before the extent.
        EXTENT_KIND_STD_BUNDLE => Bundle::total_len(block)? as u64 <= len,
        _ => false,
    })
}

/// What [`commit_staged`] moved into place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Committed {
    /// Staged values moved to their system or pool keys.
    pub keys: usize,
    /// Release packs replaced.
    pub packs: usize,
}

/// The update [`OTA_APPLY_KEY`] asks [`commit_staged`] to commit, if one is pending.
pub fn pending_update<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<Option<OtaRecord>, HalError> {
    let Some(rec) = store.stat_kv(OTA_APPLY_KEY)? else { return Ok(None) };
    let len = rec.byte_len as usize;
    if len > OTA_RECORD_MAX { return Err(HalError::Corrupt); }
    let mut raw = Vec::new();
    raw.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
    raw.resize(len, 0);
    let n = store.get_kv(OTA_APPLY_KEY, &mut raw)?;
    OtaRecord::parse(&raw[..n]).map(Some)
}

/// Moves the update [`OTA_APPLY_KEY`] asks for into place in one generation: each staged value
/// becomes its [`staged_target`] key, each staged pack replaces its release pack, and the source
/// edits a `Discard` drops with a new base pack go, as do the staging area and the record.
/// `Ok(None)` without an apply record. The store must be idle and no JIT may map it: the caller
/// runs this at boot, before the JIT.
///
/// Every staged value must have its recorded length and SHA-256, a staged base pack needs a
/// staged `git/HEAD` and the store's consent to its source edits (as [`refresh_system_with`],
/// under the record's `overlay`), and the packs must fit beside the ones they replace;
/// otherwise nothing is written. A staged value keeps its blocks ([`Store::stage_move_kvs`]):
/// only packs are copied, so a whole code pool needs no room twice, and its selector never
/// lands without the files it selects. Until that generation is published the store holds the
/// record and the staged values as they were, and calling this again redoes the update. No
/// preserved key is ever a target. One bounce buffer carries every byte, never a whole payload.
pub fn commit_staged<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<Option<Committed>, HalError> {
    commit_staged_with(store, None, || {})
}

/// The slots whose own resident a new shared one takes the place of on the `running` kernel,
/// which it would otherwise never boot with.
fn slots_of<D: BlockDevice>(store: &mut Store<'_, D>, running: &RunningKernel<'_>) -> Result<Vec<SlotResident>, HalError> {
    let mut slots = Vec::new();
    for slot in 0..2 {
        let Some(pair) = SlotResident::recorded(store, slot)? else { continue };
        if running.is(store, &pair.kernel_sha256)? { slots.push(pair); }
    }
    Ok(slots)
}

/// The committed slot, by the journal or by the slot keys of a board that boots from those.
fn active_slot<D: BlockDevice>(store: &mut Store<'_, D>) -> Result<Option<u8>, HalError> {
    match SelfUpdateRecord::read_from(store) {
        Ok(r) => return Ok(Some(r.active_slot())),
        Err(HalError::NotFound | HalError::Corrupt) => {}
        Err(e) => return Err(e),
    }
    let mut slot = [0; 16];
    match store.get_kv(AB_ACTIVE_KEY, &mut slot) {
        Ok(n) => Ok(parse_slot_byte(&slot[..n]).map(|letter| letter - b'A')),
        Err(HalError::NotFound | HalError::InvalidArg | HalError::Corrupt) => Ok(None),
        Err(e) => Err(e),
    }
}

/// [`commit_staged`], keeping the resident it replaces until the new one has proven itself on
/// `kernel`, if one is given ([`apply_pending`] sees to that). A slot of that kernel with a
/// resident of its own is unpaired, so it boots the new one. Calls `keepalive` after
/// every bounce buffer it verifies or copies and every key it moves or deletes, so a kernel
/// caller can kick a hardware watchdog across a pool that takes longer to verify than its timeout.
pub fn commit_staged_with<D: BlockDevice>(
    store: &mut Store<'_, D>, kernel: Option<&RunningKernel<'_>>, mut keepalive: impl FnMut(),
) -> Result<Option<Committed>, HalError> {
    if store.in_transaction() { return Err(HalError::InvalidArg); }
    let Some(record) = pending_update(store)? else { return Ok(None) };
    let vm = record.check_vm()?;
    if !vm && record.has_vm_boot_files() && has_build_disks(store)? {
        return Err(HalError::InvalidArg);
    }
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(CHUNK).map_err(|_| HalError::OutOfMemory)?;
    buffer.resize(CHUNK, 0);
    let buf = buffer.as_mut_slice();
    let mut staged = Vec::new();
    staged.try_reserve_exact(record.items.len()).map_err(|_| HalError::OutOfMemory)?;
    for item in &record.items {
        let target = staged_target(&item.item).ok_or(HalError::InvalidArg)?;
        let source = store.snapshot_kv(&stage_key(&item.item))?;
        let empty_pack = matches!(target, StagedTarget::Pack { .. }) && item.len == 0;
        if u64::from(source.byte_len) != item.len || empty_pack { return Err(HalError::Corrupt); }
        staged.push((item, target, source));
    }
    let base = record.items.iter().any(|i| i.item == "pack/base");
    if base && !record.items.iter().any(|i| i.item == "git/HEAD") { return Err(HalError::NotFound); }
    let discard = if base { overlay_edits(store, record.overlay, &mut buf[..B])? } else { Vec::new() };
    let mut layout = record.layout()?;
    if layout.blocks(u64::from(store.kv_count()), u64::from(store.superblock().bitmap_blocks)) > store.free_blocks() {
        return Err(HalError::NoSpace);
    }
    let moved = layout.moved;
    let packs = &mut layout.packs;
    for (item, target, source) in &staged {
        let mut sha = Sha256::new();
        let mut off = 0;
        while off < item.len {
            let n = store.read_snapshot(source, off, buf)?;
            if n == 0 { return Err(HalError::Io); }
            if let (0, StagedTarget::Pack { id, kind }) = (off, target) {
                if vm::part(&item.item).is_none_or(|(_, at)| at == 0) {
                    let len = packs.iter().find(|p| p.0 == *id).ok_or(HalError::Corrupt)?.2;
                    buf[n.min(B)..B].fill(0);
                    if !whole_pack(*id, *kind, &buf[..B], len)? { return Err(HalError::Corrupt); }
                }
            }
            sha.update(&buf[..n]);
            off += n as u64;
            keepalive();
        }
        if sha.finalize() != item.sha256 { return Err(HalError::Corrupt); }
    }
    let resident_key = installed_resident_key(store)?;
    let mut moves = Vec::new();
    moves.try_reserve_exact(moved as usize).map_err(|_| HalError::OutOfMemory)?;
    for (item, ..) in staged.iter().filter(|(_, t, _)| *t == StagedTarget::Key) {
        let to = if item.item == RESIDENT_ITEM { resident_key.to_vec() } else { target_key(&item.item) };
        moves.push((stage_key(&item.item), to));
    }
    let resident = staged.iter().find(|(item, ..)| item.item == RESIDENT_ITEM).map(|&(.., source)| source);
    let paired = match (kernel, &resident) {
        (Some(kernel), Some(_)) => slots_of(store, kernel)?,
        _ => Vec::new(),
    };
    // The one this kernel has been booting with, not the shared one, is then what a rollback needs.
    let active = if paired.is_empty() { None } else { active_slot(store)? };
    let booted = paired.iter().find(|pair| Some(pair.slot) == active).and_then(|pair| pair.find_image(store).ok());
    let mut done = Committed::default();
    // Store keeps every block of a committed pack pinned until commit. Reserve the
    // largest contiguous runs first.
    packs.sort_by(|a, b| b.2.cmp(&a.2));
    let published = (|| {
        for &(id, kind, len) in packs.iter() {
            if store.find_extent(id)?.is_some() { store.stage_free_extent(id)?; }
            let next = store.stage_alloc_extent(id, len, false, kind)?;
            for (item, _, source) in staged.iter().filter(|(_, t, _)| *t == (StagedTarget::Pack { id, kind })) {
                let start = vm::part(&item.item).map_or(0, |(_, at)| at / B as u64);
                let blocks = item.len.div_ceil(B as u64);
                let mut block = 0;
                while block < blocks {
                    let count = (blocks - block).min((CHUNK / B) as u64);
                    let n = count as usize * B;
                    let used = store.read_snapshot(source, block * B as u64, &mut buf[..n])?;
                    buf[used..n].fill(0);
                    store.write_extent(&next, start + block, &buf[..n])?;
                    block += count;
                    keepalive();
                }
                let mut sha = Sha256::new();
                let mut block = 0;
                while block < blocks {
                    let count = (blocks - block).min((CHUNK / B) as u64);
                    let n = count as usize * B;
                    store.read_extent(&next, start + block, &mut buf[..n])?;
                    let used = (item.len - block * B as u64).min(n as u64) as usize;
                    sha.update(&buf[..used]);
                    block += count;
                    keepalive();
                }
                if sha.finalize() != item.sha256 { return Err(HalError::Corrupt); }
            }
            done.packs += 1;
        }
        if vm && !record.items.iter().any(|i| i.item == "vm/initrd") && store.stat_kv(b"/vm/initrd")?.is_some() {
            store.stage_delete_kv(b"/vm/initrd")?;
        }
        // A sender cannot know what this store has installed: its selector is rewritten to follow
        // from the store's own.
        let release = moves.iter().find(|(_, to)| to == RELEASE_SELECTOR_KEY.as_bytes()).map(|(from, _)| {
            let mut staged = [0; SELECTOR_LEN];
            if store.stat_kv(from)?.is_none_or(|rec| rec.byte_len as usize != staged.len()) { return Err(HalError::Corrupt); }
            store.get_kv(from, &mut staged)?;
            Ok((installed(store).ok().flatten(), staged))
        }).transpose()?;
        if let (Some(kernel), Some(new)) = (kernel, resident) {
            stage_keep_replaced(store, booted, &mut keepalive)?;
            for pair in &paired { SlotResident::stage_unpair(store, pair.slot)?; }
            let trial = ResidentTrial { kernel: kernel.sha256, starts: 1, len: new.byte_len, crc32: new.payload_crc32 };
            store.stage_put_kv(RESIDENT_TRIAL_KEY, &trial.encode())?;
        }
        let pairs: Vec<(&[u8], &[u8])> = moves.iter().map(|(from, to)| (from.as_slice(), to.as_slice())).collect();
        store.stage_move_kvs(&pairs, &mut keepalive)?;
        done.keys = pairs.len();
        let new_archive = release.is_some();
        if let Some((held, staged)) = release { stage_selected(store, held, &staged)?; }
        // The slabs of an archive that is gone, and those these took the place of.
        if new_archive || moves.iter().any(|(_, to)| to.starts_with(SLABS_DIR.as_bytes())) {
            for key in stale_slabs(store, &mut keepalive)? { store.stage_delete_kv(&key)?; }
        }
        // What is left of the staging area: the staged packs, the records and any value no
        // record names.
        let mut leftovers: Vec<KvRecord> = Vec::new();
        store.for_each_kv(OTA_ROOT, |rec| leftovers.push(*rec))?;
        for rec in discard.iter().chain(&leftovers) {
            store.stage_delete_kv(rec.key())?;
            keepalive();
        }
        Ok(())
    })();
    if let Err(e) = published {
        store.abort();
        return Err(e);
    }
    store.commit()?;
    Ok(Some(done))
}

/// What a kernel does with updates as it mounts the store, before anyone else uses it. Settles the
/// trial of an updated resident, then commits the update [`OTA_APPLY_KEY`] asks for
/// ([`commit_staged_with`]). Tells `log` what it is about to do and how that went, so the console
/// shows what a long commit is busy with. Verifying a whole code pool can outlast a hardware
/// watchdog, so `kick` runs as it starts and then at most once a second of `now_ns` until it ends.
///
/// An update for another kernel than `running` is dropped: its own kernel was rolled back, or
/// never started. On a board that [hands over](RunningKernel::hands_over), one such mount leaves
/// it for the next kernel. A damaged update is dropped as well, and one there is no room for. One
/// that may not replace local edits stays staged, but is not tried again until it is asked for.
/// [`OTA_RESULT_KEY`] says why. Only a device error leaves the request for the next boot.
pub fn apply_pending<D: BlockDevice>(
    store: &mut Store<'_, D>, running: &RunningKernel<'_>, now_ns: impl Fn() -> u64, mut kick: impl FnMut(), mut log: impl FnMut(core::fmt::Arguments<'_>),
) {
    let mut later = settle_resident(store, running, &mut log).unwrap_or_else(|e| {
        log(format_args!("[ota] cannot settle the resident's trial ({e:?})"));
        false
    });
    let mut held = [0; 32];
    if store.get_kv(RUNNING_KERNEL_KEY, &mut held) != Ok(32) || held != running.sha256 {
        if let Err(e) = store.put_kv(RUNNING_KERNEL_KEY, &running.sha256) { log(format_args!("[ota] cannot record the running kernel ({e:?})")); }
    }
    let update = pending_update(store).and_then(|update| {
        let turn = match &update {
            Some(OtaRecord { kernel: Some(kernel), .. }) => running.turn(store, kernel)?,
            _ => Turn::Now,
        };
        Ok(update.map(|update| (update, turn)))
    });
    later |= matches!(update, Ok(Some((_, Turn::Later))));
    let noted = match store.stat_kv(PASSED_OVER_KEY) {
        Ok(None) if later => store.put_kv(PASSED_OVER_KEY, b"1"),
        Ok(Some(_)) if !later => store.delete_kv(PASSED_OVER_KEY),
        other => other.map(|_| ()),
    };
    if let Err(e) = noted { log(format_args!("[ota] cannot record whose turn it is ({e:?})")); }
    let result = match update {
        Ok(None) | Ok(Some((_, Turn::Later))) => return,
        Ok(Some((update, turn))) => match turn {
            Turn::Now => {
                log(format_args!("[ota] applying {} staged item(s)", update.items.len()));
                kick();
                let mut kicked = now_ns();
                let keepalive = || {
                    let now = now_ns();
                    if now.wrapping_sub(kicked) >= 1_000_000_000 {
                        kicked = now;
                        kick();
                    }
                };
                commit_staged_with(store, Some(running), keepalive)
            }
            _ => {
                log(format_args!("[ota] dropping an update for another kernel than the one running"));
                return withdraw(store, true, "the update was for a kernel that does not run: it was dropped");
            }
        },
        Err(e) => Err(e),
    };
    match result {
        Ok(done) => {
            if let Some(done) = done { log(format_args!("[ota] committed {} keys and {} packs", done.keys, done.packs)); }
            if matches!(store.stat_kv(OTA_RESULT_KEY), Ok(Some(_))) { let _ = store.delete_kv(OTA_RESULT_KEY); }
        }
        Err(e @ (HalError::Io | HalError::OutOfMemory)) => log(format_args!("[ota] staged update failed ({e:?}), continuing boot")),
        Err(HalError::NoSpace) => {
            log(format_args!("[ota] dropping an update without room to apply it ({} blocks free), continuing boot", store.free_blocks()));
            withdraw(store, true, "no room to apply the update: it was dropped, free space before staging it again");
        }
        Err(HalError::AlreadyMapped) => {
            log(format_args!("[ota] the staged update would replace local source edits, continuing boot"));
            withdraw(store, false, "the staged update would replace local source edits: apply it again to keep or discard them");
        }
        Err(e) => {
            log(format_args!("[ota] dropping a damaged update ({e:?}), continuing boot"));
            withdraw(store, true, "the staged update was damaged: it was dropped");
        }
    }
}

/// Ends the request for the staged update, whose items only go with `discard`.
fn withdraw<D: BlockDevice>(store: &mut Store<'_, D>, discard: bool, why: &str) {
    // On a full store only the deletion makes room for the reason.
    if discard { let _ = store.delete_prefix(OTA_ROOT); } else { let _ = store.delete_kv(OTA_APPLY_KEY); }
    let _ = store.put_kv(OTA_RESULT_KEY, why.as_bytes());
}

/// What a full store replacement carried over from the store it replaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Preserved {
    /// The Bluetooth bonds `stage_bonds` kept.
    pub bonds: usize,
    /// The other device and user keys copied.
    pub keys: usize,
}

/// Carries this machine's own state from `current` into `image`, a full replacement of its
/// store, in one generation of `image`: first its Bluetooth bonds through `stage_bonds`,
/// which knows the pairing codec (`wireless::bt::pairing::stage_bonds`), then every other
/// [`is_preserved_device_or_user_key`]. A key the image supplies wins. Each copy is checked
/// against its source CRC.
///
/// Any error leaves the committed generation of `image` as it was, and the caller must not
/// write `image` over a store whose state it could not carry.
pub fn preserve_device_state<'i, D: BlockDevice>(
    current: &mut Store<'_, D>, image: &'i mut [u8],
    stage_bonds: impl FnOnce(&mut Store<'_, D>, &mut Store<'_, &'i mut [u8]>) -> Result<usize, HalError>,
) -> Result<Preserved, HalError> {
    if current.in_transaction() { return Err(HalError::InvalidArg); }
    let mut ws = workspace(image.block_count())?;
    let mut incoming = Store::mount(image, &mut ws)?;
    let staged = (|| {
        let bonds = stage_bonds(current, &mut incoming)?;
        let keys = stage_device_keys(current, &mut incoming)?;
        Ok(Preserved { bonds, keys })
    })();
    let kept = match staged {
        Ok(kept) => kept,
        Err(e) => {
            incoming.abort();
            return Err(e);
        }
    };
    if incoming.in_transaction() { incoming.commit()?; }
    incoming.flush()?;
    Ok(kept)
}

/// In a replacement image: replace a store that is there but cannot be read, and lose what this
/// machine kept in it. Only its operator can say so.
pub const REPLACE_DAMAGED_KEY: &[u8] = b"/boot/replace_damaged_store";

/// Makes `image` ready to be written over the store on `dev`: carries over what
/// [`preserve_device_state`] does, from a store too damaged to mount through
/// [`Store::mount_salvage`]. `None` when `dev` holds no store. A store that is there but cannot
/// be read is an error, unless the image holds [`REPLACE_DAMAGED_KEY`]: it is never taken for an
/// empty disk.
pub fn prepare_replacement<'d, 'i, D: BlockDevice>(
    dev: &'d mut D, image: &'i mut [u8],
    stage_bonds: impl FnOnce(&mut Store<'_, &'d mut D>, &mut Store<'_, &'i mut [u8]>) -> Result<usize, HalError>,
) -> Result<Option<Preserved>, HalError> {
    let forced = {
        let mut ws = workspace(image.block_count())?;
        Store::mount(&mut *image, &mut ws)?.stat_kv(REPLACE_DAMAGED_KEY)?.is_some()
    };
    let lost = |e| if forced { Ok(None) } else { Err(e) };
    let mut block = workspace(0)?;
    let sb = match StoreSuperblock::read(dev, &mut block) {
        Ok(sb) => sb,
        Err(HalError::NotFound) => {
            // Neither copy is valid. One that still says what it was is a damaged store.
            for slot in 0..2 {
                dev.read_blocks(slot, &mut block)?;
                if block.starts_with(&STORE_MAGIC) { return lost(HalError::Corrupt); }
            }
            return Ok(None);
        }
        Err(e) => return lost(e),
    };
    let mut ws = workspace(sb.total_blocks)?;
    let whole = Store::mount(&mut *dev, &mut ws).is_ok();
    let current = if whole { Store::mount(dev, &mut ws) } else { Store::mount_salvage(dev, &mut ws) };
    match current.and_then(|mut current| preserve_device_state(&mut current, image, stage_bonds)) {
        Ok(kept) => Ok(Some(kept)),
        // A store whose state does not fit the image, or not into memory, is not a damaged one.
        Err(e @ (HalError::NoSpace | HalError::OutOfMemory)) => Err(e),
        Err(e) => lost(e),
    }
}

fn workspace(blocks: u64) -> Result<Vec<u8>, HalError> {
    let len = workspace_len(blocks);
    let mut ws = Vec::new();
    ws.try_reserve_exact(len).map_err(|_| HalError::OutOfMemory)?;
    ws.resize(len, 0);
    Ok(ws)
}

/// Stages into `incoming` every preserved key of `current` that `incoming` lacks, but the bonds.
fn stage_device_keys<D: BlockDevice, S: BlockDevice>(
    current: &mut Store<'_, D>, incoming: &mut Store<'_, S>,
) -> Result<usize, HalError> {
    let mut keys: Vec<KvRecord> = Vec::new();
    current.for_each_kv(b"", |rec| {
        if is_preserved_device_or_user_key(rec.key()) && !BOND_KEYS.contains(&rec.key()) { keys.push(*rec) }
    })?;
    let mut bounce = Vec::new();
    let mut carried = 0;
    for rec in &keys {
        let key = rec.key();
        if incoming.stat_kv(key)?.is_some() { continue; }
        if bounce.is_empty() {
            bounce.try_reserve_exact(CHUNK).map_err(|_| HalError::OutOfMemory)?;
            bounce.resize(CHUNK, 0);
        }
        let source = current.snapshot_kv(key)?;
        incoming.stage_put_kv_stream(key, source.byte_len as usize, &mut bounce, |off, out| {
            if current.read_snapshot(&source, off as u64, out)? != out.len() {
                return Err(HalError::Io);
            }
            Ok(())
        })?;
        let written = incoming.snapshot_kv(key)?;
        if written.byte_len != source.byte_len || written.payload_crc32 != source.payload_crc32 {
            return Err(HalError::Corrupt);
        }
        carried += 1;
    }
    Ok(carried)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit_manifest::POOL_SELECTOR_KEY;
    use crate::self_update::{LEGACY_RESIDENT_KEY as JIT_KEY, PC_RESIDENT_KEYS, RESIDENT_KEY, CompatTuple, KernelInterfaces, RecordSeal, ResidentSource, AB_RELAX_KEYS};
    use crate::store::{
        bundle_encode, encode_overlay_manifest, git_delta_extent_id, overlay_manifest_len, KvSnapshot, OverlayPackEntry,
        GIT_IDX_MIN_LEN,
    };
    use alloc::vec;

    const WS: usize = workspace_len(128);
    const KEYS: &[&[u8]] = &[b"/git/HEAD", b"/sys/makepad-jit.elf"];

    fn image(blocks: usize, version: u8, size: usize) -> Vec<u8> {
        let mut bytes = vec![0; blocks * B];
        let mut ws = [0; WS];
        let mut store = Store::format(&mut bytes[..], &mut ws).unwrap();
        let header = GitPackExtentHeader::new([version; 20], [3; 20], 0, size as u64, GIT_IDX_MIN_LEN, "refs/heads/work").unwrap();
        let len = header.total_len().unwrap();
        let pack = store.stage_alloc_extent(BASE, len, false, EXTENT_KIND_GIT_PACK).unwrap();
        let mut raw = vec![version; pack.block_count as usize * B];
        header.encode(&mut raw).unwrap();
        store.write_extent(&pack, 0, &raw).unwrap();
        store.stage_put_kv(KEYS[0], &[version]).unwrap();
        store.stage_put_kv(KEYS[1], &vec![version; size]).unwrap();
        store.stage_put_kv(b"/config/input", &[version]).unwrap();
        store.commit().unwrap();
        bytes
    }

    fn assert_version(store: &mut Store<'_, impl BlockDevice>, version: u8, size: usize) {
        let mut out = vec![0; size.max(B)];
        assert_eq!(store.get_kv(KEYS[0], &mut out), Ok(1));
        assert_eq!(out[0], version);
        assert_eq!(store.get_kv(KEYS[1], &mut out), Ok(size));
        assert!(out[..size].iter().all(|&b| b == version));
        // Source edits may sit over the base: read the pack whatever they are.
        let pack = checked_pack(store, BASE, EXTENT_KIND_GIT_PACK, &mut out[..B]).unwrap().unwrap();
        let header = GitPackExtentHeader::decode(&out, pack.byte_len).unwrap();
        assert_eq!(header.head_commit_oid, [version; 20]);
        out.resize(pack.block_count as usize * B, 0);
        store.read_extent(&pack, 0, &mut out).unwrap();
        assert!(out[header.pack_offset as usize..pack.byte_len as usize].iter().all(|&b| b == version));
        assert_eq!(store.get_kv(b"/config/input", &mut out), Ok(1));
        assert_eq!(out[0], 1);
    }

    #[test]
    fn one_generation_preserves_other_keys_extents_and_boot_slots() {
        let size = CHUNK + 71;
        let mut disk = image(128, 1, 64);
        disk[2 * B..4 * B].fill(0xc7);
        let mut source = image(128, 2, size);
        let (mut a, mut b) = ([0; WS], [0; WS]);
        let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
        let mut release = Store::mount(&mut source[..], &mut b).unwrap();
        let extra = target.alloc_extent(STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, B as u64, false, EXTENT_KIND_GIT_PACK).unwrap();
        target.write_extent(&extra, 0, &[5; B]).unwrap();
        let mut empty = [0; OVERLAY_MANIFEST_HEADER_LEN];
        encode_overlay_manifest(&[], &mut empty).unwrap();
        target.put_kv(MANIFEST, &empty).unwrap();
        target.enable_index();
        let old = target.find_extent(BASE).unwrap().unwrap();
        let before = target.superblock().generation;
        refresh_system(&mut target, &mut release, &[]).unwrap();
        assert_eq!(target.superblock().generation, before + 1);
        assert_version(&mut target, 2, size);
        drop(target);
        assert!(disk[2 * B..4 * B].iter().all(|&v| v == 0xc7));
        let mut mounted = Store::mount(&mut disk[..], &mut a).unwrap();
        assert_version(&mut mounted, 2, size);
        assert_eq!(mounted.find_extent(extra.id), Ok(Some(extra)));
        let mut block = [0; B];
        mounted.read_extent(&extra, 0, &mut block).unwrap();
        assert_eq!(block, [5; B]);
        mounted.read_extent(&old, 0, &mut block).unwrap();
        assert_eq!(GitPackExtentHeader::decode(&block, old.byte_len).unwrap().head_commit_oid, [1; 20]);
    }

    #[test]
    fn a_trial_with_its_own_resident_leaves_the_shared_one_for_the_rollback() {
        const TRIAL: &[&[u8]] = &[AB_SLOT_B_KEY, AB_RESIDENT_B_KEY, AB_RESIDENT_RECORD_B_KEY];
        let mut source = image(32, 2, 64);
        let (mut a, mut b) = ([0; WS], [0; WS]);
        let mut release = Store::mount(&mut source[..], &mut b).unwrap();
        for &key in TRIAL { release.put_kv(key, &[2; 8]).unwrap(); }
        for (trial, shared) in [(TRIAL, 1), (&TRIAL[..1], 2)] {
            let mut disk = image(32, 1, 64);
            let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
            refresh_system(&mut target, &mut release, trial).unwrap();
            let mut out = [0; 64];
            assert_eq!((target.get_kv(JIT_KEY, &mut out), out), (Ok(64), [shared; 64]));
            assert_eq!(target.stat_kv(slot_resident_key(b'B')).unwrap().is_some(), shared == 1);
            assert_eq!(target.stat_kv(slot_resident_key(b'A')), Ok(None));
        }
    }

    #[test]
    fn missing_key_no_space_and_bad_stream_crc_leave_the_old_system() {
        let mut source = image(128, 2, CHUNK + 9);
        let mut b = [0; WS];
        let mut release = Store::mount(&mut source[..], &mut b).unwrap();
        for blocks in [16, 128] {
            let mut disk = image(blocks, 1, 64);
            let mut a = [0; WS];
            let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
            let before = *target.superblock();
            let free = target.free_blocks();
            assert_eq!(refresh_system(&mut target, &mut release, &[AB_PENDING_KEY]), Err(HalError::NotFound));
            let expected = if blocks == 16 {
                HalError::NoSpace
            } else {
                let rec = release.snapshot_kv(KEYS[1]).unwrap();
                release.device()[rec.start_block as usize * B + CHUNK] ^= 1;
                HalError::Corrupt
            };
            assert_eq!(refresh_system(&mut target, &mut release, &[]), Err(expected));
            assert!(!target.in_transaction());
            assert_eq!((*target.superblock(), target.free_blocks()), (before, free));
            assert_version(&mut target, 1, 64);
            drop(target);
            assert_version(&mut Store::mount(&mut disk[..], &mut a).unwrap(), 1, 64);
        }
    }

    struct Disk<'a> {
        bytes: &'a mut [u8],
        left: usize,
    }
    impl Disk<'_> {
        fn step(&mut self) -> Result<(), HalError> {
            self.left = self.left.checked_sub(1).ok_or(HalError::Io)?;
            Ok(())
        }
    }
    impl BlockDevice for Disk<'_> {
        fn block_count(&self) -> u64 { self.bytes.block_count() }
        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            self.bytes.read_blocks(start, buf)
        }
        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
            self.step()?;
            self.bytes.write_blocks(start, buf)
        }
        fn flush(&mut self) -> Result<(), HalError> { self.step() }
    }

    fn interrupt_each_write(
        old: &[u8],
        mut update: impl FnMut(&mut Store<'_, Disk<'_>>) -> Result<(), HalError>,
        inspect: impl Fn(&mut Store<'_, &mut [u8]>, bool),
    ) {
        let mut a = [0; WS];
        for left in 0.. {
            let mut disk = old.to_vec();
            let mut target = Store::mount(Disk { bytes: &mut disk, left }, &mut a).unwrap();
            let generation = target.superblock().generation;
            let result = update(&mut target);
            if result.is_err() { assert_eq!(target.device().left, 0); }
            assert!(!target.in_transaction());
            drop(target);
            let mut mounted = Store::mount(&mut disk[..], &mut a).unwrap();
            if mounted.superblock().generation == generation {
                assert_eq!(result, Err(HalError::Io));
                inspect(&mut mounted, false);
            } else {
                // A failed final flush can still leave the new superblock durable.
                assert_eq!(mounted.superblock().generation, generation + 1);
                inspect(&mut mounted, true);
                if result.is_ok() { break; }
                assert_eq!(result, Err(HalError::Io));
            }
        }
    }

    #[test]
    fn interrupted_writes_and_flushes_never_publish_a_mixed_release() {
        let old = image(32, 1, 64);
        let mut source = image(32, 2, 128);
        let mut ws = [0; WS];
        let mut release = Store::mount(&mut source[..], &mut ws).unwrap();
        interrupt_each_write(&old, |s| refresh_system(s, &mut release, &[]), |s, published| {
            if published { assert_version(s, 2, 128); } else { assert_version(s, 1, 64); }
        });
    }

    fn trial() -> Vec<u8> {
        let mut bytes = vec![0; 32 * B];
        let mut ws = [0; WS];
        let mut s = Store::format(&mut bytes[..], &mut ws).unwrap();
        s.stage_put_kv(AB_ACTIVE_KEY, b"A\n").unwrap();
        s.stage_put_kv(AB_PENDING_KEY, b"B").unwrap();
        s.stage_put_kv(AB_TRIES_KEY, b"3").unwrap();
        s.stage_put_kv(AB_SEEN_KEY, b"3").unwrap();
        s.commit().unwrap();
        bytes
    }

    #[test]
    fn direct_boot_confirmation_and_rollback_are_atomic() {
        interrupt_each_write(&trial(), |s| begin_trial(s, b'B', true).map(|_| ()), |s, published| {
            let n = if published { 2 } else { 3 };
            assert_eq!(trial_counters(s, b'B'), Ok((n, Some(n))));
        });
        for outcome in [TrialOutcome::Confirm, TrialOutcome::Rollback] {
            let mut disk = trial();
            let mut ws = [0; WS];
            let mut s = Store::mount(&mut disk[..], &mut ws).unwrap();
            let n = if outcome == TrialOutcome::Confirm { 2 } else { 0 };
            for remaining in (n..3).rev() {
                assert_eq!(begin_trial(&mut s, b'B', true), Ok(TrialDecision::Attempt { remaining }));
            }
            if n == 0 { assert_eq!(begin_trial(&mut s, b'B', true), Ok(TrialDecision::Rollback)); }
            drop(s);
            interrupt_each_write(&disk, |s| finish_trial(s, b'B', outcome), |s, published| {
                if published {
                    let active = if outcome == TrialOutcome::Confirm { b'B' } else { b'A' };
                    let mut buf = [0; 16];
                    let len = s.get_kv(AB_ACTIVE_KEY, &mut buf).unwrap();
                    assert_eq!(parse_slot_byte(&buf[..len]), Some(active));
                    for key in [AB_PENDING_KEY, AB_TRIES_KEY, AB_SEEN_KEY] {
                        assert_eq!(s.stat_kv(key), Ok(None));
                    }
                } else {
                    assert_eq!(trial_counters(s, b'B'), Ok((n, Some(n))));
                }
            });
        }
    }

    #[test]
    fn trial_slot_records_advance_the_store_but_never_the_source_fence() {
        let mut disk = trial();
        let mut ws = [0; WS];
        let mut s = Store::mount(&mut disk[..], &mut ws).unwrap();
        let commit_moves = |s: &mut Store<'_, &mut [u8]>, f: &dyn Fn(&mut Store<'_, &mut [u8]>)| {
            let before = (s.superblock().generation, s.source_generation());
            f(s);
            (s.superblock().generation - before.0, s.source_generation() - before.1)
        };
        assert_eq!(commit_moves(&mut s, &|s| { begin_trial(s, b'B', true).unwrap(); }), (1, 0));
        assert_eq!(commit_moves(&mut s, &|s| finish_trial(s, b'B', TrialOutcome::Confirm).unwrap()), (1, 0));
        for key in [AB_ACTIVE_KEY, AB_PENDING_KEY, AB_TRIES_KEY, AB_SEEN_KEY] {
            assert_eq!(commit_moves(&mut s, &|s| s.put_kv(key, b"2").unwrap()), (1, 0));
            assert_eq!(commit_moves(&mut s, &|s| s.delete_kv(key).unwrap()), (1, 0));
        }
        for key in [b"/git/HEAD".as_slice(), b"/src/lib.rs", b"/sys/std.bundle", b"/sys/makepad-jit.elf"] {
            assert_eq!(commit_moves(&mut s, &|s| s.put_kv(key, b"v2").unwrap()), (1, 1));
            assert_eq!(commit_moves(&mut s, &|s| s.delete_kv(key).unwrap()), (1, 1));
        }
    }

    #[test]
    fn each_handoff_costs_one_try_even_with_an_old_loader_or_a_failed_jump() {
        let mut disk = trial();
        let mut ws = [0; WS];
        let mut s = Store::mount(&mut disk[..], &mut ws).unwrap();
        // The embedded loader knows only the tries key.
        s.put_kv(AB_TRIES_KEY, b"2").unwrap();
        assert_eq!(begin_trial(&mut s, b'B', true), Ok(TrialDecision::Attempt { remaining: 2 }));
        // The next handoff fails. Another handoff can use the very last try.
        assert_eq!(begin_trial(&mut s, b'B', false), Ok(TrialDecision::Attempt { remaining: 1 }));
        assert_eq!(finish_trial(&mut s, b'B', TrialOutcome::Confirm), Err(HalError::Corrupt));
        assert_eq!(begin_trial(&mut s, b'B', false), Ok(TrialDecision::Attempt { remaining: 0 }));
        assert_eq!(begin_trial(&mut s, b'B', true), Ok(TrialDecision::Attempt { remaining: 0 }));
        finish_trial(&mut s, b'B', TrialOutcome::Confirm).unwrap();
    }

    #[test]
    fn a_kernel_that_never_reaches_entry_still_exhausts_its_budget() {
        let mut disk = trial();
        let mut ws = [0; WS];
        let mut s = Store::mount(&mut disk[..], &mut ws).unwrap();
        for remaining in (0..3).rev() {
            assert_eq!(begin_trial(&mut s, b'B', false), Ok(TrialDecision::Attempt { remaining }));
        }
        assert_eq!(begin_trial(&mut s, b'B', false), Ok(TrialDecision::Rollback));
        finish_trial(&mut s, b'B', TrialOutcome::Rollback).unwrap();
        assert_eq!(s.stat_kv(AB_PENDING_KEY), Ok(None));
    }

    #[test]
    fn stale_slot_and_malformed_counters_cannot_finish_a_trial() {
        let mut disk = trial();
        let mut ws = [0; WS];
        let mut s = Store::mount(&mut disk[..], &mut ws).unwrap();
        assert_eq!(finish_trial(&mut s, b'A', TrialOutcome::Confirm), Err(HalError::Corrupt));
        s.put_kv(AB_SEEN_KEY, b"1").unwrap();
        assert_eq!(begin_trial(&mut s, b'B', true), Err(HalError::Corrupt));
        s.delete_kv(AB_SEEN_KEY).unwrap();
        assert_eq!(begin_trial(&mut s, b'B', false), Ok(TrialDecision::Attempt { remaining: 2 }));
        assert_eq!(begin_trial(&mut s, b'B', true), Ok(TrialDecision::Attempt { remaining: 2 }));
        s.put_kv(AB_TRIES_KEY, b"bad").unwrap();
        let before = *s.superblock();
        assert_eq!(finish_trial(&mut s, b'B', TrialOutcome::Confirm), Err(HalError::Corrupt));
        assert_eq!(*s.superblock(), before);
    }

    #[test]
    fn rejects_open_transactions_edits_and_delta_packs() {
        let mut disk = image(32, 1, 64);
        let mut source = image(32, 2, 64);
        let (mut a, mut b) = ([0; WS], [0; WS]);
        let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
        let mut release = Store::mount(&mut source[..], &mut b).unwrap();
        target.stage_put_kv(b"/overlay/deleted/lib.rs", b"").unwrap();
        assert_eq!(refresh_system(&mut target, &mut release, &[]), Err(HalError::InvalidArg));
        assert!(target.in_transaction());
        target.commit().unwrap();
        assert_eq!(refresh_system(&mut target, &mut release, &[]), Err(HalError::AlreadyMapped));
        target.delete_kv(b"/overlay/deleted/lib.rs").unwrap();
        let delta = OverlayPackEntry {
            extent_id: git_delta_extent_id(1).unwrap(), pack_sha1: [0; 20], _pad0: [0; 4],
            pack_len: 32, idx_offset: 224, idx_len: GIT_IDX_MIN_LEN, obj_count: 1, flags: 0,
        };
        let mut raw = [0; overlay_manifest_len(1)];
        encode_overlay_manifest(&[delta], &mut raw).unwrap();
        release.put_kv(MANIFEST, &raw).unwrap();
        assert_eq!(refresh_system(&mut target, &mut release, &[]), Err(HalError::AlreadyMapped));
        assert_version(&mut target, 1, 64);
    }

    #[test]
    fn base_pack_requires_exact_length_valid_crc_and_no_thin_overlay() {
        let mut disk = image(32, 1, 64);
        let mut source = image(32, 2, 64);
        let (mut a, mut b) = ([0; WS], [0; WS]);
        let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
        let mut release = Store::mount(&mut source[..], &mut b).unwrap();
        let ext = release.find_extent(BASE).unwrap().unwrap();
        let mut block = [0; B];
        for (len, flags) in [(56, 0), (64, GIT_EXTENT_FLAG_THIN_OVERLAY), (64, 0)] {
            let hdr = GitPackExtentHeader::new([2; 20], [3; 20], flags, len, GIT_IDX_MIN_LEN, "work").unwrap();
            hdr.encode(&mut block).unwrap();
            if len == 64 && flags == 0 { block[24] ^= 1; }
            release.write_extent(&ext, 0, &block).unwrap();
            assert_eq!(refresh_system(&mut target, &mut release, &[]), Err(HalError::Corrupt));
        }
        release.free_extent(BASE).unwrap();
        assert_eq!(refresh_system(&mut target, &mut release, &[]), Err(HalError::NotFound));
        assert_version(&mut target, 1, 64);
    }

    fn read(store: &mut Store<'_, impl BlockDevice>, key: &[u8]) -> Vec<u8> {
        let mut out = vec![0; store.stat_kv(key).unwrap().unwrap().byte_len as usize];
        assert_eq!(store.get_kv(key, &mut out), Ok(out.len()));
        out
    }

    const SYSTEM: [&[u8]; 5] = [
        b"/std/core/src/lib.rs", b"/apps/wm/src/main.rs", b"/git/refs/heads/work", b"/git/shallow", b"/vm/Image-arm64",
    ];
    const DEVICE: [(&[u8], &[u8]); 6] = [
        (b"/etc/bt/paired.bin", b"bonds"), (b"/firmware/brcm/brcmbt4388c2.bin", b"fw"), (b"/firmware/brcm/SHA256SUMS", b"sums"),
        (b"/etc/fleet/id.key", b"key"), (b"/etc/fleet/id.cred", b"cred"), (b"/home/user/notes.txt", b"notes"),
    ];

    /// A source tree, both kernel slots with `A` active, a commercial pack and a standard library.
    fn stage_system(store: &mut Store<'_, &mut [u8]>, version: u8) {
        for key in SYSTEM { store.stage_put_kv(key, &[version; 3]).unwrap(); }
        store.stage_put_kv(AB_ACTIVE_KEY, b"A").unwrap();
        store.stage_put_kv(AB_SLOT_A_KEY, &[version; 9]).unwrap();
        store.stage_put_kv(AB_SLOT_B_KEY, &[version; 9]).unwrap();
        let header = GitPackExtentHeader::new([version; 20], [4; 20], 0, 64, GIT_IDX_MIN_LEN, "refs/heads/main").unwrap();
        let pack = store.stage_alloc_extent(STORE_EXTENT_ID_GIT_PACK_COMMERCIAL, header.total_len().unwrap(), false, EXTENT_KIND_GIT_PACK).unwrap();
        let mut raw = vec![version; pack.block_count as usize * B];
        header.encode(&mut raw).unwrap();
        store.write_extent(&pack, 0, &raw).unwrap();
        let mut bundle = [0; B];
        let len = bundle_encode(&[(b"core/src/lib.rs", &[version; 5])], &mut bundle).unwrap();
        let std = store.stage_alloc_extent(STORE_EXTENT_ID_STD_BUNDLE, len as u64, false, EXTENT_KIND_STD_BUNDLE).unwrap();
        store.write_extent(&std, 0, &bundle).unwrap();
        store.commit().unwrap();
    }

    #[test]
    fn refresh_replaces_system_trees_and_packs_but_never_device_state() {
        let mut disk = image(256, 1, 64);
        let mut source = image(256, 2, 64);
        let (mut a, mut b) = ([0; WS], [0; WS]);
        let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
        let mut release = Store::mount(&mut source[..], &mut b).unwrap();
        stage_system(&mut target, 1);
        stage_system(&mut release, 2);
        for (key, value) in DEVICE {
            target.put_kv(key, value).unwrap();
            release.put_kv(key, b"release default").unwrap();
        }
        target.put_kv(b"/std/local.rs", b"kept").unwrap();
        release.put_kv(AB_PENDING_KEY, b"B").unwrap();
        // Only named slot images and trial counters, never the active slot or device state.
        let refused: [&[&[u8]]; 4] = [&[AB_ACTIVE_KEY], &[DEVICE[0].0], &[HEAD_KEY], &[AB_PENDING_KEY, AB_PENDING_KEY]];
        for trial in refused {
            assert_eq!(refresh_system(&mut target, &mut release, trial), Err(HalError::InvalidArg));
        }
        let std = release.find_extent(STORE_EXTENT_ID_STD_BUNDLE).unwrap().unwrap();
        let mut block = [0; B];
        release.read_extent(&std, 0, &mut block).unwrap();
        block[0] ^= 1;
        release.write_extent(&std, 0, &block).unwrap();
        assert_eq!(refresh_system(&mut target, &mut release, &[AB_SLOT_B_KEY, AB_PENDING_KEY]), Err(HalError::Corrupt));
        block[0] ^= 1;
        release.write_extent(&std, 0, &block).unwrap();
        let before = target.superblock().generation;
        refresh_system(&mut target, &mut release, &[AB_SLOT_B_KEY, AB_PENDING_KEY]).unwrap();
        assert_eq!(target.superblock().generation, before + 1);
        drop(target);
        let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
        assert_version(&mut target, 2, 64);
        for key in SYSTEM { assert_eq!(read(&mut target, key), [2; 3]); }
        for (key, value) in DEVICE { assert_eq!(read(&mut target, key), value); }
        assert_eq!(read(&mut target, b"/std/local.rs"), b"kept");
        assert_eq!(read(&mut target, AB_ACTIVE_KEY), b"A");
        assert_eq!(read(&mut target, AB_SLOT_A_KEY), [1; 9]);
        assert_eq!(read(&mut target, AB_SLOT_B_KEY), [2; 9]);
        assert_eq!(read(&mut target, AB_PENDING_KEY), b"B");
        let pack = target.find_extent(STORE_EXTENT_ID_GIT_PACK_COMMERCIAL).unwrap().unwrap();
        target.read_extent(&pack, 0, &mut block).unwrap();
        assert_eq!(GitPackExtentHeader::decode(&block, pack.byte_len).unwrap().head_commit_oid, [2; 20]);
        let std = target.find_extent(STORE_EXTENT_ID_STD_BUNDLE).unwrap().unwrap();
        target.read_extent(&std, 0, &mut block).unwrap();
        let bundle = Bundle::parse(&block[..std.byte_len as usize]).unwrap();
        assert_eq!(bundle.data(bundle.find(b"core/src/lib.rs").unwrap()), [2; 5]);
    }

    #[test]
    fn device_state_survives_a_full_image_replacement() {
        let firmware: Vec<u8> = (0..CHUNK + 77).map(|i| i as u8).collect();
        let carried: [(&[u8], &[u8]); 18] = [
            (b"/firmware/brcm/brcmbt4388c2-sakhalin-usi.bin", &firmware), (b"/firmware/brcm/SHA256SUMS", b"sums"),
            (b"/firmware/rtw88/rtw8822b_fw.bin", &firmware), (b"/firmware/rtw88/rtw8822b_phy.bin", b"MPRTPHY1"),
            (b"/etc/wifi/profiles.conf", b"open Example\n"),
            (b"/etc/fleet/root.pub", b"root"), (b"/etc/fleet/id.key", b"key"), (b"/etc/fleet/id.cred", b"cred"),
            (b"/etc/fleet/revoked", b""), (b"/etc/fleet/hostname", b"test-node"), (b"/etc/desk-link.conf", b"port = 8790\n"),
            (b"/etc/ota.key", &[7; 32]), (b"/etc/devhub.conf", b"name = test-node\n"), (b"/cache/devhub/lease.conf", b"cpus.shared = 4\n"),
            (b"/cache/etc/tz", b"Europe/Amsterdam\n"), (b"/firmware/other.bin", b"other"), (b"/secrets/vault", b"sealed"), (b"/home/user/notes.txt", b"notes"),
        ];
        let mut disk = image(128, 1, 64);
        let mut flash = image(128, 2, 64);
        let (mut a, mut b) = ([0; WS], [0; WS]);
        let mut current = Store::mount(&mut disk[..], &mut a).unwrap();
        for (key, value) in carried { current.stage_put_kv(key, value).unwrap(); }
        for key in [&b"/etc/hostname"[..], b"/etc/bt/paired.bin", b"/etc/bt/le_keys.bin"] {
            current.stage_put_kv(key, b"current").unwrap();
        }
        current.stage_put_kv(b"/cache/relax/index.bin", b"current").unwrap();
        current.commit().unwrap();
        let generation = {
            let mut incoming = Store::mount(&mut flash[..], &mut b).unwrap();
            incoming.put_kv(b"/etc/hostname", b"supplied").unwrap();
            incoming.superblock().generation
        };
        let kept = preserve_device_state(&mut current, &mut flash, |_, incoming| {
            incoming.stage_put_kv(b"/etc/bt/bd_addr", &[6; 6])?;
            Ok(3)
        });
        assert_eq!(kept, Ok(Preserved { bonds: 3, keys: carried.len() + 1 }));
        let mut flashed = Store::mount(&mut flash[..], &mut b).unwrap();
        assert_eq!(flashed.superblock().generation, generation + 1);
        for (key, value) in carried { assert_eq!(read(&mut flashed, key), value); }
        assert_eq!(read(&mut flashed, b"/etc/hostname"), b"supplied");
        assert_eq!(read(&mut flashed, b"/etc/bt/bd_addr"), [6; 6]);
        assert_eq!(read(&mut flashed, JIT_KEY), [2; 64]);
        // Bonds are the hook's to carry, system keys stay the image's and a cache is dropped.
        assert_eq!(read(&mut flashed, b"/etc/bt/le_keys.bin"), b"current");
        for key in [&b"/etc/bt/paired.bin"[..], b"/cache/relax/index.bin"] { assert_eq!(flashed.stat_kv(key), Ok(None)); }
    }

    #[test]
    fn device_state_that_cannot_be_carried_refuses_the_image() {
        const FIRMWARE: &[u8] = b"/firmware/brcm/brcmbt4388c2.bin";
        let mut disk = image(128, 1, 64);
        let (mut a, mut b) = ([0; WS], [0; WS]);
        let mut current = Store::mount(&mut disk[..], &mut a).unwrap();
        current.put_kv(FIRMWARE, &vec![9; 20 * B]).unwrap();
        let unchanged = |flash: &mut [u8], b: &mut [u8], generation: u64| {
            let mut store = Store::mount(flash, b).unwrap();
            assert_eq!(store.superblock().generation, generation);
            for key in [FIRMWARE, b"/etc/bt/bd_addr"] { assert_eq!(store.stat_kv(key), Ok(None)); }
        };
        let mut small = vec![0; 16 * B];
        let generation = Store::format(&mut small[..], &mut b).unwrap().superblock().generation;
        assert_eq!(preserve_device_state(&mut current, &mut small, |_, _| Ok(0)), Err(HalError::NoSpace));
        unchanged(&mut small, &mut b, generation);
        let mut flash = image(128, 2, 64);
        let generation = Store::mount(&mut flash[..], &mut b).unwrap().superblock().generation;
        let refused = preserve_device_state(&mut current, &mut flash, |_, incoming| {
            incoming.stage_put_kv(b"/etc/bt/bd_addr", &[6; 6])?;
            Err(HalError::Corrupt)
        });
        assert_eq!(refused, Err(HalError::Corrupt));
        unchanged(&mut flash, &mut b, generation);
        let rec = current.snapshot_kv(FIRMWARE).unwrap();
        current.device()[rec.start_block as usize * B + 5] ^= 1;
        assert_eq!(preserve_device_state(&mut current, &mut flash, |_, _| Ok(0)), Err(HalError::Corrupt));
        unchanged(&mut flash, &mut b, generation);
        current.stage_put_kv(b"/etc/hostname", b"open").unwrap();
        assert_eq!(preserve_device_state(&mut current, &mut flash, |_, _| Ok(0)), Err(HalError::InvalidArg));
        unchanged(&mut flash, &mut b, generation);
    }

    /// Every key no system update may write.
    const PRESERVED: [&[u8]; 21] = [
        b"/etc/bt/paired.bin", b"/etc/bt/bd_addr", b"/etc/bt/le_keys.bin", b"/firmware/brcm/brcmbt4388c2.bin",
        b"/firmware/brcm/SHA256SUMS", b"/firmware/rtw88/rtw8822b_fw.bin", b"/firmware/rtw88/rtw8822b_phy.bin",
        b"/etc/wifi/profiles.conf", b"/etc/fleet/id.key", b"/etc/fleet/id.cred", b"/etc/fleet/root.pub",
        b"/etc/hostname", b"/etc/desk-link.conf", b"/etc/ota.key", b"/etc/devhub.conf",
        b"/cache/devhub/lease.conf", b"/cache/code/selector.bin", b"/secrets/fleet/id.key", b"/secrets/ota.key",
        b"/home/user/notes.txt", b"/home/user/.config/app.toml",
    ];

    fn own_value(key: &[u8]) -> Vec<u8> {
        [key, b" of this device"].concat()
    }

    fn assert_preserved(store: &mut Store<'_, impl BlockDevice>) {
        for key in PRESERVED { assert_eq!(read(store, key), own_value(key), "{}", core::str::from_utf8(key).unwrap()); }
    }

    #[test]
    fn every_preserved_key_survives_a_refresh_from_a_hostile_release() {
        let mut disk = image(256, 1, 64);
        let mut source = image(256, 2, 64);
        let (mut a, mut b) = ([0; WS], [0; WS]);
        let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
        let mut release = Store::mount(&mut source[..], &mut b).unwrap();
        stage_system(&mut target, 1);
        stage_system(&mut release, 2);
        for key in PRESERVED {
            target.stage_put_kv(key, &own_value(key)).unwrap();
            release.stage_put_kv(key, b"a release's value").unwrap();
            assert!((is_preserved_device_or_user_key(key) || key.starts_with(b"/cache/")) && !is_system_key(key));
            // Only a pool file the OTA service stages by name lands under `/cache/`.
            let item = core::str::from_utf8(&key[1..]).unwrap();
            assert_eq!(staged_target(item), key.starts_with(b"/cache/code/").then_some(StagedTarget::Key), "{item}");
        }
        release.stage_put_kv(b"/etc/bt/injected.bin", b"a release's bond").unwrap();
        target.commit().unwrap();
        release.commit().unwrap();
        refresh_system(&mut target, &mut release, &[AB_SLOT_B_KEY]).unwrap();
        drop(target);
        let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
        assert_version(&mut target, 2, 64);
        for key in SYSTEM { assert_eq!(read(&mut target, key), [2; 3]); }
        assert_eq!(read(&mut target, AB_SLOT_B_KEY), [2; 9]);
        assert_preserved(&mut target);
        assert_eq!(target.stat_kv(b"/etc/bt/injected.bin"), Ok(None));
    }

    fn delta() -> OverlayPackEntry {
        OverlayPackEntry {
            extent_id: git_delta_extent_id(1).unwrap(), pack_sha1: [0; 20], _pad0: [0; 4],
            pack_len: 32, idx_offset: 224, idx_len: GIT_IDX_MIN_LEN, obj_count: 1, flags: 0,
        }
    }

    #[test]
    fn source_edits_are_kept_or_discarded_only_when_asked() {
        const EDITS: [&[u8]; 2] = [b"/overlay/src/lib.rs", b"/overlay/deleted/old.rs"];
        let mut source = image(64, 2, 64);
        let mut b = [0; WS];
        let mut release = Store::mount(&mut source[..], &mut b).unwrap();
        for edits in [OverlayEdits::Refuse, OverlayEdits::Keep, OverlayEdits::Discard] {
            let mut disk = image(64, 1, 64);
            let mut a = [0; WS];
            let mut target = Store::mount(&mut disk[..], &mut a).unwrap();
            for key in EDITS { target.stage_put_kv(key, b"edit").unwrap(); }
            target.commit().unwrap();
            let before = target.superblock().generation;
            if edits == OverlayEdits::Refuse {
                assert_eq!(refresh_system_with(&mut target, &mut release, &[], edits), Err(HalError::AlreadyMapped));
                assert_eq!(target.superblock().generation, before);
                assert_version(&mut target, 1, 64);
            } else {
                refresh_system_with(&mut target, &mut release, &[], edits).unwrap();
                assert_eq!(target.superblock().generation, before + 1);
                assert_version(&mut target, 2, 64);
            }
            for key in EDITS {
                assert_eq!(target.stat_kv(key).unwrap().is_some(), edits != OverlayEdits::Discard);
            }
            // Delta packs need a merge under every policy.
            let mut raw = [0; overlay_manifest_len(1)];
            encode_overlay_manifest(&[delta()], &mut raw).unwrap();
            target.put_kv(MANIFEST, &raw).unwrap();
            assert_eq!(refresh_system_with(&mut target, &mut release, &[], edits), Err(HalError::AlreadyMapped));
        }
    }

    #[test]
    fn ota_records_round_trip_and_refuse_forged_items() {
        let mut record = OtaRecord::new(OverlayEdits::Keep);
        record.upsert(OtaItem { item: "pack/base".into(), len: 9, sha256: [0xab; 32] });
        record.upsert(OtaItem { item: "sys/makepad-jit.elf".into(), len: 0, sha256: [1; 32] });
        record.upsert(OtaItem { item: "pack/base".into(), len: 10, sha256: [2; 32] });
        assert_eq!(record.items.len(), 2);
        assert_eq!(OtaRecord::parse(&record.encode()), Ok(record.clone()));
        for item in [
            "sys/makepad-jit.elf", "git/HEAD", "git/refs/heads/work", "apps/wm/src/main.rs", "std/core/src/lib.rs",
            "vm/linux-arm64.img", "cache/code/packs/a.pack", "cache/code/selector.bin", "cache/codedb/ab/root",
        ] {
            assert_eq!(staged_target(item), Some(StagedTarget::Key), "{item}");
        }
        // The longest pool and CodeDB names still fit a stage key.
        let (id, seal) = ("0f".repeat(16), "ab".repeat(32));
        for item in [alloc::format!("cache/code/indices/{id}.idx"), alloc::format!("cache/codedb/{seal}/{seal}.meta")] {
            assert_eq!(staged_target(&item), Some(StagedTarget::Key), "{item}");
            assert!(stage_key(&item).len() <= STORE_MAX_KEY_LEN);
        }
        assert_eq!(staged_target("pack/std"), Some(StagedTarget::Pack { id: STORE_EXTENT_ID_STD_BUNDLE, kind: EXTENT_KIND_STD_BUNDLE }));
        let digest = "ab".repeat(32);
        for item in [
            "etc/ota.key", "etc/devhub.conf", "cache/devhub/lease.conf", "etc/bt/paired.bin", "firmware/brcm/a.bin",
            "etc/fleet/id.key", "home/user/notes.txt", "secrets/ota.key", "../x", "git/../etc/ota.key", "git//HEAD",
            "/git/HEAD", "git/packs/manifest.bin", "boot/active_slot", "boot/slot_b/Image", "kernel", "cache/code",
            "cache/code/", "cache/codedb", "cache/codedb/", "cache/codedbx/root", "cache/relax/x", "cache/ota/staged",
            "overlay/src/lib.rs", "sys/makepad-relax.elf",
        ] {
            let line = alloc::format!("MKPOTA1 overlay=refuse\n{digest} 1 {item}\n");
            assert_eq!(OtaRecord::parse(line.as_bytes()), Err(HalError::InvalidArg), "{item}");
        }
        let twice = alloc::format!("MKPOTA1 overlay=keep\n{digest} 1 git/HEAD\n{digest} 2 git/HEAD\n");
        assert_eq!(OtaRecord::parse(twice.as_bytes()), Err(HalError::InvalidArg));
        for bad in [
            String::new(), "MKPOTA2 overlay=keep\n".into(), "MKPOTA1 overlay=merge\n".into(), "MKPOTA1\n".into(),
            alloc::format!("MKPOTA1 overlay=keep\n{} 1 git/HEAD\n", "zz".repeat(32)),
            alloc::format!("MKPOTA1 overlay=keep\n+{} 1 git/HEAD\n", &digest[1..]),
            alloc::format!("MKPOTA1 overlay=keep\n{digest} +1 git/HEAD\n"),
            alloc::format!("MKPOTA1 overlay=keep\n{digest} 1\n"),
            alloc::format!("MKPOTA1 overlay=keep\n{digest} 1 git/HEAD extra\n"),
            alloc::format!("MKPOTA1 overlay=keep\n{digest} 1 git/HEAD \n"),
            "MKPOTA1 overlay=keep\n\n".into(),
        ] {
            assert_eq!(OtaRecord::parse(bad.as_bytes()), Err(HalError::Corrupt), "{bad:?}");
        }
        assert_eq!(OtaRecord::parse(&vec![b'a'; OTA_RECORD_MAX + 1]), Err(HalError::Corrupt));
    }

    /// A staged update at `version`: the resident JIT, the Git HEAD, a VM image, a pool file and
    /// both a base pack and a standard library.
    fn staged_release(version: u8, jit: usize) -> Vec<(&'static str, Vec<u8>)> {
        let header = GitPackExtentHeader::new([version; 20], [5; 20], 0, 64, GIT_IDX_MIN_LEN, "refs/heads/work").unwrap();
        let len = header.total_len().unwrap() as usize;
        let mut pack = vec![version; len.next_multiple_of(B)];
        header.encode(&mut pack).unwrap();
        pack.truncate(len);
        let mut bundle = [0; B];
        let n = bundle_encode(&[(b"core/src/lib.rs", &[version; 5])], &mut bundle).unwrap();
        vec![
            ("sys/makepad-jit.elf", vec![version; jit]), ("git/HEAD", vec![version]), ("vm/linux-arm64.img", vec![version; 3 * B + 1]),
            ("cache/code/packs/a.pack", vec![version; 40]), ("pack/base", pack), ("pack/std", bundle[..n].to_vec()),
        ]
    }

    fn stage(store: &mut Store<'_, impl BlockDevice>, files: &[(&str, Vec<u8>)], overlay: OverlayEdits) -> OtaRecord {
        let mut record = OtaRecord::new(overlay);
        for (item, bytes) in files {
            store.put_kv(&stage_key(item), bytes).unwrap();
            record.upsert(OtaItem { item: (*item).into(), len: bytes.len() as u64, sha256: Sha256::digest(bytes) });
        }
        store.put_kv(OTA_STAGED_KEY, &record.encode()).unwrap();
        store.put_kv(OTA_APPLY_KEY, &record.encode()).unwrap();
        record
    }

    /// A version 1 store holding every preserved key and one source edit.
    fn device(blocks: usize) -> Vec<u8> {
        let mut disk = image(blocks, 1, 64);
        let mut ws = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
        for key in PRESERVED { store.stage_put_kv(key, &own_value(key)).unwrap(); }
        store.stage_put_kv(b"/overlay/src/lib.rs", b"edit").unwrap();
        store.commit().unwrap();
        drop(store);
        disk
    }

    #[test]
    fn vm_parts_publish_as_two_disks_or_leave_the_installed_guest_untouched() {
        use crate::store::{VM_ROOTFS_EXTENT_ID as ROOT, VM_TARGET_EXTENT_ID as TARGET};
        let volume = |id: u64, blocks: u32| {
            let mut disk = vec![0; B * blocks as usize];
            let sb = &mut disk[1024..2048];
            sb[56..58].copy_from_slice(&0xef53u16.to_le_bytes());
            sb[24..28].copy_from_slice(&2u32.to_le_bytes());
            sb[4..8].copy_from_slice(&blocks.to_le_bytes());
            sb[120..128].copy_from_slice(&id.to_be_bytes());
            disk
        };
        let mut disk = device(128);
        let mut workspace = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut workspace).unwrap();
        store.put_kv(b"/vm/Image-arm64", b"installed").unwrap();
        store.put_kv(b"/vm/initrd", b"installed").unwrap();
        let mut root = volume(ROOT, 3);
        root[B..].fill(42);
        let first = vm::part_name(ROOT, 0).unwrap();
        let next = vm::part_name(ROOT, B as u64).unwrap();
        let data = vm::part_name(TARGET, 0).unwrap();
        let mut files = vec![
            (first.as_str(), root[..B].to_vec()), (data.as_str(), volume(TARGET, 2)),
            ("vm/Image-arm64", b"guest".to_vec()), (next.as_str(), root[B..].to_vec()),
        ];
        let staged = stage(&mut store, &files, OverlayEdits::Refuse);
        assert_eq!(commit_staged(&mut store), Err(HalError::NotFound));
        files.push((vm::MANIFEST, staged.vm_manifest().unwrap()));
        files[3].1[B] ^= 1;
        stage(&mut store, &files, OverlayEdits::Refuse);
        let before = store.superblock().generation;
        assert_eq!(commit_staged(&mut store), Err(HalError::Corrupt));
        assert_eq!(store.superblock().generation, before);
        assert_eq!(read(&mut store, b"/vm/Image-arm64"), b"installed");
        assert_eq!(read(&mut store, b"/vm/initrd"), b"installed");
        assert!(store.find_extent(ROOT).unwrap().is_none());
        files[3].1[B] ^= 1;
        let mut record = stage(&mut store, &files, OverlayEdits::Refuse);
        let generation = store.superblock().generation;
        let done = commit_staged(&mut store).unwrap().unwrap();
        assert_eq!((done.keys, done.packs), (1, 2));
        assert_eq!(store.superblock().generation, generation + 1);
        assert_eq!(read(&mut store, b"/vm/Image-arm64"), b"guest");
        assert!(store.stat_kv(b"/vm/initrd").unwrap().is_none());
        for (id, expected) in [(ROOT, root), (TARGET, volume(TARGET, 2))] {
            let extent = checked_pack(&mut store, id, EXTENT_KIND_VM_DISK, &mut [0; B]).unwrap().unwrap();
            let mut output = vec![0; expected.len()];
            store.read_extent(&extent, 0, &mut output).unwrap();
            assert_eq!(output, expected);
        }
        let lone = stage(&mut store, &[("vm/Image-arm64", b"unrelated".to_vec())], OverlayEdits::Refuse);
        assert!(lone.has_vm_boot_files());
        assert_eq!(commit_staged(&mut store), Err(HalError::InvalidArg));
        assert_eq!(read(&mut store, b"/vm/Image-arm64"), b"guest");
        let mut release = image(128, 2, 64);
        let mut release_ws = [0; WS];
        let mut input = Store::mount(&mut release[..], &mut release_ws).unwrap();
        input.put_kv(b"/vm/Image-arm64", b"other").unwrap();
        refresh_system_with(&mut store, &mut input, &[], OverlayEdits::Keep).unwrap();
        assert_eq!(read(&mut store, b"/vm/Image-arm64"), b"guest");
        record.upsert(OtaItem { item: "git/HEAD".into(), len: 1, sha256: [0; 32] });
        record.replace_vm(&first);
        assert_eq!(record.items.len(), 1);
        assert_eq!(record.items[0].item, "git/HEAD");
    }

    #[test]
    fn disk_parts_are_canonical_contiguous_and_can_cross_the_kv_limit() {
        use crate::store::{VM_ROOTFS_EXTENT_ID as ROOT, VM_TARGET_EXTENT_ID as TARGET};
        assert!(vm::part_name(BASE, 0).is_none());
        assert!(vm::part_name(TARGET, 512).is_none());
        for name in ["disk/MKPVMRT1/0", "disk/MKPVMRT1/0000000000000001", "disk/MKPGIT01/0000000000000000",
            "disk/MKPVMRT1/000000000000F000", "disk/MKPVMRT1/0000000000000000/../etc"] {
            assert!(staged_target(name).is_none(), "{name}");
        }
        let mut r = OtaRecord::new(OverlayEdits::Refuse);
        let item = |item: String, len| OtaItem { item, len, sha256: [1; 32] };
        r.upsert(item(vm::part_name(ROOT, 0).unwrap(), vm::PART_BYTES));
        r.upsert(item(vm::part_name(ROOT, vm::PART_BYTES).unwrap(), 2 * B as u64));
        r.upsert(item(vm::part_name(TARGET, 0).unwrap(), B as u64));
        assert_eq!(r.vm_manifest(), Err(HalError::Corrupt));
        r.upsert(item("vm/vmlinux".into(), 1024));
        let manifest = r.vm_manifest().unwrap();
        r.items.reverse();
        assert_eq!(r.vm_manifest().unwrap(), manifest);
        r.items[3].len -= B as u64;
        assert_eq!(r.vm_manifest(), Err(HalError::Corrupt));
    }

    fn assert_committed(store: &mut Store<'_, impl BlockDevice>, files: &[(&str, Vec<u8>)]) {
        for (item, bytes) in files {
            match staged_target(item).unwrap() {
                StagedTarget::Key => assert_eq!(&read(store, &target_key(item)), bytes, "{item}"),
                StagedTarget::VmManifest => assert!(store.stat_kv(&stage_key(item)).unwrap().is_none()),
                StagedTarget::Pack { id, kind } => {
                    let pack = checked_pack(store, id, kind, &mut [0; B]).unwrap().unwrap();
                    assert_eq!(pack.byte_len, bytes.len() as u64);
                    let mut out = vec![0; pack.block_count as usize * B];
                    store.read_extent(&pack, 0, &mut out).unwrap();
                    assert_eq!(&out[..bytes.len()], &bytes[..], "{item}");
                }
            }
        }
        assert_preserved(store);
        assert_eq!(read(store, b"/config/input"), [1]);
        assert_eq!(store.stat_kv(b"/overlay/src/lib.rs"), Ok(None));
        let mut left = 0;
        store.for_each_kv(OTA_ROOT, |_| left += 1).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn a_staged_update_lands_its_items_and_packs_but_never_device_state() {
        let files = staged_release(2, CHUNK + 71);
        let mut disk = device(256);
        let mut a = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut a).unwrap();
        assert_eq!(commit_staged(&mut store), Ok(None));
        let mut record = stage(&mut store, &files, OverlayEdits::Refuse);
        let before = *store.superblock();
        assert_eq!(commit_staged(&mut store), Err(HalError::AlreadyMapped));
        assert_eq!(*store.superblock(), before);
        record.overlay = OverlayEdits::Discard;
        store.put_kv(OTA_APPLY_KEY, &record.encode()).unwrap();
        assert_eq!(commit_staged(&mut store), Ok(Some(Committed { keys: 4, packs: 2 })));
        drop(store);
        let mut store = Store::mount(&mut disk[..], &mut a).unwrap();
        assert_committed(&mut store, &files);
        assert_eq!(commit_staged(&mut store), Ok(None));
    }

    #[test]
    fn a_staged_update_with_a_bad_digest_length_or_head_writes_nothing() {
        let files = staged_release(2, 3 * B);
        let mut disk = device(256);
        let mut a = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut a).unwrap();
        let record = stage(&mut store, &files, OverlayEdits::Discard);
        let refused = |store: &mut Store<'_, &mut [u8]>, record: &OtaRecord, error: HalError| {
            store.put_kv(OTA_APPLY_KEY, &record.encode()).unwrap();
            let before = *store.superblock();
            assert_eq!(commit_staged(store), Err(error));
            assert_eq!(*store.superblock(), before);
        };
        // The last item is checked last: no earlier one may land meanwhile.
        let mut bad = record.clone();
        bad.items.last_mut().unwrap().sha256[0] ^= 1;
        refused(&mut store, &bad, HalError::Corrupt);
        let mut short = record.clone();
        short.items[0].len -= 1;
        refused(&mut store, &short, HalError::Corrupt);
        let mut headless = record.clone();
        headless.items.retain(|i| i.item != "git/HEAD");
        refused(&mut store, &headless, HalError::NotFound);
        // A payload that changed after its digest was taken.
        let rec = store.snapshot_kv(&stage_key("vm/linux-arm64.img")).unwrap();
        store.device()[rec.start_block as usize * B] ^= 1;
        refused(&mut store, &record, HalError::Corrupt);
        drop(store);
        let mut store = Store::mount(&mut disk[..], &mut a).unwrap();
        assert_version(&mut store, 1, 64);
        assert_preserved(&mut store);
        assert_eq!(read(&mut store, b"/overlay/src/lib.rs"), b"edit");
        assert_eq!(store.stat_kv(b"/vm/linux-arm64.img"), Ok(None));
    }

    /// The files a sender stages for `archive`: those of a store it installed the archive into.
    fn staged_archive(archive: &[u8]) -> Vec<(String, Vec<u8>)> {
        use crate::jit_cache_pack::{archive_key, install, Install, InstallOutcome};
        let mut disk = vec![0; 256 * B];
        let mut ws = [0; WS];
        let mut store = Store::format(&mut disk[..], &mut ws).unwrap();
        let how = Install::new(crate::jit_manifest::PoolTarget::Aarch64LinuxLse);
        let Ok(InstallOutcome::Committed { selector, .. }) = install(&mut store, archive, how, &mut [0; B], &crate::pool_wire::NeverCancel) else { panic!() };
        [RELEASE_SELECTOR_KEY.into(), archive_key(&selector.current)].map(|key: String| (key[1..].into(), read(&mut store, key.as_bytes()))).into()
    }

    #[test]
    fn a_staged_archive_follows_the_installed_one_and_keeps_it_for_a_rollback() {
        use crate::jit_cache_pack::{archive_key, fixture};
        use crate::jit_manifest::{pool_fixture::{inputs, seal}, PoolTarget};
        let lse = PoolTarget::Aarch64LinuxLse;
        let archives = [1, 2, 3].map(|revision| fixture::archive(lse.arch(), &[seal(&inputs("wm", lse))], revision));
        let mut disk = device(512);
        let mut ws = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
        let mut update = |archive: &[u8]| {
            let owned = staged_archive(archive);
            let files: Vec<(&str, Vec<u8>)> = owned.iter().map(|(item, bytes)| (item.as_str(), bytes.clone())).collect();
            stage(&mut store, &files, OverlayEdits::Refuse);
            commit_staged(&mut store).unwrap().unwrap();
            let selector = installed(&mut store).unwrap().unwrap();
            let mut held = Vec::new();
            store.for_each_kv(RELEASE_DIR.as_bytes(), |rec| if rec.key() != RELEASE_SELECTOR_KEY.as_bytes() { held.push(rec.key().to_vec()) }).unwrap();
            held.sort();
            let mut named: Vec<_> = [Some(selector.current), selector.previous].iter().flatten().map(|t| archive_key(t).into_bytes()).collect();
            named.sort();
            assert_eq!(held, named, "the store holds what its selector names");
            assert_eq!(read(&mut store, archive_key(&selector.current).as_bytes()), archive);
            selector
        };
        let one = update(&archives[0]);
        assert_eq!((one.current.generation, one.previous), (1, None));
        let two = update(&archives[1]);
        assert_eq!((two.current.generation, two.previous), (2, Some(one.current)));
        let again = update(&archives[1]);
        assert_eq!((again.current.root_sha256, again.previous), (two.current.root_sha256, Some(one.current)), "the same archive again");
        let three = update(&archives[2]);
        assert_eq!((three.current.generation, three.previous), (4, Some(again.current)));
        let back = update(&archives[1]);
        assert_eq!((back.current.root_sha256, back.previous), (two.current.root_sha256, Some(three.current)));
    }

    #[test]
    fn a_staged_archive_leaves_only_slabs_that_a_launch_can_take() {
        use crate::jit_cache_pack::{fixture::{self, slab, slab_launch}, inspect_archive};
        use crate::jit_manifest::{pool_fixture::{inputs, seal}, PoolApp, PoolTarget};
        use crate::pool_wire::{slab::SlabKind, NeverCancel};
        let lse = PoolTarget::Aarch64LinuxLse;
        let mut disk = device(512);
        let mut ws = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
        // (each release has other apps: a record goes with its archive, or when the app's new one replaces it)
        let wm = seal(&inputs("wm", lse));
        let apps = [wm, PoolApp::child("settings").unwrap().child_seal(lse, &wm).unwrap()];
        let mut update = |revision: u8, app: usize, slabs: Option<[u8; 2]>| {
            let archive = fixture::archive(lse.arch(), &[apps[app]], revision);
            let info = inspect_archive(&archive[..], lse, None, &mut [0; B], &NeverCancel).unwrap();
            let mut owned = staged_archive(&archive);
            let made = slabs.map(|keys| [slab(SlabKind::Base, keys[0], 0), slab(SlabKind::App, keys[1], keys[0]), slab_launch(&info.apps[0], info.root(), keys)]);
            let keys: Vec<Vec<u8>> = made.iter().flatten().map(|(key, _)| key.clone().into_bytes()).collect();
            owned.extend(made.into_iter().flatten().map(|(key, bytes)| (key[1..].into(), bytes)));
            let files: Vec<(&str, Vec<u8>)> = owned.iter().map(|(item, bytes)| (item.as_str(), bytes.clone())).collect();
            stage(&mut store, &files, OverlayEdits::Refuse);
            commit_staged(&mut store).unwrap().unwrap();
            let mut held = Vec::new();
            store.for_each_kv(SLABS_DIR.as_bytes(), |rec| held.push(rec.key().to_vec())).unwrap();
            held.sort();
            (keys, held)
        };
        let all = |parts: &[&[Vec<u8>]]| { let mut all = parts.concat(); all.sort(); all.dedup(); all };
        let (one, held) = update(1, 0, Some([1, 2]));
        assert_eq!(held, all(&[&one]));
        let (two, held) = update(2, 1, Some([1, 3]));
        assert_eq!(held, all(&[&one, &two]), "the archive kept for a rollback keeps its slabs");
        let (three, held) = update(3, 1, Some([4, 5]));
        assert_eq!(held, all(&[&three]), "the first archive is gone, and the second one's app has a new record");
        let (_, held) = update(4, 0, None);
        assert_eq!(held, all(&[&three]));
        assert!(update(5, 0, None).1.is_empty(), "an archive without slabs");
    }

    #[test]
    fn a_staged_selector_without_its_archive_changes_nothing() {
        let archive = crate::jit_cache_pack::fixture::archive(crate::pool_wire::record::TargetArch::Aarch64,
            &[crate::jit_manifest::pool_fixture::seal(&crate::jit_manifest::pool_fixture::inputs("wm", crate::jit_manifest::PoolTarget::Aarch64LinuxLse))], 1);
        let mut disk = device(256);
        let mut ws = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
        let (selector, bytes) = staged_archive(&archive).remove(0);
        stage(&mut store, &[(selector.as_str(), bytes)], OverlayEdits::Refuse);
        assert_eq!(commit_staged(&mut store), Err(HalError::NotFound));
        assert!(!store.in_transaction());
        assert_eq!(installed(&mut store), Ok(None));
    }

    /// A pool and its CodeDB, its selector staged first so only the commit can hold it back.
    fn staged_pool() -> Vec<(String, Vec<u8>)> {
        let (id, seal) = ("0f".repeat(16), "ab".repeat(32));
        vec![
            (String::from(&POOL_SELECTOR_KEY[1..]), vec![1; 192]), (alloc::format!("cache/code/indices/{id}.idx"), vec![2; B + 3]),
            (alloc::format!("cache/code/packs/{id}.pack"), vec![3; 2 * B + 5]),
            (alloc::format!("cache/codedb/{seal}/{seal}.meta"), vec![4; 7]), (alloc::format!("cache/codedb/{seal}/root"), vec![5; 9]),
        ]
    }

    #[test]
    fn a_staged_pool_lands_whole_or_not_at_all_even_when_cut_short() {
        let owned = staged_pool();
        let files: Vec<(&str, Vec<u8>)> = owned.iter().map(|(item, bytes)| (item.as_str(), bytes.clone())).collect();
        let mut old = device(256);
        {
            let mut ws = [0; WS];
            let mut store = Store::mount(&mut old[..], &mut ws).unwrap();
            // The pool it replaces: its selector (a preserved key) and one of its indices.
            store.put_kv(&target_key(files[1].0), &[9; 5]).unwrap();
            stage(&mut store, &files, OverlayEdits::Refuse);
        }
        let before = |n: usize| match n {
            0 => Some(own_value(POOL_SELECTOR_KEY.as_bytes())),
            1 => Some(vec![9; 5]),
            _ => None,
        };
        let mut a = [0; WS];
        for left in 0.. {
            let mut disk = old.clone();
            let done = commit_staged(&mut Store::mount(Disk { bytes: &mut disk, left }, &mut a).unwrap());
            let mut store = Store::mount(&mut disk[..], &mut a).unwrap();
            let landed = store.stat_kv(OTA_APPLY_KEY).unwrap().is_none();
            for (n, (item, bytes)) in files.iter().enumerate() {
                let key = target_key(item);
                let now = store.stat_kv(&key).unwrap().map(|_| read(&mut store, &key));
                assert_eq!(now, if landed { Some(bytes.clone()) } else { before(n) }, "{item} at write {left}");
                let staged = store.stat_kv(&stage_key(item)).unwrap().map(|_| read(&mut store, &stage_key(item)));
                assert_eq!(staged, (!landed).then(|| bytes.clone()), "{item} at write {left}");
            }
            assert_preserved_but_the_selector(&mut store);
            if done.is_ok() {
                assert!(landed);
                assert_eq!(done, Ok(Some(Committed { keys: files.len(), packs: 0 })));
                break;
            }
        }
    }

    fn assert_preserved_but_the_selector(store: &mut Store<'_, impl BlockDevice>) {
        for key in PRESERVED.iter().filter(|&&key| key != POOL_SELECTOR_KEY.as_bytes()) {
            assert_eq!(read(store, key), own_value(key));
        }
    }

    /// Counts the writes that reach the disk.
    struct Counted<'a> {
        bytes: &'a mut [u8],
        writes: &'a core::cell::Cell<usize>,
    }
    impl BlockDevice for Counted<'_> {
        fn block_count(&self) -> u64 { self.bytes.block_count() }
        fn read_blocks(&mut self, start: u64, buf: &mut [u8]) -> Result<(), HalError> {
            self.bytes.read_blocks(start, buf)
        }
        fn write_blocks(&mut self, start: u64, buf: &[u8]) -> Result<(), HalError> {
            self.writes.set(self.writes.get() + 1);
            self.bytes.write_blocks(start, buf)
        }
        fn flush(&mut self) -> Result<(), HalError> { Ok(()) }
    }

    #[test]
    fn a_whole_pool_moves_into_place_in_one_generation_without_copying_its_files() {
        let seal = "cd".repeat(32);
        let mut owned = staged_pool();
        owned.extend((0..1200usize).map(|n| {
            let item = if n % 3 == 0 { alloc::format!("cache/codedb/{seal}/{n:04}.meta") } else { alloc::format!("cache/code/packs/{n:032x}.pack") };
            (item, vec![n as u8; 1 + n % 600])
        }));
        let files: Vec<(&str, Vec<u8>)> = owned.iter().map(|(item, bytes)| (item.as_str(), bytes.clone())).collect();
        let mut disk = device(4096);
        let mut a = [0; WS];
        let staged: Vec<KvSnapshot> = {
            let mut store = Store::mount(&mut disk[..], &mut a).unwrap();
            store.enable_index();
            store.put_kv(&target_key(files[1].0), &[9; 2 * B]).unwrap();
            stage(&mut store, &files, OverlayEdits::Refuse);
            files.iter().map(|(item, _)| store.snapshot_kv(&stage_key(item)).unwrap()).collect()
        };
        let writes = core::cell::Cell::new(0);
        let mut kicks = Vec::new();
        let mut store = Store::mount(Counted { bytes: &mut disk, writes: &writes }, &mut a).unwrap();
        store.enable_index();
        let (generation, free) = (store.superblock().generation, store.free_blocks());
        assert_eq!(commit_staged_with(&mut store, None, || kicks.push(writes.get())), Ok(Some(Committed { keys: files.len(), packs: 0 })));
        assert_eq!(store.superblock().generation, generation + 1, "one generation");
        // Every file is verified before the first write, and every key is kicked as it leaves
        // its staging key and as it lands.
        assert!(kicks.iter().take_while(|&&w| w == 0).count() >= files.len(), "{:?}", &kicks[..16]);
        assert!(kicks.len() >= 3 * files.len(), "{} kicks", kicks.len());
        // A few directory writes a key, not a copy of the directory above each one.
        assert!(writes.get() < 4 * files.len(), "{} writes", writes.get());
        // The replaced index and both records are freed; no file took new blocks.
        assert!(store.free_blocks() > free + 2, "{} then {}", free, store.free_blocks());
        drop(store);
        let mut store = Store::mount(&mut disk[..], &mut a).unwrap();
        store.enable_index();
        for ((item, bytes), before) in files.iter().zip(&staged) {
            assert_eq!(&read(&mut store, &target_key(item)), bytes, "{item}");
            assert_eq!(store.snapshot_kv(&target_key(item)).unwrap(), *before, "{item} keeps its blocks");
        }
        let mut left = 0;
        store.for_each_kv(OTA_ROOT, |_| left += 1).unwrap();
        assert_eq!(left, 0);
        assert_preserved_but_the_selector(&mut store);
        assert_eq!(read(&mut store, b"/overlay/src/lib.rs"), b"edit");
    }

    const KERNEL: RunningKernel<'static> = RunningKernel { sha256: [0xa; 32], len: 9, images: &[], hands_over: false };

    fn boot(store: &mut Store<'_, impl BlockDevice>, running: &RunningKernel<'_>) -> Vec<String> {
        let mut log = Vec::new();
        apply_pending(store, running, || 0, || {}, |line| log.push(format!("{line}")));
        log
    }

    /// Stages `files` for `kernel` and asks for them at the next boot.
    fn request(store: &mut Store<'_, impl BlockDevice>, files: &[(&str, Vec<u8>)], kernel: [u8; 32]) {
        let record = stage(store, files, OverlayEdits::Discard);
        store.put_kv(OTA_APPLY_KEY, &OtaRecord { kernel: Some(kernel), ..record }.encode()).unwrap();
    }

    #[test]
    fn a_rolled_back_kernel_drops_the_update_or_gets_its_resident_back() {
        let files = staged_release(2, B + 9);
        // The new kernel is known by its image in the slot, and runs its first 5000 bytes.
        let image: Vec<u8> = (0..9000).map(|i| (i * 13) as u8).collect();
        let new = RunningKernel { sha256: Sha256::digest(&image[..5000]), len: 5000, images: &[AB_SLOT_A_KEY, AB_SLOT_B_KEY], hands_over: true };
        let mut disk = device(256);
        let mut ws = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
        store.put_kv(AB_SLOT_B_KEY, &image).unwrap();
        // The new kernel never got as far as the store: the old one drops its update.
        request(&mut store, &files, Sha256::digest(&image));
        assert_eq!(boot(&mut store, &KERNEL), ["[ota] dropping an update for another kernel than the one running"]);
        assert_version(&mut store, 1, 64);
        let mut left = 0;
        store.for_each_kv(OTA_ROOT, |_| left += 1).unwrap();
        assert_eq!(left, 0);
        assert!(read(&mut store, OTA_RESULT_KEY).starts_with(b"the update was for a kernel that does not run"));
        assert_eq!(read(&mut store, RUNNING_KERNEL_KEY), KERNEL.sha256);
        // It committed the update and then failed its trial: the old kernel gets its resident back.
        request(&mut store, &files, Sha256::digest(&image));
        assert_eq!(boot(&mut store, &new), ["[ota] applying 6 staged item(s)", "[ota] committed 4 keys and 2 packs"]);
        assert_eq!(read(&mut store, JIT_KEY), files[0].1);
        assert_eq!(read(&mut store, PREVIOUS_RESIDENT_KEY), [1; 64]);
        assert_eq!(boot(&mut store, &KERNEL), ["[ota] put the previous resident back: the kernel it came with does not run"]);
        assert_eq!(read(&mut store, JIT_KEY), [1; 64]);
        assert!(boot(&mut store, &KERNEL).is_empty());
        for key in [PREVIOUS_RESIDENT_KEY, RESIDENT_TRIAL_KEY] { assert_eq!(store.stat_kv(key), Ok(None)); }
    }

    #[test]
    fn a_first_stage_kernel_leaves_the_update_to_the_one_it_starts() {
        let mut disk = device(256);
        let mut ws = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
        let first = RunningKernel { sha256: [0xb; 32], hands_over: true, ..KERNEL };
        let jit = |version: u8| [("sys/makepad-jit.elf", vec![version; B + 9])];
        request(&mut store, &jit(2), KERNEL.sha256);
        assert!(boot(&mut store, &first).is_empty());
        assert_eq!(read(&mut store, JIT_KEY), [1; 64]);
        assert_eq!(boot(&mut store, &KERNEL)[1], "[ota] committed 1 keys and 0 packs");
        // The resident's first restart passes the first stage as well.
        assert!(boot(&mut store, &first).is_empty() && boot(&mut store, &KERNEL).is_empty());
        assert_eq!(read(&mut store, JIT_KEY), jit(2)[0].1);
        // Twice in a row: the kernel it came for is not started any more.
        assert!(boot(&mut store, &first).is_empty());
        request(&mut store, &jit(3), KERNEL.sha256);
        assert_eq!(boot(&mut store, &first), ["[ota] put the previous resident back: the kernel it came with does not run",
            "[ota] dropping an update for another kernel than the one running"]);
        assert_eq!(read(&mut store, JIT_KEY), [1; 64]);
        assert_eq!(store.stat_kv(PASSED_OVER_KEY), Ok(None));
    }

    #[test]
    fn an_updated_resident_must_prove_itself_on_the_kernel_it_came_for() {
        let mut disk = device(256);
        let mut ws = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
        let jit = |version: u8| [("sys/makepad-jit.elf", vec![version; B + 9])];
        request(&mut store, &jit(2), KERNEL.sha256);
        boot(&mut store, &KERNEL);
        // A second unproven resident keeps the proven one, and has its starts to itself.
        request(&mut store, &jit(3), KERNEL.sha256);
        for _ in 0..RESIDENT_STARTS {
            boot(&mut store, &KERNEL);
            assert_eq!(read(&mut store, JIT_KEY), jit(3)[0].1);
            assert_eq!(read(&mut store, PREVIOUS_RESIDENT_KEY), [1; 64]);
        }
        assert_eq!(boot(&mut store, &KERNEL), ["[ota] put the previous resident back: it never stayed up"]);
        assert_eq!(read(&mut store, JIT_KEY), [1; 64]);
        // One that proved itself stays, and so does one stored past the update.
        for proven in [true, false] {
            request(&mut store, &jit(4), KERNEL.sha256);
            boot(&mut store, &KERNEL);
            if proven { store.delete_kv(RESIDENT_TRIAL_KEY).unwrap(); } else { store.put_kv(JIT_KEY, &[5; 7]).unwrap(); }
            for _ in 0..=RESIDENT_STARTS { assert!(boot(&mut store, &KERNEL).is_empty()); }
            assert_eq!(read(&mut store, JIT_KEY), if proven { jit(4)[0].1.clone() } else { vec![5; 7] });
            assert_eq!(store.stat_kv(PREVIOUS_RESIDENT_KEY), Ok(None));
        }
    }

    /// What a kernel that only knows `/sys/makepad-jit.elf` starts, and can put back, after a rollback.
    #[test]
    fn an_update_keeps_the_stores_resident_name_for_the_other_slots_kernel() {
        for (key, other) in [(JIT_KEY, RESIDENT_KEY), (RESIDENT_KEY, JIT_KEY)] {
            let mut disk = device(256);
            let mut ws = [0; WS];
            let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
            if key != JIT_KEY { store.stage_move_kvs(&[(JIT_KEY, key)], || {}).unwrap(); store.commit().unwrap(); }
            request(&mut store, &[(RESIDENT_ITEM, vec![2; B + 9])], KERNEL.sha256);
            boot(&mut store, &KERNEL);
            assert_eq!((read(&mut store, key), read(&mut store, PREVIOUS_RESIDENT_KEY)), (vec![2; B + 9], vec![1; 64]));
            assert_eq!(store.stat_kv(other), Ok(None), "a second name hides one of them");
            assert_eq!(booted(&mut store, 1, KERNEL.sha256), [2; B + 9]);
            // The kernel before it runs again.
            let old = RunningKernel { sha256: [0xd; 32], ..KERNEL };
            assert_eq!(boot(&mut store, &old), ["[ota] put the previous resident back: the kernel it came with does not run"]);
            assert_eq!((read(&mut store, key), store.stat_kv(other)), (vec![1; 64], Ok(None)));

            // A release of either name lands there as well.
            for (version, named) in [(3, JIT_KEY), (4, RESIDENT_KEY)] {
                let mut source = image(128, version, 64);
                let mut b = [0; WS];
                let mut release = Store::mount(&mut source[..], &mut b).unwrap();
                if named != JIT_KEY { release.stage_move_kvs(&[(JIT_KEY, named)], || {}).unwrap(); release.commit().unwrap(); }
                refresh_system_with(&mut store, &mut release, &[], OverlayEdits::Discard).unwrap();
                assert_eq!((read(&mut store, key), store.stat_kv(other)), (vec![version; 64], Ok(None)));
            }
        }
    }

    #[test]
    fn a_refresh_with_a_trial_kernel_keeps_the_resident_of_the_one_before_it() {
        let image_b: Vec<u8> = (0..9000).map(|i| (i * 13) as u8).collect();
        let new = RunningKernel { sha256: Sha256::digest(&image_b[..5000]), len: 5000, images: &[AB_SLOT_A_KEY, AB_SLOT_B_KEY], hands_over: true };
        let first = RunningKernel { sha256: [0xb; 32], hands_over: true, ..KERNEL };
        for key in SHARED_RESIDENT_KEYS {
            let mut disk = device(256);
            let mut ws = [0; WS];
            let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
            if key != JIT_KEY { store.stage_move_kvs(&[(JIT_KEY, key)], || {}).unwrap(); store.commit().unwrap(); }
            let refresh = |store: &mut Store<'_, &mut [u8]>, version: u8| {
                let mut source = image(128, version, 64);
                let mut b = [0; WS];
                let mut release = Store::mount(&mut source[..], &mut b).unwrap();
                release.put_kv(AB_SLOT_B_KEY, &image_b).unwrap();
                let before = store.superblock().generation;
                refresh_system_with(store, &mut release, &[AB_SLOT_B_KEY], OverlayEdits::Discard).unwrap();
                assert_eq!(store.superblock().generation, before + 1, "one commit holds the backup too");
                assert_eq!((read(store, key), read(store, PREVIOUS_RESIDENT_KEY)), (vec![version; 64], vec![1; 64]));
            };
            // The new kernel starts with the new resident and fails: the old one gets its own back.
            refresh(&mut store, 2);
            assert!(boot(&mut store, &first).is_empty() && boot(&mut store, &new).is_empty());
            assert_eq!(read(&mut store, key), [2; 64]);
            assert!(boot(&mut store, &first).is_empty());
            assert_eq!(boot(&mut store, &KERNEL), ["[ota] put the previous resident back: the kernel it came with does not run"]);
            assert_eq!(read(&mut store, key), [1; 64]);
            for gone in [PREVIOUS_RESIDENT_KEY, RESIDENT_TRIAL_KEY] { assert_eq!(store.stat_kv(gone), Ok(None)); }
            // A first stage that stays in recovery takes another refresh: the proven resident is
            // still the one kept, and the newest has all its starts.
            refresh(&mut store, 2);
            assert!(boot(&mut store, &first).is_empty());
            refresh(&mut store, 3);
            for _ in 0..RESIDENT_STARTS {
                assert!(boot(&mut store, &first).is_empty() && boot(&mut store, &new).is_empty());
                assert_eq!(read(&mut store, key), [3; 64]);
            }
            assert!(boot(&mut store, &first).is_empty());
            assert_eq!(boot(&mut store, &new), ["[ota] put the previous resident back: it never stayed up"]);
            assert_eq!(read(&mut store, key), [1; 64]);
        }
    }

    #[test]
    fn a_packed_resident_never_hides_an_update_on_a_pc() {
        let packed = PC_RESIDENT_KEYS[2];
        for key in SHARED_RESIDENT_KEYS {
            let mut disk = device(256);
            let mut ws = [0; WS];
            let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
            if key != JIT_KEY { store.stage_move_kvs(&[(JIT_KEY, key)], || {}).unwrap(); }
            store.stage_put_kv(packed, b"stale").unwrap();
            store.commit().unwrap();
            request(&mut store, &[(RESIDENT_ITEM, vec![2; B + 9])], KERNEL.sha256);
            boot(&mut store, &KERNEL);
            let found = PC_RESIDENT_KEYS.into_iter().find(|key| store.stat_kv(key).unwrap().is_some());
            assert_eq!(found.map(|key| read(&mut store, key)), Some(vec![2; B + 9]));
        }
    }

    /// A committed slot of `kernel` with a resident of its own.
    fn pair(store: &mut Store<'_, impl BlockDevice>, slot: u8, kernel: [u8; 32], image: &[u8]) {
        let compat = CompatTuple { pal_version: 26, ..CompatTuple::default() };
        SlotResident { slot, kernel_sha256: kernel, sha256: Sha256::digest(image), size: image.len() as u64, compat }.stage(store, RecordSeal::Digest).unwrap();
        store.stage_put_kv(AB_RELAX_KEYS[usize::from(slot)], image).unwrap();
        store.commit().unwrap();
    }

    fn booted(store: &mut Store<'_, impl BlockDevice>, slot: u8, kernel: [u8; 32]) -> Vec<u8> {
        let serves = KernelInterfaces::exactly(CompatTuple { pal_version: 26, ..CompatTuple::default() });
        match SlotResident::select(store, slot, &kernel, RecordSeal::Digest, &serves).unwrap() {
            ResidentSource::Paired(_, key) | ResidentSource::Shared(key) => read(store, key),
            ResidentSource::Missing => Vec::new(),
        }
    }

    #[test]
    fn an_updated_shared_resident_takes_the_place_of_the_running_slots_own() {
        let jit = |version: u8| [("sys/makepad-jit.elf", vec![version; B + 9])];
        for by_journal in [true, false] {
            let mut disk = device(256);
            let mut ws = [0; WS];
            let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
            if by_journal {
                SelfUpdateRecord::new(1, KERNEL.sha256, 1).unwrap().write_to(&mut store).unwrap();
            } else {
                store.put_kv(AB_ACTIVE_KEY, b"B").unwrap();
            }
            pair(&mut store, 0, [0xc; 32], &[7; 70]);
            pair(&mut store, 1, KERNEL.sha256, &[8; 80]);
            request(&mut store, &jit(2), KERNEL.sha256);
            assert_eq!(booted(&mut store, 1, KERNEL.sha256), [8; 80]);
            boot(&mut store, &KERNEL);
            assert_eq!(booted(&mut store, 1, KERNEL.sha256), jit(2)[0].1);
            assert_eq!(booted(&mut store, 0, [0xc; 32]), [7; 70], "another kernel keeps its own");
            // It never proves itself: back comes what this kernel ran, not the old shared one.
            for _ in 0..RESIDENT_STARTS { boot(&mut store, &KERNEL); }
            assert_eq!(booted(&mut store, 1, KERNEL.sha256), [8; 80]);

            // A slot on trial with a pair an earlier update left: the shared one it replaces is kept.
            pair(&mut store, 0, KERNEL.sha256, &[9; 90]);
            request(&mut store, &jit(3), KERNEL.sha256);
            boot(&mut store, &KERNEL);
            assert_eq!(booted(&mut store, 0, KERNEL.sha256), jit(3)[0].1);
            assert_eq!(read(&mut store, PREVIOUS_RESIDENT_KEY), [8; 80]);
        }
    }

    #[test]
    fn a_finished_trial_takes_the_callers_keys_along_or_stays_open() {
        let mut disk = trial();
        let mut ws = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
        begin_trial(&mut store, b'B', true).unwrap();
        let refused = finish_trial_with(&mut store, b'B', TrialOutcome::Confirm, |s| s.stage_put_kv(b"/note", b"x").and(Err(HalError::Io)));
        assert_eq!((refused, store.in_transaction(), store.stat_kv(b"/note")), (Err(HalError::Io), false, Ok(None)));
        assert_eq!(read(&mut store, AB_PENDING_KEY), b"B");
        finish_trial_with(&mut store, b'B', TrialOutcome::Confirm, |s| s.stage_put_kv(b"/note", b"x")).unwrap();
        assert_eq!((read(&mut store, AB_ACTIVE_KEY), read(&mut store, b"/note")), (b"B".to_vec(), b"x".to_vec()));
    }

    #[test]
    fn a_damaged_update_is_dropped_and_never_tried_again() {
        let files = staged_release(2, B + 9);
        let mut disk = device(256);
        let mut ws = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut ws).unwrap();
        request(&mut store, &files, KERNEL.sha256);
        store.put_kv(&stage_key("git/HEAD"), &[9]).unwrap();
        assert_eq!(boot(&mut store, &KERNEL)[1], "[ota] dropping a damaged update (Corrupt), continuing boot");
        store.put_kv(OTA_APPLY_KEY, b"not a record").unwrap();
        assert_eq!(boot(&mut store, &KERNEL), ["[ota] dropping a damaged update (Corrupt), continuing boot"]);
        assert!(boot(&mut store, &KERNEL).is_empty());
        assert_eq!(read(&mut store, OTA_RESULT_KEY), b"the staged update was damaged: it was dropped");
        assert_version(&mut store, 1, 64);
        assert_preserved(&mut store);
    }

    #[test]
    fn a_damaged_store_keeps_its_identity_or_refuses_to_be_replaced() {
        let old = device(256);
        let sb = *Store::mount(&mut old.clone()[..], &mut [0; WS]).unwrap().superblock();
        let replace = |mut disk: Vec<u8>, force: bool| {
            let (mut flash, mut ws) = (image(256, 2, 64), [0; WS]);
            if force { Store::mount(&mut flash[..], &mut ws).unwrap().put_kv(REPLACE_DAMAGED_KEY, b"").unwrap(); }
            let kept = prepare_replacement(&mut &mut disk[..], &mut flash, |_, _| Ok(0));
            (kept, flash)
        };
        let carried = |mut flash: Vec<u8>| {
            let mut ws = [0; WS];
            let mut store = Store::mount(&mut flash[..], &mut ws).unwrap();
            for key in PRESERVED.iter().filter(|key| !key.starts_with(b"/cache/code/") && !BOND_KEYS.contains(key)) {
                assert_eq!(read(&mut store, key), own_value(key));
            }
            assert_eq!(read(&mut store, JIT_KEY), [2; 64]);
        };
        let count = PRESERVED.len() - 3;
        let whole = Ok(Some(Preserved { bonds: 0, keys: count }));
        let (kept, flash) = replace(old.clone(), false);
        assert_eq!(kept, whole);
        carried(flash);
        // A bitmap of zeros, and one table block that names another's blocks as well.
        let mut lost = old.clone();
        lost[sb.bitmap_block as usize * B..][..B].fill(0);
        let (kept, flash) = replace(lost.clone(), false);
        assert_eq!(kept, whole);
        carried(flash);
        crate::store::tests::share_blocks(&mut lost);
        assert!(matches!(Store::mount(&mut lost[..], &mut [0; WS]), Err(HalError::Corrupt)));
        let (kept, flash) = replace(lost, false);
        assert_eq!(kept, whole);
        carried(flash);
        // A damaged directory, or two damaged superblocks: there is a store, so nothing is flashed.
        let mut headless = old.clone();
        for block in 0..2 { headless[block * B + 100] = 1; headless[block * B + 80] ^= 1; }
        headless[..8].copy_from_slice(&STORE_MAGIC);
        let mut torn = old.clone();
        torn[sb.kv_root_block as usize * B + 900] ^= 1;
        for damaged in [headless, torn] {
            assert_eq!(replace(damaged.clone(), false).0, Err(HalError::Corrupt));
            assert_eq!(replace(damaged, true).0, Ok(None));
        }
        assert_eq!(replace(vec![0; 256 * B], false).0, Ok(None), "an empty disk");
    }

    #[test]
    fn a_boot_says_what_it_applies_and_asks_only_once_for_room() {
        let files = staged_release(2, B + 9);
        let mut disk = device(256);
        let mut a = [0; WS];
        let mut store = Store::mount(&mut disk[..], &mut a).unwrap();
        stage(&mut store, &files, OverlayEdits::Discard);
        store.put_kv(RUNNING_KERNEL_KEY, &KERNEL.sha256).unwrap();
        let mut filler = 0;
        while store.put_kv(alloc::format!("/home/user/filler{filler}").as_bytes(), &[7; B]).is_ok() { filler += 1; }
        let mut log = Vec::new();
        let free = store.free_blocks();
        apply_pending(&mut store, &KERNEL, || 0, || {}, |line| log.push(alloc::format!("{line}")));
        assert_eq!(log, [String::from("[ota] applying 6 staged item(s)"),
            alloc::format!("[ota] dropping an update without room to apply it ({free} blocks free), continuing boot")]);
        assert_eq!(read(&mut store, OTA_RESULT_KEY), b"no room to apply the update: it was dropped, free space before staging it again");
        log.clear();
        let generation = store.superblock().generation;
        apply_pending(&mut store, &KERNEL, || 0, || {}, |line| log.push(alloc::format!("{line}")));
        assert!(log.is_empty() && store.superblock().generation == generation, "the next boot does not try again");
        store.delete_prefix(b"/home/user/filler").unwrap();
        stage(&mut store, &files, OverlayEdits::Discard);
        // A clock that moves 400 ms a reading: a kick at the start, then one every third reading.
        let (reads, kicks) = (core::cell::Cell::new(0u64), core::cell::Cell::new(0u64));
        let clock = || {
            reads.set(reads.get() + 1);
            reads.get() * 400_000_000
        };
        apply_pending(&mut store, &KERNEL, clock, || kicks.set(kicks.get() + 1), |line| log.push(alloc::format!("{line}")));
        assert_eq!(log, ["[ota] applying 6 staged item(s)", "[ota] committed 4 keys and 2 packs"]);
        assert!(reads.get() > 6, "{} readings", reads.get());
        assert_eq!(kicks.get(), 1 + (reads.get() - 1) / 3, "{} readings", reads.get());
        assert_eq!(store.stat_kv(OTA_RESULT_KEY), Ok(None));
        log.clear();
        apply_pending(&mut store, &KERNEL, || 0, || {}, |line| log.push(alloc::format!("{line}")));
        assert!(log.is_empty(), "{log:?}");
        drop(store);
        assert_committed(&mut Store::mount(&mut disk[..], &mut a).unwrap(), &files);
    }

    #[test]
    fn an_interrupted_staged_update_converges_when_redone() {
        let files = staged_release(2, B + 9);
        let mut old = device(256);
        {
            let mut ws = [0; WS];
            stage(&mut Store::mount(&mut old[..], &mut ws).unwrap(), &files, OverlayEdits::Discard);
        }
        let mut a = [0; WS];
        for left in 0.. {
            let mut disk = old.clone();
            let first = {
                let mut store = Store::mount(Disk { bytes: &mut disk, left }, &mut a).unwrap();
                let result = commit_staged(&mut store);
                if result.is_err() { assert_eq!(store.device().left, 0); }
                result
            };
            let mut store = Store::mount(&mut disk[..], &mut a).unwrap();
            let redo = commit_staged(&mut store);
            match &first {
                Ok(done) => assert!(done.is_some() && redo == Ok(None)),
                // A failed final flush can still leave the last generation durable.
                Err(e) => assert!(*e == HalError::Io && redo.is_ok(), "{e:?} then {redo:?}"),
            }
            assert_committed(&mut store, &files);
            if first.is_ok() { break; }
        }
    }
}
