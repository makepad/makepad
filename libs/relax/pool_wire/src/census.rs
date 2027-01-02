//! A size census of a code pool: where its bytes go and what its function bodies are, by app,
//! startup or cold, tier, Rust idiom, generic template and body size, and how many bodies two
//! slots could share. A read-only analysis for size work, never a loader.
//!
//! [`read_archive`] walks an `MKPJCP02` archive (the transport `makepad-os-core` writes and owns;
//! this reads its framing and checks its chunk checksums) into a [`Census`]; a pool directory
//! feeds its root, packs and image pages to the same calls. Packs come before the pages whose
//! slots select their records, as an archive orders them, so each function record is kept as an
//! [`FnSum`] by record id until [`Census::finish`] gives every app its selected bodies ([`Pool`]).
//!
//! Sizes are exact decoded bytes. A record's stored (compressed) bytes are its share of each
//! frame it spans, in proportion to its decoded bytes there. Frames decode without their digests
//! (an archive's chunk checksums cover them); image pages are walked by [`verify_image`], every
//! digest checked. Payload fingerprints are SHA-256, truncated to 128 bits, of what makes two
//! bodies interchangeable:
//! - `exact`: ABI flags, code alignment, frame size, entry and text offsets, code, unwind, the
//!   outlined part, relocations and the symbol table (what one shared body must match).
//! - `shape`: the same with each relocation's symbol renumbered by first use and the symbol
//!   digests left out (self references kept apart), so bodies differing only in their callees
//!   match: the upper bound of iterated safe ICF and shape-polymorphic lowering.

use crate::fast::FastStartupFn;
use crate::frame::{lz4_decode, PackLayout, PackSection, PackTables, RecordEntry, Sha256};
use crate::blocks::decode_blocks;
use crate::image::{verify_image, ColdDigest, FastDataMap, ImageHead, ImageLaunch, ImageSection, ImageSource, MetaBlock, Placement};
use crate::index::{require, PackEntry};
use crate::page::{Catalog, PageEntry, PageKind};
use crate::recipe::AppKey;
use crate::record::{BodyFeatureStamp, DiagEntry, DiagKind, FnName, FnRecord, RecordKind, StampedFnRecord, SELF_SYM};
use crate::{crc32_ieee, to_usize, Digest32, FileId16, GenTuple, NeverCancel, SectionEncoding, WireError, WireReader, WireReloc, WireWriter};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

mod names;
mod report;
#[cfg(test)]
mod tests;
pub mod v3;

pub use names::{bucket, category, crate_of, family, has_tag, tags, template, Category, Tag, BUCKETS};
pub use report::{render, Detail};

const ARCHIVE_MAGIC: [u8; 8] = *b"MKPJCP02";
const ARCHIVE_END: [u8; 8] = *b"MKPJCPZ2";
const ARCHIVE_VERSION: u32 = 2;
const ARCHIVE_HEAD: usize = 112;
const ARCHIVE_ENTRY: usize = 64;
const CHUNK_HEAD: usize = 8;
/// The diagnostic kinds a record's tail may hold ([`DiagKind`] numbers them from 1).
pub const DIAG_KINDS: usize = DiagKind::Lines as usize;

fn invalid(field: &'static str) -> WireError {
    WireError::Invalid { field }
}

fn to_u32(n: u64) -> Result<u32, WireError> {
    u32::try_from(n).map_err(|_| WireError::Overflow { field: "census size" })
}

/// SHA-256 in software, for the digests the census checks and the fingerprints it takes.
pub struct SoftSha;

impl Sha256 for SoftSha {
    fn sha256(&self, bytes: &[u8]) -> Digest32 {
        // Never cancelled, so never refused; a zero digest would only fail its comparison.
        crate::index::sha256(bytes, &NeverCancel).unwrap_or(Digest32::ZERO)
    }
}

fn fingerprint(bytes: &[u8]) -> u128 {
    short(&SoftSha.sha256(bytes))
}

fn short(d: &Digest32) -> u128 {
    let mut b = [0; 16];
    b.copy_from_slice(&d.0[..16]);
    u128::from_le_bytes(b)
}

