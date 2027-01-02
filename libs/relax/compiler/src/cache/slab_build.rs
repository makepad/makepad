//! Builds the Base and App slabs (`relax_pool_wire::slab`) of a precompiled app from its pool.
//!
//! The pool stays the only source: a slab is a function of the pool's records, so losing `slabs/`
//! costs a rebuild and nothing else. [`Plan`] decides from the records alone which slab holds what
//! and gives both slabs their keys; [`Plan::build`] links them, to the same bytes on any number of
//! workers. A record a slab cannot hold exactly is left out: its callers reach it through an
//! import named by its symbol, and the side file says why.
//!
//! Base holds the functions that name only immutable crates, and what those need. Everything else
//! is App's, and each App function has a pad before its body: an edit can change even a dependency's
//! generic code, through a type of the workspace.
//!
//! Statics have one offset in the domain's block, whichever slab names them: Base's start at
//! [`FIRST_FREE`], App's at the next multiple of [`DOMAIN_ALIGN`]. The thread-local windows of the
//! two slabs are adjacent, Base's first.
//!
//! [`Launch`] says how the numbers of the app's image page and the slabs' go together. A launch puts
//! the statics and thread-locals where the slabs have them, for their code and the pool's alike.
#![forbid(unsafe_code)]

use crate::aot_unwind::{self, FrameKind};
use crate::cache::pool_app::{self, ArchiveApp, ReleaseArchive};
use crate::cache::pool_data::{self, ImageObjects, ImportKind, PoolSymDesc, TlsForm};
use crate::cache::pool_desktop::DesktopPool;
use crate::cache::pool_index::{newest_image, parallel, parallel_with, IndexBytes, MappedImage, ProjectedPage};
use crate::cache::pool_pack::{self, PackRecord, PackStream, PoolOpError, WireSha};
use crate::cache::pool_reloc::{IatWord, Key, SlabEnv, SlabFn, SlabLinker, SlabLocal, SlabPart, SlabPlace, SlabRefs, SlabRelocError, SlabTables, Veneer};
use crate::cache::pool_symbols::{Node, SymArena, SymRef};
use crate::cache::{image, pool_dag, pool_identity::DefPathId, pool_io};
use crate::fxhash::{HashMap, HashSet};
use crate::jit::{cache_target::{slab_tls_for, MakepadOsTarget, TargetFacts}, pool_demand::cohort, pool_link::dictionary};
use relax_backend::{asm::TargetArch, rir};
use relax_pool_wire::index::{DataEntry, FunctionEntry, Identity, PackEntry, Section};
use relax_pool_wire::page::PageEntry;
use relax_pool_wire::recipe::AppSeal;
use relax_pool_wire::fast::FastTag;
use relax_pool_wire::image::{FastDataReloc, ImageLaunch};
use relax_pool_wire::record::{startup, DataKind, DataRecord, DiagTail, FnRecord, Record, Table, SELF_SYM};
use relax_pool_wire::slab::{compute_app_slab_key_with, compute_base_slab_key_with, slab_file_digest, SlabLaunchHead, SLAB_PIECE, AddrTakenEntry, IatImport, IatKind, PatchEntry, PcMapEntry, SlabAbi,
    SlabArch, SlabFixup, SlabKind, SlabMember, SlabRows, SlabSegment, SlabTls, SlabView, NO_ENTRY};
use relax_pool_wire::{Cancel, Digest32 as Id, FileId16, FrameLocator, GenTuple, MappedBytes, NeverCancel, PoolError, PoolFile, PoolFileKind, PoolLease, PoolReader, RelocField, RelocRole, WireError, WireReloc, WireWriter};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// Bumped with any change of what this module puts into a slab for the same records.
const BUILD_EPOCH: u32 = 4;
/// Where the slabs would like to be. A loader may put them elsewhere.
const BASE_VA: u64 = 0x60_0000_0000;
const APP_VA: u64 = BASE_VA + (4 << 30);
/// The runtime's own bytes at the start of a domain's static block and of a thread's block.
pub const FIRST_FREE: u32 = 64;
/// The alignment of the App slab's statics in the domain's block, and the largest of any static.
pub const DOMAIN_ALIGN: u32 = 4096;

const X64_PAD: [u8; 8] = [0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0];
/// The entry pad of this host's slabs, right before the body.
pub const ENTRY_PAD: &[u8] = if cfg!(target_arch = "aarch64") { &ARM64_PAD } else { &X64_PAD };
pub const ENTRY_LEAD: u32 = ENTRY_PAD.len() as u32;
const ARM64_PAD: [u8; 12] = [0x1f, 0x20, 0x03, 0xd5, 0x1f, 0x20, 0x03, 0xd5, 0x1f, 0x20, 0x03, 0xd5];
/// The room before each pad of a large App slab ([`Reach::stubs`]) for a jump of any distance, which a
/// loader writes where a branch from the pad does not reach the slot's thunk. (`brk`: nothing runs it
/// as it is.)
pub const FAR_STUB: &[u8] = if cfg!(target_arch = "aarch64") { &ARM64_FAR_STUB } else { &[] };
const ARM64_FAR_STUB: [u8; 12] = [0x60, 0xb5, 0x20, 0xd4, 0x60, 0xb5, 0x20, 0xd4, 0x60, 0xb5, 0x20, 0xd4];
/// adrp x16, to; add x16, x16, to; br x16: x16 is any veneer's to change.
const ARM64_ISLAND: [u8; 12] = [0x10, 0, 0, 0x90, 0x10, 0x02, 0, 0x91, 0, 0x02, 0x1f, 0xd6];

/// How far the code of a slab may lie apart.
#[derive(Clone, Copy, Debug)]
struct Reach {
    /// What a direct branch spans. In a larger CODE some go by an island ([`Layer::islands`]).
    branch: u32,
    /// What of that the islands may move two ends of a branch apart.
    spare: u32,
    /// The CODE of App from which on its pads have a [`FAR_STUB`]: less of it, with Base and the
    /// thunks, is within a branch of them wherever a loader puts it.
    stubs: u32,
}

impl Reach {
    fn of(arch: TargetArch) -> Self {
        #[cfg(test)]
        if arch == TargetArch::Arm64 && tests::FAR_STUBS.load(Ordering::Relaxed) { return Self { branch: (1 << 27) - 4, spare: 16 << 20, stubs: 0 }; }
        match arch {
            TargetArch::Arm64 => Self { branch: (1 << 27) - 4, spare: 16 << 20, stubs: 64 << 20 },
            _ => Self { branch: u32::MAX, spare: 0, stubs: u32::MAX },
        }
    }
}

// ------------------------------------------------------------ input

/// What a record's symbol names, by position in the [`Input`]'s lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Function(u32),
    /// A data object: its address in RODATA, or in the domain's block if it is `private`.
    Object(u32),
    Tls(u32),
    TlsBase,
    Site(u32),
    Import(u32),
    Note,
    /// Something only a running process has, as a slot's tier record.
    RunLocal,
}

/// A slot of the app.
#[derive(Clone, Copy, Debug)]
pub struct Function {
    pub sym: Id,
    /// Whether it names nothing but immutable crates.
    pub immutable: bool,
    pub code: Code,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    Body(u32),
    /// Runs another slot's body.
    Same(u32),
    /// The pool holds none.
    Missing,
}

pub struct Body<'a> {
    pub record: FnRecord<'a>,
    /// By the record's local symbols.
    pub targets: Vec<Target>,
    /// Its unwind rows, as [`frames`] gives them.
    pub unwind: Option<Vec<aot_unwind::Function>>,
}

pub struct Object<'a> {
    pub record: DataRecord<'a>,
    /// The digest of the record, which a static's identity does not cover.
    pub digest: Id,
    pub immutable: bool,
    /// Every domain has its own copy.
    pub private: bool,
    /// In a slab even if no record there names it, as a static is.
    pub kept: bool,
    pub targets: Vec<Target>,
}

#[derive(Clone, Copy, Debug)]
pub struct Tls {
    /// Its initial image, an object.
    pub template: u32,
    /// At one offset from the thread pointer; otherwise in the thread's block.
    pub fixed: bool,
    pub size: u32,
    pub align: u32,
}

/// Everything two slabs are made of. The lists are in an order that depends on nothing but their
/// contents: functions, objects, sites and imports strictly ascending by symbol, identity, identity,
/// and kind and name.
pub struct Input<'a> {
    pub functions: Vec<Function>,
    pub bodies: Vec<Body<'a>>,
    pub objects: Vec<Object<'a>>,
    /// In the program's order of its thread-locals.
    pub tls: Vec<Tls>,
    pub sites: Vec<Id>,
    pub imports: Vec<(IatKind, String)>,
    pub entry: Option<u32>,
    pub ctors: Vec<u32>,
}

/// What the slabs are linked for.
#[derive(Clone, Copy, Debug)]
pub struct Contract {
    pub arch: TargetArch,
    pub unwind: aot_unwind::Arch,
    pub page_size: u32,
    pub target: Id,
    pub runtime: Id,
    pub app_seal: Id,
    pub tls_key: Key,
    /// The fixed thread-local reserve's offset from the thread pointer. Zero if none is needed.
    pub tls_fixed: i32,
}

// ------------------------------------------------------------ the side file

/// Why a function or object is in no slab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Reason {
    /// The pool holds no body.
    Missing = 1,
    RunLocal = 2,
    /// A read-only word would hold an address only a launch knows.
    LaunchLiteral = 3,
    /// An instruction reads an import directly.
    FarData = 4,
    /// A relocation asks of its target what the slab cannot give.
    Binding = 5,
    Unwind = 6,
    /// It names an object that is in no slab, or runs a body that is in none.
    Dependent = 7,
}

impl Reason {
    pub const ALL: [Self; 7] = [Self::Missing, Self::RunLocal, Self::LaunchLiteral, Self::FarData, Self::Binding, Self::Unwind, Self::Dependent];

    fn of(value: u32) -> Option<Self> { Self::ALL.into_iter().find(|&r| r as u32 == value) }
}

/// What `value` of a [`SideRow`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u32)]
pub enum SideRole {
    /// A function's entry, from CODE. These rows and the next, in order, are the slab's slot ids.
    Function = 1,
    /// A function left out: its [`Reason`].
    Excluded = 2,
    /// A constant's place, from RODATA.
    Constant = 3,
    /// A static's place in the domain's block.
    Static = 4,
    /// A data object left out: its [`Reason`].
    Dropped = 5,
    /// A thread-local's place, by its template: in the thread's block, or from the thread pointer.
    TlsBlock = 6,
    TlsFixed = 7,
    /// The number of a call site.
    Site = 8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SideRow { pub role: SideRole, pub id: Id, pub value: u32 }

/// The names of a slab's contents, which a loader needs to bind the rest of the app to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Side {
    pub slab: Id,
    /// The app an App slab is of, and the Base slab it needs. Zero for Base.
    pub app: Id,
    pub base: Id,
    pub rows: Vec<SideRow>,
}

impl Side {
    const MAGIC: [u8; 8] = *b"MKPSLS01";
    const HEAD: usize = 8 + 3 * Id::LEN;
    const ROW: usize = 4 + Id::LEN + 4;

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::HEAD + self.rows.len() * Self::ROW + Id::LEN);
        out.extend(Self::MAGIC);
        for id in [self.slab, self.app, self.base] { out.extend(id.0); }
        for r in &self.rows {
            out.extend((r.role as u32).to_le_bytes());
            out.extend(r.id.0);
            out.extend(r.value.to_le_bytes());
        }
        let digest = pool_pack::digest(&out);
        out.extend(digest.0);
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        use SideRole::*;
        let (body, digest) = bytes.split_at_checked(bytes.len().checked_sub(Id::LEN)?)?;
        if pool_pack::digest(body).0 != digest { return None; }
        let mut side = Self::head(body)?;
        let rows = body[Self::HEAD..].chunks_exact(Self::ROW);
        if !rows.remainder().is_empty() { return None; }
        for r in rows {
            let word = |at: usize| u32::from_le_bytes(r[at..at + 4].try_into().unwrap());
            let role = [Function, Excluded, Constant, Static, Dropped, TlsBlock, TlsFixed, Site].into_iter().find(|&x| x as u32 == word(0))?;
            side.rows.push(SideRow { role, id: Id(r[4..36].try_into().unwrap()), value: word(36) });
        }
        Some(side)
    }

    fn head(bytes: &[u8]) -> Option<Self> {
        let head = bytes.get(..Self::HEAD)?.strip_prefix(&Self::MAGIC)?;
        let id = |i: usize| Id(head[i * Id::LEN..][..Id::LEN].try_into().unwrap());
        Some(Self { slab: id(0), app: id(1), base: id(2), rows: Vec::new() })
    }
}

// ------------------------------------------------------------ the launch record

/// What binds a launch image to its slabs: the image's slots, places, imports and call sites in the
/// numbers the slabs' code has them by. Little-endian words, read in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Launch<'a> {
    /// The app's seal and its image page (`cohort::identity`).
    pub seal: Id,
    pub image: Id,
    /// The slabs, Base's first, and [`slab_file_digest`] of their files: zero in a pool, whose epoch
    /// vouches for them.
    pub keys: [Id; 2],
    pub digests: [Id; 2],
    /// Where the slabs' statics end in the domain's block. They start at [`FIRST_FREE`].
    pub statics_end: u32,
    /// By the image's slots: the body in CODE, with [`Launch::APP`] if it is App's; or [`Launch::NONE`].
    pub slots: &'a [u8],
    /// By each slab's slots: the image's slot.
    pub owners: [&'a [u8]; 2],
    /// By each slab's IAT words: [`Launch::IMPORT`] bytes, a [`Bound`] and its symbol or slot.
    pub imports: [&'a [u8]; 2],
    /// Where each slab's CODE has the thread-local key of the process that built it, ascending and
    /// apart. Another process may have another key.
    pub tls_keys: [&'a [u8]; 2],
    /// [`Launch::PLACE`] bytes each, in the order of the identities: a static's, and its offset in
    /// the block; a thread-local's definition, and its offset in the block or from the thread pointer.
    pub statics: &'a [u8],
    pub tls: &'a [u8],
    /// [`Launch::PLACE`] bytes each: a source file's identity and the end of its path in `text`, the
    /// first from 0.
    pub files: &'a [u8],
    /// By the data rows of the image: a constant's place in RODATA, with [`Launch::APP`] if it is
    /// App's, or a static's in the domain's block; or [`Launch::NONE`]. Slabs that a pool keeps for
    /// itself have none: their launch places what they do not name.
    pub objects: &'a [u8],
    /// [`Launch::SITE`] bytes each: file, position, line, column and the end of the message in
    /// `text`, the first from the last path's end.
    pub sites: &'a [u8],
    pub text: &'a str,
}

/// What a slab's import is bound to at a launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Bound {
    /// Nothing to look up: the word holds an address of a slab.
    Address = 0,
    /// A symbol the launch has placed.
    Symbol = 1,
    /// A slot of the image, by its thunk.
    Slot = 2,
    Resume = 3,
    TlsSlow = 4,
}

impl Bound {
    pub fn of(tag: u32) -> Option<Self> {
        [Self::Address, Self::Symbol, Self::Slot, Self::Resume, Self::TlsSlow].into_iter().find(|&b| b as u32 == tag)
    }
}

/// The bytes of code that hold the thread-local key `key`.
pub fn key_width(key: Key) -> u32 { if matches!(key, Key::Pooled(_)) { 8 } else { 4 } }

/// Little-endian word `i` of a record's bytes.
pub fn word(bytes: &[u8], i: usize) -> Option<u32> { bytes.as_chunks::<4>().0.get(i).map(|b| u32::from_le_bytes(*b)) }

impl<'a> Launch<'a> {
    pub const NONE: u32 = u32::MAX;
    pub const APP: u32 = 1 << 31;
    pub const IMPORT: usize = SlabLaunchHead::ROWS[3];
    pub const PLACE: usize = SlabLaunchHead::ROWS[7];
    pub const SITE: usize = SlabLaunchHead::ROWS[11];

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        SlabLaunchHead { seal: self.seal, image: self.image, keys: self.keys, files: self.digests, statics_end: self.statics_end }.encode(
            [self.slots, self.owners[0], self.owners[1], self.imports[0], self.imports[1], self.tls_keys[0], self.tls_keys[1], self.statics, self.tls,
                self.files, self.objects, self.sites, self.text.as_bytes()], &WireSha).map_err(|e| e.to_string())
    }

    /// The record in `bytes`, a whole file.
    pub fn decode(bytes: &'a [u8]) -> Option<Self> {
        let (h, [slots, base, app, base_iat, app_iat, base_keys, app_keys, statics, tls, files, objects, sites, text]) = SlabLaunchHead::parse(bytes, &WireSha).ok()?;
        Some(Self { seal: h.seal, image: h.image, keys: h.keys, digests: h.files, statics_end: h.statics_end, slots, owners: [base, app], imports: [base_iat, app_iat],
            tls_keys: [base_keys, app_keys], statics, tls, files, objects, sites, text: std::str::from_utf8(text).ok()? })
    }

    /// The word beside `id` in `rows` of an identity and a word, which ascend.
    fn beside(rows: &[u8], id: &Id) -> Option<u32> {
        let rows = rows.as_chunks::<{ Launch::PLACE }>().0;
        let i = rows.binary_search_by(|r| r[..Id::LEN].cmp(&id.0)).ok()?;
        word(&rows[i][Id::LEN..], 0)
    }

    /// The offset of the static `data` in the domain's block.
    pub fn static_place(&self, data: &Id) -> Option<u32> { Self::beside(self.statics, data) }

    /// The offset of the thread-local that `def` defines.
    pub fn tls_place(&self, def: &Id) -> Option<u32> { Self::beside(self.tls, def) }
}

/// What a launch record needs of the names, which the slabs do not hold.
struct Bindings {
    /// The symbol of each import.
    imports: HashMap<(IatKind, String), Id>,
    /// The slot of each of [`Input::functions`] in the image.
    slots: Vec<u32>,
    /// The definition of each of [`Input::tls`].
    tls: Vec<Id>,
    /// In the order of [`Input::sites`]: file, position, line, column and message.
    sites: Vec<(Id, [u32; 3], String)>,
    paths: HashMap<Id, String>,
    /// Whether the launch finds its objects by their places in [`Input::objects`], which are the image's data rows.
    by_row: bool,
}

/// The page a launch of an app reads: its seal's digest and its identity.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LaunchPage { seal: Id, identity: Id }

impl LaunchPage {
    fn of(page: &PageEntry) -> Self { Self { seal: page.seal, identity: cohort::identity(page) } }

    /// The record that starts this page on `slabs`, whose files have these `digests`.
    fn record<B>(&self, plan: &Plan<'_>, names: &Bindings, slabs: &Slabs<B>, digests: [Id; 2]) -> Result<Vec<u8>, String> {
        let lead = if plan.contract.arch == TargetArch::X64 { X64_PAD.len() } else { ARM64_PAD.len() } as u32;
        let (functions, objects) = (&plan.input.functions, &plan.input.objects);
        let mut slots = vec![Launch::NONE; functions.len()];
        let (mut owners, mut imports, mut tls_keys) = ([Vec::new(), Vec::new()], [Vec::new(), Vec::new()], [Vec::<u32>::new(), Vec::new()]);
        let (mut statics, mut statics_end) = (Vec::new(), FIRST_FREE);
        let mut places = vec![Launch::NONE; if names.by_row { objects.len() } else { 0 }];
        for (k, s) in [&slabs.base, &slabs.app].into_iter().enumerate() {
            // Each slab's function and object rows are subsequences of the
            // input. A missing or out-of-order id fails the forward scan.
            let mut owners_by_id = functions.iter().zip(&names.slots);
            let mut data = objects.iter().zip(0..);
            for r in &s.side.rows {
                match r.role {
                    SideRole::Function | SideRole::Excluded => {
                        let (f, &slot) = owners_by_id.find(|(f, _)| f.sym == r.id).ok_or("slab launch function")?;
                        owners[k].extend(slot.to_le_bytes());
                        if r.role == SideRole::Excluded { continue; }
                        let body = if k == 0 { Some(r.value) } else { r.value.checked_add(lead) }.filter(|&b| b < Launch::APP).ok_or("slab launch body")?;
                        slots[slot as usize] = if k == 0 { body } else { body | Launch::APP };
                        // (a slot of an equal body has a jump of its own or, in Base, that body)
                        let Code::Body(b) = f.code else { continue };
                        for r in plan.input.bodies[b as usize].record.relocs.iter().filter(|r| r.role == RelocRole::TlsKey) {
                            tls_keys[k].push(body.checked_add(r.off).ok_or("slab launch thread-local key")?);
                        }
                    }
                    SideRole::Static => {
                        let (o, i) = data.find(|(o, _)| o.record.data_id == r.id).ok_or("slab launch static")?;
                        statics_end = statics_end.max(advance(r.value, o.record.size.max(1) + 1)?);
                        statics.push((r.id, r.value));
                        if names.by_row { places[i] = r.value; }
                    }
                    SideRole::Constant if names.by_row => {
                        let (_, i) = data.find(|(o, _)| o.record.data_id == r.id).ok_or("slab launch constant")?;
                        if r.value >= Launch::APP { return Err("slab launch constant".into()); }
                        // (App's own copy of a constant of Base is its code's alone)
                        if places[i] == Launch::NONE { places[i] = if k == 0 { r.value } else { r.value | Launch::APP }; }
                    }
                    _ => {}
                }
            }
            for import @ (kind, name) in &s.imports {
                let (bound, id) = match name.as_str() {
                    _ if !kind.named() => (Bound::Address, Id::ZERO),
                    "resume" if *kind == IatKind::Runtime => (Bound::Resume, Id::ZERO),
                    "tls_slow" if *kind == IatKind::Runtime => (Bound::TlsSlow, Id::ZERO),
                    n => match n.strip_prefix("fn:").filter(|_| *kind == IatKind::Runtime) {
                        Some(sym) => {
                            let mut id = Id::ZERO;
                            // Imports are in IAT order, independent of the side rows.
                            let sym = unhex(sym).ok_or("slab launch function")?;
                            let i = functions.binary_search_by_key(&sym, |f| f.sym).map_err(|_| "slab launch function")?;
                            id.0[..4].copy_from_slice(&names.slots[i].to_le_bytes());
                            (Bound::Slot, id)
                        }
                        None => (Bound::Symbol, *names.imports.get(import).ok_or("slab launch import")?),
                    },
                };
                imports[k].extend((bound as u32).to_le_bytes());
                imports[k].extend(id.0);
            }
        }
        let width = key_width(plan.contract.tls_key);
        for keys in &mut tls_keys {
            keys.sort_unstable();
            if !keys.is_sorted_by(|&a, &b| a.checked_add(width).is_some_and(|end| end <= b)) { return Err("slab launch thread-local keys overlap".into()); }
        }
        let tls_keys = tls_keys.map(|keys| keys.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>());
        let rows = |mut rows: Vec<(Id, u32)>| {
            rows.sort_unstable();
            rows.into_iter().flat_map(|(id, at)| id.0.into_iter().chain(at.to_le_bytes())).collect::<Vec<u8>>()
        };
        let statics = rows(statics);
        let tls = rows(names.tls.iter().copied().zip(plan.tls.iter().copied()).collect());

        let end = |s: &String| u32::try_from(s.len()).map(u32::to_le_bytes).map_err(|_| "slab launch text");
        let (mut text, mut files, mut numbers) = (String::new(), Vec::new(), HashMap::default());
        for (file, n) in names.sites.iter().map(|s| s.0).collect::<std::collections::BTreeSet<_>>().into_iter().zip(0u32..) {
            text.push_str(names.paths.get(&file).map_or("", String::as_str));
            files.extend(file.0);
            files.extend(end(&text)?);
            numbers.insert(file, n);
        }
        let mut order: Vec<_> = plan.sites.iter().map(|s| s.1).zip(&names.sites).collect();
        order.sort_unstable_by_key(|s| s.0);
        let mut sites = Vec::with_capacity(order.len() * Launch::SITE);
        for (_, (file, at, msg)) in order {
            text.push_str(msg);
            sites.extend(numbers.get(file).ok_or("slab launch file")?.to_le_bytes());
            for v in at { sites.extend(v.to_le_bytes()); }
            sites.extend(end(&text)?);
        }
        let [slots, places] = [slots, places].map(|v| v.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>());
        Launch { seal: self.seal, image: self.identity, keys: [slabs.base.key, slabs.app.key], digests, statics_end, slots: &slots,
            owners: [&owners[0], &owners[1]], imports: [&imports[0], &imports[1]], tls_keys: [&tls_keys[0], &tls_keys[1]], statics: &statics, tls: &tls, files: &files, objects: &places, sites: &sites, text: &text }.encode()
    }
}

// ------------------------------------------------------------ the plan

fn align_up(v: u32, align: u32) -> Result<u32, String> {
    v.checked_next_multiple_of(align).ok_or_else(|| "slab offset".into())
}

fn advance(at: u32, len: u64) -> Result<u32, String> {
    u32::try_from(len).ok().and_then(|len| at.checked_add(len)).ok_or_else(|| "slab offset".into())
}

/// Marks whatever names something marked, however far.
fn spread<E: Iterator<Item = usize>>(marked: &mut [bool], edges: impl Fn(usize) -> E) {
    // `users[first[v]..first[v + 1]]` name `v`, and are not marked yet.
    let open: Vec<usize> = (0..marked.len()).filter(|&v| !marked[v]).collect();
    let (mut first, mut count) = (vec![0u32; marked.len() + 1], 0);
    for &v in &open { for to in edges(v) { first[to] += 1; } }
    for at in &mut first { count += *at; *at = count; }
    let mut users = vec![0u32; count as usize];
    for &v in &open { for to in edges(v) { first[to] -= 1; users[first[to] as usize] = v as u32; } }
    let mut todo: Vec<usize> = (0..marked.len()).filter(|&v| marked[v]).collect();
    while let Some(v) = todo.pop() {
        for &u in &users[first[v] as usize..first[v + 1] as usize] { if !std::mem::replace(&mut marked[u as usize], true) { todo.push(u as usize); } }
    }
}

/// Which slab holds what, and both keys. Nothing here depends on the build's workers.
pub struct Plan<'a> {
    input: Input<'a>,
    contract: Contract,
    /// By function and by object. None: nothing needs the object.
    functions: Vec<SlabKind>,
    objects: Vec<Option<SlabKind>>,
    roots: Vec<bool>,
    /// A block offset, or a signed one from the thread pointer.
    tls: Vec<u32>,
    /// A call site's slab and number.
    sites: Vec<(SlabKind, u32)>,
    windows: [Windows; 2],
    reach: Reach,
    /// Each a chain of digests over all its slab holds, which only one thread can follow.
    base_key: OnceLock<Result<Id, String>>,
    app_key: OnceLock<Result<Id, String>>,
}

#[derive(Clone, Default)]
struct Windows { block: Range<u32>, fixed: Range<u32> }

const KINDS: [SlabKind; 2] = [SlabKind::Base, SlabKind::App];

fn preferred_va(kind: SlabKind) -> u64 { if kind == SlabKind::Base { BASE_VA } else { APP_VA } }

