//! The sanitized virtual `.git/` (Plan §0 worktree ruling, §3.4).
//!
//! The guest never sees the host's `.git` as it is: no second host mount, no
//! host path, nothing that runs on its own, no other branch. In place of
//! `<workspace>/.git` the scan projects exactly this, the same for a plain
//! `.git` directory and for a linked worktree's `.git` file:
//!
//! | projected                     | from                                          |
//! |-------------------------------|-----------------------------------------------|
//! | `HEAD`                        | the git dir, validated and rewritten          |
//! | `index`                       | the git dir, parsed and sanitized (`git_index`) |
//! | `sharedindex.<oid>`           | the git dir: only the one `index` links to, sanitized |
//! | `refs/heads/<current branch>` | the common dir, only the branch `HEAD` names   |
//! | `refs/tags/**`                | the common dir                                |
//! | `packed-refs`                 | the common dir, filtered (below)              |
//! | `shallow`                     | the common dir, if it holds object ids only    |
//! | `objects/**`                  | the common dir, minus `objects/info/{alternates,http-alternates}` |
//! | `config`                      | synthesized (below)                           |
//! | `hooks/`                      | an empty directory                            |
//!
//! Everything else stays out: other branches, `refs/remotes/`, `refs/stash`,
//! per-worktree refs (`refs/bisect/`, ...), `logs/` (reflogs quote clone
//! URLs), `FETCH_HEAD`, `worktrees/`, a worktree's `gitdir`/`commondir` (host
//! paths), `modules/`, `info/` and `reftable/`. A reftable
//! repository (no loose refs to pick from) is not projected at all. No
//! symlink below the git directories is projected.
//!
//! `HEAD` must be an object id or `ref: refs/heads/<branch>` with a branch
//! name git itself accepts; anything else projects nothing. `packed-refs`
//! keeps its `#` header, the current branch, `refs/tags/**` and the peeled
//! `^<oid>` lines after kept refs; it is read a line at a time into a fixed
//! buffer (a longer line is dropped unkept) and is left out when what it
//! keeps passes [`PACKED_REFS_MAX`]. These, `shallow`, the index and its
//! shared index are read during the scan and served as synthesized bytes;
//! every other projected file is a lazy host file like any base file:
//! nothing under `objects/` or `refs/` is read by the scan.
//!
//! The synthesized `config` has no remote, credential, URL rewrite, include,
//! hook path, filter, alias or any other host setting: only `[core]` with
//! `repositoryformatversion`, `filemode`, `bare = false`, `untrackedCache`
//! and `fsmonitor = false`. The host config is read for one thing, the
//! object format, so a SHA-256 repository still opens in the guest.
//!
//! A `.git` file is followed only to a linked worktree's admin directory
//! whose `gitdir` file points back at this workspace's `.git` (git writes it
//! absolute or relative to the admin directory) and whose `commondir` leads
//! to the repository holding it (`<common>/worktrees/<name>`): a planted
//! `.git` file cannot project another repository on the host. A symlinked
//! `.git` is never followed. Every metadata file is opened as a regular file
//! inside a directory handle (on Linux through `/proc/self/fd`) opened
//! without following symlinks, which must be the directory the scan
//! recorded.
use crate::git_index::{self, INDEX_MAX};
use crate::host_base_fs::{join_rel, mtime_of, GitProjection, Pending, Scan};
use crate::host_content::{anchored, dir_id, open_dir_nofollow, open_nofollow, BodySource, DirId, FileId};
use makepad_os_arm64_softvm::dev::cow_fs::valid_name;
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The largest `.git` pointer, `commondir`, `gitdir` or `HEAD` file read.
const POINTER_MAX: u64 = 4096;
/// The largest host `config` read for its object format, and `shallow`.
const CONFIG_MAX: u64 = 1 << 20;
/// The most `packed-refs` keeps; past it, `packed-refs` is left out.
pub(crate) const PACKED_REFS_MAX: usize = 4 << 20;
/// The longest `packed-refs` line looked at; a longer one is not kept.
const PACKED_LINE_MAX: usize = 4096;

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// A git metadata file opened through its pinned directory: `dir` opened as
/// a directory without following a symlink (the directory the scan recorded,
/// when it did), `name` inside it ([`anchored`]) without following a
/// symlink, a regular file that is the very entry its `lstat` found, while
/// the directory is still at its path.
struct Pinned {
    dir: PathBuf,
    id: DirId,
    _pin: Arc<File>,
    file: File,
    meta: Metadata,
}

