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

use std::collections::BTreeMap;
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

/// The SHA-256 of a file's bytes, or of a symbolic link's target.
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
    /// Entries that were not applied, each with the reason.
    pub skipped: Vec<(PathBuf, String)>,
}

/// A prepared workspace.
#[derive(Debug)]
pub struct Workspace {
    original: PathBuf,
    /// The sandbox directory (marker and tree) in copy-on-write mode.
    sandbox: Option<PathBuf>,
    mode: WorkspaceMode,
    excludes: Vec<String>,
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
            return Ok(Workspace { original, sandbox: None, mode, excludes });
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
        let workspace = Workspace { original, sandbox: Some(sandbox), mode, excludes };
        copy_tree(&workspace.original, &tree, &workspace.excludes)?;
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
        let Some(sandbox) = &self.sandbox else {
            return Ok(DiffSummary::default());
        };
        let tree = sandbox.join(TREE);
        let before = list_tree(&self.original, &self.excludes)?;
        let after = list_tree(&tree, &self.excludes)?;
        let mut entries = Vec::new();
        for (path, old) in &before {
            match after.get(path) {
                None => entries.push(DiffEntry {
                    path: path.clone(),
                    kind: DiffKind::Deleted,
                    sandbox: None,
                    original: Some(fingerprint(&self.original.join(path))?),
                    preview: preview(Some(&self.original.join(path)), None, path),
                }),
                Some(new) => {
                    let (a, b) = (self.original.join(path), tree.join(path));
                    if !same_entry(&a, old, &b, new)? {
                        entries.push(DiffEntry {
                            path: path.clone(),
                            kind: DiffKind::Modified,
                            sandbox: Some(fingerprint(&b)?),
                            original: Some(fingerprint(&a)?),
                            preview: preview(Some(&a), Some(&b), path),
                        });
                    }
                }
            }
        }
        for path in after.keys().filter(|path| !before.contains_key(*path)) {
            entries.push(DiffEntry {
                path: path.clone(),
                kind: DiffKind::Added,
                sandbox: Some(fingerprint(&tree.join(path))?),
                original: None,
                preview: preview(None, Some(&tree.join(path)), path),
            });
        }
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
        let Some(sandbox) = &self.sandbox else {
            return refused("this workspace has no sandbox to apply from");
        };
        let tree = sandbox.join(TREE);
        let mut report = ApplyReport::default();
        for entry in approved {
            match self.apply_entry(&tree, entry) {
                Ok(()) => report.applied.push(entry.path.clone()),
                Err(why) => report.skipped.push((entry.path.clone(), why)),
            }
        }
        Ok(report)
    }

    fn apply_entry(&self, tree: &Path, entry: &DiffEntry) -> Result<(), String> {
        let text = |err: io::Error| err.to_string();
        check_relative(&entry.path, &self.excludes)?;
        check_parents(&self.original, &entry.path)?;
        check_parents(tree, &entry.path)?;
        let target = self.original.join(&entry.path);
        let source = tree.join(&entry.path);

        if fingerprint_opt(&target).map_err(text)? != entry.original {
            return Err("the host file changed since the review".to_string());
        }
        match entry.kind {
            DiffKind::Deleted => {
                if fs::symlink_metadata(&source).is_ok() {
                    return Err("the sandbox has the file again since the review".to_string());
                }
                fs::remove_file(&target).map_err(text)?;
                // Directories the deletion emptied go too, when the sandbox
                // no longer has them.
                let mut dir = entry.path.parent();
                while let Some(rel) = dir.filter(|rel| !rel.as_os_str().is_empty()) {
                    if fs::symlink_metadata(tree.join(rel)).is_ok() || fs::remove_dir(self.original.join(rel)).is_err() {
                        break;
                    }
                    dir = rel.parent();
                }
                Ok(())
            }
            DiffKind::Added | DiffKind::Modified => {
                let reviewed = entry.sandbox.ok_or("the entry carries no reviewed content")?;
                let parent = target.parent().ok_or("no parent directory")?;
                fs::create_dir_all(parent).map_err(text)?;
                let meta = fs::symlink_metadata(&source).map_err(text)?;
                let staged = parent.join(format!(
                    ".agent-vm-apply-{}-{}.tmp",
                    std::process::id(),
                    SANDBOX_SERIAL.fetch_add(1, Ordering::SeqCst)
                ));
                let staged_ok = if meta.file_type().is_symlink() {
                    copy_symlink(&source, &staged).map_err(text)?;
                    true
                } else if meta.is_file() {
                    fs::copy(&source, &staged).map_err(text)?;
                    true
                } else {
                    false
                };
                // What was staged is what gets installed, so that is what
                // must match the review: a file swapped in the sandbox after
                // the review, or between two reads here, fails this check.
                if !staged_ok || fingerprint(&staged).map_err(text)? != reviewed {
                    let _ = fs::remove_file(&staged);
                    return Err("the sandbox file changed since the review".to_string());
                }
                fs::rename(&staged, &target).map_err(|err| {
                    let _ = fs::remove_file(&staged);
                    err.to_string()
                })
            }
        }
    }

    /// Deletes the sandbox and everything in it. The host workspace is not
    /// touched. A no-op outside copy-on-write mode.
    pub fn discard_sandbox(self) -> Result<(), WorkspaceError> {
        let Some(sandbox) = &self.sandbox else {
            return Ok(());
        };
        // Only a directory this module marked as its own is ever removed.
        if !fs::symlink_metadata(sandbox.join(MARKER)).is_ok_and(|meta| meta.is_file()) {
            return refused(format!("{} is not a sandbox this workspace made", sandbox.display()));
        }
        fs::remove_dir_all(sandbox)?;
        Ok(())
    }
}

