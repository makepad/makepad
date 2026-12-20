//! Finds large files on their way into history: weights, captures and binaries that every clone
//! would carry from then on.
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fmt;

use crate::ignore::wildmatch;
use crate::reach::Range;
use crate::{diff_trees, GitError, ObjectId, ObjectKind, Repository, Tree, TreeChange};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobSizeLimits {
    /// Blobs above this many bytes are reported.
    pub warn_bytes: u64,
    /// Blobs above this many bytes must not go in.
    pub fail_bytes: u64,
    /// Paths never reported: git-style globs over the whole path (`*` stays in one directory,
    /// `**/` crosses them).
    pub allow: Vec<String>,
}

impl Default for BlobSizeLimits {
    fn default() -> Self {
        Self { warn_bytes: 5 << 20, fail_bytes: 25 << 20, allow: Vec::new() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobSeverity {
    Warning,
    Failure,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OversizedBlob {
    pub path: String,
    pub oid: ObjectId,
    pub size_bytes: u64,
    pub severity: BlobSeverity,
}

impl fmt::Display for OversizedBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let word = match self.severity {
            BlobSeverity::Warning => "warning",
            BlobSeverity::Failure => "error",
        };
        write!(f, "{word}: {} is {:.1} MiB ({})", self.path, self.size_bytes as f64 / (1 << 20) as f64, self.oid)
    }
}

/// The oversized blobs `new` adds or grows beyond `old`, sorted by path. Each is a commit or a tree
/// ([`Repository::index_to_tree`] for a pre-commit check); `None` is the empty tree. A renamed file
/// adds no blob and is not reported; a copy is.
pub fn check_blob_sizes(
    repo: &mut Repository,
    old: Option<&ObjectId>,
    new: &ObjectId,
    limits: &BlobSizeLimits,
) -> Result<Vec<OversizedBlob>, GitError> {
    let old = match old {
        Some(oid) => root_tree(repo, oid)?,
        None => Tree { entries: Vec::new() },
    };
    let new = root_tree(repo, new)?;
    let changes = diff_trees(&old, &new, "", &mut |oid| repo.read_tree(oid))?;
    let replaced: HashSet<ObjectId> = changes.iter().filter_map(|change| match change {
        TreeChange::Deleted { oid, .. } | TreeChange::Modified { old_oid: oid, .. } => Some(*oid),
        TreeChange::Added { .. } => None,
    }).collect();
    let mut found = Vec::new();
    for change in changes {
        let (path, oid, mode, before) = match change {
            TreeChange::Deleted { .. } => continue,
            TreeChange::Added { path, oid, mode } => (path, oid, mode, None),
            // a file that took a symlink's or a submodule's place is new
            TreeChange::Modified { path, old_oid, new_oid, old_mode, new_mode } =>
                (path, new_oid, new_mode, is_file(old_mode).then_some(old_oid)),
        };
        if !is_file(mode) || replaced.contains(&oid) { continue; }
        if limits.allow.iter().any(|glob| wildmatch(glob.as_bytes(), path.as_bytes())) { continue; }
        let size_bytes = repo.object_size(&oid)?;
        let severity = match size_bytes {
            n if n > limits.fail_bytes => BlobSeverity::Failure,
            n if n > limits.warn_bytes => BlobSeverity::Warning,
            _ => continue,
        };
        if let Some(before) = before {
            if repo.object_size(&before)? >= size_bytes { continue; }
        }
        found.push(OversizedBlob { path, oid, size_bytes, severity });
    }
    Ok(found)
}

/// The oversized blobs any commit of `range` adds over all of its parents, for a push that keeps its
/// commits: a blob a later commit deletes still travels, and stays in history.
pub fn check_range_blob_sizes(
    repo: &mut Repository,
    range: &Range,
    limits: &BlobSizeLimits,
) -> Result<Vec<OversizedBlob>, GitError> {
    let shallow = repo.shallow_boundary()?;
    let mut found: Vec<OversizedBlob> = Vec::new();
    for (oid, commit) in &range.commits {
        // A boundary's parents are not here to compare with: report every large blob it has.
        let parents = if shallow.contains(oid) { &[] } else { commit.parents.as_slice() };
        let mut added = check_blob_sizes(repo, parents.first(), oid, limits)?;
        for parent in parents.iter().skip(1) {
            let tree = repo.read_commit(parent)?.tree;
            let mut own = Vec::new();
            for blob in added {
                if repo.entry_at(&tree, &blob.path)? != Some(blob.oid) { own.push(blob); }
            }
            added = own;
        }
        found.extend(added);
    }
    found.sort_by(|a, b| (&a.path, a.oid).cmp(&(&b.path, b.oid)));
    found.dedup();
    Ok(found)
}

fn is_file(mode: u32) -> bool {
    mode & 0o170000 == 0o100000
}

fn root_tree(repo: &mut Repository, oid: &ObjectId) -> Result<Tree, GitError> {
    let object = repo.read_object(oid)?;
    match object.kind {
        ObjectKind::Commit => repo.read_tree(&crate::commit::parse_commit(&object.data)?.tree),
        ObjectKind::Tree => crate::tree::parse_tree(&object.data),
        kind => Err(GitError::InvalidObject(format!("expected a commit or tree, got {kind:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{commit_files, init_repo, tempdir};
    use crate::{Commit, Reach};

    fn limits(allow: &[&str]) -> BlobSizeLimits {
        BlobSizeLimits { warn_bytes: 100, fail_bytes: 1000, allow: allow.iter().map(|s| s.to_string()).collect() }
    }

    fn names(found: &[OversizedBlob]) -> Vec<(&str, u64, BlobSeverity)> {
        found.iter().map(|b| (b.path.as_str(), b.size_bytes, b.severity)).collect()
    }

    #[test]
    fn added_and_grown_blobs_are_reported_by_size() {
        use BlobSeverity::*;
        let tmp = tempdir().unwrap();
        let mut repo = init_repo(tmp.path());
        let text = |fill: &str, n: usize| fill.repeat(n);
        let base = commit_files(&mut repo, "base", &[
            ("old/large", Some(&text("o", 2000))), ("grows", Some(&text("g", 150))), ("shrinks", Some(&text("s", 900))), ("moves", Some(&text("m", 1500))),
        ]);
        let all = check_blob_sizes(&mut repo, None, &base, &limits(&[])).unwrap();
        assert_eq!(names(&all), [("grows", 150, Warning), ("moves", 1500, Failure), ("old/large", 2000, Failure), ("shrinks", 900, Warning)]);

        let tip = commit_files(&mut repo, "tip", &[
            ("at_warn", Some(&text("w", 100))), ("at_fail", Some(&text("f", 1000))), ("dir/weights.bin", Some(&text("b", 1001))),
            ("grows", Some(&text("g", 151))), ("shrinks", Some(&text("s", 800))), ("moves", None), ("moved", Some(&text("m", 1500))),
        ]);
        let found = check_blob_sizes(&mut repo, Some(&base), &tip, &limits(&[])).unwrap();
        assert_eq!(names(&found), [("at_fail", 1000, Warning), ("dir/weights.bin", 1001, Failure), ("grows", 151, Warning)]);
        assert_eq!(found[1].oid, crate::oid::hash_object("blob", text("b", 1001).as_bytes()));
        assert_eq!(found[1].to_string(), format!("error: dir/weights.bin is 0.0 MiB ({})", found[1].oid));
        let allowed = check_blob_sizes(&mut repo, Some(&base), &tip, &limits(&["**/*.bin", "at_*"])).unwrap();
        assert_eq!(names(&allowed), [("grows", 151, Warning)]);

        // before the commit exists: the index's tree against HEAD
        fs_write_and_stage(&mut repo, "staged", &text("i", 5000));
        let index = repo.read_index().unwrap();
        let tree = repo.index_to_tree(&index).unwrap();
        assert_eq!(names(&check_blob_sizes(&mut repo, Some(&tip), &tree, &limits(&[])).unwrap()), [("staged", 5000, Failure)]);
    }

    fn fs_write_and_stage(repo: &mut Repository, path: &str, text: &str) {
        std::fs::write(repo.workdir.join(path), text).unwrap();
        repo.stage_file(path).unwrap();
    }

    #[test]
    fn a_range_reports_blobs_its_tip_no_longer_has() {
        let tmp = tempdir().unwrap();
        let mut repo = init_repo(tmp.path());
        let big = "x".repeat(2000);
        let base = commit_files(&mut repo, "base", &[("a", Some("a"))]);
        let upstream = commit_files(&mut repo, "upstream", &[("already/pushed", Some(&big))]);
        repo.create_branch("lane", &base).unwrap();
        repo.checkout_branch("lane").unwrap();
        commit_files(&mut repo, "oops", &[("capture", Some(&"c".repeat(3000)))]);
        let removed = commit_files(&mut repo, "remove it", &[("capture", None)]);
        assert!(check_blob_sizes(&mut repo, Some(&base), &removed, &limits(&[])).unwrap().is_empty());

        // the lane merges upstream, whose large file is not the lane's doing
        let tip = commit_files(&mut repo, "merge", &[("already/pushed", Some(&big))]);
        let merge = Commit { parents: vec![removed, upstream], ..repo.read_commit(&tip).unwrap() };
        let merge = repo.write_commit(&merge).unwrap();
        let mut pushed = Reach::new();
        pushed.advance(&mut repo, upstream).unwrap();
        let range = pushed.range(&mut repo, merge).unwrap();
        assert_eq!(range.commits.len(), 3);
        let found = check_range_blob_sizes(&mut repo, &range, &limits(&[])).unwrap();
        assert_eq!(names(&found), [("capture", 3000, BlobSeverity::Failure)]);

        // without the parents to compare with, everything large in the commit counts
        repo.add_shallow(&[merge]).unwrap();
        let range = Reach::new().range(&mut repo, merge).unwrap();
        let found = check_range_blob_sizes(&mut repo, &range, &limits(&[])).unwrap();
        assert_eq!(names(&found), [("already/pushed", 2000, BlobSeverity::Failure)]);
    }
}
