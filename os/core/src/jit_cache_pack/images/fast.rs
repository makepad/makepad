//! Schema-3 image pages ([`crate::pool_wire::image`]) on import, in two passes so neither holds
//! the page. The first hashes each section against the head's digests as the page streams into
//! the store, holding the head and one running digest. The second reads the stored page back a
//! bounded piece at a time ([`verify_image`]). It checks function slots against the archive's
//! packs and validates the data image, relocation targets and data map in the page itself.
//! An export runs both passes over the whole page it read.
use super::*;
use crate::pool_wire::blocks::BlockTable;
use crate::pool_wire::image::{verify_image, ColdDigest, ColdMeta, FastDataMap, ImageHead, ImageLaunch, ImageReport, ImageSection,
    ImageSource, Placement, DIGEST_CHUNK, HEAD_LEN, IMAGE_SECTIONS};
use crate::pool_wire::proofs::{self, ProofEnv};

pub(super) struct StartupExpectation {
    arch: TargetArch,
    inputs: Digest32,
    count: u32,
    total_syms: u32,
    rows_sha256: Digest32,
}

impl PackFrames {
    pub(super) fn check_startup(&self, expected: Option<&StartupExpectation>) -> Result<(), ArchiveError> {
        match (&self.startup, expected) {
            (None, None) => Ok(()),
            (Some(s), Some(e)) if s.arch == e.arch && s.inputs == e.inputs && s.count == e.count
                && s.max_slot.is_none_or(|slot| slot < e.total_syms) && s.rows_sha256 == e.rows_sha256 => Ok(()),
            _ => Err(invalid("startup pack identity")),
        }
    }
}

/// The first pass: a schema-3 page checked as it streams past.
pub(crate) struct ImageIngest<'p> {
    page: &'p PageEntry,
    /// The bytes fed so far.
    at: u64,
    head: [u8; HEAD_LEN],
    open: Option<ImageHead>,
    /// The section arriving now, by its place in [`ImageSection::ORDER`].
    next: usize,
    sha: Sha256,
}

impl<'p> ImageIngest<'p> {
    pub(crate) fn new(page: &'p PageEntry) -> Self {
        Self { page, at: 0, head: [0; HEAD_LEN], open: None, next: 0, sha: Sha256::new() }
    }

    /// Takes the page's next bytes: the head is checked against the catalog row once complete,
    /// each section against its digest as its last byte arrives, and padding must be zero.
    pub(crate) fn feed(&mut self, mut bytes: &[u8]) -> Result<(), ArchiveError> {
        loop {
            let Some(head) = self.open.as_ref() else {
                if bytes.is_empty() { return Ok(()); }
                if self.page.file_len < HEAD_LEN as u64 { return Err(invalid("page head")); }
                let at = self.at as usize;
                let n = (HEAD_LEN - at).min(bytes.len());
                self.head[at..at + n].copy_from_slice(&bytes[..n]);
                self.at += n as u64;
                bytes = &bytes[n..];
                if self.at == HEAD_LEN as u64 { self.open = Some(ImageHead::open(&self.head, self.page, &wire_sha)?); }
                continue;
            };
            let row = ImageSection::ORDER.get(self.next).map(|&section| head.row(section));
            if let Some(row) = row.filter(|row| self.at == row.offset + row.stored_len) {
                // An empty section closes as soon as it is reached.
                if Digest32(core::mem::replace(&mut self.sha, Sha256::new()).finalize()) != row.sha256 {
                    return Err(invalid("section sha256"));
                }
                self.next += 1;
                continue;
            }
            if bytes.is_empty() { return Ok(()); }
            let row = row.ok_or(invalid("unclaimed index bytes"))?;
            let n = if self.at < row.offset {
                let n = (row.offset - self.at).min(bytes.len() as u64) as usize;
                if bytes[..n].iter().any(|&b| b != 0) { return Err(invalid("image padding")); }
                n
            } else {
                let n = (row.offset + row.stored_len - self.at).min(bytes.len() as u64) as usize;
                self.sha.update(&bytes[..n]);
                n
            };
            bytes = &bytes[n..];
            self.at += n as u64;
        }
    }

