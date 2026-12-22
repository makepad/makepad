//! Transfer the newest image of each app under one catalog. Keep section
//! order, pack ordinals and physical locators intact. Only the image header
//! is normalized, so a transfer never imports a sender's publication clock.
use super::*;
use crate::pool_wire::image::{is_image, ImageReport};
use crate::pool_wire::page::MAX_PAGE_HEAD;
use crate::pool_wire::SectionDirRow;
use alloc::collections::{BTreeMap, BTreeSet};

pub(crate) mod fast;

/// Hands one archive entry's bytes on, a buffer at a time: the caller fills each buffer it
/// passes, in order, until the entry ends.
pub(crate) type EntryBytes<'a> = dyn FnMut(&mut [u8]) -> Result<(), ArchiveError> + 'a;

/// Where image pages go as they stream past, and where a schema-3 page's second pass reads it
/// back from.
pub(crate) trait PageStore {
    /// Takes one page's bytes as `next` fills them: to write them, or only to read them past.
    fn stage(&mut self, key: &PoolKey, e: &V2Entry, next: &mut EntryBytes<'_>) -> Result<(), ArchiveError>;
    /// Reads `out.len()` bytes at `offset` of the page [`PageStore::stage`] just took.
    fn read(&mut self, key: &PoolKey, e: &V2Entry, offset: u64, out: &mut [u8]) -> Result<(), ArchiveError>;
}

/// The sender already holding an archive can reread its immutable chunks in place.
/// A forward-only sender instead spools just the current image to a private file.
struct PreflightPages<'a> {
    buf: &'a mut [u8],
    input: Option<&'a [u8]>,
    chunk: u64,
    at: u64,
    page: u64,
    spool: Option<spool::File>,
}

#[cfg(all(not(makepad_os), any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod spool {
    extern crate std;
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::{fs, io::{ErrorKind, Read, Seek, SeekFrom, Write}};

    pub(super) struct File(fs::File);

    impl File {
        pub(super) fn open() -> Result<Self, ArchiveError> {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let mut opts = fs::OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            loop {
                let seq = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!("makepad-pool-{}-{seq}", std::process::id()));
                match opts.open(&path) {
                    Ok(file) => {
                        // Only the open handle can access the page. A failed
                        // preflight or a process exit releases it as well.
                        fs::remove_file(path).map_err(|_| ArchiveError::Io)?;
                        return Ok(Self(file));
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                    Err(_) => return Err(ArchiveError::Io),
                }
            }
        }

        pub(super) fn write(&mut self, bytes: &[u8]) -> Result<(), ArchiveError> {
            self.0.write_all(bytes).map_err(|_| ArchiveError::Io)
        }

        pub(super) fn read(&mut self, at: u64, out: &mut [u8]) -> Result<(), ArchiveError> {
            self.0.seek(SeekFrom::Start(at)).and_then(|_| self.0.read_exact(out)).map_err(|_| ArchiveError::Io)
        }
    }
}

#[cfg(not(all(not(makepad_os), any(target_os = "linux", target_os = "macos", target_os = "windows"))))]
mod spool {
    use super::*;

    // Freestanding receivers use StorePages. A stream with neither an
    // immutable backing nor a store cannot supply the mandatory second pass.
    pub(super) struct File;
    impl File {
        pub(super) fn open() -> Result<Self, ArchiveError> { Err(invalid("image readback unavailable")) }
        pub(super) fn write(&mut self, _: &[u8]) -> Result<(), ArchiveError> { Err(ArchiveError::Io) }
        pub(super) fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), ArchiveError> { Err(ArchiveError::Io) }
    }
}