/// A forward-only byte source.
pub trait Input {
    /// Fills `out` exactly or fails.
    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), WireError>;
}

impl Input for &[u8] {
    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), WireError> {
        let (now, rest) = self.split_at_checked(out.len()).ok_or(WireError::Truncated { at: 0, need: out.len() })?;
        out.copy_from_slice(now);
        *self = rest;
        Ok(())
    }
}

/// What an archive entry carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Root,
    Pack,
    /// Release qualifications.
    Meta,
    Page,
}

/// One row of an archive's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub kind: EntryKind,
    pub id: FileId16,
    pub len: u64,
}

/// Walks an `MKPJCP02` archive into `census`: the head and table checksums, each entry's chunks
/// and theirs, and the trailer's magic. Returns the table.
pub fn read_archive(input: &mut impl Input, census: &mut Census) -> Result<Vec<ArchiveEntry>, WireError> {
    let mut head = [0; ARCHIVE_HEAD];
    input.read_exact(&mut head)?;
    let mut r = WireReader::new(&head);
    let magic = r.array::<8>()?;
    if magic != ARCHIVE_MAGIC { return Err(WireError::BadMagic { found: magic }); }
    let version = r.u32()?;
    if version != ARCHIVE_VERSION { return Err(WireError::BadVersion { found: version }); }
    check_crc(&head[108..], &head[..108])?;
    r.zeros(4, "archive flags")?;
    let (count, _total, chunk) = (r.u64()?, r.u64()?, r.u64()?);
    let root = GenTuple { generation: r.u64()?, index_id: FileId16(r.array()?), root_len: r.u64()?, root_sha256: Digest32(r.array()?) };
    require(chunk.is_power_of_two() && (4 << 10..=16 << 20).contains(&chunk), "archive chunk")?;
    let rows = to_usize(count, "archive entries")?.checked_mul(ARCHIVE_ENTRY).ok_or(invalid("archive entries"))?;
    let mut table = alloc::vec![0; rows + 4];
    input.read_exact(&mut table)?;
    let (rows, crc) = table.split_at(rows);
    check_crc(crc, rows)?;
    let mut entries = Vec::new();
    for row in rows.as_chunks::<ARCHIVE_ENTRY>().0 {
        let mut r = WireReader::new(row);
        let kind = match r.u16()? {
            1 => EntryKind::Root,
            2 => EntryKind::Pack,
            3 => EntryKind::Meta,
            4 => EntryKind::Page,
            tag => return Err(WireError::UnknownTag { field: "archive entry", tag: tag.into() }),
        };
        r.zeros(6, "archive entry flags")?;
        entries.push(ArchiveEntry { kind, id: FileId16(r.array()?), len: r.u64()? });
    }
    let mut file = Vec::new();
    for e in &entries {
        file.clear();
        let len = to_usize(e.len, "entry length")?;
        file.try_reserve_exact(len).map_err(|_| WireError::NoRoom { at: 0, need: len })?;
        while file.len() < len {
            let mut h = [0; CHUNK_HEAD];
            input.read_exact(&mut h)?;
            let n = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize;
            require(n as u64 == ((len - file.len()) as u64).min(chunk), "chunk length")?;
            let at = file.len();
            file.resize(at + n, 0);
            input.read_exact(&mut file[at..])?;
            check_crc(&h[4..], &file[at..])?;
        }
        match e.kind {
            EntryKind::Root => census.root(&file, root)?,
            EntryKind::Pack => census.pack(e.id, &file)?,
            EntryKind::Page => census.page(e.id, &file)?,
            EntryKind::Meta => census.meta += e.len,
        }
    }
    let mut end = [0; 8 + Digest32::LEN];
    input.read_exact(&mut end)?;
    require(end[..8] == ARCHIVE_END, "archive trailer")?;
    Ok(entries)
}

fn check_crc(stored: &[u8], bytes: &[u8]) -> Result<(), WireError> {
    let stored = u32::from_le_bytes([stored[0], stored[1], stored[2], stored[3]]);
    let computed = crc32_ieee(bytes);
    if stored != computed { Err(WireError::BadChecksum { stored, computed }) } else { Ok(()) }
}

