//! Sector-isolated, write-once page images. A segment index is append-only
//! while active, so readers never resolve multiple versions of one ID.
use crate::*;
use format::*;
use std::collections::HashMap;
use std::sync::{RwLock, atomic::{AtomicBool, Ordering}};

/// Where a segment ends on a store whose file sync rewrites the whole file: a strict commit then
/// costs at most this much beside its own frame, however long the log is.
const WHOLE_FILE_SEGMENT: u64 = 512 << 10;

pub(crate) struct Delta {
    pub tx_id: u64,
    pub next: u64,
    pub freed: Vec<u64>,
    pub popped: Vec<u64>,
}
pub(crate) struct Index {
    pub pages: HashMap<u64, (u64, u64)>,
    pub frames: Vec<Delta>,
    end: u64,
}
pub(crate) struct WalSegment {
    pub file: Arc<dyn PageFile>,
    pub generation: u64,
    pub base_next: u64,
    pub index: RwLock<Index>,
    fs: Arc<dyn StorageFs>,
    path: String,
    retired: AtomicBool,
    unlink_enabled: Arc<Mutex<bool>>,
}

impl WalSegment {
    fn new(db: &PagedDb, file: Arc<dyn PageFile>, generation: u64, base_next: u64) -> Self {
        Self {
            file, generation, base_next, fs: db.fs.clone(),
            path: format!("{}/w.{generation:x}", db.dir),
            index: RwLock::new(Index { pages: HashMap::new(), frames: Vec::new(), end: BLOCK }),
            retired: AtomicBool::new(false), unlink_enabled: db.unlink_enabled.clone(),
        }
    }
    pub fn lookup(&self, id: u64) -> Option<u64> {
        self.index.read().unwrap().pages.get(&id).map(|p| p.0)
    }
    pub fn bytes(&self) -> u64 { self.index.read().unwrap().end }
    pub fn retire(&self) { self.retired.store(true, Ordering::Release); }
}
impl Drop for WalSegment {
    fn drop(&mut self) {
        if self.retired.load(Ordering::Acquire) {
            let enabled = self.unlink_enabled.lock().unwrap();
            if *enabled {
                if let Err(e) = self.fs.remove_file(&self.path) {
                    eprintln!("retired WAL cleanup deferred: {e}");
                }
            }
        }
    }
}

/// Caller holds write_lock. Publish the chain change atomically with the
/// reservation high-water mark, before admitting the next writer.
pub(crate) fn rotate(db: &PagedDb, hwm: u64) -> Result<u64> {
    let (base, generation) = {
        let c = db.coord.lock().unwrap();
        (c.published.clone(), c.max_gen.checked_add(1).ok_or(StoreError::Overflow)?)
    };
    let path = format!("{}/w.{generation:x}", db.dir);
    let file = db.create_segment(&format!("w.{generation:x}"))?;
    if let Err(e) = file.write_all_at(&wal_header(&base.meta, generation, hwm), 0) {
        drop(file);
        if let Err(repair) = db.fs.remove_file(&path).and_then(|_| db.fs.sync_dir(&db.dir)) {
            return Err(db.fence(&repair.into()))
        }
        return Err(e.into())
    }
    let mut chain = base.wal_chain.to_vec();
    chain.push(Arc::new(WalSegment::new(db, file, generation, hwm)));
    let mut meta = base.meta.clone();
    meta.next_page_id = hwm;
    let mut c = db.coord.lock().unwrap();
    c.max_gen = generation;
    c.published = Arc::new(Published { meta, wal_chain: chain.into() });
    Ok(generation)
}

