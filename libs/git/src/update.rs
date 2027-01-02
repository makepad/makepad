//! What moving from one commit to another asks of a running Makepad OS node: nothing, a live
//! reload from source, or a rebuilt kernel and resident in the other boot slot.
//!
//! Trees are compared by id, so only directories that differ are read.
#![forbid(unsafe_code)]

use crate::tree::{self, Tree};
use crate::{diff, GitError, ObjectId, Repository};

/// The paths compiled into a boot slot. Everything else reloads live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateBoundary {
    /// Directories or files of the kernel and the resident.
    pub paths: Vec<String>,
    /// The std sources the resident is built with (`/std` on a node). Always part of the boundary.
    pub std_path: String,
}

impl Default for UpdateBoundary {
    /// Every `os/` crate that `os/kernel` or `os/relax_host` links, and the Relax std.
    fn default() -> Self {
        let paths = [
            "abi", "arm64_softvm", "core", "desklink", "drivers", "gpu_exec", "relax_host", "kernel",
            "net", "platforms", "std_shim", "video_codec", "vmm", "wm",
        ];
        Self {
            paths: paths.iter().map(|name| format!("os/{name}")).collect(),
            std_path: "libs/relax/compiler/std".into(),
        }
    }
}

impl UpdateBoundary {
    fn all(&self) -> impl Iterator<Item = &str> {
        self.paths.iter().chain([&self.std_path]).map(|path| path.trim_matches('/'))
    }