/// One function record, as much as the census reads of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FnSum {
    /// Into [`Pool::names`]: the record's name ([`DiagKind::FnName`], else [`DiagKind::Name`]), or
    /// for a record without one the name its first slot has in its page.
    pub name: u32,
    /// [`crate::TierRank`] as a number.
    pub rank: u8,
    pub code: u32,
    /// The host's and the outlined part's unwind trailers.
    pub unwind: u32,
    pub syms: u32,
    pub relocs: u32,
    /// The whole encoded record.
    pub record: u32,
    /// Bytes of each diagnostic kind (at `kind - 1`), entry heads included.
    pub diag: [u32; DIAG_KINDS],
    /// Stored bytes of every copy, each a prorated share of the frames it spans.
    pub stored: u64,
    /// How many packs hold the record.
    pub copies: u32,
    pub exact: u128,
    pub shape: u128,
    pub keys: RecordKeys,
}

/// What a function record holds beside its payload, each truncated or fingerprinted: what can
/// keep two records of one payload apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordKeys {
    pub code_key: u128,
    pub cert: u128,
    /// The tier verdict and the feature stamp.
    pub tier: u128,
    /// The whole diagnostic tail.
    pub diag: u128,
}

impl FnSum {
    /// The fixed part of a stamped function record: header, fields and feature stamp.
    pub const FIXED: u32 = (FnRecord::FIXED_LEN + BodyFeatureStamp::LEN) as u32;

    /// The record's fixed part: what is left after its tables, code and diagnostics.
    pub fn fixed(&self) -> u32 {
        let parts = self.code + self.unwind + self.syms * Digest32::LEN as u32 + self.relocs * WireReloc::LEN as u32
            + self.diag.iter().sum::<u32>();
        self.record.saturating_sub(parts)
    }
}

/// The `exact` and `shape` fingerprints of a body (see the module docs), using `w` as scratch.
pub fn payload_fingerprints(body: &FnRecord<'_>, w: &mut Vec<u8>) -> Result<(u128, u128), WireError> {
    w.clear();
    w.put(b"census-shape\0")?;
    w.put_u32(body.abi_flags)?;
    w.put_u16(body.code_align)?;
    w.put_u32(body.frame_size)?;
    w.put_u64(body.entry_off)?;
    w.put_u64(body.text_len)?;
    for part in [body.code, body.unwind] {
        w.put_u64(part.len() as u64)?;
        w.put(part)?;
    }
    match body.part {
        Some(p) => {
            w.put_u64(p.offset)?;
            w.put_u64(p.unwind.len() as u64)?;
            w.put(p.unwind)?;
        }
        None => w.put_u64(u64::MAX)?,
    }
    // Symbols by first use, so callee digests and their sorted order drop out.
    const SELF: u32 = u32::MAX - 1;
    let mut order: Vec<u32> = Vec::new();
    w.put_u64(body.relocs.len() as u64)?;
    for r in body.relocs.iter() {
        let local = match body.syms.get(r.local as usize) {
            None => r.local,
            Some(sym) if sym == SELF_SYM => SELF,
            Some(_) => match order.iter().position(|&l| l == r.local) {
                Some(n) => n as u32,
                None => {
                    order.push(r.local);
                    order.len() as u32 - 1
                }
            },
        };
        WireReloc { local, ..r }.encode(w)?;
    }
    let shape = fingerprint(w);
    w.clear();
    w.put(b"census-exact\0")?;
    w.put(&shape.to_le_bytes())?;
    w.put_u64(body.syms.len() as u64)?;
    for s in body.syms.iter() {
        w.put(&s.0)?;
    }
    for r in body.relocs.iter() {
        w.put_u32(r.local)?;
    }
    Ok((fingerprint(w), shape))
}

