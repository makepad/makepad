//! MKPIDX01 schema 2: an index in two levels. The root is a catalog: every pack a page reads, and
//! one row per page. A page is one app under one seal: the tables of the one-file index
//! ([`crate::index`]) with a single app in them, in a file of its own. A launch reads the catalog
//! and its own page, whatever else the store holds, and a publication writes one page and the
//! catalog.
//!
//! Each stored byte is hashed once on the way in. The selector's digest covers the catalog, a
//! catalog row's digest covers its page's head (header, generation and features, directory), and
//! each directory row's digest covers that section as stored. A reader that did not write the
//! store checks the tables too ([`Index::check`]).

use crate::index::{require, Index, PackEntry, Section, SECTIONS};
use crate::recipe::{AppKey, AppSeal};
use crate::{checked_mul, checked_range, frame, read_dir, to_usize, Cancel, Digest32, FileHeader, FileId16, GenTuple, PoolFeatureFlags, SectionDirRow,
    SectionEncoding, SelectorV2, WireError, WireReader, WireWriter, MAGIC_INDEX};
use crate::frame::Sha256;
use core::cmp::Ordering;
use core::ops::Range;

pub const PAGED_SCHEMA: u16 = 2;
const CATALOG: u16 = 1;
const APP_PAGE: u16 = 2;
/// Past the common header: the generation, then the required and the optional features.
const DIR_OFF: u64 = FileHeader::LEN as u64 + 24;

/// Catalog tags are independent of app-page tags and fixed by schema 2.
const PACKS: u16 = Section::Packs as u16;
const PAGES: u16 = 12;
const REFS: u16 = PAGES + 1;
const BASES: u16 = REFS + 1;

/// The schema an index root states; None: too short to state one.
pub fn index_schema(root: &[u8]) -> Option<u16> {
    Some(u16::from_le_bytes(*root.get(8..10)?.first_chunk()?))
}

/// The digest a catalog names a seal by.
pub fn seal_digest(seal: &AppSeal, sha: &dyn Sha256) -> Result<Digest32, WireError> {
    let mut bytes = [0; AppSeal::LEN];
    let mut w = crate::SliceWriter::new(&mut bytes);
    seal.encode(&mut w)?;
    w.finish()?;
    Ok(sha.sha256(&bytes))
}

/// What a page holds of its app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u64)]
pub enum PageKind {
    /// a launch of one source: its recipe and what that links
    Image = 1,
    /// the app's builds by their keys, whatever source each was made from (its live table)
    Store,
}

/// A catalog row: one page of an app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageEntry {
    pub key: AppKey,
    pub kind: PageKind,
    /// An image: [`seal_digest`] of the seal its recipe holds. A store: the digest of what all its
    /// keys take for granted.
    pub seal: Digest32,
    /// The generation that wrote the page. An app's pages of a kind are in the catalog newest first.
    pub written: u64,
    pub file: FileId16,
    pub file_len: u64,
    /// The digest of the page file's head.
    pub head_sha256: Digest32,
    /// The page's packs: this span of the catalog's references.
    pub first_ref: u64,
    pub ref_count: u64,
}

impl PageEntry {
    pub const LEN: usize = 5 * Digest32::LEN + 56;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.key.encode(w)?;
        w.put_u64(self.kind as u64)?;
        w.put(&self.seal.0)?;
        w.put_u64(self.written)?;
        w.put(&self.file.0)?;
        w.put_u64(self.file_len)?;
        w.put(&self.head_sha256.0)?;
        w.put_u64(self.first_ref)?;
        w.put_u64(self.ref_count)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let page = Self {
            key: AppKey::decode(r)?,
            kind: match r.u64()? {
                1 => PageKind::Image, 2 => PageKind::Store,
                tag => return Err(WireError::UnknownTag { field: "page kind", tag }),
            },
            seal: Digest32(r.array()?), written: r.u64()?, file: FileId16(r.array()?), file_len: r.u64()?,
            head_sha256: Digest32(r.array()?), first_ref: r.u64()?, ref_count: r.u64()?,
        };
        require(!page.file.is_zero() && !page.seal.is_zero() && page.written > 0 && page.file_len > DIR_OFF, "page entry")?;
        Ok(page)
    }
}

/// `rows`: [`PackEntry`] rows by pack id. `refs`: LE u32 positions in them. `pages`: [`PageEntry`]
/// rows by key and kind, newest first, each naming the next span of `refs`.
pub fn encode_catalog(generation: u64, rows: &[u8], pages: &[u8], refs: &[u8], w: &mut impl WireWriter) -> Result<(), WireError> {
    encode_catalog_with_bases(generation, rows, pages, refs, &[], w)
}

/// Desktop storage can encode an image against one immutable index. The
/// catalog pins that file even after its original launch leaves history.
/// An absent column is the ordinary standalone catalog.
pub fn encode_catalog_with_bases(generation: u64, rows: &[u8], pages: &[u8], refs: &[u8], bases: &[u8],
    w: &mut impl WireWriter) -> Result<(), WireError> {
    require(bases.is_empty() || bases.len() == pages.len() / PageEntry::LEN * FileId16::LEN, "page bases")?;
    let all = [(PACKS, rows, PackEntry::LEN), (PAGES, pages, PageEntry::LEN), (REFS, refs, 4), (BASES, bases, FileId16::LEN)];
    let used = || all.iter().filter(|(_, bytes, _)| !bytes.is_empty());
    let stored = used().try_fold(0u64, |n, (_, bytes, width)| {
        require(bytes.len() % width == 0, "catalog rows")?;
        checked_range(n, bytes.len() as u64, u64::MAX, "catalog size")
    })?;
    let mut offset = head(CATALOG, generation, used().count() as u64, stored, PoolFeatureFlags::NONE, PoolFeatureFlags::NONE, w)?;
    for &(section, bytes, width) in used() {
        let len = bytes.len() as u64;
        // (the selector's digest covers the whole file)
        SectionDirRow { section, encoding: SectionEncoding::Raw as u16, flags: 0, offset, stored_len: len, raw_len: len,
            count: (bytes.len() / width) as u64, sha256: Digest32::ZERO }.encode(w)?;
        offset += len;
    }
    for (_, bytes, _) in used() { w.put(bytes)?; }
    Ok(())
}

/// The header and the fields before the directory; where the sections start.
fn head(kind: u16, generation: u64, dir_count: u64, stored: u64, required: PoolFeatureFlags, offered: PoolFeatureFlags, w: &mut impl WireWriter) -> Result<u64, WireError> {
    require(generation > 0, "generation")?;
    let dir = checked_mul(dir_count, SectionDirRow::LEN as u64, "index directory")?;
    let start = checked_range(DIR_OFF, dir, u64::MAX, "index directory")?;
    let file_len = checked_range(start, stored, u64::MAX, "index size")?;
    FileHeader { magic: MAGIC_INDEX, schema: PAGED_SCHEMA, kind, flags: 0, file_len, dir_off: DIR_OFF, dir_count }.encode(w)?;
    w.put_u64(generation)?;
    w.put_u64(required.0)?;
    w.put_u64(offered.0)?;
    Ok(start)
}