fn frame_size(header: &[u8]) -> Result<(u64, u64)> {
    let mut raw = 112u64 + 32;
    for (offset, unit) in [(64, 4104), (68, 8), (72, 8), (80, 1)] {
        let bytes = u64::from(get32(header, offset)).checked_mul(unit).ok_or(StoreError::Overflow)?;
        raw = raw.checked_add(bytes).ok_or(StoreError::Overflow)?;
    }
    Ok((raw, raw.checked_next_multiple_of(BLOCK).ok_or(StoreError::Overflow)?))
}
fn digest(uuid: &Uuid, generation: u64) -> Sha256 {
    let mut sha = Sha256::new();
    sha.update(b"MKPIDB-WF3\0");
    sha.update(uuid);
    sha.update(&generation.to_le_bytes());
    sha
}

struct Frame {
    meta: Meta,
    pages: Vec<(u64, u64)>,
    delta: Delta,
    end: u64,
}
impl Frame {
    fn publish(self, segment: &WalSegment) -> Meta {
        let mut index = segment.index.write().unwrap();
        index.end = self.end;
        for (id, offset) in self.pages {
            index.pages.insert(id, (offset, self.meta.tx_id));
        }
        index.frames.push(self.delta);
        self.meta
    }
}

fn append(tx: &WriteTx<'_>, segment: &WalSegment, start: u64) -> Result<Frame> {
    let m = &tx.meta;
    let popped = tx.popped();
    let mut header = [0; 112];
    header[..8].copy_from_slice(FRAME_MAGIC);
    for (i, n) in [m.tx_id, m.app.app_version, m.data_root, m.next_page_id, m.live_kv_bytes,
        m.live_blob_bytes].into_iter().enumerate() {
        put64(&mut header, 16+8*i, n);
    }
    for (i, n) in [tx.pages().len(), tx.freed.len(), popped.len(), m.tag_len as usize,
        m.inline().len()].into_iter().enumerate() {
        put32(&mut header, 64+4*i, u32::try_from(n).map_err(|_| StoreError::Overflow)?);
    }
    put64(&mut header, 88, m.tag_head);
    let (raw, stride) = frame_size(&header)?;
    let end = start.checked_add(stride).ok_or(StoreError::Overflow)?;
    let mut sha = digest(&m.uuid, segment.generation);
    let mut offset = start;
    let mut pages = Vec::new();
    // An authenticated sector is published once. Pack the short fields
    // into the same sector as their neighbours before encryption.
    let mut block = [0; PAGE_SIZE];
    let mut send = |mut bytes: &[u8]| -> Result<u64> {
        if !bytes.is_empty() && !segment.file.prefers_full_blocks() {
            segment.file.write_all_at(bytes, offset)?;
            offset += bytes.len() as u64;
        } else {
            while !bytes.is_empty() {
                let at = (offset % BLOCK) as usize;
                let count = bytes.len().min(PAGE_SIZE - at);
                block[at..at + count].copy_from_slice(&bytes[..count]);
                bytes = &bytes[count..];
                offset += count as u64;
                if at + count == PAGE_SIZE {
                    segment.file.write_all_at(&block, offset - BLOCK)?;
                }
            }
        }
        Ok(offset)
    };
    {
        let mut write = |bytes: &[u8]| -> Result<u64> {
            sha.update(bytes);
            send(bytes)
        };
        write(&header)?;
        write(m.inline())?;
        for &id in tx.freed.iter().chain(&popped) { write(&id.to_le_bytes())?; }
        for id in tx.pages() {
            let p = tx.page(id)?;
            let pos = write(&id.to_le_bytes())?;
            write(p.as_slice())?;
            pages.push((id, pos));
        }
    }
    let mut meta = m.clone();
    meta.tip = sha.finish();
    send(&meta.tip)?;
    check(send(&[0; PAGE_SIZE][..(stride-raw) as usize])? == end, "WAL frame length")?;
    let delta = Delta { tx_id: m.tx_id, next: m.next_page_id, freed: tx.freed.clone(), popped };
    Ok(Frame { meta, pages, delta, end })
}