/// A git directory to read from: its path, the identity the scan recorded
/// for it, and the handle the scan holds on it ([`Scan::held`]), which is
/// then used instead of opening the path.
struct GitDir {
    path: PathBuf,
    id: Option<DirId>,
    pin: Option<Arc<File>>,
}

impl GitDir {
    fn at(path: &Path, id: Option<DirId>) -> GitDir {
        GitDir { path: path.to_path_buf(), id, pin: None }
    }

    /// The directory's handle: the one the scan holds, or its path opened as
    /// a directory without following a symlink; either way the directory
    /// the scan recorded, when it did.
    fn open(&self) -> io::Result<(Arc<File>, DirId)> {
        let pin = self.pin.clone().map_or_else(|| open_dir_nofollow(&self.path).map(Arc::new), Ok)?;
        let id = dir_id(&pin.metadata()?);
        if self.id.is_some_and(|expect| expect != id) {
            return Err(invalid("git directory moved"));
        }
        Ok((pin, id))
    }
}

impl Pinned {
    fn open(dir: &GitDir, name: &str) -> io::Result<Pinned> {
        let (pin, id) = dir.open()?;
        let dir = dir.path.as_path();
        let at = anchored(&pin, dir).join(name);
        let found = fs::symlink_metadata(&at)?;
        let file = open_nofollow(&at)?;
        let meta = file.metadata()?;
        if !meta.is_file() || FileId::of(&meta) != FileId::of(&found) {
            return Err(invalid("git metadata is not the regular file found"));
        }
        let pinned = Pinned { dir: dir.to_path_buf(), id, _pin: pin, file, meta };
        pinned.still_there()?;
        Ok(pinned)
    }

    /// The directory's path still names the directory the file came from.
    fn still_there(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.dir) {
            Ok(meta) if dir_id(&meta) == self.id => Ok(()),
            _ => Err(invalid("git directory moved")),
        }
    }
}

/// Reads the git metadata file `dir/name` (see [`Pinned`]) whole, at most
/// `max` bytes, and counts the bytes; also gives the directory's identity.
fn read_bytes(dir: &GitDir, name: &str, max: u64, counter: &mut u64) -> io::Result<(Vec<u8>, Metadata, DirId)> {
    let pinned = Pinned::open(dir, name)?;
    let bytes = read_capped(&pinned.file, pinned.meta.len(), max, counter)?;
    pinned.still_there()?;
    Ok((bytes, pinned.meta, pinned.id))
}

/// All of the open `file` (`len` bytes when it was opened), counted in
/// `counter`; an error when it is larger than `max`.
fn read_capped(file: &File, len: u64, max: u64, counter: &mut u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if len <= max {
        file.take(max + 1).read_to_end(&mut bytes)?;
    }
    *counter += bytes.len() as u64;
    if len > max || bytes.len() as u64 > max {
        return Err(invalid("git metadata file too large"));
    }
    Ok(bytes)
}

/// [`read_bytes`] for a UTF-8 file.
fn read_small(dir: &GitDir, name: &str, max: u64, counter: &mut u64) -> io::Result<(String, Metadata, DirId)> {
    let (bytes, meta, id) = read_bytes(dir, name, max, counter)?;
    let text = String::from_utf8(bytes).map_err(|_| invalid("git metadata is not UTF-8"))?;
    Ok((text, meta, id))
}