/// The checked header: it, the generation and the features.
fn parse_head(bytes: &[u8], kind: u16, len: u64) -> Result<(FileHeader, u64, PoolFeatureFlags), WireError> {
    let h = FileHeader::parse(bytes, MAGIC_INDEX, PAGED_SCHEMA, 0, len)?;
    require(h.kind == kind && h.dir_off == DIR_OFF, "index header")?;
    let mut r = WireReader::new(&bytes[FileHeader::LEN..]);
    let generation = r.u64()?;
    let required = PoolFeatureFlags(r.u64()?);
    // A changed physical layout must be required. Older pages may offer unknown optional bits.
    let supported = if kind == APP_PAGE && required.contains(PoolFeatureFlags::FAST_LINK) {
        PoolFeatureFlags(PoolFeatureFlags::FAST_LINK.0 | PoolFeatureFlags::SETTLED.0 | (required.0 & PoolFeatureFlags::PROJECTED.0))
    } else { PoolFeatureFlags::SUPPORTED };
    let features = PoolFeatureFlags::negotiate(required, PoolFeatureFlags(r.u64()?), supported)?;
    Ok((h, generation, features))
}

fn span<'a>(bytes: &'a [u8], off: u64, len: u64) -> Result<&'a [u8], WireError> {
    let end = checked_range(off, len, bytes.len() as u64, "index span")?;
    Ok(&bytes[to_usize(off, "index offset")?..to_usize(end, "index end")?])
}

/// A checked root.
#[derive(Clone, Copy)]
pub struct Catalog<'a> {
    packs: &'a [u8],
    pages: &'a [u8],
    refs: &'a [u8],
    bases: &'a [u8],
}

impl<'a> Catalog<'a> {
    pub fn decode(bytes: &'a [u8], tuple: GenTuple, sha: &dyn Sha256) -> Result<Self, WireError> {
        SelectorV2::new(tuple, None)?;
        require(bytes.len() as u64 == tuple.root_len, "root length")?;
        require(sha.sha256(bytes) == tuple.root_sha256, "root sha256")?;
        let (header, generation, _) = parse_head(bytes, CATALOG, tuple.root_len)?;
        require(generation == tuple.generation, "index generation")?;
        let mut c = Self { packs: &[], pages: &[], refs: &[], bases: &[] };
        let mut end = header.dir_end()?;
        let mut prev = 0;
        read_dir(&header, span(bytes, DIR_OFF, end - DIR_OFF)?, 0, |_, row| {
            let stored = span(bytes, row.offset, row.stored_len)?;
            let (table, width) = match row.section {
                PACKS => (&mut c.packs, PackEntry::LEN),
                PAGES => (&mut c.pages, PageEntry::LEN),
                REFS => (&mut c.refs, 4),
                BASES => (&mut c.bases, FileId16::LEN),
                tag => return Err(WireError::UnknownTag { field: "catalog section", tag: tag.into() }),
            };
            require(row.section > prev && row.offset == end && row.encoding == SectionEncoding::Raw as u16, "catalog layout")?;
            require(row.count > 0 && checked_mul(row.count, width as u64, "catalog rows")? == row.stored_len, "catalog rows")?;
            *table = stored;
            (prev, end) = (row.section, row.stored_end()?);
            Ok(())
        })?;
        require(end == tuple.root_len, "unclaimed index bytes")?;
        require(c.bases.is_empty() || c.bases.len() / FileId16::LEN == c.pages.len() / PageEntry::LEN, "page bases")?;
        let mut last = None;
        for i in 0..c.pack_count() {
            let id = c.pack(i)?.pack_id;
            require(last.is_none_or(|l| l < id), "duplicate or unordered pack")?;
            last = Some(id);
        }
        let (mut last, mut refs): (Option<PageEntry>, u64) = (None, 0);
        for i in 0..c.page_count() {
            let page = c.page(i)?;
            // (one page of a kind per app and publication, so they are in the order of their age)
            require(last.is_none_or(|l| (l.key, l.kind).cmp(&(page.key, page.kind)).then(page.written.cmp(&l.written)) == Ordering::Less),
                "duplicate or unordered page")?;
            require(page.written <= tuple.generation && page.first_ref == refs, "page layout")?;
            refs = checked_range(refs, page.ref_count, (c.refs.len() / 4) as u64, "page packs")?;
            c.page_packs(&page).try_for_each(|p| p.map(|_| ()))?;
            last = Some(page);
        }
        require(refs == (c.refs.len() / 4) as u64, "unclaimed page packs")?;
        Ok(c)
    }

    pub fn pack_count(&self) -> u64 { (self.packs.len() / PackEntry::LEN) as u64 }

    pub fn pack(&self, i: u64) -> Result<PackEntry, WireError> {
        PackEntry::decode(&mut WireReader::new(span(self.packs, checked_mul(i, PackEntry::LEN as u64, "row offset")?, PackEntry::LEN as u64)?))
    }

    /// The backing index, if the image at this ordinal shares storage.
    pub fn page_base(&self, i: u64) -> Result<Option<FileId16>, WireError> {
        require(i < self.page_count(), "page ordinal")?;
        if self.bases.is_empty() { return Ok(None); }
        let base = FileId16(self.bases.as_chunks::<16>().0[i as usize]);
        Ok((!base.is_zero()).then_some(base))
    }

    pub fn page_count(&self) -> u64 { (self.pages.len() / PageEntry::LEN) as u64 }

    pub fn page(&self, i: u64) -> Result<PageEntry, WireError> {
        PageEntry::decode(&mut WireReader::new(span(self.pages, checked_mul(i, PageEntry::LEN as u64, "row offset")?, PageEntry::LEN as u64)?))
    }

    pub fn pages(&self) -> impl Iterator<Item = Result<PageEntry, WireError>> + '_ {
        (0..self.page_count()).map(|i| self.page(i))
    }

    /// The pages of `key` of one kind, newest first.
    pub fn pages_of(&self, key: AppKey, kind: PageKind) -> Result<impl Iterator<Item = Result<PageEntry, WireError>> + '_, WireError> {
        let (mut lo, mut hi) = (0, self.page_count());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let at = self.page(mid)?;
            if (at.key, at.kind) < (key, kind) { lo = mid + 1; } else { hi = mid; }
        }
        Ok((lo..self.page_count()).map(|i| self.page(i)).take_while(move |p| p.as_ref().map_or(true, |p| (p.key, p.kind) == (key, kind))))
    }

    pub fn page_packs(&self, page: &PageEntry) -> impl Iterator<Item = Result<PackEntry, WireError>> + '_ {
        let refs = checked_mul(page.first_ref, 4, "page packs").and_then(|at| span(self.refs, at, checked_mul(page.ref_count, 4, "page packs")?));
        let (refs, bad) = match refs { Ok(r) => (r, None), Err(e) => (&[][..], Some(Err(e))) };
        bad.into_iter().chain(refs.chunks_exact(4).map(|r| self.pack(u32::from_le_bytes([r[0], r[1], r[2], r[3]]).into())))
    }
}

