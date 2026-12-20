//! Store-local function identities. The writer numbers the pending rows only
//! after the ledger has accepted the batch, under the destination store's
//! lock. The new parts, updated head and code rows share one index commit.

use super::{compact_code, identity_hash, Cow, D, E, FxHashMap, NewEntry, Sip128, Store,
    KIND_CODE, KIND_IDENT, KIND_IDENT_HEAD, PENDING_VERSION};
use std::io;

pub(crate) const HEAD_KEY: u128 = u128::from_le_bytes(*b"relax-ident-head");
const HEAD_MAGIC: &[u8; 8] = b"RCIDHD01";
const PART_MAGIC: &[u8; 8] = b"RCIDNT01";
const HEADER: usize = 8 + 16 + 4 + 4;

pub(crate) fn part_key(table_id: u128, part: u32) -> u128 {
    let mut h = Sip128::new();
    h.str("ident-table");
    h.u128(table_id);
    h.u32(part);
    h.finish128()
}

struct Head {
    id: u128,
    parts: u32,
    len: u32,
}

impl Head {
    fn fresh(previous: u128) -> Self {
        use std::hash::BuildHasher;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let nonce = crate::pack::nonce();
        let mut h = Sip128::new();
        h.str("ident-lineage");
        h.u128(previous);
        h.u64(nonce);
        h.u64(std::collections::hash_map::RandomState::new().hash_one(nonce));
        h.u64(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let mut id = h.finish128().max(1);
        if id == previous { id = id.wrapping_add(1).max(1); }
        Self { id, parts: 0, len: 0 }
    }

    fn read(b: &[u8]) -> Option<Self> {
        let mut d = D { b, p: 0 };
        if d.take(8)? != HEAD_MAGIC { return None; }
        let head = Self { id: d.u128()?, parts: d.u32()?, len: d.u32()? };
        (d.p == b.len() && head.id != 0 && head.parts <= head.len).then_some(head)
    }

    fn entry(&self) -> NewEntry {
        let mut e = E(HEAD_MAGIC.to_vec());
        e.u128(self.id);
        e.u32(self.parts);
        e.u32(self.len);
        NewEntry { key: HEAD_KEY, kind: KIND_IDENT_HEAD, payload: e.0 }
    }

    /// The reader can use the valid prefix. The writer must also prove the
    /// entire committed suffix before assigning any new numbers.
    fn walk<B: AsRef<[u8]>>(&self, mut read: impl FnMut(u128) -> Option<B>,
        mut accept: impl FnMut(u128, Part, B) -> Option<()>) -> Option<()> {
        let mut first = 0;
        for p in 0..self.parts {
            let key = part_key(self.id, p);
            let b = read(key)?;
            let part = Part::read(b.as_ref(), self.id, first)?;
            first = part.end;
            if first > self.len { return None; }
            accept(key, part, b)?;
        }
        (first == self.len).then_some(())
    }
}

/// All byte bounds and the contiguous id range were checked at open.
struct Part {
    first: u32,
    end: u32,
    offsets: usize,
    arena: usize,
}

impl Part {
    fn read(b: &[u8], table_id: u128, first: u32) -> Option<Self> {
        let mut d = D { b, p: 0 };
        if d.take(8)? != PART_MAGIC || d.u128()? != table_id || d.u32()? != first { return None; }
        let count = d.u32()?;
        if count == 0 { return None; }
        let end = first.checked_add(count)?;
        d.take((count as usize).checked_mul(16)?)?;
        let offsets = d.p;
        if d.u32()? != 0 { return None; }
        let mut last = 0;
        for _ in 0..count {
            let at = d.u32()?;
            if at <= last { return None; }
            last = at;
        }
        if last as usize != b.len() - d.p { return None; }
        Some(Self { first, end, offsets, arena: d.p })
    }

    fn bytes<'a>(&self, b: &'a [u8], id: u32) -> Option<&'a [u8]> {
        let mut d = D { b, p: self.offsets + (id - self.first) as usize * 4 };
        let arena = b.get(self.arena..)?;
        arena.get(d.u32()? as usize..d.u32()? as usize)
    }
}

/// One directory per immutable mapping. The hashes and key arena remain
/// mapped, even when a whole-file store holds the parts in different runs.
#[derive(Default)]
pub(crate) struct IdentTable {
    id: u128,
    parts: Vec<(Part, usize)>,
}