/// The path a `gitdir:` file names.
fn parse_gitdir(text: &str) -> Option<&str> {
    let line = text.lines().next()?;
    let value = line.strip_prefix("gitdir:")?.trim();
    (!value.is_empty()).then_some(value)
}

/// `value` resolved against `base` and canonicalized; it must be a directory.
fn resolve_dir(base: &Path, value: &str) -> Option<PathBuf> {
    let path = fs::canonicalize(base.join(value)).ok()?;
    fs::metadata(&path).ok()?.is_dir().then_some(path)
}

/// A full object id: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits.
pub(crate) fn is_oid(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A ref name below `refs/heads/` or `refs/tags/` that git itself accepts
/// (`check-ref-format`) and whose every component is a valid guest file
/// name: no `..`, `@{`, empty or dot-led component, `.lock` or `.` ending,
/// control character, space or any of `~^:?*[\`.
pub(crate) fn valid_ref_path(path: &str) -> bool {
    let component_ok = |c: &str| {
        !c.is_empty()
            && !c.starts_with('.')
            && !c.ends_with(".lock")
            && valid_name(c)
            && c.bytes().all(|b| b > b' ' && b != 0x7f && !b"~^:?*[\\".contains(&b))
    };
    !path.contains("..") && !path.contains("@{") && !path.ends_with('.') && path.split('/').all(component_ok)
}

/// What a valid `HEAD` says: the branch it names, or `None` when detached.
/// `None` for an invalid `HEAD`.
pub(crate) fn parse_head(text: &str) -> Option<Option<&str>> {
    let line = text.trim();
    if is_oid(line) {
        return Some(None);
    }
    let branch = line.strip_prefix("ref: refs/heads/")?;
    valid_ref_path(branch).then_some(Some(branch))
}

/// What [`filter_packed_refs`] has kept so far.
struct PackedRefs<'a> {
    branch: Option<&'a str>,
    out: Vec<u8>,
    header: bool,
    kept: bool,
}

impl PackedRefs<'_> {
    /// Keeps `line` or not; `None` is a line too long to look at.
    fn line(&mut self, line: Option<&[u8]>) {
        let Some(line) = line.and_then(|line| std::str::from_utf8(line).ok()) else {
            self.kept = false;
            return;
        };
        let keep = if let Some(peeled) = line.strip_prefix('^') {
            self.kept && is_oid(peeled)
        } else if line.starts_with('#') {
            self.header && line.bytes().all(|b| b >= b' ' && b != 0x7f)
        } else {
            self.header = false;
            self.kept = match line.split_once(' ') {
                Some((oid, name)) if is_oid(oid) => {
                    let current = self.branch.is_some_and(|b| name.strip_prefix("refs/heads/") == Some(b));
                    current || name.strip_prefix("refs/tags/").is_some_and(valid_ref_path)
                }
                _ => false,
            };
            self.kept
        };
        if keep {
            self.out.extend_from_slice(line.as_bytes());
            self.out.push(b'\n');
        }
    }
}

/// `packed-refs` cut down to its `#` header, `refs/heads/<branch>`,
/// `refs/tags/**` and the `^<oid>` peel lines that follow a kept ref. Each
/// line is gathered in a fixed buffer of [`PACKED_LINE_MAX`] bytes, a longer
/// one is passed over without being stored; `None` when what is kept passes
/// [`PACKED_REFS_MAX`].
pub(crate) fn filter_packed_refs(input: impl Read, branch: Option<&str>, counter: &mut u64) -> io::Result<Option<Vec<u8>>> {
    let mut input = BufReader::new(input);
    let mut refs = PackedRefs { branch, out: Vec::new(), header: true, kept: false };
    let mut line = [0u8; PACKED_LINE_MAX];
    let (mut len, mut overlong) = (0, false);
    loop {
        let chunk = input.fill_buf()?;
        let at_end = chunk.is_empty();
        let newline = chunk.iter().position(|&b| b == b'\n');
        let part = &chunk[..newline.unwrap_or(chunk.len())];
        if !overlong && len + part.len() <= PACKED_LINE_MAX {
            line[len..len + part.len()].copy_from_slice(part);
            len += part.len();
        } else {
            overlong = true;
        }
        let used = newline.map_or(chunk.len(), |at| at + 1);
        input.consume(used);
        *counter += used as u64;
        if newline.is_some() || (at_end && (len > 0 || overlong)) {
            refs.line((!overlong).then_some(&line[..len]));
            (len, overlong) = (0, false);
            if refs.out.len() > PACKED_REFS_MAX {
                return Ok(None);
            }
        }
        if at_end {
            return Ok(Some(refs.out));
        }
    }
}