fn sync_chain(db: &PagedDb, chain: &[Arc<WalSegment>], durable: u64, durable_gen: u64) -> Result<()> {
    for (i, seg) in chain.iter().enumerate() {
        let dirty = i+1 == chain.len() || seg.generation > durable_gen
            || seg.index.read().unwrap().frames.last().is_some_and(|d| d.tx_id > durable);
        if dirty { seg.file.durable_sync()? }
    }
    if chain.last().is_some_and(|seg| seg.generation > durable_gen) {
        db.fs.sync_dir(&db.dir)?;
    }
    Ok(())
}

pub(crate) fn commit(tx: &mut WriteTx<'_>, durability: Durability) -> Result<()> {
    let db = &(*tx.db).clone();
    // Only a log that is durable to its end goes on in a new segment, so that no crash
    // leaves the new one behind without what it continues.
    let full = db.fs.caps().whole_file_sync_fallback && tx.base.wal_chain.last().is_some_and(|seg| {
        let c = db.coord.lock().unwrap();
        seg.bytes() >= WHOLE_FILE_SEGMENT && c.durable_tx_id == tx.base.meta.tx_id && c.durable_gen >= seg.generation
    });
    if full || tx.base.wal_chain.is_empty() { rotate(db, tx.base.meta.next_page_id)?; }
    let (chain, durable, durable_gen) = {
        let c = db.coord.lock().unwrap();
        c.available()?;
        (c.published.wal_chain.clone(), c.durable_tx_id, c.durable_gen)
    };
    let seg = chain.last().unwrap();
    let start = seg.bytes();
    let strict = durability == Durability::Strict;
    let mut sync_failed = false;
    let attempt = append(tx, seg, start).and_then(|frame| {
        if strict {
            sync_chain(db, &chain, durable, durable_gen).inspect_err(|_| sync_failed = true)?;
        }
        Ok(frame)
    });
    let frame = match attempt {
        Ok(f) => f,
        Err(e) => {
            // A or B1 requires a durable truncation. For B2 this only
            // invalidates the candidate, it says nothing about predecessor bytes.
            let repair = || -> io::Result<()> {
                seg.file.set_len(start)?;
                if start == BLOCK && seg.generation > durable_gen {
                    seg.file.write_all_at(&wal_header(&tx.base.meta, seg.generation, seg.base_next), 0)?;
                }
                seg.file.durable_sync()
            };
            if let Err(err) = repair() {
                return Err(db.fence(&err.into()))
            }
            if sync_failed && durable < tx.base.meta.tx_id {
                // Return every borrowed ID before reconstructing the allocator.
                tx.return_borrowed();
                if let Err(err) = checkpoint::reconstruct(db) { return Err(db.fence(&err)) }
            }
            return Err(e)
        }
    };
    let popped = frame.delta.popped.len();
    let meta = frame.publish(seg);
    let mut c = db.coord.lock().unwrap();
    if strict {
        c.durable_tx_id = meta.tx_id;
        c.durable_gen = seg.generation;
    }
    c.allocator.popped += popped;
    c.allocator.retire(meta.tx_id, std::mem::take(&mut tx.freed));
    c.published = Arc::new(Published { meta, wal_chain: chain });
    Ok(())
}

/// Shared by recovery and checkpoint. A gap represents reserved tail
/// trunks of a checkpoint whose meta page never became the anchor.
pub(crate) struct Fold {
    pub hwm: u64,
    pub reusable: BTreeSet<u64>,
    pub retired: BTreeSet<u64>,
    pub trunks: BTreeSet<u64>,
}
impl Fold {
    pub fn gap(&mut self, next: u64) -> Result<()> {
        let available = self.reusable.len() + self.retired.len() + self.trunks.len();
        check(next >= self.hwm && next - self.hwm <= available.div_ceil(TRUNK_CAP) as u64,
            "WAL base high-water gap")?;
        self.retired.extend(self.hwm..next);
        self.hwm = next;
        Ok(())
    }
    pub fn fold_wal_freelist(&mut self, d: &Delta) -> Result<()> {
        check(d.next >= self.hwm, "decreasing high-water mark")?;
        for id in &d.popped { check(self.reusable.remove(id), "popped non-free page")?; }
        for &id in &d.freed {
            check(valid(id, d.next) && !self.reusable.contains(&id) && !self.trunks.contains(&id)
                && self.retired.insert(id), "invalid or duplicate retired page")?;
        }
        self.hwm = d.next;
        Ok(())
    }
}

