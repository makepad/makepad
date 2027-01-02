//! Starts an app from its Base and App slabs (`cache/slab_build.rs`) instead of linking its bodies.
//!
//! A launch places the app's data, thread-locals and roots itself, those that slab code names where
//! that code has them ([`Files::reserve`]). The slabs then give every other slot its body at once: their CODE, RODATA and IAT are copied into the Unit's
//! sealed code band, their address words are written for the place they got, and the band's pages
//! are published in one step. The tables a frame walk reads are copied, and the files unmapped.
//!
//! The band, and no mapping of the files at their preferred address: a branch from an entry pad
//! must reach the code window, where an edit's bodies go, and the Unit's window lies where the OS
//! put it.
//!
//! Slab code calls slab code directly. Each App body has an entry pad, and those calls name the
//! pad: open, it falls into the body; turned, it is one branch to the slot's body of now
//! ([`follow`]). Until a front end attaches, the slots' words name slab bodies that no table of
//! the Unit knows. [`adopt`] ends that before the first edit: it enters each of them in the launch's
//! journal with what the pool states of it, and the slot goes on running it. An edit of an App slot
//! turns its pad. Calls of a Base body have no pad to go by, so its edit is a restart
//! ([`in_base`]).
//!
//! Base is the same code for every app that has it, and names nothing of a Unit but its data, which it
//! finds by the thread. Units whose Base binds alike run one copy of it ([`ResidentBase`]), which
//! goes with the last of them. Where it cannot be shared, a Unit has Base in its own band.
//!
//! Slabs are derived data. Whatever does not fit makes the launch link from the pool, and says why.

use super::code_mem::{self, heads};
use super::verdicts::SlotWord;
use super::{origin, pool_demand, pool_link, site_file, tier, CodeKind, Site, Unit, STUB_SIZE, THUNK_SIZE};
use crate::aot_unwind::{Action, UnwindTable};
use crate::cache::pool_bind::{Bridge, Object, SlabBody};
use crate::cache::pool_cert::{ReadKind, Subject};
use crate::cache::pool_data::ImageRefs;
use crate::cache::pool_reloc::Key;
use crate::cache::pool_publish::slab_build::{self, key_width, word, Bound, DOMAIN_ALIGN, ENTRY_LEAD, ENTRY_PAD, FAR_STUB, FIRST_FREE};
pub(super) use crate::cache::pool_publish::slab_build::Launch;
use crate::os;
use crate::pack::Bytes;
use relax_backend::rir::{SlotTable, UnwindInfo, SLOT_SEGS};
use relax_pool_wire::recipe::AppSeal;
use relax_pool_wire::slab::{FixupKind, IatImport, IatKind, PcMapEntry, SlabArch, SlabFixup, SlabKind, SlabRows, SlabSegment, SlabView, SLAB_PIECE};
use relax_pool_wire::Digest32 as Id;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use relax_pool_wire::image::{FastDataMap, FastDataReloc};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};

type SiteIndex = crate::fxhash::HashMap<String, crate::fxhash::HashMap<(u32, u32), u64>>;

const ARCH: SlabArch = if cfg!(target_arch = "aarch64") { SlabArch::Arm64 } else { SlabArch::X64 };
/// Bytes one worker copies before it takes the next piece.
const PIECE: usize = 256 << 10;
/// Bodies whose records [`Loaded::adopt_metadata`] reads at a time, and that it enters in one owner turn.
const ADOPT: usize = 4096;
const ADOPT_TURN: usize = 512;

// ------------------------------------------------------------ the files

/// The slabs of an app as their files hold them, checked, and the call sites their code numbers.
pub(super) struct Files {
    launch: Launch<'static>,
    slabs: [SlabView<'static>; 2],
    sites: Vec<Site>,
    site_index: SiteIndex,
    band: Option<Band>,
    /// What the IATs hold in this launch, once [`Files::bind`] knows.
    iats: Option<[Vec<u8>; 2]>,
    /// What [`Files::reserve`] was told of this process.
    tls_key: Key,
    workers: usize,
    /// How long opening them took, and how long the launch waited for it.
    opened: std::time::Duration,
    waited: std::time::Duration,
    /// What the views above read. After `band`, whose thread reads them too: fields drop in order.
    maps: Vec<Bytes>,
}

/// Slabs that open beside the one launch whose request names them (`PoolLinkRequest::slabs`). It
/// takes them if they fit, and links from the pool otherwise.
pub struct Offer { seal: Id, files: Mutex<Option<std::thread::JoinHandle<Result<Files, String>>>> }

/// The app has no slabs that fit its image: a run that has time for it builds them.
static WANTED: AtomicBool = AtomicBool::new(false);

/// The next run in this process starts with no slabs.
///
/// # Safety
/// As for `jit::reset_statics`: the run is over, and no thread of it is left.
pub(super) unsafe fn reset_statics() {
    use relax_session::reset_static as reset;
    // SAFETY: the caller's.
    unsafe {
        reset(&WANTED, AtomicBool::new(false));
        reset(&LOADED, RwLock::new(Vec::new()));
        reset(&LOADED_N, AtomicUsize::new(0));
    }
}

/// Whether the app of this launch needs its slabs built. Once.
pub(crate) fn wanted() -> bool { WANTED.swap(false, Ordering::AcqRel) }

/// `RELAX_SLAB=0` links every launch from the pool.
pub(crate) fn enabled() -> bool { std::env::var_os("RELAX_SLAB").is_none_or(|v| v != "0") }

impl Offer {
    /// The slabs of `seal`'s app in the pool at `root`. No digest covers their code: they count only
    /// while the pool is in the epoch it was checked in. What is mapped keeps its mount.
    pub(crate) fn of_pool(root: &Path, seal: &AppSeal) -> Option<Self> {
        let root = root.to_path_buf();
        Self::open(&root.join(slab_build::FOLDER), seal, false, move || crate::cache::pool_io::settled_epoch(&root))
    }

    /// The slabs of `seal`'s app that were installed in `dir`. Nothing vouches for the files there but
    /// the digests in the app's launch record: they are checked before any of their code is copied.
    pub fn of_dir(dir: &Path, seal: &AppSeal) -> Option<Self> { enabled().then(|| Self::open(dir, seal, true, || Some(0))).flatten() }

    /// They count if `epoch` is one and the same before and after they open.
    fn open(dir: &Path, seal: &AppSeal, installed: bool, epoch: impl Fn() -> Option<u64> + Send + 'static) -> Option<Self> {
        let (dir, app) = (dir.to_path_buf(), seal.key.app_id_digest);
        let seal = crate::cache::pool_index::seal_id(seal).ok()?;
        let files = crate::run_threads::spawn("relax-slab-open", move || {
            let now = epoch().ok_or("the pool was not checked since the last restart or mount")?;
            let files = Files::open(&dir, &app, installed)?;
            if epoch() == Some(now) { Ok(files) } else { Err("the pool was mounted again".into()) }
        }).ok()?;
        Some(Self { seal, files: Mutex::new(Some(files)) })
    }

    /// The slabs, for the launch of `seal`'s app from the image `image`. None: a launch had them.
    pub(super) fn take(&self, seal: &AppSeal, image: Id) -> Option<Result<Files, String>> {
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner()).take()?;
        let start = std::time::Instant::now();
        let files = files.join().unwrap_or_else(|_| Err("opening them panicked".into()));
        Some(files.and_then(|mut f| {
            f.waited = start.elapsed();
            if crate::cache::pool_index::seal_id(seal).ok() != Some(self.seal) || f.launch.seal != self.seal { return Err("they are of another build".into()); }
            if f.launch.image != image { return Err("they are of another launch image".into()); }
            Ok(f)
        }).inspect_err(|_| WANTED.store(true, Ordering::Release)))
    }
}

/// Says why a launch links from the pool although it was offered slabs.
pub(super) fn declined(why: &str) {
    if crate::run::VERBOSE.load(Ordering::Relaxed) { eprintln!("relax slab: not used, the launch links from the pool: {why}"); }
}

/// Says in an ordinary run too (a verbose one has [`declined`]) that slabs which were there did not
/// fit this launch, once for it. Slabs that a build is to replace are not worth a word.
fn refused(why: &String) {
    if crate::run::VERBOSE.load(Ordering::Relaxed) || WANTED.load(Ordering::Acquire) { return; }
    eprintln!("relax slab: not used, the launch links every body from the pool: {why}");
}

/// A file's bytes, there for as long as its mapping is kept.
fn map(path: &Path) -> Result<(&'static [u8], Bytes), String> {
    let map = Bytes::map(path).ok_or_else(|| format!("no {}", path.file_name().unwrap_or_default().to_string_lossy()))?;
    // SAFETY: the bytes do not move with `map`, and `Files` keeps it beside every view of them.
    Ok((unsafe { std::slice::from_raw_parts(map.as_ptr(), map.len()) }, map))
}

/// Whether `bytes` are the slab file whose `slab_file_digest` is `want`.
fn is_whole(bytes: &[u8], want: &Id, workers: usize) -> bool {
    let digests = crate::cache::pool_index::parallel(bytes.len().div_ceil(SLAB_PIECE), workers, |i| {
        crate::cache::pool_pack::digest(&bytes[i * SLAB_PIECE..bytes.len().min((i + 1) * SLAB_PIECE)]).0
    });
    crate::cache::pool_pack::digest(digests.as_flattened()) == *want
}

/// The spans that objects have, start and end. No two share a byte.
#[derive(Default)]
pub(super) struct Taken(BTreeMap<u64, u64>);

impl Taken {
    /// False: another object has some of these bytes.
    fn take(&mut self, at: u64, size: u64) -> bool {
        let Some(end) = at.checked_add(size.max(1)) else { return false };
        let free = self.0.range(..end).next_back().is_none_or(|(_, &e)| e <= at);
        if free { self.0.insert(at, end); }
        free
    }
}

fn words(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ { bytes.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)) }

/// The offset in App's CODE `code` of the [`FAR_STUB`] of a slot at `at` ([`Launch::slots`]), if there is one.
fn far_stub(code: &[u8], at: u32) -> Option<usize> {
    let stub = ((at & !Launch::APP) as usize).checked_sub(ENTRY_LEAD as usize + FAR_STUB.len())?;
    (!FAR_STUB.is_empty() && code.get(stub..stub + FAR_STUB.len()) == Some(FAR_STUB)).then_some(stub)
}

/// Whether the record and the slabs [Base, App] fit each other. Code is patched and data written
/// where the record says, and its digest only tells that the file is whole.
fn check(launch: &Launch<'_>, slabs: [&SlabView<'_>; 2]) -> Result<(), String> {
    let [base, app] = slabs;
    let bad = |what: &str| Err(format!("a launch record with bad {what}"));
    let n = launch.slots.len() / 4;
    let slot = |at: u32| {
        if at == Launch::NONE { return true; }
        let off = at & !Launch::APP;
        if at == off { return (off as usize) < base.code.len() && (ARCH == SlabArch::X64 || off % 4 == 0); }
        // (the pad is what a turn writes over)
        off.checked_sub(ENTRY_LEAD).is_some_and(|pad| u64::from(pad) % heads::SIZE == 0
            && (off as usize) < app.code.len() && app.code[pad as usize..off as usize] == *ENTRY_PAD)
    };
    if !words(launch.slots).all(slot) { return bad("slots"); }
    // Each App slot has a pad of its own, and the room before it: threads write those side by side.
    // (a bit for each word of CODE)
    let mut taken = vec![0u64; app.code.len().div_ceil(4 * 64)];
    let mut own = |at: u32| {
        if at == Launch::NONE || at & Launch::APP == 0 { return true; }
        let body = (at & !Launch::APP) as usize;
        let start = far_stub(app.code, at).unwrap_or(body - ENTRY_LEAD as usize);
        (start / 4..body / 4).all(|i| {
            let (word, bit) = (&mut taken[i / 64], 1 << (i % 64));
            let free = *word & bit == 0;
            *word |= bit;
            free
        })
    };
    if !words(launch.slots).all(&mut own) { return bad("entry pads"); }
    if launch.owners.iter().any(|o| words(o).any(|s| s as usize >= n)) { return bad("owners"); }

    let statics = launch.statics.as_chunks::<{ Launch::PLACE }>().0;
    let Some(regions) = static_regions(slabs).filter(|r| r[1].end <= launch.statics_end.into()) else { return bad("statics") };
    let is_static = |off: u32| regions.iter().any(|r| r.contains(&off.into()));
    let placed = |row: &[u8; Launch::PLACE]| word(&row[Id::LEN..], 0).is_some_and(is_static);
    if launch.statics_end < FIRST_FREE || !statics.is_sorted_by(|a, b| a[..Id::LEN] < b[..Id::LEN]) || !statics.iter().all(placed) { return bad("statics"); }

    let object = |at: u32| match at & Launch::APP {
        _ if at == Launch::NONE => true,
        0 => (at as usize) < base.rodata.len() || is_static(at),
        _ => ((at & !Launch::APP) as usize) < app.rodata.len(),
    };
    if !words(launch.objects).all(object) { return bad("objects"); }

    // `parse` saw that what names a slab's own address is in it. What names Base's or the domain's block
    // is checked here, before any address is written.
    let mut own = [Default::default(); 3];
    for (own, s) in own.iter_mut().zip([SlabSegment::Code, SlabSegment::Rodata, SlabSegment::IatGot]) { *own = base.segment(s).map_err(|e| e.to_string())?; }
    let in_base = |off: u64| own.iter().any(|s| s.addressable(off));
    let in_block = |off: u32| (FIRST_FREE..=launch.statics_end).contains(&off);
    let target = |f: SlabFixup| match f.kind {
        FixupKind::BaseAddr => in_base(f.target_off.into()),
        FixupKind::Domain => in_block(f.target_off),
        FixupKind::SelfAddr | FixupKind::Import => true,
    };
    for v in slabs { if ![v.base_relocs, v.vtable_fixups, v.rwdata_fixups].iter().all(|rows| rows.iter().all(target)) { return Err("a slab with an address out of range".into()); } }
    for ((v, owners), imports) in slabs.into_iter().zip(&launch.owners).zip(&launch.imports) {
        if imports.len() != v.iat.len() * Launch::IMPORT || v.pc_map.iter().any(|e| word(owners, e.slot_id as usize).is_none()) {
            return Err("a launch record of other slabs".into());
        }
        let bound = |(i, row): (IatImport, &[u8])| match (word(row, 0).and_then(Bound::of), i.kind) {
            (Some(Bound::Symbol), kind) => kind.named(),
            (Some(Bound::Slot), IatKind::Runtime) => word(row, 1).is_some_and(|s| (s as usize) < n),
            (Some(Bound::Resume | Bound::TlsSlow), IatKind::Runtime) => true,
            (Some(Bound::Address), IatKind::SelfAddr) => true, // (`parse` bounds it)
            // (0: Base's own address, to which App's stubs add where in Base they go)
            (Some(Bound::Address), IatKind::BaseAddr) => i.sym_hash == 0 || in_base(i.sym_hash),
            _ => false,
        };
        if !v.iat.iter().zip(imports.chunks_exact(Launch::IMPORT)).all(bound) { return bad("imports"); }
    }
    Ok(())
}

/// Where the statics of each slab are in the domain's block: App's follow Base's.
fn static_regions([base, app]: [&SlabView<'_>; 2]) -> Option<[Range<u64>; 2]> {
    let first = u64::from(FIRST_FREE);
    let end = first.checked_add(base.rwdata.len() as u64)?.checked_add(base.bss_len)?;
    if app.rwdata.is_empty() && app.bss_len == 0 { return Some([first..end, end..end]); }
    let start = end.checked_next_multiple_of(DOMAIN_ALIGN.into())?;
    Some([first..end, start..start.checked_add(app.rwdata.len() as u64)?.checked_add(app.bss_len)?])
}

/// Whether `size` bytes at `at` of the block are all one slab's statics.
fn in_one(regions: &[Range<u64>; 2], at: u64, size: u64) -> bool {
    regions.iter().any(|r| r.contains(&at) && at.checked_add(size).is_some_and(|end| end <= r.end))
}

/// Where slab code has the launch's statics and thread-locals.
pub(super) struct Places<'a> {
    launch: Launch<'a>,
    regions: [Range<u64>; 2],
    taken: Taken,
    /// What the launch reserved for its thread-locals: in the block, and from the thread pointer.
    block: Range<i64>,
    fixed: Range<i64>,
}

impl Places<'_> {
    /// The offset in the domain's block of the static `data`, of `size` bytes with the one after
    /// it. An error: slab code has it where it does not fit.
    pub(super) fn static_at(&mut self, data: &Id, size: u64, align: u64) -> Result<Option<u32>, &'static str> {
        let Some(off) = self.launch.static_place(data) else { return Ok(None) };
        let fits = in_one(&self.regions, off.into(), size) && u64::from(off) % align == 0 && self.taken.take(off.into(), size);
        fits.then_some(Some(off)).ok_or("slab static place")
    }

    /// The offset of the thread-local that `def` defines, as [`Places::static_at`] gives a static's.
    pub(super) fn tls_at(&self, def: &Id, fixed: bool, size: u32, align: u32) -> Result<Option<u32>, &'static str> {
        let Some(off) = self.launch.tls_place(def) else { return Ok(None) };
        let (at, window) = if fixed { (i64::from(off as i32), &self.fixed) } else { (i64::from(off), &self.block) };
        let fits = window.start <= at && at + i64::from(size) <= window.end && off % align == 0;
        fits.then_some(Some(off)).ok_or("slab thread-local place")
    }
}

impl Files {
    /// `installed`: the files count only by the digests that the record states of them.
    pub(super) fn open(dir: &Path, app: &Id, installed: bool) -> Result<Self, String> {
        let _kept = crate::zone_alloc::kept();
        let start = std::time::Instant::now();
        let workers = crate::cache::image_workers();
        let (record, record_map) = map(&dir.join(slab_build::launch_name(app)))?;
        let launch = Launch::decode(record).ok_or("a damaged launch record")?;
        let slab = |kind: SlabKind| {
            let k = usize::from(kind == SlabKind::App);
            let key = launch.keys[k];
            let (bytes, map) = map(&dir.join(slab_build::slab_name(kind, &key)))?;
            if installed && !is_whole(bytes, &launch.digests[k], workers) { return Err(format!("the installed {} is damaged", slab_build::slab_name(kind, &key))); }
            let view = SlabView::parse(bytes).map_err(|e| format!("a damaged slab: {e}"))?;
            if (view.arch, view.kind, view.slab_key) != (ARCH, kind, key) { return Err("a slab of another target or key".to_string()); }
            let unwind = UnwindTable::parse(view.unwind).map_err(|e| format!("a damaged unwind table: {e:?}"))?;
            if unwind.arch() != slab_build::unwind_arch(slab_build::ARCH) { return Err("an unwind table of another target".into()); }
            Ok((view, map))
        };
        // (`record_map` is not the closure's: `sites` still reads the record when a slab is refused)
        let (slabs, [base_map, app_map], (sites, site_index)) = crate::pool::scope(|scope| {
            let sites = scope.spawn(|| Self::sites(&launch));
            let base = scope.spawn(|| slab(SlabKind::Base));
            let app = slab(SlabKind::App);
            let join = |_| "opening them panicked".to_string();
            let ((base, base_map), (app, app_map), sites) = (base.join().map_err(join)??, app?, sites.join().map_err(join)??);
            if app.base_slab_key != base.slab_key { return Err("a Base slab of another app".to_string()); }
            check(&launch, [&base, &app])?;
            Ok::<_, String>(([base, app], [base_map, app_map], sites))
        })?;
        Ok(Self { launch, slabs, sites, site_index, band: None, iats: None, tls_key: Key::Pooled(0), workers: 1, opened: start.elapsed(), waited: Default::default(),
            maps: vec![record_map, base_map, app_map] })
    }

    /// The call sites in the order of their numbers, and the Unit's index of them.
    fn sites(launch: &Launch<'static>) -> Result<(Vec<Site>, SiteIndex), String> {
        // The Unit keeps them all.
        let _kept = crate::zone_alloc::kept();
        let bad = || "damaged call sites".to_string();
        let mut at = 0;
        let mut next = |end: u32| {
            let part = launch.text.get(at..end as usize);
            at = end as usize;
            part.ok_or_else(bad)
        };
        let mut paths = Vec::with_capacity(launch.files.len() / Launch::PLACE);
        for row in launch.files.chunks_exact(Launch::PLACE) { paths.push(site_file(next(word(&row[Id::LEN..], 0).ok_or_else(bad)?)?)); }
        let mut sites = Vec::with_capacity(launch.sites.len() / Launch::SITE);
        let mut index = SiteIndex::default();
        for (row, n) in launch.sites.chunks_exact(Launch::SITE).zip(0..) {
            let [Some(file), Some(pos), Some(line), Some(col), Some(end)] = [0, 1, 2, 3, 4].map(|i| word(row, i)) else { return Err(bad()) };
            let msg = next(end)?;
            let file_bytes_with_nul = *paths.get(file as usize).ok_or_else(bad)?;
            if !index.contains_key(msg) { index.insert(msg.to_string(), Default::default()); }
            if index.get_mut(msg).and_then(|places| places.insert((file, pos), n)).is_some() { return Err("two call sites of one place".into()); }
            sites.push(Site { file, pos, msg: msg.to_string(), static_msg: Default::default(), file_bytes_with_nul, line, col });
        }
        Ok((sites, index))
    }

    /// Gives the Unit that has [`Files::reserve`]d its places the call sites, under the numbers
    /// slab code has them by. The launch finds them there when it names one.
    pub(super) fn place_sites(&mut self, u: &Unit) {
        let mut index = u.site_ix.lock().unwrap_or_else(|e| e.into_inner());
        let mut sites = u.sites.lock().unwrap_or_else(|e| e.into_inner());
        (*sites, *index) = (std::mem::take(&mut self.sites), std::mem::take(&mut self.site_index));
    }