/// Where the projection reads from: a scan root and a prefix inside it.
#[derive(Clone)]
struct GitSource {
    root: usize,
    prefix: String,
}

impl GitSource {
    fn rel(&self, name: &str) -> String {
        join_rel(&self.prefix, name)
    }
    fn dir(&self, scan: &Scan) -> PathBuf {
        scan.roots[self.root].join(&self.prefix)
    }
    /// The identity the scan recorded for the directory.
    fn id(&self, scan: &Scan) -> Option<DirId> {
        scan.dirs[self.root].get(self.prefix.as_str()).copied()
    }
    /// The directory to read from, through the handle the scan holds on it
    /// when it holds one.
    fn at(&self, scan: &Scan) -> GitDir {
        GitDir { path: self.dir(scan), id: self.id(scan), pin: scan.held_dir(self.root, &self.prefix) }
    }
}

/// The repository format facts the projection looks at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RepoFormat {
    pub sha256: bool,
    pub reftable: bool,
}

/// Reads `extensions.objectformat` and `extensions.refstorage` from a git
/// config; everything else in it is ignored.
pub(crate) fn repo_format(config: &str) -> RepoFormat {
    let mut format = RepoFormat::default();
    let mut in_extensions = false;
    for raw in config.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix('[') {
            let header = rest.split(']').next().unwrap_or("").trim();
            in_extensions = header.eq_ignore_ascii_case("extensions");
            continue;
        }
        if !in_extensions || line.starts_with(['#', ';']) {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.split(['#', ';']).next().unwrap_or("").trim().trim_matches('"').trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "objectformat" => format.sha256 = value.eq_ignore_ascii_case("sha256"),
            "refstorage" => format.reftable = value.eq_ignore_ascii_case("reftable"),
            _ => {}
        }
    }
    format
}

/// The guest's `.git/config`: no remotes, credentials, hooks or host paths.
pub(crate) fn sanitized_config(format: RepoFormat) -> String {
    let version = u8::from(format.sha256);
    let mut out = format!(
        "[core]\n\trepositoryformatversion = {version}\n\tfilemode = true\n\tbare = false\n\tuntrackedCache = true\n\tfsmonitor = false\n"
    );
    if format.sha256 {
        out.push_str("[extensions]\n\tobjectformat = sha256\n");
    }
    out
}

struct Located {
    kind: GitProjection,
    git: GitSource,
    common: GitSource,
    mtime: (i64, u32),
}