impl PageStore for PreflightPages<'_> {
    fn stage(&mut self, _: &PoolKey, e: &V2Entry, next: &mut EntryBytes<'_>) -> Result<(), ArchiveError> {
        self.spool = None;
        self.page = self.at;
        if self.input.is_some() {
            self.at = self.at.checked_add(e.len).and_then(|n| n.checked_add(8 * e.len.div_ceil(self.chunk)))
                .ok_or(invalid("page extent"))?;
            return skip_stream(e.len, self.buf, &NeverCancel, next);
        }
        let mut head = [0; FileHeader::LEN];
        if e.len < head.len() as u64 { return Err(invalid("page head")); }
        next(&mut head)?;
        if is_image(&head) {
            let mut file = spool::File::open()?;
            file.write(&head)?;
            self.spool = Some(file);
        }
        skip_stream(e.len - head.len() as u64, self.buf, &NeverCancel, &mut |buf| {
            next(buf)?;
            if let Some(file) = &mut self.spool { file.write(buf)?; }
            Ok(())
        })
    }

    fn read(&mut self, _: &PoolKey, e: &V2Entry, mut offset: u64, mut out: &mut [u8]) -> Result<(), ArchiveError> {
        if offset > e.len || out.len() as u64 > e.len - offset { return Err(invalid("page extent")); }
        if let Some(file) = &mut self.spool { return file.read(offset, out); }
        let bytes = self.input.ok_or(ArchiveError::Io)?;
        // The first pass has already checked each chunk length, CRC and the
        // entry digest. Skip its framing even for reads across chunk boundaries.
        while !out.is_empty() {
            let at = self.page + offset + 8 * (1 + offset / self.chunk);
            let n = out.len().min((self.chunk - offset % self.chunk) as usize);
            let at = to_usize(at, "page offset")?;
            out[..n].copy_from_slice(bytes.get(at..).and_then(|b| b.get(..n)).ok_or(ArchiveError::Truncated)?);
            offset += n as u64;
            out = &mut out[n..];
        }
        Ok(())
    }
}

/// An image that checked out, for the importer's policy.
pub(crate) enum Imported<'a, 'i> {
    /// A flat root or a schema-2 page: its tables.
    Tables(&'a Index<'i>),
    /// A schema-3 page: its launch head and totals.
    Image(&'a ImageReport, fast::Inspection<'a>),
}

/// Transfer::check already matched the catalog key to the receiver. Check the
/// authenticated launch against the CPU partition named by that same key.
fn check_target(report: &ImageReport, target: PoolTarget, required: u32) -> Result<(), ArchiveError> {
    let seal = &report.launch.seal;
    let refused = ArchiveError::AppRefused(seal.key);
    if report.target_arch != Some(target.arch()) { return Err(refused); }
    let flags = u32::try_from(seal.feature_flags).map_err(|_| refused)?;
    // A scalar body in an LSE partition can require no extensions.
    // The seal declares the partition, the bodies must fit inside it.
    if required & !flags != 0 || target.makepados() && flags != crate::jit_manifest::receiver_cpu_features(target) {
        return Err(refused);
    }
    target.check_cpu_features(flags).map_err(|_| refused)
}