    fn contains(&self, path: &str) -> bool {
        self.all().any(|b| path.strip_prefix(b).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateKind {
    /// Both commits hold the same files, whatever their history.
    NoChange,
    /// Only sources outside the boundary changed: reload them in place, no reboot.
    LiveHotReload,
    /// The kernel, the resident or std changed: build the other slot, then reboot into it.
    SlotBRebuildRequired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateClassification {
    pub kind: UpdateKind,
    /// Every added, removed or modified file, sorted.
    pub changed_paths: Vec<String>,
    /// Those of `changed_paths` inside the boundary.
    pub boundary_changed_paths: Vec<String>,
    /// The std tree of the new commit; `None` when it has none.
    pub std_tree_oid: Option<ObjectId>,
}

/// Classify the update from `old` to `new`. Neither has to descend from the other.
pub fn classify_update(
    repo: &mut Repository,
    old: &ObjectId,
    new: &ObjectId,
    boundary: &UpdateBoundary,
) -> Result<UpdateClassification, GitError> {
    let old = repo.read_commit(old)?.tree;
    let new = repo.read_commit(new)?.tree;
    classify_trees(old, new, boundary, &mut |oid| repo.read_tree(oid))
}

/// [`classify_update`] between two root trees, for a store that is no [`Repository`].
pub fn classify_trees(
    old: ObjectId,
    new: ObjectId,
    boundary: &UpdateBoundary,
    read_tree: &mut dyn FnMut(&ObjectId) -> Result<Tree, GitError>,
) -> Result<UpdateClassification, GitError> {
    let std_tree_oid = tree::entry_at(new, &boundary.std_path, read_tree)?;
    let mut changed_paths = Vec::new();
    if old != new {
        let (old_tree, new_tree) = (read_tree(&old)?, read_tree(&new)?);
        changed_paths.extend(diff::diff_trees(&old_tree, &new_tree, "", read_tree)?.iter().map(|c| c.path().to_owned()));
    }
    let boundary_changed_paths: Vec<_> = changed_paths.iter().filter(|path| boundary.contains(path)).cloned().collect();
    let kind = if old == new {
        UpdateKind::NoChange
    } else if !boundary_changed_paths.is_empty() {
        UpdateKind::SlotBRebuildRequired
    } else {
        // A boundary path that exists nowhere protects nothing: after a rename, kernel changes
        // would pass for live ones.
        for path in boundary.all() {
            if tree::entry_at(new, path, read_tree)?.is_none() {
                return Err(GitError::InvalidRef(format!("update boundary {path:?} is in neither commit")));
            }
        }
        UpdateKind::LiveHotReload
    };
    Ok(UpdateClassification { kind, changed_paths, boundary_changed_paths, std_tree_oid })
}

/// The id of the tree (or file) at `path` in `commit`, reading one tree per path component. Two
/// commits with equal ids there hold the same files there.
pub fn subtree_oid(repo: &mut Repository, commit: &ObjectId, path: &str) -> Result<Option<ObjectId>, GitError> {
    let tree = repo.read_commit(commit)?.tree;
    repo.entry_at(&tree, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{commit_files, init_repo, tempdir};
    use std::collections::BTreeSet;

    fn boundary() -> UpdateBoundary {
        UpdateBoundary { paths: vec!["os/kernel".into(), "os/abi".into()], std_path: "std".into() }
    }

    const SEED: &[(&str, Option<&str>)] = &[
        ("apps/a/main", Some("a")), ("apps/b/main", Some("b")), ("libs/z/lib", Some("z")),
        ("os/abi/lib", Some("abi")), ("os/kernel/main", Some("k")), ("os/kernel_docs/page", Some("d")), ("std/core/lib", Some("s")),
    ];

    #[test]
    fn the_boundary_decides_between_reload_and_rebuild() {
        let tmp = tempdir().unwrap();
        let mut repo = init_repo(tmp.path());
        let base = commit_files(&mut repo, "seed", SEED);
        let std = subtree_oid(&mut repo, &base, "std").unwrap();
        assert!(std.is_some());
        let mut step = |edits: &[(&str, Option<&str>)]| {
            let from = repo.head_oid().unwrap();
            let to = commit_files(&mut repo, "step", edits);
            let update = classify_update(&mut repo, &from, &to, &boundary()).unwrap();
            assert_eq!(update.std_tree_oid, subtree_oid(&mut repo, &to, "std").unwrap());
            update
        };
        let same = step(&[]);
        assert_eq!((same.kind, same.changed_paths.len()), (UpdateKind::NoChange, 0), "another commit of the same tree");

        let live = step(&[("apps/a/main", Some("a2")), ("libs/new", Some("n")), ("os/kernel_docs/page", None)]);
        assert_eq!(live.kind, UpdateKind::LiveHotReload, "os/kernel_docs is not under os/kernel");
        assert_eq!(live.changed_paths, ["apps/a/main", "libs/new", "os/kernel_docs/page"]);
        assert_eq!((live.boundary_changed_paths.len(), live.std_tree_oid), (0, std));

        let kernel = step(&[("apps/a/main", Some("a3")), ("os/kernel/main", Some("k2"))]);
        assert_eq!(kernel.kind, UpdateKind::SlotBRebuildRequired);
        assert_eq!(kernel.boundary_changed_paths, ["os/kernel/main"]);
        assert_eq!(kernel.changed_paths.len(), 2);

        let std_change = step(&[("std/core/lib", Some("s2"))]);
        assert_eq!(std_change.kind, UpdateKind::SlotBRebuildRequired);
        assert_ne!(std_change.std_tree_oid, std);

        // a boundary directory that moves away is a rebuild; once it is gone, the list is out of date
        assert_eq!(step(&[("os/abi/lib", None)]).kind, UpdateKind::SlotBRebuildRequired);
        let from = repo.head_oid().unwrap();
        let to = commit_files(&mut repo, "app", &[("apps/b/main", Some("b2"))]);
        let error = classify_update(&mut repo, &from, &to, &boundary()).unwrap_err().to_string();
        assert!(error.contains("os/abi"), "{error}");
    }

    #[test]
    fn unchanged_directories_are_never_read() {
        let tmp = tempdir().unwrap();
        let mut repo = init_repo(tmp.path());
        let old = commit_files(&mut repo, "seed", SEED);
        let new = commit_files(&mut repo, "app", &[("apps/a/main", Some("a2"))]);
        let mut expected = BTreeSet::new();
        for commit in [old, new] {
            for path in ["", "apps", "apps/a"] { expected.insert(subtree_oid(&mut repo, &commit, path).unwrap().unwrap()); }
        }
        // read to find os/kernel in it
        expected.insert(subtree_oid(&mut repo, &new, "os").unwrap().unwrap());
        let (old, new) = (repo.read_commit(&old).unwrap().tree, repo.read_commit(&new).unwrap().tree);
        let mut read = BTreeSet::new();
        let update = classify_trees(old, new, &boundary(), &mut |oid| {
            read.insert(*oid);
            repo.read_tree(oid)
        }).unwrap();
        assert_eq!(update.kind, UpdateKind::LiveHotReload);
        assert_eq!(read, expected);
    }
}