impl<'a> Plan<'a> {
    pub fn new(input: Input<'a>, contract: Contract, workers: usize) -> Result<Self, String> {
        use SlabKind::*;
        if !input.functions.is_sorted_by(|a, b| a.sym < b.sym) || !input.objects.is_sorted_by(|a, b| a.record.data_id < b.record.data_id)
            || !input.sites.is_sorted_by(|a, b| a < b) || !input.imports.is_sorted_by(|a, b| a < b)
        {
            return Err("slab input order".into());
        }
        let (nf, n) = (input.functions.len(), input.functions.len() + input.objects.len());
        let targets = |v: usize| -> &[Target] {
            if v >= nf { return &input.objects[v - nf].targets; }
            if let Code::Body(b) = input.functions[v].code { &input.bodies[b as usize].targets } else { &[] }
        };
        let edges = |v: usize| {
            let same = input.functions.get(v).and_then(|f| if let Code::Same(to) = f.code { Some(to as usize) } else { None });
            targets(v).iter().filter_map(|t| match *t {
                Target::Function(i) => Some(i as usize),
                Target::Object(i) => Some(nf + i as usize),
                Target::Tls(i) => Some(nf + input.tls[i as usize].template as usize),
                _ => None,
            }).chain(same)
        };
        let mut roots = vec![false; nf];
        for &r in input.entry.iter().chain(&input.ctors) { roots[r as usize] = true; }

        // App is whatever an edit can change, what the app starts at, and whatever names either.
        let mut app: Vec<bool> = input.functions.iter().zip(&roots).map(|(f, root)| !f.immutable || *root)
            .chain(input.objects.iter().map(|o| !o.immutable)).collect();
        spread(&mut app, edges);
        // An object is where the first slab that names it is. (What Base names is never App's.)
        let functions: Vec<_> = app[..nf].iter().map(|&a| if a { App } else { Base }).collect();
        let mut objects: Vec<Option<SlabKind>> = vec![None; n - nf];
        for kind in KINDS {
            let named: Vec<_> = objects.iter().map(|_| AtomicBool::new(false)).collect();
            let seeds: Vec<usize> = (0..nf).filter(|&f| functions[f] == kind).collect();
            parallel(seeds.len(), workers, |i| for to in edges(seeds[i]) { if to >= nf { named[to - nf].store(true, Ordering::Relaxed); } });
            let mut todo: Vec<usize> = named.into_iter().zip(0..).filter_map(|(named, o)| {
                (named.into_inner() || app[nf + o] == (kind == App) && input.objects[o].kept).then_some(o)
            }).collect();
            while let Some(o) = todo.pop() {
                if objects[o].is_some() { continue; }
                objects[o] = Some(kind);
                todo.extend(edges(nf + o).filter_map(|to| to.checked_sub(nf)).filter(|&to| objects[to].is_none()));
            }
        }

        let mut tls = vec![0; input.tls.len()];
        let mut windows = [Windows::default(), Windows::default()];
        let (mut block, mut fixed) = (FIRST_FREE, 0);
        for (kind, w) in KINDS.into_iter().zip(&mut windows) {
            let start = (block, fixed);
            for (t, at) in input.tls.iter().zip(&mut tls).filter(|(t, _)| objects[t.template as usize] == Some(kind)) {
                let next = if t.fixed { &mut fixed } else { &mut block };
                let place = align_up(*next, t.align)?;
                *next = advance(place, t.size.into())?;
                *at = if t.fixed { contract.tls_fixed.checked_add_unsigned(place).ok_or("fixed thread-local")? as u32 } else { place };
            }
            *w = Windows { block: start.0..block, fixed: start.1..fixed };
        }

        let mut in_base = vec![false; input.sites.len()];
        for f in input.functions.iter().zip(&functions).filter(|(_, k)| **k == Base).map(|(f, _)| f) {
            let Code::Body(b) = f.code else { continue };
            for t in &input.bodies[b as usize].targets { if let Target::Site(i) = t { in_base[*i as usize] = true; } }
        }
        let (mut base, mut app) = (0, in_base.iter().filter(|b| **b).count() as u32);
        let sites = in_base.iter().map(|&b| {
            let (kind, next) = if b { (Base, &mut base) } else { (App, &mut app) };
            *next += 1;
            (kind, *next - 1)
        }).collect();

        let reach = Reach::of(contract.arch);
        let plan = Self { input, contract, functions, objects, roots, tls, sites, windows, reach, base_key: OnceLock::new(), app_key: OnceLock::new() };
        if (0..nf as u32).any(|f| matches!(plan.input.functions[plan.canonical(f) as usize].code, Code::Same(_))) { return Err("slab alias cycle".into()); }
        Ok(plan)
    }

    /// The key of a slab. Another thread that asks meanwhile waits for it.
    pub fn key(&self, kind: SlabKind) -> Result<Id, String> {
        let made = if kind == SlabKind::Base { &self.base_key } else { &self.app_key };
        if let Some(key) = made.get() { return key.clone(); }
        let base = if kind == SlabKind::App { self.key(SlabKind::Base)? } else { Id::ZERO };
        made.get_or_init(|| {
            let (abi, members) = (self.abi(kind), self.members(kind));
            match kind {
                SlabKind::Base => compute_base_slab_key_with(&abi, &members, &WireSha),
                SlabKind::App => compute_app_slab_key_with(&abi, &base, &self.contract.app_seal, &members, &WireSha),
            }.map_err(|e| e.to_string())
        }).clone()
    }

    fn env(&self, kind: SlabKind) -> SlabEnv {
        // (App's code reads the thread-locals of Base too, right before its own)
        let [base, app] = &self.windows;
        let w = if kind == SlabKind::Base { base.clone() } else { Windows { block: base.block.start..app.block.end, fixed: base.fixed.start..app.fixed.end } };
        let import = |name: &str| self.input.imports.iter().position(|(k, n)| *k == IatKind::Runtime && n == name).map_or(u32::MAX, |i| i as u32);
        let fixed = |at: u32| self.contract.tls_fixed.saturating_add_unsigned(at);
        SlabEnv {
            arch: self.contract.arch, kind, tls_key: self.contract.tls_key, tls_block: w.block,
            tls_fixed: fixed(w.fixed.start)..fixed(w.fixed.end), tls_slow: import("tls_slow"), resume: import("resume"),
        }
    }

    /// The thread-locals the slab itself brings.
    fn wire_tls(&self, kind: SlabKind) -> SlabTls {
        let w = &self.windows[usize::from(kind == SlabKind::App)];
        SlabTls { block_off: w.block.start, block_len: w.block.len() as u32, fixed_off: self.contract.tls_fixed.saturating_add_unsigned(w.fixed.start),
            fixed_len: w.fixed.len() as u32, ..self.env(kind).wire_tls() }
    }

    fn abi(&self, kind: SlabKind) -> SlabAbi {
        let c = &self.contract;
        let mut runtime = c.runtime.0.to_vec();
        runtime.extend(BUILD_EPOCH.to_le_bytes());
        SlabAbi { arch: self.arch(), page_size: c.page_size, target: c.target, runtime: pool_pack::digest(&runtime),
            preferred_va: preferred_va(kind), tls: self.wire_tls(kind) }
    }

    fn arch(&self) -> SlabArch { if self.contract.arch == TargetArch::X64 { SlabArch::X64 } else { SlabArch::Arm64 } }

    /// The body that runs for `f`. `new` refuses a cycle of slots that run each other's.
    fn canonical(&self, mut f: u32) -> u32 {
        for _ in 0..self.input.functions.len() {
            let Code::Same(to) = self.input.functions[f as usize].code else { break };
            f = to;
        }
        f
    }

    fn members(&self, kind: SlabKind) -> Vec<SlabMember> {
        let functions = self.input.functions.iter().zip(&self.functions).zip(0..).filter(|((_, k), _)| **k == kind).map(|((f, _), i)| {
            let object = match self.input.functions[self.canonical(i) as usize].code {
                Code::Body(b) => self.input.bodies[b as usize].record.object_id,
                _ => Id::ZERO,
            };
            SlabMember { id: f.sym, object }
        });
        let mut objects = self.input.objects.iter().zip(&self.objects).filter(|(_, k)| **k == Some(kind))
            .map(|(o, _)| {
                let object = if o.private && matches!(o.record.kind, DataKind::Rodata | DataKind::Vtable) {
                    let mut bytes = [0u8; Id::LEN + 1];
                    bytes[..Id::LEN].copy_from_slice(&o.digest.0);
                    bytes[Id::LEN] = 1;
                    pool_pack::digest(&bytes)
                } else {
                    o.digest
                };
                SlabMember { id: o.record.data_id, object }
            }).peekable();
        let mut out = Vec::with_capacity(self.functions.iter().filter(|&&k| k == kind).count()
            + self.objects.iter().filter(|&&k| k == Some(kind)).count());
        for f in functions {
            while objects.peek().is_some_and(|o| *o < f) { out.push(objects.next().unwrap()); }
            out.push(f);
        }
        out.extend(objects);
        // A template does not say where its variable is. Only these members
        // need a second digest, and a repeated template takes its last place.
        let mut places: HashMap<Id, u32> = HashMap::default();
        for (t, &at) in self.input.tls.iter().zip(&self.tls) { places.insert(self.input.objects[t.template as usize].record.data_id, at); }
        if places.is_empty() { return out; }
        for m in &mut out {
            let Some(at) = places.get(&m.id) else { continue };
            let mut bytes = [0; Id::LEN + 4];
            bytes[..Id::LEN].copy_from_slice(&m.object.0);
            bytes[Id::LEN..].copy_from_slice(&at.to_le_bytes());
            m.object = pool_pack::digest(&bytes);
        }
        out
    }
}

// ------------------------------------------------------------ the build

/// A linked slab and its side file, as their files hold them.
pub struct Slab<B = Vec<u8>> {
    pub key: Id,
    pub bytes: B,
    pub side: Side,
    summary: Summary,
    imports: Vec<(IatKind, String)>,
}

impl Slab {
    /// Capture the linker's view before its tables go away. A reused slab supplies the
    /// same view when its file is checked.
    fn details(v: &SlabView<'_>, side: &Side, bytes: usize) -> Option<(Summary, Vec<(IatKind, String)>)> {
        if v.slab_key != side.slab || v.base_slab_key != side.base { return None; }
        let mut excluded = BTreeMap::new();
        for r in side.rows.iter().filter(|r| r.role == SideRole::Excluded) {
            *excluded.entry(Reason::of(r.value)?).or_default() += 1;
        }
        let imports = v.iat.iter().map(|i| (i.kind, v.import_name(&i).unwrap_or_default().to_owned())).collect();
        let summary = Summary { name: slab_name(v.kind, &v.slab_key), bytes, functions: v.pc_map.len(), base_relocs: v.base_relocs.len(),
            vtable_fixups: v.vtable_fixups.len(), rwdata_fixups: v.rwdata_fixups.len(), imports: v.iat.len(), excluded };
        Some((summary, imports))
    }
}

// Own the linker's buffers until the destination is known. Only a caller
// asking for bytes in memory needs a second copy of the segments.
struct Segments {
    header: SlabView<'static>,
    code: Vec<u8>,
    rodata: Vec<u8>,
    iat_got: Vec<u8>,
    rwdata: Vec<u8>,
    unwind: Vec<u8>,
    pc_map: Vec<PcMapEntry>,
    iat: Vec<IatImport>,
    iat_names: String,
    vtable_fixups: Vec<SlabFixup>,
    rwdata_fixups: Vec<SlabFixup>,
    base_relocs: Vec<SlabFixup>,
    patch_dir: Vec<PatchEntry>,
    addr_taken: Vec<AddrTakenEntry>,
}

impl Segments {
    fn view(&self) -> SlabView<'_> {
        SlabView {
            code: &self.code, rodata: &self.rodata, iat_got: &self.iat_got, rwdata: &self.rwdata, unwind: &self.unwind,
            pc_map: SlabRows::Items(&self.pc_map), iat: SlabRows::Items(&self.iat), iat_names: self.iat_names.as_bytes(),
            vtable_fixups: SlabRows::Items(&self.vtable_fixups), rwdata_fixups: SlabRows::Items(&self.rwdata_fixups),
            base_relocs: SlabRows::Items(&self.base_relocs), patch_dir: SlabRows::Items(&self.patch_dir),
            addr_taken: SlabRows::Items(&self.addr_taken), ..self.header.clone()
        }
    }

    fn bytes(self) -> Result<Vec<u8>, String> {
        let view = self.view();
        let mut bytes = Vec::with_capacity(view.encoded_len().map_err(|e| e.to_string())? as usize);
        view.encode(&mut bytes).map_err(|e| format!("slab: {e}"))?;
        Ok(bytes)
    }
}

enum Payload { Fresh(Box<Segments>), Cached(Vec<u8>) }
enum Reuse<B> { Neither, Base(Slab<B>, Linked, Gaps) }

pub struct Slabs<B = Vec<u8>> { pub base: Slab<B>, pub app: Slab<B> }

/// What the records could not give, found while the needs of a slab are collected.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Gaps {
    functions: Vec<Option<Reason>>,
    objects: Vec<Option<Reason>>,
    /// Constants of Base that App has its own copy of, for an instruction that reads one directly.
    copies: Vec<bool>,
}

impl Gaps {
    fn new(input: &Input<'_>) -> Self {
        Self {
            functions: input.functions.iter().map(|f| (f.code == Code::Missing).then_some(Reason::Missing)).collect(),
            objects: vec![None; input.objects.len()], copies: vec![false; input.objects.len()],
        }
    }
}

/// The places of a slab's data, by object: constants from RODATA, statics in the domain's block.
struct Data { at: Vec<u32>, rodata: u32, start: u32, init: u32, end: u32 }

/// Where the Base slab holds what App names.
#[derive(Debug, PartialEq, Eq)]
struct Linked { functions: Vec<u32>, constants: Vec<u32>, statics: Vec<u32>, statics_end: u32 }

impl Linked {
    /// Base has no pads or root stubs. The side rows already include the
    /// canonical body of every alias and the reason for every exclusion.
    fn cached(plan: &Plan<'_>, view: &SlabView<'_>, side: &Side) -> Option<(Self, Gaps)> {
        let input = &plan.input;
        if view.kind != SlabKind::Base || view.arch != plan.arch() || view.page_size != plan.contract.page_size
            || view.tls != plan.wire_tls(SlabKind::Base) { return None; }
        let code = u32::try_from(view.segment(SlabSegment::Code).ok()?.off).ok()?;
        let rodata = u32::try_from(view.segment(SlabSegment::Rodata).ok()?.off).ok()?;
        let statics_end = advance(FIRST_FREE, view.rwdata.len() as u64 + view.bss_len).ok()?;
        let mut gaps = Gaps::new(input);
        let mut functions = vec![u32::MAX; input.functions.len()];
        let mut constants = vec![u32::MAX; input.objects.len()];
        // Placed::linked keeps each object's raw offset here, constants included.
        let mut statics = vec![u32::MAX; input.objects.len()];
        let mut rows = side.rows.iter();
        let mut pcs = view.pc_map.iter();
        for (slot, (i, _)) in plan.functions.iter().enumerate().filter(|(_, k)| **k == SlabKind::Base).enumerate() {
            let f = &input.functions[i];
            let row = rows.next().filter(|r| r.id == f.sym)?;
            match row.role {
                SideRole::Function if f.code != Code::Missing => {
                    if matches!(f.code, Code::Body(_)) {
                        pcs.next().filter(|p| p.slot_id == slot as u32 && p.code_off == row.value)?;
                    }
                    functions[i] = code.checked_add(row.value)?;
                }
                SideRole::Excluded => gaps.functions[i] = Some(Reason::of(row.value)?),
                _ => return None,
            }
        }
        if pcs.next().is_some() { return None; }
        for (i, f) in input.functions.iter().enumerate() {
            if functions[i] != u32::MAX && matches!(f.code, Code::Same(_)) && functions[i] != functions[plan.canonical(i as u32) as usize] { return None; }
        }
        for (i, o) in input.objects.iter().enumerate().filter(|(i, _)| plan.objects[*i] == Some(SlabKind::Base)) {
            let row = rows.next().filter(|r| r.id == o.record.data_id)?;
            let at = row.value;
            match row.role {
                SideRole::Constant if !o.private && u64::from(at) + o.record.size <= view.rodata.len() as u64 => constants[i] = rodata.checked_add(at)?,
                SideRole::Static if o.private && at >= FIRST_FREE && u64::from(at) + o.record.size <= u64::from(statics_end) => {}
                SideRole::Dropped => { gaps.objects[i] = Some(Reason::of(at)?); continue; }
                _ => return None,
            }
            statics[i] = at;
        }
        if rows.any(|r| !matches!(r.role, SideRole::TlsBlock | SideRole::TlsFixed | SideRole::Site)) { return None; }
        Some((Self { functions, constants, statics, statics_end }, gaps))
    }
}

/// Where a branch goes that may need an island: a function by the linker's number, or a stub of the
/// slab.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Far { Function(u32), Veneer(Veneer) }

/// The functions of a slab at their places in CODE. `functions` is by function, then has each body a
/// second time, without its pad, and then each island.
struct Laid {
    functions: Vec<SlabFn>,
    pc_map: Vec<PcMapEntry>,
    patch_dir: Vec<PatchEntry>,
    /// Where each island goes, by its place.
    islands: Vec<Far>,
    end: u32,
}

/// What a slab holds, and where. `slots` is by function, and `functions` as in [`Laid`].
struct Placed {
    items: Vec<Item>,
    unwind: Vec<Option<Vec<aot_unwind::Function>>>,
    data: Data,
    tables: SlabTables,
    slots: Vec<u32>,
    functions: Vec<SlabFn>,
    pc_map: Vec<PcMapEntry>,
    patch_dir: Vec<PatchEntry>,
    islands: Vec<Far>,
    /// Bytes of the [`FAR_STUB`] before each pad.
    stub: u32,
    code_len: u32,
    init_array_off: u32,
    rodata_len: u32,
    code_off: u32,
    rodata_off: u32,
    iat_off: u32,
}

