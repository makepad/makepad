//! The one directory an agent may touch, and the gate its changes pass
//! before they reach the host.
//!
//! In copy-on-write mode the agent never sees the user's workspace: it gets
//! a copy in a sandbox directory (file clones where the file system has
//! them, so the copy is cheap), and the guest's virtio-fs share points at
//! that copy. What the agent changed is then a [`DiffSummary`] the user
//! reviews; [`Workspace::apply_approved_diff`] writes the approved entries
//! back and [`Workspace::discard_sandbox`] throws the rest away.
//!
//! The sandbox is written by untrusted code, so the gate trusts nothing in
//! it: paths are checked component by component, symbolic links are never
//! followed, and every file that is applied must still hash to what the user
//! reviewed, on both sides.
//!
//! A workspace is one chosen directory, never the file system root, the home
//! directory or anything that contains it.

#[path = "cow_workspace_diff.rs"]
mod diff;
#[path = "cow_workspace_paths.rs"]
mod paths;
#[path = "cow_workspace_gate.rs"]
mod gate;
#[path = "cow_workspace_overlay.rs"]
mod overlay;
#[cfg(test)]
#[path = "cow_workspace_tests.rs"]
mod tests;

pub use diff::unified_diff;
use diff::{preview, read_side, Sha256};
pub use paths::{classify_apply_risk, ApplyRisk};
pub use paths::open_regular_nofollow;
pub(crate) use paths::Directory as WorkspaceRoot;
use paths::{mode_of, open_regular_nofollow as open_regular, Directory};
pub use overlay::{adapt_overlay_diff, apply_overlay_diff, OverlayApplyEntry, OverlayDiffSummary};
pub(crate) use overlay::{apply_mounted_diff, review_overlay_entries};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The file that marks a directory as a sandbox this module made, and so one
/// it may delete.
const MARKER: &str = ".makepad-agent-vm-sandbox";
/// The directory inside a sandbox that holds the workspace copy.
const TREE: &str = "workspace";

/// How the guest gets at the workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceMode {
    /// The guest works on a copy; changes reach the host through the gate.
    CopyOnWrite,
    /// The guest mounts the directory itself, read-write. No gate.
    DirectReadWrite,
    /// The guest mounts the directory itself, read-only.
    DirectReadOnly,
}

/// Why a workspace was refused or an operation on it failed.
#[derive(Debug)]
pub enum WorkspaceError {
    /// The directory may not be shared with a guest.
    Refused(String),
    Io(io::Error),
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkspaceError::Refused(why) => write!(f, "workspace refused: {why}"),
            WorkspaceError::Io(err) => write!(f, "workspace I/O error: {err}"),
        }
    }
}

impl std::error::Error for WorkspaceError {}

impl From<io::Error> for WorkspaceError {
    fn from(err: io::Error) -> Self {
        WorkspaceError::Io(err)
    }
}

fn refused<T>(why: impl Into<String>) -> Result<T, WorkspaceError> {
    Err(WorkspaceError::Refused(why.into()))
}

/// Checks that `path` is a directory a guest may be given and returns it in
/// canonical form. `home` is the user's home directory when known.
pub fn validate_workspace_root(path: &Path, home: Option<&Path>) -> Result<PathBuf, WorkspaceError> {
    let canonical = fs::canonicalize(path)?;
    if !canonical.is_dir() {
        return refused(format!("{} is not a directory", path.display()));
    }
    let depth = canonical.components().filter(|c| matches!(c, Component::Normal(_))).count();
    if depth == 0 {
        return refused("the file system root is never shared");
    }
    if depth == 1 {
        return refused(format!("{} is a top-level system directory", canonical.display()));
    }
    if let Some(home) = home.and_then(|home| fs::canonicalize(home).ok()) {
        if canonical == home {
            return refused("the home directory is never shared; choose one project directory");
        }
        if home.starts_with(&canonical) {
            return refused(format!("{} contains the home directory", canonical.display()));
        }
    }
    Ok(canonical)
}

/// The user's home directory, from the environment.
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
}

/// What changed about a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    Added,
    Modified,
    Deleted,
}

