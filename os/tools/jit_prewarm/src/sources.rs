//! Reproduce the resident JIT's sparse /src mount and its /std alias in a
//! private directory. Only regular files named by the packed commit are read.
use makepad_os_core::{
    jit_manifest::{PackIdentity, SourcePacks},
    store::{Bundle, GitPackExtentHeader, GIT_EXTENT_FLAG_SPARSE_TREE, GIT_EXTENT_FLAG_THIN_OVERLAY},
};
use relax_compiler::{git::{self, ObjectId, ObjectKind}, gitstore, std_digest, vfs};
use std::{collections::HashMap, fs, io::Write, path::Path};

fn write_file(root: &Path, relative: &str, data: &[u8]) -> Result<(), String> {
    if relative.contains(['\\', ':', '\0']) || relative.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return Err(format!("invalid packed path {relative:?}"));
    }
    let path = root.join(relative);
    fs::create_dir_all(path.parent().ok_or("missing source directory")?)
        .and_then(|_| fs::File::create_new(&path))
        .and_then(|mut file| file.write_all(data))
        .map_err(|e| format!("unpack {relative}: {e}"))
}

fn unpack(bytes: &[u8], root: &Path, std: Option<&Bundle<'_>>) -> Result<PackIdentity, String> {
    let h = GitPackExtentHeader::decode(bytes, bytes.len() as u64).map_err(|e| format!("invalid Git extent: {e:?}"))?;
    if h.flags & GIT_EXTENT_FLAG_THIN_OVERLAY != 0 { return Err("expected a base Git pack, got a thin overlay".into()); }
    let identity = PackIdentity::from_header(&h, |off| bytes.get(off as usize..)?.first_chunk().copied())
        .ok_or("missing Git index trailer")?;
    let extent = |off: u64, len: u64| {
        let start = usize::try_from(off).ok()?;
        bytes.get(start..)?.get(..usize::try_from(len).ok()?)
    };
    let pack = extent(h.pack_offset, h.pack_len).ok_or("truncated Git pack")?;
    let idx = extent(h.idx_offset, h.idx_len).ok_or("truncated Git index")?;
    if idx.len() < 8 + 256 * 4 + 40 || pack.len() < 32 || idx[..8] != *b"\xfftOc\x00\x00\x00\x02" || identity.idx_trailer[..20] != pack[pack.len() - 20..]
        || identity.idx_trailer[20..] != gitstore::sha1(&idx[..idx.len() - 20]) {
        return Err("invalid Git pack index or checksum".into());
    }
    // The full pack stream is self-contained, including OFS and REF deltas.
    // A thin overlay cannot certify a clean installer tree.
    let objects: HashMap<_, _> = git::unpack_pack(pack, &mut |_| None)
        .map_err(|e| format!("unpack Git objects: {e}"))?.into_iter().collect();
    // A valid trailer alone cannot prove that the sparse mount's lookup
    // table names the same objects as the stream just decoded.
    let count = objects.len();
    let ids = idx.get(1032..idx.len() - 40).and_then(|b| b.get(..count.checked_mul(20)?))
        .ok_or("short Git object table")?;
    let mut previous = None;
    let mut position = 0;
    for (prefix, row) in idx[8..1032].chunks_exact(4).enumerate() {
        let end = u32::from_be_bytes(row.try_into().unwrap()) as usize;
        if end < position || end > count { return Err("invalid Git fanout".into()); }
        for item in ids[position * 20..end * 20].chunks_exact(20) {
            let oid = ObjectId(item.try_into().unwrap());
            if item[0] as usize != prefix || previous.is_some_and(|p| p >= item) || !objects.contains_key(&oid) {
                return Err("Git index disagrees with packed objects".into());
            }
            previous = Some(item);
        }
        position = end;
    }
    if position != count || idx.len() < 1032 + 28 * count + 40 { return Err("incomplete Git index".into()); }
    let commit = objects.get(&ObjectId(identity.head)).ok_or("missing packed commit")?;
    if !commit.data.starts_with(format!("tree {}\n", gitstore::hex(&identity.root)).as_bytes())
        || !objects.contains_key(&ObjectId(identity.root)) {
        return Err("packed commit and root tree disagree".into());
    }
    let sparse = h.flags & GIT_EXTENT_FLAG_SPARSE_TREE != 0;
    let entries = gitstore::path_table(&identity.head, &mut |oid| match objects.get(&ObjectId(*oid)) {
        Some(object) => Some((object.kind as u8, object.data.clone())),
        None if sparse => Some((gitstore::TREE, Vec::new())),
        None => None,
    })?;
    let mut std_files = 0;
    for entry in entries {
        if entry.mode & 0o170000 != 0o100000 { continue; }
        let Some(object) = objects.get(&ObjectId(entry.oid)) else {
            if sparse { continue; }
            return Err(format!("missing packed file {}", entry.path));
        };
        if object.kind != ObjectKind::Blob { return Err(format!("expected a blob at {}", entry.path)); }
        if let (Some(std), Some(name)) = (std, entry.path.strip_prefix("libs/relax/compiler/std/")) {
            if std.find(name.as_bytes()).map(|i| std.data(i)) != Some(object.data.as_slice()) {
                return Err(format!("packed {} differs from --std-bundle", entry.path));
            }
            std_files += 1;
        }
        write_file(root, &entry.path, &object.data)?;
    }
    if std_files != 0 && std.is_some_and(|s| s.len() != std_files) {
        return Err("the packed /std alias does not contain the whole bundle".into());
    }
    Ok(identity)
}

