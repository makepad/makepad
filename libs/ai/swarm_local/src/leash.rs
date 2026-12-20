//! Strict worktree and allowlist file leash for local swarm workers.
//!
//! All paths are resolved relative to a canonicalized `worktree_root`. Parent
//! traversals (`..`), absolute paths outside the worktree, and symlinks whose
//! target leaves the worktree (including dangling symlinks) are rejected with
//! [`LeashError::PathEscape`]. Writes are additionally restricted to the
//! task's `allowed_paths` (exact files or directory prefixes) with
//! [`LeashError::OutsideLeash`].

use std::fmt;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeashError {
    InvalidWorktree { path: PathBuf, reason: String },
    PathEscape { path: PathBuf, reason: String },
    OutsideLeash { path: PathBuf, allowed: Vec<PathBuf> },
    Io { path: PathBuf, reason: String },
}

impl fmt::Display for LeashError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorktree { path, reason } => {
                write!(f, "invalid worktree root '{}': {reason}", path.display())
            }
            Self::PathEscape { path, reason } => {
                write!(f, "path escape rejected for '{}': {reason}", path.display())
            }
            Self::OutsideLeash { path, allowed } => {
                let list: Vec<String> = allowed.iter().map(|p| p.display().to_string()).collect();
                write!(
                    f,
                    "write outside file leash for '{}' (allowed: [{}])",
                    path.display(),
                    list.join(", ")
                )
            }
            Self::Io { path, reason } => {
                write!(f, "filesystem error for '{}': {reason}", path.display())
            }
        }
    }
}

impl std::error::Error for LeashError {}

/// Canonicalized path guard for a single worker task.
#[derive(Clone, Debug)]
pub struct FileLeash {
    raw_root: PathBuf,
    worktree_root: PathBuf,
    allowed_paths: Vec<PathBuf>,
}

/// Resolved path guaranteed to reside inside `worktree_root`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPath {
    pub absolute: PathBuf,
    pub relative: PathBuf,
}

impl FileLeash {
    /// Creates a new leash rooted at `worktree_root` with write access
    /// limited to `allowed_paths` (exact files or directory prefixes).
    pub fn new(
        worktree_root: impl AsRef<Path>,
        allowed_paths: &[PathBuf],
    ) -> Result<Self, LeashError> {
        let raw_root = worktree_root.as_ref().to_path_buf();
        let meta = std::fs::metadata(&raw_root).map_err(|e| LeashError::InvalidWorktree {
            path: raw_root.clone(),
            reason: e.to_string(),
        })?;
        if !meta.is_dir() {
            return Err(LeashError::InvalidWorktree {
                path: raw_root,
                reason: "worktree_root is not a directory".to_string(),
            });
        }
        let canonical_root =
            std::fs::canonicalize(&raw_root).map_err(|e| LeashError::InvalidWorktree {
                path: raw_root.clone(),
                reason: e.to_string(),
            })?;

        let mut leash = Self {
            raw_root,
            worktree_root: canonical_root,
            allowed_paths: Vec::with_capacity(allowed_paths.len()),
        };

        for entry in allowed_paths {
            let resolved = leash.resolve_within_worktree(entry, true)?;
            if !leash.allowed_paths.contains(&resolved.relative) {
                leash.allowed_paths.push(resolved.relative);
            }
        }

        Ok(leash)
    }

    pub fn worktree_root(&self) -> &Path {
        &self.worktree_root
    }

    pub fn allowed_paths(&self) -> &[PathBuf] {
        &self.allowed_paths
    }

    /// Resolves a file path for reading (must stay inside `worktree_root`).
    pub fn resolve_read(&self, raw: impl AsRef<Path>) -> Result<ResolvedPath, LeashError> {
        self.resolve_within_worktree(raw.as_ref(), false)
    }

    /// Resolves a directory path for listing or searching (`None`, `""`, or
    /// `"."` resolve to `worktree_root`).
    pub fn resolve_dir(&self, raw: Option<&Path>) -> Result<ResolvedPath, LeashError> {
        match raw {
            None => Ok(ResolvedPath {
                absolute: self.worktree_root.clone(),
                relative: PathBuf::new(),
            }),
            Some(path) if path.as_os_str().is_empty() || path == Path::new(".") => {
                Ok(ResolvedPath {
                    absolute: self.worktree_root.clone(),
                    relative: PathBuf::new(),
                })
            }
            Some(path) => self.resolve_within_worktree(path, true),
        }
    }