    /// The source files of those call sites, by their numbers.
    pub(super) fn site_files(&self) -> impl Iterator<Item = (u32, Id)> {
        (0..).zip(self.launch.files.chunks_exact(Launch::PLACE).map(|row| Id(row[..Id::LEN].try_into().unwrap())))
    }

    /// Where slab code has what [`Files::reserve`] made room for.
    pub(super) fn places(&self) -> Places<'static> {
        let [base, app] = [&self.slabs[0].tls, &self.slabs[1].tls];
        let regions = static_regions(self.slabs.each_ref()).unwrap_or_default(); // (`check` saw them)
        Places { launch: self.launch, regions, taken: Taken::default(), block: base.block_off.into()..i64::from(app.block_off) + i64::from(app.block_len),
            fixed: base.fixed_off.into()..i64::from(app.fixed_off) + i64::from(app.fixed_len) }
    }

    /// Takes the places slab code has for its statics and thread-locals, before the private Unit `u`
    /// has any data or call sites, and starts writing the slabs in its band: the launch puts each
    /// at [`Files::places`]. `first` is where a process's thread-locals start in the block. An error
    /// leaves `u` as it was, but for room in the band, and what `tls` holds is the caller's to drop.
    /// Where a domain that runs already has the thread-locals' places, `u` gets a layout of its own.
    pub(super) fn reserve(&mut self, u: &mut Unit, tls: &mut os::tls::TlsReservation<'_>, first: u32, tls_key: Key, workers: usize) -> Result<(), String> {
        self.reserve_places(u, tls, first, tls_key, workers).inspect_err(refused)
    }

    fn reserve_places(&mut self, u: &mut Unit, tls: &mut os::tls::TlsReservation<'_>, first: u32, tls_key: Key, workers: usize) -> Result<(), String> {
        if !u.sites.lock().unwrap_or_else(|e| e.into_inner()).is_empty() { return Err("the unit has call sites already".into()); }
        if !self.reserve_tls(tls, first)? {
            let own = super::TlsLayout::claim(u.syms.dom0()).ok_or("thread-local storage is taken by another program")?;
            tls.restart(own.arena());
            u.tls_layout = Some(own);
            if !self.reserve_tls(tls, first)? { return Err("the slabs' thread-locals do not start a layout".into()); }
        }
        let (block, next) = (u.syms.dom0(), u.rw_next.load(Ordering::Acquire));
        let len = self.launch.statics_end.checked_sub(FIRST_FREE).ok_or("no block for statics")?;
        if len != 0 && (block % u64::from(DOMAIN_ALIGN) != 0 || code_mem::try_bump(&u.rw_next, len.into(), 1, u.rw_end) != Some(block + u64::from(FIRST_FREE))) {
            u.rw_next.store(next, Ordering::Release);
            return Err("the domain's block has other statics first".into());
        }
        self.start(u, tls_key, workers).inspect_err(|_| u.rw_next.store(next, Ordering::Release))
    }

    /// False: another domain has their places in the block.
    fn reserve_tls(&self, tls: &mut os::tls::TlsReservation<'_>, first: u32) -> Result<bool, String> {
        let busy = |e| format!("thread-local storage is taken: {e:?}");
        let [base, app] = [&self.slabs[0].tls, &self.slabs[1].tls];
        let Places { block, fixed, .. } = self.places();
        let after = |off: i64, len: u32, next: i64| off + i64::from(len) <= next;
        if block.start < first.into() || !after(block.start, base.block_len, app.block_off.into()) || !after(fixed.start, base.fixed_len, app.fixed_off.into()) {
            return Err("the slabs' thread-locals are out of order".into());
        }
        let size = |r: Range<i64>| u32::try_from(r.end - r.start).map_err(|_| "the slabs' thread-locals are too large");
        let (block, fixed) = (if block.is_empty() { 0 } else { size(first.into()..block.end)? }, size(fixed)?);
        if first.checked_add(block).is_none_or(|end| end as usize > super::TLS_CAP) { return Err("the slabs' thread-locals are too large".into()); }
        if block != 0 {
            // (a layout of its own is empty)
            match tls.place_block(block, 1) {
                Ok(at) if at == first => {}
                Ok(_) | Err(os::tls::TlsError::Full) => return Ok(false),
                Err(e) => return Err(busy(e)),
            }
        }
        if fixed != 0 && tls.place_fixed(fixed, 64).map_err(busy)? != base.fixed_off { return Err("thread-local storage is taken by another program".into()); }
        Ok(true)
    }
}

// ------------------------------------------------------------ the loaded slabs

/// One slab at its place in the band.
struct Placed {
    kind: SlabKind,
    pc_map: SlabRows<'static, PcMapEntry>,
    unwind: UnwindTable<'static>,
    code: Range<u64>,
    /// By the slab's slots: the Unit's.
    owners: &'static [u8],
}

/// Whether a branch from anywhere in `code` reaches each of `thunks`.
fn reaches(code: Range<u64>, thunks: [u64; 2], jump: impl Fn(u64, u64) -> bool) -> bool {
    [code.start, code.end].iter().all(|&p| thunks.iter().all(|&t| jump(p & !7, t)))
}

/// What a [`FAR_STUB`] at `at` becomes: adrp x16, to; add x16, x16, to; br x16, which changes only
/// what a slot's thunk may. None: `to` is further than that reaches.
fn far_jump(at: u64, to: u64) -> Option<[u8; 12]> {
    let pages = (to >> 12) as i64 - (at >> 12) as i64;
    if !(-(1 << 20)..1 << 20).contains(&pages) { return None; }
    let p = pages as u32;
    let mut out = [0; 12];
    for (out, w) in out.as_chunks_mut::<4>().0.iter_mut().zip([0x9000_0010 | (p & 3) << 29 | (p >> 2 & 0x7_ffff) << 5, 0x9100_0210 | (to as u32 & 0xfff) << 10, 0xd61f_0200]) {
        *out = w.to_le_bytes();
    }
    Some(out)
}

/// A table of its own for as long as the second is kept, where a file's mapping need not stay.
fn copied(bytes: &[u8]) -> (&'static [u8], Arc<[u8]>) {
    let kept: Arc<[u8]> = bytes.into();
    // SAFETY: the bytes do not move with `kept` and nothing writes them. `Loaded` drops it last.
    (unsafe { std::slice::from_raw_parts(kept.as_ptr(), kept.len()) }, kept)
}

/// The slabs a Unit runs: what frame walks and commits read of them. The Unit's code tables hold it, and
/// a commit on any thread while it looks.
pub(super) struct Loaded {
    slabs: [Placed; 2],
    /// [`Launch::slots`]
    slots: &'static [u8],
    /// The Unit's thunks, by segment (zero: none): they tell its slots from another Unit's.
    thunks: [u64; SLOT_SEGS],
    stubs: [u64; SLOT_SEGS],
    /// The pads go to their thunks by the [`FAR_STUB`]s before them.
    far: bool,
    /// The packed [`CodeKind`] of each adopted body, by the slot [`Loaded::entry_at`] has it under.
    kinds: OnceLock<Box<[AtomicU16]>>,
    /// What the tables above read. After them: fields drop in order.
    _tables: [Arc<[u8]>; 7],
    /// The Base that other Units may run too. It stays for as long as a frame walk may ask for it.
    _resident_base: Option<Arc<ResidentBase>>,
}

/// The slabs of every live Unit, and how many those are: a commit in a process without any takes no lock.
static LOADED: RwLock<Vec<Arc<Loaded>>> = RwLock::new(Vec::new());
static LOADED_N: AtomicUsize = AtomicUsize::new(0);

/// How many live Units run slabs.
#[cfg(test)]
pub(crate) fn live() -> usize { LOADED_N.load(Ordering::Acquire) }

/// 1: the next load fails once its code is sealed, just before anything names it. 2: it did.
#[cfg(test)]
pub(crate) static FAIL_LOAD: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// A Unit's hold on its slabs, in its code tables. They go with it.
pub(super) struct Hold(Arc<Loaded>);

impl Hold {
    fn new(l: Loaded) -> Self {
        let _kept = crate::zone_alloc::kept();
        let l = Arc::new(l);
        let mut all = LOADED.write().unwrap_or_else(|e| e.into_inner());
        all.push(l.clone());
        LOADED_N.store(all.len(), Ordering::Release);
        Self(l)
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut all = LOADED.write().unwrap_or_else(|e| e.into_inner());
        all.retain(|l| !Arc::ptr_eq(l, &self.0));
        LOADED_N.store(all.len(), Ordering::Release);
    }
}

impl std::ops::Deref for Hold {
    type Target = Loaded;
    fn deref(&self) -> &Loaded { &self.0 }
}

/// The slabs of a live Unit for which `is` holds.
fn loaded(is: impl Fn(&Loaded) -> bool) -> Option<Arc<Loaded>> {
    if LOADED_N.load(Ordering::Acquire) == 0 { return None; }
    LOADED.read().unwrap_or_else(|e| e.into_inner()).iter().find(|l| is(l)).cloned()
}

impl Loaded {
    /// The slab whose CODE holds `pc`, and its offset there.
    fn code_at(&self, pc: u64) -> Option<(&Placed, u32)> {
        self.slabs.iter().find(|s| s.code.contains(&pc)).map(|s| (s, (pc - s.code.start) as u32))
    }

    /// The body that holds `pc`: (start, length, slot).
    pub(super) fn entry_at(&self, pc: u64) -> Option<(u64, u32, u32)> {
        let (s, off) = self.code_at(pc)?;
        let e = s.pc_map.lookup_pc(off)?;
        Some((s.code.start + u64::from(e.code_off), e.len, word(s.owners, e.slot_id as usize)?))
    }

    /// The slot whose entry pad holds `pc`.
    pub(super) fn entry_pad_at(&self, pc: u64) -> Option<u32> {
        let (s, off) = self.code_at(pc)?;
        if s.kind != SlabKind::App { return None; }
        let next = |e: PcMapEntry| e.code_off > off;
        let (mut lo, mut hi) = (0, s.pc_map.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if next(s.pc_map.get(mid)?) { hi = mid } else { lo = mid + 1 }
        }
        let e = s.pc_map.get(lo).filter(|e| e.code_off - off <= ENTRY_LEAD + if self.far { FAR_STUB.len() as u32 } else { 0 })?;
        let slot = word(s.owners, e.slot_id as usize)?;
        (self.body(slot)? == s.code.start + u64::from(e.code_off)).then_some(slot)
    }

    /// The extent of the function whose frame holds `pc`: of a split body, the half it is in.
    pub(super) fn frame_range_at(&self, pc: u64) -> Option<Range<u64>> {
        let (s, off) = self.code_at(pc)?;
        let f = s.unwind.lookup(off)?;
        let start = s.code.start + u64::from(f.fn_start_off);
        Some(start..start + u64::from(f.fn_len))
    }

    /// The start of the function whose frame holds `pc`, and its unwind row for a call there.
    pub(super) fn frame_at(&self, pc: u64) -> Option<(u64, UnwindInfo)> {
        let (s, off) = self.code_at(pc)?;
        let f = s.unwind.lookup(off)?;
        let reg = |&slot: &u8| u32::from(slot) + match (ARCH, slot) {
            (SlabArch::X64, 0) => 3,
            (SlabArch::X64, _) => 11,
            (_, 0..10) => 19,
            _ => 0x108 - 10,
        };
        let ret = off + 1 - f.fn_start_off;
        let pads = f.site.and_then(|c| match c.action { Action::Cleanup(stub) => Some((c.call_off + c.call_len, stub)), _ => None });
        Some((s.code.start + u64::from(f.fn_start_off), UnwindInfo {
            saved: f.saved.iter().map(reg).collect(), pads: pads.into_iter().collect(), sp_off: f.fp_offset,
            staged: (f.staged_bytes != 0).then_some((ret, f.staged_bytes)).into_iter().collect(),
        }))
    }

    /// From the stack pointer that the call before `ret` leaves to its frame's frame pointer. None: no
    /// frame of a slab, or one without a record. Signal-safe.
    pub(super) fn frame_distance(&self, ret: u64) -> Option<u64> {
        let (s, off) = self.code_at(ret.wrapping_sub(1))?;
        let f = s.unwind.lookup(off)?;
        (!f.kind.frameless()).then(|| u64::from(f.fp_offset) + u64::from(f.staged_bytes))
    }

    /// The slab body of a slot of the Unit.
    fn body(&self, slot: u32) -> Option<u64> {
        let at = word(self.slots, slot as usize).filter(|&at| at != Launch::NONE)?;
        Some(self.slabs[usize::from(at & Launch::APP != 0)].code.start + u64::from(at & !Launch::APP))
    }

    /// The slab body of a slot and its length. Slots of equal bodies share one in Base, which has it
    /// under one of them. In App each has its own.
    pub(super) fn body_with_len(&self, slot: u32) -> Option<(u64, u32)> {
        let at = self.body(slot)?;
        let (_, len, owner) = self.entry_at(at).filter(|e| e.0 == at)?;
        (owner == slot || self.is_base(slot) && self.is_base(owner) && self.body(owner) == Some(at)).then_some((at, len))
    }

    /// The slot that slab code names by the address `at`: its entry pad, or its body in Base.
    fn named_by(&self, at: u64) -> Option<u32> {
        match self.entry_pad_at(at) {
            Some(slot) => (self.pad(slot) == Some(at)).then_some(slot),
            None => self.entry_at(at).filter(|e| e.0 == at).map(|e| e.2),
        }
    }

    /// Whether the slab body of a slot is in Base, whose calls go straight to it.
    pub(super) fn is_base(&self, slot: u32) -> bool {
        word(self.slots, slot as usize).is_some_and(|at| at & Launch::APP == 0)
    }

    /// The kind of the body at `at`. Before its adoption: of a linked image's.
    pub(super) fn kind_at(&self, at: u64) -> Option<CodeKind> {
        let (_, _, slot) = self.entry_at(at)?;
        let kind = self.kinds.get().map_or(0, |k| k[slot as usize].load(Ordering::Acquire));
        Some(if kind == 0 { CodeKind::new(tier::O3, origin::IMAGE) } else { CodeKind::unpack(kind) })
    }

    fn set_kind(&self, at: u64, kind: CodeKind) {
        let Some((_, _, slot)) = self.entry_at(at) else { return };
        let _kept = crate::zone_alloc::kept();
        self.kinds.get_or_init(|| (0..self.slots.len() / 4).map(|_| AtomicU16::new(0)).collect())[slot as usize].store(kind.pack(), Ordering::Release);
    }

    /// Whether physical slot `slot` runs its slab body without a record of it.
    fn unlogged(&self, u: &Unit, b: &Bridge, slot: u32) -> bool {
        b.physical(slot) == slot && b.installed(slot).is_none()
            && self.body(slot).is_some_and(|at| SlotWord::of(&u.slots, slot).load(Ordering::Acquire) == at)
    }

    /// What the pool states of the slab body of `slot`, checked as for a body it links. It reads the
    /// body's row and certificate, and none of its code: the operands that only relocations name
    /// (`Object::references`, `Links::symbols`) stay unknown.
    fn record<'a>(&self, b: &'a Bridge, d: &pool_demand::Demand, slot: u32) -> Result<SlabBody<'a>, pool_link::PoolLinkError> {
        use pool_link::PoolLinkError as Error;
        let bad = |what: &str| Error::Bridge(format!("slab body of slot {slot}: {what}"));
        let (code, len) = self.body_with_len(slot).ok_or_else(|| bad("no extent"))?;
        let fast = d.fast.as_ref().ok_or_else(|| bad("no page"))?;
        let row = fast.page.row(slot)?;
        if row.code_len != len { return Err(bad("another length")); }
        let entry = fast.page.function(&row)?;
        let proof = fast.page.verify(slot, row.sym, d.facts.as_ref())?;
        let mut links = pool_link::proof_links(b, proof.reads())?;
        // An edit asks for the storage that a layout or a vtable read names.
        let images = b.boot.storage.images.as_ref();
        let mut data = ImageRefs::default();
        for read in proof.reads() {
            match (read.kind, read.subject) {
                // (most layouts are of types, which have none)
                (ReadKind::Layout, Subject::Key(id)) => { let _ = data.bind(images, 0, id); }
                (ReadKind::VtableMaker, _) => links.makes.push(data.bind(images, 0, read.context)?),
                _ => {}
            }
        }
        for &id in fast.image_makers.get(&slot).into_iter().flatten() { links.makes.push(data.bind(images, 0, id)?); }
        links.makes.sort_unstable();
        links.makes.dedup();
        let mut object = Object::new(entry, proof, 0, links)?;
        object.data = data;
        object.linked_in_slab();
        let row = b.admit(slot, row.sym, Arc::new(object), d.facts.as_ref()).ok_or_else(|| bad("refused"))?;
        Ok(SlabBody { row, code, len })
    }

    /// Enters every slab body that a slot of `up` runs in the journal of `b`, where it stays what
    /// the slot runs. The workers read the records, and the owner takes them in short turns.
    ///
    /// # Safety
    /// `up` is the live Unit of these slabs and `b`. Not on the owner.
    unsafe fn adopt_metadata(&self, up: *mut Unit, b: &Arc<Bridge>, d: &pool_demand::Demand) -> Result<usize, String> {
        let _kept = crate::zone_alloc::kept();
        // SAFETY: the caller's. The slot table does not move.
        let u = unsafe { &*up };
        let todo: Vec<u32> = (0..(self.slots.len() / 4) as u32).filter(|&slot| self.unlogged(u, b, slot)).collect();
        for slots in todo.chunks(ADOPT) {
            let rows = pool_link::parallel_map(slots, crate::cache::image_workers(), |_, &slot| self.record(b, d, slot)).map_err(|e| format!("{e:?}"))?;
            for turn in rows.chunks(ADOPT_TURN) {
                for body in turn {
                    let kind = CodeKind::from_pool_tier(body.row.object().verdict(), origin::IMAGE).ok_or("a slab body of no tier")?;
                    self.set_kind(body.code, kind);
                    for &alias in b.aliases(body.row.id()) { if let Some(at) = self.body(alias) { self.set_kind(at, kind); } }
                }
                // (false: another thread has the publication for a moment)
                while !super::owner::call(super::owner::Class::Program, || {
                    // SAFETY: the owner has the live Unit for this turn.
                    Bridge::adopt_slab_group(unsafe { &mut *up }, turn, |slot| self.body(slot))
                })? { std::thread::yield_now(); }
            }
        }
        Ok(todo.len())
    }

    /// The entry pad of a slot of App.
    pub(super) fn pad(&self, slot: u32) -> Option<u64> {
        word(self.slots, slot as usize).filter(|&at| at != Launch::NONE && at & Launch::APP != 0)?;
        Some(self.body(slot)? - u64::from(ENTRY_LEAD))
    }

    /// Turns the pad of `slot` to `to`, by its `thunk` where the branch does not reach, and by the jump
    /// there right before the pad where neither does.
    fn turn(&self, slot: u32, thunk: u64, to: u64) {
        let (Some(pad), Some(body)) = (self.pad(slot), self.body(slot)) else { return };
        let to = if to == body { Some(heads::OPEN) } else { heads::jump(pad, to).or_else(|| heads::jump(pad, thunk))
            .or_else(|| self.far.then(|| heads::jump(pad, pad - FAR_STUB.len() as u64)).flatten()) };
        // (`load` refused slabs whose pads reach the thunks in no way)
        let Some(to) = to else { return };
        // SAFETY: a pad's first word is an aligned word of published code in the live Unit's band,
        // one instruction in either state. The no-op and the branch may replace each other while
        // cores run them.
        unsafe { if heads::read(pad) != to { heads::patch(pad, to); } }
    }
}

/// Keeps the slab entry pad of the slot whose thunk is `thunk` at the slot's target. The caller
/// holds the slot's claim and has published `to`. A rollback commits the earlier body, which gives
/// the pad its earlier branch.
pub(super) fn follow(slot: u32, thunk: u64, to: u64) {
    let (seg, i) = SlotTable::locate(slot);
    let Some(l) = loaded(|l| l.thunks[seg] != 0 && l.thunks[seg] + (i * THUNK_SIZE) as u64 == thunk) else { return };
    if l.pad(slot).is_none() { return; }
    // A thread that takes the branch has not synchronised with whoever wrote `to`: only code
    // sealed for all of them, or that they all synchronise for now, is a branch away. A stub is
    // the thunk's to reach.
    let near = l.stubs[seg] + (i * STUB_SIZE) as u64 != to
        && (os::mem::sealed_code(to) || os::mem::seal_kind() == os::mem::Seal::Cores && os::mem::sync_cores().is_ok());
    l.turn(slot, thunk, if near { to } else { thunk });
}

/// Whether `at` is in a loaded slab, whose bodies have no owner before their pads.
pub(super) fn holds(at: u64) -> bool {
    loaded(|l| l.code_at(at).is_some()).is_some()
}

// ------------------------------------------------------------ Base, once for the Units that share it

/// A span of code that belongs to no one Unit: its start (0: none), its end, and where its CODE ends.
struct ResidentRange([AtomicU64; 3]);

impl ResidentRange {
    const EMPTY: Self = Self([const { AtomicU64::new(0) }; 3]);
    /// A start that is being written: no address is past it.
    const TAKEN: u64 = u64::MAX;

    /// The end of the span and of its CODE, if it holds `pc`. The start is read on both sides of the
    /// others: no reservation gets the addresses of one that is gone, so the same start is the same span.
    fn holding(&self, pc: u64) -> Option<[u64; 2]> {
        let [start, end, code] = &self.0;
        let from = start.load(Ordering::Acquire);
        if from == 0 || pc < from { return None; }
        let ends = [end, code].map(|e| e.load(Ordering::Acquire));
        (pc < ends[0] && start.load(Ordering::Acquire) == from).then_some(ends)
    }
}

/// How many shared Bases can be live at once: more than there are sealed bands for. Past it a Unit has its own.
const RESIDENT_CAP: usize = 128;
/// Read by fault handlers, so by atomic loads alone.
static RESIDENT_RANGES: [ResidentRange; RESIDENT_CAP] = [const { ResidentRange::EMPTY }; RESIDENT_CAP];
/// How many of them were ever in use at once. 0: a lookup is over.
static RESIDENT_RANGES_N: AtomicUsize = AtomicUsize::new(0);