    /// The page's head, once every byte arrived and every section checked out.
    pub(crate) fn finish(&self) -> Result<ImageHead, ArchiveError> {
        let head = self.open.ok_or(invalid("page head"))?;
        if self.at != self.page.file_len || self.next != IMAGE_SECTIONS { return Err(invalid("page length")); }
        Ok(head)
    }
}

/// The second pass over a page the first passed: its tables read through `read` a bounded piece
/// at a time and checked against the catalog row. `heads` takes each pack the page names with
/// the fast header digest it names, `targets` every locator with what it must name, and
/// `initializers` (when the transfer has other pages) collects the data initializers.
fn check_tables(catalog: &Catalog<'_>, page: &PageEntry, head: &ImageHead, cancel: &dyn Cancel,
    initializers: Option<&mut BTreeMap<Digest32, Digest32>>, read: &mut dyn FnMut(u64, &mut [u8]) -> Result<(), ArchiveError>,
    heads: &mut dyn FnMut(&PackEntry, Digest32) -> Result<(), ArchiveError>,
    targets: &mut dyn FnMut(FrameLocator, LocatorTarget) -> Result<(), ArchiveError>)
    -> Result<(ImageReport, Option<(FileId16, StartupExpectation)>), ArchiveError> {
    let mut src = Tables { catalog, page, head, packs: Vec::new(), initializers, read, heads, targets, startup: None };
    let watch = Watch { cancel, fired: core::cell::Cell::new(false) };
    let report = verify_image(head, &mut src, &WireSha, &watch).map_err(|e| if watch.fired.get() { ArchiveError::Cancelled } else { e })?;
    let seal = &report.launch.seal;
    if seal.key != page.key || seal_digest(seal, &wire_sha)? != page.seal || head.pack_count() != page.ref_count {
        return Err(invalid("catalog image"));
    }
    let startup = if let Some(prefix) = src.startup {
        let arch = partition(page.key)?.arch();
        if report.target_arch != Some(arch) { return Err(ArchiveError::AppRefused(page.key)); }
        Some((src.packs[0], StartupExpectation { arch, inputs: report.launch.sealed_inputs,
            count: report.launch.startup_slot_count, total_syms: head.total_syms(), rows_sha256: Digest32(prefix.rows.finalize()) }))
    } else { None };
    Ok((report, startup))
}

/// `cancel`, noting whether it asked to stop: the wire checks report that as a wire error.
struct Watch<'a> {
    cancel: &'a dyn Cancel,
    fired: core::cell::Cell<bool>,
}

impl Cancel for Watch<'_> {
    fn cancelled(&self) -> bool {
        let stop = self.cancel.cancelled();
        self.fired.set(self.fired.get() || stop);
        stop
    }

    fn progress(&self) {
        self.cancel.progress();
    }
}

/// The frames of pack `id` among an archive's packs.
fn frame_index(frames: &[(FileId16, PackFrames)], id: FileId16) -> Result<usize, ArchiveError> {
    frames.binary_search_by_key(&id, |(id, _)| *id).map_err(|_| ArchiveError::MissingPack(id))
}

/// Imports and disk inspection already have all pack directories.
pub(crate) fn check_received(catalog: &Catalog<'_>, page: &PageEntry, head: &ImageHead, cancel: &dyn Cancel,
    initializers: Option<&mut BTreeMap<Digest32, Digest32>>, read: &mut dyn FnMut(u64, &mut [u8]) -> Result<(), ArchiveError>,
    frames: &[(FileId16, PackFrames)], mut used: impl FnMut(usize)) -> Result<ImageReport, ArchiveError> {
    let mut required = 0;
    let target = partition(page.key)?;
    let (report, startup) = check_tables(catalog, page, head, cancel, initializers, read,
        &mut |entry, digest| {
            let pack = &frames[frame_index(frames, entry.pack_id)?].1;
            if pack.head_sha != digest { return Err(ArchiveError::Digest("fast pack header")); }
            if pack.architectures & !(1 << (target.arch() as u16)) != 0 { return Err(ArchiveError::AppRefused(page.key)); }
            if entry.pack_flags == 0 { pack.check_startup(None)?; }
            required |= pack.required;
            Ok(())
        },
        &mut |loc, target| {
            let i = frame_index(frames, loc.pack_id)?;
            frames[i].1.check_target(&loc, target)?;
            used(i);
            Ok(())
        })?;
    if let Some((id, expected)) = startup {
        frames[frame_index(frames, id)?].1.check_startup(Some(&expected))?;
    }
    check_target(&report, target, required)?;
    Ok(report)
}

