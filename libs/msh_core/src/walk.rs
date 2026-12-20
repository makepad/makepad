//! Pull directory pages on the session worker. A frame retains only unread
//! siblings. Descending into a directory waits for the next request.
use crate::{
    bind::fs_error, glob::NamePattern, EntryV1, FsProvider, MshValue, PathRef, Row,
    RowId, RunId, Stage, TableBatch,
};
use std::path::Path;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::vec::IntoIter;

pub(crate) const COLUMNS: &[&str] = &[
    "path", "name", "kind", "size", "modified", "mode", "link_target", "quarantined", "read_only", "depth",
];
pub(crate) const PAGE_ROWS: usize = 128;

enum Mode {
    List,
    Stat,
    Tree,
    Find(Option<NamePattern>),
    Search { recursive: bool },
}

enum Order { Name, Modified, Unsorted }

struct Frame {
    entries: IntoIter<EntryV1>,
    depth: u64,
    roots: bool,
}

pub(crate) struct Walk {
    fs: Arc<dyn FsProvider>,
    mode: Mode,
    order: Order,
    reverse: bool,
    hidden: bool,
    exclude: Vec<PathRef>,
    roots: IntoIter<PathRef>,
    frames: Vec<Frame>,
    descend: Option<(PathRef, u64)>,
    run: RunId,
    ordinal: u64,
    done: bool,
}

impl Walk {
    pub(crate) fn new(
        fs: Arc<dyn FsProvider>,
        stage: &Stage,
        mut paths: Vec<PathRef>,
        cwd: &Path,
        find_pattern: Option<String>,
        run: RunId,
    ) -> Result<Self, String> {
        let mode = match stage.spec.name {
            "ls" => Mode::List,
            "stat" => Mode::Stat,
            "tree" => Mode::Tree,
            "find" => Mode::Find(find_pattern.as_deref().map(NamePattern::new).transpose()?),
            "rg" | "grep" => Mode::Search {
                recursive: stage.spec.name == "rg" || stage.flag("-r") || paths.is_empty(),
            },
            _ => return Err("expected a file listing or search".into()),
        };
        if paths.is_empty() {
            paths.push(fs.path_ref(cwd).map_err(fs_error)?);
        }
        let order = stage.flags.iter().rev().find_map(|s| match s.as_str() {
            "-U" => Some(Order::Unsorted),
            "-t" => Some(Order::Modified),
            _ => None,
        }).unwrap_or(Order::Name);
        Ok(Self {
            fs, mode, order,
            reverse: stage.spec.name == "ls" && stage.flag("-r"),
            hidden: stage.flag("-a") || find_pattern.as_deref().is_some_and(|s| s.starts_with('.')),
            exclude: Vec::new(),
            roots: paths.into_iter(),
            frames: Vec::new(),
            descend: None,
            run, ordinal: 0, done: false,
        })
    }

