//! The persistent `/overlay` edits over the Git tree.

use super::*;

/// Set while `/src` shows the image's own sources: neither the stored edits (`/overlay/src`,
/// `/overlay/deleted`) nor RAM edits of `/src` count. The edits themselves stay in the store.
static EDITS_HIDDEN: AtomicBool = AtomicBool::new(false);

pub fn source_edits_hidden() -> bool { EDITS_HIDDEN.load(Ordering::Acquire) }

/// Hides the source edits, or shows them again. Where that changes what `/src` reads, the source
/// generation moves on, so what was read before is never taken for what is read after.
pub fn hide_source_edits(hidden: bool) {
    if EDITS_HIDDEN.swap(hidden, Ordering::AcqRel) != hidden && any_source_edit() { source_changed(); }
}

/// Whether `/src` has an edit, stored or in RAM, hidden or not. A store that cannot be read may.
fn any_source_edit() -> bool {
    !ram_edits().is_empty() || [OVERLAY_SRC_PREFIX, OVERLAY_DELETED_PREFIX].iter().any(|p| try_stored_keys(p).is_none_or(|keys| !keys.is_empty()))
}

/// The `/src` files with an edit in RAM.
fn ram_edits() -> Vec<Vec<u8>> {
    use core::ops::Bound::{Included, Unbounded};
    FS.lock().ram.range::<[u8], _>((Included(&b"/src/"[..]), Unbounded)).map(|(k, _)| k).take_while(|k| k.starts_with(b"/src/")).cloned().collect()
}

/// The store key is a source edit no reader sees now.
pub(super) fn hidden_edit(key: &[u8]) -> bool {
    source_edits_hidden() && edit_key(key)
}

pub(super) fn edit_key(key: &[u8]) -> bool {
    key.starts_with(OVERLAY_SRC_PREFIX) || key.starts_with(OVERLAY_DELETED_PREFIX)
}

/// The stored edits, hidden or not.
#[derive(Default)]
pub struct SourceEdits {
    /// Each edited file's path (`/src/<rel>`) and text.
    pub files: Vec<(String, Vec<u8>)>,
    /// The `/src` paths marked as deleted.
    pub deleted: Vec<String>,
}

/// Reads the stored edits, in path order; `None` when the store cannot be read.
pub fn stored_source_edits() -> Option<SourceEdits> {
    let path = |prefix: &[u8], key: &[u8]| alloc::format!("/src/{}", String::from_utf8_lossy(&key[prefix.len()..]));
    let mut edits = SourceEdits::default();
    for key in try_stored_keys(OVERLAY_SRC_PREFIX)? {
        edits.files.push((path(OVERLAY_SRC_PREFIX, &key), stored_value(&key)?));
    }
    edits.deleted = try_stored_keys(OVERLAY_DELETED_PREFIX)?.iter().map(|key| path(OVERLAY_DELETED_PREFIX, key)).collect();
    edits.files.sort_unstable();
    edits.deleted.sort_unstable();
    Some(edits)
}

/// The stored edit of the file `path` (`/src/<rel>`).
pub fn stored_source_edit(path: &str) -> Option<Vec<u8>> {
    stored_value(&overlay_src_key(src_relative(path.as_bytes())?))
}

/// Stores `text` as the edit of the file `path` (`/src/<rel>`), in place of any deletion mark.
pub fn store_source_edit(path: &str, text: &[u8]) -> Result<(), i32> {
    let rel = src_relative(path.as_bytes()).ok_or(EINVAL)?;
    invalidate_ram_path(path);
    persist_put(&overlay_src_key(rel), text)?;
    persist_delete(&overlay_deleted_key(rel))
}

/// Forgets the edit of the file `path` (`/src/<rel>`): it reads as the image has it again.
pub fn drop_source_edit(path: &str) -> Result<(), i32> {
    let rel = src_relative(path.as_bytes()).ok_or(EINVAL)?;
    invalidate_ram_path(path);
    persist_delete(&overlay_src_key(rel))
}

/// Forgets every source edit and deletion mark.
pub fn clear_source_edits() -> Result<(), i32> {
    for path in ram_edits() { invalidate_ram_path(&String::from_utf8_lossy(&path)); }
    for prefix in [OVERLAY_SRC_PREFIX, OVERLAY_DELETED_PREFIX] {
        for key in try_stored_keys(prefix).ok_or(EIO)? { persist_delete(&key)?; }
    }
    Ok(())
}

/// Hash effective overlay contents in path order, with distinct directory, file and tombstone tags.
pub fn overlay_diff_sha256() -> [u8; 32] {
    let hidden = source_edits_hidden();
    let mut entries = BTreeMap::new();
    for key in if hidden { Vec::new() } else { stored_keys(OVERLAY_SRC_PREFIX) } {
        if let Some(val) = stored_value(&key) {
            entries.insert((false, key), (b'F', val));
        }
    }
    for key in if hidden { Vec::new() } else { stored_keys(OVERLAY_DELETED_PREFIX) } { entries.insert((false, key), (b'T', Vec::new())); }

    let ram = {
        use core::ops::Bound::{Included, Unbounded};
        let fs = FS.lock();
        let mut ram = Vec::new();
        for prefix in [b"/src/".as_slice(), b"/std/", b"/overlay/"] {
            if hidden && prefix != b"/std/" { continue; }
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
