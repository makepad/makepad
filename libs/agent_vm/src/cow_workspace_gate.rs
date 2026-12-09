//! All host mutations made by an approved diff go through this module.
use super::*;
use makepad_os_arm64_softvm::{dev::cow_fs::ROOT_INO, OverlayDiffEntry};
use makepad_os_arm64_softvm_accel::{ReadOnlyVfs, VfsKind};
use std::io::{Seek, SeekFrom, Write};

pub(super) const NATIVE_MODES: bool = cfg!(all(unix, not(makepad_os)));

pub(super) enum Review<'a> {
    Sandbox(&'a DiffEntry, bool),
    Overlay(&'a OverlayApplyEntry),
}

impl Review<'_> {
    fn path(&self) -> &Path {
        match self { Self::Sandbox(e, _) => &e.path, Self::Overlay(e) => e.path() }
    }

    fn exec_approved(&self) -> bool {
        match self { Self::Sandbox(_, approved) => *approved, Self::Overlay(e) => e.exec_approved }
    }
}

pub(super) enum Source<'a> {
    Sandbox(&'a DiskRoots),
    Overlay {
        vfs: &'a mut dyn ReadOnlyVfs,
        live: std::result::Result<BTreeMap<PathBuf, Vec<OverlayDiffEntry>>, i32>,
    },
}

pub(super) enum Expected {
    Absent,
    Disk(Fingerprint),
    File(Fingerprint, Option<u32>),
    Directory(Option<u32>),
    Link(PathBuf),
}

pub(super) enum Action {
    Delete,
    File { mode: Option<u32>, size: u64, digest: Fingerprint, disk: bool },
    Directory(u32),
    Mode(u32),
    Link(PathBuf),
}

pub(super) struct Change {
    pub base: Expected,
    pub action: Action,
}

impl Change {
    pub(super) fn risk(&self, path: &Path) -> ApplyRisk {
        use paths::LeafKind;
        let base_mode = match self.base {
            Expected::File(_, mode) | Expected::Directory(mode) => mode.unwrap_or(0),
            _ => 0,
        };
        let (kind, mode) = match &self.action {
            Action::Link(_) => (LeafKind::Symlink, 0),
            Action::Directory(mode) => (LeafKind::Directory, *mode),
            Action::Mode(mode) if matches!(self.base, Expected::Directory(_)) => (LeafKind::Directory, *mode),
            Action::Mode(mode) => (LeafKind::File, *mode),
            Action::File { mode, .. } => (LeafKind::File, mode.unwrap_or(0)),
            Action::Delete => (LeafKind::File, 0),
        };
        paths::classify_leaf_risk(path, base_mode | mode, kind)
    }
}

type Result<T> = std::result::Result<T, String>;
fn msg(e: impl fmt::Display) -> String { e.to_string() }
const HOST_CHANGED: &str = "the host file changed since the review";
const SOURCE_CHANGED: &str = "the sandbox file changed since the review";

fn parts(rel: &Path) -> (&Path, &std::ffi::OsStr) {
    (rel.parent().unwrap_or(Path::new("")), rel.file_name().unwrap_or(".".as_ref()))
}

fn check_mode(file: &File, expected: Option<u32>) -> Result<bool> {
    let mode = mode_of(&file.metadata().map_err(msg)?);
    Ok(expected.zip(mode).is_none_or(|(a, b)| a == b))
}

impl Expected {
    /// Returns the checked descriptor, so chmod uses the exact object checked.
    fn verify(&self, path: &Path) -> Result<Option<File>> {
        let metadata = match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && matches!(self, Self::Absent) => return Ok(None),
            other => other.map_err(|e| format!("{HOST_CHANGED}: {e}"))?,
        };
        match self {
            Self::Directory(mode) if metadata.is_dir() => {
                let dir = Directory::open(path).map_err(msg)?;
                if check_mode(dir.file(), *mode)? {
                    return dir.file().try_clone().map(Some).map_err(msg);
                }
            }
            Self::Link(expected) if metadata.is_symlink() => {
                if fs::read_link(path).map_err(msg)? == *expected { return Ok(None); }
            }
            Self::Disk(expected) if metadata.is_symlink() => {
                if link_digest(&fs::read_link(path).map_err(msg)?) == *expected { return Ok(None); }
            }
            Self::Disk(expected) | Self::File(expected, _) if metadata.is_file() => {
                let mut file = open_regular(path).map_err(msg)?;
                let legacy = matches!(self, Self::Disk(_)).then_some(mode_of(&file.metadata().map_err(msg)?));
                if !matches!(self, Self::File(_, mode) if !check_mode(&file, *mode)?) &&
                    file_digest(&mut file, legacy).map_err(msg)? == *expected {
                    return Ok(Some(file));
                }
            }
            _ => {}
        }
        Err(HOST_CHANGED.into())
    }
}

