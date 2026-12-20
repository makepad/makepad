//! Path spelling: normalizing, and which tree of the namespace a path belongs to.

use super::*;

pub(super) fn is_proc_path(path: &[u8]) -> bool {
    path == b"/proc" || path.starts_with(b"/proc/")
}

pub(super) fn is_mnt_path(path: &[u8]) -> bool {
    path == MNT_ROOT || path.starts_with(b"/mnt/")
}

/// Whether `path` (absolute, normalized) is kept in the store across boots.
pub(super) fn is_persistent(path: &[u8]) -> bool {
    vault_fs::contains(path) || is_home(path) || path == b"/cache" || path.starts_with(b"/cache/")
}

pub(super) fn is_home(path: &[u8]) -> bool {
    path == HOME || path.starts_with(b"/home/")
}

/// `path`'s place below `/src`: empty for `/src` itself; `None` when it is elsewhere.
pub(super) fn src_relative(path: &[u8]) -> Option<&[u8]> {
    let rest = path.strip_prefix(SRC_ROOT)?;
    match rest.first() {
        None => Some(rest),
        Some(b'/') => Some(&rest[1..]),
        Some(_) => None,
    }
}

/// `path`'s place below `/std`: empty for `/std` itself; `None` when it is elsewhere.
pub(super) fn std_relative(path: &[u8]) -> Option<&[u8]> {
    let rest = path.strip_prefix(STD_ROOT)?;
    match rest.first() {
        None => Some(rest),
        Some(b'/') => Some(&rest[1..]),
        Some(_) => None,
    }
}

pub(super) fn overlay_src_key(rel: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(OVERLAY_SRC_PREFIX.len() + rel.len());
    k.extend_from_slice(OVERLAY_SRC_PREFIX);
    k.extend_from_slice(rel);
    k
}

pub(super) fn overlay_deleted_key(rel: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(OVERLAY_DELETED_PREFIX.len() + rel.len());
    k.extend_from_slice(OVERLAY_DELETED_PREFIX);
    k.extend_from_slice(rel);
    k
}

pub(super) fn is_src_overlay_file(path: &[u8]) -> bool {
    src_relative(path).is_some_and(|rel| !rel.is_empty())
}

/// A file written by an atomic write before its rename: written back by the rename alone.
pub(super) fn is_transient(path: &[u8]) -> bool {
    let name = path.rsplit(|&b| b == b'/').next().unwrap_or(path);
    name.starts_with(b".tmp") || name.ends_with(b".tmp")
}

/// `path` with a slash behind it: what its children start with.
pub(super) fn dir_prefix(path: &[u8]) -> Vec<u8> {
    let mut prefix = path.to_vec();
    if prefix.last() != Some(&b'/') {
        prefix.push(b'/');
    }
    prefix
}

/// `path` seen from the folder `base`, as an absolute path without `.`, `..` or doubled slashes.
pub(super) fn normalize(base: &[u8], path: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    let sources: [&[u8]; 2] = [if path.first() == Some(&b'/') { b"" } else { base }, path];
    for source in sources {
        for part in source.split(|&b| b == b'/') {
            match part {
                b"" | b"." => {}
                b".." => {
                    parts.pop();
                }
                _ => parts.push(part),
            }
        }
    }
    let mut out = Vec::new();
    for part in &parts {
        out.push(b'/');
        out.extend_from_slice(part);
    }
    if out.is_empty() {
        out.push(b'/');
    }
    out
}

pub(super) fn parent(path: &[u8]) -> &[u8] {
    &path[..path.iter().rposition(|&b| b == b'/').unwrap_or(0).max(1)]
}
