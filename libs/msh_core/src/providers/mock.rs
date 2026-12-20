use super::super::{
    display_name, guard_write, io_err, make_ref, normalized, system_read_only, vault,
    EntryV1, FsErr, FsProvider, ProcessV1, ProviderCaps, ProviderId, ReplaceWriter,
};
use makepad_file_trash::{TrashEntry, TrashReceipt};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};

type Tree = BTreeMap<PathBuf, Node>;

struct Node {
    bytes: Option<Arc<Vec<u8>>>,
    modified: i64,
}

impl Node {
    fn dir(modified: i64) -> Self {
        Self { bytes: None, modified }
    }

    fn file(modified: i64, data: Vec<u8>) -> Self {
        Self { bytes: Some(Arc::new(data)), modified }
    }
}

struct State {
    epoch: u64,
    tick: i64,
    read_only: bool,
    trash_supported: bool,
    files: Tree,
    trash: BTreeMap<String, (TrashEntry, Tree)>,
    processes: Vec<ProcessV1>,
}

fn absolute(path: &Path) -> PathBuf {
    normalized(&Path::new("/").join(path))
}

fn checked(path: &Path) -> Result<PathBuf, FsErr> {
    let full = absolute(path);
    if vault(&full) || vault(path) {
        return Err(FsErr::VaultRequiresShred(path.into()));
    }
    Ok(full)
}

impl State {
    fn write_path(&self, path: &Path) -> Result<PathBuf, FsErr> {
        let path = checked(path)?;
        guard_write(&path)?;
        if self.read_only { return Err(FsErr::ReadOnlyVolume(path)) }
        Ok(path)
    }

    fn require_trash(&self) -> Result<(), FsErr> {
        if self.trash_supported { Ok(()) } else { Err(FsErr::VolumeTrashUnavailable("/".into())) }
    }

    fn require_dir(&self, path: &Path) -> Result<(), FsErr> {
        match self.files.get(path) {
            Some(node) if node.bytes.is_none() => Ok(()),
            Some(_) => Err(io_err(path, io::ErrorKind::NotADirectory.into())),
            None => Err(FsErr::NotFound(path.into())),
        }
    }

    fn parents(&mut self, path: &Path, create: bool) -> Result<(), FsErr> {
        let Some(parent) = path.parent() else { return Err(FsErr::ProtectedPath(path.into())) };
        if !create { return self.require_dir(parent) }
        let mut missing = Vec::new();
        for dir in parent.ancestors() {
            if self.files.contains_key(dir) {
                self.require_dir(dir)?;
                break;
            }
            missing.push(dir);
        }
        for dir in missing.into_iter().rev() {
            self.tick += 1;
            self.files.insert(dir.into(), Node::dir(self.tick));
        }
        Ok(())
    }

    fn take(&mut self, path: &Path) -> Result<Tree, FsErr> {
        if !self.files.contains_key(path) { return Err(FsErr::NotFound(path.into())) }
        let paths: Vec<_> = self.files.range(path.to_owned()..).take_while(|(p, _)| p.starts_with(path))
            .map(|(p, _)| p.clone()).collect();
        Ok(paths.into_iter().filter_map(|p| self.files.remove(&p).map(|node| (p, node))).collect())
    }

    fn entry(&self, provider: &MockFsProvider, path: &Path, node: &Node, meta: bool) -> EntryV1 {
        let dir = node.bytes.is_none();
        let item = make_ref(provider.id, self.epoch, path, self.read_only || system_read_only(path));
        EntryV1 {
            path: item,
            kind: if dir { "dir" } else { "file" },
            size: node.bytes.as_ref().filter(|_| meta).map(|bytes| bytes.len() as u64),
            modified: meta.then_some(node.modified),
            mode: meta.then_some(if dir { 0o755 } else { 0o644 }),
            link_target: None,
        }
    }
}

/// In-memory worker fixture with a deterministic clock and recoverable trees.
#[derive(Clone)]
pub struct MockFsProvider {
    id: ProviderId,
    state: Arc<Mutex<State>>,
}

impl Default for MockFsProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl MockFsProvider {
    pub fn new() -> Self {
        Self {
            id: ProviderId::new(),
            state: Arc::new(Mutex::new(State {
                epoch: 1,
                tick: 0,
                read_only: false,
                trash_supported: true,
                files: BTreeMap::from([(PathBuf::from("/"), Node::dir(0))]),
                trash: BTreeMap::new(),
                processes: vec![ProcessV1 { pid: 42, name: "worker".into() }],
            })),
        }
    }

    /// Seed even protected paths so denied mutations can be tested.
    pub fn add_file(&self, path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
        let path = absolute(path.as_ref());
        let mut state = self.state.lock().unwrap();
        state.parents(&path, true).expect("fixture parent directory");
        state.tick += 1;
        let file = Node::file(state.tick, data.as_ref().to_vec());
        state.files.insert(path, file);
    }

    pub fn set_read_only(&self, yes: bool) { self.state.lock().unwrap().read_only = yes }
    pub fn set_trash_supported(&self, yes: bool) { self.state.lock().unwrap().trash_supported = yes }
    pub fn remount(&self) { self.state.lock().unwrap().epoch += 1 }