impl Source<'_> {
    fn change(&self, review: &Review<'_>) -> Result<Change> {
        match (self, review) {
            (Self::Sandbox(root), Review::Sandbox(e, _)) => disk_change(root, e),
            (Self::Overlay { live, .. }, Review::Overlay(e)) => {
                let current = live.as_ref().map_err(|errno| format!("cannot verify current overlay/base (errno {errno})"))?;
                if !current.get(e.path()).is_some_and(|entries| entries.contains(&e.entry)) {
                    return Err("overlay entry changed since the review".into());
                }
                Ok(overlay::change(&e.entry))
            }
            _ => Err("review source mismatch".into()),
        }
    }

    fn copy_body(&mut self, rel: &Path, size: u64, out: &mut File) -> Result<()> {
        let copied = match self {
            Self::Sandbox(tree) => {
                let (parent, name) = parts(rel);
                let dir = tree.tree.walk(parent, false).map_err(msg)?;
                let file = open_regular(&dir.path.join(name)).map_err(msg)?;
                io::copy(&mut file.take(size.saturating_add(1)), out).map_err(msg)?
            }
            Self::Overlay { vfs, .. } => {
                let mut ino = ROOT_INO;
                for comp in rel.iter() {
                    let meta = vfs.lookup(ino, comp.to_str().ok_or("invalid path component")?).map_err(msg)?;
                    if meta.kind == VfsKind::Symlink { return Err("overlay ancestor is a symlink".into()); }
                    ino = meta.ino;
                }
                let mut buf = vec![0; 64 * 1024];
                let mut offset = 0;
                while offset < size {
                    let len = (size - offset).min(buf.len() as u64) as usize;
                    let count = vfs.read_at(ino, offset, &mut buf[..len]).map_err(msg)?;
                    if count == 0 || count > len { return Err("invalid overlay read".into()); }
                    out.write_all(&buf[..count]).map_err(msg)?;
                    offset += count as u64;
                }
                offset
            }
        };
        if copied != size { return Err(SOURCE_CHANGED.into()); }
        Ok(())
    }
}

fn disk_change(roots: &DiskRoots, entry: &DiffEntry) -> Result<Change> {
    let (parent, name) = parts(&entry.path);
    let meta = roots.tree.walk(parent, false).and_then(|dir| {
        let at = dir.path.join(name);
        let meta = fs::symlink_metadata(&at)?;
        let link = if meta.is_symlink() { Some(fs::read_link(&at)?) } else { None };
        Ok((meta, link))
    });
    let base = match (entry.kind, entry.original) {
        (DiffKind::Added, None) => Expected::Absent,
        (DiffKind::Modified, Some(digest)) => Expected::Disk(digest),
        (DiffKind::Deleted, Some(digest)) => {
            let deletions = roots.deletions.lock().unwrap_or_else(|e| e.into_inner());
            let deletion = deletions.get(&(entry.path.clone(), digest)).ok_or("obsolete deletion review")?;
            Expected::Disk(deletion.file_digest)
        }
        _ => return Err("inconsistent reviewed host fingerprint".into()),
    };
    let action = match (entry.kind, entry.sandbox) {
        (DiffKind::Deleted, None) => {
            match meta {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Action::Delete,
                Err(e) => return Err(msg(e)),
                Ok(_) => return Err("the sandbox has the file again since the review".into()),
            }
        }
        (DiffKind::Added | DiffKind::Modified, Some(digest)) => {
            let (meta, link) = meta.map_err(msg)?;
            if let Some(target) = link {
                if link_digest(&target) != digest { return Err(SOURCE_CHANGED.into()); }
                Action::Link(target)
            } else if meta.is_file() {
                Action::File { mode: mode_of(&meta), size: meta.len(), digest, disk: true }
            } else {
                return Err("not a regular file or symlink".into());
            }
        }
        _ => return Err("inconsistent reviewed sandbox fingerprint".into()),
    };
    Ok(Change { base, action })
}

struct Row<'a> {
    review: Review<'a>,
    change: Change,
    // Preserve overlay reads that still depend on a base file that the
    // batch will unlink or replace (such as a rename of an untouched file).
    body: Option<Temporary>,
}

