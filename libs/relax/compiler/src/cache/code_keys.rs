//! The code-key index of a code store: a raw table, independent of the startup image, from
//! a key's hash to its code row.

use super::*;
use std::sync::Arc;

// Optional raw index in a code store, independent of the startup image. The
// header names the identity's crate, its inputs and the total number of rows.
// Each part repeats it so no prefix of a torn table is used.
const KEYS_MAGIC: &[u8; 8] = b"RCKEYS01";
const KEYS_HEADER: usize = 8 + 16 + 16 + 8;
const KEYS_PER_PART: usize = (crate::store::MAX_CODE_PAYLOAD - KEYS_HEADER) / 32;

fn keys_part(ident: u128, part: usize) -> u128 {
    let mut h = Sip128::new();
    h.str("code-key-index");
    h.u128(ident);
    h.u64(part as u64);
    h.finish128()
}

fn keys_header(b: &[u8]) -> Option<(u128, u128, usize)> {
    let mut d = D { b, p: 0 };
    if d.take(8)? != KEYS_MAGIC { return None; }
    Some((d.u128()?, d.u128()?, usize::try_from(d.u64()?).ok()?))
}

fn row_hash(row: &[u8; 32]) -> u128 { u128::from_le_bytes(row[..16].try_into().unwrap()) }
fn row_key(row: &[u8; 32]) -> u128 { u128::from_le_bytes(row[16..].try_into().unwrap()) }

fn key_rows(b: &[u8], header: (u128, u128, usize), part: usize) -> Option<&[[u8; 32]]> {
    if keys_header(b)? != header { return None; }
    let n = header.2.checked_sub(part.checked_mul(KEYS_PER_PART)?)?.min(KEYS_PER_PART);
    let (rows, rest) = b[KEYS_HEADER..].as_chunks::<32>();
    (n != 0 && rows.len() == n && rest.is_empty() && rows.windows(2).all(|p| row_hash(&p[0]) < row_hash(&p[1]))).then_some(rows)
}

/// Only store and row numbers survive opening. Replacing a whole-file
/// checkpoint can retire its mapping even while this cache stays alive.
#[derive(Clone)]
pub(super) struct CodeKeys {
    store: u32,
    generation: u64,
    parts: Vec<(u128, usize, u64)>,
}

impl CodeKeys {
    pub(super) fn lookup(&self, stores: &[Arc<Store>], hash: u128, winner: impl FnOnce(u128) -> Option<(u32, u32)>) -> Option<CodeRow> {
        let st = stores.get(self.store as usize)?;
        if st.generation != self.generation { return None; }
        let p = self.parts.partition_point(|&(first, ..)| first <= hash).checked_sub(1)?;
        let (_, i, sum) = self.parts[p];
        let ix = st.index.get(i)?;
        if ix.sum != sum || ix.kind != KIND_CODE_KEYS { return None; }
        let (_, b) = st.get_mapped_at(i, ix.key)?;
        let (rows, _) = b.get(KEYS_HEADER..)?.as_chunks::<32>();
        let key = row_key(&rows[rows.binary_search_by_key(&hash, row_hash).ok()?]);
        let at = winner(key)?;
        valid_code_row(stores, key, at).then_some(CodeRow { key, at, table: self.store })
    }
}

impl Cache {
    // A code-store name only covers the view. Include the bodies, late text,
    // bindings and checkout policy of every crate a key in this group can name.
    fn code_keys_proof(&self, dom: u32) -> Option<u128> {
        let mut h = Sip128::new();
        h.str("code-key-inputs");
        h.u128(self.cfg);
        h.u128(self.sealed_key);
        if !*self.sealed.get(dom as usize)? { h.u128(self.anchors_key); }
        let set = self.crate_closure.get(dom as usize)?;
        for (c, &id) in self.crate_ident.iter().enumerate() {
            if set.get(c / 64)? >> (c % 64) & 1 == 0 { continue; }
            h.u128(id);
            h.u8(*self.sealed.get(c)? as u8);
            h.u128(self.fp_now(c)?);
            h.u128(*self.view.get(c)?);
            h.u128(*self.iface.get(c)?);
        }
        Some(h.finish128())
    }

