//! Collect names without following links. Only the guest interprets their
//! targets. Inode and directory order depend solely on guest path bytes.
use crate::{invalid, MOUNTS};
use fs_common::binary::is_valid_entry_name;
use std::{collections::BTreeMap, fs, io, path::{Path, PathBuf}};

pub struct Entry {
    pub ino: u32,
    pub ty: u8,
    pub name: String,
}

pub enum Data {
    Dir(Vec<Entry>),
    File(PathBuf, u64),
    Link(String),
}

pub struct Node {
    pub mode: u16,
    pub links: u16,
    pub data: Data,
}

impl Node {
    fn dir(mode: u16) -> Self {
        Self { mode: 0o040000 | mode, links: 2, data: Data::Dir(Vec::new()) }
    }

    fn link(target: String) -> Self {
        Self { mode: 0o120777, links: 1, data: Data::Link(target) }
    }

    fn file(mode: u16, path: PathBuf, len: u64) -> Self {
        Self { mode: 0o100000 | mode, links: 1, data: Data::File(path, len) }
    }

    fn ty(&self) -> u8 {
        match self.data { Data::File(..) => 1, Data::Dir(_) => 2, Data::Link(_) => 7 }
    }
}

#[cfg(unix)]
fn mode(meta: &fs::Metadata) -> u16 {
    use std::os::unix::fs::PermissionsExt;
    // The guest owns the tree. Never turn a host set-id file into a root one.
    (meta.permissions().mode() & 0o1777) as u16
}

#[cfg(not(unix))]
fn mode(meta: &fs::Metadata) -> u16 {
    if meta.is_dir() { 0o755 } else { 0o644 }
}

type Tree = BTreeMap<String, Node>;

fn collect(tree: &mut Tree, dir: &Path, prefix: &str) -> io::Result<()> {
    if !dir.symlink_metadata()?.is_dir() { return Err(invalid(format!("expected a directory at {}", dir.display()))); }
    let mut pending = vec![(dir.to_path_buf(), prefix.to_owned())];
    while let Some((dir, base)) = pending.pop() {
        for item in fs::read_dir(dir)? {
            let item = item?;
            let name = item.file_name().into_string().map_err(|_| invalid("non-UTF-8 filename"))?;
            if !is_valid_entry_name(&name) { return Err(invalid("invalid ext2 filename")); }
            let path = item.path();
            let guest = if base.is_empty() { name } else { format!("{base}/{name}") };
            let meta = path.symlink_metadata()?;
            let node = if meta.is_dir() {
                pending.push((path, guest.clone()));
                Node::dir(mode(&meta))
            } else if meta.is_file() {
                Node::file(mode(&meta), path, meta.len())
            } else if meta.is_symlink() {
                let target = fs::read_link(path)?.into_os_string().into_string().map_err(|_| invalid("non-UTF-8 link"))?;
                let mut depth = if target.starts_with('/') { 0 } else { guest.matches('/').count() };
                if target.is_empty() || target.len() >= fs_common::MAX_SYMLINK_LEN {
                    return Err(invalid(format!("invalid link length at /{guest}")));
                }
                for part in target.split('/') {
                    match part {
                        "" | "." => {}
                        ".." if depth == 0 => return Err(invalid(format!("link escapes volume at /{guest}"))),
                        ".." => depth -= 1,
                        name if is_valid_entry_name(name) => depth += 1,
                        _ => return Err(invalid(format!("invalid link at /{guest}"))),
                    }
                }
                Node::link(target)
            } else {
                return Err(invalid(format!("special file at /{guest}")));
            };
            tree.insert(guest, node);
        }
    }
    Ok(())
}

fn directory(tree: &mut Tree, path: &str, mode: u16) -> io::Result<()> {
    let entry = tree.entry(path.to_owned()).or_insert_with(|| Node::dir(mode));
    if !matches!(entry.data, Data::Dir(_)) { return Err(invalid(format!("/{path} must be a directory"))); }
    Ok(())
}

fn install(tree: &mut Tree, path: &str, node: Node) -> io::Result<()> {
    if tree.get(path).is_some_and(|e| matches!(e.data, Data::Dir(_))) {
        return Err(invalid(format!("cannot replace directory /{path}")));
    }
    tree.insert(path.to_owned(), node);
    Ok(())
}

pub fn root(dir: &Path, init: &Path) -> io::Result<Vec<Node>> {
    let mut tree = Tree::from([(String::new(), Node::dir(0o755))]);
    collect(&mut tree, dir, "")?;
    for &path in MOUNTS {
        directory(&mut tree, path, if path == "tmp" { 0o1777 } else { 0o755 })?;
    }
    install(&mut tree, "init", Node::file(0o755, init.into(), init.symlink_metadata()?.len()))?;
    // A merged /usr commonly has /sbin -> usr/sbin. Place the compatibility
    // link in the guest tree, never underneath a host-side symlink.
    let sbin = match tree.get("sbin").map(|n| &n.data) {
        Some(Data::Link(dest)) if matches!(dest.trim_end_matches('/'), "usr/sbin" | "/usr/sbin" | "./usr/sbin") => {
            directory(&mut tree, "usr", 0o755)?;
            "usr/sbin"
        }
        _ => "sbin",
    };
    directory(&mut tree, sbin, 0o755)?;
    install(&mut tree, &format!("{sbin}/init"), Node::link("/init".into()))?;
    finish(tree)
}

pub fn target(cache: Option<&Path>) -> io::Result<Vec<Node>> {
    let mut tree = Tree::from([(String::new(), Node::dir(0o755)), ("cargo-home".into(), Node::dir(0o755))]);
    if let Some(dir) = cache { collect(&mut tree, dir, "cargo-home")?; }
    finish(tree)
}

/// ext2 reserves 1 through 10. Only inode 2 (root) contains a live object.
pub fn ino(index: usize) -> u32 {
    if index == 0 { 2 } else { index as u32 + 10 }
}

fn finish(tree: Tree) -> io::Result<Vec<Node>> {
    if tree.len() > (u32::MAX - 10) as usize { return Err(invalid("too many ext2 inodes")); }
    let mut dirs = BTreeMap::new();
    let mut nodes: Vec<Node> = Vec::with_capacity(tree.len());
    for (path, mut node) in tree {
        let index = nodes.len();
        let parent = if index == 0 { 0 } else {
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
            let parent: usize = *dirs.get(dir).ok_or_else(|| invalid("missing parent directory"))?;
            let dir = &mut nodes[parent];
            let Data::Dir(children) = &mut dir.data else { return Err(invalid("invalid parent directory")) };
            children.push(Entry { ino: ino(index), ty: node.ty(), name: name.into() });
            if matches!(node.data, Data::Dir(_)) {
                dir.links = dir.links.checked_add(1).ok_or_else(|| invalid("too many subdirectories"))?;
            }
            parent
        };
        if let Data::Dir(children) = &mut node.data {
            children.push(Entry { ino: ino(index), ty: 2, name: ".".into() });
            children.push(Entry { ino: ino(parent), ty: 2, name: "..".into() });
            dirs.insert(path, index);
        }
        nodes.push(node);
    }
    Ok(nodes)
}
