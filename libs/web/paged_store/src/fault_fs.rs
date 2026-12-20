//! Deterministic crash model. File barriers and directory barriers are independent.
//! An open handle follows its inode across rename, replacement and unlink.

use crate::fs::{validate_path, FsCaps, LockGuard, NamespaceDurability, PageFile, StorageFs};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, ErrorKind},
    ops::Range,
    sync::{Arc, Mutex, MutexGuard},
};

/// A fault point in the storage interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Open, Read, Write, Len, Truncate, Sync, SyncDir, CreateDir, List,
    RenameFile, RenameDir, RemoveFile, RemoveDir, Lock,
}

/// A one-shot failure. A short transfer copies its prefix before returning an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    Eio,
    NoSpace,
    Short(usize),
    /// Persist the barrier, then report failure.
    AfterSync,
    /// Lose unsynced file data and fail the barrier.
    LoseDirty,
}

fn eio() -> io::Error {
    io::Error::other("injected I/O error")
}

/// Handle zero denotes a namespace operation. File events use the path at open time.
#[derive(Clone, Debug)]
pub struct Event {
    pub op: Op,
    pub path: String,
    pub target: Option<String>,
    pub handle: u64,
    pub offset: u64,
    pub len: u64,
}

impl Event {
    fn new(op: Op, path: &str) -> Self {
        Self { op, path: path.into(), target: None, handle: 0, offset: 0, len: 0 }
    }
}

enum Action {
    Fail(Fault),
    Hook(Box<dyn FnOnce() + Send>),
}

struct Rule {
    op: Op,
    path: String,
    handle: Option<u64>,
    skip: usize,
    action: Action,
}

impl Rule {
    fn matches(&self, event: &Event) -> bool {
        self.op == event.op && self.handle.is_none_or(|id| id == event.handle)
            && (event.path.contains(&self.path)
                || event.target.as_ref().is_some_and(|s| s.contains(&self.path)))
    }
}

#[derive(Default)]
struct Inode {
    live: Arc<Vec<u8>>,
    stable: Arc<Vec<u8>>,
    // The disk can persist a sector before the length change, or vice versa.
    stable_len: usize,
    locked: bool,
}

impl Inode {
    fn sync(&mut self) {
        self.stable = self.live.clone();
        self.stable_len = self.live.len();
    }

    fn recovered(&self) -> Self {
        let mut bytes = self.stable.clone();
        if bytes.len() != self.stable_len {
            Arc::make_mut(&mut bytes).resize(self.stable_len, 0);
        }
        Self { live: bytes.clone(), stable: bytes, stable_len: self.stable_len, locked: false }
    }
}

type FileRef = Arc<Mutex<Inode>>;

#[derive(Clone)]
enum Entry {
    Dir(u64),
    File(FileRef),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Name {
    parent: u64,
    leaf: String,
}

type Entries = BTreeMap<Name, Entry>;

/// Both halves of a rename reach the stable namespace in a single change.
struct Change {
    from: Option<Name>,
    name: Name,
    entry: Option<Entry>,
}

impl Change {
    fn apply(&self, entries: &mut Entries) {
        if let Some(from) = &self.from {
            entries.remove(from);
        }
        if let Some(entry) = &self.entry {
            entries.insert(self.name.clone(), entry.clone());
        } else {
            entries.remove(&self.name);
        }
    }
}

#[derive(Default)]
struct Namespace {
    live: Entries,
    stable: Entries,
    pending: Vec<Change>,
    next_dir: u64,
}

impl Namespace {
    fn directory(&self, path: &str) -> io::Result<u64> {
        validate_path(path, true)?;
        let mut parent = 0;
        if !path.is_empty() {
            for leaf in path.split('/') {
                let name = Name { parent, leaf: leaf.into() };
                parent = match self.live.get(&name) {
                    Some(Entry::Dir(id)) => *id,
                    Some(Entry::File(_)) => return Err(ErrorKind::NotADirectory.into()),
                    None => return Err(ErrorKind::NotFound.into()),
                };
            }
        }
        Ok(parent)
    }

    fn name(&self, path: &str) -> io::Result<Name> {
        validate_path(path, false)?;
        let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", path));
        Ok(Name { parent: self.directory(parent)?, leaf: leaf.into() })
    }