/// One pack's bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PackSum {
    /// A sealed startup pack: its records are compact startup bodies.
    pub startup: bool,
    pub file_len: u64,
    /// Every frame's stored bytes; the rest of the file is its head and tables.
    pub stored: u64,
    /// The record stream, decoded.
    pub raw: u64,
    pub records: u64,
    pub fn_bytes: u64,
    pub data_records: u64,
    pub data_bytes: u64,
    pub data_stored: u64,
    /// The line tables' section, stored, and the bytes of its strings, records' and sharers' tables.
    pub lines_stored: u64,
    pub lines: [u64; 3],
}

/// A physical slot of an app: the record it selects, its symbol and whether it is a startup winner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub slot: u32,
    /// For a shared slot, the record of the function it shares.
    pub object: Digest32,
    /// The slot's symbol, truncated: one function's identity across apps.
    pub sym: u128,
    /// Its family and certificate in this app, truncated. A shared record holds the other function's.
    pub family: u128,
    pub cert: u128,
    pub startup: bool,
}

/// One app's image page, as the census reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct App {
    /// The crate of the app's `main`, else the first bytes of its app id digest.
    pub label: String,
    pub key: Option<AppKey>,
    pub page_len: u64,
    /// Stored bytes of each image section, in file order.
    pub sections: Vec<(ImageSection, u64)>,
    /// The page's packs in order; a sealed startup pack is the first.
    pub packs: Vec<FileId16>,
    pub sealed: bool,
    pub total_syms: u32,
    pub aliases: u32,
    /// Slots whose record is stored under another function's identity.
    pub shared: u32,
    pub unselected: u32,
    pub data_items: u64,
    pub data_bytes: u64,
    /// Slots with a body, in slot order.
    pub slots: Vec<Slot>,
    /// What the startup rows place in the startup pack: encoded bodies, code and unwind.
    pub startup_raw: u64,
    pub startup_code: u64,
    pub startup_unwind: u64,
}

/// Collects a pool's files; [`Census::finish`] joins them.
#[derive(Default)]
pub struct Census {
    root: Vec<u8>,
    tuple: Option<GenTuple>,
    pack_rows: BTreeMap<FileId16, PackEntry>,
    pages: BTreeMap<FileId16, PageEntry>,
    packs: BTreeMap<FileId16, PackSum>,
    bodies: Bodies,
    /// Each cold pack's frame starts, and its function records by stream offset.
    places: BTreeMap<FileId16, (Vec<u64>, Vec<(u64, Digest32)>)>,
    apps: Vec<App>,
    /// Archive bytes outside the pool's files (release qualifications).
    pub meta: u64,
}

impl Census {
    pub fn new() -> Self {
        Self::default()
    }

    /// The schema-2 root (catalog) `tuple` names. It comes first.
    pub fn root(&mut self, bytes: &[u8], tuple: GenTuple) -> Result<(), WireError> {
        require(self.tuple.is_none(), "census root")?;
        let catalog = Catalog::decode(bytes, tuple, &SoftSha)?;
        for i in 0..catalog.pack_count() {
            let p = catalog.pack(i)?;
            self.pack_rows.insert(p.pack_id, p);
        }
        for page in catalog.pages() {
            let page = page?;
            require(page.kind == PageKind::Image, "census image page")?;
            self.pages.insert(page.file, page);
        }
        self.root = bytes.into();
        self.tuple = Some(tuple);
        Ok(())
    }

