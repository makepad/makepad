#![forbid(unsafe_code)]
//! Explicit consistency checks for recovery tests and one-time imports.
use crate::{app_header, decode_key, decode_metadata, encode_key, tx::index_prefix, wire_codec::count_blobs, IdbError, IdbKey};
use makepad_web_paged_store::{Direction, PagedDb};
use std::collections::BTreeMap;
use std::ops::Bound::Unbounded;

/// Verify physical ownership, schema projection, primary keys, indexes and
/// sidecar multiplicities. Only the schema and distinct blob IDs span rows.
pub fn verify_database(db: &PagedDb) -> Result<(), IdbError> {
    let corrupt = IdbError::UnknownError;
    db.verify()?;
    let snapshot = db.snapshot()?;
    let mut scan = snapshot.scan(Unbounded, Unbounded, Direction::Next)?;
    let (key, bytes) = scan.next_row(&snapshot)?.ok_or(corrupt)?;
    if key != [1] || !bytes.starts_with(b"IDBM02") { return Err(corrupt); }
    let meta = decode_metadata(&bytes)?;
    if meta.version == 0 || snapshot.app_header() != &app_header(&meta) { return Err(corrupt); }
    let stores: BTreeMap<_, _> = meta.stores.values().map(|store| (store.id, store)).collect();
    let mut blobs = BTreeMap::new();
    let mut expected = 0u64;
    let mut found = 0u64;
    while let Some((key, bytes)) = scan.next_row(&snapshot)? {
        if key.first() == Some(&3) && bytes.is_empty() {
            found = found.checked_add(1).ok_or(corrupt)?;
            continue;
        }
        let suffix = key.strip_prefix(&[2]).ok_or(corrupt)?;
        let (id, primary) = suffix.split_at_checked(8).ok_or(corrupt)?;
        let store = stores.get(&u64::from_be_bytes(id.try_into().unwrap())).ok_or(corrupt)?;
        let pk = decode_key(primary)?;
        if !bytes.starts_with(b"IDBV02") { return Err(corrupt); }
        let value = count_blobs(&bytes, &mut blobs)?;
        if let Some(path) = &store.key_path {
            if value.extract_key(path, usize::MAX)?.as_ref() != Some(&pk) { return Err(corrupt); }
        }
        if store.auto_increment && store.key_generator <= 1 << 53
            && matches!(pk, IdbKey::Number(n) if n >= store.key_generator as f64)
        {
            return Err(corrupt);
        }
        for index in store.indexes.values() {
            for ik in value.index_keys(&index.key_path, index.multi_entry, usize::MAX)? {
                let mut entry = index_prefix(store.id, index.id);
                entry.extend(encode_key(&ik));
                let group_len = entry.len();
                entry.extend_from_slice(primary);
                // Every member of a unique group must be the first member.
                if index.unique {
                    if snapshot.seek_ge(&entry[..group_len])?.is_none_or(|(key, _)| key != entry) {
                        return Err(corrupt);
                    }
                } else if !snapshot.contains_key(&entry)? {
                    return Err(corrupt);
                }
                expected = expected.checked_add(1).ok_or(corrupt)?;
            }
        }
    }
    // The expected entries are distinct and each exists, so equal counts
    // also rule out any dangling or malformed physical index entry.
    if expected != found || blobs.len() as u64 != snapshot.live_blob_count()? { return Err(corrupt); }
    for (id, info) in blobs {
        if snapshot.blob_info(id)? != Some(info) { return Err(corrupt); }
    }
    Ok(())
}