    fn file(&self, path: &str) -> io::Result<FileRef> {
        match self.live.get(&self.name(path)?) {
            Some(Entry::File(node)) => Ok(node.clone()),
            Some(Entry::Dir(_)) => Err(ErrorKind::IsADirectory.into()),
            None => Err(ErrorKind::NotFound.into()),
        }
    }

    fn change(&mut self, caps: FsCaps, change: Change) {
        change.apply(&mut self.live);
        if caps.namespace_durability == NamespaceDurability::MakepadOsStoreJournal {
            change.apply(&mut self.stable);
        } else {
            self.pending.push(change);
        }
    }

    fn sync(&mut self, dir: u64) {
        // Follow dependencies backwards through chained renames, leaving other directories dirty.
        let mut names = BTreeSet::new();
        let mut selected = vec![false; self.pending.len()];
        for (i, change) in self.pending.iter().enumerate().rev() {
            let needed = |n: &Name| n.parent == dir || names.contains(n);
            if needed(&change.name) || change.from.as_ref().is_some_and(needed) {
                selected[i] = true;
                names.insert(change.name.clone());
                if let Some(from) = &change.from {
                    names.insert(from.clone());
                }
            }
        }
        let indexed = std::mem::take(&mut self.pending).into_iter().zip(selected);
        let mut retain = Vec::new();
        for (change, flush) in indexed {
            if flush {
                change.apply(&mut self.stable);
            } else {
                retain.push(change);
            }
        }
        self.pending = retain;
    }

    fn recovered(&self) -> Self {
        let mut entries = Entries::new();
        let mut dirs = vec![0];
        while let Some(dir) = dirs.pop() {
            let first = Name { parent: dir, leaf: String::new() };
            for (name, entry) in self.stable.range(first..).take_while(|(k, _)| k.parent == dir) {
                let restored = match entry {
                    Entry::Dir(id) => {
                        dirs.push(*id);
                        Entry::Dir(*id)
                    }
                    Entry::File(node) => Entry::File(Arc::new(Mutex::new(lock(node).recovered()))),
                };
                entries.insert(name.clone(), restored);
            }
        }
        Self { live: entries.clone(), stable: entries, pending: vec![], next_dir: self.next_dir }
    }
}

#[derive(Default)]
struct State {
    ns: Namespace,
    rules: Vec<Rule>,
    events: Vec<Event>,
    tracing_disabled: bool,
    next_handle: u64,
    epoch: u64,
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}

/// In-memory storage with deterministic fault points and selectable crash persistence.
#[derive(Clone)]
pub struct FaultInjectingFs {
    caps: FsCaps,
    root_len: usize,
    state: Arc<Mutex<State>>,
}

impl Default for FaultInjectingFs {
    fn default() -> Self {
        Self::new()
    }
}

impl FaultInjectingFs {
    pub fn new() -> Self {
        Self::with_caps(FsCaps::default(), 1)
    }

    pub fn with_caps(caps: FsCaps, root_len: usize) -> Self {
        Self { caps, root_len, state: Arc::default() }
    }

    /// Model the path budget of a native absolute root without touching disk.
    pub fn with_root(caps: FsCaps, root: &std::path::Path) -> Self {
        Self::with_caps(caps, crate::fs::root_bytes(root))
    }

    /// Fail one matching operation, after skipping the given number of earlier matches.
    pub fn inject(&self, op: Op, path_substring: &str, skip: usize, fault: Fault) {
        lock(&self.state).rules.push(Rule {
            op, path: path_substring.into(), handle: None, skip, action: Action::Fail(fault),
        });
    }

    /// Target a specific open handle from the event trace.
    pub fn inject_handle(&self, op: Op, handle: u64, skip: usize, fault: Fault) {
        lock(&self.state).rules.push(Rule {
            op, path: String::new(), handle: Some(handle), skip, action: Action::Fail(fault),
        });
    }

    /// Interleave work immediately before the matching operation, outside filesystem locks.
    pub fn on_nth(&self, op: Op, path_substring: &str, skip: usize, hook: impl FnOnce() + Send + 'static) {
        lock(&self.state).rules.push(Rule {
            op, path: path_substring.into(), handle: None, skip, action: Action::Hook(Box::new(hook)),
        });
    }