/// A section as its page stores it.
#[derive(Clone, Copy, Debug)]
pub struct StoredSection<'a> {
    pub section: Section,
    pub encoding: SectionEncoding,
    pub raw_len: u64,
    pub bytes: &'a [u8],
}

/// Independent VM pages on both 4 KiB and 16 KiB hosts.
pub const FAST_ALIGN: u64 = 16 << 10;
pub const MAX_PAGE_HEAD: usize = DIR_OFF as usize + (SECTIONS - 1) * SectionDirRow::LEN;

fn page_order(section: Section, fast: bool, encoding: SectionEncoding) -> Result<usize, WireError> {
    use Section::*;
    if !fast {
        require(section < FastLaunch, "missing fast link feature")?;
        return Ok(section as usize);
    }
    let order = match section {
        FastLaunch => 1, FastStartupFns => 2, FastDataPlan => 3, FastBindings => 4, Packs => 5,
        FastColdIndex => 6, FastNames => 7, ColdHydration => 8,
        FastMetadata => FastMetadata as usize,
        other => other as usize + 7,
    };
    let raw = order < 8;
    require(raw == (encoding == SectionEncoding::Raw), "fast page encoding")?;
    Ok(order)
}

fn check_projection(has: impl Fn(Section) -> bool) -> Result<(), WireError> {
    use Section::*;
    require([FastColdIndex, FastNames, ColdHydration, Apps, Recipes, Packs, Symbols].into_iter().all(&has)
        && ![Functions, Bindings, Identities].into_iter().any(has), "projected tables")
}

// A file fault can bring in a cluster larger than a VM page even with
// random-access advice. Separate the last hot cluster from the first cold
// block. Legacy LZ4 tables can share pages with each other.
fn page_offset(fast: bool, prev: usize, order: usize, end: u64) -> Result<u64, WireError> {
    if !fast { return Ok(end); }
    let block = crate::fast::BLOCK_SIZE as u64;
    if prev <= 5 && order > 5 {
        let start = crate::align_up(end, block, "fast boundary")?;
        return checked_range(start, block, u64::MAX, "fast boundary");
    }
    if order > 8 { return Ok(end); }
    crate::align_up(end, FAST_ALIGN, "fast section")
}

/// Physical order and nonoverlapping file ranges of one application page.
/// The producer can fill and authenticate the sections independently and
/// emit the directory once all digests are available.
pub struct PageLayout<'a> {
    ordered: [Option<&'a StoredSection<'a>>; SECTIONS],
    offsets: [u64; SECTIONS],
    count: usize,
    features: PoolFeatureFlags,
    offered: PoolFeatureFlags,
    end: u64,
}