pub fn mount(scratch: &Path, base: &str, commercial: Option<&str>, apps: Option<&str>, bundle: &str, digest: &str)
    -> Result<SourcePacks, String> {
    let bytes = fs::read(bundle).map_err(|e| format!("{bundle}: {e}"))?;
    let std = Bundle::parse(&bytes).map_err(|e| format!("{bundle}: invalid std bundle: {e:?}"))?;
    let std_dir = scratch.join("std");
    let mut files = Vec::with_capacity(std.len());
    for i in 0..std.len() {
        let name = std::str::from_utf8(std.path(i)).map_err(|e| e.to_string())?;
        write_file(&std_dir, name, std.data(i))?;
        files.push((name.to_owned(), std.data(i).to_vec()));
    }
    if std_digest::digest(files) != digest { return Err("std bundle does not match the JIT image".into()); }
    let src = scratch.join("src");
    let read = |file: &str| fs::read(file).map_err(|e| format!("{file}: {e}"));
    let base = unpack(&read(base)?, &src, Some(&std)).map_err(|e| format!("{base}: {e}"))?;
    let nested = |file: Option<&str>, path: &str| file.map(|file| {
        unpack(&read(file)?, &src.join(path), None).map_err(|e| format!("{file}: {e}"))
    }).transpose();
    let commercial = nested(commercial, "apps/commercial")?;
    let apps = nested(apps, "apps/apps")?;
    vfs::mount_folder("/src", &src);
    vfs::mount_folder("/std", &std_dir);
    Ok(SourcePacks { base, commercial, apps })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_extent_resolves_deltas_without_overwriting_or_escaping() {
        use makepad_git::{build_pack_and_index, oid::hash_object, ObjectKind::*, PackInputObject};
        let mut tree = Vec::new();
        let mut objects = Vec::new();
        let mut data = b"pub fn provided() {}\n".repeat(32);
        for name in ["first.rs", "second.rs"] {
            data.extend_from_slice(name.as_bytes());
            tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
            tree.extend_from_slice(hash_object("blob", &data).as_bytes());
            objects.push(PackInputObject { kind: Blob, data: data.clone(), path_hint: None });
        }
        tree.extend_from_slice(b"40000 skipped\0");
        tree.extend_from_slice(&[7; 20]);
        let tree_oid = *hash_object("tree", &tree).as_bytes();
        let commit = format!("tree {}\n\nsparse\n", gitstore::hex(&tree_oid)).into_bytes();
        let head = *hash_object("commit", &commit).as_bytes();
        objects.push(PackInputObject { kind: Tree, data: tree, path_hint: None });
        objects.push(PackInputObject { kind: Commit, data: commit, path_hint: None });
        let built = build_pack_and_index(&objects, Default::default()).unwrap();
        assert_eq!(built.ofs_delta_count, 1);
        let header = GitPackExtentHeader::new(head, tree_oid, GIT_EXTENT_FLAG_SPARSE_TREE,
            built.pack.len() as u64, built.idx.len() as u64, "refs/heads/main").unwrap();
        let mut extent = vec![0; header.total_len().unwrap() as usize];
        header.encode(&mut extent).unwrap();
        extent[header.pack_offset as usize..][..built.pack.len()].copy_from_slice(&built.pack);
        extent[header.idx_offset as usize..][..built.idx.len()].copy_from_slice(&built.idx);
        let scratch = crate::Scratch::new(&std::env::temp_dir()).unwrap();
        let root = &scratch.0;
        let identity = unpack(&extent, root, None).unwrap();
        assert_eq!(identity, PackIdentity::from_bytes(&extent).unwrap());
        assert!(!root.join("skipped").exists());
        assert_eq!(fs::read(root.join("first.rs")).unwrap(), objects[0].data);
        assert!(write_file(root, "second.rs", b"changed").is_err());
        assert_eq!(fs::read(root.join("second.rs")).unwrap(), data);
        for bad in ["../outside", "src/../other", "/file", "a//b", "src/./file", "a\\b", "a:b"] {
            assert!(write_file(root, bad, b"").is_err());
        }
        assert!(unpack(&extent[..extent.len() - 1], &root.join("short"), None).is_err());
        extent[header.idx_offset as usize + 8] ^= 1;
        assert!(unpack(&extent, &root.join("other"), None).is_err());
        let index = &mut extent[header.idx_offset as usize..][..header.idx_len as usize];
        let (table, checksum) = index.split_at_mut(index.len() - 20);
        checksum.copy_from_slice(&gitstore::sha1(table));
        assert!(unpack(&extent, &root.join("forged"), None).is_err());
    }
}