/// A SHA-256 review digest. Files bind their content and permissions, links
/// bind their target, and deletions also bind the parents eligible for pruning.
pub type Fingerprint = [u8; 32];

/// One changed path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffEntry {
    /// The path relative to the workspace root.
    pub path: PathBuf,
    pub kind: DiffKind,
    /// The sandbox side as reviewed (`None` for a deletion).
    pub sandbox: Option<Fingerprint>,
    /// The host side as reviewed (`None` for an addition).
    pub original: Option<Fingerprint>,
    /// A unified text diff, or a one-line note for binary and large files.
    pub preview: String,
}

/// Everything the sandbox changed against the host workspace, sorted by path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffSummary {
    pub entries: Vec<DiffEntry>,
}

impl DiffSummary {
    pub fn count(&self, kind: DiffKind) -> usize {
        self.entries.iter().filter(|e| e.kind == kind).count()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// What [`Workspace::apply_approved_diff`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyReport {
    pub applied: Vec<PathBuf>,
    /// Paths whose reviewed permission bits were installed.
    pub mode_applied: Vec<PathBuf>,
    /// Paths whose requested mode the host cannot set.
    pub mode_skipped: Vec<PathBuf>,
    /// Entries that were not applied, each with the reason.
    pub skipped: Vec<(PathBuf, String)>,
}

#[derive(Debug)]
struct DiskRoots {
    host: Directory,
    tree: Directory,
    // Only the most recent review can implicitly remove an emptied parent.
    // The fingerprint on a deletion binds its approved set of parents.
    deletions: std::sync::Mutex<BTreeMap<(PathBuf, Fingerprint), ReviewedDeletion>>,
}

#[derive(Clone, Debug)]
struct ReviewedDeletion {
    file_digest: Fingerprint,
    parents: Vec<(PathBuf, fs::Metadata)>,
}

/// A prepared workspace.
#[derive(Debug)]
pub struct Workspace {
    original: PathBuf,
    /// The sandbox directory (marker and tree) in copy-on-write mode.
    sandbox: Option<PathBuf>,
    mode: WorkspaceMode,
    excludes: Vec<String>,
    roots: Option<DiskRoots>,
}

static SANDBOX_SERIAL: AtomicU64 = AtomicU64::new(0);

impl Workspace {
    /// Prepares `original` for a guest.
    ///
    /// In copy-on-write mode a fresh sandbox is made under `sandbox_root`
    /// and the workspace is copied into it. Directory entries named in
    /// `excludes` (build output such as `target`) are not copied and never
    /// take part in a diff.
    pub fn prepare(
        original: &Path,
        sandbox_root: &Path,
        mode: WorkspaceMode,
        excludes: &[&str],
    ) -> Result<Workspace, WorkspaceError> {
        let original = validate_workspace_root(original, home_dir().as_deref())?;
        let excludes: Vec<String> = excludes.iter().map(|s| s.to_string()).collect();
        if mode != WorkspaceMode::CopyOnWrite {
            return Ok(Workspace { original, sandbox: None, mode, excludes, roots: None });
        }
        fs::create_dir_all(sandbox_root)?;
        let root = fs::canonicalize(sandbox_root)?;
        if root.starts_with(&original) {
            return refused("the sandbox directory is inside the workspace");
        }
        if original.starts_with(&root) {
            return refused("the workspace is inside the sandbox directory");
        }
        let name = original.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let serial = SANDBOX_SERIAL.fetch_add(1, Ordering::SeqCst);
        let sandbox = root.join(format!("{name}-{}-{serial}", std::process::id()));
        fs::create_dir(&sandbox)?;
        fs::write(sandbox.join(MARKER), original.to_string_lossy().as_bytes())?;
        let tree = sandbox.join(TREE);
        fs::create_dir(&tree)?;
        let roots = DiskRoots {
            host: Directory::pin(&original)?, tree: Directory::pin(&tree)?, deletions: Default::default(),
        };
        copy_tree(&roots.host, &roots.tree, &excludes)?;
        let workspace = Workspace { original, sandbox: Some(sandbox), mode, excludes, roots: Some(roots) };
        Ok(workspace)
    }