impl Placed {
    fn linked(&self, objects: &[Object<'_>]) -> Linked {
        Linked {
            functions: self.functions[..self.slots.len()].iter().map(|f| self.code_off.saturating_add(f.body)).collect(),
            constants: self.data.at.iter().zip(objects).map(|(&at, o)| if o.private || at == u32::MAX { u32::MAX } else { self.rodata_off + at }).collect(),
            statics: self.data.at.clone(), statics_end: self.data.end,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Item {
    Function(u32),
    /// The entry of a root that is in no slab.
    Stub(u32),
    Object(u32),
}

enum Failure { Leave(Reason), Copy(u32) }

#[derive(Default)]
struct Scratch { relocs: Vec<WireReloc>, locals: Vec<SlabLocal> }

/// One slab being built.
struct Layer<'p, 'a> {
    plan: &'p Plan<'a>,
    kind: SlabKind,
    env: SlabEnv,
    base: Option<&'p Linked>,
}

impl<'a> Layer<'_, 'a> {
    fn has_function(&self, f: u32) -> bool { self.plan.functions[f as usize] == self.kind }

    fn has_object(&self, gaps: &Gaps, o: u32) -> bool {
        self.plan.objects[o as usize] == Some(self.kind) || self.kind == SlabKind::App && gaps.copies[o as usize]
    }

    /// The import that stands for a function in no slab.
    fn outside(&self, f: u32) -> SlabLocal { SlabLocal::HostFn(self.plan.input.imports.len() as u32 + f) }

    fn local(&self, gaps: &Gaps, data: &Data, t: Target) -> Result<SlabLocal, Reason> {
        let (plan, i) = (self.plan, |i: u32| i as usize);
        Ok(match t {
            Target::Function(f) if gaps.functions[i(f)].is_some() => self.outside(f),
            Target::Function(f) if self.has_function(f) => SlabLocal::Function(f),
            Target::Function(f) => SlabLocal::BaseFunction(self.base.ok_or(Reason::Binding)?.functions[i(f)]),
            Target::Object(o) if gaps.objects[i(o)].is_some() => return Err(Reason::Dependent),
            Target::Object(o) if plan.input.objects[i(o)].private => SlabLocal::Domain(if self.has_object(gaps, o) { data.at[i(o)] }
                else { self.base.ok_or(Reason::Binding)?.statics[i(o)] }),
            Target::Object(o) if self.has_object(gaps, o) => SlabLocal::Data(o),
            Target::Object(o) => SlabLocal::BaseData(self.base.ok_or(Reason::Binding)?.constants[i(o)]),
            Target::Tls(t) if gaps.objects[i(plan.input.tls[i(t)].template)].is_some() => return Err(Reason::Dependent),
            Target::Tls(t) => SlabLocal::Tls { fixed: plan.input.tls[i(t)].fixed, off: plan.tls[i(t)] },
            Target::TlsBase => SlabLocal::TlsBase,
            Target::Site(s) => SlabLocal::Const(plan.sites[i(s)].1),
            Target::Import(n) => match plan.input.imports[i(n)].0 {
                IatKind::HostData => SlabLocal::HostData(n),
                _ => SlabLocal::HostFn(n),
            },
            Target::Note => SlabLocal::ReachNote,
            Target::RunLocal => return Err(Reason::RunLocal),
        })
    }

    fn jump(&self, to: SlabLocal, scratch: &mut Scratch) -> &'static [u8] {
        let (code, off, field): (&[u8], _, _) = if self.env.arch == TargetArch::X64 { (&[0xe9, 0, 0, 0, 0], 1, RelocField::X64Branch32) }
            else { (&[0, 0, 0, 0x14], 0, RelocField::A64Branch26) };
        scratch.relocs.push(WireReloc { off, field, role: RelocRole::Sym, local: 0, addend: 0 });
        scratch.locals.push(to);
        code
    }

    fn content(&self, gaps: &Gaps, data: &Data, item: Item, scratch: &mut Scratch) -> Result<&'a [u8], Reason> {
        let input = &self.plan.input;
        scratch.relocs.clear();
        scratch.locals.clear();
        let (bytes, targets, rows) = match item {
            Item::Stub(f) => return Ok(self.jump(self.outside(f), scratch)),
            Item::Function(f) => match input.functions[f as usize].code {
                Code::Missing => return Err(Reason::Missing),
                Code::Body(b) => {
                    let body = &input.bodies[b as usize];
                    (body.record.code, &body.targets, body.record.relocs)
                }
                Code::Same(_) => {
                    let to = self.plan.canonical(f);
                    if gaps.functions[to as usize].is_some() { return Err(Reason::Dependent); }
                    // The body itself: an edit of the other slot is not one of this.
                    let to = if self.has_function(to) { SlabLocal::Function(self.bare(to)) } else { self.local(gaps, data, Target::Function(to))? };
                    return Ok(self.jump(to, scratch));
                }
            },
            Item::Object(o) => {
                let o = &input.objects[o as usize];
                (o.record.init, &o.targets, o.record.relocs)
            }
        };
        let Scratch { relocs, locals } = scratch;
        for &t in targets { locals.push(self.local(gaps, data, t)?); }
        for mut r in rows.iter() {
            // An import has one address, whatever a call through a slot would ask for.
            if matches!(r.role, RelocRole::Call | RelocRole::Thunk) && matches!(locals.get(r.local as usize), Some(SlabLocal::HostFn(_))) {
                r.role = RelocRole::Sym;
            }
            relocs.push(r);
        }
        Ok(bytes)
    }

    /// The linker's number for the body of `f` without its pad.
    fn bare(&self, f: u32) -> u32 { self.plan.input.functions.len() as u32 + f }

    fn part(&self, item: Item) -> SlabPart {
        match item {
            Item::Object(o) if self.plan.input.objects[o as usize].private => SlabPart::RwData,
            Item::Object(_) => SlabPart::Rodata,
            _ => SlabPart::Code,
        }
    }

    /// What the slab holds, in its order: the functions by symbol, the objects by identity.
    fn items(&self, gaps: &Gaps) -> Vec<Item> {
        let (plan, base) = (self.plan, self.kind == SlabKind::Base);
        let functions = (0..plan.functions.len() as u32).filter(|&f| self.has_function(f)).filter_map(|f| {
            let i = f as usize;
            if gaps.functions[i].is_some() { return plan.roots[i].then_some(Item::Stub(f)); }
            // Equal bodies are one in Base, where no edit tells them apart.
            (!base || !matches!(plan.input.functions[i].code, Code::Same(_))).then_some(Item::Function(f))
        });
        let objects = (0..plan.objects.len() as u32).filter(|&o| gaps.objects[o as usize].is_none() && self.has_object(gaps, o));
        functions.chain(objects.map(Item::Object)).collect()
    }

    fn place_data(&self, gaps: &Gaps, items: &[Item]) -> Result<Data, String> {
        let objects = &self.plan.input.objects;
        let start = match self.base { None => FIRST_FREE, Some(b) => align_up(b.statics_end, DOMAIN_ALIGN)? };
        let mut out = Data { at: vec![u32::MAX; objects.len()], rodata: 0, start, init: start, end: start };
        for zeros in [false, true] {
            for &item in items {
                let Item::Object(i) = item else { continue };
                let r = &objects[i as usize].record;
                if r.kind.zero_filled() != zeros { continue; }
                if gaps.objects[i as usize].is_some() || r.align > DOMAIN_ALIGN { return Err("slab object".into()); }
                let next = if self.part(item) == SlabPart::RwData { &mut out.end } else { &mut out.rodata };
                let at = align_up(*next, r.align)?;
                out.at[i as usize] = at;
                // One byte more, so that no object's end is another's address.
                *next = advance(at, r.size.max(1) + 1)?;
            }
            if !zeros { out.init = out.end; }
        }
        Ok(out)
    }

    /// Only changes to a record's locals can invalidate an earlier successful
    /// note. In particular a newly excluded callee becomes a host import, and
    /// removing a static can move the following domain offsets.
    fn changed(&self, item: Item, old: &Gaps, before: &Data, gaps: &Gaps, data: &Data) -> bool {
        let input = &self.plan.input;
        let function = |f: u32| old.functions[f as usize] != gaps.functions[f as usize];
        let targets = match item {
            Item::Stub(f) => return function(f),
            Item::Function(f) => match input.functions[f as usize].code {
                Code::Body(b) => &input.bodies[b as usize].targets,
                Code::Same(_) => return function(self.plan.canonical(f)),
                Code::Missing => return true,
            },
            Item::Object(o) if old.copies[o as usize] != gaps.copies[o as usize] => return true,
            Item::Object(o) => &input.objects[o as usize].targets,
        };
        targets.iter().any(|&t| match t {
            Target::Function(f) => function(f),
            Target::Object(o) => {
                let i = o as usize;
                old.objects[i] != gaps.objects[i] || old.copies[i] != gaps.copies[i] || input.objects[i].private && before.at[i] != data.at[i]
            }
            Target::Tls(t) => {
                let i = input.tls[t as usize].template as usize;
                old.objects[i] != gaps.objects[i]
            }
            _ => false,
        })
    }

    /// Keep successful references by input ordinal until exclusions settle.
    /// Each wave still sees a single snapshot, so simultaneous failures keep
    /// their own reasons even when one names another.
    fn collect(&self, gaps: &mut Gaps, workers: usize) -> Result<(Vec<Item>, Data, SlabTables), String> {
        let nf = self.plan.functions.len();
        let ordinal = |item: Item| match item {
            Item::Function(f) | Item::Stub(f) => f as usize,
            Item::Object(o) => nf + o as usize,
        };
        let mut refs = Vec::new();
        let mut previous = None;
        loop {
            if self.kind == SlabKind::Base {
                for f in 0..nf as u32 {
                    if self.has_function(f) && gaps.functions[f as usize].is_none() && gaps.functions[self.plan.canonical(f) as usize].is_some() {
                        gaps.functions[f as usize] = Some(Reason::Dependent);
                    }
                }
            }
            let items = self.items(gaps);
            let data = self.place_data(gaps, &items)?;
            if let Some(&last) = items.last() { refs.resize_with(ordinal(last) + 1, SlabRefs::default); }
            let shared = &*gaps;
            let step = items.len().div_ceil(workers.max(1) * 8).max(1);
            let mut runs = Vec::new();
            let (mut rest, mut start) = (&mut refs[..], 0);
            for run in items.chunks(step) {
                let end = ordinal(*run.last().unwrap()) + 1;
                let (part, after) = rest.split_at_mut(end - start);
                runs.push((run, start, Mutex::new(part)));
                (rest, start) = (after, end);
            }
            let parts = parallel(runs.len(), workers, |i| {
                let (run, start, part) = &runs[i];
                let mut part = part.lock().unwrap_or_else(|e| e.into_inner());
                let (mut scratch, mut failed) = (Scratch::default(), Vec::new());
                for &item in *run {
                    if let Some((old, before)) = &previous {
                        if !self.changed(item, old, before, shared, &data) { continue; }
                    }
                    let row = &mut part[ordinal(item) - start];
                    if previous.is_some() { *row = SlabRefs::default(); }
                    if let Err(e) = self.note(shared, &data, item, row, &mut scratch) { failed.push((item, e)); }
                }
                failed
            });
            if parts.iter().all(Vec::is_empty) {
                let parts = parallel(runs.len(), workers, |i| {
                    let mut refs = SlabRefs::default();
                    let (run, start, part) = &runs[i];
                    let mut part = part.lock().unwrap_or_else(|e| e.into_inner());
                    for &item in *run {
                        let row = &mut part[ordinal(item) - start];
                        if *row != SlabRefs::default() { refs.merge(std::mem::take(row)); }
                    }
                    refs
                });
                let mut all = SlabRefs::default();
                for part in parts { all.merge(part); }
                return Ok((items, data, all.seal()));
            }
            previous = Some((gaps.clone(), data));
            for (item, why) in parts.into_iter().flatten() {
                match (item, why) {
                    (_, Failure::Copy(o)) => gaps.copies[o as usize] = true,
                    (Item::Function(f), Failure::Leave(r)) => gaps.functions[f as usize] = Some(r),
                    (Item::Object(o), Failure::Leave(r)) => gaps.objects[o as usize] = Some(r),
                    (Item::Stub(_), Failure::Leave(r)) => return Err(format!("slab root: {r:?}")),
                }
            }
        }
    }

    fn note(&self, gaps: &Gaps, data: &Data, item: Item, refs: &mut SlabRefs, scratch: &mut Scratch) -> Result<(), Failure> {
        let code = self.content(gaps, data, item, scratch).map_err(Failure::Leave)?;
        let Scratch { relocs, locals } = scratch;
        refs.note(&self.env, self.part(item), code, relocs, locals).map_err(|e| match e {
            SlabRelocError::LaunchLiteral { .. } => Failure::Leave(Reason::LaunchLiteral),
            SlabRelocError::FarData(off) => {
                // A constant of Base becomes App's own. Anything else out there has one address.
                let local = relocs.iter().find(|r| r.off == off).map(|r| r.local as usize);
                let targets = match item {
                    Item::Function(f) => if let Code::Body(b) = self.plan.input.functions[f as usize].code { &self.plan.input.bodies[b as usize].targets[..] } else { &[] },
                    _ => &[],
                };
                match local.and_then(|l| Some((locals.get(l)?, targets.get(l)?))) {
                    Some((SlabLocal::BaseData(_), &Target::Object(o))) => Failure::Copy(o),
                    _ => Failure::Leave(Reason::FarData),
                }
            }
            _ => Failure::Leave(Reason::Binding),
        })
    }

    /// Places the functions, each App body after its pad and that after `stub` bytes, and after the
    /// first `n` items the islands of a group `(n, islands)`.
    fn lay(&self, gaps: &Gaps, items: &[Item], tables: &SlabTables, slots: &[u32], stub: u32, groups: &[(usize, Vec<Far>)]) -> Result<Laid, String> {
        let (plan, input) = (self.plan, &self.plan.input);
        let (x64, app) = (plan.contract.arch == TargetArch::X64, self.kind == SlabKind::App);
        let nf = input.functions.len();
        let pad: &[u8] = if x64 { &X64_PAD } else { &ARM64_PAD };
        let mut functions = vec![SlabFn { body: u32::MAX, pad: None }; 2 * nf];
        let mut end = advance(0, tables.veneers_len(plan.contract.arch) as u64)?;
        let (mut pc_map, mut patch_dir, mut islands) = (Vec::new(), Vec::new(), Vec::new());
        let mut groups = groups.iter().peekable();
        for &item in items {
            let (Item::Function(f) | Item::Stub(f)) = item else { continue };
            let body = match (item, input.functions[f as usize].code) { (Item::Function(_), Code::Body(b)) => Some(b as usize), _ => None };
            let (len, align) = match body {
                Some(b) => (input.bodies[b].record.code.len() as u64, u32::from(input.bodies[b].record.code_align)),
                None => (if x64 { 5 } else { 4 }, 16),
            };
            let padded = app && matches!(item, Item::Function(_));
            let at = align_up(advance(end, if padded { pad.len() as u64 + u64::from(stub) } else { 0 })?, align.max(8))?;
            end = advance(at, len)?;
            let place = SlabFn { body: at, pad: padded.then(|| at - pad.len() as u32) };
            functions[f as usize] = place;
            functions[nf + f as usize] = SlabFn { pad: None, ..place };
            pc_map.push(PcMapEntry { code_off: at, len: len as u32, slot_id: slots[f as usize] });
            if let Some(pad_off) = place.pad {
                patch_dir.push(PatchEntry { slot_id: slots[f as usize], pad_off, body_off: at, thunk_idx: patch_dir.len() as u32 });
            }
            if let Some((_, group)) = groups.next_if(|g| g.0 == pc_map.len()) {
                end = align_up(end, 16)?;
                for &to in group {
                    functions.push(SlabFn { body: end, pad: None });
                    islands.push(to);
                    end = advance(end, ARM64_ISLAND.len() as u64)?;
                }
            }
        }
        if !app {
            for f in 0..nf as u32 {
                if self.has_function(f) && gaps.functions[f as usize].is_none() { functions[f as usize] = functions[plan.canonical(f) as usize]; }
            }
        }
        Ok(Laid { functions, pc_map, patch_dir, islands, end })
    }

    /// Where the direct branch `r` goes, if an island can stand in between.
    fn branch(&self, r: &WireReloc, locals: &[SlabLocal]) -> Option<Far> {
        if r.field != RelocField::A64Branch26 || r.addend != 0 { return None; }
        let veneer = |v| Some(Far::Veneer(v));
        match (r.role, locals.get(r.local as usize)) {
            (RelocRole::TlsSlow, _) => veneer(Veneer::Host(self.env.tls_slow)),
            (RelocRole::Resume, _) => veneer(Veneer::Host(self.env.resume)),
            (RelocRole::Sym | RelocRole::Call | RelocRole::Thunk, Some(&SlabLocal::Function(i))) => Some(Far::Function(i)),
            (RelocRole::Sym | RelocRole::Call | RelocRole::Thunk, Some(&SlabLocal::BaseFunction(at))) => veneer(Veneer::Base(at)),
            (RelocRole::Sym, Some(&SlabLocal::HostFn(i))) => veneer(Veneer::Host(i)),
            _ => None,
        }
    }

    /// Where `to` is in CODE.
    fn place_of(&self, functions: &[SlabFn], tables: &SlabTables, to: Far) -> Option<u32> {
        match to {
            Far::Function(i) => functions.get(i as usize).map(|f| f.pad.unwrap_or(f.body)).filter(|&at| at != u32::MAX),
            Far::Veneer(v) => tables.veneer(self.env.arch, v).and_then(|at| u32::try_from(at).ok()),
        }
    }

    /// The islands a CODE larger than a branch's reach needs, for [`Self::lay`]: a group behind each
    /// half reach of code, for what the code there branches to and may not reach. `laid` is CODE
    /// without them. What moves by more than [`Reach::spare`] for them may miss one.
    fn islands(&self, gaps: &Gaps, data: &Data, items: &[Item], tables: &SlabTables, laid: &Laid, workers: usize) -> Result<Vec<(usize, Vec<Far>)>, String> {
        let Reach { branch, spare, .. } = self.plan.reach;
        let (region, near) = (branch / 2, branch - spare);
        let bodies = &items[..laid.pc_map.len()];
        let step = bodies.len().div_ceil(workers.max(1) * 8).max(1);
        let found = parallel(bodies.len().div_ceil(step), workers, |k| {
            let (mut far, mut scratch) = (BTreeSet::new(), Scratch::default());
            for (&item, row) in bodies.iter().zip(&laid.pc_map).skip(k * step).take(step) {
                self.content(gaps, data, item, &mut scratch).map_err(|r| format!("slab content: {r:?}"))?;
                for r in &scratch.relocs {
                    let Some(to) = self.branch(r, &scratch.locals) else { continue };
                    let at = self.place_of(&laid.functions, tables, to).ok_or("slab branch")?;
                    if at.abs_diff(row.code_off + r.off) > near { far.insert((row.code_off / region, to)); }
                }
            }
            Ok::<_, String>(far)
        });
        let mut all = BTreeSet::new();
        for far in found { all.append(&mut far?); }
        let mut groups: Vec<(usize, Vec<Far>)> = Vec::new();
        for (part, to) in all {
            let after = laid.pc_map.partition_point(|e| e.code_off / region <= part);
            match groups.last_mut().filter(|g| g.0 == after) {
                Some(group) => group.1.push(to),
                None => groups.push((after, vec![to])),
            }
        }
        Ok(groups)
    }

    /// Decides what the slab holds and where. What it cannot hold goes to `gaps`.
    fn place(&self, gaps: &mut Gaps, workers: usize, decode: &(impl Fn(&Body<'_>, &mut Vec<u8>) -> Option<Vec<aot_unwind::Function>> + Sync))
        -> Result<Placed, String> {
        let (plan, c, input) = (self.plan, &self.plan.contract, &self.plan.input);
        let (x64, app) = (c.arch == TargetArch::X64, self.kind == SlabKind::App);
        // A reused layer never gets here. Decode into owned rows only for
        // this layer, in parallel, then move them to the unwind encoder.
        let unwind = parallel_with(input.functions.len(), workers, |i, scratch| {
            if let Code::Body(b) = input.functions[i].code {
                if self.has_function(i as u32) {
                    let mut rows = decode(&input.bodies[b as usize], scratch)?;
                    for row in &mut rows { row.sort_rows(); }
                    return Some(rows);
                }
            }
            Some(Vec::new())
        });
        for (gap, rows) in gaps.functions.iter_mut().zip(&unwind) {
            if rows.is_none() { *gap = Some(Reason::Unwind); }
        }
        let (items, data, tables) = self.collect(gaps, workers)?;

        let nf = input.functions.len();
        let mut slots = vec![0; nf];
        for (slot, f) in (0..nf).filter(|&f| self.has_function(f as u32)).enumerate() { slots[f] = slot as u32; }
        let mut stub = 0;
        let mut laid = self.lay(gaps, &items, &tables, &slots, stub, &[])?;
        if app && laid.end > plan.reach.stubs {
            stub = ARM64_FAR_STUB.len() as u32;
            laid = self.lay(gaps, &items, &tables, &slots, stub, &[])?;
        }
        if laid.end > plan.reach.branch {
            let islands = self.islands(gaps, &data, &items, &tables, &laid, workers)?;
            let end = laid.end;
            laid = self.lay(gaps, &items, &tables, &slots, stub, &islands)?;
            // (no part of CODE moves on by more than its end, but for an alignment)
            if laid.end - end > plan.reach.spare { return Err(format!("slab islands: {} KB, more than a branch spares", (laid.end - end) >> 10)); }
        }
        let Laid { functions, pc_map, patch_dir, islands, end } = laid;
        let code_len = if x64 { end } else { align_up(end, 4)? };

        // The constructors follow the constants.
        let init_array_off = align_up(data.rodata, 4)?;
        let ctors = if app { &input.ctors[..] } else { &[] };
        let rodata_len = advance(init_array_off, ctors.len() as u64 * 4)?;

        let page = c.page_size;
        let code_off = page;
        let rodata_off = align_up(advance(code_off, code_len.into())?, page)?;
        let iat_off = align_up(advance(rodata_off, rodata_len.into())?, page)?;
        Ok(Placed { items, unwind, data, tables, slots, functions, pc_map, patch_dir, islands, stub, code_len, init_array_off, rodata_len, code_off, rodata_off, iat_off })
    }

    /// The slab's unwind table, a body's rows from its place in CODE.
    fn unwind(&self, p: &Placed, mut rows: Vec<Option<Vec<aot_unwind::Function>>>, workers: usize) -> Result<Vec<u8>, String> {
        let stub = aot_unwind::Function { fn_start_off: 0, fn_len: if self.env.arch == TargetArch::X64 { 5 } else { 4 }, fp_offset: 0,
            kind: FrameKind::FramelessLeaf, saved: Vec::new(), staged: Vec::new(), sites: Vec::new() };
        let mut placed = Vec::with_capacity(p.pc_map.len());
        for &item in &p.items {
            let (Item::Function(f) | Item::Stub(f)) = item else { continue };
            let at = p.functions[f as usize].body;
            match (item, self.plan.input.functions[f as usize].code) {
                (Item::Function(_), Code::Body(b)) => {
                    let len = self.plan.input.bodies[b as usize].record.code.len() as u64;
                    for row in rows[f as usize].iter().flatten() {
                        let inside = u64::from(row.fn_start_off) + u64::from(row.fn_len) <= len;
                        let start = at.checked_add(row.fn_start_off).filter(|_| inside)
                            .ok_or_else(|| format!("slab unwind: a row at {} of {} bytes leaves its body of {len}", row.fn_start_off, row.fn_len))?;
                        placed.push((start, row));
                    }
                }
                _ => placed.push((at, &stub)),
            }
        }
        // (the stubs and the islands are laid among the bodies)
        if !placed.is_sorted_by_key(|r| r.0) { placed.sort_unstable_by_key(|r| r.0); }
        let table = aot_unwind::encode_placed(self.plan.contract.unwind, &placed, workers).map_err(|e| format!("slab unwind: {e:?}"));
        drop(placed);
        // Each row owns its lists.
        let per = rows.len().div_ceil(workers.max(1)).max(1);
        crate::pool::scope(|scope| for part in rows.chunks_mut(per) { scope.spawn(|| part.fill_with(|| None)); });
        table
    }

    /// The slab of what [`Self::place`] placed, with the `gaps` it left.
    fn link<B>(&self, gaps: &Gaps, mut placed: Placed, workers: usize, encode: &impl Fn(Segments) -> Result<B, String>) -> Result<Slab<B>, String> {
        if self.kind == SlabKind::Base { relax_base::test_point!("slab-link-base"); }
        let (plan, c, input) = (self.plan, &self.plan.contract, &self.plan.input);
        let (x64, app, nf, page) = (c.arch == TargetArch::X64, self.kind == SlabKind::App, input.functions.len(), c.page_size);
        let frames = std::mem::take(&mut placed.unwind);
        let Placed { items, data, tables, slots, functions, pc_map, patch_dir, code_len, init_array_off, rodata_len, code_off, rodata_off, iat_off, islands, stub, .. } = &placed;
        let (code_len, init_array_off, rodata_len, code_off, rodata_off, iat_off) = (*code_len, *init_array_off, *rodata_len, *code_off, *rodata_off, *iat_off);
        let entry = |f: u32| { let f = functions[f as usize]; f.pad.unwrap_or(f.body) };
        let ctors = if app { &input.ctors[..] } else { &[] };
        let pad: &[u8] = if x64 { &X64_PAD } else { &ARM64_PAD };
        let place = SlabPlace { va: preferred_va(self.kind), base_va: if app { BASE_VA } else { 0 }, code: code_off, rodata: rodata_off, iat: iat_off,
            functions, data: &data.at };
        let linker = SlabLinker { env: &self.env, tables, place };
        let fail = |e: SlabRelocError| format!("slab link: {e:?}");

        let mut code = vec![0; code_len as usize];
        if x64 {
            let step = code.len().div_ceil(workers.max(1)).max(1);
            crate::pool::scope(|scope| for part in code.chunks_mut(step) { scope.spawn(|| part.fill(0xcc)); });
        }
        let mut rodata = vec![0; rodata_len as usize];
        let mut rwdata = vec![0; (data.init - data.start) as usize];
        let veneers = linker.veneer_code().map_err(fail)?;
        code[..veneers.len()].copy_from_slice(&veneers);
        for e in patch_dir {
            code[e.pad_off as usize..][..pad.len()].copy_from_slice(pad);
            code[(e.pad_off - stub) as usize..e.pad_off as usize].copy_from_slice(&ARM64_FAR_STUB[..*stub as usize]);
        }
        // The islands by where they go: (place, the linker's number).
        let first = functions.len() - islands.len();
        let mut by_target: BTreeMap<Far, Vec<(u32, u32)>> = BTreeMap::new();
        for (&to, i) in islands.iter().zip(first..) { by_target.entry(to).or_default().push((functions[i].body, i as u32)); }
        for (&f, out) in ctors.iter().zip(rodata[init_array_off as usize..].chunks_exact_mut(4)) { out.copy_from_slice(&entry(f).to_le_bytes()); }
        // Each segment is monotone in item order once zero-filled objects
        // (which have no template or relocations) are left out.
        let (bodies, objects) = items.split_at(pc_map.len());
        let (ro, rw): (Vec<_>, Vec<_>) = objects.iter().copied().filter(|item| match item {
            Item::Object(o) => !input.objects[*o as usize].record.kind.zero_filled(),
            _ => unreachable!(),
        }).partition(|&item| self.part(item) == SlabPart::Rodata);
        let offset = |item: Item| match item {
            Item::Function(f) | Item::Stub(f) => functions[f as usize].body,
            Item::Object(o) => data.at[o as usize] - if input.objects[o as usize].private { data.start } else { 0 },
        };
        let step = items.len().div_ceil(workers.max(1) * 8).max(1);
        let mut pieces = Vec::new();
        for (part, run, mut rest) in [(SlabPart::Code, bodies, &mut code[..]), (SlabPart::Rodata, &ro, &mut rodata[..]),
            (SlabPart::RwData, &rw, &mut rwdata[..])] {
            let mut start = 0;
            for (i, chunk) in run.chunks(step).enumerate() {
                let end = run.get((i + 1) * step).map_or(start + rest.len() as u32, |&item| offset(item));
                let (out, after) = rest.split_at_mut((end - start) as usize);
                pieces.push((part, chunk, start, Mutex::new(out)));
                (rest, start) = (after, end);
            }
        }
        let link = |i: usize| {
            let (part, run, start, piece) = &pieces[i];
            let mut piece = piece.lock().unwrap_or_else(|e| e.into_inner());
            let (mut fixups, mut scratch) = (Vec::new(), Scratch::default());
            for &item in *run {
                let at = offset(item);
                let bytes = self.content(gaps, data, item, &mut scratch).map_err(|r| format!("slab content: {r:?}"))?;
                let out = piece.get_mut((at - start) as usize..).and_then(|c| c.get_mut(..bytes.len())).ok_or("slab segment place")?;
                out.copy_from_slice(bytes);
                if *part == SlabPart::Code && !islands.is_empty() {
                    let Scratch { relocs, locals } = &mut scratch;
                    for r in relocs {
                        let Some(to) = self.branch(r, locals) else { continue };
                        let from = at + r.off;
                        let far = |to: u32| to.abs_diff(from) > plan.reach.branch;
                        if self.place_of(functions, tables, to).is_none_or(|to| !far(to)) { continue; }
                        // (none in reach: the linker refuses the branch)
                        let near = by_target.get(&to).into_iter().flatten().min_by_key(|i| i.0.abs_diff(from)).filter(|i| !far(i.0));
                        let Some(&(_, island)) = near else { continue };
                        (r.role, r.local) = (RelocRole::Sym, locals.len() as u32);
                        locals.push(SlabLocal::Function(island));
                    }
                }
                linker.link(*part, out, at, &scratch.relocs, &scratch.locals, &mut fixups).map_err(fail)?;
            }
            Ok::<_, String>((*part, fixups))
        };
        let (linked, unwind) = crate::pool::scope(|scope| {
            let unwind = scope.spawn(|| self.unwind(&placed, frames, workers));
            (parallel(pieces.len(), workers, link), done(unwind.join()))
        });
        drop(pieces);
        let unwind = unwind?;
        // A stub is no function of the linker's. For its islands it is one more.
        let mut targets = functions.clone();
        let of_island: Vec<u32> = islands.iter().map(|&to| match to {
            Far::Function(i) => Ok(i),
            Far::Veneer(_) => {
                targets.push(SlabFn { body: self.place_of(functions, tables, to).ok_or("slab stub")?, pad: None });
                Ok(targets.len() as u32 - 1)
            }
        }).collect::<Result<_, String>>()?;
        let far = SlabLinker { place: SlabPlace { functions: &targets, ..place }, ..linker };
        for (to, f) in of_island.into_iter().zip(&functions[first..]) {
            let out = &mut code[f.body as usize..][..ARM64_ISLAND.len()];
            out.copy_from_slice(&ARM64_ISLAND);
            let part = |off, field| WireReloc { off, field, role: RelocRole::Sym, local: 0, addend: 0 };
            far.link(SlabPart::Code, out, f.body, &[part(0, RelocField::A64Adrp), part(4, RelocField::A64AddLo12)], &[SlabLocal::Function(to)], &mut Vec::new()).map_err(fail)?;
        }
        let (mut base_relocs, mut vtable_fixups, mut rwdata_fixups) = (Vec::new(), Vec::new(), Vec::new());
        for run in linked {
            let (part, fixups) = run?;
            let rows = match part {
                SlabPart::Code => &mut base_relocs,
                SlabPart::Rodata => &mut vtable_fixups,
                SlabPart::RwData => &mut rwdata_fixups,
            };
            rows.extend(fixups);
        }
        for rows in [&mut base_relocs, &mut vtable_fixups, &mut rwdata_fixups] { rows.sort_unstable_by_key(|f| f.off); }

        let outside: BTreeMap<u32, String> = (0..nf as u32).filter(|&f| gaps.functions[f as usize].is_some()
            && tables.word(IatWord::Host(input.imports.len() as u32 + f)).is_some())
            .map(|f| (f, format!("fn:{}", hex(&input.functions[f as usize].sym)))).collect();
        let (iat_got, iat, iat_names) = linker.iat(|i| match input.imports.get(i as usize) {
            Some((kind, name)) => Some((*kind, name.as_str())),
            None => outside.get(&(i - input.imports.len() as u32)).map(|n| (IatKind::Runtime, n.as_str())),
        }).map_err(fail)?;
        let addr_taken = if app { Vec::new() } else { self.addresses(gaps, items, slots, functions) };

        let header = SlabView {
            slab_key: plan.key(self.kind)?, preferred_va: place.va,
            base_slab_key: if app { plan.key(SlabKind::Base)? } else { Id::ZERO }, base_preferred_va: place.base_va,
            entry_off: input.entry.filter(|_| app).map_or(NO_ENTRY, entry), init_array_off, init_array_len: ctors.len() as u32 * 4,
            tls: plan.wire_tls(self.kind), bss_len: u64::from(data.end - data.init), ..SlabView::new(plan.arch(), self.kind, page)
        };
        let side = self.side(gaps, data, entry, [header.slab_key, header.base_slab_key]);
        let segments = Segments { header, code, rodata, iat_got, rwdata, unwind, pc_map: placed.pc_map, iat, iat_names,
            vtable_fixups, rwdata_fixups, base_relocs, patch_dir: placed.patch_dir, addr_taken };
        let view = segments.view();
        let wire = |e: relax_pool_wire::WireError| format!("slab: {e}");
        for (s, off) in [(SlabSegment::Code, code_off), (SlabSegment::Rodata, rodata_off), (SlabSegment::IatGot, iat_off)] {
            if view.segment(s).map_err(wire)?.off != u64::from(off) { return Err("slab segments".into()); }
        }
        let len = view.encoded_len().map_err(wire)? as usize;
        let (summary, imports) = Slab::details(&view, &side, len).ok_or("slab side")?;
        Ok(Slab { key: view.slab_key, side, bytes: encode(segments)?, summary, imports })
    }

    /// The functions whose address a record of the slab takes, each with its one entry.
    fn addresses(&self, gaps: &Gaps, items: &[Item], slots: &[u32], functions: &[SlabFn]) -> Vec<AddrTakenEntry> {
        let input = &self.plan.input;
        let mut taken = vec![false; input.functions.len()];
        for &item in items {
            let (relocs, targets) = match item {
                Item::Function(f) => {
                    let Code::Body(b) = input.functions[f as usize].code else { continue };
                    (input.bodies[b as usize].record.relocs, &input.bodies[b as usize].targets)
                }
                Item::Object(o) => (input.objects[o as usize].record.relocs, &input.objects[o as usize].targets),
                Item::Stub(_) => continue,
            };
            for r in relocs.iter().filter(|r| r.role == RelocRole::Thunk) {
                if let Some(&Target::Function(f)) = targets.get(r.local as usize) { taken[f as usize] = gaps.functions[f as usize].is_none(); }
            }
        }
        (0..taken.len()).filter(|&f| taken[f]).map(|f| AddrTakenEntry { canonical_idx: slots[f], code_off: functions[f].body }).collect()
    }

    fn side(&self, gaps: &Gaps, data: &Data, entry: impl Fn(u32) -> u32, keys: [Id; 2]) -> Side {
        let (plan, input) = (self.plan, &self.plan.input);
        let mut rows = Vec::new();
        let mut row = |role, id, value| rows.push(SideRow { role, id, value });
        for (f, i) in input.functions.iter().zip(0..).filter(|(_, i)| self.has_function(*i)) {
            match gaps.functions[i as usize] {
                Some(why) => row(SideRole::Excluded, f.sym, why as u32),
                None => row(SideRole::Function, f.sym, entry(i)),
            }
        }
        for (o, i) in input.objects.iter().zip(0..).filter(|(_, i)| self.has_object(gaps, *i)) {
            let id = o.record.data_id;
            match gaps.objects[i as usize] {
                Some(why) => row(SideRole::Dropped, id, why as u32),
                None => row(if o.private { SideRole::Static } else { SideRole::Constant }, id, data.at[i as usize]),
            }
        }
        for (t, &at) in input.tls.iter().zip(&plan.tls) {
            let i = t.template as usize;
            if plan.objects[i] != Some(self.kind) || gaps.objects[i].is_some() { continue; }
            row(if t.fixed { SideRole::TlsFixed } else { SideRole::TlsBlock }, input.objects[t.template as usize].record.data_id, at);
        }
        for (&id, &(_, n)) in input.sites.iter().zip(&plan.sites).filter(|(_, s)| s.0 == self.kind) { row(SideRole::Site, id, n); }
        let [slab, base] = keys;
        Side { slab, app: Id::ZERO, base, rows }
    }
}

impl Plan<'_> {
    /// Links both slabs. Their bytes depend on the input alone, never on `workers`.
    pub fn build(&self, workers: usize) -> Result<Slabs, String> {
        self.build_unless(workers, |_| false)?.ok_or_else(|| "slab build stopped".into())
    }

    /// [`Self::build`], or None if `stored` says that it has the slabs of the keys, Base's first.
    pub fn build_unless(&self, workers: usize, stored: impl FnOnce([Id; 2]) -> bool + Send) -> Result<Option<Slabs>, String> {
        if stored([self.key(SlabKind::Base)?, self.key(SlabKind::App)?]) { return Ok(None); }
        // The public plan is reusable and may carry caller-supplied frames.
        self.build_with(workers, Reuse::Neither, |body, _| body.unwind.clone(), Segments::bytes).map(Some)
    }

    fn build_for_store(&self, workers: usize, reuse: Reuse<Payload>) -> Result<Slabs<Payload>, String> {
        self.build_with(workers, reuse, |body, scratch| frames(self.contract.unwind, &body.record, scratch),
            |segments| Ok(Payload::Fresh(Box::new(segments))))
    }

    fn build_with<B: Send>(&self, workers: usize, reuse: Reuse<B>,
        decode: impl Fn(&Body<'_>, &mut Vec<u8>) -> Option<Vec<aot_unwind::Function>> + Sync,
        encode: impl Fn(Segments) -> Result<B, String> + Sync) -> Result<Slabs<B>, String> {
        let base = Layer { plan: self, kind: SlabKind::Base, env: self.env(SlabKind::Base), base: None };
        let build_app = |linked: &Linked, gaps: &mut Gaps| {
            let app = Layer { plan: self, kind: SlabKind::App, env: self.env(SlabKind::App), base: Some(linked) };
            let placed = app.place(gaps, workers, &decode)?;
            app.link(gaps, placed, workers, &encode)
        };
        if let Reuse::Base(base, linked, mut gaps) = reuse {
            return Ok(Slabs { base, app: build_app(&linked, &mut gaps)? });
        }
        let mut gaps = Gaps::new(&self.input);
        let placed = base.place(&mut gaps, workers, &decode)?;
        let linked = placed.linked(&self.input.objects);
        let mut right = gaps.clone();
        crate::pool::scope(|scope| {
            let base = scope.spawn(|| base.link(&gaps, placed, workers, &encode));
            let app = build_app(&linked, &mut right)?;
            Ok(Slabs { base: done(base.join())?, app })
        })
    }
}

impl aot_unwind::Function {
    /// An ordinary frame declared at entry with no cleanup sites has a one-to-one
    /// representation in the record. Leave late frames and joined bodies to the
    /// general compiled-body reader.
    fn from_parts(arch: aot_unwind::Arch, code: &[u8], unwind: &[u8], frame_size: u32, text: u32) -> Option<Self> {
        let x64 = arch == aot_unwind::Arch::X64SysV;
        let prologue = if x64 { [0x55, 0x48, 0x89, 0xe5] } else { [0xfd, 0x7b, 0xbf, 0xa9] };
        if code.len() % 4 != 0 || unwind.len() % 4 != 0 || !code.get(..text as usize)?.starts_with(&prologue) { return None; }
        let split = rir::split_unwind_info(unwind);
        let host = split.host?;
        if split.code_len != 0 || split.part.is_some() || !host.pads.is_empty() || host.sp_off != frame_size
            || x64 && frame_size < host.saved.len() as u32 * 8 { return None; }
        Some(Self { fn_start_off: 0, fn_len: text, kind: FrameKind::StandardFp, fp_offset: frame_size,
            saved: host.saved.into_vec(), staged: host.staged.into_vec(), sites: Vec::new() })
    }
}

/// A body's unwind rows, from its own start. None if the format has no words for its frame.
fn frames(arch: aot_unwind::Arch, r: &FnRecord<'_>, scratch: &mut Vec<u8>) -> Option<Vec<aot_unwind::Function>> {
    if r.entry_off != 0 { return None; }
    let text_len = u32::try_from(r.text_len).ok()?;
    if r.part.is_none() {
        if let Some(frame) = aot_unwind::Function::from_parts(arch, r.code, r.unwind, r.frame_size, text_len) { return Some(vec![frame]); }
        scratch.clear();
        scratch.extend_from_slice(r.code);
        scratch.extend_from_slice(r.unwind);
    } else {
        *scratch = crate::jit::pool_link::body_bytes(r).ok()?;
    }
    // A record's frame includes the registers x64 pushes, the back end's does not.
    let pushed = if arch == aot_unwind::Arch::X64SysV { rir::split_unwind_info(scratch).host?.saved.len() as u32 * 8 } else { 0 };
    let body = rir::Compiled {
        used_features: 0, code: std::mem::take(scratch), pc_map: Vec::new(), frame_size: r.frame_size.checked_sub(pushed)?,
        text_len, alloc_sig: 0, relocs: Vec::new(), part_calls: Vec::new(), rir_map: Vec::new(), rir_emitted: String::new(),
    };
    let frames = aot_unwind::Function::from_compiled(arch, 0, &body).ok();
    *scratch = body.code;
    frames
}

fn unhex(s: &str) -> Option<Id> {
    let mut id = Id::ZERO;
    if s.len() != 2 * Id::LEN { return None; }
    for (b, h) in id.0.iter_mut().zip(s.as_bytes().chunks(2)) { *b = u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()?; }
    Some(id)
}

fn hex(id: &Id) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(2 * Id::LEN);
    for b in id.0 { let _ = write!(s, "{b:02x}"); }
    s
}

// ------------------------------------------------------------ the pool

/// Collects whether everything a symbol names is of an immutable crate.
struct Crates<'c> { immutable: &'c HashSet<Id>, all: bool }

impl image::TypeVisitor for Crates<'_> {
    fn definition(&mut self, d: &mut crate::cache::D) -> Option<()> {
        let krate = DefPathId::namespace(d.bytes()?)?;
        self.all &= self.immutable.contains(&krate);
        Some(())
    }
    fn file(&mut self, d: &mut crate::cache::D) -> Option<()> { d.take(Id::LEN).map(|_| ()) }
}

/// Whether the symbol `r` names nothing but `immutable` crates.
fn names_only(immutable: &HashSet<Id>, arena: &SymArena, r: SymRef) -> bool {
    let mut crates = Crates { immutable, all: true };
    pool_dag::visit_symbol(arena, r, &mut crates, |c, r| { c.all &= c.immutable.contains(&arena.krate(r)); Some(()) }).is_some() && crates.all
}

/// What runs for a slot of the app.
enum Runs { Entry(FunctionEntry), Alias(Id), Nothing }

/// The identities of some rows of the app: a function with its row and whether it names only
/// immutable crates, and a definition with its logical crate.
#[derive(Default)]
struct Names { symbols: Vec<(Id, PoolSymDesc)>, digests: Vec<(Id, Id)>, defs: Vec<(Id, Option<Id>)>, paths: Vec<(Id, String)>, functions: Vec<(Id, u64, bool, Runs)> }

impl Names {
    /// Takes an identity that is no function's. False: it is one.
    fn other(&mut self, id: &Identity<'_>) -> Result<bool, String> {
        let (key, bytes) = (id.namespace, id.payload);
        match id.tag {
            dictionary::SYMBOL => self.symbols.push((key, PoolSymDesc::decode(bytes).map_err(|e| e.to_string())?)),
            dictionary::DATA => self.digests.push((key, Id(bytes.get(..Id::LEN).ok_or("slab data identity")?.try_into().unwrap()))),
            dictionary::DEF => self.defs.push((key, DefPathId::namespace(bytes))),
            dictionary::FILE => self.paths.push((key, String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string())?)),
            t => return Ok(t >= dictionary::CERT),
        }
        Ok(true)
    }
}