// Each frame starts on a sector boundary. Keep the current authenticated
// sector across the unaligned ID, page image, digest and padding reads.
struct FrameReader<'a> {
    file: &'a dyn PageFile,
    pos: u64,
    block: Page,
    sha: Sha256,
}

impl<'a> FrameReader<'a> {
    fn new(file: &'a dyn PageFile, start: u64, uuid: &Uuid, generation: u64) -> Self {
        Self { file, pos: start, block: [0; PAGE_SIZE], sha: digest(uuid, generation) }
    }

    fn read(&mut self, mut out: &mut [u8]) -> Result<()> {
        if !self.file.prefers_full_blocks() {
            self.file.read_exact_at(out, self.pos)?;
            self.pos += out.len() as u64;
            return Ok(())
        }
        while !out.is_empty() {
            let at = (self.pos % BLOCK) as usize;
            if at == 0 { self.file.read_exact_at(&mut self.block, self.pos)?; }
            let count = out.len().min(PAGE_SIZE - at);
            out[..count].copy_from_slice(&self.block[at..at + count]);
            out = &mut out[count..];
            self.pos += count as u64;
        }
        Ok(())
    }

    fn payload(&mut self, out: &mut [u8]) -> Result<()> {
        self.read(out)?;
        self.sha.update(out);
        Ok(())
    }

    fn authenticated(mut self, tip_at: u64, end: u64) -> Result<Option<[u8;32]>> {
        // Finish hashing even if decoding stopped at a malformed field.
        // A torn final frame must still be distinguishable from corruption.
        let mut buf = [0; PAGE_SIZE];
        while self.pos < tip_at {
            let n = (tip_at - self.pos).min(BLOCK) as usize;
            self.payload(&mut buf[..n])?;
        }
        let mut tip = [0;32];
        self.read(&mut tip)?;
        if std::mem::take(&mut self.sha).finish() != tip { return Ok(None) }
        let pad = (end - self.pos) as usize;
        self.read(&mut buf[..pad])?;
        check(zeros(&buf[..pad]), "WAL padding")?;
        Ok(Some(tip))
    }
}

enum Links {
    Tree(Vec<(u64, usize)>),
    Overflow { len: usize, next: u64 },
}

// An immutable older page cannot acquire a reference to a new page. This
// makes it possible to validate every allocation using only the frame and
// the folded freelist, without loading the rest of the database at open.
fn validate_graph(mut graph: HashMap<u64, Links>, meta: &Meta, fold: &Fold) -> Result<()> {
    let mut work = Vec::new();
    if meta.data_root != 0 { work.push((meta.data_root, 0)); }
    if meta.tag_head != 0 { work.push((meta.tag_head, meta.tag_len as usize)); }
    let mut seen = BTreeSet::new();
    while let Some((id, remaining)) = work.pop() {
        check(seen.insert(id) && !fold.reusable.contains(&id) && !fold.retired.contains(&id)
            && !fold.trunks.contains(&id), "shared, cyclic or free WAL reference")?;
        match graph.remove(&id) {
            Some(Links::Tree(children)) => {
                check(remaining == 0, "tree inside overflow")?;
                work.extend(children);
            }
            Some(Links::Overflow { len, next }) => {
                check(len == remaining.min(OVERFLOW_CAP) && (next == 0) == (remaining == len),
                    "WAL overflow length")?;
                if next != 0 { work.push((next, remaining-len)); }
            }
            None => (),
        }
    }
    check(graph.is_empty(), "unreachable WAL allocation")
}