pub fn page_layout<'a>(sections: &'a [StoredSection<'a>]) -> Result<PageLayout<'a>, WireError> {
    let fast = sections.iter().any(|s| s.section >= Section::FastLaunch);
    let mut ordered = [None; SECTIONS];
    let mut prev = 0;
    for s in sections {
        let order = page_order(s.section, fast, s.encoding)?;
        require((fast || order > prev) && ordered[order].is_none() && !s.bytes.is_empty() && s.raw_len > 0
            && s.raw_len % s.section.width() as u64 == 0, "index page")?;
        s.encoding.check_lengths(s.raw_len, s.bytes.len() as u64)?;
        ordered[order] = Some(s);
        prev = order;
    }
    let features = if fast {
        require(ordered[1].is_some() && ordered[4].is_some(), "fast launch tables")?;
        if ordered[Section::FastMetadata as usize].is_some() {
            check_projection(|section| sections.iter().any(|s| s.section == section))?;
            PoolFeatureFlags(PoolFeatureFlags::FAST_LINK.0 | PoolFeatureFlags::PROJECTED.0)
        } else { PoolFeatureFlags::FAST_LINK }
    } else { PoolFeatureFlags::NONE };
    let start = DIR_OFF + sections.len() as u64 * SectionDirRow::LEN as u64;
    let mut end = start;
    let mut offsets = [0; SECTIONS];
    let mut prev = 0;
    for ((order, s), off) in ordered.iter().enumerate().filter_map(|(i, s)| s.map(|s| (i, s))).zip(&mut offsets) {
        *off = page_offset(fast, prev, order, end)?;
        prev = order;
        end = checked_range(*off, s.bytes.len() as u64, u64::MAX, "index size")?;
    }
    Ok(PageLayout { ordered, offsets, count: sections.len(), features, offered: PoolFeatureFlags::NONE, end })
}

impl<'a> PageLayout<'a> {
    /// States features that a reader may ignore.
    pub fn offering(self, offered: PoolFeatureFlags) -> Self { Self { offered, ..self } }

    pub fn file_len(&self) -> u64 { self.end }
    pub fn head_len(&self) -> usize { DIR_OFF as usize + self.count * SectionDirRow::LEN }

    pub fn sections(&self) -> impl Iterator<Item = (u64, &'a StoredSection<'a>)> + '_ {
        self.offsets.iter().copied().zip(self.ordered.iter().flatten().copied())
    }

    /// The digest is SHA-256 of exactly the supplied stored bytes, padding excluded.
    pub fn encode_head(&self, generation: u64, mut digest: impl FnMut(&StoredSection<'_>) -> Digest32,
        w: &mut impl WireWriter) -> Result<(), WireError> {
        head(APP_PAGE, generation, self.count as u64, self.end - self.head_len() as u64, self.features, self.offered, w)?;
        for (offset, s) in self.sections() {
            SectionDirRow { section: s.section as u16, encoding: s.encoding as u16, flags: 0, offset, stored_len: s.bytes.len() as u64,
                raw_len: s.raw_len, count: s.raw_len / s.section.width() as u64, sha256: digest(s) }.encode(w)?;
        }
        Ok(())
    }
}

/// A page file of one app. FAST_LINK sections may arrive in logical order:
/// the directory and payloads are emitted in physical launch order.
pub fn encode_page(generation: u64, sections: &[StoredSection<'_>], sha: &dyn Sha256, w: &mut impl WireWriter) -> Result<(), WireError> {
    let layout = page_layout(sections)?;
    layout.encode_head(generation, |s| sha.sha256(s.bytes), w)?;
    let mut at = layout.head_len() as u64;
    for (offset, s) in layout.sections() {
        w.put_zeros((offset - at) as usize)?;
        w.put(s.bytes)?;
        at = offset + s.bytes.len() as u64;
    }
    Ok(())
}

/// The length of a page file's head.
pub fn page_head_len(file: &[u8]) -> Result<usize, WireError> {
    to_usize(FileHeader::decode(&mut WireReader::new(file))?.dir_end()?, "page head")
}

/// Where a page's tables are: each in the page file, or in the buffer its compressed ones were
/// decoded to.
#[derive(Clone, Debug)]
pub struct PageTables {
    dir: [Option<SectionDirRow>; SECTIONS],
    features: PoolFeatureFlags,
}

impl PageTables {
    /// `file`, the page `entry` names: its head, and where each section is.
    pub fn open(file: &[u8], entry: &PageEntry, sha: &dyn Sha256) -> Result<Self, WireError> {
        require(file.len() as u64 == entry.file_len, "page entry")?;
        Self::open_head(file, entry, sha)
    }

    /// The caller checks the file length. Only the authenticated prefix is needed.
    pub fn open_head(file: &[u8], entry: &PageEntry, sha: &dyn Sha256) -> Result<Self, WireError> {
        let (header, generation, features) = parse_head(file, APP_PAGE, entry.file_len)?;
        let fast = features.contains(PoolFeatureFlags::FAST_LINK);
        require(!fast || entry.kind == PageKind::Image, "fast page kind")?;
        let mut end = header.dir_end()?;
        require(end <= MAX_PAGE_HEAD as u64 && generation == entry.written, "page entry")?;
        require(sha.sha256(span(file, 0, end)?) == entry.head_sha256, "page sha256")?;
        let mut dir = [None; SECTIONS];
        let mut prev = 0;
        read_dir(&header, span(file, DIR_OFF, end - DIR_OFF)?, 0, |_, row| {
            let section = Section::decode(row.section)?;
            let order = page_order(section, fast, SectionEncoding::from_u16(row.encoding)?)?;
            let offset = page_offset(fast, prev, order, end)?;
            require(order > prev && row.offset == offset, "page layout")?;
            require(row.count > 0 && checked_mul(row.count, section.width() as u64, "page size")? == row.raw_len, "page count")?;
            (prev, end) = (order, row.stored_end()?);
            dir[section as usize] = Some(*row);
            Ok(())
        })?;
        require(end == entry.file_len, "unclaimed index bytes")?;
        require(!fast || (dir[Section::FastLaunch as usize].is_some() && dir[Section::FastBindings as usize].is_some()), "fast launch tables")?;
        let projected = features.contains(PoolFeatureFlags::PROJECTED);
        require(projected == dir[Section::FastMetadata as usize].is_some(), "projection feature")?;
        if projected { check_projection(|section| dir[section as usize].is_some())?; }
        Ok(Self { dir, features })
    }

    pub fn features(&self) -> PoolFeatureFlags { self.features }

    pub fn row(&self, section: Section) -> Option<SectionDirRow> { self.dir[section as usize] }

    const PROJECTION: Range<usize> = Section::FastLaunch as usize..Section::ColdHydration as usize;

    /// Raw launch sections a merger authenticates but does not keep.
    pub fn projection_rows(&self) -> impl Iterator<Item = &SectionDirRow> {
        self.dir[Self::PROJECTION].iter().flatten()
    }

    /// Canonical tables, including any deferred hydration data.
    pub fn index_rows(&self) -> impl Iterator<Item = &SectionDirRow> {
        self.dir[..Self::PROJECTION.start].iter().chain(&self.dir[Self::PROJECTION.end..]).flatten()
    }

    /// Assemble just the original index tables from independently authenticated views.
    pub fn cold_index<'a, E: From<WireError>>(&self, mut load: impl FnMut(Section) -> Result<&'a [u8], E>) -> Result<Index<'a>, E> {
        let mut sections: [&[u8]; SECTIONS] = [&[]; SECTIONS];
        for row in self.index_rows() {
            let section = Section::decode(row.section)?;
            let bytes = load(section)?;
            require(bytes.len() as u64 == row.raw_len, "index section length")?;
            sections[row.section as usize] = bytes;
        }
        Ok(Index::over(sections, self.features))
    }

    fn compressed(row: &SectionDirRow) -> bool { row.encoding == SectionEncoding::Lz4Block as u16 }

    /// The buffer [`PageTables::load`] fills.
    pub fn decoded_len(&self) -> Result<usize, WireError> {
        let len = self.dir.iter().flatten().filter(|r| Self::compressed(r)).try_fold(0, |n, r| checked_range(n, r.raw_len, u64::MAX, "page size"))?;
        to_usize(len, "page size")
    }

    /// Authenticate a stored section before interpreting it or allocating its decode buffer.
    pub fn verify_section(row: &SectionDirRow, stored: &[u8], sha: &dyn Sha256) -> Result<(), WireError> {
        require(stored.len() as u64 == row.stored_len && sha.sha256(stored) == row.sha256, "section sha256")
    }

    /// The stored sections of `file`, each with its room in `decoded`, by section. They share
    /// nothing, so a caller with threads can load them at once.
    pub fn stored<'p>(&self, file: &'p [u8], decoded: &'p mut [u8]) -> Result<[Option<StoredPart<'p>>; SECTIONS], WireError> {
        let mut parts = [const { None }; SECTIONS];
        let mut rest = decoded;
        for (part, row) in parts.iter_mut().zip(&self.dir) {
            let Some(row) = row else { continue };
            let need = if Self::compressed(row) { to_usize(row.raw_len, "page size")? } else { 0 };
            let (out, after) = rest.split_at_mut_checked(need).ok_or(WireError::NoRoom { at: 0, need })?;
            *part = Some(StoredPart { row: *row, stored: span(file, row.offset, row.stored_len)?, out });
            rest = after;
        }
        require(rest.is_empty(), "decoded page length")?;
        Ok(parts)
    }

    /// Checks every section's bytes and decodes the compressed ones into `decoded`.
    pub fn load(&self, file: &[u8], decoded: &mut [u8], sha: &dyn Sha256, cancel: &dyn Cancel) -> Result<(), WireError> {
        for part in self.stored(file, decoded)?.into_iter().flatten() {
            crate::index::check_cancel(cancel)?;
            part.load(sha)?;
        }
        Ok(())
    }

    /// The app's index over the page's file and the buffer `load` filled.
    pub fn index<'a>(&self, file: &'a [u8], decoded: &'a [u8]) -> Result<Index<'a>, WireError> {
        self.index_with(|row| span(file, row.offset, row.stored_len), decoded)
    }

    /// Where `load` decodes each compressed section in its buffer, by section; None for a
    /// section stored as is (or absent).
    pub fn decoded_spans(&self) -> Result<[Option<Range<u64>>; SECTIONS], WireError> {
        let mut spans = [const { None }; SECTIONS];
        let mut at = 0;
        for (out, row) in spans.iter_mut().zip(&self.dir) {
            let Some(row) = row.as_ref().filter(|row| Self::compressed(row)) else { continue };
            let end = checked_range(at, row.raw_len, u64::MAX, "page size")?;
            *out = Some(at..end);
            at = end;
        }
        Ok(spans)
    }

    /// The app's index over sections held apart from their file: `raw` gives each one stored as
    /// is, and `decoded` holds the compressed ones as `load` lays them out.
    pub fn index_with<'a>(&self, mut raw: impl FnMut(&SectionDirRow) -> Result<&'a [u8], WireError>, decoded: &'a [u8])
        -> Result<Index<'a>, WireError> {
        let mut sections: [&[u8]; SECTIONS] = [&[]; SECTIONS];
        for ((out, row), at) in sections.iter_mut().zip(&self.dir).zip(self.decoded_spans()?) {
            let Some(row) = row else { continue };
            *out = match at {
                Some(Range { start, end }) => {
                    checked_range(start, end - start, decoded.len() as u64, "decoded page")?;
                    span(decoded, start, end - start)?
                }
                None => {
                    let bytes = raw(row)?;
                    require(bytes.len() as u64 == row.stored_len, "page section")?;
                    bytes
                }
            };
        }
        Ok(Index::over(sections, self.features))
    }
}