/// A whole schema-3 page read for export, checked as an import checks it.
pub(super) fn visit(catalog: &Catalog<'_>, page: &PageEntry, bytes: &[u8], cancel: &dyn Cancel,
    initializers: Option<&mut BTreeMap<Digest32, Digest32>>, heads: &mut dyn FnMut(&PackEntry, Digest32) -> Result<(), ArchiveError>,
    targets: &mut dyn FnMut(FrameLocator, LocatorTarget) -> Result<(), ArchiveError>)
    -> Result<Option<(FileId16, StartupExpectation)>, ArchiveError> {
    let mut ingest = ImageIngest::new(page);
    ingest.feed(bytes)?;
    let head = ingest.finish()?;
    let mut read = |offset: u64, out: &mut [u8]| -> Result<(), ArchiveError> {
        let at = to_usize(offset, "page offset")?;
        out.copy_from_slice(bytes.get(at..).and_then(|b| b.get(..out.len())).ok_or(invalid("page length"))?);
        Ok(())
    };
    check_tables(catalog, page, &head, cancel, initializers, &mut read, heads, targets).map(|(_, startup)| startup)
}

struct Tables<'a, 'c> {
    catalog: &'a Catalog<'c>,
    page: &'a PageEntry,
    head: &'a ImageHead,
    startup: Option<StartupProofs>,
    /// The page's packs by ordinal.
    packs: Vec<FileId16>,
    initializers: Option<&'a mut BTreeMap<Digest32, Digest32>>,
    read: &'a mut dyn FnMut(u64, &mut [u8]) -> Result<(), ArchiveError>,
    heads: &'a mut dyn FnMut(&PackEntry, Digest32) -> Result<(), ArchiveError>,
    targets: &'a mut dyn FnMut(FrameLocator, LocatorTarget) -> Result<(), ArchiveError>,
}

impl Tables<'_, '_> {
    fn locator(&self, place: &Placement) -> Result<FrameLocator, WireError> {
        let pack_id = *self.packs.get(place.pack_idx as usize).ok_or(WireError::OutOfBounds { field: "pack ordinal" })?;
        Ok(FrameLocator { pack_id, frame_id: place.frame_id.into(), raw_offset: place.raw_off.into(), raw_len: place.raw_len })
    }
}

impl ImageSource for Tables<'_, '_> {
    type Error = ArchiveError;

    fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<(), ArchiveError> {
        (self.read)(offset, out)
    }

    /// The image's packs are the catalog row's, in its order.
    fn packs(&mut self, packs: &[PackEntry], heads: &[Digest32]) -> Result<(), ArchiveError> {
        let mut listed = self.catalog.page_packs(self.page);
        for (pack, &head) in packs.iter().zip(heads) {
            if listed.next().transpose()? != Some(*pack) { return Err(invalid("catalog pack")); }
            (self.heads)(pack, head)?;
            if pack.pack_flags == PackEntry::STARTUP { self.startup = Some(StartupProofs::new()); }
            push(&mut self.packs, pack.pack_id)?;
        }
        if listed.next().is_some() { return Err(invalid("catalog pack")); }
        Ok(())
    }

    /// A physical slot names a whole function record of its object id.
    fn function(&mut self, _: u32, place: &Placement, object_id: &Digest32) -> Result<(), ArchiveError> {
        let loc = self.locator(place)?;
        (self.targets)(loc, LocatorTarget::Record { id: *object_id, kind: Some(RecordKind::Fn) })
    }