    /// The user's workspace on the host.
    pub fn original(&self) -> &Path {
        &self.original
    }

    pub fn mode(&self) -> WorkspaceMode {
        self.mode
    }

    /// The directory the guest's virtio-fs share points at: the sandbox copy
    /// in copy-on-write mode, the workspace itself otherwise.
    pub fn share_path(&self) -> PathBuf {
        match &self.sandbox {
            Some(sandbox) => sandbox.join(TREE),
            None => self.original.clone(),
        }
    }

    /// Whether the share is to be mounted read-only.
    pub fn read_only(&self) -> bool {
        self.mode == WorkspaceMode::DirectReadOnly
    }

    /// What the sandbox changed against the host workspace. Empty outside
    /// copy-on-write mode, where there is no second copy to compare.
    pub fn diff(&self) -> Result<DiffSummary, WorkspaceError> {
        let Some(roots) = self.checked_roots()? else {
            return Ok(DiffSummary::default());
        };
        let (original, tree) = (&roots.host, &roots.tree);
        let mut deletions = BTreeMap::new();
        let before = list_tree(&original, &self.excludes)?;
        let after = list_tree(&tree, &self.excludes)?;
        let mut entries = Vec::new();
        for (path, old) in &before {
            let new = after.get(path);
            if new.is_some_and(|new| !old.symlink && old == new && old.modified.is_some()) {
                continue;
            }
            let host = original.walk(path.parent().unwrap_or(Path::new("")), false)?;
            let name = path.file_name().unwrap();
            let a = host.path.join(name);
            if let Some(new) = new {
                let guest = tree.walk(path.parent().unwrap_or(Path::new("")), false)?;
                let b = guest.path.join(name);
                if !same_entry(&a, old, &b, new)? {
                    let (old, new) = (read_side(&a)?, read_side(&b)?);
                    entries.push(DiffEntry {
                        path: path.clone(),
                        kind: DiffKind::Modified,
                        sandbox: Some(new.digest),
                        original: Some(old.digest),
                        preview: preview(Some(old), Some(new), path),
                    });
                }
            } else {
                let old = read_side(&a)?;
                let file_digest = old.digest;
                let (digest, parents) = reviewed_parents(original, tree, path, file_digest)?;
                deletions.insert((path.clone(), digest), ReviewedDeletion { file_digest, parents });
                entries.push(DiffEntry {
                    path: path.clone(), kind: DiffKind::Deleted, sandbox: None,
                    original: Some(digest), preview: preview(Some(old), None, path),
                });
            }
        }
        for path in after.keys().filter(|path| !before.contains_key(*path)) {
            let guest = tree.walk(path.parent().unwrap_or(Path::new("")), false)?;
            let b = guest.path.join(path.file_name().unwrap());
            let new = read_side(&b)?;
            entries.push(DiffEntry {
                path: path.clone(), kind: DiffKind::Added, sandbox: Some(new.digest),
                original: None, preview: preview(None, Some(new), path),
            });
        }
        *roots.deletions.lock().unwrap_or_else(|e| e.into_inner()) = deletions;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(DiffSummary { entries })
    }

    /// Writes the approved entries of a reviewed diff to the host workspace.
    ///
    /// An entry is applied only when both sides still are what the review
    /// saw: the host file was not edited meanwhile and the sandbox file was
    /// not swapped. Anything else is skipped with its reason; the rest still
    /// applies. Nothing outside the workspace is ever written, and no
    /// symbolic link is followed on either side.
    pub fn apply_approved_diff(&self, approved: &[DiffEntry]) -> Result<ApplyReport, WorkspaceError> {
        self.apply_approved_diff_with_exec(approved, &BTreeSet::new())
    }

    /// The caller obtained separate, per-path approval to apply these host execution risks.
    pub fn apply_approved_diff_with_exec(
        &self, approved: &[DiffEntry], approved_exec_paths: &BTreeSet<PathBuf>,
    ) -> Result<ApplyReport, WorkspaceError> {
        let Some(roots) = self.checked_roots()? else {
            return refused("this workspace has no sandbox to apply from");
        };
        let source = gate::Source::Sandbox(roots);
        let requests = approved.iter().map(|e| gate::Review::Sandbox(e, approved_exec_paths.contains(&e.path)));
        gate::apply(&roots.host, source, requests, &self.excludes, gate::NATIVE_MODES)
    }

