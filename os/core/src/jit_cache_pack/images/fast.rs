//! Schema-3 image pages ([`crate::pool_wire::image`]) on import, in two passes so neither holds
//! the page. The first hashes each section against the head's digests as the page streams into
//! the store, holding the head and one running digest. The second reads the stored page back a
//! bounded piece at a time ([`verify_image`]). It checks function slots against the archive's
//! packs and validates the data image, relocation targets and data map in the page itself.
//! An export runs both passes over the whole page it read.
use super::*;
use crate::pool_wire::image::{verify_image, FastDataMap, ImageHead, ImageReport, ImageSection, ImageSource, Placement, HEAD_LEN, IMAGE_SECTIONS};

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
pub(super) fn check_tables(catalog: &Catalog<'_>, page: &PageEntry, head: &ImageHead, cancel: &dyn Cancel,
    initializers: Option<&mut BTreeMap<Digest32, Digest32>>, read: &mut dyn FnMut(u64, &mut [u8]) -> Result<(), ArchiveError>,
    heads: &mut dyn FnMut(FileId16, Digest32) -> Result<(), ArchiveError>,
    targets: &mut dyn FnMut(FrameLocator, LocatorTarget) -> Result<(), ArchiveError>) -> Result<ImageReport, ArchiveError> {
    let mut src = Tables { catalog, page, packs: Vec::new(), initializers, read, heads, targets };
    let watch = Watch { cancel, fired: core::cell::Cell::new(false) };
    let report = verify_image(head, &mut src, &wire_sha, &watch).map_err(|e| if watch.fired.get() { ArchiveError::Cancelled } else { e })?;
    let seal = &report.launch.seal;
    if seal.key != page.key || seal_digest(seal, &wire_sha)? != page.seal || head.pack_count() != page.ref_count {
        return Err(invalid("catalog image"));
    }
    Ok(report)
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
pub(super) fn frames_of(frames: &[(FileId16, PackFrames)], id: FileId16) -> Result<&PackFrames, ArchiveError> {
    let i = frames.binary_search_by_key(&id, |(id, _)| *id).map_err(|_| ArchiveError::MissingPack(id))?;
    Ok(&frames[i].1)
}

/// A whole schema-3 page read for export, checked as an import checks it.
pub(super) fn visit(catalog: &Catalog<'_>, page: &PageEntry, bytes: &[u8], cancel: &dyn Cancel,
    initializers: Option<&mut BTreeMap<Digest32, Digest32>>, heads: &mut dyn FnMut(FileId16, Digest32) -> Result<(), ArchiveError>,
    targets: &mut dyn FnMut(FrameLocator, LocatorTarget) -> Result<(), ArchiveError>) -> Result<(), ArchiveError> {
    let mut ingest = ImageIngest::new(page);
    ingest.feed(bytes)?;
    let head = ingest.finish()?;
    let mut read = |offset: u64, out: &mut [u8]| -> Result<(), ArchiveError> {
        let at = to_usize(offset, "page offset")?;
        out.copy_from_slice(bytes.get(at..).and_then(|b| b.get(..out.len())).ok_or(invalid("page length"))?);
        Ok(())
    };
    check_tables(catalog, page, &head, cancel, initializers, &mut read, heads, targets).map(|_| ())
}

struct Tables<'a, 'c> {
    catalog: &'a Catalog<'c>,
    page: &'a PageEntry,
    /// The page's packs by ordinal.
    packs: Vec<FileId16>,
    initializers: Option<&'a mut BTreeMap<Digest32, Digest32>>,
    read: &'a mut dyn FnMut(u64, &mut [u8]) -> Result<(), ArchiveError>,
    heads: &'a mut dyn FnMut(FileId16, Digest32) -> Result<(), ArchiveError>,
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
            (self.heads)(pack.pack_id, head)?;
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