impl IdentTable {
    pub(crate) fn open(store: &Store) -> Self {
        let mut table = Self::default();
        let Some((KIND_IDENT_HEAD, b)) = store.get_mapped_checked(HEAD_KEY) else { return table };
        let Some(head) = Head::read(b) else { return table };
        table.id = head.id;
        let _ = head.walk(|key| {
            let (KIND_IDENT, b) = store.get_mapped_checked(key)? else { return None };
            Some(b)
        }, |key, part, _| {
            let row = store.index.binary_search_by_key(&key, |e| e.key).ok()?;
            table.parts.push((part, row));
            Some(())
        });
        table
    }

    pub(super) fn table_id(&self) -> u128 { self.id }
    pub(super) fn len(&self) -> usize { self.parts.last().map_or(0, |(part, _)| part.end as usize) }

    fn part<'a>(&self, store: &'a Store, id: u32) -> Option<(&Part, &'a [u8])> {
        let i = self.parts.partition_point(|(part, _)| part.end <= id);
        let (part, row) = self.parts.get(i)?;
        Some((part, store.ident_part(*row)?))
    }

    pub(super) fn bytes<'a>(&self, store: &'a Store, id: u32) -> Option<&'a [u8]> {
        let (part, b) = self.part(store, id)?;
        part.bytes(b, id)
    }

    pub(super) fn hash(&self, store: &Store, id: u32) -> Option<u128> {
        let (part, b) = self.part(store, id)?;
        D { b, p: HEADER + (id - part.first) as usize * 16 }.u128()
    }
}

fn append_parts(mut head: Head, mut keys: &[&[u8]], entries: &mut Vec<NewEntry>) -> io::Result<()> {
    while !keys.is_empty() {
        let mut n = 0;
        let mut size = HEADER + 4;
        for key in keys {
            let next = size + 16 + 4 + key.len();
            // An unusually large single identity gets a run of its own.
            if n > 0 && next > crate::store::MAX_CODE_PAYLOAD { break; }
            if next > u32::MAX as usize { return Err(io::Error::other("identity exceeds store row size")); }
            size = next;
            n += 1;
        }
        let (chunk, rest) = keys.split_at(n);
        keys = rest;
        let mut e = E(Vec::with_capacity(size));
        e.0.extend_from_slice(PART_MAGIC);
        e.u128(head.id);
        e.u32(head.len);
        e.u32(n as u32);
        for b in chunk { e.u128(identity_hash(b)); }
        let mut offset = 0;
        e.u32(offset);
        for b in chunk { offset += b.len() as u32; e.u32(offset); }
        for b in chunk { e.0.extend_from_slice(b); }
        entries.push(NewEntry { key: part_key(head.id, head.parts), kind: KIND_IDENT, payload: e.0 });
        head.parts += 1;
        head.len += n as u32;
    }
    entries.push(head.entry());
    Ok(())
}