    fn writer(&self, path: &Path, exclusive: bool) -> Result<Box<dyn Write + Send>, FsErr> {
        let mut state = self.state.lock().unwrap();
        let path = state.write_path(path)?;
        state.parents(&path, false)?;
        match state.files.get(&path) {
            Some(_) if exclusive => return Err(FsErr::DestinationExists(path)),
            Some(node) if node.bytes.is_none() => return Err(io_err(&path, io::ErrorKind::IsADirectory.into())),
            Some(_) => {}
            None => {
                state.tick += 1;
                let file = Node::file(state.tick, Vec::new());
                state.files.insert(path.clone(), file);
            }
        }
        Ok(Box::new(Writer { provider: self.clone(), path, epoch: state.epoch, replacement: None }))
    }
}

impl FsProvider for MockFsProvider {
    fn id(&self) -> ProviderId { self.id }
    fn label(&self) -> &str { "mock" }
    fn mount_epoch(&self) -> u64 { self.state.lock().unwrap().epoch }

    fn capabilities(&self, path: &Path) -> ProviderCaps {
        let state = self.state.lock().unwrap();
        let full = absolute(path);
        let is_vault = vault(path) || vault(&full);
        let read_only = state.read_only || is_vault || system_read_only(&full);
        ProviderCaps { read_only, trash_supported: state.trash_supported && !read_only, persistent: false, is_vault }
    }

    fn same_file(&self, a: &Path, b: &Path) -> bool {
        matches!((checked(a), checked(b)), (Ok(a), Ok(b)) if a == b)
    }

    fn list_dir(&self, path: &Path, need_meta: bool, cancel: &AtomicBool) -> Result<Vec<EntryV1>, FsErr> {
        let path = checked(path)?;
        let state = self.state.lock().unwrap();
        state.require_dir(&path)?;
        let mut rows = Vec::new();
        for (child, node) in state.files.range(path.clone()..) {
            if cancel.load(Ordering::Acquire) || !child.starts_with(&path) { break }
            if child.parent() == Some(path.as_path()) && !vault(child) {
                rows.push(state.entry(self, child, node, need_meta));
            }
        }
        Ok(rows)
    }

    fn stat(&self, path: &Path) -> Result<EntryV1, FsErr> {
        let path = checked(path)?;
        let state = self.state.lock().unwrap();
        let node = state.files.get(&path).ok_or_else(|| FsErr::NotFound(path.clone()))?;
        Ok(state.entry(self, &path, node, true))
    }

    fn open_read(&self, path: &Path) -> Result<Box<dyn Read + Send>, FsErr> {
        let path = checked(path)?;
        let state = self.state.lock().unwrap();
        let node = state.files.get(&path).ok_or_else(|| FsErr::NotFound(path.clone()))?;
        let bytes = node.bytes.clone().ok_or_else(|| io_err(&path, io::ErrorKind::IsADirectory.into()))?;
        Ok(Box::new(Reader { bytes, pos: 0 }))
    }