    pub(super) fn open_code_keys(&mut self, st: &Store, si: u32, ei: usize, shared: bool) -> Option<()> {
        let key = st.index[ei].key;
        let (KIND_CODE_KEYS, first) = st.get_mapped_checked(key)? else { return None };
        let header @ (ident, proof, n) = keys_header(first)?;
        let dom = *self.crate_by_ident.get(&ident)?;
        if key != keys_part(ident, 0) || n == 0 || self.code_keys_proof(dom)? != proof
            || shared && !*self.sealed.get(dom as usize)? { return None; }
        let mut parts = Vec::new();
        let mut last = None;
        for p in 0..n.div_ceil(KEYS_PER_PART) {
            let (i, b) = if p == 0 { (ei, first) } else {
                let k = keys_part(ident, p);
                let i = st.index.binary_search_by_key(&k, |e| e.key).ok()?;
                let (KIND_CODE_KEYS, b) = st.get_mapped_checked(k)? else { return None };
                (i, b)
            };
            let rows = key_rows(b, header, p)?;
            let start = row_hash(rows.first()?);
            if last.is_some_and(|end| end >= start) { return None; }
            parts.push((start, i, st.index[i].sum));
            last = Some(row_hash(rows.last()?));
        }
        self.link_symbols = None;
        Arc::make_mut(&mut self.code_keys).entry(dom).or_default().push(CodeKeys { store: si, generation: st.generation, parts });
        Some(())
    }

    pub(super) fn append_code_keys(&self, entries: &mut Vec<NewEntry>, keys: &FxHashMap<u128, (u32, u128)>) {
        let mut groups = FxHashMap::<u32, Vec<(u128, u128)>>::default();
        for e in entries.iter().filter(|e| e.kind == KIND_CODE && !e.payload.is_empty()) {
            if let Some(&(dom, hash)) = keys.get(&e.key) {
                groups.entry(dom).or_default().push((hash, e.key));
            }
        }
        for (dom, rows) in groups {
            let Some(proof) = self.code_keys_proof(dom) else { continue };
            let ident = self.crate_ident[dom as usize];
            let mut out = E(Vec::with_capacity(KEYS_HEADER + rows.len() * 32));
            out.0.extend_from_slice(KEYS_MAGIC);
            out.u128(ident);
            out.u128(proof);
            out.u64(rows.len() as u64);
            for (hash, key) in rows { out.u128(hash); out.u128(key); }
            entries.push(NewEntry { key: keys_part(ident, 0), kind: KIND_CODE_KEYS, payload: out.0 });
        }
    }
}

/// Fold earlier spills into this checkpoint on the writer, under the same
/// lock as the code. An unreadable or differently keyed table contributes nothing.
pub(crate) fn merge_code_keys(entries: &mut Vec<NewEntry>, mut previous: impl FnMut(u128) -> Option<Vec<u8>>) {
    let mut extra = Vec::new();
    for e in entries.iter_mut().filter(|e| e.kind == KIND_CODE_KEYS) {
        let Some((ident, proof, n)) = keys_header(&e.payload) else { continue };
        if e.key != keys_part(ident, 0) || n == 0 || n.checked_mul(32) != Some(e.payload.len() - KEYS_HEADER) { continue; }
        let mut rows = e.payload[KEYS_HEADER..].as_chunks::<32>().0.to_vec();
        let merged = (|| {
            let mut part = previous(e.key)?;
            let header @ (id, stamp, count) = keys_header(&part)?;
            if (id, stamp) != (ident, proof) { return None; }
            for p in 0..count.div_ceil(KEYS_PER_PART) {
                if p > 0 { part = previous(keys_part(id, p))?; }
                let old = key_rows(&part, header, p)?;
                if p > 0 && row_hash(rows.last()?) >= row_hash(old.first()?) { return None; }
                rows.extend_from_slice(old);
            }
            Some(())
        })();
        if merged.is_none() { rows.truncate(n); }
        // A re-tier of the same identity keeps its key. Prefer the new row.
        rows.sort_by_key(row_hash);
        rows.dedup_by_key(|r| row_hash(r));
        e.payload.truncate(KEYS_HEADER - 8);
        e.payload.extend_from_slice(&(rows.len() as u64).to_le_bytes());
        for (p, chunk) in rows.chunks(KEYS_PER_PART).enumerate() {
            if p == 0 { e.payload.extend_from_slice(chunk.as_flattened()); }
            else {
                let mut payload = e.payload[..KEYS_HEADER].to_vec();
                payload.extend_from_slice(chunk.as_flattened());
                extra.push(NewEntry { key: keys_part(ident, p), kind: KIND_CODE_KEYS, payload });
            }
        }
    }
    entries.extend(extra);
}

