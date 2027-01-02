//! A desktop image can share bytes with a standalone predecessor. The
//! catalog pins both files. Reconstruct the exact sealed page, including
//! all hashes, before handing it to the ordinary reader. No delta chains.
#![forbid(unsafe_code)]

use super::pool_io::{pool_error, read_exact_at, PoolLayout};
use super::pool_pack::WireSha;
use relax_pool_wire::{fast::{BindingBlocks, FastBindingRow, FastBindings, FastColdRow, FastLaunch, FastRows, BLOCK_SIZE},
    frame, index::Section, page::{PageEntry, PageLayout, PageTables}, proofs::ProofColumn, to_usize,
    FileId16, MappedBytes, PoolError, PoolFile, PoolFileKind, WireError, WireReader, WireWriter};
use std::fs::File;
use std::sync::{Arc, OnceLock};

const MAGIC: &[u8; 8] = b"RLXDIFF1";
const HEADER: usize = MAGIC.len() + FileId16::LEN + 8;
const BLOCK: usize = 16 * BLOCK_SIZE;

fn invalid() -> WireError { WireError::Invalid { field: "desktop index delta" } }

pub(super) struct Delta {
    pub len: u64,
    pub base: Arc<File>,
    pub base_id: FileId16,
    bytes: OnceLock<Arc<dyn MappedBytes>>,
}

struct Image(Vec<u8>);

impl AsRef<[u8]> for Image {
    fn as_ref(&self) -> &[u8] { &self.0 }
}

impl MappedBytes for Image {}

fn mapped(file: &File) -> Result<crate::pack::Bytes, PoolError> {
    let len = to_usize(file.metadata().map_err(pool_error)?.len(), "desktop index")?;
    if len == 0 || len > isize::MAX as usize { return Err(invalid().into()); }
    crate::pack::map_range(file, 0, len).and_then(|(map, _)| map).ok_or(PoolError::NoSpace)
}

impl Delta {
    pub fn open(layout: &PoolLayout, file: &File, stored: u64) -> Result<Option<Self>, PoolError> {
        if stored < HEADER as u64 { return Ok(None); }
        let mut bytes = [0; HEADER];
        read_exact_at(file, 0, &mut bytes).map_err(pool_error)?;
        let mut r = WireReader::new(&bytes);
        if r.take(MAGIC.len())? != MAGIC { return Ok(None); }
        let id = FileId16(r.array()?);
        let len = r.u64()?;
        let base = File::open(layout.file(PoolFile { kind: PoolFileKind::Index, id })).map_err(pool_error)?;
        let size = base.metadata().map_err(pool_error)?.len();
        let mut head = [0; MAGIC.len()];
        read_exact_at(&base, 0, &mut head).map_err(pool_error)?;
        if head == *MAGIC || id.is_zero() || len <= stored || len > size.saturating_add(stored.saturating_mul(frame::LZ4_MAX_EXPANSION)) {
            return Err(invalid().into());
        }
        Ok(Some(Self { len, base: Arc::new(base), base_id: id, bytes: OnceLock::new() }))
    }

    /// The same open base, with no image made of it yet.
    pub fn again(&self) -> Self { Self { len: self.len, base: self.base.clone(), base_id: self.base_id, bytes: OnceLock::new() } }

    pub fn bytes(&self, file: &File) -> Result<Arc<dyn MappedBytes>, PoolError> {
        if let Some(image) = self.bytes.get() { return Ok(image.clone()); }
        let (patch, base) = (mapped(file)?, mapped(&self.base)?);
        if base.starts_with(MAGIC) { return Err(invalid().into()); }
        super::pool_publish::staging_room(self.len)?;
        let image = Image(decode(&patch[HEADER..], &base, to_usize(self.len, "desktop index")?)?);
        Ok(self.bytes.get_or_init(|| Arc::new(image)).clone())
    }
}