/// A [`ResidentRange`] in use, by its place. It is given back when this drops, and by nothing else: a
/// run's end leaves the table alone, which the other runs' threads read.
struct RangeHold(usize);

impl RangeHold {
    fn publish(start: u64, end: u64, code: u64) -> Option<Self> {
        let i = RESIDENT_RANGES.iter().position(|r| r.0[0].compare_exchange(0, ResidentRange::TAKEN, Ordering::AcqRel, Ordering::Relaxed).is_ok())?;
        let [from, to, code_end] = &RESIDENT_RANGES[i].0;
        code_end.store(code, Ordering::Release);
        to.store(end, Ordering::Release);
        from.store(start, Ordering::Release);
        RESIDENT_RANGES_N.fetch_max(i + 1, Ordering::AcqRel);
        Some(Self(i))
    }
}

impl Drop for RangeHold {
    fn drop(&mut self) { RESIDENT_RANGES[self.0].0[0].store(0, Ordering::Release); }
}

/// The ends of the shared span that holds `pc`. Signal-safe.
fn resident_at(pc: u64) -> Option<[u64; 2]> {
    let glue = SHARED_GLUE.get().filter(|g| (g.code.base()..g.end).contains(&pc));
    if let Some(g) = glue { return Some([g.end; 2]); }
    RESIDENT_RANGES[..RESIDENT_RANGES_N.load(Ordering::Acquire)].iter().find_map(|r| r.holding(pc))
}

/// Whether `pc` is in the code of a Base that Units share, or in the glue it calls: code of this runtime
/// in no Unit's code memory. Not the constants and addresses that Base has beside it. Signal-safe.
pub(crate) fn in_resident_code(pc: u64) -> bool { resident_at(pc).is_some_and(|[_, code]| pc < code) }

/// Whether any Units share code now, or did.
pub(crate) fn shares_code() -> bool { RESIDENT_RANGES_N.load(Ordering::Acquire) != 0 }

/// The runtime's entries that Base calls, which a Unit has in its own code memory. They name nothing
/// of a Unit, so one copy of them serves every shared Base: each binds to the same addresses then.
struct SharedSlabGlue {
    /// In the order of [`SharedSlabGlue::of_unit`].
    at: [u64; 6],
    /// The thread-local key `tls_slow` was made for, and that entry's length.
    tls_key: u64,
    tls_len: u32,
    end: u64,
    code: os::mem::CodeReservation,
}

/// Empty: no launch had room for it yet, and each Unit has its own Base.
static SHARED_GLUE: OnceLock<SharedSlabGlue> = OnceLock::new();

impl SharedSlabGlue {
    const TLS_SLOW: usize = 5;

    /// The same entries of `u`.
    fn of_unit(u: &Unit) -> [u64; 6] { [u.rt.panic_site, u.rt.panic_bounds, u.rt.panic_impl, u.rt.resume, u.rt.land, u.env.tls_slow] }

    /// The glue for slabs that read their thread's block as `u` does.
    fn get(u: &Unit) -> Option<&'static Self> {
        static MAKING: Mutex<()> = Mutex::new(());
        if SHARED_GLUE.get().is_none() {
            let _one = MAKING.lock().unwrap_or_else(|e| e.into_inner());
            // (no room now may be room for the next launch: only what was made stays)
            if SHARED_GLUE.get().is_none() { let _ = SHARED_GLUE.set(Self::new(u.env.tls_key)?); }
        }
        SHARED_GLUE.get().filter(|g| g.tls_key == u.env.tls_key)
    }

    fn new(tls_key: u64) -> Option<Self> {
        use super::{host_calls::{rt_panic_bounds, rt_panic_impl, rt_panic_site}, runtime::rt_tls_block, unwind::{panic_tramp, rt_resume_unwind}};
        let entries = [panic_tramp(rt_panic_site as *const () as usize as u64), panic_tramp(rt_panic_bounds as *const () as usize as u64),
            panic_tramp(rt_panic_impl as *const () as usize as u64), panic_tramp(rt_resume_unwind as *const () as usize as u64),
            super::x64::land(), super::x64::tls_slow(rt_tls_block as *const () as usize as u64, tls_key)];
        let mut at = [0; 6];
        let mut len = 0u64;
        for (at, code) in at.iter_mut().zip(&entries) {
            *at = len;
            len = (len + code.len() as u64).next_multiple_of(16);
        }
        let size = len.next_multiple_of(os::mem::page_size()) as usize;
        let code = os::mem::try_reserve_spare_band(size)?;
        let base = code.base();
        let out = Target { rw: os::mem::code_alias(base, size), len: size };
        // SAFETY: the reservation is this call's alone and nothing names it yet. Its pages are sealed
        // once, whole.
        unsafe {
            for (at, code) in at.iter().zip(&entries) { out.put(*at as usize, code); }
            os::mem::seal_and_sync_code_pages(base, size).ok()?;
        }
        os::mem::release_rw_alias_whole(base, size);
        Some(Self { at: at.map(|at| base + at), tls_key, tls_len: entries[Self::TLS_SLOW].len() as u32, end: base + len, code })
    }

    /// `word`, or the shared one of the entry of `u` that it is.
    fn shared(&self, u: &Unit, word: u64) -> u64 {
        Self::of_unit(u).iter().position(|&at| at == word).map_or(word, |i| self.at[i])
    }
}

/// What makes two launches' Bases one and the same code: the slab, the addresses it is bound to, and
/// what this process puts in it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BaseKey { slab_key: Id, bound_iat_digest: Id, tls_key: u64, page_size: u64 }

/// A Base slab in code memory of its own, for every live Unit that binds it alike. Nothing writes it
/// once it is sealed: an edit of Base is a restart ([`in_base`]).
pub(super) struct ResidentBase {
    key: BaseKey,
    /// (the order of the fields: no lookup finds the span once its memory goes)
    range: Option<RangeHold>,
    code: os::mem::CodeReservation,
}

impl Drop for ResidentBase {
    fn drop(&mut self) {
        self.range = None;
        let me: *const Self = self;
        let _kept = crate::zone_alloc::kept();
        residents().retain(|(_, e)| !matches!(e, ResidentEntry::Live(w) if w.as_ptr() == me));
        // (then its memory: `code`)
    }
}

/// What a launch waits for that wants the Base another one is writing. None: there is none yet.
type Writing = (Mutex<Option<Option<Weak<ResidentBase>>>>, Condvar);

enum ResidentEntry { Loading(Arc<Writing>), Live(Weak<ResidentBase>) }

/// The shared Bases, a few at most. It keeps none of them: the Units do ([`Loaded`]).
static RESIDENT_BASE_SLABS: Mutex<Vec<(BaseKey, ResidentEntry)>> = Mutex::new(Vec::new());

fn residents() -> std::sync::MutexGuard<'static, Vec<(BaseKey, ResidentEntry)>> { RESIDENT_BASE_SLABS.lock().unwrap_or_else(|e| e.into_inner()) }

/// How many shared Bases are live, and how many were written so far.
#[cfg(test)]
pub(crate) fn resident_base_count() -> usize { residents().len() }
#[cfg(test)]
pub(crate) static RESIDENT_BASE_LOADS: AtomicUsize = AtomicUsize::new(0);
/// The next shared Base goes above the Unit that writes it, whatever the system would do.
#[cfg(test)]
pub(crate) static BASE_ABOVE: AtomicBool = AtomicBool::new(false);

/// How many constants that the launch of `out` names are in a shared Base above all memory of its Unit.
/// Each object of the image must be what its row says: a constant there, a static in its domain's block.
#[cfg(test)]
pub(crate) fn constants_in_base_above(out: &super::pool_link::PoolLinkOutcome) -> usize {
    let tables = out.unit.code.read().unwrap();
    let base = tables.slab.as_ref().unwrap().0._resident_base.as_ref().expect("a shared Base");
    let span = base.code.base()..base.code.base() + base.code.code_len() as u64;
    assert!(span.start >= out.unit.data_end, "{span:x?}, {:x}", out.unit.data_end);
    let storage = &out.unit.hydrate.pool_bridge().unwrap().boot.storage;
    let images = storage.images.as_ref().unwrap();
    let (mut constants, mut statics) = (0, 0);
    for (domain, id, image) in images.images() {
        let (writable, placed) = images.placed(0, id).unwrap();
        assert_eq!((writable, placed.address), (domain.is_some(), image.address));
        assert_eq!(writable, out.unit.in_rw(image.address, 1), "{:x}", image.address);
        statics += usize::from(writable);
        constants += usize::from(span.contains(&image.address) && storage.ro_addrs.contains(&image.address));
    }
    assert!(statics > 0);
    constants
}

/// A launch's claim to write the Base of `key`. Its end, a panic's too, tells those that wait.
struct Claim { key: BaseKey, writing: Arc<Writing>, made: Option<Weak<ResidentBase>> }

impl Drop for Claim {
    fn drop(&mut self) {
        let made = self.made.take();
        {
            let mut all = residents();
            if let Some(i) = all.iter().position(|(_, e)| matches!(e, ResidentEntry::Loading(w) if Arc::ptr_eq(w, &self.writing))) {
                match &made {
                    Some(made) => all[i].1 = ResidentEntry::Live(made.clone()),
                    None => { all.swap_remove(i); }
                }
            }
        }
        *self.writing.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(made);
        self.writing.1.notify_all();
    }
}

/// The live Base of `key`, or the one that `write` makes. Launches that want it meanwhile wait for
/// that one. None: it could not be made, and the launch has a Base of its own.
fn resident_base(key: BaseKey, write: impl FnOnce() -> Option<ResidentBase>) -> Option<Arc<ResidentBase>> {
    let _kept = crate::zone_alloc::kept();
    let mut claim = loop {
        let writing = {
            let mut all = residents();
            let at = all.iter().position(|(k, _)| *k == key);
            let live = match at.map(|i| &all[i].1) {
                Some(ResidentEntry::Loading(writing)) => Some(Err(writing.clone())),
                Some(ResidentEntry::Live(base)) => base.upgrade().map(Ok),
                None => None,
            };
            match live {
                Some(Ok(base)) => return Some(base),
                Some(Err(writing)) => writing,
                None => {
                    // (one whose last Unit goes just now takes only its own entry with it)
                    let writing = Arc::new(Writing::default());
                    let entry = (key, ResidentEntry::Loading(writing.clone()));
                    match at { Some(i) => all[i] = entry, None => all.push(entry) }
                    break Claim { key, writing, made: None };
                }
            }
        };
        let mut made = writing.0.lock().unwrap_or_else(|e| e.into_inner());
        while made.is_none() { made = writing.1.wait(made).unwrap_or_else(|e| e.into_inner()); }
        match made.as_ref().and_then(Option::as_ref).map(Weak::upgrade) {
            Some(Some(base)) => return Some(base),
            // It was made, and its Units are gone already.
            Some(None) => continue,
            None => return None,
        }
    };
    let base = Arc::new(write()?);
    debug_assert!(base.key == claim.key);
    claim.made = Some(Arc::downgrade(&base));
    drop(claim);
    #[cfg(test)]
    RESIDENT_BASE_LOADS.fetch_add(1, Ordering::Relaxed);
    Some(base)
}

// ------------------------------------------------------------ the load

/// The addresses slab code is linked for in one launch.
pub(super) struct Binding<'a> {
    /// What the launch bound a symbol to.
    pub value: &'a dyn Fn(&Id) -> Option<u64>,
    pub workers: usize,
}

/// The writable view of a slab's place in the band.
#[derive(Clone, Copy)]
struct Target { rw: u64, len: usize }

impl Target {
    /// Writes `bytes` at `off`.
    ///
    /// # Safety
    /// The span is the caller's alone, unpublished and writable at `rw`, and no other thread writes
    /// this part of it.
    unsafe fn put(self, off: usize, bytes: &[u8]) {
        assert!(off.checked_add(bytes.len()).is_some_and(|end| end <= self.len), "slab extent");
        // SAFETY: in bounds by the check, and the caller's to write. The source is a file's mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (self.rw as *mut u8).add(off), bytes.len()) }
    }
}

/// The instruction or word at `at` of a slab's CODE that holds the thread-local key `old`, with `key`
/// in its place. None: it holds something else, or cannot hold `key`.
fn rekey(code: &[u8], at: usize, old: u64, key: Key) -> Option<([u8; 8], usize)> {
    let code = code.get(at..)?;
    let mut out = [0; 8];
    let len = match key {
        Key::Arm64ByteOffset(key) => {
            // ldr xt, [xn, #key]
            let field = |k: u64| (k % 8 == 0 && k >> 3 <= 0xfff).then_some((k as u32 >> 3) << 10);
            let w = u32::from_le_bytes(*code.first_chunk()?);
            if at % 4 != 0 || w & 0xffff_fc00 != 0xf940_0000 | field(old)? { return None; }
            out[..4].copy_from_slice(&(w & !(0xfff << 10) | field(key)?).to_le_bytes());
            4
        }
        Key::X64Disp(key) => {
            if i32::from_le_bytes(*code.first_chunk()?) != old as i32 { return None; }
            out[..4].copy_from_slice(&key.to_le_bytes());
            4
        }
        Key::Pooled(key) => {
            if u64::from_le_bytes(*code.first_chunk()?) != old { return None; }
            out = key.to_le_bytes();
            8
        }
    };
    Some((out, len))
}

/// Splits `0..n` into pieces of `size` for up to `workers` threads.
fn pieces(n: usize, size: usize, workers: usize, run: impl Fn(Range<usize>) + Sync) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || loop {
        let at = next.fetch_add(size, Ordering::Relaxed);
        if at >= n { break; }
        run(at..n.min(at + size));
    };
    crate::pool::scope(|scope| {
        for _ in 1..workers.min(n.div_ceil(size)) { scope.spawn(work); }
        work();
    });
}

/// Where the CODE of Base is.
enum BasePlace {
    /// Not known before its imports are: until then it has no address.
    Open,
    /// In the Unit's band, as App is.
    Own,
    Shared(Arc<ResidentBase>),
}

/// The slabs' places, and the threads that write them there. Their IATs are the launch's to write
/// once it has bound its symbols.
struct Band {
    base: BasePlace,
    /// App is written without Base's addresses, which were not known.
    unnamed: bool,
    /// Where each slab's CODE is, and where the start of its file would be.
    starts: [u64; 2],
    bases: [u64; 2],
    /// The layout of each slab from its CODE on.
    parts: [Parts; 2],
    page: u64,
    /// Where App's CODE and each IAT are written.
    app: Target,
    iats: [Target; 2],
    copy: [Option<std::thread::JoinHandle<Result<(), String>>>; 2],
}

/// A slab's CODE, RODATA and IAT, which keep their distances: code reaches the other two from its pc.
#[derive(Clone, Copy, Default)]
struct Parts {
    /// Of CODE in the file.
    from: u64,
    /// From CODE on.
    rodata: usize,
    iat: usize,
    /// Of all three, in whole pages.
    len: u64,
}

impl Parts {
    fn of(v: &SlabView<'_>, page: u64) -> Result<Self, String> {
        let part = |s| v.segment(s).map_err(|e| e.to_string());
        let (code, rodata, iat) = (part(SlabSegment::Code)?.off, part(SlabSegment::Rodata)?.off, part(SlabSegment::IatGot)?);
        // (CODE turns executable by itself, in this system's pages)
        if (rodata - code) % os::mem::page_size() != 0 { return Err("they are for smaller pages".into()); }
        Ok(Self { from: code, rodata: (rodata - code) as usize, iat: (iat.off - code) as usize, len: (iat.off + iat.len - code).next_multiple_of(page) })
    }

    /// The writable view of the slab whose CODE is at `at`.
    fn view(&self, at: u64) -> Target { Target { rw: os::mem::code_alias(at, self.len as usize), len: self.len as usize } }

    fn iat(&self, view: Target) -> Target { Target { rw: view.rw + self.iat as u64, len: view.len - self.iat } }

    /// Publishes the slab `v` at `at`.
    ///
    /// # Safety
    /// Whole pages of a sealed band, written by this load alone, which is done with them.
    unsafe fn seal(&self, v: &SlabView<'_>, at: u64) -> Result<(), os::mem::CodeMemError> {
        let (len, code) = (self.len as usize, v.code.len().next_multiple_of(os::mem::page_size() as usize));
        // SAFETY: the caller's. Constants and the IAT are on pages of their own after CODE's (`of`),
        // and stay out of reach of a jump.
        unsafe {
            if len > self.rodata { os::mem::seal_data_pages(at + self.rodata as u64, len - self.rodata)?; }
            if code != 0 { os::mem::seal_and_sync_code_pages(at, code)?; }
        }
        Ok(())
    }
}

/// Writes the addresses in a slab's CODE and RODATA, those of the kinds that `base_of` knows.
///
/// # Safety
/// `view` is this load's alone, and holds the slab.
unsafe fn write_fixups(v: &SlabView<'static>, parts: Parts, view: Target, workers: usize, base_of: impl Fn(FixupKind) -> Option<u64> + Sync) {
    for (segment, rows) in [(0, v.base_relocs), (parts.rodata, v.vtable_fixups)] {
        pieces(rows.len(), 4096, workers, |r| for i in r {
            let Some((f, from)) = rows.get(i).and_then(|f| Some((f, base_of(f.kind)?))) else { continue };
            // SAFETY: the caller's. The words are disjoint: `parse` checked that they ascend and lie in
            // their segment.
            unsafe { view.put(segment + f.off as usize, &from.wrapping_add(f.target_off.into()).to_le_bytes()) }
        });
    }
}

/// Writes CODE and RODATA of a slab for its place, all but its IAT. `sites`: where CODE has the
/// thread-local key, which is `key` here.
///
/// # Safety
/// `view` is this load's alone, and nothing names it yet.
unsafe fn write_slab(v: &SlabView<'static>, parts: Parts, view: Target, sites: &[u8], key: Key, workers: usize, base_of: impl Fn(FixupKind) -> Option<u64> + Sync) -> Result<(), String> {
    for (off, bytes) in [(0, v.code), (parts.rodata, v.rodata)] {
        // SAFETY: the caller's, and the pieces are disjoint.
        pieces(bytes.len(), PIECE, workers, |r| unsafe { view.put(off + r.start, &bytes[r]) });
    }
    // SAFETY: the caller's.
    unsafe { write_fixups(v, parts, view, workers, base_of); }
    // The process that built them may have had another key.
    if v.tls.key == key_word(key) { return Ok(()); }
    let (sites, whole) = (sites.as_chunks::<4>().0, AtomicBool::new(true));
    let (at, width) = (|site: &[u8; 4]| u64::from(u32::from_le_bytes(*site)), u64::from(key_width(key)));
    if !sites.is_sorted_by(|a, b| at(a) + width <= at(b)) || sites.last().is_some_and(|last| at(last) + width > v.code.len() as u64) {
        WANTED.store(true, Ordering::Release);
        return Err("a launch record with bad thread-local keys".into());
    }
    pieces(sites.len(), 4096, workers, |r| for site in &sites[r] {
        let at = u32::from_le_bytes(*site) as usize;
        match rekey(v.code, at, v.tls.key, key) {
            // SAFETY: as for the copy, which is done. The places are apart, by the check above.
            Some((bytes, len)) => unsafe { view.put(at, &bytes[..len]) },
            None => whole.store(false, Ordering::Relaxed),
        }
    });
    if !whole.into_inner() {
        WANTED.store(true, Ordering::Release);
        return Err("the thread-local key is another, and not where their record has it".into());
    }
    Ok(())
}

/// A thread-local key as a slab's head has it.
fn key_word(key: Key) -> u64 { match key { Key::Pooled(k) | Key::Arm64ByteOffset(k) => k, Key::X64Disp(d) => i64::from(d) as u64 } }

/// Takes `len` bytes of a sealed band of the private Unit `u`. `far`: App's pads can do without a
/// branch to the thunks. `after`: what may follow in the same band, wherever a branch reaches.
fn take_band(u: &Unit, len: u64, page: u64, far: bool, after: u64) -> Result<u64, String> {
    // What the first band has no room for goes on the other side of the thunks, and where it is
    // too large for a branch's reach there, as far as it takes if App's pads can do without.
    let take = |to| {
        let code_mem::PoolTarget::Window { next, end, used, .. } = to else { return None };
        code_mem::try_bump(next, len, page, end).inspect(|_| { used.fetch_add(len, Ordering::Relaxed); })
    };
    if let Some(at) = u.sealed_window().and_then(take) { return Ok(at); }
    // The slots' code comes after this. What all their thunks go through has to be near them,
    // so it takes its room before the slabs take theirs. (`upper_window` refuses these too)
    if u.sealed_end == 0 || !u.slots.has_seg(0) || u.code_ended.load(Ordering::Acquire) { return Err("no sealed band here".into()); }
    u.fill_pool_slots(0, 1, &relax_pool_wire::NeverCancel)?;
    #[cfg(all(test, unix, not(relax)))]
    if slab_build::tests::FAR_STUBS.load(Ordering::Relaxed) { tests::fill_what_the_thunks_reach(u); }
    // (the first to take of that band settles its size)
    let upper = |size| u.upper_window(size, page).and_then(take)
        .or_else(|| if far || size > len { u.upper_window_past_reach(size, page).and_then(take) } else { None });
    upper(len + after).or_else(|| if after != 0 { upper(len) } else { None })
        .ok_or_else(|| format!("no sealed band with room for {} KB", len >> 10))
}

impl Band {
    fn join(&mut self) -> Result<(), String> {
        let join = |job: std::thread::JoinHandle<_>| job.join().unwrap_or_else(|_| Err("copying them panicked".into()));
        // (both, whatever the first says)
        let [base, app] = self.copy.each_mut().map(|job| job.take().map_or(Ok(()), join));
        base.and(app)
    }
}

impl Drop for Band {
    /// The Unit's band outlives the thread that writes it.
    fn drop(&mut self) { let _ = self.join(); }
}