    /// Resolves a file path for writing (must stay inside `worktree_root` AND
    /// match at least one entry in `allowed_paths`).
    pub fn resolve_write(&self, raw: impl AsRef<Path>) -> Result<ResolvedPath, LeashError> {
        let resolved = self.resolve_within_worktree(raw.as_ref(), false)?;
        if !self.is_write_allowed(&resolved.relative) {
            return Err(LeashError::OutsideLeash {
                path: resolved.relative,
                allowed: self.allowed_paths.clone(),
            });
        }
        Ok(resolved)
    }

    /// Returns true if a normalized worktree-relative path falls under any
    /// entry in `allowed_paths` (exact file or component-aware directory prefix).
    pub fn is_write_allowed(&self, relative: &Path) -> bool {
        if self.allowed_paths.is_empty() {
            return false;
        }
        self.allowed_paths.iter().any(|allowed| {
            if allowed.as_os_str().is_empty() {
                true
            } else {
                relative == allowed || relative.starts_with(allowed)
            }
        })
    }

    /// Verifies that an already-discovered filesystem entry inside a directory
    /// walk does not escape `worktree_root` via symlinks.
    pub fn verify_walk_entry(&self, path: &Path) -> Result<ResolvedPath, LeashError> {
        let canonical = std::fs::canonicalize(path).map_err(|e| LeashError::PathEscape {
            path: path.to_path_buf(),
            reason: format!("unable to resolve path safely: {e}"),
        })?;
        let relative = canonical
            .strip_prefix(&self.worktree_root)
            .map_err(|_| LeashError::PathEscape {
                path: path.to_path_buf(),
                reason: "symlink target escapes worktree_root".to_string(),
            })?
            .to_path_buf();
        Ok(ResolvedPath {
            absolute: canonical,
            relative,
        })
    }

    fn resolve_within_worktree(
        &self,
        raw: &Path,
        allow_root: bool,
    ) -> Result<ResolvedPath, LeashError> {
        let relative = self.normalize_relative(raw, allow_root)?;
        if relative.as_os_str().is_empty() {
            return Ok(ResolvedPath {
                absolute: self.worktree_root.clone(),
                relative,
            });
        }

        let candidate = self.worktree_root.join(&relative);
        match std::fs::canonicalize(&candidate) {
            Ok(canonical) => {
                let rel = canonical
                    .strip_prefix(&self.worktree_root)
                    .map_err(|_| LeashError::PathEscape {
                        path: raw.to_path_buf(),
                        reason: "resolved path escapes worktree_root".to_string(),
                    })?
                    .to_path_buf();
                Ok(ResolvedPath {
                    absolute: canonical,
                    relative: rel,
                })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.resolve_nonexistent(raw, &relative)
            }
            Err(err) => Err(LeashError::Io {
                path: raw.to_path_buf(),
                reason: err.to_string(),
            }),
        }
    }

    /// Validates paths whose leaf (or trailing subdirectories) do not yet exist
    /// while still rejecting dangling symlinks and intermediate symlink escapes.
    fn resolve_nonexistent(
        &self,
        raw: &Path,
        relative: &Path,
    ) -> Result<ResolvedPath, LeashError> {
        let mut cursor = self.worktree_root.clone();
        let mut remaining: Vec<&std::ffi::OsStr> = Vec::new();
        let mut found_missing = false;

        for comp in relative.components() {
            let Component::Normal(part) = comp else {
                return Err(LeashError::PathEscape {
                    path: raw.to_path_buf(),
                    reason: "unexpected non-normal path component".to_string(),
                });
            };
            if found_missing {
                remaining.push(part);
                continue;
            }
            let next = cursor.join(part);
            match std::fs::symlink_metadata(&next) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        let resolved_link = std::fs::canonicalize(&next).map_err(|_| {
                            LeashError::PathEscape {
                                path: raw.to_path_buf(),
                                reason: "dangling or unreadable symlink rejected".to_string(),
                            }
                        })?;
                        if !resolved_link.starts_with(&self.worktree_root) {
                            return Err(LeashError::PathEscape {
                                path: raw.to_path_buf(),
                                reason: "symlink escapes worktree_root".to_string(),
                            });
                        }
                        cursor = resolved_link;
                    } else {
                        cursor = std::fs::canonicalize(&next).map_err(|e| LeashError::Io {
                            path: raw.to_path_buf(),
                            reason: e.to_string(),
                        })?;
                        if !cursor.starts_with(&self.worktree_root) {
                            return Err(LeashError::PathEscape {
                                path: raw.to_path_buf(),
                                reason: "ancestor escapes worktree_root".to_string(),
                            });
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    found_missing = true;
                    remaining.push(part);
                }
                Err(err) => {
                    return Err(LeashError::Io {
                        path: raw.to_path_buf(),
                        reason: err.to_string(),
                    });
                }
            }
        }