#[derive(Clone, Copy)]
pub(crate) enum Transfer<'a> {
    Flat(Index<'a>),
    Paged(Catalog<'a>),
}

fn partition(key: AppKey) -> Result<PoolTarget, ArchiveError> {
    PoolTarget::ALL.into_iter().find(|t| t.digest() == key.target_triple_digest).ok_or(ArchiveError::AppRefused(key))
}

impl<'a> Transfer<'a> {
    pub(crate) fn decode(root: &'a [u8], tuple: GenTuple, cancel: &dyn Cancel) -> Result<Self, ArchiveError> {
        Ok(if index_schema(root) == Some(PAGED_SCHEMA) {
            Self::Paged(Catalog::decode(root, tuple, &wire_sha)?)
        } else {
            Self::Flat(Index::decode(root, tuple, cancel)?)
        })
    }

    pub(super) fn contains(self, key: AppKey) -> Result<bool, ArchiveError> {
        Ok(match self {
            Self::Flat(index) => index.app(key).is_ok(),
            Self::Paged(catalog) => catalog.pages_of(key, PageKind::Image)?.next().transpose()?.is_some(),
        })
    }

    pub(crate) fn pack_count(self) -> u64 {
        match self {
            Self::Flat(index) => index.count(Section::Packs),
            Self::Paged(catalog) => catalog.pack_count(),
        }
    }

    pub(crate) fn pack(self, i: u64) -> Result<PackEntry, WireError> {
        match self {
            Self::Flat(index) => index.pack(i),
            Self::Paged(catalog) => catalog.pack(i),
        }
    }

    pub(crate) fn pack_mode(self, id: FileId16) -> Result<PackMode, ArchiveError> {
        let i = pack_number(self, id).ok_or(ArchiveError::MissingPack(id))?;
        // Index::pack admits only ordinary packs. A sealed pack belongs to
        // one image's slot namespace, even when other packs are shared.
        if self.pack(i as u64)?.pack_flags == 0 { return Ok(PackMode::Standard); }
        let Self::Paged(catalog) = self else { return Err(invalid("ordinary index pack")); };
        let mut owner = None;
        for page in catalog.pages() {
            let page = page?;
            for (ordinal, p) in catalog.page_packs(&page).enumerate() {
                if p?.pack_id != id { continue; }
                if ordinal != 0 || page.kind != PageKind::Image || owner.replace(page.key).is_some() {
                    return Err(invalid("startup pack owner"));
                }
            }
        }
        let key = owner.ok_or(ArchiveError::Extra("unreferenced pack"))?;
        Ok(PackMode::Startup { arch: partition(key)?.arch() })
    }

    pub(super) fn check(self, entries: &[V2Entry], target: PoolTarget, cancel: &dyn Cancel) -> Result<u64, ArchiveError> {
        let mut pages = entries.iter().filter(|e| e.kind == V2Kind::Page);
        let mut count = 0;
        let mut admit = |key| -> Result<(), ArchiveError> {
            check_cancel(cancel)?;
            if !warm_pairing_digest(target, &key) { return Err(ArchiveError::AppRefused(key)); }
            count += 1;
            Ok(())
        };
        match self {
            Self::Flat(index) => {
                check_closed_root(&index)?;
                for app in app_rows(&index) { admit(app?.key)?; }
            }
            Self::Paged(catalog) => {
                let mut used = BTreeSet::new();
                let mut files = BTreeSet::new();
                for page in catalog.pages() {
                    let page = page?;
                    let e = pages.next().ok_or(invalid("missing image page"))?;
                    if page.kind != PageKind::Image || page.written != 1 || (page.file, page.file_len) != (e.id, e.len)
                        || !files.insert(e.id) || domain_id(&e.sha256)[..FileId16::LEN] != e.id.0 {
                        return Err(invalid("image entry"));
                    }
                    admit(page.key)?;
                    for p in catalog.page_packs(&page) { used.insert(p?.pack_id); }
                }
                if used.len() as u64 != catalog.pack_count() { return Err(ArchiveError::Extra("unreferenced pack")); }
            }
        }
        if pages.next().is_some() { return Err(ArchiveError::Extra("image page")); }
        if count == 0 { return Err(invalid("no app")); }
        Ok(count)
    }

    /// Sender preflight, using the immutable source for readback when possible.
    pub(crate) fn finish<S: ArchiveSource>(self, reader: V2Reader<S>, frames: &[(FileId16, PackFrames)],
        buf: &mut [u8], each: impl FnMut(Imported<'_, '_>) -> Result<(), ArchiveError>)
        -> Result<Vec<ReleaseQualification>, ArchiveError> {
        let input = reader.src.preflight_bytes();
        let mut pages = PreflightPages { buf, input, chunk: reader.head().chunk_len, at: 0, page: 0, spool: None };
        self.finish_with(reader, frames, &NeverCancel, &mut pages, each)
    }

    /// Check every page against the packs already read, even during a retry. Each page streams
    /// past once into `pages` (to be written, or only read past) while it is checked, so no page
    /// is ever whole in memory. A schema-2 page's kept and decoded tables go before the next page
    /// is read. A schema-3 page's sections are hashed as they pass ([`fast::ImageIngest`]); its
    /// tables are then read back from `pages` a block at a time and checked against the packs.
    pub(crate) fn finish_with<S: ArchiveSource>(self, mut reader: V2Reader<S>, frames: &[(FileId16, PackFrames)],
        cancel: &dyn Cancel, pages: &mut dyn PageStore, mut each: impl FnMut(Imported<'_, '_>) -> Result<(), ArchiveError>)
        -> Result<Vec<ReleaseQualification>, ArchiveError> {
        let mut claims = Claims::default();
        let meta = reader.entries().last().is_some_and(|e| e.kind == V2Kind::Meta);
        match self {
            Self::Flat(index) => {
                check_locators(&index, frames)?;
                each(Imported::Tables(&index))?;
                if meta { claims.remember(&index, cancel)?; }
            }
            Self::Paged(catalog) => {
                // Data initializers can only disagree across pages.
                let shared = catalog.pages().nth(1).is_some();
                for page in catalog.pages() {
                    check_cancel(cancel)?;
                    let page = page?;
                    let e = *reader.current().ok_or(invalid("missing image page"))?;
                    if e.kind != V2Kind::Page || e.id != page.file { return Err(invalid("image entry")); }
                    let key = e.key().ok_or(invalid("page key"))?;
                    let mut feed = PageFeed::Head(&page, [0; FileHeader::LEN], 0);
                    pages.stage(&key, &e, &mut |buf: &mut [u8]| {
                        reader.read(buf)?;
                        feed.feed(buf)
                    })?;
                    reader.end_entry()?;
                    match feed {
                        PageFeed::Head(..) => return Err(invalid("page head")),
                        PageFeed::Tables(ingest) => {
                            let index = ingest.index()?;
                            check_image(&catalog, &page, &index, cancel)?;
                            claims.check(&index, cancel)?;
                            check_locators(&index, frames)?;
                            if meta { claims.remember(&index, cancel)?; }
                            each(Imported::Tables(&index))?;
                        }
                        PageFeed::Image(ingest) => {
                            let head = ingest.finish()?;
                            let report = fast::check_received(&catalog, &page, &head, cancel, shared.then_some(&mut claims.initializers),
                                &mut |offset, out| pages.read(&key, &e, offset, out), frames, |_| {})?;
                            let mut read = |offset, out: &mut [u8]| pages.read(&key, &e, offset, out);
                            each(Imported::Image(&report, fast::Inspection { head: &head, read: &mut read }))?;
                        }
                    }
                }
                claims.check_heads(frames)?;
            }
        }
        let mut out: Vec<ReleaseQualification> = Vec::new();
        if let Some(e) = reader.current() {
            if e.kind != V2Kind::Meta || e.len % ReleaseQualification::LEN as u64 != 0 {
                return Err(invalid("meta length"));
            }
            for _ in 0..e.len / ReleaseQualification::LEN as u64 {
                check_cancel(cancel)?;
                let mut bytes = [0; ReleaseQualification::LEN];
                reader.read(&mut bytes)?;
                let q = ReleaseQualification::decode(&bytes)?;
                if out.last().is_some_and(|prev| prev.seal.key >= q.seal.key) { return Err(invalid("meta order")); }
                claims.qualify(&q)?;
                push(&mut out, q)?;
            }
            reader.end_entry()?;
        }
        reader.finish()?;
        Ok(out)
    }
}

/// Inspect schema 3 directly in a mounted image. Stream the first pass
/// through the store cursor (including its CRC), then reread bounded spans.
pub(crate) fn inspect_stored_image<D: BlockDevice>(store: &mut Store<'_, D>, catalog: &Catalog<'_>, page: &PageEntry,
    frames: &[(FileId16, PackFrames)], used: &mut [bool], bounce: &mut [u8]) -> Result<Option<ImageReport>, ArchiveError> {
    let key = PoolKey::of(PoolFile { kind: PoolFileKind::Index, id: page.file });
    let snapshot = store.snapshot_kv(key.as_bytes())?;
    if u64::from(snapshot.byte_len) != page.file_len { return Err(invalid("pool file length")); }
    let mut cursor = store.open_kv_read(key.as_bytes())?;
    let mut ingest = fast::ImageIngest::new(page);
    let mut first = true;
    loop {
        match store.read_kv_chunk(&mut cursor, bounce)? {
            KvChunk::Data { n, .. } => {
                if first && !is_image(&bounce[..n]) { return Ok(None); }
                first = false;
                ingest.feed(&bounce[..n])?;
            }
            KvChunk::Done => break,
            KvChunk::Changed => return Err(ArchiveError::Store(HalError::Corrupt)),
        }
    }
    let head = ingest.finish()?;
    let mut read = |offset, out: &mut [u8]| {
        if store.read_snapshot(&snapshot, offset, out)? != out.len() { return Err(invalid("image page length")); }
        Ok(())
    };
    fast::check_received(catalog, page, &head, &NeverCancel, None, &mut read, frames, |i| used[i] = true).map(Some)
}

/// A whole page read for export: its tables, checked as an imported one is.
fn visit(catalog: &Catalog<'_>, page: &PageEntry, bytes: &[u8], cancel: &dyn Cancel,
    each: impl FnOnce(&Index<'_>) -> Result<(), ArchiveError>) -> Result<(), ArchiveError> {
    let tables = PageTables::open(bytes, page, &wire_sha)?;
    let len = tables.decoded_len()? as u64;
    if len > MAX_TABLE_BYTES { return Err(ArchiveError::TooLarge { len }); }
    let mut decoded = alloc_bytes(len)?;
    tables.load(bytes, &mut decoded, &wire_sha, cancel)?;
    let index = tables.index(bytes, &decoded)?;
    check_image(catalog, page, &index, cancel)?;
    each(&index)
}

/// The checks of one image page's tables, after each section's digest checked out.
fn check_image(catalog: &Catalog<'_>, page: &PageEntry, index: &Index<'_>, cancel: &dyn Cancel) -> Result<(), ArchiveError> {
    index.check(&wire_sha, cancel)?;
    check_catalog_image(catalog, page, index)?;
    check_closed_root(index)
}

/// An image page as it streams past, until its header says which schema it is.
enum PageFeed<'p> {
    /// The header's first bytes, and how many have arrived.
    Head(&'p PageEntry, [u8; FileHeader::LEN], usize),
    Tables(PageIngest<'p>),
    Image(fast::ImageIngest<'p>),
}

impl PageFeed<'_> {
    fn feed(&mut self, bytes: &[u8]) -> Result<(), ArchiveError> {
        let rest = match self {
            Self::Head(page, head, n) => {
                let take = (FileHeader::LEN - *n).min(bytes.len());
                head[*n..*n + take].copy_from_slice(&bytes[..take]);
                *n += take;
                if *n < FileHeader::LEN { return Ok(()); }
                let (page, head) = (*page, *head);
                *self = if is_image(&head) { Self::Image(fast::ImageIngest::new(page)) } else { Self::Tables(PageIngest::new(page)) };
                self.feed(&head)?;
                &bytes[take..]
            }
            _ => bytes,
        };
        match self {
            Self::Head(..) => Ok(()),
            Self::Tables(ingest) => ingest.feed(rest),
            Self::Image(ingest) => ingest.feed(rest),
        }
    }
}

/// An image page checked as it streams past, so it is never whole in memory: its head first,
/// then each section against its digest as the section's last byte arrives. It keeps the
/// sections stored as is and decodes the compressed ones (each held only until it is complete);
/// the page's index builds over those.
pub(crate) struct PageIngest<'p> {
    page: &'p PageEntry,
    /// The bytes fed so far.
    at: u64,
    head: Vec<u8>,
    open: Option<OpenPage>,
}

struct OpenPage {
    tables: PageTables,
    /// The sections in file order, each with where its bytes go.
    rows: Vec<(SectionDirRow, Sink)>,
    /// The section arriving now.
    next: usize,
    sha: Sha256,
    /// The sections stored as is, one after another.
    raw: Vec<u8>,
    /// The compressed sections, decoded where `PageTables::load` would put them.
    decoded: Vec<u8>,
    /// The compressed section arriving now, and the room the largest one needs.
    stored: Vec<u8>,
    stored_max: usize,
}

#[derive(Clone)]
enum Sink {
    Raw(Range<usize>),
    Decoded(Range<usize>),
}

impl<'p> PageIngest<'p> {
    pub(crate) fn new(page: &'p PageEntry) -> Self {
        Self { page, at: 0, head: Vec::new(), open: None }
    }

    /// Takes the page's next bytes.
    pub(crate) fn feed(&mut self, mut bytes: &[u8]) -> Result<(), ArchiveError> {
        while !bytes.is_empty() || self.open.as_ref().is_some_and(|open| open.section_done(self.at)) {
            let Some(open) = self.open.as_mut() else {
                bytes = self.feed_head(bytes)?;
                continue;
            };
            if open.section_done(self.at) {
                open.close_section()?;
                continue;
            }
            let (row, sink) = open.rows.get(open.next).ok_or(invalid("unclaimed index bytes"))?;
            if self.at < row.offset {
                // Alignment between sections.
                let n = (row.offset - self.at).min(bytes.len() as u64) as usize;
                bytes = &bytes[n..];
                self.at += n as u64;
                continue;
            }
            let into = to_usize(self.at - row.offset, "page section")?;
            let n = (row.stored_len - (self.at - row.offset)).min(bytes.len() as u64) as usize;
            let (now, rest) = bytes.split_at(n);
            open.sha.update(now);
            match sink {
                Sink::Raw(range) => open.raw[range.start + into..][..n].copy_from_slice(now),
                Sink::Decoded(_) => {
                    if open.stored.capacity() == 0 {
                        open.stored.try_reserve_exact(open.stored_max).map_err(|_| WireError::NoRoom { at: 0, need: open.stored_max })?;
                    }
                    open.stored.extend_from_slice(now);
                }
            }
            bytes = rest;
            self.at += n as u64;
        }
        Ok(())
    }

    /// Gathers the header, then the directory it says follows, and opens the page's tables.
    fn feed_head<'b>(&mut self, bytes: &'b [u8]) -> Result<&'b [u8], ArchiveError> {
        let header = self.head.len() >= FileHeader::LEN;
        let want = if header { page_head_len(&self.head)? } else { FileHeader::LEN };
        if (header && want <= self.head.len()) || want > MAX_PAGE_HEAD || want as u64 > self.page.file_len {
            return Err(invalid("page head"));
        }
        let n = (want - self.head.len()).min(bytes.len());
        self.head.try_reserve(n).map_err(|_| WireError::NoRoom { at: self.head.len(), need: n })?;
        self.head.extend_from_slice(&bytes[..n]);
        self.at += n as u64;
        if self.head.len() > FileHeader::LEN && self.head.len() == want {
            self.open = Some(OpenPage::new(&self.head, self.page)?);
        }
        Ok(&bytes[n..])
    }

    /// The page's index, once every byte arrived and checked out.
    pub(crate) fn index(&self) -> Result<Index<'_>, ArchiveError> {
        let open = self.open.as_ref().ok_or(invalid("page head"))?;
        if self.at != self.page.file_len || open.next != open.rows.len() { return Err(invalid("page length")); }
        let raw = |row: &SectionDirRow| match open.rows.iter().find(|(r, _)| r.section == row.section) {
            Some((_, Sink::Raw(range))) => Ok(&open.raw[range.clone()]),
            _ => Err(WireError::Invalid { field: "page section" }),
        };
        Ok(open.tables.index_with(raw, &open.decoded)?)
    }
}