    pub fn events(&self) -> Vec<Event> {
        lock(&self.state).events.clone()
    }

    pub fn clear_events(&self) {
        lock(&self.state).events.clear();
    }

    pub fn trace(&self, enabled: bool) {
        lock(&self.state).tracing_disabled = !enabled;
    }

    /// Persist an arbitrary byte range, including part of a sector. Length is independent.
    pub fn persist_range(&self, path: &str, range: Range<usize>) -> io::Result<()> {
        let node = lock(&self.state).ns.file(path)?;
        let mut node = lock(&node);
        let Inode { live, stable, .. } = &mut *node;
        let src = live.get(range.clone()).ok_or(ErrorKind::InvalidInput)?;
        let dst = Arc::make_mut(stable);
        if dst.len() < range.end {
            dst.resize(range.end, 0);
        }
        dst[range].copy_from_slice(src);
        Ok(())
    }

    pub fn persist_len(&self, path: &str) -> io::Result<()> {
        let node = lock(&self.state).ns.file(path)?;
        let mut node = lock(&node);
        node.stable_len = node.live.len();
        if node.stable.len() > node.stable_len {
            let len = node.stable_len;
            Arc::make_mut(&mut node.stable).truncate(len);
        }
        Ok(())
    }

    /// Simulate independent namespace writeback without a file barrier.
    pub fn persist_dir(&self, path: &str) -> io::Result<()> {
        let mut state = lock(&self.state);
        let dir = state.ns.directory(path)?;
        state.ns.sync(dir);
        Ok(())
    }

    /// Fork an independent recovered filesystem while the writer continues running.
    pub fn power_cut(&self) -> Self {
        let recovered = Self::with_caps(self.caps, self.root_len);
        lock(&recovered.state).ns = lock(&self.state).ns.recovered();
        recovered
    }

    /// Discard volatile changes, outstanding faults and all open handle identities.
    pub fn crash(&self) {
        let mut state = lock(&self.state);
        state.ns = state.ns.recovered();
        state.epoch += 1;
        let rules = std::mem::take(&mut state.rules);
        drop(state);
        drop(rules);
    }

    fn before(&self, event: Event) -> io::Result<Option<Fault>> {
        let mut state = lock(&self.state);
        let op = event.op;
        let index = state.rules.iter().position(|rule| rule.matches(&event));
        if !state.tracing_disabled {
            state.events.push(event);
        }
        let Some(index) = index else { return Ok(None) };
        if state.rules[index].skip != 0 {
            state.rules[index].skip -= 1;
            return Ok(None);
        }
        let action = state.rules.remove(index).action;
        drop(state);
        match action {
            Action::Hook(hook) => {
                hook();
                Ok(None)
            }
            Action::Fail(Fault::NoSpace) => Err(ErrorKind::StorageFull.into()),
            Action::Fail(f @ Fault::Short(_)) if matches!(op, Op::Read | Op::Write) => Ok(Some(f)),
            Action::Fail(f @ (Fault::LoseDirty | Fault::AfterSync)) if matches!(op, Op::Sync | Op::SyncDir) => Ok(Some(f)),
            Action::Fail(_) => Err(eio()),
        }
    }

    fn open(&self, path: &str, create: bool, read_only: bool) -> io::Result<Arc<FaultFile>> {
        let mut event = Event::new(Op::Open, path);
        let mut state = lock(&self.state);
        state.next_handle += 1;
        let handle = state.next_handle;
        let epoch = state.epoch;
        drop(state);
        event.handle = handle;
        self.before(event)?;
        let mut state = lock(&self.state);
        let node = match state.ns.file(path) {
            Err(e) if create && e.kind() == ErrorKind::NotFound => {
                let name = state.ns.name(path)?;
                let node = FileRef::default();
                state.ns.change(self.caps, Change { from: None, name, entry: Some(Entry::File(node.clone())) });
                node
            }
            result => result?,
        };
        Ok(Arc::new(FaultFile { fs: self.clone(), handle, epoch, path: path.into(), node, read_only }))
    }