impl Row<'_> {
    fn order(&self) -> (u8, usize, &Path) {
        let path = self.review.path();
        let depth = path.components().count();
        match self.change.action {
            Action::Delete => (0, usize::MAX - depth, path),
            Action::Link(_) => (2, depth, path),
            _ => (1, depth, path),
        }
    }
}

pub(super) fn apply<'a>(
    root: &Directory, mut source: Source<'_>, requests: impl Iterator<Item = Review<'a>>, excludes: &[String], native_modes: bool,
) -> std::result::Result<ApplyReport, WorkspaceError> {
    let mut report = ApplyReport::default();
    let mut batch = Vec::new();
    let mut counts = BTreeMap::new();
    for review in requests {
        let root_mode = matches!(&review, Review::Overlay(e) if
            matches!(e.entry, OverlayDiffEntry::ModeChanged { sha256, .. } if sha256 == [0; 32]));
        let key = paths::path_key(review.path(), excludes, root_mode);
        // POSIX guest backslashes are invalid even on a Windows host. If
        // they alias another entry there, neither entry may be installed.
        if matches!(&review, Review::Overlay(e) if overlay::guest_path(&e.entry).contains('\\')) {
            if let Ok(key) = key { *counts.entry(key).or_insert(0usize) += 1; }
            report.skipped.push((review.path().to_owned(), "invalid guest path component".into()));
            continue;
        }
        match key {
            Ok(key) => {
                *counts.entry(key.clone()).or_insert(0usize) += 1;
                batch.push((review, key));
            }
            Err(why) => report.skipped.push((review.path().to_owned(), why)),
        }
    }
    let mut rows = Vec::new();
    for (review, key) in batch {
        let rel = review.path();
        let result = if counts[&key] != 1 {
            Err("colliding paths in the approved batch".into())
        } else {
            // Validate existing host parents before inspecting the guest source.
            match root.walk(parts(rel).0, false) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(msg(e)),
                _ => source.change(&review),
            }
        };
        match result {
            Ok(change) => rows.push(Row { review, change, body: None }),
            Err(why) => report.skipped.push((rel.to_owned(), why)),
        }
    }
    let changing_bodies: BTreeSet<_> = rows.iter().filter_map(|row| match row.change.base {
        Expected::File(sha, _) if !matches!(row.change.action, Action::Mode(_)) => Some(sha),
        _ => None,
    }).collect();
    rows.retain_mut(|row| {
        if let Action::File { size, digest, disk: false, .. } = row.change.action {
            if changing_bodies.contains(&digest) {
                let saved = Temporary::file(&root).and_then(|(tmp, mut file)| {
                    source.copy_body(row.review.path(), size, &mut file)?;
                    Ok(tmp)
                });
                match saved {
                    Ok(tmp) => row.body = Some(tmp),
                    Err(why) => { report.skipped.push((row.review.path().to_owned(), why)); return false; }
                }
            }
        }
        true
    });
    rows.sort_by(|a, b| a.order().cmp(&b.order()));
    let links = rows.split_off(rows.partition_point(|row| !matches!(row.change.action, Action::Link(_))));
    // Finish ordinary children and their directory modes before installing links.
    for batch in [rows, links] {
        let mut directory_modes = Vec::new();
        for row in batch {
            let rel = row.review.path().to_owned();
            match apply_one(root, &mut source, &row, native_modes, &mut directory_modes) {
                Ok(outcome) => {
                    if outcome.mode == Some(true) { report.mode_applied.push(rel.clone()); }
                    if outcome.mode == Some(false) { report.mode_skipped.push(rel.clone()); }
                    if outcome.changed { report.applied.push(rel); }
                }
                Err(why) => report.skipped.push((rel, why)),
            }
        }
        directory_modes.sort_by_cached_key(|d| std::cmp::Reverse(d.path.components().count()));
        for dir in directory_modes {
            match dir.apply(root, native_modes) {
                Ok(true) => {
                    if !dir.created { report.applied.push(dir.path.clone()); }
                    report.mode_applied.push(dir.path);
                }
                Ok(false) => report.mode_skipped.push(dir.path),
                Err(why) => report.skipped.push((dir.path, why)),
            }
        }
    }
    Ok(report)
}

struct DirectoryMode {
    path: PathBuf,
    checked: fs::Metadata,
    mode: u32,
    created: bool,
}