    fn checked_roots(&self) -> io::Result<Option<&DiskRoots>> {
        if let (Some(roots), Some(sandbox)) = (&self.roots, &self.sandbox) {
            roots.host.verify_location(&self.original)?;
            roots.tree.verify_location(&sandbox.join(TREE))?;
        }
        Ok(self.roots.as_ref())
    }

    /// Deletes the sandbox and everything in it. The host workspace is not
    /// touched. A no-op outside copy-on-write mode.
    pub fn discard_sandbox(self) -> Result<(), WorkspaceError> {
        let Some(sandbox) = &self.sandbox else {
            return Ok(());
        };
        // Resolve the owned sandbox through its pinned parent, including
        // when an ancestor of the original path was replaced after prepare.
        let parent = Directory::pin(sandbox.parent().ok_or_else(|| io::Error::other("no sandbox parent"))?)?;
        let name = sandbox.file_name().ok_or_else(|| io::Error::other("no sandbox name"))?;
        let dir = parent.child(name)?;
        if let Some(roots) = &self.roots {
            let tree = dir.child(TREE.as_ref())?;
            if !paths::same_object(&tree.file().metadata()?, &roots.tree.file().metadata()?) {
                return refused("the sandbox tree was replaced");
            }
        }
        if !fs::symlink_metadata(dir.path.join(MARKER)).is_ok_and(|meta| meta.is_file()) {
            return refused(format!("{} is not a sandbox this workspace made", sandbox.display()));
        }
        drop(dir);
        drop(self.roots);
        fs::remove_dir_all(parent.path.join(name))?;
        Ok(())
    }
}

/// A deleted leaf authorizes pruning only directories absent at review.
fn reviewed_parents(host: &Directory, guest: &Directory, path: &Path, file: Fingerprint)
    -> io::Result<(Fingerprint, Vec<(PathBuf, fs::Metadata)>)> {
    let mut digest = Sha256::new();
    digest.update(b"deletion\0");
    digest.update(&file);
    let mut dirs = Vec::new();
    for rel in path.ancestors().skip(1).take_while(|rel| !rel.as_os_str().is_empty()) {
        match guest.walk(rel, false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => break,
        }
        let d = host.walk(rel, false)?.file().metadata()?;
        let bytes = rel.as_os_str().as_encoded_bytes();
        digest.update(&(bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            digest.update(&d.dev().to_le_bytes());
            digest.update(&d.ino().to_le_bytes());
        }
        dirs.push((rel.to_owned(), d));
    }
    Ok((digest.finish(), dirs))
}

// ---- tree walking ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Leaf {
    symlink: bool,
    len: u64,
    modified: Option<std::time::SystemTime>,
    mode: Option<u32>,
}

/// Every file and symbolic link under `root`, by relative path. Directories
/// are walked, never followed through a link; sockets, pipes and devices are
/// left out.
fn list_tree(root: &Directory, excludes: &[String]) -> io::Result<BTreeMap<PathBuf, Leaf>> {
    let mut out = BTreeMap::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        let dir = root.walk(&rel, false)?;
        for entry in fs::read_dir(&dir.path)? {
            let entry = entry?;
            let name = entry.file_name();
            if excludes.iter().any(|ex| name.to_str() == Some(ex.as_str())) {
                continue;
            }
            let meta = entry.metadata()?;
            let path = rel.join(&name);
            if meta.is_dir() {
                pending.push(path);
            } else if meta.file_type().is_symlink() || meta.is_file() {
                let leaf = Leaf {
                    symlink: meta.file_type().is_symlink(),
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    mode: mode_of(&meta),
                };
                out.insert(path, leaf);
            }
        }
    }
    Ok(out)
}