/// One stored section of a page file, and the room it is decoded to if it is compressed.
pub struct StoredPart<'p> {
    row: SectionDirRow,
    stored: &'p [u8],
    out: &'p mut [u8],
}

impl StoredPart<'_> {
    pub fn stored_len(&self) -> usize { self.stored.len() }

    /// Checks the stored bytes, then decodes them.
    pub fn load(self, sha: &dyn Sha256) -> Result<(), WireError> {
        PageTables::verify_section(&self.row, self.stored, sha)?;
        if PageTables::compressed(&self.row) { frame::lz4_decode(self.stored, &[], self.out)?; }
        Ok(())
    }
}

/// An opt-in file kind. Its parent authenticates just the head, which in
/// turn authenticates each independently stored run of complete rows.
/// Existing catalog and page readers reject these kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum BlockFile { Catalog = 3, App = 4 }

/// A pack in a block directory. Keep the whole-file hash for recovery and
/// compaction, and bind the pack's frame table to the trusted page head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockPack {
    pub entry: PackEntry,
    pub head_sha256: Digest32,
}

impl BlockPack {
    pub const LEN: usize = PackEntry::LEN + Digest32::LEN;

    pub fn encode(&self, w: &mut impl WireWriter) -> Result<(), WireError> {
        self.entry.encode(w)?;
        w.put(&self.head_sha256.0)
    }

    pub fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        let entry = PackEntry::decode(r)?;
        let head_sha256 = Digest32(r.array()?);
        require(entry.file_len >= frame::PackLayout::HEAD_LEN as u64 && !head_sha256.is_zero(), "block pack")?;
        Ok(Self { entry, head_sha256 })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BlockTable {
    /// Packs use BlockPack rows in both kinds of file.
    Index(Section),
    Pages,
    Refs,
}

impl BlockTable {
    fn tag(self) -> u16 {
        match self { Self::Index(s) => s as u16, Self::Pages => PAGES, Self::Refs => REFS }
    }

    fn decode(kind: BlockFile, tag: u16) -> Result<Self, WireError> {
        match (kind, tag) {
            (BlockFile::Catalog, PACKS) => Ok(Self::Index(Section::Packs)),
            (BlockFile::Catalog, PAGES) => Ok(Self::Pages),
            (BlockFile::Catalog, REFS) => Ok(Self::Refs),
            (BlockFile::App, _) if tag < Section::FastLaunch as u16 => Ok(Self::Index(Section::decode(tag)?)),
            _ => Err(WireError::UnknownTag { field: "block table", tag: tag.into() }),
        }
    }

