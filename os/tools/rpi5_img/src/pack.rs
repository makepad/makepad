//! A complete, depth-one Git snapshot for each source mount. Follow the
//! commit's object graph so local files and symlink targets cannot leak in.

use crate::Progress;
use makepad_git::{
    build_pack_and_index, oid::hash_object, repository_paths, tree::parse_tree, ObjectKind,
    PackBuildOptions, PackInputObject, RefTarget, Repository,
};
use makepad_os_core::store::{GitPackExtentHeader, GIT_EXTENT_FLAG_CONTAINS_STD, GIT_PACK_HEADER_LEN};
use std::{
    collections::HashSet, fs::File, io::{Seek, SeekFrom, Write}, path::Path,
};

pub(crate) fn pack_repo(repo: &Path, out: &Path, progress: &mut dyn FnMut(Progress)) -> Result<(), String> {
    let mut inputs = Vec::new();
    for (dir, name) in [(repo.to_owned(), "git.pack"), (repo.join("apps/commercial"), "apps.pack")] {
        // Repository::open walks to an ancestor. Require the exact root, in
        // particular when apps/commercial is only an empty directory.
        let Some(paths) = repository_paths(&dir).map_err(|e| e.to_string())? else {
            if dir == repo { return Err(format!("{} is not a Git checkout", dir.display())); }
            continue;
        };
        inputs.push((paths, out.join(name)));
    }
    // Two steps per checkout, reading objects and writing their pack.
    let total = 2 * inputs.len() as u64;
    let mut report = |done, bytes| progress(Progress { stage: "Pack repo", done, total, bytes });
    let mut bytes = 0;
    report(0, bytes);
    for (i, (paths, file)) in inputs.into_iter().enumerate() {
        let source = Repository::open_git_dir(paths.git_dir, paths.workdir).map_err(|e| e.to_string())?;
        let done = 2 * i as u64;
        let packed = write_pack(source, &file, |read, complete| report(done + u64::from(complete), bytes + read))
            .map_err(|e| format!("{}: {e}", file.display()))?;
        bytes += packed;
        report(done + 2, bytes);
    }
    Ok(())
}