// ---- tree walking ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Leaf {
    symlink: bool,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

/// Every file and symbolic link under `root`, by relative path. Directories
/// are walked, never followed through a link; sockets, pipes and devices are
/// left out.
fn list_tree(root: &Path, excludes: &[String]) -> io::Result<BTreeMap<PathBuf, Leaf>> {
    let mut out = BTreeMap::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        for entry in fs::read_dir(root.join(&rel))? {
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
                };
                out.insert(path, leaf);
            }
        }
    }
    Ok(out)
}

/// Copies the tree at `from` into the existing directory `to`. Files keep
/// their permissions and modification time; links stay links.
fn copy_tree(from: &Path, to: &Path, excludes: &[String]) -> io::Result<()> {
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        for entry in fs::read_dir(from.join(&rel))? {
            let entry = entry?;
            let name = entry.file_name();
            if excludes.iter().any(|ex| name.to_str() == Some(ex.as_str())) {
                continue;
            }
            let meta = entry.metadata()?;
            let path = rel.join(&name);
            let (source, target) = (from.join(&path), to.join(&path));
            if meta.is_dir() {
                fs::create_dir(&target)?;
                fs::set_permissions(&target, meta.permissions())?;
                pending.push(path);
            } else if meta.file_type().is_symlink() {
                copy_symlink(&source, &target)?;
            } else if meta.is_file() {
                // `fs::copy` clones the file where the file system can
                // (APFS, reflink), so an untouched copy takes no space.
                fs::copy(&source, &target)?;
                if let Ok(modified) = meta.modified() {
                    // The diff's fast path compares modification times.
                    let _ = File::options().write(true).open(&target).and_then(|f| f.set_modified(modified));
                }
            }
        }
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
    if a_leaf.symlink != b_leaf.symlink {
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
    let (mut fa, mut fb) = (File::open(a)?, File::open(b)?);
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

/// The fingerprint of the file or link at `path` (the link itself, never
/// what it points at).
fn fingerprint(path: &Path) -> io::Result<Fingerprint> {
    let meta = fs::symlink_metadata(path)?;
    let mut hasher = Sha256::new();
    if meta.file_type().is_symlink() {
        hasher.update(b"symlink\0");
        hasher.update(fs::read_link(path)?.to_string_lossy().as_bytes());
    } else if meta.is_file() {
        hasher.update(b"file\0");
        let mut file = File::open(path)?;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = read_full(&mut file, &mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    } else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "neither a file nor a link"));
    }
    Ok(hasher.finish())
}