/// Finds the git dir and common dir behind `<workspace>/.git`, adding any
/// root they need to the scan. `.git` is looked up inside the workspace
/// root the scan holds ([`anchored`]), which must be the root the scan
/// recorded and still at its path before and after: a root replaced since
/// the walk projects nothing. A `.git` directory is held from then on
/// ([`Scan::held`]): the projection reads and walks it through that handle.
/// Pins `<workspace>/.git` before the walk, inside the workspace root the
/// scan holds ([`anchored`]): a directory is held ([`Scan::held`]) and
/// recorded, a pointer file kept open ([`Scan::dot_git`]), either the very
/// entry its `lstat` found. A symlinked `.git` (or any other kind) is never
/// followed and pins nothing.
pub(crate) fn pin_dot_git(scan: &mut Scan, ws_root: &Path) {
    let Some(root_pin) = scan.held_dir(0, "") else { return };
    let probed = probe_in(&root_pin, ws_root, ".git", |at| {
        let found = fs::symlink_metadata(at).ok()?;
        let opened = if found.is_dir() {
            Some(open_dir_nofollow(at))
        } else if found.is_file() {
            Some(open_nofollow(at))
        } else {
            None
        };
        Some((found, opened))
    });
    let Some((found, opened)) = probed else { return };
    let Some(opened) = opened else {
        scan.report.skipped += 1;
        return;
    };
    let Some((file, meta)) = opened.ok().and_then(|file| file.metadata().ok().map(|meta| (file, meta))) else { return };
    if dir_id(&meta) != dir_id(&found) || meta.is_dir() != found.is_dir() {
        return;
    }
    let pin = Arc::new(file);
    if meta.is_dir() {
        scan.dirs[0].insert(".git".into(), dir_id(&meta));
        scan.held.insert((0, Box::from(".git")), pin.clone());
    }
    scan.dot_git = Some((pin, meta));
}

/// `probe` of `name` inside the held directory `pin` whose path is `path`
/// ([`anchored`]). Where that lookup goes by the path (no `/proc/self/fd`),
/// only the path's identity ties it to `pin`: so the path must name the held
/// directory both before and after, and a directory swapped in meanwhile
/// never answers (`None`).
pub(crate) fn probe_in<T>(pin: &File, path: &Path, name: &str, probe: impl FnOnce(&Path) -> Option<T>) -> Option<T> {
    let held = dir_id(&pin.metadata().ok()?);
    let here = || fs::symlink_metadata(path).is_ok_and(|meta| dir_id(&meta) == held);
    if !here() {
        return None;
    }
    let found = probe(&anchored(pin, path).join(name));
    here().then_some(found)?
}

/// Finds the git dir and common dir behind the `.git` pinned before the
/// walk ([`pin_dot_git`]), adding any root they need to the scan. The
/// workspace root must still be the one the scan recorded, at its path, and
/// `.git` still the entry pinned: one replaced since projects nothing. A
/// pointer file is read through its pinned handle.
fn locate(scan: &mut Scan, ws_root: &Path) -> Option<Located> {
    let root_pin = scan.held_dir(0, "")?;
    let (dot_git_pin, pinned) = scan.dot_git.clone()?;
    let ws_id = scan.dirs[0].get("").copied();
    let root_here = fs::symlink_metadata(ws_root).ok().map(|meta| dir_id(&meta)) == ws_id;
    let still = fs::symlink_metadata(anchored(&root_pin, ws_root).join(".git")).ok().map(|meta| dir_id(&meta));
    if root_pin.metadata().ok().map(|meta| dir_id(&meta)) != ws_id || !root_here || still != Some(dir_id(&pinned)) {
        return None;
    }
    let dot_git = ws_root.join(".git");
    let mtime = mtime_of(&pinned);
    if pinned.is_dir() {
        let source = GitSource { root: 0, prefix: ".git".to_string() };
        return Some(Located { kind: GitProjection::Directory, git: source.clone(), common: source, mtime });
    }
    let counter = &mut scan.report.git_meta_bytes_read;
    let pointer = String::from_utf8(read_capped(&dot_git_pin, pinned.len(), POINTER_MAX, counter).ok()?).ok()?;
    let git_dir = resolve_dir(ws_root, parse_gitdir(&pointer)?)?;
    // The admin directory must name this workspace's `.git` back.
    let (back, _, git_id) = read_small(&GitDir::at(&git_dir, None), "gitdir", POINTER_MAX, counter).ok()?;
    if fs::canonicalize(git_dir.join(back.trim())).ok()? != dot_git {
        return None;
    }
    let common_dir = match read_small(&GitDir::at(&git_dir, Some(git_id)), "commondir", POINTER_MAX, counter) {
        Ok((text, _, _)) => resolve_dir(&git_dir, text.trim())?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => git_dir.clone(),
        Err(_) => return None,
    };
    // `commondir` must lead to the repository that holds the admin directory.
    if common_dir != git_dir && git_dir.parent() != Some(common_dir.join("worktrees").as_path()) {
        return None;
    }
    let git_root = scan.push_root(git_dir.clone(), git_id);
    let common_root = if common_dir == git_dir {
        git_root
    } else {
        let common_meta = fs::symlink_metadata(&common_dir).ok()?;
        scan.push_root(common_dir, dir_id(&common_meta))
    };
    let git = GitSource { root: git_root, prefix: String::new() };
    let common = GitSource { root: common_root, prefix: String::new() };
    Some(Located { kind: GitProjection::Worktree, git, common, mtime })
}