    fn rename(&self, from: &str, to: &str, op: Op) -> io::Result<()> {
        let mut event = Event::new(op, from);
        event.target = Some(to.into());
        self.before(event)?;
        let mut state = lock(&self.state);
        let ns = &mut state.ns;
        let src = ns.name(from)?;
        let name = ns.name(to)?;
        let entry = ns.live.get(&src).ok_or(ErrorKind::NotFound)?.clone();
        if src == name {
            return Ok(());
        }
        match (&entry, op) {
            (Entry::Dir(_), Op::RenameDir) => {
                if to.strip_prefix(from).is_some_and(|rest| rest.starts_with('/')) {
                    return Err(ErrorKind::InvalidInput.into());
                }
                if let Some(dest) = ns.live.get(&name) {
                    let Entry::Dir(id) = dest else { return Err(ErrorKind::NotADirectory.into()) };
                    if ns.live.keys().any(|k| k.parent == *id) {
                        return Err(ErrorKind::DirectoryNotEmpty.into());
                    }
                }
            }
            (Entry::File(_), Op::RenameFile) => {
                if matches!(ns.live.get(&name), Some(Entry::Dir(_))) {
                    return Err(ErrorKind::IsADirectory.into());
                }
            }
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
        ns.change(self.caps, Change { from: Some(src), name, entry: Some(entry) });
        Ok(())
    }

    fn remove(&self, path: &str, op: Op) -> io::Result<()> {
        self.before(Event::new(op, path))?;
        let mut state = lock(&self.state);
        let ns = &mut state.ns;
        let name = ns.name(path)?;
        match ns.live.get(&name).ok_or(ErrorKind::NotFound)? {
            Entry::File(_) if op == Op::RemoveDir => return Err(ErrorKind::NotADirectory.into()),
            Entry::Dir(_) if op == Op::RemoveFile => return Err(ErrorKind::IsADirectory.into()),
            Entry::Dir(id) if ns.live.keys().any(|n| n.parent == *id) => {
                return Err(ErrorKind::DirectoryNotEmpty.into());
            }
            _ => {}
        }
        ns.change(self.caps, Change { from: None, name, entry: None });
        Ok(())
    }
}

struct FaultLock(FileRef);

impl LockGuard for FaultLock {}

impl Drop for FaultLock {
    fn drop(&mut self) {
        lock(&self.0).locked = false;
    }
}

impl StorageFs for FaultInjectingFs {
    fn caps(&self) -> FsCaps {
        self.caps
    }

    fn abs_root_len(&self) -> usize {
        self.root_len
    }

    fn open_page_file(&self, rel: &str, create: bool) -> io::Result<Arc<dyn PageFile>> {
        Ok(self.open(rel, create, false)?)
    }

    fn open_read_only(&self, rel: &str) -> io::Result<Arc<dyn PageFile>> {
        Ok(self.open(rel, false, true)?)
    }

    fn create_dir_private(&self, rel: &str) -> io::Result<()> {
        self.before(Event::new(Op::CreateDir, rel))?;
        let mut state = lock(&self.state);
        let ns = &mut state.ns;
        let name = ns.name(rel)?;
        match ns.live.get(&name) {
            Some(Entry::Dir(_)) => return Ok(()),
            Some(Entry::File(_)) => return Err(ErrorKind::AlreadyExists.into()),
            None => {}
        }
        ns.next_dir += 1;
        ns.change(self.caps, Change { from: None, name, entry: Some(Entry::Dir(ns.next_dir)) });
        Ok(())
    }

    fn list_dir(&self, rel: &str) -> io::Result<Vec<String>> {
        self.before(Event::new(Op::List, rel))?;
        let state = lock(&self.state);
        let parent = state.ns.directory(rel)?;
        Ok(state.ns.live.keys().filter(|n| n.parent == parent).map(|n| n.leaf.clone()).collect())
    }

    fn rename_file(&self, from: &str, to: &str) -> io::Result<()> {
        self.rename(from, to, Op::RenameFile)
    }

    fn rename_dir(&self, from: &str, to: &str) -> io::Result<()> {
        self.rename(from, to, Op::RenameDir)
    }

    fn remove_file(&self, rel: &str) -> io::Result<()> {
        self.remove(rel, Op::RemoveFile)
    }

    fn remove_dir(&self, rel: &str) -> io::Result<()> {
        self.remove(rel, Op::RemoveDir)
    }

