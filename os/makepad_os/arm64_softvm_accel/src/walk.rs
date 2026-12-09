//! Iterative, fuel-metered directory walker over [`ReadOnlyVfs`].
//!
//! An explicit frame stack (capped at `MAX_WALK_DEPTH`) replaces recursion, so
//! a hostile, deeply nested tree cannot overflow the host stack. Each frame
//! keeps a name cursor for `readdir_after`, reads `BATCH_SIZE` entries at a time
//! and stops only on an empty batch. Symlinks are reported, never followed.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{charge, join_path, ReadOnlyVfs, VfsDirEntry, VfsKind, EIO, FUEL_VFS_OP, MAX_WALK_DEPTH};

pub(crate) const BATCH_SIZE: usize = 64;

/// A `readdir_after` reply is usable: at most `BATCH_SIZE` entries whose names
/// are valid, unique and strictly ascending past the cursor.
pub(crate) fn valid_batch(entries: &[VfsDirEntry], after: Option<&str>) -> bool {
    if entries.len() > BATCH_SIZE {
        return false;
    }
    let mut last = after;
    for e in entries.iter() {
        let bad_name = e.name.is_empty() || e.name == "." || e.name == ".." || e.name.contains('/') || e.name.contains('\0');
        if bad_name || last.is_some_and(|l| e.name.as_str() <= l) {
            return false;
        }
        last = Some(e.name.as_str());
    }
    true
}

pub(crate) struct WalkEntry {
    pub ino: u64,
    pub kind: VfsKind,
    pub name: String,
    /// `1` for the root's children.
    pub depth: usize,
}

pub(crate) enum WalkStep {
    /// A child of the current directory. The caller may `enter` it if it is a directory.
    Entry(WalkEntry),
    /// A directory frame finished.
    Left,
    /// A VFS read was spent without yielding an entry.
    Progress,
    /// The walk is over.
    Done,
}

pub(crate) enum WalkError {
    Vfs(i32),
    TooDeep,
}

struct Frame {
    ino: u64,
    depth: usize,
    after: Option<String>,
    /// The current batch, reversed so `pop` yields ascending names.
    batch: Vec<VfsDirEntry>,
    exhausted: bool,
    display_len: usize,
    rel_len: usize,
}

/// Walks one root. `display` is the printed path of the current directory and
/// `rel` its path for ignore matching; both grow and shrink with the frames.
pub(crate) struct Walker {
    frames: Vec<Frame>,
    pub display: String,
    pub rel: String,
}

impl Walker {
    pub fn new() -> Self {
        Walker { frames: Vec::new(), display: String::new(), rel: String::new() }
    }

    /// Starts at a root directory (`depth` 0).
    pub fn start(&mut self, ino: u64, display: &str, rel: &str) {
        self.frames.clear();
        self.display = String::from(display);
        self.rel = String::from(rel);
        self.frames.push(Frame { ino, depth: 0, after: None, batch: Vec::new(), exhausted: false, display_len: display.len(), rel_len: rel.len() });
    }

    pub fn child_display(&self, name: &str) -> String {
        join_path(&self.display, name)
    }

    pub fn child_rel(&self, name: &str) -> String {
        join_path(&self.rel, name)
    }

    /// Descends into a directory entry just returned by `next`.
    pub fn enter(&mut self, entry: &WalkEntry) -> Result<(), WalkError> {
        if entry.depth >= MAX_WALK_DEPTH {
            return Err(WalkError::TooDeep);
        }
        let display_len = self.display.len();
        let rel_len = self.rel.len();
        self.display = join_path(&self.display, &entry.name);
        self.rel = join_path(&self.rel, &entry.name);
        self.frames.push(Frame { ino: entry.ino, depth: entry.depth, after: None, batch: Vec::new(), exhausted: false, display_len, rel_len });
        Ok(())
    }

    /// One unit of work: yields an entry, closes a frame, or reads a batch.
    pub fn next(&mut self, vfs: &mut dyn ReadOnlyVfs, fuel: &mut u64) -> Result<WalkStep, WalkError> {
        let Some(frame) = self.frames.last_mut() else { return Ok(WalkStep::Done) };
        if let Some(entry) = frame.batch.pop() {
            charge(fuel, 1);
            return Ok(WalkStep::Entry(WalkEntry { ino: entry.ino, kind: entry.kind, name: entry.name, depth: frame.depth + 1 }));
        }
        if frame.exhausted {
            let (display_len, rel_len) = (frame.display_len, frame.rel_len);
            self.frames.pop();
            // The root frame's paths are the caller's; inner frames restore their parent's.
            if !self.frames.is_empty() {
                self.display.truncate(display_len);
                self.rel.truncate(rel_len);
            }
            return Ok(WalkStep::Left);
        }
        charge(fuel, FUEL_VFS_OP);
        let entries = vfs.readdir_after(frame.ino, frame.after.as_deref(), BATCH_SIZE).map_err(WalkError::Vfs)?;
        if entries.is_empty() {
            frame.exhausted = true;
            return Ok(WalkStep::Progress);
        }
        if !valid_batch(&entries, frame.after.as_deref()) {
            return Err(WalkError::Vfs(EIO));
        }
        frame.after = entries.last().map(|e| e.name.clone());
        let mut entries = entries;
        entries.reverse();
        frame.batch = entries;
        Ok(WalkStep::Progress)
    }
}