pub(crate) fn intern_batch(entries: &mut Vec<NewEntry>, index: &[crate::store::Ix], removed: &mut std::collections::HashSet<u128>,
    mut previous: impl FnMut(u128, u32) -> Option<Vec<u8>>) -> io::Result<()> {
    let pending = |e: &NewEntry| e.kind == KIND_CODE && e.payload.starts_with(&PENDING_VERSION.to_le_bytes());
    if !entries.iter().any(pending) { return Ok(()); }

    let mut parts = Vec::new();
    let rows = index.iter().filter(|e| e.logical_kind() == KIND_IDENT);
    let root = previous(HEAD_KEY, KIND_IDENT_HEAD).and_then(|b| Head::read(&b));
    let prior = root.as_ref().map_or(0, |h| h.id);
    let old = root.and_then(|head| {
        // Even a checksummed head can be stale. Count the physical rows
        // before extending it, including missing runs and unreadable parts.
        if rows.clone().count() != head.parts as usize { return None; }
        head.walk(|key| previous(key, KIND_IDENT), |_, part, b| {
            parts.push((part, b));
            Some(())
        })?;
        Some(head)
    });
    let head = old.unwrap_or_else(|| {
        // A missing suffix can still have surviving code rows. Never reuse
        // their ids under the old table id, even after a later compaction.
        removed.extend(rows.map(|e| e.key));
        parts.clear();
        Head::fresh(prior)
    });
    let mut ids = FxHashMap::<Cow<'_, [u8]>, u32>::with_capacity_and_hasher(head.len as usize, Default::default());
    for (part, b) in &parts {
        for id in part.first..part.end {
            let key = part.bytes(b, id).ok_or_else(|| io::Error::other("invalid stored identity"))?;
            ids.insert(Cow::Borrowed(key), id);
        }
    }
    let mut next = head.len;
    for e in entries.iter_mut().filter(|e| pending(e)) {
        e.payload = compact_code(&e.payload, head.id, |key| {
            if let Some(&id) = ids.get(key) { return Some(id); }
            if key.is_empty() { return None; }
            let id = next;
            next = next.checked_add(1)?;
            ids.insert(Cow::Owned(key.to_vec()), id);
            Some(id)
        }).ok_or_else(|| io::Error::other("cannot intern code identities"))?;
    }
    if next == head.len && head.id == prior { return Ok(()); }
    let mut keys = vec![&[][..]; (next - head.len) as usize];
    for (key, &id) in &ids {
        if id >= head.len { keys[(id - head.len) as usize] = key.as_ref(); }
    }
    append_parts(head, &keys, entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{expand_code, CertSpec, IdentView, KeyKind, PcSection, KIND_MANIFEST, TIER_O3};
    use crate::store::{append, append_ledgered, KIND_REMOVED};
    use std::{io::{Seek, SeekFrom, Write}, path::PathBuf, sync::Arc};

    fn test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("relax-ident-{}-{}", std::process::id(), crate::pack::nonce()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn key_bytes(k: u128) -> Vec<u8> {
        let mut b = E::default();
        b.u8(KeyKind::Inst as u8);
        b.u128(1);
        b.u128(k);
        b.u32(0);
        b.0
    }

    fn row(key: u128, inlined: &[u128]) -> NewEntry {
        let mut e = E::default();
        e.u32(PENDING_VERSION);
        super::super::write_features(&mut e, 1);
        e.str("host");
        e.u8(TIER_O3);
        e.u32(inlined.len() as u32);
        for &k in inlined { e.bytes(&key_bytes(k)); }
        e.u32(0);
        e.u32(0);
        CertSpec::default().write(&mut e);
        e.bytes(&[1, 2, 3, 4]);
        let pointer = e.0.len();
        e.u32(0);
        e.u32(0);
        let sites_at = e.0.len();
        PcSection::new(vec![], vec![]).write_header(&mut e).unwrap();
        let tail = (e.0.len() - sites_at) as u32;
        e.0[pointer..pointer + 4].copy_from_slice(&tail.to_le_bytes());
        NewEntry { key, kind: KIND_CODE, payload: e.0 }
    }

    fn expanded(st: &Arc<Store>, key: u128) -> Option<Vec<u8>> {
        let (KIND_CODE, b) = st.get_payload_checked(key)? else { return None };
        expand_code(&b, &IdentView::open(st.clone()))
    }

    #[test]
    fn identity_parts_survive_reopen_rewrite_and_ledger_refusal() {
        let dir = test_dir();
        let path = dir.join("shared.rcs");
        let overlay = dir.join("checkout.rcs");
        append(&path, vec![row(1, &[10, 11])], false).unwrap();
        let st = Store::open(&path).unwrap();
        let id = st.ident_table().table_id();
        assert_ne!(id, 0);
        let first = st.get_mapped_checked(part_key(id, 0)).unwrap().1.to_vec();
        drop(st);
        append(&path, vec![row(2, &[11, 12])], false).unwrap();
        // Force an index-capacity rewrite, retaining all parts verbatim.
        append(&path, (100..400).map(|key| NewEntry { key, kind: KIND_MANIFEST, payload: vec![1] }).collect(), false).unwrap();
        let st = Arc::new(Store::open(&path).unwrap());
        let table = st.ident_table();
        assert_eq!((table.table_id(), table.parts.len(), table.len()), (id, 2, 3));
        assert_eq!(st.get_mapped_checked(part_key(id, 0)).unwrap().1, first);
        for i in 0..3 {
            let b = key_bytes(10 + i as u128);
            assert_eq!(table.bytes(&st, i), Some(b.as_slice()));
            assert_eq!(table.hash(&st, i), Some(identity_hash(&b)));
        }
        assert_eq!(expanded(&st, 1), Some(row(1, &[10, 11]).payload));
        assert_eq!(expanded(&st, 2), Some(row(2, &[11, 12]).payload));
        let back = append_ledgered(&path, vec![row(3, &[12])], 0, &mut |_| None).unwrap().unwrap();
        drop(st);
        append(&overlay, vec![row(4, &[])], false).unwrap();
        let other_id = Store::open(&overlay).unwrap().ident_table().table_id();
        assert_ne!(other_id, 0);
        assert_ne!(other_id, id);
        append(&overlay, back, false).unwrap();
        let st = Arc::new(Store::open(&overlay).unwrap());
        assert_eq!(st.ident_table().table_id(), other_id);
        assert_eq!(st.ident_table().bytes(&st, 0), Some(key_bytes(12).as_slice()));
        assert_eq!(expanded(&st, 3), Some(row(3, &[12]).payload));
        assert_eq!(expanded(&st, 4), Some(row(4, &[]).payload));
        drop(st);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn identity_corrupt_tail_stops_before_it_and_never_reuses_ids() {
        let dir = test_dir();
        let path = dir.join("local.rcs");
        append(&path, vec![row(1, &[1])], false).unwrap();
        append(&path, vec![row(2, &[2, 3])], false).unwrap();
        append(&path, vec![row(3, &[4])], false).unwrap();
        let st = Store::open(&path).unwrap();
        let id = st.ident_table().table_id();
        let key = part_key(id, 1);
        let part = st.get_mapped_checked(key).unwrap().1.to_vec();
        let mut wrong = st.get_payload_checked(1).unwrap().1.into_owned();
        wrong[4] ^= 1;
        drop(st);
        append(&path, vec![NewEntry { key: 4, kind: KIND_CODE, payload: wrong }], false).unwrap();
        let check = || {
            let st = Arc::new(Store::open(&path).unwrap());
            assert_eq!((st.ident_table().table_id(), st.ident_table().len()), (id, 1));
            assert_eq!(expanded(&st, 1), Some(row(1, &[1]).payload));
            for k in 2..=4 { assert!(expanded(&st, k).is_none()); }
        };
        // Recompute Ix.sum for malformed frames so the structural checks run.
        for at in [0, 8, 24, 28, HEADER + 32, HEADER + 36, HEADER + 40] {
            let mut payload = part.clone();
            payload[at] ^= 0xff;
            append(&path, vec![NewEntry { key, kind: KIND_IDENT, payload }], false).unwrap();
            check();
        }
        append(&path, vec![NewEntry { key, kind: KIND_IDENT, payload: part }], false).unwrap();
        let st = Store::open(&path).unwrap();
        assert_eq!(st.ident_table().len(), 4);
        let off = st.index.iter().find(|e| e.key == key).unwrap().off;
        drop(st);
        let mut f = std::fs::OpenOptions::new().write(true).open(crate::store::current(&path)).unwrap();
        f.seek(SeekFrom::Start(off + HEADER as u64)).unwrap();
        f.write_all(&[0; 16]).unwrap();
        drop(f);
        check();
        append(&path, vec![row(5, &[10, 11, 12, 13])], false).unwrap();
        let st = Arc::new(Store::open(&path).unwrap());
        assert_ne!(st.ident_table().table_id(), id);
        assert!(expanded(&st, 2).is_none());
        assert_eq!(expanded(&st, 5), Some(row(5, &[10, 11, 12, 13]).payload));
        let shortened = Head { id: st.ident_table().table_id(), parts: 0, len: 0 };
        drop(st);
        append(&path, vec![shortened.entry()], false).unwrap();
        append(&path, vec![row(6, &[20, 21, 22, 23])], false).unwrap();
        let st = Arc::new(Store::open(&path).unwrap());
        assert_ne!(st.ident_table().table_id(), shortened.id);
        assert!(expanded(&st, 5).is_none());
        assert_eq!(expanded(&st, 6), Some(row(6, &[20, 21, 22, 23]).payload));
        assert_eq!(st.index.iter().filter(|e| e.kind == KIND_IDENT).count(), 1);
        drop(st);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn identity_whole_file_run_compaction_preserves_lineage() {
        isolated_test!(identity_whole_file_run_compaction_preserves_lineage);
        let _whole = crate::store::tests::whole_file_commits();
        let dir = test_dir();
        let path = dir.join("app.rcs");
        let filler = |key| NewEntry { key, kind: KIND_MANIFEST, payload: vec![0; 4 << 20] };
        append(&path, vec![row(1, &[10, 11]), filler(2)], false).unwrap();
        append(&path, vec![filler(3)], false).unwrap();
        let old = Arc::new(Store::open(&path).unwrap());
        let id = old.ident_table().table_id();
        let run = old.run_files().next().unwrap();
        append(&path, vec![NewEntry { key: 2, kind: KIND_REMOVED, payload: Vec::new() }, row(4, &[11, 12])], false).unwrap();
        let st = Arc::new(Store::open(&path).unwrap());
        assert_ne!(st.run_files().next().unwrap(), run);
        assert_eq!((st.ident_table().table_id(), st.ident_table().len()), (id, 3));
        assert_eq!(expanded(&old, 1), Some(row(1, &[10, 11]).payload));
        assert_eq!(expanded(&st, 1), Some(row(1, &[10, 11]).payload));
        assert_eq!(expanded(&st, 4), Some(row(4, &[11, 12]).payload));
        drop((old, st));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