/// The thread-local contract of the process the slabs are for.
#[derive(Clone, Copy, Debug)]
pub struct HostTls { pub shape: pool_data::KeyShape, pub key: Key, pub fixed: Option<i32> }

/// What [`materialize`] did, for a log and a benchmark.
#[derive(Clone, Debug, Default)]
pub struct Report { pub reused: bool, pub slabs: Vec<Summary> }

#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub name: String,
    pub bytes: usize,
    pub functions: usize,
    pub base_relocs: usize,
    pub vtable_fixups: usize,
    pub rwdata_fixups: usize,
    pub imports: usize,
    pub excluded: BTreeMap<Reason, usize>,
}

/// The crates of the app that an edit of the app does not change: the registry's, and std's from
/// the folder `std`, which a checkout of Relax holds inside its workspace.
pub fn immutable_crates(root: &[u8], sequence: u64, std: &str) -> Option<HashSet<Id>> {
    let (_, recipe) = crate::codedb::CodeDbRoot::decode_recipe(root, sequence).ok()?;
    let std = crate::dirs::Anchors::current(std).anchored(std)?;
    Some(recipe.crates.iter().filter(|c| immutable_root(&c.root, &std)).map(|c| c.id.logical).collect())
}

/// Whether a crate's anchored root is in the registry or in std's anchored folder.
fn immutable_root(root: &str, std: &str) -> bool {
    root.starts_with("\0cargo\0") || root.strip_prefix(std).is_some_and(|rest| rest.starts_with('/') || std.ends_with('\0'))
}

/// What a projected install knows of its app's slabs before its image is written: all that they hold
/// comes from the packs it staged. Only their launch record names the image.
pub struct Ahead {
    seal: AppSeal,
    sequence: u64,
    tls: HostTls,
    immutable: HashSet<Id>,
    placed: std::sync::Arc<crate::cache::pool_stream::Placements>,
    parts: Vec<Result<Names, String>>,
}

impl Ahead {
    /// Names the rows of the app: `slots`, which are `rows`, then `rest`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn name(root: &Path, seal: AppSeal, sequence: u64, placed: &std::sync::Arc<crate::cache::pool_stream::Placements>, arena: &SymArena,
        slots: &[super::CheckedSlot], rows: &[super::BindingSpec], rest: &[super::BindingSpec]) -> Result<Self, String> {
        let _kept = crate::zone_alloc::kept();
        let tls = crate::jit::cache_target::slab_tls().ok_or("no slabs for this host")?;
        // (no launch takes slabs of an epoch that is not known)
        pool_io::settled_epoch(root).ok_or("unknown epoch")?;
        if slots.len() != rows.len() || slots.is_empty() { return Err("slab bindings".into()); }
        let immutable = immutable_of(root, &seal, sequence)?;
        let workers = crate::cache::image_workers();
        let step = slots.len().div_ceil(workers * 8).max(1);
        let other = rest.len().div_ceil(workers * 4).max(1);
        let split = slots.len().div_ceil(step);
        let parts = parallel(split + rest.len().div_ceil(other), workers, |part| {
            let mut out = Names::default();
            let Some(at) = part.checked_sub(split) else {
                for (i, (slot, row)) in slots.iter().zip(rows).enumerate().skip(part * step).take(step) {
                    let r = slot.reference;
                    let (_, body) = placed.function(&row.fn_code_key).ok_or("missing slab placement")?;
                    if body.shape.owner != arena.sym(arena.resolve(r)) || !body.entry.eligible(row.fn_code_key, arena.mode(r)) {
                        return Err("changed slab placement".to_string());
                    }
                    out.functions.push((arena.sym(r), i as u64, names_only(&immutable, arena, r), runs(arena, r, Runs::Entry(body.entry))));
                }
                return Ok(out);
            };
            for row in rest.iter().skip(at * other).take(other) {
                if !out.other(&Identity::decode(&row.identity).map_err(|e| e.to_string())?)? { return Err("slab identity".into()); }
            }
            Ok(out)
        });
        Ok(Self { seal, sequence, tls, immutable, placed: placed.clone(), parts })
    }

    /// Starts the thread that links the slabs, for [`Linking::link`] to give it the rest of the
    /// image. With `early` it reads the functions meanwhile, whose packs the walk has staged.
    pub(super) fn start(self, pool: &std::sync::Arc<DesktopPool>, early: bool) -> Option<Linking> {
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        let ((plan, planned), (send, receive)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let (pool, cancel, bindings) = (pool.clone(), Discarded(cancelled.clone()), self.rows());
        let thread = crate::run_threads::spawn("relax-slabs", move || {
            relax_base::test_point!("slabs-thread");
            self.run(&pool, &cancel, &planned, &receive, early);
            relax_base::test_point!("slabs-thread-end");
        }).ok()?;
        Some(Linking { bindings, plan: Some(plan), send: Some(send), cancelled, thread: Some(thread) })
    }

    fn rows(&self) -> u64 { self.parts.iter().flatten().map(|p| p.functions.len() as u64).sum() }

    fn run(self, pool: &DesktopPool, cancel: &Discarded, planned: &std::sync::mpsc::Receiver<Planned>,
        receive: &std::sync::mpsc::Receiver<Receipt>, early: bool) {
        let _kept = crate::zone_alloc::kept();
        let (t, seal, sequence, tls) = (std::time::Instant::now(), self.seal, self.sequence, self.tls);
        let receipt = OnceLock::new();
        let waited = std::cell::Cell::new(std::time::Duration::ZERO);
        // Nothing of a publication that gives no receipt is kept.
        let published = || {
            if receipt.get().is_none() {
                let t = std::time::Instant::now();
                let given = receive.recv().map_err(|_| "cancelled")?;
                waited.set(t.elapsed());
                let _ = receipt.set(given);
            }
            receipt.get().ok_or_else(|| "cancelled".to_string())
        };
        let built = (|| {
            let bindings = self.rows();
            let Self { immutable, placed, parts, .. } = self;
            let workers = crate::cache::image_workers();
            let wait = || {
                let plan = planned.recv().map_err(|_| "cancelled".to_string())?;
                if !plan.beside { published()?; }
                Ok::<_, String>(plan)
            };
            // (the streams borrow the files: these go last)
            let (packs, files);
            let plan = if early { None } else { Some(wait()?) };
            let staged = placed.heads.values().map(|p| Some((pack_file(pool, &p.entry)?, *p))).collect::<Option<Vec<_>>>().ok_or("slab pack")?;
            let heads: Vec<_> = staged.iter().map(|(file, p)| (&**file, p.entry, Some(p.head_sha256))).collect();
            let (late, mut streams) = (OnceLock::new(), Streams::open(&heads, workers)?);
            streams.late = Some(&late);
            let rows = Named::new(bindings, parts, Vec::new(), &streams, workers)?;
            let plan = match plan { Some(plan) => plan, None => wait()? };
            let roots = plan.roots;
            (packs, files) = (plan.packs, plan.files);
            // What the plan packed itself.
            let rest: Vec<_> = packs.iter().zip(&files).zip(plan.heads).filter(|((e, _), _)| !staged.iter().any(|(_, p)| p.entry == **e))
                .map(|((&entry, file), head)| (&**file, entry, Some(head))).collect();
            debug_assert!(rest.iter().all(|(_, e, _)| !streams.packs.contains_key(&e.pack_id)));
            let _ = late.set(Streams::open(&rest, workers)?.packs);
            let checked = OnceLock::new();
            let image = || {
                if let Some(&image) = checked.get() { return Ok(image); }
                let receipt = published()?;
                relax_base::test_point!("slab-committed");
                // The pinned catalog has to select this very image, of these very packs.
                let text = |e: PoolOpError| e.to_string();
                let at = IndexBytes::default().locate(pool, &receipt.lease, receipt.image.tuple, &seal, cancel).map_err(text)?;
                let same = at.is_some_and(|at| at.packs == packs && at.page.is_some_and(|p| p.file == receipt.image.file && Some(LaunchPage::of(&p)) == receipt.image.launch));
                if same { Ok(*checked.get_or_init(|| receipt.image)) } else { Err("another image was published".to_string()) }
            };
            let rows = Rows { roots, immutable: &immutable, rows, spent: placed };
            link(pool, rows, &streams, &seal, tls, &pool.layout().root().join(FOLDER), workers, cancel, image)
        })();
        match built {
            Ok(done) => say(Ok(done), t.elapsed(), waited.get(), cancel),
            Err(_) if published().is_err() => {}
            // What kept it from linking ahead need not be so for the image in the pool.
            Err(_) => if let Some(r) = receipt.get() {
                build_for(pool, &r.lease, r.image.tuple, pool.layout().root(), &seal, sequence, tls, crate::cache::image_workers(), cancel);
            },
        }
    }
}

/// What the plan of an image adds to what its app's names say.
struct Planned {
    packs: Vec<PackEntry>,
    /// The digest of each one's head, as its writer made it.
    heads: Vec<Id>,
    files: Vec<crate::pack::Bytes>,
    roots: Roots<'static>,
    /// Link before the image is published.
    beside: bool,
}

fn pack_file(pool: &DesktopPool, p: &PackEntry) -> Option<crate::pack::Bytes> {
    crate::pack::Bytes::map(&pool.layout().file(PoolFile { kind: PoolFileKind::Pack, id: p.pack_id })).filter(|b| b.len() as u64 == p.file_len)
}

/// The packs whose records the slabs take, by id. `late` has those that were opened after the first
/// records were read.
struct Streams<'s, 'f> { packs: HashMap<FileId16, PackStream<'f>>, late: Option<&'s OnceLock<HashMap<FileId16, PackStream<'f>>>> }

impl<'s, 'f> Streams<'s, 'f> {
    fn open(files: &[(&'f [u8], PackEntry, Option<Id>)], workers: usize) -> Result<Self, String> {
        let packs = PackStream::open_code_only(files, workers).map_err(|e| e.to_string())?;
        Ok(Self { packs: files.iter().map(|f| f.1.pack_id).zip(packs).collect(), late: None })
    }

    fn get(&self, pack: &FileId16) -> Option<&PackStream<'f>> {
        self.packs.get(pack).or_else(|| self.late?.get()?.get(pack))
    }
}

/// What the publication of an image gives the thread that links its slabs. The lease keeps the
/// image's files. `freed` frees the symbols of the walk.
struct Receipt { lease: crate::cache::pool_desktop::DesktopLease, image: Selected, freed: Option<std::thread::JoinHandle<()>> }

impl Drop for Receipt {
    fn drop(&mut self) {
        if let Some(freed) = self.freed.take() { let _ = freed.join(); }
    }
}

/// The slabs of an image that is being published. Dropped before [`Self::publish`], it ends the
/// thread, which has written nothing by then.
pub struct Linking {
    bindings: u64,
    plan: Option<std::sync::mpsc::Sender<Planned>>,
    send: Option<std::sync::mpsc::Sender<Receipt>>,
    cancelled: std::sync::Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Discarded(std::sync::Arc<AtomicBool>);

impl Cancel for Discarded {
    fn cancelled(&self) -> bool { self.0.load(Ordering::Relaxed) || crate::run_threads::run_ending() }
}

impl Linking {
    /// Gives the thread the image to be, `model`, whose packs are all in the pool, each as `proofs`
    /// has it. With `beside`
    /// false it waits for the image before it links. False: no slabs can be made ahead of it.
    pub(super) fn link(&mut self, pool: &DesktopPool, model: &pool_pack::IndexModel, proofs: &super::PackProofs, beside: bool) -> bool {
        let given = || {
            let (_, app) = crate::cache::pool_index::only_app(model).ok()?;
            let packs: Vec<PackEntry> = model.packs.values().copied().collect();
            let heads = packs.iter().map(|p| proofs.get(&p.pack_id).filter(|b| b.entry == *p).map(|b| b.head_sha256)).collect::<Option<Vec<_>>>()?;
            // (open from here on: the stage that holds them can end first)
            let files = packs.iter().map(|p| pack_file(pool, p)).collect::<Option<Vec<_>>>()?;
            let roots = Roots { bindings: self.bindings, entry: app.recipe.entry, ctors: app.recipe.ctors.clone(), data: Objects::Packed(model.data.values().copied().collect()) };
            Some(Planned { packs, heads, files, roots, beside })
        };
        let (Some(given), Some(plan)) = (given(), self.plan.take()) else { return false };
        plan.send(given).is_ok()
    }

    /// The generation `tuple` has the image: the slabs are for it. None: it is no longer current.
    /// The symbols of the walk, `walked`, are many small allocations: a thread of their own frees
    /// them while the slabs link, and ends before the slabs' thread does.
    pub(super) fn publish(mut self, pool: &DesktopPool, tuple: GenTuple, page: &PageEntry, walked: SymArena) -> Option<std::thread::JoinHandle<()>> {
        let lease = pool.pin_generation().ok()?.filter(|l| l.selector().current == tuple)?;
        let send = self.send.take()?;
        let image = Selected { tuple, file: page.file, launch: Some(LaunchPage::of(page)) };
        let freed = crate::run_threads::spawn_sized("relax-slabs-free", 2 << 20, move || drop(walked)).ok();
        send.send(Receipt { lease, image, freed }).ok()?;
        self.thread.take()
    }
}

impl Drop for Linking {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else { return };
        self.cancelled.store(true, Ordering::Relaxed);
        (self.plan, self.send) = (None, None);
        // (it may need the workers this one counts among)
        let _budget = crate::pool::suspend();
        let _ = thread.join();
    }
}

/// The recipe fields the linker uses, and the objects in the selected image.
struct Roots<'s> { bindings: u64, entry: u64, ctors: Vec<u64>, data: Objects<'s> }

/// Where an app's objects come from.
enum Objects<'s> {
    /// Their records are in its packs.
    Packed(Vec<DataEntry>),
    /// By the data rows of its image, which ascend by identity: each with whether every domain has
    /// its own. The launch finds them by those rows.
    Placed(Vec<(DataRecord<'s>, bool)>),
}

/// Builds the slabs of the app `seal` names in the generation `tuple`, unless `dir` has them.
/// `None` if the generation holds no page of it that lists every record, or if the app has a newer
/// image, whose slabs are the ones to keep.
pub fn materialize<R>(reader: &R, lease: &R::Lease, tuple: GenTuple, seal: &AppSeal, immutable: &HashSet<Id>, tls: HostTls, dir: &Path,
    workers: usize, cancel: &(dyn Cancel + Sync)) -> Result<Option<Report>, String>
where R: PoolReader + Sync, R::Lease: Sync {
    let text = |e: &dyn std::fmt::Display| e.to_string();
    let mut held = IndexBytes::default();
    let Some(at) = held.locate(reader, lease, tuple, seal, cancel).map_err(|e| text(&e))? else { return Ok(None) };
    let image = at.page.as_ref().map_or(tuple.index_id, |p| p.file);
    let launch = at.page.as_ref().map(LaunchPage::of);
    let wire = |e: relax_pool_wire::WireError| e.to_string();

    // The pinned catalog selected this exact image. Only a rebuild needs its tables.
    let packs = &at.packs;
    let (tables, files) = crate::pool::scope(|scope| {
        let files = scope.spawn(|| parallel(packs.len(), workers, |i| {
            file_bytes(reader, lease, PoolFile { kind: PoolFileKind::Pack, id: packs[i].pack_id }, packs[i].file_len, cancel)
        }).into_iter().collect::<Result<Vec<_>, _>>());
        let tables = held.open_tables(reader, lease, tuple, &at, workers, cancel).and_then(|(index, page)| {
            let app = index.app(seal.key)?;
            Ok((index, app, page.map(|p| p.projection()).transpose()?.flatten()))
        });
        (tables, done(files.join()))
    });
    let ((index, app, projection), files) = (tables.map_err(|e| text(&e))?, files.map_err(|e| text(&e))?);
    let bytes = index.bytes(Section::FastLaunch);
    let fast = if bytes.is_empty() { None } else {
        let fast = relax_pool_wire::fast::FastLaunch::decode(bytes).map_err(wire)?;
        fast.check().map_err(wire)?;
        if fast.pack_heads.len() != packs.len() { return Err("slab pack count".into()); }
        Some(fast)
    };
    let files = files.iter().zip(packs).enumerate().map(|(i, (file, &entry))| {
        let head = if let Some(fast) = &fast {
            if index.pack(i as u64).map_err(wire)? != entry { return Err("slab pack order".to_string()); }
            Some(fast.pack_heads.get(i).map_err(wire)?)
        } else { None };
        Ok((file.as_ref().as_ref(), entry, head))
    }).collect::<Result<Vec<_>, String>>()?;
    let streams = Streams::open(&files, workers)?;

    // What each row of the app names: the slots of a projected page, or bindings.
    let known = |arena: &SymArena, r: SymRef| names_only(immutable, arena, r);
    let named = |out: &mut Names, own: &mut SymArena, id: &Identity<'_>, ordinal, entry| {
        let r = own.intern_identity(id).map_err(|e| format!("slab symbol: {e:?}"))?;
        out.functions.push((own.sym(r), ordinal, known(own, r), runs(own, r, entry)));
        Ok::<_, String>(())
    };
    let others = |p: &ProjectedPage<'_>, bindings: u64| {
        let others = p.others(cancel).map_err(|e| text(&e))?;
        let first = bindings.checked_sub(others.len() as u64).ok_or("slab bindings")?;
        let (mut out, mut own) = (Names::default(), SymArena::default());
        for (id, ordinal) in others.iter().zip(first..) {
            if !out.other(id)? { named(&mut out, &mut own, id, ordinal, Runs::Nothing)?; }
        }
        Ok::<_, String>(out)
    };

    let recipe = index.recipe(&app).map_err(wire)?;
    if recipe.seal != *seal { return Err("slab app seal".into()); }
    let data = (0..index.count(Section::Data)).map(|i| index.data(i)).collect::<Result<Vec<_>, _>>().map_err(wire)?;
    let roots = Roots { bindings: app.binding_count, entry: recipe.entry, ctors: recipe.ctors.iter().collect(), data: Objects::Packed(data) };
    let (arena, ready, others) = match &projection {
        None => (SymArena::default(), Vec::new(), None),
        Some(p) => {
            if app.first_binding != 0 || app.binding_count != index.count(Section::Symbols) { return Err("slab bindings".into()); }
            crate::pool::scope(|scope| {
                let ready = scope.spawn(|| parallel(p.slots(), workers.div_ceil(2), |i| p.code(i).map_err(wire)?.map(|e| code(&streams, &e)).transpose())
                    .into_iter().collect::<Result<Vec<_>, String>>());
                let others = scope.spawn(|| others(p, app.binding_count));
                let arena = p.arena(workers).map_err(|e| text(&e))?;
                Ok::<_, String>((arena, done(ready.join())?, Some(done(others.join())?)))
            })?
        }
    };
    let count = projection.as_ref().map_or(roots.bindings, |p| p.slots() as u64);
    let step = count.div_ceil(workers.max(1) as u64 * 8).max(1);
    let slots = |part: usize| {
        let mut out = Names::default();
        let mut own = SymArena::default();
        for ordinal in part as u64 * step..count.min((part as u64 + 1) * step) {
            if let Some(p) = &projection {
                let f = p.function(&arena, ordinal as usize).map_err(wire)?;
                out.functions.push((arena.sym(f.symbol), ordinal, known(&arena, f.symbol), runs(&arena, f.symbol, Runs::Entry(f.entry))));
                continue;
            }
            let b = index.binding(&app, ordinal).map_err(wire)?;
            let identity = index.identity(&b).map_err(wire)?;
            if out.other(&identity)? { continue; }
            let entry = match b.selected {
                Some(s) => Runs::Entry(index.lookup_function(b.fn_code_key, s.cert_digest).map_err(wire)?),
                None => Runs::Nothing,
            };
            named(&mut out, &mut own, &identity, ordinal, entry)?;
        }
        Ok::<_, String>(out)
    };
    let mut parts = parallel(count.div_ceil(step) as usize, workers, slots);
    parts.extend(others.into_iter().map(Ok));
    let selected = Selected { tuple, file: image, launch };
    let rows = Named::new(roots.bindings, parts, ready, &streams, workers)?;
    link(reader, Rows { roots, immutable, rows, spent: arena }, &streams, seal, tls, dir, workers, cancel, || Ok(selected))
}

/// The image that the launch record of the slabs names.
#[derive(Clone, Copy)]
struct Selected { tuple: GenTuple, file: FileId16, launch: Option<LaunchPage> }

/// The rows of an app with what they run, and what is left of whatever named them.
struct Rows<'s, 'i, T> { roots: Roots<'s>, immutable: &'i HashSet<Id>, rows: Named<'s>, spent: T }

/// Links the slabs of `rows` and puts them in `dir` for the image that `image` gives, which can wait
/// for it: nothing is written before. None if the app has a newer one.
#[allow(clippy::too_many_arguments)]
fn link<'s, R: PoolReader + Sync, T: Send>(reader: &R, rows: Rows<'s, '_, T>, streams: &'s Streams<'_, '_>, seal: &AppSeal, tls: HostTls, dir: &Path,
    workers: usize, cancel: &(dyn Cancel + Sync), image: impl Fn() -> Result<Selected, String>) -> Result<Option<Report>, String> {
    let text = |e: &dyn std::fmt::Display| e.to_string();
    let Rows { roots, immutable, rows, spent: named } = rows;
    let current = |image: &Selected| {
        // (`store` holds the slabs' lock here, which settling the pool takes too)
        let Some(now) = reader.pin_unrepaired().map_err(|e| text(&e))? else { return Ok(false) };
        // The pinned root is immutable. Only a new generation needs another lookup.
        if now.selector().current == image.tuple { return Ok(true); }
        Ok(newest_image(reader, &now, now.selector().current, seal, cancel).map_err(|e| text(&e))? == Some(image.file))
    };
    // Whoever cancels waits for one step.
    let go_on = || if cancel.cancelled() { Err("cancelled".to_string()) } else { Ok(()) };
    go_on()?;
    crate::pool::scope(|scope| {
        // (what is many small allocations goes on a thread of its own, once nothing needs it)
        scope.spawn(move || drop(named));
        let (input, names, spent) = input(roots, immutable, rows, streams, tls, workers)?;
        scope.spawn(move || drop(spent));
        go_on()?;
        let plan = Plan::new(input, contract(seal, tls, None)?, workers)?;
        go_on()?;
        enum Build { Reused(Report), Fresh(Slabs<Payload>) }
        let base_key = plan.key(SlabKind::Base)?;
        let slabs = crate::pool::scope(|scope| {
            // Base lookup needs no App key. On a miss keep hashing App's
            // members while the workers decode and place Base.
            let key = scope.spawn(|| plan.key(SlabKind::App));
            let reuse = match stored(dir, SlabKind::Base, &base_key, |view, side| Linked::cached(&plan, view, side)) {
                Some((base, (linked, gaps))) => {
                    let app_key = done(key.join())?;
                    if let Some((app, ())) = stored(dir, SlabKind::App, &app_key, |_, side| {
                        (side.base == base_key && side.app == seal.key.app_id_digest).then_some(())
                    }) {
                        if image()?.launch.is_none_or(|l| stored_launch(dir, &seal.key.app_id_digest) == Some((l.seal, l.identity, [base_key, app_key]))) {
                            return Ok(Build::Reused(Report { reused: true, slabs: vec![base.summary, app.summary] }));
                        }
                    }
                    Reuse::Base(base, linked, gaps)
                }
                None => Reuse::Neither,
            };
            plan.build_for_store(workers, reuse).map(Build::Fresh)
        })?;
        let slabs = match slabs {
            Build::Fresh(slabs) => slabs,
            Build::Reused(report) => { go_on()?; return Ok(Some(report)); }
        };
        let image = image()?;
        go_on()?;
        let record = |slabs: &Slabs<Payload>| {
            let record = image.launch.as_ref().map(|l| l.record(&plan, &names, slabs, [Id::ZERO; 2])).transpose();
            scope.spawn(move || drop((plan, names)));
            record
        };
        store_with(slabs, record, seal.key.app_id_digest, dir, workers, || current(&image))
    })
}

/// What a row of the app runs: another's body if its name is an alias, else `entry`.
fn runs(arena: &SymArena, r: SymRef, entry: Runs) -> Runs {
    match arena.node(r) {
        Node::Alias { target, .. } => Runs::Alias(arena.sym(*target)),
        _ => entry,
    }
}

/// A file of `len` bytes: its mapping, or what was read of it where the store maps none.
fn file_bytes<R: PoolReader>(reader: &R, lease: &R::Lease, file: PoolFile, len: u64, cancel: &dyn Cancel) -> Result<std::sync::Arc<dyn MappedBytes>, PoolOpError> {
    struct Whole(Vec<u8>);
    impl AsRef<[u8]> for Whole { fn as_ref(&self) -> &[u8] { &self.0 } }
    impl MappedBytes for Whole {}

    pool_io::check_cancel(cancel)?;
    if let Some(map) = reader.map_file(lease, file)? { return Ok(map); }
    if reader.file_len(lease, file)? != len { return Err(PoolError::Io.into()); }
    Ok(std::sync::Arc::new(Whole(pool_pack::read_whole(len, cancel, &mut |at, out| reader.read_at(lease, file, at, out))?)))
}

fn code<'s>(streams: &'s Streams<'_, '_>, e: &FunctionEntry) -> Result<FnRecord<'s>, String> {
    let wire = |e: relax_pool_wire::WireError| e.to_string();
    match streams.get(&e.locator.pack_id).ok_or("slab pack")?.function(e).map_err(wire)? {
        PackRecord::Stamped(r) => Ok(r.body),
        PackRecord::Plain(Record::Fn(r)) => Ok(r),
        PackRecord::Plain(Record::Data(_)) => Err("slab function record".to_string()),
    }
}

/// What a joined thread gave. Its panic is this one's.
fn done<T>(joined: std::thread::Result<T>) -> T { joined.unwrap_or_else(|e| std::panic::resume_unwind(e)) }

fn by_id<T>(parts: Vec<Vec<(Id, T)>>) -> HashMap<Id, T> {
    let mut out = HashMap::with_capacity_and_hasher(parts.iter().map(Vec::len).sum(), Default::default());
    out.extend(parts.into_iter().flatten());
    out
}

/// The rows of an app by name, with the records of its functions: all of the slabs' input that needs
/// neither its objects nor its roots.
struct Named<'s> {
    symbols: Vec<(Id, PoolSymDesc)>,
    digests: HashMap<Id, Id>,
    defs: HashMap<Id, Option<Id>>,
    paths: HashMap<Id, String>,
    /// The functions' symbols, which ascend, each after its first eight bytes: these tell nearly
    /// any two apart.
    order: Vec<(u64, Id)>,
    functions: Vec<Function>,
    /// The function at each binding, or `u32::MAX`.
    slots: Vec<u32>,
    /// The record each body of `functions` runs, with its function.
    records: Vec<(FnRecord<'s>, u32)>,
}