// Copies refer only to the base. XOR leaves small changes to ordinals
// and offsets compressible. Non-overlap bounds the total work per block.
fn restore(mut patch: WireReader<'_>, base: &[u8], out: &mut [u8]) -> Result<(), WireError> {
    let len = patch.u32()? as usize;
    if len > patch.remaining().saturating_mul(frame::LZ4_MAX_EXPANSION as usize) || len > out.len() * 2 {
        return Err(invalid());
    }
    let mut raw = vec![0; len];
    frame::lz4_decode(patch.take(patch.remaining())?, &[], &mut raw)?;
    let mut r = WireReader::new(&raw);
    out.copy_from_slice(r.take(out.len())?);
    let mut end = 0usize;
    let mut prev = 0u32;
    while r.remaining() != 0 {
        let start = end.checked_add(r.u32()? as usize).ok_or(invalid())?;
        let src = prev.wrapping_add(r.u32()?) as usize;
        let n = r.u32()? as usize;
        if n == 0 { return Err(invalid()); }
        prev = (src as u32).wrapping_add(n as u32);
        end = start.checked_add(n).ok_or(invalid())?;
        let old = base.get(src..).and_then(|b| b.get(..n)).ok_or(invalid())?;
        let new = out.get_mut(start..end).ok_or(invalid())?;
        for (byte, old) in new.iter_mut().zip(old) { *byte ^= old; }
    }
    Ok(())
}

fn decode(bytes: &[u8], base: &[u8], len: usize) -> Result<Vec<u8>, PoolError> {
    let mut r = WireReader::new(bytes);
    let mut blocks = Vec::new();
    let mut total = 0usize;
    while r.remaining() != 0 {
        let n = r.u32()? as usize;
        let stored = r.u32()? as usize;
        if n == 0 || n > BLOCK || total.checked_add(n).is_none_or(|v| v > len) { return Err(invalid().into()); }
        blocks.push((n, r.take(stored)?));
        total += n;
    }
    if total != len || len == 0 { return Err(invalid().into()); }
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|_| PoolError::NoSpace)?;
    out.resize(len, 0);
    let per = blocks.len().div_ceil(super::image_workers().max(1));
    crate::pool::scope(|scope| {
        let mut jobs = Vec::new();
        let mut dest = out.as_mut_slice();
        for group in blocks.chunks(per) {
            let (mut region, tail) = dest.split_at_mut(group.iter().map(|(n, _)| *n).sum());
            dest = tail;
            jobs.push(scope.spawn(move || {
                for &(n, bytes) in group {
                    let (part, rest) = region.split_at_mut(n);
                    restore(WireReader::new(bytes), base, part)?;
                    region = rest;
                }
                Ok::<_, WireError>(())
            }));
        }
        for job in jobs { job.join().map_err(|_| invalid())??; }
        Ok::<_, WireError>(())
    })?;
    Ok(out)
}

#[derive(Clone, Copy)]
struct Span {
    start: usize,
    src: usize,
    len: usize,
}

impl Span {
    fn append(self, spans: &mut Vec<Span>) {
        if let Some(last) = spans.last_mut() {
            if last.start + last.len == self.start && last.src + last.len == self.src {
                last.len += self.len;
                return;
            }
        }
        spans.push(self);
    }
}

struct Patch {
    raw: Vec<u8>,
    end: usize,
    prev: u32,
}

impl Patch {
    fn copy(&mut self, start: usize, src: usize, len: usize, base: &[u8]) {
        if len < 16 { return; }
        for (b, a) in self.raw[start..start + len].iter_mut().zip(&base[src..src + len]) { *b ^= a; }
        // Relative offsets make an entire shifted run of rows cheap.
        self.raw.extend_from_slice(&((start - self.end) as u32).to_le_bytes());
        self.raw.extend_from_slice(&(src as u32).wrapping_sub(self.prev).to_le_bytes());
        self.raw.extend_from_slice(&(len as u32).to_le_bytes());
        self.prev = (src + len) as u32;
        self.end = start + len;
    }

