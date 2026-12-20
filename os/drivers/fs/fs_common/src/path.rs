//! Shared path splitting and symlink loop-capped resolution across all `ReadOnlyFs` drivers.
#![forbid(unsafe_code)]

use crate::{
    BlockReader, FileKind, FsError, FsStat, ReadOnlyFs, MAX_NAME_BYTES, MAX_PATH_DEPTH,
    MAX_SYMLINK_DEPTH, MAX_SYMLINK_LEN,
};
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// Resolves `rel_path` (relative to the mounted volume root; leading `'/'` optional) against `fs`.
///
/// - Collapses repeated `'/'` and `'.'`, resolves `'..'` without escaping the volume root.
/// - Expands intermediate symlinks unconditionally and the final component when `follow_final`
///   is `true` (or when `rel_path` ends with `'/'`).
/// - Enforces `MAX_SYMLINK_DEPTH = 16` hops, returning `Err(FsError::SymlinkLoop)` (`ELOOP`)
///   on symlink cycles or excessive chains.
pub fn resolve_path<B: BlockReader, F: ReadOnlyFs<B>>(
    fs: &mut F,
    rel_path: &str,
    follow_final: bool,
) -> Result<FsStat, FsError> {
    let root_ino = fs.root_ino();
    if rel_path.is_empty() || rel_path == "/" {
        return fs.stat(root_ino);
    }

    let mut must_be_dir = rel_path.ends_with('/');
    let mut pending: Vec<String> = Vec::new();
    push_components(&mut pending, rel_path)?;
    if pending.is_empty() {
        return fs.stat(root_ino);
    }

    let mut dir_stack: Vec<u64> = vec![root_ino];
    let mut symlink_hops: usize = 0;
    let mut total_steps: usize = 0;
    let max_steps = MAX_PATH_DEPTH * (MAX_SYMLINK_DEPTH + 2);
    let mut target_buf: Vec<u8> = Vec::new();

    while let Some(comp) = pending.pop() {
        total_steps += 1;
        if total_steps > max_steps {
            return Err(FsError::SymlinkLoop);
        }
        if comp == "." {
            continue;
        }
        if comp == ".." {
            if dir_stack.len() > 1 {
                dir_stack.pop();
            }
            continue;
        }
        if comp.len() > MAX_NAME_BYTES {
            return Err(FsError::NameTooLong);
        }
        if comp.bytes().any(|b| b == 0) {
            return Err(FsError::InvalidArg);
        }

        let cur_dir = *dir_stack.last().unwrap_or(&root_ino);
        let st = fs.lookup(cur_dir, &comp)?;
        let is_last = pending.is_empty();

        match st.kind {
            FileKind::Symlink => {
                if !is_last || follow_final || must_be_dir {
                    symlink_hops += 1;
                    if symlink_hops > MAX_SYMLINK_DEPTH {
                        return Err(FsError::SymlinkLoop);
                    }
                    target_buf.clear();
                    fs.read_link(st.ino, &mut target_buf)?;
                    if target_buf.is_empty() {
                        return Err(FsError::NotFound);
                    }
                    if target_buf.len() > MAX_SYMLINK_LEN {
                        return Err(FsError::NameTooLong);
                    }
                    let target = core::str::from_utf8(&target_buf).map_err(|_| FsError::InvalidArg)?;
                    if target.starts_with('/') {
                        dir_stack.truncate(1);
                    }
                    if is_last && target.ends_with('/') {
                        must_be_dir = true;
                    }
                    push_components(&mut pending, target)?;
                    continue;
                }
                return Ok(st);
            }
            FileKind::Dir => {
                if is_last {
                    return Ok(st);
                }
                if dir_stack.len() >= MAX_PATH_DEPTH {
                    return Err(FsError::NameTooLong);
                }
                dir_stack.push(st.ino);
            }
            FileKind::Regular | FileKind::Other => {
                if !is_last || must_be_dir {
                    return Err(FsError::NotADir);
                }
                return Ok(st);
            }
        }
    }

    let final_dir = *dir_stack.last().unwrap_or(&root_ino);
    fs.stat(final_dir)
}