    fn push_frame(&mut self, mut entries: Vec<EntryV1>, depth: u64, roots: bool) {
        if !roots && !self.hidden {
            entries.retain(|e| !e.path.display_name.starts_with('.'));
        }
        let name = |a: &EntryV1, b: &EntryV1| a.path.path.as_os_str().cmp(b.path.path.as_os_str());
        match self.order {
            Order::Name => entries.sort_by(name),
            Order::Modified => entries.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| name(a, b))),
            Order::Unsorted => {}
        }
        if self.reverse { entries.reverse(); }
        self.frames.push(Frame { entries: entries.into_iter(), depth, roots });
    }

    fn root(&self, path: &PathRef) -> Result<EntryV1, String> {
        self.fs.validate(path, false).map_err(fs_error)?;
        self.fs.stat(&path.path).map_err(fs_error)
    }

    fn next_entry(&mut self, cancel: &AtomicBool) -> Result<Option<(EntryV1, u64)>, String> {
        loop {
            if cancel.load(Ordering::Acquire) { return Err("cancelled".into()) }
            if let Some((path, depth)) = self.descend.take() {
                self.fs.validate(&path, false).map_err(fs_error)?;
                let need_meta = !matches!(self.mode, Mode::Search { .. });
                let entries = self.fs.list_dir(&path.path, need_meta, cancel).map_err(fs_error)?;
                self.push_frame(entries, depth, false);
                continue;
            }
            let (entry, depth, root) = if let Some(frame) = self.frames.last_mut() {
                let Some(entry) = frame.entries.next() else {
                    self.frames.pop();
                    continue;
                };
                (entry, frame.depth, frame.roots)
            } else if matches!(self.mode, Mode::List) && self.roots.len() > 1 {
                // ls orders explicit arguments too. Other walks preserve argv order.
                let mut entries = Vec::new();
                while let Some(path) = self.roots.next() {
                    if cancel.load(Ordering::Acquire) { return Err("cancelled".into()) }
                    entries.push(self.root(&path)?);
                }
                self.push_frame(entries, 0, true);
                continue;
            } else if let Some(path) = self.roots.next() {
                (self.root(&path)?, 0, true)
            } else {
                return Ok(None);
            };

            if entry.kind == "dir" {
                match self.mode {
                    Mode::List if root => {
                        self.descend = Some((entry.path, 0));
                        continue;
                    }
                    Mode::Search { recursive: false } => return Err("grep needs -r for a directory".into()),
                    Mode::Search { recursive: true } => {
                        self.descend = Some((entry.path, depth + 1));
                        continue;
                    }
                    Mode::Find(_) | Mode::Tree => self.descend = Some((entry.path.clone(), depth + 1)),
                    Mode::List | Mode::Stat => {}
                }
            }
            match &self.mode {
                Mode::Search { .. } if entry.kind != "file" => continue,
                Mode::Find(Some(pattern)) if !pattern.matches(entry.path.path.file_name().unwrap_or_default()) => continue,
                _ => return Ok(Some((entry, depth))),
            }
        }
    }

    /// Recursive searches must never read their own stdout or diagnostics,
    /// even when the directory contains a second name for the same file.
    pub(crate) fn exclude(&mut self, writers: Vec<PathRef>) {
        self.exclude = writers;
    }

    pub(crate) fn next_file(&mut self, cancel: &AtomicBool) -> Result<Option<PathRef>, String> {
        while let Some((entry, _)) = self.next_entry(cancel)? {
            self.fs.validate(&entry.path, false).map_err(fs_error)?;
            if self.exclude.iter().any(|w| self.fs.same_file(&w.path, &entry.path.path)) { continue }
            return Ok(Some(entry.path));
        }
        Ok(None)
    }

    pub(crate) fn next_batch(&mut self, cancel: &AtomicBool) -> Result<Option<MshValue>, String> {
        if self.done { return Ok(None) }
        let mut batch = TableBatch::new(COLUMNS);
        while batch.rows.len() < PAGE_ROWS {
            let Some((entry, depth)) = self.next_entry(cancel)? else {
                self.done = true;
                break;
            };
            let id = RowId { origin: self.run, ordinal: self.ordinal };
            self.ordinal += 1;
            batch.rows.push(entry_row(entry, id, depth));
            if self.descend.is_some() { break }
        }
        if batch.rows.is_empty() && self.ordinal != 0 { return Ok(None) }
        Ok(Some(MshValue::Table(Arc::new(batch))))
    }
}