#[cfg(test)]
mod tests {
    use super::super::tests::{open_test_cache, slot, snapshot_dir, unit_over};
    use super::*;
    use std::io::Write;

    #[test]
    fn code_keys_skip_body_hashing_only_while_unedited() {
        isolated_test!(code_keys_skip_body_hashing_only_while_unedited);
        crate::borrowck::lazy::disable_gandalf();
        let source = "#![no_std] pub fn a() -> u32 { 11 }";
        let (mut u, ids) = crate::jit::tests::unit_of("index_edit", source, &["a"], true);
        let dir = std::env::temp_dir().join(format!("relax-index-edit-{}", std::process::id()));
        let id = ids[0];
        let key = u.fns[id as usize].key().clone();
        let mut cold = open_test_cache(&u, &dir);
        let expected = cold.code_key_bytes(&u, &key).unwrap();
        cold.record(&u, id, &[0xc3], &[], &[], 1);
        cold.flush().unwrap();
        let mut warm = open_test_cache(&u, &dir);
        assert!(warm.manifest_keys.is_empty());
        assert_eq!(warm.code_key_bytes(&u, &key), Some(expected.clone()));
        assert!(warm.deps.is_none() && warm.def_bodies.is_empty());
        warm.manifest_key_crates = Some(vec![false]);
        assert_eq!(warm.code_key_bytes(&u, &key), Some(expected));
        assert!(!warm.def_bodies.is_empty(), "a changed named crate forces the full key");

        let mut warm = open_test_cache(&u, &dir);
        let file = u.fns[id as usize].file;
        let path = u.prog.file_paths[file as usize].clone();
        let edit = crate::reload::Edit { file, path, src: source.replace("11", "17").into_bytes() };
        // SAFETY: this isolated test owns the only live unit.
        let out = unsafe { crate::reload::apply(&mut *u, vec![edit]) };
        assert_eq!(out.rung, crate::reload::Rung::Patch, "{:?}", out.lines);
        assert_eq!(crate::reload::edited_crates(), [0]);
        let actual = warm.code_key_bytes(&u, &key).unwrap();
        assert!(!warm.def_bodies.is_empty(), "a live edit bypasses the mapped index");
        Arc::make_mut(&mut warm.code_keys).clear();
        assert_eq!(warm.code_key_bytes(&u, &key), Some(actual));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn code_keys_bad_or_missing_table_recomputes_exact_key() {
        isolated_test!(code_keys_bad_or_missing_table_recomputes_exact_key);
        use std::io::{Seek, SeekFrom};
        let dir = snapshot_dir("index-fallback", "#![no_std] pub fn a() {}");
        let (u, crates) = unit_over(&dir, &[("app", &[])]);
        let id = slot(&u, crates["app"], "a");
        let key = u.fns[id as usize].key();
        crate::store::set_epoch(1);
        let mut cold = open_test_cache(&u, &dir);
        let expected = cold.code_key_bytes(&u, key).unwrap();
        cold.record(&u, id, &[0xc3], &[], &[], 1);
        cold.flush().unwrap();
        let path = &cold.code_path[0];
        let k = keys_part(cold.crate_ident[0], 0);
        let st = Store::open(path).unwrap();
        let original = st.get_mapped_checked(k).unwrap().1.to_vec();
        assert_eq!(original.len(), KEYS_HEADER + 32);
        let off = st.index.iter().find(|e| e.key == k).unwrap().off;
        drop(st);
        let fallback = || {
            let mut c = open_test_cache(&u, &dir);
            assert!(c.code_keys.is_empty() && c.has_code_key(expected.0));
            assert_eq!(c.code_key_bytes(&u, key).as_ref(), Some(&expected));
            assert!(!c.def_bodies.is_empty());
        };
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(crate::store::current(path)).unwrap();
            f.seek(SeekFrom::Start(off + KEYS_HEADER as u64 + 16)).unwrap();
            f.write_all(&[original[KEYS_HEADER + 16] ^ 1]).unwrap();
        }
        crate::store::set_epoch(2);
        fallback();
        assert_eq!(crate::store::seal_suspects(&|| false).removed, 0);
        fallback();
        let mut old = original.clone();
        old[7] = b'0';
        for payload in [old, original[..original.len() - 1].to_vec(), Vec::new()] {
            let kind = if payload.is_empty() { crate::store::KIND_REMOVED } else { KIND_CODE_KEYS };
            crate::store::append(path, vec![NewEntry { key: k, kind, payload }], false).unwrap();
            fallback();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn code_keys_whole_file_spills_merge_and_split_inside_run_limit() {
        isolated_test!(code_keys_whole_file_spills_merge_and_split_inside_run_limit);
        let _whole = crate::store::tests::whole_file_commits();
        let dir = snapshot_dir("index-runs", "#![no_std] pub fn a() {} pub fn b() {}");
        let (u, crates) = unit_over(&dir, &[("app", &[])]);
        let [a, b] = ["a", "b"].map(|name| slot(&u, crates["app"], name));
        let mut cold = open_test_cache(&u, &dir);
        cold.record(&u, a, &[0xc3], &[], &[], 1);
        let mut spill = cold.spill_take().unwrap();
        let e = spill.files.iter_mut().flat_map(|(_, _, es)| es).find(|e| e.kind == KIND_CODE_KEYS).unwrap();
        // Expand just the index, avoiding a quarter million compiled functions.
        e.payload[KEYS_HEADER - 8..KEYS_HEADER].copy_from_slice(&((KEYS_PER_PART + 1) as u64).to_le_bytes());
        for i in 0..KEYS_PER_PART as u128 {
            e.payload.extend_from_slice(&i.to_le_bytes());
            e.payload.extend_from_slice(&i.to_le_bytes());
        }
        spill.write().unwrap();
        cold.record(&u, b, &[0xc3], &[], &[], 1);
        cold.take_live_flush()().unwrap();
        let mut warm = open_test_cache(&u, &dir);
        let t = &warm.code_keys[&0][0];
        let st = &warm.stores[t.store as usize];
        assert_eq!(t.parts.len(), 2);
        assert!(st.run_files().len() > 0);
        assert!(st.run_files().all(|p| std::fs::metadata(p).unwrap().len() <= crate::store::CODE_RUN_TARGET));
        assert!(st.file_len() <= crate::store::CODE_RUN_TARGET);
        let bytes: usize = t.parts.iter().map(|&(_, i, _)| st.index[i].len as usize).sum();
        assert_eq!(bytes, 2 * KEYS_HEADER + (KEYS_PER_PART + 2) * 32);
        for id in [a, b] { assert_eq!(warm.slot_key(&u, id), cold.slot_keys[&id]); }
        assert!(warm.def_bodies.is_empty(), "both spills retained their keys");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