    // Sorted lookup keys, descriptor streams and compressed tables move by
    // slightly different amounts after an insertion. Sample the old range,
    // then extend matching words both ways. A collision costs space only.
    fn match_bytes(&mut self, data: &[u8], base: &[u8], at: usize, limit: usize) {
        let start = at.saturating_sub(BLOCK / 4);
        let end = limit.min(at + data.len() + BLOCK / 4);
        if start >= end || data.len() < 32 { return; }
        let hash = |b: &[u8]| {
            let word = u64::from_le_bytes(*b.first_chunk().unwrap());
            (word.wrapping_mul(0x9e3779b97f4a7c15) >> 47) as usize
        };
        let mut table = vec![u32::MAX; 1 << 17];
        for i in (start..end.saturating_sub(7)).step_by(19) {
            table[hash(&base[i..])] = i as u32;
        }
        let mut i = 0;
        while i + 8 <= data.len() {
            let src = table[hash(&data[i..])] as usize;
            if src == u32::MAX as usize || data[i..i+8] != base[src..src+8] {
                i += 1 + ((i - self.end) / 128).min(15);
                continue;
            }
            let mut n = 8;
            while i + n + 8 <= data.len() && src + n + 8 <= end && data[i+n..i+n+8] == base[src+n..src+n+8] { n += 8; }
            while i + n < data.len() && src + n < end && data[i+n] == base[src+n] { n += 1; }
            let mut back = 0;
            while i - back > self.end && src > back && data[i-back-1] == base[src-back-1] { back += 1; }
            if back + n >= 24 {
                self.copy(i - back, src - back, n + back, base);
                i += n;
            } else { i += 1; }
        }
    }
}

struct Piece<'a> {
    bytes: &'a [u8],
    matches: &'a [Span],
    at: usize,
    search: Option<(usize, usize)>,
}

impl Piece<'_> {
    fn write(&self, base: &[u8], out: &mut Vec<u8>) -> Result<(), WireError> {
        let n = self.bytes.len();
        let mut patch = Patch { raw: self.bytes.to_vec(), end: 0, prev: 0 };
        if let Some((at, limit)) = self.search {
            patch.match_bytes(self.bytes, base, at, limit);
        } else {
            for span in self.matches {
                let skip = self.at.saturating_sub(span.start);
                let from = span.start + skip - self.at;
                patch.copy(from, span.src + skip, (span.len - skip).min(n - from), base);
            }
        }
        out.put_u32(n as u32)?;
        let at = out.len();
        out.put_u32(0)?;
        out.put_u32(patch.raw.len() as u32)?;
        let len = frame::lz4_encode(&patch.raw, &[], out)? as u32;
        out[at..at + 4].copy_from_slice(&(len + 4).to_le_bytes());
        Ok(())
    }
}

fn pieces<'a>(out: &mut Vec<Piece<'a>>, bytes: &'a [u8], spans: &'a [Span], search: Option<(usize, usize)>) {
    for (i, chunk) in bytes.chunks(BLOCK).enumerate() {
        let at = i * BLOCK;
        let lo = spans.partition_point(|s| s.start + s.len <= at);
        let hi = spans.partition_point(|s| s.start < at + chunk.len());
        out.push(Piece { bytes: chunk, matches: &spans[lo..hi], at, search: search.map(|(offset, end)| (offset + at, end)) });
    }
}

/// Keep only plain bases, so lookup, reclamation and a branch switch
/// never have to traverse an edit chain.
pub(super) struct Base {
    pub entry: PageEntry,
    bytes: crate::pack::Bytes,
    tables: PageTables,
}

impl Base {
    pub fn open(layout: &PoolLayout, entry: PageEntry) -> Option<Self> {
        let file = PoolFile { kind: PoolFileKind::Index, id: entry.file };
        let bytes = crate::pack::Bytes::map(&layout.file(file))?;
        let tables = PageTables::open(&bytes, &entry, &WireSha).ok()?;
        if tables.row(Section::FastMetadata).is_none() || bytes.len() > u32::MAX as usize { return None; }
        Some(Self { entry, bytes, tables })
    }

    fn range(&self, section: Section) -> Result<(usize, usize), WireError> {
        let row = self.tables.row(section).ok_or(invalid())?;
        Ok((row.offset as usize, row.stored_end()? as usize))
    }

    fn bytes(&self, section: Section) -> Result<&[u8], WireError> {
        let (start, end) = self.range(section)?;
        self.bytes.get(start..end).ok_or(invalid())
    }