/// Adds the regular host file `source/rel` at `.git/<rel>` if it exists;
/// every directory on the way must be a real directory, and it is looked up
/// inside the last of them ([`Scan::pin_dirs`]).
fn add_file(scan: &mut Scan, source: &GitSource, rel: &str) {
    let host_rel = source.rel(rel);
    let (parent, name) = host_rel.rsplit_once('/').unwrap_or(("", host_rel.as_str()));
    let Some((dir, path)) = scan.pin_dirs(source.root, parent) else { return };
    let at = anchored(&dir, &path).join(name);
    if fs::symlink_metadata(&at).is_ok() {
        scan.add(source.root, &at, &host_rel, &join_rel(".git", rel), false);
    }
}

/// A projected file synthesized at scan time: `(name, bytes, mtime)`.
type Synthesized = (String, Vec<u8>, (i64, u32));

/// The sanitized `index` and the one shared index it links to (named by its
/// sanitized id, the link pointed at it); nothing when either is missing,
/// larger than [`INDEX_MAX`] or not a valid index, or when the shared index
/// is not the very one the link names (its own checksum is that id).
fn project_index(dir: &GitDir, hash_len: usize, counter: &mut u64) -> Vec<Synthesized> {
    let read = |name: &str, counter: &mut u64, id: Option<&[u8]>| {
        let (bytes, meta, _) = read_bytes(dir, name, INDEX_MAX, counter).ok()?;
        if id.is_some_and(|id| !bytes.ends_with(id)) {
            return None;
        }
        Some((git_index::sanitize(&bytes, hash_len)?, mtime_of(&meta)))
    };
    let Some((mut index, mtime)) = read("index", counter, None) else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(linked) = index.shared(hash_len).map(<[u8]>::to_vec) {
        let name = format!("sharedindex.{}", git_index::hex(&linked));
        let shared = read(&name, counter, Some(&linked)).filter(|(shared, _)| shared.link.is_none());
        let Some((shared, shared_mtime)) = shared else { return Vec::new() };
        let id = shared.id(hash_len).to_vec();
        if id != linked {
            index.relink(&id);
        }
        out.push((format!("sharedindex.{}", git_index::hex(&id)), shared.bytes, shared_mtime));
    }
    out.push(("index".to_string(), index.bytes, mtime));
    out
}

/// `shallow`, when every line of it is an object id (blank lines aside),
/// rewritten as one `<oid>\n` per id.
fn project_shallow(dir: &GitDir, counter: &mut u64) -> Option<Synthesized> {
    let (text, meta, _) = read_small(dir, "shallow", CONFIG_MAX, counter).ok()?;
    let ids: Vec<&str> = text.split('\n').filter(|line| !line.is_empty()).collect();
    if ids.is_empty() || !ids.iter().all(|id| is_oid(id)) {
        return None;
    }
    let bytes = ids.iter().flat_map(|id| [id.as_bytes(), b"\n"]).flatten().copied().collect();
    Some(("shallow".to_string(), bytes, mtime_of(&meta)))
}