impl<'s> Named<'s> {
    /// `ready` has the records at hand, by binding.
    fn new(count: u64, parts: Vec<Result<Names, String>>, ready: Vec<Option<FnRecord<'s>>>, streams: &'s Streams<'_, '_>, workers: usize) -> Result<Self, String> {
        let (mut symbols, mut digests, mut defs, mut paths, mut rows) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for part in parts {
            let part = part?;
            symbols.push(part.symbols);
            digests.push(part.digests);
            defs.push(part.defs);
            paths.push(part.paths);
            rows.push(part.functions);
        }
        let (symbols, digests, defs, rows) = crate::pool::scope(|scope| {
            let symbols = scope.spawn(|| {
                let mut all = Vec::with_capacity(symbols.iter().map(Vec::len).sum());
                for part in symbols { all.extend(part); }
                all.sort_unstable_by_key(|s| s.0);
                all
            });
            let digests = scope.spawn(|| by_id(digests));
            let defs = scope.spawn(|| by_id(defs));
            let mut sorted: Vec<_> = rows.iter().flatten().map(|r| (u64::from_be_bytes(*r.0.0.first_chunk().unwrap()), r)).collect();
            pool_pack::sort_rows(&mut sorted, workers, |a, b| a.0.cmp(&b.0).then_with(|| a.1.0.cmp(&b.1.0)));
            (done(symbols.join()), done(digests.join()), done(defs.join()), sorted)
        });
        let order: Vec<(u64, Id)> = rows.iter().map(|(prefix, r)| (*prefix, r.0)).collect();
        let mut slots = vec![u32::MAX; usize::try_from(count).map_err(|e| e.to_string())?];
        for ((_, r), i) in rows.iter().zip(0..) { slots[r.1 as usize] = i; }
        let mut entries = Vec::with_capacity(rows.len());
        let mut functions = Vec::with_capacity(rows.len());
        for ((_, (sym, ordinal, immutable, runs)), f) in rows.iter().zip(0..) {
            let code = match runs {
                Runs::Alias(to) => position(&order, to).map_or(Code::Missing, Code::Same),
                Runs::Entry(e) => { entries.push((e, f, *ordinal as usize)); Code::Body(entries.len() as u32 - 1) }
                Runs::Nothing => Code::Missing,
            };
            functions.push(Function { sym: *sym, immutable: *immutable, code });
        }
        let records = parallel(entries.len(), workers, |i| {
            let (e, f, ordinal) = entries[i];
            Ok::<_, String>((match ready.get(ordinal).copied().flatten() { Some(record) => record, None => code(streams, e)? }, f))
        }).into_iter().collect::<Result<Vec<_>, _>>()?;
        Ok(Self { symbols, digests, defs, paths: by_id(paths), order, functions, slots, records })
    }
}

/// The place of the function `sym` among those of [`Named::order`].
fn position(order: &[(u64, Id)], sym: &Id) -> Option<u32> {
    let prefix = u64::from_be_bytes(*sym.0.first_chunk().unwrap());
    order.binary_search_by(|(p, s)| p.cmp(&prefix).then_with(|| s.cmp(sym))).ok().map(|i| i as u32)
}

/// The slabs' input from the rows of the app and the records of its packs, and what is left of the
/// names.
fn input<'s>(roots: Roots<'s>, immutable: &HashSet<Id>, rows: Named<'s>, streams: &'s Streams<'_, '_>, tls: HostTls, workers: usize)
    -> Result<(Input<'s>, Bindings, impl Send + 's), String> {
    let wire = |e: relax_pool_wire::WireError| e.to_string();
    let Roots { entry, ctors, data, .. } = roots;
    let Named { symbols, digests, defs, paths, order, functions, slots, records: bodies } = rows;
    // (an image numbers its slots in the order of the bindings that are functions)
    let mut places = vec![0; functions.len()];
    for (&f, n) in slots.iter().filter(|&&f| f != u32::MAX).zip(0..) { places[f as usize] = n; }

    // What each symbol of the records is.
    let by_row = matches!(data, Objects::Placed(_));
    let (packed, placed) = match data {
        Objects::Packed(mut d) => {
            if !d.is_sorted_by_key(|d| d.data_id) { pool_pack::sort_rows(&mut d, workers, |a, b| a.data_id.cmp(&b.data_id)); }
            (d, Vec::new())
        }
        Objects::Placed(rows) => (Vec::new(), rows),
    };
    let ids: Vec<Id> = packed.iter().map(|d| d.data_id).chain(placed.iter().map(|d| d.0.data_id)).collect();
    let object = |id: &Id| ids.binary_search(id).ok().map(|i| i as u32);
    let mut bindings = pool_data::TlsBindings::default();
    let mut imports: std::collections::BTreeSet<(IatKind, String)> = ["resume", "tls_slow"].map(|n| (IatKind::Runtime, n.to_string())).into();
    let mut names = Bindings { imports: HashMap::default(), slots: places, tls: Vec::new(), sites: Vec::new(), paths, by_row };
    for (key, desc) in &symbols {
        match desc {
            PoolSymDesc::ThreadLocal(t) => bindings.insert(*key, t).map_err(wire)?,
            PoolSymDesc::Site { file, pos, line, col, msg } => names.sites.push((*file, [*pos, *line, *col], msg.clone())),
            d => if let Some(i) = import(d) {
                names.imports.insert(i.clone(), *key);
                imports.insert(i);
            },
        }
    }
    let imports: Vec<_> = imports.into_iter().collect();
    let sites: Vec<Id> = symbols.iter().filter(|s| matches!(s.1, PoolSymDesc::Site { .. })).map(|s| s.0).collect();
    let (mut variables, mut numbers, mut templates) = (Vec::new(), HashMap::default(), HashMap::default());
    let fixed_def = |id: &Id| defs.get(id).copied().flatten().is_some_and(|k| immutable.contains(&k));
    for key in bindings.ordered() {
        let Ok(PoolSymDesc::ThreadLocal(t)) = symbols.binary_search_by_key(&key, |s| s.0).map(|i| &symbols[i].1) else { continue };
        let (Some(template), fixed) = (object(&t.initializer), t.form == TlsForm::FixedTp) else { return Err("slab thread-local".into()) };
        if t.key != tls.shape || fixed && tls.fixed.is_none() { return Err("slab thread-local form".into()); }
        numbers.insert(key, variables.len() as u32);
        names.tls.push(t.def);
        templates.insert(template, fixed_def(&t.def));
        // (the byte after a lazily initialized one says whether it is)
        let size = t.size.checked_add(u32::from(t.first_use.is_some())).ok_or("slab thread-local size")?;
        variables.push(Tls { template, fixed, size, align: t.align });
    }
    let resolved = parallel(symbols.len(), workers, |i| {
        let (key, desc) = &symbols[i];
        match desc {
            PoolSymDesc::Thunk(f) => position(&order, f).map(Target::Function),
            PoolSymDesc::Data(o) | PoolSymDesc::Static(o) | PoolSymDesc::Rw(o) => object(o).map(Target::Object),
            PoolSymDesc::ThreadLocal(_) => numbers.get(key).map(|&n| Target::Tls(n)),
            PoolSymDesc::Site { .. } => sites.binary_search(key).ok().map(|i| Target::Site(i as u32)),
            PoolSymDesc::Note(_) => Some(Target::Note),
            PoolSymDesc::Rt { entry, .. } if entry == "tls_base" => Some(Target::TlsBase),
            d => import(d).and_then(|d| imports.binary_search(&d).ok()).map(|i| Target::Import(i as u32)),
        }.unwrap_or(Target::RunLocal)
    });
    // Both runs ascend by digest. Split on the first byte so each worker
    // fills whole maps independently, with symbols still winning ties.
    let bucket = |id: &Id| id.0[0] as usize;
    let targets = parallel(256, workers, |b| {
        let f = order.partition_point(|(_, r)| bucket(r) < b)..order.partition_point(|(_, r)| bucket(r) <= b);
        let s = symbols.partition_point(|r| bucket(&r.0) < b)..symbols.partition_point(|r| bucket(&r.0) <= b);
        let mut map = HashMap::with_capacity_and_hasher(f.len() + s.len(), Default::default());
        map.extend(f.map(|i| (order[i].1, Target::Function(i as u32))));
        map.extend(s.map(|i| (symbols[i].0, resolved[i])));
        map
    });
    let target = |key: &Id| targets[bucket(key)].get(key).copied().unwrap_or(Target::RunLocal);

    let bodies = parallel(bodies.len(), workers, |i| {
        let (record, f) = bodies[i];
        let targets = record.syms.iter().map(|s| if s == SELF_SYM { Target::Function(f) } else { target(&s) }).collect();
        // build_for_store decodes only the layers that need linking.
        Body { record, targets, unwind: None }
    });

    let records = parallel(ids.len(), workers, |i| {
        let record = match packed.get(i) {
            Some(d) => streams.get(&d.locator.pack_id).ok_or("slab pack")?.data(d).map_err(wire)?,
            None => placed[i].0,
        };
        let targets = record.syms.iter().map(|s| if s == SELF_SYM { Target::Object(i as u32) } else { target(&s) }).collect::<Vec<_>>();
        Ok::<_, String>((record, targets))
    }).into_iter().collect::<Result<Vec<_>, _>>()?;
    let mut private: Vec<bool> = records.iter().map(|(r, _)| !matches!(r.kind, DataKind::Rodata | DataKind::Vtable)).collect();
    for (_, d) in &symbols { if let PoolSymDesc::Rw(o) = d { if let Some(o) = object(o) { private[o as usize] = true; } } }
    let mut objects = Vec::with_capacity(records.len());
    for ((record, targets), i) in records.into_iter().zip(0..) {
        let id = record.data_id;
        // A static is named by its definition. Whatever else has storage goes where it is used.
        let named = matches!(record.kind, DataKind::Data | DataKind::Bss) && defs.contains_key(&id);
        let immutable = match templates.get(&i) { Some(&t) => t, None => !named || fixed_def(&id) };
        objects.push(Object { digest: *digests.get(&id).ok_or("slab data digest")?, record, immutable, private: false, kept: named || templates.contains_key(&i), targets });
    }
    // A constant that names a domain's storage is the domain's own. (An image says which are.)
    if by_row { private = placed.iter().map(|p| p.1).collect(); }
    else { spread(&mut private, |i| objects[i].targets.iter().filter_map(|t| if let Target::Object(to) = t { Some(*to as usize) } else { None })); }
    for (o, p) in objects.iter_mut().zip(private) { o.private = p; }
    if by_row { keep_unnamed(&bodies, &mut objects); }

    let slot = |ordinal: u64| slots.get(ordinal as usize).copied().filter(|&i| i != u32::MAX).ok_or("slab root");
    let entry = Some(slot(entry)?);
    let ctors = ctors.into_iter().map(slot).collect::<Result<Vec<_>, _>>()?;
    let input = Input { functions, bodies, objects, tls: variables, sites, imports, entry, ctors };
    Ok((input, names, (symbols, targets, order)))
}

/// A launch by data rows places every object where the slabs have it. One that no body names goes to App.
fn keep_unnamed(bodies: &[Body<'_>], objects: &mut [Object<'_>]) {
    let mut used = vec![false; objects.len()];
    for t in bodies.iter().flat_map(|b| &b.targets).chain(objects.iter().flat_map(|o| &o.targets)) { if let Target::Object(o) = t { used[*o as usize] = true; } }
    for (o, used) in objects.iter_mut().zip(used) { if !used && !o.kept { (o.kept, o.immutable) = (true, false); } }
}

/// What an [`Input`] from an archive borrows.
struct ArchiveParts {
    /// By slot.
    syms: Vec<Id>,
    bodies: Vec<Option<startup::Body>>,
    /// By data row.
    objects: Vec<pool_app::Object>,
}

impl ArchiveParts {
    fn read(app: &ArchiveApp, workers: usize) -> Result<(Self, Vec<Code>), String> {
        let rows = parallel_with(app.count() as usize, workers, |slot, cur: &mut Option<pool_app::Reader>| {
            let cur = cur.get_or_insert_with(|| app.reader());
            let slot = slot as u32;
            let row = app.row(slot)?;
            Ok::<_, WireError>((app.sym(slot)?, app.body(slot, cur)?, if row.alias_target == u32::MAX { Code::Missing } else { Code::Same(row.alias_target) }))
        }).into_iter().collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        let (mut syms, mut bodies, mut aliases) = (Vec::with_capacity(rows.len()), Vec::with_capacity(rows.len()), Vec::with_capacity(rows.len()));
        for (sym, body, alias) in rows {
            syms.push(sym);
            bodies.push(body);
            aliases.push(alias);
        }
        Ok((Self { syms, bodies, objects: app.objects(workers).map_err(|e| e.to_string())? }, aliases))
    }

    /// The slabs' input. The launch knows a function by its slot in the app and an object by its data
    /// row, so [`Bindings::slots`] has those slots and the objects keep their order.
    fn input<'s>(&'s self, app: &ArchiveApp, plan: &pool_app::Plan, aliases: &[Code], immutable: &HashSet<Id>, tls: HostTls, workers: usize)
        -> Result<(Input<'s>, Bindings), String> {
        let wire = |e: WireError| e.to_string();
        // The functions ascend by symbol. `at[slot]` is a slot's place among them.
        let mut slots: Vec<u32> = (0..self.syms.len() as u32).collect();
        slots.sort_unstable_by_key(|&s| self.syms[s as usize]);
        let mut at = vec![0u32; slots.len()];
        for (&slot, i) in slots.iter().zip(0..) { at[slot as usize] = i; }
        // (only this needs the identities)
        let arena = if immutable.is_empty() { None } else { Some(app.arena().map_err(wire)?) };
        let fixed = |sym: &Id| arena.as_ref().is_some_and(|arena| arena.lookup(sym).is_some_and(|r| names_only(immutable, arena, r)));

        let mut defs: HashMap<Id, Option<Id>> = HashMap::default();
        let mut declared = Vec::new();
        for (tag, id, bytes) in &plan.declarations {
            match *tag {
                dictionary::SYMBOL => declared.push((*id, PoolSymDesc::decode(bytes).map_err(wire)?)),
                dictionary::DEF => { defs.insert(*id, DefPathId::namespace(bytes)); }
                _ => return Err("slab declaration".into()),
            }
        }
        let fixed_def = |id: &Id| defs.get(id).copied().flatten().is_some_and(|k| immutable.contains(&k));
        let imported = plan.imports.iter().map(|(id, bytes)| Ok((*id, PoolSymDesc::decode(bytes)?))).collect::<Result<Vec<_>, WireError>>().map_err(wire)?;

        let mut paths = HashMap::default();
        for (id, path) in &plan.files { paths.insert(*id, String::from_utf8(path.clone()).map_err(|_| "slab source path")?); }
        let mut names = Bindings { imports: HashMap::default(), slots: slots.clone(), tls: Vec::new(), sites: Vec::new(), paths, by_row: true };
        let mut imports: std::collections::BTreeSet<(IatKind, String)> = ["resume", "tls_slow"].map(|n| (IatKind::Runtime, n.to_string())).into();
        for (key, desc) in declared.iter().chain(&imported) {
            if let Some(i) = import(desc) {
                names.imports.insert(i.clone(), *key);
                imports.insert(i);
            }
        }
        let imports: Vec<_> = imports.into_iter().collect();
        let place = |desc: &PoolSymDesc| match desc {
            PoolSymDesc::Rt { entry, .. } if entry == "tls_base" => Target::TlsBase,
            d => import(d).and_then(|d| imports.binary_search(&d).ok()).map_or(Target::RunLocal, |i| Target::Import(i as u32)),
        };
        let from_imports: Vec<_> = imported.iter().map(|(_, d)| place(d)).collect();

        // The thread-locals, in the order their descriptors give them.
        let rows = app.data_rows();
        let object = |id: &Id| rows.binary_search_by_key(id, |d| d.data_id).ok().map(|i| i as u32);
        let mut order = pool_data::TlsBindings::default();
        for (key, desc) in &declared { if let PoolSymDesc::ThreadLocal(t) = desc { order.insert(*key, t).map_err(wire)?; } }
        let (mut variables, mut numbers, mut templates) = (Vec::new(), HashMap::default(), HashMap::default());
        let thread_locals: HashMap<Id, &pool_data::Tls> = declared.iter().filter_map(|(k, d)| if let PoolSymDesc::ThreadLocal(t) = d { Some((*k, t)) } else { None }).collect();
        for key in order.ordered() {
            let t = thread_locals[&key];
            let template = object(&t.initializer).ok_or("slab thread-local")?;
            // (an offset into the receiver's fixed reserve is no number a build knows)
            if t.key != tls.shape || t.form == TlsForm::FixedTp && tls.fixed.is_none() { return Err("slab thread-local form".into()); }
            numbers.insert(key, variables.len() as u32);
            names.tls.push(t.def);
            templates.insert(template, fixed_def(&t.def));
            let size = t.size.checked_add(u32::from(t.first_use.is_some())).ok_or("slab thread-local size")?;
            variables.push(Tls { template, fixed: t.form == TlsForm::FixedTp, size, align: t.align });
        }
        let from_declared: Vec<_> = declared.iter().map(|(key, d)| numbers.get(key).map_or_else(|| place(d), |&n| Target::Tls(n))).collect();

        // The call sites, by the identity of each.
        type SiteRow = (Id, (Id, [u32; 3], String));
        let found = parallel(self.bodies.len(), workers, |slot| self.bodies[slot].iter().flat_map(|b| &b.targets).filter_map(|t| {
            let startup::Target::Site { file, pos, line, col, msg, .. } = t else { return None };
            let file = plan.files.get(*file as usize)?.0;
            let id = crate::cache::pool_capture::sym_desc_id(&PoolSymDesc::Site { file, pos: *pos, line: *line, col: *col, msg: msg.clone() }).ok()?;
            Some((id, (file, [*pos, *line, *col], msg.clone())))
        }).collect::<Vec<SiteRow>>());
        let site_ids: Vec<Vec<Id>> = found.iter().map(|s| s.iter().map(|s| s.0).collect()).collect();
        let mut sites: Vec<SiteRow> = found.into_iter().flatten().collect();
        sites.sort_unstable();
        sites.dedup_by(|a, b| a.0 == b.0);
        let (sites, places): (Vec<Id>, Vec<_>) = sites.into_iter().unzip();
        names.sites = places;

        let target = |t: &startup::Target, own: Target, next: &mut std::slice::Iter<'_, Id>| -> Option<Target> {
            use startup::Target as T;
            Some(match *t {
                T::SelfOff => own,
                T::Slot(s) | T::Callable(s) => Target::Function(*at.get(s as usize)?),
                T::DataRo(o) | T::DataRw(o) => Target::Object(o),
                T::Import(i) => *from_imports.get(i as usize)?,
                T::Runtime(i) => *from_declared.get(usize::from(i))?,
                T::Tls(i) => *from_declared.get(i as usize)?,
                T::Site { .. } => Target::Site(sites.binary_search(next.next()?).ok()? as u32),
                T::Note(_) => Target::Note,
                T::TierRec(..) | T::StaticAddr(_) | T::Made(_) => Target::RunLocal,
            })
        };
        let bodies = parallel(slots.len(), workers, |f| {
            let slot = slots[f] as usize;
            let Some(b) = &self.bodies[slot] else { return Ok(None) };
            let (code, unwind) = b.code.split_at_checked(b.row.code_len as usize).ok_or("slab body length")?;
            let mut next = site_ids[slot].iter();
            let targets = b.targets.iter().map(|t| target(t, Target::Function(f as u32), &mut next)).collect::<Option<Vec<_>>>().ok_or("slab body operand")?;
            // (the trailer holds the part's rows as [`frames`] reads them)
            let record = FnRecord { object_id: b.row.object_id, fn_code_key: b.row.family, cert_digest: b.row.cert_digest, verdict: b.row.verdict().map_err(wire)?,
                target_arch: app.arch(), abi_flags: b.abi, code_align: u16::try_from(b.row.code_align).map_err(|_| "slab body alignment")?, frame_size: b.frame, entry_off: 0,
                text_len: b.text_len.into(), code, syms: Table::new(&[]), relocs: Table::new(&b.relocs), unwind, part: None, diag: DiagTail::EMPTY };
            Ok::<_, String>(Some(Body { record, targets, unwind: None }))
        }).into_iter().collect::<Result<Vec<_>, _>>()?;
        let known = parallel(slots.len(), workers, |f| fixed(&self.syms[slots[f] as usize]));
        let mut functions = Vec::with_capacity(slots.len());
        let mut kept = Vec::with_capacity(bodies.len());
        for ((&slot, body), immutable) in slots.iter().zip(bodies).zip(known) {
            let code = match (body, aliases[slot as usize]) {
                (Some(body), _) => { kept.push(body); Code::Body(kept.len() as u32 - 1) }
                (None, Code::Same(to)) => Code::Same(*at.get(to as usize).ok_or("slab alias")?),
                _ => Code::Missing,
            };
            functions.push(Function { sym: self.syms[slot as usize], immutable, code });
        }

        let mut objects = Vec::with_capacity(self.objects.len());
        for ((o, row), i) in self.objects.iter().zip(rows).zip(0..) {
            let targets = o.targets.iter().map(|t| target(t, Target::Object(i), &mut [].iter())).collect::<Option<Vec<_>>>().ok_or("slab object operand")?;
            let named = matches!(o.kind, DataKind::Data | DataKind::Bss) && defs.contains_key(&row.data_id);
            let immutable = match templates.get(&i) { Some(&t) => t, None => !named || fixed_def(&row.data_id) };
            let record = DataRecord { data_id: row.data_id, kind: o.kind, align: row.align, size: row.size, init: &o.init, syms: Table::new(&[]),
                relocs: Table::new(&o.relocs), diag: DiagTail::EMPTY };
            objects.push(Object { digest: app.object_digest(i).map_err(wire)?, record, immutable, private: row.slab == FastDataReloc::RW,
                kept: named || templates.contains_key(&i), targets });
        }
        keep_unnamed(&kept, &mut objects);

        let launch = ImageLaunch::decode(&plan.launch).map_err(wire)?;
        let root = |n: Result<u32, WireError>| at.get(n.map_err(wire)? as usize).copied().ok_or_else(|| "slab root".to_string());
        let entry = Some(root(launch.roots.get(0))?);
        let ctors = launch.ctors.iter().map(root).collect::<Result<Vec<_>, _>>()?;
        Ok((Input { functions, bodies: kept, objects, tls: variables, sites, imports, entry, ctors }, names))
    }
}

/// Builds the slabs of the app `seal` names in a release archive for receivers of `target`, unless
/// `dir` has them. They have the archive's slots and objects, and only its launches take them.
/// `immutable`: the crates whose functions go to Base (none: App has all). `facts`: the receiver's
/// proof of its inputs. None: the archive holds no such app.
#[allow(clippy::too_many_arguments)]
pub fn materialize_from_archive(archive: &std::sync::Arc<ReleaseArchive>, seal: &AppSeal, facts: &TargetFacts, immutable: &HashSet<Id>, target: MakepadOsTarget,
    dir: &Path, workers: usize, cancel: &(dyn Cancel + Sync)) -> Result<Option<Report>, String> {
    archive_slabs(archive, seal, facts, immutable, (slab_tls_for(target), Some(target)), dir, workers, cancel)
}

/// As [`materialize_from_archive`], for receivers that have their block at `tls`. No target: this process.
#[allow(clippy::too_many_arguments)]
pub(crate) fn archive_slabs(archive: &std::sync::Arc<ReleaseArchive>, seal: &AppSeal, facts: &TargetFacts, immutable: &HashSet<Id>,
    (tls, target): (HostTls, Option<MakepadOsTarget>), dir: &Path, workers: usize, cancel: &(dyn Cancel + Sync)) -> Result<Option<Report>, String> {
    let go_on = || if cancel.cancelled() { Err("cancelled".to_string()) } else { Ok(()) };
    let Some((app, boot)) = ArchiveApp::open(archive, seal, facts.environment, workers).map_err(|e| e.to_string())? else { return Ok(None) };
    let contract = contract(seal, tls, target)?;
    if (app.arch() == relax_pool_wire::record::TargetArch::X86_64) != (contract.arch == TargetArch::X64) { return Err("an archive of another target".into()); }
    let (parts, aliases) = ArchiveParts::read(&app, workers)?;
    go_on()?;
    let (input, names) = parts.input(&app, &boot, &aliases, immutable, tls, workers)?;
    let page = LaunchPage { seal: crate::cache::pool_index::seal_id(seal).map_err(|e| e.to_string())?, identity: archive.root() };
    install(input, &names, seal, page, contract, dir, workers, cancel, || Ok(true))
}

/// Builds the slabs of `input` and stores them in `dir` for the launches of `page`, if that is `current` then.
#[allow(clippy::too_many_arguments)]
fn install(input: Input<'_>, names: &Bindings, seal: &AppSeal, page: LaunchPage, contract: Contract, dir: &Path, workers: usize, cancel: &(dyn Cancel + Sync),
    current: impl Fn() -> Result<bool, String>) -> Result<Option<Report>, String> {
    let go_on = || if cancel.cancelled() { Err("cancelled".to_string()) } else { Ok(()) };
    let plan = Plan::new(input, contract, workers)?;
    go_on()?;
    let slabs = plan.build_for_store(workers, Reuse::Neither)?;
    // Whoever installs these files, or launches from them, has no pool to vouch for their code.
    let digests = parallel(2, workers, |i| [&slabs.base, &slabs.app][i].bytes.digest()).into_iter().collect::<Result<Vec<_>, _>>()?;
    let record = page.record(&plan, names, &slabs, [digests[0], digests[1]])?;
    go_on()?;
    store(slabs, Some(record), seal.key.app_id_digest, dir, workers, current)
}

/// Builds the slabs of the app `seal` names in the generation `tuple` of a pool, for receivers of
/// `target` that launch its mapped image by installed files (`SlabOffer::of_dir`), as
/// [`materialize_from_archive`] does for an archive's. None: the generation has no image of the app,
/// or the app has a newer one.
#[allow(clippy::too_many_arguments)]
pub fn materialize_from_pool_image<R: PoolReader>(reader: &R, lease: &R::Lease, tuple: GenTuple, seal: &AppSeal, immutable: &HashSet<Id>, target: MakepadOsTarget,
    dir: &Path, workers: usize, cancel: &(dyn Cancel + Sync)) -> Result<Option<Report>, String> {
    pool_image_slabs(reader, lease, tuple, seal, immutable, (slab_tls_for(target), Some(target)), dir, workers, cancel)
}

/// As [`materialize_from_pool_image`], for receivers that have their block at `tls`. No target: this process.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pool_image_slabs<R: PoolReader>(reader: &R, lease: &R::Lease, tuple: GenTuple, seal: &AppSeal, immutable: &HashSet<Id>,
    (tls, target): (HostTls, Option<MakepadOsTarget>), dir: &Path, workers: usize, cancel: &(dyn Cancel + Sync)) -> Result<Option<Report>, String> {
    let (text, wire) = (|e: PoolOpError| e.to_string(), |e: WireError| e.to_string());
    let Some(page) = IndexBytes::default().locate(reader, lease, tuple, seal, cancel).map_err(text)?.and_then(|at| at.page) else { return Ok(None) };
    let contract = contract(seal, tls, target)?;
    let index = file_bytes(reader, lease, PoolFile { kind: PoolFileKind::Index, id: page.file }, page.file_len, cancel).map_err(text)?;
    let image = MappedImage::open(&index, &page).map_err(wire)?;
    let packs = image.packs.iter().map(|p| file_bytes(reader, lease, PoolFile { kind: PoolFileKind::Pack, id: p.entry.pack_id }, p.entry.file_len, cancel))
        .collect::<Result<Vec<_>, _>>().map_err(text)?;
    let files: Vec<_> = packs.iter().zip(&image.packs).map(|(bytes, p)| (bytes.as_ref().as_ref(), p.entry, Some(p.head_sha256))).collect();
    let streams = Streams::open(&files, workers)?;
    pool_io::check_cancel(cancel).map_err(|e| e.to_string())?;
    let objects = ImageObjects::read(&image).map_err(wire)?;
    let pointers = Pointers::read(&image, &objects).map_err(wire)?;
    let (roots, names, ready) = image_rows(&image, &objects, &pointers, &streams, immutable, contract.arch, workers)?;
    let rows = Named::new(roots.bindings, vec![Ok(names)], ready, &streams, workers)?;
    let (input, names, spent) = input(roots, immutable, rows, &streams, tls, workers)?;
    drop(spent);
    pool_io::check_cancel(cancel).map_err(|e| e.to_string())?;
    install(input, &names, seal, LaunchPage::of(&page), contract, dir, workers, cancel, || {
        let Some(now) = reader.pin_unrepaired().map_err(|e| e.to_string())? else { return Ok(false) };
        if now.selector().current == tuple { return Ok(true); }
        Ok(newest_image(reader, &now, now.selector().current, seal, cancel).map_err(text)? == Some(page.file))
    })
}

/// The pointers in an image's objects, with what they name by identity as a record has it.
#[derive(Default)]
struct Pointers {
    /// Of each object, ascending.
    syms: Vec<Id>,
    relocs: Vec<WireReloc>,
    /// By data row: where its symbols and its relocations end.
    ends: Vec<(usize, usize)>,
    /// The objects that pointers name. Each is the symbol of itself.
    named: HashSet<Id>,
}

impl Pointers {
    fn read(image: &MappedImage, objects: &ImageObjects) -> Result<Self, WireError> {
        let invalid = |field| WireError::Invalid { field };
        let mut out = Self { ends: Vec::with_capacity(objects.rows.len()), ..Self::default() };
        let (mut found, mut own) = (Vec::new(), Vec::new());
        for row in &objects.rows {
            found.clear();
            for p in objects.patches(row) {
                found.push(match p.target_kind {
                    FastDataReloc::RO | FastDataReloc::RW => {
                        let to = objects.at(p.target_kind, p.target_idx)?;
                        out.named.insert(to.data_id);
                        (p.dst_off - row.offset, to.data_id, RelocRole::Sym, i64::from(p.target_idx - to.offset))
                    }
                    FastDataReloc::SLOT => (p.dst_off - row.offset, image.digest(p.target_idx)?.sym, RelocRole::Thunk, 0),
                    FastDataReloc::IMPORT => (p.dst_off - row.offset, image.boot.imports.get(p.target_idx as usize).ok_or(invalid("data import"))?.0, RelocRole::Sym, 0),
                    _ => return Err(invalid("data pointer")),
                });
            }
            own.clear();
            own.extend(found.iter().map(|f| f.1));
            own.sort_unstable();
            own.dedup();
            for &(off, sym, role, addend) in &found {
                let local = own.binary_search(&sym).map_err(|_| invalid("data pointer"))? as u32;
                out.relocs.push(WireReloc { off, field: RelocField::Pool64, role, local, addend });
            }
            out.syms.extend_from_slice(&own);
            out.ends.push((out.syms.len(), out.relocs.len()));
        }
        Ok(out)
    }