    pub fn width(self) -> usize {
        match self {
            Self::Index(Section::Packs) => BlockPack::LEN,
            Self::Index(s) => s.width(),
            Self::Pages => PageEntry::LEN,
            Self::Refs => 4,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StoredBlock<'a> {
    pub table: BlockTable,
    pub encoding: SectionEncoding,
    pub raw_len: u64,
    pub bytes: &'a [u8],
}

fn block_count(table: BlockTable, encoding: SectionEncoding, raw: u64, stored: u64) -> Result<u64, WireError> {
    let width = table.width() as u64;
    require(raw != 0 && raw % width == 0, "block rows")?;
    match encoding {
        SectionEncoding::Raw => require(raw == stored, "raw block length")?,
        SectionEncoding::Lz4Block => require(stored < raw && raw <= checked_mul(stored, frame::LZ4_MAX_EXPANSION, "block size")?, "lz4 block length")?,
    }
    Ok(raw / width)
}

/// Split on row boundaries. Repeated tags continue the previous block's
/// ordinals. Positions are derived from counts, never supplied twice.
pub fn encode_blocks(kind: BlockFile, generation: u64, blocks: &[StoredBlock<'_>], sha: &dyn Sha256, w: &mut impl WireWriter) -> Result<(), WireError> {
    let mut prev = 0;
    let mut size = 0;
    for b in blocks {
        let tag = b.table.tag();
        require(tag >= prev && BlockTable::decode(kind, tag)? == b.table, "block order")?;
        prev = tag;
        size = checked_range(size, b.bytes.len() as u64, u64::MAX, "block file length")?;
    }
    let mut offset = head(kind as u16, generation, blocks.len() as u64, size, PoolFeatureFlags::NONE, PoolFeatureFlags::NONE, w)?;
    for b in blocks {
        let stored_len = b.bytes.len() as u64;
        let count = block_count(b.table, b.encoding, b.raw_len, stored_len)?;
        SectionDirRow { section: b.table.tag(), encoding: b.encoding as u16, flags: 0, offset, stored_len, raw_len: b.raw_len,
            count, sha256: sha.sha256(b.bytes) }.encode(w)?;
        offset = checked_range(offset, stored_len, u64::MAX, "block offset")?;
    }
    for b in blocks { w.put(b.bytes)?; }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageBlock {
    pub table: BlockTable,
    pub first: u64,
    row: SectionDirRow,
}

impl PageBlock {
    pub fn count(&self) -> u64 { self.row.count }
    pub fn offset(&self) -> u64 { self.row.offset }
    pub fn stored_len(&self) -> u64 { self.row.stored_len }
    pub fn raw_len(&self) -> u64 { self.row.raw_len }

    pub fn decode(&self, stored: &[u8], sha: &dyn Sha256, out: &mut [u8]) -> Result<(), WireError> {
        require(stored.len() as u64 == self.stored_len() && out.len() as u64 == self.raw_len(), "block length")?;
        require(sha.sha256(stored) == self.row.sha256, "block sha256")?;
        match SectionEncoding::from_u16(self.row.encoding)? {
            SectionEncoding::Raw => out.copy_from_slice(stored),
            SectionEncoding::Lz4Block => frame::lz4_decode(stored, &[], out)?,
        }
        Ok(())
    }
}

/// Check the entire directory without touching a payload. Retain the
/// resulting blocks only on success. A lookup can then binary-search by
/// (table, first) and issue just the reads intersecting the requested rows.
pub fn read_blocks(kind: BlockFile, generation: u64, file_len: u64, head_sha256: Digest32, head: &[u8], sha: &dyn Sha256,
    mut visit: impl FnMut(PageBlock) -> Result<(), WireError>) -> Result<(), WireError> {
    let (header, written, _) = parse_head(head, kind as u16, file_len)?;
    let mut end = header.dir_end()?;
    require(generation > 0 && written == generation && end == head.len() as u64, "block head")?;
    require(sha.sha256(head) == head_sha256, "block head sha256")?;
    let (mut prev, mut first) = (0, 0);
    read_dir(&header, span(head, DIR_OFF, end - DIR_OFF)?, 0, |_, row| {
        let table = BlockTable::decode(kind, row.section)?;
        require(row.section >= prev && row.offset == end, "block layout")?;
        let count = block_count(table, SectionEncoding::from_u16(row.encoding)?, row.raw_len, row.stored_len)?;
        require(count == row.count, "block count")?;
        if prev != row.section { first = 0; }
        visit(PageBlock { table, first, row: *row })?;
        first = checked_range(first, count, u64::MAX, "block ordinals")?;
        (prev, end) = (row.section, row.stored_end()?);
        Ok(())
    })?;
    require(end == file_len, "unclaimed block bytes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{sha256, DataEntry, DataKind, LiveKind, LiveRow};
    use crate::FrameLocator;
    use crate::index::tests::{id, recipe, Fixture};
    use crate::NeverCancel;
    use alloc::{vec, vec::Vec};
    use core::cell::Cell;

    fn sha(bytes: &[u8]) -> Digest32 { sha256(bytes, &NeverCancel).unwrap() }

    const ORDER: [Section; 8] = [Section::Packs, Section::Functions, Section::Data, Section::Bindings, Section::Symbols, Section::Identities,
        Section::Apps, Section::Recipes];

    /// The fixture's one-file index as a page: its file and catalog row. Every other section is
    /// compressed, those that LZ4 makes larger too.
    fn page(root: &Index<'_>, written: u64, file: u8) -> (Vec<u8>, PageEntry) {
        let stored: Vec<(Section, SectionEncoding, u64, Vec<u8>)> = ORDER.into_iter().filter(|s| !root.bytes(*s).is_empty()).enumerate().map(|(i, s)| {
            let raw = root.bytes(s);
            if i % 2 == 0 { return (s, SectionEncoding::Raw, raw.len() as u64, raw.to_vec()); }
            let mut out = Vec::new();
            frame::lz4_encode(raw, &[], &mut out).unwrap();
            (s, SectionEncoding::Lz4Block, raw.len() as u64, out)
        }).collect();
        let sections: Vec<_> = stored.iter().map(|(section, encoding, raw_len, bytes)| StoredSection { section: *section, encoding: *encoding, raw_len: *raw_len, bytes }).collect();
        let mut bytes = Vec::new();
        encode_page(written, &sections, &sha, &mut bytes).unwrap();
        let head = page_head_len(&bytes).unwrap();
        let seal = recipe().seal;
        let entry = PageEntry { key: seal.key, kind: PageKind::Image, seal: seal_digest(&seal, &sha).unwrap(), written, file: FileId16([file; 16]), file_len: bytes.len() as u64,
            head_sha256: sha(&bytes[..head]), first_ref: 0, ref_count: 1 };
        (bytes, entry)
    }

    fn open<'a>(file: &'a [u8], entry: &PageEntry, decoded: &'a mut Vec<u8>) -> Result<Index<'a>, WireError> {
        let tables = PageTables::open(file, entry, &sha)?;
        decoded.resize(tables.decoded_len()?, 0);
        tables.load(file, decoded, &sha, &NeverCancel)?;
        tables.index(file, decoded)
    }

    fn rows<T>(all: &[T], mut put: impl FnMut(&T, &mut Vec<u8>)) -> Vec<u8> {
        let mut out = Vec::new();
        for row in all { put(row, &mut out); }
        out
    }

    fn catalog(generation: u64, packs: &[PackEntry], pages: &[PageEntry], refs: &[u32]) -> (Vec<u8>, GenTuple) {
        let mut bytes = Vec::new();
        encode_catalog(generation, &rows(packs, |p, w| p.encode(w).unwrap()), &rows(pages, |p, w| p.encode(w).unwrap()),
            &rows(refs, |r, w| w.put_u32(*r).unwrap()), &mut bytes).unwrap();
        let tuple = GenTuple { generation, index_id: FileId16([9; 16]), root_len: bytes.len() as u64, root_sha256: sha(&bytes) };
        (bytes, tuple)
    }

    /// A page holds the same tables as the one-file index, whatever its sections' encoding, and
    /// each of its bytes is hashed once on the way in.
    #[test]
    fn page_holds_its_apps_tables_and_hashes_each_byte_once() {
        let pool = Fixture::new().pool(recipe());
        let root = pool.decode().unwrap();
        let (file, entry) = page(&root, 7, 3);
        let hashed = Cell::new(0);
        let counted = |b: &[u8]| { hashed.set(hashed.get() + b.len()); sha(b) };
        let tables = PageTables::open(&file, &entry, &counted).unwrap();
        let mut decoded = vec![0; tables.decoded_len().unwrap()];
        assert!(!decoded.is_empty());
        tables.load(&file, &mut decoded, &counted, &NeverCancel).unwrap();
        assert_eq!(hashed.get(), file.len());
        let index = tables.index(&file, &decoded).unwrap();
        index.check(&sha, &NeverCancel).unwrap();
        for s in ORDER { assert_eq!(index.bytes(s), root.bytes(s), "{s:?}"); }
        let app = index.app(recipe().seal.key).unwrap();
        assert_eq!(index.recipe(&app).unwrap().seal, recipe().seal);
        for slot in 0..app.binding_count { assert_eq!(index.binding(&app, slot), root.binding(&app, slot)); }
    }

    /// A store page's rows are found by key, each with what it needs, and a reader that did not
    /// write them refuses rows out of order, of no record, or that need what no row of theirs can.
    #[test]
    fn live_rows_are_found_by_key_with_what_they_need() {
        let row = |key: u128, record: u32, kind, first_ref: u32, ref_count: u32| LiveRow { key, record, kind, tier: 2, age: 9, first_ref, ref_count };
        use LiveKind::*;
        let good = vec![row(3, 0, Data, 0, 0), row(5, 1, Ledger, 0, 0), row(u128::MAX - 1, 2, Code, 0, 2), row(u128::MAX - 1, 3, Code, 2, 1)];
        let refs = vec![0u32, 1, 0];
        let data: Vec<DataEntry> = (1..5).map(|n| DataEntry { data_id: id(n), locator: FrameLocator { pack_id: FileId16([1; 16]), frame_id: 0, raw_offset: 0, raw_len: 8 },
            size: 8, align: 1, kind: DataKind::Immutable }).collect();
        let pack = PackEntry { pack_id: FileId16([1; 16]), file_len: 4096, sha256: id(8), pack_flags: 0 };
        let check = |live: &[LiveRow], refs: &[u32], see: &dyn Fn(&Index<'_>)| {
            let tables = [(Section::Packs, rows(&[pack], |p, w| p.encode(w).unwrap())), (Section::Data, rows(&data, |d, w| d.encode(w).unwrap())),
                (Section::Live, rows(live, |r, w| r.encode(w).unwrap())), (Section::LiveRefs, rows(refs, |r, w| w.put_u32(*r).unwrap()))];
            let stored: Vec<_> = tables.iter().map(|(section, b)| StoredSection { section: *section, encoding: SectionEncoding::Raw, raw_len: b.len() as u64, bytes: b }).collect();
            let mut file = Vec::new();
            encode_page(4, &stored, &sha, &mut file).unwrap();
            let head = sha(&file[..page_head_len(&file).unwrap()]);
            let entry = PageEntry { key: recipe().seal.key, kind: PageKind::Store, seal: id(1), written: 4, file: FileId16([6; 16]), file_len: file.len() as u64,
                head_sha256: head, first_ref: 0, ref_count: 1 };
            let mut decoded = Vec::new();
            let index = open(&file, &entry, &mut decoded).unwrap();
            see(&index);
            index.check(&sha, &NeverCancel)
        };
        check(&good, &refs, &|index| {
            assert_eq!([0, 3, 4, 5, 6, u128::MAX - 1, u128::MAX].map(|k| index.live_at(k).unwrap()), [0, 0, 1, 1, 2, 2, 4]);
            for (i, row) in good.iter().enumerate() { assert_eq!(index.live(i as u64).unwrap(), *row); }
            assert_eq!(index.live_refs(&good[2]).unwrap().collect::<Vec<_>>(), [0, 1]);
        }).unwrap();
        // Spread as hashes are, and all in one corner of their range.
        for shift in [64, 0, 100] {
            let mut keys: Vec<u128> = (1..2000u128).map(|n| (n * n * 0x9e37_79b9 % 0xfff_ffff) << shift).collect();
            keys.sort_unstable();
            let many: Vec<LiveRow> = keys.iter().map(|&key| row(key, 0, Data, 0, 0)).collect();
            let _ = check(&many, &[0], &|index| for key in keys.iter().flat_map(|&k| [k, k + 1]).chain([0, u128::MAX]) {
                assert_eq!(index.live_at(key).unwrap(), keys.partition_point(|&k| k < key) as u64);
            });
        }
        let edited = |f: &dyn Fn(&mut Vec<LiveRow>)| { let mut rows = good.clone(); f(&mut rows); rows };
        for (bad, refs) in [(edited(&|r| r.swap(0, 1)), &refs[..]), (edited(&|r| r[3].record = 2), &refs[..]), (edited(&|r| r[3].record = 4), &refs[..]),
            (edited(&|r| r[3].first_ref = 1), &refs[..]), (edited(&|r| r[3].ref_count = 2), &refs[..]), (good.clone(), &[0, 1][..]), (good.clone(), &[0, 1, 4][..]),
            (good.clone(), &[0, 1, 2][..]), (edited(&|r| r[3].kind = Data), &[0, 0, 1][..])] {
            assert!(check(&bad, refs, &|_| {}).is_err(), "{bad:?} {refs:?}");
        }
    }

    /// Any changed byte of a page is refused, as is a page under another's row.
    #[test]
    fn page_damage_is_refused_at_every_byte() {
        let pool = Fixture::new().pool(recipe());
        let (file, entry) = page(&pool.decode().unwrap(), 7, 3);
        open(&file, &entry, &mut Vec::new()).unwrap();
        for i in 0..file.len() {
            let mut bad = file.clone();
            bad[i] ^= 1;
            assert!(open(&bad, &entry, &mut Vec::new()).is_err(), "byte {i}");
        }
        for len in [0, 10, 63, 64, file.len() - 1] { assert!(open(&file[..len], &entry, &mut Vec::new()).is_err(), "{len} bytes"); }
        for bad in [PageEntry { written: 8, ..entry }, PageEntry { file_len: entry.file_len + 1, ..entry }, PageEntry { head_sha256: id(1), ..entry }] {
            assert!(open(&file, &bad, &mut Vec::new()).is_err());
        }
    }

    #[test]
    fn page_lengths_are_checked_before_allocating_decode_scratch() {
        let row = StoredSection { section: Section::Identities, encoding: SectionEncoding::Raw, raw_len: 1, bytes: &[1] };
        let sections = [row];
        let layout = page_layout(&sections).unwrap();
        let mut head = Vec::new();
        layout.encode_head(7, |_| sha(&[1]), &mut head).unwrap();
        let entry = PageEntry { key: recipe().seal.key, kind: PageKind::Image, seal: id(2), written: 7, file: FileId16([3; 16]),
            file_len: layout.file_len(), head_sha256: sha(&head), first_ref: 0, ref_count: 0 };
        PageTables::open_head(&head, &entry, &sha).unwrap();
        for (encoding, raw_len, field) in [
            (SectionEncoding::Raw, 2, "raw section length"),
            (SectionEncoding::Lz4Block, frame::LZ4_MAX_EXPANSION + 1, "lz4 section length"),
        ] {
            let bad = [StoredSection { encoding, raw_len, ..row }];
            let expected = WireError::Invalid { field };
            assert_eq!(page_layout(&bad).err(), Some(expected));
            // Even a matching directory hash cannot authorize this expansion.
            let mut altered = head[..DIR_OFF as usize].to_vec();
            SectionDirRow { section: row.section as u16, encoding: encoding as u16, flags: 0, offset: layout.head_len() as u64,
                stored_len: 1, raw_len, count: raw_len, sha256: sha(&[1]) }.encode(&mut altered).unwrap();
            let bad_entry = PageEntry { head_sha256: sha(&altered), ..entry };
            assert_eq!(PageTables::open_head(&altered, &bad_entry, &sha).err(), Some(expected));
        }
    }

    #[test]
    fn fast_layout_is_required_only_for_image_pages() {
        let pool = Fixture::new().pool(recipe());
        let (legacy, entry) = page(&pool.decode().unwrap(), 7, 3);
        assert_eq!(&legacy[48..64], &[0; 16]);
        let raw = |section| StoredSection { section, encoding: SectionEncoding::Raw, raw_len: 1, bytes: &[1] };
        let launch = raw(Section::FastLaunch);
        let bindings = raw(Section::FastBindings);
        let mut file = Vec::new();
        let input = [bindings, launch];
        encode_page(7, &input, &sha, &mut file).unwrap();
        let layout = page_layout(&input).unwrap();
        let mut scattered = vec![0; layout.file_len() as usize];
        let mut digests = [Digest32::ZERO; SECTIONS];
        for (off, s) in layout.sections() {
            let at = off as usize;
            scattered[at..at + s.bytes.len()].copy_from_slice(s.bytes);
            digests[s.section as usize] = sha(s.bytes);
        }
        let mut writer = crate::SliceWriter::new(&mut scattered[..layout.head_len()]);
        layout.encode_head(7, |s| digests[s.section as usize], &mut writer).unwrap();
        writer.finish().unwrap();
        assert_eq!(scattered, file);
        let head = &file[..page_head_len(&file).unwrap()];
        let entry = PageEntry { head_sha256: sha(head), file_len: file.len() as u64, ..entry };
        let tables = PageTables::open_head(head, &entry, &sha).unwrap();
        assert_eq!(tables.features(), PoolFeatureFlags::FAST_LINK);
        assert_eq!(tables.row(Section::FastLaunch).unwrap().offset, FAST_ALIGN);
        assert_eq!(tables.row(Section::FastBindings).unwrap().offset, FAST_ALIGN * 2);
        assert!(PageTables::open_head(head, &PageEntry { kind: PageKind::Store, ..entry }, &sha).is_err());
        // An offered feature changes nothing else of the page, and a reader ignores one it does not know.
        let unknown = PoolFeatureFlags(1 << 40);
        for (offered, seen) in [(PoolFeatureFlags::SETTLED, PoolFeatureFlags::SETTLED), (unknown, PoolFeatureFlags::NONE)] {
            let mut stated = Vec::new();
            page_layout(&input).unwrap().offering(offered).encode_head(7, |s| sha(s.bytes), &mut stated).unwrap();
            assert_eq!((&stated[..56], &stated[64..]), (&head[..56], &head[64..]));
            let tables = PageTables::open_head(&stated, &PageEntry { head_sha256: sha(&stated), ..entry }, &sha).unwrap();
            assert_eq!(tables.features(), PoolFeatureFlags(PoolFeatureFlags::FAST_LINK.0 | seen.0));
        }
        // Even a writer with the ability to sign a malformed directory cannot
        // mix layouts, misalign an offset, or change a raw launch encoding.
        for at in [48, DIR_OFF as usize + 2, DIR_OFF as usize + 8] {
            let mut bad = head.to_vec();
            bad[at] ^= 1;
            assert!(PageTables::open_head(&bad, &PageEntry { head_sha256: sha(&bad), ..entry }, &sha).is_err());
        }
        assert!(encode_page(7, &[launch, launch, bindings], &sha, &mut Vec::new()).is_err());
        assert!(encode_page(7, &[launch, bindings, raw(Section::ColdHydration)], &sha, &mut Vec::new()).is_err());
        let metadata = StoredSection { encoding: SectionEncoding::Lz4Block, ..raw(Section::FastMetadata) };
        assert!(page_layout(&[launch, bindings, metadata]).is_err());
        let mut bad = head.to_vec();
        bad[48] |= PoolFeatureFlags::PROJECTED.0 as u8;
        assert!(PageTables::open_head(&bad, &PageEntry { head_sha256: sha(&bad), ..entry }, &sha).is_err());
    }

    /// Pages are found by app, newest first, and name their own packs; a one-file root and a
    /// catalog each refuse the other's bytes.
    #[test]
    fn catalog_lists_each_apps_pages_newest_first() {
        let pack = |n: u8| PackEntry { pack_id: FileId16([n; 16]), file_len: 4096, sha256: id(n), pack_flags: 0 };
        let key = |n: u8| AppKey { app_id_digest: id(n), target_triple_digest: id(2), profile_digest: id(3) };
        let entry = |app: u8, written: u64, first_ref: u64, ref_count: u64| PageEntry { key: key(app), kind: PageKind::Image, seal: id(written as u8), written,
            file: FileId16([app * 16 + written as u8; 16]), file_len: 900, head_sha256: id(90), first_ref, ref_count };
        // (one publication writes an app's image and its store)
        let store = PageEntry { kind: PageKind::Store, file: FileId16([7; 16]), ..entry(1, 5, 3, 0) };
        let pages = [entry(1, 5, 0, 2), entry(1, 2, 2, 1), store, entry(4, 9, 3, 1)];
        let packs = [pack(1), pack(2), pack(3)];
        let refs = [0, 2, 1, 2];
        let (bytes, tuple) = catalog(9, &packs, &pages, &refs);
        for (i, tag) in [1u16, 12, 13].into_iter().enumerate() {
            let at = DIR_OFF as usize + i * SectionDirRow::LEN;
            assert_eq!(bytes[at..at + 2], tag.to_le_bytes());
        }
        assert_eq!(index_schema(&bytes), Some(PAGED_SCHEMA));
        let c = Catalog::decode(&bytes, tuple, &sha).unwrap();
        let of = |n: u8, kind| c.pages_of(key(n), kind).unwrap().map(|p| p.unwrap().written).collect::<Vec<_>>();
        assert_eq!([1, 4, 3, 9].map(|n| of(n, PageKind::Image)), [vec![5, 2], vec![9], vec![], vec![]]);
        assert_eq!([1, 4, 3, 9].map(|n| of(n, PageKind::Store)), [vec![5], vec![], vec![], vec![]]);
        let first = c.page_packs(&pages[0]).map(|p| p.unwrap().pack_id.0[0]).collect::<Vec<_>>();
        assert_eq!(first, [1, 3]);
        assert!(Index::decode(&bytes, tuple, &NeverCancel).is_err());
        let pool = Fixture::new().pool(recipe());
        let one = GenTuple { generation: 42, index_id: FileId16([2; 16]), root_len: pool.root.len() as u64, root_sha256: sha(&pool.root) };
        assert_eq!(index_schema(&pool.root), Some(1));
        assert!(Catalog::decode(&pool.root, one, &sha).is_err());
        assert!((0..bytes.len()).all(|i| { let mut bad = bytes.clone(); bad[i] ^= 1; Catalog::decode(&bad, tuple, &sha).is_err() }));
        // whatever a writer sealed: rows out of order, a page from the future, packs no row has
        for (pages, refs) in [(vec![pages[1], pages[0], pages[3]], &refs[..]), (vec![entry(1, 5, 0, 2), PageEntry { first_ref: 2, ..store }, entry(1, 2, 2, 2)], &refs[..]), (vec![pages[0], pages[0]], &refs[..]), (vec![entry(1, 10, 0, 4)], &refs[..]),
            (vec![entry(1, 5, 0, 4)], &[0, 2, 1, 3][..]), (vec![entry(1, 5, 0, 3)], &refs[..]), (vec![entry(1, 5, 0, 5)], &refs[..])] {
            let (bytes, tuple) = catalog(9, &packs, &pages, refs);
            assert!(Catalog::decode(&bytes, tuple, &sha).is_err(), "{pages:?} {refs:?}");
        }
        let (bytes, tuple) = catalog(3, &[], &[], &[]);
        assert_eq!(Catalog::decode(&bytes, tuple, &sha).unwrap().page_count(), 0);
    }
}