/// Copies the tree at `from` into the existing directory `to`. Files keep
/// their permissions and modification time; links stay links.
fn copy_tree(from: &Directory, to: &Directory, excludes: &[String]) -> io::Result<()> {
    let mut permissions = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        let a = from.walk(&rel, false)?;
        let b = to.walk(&rel, false)?;
        for entry in fs::read_dir(&a.path)? {
            let entry = entry?;
            let name = entry.file_name();
            if excludes.iter().any(|ex| name.to_str() == Some(ex.as_str())) {
                continue;
            }
            let meta = entry.metadata()?;
            let path = rel.join(&name);
            let (source, target) = (a.path.join(&name), b.path.join(&name));
            if meta.is_dir() {
                fs::create_dir(&target)?;
                permissions.push((path.clone(), meta.permissions()));
                pending.push(path);
            } else if meta.file_type().is_symlink() {
                copy_symlink(&source, &target)?;
            } else if meta.is_file() {
                let mut src = open_regular(&source)?;
                let mut dst = File::options().create_new(true).write(true).open(&target)?;
                // On macOS fs::copy can clone from the pinned file identity.
                // The destination is exclusively created and not yet shared.
                #[cfg(target_os = "macos")]
                {
                    use std::os::unix::fs::MetadataExt;
                    let by_id = |file: &File| -> io::Result<PathBuf> {
                        let meta = file.metadata()?;
                        Ok(format!("/.vol/{}/{}", meta.dev(), meta.ino()).into())
                    };
                    if fs::copy(by_id(&src)?, by_id(&dst)?).is_err() {
                        io::copy(&mut src, &mut dst)?;
                    }
                }
                #[cfg(not(target_os = "macos"))]
                io::copy(&mut src, &mut dst)?;
                dst.set_permissions(src.metadata()?.permissions())?;
                if let Ok(modified) = src.metadata()?.modified() {
                    let _ = dst.set_modified(modified);
                }
            }
        }
    }
    for (rel, perms) in permissions.into_iter().rev() {
        to.walk(&rel, false)?.file().set_permissions(perms)?;
    }
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(from: &Path, to: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(fs::read_link(from)?, to)
}

#[cfg(not(unix))]
fn copy_symlink(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "symbolic links are not copied on this platform"))
}

/// Whether two leaves hold the same thing. Equal size and modification time
/// is taken as unchanged (a hidden change is then simply not offered for
/// applying); anything else is compared byte by byte.
fn same_entry(a: &Path, a_leaf: &Leaf, b: &Path, b_leaf: &Leaf) -> io::Result<bool> {
    if a_leaf.symlink != b_leaf.symlink || a_leaf.mode != b_leaf.mode {
        return Ok(false);
    }
    if a_leaf.symlink {
        return Ok(fs::read_link(a)? == fs::read_link(b)?);
    }
    if a_leaf.len != b_leaf.len {
        return Ok(false);
    }
    if a_leaf.modified.is_some() && a_leaf.modified == b_leaf.modified {
        return Ok(true);
    }
    let (mut fa, mut fb) = (open_regular(a)?, open_regular(b)?);
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = read_full(&mut fa, &mut ba)?;
        let m = read_full(&mut fb, &mut bb)?;
        if n != m || ba[..n] != bb[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

fn read_full(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn link_digest(target: &Path) -> Fingerprint {
    let mut hasher = Sha256::new();
    hasher.update(b"symlink\0");
    hasher.update(target.as_os_str().as_encoded_bytes());
    hasher.finish()
}

/// Disk-copy reviews bind both the file type and its permissions. Overlay
/// reviews carry those separately, and use the plain digest of the bytes.
fn file_digest(file: impl Read, legacy: Option<Option<u32>>) -> io::Result<Fingerprint> {
    hash_file(file, legacy, |_| {})
}

fn hash_file(mut file: impl Read, legacy: Option<Option<u32>>, mut visit: impl FnMut(&[u8])) -> io::Result<Fingerprint> {
    let mut hasher = Sha256::new();
    if let Some(mode) = legacy {
        hasher.update(b"file\0");
        hasher.update(&mode.unwrap_or_default().to_le_bytes());
    }
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { break }
        hasher.update(&buf[..n]);
        visit(&buf[..n]);
    }
    Ok(hasher.finish())
}