    // Follow the old page's authenticated slot directory. This is purely
    // a compression hint: the XOR always covers the new bytes verbatim.
    fn slots(&self, cold: &[u8]) -> Result<[Vec<Span>; 3], WireError> {
        let header = FastLaunch::decode(self.bytes(Section::FastLaunch)?)?.header;
        let old = FastRows::<FastColdRow>::decode(self.bytes(Section::FastColdIndex)?)?;
        let lookup = FastBindings::decode(self.bytes(Section::FastBindings)?, header.bindings)?;
        let (cold_at, _) = self.range(Section::FastColdIndex)?;
        let (name_at, name_end) = self.range(Section::FastNames)?;
        let (bindings, proof_end) = self.range(Section::FastBindings)?;
        let hydration = self.tables.row(Section::ColdHydration).ok_or(invalid())?;
        let n = to_usize(hydration.raw_len, "page hashes")?;
        if n > 16 + (1 + (proof_end - bindings).div_ceil(BLOCK_SIZE)) * 32 { return Err(invalid()); }
        let mut hashes = vec![0; n];
        frame::lz4_decode(self.bytes(Section::ColdHydration)?, &[], &mut hashes)?;
        let blocks = BindingBlocks::decode(self.bytes(Section::FastBindings)?, header.bindings, &hashes)?;
        let proof_at = proof_end - blocks.proofs.len();
        let proof_end = proof_at + ProofColumn::decode(blocks.proofs)?.certs.len();
        let rows = FastRows::<FastColdRow>::decode(cold)?;
        let per = rows.len().div_ceil(super::image_workers().max(1)).max(1);
        crate::pool::scope(|scope| {
            let jobs: Vec<_> = (0..rows.len()).step_by(per).map(|start| scope.spawn(move || {
                let mut spans: [Vec<Span>; 3] = Default::default();
                for i in start..rows.len().min(start + per) {
                    let row = rows.get(i)?;
                    let Some(slot) = lookup.direct_slot(&row.sym)? else { continue };
                    let prior = old.get(slot as usize)?;
                    if prior.sym != row.sym { return Err(invalid()); }
                    Span { start: i * FastColdRow::LEN, src: cold_at + slot as usize * FastColdRow::LEN, len: FastColdRow::LEN }.append(&mut spans[0]);
                    for (col, offset, old_offset, len, old_len, at, end) in [
                        (1, row.proof_off, prior.proof_off, row.proof_len, prior.proof_len, proof_at, proof_end),
                        (2, row.name_off, prior.name_off, row.name_len, prior.name_len, name_at, name_end),
                    ] {
                        if len == 0 || len != old_len { continue; }
                        relax_pool_wire::checked_range(old_offset, len.into(), (end - at) as u64, "index base range")?;
                        Span { start: offset as usize, src: at + old_offset as usize, len: len as usize }.append(&mut spans[col]);
                    }
                }
                Ok::<_, WireError>(spans)
            })).collect();
            let mut spans: [Vec<Span>; 3] = Default::default();
            for job in jobs {
                for (all, part) in spans.iter_mut().zip(job.join().map_err(|_| invalid())??) { all.extend(part); }
            }
            Ok(spans)
        })
    }

    // A changed target ordinal must not hide a match in the sorted
    // symbol directory. Merge the two streams by their full keys.
    fn directory(&self, index: &[u8]) -> Result<(Vec<Span>, usize), WireError> {
        let header = FastLaunch::decode(self.bytes(Section::FastLaunch)?)?.header;
        let old_len = FastBindings::index_len(header.bindings)?;
        let old = self.bytes(Section::FastBindings)?.get(..old_len).ok_or(invalid())?;
        let (offset, _) = self.range(Section::FastBindings)?;
        let prefix = FastBindings::index_len(0)?;
        let mut spans = vec![Span { start: 0, src: offset, len: prefix }];
        let (mut i, mut j) = (prefix, prefix);
        while i < index.len() && j < old.len() {
            let new_key = index.get(i..i + 32).ok_or(invalid())?;
            let old_key = old.get(j..j + 32).ok_or(invalid())?;
            let cmp = new_key.cmp(old_key);
            if cmp.is_eq() {
                Span { start: i, src: offset + j, len: FastBindingRow::LEN }.append(&mut spans);
            }
            if !cmp.is_gt() { i += FastBindingRow::LEN; }
            if !cmp.is_lt() { j += FastBindingRow::LEN; }
        }
        Ok((spans, old_len))
    }