impl Files {
    /// The values of the IAT words of slab `k`. `glue`: the runtime's entries are those, and not the
    /// Unit's own.
    fn imports(&self, k: usize, bases: [u64; 2], u: &Unit, n: usize, value: &dyn Fn(&Id) -> Option<u64>, glue: Option<&SharedSlabGlue>) -> Result<Vec<u8>, String> {
        let v = &self.slabs[k];
        let mut out = Vec::with_capacity(v.iat.len() * 8);
        for (i, row) in v.iat.iter().zip(self.launch.imports[k].chunks_exact(Launch::IMPORT)) {
            let sym = Id(row[4..].try_into().unwrap());
            let word = match word(row, 0).and_then(Bound::of) {
                Some(Bound::Address) => Some(bases[if i.kind == IatKind::BaseAddr { 0 } else { k }].wrapping_add(i.sym_hash)),
                Some(Bound::Symbol) => value(&sym),
                Some(Bound::Slot) => word(row, 1).filter(|&s| (s as usize) < n).map(|s| u.slots.callable(s)),
                Some(Bound::Resume) => Some(u.env.resume),
                Some(Bound::TlsSlow) => Some(u.env.tls_slow),
                None => None,
            };
            let word = word.ok_or_else(|| format!("import {} has no address here", v.import_name(&i).unwrap_or("of a slab")))?;
            let word = if let (Some(glue), false) = (glue, i.kind == IatKind::SelfAddr) { glue.shared(u, word) } else { word };
            out.extend(word.to_le_bytes());
        }
        Ok(out)
    }

    /// The App slots by their slot numbers, with [`Launch::slots`]' word.
    fn app_slot(&self, slot: usize) -> Option<u32> {
        word(self.launch.slots, slot).filter(|&at| at != Launch::NONE && at & Launch::APP != 0)
    }

    /// Whether App was built for a place where its pads do not reach the thunks. (All pads or none.)
    fn has_far_stubs(&self) -> bool {
        (0..self.launch.slots.len() / 4).find_map(|slot| self.app_slot(slot)).is_some_and(|at| far_stub(self.slabs[1].code, at).is_some())
    }

    /// Writes the jump before each of App's pads to its slot's thunk. False: a pad has no room for one.
    ///
    /// # Safety
    /// `app` is the writable view of App's unpublished CODE at `start`, which this load alone writes.
    unsafe fn write_far_stubs(&self, app: Target, start: u64, thunk: impl Fn(u32) -> u64 + Sync, workers: usize) -> bool {
        let whole = AtomicBool::new(true);
        pieces(self.launch.slots.len() / 4, 4096, workers, |r| for slot in r {
            let Some(at) = self.app_slot(slot) else { continue };
            match far_stub(self.slabs[1].code, at).and_then(|stub| Some((stub, far_jump(start + stub as u64, thunk(slot as u32))?))) {
                // SAFETY: the caller's. `check` saw that the stubs are disjoint.
                Some((stub, jump)) => unsafe { app.put(stub, &jump) },
                None => whole.store(false, Ordering::Relaxed),
            }
        });
        whole.into_inner()
    }

    /// Whether other Units may run this Base too, as far as the slab tells. An empty one is not worth
    /// pages of its own, and a slot is its Unit's.
    fn can_share_base(&self) -> bool {
        let slot = |row: &[u8]| word(row, 0).and_then(Bound::of) == Some(Bound::Slot);
        !self.slabs[0].code.is_empty() && os::mem::seal_kind() != os::mem::Seal::None && !self.launch.imports[0].chunks_exact(Launch::IMPORT).any(slot)
    }

    /// Takes a place in the band of the private Unit `u` and starts writing the slabs there, beside
    /// the launch. A Base that can be shared waits for its imports ([`Files::resolve`]).
    fn start(&mut self, u: &Unit, tls_key: Key, workers: usize) -> Result<(), String> {
        (self.tls_key, self.workers) = (tls_key, workers);
        let page = os::mem::page_size().max(u64::from(self.slabs[0].page_size)).max(u64::from(self.slabs[1].page_size));
        let parts = [Parts::of(&self.slabs[0], page)?, Parts::of(&self.slabs[1], page)?];
        let open = self.can_share_base();
        #[cfg(test)]
        if slab_build::tests::FAR_STUBS.load(Ordering::Relaxed) { u.sealed_next.store(u.sealed_end, Ordering::Release); }
        let own = if open { 0 } else { parts[0].len };
        let at = take_band(u, own + parts[1].len, page, self.has_far_stubs(), parts[0].len - own)?;
        let app = parts[1].view(at + own);
        let none = Target { rw: 0, len: 0 };
        let mut band = Band { base: BasePlace::Open, unnamed: open, starts: [0, at + own], bases: [0, (at + own).wrapping_sub(parts[1].from)], parts, page, app,
            iats: [none, parts[1].iat(app)], copy: [None, None] };
        if !open { self.start_base(&mut band, at)?; }
        let (v, sites, bases, parts) = (self.slabs[1].clone(), self.launch.tls_keys[1], band.bases, parts[1]);
        // SAFETY: `take_band` gave this load the span, which nothing names yet. It stays mapped: `Band`
        // joins the thread.
        let copy = move || unsafe { write_slab(&v, parts, app, sites, tls_key, workers, |kind| match kind {
            FixupKind::BaseAddr => (!open).then_some(bases[0]),
            _ => Some(bases[1]),
        }) };
        band.copy[1] = Some(Self::spawn(copy)?);
        self.band = Some(band);
        Ok(())
    }

    /// Starts writing a Base of this Unit's own at `at` of its band.
    fn start_base(&self, band: &mut Band, at: u64) -> Result<(), String> {
        let parts = band.parts[0];
        let (view, base) = (parts.view(at), at.wrapping_sub(parts.from));
        let (v, sites, key, workers) = (self.slabs[0].clone(), self.launch.tls_keys[0], self.tls_key, self.workers);
        // SAFETY: as in `start`.
        band.copy[0] = Some(Self::spawn(move || unsafe { write_slab(&v, parts, view, sites, key, workers, |_| Some(base)) })?);
        (band.base, band.starts[0], band.bases[0], band.iats[0]) = (BasePlace::Own, at, base, parts.iat(view));
        Ok(())
    }

    fn spawn(copy: impl FnOnce() -> Result<(), String> + Send + 'static) -> Result<std::thread::JoinHandle<Result<(), String>>, String> {
        crate::run_threads::spawn("relax-slab-copy", copy).map_err(|e| format!("no thread to copy them: {e}"))
    }

    /// Gives Base its place, if it has none yet, and every import its address.
    fn resolve(&mut self, u: &Unit, n: usize, value: &dyn Fn(&Id) -> Option<u64>) -> Result<(), String> {
        let mut band = self.band.take().ok_or("they are not in the band")?;
        if matches!(band.base, BasePlace::Open) {
            match self.share_base(&band, u, n, value)? {
                Some(base) => {
                    band.starts[0] = base.code.base();
                    band.bases[0] = band.starts[0].wrapping_sub(band.parts[0].from);
                    band.base = BasePlace::Shared(base);
                }
                None => {
                    // (no branch goes from Base to the thunks, or from App to Base)
                    let at = take_band(u, band.parts[0].len, band.page, true, 0)?;
                    self.start_base(&mut band, at)?;
                }
            }
        }
        let glue = if let BasePlace::Shared(_) = band.base { SharedSlabGlue::get(u) } else { None };
        self.iats = Some([self.imports(0, band.bases, u, n, value, glue)?, self.imports(1, band.bases, u, n, value, None)?]);
        self.band = Some(band);
        Ok(())
    }

    /// The Base that every Unit which binds it as `u` does runs. None: `u` needs one of its own.
    fn share_base(&self, band: &Band, u: &Unit, n: usize, value: &dyn Fn(&Id) -> Option<u64>) -> Result<Option<Arc<ResidentBase>>, String> {
        let (v, parts, page) = (&self.slabs[0], band.parts[0], band.page);
        let Some(glue) = SharedSlabGlue::get(u) else { return Ok(None) };
        // (before Base has a place its own addresses are offsets, alike in every launch)
        let words = self.imports(0, [0; 2], u, n, value, Some(glue))?;
        let unit = u.exec_base..u.rw_end + (crate::syms::SYM_CAP * 8) as u64;
        let mut bound = Vec::with_capacity(v.iat.len() * 20);
        for (((i, row), word_at), at) in v.iat.iter().zip(self.launch.imports[0].chunks_exact(Launch::IMPORT)).zip(words.as_chunks::<8>().0).zip(0u32..) {
            let tag = word(row, 0).unwrap_or(u32::MAX);
            // What lies in this Unit's memory goes with it.
            if tag != Bound::Address as u32 && unit.contains(&u64::from_le_bytes(*word_at)) { return Ok(None); }
            for field in [at, i.kind as u32, tag] { bound.extend(field.to_le_bytes()); }
            bound.extend(word_at);
        }
        let key = BaseKey { slab_key: v.slab_key, bound_iat_digest: crate::cache::pool_pack::digest(&bound), tls_key: key_word(self.tls_key), page_size: page };
        let mut failed = None;
        let base = resident_base(key, || {
            #[cfg(not(test))]
            let code = os::mem::try_reserve_spare_band(parts.len as usize)?;
            #[cfg(test)]
            let code = if BASE_ABOVE.load(Ordering::Relaxed) { os::mem::try_reserve_band_above(unit.end, parts.len as usize)? } else { os::mem::try_reserve_spare_band(parts.len as usize)? };
            let at = code.base();
            let (view, base) = (parts.view(at), at.wrapping_sub(parts.from));
            // SAFETY: the reservation is this call's alone, and nothing names it before it is sealed.
            let written = unsafe { write_slab(v, parts, view, self.launch.tls_keys[0], self.tls_key, self.workers, |_| Some(base)) }
                .and_then(|()| self.imports(0, [base; 2], u, n, value, Some(glue)));
            let words = written.map_err(|e| failed = Some(e)).ok()?;
            // SAFETY: as above.
            unsafe {
                parts.iat(view).put(0, &words);
                parts.seal(v, at).ok()?;
            }
            os::mem::release_rw_alias_whole(at, parts.len as usize);
            Some(ResidentBase { key, range: Some(RangeHold::publish(at, at + parts.len, at + v.code.len() as u64)?), code })
        });
        // (a slab that is no good is none in the Unit's band either)
        failed.map_or(Ok(base), Err)
    }

    /// How App's entry pads reach the thunks of the `n` slots of `u`, which have their places, from
    /// anywhere in App: by a branch (false), or by the jump that its slab has room for (true).
    fn far(&self, u: &Unit, n: usize) -> Result<bool, String> {
        if self.launch.slots.len() != n * 4 || n == 0 { return Err("the launch has other slots".into()); }
        let app = self.band.as_ref().ok_or("they are not in the band")?.starts[1];
        let (code, thunks) = (app..app + self.slabs[1].code.len() as u64, [0, n as u32 - 1].map(|slot| u.slots.thunk(slot)));
        if reaches(code.clone(), thunks, |p, t| heads::jump(p, t).is_some()) { return Ok(false); }
        if self.has_far_stubs() && reaches(code, thunks, |p, t| far_jump(p, t).is_some()) { return Ok(true); }
        Err("the thunks are out of a branch's reach".into())
    }

    /// Finds the address of every import before the launch of an archive, of `n` slots, has data. A
    /// launch whose data is in the slabs cannot go back to its bodies in the archive.
    pub(super) fn bind(&mut self, u: &Unit, n: usize, value: &dyn Fn(&Id) -> Option<u64>) -> Result<(), String> {
        self.far(u, n)?;
        // (thunks that mark their slot have no head for `load` to go through)
        if crate::harness::live::enabled() && !u.aux { return Err("this run watches every call of a slot".into()); }
        self.resolve(u, n, value)
    }

    /// How many data rows of an archive the record places.
    pub(super) fn objects(&self) -> usize { self.launch.objects.len() / 4 }

    /// The address of the object of data row `i`, None: no slab has it. An error: it does not fit there,
    /// or shares its bytes with a static that is in `taken` already.
    pub(super) fn object_at(&self, u: &Unit, i: usize, row: &FastDataMap, taken: &mut Taken) -> Result<Option<u64>, String> {
        let bad = || Err("a slab has an object where it does not fit".to_string());
        let Some(at) = word(self.launch.objects, i).filter(|&at| at != Launch::NONE) else { return Ok(None) };
        let (start, end) = if row.slab == FastDataReloc::RW {
            let regions = static_regions(self.slabs.each_ref()).ok_or("statics out of range")?;
            if !in_one(&regions, at.into(), row.size) || !taken.take(at.into(), row.size) { return bad(); }
            (u.syms.dom0(), u64::from(self.launch.statics_end))
        } else {
            let (k, band) = (usize::from(at & Launch::APP != 0), self.band.as_ref().ok_or("they are not in the band")?);
            let rodata = self.slabs[k].segment(SlabSegment::Rodata).map_err(|e| e.to_string())?;
            (band.bases[k].wrapping_add(rodata.off), rodata.len)
        };
        let off = u64::from(if row.slab == FastDataReloc::RW { at } else { at & !Launch::APP });
        if off.checked_add(row.size).is_none_or(|e| e > end) || (start + off) % u64::from(row.align) != 0 { return bad(); }
        Ok(Some(start + off))
    }

    /// Writes the statics' initial images in the block of `u`, which [`Files::reserve`] gave them:
    /// their templates, then the pointers in them.
    pub(super) fn fill_statics(&self, u: &Unit) -> Result<(), String> {
        let (Some(band), Some(iats)) = (&self.band, &self.iats) else { return Err("the slabs are not bound".into()) };
        let block = u.syms.dom0();
        let regions = static_regions(self.slabs.each_ref()).ok_or("statics out of range")?;
        for ((k, v), Range { start, .. }) in self.slabs.iter().enumerate().zip(regions) {
            if v.rwdata.is_empty() { continue; }
            // SAFETY: `check` put both templates before `statics_end`, and `reserve` took the block up
            // to there for this load alone. No thread runs in the private Unit.
            let out = unsafe { std::slice::from_raw_parts_mut((block + start) as *mut u8, v.rwdata.len()) };
            out.copy_from_slice(v.rwdata);
            for f in v.rwdata_fixups.iter() {
                let to = match f.kind {
                    FixupKind::SelfAddr => band.bases[k].wrapping_add(f.target_off.into()),
                    FixupKind::BaseAddr => band.bases[0].wrapping_add(f.target_off.into()),
                    FixupKind::Domain => block + u64::from(f.target_off),
                    FixupKind::Import => iats[k].as_chunks::<8>().0.get(f.target_off as usize).map(|w| u64::from_le_bytes(*w)).ok_or("a static of an import that is not there")?,
                };
                out.get_mut(f.off as usize..).and_then(|o| o.first_chunk_mut()).map(|w| *w = to.to_le_bytes()).ok_or("a static's pointer out of range")?;
            }
        }
        Ok(())
    }

    /// Finishes the slabs in the private Unit `u`, and gives every slot they have a body for that
    /// body. The launch's own bodies stay in their slots. An error changes nothing a launch from
    /// the pool can tell, but the room it took in the band.
    pub(super) fn load(self, u: &Unit, with: &Binding<'_>) -> Result<String, String> { self.load_all(u, with).inspect_err(refused) }

    fn load_all(mut self, u: &Unit, with: &Binding<'_>) -> Result<String, String> {
        let _kept = crate::zone_alloc::kept();
        let t0 = std::time::Instant::now();
        let n = u.fns.len();
        let far = self.far(u, n)?;
        // (`bind` runs before the thunks are written)
        if [0, n as u32 - 1].iter().any(|&slot| heads::table(&u.slots, slot).is_none()) { return Err("the thunks of this run cannot be turned".into()); }
        if self.iats.is_none() { self.resolve(u, n, with.value)?; }
        let (Some(mut band), Some(iats)) = (self.band.take(), self.iats.take()) else { return Err("they are not in the band".into()) };
        band.join()?;
        let t1 = std::time::Instant::now();
        let (starts, parts) = (band.starts, band.parts);
        if band.unnamed {
            let base = band.bases[0];
            // SAFETY: the span is this load's, unpublished, and the thread that wrote it is done.
            unsafe { write_fixups(&self.slabs[1], parts[1], band.app, with.workers, |kind| (kind == FixupKind::BaseAddr).then_some(base)); }
        }
        // SAFETY: as above.
        if far && !unsafe { self.write_far_stubs(band.app, starts[1], |slot| u.slots.thunk(slot), with.workers) } {
            return Err("the thunks are out of a branch's reach".into());
        }

        // A shared Base is whole and sealed.
        let resident = if let BasePlace::Shared(base) = &band.base { Some(base.clone()) } else { None };
        let own = usize::from(resident.is_some())..2;
        for k in own.clone() {
            // SAFETY: as above.
            unsafe { band.iats[k].put(0, &iats[k]); }
        }
        let t2 = std::time::Instant::now();
        for k in own.clone() {
            // SAFETY: whole pages of the band, written by this load alone and joined above.
            unsafe { parts[k].seal(&self.slabs[k], starts[k]) }.map_err(|e| format!("the band refused them: {e:?}"))?;
        }
        let len: u64 = own.clone().map(|k| parts[k].len).sum();
        // Nothing waits for the writable view to give its pages back.
        let release = move || for k in own.clone() { os::mem::release_rw_alias_whole(starts[k], parts[k].len as usize); };
        if crate::run_threads::spawn("relax-slab-release", release.clone()).is_err() { release(); }
        let t3 = std::time::Instant::now();

        let (opened, waited) = (self.opened, self.waited);
        let (Launch { slots, owners, .. }, [base, app]) = (self.launch, self.slabs);
        // From here on frames may name the tables at any time: copies, so that no launch keeps the files.
        let ((slots, slots_kept), [(base_map, base_kept), (app_map, app_kept)]) = (copied(slots), [&base, &app].map(|v| match v.pc_map {
            SlabRows::Wire(rows) => copied(rows),
            SlabRows::Items(_) => copied(&[]), // (`parse` reads them in place)
        }));
        let [(base_owners, base_owners_kept), (app_owners, app_owners_kept)] = owners.map(copied);
        let [(base_rows, base_rows_kept), (app_rows, app_rows_kept)] = [&base, &app].map(|v| copied(v.unwind));
        let placed = |k: usize, view: &SlabView<'_>, pc_map, unwind, owners| Ok::<_, String>(Placed { kind: view.kind, pc_map: SlabRows::Wire(pc_map),
            unwind: UnwindTable::parse(unwind).map_err(|e| format!("a damaged unwind table: {e:?}"))?, code: starts[k]..starts[k] + view.code.len() as u64, owners });
        let placed = [placed(0, &base, base_map, base_rows, base_owners)?, placed(1, &app, app_map, app_rows, app_owners)?];
        drop(self.maps);
        #[cfg(test)]
        if FAIL_LOAD.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Relaxed).is_ok() { return Err("a test failed the last step".into()); }
        let segments = |addr: &dyn Fn(u32) -> u64| {
            let mut out = [0; SLOT_SEGS];
            let mut slot = 0;
            while slot < n {
                let (seg, _) = SlotTable::locate(slot as u32);
                out[seg] = addr(slot as u32);
                slot += SlotTable::seg_slots(seg);
            }
            out
        };
        let table = &*u.slots;
        let hold = Hold::new(Loaded { slabs: placed, slots, thunks: segments(&|s| table.thunk(s)), stubs: segments(&|s| table.stub(s)), far, kinds: OnceLock::new(),
            _tables: [slots_kept, base_kept, app_kept, base_owners_kept, app_owners_kept, base_rows_kept, app_rows_kept], _resident_base: resident.clone() });
        let l = hold.0.clone();
        {
            let mut tables = u.code.write().unwrap_or_else(|e| e.into_inner());
            tables.slab = Some(hold);
            // A walk from a stack pointer alone steps over the shared entry as over the Unit's own.
            if let Some(glue) = resident.as_ref().and_then(|_| SharedSlabGlue::get(u)) {
                let at = glue.at[SharedSlabGlue::TLS_SLOW];
                let i = tables.glue.partition_point(|g| g.0 < at);
                tables.glue.insert(i, (at, glue.tls_len, super::x64::TLS_SLOW_FRAME, "relax::tls_slow"));
            }
        }

        let bound = std::sync::atomic::AtomicUsize::new(0);
        pieces(n, 4096, with.workers, |r| {
            let mut count = 0;
            for slot in r.start as u32..r.end as u32 {
                let Some(body) = l.body(slot) else { continue };
                // SAFETY: the body word of a slot of this Unit, whose thunk's head still goes
                // through it. The version stays: a commit that read the stub expects it still and
                // is refused.
                let word = unsafe { &*(table.body(slot) as *const AtomicU64) };
                match word.compare_exchange(table.stub(slot), body, Ordering::Release, Ordering::Acquire) {
                    Ok(_) => count += 1,
                    // A root the launch linked: calls from slab code go there too, and `follow`
                    // keeps the pad from here on.
                    Err(now) => { let thunk = table.thunk(slot); l.turn(slot, thunk, if os::mem::sealed_code(now) { now } else { thunk }); }
                }
            }
            bound.fetch_add(count, Ordering::Relaxed);
        });
        let ms = |a: std::time::Instant, b: std::time::Instant| (b - a).as_secs_f64() * 1e3;
        let end = std::time::Instant::now();
        Ok(format!("{} of {n} slots, {} KB{}{} in {:.2} ms (copy {:.2}, bind {:.2}, seal {:.2}, slots {:.2}); opened in {:.2} ms beside the launch, which waited {:.2}", bound.into_inner(), len >> 10, if far { " (far pads)" } else { "" }, if resident.is_some() { " beside a shared Base" } else { "" },
            ms(t0, end), ms(t0, t1), ms(t1, t2), ms(t2, t3), ms(t3, end), opened.as_secs_f64() * 1e3, waited.as_secs_f64() * 1e3))
    }
}