/// As [`fingerprint`], `None` when nothing is at `path`.
fn fingerprint_opt(path: &Path) -> io::Result<Option<Fingerprint>> {
    match fs::symlink_metadata(path) {
        Ok(_) => fingerprint(path).map(Some),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// A diff entry's path must stay inside the workspace: relative, made of
/// plain names only, and not through an excluded directory.
fn check_relative(path: &Path, excludes: &[String]) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("empty path".to_string());
    }
    for component in path.components() {
        match component {
            Component::Normal(name) => {
                if excludes.iter().any(|ex| name.to_str() == Some(ex.as_str())) {
                    return Err("the path is in an excluded directory".to_string());
                }
            }
            _ => return Err("the path leaves the workspace".to_string()),
        }
    }
    Ok(())
}

/// Every directory between `root` and the entry must be a real directory
/// where it exists: a symbolic link there would redirect the read or the
/// write somewhere else.
fn check_parents(root: &Path, rel: &Path) -> Result<(), String> {
    let mut dir = root.to_path_buf();
    let Some(parent) = rel.parent() else {
        return Ok(());
    };
    for component in parent.components() {
        dir.push(component);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("{} is not a real directory", dir.display())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.to_string()),
        }
    }
    Ok(())
}

// ---- previews ----

/// Files above this size get a note instead of a text diff.
const PREVIEW_MAX_BYTES: u64 = 512 * 1024;
/// Lines of one preview; the rest is summed up in a last line.
const PREVIEW_MAX_LINES: usize = 400;

/// The text of the leaf at `path` for a preview, or the note that stands in
/// for it.
fn preview_text(path: &Path) -> Result<String, String> {
    let meta = fs::symlink_metadata(path).map_err(|err| err.to_string())?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path).map_err(|err| err.to_string())?;
        return Ok(format!("symbolic link -> {}\n", target.display()));
    }
    if meta.len() > PREVIEW_MAX_BYTES {
        return Err(format!("large file ({} bytes): no text preview", meta.len()));
    }
    let bytes = fs::read(path).map_err(|err| err.to_string())?;
    if bytes.contains(&0) {
        return Err(format!("binary file ({} bytes)", bytes.len()));
    }
    String::from_utf8(bytes).map_err(|err| format!("binary file ({} bytes)", err.as_bytes().len()))
}

fn preview(old: Option<&Path>, new: Option<&Path>, rel: &Path) -> String {
    let side = |path: Option<&Path>| match path {
        Some(path) => preview_text(path),
        None => Ok(String::new()),
    };
    let name = rel.display();
    let (old_name, new_name) = (
        if old.is_some() { format!("a/{name}") } else { "/dev/null".to_string() },
        if new.is_some() { format!("b/{name}") } else { "/dev/null".to_string() },
    );
    match (side(old), side(new)) {
        (Ok(a), Ok(b)) => {
            let full = format!("--- {old_name}\n+++ {new_name}\n{}", unified_diff(&a, &b, 3));
            let total = full.lines().count();
            if total <= PREVIEW_MAX_LINES {
                return full;
            }
            let mut cut: String = full.lines().take(PREVIEW_MAX_LINES).flat_map(|l| [l, "\n"]).collect();
            cut.push_str(&format!("... ({} more lines)\n", total - PREVIEW_MAX_LINES));
            cut
        }
        (Err(note), _) | (_, Err(note)) => format!("--- {old_name}\n+++ {new_name}\n{note}\n"),
    }
}

/// Edits the line diff searches for before it falls back to "replace the
/// changed region whole": the search costs memory in the square of this.
const MAX_EDITS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Keep,
    Delete,
    Insert,
}