impl OpenPage {
    fn new(head: &[u8], page: &PageEntry) -> Result<Self, ArchiveError> {
        let tables = PageTables::open_head(head, page, &wire_sha)?;
        let spans = tables.decoded_spans()?;
        let decoded_len = tables.decoded_len()? as u64;
        let mut rows: Vec<(SectionDirRow, Option<Range<u64>>)> = Vec::new();
        for row in tables.index_rows().chain(tables.projection_rows()) {
            push(&mut rows, (*row, spans[row.section as usize].clone()))?;
        }
        rows.sort_unstable_by_key(|(row, _)| row.offset);
        let (mut raw_len, mut stored_max) = (0u64, 0);
        let mut sinks = Vec::new();
        sinks.try_reserve_exact(rows.len()).map_err(|_| WireError::NoRoom { at: 0, need: rows.len() })?;
        for (row, span) in rows {
            let sink = match span {
                Some(span) => {
                    stored_max = stored_max.max(to_usize(row.stored_len, "page section")?);
                    Sink::Decoded(to_usize(span.start, "page size")?..to_usize(span.end, "page size")?)
                }
                None => {
                    let start = to_usize(raw_len, "page size")?;
                    raw_len = raw_len.checked_add(row.stored_len).ok_or(WireError::Overflow { field: "page size" })?;
                    Sink::Raw(start..to_usize(raw_len, "page size")?)
                }
            };
            sinks.push((row, sink));
        }
        for len in [decoded_len, raw_len] {
            if len > MAX_TABLE_BYTES { return Err(ArchiveError::TooLarge { len }); }
        }
        Ok(Self { tables, rows: sinks, next: 0, sha: Sha256::new(), raw: alloc_bytes(raw_len)?, decoded: alloc_bytes(decoded_len)?,
            stored: Vec::new(), stored_max })
    }