fn read_frame(seg: &WalSegment, m: &Meta, start: u64, left: u64, fold: &mut Fold) -> Result<Option<Frame>> {
    if left < BLOCK { return Ok(None) }
    let mut reader = FrameReader::new(&*seg.file, start, &m.uuid, seg.generation);
    let mut header = [0;112];
    reader.payload(&mut header)?;
    if &header[..8] != FRAME_MAGIC { return Ok(None) }
    let (raw, stride) = frame_size(&header)?;
    if stride > left { return Ok(None) }
    // Nothing decoded can affect recovery until the whole frame authenticates.
    // An I/O failure, including a rejected sector tag, is never a torn tail.
    let decoded = match decode_frame(&mut reader, m, &header, start+stride) {
        Err(StoreError::Io(e)) => return Err(e.into()),
        result => result,
    };
    let Some(tip) = reader.authenticated(start+raw-32, start+stride)? else { return Ok(None) };
    let (mut frame, graph) = decoded?;
    frame.meta.tip = tip;
    fold.fold_wal_freelist(&frame.delta)?;
    validate_graph(graph, &frame.meta, fold)?;
    Ok(Some(frame))
}

fn decode_frame(reader: &mut FrameReader<'_>, m: &Meta, h: &[u8;112], end: u64) -> Result<(Frame, HashMap<u64, Links>)> {
    check(get32(h, 8) <= 1 && zeros(&h[12..16]) && zeros(&h[84..88]) && zeros(&h[96..])
        && m.tx_id.checked_add(1) == Some(get64(h, 16)), "WAL sequence or flags")?;
    let mut meta = Meta {
        tx_id: get64(h, 16), data_root: get64(h, 32), next_page_id: get64(h, 40),
        live_kv_bytes: get64(h, 48), live_blob_bytes: get64(h, 56), ..m.clone()
    };
    let n = get32(h, 64) as u64;
    let freed_count = get32(h, 68) as u64;
    let popped_count = get32(h, 72) as u64;
    let inline = get32(h, 80) as usize;
    let next = meta.next_page_id;
    check(inline <= TAG_CAP && popped_count <= n && popped_count <= m.next_page_id - 2
        && next >= m.next_page_id && next - m.next_page_id <= n - popped_count + freed_count
        && n + freed_count <= next - 2, "WAL counts")?;
    let mut buf = [0; PAGE_SIZE];
    reader.payload(&mut buf[..inline])?;
    meta.decode_tag(get64(h, 24), get32(h, 76), get64(h, 88), &buf[..inline])?;
    let mut ids = |count: u64| -> Result<Vec<u64>> {
        let mut out = Vec::new();
        let mut bytes = count * 8;
        while bytes > 0 {
            let n = bytes.min(BLOCK);
            reader.payload(&mut buf[..n as usize])?;
            bytes -= n;
            for id in buf[..n as usize].chunks_exact(8) {
                out.push(u64::from_le_bytes(id.try_into().unwrap()));
            }
        }
        Ok(out)
    };
    let freed = ids(freed_count)?;
    let popped = ids(popped_count)?;
    let mut borrowed: BTreeSet<_> = popped.iter().copied().collect();
    let mut seen: BTreeSet<_> = freed.iter().copied().collect();
    check(borrowed.len() == popped.len() && seen.len() == freed.len(), "duplicate WAL id")?;
    let mut pages = Vec::new();
    let mut graph = HashMap::new();
    for _ in 0..n {
        let mut id = [0;8];
        reader.payload(&mut id)?;
        let id = u64::from_le_bytes(id);
        check(seen.insert(id) && (id >= m.next_page_id || borrowed.remove(&id)), "WAL allocation")?;
        let pos = reader.pos;
        reader.payload(&mut buf)?;
        validate(&buf, &m.uuid, id, meta.tx_id, next)?;
        check(buf[0] != 4 && get64(&buf, 8) == meta.tx_id, "WAL page type or tx")?;
        let links = if buf[0] == 3 {
            Links::Overflow { len: get16(&buf, 2) as usize, next: get64(&buf, 16) }
        } else {
            Links::Tree(btree::references(&buf, next)?)
        };
        graph.insert(id, links);
        pages.push((id, pos));
    }
    check(borrowed.is_empty() && seen.range(m.next_page_id..next).count() as u64 == next-m.next_page_id,
        "WAL allocation holes")?;
    let delta = Delta { tx_id: meta.tx_id, next, freed, popped };
    Ok((Frame { meta, pages, delta, end }, graph))
}