    fn remove_dir_all(&self, rel: &str) -> io::Result<()> {
        validate_path(rel, false)?;
        for leaf in self.list_dir(rel)? {
            let path = format!("{rel}/{leaf}");
            let is_dir = {
                let state = lock(&self.state);
                matches!(state.ns.live.get(&state.ns.name(&path)?), Some(Entry::Dir(_)))
            };
            if is_dir {
                self.remove_dir_all(&path)?;
            } else {
                self.remove_file(&path)?;
            }
        }
        self.remove_dir(rel)
    }

    fn sync_dir(&self, rel: &str) -> io::Result<()> {
        let fault = self.before(Event::new(Op::SyncDir, rel))?;
        if fault == Some(Fault::LoseDirty) {
            return Err(eio());
        }
        let mut state = lock(&self.state);
        let dir = state.ns.directory(rel)?;
        if self.caps.strict_dir_ordering_verified {
            state.ns.sync(dir);
        }
        if fault.is_some() { Err(eio()) } else { Ok(()) }
    }

    fn try_lock_exclusive(&self, rel: &str) -> io::Result<Box<dyn LockGuard>> {
        self.before(Event::new(Op::Lock, rel))?;
        let file = self.open(rel, true, false)?;
        let mut node = lock(&file.node);
        if node.locked {
            return Err(ErrorKind::WouldBlock.into());
        }
        node.locked = true;
        Ok(Box::new(FaultLock(file.node.clone())))
    }
}

struct FaultFile {
    fs: FaultInjectingFs,
    handle: u64,
    epoch: u64,
    path: String,
    node: FileRef,
    read_only: bool,
}

impl FaultFile {
    fn event(&self, op: Op, offset: u64, len: u64) -> io::Result<Option<Fault>> {
        if self.read_only && matches!(op, Op::Write | Op::Truncate) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let mut event = Event::new(op, &self.path);
        event.handle = self.handle;
        event.offset = offset;
        event.len = len;
        let fault = self.fs.before(event)?;
        if lock(&self.fs.state).epoch != self.epoch {
            return Err(eio());
        }
        Ok(fault)
    }
}

impl Drop for FaultFile {
    fn drop(&mut self) {
        if !self.read_only && self.fs.caps.whole_file_sync_fallback {
            lock(&self.node).sync();
        }
    }
}

fn position(offset: u64, len: usize) -> io::Result<Range<usize>> {
    let start = usize::try_from(offset).map_err(|_| ErrorKind::InvalidInput)?;
    Ok(start..start.checked_add(len).ok_or(ErrorKind::InvalidInput)?)
}

fn resize(bytes: &mut Vec<u8>, size: usize) -> io::Result<()> {
    bytes.try_reserve(size.saturating_sub(bytes.len())).map_err(|_| ErrorKind::StorageFull)?;
    bytes.resize(size, 0);
    Ok(())
}

impl PageFile for FaultFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let fault = self.event(Op::Read, offset, buf.len() as u64)?;
        let count = if let Some(Fault::Short(n)) = fault { n.min(buf.len()) } else { buf.len() };
        let node = lock(&self.node);
        let src = node.live.get(position(offset, count)?).ok_or(ErrorKind::UnexpectedEof)?;
        buf[..count].copy_from_slice(src);
        if fault.is_some() { Err(ErrorKind::UnexpectedEof.into()) } else { Ok(()) }
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let fault = self.event(Op::Write, offset, buf.len() as u64)?;
        let count = if let Some(Fault::Short(n)) = fault { n.min(buf.len()) } else { buf.len() };
        if count > 0 {
            let range = position(offset, count)?;
            let mut node = lock(&self.node);
            let dst = Arc::make_mut(&mut node.live);
            if dst.len() < range.end {
                resize(dst, range.end)?;
            }
            dst[range].copy_from_slice(&buf[..count]);
        }
        if fault.is_some() { Err(ErrorKind::WriteZero.into()) } else { Ok(()) }
    }

    fn len(&self) -> io::Result<u64> {
        self.event(Op::Len, 0, 0)?;
        Ok(lock(&self.node).live.len() as u64)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.event(Op::Truncate, 0, len)?;
        let size = usize::try_from(len).map_err(|_| ErrorKind::InvalidInput)?;
        resize(Arc::make_mut(&mut lock(&self.node).live), size)
    }