    fn of(&self, row: usize) -> (&[Id], &[WireReloc]) {
        let (syms, relocs) = row.checked_sub(1).map_or((0, 0), |i| self.ends[i]);
        (&self.syms[syms..self.ends[row].0], &self.relocs[relocs..self.ends[row].1])
    }
}

/// What a pool's tables say of an app, from its mapped image: the roots with the objects, the names
/// of everything that a body or an object uses, and the bodies by slot.
#[allow(clippy::type_complexity)]
fn image_rows<'s>(image: &MappedImage, objects: &'s ImageObjects, pointers: &'s Pointers, streams: &'s Streams<'_, '_>,
    immutable: &HashSet<Id>, arch: TargetArch, workers: usize) -> Result<(Roots<'s>, Names, Vec<Option<FnRecord<'s>>>), String> {
    let wire = |e: WireError| e.to_string();
    let columns = image.columns().map_err(wire)?;
    let launch = image.launch().map_err(wire)?;
    let arch = if arch == TargetArch::X64 { relax_pool_wire::record::TargetArch::X86_64 } else { relax_pool_wire::record::TargetArch::Aarch64 };
    let count = image.total_syms() as usize;
    let rows = parallel(count, workers, |slot| image.row(slot as u32)).into_iter().collect::<Result<Vec<_>, _>>().map_err(wire)?;
    // (only this needs the identities)
    let arena = if immutable.is_empty() { None } else {
        let dict = columns.dict.range(0..columns.dict.stored_len(), &WireSha).map_err(wire)?;
        Some(SymArena::decode_with_workers(dict, workers).map_err(|e| format!("slab dictionary: {e:?}"))?)
    };
    let (mut functions, mut ready) = (Vec::with_capacity(count), Vec::with_capacity(count));
    for row in parallel(count, workers, |slot| {
        let r = &rows[slot];
        let fixed = arena.as_ref().is_some_and(|arena| arena.lookup(&r.sym).is_some_and(|s| names_only(immutable, arena, s)));
        let (runs, body) = if r.raw_len != 0 {
            let pack_id = image.packs.get(r.pack_idx as usize).ok_or("slab pack")?.entry.pack_id;
            let e = FunctionEntry { fn_code_key: r.family, cert_digest: r.cert_digest, object_id: r.object_id, verdict: r.verdict().map_err(wire)?, cert_locator: None,
                dep_summary_digest: Id::ZERO, locator: FrameLocator { pack_id, frame_id: r.frame_id.into(), raw_offset: r.raw_off.into(), raw_len: r.raw_len } };
            let body = code(streams, &e)?;
            if body.verdict != e.verdict { return Err("slab function verdict".into()); }
            if body.target_arch != arch { return Err("code of another target".into()); }
            (Runs::Entry(e), Some(body))
        } else if r.alias_target == u32::MAX { (Runs::Nothing, None) } else {
            (Runs::Alias(rows.get(r.alias_target as usize).ok_or("slab alias")?.sym), None)
        };
        Ok::<_, String>(((r.sym, slot as u64, fixed, runs), body))
    }) {
        let (function, body) = row?;
        functions.push(function);
        ready.push(body);
    }

    // The text of a definition or a source file, empty if the image does not state it.
    let stated = |key: &Id, tag: FastTag| match columns.descriptors.descriptor(key, &WireSha)? {
        None => Ok(Vec::new()),
        Some(t) if t.tag == tag => image.payload(t),
        Some(_) => Err(WireError::Invalid { field: "slab descriptor text" }),
    };
    let mut names = Names { functions, ..Names::default() };
    for (tag, id, bytes) in &image.boot.declarations {
        match *tag {
            dictionary::SYMBOL => names.symbols.push((*id, PoolSymDesc::decode(bytes).map_err(wire)?)),
            dictionary::DEF => names.defs.push((*id, DefPathId::namespace(bytes))),
            _ => return Err("slab declaration".into()),
        }
    }
    for (id, bytes) in &image.boot.imports { names.symbols.push((*id, PoolSymDesc::decode(bytes).map_err(wire)?)); }
    names.symbols.extend(pointers.named.iter().map(|&id| (id, PoolSymDesc::Data(id))));
    let mut known = HashSet::default();
    names.symbols.retain(|s| known.insert(s.0));
    let mut used = Vec::new();
    for sym in ready.iter().flatten().flat_map(|b| b.syms.iter()) { if sym != SELF_SYM && known.insert(sym) { used.push(sym); } }
    let found = parallel(used.len(), workers, |i| {
        let key = &used[i];
        let missing = WireError::Invalid { field: "slab descriptor" };
        let Some(t) = columns.descriptors.descriptor(key, &WireSha)? else {
            // (a body names a prepared function by its symbol alone)
            return if image.slot(key)?.is_some() { Ok(None) } else { Err(missing) };
        };
        Ok(match t.tag {
            FastTag::Slot => Some((*key, PoolSymDesc::Thunk(rows.get(t.a as usize).ok_or(missing)?.sym))),
            FastTag::TierRec => None,
            _ => {
                let desc = PoolSymDesc::decode(&image.payload(t)?)?;
                if crate::cache::pool_capture::sym_desc_id(&desc)? != *key { return Err(missing); }
                Some((*key, desc))
            }
        })
    });
    for desc in found { names.symbols.extend(desc.map_err(wire)?); }

    let (mut files, mut templates) = (BTreeSet::new(), HashSet::default());
    for (_, desc) in &names.symbols {
        match desc {
            PoolSymDesc::Site { file, .. } => { files.insert(*file); }
            PoolSymDesc::ThreadLocal(t) => {
                templates.insert(t.initializer);
                names.defs.push((t.def, DefPathId::namespace(&stated(&t.def, FastTag::StaticDef).map_err(wire)?)));
            }
            _ => {}
        }
    }
    for file in files { names.paths.push((file, String::from_utf8(stated(&file, FastTag::TlsSpec).map_err(wire)?).map_err(|_| "slab source path")?)); }

    let vtables: HashSet<Id> = image.boot.vtables.iter().map(|v| v.0).collect();
    let statics: HashSet<Id> = image.boot.statics.iter().copied().collect();
    let placed = parallel(objects.rows.len(), workers, |i| {
        let row = &objects.rows[i];
        let (init, (syms, relocs)) = (objects.init(row)?, pointers.of(i));
        let kind = match init {
            None if templates.contains(&row.data_id) => DataKind::TlsBss,
            None => DataKind::Bss,
            Some(_) if vtables.contains(&row.data_id) => DataKind::Vtable,
            Some(_) if templates.contains(&row.data_id) => DataKind::Tls,
            Some(_) if statics.contains(&row.data_id) => DataKind::Data,
            Some(_) => DataKind::Rodata,
        };
        let record = DataRecord { data_id: row.data_id, kind, align: row.align, size: row.size, init: init.unwrap_or_default(), syms: Table::new(syms),
            relocs: Table::new(relocs), diag: DiagTail::EMPTY };
        Ok::<_, WireError>((record.digest(&WireSha)?, (record, row.slab == FastDataReloc::RW)))
    });
    let mut data = Vec::with_capacity(placed.len());
    for object in placed {
        let (digest, object) = object.map_err(wire)?;
        names.digests.push((object.0.data_id, digest));
        data.push(object);
    }
    let entry = launch.roots.get(0).map_err(wire)?.into();
    let ctors = launch.ctors.iter().map(|slot| slot.map(u64::from)).collect::<Result<Vec<_>, _>>().map_err(wire)?;
    Ok((Roots { bindings: count as u64, entry, ctors, data: Objects::Placed(data) }, names, ready))
}

/// What the pool's code runs on.
pub const ARCH: TargetArch = if cfg!(target_arch = "aarch64") { TargetArch::Arm64 } else { TargetArch::X64 };

pub fn unwind_arch(arch: TargetArch) -> aot_unwind::Arch { unwind_of(arch, cfg!(target_vendor = "apple")) }

fn unwind_of(arch: TargetArch, apple: bool) -> aot_unwind::Arch {
    if arch == TargetArch::X64 { aot_unwind::Arch::X64SysV } else if apple { aot_unwind::Arch::Arm64Darwin } else { aot_unwind::Arch::Arm64SysV }
}

/// What the slabs are linked for: a MakepadOS receiver, or this process.
fn contract(seal: &AppSeal, tls: HostTls, target: Option<MakepadOsTarget>) -> Result<Contract, String> {
    let apple = target.is_none() && cfg!(target_vendor = "apple");
    let arch = match target {
        None => ARCH,
        Some(MakepadOsTarget::X86_64) => TargetArch::X64,
        Some(MakepadOsTarget::Arm64Llsc | MakepadOsTarget::Arm64Lse) => TargetArch::Arm64,
    };
    let digest = |parts: &[&[u8]]| pool_pack::digest(&parts.concat());
    Ok(Contract {
        arch, unwind: unwind_of(arch, apple),
        page_size: if arch == TargetArch::X64 { 4096 } else { 16384 },
        target: digest(&[&seal.codegen_id.0, &seal.std_digest.0, &seal.feature_flags.to_le_bytes(), &[u8::from(apple)]]),
        runtime: seal.abi, app_seal: crate::cache::pool_index::seal_id(seal).map_err(|e| e.to_string())?, tls_key: tls.key, tls_fixed: tls.fixed.unwrap_or(0),
    })
}

/// The import a symbol is, if it is one.
fn import(d: &PoolSymDesc) -> Option<(IatKind, String)> {
    Some(match d {
        // The ones that are no function: values of the process.
        PoolSymDesc::Rt { entry, .. } if !matches!(entry.as_str(), "null" | "coverage_disabled" | "sb_tls" | "web_memory_base" | "w32_ss" | "tls_base") =>
            (IatKind::Runtime, entry.clone()),
        PoolSymDesc::Foreign(i) | PoolSymDesc::Missing(i) => (if i.kind == ImportKind::Function { IatKind::HostFn } else { IatKind::HostData }, i.name.clone()),
        PoolSymDesc::Provided { name, .. } => (if name.starts_with("static:") { IatKind::HostData } else { IatKind::HostFn }, name.clone()),
        _ => return None,
    })
}

// ------------------------------------------------------------ the files

fn file_name(kind: SlabKind, key: &Id, suffix: &str) -> String {
    format!("{}-{}.{suffix}", if kind == SlabKind::Base { "base" } else { "app" }, hex(key))
}

/// Builds the slabs of an app just published, on a thread of its own: the publication waits for
/// nothing, and an app without slabs launches as before.
pub(super) fn start(pool: std::sync::Arc<DesktopPool>, seal: AppSeal, sequence: u64) -> Option<std::thread::JoinHandle<()>> {
    let tls = crate::jit::cache_target::slab_tls()?;
    // (no launch takes slabs of an epoch that is not known)
    pool_io::settled_epoch(pool.layout().root())?;
    // (pinned here: the next publication may retire this one)
    let lease = pool.pin_generation().ok()??;
    crate::run_threads::spawn("relax-slabs", move || {
        build_for(&*pool, &lease, lease.selector().current, pool.layout().root(), &seal, sequence, tls, crate::cache::image_workers(), &NeverCancel);
    }).ok()
}

/// Builds the slabs of an app that a run found without them.
pub fn rebuild<R: PoolReader + Sync>(reader: &R, lease: &R::Lease, tuple: GenTuple, root: &Path, seal: &AppSeal, sequence: u64) where R::Lease: Sync {
    /// The app that runs beside it does not wait for it to quit.
    struct RunEnds;
    impl Cancel for RunEnds {
        fn cancelled(&self) -> bool { crate::run_threads::run_ending() }
    }
    if pool_io::settled_epoch(root).is_none() { return; }
    // (beside the running app)
    let workers = crate::cache::image_workers().div_ceil(2);
    if let Some(tls) = crate::jit::cache_target::slab_tls() { build_for(reader, lease, tuple, root, seal, sequence, tls, workers, &RunEnds); }
}

/// [`materialize`] in the pool at `root`. A failure is said in any run: each launch of the app links
/// every body until its slabs can be built.
#[allow(clippy::too_many_arguments)]
fn build_for<R: PoolReader + Sync>(reader: &R, lease: &R::Lease, tuple: GenTuple, root: &Path, seal: &AppSeal, sequence: u64, tls: HostTls, workers: usize,
    cancel: &(dyn Cancel + Sync))
where R::Lease: Sync {
    let _kept = crate::zone_alloc::kept();
    let t = std::time::Instant::now();
    let done = immutable_of(root, seal, sequence)
        .and_then(|immutable| materialize(reader, lease, tuple, seal, &immutable, tls, &root.join(FOLDER), workers, cancel));
    say(done, t.elapsed(), std::time::Duration::ZERO, cancel);
}

/// [`immutable_crates`] of the app `seal` names, from its recipe beside the pool at `root`.
fn immutable_of(root: &Path, seal: &AppSeal, sequence: u64) -> Result<HashSet<Id>, String> {
    let dir = crate::pack::desktop_codedb(root, seal, false)?;
    let recipe = std::fs::read(dir.join("root")).map_err(|e| e.to_string())?;
    immutable_crates(&recipe, sequence, &crate::std_dir()).ok_or_else(|| "the app's crates are unknown".into())
}

/// Reports a build of slabs that took `took`, `waited` of it for the image.
fn say(done: Result<Option<Report>, String>, took: std::time::Duration, waited: std::time::Duration, cancel: &dyn Cancel) {
    let verbose = crate::run::VERBOSE.load(Ordering::Relaxed);
    match done {
        Ok(done) => if verbose { eprintln!("relax slabs: {:.1} ms, {:.1} of them waiting for the image, {done:?}", took.as_secs_f64() * 1e3, waited.as_secs_f64() * 1e3); },
        // (a run that ends stops the build it had time for: the next one starts it again)
        Err(e) => if verbose || !cancel.cancelled() { eprintln!("relax slabs: none built, launches of this app link from the pool: {}", e.replace('\n', " ")); },
    }
}

/// Writes a whole file under its final name, or nothing. What a power loss tears of it goes with the
/// others before the next use ([`clear`]).
fn put(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    crate::pack::write_atomic_with(dir, name, |f| f.write_all(bytes)).map(|_| ()).map_err(|e| format!("slab {name}: {e}"))
}

impl Payload {
    /// [`slab_file_digest`] of the file these make.
    fn digest(&self) -> Result<Id, String> {
        struct Pieces { piece: Vec<u8>, digests: Vec<u8> }
        impl Pieces {
            fn end(&mut self) {
                self.digests.extend(pool_pack::digest(&self.piece).0);
                self.piece.clear();
            }
        }
        impl WireWriter for Pieces {
            fn put(&mut self, mut bytes: &[u8]) -> Result<(), WireError> {
                while !bytes.is_empty() {
                    let (now, rest) = bytes.split_at(bytes.len().min(SLAB_PIECE - self.piece.len()));
                    self.piece.extend_from_slice(now);
                    if self.piece.len() == SLAB_PIECE { self.end(); }
                    bytes = rest;
                }
                Ok(())
            }
        }
        let segments = match self {
            Self::Cached(bytes) => return Ok(slab_file_digest(bytes, &WireSha)),
            Self::Fresh(segments) => segments,
        };
        let mut out = Pieces { piece: Vec::with_capacity(SLAB_PIECE), digests: Vec::new() };
        segments.view().encode(&mut out).map_err(|e| format!("slab: {e}"))?;
        if !out.piece.is_empty() { out.end(); }
        Ok(pool_pack::digest(&out.digests))
    }

    fn matches(&self, path: &Path) -> bool {
        struct Compare<'a>(&'a [u8]);
        impl WireWriter for Compare<'_> {
            fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
                self.0 = self.0.strip_prefix(bytes).ok_or(WireError::CorruptBlock)?;
                Ok(())
            }
        }
        let same = |bytes: &[u8]| match self {
            Self::Cached(cached) => bytes == cached,
            Self::Fresh(segments) => {
                let mut compare = Compare(bytes);
                segments.view().encode(&mut compare).is_ok() && compare.0.is_empty()
            }
        };
        match crate::pack::Bytes::map(path) {
            Some(bytes) => same(&bytes),
            None => std::fs::read(path).is_ok_and(|bytes| same(&bytes)),
        }
    }

    fn put(&self, dir: &Path, name: &str) -> Result<(), String> {
        struct Writer<'a> { out: BufWriter<&'a std::fs::File>, error: Option<io::Error> }
        impl WireWriter for Writer<'_> {
            fn put(&mut self, bytes: &[u8]) -> Result<(), WireError> {
                self.out.write_all(bytes).map_err(|e| {
                    self.error = Some(e);
                    WireError::Invalid { field: "slab write" }
                })
            }
        }
        match self {
            Self::Cached(bytes) => put(dir, name, bytes),
            Self::Fresh(segments) => crate::pack::write_atomic_with(dir, name, |file| {
                let mut writer = Writer { out: BufWriter::new(file), error: None };
                segments.view().encode(&mut writer).map_err(|e| writer.error.take().unwrap_or_else(|| io::Error::other(e.to_string())))?;
                writer.out.flush()
            }).map(|_| ()).map_err(|e| format!("slab {name}: {e}")),
        }
    }
}