    pub fn encode(&self, head: &[u8], layout: &PageLayout<'_>, lookup_len: usize, external_len: usize) -> Result<Vec<u8>, WireError> {
        if layout.file_len() > u32::MAX as u64 { return Err(invalid()); }
        let cold = layout.sections().find(|(_, s)| s.section == Section::FastColdIndex).ok_or(invalid())?.1;
        let [rows, proofs, names] = self.slots(cold.bytes)?;
        let mut chunks = Vec::new();
        let bindings = layout.sections().find(|(_, s)| s.section == Section::FastBindings).ok_or(invalid())?.1;
        let (index, external) = bindings.bytes.split_at_checked(lookup_len).ok_or(invalid())?;
        let (directory, old_len) = self.directory(index)?;
        pieces(&mut chunks, head, &[], None);
        let mut pos = head.len();
        const ZERO: &[u8] = &[0; relax_pool_wire::page::FAST_ALIGN as usize];
        for (off, s) in layout.sections() {
            let start = off as usize;
            while pos < start {
                let n = (start - pos).min(ZERO.len());
                pieces(&mut chunks, &ZERO[..n], &[], None);
                pos += n;
            }
            let search = self.range(s.section).ok();
            match s.section {
                Section::FastBindings => {
                    let (plan, tail) = external.split_at_checked(external_len).ok_or(invalid())?;
                    pieces(&mut chunks, index, &directory, None);
                    pieces(&mut chunks, plan, &[], search.map(|(at, end)| (at + old_len, end)));
                    // Shared reads and their numbers have no slot. Look for them near the same
                    // place before the end of the old column.
                    let shared = tail.len() - ProofColumn::decode(tail)?.certs.len();
                    let (certs, shared) = tail.split_at(tail.len() - shared);
                    pieces(&mut chunks, certs, &proofs, None);
                    pieces(&mut chunks, shared, &[], search.map(|(at, end)| (end.saturating_sub(shared.len()).max(at), end)));
                }
                Section::FastColdIndex => pieces(&mut chunks, s.bytes, &rows, None),
                Section::FastNames => pieces(&mut chunks, s.bytes, &names, None),
                _ => pieces(&mut chunks, s.bytes, &[], search),
            }
            pos = start + s.bytes.len();
        }
        let per = chunks.len().div_ceil(super::image_workers().max(1));
        let base = &*self.bytes;
        let mut out = Vec::new();
        out.put(MAGIC)?;
        out.put(&self.entry.file.0)?;
        out.put_u64(layout.file_len())?;
        crate::pool::scope(|scope| {
            let jobs: Vec<_> = chunks.chunks(per).map(|group| scope.spawn(move || {
                let mut data = Vec::new();
                for chunk in group { chunk.write(base, &mut data)?; }
                Ok::<_, WireError>(data)
            })).collect();
            for job in jobs { out.extend_from_slice(&job.join().map_err(|_| invalid())??); }
            Ok::<_, WireError>(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_reorders_and_splits_spans_and_rejects_bad_ranges() {
        let base: Vec<_> = (0..4096).map(|i| (i * 43) as u8).collect();
        let mut page = vec![0; BLOCK + 64];
        let spans = [
            Span { start: 5, src: 2000, len: 256 },
            Span { start: BLOCK - 50, src: 99, len: 105 },
        ];
        for s in &spans {
            page[s.start..s.start+s.len].copy_from_slice(&base[s.src..s.src+s.len]);
        }
        page[17] ^= 0x71;
        let mut work = Vec::new();
        pieces(&mut work, &page, &spans, None);
        let mut bytes = Vec::new();
        for part in work { part.write(&base, &mut bytes).unwrap(); }
        assert_eq!(decode(&bytes, &base, page.len()).unwrap(), page);
        assert!(decode(&bytes[..bytes.len()-1], &base, page.len()).is_err());
        assert!(decode(&bytes, &base[..1024], page.len()).is_err());
        assert!(decode(&bytes, &base, page.len()-1).is_err());
        let mut data = base[..1024].to_vec();
        data.splice(101..206, [3, 5]);
        bytes.clear();
        Piece { bytes: &data, matches: &[], at: 0, search: Some((0, base.len())) }.write(&base, &mut bytes).unwrap();
        assert_eq!(decode(&bytes, &base, data.len()).unwrap(), data);
    }
}