    /// The packs the root names, in id order.
    pub fn pack_ids(&self) -> impl Iterator<Item = FileId16> + '_ {
        self.pack_rows.keys().copied()
    }

    /// The image pages the root names, in id order.
    pub fn page_ids(&self) -> impl Iterator<Item = FileId16> + '_ {
        self.pages.keys().copied()
    }

    /// A pack the root names: every record in it.
    pub fn pack(&mut self, id: FileId16, file: &[u8]) -> Result<(), WireError> {
        let row = *self.pack_rows.get(&id).ok_or(invalid("pack the root does not name"))?;
        require(row.file_len == file.len() as u64 && !self.packs.contains_key(&id), "census pack")?;
        let layout = PackLayout::parse(file.get(..PackLayout::HEAD_LEN).ok_or(invalid("pack head"))?, file.len() as u64)?;
        let (start, end) = layout.tables_range();
        let tables = PackTables::parse(&layout, &file[to_usize(start, "pack tables")?..to_usize(end, "pack tables")?], &SoftSha)?;
        let mut sum = PackSum { startup: row.pack_flags == PackEntry::STARTUP, file_len: file.len() as u64, raw: tables.raw_len(),
            ..PackSum::default() };
        let row = layout.row(PackSection::Lines);
        let lines = layout.lines(&file[to_usize(row.offset, "line section")?..to_usize(row.stored_end()?, "line section")?], &SoftSha)?;
        (sum.lines_stored, sum.lines) = (row.stored_len, lines.sizes());
        // Each frame's place in the stream, for each record's share of the stored bytes.
        let mut spans = Vec::with_capacity(tables.frame_count() as usize);
        let mut at = 0u64;
        for f in tables.frames() {
            spans.push((at, f.raw_len, f.stored_len));
            at += f.raw_len;
            sum.stored += f.stored_len;
        }
        // The stream from `base`, compacted once the records before `used` fill half of it.
        let mut stream: Vec<u8> = Vec::new();
        let (mut base, mut used) = (0u64, 0usize);
        let mut records = tables.records().peekable();
        let mut places = Vec::new();
        for f in tables.frames() {
            let s = to_usize(f.stored_off, "frame")?;
            let stored = file.get(s..s + to_usize(f.stored_len, "frame")?).ok_or(invalid("frame placement"))?;
            let from = stream.len();
            stream.resize(from + to_usize(f.raw_len, "frame")?, 0);
            let out = &mut stream[from..];
            match f.encoding {
                SectionEncoding::Raw => out.copy_from_slice(stored),
                SectionEncoding::Lz4Block => {
                    let dict = f.dict_id.map(|d| tables.dict(d).map(|d| d.bytes).ok_or(invalid("frame dictionary"))).transpose()?;
                    lz4_decode(stored, dict.unwrap_or(&[]), out)?;
                }
            }
            while let Some(r) = records.peek().copied() {
                if r.stream_off + r.len > base + stream.len() as u64 { break; }
                let off = to_usize(r.stream_off - base, "record")?;
                let bytes = stream.get(off..off + to_usize(r.len, "record")?).ok_or(invalid("record span"))?;
                let share = stored_share(&spans, r.stream_off, r.len);
                sum.records += 1;
                if sum.startup {
                    // Compact startup bodies: their slots' cold records are what the census reads.
                } else if r.kind == RecordKind::Data {
                    sum.data_records += 1;
                    sum.data_bytes += r.len;
                    sum.data_stored += share;
                } else {
                    sum.fn_bytes += r.len;
                    places.push((r.stream_off, r.id));
                    self.bodies.add(&r, bytes, share)?;
                }
                used = off + bytes.len();
                records.next();
            }
            if used > stream.len() / 2 {
                stream.drain(..used);
                base += used as u64;
                used = 0;
            }
        }
        require(records.next().is_none(), "records past the stream")?;
        self.places.insert(id, (spans.iter().map(|s| s.0).collect(), places));
        self.packs.insert(id, sum);
        Ok(())
    }

    /// An image page the root names: its slots, startup rows and sections. After its packs.
    pub fn page(&mut self, id: FileId16, file: &[u8]) -> Result<(), WireError> {
        let entry = *self.pages.get(&id).ok_or(invalid("page the root does not name"))?;
        let head = ImageHead::open(file.get(..crate::image::HEAD_LEN).ok_or(invalid("image head"))?, &entry, &SoftSha)?;
        let mut walk = Walk { file, packs: Vec::new(), slots: Vec::new(), shared: Vec::new(), names: Vec::new(), data_items: 0, data_bytes: 0 };
        let report = verify_image(&head, &mut walk, &SoftSha, &NeverCancel)?;
        let section = |s: ImageSection| {
            let r = head.range(s);
            file.get(to_usize(r.start, "image section")?..to_usize(r.end, "image section")?).ok_or(invalid("image section"))
        };
        let mut app = App {
            key: Some(entry.key),
            page_len: file.len() as u64,
            sections: ImageSection::ORDER.iter().map(|&s| (s, head.row(s).stored_len)).collect(),
            sealed: walk.packs.first().is_some_and(|p| p.pack_flags == PackEntry::STARTUP),
            packs: walk.packs.iter().map(|p| p.pack_id).collect(),
            total_syms: report.total_syms,
            aliases: report.aliases,
            shared: report.shared,
            unselected: report.unselected,
            data_items: walk.data_items,
            data_bytes: walk.data_bytes,
            ..App::default()
        };
        for p in &app.packs {
            require(self.packs.contains_key(p), "page before its packs")?;
        }
        for &(slot, p) in &walk.shared {
            let pack = walk.packs.get(p.pack_idx as usize).ok_or(invalid("shared record pack"))?;
            let (starts, records) = self.places.get(&pack.pack_id).ok_or(invalid("shared record pack"))?;
            let at = starts.get(p.frame_id as usize).ok_or(invalid("shared record frame"))? + u64::from(p.raw_off);
            let i = records.binary_search_by_key(&at, |r| r.0).map_err(|_| invalid("shared record"))?;
            walk.slots.push(Slot { slot, object: records[i].1, sym: 0, family: 0, cert: 0, startup: false });
        }
        // One cold placement per slot with a body; a sealed image adds each startup copy in pack 0.
        walk.slots.sort_unstable_by_key(|s| s.slot);
        walk.slots.dedup_by_key(|s| s.slot);
        let rows = section(ImageSection::FastStartupFns)?;
        let mut startup = Vec::with_capacity(rows.len() / FastStartupFn::LEN);
        for row in rows.as_chunks::<{ FastStartupFn::LEN }>().0 {
            let row = FastStartupFn::decode(row)?;
            app.startup_raw += row.raw_len;
            app.startup_code += u64::from(row.code_len);
            app.startup_unwind += u64::from(row.unwind_len);
            startup.push(row.slot_id);
        }
        startup.sort_unstable();
        let digests = section(ImageSection::FastColdDigests)?;
        let names = decode_blocks(section(ImageSection::FastNames)?)?;
        for s in &mut walk.slots {
            s.startup = startup.binary_search(&s.slot).is_ok();
            let at = s.slot as usize * ColdDigest::LEN;
            let row = ColdDigest::decode(digests.get(at..at + ColdDigest::LEN).ok_or(invalid("cold digest row"))?)?;
            (s.sym, s.family, s.cert) = (short(&row.sym), short(&row.family), short(&row.cert_digest));
            if walk.shared.binary_search_by_key(&s.slot, |r| r.0).is_ok() { continue; }
            require(row.object_id == s.object, "cold digest object")?;
            let (off, len) = *walk.names.get(s.slot as usize).ok_or(invalid("slot name"))?;
            let name = names.get(to_usize(off, "slot name")?..).and_then(|n| n.get(..len as usize)).ok_or(invalid("slot name"))?;
            self.bodies.name(&s.object, core::str::from_utf8(name).map_err(|_| invalid("slot name"))?)?;
        }
        app.slots = walk.slots;
        let launch = ImageLaunch::decode(section(ImageSection::FastLaunch)?)?;
        let main = launch.roots.get(1).ok();
        app.label = main
            .and_then(|m| app.slots.iter().find(|s| s.slot == m))
            .and_then(|s| self.bodies.fns.get(&s.object))
            .and_then(|f| self.bodies.names.get(f.name as usize))
            .map(|n| String::from(crate_of(n)))
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| hex(&entry.key.app_id_digest.0[..4]));
        self.apps.push(app);
        Ok(())
    }

    /// The census: every app with its selected bodies. Every file the root names was read.
    pub fn finish(self) -> Result<Pool, WireError> {
        require(self.tuple.is_some() && self.apps.len() == self.pages.len() && self.packs.len() == self.pack_rows.len(), "census files")?;
        let mut fns = Vec::with_capacity(self.bodies.fns.len());
        let mut index = BTreeMap::new();
        for (id, f) in self.bodies.fns {
            index.insert(id, fns.len() as u32);
            fns.push(f);
        }
        let mut apps = Vec::with_capacity(self.apps.len());
        for mut app in self.apps {
            let mut selected = Vec::with_capacity(app.slots.len());
            for s in &app.slots {
                let fn_index = *index.get(&s.object).ok_or(invalid("slot record missing from its packs"))?;
                selected.push(Selected { fn_index, sym: s.sym, family: s.family, cert: s.cert, startup: s.startup });
            }
            app.slots = Vec::new();
            apps.push(AppPool { app, selected });
        }
        apps.sort_by(|a, b| a.app.label.cmp(&b.app.label));
        Ok(Pool { root_len: self.root.len() as u64, meta: self.meta, packs: self.packs, names: self.bodies.names, fns, apps })
    }
}