    fn startup_winner(&mut self, slot: u32, m: &ColdMeta, d: &ColdDigest, launch: &ImageLaunch<'_>,
        proofs: &BlockTable<'_>) -> Result<(), ArchiveError> {
        let prefix = self.startup.as_mut().ok_or(invalid("startup pack"))?;
        let summary = prefix.summary(self.head, launch, proofs, m, d, self.read)?;
        hash_startup_winner(&mut prefix.rows, slot, &FastColdRow {
            object_id: d.object_id, sym: d.sym, family: d.family, cert_digest: d.cert_digest, dep_summary_digest: summary,
            pack_idx: m.pack_idx, frame_id: m.frame_id, raw_off: m.raw_off, raw_len: m.raw_len,
            code_len: m.code_len, unwind_len: m.unwind_len, verdict_packed: m.verdict_packed(), ..Default::default()
        });
        Ok(())
    }

    /// Data is stored inline. Its original initializer must agree across images, including
    /// schema-2 images where that initializer still lives in a pack.
    fn data(&mut self, item: &FastDataMap) -> Result<(), ArchiveError> {
        if let Some(claims) = self.initializers.as_deref_mut() {
            if claims.insert(item.data_id, item.init_digest).is_some_and(|old| old != item.init_digest) {
                return Err(ArchiveError::Conflict("data initializer"));
            }
        }
        Ok(())
    }
}

/// ColdDigest stores the certificate digest, not a second copy of the dependency summary, so each
/// winner's authenticated certificate is expanded, one at a time. Certificates name shared reads
/// and callee slots anywhere in the page, so what they read stays, read and checked once: at most
/// the shared reads' blocks, one certificate block and a quarter of the digest table.
struct StartupProofs {
    rows: Sha256,
    common: [Digest32; 5],
    blocks: ProofBlocks,
    symbols: Symbols,
    expanded: Vec<u8>,
}

impl StartupProofs {
    fn new() -> Self {
        Self { rows: Sha256::new(), common: proofs::common_contexts(&wire_sha), blocks: ProofBlocks::default(), symbols: Symbols::default(),
            expanded: Vec::new() }
    }

    fn summary(&mut self, head: &ImageHead, launch: &ImageLaunch<'_>, table: &BlockTable<'_>, m: &ColdMeta, d: &ColdDigest,
        read: &mut dyn FnMut(u64, &mut [u8]) -> Result<(), ArchiveError>) -> Result<Digest32, ArchiveError> {
        // The two wire callbacks take turns reading the same page. Preserve
        // the underlying store error across their WireError interface.
        let mut failure = None;
        let reader = core::cell::RefCell::new(|at, out: &mut [u8]| read(at, out).map_err(|e| {
            failure = Some(e);
            WireError::CorruptBlock
        }));
        let page = ProofPage { head, launch, table, read: &reader };
        let env = ProofEnv { feature_stamps: launch.feature_stamps, sealed_inputs: launch.head.sealed_inputs, common: self.common };
        let (blocks, symbols) = (&mut self.blocks, &mut self.symbols);
        let result = (|| -> Result<(), WireError> {
            let (start, end) = blocks.shared(&page)?;
            if m.proof_off < end { return Err(WireError::Invalid { field: "certificate span" }); }
            let compact = blocks.span(&page, m.proof_off, m.proof_len)?;
            let mut shared = |i: usize| {
                let at = i as u64 * 4;
                if at + 4 >= start { return Err(WireError::Invalid { field: "shared read index" }); }
                let lo = if i == 0 { 0 } else { blocks.word(&page, at)? };
                let hi = blocks.word(&page, at + 4)?;
                if lo >= hi || start + u64::from(hi) > end { return Err(WireError::Invalid { field: "shared read range" }); }
                blocks.span(&page, start + u64::from(lo), hi - lo)
            };
            let mut symbol = |slot: u32| symbols.sym(&page, slot);
            self.expanded.clear();
            proofs::expand_cert_with(&compact, &d.sym, &env, &mut shared, &mut symbol, &wire_sha, &mut self.expanded)
        })();
        result.map_err(|e| failure.unwrap_or(e.into()))?;
        if proofs::cert_digest(&self.expanded, &wire_sha) != d.cert_digest { return Err(invalid("certificate digest")); }
        Ok(dependency_summary(&self.expanded, &self.common)?)
    }
}

/// What a certificate's expansion reads: the page, checked against its launch digests.
struct ProofPage<'a> {
    head: &'a ImageHead,
    launch: &'a ImageLaunch<'a>,
    table: &'a BlockTable<'a>,
    read: &'a core::cell::RefCell<dyn FnMut(u64, &mut [u8]) -> Result<(), WireError> + 'a>,
}