impl DirectoryMode {
    fn apply(&self, root: &Directory, native_modes: bool) -> Result<bool> {
        let dir = root.walk(&self.path, false).map_err(msg)?;
        let now = dir.file().metadata().map_err(msg)?;
        if !paths::same_object(&self.checked, &now) || mode_of(&self.checked) != mode_of(&now) {
            return Err(HOST_CHANGED.into());
        }
        set_mode(dir.file(), self.mode, native_modes)
    }
}

fn require_approval(approved: bool, risk: ApplyRisk) -> Result<()> {
    if !approved && risk == ApplyRisk::ExecutesOnHost {
        return Err("ExecutesOnHost requires explicit per-file approval".into());
    }
    Ok(())
}

struct Outcome { changed: bool, mode: Option<bool> }

fn apply_one(root: &Directory, source: &mut Source<'_>, row: &Row<'_>, native_modes: bool,
    directory_modes: &mut Vec<DirectoryMode>) -> Result<Outcome> {
    let (action, base) = (&row.change.action, &row.change.base);
    let rel = row.review.path();
    let (parent, name) = parts(rel);
    require_approval(row.review.exec_approved(), row.change.risk(rel))?;
    // Only the old disk-copy format implicitly creates parent directories.
    // The overlay has individual directory entries which also need review.
    let create = matches!(source, Source::Sandbox(_)) && matches!(base, Expected::Absent);
    let dir = root.walk(parent, create).map_err(msg)?;
    let at = dir.path.join(name);
    let checked = base.verify(&at)?;
    let check_old_mode = |file: Option<&File>| -> Result<()> {
        if let Some(meta) = file.map(File::metadata).transpose().map_err(msg)? {
            if meta.is_file() { require_approval(row.review.exec_approved(), classify_apply_risk(rel, mode_of(&meta)))?; }
        }
        Ok(())
    };
    check_old_mode(checked.as_ref())?;
    let mut outcome = Outcome { changed: true, mode: None };
    match action {
        Action::Delete => {
            if let Review::Sandbox(entry, _) = row.review { source.change(&Review::Sandbox(entry, false))?; }
            check_old_mode(base.verify(&at)?.as_ref())?;
            if matches!(base, Expected::Directory(_)) { fs::remove_dir(&at).map_err(msg)?; }
            else { fs::remove_file(&at).map_err(msg)?; }
            if let (Source::Sandbox(roots), Review::Sandbox(entry, _)) = (source, &row.review) {
                let parents = {
                    let dels = roots.deletions.lock().unwrap_or_else(|e| e.into_inner());
                    dels.get(&(entry.path.clone(), entry.original.unwrap())).map(|d| d.parents.clone())
                };
                if let Some(parents) = parents { prune_empty(root, &roots.tree, &parents); }
            }
        }
        Action::File { mode, size, digest, disk } => {
            let (mut staged, mut file) = Temporary::file(&dir)?;
            if let Some(tmp) = &row.body {
                io::copy(&mut open_regular(&tmp.path).map_err(msg)?, &mut file).map_err(msg)?;
            } else {
                source.copy_body(rel, *size, &mut file)?;
            }
            file.seek(SeekFrom::Start(0)).map_err(msg)?;
            if file_digest(&mut file, disk.then_some(*mode)).map_err(msg)? != *digest {
                return Err(SOURCE_CHANGED.into());
            }
            staged.verify()?;
            if let Some(mode) = mode { outcome.mode = Some(set_mode(&file, *mode, native_modes)?); }
            check_old_mode(base.verify(&at)?.as_ref())?;
            staged.install(&at)?;
        }
        Action::Link(target) => {
            let mut staged = Temporary::link(&dir, target)?;
            check_old_mode(base.verify(&at)?.as_ref())?;
            if fs::read_link(&staged.path).map_err(msg)? != *target { return Err("staged link changed".into()); }
            staged.install(&at)?;
        }
        Action::Directory(mode) => {
            #[cfg(all(unix, not(makepad_os)))]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(0o700).create(&at).map_err(msg)?;
            }
            #[cfg(any(not(unix), makepad_os))]
            fs::create_dir(&at).map_err(msg)?;
            let child = Directory::open(&at).map_err(msg)?;
            directory_modes.push(DirectoryMode { path: rel.to_owned(), checked: child.file().metadata().map_err(msg)?,
                mode: *mode, created: true });
        }
        Action::Mode(mode) => {
            let file = checked.ok_or(HOST_CHANGED)?;
            let meta = file.metadata().map_err(msg)?;
            if meta.is_dir() {
                directory_modes.push(DirectoryMode { path: rel.to_owned(), checked: meta, mode: *mode, created: false });
                return Ok(Outcome { changed: false, mode: None });
            }
            #[cfg(all(unix, not(makepad_os)))]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.is_file() && meta.nlink() != 1 {
                    return Err("refusing to chmod a multiply linked host file".into());
                }
            }
            let applied = set_mode(&file, *mode, native_modes)?;
            outcome = Outcome { changed: applied, mode: Some(applied) };
        }
    }
    Ok(outcome)
}