fn entry_row(entry: EntryV1, id: RowId, depth: u64) -> Row {
    use MshValue::*;
    let path = entry.path;
    let name = MshValue::text(path.display_name.as_str());
    let quarantined = Bool(path.quarantined);
    let read_only = Bool(path.read_only);
    let link = entry.link_target.map_or(Null, |target| match target.to_str() {
        Some(text) => MshValue::text(text),
        None => Bytes(target.as_os_str().as_encoded_bytes().into()),
    });
    Row { id, values: vec![
        Path(path), name, MshValue::text(entry.kind), entry.size.map_or(Null, U64),
        entry.modified.map_or(Null, I64), entry.mode.map_or(Null, |v| U64(v.into())),
        link, quarantined, read_only, U64(depth),
    ] }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{command, BlockId, MockFsProvider, Span};
    use std::path::PathBuf;

    fn walk(fs: Arc<MockFsProvider>, input: &str, paths: &[&str], pattern: Option<&str>) -> Walk {
        let mut args = input.split_whitespace();
        let stage = Stage {
            span: Span::default(), spec: command(args.next().unwrap()).unwrap(),
            flags: args.map(String::from).collect(), count: None, args: vec![], redirects: vec![],
        };
        let paths = paths.iter().map(|p| fs.path_ref(Path::new(p)).unwrap()).collect();
        let run = RunId { block: BlockId { session: 1, serial: 2 }, gen: 1 };
        Walk::new(fs, &stage, paths, Path::new("/"), pattern.map(String::from), run).unwrap()
    }

    fn rows(mut walk: Walk) -> Vec<(String, u64)> {
        let mut items = Vec::new();
        while let Some(value) = walk.next_batch(&AtomicBool::new(false)).unwrap() {
            let MshValue::Table(batch) = value else { panic!("expected entry rows") };
            for row in &batch.rows {
                assert_eq!(row.id, RowId { origin: walk.run, ordinal: items.len() as u64 });
                let record = batch.record(row);
                let MshValue::Path(path) = record.field("path").unwrap() else { panic!("lost path") };
                if record.field("kind").unwrap() == MshValue::text("dir") {
                    assert_eq!(record.field("size").unwrap(), MshValue::Null);
                }
                let MshValue::U64(depth) = record.field("depth").unwrap() else { panic!("lost depth") };
                items.push((path.display_name, depth));
            }
        }
        items
    }

    #[test]
    fn ls_flags_and_explicit_files() {
        let fs = Arc::new(MockFsProvider::new());
        for path in ["a", "z", ".hide", "b"] { fs.add_file(path, b"x"); }
        let names = |cmd, paths| rows(walk(fs.clone(), cmd, paths, None)).into_iter().map(|x| x.0).collect::<Vec<_>>();
        assert_eq!(names("ls", &[]), ["a", "b", "z"]);
        assert_eq!(names("ls -t -a -l", &[]), ["b", ".hide", "z", "a"]);
        assert_eq!(names("ls -t -r", &[]), ["a", "z", "b"]);
        assert_eq!(names("ls -t -U", &[]), ["a", "b", "z"]);
        assert_eq!(names("ls --grid", &["/.hide"]), [".hide"]);
        assert_eq!(names("ls -t", &["/a", "/z", "/b"]), ["b", "z", "a"]);
    }

    #[test]
    fn tree_defers_descent_and_find_preserves_depth_and_row_identity() {
        let fs = Arc::new(MockFsProvider::new());
        fs.add_file("/src/a.txt", b"first");
        let mut tree = walk(fs.clone(), "tree", &["/src"], None);
        let cancel = AtomicBool::new(false);
        let Some(MshValue::Table(root)) = tree.next_batch(&cancel).unwrap() else { panic!("expected root") };
        assert_eq!(root.rows.len(), 1);
        assert_eq!(root.record(&root.rows[0]).field("depth").unwrap(), MshValue::U64(0));
        fs.add_file("/src/sub/new.txt", b"second");
        fs.add_file("/src/sub/other.rs", b"skip");
        let Some(MshValue::Table(children)) = tree.next_batch(&cancel).unwrap() else { panic!("expected children") };
        assert_eq!(children.rows.len(), 2);
        assert_eq!(children.rows[0].id.ordinal, 1);
        cancel.store(true, Ordering::Release);
        assert!(tree.next_batch(&cancel).is_err());
        assert_eq!(rows(walk(fs.clone(), "stat", &["/src"], None)), vec![("src".into(), 0)]);
        assert_eq!(rows(walk(fs, "find", &["/src"], Some("*.txt"))),
            vec![("a.txt".into(), 1), ("new.txt".into(), 2)]);
    }

    #[test]
    fn page_boundaries_empty_schema_and_file_search() {
        let fs = Arc::new(MockFsProvider::new());
        let cancel = AtomicBool::new(false);
        let mut empty = walk(fs.clone(), "ls", &[], None);
        let Some(MshValue::Table(table)) = empty.next_batch(&cancel).unwrap() else { panic!("missing schema") };
        assert!(table.rows.is_empty());
        assert!(table.column("path").is_ok());
        assert!(empty.next_batch(&cancel).unwrap().is_none());
        for n in 0..=PAGE_ROWS { fs.add_file(format!("d/{n:04}"), b"line"); }
        assert_eq!(rows(walk(fs.clone(), "ls", &["/d"], None)).len(), PAGE_ROWS + 1);
        for (command, roots) in [("grep", &[][..]), ("grep -r", &["/d"][..]), ("rg", &["/d"][..])] {
            let mut search = walk(fs.clone(), command, roots, None);
            assert_eq!(search.next_file(&cancel).unwrap().unwrap().path, PathBuf::from("/d/0000"));
        }
        assert!(walk(fs, "grep", &["/d"], None).next_file(&cancel).is_err());
    }

    #[test]
    fn recursive_search_skips_redirects_and_staged_files() {
        let fs = Arc::new(MockFsProvider::new());
        for path in ["out", "sub/err", "sub/.msh-temp", "sub/data"] { fs.add_file(path, b"x"); }
        let mut search = walk(fs.clone(), "grep -r", &[], None);
        search.exclude(["/out", "/sub/err"].iter().map(|p| fs.path_ref(Path::new(p)).unwrap()).collect());
        let cancel = AtomicBool::new(false);
        assert_eq!(search.next_file(&cancel).unwrap().unwrap().path, PathBuf::from("/sub/data"));
        assert!(search.next_file(&cancel).unwrap().is_none());
    }
}