fn push_components(pending: &mut Vec<String>, path: &str) -> Result<(), FsError> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        if !part.is_empty() {
            parts.push(part);
        }
    }
    if pending.len().saturating_add(parts.len()) > MAX_PATH_DEPTH * 4 {
        return Err(FsError::SymlinkLoop);
    }
    for part in parts.into_iter().rev() {
        pending.push(part.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::{BlockCache, MemBlockReader};
    use crate::FsDirEntry;
    use crate::FsStatVfs;
    use crate::FsKind;
    use alloc::collections::BTreeMap;

    struct MockNode {
        stat: FsStat,
        children: BTreeMap<String, u64>,
        link_target: Option<String>,
    }

    struct MockFs {
        nodes: BTreeMap<u64, MockNode>,
        link_reads: usize,
    }

    impl MockFs {
        fn new() -> Self {
            let mut nodes = BTreeMap::new();
            nodes.insert(
                1,
                MockNode {
                    stat: make_stat(1, FileKind::Dir, 0),
                    children: BTreeMap::new(),
                    link_target: None,
                },
            );
            Self { nodes, link_reads: 0 }
        }

        fn add_dir(&mut self, parent: u64, name: &str, ino: u64) {
            self.nodes.insert(
                ino,
                MockNode {
                    stat: make_stat(ino, FileKind::Dir, 0),
                    children: BTreeMap::new(),
                    link_target: None,
                },
            );
            self.nodes.get_mut(&parent).unwrap().children.insert(name.to_string(), ino);
        }

        fn add_file(&mut self, parent: u64, name: &str, ino: u64, size: u64) {
            self.nodes.insert(
                ino,
                MockNode {
                    stat: make_stat(ino, FileKind::Regular, size),
                    children: BTreeMap::new(),
                    link_target: None,
                },
            );
            self.nodes.get_mut(&parent).unwrap().children.insert(name.to_string(), ino);
        }

        fn add_symlink(&mut self, parent: u64, name: &str, ino: u64, target: &str) {
            self.nodes.insert(
                ino,
                MockNode {
                    stat: make_stat(ino, FileKind::Symlink, target.len() as u64),
                    children: BTreeMap::new(),
                    link_target: Some(target.to_string()),
                },
            );
            self.nodes.get_mut(&parent).unwrap().children.insert(name.to_string(), ino);
        }
    }

    fn make_stat(ino: u64, kind: FileKind, size: u64) -> FsStat {
        let mode = match kind {
            FileKind::Dir => 0o040555,
            FileKind::Regular => 0o100444,
            FileKind::Symlink => 0o120777,
            FileKind::Other => 0,
        };
        FsStat {
            ino,
            kind,
            mode,
            nlink: 1,
            uid: 0,
            gid: 0,
            size,
            blocks_512: size.div_ceil(512),
            atime_sec: 0,
            mtime_sec: 0,
            ctime_sec: 0,
        }
    }

    impl ReadOnlyFs<MemBlockReader> for MockFs {
        fn mount(_dev: BlockCache<MemBlockReader>) -> Result<Self, FsError> {
            Ok(Self::new())
        }
        fn kind(&self) -> FsKind {
            FsKind::Ext4
        }
        fn root_ino(&self) -> u64 {
            1
        }
        fn lookup(&mut self, dir_ino: u64, name: &str) -> Result<FsStat, FsError> {
            let dir = self.nodes.get(&dir_ino).ok_or(FsError::NotFound)?;
            if dir.stat.kind != FileKind::Dir {
                return Err(FsError::NotADir);
            }
            let &child_ino = dir.children.get(name).ok_or(FsError::NotFound)?;
            Ok(self.nodes.get(&child_ino).ok_or(FsError::NotFound)?.stat)
        }
        fn stat(&mut self, ino: u64) -> Result<FsStat, FsError> {
            Ok(self.nodes.get(&ino).ok_or(FsError::NotFound)?.stat)
        }
        fn read_dir(
            &mut self,
            _dir_ino: u64,
            _offset: u64,
            _max_entries: usize,
            _out: &mut Vec<FsDirEntry>,
        ) -> Result<u64, FsError> {
            Ok(u64::MAX)
        }
        fn open_file(&mut self, ino: u64) -> Result<u64, FsError> {
            Ok(ino)
        }
        fn read_file(&mut self, _handle: u64, _offset: u64, _dst: &mut [u8]) -> Result<usize, FsError> {
            Ok(0)
        }
        fn close_file(&mut self, _handle: u64) {}
        fn read_link(&mut self, ino: u64, out: &mut Vec<u8>) -> Result<(), FsError> {
            self.link_reads += 1;
            let node = self.nodes.get(&ino).ok_or(FsError::NotFound)?;
            let target = node.link_target.as_ref().ok_or(FsError::InvalidArg)?;
            out.extend_from_slice(target.as_bytes());
            Ok(())
        }
        fn statfs(&mut self) -> Result<FsStatVfs, FsError> {
            Err(FsError::Unsupported)
        }
    }

    #[test]
    fn resolve_path_symlinks_and_loop_cap() {
        let mut fs = MockFs::new();
        fs.add_dir(1, "dir", 2);
        fs.add_dir(2, "sub", 3);
        fs.add_file(3, "target.txt", 4, 42);
        fs.add_symlink(2, "rel_link", 5, "sub/target.txt");
        fs.add_symlink(3, "parent_link", 6, "../rel_link");
        fs.add_symlink(1, "abs_link", 7, "/dir/sub/../sub/target.txt");
        fs.add_symlink(1, "dir_link", 8, "/dir/sub");
        // 2-node symlink cycle: a -> b -> a
        fs.add_symlink(1, "a", 9, "b");
        fs.add_symlink(1, "b", 10, "a");

        // Relative symlink
        let st = resolve_path(&mut fs, "dir/rel_link", true).unwrap();
        assert_eq!((st.ino, st.kind, st.size), (4, FileKind::Regular, 42));

        // Chained relative symlink with ".."
        let st = resolve_path(&mut fs, "dir/sub/parent_link", true).unwrap();
        assert_eq!(st.ino, 4);

        // Absolute symlink with ".."
        let st = resolve_path(&mut fs, "/abs_link", true).unwrap();
        assert_eq!(st.ino, 4);

        // Intermediate symlink traversed even when follow_final = false
        let st = resolve_path(&mut fs, "dir_link/target.txt", false).unwrap();
        assert_eq!(st.ino, 4);

        // follow_final = false returns the symlink stat itself
        let st = resolve_path(&mut fs, "dir/rel_link", false).unwrap();
        assert_eq!((st.ino, st.kind), (5, FileKind::Symlink));

        // 2-node cycle terminates after exactly MAX_SYMLINK_DEPTH (16) hops with SymlinkLoop
        fs.link_reads = 0;
        assert_eq!(resolve_path(&mut fs, "a", true), Err(FsError::SymlinkLoop));
        assert_eq!(fs.link_reads, MAX_SYMLINK_DEPTH);

        // Non-directory component in middle of path -> NotADir
        assert_eq!(resolve_path(&mut fs, "dir/sub/target.txt/child", true), Err(FsError::NotADir));
    }
}