fn set_mode(file: &File, mode: u32, native_modes: bool) -> Result<bool> {
    #[cfg(all(unix, not(makepad_os)))]
    if native_modes {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(mode & 0o777)).map_err(msg)?;
        return Ok(true);
    }
    let _ = (file, mode, native_modes);
    Ok(false)
}

fn prune_empty(root: &Directory, sandbox: &Directory, parents: &[(PathBuf, fs::Metadata)]) {
    for (rel, reviewed) in parents {
        let (parent, name) = parts(rel);
        let absent = sandbox.walk(parent, false).and_then(|dir| fs::symlink_metadata(dir.path.join(name)));
        if !matches!(absent, Err(e) if e.kind() == io::ErrorKind::NotFound) { break; }
        let Ok(dir) = root.walk(parent, false) else { break };
        let at = dir.path.join(name);
        if !fs::symlink_metadata(&at).is_ok_and(|now| paths::same_object(&now, reviewed)) { break; }
        if fs::remove_dir(at).is_err() { break; }
    }
}

struct Temporary { path: PathBuf, identity: Option<fs::Metadata> }

impl Temporary {
    fn path(dir: &Directory) -> PathBuf {
        let serial = SANDBOX_SERIAL.fetch_add(1, Ordering::Relaxed);
        dir.path.join(format!(".agent-vm-apply-{}-{serial}.tmp", std::process::id()))
    }
    fn file(dir: &Directory) -> Result<(Self, File)> {
        let mut options = File::options();
        options.create_new(true).read(true).write(true);
        #[cfg(all(unix, not(makepad_os)))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        loop {
            let path = Self::path(dir);
            match options.open(&path) {
                Ok(f) => {
                    let identity = Some(f.metadata().map_err(msg)?);
                    return Ok((Self { path, identity }, f));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(msg(e)),
            }
        }
    }
    fn link(dir: &Directory, target: &Path) -> Result<Self> {
        #[cfg(all(unix, not(makepad_os)))]
        loop {
            let path = Self::path(dir);
            match std::os::unix::fs::symlink(target, &path) {
                Ok(()) => {
                    let identity = Some(fs::symlink_metadata(&path).map_err(msg)?);
                    return Ok(Self { path, identity });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(msg(e)),
            }
        }
        #[cfg(any(not(unix), makepad_os))]
        { let _ = (dir, target); Err("symbolic link creation unsupported on this host".into()) }
    }
    fn verify(&self) -> Result<()> {
        let now = fs::symlink_metadata(&self.path).map_err(msg)?;
        if !self.identity.as_ref().is_some_and(|id| paths::same_object(id, &now)) {
            return Err("staging path was replaced".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if now.nlink() != 1 { return Err("staging file acquired another link".into()); }
        }
        Ok(())
    }
    fn install(&mut self, target: &Path) -> Result<()> {
        self.verify()?;
        fs::rename(&self.path, target).map_err(msg)?;
        self.identity = None;
        Ok(())
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if let Some(id) = &self.identity {
            if fs::symlink_metadata(&self.path).is_ok_and(|m| paths::same_object(id, &m)) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

#[cfg(all(test, unix))]
pub(super) fn verify_staging_checks(root: &Path) {
    let dir = Directory::pin(root).unwrap();
    let dest = dir.path.join("installed");
    let (mut staged, mut file) = Temporary::file(&dir).unwrap();
    file.write_all(b"reviewed").unwrap();
    fs::hard_link(&staged.path, dir.path.join("second")).unwrap();
    assert!(staged.install(&dest).unwrap_err().contains("another link"));
    fs::remove_file(dir.path.join("second")).unwrap();
    fs::rename(&staged.path, dir.path.join("moved")).unwrap();
    fs::write(&staged.path, b"substitute").unwrap();
    assert!(staged.install(&dest).unwrap_err().contains("replaced"));
    let other = staged.path.clone();
    drop(staged);
    assert_eq!(fs::read(other).unwrap(), b"substitute");
    assert!(!dest.exists());
}