    fn open_write_exclusive(&self, path: &Path) -> Result<Box<dyn Write + Send>, FsErr> {
        self.writer(path, true)
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn Write + Send>, FsErr> {
        self.writer(path, false)
    }

    fn open_replace(&self, path: &Path) -> Result<Box<dyn ReplaceWriter>, FsErr> {
        let mut state = self.state.lock().unwrap();
        let path = state.write_path(path)?;
        state.parents(&path, false)?;
        Ok(Box::new(Writer { provider: self.clone(), path, epoch: state.epoch, replacement: Some(Vec::new()) }))
    }

    fn rename_noreplace(&self, src: &Path, dst: &Path) -> Result<(), FsErr> {
        let mut state = self.state.lock().unwrap();
        let src = state.write_path(src)?;
        let dst = state.write_path(dst)?;
        if state.files.contains_key(&dst) { return Err(FsErr::DestinationExists(dst)) }
        if dst.starts_with(&src) { return Err(FsErr::ProtectedPath(dst)) }
        state.parents(&dst, false)?;
        for (path, node) in state.take(&src)? {
            let suffix = path.strip_prefix(&src).expect("selected descendant");
            state.files.insert(dst.join(suffix), node);
        }
        Ok(())
    }

    fn mkdir(&self, path: &Path, parents: bool) -> Result<(), FsErr> {
        let mut state = self.state.lock().unwrap();
        let path = state.write_path(path)?;
        if state.files.contains_key(&path) {
            return if parents { state.require_dir(&path) } else { Err(FsErr::DestinationExists(path)) };
        }
        state.parents(&path, parents)?;
        state.tick += 1;
        let dir = Node::dir(state.tick);
        state.files.insert(path, dir);
        Ok(())
    }

    fn touch(&self, path: &Path) -> Result<(), FsErr> {
        let mut state = self.state.lock().unwrap();
        let path = state.write_path(path)?;
        state.parents(&path, false)?;
        state.tick += 1;
        let now = state.tick;
        state.files.entry(path).or_insert_with(|| Node::file(now, Vec::new())).modified = now;
        Ok(())
    }

    fn trash(&self, path: &Path) -> Result<TrashReceipt, FsErr> {
        let mut state = self.state.lock().unwrap();
        let path = state.write_path(path)?;
        state.require_trash()?;
        let tree = state.take(&path)?;
        state.tick += 1;
        let id = state.tick.to_string();
        let entry = TrashEntry {
            id: id.clone(),
            display_name: display_name(&path),
            is_dir: tree[&path].bytes.is_none(),
            original_path: path,
            trashed_path: Path::new("/.Trash").join(&id),
            trashed_at_unix: state.tick,
            size_bytes: tree.values().filter_map(|n| n.bytes.as_ref()).map(|b| b.len() as u64).sum(),
            item_count: tree.len() as u64,
            source_mount_id: state.epoch,
            volume_label: self.label().into(),
            desktop_pos: None,
        };
        state.trash.insert(id, (entry.clone(), tree));
        Ok(TrashReceipt { entry })
    }

    fn trash_list(&self) -> Result<Vec<TrashEntry>, FsErr> {
        let state = self.state.lock().unwrap();
        state.require_trash()?;
        let mut entries: Vec<_> = state.trash.values().map(|(e, _)| e.clone()).collect();
        entries.sort_by_key(|e| std::cmp::Reverse(e.trashed_at_unix));
        Ok(entries)
    }

    fn trash_restore(&self, id: &str) -> Result<PathBuf, FsErr> {
        let mut state = self.state.lock().unwrap();
        state.require_trash()?;
        let (entry, _) = state.trash.get(id).ok_or_else(|| FsErr::NotFound(id.into()))?;
        let path = state.write_path(&entry.original_path)?;
        if state.files.contains_key(&path) { return Err(FsErr::DestinationExists(path)) }
        state.parents(&path, true)?;
        let (_, tree) = state.trash.remove(id).expect("locked trash entry");
        state.files.extend(tree);
        Ok(path)
    }

    fn trash_empty(&self, ids: &[String], cancel: &AtomicBool) -> Result<(), FsErr> {
        let mut state = self.state.lock().unwrap();
        state.require_trash()?;
        if state.read_only { return Err(FsErr::ReadOnlyVolume("/".into())) }
        state.trash.retain(|id, _| cancel.load(Ordering::Acquire) || (!ids.is_empty() && !ids.contains(id)));
        Ok(())
    }

    fn remove_permanent(&self, path: &Path, recursive: bool) -> Result<(), FsErr> {
        let mut state = self.state.lock().unwrap();
        let path = state.write_path(path)?;
        if !recursive && state.files.get(&path).is_some_and(|n| n.bytes.is_none()) {
            return Err(io_err(&path, io::ErrorKind::IsADirectory.into()));
        }
        state.take(&path)?;
        Ok(())
    }

    fn list_processes(&self) -> Result<Vec<ProcessV1>, FsErr> {
        Ok(self.state.lock().unwrap().processes.clone())
    }

    fn signal_process(&self, pid: u32, sig: i32) -> Result<(), FsErr> {
        let mut state = self.state.lock().unwrap();
        let index = state.processes.iter().position(|p| p.pid == pid)
            .ok_or_else(|| FsErr::NotFound(pid.to_string().into()))?;
        if matches!(sig, 2 | 9 | 15) { state.processes.remove(index); }
        Ok(())
    }
}

struct Reader {
    bytes: Arc<Vec<u8>>,
    pos: usize,
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = (&self.bytes[self.pos..]).read(out)?;
        self.pos += n;
        Ok(n)
    }
}

struct Writer {
    provider: MockFsProvider,
    path: PathBuf,
    epoch: u64,
    replacement: Option<Vec<u8>>,
}

impl Write for Writer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if let Some(buf) = &mut self.replacement {
            return buf.write(data);
        }
        let mut state = self.provider.state.lock().unwrap();
        if self.epoch != state.epoch || state.read_only { return Err(io::ErrorKind::PermissionDenied.into()) }
        state.tick += 1;
        let now = state.tick;
        let node = state.files.get_mut(&self.path).ok_or(io::ErrorKind::NotFound)?;
        let bytes = node.bytes.as_mut().ok_or(io::ErrorKind::IsADirectory)?;
        node.modified = now;
        Arc::make_mut(bytes).write(data)
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

impl ReplaceWriter for Writer {
    fn commit(mut self: Box<Self>) -> Result<(), FsErr> {
        let mut state = self.provider.state.lock().unwrap();
        let path = state.write_path(&self.path)?;
        if self.epoch != state.epoch { return Err(FsErr::ProtectedPath(path)) }
        state.parents(&path, false)?;
        if state.files.get(&path).is_some_and(|node| node.bytes.is_none()) {
            return Err(io_err(&path, io::ErrorKind::IsADirectory.into()));
        }
        state.tick += 1;
        let file = Node::file(state.tick, self.replacement.take().expect("replacement buffer"));
        state.files.insert(path, file);
        Ok(())
    }
}