/// FastProofs decoded a block at a time. The shared offsets and reads at its start are looked up
/// in any order, so their blocks stay once read; the certificates past them come in slot order,
/// so of their blocks only the last one read stays.
#[derive(Default)]
struct ProofBlocks {
    decoded: BTreeMap<u32, Vec<u8>>,
    stored: Vec<u8>,
    /// The shared reads' start and end in the stream, once read.
    shared: Option<(u64, u64)>,
    /// The block past the shared reads read last.
    last: Option<u32>,
}

impl ProofBlocks {
    /// Where the shared reads start and end, from the offset table at the start of the stream.
    fn shared(&mut self, page: &ProofPage<'_>) -> Result<(u64, u64), WireError> {
        if let Some(bounds) = self.shared { return Ok(bounds); }
        let count = u64::from(self.word(page, 0)?);
        let start = 4 + count * 4;
        let end = if count == 0 { start } else { start + u64::from(self.word(page, count * 4)?) };
        self.shared = Some((start, end));
        Ok((start, end))
    }

    fn word(&mut self, page: &ProofPage<'_>, at: u64) -> Result<u32, WireError> {
        WireReader::new(&self.span(page, at, 4)?).u32()
    }

    /// The decoded bytes `[at, at + len)`.
    fn span(&mut self, page: &ProofPage<'_>, at: u64, len: u32) -> Result<Vec<u8>, WireError> {
        let end = at.checked_add(u64::from(len)).ok_or(WireError::Overflow { field: "proof span" })?;
        let mut out = Vec::new();
        for i in page.table.blocks_of(at, len.into())? {
            let base = u64::from(i) * u64::from(page.table.head.block_raw);
            let block = self.block(page, i)?;
            out.put(&block[at.saturating_sub(base) as usize..(end - base).min(block.len() as u64) as usize])?;
        }
        Ok(out)
    }

    /// Block `i`, decoded.
    fn block(&mut self, page: &ProofPage<'_>, i: u32) -> Result<&[u8], WireError> {
        let t = page.table;
        if !self.decoded.contains_key(&i) {
            let past = self.shared.is_some_and(|(_, end)| u64::from(i) * u64::from(t.head.block_raw) >= end);
            let mut bytes = if past { self.last.replace(i).and_then(|last| self.decoded.remove(&last)).unwrap_or_default() } else { Vec::new() };
            let r = t.stored_range(i)?;
            self.stored.resize((r.end - r.start) as usize, 0);
            page.read.borrow_mut()(page.head.row(ImageSection::FastProofs).offset + r.start, &mut self.stored)?;
            if wire_sha(&self.stored) != page.launch.proof_hashes.get(i as usize + 1)? { return Err(WireError::CorruptBlock); }
            let raw = t.head.raw_of(i)? as usize;
            bytes.try_reserve_exact(raw.saturating_sub(bytes.len())).map_err(|_| WireError::NoRoom { at: 0, need: raw })?;
            bytes.resize(raw, 0);
            t.decode_block(i, &self.stored, &mut bytes)?;
            self.decoded.insert(i, bytes);
        }
        Ok(&self.decoded[&i])
    }
}

/// The symbols of each FastColdDigests chunk certificates name a slot in, read and checked once.
#[derive(Default)]
struct Symbols {
    chunks: BTreeMap<u32, Vec<Digest32>>,
    bytes: Vec<u8>,
}

impl Symbols {
    const ROWS: u32 = (DIGEST_CHUNK / ColdDigest::LEN) as u32;