fn has_later_frame(file: &dyn PageFile, generation: u64, uuid: &Uuid, mut offset: u64, len: u64) -> Result<bool> {
    let mut header = [0;112];
    while len.saturating_sub(offset) >= BLOCK {
        let mut reader = FrameReader::new(file, offset, uuid, generation);
        reader.payload(&mut header)?;
        if &header[..8] == FRAME_MAGIC {
            let (raw, stride) = frame_size(&header)?;
            if stride <= len-offset && reader.authenticated(offset+raw-32, offset+stride)?.is_some() {
                return Ok(true)
            }
        }
        offset += BLOCK;
    }
    Ok(false)
}

/// Recover under exclusive ownership. I/O errors always propagate, including
/// errors while looking for an intact frame beyond a torn sector.
pub(crate) fn recover(db: &PagedDb) -> Result<()> {
    let anchor = db.coord.lock().unwrap().anchor.clone();
    let mut meta = anchor.clone();
    let mut fold = checkpoint::read_freelist(db, &anchor)?;
    let durable_count = fold.reusable.len();
    let mut generations = BTreeSet::new();
    let mut obsolete = Vec::new();
    for name in db.fs.list_dir(&db.dir)? {
        if let Some(num) = name.strip_prefix("w.") {
            let g = u64::from_str_radix(num, 16).map_err(|_| StoreError::Corrupt("WAL filename"))?;
            check(format!("{g:x}") == num, "noncanonical WAL name")?;
            if g >= anchor.wal_gen { generations.insert(g); } else { obsolete.push(name); }
        } else if name.starts_with("s.") {
            obsolete.push(name);
        }
    }
    let max_gen = generations.last().copied().unwrap_or(anchor.wal_gen);
    let mut chain = Vec::new();
    for generation in generations {
        let path = format!("{}/w.{generation:x}", db.dir);
        let file = db.fs.open_page_file(&path, false)?;
        let len = file.len()?;
        let mut h = [0; PAGE_SIZE];
        if len >= BLOCK { file.read_exact_at(&mut h, 0)? }
        if len < BLOCK || hash(&[b"MKPIDB-WH3\0", &h[..96]]) != h[96..128] {
            check(generation == max_gen && !has_later_frame(&*file, generation, &meta.uuid, BLOCK, len)?, "interior WAL header")?;
            drop(file);
            db.fs.remove_file(&path)?;
            db.fs.sync_dir(&db.dir)?;
            break
        }
        let base_next = get64(&h, 40);
        check(h == wal_header(&meta, generation, base_next), "WAL continuation")?;
        fold.gap(base_next)?;
        meta.next_page_id = base_next;
        let seg = Arc::new(WalSegment::new(db, file, generation, base_next));
        let mut start = BLOCK;
        while start < len {
            let Some(frame) = read_frame(&seg, &meta, start, len-start, &mut fold)? else {
                check(generation == max_gen && !has_later_frame(&*seg.file, generation, &meta.uuid, start.saturating_add(BLOCK), len)?,
                    "interior WAL damage")?;
                seg.file.set_len(start)?;
                break
            };
            start = frame.end;
            meta = frame.publish(&seg);
        }
        chain.push(seg);
    }
    // A prior process may have exited after an ambiguous meta write.
    // Stabilize it before retiring older generations or deleting sidecars.
    db.main.durable_sync()?;
    sync_chain(db, &chain, 0, 0)?;
    // Resume an interrupted post-flip tail trim. All surviving images
    // above the durable anchor are independently present in the WAL.
    if db.main.len()? > anchor.next_page_id * BLOCK {
        db.main.set_len(anchor.next_page_id * BLOCK)?;
    }
    for name in obsolete { db.fs.remove_file(&format!("{}/{name}", db.dir))?; }
    let mut alloc = Allocator {
        durable_count, trunk_count: fold.trunks.len(),
        popped: durable_count - fold.reusable.len(), reusable: fold.reusable,
        ..Allocator::default()
    };
    alloc.retire(meta.tx_id, fold.retired.into_iter().collect());
    {
        let mut c = db.coord.lock().unwrap();
        c.max_gen = max_gen;
        c.durable_gen = max_gen;
        c.durable_tx_id = meta.tx_id;
        c.allocator = alloc;
        c.published = Arc::new(Published { meta: meta.clone(), wal_chain: chain.into() });
    }
    if meta.tag_head != 0 {
        let tag = btree::read_overflow(&db.snapshot()?, meta.tag_head, meta.tag_len as usize)?;
        let mut c = db.coord.lock().unwrap();
        let m = &mut Arc::make_mut(&mut c.published).meta;
        Arc::make_mut(&mut m.app).app_tag = tag;
    }
    Ok(())
}