/// The shortest edit script from `a` to `b` (Myers), or delete-all then
/// insert-all when the two differ by more than [`MAX_EDITS`] lines.
fn edit_script(a: &[&str], b: &[&str]) -> Vec<Op> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let cap = ((n + m) as usize).min(MAX_EDITS) as isize;
    let offset = cap + 1;
    let mut v = vec![0isize; 2 * cap as usize + 3];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    'search: for d in 0..=cap {
        trace.push(v.clone());
        let mut k = -d;
        while k <= d {
            let idx = (offset + k) as usize;
            let mut x = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) { v[idx + 1] } else { v[idx - 1] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[idx] = x;
            if x >= n && y >= m {
                found = Some(d);
                break 'search;
            }
            k += 2;
        }
    }
    let Some(edits) = found else {
        let mut ops = vec![Op::Delete; a.len()];
        ops.extend(std::iter::repeat(Op::Insert).take(b.len()));
        return ops;
    };
    let mut ops = Vec::new();
    let (mut x, mut y) = (n, m);
    for d in (0..=edits).rev() {
        let v = &trace[d as usize];
        let k = x - y;
        let idx = (offset + k) as usize;
        let prev_k = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) { k + 1 } else { k - 1 };
        let prev_x = v[(offset + prev_k) as usize];
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            ops.push(Op::Keep);
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == prev_x {
                ops.push(Op::Insert);
                y -= 1;
            } else {
                ops.push(Op::Delete);
                x -= 1;
            }
        }
    }
    ops.reverse();
    ops
}