    fn sym(&mut self, page: &ProofPage<'_>, slot: u32) -> Result<Digest32, WireError> {
        if slot >= page.head.total_syms() { return Err(WireError::Invalid { field: "proof slot" }); }
        let chunk = slot / Self::ROWS;
        if !self.chunks.contains_key(&chunk) {
            let row = page.head.row(ImageSection::FastColdDigests);
            let base = u64::from(chunk) * DIGEST_CHUNK as u64;
            self.bytes.resize((row.stored_len - base).min(DIGEST_CHUNK as u64) as usize, 0);
            page.read.borrow_mut()(row.offset + base, &mut self.bytes)?;
            if wire_sha(&self.bytes) != page.launch.digest_hashes.get(chunk as usize)? { return Err(WireError::CorruptBlock); }
            let n = self.bytes.len() / ColdDigest::LEN;
            let mut syms = Vec::new();
            syms.try_reserve_exact(n).map_err(|_| WireError::NoRoom { at: 0, need: n })?;
            for row in self.bytes.chunks_exact(ColdDigest::LEN) { syms.push(ColdDigest::decode(row)?.sym); }
            self.chunks.insert(chunk, syms);
        }
        self.chunks[&chunk].get((slot % Self::ROWS) as usize).copied().ok_or(WireError::Invalid { field: "proof slot" })
    }
}

/// Match pool_cert::Cert::summary_digest. In a canonical certificate
/// only coverage and read questions (kind, subject, full context) enter it.
fn dependency_summary(bytes: &[u8], common: &[Digest32; 5]) -> Result<Digest32, WireError> {
    let mut r = WireReader::new(bytes);
    let schema = r.u16()?;
    if schema != 1 { r.take(2 + crate::pool_wire::record::BodyFeatureStamp::LEN)?; }
    let mut sha = Sha256::new();
    sha.update(b"relax-dep-summary-v1\0");
    let coverage = r.u8()?;
    sha.update(&[coverage]);
    if coverage == 1 { r.take(Digest32::LEN)?; }
    for _ in 0..r.u32()? {
        let code = r.u8()?;
        let subject = r.u8()?;
        sha.update(&[code & 31, subject]);
        if subject != 4 { sha.update(r.take(Digest32::LEN)?); }
        match code >> 5 {
            0 => sha.update(r.take(Digest32::LEN)?),
            tag => sha.update(&common.get(tag as usize - 1).ok_or(WireError::Invalid { field: "read context" })?.0),
        }
        match r.u8()? {
            0 => (),
            1 => { r.take(Digest32::LEN)?; }
            2 => { r.u8()?; }
            _ => return Err(WireError::Invalid { field: "read fact" }),
        }
    }
    r.finish()?;
    Ok(Digest32(sha.finalize()))
}

/// Readback for a package policy that also compares each physical function
/// with the body in its pack. These tables are for inspection only. In
/// particular a schema-3 seal has no legacy bindings or closure receipt.
pub(crate) struct Inspection<'a> {
    pub(super) head: &'a ImageHead,
    pub(super) read: &'a mut dyn FnMut(u64, &mut [u8]) -> Result<(), ArchiveError>,
}