/// Whether `u` was started from slabs: its slots run their bodies until an edit or a build replaces them.
pub(crate) fn runs_slabs(u: &Unit) -> bool {
    u.code.read().unwrap_or_else(|e| e.into_inner()).slab.is_some()
}

/// Whether slot `id` has its slab body in Base. Base and App call that one directly, whatever the
/// slot's word names, so nothing can replace it in a running process.
pub(crate) fn in_base(u: &Unit, id: u32) -> bool {
    u.code.read().unwrap_or_else(|e| e.into_inner()).slab.as_ref().is_some_and(|l| l.is_base(id))
}

/// The slab body of slot `id` in App and its length, whatever the slot runs now. The entry pad
/// before it is no part of it.
pub(crate) fn app_body(code: &super::CodeTables, id: u32) -> Option<(u64, u32)> {
    code.slab.as_ref().filter(|l| !l.is_base(id))?.body_with_len(id)
}

/// The slab body that slot `id`, an SPCS alias of `phys`, goes back to: its own copy in App, where
/// `phys` runs its slab body too. None: no slab has one, or a layout edit ended it.
pub(crate) fn alias_body(u: &Unit, id: u32, phys: u32) -> Option<u64> {
    let code = u.code.read().unwrap_or_else(|e| e.into_inner());
    let (at, _) = app_body(&code, id)?;
    (code.slab.as_ref()?.body(phys) == Some(u.fns[phys as usize].code) && crate::stale::lookup(at).is_none()).then_some(at)
}

/// The slot of `u` whose function slab code names by the address `at`. Takes no lock that an
/// install holds: unverified code asks for each pointer it calls that is no slot's thunk.
pub(crate) fn named_by(u: &Unit, at: u64) -> Option<u32> {
    let thunk = u.slots.thunk(0);
    loaded(|l| l.thunks[0] == thunk && l.code_at(at).is_some())?.named_by(at)
}

/// Gives the slab bodies that the slots of `up` run their records, before a front end attaches: an
/// edit finds what it has to replace by the Unit's tables. No code is linked and no slot turns. How
/// many bodies it entered, and whether slots are left that no slab has a body for: those link from
/// the pool.
///
/// # Safety
/// `up` stays live through the call, which is not on its owner.
pub(crate) unsafe fn adopt(up: *mut Unit) -> Result<(usize, bool), String> {
    // SAFETY: the caller's.
    let u = unsafe { &*up };
    let Some(l) = u.code.read().unwrap_or_else(|e| e.into_inner()).slab.as_ref().map(|hold| hold.0.clone()) else { return Ok((0, false)) };
    let b = u.hydrate.pool_bridge().ok_or("slabs without a pool namespace")?;
    let slots = || 0..(l.slots.len() / 4) as u32;
    let n = if slots().any(|slot| l.unlogged(u, b, slot)) {
        let d = pool_demand::lookup(b).ok_or("the pool of the slabs is closed")?;
        // SAFETY: the caller's.
        unsafe { l.adopt_metadata(up, b, &d)? }
    } else { 0 };
    Ok((n, slots().any(|slot| b.physical(slot) == slot && b.installed(slot).is_none())))
}

#[cfg(all(test, unix, not(relax)))]
mod tests {
    use super::*;
    use crate::cache::pool_runtime::{desktop, with_precompiled_desktop};
    use crate::jit::{self, runtime::call_jit_in, pool_link::PoolLinkOutcome};
    use relax_pool_wire::{NeverCancel, PoolLease};

    // (`OUT` is the only static of its size: `call` finds it by that)
    const APP: &str = r#"#![no_std]
        #[lang = "drop"] pub trait Drop { fn drop(&mut self); }
        static TABLE: [fn(u64) -> u64; 2] = [double, count];
        static ROOM: [u64; 6] = [5; 6];
        static mut CALLS: u64 = 3;
        static mut DROPS: u64 = 0;
        static mut OUT: [u64; 5] = [0; 5];
        struct Guard(u64);
        impl Drop for Guard { #[inline(never)] fn drop(&mut self) { unsafe { DROPS += self.0; } } }
        #[inline(never)] fn double(x: u64) -> u64 { x * 2 }
        #[inline(never)] fn count(x: u64) -> u64 { unsafe { CALLS += x; CALLS } }
        #[inline(never)] fn leaf(x: u64) -> u64 { ROOM[x as usize] }
        #[inline(never)] fn probe() { unsafe { OUT[0] = leaf(2); } }
        #[inline(never)] fn guarded(x: u64) -> u64 { let _guard = Guard(1); leaf(x) + 1 }
        #[inline(never)] fn work(i: usize) -> u64 { let n = TABLE[i & 1](1); guarded(n) * 1000 + n * 10 + unsafe { DROPS } }
        #[inline(never)] fn first() { unsafe { OUT[0] = work(0); } }
        #[inline(never)] fn again() { unsafe { OUT[0] = work(1); } }
        #[inline(never)] fn drops() { unsafe { OUT[0] = DROPS; } }
        pub extern "C" fn main() -> u64 { first(); let a = unsafe { OUT[0] }; probe(); drops(); again(); unsafe { OUT[0] += a; OUT[0] } }
    "#;

    /// Builds the slabs of the app `boot` found, in `dir`.
    fn build(boot: &desktop::Candidate, dir: &Path) {
        let (pin, tls) = (&*boot.lease, jit::cache_target::slab_tls().unwrap());
        slab_build::materialize(pin, pin, pin.selector().current, &boot.seal, &Default::default(), tls, dir, 2, &NeverCancel).unwrap().unwrap();
    }

    fn launch(boot: &desktop::Candidate, first: &PoolLinkOutcome, dir: &Path) -> PoolLinkOutcome {
        launch_offered(boot, first, Offer::open(dir, &boot.seal, false, || Some(1))).unwrap()
    }

    fn launch_offered(boot: &desktop::Candidate, first: &PoolLinkOutcome, offer: Option<Offer>) -> Result<PoolLinkOutcome, String> {
        boot.launch_with(&first.unit.session, offer.as_ref(), || Ok(())).map(|(out, ())| out)
    }

    /// A folder for slabs, in a process that says why a launch declines them.
    fn temp() -> std::path::PathBuf {
        crate::run::VERBOSE.store(true, Ordering::Relaxed);
        std::env::temp_dir().join(format!("relax-slab-load-{}-{:x}", std::process::id(), crate::pack::nonce()))
    }

    /// Runs code of `out` in the domain whose block is at `block`: what it left in `OUT`, or the
    /// message of its panic.
    fn call(out: &mut PoolLinkOutcome, at: u64, block: u64) -> Result<u64, String> {
        let up = &mut *out.unit as *mut Unit;
        // SAFETY: the test owns the Unit and the block, and `at` is code of it that takes no
        // argument.
        unsafe {
            jit::set_runtime_unit(up);
            let done = call_jit_in(up, block, at, 0).map_err(|e| e.message);
            jit::clear_runtime_unit_for_test(up);
            let statics = &(*up).hydrate.pool_bridge().unwrap().boot.storage.statics;
            let off = statics.iter().find(|s| s.size == 40).unwrap().address - (*up).syms.dom0();
            done.map(|_| ((block + off) as *const u64).read_volatile())
        }
    }

    fn slot(u: &Unit, name: &str) -> u32 {
        let b = u.hydrate.pool_bridge().unwrap();
        (0..u.fns.len() as u32).find(|&i| b.slot_name(i).is_some_and(|n| n.ends_with(name))).unwrap()
    }

    fn word_of(out: &PoolLinkOutcome, slot: u32) -> u64 { SlotWord::of(&out.unit.slots, slot).load(Ordering::Acquire) }

    /// Gives `slot` the body `to` as an edit does.
    fn commit(out: &PoolLinkOutcome, slot: u32, to: u64) {
        let word = SlotWord::of(&out.unit.slots, slot);
        // SAFETY: the tests commit only published bodies that stay for the Unit's life.
        unsafe { word.commit_install(word.version(), to, &[], &NeverCancel, || {}) }.unwrap();
    }

    /// A body of `slot` in the code window, as an edit's: in a frame of its own it makes each of
    /// `calls`, a function and its arguments.
    fn emit_calls(out: &PoolLinkOutcome, slot: u32, calls: &[(u64, [u64; 3])]) -> u64 {
        #[cfg(target_arch = "aarch64")]
        let code = {
            let load = |reg: u32, v: u64| (0..4).map(move |i| [0xd280_0000u32, 0xf280_0000][usize::from(i != 0)] | i << 21 | ((v >> (16 * i)) as u32 & 0xffff) << 5 | reg);
            let mut words = vec![0xa9bf_7bfd, 0x9100_03fd]; // stp x29, x30, [sp, #-16]!; mov x29, sp
            for (to, args) in calls {
                for (reg, &v) in (0..).zip(args) { words.extend(load(reg, v)); }
                words.extend(load(16, *to));
                words.push(0xd63f_0200); // blr x16
            }
            words.extend([0xa8c1_7bfd, 0xd65f_03c0]); // ldp x29, x30, [sp], #16; ret
            words.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
        };
        #[cfg(not(target_arch = "aarch64"))]
        let code = {
            let mut code = vec![0x55, 0x48, 0x89, 0xe5]; // push rbp; mov rbp, rsp
            for (to, args) in calls {
                // mov rdi / rsi / rdx / rax, imm64
                for (op, v) in [0xbf, 0xbe, 0xba].into_iter().zip(args).chain([(0xb8, to)]) {
                    code.extend([0x48, op]);
                    code.extend(v.to_le_bytes());
                }
                code.extend([0xff, 0xd0]); // call rax
            }
            code.extend([0x5d, 0xc3]); // pop rbp; ret
            code
        };
        let at = out.unit.emit_code(&code, "slab test");
        let unwind = UnwindInfo { saved: Box::default(), pads: Box::default(), sp_off: 0, staged: Box::default() };
        out.unit.code.write().unwrap().add(at, code.len() as u32, slot, Some(unwind), None, jit::CodeKind::default(), false);
        at
    }

    /// Takes the addresses after the thunks of `u`, as the front of a large App slab does.
    pub(super) fn fill_what_the_thunks_reach(u: &Unit) {
        u.code_next.fetch_add(160 << 20, Ordering::AcqRel);
    }