/// A unified diff of two texts (hunks only, no file header), with `context`
/// unchanged lines around each change. Empty when the texts are equal.
pub fn unified_diff(old: &str, new: &str, context: usize) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    // The common head and tail need no search.
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..].iter().rev().zip(b[head..].iter().rev()).take_while(|(x, y)| x == y).count();
    let mut ops = vec![Op::Keep; head];
    ops.extend(edit_script(&a[head..a.len() - tail], &b[head..b.len() - tail]));
    ops.extend(std::iter::repeat(Op::Keep).take(tail));

    // Each op with the line numbers (0-based) it stands at on both sides.
    let mut rows = Vec::with_capacity(ops.len());
    let (mut i, mut j) = (0, 0);
    for op in ops {
        rows.push((op, i, j));
        match op {
            Op::Keep => (i, j) = (i + 1, j + 1),
            Op::Delete => i += 1,
            Op::Insert => j += 1,
        }
    }
    let changes: Vec<usize> = (0..rows.len()).filter(|r| rows[*r].0 != Op::Keep).collect();
    let mut out = String::new();
    let mut c = 0;
    while c < changes.len() {
        // A hunk takes every change whose context touches the one before.
        let start = changes[c].saturating_sub(context);
        let mut last = changes[c];
        while c + 1 < changes.len() && changes[c + 1] <= last + 2 * context + 1 {
            c += 1;
            last = changes[c];
        }
        c += 1;
        let end = (last + context + 1).min(rows.len());
        let hunk = &rows[start..end];
        let old_count = hunk.iter().filter(|r| r.0 != Op::Insert).count();
        let new_count = hunk.iter().filter(|r| r.0 != Op::Delete).count();
        let (_, old_start, new_start) = hunk[0];
        // A side with no lines names the line before the hunk.
        let old_from = if old_count == 0 { old_start } else { old_start + 1 };
        let new_from = if new_count == 0 { new_start } else { new_start + 1 };
        out.push_str(&format!("@@ -{old_from},{old_count} +{new_from},{new_count} @@\n"));
        for (op, i, j) in hunk {
            let (mark, line) = match op {
                Op::Keep => (' ', a[*i]),
                Op::Delete => ('-', a[*i]),
                Op::Insert => ('+', b[*j]),
            };
            out.push(mark);
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

// ---- SHA-256 ----

/// SHA-256 (FIPS 180-4): the review gate's fingerprint has to resist a
/// sandbox that crafts files, so a checksum will not do.
struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    filled: usize,
    length: u64,
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            block: [0; 64],
            filled: 0,
            length: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - self.filled).min(data.len());
            self.block[self.filled..self.filled + take].copy_from_slice(&data[..take]);
            self.filled += take;
            data = &data[take..];
            if self.filled == 64 {
                self.compress();
                self.filled = 0;
            }
        }
    }

    fn compress(&mut self) {
        let mut w = [0u32; 64];
        for (i, word) in self.block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (state, add) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *state = state.wrapping_add(add);
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bits = self.length.wrapping_mul(8);
        self.update(&[0x80]);
        while self.filled != 56 {
            self.update(&[0]);
        }
        self.block[56..].copy_from_slice(&bits.to_be_bytes());
        self.compress();
        let mut out = [0u8; 32];
        for (chunk, word) in out.chunks_exact_mut(4).zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory of its own for one test, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "agent-vm-ws-{tag}-{}-{}",
                std::process::id(),
                SANDBOX_SERIAL.fetch_add(1, Ordering::SeqCst)
            ));
            fs::create_dir_all(&dir).unwrap();
            Scratch(fs::canonicalize(dir).unwrap())
        }
        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }
        fn write(&self, rel: &str, content: &str) {
            let path = self.path(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        fn read(&self, rel: &str) -> String {
            fs::read_to_string(self.path(rel)).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if self.0.file_name().is_some_and(|n| n.to_string_lossy().starts_with("agent-vm-ws-")) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn sha(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hex(&hasher.finish())
    }

    #[test]
    fn sha256_matches_the_standard_vectors() {
        assert_eq!(sha(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            sha(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Fed in uneven pieces across block boundaries.
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let mut hasher = Sha256::new();
        for piece in data.chunks(37) {
            hasher.update(piece);
        }
        assert_eq!(hex(&hasher.finish()), sha(&data));
        assert_eq!(sha(&[b'a'; 1_000_000]), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn unified_diff_hunks() {
        assert_eq!(unified_diff("a\nb\n", "a\nb\n", 3), "");
        assert_eq!(unified_diff("", "x\ny\n", 3), "@@ -0,0 +1,2 @@\n+x\n+y\n");
        assert_eq!(unified_diff("x\ny\n", "", 3), "@@ -1,2 +0,0 @@\n-x\n-y\n");

        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n";
        let new = "1\n2\nthree\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\ninserted\n20\n";
        assert_eq!(
            unified_diff(old, new, 3),
            "@@ -1,6 +1,6 @@\n 1\n 2\n-3\n+three\n 4\n 5\n 6\n@@ -17,4 +17,5 @@\n 17\n 18\n 19\n+inserted\n 20\n"
        );
        // Changes whose context touches share one hunk; one line further
        // apart they are two.
        assert_eq!(
            unified_diff("a\nb\nc\ne\n", "A\nb\nc\nE\n", 1),
            "@@ -1,4 +1,4 @@\n-a\n+A\n b\n c\n-e\n+E\n"
        );
        assert_eq!(
            unified_diff("a\nb\nc\nd\ne\n", "A\nb\nc\nd\nE\n", 1),
            "@@ -1,2 +1,2 @@\n-a\n+A\n b\n@@ -4,2 +4,2 @@\n d\n-e\n+E\n"
        );
        // More edits than the search bound: still a valid, complete diff.
        let big_old: String = (0..1500).map(|i| format!("old{i}\n")).collect();
        let big_new: String = (0..1500).map(|i| format!("new{i}\n")).collect();
        let diff = unified_diff(&big_old, &big_new, 3);
        assert!(diff.starts_with("@@ -1,1500 +1,1500 @@\n-old0\n"));
        assert_eq!(diff.lines().filter(|l| l.starts_with('+')).count(), 1500);
    }

    #[test]
    fn workspace_roots_that_are_never_shared() {
        let scratch = Scratch::new("roots");
        scratch.write("home/someone/project/file.txt", "x");
        let home = scratch.path("home/someone");
        let ok = validate_workspace_root(&scratch.path("home/someone/project"), Some(&home)).unwrap();
        assert_eq!(ok, scratch.path("home/someone/project"));

        let refused = |path: &Path| match validate_workspace_root(path, Some(&home)) {
            Err(WorkspaceError::Refused(why)) => why,
            other => panic!("{} must be refused, got {other:?}", path.display()),
        };
        assert!(refused(Path::new("/")).contains("root"));
        assert!(refused(&home).contains("home directory"));
        assert!(refused(&scratch.path("home")).contains("contains the home directory"));
        assert!(refused(&scratch.path("home/someone/project/..")).contains("home directory"), "dots resolve first");
        assert!(refused(&scratch.path("home/someone/project/file.txt")).contains("not a directory"));
        // The first directory under the root on the way to the scratch space.
        let top_level = scratch.0.ancestors().find(|p| p.parent() == Some(Path::new("/"))).unwrap();
        assert!(refused(top_level).contains("top-level"), "{}", top_level.display());
        assert!(matches!(
            validate_workspace_root(&scratch.path("missing"), Some(&home)),
            Err(WorkspaceError::Io(_))
        ));

        // A sandbox may not live in the workspace, nor the workspace in it.
        let inside = Workspace::prepare(&scratch.path("home/someone/project"), &scratch.path("home/someone/project/sb"), WorkspaceMode::CopyOnWrite, &[]);
        assert!(matches!(inside, Err(WorkspaceError::Refused(_))), "{inside:?}");
        let around = Workspace::prepare(&scratch.path("home/someone/project"), &scratch.path("home"), WorkspaceMode::CopyOnWrite, &[]);
        assert!(matches!(around, Err(WorkspaceError::Refused(_))), "{around:?}");
    }

    #[test]
    fn cow_sandbox_diff_apply_and_discard() {
        let scratch = Scratch::new("cow");
        scratch.write("proj/src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
        scratch.write("proj/README.md", "readme\n");
        scratch.write("proj/docs/old.txt", "to delete\n");
        scratch.write("proj/keep.bin", "same\0bytes");
        scratch.write("proj/target/debug/big.o", "build output");
        #[cfg(unix)]
        std::os::unix::fs::symlink("README.md", scratch.path("proj/link")).unwrap();

        let ws = Workspace::prepare(&scratch.path("proj"), &scratch.path("sandboxes"), WorkspaceMode::CopyOnWrite, &["target"]).unwrap();
        let share = ws.share_path();
        assert!(share.starts_with(scratch.path("sandboxes")) && !ws.read_only());
        assert_eq!(fs::read_to_string(share.join("src/main.rs")).unwrap(), scratch.read("proj/src/main.rs"));
        assert!(!share.join("target").exists(), "excluded directories are not copied");
        #[cfg(unix)]
        assert_eq!(fs::read_link(share.join("link")).unwrap(), Path::new("README.md"), "links stay links");
        assert!(ws.diff().unwrap().is_empty(), "a fresh sandbox has no changes");

        // The agent works in the sandbox only.
        fs::write(share.join("src/main.rs"), "fn main() {\n    println!(\"hello\");\n}\n").unwrap();
        fs::create_dir_all(share.join("src/new")).unwrap();
        fs::write(share.join("src/new/mod.rs"), "pub fn f() {}\n").unwrap();
        fs::write(share.join("blob.bin"), [0u8, 1, 2, 3]).unwrap();
        fs::remove_file(share.join("docs/old.txt")).unwrap();
        fs::remove_dir(share.join("docs")).unwrap();
        fs::create_dir_all(share.join("target")).unwrap();
        fs::write(share.join("target/out.o"), "guest build output").unwrap();
        assert_eq!(scratch.read("proj/src/main.rs"), "fn main() {\n    println!(\"hi\");\n}\n", "the host is untouched");

        let diff = ws.diff().unwrap();
        let listed: Vec<(String, DiffKind)> =
            diff.entries.iter().map(|e| (e.path.to_string_lossy().into_owned(), e.kind)).collect();
        assert_eq!(
            listed,
            [
                ("blob.bin".to_string(), DiffKind::Added),
                ("docs/old.txt".to_string(), DiffKind::Deleted),
                ("src/main.rs".to_string(), DiffKind::Modified),
                ("src/new/mod.rs".to_string(), DiffKind::Added),
            ]
        );
        assert_eq!(
            (diff.count(DiffKind::Added), diff.count(DiffKind::Modified), diff.count(DiffKind::Deleted)),
            (2, 1, 1)
        );
        assert_eq!(
            diff.entries[2].preview,
            "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,3 +1,3 @@\n fn main() {\n-    println!(\"hi\");\n+    println!(\"hello\");\n }\n"
        );
        assert_eq!(diff.entries[3].preview, "--- /dev/null\n+++ b/src/new/mod.rs\n@@ -0,0 +1,1 @@\n+pub fn f() {}\n");
        assert_eq!(diff.entries[1].preview, "--- a/docs/old.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-to delete\n");
        assert!(diff.entries[0].preview.contains("binary file (4 bytes)"), "{}", diff.entries[0].preview);

        // Approve everything but the binary: only that reaches the host.
        let approved: Vec<DiffEntry> = diff.entries.iter().filter(|e| e.path != Path::new("blob.bin")).cloned().collect();
        let report = ws.apply_approved_diff(&approved).unwrap();
        assert_eq!(report.skipped, []);
        assert_eq!(report.applied.len(), 3);
        assert_eq!(scratch.read("proj/src/main.rs"), "fn main() {\n    println!(\"hello\");\n}\n");
        assert_eq!(scratch.read("proj/src/new/mod.rs"), "pub fn f() {}\n");
        assert!(!scratch.path("proj/docs").exists(), "the emptied directory went with its file");
        assert!(!scratch.path("proj/blob.bin").exists(), "an unapproved entry stays in the sandbox");
        assert_eq!(scratch.read("proj/target/debug/big.o"), "build output", "excluded output is untouched");
        let left: Vec<_> = ws.diff().unwrap().entries.iter().map(|e| e.path.clone()).collect();
        assert_eq!(left, [PathBuf::from("blob.bin")]);
        let stray: Vec<_> = fs::read_dir(scratch.path("proj")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(stray.iter().all(|n| !n.to_string_lossy().contains(".tmp")), "no staging file is left: {stray:?}");

        // Discard removes the sandbox and nothing else.
        let sandbox_dir = share.parent().unwrap().to_path_buf();
        ws.discard_sandbox().unwrap();
        assert!(!sandbox_dir.exists());
        assert!(scratch.path("sandboxes").exists());
        assert_eq!(scratch.read("proj/README.md"), "readme\n");
    }

    #[test]
    fn apply_refuses_what_the_review_did_not_see() {
        let scratch = Scratch::new("gate");
        scratch.write("proj/a.txt", "one\n");
        scratch.write("proj/b.txt", "one\n");
        scratch.write("proj/dir/c.txt", "one\n");
        scratch.write("proj/gone.txt", "bye\n");
        scratch.write("outside/secret.txt", "host secret\n");
        let ws = Workspace::prepare(&scratch.path("proj"), &scratch.path("sb"), WorkspaceMode::CopyOnWrite, &[]).unwrap();
        let share = ws.share_path();
        for name in ["a.txt", "b.txt", "dir/c.txt"] {
            fs::write(share.join(name), "two (reviewed)\n").unwrap();
        }
        fs::remove_file(share.join("gone.txt")).unwrap();
        let reviewed = ws.diff().unwrap();
        assert_eq!(reviewed.entries.len(), 4);

        // After the review: the agent swaps a.txt, the user edits b.txt on
        // the host, the agent turns `dir` into a link out of the sandbox and
        // puts gone.txt back.
        fs::write(share.join("a.txt"), "two (swapped!)\n").unwrap();
        scratch.write("proj/b.txt", "edited on the host\n");
        fs::remove_dir_all(share.join("dir")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(scratch.path("outside"), share.join("dir")).unwrap();
        fs::write(share.join("gone.txt"), "back\n").unwrap();

        let report = ws.apply_approved_diff(&reviewed.entries).unwrap();
        assert_eq!(report.applied, Vec::<PathBuf>::new());
        let why = |name: &str| {
            report.skipped.iter().find(|(p, _)| p == Path::new(name)).map(|(_, w)| w.as_str()).unwrap_or("not skipped")
        };
        assert!(why("a.txt").contains("sandbox file changed"), "{}", why("a.txt"));
        assert!(why("b.txt").contains("host file changed"), "{}", why("b.txt"));
        assert!(why("gone.txt").contains("again"), "{}", why("gone.txt"));
        #[cfg(unix)]
        assert!(why("dir/c.txt").contains("not a real directory"), "{}", why("dir/c.txt"));
        assert_eq!(scratch.read("proj/a.txt"), "one\n");
        assert_eq!(scratch.read("proj/b.txt"), "edited on the host\n");
        assert_eq!(scratch.read("proj/dir/c.txt"), "one\n");
        assert_eq!(scratch.read("proj/gone.txt"), "bye\n");

        // Entries that were never in a diff: paths that leave the workspace.
        let forged = |path: &str| DiffEntry {
            path: PathBuf::from(path),
            kind: DiffKind::Added,
            sandbox: Some([0; 32]),
            original: None,
            preview: String::new(),
        };
        let escape = scratch.path("outside/planted.txt");
        let report = ws
            .apply_approved_diff(&[forged("../outside/planted.txt"), forged(escape.to_str().unwrap()), forged("")])
            .unwrap();
        assert_eq!(report.applied, Vec::<PathBuf>::new());
        assert_eq!(report.skipped.len(), 3);
        assert!(report.skipped.iter().all(|(_, why)| why.contains("leaves the workspace") || why.contains("empty")));
        assert!(!escape.exists());
        assert_eq!(scratch.read("outside/secret.txt"), "host secret\n");

        // A host directory that is a link is never written through.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(scratch.path("outside"), scratch.path("proj/out")).unwrap();
            let mut entry = forged("out/planted.txt");
            fs::write(share.join("planted.txt"), "x").unwrap();
            entry.sandbox = Some(fingerprint(&share.join("planted.txt")).unwrap());
            let report = ws.apply_approved_diff(&[entry]).unwrap();
            assert!(report.skipped[0].1.contains("not a real directory"), "{:?}", report.skipped);
            assert!(!escape.exists());
        }
        ws.discard_sandbox().unwrap();
    }

    #[test]
    fn direct_modes_share_the_directory_itself() {
        let scratch = Scratch::new("direct");
        scratch.write("proj/a.txt", "one\n");
        let rw = Workspace::prepare(&scratch.path("proj"), &scratch.path("sb"), WorkspaceMode::DirectReadWrite, &[]).unwrap();
        assert_eq!(rw.share_path(), scratch.path("proj"));
        assert!(!rw.read_only());
        assert!(rw.diff().unwrap().is_empty());
        assert!(matches!(rw.apply_approved_diff(&[]), Err(WorkspaceError::Refused(_))));
        assert!(!scratch.path("sb").exists(), "no sandbox is made");
        rw.discard_sandbox().unwrap();
        assert_eq!(scratch.read("proj/a.txt"), "one\n", "discard never touches a direct workspace");

        let ro = Workspace::prepare(&scratch.path("proj"), &scratch.path("sb"), WorkspaceMode::DirectReadOnly, &[]).unwrap();
        assert!(ro.read_only());
    }
}