    /// Whether the section arriving now has all its bytes at `at`.
    fn section_done(&self, at: u64) -> bool {
        self.rows.get(self.next).is_some_and(|(row, _)| at == row.offset + row.stored_len)
    }

    /// Checks the completed section against its digest and decodes it when compressed.
    fn close_section(&mut self) -> Result<(), ArchiveError> {
        let (row, sink) = &self.rows[self.next];
        let sha = core::mem::replace(&mut self.sha, Sha256::new());
        if Digest32(sha.finalize()) != row.sha256 { return Err(invalid("section sha256")); }
        if let Sink::Decoded(range) = sink {
            lz4_decode(&self.stored, &[], &mut self.decoded[range.clone()])?;
            self.stored.clear();
        }
        self.next += 1;
        Ok(())
    }
}

/// Preserve the conflict checks of a flat merge without retaining the
/// variable-length symbol and certificate payloads from other images.
#[derive(Default)]
struct Claims {
    heads: launch::PackHeads,
    functions: BTreeMap<(Digest32, Digest32), FunctionEntry>,
    data: BTreeMap<Digest32, DataEntry>,
    initializers: BTreeMap<Digest32, Digest32>,
    receipts: BTreeMap<AppKey, (crate::pool_wire::recipe::AppSeal, Digest32)>,
}

