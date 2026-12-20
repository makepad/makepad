//! The persistent `/overlay` edits over the Git tree.

use super::*;

/// Hash effective overlay contents in path order, with distinct directory, file and tombstone tags.
pub fn overlay_diff_sha256() -> [u8; 32] {
    let mut entries = BTreeMap::new();
    for key in stored_keys(OVERLAY_SRC_PREFIX) {
        if let Some(val) = stored_value(&key) {
            entries.insert((false, key), (b'F', val));
        }
    }
    for key in stored_keys(OVERLAY_DELETED_PREFIX) { entries.insert((false, key), (b'T', Vec::new())); }

    let ram = {
        use core::ops::Bound::{Included, Unbounded};
        let fs = FS.lock();
        let mut ram = Vec::new();
        for prefix in [b"/src/".as_slice(), b"/std/", b"/overlay/"] {
            let below = fs.ram.range::<[u8], _>((Included(prefix), Unbounded)).take_while(|(k, _)| k.starts_with(prefix));
            for (k, node) in fs.ram.get_key_value(&prefix[..prefix.len() - 1]).into_iter().chain(below) {
                let (tag, file) = match node {
                    RamNode::File(f) => (b'F', Some(f.clone())),
                    RamNode::Dir => (b'D', None),
                    RamNode::Tombstone => (b'T', None),
                };
                ram.push((k.clone(), tag, file));
            }
        }
        ram
    };
    for (path, tag, file) in ram {
        let key = if let Some(rel) = src_relative(&path) {
            let src = (false, overlay_src_key(rel));
            let deleted = (false, overlay_deleted_key(rel));
            if tag == b'T' { entries.remove(&src); deleted } else { entries.remove(&deleted); src }
        } else { (true, path) };
        let value = file.map_or_else(Vec::new, |f| f.bytes.lock().clone());
        entries.insert(key, (tag, value));
    }
    // Same domain tag as jit_manifest::overlay_hasher, including in the standalone
    // shim where the core is built without the allocating manifest module.
    let mut h = Sha256::new();
    h.update(b"MKPOVLY2");
    for ((raw, key), (tag, value)) in entries {
        h.update(&[u8::from(raw), tag]);
        h.update(&(key.len() as u64).to_le_bytes());
        h.update(&key);
        h.update(&(value.len() as u64).to_le_bytes());
        h.update(&value);
    }
    h.finalize()
}

/// Writes `overlay_diff_sha256()` (32 bytes) into `out_32`; returns 0 or `-1` (`EINVAL`).
#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn makepad_os_overlay_digest(out_32: *mut u8) -> c_int {
    if out_32.is_null() {
        return fail(EINVAL);
    }
    let digest = overlay_diff_sha256();
    core::ptr::copy_nonoverlapping(digest.as_ptr(), out_32, 32);
    0
}