/// The distinct function records of the cold packs, by record id, and their interned names.
#[derive(Default)]
struct Bodies {
    fns: BTreeMap<Digest32, FnSum>,
    names: Vec<String>,
    name_ids: BTreeMap<String, u32>,
    scratch: Vec<u8>,
}

impl Bodies {
    fn intern(&mut self, name: &str) -> Result<u32, WireError> {
        if let Some(&id) = self.name_ids.get(name) { return Ok(id); }
        let id = to_u32(self.names.len() as u64)?;
        self.names.push(name.into());
        self.name_ids.insert(name.into(), id);
        Ok(id)
    }

    /// Names record `id` as its slot's page does, unless the record or an earlier slot named it.
    fn name(&mut self, id: &Digest32, name: &str) -> Result<(), WireError> {
        let Some(f) = self.fns.get(id) else { return Ok(()) };
        if self.names.get(f.name as usize).is_some_and(|n| !n.is_empty()) { return Ok(()); }
        let name = self.intern(name)?;
        if let Some(f) = self.fns.get_mut(id) { f.name = name; }
        Ok(())
    }

    /// Function record `r` (its encoded `bytes`), `stored` its share of the pack's frames.
    fn add(&mut self, r: &RecordEntry, bytes: &[u8], stored: u64) -> Result<(), WireError> {
        if let Some(sum) = self.fns.get_mut(&r.id) {
            sum.copies += 1;
            sum.stored += stored;
            return Ok(());
        }
        let (body, stamp) = match bytes.get(2..4).map(|b| u16::from_le_bytes([b[0], b[1]])) {
            Some(StampedFnRecord::SCHEMA) => {
                let r = StampedFnRecord::decode_hot(bytes)?;
                (r.body, Some(r.stamp))
            }
            _ => (FnRecord::decode_hot(bytes)?, None),
        };
        let mut sum = FnSum {
            rank: body.verdict.rank.to_u8(),
            code: to_u32(body.code.len() as u64)?,
            unwind: to_u32((body.unwind.len() + body.part.map_or(0, |p| p.unwind.len())) as u64)?,
            syms: to_u32(body.syms.len() as u64)?,
            relocs: to_u32(body.relocs.len() as u64)?,
            record: to_u32(r.len)?,
            stored,
            copies: 1,
            ..FnSum::default()
        };
        // The tail ends the record: entries of kind u16, length u64 and bytes.
        let tail = to_usize(body.diag.wire_len()?, "diag tail")?;
        let tail = bytes.get(bytes.len() - tail..).ok_or(invalid("diag tail"))?;
        let mut t = WireReader::new(tail);
        let (mut name, mut plain) = ("", "");
        while t.remaining() > 0 {
            let kind = DiagKind::from_u16(t.u16()?)?;
            let len = to_usize(t.u64()?, "diag entry")?;
            let entry = t.take(len)?;
            sum.diag[kind as usize - 1] += to_u32((DiagEntry::HEAD_LEN + len) as u64)?;
            match kind {
                DiagKind::FnName => name = FnName::decode(entry)?.0,
                DiagKind::Name => plain = core::str::from_utf8(entry).map_err(|_| invalid("diag name"))?,
                _ => {}
            }
        }
        let name = if name.is_empty() { plain } else { name };
        sum.name = self.intern(name)?;
        let w = &mut self.scratch;
        w.clear();
        body.verdict.encode(w)?;
        if let Some(stamp) = stamp { stamp.encode(w)?; }
        sum.keys = RecordKeys { code_key: short(&body.fn_code_key), cert: short(&body.cert_digest), tier: fingerprint(w), diag: fingerprint(tail) };
        (sum.exact, sum.shape) = payload_fingerprints(&body, w)?;
        self.fns.insert(r.id, sum);
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    use core::fmt::Write;
    let mut s = String::new();
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// The stored bytes of stream span `[off, off + len)`: its share of each frame it overlaps.
fn stored_share(spans: &[(u64, u64, u64)], off: u64, len: u64) -> u64 {
    let end = off + len;
    let first = spans.partition_point(|&(start, raw, _)| start + raw <= off);
    let mut share = 0u128;
    for &(start, raw, stored) in &spans[first..] {
        if start >= end { break; }
        let overlap = end.min(start + raw) - off.max(start);
        share += u128::from(overlap) * u128::from(stored) / u128::from(raw.max(1));
    }
    share as u64
}

/// Collects one page's placements as [`verify_image`] walks it.
struct Walk<'a> {
    file: &'a [u8],
    packs: Vec<PackEntry>,
    slots: Vec<Slot>,
    /// Shared slots and their records' places, in slot order.
    shared: Vec<(u32, Placement)>,
    /// Every slot's span in FastNames.
    names: Vec<(u64, u32)>,
    data_items: u64,
    data_bytes: u64,
}

impl ImageSource for Walk<'_> {
    type Error = WireError;

    fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<(), WireError> {
        let s = to_usize(offset, "image read")?;
        out.copy_from_slice(self.file.get(s..s + out.len()).ok_or(invalid("image read"))?);
        Ok(())
    }

    fn decoded(&mut self, section: ImageSection, _: u32, bytes: &[u8]) -> Result<(), WireError> {
        if section == ImageSection::FastColdMeta {
            self.names.extend(MetaBlock::new(bytes)?.rows().map(|m| (m.name_off, m.name_len)));
        }
        Ok(())
    }

    fn packs(&mut self, packs: &[PackEntry], _: &[Digest32]) -> Result<(), WireError> {
        self.packs = packs.into();
        Ok(())
    }

    fn function(&mut self, slot: u32, _: &Placement, object_id: &Digest32) -> Result<(), WireError> {
        self.slots.push(Slot { slot, object: *object_id, sym: 0, family: 0, cert: 0, startup: false });
        Ok(())
    }

    fn shared(&mut self, slot: u32, place: &Placement, _: &Digest32) -> Result<(), WireError> {
        self.shared.push((slot, *place));
        Ok(())
    }

    fn data(&mut self, item: &FastDataMap) -> Result<(), WireError> {
        self.data_items += 1;
        self.data_bytes += item.size;
        Ok(())
    }
}

/// A body an app selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selected {
    /// Into [`Pool::fns`].
    pub fn_index: u32,
    /// The slot's symbol, family and certificate, truncated.
    pub sym: u128,
    pub family: u128,
    pub cert: u128,
    pub startup: bool,
}

/// An app and its selected bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPool {
    pub app: App,
    pub selected: Vec<Selected>,
}

/// A joined census: packs, distinct function records, apps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool {
    pub root_len: u64,
    pub meta: u64,
    pub packs: BTreeMap<FileId16, PackSum>,
    pub names: Vec<String>,
    pub fns: Vec<FnSum>,
    /// By label.
    pub apps: Vec<AppPool>,
}

impl Pool {
    pub fn name(&self, f: &FnSum) -> &str {
        self.names.get(f.name as usize).map_or("", |n| n)
    }
}

/// The short name of a tier's stored byte (`TierRank::to_u8`).
pub fn tier_label(rank: u8) -> &'static str {
    match rank {
        0 => "base",
        1 => "O1",
        2 => "O2",
        3 => "O3",
        5 => "O3 full",
        _ => "O3+PGO",
    }
}