impl Claims {
    fn check(&mut self, index: &Index<'_>, cancel: &dyn Cancel) -> Result<(), ArchiveError> {
        launch::check(index, &mut self.heads, cancel)?;
        for i in 0..index.count(Section::Functions) {
            check_cancel(cancel)?;
            let f = index.function(i)?;
            if self.functions.insert((f.fn_code_key, f.cert_digest), f).is_some_and(|old| !same_function(&old, &f)) {
                return Err(ArchiveError::Conflict("function"));
            }
        }
        for i in 0..index.count(Section::Data) {
            let d = index.data(i)?;
            if self.data.insert(d.data_id, d).is_some_and(|old| (old.size, old.align, old.kind) != (d.size, d.align, d.kind)) {
                return Err(ArchiveError::Conflict("data object"));
            }
        }
        for_each_initializer(index, |id, digest| {
            if self.initializers.insert(id, digest).is_some_and(|old| old != digest) {
                return Err(ArchiveError::Conflict("data initializer"));
            }
            Ok(())
        })
    }

    fn remember(&mut self, index: &Index<'_>, cancel: &dyn Cancel) -> Result<(), ArchiveError> {
        for app in app_rows(index) {
            let seal = index.recipe(&app?)?.seal;
            self.receipts.insert(seal.key, (seal, release_closure_digest(index, &seal, cancel)?));
        }
        Ok(())
    }