/// Re-read even obsolete page images inside live segments. A successful
/// tree traversal alone cannot detect corruption of a retired WAL record.
pub(crate) fn verify_chain(view: &Published, anchor: &Meta, fold: &mut Fold) -> Result<()> {
    let mut m = anchor.clone();
    for seg in view.wal_chain.iter() {
        let mut h = [0; PAGE_SIZE];
        seg.file.read_exact_at(&mut h, 0)?;
        check(h == wal_header(&m, seg.generation, seg.base_next), "WAL header mismatch")?;
        fold.gap(seg.base_next)?;
        m.next_page_id = seg.base_next;
        let index = seg.index.read().unwrap();
        check(seg.file.len()? == index.end, "WAL file length")?;
        let mut offset = BLOCK;
        let mut pages = 0;
        for delta in &index.frames {
            let frame = read_frame(seg, &m, offset, index.end-offset, fold)?
                .ok_or(StoreError::Corrupt("WAL frame digest"))?;
            check(delta.tx_id == frame.delta.tx_id && delta.next == frame.delta.next
                && delta.freed == frame.delta.freed && delta.popped == frame.delta.popped,
                "WAL allocator metadata")?;
            for (id, pos) in frame.pages {
                check(index.pages.get(&id) == Some(&(pos, delta.tx_id)), "WAL page index")?;
                pages += 1;
            }
            offset = frame.end;
            m = frame.meta;
        }
        check(offset == index.end && pages == index.pages.len(), "WAL index coverage")?;
    }
    check(MetaPage::encode(&m, 0).0 == MetaPage::encode(&view.meta, 0).0,
        "published state does not match replay")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a store that syncs whole files, a strict commit writes a bounded part of the log, and
    /// every commit is there after a power cut, also one right after a new segment began.
    #[test]
    fn whole_file_syncs_stay_small_as_the_log_grows() -> Result<()> {
        const SIZE: usize = 4072 * 24;
        let fs = Arc::new(FaultInjectingFs::with_caps(FsCaps::makepad_store(), 1));
        let db = Profile::open(fs.clone())?.create(b"s", b"d", Config::default(), |_| Ok(()))?;
        let reopen = || Profile::open(Arc::new(fs.power_cut()))?.open_db(b"s", b"d", Config::default(), None);
        let put = |n: u32, durability| -> Result<()> {
            let mut tx = db.write()?;
            tx.put(&n.to_be_bytes(), &[n as u8; SIZE])?;
            tx.commit(durability)?;
            Ok(())
        };
        let segments = || db.coord.lock().unwrap().published.wal_chain.len();
        let mut last = segments();
        for n in 0..12 {
            fs.clear_events();
            put(n, Durability::Strict)?;
            let synced: Vec<_> = fs.events().into_iter().filter(|e| e.op == Op::Sync).map(|e| e.path).collect();
            assert_eq!(synced.len(), 1, "commit {n} syncs one file: {synced:?}");
            assert!(fs.open_read_only(&synced[0])?.len()? <= WHOLE_FILE_SEGMENT + (128 << 10));
            let began = segments() != last;
            last = segments();
            if began && last == 2 || n == 11 {
                let db = reopen()?;
                db.verify()?;
                let snap = db.snapshot()?;
                for k in 0..=n { assert_eq!(snap.get(&k.to_be_bytes())?, Some(vec![k as u8; SIZE])); }
            }
        }
        assert!(last > 2, "{last} segments");
        // Unsynced commits stay in one segment: the log never forks past what is durable.
        for n in 12..18 { put(n, Durability::Relaxed)?; }
        assert!(segments() <= last + 1);
        reopen()?.verify()?;
        put(18, Durability::Strict)?;
        assert_eq!(reopen()?.snapshot()?.get(&17u32.to_be_bytes())?, Some(vec![17; SIZE]));
        db.checkpoint()?;
        db.verify()?;
        assert_eq!(reopen()?.snapshot()?.get(&18u32.to_be_bytes())?, Some(vec![18; SIZE]));
        // Other stores append to one segment, as before.
        let fs = Arc::new(FaultInjectingFs::new());
        let db = Profile::open(fs)?.create(b"s", b"d", Config::default(), |_| Ok(()))?;
        for n in 0..8u32 {
            let mut tx = db.write()?;
            tx.put(&n.to_be_bytes(), &[1; SIZE])?;
            tx.commit(Durability::Strict)?;
        }
        assert_eq!(db.coord.lock().unwrap().published.wal_chain.len(), 1);
        Ok(())
    }

    #[test]
    fn replay_rejects_checksummed_overflow_cycle() -> Result<()> {
        let fs = Arc::new(FaultInjectingFs::new());
        let profile = Profile::open(fs.clone())?;
        let db = profile.create(b"s", b"d", Config::default(), |_| Ok(()))?;
        let mut tx = db.write()?;
        tx.put(b"k", &[7; 4072*2])?;
        tx.commit(Durability::Strict)?;
        let disk = Arc::new(fs.power_cut());
        let file = disk.open_page_file(&format!("{}/w.2", db.dir), false)?;
        let mut frame = vec![0; (file.len()? - BLOCK) as usize];
        file.read_exact_at(&mut frame, BLOCK)?;
        let mut head = 0;
        let mut tail = 0;
        for i in 0..3 {
            let at = 112 + i*4104;
            if frame[at+8] == 3 {
                if get64(&frame, at+24) == 0 { tail = at }
                else { head = get64(&frame, at) }
            }
        }
        assert!(head >= 2 && tail >= 112);
        let id = get64(&frame, tail);
        let p: &mut Page = (&mut frame[tail+8..tail+4104]).try_into().unwrap();
        put64(p, 16, head);
        seal(p, &db.uuid, id, 2);
        let end = 112 + 3*4104;
        let mut sha = digest(&db.uuid, 2);
        sha.update(&frame[..end]);
        frame[end..end+32].copy_from_slice(&sha.finish());
        file.write_all_at(&frame, BLOCK)?;
        file.durable_sync()?;
        let recovered = Profile::open(disk)?;
        assert!(matches!(recovered.open_db(b"s", b"d", Config::default(), None),
            Err(StoreError::Corrupt(_))));
        Ok(())
    }
}