/// Projects the sanitized `.git/` into `scan` (see the module docs). An
/// error means a directory changed during the scan.
pub(crate) fn project(scan: &mut Scan, ws_root: &Path) -> io::Result<()> {
    let Some(Located { kind, git, common, mtime }) = locate(scan, ws_root) else { return Ok(()) };
    let (git_dir, common_dir) = (git.at(scan), common.at(scan));
    let counter = &mut scan.report.git_meta_bytes_read;
    let format = match read_small(&common_dir, "config", CONFIG_MAX, counter) {
        Ok((text, _, _)) => repo_format(&text),
        Err(_) => RepoFormat::default(),
    };
    let Ok((head_text, head_meta, _)) = read_small(&git_dir, "HEAD", POINTER_MAX, counter) else { return Ok(()) };
    let Some(branch) = parse_head(&head_text) else { return Ok(()) };
    // Looked up inside the common dir's own handle ([`probe_in`]).
    let Ok((common_pin, _)) = common_dir.open() else { return Ok(()) };
    let is_dir = |name: &str| probe_in(&common_pin, &common_dir.path, name, |at| fs::symlink_metadata(at).ok()).is_some_and(|m| m.is_dir());
    if format.reftable || !is_dir("objects") || !is_dir("refs") {
        return Ok(());
    }
    // A `packed-refs` that cannot be read whole leaves the refs incomplete:
    // nothing is projected then. One that keeps too much is left out.
    let mut synthesized = Vec::new();
    match Pinned::open(&common_dir, "packed-refs") {
        Ok(pinned) => match filter_packed_refs(&pinned.file, branch, counter).and_then(|kept| pinned.still_there().map(|()| kept)) {
            Ok(Some(bytes)) => synthesized.push(("packed-refs".to_string(), bytes, mtime_of(&pinned.meta))),
            Ok(None) => scan.report.skipped += 1,
            Err(_) => return Ok(()),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Ok(()),
    }
    let counter = &mut scan.report.git_meta_bytes_read;
    synthesized.extend(project_shallow(&common_dir, counter));
    synthesized.extend(project_index(&git_dir, if format.sha256 { 32 } else { 20 }, counter));
    scan.report.git = kind;

    let virtual_file = |bytes: Vec<u8>, mtime| {
        let len = bytes.len() as u64;
        Pending::File { source: BodySource::Virtual(Arc::from(bytes)), len, mode: 0o644, mtime }
    };
    let head = match branch {
        Some(branch) => format!("ref: refs/heads/{branch}\n"),
        None => format!("{}\n", head_text.trim()),
    };
    scan.entries.insert(".git/HEAD".to_string(), virtual_file(head.into_bytes(), mtime_of(&head_meta)));
    scan.entries.insert(".git/config".to_string(), virtual_file(sanitized_config(format).into_bytes(), mtime));
    for (name, bytes, file_mtime) in synthesized {
        scan.entries.insert(join_rel(".git", &name), virtual_file(bytes, file_mtime));
    }
    let mut dirs = vec![".git".to_string()];
    for name in ["refs", "refs/heads", "refs/tags", "objects", "hooks"] {
        dirs.push(join_rel(".git", name));
    }

    if let Some(branch) = branch {
        let mut at = "refs/heads".to_string();
        for part in branch.split('/') {
            dirs.push(join_rel(".git", &at));
            at = join_rel(&at, part);
        }
        add_file(scan, &common, &at);
    }
    for name in ["refs/tags", "objects"] {
        let host_rel = common.rel(name);
        let Some((pin, path)) = scan.pin_dirs(common.root, &host_rel) else { continue };
        let not_alternates = |rel: &str| {
            let tail = rel.strip_prefix(&common.prefix).map_or(rel, |t| t.trim_start_matches('/'));
            tail != "objects/info/alternates" && tail != "objects/info/http-alternates"
        };
        scan.walk(common.root, &path, &host_rel, &join_rel(".git", name), &not_alternates, false, false, Some(pin))?;
    }
    for dir in dirs {
        scan.entries.entry(dir).or_insert(Pending::Dir { mode: 0o755, mtime });
    }
    Ok(())
}