    fn qualify(&self, q: &ReleaseQualification) -> Result<(), ArchiveError> {
        match self.receipts.get(&q.seal.key) {
            None => Err(ArchiveError::Extra("qualification without its app")),
            Some(&(seal, closure)) if (seal, closure) != (q.seal, q.closure) => Err(ArchiveError::Conflict("release qualification")),
            _ => Ok(()),
        }
    }

    fn check_heads(&self, frames: &[(FileId16, PackFrames)]) -> Result<(), ArchiveError> {
        for (id, digest) in &self.heads {
            let i = frames.binary_search_by_key(id, |r| r.0).map_err(|_| ArchiveError::MissingPack(*id))?;
            if frames[i].1.head_sha != *digest { return Err(ArchiveError::Digest("fast pack header")); }
        }
        Ok(())
    }
}

/// The locators an export's pages name, by pack.
type Locators = BTreeMap<FileId16, Vec<(FrameLocator, LocatorTarget)>>;

fn locate(locators: &mut Locators, loc: FrameLocator, target: LocatorTarget) -> Result<(), ArchiveError> {
    push(locators.entry(loc.pack_id).or_insert_with(Vec::new), (loc, target))
}

pub(super) struct Export {
    pub root: Vec<u8>,
    pub tuple: GenTuple,
    pub pages: Vec<V2Entry>,
    pub meta: Vec<u8>,
    // Source page ids differ from their generation-independent transfer ids.
    source: Vec<FileId16>,
    locators: Locators,
    heads: launch::PackHeads,
    startup: BTreeMap<FileId16, fast::StartupExpectation>,
}

const WRITTEN: Range<usize> = FileHeader::LEN..FileHeader::LEN + 8;