    /// Pads that no branch leads to the thunks go there by the jump before each. (An x86-64 branch
    /// reaches the whole window: its slabs have no such room, and run from there as they are.)
    #[test]
    fn a_slab_past_the_reach_of_its_thunks_follows_an_edit() {
        isolated_test!(a_slab_past_the_reach_of_its_thunks_follows_an_edit);
        slab_build::tests::FAR_STUBS.store(true, Ordering::Relaxed);
        with_precompiled_desktop(APP, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build(boot, &dir);
            // Two slots with one jump before their pad, which threads would write at once.
            let app = &boot.seal.key.app_id_digest;
            let path = dir.join(slab_build::launch_name(app));
            let whole = std::fs::read(&path).unwrap();
            let l = Launch::decode(&whole).unwrap();
            let mut pads = l.slots.as_chunks::<4>().0.iter().enumerate().filter(|(_, at)| u32::from_le_bytes(**at) != Launch::NONE && at[3] & 0x80 != 0);
            let ((_, one), (two, _)) = (pads.next().unwrap(), pads.next().unwrap());
            let mut slots = l.slots.to_vec();
            slots[two * 4..][..4].copy_from_slice(one);
            std::fs::write(&path, Launch { slots: &slots, ..l }.encode().unwrap()).unwrap();
            assert_eq!(Files::open(&dir, app, false).err().as_deref(), Some("a launch record with bad entry pads"));
            assert!(!runs_slabs(&launch(boot, &first, &dir).unit) && wanted());
            std::fs::write(&path, &whole).unwrap();

            let mut out = launch(boot, &first, &dir);
            assert!(runs_slabs(&out.unit) && !wanted());
            let (entry, block) = (out.unit.entry(out.main), out.unit.syms.dom0());
            assert_eq!(call(&mut out, entry, block), Ok(6021 + 6042));
            let [leaf, probe, first_fn] = ["leaf", "probe", "first"].map(|n| slot(&out.unit, n));
            let [leaf_at, probe_at] = [leaf, probe].map(|i| word_of(&out, i));
            let (pad, far) = {
                let t = out.unit.code.read().unwrap();
                let l = t.slab.as_ref().unwrap();
                (l.pad(leaf).unwrap(), l.far)
            };
            assert_eq!(far, cfg!(target_arch = "aarch64"));
            let thunk = out.unit.slots.thunk(leaf);
            assert_eq!(heads::jump(pad, thunk).is_none(), far);
            if far {
                let stub = pad - FAR_STUB.len() as u64;
                // SAFETY: the jump is published code of the live Unit.
                let bytes = unsafe { std::ptr::read_volatile(stub as *const [u8; 12]) };
                assert_eq!(Some(bytes), far_jump(stub, thunk));
                assert_eq!([stub, pad].map(|at| out.unit.code.read().unwrap().entry_pad_at(at)), [Some(leaf); 2]);
            }

            // An edit's body, far from slab code or near it.
            #[cfg(target_arch = "aarch64")]
            let seven = [0xe0, 0x00, 0x80, 0xd2, 0xc0, 0x03, 0x5f, 0xd6];
            #[cfg(not(target_arch = "aarch64"))]
            let seven = [0xb8, 7, 0, 0, 0, 0xc3];
            let new = out.unit.emit_code(&seven, "slab test");
            assert_eq!(call(&mut out, probe_at, block), Ok(5));
            commit(&out, leaf, new);
            assert_eq!(call(&mut out, probe_at, block), Ok(7));
            commit(&out, leaf, leaf_at);
            // SAFETY: the pad is a word of published code.
            let word = || unsafe { heads::read(pad) };
            assert_eq!((word(), call(&mut out, probe_at, block)), (heads::OPEN, Ok(5)));

            // A slot back on its stub goes through its thunk from slab code too, however far that is.
            // The pool links a slot that had no commit, so this is another launch.
            drop(out);
            let mut out = launch(boot, &first, &dir);
            let block = out.unit.syms.dom0();
            let probe_at = word_of(&out, probe);
            let (pad, thunk) = (out.unit.code.read().unwrap().slab.as_ref().unwrap().pad(leaf).unwrap(), out.unit.slots.thunk(leaf));
            {
                let t = out.unit.code.read().unwrap();
                let l = t.slab.as_ref().unwrap();
                // SAFETY: the body word of a slot of this Unit, which nothing runs in now.
                unsafe { &*(out.unit.slots.body(leaf) as *const AtomicU64) }.store(out.unit.slots.stub(leaf), Ordering::Release);
                l.turn(leaf, thunk, thunk);
            }
            let to = if far { pad - FAR_STUB.len() as u64 } else { thunk };
            // SAFETY: as above.
            assert_eq!(Some(unsafe { heads::read(pad) }), heads::jump(pad, to));
            assert_eq!(call(&mut out, probe_at, block), Ok(5));
            assert!(!holds(word_of(&out, leaf)) && out.unit.fns[leaf as usize].is_compiled());
            let first_at = word_of(&out, first_fn);
            assert_eq!(call(&mut out, first_at, block).unwrap() / 1000, 6);
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// Base and App together are more than the first band. By what a direct branch of each target spans,
    /// App's pads reach the thunks or go by their jumps, and what neither reaches is refused.
    #[test]
    fn large_slabs_reach_their_thunks_on_both_targets() {
        use relax_pool_wire::RelocField::{A64Branch26, X64Branch32};
        const MB: u64 = 1 << 20;
        const THUNKS: [u64; 2] = [0x7_0600_0000, 0x7_0600_0000 + 370_000 * THUNK_SIZE as u64];
        let code = |base: u64, app: u64| { let at = (THUNKS[1] + THUNK_SIZE as u64).next_multiple_of(16384) + base * MB; at..at + app * MB };
        let near = |field, r| {
            let (forward, back) = super::super::pool_layout::branch_reach(field);
            reaches(r, THUNKS, |p, t| if t >= p { t - p <= forward } else { p - t <= back })
        };
        for (base, app, arm64) in [(10, 80, true), (20, 90, true), (10, 120, false), (30, 230, false), (30, 400, false)] {
            assert_eq!((near(X64Branch32, code(base, app)), near(A64Branch26, code(base, app))), (true, arm64), "{base} + {app} MB");
            let Range { start, end } = code(base, app);
            for at in [start, start + 4096, end & !3] { assert!(THUNKS.iter().all(|&t| far_jump(at, t).is_some())); }
        }
        assert!(!near(X64Branch32, code(0, 2100)));
        assert!(far_jump(THUNKS[0], THUNKS[0] + (4 << 30) - 4096).is_some() && far_jump(THUNKS[0], THUNKS[0] + (4 << 30)).is_none());
        // adrp x16, +1 page; add x16, x16, #0x234; br x16
        assert_eq!(far_jump(0x1000, 0x2234), Some([0x10, 0, 0, 0xb0, 0x10, 0xd2, 0x08, 0x91, 0, 0x02, 0x1f, 0xd6]));
        assert_eq!(far_jump(0x2000, 0x1000), Some([0xf0, 0xff, 0xff, 0xf0, 0x10, 0x02, 0, 0x91, 0, 0x02, 0x1f, 0xd6]));
    }

    #[test]
    fn an_app_starts_from_its_slabs_and_keeps_them() {
        isolated_test!(an_app_starts_from_its_slabs_and_keeps_them);
        with_precompiled_desktop(APP, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            // Without slabs, with a damaged record and with a damaged slab the pool starts the app.
            let mut plain = launch(boot, &first, &dir);
            assert!(!runs_slabs(&plain.unit) && wanted() && !wanted());
            let (entry, block) = (plain.unit.entry(plain.main), plain.unit.syms.dom0());
            let answers = [call(&mut plain, entry, block), call(&mut plain, entry, block)];
            assert_eq!(answers, [Ok(6021 + 6042), Ok(6023 + 6054)]);
            build(boot, &dir);
            for file in std::fs::read_dir(&dir).unwrap().map(|f| f.unwrap().path()).filter(|p| p.extension().is_none_or(|e| e == "slab")) {
                let whole = std::fs::read(&file).unwrap();
                let mut bad = whole.clone();
                bad[60] ^= 1;
                std::fs::write(&file, bad).unwrap();
                assert!(!runs_slabs(&launch(boot, &first, &dir).unit) && wanted(), "{file:?}");
                std::fs::write(&file, whole).unwrap();
            }

            // (none of those files stays mapped, and an offer no launch takes is gone with its guard)
            #[cfg(target_os = "linux")]
            assert!(!std::fs::read_to_string("/proc/self/maps").unwrap().contains(dir.to_str().unwrap()));
            // Whole slabs of an epoch that is not known, or that ends meanwhile, are not used.
            let ends = std::sync::atomic::AtomicU64::new(0);
            for epoch in [Box::new(|| None) as Box<dyn Fn() -> Option<u64> + Send>, Box::new(move || Some(ends.fetch_add(1, Ordering::Relaxed)))] {
                assert!(!runs_slabs(&launch_offered(boot, &first, Offer::open(&dir, &boot.seal, false, epoch)).unwrap().unit) && wanted());
            }
            // An offer is one launch's.
            let offer = Offer::open(&dir, &boot.seal, false, || Some(1)).unwrap();
            assert!(offer.take(&boot.seal, Id::ZERO).unwrap().is_err() && wanted() && offer.take(&boot.seal, Id::ZERO).is_none());

            // From the slabs it runs the same, in the Unit's band and not where they were linked for.
            let mut out = launch(boot, &first, &dir);
            assert!(runs_slabs(&out.unit) && !wanted());
            let table = out.unit.code.clone();
            let at = |out: &PoolLinkOutcome, name: &str| {
                let i = slot(&out.unit, name);
                let word = SlotWord::of(&out.unit.slots, i).load(Ordering::Acquire);
                assert_eq!(table.read().unwrap().entry_at(word).map(|e| (e.0, e.2)), Some((word, i)), "{name}");
                (i, word)
            };
            let (work, (leaf, leaf_at)) = (at(&out, "work").0, at(&out, "leaf"));
            let pad = {
                let t = table.read().unwrap();
                let l = t.slab.as_ref().unwrap();
                assert!(l.slabs.iter().all(|s| os::mem::sealed_code(s.code.start)));
                // Only CODE is executable: constants and the IAT, on the pages after it, are for reading.
                let mut read_only = 0;
                for s in &l.slabs {
                    let page = os::mem::page_size();
                    let record = std::fs::read(dir.join(slab_build::launch_name(&boot.seal.key.app_id_digest))).unwrap();
                    let key = Launch::decode(&record).unwrap().keys[usize::from(s.kind == SlabKind::App)];
                    let bytes = std::fs::read(dir.join(slab_build::slab_name(s.kind, &key))).unwrap();
                    let view = SlabView::parse(&bytes).unwrap();
                    if !s.code.is_empty() { assert_eq!([s.code.start, (s.code.end - 1) & !(page - 1)].map(rights), [(true, false, true); 2]); }
                    let code = view.segment(SlabSegment::Code).unwrap().off;
                    for part in [SlabSegment::Rodata, SlabSegment::IatGot].map(|part| view.segment(part).unwrap()).into_iter().filter(|part| part.len != 0) {
                        assert_eq!([part.off, part.off + part.len - 1].map(|off| rights(s.code.start + off - code)), [(true, false, false); 2]);
                        read_only += 1;
                    }
                }
                assert!(read_only > 0);
                let pad = l.pad(leaf).unwrap();
                assert_eq!((t.entry_pad_at(pad), t.entry_at(pad), t.entry_pad_at(leaf_at)), (Some(leaf), None, None));
                assert_eq!(t.code_bounds(leaf_at + 4), t.entry_at(leaf_at).map(|(at, len, _)| (at, at + u64::from(len))));
                // Slab calls of a root the launch linked go to that body.
                let (main, linked) = (l.pad(out.main).unwrap(), word_of(&out, out.main));
                assert!(l.code_at(linked).is_none());
                let to = if os::mem::sealed_code(linked) { linked } else { out.unit.slots.thunk(out.main) };
                // SAFETY: the pad is a word of published code.
                assert_eq!(Some(unsafe { heads::read(main) }), heads::jump(main, to));
                assert_eq!(t.kind_of(leaf_at), jit::CodeKind::new(jit::tier::O3, jit::origin::IMAGE));
                pad
            };
            let (entry, block) = (out.unit.entry(out.main), out.unit.syms.dom0());
            // Each domain has statics of its own.
            let used = (out.unit.rw_next.load(Ordering::Acquire) - block) as usize;
            let mut other = vec![0u128; used.div_ceil(16) + 256];
            let second = (other.as_mut_ptr() as u64).next_multiple_of(4096);
            // SAFETY: the Unit's block, and as many bytes of this buffer.
            unsafe { std::ptr::copy_nonoverlapping(block as *const u8, second as *mut u8, used); }
            for b in [block, second] { assert_eq!([call(&mut out, entry, b), call(&mut out, entry, b)], answers); }

            // A longer body in the code window is one branch from the pad, and a rollback gives
            // back the pad's bytes.
            // SAFETY: the pad is a word of published code.
            let word = || unsafe { heads::read(pad) };
            #[cfg(target_arch = "aarch64")]
            let long = { let mut c = 0xd503_201fu32.to_le_bytes().repeat(200); c.extend([0xe0, 0x00, 0x80, 0xd2, 0xc0, 0x03, 0x5f, 0xd6]); c };
            #[cfg(not(target_arch = "aarch64"))]
            let long = { let mut c = vec![0x90; 800]; c.extend([0xb8, 7, 0, 0, 0, 0xc3]); c };
            let new = out.unit.emit_code(&long, "slab test");
            let thunk = out.unit.slots.thunk(leaf);
            let probe = at(&out, "probe").1;
            assert_eq!((word(), call(&mut out, probe, block)), (heads::OPEN, Ok(5)));
            commit(&out, leaf, new);
            let near = os::mem::seal_kind() == os::mem::Seal::Cores;
            assert_eq!(Some(word()), heads::jump(pad, if near { new } else { thunk }));
            assert_eq!(call(&mut out, probe, block), Ok(7));
            commit(&out, leaf, leaf_at);
            assert_eq!((word(), call(&mut out, probe, block)), (heads::OPEN, Ok(5)));

            // A panic runs the cleanup of slab frames.
            let again = at(&out, "again").1;
            let calls = |b: u64, out: &mut PoolLinkOutcome| (0..8).map(|_| call(out, again, b)).collect::<Vec<_>>();
            let from_slabs = calls(block, &mut out);
            assert!(from_slabs.iter().any(|r| r.as_ref().is_err_and(|e| e.contains("index"))), "{from_slabs:?}");
            assert_eq!(from_slabs, calls(second, &mut out));

            // The front end takes the slab bodies, and the call sites that only they named. What was
            // loaded ends with the Unit.
            let (up, gate, session) = (&mut *out.unit as *mut Unit, out.unit.hydrate.clone(), out.unit.session.clone());
            gate.request(jit::HydrateDemand::Host);
            // SAFETY: the test owns the Unit, and nothing else runs in it.
            let live = unsafe { boot.hydrate(&session, up, &gate) };
            assert!(live.is_ok(), "{:?}", live.err());
            assert!(runs_slabs(&out.unit));
            assert_eq!((word(), word_of(&out, leaf)), (heads::OPEN, leaf_at));
            assert!(holds(word_of(&out, work)));
            assert!([work, leaf].iter().all(|&i| out.unit.fns[i as usize].is_compiled() && out.unit.fns[i as usize].code == word_of(&out, i)));
            assert_eq!(calls(block, &mut out), calls(second, &mut out));
            assert_eq!(LOADED_N.load(Ordering::Relaxed), 1);
            // SAFETY: as above.
            unsafe { jit::retire_unit(up); }
            drop((live, out));
            assert_eq!(LOADED_N.load(Ordering::Relaxed), 0);
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// Samples in slab code name a bounded function by the rank its pool body is stored with. The
    /// promotion asks for the front end, and replaces the slab's body once that has its record.
    #[test]
    fn a_sampled_slab_function_is_built_in_full_once_the_front_end_has_it() {
        isolated_test!(a_sampled_slab_function_is_built_in_full_once_the_front_end_has_it);
        use relax_pool_wire::TierRank;
        const HOT: &str = r#"#![no_std]
            static mut OUT: [u64; 5] = [0; 5];
            #[inline(always)] fn mix(x: u64, k: u64) -> u64 { x * k ^ x >> 7 }
            fn step(x: u64) -> u64 { let y = mix(x, 3); let z = y * 5 ^ y >> 9; let w = z * 7 ^ z >> 11; let v = w * 9 ^ w >> 13; let t = v * 11 ^ v >> 15; t * 13 ^ t >> 17 }
            #[inline(never)] fn hot(x: u64) -> u64 { step(x) ^ step(x + 1) }
            #[inline(never)] fn first() { unsafe { OUT[0] = hot(5); } }
            pub extern "C" fn main() -> u64 { first(); unsafe { OUT[0] } }
        "#;
        with_precompiled_desktop(HOT, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build(boot, &dir);
            let mut out = launch(boot, &first, &dir);
            assert!(runs_slabs(&out.unit));
            let hot = slot(&out.unit, "hot");
            let in_slab = word_of(&out, hot);
            assert!(holds(in_slab) && !out.unit.fns[hot as usize].is_compiled() && out.unit.pool_verdict(hot).is_none());
            let (entry, block) = (word_of(&out, slot(&out.unit, "first")), out.unit.syms.dom0());
            let want = call(&mut out, entry, block).unwrap();
            let (up, gate, session) = (&mut *out.unit as *mut Unit, out.unit.hydrate.clone(), out.unit.session.clone());
            // By the compile queue, as the sampler asks. The code is the slab's all along.
            let sampled = || {
                // SAFETY: the test owns the Unit, and the thread is joined before the pointer goes.
                unsafe { jit::set_runtime_unit(up); }
                assert!(std::thread::scope(|s| s.spawn(|| jit::promote_queued(in_slab)).join().unwrap()), "a bounded function");
                // SAFETY: as above.
                unsafe { jit::clear_runtime_unit_for_test(up); }
            };
            assert!(gate.first_demand().is_none());
            sampled();
            assert!(gate.first_demand().is_some(), "it asks for the front end");
            assert_eq!(word_of(&out, hot), in_slab);
            // SAFETY: the test owns the Unit, and nothing else runs in it.
            let live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
            assert_eq!((word_of(&out, hot), out.unit.pool_verdict(hot).unwrap().rank), (in_slab, TierRank::O3Baseline));
            assert_eq!(CodeKind::from_pool_tier(out.unit.pool_verdict(hot).unwrap(), origin::IMAGE), Some(out.unit.code.read().unwrap().kind_of(in_slab)));
            sampled();
            assert_eq!(out.unit.pool_verdict(hot).unwrap().rank, TierRank::O3Full);
            assert!(word_of(&out, hot) != in_slab && jit::is_full(&out.unit, hot) && runs_slabs(&out.unit));
            assert_eq!(call(&mut out, entry, block), Ok(want), "slab code calls the build by the pad");
            // SAFETY: as above.
            unsafe { jit::retire_unit(up); }
            drop((live, out));
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    #[test]
    fn a_panic_unwinds_between_slab_and_patched_bodies() {
        isolated_test!(a_panic_unwinds_between_slab_and_patched_bodies);
        with_precompiled_desktop(APP, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build(boot, &dir);
            let mut out = launch(boot, &first, &dir);
            assert!(runs_slabs(&out.unit) && !jit::pool_demand::prelink_all());
            let block = out.unit.syms.dom0();
            let leaf = slot(&out.unit, "leaf");
            let [first_at, drops_at, leaf_at] = ["first", "drops", "leaf"].map(|n| word_of(&out, slot(&out.unit, n)));
            assert!([first_at, drops_at, leaf_at].into_iter().all(holds));
            assert_eq!(call(&mut out, first_at, block).unwrap() / 1000, 6);

            // `first` and its callee `guarded`, which has a guard, are slab frames each time.
            let out_of_bounds = [9, 6, 0];
            let bodies = [
                // the patched body panics
                vec![(out.unit.rt.panic_bounds, out_of_bounds)],
                // it calls a slab body that does
                vec![(leaf_at, out_of_bounds)],
            ];
            let mut dropped = call(&mut out, drops_at, block).unwrap();
            for calls in &bodies {
                let body = emit_calls(&out, leaf, calls);
                assert!(!holds(body));
                commit(&out, leaf, body);
                let done = call(&mut out, first_at, block);
                assert!(done.as_ref().is_err_and(|e| e == "index out of bounds: the len is 6 but the index is 9"), "{done:?}");
                dropped += 1;
                assert_eq!(call(&mut out, drops_at, block), Ok(dropped), "the guard ran once");
            }
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// Each way an edit reaches code: a body, a copy of one, a folded constant, a vtable's maker, an
    /// equal body two slots run, and a layout. `work` may unwind by its first call, so its build asks
    /// that of `asked` alone; `picks` takes the addresses of `same`. `paused` waits in `wide`'s
    /// frame for a byte of the pipe in `OUT[1]`.
    const LIVE: &str = r#"#![no_std]
        #[lang = "sized"] trait Sized: MetaSized {}
        #[lang = "meta_sized"] trait MetaSized: PointeeSized {}
        #[lang = "pointee_sized"] trait PointeeSized {}
        #[lang = "unsize"] trait Unsize<T: PointeeSized>: PointeeSized {}
        #[lang = "dispatch_from_dyn"] trait DispatchFromDyn<T>: Sized {}
        impl<'a, T: PointeeSized + Unsize<U>, U: PointeeSized> DispatchFromDyn<&'a U> for &'a T {}
        #[lang = "coerce_unsized"] trait CoerceUnsized<T: PointeeSized> {}
        impl<'a, 'b: 'a, T: PointeeSized + Unsize<U>, U: PointeeSized> CoerceUnsized<&'a U> for &'b T {}
        extern "C" { fn read(fd: i32, to: *mut u64, n: usize) -> isize; }
        static mut OUT: [u64; 5] = [0; 5];
        const STEP: u64 = 0x10;
        static SAME: [fn(u64) -> u64; 2] = [same::<Left>, same::<Right>];
        pub struct Left(u64);
        pub struct Right(u64);
        pub struct Wide { a: u64 }
        pub struct Shown { n: u64 }
        trait Say { fn say(&self) -> u64; }
        impl Say for Shown { #[inline(never)] fn say(&self) -> u64 { self.n } }
        #[inline(always)] fn copied(v: u64) -> u64 { v ^ 0x100 }
        #[inline(never)] fn plain(v: u64) -> u64 { v ^ 1 }
        #[inline(never)] fn copies(v: u64) -> u64 { copied(v) ^ 2 }
        #[inline(never)] fn folds(v: u64) -> u64 { v ^ STEP }
        #[inline(never)] fn told(s: &dyn Say) -> u64 { s.say() }
        #[inline(never)] fn makes() -> u64 { let s = Shown { n: 0x1000 }; told(&s) }
        #[inline(never)] fn same<T>(v: u64) -> u64 { v ^ 0x10000 }
        #[inline(never)] fn pause() { unsafe { if OUT[1] != 0 { read(OUT[1] as i32, &raw mut OUT[2], 1); } } }
        #[inline(never)] fn take(w: &Wide) -> u64 { pause(); w.a }
        #[inline(never)] fn wide() -> u64 { let w = Wide { a: 0x100000 }; take(&w) }
        #[inline(never)] fn asked(v: u64) -> u64 { v ^ 0x1000000 }
        #[inline(never)] fn picks(i: usize) -> u64 { SAME[i & 1](0) + SAME[1](0) }
        #[relax(hot)] #[inline(never)] fn work(i: usize) -> u64 { asked(0) + plain(0) + copies(0) + folds(0) + makes() + picks(i) + wide() }
        #[relax(hot)] #[inline(never)] fn run() { unsafe { OUT[0] = work(0); } }
        pub extern "C" fn main() -> u64 { run(); unsafe { OUT[0] } }
    "#;

    /// An app in its slabs with its front end attached, for edits of its text.
    struct Live<'a> { out: PoolLinkOutcome, boot: &'a desktop::Candidate, dir: std::path::PathBuf, file: u32, text: String, slab: Vec<(u32, u64)>, _session: Arc<crate::cache::pool_runtime::LivePoolSession> }

    impl<'a> Live<'a> {
        fn new(first: &PoolLinkOutcome, boot: &'a desktop::Candidate, text: &str) -> Self {
            let dir = temp();
            build(boot, &dir);
            let mut out = launch(boot, first, &dir);
            assert!(runs_slabs(&out.unit));
            let slab: Vec<_> = {
                let t = out.unit.code.read().unwrap();
                let l = t.slab.as_ref().unwrap();
                (0..out.unit.fns.len() as u32).filter_map(|i| Some((i, l.body(i)?))).filter(|&(i, at)| word_of(&out, i) == at).collect()
            };
            let linked = |u: &Unit| (u.window_use[jit::code_mem::WIN_CODE].load(Ordering::Acquire), u.code.read().unwrap().index.len());
            let before = linked(&out.unit);
            let (up, gate, session) = (&mut *out.unit as *mut Unit, out.unit.hydrate.clone(), out.unit.session.clone());
            gate.request(jit::HydrateDemand::Host);
            // SAFETY: the test owns the Unit, and nothing else runs in it.
            let live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
            assert_eq!(linked(&out.unit), before, "no body is linked again");
            let path = &boot.files.iter().find(|f| f.path.ends_with("/main.rs")).unwrap().path;
            let file = out.unit.prog.file_paths.iter().position(|p| p == path).unwrap() as u32;
            let live = Live { out, boot, dir, file, text: text.into(), slab, _session: live };
            live.untouched_but(&[]);
            live
        }

        fn slot(&self, name: &str) -> u32 { slot(&self.out.unit, name) }

        fn in_slab(&self, slot: u32) -> u64 { self.slab.iter().find(|s| s.0 == slot).unwrap().1 }

        fn pad(&self, slot: u32) -> u64 { self.out.unit.code.read().unwrap().slab.as_ref().unwrap().pad(slot).unwrap() }

        fn pad_word(&self, slot: u32) -> heads::Word {
            // SAFETY: the pad is a word of published code.
            unsafe { heads::read(self.pad(slot)) }
        }

        /// Every slot goes on in its slab body, with its pad open, but those of the functions `names`.
        #[track_caller]
        fn untouched_but(&self, names: &[&str]) {
            assert!(runs_slabs(&self.out.unit));
            let b = self.out.unit.hydrate.pool_bridge().unwrap();
            for &(i, at) in &self.slab {
                let (f, name) = (&self.out.unit.fns[i as usize], b.slot_name(i).unwrap());
                let edited = names.iter().any(|n| name.split('<').next().unwrap().ends_with(n));
                assert_eq!((f.is_compiled(), word_of(&self.out, i) == at, f.code == at, self.pad_word(i) == heads::OPEN), (true, !edited, !edited, !edited), "{name}");
            }
        }

        /// The slots of other functions whose records name slot `of`: an edit of it builds them again.
        fn readers(&self, of: u32) -> Vec<u32> {
            use crate::cache::pool_cert::Subject;
            let b = self.out.unit.hydrate.pool_bridge().unwrap();
            let sym = b.symbol(of).unwrap();
            let reads = |i: u32| b.installed(i).unwrap().object.proof.detached().reads().iter().any(|r| matches!(r.subject, Subject::Code(s) | Subject::InlineOnly(s) if s == sym));
            self.slab.iter().map(|s| s.0).filter(|&i| i != of && reads(i)).collect()
        }

        /// Slot `alias` runs its slab copy as an SPCS alias of `phys`, as one that the pool records.
        /// (the recording of a precompile makes none of two instances)
        fn alias(&mut self, alias: u32, phys: u32) {
            let (at, u) = (self.in_slab(alias), &mut *self.out.unit);
            crate::owner::call(crate::owner::Class::Program, || {
                u.fns[alias as usize].set_compiled(false);
                u.adopt_slab_alias(alias, phys, at);
            });
        }

        fn run(&mut self) -> u64 {
            // By a body of the slab: nothing but the pads leads it to an edit.
            let (at, block) = (self.in_slab(self.slot("run")), self.out.unit.syms.dom0());
            call(&mut self.out, at, block).unwrap()
        }

        fn edit(&mut self, subs: &[(&str, &str)]) -> crate::reload::Outcome {
            for (from, to) in subs {
                assert_eq!(self.text.matches(from).count(), 1, "{from}");
                self.text = self.text.replacen(from, to, 1);
            }
            let path = self.boot.files.iter().find(|f| f.path.ends_with("/main.rs")).unwrap().path.clone();
            let up = &mut *self.out.unit as *mut Unit;
            // SAFETY: the test owns the Unit. What else runs in it waits in a call.
            let out = unsafe {
                jit::set_runtime_unit(up);
                let out = crate::reload::apply(up, vec![crate::reload::Edit { file: self.file, path, src: self.text.clone().into_bytes() }]);
                jit::clear_runtime_unit_for_test(up);
                out
            };
            if let Some(&now) = out.files.first() { self.file = now; }
            out
        }

        fn end(mut self) {
            // SAFETY: as for `edit`.
            unsafe { jit::retire_unit(&mut *self.out.unit); }
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }

    const LIVE_VALUE: u64 = 0x1000000 + 1 + 0x102 + 0x10 + 0x1000 + 2 * 0x10000 + 0x100000;

    /// An edit replaces the bodies it reaches and no others, its undo gives the slab's back.
    #[test]
    fn an_edit_replaces_only_what_it_reaches_in_live_slabs() {
        isolated_test!(an_edit_replaces_only_what_it_reaches_in_live_slabs);
        use crate::reload::Rung;
        with_precompiled_desktop(LIVE, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let mut live = Live::new(&first, boot, LIVE);
            assert_eq!(live.run(), LIVE_VALUE);
            // Two slots of equal bodies have each a copy in App. Now the run knows them as one.
            let twins: Vec<u32> = live.slab.iter().map(|s| s.0).filter(|&i| live.out.unit.hydrate.pool_bridge().unwrap().slot_name(i).unwrap().contains("same")).collect();
            let [one, two] = twins[..] else { panic!("{twins:?}") };
            assert_ne!(live.in_slab(one), live.in_slab(two));
            for name in ["plain", "copies", "folds", "makes"] { assert!(live.readers(live.slot(name)).is_empty(), "{name}"); }
            for (of, by) in [(one, "picks"), (two, "picks"), (live.slot("asked"), "work"), (live.slot("work"), "run")] {
                assert_eq!(live.readers(of), [live.slot(by)], "{by}");
            }
            live.alias(two, one);
            live.untouched_but(&[]);
            assert_eq!(live.run(), LIVE_VALUE);

            let (plain, file) = (live.slot("plain"), live.file);
            let (at, len) = (live.in_slab(plain), live.out.unit.fns[plain as usize].code_len);
            let bodies = live.out.unit.code.read().unwrap().index.len();
            let first = live.edit(&[("{ v ^ 1 }", "{ v ^ 3 }")]);
            assert_eq!(first.rung, Rung::Patch, "{:?}", first.lines);
            live.untouched_but(&["plain"]);
            assert_eq!(live.out.unit.code.read().unwrap().index.len(), bodies + 1, "the edited body alone is new");
            assert_eq!(live.out.unit.fns[plain as usize].history().prev.iter().map(|p| (p.0, p.1)).collect::<Vec<_>>(), [(at, len)]);
            assert_eq!(live.run(), LIVE_VALUE + 2);
            let up = &mut *live.out.unit as *mut Unit;
            // SAFETY: the test owns the Unit, and nothing else runs in it.
            unsafe { crate::reload::rollback(up, first.undo.unwrap(), "a test") }.unwrap();
            live.untouched_but(&[]);
            assert_eq!((live.run(), live.out.unit.fns[plain as usize].code_len), (LIVE_VALUE, len));
            assert_eq!(live.out.unit.fns[two as usize].alias_of(), Some(one), "an undo elsewhere leaves it");

            // The undo of an edit of both gives each its slab copy back, and the one its exemplar.
            (live.file, live.text) = (file, LIVE.into());
            let both = live.edit(&[("v ^ 0x10000 }", "v ^ 0x50000 }")]);
            assert_eq!(both.rung, Rung::Patch, "{:?}", both.lines);
            live.untouched_but(&["same", "picks"]);
            assert_eq!((live.run(), live.out.unit.fns[two as usize].alias_of()), (LIVE_VALUE + 2 * 0x40000, None));
            // SAFETY: as above.
            unsafe { crate::reload::rollback(up, both.undo.unwrap(), "a test") }.unwrap();
            live.untouched_but(&[]);
            assert_eq!((live.run(), live.out.unit.fns[two as usize].alias_of()), (LIVE_VALUE, Some(one)));

            (live.file, live.text) = (file, LIVE.into());
            let mut edited = Vec::new();
            let mut value = LIVE_VALUE;
            for (from, to, reached, more) in [
                ("v ^ 0x100 }", "v ^ 0x300 }", "copies", 0x200),
                ("STEP: u64 = 0x10;", "STEP: u64 = 0x30;", "folds", 0x20),
                ("n: 0x1000 }", "n: 0x3000 }", "makes", 0x2000),
            ] {
                let out = live.edit(&[(from, to)]);
                assert_eq!(out.rung, Rung::Patch, "{from}: {:?}", out.lines);
                edited.push(reached);
                value += more;
                live.untouched_but(&edited);
                assert_eq!(live.run(), value, "{from}");
            }
            // (an alias is rebuilt with its exemplar)
            let out = live.edit(&[("v ^ 0x10000 }", "v ^ 0x30000 }")]);
            assert_eq!(out.rung, Rung::Patch, "{:?}", out.lines);
            edited.extend(["same", "picks"]);
            live.untouched_but(&edited);
            value += 2 * 0x20000;
            assert_eq!(live.run(), value);
            // What read an answer of the edited body is rebuilt with it, and so is its own reader.
            let out = live.edit(&[("v ^ 0x1000000 }", "v ^ 0x3000000 }")]);
            assert_eq!(out.rung, Rung::Patch, "{:?}", out.lines);
            edited.extend(["asked", "work", "run"]);
            live.untouched_but(&edited);
            assert_eq!(live.run(), value + 0x2000000);
            live.end();
        });
    }

    /// A real-time root of slab code: its arm reads what each body it reaches names and holds their
    /// edits, and no body outside gets a reference record.
    #[test]
    fn an_armed_root_in_live_slabs_holds_what_it_reaches() {
        isolated_test!(an_armed_root_in_live_slabs_holds_what_it_reaches);
        use jit::{realtime::*, RT_ARMED, RT_PINNED};
        with_precompiled_desktop(LIVE, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let mut live = Live::new(&first, boot, LIVE);
            // (`told` is called, and `say` only by the vtable `makes` hands it)
            let reached = ["makes", "told", "say"].map(|n| live.slot(n));
            let plain = live.slot("plain");
            let read = |live: &Live, slot| live.out.unit.code.read().unwrap().refs_at(live.in_slab(slot)).is_some();
            assert!(reached.iter().all(|&s| !read(&live, s)), "a slab's body has no partial record");
            let up = &mut *live.out.unit as *mut Unit;
            // SAFETY: the test owns the Unit, and nothing else runs in it.
            unsafe { jit::set_runtime_unit(up); }
            crate::domain::enter(live.out.unit.syms.dom0());
            with_rt(|rt| { rt.set.push(reached[0]); rt.seen.insert(reached[0]); });
            __relax_realtime_arm(true);
            assert_eq!([&RT_ARMED, &RT_PINNED].map(|n| n.load(Ordering::Acquire)), [1, 1]);
            assert!(reached.iter().all(|&s| read(&live, s)) && !read(&live, plain));
            for slot in reached { assert!(realtime_frozen(&live.out.unit, &[slot]).is_some(), "{slot}"); }
            assert!(realtime_frozen(&live.out.unit, &[plain]).is_none());
            let held = live.edit(&[("{ self.n }", "{ self.n ^ 1 }")]);
            assert!(held.lines.iter().any(|l| l.contains("frozen: ")), "{:?}", held.lines);
            live.untouched_but(&[]);
            // SAFETY: as above.
            unsafe { jit::set_runtime_unit(up); }
            let refs = crate::owner::call(crate::owner::Class::Program, || unsafe { realtime_refs(up, reached[0]) });
            assert!(refs.0.contains(&reached[1]) && refs.0.iter().all(|&s| s != plain), "{refs:?}");
            __relax_realtime_arm(false);
            assert_eq!([&RT_ARMED, &RT_PINNED].map(|n| n.load(Ordering::Acquire)), [0, 0]);
            assert!(realtime_frozen(&live.out.unit, &reached).is_none());

            // An arm that is not pinned (yet) holds every edit while the pool has its directory.
            // Without one it holds them until each slot reached has code with a record.
            with_rt(|rt| rt.pool_unpinned = 1);
            RT_ARMED.store(1, Ordering::Release);
            let frozen = || realtime_frozen(&live.out.unit, &[plain]).is_some();
            assert!(frozen());
            jit::pool_demand::without_directory(live.out.unit.hydrate.pool_bridge().unwrap(), || {
                assert!(!frozen());
                // SAFETY: as above.
                let code = |on| unsafe { (&mut (*up).fns)[reached[0] as usize].set_compiled(on) };
                code(false);
                assert!(frozen(), "a slot without code");
                code(true);
                assert!(!frozen());
                jit::RT_TICKET.fetch_add(1, Ordering::AcqRel);
                assert!(frozen(), "a mark not walked");
                jit::RT_TICKET.fetch_sub(1, Ordering::AcqRel);
            });
            with_rt(|rt| rt.pool_unpinned = 0);
            RT_ARMED.store(0, Ordering::Release);
            // SAFETY: as above.
            unsafe { jit::clear_runtime_unit_for_test(up); }
            live.end();
        });
    }

    /// Slab code names a function by its entry pad. Unverified code that calls such a pointer gets
    /// the function's twin, and a thread anywhere in a pad is found at its body.
    #[test]
    fn a_pad_stands_for_its_function() {
        isolated_test!(a_pad_stands_for_its_function);
        use crate::syms::{relax_alias_entry, set_unit};
        with_precompiled_desktop(LIVE, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let mut live = Live::new(&first, boot, LIVE);
            {
                let t = live.out.unit.code.read().unwrap();
                for &(slot, at) in &live.slab {
                    let pad = live.pad(slot);
                    for pc in (pad..at).step_by(4) {
                        assert_eq!((t.entry_at(pc), t.entry_pad_at(pc), t.padded_at(pc).map(|e| (e.0, e.2))), (None, Some(slot), Some((at, slot))));
                    }
                }
            }
            let slot = live.slab.iter().map(|s| s.0).find(|&i| live.out.unit.hydrate.pool_bridge().unwrap().slot_name(i).unwrap().contains("same")).unwrap();
            let (pad, at) = (live.pad(slot), live.in_slab(slot));
            let up = &mut *live.out.unit as *mut Unit;
            set_unit(up);
            // The owner never selects from the CodeDB: there the slot stays unnamed, and says so.
            assert!(live.out.unit.published_slot_key(slot).is_none());
            crate::owner::call(crate::owner::Class::Program, || {
                // SAFETY: the test owns the Unit, and nothing else runs in it.
                assert!(unsafe { Unit::name_bound_slot(up, slot) }.is_err());
                assert_eq!(relax_alias_entry(pad), pad);
            });
            let twin = relax_alias_entry(pad);
            assert_eq!(relax_alias_entry(twin), twin, "a twin has no twin");
            assert_eq!(Some(twin), live.out.unit.plain_twin_of(slot).map(|t| live.out.unit.slots.callable(t)));
            assert_eq!([at, live.out.unit.slots.thunk(slot)].map(|p| relax_alias_entry(p)), [twin; 2]);
            for inside in [pad + 4, at + 4] { assert_eq!(relax_alias_entry(inside), inside); }
            set_unit(std::ptr::null_mut());
            live.end();
        });
    }

    /// A thread in a slab body of the old layout refuses an edit of it. With none there, the edit
    /// takes, and the old body faults from then on behind a pad that still leads to the new one.
    #[test]
    fn a_layout_edit_ends_the_slab_bodies_it_replaces() {
        isolated_test!(a_layout_edit_ends_the_slab_bodies_it_replaces);
        use std::io::Write;
        use std::os::fd::AsRawFd;
        with_precompiled_desktop(LIVE, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let mut live = Live::new(&first, boot, LIVE);
            let slots = ["take", "wide"].map(|n| live.slot(n));
            let old = slots.map(|i| (live.in_slab(i), live.out.unit.fns[i as usize].code_len));
            let pads = slots.map(|i| live.pad_word(i));
            let layout = [("Wide { a: u64 }", "Wide { b: u64, a: u64 }"), ("{ a: 0x100000 }", "{ b: 0x200000, a: 0x100000 }"), ("pause(); w.a }", "pause(); w.a + w.b }")];

            let (reader, mut writer) = std::io::pipe().unwrap();
            let statics = &live.out.unit.hydrate.pool_bridge().unwrap().boot.storage.statics;
            let out_at = statics.iter().find(|s| s.size == 40).unwrap().address as usize;
            // SAFETY: `OUT` of the Unit's first domain, which nothing else uses now.
            unsafe { ((out_at + 8) as *mut u64).write_volatile(reader.as_raw_fd() as u64); }
            let (at, block, up) = (live.in_slab(live.slot("run")), live.out.unit.syms.dom0(), &mut *live.out.unit as *mut Unit as usize);
            let (tell, entered) = std::sync::mpsc::channel();
            let paused = std::thread::Builder::new().name("paused".into()).spawn(move || {
                tell.send(()).unwrap();
                // SAFETY: the test keeps the Unit until this thread is joined, and `at` takes no argument.
                unsafe { call_jit_in(up as *mut Unit, block, at, 0) }.map(|_| ()).map_err(|e| e.message)
            }).unwrap();
            entered.recv().unwrap();
            let inside = || crate::owner::call(crate::owner::Class::Program, || crate::invalid::frame_in(&live.out.unit, &slots.into_iter().collect())).unwrap();
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while inside().is_none() {
                assert!(std::time::Instant::now() < end, "the thread never got to `take`");
                std::thread::yield_now();
            }
            let text = live.text.clone();
            let refused = live.edit(&layout);
            assert!(refused.lines.iter().any(|l| l.contains("struct `Wide` changed its layout") && l.contains("its frame")), "{:?}", refused.lines);
            live.untouched_but(&[]);
            writer.write_all(&[1]).unwrap();
            paused.join().unwrap().unwrap();
            // SAFETY: as above.
            unsafe { ((out_at + 8) as *mut u64).write_volatile(0); }
            assert_eq!(live.run(), LIVE_VALUE);

            live.text = text;
            let out = live.edit(&[layout[0], layout[1], ("pause(); w.a }", "pause(); w.b + w.a }")]);
            assert_eq!(out.rung, crate::reload::Rung::Patch, "{:?}", out.lines);
            live.untouched_but(&["take", "wide"]);
            for ((slot, (at, len)), open) in slots.into_iter().zip(old).zip(pads) {
                let stale = crate::stale::lookup(at).expect("a stale range");
                assert_eq!((stale.lo, stale.hi), (at, at + u64::from(len)));
                // SAFETY: the body's pages stay readable.
                let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, len as usize) };
                assert!(bytes.chunks(4).all(|w| w == &crate::invalid::TRAP[..w.len()]));
                let (pad, now) = (live.pad(slot), word_of(&live.out, slot));
                let word = live.pad_word(slot);
                assert!(word != open && [now, live.out.unit.slots.thunk(slot)].iter().any(|&to| heads::jump(pad, to) == Some(word)), "the pad leads to the new body");
            }
            assert_eq!(live.run(), LIVE_VALUE + 0x200000);
            live.end();
        });
    }

    /// Whether the page at `at` can be read, written and executed.
    #[cfg(target_os = "linux")]
    fn rights(at: u64) -> (bool, bool, bool) {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        maps.lines().find_map(|line| {
            let (span, rest) = line.split_once(' ')?;
            let (from, to) = span.split_once('-')?;
            let [from, to] = [from, to].map(|v| u64::from_str_radix(v, 16).unwrap());
            (from..to).contains(&at).then(|| (rest.starts_with('r'), rest[1..].starts_with('w'), rest[2..].starts_with('x')))
        }).expect("a mapped page")
    }

    /// Whether the page at `at` can be read, written and executed.
    #[cfg(target_vendor = "apple")]
    fn rights(at: u64) -> (bool, bool, bool) {
        let (from, _, rights) = os::mem::vm_region(at).unwrap();
        assert!(from <= at);
        (rights & 1 != 0, rights & 2 != 0, rights & 4 != 0)
    }

    #[test]
    fn objects_share_no_byte_and_stay_in_one_slabs_statics() {
        let mut taken = Taken::default();
        for (at, size, free) in [(64, 8, true), (72, 1, true), (71, 1, false), (60, 5, false), (60, 4, true), (56, 100, false), (73, 0, true), (73, 1, false), (u64::MAX, 2, false)] {
            assert_eq!(taken.take(at, size), free, "{size} bytes at {at}");
        }
        let regions = [64..100, 128..140];
        for (at, size, fits) in [(64, 36, true), (64, 37, false), (90, 40, false), (100, 1, false), (128, 12, true), (139, 2, false), (63, 1, false), (130, u64::MAX, false)] {
            assert_eq!(in_one(&regions, at, size), fits, "{size} bytes at {at}");
        }
    }

    /// A digest says that a record is whole, not that it fits.
    #[test]
    fn a_record_that_does_not_fit_declines_the_slabs() {
        isolated_test!(a_record_that_does_not_fit_declines_the_slabs);
        with_precompiled_desktop(APP, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build(boot, &dir);
            let app = &boot.seal.key.app_id_digest;
            let path = dir.join(slab_build::launch_name(app));
            let whole = std::fs::read(&path).unwrap();
            let l = Launch::decode(&whole).unwrap();
            let open = |l: Launch<'_>| {
                std::fs::write(&path, l.encode().unwrap()).unwrap();
                Files::open(&dir, app, false).err()
            };
            let with = |bytes: &[u8], at: usize, v: u32| { let mut b = bytes.to_vec(); b[at..at + 4].copy_from_slice(&v.to_le_bytes()); b };
            let bad = |what: &str| Some(format!("a launch record with bad {what}"));
            assert_eq!(open(l), None);

            let n = words(l.slots).count() as u32;
            let (i, body) = words(l.slots).enumerate().find(|&(_, at)| at != Launch::NONE && at & Launch::APP != 0).unwrap();
            for at in [Launch::APP, Launch::APP | 4, body + 4, body + heads::SIZE as u32, Launch::NONE - 1, 0x7fff_fff0] {
                assert_eq!(open(Launch { slots: &with(l.slots, i * 4, at), ..l }), bad("slots"), "{at:x}");
            }
            // Two slots with one pad, which threads would write at once.
            let (other, _) = words(l.slots).enumerate().filter(|&(_, at)| at != Launch::NONE && at & Launch::APP != 0).nth(1).unwrap();
            assert_eq!(open(Launch { slots: &with(l.slots, other * 4, body), ..l }), bad("entry pads"));
            assert_eq!(open(Launch { owners: [l.owners[0], &with(l.owners[1], 0, n)], ..l }), bad("owners"));
            for statics_end in [0, FIRST_FREE - 1, FIRST_FREE] { assert_eq!(open(Launch { statics_end, ..l }), bad("statics")); }
            for off in [0, FIRST_FREE - 1, l.statics_end, u32::MAX] {
                assert_eq!(open(Launch { statics: &with(l.statics, Id::LEN, off), ..l }), bad("statics"), "{off}");
            }
            assert_eq!(open(Launch { statics: &l.statics[..Launch::PLACE].repeat(2), ..l }), bad("statics"));
            let (k, tag) = (0..2).find_map(|k| Some((k, word(l.imports[k], 0)?))).unwrap();
            for other in [Bound::Address, Bound::Slot].into_iter().map(|b| b as u32).filter(|&b| b != tag).chain([99]) {
                let mut row = with(l.imports[k], 0, other);
                row[4..8].copy_from_slice(&n.to_le_bytes());
                let mut imports = l.imports;
                imports[k] = &row;
                assert_eq!(open(Launch { imports, ..l }), bad("imports"), "{other}");
            }

            // An address out of what is loaded is in no pointer and no import, whichever slab has it.
            open(l);
            for (k, kind) in [SlabKind::Base, SlabKind::App].into_iter().enumerate() {
                let path = dir.join(slab_build::slab_name(kind, &l.keys[k]));
                let whole = std::fs::read(&path).unwrap();
                let v = SlabView::parse(&whole).unwrap();
                let opened = |v: &SlabView<'_>| {
                    let mut bytes = Vec::new();
                    v.encode(&mut bytes).unwrap();
                    std::fs::write(&path, bytes).unwrap();
                    Files::open(&dir, app, false).err()
                };
                let base = std::fs::read(dir.join(slab_build::slab_name(SlabKind::Base, &l.keys[0]))).unwrap();
                let base = SlabView::parse(&base).unwrap();
                let (code, iat) = (base.segment(SlabSegment::Code).unwrap(), base.segment(SlabSegment::IatGot).unwrap());
                let outside = Some("a slab with an address out of range".to_string());
                let domain = [(FIRST_FREE, None), (l.statics_end, None), (FIRST_FREE - 1, outside.clone()), (l.statics_end + 1, outside.clone()), (u32::MAX, outside.clone())];
                let in_base = [(code.off as u32, None), ((iat.off + iat.len) as u32, None), (code.off as u32 - 1, outside.clone()), ((iat.off + iat.len) as u32 + 1, outside.clone()), (u32::MAX, outside)];
                let mut rows = v.rwdata_fixups.iter().collect::<Vec<_>>();
                if rows.is_empty() && v.rwdata.len() >= 8 { rows.push(SlabFixup { off: 0, kind: FixupKind::Domain, target_off: FIRST_FREE }); }
                for (to, want) in domain {
                    let Some(row) = rows.first_mut() else { break };
                    (row.kind, row.target_off) = (FixupKind::Domain, to);
                    assert_eq!(opened(&SlabView { rwdata_fixups: SlabRows::Items(&rows), ..v }), want, "{kind:?}, {to:x} of the block");
                }
                if kind == SlabKind::App {
                    let mut rows = v.base_relocs.iter().collect::<Vec<_>>();
                    if rows.is_empty() { rows.push(SlabFixup { off: 0, kind: FixupKind::BaseAddr, target_off: 0 }); }
                    for (to, want) in in_base {
                        (rows[0].kind, rows[0].target_off) = (FixupKind::BaseAddr, to);
                        assert_eq!(opened(&SlabView { base_relocs: SlabRows::Items(&rows), ..v }), want, "{to:x} of Base");
                    }
                }
                std::fs::write(&path, &whole).unwrap();
            }

            // The launch then links from the pool.
            open(Launch { slots: &with(l.slots, i * 4, body + 4), ..l });
            let mut out = launch(boot, &first, &dir);
            assert!(!runs_slabs(&out.unit) && wanted());
            let (entry, block) = (out.unit.entry(out.main), out.unit.syms.dom0());
            assert_eq!(call(&mut out, entry, block), Ok(6021 + 6042));
            // Only the static's own record tells that its place is not aligned: that link fails,
            // with nothing written there.
            open(Launch { statics: &with(l.statics, Id::LEN, word(&l.statics[Id::LEN..], 0).unwrap() + 1), ..l });
            assert!(launch_offered(boot, &first, Offer::open(&dir, &boot.seal, false, || Some(1))).is_err_and(|e| e.contains("slab static place")));

            // So it does where two statics have one place.
            if l.statics.len() > Launch::PLACE {
                let at = word(&l.statics[Id::LEN..], 0).unwrap();
                open(Launch { statics: &with(l.statics, Launch::PLACE + Id::LEN, at), ..l });
                assert!(launch_offered(boot, &first, Offer::open(&dir, &boot.seal, false, || Some(1))).is_err_and(|e| e.contains("slab static place")));
            }

            // Slabs for another process's key are wanted again.
            std::fs::write(&path, &whole).unwrap();
            wanted();
            for (kind, key) in [SlabKind::Base, SlabKind::App].into_iter().zip(&l.keys) {
                let path = dir.join(slab_build::slab_name(kind, key));
                let bytes = std::fs::read(&path).unwrap();
                let mut v = SlabView::parse(&bytes).unwrap();
                v.tls.key ^= 8;
                let mut other = Vec::new();
                v.encode(&mut other).unwrap();
                std::fs::write(&path, other).unwrap();
            }
            assert!(!runs_slabs(&launch(boot, &first, &dir).unit) && wanted());
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// A pthread key's number is the process's own, so a slab built by another names another one.
    #[test]
    fn slabs_built_under_another_thread_local_key_run() {
        isolated_test!(slabs_built_under_another_thread_local_key_run);
        with_precompiled_desktop(APP, |first, boot| {
            let Some(tls) = jit::cache_target::slab_tls().filter(|_| os::mem::seal_kind() != os::mem::Seal::None) else { return };
            let dir = temp();
            let key = match tls.key { Key::Pooled(k) => Key::Pooled(k ^ 8), Key::Arm64ByteOffset(k) => Key::Arm64ByteOffset(k ^ 8), Key::X64Disp(d) => Key::X64Disp(d ^ 8) };
            let pin = &*boot.lease;
            slab_build::materialize(pin, pin, pin.selector().current, &boot.seal, &Default::default(), slab_build::HostTls { key, ..tls }, &dir, 2, &NeverCancel).unwrap().unwrap();
            let path = dir.join(slab_build::launch_name(&boot.seal.key.app_id_digest));
            let record = std::fs::read(&path).unwrap();
            let l = Launch::decode(&record).unwrap();
            let k = l.tls_keys.iter().position(|k| !k.is_empty()).expect("the app has statics");
            // Keys that overlap or do not ascend, which threads would write at once, or past the code.
            let at = word(l.tls_keys[k], 0).unwrap();
            for bad in [vec![at, at], vec![at, at + key_width(key) - 1], vec![at + 64, at], vec![at, u32::MAX]] {
                let bad: Vec<u8> = bad.into_iter().flat_map(u32::to_le_bytes).collect();
                let mut tls_keys = l.tls_keys;
                tls_keys[k] = &bad;
                std::fs::write(&path, Launch { tls_keys, ..l }.encode().unwrap()).unwrap();
                let mut files = Offer::open(&dir, &boot.seal, false, || Some(1)).unwrap().take(&boot.seal, l.image).unwrap().unwrap();
                files.start(&first.unit, tls.key, 2).unwrap();
                assert_eq!(files.band.as_mut().unwrap().join(), Err("a launch record with bad thread-local keys".into()));
                assert!(wanted());
            }
            std::fs::write(&path, &record).unwrap();
            let mut out = launch(boot, &first, &dir);
            assert!(runs_slabs(&out.unit) && !wanted());
            let (entry, block) = (out.unit.entry(out.main), out.unit.syms.dom0());
            assert_eq!([call(&mut out, entry, block), call(&mut out, entry, block)], [Ok(6021 + 6042), Ok(6023 + 6054)]);
            std::fs::remove_dir_all(&dir).unwrap();
        });

        // ldr x16, [x17, #0x340]
        let ldr = 0xf940_0000u32 | 0x68 << 10 | 17 << 5 | 16;
        let to = |k| rekey(&ldr.to_le_bytes(), 0, 0x340, Key::Arm64ByteOffset(k)).map(|(b, _)| u32::from_le_bytes(*b.first_chunk().unwrap()));
        assert_eq!((to(0x348), to(0x341), to(1 << 15)), (Some(ldr + (1 << 10)), None, None));
        assert_eq!(rekey(&ldr.to_le_bytes(), 0, 0x348, Key::Arm64ByteOffset(0x340)), None);
        assert_eq!(rekey(&(-64i32).to_le_bytes(), 0, -64i64 as u64, Key::X64Disp(-72)).unwrap().0[..4], (-72i32).to_le_bytes());
        assert_eq!(rekey(&[1; 8], 1, 0, Key::Pooled(3)), None);
    }

    /// Slab code names the places of its thread-locals. Beside a program that has them, it gets a
    /// block of its own on each thread.
    #[test]
    fn slabs_beside_another_program_have_thread_locals_of_their_own() {
        isolated_test!(slabs_beside_another_program_have_thread_locals_of_their_own);
        let src = r#"#![no_std]
            #![feature(thread_local)]
            #[thread_local] static mut COUNT: u64 = 7;
            static mut OUT: [u64; 5] = [0; 5];
            static STEP: [u64; 6] = [1; 6];
            #[inline(never)] fn next() -> u64 { unsafe { COUNT += STEP[(COUNT & 7) as usize % 6]; STEP[(COUNT % 11) as usize - 4] + COUNT - 1 } }
            pub extern "C" fn main() -> u64 { let v = next() * 10 + next(); unsafe { OUT[(v - 88) as usize] = v; OUT[0] = v; } v }
        "#;
        with_precompiled_desktop(src, |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build(boot, &dir);
            let mut out = launch(boot, &first, &dir);
            assert!(runs_slabs(&out.unit) && !wanted());
            assert!(first.unit.tls_layout.is_none() && out.unit.tls_layout.is_some());
            let sites = |out: &PoolLinkOutcome| out.unit.sites.lock().unwrap().iter().map(|s| (s.file, s.pos, s.msg.clone())).collect::<Vec<_>>();
            assert_eq!(sites(&out), sites(&first));
            let (entry, block) = (out.unit.entry(out.main), out.unit.syms.dom0());
            assert_eq!(call(&mut out, entry, block), Ok(89));
            // A block with no room left for them at all is no reason to go without the slabs either.
            let mut size = super::super::TLS_CAP as u32;
            while size != 0 {
                if super::super::TLS_NEXT.load(Ordering::Relaxed) + size <= super::super::TLS_CAP as u32 { super::super::runtime::tls_block_alloc(size, 1); }
                size /= 2;
            }
            let mut full = launch(boot, &first, &dir);
            assert!(runs_slabs(&full.unit) && full.unit.tls_layout.is_some());
            let block = full.unit.syms.dom0();
            let entry = full.unit.entry(full.main);
            assert_eq!(call(&mut full, entry, block), Ok(89));
            drop(full);
            let (up, gate, session) = (&mut *out.unit as *mut Unit, out.unit.hydrate.clone(), out.unit.session.clone());
            gate.request(jit::HydrateDemand::Host);
            // SAFETY: the test owns the Unit, and nothing else runs in it.
            let live = unsafe { boot.hydrate(&session, up, &gate) };
            assert!(live.is_ok(), "{:?}", live.err());
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// The app, with what a Base that Units share has to do beside it. `main` runs none of it.
    /// What goes on until its run ends tells so by a byte in the pipe `told`. `waits` writes more
    /// than a pipe holds: once its first byte is out, it is in that call.
    fn shared_app() -> String {
        APP.replacen("pub extern \"C\" fn main() -> u64 {", r#"
        extern "C" {
            fn write(fd: i32, from: *const u8, n: usize) -> isize;
            fn pthread_create(t: *mut u64, attr: *const u8, f: extern "C" fn(*mut u8) -> *mut u8, arg: *mut u8) -> i32;
        }
        static mut ROOMY: [u8; 262144] = [0; 262144];
        #[repr(C)] struct With { told: u64, then: u64, host: extern "C" fn(u64, u64, u64) -> u64 }
        #[inline(never)] fn bad() { unsafe { OUT[0] = guarded(9); } }
        #[inline(never)] fn spins(w: &With) { unsafe { write(w.told as i32, &raw const ROOMY as *const u8, 1); loop { OUT[2] ^= 1; } } }
        #[inline(never)] fn waits(w: &With) { unsafe { loop { write(w.told as i32, &raw const ROOMY as *const u8, 262144); } } }
        extern "C" fn child(w: *mut u8) -> *mut u8 { spins(unsafe { &*(w as *const With) }); w }
        #[inline(never)] fn starts(w: &With) { unsafe { pthread_create(&raw mut OUT[1], 0 as *const u8, child, w as *const With as *mut u8); loop { OUT[0] ^= 1; } } }
        #[inline(never)] fn nests(w: &With) { loop { (w.host)(w.then, w as *const With as u64, 0); } }
        extern "C" fn told(x: *mut u64) { unsafe { *x += 1; } }
        extern "C" fn no_host(x: u64, _y: u64, _z: u64) -> u64 { x }
        pub extern "C" fn main() -> u64 { if unsafe { OUT[4] } == 1 {
            let w = With { told: 0, then: 0, host: no_host };
            bad(); spins(&w); waits(&w); starts(&w); nests(&w);
            unsafe { told(&raw mut OUT[1]); }
        }"#, 1)
    }

    /// As [`build`], of an app whose crate no edit reaches: all but its roots are in Base.
    fn build_shared(boot: &desktop::Candidate, first: &PoolLinkOutcome, dir: &Path) {
        let (pin, tls) = (&*boot.lease, jit::cache_target::slab_tls().unwrap());
        let krate = first.unit.hydrate.pool_bridge().unwrap().boot.launch.root.0;
        slab_build::materialize(pin, pin, pin.selector().current, &boot.seal, &std::iter::once(krate).collect(), tls, dir, 2, &NeverCancel).unwrap().unwrap();
    }

    fn resident(out: &PoolLinkOutcome) -> Option<Arc<ResidentBase>> {
        out.unit.code.read().unwrap().slab.as_ref().unwrap().0._resident_base.clone()
    }

    fn places(out: &PoolLinkOutcome) -> [u64; 2] {
        let t = out.unit.code.read().unwrap();
        t.slab.as_ref().unwrap().slabs.each_ref().map(|s| s.code.start)
    }

    fn loads() -> usize { RESIDENT_BASE_LOADS.load(Ordering::Relaxed) }

    const OUT_OF_BOUNDS: &str = "index out of bounds: the len is 6 but the index is 9";

    #[test]
    fn units_run_one_base_and_it_goes_with_the_last() {
        isolated_test!(units_run_one_base_and_it_goes_with_the_last);
        with_precompiled_desktop(&shared_app(), |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build_shared(boot, &first, &dir);
            let mut one = launch(boot, &first, &dir);
            assert!(runs_slabs(&one.unit) && !wanted());
            assert_eq!((resident_base_count(), loads()), (1, 1));
            let mut two = launch(boot, &first, &dir);
            assert!(runs_slabs(&two.unit) && !wanted());
            assert_eq!((resident_base_count(), loads()), (1, 1), "the second writes none");
            let base = resident(&one).unwrap();
            assert!(Arc::ptr_eq(&base, &resident(&two).unwrap()));
            drop(base);
            let [a, b] = [places(&one), places(&two)];
            assert!(a[0] == b[0] && a[1] != b[1], "{a:x?}, {b:x?}");
            let names = ["bad", "drops", "again"].map(|n| slot(&one.unit, n));
            let [bad, drops, again] = names.map(|i| word_of(&one, i));
            assert_eq!(names.map(|i| word_of(&two, i)), [bad, drops, again]);
            for at in [bad, drops, again] { assert!(at >= a[0] && in_resident_code(at) && !one.unit.owns_code(at)); }

            // Each has its own statics, by code that both run.
            for out in [&mut one, &mut two] {
                let (entry, block) = (out.unit.entry(out.main), out.unit.syms.dom0());
                assert_eq!([call(out, entry, block), call(out, entry, block)], [Ok(6021 + 6042), Ok(6023 + 6054)]);
            }
            // So has a thread that starts there.
            let (up_one, up_two) = (std::ptr::from_ref(&*one.unit), std::ptr::from_ref(&*two.unit));
            // SAFETY: both Units live.
            let runs = |u: *const Unit, domain| unsafe { (*u).runs_entry(again, domain, None) };
            let [dom_one, dom_two] = [&one, &two].map(|o| o.unit.syms.dom0());
            assert_eq!([runs(up_one, dom_one), runs(up_one, dom_two), runs(up_two, dom_one), runs(up_two, dom_two)], [true, false, false, true]);
            // (a domain that is no Unit's first is of the Unit it is registered for)
            // SAFETY: as above.
            let owned = |u: *const Unit, owner| unsafe { (*u).runs_entry(again, 0x1000, owner) };
            assert_eq!([owned(up_one, Some(up_one)), owned(up_one, Some(up_two)), owned(up_one, None)], [true, false, false]);

            // A panic in it runs the guards of the Unit it is in, with the other there or gone.
            let panics = |out: &mut PoolLinkOutcome| {
                let block = out.unit.syms.dom0();
                let dropped = call(out, drops, block).unwrap();
                assert_eq!(call(out, bad, block), Err(OUT_OF_BOUNDS.into()));
                assert_eq!(call(out, drops, block), Ok(dropped + 1), "the guard ran once");
            };
            panics(&mut two);
            panics(&mut one);
            let in_code = |u: &PoolLinkOutcome| {
                let up = std::ptr::from_ref(&*u.unit).cast_mut();
                // SAFETY: the Unit outlives its turn as the thread's.
                unsafe {
                    jit::set_runtime_unit(up);
                    let is = jit::in_jit_code(bad);
                    jit::clear_runtime_unit_for_test(up);
                    is
                }
            };
            assert!(in_code(&two));
            drop(one);
            assert!(in_code(&two) && resident_base_count() == 1);
            panics(&mut two);
            drop(two);
            assert!(!in_resident_code(bad) && !in_code(&first));
            assert_eq!(resident_base_count(), 0);

            let mut three = launch(boot, &first, &dir);
            assert_eq!((resident_base_count(), loads()), (1, 2));
            let (entry, block) = (three.unit.entry(three.main), three.unit.syms.dom0());
            assert_eq!(call(&mut three, entry, block), Ok(6021 + 6042));
            // What a run's end resets leaves a Base that is live to those who run it.
            let at = word_of(&three, names[0]);
            // SAFETY: nothing runs, and no load is under way.
            unsafe { reset_statics(); }
            assert!(in_resident_code(at) && resident_base_count() == 1);
            drop(three);
            assert!(!in_resident_code(at) && resident_base_count() == 0);
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    #[test]
    fn launches_at_once_write_one_base() {
        isolated_test!(launches_at_once_write_one_base);
        struct Across<T>(T);
        // SAFETY: the test alone has what it sends, and each thread launches a Unit of its own.
        unsafe impl<T> Send for Across<T> {}
        // SAFETY: as above, a launch only reads what the two share.
        unsafe impl<T> Sync for Across<T> {}
        with_precompiled_desktop(&shared_app(), |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build_shared(boot, &first, &dir);
            let (with, start) = (Across((boot, &first, &dir)), std::sync::Barrier::new(2));
            let launches = || {
                let with = &with;
                let (boot, first, dir) = with.0;
                start.wait();
                Across(launch(boot, first, dir))
            };
            let [one, two] = std::thread::scope(|s| [s.spawn(launches), s.spawn(launches)].map(|t| t.join().unwrap().0));
            assert_eq!((resident_base_count(), loads()), (1, 1));
            let at = places(&one)[0];
            assert!(at == places(&two)[0] && in_resident_code(at));
            drop(one);
            assert!(resident_base_count() == 1 && in_resident_code(at));
            drop(two);
            assert!(resident_base_count() == 0 && !in_resident_code(at));
            let mut three = launch(boot, &first, &dir);
            assert!(runs_slabs(&three.unit) && resident(&three).is_some());
            let (entry, block) = (three.unit.entry(three.main), three.unit.syms.dom0());
            assert_eq!(call(&mut three, entry, block), Ok(6021 + 6042));
            drop(three);
            std::fs::remove_dir_all(&dir).unwrap();
        });

        // One that fails, by a panic too, lets those that wait for it go on by themselves.
        let key = BaseKey { slab_key: Id::ZERO, bound_iat_digest: Id::ZERO, tls_key: 0, page_size: 1 };
        for panics in [false, true] {
            let (told, waits) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || resident_base(key, || {
                told.send(()).unwrap();
                while !residents().iter().any(|(_, e)| matches!(e, ResidentEntry::Loading(w) if Arc::strong_count(w) == 3)) { std::thread::yield_now(); }
                if panics { std::panic::resume_unwind(Box::new("a test")); }
                None
            }).is_none());
            waits.recv().unwrap();
            assert!(resident_base(key, || unreachable!("another writes it")).is_none());
            assert_eq!(writer.join().is_err(), panics);
            assert_eq!(resident_base_count(), 0);
        }
    }

    #[test]
    fn a_base_that_names_its_unit_is_the_units_own() {
        isolated_test!(a_base_that_names_its_unit_is_the_units_own);
        with_precompiled_desktop(&shared_app(), |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            // No code in Base.
            build(boot, &dir);
            let mut out = launch(boot, &first, &dir);
            let (entry, block) = (out.unit.entry(out.main), out.unit.syms.dom0());
            assert!(runs_slabs(&out.unit) && resident(&out).is_none() && call(&mut out, entry, block) == Ok(6021 + 6042));
            assert_eq!((resident_base_count(), loads()), (0, 0));
            drop(out);
            std::fs::remove_dir_all(&dir).unwrap();

            // An address in the Unit's memory, whoever it is of. (`first` is a Unit with a band too)
            build_shared(boot, &first, &dir);
            let path = dir.join(slab_build::launch_name(&boot.seal.key.app_id_digest));
            let record = std::fs::read(&path).unwrap();
            let l = Launch::decode(&record).unwrap();
            let (u, n) = (&*first.unit, first.unit.fns.len());
            let tls = jit::cache_target::slab_tls().unwrap().key;
            for (to, shared) in [(u.exec_base, false), (u.rw_end - 8, false), (u.syms.dom0(), false), (u.rt.panic_bounds, true), (jit::slab_load::live as *const () as usize as u64, true)] {
                let mut files = Offer::open(&dir, &boot.seal, false, || Some(1)).unwrap().take(&boot.seal, l.image).unwrap().unwrap();
                files.start(u, tls, 2).unwrap();
                files.bind(u, n, &|_| Some(to)).unwrap();
                assert_eq!(resident_base_count(), usize::from(shared), "{to:x}");
                let band = files.band.as_ref().unwrap();
                assert_eq!((matches!(band.base, BasePlace::Shared(_)), in_resident_code(band.starts[0])), (shared, shared));
            }
            assert_eq!(resident_base_count(), 0, "a load that stops lets it go");

            // A slot. The one that replaces the panic's import is not called.
            let files = Offer::open(&dir, &boot.seal, false, || Some(1)).unwrap().take(&boot.seal, l.image).unwrap().unwrap();
            let panics = |i: &IatImport, row: &[u8]| i.kind == IatKind::Runtime && word(row, 0).and_then(Bound::of) == Some(Bound::Symbol);
            let row = files.slabs[0].iat.iter().zip(l.imports[0].chunks_exact(Launch::IMPORT)).position(|(i, row)| panics(&i, row)).unwrap() * Launch::IMPORT;
            drop(files);
            let mut base = l.imports[0].to_vec();
            base[row..][..4].copy_from_slice(&(Bound::Slot as u32).to_le_bytes());
            base[row + 4..][..4].copy_from_slice(&0u32.to_le_bytes());
            std::fs::write(&path, Launch { imports: [&base, l.imports[1]], ..l }.encode().unwrap()).unwrap();
            let before = loads();
            let out = launch(boot, &first, &dir);
            assert!(runs_slabs(&out.unit) && !wanted() && resident(&out).is_none());
            assert_eq!((resident_base_count(), loads()), (0, before));
            drop(out);
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// A Base to share is a convenience: it takes none of the last places for code, which the next
    /// Units need, and a launch that finds no room is not the last to look.
    #[test]
    fn a_base_is_shared_again_once_there_is_room() {
        isolated_test!(a_base_is_shared_again_once_there_is_room);
        with_precompiled_desktop(&shared_app(), |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build_shared(boot, &first, &dir);
            let page = os::mem::page_size() as usize;
            let taken: Vec<_> = std::iter::from_fn(|| os::mem::try_reserve_spare_band(page)).collect();
            let mut out = launch(boot, &first, &dir);
            assert!(!taken.is_empty() && runs_slabs(&out.unit) && resident(&out).is_none() && SHARED_GLUE.get().is_none());
            let (entry, block) = (out.unit.entry(out.main), out.unit.syms.dom0());
            assert_eq!(call(&mut out, entry, block), Ok(6021 + 6042));
            drop(taken);
            let out = launch(boot, &first, &dir);
            assert!(runs_slabs(&out.unit) && resident(&out).is_some());
            drop(out);
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// A Base of the Unit's own finds room behind App, past what a branch reaches.
    #[test]
    fn a_large_base_of_its_own_goes_behind_app() {
        isolated_test!(a_large_base_of_its_own_goes_behind_app);
        with_precompiled_desktop(APP, |first, _| {
            let u = &*first.unit;
            if u.sealed_end == 0 { return; }
            u.sealed_next.store(u.sealed_end, Ordering::Release);
            let (page, app, base) = (os::mem::page_size(), 1 << 20, 140 << 20);
            let at = take_band(u, app, page, false, base).unwrap();
            let behind = take_band(u, base, page, true, 0).unwrap();
            assert!(behind >= at + app && os::mem::sealed_code(behind + base - 1));
        });
    }

    /// A thread-local's destructor in shared code does not run for a run that ends, and does for the
    /// others.
    #[test]
    fn an_ended_runs_destructors_stay_out_of_a_shared_base() {
        isolated_test!(an_ended_runs_destructors_stay_out_of_a_shared_base);
        with_precompiled_desktop(&shared_app(), |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build_shared(boot, &first, &dir);
            let [ends, lives] = [launch(boot, &first, &dir), launch(boot, &first, &dir)];
            let told = word_of(&ends, slot(&ends.unit, "told"));
            assert!(in_resident_code(told) && told == word_of(&lives, slot(&lives.unit, "told")));
            let blocks = [&ends, &lives].map(|o| o.unit.syms.dom0());
            let ran = std::thread::spawn(move || {
                use crate::domain_threads::{finish, key_create, key_set};
                let ran = [const { AtomicU64::new(0) }; 4];
                let mut count = ran.iter();
                for block in blocks {
                    crate::domain::enter(block);
                    for late in [0, 1] { key_set(key_create(told as usize, late), count.next().unwrap().as_ptr().cast()); }
                }
                crate::domain::note_ending(blocks[0], true);
                // SAFETY: the thread's own block. The destructor adds to the count it is given.
                unsafe { finish(jit::tls_block()); }
                crate::domain::note_ending(blocks[0], false);
                ran.map(AtomicU64::into_inner)
            }).join().unwrap();
            assert_eq!(ran, [0, 0, 1, 1]);
            drop((ends, lives));
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// The code goes on for the others: a thread of the run that ends leaves it all the same, whether
    /// it runs there, waits in a call that it makes again after each interruption, was started there
    /// by the system's own call, or is below a recovery point that the code would set again.
    #[test]
    fn a_run_ends_in_a_base_that_others_go_on_in() {
        isolated_test!(a_run_ends_in_a_base_that_others_go_on_in);
        with_precompiled_desktop(&shared_app(), |first, boot| {
            if os::mem::seal_kind() == os::mem::Seal::None || jit::cache_target::slab_tls().is_none() { return; }
            let dir = temp();
            build_shared(boot, &first, &dir);
            let mut other = launch(boot, &first, &dir);
            let caught = jit::unwind::rt_catch_panic as *const () as usize as u64;
            let thread = jit::unwind::rt_thread_run as *const () as usize as u64;
            for (name, host) in [("spins", 0), ("waits", 0), ("starts", 0), ("nests", caught), ("nests", thread)] {
                let mut out = launch(boot, &first, &dir);
                assert!(Arc::ptr_eq(&resident(&out).unwrap(), &resident(&other).unwrap()));
                let [at, spins] = [name, "spins"].map(|n| word_of(&out, slot(&out.unit, n)));
                assert!(in_resident_code(at) && in_resident_code(spins));
                let (up, gate, session) = (&mut *out.unit as *mut Unit, out.unit.hydrate.clone(), out.unit.session.clone());
                gate.request(jit::HydrateDemand::Host);
                // SAFETY: the test owns the Unit, and nothing else runs in it.
                let _live = unsafe { boot.hydrate(&session, up, &gate) }.unwrap();
                let (pipe, told) = std::io::pipe().unwrap();
                // (the app's `With`)
                let with = [std::os::fd::AsRawFd::as_raw_fd(&told) as u64, spins, host];
                let (id, block, main) = crate::domain::teardown_tests::launch_with(&mut out.unit, at, None, with.as_ptr() as u64);
                assert_eq!(crate::domain::unit_of(block), Some(up.cast_const()));
                let (send, there) = std::sync::mpsc::channel();
                let mut reads = pipe.try_clone().unwrap();
                std::thread::spawn(move || send.send(std::io::Read::read_exact(&mut reads, &mut [0])));
                there.recv_timeout(std::time::Duration::from_secs(20)).expect("it runs").unwrap();
                // (the thread's unit is its own, not the process's)
                let (drops, block) = (word_of(&other, slot(&other.unit, "drops")), other.unit.syms.dom0());
                assert_eq!(call(&mut other, drops, block), Ok(0), "{name}");
                let end = crate::domain::end_run(up, std::time::Duration::from_secs(10));
                assert!(end.left.is_empty(), "{name}: {:?}", end.left);
                main.join().unwrap();
                assert!(crate::domain::still_owned(id).is_none(), "{name}");
                assert_eq!(call(&mut other, drops, block), Ok(0), "{name}");
                drop((pipe, told));
            }
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }
}