fn write_pack(mut repo: Repository, file: &Path, mut read: impl FnMut(u64, bool)) -> Result<u64, Box<dyn std::error::Error>> {
    let head = repo.head_oid()?;
    let root = repo.read_commit(&head)?.tree;
    let branch = match repo.head()? {
        RefTarget::Symbolic(name) if name.starts_with("refs/heads/") && name.len() <= 40 => name,
        _ => "refs/heads/main".into(),
    };
    let flags = if repo.entry_at(&root, "libs/relax/compiler/std")?.is_some() { GIT_EXTENT_FLAG_CONTAINS_STD } else { 0 };
    let mut pending = vec![(head, ObjectKind::Commit, None), (root, ObjectKind::Tree, None)];
    let mut seen = HashSet::new();
    let mut objects = Vec::new();
    let mut bytes = 0u64;
    let mut reported = 0;
    while let Some((id, kind, path_hint)) = pending.pop() {
        if !seen.insert(id) { continue; }
        let object = repo.read_object(&id)?;
        if object.kind != kind || hash_object(kind.as_str(), &object.data) != id {
            return Err(format!("invalid {} {id}", kind.as_str()).into());
        }
        if kind == ObjectKind::Tree {
            for entry in parse_tree(&object.data)?.entries {
                if entry.is_gitlink() { continue; } // The tree already records the submodule pin.
                let kind = if entry.is_tree() { ObjectKind::Tree } else { ObjectKind::Blob };
                let name = entry.name.to_ascii_lowercase();
                if name.ends_with(".dtb") || name.ends_with(".dtbo") || name == "bootcode.bin"
                    || (name.starts_with("start") && name.ends_with(".elf"))
                    || (name.starts_with("fixup") && name.ends_with(".dat"))
                {
                    return Err(format!("refusing to bundle tracked boot artifact {}", entry.name).into());
                }
                pending.push((entry.oid, kind, Some(entry.name)));
            }
        }
        bytes += object.data.len() as u64;
        if bytes - reported >= 4 << 20 {
            read(bytes, false);
            reported = bytes;
        }
        objects.push(PackInputObject { kind, data: object.data, path_hint });
    }
    drop(repo);
    read(bytes, true);
    // A single revision has no previous file versions to delta against.
    let options = PackBuildOptions { use_ofs_delta: false, window: 0, zlib_level: 1, ..Default::default() };
    let built = build_pack_and_index(&objects, options)?;
    drop(objects);
    let header = GitPackExtentHeader::new(*head.as_bytes(), *root.as_bytes(), flags,
        built.pack.len() as u64, built.idx.len() as u64, &branch).map_err(|e| format!("Git header: {e:?}"))?;
    let mut encoded = [0; GIT_PACK_HEADER_LEN];
    header.encode(&mut encoded).map_err(|e| format!("Git header: {e:?}"))?;
    let mut out = File::create_new(file)?;
    out.write_all(&encoded)?;
    out.seek(SeekFrom::Start(header.pack_offset))?;
    out.write_all(&built.pack)?;
    out.seek(SeekFrom::Start(header.idx_offset))?;
    out.write_all(&built.idx)?;
    out.sync_all()?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_git::{test_support::{commit_files, init_repo, tempdir}, verify_and_index_thin_pack};
    use std::fs;

    #[test]
    fn both_packs_resolve_to_the_complete_head_without_history_or_worktree_files() {
        let repo = tempdir().unwrap();
        let out = tempdir().unwrap();
        let mut base = init_repo(repo.path());
        let parent = commit_files(&mut base, "old", &[("src/lib.rs", Some("old"))]);
        let head = commit_files(&mut base, "tip", &[
            ("src/lib.rs", Some("new")), ("libs/relax/compiler/std/lib.rs", Some("std")),
            ("assets/example.txt", Some("asset")),
        ]);
        fs::write(repo.path().join("untracked.dtb"), b"untracked").unwrap();
        let mut apps = init_repo(&repo.path().join("apps/commercial"));
        let app = commit_files(&mut apps, "app", &[("main.rs", Some("app"))]);
        let mut steps = Vec::new();
        pack_repo(repo.path(), out.path(), &mut |p| steps.push((p.done, p.total, p.bytes))).unwrap();
        assert!(steps.windows(2).all(|pair| pair[0].0 <= pair[1].0 && pair[0].2 <= pair[1].2));
        assert_eq!(steps.last().map(|p| (p.0, p.1)), Some((4, 4)));
        for (file, id, tree, flags, expected) in [
            ("git.pack", head, base.read_commit(&head).unwrap().tree, GIT_EXTENT_FLAG_CONTAINS_STD, &["new", "std", "asset"][..]),
            ("apps.pack", app, apps.read_commit(&app).unwrap().tree, 0, &["app"][..]),
        ] {
            let raw = fs::read(out.path().join(file)).unwrap();
            let h = GitPackExtentHeader::decode(&raw, raw.len() as u64).unwrap();
            assert_eq!((h.head_commit_oid, h.root_tree_oid, h.flags), (*id.as_bytes(), *tree.as_bytes(), flags));
            let pack = &raw[h.pack_offset as usize..][..h.pack_len as usize];
            let verified = verify_and_index_thin_pack(pack, |_| None).unwrap();
            assert_eq!(verified.idx, raw[h.idx_offset as usize..]);
            let objects = verified.objects;
            assert!(objects.contains(&(id, ObjectKind::Commit)) && objects.contains(&(tree, ObjectKind::Tree)));
            assert!(!objects.contains(&(parent, ObjectKind::Commit)));
            assert_eq!(objects.iter().filter(|o| o.1 == ObjectKind::Blob).count(), expected.len());
            for text in expected {
                assert!(objects.contains(&(hash_object("blob", text.as_bytes()), ObjectKind::Blob)));
            }
        }
    }

    #[test]
    fn no_commercial_checkout_packs_only_the_base_and_never_replaces_files() {
        let repo = tempdir().unwrap();
        let out = tempdir().unwrap();
        let mut base = init_repo(repo.path());
        commit_files(&mut base, "base", &[("lib.rs", Some("source"))]);
        fs::create_dir_all(repo.path().join("apps/commercial")).unwrap();
        let pack = || pack_repo(repo.path(), out.path(), &mut |_| {});
        pack().unwrap();
        assert!(!out.path().join("apps.pack").exists());
        let file = out.path().join("git.pack");
        let first = fs::read(&file).unwrap();
        commit_files(&mut base, "edit", &[("lib.rs", Some("changed"))]);
        assert!(pack().is_err());
        assert_eq!(first, fs::read(file).unwrap());
    }

    #[test]
    fn require_exact_checkout_and_refuse_tracked_device_trees() {
        let repo = tempdir().unwrap();
        let out = tempdir().unwrap();
        let mut base = init_repo(repo.path());
        commit_files(&mut base, "boot", &[("boot/stock.dtb", Some("fixture"))]);
        let pack = |path: &Path| pack_repo(path, out.path(), &mut |_| {}).unwrap_err();
        assert!(pack(&repo.path().join("boot")).contains("not a Git checkout"));
        assert!(pack(repo.path()).contains("refusing to bundle"));
        assert!(!out.path().join("git.pack").exists());
    }
}