impl Inspection<'_> {
    pub(crate) fn visit(self, report: &ImageReport, each: &mut impl FnMut(&Index<'_>) -> Result<(), ArchiveError>)
        -> Result<(), ArchiveError> {
        use crate::pool_wire::{blocks::{BlockTable, HEAD_LEN as BLOCK_HEAD}, image::{ColdDigest, ColdMeta, ImageLaunch,
            ImageSection::*, MetaBlock, DIGEST_CHUNK, META_ROWS}};
        let mut section = |s| {
            let row = self.head.row(s);
            let mut bytes = alloc_bytes(row.stored_len)?;
            (self.read)(row.offset, &mut bytes)?;
            if wire_sha(&bytes) != row.sha256 { return Err(invalid("section sha256")); }
            Ok(bytes)
        };
        let launch = section(FastLaunch)?;
        let launch = ImageLaunch::decode(&launch)?;
        let packs = section(Packs)?;
        let seal = report.launch.seal;
        let empty = Ordinals::new(&[]);
        let mut recipe = Vec::new();
        AppRecipe { seal, entry: launch.roots.get(0)?.into(), main: launch.roots.get(1)?.into(),
            lang_item: if launch.roots.len() > 2 { Some(launch.roots.get(2)?.into()) } else { None },
            startup: empty, cold: empty, ctors: empty, order: empty, data: empty, statics: empty, vtables: empty,
        }.encode(&mut VecWriter(&mut recipe))?;
        let mut apps = Vec::new();
        AppEntry { key: seal.key, first_binding: 0, binding_count: 0, recipe_off: 0, recipe_len: recipe.len() as u64 }
            .encode(&mut VecWriter(&mut apps))?;
        each(&Index::from_tables([Page { section: Section::Apps, bytes: &apps }, Page { section: Section::Recipes, bytes: &recipe }],
            &wire_sha, &NeverCancel)?)?;

        // The image ordinals need not be pack-id order. Project a bounded
        // set of rows at a time, retaining all physical locations even when
        // two rows have the same function key.
        let row = self.head.row(FastColdMeta);
        let mut table = alloc_bytes(BLOCK_HEAD as u64 + 8 * u64::from(report.total_syms.div_ceil(META_ROWS)))?;
        (self.read)(row.offset, &mut table)?;
        if wire_sha(&table) != launch.meta_hashes.get(0)? { return Err(invalid("image block sha256")); }
        let meta = BlockTable::open(&table, row.stored_len)?;
        let mut stored = alloc_bytes(meta.head.largest())?;
        let mut raw = alloc_bytes(meta.head.largest())?;
        let mut digests = alloc_bytes(u64::from(META_ROWS) * ColdDigest::LEN as u64)?;
        let mut rows = Vec::new();
        let mut functions = Vec::new();
        let mut packed = Vec::new();
        let mut count = 0;
        for i in 0..meta.head.block_count {
            let r = meta.stored_range(i)?;
            let stored = &mut stored[..(r.end - r.start) as usize];
            (self.read)(row.offset + r.start, stored)?;
            if wire_sha(stored) != launch.meta_hashes.get(i as usize + 1)? { return Err(invalid("image block sha256")); }
            let raw = &mut raw[..meta.head.raw_of(i)? as usize];
            meta.decode_block(i, stored, raw)?;
            let first = i * META_ROWS;
            let at = u64::from(first) * ColdDigest::LEN as u64;
            let digests = &mut digests[..raw.len() / ColdMeta::LEN * ColdDigest::LEN];
            (self.read)(self.head.row(FastColdDigests).offset + at, digests)?;
            for (j, chunk) in digests.chunks(DIGEST_CHUNK).enumerate() {
                if wire_sha(chunk) != launch.digest_hashes.get((at / DIGEST_CHUNK as u64) as usize + j)? {
                    return Err(invalid("image chunk sha256"));
                }
            }
            rows.clear();
            for (j, (m, bytes)) in MetaBlock::new(raw)?.rows().zip(digests.chunks_exact(ColdDigest::LEN)).enumerate() {
                if m.raw_len == 0 { continue; }
                let d = ColdDigest::decode(bytes)?;
                let start = to_usize(u64::from(m.pack_idx) * PackEntry::LEN as u64, "pack ordinal")?;
                let pack = PackEntry::decode(&mut WireReader::new(packs.get(start..).ok_or(invalid("pack ordinal"))?))?;
                let locator = FrameLocator { pack_id: pack.pack_id, frame_id: m.frame_id.into(), raw_offset: m.raw_off.into(), raw_len: m.raw_len };
                let verdict = m.tier(launch.profile_gen(first + j as u32)?)?;
                push(&mut rows, (FunctionEntry { fn_code_key: d.family, cert_digest: d.cert_digest, object_id: d.object_id,
                    verdict, locator, cert_locator: None, dep_summary_digest: Digest32::ZERO }, pack))?;
                count += 1;
            }
            let key = |(f, _): &(FunctionEntry, PackEntry)| (f.fn_code_key, f.cert_digest);
            rows.sort_unstable_by_key(key);
            for batch in rows.chunk_by(|a, b| key(a) != key(b)) {
                functions.clear();
                let mut used = BTreeMap::new();
                for (f, pack) in batch {
                    f.encode(&mut VecWriter(&mut functions))?;
                    used.insert(pack.pack_id, pack);
                }
                packed.clear();
                for pack in used.values() { pack.encode(&mut VecWriter(&mut packed))?; }
                each(&Index::from_tables([Page { section: Section::Packs, bytes: &packed },
                    Page { section: Section::Functions, bytes: &functions }], &wire_sha, &NeverCancel)?)?;
            }
        }
        if count != report.physical { return Err(invalid("image function count")); }
        Ok(())
    }
}