/// Keep the checked files until publication. A concurrent cleanup can retire this Base
/// before the writer has the folder lock, in which case it must be written back.
fn stored<T>(dir: &Path, kind: SlabKind, key: &Id, inspect: impl FnOnce(&SlabView<'_>, &Side) -> Option<T>) -> Option<(Slab<Payload>, T)> {
    let side = Side::decode(&std::fs::read(dir.join(file_name(kind, key, "side"))).ok()?)?;
    if side.slab != *key || kind == SlabKind::Base && (!side.app.is_zero() || !side.base.is_zero()) { return None; }
    let bytes = std::fs::read(dir.join(slab_name(kind, key))).ok()?;
    let view = SlabView::parse(&bytes).ok().filter(|v| v.kind == kind)?;
    let (summary, imports) = Slab::details(&view, &side, bytes.len())?;
    let extra = inspect(&view, &side)?;
    Some((Slab { key: *key, bytes: Payload::Cached(bytes), side, summary, imports }, extra))
}

/// The slabs' folder in the pool's.
pub const FOLDER: &str = "slabs";

/// The launch record of `app` in the slabs' folder. The app has one, its newest image's.
pub fn launch_name(app: &Id) -> String { format!("launch-{}", hex(app)) }

/// The file of a slab.
pub fn slab_name(kind: SlabKind, key: &Id) -> String { file_name(kind, key, "slab") }

/// The seal, image and slabs of the launch record of `app`, if `dir` has it whole.
fn stored_launch(dir: &Path, app: &Id) -> Option<(Id, Id, [Id; 2])> {
    let bytes = std::fs::read(dir.join(launch_name(app))).ok()?;
    Launch::decode(&bytes).map(|l| (l.seal, l.image, l.keys))
}

/// Held by whoever writes or removes files of the folder.
const LOCK: &str = "slabs.lock";

/// Makes the slabs' folder `dir` if it is not there. Err: it is not this user's alone, or a link,
/// whose files belong to another folder.
fn ensure_folder(dir: &Path) -> Result<(), String> {
    crate::pack::ensure_private_dir(dir)?;
    let own = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?.is_dir();
    if own { Ok(()) } else { Err(format!("{} is a link", dir.display())) }
}

/// Keeps the slabs of the pool at `root` as they are until dropped. It makes their folder, so whoever
/// writes the first ones waits too.
pub(in crate::cache) fn hold(root: &Path) -> Result<std::fs::File, PoolError> {
    let dir = root.join(FOLDER);
    ensure_folder(&dir).map_err(|e| {
        eprintln!("relax pool: {e}");
        PoolError::ReadOnly
    })?;
    let lock = pool_io::open_lock(&dir.join(LOCK))?;
    lock.lock().map_err(pool_io::pool_error)?;
    Ok(lock)
}

/// Whether [`store`] gives a file this name: a slab's, its side file's, a launch record's, or that of
/// one half written.
fn is_ours(name: &str) -> bool {
    let id = |s: &str| unhex(s).is_some_and(|id| hex(&id) == s);
    let whole = |s: &str| s.strip_prefix("launch-").is_some_and(id)
        || s.strip_prefix("base-").or(s.strip_prefix("app-")).and_then(|s| s.strip_suffix(".slab").or(s.strip_suffix(".side"))).is_some_and(id);
    whole(name) || crate::pack::half_written(name).is_some_and(whole)
}

/// Removes every slab and launch record of the pool at `root`, for a caller that [`hold`]s them.
/// The next run of an app without them builds new ones. Whatever else is there stays.
pub(in crate::cache) fn clear(root: &Path) -> Result<(), PoolError> {
    let clear = || {
        for file in std::fs::read_dir(root.join(FOLDER))? {
            let file = file?;
            // (no launch reads a folder of such a name)
            if file.file_name().to_str().is_some_and(is_ours) && !file.file_type()?.is_dir() { std::fs::remove_file(file.path())?; }
        }
        Ok(())
    };
    clear().map_err(pool_io::pool_error)
}

/// Writes what `dir` lacks of `slabs`, then the launch `record`, and removes the app's earlier slab. None, and
/// nothing written or removed, if the app is no longer `current` once this has the folder.
fn store(slabs: Slabs<Payload>, record: Option<Vec<u8>>, app: Id, dir: &Path, workers: usize, current: impl Fn() -> Result<bool, String>) -> Result<Option<Report>, String> {
    store_with(slabs, |_| Ok(record), app, dir, workers, current)
}

/// [`store`] with the launch record that `record` makes of the slabs while they are written.
fn store_with(mut slabs: Slabs<Payload>, record: impl FnOnce(&Slabs<Payload>) -> Result<Option<Vec<u8>>, String> + Send, app: Id, dir: &Path, workers: usize,
    current: impl Fn() -> Result<bool, String>) -> Result<Option<Report>, String> {
    ensure_folder(dir)?;
    slabs.app.side.app = app;
    let pair = [(SlabKind::Base, &slabs.base), (SlabKind::App, &slabs.app)];
    let lock = pool_io::open_lock(&dir.join(LOCK)).map_err(|e| format!("slab lock: {e}"))?;
    lock.lock().map_err(|e| format!("slab lock: {e}"))?;
    // A build that a newer one of the app overtook would remove that one's slab.
    if !current()? { return Ok(None); }
    // Cleanup may have removed a previously checked Base. Compare against
    // the exact bytes we would write without decoding either file again.
    let side = |(kind, s, bytes): &(SlabKind, &Slab<Payload>, Vec<u8>)| put(dir, &file_name(*kind, &s.key, "side"), bytes);
    let (lacks, first, record) = crate::pool::scope(|scope| {
        let record = scope.spawn(|| record(&slabs));
        let lacks: Vec<_> = parallel(pair.len(), workers, |i| {
            let (kind, slab) = pair[i];
            let side = slab.side.encode();
            let present = std::fs::read(dir.join(file_name(kind, &slab.key, "side"))).is_ok_and(|bytes| bytes == side)
                && slab.bytes.matches(&dir.join(&slab.summary.name));
            (!present).then_some((kind, slab, side))
        }).into_iter().flatten().collect();
        // App's side file after all others: it is what keeps a Base slab.
        let first = parallel(2 * lacks.len(), workers, |i| match &lacks[i / 2] {
            (_, s, _) if i % 2 == 0 => s.bytes.put(dir, &s.summary.name),
            lack if lack.0 == SlabKind::Base => side(lack),
            _ => Ok(()),
        }).into_iter().collect::<Result<(), _>>();
        (lacks, first, done(record.join()))
    });
    let record = record?;
    let reused = lacks.is_empty() && record.as_ref().is_none_or(|r| std::fs::read(dir.join(launch_name(&app))).is_ok_and(|now| now == *r));
    let wrote = first.and_then(|()| lacks.iter().filter(|l| l.0 == SlabKind::App).try_for_each(side))
        // (last: whoever reads it finds the slabs it names)
        .and_then(|()| record.as_ref().filter(|_| !reused).map_or(Ok(()), |r| put(dir, &launch_name(&app), r)));
    wrote?;
    if !reused { clean(dir, &app, &slabs.app.key); }
    Ok(Some(Report { reused, slabs: vec![slabs.base.summary, slabs.app.summary] }))
}

/// Removes the slabs of `app` but `now`, Base slabs no App slab names, and what a writer that died
/// left: half of a pair, or a temporary file. A launch reads no side file, so the slabs that the
/// launch record of another app names stay without theirs. A file of any other name stays, and
/// everything does while it cannot be read what is in use. The caller holds the folder's lock. A
/// mapped slab stays mapped.
fn clean(dir: &Path, app: &Id, now: &Id) {
    match unused(dir, app, now) {
        Ok(names) => for name in names { let _ = std::fs::remove_file(dir.join(name)); },
        Err(e) => eprintln!("relax pool: {}: no slab removed: {e}", dir.display()),
    }
}

/// The files that [`clean`] removes. A record or side file that is torn keeps nothing. Err: the
/// folder, or one of those files, could not be read.
fn unused(dir: &Path, app: &Id, now: &Id) -> io::Result<Vec<String>> {
    use io::{ErrorKind::{NotFound, UnexpectedEof}, Read};
    let mut files = HashSet::default();
    for file in std::fs::read_dir(dir)? {
        if let Some(name) = file?.file_name().into_string().ok().filter(|name| is_ours(name)) { files.insert(name); }
    }
    let names = |stem: &str| [format!("{stem}.slab"), format!("{stem}.side")];
    let whole = |stem: &str| names(stem).iter().all(|n| files.contains(n));
    let head = |stem: &str| {
        let mut head = [0; Side::HEAD];
        match std::fs::File::open(dir.join(format!("{stem}.side"))).and_then(|mut f| f.read_exact(&mut head)) {
            Ok(()) => Ok(Side::head(&head)),
            Err(e) if matches!(e.kind(), NotFound | UnexpectedEof) => Ok(None),
            Err(e) => Err(e),
        }
    };
    let mut gone: Vec<String> = files.iter().filter(|n| n.starts_with(".tmp-")).cloned().collect();
    let stems: HashSet<&str> = files.iter().filter_map(|n| n.strip_suffix(".slab").or(n.strip_suffix(".side"))).collect();
    let mut used = HashSet::default();
    // (`app`'s own record can still name the slab that `now` replaces)
    let own = launch_name(app);
    for name in files.iter().filter(|n| n.starts_with("launch-") && **n != own) {
        let record = match std::fs::read(dir.join(name)) {
            Ok(record) => record,
            Err(e) if e.kind() == NotFound => continue,
            Err(e) => return Err(e),
        };
        let Ok((launch, _)) = SlabLaunchHead::parse(&record, &WireSha) else { continue };
        let pair = [slab_name(SlabKind::Base, &launch.keys[0]), slab_name(SlabKind::App, &launch.keys[1])];
        if pair.iter().all(|n| files.contains(n)) { used.extend(pair); }
    }
    for stem in stems.iter().filter(|s| s.starts_with("app-")) {
        if used.contains(&names(stem)[0]) { continue; }
        match head(stem)?.filter(|side| whole(stem) && (side.app != *app || side.slab == *now)) {
            Some(side) => { used.insert(file_name(SlabKind::Base, &side.base, "slab")); }
            None => gone.extend(names(stem)),
        }
    }
    for stem in stems.iter().filter(|s| s.starts_with("base-")) {
        let names = names(stem);
        if !files.contains(&names[0]) || !used.contains(&names[0]) { gone.extend(names); }
    }
    Ok(gone)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cache::pool_reloc::rir_fixup_to_wire;
    use crate::jit::cache_target::MakepadOsTarget;
    use relax_backend::rir::{Callee, Cls, Func, Inst, Reloc, Sym, SymClass, Term};
    use relax_pool_wire::record::{DiagTail, Table};
    use relax_pool_wire::slab::FixupKind;
    use relax_pool_wire::{LoweringMode, TierRank, TierVerdict};

    /// What this build has an emitter for.
    #[cfg(feature = "cross-backends")]
    const ARCHES: &[TargetArch] = &[TargetArch::X64, TargetArch::Arm64];
    #[cfg(not(feature = "cross-backends"))]
    const ARCHES: &[TargetArch] = &[if cfg!(target_arch = "aarch64") { TargetArch::Arm64 } else { TargetArch::X64 }];

    /// A test process builds each App slab as a large one.
    pub(crate) static FAR_STUBS: AtomicBool = AtomicBool::new(false);

    fn id(n: u8) -> Id { Id([n; 32]) }

    /// What a test body does with a target.
    #[derive(Clone, Copy)]
    enum Use { Call, Near(Target), Domain(Target), Word(Target), Load(Target) }

    /// Owns what the records of an [`Input`] borrow.
    struct Bytes { code: Vec<u8>, unwind: Vec<u8>, relocs: Vec<WireReloc>, syms: Vec<Id>, targets: Vec<Target>, frame: u32, text: u32 }

    /// A body as the back end emits it. `Call` calls function `callee`.
    fn emit(arch: TargetArch, uses: &[Use], callee: u32) -> Bytes {
        let mut f = Func::new("slab".into(), 1);
        let regs: Vec<_> = uses.iter().map(|_| f.vreg(Cls::I)).collect();
        f.push_ret(Cls::I);
        f.block();
        let mut targets = Vec::new();
        for (u, &r) in uses.iter().zip(&regs) {
            let inst = match u {
                Use::Call => f.ops.call(Callee::Fn(callee), [], [r]),
                Use::Near(t) | Use::Domain(t) | Use::Word(t) | Use::Load(t) => { targets.push(*t); Inst::Addr(r, Sym::new(targets.len() as u32 - 1)) }
            };
            f.blocks.at_mut(0).push(inst, 1);
        }
        let mut sum = regs[0];
        for &r in &regs[1..] {
            let next = f.vreg(Cls::I);
            f.blocks.at_mut(0).push(Inst::IBin(rir::IOp::Add, rir::U64, next, sum, r), 1);
            sum = next;
        }
        f.blocks[0].term = Term::Ret1(sum);
        f.blocks.set_term_pos(0, 2);
        let target = if arch == TargetArch::X64 { MakepadOsTarget::X86_64 } else { MakepadOsTarget::Arm64Llsc };
        let mut options = relax_session::Options::default();
        target.configure(&mut options);
        let named: Vec<_> = uses.iter().filter(|u| !matches!(u, Use::Call)).copied().collect();
        let c = match arch {
            // (only position-independent code has the instruction pair a direct load needs)
            #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
            TargetArch::Arm64 if uses.iter().any(|u| matches!(u, Use::Load(_))) => relax_backend::arm64::compile_pic(&options, &f, None),
            _ => target.emit_with_symbols(&options, &f, |s| Some(match named[s.id as usize] {
                Use::Domain(_) => SymClass::Domain,
                Use::Word(_) => SymClass::Far,
                _ => SymClass::Near,
            })),
        }.unwrap();
        let split = rir::split_unwind_info(&c.code);
        let len = split.code_len;
        let mut code = c.code[..len].to_vec();
        let calls = uses.iter().any(|u| matches!(u, Use::Call));
        let locals = targets.len() as u64 + u64::from(calls);
        let mut relocs: Vec<_> = c.relocs.iter().map(|&r| {
            let local = match r.target {
                Reloc::Sym(s) => s.id,
                Reloc::Slot(_) | Reloc::Call(_) | Reloc::Body(_) | Reloc::Thunk(_) => targets.len() as u32,
                _ => WireReloc::NO_LOCAL,
            };
            rir_fixup_to_wire(arch, r, local, len as u64, locals).unwrap()
        }).collect();
        for r in &mut relocs {
            if !matches!(named.get(r.local as usize), Some(Use::Load(_))) { continue; }
            // The address becomes a load of the word there, as a selector folds it.
            if r.field == RelocField::Pool64 {
                // `mov r, [rip + word]` reads the object itself in place of its address in the body's word.
                let to = r.off as usize;
                let at = (3..=to - 4).find(|&at| code[at - 2] == 0x8b && code[at - 1] & 0xc7 == 5
                    && at + 4 + u32::from_le_bytes(code[at..at + 4].try_into().unwrap()) as usize == to).unwrap();
                code[at..at + 4].fill(0);
                (r.off, r.field) = (at as u32, RelocField::X64Rel32);
            }
            let at = r.off as usize;
            if r.field == RelocField::A64AddLo12 {
                r.field = RelocField::A64LdrLo12X;
                let regs = u32::from_le_bytes(code[at..at + 4].try_into().unwrap()) & 0x3ff;
                code[at..at + 4].copy_from_slice(&(0xf940_0000 | regs).to_le_bytes());
            }
        }
        relocs.sort_by_key(|r| r.off);
        if calls { targets.push(Target::Function(callee)); }
        // (nothing here reads the symbols: `targets` says what they are)
        let syms = (0..locals).map(|i| id(0x80 + i as u8)).collect();
        Bytes { code, unwind: c.code[len..].to_vec(), relocs, syms, targets, frame: split.host.unwrap().sp_off, text: c.text_len }
    }

    fn record<'a>(arch: TargetArch, b: &'a Bytes, object: u8) -> FnRecord<'a> {
        FnRecord {
            object_id: id(object), fn_code_key: id(1), cert_digest: id(2),
            verdict: TierVerdict { rank: TierRank::O3Baseline, mode: LoweringMode::Normal, verified: true, provisional: false, counting_eligible: false,
                capped: false, profile_present: false, profile_gen: 0 },
            target_arch: if arch == TargetArch::X64 { relax_pool_wire::record::TargetArch::X86_64 } else { relax_pool_wire::record::TargetArch::Aarch64 }, abi_flags: 0, code_align: 16, frame_size: b.frame, entry_off: 0, text_len: b.text.into(), code: &b.code,
            syms: Table::new(&b.syms), relocs: Table::new(&b.relocs), unwind: &b.unwind, part: None, diag: DiagTail::EMPTY,
        }
    }

    #[test]
    fn separate_frame_parts_match_the_emitted_body() {
        for &arch in ARCHES {
            let body = emit(arch, &[Use::Call], 1);
            let record = record(arch, &body, 1);
            let arch = unwind_arch(arch);
            let code = crate::jit::pool_link::body_bytes(&record).unwrap();
            let pushed = if arch == aot_unwind::Arch::X64SysV { rir::split_unwind_info(&code).host.unwrap().saved.len() as u32 * 8 } else { 0 };
            let whole = rir::Compiled { used_features: 0, code, pc_map: Vec::new(), frame_size: record.frame_size - pushed,
                text_len: body.text, alloc_sig: 0, relocs: Vec::new(), part_calls: Vec::new(), rir_map: Vec::new(), rir_emitted: String::new() };
            let expected = aot_unwind::Function::from_compiled(arch, 0, &whole).unwrap();
            let mut scratch = Vec::new();
            assert_eq!(frames(arch, &record, &mut scratch).unwrap(), expected);
            assert!(frames(arch, &FnRecord { frame_size: record.frame_size + 1, ..record }, &mut scratch).is_none());
            assert!(frames(arch, &FnRecord { entry_off: 1, ..record }, &mut scratch).is_none());
        }
    }

    // Function numbers of the fixture: the first four name only immutable crates.
    const STD: u32 = 0;
    const STD_SAME: u32 = 2;
    const STD_LITERAL: u32 = 3;
    const MAIN: u32 = 4;
    const LOADS: u32 = 5;
    const SAME: u32 = 6;
    const LITERAL: u32 = 7;
    const DEPENDENT: u32 = 8;
    // And its objects.
    const TEXT: u32 = 0;
    const SHARED: u32 = 1;
    const VTABLE: u32 = 2;
    const BAD: u32 = 3;
    const UNUSED: u32 = 7;

    /// An app with one of everything a slab holds or refuses, given to `check` as fresh input.
    fn with_app(arch: TargetArch, check: impl FnOnce(&dyn Fn() -> Plan<'static>)) {
        use Target::*;
        let import = Import(0);
        let bytes: &'static [Bytes] = vec![
            emit(arch, &[Use::Near(Object(TEXT)), Use::Domain(Object(4)), Use::Word(Site(1)), Use::Call], 1),
            emit(arch, &[Use::Near(Object(SHARED)), Use::Near(Import(1))], 0),
            emit(arch, &[Use::Word(import)], 0),
            emit(arch, &[Use::Near(Object(VTABLE)), Use::Near(Object(SHARED)), Use::Word(Site(0)), Use::Word(Tls(0)), Use::Word(Tls(1)), Use::Domain(Object(5)), Use::Call], STD),
            emit(arch, &[Use::Load(Object(SHARED)), Use::Call], STD_LITERAL),
            emit(arch, &[Use::Word(import), Use::Call], MAIN),
            emit(arch, &[Use::Near(Object(BAD))], 0),
        ].leak();
        let word = |off, role, local| WireReloc { off, field: RelocField::Pool64, role, local, addend: 0 };
        let (sym, thunk) = (RelocRole::Sym, RelocRole::Thunk);
        let words: &'static [Vec<WireReloc>] = vec![vec![], vec![word(0, sym, 0)], vec![word(0, thunk, 0), word(8, thunk, 1), word(16, sym, 2)], vec![word(0, sym, 0)],
            vec![word(8, sym, 0)], vec![], vec![], vec![], vec![]].leak();
        let targets = [vec![], vec![Object(TEXT)], vec![Function(STD), Function(LITERAL), Object(SHARED)], vec![import], vec![Object(4)], vec![], vec![], vec![], vec![]];
        const IMAGE: [u8; 24] = [0; 24];
        const SYMS: [Id; 3] = [Id([1; 32]), Id([2; 32]), Id([3; 32])];
        let object = move |i: usize, targets: Vec<Target>| {
            let kind = [DataKind::Rodata, DataKind::Rodata, DataKind::Vtable, DataKind::Rodata, DataKind::Data, DataKind::Bss, DataKind::TlsBss, DataKind::Rodata, DataKind::TlsBss][i];
            let private = matches!(kind, DataKind::Data | DataKind::Bss | DataKind::TlsBss);
            let init = if kind.zero_filled() { &[] } else if i == TEXT as usize { b"immutable text in Base! " } else { &IMAGE[..] };
            super::Object {
                record: DataRecord { data_id: id(0x20 + i as u8), kind, align: 8, size: 24, init, syms: Table::new(&SYMS[..targets.len()]), relocs: Table::new(&words[i]), diag: DiagTail::EMPTY },
                digest: id(0x40 + i as u8), immutable: !matches!(i, 5 | 6), private, kept: private, targets,
            }
        };
        let plan = move || {
            let codes = [Code::Body(0), Code::Body(1), Code::Same(STD), Code::Body(2), Code::Body(3), Code::Body(4), Code::Same(LOADS), Code::Body(5), Code::Body(6)];
            let x64 = arch == TargetArch::X64;
            let unwind = if x64 { aot_unwind::Arch::X64SysV } else { aot_unwind::Arch::Arm64SysV };
            let input = Input {
                functions: codes.iter().zip(1..).map(|(&code, n)| super::Function { sym: id(n), immutable: n <= 4, code }).collect(),
                bodies: bytes.iter().zip(0x60..).map(|(b, n)| { let record = record(arch, b, n); Body { unwind: frames(unwind, &record, &mut Vec::new()), record, targets: b.targets.clone() } }).collect(),
                objects: targets.iter().enumerate().map(|(i, t)| object(i, t.clone())).collect(),
                tls: [6, 8].map(|template| super::Tls { template, fixed: false, size: 24, align: 8 }).into(),
                sites: vec![id(0x70), id(0x71)],
                imports: vec![(IatKind::HostData, "environ".into()), (IatKind::Runtime, "resume".into()), (IatKind::Runtime, "tls_slow".into())],
                entry: Some(MAIN), ctors: vec![LOADS, LITERAL],
            };
            Plan::new(input, Contract { arch, unwind, page_size: if x64 { 4096 } else { 16384 },
                target: id(3), runtime: id(4), app_seal: id(5), tls_key: if x64 { Key::X64Disp(-64) } else { Key::Pooled(-64i64 as u64) }, tls_fixed: -4096 }, 1).unwrap()
        };
        check(&plan);
    }

    fn row(s: &Slab, role: SideRole, n: u8) -> Option<u32> { s.side.rows.iter().find(|r| r.role == role && r.id == id(n)).map(|r| r.value) }

    #[test]
    fn an_app_becomes_two_slabs_that_name_everything_left_out() {
        use SideRole::*;
        for &arch in ARCHES {
            with_app(arch, |plan| {
                let out = plan().build(1).unwrap();
                let (base, app) = (SlabView::parse(&out.base.bytes).unwrap(), SlabView::parse(&out.app.bytes).unwrap());
                let page = if arch == TargetArch::X64 { 4096 } else { 16384 };
                assert_eq!((base.page_size, app.page_size, app.base_slab_key, app.base_preferred_va), (page, page, base.slab_key, base.preferred_va));
                for s in [&out.base, &out.app] { assert_eq!(Side::decode(&s.side.encode()).as_ref(), Some(&s.side)); }

                // Base: no pads, one body for two slots, and the literal's function left out.
                let sym = |f: u32| f as u8 + 1;
                assert_eq!((base.pc_map.len(), base.patch_dir.len()), (2, 0));
                assert_eq!(row(&out.base, SideRole::Function, sym(STD_SAME)), row(&out.base, SideRole::Function, sym(STD)));
                assert_eq!(row(&out.base, Excluded, sym(STD_LITERAL)), Some(Reason::LaunchLiteral as u32));
                assert_eq!(row(&out.base, Constant, 0x20), Some(0));
                assert!(base.rodata.starts_with(b"immutable text in Base!"));
                assert_eq!(row(&out.base, Static, 0x24), Some(FIRST_FREE));
                assert_eq!(base.rwdata_fixups.iter().map(|f| (f.off, f.kind, f.target_off)).collect::<Vec<_>>(), [(8, FixupKind::Domain, FIRST_FREE)]);
                // Nothing names these two: neither slab holds them.
                assert_eq!((row(&out.base, Constant, 0x20 + UNUSED as u8), row(&out.app, Constant, 0x20 + UNUSED as u8)), (None, None));

                // App: main, the two that share a body, and an entry for the constructor left out.
                assert_eq!((app.pc_map.len(), app.patch_dir.len()), (4, 3), "{arch:?} {:?}", out.app.side.rows);
                let pad = if arch == TargetArch::X64 { &X64_PAD[..] } else { &ARM64_PAD };
                for e in app.patch_dir.iter() {
                    assert_eq!(e.body_off - e.pad_off, pad.len() as u32);
                    assert_eq!(&app.code[e.pad_off as usize..e.body_off as usize], pad);
                    assert_eq!(app.lookup_pc(e.body_off).unwrap().slot_id, e.slot_id);
                }
                assert_eq!(Some(app.entry_off), row(&out.app, SideRole::Function, sym(MAIN)));
                // An edit can tell two slots of one body apart, so each has its own entry.
                let entries = [LOADS, SAME].map(|f| row(&out.app, SideRole::Function, sym(f)).unwrap());
                assert_ne!(entries[0], entries[1]);
                assert_eq!(row(&out.app, Excluded, sym(LITERAL)), Some(Reason::LaunchLiteral as u32));
                assert_eq!(row(&out.app, Excluded, sym(DEPENDENT)), Some(Reason::Dependent as u32));
                assert_eq!(row(&out.app, Dropped, 0x20 + BAD as u8), Some(Reason::LaunchLiteral as u32));
                let ctors: Vec<_> = app.init_array().collect();
                assert_eq!(Some(ctors[0]), row(&out.app, SideRole::Function, sym(LOADS)));
                assert!(app.lookup_pc(ctors[1]).is_some());
                let names: Vec<_> = app.iat.iter().filter_map(|i| app.import_name(&i)).map(str::to_owned).collect();
                for f in [STD_LITERAL, LITERAL] { assert!(names.contains(&format!("fn:{}", hex(&id(sym(f))))), "{names:?}"); }

                // The constant an instruction loads is App's own, pointer and all. Base has its too.
                let copy = row(&out.app, Constant, 0x20 + SHARED as u8).unwrap();
                let text = base.segment(SlabSegment::Rodata).unwrap().off + u64::from(row(&out.base, Constant, 0x20).unwrap());
                assert_eq!(app.rodata[copy as usize..][..8], (base.preferred_va + text).to_le_bytes());
                assert!(app.vtable_fixups.iter().any(|f| (f.off, f.kind, u64::from(f.target_off)) == (copy, FixupKind::BaseAddr, text)));
                assert!(row(&out.base, Constant, 0x20 + SHARED as u8).is_some());

                // Statics and thread-locals of App lie past Base's; numbers of call sites go on.
                assert_eq!(row(&out.app, Static, 0x25), Some(DOMAIN_ALIGN));
                assert_eq!((row(&out.base, TlsBlock, 0x28), base.tls.block_off, base.tls.block_len), (Some(FIRST_FREE), FIRST_FREE, 24));
                assert_eq!((row(&out.app, TlsBlock, 0x26), app.tls.block_off, app.tls.block_len), (Some(FIRST_FREE + 24), FIRST_FREE + 24, 24));
                assert_eq!((row(&out.base, Site, 0x71), row(&out.app, Site, 0x70)), (Some(0), Some(1)));
                let unwind = aot_unwind::UnwindTable::parse(app.unwind).unwrap();
                for e in app.pc_map.iter() { assert_eq!(unwind.lookup(e.code_off).unwrap().fn_start_off, e.code_off); }
            });
        }
    }

    /// Follows the branch at `at` of CODE through an island or a stub of the slab.
    fn branch_target(code: &[u8], at: u32) -> u32 {
        let word = |at: u32| u32::from_le_bytes(code[at as usize..][..4].try_into().unwrap());
        at.wrapping_add_signed(((word(at) << 6) as i32) >> 4)
    }

    /// With a branch's reach of some bytes in place of 128 MiB: every branch of CODE spans no more, and
    /// goes by its island where the slab of the real reach goes directly.
    #[test]
    fn a_code_larger_than_a_branch_reaches_has_islands_and_far_stubs() {
        if !ARCHES.contains(&TargetArch::Arm64) { return; }
        with_app(TargetArch::Arm64, |plan| {
            let near = plan().build(1).unwrap();
            let near = SlabView::parse(&near.app.bytes).unwrap();
            assert!(near.patch_dir.iter().all(|e| near.code[..e.pad_off as usize].last_chunk() != Some(&ARM64_FAR_STUB)));

            // Every App pad has its stub, and nothing else moves out of order.
            let mut p = plan();
            p.reach.stubs = 0;
            let stubs = p.build(1).unwrap();
            let view = SlabView::parse(&stubs.app.bytes).unwrap();
            assert_eq!(view.patch_dir.len(), near.patch_dir.len());
            for e in view.patch_dir.iter() { assert_eq!(view.code[..e.pad_off as usize].last_chunk(), Some(&ARM64_FAR_STUB)); }

            let (mut islands, mut through, mut refused) = (0, 0, 0);
            for reach in (64..=2048).step_by(16) {
                let mut p = plan();
                p.reach = Reach { branch: reach, spare: reach / 2, stubs: 0 };
                let layer = Layer { plan: &p, kind: SlabKind::Base, env: p.env(SlabKind::Base), base: None };
                let mut gaps = Gaps::new(&p.input);
                let decode = |b: &Body<'_>, _: &mut Vec<u8>| b.unwind.clone();
                let Ok(base) = layer.place(&mut gaps, 1, &decode) else { refused += 1; continue };
                let linked = base.linked(&p.input.objects);
                let layer = Layer { plan: &p, kind: SlabKind::App, env: p.env(SlabKind::App), base: Some(&linked) };
                let Ok(placed) = layer.place(&mut gaps, 1, &decode) else { refused += 1; continue };
                let (functions, wanted, pcs) = (placed.functions.clone(), placed.islands.clone(), placed.pc_map.clone());
                let tables = placed.tables.clone();
                let app = layer.link(&gaps, placed, 1, &Segments::bytes).unwrap();
                let view = SlabView::parse(&app.bytes).unwrap();
                let first = functions.len() - wanted.len();
                for (&to, f) in wanted.iter().zip(&functions[first..]) {
                    islands += 1;
                    // adrp + add: the place it goes to, in the slab's own pages
                    let w: Vec<u32> = view.code[f.body as usize..][..12].as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect();
                    assert_eq!((w[0] & 0x9f00_001f, w[1] & 0xffc0_03ff, w[2]), (0x9000_0010, 0x9100_0210, 0xd61f_0200));
                    let off = view.segment(SlabSegment::Code).unwrap().off as u32;
                    let page = (((w[0] >> 5 & 0x7_ffff) << 2 | w[0] >> 29 & 3) << 12).wrapping_add((off + f.body) & !0xfff);
                    assert_eq!(page + (w[1] >> 10 & 0xfff), off + layer.place_of(&functions, &tables, to).unwrap());
                    // No body and no pad has an island in it.
                    assert!(view.lookup_pc(f.body).is_none() && view.patch_dir.iter().all(|e| f.body + 12 <= e.pad_off - 12 || f.body >= e.body_off));
                }
                let mut scratch = Scratch::default();
                for (&item, row) in layer.items(&gaps).iter().zip(&pcs) {
                    layer.content(&gaps, &layer.place_data(&gaps, &layer.items(&gaps)).unwrap(), item, &mut scratch).unwrap();
                    for r in &scratch.relocs {
                        let Some(to) = layer.branch(r, &scratch.locals) else { continue };
                        let (at, want) = (row.code_off + r.off, layer.place_of(&functions, &tables, to).unwrap());
                        let got = branch_target(view.code, at);
                        if want.abs_diff(at) <= reach { assert_eq!(got, want); continue; }
                        let island = functions[first..].iter().position(|f| f.body == got);
                        // (none in reach: the real linker refuses such a branch, which here still reaches)
                        if let Some(i) = island { assert_eq!(wanted[i], to); assert!(got.abs_diff(at) <= reach); through += 1; } else { assert_eq!(got, want); }
                    }
                }
            }
            assert!(islands > 0 && through > 0 && refused > 0, "{islands} islands, {through} branches by one, {refused} refused");
        });
    }

    /// The linker refuses a branch past its reach, so no slab has one that goes elsewhere.
    #[test]
    fn a_branch_past_its_reach_without_an_island_is_refused() {
        if !ARCHES.contains(&TargetArch::Arm64) { return; }
        with_app(TargetArch::Arm64, |plan| {
            let p = plan();
            let env = p.env(SlabKind::App);
            let tables = SlabRefs::default().seal();
            let link = |to: u32| {
                let functions = [SlabFn { body: to, pad: None }];
                let place = SlabPlace { va: APP_VA, base_va: BASE_VA, code: 16384, rodata: 0, iat: 0, functions: &functions, data: &[] };
                let r = WireReloc { off: 0, field: RelocField::A64Branch26, role: RelocRole::Sym, local: 0, addend: 0 };
                SlabLinker { env: &env, tables: &tables, place }.link(SlabPart::Code, &mut [0, 0, 0, 0x94], 0, &[r], &[SlabLocal::Function(0)], &mut Vec::new())
            };
            let reach = Reach::of(TargetArch::Arm64).branch;
            assert_eq!(link(reach), Ok(()));
            assert!(matches!(link(reach + 4), Err(SlabRelocError::Reloc(crate::cache::pool_reloc::RelocError::IslandRequired { .. }))));
        });
    }

    #[test]
    fn crates_and_imports_are_told_apart_by_name() {
        for (root, std, immutable) in [("\0std\0core/lib.rs", "\0std\0", true), ("\0ws\0lang/std/core/lib.rs", "\0ws\0lang/std", true),
            ("\0ws\0lang/std2/lib.rs", "\0ws\0lang/std", false), ("\0ws\0app/main.rs", "\0std\0", false), ("\0cargo\0registry/a/lib.rs", "\0std\0", true)]
        {
            assert_eq!(immutable_root(root, std), immutable, "{root:?} {std:?}");
        }
        for (name, kind) in [("static:a::B", IatKind::HostData), ("last_panic:a", IatKind::HostFn), ("shim:a::b", IatKind::HostFn)] {
            assert_eq!(import(&PoolSymDesc::Provided { binding: id(1), name: name.into() }), Some((kind, name.to_string())));
        }
    }

    #[test]
    fn workers_and_repeats_do_not_reach_the_bytes() {
        for &arch in ARCHES {
            with_app(arch, |plan| {
                let sums = |workers| {
                    let s = plan().build(workers).unwrap();
                    [&s.base, &s.app].map(|s| (s.key, pool_pack::digest(&s.bytes), pool_pack::digest(&s.side.encode())))
                };
                let serial = sums(1);
                for workers in [1, 2, 3, 16] { assert_eq!(sums(workers), serial, "{workers} workers"); }
            });
        }
    }

    #[test]
    fn an_unwind_row_outside_its_body_is_an_error() {
        for &arch in ARCHES {
            with_app(arch, |plan| {
                let build = |edit: fn(&mut aot_unwind::Function, u32)| plan().build_with(2, Reuse::Neither, |b, _| {
                    let mut rows = b.unwind.clone()?;
                    edit(rows.last_mut()?, b.record.code.len() as u32);
                    Some(rows)
                }, Segments::bytes).err();
                assert_eq!(build(|_, _| ()), None);
                let outside: [fn(&mut aot_unwind::Function, u32); 4] = [|row, len| row.fn_start_off = len - row.fn_len + 1,
                    |row, len| row.fn_start_off = len, |row, _| row.fn_start_off = u32::MAX, |row, _| row.fn_len = u32::MAX];
                for edit in outside {
                    let error = build(edit).expect("a row outside its body");
                    assert!(error.contains("leaves its body"), "{error}");
                }
            });
        }
    }

    #[test]
    fn a_cached_base_recovers_placements_and_exclusions_without_reading_frames() {
        for &arch in ARCHES {
            with_app(arch, |plan| {
                for drop_template in [false, true] {
                    let mut plan = plan();
                    if drop_template { plan.input.objects[8].targets.push(Target::RunLocal); }
                    let base = Layer { plan: &plan, kind: SlabKind::Base, env: plan.env(SlabKind::Base), base: None };
                    let mut gaps = Gaps::new(&plan.input);
                    let placed = base.place(&mut gaps, 1, &|b, _| b.unwind.clone()).unwrap();
                    let fresh = plan.build(2).unwrap();
                    let view = SlabView::parse(&fresh.base.bytes).unwrap();
                    let mut side = Side::decode(&fresh.base.side.encode()).unwrap();
                    let (linked, restored) = Linked::cached(&plan, &view, &side).unwrap();
                    assert_eq!(linked, placed.linked(&plan.input.objects));
                    assert_eq!(restored, gaps);
                    side.rows.swap(0, 1);
                    assert!(Linked::cached(&plan, &view, &side).is_none());
                    let reuse = Reuse::Base(fresh.base, linked, restored);
                    let again = plan.build_with(3, reuse, |b, scratch| {
                        assert!(b.record.object_id >= id(0x63), "decoded a Base frame");
                        frames(plan.contract.unwind, &b.record, scratch)
                    }, Segments::bytes).unwrap();
                    assert_eq!(again.app.bytes, fresh.app.bytes);
                    assert_eq!(again.app.side.encode(), fresh.app.side.encode());
                }
            });
        }
    }

    #[test]
    fn streamed_slabs_match_memory_and_restore_a_retired_base() {
        for &arch in ARCHES {
            with_app(arch, |plan| {
                let plan = plan();
                let dir = std::env::temp_dir().join(format!("relax-slab-stream-{}-{:x}", std::process::id(), crate::pack::nonce()));
                let (app, page) = (id(91), LaunchPage { seal: id(92), identity: id(93) });
                let names = Bindings {
                    imports: plan.input.imports.iter().cloned().map(|name| (name, id(94))).collect(),
                    slots: (0..plan.input.functions.len() as u32).rev().collect(), tls: vec![id(95), id(96)],
                    sites: vec![(id(97), [1, 2, 3], "message".into()), (id(97), [4, 5, 6], String::new())], paths: HashMap::default(), by_row: false,
                };
                let mut memory = plan.build(1).unwrap();
                let record = page.record(&plan, &names, &memory, [Id::ZERO; 2]).unwrap();
                let launch = Launch::decode(&record).unwrap();
                assert_eq!(word(launch.owners[0], 0), Some(names.slots[0]));
                assert_eq!(word(launch.owners[1], 0), Some(names.slots[MAIN as usize]));
                assert_eq!(launch.static_place(&id(0x24)), Some(FIRST_FREE));
                assert_eq!(launch.static_place(&id(0x25)), Some(DOMAIN_ALIGN));
                memory.app.side.app = app;
                let write = |workers, reuse| {
                    let slabs = plan.build_for_store(workers, reuse).unwrap();
                    let bytes = page.record(&plan, &names, &slabs, [Id::ZERO; 2]).unwrap();
                    assert_eq!(bytes, record);
                    let result = store(slabs, Some(bytes), app, &dir, workers, || Ok(true)).unwrap().unwrap();
                    for (kind, slab) in KINDS.into_iter().zip([&memory.base, &memory.app]) {
                        assert_eq!(std::fs::read(dir.join(&slab.summary.name)).unwrap(), slab.bytes);
                        assert_eq!(std::fs::read(dir.join(file_name(kind, &slab.key, "side"))).unwrap(), slab.side.encode());
                    }
                    assert_eq!(std::fs::read(dir.join(launch_name(&app))).unwrap(), record);
                    result.reused
                };
                assert!(!write(3, Reuse::Neither));
                assert!(write(1, Reuse::Neither));
                let (base, (linked, gaps)) = stored(&dir, SlabKind::Base, &memory.base.key, |v, s| Linked::cached(&plan, v, s)).unwrap();
                std::fs::remove_file(dir.join(&base.summary.name)).unwrap();
                assert!(!write(16, Reuse::Base(base, linked, gaps)));

                // A failed encoding must leave the previous complete file alone.
                let mut fresh = plan.build_for_store(2, Reuse::Neither).unwrap();
                let Payload::Fresh(segments) = &mut fresh.app.bytes else { unreachable!() };
                segments.header.slab_key = Id::ZERO;
                assert!(fresh.app.bytes.put(&dir, &memory.app.summary.name).is_err());
                assert_eq!(std::fs::read(dir.join(&memory.app.summary.name)).unwrap(), memory.app.bytes);
                assert!(std::fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".tmp-")));
                std::fs::remove_dir_all(&dir).unwrap();
            });
        }
    }

    #[test]
    fn simultaneous_exclusions_keep_their_own_reasons() {
        for &arch in ARCHES {
            with_app(arch, |plan| {
                let mut plan = plan();
                // The first target of this function is BAD, which fails in the
                // same wave. It must not hide the function's own run-local.
                plan.input.bodies[6].targets.push(Target::RunLocal);
                plan.input.objects[VTABLE as usize].targets.push(Target::RunLocal);
                for workers in [1, 4] {
                    let out = plan.build(workers).unwrap();
                    assert_eq!(row(&out.app, SideRole::Excluded, DEPENDENT as u8 + 1), Some(Reason::RunLocal as u32));
                    assert_eq!(row(&out.app, SideRole::Dropped, 0x20 + BAD as u8), Some(Reason::LaunchLiteral as u32));
                    assert_eq!(row(&out.app, SideRole::Dropped, 0x20 + VTABLE as u8), Some(Reason::RunLocal as u32));
                    assert_eq!(row(&out.app, SideRole::Excluded, MAIN as u8 + 1), Some(Reason::Dependent as u32));
                    let view = SlabView::parse(&out.app.bytes).unwrap();
                    assert!(view.lookup_pc(view.entry_off).is_some());
                    assert!(view.vtable_fixups.iter().all(|f| f.kind != FixupKind::SelfAddr));
                }
            });
        }
    }

    #[test]
    fn interleaved_members_match_the_sorted_function_and_object_runs() {
        with_app(ARCHES[0], |plan| {
            let mut plan = plan();
            for (i, f) in plan.input.functions.iter_mut().enumerate() {
                f.sym = id(0x20 + i as u8);
                f.sym.0[Id::LEN - 1] += 1;
            }
            for kind in KINDS {
                let mut expected = Vec::new();
                for (i, f) in plan.input.functions.iter().enumerate().filter(|(i, _)| plan.functions[*i] == kind) {
                    let Code::Body(b) = plan.input.functions[plan.canonical(i as u32) as usize].code else { unreachable!() };
                    expected.push(SlabMember { id: f.sym, object: plan.input.bodies[b as usize].record.object_id });
                }
                for (i, o) in plan.input.objects.iter().enumerate().filter(|(i, _)| plan.objects[*i] == Some(kind)) {
                    let mut object = o.digest;
                    if let Some(t) = plan.input.tls.iter().position(|t| t.template as usize == i) {
                        object = pool_pack::digest(&[&object.0[..], &plan.tls[t].to_le_bytes()].concat());
                    }
                    expected.push(SlabMember { id: o.record.data_id, object });
                }
                expected.sort();
                assert_eq!(plan.members(kind), expected);
            }
        });
    }

    #[test]
    fn keys_are_the_same_by_any_sha() {
        use relax_pool_wire::slab::{compute_app_slab_key, compute_base_slab_key};
        with_app(ARCHES[0], |plan| {
            let plan = plan();
            let [base, app] = KINDS.map(|kind| (plan.abi(kind), plan.members(kind)));
            assert!(!base.1.is_empty() && !app.1.is_empty());
            let key = compute_base_slab_key(&base.0, &base.1).unwrap();
            assert_eq!(plan.key(SlabKind::Base), Ok(key));
            let keys = [key, compute_app_slab_key(&app.0, &key, &plan.contract.app_seal, &app.1).unwrap()];
            assert_eq!(plan.key(SlabKind::App), Ok(keys[1]));
            // Whoever has the slabs of these keys needs no others.
            assert!(plan.build_unless(2, |asked| asked == keys).unwrap().is_none());
            assert!(plan.build_unless(2, |asked| asked != keys).unwrap().is_some());
        });
    }

    #[test]
    fn what_names_a_thread_local_left_out_is_left_out() {
        for &arch in ARCHES {
            // One template of App and one of Base, both named by main alone.
            for (template, app) in [(6, true), (8, false)] {
                with_app(arch, |plan| {
                    let mut plan = plan();
                    plan.input.objects[template].targets = vec![Target::RunLocal];
                    let out = plan.build(2).unwrap();
                    let n = 0x20 + template as u8;
                    for (s, home) in [(&out.base, !app), (&out.app, app)] {
                        assert_eq!(row(s, SideRole::Dropped, n), home.then_some(Reason::RunLocal as u32));
                        assert_eq!(row(s, SideRole::TlsBlock, n), None);
                    }
                    let main = MAIN as u8 + 1;
                    assert_eq!(row(&out.app, SideRole::Excluded, main), Some(Reason::Dependent as u32));
                    assert_eq!(row(&out.app, SideRole::Function, main), None);
                    assert!(row(&out.app, SideRole::Function, LOADS as u8 + 1).is_some());
                    // The app still starts, through an import.
                    let view = SlabView::parse(&out.app.bytes).unwrap();
                    assert!(view.lookup_pc(view.entry_off).is_some());
                    assert!(view.iat.iter().any(|i| view.import_name(&i) == Some(&format!("fn:{}", hex(&id(main))))));
                });
            }
        }
    }

    #[test]
    fn a_cycle_of_aliases_is_refused() {
        with_app(ARCHES[0], |plan| {
            let Plan { mut input, contract, .. } = plan();
            input.functions[STD_SAME as usize].code = Code::Same(STD_LITERAL);
            input.functions[STD_LITERAL as usize].code = Code::Same(STD_SAME);
            assert_eq!(Plan::new(input, contract, 1).err().as_deref(), Some("slab alias cycle"));
        });
    }

    /// The load of the block's address in a slab, linked for `key`.
    fn tsd_load(key: Key) -> Result<u32, SlabRelocError> {
        let env = SlabEnv { arch: TargetArch::Arm64, kind: SlabKind::Base, tls_key: key, tls_block: 0..0, tls_fixed: 0..0, tls_slow: u32::MAX, resume: u32::MAX };
        // ldr x16, [x16, #key]
        let mut code = 0xf940_0210u32.to_le_bytes();
        let relocs = [WireReloc { off: 0, field: RelocField::A64LdrUImm12X, role: RelocRole::TlsKey, local: WireReloc::NO_LOCAL, addend: 0 }];
        let mut refs = SlabRefs::default();
        refs.note(&env, SlabPart::Code, &code, &relocs, &[])?;
        let place = SlabPlace { va: BASE_VA, base_va: 0, code: 0x4000, rodata: 0x8000, iat: 0xc000, functions: &[], data: &[] };
        SlabLinker { env: &env, tables: &refs.seal(), place }.link(SlabPart::Code, &mut code, 0, &relocs, &[], &mut Vec::new())?;
        Ok(u32::from_le_bytes(code))
    }

    #[test]
    fn a_tsd_slot_is_loaded_by_its_byte_offset() {
        use crate::jit::cache_target::tsd_offset;
        for slot in [0, 1, 7, 8, 511, 4095] {
            let key = tsd_offset(slot).unwrap();
            assert_eq!((key % 8, tsd_load(Key::Arm64ByteOffset(key))), (0, Ok(0xf940_0210 | (slot as u32) << 10)));
        }
        assert_eq!(tsd_offset(4096), None);
        assert!(tsd_load(Key::Arm64ByteOffset(511)).is_err());
        // And the one of this process.
        #[cfg(all(not(relax), target_vendor = "apple", target_arch = "aarch64"))]
        {
            let tls = crate::jit::cache_target::slab_tls().unwrap();
            let Key::Arm64ByteOffset(key) = tls.key else { panic!("{tls:?}") };
            assert_eq!((tls.shape, key % 8), (pool_data::KeyShape::Arm64Scaled, 0));
            assert_eq!(tsd_load(tls.key), Ok(0xf940_0210 | (key as u32 / 8) << 10));
        }
    }

    #[test]
    fn writers_of_one_folder_keep_each_others_slabs() {
        with_app(ARCHES[0], |plan| {
            // One Base, and an App slab for each seal.
            let of = |seal| { let Plan { input, contract, .. } = plan(); Plan::new(input, Contract { app_seal: id(seal), ..contract }, 1).unwrap() };
            let plans = [10, 11, 12, 13].map(of);
            let dir = std::env::temp_dir().join(format!("relax-slab-writers-{}-{:x}", std::process::id(), crate::pack::nonce()));
            let put = |plan: &Plan<'_>, app, current| store(plan.build_for_store(1, Reuse::Neither).unwrap(), None, id(app), &dir, 1, || Ok(current)).unwrap();
            let files = || {
                let all = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
                all.filter(|n| n != LOCK).collect::<std::collections::BTreeSet<_>>()
            };
            let pairs = |plans: &[&Plan<'_>]| plans.iter().flat_map(|p| KINDS.map(|kind| (kind, p.key(kind).unwrap())))
                .flat_map(|(kind, key)| ["slab", "side"].map(|s| file_name(kind, &key, s))).collect::<std::collections::BTreeSet<_>>();
            std::thread::scope(|s| for (p, app) in plans.iter().zip(1..) { let put = &put; s.spawn(move || assert!(put(p, app, true).is_some())); });
            let [a, b, c, d] = &plans;
            assert_eq!(files(), pairs(&[a, b, c, d]));

            // An app's next slab replaces its last, and a late build of the last leaves it alone.
            let next = of(20);
            assert!(!put(&next, 1, true).unwrap().reused);
            assert_eq!(files(), pairs(&[&next, b, c, d]));
            assert!(put(a, 1, false).is_none());
            assert_eq!(files(), pairs(&[&next, b, c, d]));

            // What a writer that died left keeps nothing.
            let (lone, dead) = (Side { slab: id(0xa0), app: id(0xa1), base: id(0xa2), rows: Vec::new() }, Side { slab: id(0xa2), app: Id::ZERO, base: Id::ZERO, rows: Vec::new() });
            let write = |name: &str, bytes: &[u8]| std::fs::write(dir.join(name), bytes).unwrap();
            write(&file_name(SlabKind::App, &lone.slab, "side"), &lone.encode());
            write(&file_name(SlabKind::Base, &dead.slab, "side"), &dead.encode());
            write(&file_name(SlabKind::Base, &dead.slab, "slab"), b"base");
            write(&file_name(SlabKind::App, &id(0xa3), "slab"), b"app");
            write(&format!(".tmp-1-{}-2", file_name(SlabKind::App, &id(0xa3), "slab")), b"");
            // (none of these is a name a writer gives)
            let others = [".tmp-1-app".to_string(), format!(".tmp-x-{}-2", launch_name(&id(1))), format!(".tmp-1-{}-2f", launch_name(&id(1))),
                format!(".tmp-01-{}-2", launch_name(&id(1))), format!(".tmp-1-{}", launch_name(&id(1))), "app-1.slab".into(), "base-1.side".into(),
                file_name(SlabKind::App, &id(0xb3), "slab").replace('b', "B").replace("slaB", "slab")];
            for name in &others { write(name, b"theirs"); }
            let last = of(21);
            assert!(put(&last, 2, true).is_some());
            for name in &others { std::fs::remove_file(dir.join(name)).unwrap(); }
            assert_eq!(files(), pairs(&[&next, &last, c, d]));
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// Another app launches by its record and the two slabs it names, whether their side files are
    /// there or not. Without a record, a slab needs its side file to stay.
    #[test]
    fn a_lost_side_file_takes_no_slab_that_a_launch_reads() {
        with_app(ARCHES[0], |plan| {
            let of = |seal, runtime| { let Plan { input, contract, .. } = plan(); Plan::new(input, Contract { app_seal: id(seal), runtime, ..contract }, 1).unwrap() };
            let runtime = plan().contract.runtime;
            // The apps 1 and 3 share a Base slab, and 2 has its own.
            let [mine, next, other, shared] = [of(10, runtime), of(20, runtime), of(11, id(77)), of(12, runtime)];
            let keys = |p: &Plan<'_>| KINDS.map(|kind| p.key(kind).unwrap());
            assert!(keys(&mine)[0] == keys(&shared)[0] && keys(&mine)[0] != keys(&other)[0]);
            let dir = std::env::temp_dir().join(format!("relax-slab-sides-{}-{:x}", std::process::id(), crate::pack::nonce()));
            let record = |p: &Plan<'_>| SlabLaunchHead { seal: p.contract.app_seal, image: id(9), keys: keys(p), files: [Id::ZERO; 2], statics_end: 0 }
                .encode([&[]; 13], &WireSha).unwrap();
            let put = |p: &Plan<'_>, app| store(p.build_for_store(1, Reuse::Neither).unwrap(), Some(record(p)), id(app), &dir, 1, || Ok(true)).unwrap().unwrap();
            let has = |p: &Plan<'_>, suffix| [(SlabKind::Base, 0), (SlabKind::App, 1)].map(|(kind, i)| dir.join(file_name(kind, &keys(p)[i], suffix)).exists());
            let lose = |p: &Plan<'_>, kind: SlabKind| std::fs::remove_file(dir.join(file_name(kind, &p.key(kind).unwrap(), "side"))).unwrap();

            // Each side file of a launch's slabs, and then both.
            for lost in [&[SlabKind::App][..], &[SlabKind::Base], &KINDS] {
                for (p, app) in [(&mine, 1), (&other, 2)] { put(p, app); }
                for &kind in lost { lose(&other, kind); }
                assert!(!put(&next, 1).reused);
                assert_eq!(has(&other, "slab"), [true; 2], "{lost:?}");
                assert_eq!(has(&other, "side"), KINDS.map(|kind| !lost.contains(&kind)), "{lost:?}");
                assert_eq!((has(&mine, "slab"), has(&next, "slab")), ([true, false], [true; 2]), "the app's own last slab goes");
                std::fs::remove_dir_all(&dir).unwrap();
            }

            // A Base slab that an App slab's side file names, with no record of a launch.
            put(&shared, 3);
            std::fs::remove_file(dir.join(launch_name(&id(3)))).unwrap();
            lose(&shared, SlabKind::Base);
            put(&other, 2);
            assert_eq!(has(&shared, "slab"), [true; 2]);

            // A record that is torn, or that names a slab which is gone, keeps nothing.
            for torn in [true, false] {
                put(&shared, 3);
                lose(&shared, SlabKind::App);
                if torn { std::fs::write(dir.join(launch_name(&id(3))), b"launch").unwrap(); }
                else { std::fs::remove_file(dir.join(slab_name(SlabKind::Base, &keys(&shared)[0]))).unwrap(); }
                std::fs::remove_file(dir.join(launch_name(&id(2)))).unwrap();
                assert!(!put(&other, 2).reused);
                assert_eq!((has(&shared, "slab"), has(&shared, "side")), ([false; 2], [false; 2]), "torn: {torn}");
            }
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// What is in use is not known while a launch record or a side file cannot be read: no slab goes.
    #[test]
    fn a_file_that_cannot_be_read_defers_the_cleanup() {
        with_app(ARCHES[0], |plan| {
            let next = { let Plan { input, contract, .. } = plan(); Plan::new(input, Contract { app_seal: id(20), ..contract }, 1).unwrap() };
            let [old, new] = [&plan(), &next].map(|p| p.key(SlabKind::App).unwrap());
            let dir = std::env::temp_dir().join(format!("relax-slab-unread-{}-{:x}", std::process::id(), crate::pack::nonce()));
            let put = |p: &Plan<'_>| assert!(!store(p.build_for_store(1, Reuse::Neither).unwrap(), None, id(1), &dir, 1, || Ok(true)).unwrap().unwrap().reused);
            let has = |key| dir.join(slab_name(SlabKind::App, key)).exists();
            for unread in [launch_name(&id(2)), file_name(SlabKind::App, &old, "side")] {
                put(&plan());
                // (the read of a folder fails)
                let _ = std::fs::remove_file(dir.join(&unread));
                std::fs::create_dir(dir.join(&unread)).unwrap();
                put(&next);
                assert!(has(&old) && has(&new), "{unread}");
                std::fs::remove_dir(dir.join(&unread)).unwrap();
                clean(&dir, &id(1), &new);
                assert!(!has(&old) && has(&new), "{unread}");
                std::fs::remove_dir_all(&dir).unwrap();
            }
        });
    }

    /// The app's own record names the slab that a build without a new record replaces.
    #[test]
    fn an_apps_own_record_keeps_no_replaced_slab() {
        with_app(ARCHES[0], |plan| {
            let next = { let Plan { input, contract, .. } = plan(); Plan::new(input, Contract { app_seal: id(20), ..contract }, 1).unwrap() };
            let old = plan();
            let keys = KINDS.map(|kind| old.key(kind).unwrap());
            let dir = std::env::temp_dir().join(format!("relax-slab-own-{}-{:x}", std::process::id(), crate::pack::nonce()));
            let record = SlabLaunchHead { seal: old.contract.app_seal, image: id(9), keys, files: [Id::ZERO; 2], statics_end: 0 }.encode([&[]; 13], &WireSha).unwrap();
            let put = |p: &Plan<'_>, record| store(p.build_for_store(1, Reuse::Neither).unwrap(), record, id(1), &dir, 1, || Ok(true)).unwrap().unwrap();
            put(&old, Some(record));
            put(&next, None);
            let has = [&keys[1], &next.key(SlabKind::App).unwrap()].map(|key| dir.join(slab_name(SlabKind::App, key)).exists());
            assert!(dir.join(launch_name(&id(1))).exists());
            assert_eq!(has, [false, true]);
            std::fs::remove_dir_all(&dir).unwrap();
        });
    }

    /// No digest covers a slab's code, so one that an earlier epoch wrote is never used: the first
    /// open of the pool in the next one drops them all, and the next build writes them again.
    #[test]
    fn a_power_loss_takes_every_slab_of_the_pool() {
        with_app(ARCHES[0], |plan| {
            let root = std::env::temp_dir().join(format!("relax-slab-power-{}-{:x}", std::process::id(), crate::pack::nonce()));
            pool_io::set_epoch(&root, Some(1));
            let open = || DesktopPool::open(&root, crate::cache::Mode::On).unwrap();
            let dir = open().layout().root().join(FOLDER);
            let put = || store(plan().build_for_store(1, Reuse::Neither).unwrap(), Some(b"launch".to_vec()), id(1), &dir, 1, || Ok(true)).unwrap().unwrap().reused;
            let files = || {
                let all = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|p| !p.ends_with(LOCK));
                all.map(|p| (std::fs::read(&p).unwrap(), p)).map(|(b, p)| (p, b)).collect::<BTreeMap<_, _>>()
            };
            assert!(!put());
            let whole = files();
            assert_eq!(whole.len(), 5);
            open();
            assert!(put(), "the same epoch keeps them");
            for (path, bytes) in &whole {
                for damaged in [None, Some(vec![0; bytes.len()]), Some(bytes[..bytes.len() / 2].to_vec())] {
                    match damaged { Some(b) => std::fs::write(path, b).unwrap(), None => std::fs::remove_file(path).unwrap() }
                    std::fs::write(root.join("epoch"), [0; 8]).unwrap();
                    open();
                    assert!(files().is_empty(), "{}", path.display());
                    assert!(!put());
                    assert_eq!(files(), whole);
                }
            }
            // Where the epoch is not known, no open keeps any.
            pool_io::set_epoch(&root, None);
            for _ in 0..2 {
                open();
                assert!(files().is_empty() && !put());
            }
            std::fs::remove_dir_all(&root).unwrap();
        });
    }

    /// Settling a pool removes the files a slab writer made, and no others: what else is in the folder
    /// stays, and a folder that is a link is refused with nothing touched behind it.
    #[test]
    fn clearing_the_slabs_leaves_what_is_not_theirs() {
        let base = std::env::temp_dir().join(format!("relax-slab-clear-{}-{:x}", std::process::id(), crate::pack::nonce()));
        let (root, outside) = (base.join("pool"), base.join("outside"));
        let open = |epoch| { pool_io::set_epoch(&root, Some(epoch)); DesktopPool::open(&root, crate::cache::Mode::On) };
        drop(open(1).unwrap());
        let dir = root.join(FOLDER);
        let ours = [launch_name(&id(1)), file_name(SlabKind::Base, &id(2), "slab"), file_name(SlabKind::App, &id(3), "side"),
            format!(".tmp-12-{}-34", file_name(SlabKind::App, &id(3), "slab"))];
        let others = ["notes.txt".to_string(), "launch-1".into(), "app-1.slab".into(), ".tmp-12-notes-34".into(), format!(".tmp-a-{}-34", launch_name(&id(1))),
            format!(".tmp-12-{}-x", launch_name(&id(1))), format!("{}.bak", launch_name(&id(1))),
            format!("folder/{}", launch_name(&id(1))), format!("{}/file", launch_name(&id(4)))];
        for name in ours.iter().chain(&others) {
            std::fs::create_dir_all(dir.join(name).parent().unwrap()).unwrap();
            std::fs::write(dir.join(name), name).unwrap();
        }
        drop(open(2).unwrap());
        for name in &ours { assert!(!dir.join(name).exists(), "{name} stayed"); }
        for name in &others { assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), *name); }
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(&dir).unwrap();
            crate::pack::ensure_private_dir(&outside).unwrap();
            std::fs::write(outside.join(&ours[0]), "theirs").unwrap();
            std::os::unix::fs::symlink(&outside, &dir).unwrap();
            assert!(open(3).is_err());
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1, "a lock was made there");
            assert_eq!(std::fs::read_to_string(outside.join(&ours[0])).unwrap(), "theirs");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The first writer of a pool's slabs and an open that clears them exclude each other, though
    /// neither found the folder.
    #[test]
    fn an_open_waits_for_the_first_writer_of_slabs() {
        let root = std::env::temp_dir().join(format!("relax-slab-first-{}-{:x}", std::process::id(), crate::pack::nonce()));
        pool_io::set_epoch(&root, None);
        let open = || DesktopPool::open(&root, crate::cache::Mode::On).unwrap();
        drop(open());
        let dir = root.join(FOLDER);
        std::fs::remove_dir_all(&dir).unwrap();
        let held = hold(&root).unwrap();
        let slab = dir.join(launch_name(&id(1)));
        std::fs::write(&slab, b"new").unwrap();
        std::thread::scope(|s| {
            let (tell, opened) = std::sync::mpsc::channel();
            s.spawn(move || { drop(open()); tell.send(()).unwrap(); });
            assert!(opened.recv_timeout(std::time::Duration::from_millis(50)).is_err() && slab.exists(), "it cleared a slab being written");
            drop(held);
            opened.recv().unwrap();
        });
        assert!(!slab.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The slabs of a real precompile, from the generation it published. They are derived data:
    /// without them, or with a damaged one, the pool gives the same files again.
    #[cfg(unix)]
    #[test]
    fn a_pool_gives_back_the_slabs_it_lost() {
        isolated_test!(a_pool_gives_back_the_slabs_it_lost);
        use relax_base::test_points;
        test_points::begin();
        let src = r#"#![no_std]
            static TABLE: [fn(u64) -> u64; 2] = [double, add];
            static mut CALLS: u64 = 3;
            #[inline(never)] fn double(x: u64) -> u64 { x * 2 }
            #[inline(never)] fn add(x: u64) -> u64 { unsafe { CALLS += x; CALLS } }
            #[inline(never)] fn pick(i: usize) -> fn(u64) -> u64 { TABLE[i & 1] }
            pub extern "C" fn main() -> u64 { pick(0)(20) + pick(1)(1) }
        "#;
        crate::cache::pool_runtime::with_precompiled_desktop(src, |_, boot| {
            let Some(tls) = crate::jit::cache_target::slab_tls() else { return };
            let pin = &*boot.lease;
            let root = crate::run::desktop_pool_root(&crate::dirs::workspace_dir(), false).unwrap();
            crate::store::desktop_pool(&root).unwrap().finish_slabs();
            assert_eq!(test_points::seen("slab-committed"), 1);
            let dir = std::env::temp_dir().join(format!("relax-slabs-{}-{:x}", std::process::id(), crate::pack::nonce()));
            let make = |workers| materialize(pin, pin, pin.selector().current, &boot.seal, &HashSet::default(), tls, &dir, workers, &NeverCancel).unwrap().unwrap();
            let files = || {
                let mut all: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|p| !p.ends_with(LOCK)).map(|p| (p.clone(), std::fs::read(p).unwrap())).collect();
                all.sort();
                all
            };
            let first = make(4);
            let whole = files();
            assert_eq!((first.reused, whole.len()), (false, 5));
            // Compare the publisher's committed handoff to an independent table rebuild.
            for (file, bytes) in &whole {
                assert_eq!(&std::fs::read(root.join(FOLDER).join(file.file_name().unwrap())).unwrap(), bytes);
            }
            assert!(first.slabs[1].functions >= 4 && first.slabs[1].excluded.is_empty(), "{first:?}");
            let again = make(4);
            assert_eq!((again.reused, format!("{:?}", again.slabs)), (true, format!("{:?}", first.slabs)));
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(!make(1).reused);
            assert_eq!(files(), whole);
            let links = || test_points::seen("slab-link-base");
            let before = links();
            for (file, _) in &whole {
                if !file.file_name().unwrap().to_str().unwrap().starts_with("base-") { std::fs::remove_file(file).unwrap(); }
            }
            assert!(!make(2).reused);
            assert_eq!(links(), before);
            assert_eq!(files(), whole);
            for (file, bytes) in &whole {
                if !file.file_name().unwrap().to_str().unwrap().starts_with("base-") { continue; }
                for missing in [true, false] {
                    let before = links();
                    if missing { std::fs::remove_file(file).unwrap(); }
                    else {
                        let mut damaged = bytes.clone();
                        damaged[0] ^= 1;
                        std::fs::write(file, damaged).unwrap();
                    }
                    assert!(!make(2).reused);
                    assert_eq!(links(), before + 1);
                    assert_eq!(files(), whole);
                }
            }
            let slab = &whole.iter().find(|(p, _)| p.to_str().unwrap().contains("app-") && p.extension().unwrap() == "slab").unwrap();
            std::fs::write(&slab.0, &slab.1[..slab.1.len() / 2]).unwrap();
            assert!(!make(2).reused);
            assert_eq!(files(), whole);
            std::fs::remove_file(dir.join(launch_name(&boot.seal.key.app_id_digest))).unwrap();
            assert!(!make(2).reused);
            assert_eq!(files(), whole);
            std::fs::remove_dir_all(&dir).unwrap();

            // From a pool whose epoch ends once the generation is pinned: the build holds the lock of the
            // slabs as it asks for the newest generation, and settling the pool would wait for that.
            pool_io::set_epoch(&root, Some(2));
            let pool = DesktopPool::open(&root, crate::cache::Mode::On).unwrap();
            fn build<R: PoolReader + Sync>(pool: &R, lease: &R::Lease, seal: &AppSeal, tls: HostTls, root: &Path) -> Result<Option<Report>, String> where R::Lease: Sync {
                materialize(pool, lease, lease.selector().current, seal, &HashSet::default(), tls, &root.join(FOLDER), 2, &NeverCancel)
            }
            let before = pool.pin_generation().unwrap().unwrap();
            // (a publisher asks its pool the same way)
            let publisher = crate::cache::pool_publish::PoolPublisher::new(DesktopPool::open(&root, crate::cache::Mode::On).unwrap());
            let published = publisher.pin_generation().unwrap().unwrap();
            for next in [Some(3), None] {
                pool_io::set_epoch(&root, next);
                for made in [build(&pool, &before, &boot.seal, tls, &root), build(&publisher, &published, &boot.seal, tls, &root)] {
                    assert!(made.is_err() && !root.join(FOLDER).join(launch_name(&boot.seal.key.app_id_digest)).exists());
                }
            }
            pool_io::set_epoch(&root, Some(3));
            assert!(!build(&publisher, &publisher.pin_generation().unwrap().unwrap(), &boot.seal, tls, &root).unwrap().unwrap().reused);
        });
    }

    #[test]
    fn private_placement_changes_base_member_key() {
        let data_id = pool_pack::digest(b"shared-rodata-constant");
        let digest = pool_pack::digest(b"constant-bytes");
        let mk_input = |private: bool| Input {
            functions: Vec::new(),
            bodies: Vec::new(),
            objects: vec![Object {
                record: DataRecord {
                    data_id,
                    kind: DataKind::Rodata,
                    align: 8,
                    size: 8,
                    init: &[1; 8],
                    syms: Table::new(&[]),
                    relocs: Table::new(&[]),
                    diag: DiagTail::EMPTY,
                },
                digest,
                immutable: true,
                private,
                kept: true,
                targets: Vec::new(),
            }],
            tls: Vec::new(),
            sites: Vec::new(),
            imports: Vec::new(),
            entry: None,
            ctors: Vec::new(),
        };
        let contract = Contract {
            arch: TargetArch::Arm64,
            unwind: aot_unwind::Arch::Arm64SysV,
            page_size: 4096,
            target: Id::ZERO,
            runtime: Id::ZERO,
            app_seal: Id::ZERO,
            tls_key: Key::Arm64ByteOffset(0),
            tls_fixed: 0,
        };
        let ro = Plan::new(mk_input(false), contract, 1).unwrap();
        let rw = Plan::new(mk_input(true), contract, 1).unwrap();
        assert_ne!(ro.members(SlabKind::Base), rw.members(SlabKind::Base));
    }
}