    fn sync_data(&self) -> io::Result<()> {
        let fault = self.event(Op::Sync, 0, 0)?;
        let mut node = lock(&self.node);
        if fault == Some(Fault::LoseDirty) {
            node.live = node.recovered().live;
        } else {
            node.sync();
        }
        if fault.is_some() { Err(eio()) } else { Ok(()) }
    }

    fn sync_all(&self) -> io::Result<()> {
        self.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_and_namespace_barriers_are_independent() -> io::Result<()> {
        let fs = FaultInjectingFs::new();
        fs.ensure_durable_dir_chain("p/new")?;
        let synced: Vec<_> = fs.events().into_iter()
            .filter(|e| e.op == Op::SyncDir).map(|e| e.path).collect();
        assert_eq!(synced, ["p/new", "p", ""]);
        fs.ensure_durable_dir_chain("d")?;
        let file = fs.open_page_file("p/new/m", true)?;
        file.write_all_at(b"hello", 0)?;
        file.sync_all()?;
        assert!(fs.power_cut().list_dir("p/new")?.is_empty());
        fs.sync_dir("p/new")?;
        fs.rename_dir("p/new", "d/live")?;
        let before = fs.power_cut();
        assert_eq!(before.open_read_only("p/new/m")?.len()?, 5);
        assert!(before.list_dir("d")?.is_empty());
        fs.sync_dir("d")?;
        let after = fs.power_cut();
        assert!(after.list_dir("p")?.is_empty());
        assert_eq!(after.open_read_only("d/live/m")?.len()?, 5);
        fs.remove_file("d/live/m")?;
        assert_eq!(fs.power_cut().open_read_only("d/live/m")?.len()?, 5);
        fs.sync_dir("d/live")?;
        assert!(fs.power_cut().list_dir("d/live")?.is_empty());
        assert_eq!(file.len()?, 5);
        fs.crash();
        assert!(file.len().is_err());
        Ok(())
    }

    #[test]
    fn independent_sector_subsets_and_length() -> io::Result<()> {
        let fs = FaultInjectingFs::new();
        let file = fs.open_page_file("m", true)?;
        fs.sync_dir("")?;
        file.write_all_at(&[1; 4096], 0)?;
        file.durable_sync()?;
        file.write_all_at(&[2; 8192], 0)?;
        fs.persist_range("m", 55..59)?;
        fs.persist_range("m", 4000..4500)?;
        assert_eq!(fs.power_cut().open_read_only("m")?.len()?, 4096);
        fs.persist_len("m")?;
        fs.crash();
        let mut buf = [0; 8192];
        fs.open_read_only("m")?.read_exact_at(&mut buf, 0)?;
        let mut expected = [0; 8192];
        expected[..4096].fill(1);
        expected[55..59].fill(2);
        expected[4000..4500].fill(2);
        assert_eq!(buf, expected);
        Ok(())
    }

    #[test]
    fn fault_scope_and_lock_errors() -> io::Result<()> {
        let fs = FaultInjectingFs::new();
        fs.inject(Op::Lock, "", 0, Fault::Eio);
        assert!(matches!(fs.try_lock_exclusive("l"), Err(e) if e.kind() == ErrorKind::Other));
        let owner = fs.try_lock_exclusive("l")?;
        assert!(matches!(fs.try_lock_exclusive("l"), Err(e) if e.kind() == ErrorKind::WouldBlock));
        drop(owner);
        let first = fs.open_page_file("w", true)?;
        let second = fs.open_page_file("w", false)?;
        let handle = fs.events().last().unwrap().handle;
        fs.inject_handle(Op::Write, handle, 0, Fault::Short(2));
        first.write_all_at(b"good", 0)?;
        first.sync_all()?;
        assert!(second.write_all_at(b"test", 0).is_err());
        let mut buf = [0; 4];
        first.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"teod");
        fs.inject_handle(Op::Sync, handle, 0, Fault::LoseDirty);
        assert!(second.sync_data().is_err());
        first.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"good");
        fs.inject(Op::Truncate, "w", 0, Fault::NoSpace);
        assert_eq!(second.set_len(12).unwrap_err().kind(), ErrorKind::StorageFull);
        Ok(())
    }
}