impl Export {
    pub(super) fn select<R: PoolReader>(reader: &R, lease: &R::Lease, tuple: GenTuple, mut root: Vec<u8>,
        qualifications: &[ReleaseQualification], cancel: &dyn Cancel) -> Result<Self, ArchiveError> {
        let mut pages = Vec::new();
        let mut source = Vec::new();
        let mut locators = BTreeMap::new();
        let mut startup = BTreeMap::new();
        let mut claims = Claims::default();
        let collect = |claims: &mut Claims, locators: &mut Locators, index: &Index<'_>| -> Result<(), ArchiveError> {
            if !qualifications.is_empty() { claims.remember(index, cancel)?; }
            for_each_locator(index, |loc, target| locate(locators, loc, target))
        };
        let tuple = match Transfer::decode(&root, tuple, cancel)? {
            Transfer::Flat(index) => {
                check_closed_root(&index)?;
                collect(&mut claims, &mut locators, &index)?;
                tuple
            }
            Transfer::Paged(catalog) => {
                let mut images = Vec::new();
                let mut last = None;
                for page in catalog.pages() {
                    check_cancel(cancel)?;
                    let mut page = page?;
                    if page.kind != PageKind::Image || last == Some(page.key) { continue; }
                    last = Some(page.key);
                    let mut bytes = read_index(reader, lease, page.file, page.file_len, cancel)?;
                    if is_image(&bytes) {
                        let shared = catalog.pages().nth(1).is_some();
                        let heads = &mut claims.heads;
                        let prefix = fast::visit(&catalog, &page, &bytes, cancel, shared.then_some(&mut claims.initializers),
                            &mut |pack, digest| {
                                if heads.insert(pack.pack_id, digest).is_some_and(|old| old != digest) { return Err(ArchiveError::Conflict("fast pack header")); }
                                Ok(())
                            },
                            &mut |loc: FrameLocator, target: LocatorTarget| locate(&mut locators, loc, target))?;
                        if let Some((id, expected)) = prefix {
                            // Validate ownership before older revisions and build pages are omitted.
                            Transfer::Paged(catalog).pack_mode(id)?;
                            startup.insert(id, expected);
                        }
                    } else {
                        visit(&catalog, &page, &bytes, cancel, |index| {
                            claims.check(index, cancel)?;
                            collect(&mut claims, &mut locators, index)
                        })?;
                    }
                    let packs = catalog.page_packs(&page).collect::<Result<_, _>>()?;
                    push(&mut source, page.file)?;
                    page.written = 1;
                    bytes[WRITTEN].copy_from_slice(&page.written.to_le_bytes());
                    let image = index_tuple(&bytes, page.written, cancel)?;
                    page.file = image.index_id;
                    page.head_sha256 = wire_sha(&bytes[..page_head_len(&bytes)?]);
                    push(&mut pages, V2Entry { kind: V2Kind::Page, id: page.file, len: page.file_len, sha256: image.root_sha256 })?;
                    push(&mut images, (page, packs))?;
                }
                if images.is_empty() { return Err(invalid("no app")); }
                root = catalog_root(tuple.generation, images)?;
                index_tuple(&root, tuple.generation, cancel)?
            }
        };
        let mut meta = Vec::new();
        let mut sorted: Vec<_> = qualifications.iter().collect();
        sorted.sort_by_key(|q| q.seal.key);
        let mut last = None;
        for q in sorted {
            if last.replace(q.seal.key) == Some(q.seal.key) { return Err(invalid("meta order")); }
            claims.qualify(q)?;
            q.encode(&mut VecWriter(&mut meta))?;
        }
        Ok(Self { root, tuple, pages, meta, source, locators, heads: claims.heads, startup })
    }

    pub(super) fn check_pack(&mut self, id: FileId16, frames: PackFrames) -> Result<(), ArchiveError> {
        frames.check_startup(self.startup.remove(&id).as_ref())?;
        if self.heads.remove(&id).is_some_and(|digest| digest != frames.head_sha) {
            return Err(ArchiveError::Digest("fast pack header"));
        }
        for (loc, target) in self.locators.remove(&id).ok_or(ArchiveError::Extra("unreferenced pack"))? {
            frames.check_target(&loc, target)?;
        }
        Ok(())
    }

    pub(super) fn write_pages<R: PoolReader, W: ArchiveSink>(&self, reader: &R, lease: &R::Lease,
        writer: &mut V2Writer<W>, buf: &mut [u8], cancel: &dyn Cancel) -> Result<(), ArchiveError> {
        if !self.locators.is_empty() || !self.heads.is_empty() || !self.startup.is_empty() { return Err(invalid("missing image pack")); }
        for (&id, page) in self.source.iter().zip(&self.pages) {
            let file = PoolFile { kind: PoolFileKind::Index, id };
            let mut off = 0;
            while off < page.len {
                check_cancel(cancel)?;
                let n = buf.len().min(to_usize(page.len - off, "page length")?);
                reader.read_at(lease, file, off, &mut buf[..n])?;
                if off == 0 { buf[WRITTEN].copy_from_slice(&1u64.to_le_bytes()); }
                writer.write(&buf[..n])?;
                off += n as u64;
            }
            writer.end_entry()?;
        }
        Ok(())
    }
}