        let mut absolute = cursor;
        for part in remaining {
            absolute.push(part);
        }
        let rel = absolute
            .strip_prefix(&self.worktree_root)
            .map_err(|_| LeashError::PathEscape {
                path: raw.to_path_buf(),
                reason: "resolved path escapes worktree_root".to_string(),
            })?
            .to_path_buf();
        Ok(ResolvedPath {
            absolute,
            relative: rel,
        })
    }

    fn normalize_relative(&self, raw: &Path, allow_root: bool) -> Result<PathBuf, LeashError> {
        if raw.as_os_str().is_empty() {
            if allow_root {
                return Ok(PathBuf::new());
            }
            return Err(LeashError::PathEscape {
                path: raw.to_path_buf(),
                reason: "empty path is not allowed".to_string(),
            });
        }

        // Reject any `..` traversal before stripping prefixes so lexical escapes
        // like `src/../../etc/passwd` or `<root>/../escape` never sneak through.
        for comp in raw.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(LeashError::PathEscape {
                    path: raw.to_path_buf(),
                    reason: "parent directory traversal ('..') is forbidden".to_string(),
                });
            }
        }

        let stripped: &Path = if raw.is_absolute() {
            if let Ok(rel) = raw.strip_prefix(&self.worktree_root) {
                rel
            } else if let Ok(rel) = raw.strip_prefix(&self.raw_root) {
                rel
            } else {
                return Err(LeashError::PathEscape {
                    path: raw.to_path_buf(),
                    reason: "absolute path is outside worktree_root".to_string(),
                });
            }
        } else {
            raw
        };

        let mut normalized = PathBuf::new();
        for comp in stripped.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(part) => normalized.push(part),
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(LeashError::PathEscape {
                        path: raw.to_path_buf(),
                        reason: "illegal path component".to_string(),
                    });
                }
            }
        }

        if normalized.as_os_str().is_empty() && !allow_root {
            return Err(LeashError::PathEscape {
                path: raw.to_path_buf(),
                reason: "path must name a file inside worktree_root".to_string(),
            });
        }

        Ok(normalized)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "makepad_swarm_leash_{label}_{}_{}",
                std::process::id(),
                seq
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn exact_allowlist_and_directory_prefix_enforcement() {
        let dir = TempDir::new("allowlist");
        std::fs::create_dir_all(dir.path.join("src/foo")).unwrap();
        std::fs::create_dir_all(dir.path.join("src/foobar")).unwrap();
        std::fs::write(dir.path.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(dir.path.join("src/other.rs"), "pub fn b() {}\n").unwrap();
        std::fs::write(dir.path.join("src/foo/mod.rs"), "pub fn c() {}\n").unwrap();
        std::fs::write(dir.path.join("src/foobar/mod.rs"), "pub fn d() {}\n").unwrap();

        let leash = FileLeash::new(
            &dir.path,
            &[PathBuf::from("src/lib.rs"), PathBuf::from("src/foo")],
        )
        .unwrap();

        // Exact file and directory prefix writes succeed.
        assert_eq!(
            leash.resolve_write("src/lib.rs").unwrap().relative,
            PathBuf::from("src/lib.rs")
        );
        assert_eq!(
            leash.resolve_write("./src/foo/mod.rs").unwrap().relative,
            PathBuf::from("src/foo/mod.rs")
        );
        // New file inside allowed directory prefix also succeeds.
        assert_eq!(
            leash.resolve_write("src/foo/new_file.rs").unwrap().relative,
            PathBuf::from("src/foo/new_file.rs")
        );

        // Sibling file is readable inside worktree, but forbidden for writes.
        assert!(leash.resolve_read("src/other.rs").is_ok());
        assert!(matches!(
            leash.resolve_write("src/other.rs"),
            Err(LeashError::OutsideLeash { .. })
        ));

        // Component boundary: `src/foo` must NOT allow `src/foobar/mod.rs`.
        assert!(matches!(
            leash.resolve_write("src/foobar/mod.rs"),
            Err(LeashError::OutsideLeash { .. })
        ));
    }

    #[test]
    fn rejects_parent_traversal_and_absolute_escape() {
        let dir = TempDir::new("traversal");
        std::fs::create_dir_all(dir.path.join("src")).unwrap();
        std::fs::write(dir.path.join("src/lib.rs"), "pub fn x() {}\n").unwrap();

        let leash = FileLeash::new(&dir.path, &[PathBuf::from("src")]).unwrap();

        assert!(matches!(
            leash.resolve_read("../outside.rs"),
            Err(LeashError::PathEscape { .. })
        ));
        assert!(matches!(
            leash.resolve_write("src/../../outside.rs"),
            Err(LeashError::PathEscape { .. })
        ));
        assert!(matches!(
            leash.resolve_write("src/../src/lib.rs"),
            Err(LeashError::PathEscape { .. })
        ));

        let outside = std::env::temp_dir().join("definitely_outside_worktree.rs");
        assert!(matches!(
            leash.resolve_read(&outside),
            Err(LeashError::PathEscape { .. })
        ));
        assert!(matches!(
            leash.resolve_write(&outside),
            Err(LeashError::PathEscape { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_for_files_dirs_and_dangling_targets() {
        use std::os::unix::fs::symlink;

        let worktree = TempDir::new("sym_wt");
        let outside = TempDir::new("sym_outside");
        let secret_file = outside.path.join("secret.txt");
        std::fs::write(&secret_file, "top-secret").unwrap();

        std::fs::create_dir_all(worktree.path.join("src")).unwrap();
        // Direct file symlink pointing outside worktree.
        symlink(&secret_file, worktree.path.join("src/escape_file.txt")).unwrap();
        // Directory symlink pointing outside worktree.
        symlink(&outside.path, worktree.path.join("src/escape_dir")).unwrap();
        // Dangling symlink pointing to a nonexistent file outside worktree.
        symlink(
            outside.path.join("new_outside.txt"),
            worktree.path.join("src/dangling_escape.txt"),
        )
        .unwrap();
        // In-worktree symlink stays allowed if its resolved target is inside allowed_paths.
        std::fs::write(worktree.path.join("src/real.rs"), "fn ok() {}\n").unwrap();
        symlink(
            worktree.path.join("src/real.rs"),
            worktree.path.join("src/alias.rs"),
        )
        .unwrap();

        let leash = FileLeash::new(&worktree.path, &[PathBuf::from("src")]).unwrap();

        assert!(matches!(
            leash.resolve_read("src/escape_file.txt"),
            Err(LeashError::PathEscape { .. })
        ));
        assert!(matches!(
            leash.resolve_write("src/escape_file.txt"),
            Err(LeashError::PathEscape { .. })
        ));
        assert!(matches!(
            leash.resolve_read("src/escape_dir/secret.txt"),
            Err(LeashError::PathEscape { .. })
        ));
        assert!(matches!(
            leash.resolve_write("src/escape_dir/new_file.txt"),
            Err(LeashError::PathEscape { .. })
        ));
        assert!(matches!(
            leash.resolve_write("src/dangling_escape.txt"),
            Err(LeashError::PathEscape { .. })
        ));
        // Valid internal symlink resolves to the canonical worktree path.
        assert_eq!(
            leash.resolve_write("src/alias.rs").unwrap().relative,
            PathBuf::from("src/real.rs")
        );
    }

    #[test]
    fn empty_allowlist_permits_reads_and_blocks_all_writes() {
        let dir = TempDir::new("readonly");
        std::fs::write(dir.path.join("README.md"), "hello").unwrap();

        let leash = FileLeash::new(&dir.path, &[]).unwrap();
        assert!(leash.resolve_read("README.md").is_ok());
        assert!(matches!(
            leash.resolve_write("README.md"),
            Err(LeashError::OutsideLeash { .. })
        ));
    }
}
